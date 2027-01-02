//! MVP L6 persistence of a [`DocumentIndex`] (`docs/ops/persistence.md`).
//!
//! Each sealed [`Segment`] becomes up to three immutable files inside the
//! index directory:
//!
//! - `seg-<id>.seg` — framed (`SEGM`), the resident-only state: doc range,
//!   live-docs bitset, per-field BM25 length stats (SmallFloat norms), the
//!   sub-field columns (resident `dict`/`codes`, or the spill descriptors)
//!   and the term dictionary's resident part (FSTs, CSR / descriptor
//!   channels, roaring side tables, P2 digests);
//! - `seg-<id>.pst` — the segment's existing `PostingsSegment` file (FoR
//!   payloads, packed block directories, `TermEntry` tables), linked as-is;
//! - `seg-<id>.sub` — the segment's existing spilled sub-field column file,
//!   linked as-is.
//!
//! A segment already persisted by an earlier generation is never rewritten:
//! [`SegmentPersistCache`] remembers the `Weak` handle of every persisted
//! `Arc<Segment>`. Any in-place mutation goes through `Arc::make_mut`, which
//! moves the value to a NEW allocation whenever a `Weak` exists, so pointer
//! identity with a live `Weak` proves the segment is byte-for-byte the one
//! already on disk (and the held `Weak` keeps the old allocation from being
//! reused by another segment).

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Weak};

use rayon::prelude::*;

use surch_store::persist::{
    hash_file_range, link_or_copy, open_framed_file, write_framed_file, FramedReader, FramedWriter,
    PersistError, PersistedFile, Result, SyncFaults,
};

use super::{
    analyze_document, DocumentIndex, FieldLengthStats, LiveDocsBitset, Segment, SubfieldColumn,
    SubfieldColumnDisk, SubfieldSegment,
};
use crate::postings::{
    decode_term_dictionary, encode_term_dictionary, postings_file_for_persist, PostingsReadError,
};
use crate::roaring::RoaringDocSet;
use crate::spill::Stored;

/// Version of the `SEGM` framed file (and of the `.pst`/`.sub` layouts it
/// addresses). Bump on any incompatible change: an older or newer file then
/// fails closed with [`PersistError::VersionMismatch`].
///
/// Version 2 is layout-identical to version 1; the bump only marks
/// segments whose dictionaries carry the synthesized `""` keyword term
/// (postings completion). A version-1 segment still opens (its dictionary
/// may lack that term) and flags the index legacy so the caller rebuilds
/// it from `_source` at reopen — see [`DocumentIndex::has_v1_segments`].
/// Version 3 marks coerced integer postings and records unpurged deaths.
pub const SEGMENT_FORMAT_VERSION: u32 = 3;
const SEGMENT_FORMAT_VERSION_V2: u32 = 2;
/// Format written before postings completion: a keyword value that analysed
/// to no token (the empty string) has field statistics and a stored
/// sub-field column entry, but NO `""` posting. Kept readable so a legacy
/// snapshot reopens (and is rebuilt from `_source` by the caller — see
/// [`DocumentIndex::has_v1_segments`]).
pub const SEGMENT_FORMAT_VERSION_V1: u32 = 1;
const SEGMENT_KIND: [u8; 4] = *b"SEGM";

fn merged_keys<'a, V: 'a>(
    maps: impl Iterator<Item = &'a BTreeMap<String, V>>,
) -> impl Iterator<Item = &'a String> + Clone {
    let mut keys: Vec<_> = maps.map(|m| m.keys().peekable()).collect();
    std::iter::from_fn(move || {
        let key = keys.iter_mut().filter_map(|it| it.peek().copied()).min()?;
        for it in &mut keys {
            it.next_if_eq(&key);
        }
        Some(key)
    })
}

/// Files of one persisted segment, as recorded in the index manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PersistedSegment {
    pub meta: PersistedFile,
    pub postings: Option<PersistedFile>,
    pub subfields: Option<PersistedFile>,
}

impl PersistedSegment {
    /// Every file this segment references.
    pub fn files(&self) -> impl Iterator<Item = &PersistedFile> {
        std::iter::once(&self.meta)
            .chain(self.postings.as_ref())
            .chain(self.subfields.as_ref())
    }

    pub fn encode(&self, out: &mut FramedWriter) -> Result<()> {
        self.meta.encode(out)?;
        for file in [&self.postings, &self.subfields] {
            match file {
                Some(file) => {
                    out.put_u8(1)?;
                    file.encode(out)?;
                }
                None => out.put_u8(0)?,
            }
        }
        Ok(())
    }

    pub fn decode(input: &mut FramedReader) -> Result<Self> {
        let meta = PersistedFile::decode(input)?;
        let mut optional = || -> Result<Option<PersistedFile>> {
            match input.get_u8()? {
                0 => Ok(None),
                1 => Ok(Some(PersistedFile::decode(input)?)),
                other => Err(input.corrupt(format!("invalid option tag {other}"))),
            }
        };
        let postings = optional()?;
        let subfields = optional()?;
        Ok(Self {
            meta,
            postings,
            subfields,
        })
    }
}

/// Which `Arc<Segment>` generations are already on disk — see the module doc.
#[derive(Clone, Debug, Default)]
pub struct SegmentPersistCache {
    /// With the number of live documents that was written.
    entries: Vec<(Weak<Segment>, usize, u32, PersistedSegment)>,
}

impl SegmentPersistCache {
    fn lookup(&self, segment: &Arc<Segment>) -> Option<(usize, u32, &PersistedSegment)> {
        self.entries
            .iter()
            .find(|(weak, ..)| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(segment)))
            .map(|(_, live, version, persisted)| (*live, *version, persisted))
    }

    /// Check that the narrow integer terms in legacy v2 files already
    /// satisfy the current mapping. Only reopened v2 segments need inspection.
    pub fn v2_integer_terms_in_range(&self, field: &str, kind: crate::mapping::FieldType) -> bool {
        use crate::mapping::{coerce_integer, CoercedInteger};

        self.entries.iter().all(|(segment, _, version, _)| {
            *version != SEGMENT_FORMAT_VERSION_V2
                || segment.upgrade().is_some_and(|segment| {
                    segment.terms.terms(field).all(|term| {
                        matches!(coerce_integer(kind, &term), CoercedInteger::Value(v) if v.to_string() == term)
                    })
                })
        })
    }

    /// Number of segments this cache tracks (diagnostics / tests).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Hash of the first bytes of a data file, and how many.
type DataDigest = (u64, [u8; 32]);

/// Segments whose data files were made durable and hashed ahead of the commit
/// that will name them, which then only links them. They are known by the same
/// `Weak` handles as in [`SegmentPersistCache`].
#[derive(Clone, Debug, Default)]
pub struct SyncedSegments {
    entries: Vec<(Weak<Segment>, [Option<DataDigest>; 2])>,
}

impl SyncedSegments {
    fn get(&self, segment: &Arc<Segment>) -> Option<&[Option<DataDigest>; 2]> {
        self.entries
            .iter()
            .find(|(weak, _)| std::ptr::eq(weak.as_ptr(), Arc::as_ptr(segment)))
            .map(|(_, digests)| digests)
    }

    /// Add what `sync` did, and forget the segments that are gone.
    pub fn insert(&mut self, sync: &SegmentSync, digests: SyncedFiles) {
        self.entries.retain(|(weak, _)| weak.strong_count() > 0);
        self.entries.push((Arc::downgrade(&sync.0), digests.0));
    }
}

/// A sealed segment to make durable ahead of a commit.
pub struct SegmentSync(Arc<Segment>);

/// See [`SegmentSync::run`].
pub struct SyncedFiles([Option<DataDigest>; 2]);

impl SegmentSync {
    /// Write the data files of the segment to the disk, and hash them.
    pub fn run(&self, faults: &SyncFaults) -> Result<SyncedFiles> {
        let mut digests = [None; 2];
        for (digest, file) in digests.iter_mut().zip(self.0.data_files(Path::new(""))?) {
            // The commit writes the bytes that have no file.
            if let Some(Stored::File { path, len }) = file {
                // Before the sync, and not as a part of it: no descriptor left
                // for this file does not mean that the disk lost data.
                let file =
                    std::fs::File::open(path).map_err(|error| PersistError::io(path, error))?;
                faults.sync(path, || file.sync_all())?;
                *digest = Some((len, hash_file_range(path, 0, len)?));
            }
        }
        Ok(SyncedFiles(digests))
    }
}

impl Segment {
    /// Bytes of the data files.
    fn data_bytes(&self) -> u64 {
        let subfields = self.subfield_segment.as_ref();
        self.terms.postings_segment_bytes() + subfields.map_or(0, |store| store.bytes_written())
    }

    /// The postings and the sub-field columns of a sealed segment.
    fn data_files(&self, dir: &Path) -> Result<[Option<Stored<'_>>; 2]> {
        let postings = postings_file_for_persist(&self.terms)
            .map_err(|source| PersistError::io(dir, source))?;
        let subfields = match self.subfield_segment.as_ref() {
            Some(store) => {
                let stored = store.stored();
                Some(stored.map_err(|source| PersistError::io(dir, source))?)
            }
            None if self
                .subfield_values
                .values()
                .any(|column| column.disk.is_some()) =>
            {
                return Err(PersistError::corrupt(
                    dir,
                    "spilled columns have no segment",
                ));
            }
            None => None,
        };
        Ok([postings, subfields])
    }
}

/// Link, or write, the data files of `segment` into `dir`, under names made from `id`.
fn link_data_files(
    dir: &Path,
    id: u64,
    segment: &Arc<Segment>,
    synced: &SyncedSegments,
    faults: &SyncFaults,
) -> Result<(Option<PersistedFile>, Option<PersistedFile>)> {
    let digests = synced.get(segment).copied().unwrap_or_default();
    let [postings, subfields] = segment.data_files(dir)?;
    Ok((
        link_data_file(
            dir,
            format!("seg-{id:08}.pst"),
            postings,
            digests[0],
            faults,
        )?,
        link_data_file(
            dir,
            format!("seg-{id:08}.sub"),
            subfields,
            digests[1],
            faults,
        )?,
    ))
}

fn link_data_file(
    dir: &Path,
    name: String,
    source: Option<Stored<'_>>,
    digest: Option<DataDigest>,
    faults: &SyncFaults,
) -> Result<Option<PersistedFile>> {
    let target = dir.join(&name);
    let (path, len) = match source {
        None => return Ok(None),
        Some(Stored::File { path, len }) => (path, len),
        Some(Stored::Bytes(bytes)) => {
            write_synced(&target, &bytes).map_err(|source| PersistError::io(&target, source))?;
            let (len, hash) = (bytes.len() as u64, *blake3::hash(&bytes).as_bytes());
            return Ok(Some(PersistedFile { name, len, hash }));
        }
    };
    let linked = link_or_copy(path, &target, faults)?;
    let hash = match digest {
        Some((hashed, hash)) if linked && hashed == len => hash,
        _ => hash_file_range(&target, 0, len)?,
    };
    Ok(Some(PersistedFile { name, len, hash }))
}

fn write_synced(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::fs::File::create(target)?;
    file.write_all(bytes)?;
    file.sync_all()
}

fn encode_segment(
    segment: &Segment,
    live_docs: &LiveDocsBitset,
    version: u32,
    out: &mut FramedWriter,
) -> Result<()> {
    out.put_u32(segment.doc_base)?;
    out.put_u32(segment.doc_count)?;
    out.put_u64s(&live_docs.bits)?;
    out.put_u64(live_docs.count as u64)?;
    if version >= SEGMENT_FORMAT_VERSION {
        let newly_dead = segment.live_docs.count() - live_docs.count();
        out.put_u32(segment.unpurged_dead + newly_dead as u32)?;
    }

    out.put_u64(segment.field_stats.len() as u64)?;
    for (name, stats) in &segment.field_stats {
        out.put_str(name)?;
        out.put_u64(stats.doc_count)?;
        out.put_u64(stats.total_terms)?;
        out.put_bytes(&stats.doc_len_dense)?;
        out.put_u64(stats.min_doc_len)?;
    }

    out.put_u64(segment.subfield_values.len() as u64)?;
    for (path, column) in &segment.subfield_values {
        out.put_str(path)?;
        out.put_u64(column.dict.len() as u64)?;
        for value in &column.dict {
            out.put_str(value)?;
        }
        out.put_u32s(&column.codes)?;
        match column.disk {
            Some(disk) => {
                out.put_u8(1)?;
                out.put_u64(disk.dict_offsets_base)?;
                out.put_u32(disk.dict_len)?;
                out.put_u64(disk.dict_bytes_base)?;
                out.put_u32(disk.dict_bytes_len)?;
                out.put_u64(disk.codes_base)?;
                out.put_u32(disk.codes_len)?;
            }
            None => out.put_u8(0)?,
        }
    }
    out.put_u64(
        segment
            .subfield_segment
            .as_ref()
            .map_or(0, |store| store.bytes_written()),
    )?;
    encode_term_dictionary(&segment.terms, out)
}

/// Memory lot M2: a norms column holding only zeros (a field without
/// norms, written padded by merges before M2) reopens empty; readers
/// treat "empty" and "0" alike.
fn reopened_doc_len_column(bytes: Vec<u8>) -> Vec<u8> {
    if bytes.iter().any(|&byte| byte > 0) {
        bytes
    } else {
        Vec::new()
    }
}

