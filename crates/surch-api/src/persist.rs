//! MVP L6 — opt-in data directory (`SURCH_DATA_DIR`), see
//! `docs/ops/persistence.md` for the operator view and
//! `docs/paper/persistence-iceberg-architecture.md` for the design.
//!
//! This module owns the on-disk *catalog*: the data-directory layout, the
//! per-index manifest (atomically replaced, Iceberg-style), the binary
//! codec of the index mapping, the root alias file and the crash-recovery
//! sweeps. The per-index payload (id maps, `_source` store, segments) is
//! written by `state.rs` (`InMemoryIndex::persist`) and `surch-index`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::Value;
use surch_index::document_index::{PersistedSegment, SegmentPersistCache};
use surch_index::mapping::{
    AnalysisSettings, AnalyzerName, FieldMapping, FieldPrefixes, FieldType, IndexMapping,
    IndexOptions,
};
use surch_store::persist::{
    atomic_replace_framed, fsync_dir, fsync_open_dir, is_tmp_name, FramedReader, FramedWriter,
    PersistError, PersistedFile, Result,
};

/// Version of every framed file written by this module (`MANI`, `META`,
/// `IDMP`, `ALIA`). Any incompatible change bumps it; older/newer files
/// then fail closed with an explicit version error at startup.
pub(crate) const FORMAT_VERSION: u32 = 1;
/// Version of the `META` file (mapping + analysis codec). Bumped to 2 by
/// lot L2: `custom_normalizer` per field, the `settings.analysis` block
/// stored as its declared JSON, and an analysis change (default `text`
/// analyzer `standard` instead of `simple`, `pattern_replace` char filters,
/// normalizer chains) that makes postings written by version 1 inconsistent
/// with the query-side analysis. A version-1 directory fails closed and must
/// be re-indexed.
///
/// Bumped to 3 by lot L1c: the per-field JSON value kinds the
/// aggregation doc-values path relies on are appended after the index
/// state. A version-2 file still opens (its kinds are `unknown`, so
/// aggregations keep the `_source` path until the next full rebuild).
///
/// Bumped to 4 by the ES dynamic string mapping lot: every field mapping
/// carries its `ignore_above`. Version-3 and version-2 files still open:
/// their fields have no `ignore_above` (the parameter did not exist, no
/// value was ever dropped).
///
/// Bumped to 5 to commit write sequence numbers and versions alongside the
/// documents. Older files seed them from the existing document ID slots.
/// Version 6 preserves field index options for span query validation.
pub(crate) const META_FORMAT_VERSION: u32 = 5;
pub(crate) const META_FORMAT_VERSION_V6: u32 = 6;
/// A previous `META` version, still readable (no document write history).
pub(crate) const META_FORMAT_VERSION_V4: u32 = 4;
/// A previous `META` version, still readable (no `ignore_above`).
pub(crate) const META_FORMAT_VERSION_V3: u32 = 3;
/// A previous `META` version, still readable (no value kinds, no
/// `ignore_above`).
pub(crate) const META_FORMAT_VERSION_V2: u32 = 2;

#[cfg(test)]
thread_local! {
    /// Test seam: the `META` version the current thread writes, to produce
    /// a directory in a previous format.
    pub(crate) static META_WRITE_VERSION_FOR_TEST: std::cell::Cell<u32> =
        const { std::cell::Cell::new(META_FORMAT_VERSION) };
}

/// Write v6 only when the mapping needs the index-options slot.
pub(crate) fn meta_write_version_for(mapping: &IndexMapping) -> u32 {
    #[cfg(test)]
    {
        let version = META_WRITE_VERSION_FOR_TEST.with(std::cell::Cell::get);
        if version != META_FORMAT_VERSION {
            return version;
        }
    }
    fn has_index_options(field: &FieldMapping) -> bool {
        field.index_options.is_some() || field.fields.values().any(has_index_options)
    }

    if mapping.fields().any(|(_, field)| has_index_options(field)) {
        META_FORMAT_VERSION_V6
    } else {
        META_FORMAT_VERSION
    }
}
pub(crate) const MANIFEST_KIND: [u8; 4] = *b"MANI";
pub(crate) const META_KIND: [u8; 4] = *b"META";
pub(crate) const IDMAP_KIND: [u8; 4] = *b"IDMP";
const ALIASES_KIND: [u8; 4] = *b"ALIA";

pub(crate) const MANIFEST_NAME: &str = "MANIFEST";
pub(crate) const SOURCE_NAME: &str = "source.dat";
const CATALOG_VERSION: u32 = 2;
const PENDING: &str = "PENDING";
type Aliases = BTreeMap<String, BTreeMap<String, Value>>;
const ALIASES_NAME: &str = "ALIASES";
const LOCK_NAME: &str = "LOCK";
const INDICES_DIR: &str = "indices";
const SPILL_DIR: &str = "tmp";
const INDEX_DIR_PREFIX: &str = "i-";
const DELETED_PREFIX: &str = ".deleted-";

/// Environment variable enabling persistence. Unset = historical in-memory
/// behaviour, bit-for-bit unchanged.
pub const DATA_DIR_ENV: &str = "SURCH_DATA_DIR";

/// Root of an opened data directory. Holds the exclusive `LOCK` for the
/// lifetime of the process state (two servers on one directory would
/// interleave manifests).
#[derive(Debug)]
pub struct DataDir {
    root: PathBuf,
    /// Kept open, like the next one, so that a catalog change that has started
    /// can end without a file descriptor left.
    root_dir: File,
    indices: File,
    lock: File,
    /// The aliases last written, when nothing failed since.
    written_aliases: Mutex<Option<Aliases>>,
    recovery_required: AtomicBool,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) enum CatalogChange {
    Restore(String),
    Delete(Vec<String>),
}

/// EMFILE or ENFILE: a file could not be opened. [`atomic_replace_framed`] opens
/// all it needs before its rename, so it has then changed nothing.
fn is_out_of_files(error: &PersistError) -> bool {
    matches!(error, PersistError::Io { source, .. }
        if matches!(source.raw_os_error(), Some(23 | 24)))
}

