//! Commits: a durable copy of an index in its data directory (lot M5 of the
//! segment writer design).
//!
//! A `_refresh` commits beside the writes, the searches and the merges of its
//! index. What it writes is a [`CommitView`]: the immutable pieces of the
//! published view, pinned together with the write history as of the same
//! publish. It holds
//!
//! 1. no lock while the lanes bring the view close to what a commit writes;
//! 2. the store read lock and the history for the time of the pin;
//! 3. no lock while it folds what is left in its own copy and writes the files;
//! 4. the store write lock to record what was committed, and to take back what
//!    it folded when nothing was published meanwhile.
//!
//! The files reach the disk in the order they always did: data first, then the
//! directory, then the manifest, whose rename is the commit. A crash before it
//! leaves the previous generation; the files written so far are swept at the
//! next open.
//!
//! Two commits of an index never overlap, nor does a commit with an operation
//! that owns the index (a delete, a mapping change, a restore): all of them
//! take the [`CommitTurn`] of the index first. The lock order is the one of
//! [`super::index_writer`].

use std::sync::atomic::AtomicBool;
use std::sync::{Condvar, MutexGuard};

use super::fold_lane::{Effort, FoldPlan, Folded, ForwardTier, TierPlan};
use super::id_layers::{DeadBits, IdLayer};
use super::index_writer::IndexWriter;
use super::sync_lane::{SyncedData, SyncedSource};
use super::*;

/// Bytes of `_source` hashed in one piece.
pub(super) const SOURCE_HASH_BYTES: u64 = if cfg!(test) { 1 << 10 } else { 64 << 20 };

/// The end of a range of the `_source` file that starts where the one before
/// it ends, and its hash.
pub(super) type SourceChunk = (u64, [u8; 32]);

/// Longest a commit waits for the `_source` blocks other threads compress
/// before it compresses them itself.
const SOURCE_BLOCKS_WAIT: Duration = Duration::from_secs(1);

/// The threads commits build and write with, shared by every index: half of
/// the cores, so that a commit leaves room for writes and searches.
pub(super) fn pool() -> &'static rayon::ThreadPool {
    static POOL: std::sync::OnceLock<rayon::ThreadPool> = std::sync::OnceLock::new();
    POOL.get_or_init(|| {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        rayon::ThreadPoolBuilder::new()
            .num_threads((cores / 2).clamp(1, 16))
            .thread_name(|at| format!("surch-commit-{at}"))
            .build()
            .expect("commit threads")
    })
}

// --- Turns ------------------------------------------------------------------

/// Whether somebody commits or owns the index, and who comes next.
#[derive(Default)]
pub(super) struct CommitLock {
    tickets: Mutex<Tickets>,
    called: Condvar,
}

/// Turns are given in the order they were asked for: a stream of `_refresh`
/// does not keep a delete waiting.
#[derive(Default)]
struct Tickets {
    next: u64,
    /// The ticket that has the turn, or `next`.
    serving: u64,
}

impl CommitLock {
    /// Two counters, valid whatever their last holder was doing.
    fn lock(&self) -> MutexGuard<'_, Tickets> {
        self.tickets
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Whether somebody has the turn now. It may change at once.
    pub(super) fn is_taken(&self) -> bool {
        let tickets = self.lock();
        tickets.serving != tickets.next
    }
}

/// The right to commit an index, or to change it as a whole.
pub(super) struct CommitTurn(Arc<IndexWriter>);