/// Decode a segment and return the version of its framed file.
fn open_segment_reader(dir: &Path, persisted: &PersistedSegment) -> Result<(FramedReader, u32)> {
    match open_framed_file(dir, &persisted.meta, SEGMENT_KIND, SEGMENT_FORMAT_VERSION) {
        Err(PersistError::VersionMismatch { found, .. })
            if matches!(found, SEGMENT_FORMAT_VERSION_V1 | SEGMENT_FORMAT_VERSION_V2) =>
        {
            Ok((
                open_framed_file(dir, &persisted.meta, SEGMENT_KIND, found)?,
                found,
            ))
        }
        result => Ok((result?, SEGMENT_FORMAT_VERSION)),
    }
}

thread_local! {
    static THREAD_SEGMENT_DECODES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

fn decode_segment(dir: &Path, persisted: &PersistedSegment) -> Result<(Segment, u32)> {
    THREAD_SEGMENT_DECODES.with(|count| count.set(count.get() + 1));
    let (mut input, version) = open_segment_reader(dir, persisted)?;
    let doc_base = input.get_u32()?;
    let doc_count = input.get_u32()?;
    let bits = input.get_u64s()?;
    let count = usize::try_from(input.get_u64()?)
        .map_err(|_| input.corrupt("live-docs count overflows usize"))?;
    let popcount: usize = bits.iter().map(|word| word.count_ones() as usize).sum();
    if popcount != count {
        return Err(input.corrupt("live-docs bitset popcount disagrees with its count"));
    }
    let live_docs = LiveDocsBitset { bits, count };
    let unpurged_dead = if version >= SEGMENT_FORMAT_VERSION {
        input.get_u32()?
    } else {
        0
    };

    let stats_count = input.get_count(8)?;
    let mut field_stats = BTreeMap::new();
    for _ in 0..stats_count {
        let name = input.get_str()?;
        let stats = FieldLengthStats {
            doc_count: input.get_u64()?,
            total_terms: input.get_u64()?,
            doc_len_dense: reopened_doc_len_column(input.get_bytes()?),
            min_doc_len: input.get_u64()?,
        };
        field_stats.insert(name, stats);
    }

    let column_count = input.get_count(8)?;
    let mut subfield_values = BTreeMap::new();
    for _ in 0..column_count {
        let path = input.get_str()?;
        let dict_len = input.get_count(8)?;
        let mut dict = Vec::with_capacity(dict_len);
        for _ in 0..dict_len {
            dict.push(input.get_str()?.into_boxed_str());
        }
        let codes = input.get_u32s()?;
        if codes
            .iter()
            .any(|&code| code != SubfieldColumn::ABSENT && code as usize >= dict.len())
        {
            return Err(input.corrupt(format!("sub-field column {path:?} code out of its dict")));
        }
        let disk = match input.get_u8()? {
            0 => None,
            1 => Some(SubfieldColumnDisk {
                dict_offsets_base: input.get_u64()?,
                dict_len: input.get_u32()?,
                dict_bytes_base: input.get_u64()?,
                dict_bytes_len: input.get_u32()?,
                codes_base: input.get_u64()?,
                codes_len: input.get_u32()?,
            }),
            other => return Err(input.corrupt(format!("invalid option tag {other}"))),
        };
        subfield_values.insert(
            path,
            SubfieldColumn {
                dict,
                codes,
                intern_index: Default::default(),
                disk,
                ordinal: Default::default(),
                extras: Default::default(),
            },
        );
    }
    let subfield_len = input.get_u64()?;
    let subfield_segment = match (&persisted.subfields, subfield_len) {
        (None, 0) => None,
        (Some(file), len) if file.len == len => {
            let path = dir.join(&file.name);
            let store = SubfieldSegment::open_persisted(&path, len, "subfields")
                .map_err(|source| PersistError::io(&path, source))?;
            Some(Arc::new(store))
        }
        _ => {
            return Err(input.corrupt(
                "segment sub-field file and its recorded length disagree with the manifest",
            ))
        }
    };
    let postings_path = persisted
        .postings
        .as_ref()
        .map(|file| (dir.join(&file.name), file.len));
    let terms = decode_term_dictionary(
        &mut input,
        postings_path
            .as_ref()
            .map(|(path, len)| (path.as_path(), *len)),
    )?;
    input.finish()?;
    Ok((
        Segment {
            terms,
            field_stats,
            subfield_values,
            live_docs,
            unpurged_dead,
            doc_base,
            doc_count,
            subfield_segment,
        },
        version,
    ))
}

/// Test fixture: persist one segment exactly as a build from before
/// postings completion wrote it — format v1 ([`SEGMENT_FORMAT_VERSION_V1`])
/// and NO synthesized `""` postings (the analysis is the current one with
/// `empty_keyword_values` stripped, so field statistics and sub-field
/// columns match a genuine legacy segment). `docs` must be one contiguous
/// doc-id run, all live. Returns the descriptors to reference from a
/// manifest in place of the segment file id `file_id`.
#[doc(hidden)]
pub fn write_legacy_segment_for_test(
    dir: &Path,
    file_id: u64,
    mapping: &crate::mapping::IndexMapping,
    docs: &[(u32, Vec<(String, String)>)],
) -> Result<PersistedSegment> {
    write_legacy_segment_fixture(dir, file_id, mapping, docs, SEGMENT_FORMAT_VERSION_V1)
}

/// Like the v1 fixture, but preserves synthesized empty keyword postings.
#[doc(hidden)]
pub fn write_v2_segment_for_test(
    dir: &Path,
    file_id: u64,
    mapping: &crate::mapping::IndexMapping,
    docs: &[(u32, Vec<(String, String)>)],
) -> Result<PersistedSegment> {
    write_legacy_segment_fixture(dir, file_id, mapping, docs, SEGMENT_FORMAT_VERSION_V2)
}

fn write_legacy_segment_fixture(
    dir: &Path,
    file_id: u64,
    mapping: &crate::mapping::IndexMapping,
    docs: &[(u32, Vec<(String, String)>)],
    version: u32,
) -> Result<PersistedSegment> {
    use super::generation::{seal_generation, FrozenGeneration, SlotBuilder};

    let corrupt = |reason: String| PersistError::corrupt(dir, reason);
    let base = docs
        .first()
        .map(|(doc_id, _)| *doc_id)
        .ok_or_else(|| corrupt("legacy fixture needs at least one document".to_owned()))?;
    let count = u32::try_from(docs.len())
        .map_err(|_| corrupt("legacy fixture doc count overflows u32".to_owned()))?;
    if docs
        .iter()
        .enumerate()
        .any(|(offset, (doc_id, _))| *doc_id != base + offset as u32)
    {
        return Err(corrupt(
            "legacy fixture docs must be one contiguous doc-id run".to_owned(),
        ));
    }
    let mut analyzed = Vec::with_capacity(docs.len());
    for (doc_id, fields) in docs {
        let mut document = analyze_document(fields, mapping)
            .map_err(|error| corrupt(format!("legacy fixture doc {doc_id}: {error}")))?;
        if version == SEGMENT_FORMAT_VERSION_V1 {
            document.empty_keyword_values.clear();
        }
        analyzed.push((*doc_id, document));
    }
    let mut slot = SlotBuilder::new();
    slot.insert_batch(base, count, analyzed)
        .map_err(|error| corrupt(format!("legacy fixture insert refused: {error}")))?;
    let sealed = seal_generation(FrozenGeneration {
        slots: vec![slot],
        doc_base: base,
        doc_end: base + count,
        intra_tombstones: Vec::new(),
        disk_enabled: false,
        p2_integrity_max_bytes: 0,
    })
    .ok_or_else(|| corrupt("legacy fixture sealed to nothing".to_owned()))?;
    let segment = sealed.segment;
    let (postings, subfields) = link_data_files(
        dir,
        file_id,
        &segment,
        &SyncedSegments::default(),
        &SyncFaults::default(),
    )?;
    let meta = write_framed_file(
        dir,
        &format!("seg-{file_id:08}.seg"),
        SEGMENT_KIND,
        version,
        |out| encode_segment(&segment, &segment.live_docs, version, out),
    )?;
    Ok(PersistedSegment {
        meta,
        postings,
        subfields,
    })
}

impl DocumentIndex {
    /// Resident prefix directory and maximum read cache on a disk reader.
    pub fn disk_prefix_heap_bytes(&self) -> u64 {
        self.prefix_disk.as_ref().map_or(0, |disk| {
            disk.regions
                .iter()
                .map(|(field, prefixes)| {
                    field.capacity() as u64
                        + prefixes
                            .keys()
                            .map(|key| key.capacity() as u64 + 128)
                            .sum::<u64>()
                })
                .sum::<u64>()
                + prefix_cache_budget() as u64
        })
    }

    /// MVP L6: write every segment not yet on disk into `dir` (immutable
    /// files named from `next_file_id`, incremented per new segment) and
    /// return the full ordered segment list plus the cache describing it.
    /// The caller commits the list in its manifest and only THEN installs
    /// the returned cache: on failure the new files are unreferenced
    /// orphans, removed by the next open.
    ///
    /// Must be called on a sealed index (`terms_dirty() == false`, i.e.
    /// right after `materialize_terms_and_finalize_postings`), otherwise
    /// pending writes would be missing from the persisted term dictionary.
    pub fn persist_segments(
        &self,
        dir: &Path,
        cache: &SegmentPersistCache,
        next_file_id: &mut u64,
    ) -> Result<(Vec<PersistedSegment>, SegmentPersistCache)> {
        self.persist_segments_dirty(dir, cache, next_file_id, &[])
    }

    /// Like [`Self::persist_segments`], but forces a rewrite (bypassing
    /// `SegmentPersistCache`) for every segment index listed in `dirty`.
    pub fn persist_segments_dirty(
        &self,
        dir: &Path,
        cache: &SegmentPersistCache,
        next_file_id: &mut u64,
        dirty: &[usize],
    ) -> Result<(Vec<PersistedSegment>, SegmentPersistCache)> {
        let (synced, faults) = Default::default();
        self.persist_segments_synced(dir, cache, &synced, &faults, next_file_id, dirty)
    }

    /// Like [`Self::persist_segments_dirty`], without reading again the data
    /// files in `synced`. The segments are written in parallel, on the thread
    /// pool of the caller.
    ///
    /// The deaths still in the overlay are written in the `.seg` files as if
    /// they had been folded, and nothing changes in memory. A segment that only
    /// lost documents since `cache` keeps its data files. `faults` remembers a
    /// failed `fsync` of a file the segments go on using.
    pub fn persist_segments_synced(
        &self,
        dir: &Path,
        cache: &SegmentPersistCache,
        synced: &SyncedSegments,
        faults: &SyncFaults,
        next_file_id: &mut u64,
        dirty: &[usize],
    ) -> Result<(Vec<PersistedSegment>, SegmentPersistCache)> {
        if self.merge_pending() || self.terms_dirty {
            return Err(PersistError::corrupt(
                dir,
                "cannot publish an unsealed index or an aborted merge",
            ));
        }
        let bounds = self.segment_bounds();
        let mut to_write = Vec::with_capacity(self.segments.len());
        for (at, segment) in self.segments.iter().enumerate() {
            let live_docs = self.live_docs_to_persist(segment, bounds[at]);
            let live = live_docs.count();
            let known = cache.lookup(segment).filter(|_| !dirty.contains(&at));
            let unchanged = known.is_some_and(|(known, version, _)| {
                known == live && version == SEGMENT_FORMAT_VERSION
            });
            to_write.push((segment, live_docs, live, known, *next_file_id));
            // Taken whatever happens to the files: a name is never used twice.
            *next_file_id += u64::from(!unchanged);
        }
        let entries = to_write
            .into_par_iter()
            .with_max_len(1)
            .map(|(segment, live_docs, live, known, id)| {
                if let Some((_, _, persisted)) = known.filter(|(known, version, _)| {
                    *known == live && *version == SEGMENT_FORMAT_VERSION
                }) {
                    return Ok((live, persisted.clone()));
                }
                let (postings, subfields) = match known {
                    Some((_, _, persisted)) => {
                        (persisted.postings.clone(), persisted.subfields.clone())
                    }
                    None => link_data_files(dir, id, segment, synced, faults)?,
                };
                let meta = write_framed_file(
                    dir,
                    &format!("seg-{id:08}.seg"),
                    SEGMENT_KIND,
                    SEGMENT_FORMAT_VERSION,
                    |out| encode_segment(segment, &live_docs, SEGMENT_FORMAT_VERSION, out),
                )?;
                let persisted = PersistedSegment {
                    meta,
                    postings,
                    subfields,
                };
                Ok((live, persisted))
            })
            .collect::<Result<Vec<_>>>()?;
        let next_cache = SegmentPersistCache {
            entries: self
                .segments
                .iter()
                .zip(&entries)
                .map(|(segment, (live, persisted))| {
                    (
                        Arc::downgrade(segment),
                        *live,
                        SEGMENT_FORMAT_VERSION,
                        persisted.clone(),
                    )
                })
                .collect(),
        };
        let persisted = entries.into_iter().map(|(_, persisted)| persisted);
        Ok((persisted.collect(), next_cache))
    }

    /// The live documents of `segment`, which covers the documents of
    /// `bounds`, without those whose death is still in the overlay.
    fn live_docs_to_persist<'a>(
        &self,
        segment: &'a Segment,
        (from, to): (u32, u32),
    ) -> Cow<'a, LiveDocsBitset> {
        let mut live_docs = Cow::Borrowed(&segment.live_docs);
        for dead in self.pending_tombstones.iter_range(from, to) {
            if live_docs.contains(dead - from) {
                live_docs.to_mut().remove(dead - from);
            }
        }
        live_docs
    }

    /// The oldest segment with `min_bytes` of data files that are neither in
    /// `cache` nor in `synced`.
    pub fn plan_segment_sync(
        &self,
        cache: Option<&SegmentPersistCache>,
        synced: &SyncedSegments,
        min_bytes: u64,
    ) -> Option<SegmentSync> {
        let known = |segment: &Arc<Segment>| {
            synced.get(segment).is_some()
                || cache.is_some_and(|cache| cache.lookup(segment).is_some())
        };
        let mut segments = self.segments.iter();
        let segment =
            segments.find(|segment| segment.data_bytes() >= min_bytes.max(1) && !known(segment))?;
        Some(SegmentSync(Arc::clone(segment)))
    }

    /// MVP L6: index-wide resident state that does not belong to a segment
    /// (the `index_prefixes` side postings and the next doc-id hint).
    pub fn encode_index_state(&self, out: &mut FramedWriter) -> Result<()> {
        out.put_u32(self.next_doc_id_hint)?;
        if let Some(disk) = &self.prefix_disk {
            return disk.encode(out);
        }
        if !self.frozen_prefixes.is_empty() {
            // META has a single sorted table. Merge keys with bounded
            // scratch and stream disjoint ID ranges in generation order.
            let fields = merged_keys(self.prefix_maps());
            out.put_u64(fields.clone().count() as u64)?;
            for field in fields {
                out.put_str(field)?;
                let maps = || self.prefix_maps().filter_map(|m| m.get(field));
                let prefixes = merged_keys(maps());
                out.put_u64(prefixes.clone().count() as u64)?;
                for prefix in prefixes {
                    out.put_str(prefix)?;
                    out.put_u64(self.prefix_postings_raw_count(field, prefix))?;
                    for set in maps().filter_map(|m| m.get(prefix)) {
                        for id in set.iter() {
                            out.put_u32(id)?;
                        }
                    }
                }
            }
            return Ok(());
        }
        out.put_u64(self.prefix_postings.len() as u64)?;
        for (field, prefixes) in self.prefix_postings.iter() {
            out.put_str(field)?;
            out.put_u64(prefixes.len() as u64)?;
            for (prefix, doc_ids) in prefixes {
                out.put_str(prefix)?;
                let ids: Vec<u32> = doc_ids.iter().collect();
                out.put_u32s(&ids)?;
            }
        }
        Ok(())
    }

    /// MVP L6: reopen an index from its verified manifest entries, without
    /// re-analysing any document. `state` is positioned on the bytes
    /// written by [`Self::encode_index_state`]. The returned cache marks
    /// every reopened segment as already persisted.
    pub fn open_persisted(
        dir: &Path,
        segments: &[PersistedSegment],
        state: &mut FramedReader,
    ) -> Result<(Self, SegmentPersistCache)> {
        Self::open_persisted_with(dir, segments, state, None)
    }

    /// Number of `.seg` files decoded on the current thread (test hook).
    #[doc(hidden)]
    pub fn thread_segment_decode_count() -> u64 {
        THREAD_SEGMENT_DECODES.with(std::cell::Cell::get)
    }

    /// Contiguous `[doc_base, doc_end)` bounds of every segment (diagnostics / tests).
    #[doc(hidden)]
    pub fn segment_doc_bounds(&self) -> Vec<(u32, u32)> {
        self.segment_bounds()
    }

    /// Re-anchor prefix postings onto a freshly committed `META` file and
    /// drop in-memory `frozen_prefixes` / `prefix_postings` when `prefix_file`
    /// is `Some` on Unix. Used after legacy migration commits v3 segments.
    pub fn reanchor_prefix_postings(
        &mut self,
        state: &mut FramedReader,
        prefix_file: Option<&Path>,
    ) -> Result<()> {
        let reopened = Self::read_persisted_index_state(state, prefix_file)?;
        self.prefix_postings = reopened.prefix_postings;
        self.prefix_disk = reopened.prefix_disk;
        self.frozen_prefixes.clear();
        Ok(())
    }

    /// Inspect only the 52-byte framed headers of `segments` (magic, kind,
    /// version, length and header hash) without decoding any segment payload.
    /// Returns `(has_v1_segments, has_v2_segments)`.
    pub fn peek_segment_versions(
        dir: &Path,
        segments: &[PersistedSegment],
    ) -> Result<(bool, bool)> {
        if segments.is_empty() {
            return Err(PersistError::corrupt(
                dir,
                "an index manifest must list at least one segment",
            ));
        }
        let mut has_v1 = false;
        let mut has_v2 = false;
        for persisted in segments {
            let (_reader, version) = open_segment_reader(dir, persisted)?;
            has_v1 |= version == SEGMENT_FORMAT_VERSION_V1;
            has_v2 |= version == SEGMENT_FORMAT_VERSION_V2;
        }
        Ok((has_v1, has_v2))
    }

    /// Read the index-wide state from `META` (`next_doc_id_hint` and
    /// `prefix_postings` / `prefix_disk`) without decoding any `.seg` file.
    /// Call [`Self::load_persisted_segments`] afterwards unless the caller
    /// rebuilds every segment from `_source`.
    pub fn read_persisted_index_state(
        state: &mut FramedReader,
        prefix_file: Option<&Path>,
    ) -> Result<Self> {
        // The lists are read back with positional reads (`pread`): elsewhere
        // they are loaded into the heap as before.
        let prefix_file = prefix_file.filter(|_| cfg!(unix));
        let next_doc_id_hint = state.get_u32()?;
        let field_count = state.get_count(8)?;
        let mut prefix_postings = BTreeMap::new();
        let mut regions = BTreeMap::new();
        for _ in 0..field_count {
            let field = state.get_str()?;
            let prefix_count = state.get_count(8)?;
            let mut prefixes = BTreeMap::new();
            let mut on_disk = BTreeMap::new();
            for _ in 0..prefix_count {
                let prefix = state.get_str()?;
                if prefix_file.is_some() {
                    let count = state.get_count(4)? as u64;
                    let at = state.file_offset();
                    let mut last: Option<u32> = None;
                    let mut ascending = true;
                    let mut hasher = blake3::Hasher::new();
                    state.visit_raw(count * 4, 4, |chunk| {
                        hasher.update(chunk);
                        for bytes in chunk.as_chunks::<4>().0 {
                            let id = u32::from_le_bytes(*bytes);
                            if last.is_some_and(|previous| previous >= id) {
                                ascending = false;
                            }
                            last = Some(id);
                        }
                        Ok(())
                    })?;
                    if !ascending {
                        return Err(
                            state.corrupt("prefix posting doc_ids are not strictly ascending")
                        );
                    }
                    on_disk.insert(
                        prefix,
                        PrefixRegion {
                            at,
                            count,
                            digest: region_digest(hasher),
                        },
                    );
                    continue;
                }
                let raw_ids = state.get_u32s()?;
                if raw_ids.windows(2).any(|pair| pair[0] >= pair[1]) {
                    return Err(state.corrupt("prefix posting doc_ids are not strictly ascending"));
                }
                prefixes.insert(prefix, RoaringDocSet::from_sorted(&raw_ids));
            }
            if prefix_file.is_some() {
                regions.insert(field, on_disk);
            } else {
                prefix_postings.insert(field, prefixes);
            }
        }
        let prefix_disk = match prefix_file {
            None => None,
            // The descriptor whose bytes were just hashed, not a reopen by path.
            Some(path) => Some(Arc::new(PrefixPostingsOnDisk {
                file: state
                    .try_clone_file()
                    .map_err(|error| PersistError::io(path, error))?,
                path: path.to_path_buf(),
                regions,
                cache: std::sync::Mutex::new(PrefixCache::default()),
                #[cfg(test)]
                hooks: ReadHooks::default(),
            })),
        };
        Ok(DocumentIndex {
            prefix_postings: prefix_postings.into(),
            prefix_disk,
            next_doc_id_hint,
            ..DocumentIndex::default()
        })
    }

    /// Decode `segments` into an index state read by
    /// [`Self::read_persisted_index_state`] and return its persist cache.
    pub fn load_persisted_segments(
        &mut self,
        dir: &Path,
        segments: &[PersistedSegment],
    ) -> Result<SegmentPersistCache> {
        if segments.is_empty() {
            return Err(PersistError::corrupt(
                dir,
                "an index manifest must list at least one segment",
            ));
        }
        let mut decoded: Vec<(Segment, u32)> = Vec::with_capacity(segments.len());
        for persisted in segments {
            let (segment, version) = decode_segment(dir, persisted)?;
            if decoded
                .last()
                .is_some_and(|(previous, _)| segment.doc_base < previous.doc_base)
            {
                return Err(PersistError::corrupt(
                    dir.join(&persisted.meta.name),
                    "segments are not in ascending doc_base order",
                ));
            }
            decoded.push((segment, version));
        }
        let next_bases: Vec<_> = decoded
            .iter()
            .skip(1)
            .map(|(segment, _)| segment.doc_base)
            .chain(std::iter::once(self.next_doc_id_hint))
            .collect();
        let mut loaded = Vec::with_capacity(segments.len());
        let mut cache = SegmentPersistCache::default();
        let mut has_v1_segments = false;
        let mut has_v2_segments = false;
        for (((mut segment, version), next_base), persisted) in
            decoded.into_iter().zip(next_bases).zip(segments)
        {
            let span = segment.doc_span(next_base);
            let missing = (span as usize).saturating_sub(segment.live_docs.count()) as u32;
            if version < SEGMENT_FORMAT_VERSION {
                segment.unpurged_dead = missing;
            } else if segment.live_docs.count() > span as usize || segment.unpurged_dead > missing {
                return Err(PersistError::corrupt(
                    dir.join(&persisted.meta.name),
                    "unpurged dead count exceeds the holes in the segment",
                ));
            }
            has_v1_segments |= version == SEGMENT_FORMAT_VERSION_V1;
            has_v2_segments |= version == SEGMENT_FORMAT_VERSION_V2;
            let segment = Arc::new(segment);
            cache.entries.push((
                Arc::downgrade(&segment),
                segment.live_docs.count(),
                version,
                persisted.clone(),
            ));
            loaded.push(segment);
        }
        // A pre-fork single segment has no stamped doc_count. Preserve
        // that boundary across reopen so each restart cannot add another
        // full set of deltas, or merge the unstamped base.
        self.scroll_base = (loaded.len() > 1 && loaded[0].doc_count == 0).then_some(1);
        self.segments = loaded.into();
        self.has_v1_segments = has_v1_segments;
        self.has_v2_segments = has_v2_segments;
        self.recompute_has_tombstones();
        Ok(cache)
    }

    /// [`Self::open_persisted`], with memory lot M3: given `prefix_file`
    /// (the file `state` reads), the prefix postings are checked exactly
    /// as before (hashed, strictly ascending) but left in that file; only
    /// their offsets stay resident and each lookup reads its list back.
    pub fn open_persisted_with(
        dir: &Path,
        segments: &[PersistedSegment],
        state: &mut FramedReader,
        prefix_file: Option<&Path>,
    ) -> Result<(Self, SegmentPersistCache)> {
        let mut index = Self::read_persisted_index_state(state, prefix_file)?;
        if segments.is_empty() {
            return Err(state.corrupt("an index manifest must list at least one segment"));
        }
        let cache = index.load_persisted_segments(dir, segments)?;
        Ok((index, cache))
    }
}