impl Drop for DataDir {
    /// Closing the file is not enough: between its fork and its exec, a child
    /// process holds a copy of it, and with it the lock.
    fn drop(&mut self) {
        if let Err(error) = self.lock.unlock() {
            tracing::warn!(root = %self.root.display(), %error,
                "the data directory stays locked until its file is closed");
        }
    }
}

impl DataDir {
    /// Create the layout if needed and take the exclusive lock.
    pub(crate) fn open(root: &Path) -> Result<Self> {
        for dir in [
            root.to_path_buf(),
            root.join(INDICES_DIR),
            root.join(SPILL_DIR),
        ] {
            fs::create_dir_all(&dir).map_err(|source| PersistError::io(&dir, source))?;
        }
        let lock_path = root.join(LOCK_NAME);
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|source| PersistError::io(&lock_path, source))?;
        lock.try_lock().map_err(|error| {
            PersistError::io(
                &lock_path,
                std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    format!("data directory already in use by another Surch process ({error})"),
                ),
            )
        })?;
        let directory = |dir: PathBuf| File::open(&dir).map_err(|e| PersistError::io(dir, e));
        Ok(Self {
            root: root.to_path_buf(),
            root_dir: directory(root.to_path_buf())?,
            indices: directory(root.join(INDICES_DIR))?,
            lock,
            written_aliases: Mutex::default(),
            recovery_required: AtomicBool::new(false),
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Spill directory for segment tempfiles: same filesystem as the index
    /// directories, so sealing a segment is a hard link, not a copy.
    pub fn spill_dir(&self) -> PathBuf {
        self.root.join(SPILL_DIR)
    }

    /// L6.2: a fresh private directory under `tmp/` for a snapshot pin or a
    /// restore staging area. Same filesystem as `indices/` (hard links and
    /// the final `rename` stay atomic) and wiped by [`Self::sweep_orphans`]
    /// at the next start, so a crash mid-snapshot or mid-restore leaves
    /// nothing behind.
    pub(crate) fn staging_dir(&self, tag: &str) -> Result<PathBuf> {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        let dir = self
            .spill_dir()
            .join(format!("{tag}-{}-{nanos}-{seq}", std::process::id()));
        fs::create_dir_all(&dir).map_err(|source| PersistError::io(&dir, source))?;
        Ok(dir)
    }

    fn sync_root(&self) -> Result<()> {
        fsync_open_dir(&self.root, &self.root_dir)
    }

    /// Make the entries of [`Self::indices_dir`] durable.
    pub(crate) fn sync_indices(&self) -> Result<()> {
        fsync_open_dir(&self.indices_dir(), &self.indices)
    }

    pub(crate) fn indices_dir(&self) -> PathBuf {
        self.root.join(INDICES_DIR)
    }

    pub(crate) fn index_dir(&self, name: &str) -> PathBuf {
        self.indices_dir().join(encode_index_dir_name(name))
    }

    /// Crash recovery, step 1: drop every leftover of an interrupted
    /// process — spill tempfiles, half-deleted index directories, and
    /// transient alias files. None of them is ever referenced by a
    /// committed manifest.
    pub(crate) fn sweep_orphans(&self) -> Result<()> {
        let spill = self.spill_dir();
        for entry in read_dir(&spill)? {
            let path = entry.path();
            let _ = if path.is_dir() {
                fs::remove_dir_all(&path)
            } else {
                fs::remove_file(&path)
            };
        }
        let indices = self.indices_dir();
        for entry in read_dir(&indices)? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with(DELETED_PREFIX) {
                let _ = fs::remove_dir_all(entry.path());
            }
        }
        for entry in read_dir(&self.root)? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_tmp_name(&name) {
                let _ = fs::remove_file(entry.path());
            }
        }
        self.sync_indices()?;
        self.sync_root()
    }

    /// Index directories present on disk (committed or not).
    pub(crate) fn index_dirs(&self) -> Result<Vec<PathBuf>> {
        let mut dirs: Vec<PathBuf> = read_dir(&self.indices_dir())?
            .into_iter()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(INDEX_DIR_PREFIX)
            })
            .map(|entry| entry.path())
            .collect();
        dirs.sort();
        Ok(dirs)
    }

    /// Delete an index directory crash-safely: one atomic rename out of the
    /// `i-*` namespace (after which the index is gone for any future open),
    /// then the recursive removal (finished by [`Self::sweep_orphans`] if
    /// the process dies in between).
    pub(crate) fn remove_index_dir(&self, name: &str) -> Result<()> {
        let dir = self.index_dir(name);
        if !dir.try_exists().map_err(|e| PersistError::io(&dir, e))? {
            return Ok(());
        }
        // The encoded name can already fill NAME_MAX. Appending it to
        // the graveyard prefix would make even restart replay fail.
        let graveyard = self
            .indices_dir()
            .join(format!("{DELETED_PREFIX}{}", uuid::Uuid::new_v4()));
        fs::rename(&dir, &graveyard).map_err(|source| PersistError::io(&dir, source))?;
        self.sync_indices()?;
        #[cfg(test)]
        crate::state::crash_at("graveyard");
        // The index is gone: this only gives its disk space back, and needs
        // file descriptors. The next start does it if it fails.
        if let Err(error) = fs::remove_dir_all(&graveyard) {
            tracing::warn!(path = %graveyard.display(), %error,
                "the files of a deleted index stay until the next start");
        }
        Ok(())
    }

    // A failed directory sync after rename has an ambiguous outcome.
    // Freeze durable mutations until reopen can resolve the journal.
    pub(crate) fn ensure_writable(&self) -> Result<()> {
        if self.recovery_required.load(Ordering::Acquire) {
            return Err(PersistError::corrupt(
                &self.root,
                "catalog recovery requires restart",
            ));
        }
        Ok(())
    }

    fn require_recovery(&self, error: &PersistError) {
        self.recovery_required.store(true, Ordering::Release);
        tracing::error!(%error, "catalog recovery requires restart");
    }

    // Catalog writers serialize the entire transaction. Only ALIASES
    // commits the UUID. Undo a restore or replay deletes on restart.
    pub(crate) fn begin_change(&self, change: &CatalogChange) -> Result<String> {
        self.ensure_writable()?;
        let id = uuid::Uuid::new_v4().to_string();
        atomic_replace_framed(&self.root, PENDING, *b"PEND", FORMAT_VERSION, |out| {
            out.put_str(&id)?;
            out.put_str(&serde_json::to_string(change).expect("catalog names serialize"))
        })
        .inspect_err(|e| {
            // Without a file descriptor nothing was renamed: see there.
            if !is_out_of_files(e) {
                self.require_recovery(e);
            }
        })?;
        Ok(id)
    }

    pub(crate) fn finish_change(&self, change: &CatalogChange, committed: bool) -> Result<()> {
        self.ensure_writable()?;
        let result = (|| {
            match change {
                CatalogChange::Restore(target) if !committed => self.remove_index_dir(target)?,
                CatalogChange::Delete(names) if committed => {
                    for name in names {
                        self.remove_index_dir(name)?;
                    }
                }
                _ => {}
            }
            let path = self.root.join(PENDING);
            fs::remove_file(&path).map_err(|e| PersistError::io(path, e))?;
            self.sync_root()
        })();
        result.inspect_err(|e| self.require_recovery(e))
    }

    pub(crate) fn commit_deletes(&self, aliases: &Aliases, deleted: &[String]) -> Result<()> {
        if deleted.is_empty() {
            return self.write_aliases(aliases);
        }
        let change = CatalogChange::Delete(deleted.to_vec());
        let id = self.begin_change(&change)?;
        #[cfg(test)]
        crate::state::crash_at("delete-intent");
        let commit = self.commit_aliases(aliases, &id);
        #[cfg(test)]
        crate::state::crash_at("delete-committed");
        // After commit the durable pending record owns any unfinished
        // renames. A cleanup failure fences writes until startup replay.
        let _ = self.finish_change(&change, commit.is_ok());
        commit
    }

    /// Whether the last thing written of the aliases is `aliases`.
    pub(crate) fn has_written(&self, aliases: &Aliases) -> bool {
        self.written_aliases().as_ref() == Some(aliases)
    }

    fn written_aliases(&self) -> std::sync::MutexGuard<'_, Option<Aliases>> {
        self.written_aliases
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(crate) fn write_aliases(&self, aliases: &Aliases) -> Result<()> {
        self.commit_aliases(aliases, "")
    }

    pub(crate) fn commit_aliases(&self, aliases: &Aliases, transaction: &str) -> Result<()> {
        self.ensure_writable()?;
        *self.written_aliases() = None;
        atomic_replace_framed(
            &self.root,
            ALIASES_NAME,
            ALIASES_KIND,
            if transaction.is_empty() {
                FORMAT_VERSION
            } else {
                CATALOG_VERSION
            },
            |out| {
                if !transaction.is_empty() {
                    out.put_str(transaction)?;
                }
                out.put_u64(aliases.len() as u64)?;
                for (alias, targets) in aliases {
                    out.put_str(alias)?;
                    out.put_u64(targets.len() as u64)?;
                    for (index, definition) in targets {
                        out.put_str(index)?;
                        put_json(out, definition)?;
                    }
                }
                Ok(())
            },
        )
        .inspect_err(|e| {
            // atomic_replace_framed reports the parent for a post-rename fsync
            // error, and opens it before the rename.
            let in_root = matches!(e, PersistError::Io { path, .. } if path == &self.root);
            if in_root && !is_out_of_files(e) {
                self.require_recovery(e);
            }
        })?;
        *self.written_aliases() = Some(aliases.clone());
        Ok(())
    }

    pub(crate) fn recover_catalog(&self) -> Result<Aliases> {
        let (aliases, committed) = self.read_aliases()?;
        let path = self.root.join(PENDING);
        if path.try_exists().map_err(|e| PersistError::io(&path, e))? {
            let mut input = FramedReader::open(&path, *b"PEND", FORMAT_VERSION)?;
            let id = input.get_str()?;
            let change = serde_json::from_str(&input.get_str()?)
                .map_err(|e| PersistError::corrupt(&path, e.to_string()))?;
            input.finish()?;
            self.finish_change(&change, id == committed)?;
        }
        Ok(aliases)
    }

    fn read_aliases(&self) -> Result<(Aliases, String)> {
        let path = self.root.join(ALIASES_NAME);
        if !path.try_exists().map_err(|e| PersistError::io(&path, e))? {
            return Ok((BTreeMap::new(), String::new()));
        }
        let (mut input, transaction) =
            match FramedReader::open(&path, ALIASES_KIND, CATALOG_VERSION) {
                Ok(mut reader) => {
                    let id = reader.get_str()?;
                    (reader, id)
                }
                Err(PersistError::VersionMismatch {
                    found: FORMAT_VERSION,
                    ..
                }) => (
                    FramedReader::open(&path, ALIASES_KIND, FORMAT_VERSION)?,
                    String::new(),
                ),
                Err(error) => return Err(error),
            };
        let count = input.get_count(8)?;
        let mut aliases = BTreeMap::new();
        for _ in 0..count {
            let alias = input.get_str()?;
            let target_count = input.get_count(8)?;
            let mut targets = BTreeMap::new();
            for _ in 0..target_count {
                let index = input.get_str()?;
                targets.insert(index, get_json(&mut input)?);
            }
            aliases.insert(alias, targets);
        }
        input.finish()?;
        Ok((aliases, transaction))
    }
}