impl CommitTurn {
    pub(super) fn wait(writer: Arc<IndexWriter>) -> Self {
        let lock = &writer.commits;
        let mut tickets = lock.lock();
        let ticket = tickets.next;
        tickets.next += 1;
        while tickets.serving != ticket {
            tickets = lock
                .called
                .wait(tickets)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        drop(tickets);
        Self(writer)
    }

    pub(super) fn is_of(&self, writer: &Arc<IndexWriter>) -> bool {
        Arc::ptr_eq(&self.0, writer)
    }
}

impl Drop for CommitTurn {
    fn drop(&mut self) {
        let lock = &self.0.commits;
        lock.lock().serving += 1;
        lock.called.notify_all();
    }
}

// --- Source -----------------------------------------------------------------

impl IndexWriter {
    /// A pin of the `_source` store that holds every document sequenced so
    /// far in its file, and nothing in memory. Writes go on behind it.
    fn settle_source(&self) -> Result<SourceStore, PersistError> {
        let sequenced = {
            let mut source = self.source_mut();
            if !source.pending.is_empty() {
                source.close_pending_block();
            }
            source.blocks.len() + source.full.len()
        };
        self.write_full_blocks()?;
        // The other blocks are on their way: the batch that filled one writes
        // it right after it was sequenced.
        let deadline = Instant::now() + SOURCE_BLOCKS_WAIT;
        while self.source().blocks.len() < sequenced {
            if Instant::now() >= deadline {
                let sealed = self.source_mut().seal_full_blocks();
                sealed.map_err(|error| self.source_error(error))?;
                break;
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        let settled = {
            let mut source = self.source_mut();
            source.trim();
            source.pin_sealed()
        };
        // Later blocks may have their place before the end of the pin and not
        // be written yet. No document of the pin is in them, but the hash of
        // the file covers them.
        settled.segment.wait_written();
        Ok(settled)
    }

    /// Have a file for a commit to name, even when it holds no document.
    fn open_source(&self) -> Result<(), PersistError> {
        let opened = self.source_mut().segment.open();
        opened.map_err(|error| self.source_error(error))
    }

    fn source_error(&self, error: std::io::Error) -> PersistError {
        PersistError::io(self.source().segment.path(), error)
    }

    /// Write the `_source` block in progress, however small.
    pub(super) fn flush_pending_source(&self) -> Result<(), PersistError> {
        let flushed = self.source_mut().flush_pending_block();
        flushed.map_err(|error| self.source_error(error))
    }

    /// Compress and write the `_source` blocks this batch filled. It holds
    /// the gate, so an exclusive operation finds every full block written.
    /// After an error they stay in memory, readable, and the next batch or
    /// commit writes them.
    pub(super) fn write_full_blocks(&self) -> Result<(), PersistError> {
        let claimed = self.source_mut().claim_full_blocks();
        if claimed.is_empty() {
            return Ok(());
        }
        let sealed = SealedBlocks::compress(claimed);
        let reserved = self.source_mut().segment.reserve(sealed.bytes);
        let written = reserved.and_then(|(offset, write)| write.run().map(|()| offset));
        let mut source = self.source_mut();
        let installed = match written {
            Ok(offset) => {
                source.install_blocks(offset, sealed.blocks);
                Ok(())
            }
            Err(error) => {
                source.release_blocks(&sealed.blocks);
                Err(error)
            }
        };
        drop(source);
        installed.map_err(|error| self.source_error(error))
    }

    /// Reserve room on the disk for about `bytes` more of `_source`, while
    /// other writers go on. If it fails, the writes that need the room find out
    /// and report it.
    pub(super) fn grow_source(&self, bytes: u64) {
        let growth = {
            let source = self.source();
            source.segment.plan_growth(source.room_for(bytes))
        };
        if let Some(growth) = growth {
            match growth.run() {
                Ok(size) => self.source_mut().segment.grown(size),
                Err(error) => tracing::warn!(%error, "no room to reserve for the _source"),
            }
        }
    }
}

/// Make the bytes of `source` durable as `<dir>/source.dat` and hash what
/// `state` does not know of them. Returns the length and the hashed ranges a
/// manifest records.
fn write_source(
    source: &SourceStore,
    synced: &SyncedSource,
    faults: &SyncFaults,
    state: &IndexPersistState,
) -> Result<(u64, Vec<SourceChunk>), PersistError> {
    let target = state.dir.join(SOURCE_NAME);
    let (from, to) = (state.source_len, source.bytes_written());
    if to < from {
        return Err(PersistError::corrupt(
            &target,
            "the live _source store shrank below its committed length",
        ));
    }
    let mut chunks = state.source_chunks.clone();
    let exists = target
        .try_exists()
        .map_err(|error| PersistError::io(&target, error))?;
    if to == from && exists {
        return Ok((to, chunks));
    }
    let live = source.segment.path();
    source.segment.sync(faults)?;
    let same_file = sync_source_file(live, &target, from, to, faults)?;
    if same_file {
        chunks.extend(synced.between(from, to));
    }
    let from = chunks.last().map_or(0, |&(end, _)| end);
    let starts: Vec<u64> = (from..to).step_by(SOURCE_HASH_BYTES as usize).collect();
    let hashed = starts
        .into_par_iter()
        .with_max_len(1)
        .map(|start| {
            let end = to.min(start + SOURCE_HASH_BYTES);
            Ok((end, hash_file_range(&target, start, end)?))
        })
        .collect::<Result<Vec<_>, PersistError>>()?;
    chunks.extend(hashed);
    Ok((to, chunks))
}

/// Bring `target` up to the first `to` bytes of `live`, of which it has
/// `from`: a link, or a copy on another file system. Returns whether it is the
/// same file.
fn sync_source_file(
    live: &std::path::Path,
    target: &std::path::Path,
    from: u64,
    to: u64,
    faults: &SyncFaults,
) -> Result<bool, PersistError> {
    if !target
        .try_exists()
        .map_err(|error| PersistError::io(target, error))?
    {
        return link_or_copy(live, target, faults);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let a = std::fs::metadata(live).map_err(|error| PersistError::io(live, error))?;
        let b = std::fs::metadata(target).map_err(|error| PersistError::io(target, error))?;
        if b.len() < from {
            return Err(PersistError::corrupt(
                target,
                "short committed source prefix",
            ));
        }
        if a.dev() == b.dev() && a.ino() == b.ino() {
            return Ok(true);
        }
        use std::os::unix::fs::FileExt;
        let source = std::fs::File::open(live).map_err(|error| PersistError::io(live, error))?;
        let sink = std::fs::OpenOptions::new()
            .write(true)
            .open(target)
            .map_err(|error| PersistError::io(target, error))?;
        let mut buf = vec![0u8; 1 << 20];
        let mut offset = from;
        while offset < to {
            let take = (to - offset).min(buf.len() as u64) as usize;
            source
                .read_exact_at(&mut buf[..take], offset)
                .map_err(|error| PersistError::io(live, error))?;
            sink.write_all_at(&buf[..take], offset)
                .map_err(|error| PersistError::io(target, error))?;
            offset += take as u64;
        }
        sink.set_len(to)
            .and_then(|()| sink.sync_all())
            .map_err(|error| PersistError::io(target, error))?;
        Ok(false)
    }
    #[cfg(not(unix))]
    {
        let _ = (from, to);
        Err(PersistError::io(
            target,
            std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "SURCH_DATA_DIR requires Unix",
            ),
        ))
    }
}

// --- What a commit writes -----------------------------------------------------

/// Which id maps a file holds: the epoch of the dense maps and the number of
/// documents dead in them. The maps of an epoch only ever lose documents, and
/// clearing the dead ones starts another epoch.
pub(crate) type IdMapsKey = (u64, u32);

/// The published view of an index, as a commit writes it.
pub(super) struct CommitView {
    index: Arc<DocumentIndex>,
    dense: Arc<DenseIdMaps>,
    /// Published layers that are not folded into `dense`.
    layers: Vec<Arc<IdLayer>>,
    dead: Arc<DeadBits>,
    epoch: u64,
    mapping: Arc<IndexMapping>,
    settings: Arc<Value>,
    value_kinds: Arc<doc_values::FieldValueKinds>,
    next_doc_id: u32,
    live_count: u32,
    next_seq_no: u64,
    /// When the view was pinned, in milliseconds.
    now: u64,
}

/// What a commit made of the id maps of the index, for the index to take over.
#[derive(Default)]
struct Compacted {
    /// The layers no lane had folded.
    folded: Option<(FoldPlan, Folded)>,
    /// All the forward maps, that of the fold included.
    tiers: Option<(TierPlan, Option<Arc<ForwardTier>>)>,
}

impl CommitView {
    pub(super) fn of(data: &InMemoryIndex) -> Self {
        Self {
            index: Arc::clone(&data.index),
            dense: Arc::clone(&data.dense),
            layers: data.published_layers.clone(),
            dead: Arc::clone(&data.dead),
            epoch: data.dense_epoch,
            mapping: Arc::clone(&data.mapping),
            settings: Arc::clone(&data.settings),
            value_kinds: Arc::clone(&data.value_kinds),
            next_doc_id: data.next_doc_id,
            live_count: data.live_count,
            next_seq_no: data.published_next_seq_no,
            now: write_history::now_ms(),
        }
    }