/// Memory lot M3: the prefix postings of a reopened index, left in the
/// hash-verified state file (kept open, so a later generation's garbage
/// collection cannot pull it away): per field and prefix, the file offset
/// of the first doc id and the doc id count.
///
/// The whole-file hash is checked once, at open; the file then stays open
/// for the life of the index. Each list's own digest, taken while those
/// same bytes were hashed at open, is checked on every read back, so bytes
/// changed afterwards (same size, `pread` succeeds) fail the read instead
/// of answering 200 with other documents or being re-encoded under a new
/// valid hash.
#[derive(Debug)]
pub(super) struct PrefixPostingsOnDisk {
    file: std::fs::File,
    path: PathBuf,
    regions: BTreeMap<String, BTreeMap<String, PrefixRegion>>,
    /// Recently read sets, bounded by `prefix_cache_budget()` bytes: a
    /// prefix that comes back (a birth year in a matchID link run) is
    /// not read and decoded again.
    cache: std::sync::Mutex<PrefixCache>,
    /// Test only: physical reads, injected faults, readers held back.
    #[cfg(test)]
    hooks: ReadHooks,
}

/// Where one prefix list sits in the state file, and the digest of its
/// bytes as hashed at open.
#[derive(Debug, Clone, Copy)]
struct PrefixRegion {
    at: u64,
    count: u64,
    digest: [u8; 16],
}