fn read_dir(dir: &Path) -> Result<Vec<fs::DirEntry>> {
    fs::read_dir(dir)
        .map_err(|source| PersistError::io(dir, source))?
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|source| PersistError::io(dir, source))
}

/// Injective, filesystem-safe directory name for an index: `i-` prefix
/// (never `.`/`..`, never hidden), `[a-z0-9._-]` kept, every other byte
/// `%XX`-escaped. The manifest stores the real name; the directory name is
/// only a locator.
pub(crate) fn encode_index_dir_name(name: &str) -> String {
    let mut out = String::from(INDEX_DIR_PREFIX);
    for byte in name.bytes() {
        if byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-' | b'.')
        {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

pub(crate) fn put_json(out: &mut FramedWriter, value: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(value).expect("serde_json::Value always serialises");
    out.put_bytes(&bytes)
}

pub(crate) fn get_json(input: &mut FramedReader) -> Result<Value> {
    let bytes = input.get_bytes()?;
    serde_json::from_slice(&bytes).map_err(|error| input.corrupt(format!("invalid JSON: {error}")))
}

// ---------------------------------------------------------------------------
// Mapping codec — structural and exhaustive (no lossy JSON round trip): every
// `FieldMapping` attribute, sub-fields and the `settings.analysis` block.
// ---------------------------------------------------------------------------

fn field_type_tag(field_type: FieldType) -> u8 {
    match field_type {
        FieldType::Text => 0,
        FieldType::Keyword => 1,
        FieldType::Integer => 2,
        FieldType::Long => 3,
        FieldType::Short => 4,
        FieldType::Byte => 5,
        FieldType::Float => 6,
        FieldType::Double => 7,
        FieldType::Boolean => 8,
        FieldType::Date => 9,
        FieldType::GeoPoint => 10,
        FieldType::Object => 11,
        FieldType::Array => 12,
        FieldType::Unknown => 13,
    }
}

fn field_type_from_tag(input: &FramedReader, tag: u8) -> Result<FieldType> {
    Ok(match tag {
        0 => FieldType::Text,
        1 => FieldType::Keyword,
        2 => FieldType::Integer,
        3 => FieldType::Long,
        4 => FieldType::Short,
        5 => FieldType::Byte,
        6 => FieldType::Float,
        7 => FieldType::Double,
        8 => FieldType::Boolean,
        9 => FieldType::Date,
        10 => FieldType::GeoPoint,
        11 => FieldType::Object,
        12 => FieldType::Array,
        13 => FieldType::Unknown,
        other => return Err(input.corrupt(format!("unknown field type tag {other}"))),
    })
}

fn analyzer_tag(analyzer: Option<AnalyzerName>) -> u8 {
    match analyzer {
        None => 0,
        Some(AnalyzerName::Standard) => 1,
        Some(AnalyzerName::Simple) => 2,
        Some(AnalyzerName::Stop) => 3,
        Some(AnalyzerName::Keyword) => 4,
        Some(AnalyzerName::Whitespace) => 5,
        Some(AnalyzerName::Norm) => 6,
    }
}

fn analyzer_from_tag(input: &FramedReader, tag: u8) -> Result<Option<AnalyzerName>> {
    Ok(match tag {
        0 => None,
        1 => Some(AnalyzerName::Standard),
        2 => Some(AnalyzerName::Simple),
        3 => Some(AnalyzerName::Stop),
        4 => Some(AnalyzerName::Keyword),
        5 => Some(AnalyzerName::Whitespace),
        6 => Some(AnalyzerName::Norm),
        other => return Err(input.corrupt(format!("unknown analyzer tag {other}"))),
    })
}

fn put_field_mapping(out: &mut FramedWriter, field: &FieldMapping, version: u32) -> Result<()> {
    out.put_u8(field_type_tag(field.field_type))?;
    out.put_u8(analyzer_tag(field.analyzer))?;
    out.put_opt_str(field.custom_analyzer.as_deref())?;
    out.put_u8(analyzer_tag(field.search_analyzer))?;
    out.put_opt_str(field.custom_search_analyzer.as_deref())?;
    out.put_u8(match field.norms {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    })?;
    out.put_u8(analyzer_tag(field.normalizer))?;
    out.put_opt_str(field.custom_normalizer.as_deref())?;
    match field.index_prefixes {
        Some(prefixes) => {
            out.put_u8(1)?;
            out.put_u64(prefixes.min_chars as u64)?;
            out.put_u64(prefixes.max_chars as u64)?;
        }
        None => out.put_u8(0)?,
    }
    out.put_opt_str(field.date_format.as_deref())?;
    if version >= META_FORMAT_VERSION_V4 {
        match field.ignore_above {
            Some(limit) => {
                out.put_u8(1)?;
                out.put_u32(limit as u32)?;
            }
            None => out.put_u8(0)?,
        }
    }
    if version >= META_FORMAT_VERSION_V6 {
        out.put_u8(match field.index_options {
            None => 0,
            Some(IndexOptions::Docs) => 1,
            Some(IndexOptions::Freqs) => 2,
            Some(IndexOptions::Positions) => 3,
            Some(IndexOptions::Offsets) => 4,
        })?;
    }
    out.put_u64(field.fields.len() as u64)?;
    for (name, sub) in &field.fields {
        out.put_str(name)?;
        put_field_mapping(out, sub, version)?;
    }
    Ok(())
}

fn get_field_mapping(input: &mut FramedReader, depth: u32, version: u32) -> Result<FieldMapping> {
    if depth > 16 {
        return Err(input.corrupt("mapping nesting too deep"));
    }
    let tag = input.get_u8()?;
    let field_type = field_type_from_tag(input, tag)?;
    let tag = input.get_u8()?;
    let analyzer = analyzer_from_tag(input, tag)?;
    let custom_analyzer = input.get_opt_str()?;
    let tag = input.get_u8()?;
    let search_analyzer = analyzer_from_tag(input, tag)?;
    let custom_search_analyzer = input.get_opt_str()?;
    let norms = match input.get_u8()? {
        0 => None,
        1 => Some(false),
        2 => Some(true),
        other => return Err(input.corrupt(format!("invalid norms tag {other}"))),
    };
    let tag = input.get_u8()?;
    let normalizer = analyzer_from_tag(input, tag)?;
    let custom_normalizer = input.get_opt_str()?;
    let index_prefixes = match input.get_u8()? {
        0 => None,
        1 => Some(FieldPrefixes {
            min_chars: input.get_u64()? as usize,
            max_chars: input.get_u64()? as usize,
        }),
        other => return Err(input.corrupt(format!("invalid option tag {other}"))),
    };
    let date_format = input.get_opt_str()?;
    let ignore_above = if version >= META_FORMAT_VERSION_V4 {
        match input.get_u8()? {
            0 => None,
            1 => Some(input.get_u32()? as i32),
            other => return Err(input.corrupt(format!("invalid option tag {other}"))),
        }
    } else {
        None
    };
    let index_options = if version >= META_FORMAT_VERSION_V6 {
        match input.get_u8()? {
            0 => None,
            1 => Some(IndexOptions::Docs),
            2 => Some(IndexOptions::Freqs),
            3 => Some(IndexOptions::Positions),
            4 => Some(IndexOptions::Offsets),
            other => return Err(input.corrupt(format!("invalid index_options tag {other}"))),
        }
    } else {
        None
    };
    let count = input.get_count(8)?;
    let mut fields = BTreeMap::new();
    for _ in 0..count {
        let name = input.get_str()?;
        fields.insert(name, get_field_mapping(input, depth + 1, version)?);
    }
    Ok(FieldMapping {
        index_options,
        field_type,
        analyzer,
        custom_analyzer,
        search_analyzer,
        custom_search_analyzer,
        norms,
        normalizer,
        custom_normalizer,
        index_prefixes,
        date_format,
        ignore_above,
        fields,
    })
}

/// Field mappings, then the declared `settings.analysis` object verbatim
/// (JSON). The analysis chains are recompiled from it at load, so what is
/// persisted is exactly what `PUT /:index` accepted.
///
/// `version` is the `META` format being written or read (see
/// [`META_FORMAT_VERSION`]).
pub(crate) fn put_mapping(
    out: &mut FramedWriter,
    mapping: &IndexMapping,
    version: u32,
) -> Result<()> {
    let fields: Vec<(&str, &FieldMapping)> = mapping.fields().collect();
    out.put_u64(fields.len() as u64)?;
    for (name, field) in fields {
        out.put_str(name)?;
        put_field_mapping(out, field, version)?;
    }
    put_json(out, &mapping.analysis().to_value())
}

pub(crate) fn get_mapping(input: &mut FramedReader, version: u32) -> Result<IndexMapping> {
    let mut mapping = IndexMapping::new();
    let count = input.get_count(8)?;
    for _ in 0..count {
        let name = input.get_str()?;
        let field = get_field_mapping(input, 0, version)?;
        mapping.set_field_mapping(name, field);
    }
    let analysis = get_json(input)?;
    let analysis = AnalysisSettings::from_analysis_value(&analysis)
        .map_err(|error| input.corrupt(format!("invalid persisted analysis: {error}")))?;
    mapping.set_analysis(analysis);
    Ok(mapping)
}

// ---------------------------------------------------------------------------
// Index manifest
// ---------------------------------------------------------------------------

/// One committed generation of an index. Lists every file that is alive;
/// anything else in the index directory is an orphan of an interrupted
/// persist and is deleted at open.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IndexManifest {
    pub name: String,
    pub generation: u64,
    pub next_file_id: u64,
    /// `META`: mapping, settings, counters, `_source` block directory,
    /// index-wide side postings.
    pub meta: PersistedFile,
    /// `IDMP`: dense uid <-> doc_id maps and packed `_source` slots.
    pub ids: PersistedFile,
    pub segments: Vec<PersistedSegment>,
    /// Valid prefix of the append-only `source.dat`.
    pub source_len: u64,
    /// `(end_offset, blake3 of [previous end, end_offset))`, one entry per
    /// generation that grew `source.dat` — verification stays O(new bytes)
    /// per persist instead of re-hashing the whole store.
    pub source_chunks: Vec<(u64, [u8; 32])>,
}

impl IndexManifest {
    pub(crate) fn write(&self, dir: &Path) -> Result<()> {
        atomic_replace_framed(dir, MANIFEST_NAME, MANIFEST_KIND, FORMAT_VERSION, |out| {
            out.put_str(&self.name)?;
            out.put_u64(self.generation)?;
            out.put_u64(self.next_file_id)?;
            self.meta.encode(out)?;
            self.ids.encode(out)?;
            out.put_u64(self.segments.len() as u64)?;
            for segment in &self.segments {
                segment.encode(out)?;
            }
            out.put_u64(self.source_len)?;
            out.put_u64(self.source_chunks.len() as u64)?;
            for (end, hash) in &self.source_chunks {
                out.put_u64(*end)?;
                out.put_raw(hash)?;
            }
            Ok(())
        })
        .map(|_| ())
    }

    pub(crate) fn read(dir: &Path) -> Result<Self> {
        let manifest = Self::decode_file(&dir.join(MANIFEST_NAME))?;
        if encode_index_dir_name(&manifest.name)
            != dir.file_name().unwrap_or_default().to_string_lossy()
        {
            return Err(PersistError::corrupt(
                dir.join(MANIFEST_NAME),
                format!(
                    "manifest names index {:?}, which does not match its directory",
                    manifest.name
                ),
            ));
        }
        Ok(manifest)
    }

    /// Decode a `MANIFEST` file without tying it to its directory name
    /// (L6.2 restore: the snapshot's manifest names the source index and is
    /// rewritten under the restored name before the directory goes live).
    pub(crate) fn decode_file(path: &Path) -> Result<Self> {
        let mut input = FramedReader::open(path, MANIFEST_KIND, FORMAT_VERSION)?;
        let name = input.get_str()?;
        let generation = input.get_u64()?;
        let next_file_id = input.get_u64()?;
        let meta = PersistedFile::decode(&mut input)?;
        let ids = PersistedFile::decode(&mut input)?;
        let count = input.get_count(8)?;
        let mut segments = Vec::with_capacity(count);
        for _ in 0..count {
            segments.push(PersistedSegment::decode(&mut input)?);
        }
        let source_len = input.get_u64()?;
        let count = input.get_count(40)?;
        let mut source_chunks = Vec::with_capacity(count);
        let mut previous = 0u64;
        for _ in 0..count {
            let end = input.get_u64()?;
            let mut hash = [0u8; 32];
            input.get_raw(&mut hash)?;
            if end <= previous {
                return Err(input.corrupt("source chunks are not strictly increasing"));
            }
            previous = end;
            source_chunks.push((end, hash));
        }
        if previous != source_len {
            return Err(input.corrupt("source chunks do not cover the recorded source length"));
        }
        input.finish()?;
        Ok(Self {
            name,
            generation,
            next_file_id,
            meta,
            ids,
            segments,
            source_len,
            source_chunks,
        })
    }

    /// Every file name the manifest keeps alive (besides itself and
    /// `source.dat`).
    pub(crate) fn live_files(&self) -> impl Iterator<Item = &PersistedFile> {
        [&self.meta, &self.ids]
            .into_iter()
            .chain(self.segments.iter().flat_map(PersistedSegment::files))
    }

    /// Verify every immutable data file (`.pst` / `.sub`) and the source
    /// chunks. Framed files (`.seg`, `META`, `IDMP`) are verified while
    /// they are decoded.
    pub(crate) fn verify_data_files(&self, dir: &Path, full: bool) -> Result<()> {
        for segment in &self.segments {
            for file in segment.postings.iter().chain(segment.subfields.iter()) {
                file.verify(dir, full)?;
            }
        }
        let source = dir.join(SOURCE_NAME);
        if self.source_len > 0 {
            let found = fs::metadata(&source)
                .map_err(|error| PersistError::io(&source, error))?
                .len();
            if found < self.source_len {
                return Err(PersistError::LengthMismatch {
                    path: source,
                    expected: self.source_len,
                    found,
                });
            }
            if full {
                let mut start = 0;
                for (end, hash) in &self.source_chunks {
                    if surch_store::persist::hash_file_range(&source, start, *end)? != *hash {
                        return Err(PersistError::ChecksumMismatch { path: source });
                    }
                    start = *end;
                }
            }
        }
        Ok(())
    }

    /// Collect only orphaned files in this writer's naming scheme.
    /// Unknown sidecars and directories may belong to a newer reader.
    pub(crate) fn collect_garbage(&self, dir: &Path) -> Result<()> {
        let live: std::collections::BTreeSet<&str> =
            self.live_files().map(|file| file.name.as_str()).collect();
        let mut removed = false;
        for entry in read_dir(dir)? {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name == MANIFEST_NAME || name == SOURCE_NAME || live.contains(name.as_str()) {
                continue;
            }
            if !owned_generation_file(&name)
                || !entry
                    .file_type()
                    .map_err(|e| PersistError::io(entry.path(), e))?
                    .is_file()
            {
                continue;
            }
            fs::remove_file(entry.path())
                .map_err(|source| PersistError::io(entry.path(), source))?;
            removed = true;
        }
        if removed {
            fsync_dir(dir)?;
        }
        Ok(())
    }
}

fn owned_generation_file(name: &str) -> bool {
    static OWNED: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"^(?:MANIFEST\.tmp\.[0-9]+\.[0-9]+\.[0-9]+|seg-[0-9]{8,20}\.(?:pst|seg|sub)|ids-[0-9]{8,20}\.ids|meta-[0-9]{8,20}\.meta)$")
            .expect("generation filename pattern")
    });
    OWNED.is_match(name)
}