    /// The name of these id maps, unless layers are left to fold: what they
    /// become has none.
    fn id_maps_key(&self) -> Option<IdMapsKey> {
        let folded = self.layers.is_empty();
        folded.then(|| (self.epoch, self.dead.count() as u32))
    }

    /// Fold what the lanes left, in this view alone, and leave one forward
    /// map: the only shape the persisted format knows.
    fn complete_id_maps(&mut self) -> Result<Compacted, RefreshError> {
        let mut compacted = Compacted::default();
        if self.dense.disk.is_some() {
            return match self.layers.is_empty() {
                true => Ok(compacted),
                false => Err(RefreshError::IdMaps),
            };
        }
        let never = AtomicBool::new(false);
        let layers = std::mem::take(&mut self.layers);
        if let Some(plan) = FoldPlan::of_layers(layers, Arc::clone(&self.dead), &self.dense)? {
            let folded = plan.build(&never, Effort::Commit)?;
            Arc::make_mut(&mut self.dense).push_fold(folded.clone());
            compacted.folded = Some((plan, folded));
        }
        if let Some(plan) = self.dense.forward.plan_one() {
            let merged = plan.build(&never, Effort::Commit)?;
            let dense = Arc::make_mut(&mut self.dense);
            dense.forward.replace(&plan, merged.clone());
            compacted.tiers = Some((plan, merged));
        }
        Ok(compacted)
    }