/// The first 16 bytes of a list's blake3 hash: enough to catch a changed
/// byte, half the resident size of the full hash.
fn region_digest(hasher: blake3::Hasher) -> [u8; 16] {
    let mut digest = [0u8; 16];
    digest.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
    digest
}

/// Byte budget of the on-disk prefix postings cache, per index:
/// `SURCH_PREFIX_CACHE_MB` (default 64; 0 disables it). An unreadable value
/// is logged and the default applies.
static PREFIX_CACHE_OVERRIDE: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(usize::MAX);

/// Test hook: the cache budget in MiB (`None` = `SURCH_PREFIX_CACHE_MB`).
pub fn set_prefix_cache_override(mb: Option<usize>) {
    PREFIX_CACHE_OVERRIDE.store(
        mb.map_or(usize::MAX, |mb| mb.min(usize::MAX - 1)),
        std::sync::atomic::Ordering::Relaxed,
    );
}

fn prefix_cache_budget() -> usize {
    let forced = PREFIX_CACHE_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed);
    if forced != usize::MAX {
        return forced.saturating_mul(1 << 20);
    }
    static BUDGET: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        const DEFAULT_MB: usize = 64;
        let mb = match std::env::var("SURCH_PREFIX_CACHE_MB") {
            Err(_) => DEFAULT_MB,
            Ok(value) => value.trim().parse::<usize>().unwrap_or_else(|_| {
                tracing::warn!(
                    target: "surch_index",
                    %value,
                    "SURCH_PREFIX_CACHE_MB is not a whole number of MiB; using {DEFAULT_MB}"
                );
                DEFAULT_MB
            }),
        };
        mb.saturating_mul(1 << 20)
    })
}

/// Test only: what the prefix reads did and what they are told to do.
#[cfg(test)]
#[derive(Debug, Default)]
struct ReadHooks {
    /// Physical reads of a list (`read_set` calls).
    reads: std::sync::atomic::AtomicUsize,
    /// The next reads panic (an unexpected failure, not an I/O error).
    panic: std::sync::atomic::AtomicBool,
    /// A read waits until this many slots were handed out, so a cohort of
    /// readers all hold the slot before its read ends.
    hold_until_slots: std::sync::atomic::AtomicUsize,
}

/// One read of a list: the set, or the typed failure every reader waiting
/// on that read gets (published once, so waiting readers fail with it
/// instead of each reading again). Round-7 P2: the failure carries the
/// [`PostingsReadError`] the API turns into its typed `prefix_read_error`
/// 500 instead of a caught panic.
type PrefixFill = std::result::Result<Arc<RoaringDocSet>, PostingsReadError>;

/// A cached set: filled once (concurrent misses on the same key wait for
/// the first reader instead of each reading the list), then shared.
type PrefixSlot = Arc<std::sync::OnceLock<PrefixFill>>;

#[derive(Debug)]
struct PrefixCacheEntry {
    slot: PrefixSlot,
    /// Bytes counted against the budget once the slot is filled (0 before).
    size: usize,
    tick: u64,
}

/// Least-recently-used sets keyed by field, then prefix (looked up by
/// `&str`, no allocation on a hit).
#[derive(Debug, Default)]
struct PrefixCache {
    sets: std::collections::HashMap<String, std::collections::HashMap<String, PrefixCacheEntry>>,
    bytes: usize,
    tick: u64,
    /// Test only: slots handed out (each lookup takes one).
    #[cfg(test)]
    slot_calls: usize,
}

impl PrefixCache {
    /// The slot of `(field, prefix)`, created empty on a miss.
    fn slot(&mut self, field: &str, prefix: &str) -> PrefixSlot {
        #[cfg(test)]
        {
            self.slot_calls += 1;
        }
        self.tick += 1;
        let tick = self.tick;
        if !self.sets.contains_key(field) {
            self.sets.insert(field.to_owned(), Default::default());
        }
        let prefixes = self.sets.get_mut(field).expect("field inserted above");
        if let Some(entry) = prefixes.get_mut(prefix) {
            entry.tick = tick;
            return Arc::clone(&entry.slot);
        }
        let slot = PrefixSlot::default();
        prefixes.insert(
            prefix.to_owned(),
            PrefixCacheEntry {
                slot: Arc::clone(&slot),
                size: 0,
                tick,
            },
        );
        slot
    }

    /// Counts a slot just filled by its reader, then evicts the least
    /// recently used sets until the budget holds. A set larger than a
    /// quarter of the budget is not kept.
    fn filled(&mut self, field: &str, prefix: &str, slot: &PrefixSlot, size: usize, budget: usize) {
        let Some(entry) = self
            .sets
            .get_mut(field)
            .and_then(|prefixes| prefixes.get_mut(prefix))
            .filter(|entry| Arc::ptr_eq(&entry.slot, slot) && entry.size == 0)
        else {
            return;
        };
        if size.saturating_mul(4) > budget {
            self.remove(field, prefix);
            return;
        }
        entry.size = size;
        self.bytes += size;
        while self.bytes > budget {
            // Only counted (filled) sets are evicted: a slot still being
            // filled stays, so a new reader of that key waits on the same
            // fill instead of starting a second read.
            let oldest = self
                .sets
                .iter()
                .flat_map(|(field, prefixes)| {
                    prefixes
                        .iter()
                        .filter(|(_, entry)| entry.size > 0)
                        .map(move |(prefix, entry)| (entry.tick, field, prefix))
                })
                .min()
                .map(|(_, field, prefix)| (field.clone(), prefix.clone()));
            let Some((field, prefix)) = oldest else {
                break;
            };
            self.remove(&field, &prefix);
        }
    }

    /// Drops `slot` if it is still the entry of `(field, prefix)` and holds
    /// a failed read (every reader of that read calls it; the first drops
    /// it, so the next lookup reads the list again).
    fn forget_failed(&mut self, field: &str, prefix: &str, slot: &PrefixSlot) {
        let failed = self
            .sets
            .get(field)
            .and_then(|prefixes| prefixes.get(prefix))
            .is_some_and(|entry| {
                Arc::ptr_eq(&entry.slot, slot) && entry.slot.get().is_some_and(|fill| fill.is_err())
            });
        if failed {
            self.remove(field, prefix);
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.sets.values().map(|prefixes| prefixes.len()).sum()
    }

    fn remove(&mut self, field: &str, prefix: &str) {
        if let Some(prefixes) = self.sets.get_mut(field) {
            if let Some(entry) = prefixes.remove(prefix) {
                self.bytes -= entry.size;
            }
            if prefixes.is_empty() {
                self.sets.remove(field);
            }
        }
    }

    #[cfg(test)]
    fn contains(&self, field: &str, prefix: &str) -> bool {
        self.sets
            .get(field)
            .and_then(|prefixes| prefixes.get(prefix))
            .is_some_and(|entry| entry.slot.get().is_some_and(|fill| fill.is_ok()))
    }
}

impl PrefixPostingsOnDisk {
    /// A list whose bytes no longer hash to the digest taken at open.
    fn changed(region: &PrefixRegion) -> std::io::Error {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!(
                "prefix list at offset {} changed since the index was opened",
                region.at
            ),
        )
    }

    /// The doc ids of `region` as one vector (re-encoding a list),
    /// checked against its digest.
    fn ids(&self, region: &PrefixRegion) -> std::io::Result<Vec<u32>> {
        let len = region
            .count
            .checked_mul(4)
            .and_then(|len| usize::try_from(len).ok())
            .ok_or_else(|| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, "region too large")
            })?;
        let mut buf = vec![0u8; len];
        read_exact_at(&self.file, &mut buf, region.at)?;
        let mut hasher = blake3::Hasher::new();
        hasher.update(&buf);
        if region_digest(hasher) != region.digest {
            return Err(Self::changed(region));
        }
        Ok(buf
            .as_chunks::<4>()
            .0
            .iter()
            .map(|bytes| u32::from_le_bytes(*bytes))
            .collect())
    }

    /// The ascending doc ids of `region`, read by 256 KiB blocks straight
    /// into the set (no copy of the whole list next to it), checked
    /// against its digest before the set is handed out.
    fn read_set(&self, region: &PrefixRegion) -> std::io::Result<RoaringDocSet> {
        #[cfg(test)]
        self.read_hook();
        const BLOCK_IDS: u64 = 1 << 16;
        let count = region.count;
        let mut set = RoaringDocSet::default();
        let mut hasher = blake3::Hasher::new();
        let mut buf = vec![0u8; (BLOCK_IDS.min(count) as usize) * 4];
        let mut done = 0u64;
        while done < count {
            let take = BLOCK_IDS.min(count - done) as usize;
            let bytes = &mut buf[..take * 4];
            read_exact_at(&self.file, bytes, region.at + done * 4)?;
            hasher.update(bytes);
            for chunk in bytes.as_chunks::<4>().0 {
                set.insert(u32::from_le_bytes(*chunk));
            }
            done += take as u64;
        }
        if region_digest(hasher) != region.digest {
            return Err(Self::changed(region));
        }
        Ok(set)
    }

    /// Test only: count the read, hold it until the expected readers hold
    /// the slot, and fail it if told to.
    #[cfg(test)]
    fn read_hook(&self) {
        use std::sync::atomic::Ordering;
        self.hooks.reads.fetch_add(1, Ordering::SeqCst);
        let hold = self.hooks.hold_until_slots.load(Ordering::SeqCst);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .slot_calls
            < hold
        {
            assert!(
                std::time::Instant::now() < deadline,
                "readers never arrived"
            );
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        if self.hooks.panic.load(Ordering::SeqCst) {
            panic!("injected read panic");
        }
    }

    /// [`Self::read_set`], a failure being a storage fault: a failed or
    /// changed read of the hash-verified file is never "no document holds
    /// the prefix", so it is the typed [`PostingsReadError`] — a changed
    /// list is [`PostingsReadError::Corrupt`], a failed `pread` the
    /// [`PostingsReadError::Io`] (round-7 P2: the API answers its
    /// `prefix_read_error` 500 for both, instead of the panic layer's
    /// generic one).
    fn read_checked(
        &self,
        region: &PrefixRegion,
    ) -> std::result::Result<RoaringDocSet, PostingsReadError> {
        self.read_set(region).map_err(|error| {
            if error.kind() == std::io::ErrorKind::InvalidData {
                PostingsReadError::Corrupt
            } else {
                PostingsReadError::Io
            }
        })
    }

    pub(super) fn has_field(&self, field: &str) -> bool {
        self.regions.contains_key(field)
    }

    pub(super) fn postings_count(&self, field: &str, prefix: &str) -> u64 {
        self.regions
            .get(field)
            .and_then(|regions| regions.get(prefix))
            .map_or(0, |region| region.count)
    }

    /// Checked form of [`Self::get`] (round-7 P2): `None` when no list of
    /// `field` holds `prefix` (no document can match it), `Some(Err)` when
    /// the list itself could not be read — the caller answers the typed 500
    /// rather than declining to a wrong answer.
    pub(super) fn get_checked(
        &self,
        field: &str,
        prefix: &str,
    ) -> Option<std::result::Result<Arc<RoaringDocSet>, PostingsReadError>> {
        let region = *self.regions.get(field)?.get(prefix)?;
        let budget = prefix_cache_budget();
        if budget == 0 {
            return Some(self.read_checked(&region).map(Arc::new));
        }
        let slot = self
            .cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .slot(field, prefix);
        let mut filled_here = None;
        let fill = slot
            .get_or_init(|| {
                // Any failure of the read, a panic included, is published to
                // the readers of this slot: none of them reads again, and the
                // slot then leaves the cache (no uncounted empty entries).
                let read = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    self.read_checked(&region).map(|set| {
                        let set = Arc::new(set);
                        (set.memory_bytes(), set)
                    })
                }));
                match read {
                    Ok(Ok((size, set))) => {
                        filled_here = Some(size);
                        Ok(set)
                    }
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(PostingsReadError::Io),
                }
            })
            .clone();
        match fill {
            Ok(set) => {
                if let Some(size) = filled_here {
                    self.cache
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .filled(field, prefix, &slot, size, budget);
                }
                Some(Ok(set))
            }
            Err(error) => {
                // Every reader of this read fails with it, and the failed
                // slot leaves the cache: the next lookup reads the list again.
                self.cache
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .forget_failed(field, prefix, &slot);
                Some(Err(error))
            }
        }
    }

    /// Infallible form of [`Self::get_checked`], for the readers that cannot
    /// answer an error (prefix sort keys, memory accounting): a failed read
    /// is a storage fault, answered as the router's generic 500.
    pub(super) fn get(&self, field: &str, prefix: &str) -> Option<Arc<RoaringDocSet>> {
        self.get_checked(field, prefix).map(|read| {
            read.unwrap_or_else(|error| {
                panic!(
                    "{}: prefix postings {field}:{prefix} unreadable: {error:?}",
                    self.path.display()
                )
            })
        })
    }

    pub(super) fn to_heap(&self) -> Result<BTreeMap<String, BTreeMap<String, RoaringDocSet>>> {
        let mut heap = BTreeMap::new();
        for (field, prefixes) in &self.regions {
            let mut sets = BTreeMap::new();
            for (prefix, region) in prefixes {
                let set = self
                    .read_set(region)
                    .map_err(|error| PersistError::io(&self.path, error))?;
                sets.insert(prefix.clone(), set);
            }
            heap.insert(field.clone(), sets);
        }
        Ok(heap)
    }

    /// The `encode_index_state` bytes of these postings, read back from disk.
    pub(super) fn encode(&self, out: &mut FramedWriter) -> Result<()> {
        out.put_u64(self.regions.len() as u64)?;
        for (field, prefixes) in &self.regions {
            out.put_str(field)?;
            out.put_u64(prefixes.len() as u64)?;
            for (prefix, region) in prefixes {
                out.put_str(prefix)?;
                let ids = self
                    .ids(region)
                    .map_err(|error| PersistError::io(&self.path, error))?;
                out.put_u32s(&ids)?;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn read_exact_at(file: &std::fs::File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, at)
}

#[cfg(not(unix))]
fn read_exact_at(_file: &std::fs::File, _buf: &mut [u8], _at: u64) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "prefix postings on disk need pread",
    ))
}