/// Per-index persistence bookkeeping, owned by `InMemoryIndex` once the
/// index has been persisted at least once (or reopened).
#[derive(Clone, Debug)]
pub(crate) struct IndexPersistState {
    pub dir: PathBuf,
    pub generation: u64,
    /// Shared by the copies of this state: a name given to a commit that
    /// failed is not given again.
    pub next_file_id: Arc<AtomicU64>,
    pub segment_cache: SegmentPersistCache,
    /// The last persisted id maps, rewritten only when the maps changed since.
    /// No key when they are not those of any state of the index.
    pub ids: Option<(Option<crate::state::IdMapsKey>, PersistedFile)>,
    pub source_len: u64,
    pub source_chunks: Vec<(u64, [u8; 32])>,
}

impl IndexPersistState {
    pub(crate) fn fresh(dir: PathBuf) -> Self {
        Self {
            dir,
            generation: 0,
            next_file_id: Arc::new(AtomicU64::new(1)),
            segment_cache: SegmentPersistCache::default(),
            ids: None,
            source_len: 0,
            source_chunks: Vec::new(),
        }
    }

    pub(crate) fn file_name(&self, extension: &str) -> String {
        let id = self.take_file_ids(1);
        format!("{extension}-{id:08}.{extension}")
    }

    /// The first of `count` numbers no file was named after.
    pub(crate) fn take_file_ids(&self, count: u64) -> u64 {
        self.next_file_id.fetch_add(count, Ordering::Relaxed)
    }