    /// Bytes of the `IDMP` file. The slot of a dead document is empty.
    pub(super) fn encode_id_maps(&self, out: &mut FramedWriter) -> Result<(), PersistError> {
        let corrupt = || PersistError::corrupt("id maps", RefreshError::IdMaps.to_string());
        if let Some(disk) = &self.dense.disk {
            // Memory lot M4: disk-backed maps are read back for the copy (a
            // rewrite without a write in between is rare).
            let read = disk.to_heap();
            let (forward, uids, offsets, documents) =
                read.map_err(|error| PersistError::io(&disk.path, error))?;
            if !self.dead.is_empty() {
                return Err(corrupt());
            }
            put_forward(out, forward.as_ref().map(|map| map.as_fst().as_bytes()))?;
            out.put_bytes(&uids)?;
            out.put_u32s(&offsets)?;
            return out.put_u64s(&documents);
        }
        let single = self.dense.forward.single().map_err(|_| corrupt())?;
        put_forward(out, single.as_ref().map(|tier| tier.as_bytes()))?;
        let count = u64::from(self.dense.doc_count());
        if count == 0 {
            // The maps of an index without a document have no offset at all,
            // or the one of the end.
            let tail = &self.dense.tail;
            out.put_bytes(&tail.reverse_uids)?;
            out.put_u32s(&tail.reverse_offsets)?;
            return out.put_u64s(&[]);
        }
        let ids = self.dense.chunks().map(|c| c.reverse_uids.len() as u64);
        out.put_u64(ids.sum())?;
        for chunk in self.dense.chunks() {
            out.put_raw(&chunk.reverse_uids)?;
        }
        out.put_u64(count + 1)?;
        out.put_u32(0)?;
        let mut base = 0u32;
        for chunk in self.dense.chunks() {
            for offset in chunk.reverse_offsets.iter().skip(1) {
                out.put_u32(base + offset)?;
            }
            base += chunk.reverse_uids.len() as u32;
        }
        out.put_u64(count)?;
        let mut dead = self.dead.iter().peekable();
        for chunk in self.dense.chunks() {
            for (doc_id, &slot) in (chunk.start..).zip(&chunk.documents) {
                let is_dead = dead.next_if_eq(&doc_id).is_some();
                out.put_u64(if is_dead { 0 } else { slot })?;
            }
        }
        Ok(())
    }