/// Why a distinct-values field-stats recompute refused to run, or failed
/// midway. On `Err` the caller must NOT commit the returned descriptors
/// (there are none): segment files already written under fresh ids are
/// orphans the next open collects, and the previously committed manifest
/// still names the untouched files — the index stays consistent.
#[derive(Debug, thiserror::Error)]
pub enum DistinctStatsError {
    #[error("field {0:?} is not declared in the index mapping")]
    UnknownField(String),
    #[error("field {field:?} is outside the distinct-stats guard: {reason}")]
    OutOfGuard { field: String, reason: String },
    #[error("no target field given")]
    NoTargetFields,
    #[error("field {0:?} has no recorded field statistics in any segment")]
    NoStatsRecorded(String),
    #[error(
        "field {field:?} in segment {segment:?} carries a norms column, \
         contradicting the mapping guard"
    )]
    NormsColumnPresent { field: String, segment: String },
    #[error(transparent)]
    Persist(#[from] PersistError),
}

/// Per-segment outcome of a distinct-values recompute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentDistinctStatsReport {
    pub segment_file: String,
    pub old_total_terms: u64,
    pub new_total_terms: u64,
    /// Persisted `doc_count` of this segment; carried through unchanged.
    pub doc_count: u64,
    pub distinct_terms: u64,
    pub rewritten: bool,
}

/// Per-field outcome of a distinct-values recompute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldDistinctStatsReport {
    pub field: String,
    pub old_total_terms: u64,
    pub new_total_terms: u64,
    /// Σ of the persisted per-segment `doc_count`s; never rewritten here.
    pub doc_count: u64,
    pub distinct_terms_scanned: u64,
    pub segments: Vec<SegmentDistinctStatsReport>,
}

/// Whole-run outcome of [`recompute_distinct_field_stats`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DistinctStatsReport {
    pub dry_run: bool,
    pub fields: Vec<FieldDistinctStatsReport>,
}

fn guard_distinct_field(
    mapping: &crate::mapping::IndexMapping,
    field: &str,
) -> Result<(), DistinctStatsError> {
    let resolved = mapping
        .resolve_field(field)
        .ok_or_else(|| DistinctStatsError::UnknownField(field.to_owned()))?;
    if resolved.field_type != crate::mapping::FieldType::Keyword {
        return Err(DistinctStatsError::OutOfGuard {
            field: field.to_owned(),
            reason: format!("type is {:?}, not keyword", resolved.field_type.as_str()),
        });
    }
    if resolved.norms_enabled() {
        return Err(DistinctStatsError::OutOfGuard {
            field: field.to_owned(),
            reason: "norms are enabled".to_owned(),
        });
    }
    Ok(())
}

/// Σdf over the LIVE documents of `segment` for `field`, plus the number
/// of distinct terms scanned. Postings hold at most one entry per
/// (term, document), so counting live entries is exactly
/// `Σ_docs |distinct terms(doc)|` on the normalized forms — the C.2
/// counter (`distinct_term_docs` in `merge_term_dictionaries_filtered`),
/// minus the terms of tombstoned documents. The all-live fast path sums
/// the metadata dfs without reading any postings payload.
fn live_distinct_df(
    segment: &Segment,
    field: &str,
    dir: &Path,
) -> Result<(u64, u64), DistinctStatsError> {
    let corrupt = |reason: String| DistinctStatsError::Persist(PersistError::corrupt(dir, reason));
    let all_live =
        segment.unpurged_dead == 0 && segment.live_docs.count() == segment.doc_count as usize;
    if all_live {
        let pairs = segment.terms.term_doc_freqs(field).ok_or_else(|| {
            corrupt(format!(
                "term doc-freq table for field {field:?} is unreadable"
            ))
        })?;
        let sum = pairs
            .iter()
            .fold(0u64, |acc, (_, df)| acc.saturating_add(*df));
        return Ok((sum, pairs.len() as u64));
    }
    let mut sum = 0u64;
    let mut scanned = 0u64;
    for term in segment.terms.terms(field) {
        scanned = scanned.saturating_add(1);
        let doc_ids: Vec<u32> = if segment.terms.disk_backed() {
            segment
                .terms
                .decode_from_segment_checked(field, &term)
                .map_err(|error| {
                    corrupt(format!(
                        "postings decode for {field:?}/{term:?} failed: {error:?}"
                    ))
                })?
                .ok_or_else(|| {
                    corrupt(format!(
                        "term {term:?} missing from field {field:?} postings"
                    ))
                })?
                .0
        } else {
            segment
                .terms
                .postings_with_block_metas_checked(field, &term)
                .map_err(|error| {
                    corrupt(format!(
                        "postings decode for {field:?}/{term:?} failed: {error:?}"
                    ))
                })?
                .ok_or_else(|| {
                    corrupt(format!(
                        "term {term:?} missing from field {field:?} postings"
                    ))
                })?
                .doc_ids()
                .to_vec()
        };
        for global in doc_ids {
            let local = global.checked_sub(segment.doc_base).ok_or_else(|| {
                corrupt(format!(
                    "posting of {field:?}/{term:?} points outside its segment"
                ))
            })?;
            if segment.live_docs.contains(local) {
                sum = sum.saturating_add(1);
            }
        }
    }
    Ok((sum, scanned))
}