    pub(crate) fn next_file_id(&self) -> u64 {
        self.next_file_id.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Pin the write-history test clock for the scope (guard resets on
    /// drop, including panic unwind). Delete-retention expiry is
    /// wall-clock based, so an unpinned round-trip test can flake
    /// under full-suite load when the 60 s window lapses between the
    /// delete and the persist encode.
    struct NowPinGuard;
    impl NowPinGuard {
        fn pin(now: u64) -> Self {
            crate::state::set_test_now_ms(now);
            Self
        }
    }
    impl Drop for NowPinGuard {
        fn drop(&mut self) {
            crate::state::set_test_now_ms(0);
        }
    }

    #[test]
    fn index_dir_names_are_injective_and_safe() {
        assert_eq!(encode_index_dir_name("deces-2026"), "i-deces-2026");
        assert_eq!(encode_index_dir_name(".."), "i-..");
        assert_eq!(encode_index_dir_name("a/b"), "i-a%2Fb");
        assert_eq!(encode_index_dir_name("A%"), "i-%41%25");
        assert_ne!(encode_index_dir_name("a%2Fb"), encode_index_dir_name("a/b"));
    }

    fn scratch_dir(tag: &str) -> crate::test_scratch::Scratch {
        crate::test_scratch::Scratch::new(tag)
    }

    fn meta_version_on_disk(root: &Path, index: &str) -> u32 {
        let dir = root.join(INDICES_DIR).join(encode_index_dir_name(index));
        let manifest = IndexManifest::read(&dir).expect("index manifest reads");
        let bytes = fs::read(dir.join(manifest.meta.name)).expect("committed META reads");
        assert_eq!(&bytes[4..8], &META_KIND);
        u32::from_le_bytes(bytes[8..12].try_into().expect("version bytes"))
    }

    #[test]
    fn meta_version_depends_on_index_options_and_round_trips() {
        use crate::state::AppState;
        use serde_json::json;

        for (options, version) in [
            (None, META_FORMAT_VERSION),
            (Some("freqs"), META_FORMAT_VERSION_V6),
        ] {
            let root = scratch_dir("meta-index-options");
            let mut subfield = json!({"type": "text"});
            if let Some(options) = options {
                subfield["index_options"] = json!(options);
            }
            let mapping = IndexMapping::from_properties_value(&json!({
                "name": {"type": "text", "fields": {"sub": subfield}}
            }))
            .unwrap();
            {
                let app = AppState::open_with_data_dir(&root).unwrap();
                app.create_index("names", Some(mapping.clone()), json!({}), BTreeMap::new());
                app.index_document("names", "1", json!({"name": "Martin"}));
                app.refresh_index("names").unwrap();
            }
            assert_eq!(meta_version_on_disk(&root, "names"), version);
            let app = AppState::open_with_data_dir(&root).unwrap();
            assert_eq!(app.count("names"), 1);
            assert_eq!(app.index_mapping("names").unwrap(), mapping);
        }
    }

    /// `META` format 4 adds `ignore_above`. A format-3 directory (written
    /// before the parameter existed) reopens with `ignore_above = None` on
    /// every field, serves its documents, and is rewritten in the current format by
    /// the next commit, after which `ignore_above` round-trips.
    #[test]
    fn meta_v3_directory_reopens_and_upgrades() {
        use crate::state::AppState;
        use serde_json::json;

        let root = scratch_dir("v3");
        let mapping = IndexMapping::from_properties_value(&json!({
            "CODE": { "type": "keyword" },
            "NOM": { "type": "text", "fields": { "raw": { "type": "keyword" } } }
        }))
        .expect("mapping parses");

        // 1. A directory committed in format 3 (no `ignore_above` slot).
        {
            META_WRITE_VERSION_FOR_TEST.with(|version| version.set(META_FORMAT_VERSION_V3));
            let app = AppState::open_with_data_dir(&root).expect("data dir opens");
            app.create_index("old", Some(mapping.clone()), json!({}), BTreeMap::new());
            app.index_document("old", "1", json!({"CODE": "A1", "NOM": "MARTIN"}));
            app.refresh_index("old").unwrap();
            META_WRITE_VERSION_FOR_TEST.with(|version| version.set(META_FORMAT_VERSION));
        }
        assert_eq!(meta_version_on_disk(&root, "old"), META_FORMAT_VERSION_V3);

        // 2. It reopens under the current code: same mapping, no limit.
        {
            let app = AppState::open_with_data_dir(&root).expect("v3 directory reopens");
            assert_eq!(app.count("old"), 1);
            let reopened = app.index_mapping("old").expect("mapping survives");
            assert_eq!(reopened, mapping);
            assert_eq!(reopened.field("CODE").expect("CODE").ignore_above, None);
            assert_eq!(
                reopened
                    .resolve_field("NOM.raw")
                    .expect("NOM.raw")
                    .ignore_above,
                None
            );

            // 3. The next commit writes the current format; a dynamic string field
            // brings its `ignore_above: 256` keyword sub-field.
            app.index_document(
                "old",
                "2",
                json!({"CODE": "B2", "NOM": "DURAND", "note": "x"}),
            );
            app.refresh_index("old").unwrap();
        }
        assert_eq!(meta_version_on_disk(&root, "old"), META_FORMAT_VERSION);

        // 4. The current format round-trips `ignore_above`.
        {
            let app = AppState::open_with_data_dir(&root).expect("upgraded directory reopens");
            assert_eq!(app.count("old"), 2);
            let reopened = app.index_mapping("old").expect("mapping survives");
            assert_eq!(
                reopened.field("note").expect("note"),
                &FieldMapping::dynamic_string()
            );
            assert_eq!(
                reopened
                    .resolve_field("note.keyword")
                    .expect("note.keyword")
                    .ignore_above,
                Some(256)
            );
            assert_eq!(reopened.field("CODE").expect("CODE").ignore_above, None);
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn f16_meta_v2_directory_reopens_with_unknown_value_kinds() {
        use crate::state::{AppState, EveryValue};
        use serde_json::json;
        use surch_store::persist::{open_framed_file, write_framed_file};

        struct MetaVersionGuard(u32);
        impl Drop for MetaVersionGuard {
            fn drop(&mut self) {
                META_WRITE_VERSION_FOR_TEST.with(|version| version.set(self.0));
            }
        }

        let root = scratch_dir("f16-meta-v2");
        let doc = json!({"NOM": "martin"});
        {
            let _version = MetaVersionGuard(
                META_WRITE_VERSION_FOR_TEST.with(|version| version.replace(META_FORMAT_VERSION_V3)),
            );
            let mapping = IndexMapping::from_properties_value(&json!({
                "NOM": { "type": "text", "fields": { "raw": { "type": "keyword" } } }
            }))
            .unwrap();
            let app = AppState::open_with_data_dir(&root).unwrap();
            app.create_index("old", Some(mapping), json!({}), BTreeMap::new());
            app.index_document("old", "1", doc.clone());
            app.refresh_index("old").unwrap();
        }
        assert_eq!(meta_version_on_disk(&root, "old"), META_FORMAT_VERSION_V3);
        {
            let app = AppState::open_with_data_dir(&root).unwrap();
            app.with_search_reader("old", |reader| {
                assert_eq!(reader.unwrap().every_value("NOM.raw"), EveryValue::Column);
            });
        }

        let dir = root.join(INDICES_DIR).join(encode_index_dir_name("old"));
        let mut manifest = IndexManifest::read(&dir).unwrap();
        let mut input =
            open_framed_file(&dir, &manifest.meta, META_KIND, META_FORMAT_VERSION_V3).unwrap();
        let mut payload = vec![0; usize::try_from(input.remaining()).unwrap()];
        input.get_raw(&mut payload).unwrap();
        input.finish().unwrap();
        let (v2_payload, value_kinds) = payload.split_at(payload.len() - 5);
        assert_eq!(value_kinds, [0; 5], "known kinds with an empty table");
        let old_meta = dir.join(&manifest.meta.name);
        let legacy_meta_name = "legacy-v2.meta";
        manifest.meta = write_framed_file(
            &dir,
            legacy_meta_name,
            META_KIND,
            META_FORMAT_VERSION_V2,
            |out| out.put_raw(v2_payload),
        )
        .unwrap();
        manifest.write(&dir).unwrap();
        fs::remove_file(old_meta).unwrap();
        assert_eq!(meta_version_on_disk(&root, "old"), META_FORMAT_VERSION_V2);

        for version in [META_FORMAT_VERSION_V2, META_FORMAT_VERSION] {
            let app = AppState::open_with_data_dir(&root).unwrap();
            assert_eq!(meta_version_on_disk(&root, "old"), version);
            assert_eq!(app.get_document("old", "1"), Some(doc.clone()));
            app.with_search_reader("old", |reader| {
                assert_eq!(reader.unwrap().every_value("NOM.raw"), EveryValue::Postings);
            });
            if version == META_FORMAT_VERSION_V2 {
                app.refresh_index("old").unwrap();
                assert_eq!(meta_version_on_disk(&root, "old"), META_FORMAT_VERSION);
                // This fixture name is outside the generation sweep's pattern.
                fs::remove_file(dir.join(legacy_meta_name)).unwrap();
            }
        }
    }

    #[test]
    fn meta_v4_seeds_revisions_from_surviving_document_slots() {
        use crate::state::{AppState, DocumentRevision};
        use serde_json::json;

        let root = scratch_dir("v4-write-history");
        {
            META_WRITE_VERSION_FOR_TEST.with(|version| version.set(META_FORMAT_VERSION_V4));
            let app = AppState::open_with_data_dir(&root).unwrap();
            app.index_document("old", "1", json!({"note": "first"}));
            app.index_document("old", "2", json!({"note": "second"}));
            app.index_document("old", "2", json!({"note": "updated"}));
            app.delete_document("old", "1");
            app.refresh_index("old").unwrap();
            META_WRITE_VERSION_FOR_TEST.with(|version| version.set(META_FORMAT_VERSION));
        }
        assert_eq!(meta_version_on_disk(&root, "old"), META_FORMAT_VERSION_V4);
        {
            let app = AppState::open_with_data_dir(&root).unwrap();
            assert_eq!(
                app.get_document_with_revision("old", "2"),
                Some((
                    json!({"note": "updated"}),
                    DocumentRevision {
                        version: 1,
                        // Mint-new overwrite allocates doc_id 2 for "updated".
                        seq_no: 2
                    }
                ))
            );
            assert!(app.get_document_with_revision("old", "1").is_none());
            app.index_document("old", "2", json!({"note": "new"}));
            assert_eq!(
                app.get_document_with_revision("old", "2"),
                Some((
                    json!({"note": "new"}),
                    DocumentRevision {
                        version: 2,
                        seq_no: 3
                    }
                ))
            );
            app.refresh_index("old").unwrap();
        }
        assert_eq!(meta_version_on_disk(&root, "old"), META_FORMAT_VERSION);
        let _ = fs::remove_dir_all(&root);
    }

    /// Tests that start processes run beside the ones that reopen a directory.
    #[test]
    fn a_directory_reopens_while_processes_start() {
        let stop = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                while !stop.load(Ordering::Relaxed) {
                    let mut child = std::process::Command::new("true");
                    child.spawn().unwrap().wait().unwrap();
                }
            });
            let root = crate::test_scratch::Scratch::new("reopen-race");
            let failed = (0..2_000).find_map(|_| DataDir::open(&root).err());
            stop.store(true, Ordering::Relaxed);
            assert!(failed.is_none(), "{failed:?}");
        });
    }