    /// Mapping, settings, counters, block directory, side postings and the
    /// write history.
    fn encode_meta(
        &self,
        source: &SourceStore,
        history: &WriteHistory,
        out: &mut FramedWriter,
        version: u32,
    ) -> Result<(), PersistError> {
        put_mapping(out, &self.mapping, version)?;
        put_json(out, &self.settings)?;
        out.put_u32(self.next_doc_id)?;
        out.put_u32(self.live_count)?;
        debug_assert_eq!(source.unwritten_blocks(), 0);
        out.put_u64s(&source.blocks.to_vec())?;
        self.index.encode_index_state(out)?;
        // MVP L1c (`META` format 3): per-field value kinds.
        out.put_u8(u8::from(self.value_kinds.is_unknown()))?;
        let kinds = self.value_kinds.by_field();
        out.put_u32(u32::try_from(kinds.len()).unwrap_or(u32::MAX))?;
        for (field, bits) in kinds {
            out.put_str(field)?;
            out.put_u8(*bits)?;
        }
        if version >= META_FORMAT_VERSION {
            history.encode(out, self.now)?;
        }
        Ok(())
    }
}

fn put_forward(out: &mut FramedWriter, map: Option<&[u8]>) -> Result<(), PersistError> {
    match map {
        Some(map) => {
            out.put_u8(1)?;
            out.put_bytes(map)
        }
        None => out.put_u8(0),
    }
}

/// How far a generation is written.
enum Written {
    /// Its files, which no manifest names yet.
    Files,
    /// The manifest: it is the committed one.
    Manifest,
}

/// A generation the manifest names.
struct Committed {
    state: IndexPersistState,
    compacted: Compacted,
}

/// What a commit writes a [`CommitView`] with.
struct Writing<'a> {
    name: &'a str,
    /// As of the same publish as the view.
    history: &'a WriteHistory,
    /// Holds every document of the view.
    source: &'a SourceStore,
    synced: &'a SyncedData,
    faults: &'a SyncFaults,
    /// The last commit.
    state: &'a IndexPersistState,
    /// Segments whose `.seg` is written again whatever the last commit knows.
    dirty_segments: &'a [usize],
}

/// Write `view` as the generation after the one of `state`. Order (design §1
/// "Durabilité"): `_source` bytes, segment files, id maps and meta, each
/// `fsync`ed, then the directory, and only then the atomic manifest rename. A
/// crash at any point before the rename leaves the previous manifest valid;
/// the files written so far are unreferenced orphans removed at next open.
fn write_generation(
    view: &mut CommitView,
    writing: Writing<'_>,
    reached: impl Fn(Written),
) -> Result<Committed, RefreshError> {
    let Writing {
        name,
        history,
        source,
        synced,
        faults,
        state,
        dirty_segments,
    } = writing;
    let dir = &state.dir;
    // Before anything is written for nothing. Looked at again before the
    // manifest: the background thread may fail meanwhile.
    faults.check(dir)?;
    let directory = std::fs::File::open(dir).map_err(|error| PersistError::io(dir, error))?;
    let known_ids = match (&state.ids, view.id_maps_key()) {
        (Some((Some(known), file)), Some(key)) if *known == key => Some(file.clone()),
        _ => None,
    };
    let mut compacted = Compacted::default();
    if known_ids.is_none() {
        compacted = CommitStep::IdMaps.time(|| view.complete_id_maps())?;
    }
    let view = &*view;
    let segments_from = state.take_file_ids(view.index.data_segment_count() as u64);
    let (ids_name, meta_name) = (state.file_name("ids"), state.file_name("meta"));
    let meta_version = crate::persist::meta_write_version_for(&view.mapping);

    let write_source =
        || CommitStep::Source.time(|| write_source(source, &synced.source, faults, state));
    let write_segments = || {
        CommitStep::Segments.time(|| {
            let mut next = segments_from;
            view.index.persist_segments_synced(
                dir,
                &state.segment_cache,
                &synced.segments,
                faults,
                &mut next,
                dirty_segments,
            )
        })
    };
    let write_ids = || {
        CommitStep::Ids.time(|| match known_ids {
            Some(file) => Ok(file),
            None => write_framed_file(dir, &ids_name, IDMAP_KIND, FORMAT_VERSION, |out| {
                view.encode_id_maps(out)
            }),
        })
    };
    let write_meta = || {
        CommitStep::Meta.time(|| {
            write_framed_file(dir, &meta_name, META_KIND, meta_version, |out| {
                view.encode_meta(source, history, out, meta_version)
            })
        })
    };
    let ((written_source, segments), (ids, meta)) = pool().install(|| {
        rayon::join(
            || rayon::join(write_source, write_segments),
            || rayon::join(write_ids, write_meta),
        )
    });
    let (source_len, source_chunks) = written_source?;
    let (segments, segment_cache) = segments?;
    let (ids, meta) = (ids?, meta?);
    reached(Written::Files);
    // Until the manifest is there, so that no failure falls in between.
    let no_sync = faults.settle(dir)?;

    let step = Instant::now();
    fsync_open_dir(dir, &directory)?;
    // Commit point.
    let manifest = IndexManifest {
        name: name.to_owned(),
        generation: state.generation + 1,
        next_file_id: state.next_file_id(),
        meta,
        ids: ids.clone(),
        segments,
        source_len,
        source_chunks: source_chunks.clone(),
    };
    manifest.write(dir)?;
    drop(no_sync);
    reached(Written::Manifest);
    // Best-effort cleanup of the previous generation's files.
    if let Err(error) = manifest.collect_garbage(dir) {
        tracing::warn!(target: "surch_api::persist", index = name, %error,
            "could not remove files of a superseded generation; they are swept at next open");
    }
    CommitStep::Manifest.record(step.elapsed());

    let mut state = state.clone();
    state.generation = manifest.generation;
    state.segment_cache = segment_cache;
    state.ids = Some((view.id_maps_key(), ids));
    state.source_len = source_len;
    state.source_chunks = source_chunks;
    Ok(Committed { state, compacted })
}

/// The state of an index that was never committed.
fn fresh_state(data_dir: &DataDir, name: &str) -> Result<IndexPersistState, PersistError> {
    let dir = data_dir.index_dir(name);
    std::fs::create_dir_all(&dir).map_err(|error| PersistError::io(&dir, error))?;
    data_dir.sync_indices()?;
    Ok(IndexPersistState::fresh(dir))
}

impl InMemoryIndex {
    /// MVP L6: commit the current state of this index as a new generation in
    /// `data_dir`, for a caller that owns the index: it holds the store write
    /// lock and nobody writes.
    pub(super) fn persist(&mut self, data_dir: &DataDir, name: &str) -> Result<(), PersistError> {
        self.persist_inner(Some(data_dir), name)
    }