/// Recompute `total_terms` as Σdf (distinct terms per live document) for
/// the given keyword no-norms fields in every segment of `dir`, and
/// persist the corrected statistics.
///
/// Semantics (S3 correctif C.1/C.2): the new `total_terms` of a segment
/// is the Σdf of its live postings, so intra-document normalized-form
/// collisions count once. `doc_count` is carried through UNCHANGED: the
/// persisted counter already matches the builder (one increment per
/// present document, empty-keyword docs included — duplicates only ever
/// inflated `total_terms`), and the postings-derived distinct-doc count
/// would diverge on segments without the synthesized `""` posting
/// (format v1, which the api rebuilds from `_source` at open anyway).
/// For the same reason a v1 segment's recomputed total can undercount
/// empty-only documents by their number — the report shows the exact
/// per-segment values.
///
/// Persistence: a segment whose total changes is re-encoded under a
/// FRESH `seg-<id>.seg` name (same `SEGM` serialization and format
/// version it was read with; `.pst`/`.sub` descriptors reused verbatim),
/// id drawn from `next_file_id`. The caller commits the returned
/// descriptors (manifest) last; until then the new files are orphans and
/// a failure leaves the previously committed index untouched. Running
/// the recompute twice rewrites nothing the second time (Σdf of Σdf),
/// and `dry_run` writes nothing and consumes no ids.
pub fn recompute_distinct_field_stats(
    dir: &Path,
    segments: &[PersistedSegment],
    mapping: &crate::mapping::IndexMapping,
    fields: &[String],
    next_file_id: &mut u64,
    dry_run: bool,
) -> Result<(Vec<PersistedSegment>, DistinctStatsReport), DistinctStatsError> {
    if segments.is_empty() {
        return Err(DistinctStatsError::Persist(PersistError::corrupt(
            dir,
            "an index manifest must list at least one segment",
        )));
    }
    if fields.is_empty() {
        return Err(DistinctStatsError::NoTargetFields);
    }
    for field in fields {
        guard_distinct_field(mapping, field)?;
    }

    struct FieldAcc {
        old_total: u64,
        new_total: u64,
        doc_count: u64,
        scanned: u64,
        has_stats: bool,
        segments: Vec<SegmentDistinctStatsReport>,
    }
    let mut accs: Vec<FieldAcc> = fields
        .iter()
        .map(|_| FieldAcc {
            old_total: 0,
            new_total: 0,
            doc_count: 0,
            scanned: 0,
            has_stats: false,
            segments: Vec::new(),
        })
        .collect();

    let mut updated: Vec<PersistedSegment> = segments.to_vec();
    for (seg_idx, persisted) in segments.iter().enumerate() {
        let (mut segment, version) = decode_segment(dir, persisted)?;
        let mut seg_changed = false;
        for (field_idx, field) in fields.iter().enumerate() {
            let Some(stats) = segment.field_stats.get(field) else {
                continue;
            };
            if !stats.doc_len_dense.is_empty() || stats.min_doc_len > 0 {
                return Err(DistinctStatsError::NormsColumnPresent {
                    field: field.clone(),
                    segment: persisted.meta.name.clone(),
                });
            }
            let (old_total, doc_count) = (stats.total_terms, stats.doc_count);
            let (new_total, terms) = live_distinct_df(&segment, field, dir)?;
            let rewritten = !dry_run && new_total != old_total;
            if rewritten {
                segment
                    .field_stats
                    .get_mut(field)
                    .expect("stats just read")
                    .total_terms = new_total;
                seg_changed = true;
            }
            let acc = &mut accs[field_idx];
            acc.old_total = acc.old_total.saturating_add(old_total);
            acc.new_total = acc.new_total.saturating_add(new_total);
            acc.doc_count = acc.doc_count.saturating_add(doc_count);
            acc.scanned = acc.scanned.saturating_add(terms);
            acc.has_stats = true;
            acc.segments.push(SegmentDistinctStatsReport {
                segment_file: persisted.meta.name.clone(),
                old_total_terms: old_total,
                new_total_terms: new_total,
                doc_count,
                distinct_terms: terms,
                rewritten,
            });
        }
        if seg_changed {
            let id = *next_file_id;
            *next_file_id += 1;
            let meta = write_framed_file(
                dir,
                &format!("seg-{id:08}.seg"),
                SEGMENT_KIND,
                version,
                |out| encode_segment(&segment, &segment.live_docs, version, out),
            )?;
            updated[seg_idx] = PersistedSegment {
                meta,
                postings: persisted.postings.clone(),
                subfields: persisted.subfields.clone(),
            };
        }
    }

    let mut report_fields = Vec::with_capacity(fields.len());
    for (field, acc) in fields.iter().zip(accs) {
        if !acc.has_stats {
            return Err(DistinctStatsError::NoStatsRecorded(field.clone()));
        }
        report_fields.push(FieldDistinctStatsReport {
            field: field.clone(),
            old_total_terms: acc.old_total,
            new_total_terms: acc.new_total,
            doc_count: acc.doc_count,
            distinct_terms_scanned: acc.scanned,
            segments: acc.segments,
        });
    }
    Ok((
        updated,
        DistinctStatsReport {
            dry_run,
            fields: report_fields,
        },
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::{AnalyzerName, FieldMapping, FieldPrefixes, FieldType, IndexMapping};
    use surch_store::persist::atomic_replace_framed;

    const STATE_KIND: [u8; 4] = *b"TIDX";

    fn scratch(tag: &str) -> crate::test_scratch::Scratch {
        crate::test_scratch::Scratch::new(tag)
    }

    fn mapping() -> IndexMapping {
        let mut subfields = BTreeMap::new();
        subfields.insert(
            "raw".to_owned(),
            FieldMapping::new(FieldType::Keyword, None).with_normalizer(Some(AnalyzerName::Norm)),
        );
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "NOM",
            FieldMapping::new(FieldType::Text, Some(AnalyzerName::Norm)).with_subfields(subfields),
        );
        mapping.set_field_mapping(
            "PRENOM",
            FieldMapping::new(FieldType::Text, Some(AnalyzerName::Standard))
                .with_index_prefixes(Some(FieldPrefixes::defaults())),
        );
        mapping.set_field_mapping("BODY", FieldMapping::new(FieldType::Text, None));
        mapping
    }

    const NAMES: [&str; 5] = ["Dupont", "Martin", "Bernard", "Petit Durand", "Dupré"];
    const FIRST: [&str; 4] = ["Marie", "Jean", "Mariette", "Paul"];

    /// Three chunks: 5 000 docs (high-df `commun` -> roaring side table),
    /// 700 docs, then a 300-doc tail sealed by the final refresh.
    fn build(disk_enabled: bool) -> DocumentIndex {
        let mapping = mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_postings_disk_enabled(disk_enabled);
        index.set_merge_fanin_override(0);
        let mut next = 0u32;
        for chunk in [5_000u32, 700, 300] {
            let docs: Vec<(u32, Vec<(String, String)>)> = (next..next + chunk)
                .map(|doc_id| {
                    let i = doc_id as usize;
                    (
                        doc_id,
                        vec![
                            ("NOM".to_owned(), NAMES[i % NAMES.len()].to_owned()),
                            ("PRENOM".to_owned(), FIRST[i % FIRST.len()].to_owned()),
                            ("BODY".to_owned(), format!("commun doc{}", i % 97)),
                        ],
                    )
                })
                .collect();
            next += chunk;
            index
                .add_documents_with_mapping_deferred(docs, &mapping)
                .expect("chunk indexes");
            index.maybe_flush_by_budget().unwrap();
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        index
    }

    fn fingerprint(index: &DocumentIndex) -> Vec<String> {
        let mut out = vec![
            format!("segments={}", index.segment_count()),
            format!("live={}", index.live_doc_count()),
            format!("doc_ids={:?}", index.doc_ids()),
            format!("disk={}", index.postings_disk_backed()),
            format!("prefix={:?}", index.prefix_postings_map()),
            format!("raw={:?}", index.subfield_projection("NOM.raw")),
            format!("codec={:?}", index.postings_codec_stats()),
        ];
        for field in ["NOM", "NOM.raw", "PRENOM", "BODY"] {
            out.push(format!(
                "{field} stats={:?}",
                index.field_stats_aggregated(field)
            ));
            for (base, stats) in index.field_stats_segments(field) {
                out.push(format!(
                    "{field}@{base} doc_len={:?}",
                    stats.doc_len_dense()
                ));
            }
        }
        let probes = [
            ("NOM", "dupont"),
            ("NOM", "durand"),
            ("NOM", "dupre"),
            ("NOM.raw", "petit durand"),
            ("PRENOM", "marie"),
            ("PRENOM", "jean"),
            ("BODY", "commun"),
            ("BODY", "doc42"),
            ("BODY", "absent"),
        ];
        for (field, term) in probes {
            out.push(format!(
                "{field}:{term} ids={:?} decoded={:?}",
                index.term_doc_ids(field, term),
                index.decode_from_segment(field, term)
            ));
        }
        out
    }

    fn persist(
        index: &DocumentIndex,
        dir: &Path,
        cache: &SegmentPersistCache,
        next: &mut u64,
    ) -> (Vec<PersistedSegment>, SegmentPersistCache) {
        let (segments, cache) = index.persist_segments(dir, cache, next).expect("persist");
        atomic_replace_framed(dir, "STATE", STATE_KIND, 1, |out| {
            index.encode_index_state(out)
        })
        .expect("state");
        (segments, cache)
    }

    fn reopen(
        dir: &Path,
        segments: &[PersistedSegment],
    ) -> Result<(DocumentIndex, SegmentPersistCache)> {
        let mut state = FramedReader::open(&dir.join("STATE"), STATE_KIND, 1)?;
        let reopened = DocumentIndex::open_persisted(dir, segments, &mut state)?;
        state.finish()?;
        Ok(reopened)
    }

    #[cfg(unix)]
    mod merge_integrity {
        use super::*;

        fn fixture(resident_descriptors: bool) -> DocumentIndex {
            let mut index = DocumentIndex::new();
            index.set_flush_budget_bytes_override(Some(1));
            index.set_postings_disk_enabled(true);
            index.set_merge_fanin_override(0);
            index.set_merge_max_docs_override(None);
            if resident_descriptors {
                index.set_p2_integrity_max_bytes_for_test(0);
            }
            for first in [0, 512] {
                let docs = (first..first + 512)
                    .map(|id| {
                        let body = if first == 0 {
                            "commun unique"
                        } else {
                            "commun"
                        };
                        (
                            id,
                            vec![
                                ("BODY".to_owned(), body.to_owned()),
                                ("NOM".to_owned(), "Martin".to_owned()),
                            ],
                        )
                    })
                    .collect::<Vec<_>>();
                index
                    .add_documents_with_mapping_deferred(docs, &mapping())
                    .unwrap();
                index.maybe_flush_by_budget().unwrap();
            }
            assert_eq!(index.segment_count(), 3);
            index
        }

        fn abort(fault: &str) {
            let dir = scratch(fault);
            let resident = matches!(fault, "count" | "payload" | "sentinel");
            let mut index = fixture(resident);
            let expected = fingerprint(&index);
            let (files, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut 1);
            let snapshot = || {
                std::fs::read_dir(&dir)
                    .unwrap()
                    .map(|entry| {
                        let path = entry.unwrap().path();
                        let bytes = std::fs::read(&path).unwrap();
                        (path, bytes)
                    })
                    .collect::<BTreeMap<_, _>>()
            };
            let original = snapshot();
            // Committed files are hard links. Give only the merge reader a
            // damaged copy, so the test itself never edits the generation.
            let _own_files = crate::spill::own_files::OwnFiles::new();
            let mut copy = fixture(resident);
            let source = Arc::make_mut(&mut copy.segments[1]);
            match fault {
                "subfield" | "code" => {
                    let path = source
                        .subfield_segment
                        .as_ref()
                        .unwrap()
                        .test_path()
                        .unwrap();
                    let disk = source.subfield_values["NOM.raw"].disk.unwrap();
                    let mut bytes = std::fs::read(path).unwrap();
                    if fault == "code" {
                        bytes[disk.codes_base as usize] = 42;
                    } else {
                        bytes.truncate(disk.codes_base as usize);
                    }
                    std::fs::write(path, bytes).unwrap();
                }
                _ => source.terms.test_damage_merge_source(fault),
            }
            std::mem::swap(&mut index.segments[1], &mut copy.segments[1]);
            let sources = index.segments.to_vec();
            index.set_merge_fanin_override(2);
            let error = index.maybe_merge_after_seal().unwrap_err();
            use crate::document_index::MergeError;
            match fault {
                "subfield" | "code" => assert!(matches!(error, MergeError::Subfield(_))),
                "sentinel" => assert!(matches!(
                    error,
                    MergeError::Postings {
                        error: crate::postings::PostingsReadError::MissingCoverage,
                        ..
                    }
                )),
                _ => assert!(matches!(error, MergeError::Postings { .. })),
            }
            assert!(index
                .persist_segments(&dir, &SegmentPersistCache::default(), &mut 100)
                .is_err());
            assert_eq!(
                index.segment_count(),
                sources.len(),
                "published after {fault}"
            );
            assert!(sources
                .iter()
                .zip(index.segments.iter())
                .all(|(a, b)| Arc::ptr_eq(a, b)));
            std::mem::swap(&mut index.segments[1], &mut copy.segments[1]);
            assert_eq!(fingerprint(&index), expected);
            assert_eq!(snapshot(), original);
            assert_eq!(fingerprint(&reopen(&dir, &files).unwrap().0), expected);
            index.merge_retry.as_mut().unwrap().retry_at = std::time::Instant::now();
            index.maybe_merge_after_seal().unwrap();
            assert_eq!(index.segment_count(), 2);
            assert_eq!(
                index
                    .decode_from_segment_checked("BODY", "commun")
                    .unwrap()
                    .unwrap()
                    .0,
                (0..1024).collect::<Vec<_>>()
            );
            std::fs::remove_dir_all(dir).unwrap();
        }

        #[test]
        fn descriptor_corrupt() {
            abort("descriptor");
        }
        #[test]
        fn payload_truncated() {
            abort("payload");
        }
        #[test]
        fn late_block_corrupt() {
            abort("late");
        }
        #[test]
        fn late_block_decode_error() {
            abort("decode");
        }
        #[test]
        fn corrupted_block_directory() {
            abort("directory");
        }
        #[test]
        fn read_failed() {
            abort("read");
        }
        #[test]
        fn segment_missing() {
            abort("missing");
        }
        #[test]
        fn count_hides_suffix() {
            abort("count");
        }
        #[test]
        fn sentinel_with_nonzero_count_aborts_merge() {
            abort("sentinel");
        }
        #[test]
        fn spilled_column_unreadable() {
            abort("subfield");
        }
        #[test]
        fn spilled_code_invalid() {
            abort("code");
        }

        #[test]
        fn permanent_fault_defers_cascade_across_budget_seals() {
            let mut index = fixture(false);
            let good = index.segments[1].clone();
            Arc::make_mut(&mut index.segments[1])
                .terms
                .test_remove_postings_segment();
            index.set_merge_fanin_override(2);
            let fault = index.maybe_merge_after_seal().unwrap_err();
            // Keep the test independent of scheduling and disk speed.
            let retry = index.merge_retry.as_mut().unwrap();
            assert_eq!(retry.delay.as_secs(), 1);
            retry.retry_at += std::time::Duration::from_secs(600);
            let deadline = retry.retry_at;
            for id in 1024..1028 {
                index
                    .add_documents_with_mapping_deferred(
                        vec![(id, vec![("BODY".to_owned(), "commun".to_owned())])],
                        &mapping(),
                    )
                    .unwrap();
                // The seal succeeds without re-running the failed compaction.
                index.maybe_flush_by_budget().unwrap();
                assert!(index.merge_pending());
                assert_eq!(
                    index.materialize_terms_and_finalize_postings(),
                    Err(fault.clone())
                );
                assert_eq!(index.merge_retry.as_ref().unwrap().retry_at, deadline);
            }
            assert_eq!(index.segment_count(), 7);
            for seconds in [2, 4, 8, 16, 32, 60, 60] {
                index.merge_retry.as_mut().unwrap().retry_at = std::time::Instant::now();
                assert_eq!(index.maybe_merge_after_seal(), Err(fault.clone()));
                assert_eq!(index.merge_retry.as_ref().unwrap().delay.as_secs(), seconds);
            }
            index.segments[1] = good;
            assert!(index.materialize_terms_and_finalize_postings().is_err());
            index.merge_retry.as_mut().unwrap().retry_at = std::time::Instant::now();
            index.materialize_terms_and_finalize_postings().unwrap();
            assert!(!index.merge_pending());
            assert_eq!(index.live_doc_count(), 1028);
        }

        #[test]
        fn later_failure_rolls_back_an_entire_cascade() {
            let mut index = fixture(false);
            // A size cap selects two independent runs, leftmost first.
            for first in [1024, 1536] {
                let docs = (first..first + 512)
                    .map(|id| (id, vec![("BODY".to_owned(), "commun".to_owned())]))
                    .collect::<Vec<_>>();
                index
                    .add_documents_with_mapping_deferred(docs, &mapping())
                    .unwrap();
                index.maybe_flush_by_budget().unwrap();
            }
            let good = index.segments[3].clone();
            Arc::make_mut(&mut index.segments[3])
                .terms
                .test_remove_postings_segment();
            index.set_merge_max_docs_override(Some(1024));
            index.set_merge_fanin_override(2);
            let original = index.segments.to_vec();
            assert!(index.materialize_terms_and_finalize_postings().is_err());
            assert_eq!(index.segment_count(), original.len());
            assert!(original[..4]
                .iter()
                .zip(index.segments.iter())
                .all(|(a, b)| Arc::ptr_eq(a, b)));
            index.segments[3] = good;
            index.merge_retry.as_mut().unwrap().retry_at = std::time::Instant::now();
            index.materialize_terms_and_finalize_postings().unwrap();
            assert_eq!(index.segment_count(), 3);
            assert!(!index.merge_pending());
        }

        #[test]
        fn short_spills_cannot_be_zero_extended_at_publication() {
            let _own_files = crate::spill::own_files::OwnFiles::new();
            for subfield in [false, true] {
                let dir = scratch("short-spill");
                let index = fixture(false);
                let segment = &index.segments[1];
                let path = if subfield {
                    segment
                        .subfield_segment
                        .as_ref()
                        .unwrap()
                        .test_path()
                        .unwrap()
                        .to_owned()
                } else {
                    match postings_file_for_persist(&segment.terms).unwrap().unwrap() {
                        Stored::File { path, .. } => path.to_owned(),
                        Stored::Bytes(_) => panic!("a file of its own"),
                    }
                };
                std::fs::write(&path, []).unwrap();
                assert!(index
                    .persist_segments(&dir, &SegmentPersistCache::default(), &mut 1)
                    .is_err());
                assert_eq!(std::fs::metadata(path).unwrap().len(), 0);
                std::fs::remove_dir_all(dir).unwrap();
            }
        }

        #[test]
        fn absent_term_keeps_every_document() {
            let mut index = fixture(false);
            index.set_merge_fanin_override(2);
            index.maybe_merge_after_seal().unwrap();
            assert_eq!(index.segment_count(), 2);
            for (term, count) in [("commun", 1024), ("unique", 512)] {
                assert_eq!(
                    index
                        .decode_from_segment_checked("BODY", term)
                        .unwrap()
                        .unwrap()
                        .0,
                    (0..count).collect::<Vec<_>>()
                );
            }
            assert_eq!(index.live_doc_count(), 1024);
        }
    }

    #[test]
    fn a_zero_only_norms_column_reopens_empty() {
        assert!(reopened_doc_len_column(vec![0; 4096]).is_empty());
        assert!(reopened_doc_len_column(Vec::new()).is_empty());
        assert_eq!(reopened_doc_len_column(vec![0, 7, 0]), vec![0, 7, 0]);
    }

    #[test]
    fn multi_segment_round_trip_ram_and_disk_modes() {
        for disk_enabled in [false, true] {
            let dir = scratch(if disk_enabled { "disk" } else { "ram" });
            let index = build(disk_enabled);
            assert!(
                index.segment_count() >= 3,
                "test needs a multi-segment index"
            );
            let mut next = 1;
            let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
            let before = fingerprint(&index);
            drop(index);

            let (reopened, cache) = reopen(&dir, &segments).expect("reopen");
            assert_eq!(
                fingerprint(&reopened),
                before,
                "disk_enabled={disk_enabled}"
            );

            // Already-persisted segments are recognised, never rewritten.
            let id_before = next;
            let (again, _) = reopened
                .persist_segments(&dir, &cache, &mut next)
                .expect("re-persist");
            assert_eq!(next, id_before);
            assert_eq!(again, segments);
            drop(reopened);
            // Dropping a reopened index must not unlink its persisted files.
            for file in segments.iter().flat_map(PersistedSegment::files) {
                assert!(dir.join(&file.name).exists(), "{} vanished", file.name);
            }
            std::fs::remove_dir_all(&dir).unwrap();
        }
    }

    fn flat_prefixes(
        map: &BTreeMap<String, BTreeMap<String, RoaringDocSet>>,
    ) -> Vec<(String, String, Vec<u32>)> {
        map.iter()
            .flat_map(|(field, prefixes)| {
                prefixes
                    .iter()
                    .map(move |(prefix, set)| (field.clone(), prefix.clone(), set.iter().collect()))
            })
            .collect()
    }

    /// Memory lot M3: the read cache shares one slot per key, keeps at most
    /// its byte budget and evicts the least recently used set first.
    #[test]
    fn prefix_cache_stays_within_its_budget_and_evicts_the_oldest() {
        let set = |base: u32| RoaringDocSet::from_sorted(&(base..base + 100).collect::<Vec<_>>());
        let size = set(0).memory_bytes();
        let budget = size * 4;
        let mut cache = PrefixCache::default();
        let fill = |cache: &mut PrefixCache, prefix: &str, base: u32, budget: usize| {
            let slot = cache.slot("F", prefix);
            assert!(
                slot.set(Ok(Arc::new(set(base)))).is_ok(),
                "{prefix} filled once"
            );
            cache.filled("F", prefix, &slot, size, budget);
        };
        // Concurrent misses on one key share the slot the first one fills.
        let first = cache.slot("F", "a");
        assert!(Arc::ptr_eq(&first, &cache.slot("F", "a")));
        assert!(first.set(Ok(Arc::new(set(0)))).is_ok());
        cache.filled("F", "a", &first, size, budget);
        for (i, prefix) in ["b", "c", "d"].iter().enumerate() {
            fill(&mut cache, prefix, (i as u32 + 1) * 1000, budget);
        }
        assert_eq!(cache.bytes, size * 4);
        // "a" is used again, so "b" is the oldest when "e" comes in.
        let _ = cache.slot("F", "a");
        fill(&mut cache, "e", 9000, budget);
        assert!(cache.bytes <= budget);
        assert!(!cache.contains("F", "b"), "oldest evicted");
        for prefix in ["a", "c", "d", "e"] {
            assert!(cache.contains("F", prefix), "{prefix} kept");
        }
        let e = cache.slot("F", "e");
        assert_eq!(
            e.get()
                .expect("filled")
                .as_ref()
                .expect("read")
                .iter()
                .collect::<Vec<_>>(),
            (9000..9100).collect::<Vec<_>>()
        );
        // A set larger than a quarter of the budget is never kept.
        fill(&mut cache, "big", 0, size * 3);
        assert!(!cache.contains("F", "big"));
        // A failed read is published in its slot (readers waiting on it get
        // the failure), never counted, and dropped: the next lookup reads again.
        let failed = cache.slot("F", "z");
        assert!(failed.set(Err(PostingsReadError::Corrupt)).is_ok());
        assert!(!cache.contains("F", "z"));
        let entries = cache.len();
        cache.forget_failed("F", "z", &failed);
        assert_eq!(cache.len(), entries - 1);
        assert!(!Arc::ptr_eq(&failed, &cache.slot("F", "z")), "a fresh slot");
        // A slot still being filled is never the one evicted.
        let filling = cache.slot("F", "w");
        fill(&mut cache, "v", 20_000, budget);
        fill(&mut cache, "u", 30_000, budget);
        fill(&mut cache, "t", 40_000, budget);
        fill(&mut cache, "s", 50_000, budget);
        assert!(
            Arc::ptr_eq(&filling, &cache.slot("F", "w")),
            "filling slot kept"
        );
        // A slot evicted while being filled is not counted when it lands.
        let stale = cache.slot("F", "y");
        cache.remove("F", "y");
        assert!(stale.set(Ok(Arc::new(set(0)))).is_ok());
        let bytes = cache.bytes;
        cache.filled("F", "y", &stale, size, budget);
        assert_eq!(cache.bytes, bytes);
        assert!(!cache.contains("F", "y"));
    }

    /// Memory lot M3: prefix postings left in the state file answer, encode
    /// and materialize exactly like the heap ones.
    #[cfg(unix)]
    #[test]
    fn prefix_postings_left_on_disk_read_back_like_the_heap() {
        let dir = scratch("prefix-disk");
        let index = build(false);
        let mut next = 1;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        let heap = flat_prefixes(index.prefix_postings_map());
        assert!(heap.len() > 4, "the test index must carry prefix postings");
        let state_path = dir.join("STATE");
        let open_on_disk = || {
            let mut state = FramedReader::open(&state_path, STATE_KIND, 1).unwrap();
            let (reopened, _) =
                DocumentIndex::open_persisted_with(&dir, &segments, &mut state, Some(&state_path))
                    .unwrap();
            state.finish().unwrap();
            reopened
        };

        let mut reopened = open_on_disk();
        assert!(reopened.prefix_postings_on_disk());
        assert!(reopened.prefix_postings_map().is_empty());
        assert!(reopened.field_has_prefix_postings("PRENOM"));
        assert!(!reopened.field_has_prefix_postings("NOM"));
        for (field, prefix, ids) in &heap {
            let got = reopened
                .prefix_postings(field, prefix)
                .expect("listed prefix");
            assert_eq!(&got.iter().collect::<Vec<_>>(), ids, "{field}:{prefix}");
        }
        // A second pass is served by the read cache, with the same sets.
        for (field, prefix, ids) in &heap {
            let got = reopened
                .prefix_postings(field, prefix)
                .expect("listed prefix");
            assert_eq!(
                &got.iter().collect::<Vec<_>>(),
                ids,
                "cached {field}:{prefix}"
            );
        }
        assert!(reopened.prefix_postings("PRENOM", "zz").is_none());
        assert!(reopened.prefix_postings("NOM", "du").is_none());

        // Re-encoding from disk writes the bytes the heap writes.
        let encode = |index: &DocumentIndex, name: &str| {
            atomic_replace_framed(&dir, name, STATE_KIND, 1, |out| {
                index.encode_index_state(out)
            })
            .unwrap();
            std::fs::read(dir.join(name)).unwrap()
        };
        assert_eq!(
            encode(&reopened, "STATE-DISK"),
            encode(&index, "STATE-HEAP")
        );

        // Read back from one open, installed into another (the index was
        // replaced in between): not installed, still on disk.
        let other = open_on_disk();
        let read_back = other
            .prefix_postings_read_back()
            .expect("on disk")
            .expect("readable");
        let mut replaced = open_on_disk();
        replaced.install_prefix_postings(read_back);
        assert!(replaced.prefix_postings_on_disk(), "not the postings read");
        let read_back = replaced
            .prefix_postings_read_back()
            .expect("on disk")
            .expect("readable");
        replaced.install_prefix_postings(read_back);
        assert!(!replaced.prefix_postings_on_disk());
        assert_eq!(flat_prefixes(replaced.prefix_postings_map()), heap);

        reopened
            .materialize_prefix_postings()
            .expect("readable postings");
        assert!(!reopened.prefix_postings_on_disk());
        assert_eq!(flat_prefixes(reopened.prefix_postings_map()), heap);

        // A write reads them back first, then adds to them.
        let mut written = open_on_disk();
        written
            .add_documents_with_mapping_deferred(
                vec![(6_000, vec![("PRENOM".to_owned(), "Marie".to_owned())])],
                &mapping(),
            )
            .expect("write after reopen");
        assert!(!written.prefix_postings_on_disk());
        let mut expected: Vec<u32> = heap
            .iter()
            .find(|(field, prefix, _)| field == "PRENOM" && prefix == "ma")
            .map(|(_, _, ids)| ids.clone())
            .expect("prefix ma indexed");
        expected.push(6_000);
        assert_eq!(
            written
                .prefix_postings("PRENOM", "ma")
                .expect("ma")
                .iter()
                .collect::<Vec<_>>(),
            expected
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Memory lot M3 (GPT review P2): concurrent cold misses on one prefix
    /// share one read — every reader gets the very same set.
    #[cfg(unix)]
    #[test]
    fn concurrent_cold_misses_share_one_read() {
        let dir = scratch("prefix-cold");
        let index = build(false);
        let mut next = 1;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        let state_path = dir.join("STATE");
        let mut state = FramedReader::open(&state_path, STATE_KIND, 1).unwrap();
        let (reopened, _) =
            DocumentIndex::open_persisted_with(&dir, &segments, &mut state, Some(&state_path))
                .unwrap();
        state.finish().unwrap();
        // The default budget, whatever `SURCH_PREFIX_CACHE_MB` says.
        set_prefix_cache_override(Some(64));
        let barrier = std::sync::Barrier::new(8);
        let sets: Vec<Arc<RoaringDocSet>> = std::thread::scope(|scope| {
            let readers: Vec<_> = (0..8)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        match reopened.prefix_postings("PRENOM", "ma") {
                            Some(crate::document_index::PrefixSet::Disk(set)) => set,
                            _ => panic!("a disk set"),
                        }
                    })
                })
                .collect();
            readers
                .into_iter()
                .map(|reader| reader.join().unwrap())
                .collect()
        });
        assert!(
            sets.iter().all(|set| Arc::ptr_eq(set, &sets[0])),
            "one read, one set"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Memory lot M3 (GPT re-reviews P1-1, P1): a cohort of readers holding
    /// one slot shares one physical read, whether it fails (changed bytes),
    /// panics or succeeds; a failed slot leaves the cache and the next
    /// cohort reads once again.
    #[cfg(unix)]
    #[test]
    fn a_cohort_of_readers_shares_one_read_failed_panicked_or_good() {
        use std::os::unix::fs::FileExt;
        use std::sync::atomic::Ordering;
        set_prefix_cache_override(Some(64));
        let dir = scratch("prefix-cohort");
        let index = build(false);
        let mut next = 1;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        let state_path = dir.join("STATE");
        let mut state = FramedReader::open(&state_path, STATE_KIND, 1).unwrap();
        let (reopened, _) =
            DocumentIndex::open_persisted_with(&dir, &segments, &mut state, Some(&state_path))
                .unwrap();
        state.finish().unwrap();
        let disk = Arc::clone(reopened.prefix_disk.as_ref().expect("on disk"));
        const READERS: usize = 8;
        // Eight readers start together; the read they share waits until all
        // eight hold the slot. Returns each reader's answer and the number of
        // physical reads.
        let cohort = || {
            let slots = disk.cache.lock().unwrap().slot_calls;
            disk.hooks
                .hold_until_slots
                .store(slots + READERS, Ordering::SeqCst);
            let reads = disk.hooks.reads.load(Ordering::SeqCst);
            let barrier = std::sync::Barrier::new(READERS);
            let answers = std::thread::scope(|scope| {
                let readers: Vec<_> = (0..READERS)
                    .map(|_| {
                        scope.spawn(|| {
                            barrier.wait();
                            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                                || match reopened.prefix_postings("PRENOM", "ma") {
                                    Some(crate::document_index::PrefixSet::Disk(set)) => set,
                                    _ => panic!("a disk set"),
                                },
                            ))
                        })
                    })
                    .collect();
                readers
                    .into_iter()
                    .map(|reader| reader.join().unwrap())
                    .collect::<Vec<_>>()
            });
            disk.hooks.hold_until_slots.store(0, Ordering::SeqCst);
            (answers, disk.hooks.reads.load(Ordering::SeqCst) - reads)
        };

        // Changed bytes: one read, every reader fails, the slot is dropped.
        let region = disk.regions["PRENOM"]["ma"];
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&state_path)
            .unwrap();
        let mut original = [0u8; 4];
        file.read_exact_at(&mut original, region.at).unwrap();
        let mut changed = original;
        changed[0] ^= 0x01;
        file.write_all_at(&changed, region.at).unwrap();
        let (answers, reads) = cohort();
        assert!(answers.iter().all(|answer| answer.is_err()), "all fail");
        assert_eq!(reads, 1, "one read for the failing cohort");
        assert_eq!(disk.cache.lock().unwrap().len(), 0, "failed slot dropped");

        // A read that panics: published the same way.
        file.write_all_at(&original, region.at).unwrap();
        disk.hooks.panic.store(true, Ordering::SeqCst);
        let (answers, reads) = cohort();
        disk.hooks.panic.store(false, Ordering::SeqCst);
        assert!(answers.iter().all(|answer| answer.is_err()), "all fail");
        assert_eq!(reads, 1, "one read for the panicking cohort");
        assert_eq!(disk.cache.lock().unwrap().len(), 0, "panicked slot dropped");

        // Readable again: one read, one shared set.
        let (answers, reads) = cohort();
        let sets: Vec<Arc<RoaringDocSet>> = answers
            .into_iter()
            .map(|answer| answer.expect("readable again"))
            .collect();
        assert_eq!(reads, 1, "one read for the recovering cohort");
        assert!(sets.iter().all(|set| Arc::ptr_eq(set, &sets[0])), "one set");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Memory lot M3 (GPT review P0-1, P0-2): bytes of a prefix list changed
    /// after open (same size, `pread` succeeds) fail every read back — the
    /// query, the re-encode and a write — instead of answering other
    /// documents; the refused write keeps the disk postings, and the index
    /// answers again once the bytes are back.
    #[cfg(unix)]
    #[test]
    fn prefix_postings_on_disk_refuse_bytes_changed_after_open() {
        use std::os::unix::fs::FileExt;
        let dir = scratch("prefix-changed");
        let index = build(false);
        let mut next = 1;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        let heap = flat_prefixes(index.prefix_postings_map());
        let state_path = dir.join("STATE");
        let mut state = FramedReader::open(&state_path, STATE_KIND, 1).unwrap();
        let (mut reopened, _) =
            DocumentIndex::open_persisted_with(&dir, &segments, &mut state, Some(&state_path))
                .unwrap();
        state.finish().unwrap();
        let disk = Arc::clone(reopened.prefix_disk.as_ref().expect("on disk"));
        let (field, prefix, region) = disk
            .regions
            .iter()
            .flat_map(|(field, prefixes)| {
                prefixes
                    .iter()
                    .map(move |(prefix, region)| (field.clone(), prefix.clone(), *region))
            })
            .find(|(_, _, region)| region.count > 1)
            .expect("a list of two ids or more");

        // Change one byte of the list in place: same inode, same size.
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&state_path)
            .unwrap();
        let mut original = [0u8; 4];
        file.read_exact_at(&mut original, region.at).unwrap();
        let mut changed = original;
        changed[0] ^= 0x01;
        file.write_all_at(&changed, region.at).unwrap();

        let query = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            reopened
                .prefix_postings(&field, &prefix)
                .map(|set| set.len())
        }));
        assert!(query.is_err(), "a changed list must not answer");
        assert_eq!(disk.cache.lock().unwrap().len(), 0, "failed fill not kept");
        assert!(
            atomic_replace_framed(&dir, "STATE-CHANGED", STATE_KIND, 1, |out| {
                reopened.encode_index_state(out)
            })
            .is_err(),
            "a changed list must not be re-encoded under a new hash"
        );
        let refused = reopened.add_documents_with_mapping_deferred(
            vec![(6_000, vec![("PRENOM".to_owned(), "Marie".to_owned())])],
            &mapping(),
        );
        assert!(matches!(
            refused,
            Err(crate::document_index::DocumentIndexError::PrefixPostingsUnreadable)
        ));
        assert!(reopened.prefix_postings_on_disk(), "disk postings kept");

        // Same bytes back: same answers, and the write goes through.
        file.write_all_at(&original, region.at).unwrap();
        for (field, prefix, ids) in &heap {
            let got = reopened
                .prefix_postings(field, prefix)
                .expect("listed prefix");
            assert_eq!(&got.iter().collect::<Vec<_>>(), ids, "{field}:{prefix}");
        }
        reopened
            .add_documents_with_mapping_deferred(
                vec![(6_000, vec![("PRENOM".to_owned(), "Marie".to_owned())])],
                &mapping(),
            )
            .expect("write once the bytes are back");
        assert!(!reopened.prefix_postings_on_disk());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reopen_fails_closed_on_corrupt_or_truncated_segment_files() {
        let dir = scratch("corrupt");
        let index = build(true);
        let mut next = 1;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        drop(index);

        let meta = dir.join(&segments[0].meta.name);
        let original = std::fs::read(&meta).unwrap();
        let mut flipped = original.clone();
        let middle = flipped.len() / 2;
        flipped[middle] ^= 0x40;
        std::fs::write(&meta, &flipped).unwrap();
        assert!(
            reopen(&dir, &segments).is_err(),
            "bit flip must fail closed"
        );
        std::fs::write(&meta, &original[..original.len() - 1]).unwrap();
        assert!(matches!(
            reopen(&dir, &segments),
            Err(PersistError::LengthMismatch { .. })
        ));
        std::fs::write(&meta, &original).unwrap();
        reopen(&dir, &segments).expect("restored file reopens");

        let postings = segments[0].postings.as_ref().expect("postings file");
        let pst = dir.join(&postings.name);
        assert!(postings.verify(&dir, true).is_ok());
        let bytes = std::fs::read(&pst).unwrap();
        std::fs::write(&pst, &bytes[..bytes.len() / 2]).unwrap();
        assert!(postings.verify(&dir, false).is_err());
        assert!(
            reopen(&dir, &segments).is_err(),
            "short postings file fails closed"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn open_persisted_rejects_unsorted_or_duplicate_prefix_doc_ids() {
        let dir = scratch("unsorted-prefix");
        let index = build(false);
        let mut next = 1;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        drop(index);

        for bad_ids in [&[5u32, 3][..], &[5u32, 5][..]] {
            atomic_replace_framed(&dir, "STATE", STATE_KIND, 1, |out| {
                out.put_u32(10)?;
                out.put_u64(1)?;
                out.put_str("PRENOM")?;
                out.put_u64(1)?;
                out.put_str("mari")?;
                out.put_u32s(bad_ids)?;
                Ok(())
            })
            .expect("write corrupt state");
            assert!(
                matches!(reopen(&dir, &segments), Err(PersistError::Corrupt { .. })),
                "non-strictly-ascending prefix ids {bad_ids:?} must fail closed"
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn fold_pending_tombstones_rewrites_cached_segment_and_survives_reopen() {
        let dir = scratch("fold-tombstones");
        let mut index = build(true);
        let mut next = 1;
        let (first_segments, first_cache) =
            persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        assert_eq!(first_cache.len(), index.segment_count());
        assert!(index.live_doc_count() >= 2);
        let victim = index.live_docs()[0];
        let survivor = index.live_docs()[1];

        // Tombstone against the cached (already-persisted) segment.
        index.tombstone_docs(&[victim]);
        assert_eq!(index.deleted_docs(), 1);
        assert!(index.has_unpurged_dead());
        assert!(index.has_pending_tombstones());
        assert!(index.has_tombstones());
        assert!(!index.is_live(victim));
        assert!(index.is_live(survivor));

        // Fold must rewrite the segment even though it was previously cached.
        let dirty = index.fold_pending_tombstones();
        assert!(!dirty.is_empty());
        assert!(!index.has_pending_tombstones());
        assert!(index.has_tombstones());
        let (second_segments, _) = index
            .persist_segments_dirty(&dir, &first_cache, &mut next, &dirty)
            .expect("persist folded segments");
        atomic_replace_framed(&dir, "STATE", STATE_KIND, 1, |out| {
            index.encode_index_state(out)
        })
        .expect("write state");
        assert_ne!(
            second_segments[dirty[0]].meta.name, first_segments[dirty[0]].meta.name,
            "folded segment must get a fresh .seg file"
        );

        let (reopened, _) = reopen(&dir, &second_segments).expect("reopen folded index");
        assert_eq!(reopened.deleted_docs(), 1);
        assert!(reopened.has_unpurged_dead());
        assert!(reopened.has_tombstones());
        assert!(!reopened.is_live(victim));
        assert!(reopened.is_live(survivor));
        assert_eq!(reopened.live_doc_count(), index.live_doc_count());
        assert!(!reopened.live_docs().contains(&victim));
        assert!(reopened.live_docs().contains(&survivor));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn unpurged_dead_legacy_span_uses_the_next_doc_id() {
        let dir = scratch("v2-dead");
        let mut index = DocumentIndex {
            next_doc_id_hint: 1000,
            ..Default::default()
        };
        let segment = index.segment_mut();
        for id in 0..950 {
            segment.live_docs.insert(id);
        }
        let legacy_meta = write_framed_file(
            &dir,
            "v2.seg",
            SEGMENT_KIND,
            SEGMENT_FORMAT_VERSION_V2,
            |out| encode_segment(segment, &segment.live_docs, SEGMENT_FORMAT_VERSION_V2, out),
        )
        .unwrap();
        atomic_replace_framed(&dir, "STATE", STATE_KIND, 1, |out| {
            index.encode_index_state(out)
        })
        .unwrap();
        let persisted = PersistedSegment {
            meta: legacy_meta,
            postings: None,
            subfields: None,
        };
        let (mut reopened, _) = reopen(&dir, &[persisted]).unwrap();
        assert_eq!(reopened.live_doc_count(), 950);
        assert_eq!(reopened.deleted_docs(), 50);
        assert!(reopened.has_v2_segments());
        assert!(reopened.has_tombstones());
        assert!(reopened.has_unpurged_dead());
        assert!(!reopened.is_live(999));
        reopened.clear();
        assert_eq!(reopened.deleted_docs(), 0);
        assert!(!reopened.has_tombstones());
        assert!(!reopened.has_unpurged_dead());
    }

    #[test]
    fn unpurged_dead_v3_refuses_a_count_greater_than_the_holes() {
        let dir = scratch("v3-dead-corrupt");
        let mut index = DocumentIndex::default();
        index.segment_mut().unpurged_dead = 1;
        let mut next = 1;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        let error = reopen(&dir, &segments).unwrap_err();
        assert!(error.to_string().contains(&segments[0].meta.name));
        assert!(error.to_string().contains("unpurged dead count"));
    }

    #[test]
    fn recompute_collapses_occurrence_totals_to_distinct_df() {
        let dir = scratch("recompute-distinct");
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("c_raw", FieldMapping::new(FieldType::Keyword, None));
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(false);
        index.set_flush_budget_bytes_override(None);
        index.set_merge_fanin_override(0);
        let owned = |id: u32, values: &[&str]| -> (u32, Vec<(String, String)>) {
            (
                id,
                values
                    .iter()
                    .map(|value| ("c_raw".to_owned(), (*value).to_owned()))
                    .collect(),
            )
        };
        index
            .add_documents_with_mapping_deferred(
                [
                    owned(0, &["v1"]),
                    owned(1, &["v1", "v1"]),
                    owned(2, &["v1", "v2"]),
                ],
                &mapping,
            )
            .expect("synthetic corpus indexes");
        index.materialize_terms_and_finalize_postings().unwrap();
        let mut next = 1u64;
        let (segments, _) = persist(&index, &dir, &SegmentPersistCache::default(), &mut next);
        assert_eq!(segments.len(), 1);
        // Simulate a pre-correctif segment file: occurrence total
        // (1 + 2 + 2 = 5) instead of the distinct Σdf (1 + 1 + 2 = 4).
        let (mut tampered_segment, version) =
            decode_segment(&dir, &segments[0]).expect("decode persisted segment");
        tampered_segment
            .field_stats
            .get_mut("c_raw")
            .expect("c_raw stats")
            .total_terms = 5;
        let path = dir.join(&segments[0].meta.name);
        let len =
            atomic_replace_framed(&dir, &segments[0].meta.name, SEGMENT_KIND, version, |out| {
                encode_segment(&tampered_segment, &tampered_segment.live_docs, version, out)
            })
            .expect("rewrite tampered segment");
        let hash = hash_file_range(&path, surch_store::persist::FRAME_HEADER_LEN, len)
            .expect("payload hash");
        let tampered = PersistedSegment {
            meta: PersistedFile {
                name: segments[0].meta.name.clone(),
                len,
                hash,
            },
            postings: segments[0].postings.clone(),
            subfields: segments[0].subfields.clone(),
        };

        let fields = vec!["c_raw".to_owned()];
        let (updated, report) =
            recompute_distinct_field_stats(&dir, &[tampered], &mapping, &fields, &mut next, false)
                .expect("recompute runs");
        let field = &report.fields[0];
        assert_eq!(
            (
                field.old_total_terms,
                field.new_total_terms,
                field.doc_count
            ),
            (5, 4, 3),
            "occurrence total collapses to Σdf, doc_count preserved"
        );
        assert_eq!(field.distinct_terms_scanned, 2, "v1 and v2");
        assert!(field.segments[0].rewritten);
        assert_eq!(updated[0].postings, segments[0].postings);
        assert_eq!(updated[0].subfields, segments[0].subfields);
        let (decoded, _) = decode_segment(&dir, &updated[0]).expect("decode recomputed");
        assert_eq!(decoded.field_stats["c_raw"].total_terms, 4);
        assert_eq!(decoded.field_stats["c_raw"].doc_count, 3);

        // Idempotent: a second pass rewrites nothing and consumes no ids.
        let before = next;
        let (again, report2) =
            recompute_distinct_field_stats(&dir, &updated, &mapping, &fields, &mut next, false)
                .expect("second recompute runs");
        assert_eq!(again, updated);
        assert_eq!(next, before);
        assert_eq!(report2.fields[0].old_total_terms, 4);
        assert!(!report2.fields[0].segments[0].rewritten);
    }
}