    #[test]
    fn meta_v5_round_trips_insert_steps_and_revisions() {
        use crate::state::{AppState, DocumentRevision};
        use serde_json::json;
        let _now = NowPinGuard::pin(1_700_000_000_000);

        let root = scratch_dir("v5-write-history");
        {
            let app = AppState::open_with_data_dir(&root).unwrap();
            for id in 0..3 {
                app.index_document("live", &id.to_string(), json!({"note": id}));
            }
            // The delete spends a sequence number without minting a document
            // id, so the insert below opens an insertion step.
            app.delete_document("live", "1");
            app.index_document("live", "recreated", json!({"note": "again"}));
            // A second write on a live id is a revision, not an insert.
            app.index_document("live", "2", json!({"note": "updated"}));
            app.refresh_index("live").unwrap();
        }
        {
            let app = AppState::open_with_data_dir(&root).unwrap();
            assert_eq!(app.count("live"), 3);
            assert_eq!(
                app.get_document_with_revision("live", "0"),
                Some((
                    json!({"note": 0}),
                    DocumentRevision {
                        version: 1,
                        seq_no: 0
                    }
                ))
            );
            assert_eq!(
                app.get_document_with_revision("live", "recreated"),
                Some((
                    json!({"note": "again"}),
                    DocumentRevision {
                        version: 1,
                        seq_no: 4
                    }
                ))
            );
            assert_eq!(
                app.get_document_with_revision("live", "2"),
                Some((
                    json!({"note": "updated"}),
                    DocumentRevision {
                        version: 2,
                        seq_no: 5
                    }
                ))
            );
            // The delete tombstone survives the commit: recreating the id
            // continues its version instead of restarting at 1.
            app.index_document("live", "1", json!({"note": "back"}));
            assert_eq!(
                app.get_document_with_revision("live", "1"),
                Some((
                    json!({"note": "back"}),
                    DocumentRevision {
                        version: 3,
                        seq_no: 6
                    }
                ))
            );
            app.refresh_index("live").unwrap();
        }
        {
            let app = AppState::open_with_data_dir(&root).unwrap();
            assert_eq!(app.count("live"), 4);
            assert_eq!(
                app.get_document_with_revision("live", "1"),
                Some((
                    json!({"note": "back"}),
                    DocumentRevision {
                        version: 3,
                        seq_no: 6
                    }
                ))
            );
        }
        let _ = fs::remove_dir_all(&root);
    }
}