    /// Commit a reopened index in its own directory, for the
    /// legacy-segment migration at open: the persist state (directory
    /// and generation) came from the reopened manifest, so no
    /// [`DataDir`] is involved — the caller has not finished opening
    /// the root yet, and a second lock must never be taken. The
    /// generation machinery is the same one [`Self::persist`] drives;
    /// a failure leaves the previous generation committed, and the
    /// migration caller refuses the open on it.
    pub(super) fn persist_opened(&mut self, name: &str) -> Result<(), PersistError> {
        self.persist_inner(None, name)
    }

    fn persist_inner(
        &mut self,
        data_dir: Option<&DataDir>,
        name: &str,
    ) -> Result<(), PersistError> {
        if let Some(data_dir) = data_dir {
            data_dir.ensure_writable()?;
        };
        // Writes not yet sealed (e.g. `create_index` replayed on an index
        // with un-refreshed documents): seal them exactly as `_refresh`
        // would, so postings, id maps and `_source` describe the same
        // documents. A brand-new or freshly refreshed index has nothing
        // pending and is left untouched (same in-memory state as without a
        // data directory).
        let pending = self.index.merge_pending()
            || self.index.terms_dirty()
            || self.index.has_pending_tombstones()
            || !self.generation_is_empty()
            || !self.published_layers.is_empty()
            || !self.dead.is_empty();
        let error_dir = match data_dir {
            Some(data_dir) => data_dir.index_dir(name),
            None => self
                .persist
                .as_ref()
                .map_or_else(|| std::path::PathBuf::from(name), |state| state.dir.clone()),
        };
        let corrupt =
            |error: RefreshError| PersistError::corrupt(error_dir.clone(), error.to_string());
        if pending {
            self.finalize_terms_for_refresh().map_err(corrupt)?;
        }
        self.writer.open_source()?;
        let source = self.writer.settle_source()?;
        self.source_store = source.pin();
        if self.persist.is_none() {
            let Some(data_dir) = data_dir else {
                return Err(PersistError::corrupt(
                    &error_dir,
                    "committing an opened index without persist state",
                ));
            };
            self.persist = Some(fresh_state(data_dir, name)?);
        }
        let state = self.persist.as_ref().expect("set above");
        // A commit releases the versions of the deleted documents whose
        // retention window has passed instead of waiting for the next write.
        self.writer.history_mut().purge_expired_deletes_at_commit();
        // Fold pending tombstones into segment live_docs, disarming the
        // SegmentPersistCache identity trap so modified `.seg` files are
        // always rewritten before manifest commit.
        let dirty_segments = if self.index.has_pending_tombstones() {
            Arc::make_mut(&mut self.index).fold_pending_tombstones()
        } else {
            Vec::new()
        };
        let mut view = CommitView::of(self);
        let synced = self.writer.synced().clone();
        let committed = {
            let history = self.writer.history();
            write_generation(
                &mut view,
                Writing {
                    name,
                    history: &history,
                    source: &source,
                    synced: &synced,
                    faults: &self.writer.sync_faults,
                    state,
                    dirty_segments: &dirty_segments,
                },
                |_| {},
            )
        };
        let Committed { state, compacted } = match committed {
            Ok(committed) => committed,
            Err(RefreshError::Persist(error)) => return Err(error),
            Err(error) => return Err(corrupt(error)),
        };
        self.install_compacted(&compacted);
        self.persist = Some(state);
        self.committed_next_seq_no = self.published_next_seq_no;
        Ok(())
    }

    /// Take over what a commit made of the id maps. What the lanes have
    /// replaced meanwhile stays as they left it. The caller drops `compacted`,
    /// and with it what it replaces, off the store lock.
    fn install_compacted(&mut self, compacted: &Compacted) {
        if let Some((plan, folded)) = &compacted.folded {
            self.install_fold(plan, folded.clone());
        }
        if let Some((plan, merged)) = &compacted.tiers {
            self.install_tiers(plan, merged.clone());
        }
    }

    /// Bytes of the `IDMP` file of this index.
    #[cfg(test)]
    pub(super) fn encode_id_maps(&self, out: &mut FramedWriter) -> Result<(), PersistError> {
        CommitView::of(self).encode_id_maps(out)
    }
}

/// What a commit pinned.
struct Pinned {
    view: CommitView,
    history: WriteHistory,
    data_dir: Option<Arc<DataDir>>,
}

impl AppState {
    /// The commit turn of `index`, and its writer. `None` when there is no
    /// such index.
    fn commit_turn(&self, index: &str) -> Option<(Arc<IndexWriter>, CommitTurn)> {
        loop {
            let writer = self.writer_of(index)?;
            let turn = CommitTurn::wait(Arc::clone(&writer));
            // Whoever had the turn may have replaced the index.
            if self.with_view(index, &writer, |_| ()).is_some() {
                return Some((writer, turn));
            }
        }
    }

    /// Publish what was written so far and, in an index with a data directory,
    /// commit it: `POST _refresh`. Writes and searches go on meanwhile; what
    /// is written after the call may or may not be in the commit.
    ///
    /// A failure keeps the previous generation committed (crash-safe by
    /// construction) and is reported loudly: error log and
    /// `surch_persist_failures_total`.
    pub fn refresh_index(&self, index: &str) -> Result<(), RefreshError> {
        let started = Instant::now();
        let Some((writer, turn)) = self.commit_turn(index) else {
            return Ok(());
        };
        self.commit_beside_writes(index, &writer)
            .inspect_err(|error| {
                if let RefreshError::Persist(error) = error {
                    metrics::counter!("surch_persist_failures_total").increment(1);
                    tracing::error!(target: "surch_api::persist", index, %error,
                        "persisting the index failed; the previous generation stays committed");
                }
            })?;
        drop(turn);
        self.start_syncs(index, &writer);
        self.persist_changed_aliases()?;
        self.invalidate_search_cache(index);
        CommitStep::Total.record(started.elapsed());
        // Lot C Phase 1: give the memory of the folds and of the replaced
        // pieces back before the gauges are read, so that they show the
        // resident size after the purge rather than a passing peak. Only here:
        // a `_refresh` is rare.
        refresh_jemalloc_purge();
        refresh_memory_gauges(self, index);
        Ok(())
    }

    fn commit_beside_writes(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
    ) -> Result<(), RefreshError> {
        CommitStep::Settle.time(|| {
            self.log_deferred(index, self.publish_pending(index));
            // An index nothing was published to since its last commit keeps its
            // layout: a restored snapshot is served as it is.
            let changed = self.with_view(index, writer, |data| {
                !data.terms_finalized || data.index.merge_pending()
            });
            if changed == Some(true) {
                self.log_deferred(index, self.settle_merges(index, writer));
                self.fold_for_commit(index, writer);
            }
        });
        // The commit merges every forward map: what the lane is merging would
        // be merged twice.
        writer.tier_merges.cancel();
        let _tier_merges = writer.tier_merges.turn(true);

        let Some(pinned) = self.pin_for_commit(index, writer)? else {
            return Ok(());
        };
        if pinned.data_dir.is_some() {
            writer.open_source()?;
        }
        // After the pin, so that every document of the view is in it.
        let source = writer.settle_source()?;
        let Pinned {
            mut view,
            history,
            data_dir,
        } = pinned;
        let next_seq_no = view.next_seq_no;
        let Some(data_dir) = data_dir else {
            drop(view);
            // What was published during the last fold.
            self.fold_for_commit(index, writer);
            self.record_commit(index, writer, next_seq_no, None);
            return Ok(());
        };
        data_dir.ensure_writable()?;
        let state = self.persist_state(index, writer, &data_dir)?;
        let synced = writer.synced().clone();
        #[cfg(test)]
        self.pause_point(index_writer::PausePoint::CommitWrite);
        let reached = |_written: Written| {
            #[cfg(test)]
            self.pause_point(match _written {
                Written::Files => index_writer::PausePoint::CommitManifest,
                Written::Manifest => index_writer::PausePoint::CommitSweep,
            });
        };
        let committed = write_generation(
            &mut view,
            Writing {
                name: index,
                history: &history,
                source: &source,
                synced: &synced,
                faults: &writer.sync_faults,
                state: &state,
                dirty_segments: &[],
            },
            reached,
        )?;
        // The index is then the only owner of the slots it may empty.
        drop(view);
        #[cfg(test)]
        self.pause_point(index_writer::PausePoint::CommitInstall);
        CommitStep::Install
            .time(|| self.record_commit(index, writer, next_seq_no, Some(committed)));
        Ok(())
    }

    /// The published view and the history that goes with it. `None` when the
    /// index is gone.
    fn pin_for_commit(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
    ) -> Result<Option<Pinned>, RefreshError> {
        // The history is ahead of the view while a publish is in progress.
        let _no_publish = writer.publishing();
        let pinned = {
            let store = self.store.read().expect("store lock");
            let data = store.indices.get(index);
            let Some(data) = data.filter(|data| Arc::ptr_eq(&data.writer, writer)) else {
                return Ok(None);
            };
            // A faulted sealed segment fails the refresh, instead of being
            // named by a manifest.
            if let Some(error) = data.index.merge_failure() {
                return Err(error.clone().into());
            }
            (CommitView::of(data), store.data_dir.clone())
        };
        let (view, data_dir) = pinned;
        let history = match data_dir {
            Some(_) => {
                // A commit releases the versions of the deleted documents
                // whose retention window has passed instead of waiting for the
                // next write.
                writer.history_mut().purge_expired_deletes_at_commit();
                writer.history().clone()
            }
            None => WriteHistory::default(),
        };
        Ok(Some(Pinned {
            view,
            history,
            data_dir,
        }))
    }

    /// What was committed of the index so far. The names it gives are never
    /// given again, whatever becomes of the commit: a file of a failed one may
    /// be a link to a file the index still reads.
    fn persist_state(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        data_dir: &DataDir,
    ) -> Result<IndexPersistState, PersistError> {
        let known = self.with_view(index, writer, |data| data.persist.clone());
        if let Some(Some(state)) = known {
            return Ok(state);
        }
        let state = fresh_state(data_dir, index)?;
        let mut store = self.publish_lock();
        if let Some(data) = writer.view_mut(&mut store, index) {
            data.persist = Some(state.clone());
        }
        Ok(state)
    }

    /// Record that everything below `next_seq_no` is committed. An index
    /// nothing was published to since the pin also takes what the commit wrote
    /// for its own state: one forward map, and empty slots for its dead
    /// documents.
    fn record_commit(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        next_seq_no: u64,
        committed: Option<Committed>,
    ) {
        let mut store = self.publish_lock();
        let Some(data) = writer.view_mut(&mut store, index) else {
            return;
        };
        let committed = committed.map(|Committed { state, compacted }| {
            data.install_compacted(&compacted);
            (state, compacted)
        });
        let mut source_len = 0;
        let unchanged =
            data.published_next_seq_no == next_seq_no && data.published_layers.is_empty();
        if unchanged {
            data.empty_dead_slots();
            data.source_store = writer.source().pin();
            data.scroll_generation = Arc::default();
            data.terms_finalized = true;
        }
        let mut replaced = None;
        if let Some((mut state, compacted)) = committed {
            replaced = Some(compacted);
            if let (true, Some((key, _))) = (unchanged, &mut state.ids) {
                *key = CommitView::of(data).id_maps_key();
            }
            source_len = state.source_len;
            data.persist = Some(state);
            data.committed_next_seq_no = next_seq_no;
        }
        let (base, published_below) = (data.id_base(), data.generation_ordinal);
        drop(store);
        drop(replaced);
        writer.synced().source.forget_below(source_len);
        writer.rebase(base, published_below);
    }

    /// Write the aliases if they are not what was last written: every change
    /// of them writes them, unless it failed.
    fn persist_changed_aliases(&self) -> Result<(), PersistError> {
        let store = self.store.read().expect("store lock");
        match &store.data_dir {
            Some(data_dir) if !data_dir.has_written(&store.aliases) => store.persist_aliases(),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Whoever asks for the turn last gets it last, even when it asks while
    /// the turn changes hands.
    #[test]
    fn commit_turns_are_first_come_first_served() {
        let app = AppState::default();
        app.create_index("docs", None, serde_json::json!({}), BTreeMap::new());
        let writer = app.writer_of("docs").unwrap();
        let turn = CommitTurn::wait(Arc::clone(&writer));
        let (served, order) = std::sync::mpsc::channel();
        for n in 0..8 {
            let (served, waiting) = (served.clone(), Arc::clone(&writer));
            std::thread::spawn(move || {
                let _turn = CommitTurn::wait(waiting);
                served.send(n).unwrap();
            });
            while writer.commits.lock().next < n + 2 {
                std::thread::yield_now();
            }
        }
        assert!(order.try_recv().is_err());
        drop(turn);
        let last = CommitTurn::wait(Arc::clone(&writer));
        assert_eq!(order.try_iter().collect::<Vec<u64>>(), Vec::from_iter(0..8));
        assert!(writer.commits.is_taken());
        drop(last);
        assert!(!writer.commits.is_taken());
    }
}
