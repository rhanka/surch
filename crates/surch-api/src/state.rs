use std::{
    cell::RefCell,
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    fs::OpenOptions,
    io::Write,
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use flate2::{Compress, Compression, Decompress, FlushCompress, FlushDecompress, Status};
use fst::Map;
use rayon::prelude::*;
use serde_json::Value;
use surch_index::{
    document_index::{
        batch::{AnalyzedBatch, NOT_INSERTED},
        prefix_layers::PrefixJoin,
        stored_subfield_value, DocumentIndex, MergeError, SegmentPersistCache,
        SegmentPostingsAdvance, SegmentPostingsCursor, SegmentedPostings, SegmentedPostingsError,
        SubfieldColumnReadError, SubfieldExtrasError, SubfieldLists,
    },
    fuzzy::DamerauLevenshteinAutomaton,
    mapping::{
        AnalysisSettings, AnalyzerName, FieldMapping, FieldType, IndexMapping, ResolvedAnalyzer,
    },
    memory::MemoryUsage,
    postings::{
        BlockMeta, BlockedEncodeStats, PostingsBlockSkipIter, PostingsList, PostingsReadError,
    },
    roaring::RoaringDocSet,
};
use surch_search::fuzzy::{
    fuzzy_token_plan, select_top_fuzzy_terms, FuzzyQueryConfig, FuzzyTermMatch, ScoredFuzzyTerm,
};
use surch_types::execution::{CancelCause, ExecutionContext, Stage};
use zstd::bulk::{Compressor as ZstdCompressor, Decompressor as ZstdDecompressor};

#[cfg(test)]
thread_local! {
    static MEMORY_WALKS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn document_index_memory_usage(index: &DocumentIndex) -> MemoryUsage {
    #[cfg(test)]
    MEMORY_WALKS.set(MEMORY_WALKS.get() + 1);
    surch_index::memory::document_index_memory_usage(index)
}

/// `mmap M1` (P1 du plan persistance segments + manifest, cf.
/// `docs/paper/persistence-iceberg-architecture.md` §10) — cherry-pick
/// adapte du commit `3c864af` reverte a tort le 2026-06-09. Le timeout
/// 58 min observe sur `mmap M1.1` (`c2fd9ad`) etait du au **bug Artillery
/// bulk-search stall pre-existant** ET a l'**extension ext4 1-10 ms par
/// `pwrite` en bout de fichier** (1.36 M × 5 ms ≈ 113 min, cf.
/// `docs/paper/memory-campaign-blocker.md` §"Diagnostic"). On corrige les
/// deux : (1) on cherry-pick l'esprit du store file-backed (pas le commit
/// litteral car il faut composer avec l'option B compression
/// post-refresh mergee depuis dans `febbc86`) ; (2) on ajoute
/// `posix_fallocate(64 MiB)` a la creation du segment pour pre-allouer
/// une extent contigue, ce qui ramene chaque `pwrite` a un cout O(1)
/// independant de la taille courante du fichier.
///
/// Le module reste a l'interieur de `state.rs` — il n'a pas vocation a
/// etre reutilise par d'autres crates, et P2 (manifest atomique) le
/// migrera vers `surch-store` avec une API segments multi-instances.
///
/// Chantier D1 (`.remote/d1-source-blocs.md`) : ce module ne connait plus
/// que des BYTES OPAQUES (append / pread / reset / jauges). Toute la
/// logique de regroupement en blocs compresses vit dans [`SourceStore`],
/// un wrapper de niveau parent qui l'enveloppe — de sorte que les deux
/// branches `cfg` (linux `pwrite` / fallback `Vec<u8>`) restent triviales
/// et qu'il n'y ait qu'UNE implementation du format de bloc.
#[cfg(target_os = "linux")]
mod source_segment {
    use std::{
        fs::{File, OpenOptions},
        os::unix::{fs::FileExt, io::AsRawFd},
        path::PathBuf,
        sync::{Arc, Condvar, Mutex, MutexGuard},
    };

    use surch_store::persist::{PersistError, SyncFaults};

    /// Lot M6: a growth reserves whole pieces of this size, and at most
    /// [`LARGEST_STEP`] past the bytes that need it.
    const RESERVED_PIECE: u64 = 64 << 10;
    const LARGEST_STEP: u64 = 64 << 20;

    /// The size to reserve for a file that must hold `end` bytes. Nothing is
    /// reserved for an index that holds nothing; then each growth about doubles
    /// the file, so that a small index holds little disk and a bulk load grows
    /// its file rarely: it is the extension of the file at every write that
    /// costs, not its size.
    fn reservation(end: u64) -> u64 {
        (end + end.min(LARGEST_STEP)).next_multiple_of(RESERVED_PIECE)
    }

    /// Stands for a growth in progress in [`ReservedWrites`]: past every
    /// offset.
    const GROWTH: u64 = u64::MAX;

    /// `mmap M1` — segment `_source` append-only file-backed, indexe par
    /// `doc_id` interne. `idx[doc_id] = Some((offset, length))` pour
    /// les docs vivants, `None` pour les supprimes (sparse). Reads via
    /// Linux `pread` (`FileExt::read_exact_at`) — concurrent search
    /// share `Arc<File>` sans verrou applicatif.
    #[derive(Debug)]
    pub(super) struct SourceSegment {
        /// Opened by the first caller that needs room: an index can then be
        /// made, and refuse its writes, without a file descriptor left.
        file: Option<Arc<File>>,
        next_offset: u64,
        /// Taille deja `posix_fallocate`-ee, en octets. Le but est
        /// d'eviter l'extension ext4 *par bloc 4 KiB* a chaque `pwrite`.
        /// Sur un disque plein, une ecriture sous cette taille a sa place.
        allocated: u64,
        /// Test hook: the size past which the disk is full.
        #[cfg(test)]
        pub(super) disk_limit: Arc<std::sync::atomic::AtomicU64>,
        /// Test hook: every `fsync` fails.
        #[cfg(test)]
        pub(super) refuse_sync: Arc<std::sync::atomic::AtomicBool>,
        /// Plus grosse taille `next_offset` jamais atteinte depuis la
        /// creation du segment. Pas reset par `reset()` — sert a la
        /// gauge `surch_index_disk_segment_peak_bytes` (axe #19) pour
        /// que le scrape post-refresh voie la mesure pic-disque,
        /// pas le 0 post-truncate de la compaction.
        peak_offset: u64,
        /// Writes that have their place in the file and are not done.
        reserved: Arc<ReservedWrites>,
        path: PathBuf,
        /// MVP L6: `true` when the file is the data directory's
        /// `source.dat` (reopened at startup). The manifest owns it then:
        /// `Drop` must not unlink it.
        persistent: bool,
    }

    impl Default for SourceSegment {
        fn default() -> Self {
            let id = uuid::Uuid::new_v4();
            // MVP L6: `spill_dir()` is `TMPDIR` unless the server runs with
            // `SURCH_DATA_DIR`, in which case it is `<data>/tmp` (same
            // filesystem as the index directories, so persisting links the
            // file instead of copying it).
            let path = surch_index::postings::spill_dir().join(format!("surch-source-{id}.dat"));
            Self {
                file: None,
                next_offset: 0,
                allocated: 0,
                #[cfg(test)]
                disk_limit: Arc::new(u64::MAX.into()),
                #[cfg(test)]
                refuse_sync: Arc::default(),
                peak_offset: 0,
                reserved: Arc::default(),
                path,
                persistent: false,
            }
        }
    }

    impl SourceSegment {
        /// Create the file, unless it is there. It never empties one: bytes
        /// have a place only in a file, and the new one must not exist.
        pub(super) fn open(&mut self) -> std::io::Result<()> {
            if self.file.is_none() {
                let mut options = OpenOptions::new();
                options.read(true).write(true).create_new(true);
                self.file = Some(Arc::new(options.open(&self.path)?));
            }
            Ok(())
        }

        /// The file. A segment without one holds no byte.
        fn file(&self) -> std::io::Result<&Arc<File>> {
            let missing = || std::io::Error::from(std::io::ErrorKind::NotFound);
            self.file.as_ref().ok_or_else(missing)
        }

        // The scroll only reads the append-only prefix. The writer retains
        // sole responsibility for unlinking its path.
        pub(super) fn pin(&self) -> Self {
            Self {
                file: self.file.clone(),
                next_offset: self.next_offset,
                allocated: self.allocated,
                #[cfg(test)]
                disk_limit: self.disk_limit.clone(),
                #[cfg(test)]
                refuse_sync: self.refuse_sync.clone(),
                peak_offset: self.peak_offset,
                reserved: self.reserved.clone(),
                path: self.path.clone(),
                persistent: true,
            }
        }

        /// MVP L6 (`docs/ops/persistence.md`): reopen the data directory's
        /// `source.dat`, keeping exactly the manifest-verified prefix `len`
        /// (anything past it was appended after the last committed
        /// generation and is discarded). Appends resume at `len`.
        pub(super) fn open_persisted(path: &std::path::Path, len: u64) -> std::io::Result<Self> {
            let file = OpenOptions::new().read(true).write(true).open(path)?;
            if file.metadata()?.len() < len {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!("{} is shorter than its manifest", path.display()),
                ));
            }
            file.set_len(len)?;
            Ok(Self {
                file: Some(Arc::new(file)),
                next_offset: len,
                allocated: len,
                #[cfg(test)]
                disk_limit: Arc::new(u64::MAX.into()),
                #[cfg(test)]
                refuse_sync: Arc::default(),
                peak_offset: len,
                reserved: Arc::default(),
                path: path.to_path_buf(),
                persistent: true,
            })
        }

        pub(super) fn path(&self) -> &std::path::Path {
            &self.path
        }

        /// MVP L6: shrink the file to the written bytes and the `needed`
        /// ones to come, dropping the rest of the `posix_fallocate` reserve.
        /// While writes are in progress the reserve stays: more of them are
        /// about to use it.
        pub(super) fn trim(&mut self, needed: u64) {
            let kept = self.next_offset.saturating_add(needed);
            if self.allocated <= kept || !self.reserved.lock().is_empty() {
                return;
            }
            let trimmed = self.file().and_then(|file| {
                match file.metadata()?.len() >= self.next_offset {
                    true => file.set_len(kept),
                    // `sync` reports it.
                    false => Ok(()),
                }
            });
            match trimmed {
                Ok(()) => self.allocated = kept,
                Err(error) => tracing::warn!(
                    target: "surch_api::source_store",
                    %error,
                    "could not give the reserve of the source store back"
                ),
            }
        }

        /// Wait until every byte this segment covers is written.
        pub(super) fn wait_written(&self) {
            let mut reserved = self.reserved.lock();
            while reserved.iter().any(|&offset| offset < self.next_offset) {
                reserved = self
                    .reserved
                    .done
                    .wait(reserved)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }

        /// MVP L6: `fsync` the file, so a committed manifest only ever points
        /// at durable bytes. `faults` remembers a failed `fsync`, and no other
        /// error.
        pub(super) fn sync(&self, faults: &SyncFaults) -> Result<(), PersistError> {
            let file = self.whole_file();
            let file = file.map_err(|error| PersistError::io(&self.path, error))?;
            faults.note(&self.path, self.fsync(|| file.sync_all()))
        }

        /// Send what was written so far to the disk, ahead of [`Self::sync`].
        pub(super) fn sync_written(&self, faults: &SyncFaults) -> Result<(), PersistError> {
            let file = self.file();
            let file = file.map_err(|error| PersistError::io(&self.path, error))?;
            faults.sync(&self.path, || self.fsync(|| file.sync_data()))
        }

        fn whole_file(&self) -> std::io::Result<&Arc<File>> {
            let file = self.file()?;
            match file.metadata()?.len() < self.next_offset {
                true => Err(std::io::ErrorKind::UnexpectedEof.into()),
                false => Ok(file),
            }
        }

        fn fsync(&self, sync: impl FnOnce() -> std::io::Result<()>) -> std::io::Result<()> {
            #[cfg(test)]
            if self.refuse_sync.load(std::sync::atomic::Ordering::Relaxed) {
                return Err(std::io::Error::other("no space"));
            }
            sync()
        }

        /// Bytes of the file that are on the disk, written or reserved.
        #[cfg(test)]
        pub(super) fn disk_bytes(&self) -> u64 {
            use std::os::unix::fs::MetadataExt;
            let file = self.file.as_ref();
            file.map_or(0, |file| file.metadata().expect("metadata").blocks() * 512)
        }

        /// Make sure the next `length` bytes have room on the disk. On an
        /// error nothing changed: what is stored stays readable, and the
        /// caller must not store more.
        pub(super) fn ensure(&mut self, length: u64) -> std::io::Result<()> {
            let end = self.next_offset.saturating_add(length);
            if end <= self.allocated {
                return Ok(());
            }
            self.open()?;
            let file = self.file()?;
            let grown = self.growth(file, reservation(end)).run().or_else(|_| {
                // Nearly full: take what is needed and nothing more.
                self.growth(file, end).run()
            });
            self.allocated = self.allocated.max(grown?);
            Ok(())
        }

        fn growth(&self, file: &Arc<File>, to: u64) -> Growth {
            Growth {
                file: Arc::clone(file),
                #[cfg(test)]
                disk_limit: self.disk_limit.clone(),
                from: self.next_offset,
                to,
                reserved: None,
            }
        }

        /// The growth to make before [`Self::ensure`] has to: that one holds
        /// up the other writers, this one runs without holding the store.
        /// `None` while the room left is comfortable, or another caller makes
        /// it.
        pub(super) fn plan_growth(&self, length: u64) -> Option<Growth> {
            let end = self.next_offset.saturating_add(length);
            if self.allocated >= end + end.min(LARGEST_STEP) / 2 {
                return None;
            }
            // The first write opens the file.
            let file = self.file.as_ref()?;
            let mut reserved = self.reserved.lock();
            if reserved.contains(&GROWTH) {
                return None;
            }
            reserved.push(GROWTH);
            let mut growth = self.growth(file, reservation(end));
            growth.reserved = Some(Arc::clone(&self.reserved));
            Some(growth)
        }

        /// A planned growth reached the size `to`.
        pub(super) fn grown(&mut self, to: u64) {
            self.allocated = self.allocated.max(to);
        }

        /// Append `bytes` au segment, retourne `(offset, length)` pour
        /// stocker dans le `BTreeMap<Arc<str>, SourceBlob>`.
        pub(super) fn append(&mut self, bytes: &[u8]) -> std::io::Result<(u64, u32)> {
            self.ensure(bytes.len() as u64)?;
            self.file()?.write_all_at(bytes, self.next_offset)?;
            Ok((self.advance(bytes.len()), bytes.len() as u32))
        }

        /// Lot M3: give `bytes` their place in the segment, to be written by
        /// [`ReservedWrite::run`] without holding the store: writing can wait
        /// for the disk. Fails if nobody made room for them.
        pub(super) fn reserve(&mut self, bytes: Vec<u8>) -> std::io::Result<(u64, ReservedWrite)> {
            let file = Arc::clone(self.file()?);
            let offset = self.advance(bytes.len());
            self.reserved.lock().push(offset);
            let write = ReservedWrite {
                file,
                reserved: Arc::clone(&self.reserved),
                #[cfg(test)]
                disk_limit: self.disk_limit.clone(),
                bytes,
                offset,
            };
            Ok((offset, write))
        }

        /// The offset of the next `length` bytes.
        fn advance(&mut self, length: usize) -> u64 {
            let offset = self.next_offset;
            self.next_offset = offset.saturating_add(length as u64);
            self.peak_offset = self.peak_offset.max(self.next_offset);
            offset
        }

        /// Read `length` bytes at `offset` via `pread`. Concurrent-safe
        /// (no lock applicatif), share `Arc<File>` entre threads.
        pub(super) fn read(&self, offset: u64, length: u32) -> Vec<u8> {
            let mut buf = vec![0u8; length as usize];
            self.file()
                .and_then(|file| file.read_exact_at(&mut buf, offset))
                .expect("source store segment file should accept positional read");
            buf
        }

        /// Reset le segment a vide : truncate le fichier a 0. Appele par `compact_after_refresh` une
        /// fois que TOUS les `SourceBlob::OnDisk` ont ete migres en
        /// `Compressed` — les bytes du segment sont alors orphelins
        /// (plus reference par aucun slot `documents`).
        #[cfg(test)]
        pub(super) fn reset(&mut self) {
            let Some(file) = &self.file else {
                return;
            };
            if Arc::strong_count(file) > 1 {
                *self = Self::default();
                return;
            }
            if let Err(err) = file.set_len(0) {
                tracing::warn!(
                    target: "surch_api::source_store",
                    ?err,
                    "failed to truncate source store segment; segment file will keep its on-disk size"
                );
                return;
            }
            self.next_offset = 0;
            self.allocated = 0;
        }

        /// Taille on-disk effective du segment (bytes ecrits, hors
        /// reserve `posix_fallocate`). Exposee pour l'axe #19 (mesure
        /// disque) — la gauge dediee sera branchee par P2 (manifest +
        /// `_cat/indices?bytes=b`). `allow(dead_code)` en attendant.
        pub(super) fn bytes_written(&self) -> u64 {
            self.next_offset
        }

        /// Pic on-disk depuis la creation : `max(next_offset)` jamais
        /// reset par `reset()`. C'est la mesure utile pour l'axe disque
        /// #19 puisque le scrape #20 arrive APRES `_refresh` qui
        /// declenche `compact_after_refresh` -> `reset()` -> 0.
        pub(super) fn peak_bytes_written(&self) -> u64 {
            self.peak_offset
        }
    }

    /// Offsets of the writes in progress.
    #[derive(Debug, Default)]
    struct ReservedWrites {
        offsets: Mutex<Vec<u64>>,
        done: Condvar,
    }

    impl ReservedWrites {
        fn remove(&self, offset: u64) {
            let mut offsets = self.lock();
            if let Some(at) = offsets.iter().position(|&known| known == offset) {
                offsets.swap_remove(at);
            }
            drop(offsets);
            self.done.notify_all();
        }

        /// A list of numbers, valid whatever its last holder was doing.
        fn lock(&self) -> MutexGuard<'_, Vec<u64>> {
            self.offsets
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }
    }

    /// Bytes that have their place in the segment and are not written yet.
    pub(super) struct ReservedWrite {
        file: Arc<File>,
        reserved: Arc<ReservedWrites>,
        #[cfg(test)]
        disk_limit: Arc<std::sync::atomic::AtomicU64>,
        bytes: Vec<u8>,
        offset: u64,
    }

    impl ReservedWrite {
        pub(super) fn run(self) -> std::io::Result<()> {
            #[cfg(test)]
            check_limit(&self.disk_limit, self.offset + self.bytes.len() as u64)?;
            self.file.write_all_at(&self.bytes, self.offset)
        }
    }

    impl Drop for ReservedWrite {
        fn drop(&mut self) {
            self.reserved.remove(self.offset);
        }
    }

    /// Room to reserve on the disk for bytes that are not written yet.
    pub(super) struct Growth {
        file: Arc<File>,
        #[cfg(test)]
        disk_limit: Arc<std::sync::atomic::AtomicU64>,
        from: u64,
        to: u64,
        /// Holds [`GROWTH`] until the growth is dropped.
        reserved: Option<Arc<ReservedWrites>>,
    }

    impl Growth {
        /// Returns the size reached.
        pub(super) fn run(&self) -> std::io::Result<u64> {
            #[cfg(test)]
            check_limit(&self.disk_limit, self.to)?;
            fallocate(&self.file, self.from, self.to)?;
            Ok(self.to)
        }
    }

    impl Drop for Growth {
        fn drop(&mut self) {
            if let Some(reserved) = &self.reserved {
                reserved.remove(GROWTH);
            }
        }
    }

    #[cfg(test)]
    fn check_limit(limit: &std::sync::atomic::AtomicU64, end: u64) -> std::io::Result<()> {
        match end > limit.load(std::sync::atomic::Ordering::Relaxed) {
            true => Err(std::io::Error::from_raw_os_error(libc::ENOSPC)),
            false => Ok(()),
        }
    }

    /// `posix_fallocate` of the bytes `from..to`, which are not written yet.
    /// A file system that cannot do it is no error: each write then extends the
    /// file. A full disk is then seen by the write of a block, after its
    /// documents were acknowledged: they stay in memory and commits fail.
    #[allow(unsafe_code)]
    fn fallocate(file: &File, from: u64, to: u64) -> std::io::Result<()> {
        let out_of_range = |_| std::io::Error::from(std::io::ErrorKind::FileTooLarge);
        let start = i64::try_from(from).map_err(out_of_range)?;
        let length = i64::try_from(to - from).map_err(out_of_range)?;
        loop {
            // SAFETY: `file.as_raw_fd()` est valide pendant la vie de `file` ;
            // `posix_fallocate` ne touche pas les bytes (zero-fill mais a la
            // longueur, pas du contenu) ; les arguments sont des entiers positifs.
            let errno = unsafe { libc::posix_fallocate(file.as_raw_fd(), start, length) };
            return match errno {
                0 => Ok(()),
                libc::EINVAL | libc::EOPNOTSUPP => {
                    static WARNED: std::sync::Once = std::sync::Once::new();
                    WARNED.call_once(|| {
                        tracing::warn!(
                            errno,
                            "this file system reserves no disk space: when it is full, \
                             acknowledged documents may be impossible to commit"
                        );
                    });
                    Ok(())
                }
                libc::EINTR => continue,
                errno => Err(std::io::Error::from_raw_os_error(errno)),
            };
        }
    }

    impl Drop for SourceSegment {
        fn drop(&mut self) {
            if !self.persistent {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }
}

/// Fallback non-Linux : tampon in-RAM derriere la meme API. Cible de
/// release est Linux distroless cc-debian12, mais le code doit
/// continuer a builder/tester sur macOS dev sans pulling `libc::
/// posix_fallocate`.
#[cfg(not(target_os = "linux"))]
mod source_segment {
    use surch_store::persist::{PersistError, SyncFaults};

    pub(super) struct ReservedWrite;

    impl ReservedWrite {
        pub(super) fn run(self) -> std::io::Result<()> {
            Ok(())
        }
    }

    pub(super) struct Growth;

    impl Growth {
        pub(super) fn run(&self) -> std::io::Result<u64> {
            Ok(0)
        }
    }

    #[derive(Debug, Default)]
    pub(super) struct SourceSegment {
        buf: std::sync::Arc<Vec<u8>>,
    }

    impl SourceSegment {
        pub(super) fn pin(&self) -> Self {
            Self {
                buf: self.buf.clone(),
            }
        }

        /// MVP L6: the data directory targets Linux; this fallback only
        /// keeps the crate building elsewhere.
        pub(super) fn open_persisted(path: &std::path::Path, len: u64) -> std::io::Result<Self> {
            let mut buf = std::fs::read(path)?;
            buf.truncate(len as usize);
            Ok(Self { buf: buf.into() })
        }

        pub(super) fn path(&self) -> &std::path::Path {
            std::path::Path::new("")
        }

        pub(super) fn open(&mut self) -> std::io::Result<()> {
            Ok(())
        }

        pub(super) fn trim(&mut self, _needed: u64) {}

        pub(super) fn ensure(&mut self, _length: u64) -> std::io::Result<()> {
            Ok(())
        }

        pub(super) fn plan_growth(&self, _length: u64) -> Option<Growth> {
            None
        }

        pub(super) fn grown(&mut self, _to: u64) {}

        pub(super) fn wait_written(&self) {}

        pub(super) fn sync_written(&self, _faults: &SyncFaults) -> Result<(), PersistError> {
            Ok(())
        }

        pub(super) fn sync(&self, _faults: &SyncFaults) -> Result<(), PersistError> {
            let error = std::io::Error::new(
                std::io::ErrorKind::Unsupported,
                "SURCH_DATA_DIR requires Linux",
            );
            Err(PersistError::io(self.path(), error))
        }

        pub(super) fn append(&mut self, bytes: &[u8]) -> std::io::Result<(u64, u32)> {
            Ok((self.push(bytes), bytes.len() as u32))
        }

        pub(super) fn reserve(&mut self, bytes: Vec<u8>) -> std::io::Result<(u64, ReservedWrite)> {
            Ok((self.push(&bytes), ReservedWrite))
        }

        fn push(&mut self, bytes: &[u8]) -> u64 {
            let offset = self.buf.len() as u64;
            std::sync::Arc::make_mut(&mut self.buf).extend_from_slice(bytes);
            offset
        }

        pub(super) fn read(&self, offset: u64, length: u32) -> Vec<u8> {
            let start = offset as usize;
            let end = start + length as usize;
            self.buf[start..end].to_vec()
        }

        #[cfg(test)]
        pub(super) fn reset(&mut self) {
            self.buf = Default::default();
        }

        pub(super) fn bytes_written(&self) -> u64 {
            self.buf.len() as u64
        }

        pub(super) fn peak_bytes_written(&self) -> u64 {
            // Fallback non-Linux : pas de notion de pic distincte du courant
            // (Vec<u8> est resetable instantanement, on n'a pas la
            // segmentation linux/fichier qui motive `peak_offset`).
            self.buf.len() as u64
        }
    }
}

use source_segment::SourceSegment;

// ---------------------------------------------------------------------------
// Chantier D1 — compression `_source` PAR BLOCS
// (rapport : `.remote/d1-source-blocs.md`)
// ---------------------------------------------------------------------------

/// Taille CIBLE d'un bloc `_source`, en octets BRUTS (avant zstd). Un bloc
/// est scelle des que le tampon d'accumulation atteint ou depasse cette
/// taille : un document commence donc TOUJOURS a un `intra_offset`
/// strictement inferieur a cette valeur (invariant qui borne
/// [`SOURCE_BLOCK_INTRA_BITS`]), mais un bloc peut la depasser du dernier
/// document ecrit (et un document plus gros qu'un bloc forme son propre
/// bloc a lui seul).
///
/// 16 Kio : mesure locale sur `tests/matchid_compat/deces/slice-10000`
/// (10 000 docs reels, zstd -3) — par-doc ×1,45, blocs 8 Kio ×5,29, blocs
/// 16 Kio ×5,76, blocs 32 Kio ×6,11. Le rendement decroit nettement
/// au-dela de 16 Kio alors que le cout de decompression par hit croit
/// lineairement : 16 Kio est le point ou l'on prend l'essentiel du gain
/// disque en payant ~9 µs de decompression par bloc (mesure `zstd -b3
/// -B16384` : 1 815 Mo/s en decompression sur cette machine).
const SOURCE_BLOCK_TARGET_BYTES: usize = 16 * 1024;

/// Largeur du champ `intra_offset` dans le locator de bloc. 14 bits =
/// 0..16 383, exactement l'intervalle des positions de DEBUT possibles
/// garanti par l'invariant de scellement ci-dessus.
const SOURCE_BLOCK_INTRA_BITS: u32 = 14;
const SOURCE_BLOCK_INTRA_MAX: u64 = (1u64 << SOURCE_BLOCK_INTRA_BITS) - 1;
/// Le locator tient dans le champ `offset` (40 bits) du slot packe : il
/// reste donc 40 − 14 = 26 bits d'identifiant de bloc, soit 67,1 M blocs
/// × 16 Kio = 1 Tio de `_source` BRUT adressable — meme enveloppe que les
/// 1 Tio d'offsets fichier du contrat 2c.
const SOURCE_BLOCK_ID_MAX: u64 = (1u64 << (PACKED_OFFSET_BITS - SOURCE_BLOCK_INTRA_BITS)) - 1;

/// Taille max d'un bloc DECOMPRESSE que le cache thread-local accepte de
/// retenir. Borne DURE du cout memoire du cache : au plus 64 Kio par
/// thread qui hydrate (~32 threads observes = ~2 Mio), et un bloc geant
/// (document unique > 64 Kio) n'est jamais retenu.
const SOURCE_BLOCK_CACHE_MAX_BYTES: usize = 64 * 1024;

/// Largeur du champ `compressed_len` d'une entree du repertoire de blocs
/// (`[compressed_len:24][file_offset:40]`, MSB -> LSB). 24 bits = 16 Mio,
/// tres au-dessus du `ZSTD_compressBound` d'un bloc (borne haute : un
/// document de 4 Mio − 1 incompressible, cf. [`PACKED_LENGTH_MAX`]).
const BLOCK_DIR_CLEN_BITS: u32 = 24;
const BLOCK_DIR_CLEN_MAX: u32 = (1u32 << BLOCK_DIR_CLEN_BITS) - 1;

/// Numero d'epoque global des `SourceStore`. Chaque instance en tire un a
/// la construction ET a chaque [`SourceStore::reset`] : c'est ce qui rend
/// la cle `(epoch, block_id)` du cache thread-local sure entre plusieurs
/// index vivant dans le meme process ET a travers un `reset()` qui remet
/// les `block_id` a zero sur un contenu DIFFERENT.
static SOURCE_STORE_EPOCH: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn next_source_store_epoch() -> u64 {
    SOURCE_STORE_EPOCH.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
}

/// Empaquete `(block_id, intra_offset)` dans le champ `offset` (40 bits)
/// du slot packe. Panique plutot que de tronquer (meme doctrine que
/// [`pack_document_slot`]).
fn pack_block_locator(block_id: u64, intra_offset: u32) -> u64 {
    assert!(
        block_id <= SOURCE_BLOCK_ID_MAX,
        "bloc _source #{block_id} au-dela de 2^26 blocs (1 Tio de _source brut) — hors contrat D1"
    );
    assert!(
        u64::from(intra_offset) <= SOURCE_BLOCK_INTRA_MAX,
        "offset intra-bloc {intra_offset} >= 16 Kio — viole l'invariant de scellement D1"
    );
    (block_id << SOURCE_BLOCK_INTRA_BITS) | u64::from(intra_offset)
}

/// Inverse de [`pack_block_locator`].
fn unpack_block_locator(locator: u64) -> (u64, u32) {
    (
        locator >> SOURCE_BLOCK_INTRA_BITS,
        (locator & SOURCE_BLOCK_INTRA_MAX) as u32,
    )
}

/// Entree du repertoire de blocs : `[compressed_len:24][file_offset:40]`.
fn pack_block_dir_entry(file_offset: u64, compressed_len: u32) -> u64 {
    assert!(
        file_offset <= PACKED_OFFSET_MAX,
        "offset _source > 1 TiB non supporté par la side-table packée"
    );
    assert!(
        compressed_len <= BLOCK_DIR_CLEN_MAX,
        "bloc _source compresse > 16 Mio — hors contrat D1"
    );
    (u64::from(compressed_len) << PACKED_OFFSET_BITS) | file_offset
}

fn unpack_block_dir_entry(entry: u64) -> (u64, u32) {
    (
        entry & PACKED_OFFSET_MAX,
        (entry >> PACKED_OFFSET_BITS) as u32,
    )
}

/// Mode d'ecriture d'un `_source` dans le store, resolu UNE fois par
/// process a partir des drapeaux d'environnement (cf.
/// [`source_write_mode`]). Existe comme type explicite pour que les tests
/// puissent exercer les TROIS chemins d'ecriture sans dependre d'un
/// `OnceLock` deja fige par un autre test du meme binaire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SourceWriteMode {
    /// JSON brut, tag [`SOURCE_CODEC_RAW`] — defaut historique.
    Raw,
    /// zstd PAR DOCUMENT, tag [`SOURCE_CODEC_ZSTD`] — tranche 2b.
    ZstdPerDoc,
    /// zstd PAR BLOC de [`SOURCE_BLOCK_TARGET_BYTES`], tag
    /// [`SOURCE_CODEC_BLOCK`] — chantier D1.
    ZstdBlock,
}

/// Directory entries of the sealed blocks, in chunks: a pinned view shares
/// every full chunk, so growing the directory after a pin copies one chunk at
/// most, whatever the size of the index.
#[derive(Clone, Debug, Default)]
struct BlockDirectory {
    chunks: Vec<Arc<Vec<u64>>>,
}

impl BlockDirectory {
    const CHUNK: usize = 1024;

    fn from_entries(entries: &[u64]) -> Self {
        let chunks = entries.chunks(Self::CHUNK);
        Self {
            chunks: chunks.map(|chunk| Arc::new(chunk.to_vec())).collect(),
        }
    }

    fn len(&self) -> usize {
        match self.chunks.split_last() {
            Some((last, full)) => full.len() * Self::CHUNK + last.len(),
            None => 0,
        }
    }

    fn get(&self, block_id: u64) -> Option<u64> {
        let at = block_id as usize;
        let chunk = self.chunks.get(at / Self::CHUNK)?;
        chunk.get(at % Self::CHUNK).copied()
    }

    fn push(&mut self, entry: u64) {
        match self.chunks.last_mut() {
            Some(last) if last.len() < Self::CHUNK => Arc::make_mut(last).push(entry),
            _ => self.chunks.push(Arc::new(vec![entry])),
        }
    }

    fn to_vec(&self) -> Vec<u64> {
        self.chunks
            .iter()
            .flat_map(|chunk| chunk.iter().copied())
            .collect()
    }
}

/// A block that reached its size and is not in the directory yet.
#[derive(Clone, Debug)]
enum FullBlock {
    Raw {
        raw: Arc<Vec<u8>>,
        claimed: bool,
    },
    /// Written, behind a block that is not.
    Sealed(u64),
}

/// Compressed blocks, laid end to end.
struct SealedBlocks {
    bytes: Vec<u8>,
    /// Number and compressed length of each block.
    blocks: Vec<(u64, u32)>,
}

impl SealedBlocks {
    fn compress(raw: Vec<(u64, Arc<Vec<u8>>)>) -> Self {
        let mut sealed = Self {
            bytes: Vec::new(),
            blocks: Vec::with_capacity(raw.len()),
        };
        for (id, raw) in raw {
            let compressed = SourceBlob::encode_zstd(&raw);
            sealed.blocks.push((id, compressed.len() as u32));
            sealed.bytes.extend_from_slice(&compressed);
        }
        sealed
    }
}

/// Store `_source` : enveloppe le segment d'octets bruts
/// ([`SourceSegment`]) et y ajoute le format de blocs D1.
///
/// Cout MEMOIRE assume (la contrainte etant « a memoire equivalente ») :
/// - `blocks` : 8 octets par bloc. A 28,9 M docs × ~500 o = 13,8 Gio de
///   `_source` brut / 16 Kio = ~900 k blocs = **~7 Mio**.
/// - `pending` : UN tampon d'accumulation, capacite bornee par
///   16 Kio + la taille du plus gros document vu (le `clear()` conserve la
///   capacite exprès, pour ne pas re-allouer a chaque bloc).
/// - le cache de blocs decompresses est thread-local et borne a 1 entree
///   de ≤ 64 Kio par thread (cf. [`SOURCE_BLOCK_CACHE_MAX_BYTES`]).
///
/// Aucun autre poste : les blocs scelles ne vivent QUE sur disque.
#[derive(Debug)]
struct SourceStore {
    segment: SourceSegment,
    /// Repertoire des blocs SCELLES, indexe par `block_id`, entrees
    /// packees par [`pack_block_dir_entry`]. Append-only : une entree
    /// n'est jamais reecrite, ce qui rend un bloc scelle IMMUABLE — la
    /// condition qui autorise le cache thread-local.
    blocks: BlockDirectory,
    /// Lot M3: full blocks that are not in `blocks` yet, numbered from
    /// `blocks.len()`. The sequencer leaves them here, and its batch
    /// compresses them once it has released the sequencer.
    full: std::collections::VecDeque<FullBlock>,
    /// Bloc en cours d'accumulation, en octets BRUTS. Son `block_id`
    /// implicite est `blocks.len() + full.len()` : un document ecrit dedans est donc
    /// adressable IMMEDIATEMENT, avant meme que le bloc soit compresse et
    /// ecrit — c'est ce qui evite toute reprise de slot apres coup.
    pending: Vec<u8>,
    /// Raw bytes of `full` and `pending` that have no place in the file yet.
    /// A document is only accepted if the disk has room for them all, so that
    /// no block of accepted documents finds the disk full.
    unplaced: u64,
    epoch: u64,
}

impl Default for SourceStore {
    fn default() -> Self {
        Self {
            segment: SourceSegment::default(),
            blocks: BlockDirectory::default(),
            full: Default::default(),
            pending: Vec::new(),
            unplaced: 0,
            epoch: next_source_store_epoch(),
        }
    }
}

thread_local! {
    /// Cache d'UN SEUL bloc decompresse, cle par `(epoch, block_id)`.
    ///
    /// Raison d'etre : les chemins qui balayent les `doc_id` en ordre
    /// croissant (`rebuild_index`, `documents_paginated`) toucheraient
    /// sinon le MEME bloc ~30 fois de suite, en le decompressant a chaque
    /// fois — une regression O(docs_par_bloc) sur ces chemins. Une entree
    /// suffit a l'annuler car `doc_id` croissant = `block_id` croissant.
    ///
    /// Sur le hot path top-K (10 hits disperses) il ne sert quasiment
    /// jamais : c'est un filet contre la regression de balayage, pas une
    /// optimisation de latence.
    static SOURCE_BLOCK_CACHE: RefCell<Option<CachedSourceBlock>> = const { RefCell::new(None) };
}

/// `(epoch du store, block_id, octets BRUTS du bloc decompresse)`.
type CachedSourceBlock = (u64, u64, Vec<u8>);

impl SourceStore {
    /// A read view of what is stored so far. Locators stay valid in any later
    /// view: a block keeps its number and content once it is sealed.
    fn pin(&self) -> Self {
        Self {
            segment: self.segment.pin(),
            blocks: self.blocks.clone(),
            full: self.full.clone(),
            pending: self.pending.clone(),
            unplaced: self.unplaced,
            epoch: self.epoch,
        }
    }

    /// [`Self::pin`], without the blocks that are not in the directory yet.
    fn pin_sealed(&self) -> Self {
        Self {
            segment: self.segment.pin(),
            blocks: self.blocks.clone(),
            full: Default::default(),
            pending: Vec::new(),
            unplaced: 0,
            epoch: self.epoch,
        }
    }

    /// MVP L6: reopen the data directory's `source.dat` with its persisted
    /// block directory (D1). `pending` starts empty: a persist always seals
    /// the in-progress block first.
    fn open_persisted(path: &std::path::Path, len: u64, blocks: Vec<u64>) -> std::io::Result<Self> {
        Ok(Self {
            segment: SourceSegment::open_persisted(path, len)?,
            blocks: BlockDirectory::from_entries(&blocks),
            full: Default::default(),
            pending: Vec::new(),
            unplaced: 0,
            epoch: next_source_store_epoch(),
        })
    }

    /// Append d'octets OPAQUES (codecs `raw` / zstd par-doc). Inchange
    /// depuis `mmap M1`.
    fn append(&mut self, bytes: &[u8]) -> std::io::Result<(u64, u32)> {
        self.segment.append(bytes)
    }

    /// Room `raw` more bytes take in the file with those that wait for
    /// their place, at most: zstd adds little to what it cannot compress.
    fn room_for(&self, raw: u64) -> u64 {
        match self.unplaced + raw {
            0 => 0,
            raw => raw + raw / 64 + 1024,
        }
    }

    /// Give back the disk space reserved past what is stored.
    fn trim(&mut self) {
        let needed = self.room_for(0);
        self.segment.trim(needed);
    }

    /// `pread` d'octets OPAQUES (codecs `raw` / zstd par-doc).
    fn read(&self, offset: u64, length: u32) -> Vec<u8> {
        self.segment.read(offset, length)
    }

    #[cfg(test)]
    fn reset(&mut self) {
        self.segment.reset();
        self.blocks = BlockDirectory::default();
        self.full.clear();
        self.pending.clear();
        self.pending.shrink_to_fit();
        self.unplaced = 0;
        // Nouvelle epoque : les `block_id` repartent de 0 sur un contenu
        // DIFFERENT, toute entree de cache portant l'ancienne epoque
        // devient donc inatteignable (et non « fausse »).
        self.epoch = next_source_store_epoch();
    }

    fn bytes_written(&self) -> u64 {
        self.segment.bytes_written()
    }

    fn peak_bytes_written(&self) -> u64 {
        self.segment.peak_bytes_written()
    }

    /// Ecrit `raw` dans le bloc courant et retourne le LOCATOR
    /// (`[block_id][intra_offset]`) a ranger dans le champ `offset` du
    /// slot. Le `block_id` est connu AVANT le scellement, donc le slot est
    /// definitif des cette ligne : aucune reprise differee n'est
    /// necessaire (et aucune structure « docs de ce bloc » n'existe).
    ///
    /// Cout indexation : **zero** `pwrite` par document. Un seul `pwrite`
    /// et une seule compression zstd par bloc (~30-70 documents) — c'est
    /// strictement MOINS de syscalls et de contextes zstd que le chemin
    /// par-document qu'il remplace.
    ///
    /// A full block is left to [`Self::claim_full_blocks`]. Refuses a document
    /// its disk has no room for.
    fn append_block_doc_deferred(&mut self, raw: &[u8]) -> std::io::Result<u64> {
        let room = self.room_for(raw.len() as u64);
        self.segment.ensure(room)?;
        self.unplaced += raw.len() as u64;
        let block_id = (self.blocks.len() + self.full.len()) as u64;
        let intra_offset = self.pending.len() as u32;
        let locator = pack_block_locator(block_id, intra_offset);
        self.pending.extend_from_slice(raw);
        if self.pending.len() >= SOURCE_BLOCK_TARGET_BYTES {
            self.close_pending_block();
        }
        Ok(locator)
    }

    /// Scelle le bloc en cours : compression zstd + UN `pwrite` + une
    /// entree de repertoire. No-op si le tampon est vide (donc idempotent,
    /// et appelable a chaque `densify` sans condition).
    fn flush_pending_block(&mut self) -> std::io::Result<()> {
        if !self.pending.is_empty() {
            self.close_pending_block();
        }
        self.seal_full_blocks()
    }

    fn close_pending_block(&mut self) {
        let next = Vec::with_capacity(self.pending.capacity());
        let raw = Arc::new(std::mem::replace(&mut self.pending, next));
        self.full.push_back(FullBlock::Raw {
            raw,
            claimed: false,
        });
    }

    /// Compress and write every full block, claimed or not. On an error they
    /// all stay in memory, for the next attempt.
    fn seal_full_blocks(&mut self) -> std::io::Result<()> {
        let first = self.blocks.len() as u64;
        let raw = (first..).zip(&self.full).filter_map(|(id, block)| {
            let FullBlock::Raw { raw, .. } = block else {
                return None;
            };
            Some((id, Arc::clone(raw)))
        });
        let raw: Vec<_> = raw.collect();
        if raw.is_empty() {
            return Ok(());
        }
        let sealed = SealedBlocks::compress(raw);
        self.segment.ensure(sealed.bytes.len() as u64)?;
        let (offset, write) = self.segment.reserve(sealed.bytes)?;
        write.run()?;
        self.install_blocks(offset, sealed.blocks);
        Ok(())
    }

    /// The write of claimed blocks failed: somebody else may try.
    fn release_blocks(&mut self, blocks: &[(u64, u32)]) {
        let first = self.blocks.len() as u64;
        for &(id, _) in blocks {
            let at = id.checked_sub(first);
            if let Some(FullBlock::Raw { claimed, .. }) =
                at.and_then(|at| self.full.get_mut(at as usize))
            {
                *claimed = false;
            }
        }
    }

    /// The full blocks nobody compresses yet. The caller compresses and
    /// writes them without holding the store, then calls
    /// [`Self::install_blocks`].
    fn claim_full_blocks(&mut self) -> Vec<(u64, Arc<Vec<u8>>)> {
        let first = self.blocks.len() as u64;
        let mut claims = Vec::new();
        for (id, block) in (first..).zip(&mut self.full) {
            if let FullBlock::Raw { raw, claimed } = block {
                if !std::mem::replace(claimed, true) {
                    claims.push((id, Arc::clone(raw)));
                }
            }
        }
        claims
    }

    /// Name blocks written end to end from `offset` in the directory, which
    /// grows in block order. A block that another caller sealed meanwhile is
    /// skipped.
    fn install_blocks(&mut self, mut offset: u64, blocks: Vec<(u64, u32)>) {
        for (id, length) in blocks {
            let at = id.checked_sub(self.blocks.len() as u64);
            if let Some(block) = at.and_then(|at| self.full.get_mut(at as usize)) {
                if let FullBlock::Raw { raw, .. } = block {
                    self.unplaced -= raw.len() as u64;
                    *block = FullBlock::Sealed(pack_block_dir_entry(offset, length));
                }
            }
            offset += u64::from(length);
        }
        while let Some(&FullBlock::Sealed(entry)) = self.full.front() {
            self.blocks.push(entry);
            self.full.pop_front();
        }
    }

    /// Full blocks of raw bytes held until they are written.
    fn unwritten_blocks(&self) -> usize {
        self.full.len()
    }

    /// Restitue les `raw_len` octets du document situe a `locator`.
    /// Fail-closed : toute incoherence (bloc inconnu, tranche hors bornes)
    /// panique avec un message de contrat plutot que de rendre des octets
    /// arbitraires.
    fn read_block_doc(&self, locator: u64, raw_len: u32) -> Vec<u8> {
        self.read_block_doc_inner(locator, raw_len, None)
    }

    fn read_block_doc_inner(
        &self,
        locator: u64,
        raw_len: u32,
        profile: Option<&mut SourceFetchProfile>,
    ) -> Vec<u8> {
        let (block_id, intra_offset) = unpack_block_locator(locator);
        let start = intra_offset as usize;
        let end = start + raw_len as usize;

        // Bloc encore en cours d'accumulation, ou plein mais pas encore
        // compresse : il n'est PAS sur disque, ses octets bruts sont en RAM.
        let entry = match self.blocks.get(block_id) {
            Some(entry) => entry,
            None => {
                let at = block_id as usize - self.blocks.len();
                let raw = match self.full.get(at) {
                    Some(&FullBlock::Sealed(entry)) => Err(entry),
                    Some(FullBlock::Raw { raw, .. }) => Ok(raw.as_slice()),
                    None if at == self.full.len() => Ok(self.pending.as_slice()),
                    None => panic!(
                        "bloc _source #{block_id} absent du repertoire ({} blocs scelles) — contrat D1",
                        self.blocks.len()
                    ),
                };
                match raw {
                    Err(entry) => entry,
                    Ok(raw) => {
                        assert!(
                            end <= raw.len(),
                            "tranche _source [{start}..{end}) hors du bloc en cours ({} o) — contrat D1",
                            raw.len()
                        );
                        if let Some(profile) = profile {
                            profile.source_bytes += u64::from(raw_len);
                        }
                        return raw[start..end].to_vec();
                    }
                }
            }
        };
        let (file_offset, compressed_len) = unpack_block_dir_entry(entry);

        let cached = SOURCE_BLOCK_CACHE.with(|cell| {
            let borrowed = cell.borrow();
            match borrowed.as_ref() {
                Some((epoch, cached_id, bytes))
                    if *epoch == self.epoch && *cached_id == block_id =>
                {
                    assert!(
                        end <= bytes.len(),
                        "tranche _source [{start}..{end}) hors du bloc #{block_id} ({} o) — contrat D1",
                        bytes.len()
                    );
                    Some(bytes[start..end].to_vec())
                }
                _ => None,
            }
        });
        if let Some(bytes) = cached {
            return bytes;
        }

        let decoded = match profile {
            Some(profile) => {
                let pread_started = Instant::now();
                let compressed = self.segment.read(file_offset, compressed_len);
                profile.record_pread(pread_started.elapsed());
                profile.source_bytes += u64::from(compressed_len);
                let decode_started = Instant::now();
                let decoded = SourceBlob::decode_zstd_block(&compressed);
                profile.record_zstd_decode(decode_started.elapsed());
                decoded
            }
            None => {
                let compressed = self.segment.read(file_offset, compressed_len);
                SourceBlob::decode_zstd_block(&compressed)
            }
        };

        assert!(
            end <= decoded.len(),
            "tranche _source [{start}..{end}) hors du bloc #{block_id} ({} o) — contrat D1",
            decoded.len()
        );
        let bytes = decoded[start..end].to_vec();
        if decoded.len() <= SOURCE_BLOCK_CACHE_MAX_BYTES {
            SOURCE_BLOCK_CACHE.with(|cell| {
                *cell.borrow_mut() = Some((self.epoch, block_id, decoded));
            });
        }
        bytes
    }
}

/// Campagne mémoire — option B (cf. `docs/paper/memory-pivot-decision.md`)
/// **composee avec `mmap M1` (P1 persistance)**.
///
/// Apres `mmap M1`, la variante "fresh source" du bulk path n'est plus
/// `Raw(Arc<str>)` en RAM : c'est `OnDisk { offset, length, codec }`
/// (`codec` ajoute par la tranche 2b, cf. plus bas), un
/// pointeur dans le segment `source.dat` file-backed (cf. module
/// `source_store`). Les bytes vivent dans le page-cache OS, pas dans le
/// heap du process. Apres `_refresh`, `compact_after_refresh` lit chaque
/// `OnDisk`, compresse, et remplace le slot par `Compressed(Arc<[u8]>)`
/// — RAM moyenne ~400 MiB compresses, segment `source.dat` truncate a 0.
///
/// Décisions :
/// - Hot path INSERT (`upsert_document_deferred`) : append au segment,
///   stocke `OnDisk`. Cout : 1× `pwrite` (~5 µs amorti grace au
///   `posix_fallocate`) + 8 octets de side-table. Gate indexation
///   >= 14 000 docs/s preserve.
/// - Hot path search post-refresh : `Compressed` decompresses via
///   `Decompress` thread-local (~5-10 µs / blob).
/// - Hot path search PENDANT le bulk (cf. `append_to_index` /
///   `rebuild_index` qui passent par `parsed_source`) : la voie OnDisk
///   fait un `pread` (~5-10 µs SSD NVMe) + parse. Marginal sur top-K=20.
/// - Gauge `stored_fields_bytes` ne compte que les bytes RAM
///   (`Compressed.len()`) — les `OnDisk` sont sortis du heap par
///   construction. La taille on-disk visible est exposee separement via
///   `source_store.bytes_written()` (axe #19).
#[derive(Clone, Debug)]
enum SourceBlob {
    /// Pointeur dans le segment `source.dat` file-backed. Etat
    /// transitoire entre l'INSERT bulk et le premier `_refresh`. Le
    /// `length` `u32` borne un doc a 4 GiB — largement au-dela des
    /// `_source` matchID / BEIR observes (< 1 MiB) ; depuis tranche 2b
    /// (`docs/paper/contre-expertise-2b-source-2026-07-10.md` §D), c'est
    /// la longueur des bytes ECRITS sur `source.dat`, compresses ou non
    /// selon `codec`.
    ///
    /// `codec` est le tag auto-descriptif de l'amendement 3 : chaque blob
    /// se relit correctement quel que soit son codec, y compris dans un
    /// store a codec MIXTE (flip de `SURCH_SOURCE_COMPRESS` en cours de
    /// vie du process). Tient dans le padding existant de la variante
    /// (`offset: u64` + `length: u32` occupe deja 16 o alignes, `codec: u8`
    /// n'agrandit pas `size_of::<SourceBlob>()`).
    ///
    /// Chantier D1 — REINTERPRETATION des deux champs selon `codec` :
    /// - `SOURCE_CODEC_RAW` / `SOURCE_CODEC_ZSTD` : `offset` = offset
    ///   fichier, `length` = octets ECRITS (compresses ou non).
    /// - [`SOURCE_CODEC_BLOCK`] : `offset` = locator
    ///   `[block_id:26][intra_offset:14]` ([`pack_block_locator`]),
    ///   `length` = longueur BRUTE (decompressee) du document dans le
    ///   bloc. Les octets ecrits, eux, sont ceux du bloc entier et ne sont
    ///   attribuables a aucun document en particulier.
    OnDisk { offset: u64, length: u32, codec: u8 },
    /// Bytes deflate-bruts produits par `compact_after_refresh()`.
    /// Decode via [`SourceBlob::decode_compressed`] (Decompress thread-local).
    /// Lot M2: construction is retired with `compact_after_refresh`; the
    /// variant stays because persisted dense slots written by older
    /// builds still decode through it.
    #[allow(dead_code)]
    Compressed(Arc<[u8]>),
}

/// Tag codec `u8` de [`SourceBlob::OnDisk`] — amendement 3 du contrat 2b.
/// `0` = bytes JSON bruts (comportement historique, bit-identique).
const SOURCE_CODEC_RAW: u8 = 0;
/// `1` = bytes zstd (niveau [`ZSTD_SOURCE_LEVEL`]), produits quand
/// `SURCH_SOURCE_COMPRESS=1` et `SURCH_SOURCE_COMPRESS_MODE=doc`
/// (cf. [`source_write_mode`]).
const SOURCE_CODEC_ZSTD: u8 = 1;
/// `2` = chantier D1 : le document vit dans un BLOC zstd partage. Le
/// champ `offset` du slot ne porte alors plus un offset fichier mais un
/// LOCATOR `[block_id:26][intra_offset:14]` ([`pack_block_locator`]), et
/// le champ `length` la longueur BRUTE (decompressee) du document.
///
/// C'est exactement l'usage prevu par le contrat 2b amendement 3 pour le
/// champ `codec` : la LECTURE reste dirigee par le tag, donc un store
/// dont une partie a ete ecrite en `raw` ou en zstd par-doc reste
/// integralement relisible sans reindexation.
const SOURCE_CODEC_BLOCK: u8 = 2;

/// Niveau zstd par defaut pour la compression PAR-DOC du `_source`
/// (contrat 2b, amendement 2 : par-doc d'abord, pas de dictionnaire).
/// Niveau 3 = defaut zstd standard, compromis ratio/vitesse valide par la
/// contre-expertise (~2-3 µs/doc sur ~500 o, <5 % d'un coeur a 21,8k doc/s).
const ZSTD_SOURCE_LEVEL: i32 = 3;

/// Flag `SURCH_SOURCE_COMPRESS` (contrat 2b, gate Q5) : lu UNE FOIS par
/// process (mirroir du pattern `OnceLock` etabli par [`densify_budget_docs`]
/// — un flip mid-run n'est pas supporte, coherent avec tous les autres
/// `SURCH_*` du process). `0`/absent/invalide = OFF (comportement actuel
/// bit-identique, tag [`SOURCE_CODEC_RAW`]) ; `1` = ON (tag
/// [`SOURCE_CODEC_ZSTD`] ou [`SOURCE_CODEC_BLOCK`] selon
/// [`source_block_mode_enabled`]). La lecture (`parse_source_blob`) gere
/// les TROIS tags dans tous les cas, flag ou pas — un store a codec mixte
/// pendant un flip de flag reste valide.
fn source_compress_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SURCH_SOURCE_COMPRESS")
            .ok()
            .map(|value| value.trim() == "1")
            .unwrap_or(false)
    })
}

/// Chantier D1 — `SURCH_SOURCE_COMPRESS_MODE`, lu UNE FOIS par process
/// comme les autres `SURCH_*`. N'a d'effet que si
/// [`source_compress_enabled`] est vrai (le maitre reste
/// `SURCH_SOURCE_COMPRESS`).
///
/// - `doc` : compression zstd PAR DOCUMENT (comportement tranche 2b,
///   conserve pour le A/B disque : c'est le temoin du chantier D1).
/// - toute autre valeur, ou variable absente : compression PAR BLOC
///   (defaut D1). Le defaut est le bloc parce que c'est le seul mode qui
///   rend l'axe disque competitif ; il n'y a aucun scenario ou l'on
///   souhaite « compresser mais mal ».
fn source_block_mode_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SURCH_SOURCE_COMPRESS_MODE")
            .ok()
            .map(|value| !value.trim().eq_ignore_ascii_case("doc"))
            .unwrap_or(true)
    })
}

/// Mode d'ecriture effectif resolu depuis les deux drapeaux.
fn source_write_mode() -> SourceWriteMode {
    if !source_compress_enabled() {
        return SourceWriteMode::Raw;
    }
    if source_block_mode_enabled() {
        SourceWriteMode::ZstdBlock
    } else {
        SourceWriteMode::ZstdPerDoc
    }
}

/// Ecrit `serialized` (le `_source` JSON deja serialise) dans le store
/// selon `mode` et rend le [`SourceBlob`] a ranger dans le slot.
///
/// Extrait de `upsert_document_deferred` exprès : c'est le point unique
/// ou le format d'ecriture est choisi, donc le point que les tests
/// exercent pour les TROIS modes sans dependre d'un `OnceLock` deja fige
/// par un autre test du meme binaire.
#[cfg(test)]
fn store_source_bytes(
    store: &mut SourceStore,
    serialized: &[u8],
    mode: SourceWriteMode,
) -> SourceBlob {
    let blob = store_source_deferred(store, serialized, mode).expect("room for a document");
    store.seal_full_blocks().expect("a written block");
    blob
}

/// [`store_source_bytes`], but a block it fills is left for
/// [`SourceStore::claim_full_blocks`]. On an error nothing is stored.
fn store_source_deferred(
    store: &mut SourceStore,
    serialized: &[u8],
    mode: SourceWriteMode,
) -> std::io::Result<SourceBlob> {
    Ok(match mode {
        SourceWriteMode::Raw => {
            let (offset, length) = store.append(serialized)?;
            SourceBlob::OnDisk {
                offset,
                length,
                codec: SOURCE_CODEC_RAW,
            }
        }
        SourceWriteMode::ZstdPerDoc => {
            let compressed = SourceBlob::encode_zstd(serialized);
            let (offset, length) = store.append(&compressed)?;
            SourceBlob::OnDisk {
                offset,
                length,
                codec: SOURCE_CODEC_ZSTD,
            }
        }
        SourceWriteMode::ZstdBlock => {
            let locator = store.append_block_doc_deferred(serialized)?;
            SourceBlob::OnDisk {
                offset: locator,
                length: serialized.len() as u32,
                codec: SOURCE_CODEC_BLOCK,
            }
        }
    })
}

/// Flag `SURCH_SOURCE_FETCH_PARALLEL` : lu UNE FOIS par process, comme
/// [`source_compress_enabled`]. `0`/absent/invalide conserve exactement la
/// boucle sequentielle historique ; `1` hydrate en parallele les seuls
/// gagnants top-K. Le `collect` Rayon preserve l'ordre des `internal_ids`,
/// donc l'ordre de sortie reste independant de l'ordre d'achevement des
/// `pread`.
fn source_fetch_parallel_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SURCH_SOURCE_FETCH_PARALLEL")
            .ok()
            .map(|value| value.trim() == "1")
            .unwrap_or(false)
    })
}

/// Drapeau benchmark-only `SURCH_SOURCE_FETCH_PROFILE`. Absent, `0` ou une
/// valeur invalide = OFF : le chemin historique ne construit alors aucune
/// structure de profil ni n'emet de metrique. `1` active les compteurs et,
/// si `SURCH_SOURCE_FETCH_PROFILE_FILE` est explicite, l'artefact JSONL borne
/// de [`InMemoryIndex::documents_by_internal_ids`].
fn source_fetch_profile_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        let value = std::env::var("SURCH_SOURCE_FETCH_PROFILE").ok();
        source_fetch_profile_enabled_from(value.as_deref())
    })
}

fn source_fetch_profile_enabled_from(value: Option<&str>) -> bool {
    value.is_some_and(|value| value.trim() == "1")
}

/// Drapeau benchmark-only `SURCH_PHASE_METRICS`, lu UNE FOIS par process
/// comme [`source_fetch_parallel_enabled`]. Absent, `0` ou une valeur
/// invalide = OFF : l'attribution par chemin et par phase de la Lot 0b n'est
/// alors ni accumulee ni emise, aucun timer ne lit l'horloge, et la seule
/// serie conservee est `surch_search_path_total{path}` (plus les metriques
/// preexistantes de main, inchangees). `1` active l'attribution complete.
fn phase_metrics_enabled() -> bool {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ENABLED.get_or_init(|| {
        std::env::var("SURCH_PHASE_METRICS")
            .ok()
            .is_some_and(|value| value.trim() == "1")
    })
}

/// Agregat local a UNE hydratation top-K. Il n'est jamais partage entre les
/// workers Rayon : chaque worker produit son propre echantillon, fusionne
/// sequentiellement apres le `collect` indexe. Ainsi, les compteurs restent
/// exacts sans mutex dans le hot path parallele.
#[derive(Default)]
struct SourceFetchProfile {
    requested_ids: u64,
    hits: u64,
    source_bytes: u64,
    decoded_bytes: u64,
    pread_sum: Duration,
    pread_max: Duration,
    decode_zstd_sum: Duration,
    decode_zstd_max: Duration,
    json_parse_sum: Duration,
    json_parse_max: Duration,
    worker_indices: BTreeSet<usize>,
}

impl SourceFetchProfile {
    fn merge(&mut self, other: Self) {
        self.requested_ids += other.requested_ids;
        self.hits += other.hits;
        self.source_bytes += other.source_bytes;
        self.decoded_bytes += other.decoded_bytes;
        self.pread_sum += other.pread_sum;
        self.pread_max = self.pread_max.max(other.pread_max);
        self.decode_zstd_sum += other.decode_zstd_sum;
        self.decode_zstd_max = self.decode_zstd_max.max(other.decode_zstd_max);
        self.json_parse_sum += other.json_parse_sum;
        self.json_parse_max = self.json_parse_max.max(other.json_parse_max);
        self.worker_indices.extend(other.worker_indices);
    }

    fn record_pread(&mut self, elapsed: Duration) {
        self.pread_sum += elapsed;
        self.pread_max = self.pread_max.max(elapsed);
    }

    fn record_zstd_decode(&mut self, elapsed: Duration) {
        self.decode_zstd_sum += elapsed;
        self.decode_zstd_max = self.decode_zstd_max.max(elapsed);
    }

    fn record_json_parse(&mut self, elapsed: Duration) {
        self.json_parse_sum += elapsed;
        self.json_parse_max = self.json_parse_max.max(elapsed);
    }

    fn record_worker(&mut self, worker_index: usize) {
        self.worker_indices.insert(worker_index);
    }

    fn workers_effectifs(&self) -> u64 {
        self.worker_indices.len() as u64
    }
}

const SOURCE_FETCH_PROFILE_MAX_RECORDS: usize = 4096;

/// Ecriture benchmark-only, bornee et serialisee de l'artefact brut L2.
///
/// Le profil est opt-in et le chemin de sortie doit etre explicite : sans ce
/// chemin, aucune ligne n'est ecrite. Le mutex ne couvre qu'une ligne par
/// requete, apres le `collect` Rayon; les workers ne touchent donc jamais le
/// fichier. La borne protege un serveur mal configure d'un fichier sans fin.
struct SourceFetchProfileSink {
    file: std::fs::File,
    records: usize,
}

fn source_fetch_profile_sink() -> Result<&'static Mutex<SourceFetchProfileSink>, ()> {
    static SINK: std::sync::OnceLock<Result<Mutex<SourceFetchProfileSink>, ()>> =
        std::sync::OnceLock::new();
    SINK.get_or_init(|| {
        let path = std::env::var("SURCH_SOURCE_FETCH_PROFILE_FILE")
            .ok()
            .filter(|path| !path.trim().is_empty())
            .ok_or(())?;
        let file = OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(path)
            .map_err(|_| ())?;
        Ok(Mutex::new(SourceFetchProfileSink { file, records: 0 }))
    })
    .as_ref()
    .map_err(|_| ())
}

/// Emet les compteurs bornes qui servent aux gates et une ligne JSONL par
/// hydratation. Les distributions viennent exclusivement du JSONL exact : les
/// summaries Prometheus ne sont ni utilisees ni soustraites entre phases.
fn record_source_fetch_profile(
    mode: &'static str,
    fetch_wall: Duration,
    profile: SourceFetchProfile,
) {
    // Les labels sont bornes : les phases restent dans les fichiers JSONL
    // exportes par le harnais, jamais dans une serie Prometheus par requete.
    let hits_bucket = source_fetch_hits_bucket(profile.hits);
    metrics::counter!(
        "surch_source_fetch_requests_total",
        "mode" => mode,
        "hits_bucket" => hits_bucket,
    )
    .increment(1);
    metrics::counter!(
        "surch_source_fetch_hits_total",
        "mode" => mode,
        "hits_bucket" => hits_bucket,
    )
    .increment(profile.hits);
    metrics::counter!(
        "surch_source_fetch_bytes_total",
        "mode" => mode,
        "hits_bucket" => hits_bucket,
    )
    .increment(profile.source_bytes);
    metrics::counter!(
        "surch_source_fetch_decoded_bytes_total",
        "mode" => mode,
        "hits_bucket" => hits_bucket,
    )
    .increment(profile.decoded_bytes);
    metrics::counter!(
        "surch_source_fetch_requested_ids_total",
        "mode" => mode,
        "hits_bucket" => hits_bucket,
    )
    .increment(profile.requested_ids);
    metrics::counter!(
        "surch_source_fetch_workers_total",
        "mode" => mode,
        "hits_bucket" => hits_bucket,
    )
    .increment(profile.workers_effectifs());

    let Ok(sink) = source_fetch_profile_sink() else {
        metrics::counter!("surch_source_fetch_profile_write_failures_total").increment(1);
        return;
    };
    let mut sink = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if sink.records >= SOURCE_FETCH_PROFILE_MAX_RECORDS {
        metrics::counter!("surch_source_fetch_profile_dropped_total").increment(1);
        return;
    }
    if writeln!(
        sink.file,
        "{{\"mode\":\"{mode}\",\"requested_ids\":{},\"hydrated_hits\":{},\"bytes\":{},\"fetch_wall_us\":{},\"pread_sum_us\":{},\"pread_max_us\":{},\"decode_sum_us\":{},\"decode_max_us\":{},\"json_sum_us\":{},\"json_max_us\":{},\"workers_effectifs\":{}}}",
        profile.requested_ids,
        profile.hits,
        profile.source_bytes,
        fetch_wall.as_micros(),
        profile.pread_sum.as_micros(),
        profile.pread_max.as_micros(),
        profile.decode_zstd_sum.as_micros(),
        profile.decode_zstd_max.as_micros(),
        profile.json_parse_sum.as_micros(),
        profile.json_parse_max.as_micros(),
        profile.workers_effectifs(),
    )
    .is_err()
    {
        metrics::counter!("surch_source_fetch_profile_write_failures_total").increment(1);
        return;
    }
    sink.records += 1;
    metrics::counter!("surch_source_fetch_profile_records_total").increment(1);
}

/// Trois valeurs constantes bornent la cardinalité Prometheus et suffisent
/// aux gates L2 : absence de fetch, petit fetch, ou fenêtre hydratée >= 8.
fn source_fetch_hits_bucket(hits: u64) -> &'static str {
    match hits {
        0 => "zero",
        1..=7 => "one_to_seven",
        _ => "eight_plus",
    }
}

#[cfg(test)]
mod source_fetch_profile_tests {
    use std::time::Duration;

    use super::{source_fetch_profile_enabled_from, SourceFetchProfile};

    #[test]
    fn source_fetch_profile_flag_is_strictly_off_unless_set_to_one() {
        for value in [None, Some(""), Some("0"), Some("true"), Some(" 2 ")] {
            assert!(
                !source_fetch_profile_enabled_from(value),
                "{value:?} must leave the benchmark profile off"
            );
        }
        assert!(source_fetch_profile_enabled_from(Some(" 1 ")));
    }

    #[test]
    fn source_fetch_profile_merges_worker_samples_without_losing_maxima() {
        let mut sequential = SourceFetchProfile {
            requested_ids: 2,
            hits: 1,
            source_bytes: 12,
            decoded_bytes: 20,
            ..SourceFetchProfile::default()
        };
        sequential.record_worker(0);
        sequential.record_pread(Duration::from_micros(7));
        sequential.record_zstd_decode(Duration::from_micros(3));
        sequential.record_json_parse(Duration::from_micros(5));

        let mut worker = SourceFetchProfile {
            hits: 1,
            source_bytes: 8,
            decoded_bytes: 13,
            ..SourceFetchProfile::default()
        };
        worker.record_worker(3);
        worker.record_pread(Duration::from_micros(11));
        worker.record_zstd_decode(Duration::from_micros(2));
        worker.record_json_parse(Duration::from_micros(9));

        sequential.merge(worker);

        assert_eq!(sequential.requested_ids, 2);
        assert_eq!(sequential.hits, 2);
        assert_eq!(sequential.source_bytes, 20);
        assert_eq!(sequential.decoded_bytes, 33);
        assert_eq!(sequential.pread_sum, Duration::from_micros(18));
        assert_eq!(sequential.pread_max, Duration::from_micros(11));
        assert_eq!(sequential.decode_zstd_sum, Duration::from_micros(5));
        assert_eq!(sequential.decode_zstd_max, Duration::from_micros(3));
        assert_eq!(sequential.json_parse_sum, Duration::from_micros(14));
        assert_eq!(sequential.json_parse_max, Duration::from_micros(9));
        assert_eq!(sequential.workers_effectifs(), 2);
    }

    #[test]
    fn source_fetch_profile_bounds_hit_labels_for_l2_gates() {
        assert_eq!(super::source_fetch_hits_bucket(0), "zero");
        assert_eq!(super::source_fetch_hits_bucket(7), "one_to_seven");
        assert_eq!(super::source_fetch_hits_bucket(8), "eight_plus");
        assert_eq!(super::source_fetch_hits_bucket(u64::MAX), "eight_plus");
    }
}

impl SourceBlob {
    /// Taille en **RAM** des bytes utiles (sans le header Arc), pour la
    /// gauge `surch_index_stored_fields_bytes`. Les blobs `OnDisk`
    /// retournent 0 : leurs bytes vivent dans le segment file-backed
    /// (page-cache OS), pas dans le heap du process — c'est exactement
    /// le levier RAM que `mmap M1` apporte.
    fn payload_len(&self) -> usize {
        match self {
            Self::OnDisk { .. } => 0,
            Self::Compressed(b) => b.len(),
        }
    }

    /// Décode un blob compressé en `Vec<u8>`. Réutilise un `Decompress`
    /// thread-local pour amortir l'init (le bug #15 inc3c était
    /// l'allocation per-call d'un `Decoder` haut-niveau ; on garde le
    /// codec entre appels).
    ///
    /// Boucle obligatoire `decompress_vec` jusqu'à `Status::StreamEnd`
    /// — c'est le fix correctness inc3b/inc3c : un seul appel peut
    /// retourner `Status::Ok` avec un output buffer rempli sans avoir
    /// fini, ce qui tronquait silencieusement les gros docs.
    fn decode_compressed(bytes: &[u8]) -> Vec<u8> {
        thread_local! {
            static DECODER: RefCell<Decompress> = RefCell::new(Decompress::new(false));
            static SCRATCH: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(4096));
        }

        DECODER.with(|decoder_cell| {
            SCRATCH.with(|scratch_cell| {
                let mut decoder = decoder_cell.borrow_mut();
                let mut scratch = scratch_cell.borrow_mut();
                decoder.reset(false);
                scratch.clear();
                // Heuristique : sortie attendue ~3-4× l'entrée pour du JSON.
                let initial = bytes.len().saturating_mul(4).max(4096);
                let cur_cap = scratch.capacity();
                if cur_cap < initial {
                    scratch.reserve(initial - cur_cap);
                }

                loop {
                    let prev_out = decoder.total_out();
                    let input_pos = decoder.total_in() as usize;
                    let status = decoder
                        .decompress_vec(&bytes[input_pos..], &mut scratch, FlushDecompress::Finish)
                        .expect(
                            "stored compressed _source decodes (compact_after_refresh contract)",
                        );
                    match status {
                        Status::StreamEnd => break,
                        Status::Ok => {
                            // Made progress mais pas encore fini — agrandir le
                            // buffer puis reprendre. Si on n'a fait AUCUN
                            // progrès on évite la boucle infinie.
                            if decoder.total_out() == prev_out {
                                let extra = scratch.capacity().max(4096);
                                scratch.reserve(extra);
                            }
                        }
                        Status::BufError => {
                            // Pas assez de place en sortie — agrandir.
                            let extra = scratch.capacity().max(4096);
                            scratch.reserve(extra);
                        }
                    }
                }
                scratch.clone()
            })
        })
    }

    /// Compresse les bytes d'un `Raw` pour produire un `Compressed`.
    /// Réutilise un `Compress` thread-local (cf. inc3c).
    /// `Compression::fast()` (level 1) : ~3× plus rapide que `default()`
    /// pour ~10 % de ratio en moins ; option B est dominée par la
    /// SOMME (refresh + decode hot path), pas par le ratio.
    #[allow(dead_code)]
    fn encode_for_compact(raw: &[u8]) -> Vec<u8> {
        thread_local! {
            static ENCODER: RefCell<Compress> = RefCell::new(
                Compress::new(Compression::fast(), false),
            );
            static SCRATCH: RefCell<Vec<u8>> = RefCell::new(Vec::with_capacity(4096));
        }

        ENCODER.with(|encoder_cell| {
            SCRATCH.with(|scratch_cell| {
                let mut encoder = encoder_cell.borrow_mut();
                let mut scratch = scratch_cell.borrow_mut();
                encoder.reset();
                scratch.clear();
                // Sortie deflate généralement << entrée pour du JSON
                // (ratio ~3-4×), mais on prévoit large pour éviter la
                // ré-alloc pendant la boucle.
                let initial = raw.len().max(4096);
                let cur_cap = scratch.capacity();
                if cur_cap < initial {
                    scratch.reserve(initial - cur_cap);
                }

                loop {
                    let prev_out = encoder.total_out();
                    let input_pos = encoder.total_in() as usize;
                    let status = encoder
                        .compress_vec(&raw[input_pos..], &mut scratch, FlushCompress::Finish)
                        .expect("Compress::compress_vec only fails on programmer error");
                    match status {
                        Status::StreamEnd => break,
                        Status::Ok | Status::BufError => {
                            if encoder.total_out() == prev_out {
                                let extra = scratch.capacity().max(4096);
                                scratch.reserve(extra);
                            }
                        }
                    }
                }
                scratch.clone()
            })
        })
    }

    /// Compresse `raw` en zstd niveau [`ZSTD_SOURCE_LEVEL`] — tranche 2b,
    /// actif quand [`source_compress_enabled`] retourne `true`. Reutilise
    /// un `zstd::bulk::Compressor` thread-local (meme rationale que
    /// `encode_for_compact` : amortir l'init du contexte `CCtx` sur le hot
    /// path bulk, cf. `docs/paper/contre-expertise-2b-source-2026-07-10.md`
    /// §C Q2). `compress` dimensionne lui-meme le buffer de sortie
    /// (`ZSTD_compressBound`), pas de boucle de croissance necessaire ici
    /// (contrairement au deflate `compress_vec` bas niveau).
    fn encode_zstd(raw: &[u8]) -> Vec<u8> {
        thread_local! {
            static COMPRESSOR: RefCell<ZstdCompressor<'static>> = RefCell::new(
                ZstdCompressor::new(ZSTD_SOURCE_LEVEL)
                    .expect("zstd compressor context initialises at a valid level"),
            );
        }
        COMPRESSOR.with(|cell| {
            cell.borrow_mut()
                .compress(raw)
                .expect("zstd compress of a validated _source blob does not fail")
        })
    }

    /// Decompresse un blob zstd ecrit par [`SourceBlob::encode_zstd`].
    /// Reutilise un `zstd::bulk::Decompressor` thread-local (meme
    /// rationale que `decode_compressed`). `Decompressor::decompress` exige
    /// une capacite de sortie explicite (zstd bulk n'auto-agrandit pas) ;
    /// on part d'une heuristique (×4 la taille compressee, plancher 4 KiB —
    /// meme heuristique que le chemin deflate) et on double jusqu'a ce que
    /// ca tienne, borne a 20 tentatives pour eviter une boucle infinie sur
    /// un store corrompu (le round-trip est garanti lossless par
    /// construction — cf. contrat 2b §A6 — donc ce plafond ne devrait
    /// jamais etre atteint en usage normal).
    fn decode_zstd(bytes: &[u8]) -> Vec<u8> {
        Self::decode_zstd_from(bytes, bytes.len().saturating_mul(4).max(4096))
    }

    /// Variante D1 pour un BLOC : meme decodeur, mais la capacite de
    /// depart tient compte du ratio observe sur des blocs (×5 a ×6, contre
    /// ×1,4 a ×1,9 par document). Sans cela le chemin bloc paierait
    /// systematiquement une tentative `decompress` ratee suivie d'un
    /// doublement, sur CHAQUE hit.
    fn decode_zstd_block(bytes: &[u8]) -> Vec<u8> {
        Self::decode_zstd_from(
            bytes,
            bytes
                .len()
                .saturating_mul(8)
                .max(SOURCE_BLOCK_TARGET_BYTES * 2),
        )
    }

    fn decode_zstd_from(bytes: &[u8], initial_capacity: usize) -> Vec<u8> {
        thread_local! {
            static DECOMPRESSOR: RefCell<ZstdDecompressor<'static>> = RefCell::new(
                ZstdDecompressor::new().expect("zstd decompressor context initialises"),
            );
        }
        DECOMPRESSOR.with(|cell| {
            let mut decompressor = cell.borrow_mut();
            let mut capacity = initial_capacity;
            for _ in 0..20 {
                match decompressor.decompress(bytes, capacity) {
                    Ok(out) => return out,
                    Err(_) => capacity = capacity.saturating_mul(2),
                }
            }
            panic!(
                "stored zstd _source blob did not decode within the capacity growth bound \
                 (store contract violation — round-trip is lossless by construction, cf. \
                 contre-expertise-2b-source-2026-07-10.md §A6)"
            );
        })
    }
}

/// Lit et decode les bytes bruts (JSON) d'un blob [`SourceBlob::OnDisk`],
/// quel que soit son `codec` — amendement 3 du contrat 2b : un store a
/// codec MIXTE (flip de `SURCH_SOURCE_COMPRESS` en cours de vie du
/// process) reste toujours relisible, blob par blob.
fn read_on_disk_bytes(store: &SourceStore, offset: u64, length: u32, codec: u8) -> Vec<u8> {
    match codec {
        SOURCE_CODEC_RAW => store.read(offset, length),
        SOURCE_CODEC_ZSTD => SourceBlob::decode_zstd(&store.read(offset, length)),
        // D1 : `offset` est un LOCATOR de bloc, PAS un offset fichier —
        // aucun `store.read` direct ici.
        SOURCE_CODEC_BLOCK => store.read_block_doc(offset, length),
        other => panic!(
            "unknown _source codec tag {other} on OnDisk blob (contrat 2b amendement 3 : raw={SOURCE_CODEC_RAW}, zstd={SOURCE_CODEC_ZSTD}, bloc={SOURCE_CODEC_BLOCK})"
        ),
    }
}

/// Variante benchmark-only de [`read_on_disk_bytes`]. Le chronometre encadre
/// exactement [`SourceStore::read`], donc `pread_sum` ne comprend ni decode ni
/// JSON. Elle n'est jamais atteinte quand `SURCH_SOURCE_FETCH_PROFILE` est OFF.
fn read_on_disk_bytes_profiled(
    store: &SourceStore,
    offset: u64,
    length: u32,
    codec: u8,
    profile: &mut SourceFetchProfile,
) -> Vec<u8> {
    // D1 : le chemin bloc a sa propre instrumentation (le `pread` porte
    // sur le BLOC compresse, pas sur `length` octets) — il ne passe donc
    // pas par le `store.read` ci-dessous.
    if codec == SOURCE_CODEC_BLOCK {
        return store.read_block_doc_inner(offset, length, Some(profile));
    }

    let pread_started = Instant::now();
    let bytes = store.read(offset, length);
    profile.record_pread(pread_started.elapsed());
    profile.source_bytes += u64::from(length);

    match codec {
        SOURCE_CODEC_RAW => bytes,
        SOURCE_CODEC_ZSTD => {
            let decode_started = Instant::now();
            let decoded = SourceBlob::decode_zstd(&bytes);
            profile.record_zstd_decode(decode_started.elapsed());
            decoded
        }
        other => panic!(
            "unknown _source codec tag {other} on OnDisk blob (contrat 2b amendement 3 : raw={SOURCE_CODEC_RAW}, zstd={SOURCE_CODEC_ZSTD}, bloc={SOURCE_CODEC_BLOCK})"
        ),
    }
}

/// Helper pour parser un [`SourceBlob`] en `Value`. Reutilise par
/// `parsed_source`, `rebuild_index` et `documents_paginated`.
///
/// `mmap M1` : le `store` est lu pour les blobs `OnDisk` (pread sur le
/// segment file-backed, decode selon `codec` via [`read_on_disk_bytes`]) ;
/// les `Compressed` decodent via le `Decompress` thread-local (inchange
/// option B).
fn parse_source_blob(blob: &SourceBlob, store: &SourceStore) -> Value {
    match blob {
        SourceBlob::OnDisk {
            offset,
            length,
            codec,
        } => {
            let bytes = read_on_disk_bytes(store, *offset, *length, *codec);
            serde_json::from_slice(&bytes).expect("stored OnDisk _source is valid JSON")
        }
        SourceBlob::Compressed(bytes) => {
            let decoded = SourceBlob::decode_compressed(bytes.as_ref());
            serde_json::from_slice(&decoded)
                .expect("stored Compressed _source decodes to valid JSON")
        }
    }
}

#[cfg(test)]
thread_local! {
    static SPAN_SOURCE_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn take_span_source_reads_for_test() -> usize {
    SPAN_SOURCE_READS.replace(0)
}

/// Variante benchmark-only de [`parse_source_blob`]. Elle garde les mesures
/// dans une valeur locale retournable par un worker Rayon; aucune metrique ni
/// synchronisation n'est executee par hit.
fn parse_source_blob_profiled(
    blob: &SourceBlob,
    store: &SourceStore,
) -> (Value, SourceFetchProfile) {
    let mut profile = SourceFetchProfile::default();
    let bytes = match blob {
        SourceBlob::OnDisk {
            offset,
            length,
            codec,
        } => read_on_disk_bytes_profiled(store, *offset, *length, *codec, &mut profile),
        SourceBlob::Compressed(bytes) => {
            profile.source_bytes += bytes.len() as u64;
            let decode_started = Instant::now();
            let decoded = SourceBlob::decode_compressed(bytes.as_ref());
            profile.record_zstd_decode(decode_started.elapsed());
            decoded
        }
    };
    profile.decoded_bytes += bytes.len() as u64;

    let json_started = Instant::now();
    let source = serde_json::from_slice(&bytes).expect("stored _source is valid JSON");
    profile.record_json_parse(json_started.elapsed());
    profile.hits = 1;
    (source, profile)
}

use surch_search::scoring::{bm25_score, Bm25Config, Bm25TermScorer};
use surch_search::topk::MinCompetitiveScore;

#[path = "state_doc_values.rs"]
pub(crate) mod doc_values;
pub use doc_values::{DocBitSet, DocValueKind};
#[path = "search_fuzzy_union.rs"]
pub(crate) mod fuzzy_union;
#[cfg(test)]
pub(crate) use fuzzy_union::take_union_regimes_for_test;
pub(crate) use fuzzy_union::UnionScratch;
#[path = "state_write_history.rs"]
mod write_history;
#[cfg(test)]
pub(crate) use write_history::set_test_now_ms;
pub use write_history::DocumentRevision;
use write_history::WriteHistory;
#[path = "state_background.rs"]
mod background;
#[path = "state_closing.rs"]
mod closing;
#[path = "state_commit.rs"]
mod commit;
pub(crate) use commit::IdMapsKey;
#[path = "state_fold_lane.rs"]
mod fold_lane;
/// Layered id maps (`IdLayer` / `LayeredIdMap` / dead bits).
#[path = "state_id_layers.rs"]
mod id_layers;
#[path = "state_index_writer.rs"]
mod index_writer;
#[path = "state_merge_lane.rs"]
mod merge_lane;
pub(crate) use merge_lane::ForceMergeMode;
#[path = "state_refresh_policy.rs"]
mod refresh_policy;
#[path = "state_sync_lane.rs"]
mod sync_lane;
#[path = "state_write_buffers.rs"]
mod write_buffers;
pub(crate) use refresh_policy::{AwaitedWrites, RefreshPolicy, REFRESH_INTERVAL};

use crate::persist::{
    get_json, get_mapping, put_json, put_mapping, DataDir, IndexManifest, IndexPersistState,
    FORMAT_VERSION, IDMAP_KIND, MANIFEST_NAME, META_FORMAT_VERSION, META_FORMAT_VERSION_V2,
    META_FORMAT_VERSION_V3, META_FORMAT_VERSION_V4, META_FORMAT_VERSION_V6, META_KIND, SOURCE_NAME,
};
use crate::scroll::ScrollTable;
use crate::stats::{
    clear_memory_gauges, refresh_jemalloc_purge, refresh_memory_gauges, set_p2_integrity_gauges,
};
use crate::topn::TopN;
use surch_store::persist::{
    fsync_open_dir, full_verification_enabled, hash_file_range, link_or_copy, open_framed_file,
    write_framed_file, FramedReader, FramedWriter, PersistError, SyncFaults,
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum FusedConjunctionScoreMode {
    Should,
    Must,
}

/// One fused term's contribution to the conjunction's `double` sum. L7: a
/// matched term contributes its BM25 score whatever its value (the former
/// generic scorer dropped a `should` term scoring exactly `1.0`, a
/// placeholder artefact Lucene does not have); an unscorable term (no norm)
/// contributes `0`. Both modes now sum identically; the mode is kept as the
/// provenance of the shape (`bool.must` pair vs `should` conjunction).
fn fused_bm25_contribution(score: Option<f64>, _mode: FusedConjunctionScoreMode) -> f64 {
    score.unwrap_or(0.0)
}

/// Accumule les blocs FoR observés pendant UNE tentative P2. Les compteurs
/// sont aussi publiés sur les replis : une erreur ou un segment sans toutes
/// les clauses ne doit pas faire disparaître le travail disque déjà effectué.
#[derive(Default)]
struct P2DiskBlockMetrics {
    blocks_read: u64,
    blocks_total: u64,
}

#[cfg(test)]
thread_local! {
    /// Injection locale : simule une erreur P2 après le premier candidat
    /// scoré pour prouver que le routeur abandonne son buffer temporaire.
    static P2_ERREUR_TARDIVE_INJECTEE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
pub(crate) fn injecter_erreur_p2_tardive_pour_test() {
    P2_ERREUR_TARDIVE_INJECTEE.with(|injection| injection.set(true));
}

#[cfg(test)]
fn consommer_erreur_p2_tardive_injectee() -> bool {
    P2_ERREUR_TARDIVE_INJECTEE.with(|injection| injection.replace(false))
}

#[cfg(test)]
thread_local! {
    /// Miroir local des deux compteurs C1 publiés en métriques
    /// (`surch_dbg_c1_stream_docs_scored_total` /
    /// `surch_dbg_c1_stream_docs_pruned_total`). Les métriques `metrics` sont
    /// globales au processus et les tests tournent en parallèle : un miroir
    /// par thread est le seul moyen d'affirmer, sans flakiness, que la
    /// terminaison anticipée s'est RÉELLEMENT engagée sur CETTE requête.
    static C1_ELAGAGE_OBSERVE: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
fn observer_elagage_c1_pour_test(docs_scored: u64, docs_elagues: u64) {
    C1_ELAGAGE_OBSERVE.with(|observe| {
        let (scores, elagues) = observe.get();
        observe.set((
            scores.saturating_add(docs_scored),
            elagues.saturating_add(docs_elagues),
        ));
    });
}

/// Remet à zéro et renvoie `(documents scorés, documents élagués)` accumulés
/// par le chemin streamé mono-terme depuis le dernier appel.
#[cfg(test)]
pub(crate) fn prendre_elagage_c1_pour_test() -> (u64, u64) {
    C1_ELAGAGE_OBSERVE.with(|observe| observe.replace((0, 0)))
}

impl P2DiskBlockMetrics {
    fn observe_segmented(&mut self, postings: &[SegmentedPostings<'_>]) {
        for term in postings {
            let (read, total) = term.disk_block_counts();
            self.blocks_read = self.blocks_read.saturating_add(read);
            self.blocks_total = self.blocks_total.saturating_add(total);
        }
    }

    fn observe_construction_error(&mut self, error: &SegmentedPostingsError) {
        let (read, total) = error.disk_block_counts();
        self.blocks_read = self.blocks_read.saturating_add(read);
        self.blocks_total = self.blocks_total.saturating_add(total);
    }

    fn publish(&self, index_name: &str, index: &DocumentIndex) {
        if self.blocks_total > 0 {
            metrics::counter!("surch_postings_disk_blocks_read_total").increment(self.blocks_read);
            metrics::counter!("surch_postings_disk_blocks_total").increment(self.blocks_total);
        }
        set_p2_integrity_gauges(index_name, index.postings_p2_integrity_metrics());
    }
}

#[cfg(test)]
mod p1a_fused_must_tests {
    use super::{fused_bm25_contribution, FusedConjunctionScoreMode};

    #[test]
    fn must_conserve_un_score_bm25_unitaire() {
        assert_eq!(
            fused_bm25_contribution(Some(1.0), FusedConjunctionScoreMode::Must),
            1.0
        );
        // L7: Lucene never drops a matched term scoring exactly 1.0.
        assert_eq!(
            fused_bm25_contribution(Some(1.0), FusedConjunctionScoreMode::Should),
            1.0
        );
        assert_eq!(
            fused_bm25_contribution(None, FusedConjunctionScoreMode::Must),
            0.0
        );
    }
}

/// Memory lot M4: id map tables read back from disk since the process started.
static ID_MAP_MATERIALIZATIONS: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

// Track A bulk-ingestion §4 counters: relaxed atomics only, zero cost when unread.
/// Buckets per power of two: a percentile read off the histogram is at most
/// 1/8 above the true value.
const HOLD_SUB_BUCKETS: usize = 8;
const HOLD_BUCKETS: usize = 40 * HOLD_SUB_BUCKETS;

/// Durations of one kind of write-lock hold.
struct HoldStats {
    count: std::sync::atomic::AtomicU64,
    sum_ns: std::sync::atomic::AtomicU64,
    max_ns: std::sync::atomic::AtomicU64,
    hist: [std::sync::atomic::AtomicU64; HOLD_BUCKETS],
}

impl HoldStats {
    const fn new() -> Self {
        Self {
            count: std::sync::atomic::AtomicU64::new(0),
            sum_ns: std::sync::atomic::AtomicU64::new(0),
            max_ns: std::sync::atomic::AtomicU64::new(0),
            hist: [const { std::sync::atomic::AtomicU64::new(0) }; HOLD_BUCKETS],
        }
    }

    fn record(&self, elapsed: std::time::Duration) {
        use std::sync::atomic::Ordering::Relaxed;
        let ns = elapsed.as_nanos() as u64;
        self.count.fetch_add(1, Relaxed);
        self.sum_ns.fetch_add(ns, Relaxed);
        self.max_ns.fetch_max(ns, Relaxed);
        self.hist[hold_bucket(ns)].fetch_add(1, Relaxed);
    }

    fn snapshot(&self) -> HoldSnapshot {
        use std::sync::atomic::Ordering::Relaxed;
        HoldSnapshot {
            count: self.count.load(Relaxed),
            sum_ns: self.sum_ns.load(Relaxed),
            max_ns: self.max_ns.load(Relaxed),
            hist: std::array::from_fn(|bucket| self.hist[bucket].load(Relaxed)),
        }
    }

    fn reset(&self) {
        use std::sync::atomic::Ordering::Relaxed;
        self.count.store(0, Relaxed);
        self.sum_ns.store(0, Relaxed);
        self.max_ns.store(0, Relaxed);
        for bucket in &self.hist {
            bucket.store(0, Relaxed);
        }
    }
}

/// Histogram bucket of a duration: its power of two, then the next three
/// bits of its mantissa.
fn hold_bucket(ns: u64) -> usize {
    if ns < HOLD_SUB_BUCKETS as u64 {
        return ns as usize;
    }
    let exponent = 63 - ns.leading_zeros() as usize;
    let sub = (ns >> (exponent - 3)) as usize & (HOLD_SUB_BUCKETS - 1);
    ((exponent - 2) * HOLD_SUB_BUCKETS + sub).min(HOLD_BUCKETS - 1)
}

/// Smallest duration above every value of `bucket`.
fn hold_bucket_end(bucket: usize) -> u64 {
    if bucket < HOLD_SUB_BUCKETS {
        return bucket as u64 + 1;
    }
    let exponent = bucket / HOLD_SUB_BUCKETS + 2;
    let sub = (bucket % HOLD_SUB_BUCKETS) as u64;
    (HOLD_SUB_BUCKETS as u64 + sub + 1) << (exponent - 3)
}

static REBUILD_INDEX_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static REBUILD_INDEX_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PUBLICATIONS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PUBLICATIONS_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DENSIFY_FIRINGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static DENSIFY_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static WRITE_LOCK_HOLDS: HoldStats = HoldStats::new();
/// Lot M3: waits of write batches at the gate of their index, and holds of its
/// sequencer, by a chunk or by the rotation that hands a generation over.
static GATE_WAITS: HoldStats = HoldStats::new();
static SEQUENCER_HOLDS: HoldStats = HoldStats::new();
/// Partial updates done under the sequencer though their batch was prepared:
/// their document was replaced meanwhile, or by an earlier item of the batch.
static UPDATES_REDONE: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Every publish section, entry to exit under the store write lock: install,
/// merges, and the densify that may follow.
static PUBLISH_HOLDS: HoldStats = HoldStats::new();
/// The steps of a publish, each also timed on its own. The seal and the history
/// replay come before the section and hold no store lock.
static PUBLISH_SEALS: HoldStats = HoldStats::new();
static PUBLISH_REPLAYS: HoldStats = HoldStats::new();
static PUBLISH_DENSIFIES: HoldStats = HoldStats::new();
/// Folds of id layers off the store lock, and their installs under it.
static FOLD_BUILDS: HoldStats = HoldStats::new();
static FOLD_INSTALLS: HoldStats = HoldStats::new();
/// Merges of forward maps, off the store lock.
static TIER_MERGES: HoldStats = HoldStats::new();
/// Data made durable ahead of the commits, a piece at a time.
static SYNCS: HoldStats = HoldStats::new();
/// Segment merges: the build holds no lock, the install holds the store.
static MERGE_BUILDS: HoldStats = HoldStats::new();
static MERGE_INSTALLS: HoldStats = HoldStats::new();

/// The steps of a commit. [`CommitStep::Blocked`] is not one of them: it is
/// how long the commit keeps the writes of its index out.
#[derive(Clone, Copy)]
enum CommitStep {
    Settle,
    IdMaps,
    Source,
    Segments,
    Ids,
    Meta,
    Manifest,
    Install,
    Total,
    Blocked,
}

impl CommitStep {
    const NAMES: [&'static str; 10] = [
        "settle", "id_maps", "source", "segments", "ids", "meta", "manifest", "install", "total",
        "blocked",
    ];

    /// Run `step`, and count the time it takes.
    fn time<T>(self, step: impl FnOnce() -> T) -> T {
        let started = std::time::Instant::now();
        let result = step();
        self.record(started.elapsed());
        result
    }

    fn record(self, elapsed: std::time::Duration) {
        COMMIT_STEPS[self as usize].record(elapsed);
    }
}

static COMMIT_STEPS: [HoldStats; CommitStep::NAMES.len()] =
    [const { HoldStats::new() }; CommitStep::NAMES.len()];

#[cfg(test)]
thread_local! {
    static BULK_PARALLEL_PREPARE_COMMITS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static BULK_IN_LOCK_FALLBACKS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    static FAIL_MERGE_PREANALYZED_AT_DOC_ID: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

/// Test hook: whether the batch holds the document armed in
/// [`FAIL_MERGE_PREANALYZED_AT_DOC_ID`], to be treated as refused by the slot.
/// Disarms the hook.
#[cfg(test)]
fn take_forced_insert_failure(doc_ids: &[u32]) -> bool {
    let armed = FAIL_MERGE_PREANALYZED_AT_DOC_ID.with(|cell| cell.get());
    let forced = armed.is_some_and(|armed| doc_ids.contains(&armed));
    if forced {
        FAIL_MERGE_PREANALYZED_AT_DOC_ID.with(|cell| cell.set(None));
    }
    forced
}

/// Snapshot of the durations of one kind of write-lock hold.
#[derive(Clone, Copy, Debug)]
pub struct HoldSnapshot {
    pub count: u64,
    pub sum_ns: u64,
    pub max_ns: u64,
    hist: [u64; HOLD_BUCKETS],
}

impl Default for HoldSnapshot {
    fn default() -> Self {
        Self {
            count: 0,
            sum_ns: 0,
            max_ns: 0,
            hist: [0; HOLD_BUCKETS],
        }
    }
}

impl HoldSnapshot {
    /// Percentile (ns), at most 1/8 above the true value.
    pub fn percentile_ns(&self, pct: f64) -> u64 {
        let target = ((self.count as f64) * pct).ceil() as u64;
        let mut seen = 0u64;
        for (bucket, &count) in self.hist.iter().enumerate() {
            seen += count;
            if count > 0 && seen >= target {
                return hold_bucket_end(bucket).min(self.max_ns);
            }
        }
        self.max_ns
    }
}

/// Snapshot of process-wide bulk-ingestion instrumentation counters.
#[derive(Clone, Debug, Default)]
pub struct BulkPerfCounters {
    pub rebuild_index_calls: u64,
    pub rebuild_index_ns: u64,
    pub publishes: u64,
    pub publishes_ns: u64,
    pub flush_firings: u64,
    pub flush_ns: u64,
    pub densify_firings: u64,
    pub densify_ns: u64,
    /// Store write-lock sections of the write path: every publish.
    pub write_lock_holds: HoldSnapshot,
    /// Time a write batch waited for an administrative operation.
    pub gate_waits: HoldSnapshot,
    /// Sequencer holds, one per chunk of a batch.
    pub sequencer_holds: HoldSnapshot,
    /// Partial updates done under the sequencer though their batch was
    /// prepared.
    pub updates_redone: u64,
    /// Publish sections, entry to exit under the store write lock. Seals and
    /// history replays run before them, off that lock.
    pub publish_holds: HoldSnapshot,
    pub publish_seals: HoldSnapshot,
    pub publish_replays: HoldSnapshot,
    /// Segment merges, off every lock, and their installs under the store
    /// write lock.
    pub merge_builds: HoldSnapshot,
    pub merge_installs: HoldSnapshot,
    pub publish_densifies: HoldSnapshot,
    pub fold_builds: HoldSnapshot,
    pub fold_installs: HoldSnapshot,
    pub tier_merges: HoldSnapshot,
    /// Pieces of data made durable ahead of the commits.
    pub syncs: HoldSnapshot,
    /// Steps of the commits, by name. `blocked` is the time each one kept the
    /// writes of its index out.
    pub commit_steps: Vec<(&'static str, HoldSnapshot)>,
}

/// One consistent reading of the metrics [`refresh_memory_gauges`] sets.
#[derive(Default)]
pub(crate) struct IndexGaugeSnapshot {
    pub(crate) usage: MemoryUsage,
    pub(crate) doc_count: u64,
    pub(crate) deleted_docs: u64,
    pub(crate) state_docs_overhead: u64,
    pub(crate) state_id_maps: u64,
    pub(crate) disk_segment_bytes: u64,
    pub(crate) disk_segment_peak_bytes: u64,
    pub(crate) disk_postings_bytes: u64,
    pub(crate) disk_postings_skipped_terms: u64,
    pub(crate) disk_subfield_values_bytes: u64,
    pub(crate) postings_codec_stats: BlockedEncodeStats,
    pub(crate) p2_integrity_metrics: surch_index::postings::P2IntegrityMetrics,
    pub(crate) segment_count: usize,
}

/// Shared in-memory API state used by API handlers.
#[derive(Clone)]
pub struct AppState {
    /// See [`closing`]. First, to be dropped first.
    ownership: closing::Ownership,
    #[cfg(test)]
    pub(crate) before_cache_put: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) before_bulk_commit: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) on_pause_point: Option<Arc<dyn Fn(index_writer::PausePoint) + Send + Sync>>,
    #[cfg(test)]
    pub(crate) before_subfield_streaming_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) after_streaming_block_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) before_streaming_pin_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) after_candidate_resolution_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) before_pinned_fallback_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) after_missing_pin_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    pub(crate) before_scroll_advance_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    pub(crate) elastic_product_compat: bool,
    store: Arc<RwLock<MemoryStore>>,
    catalog: Arc<std::sync::Mutex<()>>,
    search_cache: Arc<RwLock<BTreeMap<String, IndexSearchCache>>>,
    search_executor: Arc<std::sync::OnceLock<crate::search_executor::SearchExecutor>>,
    bulk_executor: Arc<std::sync::OnceLock<crate::bulk_executor::BulkExecutor>>,
    bounded_search: bool,
    /// Lot 0b: attribute every search phase to the path that ran it
    /// (`SURCH_PHASE_METRICS=1`). OFF on every production build: the phase
    /// timers then read no clock at all and only `surch_search_path_total`
    /// is emitted. Carried by the state rather than read from a process
    /// global so a test can run both modes in parallel.
    phase_metrics: bool,
    /// The threads that seal, merge and fold.
    background: Arc<background::Background>,
    /// See [`write_buffers`].
    indexing_budget: u64,
    /// Server-side state backing `_search?scroll=…` and
    /// `POST /_search/scroll`. Shared across handlers.
    pub scroll_table: Arc<ScrollTable>,
}

impl Default for AppState {
    fn default() -> Self {
        Self {
            ownership: closing::Ownership::new(),
            store: Arc::default(),
            catalog: Arc::default(),
            search_cache: Arc::default(),
            #[cfg(test)]
            before_cache_put: None,
            #[cfg(test)]
            before_bulk_commit: None,
            #[cfg(test)]
            on_pause_point: None,
            #[cfg(test)]
            before_subfield_streaming_for_test: None,
            #[cfg(test)]
            after_streaming_block_for_test: None,
            #[cfg(test)]
            before_streaming_pin_for_test: None,
            #[cfg(test)]
            after_candidate_resolution_for_test: None,
            #[cfg(test)]
            before_pinned_fallback_for_test: None,
            #[cfg(test)]
            after_missing_pin_for_test: None,
            #[cfg(test)]
            before_scroll_advance_for_test: None,
            search_executor: Arc::default(),
            bulk_executor: Arc::default(),
            bounded_search: false,
            phase_metrics: phase_metrics_enabled(),
            background: background::Background::shared(),
            indexing_budget: write_buffers::indexing_budget(),
            elastic_product_compat: crate::elastic_product_compat_enabled(),
            scroll_table: Arc::default(),
        }
    }
}

#[cfg(test)]
thread_local! {
    /// Documents read by [`AppState::scan_documents`] on this thread.
    pub(crate) static SCANNED_DOCUMENTS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

const SEARCH_CACHE_CAPACITY: usize = 256;

/// Most documents a search reads by id while it holds the store's read guard:
/// one polling interval of [`Stage::Hydration`]. Beyond, it pins them first.
const READ_UNDER_GUARD_DOCS: usize = 64;

/// PR #29 review #14.28 (P1): how many materialise/read rounds
/// [`AppState::with_materialized_terms_reader`] performs before it gives up
/// on observing a materialised term dictionary under its own read guard.
/// Each round re-materialises, so exhausting this means a write kept
/// landing in the (sub-microsecond) window between the materialisation and
/// the guard — the caller's non-dictionary path answers instead.
const TERMS_READY_RETRY_BOUND: usize = 3;

#[derive(Default)]
struct IndexSearchCache {
    generation: Arc<()>,
    entries: HashMap<u64, SearchCacheEntry>,
    order: VecDeque<u64>,
    /// Monotone per-insertion identity (fix3 P1): a rollback removes
    /// or restores only the exact insertion it published, never a
    /// byte-identical entry a later request inserted under the key.
    next_insertion: u64,
}

/// Réponse mémorisée avec sa provenance P1a. Le cache ne relance jamais le
/// scorer : cette donnée conserve la sémantique du compteur lorsqu'une
/// réponse directe saine, RAM, disque ou multi-segment, est servie du cache.
#[derive(Clone)]
struct SearchCacheEntry {
    bytes: Vec<u8>,
    direct_must_fused: bool,
    insertion: u64,
    /// Set when this insertion's own deferred rollback runs
    /// (fix4 P1). The flag is shared with the rollback closure
    /// registered at insertion and travels with the entry object
    /// when a replacement captures it as `previous`, so a later
    /// rollback of that replacement can refuse to resurrect an
    /// entry whose original request was itself abandoned.
    abandoned: Arc<std::sync::atomic::AtomicBool>,
}

#[derive(Default)]
struct MemoryStore {
    scroll_charges: Vec<Arc<crate::scroll::Charge>>,
    indices: BTreeMap<String, InMemoryIndex>,
    aliases: BTreeMap<String, BTreeMap<String, Value>>,
    component_templates: BTreeMap<String, StoredComponentTemplate>,
    index_templates: BTreeMap<String, StoredIndexTemplate>,
    /// MVP L6: opened `SURCH_DATA_DIR` (`None` = historical in-memory
    /// engine, nothing ever written outside the spill tempfiles).
    data_dir: Option<Arc<DataDir>>,
}

impl MemoryStore {
    fn live_allocations(&self, name: &str) -> std::collections::HashSet<usize> {
        self.indices
            .get(name)
            .into_iter()
            .flat_map(|data| data.scroll_allocations(false))
            .map(|(id, _)| id)
            .collect()
    }
}

// Compare only Arc identities on publication, including removal of a
// whole index. Do this before releasing the writer lock so an opening
// scroll cannot observe stale admission usage.
struct StoreWrite<'a> {
    store: std::sync::RwLockWriteGuard<'a, MemoryStore>,
    table: &'a ScrollTable,
}

impl std::ops::Deref for StoreWrite<'_> {
    type Target = MemoryStore;
    fn deref(&self) -> &MemoryStore {
        &self.store
    }
}

impl std::ops::DerefMut for StoreWrite<'_> {
    fn deref_mut(&mut self) -> &mut MemoryStore {
        &mut self.store
    }
}

impl Drop for StoreWrite<'_> {
    fn drop(&mut self) {
        self.table
            .reconcile(|name| self.store.live_allocations(name));
    }
}

// `mmap M1` : `InMemoryIndex` n'est plus `Clone`. Le champ
// `source_store` detient un `Arc<File>` qui ne devrait PAS etre
// duplique (deux indices partageant le meme segment file casseraient
// `next_offset` et les `OnDisk { offset, length }`). Le derive Clone
// originel n'etait pas utilise (verification par grep) — on le retire
// pour eviter un piege future.
/// Largeur en bits de chaque champ du `u64` packe de
/// [`DenseIdMaps::documents`] (plan 2c,
/// `docs/paper/plan-packing-sidetable-2026-07-12.md`) : `[codec:2]
/// [length:22][offset:40]`, MSB -> LSB.
/// - `offset` (40 bits) = 1 Tio adressables dans `source.dat` — a 28,9M
///   docs on mesure ~15 Go orphelins compris, marge 64×. Pour le codec
///   D1 [`SOURCE_CODEC_BLOCK`], ce champ porte un LOCATOR de bloc
///   `[block_id:26][intra_offset:14]` et non un offset fichier (cf.
///   [`pack_block_locator`]) — meme enveloppe de 1 Tio, exprimee en
///   `_source` BRUT plutot qu'en octets fichier.
/// - `length` (22 bits) = 4 Mio/doc max — les `_source` observes
///   (matchID/BEIR) font < 1 Mio ; l'ancien contrat `u32` (4 Gio) etait
///   deja theorique. **Retreci de 23 a 22 bits par D1**, c'est le bit qui
///   finance le 3e codec, exactement comme le plan 2c le prevoyait.
/// - `codec` (2 bits) = [`SOURCE_CODEC_RAW`] / [`SOURCE_CODEC_ZSTD`] /
///   [`SOURCE_CODEC_BLOCK`], 4e valeur libre.
const PACKED_OFFSET_BITS: u32 = 40;
const PACKED_LENGTH_BITS: u32 = 22;
const PACKED_CODEC_BITS: u32 = 2;
const _: () = assert!(PACKED_OFFSET_BITS + PACKED_LENGTH_BITS + PACKED_CODEC_BITS == 64);

const PACKED_OFFSET_SHIFT: u32 = 0;
const PACKED_LENGTH_SHIFT: u32 = PACKED_OFFSET_BITS;
const PACKED_CODEC_SHIFT: u32 = PACKED_OFFSET_BITS + PACKED_LENGTH_BITS;

/// Offset maximal representable (2^40 − 1, soit 1 Tio − 1 o).
const PACKED_OFFSET_MAX: u64 = (1u64 << PACKED_OFFSET_BITS) - 1;
/// Length maximale representable (2^22 − 1, soit 4 Mio − 1 o).
const PACKED_LENGTH_MAX: u32 = (1u32 << PACKED_LENGTH_BITS) - 1;
/// Tag de codec maximal representable sur [`PACKED_CODEC_BITS`] bits.
const PACKED_CODEC_MAX: u8 = (1u8 << PACKED_CODEC_BITS) - 1;

/// Empaquete un pointeur `OnDisk { offset, length, codec }` en un `u64`
/// pour un slot de [`DenseIdMaps::documents`] (plan 2c). `length == 0`
/// est reserve au trou ([`unpack_document_slot`]) — jamais atteint pour
/// un `_source` reel (meme `{}` serialise deja sur 2 octets).
///
/// Panique plutot que de tronquer silencieusement : un doc dont le
/// `_source` (compresse ou non) depasse 4 Mio (plafond abaisse de 8 a
/// 4 Mio par D1, cf. [`PACKED_LENGTH_BITS`]), ou un `source.dat` qui
/// depasse 1 Tio, sortent du contrat de cette side-table packee. Le plan
/// prevoit une `HashMap<u32, SourceBlob>` d'exceptions comme escape-hatch
/// si ce cas se presente un jour — non implementee ici, pas encore
/// necessaire (aucun `_source` deces/matchID/BEIR n'approche 4 Mio).
fn pack_document_slot(offset: u64, length: u32, codec: u8) -> u64 {
    assert!(
        length <= PACKED_LENGTH_MAX,
        "doc _source > 4 MiB non supporté par la side-table packée"
    );
    assert!(
        offset <= PACKED_OFFSET_MAX,
        "offset _source > 1 TiB non supporté par la side-table packée"
    );
    debug_assert!(
        codec <= PACKED_CODEC_MAX,
        "codec _source doit tenir sur 2 bits (0=raw, 1=zstd par-doc, 2=bloc) — voir \
         SOURCE_CODEC_RAW/SOURCE_CODEC_ZSTD/SOURCE_CODEC_BLOCK"
    );
    ((u64::from(codec) & u64::from(PACKED_CODEC_MAX)) << PACKED_CODEC_SHIFT)
        | (u64::from(length) << PACKED_LENGTH_SHIFT)
        | (offset << PACKED_OFFSET_SHIFT)
}

/// Deballe un slot packe en `(offset, length, codec)`, ou `None` si c'est
/// un trou (`length == 0` — doc supprime avant ce densify, cf. le champ
/// `documents` de [`DenseIdMaps`]).
fn unpack_document_slot(packed: u64) -> Option<(u64, u32, u8)> {
    let length = ((packed >> PACKED_LENGTH_SHIFT) & u64::from(PACKED_LENGTH_MAX)) as u32;
    if length == 0 {
        return None;
    }
    let offset = (packed >> PACKED_OFFSET_SHIFT) & PACKED_OFFSET_MAX;
    let codec = ((packed >> PACKED_CODEC_SHIFT) as u8) & PACKED_CODEC_MAX;
    Some((offset, length, codec))
}

/// Empaquete un [`SourceBlob`] vivant du chemin dense en `u64` (plan 2c).
/// Seul `OnDisk` peut apparaitre ici : depuis `mmap M1`, aucun chemin de
/// densify ne peut produire de `Compressed` — `compact_after_refresh`,
/// seul producteur de `Compressed`, n'est plus appele nulle part (voir le
/// "Constat structurel" #1 du plan). `unreachable!` documente ce contrat
/// plutot que de tronquer silencieusement un cas cense impossible.
fn pack_source_blob(blob: &SourceBlob) -> u64 {
    match blob {
        SourceBlob::OnDisk {
            offset,
            length,
            codec,
        } => pack_document_slot(*offset, *length, *codec),
        SourceBlob::Compressed(_) => unreachable!(
            "densify ne doit jamais voir de SourceBlob::Compressed sur le chemin dense \
             (mmap M1 : compact_after_refresh n'est plus appele — plan 2c, \
             docs/paper/plan-packing-sidetable-2026-07-12.md, Constat structurel #1)"
        ),
    }
}

/// Lot C `C2` : snapshot immuable et dense des 3 anciennes `BTreeMap`
/// (`documents`, `document_ids`, `reverse_document_ids`), materialise a
/// chaque `_refresh` par [`InMemoryIndex::densify`]. Remplace jusqu'a
/// ~1,36 M allocations `Arc<str>` + nœuds `BTreeMap` individuelles (la
/// source de fragmentation interne mesuree — cf. commit "gauges internes
/// jemalloc pour expliquer le gap heap anon") par des buffers contigus :
/// - `forward` : FST `uid -> doc_id`. Zero allocation par UID — les
///   octets sont encodes dans le graphe FST partage-prefixe (meme
///   crate/pattern que `TermDictionary`, cf. `surch-index::postings`).
/// - `reverse_uids` / `reverse_offsets` : `doc_id -> uid` empaquetes en
///   UN buffer + une table d'offsets CSR (`len = doc_count + 1`), indexee
///   directement par `doc_id`. Un "trou" (doc_id supprime avant ce
///   densify) est encode par `offsets[i] == offsets[i+1]` (span vide) —
///   sans collision possible avec un UID legitime car `document_handler`
///   rejette tout id vide en amont (`document.rs::document_handler`:
///   "document id must not be empty").
/// - `documents` : `_source` indexe par `doc_id`, empaquete en `u64` (plan
///   2c, `docs/paper/plan-packing-sidetable-2026-07-12.md` — remplace
///   l'ancien `Vec<Option<SourceBlob>>` ~24 o/slot par 8 o/slot, −433 Mio
///   anon a 28,9M docs). Encodage `[codec:1][length:23][offset:40]`
///   (MSB -> LSB), trou = `length == 0` : voir [`pack_document_slot`] /
///   [`unpack_document_slot`] ci-dessus.
///
/// `doc_id` n'est **jamais reutilise** (`InMemoryIndex::next_doc_id` ne
/// fait qu'incrementer ; un uid absent — y compris un uid precedemment
/// supprime — reçoit toujours un id neuf, voir
/// [`InMemoryIndex::upsert_document_deferred`]) : un trou reste un trou a
/// vie, il n'est jamais "re-rempli" en place, seulement omis du PROCHAIN
/// snapshot dense.
///
/// C1 fix (revue independante, design doc §C1) : `reverse_uids`/
/// `reverse_offsets`/`documents` etaient des `Box<[T]>` exact-fit (zero
/// slack, optimal en steady-state) — mais `Box<[T]>::into_vec()` PUIS
/// `Vec::into_boxed_slice()` (le cycle que `InMemoryIndex::densify_full`/
/// `densify_append_only` faisait a CHAQUE appel) shrink-to-fit
/// SYSTEMATIQUEMENT la capacite a la longueur exacte a la fin de chaque
/// appel, ce qui annule tout le benefice de la croissance amortie d'un
/// `Vec` : la tranche SUIVANTE re-declenche une reallocation+copie de la
/// TOTALITE du buffer courant (pas seulement la tranche neuve), rendant
/// `densify_append_only` cumulativement O(N²/tranche) au lieu de O(N)
/// amorti — feedback direct de la revue Opus sur ce fix (voir le doc
/// design §C1 fix). `Vec<T>` (sans `into_boxed_slice()` final) laisse la
/// capacite geometrique-croissante de `Vec` survivre d'un appel au
/// suivant : la MAJORITE des tranches n'ont alors PLUS besoin de
/// reallouer du tout (la capacite residuelle suffit), au prix d'un peu de
/// slack resident en steady-state (borne, pas illimite) — echange
/// clairement favorable pour borner le PIC transitoire, l'objectif de ce
/// fix. Les accesseurs `uid`/`blob`/`doc_count` ci-dessous sont
/// INCHANGES : `Vec<T>` deref vers `&[T]`, `.len()`/`.get()`/l'indexation
/// se comportent identiquement (bornes sur la longueur LOGIQUE, jamais la
/// capacite).
///
/// Lot M4b : `forward` est une pile de FST immuables, une par repli, et les
/// tables par `doc_id` une suite de chunks immuables ([`fold_lane`]). Un
/// repli n'y touche rien de ce qui existe ; cloner la structure ne copie que
/// ces listes d'`Arc`.
#[derive(Clone, Debug, Default)]
struct DenseIdMaps {
    /// Shared with the sequencer, which resolves ids off the store lock.
    forward: fold_lane::ForwardTiers,
    /// Every chunk but the newest, oldest first.
    frozen: Vec<Arc<IdChunk>>,
    tail: Arc<IdChunk>,
    /// Memory lot M4: set on a reopened index under `SURCH_IDMAP_DISK=1`;
    /// the four heap tables above are then empty and every accessor reads
    /// the persisted file.
    disk: Option<Arc<IdMapRegions>>,
}

#[derive(Debug, Default, Clone)]
struct IdChunk {
    start: u32,
    reverse_uids: Vec<u8>,
    reverse_offsets: Vec<u32>,
    documents: Vec<u64>,
}

impl DenseIdMaps {
    fn chunks(&self) -> impl Iterator<Item = &IdChunk> {
        self.frozen
            .iter()
            .chain(std::iter::once(&self.tail))
            .map(Arc::as_ref)
    }

    fn chunk(&self, id: u32) -> (&IdChunk, usize) {
        let chunk = if id >= self.tail.start {
            &self.tail
        } else {
            &self.frozen[self.frozen.partition_point(|chunk| chunk.start <= id) - 1]
        };
        (chunk, (id - chunk.start) as usize)
    }

    fn reverse_bytes(&self) -> (u64, u64) {
        self.chunks().fold((0, 0), |(docs, ids), c| {
            (
                docs + c.documents.capacity() as u64 * 8,
                ids + c.reverse_uids.capacity() as u64 + c.reverse_offsets.capacity() as u64 * 4,
            )
        })
    }

    /// Nombre de `doc_id` couverts par ce snapshot (vivants ou trous).
    fn doc_count(&self) -> u32 {
        if let Some(disk) = &self.disk {
            return disk.doc_slots;
        }
        self.tail.start + self.tail.documents.len() as u32
    }

    /// UID pour `doc_id` ; `None` si hors bornes ou trou (doc supprime
    /// avant ce densify).
    fn uid(&self, doc_id: u32) -> Option<std::borrow::Cow<'_, str>> {
        if let Some(disk) = &self.disk {
            return disk.uid(doc_id).map(std::borrow::Cow::Owned);
        }
        let (chunk, idx) = self.chunk(doc_id);
        // A zeroed slot marks a doc tombstoned in a prior densify upsert whose
        // CSR reverse_uids span could not shrink in place.
        unpack_document_slot(*chunk.documents.get(idx)?)?;
        let start = *chunk.reverse_offsets.get(idx)?;
        let end = *chunk.reverse_offsets.get(idx + 1)?;
        if start == end {
            return None;
        }
        std::str::from_utf8(&chunk.reverse_uids[start as usize..end as usize])
            .ok()
            .map(std::borrow::Cow::Borrowed)
    }

    /// `_source` stocke pour `doc_id` ; `None` si hors bornes ou trou.
    /// Retourne PAR VALEUR depuis le plan 2c : `OnDisk` est reconstruit a
    /// partir du slot packe ([`unpack_document_slot`]), copie triviale de
    /// scalaires, aucun cout au-dela du deballage lui-meme.
    fn blob(&self, doc_id: u32) -> Option<SourceBlob> {
        let packed = match &self.disk {
            Some(disk) => disk.slot(doc_id)?,
            None => {
                let (chunk, idx) = self.chunk(doc_id);
                *chunk.documents.get(idx)?
            }
        };
        let (offset, length, codec) = unpack_document_slot(packed)?;
        Some(SourceBlob::OnDisk {
            offset,
            length,
            codec,
        })
    }

    /// `doc_id` pour `uid` dans CE snapshot, sans tenir compte des
    /// suppressions posterieures — voir [`InMemoryIndex::resolve_uid`]
    /// pour la resolution complete (dirty + tombstones + dense).
    fn forward_get(&self, uid: &str) -> Option<u32> {
        match &self.disk {
            Some(disk) => {
                let doc_id = disk.forward()?.get(uid.as_bytes())?;
                Some(doc_id as u32)
            }
            None => self.forward.get(uid),
        }
    }

    /// Review P0: whether `doc_id` has a public uid, without I/O on disk.
    fn has_uid(&self, doc_id: u32) -> bool {
        match &self.disk {
            Some(disk) => disk.has_uid(doc_id),
            None => self.uid(doc_id).is_some(),
        }
    }

    /// Review P0: whether `doc_id` has a `_source` slot, without I/O on disk.
    fn has_blob(&self, doc_id: u32) -> bool {
        match &self.disk {
            Some(disk) => disk.has_slot(doc_id),
            None => self.blob(doc_id).is_some(),
        }
    }

    /// Memory lot M4: heap tables read back from disk replace the regions.
    fn install(&mut self, (forward, reverse_uids, reverse_offsets, documents): HeapIdMaps) {
        self.disk = None;
        self.forward = fold_lane::ForwardTiers::from_map(forward);
        self.frozen.clear();
        self.tail = Arc::new(IdChunk {
            start: 0,
            reverse_uids,
            reverse_offsets,
            documents,
        });
    }

    /// Memory lot M4: brings disk-backed id maps back into the heap before
    /// a write rebuilds them (`densify` takes the heap tables). Writes do
    /// it earlier, outside the write lock
    /// ([`AppState::bring_id_maps_to_heap`]); this is the backstop.
    fn materialize(&mut self) -> Result<(), PersistError> {
        if let Some(disk) = &self.disk {
            let heap = disk
                .to_heap()
                .map_err(|error| PersistError::io(&disk.path, error))?;
            self.install(heap);
        }
        Ok(())
    }
}

/// Memory lot M4 (`.remote/mem-design.md` §D, without mmap): whether a
/// reopened index reads its id maps back from the persisted `ids-*.ids`
/// file by `pread` instead of decoding them into the heap. `1` = on; any
/// other value or no variable = off (the historical heap decode).
/// Read at each reopen (not a hot path).
///
/// A file of at most [`SMALL_TABLES`] bytes is decoded all the same: read by
/// `pread`, it would stay open, and a server may hold thousands of small
/// indices.
fn idmap_disk_enabled(bytes: u64) -> bool {
    if !cfg!(unix) {
        return false;
    }
    match IDMAP_DISK_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    bytes > SMALL_TABLES
        && std::env::var("SURCH_IDMAP_DISK")
            .ok()
            .is_some_and(|value| value.trim() == "1")
}

/// Up to this size, the tables of a reopened index are read into the heap.
const SMALL_TABLES: u64 = 256 << 10;

/// `0` = follow `SURCH_IDMAP_DISK`, `1` = off, `2` = on.
static IDMAP_DISK_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Memory lot M3: whether a reopened index leaves its `index_prefixes`
/// postings in its meta file and reads them per query (`SURCH_PREFIX_DISK=1`)
/// instead of decoding them into the heap. Read at each reopen; small files as
/// in [`idmap_disk_enabled`].
fn prefix_disk_enabled(bytes: u64) -> bool {
    if !cfg!(unix) {
        return false;
    }
    match PREFIX_DISK_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => return false,
        2 => return true,
        _ => {}
    }
    bytes > SMALL_TABLES
        && std::env::var("SURCH_PREFIX_DISK")
            .ok()
            .is_some_and(|value| value.trim() == "1")
}

/// `0` = follow `SURCH_PREFIX_DISK`, `1` = off, `2` = on.
static PREFIX_DISK_OVERRIDE: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(0);

/// Test hook: forces the prefix postings mode of later reopens in this
/// process (`None` = follow `SURCH_PREFIX_DISK`).
#[doc(hidden)]
pub fn set_prefix_disk_override(mode: Option<bool>) {
    let value = match mode {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    PREFIX_DISK_OVERRIDE.store(value, std::sync::atomic::Ordering::Relaxed);
}

/// Test hook: forces the id-map decode mode of later reopens in this
/// process (`None` = follow `SURCH_IDMAP_DISK`).
#[doc(hidden)]
pub fn set_idmap_disk_override(mode: Option<bool>) {
    let value = match mode {
        None => 0,
        Some(false) => 1,
        Some(true) => 2,
    };
    IDMAP_DISK_OVERRIDE.store(value, std::sync::atomic::Ordering::Relaxed);
}

#[cfg(unix)]
fn pread_exact(file: &std::fs::File, buf: &mut [u8], at: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, at)
}

#[cfg(not(unix))]
fn pread_exact(_file: &std::fs::File, _buf: &mut [u8], _at: u64) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "id maps on disk need pread",
    ))
}

/// The four id-map tables of a reopened index, left in their persisted
/// file (hash-verified at open, kept open so a later generation's garbage
/// collection cannot pull it away) and read per hit: two `pread`s for a
/// uid, one for a `_source` slot. The forward FST (uid -> doc id) is read
/// on the first id-addressed call only; the search load never issues one.
/// Any write goes through [`DenseIdMaps::materialize`] first.
#[derive(Debug)]
struct IdMapRegions {
    file: std::fs::File,
    path: std::path::PathBuf,
    /// `doc_slots`: number of `documents` slots; `reverse_offsets` holds
    /// one more.
    doc_slots: u32,
    forward_at: Option<(u64, u64)>,
    uids_at: u64,
    uids_len: u64,
    offsets_at: u64,
    /// `reverse_offsets` entries: `doc_slots + 1`, or `0` for an empty map.
    offset_count: u64,
    documents_at: u64,
    /// Review P0: liveness without I/O. Bit `d` is set iff document `d`
    /// has a public uid (non-empty offsets range) / a `_source` slot
    /// (non-zero packed length); both filled while streaming at open.
    uid_present: Vec<u64>,
    slot_present: Vec<u64>,
    forward: std::sync::OnceLock<Map<Vec<u8>>>,
}

fn bit_is_set(words: &[u64], doc_id: u32) -> bool {
    words
        .get(doc_id as usize / 64)
        .is_some_and(|word| (word >> (doc_id % 64)) & 1 == 1)
}

fn set_bit(words: &mut [u64], doc_id: u64) {
    if let Some(word) = words.get_mut((doc_id / 64) as usize) {
        *word |= 1 << (doc_id % 64);
    }
}

/// The id maps decoded into the heap (forward, reverse uids, reverse
/// offsets, packed `_source` slots).
type HeapIdMaps = (Option<Map<Vec<u8>>>, Vec<u8>, Vec<u32>, Vec<u64>);

impl IdMapRegions {
    /// Review P1: a failed read of the index's own hash-verified file is a
    /// storage fault, never "no such document". It fails the request (the
    /// router's panic layer answers 500); the read paths hold the store
    /// lock for reading only, which a panic does not poison, and writes
    /// bring the maps back to the heap before taking the write lock
    /// ([`AppState::bring_id_maps_to_heap`]).
    fn read_or_fail(&self, at: u64, buf: &mut [u8]) {
        if let Err(error) = pread_exact(&self.file, buf, at) {
            panic!(
                "{}: id maps unreadable at offset {at}: {error}",
                self.path.display()
            );
        }
    }

    fn read_vec(&self, at: u64, len: u64) -> std::io::Result<Vec<u8>> {
        let len = usize::try_from(len).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "region too large")
        })?;
        let mut buf = vec![0u8; len];
        pread_exact(&self.file, &mut buf, at)?;
        Ok(buf)
    }

    fn has_uid(&self, doc_id: u32) -> bool {
        bit_is_set(&self.uid_present, doc_id) && bit_is_set(&self.slot_present, doc_id)
    }

    fn has_slot(&self, doc_id: u32) -> bool {
        bit_is_set(&self.slot_present, doc_id)
    }

    /// Two `pread`s; none for a document without uid. The offsets were
    /// checked monotonic and bounded by the uid bytes at open.
    fn uid(&self, doc_id: u32) -> Option<String> {
        if !self.has_uid(doc_id) {
            return None;
        }
        let mut pair = [0u8; 8];
        self.read_or_fail(self.offsets_at + u64::from(doc_id) * 4, &mut pair);
        let start = u32::from_le_bytes(pair[..4].try_into().expect("4 bytes"));
        let end = u32::from_le_bytes(pair[4..].try_into().expect("4 bytes"));
        // Bounds re-checked on every read (review P1): a file changed after
        // open must fail the request, never size a huge allocation.
        if start >= end || u64::from(end) > self.uids_len {
            panic!(
                "{}: uid offsets {start}..{end} of doc {doc_id} outside 0..{}",
                self.path.display(),
                self.uids_len
            );
        }
        let mut bytes = vec![0u8; (end - start) as usize];
        self.read_or_fail(self.uids_at + u64::from(start), &mut bytes);
        // Same answer as the heap decode for a non-UTF-8 uid.
        String::from_utf8(bytes).ok()
    }

    /// One `pread`; none for a document without `_source` slot.
    fn slot(&self, doc_id: u32) -> Option<u64> {
        if !self.has_slot(doc_id) {
            return None;
        }
        let mut packed = [0u8; 8];
        self.read_or_fail(self.documents_at + u64::from(doc_id) * 8, &mut packed);
        Some(u64::from_le_bytes(packed))
    }

    /// Loaded on the first id-addressed call. A failed load is not cached:
    /// the request fails and the next call retries.
    fn forward(&self) -> Option<&Map<Vec<u8>>> {
        let (at, len) = self.forward_at?;
        Some(self.forward.get_or_init(|| {
            let mut bytes = vec![0u8; usize::try_from(len).expect("FST length fits memory")];
            self.read_or_fail(at, &mut bytes);
            Map::new(bytes)
                .unwrap_or_else(|error| panic!("{}: invalid uid FST: {error}", self.path.display()))
        }))
    }

    fn forward_bytes(&self) -> u64 {
        self.forward
            .get()
            .map_or(0, |map| map.as_fst().as_bytes().len() as u64)
    }

    /// `count` little-endian values of `N` bytes from `at`, read by blocks.
    fn read_values<const N: usize, T>(
        &self,
        at: u64,
        count: u64,
        decode: fn([u8; N]) -> T,
    ) -> std::io::Result<Vec<T>> {
        const BLOCK: usize = 1 << 20;
        let count = usize::try_from(count).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::InvalidData, "region too large")
        })?;
        let mut values = Vec::with_capacity(count);
        let mut buf = vec![0u8; BLOCK.min(count.saturating_mul(N))];
        let per_block = (BLOCK / N).max(1);
        let mut done = 0usize;
        while done < count {
            let take = per_block.min(count - done);
            let bytes = &mut buf[..take * N];
            pread_exact(&self.file, bytes, at + (done * N) as u64)?;
            values.extend(bytes.as_chunks::<N>().0.iter().map(|chunk| decode(*chunk)));
            done += take;
        }
        Ok(values)
    }

    /// All four tables read back into the heap.
    fn to_heap(&self) -> std::io::Result<HeapIdMaps> {
        let forward = match self.forward_at {
            None => None,
            Some((at, len)) => Some(Map::new(self.read_vec(at, len)?).map_err(|error| {
                std::io::Error::new(std::io::ErrorKind::InvalidData, error.to_string())
            })?),
        };
        let uids = self.read_vec(self.uids_at, self.uids_len)?;
        // Review P1.2: decoded by blocks, no raw copy of a whole table.
        let offsets = self.read_values(self.offsets_at, self.offset_count, u32::from_le_bytes)?;
        let documents = self.read_values(
            self.documents_at,
            u64::from(self.doc_slots),
            u64::from_le_bytes,
        )?;
        // These bytes can change after open. Recheck boundaries before
        // uid() can mistake malformed UTF-8 for a deleted document.
        let invalid = || std::io::Error::from(std::io::ErrorKind::InvalidData);
        if let Some(map) = &forward {
            map.as_fst().verify().map_err(|_| invalid())?;
        }
        let text = std::str::from_utf8(&uids).map_err(|_| invalid())?;
        for (id, pair) in offsets.windows(2).enumerate() {
            let uid = text
                .get(pair[0] as usize..pair[1] as usize)
                .ok_or_else(invalid)?;
            let present = unpack_document_slot(documents[id]).is_some();
            let has_uid_span = !uid.is_empty();
            // Densify upsert zeroes `documents[id]` while leaving stale
            // reverse_uids spans in place, so `!present && has_uid_span` is
            // valid; a live slot must always have a non-empty uid span.
            if (present && !has_uid_span)
                || present != self.has_slot(id as u32)
                || has_uid_span != bit_is_set(&self.uid_present, id as u32)
            {
                return Err(invalid());
            }
        }
        Ok((forward, uids, offsets, documents))
    }
}

/// Id maps read from an `ids-*.ids` file, with the structural checks the
/// caller reports once the payload hash is verified.
struct DecodedIdMaps {
    maps: DenseIdMaps,
    /// Offsets start at 0, never decrease, end at the uid bytes length,
    /// one more than the slots, slots within `next_doc_id`.
    shape_ok: bool,
    /// Every `_source` slot points inside the persisted source store.
    slots_ok: bool,
}

/// Historical decode: the four tables in the heap.
fn decode_id_maps_in_heap(
    ids: &mut FramedReader,
    next_doc_id: u32,
    slot_in_bounds: &dyn Fn(u64) -> bool,
) -> Result<DecodedIdMaps, PersistError> {
    let forward = match ids.get_u8()? {
        0 => None,
        1 => {
            let bytes = ids.get_bytes()?;
            Some(
                Map::new(bytes)
                    .map_err(|error| ids.corrupt(format!("invalid uid FST: {error}")))?,
            )
        }
        other => return Err(ids.corrupt(format!("invalid option tag {other}"))),
    };
    let reverse_uids = ids.get_bytes()?;
    let reverse_offsets = ids.get_u32s()?;
    let documents = ids.get_u64s()?;
    let shape_ok = if reverse_offsets.is_empty() {
        documents.is_empty() && reverse_uids.is_empty()
    } else {
        reverse_offsets.len() == documents.len() + 1
            && reverse_offsets[0] == 0
            && reverse_offsets.windows(2).all(|pair| pair[0] <= pair[1])
            && *reverse_offsets.last().expect("non-empty") as usize == reverse_uids.len()
            && documents.len() <= next_doc_id as usize
    };
    let slots_ok = documents.iter().all(|&packed| slot_in_bounds(packed));
    Ok(DecodedIdMaps {
        maps: DenseIdMaps {
            forward: fold_lane::ForwardTiers::from_map(forward),
            frozen: vec![],
            tail: Arc::new(IdChunk {
                start: 0,
                reverse_uids,
                reverse_offsets,
                documents,
            }),
            disk: None,
        },
        shape_ok,
        slots_ok,
    })
}

/// Memory lot M4: the same payload streamed (hashed and checked exactly
/// like the heap decode) but kept in the file; only the region offsets
/// stay resident. The forward FST is checked when first loaded.
fn decode_id_maps_on_disk(
    ids: &mut FramedReader,
    ids_path: &std::path::Path,
    next_doc_id: u32,
    slot_in_bounds: &dyn Fn(u64) -> bool,
) -> Result<DecodedIdMaps, PersistError> {
    let forward_at = match ids.get_u8()? {
        0 => None,
        1 => {
            let len = ids.get_count(1)? as u64;
            let at = ids.file_offset();
            // Review P0.1: the FST is checked at open like the heap decode
            // does (`Map::new`), then dropped; it is loaded again on the
            // first id-addressed call.
            let mut bytes = Vec::with_capacity(usize::try_from(len).unwrap_or(0));
            ids.visit_raw(len, 1, |chunk| {
                bytes.extend_from_slice(chunk);
                Ok(())
            })?;
            Map::new(bytes).map_err(|error| ids.corrupt(format!("invalid uid FST: {error}")))?;
            Some((at, len))
        }
        other => return Err(ids.corrupt(format!("invalid option tag {other}"))),
    };
    let uids_len = ids.get_count(1)? as u64;
    let uids_at = ids.file_offset();
    ids.visit_raw(uids_len, 1, |_| Ok(()))?;

    let offset_count = ids.get_count(4)? as u64;
    let offsets_at = ids.file_offset();
    let mut first: Option<u32> = None;
    let mut last: Option<u32> = None;
    let mut monotonic = true;
    // Document `d` has a uid iff offsets[d] < offsets[d + 1].
    let mut uid_present = vec![0u64; usize::try_from(offset_count).unwrap_or(0).div_ceil(64)];
    let mut offset_index: u64 = 0;
    ids.visit_raw(offset_count * 4, 4, |chunk| {
        for bytes in chunk.as_chunks::<4>().0 {
            let offset = u32::from_le_bytes(*bytes);
            if first.is_none() {
                first = Some(offset);
            }
            if let Some(previous) = last {
                if offset < previous {
                    monotonic = false;
                } else if offset > previous {
                    set_bit(&mut uid_present, offset_index - 1);
                }
            }
            last = Some(offset);
            offset_index += 1;
        }
        Ok(())
    })?;

    let doc_slots = ids.get_count(8)? as u64;
    let documents_at = ids.file_offset();
    let mut slots_ok = true;
    let mut slot_present = vec![0u64; usize::try_from(doc_slots).unwrap_or(0).div_ceil(64)];
    let mut slot_index: u64 = 0;
    ids.visit_raw(doc_slots * 8, 8, |chunk| {
        for bytes in chunk.as_chunks::<8>().0 {
            let packed = u64::from_le_bytes(*bytes);
            if !slot_in_bounds(packed) {
                slots_ok = false;
            }
            if unpack_document_slot(packed).is_some() {
                set_bit(&mut slot_present, slot_index);
            }
            slot_index += 1;
        }
        Ok(())
    })?;

    let shape_ok = if offset_count == 0 {
        doc_slots == 0 && uids_len == 0
    } else {
        offset_count == doc_slots + 1
            && first == Some(0)
            && monotonic
            && last.map(u64::from) == Some(uids_len)
            && doc_slots <= u64::from(next_doc_id)
    };
    // Review P3: the descriptor whose bytes were just hashed, not a reopen
    // by path.
    let file = ids
        .try_clone_file()
        .map_err(|error| PersistError::io(ids_path, error))?;
    Ok(DecodedIdMaps {
        maps: DenseIdMaps {
            disk: Some(Arc::new(IdMapRegions {
                file,
                path: ids_path.to_path_buf(),
                doc_slots: u32::try_from(doc_slots).unwrap_or(u32::MAX),
                forward_at,
                uids_at,
                uids_len,
                offsets_at,
                offset_count,
                documents_at,
                uid_present,
                slot_present,
                forward: std::sync::OnceLock::new(),
            })),
            ..DenseIdMaps::default()
        },
        shape_ok,
        slots_ok,
    })
}

#[cfg(test)]
mod packed_document_slot_tests {
    use super::{
        pack_document_slot, unpack_document_slot, PACKED_LENGTH_MAX, PACKED_OFFSET_MAX,
        SOURCE_CODEC_BLOCK, SOURCE_CODEC_RAW, SOURCE_CODEC_ZSTD,
    };

    /// Round-trip : ce que `pack` encode, `unpack` le retrouve a
    /// l'identique, pour les TROIS codecs (D1 elargit le champ a 2 bits).
    #[test]
    fn round_trip_raw_and_zstd() {
        for (offset, length, codec) in [
            (0u64, 2u32, SOURCE_CODEC_RAW),
            (1_234_567u64, 512u32, SOURCE_CODEC_ZSTD),
            (PACKED_OFFSET_MAX, PACKED_LENGTH_MAX, SOURCE_CODEC_ZSTD),
            (0u64, 2u32, SOURCE_CODEC_BLOCK),
            (1_234_567u64, 512u32, SOURCE_CODEC_BLOCK),
            (PACKED_OFFSET_MAX, PACKED_LENGTH_MAX, SOURCE_CODEC_BLOCK),
        ] {
            let packed = pack_document_slot(offset, length, codec);
            assert_eq!(
                unpack_document_slot(packed),
                Some((offset, length, codec)),
                "round-trip failed for offset={offset} length={length} codec={codec}"
            );
        }
    }

    /// Un trou (`length == 0`, quel que soit `offset`) deballe en `None` —
    /// c'est la convention qui remplace l'ancien `Option::None` du
    /// `Vec<Option<SourceBlob>>`.
    #[test]
    fn hole_is_length_zero() {
        assert_eq!(unpack_document_slot(0), None);
        // `offset` non nul mais `length == 0` reste un trou — seul
        // `length` porte la semantique de trou, l'`offset` est ignore.
        let packed = pack_document_slot(999, 0, SOURCE_CODEC_RAW);
        assert_eq!(unpack_document_slot(packed), None);
    }

    /// Bornes maximales : `offset`/`length` a leur plafond exact
    /// (2^40 − 1 / 2^22 − 1) round-trippent sans troncature ni panic.
    #[test]
    fn max_bounds_round_trip() {
        let packed = pack_document_slot(PACKED_OFFSET_MAX, PACKED_LENGTH_MAX, SOURCE_CODEC_ZSTD);
        assert_eq!(
            unpack_document_slot(packed),
            Some((PACKED_OFFSET_MAX, PACKED_LENGTH_MAX, SOURCE_CODEC_ZSTD))
        );
    }

    /// `length` au-dela de 2^22 − 1 (4 Mio) doit paniquer explicitement
    /// plutot que tronquer silencieusement — le garde-fou du plan 2c,
    /// plafond abaisse par D1 (le bit finance le 3e codec).
    #[test]
    #[should_panic(expected = "doc _source > 4 MiB non supporté par la side-table packée")]
    fn length_overflow_panics_with_explicit_message() {
        pack_document_slot(0, PACKED_LENGTH_MAX + 1, SOURCE_CODEC_RAW);
    }

    /// `offset` au-dela de 2^40 − 1 (1 Tio) doit paniquer explicitement
    /// plutot que tronquer silencieusement (meme garde-fou, second champ).
    #[test]
    #[should_panic(expected = "offset _source > 1 TiB non supporté par la side-table packée")]
    fn offset_overflow_panics_with_explicit_message() {
        pack_document_slot(PACKED_OFFSET_MAX + 1, 2, SOURCE_CODEC_RAW);
    }
}

/// Chantier D1 — aller-retour ecriture/lecture du format de bloc.
///
/// Ces tests s'appuient sur [`store_source_bytes`] (le point UNIQUE ou le
/// format d'ecriture est choisi) et sur [`read_on_disk_bytes`] (le point
/// unique de lecture), pas sur les drapeaux d'environnement : un
/// `OnceLock` fige par un autre test du meme binaire ne peut donc pas
/// rendre ces tests inoperants sans qu'ils echouent.
#[cfg(test)]
mod source_block_store_tests {
    use super::{
        pack_block_locator, read_on_disk_bytes, store_source_bytes, store_source_deferred,
        unpack_block_locator, SealedBlocks, SourceBlob, SourceStore, SourceWriteMode,
        SOURCE_BLOCK_CACHE_MAX_BYTES, SOURCE_BLOCK_ID_MAX, SOURCE_BLOCK_INTRA_MAX,
        SOURCE_BLOCK_TARGET_BYTES, SOURCE_CODEC_BLOCK, SOURCE_CODEC_RAW, SOURCE_CODEC_ZSTD,
    };

    /// Ecrit `payload` dans `store` selon `mode` et rend `(blob, attendu)`.
    fn write(store: &mut SourceStore, payload: &[u8], mode: SourceWriteMode) -> SourceBlob {
        store_source_bytes(store, payload, mode)
    }

    /// Relit un blob et exige l'egalite STRICTE, octet pour octet.
    fn assert_reads_back(store: &SourceStore, blob: &SourceBlob, expected: &[u8], label: &str) {
        let SourceBlob::OnDisk {
            offset,
            length,
            codec,
        } = blob
        else {
            panic!("{label}: store_source_bytes doit toujours produire un OnDisk");
        };
        let got = read_on_disk_bytes(store, *offset, *length, *codec);
        assert_eq!(
            got,
            expected,
            "{label}: _source restitue different de l'original ({} o attendus, {} o obtenus)",
            expected.len(),
            got.len()
        );
    }

    /// Documents deterministes et compressibles, style etat civil.
    fn doc(i: usize) -> Vec<u8> {
        format!(
            r#"{{"NOM":"MARTIN","PRENOMS":"JEAN","SEXE":"M","DATE_NAISSANCE":"1930{:04}","COMMUNE_DECES":"01004","SOURCE_LINE":{i}}}"#,
            i % 1231
        )
        .into_bytes()
    }

    /// MVP L6: every write mode (raw, zstd per doc, D1 blocks — the codec
    /// tag is per slot, so a mixed store is legal) reads back byte for byte
    /// from the reopened, persisted `source.dat` + block directory, and the
    /// reopened store keeps appending after the committed prefix.
    /// Lot M3: blocks are compressed outside the lock of the store, by several
    /// writers that finish in any order. Every document reads back at each
    /// point, from the store and from views pinned earlier.
    #[test]
    fn full_blocks_sealed_out_of_order_read_back() {
        let mut store = SourceStore::default();
        let mut written = Vec::new();
        let mut fill = |store: &mut SourceStore, from: usize| {
            for i in from..from + 500 {
                let payload = doc(i);
                let blob = store_source_deferred(store, &payload, SourceWriteMode::ZstdBlock);
                let blob = blob.expect("room for a document");
                written.push((blob, payload));
            }
            written.clone()
        };
        let check = |store: &SourceStore, written: &[(SourceBlob, Vec<u8>)], label: &str| {
            for (blob, payload) in written {
                assert_reads_back(store, blob, payload, label);
            }
        };
        fill(&mut store, 0);
        let first = store.claim_full_blocks();
        let seen = fill(&mut store, 500);
        let second = store.claim_full_blocks();
        assert!(first.len() > 1 && second.len() > 1);
        assert!(store.claim_full_blocks().is_empty(), "claimed once");
        let raw = store.pin();
        check(&raw, &seen, "nothing written");

        let write = |store: &mut SourceStore, claimed| {
            let sealed = SealedBlocks::compress(claimed);
            let (offset, write) = store.segment.reserve(sealed.bytes).expect("room");
            write.run().expect("a written block");
            store.install_blocks(offset, sealed.blocks);
        };
        write(&mut store, second);
        assert_eq!(store.blocks.len(), 0, "the first blocks are missing");
        let partial = store.pin();
        check(&partial, &seen, "second half written");

        // A flush seals what is still claimed; the late install is ignored.
        store.flush_pending_block().unwrap();
        let blocks = store.blocks.to_vec();
        assert_eq!(store.unwritten_blocks(), 0);
        write(&mut store, first);
        assert_eq!(store.blocks.to_vec(), blocks);
        let all = fill(&mut store, 1_000);
        store.flush_pending_block().unwrap();
        check(&store, &all, "everything written");
        check(&raw, &seen, "pinned before the writes");
        check(&partial, &seen, "pinned between the writes");
    }

    #[test]
    fn persisted_store_reopens_every_codec_byte_for_byte() {
        let mut store = SourceStore::default();
        let mut written = Vec::new();
        for i in 0..400 {
            let mode = match i % 3 {
                0 => SourceWriteMode::Raw,
                1 => SourceWriteMode::ZstdPerDoc,
                _ => SourceWriteMode::ZstdBlock,
            };
            let payload = doc(i);
            written.push((write(&mut store, &payload, mode), payload));
        }
        store.flush_pending_block().unwrap();
        store.trim();
        store.segment.sync(&Default::default()).expect("fsync");
        let len = store.bytes_written();
        let persisted = store.segment.path().with_extension("persisted");
        std::fs::hard_link(store.segment.path(), &persisted).expect("link");
        let blocks = store.blocks.to_vec();
        drop(store);

        let mut reopened = SourceStore::open_persisted(&persisted, len, blocks).expect("reopen");
        for (i, (blob, payload)) in written.iter().enumerate() {
            assert_reads_back(&reopened, blob, payload, &format!("doc {i}"));
        }
        let extra = write(&mut reopened, &doc(9_999), SourceWriteMode::ZstdBlock);
        reopened.flush_pending_block().unwrap();
        assert_reads_back(&reopened, &extra, &doc(9_999), "append after reopen");
        assert!(reopened.bytes_written() > len);
        drop(reopened);
        assert!(
            persisted.exists(),
            "a persisted source.dat is never unlinked on drop"
        );
        std::fs::remove_file(&persisted).unwrap();
    }

    #[test]
    fn block_locator_round_trip() {
        for (block_id, intra) in [
            (0u64, 0u32),
            (1, 1),
            (12_345, 9_999),
            (SOURCE_BLOCK_ID_MAX, SOURCE_BLOCK_INTRA_MAX as u32),
        ] {
            let locator = pack_block_locator(block_id, intra);
            assert_eq!(unpack_block_locator(locator), (block_id, intra));
        }
    }

    #[test]
    #[should_panic(expected = "hors contrat D1")]
    fn block_id_overflow_panics() {
        pack_block_locator(SOURCE_BLOCK_ID_MAX + 1, 0);
    }

    /// Bloc PARTIEL, jamais scelle : les documents doivent etre lisibles
    /// immediatement, avant tout `pwrite` (c'est le cas de la fin de
    /// segment et celui de l'index minuscule).
    #[test]
    fn pending_block_is_readable_before_flush() {
        let mut store = SourceStore::default();
        let payloads: Vec<Vec<u8>> = (0..5).map(doc).collect();
        let blobs: Vec<SourceBlob> = payloads
            .iter()
            .map(|p| write(&mut store, p, SourceWriteMode::ZstdBlock))
            .collect();
        assert_eq!(
            store.bytes_written(),
            0,
            "5 petits documents ne doivent declencher AUCUNE ecriture disque"
        );
        for (i, (blob, payload)) in blobs.iter().zip(payloads.iter()).enumerate() {
            assert_reads_back(&store, blob, payload, &format!("pending doc {i}"));
        }
    }

    /// Plusieurs blocs scelles + un bloc partiel en queue : TOUS les
    /// documents se relisent a l'identique, dans les deux etats.
    #[test]
    fn sealed_and_partial_blocks_round_trip() {
        let mut store = SourceStore::default();
        // ~2 000 docs de ~120 o = ~240 Kio bruts = ~15 blocs de 16 Kio,
        // le dernier restant partiel.
        let payloads: Vec<Vec<u8>> = (0..2_000).map(doc).collect();
        let blobs: Vec<SourceBlob> = payloads
            .iter()
            .map(|p| write(&mut store, p, SourceWriteMode::ZstdBlock))
            .collect();
        assert!(
            store.blocks.len() > 3,
            "le corpus de test doit sceller plusieurs blocs, obtenu {}",
            store.blocks.len()
        );
        // Bloc PARTIEL en queue, DETERMINISTE : on scelle tout ce qui
        // precede puis on ecrit un unique document — le tampon ne peut
        // alors ni etre vide ni avoir declenche un scellement.
        store.flush_pending_block().unwrap();
        let tail = doc(999_999);
        let blob_tail = write(&mut store, &tail, SourceWriteMode::ZstdBlock);
        assert!(
            !store.pending.is_empty(),
            "le dernier bloc doit rester partiel"
        );
        assert_reads_back(&store, &blob_tail, &tail, "bloc partiel de queue");
        // Lecture en ordre croissant (chemin balayage) ...
        for (i, (blob, payload)) in blobs.iter().zip(payloads.iter()).enumerate() {
            assert_reads_back(&store, blob, payload, &format!("scan doc {i}"));
        }
        // ... puis en ordre disperse (chemin top-K), pour ne pas dependre
        // du cache de bloc.
        for i in (0..blobs.len()).rev().step_by(37) {
            assert_reads_back(&store, &blobs[i], &payloads[i], &format!("random doc {i}"));
        }
        // Le scellement a bien produit des octets disque, et MOINS que le
        // brut : c'est la propriete que le chantier achete.
        let raw_total: usize = payloads.iter().map(Vec::len).sum();
        assert!(
            store.bytes_written() > 0 && (store.bytes_written() as usize) < raw_total,
            "les blocs scelles doivent etre plus petits que le brut ({} o ecrits pour {raw_total} o bruts)",
            store.bytes_written()
        );
    }

    /// Construit un `_source` synthetique d'au moins `bytes` octets.
    fn oversized(bytes: usize) -> Vec<u8> {
        let mut v = Vec::with_capacity(bytes + 256);
        let mut i = 0usize;
        while v.len() < bytes {
            v.extend_from_slice(&doc(i));
            i += 1;
        }
        v
    }

    /// Un document PLUS GROS qu'un bloc se relit a l'identique dans les
    /// DEUX positions possibles : accole a un document precedent (il
    /// deborde alors le bloc courant), et seul en tete d'un bloc. Le
    /// second cas depasse aussi [`SOURCE_BLOCK_CACHE_MAX_BYTES`], donc il
    /// exerce la branche « bloc trop gros pour etre mis en cache ».
    #[test]
    fn document_larger_than_a_block_round_trips() {
        let mut store = SourceStore::default();
        let before = doc(1);
        let huge_tail = oversized(SOURCE_BLOCK_TARGET_BYTES * 3);
        let huge_alone = oversized(SOURCE_BLOCK_CACHE_MAX_BYTES + SOURCE_BLOCK_TARGET_BYTES);
        let after = doc(2);

        // Cas 1 : le geant commence a un `intra_offset` non nul.
        let blob_before = write(&mut store, &before, SourceWriteMode::ZstdBlock);
        let blob_huge_tail = write(&mut store, &huge_tail, SourceWriteMode::ZstdBlock);
        // Cas 2 : le geant est seul dans son bloc (le precedent vient
        // d'etre scelle par son propre debordement).
        let blob_huge_alone = write(&mut store, &huge_alone, SourceWriteMode::ZstdBlock);
        let blob_after = write(&mut store, &after, SourceWriteMode::ZstdBlock);

        assert_reads_back(&store, &blob_before, &before, "avant le geant");
        assert_reads_back(
            &store,
            &blob_huge_tail,
            &huge_tail,
            "geant en queue de bloc",
        );
        assert_reads_back(
            &store,
            &blob_huge_alone,
            &huge_alone,
            "geant seul dans son bloc",
        );
        assert_reads_back(&store, &blob_after, &after, "apres le geant");
        // Relecture APRES avoir touche d'autres blocs : verifie que le
        // bloc geant, non mis en cache, se redecompresse correctement.
        assert_reads_back(&store, &blob_huge_alone, &huge_alone, "geant relu");
    }

    /// `_source` minimal (`{}`, 2 octets — le plus petit qu'un document
    /// reel puisse produire) et documents adjacents de taille nulle en
    /// bordure de bloc.
    #[test]
    fn tiny_documents_round_trip() {
        let mut store = SourceStore::default();
        let empty_object = b"{}".to_vec();
        let first = write(&mut store, &empty_object, SourceWriteMode::ZstdBlock);
        // Un document de longueur 0 est representable au niveau du STORE
        // (mais pas au niveau du slot packe, ou `length == 0` signifie
        // trou) : on verifie que le store lui-meme reste coherent.
        let zero = write(&mut store, b"", SourceWriteMode::ZstdBlock);
        let third = write(&mut store, &empty_object, SourceWriteMode::ZstdBlock);
        assert_reads_back(&store, &first, &empty_object, "{} initial");
        assert_reads_back(&store, &zero, b"", "document de longueur nulle");
        assert_reads_back(&store, &third, &empty_object, "{} final");
    }

    /// COMPATIBILITE : un store MIXTE (ancien format par-doc, ancien
    /// format brut, nouveau format bloc) se relit integralement. C'est la
    /// preuve que le choix « pas de reindexation » tient.
    #[test]
    fn mixed_codec_store_stays_readable() {
        let mut store = SourceStore::default();
        let a = doc(11);
        let b = doc(22);
        let c = doc(33);
        let d = doc(44);

        let blob_raw = write(&mut store, &a, SourceWriteMode::Raw);
        let blob_perdoc = write(&mut store, &b, SourceWriteMode::ZstdPerDoc);
        let blob_block = write(&mut store, &c, SourceWriteMode::ZstdBlock);
        let blob_raw2 = write(&mut store, &d, SourceWriteMode::Raw);

        assert_eq!(codec_of(&blob_raw), SOURCE_CODEC_RAW);
        assert_eq!(codec_of(&blob_perdoc), SOURCE_CODEC_ZSTD);
        assert_eq!(codec_of(&blob_block), SOURCE_CODEC_BLOCK);

        assert_reads_back(&store, &blob_raw, &a, "ancien codec brut");
        assert_reads_back(&store, &blob_perdoc, &b, "ancien codec zstd par-doc");
        assert_reads_back(&store, &blob_block, &c, "nouveau codec bloc");
        assert_reads_back(&store, &blob_raw2, &d, "brut apres un bloc");
    }

    /// Le format bloc doit rester ecrit APRES un scellement force
    /// (l'equivalent d'un `_refresh`), sans changer un seul octet
    /// restitue, et sans laisser de tampon en RAM.
    #[test]
    fn explicit_flush_is_transparent_and_idempotent() {
        let mut store = SourceStore::default();
        let payloads: Vec<Vec<u8>> = (0..7).map(doc).collect();
        let blobs: Vec<SourceBlob> = payloads
            .iter()
            .map(|p| write(&mut store, p, SourceWriteMode::ZstdBlock))
            .collect();
        store.flush_pending_block().unwrap();
        store.flush_pending_block().unwrap(); // idempotent : ne cree pas un bloc vide
        assert_eq!(store.blocks.len(), 1);
        assert!(store.pending.is_empty());
        assert!(store.bytes_written() > 0);
        for (i, (blob, payload)) in blobs.iter().zip(payloads.iter()).enumerate() {
            assert_reads_back(&store, blob, payload, &format!("post-flush doc {i}"));
        }
    }

    /// DEUX stores vivants dans le meme process (deux index) partagent le
    /// cache thread-local de blocs : leurs `block_id` se recouvrent, seule
    /// l'epoque les distingue. Une confusion rendrait ici le `_source` de
    /// l'index A pour l'index B.
    #[test]
    fn two_stores_do_not_share_cached_blocks() {
        let mut store_a = SourceStore::default();
        let mut store_b = SourceStore::default();
        let payload_a = doc(101);
        let payload_b = doc(202);
        // Assez d'octets pour sceller le bloc 0 des deux cotes.
        let filler: Vec<u8> = vec![b'x'; SOURCE_BLOCK_TARGET_BYTES];

        let blob_a = write(&mut store_a, &payload_a, SourceWriteMode::ZstdBlock);
        write(&mut store_a, &filler, SourceWriteMode::ZstdBlock);
        let blob_b = write(&mut store_b, &payload_b, SourceWriteMode::ZstdBlock);
        write(&mut store_b, &filler, SourceWriteMode::ZstdBlock);

        for _ in 0..3 {
            assert_reads_back(&store_a, &blob_a, &payload_a, "store A");
            assert_reads_back(&store_b, &blob_b, &payload_b, "store B");
        }
    }

    /// `reset()` remet les `block_id` a zero sur un contenu DIFFERENT :
    /// sans changement d'epoque, une entree de cache survivante rendrait
    /// l'ANCIEN contenu. Ce test echoue si l'epoque n'est pas re-tiree.
    #[test]
    fn reset_invalidates_the_block_cache() {
        let mut store = SourceStore::default();
        let old = doc(7);
        let filler: Vec<u8> = vec![b'a'; SOURCE_BLOCK_TARGET_BYTES];
        let blob_old = write(&mut store, &old, SourceWriteMode::ZstdBlock);
        write(&mut store, &filler, SourceWriteMode::ZstdBlock);
        assert_reads_back(&store, &blob_old, &old, "avant reset");

        store.reset();
        let new = doc(9_999);
        let blob_new = write(&mut store, &new, SourceWriteMode::ZstdBlock);
        write(&mut store, &filler, SourceWriteMode::ZstdBlock);
        // Meme block_id (0) et meme intra_offset (0) qu'avant le reset.
        assert_eq!(blob_new_locator(&blob_new), blob_new_locator(&blob_old));
        assert_reads_back(&store, &blob_new, &new, "apres reset");
    }

    fn blob_new_locator(blob: &SourceBlob) -> u64 {
        let SourceBlob::OnDisk { offset, .. } = blob else {
            panic!("OnDisk attendu")
        };
        *offset
    }

    fn codec_of(blob: &SourceBlob) -> u8 {
        let SourceBlob::OnDisk { codec, .. } = blob else {
            panic!("OnDisk attendu")
        };
        *codec
    }

    /// Un locator qui designe un bloc inexistant doit paniquer avec un
    /// message de contrat (fail-closed), jamais rendre des octets
    /// arbitraires.
    #[test]
    #[should_panic(expected = "absent du repertoire")]
    fn unknown_block_fails_closed() {
        let store = SourceStore::default();
        let _ = store.read_block_doc(pack_block_locator(42, 0), 8);
    }

    /// Une tranche qui deborde du bloc doit paniquer, pas tronquer.
    #[test]
    #[should_panic(expected = "hors du bloc en cours")]
    fn out_of_range_slice_fails_closed() {
        let mut store = SourceStore::default();
        let payload = doc(3);
        let _ = write(&mut store, &payload, SourceWriteMode::ZstdBlock);
        let _ = store.read_block_doc(pack_block_locator(0, 0), payload.len() as u32 + 1);
    }
}

/// Lot M2 sequencer history view (`.design-fable.md` §2.5): revisions
/// and delete tombstones are read from the unpublished current layer
/// and the frozen published layers (newest first) before falling back
/// to the lagging published [`WriteHistory`]. Decisions taken against
/// this view are replayed into the published history at publish time
/// with the `now` captured here, never re-read.
struct SequencerView<'a> {
    published: &'a WriteHistory,
    layers: &'a [Arc<id_layers::IdLayer>],
    current: &'a id_layers::IdLayerBuilder,
}

impl write_history::HistoryView for SequencerView<'_> {
    fn revision(&self, doc_id: u32) -> DocumentRevision {
        if let Some(revision) = self.current.revision(doc_id) {
            return revision;
        }
        for layer in self.layers.iter().rev() {
            if let Some(revision) = layer.revision(doc_id) {
                return revision;
            }
        }
        self.published.revision(doc_id)
    }

    fn live_deleted_version(&self, id: &str, now: u64) -> Option<u64> {
        fn from_entry(entry: Option<&id_layers::IdEntry>, now: u64) -> Option<Option<u64>> {
            entry.map(|entry| match entry {
                id_layers::IdEntry::Live { .. } => None,
                id_layers::IdEntry::Deleted {
                    version,
                    expires_at,
                } => (*expires_at > now).then_some(*version),
            })
        }
        if let Some(version) = from_entry(self.current.entry(id), now) {
            return version;
        }
        for layer in self.layers.iter().rev() {
            if let Some(version) = from_entry(layer.forward.get(id), now) {
                return version;
            }
        }
        self.published.live_deleted_version(id, now)
    }
}

/// The published view of an index, which every search reads. It only changes
/// under the store write lock, when its writer installs a sealed generation or
/// when an administrative operation holds the writer's gate. Unpublished writes
/// live in [`index_writer::IndexWriter`].
#[derive(Debug)]
struct InMemoryIndex {
    /// Lot C `C2`: immutable dense snapshot of the id maps, as of the last
    /// [`InMemoryIndex::densify`]. Later writes live in `published_layers`.
    /// Read ids through [`InMemoryIndex::layered`] and its helpers, never
    /// `dense` directly.
    dense: Arc<DenseIdMaps>,
    /// Id layers of the published generations not folded into `dense` yet:
    /// oldest first, contiguous `[doc_base, doc_end)` ranges above it.
    published_layers: Vec<Arc<id_layers::IdLayer>>,
    /// How many of `published_layers` a scroll has pinned. They are not merged
    /// with later ones: the scroll would keep the replaced copy in memory.
    pinned_layers: std::sync::atomic::AtomicUsize,
    /// How many of them a fold in progress reads.
    fold_pin: fold_lane::FoldPin,
    /// What the open scrolls read.
    scroll_pins: fold_lane::ScrollPins,
    /// In the view of a scroll: keeps what it reads as it is.
    _scroll_pin: Option<Arc<fold_lane::ScrollPin>>,
    /// Every generation below this one is folded into `dense`.
    folded_below: u64,
    /// Moves with every change of `dense` and `published_layers`.
    id_maps_version: u64,
    /// Documents superseded or deleted by a published generation. Cleared by
    /// each commit, once the holes are encoded in the dense slots. Behind an
    /// `Arc` so scroll views snapshot it by COW (`Arc::make_mut` copies only
    /// when shared).
    dead: Arc<id_layers::DeadBits>,
    /// Ordinal of the next generation to publish.
    generation_ordinal: u64,
    /// Nombre de documents vivants, maintenu de façon incrementale (+1
    /// sur un insert frais, -1 sur un delete reussi, inchange sur un
    /// update) pour eviter un scan O(doc_count) a chaque `_count` /
    /// `document_count` (contrat deja documente sur
    /// [`AppState::document_count`] : "Avoids the O(N) clone…").
    live_count: u32,
    /// Read view of the writer's `_source` store, pinned at the last publish.
    source_store: SourceStore,
    next_doc_id: u32,
    /// Next sequence number after the published operations.
    published_next_seq_no: u64,
    writer: Arc<index_writer::IndexWriter>,
    committed_next_seq_no: u64,
    mapping: Arc<IndexMapping>,
    settings: Arc<Value>,
    index: Arc<DocumentIndex>,
    scroll_generation: Arc<crate::scroll::Generation>,
    /// Track A `wp-a-perf-followups.md` Lot 1.5: the `_refresh`
    /// handler drops the in-memory `PostingsBuilder` snapshot via
    /// `DocumentIndex::finalize_postings()` to recover the ~1 GiB
    /// it carries on long-text corpora (BEIR TREC-COVID 171 k
    /// observed). The next insert starts a private active segment.
    /// Any rebuild or append resets this flag.
    terms_finalized: bool,
    /// C1 fix (design doc `docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §C1) test/ops hook: per-index override of
    /// [`Self::maybe_densify_by_budget`]'s budget, independently of the
    /// process-wide `SURCH_DENSIFY_BUDGET_DOCS` env var — same
    /// `OnceLock`-cannot-flip-mid-run rationale as `DocumentIndex`'s
    /// `FlushBudgetOverride`/`MergeFaninOverride` (`surch_index::document_index`).
    densify_budget_override: DensifyBudgetOverride,
    /// CPU lot 6b test/ops hook: per-index override of the summed-df threshold
    /// above which a fuzzy token's expansions are unioned in a dense bitmap —
    /// same `OnceLock`-cannot-flip-mid-run rationale as the other overrides
    /// ([`Self::resolved_fuzzy_dense_postings`]).
    fuzzy_union_dense_postings_override: FuzzyDensePostingsOverride,
    /// MVP L6: bumped every time [`Self::densify`] actually rewrites
    /// `dense`, so a persist rewrites the id-maps file only when it changed.
    dense_epoch: u64,
    /// MVP L6: data-directory bookkeeping, `Some` once this index has been
    /// persisted (or reopened) under `SURCH_DATA_DIR`.
    persist: Option<IndexPersistState>,
    /// MVP L1c: JSON value kinds of every top-level scalar field across the
    /// indexed documents, so aggregations can prove per field that the
    /// index terms rebuild the values they would read from `_source`.
    value_kinds: Arc<doc_values::FieldValueKinds>,
}

/// See `InMemoryIndex`'s `densify_budget_override` field. `UseEnv` (the
/// `Default`) reads [`densify_budget_docs`] (the process-wide
/// `SURCH_DENSIFY_BUDGET_DOCS` `OnceLock`) — production default.
/// `Forced(_)` is set via [`AppState::set_densify_budget_docs_override`]
/// so a test can pin an exact budget (or force "no budget") on ONE index
/// instance, independently of the env var and of any other test in the
/// same process.
#[derive(Debug, Clone, Copy, Default)]
enum DensifyBudgetOverride {
    #[default]
    UseEnv,
    Forced(Option<u64>),
}

/// See `InMemoryIndex`'s `fuzzy_union_dense_postings_override`. `UseDefault`
/// (the `Default`) reads [`fuzzy_union::dense_union_threshold`] over the
/// index's addressable range — the `max_doc / 32` production threshold.
/// `Forced(_)` is set via [`AppState::set_fuzzy_union_dense_postings_override`]
/// so a test can pin the exact summed-df threshold on ONE index instance
/// (`0` = always dense, `u64::MAX` = never dense), independently of any other
/// test in the same process.
#[derive(Debug, Clone, Copy, Default)]
enum FuzzyDensePostingsOverride {
    #[default]
    UseDefault,
    Forced(u64),
}

/// Code default for the densify doc-count budget, applied when
/// `SURCH_DENSIFY_BUDGET_DOCS` is unset or unparseable so bounded
/// overlay memory no longer depends on the deployment env.
const DEFAULT_DENSIFY_BUDGET_DOCS: u64 = 1_000_000;

/// Pure env-value resolution for [`densify_budget_docs`]: unset, empty,
/// or unparseable yields [`DEFAULT_DENSIFY_BUDGET_DOCS`]; an explicit
/// `"0"` disables the budget (`None`, the reversibility flag); any
/// other value is used as-is.
fn densify_budget_docs_from(value: Option<&str>) -> Option<u64> {
    match value
        .map(str::trim)
        .and_then(|value| value.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(docs) => Some(docs),
        None => Some(DEFAULT_DENSIFY_BUDGET_DOCS),
    }
}

/// C1 fix: env-configured doc-count threshold for
/// [`InMemoryIndex::maybe_densify_by_budget`], read ONCE per process
/// (mirrors `surch_index::document_index::flush_budget_bytes`'s
/// established `OnceLock` pattern). Defaults to
/// [`DEFAULT_DENSIFY_BUDGET_DOCS`] when unset; an explicit `"0"`
/// disables the budget — the reversibility flag: with no budget, the
/// id-maps overlay (`forward_dirty`/`reverse_dirty`/`documents_dirty`/
/// `deleted_since_dense`) is only ever drained by an explicit `_refresh`
/// (`InMemoryIndex::densify`, called from `finalize_terms_for_refresh`),
/// exactly like before this feature existed — this flag ONLY controls
/// whether `_bulk` chunk boundaries ALSO proactively trigger a densify
/// mid-bulk.
///
/// Precision (independent review, design doc §C1 fix): this flag does
/// NOT gate which internal algorithm `InMemoryIndex::densify` picks —
/// that dispatch (`densify_append_only` vs `densify_full`) is decided
/// SOLELY by interference detection, in every call, flag or no flag. So
/// even with this budget disabled, a SECOND (and later) explicit `_refresh`
/// on an append-only sequence already takes the incremental path, not
/// just the historical from-scratch one — proven output-equivalent (not
/// literally the same code path) to what ran before this fix. What THIS
/// flag changes is purely the CADENCE: whether densify also runs
/// mid-bulk, before an explicit `_refresh` ever happens.
///
/// While a budget is active (the code default), every `_bulk` chunk boundary
/// (`InMemoryIndex::append_to_index`) ALSO checks the overlay's size and
/// drains it early via the incremental append-only fast path
/// (`InMemoryIndex::densify_append_only`) once it crosses the budget —
/// bounding the OVERLAY's peak to O(budget) instead of O(corpus). This is
/// what the design doc's §C1 diagnostic identified as the DOMINANT
/// transient of the 28,9M refresh OOM: with a single final `_refresh`
/// (the fair-ab bench's default), the overlay held the WHOLE corpus
/// (measured ~5+ GiB at 28,9M with the codebase's own
/// `index_state_memory_bytes` accounting formula), dwarfing the
/// old+new-`DenseIdMaps` double-detention (~2,4 GiB re-measured by
/// independent review, see `InMemoryIndex::densify`'s doc comment)
/// `densify_full` alone pays.
fn densify_budget_docs() -> Option<u64> {
    static BUDGET: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        densify_budget_docs_from(std::env::var("SURCH_DENSIFY_BUDGET_DOCS").ok().as_deref())
    })
}

#[cfg(test)]
mod densify_budget_tests {
    use super::{densify_budget_docs_from, DEFAULT_DENSIFY_BUDGET_DOCS};

    #[test]
    fn densify_budget_env_resolution_defaults_and_disables() {
        // Unset (and unparseable) yields the code default (1 M docs).
        assert_eq!(
            densify_budget_docs_from(None),
            Some(DEFAULT_DENSIFY_BUDGET_DOCS)
        );
        assert_eq!(DEFAULT_DENSIFY_BUDGET_DOCS, 1_000_000);
        assert_eq!(
            densify_budget_docs_from(Some("")),
            Some(DEFAULT_DENSIFY_BUDGET_DOCS)
        );
        assert_eq!(
            densify_budget_docs_from(Some("not-a-number")),
            Some(DEFAULT_DENSIFY_BUDGET_DOCS)
        );
        // An explicit `0` disables the budget.
        assert_eq!(densify_budget_docs_from(Some("0")), None);
        assert_eq!(densify_budget_docs_from(Some(" 0 ")), None);
        // An explicit value is used as-is.
        assert_eq!(densify_budget_docs_from(Some("42")), Some(42));
        assert_eq!(densify_budget_docs_from(Some("1000000")), Some(1_000_000));
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredDocument {
    pub index: String,
    pub id: String,
    /// Refcounted handle on the stored `_source`. Cloning a
    /// `StoredDocument` only bumps the [`Arc`] strong count instead
    /// of duplicating the underlying JSON tree, which is the main
    /// driver of the matchID INSEE RAM footprint (~1.3 M docs).
    /// Consumers that need a `&Value` get one via deref coercion.
    pub source: Arc<Value>,
}

/// Plan segments S2 (`docs/paper/design-segments-pic-borne-2026-07-05.md`):
/// the dense `doc_len` byte slice(s) backing [`FieldScoringStats::doc_len`].
/// `doc_id`s are GLOBAL but each sealed segment's own `doc_len_dense` is
/// indexed LOCALLY (`doc_id - doc_base`, see `surch_index`'s `Segment`
/// design note), so resolving a global `doc_id` needs to know which
/// segment it falls into. `Single` is the fast path used whenever there is
/// exactly one segment (forever true while the flush budget is disabled
/// with `SURCH_FLUSH_BUDGET_BYTES=0` — the S1 reversibility flag): it
/// borrows the SAME slice
/// `doc_len_dense` used to be, with NO extra allocation and NO
/// `partition_point` — bit-identical to before this enum existed.
/// `Segments` is the genuine multi-segment case (`Vec` allocated once per
/// query per field, bounded by segment count).
#[derive(Clone, Debug, PartialEq)]
enum DocLenDense<'a> {
    None,
    Single(&'a [u8]),
    /// `(doc_base, doc_len_dense)` pairs, ascending by `doc_base`.
    Segments(Vec<(u32, &'a [u8])>),
}

#[derive(Clone, Debug, PartialEq)]
pub struct FieldScoringStats<'a> {
    pub doc_count: u64,
    pub avg_doc_len: f64,
    pub norms_enabled: bool,
    /// See [`DocLenDense`]. Not `pub`: `Self::doc_len` is the only
    /// sanctioned way to read a doc's length (mirrors the pre-S2 API,
    /// which never exposed `doc_len_dense` for direct indexing either —
    /// grep-audited, every consumer already went through `.doc_len()`).
    doc_len_dense: DocLenDense<'a>,
    /// Precomputed smallest reconstructed `doc_len` (`0` = none),
    /// threaded from the index's incrementally-maintained
    /// `FieldLengthStats::min_doc_len` so the WAND upper bound no
    /// longer re-scans the dense slice per query. Already in the
    /// reconstructed-length domain (same as [`Self::doc_len`]).
    pub min_doc_len: u64,
}

impl<'a> FieldScoringStats<'a> {
    /// Lucene-quantized `doc_len` for the GLOBAL `doc_id`, or `None` when
    /// no length was recorded. Each byte is decoded via
    /// [`surch_index::decode_doc_len_byte`] — the encoding is the same one
    /// Lucene's `BM25Similarity` uses, so the reconstructed value is the
    /// value the scorer must consume (see
    /// `docs/paper/ndcg-trec-covid-rootcause-22.md`).
    pub fn doc_len(&self, doc_id: u32) -> Option<u64> {
        match &self.doc_len_dense {
            DocLenDense::None => None,
            DocLenDense::Single(dense) => dense
                .get(doc_id as usize)
                .copied()
                .filter(|&byte| byte > 0)
                .map(surch_index::decode_doc_len_byte),
            DocLenDense::Segments(segments) => {
                // `partition_point` over ascending `doc_base`: the owning
                // segment is the last one whose `doc_base <= doc_id`.
                let idx = segments.partition_point(|&(base, _)| base <= doc_id);
                if idx == 0 {
                    return None;
                }
                let (base, dense) = segments[idx - 1];
                let local = doc_id - base;
                dense
                    .get(local as usize)
                    .copied()
                    .filter(|&byte| byte > 0)
                    .map(surch_index::decode_doc_len_byte)
            }
        }
    }

    pub fn min_doc_len(&self) -> Option<u64> {
        (self.min_doc_len > 0).then_some(self.min_doc_len)
    }
}

/// Zero-copy borrowed term stats (optimisation #7). Borrows the postings +
/// block metas directly from the live term dictionary instead of copying
/// them into owned `Vec`s. The scoring hot path only reads them while the
/// single search read guard (optimisation #8) is held. `TermScoringView`
/// borrows the live `doc_ids` / `freqs` SoA slices (Lot C Phase 1 levier 5:
/// `surch_index::postings::PostingsList::doc_ids` / `::freqs`) and the
/// [`BlockMeta`] slice straight out of the in-memory term dictionary,
/// eliminating both per-token allocations.
///
/// Parity: the postings come from the `TermDictionary` in ascending
/// `doc_id` order with exactly one `(doc_id, freq)` pair per
/// `(doc_id, field, term)` triple (the `analyzed_terms` invariant in
/// `DocumentIndex::add_validated_document`). `doc_freq` equals
/// `doc_ids.len()` (one posting per doc).
#[derive(Clone, Copy, Debug)]
pub struct TermScoringView<'a> {
    pub doc_freq: u64,
    /// Borrowed `doc_id` channel, sorted ascending, one entry per doc.
    pub doc_ids: &'a [u32],
    /// Borrowed `freq` channel, index-aligned with `doc_ids` (posting `i`
    /// is `(doc_ids[i], freqs[i])`).
    pub freqs: &'a [u32],
    /// Borrowed per-block stats aligned with `doc_ids.chunks(BLOCK_SIZE)`.
    pub block_metas: &'a [BlockMeta],
}

impl<'a> TermScoringView<'a> {
    /// Empty view (term absent / field unknown). `doc_freq == 0` so the
    /// scorer skips it.
    pub fn empty() -> Self {
        Self {
            doc_freq: 0,
            doc_ids: &[],
            freqs: &[],
            block_metas: &[],
        }
    }

    /// Term frequency for `doc_id`, or 0 when the doc is absent. Binary
    /// search over the ascending-`doc_id` channel, widening the stored
    /// `u32` freq to `u64`.
    pub fn term_freq(&self, doc_id: u32) -> u64 {
        self.doc_ids
            .binary_search(&doc_id)
            .ok()
            .map(|idx| u64::from(self.freqs[idx]))
            .unwrap_or(0)
    }

    /// Greatest term frequency across the postings (widened to `u64`).
    pub fn max_term_freq(&self) -> u64 {
        self.freqs
            .iter()
            .map(|&freq| u64::from(freq))
            .max()
            .unwrap_or(0)
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct IndexMetadata {
    pub aliases: BTreeMap<String, Value>,
    pub mapping: Value,
    pub settings: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredComponentTemplate {
    pub component_template: Value,
    pub mapping: IndexMapping,
    pub settings: Value,
    pub aliases: BTreeMap<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct StoredIndexTemplate {
    pub index_template: Value,
    pub index_patterns: Vec<String>,
    pub composed_of: Vec<String>,
    pub mapping: IndexMapping,
    pub settings: Value,
    pub aliases: BTreeMap<String, Value>,
    pub priority: i64,
}

impl Default for InMemoryIndex {
    fn default() -> Self {
        Self::from_parts(SourceStore::default(), WriteHistory::default(), 0)
    }
}

impl InMemoryIndex {
    fn new(mapping: IndexMapping, settings: Value) -> Self {
        let index = Self {
            mapping: mapping.into(),
            settings: settings.into(),
            ..Self::default()
        };
        index.follow_refresh_settings();
        index
    }

    /// An index whose writer owns `source` and `history`, with nothing
    /// pending; every other field at its default.
    fn from_parts(source: SourceStore, history: WriteHistory, live_count: u32) -> Self {
        let index = Arc::<DocumentIndex>::default();
        Self {
            dense: Arc::default(),
            published_layers: Vec::new(),
            pinned_layers: std::sync::atomic::AtomicUsize::new(0),
            fold_pin: Default::default(),
            scroll_pins: Default::default(),
            _scroll_pin: None,
            folded_below: 0,
            id_maps_version: 0,
            dead: Arc::default(),
            generation_ordinal: 0,
            live_count,
            source_store: source.pin(),
            next_doc_id: 0,
            published_next_seq_no: history.next_seq_no,
            writer: Arc::new(index_writer::IndexWriter::new(
                source,
                history,
                live_count,
                index.generation_flush_budget_bytes(),
            )),
            committed_next_seq_no: 0,
            mapping: Arc::default(),
            settings: Arc::default(),
            index,
            scroll_generation: Arc::default(),
            terms_finalized: false,
            densify_budget_override: DensifyBudgetOverride::default(),
            fuzzy_union_dense_postings_override: FuzzyDensePostingsOverride::default(),
            dense_epoch: 0,
            persist: None,
            value_kinds: Arc::default(),
        }
    }

    /// The lookup over the dense base, the published layers and the `dead`
    /// bits: the resolution path of every reader of the published view. Never
    /// read `dense` directly.
    fn layered(&self) -> id_layers::LayeredIdMap<'_> {
        id_layers::LayeredIdMap {
            dense: &self.dense,
            layers: &self.published_layers,
            current: None,
            dead: &self.dead,
        }
    }

    /// Revision of a live document of the published view.
    fn published_revision(&self, doc_id: u32) -> DocumentRevision {
        let layers = self.published_layers.iter().rev();
        layers
            .filter_map(|layer| layer.revision(doc_id))
            .next()
            .unwrap_or_else(|| self.writer.history().revision(doc_id))
    }

    /// Operations sequenced and not published yet.
    fn pending_ops(&self) -> u64 {
        self.writer
            .next_seq_no()
            .saturating_sub(self.published_next_seq_no)
    }

    /// Whether every sequenced operation is published.
    fn generation_is_empty(&self) -> bool {
        self.pending_ops() == 0
    }

    /// Published public id of `doc_id`; `None` for a dead document.
    fn uid_for_doc_id(&self, doc_id: u32) -> Option<std::borrow::Cow<'_, str>> {
        let layered = self.layered();
        layered.uid_for_doc_id(doc_id)
    }

    /// Published `_source` handle of `doc_id`, returned by value: the dense
    /// base unpacks it, a layer clones a few scalars.
    fn blob_for_doc_id(&self, doc_id: u32) -> Option<SourceBlob> {
        self.layered().blob_for_doc_id(doc_id)
    }

    /// Lot C `C2` : `doc_id`s vivants en ordre ascendant (`0..next_doc_id`,
    /// trous sautes). C'est l'ordre d'INSERTION (le seul ordre naturel
    /// qu'un `doc_id` dense supporte), PAS l'ancien ordre lexicographique
    /// sur l'uid public que la `BTreeMap<Arc<str>, _>` produisait — voir
    /// le changement de contrat documente sur `AppState::documents`/
    /// `AppState::documents_paginated`.
    fn live_doc_ids(&self) -> impl Iterator<Item = u32> + '_ {
        (0..self.next_doc_id).filter(move |&doc_id| self.is_live_document(doc_id))
    }

    /// MVP L1c: whether `doc_id` is a document the hydrating readers
    /// (`AppState::documents`, `documents_with_internal_ids`) return: a
    /// live public id AND a stored `_source`.
    /// Review P0: no read of the id maps (same layers and priorities as
    /// `uid_for_doc_id` and `blob_for_doc_id`).
    fn is_live_document(&self, doc_id: u32) -> bool {
        self.layered().is_live_document(doc_id)
    }

    fn mapping_value(&self) -> Value {
        self.mapping.as_value()
    }

    fn settings_value(&self) -> Value {
        (*self.settings).clone()
    }

    fn scroll_allocations(&self, measure: bool) -> Vec<(usize, u64)> {
        let mut parts = self.index.scroll_allocations(measure);
        for chunk in self
            .dense
            .frozen
            .iter()
            .chain(std::iter::once(&self.dense.tail))
        {
            let bytes = chunk.documents.capacity() * 8
                + chunk.reverse_offsets.capacity() * 4
                + chunk.reverse_uids.capacity();
            parts.push((Arc::as_ptr(chunk) as usize, bytes as u64));
        }
        parts.extend(self.dense.forward.allocations());
        let disk = self.dense.disk.as_ref().map_or(0, |d| {
            d.forward_at.map_or(0, |(_, len)| len)
                + (d.uid_present.capacity() + d.slot_present.capacity()) as u64 * 8
        });
        parts.push((Arc::as_ptr(&self.dense) as usize, disk));
        for chunk in &self.source_store.blocks.chunks {
            parts.push((Arc::as_ptr(chunk) as usize, chunk.capacity() as u64 * 8));
        }
        parts.push((
            Arc::as_ptr(&self.mapping) as usize,
            if measure {
                surch_index::memory::approximate_value_bytes(&self.mapping_value())
            } else {
                0
            },
        ));
        parts.push((
            Arc::as_ptr(&self.settings) as usize,
            if measure {
                surch_index::memory::approximate_value_bytes(&self.settings)
            } else {
                0
            },
        ));
        // Lot M2: published id layers + dead bits ride along with the
        // pinned view (shared `Arc`s; the writer copies on write).
        for layer in &self.published_layers {
            let bytes = (layer.forward.len() * 64
                + layer.reverse.len() * 24
                + layer.documents.len() * 24) as u64;
            parts.push((Arc::as_ptr(layer) as usize, bytes));
        }
        parts.push((
            Arc::as_ptr(&self.dead) as usize,
            (self.dead.word_count() * 8) as u64,
        ));
        parts
    }

    fn scroll_view(&self, index: Arc<DocumentIndex>) -> Self {
        let source = self.source_store.pin();
        self.pinned_layers.fetch_max(
            self.published_layers.len(),
            std::sync::atomic::Ordering::Relaxed,
        );
        Self {
            dense: self.dense.clone(),
            published_layers: self.published_layers.clone(),
            pinned_layers: std::sync::atomic::AtomicUsize::new(0),
            fold_pin: Default::default(),
            scroll_pins: Default::default(),
            _scroll_pin: Some(self.scroll_pins.pin(self)),
            folded_below: self.folded_below,
            id_maps_version: self.id_maps_version,
            dead: self.dead.clone(),
            generation_ordinal: self.generation_ordinal,
            live_count: self.live_count,
            next_doc_id: self.next_doc_id,
            published_next_seq_no: 0,
            // A writer of its own, that never writes: the view must not see
            // the writes of the live index as pending ones.
            writer: Arc::new(index_writer::IndexWriter::new(
                source.pin(),
                WriteHistory::default(),
                self.live_count,
                None,
            )),
            source_store: source,
            mapping: self.mapping.clone(),
            settings: self.settings.clone(),
            index,
            scroll_generation: self.scroll_generation.clone(),
            terms_finalized: true,
            fuzzy_union_dense_postings_override: self.fuzzy_union_dense_postings_override,
            value_kinds: self.value_kinds.clone(),
            committed_next_seq_no: 0,
            dense_epoch: self.dense_epoch,
            densify_budget_override: Default::default(),
            persist: None,
        }
    }

    fn rebuild_index(&mut self) {
        // Exclusive rebuild (mapping change): publish what is pending, so
        // that no sequenced operation is lost, collect every live source,
        // then reseal the whole corpus as one mono-segment generation in the
        // cleared published index. A scroll pinning the old `Arc` keeps its
        // view untouched. Merge failures here are deferred compactions (the
        // segments are discarded by `clear()` anyway); `MergeRetry` stays
        // armed fail-closed for persist.
        let rebuild_started = Instant::now();
        let _ = self.publish_pending();
        let _ = self.densify();
        self.scroll_generation = Arc::default();
        let next_doc_id = self.next_doc_id;
        let mut documents: Vec<(u32, Vec<(String, String)>)> = Vec::new();
        // MVP L1c: a full rebuild re-records the value kinds from scratch
        // (deleted / overwritten documents no longer count).
        let tracker = doc_values::KindTracker::new(&self.mapping);
        let mut value_kinds = doc_values::FieldValueKinds::default();
        for doc_id in 0..next_doc_id {
            let Some(blob) = self.blob_for_doc_id(doc_id) else {
                continue;
            };
            let parsed = parse_source_blob(&blob, &self.source_store);
            if !tracker.is_empty() {
                value_kinds.merge(&tracker, &tracker.classify(&parsed));
            }
            documents.push((doc_id, indexed_fields_for_document(&parsed, &self.mapping)));
        }
        drop(tracker);
        self.value_kinds = value_kinds.into();

        Arc::make_mut(&mut self.index).clear();
        if next_doc_id > 0 {
            let mut slot = surch_index::document_index::generation::SlotBuilder::new();
            let mut analyzed: Vec<(u32, surch_index::document_index::AnalyzedDocument)> =
                Vec::new();
            let flush_chunk = |slot: &mut surch_index::document_index::generation::SlotBuilder,
                               analyzed: &mut Vec<(
                u32,
                surch_index::document_index::AnalyzedDocument,
            )>| {
                if analyzed.is_empty() {
                    return;
                }
                let base = analyzed.first().expect("non-empty chunk").0;
                let count = analyzed.last().expect("non-empty chunk").0 - base + 1;
                if let Err(error) = slot.insert_batch(base, count, std::mem::take(analyzed)) {
                    tracing::warn!(%error, "rebuild insert refused documents; they stay retrievable but unindexed");
                    metrics::counter!("surch_unindexed_docs_total")
                        .increment(error.rejected.len() as u64);
                }
            };
            for (doc_id, fields) in documents {
                match surch_index::document_index::analyze_document(&fields, &self.mapping) {
                    Ok(document) => analyzed.push((doc_id, document)),
                    Err(error) => {
                        tracing::warn!(doc_id, %error, "rebuild analysis failed; document stays retrievable but unindexed");
                        metrics::counter!("surch_unindexed_docs_total").increment(1);
                    }
                }
                if analyzed.len() == 4096 {
                    flush_chunk(&mut slot, &mut analyzed);
                }
            }
            flush_chunk(&mut slot, &mut analyzed);
            let (disk_enabled, p2_integrity_max_bytes) = self.index.generation_seal_params();
            if let Some(sealed) = surch_index::document_index::generation::seal_generation(
                surch_index::document_index::generation::FrozenGeneration {
                    slots: vec![slot],
                    doc_base: 0,
                    doc_end: next_doc_id,
                    intra_tombstones: Vec::new(),
                    disk_enabled,
                    p2_integrity_max_bytes,
                },
            ) {
                let writer = Arc::make_mut(&mut self.index);
                writer.install_sealed_segment(&sealed);
                writer.push_empty_active_segment(next_doc_id);
            }
        }
        self.terms_finalized = false;
        REBUILD_INDEX_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        REBUILD_INDEX_NS.fetch_add(
            rebuild_started.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
    }

    /// Strict streaming rebuild for the legacy-segment migration at reopen.
    /// Streams live `_source` documents in bounded `doc_id` chunks using the
    /// configured migration flush budget (`SURCH_MIGRATION_FLUSH_BUDGET_BYTES`,
    /// default 64 MiB) and drains bounded tiered merges
    /// (`SURCH_MIGRATION_MERGE_MAX_DOCS`, default 3 500 000 docs, capped by
    /// `SURCH_MERGE_MAX_DOCS` when lower).
    fn migrate_legacy_segments(&mut self) -> Result<MigrationStats, PersistError> {
        let budget = migration_flush_budget_bytes(self.index.generation_flush_budget_bytes());
        let merge_max_docs = migration_merge_max_docs(global_merge_max_docs_from_env());
        self.migrate_legacy_segments_with_config(budget, merge_max_docs)
    }

    /// Strict streaming rebuild by contiguous `doc_id` chunks bounded by
    /// `flush_budget_bytes` on [`SlotBuilder::memory_bytes`] and bounded
    /// tiered merges capped at `merge_max_docs` documents per merged segment.
    /// Unlike [`Self::rebuild_index`] (the tolerant mapping-change path), this
    /// one is fail-closed and RAM-bounded: previously decoded legacy segments
    /// are released before the scan, every chunk `[chunk_base, chunk_end)`
    /// seals and spills `.pst`/`.sub` immediately when `disk_enabled` is set,
    /// eligible sealed runs are merged inline via `merge_lane` primitives, and
    /// any analysis, insertion, merge, or live-count mismatch aborts with an
    /// error so the caller refuses the open before committing a new `MANIFEST`.
    fn migrate_legacy_segments_with_config(
        &mut self,
        flush_budget_bytes: u64,
        merge_max_docs: u64,
    ) -> Result<MigrationStats, PersistError> {
        let started = Instant::now();
        let dir = self
            .persist
            .as_ref()
            .map_or_else(std::path::PathBuf::new, |state| state.dir.clone());
        let corrupt = |reason: String| PersistError::corrupt(dir.clone(), reason);
        let (disk_enabled, _) = self.index.generation_seal_params();
        if self.live_count > DEFAULT_INTEGER_MIGRATION_LIMIT && !disk_enabled {
            return Err(corrupt(format!(
                "legacy migration of {} live documents requires SURCH_POSTINGS_DISK=1; \
                 refusing RAM-only migration above {DEFAULT_INTEGER_MIGRATION_LIMIT} documents",
                self.live_count
            )));
        }

        let budget = flush_budget_bytes.max(1);
        let merge_max_docs = merge_max_docs.max(1);
        let batch_cap = (budget / 2048).clamp(1, 4096) as usize;
        let next_doc_id = self.next_doc_id;
        let post_merge_fanin = global_merge_fanin_from_env();
        let post_merge_max_docs = global_merge_max_docs_from_env();
        let post_merge_floor_docs = global_merge_floor_docs_from_env();

        let mut target = DocumentIndex::new();
        target.set_postings_disk_enabled(disk_enabled);
        target.set_merge_fanin_override(DEFAULT_MIGRATION_MERGE_FANIN);
        target.set_merge_max_docs_override(Some(merge_max_docs));
        if merge_max_docs < post_merge_floor_docs {
            target.set_merge_floor_docs_override(merge_max_docs);
        }
        // Drop any old segment tables before streaming chunks so peak RAM
        // never holds both generations simultaneously.
        self.scroll_generation = Arc::default();
        self.index = Arc::new(DocumentIndex::new());

        // Same value-kinds re-recording as `rebuild_index`, computed off to
        // the side and only published with the new v3 segments.
        let tracker = doc_values::KindTracker::new(&self.mapping);
        let mut value_kinds = doc_values::FieldValueKinds::default();
        let mut slot = surch_index::document_index::generation::SlotBuilder::new();
        let mut analyzed: Vec<(u32, surch_index::document_index::AnalyzedDocument)> =
            Vec::with_capacity(batch_cap);
        let mut chunk_base: u32 = 0;
        let mut batch_base: u32 = 0;
        let mut inserted = 0usize;
        let mut chunks_sealed = 0usize;
        let mut merges_completed = 0usize;
        let mut max_slot_bytes = 0u64;

        fn flush_batch(
            slot: &mut surch_index::document_index::generation::SlotBuilder,
            analyzed: &mut Vec<(u32, surch_index::document_index::AnalyzedDocument)>,
            batch_base: &mut u32,
            dir: &std::path::Path,
        ) -> Result<usize, PersistError> {
            if analyzed.is_empty() {
                return Ok(0);
            }
            let base = *batch_base;
            let end = analyzed.last().expect("non-empty chunk").0 + 1;
            let count = end - base;
            let docs_in_batch = analyzed.len();
            slot.insert_batch(base, count, std::mem::take(analyzed))
                .map_err(|error| {
                    PersistError::corrupt(
                        dir,
                        format!(
                            "legacy migration batch at doc {base} was refused: {error}; \
                             refusing to open a partially rebuilt index"
                        ),
                    )
                })?;
            *batch_base = end;
            Ok(docs_in_batch)
        }

        fn drain_migration_merges(
            target: &mut DocumentIndex,
            dir: &std::path::Path,
        ) -> Result<usize, PersistError> {
            let never = std::sync::atomic::AtomicBool::new(false);
            let mut merges = 0usize;
            while let Some(plan) = target
                .plan_merge(surch_index::document_index::merge_lane::MergeScope::All)
                .map_err(|error| {
                    PersistError::corrupt(
                        dir,
                        format!(
                            "legacy migration segment merge planning failed: {error}; \
                             refusing to open a partially rebuilt index"
                        ),
                    )
                })?
            {
                let range = plan.doc_range();
                let merged = plan.build(&never).map_err(|error| {
                    PersistError::corrupt(
                        dir,
                        format!(
                            "legacy migration segment merge [{}, {}) failed: {error}; \
                             refusing to open a partially rebuilt index",
                            range.start, range.end
                        ),
                    )
                })?;
                let replaced = target.install_merge(plan, merged).ok_or_else(|| {
                    PersistError::corrupt(
                        dir,
                        format!(
                            "legacy migration segment merge [{}, {}) could not be installed; \
                             refusing to open a partially rebuilt index",
                            range.start, range.end
                        ),
                    )
                })?;
                // Drop replaced sealed inputs immediately so their spill files
                // and resident FSTs are freed before the next merge or chunk.
                drop(replaced);
                merges += 1;
            }
            Ok(merges)
        }

        fn seal_chunk(
            target: &mut DocumentIndex,
            slot: surch_index::document_index::generation::SlotBuilder,
            doc_base: u32,
            doc_end: u32,
            dir: &std::path::Path,
        ) -> Result<usize, PersistError> {
            if doc_end <= doc_base {
                return Ok(0);
            }
            let (disk_enabled, p2_integrity_max_bytes) = target.generation_seal_params();
            let sealed = surch_index::document_index::generation::seal_generation(
                surch_index::document_index::generation::FrozenGeneration {
                    slots: vec![slot],
                    doc_base,
                    doc_end,
                    intra_tombstones: Vec::new(),
                    disk_enabled,
                    p2_integrity_max_bytes,
                },
            )
            .ok_or_else(|| {
                PersistError::corrupt(
                    dir,
                    format!(
                        "legacy migration chunk [{doc_base}, {doc_end}) sealed to nothing; \
                         refusing to open a partially rebuilt index"
                    ),
                )
            })?;
            let mut join = target.plan_prefix_join(&sealed, 0);
            join.build(&sealed);
            target.install_joined_segment(&sealed, join);
            target.push_empty_active_segment(sealed.doc_end());
            let never = std::sync::atomic::AtomicBool::new(false);
            while let Some(plan) = target.plan_prefix_merge() {
                if let Some(merged) = plan.build(&never) {
                    target.install_prefix_merge(&plan, merged);
                }
            }
            drain_migration_merges(target, dir)
        }

        for doc_id in 0..next_doc_id {
            let Some(blob) = self.blob_for_doc_id(doc_id) else {
                continue;
            };
            let parsed = parse_source_blob(&blob, &self.source_store);
            if !tracker.is_empty() {
                value_kinds.merge(&tracker, &tracker.classify(&parsed));
            }
            let fields = indexed_fields_for_document(&parsed, &self.mapping);
            let document = surch_index::document_index::analyze_document(&fields, &self.mapping)
                .map_err(|error| {
                    corrupt(format!(
                        "legacy migration cannot analyse document {doc_id}: {error}; \
                         refusing to open a partially rebuilt index"
                    ))
                })?;
            analyzed.push((doc_id, document));
            if analyzed.len() >= batch_cap {
                inserted += flush_batch(&mut slot, &mut analyzed, &mut batch_base, &dir)?;
                let slot_bytes = slot.memory_bytes();
                max_slot_bytes = max_slot_bytes.max(slot_bytes);
                if slot_bytes >= budget {
                    let chunk_end = doc_id + 1;
                    let taken = std::mem::take(&mut slot);
                    merges_completed +=
                        seal_chunk(&mut target, taken, chunk_base, chunk_end, &dir)?;
                    chunks_sealed += 1;
                    chunk_base = chunk_end;
                    batch_base = chunk_end;
                    tracing::info!(
                        target: "surch_api",
                        dir = %dir.display(),
                        doc_id = chunk_end,
                        next_doc_id,
                        chunks_sealed,
                        merges_completed,
                        segments = target.segment_count(),
                        reindexed = inserted,
                        slot_bytes,
                        elapsed_ms = started.elapsed().as_millis() as u64,
                        p2_fallback_fields = target.postings_p2_integrity_metrics().fallback_fields,
                        "migrating legacy index chunk sealed"
                    );
                }
            }
        }
        drop(tracker);
        inserted += flush_batch(&mut slot, &mut analyzed, &mut batch_base, &dir)?;
        max_slot_bytes = max_slot_bytes.max(slot.memory_bytes());
        // The count actually reindexed, checked before anything is
        // swapped in: a silently skipped live document (missing
        // `_source` slot) refuses here, with the on-disk generation
        // untouched.
        if inserted != self.live_count as usize {
            return Err(corrupt(format!(
                "legacy migration reindexed {inserted} document(s) but the loaded \
                 live count is {}; refusing to open a partially rebuilt index",
                self.live_count
            )));
        }
        if chunk_base < next_doc_id {
            merges_completed += seal_chunk(&mut target, slot, chunk_base, next_doc_id, &dir)?;
            chunks_sealed += 1;
        }
        // Final bounded compaction pass: with `fanin = 8` and `SIZE_RATIO = 10`,
        // Tier-1 segments can grow past `merge_max_docs / 8` and stop merging
        // during the scan. Lowering the fan-in threshold to 2 while keeping the
        // same `merge_max_docs` cap compacts eligible runs (including trailing
        // segments) without ever exceeding the transient doc cap.
        target.set_merge_fanin_override(2);
        merges_completed += drain_migration_merges(&mut target, &dir)?;
        // Restore ambient runtime merge settings before exposing `target` to
        // live writes (e.g. after startup auto-migration).
        target.set_merge_fanin_override(post_merge_fanin);
        target.set_merge_max_docs_override(post_merge_max_docs);
        if merge_max_docs < post_merge_floor_docs {
            target.set_merge_floor_docs_override(post_merge_floor_docs);
        }
        self.index = Arc::new(target);
        self.value_kinds = value_kinds.into();
        self.terms_finalized = false;
        REBUILD_INDEX_CALLS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        REBUILD_INDEX_NS.fetch_add(
            started.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        Ok(MigrationStats {
            reindexed: inserted,
            chunks_sealed,
            merges_completed,
            max_slot_bytes,
        })
    }

    /// Install a sealed generation: its segment, its id and prefix layers (each
    /// joined to the small ones before it, unless those are gone), the deaths
    /// it caused in older segments, and the counters it leaves. The new version
    /// of a document and the death of its predecessor become searchable in this
    /// one section. The merges and folds it makes due are left to the caller.
    fn install_generation(
        &mut self,
        sealed: index_writer::SealedWrites,
        layers: &index_writer::LayerJoin,
        prefixes: PrefixJoin,
    ) {
        let started = Instant::now();
        let index_writer::SealedWrites {
            layer: own_layer,
            deaths,
            segment,
            value_kinds,
            next_seq_no,
            live_count,
            ..
        } = sealed;
        if let Some(segment) = segment {
            let index = Arc::make_mut(&mut self.index);
            index.seal_trailing_segment_doc_count();
            index.install_joined_segment(&segment, prefixes);
            index.push_empty_active_segment(own_layer.doc_end);
        }
        // Its own dead documents are dead in its segment already.
        let older = deaths.partition_point(|&target| target < own_layer.doc_base);
        if older > 0 {
            Arc::make_mut(&mut self.index).tombstone_docs_mode(
                &deaths[..older],
                surch_index::document_index::generation::TombstoneMode::Published,
            );
        }
        if !deaths.is_empty() {
            Arc::make_mut(&mut self.dead).extend_from_slice(&deaths);
        }
        let kept = self.published_layers.len();
        let kept = kept.checked_sub(layers.replaced.len()).filter(|&kept| {
            let last = self.published_layers[kept..].iter();
            last.zip(&layers.replaced)
                .all(|(last, replaced)| Arc::ptr_eq(last, replaced))
        });
        if let Some(kept) = kept {
            self.published_layers.truncate(kept);
            self.published_layers.push(Arc::clone(&layers.joined));
            let pinned = self.pinned_layers.get_mut();
            *pinned = (*pinned).min(kept);
        } else {
            self.published_layers.push(Arc::clone(&own_layer));
        }
        self.id_maps_version += 1;
        if !self.value_kinds.includes(&value_kinds) {
            Arc::make_mut(&mut self.value_kinds).union(&value_kinds);
        }
        self.source_store = self.writer.source().pin();
        self.next_doc_id = own_layer.doc_end;
        self.live_count = live_count;
        self.published_next_seq_no = next_seq_no;
        self.generation_ordinal = own_layer.generation + 1;
        self.scroll_generation = Arc::default();
        self.terms_finalized = false;
        self.index.note_generation_sealed(started.elapsed());
    }

    /// Run the merge policy on this thread, for the caller that owns the
    /// index. A failure arms `MergeRetry`, fail-closed at persist; the
    /// published state stays consistent either way.
    fn merge_in_place(&mut self) -> Result<(), RefreshError> {
        let index = Arc::make_mut(&mut self.index);
        if let Some(plan) = index.plan_prefix_merge() {
            let merged = plan.build(&std::sync::atomic::AtomicBool::new(false));
            index.install_prefix_merge(&plan, merged.expect("never cancelled"));
        }
        Ok(index.merge_on_publish()?)
    }

    /// What the sequencer needs of the published id maps.
    fn id_base(&self) -> index_writer::IdBase {
        index_writer::IdBase {
            forward: self.dense.forward.clone(),
            folded_below: self.folded_below,
            layers: self.published_layers.clone(),
            version: self.id_maps_version,
        }
    }

    /// `_source` handle of a document of the dense base.
    fn dense_blob(&self, doc_id: u32) -> Option<SourceBlob> {
        (doc_id < self.dense.doc_count())
            .then(|| self.dense.blob(doc_id))
            .flatten()
    }

    /// C1 fix (design doc §C1): resolve this index's densify budget,
    /// honoring the `densify_budget_override` field when forced (test/ops
    /// hook, see [`AppState::set_densify_budget_docs_override`]) or
    /// falling back to the process-wide [`densify_budget_docs`] env var.
    fn resolved_densify_budget_docs(&self) -> Option<u64> {
        match self.densify_budget_override {
            DensifyBudgetOverride::UseEnv => densify_budget_docs(),
            DensifyBudgetOverride::Forced(budget) => budget,
        }
    }

    /// Track A `wp-a-perf-followups.md` Lot 1.5: free the in-memory
    /// `PostingsBuilder` snapshot once the index is declared
    /// read-mostly via `POST /:index/_refresh`. Fresh inserts then
    /// use a new active segment beside the sealed generation.
    ///
    /// Lot 1.6: any writes that landed between the previous refresh
    /// and this one are still pending in `postings_builder` — they
    /// have not been folded into `terms` yet because the bulk path
    /// defers the FST rebuild. We materialize once here so the
    /// caller's post-refresh searches see every previously-bulked
    /// doc, then drop the builder.
    fn finalize_terms_for_refresh(&mut self) -> Result<(), RefreshError> {
        self.publish_pending()?;
        if self.terms_finalized {
            // Invariant: `terms_finalized == true` only happens right
            // after this method ran (every sequencing path resets it to
            // `false`), so nothing is pending here.
            debug_assert!(
                self.published_layers.is_empty(),
                "terms_finalized=true but id layers are non-empty — \
                 a write path bypassed the terms_finalized reset"
            );
            return Ok(());
        }
        // Fold every published id layer into the dense base. A commit did it
        // before it locked the store: only the dead slots are left. The
        // published index is clean throughout: there is no builder left to
        // materialize or drop.
        self.densify()?;
        // Merges ran before the store was locked. A faulted sealed segment
        // fails the refresh here — fail-closed — instead of being linked
        // into a manifest at persist.
        if let Some(error) = self.index.merge_failure() {
            return Err(error.clone().into());
        }
        self.scroll_generation = Arc::default();
        self.terms_finalized = true;
        // P1 mmap M1 + Option B se neutralisent : Option B compressait
        // OnDisk -> Compressed(Arc<[u8]>) en RAM, ce qui rapatriait les
        // bytes que P1 avait sorti sur disque. On ne compacte plus.
        // Gain attendu : −stored_fields_bytes sur la gauge. Le segment
        // `source.dat` conserve les bytes (pread O(1) sur la lecture).
        // Voir docs/paper/persistence-iceberg-architecture.md.
        Ok(())
    }

    /// Fold every published layer and write the deaths in the dense slots, on
    /// this thread: what a commit does under the store lock, once the lanes
    /// left it next to nothing ([`fold_lane`]), and what the caller that owns
    /// an index does. A failed fold leaves the maps as they were.
    fn densify(&mut self) -> Result<(), RefreshError> {
        let started = Instant::now();
        let result = self.try_densify();
        PUBLISH_DENSIFIES.record(started.elapsed());
        result.inspect_err(|error| {
            metrics::counter!("surch_merge_aborted_total", "reason" => "id_maps").increment(1);
            tracing::error!(%error, "id map merge aborted, retaining previous maps");
        })
    }

    fn try_densify(&mut self) -> Result<(), RefreshError> {
        // D1 : scelle le bloc `_source` en cours a chaque densify. Sans
        // cet appel, un index de petite taille (< 16 Kio de `_source`)
        // n'ecrirait JAMAIS rien dans `source.dat` et les jauges disque
        // (`surch_index_disk_segment_bytes`) resteraient a 0 alors que les
        // documents existent. Idempotent et O(bloc courant) : sans effet
        // quand le tampon est vide, donc pose AVANT le retour anticipe.
        self.writer.flush_pending_source()?;
        if self.published_layers.is_empty() && self.dead.is_empty() {
            return Ok(());
        }
        // Memory lot M4: folds need heap tables (normally there before the
        // write lock, see `AppState::bring_id_maps_to_heap`).
        Arc::make_mut(&mut self.dense).materialize()?;
        self.fold_in_place()?;
        self.empty_dead_slots();
        Ok(())
    }

    /// Every layer is folded: the slots of the dense maps can say alone what is
    /// dead.
    fn empty_dead_slots(&mut self) {
        if !self.dead.is_empty() {
            Arc::make_mut(&mut self.dense).empty_dead_slots(&self.dead);
            self.dense_epoch += 1;
            self.dead = Arc::default();
        }
    }

    fn set_mapping(&mut self, mapping: IndexMapping) {
        self.mapping = mapping.into();
        self.rebuild_index();
    }

    fn term_hits(&self, field: &str, value: &str) -> Vec<String> {
        let Some(token) = accepted_term_token(field, value, &self.mapping) else {
            return Vec::new();
        };

        // Lot C `C1b` sous-pas 2: disk-backed path — `self.index.postings`
        // reads the RAM `doc_ids_flat` channel, intentionally empty when
        // the disk flag is on (see `FieldPostings`'s doc comment); decode
        // the term from the disk segment instead. `term_hits` is not a
        // hot conjunction path (it collects into an owned `Vec<String>`
        // regardless), so a full-term decode here is the design's
        // sanctioned "correct first" fallback, not a block-addressing gap.
        if self.index.postings_disk_backed() {
            return self
                .index
                .decode_from_segment(field, &token)
                .map(|(doc_ids, _freqs)| doc_ids)
                .unwrap_or_default()
                .into_iter()
                .filter_map(|doc_id| {
                    self.uid_for_doc_id(doc_id)
                        .map(std::borrow::Cow::into_owned)
                })
                .collect();
        }

        self.index
            .postings(field, &token)
            .into_iter()
            .flat_map(|postings| postings.map(|posting| posting.doc_id))
            // Lot C `C2`: `uid_for_doc_id` fuses the dense snapshot and the
            // dirty overlay; `term_hits` keeps its public `Vec<String>`
            // contract, so the public id is materialised here (bounded by
            // the matched-doc set, not the full corpus).
            .filter_map(|doc_id| {
                self.uid_for_doc_id(doc_id)
                    .map(std::borrow::Cow::into_owned)
            })
            .collect()
    }

    fn count_term_hits(&self, field: &str, value: &str) -> usize {
        self.term_hits(field, value).len()
    }

    /// Optimisation #10 (beat-ES): internal `u32` doc-ids for a term, WITHOUT
    /// the per-doc public-`_id` `String` clone `term_hits` pays. Candidate
    /// resolution intersects these dense ints; public ids are resolved only for
    /// the final top-K window. Same doc set as `term_hits` (parity-safe).
    fn term_hits_internal(&self, field: &str, value: &str) -> Vec<u32> {
        let Some(token) = accepted_term_token(field, value, &self.mapping) else {
            return Vec::new();
        };
        // Lot C `C1b` sous-pas 2: see `term_hits`'s disk branch above —
        // same rationale, this method already returns owned `Vec<u32>`.
        if self.index.postings_disk_backed() {
            return self
                .index
                .decode_from_segment(field, &token)
                .map(|(doc_ids, _freqs)| doc_ids)
                .unwrap_or_default();
        }
        self.index
            .postings(field, &token)
            .into_iter()
            .flat_map(|postings| postings.map(|posting| posting.doc_id))
            .collect()
    }

    /// Checked form of [`Self::term_hits_internal`] for paths that
    /// declare their result exact (exact count / candidate
    /// intersections, PR #29 review #13.92 P0-1): a failed postings read
    /// is [`PostingsReadError`], never the empty set the lossy disk
    /// branch substitutes. Every layout goes through
    /// [`DocumentIndex::term_doc_ids_checked`].
    fn term_hits_internal_checked(
        &self,
        field: &str,
        value: &str,
    ) -> Result<Vec<u32>, PostingsReadError> {
        let Some(token) = accepted_term_token(field, value, &self.mapping) else {
            return Ok(Vec::new());
        };
        if consume_term_read_error_injection() {
            return Err(PostingsReadError::Io);
        }
        self.index.term_doc_ids_checked(field, &token)
    }

    /// A6 phases 2 & 3: postings-backed prefix lookup.
    ///
    /// Three branches, in priority order:
    ///
    /// 1. **Text field with `index_prefixes` (phase 2)** — the field
    ///    carries a write-time prefix postings table; the normalized
    ///    prefix length must fall inside `[min_chars..=max_chars]`. The
    ///    lookup is O(1) on the side table.
    /// 2. **Keyword / Date field (phase 3)** — no `index_prefixes`
    ///    (matchID forbids it on non-text mappings, parity with ES 7.x:
    ///    see `mapping.rs::parse_field_mapping`). We FST-range-scan the
    ///    term dictionary for every term starting with the prefix and
    ///    union their doc id sets. Cost: O(matching_terms +
    ///    matching_postings). On the matchID `DATE_NAISSANCE`
    ///    autocomplete contract (`< 8 chars`, year + month range), the
    ///    cardinality is bounded by ~365 dates per matching year.
    /// 3. **Otherwise** — returns `None` so the candidate-set path falls
    ///    back to source-scan via
    ///    [`crate::search::prefix_field_matches`].
    ///
    /// `Some(vec)` always means the result is exact (possibly empty);
    /// `None` strictly means "the postings path is not applicable here".
    fn prefix_hits(&self, field: &str, prefix: &str) -> Option<Vec<String>> {
        if field.trim().is_empty() || prefix.is_empty() {
            return None;
        }
        let field_mapping = self.mapping.field(field)?;

        // Phase 2 path: text with index_prefixes.
        if let Some(bounds) = field_mapping.index_prefixes {
            let normalized = normalized_term_for_field(prefix, field, &self.mapping);
            if normalized.is_empty() {
                return None;
            }
            let prefix_len = normalized.chars().count();
            if prefix_len < bounds.min_chars || prefix_len > bounds.max_chars {
                // Out-of-bounds prefix lot: the base field's terms, as
                // Elasticsearch, where they hold the exact match set. A
                // failed postings read declines (`None`) instead of
                // publishing a partial set as exact (PR #29 review, P0).
                if !prefix_is_exact(&self.mapping, field, prefix) {
                    return None;
                }
                return self
                    .index
                    .term_prefix_doc_set(field, &normalized)
                    .ok()
                    .map(|set| {
                        set.iter()
                            .filter_map(|doc_id| {
                                self.uid_for_doc_id(doc_id)
                                    .map(std::borrow::Cow::into_owned)
                            })
                            .collect()
                    });
            }

            let hits = self
                .index
                .prefix_postings(field, &normalized)
                .map(|set| {
                    set.iter()
                        .filter_map(|doc_id| {
                            self.uid_for_doc_id(doc_id)
                                .map(std::borrow::Cow::into_owned)
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            return Some(hits);
        }

        // Phase 3 path: keyword / date — FST range scan over the term
        // dictionary. We deliberately scope this to types whose default
        // analyzer is `KeywordAnalyzer` (whole-value token) so the FST
        // bytes line up with the user-supplied prefix without surprise:
        // a `text` field with `Simple`/`Standard` analysis would have
        // tokenized & folded the source before indexing, so a raw FST
        // prefix scan would diverge from `prefix_field_matches`. Those
        // fields stay on the source-scan fallback.
        match field_mapping.field_type {
            FieldType::Keyword | FieldType::Date => {
                let normalized = normalized_term_for_field(prefix, field, &self.mapping);
                if normalized.is_empty() {
                    return None;
                }
                // Same union as `term_prefix_doc_ids`, built straight into
                // a roaring set and checked: a failed read declines instead
                // of returning a partial set as exact (PR #29 review, P0).
                self.index
                    .term_prefix_doc_set(field, &normalized)
                    .ok()
                    .map(|set| {
                        set.iter()
                            .filter_map(|doc_id| {
                                self.uid_for_doc_id(doc_id)
                                    .map(std::borrow::Cow::into_owned)
                            })
                            .collect::<Vec<_>>()
                    })
            }
            _ => None,
        }
    }

    /// Optimisation #10 (beat-ES): internal `u32` doc-ids for a prefix, mirror
    /// of `prefix_hits` without the public-`_id` `String` clone. Same branches,
    /// same doc set (parity-safe).
    fn prefix_hits_internal(&self, field: &str, prefix: &str) -> Option<Vec<u32>> {
        if field.trim().is_empty() || prefix.is_empty() {
            return None;
        }
        let field_mapping = self.mapping.field(field)?;
        if let Some(bounds) = field_mapping.index_prefixes {
            let normalized = normalized_term_for_field(prefix, field, &self.mapping);
            if normalized.is_empty() {
                return None;
            }
            let prefix_len = normalized.chars().count();
            if prefix_len < bounds.min_chars || prefix_len > bounds.max_chars {
                // Out-of-bounds prefix lot: outside the window, Elasticsearch
                // runs the prefix on the base field's terms; where they hold
                // the exact match set, so does this (no `_source` scan of the
                // whole index, which ran out of memory on 28.9 M documents).
                // A failed postings read declines (`None`) instead of
                // publishing a partial set as exact (PR #29 review, P0).
                if !prefix_is_exact(&self.mapping, field, prefix) {
                    return None;
                }
                return self
                    .index
                    .term_prefix_doc_set(field, &normalized)
                    .ok()
                    .map(|set| set.iter().collect());
            }
            let hits = self
                .index
                .prefix_postings(field, &normalized)
                .map(|set| set.iter().collect::<Vec<u32>>())
                .unwrap_or_default();
            return Some(hits);
        }
        match field_mapping.field_type {
            FieldType::Keyword | FieldType::Date => {
                let normalized = normalized_term_for_field(prefix, field, &self.mapping);
                if normalized.is_empty() {
                    return None;
                }
                // Checked compact union (see `prefix_hits`'s keyword branch).
                self.index
                    .term_prefix_doc_set(field, &normalized)
                    .ok()
                    .map(|set| set.iter().collect())
            }
            _ => None,
        }
    }

    /// PR #29 review (P1): the out-of-window exact prefix set of `field`,
    /// built ONCE and shared (`Arc`) between candidate resolution and
    /// scoring within one query — see `CandidateCtx`'s prepared exact
    /// prefixes in `search.rs`, modelled on `PreparedFuzzyExpansions`:
    /// `Ok(None)` when the
    /// prefix is not an out-of-window exact prefix (not exact, or in-window
    /// where the borrowed prefix postings serve), `Err` when its term
    /// dictionary read failed — the caller must surface that failure
    /// instead of treating the clause as unresolvable (PR #29 re-review
    /// P1-4: the unbounded `_source` fallback is what OOM-killed the
    /// 28.9 M probe).
    fn exact_term_prefix_set_checked(
        &self,
        field: &str,
        prefix: &str,
    ) -> Result<Option<Arc<RoaringDocSet>>, PostingsReadError> {
        if !prefix_is_exact(&self.mapping, field, prefix)
            || prefix_in_window(&self.mapping, field, prefix)
        {
            return Ok(None);
        }
        let normalized = normalized_term_for_field(prefix, field, &self.mapping);
        if normalized.is_empty() {
            return Ok(None);
        }
        if consume_prefix_read_error_injection() {
            return Err(PostingsReadError::Io);
        }
        let set = self.index.term_prefix_doc_set(field, &normalized)?;
        record_exact_prefix_construction();
        Ok(Some(Arc::new(set)))
    }

    fn field_scoring_stats(&self, field: &str) -> Option<FieldScoringStats<'_>> {
        // Plan segments S1/S2 (docs/paper/design-segments-pic-borne-2026-07-05.md):
        // BM25 `doc_count`/`avg_doc_len`/`min_doc_len` are the GLOBAL
        // aggregate across every sealed segment (Σ doc_count, Σ
        // total_terms / Σ doc_count) — non-negotiable for oracle parity
        // once `segments.len() > 1`. With exactly one segment (S1, the
        // layout while the flush budget is disabled) this reduces
        // to the same single division `FieldLengthStats::avg_doc_len()`
        // performed directly, so the value is bit-for-bit identical to
        // the pre-segment code path.
        let aggregated = self.index.field_stats_aggregated(field)?;
        let norms_enabled = self.mapping.norms_enabled(field);
        // L7: without norms Lucene still divides `LENGTH_TABLE[1]` by
        // `avgFieldLength = sumTotalTermFreq / docCount` (1.0 for a
        // single-valued keyword field); indices persisted before L7 recorded
        // no `total_terms` for such fields and keep the 1.0 fallback.
        let avg_doc_len = if norms_enabled {
            aggregated.avg_doc_len()?
        } else {
            aggregated.avg_doc_len().unwrap_or(1.0)
        };
        // Plan segments S2: `doc_len` needs to resolve a GLOBAL doc_id to
        // the right segment's LOCALLY-indexed dense byte slice (see
        // `DocLenDense`'s doc). Fast path: with exactly one segment
        // (`segment_count() == 1`, forever true while the flush budget
        // is disabled), borrow the SAME zero-copy slice as before this
        // refactor — no allocation, bit-identical to S1. Only the
        // genuinely multi-segment case pays a small per-query `Vec`
        // allocation (bounded by segment count).
        let doc_len_dense = if !norms_enabled {
            DocLenDense::None
        } else if self.index.segment_count() == 1 {
            match self.index.field_stats(field) {
                Some(stats) => DocLenDense::Single(stats.doc_len_dense()),
                None => DocLenDense::None,
            }
        } else {
            DocLenDense::Segments(
                self.index
                    .field_stats_segments(field)
                    .into_iter()
                    .map(|(base, stats)| (base, stats.doc_len_dense()))
                    .collect(),
            )
        };

        let min_doc_len = if norms_enabled {
            aggregated.min_doc_len().unwrap_or(0)
        } else {
            0
        };

        Some(FieldScoringStats {
            doc_count: aggregated.doc_count,
            avg_doc_len,
            norms_enabled,
            doc_len_dense,
            min_doc_len,
        })
    }

    /// Zero-copy borrowed term stats (optimisation #7). Returns a
    /// [`TermScoringView`] that borrows the postings + block metas
    /// directly from the term dictionary.
    ///
    /// `doc_freq` is `postings.len()` (one posting per `(doc_id, field,
    /// term)` triple — the `analyzed_terms` invariant). The
    /// `debug_assert_eq!` guards block-meta alignment so a codec
    /// regression is caught in debug builds. An absent field/term yields
    /// an empty view (`doc_freq == 0`).
    fn term_scoring_view(&self, field: &str, term: &str) -> TermScoringView<'_> {
        match self.index.postings_with_block_metas(field, term) {
            Some(list) => {
                let doc_ids = list.doc_ids();
                let freqs = list.freqs();
                let block_metas = list.block_metas();
                debug_assert_eq!(
                    block_metas.len(),
                    doc_ids.len().div_ceil(128),
                    "block_metas alignment with postings chunks broken \
                     (field={field}, term={term}, postings={}, metas={})",
                    doc_ids.len(),
                    block_metas.len(),
                );
                TermScoringView {
                    doc_freq: doc_ids.len() as u64,
                    doc_ids,
                    freqs,
                    block_metas,
                }
            }
            None => TermScoringView::empty(),
        }
    }

    /// Checked form of [`Self::term_scoring_view`] (single RAM segment
    /// only, like the lossy form's callers): an inconsistent resident
    /// table after the term resolved is [`PostingsReadError`], not an
    /// empty view scored as a zero term frequency.
    fn term_scoring_view_checked(
        &self,
        field: &str,
        term: &str,
    ) -> Result<TermScoringView<'_>, PostingsReadError> {
        match self.index.postings_with_block_metas_checked(field, term)? {
            Some(list) => {
                let doc_ids = list.doc_ids();
                let freqs = list.freqs();
                let block_metas = list.block_metas();
                debug_assert_eq!(
                    block_metas.len(),
                    doc_ids.len().div_ceil(128),
                    "block_metas alignment with postings chunks broken \
                     (field={field}, term={term}, postings={}, metas={})",
                    doc_ids.len(),
                    block_metas.len(),
                );
                Ok(TermScoringView {
                    doc_freq: doc_ids.len() as u64,
                    doc_ids,
                    freqs,
                    block_metas,
                })
            }
            None => Ok(TermScoringView::empty()),
        }
    }

    fn match_hits(&self, field: &str, value: &str, require_all_terms: bool) -> Vec<String> {
        self.match_hits_internal(field, value, require_all_terms)
            .into_iter()
            .filter_map(|doc_id| {
                self.uid_for_doc_id(doc_id)
                    .map(std::borrow::Cow::into_owned)
            })
            .collect()
    }

    fn match_hits_internal(&self, field: &str, value: &str, require_all_terms: bool) -> Vec<u32> {
        if field.trim().is_empty() || value.is_empty() {
            return Vec::new();
        }

        let terms = normalized_terms_for_field(value, field, &self.mapping);
        if terms.is_empty() {
            return Vec::new();
        }

        // Lot C `C1b` sous-pas 2: disk-backed path — `self.index.postings`
        // reads the RAM `doc_ids_flat` channel below, intentionally empty
        // when the disk flag is on (see `FieldPostings`'s doc comment).
        if self.index.postings_disk_backed() {
            return Self::match_hits_disk(&self.index, field, &terms, require_all_terms);
        }

        // Single-token fast path: postings are stored ascending by doc_id with
        // exactly one entry per doc (the `analyzed_terms` invariant), so the
        // matched doc set IS the posting list — collecting straight into a Vec
        // skips the `BTreeSet` round-trip, which on a common term costs
        // O(df log df) inserts plus a node allocation per doc. This is the
        // single-clause candidate-resolution path (deces `match NOM=…` and each
        // leapfrog conjunction clause). Parity: identical ascending-unique set.
        if terms.len() == 1 {
            return self
                .index
                .postings(field, &terms[0])
                .into_iter()
                .flat_map(|postings| postings.map(|posting| posting.doc_id))
                .collect();
        }

        let mut matches: Option<BTreeSet<u32>> = None;
        for term in terms {
            let current = self
                .index
                .postings(field, &term)
                .into_iter()
                .flat_map(|postings| postings.map(|posting| posting.doc_id))
                .collect::<BTreeSet<_>>();

            matches = Some(match matches {
                None => current,
                Some(mut previous) if require_all_terms => {
                    previous.retain(|doc_id| current.contains(doc_id));
                    previous
                }
                Some(mut previous) => {
                    previous.extend(current);
                    previous
                }
            });

            if require_all_terms && matches.as_ref().is_some_and(BTreeSet::is_empty) {
                break;
            }
        }

        matches.unwrap_or_default().into_iter().collect()
    }

    /// Checked form of [`Self::match_hits_internal`] for exact candidate
    /// resolution (P0-1): every analysed term reads through
    /// [`DocumentIndex::term_doc_ids_checked`], so one unreadable term
    /// fails the whole clause instead of silently contributing an
    /// empty set to the OR/AND combination. Same result as the lossy
    /// form on every healthy layout.
    fn match_hits_internal_checked(
        &self,
        field: &str,
        value: &str,
        require_all_terms: bool,
    ) -> Result<Vec<u32>, PostingsReadError> {
        if field.trim().is_empty() || value.is_empty() {
            return Ok(Vec::new());
        }
        let terms = normalized_terms_for_field(value, field, &self.mapping);
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        if consume_term_read_error_injection() {
            return Err(PostingsReadError::Io);
        }
        if terms.len() == 1 {
            return self.index.term_doc_ids_checked(field, &terms[0]);
        }
        let mut matches: Option<BTreeSet<u32>> = None;
        for term in terms {
            let current = self
                .index
                .term_doc_ids_checked(field, &term)?
                .into_iter()
                .collect::<BTreeSet<_>>();
            matches = Some(match matches {
                None => current,
                Some(mut previous) if require_all_terms => {
                    previous.retain(|doc_id| current.contains(doc_id));
                    previous
                }
                Some(mut previous) => {
                    previous.extend(current);
                    previous
                }
            });
            if require_all_terms && matches.as_ref().is_some_and(BTreeSet::is_empty) {
                break;
            }
        }
        Ok(matches.unwrap_or_default().into_iter().collect())
    }

    /// Lot C `C1b` sous-pas 2: disk-backed counterpart of
    /// [`Self::match_hits_internal`]'s RAM path, byte-for-byte the same
    /// shape (single-token fast path, then OR/AND accumulation), sourced
    /// from [`DocumentIndex::decode_from_segment`] instead of
    /// [`DocumentIndex::postings`].
    fn match_hits_disk(
        index: &DocumentIndex,
        field: &str,
        terms: &[String],
        require_all_terms: bool,
    ) -> Vec<u32> {
        if terms.len() == 1 {
            return index
                .decode_from_segment(field, &terms[0])
                .map(|(doc_ids, _freqs)| doc_ids)
                .unwrap_or_default();
        }

        let mut matches: Option<BTreeSet<u32>> = None;
        for term in terms {
            let current: BTreeSet<u32> = index
                .decode_from_segment(field, term)
                .map(|(doc_ids, _freqs)| doc_ids.into_iter().collect())
                .unwrap_or_default();

            matches = Some(match matches {
                None => current,
                Some(mut previous) if require_all_terms => {
                    previous.retain(|doc_id| current.contains(doc_id));
                    previous
                }
                Some(mut previous) => {
                    previous.extend(current);
                    previous
                }
            });

            if require_all_terms && matches.as_ref().is_some_and(BTreeSet::is_empty) {
                break;
            }
        }

        matches.unwrap_or_default().into_iter().collect()
    }

    /// MVP L1: per analysed query token, the fuzzy expansions kept for
    /// `(field, value)` — the FST walk of every segment
    /// ([`DocumentIndex::fuzzy_terms`]) followed by the Lucene top-terms
    /// selection (`max_expansions`, similarity then term order). The query
    /// is analysed exactly like a `match` (`normalized_terms_for_field`), so
    /// the expanded terms live in the same dictionary the postings use.
    /// Tokens are returned in query order, duplicates included (a repeated
    /// token weighs twice, as in a Lucene boolean of per-token clauses).
    fn fuzzy_expansions(
        &self,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
    ) -> Result<Vec<FuzzyTokenExpansion>, PostingsReadError> {
        let _timer = crate::search::SearchPhaseTimer::fuzzy_expand();
        if field.trim().is_empty() || value.is_empty() {
            return Ok(Vec::new());
        }
        // Fix2 P1-4 (relecture codex 2712): a fuzzy clause on an
        // object-typed field expands over no whole-object term —
        // no cost, check or score may read the serialized-object
        // posting. Same resolved-type guard as the term paths.
        if term_field_is_object(&self.mapping, field) {
            return Ok(Vec::new());
        }
        #[cfg(test)]
        FUZZY_EXPANSIONS.with(|cell| cell.set(cell.get().saturating_add(1)));
        normalized_terms_for_field(value, field, &self.mapping)
            .into_iter()
            .map(|token| -> Result<FuzzyTokenExpansion, PostingsReadError> {
                let terms = match fuzzy_token_plan(&token, config.fuzziness, config.prefix_length) {
                    Ok(plan) if plan.max_edits == 0 => {
                        // Lucene `SingleTermsEnum`: exact term only. A
                        // failed read of the exact term propagates at
                        // once (round-4 P2) instead of being absorbed
                        // here and left for a second read to detect.
                        if self.index.term_doc_ids_checked(field, &token)?.is_empty() {
                            Vec::new()
                        } else {
                            vec![ScoredFuzzyTerm {
                                term: token.clone(),
                                edits: 0,
                                boost: 1.0,
                            }]
                        }
                    }
                    Ok(plan) => {
                        let automaton = DamerauLevenshteinAutomaton::new(
                            &token,
                            plan.max_edits,
                            plan.prefix_chars,
                            config.transpositions,
                        );
                        let hits =
                            self.index
                                .fuzzy_terms(field, &automaton)
                                .into_iter()
                                .map(|hit| FuzzyTermMatch {
                                    term: hit.term,
                                    edits: hit.edits,
                                });
                        select_top_fuzzy_terms(&token, hits, config.max_expansions)
                    }
                    Err(_) => Vec::new(),
                };
                Ok(FuzzyTokenExpansion { token, terms })
            })
            .collect()
    }

    /// MVP L1: exact candidate set of a fuzzy clause from the postings of
    /// the expanded terms — per token the union of its expansions' postings,
    /// then tokens combined with OR (union) or AND (intersection). Ascending.
    fn fuzzy_hits_internal(
        &self,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
        require_all_terms: bool,
        within: Option<&[u32]>,
    ) -> Vec<u32> {
        // Lossy form: an unreadable exact term expands to nothing, as
        // its lossy postings read below would have read empty anyway.
        let expansions = self
            .fuzzy_expansions(field, value, config)
            .unwrap_or_default();
        self.fuzzy_hits_from_expansions(field, &expansions, require_all_terms, within)
    }

    /// Link lot 3: [`Self::fuzzy_hits_internal`] from expansions already
    /// computed (by this query's candidate resolution).
    fn fuzzy_hits_from_expansions(
        &self,
        field: &str,
        expansions: &[FuzzyTokenExpansion],
        require_all_terms: bool,
        within: Option<&[u32]>,
    ) -> Vec<u32> {
        if expansions.is_empty() {
            return Vec::new();
        }
        // Link lot 1: sorted vectors instead of `BTreeSet` unions (a frequent
        // token such as "maurice" expands to postings of 10^5-10^6 documents:
        // one tree node insert per id was the measured recall cost), and,
        // given `within` (ascending, unique), each expansion's postings are
        // intersected with it before any union, so nothing larger than
        // `within` is materialised. Same ascending-unique result, restricted
        // to `within` when given.
        let mut matches: Option<Vec<u32>> = None;
        for expansion in expansions {
            let mut current: Vec<u32> = Vec::new();
            for scored in &expansion.terms {
                let ids = self.index.term_doc_ids(field, &scored.term);
                match within {
                    Some(within) => current.extend(sorted_intersection(&ids, within)),
                    None => current.extend_from_slice(&ids),
                }
            }
            current.sort_unstable();
            current.dedup();
            matches = Some(match matches {
                None => current,
                Some(previous) if require_all_terms => sorted_intersection(&previous, &current),
                Some(previous) => sorted_union(&previous, &current),
            });
            if require_all_terms && matches.as_ref().is_some_and(Vec::is_empty) {
                break;
            }
        }
        matches.unwrap_or_default()
    }

    /// Checked form of [`Self::fuzzy_hits_from_expansions`] for exact
    /// candidate resolution (P0-1): every expanded term uses a checked reader.
    ///
    /// CPU lot 6b: the FROZEN reduction — concatenate the expanded postings,
    /// sort the concatenation, de-duplicate it, then combine the tokens with
    /// OR or AND. Production runs the regime-adaptive reduction of
    /// [`Self::fuzzy_hits_from_expansions_adaptive`]; this one stays as the
    /// reference the parity tests compare it to
    /// ([`AppState::documents_for_fuzzy_prepared_main_checked`]).
    #[cfg(test)]
    fn fuzzy_hits_from_expansions_checked(
        _data: &InMemoryIndex,
        _field: &str,
        expansions: &[FuzzyTokenExpansion],
        require_all_terms: bool,
        _within: Option<&[u32]>,
        read_term: &mut FuzzyTermReader<'_>,
        // The frozen reduction materialises id vectors only: it never asks the
        // search for a dense bitmap, so the scratch stays untouched.
        _scratch: &mut fuzzy_union::UnionScratch,
    ) -> Result<Vec<u32>, PostingsReadError> {
        if expansions.is_empty() {
            return Ok(Vec::new());
        }
        if consume_term_read_error_injection() {
            return Err(PostingsReadError::Io);
        }
        let mut matches: Option<Vec<u32>> = None;
        for expansion in expansions {
            // Lot 0b: the four costs of a fuzzy expansion are separated —
            // concatenating the expanded postings, de-duplicating that
            // concatenation, then merging the tokens with OR or AND. Each is
            // recorded on its own series and never summed into a parent.
            let mut current: Vec<u32> = Vec::new();
            {
                let _union = crate::search_phases::FuzzyStepTimer::start(
                    crate::search_phases::FuzzyStep::PostingsUnion,
                );
                for scored in &expansion.terms {
                    current.extend(read_term(&scored.term)?);
                }
            }
            crate::search_phases::add_fuzzy_terms(expansion.terms.len() as u64);
            crate::search_phases::record_temp_bytes(current.capacity() as u64 * 4);
            {
                let _dedup = crate::search_phases::FuzzyStepTimer::start(
                    crate::search_phases::FuzzyStep::Dedup,
                );
                current.sort_unstable();
                current.dedup();
            }
            matches = Some(match matches {
                None => current,
                Some(previous) if require_all_terms => {
                    let _intersect = crate::search_phases::FuzzyStepTimer::start(
                        crate::search_phases::FuzzyStep::TokensIntersect,
                    );
                    sorted_intersection(&previous, &current)
                }
                Some(previous) => {
                    let _union = crate::search_phases::FuzzyStepTimer::start(
                        crate::search_phases::FuzzyStep::TokensUnion,
                    );
                    sorted_union(&previous, &current)
                }
            });
            if require_all_terms && matches.as_ref().is_some_and(Vec::is_empty) {
                break;
            }
        }
        Ok(matches.unwrap_or_default())
    }

    /// CPU lot 6b: the regime-adaptive reduction of one fuzzy clause's
    /// expansions to its doc set — the production path.
    ///
    /// The expansions are the frozen ones; only their reduction is chosen,
    /// from the summed df of each token, the size of `within` and the
    /// addressable range. See [`fuzzy_union`] for the three regimes and their
    /// memory bound. A failed checked read aborts the clause whole.
    ///
    /// `scratch` is the search's own dense bitmaps (CPU lot 6b.4): the
    /// reduction fills them instead of allocating `next_doc_id / 8` bytes per
    /// dense token, and hands them back for the next clause of the search.
    fn fuzzy_hits_from_expansions_adaptive(
        &self,
        field: &str,
        expansions: &[FuzzyTokenExpansion],
        require_all_terms: bool,
        within: Option<&[u32]>,
        read_term: &mut FuzzyTermReader<'_>,
        scratch: &mut fuzzy_union::UnionScratch,
    ) -> Result<Vec<u32>, PostingsReadError> {
        if expansions.is_empty() {
            return Ok(Vec::new());
        }
        // The pre-existing test hook: one injected failure fails the clause
        // before any read, whichever regime would have run.
        if consume_term_read_error_injection() {
            return Err(PostingsReadError::Io);
        }
        let context = fuzzy_union::UnionContext {
            index: &self.index,
            field,
            max_doc: self.next_doc_id,
            dense_threshold: self.resolved_fuzzy_dense_postings(),
        };
        fuzzy_union::reduce_expansions(
            &context,
            expansions,
            require_all_terms,
            within,
            read_term,
            scratch,
        )
    }

    /// The summed-df threshold above which a fuzzy token's expansions take
    /// the dense bitmap: the per-index override if one was set, otherwise
    /// [`fuzzy_union::dense_union_threshold`] over this index's addressable
    /// range.
    fn resolved_fuzzy_dense_postings(&self) -> u64 {
        match self.fuzzy_union_dense_postings_override {
            FuzzyDensePostingsOverride::UseDefault => {
                fuzzy_union::dense_union_threshold(self.next_doc_id)
            }
            FuzzyDensePostingsOverride::Forced(threshold) => threshold,
        }
    }

    fn restricted_term_ids(
        &self,
        field: &str,
        term: &str,
        within: Option<&[u32]>,
    ) -> Result<Vec<u32>, PostingsReadError> {
        let Some(within) = within else {
            return self.index.term_doc_ids_checked(field, term);
        };
        if self.index.estimated_term_doc_freq(field, term)?
            >= (within.len().max(1) as u64).saturating_mul(GALLOP_RATIO as u64)
        {
            if let Some(ids) = self.index.probe_term_doc_ids(field, term, within)? {
                return Ok(ids);
            }
        }
        let ids = self.index.term_doc_ids_checked(field, term)?;
        Ok(sorted_intersection(&ids, within))
    }

    /// Optimisation #11 (beat-ES): leapfrog/galloping intersection of several
    /// single-term posting lists WITHOUT materialising any of them. Drives the
    /// rarest term and `advance_to`s the others over their block skip-lists
    /// (Lucene's `ConjunctionScorer`). The decomposition showed the deces cost
    /// is O(df) per-term posting materialisation (a single `match` on a common
    /// term is ~36 ms; the `bool` conjunction ~2x that); leapfrog avoids
    /// touching the common term's full list when one term is rarer.
    ///
    /// `terms` is the FULL conjunction — every `(field, term)` must match.
    /// Returns matched internal doc-ids in ascending order — byte-identical to
    /// the `BTreeSet` intersection of the same lists (parity-safe).
    fn conjunction_hits_internal(&self, index_name: &str, terms: &[(String, String)]) -> Vec<u32> {
        if terms.is_empty() {
            return Vec::new();
        }
        // Lot C `C1b` sous-pas 2: disk-backed path — MUST stay
        // block-addressed (a full per-term materialisation here would
        // reintroduce the exact regression this design avoids on the
        // deces bool/full common-term tail). See `Self::conjunction_hits_disk`.
        if self.index.postings_disk_backed() {
            return Self::conjunction_hits_disk(index_name, &self.index, terms);
        }
        // Resolve every required term's posting list; a missing/empty term
        // makes the whole AND empty.
        let mut lists: Vec<PostingsList<'_>> = Vec::with_capacity(terms.len());
        for (field, term) in terms {
            match self.index.postings_with_block_metas(field, term) {
                Some(list) if !list.doc_ids().is_empty() => lists.push(list),
                _ => return Vec::new(),
            }
        }
        // Drive the rarest term; advance_to the others.
        lists.sort_by_key(|l| l.doc_ids().len());

        // A1 fast path: two high-`df` terms (both have a precomputed roaring
        // bitmap) AND word-parallel instead of the scalar O(df_rare) leapfrog.
        // Recall-only here (no scoring), so it just emits the intersection
        // doc_ids ascending — bit-identical to the leapfrog set below (the
        // roaring module is oracle-tested against a naive set intersection).
        if lists.len() == 2 {
            if let (Some(r0), Some(r1)) = (lists[0].roaring(), lists[1].roaring()) {
                let mut out = Vec::new();
                r0.intersect_for_each(r1, |doc_id| out.push(doc_id));
                return out;
            }
        }

        let mut iters: Vec<PostingsBlockSkipIter<'_>> = Vec::with_capacity(lists.len() - 1);
        for l in &lists[1..] {
            match l.skip_iter() {
                Ok(Some(it)) => iters.push(it),
                // No skip list (tiny list) or codec hiccup -> exact materialised
                // intersection (correctness over speed for this rare case).
                _ => return Self::materialised_conjunction(&lists),
            }
        }
        // `advance_to` RETURNS-AND-CONSUMES (position moves past the posting it
        // returns), so we must HOLD each iterator's current doc-id in `cur[i]`
        // and only re-advance when the driver target strictly exceeds it.
        // Otherwise a posting `p > target` returned for a missed target would be
        // skipped and a later equal driver doc would be lost (parity bug).
        // `cur[i] = None` means that iterator is exhausted -> no further matches.
        let mut cur: Vec<Option<u32>> = iters.iter_mut().map(|it| it.advance_to(0)).collect();
        let mut out = Vec::new();
        // Drive the rarest term's compact doc_id channel (4 B/entry, half the
        // cache footprint an AoS `Posting` would carry) — the conjunction
        // never needs `freq` here.
        'docs: for &target in lists[0].doc_ids() {
            for (i, it) in iters.iter_mut().enumerate() {
                if cur[i].is_some_and(|c| c < target) {
                    cur[i] = it.advance_to(target);
                }
                if cur[i] != Some(target) {
                    continue 'docs;
                }
            }
            out.push(target);
        }
        out
    }

    /// Lot P2 : conjonction checked segment par segment. Les segments sont
    /// disjoints et ordonnés par doc id, donc leurs résultats s'ajoutent sans
    /// k-way merge. Une erreur détruit l'accumulateur temporaire et revient au
    /// chemin générique ; l'absence réelle d'un terme ne saute que le segment.
    fn conjunction_hits_disk(
        index_name: &str,
        index: &DocumentIndex,
        terms: &[(String, String)],
    ) -> Vec<u32> {
        let mut segmented_terms = Vec::with_capacity(terms.len());
        let mut block_metrics = P2DiskBlockMetrics::default();
        for (field, term) in terms {
            match index.segmented_postings_checked(field, term) {
                Ok(Some(postings)) => segmented_terms.push(postings),
                // Terme absent de tous les segments : l'AND entier est vide.
                Ok(None) => {
                    block_metrics.observe_segmented(&segmented_terms);
                    block_metrics.publish(index_name, index);
                    return Vec::new();
                }
                // Ne jamais publier le préfixe des segments déjà lus.
                Err(error) => {
                    block_metrics.observe_segmented(&segmented_terms);
                    block_metrics.observe_construction_error(&error);
                    block_metrics.publish(index_name, index);
                    return Self::conjunction_hits_merged(index, terms);
                }
            }
        }

        let mut out = Vec::new();
        for segment_idx in 0..index.segment_count() {
            let mut cursors = Vec::with_capacity(segmented_terms.len());
            let mut missing_clause = false;
            for postings in &mut segmented_terms {
                match postings.cursor_at_mut(segment_idx) {
                    Some(cursor) => cursors.push(cursor),
                    // L'absence est locale : les autres segments restent
                    // candidats et conservent leur `df` global au scoring.
                    None => {
                        missing_clause = true;
                    }
                }
            }
            if missing_clause {
                continue;
            }
            let segment_result = Self::conjunction_hits_segment(&mut cursors);
            drop(cursors);
            match segment_result {
                Ok(segment_hits) => {
                    out.extend(segment_hits);
                }
                Err(()) => {
                    block_metrics.observe_segmented(&segmented_terms);
                    block_metrics.publish(index_name, index);
                    return Self::conjunction_hits_merged(index, terms);
                }
            }
        }
        block_metrics.observe_segmented(&segmented_terms);
        block_metrics.publish(index_name, index);
        out
    }

    /// Leapfrog d'une conjonction dans un seul segment. Le driver est le
    /// terme localement le plus rare, tandis que l'erreur reste observable
    /// pour laisser l'appelant abandonner tous ses temporaires.
    fn conjunction_hits_segment(
        cursors: &mut [&mut SegmentPostingsCursor<'_>],
    ) -> Result<Vec<u32>, ()> {
        if cursors.is_empty() {
            return Ok(Vec::new());
        }
        cursors.sort_by_key(|cursor| cursor.local_df());
        let (driver, followers) = cursors.split_at_mut(1);
        let driver = &mut driver[0];
        let mut cur = Vec::with_capacity(followers.len());
        for follower in followers.iter_mut() {
            cur.push(match follower.advance_to_with_status(0) {
                SegmentPostingsAdvance::Found(doc_id) => Some(doc_id),
                SegmentPostingsAdvance::Exhausted => None,
                SegmentPostingsAdvance::Error => return Err(()),
            });
        }
        let mut out = Vec::new();
        let mut next_probe = 0u32;
        'docs: loop {
            let target = match driver.advance_to_with_status(next_probe) {
                SegmentPostingsAdvance::Found(doc_id) => doc_id,
                SegmentPostingsAdvance::Exhausted => break,
                SegmentPostingsAdvance::Error => return Err(()),
            };
            next_probe = target.saturating_add(1);
            for (i, it) in followers.iter_mut().enumerate() {
                if cur[i].is_some_and(|c| c < target) {
                    cur[i] = match it.advance_to_with_status(target) {
                        SegmentPostingsAdvance::Found(doc_id) => Some(doc_id),
                        SegmentPostingsAdvance::Exhausted => None,
                        SegmentPostingsAdvance::Error => return Err(()),
                    };
                }
                if cur[i] != Some(target) {
                    continue 'docs;
                }
            }
            out.push(target);
        }
        Ok(out)
    }

    /// Référence matérialisée de repli pour [`Self::conjunction_hits_disk`].
    /// P2 n'y arrive plus pour le multi-segment nominal : elle ne sert qu'une
    /// fois qu'une lecture checked refuse de publier un résultat partiel.
    fn conjunction_hits_merged(index: &DocumentIndex, terms: &[(String, String)]) -> Vec<u32> {
        let mut acc: Option<BTreeSet<u32>> = None;
        for (field, term) in terms {
            let current: BTreeSet<u32> = match index.decode_from_segment(field, term) {
                Some((doc_ids, _freqs)) => doc_ids.into_iter().collect(),
                None => return Vec::new(),
            };
            acc = Some(match acc {
                None => current,
                Some(prev) => prev.intersection(&current).copied().collect(),
            });
            if acc.as_ref().is_some_and(BTreeSet::is_empty) {
                return Vec::new();
            }
        }
        acc.unwrap_or_default().into_iter().collect()
    }

    /// Exact `BTreeSet` intersection of the lists' doc-ids (ascending). Fallback
    /// for `conjunction_hits_internal` when a list has no skip list.
    fn materialised_conjunction(lists: &[PostingsList<'_>]) -> Vec<u32> {
        let mut acc: Option<BTreeSet<u32>> = None;
        for l in lists {
            let set: BTreeSet<u32> = l.doc_ids().iter().copied().collect();
            acc = Some(match acc {
                None => set,
                Some(prev) => prev.intersection(&set).copied().collect(),
            });
        }
        acc.unwrap_or_default().into_iter().collect()
    }

    /// The published document of `id`: its stored `_source` (serialized bytes,
    /// #15) parsed back, and its revision. `None` when `id` is unknown.
    ///
    /// `mmap M1` + option B : dispatch sur la variante `SourceBlob`.
    /// `OnDisk { offset, length }` paie un `pread` sur le segment
    /// file-backed (~5-10 µs SSD NVMe), `Compressed(Arc<[u8]>)` paie
    /// un decode thread-local (~5-10 µs) sur la voie search
    /// post-refresh.
    fn published_document(&self, id: &str) -> Option<index_writer::RealtimeDocument> {
        let doc_id = self.layered().resolve_uid(id)?;
        let blob = self.blob_for_doc_id(doc_id)?;
        Some(index_writer::RealtimeDocument {
            source: parse_source_blob(&blob, &self.source_store),
            revision: self.published_revision(doc_id),
        })
    }

    fn documents_by_internal_ids(
        &self,
        index: &str,
        internal_ids: &[u32],
        parallel: bool,
    ) -> Vec<StoredDocument> {
        if !source_fetch_profile_enabled() {
            return if parallel {
                // Les `winner_ids` restent ordonnes par score avant cette etape.
                // Le premier `collect` garde un slot par id ; le filtrage reste
                // sequentiel apres lui, donc les pread disperses ne peuvent pas
                // changer l'ordre de sortie.
                internal_ids
                    .par_iter()
                    .map(|&doc_id| {
                        let id = self.uid_for_doc_id(doc_id)?;
                        let blob = self.blob_for_doc_id(doc_id)?;
                        let source = Arc::new(parse_source_blob(&blob, &self.source_store));
                        Some(StoredDocument {
                            index: index.to_owned(),
                            id: id.to_string(),
                            source,
                        })
                    })
                    .collect::<Vec<_>>()
                    .into_iter()
                    .flatten()
                    .collect()
            } else {
                internal_ids
                    .iter()
                    .take_while(Stage::Hydration.continuing())
                    .filter_map(|&doc_id| {
                        // Lot C `C2`: doc_id-keyed lookups on both sides — no more
                        // detour through the public uid to re-derive a doc_id that
                        // was already known.
                        let id = self.uid_for_doc_id(doc_id)?;
                        let blob = self.blob_for_doc_id(doc_id)?;
                        let source = Arc::new(parse_source_blob(&blob, &self.source_store));
                        Some(StoredDocument {
                            index: index.to_owned(),
                            id: id.to_string(),
                            source,
                        })
                    })
                    .collect()
            };
        }

        // Profil L2 : une seule emission Prometheus par hydratation top-K,
        // sans log par requete. Chaque worker retourne son agregat local;
        // la fusion reste sequentielle et preserve l'ordre des gagnants.
        let mode = if parallel { "parallel" } else { "sequential" };
        let fetch_started = Instant::now();
        let mut profile = SourceFetchProfile {
            requested_ids: internal_ids.len() as u64,
            ..SourceFetchProfile::default()
        };
        let documents = if parallel {
            // Les `winner_ids` restent ordonnes par score avant cette etape.
            // Le premier `collect` garde un slot par id ; le filtrage reste
            // sequentiel apres lui, donc les pread disperses ne peuvent pas
            // changer l'ordre de sortie.
            internal_ids
                .par_iter()
                .map(|&doc_id| {
                    let mut task_profile = SourceFetchProfile::default();
                    if let Some(worker_index) = rayon::current_thread_index() {
                        task_profile.record_worker(worker_index);
                    }
                    let document = (|| {
                        let id = self.uid_for_doc_id(doc_id)?;
                        let blob = self.blob_for_doc_id(doc_id)?;
                        let (source, hit_profile) =
                            parse_source_blob_profiled(&blob, &self.source_store);
                        task_profile.merge(hit_profile);
                        Some(StoredDocument {
                            index: index.to_owned(),
                            id: id.to_string(),
                            source: Arc::new(source),
                        })
                    })();
                    (document, task_profile)
                })
                .collect::<Vec<_>>()
                .into_iter()
                .filter_map(|(document, task_profile)| {
                    profile.merge(task_profile);
                    document
                })
                .collect()
        } else {
            if !internal_ids.is_empty() {
                profile.record_worker(0);
            }
            internal_ids
                .iter()
                .take_while(Stage::Hydration.continuing())
                .filter_map(|&doc_id| {
                    // Lot C `C2`: doc_id-keyed lookups on both sides — no more
                    // detour through the public uid to re-derive a doc_id that
                    // was already known.
                    let id = self.uid_for_doc_id(doc_id)?;
                    let blob = self.blob_for_doc_id(doc_id)?;
                    let (source, hit_profile) =
                        parse_source_blob_profiled(&blob, &self.source_store);
                    profile.merge(hit_profile);
                    Some(StoredDocument {
                        index: index.to_owned(),
                        id: id.to_string(),
                        source: Arc::new(source),
                    })
                })
                .collect()
        };
        record_source_fetch_profile(mode, fetch_started.elapsed(), profile);
        documents
    }

    /// Body of [`AppState::documents_for_term_scan_internal_checked`], under
    /// the caller's read guard.
    fn term_scan_internal_checked(
        &self,
        field: &str,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        accept: &mut dyn FnMut(&str) -> Option<bool>,
        within: Option<&[u32]>,
    ) -> Result<Option<Vec<u32>>, PostingsReadError> {
        if consume_term_read_error_injection() {
            return Err(PostingsReadError::Io);
        }
        // Lot 0b: how much dictionary the term scan walked, how much of it it
        // accepted, and how many postings the union then read. The switch is
        // read ONCE: a production range walk keeps no counter at all, rather
        // than one register add per dictionary term.
        let counting = crate::search_phases::counting();
        let mut accepted = Vec::new();
        let mut visited = 0_u64;
        for (offset, term) in self
            .index
            .range_terms(field, lower, upper)
            .into_iter()
            .enumerate()
        {
            Stage::Expansion
                .at(offset)
                .map_err(|_| PostingsReadError::Cancelled)?;
            if counting {
                visited += 1;
            }
            match accept(&term) {
                None => {
                    if counting {
                        crate::search_phases::add_terms_visited(visited);
                    }
                    return Ok(None);
                }
                Some(true) => accepted.push(term),
                Some(false) => {}
            }
        }
        if counting {
            crate::search_phases::add_terms_visited(visited);
            crate::search_phases::add_terms_accepted(accepted.len() as u64);
        }
        let mut bits: Vec<u64> = Vec::new();
        let mut postings_visited = 0_u64;
        for (offset, term) in accepted.iter().enumerate() {
            Stage::Decode
                .at(offset)
                .map_err(|_| PostingsReadError::Cancelled)?;
            self.index
                .visit_term_doc_ids_checked(field, term, |block| {
                    if counting {
                        postings_visited += block.len() as u64;
                    }
                    for &doc_id in block {
                        let word = (doc_id >> 6) as usize;
                        if word >= bits.len() {
                            bits.resize(word + 1, 0);
                        }
                        bits[word] |= 1_u64 << (doc_id & 63);
                    }
                })?;
        }
        if counting {
            crate::search_phases::add_postings_visited(postings_visited);
            crate::search_phases::record_temp_bytes(bits.capacity() as u64 * 8);
        }
        let is_set = |doc_id: u32| {
            bits.get((doc_id >> 6) as usize)
                .is_some_and(|word| word & (1_u64 << (doc_id & 63)) != 0)
        };
        Ok(Some(match within {
            Some(within) => within.iter().copied().filter(|&id| is_set(id)).collect(),
            None => bits
                .iter()
                .enumerate()
                .flat_map(|(word_idx, &word)| {
                    let base = (word_idx as u32) << 6;
                    (0..64_u32)
                        .filter(move |bit| word & (1_u64 << bit) != 0)
                        .map(move |bit| base + bit)
                })
                .collect(),
        }))
    }

    /// Hydrate documents while CARRYING each one's internal `doc_id`. The
    /// candidate-resolution path already knows the internal ids (postings are
    /// `u32`-keyed), so threading them to scoring avoids re-deriving them with
    /// an `O(n)` public-`_id` String hashmap round-trip per matched doc — the
    /// deces `bool`/`function_score` tail, which scales with the (high-`df`)
    /// candidate-set size. Skipped ids (deleted/unknown) carry no pair, so the
    /// `(doc_id, doc)` alignment is always exact (no positional assumption).
    /// M4 review P1: [`Self::documents_with_internal_ids`] without the
    /// public `_id` (same documents: live uid and stored `_source`).
    fn sources_with_internal_ids(&self, internal_ids: &[u32]) -> Vec<(u32, Arc<Value>)> {
        internal_ids
            .iter()
            .take_while(Stage::Hydration.continuing())
            .filter_map(|&doc_id| {
                if !self.is_live_document(doc_id) {
                    return None;
                }
                let blob = self.blob_for_doc_id(doc_id)?;
                Some((
                    doc_id,
                    Arc::new(parse_source_blob(&blob, &self.source_store)),
                ))
            })
            .collect()
    }

    fn documents_with_internal_ids(
        &self,
        index: &str,
        internal_ids: &[u32],
        accept: &dyn Fn(&Value) -> bool,
    ) -> Vec<(u32, StoredDocument)> {
        read_matching_documents(
            &self.layered(),
            &self.source_store,
            index,
            internal_ids,
            accept,
        )
    }

    /// One whole published generation, frozen: every `Arc` cloned under
    /// the store read guard, so a later publish installs its generation
    /// beside this one (`Arc::make_mut` copies the shared index) instead
    /// of mutating what a reader of this snapshot sees. The fold/scroll
    /// pins stay empty: a snapshot is read, never folded in place.
    fn pin_snapshot(&self) -> Box<InMemoryIndex> {
        Box::new(InMemoryIndex {
            dense: Arc::clone(&self.dense),
            published_layers: self.published_layers.clone(),
            pinned_layers: std::sync::atomic::AtomicUsize::new(
                self.pinned_layers
                    .load(std::sync::atomic::Ordering::Relaxed),
            ),
            fold_pin: fold_lane::FoldPin::default(),
            scroll_pins: fold_lane::ScrollPins::default(),
            _scroll_pin: None,
            folded_below: self.folded_below,
            id_maps_version: self.id_maps_version,
            dead: Arc::clone(&self.dead),
            generation_ordinal: self.generation_ordinal,
            live_count: self.live_count,
            source_store: self.source_store.pin(),
            next_doc_id: self.next_doc_id,
            published_next_seq_no: self.published_next_seq_no,
            writer: Arc::clone(&self.writer),
            committed_next_seq_no: self.committed_next_seq_no,
            mapping: Arc::clone(&self.mapping),
            settings: Arc::clone(&self.settings),
            index: Arc::clone(&self.index),
            scroll_generation: Arc::clone(&self.scroll_generation),
            terms_finalized: self.terms_finalized,
            densify_budget_override: self.densify_budget_override,
            fuzzy_union_dense_postings_override: self.fuzzy_union_dense_postings_override,
            dense_epoch: self.dense_epoch,
            persist: self.persist.clone(),
            value_kinds: Arc::clone(&self.value_kinds),
        })
    }

    /// The published documents as they are now, readable once the store's
    /// guard is released.
    fn pin_documents(&self) -> PinnedDocuments {
        PinnedDocuments {
            dense: self.dense.clone(),
            layers: self.published_layers.clone(),
            dead: self.dead.clone(),
            sources: self.source_store.pin(),
            next_doc_id: self.next_doc_id,
        }
    }
}

/// Consumer of one pinned block ([`PinnedDocuments::for_each_block`]):
/// receives the block's `(internal id, _source)` pairs and decides
/// whether the walk continues.
type PinnedBlockConsumer<'a> = dyn FnMut(&[(u32, Value)]) -> bool + 'a;

/// The published documents of one index, frozen when the view was taken: ids,
/// deletions and `_source`, what a scroll pins without its postings. It shares
/// them by COW, so taking it copies pointers (a thousand for 29 M documents)
/// and at most one open source block. A write published meanwhile changes nothing
/// here: no document is missed, seen twice, or read in another version.
///
/// Unlike a scroll it does not hold back merges of the id maps: a scan ends
/// soon, and what it alone still holds is freed with it.
pub(crate) struct PinnedDocuments {
    dense: Arc<DenseIdMaps>,
    layers: Vec<Arc<id_layers::IdLayer>>,
    dead: Arc<id_layers::DeadBits>,
    sources: SourceStore,
    next_doc_id: u32,
}

impl PinnedDocuments {
    /// Terms429 lot 3 (§6.2): stream the published documents in bounded
    /// blocks from this pinned view, without retaining them. `ids`
    /// restricts the walk to those internal ids (in the given order,
    /// live ones only, as [`AppState::matching_documents_with_internal_ids`]
    /// would return them); `None` walks every live document in
    /// `doc_id` order, as [`AppState::scan_documents`] does. Only
    /// documents satisfying `accept` reach `consume`, which decides
    /// whether the walk continues (`false` stops it, e.g. on a
    /// consumer-recorded error). The view was pinned once for the
    /// whole walk: a write published meanwhile changes nothing here —
    /// no document is missed, seen twice, or read in another version.
    /// Returns whether the walk stopped early on a hydration-stage
    /// cancellation (the blocks consumed so far are a prefix of the
    /// full walk, exactly what the retaining readers'
    /// `take_while(continuing)` produced).
    pub(crate) fn for_each_block(
        &self,
        ids: Option<&[u32]>,
        block_size: usize,
        accept: &dyn Fn(&Value) -> bool,
        consume: &mut PinnedBlockConsumer<'_>,
    ) -> bool {
        let layered = self.layered();
        let candidates: Box<dyn Iterator<Item = u32> + '_> = match ids {
            Some(ids) => Box::new(ids.iter().copied()),
            None => {
                Box::new((0..self.next_doc_id).filter(|&doc_id| layered.is_live_document(doc_id)))
            }
        };
        let block_size = block_size.max(1);
        let mut continuing = Stage::Hydration.continuing();
        let mut stopped_early = false;
        let mut stopped_by_consumer = false;
        let mut block: Vec<(u32, Value)> = Vec::with_capacity(block_size);
        for doc_id in candidates {
            if !continuing(&doc_id) {
                stopped_early = true;
                break;
            }
            if ids.is_some() && !layered.is_live_document(doc_id) {
                continue;
            }
            let Some(blob) = layered.blob_for_doc_id(doc_id) else {
                continue;
            };
            #[cfg(test)]
            if ids.is_none() {
                SCANNED_DOCUMENTS.with(|scanned| scanned.set(scanned.get() + 1));
            }
            let source = parse_source_blob(&blob, &self.sources);
            if !accept(&source) {
                continue;
            }
            block.push((doc_id, source));
            if block.len() >= block_size {
                if !consume(&block) {
                    stopped_by_consumer = true;
                    break;
                }
                block.clear();
            }
        }
        if !stopped_early && !stopped_by_consumer && !block.is_empty() {
            consume(&block);
        }
        stopped_early
    }

    fn layered(&self) -> id_layers::LayeredIdMap<'_> {
        id_layers::LayeredIdMap {
            dense: &self.dense,
            layers: &self.layers,
            current: None,
            dead: &self.dead,
        }
    }
}

/// Read `internal_ids` in order, keeping the live documents whose `_source`
/// satisfies `accept`, until the search is cancelled.
fn read_matching_documents(
    ids: &id_layers::LayeredIdMap<'_>,
    sources: &SourceStore,
    index: &str,
    internal_ids: &[u32],
    accept: &dyn Fn(&Value) -> bool,
) -> Vec<(u32, StoredDocument)> {
    internal_ids
        .iter()
        .take_while(Stage::Hydration.continuing())
        .filter_map(|&doc_id| {
            let id = ids.uid_for_doc_id(doc_id)?;
            let blob = ids.blob_for_doc_id(doc_id)?;
            let source = parse_source_blob(&blob, sources);
            if !accept(&source) {
                return None;
            }
            let source = Arc::new(source);
            Some((
                doc_id,
                StoredDocument {
                    index: index.to_owned(),
                    id: id.to_string(),
                    source,
                },
            ))
        })
        .collect()
}

/// Borrowed read-only view of one index, scoped to a single
/// `store.read()` guard (optimisation #8). The search path used to take
/// one read lock per candidate-resolution call, per scoring-stats lookup
/// (one per distinct query token, each ALSO re-running
/// `ensure_terms_ready`), and again per `_source` hydration — `~2N+`
/// acquisitions on a writer-preferring `std::sync::RwLock`. `IndexReader`
/// borrows `&InMemoryIndex` once and threads it through the whole query:
/// candidate resolution, scoring-context construction, term-stats lookup,
/// and hydration all read through this single borrow, so the lock is
/// acquired exactly once (after `ensure_terms_ready` has run up front).
///
/// Because it is a plain borrow of the live index, the term-stats lookups
/// it exposes ([`Self::term_scoring_view`]) hand out zero-copy
/// [`TermScoringView`]s (optimisation #7) borrowed from the live term
/// dictionary.
pub struct IndexReader<'a> {
    index: &'a str,
    data: &'a InMemoryIndex,
    bounded_search: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum EveryValue {
    Column,
    Postings,
    Source,
}

/// Why a whole-column walk (`for_each_doc_value`, the validation
/// probe) ended early: unreadable column vs request cancellation,
/// kept distinct so callers arbitrate the cancellation (terms429
/// lot 1, §5.3) instead of answering the column 500.
pub(crate) enum ColumnWalkError {
    Read(SubfieldColumnReadError),
    Cancelled(CancelCause),
}

impl From<SubfieldColumnReadError> for ColumnWalkError {
    fn from(error: SubfieldColumnReadError) -> Self {
        Self::Read(error)
    }
}

impl From<CancelCause> for ColumnWalkError {
    fn from(cause: CancelCause) -> Self {
        Self::Cancelled(cause)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct ScoringPostingsSnapshot {
    source_epoch: u64,
    terms_build_count: u64,
    segment_count: usize,
    /// Writes sequenced but not published: they already show in the realtime
    /// liveness bits, not yet in the postings.
    pending_ops: usize,
    /// Monotonic dead-doc-id epoch: a delete-only batch changes no term
    /// dictionary and no segment count, but must still invalidate any
    /// snapshot taken before it (Lot B review P1-1).
    tombstone_epoch: u64,
}

/// Complete identity of one published generation of an index (terms429
/// lot 3 re-review P1-1): every published-state ingredient a candidate
/// selection reads — id maps, source store, postings statistics,
/// tombstones, pending writes and the mapping itself. Unlike
/// [`ScoringPostingsSnapshot`] (the scoring guarantee only, and only on
/// disk-backed indexes) this fingerprint exists for every index and
/// changes on every publication, mapping replacement or buffered
/// write, so a selection resolved under one fingerprint can be
/// validated against the generation a pinned reader actually walks:
/// equality proves nothing was published between the fingerprint and
/// the pin.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct IndexGenerationFingerprint {
    source_epoch: u64,
    id_maps_version: u64,
    generation_ordinal: u64,
    published_next_seq_no: u64,
    committed_next_seq_no: u64,
    pending_ops: u64,
    dense_epoch: u64,
    tombstone_epoch: u64,
    terms_build_count: u64,
    segment_count: usize,
    next_doc_id: u32,
    live_count: u32,
    /// Address of the live mapping allocation: a mapping replacement
    /// installs a fresh `Arc` (and rebuilds the terms, bumping
    /// `terms_build_count`), so identity plus counters cover it.
    mapping_ptr: usize,
}

/// MVP L1: the fuzzy expansions of one analysed query token — the terms of
/// the dictionary kept by the Lucene top-terms selection, each with its
/// edit distance and Lucene similarity boost. Empty `terms` = the token
/// matches nothing.
#[derive(Debug, Clone, PartialEq)]
pub struct FuzzyTokenExpansion {
    pub token: String,
    pub terms: Vec<ScoredFuzzyTerm>,
}

/// The checked reader one fuzzy clause hands its reductions: given an
/// expanded term, its ascending doc ids (`within`-restricted for the
/// production reader, the whole list for the frozen one).
type FuzzyTermReader<'a> = dyn FnMut(&str) -> Result<Vec<u32>, PostingsReadError> + 'a;

/// How one fuzzy clause's expansions become its doc set. Two functions have
/// that shape: the regime-adaptive reduction production runs
/// ([`InMemoryIndex::fuzzy_hits_from_expansions_adaptive`]) and the frozen
/// pre-lot-6b one
/// ([`InMemoryIndex::fuzzy_hits_from_expansions_checked`]) the parity tests
/// compare it to.
type FuzzyReduction = fn(
    &InMemoryIndex,
    &str,
    &[FuzzyTokenExpansion],
    bool,
    Option<&[u32]>,
    &mut FuzzyTermReader<'_>,
    &mut fuzzy_union::UnionScratch,
) -> Result<Vec<u32>, PostingsReadError>;

impl<'a> IndexReader<'a> {
    /// The name of the index this reader borrows (for error shaping).
    pub(crate) fn index_name(&self) -> &'a str {
        self.index
    }

    /// The index mapping (borrowed). Threading this avoids the separate
    /// `index_mapping` read-lock acquisition the scoring context used to
    /// take.
    pub fn mapping(&self) -> &'a IndexMapping {
        &self.data.mapping
    }

    /// Per-field scoring stats (doc count, avg doc len, norms). The `doc_len`
    /// slice is borrowed zero-copy from the live index (like
    /// [`Self::term_scoring_view`]), so no per-query allocation is paid.
    pub fn field_scoring_stats(&self, field: &str) -> Option<FieldScoringStats<'a>> {
        self.data.field_scoring_stats(field)
    }

    /// Zero-copy borrowed term stats (optimisation #7), borrowed from the
    /// live term dictionary.
    pub fn term_scoring_view(&self, field: &str, term: &str) -> TermScoringView<'a> {
        self.data.term_scoring_view(field, term)
    }

    /// Whether scoring uses the segment reader or the single RAM segment.
    pub fn postings_disk_backed(&self) -> bool {
        self.data.index.postings_disk_backed()
    }

    pub(crate) fn term_frequency_cursor(
        &self,
        field: &str,
        term: &str,
    ) -> Result<surch_index::document_index::TermFrequencyCursor<'a>, PostingsReadError> {
        #[cfg(test)]
        if consume_term_read_error_injection_for_field(field) {
            return Err(PostingsReadError::Io);
        }
        self.data.index.term_frequency_cursor(field, term)
    }

    /// The complete published-generation identity of this reader's
    /// index (see [`IndexGenerationFingerprint`]), for every index.
    pub(crate) fn generation_fingerprint(&self) -> IndexGenerationFingerprint {
        IndexGenerationFingerprint {
            source_epoch: self.data.source_store.epoch,
            id_maps_version: self.data.id_maps_version,
            generation_ordinal: self.data.generation_ordinal,
            published_next_seq_no: self.data.published_next_seq_no,
            committed_next_seq_no: self.data.committed_next_seq_no,
            pending_ops: self.data.pending_ops(),
            dense_epoch: self.data.dense_epoch,
            tombstone_epoch: self.data.index.tombstone_epoch(),
            terms_build_count: self.data.index.terms_build_count(),
            segment_count: self.data.index.segment_count(),
            next_doc_id: self.data.next_doc_id,
            live_count: self.data.live_count,
            mapping_ptr: Arc::as_ptr(&self.data.mapping) as usize,
        }
    }

    /// Match guarantees from candidate resolution apply only to the same
    /// postings snapshot. The source-store epoch distinguishes replacements
    /// of the index, and the build count tracks changes to its postings.
    pub(crate) fn scoring_postings_snapshot(&self) -> Option<ScoringPostingsSnapshot> {
        (self.postings_disk_backed() && !self.data.index.terms_dirty()).then(|| {
            ScoringPostingsSnapshot {
                source_epoch: self.data.source_store.epoch,
                terms_build_count: self.data.index.terms_build_count(),
                segment_count: self.data.index.segment_count(),
                pending_ops: match self.data.reads_published_only() {
                    true => 0,
                    false => self.data.pending_ops() as usize,
                },
                tombstone_epoch: self.data.index.tombstone_epoch(),
            }
        })
    }

    /// MVP link lot 2: for a prefix [`prefix_is_exact`] accepts, its
    /// postings (`Some(None)` when no document holds the prefix); `None`
    /// for any other prefix.
    pub fn exact_prefix_postings(
        &self,
        field: &str,
        value: &str,
    ) -> Option<Option<surch_index::document_index::PrefixSet<'a>>> {
        self.exact_prefix_postings_checked(field, value)
            .ok()
            .flatten()
    }

    /// Checked form of [`Self::exact_prefix_postings`]: outer `Ok(None)`
    /// when the prefix is not exact, `Err` when an exact prefix's postings
    /// read failed. Callers on a search path propagate that failure as a
    /// server error instead of declining to an unbounded `_source` scan
    /// (PR #29 re-review P1-4); the already-built set from candidate
    /// resolution is reused by the scoring context without a rebuild when
    /// the caller prepared one.
    pub fn exact_prefix_postings_checked(
        &self,
        field: &str,
        value: &str,
    ) -> Result<Option<Option<surch_index::document_index::PrefixSet<'a>>>, PostingsReadError> {
        if !prefix_is_exact(&self.data.mapping, field, value) {
            return Ok(None);
        }
        if prefix_in_window(&self.data.mapping, field, value) {
            // Round-7 P2: the in-window table can live on disk, and a failed
            // read of it is the typed `prefix_read_error` 500 — never the
            // panic the infallible form raises (the router's panic layer only
            // answers a generic 500).
            return Ok(Some(self.data.index.prefix_postings_checked(field, value)?));
        }
        // Out-of-bounds prefix lot: the base field's terms. Checked
        // (PR #29 review, P0): a failed read fails the whole prefix here,
        // so no partial set is ever scored as the exact match set.
        if consume_prefix_read_error_injection() {
            return Err(PostingsReadError::Io);
        }
        let set = self.data.index.term_prefix_doc_set(field, value)?;
        record_exact_prefix_construction();
        Ok(Some(Some(surch_index::document_index::PrefixSet::Terms(
            Arc::new(set),
        ))))
    }

    /// PR #29 review #14.28 (P1): the owned out-of-window exact prefix set
    /// read through this reader's borrow (see
    /// `InMemoryIndex::exact_term_prefix_set_checked`). Reading it through a
    /// reader obtained from
    /// [`AppState::with_materialized_terms_reader`] is what makes the union
    /// exact: the dictionary cannot be emptied by a write between the check
    /// and this read.
    pub fn exact_term_prefix_set_checked(
        &self,
        field: &str,
        prefix: &str,
    ) -> Result<Option<Arc<RoaringDocSet>>, PostingsReadError> {
        self.data.exact_term_prefix_set_checked(field, prefix)
    }

    /// Lot C `C1b` sous-pas 2: decode `(field, term)`'s full postings
    /// from the disk segment — the OR-match scoring arena's data source
    /// when [`Self::postings_disk_backed`] is `true`. `None` when the
    /// field/term is unknown or carries no disk coverage.
    pub fn decode_term_for_scoring(&self, field: &str, term: &str) -> Option<(Vec<u32>, Vec<u32>)> {
        self.data.index.decode_from_segment(field, term)
    }

    /// Checked form of [`Self::decode_term_for_scoring`] for the scoring
    /// context (P1-4): a resolved-but-unreadable term is
    /// [`PostingsReadError`], never a missing term scored as absent.
    #[allow(clippy::type_complexity)]
    pub fn decode_term_for_scoring_checked(
        &self,
        field: &str,
        term: &str,
    ) -> Result<Option<(Vec<u32>, Vec<u32>)>, PostingsReadError> {
        self.data.index.decode_from_segment_checked(field, term)
    }

    /// Checked form of [`Self::term_scoring_view`] (single RAM segment).
    pub fn term_scoring_view_checked(
        &self,
        field: &str,
        term: &str,
    ) -> Result<TermScoringView<'a>, PostingsReadError> {
        #[cfg(test)]
        if consume_term_read_error_injection_for_field(field) {
            return Err(PostingsReadError::Io);
        }
        self.data.term_scoring_view_checked(field, term)
    }

    /// Chantier C2 : top-K d'un `match` mono-terme en une seule lecture
    /// streamée, lu à travers le même garde partagé que le reste de la
    /// requête. `None` = déclin, la référence reprend la requête. Voir
    /// `AppState::single_term_match_topk_streamed` pour le contrat exact.
    pub(crate) fn single_term_match_topk(
        &self,
        field: &str,
        value: &str,
        limit: usize,
    ) -> Option<(Vec<(f64, u32)>, u64)> {
        AppState::single_term_match_topk_streamed(self.data, field, value, limit)
    }

    /// Internal candidate ids for an OR/AND `match` over `field`.
    /// Identical to [`AppState::documents_for_match_internal`] but reads
    /// through the shared guard.
    pub fn match_hits_internal(
        &self,
        field: &str,
        value: &str,
        require_all_terms: bool,
    ) -> Vec<u32> {
        self.data
            .match_hits_internal(field, value, require_all_terms)
    }

    /// Checked form of [`Self::match_hits_internal`] for exact paths.
    pub fn match_hits_internal_checked(
        &self,
        field: &str,
        value: &str,
        require_all_terms: bool,
    ) -> Result<Vec<u32>, PostingsReadError> {
        self.data
            .match_hits_internal_checked(field, value, require_all_terms)
    }

    pub(crate) fn candidate_tokens(&self, field: &str, value: &str, is_match: bool) -> Vec<String> {
        if is_match {
            // Match leaves keep their pre-guard semantics exactly (a raw
            // `""` is rejected here, as before the unified guard): the
            // term guard below governs TERM leaves only.
            if field.trim().is_empty() || value.is_empty() {
                return Vec::new();
            }
            normalized_terms_for_field(value, field, self.mapping())
        } else {
            accepted_term_token(field, value, self.mapping())
                .into_iter()
                .collect()
        }
    }

    pub(crate) fn restricted_term_ids(
        &self,
        field: &str,
        term: &str,
        within: Option<&[u32]>,
    ) -> Result<Vec<u32>, PostingsReadError> {
        self.data.restricted_term_ids(field, term, within)
    }

    pub(crate) fn candidate_term_cost(
        &self,
        field: &str,
        term: &str,
    ) -> Result<u64, PostingsReadError> {
        self.data.index.estimated_term_doc_freq(field, term)
    }

    pub(crate) fn candidate_term_hits(
        &self,
        field: &str,
        value: &str,
        match_all_terms: Option<bool>,
        within: Option<&[u32]>,
    ) -> Result<Vec<u32>, PostingsReadError> {
        // Lot 3 (ES 8.6.1): a term/match on an object-typed field
        // matches no document — never the serialized-object posting.
        if term_field_is_object(self.mapping(), field) {
            return Ok(Vec::new());
        }
        let terms = self.candidate_tokens(field, value, match_all_terms.is_some());
        if terms.is_empty() {
            return Ok(Vec::new());
        }
        if consume_term_read_error_injection() || consume_term_read_error_injection_for_field(field)
        {
            return Err(PostingsReadError::Io);
        }
        // Main's multi-token AND stops only when the unrestricted
        // intersection empties. Preserve which checked reads it performs.
        let restrict_after = match_all_terms == Some(true) && terms.len() > 1;
        let probe_within = if restrict_after { None } else { within };
        let mut matches: Option<Vec<u32>> = None;
        for term in terms {
            let ids = self.data.restricted_term_ids(field, &term, probe_within)?;
            matches = Some(match matches {
                None => ids,
                Some(previous) if match_all_terms == Some(true) => {
                    sorted_intersection(&previous, &ids)
                }
                Some(previous) => sorted_union(&previous, &ids),
            });
            if match_all_terms == Some(true) && matches.as_ref().is_some_and(Vec::is_empty) {
                break;
            }
        }
        let ids = matches.unwrap_or_default();
        Ok(match within {
            Some(within) if restrict_after => sorted_intersection(&ids, within),
            _ => ids,
        })
    }

    pub(crate) fn candidate_prefix_cost(&self, field: &str, value: &str) -> Option<u64> {
        let bounds = self.mapping().field(field)?.index_prefixes?;
        let normalized = normalized_term_for_field(value, field, self.mapping());
        // Only use side-table metadata. Walking base terms here would repeat
        // the prefix lookup even if an earlier clause empties the intersection.
        (!normalized.is_empty()
            && (bounds.min_chars..=bounds.max_chars).contains(&normalized.chars().count()))
        .then(|| self.data.index.prefix_postings_count(field, &normalized))
    }

    pub(crate) fn candidate_prefix_hits(
        &self,
        field: &str,
        value: &str,
        within: Option<&[u32]>,
    ) -> Result<Option<Vec<u32>>, PostingsReadError> {
        if field.trim().is_empty() || value.is_empty() {
            return Ok(None);
        }
        if let Some(bounds) = self
            .mapping()
            .field(field)
            .and_then(|mapping| mapping.index_prefixes)
        {
            let normalized = normalized_term_for_field(value, field, self.mapping());
            if (bounds.min_chars..=bounds.max_chars).contains(&normalized.chars().count()) {
                let set = self
                    .data
                    .index
                    .prefix_postings_checked(field, &normalized)?;
                return Ok(Some(
                    set.map_or_else(Vec::new, |set| intersect_prefix(&set, within)),
                ));
            }
        }
        Ok(self
            .data
            .prefix_hits_internal(field, value)
            .map(|ids| match within {
                Some(within) => sorted_intersection(&ids, within),
                None => ids,
            }))
    }

    /// MVP L1: fuzzy expansions of `(field, value)` per analysed token,
    /// read through the shared guard (scoring context). See
    /// `InMemoryIndex::fuzzy_expansions`.
    pub fn fuzzy_expansions(
        &self,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
    ) -> Result<Vec<FuzzyTokenExpansion>, PostingsReadError> {
        self.data.fuzzy_expansions(field, value, config)
    }

    /// Hydrate `_source` documents for internal ids through the shared
    /// guard. Identical to [`AppState::documents_by_internal_ids`].
    pub fn documents_by_internal_ids(&self, internal_ids: &[u32]) -> Vec<StoredDocument> {
        self.data.documents_by_internal_ids(
            self.index,
            internal_ids,
            !self.bounded_search && source_fetch_parallel_enabled(),
        )
    }

    pub(crate) fn is_live_document(&self, doc_id: u32) -> bool {
        self.data.is_live_document(doc_id)
    }

    pub(crate) fn span_source(&self, doc_id: u32) -> Option<Arc<Value>> {
        #[cfg(test)]
        SPAN_SOURCE_READS.with(|reads| reads.set(reads.get() + 1));
        let blob = self.data.blob_for_doc_id(doc_id)?;
        // The existing stored-field decoder panics on corrupt storage. Contain
        // the failure here so the search can return a shard error.
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            Arc::new(parse_source_blob(&blob, &self.data.source_store))
        }))
        .ok()
    }

    pub(crate) fn document_with_source(
        &self,
        doc_id: u32,
        source: Arc<Value>,
    ) -> Option<StoredDocument> {
        Some(StoredDocument {
            index: self.index.to_owned(),
            id: self.data.uid_for_doc_id(doc_id)?.to_string(),
            source,
        })
    }

    /// Map public ids to internal doc ids through the shared guard.
    /// Identical to [`AppState::internal_doc_ids`].
    pub fn internal_doc_ids(&self, public_ids: &[&str]) -> Vec<Option<u32>> {
        public_ids
            .iter()
            .map(|id| self.data.layered().resolve_uid(id))
            .collect()
    }

    /// MVP L1c: the documents [`AppState::documents`] would hydrate (live
    /// id with a stored `_source`), as a bitset over `[0, next_doc_id)`.
    pub(crate) fn live_doc_bitset(&self) -> DocBitSet {
        let mut set = DocBitSet::with_len(self.data.next_doc_id);
        for doc in self
            .data
            .live_doc_ids()
            .take_while(Stage::Aggregation.continuing())
        {
            if self.data.is_live_document(doc) {
                set.insert(doc);
            }
        }
        set
    }

    /// MVP L1c: `ids` restricted to the documents
    /// `documents_with_internal_ids` would hydrate, as a bitset.
    pub(crate) fn live_bitset_of(&self, ids: impl IntoIterator<Item = u32>) -> DocBitSet {
        let mut set = DocBitSet::with_len(self.data.next_doc_id);
        for doc in ids.into_iter().take_while(Stage::Aggregation.continuing()) {
            if self.data.is_live_document(doc) {
                set.insert(doc);
            }
        }
        set
    }

    /// MVP L1c: whether the index holds exactly the live documents (its
    /// live-doc count equals the id maps' one). Not the case when a batch
    /// merge stopped early: `DocumentIndex::add_documents_with_mapping_*`
    /// returns on the first document whose analysis yields a
    /// whitespace-only term (`PostingsError::EmptyTerm`), leaving the
    /// following documents of the batch out of the index while their
    /// `_source` stays readable. Doc values must not be read then.
    ///
    /// Lot M3: both counts are those of the published view, which a publish
    /// changes in one section. Pending writes show in neither, hence the first
    /// condition: a reader that raced with a write reads the documents.
    ///
    /// Dead documents the index still holds do not matter here: every walk is
    /// restricted to a set of live documents, and the term counts decline on
    /// their own ([`Self::doc_value_frequencies`]). Declining for them made
    /// each aggregation over an index with one overwrite read every matched
    /// `_source` at once.
    ///
    /// Under an explicit refresh policy pending writes are no race: the read
    /// is meant to miss them.
    pub(crate) fn index_covers_live_documents(&self) -> bool {
        (self.data.reads_published_only() || self.data.generation_is_empty())
            && self.published_index_is_complete()
    }

    /// Lot M3: whether the published index holds exactly the published live
    /// documents, whatever is pending. A publish changes both in one section,
    /// so a walk of the published columns and postings then answers what the
    /// published `_source`s would. Under a steady flow of writes something is
    /// always pending: asking for more would make every aggregation read every
    /// matched `_source` at once.
    pub(crate) fn published_index_is_complete(&self) -> bool {
        self.data.index.live_doc_count() == self.data.live_count as usize
    }

    #[cfg(test)]
    pub(crate) fn has_unpurged_dead(&self) -> bool {
        self.data.index.has_unpurged_dead()
    }

    /// MVP L1c: number of live documents the index holds.
    pub(crate) fn index_live_doc_count(&self) -> u64 {
        self.data.index.live_doc_count() as u64
    }

    /// MVP L1c: for a field of `kind` ([`Self::doc_value_kind`]), every
    /// value with the number of indexed documents carrying it, from the
    /// term metadata alone (document frequencies, no postings decoded).
    /// Equal to counting the field over every live document only when the
    /// index holds the live documents
    /// ([`Self::index_covers_live_documents`]) and no dead one: the document
    /// frequencies count those until a merge drops them, hence `None`.
    pub(crate) fn doc_value_frequencies(
        &self,
        field: &str,
        kind: DocValueKind,
    ) -> Option<(Vec<Value>, Vec<u64>)> {
        // A term whose disk encode failed has a count but no readable
        // postings (`postings_segment_skipped_terms`, 0 in steady state):
        // keep the postings walk, which sees what the queries see.
        if self.data.index.has_unpurged_dead()
            || self.data.index.postings_segment_skipped_terms() != 0
        {
            return None;
        }
        let mut values = Vec::new();
        let mut counts = Vec::new();
        for (term, count) in self.data.index.term_doc_freqs(field)? {
            Stage::Aggregation.at(counts.len()).ok()?;
            values.push(doc_values::value_from_term(&term, kind)?);
            counts.push(count);
        }
        Some((values, counts))
    }

    /// MVP L1c: whether `path` is a multi-field sub-field with a write-time
    /// column (what [`AppState::subfield_projection`] reads).
    pub(crate) fn has_subfield_column(&self, path: &str) -> bool {
        self.data.index.has_subfield_values(path)
    }

    /// Disposable health probe through the shared guard (429 lot):
    /// validate every segment declaring `field_path` exactly as
    /// [`AppState::subfield_projection`] reads it, discarding each column
    /// after its visit — no map is built or retained. `Ok(false)` iff the
    /// path has no column; a column that cannot be read back, or a code
    /// outside its dictionary, in ANY declaring segment is the same error
    /// the whole-index projection propagates, so the large matched-set
    /// general path keeps decision D3's surface while streaming only the
    /// matched documents (see `DocumentIndex::validate_subfield_column`).
    /// Read through this reader, the probe sees the same published view
    /// as the id resolution and streaming around it.
    ///
    /// Terms429 lot 1 (§5.3): the probe polls `Stage::Aggregation`
    /// before each segment materialisation, between code chunks and
    /// after each segment. A cancellation therefore stops the probe
    /// without reading later segments and returns
    /// [`ColumnWalkError::Cancelled`], distinct from the unreadable
    /// column's [`ColumnWalkError::Read`] — the caller arbitrates it
    /// through `run_search_with_context`, never as a 500.
    pub(crate) fn validate_subfield_column(
        &self,
        field_path: &str,
    ) -> Result<bool, ColumnWalkError> {
        #[cfg(test)]
        if SUBFIELD_READ_FAIL_FOR_TEST.with(std::cell::Cell::get) {
            return Err(SubfieldColumnReadError {
                field_path: field_path.to_owned(),
            }
            .into());
        }
        self.data
            .index
            .validate_subfield_column_checked(field_path, || {
                Stage::Aggregation.check().map_err(ColumnWalkError::from)
            })
    }

    /// Streaming bounded reader through the shared guard: visit
    /// `(id, value)` for every id of `ids` (ascending, deduplicated — a
    /// debug-asserted contract of the index-level iterator this wraps)
    /// that carries a stored `field_path` value, in ascending order,
    /// through one selective reader per segment for the whole call. The
    /// guard this reader borrows is held for the whole visit (the
    /// closure must only record values, never call back into
    /// `AppState`). A read error aborts with
    /// [`SubfieldColumnReadError`]; values already visited must be
    /// discarded. `Ok(false)` iff the path has no column in any segment.
    pub(crate) fn for_each_subfield_value_streaming(
        &self,
        field_path: &str,
        ids: &[u32],
        visit: impl FnMut(u32, &str),
    ) -> Result<bool, SubfieldColumnReadError> {
        #[cfg(test)]
        if SUBFIELD_READ_FAIL_FOR_TEST.with(std::cell::Cell::get) {
            return Err(SubfieldColumnReadError {
                field_path: field_path.to_owned(),
            });
        }
        #[cfg(test)]
        SUBFIELD_READS_FOR_TEST.with(|cell| cell.set(cell.get().saturating_add(1)));
        debug_assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "for_each_subfield_value_streaming expects ascending unique ids"
        );
        self.data.index.for_each_subfield_value_streaming(
            field_path,
            |start, end| {
                let lo = ids.partition_point(|id| *id < start);
                let hi = ids.partition_point(|id| *id < end);
                hi - lo
            },
            ids.iter().copied(),
            visit,
        )
    }

    #[cfg(test)]
    pub(crate) fn document_index_for_test(&self) -> &DocumentIndex {
        &self.data.index
    }

    #[cfg(test)]
    pub(crate) fn value_kinds_unknown_for_test(&self) -> bool {
        self.data.value_kinds.is_unknown()
    }

    pub(crate) fn every_value(&self, field: &str) -> EveryValue {
        // Fix3 P1 (relecture fix2) : meme priorite litterale que
        // `resolve_field` — un champ vise resolu `object` (litterale
        // masquant le multi-champ comprise) n'est jamais servi par la
        // colonne du multi-champ ; `Source` decline vers le general.
        if term_field_is_object(self.mapping(), field) {
            return EveryValue::Source;
        }
        let mapping = self.mapping();
        let Some((parent, sub)) = mapping.doc_values_subfield(field) else {
            return EveryValue::Column;
        };
        if !sub
            .index_analyzer(mapping.analysis())
            .postings_hold_every_value()
        {
            return EveryValue::Source;
        }
        // A merge can hide missing statistics from legacy segments.
        if !self.data.value_kinds.is_unknown()
            && !sub.norms_enabled()
            && self.data.index.subfield_is_single_valued(parent, field)
        {
            return EveryValue::Column;
        }
        EveryValue::Postings
    }

    pub(crate) fn subfield_lists_servable(
        &self,
        field: &str,
        matched: &DocBitSet,
        max_build_docs: u32,
    ) -> bool {
        self.data.index.subfield_lists_servable(
            field,
            |start, end| matched.count_in(start, end),
            max_build_docs,
        )
    }

    /// What counts `field` over `matched` without `_source` and without
    /// walking its postings, or `None`.
    pub(crate) fn subfield_lists(
        &self,
        field: &str,
        matched: &DocBitSet,
        max_build_docs: u32,
    ) -> Result<Option<SubfieldLists<'a>>, crate::OpenSearchError> {
        #[cfg(test)]
        if consume_term_read_error_injection_for_field(field) {
            return Err(self.lists_error(
                field,
                SubfieldExtrasError::Postings {
                    term: String::new(),
                    cause: PostingsReadError::Io,
                },
            ));
        }
        let index: &'a DocumentIndex = &self.data.index;
        let count_in = |start, end| matched.count_in(start, end);
        index
            .subfield_lists(field, count_in, max_build_docs)
            .map_err(|error| self.lists_error(field, error))
    }

    pub(crate) fn listed_value_counts(
        &self,
        field: &str,
        lists: &SubfieldLists<'_>,
        matched: &DocBitSet,
    ) -> Result<Vec<(String, u64)>, crate::OpenSearchError> {
        lists
            .count(
                matched.iter(),
                |id| matched.contains(id),
                |start, end| matched.count_in(start, end),
            )
            .map_err(|error| self.lists_error(field, error))
    }

    fn lists_error(&self, field: &str, error: SubfieldExtrasError) -> crate::OpenSearchError {
        match error {
            SubfieldExtrasError::Column(error) => {
                crate::search::keyword_column_error(self.index, &error)
            }
            SubfieldExtrasError::Postings { term, cause } => {
                crate::search::term_read_error(self.index, field, &term, cause)
            }
            SubfieldExtrasError::Cancelled(cause) => cause.into(),
        }
    }

    /// MVP L1c: how the values of the top-level field `field` rebuild from
    /// its index terms, when they provably do: a mapped scalar type indexed
    /// one term per value (no `index_prefixes`), and every indexed value of
    /// one JSON kind that round-trips through its term
    /// ([`doc_values::FieldValueKinds`]).
    pub(crate) fn doc_value_kind(&self, field: &str) -> Option<DocValueKind> {
        let mapping = self.data.mapping.field(field)?;
        if !doc_values::is_doc_value_type(mapping.field_type) || mapping.index_prefixes.is_some() {
            return None;
        }
        self.data.value_kinds.kind(field)
    }

    /// MVP L1c: call `visit(doc, ordinal)` for every document of `matched`
    /// carrying a value of `field`, reading the sub-field column
    /// (`kind == None`) or the field's term dictionary x postings
    /// (`Some(kind)`, from [`Self::doc_value_kind`]). Returns the value of
    /// each ordinal, or `None` when a term does not rebuild a value (the
    /// caller then keeps the `_source` path).
    ///
    /// Round-4 P0-1: postings are read through
    /// [`DocumentIndex::term_doc_ids_checked`]; a failed read is the
    /// Elasticsearch-shaped 500 ([`crate::search::term_read_error`]),
    /// never the partial posting list the lossy form substitutes —
    /// counting the surviving terms would answer a partial bucket
    /// with HTTP 200.
    pub(crate) fn for_each_doc_value(
        &self,
        field: &str,
        kind: Option<DocValueKind>,
        matched: &DocBitSet,
        mut visit: impl FnMut(u32, u32),
    ) -> Result<Option<Vec<Value>>, crate::OpenSearchError> {
        let mut values: Vec<Value> = Vec::new();
        match kind {
            None => {
                #[cfg(test)]
                if SUBFIELD_READ_FAIL_FOR_TEST.with(std::cell::Cell::get) {
                    return Err(crate::search::keyword_column_error(
                        self.index,
                        &surch_index::document_index::SubfieldColumnReadError {
                            field_path: field.to_owned(),
                        },
                    ));
                }
                let mut ordinals: HashMap<String, u32> = HashMap::new();
                // PR #32 round 3 gate on the matched set size: SMALL
                // sets (at most `SMALL_MATCHED_SET_MAX`) stream the
                // matched ids through the selective reader — only the
                // values of matched documents are interned here (a
                // value outside the matched set never enters
                // `ordinals`/`values`), codes are read in capped
                // blocks and dictionary entries per distinct matched
                // code, never a rebuild of a touched segment's whole
                // dictionary before filtering (a 509-document result
                // over a 28.9 M segment costs O(matched), not
                // O(segment)). The lookup probes with the borrowed
                // `&str` first, so a repeated value costs no
                // per-document allocation. Fallible: a spilled column
                // that cannot be read back — or a code outside the
                // dictionary — is the ES-shaped 500 below, never a
                // partial bucket. Visits arrive in ascending doc order.
                //
                // LARGE sets keep main's walk exactly: the local
                // code -> global ordinal mapping is built once per
                // dictionary entry (integer lookups per document, no
                // string hash per document).
                if matched.count() <= crate::search::SMALL_MATCHED_SET_MAX {
                    let found = self
                        .data
                        .index
                        .for_each_subfield_value_streaming(
                            field,
                            |start, end| matched.count_in(start, end) as usize,
                            matched.iter().take_while(Stage::Aggregation.continuing()),
                            |doc, value| {
                                let ordinal = match ordinals.get_mut(value) {
                                    Some(ordinal) => *ordinal,
                                    None => {
                                        let ordinal = values.len() as u32;
                                        ordinals.insert(value.to_owned(), ordinal);
                                        values.push(Value::String(value.to_owned()));
                                        ordinal
                                    }
                                };
                                visit(doc, ordinal);
                            },
                        )
                        .map_err(|error| crate::search::keyword_column_error(self.index, &error))?;
                    return Ok(found.then_some(values));
                }
                let walked = self.data.index.for_each_subfield_column(
                    field,
                    |start, end| matched.any_in(start, end),
                    |doc_base, column| -> Result<(), ColumnWalkError> {
                        let mut codes: Vec<u32> = Vec::new();
                        for value in column.dict() {
                            Stage::Aggregation.at(codes.len())?;
                            let ordinal = *ordinals.entry(value.to_string()).or_insert_with(|| {
                                values.push(Value::String(value.to_string()));
                                (values.len() - 1) as u32
                            });
                            codes.push(ordinal);
                        }
                        for (local, &code) in column.codes().iter().enumerate() {
                            Stage::Aggregation.at(local)?;
                            if code == surch_index::document_index::SubfieldColumn::ABSENT {
                                continue;
                            }
                            let doc = doc_base + local as u32;
                            if matched.contains(doc) {
                                let Some(&ordinal) = codes.get(code as usize) else {
                                    let field_path = field.to_owned();
                                    return Err(SubfieldColumnReadError { field_path }.into());
                                };
                                visit(doc, ordinal);
                            }
                        }
                        #[cfg(test)]
                        SUBFIELD_CODES_SCANNED_FOR_TEST.with(|cell| {
                            cell.set(cell.get().saturating_add(column.codes().len() as u64));
                        });
                        Ok(())
                    },
                );
                let found = walked.map_err(|error| match error {
                    ColumnWalkError::Read(error) => {
                        crate::search::keyword_column_error(self.index, &error)
                    }
                    ColumnWalkError::Cancelled(cause) => cause.into(),
                })?;
                Ok(found.then_some(values))
            }
            Some(kind) => {
                let terms = self.data.index.range_terms(
                    field,
                    std::ops::Bound::Unbounded,
                    std::ops::Bound::Unbounded,
                );
                for term in terms {
                    Stage::Aggregation.at(values.len())?;
                    let Some(value) = doc_values::value_from_term(&term, kind) else {
                        return Ok(None);
                    };
                    let ordinal = values.len() as u32;
                    values.push(value);
                    if consume_term_read_error_injection()
                        || consume_term_read_error_injection_for_field(field)
                    {
                        return Err(crate::search::term_read_error(
                            self.index,
                            field,
                            &term,
                            PostingsReadError::Io,
                        ));
                    }
                    let docs =
                        self.data
                            .index
                            .term_doc_ids_checked(field, &term)
                            .map_err(|error| {
                                crate::search::term_read_error(self.index, field, &term, error)
                            })?;
                    for (i, doc) in docs.into_iter().enumerate() {
                        if i > 0 {
                            Stage::Aggregation.at(i)?;
                        }
                        if matched.contains(doc) {
                            visit(doc, ordinal);
                        }
                    }
                }
                Ok(Some(values))
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum AliasActionError {
    #[error("index [{0}] missing")]
    IndexMissing(String),
    #[error(transparent)]
    Persist(#[from] PersistError),
}

/// One action of a `POST /_aliases` batch, applied atomically by
/// [`AppState::apply_alias_actions`].
#[derive(Debug, Clone)]
pub enum AliasActionOp {
    Add {
        index: String,
        alias: String,
        definition: Value,
    },
    /// `index` may be an index pattern (`*`, `deces-*`).
    Remove {
        index: String,
        alias: String,
    },
    RemoveIndex {
        index: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub enum DocumentWriteOperation {
    Index {
        index: String,
        id: String,
        source: Value,
    },
    Create {
        index: String,
        id: String,
        source: Value,
    },
    CreateWithGeneratedId {
        index: String,
        source: Value,
    },
    Update {
        index: String,
        id: String,
        change: DocumentUpdate,
    },
    Delete {
        index: String,
        id: String,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct DocumentUpdate {
    pub doc: serde_json::Map<String, Value>,
    /// The document an upsert would create: the request's explicit `upsert`
    /// body, or `doc` itself under `doc_as_upsert`.
    pub upsert: Option<serde_json::Map<String, Value>>,
    /// `doc_as_upsert: true`. Kept apart from an explicit `upsert` because
    /// Elasticsearch's request validation words the two rejections
    /// differently when they meet a condition.
    pub doc_as_upsert: bool,
    pub detect_noop: bool,
}

/// Elasticsearch 7 primary term. Surch runs one primary that is never
/// promoted, so every document lives in term 1 and
/// `if_primary_term=1` is the only term a conditional write accepts.
pub const PRIMARY_TERM: u64 = 1;

/// [`PRIMARY_TERM`] as the signed value a request compares with:
/// Elasticsearch reads `if_primary_term` as a Java `long`.
const PRIMARY_TERM_SIGNED: i64 = PRIMARY_TERM as i64;

/// Elasticsearch 7 conditional write (`if_seq_no` + `if_primary_term`):
/// the write applies only if the live document still carries this exact
/// sequence number and primary term. Both halves are signed longs, exactly
/// as the REST layer and the `_bulk` metadata read them, so the unassigned
/// sentinels a caller may spell out (`-2`, `0`) never match a live
/// revision.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ConditionalWrite {
    pub seq_no: i64,
    pub primary_term: i64,
}

impl ConditionalWrite {
    /// `current` is the live document's revision, `None` when the document
    /// does not exist (a document that never existed and a deleted one look
    /// the same to Elasticsearch: the version map keeps a tombstone with no
    /// sequence number a client can compare with).
    fn is_satisfied_by(self, current: Option<DocumentRevision>) -> bool {
        self.primary_term == PRIMARY_TERM_SIGNED
            && current.is_some_and(|current| {
                u64::try_from(self.seq_no).is_ok_and(|seq_no| seq_no == current.seq_no)
            })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DocumentWriteOutcome {
    Created,
    Updated,
    Deleted,
    NotFound,
    Noop,
}

impl DocumentWriteOutcome {
    pub(crate) fn status(self) -> u16 {
        match self {
            Self::Created => 201,
            Self::NotFound => 404,
            Self::Updated | Self::Deleted | Self::Noop => 200,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentWriteError {
    VersionConflict {
        version: u64,
    },
    /// Elasticsearch 7 `if_seq_no` / `if_primary_term` compare-and-set
    /// rejected the write.
    SequenceConflict {
        required: ConditionalWrite,
        /// Revision of the live document the condition was compared with;
        /// `None` when no document existed.
        current: Option<DocumentRevision>,
    },
    DocumentMissing,
    IndexMissing,
    /// The `_source` could not be stored, usually on a full disk. Nothing of
    /// the write was applied.
    Storage {
        reason: String,
    },
}

impl DocumentWriteError {
    /// Elasticsearch 7 error type, HTTP status and reason text. The REST
    /// error body and the `_bulk` item both render them, so a client reads
    /// the same words whichever route carried the write.
    pub(crate) fn es_error(&self, index: &str, id: &str) -> (&'static str, u16, String) {
        match self {
            Self::VersionConflict { version } => (
                "version_conflict_engine_exception",
                409,
                format!(
                    "[{id}]: version conflict, document already exists (current version [{version}])"
                ),
            ),
            Self::SequenceConflict { required, current } => (
                "version_conflict_engine_exception",
                409,
                match current {
                    Some(current) => format!(
                        "[{id}]: version conflict, required seqNo [{}], primary term [{}]. \
                         current document has seqNo [{}] and primary term [{PRIMARY_TERM}]",
                        required.seq_no, required.primary_term, current.seq_no
                    ),
                    None => format!(
                        "[{id}]: version conflict, required seqNo [{}], primary term [{}]. \
                         but no document was found",
                        required.seq_no, required.primary_term
                    ),
                },
            ),
            Self::DocumentMissing => (
                "document_missing_exception",
                404,
                format!("[_doc][{id}]: document missing"),
            ),
            Self::IndexMissing => (
                "index_not_found_exception",
                404,
                format!("no such index [{index}]"),
            ),
            Self::Storage { reason } => (
                "i_o_exception",
                500,
                format!("[{id}]: could not store the document: {reason}"),
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DocumentWriteResult {
    Applied {
        index: String,
        id: String,
        outcome: DocumentWriteOutcome,
        revision: DocumentRevision,
    },
    Failed {
        index: String,
        id: String,
        error: DocumentWriteError,
    },
}

fn merge_document_fields(
    source: &mut serde_json::Map<String, Value>,
    patch: serde_json::Map<String, Value>,
) -> bool {
    use serde_json::map::Entry;
    let mut changed = false;
    for (name, value) in patch {
        match source.entry(name) {
            Entry::Vacant(entry) => {
                entry.insert(value);
                changed = true;
            }
            Entry::Occupied(mut entry) => match (entry.get_mut(), value) {
                (Value::Object(old), Value::Object(nested)) => {
                    changed |= merge_document_fields(old, nested)
                }
                (old, value) if *old != value => {
                    *old = value;
                    changed = true;
                }
                _ => {}
            },
        }
    }
    changed
}

#[cfg(test)]
mod generated_document_id_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn generated_id_skips_existing_and_later_explicit_ids() {
        let state = AppState::default();
        state.index_document("products", "existing", json!({"title": "existing"}));
        let mut candidates = ["existing", "explicit", "available"].into_iter();
        let results = state.apply_document_writes_with_id_generator(
            vec![
                DocumentWriteOperation::CreateWithGeneratedId {
                    index: "products".into(),
                    source: json!({"title": "generated"}),
                },
                DocumentWriteOperation::Create {
                    index: "products".into(),
                    id: "explicit".into(),
                    source: json!({"title": "explicit"}),
                },
            ],
            || candidates.next().expect("an available ID").to_owned(),
        );
        assert_eq!(
            results,
            [("available", 1), ("explicit", 2)].map(|(id, seq_no)| DocumentWriteResult::Applied {
                index: "products".into(),
                id: id.into(),
                outcome: DocumentWriteOutcome::Created,
                revision: DocumentRevision { version: 1, seq_no },
            }),
        );
        for (id, title) in [
            ("existing", "existing"),
            ("explicit", "explicit"),
            ("available", "generated"),
        ] {
            assert_eq!(
                state.get_document("products", id),
                Some(json!({"title": title}))
            );
        }
    }
}

/// L2: the single term a term-level query (`term`, `prefix`) looks up —
/// the keyword normalizer (or the value verbatim) on keyword fields,
/// including multi-field sub-fields such as `NOM.raw`.
fn normalized_term_for_field(value: &str, field: &str, mapping: &IndexMapping) -> String {
    mapping.term_query_value(field, value)
}

/// The raw-value guard shared by every `term`/`terms` acceptance path
/// (postings lookups, candidate tokens, leapfrog conjunctions and both
/// `_source` predicates): a blank field name or a raw empty value is
/// rejected — even when an exotic normalizer would analyse `""` to a
/// token — while a raw non-empty value is accepted whatever it
/// normalizes to.
pub(crate) fn term_raw_value_accepted(field: &str, raw_value: &str) -> bool {
    !field.trim().is_empty() && !raw_value.is_empty()
}

/// The token a `term`/`terms` query addresses on `field`, under
/// [`term_raw_value_accepted`]: `None` for a rejected raw value,
/// otherwise the normalized term — which may be `""` (e.g. `" "` under
/// a `trim` normalizer), addressing the synthesized `""` posting of an
/// empty keyword value instead of being rejected for normalizing empty.
pub(crate) fn accepted_term_token(
    field: &str,
    raw_value: &str,
    mapping: &IndexMapping,
) -> Option<String> {
    if !term_raw_value_accepted(field, raw_value) {
        return None;
    }
    if let Some(resolved) = mapping.resolve_field(field) {
        if resolved.field_type.is_integer() {
            return surch_index::mapping::integer_query_term(resolved.field_type, raw_value);
        }
    }
    Some(normalized_term_for_field(raw_value, field, mapping))
}

/// L2: the terms a full-text query (`match` & co) looks up — the field's ES
/// search analysis (`search_analyzer`, custom chains from
/// `settings.analysis`, the keyword normalizer for keyword fields and
/// sub-fields, `standard` by default for text).
fn normalized_terms_for_field(value: &str, field: &str, mapping: &IndexMapping) -> Vec<String> {
    mapping.search_terms(field, value)
}

pub(crate) fn indexed_fields_for_document(
    document: &Value,
    mapping: &IndexMapping,
) -> Vec<(String, String)> {
    let Some(object) = document.as_object() else {
        return Vec::new();
    };

    object
        .iter()
        .flat_map(|(name, value)| {
            let values = scalar_values(value, mapping, name);
            values.into_iter().map(move |value| (name.clone(), value))
        })
        .collect()
}

/// Whether `field` resolves to a mapping of type `object` (lot 3,
/// ES 8.6.1 oracle 5/0/3): such a field carries no index term for
/// the whole object — only its sub-fields exist — so the guarded
/// entry points (`candidate_term_hits`, the `documents_for_term*`
/// forms, `_count`'s term/conjunction counts, a TERM clause of
/// `conjunction_leapfrog`, fuzzy expansions, and the scorer's term
/// leaves) decline the serialized-object posting the indexer wrote
/// (`scalar_values` below) instead of serving it, exactly as the
/// `_source` predicate declines it in `index_terms_for_source`.
/// The indexer posting stays (non-object fields keep the cde2252
/// alignment). Unguarded `match`-only conjunction helpers keep
/// their pre-lot-3 behaviour and are not covered by this predicate.
pub(crate) fn term_field_is_object(mapping: &IndexMapping, field: &str) -> bool {
    mapping
        .resolve_field(field)
        .is_some_and(|resolved| resolved.field_type == FieldType::Object)
}

pub(crate) fn scalar_values(document: &Value, mapping: &IndexMapping, field: &str) -> Vec<String> {
    match document {
        Value::String(value) => vec![value.clone()],
        Value::Number(value) => vec![value.to_string()],
        Value::Bool(value) => vec![value.to_string()],
        Value::Array(values) => values
            .iter()
            .flat_map(|value| scalar_values(value, mapping, field))
            .collect(),
        Value::Object(value) if mapping.field(field).is_some() => {
            serde_json::to_string(value).map_or_else(|_| Vec::new(), |encoded| vec![encoded])
        }
        Value::Object(_) => Vec::new(),
        Value::Null => Vec::new(),
    }
}

/// Every distinct stored value of the sub-field `path` in `source`.
/// `None` when `path` is not a declared sub-field with doc values.
pub(crate) fn distinct_subfield_values(
    source: &Value,
    path: &str,
    mapping: &IndexMapping,
) -> Option<BTreeSet<String>> {
    let (parent, sub) = mapping.doc_values_subfield(path)?;
    let Some(value) = source.as_object().and_then(|object| object.get(parent)) else {
        return Some(BTreeSet::new());
    };
    Some(
        scalar_values(value, mapping, parent)
            .iter()
            .filter_map(|scalar| stored_subfield_value(sub, scalar, mapping.analysis()))
            .collect(),
    )
}

impl AppState {
    /// Pin the published view for a scroll, once the pending writes are
    /// published: a read-lock-only `Arc` clone of the index, the id layers and
    /// the `dead` bits, all shared by COW.
    pub(crate) fn scroll_snapshot(
        &self,
        indices: &[String],
    ) -> Result<Self, crate::OpenSearchError> {
        for name in indices {
            if self.reads_published_only(name) {
                continue;
            }
            self.publish_pending(name)
                .map_err(|_| crate::OpenSearchError::internal_server_error())?;
        }
        self.pin_published_view(indices)
    }

    /// Pin one published generation as a private view for the terms429
    /// lot 3 pinned general fallback (D1): the returned state shares
    /// nothing mutable with the live store — its writer is isolated, so
    /// writes published on the live index while it resolves cannot leak
    /// into its reads. The live store lock is released before this
    /// returns. Absent index: the 404 of [`Self::pin_published_view`].
    pub(crate) fn pinned_general_view(
        &self,
        indices: &[String],
    ) -> Result<Self, crate::OpenSearchError> {
        self.pin_published_view(indices)
    }

    fn pin_published_view(&self, indices: &[String]) -> Result<Self, crate::OpenSearchError> {
        let store = self.store.read().expect("state lock");
        let mut snapshot = MemoryStore::default();
        for name in indices {
            let data = store
                .indices
                .get(name)
                .ok_or_else(|| crate::OpenSearchError::index_not_found(name))?;
            snapshot
                .indices
                .insert(name.clone(), data.scroll_view(data.index.clone()));
        }
        drop(store);
        Ok(Self {
            store: Arc::new(RwLock::new(snapshot)),
            elastic_product_compat: self.elastic_product_compat,
            bounded_search: self.bounded_search,
            phase_metrics: self.phase_metrics,
            ..Self::default()
        })
    }

    /// Charge this private view before executing page one. The first
    /// reader measures a sealed generation outside the live store lock.
    pub(crate) fn charge_scroll(
        &self,
        app: &AppState,
        index: &str,
        request_bytes: usize,
    ) -> Result<(), crate::OpenSearchError> {
        let mut snapshot = self.store.write().expect("snapshot lock");
        let table = &app.scroll_table;
        for data in snapshot.indices.values() {
            data.scroll_generation
                .allocations
                .get_or_init(|| data.scroll_allocations(true));
        }
        let live = app.store.read().expect("state lock");
        let mut charges = vec![table.charge(
            index,
            4096u64.saturating_add((request_bytes as u64).saturating_mul(16)),
        )?];
        for (name, data) in &snapshot.indices {
            charges.push(table.charge(name, 4096 + name.len() as u64 * 2)?);
            table.pin_allocations(
                name,
                data.scroll_generation.allocations.get().unwrap(),
                &live.live_allocations(name),
                &mut charges,
            )?;
        }
        snapshot.scroll_charges = charges;
        Ok(())
    }

    pub(crate) fn search_executor(&self) -> &crate::search_executor::SearchExecutor {
        self.search_executor
            .get_or_init(crate::search_executor::SearchExecutor::from_env)
    }

    /// Start draining search work during HTTP graceful shutdown.
    pub fn refuse_waiting_searches(&self) {
        if let Some(executor) = self.search_executor.get() {
            executor.refuse_waiting_searches();
        }
    }

    #[cfg(test)]
    pub(crate) fn set_search_executor_for_test(
        &self,
        executor: crate::search_executor::SearchExecutor,
    ) {
        assert!(self.search_executor.set(executor).is_ok());
    }

    pub(crate) fn bulk_executor(&self) -> &crate::bulk_executor::BulkExecutor {
        self.bulk_executor
            .get_or_init(crate::bulk_executor::BulkExecutor::from_env)
    }

    #[cfg(test)]
    pub(crate) fn set_bulk_executor_for_test(&self, executor: crate::bulk_executor::BulkExecutor) {
        assert!(self.bulk_executor.set(executor).is_ok());
    }

    /// Select ES8 product headers and typeless document envelopes together.
    pub fn with_elastic_product_compat(mut self, enabled: bool) -> Self {
        self.elastic_product_compat = enabled;
        self
    }

    pub(crate) fn document_type(&self) -> Option<&'static str> {
        (!self.elastic_product_compat).then_some("_doc")
    }

    /// The admitted search already has its own worker. Keep top-K hydration
    /// on that worker even when in-process benchmarks opt into parallel fetch.
    pub(crate) fn for_bounded_search(&self) -> Self {
        Self {
            bounded_search: true,
            ..self.clone()
        }
    }

    /// Lot 0b: attribute every search phase to the path that ran it, whatever
    /// `SURCH_PHASE_METRICS` says. Test-only: it lets one test observe the
    /// attribution and another observe the production path, in parallel, in
    /// the same process.
    #[cfg(test)]
    pub(crate) fn for_phase_metrics(&self, attribution: bool) -> Self {
        Self {
            phase_metrics: attribution,
            ..self.clone()
        }
    }

    /// Whether the searches of this state attribute their phases. ONE field
    /// read per search; `false` on every production build.
    pub(crate) fn phase_metrics(&self) -> bool {
        self.phase_metrics
    }

    pub fn search_cache_get(&self, index: &str, key: u64) -> Option<(Vec<u8>, bool)> {
        let cache = self
            .search_cache
            .read()
            .expect("search cache lock should not be poisoned");
        cache
            .get(index)
            .and_then(|entry| entry.entries.get(&key))
            .map(|entry| (entry.bytes.clone(), entry.direct_must_fused))
    }

    /// Pin the identity of the cache on a miss, before reading any documents.
    /// Invalidation drops the map entry, even on delete and recreate. A
    /// pending publisher keeps only its token alive, never the cached bytes.
    pub(crate) fn search_cache_generation(&self, index: &str) -> Arc<()> {
        if let Some(entry) = self
            .search_cache
            .read()
            .expect("search cache lock")
            .get(index)
        {
            return entry.generation.clone();
        }
        let mut cache = self.search_cache.write().expect("search cache lock");
        // A competing first miss may have installed it during the upgrade.
        if let Some(entry) = cache.get(index) {
            return entry.generation.clone();
        }
        let entry = IndexSearchCache::default();
        let token = entry.generation.clone();
        cache.insert(index.to_owned(), entry);
        token
    }

    pub(crate) fn search_cache_put(
        &self,
        index: &str,
        generation: &Arc<()>,
        key: u64,
        bytes: Vec<u8>,
        direct_must_fused: bool,
        context: &ExecutionContext,
    ) {
        let mut cache = self
            .search_cache
            .write()
            .expect("search cache lock should not be poisoned");
        let Some(entry) = cache.get_mut(index) else {
            return;
        };
        // A disconnect can arrive during serialization or while waiting
        // for the write lock. Arbitrate completion here, atomically with
        // respect to cancellation, before making any cache entry visible.
        // Fix3 P1: the deferred lock is held across the finish CAS, the
        // abandonment check, the insertion and the rollback
        // registration — the same lock order as the scroll publication
        // (service lock, then deferred). A concurrent Drop either
        // settles first (the abandoned check below stands this
        // publication down) or blocks in `take_deferred` until the
        // rollback is registered and then runs it; it can no longer
        // empty the deferred vecs and lose a late registration.
        if !Arc::ptr_eq(&entry.generation, generation) {
            return;
        }
        let mut deferred = context.lock_deferred_delivery();
        if context.finish().is_err() {
            return;
        }
        #[cfg(test)]
        crate::search_executor::pause_after_finish_if_armed();
        if context.is_abandoned() {
            return;
        }
        #[cfg(test)]
        crate::search_executor::pause_after_abandoned_check_if_armed();
        let armed = deferred.is_armed();
        entry.next_insertion += 1;
        let insertion = entry.next_insertion;
        let abandoned = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let value = SearchCacheEntry {
            bytes,
            direct_must_fused,
            insertion,
            abandoned: abandoned.clone(),
        };
        let previous = entry.entries.insert(key, value);
        if previous.is_none() {
            entry.order.push_back(key);
            // Accepted eviction semantics (fix4 P2): inserting a
            // new key at capacity evicts the oldest entry, and
            // rolling this insertion back removes only its own key
            // — the evicted entry is not restored. The eviction
            // stands exactly as it would for a delivered insertion;
            // what abandonment must never leave behind is the
            // abandoned entry itself, which the rollback below
            // removes.
            while entry.entries.len() > SEARCH_CACHE_CAPACITY {
                if let Some(oldest) = entry.order.pop_front() {
                    entry.entries.remove(&oldest);
                } else {
                    break;
                }
            }
        }
        // Executor path: this publication is optimistic like the
        // scroll rotation — if the handler future is dropped before
        // a poll reads the response, undo exactly this insertion:
        // remove it when nothing replaced it since, or restore the
        // entry it replaced (chosen cache semantics: a rolled-back
        // publication leaves the cache as it was before it, so a
        // previously delivered entry is not lost). An entry another
        // request has since inserted under the same key — even with
        // byte-identical content — is a different insertion and
        // stays. The replacement arm registers a rollback too. A
        // restored `previous` is refused when its own insertion was
        // abandoned in the meantime (fix4 P1 successive abandons):
        // A inserts, B replaces A, A abandoned (no-op against B),
        // B abandoned — restoring A would republish an entry whose
        // request is gone and whose rollback already settled.
        if armed {
            let cache = self.search_cache.clone();
            let index = index.to_owned();
            let generation = generation.clone();
            deferred.defer_rollback(Box::new(move || {
                let mut cache = cache
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                if let Some(entry) = cache.get_mut(&index) {
                    if !Arc::ptr_eq(&entry.generation, &generation) {
                        return;
                    }
                    // This insertion's request was abandoned: mark
                    // it before anything else so a replacement's
                    // later rollback cannot resurrect it via
                    // `previous` (fix4 P1).
                    abandoned.store(true, std::sync::atomic::Ordering::Relaxed);
                    let mine = entry
                        .entries
                        .get(&key)
                        .is_some_and(|current| current.insertion == insertion);
                    if mine {
                        match previous {
                            Some(previous)
                                if !previous
                                    .abandoned
                                    .load(std::sync::atomic::Ordering::Relaxed) =>
                            {
                                entry.entries.insert(key, previous);
                                if !entry.order.contains(&key) {
                                    entry.order.push_back(key);
                                }
                            }
                            _ => {
                                entry.entries.remove(&key);
                                entry.order.retain(|queued| *queued != key);
                            }
                        }
                    }
                }
            }));
        }
    }

    fn invalidate_search_cache(&self, index: &str) {
        let mut cache = self
            .search_cache
            .write()
            .expect("search cache lock should not be poisoned");
        cache.remove(index);
    }

    // Acquire in catalog -> store order for changes to names or aliases,
    // including implicit creation and refresh (which rewrites ALIASES).
    // Once the writer owns the store, publication cannot take its initial
    // read snapshot until this mutation is complete.
    fn catalog_write(&self) -> StoreWrite<'_> {
        let _gate = self.catalog.lock().expect("catalog lock");
        StoreWrite {
            store: self.store.write().expect("state lock"),
            table: &self.scroll_table,
        }
    }

    pub fn create_index(
        &self,
        index: &str,
        mapping: Option<IndexMapping>,
        settings: Value,
        aliases: BTreeMap<String, Value>,
    ) {
        self.try_create_index(index, mapping, settings, aliases)
            .expect("index creation failed");
    }

    pub(crate) fn try_create_index(
        &self,
        index: &str,
        mapping: Option<IndexMapping>,
        settings: Value,
        aliases: BTreeMap<String, Value>,
    ) -> Result<(), PersistError> {
        // An index that is already there is committed again: nobody may be
        // writing, sealing or publishing it. A new one has nothing to drain.
        let mut store = self.commit_write(index);
        if store.indices.contains_key(index) {
            store.persist_index(index)?;
            return store.persist_aliases();
        }
        if let Some(data_dir) = &store.data_dir {
            data_dir.ensure_writable()?;
        }
        let previous = store.aliases.clone();
        create_index_if_missing(
            &mut store,
            index,
            mapping.unwrap_or_default(),
            settings,
            aliases,
        );
        // MVP L6: an explicitly created index (and its aliases) is durable
        // from the moment the call returns, even before any document.
        if let Err(error) = store
            .persist_index(index)
            .and_then(|()| store.persist_aliases())
        {
            store.aliases = previous;
            store.indices.remove(index);
            store.remove_persisted_index(index);
            return Err(error);
        }
        drop(store);
        self.schedule_refreshes();
        // Empty index, but seed the gauges at zero so the scrape advertises
        // the index from the moment it exists rather than only after the
        // first write.
        refresh_memory_gauges(self, index);
        Ok(())
    }

    /// Lot C `C1b` sous-pas 2 test/ops hook: pin `index`'s disk-backed
    /// postings read path independently of the process-wide
    /// `SURCH_POSTINGS_DISK` env flag (`postings_disk_enabled` in
    /// `surch_index::postings`, latched for the process's lifetime by its
    /// `OnceLock` — a single test binary cannot flip it mid-run). MUST be
    /// called before any document is indexed into `index`: the override
    /// only takes effect at the next `PostingsBuilder::build_with_disk_flag`
    /// call (the next materialize/`_refresh`), and does not retroactively
    /// convert an already-built `TermDictionary`'s RAM/disk layout. See
    /// `crates/surch-api/tests/postings_disk_parity.rs` for the flag-ON ==
    /// flag-OFF parity gate this unlocks. No-op if `index` does not exist.
    pub fn set_postings_disk_enabled(&self, index: &str, enabled: bool) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            Arc::make_mut(&mut data.index).set_postings_disk_enabled(enabled);
        }
    }

    /// Plan segments S2 test/ops hook: pin `index`'s flush-by-budget
    /// threshold independently of the process-wide `SURCH_FLUSH_BUDGET_BYTES`
    /// env var (same `OnceLock`-cannot-flip-mid-run rationale as
    /// [`Self::set_postings_disk_enabled`]). `Some(bytes)` forces that
    /// exact budget (used by parity tests to force real multi-segment
    /// indexing deterministically in-process); `None` forces "no budget"
    /// (mono-segment) regardless of the env var. No-op if `index` does
    /// not exist.
    pub fn set_flush_budget_bytes_override(&self, index: &str, budget: Option<u64>) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            Arc::make_mut(&mut data.index).set_flush_budget_bytes_override(budget);
            data.writer.force_flush_budget(budget);
        }
    }

    /// Plan segments S3 test/ops hook: pin `index`'s tiered-merge fan-in
    /// independently of the process-wide `SURCH_MERGE_FANIN` env var (same
    /// `OnceLock`-cannot-flip-mid-run rationale as
    /// [`Self::set_flush_budget_bytes_override`]). `0` forces "merge
    /// disabled" (used by parity tests to prove the un-merged multi-segment
    /// engine is unaffected by this feature); any other value forces that
    /// exact fan-in. No-op if `index` does not exist.
    pub fn set_merge_fanin_override(&self, index: &str, fanin: usize) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            Arc::make_mut(&mut data.index).set_merge_fanin_override(fanin);
        }
    }

    /// Plan segments S3b (design doc §S3b, "cap de taille de tier") test/ops
    /// hook: pin `index`'s tiered-merge doc-count cap independently of the
    /// process-wide `SURCH_MERGE_MAX_DOCS` env var (same
    /// `OnceLock`-cannot-flip-mid-run rationale as
    /// [`Self::set_flush_budget_bytes_override`]). `Some(docs)` forces that
    /// exact cap (used by parity tests to force real, smaller-than-corpus
    /// merged segments deterministically); `None` forces "no cap"
    /// regardless of the env var. No-op if `index` does not exist.
    pub fn set_merge_max_docs_override(&self, index: &str, max_docs: Option<u64>) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            Arc::make_mut(&mut data.index).set_merge_max_docs_override(max_docs);
        }
    }

    /// Lot M2 test/ops hook: pin `index`'s merge-on-publish floor (the
    /// largest doc count a trailing run of small segments is collapsed into
    /// at publish) independently of `SURCH_MERGE_FLOOR_DOCS`. No-op if
    /// `index` does not exist.
    pub fn set_merge_floor_docs_override(&self, index: &str, floor_docs: u64) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            Arc::make_mut(&mut data.index).set_merge_floor_docs_override(floor_docs);
        }
    }

    /// C1 fix (design doc §C1) test/ops hook: pin `index`'s id-maps
    /// densify-by-budget threshold independently of the process-wide
    /// `SURCH_DENSIFY_BUDGET_DOCS` env var (same
    /// `OnceLock`-cannot-flip-mid-run rationale as
    /// [`Self::set_flush_budget_bytes_override`]). `Some(docs)` forces
    /// that exact doc-count budget (used by parity tests to force the
    /// incremental fast path deterministically, in-process, across
    /// several `_bulk` chunks); `None` forces "no budget" (overlay only
    /// drained at an explicit `_refresh`, today's behaviour) regardless
    /// of the env var. No-op if `index` does not exist.
    pub fn set_densify_budget_docs_override(&self, index: &str, budget: Option<u64>) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            data.densify_budget_override = DensifyBudgetOverride::Forced(budget);
        }
    }

    /// CPU lot 6b test/ops hook: pin `index`'s summed-df threshold above
    /// which a fuzzy token's expansions are unioned in a dense bitmap,
    /// independently of the `max_doc / 32` default (same
    /// `OnceLock`-cannot-flip-mid-run rationale as
    /// [`Self::set_densify_budget_docs_override`]). `Some(0)` forces the
    /// bitmap on any corpus, `Some(u64::MAX)` forces the sparse append (the
    /// probe regime still depends on `within` alone, so a small `within`
    /// keeps its probes); `None` restores the default. No-op if `index` does
    /// not exist.
    #[doc(hidden)]
    pub fn set_fuzzy_union_dense_postings_override(&self, index: &str, postings: Option<u64>) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            data.fuzzy_union_dense_postings_override = match postings {
                Some(threshold) => FuzzyDensePostingsOverride::Forced(threshold),
                None => FuzzyDensePostingsOverride::UseDefault,
            };
        }
    }

    pub fn put_index_template(
        &self,
        name: &str,
        mut template: StoredIndexTemplate,
    ) -> Result<(), String> {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        snapshot_component_templates(&mut template, &store.component_templates)?;
        store.index_templates.insert(name.to_owned(), template);
        Ok(())
    }

    pub fn index_template(&self, name: &str) -> Option<StoredIndexTemplate> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.index_templates.get(name).cloned()
    }

    pub fn all_index_templates(&self) -> BTreeMap<String, StoredIndexTemplate> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.index_templates.clone()
    }

    pub fn delete_index_template(&self, name: &str) -> bool {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        store.index_templates.remove(name).is_some()
    }

    pub fn put_component_template(&self, name: &str, template: StoredComponentTemplate) {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        store.component_templates.insert(name.to_owned(), template);
    }

    pub fn component_template(&self, name: &str) -> Option<StoredComponentTemplate> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.component_templates.get(name).cloned()
    }

    pub fn all_component_templates(&self) -> BTreeMap<String, StoredComponentTemplate> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.component_templates.clone()
    }

    pub fn delete_component_template(&self, name: &str) -> bool {
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        store.component_templates.remove(name).is_some()
    }

    pub fn delete_index(&self, index: &str) {
        if let Err(AliasActionError::Persist(error)) = self.try_delete_index(index) {
            tracing::error!(%error, index, "delete index failed");
        }
    }

    pub(crate) fn try_delete_index(&self, index: &str) -> Result<(), AliasActionError> {
        self.apply_alias_actions(&[AliasActionOp::RemoveIndex {
            index: index.into(),
        }])
        .map(|_| ())
    }

    /// Track A `wp-a-perf-followups.md` Lot 1.6: per-index instrumentation
    /// for the number of FST rebuilds that have actually run on the
    /// named index. Returns `0` for an unknown index or one that has
    /// never been written. Used by the `bulk_router_*` test suite to
    /// prove that N `_bulk` POSTs no longer trigger N FST rebuilds.
    pub fn index_terms_build_count(&self, index: &str) -> u64 {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map_or(0, |data| data.index.terms_build_count())
    }

    /// Memory lot M4 (review P1): a write rebuilds the id maps in the heap.
    /// They are read back from disk BEFORE the write lock is taken, under the
    /// read lock: a storage fault then fails the request (500 from the
    /// panic layer) without poisoning the store lock, and the index keeps
    /// serving from disk. Materializations run one at a time (review P0):
    /// concurrent first writes wait for the first one, then find the maps
    /// already in the heap, so at most one copy of the tables is built.
    /// Memory lot M3: the prefix postings left on disk (`SURCH_PREFIX_DISK=1`)
    /// are read back the same way.
    fn bring_id_maps_to_heap(&self, index: &str) {
        static ONE_AT_A_TIME: std::sync::Mutex<()> = std::sync::Mutex::new(());
        // Cheap check first: an index in the heap never waits.
        if !self.index_id_maps_on_disk(index) && !self.index_prefix_postings_on_disk(index) {
            return;
        }
        let _one = ONE_AT_A_TIME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let (ids, prefixes) = {
            let store = self
                .store
                .read()
                .expect("in-memory API state lock should not be poisoned");
            let Some(data) = store.indices.get(index) else {
                return;
            };
            let ids = data.dense.disk.as_deref().map(|disk| {
                let heap = disk.to_heap().unwrap_or_else(|error| {
                    panic!("{}: id maps unreadable: {error}", disk.path.display())
                });
                ID_MAP_MATERIALIZATIONS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                (heap, disk.path.clone())
            });
            let prefixes = data.index.prefix_postings_read_back().map(|heap| {
                heap.unwrap_or_else(|error| panic!("prefix postings unreadable: {error}"))
            });
            if ids.is_none() && prefixes.is_none() {
                return;
            }
            (ids, prefixes)
        };
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        if let Some(data) = store.indices.get_mut(index) {
            // Installed only into the maps it was read from (review P1:
            // never into an index replaced in the meantime).
            if let Some((heap, read_from)) = ids {
                if data
                    .dense
                    .disk
                    .as_ref()
                    .is_some_and(|disk| disk.path == read_from)
                {
                    let mut dense = DenseIdMaps::default();
                    dense.install(heap);
                    data.dense = Arc::new(dense);
                }
            }
            if let Some(heap) = prefixes {
                Arc::make_mut(&mut data.index).install_prefix_postings(heap);
            }
        }
    }

    /// The store write lock for an administrative write to `indices`
    /// ([`Self::admin_write`]), taken once their prefix postings are in the
    /// heap. [`Self::bring_id_maps_to_heap`] normally did it already; an index
    /// replaced in between (a reopen) is read back here, and a failed read
    /// back refuses the write before any mutation: the lock is released
    /// first, then the request fails (500 from the router's panic layer)
    /// without poisoning the lock (memory lot M3, GPT review P0-1).
    fn write_store_for<'a>(
        &self,
        indices: impl IntoIterator<Item = &'a str> + Clone,
    ) -> index_writer::AdminWrite<'_> {
        let mut store = self.admin_write(indices.clone());
        for index in indices {
            let refused = store.indices.get_mut(index).is_some_and(|data| {
                data.index.prefix_postings_on_disk()
                    && Arc::make_mut(&mut data.index)
                        .materialize_prefix_postings()
                        .is_err()
            });
            if refused {
                drop(store);
                panic!("prefix postings cannot be read back; write refused");
            }
        }
        store
    }

    /// Memory lot M4: id map tables read back from disk into the heap since
    /// the process started (tests check concurrent first writes build one).
    pub fn id_map_materializations() -> usize {
        ID_MAP_MATERIALIZATIONS.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Snapshot of process-wide bulk-ingestion instrumentation counters.
    pub fn bulk_perf_counters() -> BulkPerfCounters {
        use std::sync::atomic::Ordering::Relaxed;
        let (flush_firings, flush_ns) = DocumentIndex::flush_stats();
        BulkPerfCounters {
            rebuild_index_calls: REBUILD_INDEX_CALLS.load(Relaxed),
            rebuild_index_ns: REBUILD_INDEX_NS.load(Relaxed),
            publishes: PUBLICATIONS.load(Relaxed),
            publishes_ns: PUBLICATIONS_NS.load(Relaxed),
            flush_firings,
            flush_ns,
            densify_firings: DENSIFY_FIRINGS.load(Relaxed),
            densify_ns: DENSIFY_NS.load(Relaxed),
            write_lock_holds: WRITE_LOCK_HOLDS.snapshot(),
            gate_waits: GATE_WAITS.snapshot(),
            sequencer_holds: SEQUENCER_HOLDS.snapshot(),
            updates_redone: UPDATES_REDONE.load(Relaxed),
            publish_holds: PUBLISH_HOLDS.snapshot(),
            publish_seals: PUBLISH_SEALS.snapshot(),
            publish_replays: PUBLISH_REPLAYS.snapshot(),
            merge_builds: MERGE_BUILDS.snapshot(),
            merge_installs: MERGE_INSTALLS.snapshot(),
            publish_densifies: PUBLISH_DENSIFIES.snapshot(),
            fold_builds: FOLD_BUILDS.snapshot(),
            fold_installs: FOLD_INSTALLS.snapshot(),
            tier_merges: TIER_MERGES.snapshot(),
            syncs: SYNCS.snapshot(),
            commit_steps: CommitStep::NAMES
                .into_iter()
                .zip(COMMIT_STEPS.iter().map(HoldStats::snapshot))
                .collect(),
        }
    }

    /// Reset process-wide bulk-ingestion instrumentation counters.
    pub fn reset_bulk_perf_counters() {
        use std::sync::atomic::Ordering::Relaxed;
        REBUILD_INDEX_CALLS.store(0, Relaxed);
        REBUILD_INDEX_NS.store(0, Relaxed);
        PUBLICATIONS.store(0, Relaxed);
        PUBLICATIONS_NS.store(0, Relaxed);
        UPDATES_REDONE.store(0, Relaxed);
        DENSIFY_FIRINGS.store(0, Relaxed);
        DENSIFY_NS.store(0, Relaxed);
        for stats in [
            &WRITE_LOCK_HOLDS,
            &GATE_WAITS,
            &SEQUENCER_HOLDS,
            &PUBLISH_HOLDS,
            &PUBLISH_SEALS,
            &PUBLISH_REPLAYS,
            &MERGE_BUILDS,
            &MERGE_INSTALLS,
            &PUBLISH_DENSIFIES,
            &FOLD_BUILDS,
            &FOLD_INSTALLS,
            &TIER_MERGES,
            &SYNCS,
        ]
        .into_iter()
        .chain(&COMMIT_STEPS)
        {
            stats.reset();
        }
        DocumentIndex::reset_flush_stats();
    }

    /// Memory lot M4: whether the named index reads its id maps from its
    /// persisted file (a reopen under `SURCH_IDMAP_DISK=1`, before any write).
    pub fn index_id_maps_on_disk(&self, index: &str) -> bool {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .is_some_and(|data| data.dense.disk.is_some())
    }

    /// Memory lot M3: whether the named index reads its prefix postings from
    /// its meta file (a reopen under `SURCH_PREFIX_DISK=1`, before any write).
    pub fn index_prefix_postings_on_disk(&self, index: &str) -> bool {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .is_some_and(|data| data.index.prefix_postings_on_disk())
    }

    /// Plan segments S2: number of sealed/active segments currently held
    /// by the named index (`1` for an unknown index or one that has
    /// never been written, matching a fresh mono-segment
    /// `DocumentIndex`). Used by the flush-by-budget parity test to
    /// assert a forced tiny budget actually produced real multi-segment
    /// indexing, and available as a diagnostic hook more generally.
    pub fn index_segment_count(&self, index: &str) -> usize {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map_or(1, |data| data.index.data_segment_count())
    }

    /// Publish the writes sequenced so far on the named index, if any is
    /// pending. Search entry points call this before grabbing the read lock,
    /// so every search sees the writes acknowledged before it started, unless
    /// the index has a refresh policy ([`refresh_policy`]): then it sees the
    /// last publish and this does nothing. The
    /// published `DocumentIndex` is never dirty: publishing seals only what
    /// was written since the last publish, off every lock, and installs it
    /// under a short one.
    ///
    /// A merge or fold failure is logged and deferred, never turned into a
    /// failed search over a consistent state. Must never be called while
    /// holding the store lock.
    pub fn ensure_terms_ready(&self, index: &str) {
        if !self.reads_published_only(index) {
            self.publish_now(index);
        }
    }

    /// Simulate a sealed segment from before sub-field statistics and value kinds.
    #[cfg(test)]
    pub(crate) fn make_pre_l7_for_test(&self, index: &str, field_path: &str) -> usize {
        self.publish_now(index);
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get_mut(index).expect("test index exists");
        data.value_kinds = Arc::new(doc_values::FieldValueKinds::unknown());
        Arc::make_mut(&mut data.index).forget_subfield_stats_for_test(field_path)
    }

    /// The memory gauges of `index` miss a write: whoever reads them next has
    /// them computed.
    pub(crate) fn note_stale_gauges(&self, index: &str) {
        if let Some(writer) = self.writer_of(index) {
            writer.gauges.note();
        }
    }

    /// Compute the memory gauges that miss a write. Reads every document of the
    /// indices concerned.
    pub(crate) fn refresh_stale_gauges(&self) {
        for index in self.index_names() {
            let Some(writer) = self.writer_of(&index) else {
                continue;
            };
            if writer.gauges.take() {
                let started = Instant::now();
                refresh_memory_gauges(self, &index);
                writer.gauges.computed_in(started.elapsed());
            }
        }
    }

    pub fn index_exists(&self, index: &str) -> bool {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.contains_key(index)
    }

    pub fn index_document(&self, index: &str, id: &str, source: Value) {
        self.apply_document_writes(vec![DocumentWriteOperation::Index {
            index: index.to_owned(),
            id: id.to_owned(),
            source,
        }]);
        refresh_memory_gauges(self, index);
    }

    pub fn create_document(&self, index: &str, id: &str, source: Value) -> bool {
        let results = self.apply_document_writes(vec![DocumentWriteOperation::Create {
            index: index.to_owned(),
            id: id.to_owned(),
            source,
        }]);
        let created = matches!(results[..], [DocumentWriteResult::Applied { .. }]);
        if created {
            refresh_memory_gauges(self, index);
        }
        created
    }

    pub fn set_mapping(&self, index: &str, mapping: IndexMapping) {
        self.bring_id_maps_to_heap(index);
        let mut store = self.write_store_for([index]);
        store
            .indices
            .entry(index.to_owned())
            .or_insert_with(|| {
                InMemoryIndex::new(IndexMapping::default(), Value::Object(Default::default()))
            })
            .set_mapping(mapping);
        let persisted = store.persist_mapping_change(index);
        drop(store);
        self.invalidate_search_cache(index);
        if persisted.is_err() {
            return;
        }
        // A mapping change triggers a `rebuild_index()` on the
        // DocumentIndex, so postings/prefix-postings sizes can swing
        // wildly — refresh gauges.
        refresh_memory_gauges(self, index);
    }

    /// Merge the supplied field mappings into the existing index mapping.
    ///
    /// Returns the field name on the first type conflict; new fields are appended.
    pub fn merge_field_mappings(
        &self,
        index: &str,
        new_fields: &[(String, FieldMapping)],
    ) -> Result<(), String> {
        self.bring_id_maps_to_heap(index);
        let mut store = self.write_store_for([index]);
        let Some(data) = store.indices.get_mut(index) else {
            return Err(format!("index [{index}] missing"));
        };

        let mut merged = (*data.mapping).clone();
        for (field, mapping) in new_fields {
            if let Some(existing) = merged.field(field) {
                if existing.field_type != mapping.field_type {
                    return Err(format!(
                        "mapper [{field}] of different type, current_type [{}], merged_type [{}]",
                        existing.field_type.as_str(),
                        mapping.field_type.as_str(),
                    ));
                }
            }
            merged.set_field_mapping(field.clone(), mapping.clone());
        }

        data.set_mapping(merged);
        let persisted = store.persist_mapping_change(index);
        drop(store);
        self.invalidate_search_cache(index);
        persisted.map_err(|error| error.to_string())?;
        refresh_memory_gauges(self, index);
        Ok(())
    }

    pub fn delete_document(&self, index: &str, id: &str) {
        self.apply_document_writes(vec![DocumentWriteOperation::Delete {
            index: index.to_owned(),
            id: id.to_owned(),
        }]);
        refresh_memory_gauges(self, index);
    }

    pub fn apply_document_writes(
        &self,
        operations: Vec<DocumentWriteOperation>,
    ) -> Vec<DocumentWriteResult> {
        self.apply_document_writes_with_id_generator(operations, crate::auto_id::generate)
    }

    /// Same batch semantics as [`Self::apply_document_writes`], each write
    /// optionally carrying the Elasticsearch 7 `if_seq_no` /
    /// `if_primary_term` condition a request asked for. A condition that the
    /// live document's revision does not satisfy fails that item with
    /// [`DocumentWriteError::SequenceConflict`] and changes nothing.
    pub fn apply_conditional_document_writes(
        &self,
        writes: Vec<(DocumentWriteOperation, Option<ConditionalWrite>)>,
    ) -> Vec<DocumentWriteResult> {
        self.apply_document_write_batch(writes, crate::auto_id::generate)
    }

    fn apply_document_writes_with_id_generator(
        &self,
        operations: Vec<DocumentWriteOperation>,
        generate_id: impl FnMut() -> String,
    ) -> Vec<DocumentWriteResult> {
        self.apply_document_write_batch(
            operations
                .into_iter()
                .map(|operation| (operation, None))
                .collect(),
            generate_id,
        )
    }

    pub fn count(&self, index: &str) -> u64 {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map_or(0, |index| u64::from(index.searchable_count()))
    }

    pub fn mapping(&self, index: &str) -> Option<Value> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map(|data| data.mapping_value())
    }

    pub fn index_mapping(&self, index: &str) -> Option<IndexMapping> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map(|data| (*data.mapping).clone())
    }

    /// A10 → A12 (Phase 4): per-document stored projection of a
    /// multi-field sub-field, keyed by the public `_id`.
    ///
    /// Returns `Ok(Some(map))` iff `field_path` is a declared multi-field
    /// sub-field (`parent.sub`) that the write-time fan-out
    /// ([`DocumentIndex::index_subfields`]) materialised — i.e. when
    /// [`DocumentIndex::has_subfield_values`] is `true`. Each entry maps a
    /// public document id to the sub-field's stored value, with the
    /// sub-field's analyzer/normalizer already applied at index time
    /// (`NOM.raw` → lowercased + asciifolded keyword token). The map only
    /// contains documents that actually carried the parent field.
    ///
    /// The query side (`sort` / `agg` on `.raw` / `.norm`) uses this to
    /// read the A10 storage directly instead of re-scanning `_source` via
    /// `lookup_sort_value` and re-normalising on read. Returns `Ok(None)` for
    /// top-level fields and for sub-fields with no stored projection
    /// (e.g. an index without an explicit multi-field mapping), so the
    /// caller transparently falls back to the legacy `_source` alias. A
    /// column that cannot be read back, or a code outside its dictionary, is
    /// an error, never a map with missing documents.
    ///
    /// Computed once per query (one read-lock acquisition) so the sort
    /// comparator and the aggregation loop do not re-take the lock per
    /// document.
    pub fn subfield_projection(
        &self,
        index: &str,
        field_path: &str,
    ) -> Result<Option<BTreeMap<String, String>>, SubfieldColumnReadError> {
        #[cfg(test)]
        SUBFIELD_PROJECTIONS_FOR_TEST.with(|cell| cell.set(cell.get().saturating_add(1)));
        // Lot 1.6: the side-table is populated at write time, but a
        // pending deferred FST build must be materialised so reads see a
        // consistent post-write snapshot (mirrors the other read paths).
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(None);
        };
        // Plan segments S5c (`docs/paper/design-segments-pic-borne-2026-07-05.md`
        // §S5c): `DocumentIndex::subfield_projection` now owns the
        // "walk every sealed segment, materialize a disk-spilled column,
        // translate its LOCAL doc_ids back to GLOBAL" plumbing (it needs
        // the owning segment's `subfield_segment` file handle, which
        // `subfield_values_maps()` never exposed cross-crate) — this
        // layer only maps the GLOBAL doc_id to the public `_id`, exactly
        // as before.
        let Some(pairs) = data.index.subfield_projection(field_path)? else {
            return Ok(None);
        };
        let mut projection = BTreeMap::new();
        for (doc_id, value) in pairs {
            if let Some(public_id) = data.uid_for_doc_id(doc_id) {
                projection.insert(public_id.to_string(), value);
            }
        }
        Ok(Some(projection))
    }

    /// Whether `field_path` is a declared multi-field sub-field with a
    /// write-time column (the bounded keyword-sort reader's eligibility
    /// probe, without building the whole-index projection above).
    pub fn has_subfield_column(&self, index: &str, field_path: &str) -> bool {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .is_some_and(|data| data.index.has_subfield_values(field_path))
    }

    /// Bounded keyword-sort reader: stored values of `field_path` for
    /// `ids`, aligned with `ids` (`None` element = no value). `Ok(None)`
    /// iff the path has no column; a spilled column that cannot be read
    /// back is an error (the search layer answers the ES-shaped 500),
    /// never silently emptied values.
    pub(crate) fn subfield_values_for_ids(
        &self,
        index: &str,
        field_path: &str,
        ids: &[u32],
    ) -> Result<Option<Vec<Option<String>>>, surch_index::document_index::SubfieldColumnReadError>
    {
        #[cfg(test)]
        if SUBFIELD_READ_FAIL_FOR_TEST.with(std::cell::Cell::get) {
            return Err(surch_index::document_index::SubfieldColumnReadError {
                field_path: field_path.to_owned(),
            });
        }
        #[cfg(test)]
        SUBFIELD_READS_FOR_TEST.with(|cell| cell.set(cell.get().saturating_add(1)));
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(None);
        };
        // PR #32 round 3 gate on the id-set size: small sets read
        // selectively (one reader per segment for the whole call);
        // large sets keep main's whole-column reader.
        if (ids.len() as u64) <= crate::search::SMALL_MATCHED_SET_MAX {
            data.index
                .subfield_values_for_ids_selective(field_path, ids)
        } else {
            data.index.subfield_values_for_ids(field_path, ids)
        }
    }

    /// Bounded keyword-sort reader, once per request: an owned
    /// snapshot of `field_path`'s column over the segments `ids`
    /// reaches into (each touched segment column materialised exactly
    /// once), for chunked callers. `Ok(None)` iff the path has no
    /// column; a spilled column that cannot be read back is an error.
    pub(crate) fn subfield_snapshot_for_ids(
        &self,
        index: &str,
        field_path: &str,
        ids: &[u32],
    ) -> Result<
        Option<surch_index::document_index::SubfieldValuesSnapshot>,
        surch_index::document_index::SubfieldColumnReadError,
    > {
        #[cfg(test)]
        if SUBFIELD_READ_FAIL_FOR_TEST.with(std::cell::Cell::get) {
            return Err(surch_index::document_index::SubfieldColumnReadError {
                field_path: field_path.to_owned(),
            });
        }
        #[cfg(test)]
        SUBFIELD_READS_FOR_TEST.with(|cell| cell.set(cell.get().saturating_add(1)));
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(None);
        };
        data.index.subfield_snapshot_for_ids(field_path, ids)
    }

    /// Bounded keyword-sort reader, multi-field: visit every id of
    /// `ids` (ascending) with its stored sub-field values, each touched
    /// segment column read exactly once. The store read lock is held
    /// for the whole visit (the closure must only record values, never
    /// call back into `AppState`). A read error aborts with
    /// [`surch_index::document_index::SubfieldColumnReadError`]; values
    /// already visited must be discarded.
    pub(crate) fn for_each_subfield_values(
        &self,
        index: &str,
        field_paths: &[&str],
        ids: &[u32],
        visit: impl FnMut(u32, &[Option<&str>]),
    ) -> Result<Vec<bool>, surch_index::document_index::SubfieldColumnReadError> {
        #[cfg(test)]
        if SUBFIELD_READ_FAIL_FOR_TEST.with(std::cell::Cell::get) {
            return Err(surch_index::document_index::SubfieldColumnReadError {
                field_path: field_paths.first().copied().unwrap_or_default().to_owned(),
            });
        }
        #[cfg(test)]
        SUBFIELD_READS_FOR_TEST.with(|cell| cell.set(cell.get().saturating_add(1)));
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(vec![false; field_paths.len()]);
        };
        // PR #32 round 3 gate on the id-set size: small sets read
        // selectively (one reader per segment and field for the whole
        // pass); large sets keep main's whole-column reader (values
        // borrowed, no per-document string allocation).
        if (ids.len() as u64) <= crate::search::SMALL_MATCHED_SET_MAX {
            data.index
                .for_each_subfield_values_selective(field_paths, ids, visit)
        } else {
            data.index.for_each_subfield_values(field_paths, ids, visit)
        }
    }

    /// Test probe (agg429 replacement race): whether a store writer
    /// would block right now, i.e. some reader holds the store read
    /// guard. Lets a test prove, without sleeping, that a concurrent
    /// replacement attempt overlapped a search while it held its
    /// published view.
    #[cfg(test)]
    pub(crate) fn store_write_blocked_for_test(&self) -> bool {
        self.store.try_write().is_err()
    }

    /// Test hook (PR #32 round 3): overwrite the resident code of
    /// `doc_id` in `field_path`'s column with `code` (a dictionary
    /// code out of range), simulating column corruption. Returns
    /// `false` when the index or its resident column entry is absent.
    #[cfg(test)]
    pub(crate) fn corrupt_subfield_code_for_test(
        &self,
        index: &str,
        field_path: &str,
        doc_id: u32,
        code: u32,
    ) -> bool {
        self.ensure_terms_ready(index);
        let mut store = self
            .store
            .write()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get_mut(index) else {
            return false;
        };
        Arc::make_mut(&mut data.index).corrupt_subfield_code_for_test(field_path, doc_id, code)
    }

    pub fn index_metadata(&self, index: &str) -> Option<IndexMetadata> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get(index)?;
        let aliases = store
            .aliases
            .iter()
            .filter_map(|(alias, indices)| {
                indices
                    .get(index)
                    .map(|definition| (alias.clone(), definition.clone()))
            })
            .collect();
        Some(IndexMetadata {
            aliases,
            mapping: data.mapping_value(),
            settings: data.settings_value(),
        })
    }

    pub fn index_names(&self) -> Vec<String> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.keys().cloned().collect()
    }

    pub fn add_alias(&self, index: &str, alias: &str) -> bool {
        self.add_alias_with_definition(index, alias, Value::Object(Default::default()))
    }

    pub fn add_alias_with_definition(&self, index: &str, alias: &str, definition: Value) -> bool {
        self.apply_alias_actions(&[AliasActionOp::Add {
            index: index.to_owned(),
            alias: alias.to_owned(),
            definition,
        }])
        .is_ok()
    }

    /// Applies a `POST /_aliases` batch atomically: every action is
    /// validated and applied under ONE write lock, so a concurrent search
    /// never observes an intermediate state (alias missing between a
    /// `remove` and an `add`, or pointing at two indices). On a validation
    /// error nothing is applied. `Remove.index` may be an index pattern
    /// (`*`, `deces-*`); `RemoveIndex` deletes a concrete index and drops
    /// its aliases. Pending deletes survive a crash after alias commit.
    /// Invalidate caches and gauges outside the lock.
    pub fn apply_alias_actions(
        &self,
        actions: &[AliasActionOp],
    ) -> Result<Vec<String>, AliasActionError> {
        let mut store = self.admin_write(actions.iter().filter_map(|action| match action {
            AliasActionOp::RemoveIndex { index } => Some(index.as_str()),
            AliasActionOp::Add { .. } | AliasActionOp::Remove { .. } => None,
        }));
        for action in actions {
            match action {
                AliasActionOp::Add { index, .. } | AliasActionOp::RemoveIndex { index } => {
                    if !store.indices.contains_key(index) {
                        return Err(AliasActionError::IndexMissing(index.clone()));
                    }
                }
                AliasActionOp::Remove { .. } => {}
            }
        }

        let mut aliases = store.aliases.clone();
        let mut deleted = Vec::new();
        for action in actions {
            match action {
                AliasActionOp::Add {
                    index,
                    alias,
                    definition,
                } => {
                    if !deleted.contains(index) {
                        aliases
                            .entry(alias.clone())
                            .or_default()
                            .insert(index.clone(), definition.clone());
                    }
                }
                AliasActionOp::Remove { index, alias } => {
                    if let Some(entry) = aliases.get_mut(alias) {
                        entry.retain(|target, _| !index_pattern_matches(index, target));
                        if entry.is_empty() {
                            aliases.remove(alias);
                        }
                    }
                }
                AliasActionOp::RemoveIndex { index } => {
                    if !deleted.contains(index) {
                        aliases.retain(|_, targets| {
                            targets.remove(index);
                            !targets.is_empty()
                        });
                        deleted.push(index.clone());
                    }
                }
            }
        }
        // MVP L6: the whole batch lands in ONE atomic alias-file rename, so
        // a restart sees either the pre- or the post-swap aliases.
        if let Some(data_dir) = &store.data_dir {
            data_dir
                .commit_deletes(&aliases, &deleted)
                .inspect_err(|_| {
                    metrics::counter!("surch_persist_failures_total").increment(1);
                })?;
        }
        store.aliases = aliases;
        for index in &deleted {
            if let Some(data) = store.indices.remove(index) {
                data.writer.close();
            }
        }
        drop(store);
        for index in &deleted {
            self.invalidate_search_cache(index);
            clear_memory_gauges(index);
        }
        Ok(deleted)
    }

    pub fn remove_alias(&self, index: &str, alias: &str) -> bool {
        self.try_remove_alias(index, alias).unwrap_or(false)
    }

    pub(crate) fn try_remove_alias(
        &self,
        index: &str,
        alias: &str,
    ) -> Result<bool, AliasActionError> {
        let mut store = self.catalog_write();
        if !store.indices.contains_key(index) {
            return Err(AliasActionError::IndexMissing(index.into()));
        }
        let Some(entry) = store.aliases.get_mut(alias) else {
            return Ok(false);
        };
        let Some(definition) = entry.remove(index) else {
            return Ok(false);
        };
        if entry.is_empty() {
            store.aliases.remove(alias);
        }
        if let Err(error) = store.persist_aliases() {
            store
                .aliases
                .entry(alias.into())
                .or_default()
                .insert(index.into(), definition);
            return Err(error.into());
        }
        Ok(true)
    }

    pub fn alias_exists(&self, alias: &str) -> bool {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.aliases.contains_key(alias)
    }

    pub fn aliases_for_index(&self, index: &str) -> Vec<String> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .aliases
            .iter()
            .filter(|(_, indices)| indices.contains_key(index))
            .map(|(alias, _)| alias.clone())
            .collect()
    }

    pub fn alias_definitions_for_index(&self, index: &str) -> BTreeMap<String, Value> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .aliases
            .iter()
            .filter_map(|(alias, indices)| {
                indices
                    .get(index)
                    .map(|definition| (alias.clone(), definition.clone()))
            })
            .collect()
    }

    pub fn indices_for_alias(&self, alias: &str) -> Vec<String> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .aliases
            .get(alias)
            .map(|indices| indices.keys().cloned().collect())
            .unwrap_or_default()
    }

    /// Resolve a write-side path target to a single physical index name.
    ///
    /// - Existing index → returns that index.
    /// - Unknown name (will be implicitly created) → returns the name as-is.
    /// - Alias pointing to exactly one index → returns that index.
    /// - Alias pointing to several indices → `Err` with the OpenSearch reason.
    pub fn resolve_write_target(&self, target: &str) -> Result<String, String> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        if store.indices.contains_key(target) {
            return Ok(target.to_owned());
        }
        if let Some(indices) = store.aliases.get(target) {
            return match indices.len() {
                1 => Ok(indices.keys().next().expect("non-empty alias map").clone()),
                _ => {
                    let write_indices = indices
                        .iter()
                        .filter(|(_, definition)| {
                            definition
                                .get("is_write_index")
                                .and_then(Value::as_bool)
                                .unwrap_or(false)
                        })
                        .map(|(index, _)| index.clone())
                        .collect::<Vec<_>>();
                    if write_indices.len() == 1 {
                        return Ok(write_indices[0].clone());
                    }
                    Err(format!(
                    "no write index is defined for alias [{target}], target alias must point to a single index"
                    ))
                }
            };
        }
        Ok(target.to_owned())
    }

    /// Resolve a path-level target into the set of physical indices it points to.
    ///
    /// - Existing index name → `[name]`.
    /// - Known alias → the list of indices the alias points to.
    /// - Unknown name → empty.
    pub fn resolve_index(&self, target: &str) -> Vec<String> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        if store.indices.contains_key(target) {
            return vec![target.to_owned()];
        }
        store
            .aliases
            .get(target)
            .map(|indices| indices.keys().cloned().collect())
            .unwrap_or_default()
    }

    pub fn all_aliases(&self) -> BTreeMap<String, Vec<String>> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .aliases
            .iter()
            .map(|(alias, indices)| (alias.clone(), indices.keys().cloned().collect()))
            .collect()
    }

    pub fn all_mappings(&self) -> BTreeMap<String, Value> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .iter()
            .map(|(index, data)| (index.clone(), data.mapping_value()))
            .collect()
    }

    pub fn get_document(&self, index: &str, id: &str) -> Option<Value> {
        self.get_document_with_revision(index, id)
            .map(|(source, _)| source)
    }

    pub(crate) fn get_document_with_revision(
        &self,
        index: &str,
        id: &str,
    ) -> Option<(Value, DocumentRevision)> {
        let found = self.realtime_documents(index, &[id])?.pop()??;
        Some((found.source, found.revision))
    }

    /// Lot C `C2` : ordre d'iteration change de l'ordre lexicographique
    /// sur l'uid public (ancienne `BTreeMap<Arc<str>, _>` key order) vers
    /// l'ordre d'INSERTION (`doc_id` ascendant, trous sautes) — le seul
    /// ordre qu'une structure dense indexee par `doc_id` supporte sans
    /// re-trier. Aucun test n'epinglait l'ordre lexicographique (verifie
    /// par grep avant ce refactor) ; cet ordre est d'ailleurs plus proche
    /// du comportement reel d'OpenSearch pour `match_all` sans `sort`
    /// explicite (ordre Lucene interne par segment, PAS un tri sur
    /// `_id`) — a reverifier neanmoins via le gate oracle.
    pub fn documents(&self, index: &str) -> Vec<StoredDocument> {
        self.matching_documents(index, &|_| true)
    }

    /// The documents of [`Self::documents`] whose `_source` satisfies
    /// `accept`. Memory follows the matches, not the index: the others are
    /// freed as the scan advances.
    pub(crate) fn matching_documents(
        &self,
        index: &str,
        accept: &dyn Fn(&Value) -> bool,
    ) -> Vec<StoredDocument> {
        self.scan_documents(index, |documents| {
            documents
                .filter(|(_, _, source)| accept(source))
                .filter_map(|(view, doc_id, source)| {
                    Some(StoredDocument {
                        index: index.to_owned(),
                        id: view.layered().uid_for_doc_id(doc_id)?.to_string(),
                        source: Arc::new(source),
                    })
                })
                .collect()
        })
    }

    /// Number of documents whose `_source` satisfies `accept`, counting no
    /// further than `cap`. Holds one document at a time.
    pub(crate) fn count_matching_documents(
        &self,
        index: &str,
        cap: Option<u64>,
        accept: &dyn Fn(&Value) -> bool,
    ) -> u64 {
        let cap = cap.map_or(usize::MAX, |cap| usize::try_from(cap).unwrap_or(usize::MAX));
        self.scan_documents(index, |documents| {
            documents
                .filter(|(_, _, source)| accept(source))
                .take(cap)
                .count() as u64
        })
    }

    /// Read every published `_source` in `doc_id` order (#15: each one is
    /// parsed again), until the search is cancelled. The store is not locked
    /// meanwhile: writes go on, and the scan does not see them.
    fn scan_documents<T>(
        &self,
        index: &str,
        consume: impl FnOnce(&mut dyn Iterator<Item = (&PinnedDocuments, u32, Value)>) -> T,
    ) -> T {
        self.ensure_terms_ready(index);
        let view = self.pin_documents(index);
        let mut documents = view.iter().flat_map(|view| {
            (0..view.next_doc_id)
                .filter(move |&doc_id| view.layered().is_live_document(doc_id))
                .take_while(Stage::Hydration.continuing())
                .filter_map(move |doc_id| {
                    let blob = view.layered().blob_for_doc_id(doc_id)?;
                    #[cfg(test)]
                    SCANNED_DOCUMENTS.with(|scanned| scanned.set(scanned.get() + 1));
                    Some((view, doc_id, parse_source_blob(&blob, &view.sources)))
                })
        });
        consume(&mut documents)
    }

    fn pin_documents(&self, index: &str) -> Option<PinnedDocuments> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map(InMemoryIndex::pin_documents)
    }

    /// Number of published documents in every posting list of `terms`.
    pub(crate) fn term_conjunction_count(&self, index: &str, terms: &[(&str, &str)]) -> u64 {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return 0;
        };
        // Lot 3 (ES 8.6.1): a conjunction holding a term on an
        // object-typed field matches nothing.
        if terms
            .iter()
            .any(|(field, _)| term_field_is_object(&data.mapping, field))
        {
            return 0;
        }
        let mut matches: Option<DocBitSet> = None;
        for (field, value) in terms {
            let mut current = DocBitSet::with_len(data.next_doc_id);
            for doc_id in data
                .term_hits_internal(field, value)
                .into_iter()
                .take_while(Stage::Decode.continuing())
            {
                let kept = matches
                    .as_ref()
                    .is_none_or(|previous| previous.contains(doc_id));
                if kept && data.is_live_document(doc_id) {
                    current.insert(doc_id);
                }
            }
            matches = Some(current);
        }
        matches.map_or(0, |matches| matches.count())
    }

    /// Number of stored documents in `index`, or 0 when the index does
    /// not exist. Avoids the O(N) clone that `documents(index).len()`
    /// would incur — the `match_all` hot path uses this to compute
    /// `total` without materialising every `_source`.
    ///
    /// Counts the published view, like the hits it goes with
    /// ([`Self::count`] is the realtime one).
    pub fn document_count(&self, index: &str) -> u64 {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map_or(0, |data| u64::from(data.live_count))
    }

    /// Returns documents at positions `[from, from + size)` in the
    /// index's stable iteration order — Lot C `C2` : `doc_id` ascendant
    /// (insertion order), see [`Self::documents`]'s doc comment for the
    /// ordering-contract change from the previous `_id`-lexicographic
    /// order. Only the requested window is cloned, so the `match_all`
    /// top-K shortcut clones K sources instead of N. Returns an empty vec
    /// when `index` does not exist or when `from` lands past the last
    /// document.
    pub fn documents_paginated(
        &self,
        index: &str,
        from: usize,
        size: usize,
    ) -> Vec<StoredDocument> {
        if size == 0 {
            return Vec::new();
        }
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Vec::new();
        };
        data.live_doc_ids()
            .take_while(Stage::Hydration.continuing())
            .skip(from)
            .take(size)
            .filter_map(|doc_id| {
                let id = data.uid_for_doc_id(doc_id)?;
                let blob = data.blob_for_doc_id(doc_id)?;
                Some(StoredDocument {
                    index: index.to_owned(),
                    id: id.to_string(),
                    // #15 + option B + `mmap M1` : parse le `_source`
                    // stocke (OnDisk -> pread, Compressed -> decode
                    // thread-local) en `Value` ; cette voie ne traite que
                    // la fenetre `[from..from+size)`.
                    source: Arc::new(parse_source_blob(&blob, &data.source_store)),
                })
            })
            .collect()
    }

    pub fn documents_by_ids(&self, index: &str, ids: &[String]) -> Vec<StoredDocument> {
        let wanted: Vec<&str> = ids.iter().map(String::as_str).collect();
        let found = self.realtime_documents(index, &wanted).unwrap_or_default();
        ids.iter()
            .zip(found)
            .filter_map(|(id, found)| {
                Some(StoredDocument {
                    index: index.to_owned(),
                    id: id.clone(),
                    source: Arc::new(found?.source),
                })
            })
            .collect()
    }

    pub fn documents_for_term(&self, index: &str, field: &str, value: &str) -> Vec<String> {
        // Lot 1.6: lazy FST rebuild before the read sees `terms`.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            if term_field_is_object(&data.mapping, field) {
                Vec::new()
            } else {
                data.term_hits(field, value)
            }
        })
    }

    /// Optimisation #10: internal `u32` doc-ids for a term (no `String` clone).
    pub fn documents_for_term_internal(&self, index: &str, field: &str, value: &str) -> Vec<u32> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            if term_field_is_object(&data.mapping, field) {
                Vec::new()
            } else {
                data.term_hits_internal(field, value)
            }
        })
    }

    /// Checked form of [`Self::documents_for_term_internal`] for exact
    /// count / candidate intersections (P0-1).
    pub fn documents_for_term_internal_checked(
        &self,
        index: &str,
        field: &str,
        value: &str,
    ) -> Result<Vec<u32>, PostingsReadError> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        match store.indices.get(index) {
            // Lot 3 (ES 8.6.1): an object-typed field holds no term
            // for the whole object — the exact set is empty, never
            // the serialized-object posting.
            Some(data) if term_field_is_object(&data.mapping, field) => Ok(Vec::new()),
            Some(data) => data.term_hits_internal_checked(field, value),
            None => Ok(Vec::new()),
        }
    }

    /// Sort lot 1: the first `limit` documents of `candidates` (ascending
    /// internal ids) in the order of `field`'s index terms (bytes order,
    /// reversed when `descending`), ties by ascending id, then the
    /// candidates holding no term of the field, ascending. One read of the
    /// index for the whole walk. `None` (the caller keeps its other path)
    /// when a candidate is no longer live under this read (the total and
    /// the window would mix two states of the index), when the term table
    /// cannot be read, or before decoding a term that would take the walk
    /// past `max_postings` posting entries (bounded by the term metadata's
    /// document frequencies, read without the postings). A failed
    /// postings read during the walk is `Err` (the ES-shaped 500 the
    /// caller propagates), never a decline (round-4 P2).
    ///
    /// The caller proves that each document's sort key is its single term
    /// ([`Self::doc_value_kind`]); this only orders by terms.
    pub(crate) fn ordered_term_window(
        &self,
        index: &str,
        field: &str,
        descending: bool,
        candidates: &[u32],
        limit: usize,
        max_postings: usize,
    ) -> Result<Option<Vec<u32>>, crate::OpenSearchError> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(None);
        };
        // Third review P0-2: the certificate as of this very read, after the
        // candidates were built (a document is classified when indexed, so
        // every candidate is covered), whatever was indexed since the
        // caller's own check.
        let Some(mapped) = data.mapping.field(field) else {
            return Ok(None);
        };
        if !doc_values::is_doc_value_type(mapped.field_type)
            || mapped.index_prefixes.is_some()
            || data.value_kinds.kind(field) != Some(DocValueKind::String)
        {
            return Ok(None);
        }
        // Review B1: one state of the index for the total and the window,
        // `size: 0` included (the caller counts `candidates`).
        if candidates
            .iter()
            .any(|&id| data.uid_for_doc_id(id).is_none())
        {
            return Ok(None);
        }
        let mut out: Vec<u32> = Vec::with_capacity(limit.min(candidates.len()));
        if limit == 0 || candidates.is_empty() {
            return Ok(Some(out));
        }
        // Each term once, bytes order, across every segment (disjoint ids).
        let Some(mut terms) = data.index.term_doc_freqs(field) else {
            return Ok(None);
        };
        if descending {
            terms.reverse();
        }
        let mut read: u64 = 0;
        let mut with_term: Vec<u32> = Vec::new();
        for (slot, (term, doc_freq)) in terms.iter().enumerate() {
            Stage::Scoring.at(slot)?;
            read = read.saturating_add(*doc_freq);
            if read > max_postings as u64 {
                return Ok(None);
            }
            // Checked (round-4 P2): a failed read during the walk is
            // the Elasticsearch-shaped 500, propagated at once — never
            // the `_source` sort-key fallback (which would answer a
            // request whose exact read just failed, masking it), and
            // never a missing-values tail built from a partial walk.
            if consume_term_read_error_injection()
                || consume_term_read_error_injection_for_field(field)
            {
                return Err(crate::search::term_read_error(
                    index,
                    field,
                    term,
                    PostingsReadError::Io,
                ));
            }
            let postings = data
                .index
                .term_doc_ids_checked(field, term)
                .map_err(|error| crate::search::term_read_error(index, field, term, error))?;
            let mut group: Vec<u32> = postings
                .into_iter()
                .filter(|id| candidates.binary_search(id).is_ok())
                .collect();
            if group.is_empty() {
                continue;
            }
            group.sort_unstable();
            group.dedup();
            let need = limit - out.len();
            if group.len() >= need {
                out.extend_from_slice(&group[..need]);
                return Ok(Some(out));
            }
            out.extend_from_slice(&group);
            with_term.extend_from_slice(&group);
        }
        // Every term walked: the remaining candidates hold no term of the
        // field (missing sorts last in both orders), ascending id.
        with_term.sort_unstable();
        for &id in candidates {
            if out.len() >= limit {
                break;
            }
            if with_term.binary_search(&id).is_err() {
                out.push(id);
            }
        }
        Ok(Some(out))
    }

    /// Optimisation #10: internal `u32` doc-ids for a prefix (no `String` clone).
    pub fn documents_for_prefix_internal(
        &self,
        index: &str,
        field: &str,
        prefix: &str,
    ) -> Option<Vec<u32>> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .and_then(|data| data.prefix_hits_internal(field, prefix))
    }

    /// PR #29 review (P1): the shared out-of-window exact prefix set (see
    /// `InMemoryIndex::exact_term_prefix_set`), built under this index's
    /// read guard for candidate resolution to cache per query.
    pub fn exact_term_prefix_set(
        &self,
        index: &str,
        field: &str,
        prefix: &str,
    ) -> Option<Arc<RoaringDocSet>> {
        self.exact_term_prefix_set_checked(index, field, prefix)
            .ok()
            .flatten()
    }

    /// Checked form of [`Self::exact_term_prefix_set`] (see
    /// `InMemoryIndex::exact_term_prefix_set_checked`).
    ///
    /// Read through [`Self::with_materialized_terms_reader`] (PR #29 review
    /// #14.28, P1): the out-of-window set IS a term dictionary union, so a
    /// write landing between the materialisation and the read guard would
    /// make it empty. Every round losing that race is `Err` — the typed 500
    /// — never a set the live writes contradict.
    pub fn exact_term_prefix_set_checked(
        &self,
        index: &str,
        field: &str,
        prefix: &str,
    ) -> Result<Option<Arc<RoaringDocSet>>, PostingsReadError> {
        match self.with_materialized_terms_reader(index, |reader| match reader {
            Some(reader) => reader.exact_term_prefix_set_checked(field, prefix),
            None => Ok(None),
        }) {
            Some(result) => result,
            None => Err(PostingsReadError::Io),
        }
    }

    /// PR #29 re-review (P1-3): the owned exact-prefix doc set of `index`
    /// (in-window borrowed postings cloned, or the out-of-window term
    /// union), for `/_count` to count and intersect roaring sets directly
    /// instead of hydrating the whole index. `Ok(None)` when the prefix
    /// is not exact here, or when the term dictionary never settled (round-7
    /// P1) — both fall back to `main`'s `_source` count; `Err` on a failed
    /// postings read.
    pub(crate) fn exact_prefix_doc_set(
        &self,
        index: &str,
        field: &str,
        prefix: &str,
    ) -> Result<Option<RoaringDocSet>, PostingsReadError> {
        let read = self.with_materialized_terms_reader(
            index,
            |reader| -> Result<Option<RoaringDocSet>, PostingsReadError> {
                let Some(reader) = reader else {
                    return Ok(None);
                };
                match reader.exact_prefix_postings_checked(field, prefix)? {
                    Some(Some(set)) => {
                        let owned = match &set {
                            surch_index::document_index::PrefixSet::Heap(borrowed) => {
                                (**borrowed).clone()
                            }
                            surch_index::document_index::PrefixSet::Disk(shared)
                            | surch_index::document_index::PrefixSet::Terms(shared) => {
                                (**shared).clone()
                            }
                        };
                        Ok(Some(owned))
                    }
                    Some(None) => Ok(Some(RoaringDocSet::default())),
                    None => Ok(None),
                }
            },
        );
        match read {
            Some(result) => result,
            // Still dirty after the bound: decline the dictionary count so
            // `/_count` takes `main`'s `_source` path for this request
            // instead of counting a set the writes no longer hold.
            None => Ok(None),
        }
    }

    /// A6 phase 2: postings-backed prefix lookup. Returns `Some(ids)` with
    /// the exact match set when the field's postings provably hold it:
    /// `index_prefixes` inside its `[min_chars..=max_chars]` window, an
    /// exact out-of-window prefix on the base field's terms (PR #29), or a
    /// keyword/date field's term dictionary. Returns `None` when no
    /// postings path applies or a postings read failed (never a partial
    /// set); the caller then falls back to the source-scan path.
    pub fn documents_for_prefix(
        &self,
        index: &str,
        field: &str,
        prefix: &str,
    ) -> Option<Vec<String>> {
        // Lot 1.6: prefix-hits walks the FST range for keyword/date
        // fields without `index_prefixes`, so terms must be live.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .and_then(|data| data.prefix_hits(field, prefix))
    }

    pub fn documents_for_match(
        &self,
        index: &str,
        field: &str,
        value: &str,
        require_all_terms: bool,
    ) -> Vec<String> {
        // Lot 1.6: match_hits consumes the FST postings.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            data.match_hits(field, value, require_all_terms)
        })
    }

    pub fn documents_for_match_internal(
        &self,
        index: &str,
        field: &str,
        value: &str,
        require_all_terms: bool,
    ) -> Vec<u32> {
        // Lot 1.6: same as `documents_for_match` — consumes FST postings.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            data.match_hits_internal(field, value, require_all_terms)
        })
    }

    /// Checked form of [`Self::documents_for_match_internal`] for exact
    /// candidate resolution (P0-1).
    pub fn documents_for_match_internal_checked(
        &self,
        index: &str,
        field: &str,
        value: &str,
        require_all_terms: bool,
    ) -> Result<Vec<u32>, PostingsReadError> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        match store.indices.get(index) {
            Some(data) => data.match_hits_internal_checked(field, value, require_all_terms),
            None => Ok(Vec::new()),
        }
    }

    /// MVP L1: internal doc ids of a fuzzy clause (`fuzzy` query or
    /// `match`+`fuzziness`), served from the postings of the expanded terms
    /// — never a `_source` scan. Exact w.r.t. the Lucene top-terms
    /// semantics (`max_expansions`): see `InMemoryIndex::fuzzy_hits_internal`.
    pub fn documents_for_fuzzy_internal(
        &self,
        index: &str,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
        require_all_terms: bool,
        within: Option<&[u32]>,
    ) -> Vec<u32> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            data.fuzzy_hits_internal(field, value, config, require_all_terms, within)
        })
    }

    /// Link lot 3: [`Self::documents_for_fuzzy_internal`] that reuses
    /// `prepared` expansions when given, else computes them under the same
    /// read guard and returns them (`Some`) for the caller to hand to the
    /// scoring context, so a fuzzy clause is expanded once per query.
    #[allow(clippy::too_many_arguments)]
    pub fn documents_for_fuzzy_prepared(
        &self,
        index: &str,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
        require_all_terms: bool,
        within: Option<&[u32]>,
        prepared: Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>,
    ) -> (Vec<u32>, Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>) {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return (Vec::new(), None);
        };
        if term_field_is_object(&data.mapping, field) {
            return (Vec::new(), None);
        }
        let (expansions, computed) = match prepared {
            Some(expansions) => (expansions, false),
            None => (
                std::sync::Arc::new(
                    data.fuzzy_expansions(field, value, config)
                        .unwrap_or_default(),
                ),
                true,
            ),
        };
        let ids = data.fuzzy_hits_from_expansions(field, &expansions, require_all_terms, within);
        (ids, computed.then_some(expansions))
    }

    /// Checked form of [`Self::documents_for_fuzzy_prepared`] for exact
    /// candidate resolution (P0-1).
    ///
    /// `scratch` is the search's dense-bitmap scratch (CPU lot 6b.4): one pair
    /// of bitmaps for the whole request, so a dense clause reuses the
    /// allocation of the previous one instead of materialising `next_doc_id /
    /// 8` bytes per token.
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn documents_for_fuzzy_prepared_checked(
        &self,
        index: &str,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
        require_all_terms: bool,
        within: Option<&[u32]>,
        prepared: Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>,
        scratch: &mut fuzzy_union::UnionScratch,
    ) -> Result<(Vec<u32>, Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>), PostingsReadError>
    {
        self.documents_for_fuzzy_prepared_checked_with(
            index,
            field,
            value,
            config,
            require_all_terms,
            within,
            prepared,
            |data, term| data.restricted_term_ids(field, term, within),
            InMemoryIndex::fuzzy_hits_from_expansions_adaptive,
            scratch,
        )
    }

    /// The frozen main resolver decodes each expansion before intersecting it.
    #[cfg(test)]
    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    pub(crate) fn documents_for_fuzzy_prepared_main_checked(
        &self,
        index: &str,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
        require_all_terms: bool,
        within: Option<&[u32]>,
        prepared: Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>,
    ) -> Result<(Vec<u32>, Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>), PostingsReadError>
    {
        self.documents_for_fuzzy_prepared_checked_with(
            index,
            field,
            value,
            config,
            require_all_terms,
            within,
            prepared,
            |data, term| {
                let ids = data.index.term_doc_ids_checked(field, term)?;
                Ok(match within {
                    Some(within) => sorted_intersection(&ids, within),
                    None => ids,
                })
            },
            InMemoryIndex::fuzzy_hits_from_expansions_checked,
            // The reference reduction is the pre-6b one: it has no dense
            // regime, so the scratch it is handed stays unused.
            &mut fuzzy_union::UnionScratch::default(),
        )
    }

    #[allow(clippy::too_many_arguments, clippy::type_complexity)]
    fn documents_for_fuzzy_prepared_checked_with(
        &self,
        index: &str,
        field: &str,
        value: &str,
        config: FuzzyQueryConfig,
        require_all_terms: bool,
        within: Option<&[u32]>,
        prepared: Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>,
        mut read_term: impl FnMut(&InMemoryIndex, &str) -> Result<Vec<u32>, PostingsReadError>,
        reduce: FuzzyReduction,
        scratch: &mut fuzzy_union::UnionScratch,
    ) -> Result<(Vec<u32>, Option<std::sync::Arc<Vec<FuzzyTokenExpansion>>>), PostingsReadError>
    {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok((Vec::new(), None));
        };
        // Lot 3 (ES 8.6.1): a fuzzy clause on an object-typed field
        // expands over no whole-object term — exact empty set, never
        // the serialized-object posting.
        if term_field_is_object(&data.mapping, field) {
            return Ok((Vec::new(), None));
        }
        let (expansions, computed) = match prepared {
            Some(expansions) => (expansions, false),
            None => (
                std::sync::Arc::new(data.fuzzy_expansions(field, value, config)?),
                true,
            ),
        };
        let ids = reduce(
            data,
            field,
            &expansions,
            require_all_terms,
            within,
            &mut |term| read_term(data, term),
            scratch,
        )?;
        Ok((ids, computed.then_some(expansions)))
    }

    /// MVP L1b: internal doc ids of every document holding at least one term
    /// of `field` that lies in the byte range `(lower, upper)` AND that
    /// `accept` keeps — the term-dictionary walk behind `range` (Lucene
    /// `TermRangeQuery`, numeric terms) and the geo filters. Served from the
    /// FST plus the postings of the accepted terms, never from `_source`;
    /// layout-independent (RAM, multi-segment, disk-backed).
    ///
    /// `accept` returns `Some(true)` to keep a term, `Some(false)` to skip
    /// it, and `None` to DECLINE the whole walk (the term cannot be judged,
    /// e.g. a geo field indexed from the `[lon, lat]` array form) — the
    /// method then returns `None` and the caller falls back.
    ///
    /// `within`: when given, only its members can be returned (the caller
    /// intersects with it anyway); the union is kept as a bitset so a broad
    /// range used as a filter never builds a large `BTreeSet`.
    pub fn documents_for_term_scan_internal(
        &self,
        index: &str,
        field: &str,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        accept: &mut dyn FnMut(&str) -> Option<bool>,
        within: Option<&BTreeSet<u32>>,
    ) -> Option<BTreeSet<u32>> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Some(BTreeSet::new());
        };
        let mut accepted = Vec::new();
        for term in data.index.range_terms(field, lower, upper) {
            match accept(&term) {
                None => return None,
                Some(true) => accepted.push(term),
                Some(false) => {}
            }
        }
        let mut bits: Vec<u64> = Vec::new();
        for term in &accepted {
            for doc_id in data.index.term_doc_ids(field, term) {
                let word = (doc_id >> 6) as usize;
                if word >= bits.len() {
                    bits.resize(word + 1, 0);
                }
                bits[word] |= 1_u64 << (doc_id & 63);
            }
        }
        let is_set = |doc_id: u32| {
            bits.get((doc_id >> 6) as usize)
                .is_some_and(|word| word & (1_u64 << (doc_id & 63)) != 0)
        };
        Some(match within {
            Some(within) => within.iter().copied().filter(|&id| is_set(id)).collect(),
            None => bits
                .iter()
                .enumerate()
                .flat_map(|(word_idx, &word)| {
                    let base = (word_idx as u32) << 6;
                    (0..64_u32)
                        .filter(move |bit| word & (1_u64 << bit) != 0)
                        .map(move |bit| base + bit)
                })
                .collect(),
        })
    }

    /// Checked form of [`Self::documents_for_term_scan_internal`] for
    /// exact candidate resolution (P0-1): every accepted term reads
    /// through [`DocumentIndex::visit_term_doc_ids_checked`]; the decline
    /// (`accept` returning `None`) is preserved as `Ok(None)`.
    ///
    /// Lot 6a.2: the union is fed straight into the bitset, so a broad range
    /// walk no longer materializes a `df` `Vec` and its `df` frequencies per
    /// term. The slice handed to the visitor is layout-dependent: on a
    /// disk-backed dictionary it is ONE block (`BLOCK_SIZE` identifiers at
    /// most, from the walk's reused buffers), while on the RAM layout it is
    /// borrowed in groups of at most 4096 ids to bound cancellation latency.
    pub fn documents_for_term_scan_internal_checked(
        &self,
        index: &str,
        field: &str,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        accept: &mut dyn FnMut(&str) -> Option<bool>,
        within: Option<&[u32]>,
    ) -> Result<Option<Vec<u32>>, PostingsReadError> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(Some(Vec::new()));
        };
        data.term_scan_internal_checked(field, lower, upper, accept, within)
    }

    /// Match set of a predicate on the JSON VALUES of the top-level `date`
    /// field `field`, evaluated once per distinct term instead of once per
    /// document. Exact only when every indexed value is one term that
    /// rebuilds it ([`IndexReader::doc_value_kind`]): `Ok(None)` otherwise,
    /// and the caller keeps its `_source` path. The certificate and the
    /// postings are read under ONE guard, so no write lands between them.
    pub(crate) fn documents_for_date_values_checked(
        &self,
        index: &str,
        field: &str,
        accept: &dyn Fn(&Value) -> bool,
        within: Option<&[u32]>,
    ) -> Result<Option<Vec<u32>>, PostingsReadError> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(Some(Vec::new()));
        };
        let reader = IndexReader {
            index,
            data,
            bounded_search: self.bounded_search,
        };
        let Some(kind) = reader.doc_value_kind(field) else {
            return Ok(None);
        };
        data.term_scan_internal_checked(
            field,
            std::ops::Bound::Unbounded,
            std::ops::Bound::Unbounded,
            &mut |term| doc_values::value_from_term(term, kind).map(|value| accept(&value)),
            within,
        )
    }

    /// CPU lot 4a review (P2): the certificate gate of the restricted range
    /// regime, on its own — the caller asks this BEFORE walking the term
    /// dictionary for the posting estimate, so a clause no column can serve
    /// pays nothing but the refusal. `Ok(false)` = keep the term walk.
    /// A column that cannot be read back is a
    /// [`surch_index::document_index::SubfieldColumnReadError`], never a
    /// refusal.
    pub fn certifies_range_ordinal(
        &self,
        index: &str,
        field: &str,
        within: &[u32],
    ) -> Result<bool, surch_index::document_index::SubfieldColumnReadError> {
        #[cfg(test)]
        if SUBFIELD_READ_FAIL_FOR_TEST.with(std::cell::Cell::get) {
            return Err(surch_index::document_index::SubfieldColumnReadError {
                field_path: field.to_owned(),
            });
        }
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(false);
        };
        data.index
            .certifies_range_ordinal(&data.mapping, field, within)
    }

    /// CPU lot 4a.2: keep the members of `within` (ascending internal ids)
    /// whose `field` value lies in the clause's byte window, answered from
    /// the segment's certified lexical column — one code read per candidate,
    /// instead of one postings block per dictionary term. `Ok(None)` means a
    /// segment refuses the certificate (or holds no such column): the caller
    /// keeps the term walk, never a partial answer. A column that cannot be
    /// read back is a [`surch_index::document_index::SubfieldColumnReadError`],
    /// never a silently missing document.
    pub fn candidates_for_range_ordinal(
        &self,
        index: &str,
        field: &str,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        within: &[u32],
    ) -> Result<Option<Vec<u32>>, surch_index::document_index::SubfieldColumnReadError> {
        if !self.certifies_range_ordinal(index, field, within)? {
            return Ok(None);
        }
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(None);
        };
        let bounds = surch_index::document_index::RangeOrdinalBounds::new(lower, upper);
        data.index
            .range_ordinal_candidates(&data.mapping, field, &bounds, within)
    }

    /// CPU lot 4a.2: the number of postings a `range` term walk would union
    /// for the same window — the cost the restricted column read is compared
    /// against. Dictionary metadata only, no postings decode.
    pub fn estimated_range_postings(
        &self,
        index: &str,
        field: &str,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
        accept: &mut dyn FnMut(&str) -> bool,
    ) -> Result<Option<u64>, PostingsReadError> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return Ok(Some(0));
        };
        let mut total = 0_u64;
        for term in data.index.range_terms(field, lower, upper) {
            if accept(&term) {
                total = total.saturating_add(data.index.estimated_term_doc_freq(field, &term)?);
            }
        }
        Ok(Some(total))
    }

    /// Optimisation #11: leapfrog conjunction over single-term clauses.
    /// `clauses` is the FULL conjunction — every `(field, value)` must match.
    /// Returns `Some(intersected internal doc-ids)` when EVERY clause analyses
    /// to exactly one term (so it maps to a single posting list and the
    /// galloping walk applies); `None` when any clause is multi-token or empty,
    /// in which case the caller falls back to the generic `BTreeSet` candidate
    /// path. Parity: the result equals the intersection of the clauses' match
    /// sets — `conjunction_hits_internal` enforces that.
    pub fn conjunction_leapfrog(
        &self,
        index: &str,
        clauses: &[(&str, &str, bool)],
    ) -> Option<Vec<u32>> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get(index)?;
        let mut terms: Vec<(String, String)> = Vec::with_capacity(clauses.len());
        for &(field, value, is_term) in clauses {
            // Unified term guard, TERM clauses only (`is_term`): a raw
            // empty term clause declines to the generic path (which
            // rejects it) instead of analysing it to an empty token and
            // reading the empty posting. MATCH clauses keep the base
            // semantics exactly — a raw `""` match analysed to a single
            // token (e.g. the exotic normalizer) still reads its posting.
            if is_term && !term_raw_value_accepted(field, value) {
                return None;
            }
            // Fix2 P1-1 (relecture codex 2712): a TERM clause on an
            // object-typed field matches nothing (ES 8.6.1) — the
            // whole conjunction is empty, never the serialized-object
            // posting intersection. MATCH clauses keep the base
            // semantics exactly (is_term == false, untouched here).
            if is_term && term_field_is_object(&data.mapping, field) {
                return Some(Vec::new());
            }
            let mut toks = normalized_terms_for_field(value, field, &data.mapping);
            // Single-token only: a multi-token match is a per-token OR/AND that
            // does not reduce to one posting list — let the caller fall back.
            if toks.len() != 1 {
                return None;
            }
            terms.push((field.to_string(), toks.remove(0)));
        }
        Some(data.conjunction_hits_internal(index, &terms))
    }

    /// Fused single-token conjunction scoring — the deces `bool`/`full` tail
    /// closer (campaign #18). `clauses` are the required single-clause `(field,
    /// raw_value)` leaves of the deces shape (extracted by
    /// `reduce_deces_conjunction` in `search.rs`); every leaf must match.
    ///
    /// `run_topk_exact_bool` otherwise resolves the intersection, throws the
    /// `freq` away, then re-derives it per candidate per term with a
    /// `binary_search` O(log df) inside `bm25_field_score` — the measured CPU
    /// tail. This walks the intersection ONCE over the SoA `doc_ids`/`freqs`
    /// slices (Lot C Phase 1 levier 5; driver = rarest term, galloping cursors
    /// over the rest), capturing each term's `freq` at the matched position
    /// (O(1), `freqs[idx]`, same index the galloping cursor just landed on in
    /// `doc_ids`) and accumulating the BM25 sum inline.
    ///
    /// Returns `Some(scored)` — one `(score, doc_id)` per intersected candidate,
    /// ascending — **bit-identical** to `score_for_query` for this shape:
    /// `score = if S > 0 { S } else { 1.0 }`, `S = Σ_term bm25(term)` dropping a
    /// term scoring exactly `1.0` (the generic `should` sum's placeholder
    /// filter). `Some(empty)` means the intersection is empty. Returns `None` to
    /// DECLINE — a custom search-analyzer field (its recall token differs from
    /// its scoring token, so a captured `freq` would not match the generic
    /// scorer) or a value that is not exactly one token — so the caller falls
    /// back to the generic, oracle-equivalent path.
    pub fn fused_conjunction_scores(
        &self,
        index: &str,
        clauses: &[(&str, &str)],
    ) -> Option<Vec<(f64, u32)>> {
        self.fused_conjunction_scores_with_mode(index, clauses, FusedConjunctionScoreMode::Should)
    }

    /// Calcule deux feuilles `bool.must` mono-token sans perdre une
    /// contribution BM25 égale à `1.0`; toute autre forme décline.
    pub fn fused_must_scores(
        &self,
        index: &str,
        clauses: &[(&str, &str)],
    ) -> Option<Vec<(f64, u32)>> {
        if clauses.len() != 2 {
            return None;
        }
        self.fused_conjunction_scores_with_mode(index, clauses, FusedConjunctionScoreMode::Must)
    }

    fn fused_conjunction_scores_with_mode(
        &self,
        index: &str,
        clauses: &[(&str, &str)],
        mode: FusedConjunctionScoreMode,
    ) -> Option<Vec<(f64, u32)>> {
        if clauses.is_empty() {
            return None;
        }
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get(index)?;

        // L7: a `match` on a numeric / date field is a constant-score point
        // query in ES, not BM25 — the generic scorer handles it.
        if clauses.iter().any(|&(field, _)| {
            crate::search::field_scoring_kind(&data.mapping, field)
                == crate::search::FieldScoringKind::Constant
        }) {
            return None;
        }

        // P2 couvre maintenant le disque et le multi-segment avec une lecture
        // checked : un `bool.must` direct peut donc emprunter ce chemin sans
        // confondre l'absence locale d'un terme avec une erreur de lecture.
        if data.index.postings_disk_backed() {
            return Self::fused_conjunction_scores_disk(index, data, clauses, mode);
        }

        // Per-term: field stats + the SoA doc_ids/freqs channels (Lot C Phase 1
        // levier 5 — `doc_id` is only ever stored once, in `doc_ids`; `freqs` is
        // index-aligned with it so the matched `freq` is still an O(1) lookup at
        // the same index the galloping cursor landed on). `doc_freq ==
        // doc_ids.len()` (one posting per doc), matching `bm25_field_score`'s
        // `term_stats.doc_freq`.
        struct TermCtx<'a> {
            field_stats: FieldScoringStats<'a>,
            doc_freq: u64,
            doc_ids: &'a [u32],
            freqs: &'a [u32],
            roaring: Option<&'a RoaringDocSet>,
            /// L7: keyword (`IndexOptions.DOCS`) — scored with `freq = 1`.
            docs_only: bool,
        }
        let mut terms: Vec<TermCtx<'_>> = Vec::with_capacity(clauses.len());
        for &(field, value) in clauses {
            // The generic path recalls AND scores with the field's search
            // analysis (`IndexMapping::search_terms`, L2). The fused walk
            // captures the recall token's freq and scores it, so it applies
            // only when that analysis yields a SINGLE token.
            let recall = normalized_terms_for_field(value, field, &data.mapping);
            if recall.len() != 1 {
                return None;
            }
            let token = recall.into_iter().next().expect("len checked == 1");
            let list = match data.index.postings_with_block_metas(field, &token) {
                Some(list) if !list.doc_ids().is_empty() => list,
                // A required term with no postings ⇒ the intersection is empty.
                _ => return Some(Vec::new()),
            };
            let field_stats = data.field_scoring_stats(field)?;
            terms.push(TermCtx {
                field_stats,
                doc_freq: list.doc_ids().len() as u64,
                doc_ids: list.doc_ids(),
                freqs: list.freqs(),
                roaring: list.roaring(),
                docs_only: matches!(
                    crate::search::field_scoring_kind(&data.mapping, field),
                    crate::search::FieldScoringKind::Bm25 { docs_only: true }
                ),
            });
        }

        // Drive the rarest term; gallop the others.
        terms.sort_by_key(|t| t.doc_ids.len());
        let config = Bm25Config::default();

        // Monotonic galloping freq lookup over a term's SoA doc_ids/freqs: the
        // matched `freq` for `doc_id`, advancing `cursor` forward (ascending
        // `doc_id` callers only). Branchless `partition_point` like the walk.
        let freq_at = |doc_ids: &[u32], freqs: &[u32], cursor: &mut usize, doc_id: u32| -> u32 {
            let rest = &doc_ids[(*cursor).min(doc_ids.len())..];
            let mut hi = 1usize;
            while hi < rest.len() && rest[hi] < doc_id {
                hi <<= 1;
            }
            let lo = hi >> 1;
            let hi = hi.min(rest.len());
            let offset = lo + rest[lo..hi].partition_point(|&d| d < doc_id);
            *cursor += offset;
            match doc_ids.get(*cursor) {
                Some(&found) if found == doc_id => freqs[*cursor],
                _ => 0,
            }
        };

        // One term's BM25 contribution — replicates `term_bm25_score` (search.rs)
        // exactly (same `bm25_score` primitive + guards) but with the captured
        // `freq`. The caller sums the contributions in `f64` and casts the sum
        // to `f32` (Lucene `ConjunctionScorer` / `WANDScorer`).
        let term_contrib = |t: &TermCtx<'_>, doc_id: u32, freq: u32| -> f64 {
            if freq == 0 || t.doc_freq == 0 || t.doc_freq > t.field_stats.doc_count {
                return fused_bm25_contribution(None, mode);
            }
            let doc_len = if t.field_stats.norms_enabled {
                match t.field_stats.doc_len(doc_id) {
                    Some(len) => len,
                    None => return fused_bm25_contribution(None, mode),
                }
            } else {
                1
            };
            let freq = if t.docs_only { 1 } else { freq };
            let score = bm25_score(
                config,
                t.field_stats.doc_count,
                t.doc_freq,
                u64::from(freq),
                doc_len,
                t.field_stats.avg_doc_len,
            )
            .ok();
            fused_bm25_contribution(score, mode)
        };

        // A1 fast path: two high-`df` terms (the deces bool/full tail) whose
        // intersection is a dense posting-list overlap. AND their precomputed
        // roaring bitmaps word-parallel (`u64 & u64`, 64 doc_ids per op) instead
        // of the scalar O(df_rare) walk, then capture each term's `freq` with a
        // monotonic galloping sweep. Bit-identical to the walk below: the
        // intersection set is identical (roaring module is oracle-tested), the
        // `freq` is the same `freqs[idx]`, and the score formula is the same
        // `term_contrib` sum with the `!= 1.0` filter.
        if terms.len() == 2 {
            if let (Some(r0), Some(r1)) = (terms[0].roaring, terms[1].roaring) {
                let mut result: Vec<u32> = Vec::new();
                r0.intersect_for_each(r1, |doc_id| result.push(doc_id));
                let mut scored: Vec<(f64, u32)> = Vec::with_capacity(result.len());
                let (mut c0, mut c1) = (0usize, 0usize);
                for (i, doc_id) in result.into_iter().enumerate() {
                    Stage::Scoring.at(i).ok()?;
                    let f0 = freq_at(terms[0].doc_ids, terms[0].freqs, &mut c0, doc_id);
                    let f1 = freq_at(terms[1].doc_ids, terms[1].freqs, &mut c1, doc_id);
                    let sum =
                        term_contrib(&terms[0], doc_id, f0) + term_contrib(&terms[1], doc_id, f1);
                    scored.push((f64::from(sum as f32), doc_id));
                }
                return Some(scored);
            }
        }

        // Follower galloping cursors over the SoA doc_ids/freqs. Monotonic:
        // driver doc_ids ascend strictly (one posting per doc), so each cursor
        // only moves forward.
        let mut cursors: Vec<usize> = vec![0; terms.len()];
        let mut scored: Vec<(f64, u32)> = Vec::new();
        'docs: for (driver_idx, &doc_id) in terms[0].doc_ids.iter().enumerate() {
            Stage::Scoring.at(driver_idx).ok()?;
            let mut sum = term_contrib(&terms[0], doc_id, terms[0].freqs[driver_idx]);
            for i in 1..terms.len() {
                let follower = &terms[i];
                let pos = cursors[i];
                let rest = &follower.doc_ids[pos..];
                // Galloping (exponential bound) + branchless `partition_point`:
                // first posting with `doc_id >= target`.
                let mut hi = 1usize;
                while hi < rest.len() && rest[hi] < doc_id {
                    hi <<= 1;
                }
                let lo = hi >> 1;
                let hi = hi.min(rest.len());
                let offset = lo + rest[lo..hi].partition_point(|&d| d < doc_id);
                cursors[i] = pos + offset;
                match follower.doc_ids.get(cursors[i]) {
                    Some(&found) if found == doc_id => {
                        sum += term_contrib(follower, doc_id, follower.freqs[cursors[i]]);
                    }
                    // Absent from this follower ⇒ not in the intersection.
                    _ => continue 'docs,
                }
            }
            scored.push((f64::from(sum as f32), doc_id));
        }
        Some(scored)
    }

    /// Lot P2 : scoring fusionné checked, segment par segment. Chaque terme
    /// porte son `df` global pour l'IDF, même lorsqu'il est absent d'un autre
    /// segment ; seul le choix du driver utilise le `df` local. Une erreur de
    /// lecture abandonne les scores temporaires et décline vers la référence.
    fn fused_conjunction_scores_disk(
        index_name: &str,
        data: &InMemoryIndex,
        clauses: &[(&str, &str)],
        mode: FusedConjunctionScoreMode,
    ) -> Option<Vec<(f64, u32)>> {
        let mut segmented_terms = Vec::with_capacity(clauses.len());
        let mut scoring_terms = Vec::with_capacity(clauses.len());
        let mut block_metrics = P2DiskBlockMetrics::default();
        for &(field, value) in clauses {
            let recall = normalized_terms_for_field(value, field, &data.mapping);
            if recall.len() != 1 {
                block_metrics.observe_segmented(&segmented_terms);
                block_metrics.publish(index_name, &data.index);
                return None;
            }
            let token = recall.into_iter().next().expect("len checked == 1");
            let postings = match data.index.segmented_postings_checked(field, &token) {
                Ok(Some(postings)) => postings,
                // Le terme est absent de tous les segments : l'AND est vide.
                Ok(None) => {
                    block_metrics.observe_segmented(&segmented_terms);
                    block_metrics.publish(index_name, &data.index);
                    return Some(Vec::new());
                }
                // Une erreur checked doit décliner AVANT compteur et
                // finalisation : le chemin générique reste seul autorisé à
                // produire la réponse compatible.
                Err(error) => {
                    block_metrics.observe_segmented(&segmented_terms);
                    block_metrics.observe_construction_error(&error);
                    block_metrics.publish(index_name, &data.index);
                    return None;
                }
            };
            let Some(field_stats) = data.field_scoring_stats(field) else {
                // Même une construction de statistiques incomplète doit
                // conserver le coût des termes déjà ouverts avant le déclin.
                block_metrics.observe_segmented(&segmented_terms);
                block_metrics.publish(index_name, &data.index);
                return None;
            };
            let docs_only = matches!(
                crate::search::field_scoring_kind(&data.mapping, field),
                crate::search::FieldScoringKind::Bm25 { docs_only: true }
            );
            scoring_terms.push((field_stats, postings.global_df(), docs_only));
            segmented_terms.push(postings);
        }

        let config = Bm25Config::default();

        let term_contrib = |field_stats: &FieldScoringStats<'_>,
                            doc_freq: u64,
                            docs_only: bool,
                            doc_id: u32,
                            freq: u32|
         -> f64 {
            if freq == 0 || doc_freq == 0 || doc_freq > field_stats.doc_count {
                return fused_bm25_contribution(None, mode);
            }
            let doc_len = if field_stats.norms_enabled {
                match field_stats.doc_len(doc_id) {
                    Some(len) => len,
                    None => return fused_bm25_contribution(None, mode),
                }
            } else {
                1
            };
            let score = bm25_score(
                config,
                field_stats.doc_count,
                doc_freq,
                u64::from(if docs_only { 1 } else { freq }),
                doc_len,
                field_stats.avg_doc_len,
            )
            .ok();
            fused_bm25_contribution(score, mode)
        };

        let mut scored: Vec<(f64, u32)> = Vec::new();
        for segment_idx in 0..data.index.segment_count() {
            let mut cursors = Vec::with_capacity(segmented_terms.len());
            let mut missing_clause = false;
            for (clause_idx, postings) in segmented_terms.iter_mut().enumerate() {
                match postings.cursor_at_mut(segment_idx) {
                    Some(cursor) => cursors.push((clause_idx, cursor)),
                    // Une clause absente rend seulement ce segment vide.
                    None => {
                        missing_clause = true;
                    }
                }
            }
            if missing_clause {
                continue;
            }
            cursors.sort_by_key(|(_, cursor)| cursor.local_df());
            let segment_result = (|| -> Result<(), ()> {
                let (driver, followers) = cursors.split_at_mut(1);
                let (driver_clause, driver_cursor) = &mut driver[0];
                let mut current = Vec::with_capacity(followers.len());
                for (_, follower) in followers.iter_mut() {
                    current.push(match follower.advance_to_with_status(0) {
                        SegmentPostingsAdvance::Found(doc_id) => Some(doc_id),
                        SegmentPostingsAdvance::Exhausted => None,
                        SegmentPostingsAdvance::Error => return Err(()),
                    });
                }

                let mut next_probe = 0u32;
                let mut frequencies = vec![0u32; scoring_terms.len()];
                'docs: for probe in 0.. {
                    Stage::Scoring.at(probe).map_err(|_| ())?;
                    let doc_id = match driver_cursor.advance_to_with_status(next_probe) {
                        SegmentPostingsAdvance::Found(doc_id) => doc_id,
                        SegmentPostingsAdvance::Exhausted => break,
                        SegmentPostingsAdvance::Error => return Err(()),
                    };
                    next_probe = doc_id.saturating_add(1);
                    frequencies[*driver_clause] = driver_cursor.freq();
                    for (follower_idx, (clause_idx, follower)) in followers.iter_mut().enumerate() {
                        if current[follower_idx].is_some_and(|found| found < doc_id) {
                            current[follower_idx] = match follower.advance_to_with_status(doc_id) {
                                SegmentPostingsAdvance::Found(found) => Some(found),
                                SegmentPostingsAdvance::Exhausted => None,
                                SegmentPostingsAdvance::Error => return Err(()),
                            };
                        }
                        if current[follower_idx] != Some(doc_id) {
                            continue 'docs;
                        }
                        frequencies[*clause_idx] = follower.freq();
                    }
                    // L'ordre de sommation suit les clauses de la requête,
                    // jamais le tri local des drivers : les bits restent stables.
                    let mut sum = 0.0;
                    for (clause_idx, (field_stats, doc_freq, docs_only)) in
                        scoring_terms.iter().enumerate()
                    {
                        sum += term_contrib(
                            field_stats,
                            *doc_freq,
                            *docs_only,
                            doc_id,
                            frequencies[clause_idx],
                        );
                    }
                    scored.push((f64::from(sum as f32), doc_id));
                    #[cfg(test)]
                    if consommer_erreur_p2_tardive_injectee() {
                        return Err(());
                    }
                }
                Ok(())
            })();
            drop(cursors);
            if segment_result.is_err() {
                block_metrics.observe_segmented(&segmented_terms);
                block_metrics.publish(index_name, &data.index);
                return None;
            }
        }
        block_metrics.observe_segmented(&segmented_terms);
        block_metrics.publish(index_name, &data.index);
        Some(scored)
    }

    /// Chantier C2 : top-K d'un `match` mono-terme en UNE SEULE lecture
    /// streamée des postings, sans aucune structure dimensionnée sur `df`.
    ///
    /// Le chemin de référence (`search::topk_scored_documents_reference`)
    /// paie, pour rendre `size` documents : un décodage intégral du terme au
    /// rappel (`InMemoryIndex::match_hits_disk`), un SECOND décodage dans
    /// les slices de MaxScore, une reconstruction
    /// des `BlockMeta` en rebalayant les `freqs`, un balayage de plus pour
    /// `max_term_freq`, puis une `BTreeMap<u32, f64>` de `df` entrées
    /// convertie en `Vec<(f64, u32)>` de `df` éléments — trois structures de
    /// taille `df` pour n'en garder que `size`.
    ///
    /// Cette fonction applique au `match` mono-terme le patron que
    /// [`Self::fused_conjunction_scores_disk`] utilise déjà pour la
    /// conjonction : des curseurs checked par segment
    /// ([`DocumentIndex::segmented_postings_checked`]), une avance monotone
    /// qui capture la `freq` à la position trouvée, et le score poussé
    /// directement dans le TopN borné à `limit`. Aucune allocation en O(df) :
    /// seuls le répertoire de blocs (`df/128`) et le TopN (`limit`) vivent.
    ///
    /// **Équivalence.** La sémantique de référence d'un token unique est
    /// « pour chaque posting de `df`, dans l'ordre croissant de `doc_id` :
    /// ignorer `freq == 0`, ignorer une `doc_len` absente ou nulle, sinon
    /// `bm25(freq, doc_len) * boost` », avec `boost == 1` puisque la garde
    /// ci-dessous impose un token unique, puis top-K par
    /// `crate::search::scored_pair_ordering`.
    ///
    /// **Chantier C1 — terminaison anticipée.** Le seuil compétitif VIT
    /// désormais dans cette boucle : dès que le TopN est plein, un document
    /// n'est traité que si son score MAJORÉ (`bm25(freq, min_doc_len)`)
    /// dépasse STRICTEMENT le K-ième meilleur. La strictesse est licite parce
    /// que les `doc_id` sortent en ordre croissant et que le départage se
    /// fait sur `doc_id` croissant : un ex æquo ultérieur perd. Les documents
    /// ainsi écartés sont exactement ceux que `TopN::push` aurait rejetés, la
    /// fenêtre rendue est donc INCHANGÉE au bit près.
    ///
    /// `total` reste le `df` du terme, obtenu de l'entrée de terme SANS
    /// décoder un posting : la terminaison anticipée du scoring ne peut donc
    /// pas dégrader `hits.total`, dans AUCUN mode de `track_total_hits` — y
    /// compris `Exact`, où le comptage doit rester exhaustif.
    ///
    /// Retourne `None` pour DÉCLINER — le chemin de référence reprend alors
    /// la requête intégralement. Le déclin est la seule réponse à toute
    /// situation où l'équivalence bit-à-bit n'est pas démontrable : requête
    /// multi-token, analyse de rappel différente de l'analyse de scoring,
    /// statistiques de champ absentes, `df` incohérent, ou erreur de lecture
    /// checked (`SegmentPostingsAdvance::Error`), qui n'est jamais contournée.
    fn single_term_match_topk_streamed(
        data: &InMemoryIndex,
        field: &str,
        value: &str,
        limit: usize,
    ) -> Option<(Vec<(f64, u32)>, u64)> {
        if field.trim().is_empty() || value.is_empty() {
            return None;
        }
        // Le rappel et le scoring doivent porter sur EXACTEMENT le même
        // token unique. C'est cette garde qui rend le boost de répétition
        // égal à 1 et le `total` égal au `df` du terme.
        let recall = normalized_terms_for_field(value, field, &data.mapping);
        if recall.len() != 1 {
            return None;
        }
        let token = recall.into_iter().next().expect("len checked == 1");
        // Tombstoned indices cannot use raw `global_df()` as exact `total_hits`.
        if data.index.has_unpurged_dead() {
            return None;
        }

        let field_stats = data.field_scoring_stats(field)?;
        if field_stats.doc_count == 0 {
            return None;
        }
        // L7: numeric / date `match` is constant-score in ES (generic path);
        // keyword fields score with `freq = 1` (`IndexOptions.DOCS`).
        let docs_only = match crate::search::field_scoring_kind(&data.mapping, field) {
            crate::search::FieldScoringKind::Constant => return None,
            crate::search::FieldScoringKind::Bm25 { docs_only } => docs_only,
        };

        let mut postings = match data.index.segmented_postings_checked(field, &token) {
            Ok(Some(postings)) => postings,
            // Terme absent de tous les segments : `df == 0`, aucun hit —
            // identique au `candidates.is_empty()` de la référence.
            Ok(None) => return Some((Vec::new(), 0)),
            // Une erreur checked décline vers la référence sans jamais
            // publier de préfixe partiel.
            Err(_) => return None,
        };

        let total = postings.global_df();
        // `size:0` : la référence calcule le total puis retourne avant tout
        // contexte de scoring. Même valeur, sans lire un seul bloc.
        if limit == 0 {
            return Some((Vec::new(), total));
        }
        // Les deux gardes sur lesquelles `maxscore_match` abandonne au
        // profit de la boucle générique. Décliner les reproduit.
        if total == 0 || total > field_stats.doc_count {
            return None;
        }
        let scorer = Bm25TermScorer::new(
            Bm25Config::default(),
            field_stats.doc_count,
            total,
            field_stats.avg_doc_len,
        )
        .ok()?;
        let norms_enabled = field_stats.norms_enabled;
        // Chantier C1 — minorant PROUVÉ de `doc_len` sur ce champ. BM25 est
        // décroissant en `doc_len` (le terme `b * doc_len / avg_doc_len` ne
        // fait que grossir le dénominateur, et chaque opération IEEE est
        // monotone en chacun de ses arguments), donc
        // `score(tf, min_doc_len) >= score(tf, doc_len)` pour tout
        // `doc_len >= min_doc_len`. `FieldLengthStats::min_doc_len` est
        // maintenu comme un MINIMUM des longueurs reconstruites et n'est
        // agrégé qu'en min-des-min entre segments : une suppression ne peut
        // que le laisser en dessous du vrai minimum, jamais au-dessus. Sans
        // normes, `doc_len` vaut 1 partout et le majorant est le score exact.
        let min_doc_len_bound: u64 = if norms_enabled {
            field_stats.min_doc_len().unwrap_or(1)
        } else {
            1
        };

        // Le comparateur est LE comparateur du top-K scoré, importé et non
        // recopié : score décroissant puis `doc_id` croissant. Sur ce corpus
        // presque tous les scores sont égaux, le départage par `doc_id` est
        // donc la règle nominale, pas un cas limite.
        let mut topn = TopN::new(limit, crate::search::scored_pair_ordering);
        // Chantier C1 — seuil compétitif VIVANT. Il est relevé à chaque
        // remplacement dans le TopN, pas entre tokens (il n'y en a qu'un), et
        // sa comparaison est STRICTE : les `doc_id` sortent en ordre
        // croissant, donc un document ultérieur ex æquo avec le K-ième perd
        // son départage et ne peut pas entrer. Cf.
        // `surch_search::topk::MinCompetitiveScore`, qui porte la preuve.
        let mut min_competitive = MinCompetitiveScore::unset();
        let mut docs_scored = 0u64;
        let mut docs_elagues = 0u64;
        for segment_idx in 0..data.index.segment_count() {
            let Some(cursor) = postings.cursor_at_mut(segment_idx) else {
                continue;
            };
            // Avance monotone `doc_id + 1` : le même « next » streamé que le
            // driver de `fused_conjunction_scores_disk`. Les segments sont
            // parcourus dans l'ordre croissant de `doc_base` et chacun ne
            // couvre que sa propre plage, donc les `doc_id` sortent
            // globalement croissants — l'ordre exact de la `BTreeMap` de la
            // référence.
            let mut next_probe = 0u32;
            for probe in 0.. {
                Stage::Scoring.at(probe).ok()?;
                let doc_id = match cursor.advance_to_with_status(next_probe) {
                    SegmentPostingsAdvance::Found(doc_id) => doc_id,
                    SegmentPostingsAdvance::Exhausted => break,
                    SegmentPostingsAdvance::Error => return None,
                };
                next_probe = doc_id.saturating_add(1);
                let freq = cursor.freq();
                if freq == 0 {
                    continue;
                }
                let term_freq = if docs_only { 1 } else { u64::from(freq) };
                // Chantier C1 — élagage AVANT la lecture aléatoire de
                // `doc_len`, qui est le poste dominant restant de cette
                // boucle (un défaut de cache par document dans un tableau
                // dense de 28,9 Mo). `score(tf, min_doc_len)` majore le score
                // réel de CE document ; si ce majorant n'est pas strictement
                // au-dessus du K-ième meilleur, `TopN::push` le rejetterait
                // de toute façon — on saute donc la lecture et le calcul,
                // sans changer d'un bit la fenêtre rendue.
                //
                // `is_armed()` court-circuite : tant que le TopN n'est pas
                // plein, le majorant serait calculé pour rien.
                if min_competitive.is_armed()
                    && !min_competitive.admits(scorer.score(term_freq, min_doc_len_bound))
                {
                    docs_elagues += 1;
                    continue;
                }
                let doc_len = if norms_enabled {
                    match field_stats.doc_len(doc_id) {
                        Some(len) if len > 0 => len,
                        _ => continue,
                    }
                } else {
                    1
                };
                // `* boost` est omis : la garde impose `boost == 1.0`, et
                // `x * 1.0 == x` bit-à-bit pour tout `f64` non-NaN (le
                // scorer, validé fini, n'en produit pas).
                docs_scored += 1;
                topn.push((scorer.score(term_freq, doc_len), doc_id));
                if let Some(&(kieme_meilleur, _)) = topn.worst_when_full() {
                    min_competitive.observe_kth_best(kieme_meilleur);
                }
            }
        }
        // Publication UNE FOIS par requête (jamais par document : un
        // `metrics::counter!` par posting coûterait plus cher que ce qu'il
        // mesure). `surch_dbg_c1_stream_docs_pruned_total` est la preuve
        // exploitable que la terminaison anticipée est engagée : sans lui, un
        // gain non réalisé passerait inaperçu.
        metrics::counter!("surch_dbg_c1_stream_docs_scored_total").increment(docs_scored);
        metrics::counter!("surch_dbg_c1_stream_docs_pruned_total").increment(docs_elagues);
        #[cfg(test)]
        observer_elagage_c1_pour_test(docs_scored, docs_elagues);
        Some((topn.into_sorted_vec(), total))
    }

    /// Candidate set of a `should`-all-required conjunction of `match` clauses
    /// WITHOUT materialising any clause's full token union — the deces bool/full
    /// tail (#20: `posting_candidate_ids` spent ~7.5ms p95 building the
    /// `jean ∪ pierre` BTreeSet for a compound prénom, only to intersect down to
    /// ≤10 docs). Each clause is `(field, value, require_all_terms)`; a doc
    /// matches a clause when it has ANY token (OR) / ALL tokens (AND).
    ///
    /// Drives the clause with the smallest size estimate (∑df for OR, min df for
    /// AND), materialises ONLY its matching docs, then keeps those that are
    /// members of every other clause (a `binary_search` per token over the
    /// ascending `doc_id` channel — no union allocation). Returns the matching
    /// doc ids ascending, bit-identical to the intersection-of-unions.
    pub fn conjunction_of_matches(
        &self,
        index: &str,
        clauses: &[(&str, &str, bool)],
    ) -> Option<Vec<u32>> {
        if clauses.is_empty() {
            return None;
        }
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get(index)?;

        // Lot C `C1b` sous-pas 2: disk-backed path. See
        // `Self::conjunction_of_matches_disk`'s doc comment for why this
        // one (unlike `conjunction_hits_internal`/`fused_conjunction_scores`)
        // takes the design's sanctioned "decode owned, correct first"
        // fallback rather than a pure block-addressed multi-cursor merge.
        if data.index.postings_disk_backed() {
            return Self::conjunction_of_matches_disk(data, clauses);
        }

        // Per clause: its tokens' ascending doc_id slices + the operator.
        struct ClauseTokens<'a> {
            require_all: bool,
            token_doc_ids: Vec<&'a [u32]>,
        }
        let mut clause_tokens: Vec<ClauseTokens<'_>> = Vec::with_capacity(clauses.len());
        for &(field, value, require_all) in clauses {
            let tokens = normalized_terms_for_field(value, field, &data.mapping);
            if tokens.is_empty() {
                return Some(Vec::new());
            }
            let mut token_doc_ids: Vec<&[u32]> = Vec::with_capacity(tokens.len());
            for token in &tokens {
                match data.index.postings_with_block_metas(field, token) {
                    Some(list) => token_doc_ids.push(list.doc_ids()),
                    // Absent token: AND ⇒ the clause (hence the conjunction) is
                    // empty; OR ⇒ this token simply contributes nothing.
                    None if require_all => return Some(Vec::new()),
                    None => {}
                }
            }
            if token_doc_ids.is_empty() {
                // Every token of an OR clause is absent ⇒ matches nothing.
                return Some(Vec::new());
            }
            clause_tokens.push(ClauseTokens {
                require_all,
                token_doc_ids,
            });
        }

        // Size estimate: OR ≈ ∑df (union upper bound), AND ≈ min df.
        let estimate = |c: &ClauseTokens<'_>| -> usize {
            if c.require_all {
                c.token_doc_ids.iter().map(|s| s.len()).min().unwrap_or(0)
            } else {
                c.token_doc_ids.iter().map(|s| s.len()).sum()
            }
        };
        let driver_idx = (0..clause_tokens.len())
            .min_by_key(|&i| estimate(&clause_tokens[i]))
            .expect("clause_tokens is non-empty");

        // Does `doc_id` match clause `c`? (binary_search per token, no alloc.)
        let clause_contains = |c: &ClauseTokens<'_>, doc_id: u32| -> bool {
            if c.require_all {
                c.token_doc_ids
                    .iter()
                    .all(|s| s.binary_search(&doc_id).is_ok())
            } else {
                c.token_doc_ids
                    .iter()
                    .any(|s| s.binary_search(&doc_id).is_ok())
            }
        };

        // Materialise ONLY the driver clause's matching docs (ascending, unique).
        let driver = &clause_tokens[driver_idx];
        let driver_docs: Vec<u32> = if driver.token_doc_ids.len() == 1 {
            // Single token: the posting list IS the matching set, already sorted.
            driver.token_doc_ids[0].to_vec()
        } else if driver.require_all {
            let mut acc: BTreeSet<u32> = driver.token_doc_ids[0].iter().copied().collect();
            for s in &driver.token_doc_ids[1..] {
                let next: BTreeSet<u32> = s.iter().copied().collect();
                acc.retain(|d| next.contains(d));
            }
            acc.into_iter().collect()
        } else {
            let mut acc: BTreeSet<u32> = BTreeSet::new();
            for s in &driver.token_doc_ids {
                acc.extend(s.iter().copied());
            }
            acc.into_iter().collect()
        };

        // Keep driver docs that are members of every OTHER clause.
        let out: Vec<u32> = driver_docs
            .into_iter()
            .filter(|&doc_id| {
                clause_tokens
                    .iter()
                    .enumerate()
                    .all(|(i, c)| i == driver_idx || clause_contains(c, doc_id))
            })
            .collect();
        Some(out)
    }

    /// Lot C `C1b` sous-pas 2: disk-backed counterpart of
    /// [`Self::conjunction_of_matches`]. Unlike the pure leapfrog
    /// conjunctions (`InMemoryIndex::conjunction_hits_disk`,
    /// `Self::fused_conjunction_scores_disk`), this function's per-clause
    /// OR-of-tokens shape does not reduce to a single monotonic cursor as
    /// directly: a clause can match via ANY of several tokens, so
    /// testing "does clause C contain doc_id X" is not one cursor's
    /// `advance_to` but a small union/intersection over several. Rather
    /// than hand-roll a new multi-cursor merge for this one candidate-
    /// resolution helper, every needed token is decoded ONCE, in full,
    /// via [`DocumentIndex::decode_from_segment`] — the design's
    /// sanctioned "decode owned, correct first" fallback — and the REST
    /// of the algorithm below is byte-for-byte [`Self::conjunction_of_matches`]'s,
    /// just sourced from owned `Vec<u32>` instead of
    /// `PostingsList::doc_ids()`. A future sous-pas can revisit this with
    /// a block-addressed multi-cursor merge if it proves hot under disk
    /// mode.
    fn conjunction_of_matches_disk(
        data: &InMemoryIndex,
        clauses: &[(&str, &str, bool)],
    ) -> Option<Vec<u32>> {
        struct ClauseTokensOwned {
            require_all: bool,
            token_doc_ids: Vec<Vec<u32>>,
        }
        let mut clause_tokens: Vec<ClauseTokensOwned> = Vec::with_capacity(clauses.len());
        for &(field, value, require_all) in clauses {
            let tokens = normalized_terms_for_field(value, field, &data.mapping);
            if tokens.is_empty() {
                return Some(Vec::new());
            }
            let mut token_doc_ids: Vec<Vec<u32>> = Vec::with_capacity(tokens.len());
            for token in &tokens {
                match data.index.decode_from_segment(field, token) {
                    Some((doc_ids, _freqs)) => token_doc_ids.push(doc_ids),
                    None if require_all => return Some(Vec::new()),
                    None => {}
                }
            }
            if token_doc_ids.is_empty() {
                return Some(Vec::new());
            }
            clause_tokens.push(ClauseTokensOwned {
                require_all,
                token_doc_ids,
            });
        }

        let estimate = |c: &ClauseTokensOwned| -> usize {
            if c.require_all {
                c.token_doc_ids.iter().map(Vec::len).min().unwrap_or(0)
            } else {
                c.token_doc_ids.iter().map(Vec::len).sum()
            }
        };
        let driver_idx = (0..clause_tokens.len())
            .min_by_key(|&i| estimate(&clause_tokens[i]))
            .expect("clause_tokens is non-empty");

        let clause_contains = |c: &ClauseTokensOwned, doc_id: u32| -> bool {
            if c.require_all {
                c.token_doc_ids
                    .iter()
                    .all(|s| s.binary_search(&doc_id).is_ok())
            } else {
                c.token_doc_ids
                    .iter()
                    .any(|s| s.binary_search(&doc_id).is_ok())
            }
        };

        let driver = &clause_tokens[driver_idx];
        let driver_docs: Vec<u32> = if driver.token_doc_ids.len() == 1 {
            driver.token_doc_ids[0].clone()
        } else if driver.require_all {
            let mut acc: BTreeSet<u32> = driver.token_doc_ids[0].iter().copied().collect();
            for s in &driver.token_doc_ids[1..] {
                let next: BTreeSet<u32> = s.iter().copied().collect();
                acc.retain(|d| next.contains(d));
            }
            acc.into_iter().collect()
        } else {
            let mut acc: BTreeSet<u32> = BTreeSet::new();
            for s in &driver.token_doc_ids {
                acc.extend(s.iter().copied());
            }
            acc.into_iter().collect()
        };

        let out: Vec<u32> = driver_docs
            .into_iter()
            .filter(|&doc_id| {
                clause_tokens
                    .iter()
                    .enumerate()
                    .all(|(i, c)| i == driver_idx || clause_contains(c, doc_id))
            })
            .collect();
        Some(out)
    }

    pub fn documents_by_internal_ids(
        &self,
        index: &str,
        internal_ids: &[u32],
    ) -> Vec<StoredDocument> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            data.documents_by_internal_ids(
                index,
                internal_ids,
                !self.bounded_search && source_fetch_parallel_enabled(),
            )
        })
    }

    /// Hydrate documents carrying their internal `doc_id` (see
    /// `IndexData::documents_with_internal_ids`) so the scoring path skips the
    /// per-doc public-`_id` round-trip.
    pub fn documents_with_internal_ids(
        &self,
        index: &str,
        internal_ids: &[u32],
    ) -> Vec<(u32, StoredDocument)> {
        self.matching_documents_with_internal_ids(index, internal_ids, &|_| true)
    }

    /// [`Self::documents_with_internal_ids`], keeping only the documents
    /// whose `_source` satisfies `accept`. The others are freed one by one
    /// instead of being held together until the last one is read.
    ///
    /// A long list is read from a pinned view, so that writes do not wait for
    /// it. A short one is read under the store's read guard, for less than
    /// the pin costs: `accept` must not lock the store.
    pub(crate) fn matching_documents_with_internal_ids(
        &self,
        index: &str,
        internal_ids: &[u32],
        accept: &dyn Fn(&Value) -> bool,
    ) -> Vec<(u32, StoredDocument)> {
        if internal_ids.len() > READ_UNDER_GUARD_DOCS {
            let Some(view) = self.pin_documents(index) else {
                return Vec::new();
            };
            let ids = view.layered();
            return read_matching_documents(&ids, &view.sources, index, internal_ids, accept);
        }
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            data.documents_with_internal_ids(index, internal_ids, accept)
        })
    }

    /// M4 review P1: the `_source` of the documents
    /// [`Self::documents_with_internal_ids`] would return, without their
    /// public `_id` (no id-map read: liveness comes from the bitsets), for
    /// callers that only filter or key on `_source`.
    pub fn sources_with_internal_ids(
        &self,
        index: &str,
        internal_ids: &[u32],
    ) -> Vec<(u32, Arc<Value>)> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or_else(Vec::new, |data| {
            data.sources_with_internal_ids(internal_ids)
        })
    }

    /// Internal ids of `public_ids` in the published view, the one searches
    /// read.
    pub fn internal_doc_ids(&self, index: &str, public_ids: &[&str]) -> Vec<Option<u32>> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let Some(data) = store.indices.get(index) else {
            return vec![None; public_ids.len()];
        };
        public_ids
            .iter()
            .map(|id| data.layered().resolve_uid(id))
            .collect()
    }

    /// Terms429 lot 3 (review P1-1): run `f` against ONE pinned
    /// generation — a snapshot of the published index (documents,
    /// postings/statistics and sub-field columns share the same `Arc`
    /// generation) plus the matching [`PinnedDocuments`] view, both
    /// taken under one read guard. The guard is released before `f`
    /// runs: a publish meanwhile installs the next generation beside
    /// the snapshot (`Arc::make_mut` copies the shared index at
    /// install), so a long walk reads one coherent generation without
    /// holding back writers. `f` reads only through the reader and
    /// the view it is handed. `None` when the index does not exist.
    pub(crate) fn with_pinned_reader<R>(
        &self,
        index: &str,
        f: impl FnOnce(&IndexReader<'_>, &PinnedDocuments) -> R,
    ) -> Option<R> {
        self.ensure_terms_ready(index);
        let snapshot = {
            let store = self
                .store
                .read()
                .expect("in-memory API state lock should not be poisoned");
            store.indices.get(index)?.pin_snapshot()
            // The guard drops here, before `f` runs: the snapshot's
            // cloned `Arc`s are the pin.
        };
        let view = snapshot.pin_documents();
        let reader = IndexReader {
            index,
            data: &snapshot,
            bounded_search: self.bounded_search,
        };
        Some(f(&reader, &view))
    }

    /// Optimisation #7 + #8: run `f` against a single scoped read guard.
    ///
    /// `ensure_terms_ready` is invoked FIRST (it may take the write lock to
    /// materialise the deferred FST term dictionary) so the subsequent read
    /// guard is held over a consistent, materialised snapshot. Because
    /// `std::sync::RwLock` is writer-preferring and non-reentrant, doing the
    /// (possibly write-locking) materialisation before acquiring the read
    /// guard is what keeps this deadlock-free: `f` must never call back into
    /// an `AppState` method that takes `store.read()` or `store.write()`
    /// while the guard is live — it should read exclusively through the
    /// [`IndexReader`] it is handed.
    ///
    /// The closure receives `Some(reader)` when `index` exists, `None`
    /// otherwise. Threading the whole query (candidate resolution, scoring
    /// context, term-stats lookup, hydration) through this single guard
    /// collapses the prior `~2N+` per-query read-lock acquisitions (one per
    /// scoring-stats lookup, each also re-running `ensure_terms_ready`, plus
    /// candidate + hydration reads) down to one materialise + one read.
    pub fn with_search_reader<R>(
        &self,
        index: &str,
        f: impl FnOnce(Option<IndexReader<'_>>) -> R,
    ) -> R {
        // Materialise the deferred FST build up front (may write-lock).
        // MUST happen before we hold the read guard below: the lock is
        // non-reentrant and writer-preferring, so taking the write lock
        // while a read guard is live would deadlock.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let reader = store.indices.get(index).map(|data| IndexReader {
            index,
            data,
            bounded_search: self.bounded_search,
        });
        f(reader)
    }

    /// The complete published-generation identity of `index` right now
    /// (`None` when the index does not exist): capture it BEFORE
    /// resolving a candidate selection, then validate it against the
    /// pinned reader that walks the selection (terms429 lot 3
    /// re-review P1-1).
    pub(crate) fn index_generation_fingerprint(
        &self,
        index: &str,
    ) -> Option<IndexGenerationFingerprint> {
        self.with_search_reader(index, |reader| {
            reader.map(|reader| reader.generation_fingerprint())
        })
    }

    pub(crate) fn scoring_postings_snapshot(&self, index: &str) -> Option<ScoringPostingsSnapshot> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        IndexReader {
            index,
            data: store.indices.get(index)?,
            bounded_search: self.bounded_search,
        }
        .scoring_postings_snapshot()
    }

    /// PR #29 review #14.28 (P1): run `f` against a reader whose term
    /// dictionary was observed materialised UNDER the very read guard `f`
    /// reads through.
    ///
    /// [`Self::ensure_terms_ready`] alone does not tie the two together: it
    /// publishes BEFORE the read guard is taken, and a write can be
    /// acknowledged in between. The published view stays consistent (it is the
    /// state after some prefix of the writes), but it misses a write that was
    /// complete before the read. The guard is then released, that write
    /// published, and the read retried — at most
    /// [`TERMS_READY_RETRY_BOUND`] rounds.
    ///
    /// Only the window between the publish and the guard counts. Writes
    /// acknowledged while the publish itself ran overlap the read, and with
    /// writers always busy there are always some: retrying on them would
    /// decline every read under load. For the same reason a guard that is not
    /// free at once restarts the window instead of consuming a round.
    ///
    /// `None` means every round lost that race. The caller must then take
    /// its own non-dictionary path (or fail).
    pub(crate) fn with_materialized_terms_reader<R>(
        &self,
        index: &str,
        f: impl FnOnce(Option<IndexReader<'_>>) -> R,
    ) -> Option<R> {
        let acknowledged = |store: &MemoryStore| {
            // A read that publishes nothing misses nothing either.
            let data = store.indices.get(index);
            data.filter(|data| !data.reads_published_only())
                .map(|data| data.writer.acknowledged())
        };
        for _ in 0..TERMS_READY_RETRY_BOUND {
            // Takes the write lock: MUST stay outside the read guard (the
            // lock is non-reentrant and writer-preferring).
            self.ensure_terms_ready(index);
            let mut before = acknowledged(&self.store.read().expect("state lock"));
            // Round-7 P1 test hook: an unrelated write lands in exactly the
            // window this loop closes (no lock is held here).
            #[cfg(test)]
            self.run_terms_ready_transition_for_test(index);
            let store = match self.store.try_read() {
                Ok(store) => store,
                Err(_) => {
                    let store = self
                        .store
                        .read()
                        .expect("in-memory API state lock should not be poisoned");
                    before = acknowledged(&store);
                    store
                }
            };
            let dirty = store
                .indices
                .get(index)
                .is_some_and(|data| data.index.terms_dirty());
            if dirty || acknowledged(&store) != before {
                drop(store);
                continue;
            }
            let reader = store.indices.get(index).map(|data| IndexReader {
                index,
                data,
                bounded_search: self.bounded_search,
            });
            return Some(f(reader));
        }
        None
    }

    /// Round-7 P1 (test only): fire the armed transition of
    /// [`Self::with_materialized_terms_reader`] — a delete landing between
    /// the term-dictionary materialisation and the read guard. It goes
    /// through the ordinary write path, so the index is emptied and left
    /// deferred exactly as a genuinely concurrent delete leaves it (the
    /// bulk write path deliberately skips the gauge refresh that would
    /// materialise straight away). No lock is held here: the write takes the
    /// write guard as it would in production.
    #[cfg(test)]
    fn run_terms_ready_transition_for_test(&self, index: &str) {
        let op = TERMS_READY_TRANSITION_OPS.with(|cell| cell.borrow_mut().pop_front());
        if let Some(op) = op {
            op(self);
            return;
        }
        let Some(id) = TERMS_READY_TRANSITION.with(|cell| cell.borrow_mut().pop_front()) else {
            return;
        };
        self.apply_document_writes(vec![DocumentWriteOperation::Delete {
            index: index.to_owned(),
            id,
        }]);
        // Lot M2: the delete stays sequenced in the unpublished
        // generation, which is exactly the stale window the reader
        // loop now retries on (publish on the next round). Arming N
        // victims therefore exhausts N rounds, as before.
    }

    /// Approximate memory usage for `index`. Returns `None` when the
    /// index does not exist. `stored_fields_bytes` is filled here from
    /// the API-owned `_source` documents (which live outside
    /// [`DocumentIndex`]).
    ///
    /// Lot 1.6: the postings accounting walks the FST term dictionary,
    /// so we materialize any pending deferred build before snapshotting.
    /// Callers on the bulk hot path that don't need accurate gauges
    /// between writes should skip this method until `_refresh`.
    pub fn index_memory_usage(&self, index: &str) -> Option<MemoryUsage> {
        // Lot 1.6: rebuild the FST if writes are pending so the
        // accounting walk does not see a stale snapshot. The
        // `bulk_router_*` path skips `refresh_memory_gauges` between
        // chunks for precisely this reason.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map(Self::memory_usage_of)
    }

    /// Everything [`refresh_memory_gauges`] publishes for `index`, read under
    /// one read lock. Lot M2: it never publishes the pending generation, whose
    /// postings count as builder bytes: refreshing gauges after a single
    /// document write must not cost a segment. `None` for an unknown index.
    pub(crate) fn index_gauge_snapshot(&self, index: &str) -> Option<IndexGaugeSnapshot> {
        let pending_bytes = self.writer_of(index)?.pending_bytes();
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get(index)?;
        let mut usage = Self::memory_usage_of(data);
        usage.postings_builder_bytes += pending_bytes;
        let (state_docs_overhead, state_id_maps) = Self::state_memory_bytes_of(data);
        let (disk_segment_bytes, disk_segment_peak_bytes) = {
            let source = data.writer.source();
            (source.bytes_written(), source.peak_bytes_written())
        };
        Some(IndexGaugeSnapshot {
            usage,
            doc_count: u64::from(data.searchable_count()),
            deleted_docs: data.index.deleted_docs(),
            state_docs_overhead,
            state_id_maps,
            disk_segment_bytes,
            disk_segment_peak_bytes,
            disk_postings_bytes: data.index.postings_segment_bytes(),
            disk_postings_skipped_terms: data.index.postings_segment_skipped_terms(),
            disk_subfield_values_bytes: data.index.subfield_segment_bytes(),
            postings_codec_stats: data.index.postings_codec_stats(),
            p2_integrity_metrics: data.index.postings_p2_integrity_metrics(),
            segment_count: data.index.data_segment_count(),
        })
    }

    fn memory_usage_of(data: &InMemoryIndex) -> MemoryUsage {
        let mut usage = document_index_memory_usage(&data.index);
        // Each stored payload is counted once regardless of the
        // outstanding `Arc` strong count: the gauge tracks the
        // unique RAM held by `_source` JSON, not the per-reader
        // cumulative footprint.
        // `mmap M1` + option B : `_source` est soit `OnDisk { offset,
        // length }` (bytes dans le segment file-backed, RAM 0 — la
        // pression RSS effective est le page-cache OS), soit
        // `Compressed(Arc<[u8]>)` (bytes deflate en heap). La gauge
        // `stored_fields_bytes` ne compte que le RAM heap : 0 pour
        // OnDisk, `Arc<[u8]>::len()` pour Compressed. Sur deces
        // post-bulk avant refresh : ~0 MiB (tout est OnDisk).
        // Post-refresh : ~400 MiB compresses. Avant `mmap M1` la
        // meme gauge valait 1187 MiB en RAM avant refresh.
        // Lot C `C2` : plus de `documents: BTreeMap<Arc<str>, SourceBlob>`
        // a `.values()`-scanner — `live_doc_ids()` fusionne le snapshot
        // dense (trous exclus) et l'overlay dirty (inserts/updates depuis
        // le dernier `_refresh`), meme resolution que toute lecture
        // (`blob_for_doc_id`) donc pas de double-comptage d'un doc mis a
        // jour (le blob perime en `dense` est ignore au profit du blob
        // dirty courant).
        usage.stored_fields_bytes = data
            .live_doc_ids()
            .filter_map(|doc_id| data.blob_for_doc_id(doc_id))
            .map(|blob| blob.payload_len() as u64)
            .sum();
        usage
    }

    /// API-side state overhead for `index` — the bytes NOT already counted by
    /// [`index_memory_usage`]. Returns `(documents_overhead, id_maps)`.
    ///
    /// Lot C `C2` : les 3 anciennes `BTreeMap` ont disparu. `documents_overhead`
    /// couvre maintenant `dense.documents` (un slot par `doc_id`, ZERO
    /// overhead par-entree au-dela du slot lui-meme — plus de nœud
    /// `BTreeMap`, plus de cle `Arc<str>` dupliquee) plus l'overlay
    /// `documents_dirty: HashMap<u32, SourceBlob>` (borne par la taille
    /// d'un batch bulk, pas par le corpus — sauf si
    /// `SURCH_DENSIFY_BUDGET_DOCS` est absent ET qu'aucun `_refresh`
    /// n'est jamais appele, voir le design doc §C1). `id_maps` couvre le
    /// snapshot dense (`reverse_uids` + `reverse_offsets` empaquetes,
    /// `forward` FST) plus les 3 overlays UID
    /// (`forward_dirty`/`reverse_dirty`/`deleted_since_dense`).
    ///
    /// C1 fix : `dense.documents`/`.reverse_uids`/`.reverse_offsets` sont
    /// des `Vec<T>` (pas des `Box<[T]>`) depuis ce fix — voir
    /// `DenseIdMaps`'s doc comment — donc `.capacity()` (pas `.len()`)
    /// est la mesure honnete de leur empreinte RAM reelle : un `Vec`
    /// etendu par tranches (`InMemoryIndex::densify_append_only`) peut
    /// porter du slack de croissance non utilise entre deux appels.
    ///
    /// Le FST `forward` et le buffer `reverse_uids` ENCODENT chacun les
    /// octets UTF-8 des UID separement (pas de partage entre les deux
    /// representations, contrairement a l'ancien "levier 3" qui partageait
    /// un seul `Arc<str>` entre 3 `BTreeMap`) — mais chacun le fait dans
    /// UN buffer contigu par index au lieu d'~1,36 M allocations
    /// individuelles : c'est l'echange qui tue la fragmentation interne
    /// mesuree (~671 MiB, cf. commit "gauges internes jemalloc"), au prix
    /// d'un doublement logique des octets UID bruts (~60 MiB sur deces,
    /// negligeable face au gain de fragmentation).
    ///
    /// #17b: the structured index gauges only account for ~2.8 GiB of the
    /// inc1 RSS (~7.97 GiB). The remaining ~5.2 GiB is the target of this
    /// helper, complemented by the jemalloc gauges in `stats.rs`.
    pub fn index_state_memory_bytes(&self, index: &str) -> Option<(u64, u64)> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map(Self::state_memory_bytes_of)
    }

    fn state_memory_bytes_of(data: &InMemoryIndex) -> (u64, u64) {
        // Overhead approximatif par entree `HashMap` (hashbrown : 1 octet
        // de controle + slack de bucket) — meme ordre de grandeur que
        // l'ancien `BTREE_NODE_OVERHEAD`, reutilise ici pour les 4
        // overlays dirty (bulk-batch sized, PAS O(corpus)).
        const HASH_ENTRY_OVERHEAD: u64 = 48;
        // Lot C Phase 1 levier 3 (reutilise) : en-tête `ArcInner` (strong +
        // weak `AtomicUsize`, 16 octets) d'un buffer `Arc<str>` — seuls
        // les UID encore dans un overlay dirty (pas densifies) en paient
        // le cout ici.
        const ARC_HEADER: u64 = 16;
        // `documents_dirty: HashMap<u32, SourceBlob>` reste tel quel (pas
        // touche par le plan 2c) — `source_blob_slot` continue de mesurer
        // SON cout par entree.
        let source_blob_slot = std::mem::size_of::<Option<SourceBlob>>() as u64;
        // Plan 2c : `dense.documents` est un `Vec<u64>` packe, 8 o/slot
        // (contre `source_blob_slot` ~24 o avant ce plan) — c'est le gain
        // −433 Mio anon a 28,9M docs que le plan vise.

        let u32_size = std::mem::size_of::<u32>() as u64;

        // `.capacity()`, not `.len()`: these three buffers are `Vec<T>`
        // (C1 fix) and can carry unused growth slack between two
        // `densify_append_only` tranches — see `DenseIdMaps`'s doc
        // comment. `.capacity()` is the honest resident-bytes measure.
        let (dense_documents_bytes, dense_reverse_bytes) = data.dense.reverse_bytes();
        // Lot M2: layer document slots, `Vec<Option<SourceBlob>>` per minted
        // doc id: the published layers, plus at most one per pending operation.
        let layer_documents: u64 = data
            .published_layers
            .iter()
            .map(|layer| layer.documents.len() as u64)
            .sum::<u64>()
            + data.pending_ops();
        let dirty_documents_bytes = layer_documents.saturating_mul(source_blob_slot);
        let documents_overhead = dense_documents_bytes.saturating_add(dirty_documents_bytes);

        let disk = data.dense.disk.as_deref();
        let dense_forward_bytes =
            data.dense.forward.bytes() + disk.map_or(0, IdMapRegions::forward_bytes);
        // Lot M2: layer forward maps carry the uid bytes (keys);
        // reverse vecs and the dead bitset are priced per slot/word.
        let forward_dirty_bytes: u64 = data
            .published_layers
            .iter()
            .flat_map(|layer| layer.forward.keys())
            .map(|uid| HASH_ENTRY_OVERHEAD + ARC_HEADER + uid.len() as u64)
            .sum();
        let reverse_dirty_bytes = data
            .published_layers
            .iter()
            .map(|layer| layer.reverse.len() as u64)
            .sum::<u64>()
            .saturating_mul(u32_size + source_blob_slot);
        let deleted_since_dense_bytes = (data.dead.word_count() as u64).saturating_mul(8);

        let id_maps = dense_reverse_bytes
            .saturating_add(dense_forward_bytes)
            .saturating_add(forward_dirty_bytes)
            .saturating_add(reverse_dirty_bytes)
            .saturating_add(deleted_since_dense_bytes);
        (documents_overhead, id_maps)
    }

    /// P1 mmap M1 + axe disque #19 : taille on-disk effective du segment
    /// `source.dat` (bytes ecrits, hors reserve `posix_fallocate`).
    /// Permet la mesure disque sans modifier le workflow matchID — la
    /// gauge `surch_index_disk_segment_bytes` est capturee par le scrape
    /// `#20` existant qui filtre `surch_index_*`.
    pub fn index_disk_segment_bytes(&self, index: &str) -> Option<u64> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| data.writer.source().bytes_written())
    }

    /// Pic on-disk depuis la creation du segment (jamais reset par la
    /// compaction). C'est la mesure utile pour le scoreboard axe disque
    /// car le scrape #20 arrive APRES `_refresh` qui truncate le segment.
    pub fn index_disk_segment_peak_bytes(&self, index: &str) -> Option<u64> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| data.writer.source().peak_bytes_written())
    }

    /// Lot C `C1a-batché` : taille on-disk du segment FoR postings SHADOW
    /// (`surch_index_disk_postings_bytes`), ecrit par
    /// `PostingsBuilder::build()` (batché par champ). Comme
    /// `index_memory_usage`, on materialise d'abord le FST en attente
    /// (`ensure_terms_ready`) pour que la gauge reflete le dernier
    /// `build()`, pas une generation perimee.
    pub fn index_disk_postings_bytes(&self, index: &str) -> Option<u64> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| data.index.postings_segment_bytes())
    }

    /// Lot C `C1a-batché` hardening : nombre de termes sans couverture
    /// disque suite a un echec d'encode FoR au build
    /// (`surch_index_disk_postings_skipped_terms`). Diagnostic : couple
    /// avec `index_disk_postings_bytes` ci-dessus pour distinguer un
    /// crash cause par des doc_id dupliques (`skipped_terms > 0`) d'un
    /// echec IO/tmpfs (`skipped_terms == 0` mais `bytes == 0`). Meme
    /// pattern que `index_disk_postings_bytes` (materialise le FST en
    /// attente avant de lire).
    pub fn index_disk_postings_skipped_terms(&self, index: &str) -> Option<u64> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| data.index.postings_segment_skipped_terms())
    }

    /// D2 : ventilation des octets écrits par le codec de postings. Elle
    /// alimente les jauges `surch_index_postings_codec_*`, seule preuve
    /// scrapable que l'omission des fréquences constantes et le
    /// bit-packing des deltas sont réellement engagés sur le corpus servi.
    pub fn index_postings_codec_stats(&self, index: &str) -> Option<BlockedEncodeStats> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| data.index.postings_codec_stats())
    }

    /// Photo des preuves P3 après matérialisation des termes en attente. Elle
    /// alimente les gauges de mémoire avant la première requête P2, puis les
    /// mêmes gauges sont rafraîchies par les tentatives de recherche.
    pub fn index_p2_integrity_metrics(
        &self,
        index: &str,
    ) -> Option<surch_index::postings::P2IntegrityMetrics> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| data.index.postings_p2_integrity_metrics())
    }

    /// Plan segments S5c : taille on-disk des segments de spill sub-field
    /// (`surch_index_disk_subfield_values_bytes`), ecrite par
    /// `Segment::seal_subfield_columns` (batché par colonne). Meme
    /// pattern que `index_disk_postings_bytes` (materialise le FST en
    /// attente avant de lire, pour refleter le dernier scellement).
    pub fn index_disk_subfield_values_bytes(&self, index: &str) -> Option<u64> {
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| data.index.subfield_segment_bytes())
    }

    /// Doc count for `index`. Returns `None` for an unknown index, so
    /// callers can distinguish "missing" from "empty".
    pub fn index_doc_count(&self, index: &str) -> Option<u64> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .indices
            .get(index)
            .map(|data| u64::from(data.searchable_count()))
    }

    /// Whether a document of `index` holds an indexed value for `field`
    /// (its field statistics count a document), the analogue of ES's
    /// `PointValues.getMinPackedValue != null` for a `date` field.
    pub fn index_field_has_values(&self, index: &str, field: &str) -> bool {
        // The request validation that asks runs before the search publishes:
        // every write acknowledged before the request must count.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).is_some_and(|data| {
            data.index
                .field_stats_aggregated(field)
                .is_some_and(|stats| stats.doc_count > 0)
        })
    }

    pub fn term_matches_count(&self, index: &str, field: &str, value: &str) -> usize {
        // Lot 1.6: term_hits uses `index.postings(...)`.
        self.ensure_terms_ready(index);
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.get(index).map_or(0, |data| {
            if term_field_is_object(&data.mapping, field) {
                0
            } else {
                data.count_term_hits(field, value)
            }
        })
    }

    pub(crate) fn deleted_docs(&self, index: &str) -> u64 {
        self.store
            .read()
            .expect("state lock")
            .indices
            .get(index)
            .map_or(0, |data| data.index.deleted_docs())
    }
}

// ---------------------------------------------------------------------------
// MVP L6 — data-directory persistence of one index (`docs/ops/persistence.md`,
// catalog in `crate::persist`).
// ---------------------------------------------------------------------------

/// Environment variable overriding [`DEFAULT_INTEGER_MIGRATION_LIMIT`] for a
/// supervised migration run. Unset defaults to `1_000_000` (fail-closed); any
/// empty or non-`u32` value fails closed with an error instead of falling back.
pub const INTEGER_MIGRATION_LIMIT_ENV: &str = "SURCH_INTEGER_MIGRATION_LIMIT";
/// Default fail-closed document limit above which legacy v2 unverified integer
/// indices refuse automatic migration at startup unless explicitly overridden.
pub const DEFAULT_INTEGER_MIGRATION_LIMIT: u32 = 1_000_000;
/// Environment variable overriding the per-chunk `SlotBuilder::memory_bytes`
/// threshold used by streaming legacy migrations (default: 64 MiB).
pub const MIGRATION_FLUSH_BUDGET_ENV: &str = "SURCH_MIGRATION_FLUSH_BUDGET_BYTES";
/// Default per-chunk `SlotBuilder` budget for streaming legacy migrations (64 MiB).
pub const DEFAULT_MIGRATION_FLUSH_BUDGET_BYTES: u64 = 64 << 20;
/// Environment variable overriding [`DEFAULT_MIGRATION_MERGE_MAX_DOCS`] for
/// bounded tiered merges during streaming legacy migrations. Capped by
/// `SURCH_MERGE_MAX_DOCS` when lower.
pub const MIGRATION_MERGE_MAX_DOCS_ENV: &str = "SURCH_MIGRATION_MERGE_MAX_DOCS";
/// Default per-merge document ceiling during streaming legacy migrations
/// (3 500 000 docs), targeting ~10-18 sealed segments on 29.36M-doc corpora
/// while bounding merge transients well under 4.5 GiB.
pub const DEFAULT_MIGRATION_MERGE_MAX_DOCS: u64 = 3_500_000;
/// Default tiered-merge fan-in configured on the migration target index
/// (matches `SURCH_MERGE_FANIN` default).
const DEFAULT_MIGRATION_MERGE_FANIN: usize = 8;
/// Matches `DocumentIndex`'s default `SURCH_MERGE_FLOOR_DOCS`.
const DEFAULT_RUNTIME_MERGE_FLOOR_DOCS: u64 = 4096;

/// Pure fail-closed parser for [`INTEGER_MIGRATION_LIMIT_ENV`]:
/// - `None` (unset) -> `Ok(DEFAULT_INTEGER_MIGRATION_LIMIT)` (`1_000_000`)
/// - `Some(raw)` -> trimmed unsigned `u32`, or `Err` on empty, negative,
///   non-digit, or overflowing values (never a silent fallback).
pub fn integer_migration_limit_from(value: Option<&str>) -> Result<u32, PersistError> {
    let Some(raw) = value else {
        return Ok(DEFAULT_INTEGER_MIGRATION_LIMIT);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(PersistError::corrupt(
            INTEGER_MIGRATION_LIMIT_ENV,
            format!(
                "{INTEGER_MIGRATION_LIMIT_ENV} must be a non-negative integer, got empty value"
            ),
        ));
    }
    if !trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(PersistError::corrupt(
            INTEGER_MIGRATION_LIMIT_ENV,
            format!("invalid {INTEGER_MIGRATION_LIMIT_ENV}={raw:?}: expected unsigned integer"),
        ));
    }
    trimmed.parse::<u32>().map_err(|error| {
        PersistError::corrupt(
            INTEGER_MIGRATION_LIMIT_ENV,
            format!("invalid {INTEGER_MIGRATION_LIMIT_ENV}={raw:?}: {error}"),
        )
    })
}

fn integer_migration_limit_from_env() -> Result<u32, PersistError> {
    match std::env::var(INTEGER_MIGRATION_LIMIT_ENV) {
        Ok(value) => integer_migration_limit_from(Some(&value)),
        Err(std::env::VarError::NotPresent) => Ok(DEFAULT_INTEGER_MIGRATION_LIMIT),
        Err(std::env::VarError::NotUnicode(_)) => Err(PersistError::corrupt(
            INTEGER_MIGRATION_LIMIT_ENV,
            format!("{INTEGER_MIGRATION_LIMIT_ENV} is not valid UTF-8"),
        )),
    }
}

fn migration_flush_budget_bytes_from(raw: Option<&str>, flush_cap: Option<u64>) -> u64 {
    let budget = match raw {
        None => DEFAULT_MIGRATION_FLUSH_BUDGET_BYTES,
        Some(value) => match value.trim().parse::<u64>() {
            Ok(bytes) if bytes > 0 => bytes,
            _ => {
                tracing::warn!(
                    target: "surch_api",
                    env = MIGRATION_FLUSH_BUDGET_ENV,
                    %value,
                    default = DEFAULT_MIGRATION_FLUSH_BUDGET_BYTES,
                    "invalid or zero migration flush budget; using default"
                );
                DEFAULT_MIGRATION_FLUSH_BUDGET_BYTES
            }
        },
    };
    match flush_cap {
        Some(cap) if cap > 0 => budget.min(cap),
        _ => budget,
    }
}

fn migration_flush_budget_bytes(flush_cap: Option<u64>) -> u64 {
    let raw = std::env::var(MIGRATION_FLUSH_BUDGET_ENV).ok();
    migration_flush_budget_bytes_from(raw.as_deref(), flush_cap)
}

fn migration_merge_max_docs_from(raw: Option<&str>, global_cap: Option<u64>) -> u64 {
    let docs = match raw {
        None => DEFAULT_MIGRATION_MERGE_MAX_DOCS,
        Some(value) => match value.trim().parse::<u64>() {
            Ok(limit) if limit > 0 => limit,
            _ => {
                tracing::warn!(
                    target: "surch_api",
                    env = MIGRATION_MERGE_MAX_DOCS_ENV,
                    %value,
                    default = DEFAULT_MIGRATION_MERGE_MAX_DOCS,
                    "invalid or zero migration merge max docs; using default"
                );
                DEFAULT_MIGRATION_MERGE_MAX_DOCS
            }
        },
    };
    match global_cap {
        Some(cap) if cap > 0 => docs.min(cap),
        _ => docs,
    }
}

fn global_merge_max_docs_from_env() -> Option<u64> {
    std::env::var("SURCH_MERGE_MAX_DOCS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|&docs| docs > 0)
}

fn global_merge_fanin_from_env() -> usize {
    std::env::var("SURCH_MERGE_FANIN")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .unwrap_or(DEFAULT_MIGRATION_MERGE_FANIN)
}

fn global_merge_floor_docs_from_env() -> u64 {
    std::env::var("SURCH_MERGE_FLOOR_DOCS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_RUNTIME_MERGE_FLOOR_DOCS)
}

fn migration_merge_max_docs(global_cap: Option<u64>) -> u64 {
    let raw = std::env::var(MIGRATION_MERGE_MAX_DOCS_ENV).ok();
    migration_merge_max_docs_from(raw.as_deref(), global_cap)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct MigrationStats {
    reindexed: usize,
    chunks_sealed: usize,
    merges_completed: usize,
    max_slot_bytes: u64,
}

#[derive(Debug, Clone, Copy)]
struct OpenPersistedOptions {
    full_verify: bool,
    migration_limit: u32,
    migration_flush_budget: Option<u64>,
    migration_merge_max_docs: Option<u64>,
    force_postings_disk: Option<bool>,
    force_idmap_disk: Option<bool>,
    force_prefix_disk: Option<bool>,
}

impl OpenPersistedOptions {
    fn new(full_verify: bool, migration_limit: u32) -> Self {
        Self {
            full_verify,
            migration_limit,
            migration_flush_budget: None,
            migration_merge_max_docs: None,
            force_postings_disk: None,
            force_idmap_disk: None,
            force_prefix_disk: None,
        }
    }
}

impl InMemoryIndex {
    /// MVP L6: reopen one committed index directory without re-analysing a
    /// single document. Fails closed on any missing/short/corrupt file or
    /// format-version mismatch; the error names the offending file.
    fn open_persisted(
        dir: &std::path::Path,
        full_verify: bool,
    ) -> Result<(String, Self), PersistError> {
        let limit = integer_migration_limit_from_env()?;
        Self::open_persisted_with_integer_migration_limit(dir, full_verify, limit)
    }

    fn open_persisted_with_integer_migration_limit(
        dir: &std::path::Path,
        full_verify: bool,
        migration_limit: u32,
    ) -> Result<(String, Self), PersistError> {
        let (name, index, _) = Self::open_persisted_detailed(
            dir,
            OpenPersistedOptions::new(full_verify, migration_limit),
        )?;
        Ok((name, index))
    }

    fn open_persisted_detailed(
        dir: &std::path::Path,
        options: OpenPersistedOptions,
    ) -> Result<(String, Self, Option<MigrationStats>), PersistError> {
        let manifest = IndexManifest::read(dir)?;
        manifest.verify_data_files(dir, options.full_verify)?;

        // MVP L1c: `META` format 3 appends the value kinds; a format-2
        // file still opens with unknown kinds. Format 4 adds the field
        // `ignore_above`. Format 5 adds the write sequence and versions.
        let (mut meta, meta_version) = open_meta_framed_file(dir, &manifest.meta)?;
        let has_kinds = meta_version >= META_FORMAT_VERSION_V3;
        let mapping = get_mapping(&mut meta, meta_version)?;
        let settings = get_json(&mut meta)?;
        let next_doc_id = meta.get_u32()?;
        let live_count = meta.get_u32()?;
        let blocks = meta.get_u64s()?;
        // Memory lot M3: under `SURCH_PREFIX_DISK=1` the prefix postings stay
        // in this meta file, read per query.
        let meta_path = dir.join(&manifest.meta.name);
        let use_prefix_disk = options.force_prefix_disk.map_or_else(
            || prefix_disk_enabled(meta.remaining()),
            |enabled| cfg!(unix) && enabled,
        );
        let prefix_file = use_prefix_disk.then_some(meta_path.as_path());
        let mut document_index = DocumentIndex::read_persisted_index_state(&mut meta, prefix_file)?;
        let value_kinds = if has_kinds {
            let unknown = meta.get_u8()? != 0;
            let count = meta.get_u32()?;
            let mut by_field = BTreeMap::new();
            for _ in 0..count {
                let field = meta.get_str()?;
                let bits = meta.get_u8()?;
                by_field.insert(field, bits);
            }
            if unknown {
                doc_values::FieldValueKinds::unknown()
            } else {
                doc_values::FieldValueKinds::from_parts(by_field)
            }
        } else {
            doc_values::FieldValueKinds::unknown()
        };
        let write_history = if meta_version >= META_FORMAT_VERSION {
            WriteHistory::decode(&mut meta, next_doc_id)?
        } else {
            WriteHistory::from_legacy(next_doc_id)
        };
        meta.finish()?;

        // Peek only the 52-byte `.seg` headers before decoding any segment
        // payload: when `has_v1` or metadata alone proves an unverified v2
        // integer field, we can refuse above `migration_limit` or migrate from
        // `_source` without ever decoding the legacy segments into RAM.
        let (has_v1, has_v2) = DocumentIndex::peek_segment_versions(dir, &manifest.segments)?;
        let unverified_integer_meta = if !has_v1 && has_v2 {
            legacy_integer_field_from_metadata(&mapping, &value_kinds)
        } else {
            None
        };
        if let Some(field) = unverified_integer_meta
            .as_ref()
            .filter(|_| live_count > options.migration_limit)
        {
            return Err(PersistError::corrupt(
                &meta_path,
                format!(
                    "index [{}] has unverified v2 integer terms in field [{field}]; \
                     rebuild the index from _source",
                    manifest.name
                ),
            ));
        }
        let (migrate, segment_cache) = if has_v1 || unverified_integer_meta.is_some() {
            document_index.clear();
            (true, SegmentPersistCache::default())
        } else {
            let cache = document_index.load_persisted_segments(dir, &manifest.segments)?;
            let narrow_unverified = if has_v2 && has_narrow_integer_field(&mapping) {
                legacy_narrow_integer_field_in_segments(&mapping, &cache)
            } else {
                None
            };
            if let Some(field) = narrow_unverified
                .as_ref()
                .filter(|_| live_count > options.migration_limit)
            {
                return Err(PersistError::corrupt(
                    &meta_path,
                    format!(
                        "index [{}] has unverified v2 integer terms in field [{field}]; \
                         rebuild the index from _source",
                        manifest.name
                    ),
                ));
            }
            if narrow_unverified.is_some() {
                // Release decoded v2 segments before `decode_id_maps_on_disk`
                // so they never overlap the transient UID FST build.
                document_index.clear();
                (true, SegmentPersistCache::default())
            } else {
                (false, cache)
            }
        };
        if let Some(enabled) = options.force_postings_disk {
            document_index.set_postings_disk_enabled(enabled);
        }
        if migrate {
            let (disk_enabled, _) = document_index.generation_seal_params();
            if live_count > DEFAULT_INTEGER_MIGRATION_LIMIT && !disk_enabled {
                return Err(PersistError::corrupt(
                    &meta_path,
                    format!(
                        "index [{}] has {live_count} live documents and requires \
                         SURCH_POSTINGS_DISK=1 for legacy migration above \
                         {DEFAULT_INTEGER_MIGRATION_LIMIT} documents",
                        manifest.name
                    ),
                ));
            }
        }

        let mut ids = open_framed_file(dir, &manifest.ids, IDMAP_KIND, FORMAT_VERSION)?;
        let ids_path = dir.join(&manifest.ids.name);
        let slot_in_bounds = |packed: u64| match unpack_document_slot(packed) {
            None => true,
            Some((offset, length, codec)) => match codec {
                SOURCE_CODEC_BLOCK => {
                    let (block_id, _) = unpack_block_locator(offset);
                    (block_id as usize) < blocks.len()
                }
                _ => offset.saturating_add(u64::from(length)) <= manifest.source_len,
            },
        };
        let use_idmap_disk = options.force_idmap_disk.map_or_else(
            || idmap_disk_enabled(ids.remaining()),
            |enabled| cfg!(unix) && enabled,
        );
        let decoded = if use_idmap_disk {
            decode_id_maps_on_disk(&mut ids, &ids_path, next_doc_id, &slot_in_bounds)?
        } else {
            decode_id_maps_in_heap(&mut ids, next_doc_id, &slot_in_bounds)?
        };
        ids.finish()?;
        // Memory lots M3 / M4: which tables a reopened index left on disk
        // (checked in the server log by an operator after a restore).
        tracing::info!(
            target: "surch_api",
            dir = %dir.display(),
            prefix_postings_on_disk = document_index.prefix_postings_on_disk(),
            id_maps_on_disk = decoded.maps.disk.is_some(),
            "index reopened"
        );
        // Structural checks before anything dereferences these tables
        // (reported after the payload hash, as before M4).
        if !decoded.shape_ok || live_count > next_doc_id {
            return Err(PersistError::corrupt(
                &ids_path,
                "id maps disagree with the index counters",
            ));
        }
        if !decoded.slots_ok {
            return Err(PersistError::corrupt(
                &ids_path,
                "a _source slot points outside the persisted source store",
            ));
        }
        let dense = decoded.maps;
        for &entry in &blocks {
            let (file_offset, compressed_len) = unpack_block_dir_entry(entry);
            if file_offset.saturating_add(u64::from(compressed_len)) > manifest.source_len {
                return Err(PersistError::corrupt(
                    dir.join(&manifest.meta.name),
                    "a _source block points outside the persisted source store",
                ));
            }
        }

        let source_path = dir.join(SOURCE_NAME);
        let source_store = SourceStore::open_persisted(&source_path, manifest.source_len, blocks)
            .map_err(|error| PersistError::io(&source_path, error))?;

        // A future META may own files this binary does not recognize.
        // Sweep only once we have decoded the entire committed generation.
        manifest.collect_garbage(dir)?;
        let state = IndexPersistState {
            dir: dir.to_path_buf(),
            generation: manifest.generation,
            next_file_id: Arc::new(manifest.next_file_id.into()),
            segment_cache,
            ids: Some((Some((0, 0)), manifest.ids.clone())),
            source_len: manifest.source_len,
            source_chunks: manifest.source_chunks.clone(),
        };
        let mut index = InMemoryIndex::from_parts(source_store, write_history, live_count);
        index.dense = Arc::new(dense);
        index.next_doc_id = next_doc_id;
        index.committed_next_seq_no = index.published_next_seq_no;
        index.mapping = mapping.into();
        index.settings = settings.into();
        index.index = Arc::new(document_index);
        // Same state a `_refresh` leaves behind.
        index.terms_finalized = true;
        index.persist = Some(state);
        index.value_kinds = value_kinds.into();
        index.follow_refresh_settings();
        // Postings completion & integer coercion migration: stream every live
        // `_source` document in bounded `doc_id` chunks, verify the exact
        // reindexed count against `live_count`, commit the format-3 generation
        // in place, then re-anchor `prefix_disk` onto the freshly committed
        // `meta` file so `frozen_prefixes` are released from RAM. Fail-closed:
        // any error aborts before the manifest rename, leaving the legacy
        // generation intact on disk.
        let migration_stats = if migrate {
            tracing::info!(
                target: "surch_api",
                index = %manifest.name,
                live_count,
                next_doc_id,
                "legacy segment format reopened; migrating postings from _source in bounded chunks"
            );
            let stats = match (
                options.migration_flush_budget,
                options.migration_merge_max_docs,
            ) {
                (None, None) => index.migrate_legacy_segments()?,
                (flush_budget, merge_max_docs) => {
                    let budget = flush_budget.unwrap_or_else(|| {
                        migration_flush_budget_bytes(index.index.generation_flush_budget_bytes())
                    });
                    let max_docs = merge_max_docs.unwrap_or_else(|| {
                        migration_merge_max_docs(global_merge_max_docs_from_env())
                    });
                    index.migrate_legacy_segments_with_config(budget, max_docs)?
                }
            };
            if stats.reindexed != live_count as usize {
                return Err(PersistError::corrupt(
                    dir,
                    format!(
                        "legacy migration reindexed {} document(s) but the \
                         loaded live count is {live_count}; refusing to serve a \
                         partially rebuilt index",
                        stats.reindexed
                    ),
                ));
            }
            index.persist_opened(&manifest.name)?;
            index.terms_finalized = true;
            index.reanchor_prefix_disk_if_enabled(options.force_prefix_disk)?;
            tracing::info!(
                target: "surch_api",
                index = %manifest.name,
                reindexed = stats.reindexed,
                chunks_sealed = stats.chunks_sealed,
                merges_completed = stats.merges_completed,
                max_slot_bytes = stats.max_slot_bytes,
                segments = index.index.segment_count(),
                prefix_postings_on_disk = index.index.prefix_postings_on_disk(),
                p2_fallback_fields = index.index.postings_p2_integrity_metrics().fallback_fields,
                "legacy segment migration committed"
            );
            Some(stats)
        } else {
            None
        };
        Ok((manifest.name, index, migration_stats))
    }

    /// Re-anchor `prefix_disk` onto the freshly committed `meta-*.meta` file
    /// after a migration commit so in-memory `frozen_prefixes` are freed
    /// immediately without reopening segments or id maps.
    fn reanchor_prefix_disk_if_enabled(
        &mut self,
        force_prefix_disk: Option<bool>,
    ) -> Result<(), PersistError> {
        if !cfg!(unix) {
            return Ok(());
        }
        let Some(persist) = self.persist.as_ref() else {
            return Ok(());
        };
        let dir = &persist.dir;
        let manifest = IndexManifest::read(dir)?;
        let maybe_enabled =
            force_prefix_disk.unwrap_or_else(|| prefix_disk_enabled(manifest.meta.len));
        if !maybe_enabled {
            return Ok(());
        }
        let (mut meta, meta_version) = open_meta_framed_file(dir, &manifest.meta)?;
        let has_kinds = meta_version >= META_FORMAT_VERSION_V3;
        let _mapping = get_mapping(&mut meta, meta_version)?;
        let _settings = get_json(&mut meta)?;
        let next_doc_id = meta.get_u32()?;
        let _live_count = meta.get_u32()?;
        let _blocks = meta.get_u64s()?;
        let use_prefix_disk =
            force_prefix_disk.unwrap_or_else(|| prefix_disk_enabled(meta.remaining()));
        if !use_prefix_disk {
            return Ok(());
        }
        let meta_path = dir.join(&manifest.meta.name);
        Arc::make_mut(&mut self.index)
            .reanchor_prefix_postings(&mut meta, Some(meta_path.as_path()))?;
        if has_kinds {
            let _unknown = meta.get_u8()?;
            let count = meta.get_u32()?;
            for _ in 0..count {
                let _field = meta.get_str()?;
                let _bits = meta.get_u8()?;
            }
        }
        if meta_version >= META_FORMAT_VERSION {
            let _history = WriteHistory::decode(&mut meta, next_doc_id)?;
        }
        meta.finish()?;
        Ok(())
    }
}

fn open_meta_framed_file(
    dir: &std::path::Path,
    file: &surch_store::persist::PersistedFile,
) -> Result<(FramedReader, u32), PersistError> {
    match open_framed_file(dir, file, META_KIND, META_FORMAT_VERSION_V6) {
        Err(PersistError::VersionMismatch { found, .. })
            if matches!(
                found,
                META_FORMAT_VERSION
                    | META_FORMAT_VERSION_V4
                    | META_FORMAT_VERSION_V3
                    | META_FORMAT_VERSION_V2
            ) =>
        {
            Ok((open_framed_file(dir, file, META_KIND, found)?, found))
        }
        other => Ok((other?, META_FORMAT_VERSION_V6)),
    }
}

/// Legacy v2 integer fields already known to be unverified from `mapping` and
/// `value_kinds` alone (no `.seg` payload decode required).
fn legacy_integer_field_from_metadata(
    mapping: &IndexMapping,
    kinds: &doc_values::FieldValueKinds,
) -> Option<String> {
    for (name, field) in mapping.fields() {
        if field.field_type.is_integer()
            && !matches!(
                kinds.kind(name),
                Some(DocValueKind::Integer | DocValueKind::NoValue)
            )
        {
            return Some(name.to_owned());
        }
        if let Some((sub, _)) = field
            .subfields()
            .find(|(_, sub)| sub.field_type.is_integer())
        {
            return Some(format!("{name}.{sub}"));
        }
    }
    None
}

fn has_narrow_integer_field(mapping: &IndexMapping) -> bool {
    mapping
        .fields()
        .any(|(_, field)| matches!(field.field_type, FieldType::Byte | FieldType::Short))
}

fn legacy_narrow_integer_field_in_segments(
    mapping: &IndexMapping,
    segments: &SegmentPersistCache,
) -> Option<String> {
    for (name, field) in mapping.fields() {
        let kind = field.field_type;
        if matches!(kind, FieldType::Byte | FieldType::Short)
            && !segments.v2_integer_terms_in_range(name, kind)
        {
            return Some(name.to_owned());
        }
    }
    None
}

#[derive(Debug, thiserror::Error)]
pub enum RefreshError {
    #[error("document identifiers and stored source slots disagree")]
    IdMaps,
    #[error("segment merge aborted: {0}")]
    Merge(#[from] MergeError),
    #[error("a generation of this index is being sealed or published")]
    Busy,
    #[error("an unstamped historical base cannot be merged; rebuild the index")]
    UnmergeableBase,
    #[error("index persistence failed")]
    Persist(#[from] PersistError),
}

impl MemoryStore {
    /// MVP L6: persist `index` if a data directory is open. A failure keeps
    /// the previous generation committed (crash-safe by construction) and
    /// is reported loudly: error log + `surch_persist_failures_total`.
    fn persist_index(&mut self, index: &str) -> Result<(), PersistError> {
        let Some(data_dir) = self.data_dir.clone() else {
            return Ok(());
        };
        let Some(data) = self.indices.get_mut(index) else {
            return Ok(());
        };
        data.persist(&data_dir, index).inspect_err(|error| {
            metrics::counter!("surch_persist_failures_total").increment(1);
            tracing::error!(target: "surch_api::persist", index, %error,
                "persisting the index failed; the previous generation stays committed");
        })
    }

    fn persist_mapping_change(&mut self, index: &str) -> Result<(), RefreshError> {
        if self.data_dir.is_some() {
            if let Some(data) = self.indices.get_mut(index) {
                data.finalize_terms_for_refresh()?;
            }
            self.persist_index(index)?;
        }
        Ok(())
    }

    fn persist_aliases(&self) -> Result<(), PersistError> {
        let Some(data_dir) = self.data_dir.as_ref() else {
            return Ok(());
        };
        data_dir.write_aliases(&self.aliases).inspect_err(|error| {
            metrics::counter!("surch_persist_failures_total").increment(1);
            tracing::error!(target: "surch_api::persist", %error, "persisting aliases failed");
        })
    }

    fn remove_persisted_index(&self, index: &str) {
        let Some(data_dir) = self.data_dir.as_ref() else {
            return;
        };
        if let Err(error) = data_dir.remove_index_dir(index) {
            metrics::counter!("surch_persist_failures_total").increment(1);
            tracing::error!(target: "surch_api::persist", index, %error,
                "failed to clean up an unacknowledged index creation");
        }
    }
}

/// Migration outcome for one committed index directory processed by
/// [`AppState::migrate_data_dir`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IndexMigrationReport {
    pub index: String,
    pub migrated: bool,
    pub live_count: u32,
    pub reindexed: usize,
    pub segments_before: usize,
    pub segments_after: usize,
    pub generation_before: u64,
    pub generation_after: u64,
    pub elapsed_ms: u64,
}

/// Summary returned by [`AppState::migrate_data_dir`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub indices: Vec<IndexMigrationReport>,
}

/// Test hook for CLI integration tests: create a persisted v2 index under
/// `root` whose `AGE_DECES` field is mapped as `short` while `_source` and
/// `value_kinds` hold `87.0` (unverified non-integer). Returns the committed
/// legacy manifest generation.
#[doc(hidden)]
pub fn write_v2_unverified_integer_fixture_for_test(
    root: &std::path::Path,
    index_name: &str,
    docs: u32,
) -> Result<u64, PersistError> {
    let dir = root
        .join("indices")
        .join(crate::persist::encode_index_dir_name(index_name));
    let mapping_with = |age_type| {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("AGE_DECES", FieldMapping::new(age_type, None));
        mapping.set_field_mapping(
            "DATE_DECES",
            FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(
                surch_index::mapping::FieldPrefixes {
                    min_chars: 4,
                    max_chars: 6,
                },
            )),
        );
        mapping
    };
    let old_mapping = mapping_with(FieldType::Keyword);
    let new_mapping = mapping_with(FieldType::Short);
    {
        let app = AppState::open_with_data_dir(root)?;
        app.create_index(
            index_name,
            Some(old_mapping.clone()),
            serde_json::json!({}),
            BTreeMap::new(),
        );
        let writes: Vec<_> = (0..docs)
            .map(|i| DocumentWriteOperation::Index {
                index: index_name.to_owned(),
                id: format!("d{i}"),
                source: serde_json::json!({
                    "AGE_DECES": 87.0,
                    "DATE_DECES": format!("19{:02}0101", 40 + (i % 60)),
                }),
            })
            .collect();
        app.apply_document_writes(writes);
        app.refresh_index(index_name)
            .map_err(|error| PersistError::corrupt(root, error.to_string()))?;
    }
    let (_, mut index) = InMemoryIndex::open_persisted_with_integer_migration_limit(
        &dir,
        true,
        DEFAULT_INTEGER_MIGRATION_LIMIT,
    )?;
    index.mapping = Arc::new(new_mapping);
    index.persist_opened(index_name)?;
    drop(index);

    let mut legacy = IndexManifest::read(&dir)?;
    legacy.segments = vec![surch_index::document_index::write_v2_segment_for_test(
        &dir,
        legacy.next_file_id,
        &old_mapping,
        &[(0, vec![("AGE_DECES".to_owned(), "87.0".to_owned())])],
    )?];
    legacy.next_file_id += 1;
    legacy.write(&dir)?;
    legacy.collect_garbage(&dir)?;
    Ok(legacy.generation)
}

/// Test hook for CLI integration tests: return `(manifest.generation, segment_versions)`
/// for `index_name` under `root` by reading each `.seg` framed header.
#[doc(hidden)]
pub fn persisted_index_manifest_summary_for_test(
    root: &std::path::Path,
    index_name: &str,
) -> Result<(u64, Vec<u32>), PersistError> {
    let dir = root
        .join("indices")
        .join(crate::persist::encode_index_dir_name(index_name));
    let manifest = IndexManifest::read(&dir)?;
    let mut versions = Vec::with_capacity(manifest.segments.len());
    for seg in &manifest.segments {
        let seg_path = dir.join(&seg.meta.name);
        let bytes = std::fs::read(&seg_path).map_err(|error| PersistError::io(&seg_path, error))?;
        if bytes.len() < 12 {
            return Err(PersistError::corrupt(
                &seg_path,
                "segment header shorter than 12 bytes",
            ));
        }
        let version = u32::from_le_bytes(bytes[8..12].try_into().expect("4 version bytes"));
        versions.push(version);
    }
    Ok((manifest.generation, versions))
}

impl AppState {
    /// Offline migration of every committed legacy index (v1/v2) under `root`
    /// to format v3. Takes the exclusive `LOCK` on `DataDir`, sweeps orphans,
    /// migrates each index one at a time with `migration_limit = u32::MAX`
    /// (still enforcing the `SURCH_POSTINGS_DISK=1` safety guard above
    /// `1_000_000` live documents), upgrades verified v2 `.seg` headers in
    /// place, and returns a structured [`MigrationReport`] without starting
    /// any HTTP listener, refresh timer, or background scheduler.
    pub fn migrate_data_dir(root: &std::path::Path) -> Result<MigrationReport, PersistError> {
        let data_dir = DataDir::open(root)?;
        data_dir.sweep_orphans()?;
        let _aliases = data_dir.recover_catalog()?;
        let full_verify = full_verification_enabled();
        let mut report = MigrationReport::default();

        for dir in data_dir.index_dirs()? {
            if !dir.join(MANIFEST_NAME).exists() {
                std::fs::remove_dir_all(&dir).map_err(|error| PersistError::io(&dir, error))?;
                continue;
            }
            let started = Instant::now();
            let before = IndexManifest::read(&dir)?;
            let generation_before = before.generation;
            let segments_before = before.segments.len();

            let (name, mut index, stats) = InMemoryIndex::open_persisted_detailed(
                &dir,
                OpenPersistedOptions::new(full_verify, u32::MAX),
            )?;
            let live_count = index.live_count;
            let mut migrated = stats.is_some();
            let reindexed = stats.map_or(0, |stats| stats.reindexed);
            if !migrated && index.index.has_v2_segments() {
                // Verified v2 segments: rewrite `.seg` metadata headers to v3
                // while keeping `.pst`, `.sub`, `ids-*.ids` and `source.dat`.
                index.persist_opened(&name)?;
                migrated = true;
            }
            drop(index);

            let after = IndexManifest::read(&dir)?;
            let elapsed_ms = started.elapsed().as_millis() as u64;
            let entry = IndexMigrationReport {
                index: name,
                migrated,
                live_count,
                reindexed,
                segments_before,
                segments_after: after.segments.len(),
                generation_before,
                generation_after: after.generation,
                elapsed_ms,
            };
            tracing::info!(
                target: "surch_api",
                index = %entry.index,
                migrated = entry.migrated,
                live_count = entry.live_count,
                reindexed = entry.reindexed,
                segments_before = entry.segments_before,
                segments_after = entry.segments_after,
                generation_before = entry.generation_before,
                generation_after = entry.generation_after,
                elapsed_ms = entry.elapsed_ms,
                "offline data-dir index migration finished"
            );
            report.indices.push(entry);
        }

        Ok(report)
    }

    /// MVP L6: open (or initialise) the data directory `root` and reopen
    /// every committed index from its manifest — no document is re-analysed,
    /// postings / `_source` / spilled sub-fields are read back through the
    /// same `pread` paths as before the restart. Crash recovery first sweeps
    /// spill tempfiles, half-deleted directories, uncommitted index
    /// directories and unreferenced generation files.
    ///
    /// Fails closed: any checksum, length, structure or format-version
    /// mismatch aborts with an error naming the file, instead of serving a
    /// partially loaded index.
    pub fn open_with_data_dir(root: &std::path::Path) -> Result<Self, PersistError> {
        let data_dir = Arc::new(DataDir::open(root)?);
        data_dir.sweep_orphans()?;
        let mut aliases = data_dir.recover_catalog()?;
        let mut store = MemoryStore {
            data_dir: Some(Arc::clone(&data_dir)),
            ..MemoryStore::default()
        };
        for dir in data_dir.index_dirs()? {
            if !dir.join(MANIFEST_NAME).exists() {
                // Created, never committed (crash before the first manifest
                // rename): the index never existed for any reader.
                std::fs::remove_dir_all(&dir).map_err(|error| PersistError::io(&dir, error))?;
                continue;
            }
            let (name, index) = InMemoryIndex::open_persisted(&dir, full_verification_enabled())?;
            store.indices.insert(name, index);
        }
        aliases.retain(|_, targets| {
            targets.retain(|index, _| store.indices.contains_key(index));
            !targets.is_empty()
        });
        store.aliases = aliases;
        let state = AppState {
            store: Arc::new(RwLock::new(store)),
            ..AppState::default()
        };
        for name in state.index_names() {
            refresh_memory_gauges(&state, &name);
        }
        state.schedule_refreshes();
        Ok(state)
    }

    /// MVP L6: idle auto-commit for small indices. Surch has no translog,
    /// so a write is durable only once a `_refresh` commits it. Elasticsearch
    /// acknowledges a single-document write as durable; matchID's restore
    /// Job writes its marker document with `PUT <marker>/_doc/deces` and no
    /// `_refresh`, so the next pod restart would lose it.
    ///
    /// One tick: every index with uncommitted writes and at most `max_docs`
    /// live documents whose write fingerprint `(next_doc_id, live_count)` did
    /// not move since the previous tick (no write for a whole interval) is
    /// refreshed, i.e. sealed and committed. Large indices are left to an
    /// explicit refresh to avoid sealing and persisting a large bulk load
    /// just because it pauses for one interval. Returns the committed index names.
    pub fn auto_commit_idle_small_indices(
        &self,
        previous: &mut BTreeMap<String, (u64, u32)>,
        max_docs: u32,
    ) -> Vec<String> {
        let dirty: Vec<(String, (u64, u32))> = {
            let store = self
                .store
                .read()
                .expect("in-memory API state lock should not be poisoned");
            if store.data_dir.is_none() {
                return Vec::new();
            }
            store
                .indices
                .iter()
                .filter(|(_, data)| {
                    data.writer.live_count() <= max_docs
                        && data.writer.next_seq_no() != data.committed_next_seq_no
                })
                .map(|(name, data)| {
                    // The writer's counters: unpublished operations do not
                    // move the published view yet.
                    let fingerprint = (data.writer.next_seq_no(), data.writer.live_count());
                    (name.clone(), fingerprint)
                })
                .collect()
        };
        let mut committed = Vec::new();
        let mut next = BTreeMap::new();
        for (name, fingerprint) in dirty {
            if previous.get(&name) == Some(&fingerprint) {
                if self.refresh_index(&name).is_ok() {
                    committed.push(name);
                } else {
                    next.insert(name, fingerprint);
                }
            } else {
                next.insert(name, fingerprint);
            }
        }
        *previous = next;
        committed
    }

    /// MVP L6: root of the opened data directory, `None` in the historical
    /// in-memory mode.
    pub fn data_dir(&self) -> Option<std::path::PathBuf> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store
            .data_dir
            .as_ref()
            .map(|data_dir| data_dir.root().to_path_buf())
    }

    /// L6.2 snapshot (`docs/ops/snapshot-v2.md`): commit `index` as a new
    /// generation (the ES snapshot flush), then pin that generation by hard
    /// linking its `MANIFEST` and every file it references into a private
    /// directory under `tmp/`. The pinned files are immutable (`source.dat`
    /// only grows past the recorded prefix), so the upload runs without any
    /// store lock while writes, refreshes and the garbage collection of
    /// superseded generations go on. The caller removes [`PinnedIndex::dir`].
    pub fn pin_index_for_snapshot(&self, index: &str) -> Result<PinnedIndex, SnapshotStateError> {
        let mut guard = self.commit_write(index);
        let store = &mut *guard;
        let data_dir = store
            .data_dir
            .clone()
            .ok_or(SnapshotStateError::NoDataDir)?;
        let aliases: BTreeMap<String, Value> = store
            .aliases
            .iter()
            .filter_map(|(alias, targets)| {
                targets
                    .get(index)
                    .map(|definition| (alias.clone(), definition.clone()))
            })
            .collect();
        let data = store
            .indices
            .get_mut(index)
            .ok_or_else(|| SnapshotStateError::IndexMissing(index.to_owned()))?;
        data.persist(&data_dir, index)?;
        let dir = data
            .persist
            .as_ref()
            .map(|state| state.dir.clone())
            .expect("a successful persist leaves its state behind");
        let manifest = IndexManifest::read(&dir)?;
        let metadata = IndexMetadata {
            aliases,
            mapping: data.mapping_value(),
            settings: data.settings_value(),
        };
        let doc_count = u64::from(data.live_count);
        let pin = data_dir.staging_dir("snapshot")?;
        let pinned = (|| {
            let link = |name: &str| -> Result<(), PersistError> {
                let (from, to) = (dir.join(name), pin.join(name));
                if std::fs::hard_link(&from, &to).is_err() {
                    std::fs::copy(&from, &to).map_err(|error| PersistError::io(&to, error))?;
                }
                Ok(())
            };
            let mut files = Vec::new();
            link(MANIFEST_NAME)?;
            let manifest_len = std::fs::metadata(pin.join(MANIFEST_NAME))
                .map_err(|error| PersistError::io(pin.join(MANIFEST_NAME), error))?
                .len();
            files.push(PinnedFile {
                name: MANIFEST_NAME.to_owned(),
                len: manifest_len,
                expected_hash: None,
            });
            // Framed files: the manifest records the whole length and the
            // payload hash (checked when the restored index is opened).
            for framed in [&manifest.meta, &manifest.ids] {
                link(&framed.name)?;
                files.push(PinnedFile {
                    name: framed.name.clone(),
                    len: framed.len,
                    expected_hash: None,
                });
            }
            for segment in &manifest.segments {
                link(&segment.meta.name)?;
                files.push(PinnedFile {
                    name: segment.meta.name.clone(),
                    len: segment.meta.len,
                    expected_hash: None,
                });
                // Data files: the manifest hash covers exactly `[0, len)`.
                for data_file in segment.postings.iter().chain(segment.subfields.iter()) {
                    link(&data_file.name)?;
                    files.push(PinnedFile {
                        name: data_file.name.clone(),
                        len: data_file.len,
                        expected_hash: Some(data_file.hash),
                    });
                }
            }
            // Every committed directory has a `source.dat` (possibly empty).
            link(SOURCE_NAME)?;
            Ok::<_, PersistError>(PinnedIndex {
                dir: pin.clone(),
                files,
                source_len: manifest.source_len,
                source_chunks: manifest.source_chunks.clone(),
                doc_count,
                metadata,
            })
        })();
        drop(guard);
        if pinned.is_err() {
            let _ = std::fs::remove_dir_all(&pin);
        }
        Ok(pinned?)
    }

    /// L6.2 restore: a fresh staging directory for the restored index
    /// `target`, shaped `<data>/tmp/restore-*/i-<target>/` so the files can
    /// be opened and committed in place before one atomic `rename` makes the
    /// index live. Returns `(staging root, index dir)`; the caller removes
    /// the root whatever the outcome (it is also swept at the next start).
    pub fn restore_staging_dir(
        &self,
        target: &str,
    ) -> Result<(std::path::PathBuf, std::path::PathBuf), SnapshotStateError> {
        let data_dir = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned")
            .data_dir
            .clone()
            .ok_or(SnapshotStateError::NoDataDir)?;
        let root = data_dir.staging_dir("restore")?;
        let dir = root.join(crate::persist::encode_index_dir_name(target));
        std::fs::create_dir_all(&dir).map_err(|error| PersistError::io(&dir, error))?;
        Ok((root, dir))
    }

    /// `PUT /<index>/_settings`: mutate the stored settings object of
    /// `index` and commit it (with `SURCH_DATA_DIR`, as a new generation —
    /// pending writes are sealed first, as for a mapping change). `false`
    /// when the index does not exist or the commit failed.
    pub fn update_index_settings(&self, index: &str, update: impl FnOnce(&mut Value)) -> bool {
        let mut store = self.commit_write(index);
        let Some(data) = store.indices.get_mut(index) else {
            return false;
        };
        let previous = data.settings.clone();
        update(Arc::make_mut(&mut data.settings));
        if store.persist_index(index).is_err() {
            if let Some(data) = store.indices.get_mut(index) {
                data.settings = previous;
            }
            return false;
        }
        if let Some(data) = store.indices.get(index) {
            data.follow_refresh_settings();
        }
        drop(store);
        // Answers cached under one policy may miss what the other one shows.
        self.invalidate_search_cache(index);
        self.schedule_refreshes();
        true
    }

    /// `true` when `name` is a live index or an alias name.
    pub fn index_or_alias_exists(&self, name: &str) -> bool {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        store.indices.contains_key(name) || store.aliases.contains_key(name)
    }

    /// Rebuild a logical archive privately. Neither readers nor the idle
    /// committer may observe an empty index or a prefix of its documents.
    pub(crate) fn restore_logical_index(
        &self,
        target: &str,
        mapping: IndexMapping,
        settings: Value,
        aliases: BTreeMap<String, Value>,
        documents: Vec<(String, Value)>,
    ) -> Result<u64, String> {
        // The snapshot already resolved templates. Applying local templates
        // here could introduce aliases absent from the verified archive.
        let data_dir = self.store.read().expect("state lock").data_dir.clone();
        // Written through the ordinary write path, into a store of its own.
        let private = AppState::default();
        private
            .store
            .write()
            .expect("state lock")
            .indices
            .insert(target.to_owned(), InMemoryIndex::new(mapping, settings));
        let expected = documents.len() as u64;
        let creates = documents
            .into_iter()
            .map(|(id, source)| DocumentWriteOperation::Create {
                index: target.to_owned(),
                id,
                source,
            });
        for result in private.apply_document_writes(creates.collect()) {
            if let DocumentWriteResult::Failed { id, .. } = result {
                return Err(format!("duplicate document id [{id}] in snapshot"));
            }
        }
        let mut index = private
            .commit_write(target)
            .indices
            .remove(target)
            .expect("inserted above");
        index
            .finalize_terms_for_refresh()
            .map_err(|e| e.to_string())?;
        if u64::from(index.live_count) != expected {
            return Err("restored live count disagrees with logical snapshot".into());
        }
        // 4th cross-review P1-1: `live_count` counts the `_source`
        // documents the write path accepted, including one the
        // analysis then discarded (`analyze_sources` keeps a document
        // whose analysis fails retrievable but unindexed). The
        // segment live count only holds documents actually indexed
        // (the live bit is set in `merge_analyzed`), so comparing it
        // too — the same discipline as the physical restore's
        // `live_doc_count` check and the startup migration's
        // reindexed count — refuses a logical restore that would
        // publish a partial index instead of the archived corpus.
        if index.index.live_doc_count() as u64 != expected {
            return Err(
                "restored indexed count disagrees with logical snapshot: a document \
                 counts as live but was not indexed, refusing a partial restore"
                    .into(),
            );
        }
        let Some(data_dir) = data_dir else {
            return self
                .publish_restored_index(target, index, aliases)
                .map_err(|e| e.to_string());
        };
        let (root, dir) = self
            .restore_staging_dir(target)
            .map_err(|e| e.to_string())?;
        index.persist = Some(IndexPersistState::fresh(dir));
        let result = index
            .persist(&data_dir, target)
            .map_err(SnapshotStateError::from)
            .and_then(|()| self.publish_restored_index(target, index, aliases));
        let _ = std::fs::remove_dir_all(root);
        result.map_err(|e| e.to_string())
    }

    /// L6.2 restore: make the downloaded index directory `staging` (files
    /// of a snapshot, verified by the caller) the live index `target`,
    /// without re-analysing a document.
    ///
    /// 1. the snapshot `MANIFEST` is rewritten under the `target` name;
    /// 2. the index is opened in the staging directory (framed files
    ///    hash-checked, structure validated), `patch_settings` is applied
    ///    to its settings (ES `index_settings`) and the result committed
    ///    there as a new generation;
    /// 3. journal the target and commit its transaction ID with the aliases.
    ///
    /// Returns the live document count.
    pub fn install_restored_index(
        &self,
        staging: &std::path::Path,
        target: &str,
        patch_settings: impl FnOnce(&mut Value) -> Result<(), String>,
        aliases: BTreeMap<String, Value>,
    ) -> Result<u64, SnapshotStateError> {
        self.install_restored_index_checked(staging, target, patch_settings, aliases, None)
    }

    pub(crate) fn install_restored_index_checked(
        &self,
        staging: &std::path::Path,
        target: &str,
        patch_settings: impl FnOnce(&mut Value) -> Result<(), String>,
        aliases: BTreeMap<String, Value>,
        expected_count: Option<u64>,
    ) -> Result<u64, SnapshotStateError> {
        let data_dir = self
            .store
            .read()
            .expect("state lock")
            .data_dir
            .clone()
            .ok_or(SnapshotStateError::NoDataDir)?;
        if staging.file_name()
            != Some(std::ffi::OsStr::new(
                &crate::persist::encode_index_dir_name(target),
            ))
        {
            return Err(SnapshotStateError::Persist(PersistError::corrupt(
                staging,
                "restore staging directory does not match the target index name",
            )));
        }

        // 1. Snapshot manifest -> target name.
        let mut manifest = IndexManifest::decode_file(&staging.join(MANIFEST_NAME))?;
        manifest.name = target.to_owned();
        manifest.write(staging)?;

        // 2. Open in staging (data files were blake3-verified on download),
        //    apply `index_settings`, commit the new generation in place.
        let (_, mut index) = InMemoryIndex::open_persisted(staging, false)?;
        if expected_count.is_some_and(|count| u64::from(index.live_count) != count) {
            return Err(PersistError::corrupt(
                staging,
                "restored live count disagrees with segment metadata",
            )
            .into());
        }
        // 3rd cross-review P1-1 (d): the meta `live_count` alone does
        // not prove the segments carry that many live documents — for
        // a legacy snapshot the reopen migrates (reindexes) inside
        // `open_persisted`, whose own count check runs against the
        // documents actually reindexed. Compare the segment live
        // count as well, so a restore never publishes an index whose
        // segments hold fewer documents than the snapshot promises.
        if expected_count.is_some_and(|count| index.index.live_doc_count() as u64 != count) {
            return Err(PersistError::corrupt(
                staging,
                "restored segment live count disagrees with logical snapshot",
            )
            .into());
        }
        patch_settings(Arc::make_mut(&mut index.settings)).map_err(SnapshotStateError::Settings)?;
        index.persist(&data_dir, target)?;
        self.publish_restored_index(target, index, aliases)
    }

    fn publish_restored_index(
        &self,
        target: &str,
        index: InMemoryIndex,
        aliases: BTreeMap<String, Value>,
    ) -> Result<u64, SnapshotStateError> {
        let gate = self.catalog.lock().expect("catalog lock");
        let store = self.store.read().expect("state lock");
        if store.indices.contains_key(target) {
            return Err(SnapshotStateError::IndexExists(target.to_owned()));
        }
        if store.aliases.contains_key(target) {
            return Err(SnapshotStateError::AliasConflict(target.to_owned()));
        }
        if let Some(alias) = aliases
            .keys()
            .find(|alias| *alias == target || store.indices.contains_key(*alias))
        {
            return Err(SnapshotStateError::AliasIsIndex(alias.clone()));
        }
        let mut next_aliases = store.aliases.clone();
        for (alias, definition) in aliases {
            next_aliases
                .entry(alias)
                .or_default()
                .insert(target.to_owned(), definition);
        }
        let data_dir = store.data_dir.clone();
        drop(store);
        // Keep catalog mutations serialized while readers continue to
        // use the old generation throughout all publication I/O.
        let index = if let Some(data_dir) = data_dir {
            let staging = index.persist.as_ref().expect("staged restore").dir.clone();
            drop(index);
            let final_dir = data_dir.index_dir(target);
            if final_dir
                .try_exists()
                .map_err(|e| PersistError::io(&final_dir, e))?
            {
                return Err(PersistError::corrupt(
                    &final_dir,
                    "an index directory already exists for the restored name",
                )
                .into());
            }
            #[cfg(test)]
            crash_at("staged");
            #[cfg(test)]
            publication_tests::probe(self);
            let change = crate::persist::CatalogChange::Restore(target.into());
            let id = data_dir.begin_change(&change)?;
            #[cfg(test)]
            crash_at("intent");
            let opened = (|| {
                let parent = staging.parent().expect("staging parent");
                let parent_dir =
                    std::fs::File::open(parent).map_err(|error| PersistError::io(parent, error))?;
                std::fs::rename(&staging, &final_dir)
                    .map_err(|error| PersistError::io(&final_dir, error))?;
                #[cfg(test)]
                crash_at("renamed");
                #[cfg(test)]
                publication_tests::probe(self);
                data_dir.sync_indices()?;
                fsync_open_dir(parent, &parent_dir)?;
                #[cfg(test)]
                crash_at("synced");
                #[cfg(test)]
                publication_tests::probe(self);
                let (_, opened) = InMemoryIndex::open_persisted(&final_dir, false)?;
                #[cfg(test)]
                crash_at("opened");
                #[cfg(test)]
                publication_tests::probe(self);
                data_dir.commit_aliases(&next_aliases, &id)?;
                #[cfg(test)]
                crash_at("committed");
                #[cfg(test)]
                publication_tests::probe(self);
                Ok::<_, PersistError>(opened)
            })();
            // Preserve the publication error. A failed cleanup leaves the
            // journal for recovery and fences further persistent changes.
            let _ = data_dir.finish_change(&change, opened.is_ok());
            opened?
        } else {
            index
        };
        let live = u64::from(index.live_count);
        let mut store = self.store.write().expect("state lock");
        store.indices.insert(target.to_owned(), index);
        self.scroll_table
            .reconcile(|name| store.live_allocations(name));
        store.aliases = next_aliases;
        #[cfg(test)]
        crash_at("published");
        drop(store);
        drop(gate);
        self.invalidate_search_cache(target);
        refresh_memory_gauges(self, target);
        self.schedule_refreshes();
        Ok(live)
    }
}

/// L6.2: one file of a pinned index generation.
#[derive(Debug, Clone)]
pub struct PinnedFile {
    /// File name inside the index directory (and the pin directory).
    pub name: String,
    /// Bytes to snapshot: `[0, len)`.
    pub len: u64,
    /// blake3 of `[0, len)` when the manifest records it (`.pst` / `.sub`
    /// data files); framed files carry a payload hash instead.
    pub expected_hash: Option<[u8; 32]>,
}

/// L6.2: a committed index generation pinned for a snapshot upload.
#[derive(Debug, Clone)]
pub struct PinnedIndex {
    /// Private directory holding hard links to every file below.
    pub dir: std::path::PathBuf,
    /// `MANIFEST` first, then `META`, `IDMP` and the segment files.
    pub files: Vec<PinnedFile>,
    /// Committed prefix of `source.dat` (`dir/source.dat`).
    pub source_len: u64,
    /// `(end, blake3 of [previous end, end))` chunks of that prefix.
    pub source_chunks: Vec<(u64, [u8; 32])>,
    pub doc_count: u64,
    pub metadata: IndexMetadata,
}

/// L6.2 errors of the persistence side of snapshot / restore.
#[derive(Debug, thiserror::Error)]
pub enum SnapshotStateError {
    #[error("segment snapshots require SURCH_DATA_DIR on this node")]
    NoDataDir,
    #[error("index [{0}] missing")]
    IndexMissing(String),
    #[error("index [{0}] already exists")]
    IndexExists(String),
    #[error("an alias named [{0}] already exists")]
    AliasConflict(String),
    #[error("alias [{0}] conflicts with an existing index")]
    AliasIsIndex(String),
    #[error("{0}")]
    Settings(String),
    #[error(transparent)]
    Persist(#[from] PersistError),
}

fn create_index_if_missing(
    store: &mut MemoryStore,
    index: &str,
    explicit_mapping: IndexMapping,
    explicit_settings: Value,
    explicit_aliases: BTreeMap<String, Value>,
) {
    if store.indices.contains_key(index) {
        return;
    }

    let templates = matching_index_templates(index, &store.index_templates);
    let defaults = template_defaults_for_new_index(&templates);
    let mut mapping = defaults.mapping;
    merge_mapping_fields(&mut mapping, &explicit_mapping);
    let mut settings = defaults.settings;
    merge_settings(&mut settings, &explicit_settings);
    // MVP L2b: ES stamps `index.creation_date` (epoch millis) when an
    // index is created; `_cat/indices?h=creation.date.string` reads it.
    // Kept in the settings object, which META persists verbatim (L6).
    crate::index::stamp_creation_date(&mut settings);
    let mut aliases = defaults.aliases;
    aliases.extend(explicit_aliases);
    store
        .indices
        .insert(index.to_owned(), InMemoryIndex::new(mapping, settings));

    for (alias, definition) in aliases {
        store
            .aliases
            .entry(alias)
            .or_default()
            .insert(index.to_owned(), definition);
    }
}

fn matching_index_templates<'a>(
    index: &str,
    index_templates: &'a BTreeMap<String, StoredIndexTemplate>,
) -> Vec<(&'a String, &'a StoredIndexTemplate)> {
    let mut matching_templates = index_templates
        .iter()
        .filter(|(_, template)| {
            template
                .index_patterns
                .iter()
                .any(|pattern| index_pattern_matches(pattern, index))
        })
        .collect::<Vec<_>>();

    matching_templates.sort_by(|(left_name, left), (right_name, right)| {
        left.priority
            .cmp(&right.priority)
            .then_with(|| left_name.cmp(right_name))
    });
    matching_templates
}

#[derive(Default)]
struct TemplateDefaults {
    mapping: IndexMapping,
    settings: Value,
    aliases: BTreeMap<String, Value>,
}

fn template_defaults_for_new_index(
    matching_templates: &[(&String, &StoredIndexTemplate)],
) -> TemplateDefaults {
    let mut defaults = TemplateDefaults {
        mapping: IndexMapping::default(),
        settings: Value::Object(Default::default()),
        aliases: BTreeMap::new(),
    };

    for (_, template) in matching_templates {
        merge_mapping_fields(&mut defaults.mapping, &template.mapping);
        merge_settings(&mut defaults.settings, &template.settings);
        defaults.aliases.extend(template.aliases.clone());
    }
    defaults
}

fn snapshot_component_templates(
    template: &mut StoredIndexTemplate,
    component_templates: &BTreeMap<String, StoredComponentTemplate>,
) -> Result<(), String> {
    let inline_mapping = template.mapping.clone();
    let inline_settings = template.settings.clone();
    let inline_aliases = template.aliases.clone();

    template.mapping = IndexMapping::default();
    template.settings = Value::Object(Default::default());
    template.aliases.clear();

    for component_name in &template.composed_of {
        let component = component_templates
            .get(component_name)
            .ok_or_else(|| component_name.clone())?;
        merge_mapping_fields(&mut template.mapping, &component.mapping);
        merge_settings(&mut template.settings, &component.settings);
        template.aliases.extend(component.aliases.clone());
    }

    merge_mapping_fields(&mut template.mapping, &inline_mapping);
    merge_settings(&mut template.settings, &inline_settings);
    template.aliases.extend(inline_aliases);
    Ok(())
}

fn merge_mapping_fields(target: &mut IndexMapping, source: &IndexMapping) {
    for (field, mapping) in source.fields() {
        target.set_field_mapping(field.to_owned(), mapping.clone());
    }
    // A1/A13: carry the `settings.analysis` block (edge_ngram tokenizers,
    // user-defined analyzers/normalizers) onto the stored mapping so the
    // custom analyzers its fields reference resolve at index + query time.
    // Without this the create path dropped analysis and edge_ngram
    // sub-fields silently fell back to the default analyzer.
    let analysis = source.analysis();
    if analysis != &AnalysisSettings::default() {
        target.set_analysis(analysis.clone());
    }
}

/// Lay the settings of `source` over those of `target`. The refresh interval,
/// which Surch acts on, must not end up in two spellings that disagree: the one
/// of `source` replaces them.
fn merge_settings(target: &mut Value, source: &Value) {
    let interval = |settings: &Value| {
        let flat = crate::snapshot_es::service::flatten_index_settings(settings).ok()?;
        flat.get(REFRESH_INTERVAL).cloned()
    };
    let replaced = interval(target).and_then(|_| interval(source));
    merge_settings_values(target, source);
    if let Some(value) = replaced {
        let change = BTreeMap::from([(REFRESH_INTERVAL.to_owned(), value)]);
        crate::snapshot_es::service::apply_index_settings(target, &change, &[]);
    }
}

fn merge_settings_values(target: &mut Value, source: &Value) {
    let (Some(target), Some(source)) = (target.as_object_mut(), source.as_object()) else {
        return;
    };

    for (key, value) in source {
        match (target.get_mut(key), value) {
            (Some(target_value), Value::Object(_)) if target_value.is_object() => {
                merge_settings_values(target_value, value);
            }
            _ => {
                target.insert(key.clone(), value.clone());
            }
        }
    }
}

fn index_pattern_matches(pattern: &str, index: &str) -> bool {
    let pattern = pattern.chars().collect::<Vec<_>>();
    let index = index.chars().collect::<Vec<_>>();
    let mut matches = vec![vec![false; index.len() + 1]; pattern.len() + 1];
    matches[0][0] = true;

    for pattern_index in 1..=pattern.len() {
        if pattern[pattern_index - 1] == '*' {
            matches[pattern_index][0] = matches[pattern_index - 1][0];
        }
    }

    for pattern_index in 1..=pattern.len() {
        for index_index in 1..=index.len() {
            matches[pattern_index][index_index] = match pattern[pattern_index - 1] {
                '*' => {
                    matches[pattern_index - 1][index_index]
                        || matches[pattern_index][index_index - 1]
                }
                '?' => matches[pattern_index - 1][index_index - 1],
                character => {
                    character == index[index_index - 1]
                        && matches[pattern_index - 1][index_index - 1]
                }
            };
        }
    }

    matches[pattern.len()][index.len()]
}

/// Intersect a compact prefix set with a candidate list, walking the smaller side.
pub(crate) fn intersect_prefix(set: &RoaringDocSet, within: Option<&[u32]>) -> Vec<u32> {
    match within {
        Some(within) if within.len() < set.len() => within
            .iter()
            .copied()
            .filter(|id| set.contains(*id))
            .collect(),
        Some(within) => set
            .iter()
            .filter(|id| within.binary_search(id).is_ok())
            .collect(),
        None => set.iter().collect(),
    }
}

const GALLOP_RATIO: usize = 16;

/// Intersect two ascending, unique id lists. Gallop in the longer list
/// when the other is much shorter.
pub(crate) fn sorted_intersection(left: &[u32], right: &[u32]) -> Vec<u32> {
    let (small, large) = if left.len() <= right.len() {
        (left, right)
    } else {
        (right, left)
    };
    let mut out = Vec::with_capacity(small.len());
    if small.is_empty() {
        return out;
    }
    if large.len() / small.len() >= GALLOP_RATIO {
        let mut rest = large;
        for &id in small.iter().take_while(Stage::Decode.continuing()) {
            let position = rest.partition_point(|&candidate| candidate < id);
            rest = &rest[position..];
            match rest.first() {
                Some(&candidate) if candidate == id => {
                    out.push(id);
                    rest = &rest[1..];
                }
                Some(_) => {}
                None => break,
            }
        }
        return out;
    }
    let (mut i, mut j) = (0, 0);
    let mut visited = 0;
    while i < small.len() && j < large.len() {
        if Stage::Decode.at(visited).is_err() {
            return Vec::new();
        }
        visited += 1;
        match small[i].cmp(&large[j]) {
            std::cmp::Ordering::Less => i += 1,
            std::cmp::Ordering::Greater => j += 1,
            std::cmp::Ordering::Equal => {
                out.push(small[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out
}

/// Link lot 1: union of two ascending, duplicate-free id lists, ascending
/// and duplicate-free.
pub(crate) fn sorted_union(left: &[u32], right: &[u32]) -> Vec<u32> {
    let mut out = Vec::with_capacity(left.len() + right.len());
    let (mut i, mut j) = (0, 0);
    while i < left.len() && j < right.len() {
        match left[i].cmp(&right[j]) {
            std::cmp::Ordering::Less => {
                out.push(left[i]);
                i += 1;
            }
            std::cmp::Ordering::Greater => {
                out.push(right[j]);
                j += 1;
            }
            std::cmp::Ordering::Equal => {
                out.push(left[i]);
                i += 1;
                j += 1;
            }
        }
    }
    out.extend_from_slice(&left[i..]);
    out.extend_from_slice(&right[j..]);
    out
}

/// MVP link lot 2: whether the `index_prefixes` postings of `field` hold
/// exactly the documents a `prefix` query on `value` matches, so the
/// candidate set needs no `_source` re-check and an optional prefix clause
/// scores by posting membership.
///
/// Elasticsearch answers such a query from the indexed terms (the
/// `_index_prefix` sub-field inside the `[min_chars, max_chars]` window),
/// which is what the prefix postings store (see
/// `DocumentIndex::add_document_with_mapping`, every analysed term's
/// prefixes). Deliberately narrow: a `text` field analysed by the builtin
/// `standard` analyzer at index and search time, and a value of ASCII
/// digits only within the window, for which the query-side normalisations
/// (`term_query_value`, `normalize_text`) are the identity. That covers
/// the deces birth-year prefix; any other prefix keeps the re-checked
/// path.
///
/// Out-of-bounds prefix lot: any length, not only the window. Outside it
/// Elasticsearch runs the prefix on the base field's terms, which for such
/// a field and value hold the same match set; the postings are then built
/// from the term dictionary (see [`prefix_in_window`]).
pub(crate) fn prefix_is_exact(mapping: &IndexMapping, field: &str, value: &str) -> bool {
    let Some(field_mapping) = mapping.field(field) else {
        return false;
    };
    if field_mapping.index_prefixes.is_none() {
        return false;
    }
    let standard = |analyzer: ResolvedAnalyzer| {
        matches!(analyzer, ResolvedAnalyzer::Builtin(AnalyzerName::Standard))
    };
    field_mapping.field_type == FieldType::Text
        && standard(field_mapping.index_analyzer(mapping.analysis()))
        && standard(mapping.search_analyzer(field))
        && !value.is_empty()
        && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// Out-of-bounds prefix lot: whether the prefix postings of `field` hold
/// `value` (its length is inside the `index_prefixes` window); outside it,
/// an exact prefix is answered from the term dictionary.
pub(crate) fn prefix_in_window(mapping: &IndexMapping, field: &str, value: &str) -> bool {
    mapping
        .field(field)
        .and_then(|field_mapping| field_mapping.index_prefixes)
        .is_some_and(|bounds| (bounds.min_chars..=bounds.max_chars).contains(&value.len()))
}

#[cfg(test)]
thread_local! {
    /// Link lot 3: fuzzy clause expansions computed (test only).
    static FUZZY_EXPANSIONS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Bounded keyword sort: force every stored-column read to fail
    /// (test only), and count the column reads performed (test only).
    static SUBFIELD_READ_FAIL_FOR_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SUBFIELD_READS_FOR_TEST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Whole-index projections built (test only): a matched-set request
    /// must leave this at zero.
    static SUBFIELD_PROJECTIONS_FOR_TEST: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// O3-b.0 attribution (test only): codes scanned by the large
    /// matched-set branch of `for_each_doc_value` since the last
    /// take — one per code of every visited column, matched or not.
    /// Charged once per column after its dict and code loops
    /// complete, so a column aborted by cancellation/error
    /// contributes nothing: totals cover fully walked columns, not
    /// partial work before an abort.
    static SUBFIELD_CODES_SCANNED_FOR_TEST: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// Test only: make the bounded sub-field readers fail as a truncated
/// spilled column would.
#[cfg(test)]
pub(crate) fn set_subfield_read_fail_for_test(fail: bool) {
    SUBFIELD_READ_FAIL_FOR_TEST.with(|cell| cell.set(fail));
}

/// Test only: bounded sub-field reader calls since the last call.
#[cfg(test)]
pub(crate) fn take_subfield_reads_for_test() -> u64 {
    SUBFIELD_READS_FOR_TEST.with(|cell| cell.replace(0))
}

/// Test only: whole-index sub-field projections built since the last
/// call ([`AppState::subfield_projection`]).
#[cfg(test)]
pub(crate) fn take_subfield_projections_for_test() -> u64 {
    SUBFIELD_PROJECTIONS_FOR_TEST.with(|cell| cell.replace(0))
}

/// Test only (O3-b.0): codes scanned by the large matched-set walk
/// since the last call (fully walked columns only; see
/// `SUBFIELD_CODES_SCANNED_FOR_TEST`).
#[cfg(test)]
pub(crate) fn take_subfield_codes_scanned_for_test() -> u64 {
    SUBFIELD_CODES_SCANNED_FOR_TEST.with(|cell| cell.replace(0))
}

/// Link lot 3 (test only): fuzzy clause expansions computed since the last
/// call.
#[cfg(test)]
pub(crate) fn take_fuzzy_expansions_for_test() -> u64 {
    FUZZY_EXPANSIONS.with(|cell| cell.replace(0))
}

/// One armed whole-transition of the materialise/read window (test only).
#[cfg(test)]
type TermsReadyTransitionOp = Box<dyn FnOnce(&AppState)>;

#[cfg(test)]
thread_local! {
    /// PR #29 re-review (P1-4, test only): the next exact-prefix term
    /// dictionary read fails as if its postings could not be read, so an
    /// API-level test can prove the request answers an explicit 500
    /// instead of falling back to an unbounded `_source` scan.
    static PREFIX_READ_ERROR_INJECTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// PR #29 review #13.92 (P0-1, test only): the next checked term
    /// postings read on this thread fails as if unreadable, on every
    /// layout (RAM included, where no real I/O error exists to inject).
    static TERM_READ_ERROR_INJECTED: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
    /// Round-4 P0-1 (test only): the next checked read of THIS field's
    /// postings fails, so a test can break the aggregated field without
    /// touching the queried field's reads earlier in the same request.
    static TERM_READ_ERROR_FIELD: RefCell<Option<String>> = const { RefCell::new(None) };
    /// PR #29 re-review (P2-1, test only): out-of-window exact prefix sets
    /// actually built (term dictionary unions) on this thread.
    static EXACT_PREFIX_CONSTRUCTIONS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    /// PR #29 review #14.28 (P1, test only): the document ids whose delete
    /// must land BETWEEN the term-dictionary materialisation and the read
    /// guard, one per materialise/read round — the exact window
    /// [`AppState::with_materialized_terms_reader`] closes. Empty disarms.
    static TERMS_READY_TRANSITION: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
    /// Lot 2a terms429 (test only): whole transitions (e.g. an index
    /// replacement reusing the same ids) landing in the same window, one
    /// per materialise/read round. Drained before the delete queue.
    static TERMS_READY_TRANSITION_OPS: RefCell<VecDeque<TermsReadyTransitionOp>> =
        const { RefCell::new(VecDeque::new()) };
}

/// Test hook: let a delete of each id land between the materialisation and
/// the read guard of the next dictionary-dependent reads (a root
/// exact-prefix `/_count`, a search prefix set), one id per round, in
/// order. Synchronous and single-shot — no sleep, no thread: the write
/// happens inside the window it has to disturb, and arming `k` ids makes
/// the first `k` rounds lose the race.
#[cfg(test)]
pub(crate) fn arm_terms_ready_transitions_for_test(ids: &[&str]) {
    TERMS_READY_TRANSITION.with(|cell| {
        cell.borrow_mut()
            .extend(ids.iter().map(|id| (*id).to_owned()))
    });
}

/// Test hook: land a whole transition (index replacement, ...) in the
/// same materialise/read window, one per round. Drained before the
/// delete ids of [`arm_terms_ready_transitions_for_test`].
#[cfg(test)]
pub(crate) fn arm_terms_ready_transition_op_for_test(op: impl FnOnce(&AppState) + 'static) {
    TERMS_READY_TRANSITION_OPS.with(|cell| cell.borrow_mut().push_back(Box::new(op)));
}

/// Test hook: make the next checked term postings read on this thread fail.
#[cfg(test)]
pub(crate) fn inject_term_read_error_for_test() {
    TERM_READ_ERROR_INJECTED.with(|cell| cell.set(true));
}

/// Test hook: make the next checked read of `field`'s postings fail.
#[cfg(test)]
pub(crate) fn inject_term_read_error_for_field_for_test(field: &str) {
    TERM_READ_ERROR_FIELD.with(|cell| *cell.borrow_mut() = Some(field.to_owned()));
}

pub(crate) fn consume_term_read_error_injection_for_field(field: &str) -> bool {
    #[cfg(test)]
    {
        TERM_READ_ERROR_FIELD.with(|cell| {
            let mut slot = cell.borrow_mut();
            if slot.as_deref() == Some(field) {
                *slot = None;
                true
            } else {
                false
            }
        })
    }
    #[cfg(not(test))]
    {
        let _ = field;
        false
    }
}

fn consume_term_read_error_injection() -> bool {
    #[cfg(test)]
    {
        TERM_READ_ERROR_INJECTED.with(|cell| cell.replace(false))
    }
    #[cfg(not(test))]
    {
        false
    }
}

/// Test hook: make the next exact-prefix postings read on this thread fail.
#[cfg(test)]
pub(crate) fn inject_prefix_read_error_for_test() {
    PREFIX_READ_ERROR_INJECTED.with(|cell| cell.set(true));
}

/// Test hook: exact-prefix set constructions on this thread since last call.
#[cfg(test)]
pub(crate) fn take_exact_prefix_constructions_for_test() -> u64 {
    EXACT_PREFIX_CONSTRUCTIONS.with(|cell| cell.replace(0))
}

fn consume_prefix_read_error_injection() -> bool {
    #[cfg(test)]
    {
        PREFIX_READ_ERROR_INJECTED.with(|cell| cell.replace(false))
    }
    #[cfg(not(test))]
    {
        false
    }
}

fn record_exact_prefix_construction() {
    #[cfg(test)]
    EXACT_PREFIX_CONSTRUCTIONS.with(|cell| cell.set(cell.get().saturating_add(1)));
}

/// Memory lot M3 (GPT re-review P1-2): the refusal under the write lock.
/// [`AppState::write_store_for`] is the path a write takes when its index
/// was replaced after [`AppState::bring_id_maps_to_heap`] ran; here it is
/// called directly on an index whose prefix postings became unreadable.
#[cfg(all(test, unix))]
mod write_store_for_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn review_generation_readers_do_not_serialize_misses() {
        let app = AppState::default();
        let initial = app.search_cache_generation("docs");
        let read = app.search_cache.read().unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let other = app.clone();
        let thread = std::thread::spawn(move || {
            let _ = tx.send(other.search_cache_generation("docs"));
        });
        let result = rx.recv_timeout(Duration::from_secs(2));
        drop(read);
        thread.join().unwrap();
        assert!(Arc::ptr_eq(&initial, &result.unwrap()));
    }

    #[test]
    fn unpinned_refresh_writes_keep_the_private_index() {
        let app = AppState::default();
        app.index_document("docs", "1", json!({"name":"original"}));
        let private_index = || {
            let store = app.store.read().unwrap();
            let data = &store.indices["docs"];
            assert_eq!(Arc::strong_count(&data.index), 1);
            assert_eq!(Arc::strong_count(&data.dense), 1);
            assert!(!data.index.shares_segments());
            Arc::as_ptr(&data.index)
        };
        app.refresh_index("docs").unwrap();
        let original = private_index();
        app.index_document("docs", "2", json!({"name":"insert"}));
        assert_eq!(private_index(), original);
        app.refresh_index("docs").unwrap();
        app.index_document("docs", "1", json!({"name":"update"}));
        assert_eq!(private_index(), original);
        app.refresh_index("docs").unwrap();
        app.delete_document("docs", "1");
        assert_eq!(private_index(), original);
        app.refresh_index("docs").unwrap();
        app.merge_field_mappings(
            "docs",
            &[("extra".into(), FieldMapping::new(FieldType::Keyword, None))],
        )
        .unwrap();
        assert_eq!(private_index(), original);
        assert_eq!(app.documents_for_term("docs", "name", "insert"), ["2"]);
    }

    #[test]
    fn scroll_shares_prefixes_and_excludes_writer_state() {
        let app = AppState::default();
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "PRENOMS",
            FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(
                surch_index::mapping::FieldPrefixes {
                    min_chars: 2,
                    max_chars: 10,
                },
            )),
        );
        app.set_mapping("docs", mapping);
        app.apply_document_writes(vec![DocumentWriteOperation::Index {
            index: "docs".into(),
            id: "1".into(),
            source: json!({"PRENOMS":"Marie"}),
        }]);
        app.refresh_index("docs").unwrap();
        let view = app.scroll_snapshot(&["docs".into()]).unwrap();
        let live = app.store.read().unwrap();
        let pinned = view.store.read().unwrap();
        let a = &live.indices["docs"];
        let b = &pinned.indices["docs"];
        assert_eq!(b.index.prefix_postings_count("PRENOMS", "mar"), 1);
        assert!(std::ptr::eq(
            a.index.prefix_postings_map(),
            b.index.prefix_postings_map()
        ));
        assert!(Arc::ptr_eq(&a.index, &b.index));
        assert!(Arc::ptr_eq(&a.dense, &b.dense));
        assert!(!b.index.terms_dirty());
        assert_eq!(b.index.postings_builder_bytes(), 0);
        assert!(b.generation_is_empty());
        assert!(Arc::ptr_eq(&a.dead, &b.dead));
        assert_eq!(b.published_layers.len(), a.published_layers.len());
        assert!(b.source_store.pending.is_empty());
        assert_eq!(b.term_hits("PRENOMS", "marie"), ["1"]);
    }

    #[test]
    fn scroll_writes_leave_sealed_data_intact() {
        let app = AppState::default();
        app.index_document("docs", "1", json!({"name":"old"}));
        app.refresh_index("docs").unwrap();
        let view = app.scroll_snapshot(&["docs".into()]).unwrap();
        let pinned = view.store.read().unwrap();
        let old = &pinned.indices["docs"];
        let old_uid = old.dense.uid(0).unwrap().as_ptr();
        let build = old.index.terms_build_count();
        app.apply_document_writes(vec![DocumentWriteOperation::Index {
            index: "docs".into(),
            id: "2".into(),
            source: json!({"name":"bulk"}),
        }]);
        app.refresh_index("docs").unwrap();
        {
            let live = app.store.read().unwrap();
            let new = &live.indices["docs"];
            assert_eq!(new.dense.uid(0).unwrap().as_ptr(), old_uid);
            assert_eq!(
                new.dense.tail.documents.len(),
                1,
                "only append the new slot"
            );
            assert_eq!(old.index.terms_build_count(), build + 1);
            // Lot M2: merge-on-publish may replace the pinned base
            // segment in the writer's vector (the pin keeps its own
            // forked vector — asserted intact through the view below);
            // segment sharing is no longer the invariant.
            assert_eq!(Arc::strong_count(&new.index), 1);
        }
        drop(pinned);
        app.index_document("docs", "3", json!({"name":"single"}));
        app.delete_document("docs", "1");
        app.refresh_index("docs").unwrap();
        assert_eq!(view.documents_for_term("docs", "name", "old"), ["1"]);
        assert_eq!(view.document_count("docs"), 1);
        assert_eq!(app.document_count("docs"), 2);
        assert!(app.get_document("docs", "1").is_none());
        assert_eq!(app.documents_for_term("docs", "name", "bulk"), ["2"]);
        assert_eq!(app.documents_for_term("docs", "name", "single"), ["3"]);
    }

    /// Lot B review P1-1: a delete-only batch changes no term dictionary and
    /// no segment count, but must invalidate a `ScoringPostingsSnapshot`
    /// taken before it via the monotonic tombstone epoch.
    #[test]
    fn delete_only_batch_invalidates_scoring_postings_snapshot() {
        let app = AppState::default();
        app.create_index("docs", None, json!({}), BTreeMap::new());
        // Disk-backed postings so `scoring_postings_snapshot` returns `Some`.
        app.set_postings_disk_enabled("docs", true);
        app.index_document("docs", "1", json!({"name": "alpha"}));
        app.index_document("docs", "2", json!({"name": "beta"}));
        app.refresh_index("docs").unwrap();

        let before = app.scoring_postings_snapshot("docs");
        assert!(before.is_some(), "snapshot requires disk-backed postings");

        // Delete-only: no append, no FST rebuild, no new segment.
        app.delete_document("docs", "1");

        let after = app.scoring_postings_snapshot("docs");
        assert!(after.is_some(), "snapshot still available after the delete");
        assert_ne!(
            before, after,
            "a delete-only batch must invalidate the scoring postings snapshot"
        );
    }

    #[test]
    fn scroll_bulk_updates_do_not_walk_the_dictionary_for_admission() {
        let app = AppState::default();
        app.index_document("docs", "1", json!({"name":"old"}));
        app.refresh_index("docs").unwrap();
        let _pin = app.scroll_snapshot(&["docs".into()]).unwrap();
        MEMORY_WALKS.set(0);
        let results = app.apply_document_writes(
            (0..8)
                .map(|n| DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: "1".into(),
                    source: json!({"name":n.to_string()}),
                })
                .collect(),
        );
        assert!(results
            .iter()
            .all(|r| matches!(r, DocumentWriteResult::Applied { .. })));
        assert_eq!(MEMORY_WALKS.get(), 0);
    }

    #[test]
    fn scroll_large_index_accepts_updates_deletes_and_mapping_changes() {
        let app = AppState::default();
        app.index_document("docs", "1", json!({"name":"old"}));
        app.index_document("docs", "2", json!({"name":"removed"}));
        app.apply_document_writes(
            (4..65_540)
                .map(|n| DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: n.to_string(),
                    source: serde_json::json!({}),
                })
                .collect(),
        );
        app.refresh_index("docs").unwrap();
        let pinned = app.scroll_snapshot(&["docs".into()]).unwrap();
        app.index_document("docs", "3", json!({"name":"late"}));
        let update = |id: &str| DocumentWriteOperation::Update {
            index: "docs".into(),
            id: id.into(),
            change: DocumentUpdate {
                doc: json!({"name":"changed"}).as_object().unwrap().clone(),
                upsert: None,
                doc_as_upsert: false,
                detect_noop: true,
            },
        };
        let delete = |id: &str| DocumentWriteOperation::Delete {
            index: "docs".into(),
            id: id.into(),
        };
        let results = app.apply_document_writes(vec![update("1"), update("3"), delete("2")]);
        assert!(
            results
                .iter()
                .all(|r| matches!(r, DocumentWriteResult::Applied { .. })),
            "{results:?}"
        );
        app.merge_field_mappings(
            "docs",
            &[("extra".into(), FieldMapping::new(FieldType::Keyword, None))],
        )
        .unwrap();
        app.refresh_index("docs").unwrap();
        assert_eq!(
            app.documents_for_term("docs", "name", "changed"),
            ["1", "3"]
        );
        assert!(app.get_document("docs", "2").is_none());
        app.delete_document("docs", "3");
        app.index_document("docs", "1", json!({"name":"latest"}));
        assert_eq!(app.document_count("docs"), 65_537);
        assert_eq!(app.get_document("docs", "1").unwrap()["name"], "latest");
        assert_eq!(pinned.documents_for_term("docs", "name", "old"), ["1"]);
        assert_eq!(pinned.get_document("docs", "2").unwrap()["name"], "removed");
        assert!(pinned.get_document("docs", "3").is_none());
        assert!(pinned
            .index_mapping("docs")
            .unwrap()
            .field("extra")
            .is_none());
    }

    #[test]
    fn scroll_cap_survives_tiny_merge_limit_with_and_without_refresh() {
        for refresh in [true, false] {
            let app = AppState::default();
            app.create_index("docs", None, json!({}), Default::default());
            app.set_merge_max_docs_override("docs", Some(1));
            let mut pins = vec![];
            for n in 0..50 {
                app.index_document("docs", &n.to_string(), json!({"name":"marie"}));
                if refresh {
                    app.refresh_index("docs").unwrap();
                }
                pins.push(app.scroll_snapshot(&["docs".into()]).unwrap());
                let store = app.store.read().unwrap();
                let data = &store.indices["docs"];
                assert!(
                    data.index.segment_count() <= 18,
                    "cycle {n}, refresh={refresh}"
                );
                assert!(data.dense.frozen.len() <= 16);
            }
            for (n, pin) in pins.iter().enumerate() {
                assert_eq!(pin.documents_for_term("docs", "name", "marie").len(), n + 1);
            }
        }
    }

    #[test]
    fn scroll_release_does_not_copy_large_base_ids() {
        let app = AppState::default();
        let uid = "z".repeat(128 * 1024);
        app.index_document("docs", &uid, json!({"name":"base"}));
        app.refresh_index("docs").unwrap();
        let pin = app.scroll_snapshot(&["docs".into()]).unwrap();
        let base = Arc::as_ptr(&app.store.read().unwrap().indices["docs"].dense.tail);
        app.index_document("docs", "next", json!({"name":"next"}));
        app.refresh_index("docs").unwrap();
        drop(pin);
        app.index_document("docs", "last", json!({"name":"last"}));
        app.refresh_index("docs").unwrap();
        let store = app.store.read().unwrap();
        let dense = &store.indices["docs"].dense;
        assert!(dense.frozen.iter().any(|chunk| Arc::as_ptr(chunk) == base));
        assert_eq!(dense.uid(0).unwrap(), uid);
    }

    #[test]
    fn scroll_refresh_fanout_stays_bounded_and_reclaims_released_layers() {
        for pin_every_generation in [false, true] {
            let app = AppState::default();
            let mut mapping = IndexMapping::new();
            mapping.set_field_mapping(
                "name",
                FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(
                    surch_index::mapping::FieldPrefixes {
                        min_chars: 2,
                        max_chars: 10,
                    },
                )),
            );
            app.set_mapping("docs", mapping);
            app.set_merge_fanin_override("docs", 8);
            let mut pins = Vec::new();
            for n in 0..64 {
                let id = n.to_string();
                app.apply_document_writes(vec![DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: id.clone(),
                    source: json!({"name":"marie"}),
                }]);
                app.refresh_index("docs").unwrap();
                if n == 0 || pin_every_generation {
                    pins.push(app.scroll_snapshot(&["docs".into()]).unwrap());
                }
                let store = app.store.read().unwrap();
                let data = &store.indices["docs"];
                assert!(data.index.segment_count() <= 18, "cycle {n}");
                if n == 8 && !pin_every_generation {
                    // Lot M2: merge-on-publish collapses base + tail into
                    // one sealed segment (+ trailing empty active).
                    assert_eq!(data.index.segment_count(), 2, "merge the private tail");
                }
                assert!(data.index.prefix_layer_count() <= 17, "cycle {n}");
                assert!(data.dense.frozen.len() <= 16, "cycle {n}");
                assert_eq!(data.index.prefix_postings_count("name", "mar"), n + 1);
                assert_eq!(data.dense.uid(n as u32).as_deref(), Some(id.as_str()));
            }
            assert_eq!(app.documents_for_term("docs", "name", "marie").len(), 64);
            for (n, pin) in pins.iter().enumerate() {
                assert_eq!(pin.document_count("docs"), (n + 1) as u64);
                assert_eq!(
                    pin.get_document("docs", &n.to_string()).unwrap()["name"],
                    "marie"
                );
                assert_eq!(
                    pin.store.read().unwrap().indices["docs"]
                        .index
                        .prefix_postings_count("name", "mar"),
                    (n + 1) as u64
                );
            }
            drop(pins);
            app.index_document("docs", "64", json!({"name":"marie"}));
            app.refresh_index("docs").unwrap();
            let store = app.store.read().unwrap();
            let data = &store.indices["docs"];
            assert!(data.index.segment_count() <= 18);
            assert!(data.dense.frozen.is_empty());
            for id in 0..65 {
                assert_eq!(data.dense.uid(id).unwrap(), id.to_string());
            }
        }
    }

    #[test]
    fn scroll_sees_current_writes_and_keeps_the_builder() {
        let app = AppState::default();
        let put = |id: &str, name: &str| DocumentWriteOperation::Index {
            index: "docs".into(),
            id: id.into(),
            source: json!({"name":name}),
        };
        app.apply_document_writes(vec![put("1", "old")]);
        let first = app.scroll_snapshot(&["docs".into()]).unwrap();
        assert_eq!(first.document_count("docs"), 1);
        assert_eq!(first.documents_for_term("docs", "name", "old"), ["1"]);
        {
            let store = app.store.read().unwrap();
            let data = &store.indices["docs"];
            assert!(!data.index.terms_dirty());
            // Lot M2: the published builder is never written; the
            // writer's accumulating bytes live in the generation slot.
            assert_eq!(data.index.postings_builder_bytes(), 0);
            assert_eq!(data.index.terms_build_count(), 1);
        }
        app.apply_document_writes(vec![put("2", "second")]);
        {
            let store = app.store.read().unwrap();
            let data = &store.indices["docs"];
            assert!(
                data.writer.pending_bytes() > 0,
                "the unpublished generation holds the new write"
            );
        }
        app.refresh_index("docs").unwrap();
        app.apply_document_writes(vec![put("1", "new"), put("3", "third")]);
        assert_eq!(app.documents_for_term("docs", "name", "new"), ["1"]);
        let old = app.scroll_snapshot(&["docs".into()]).unwrap();
        assert_eq!(old.document_count("docs"), 3);
        assert_eq!(old.documents_for_term("docs", "name", "new"), ["1"]);
        app.refresh_index("docs").unwrap();
        assert_eq!(first.get_document("docs", "1").unwrap()["name"], "old");
        assert_eq!(
            app.scroll_snapshot(&["docs".into()])
                .unwrap()
                .document_count("docs"),
            3
        );
    }

    #[test]
    fn scroll_append_persists_both_prefix_layers_and_dense_chunks() {
        let dir = crate::test_scratch::Scratch::new("scroll-append");
        {
            let app = AppState::open_with_data_dir(&dir).unwrap();
            let mut mapping = IndexMapping::new();
            mapping.set_field_mapping(
                "name",
                FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(
                    surch_index::mapping::FieldPrefixes {
                        min_chars: 2,
                        max_chars: 10,
                    },
                )),
            );
            app.create_index("docs", Some(mapping), json!({}), BTreeMap::new());
            app.index_document("docs", "1", json!({"name":"marie"}));
            app.refresh_index("docs").unwrap();
            let pinned = app.scroll_snapshot(&["docs".into()]).unwrap();
            app.index_document("docs", "2", json!({"name":"marion"}));
            app.refresh_index("docs").unwrap();
            let live = app.store.read().unwrap();
            let a = &live.indices["docs"];
            // Lot M2: merge-on-publish may have replaced the pinned
            // base segment in the writer's vector; the pin's snapshot
            // below (prefix count 1) is the intactness invariant.
            assert_eq!(
                a.index
                    .prefix_postings("name", "mar")
                    .unwrap()
                    .iter()
                    .collect::<Vec<_>>(),
                [0, 1]
            );
            assert_eq!(
                pinned.store.read().unwrap().indices["docs"]
                    .index
                    .prefix_postings_count("name", "mar"),
                1
            );
        }
        let app = AppState::open_with_data_dir(&dir).unwrap();
        assert_eq!(app.get_document("docs", "1").unwrap()["name"], "marie");
        assert_eq!(app.get_document("docs", "2").unwrap()["name"], "marion");
        let store = app.store.read().unwrap();
        let data = &store.indices["docs"];
        assert_eq!(data.index.prefix_postings_count("name", "mar"), 2);
        assert_eq!(data.index.prefix_postings_count("name", "marie"), 1);
        assert_eq!(data.index.prefix_postings_count("name", "marion"), 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn id_map_merge_rejects_a_decode_failure_without_losing_the_old_map() {
        // Lot M2 rewrite: the fold's fail-closed surface is layer
        // validation (a uid slot without its `_source` slot). The
        // corrupt layer is rejected with the previous maps retained —
        // same contract the old `densify_full` fallback test pinned.
        let mut data = InMemoryIndex::new(IndexMapping::new(), json!({}));
        data.upsert_document("old", json!({"body": "original"}));
        data.finalize_terms_for_refresh().unwrap();
        let boundary = data.dense.doc_count();
        assert_eq!(boundary, 1);
        let mut forward = std::collections::HashMap::new();
        forward.insert(
            Arc::from("ghost"),
            id_layers::IdEntry::Live { doc_id: boundary },
        );
        data.published_layers.push(Arc::new(id_layers::IdLayer {
            generation: 99,
            doc_base: boundary,
            doc_end: boundary + 1,
            forward,
            reverse: vec![Some(Arc::from("ghost"))],
            documents: vec![None],
            revisions: vec![None],
            tombstones: Vec::new(),
            live_delta: 1,
        }));
        data.terms_finalized = false;
        let epoch = data.dense_epoch;
        assert!(matches!(
            data.finalize_terms_for_refresh(),
            Err(RefreshError::IdMaps)
        ));
        assert_eq!(data.dense_epoch, epoch);
        assert_eq!(data.resolve_uid("old"), Some(0));
        assert_eq!(
            data.published_layers.len(),
            1,
            "rejected fold retains layers"
        );
        assert!(!data.terms_finalized);
        data.published_layers.clear();
        data.finalize_terms_for_refresh().unwrap();
        assert_eq!(data.term_hits("body", "original"), ["old"]);
    }

    #[test]
    fn failed_merge_blocks_refresh_snapshot_and_idle_commit() {
        let _own_files = surch_index::postings::OwnFiles::new();
        let dir = crate::test_scratch::Scratch::new("merge");
        let scratch = dir.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let app = AppState::open_with_data_dir(&dir).unwrap();
        let index = "items";
        app.create_index(index, None, json!({}), BTreeMap::new());
        app.set_postings_disk_enabled(index, true);
        app.set_flush_budget_bytes_override(index, Some(1));
        app.set_densify_budget_docs_override(index, Some(1));
        app.set_merge_fanin_override(index, 0);
        app.set_merge_max_docs_override(index, None);
        app.index_document(index, "old", json!({"body":"kept"}));
        app.refresh_index(index).unwrap();
        let manifest = dir.join("indices/i-items/MANIFEST");
        let before = std::fs::read(&manifest).unwrap();
        let hits = |app: &AppState| {
            app.documents_for_term_internal_checked(index, "body", "kept")
                .unwrap()
        };
        assert_eq!(hits(&app), [0]);

        // The base survives three append-only seals beside an empty active
        // segment. Densification drains the overlays before the merge retry.
        for id in ["a", "b", "c"] {
            app.apply_document_writes(vec![DocumentWriteOperation::Index {
                index: index.into(),
                id: id.into(),
                source: json!({"body":"pending"}),
            }]);
        }
        let path = {
            let store = app.store.read().unwrap();
            let data = &store.indices[index];
            assert!(data.generation_is_empty() && !data.index.terms_dirty());
            let (segments, _) = data
                .index
                .persist_segments(&scratch, &Default::default(), &mut 1)
                .unwrap();
            assert_eq!(segments.len(), 5);
            // Only the new, uncommitted spill file is faulted.
            scratch.join(&segments[1].postings.as_ref().unwrap().name)
        };
        std::fs::write(&path, []).unwrap();
        app.set_merge_fanin_override(index, 2);
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let result = metrics::with_local_recorder(&recorder, || app.refresh_index(index));
        assert!(matches!(
            result,
            Err(RefreshError::Merge(MergeError::Postings { .. }))
        ));
        let metrics = recorder.handle().render();
        assert!(
            metrics.contains("surch_merge_aborted_total{reason=\"postings_corrupt\"} 1"),
            "{metrics}"
        );
        assert!(app.pin_index_for_snapshot(index).is_err());
        assert!(!app.update_index_settings(index, |settings| settings["test"] = json!(true)));
        let mut previous = BTreeMap::new();
        for _ in 0..2 {
            assert!(app
                .auto_commit_idle_small_indices(&mut previous, 100)
                .is_empty());
        }
        // Lot M2: data segments only (4 sealed + trailing empty active).
        assert_eq!(app.index_segment_count(index), 4);
        assert_eq!(hits(&app), [0]);
        assert_eq!(std::fs::read(&manifest).unwrap(), before);
        drop(app);
        let reopened = AppState::open_with_data_dir(&dir).unwrap();
        assert_eq!(hits(&reopened), [0]);
        assert_eq!(reopened.count(index), 1);
        assert_eq!(std::fs::read(&manifest).unwrap(), before);
        drop(reopened);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_refused_write_releases_the_lock_and_keeps_the_disk_postings() {
        let dir = crate::test_scratch::Scratch::new("write-store-for");
        let mapping = IndexMapping::from_properties_value(&json!({
            "BIRTH": {"type": "text", "index_prefixes": {"min_chars": 4, "max_chars": 6}}
        }))
        .unwrap();
        {
            set_prefix_disk_override(Some(false));
            let app = AppState::open_with_data_dir(&dir).unwrap();
            app.create_index("big", Some(mapping), json!({}), BTreeMap::new());
            for i in 0..50 {
                app.index_document(
                    "big",
                    &format!("d{i}"),
                    json!({"BIRTH": format!("19{:02}0101", 20 + i)}),
                );
            }
            app.refresh_index("big").unwrap();
        }
        set_prefix_disk_override(Some(true));
        let app = AppState::open_with_data_dir(&dir).unwrap();
        set_prefix_disk_override(None);
        assert!(app.index_prefix_postings_on_disk("big"));
        let index_dir = dir.join("indices").join("i-big");
        let meta = std::fs::read_dir(&index_dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .find(|path| path.extension().is_some_and(|ext| ext == "meta"))
            .expect("meta file");
        let original = std::fs::read(&meta).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&meta)
            .unwrap()
            .set_len(64)
            .unwrap();

        let refused = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            drop(app.write_store_for(["big"]));
        }));
        let panic = refused.expect_err("the write is refused");
        let message = panic
            .downcast_ref::<&str>()
            .map(|text| text.to_string())
            .or_else(|| panic.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        assert!(
            message.contains("write refused"),
            "refused by write_store_for: {message}"
        );
        assert!(!app.store.is_poisoned(), "the lock is released first");
        assert!(app.index_prefix_postings_on_disk("big"), "postings kept");

        std::fs::write(&meta, &original).unwrap();
        drop(app.write_store_for(["big"]));
        assert!(
            !app.index_prefix_postings_on_disk("big"),
            "read back once readable"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

#[cfg(test)]
#[path = "state_scan_tests.rs"]
mod scan_tests;

#[cfg(test)]
pub(crate) fn crash_at(step: &str) {
    if std::env::var("SURCH_TEST_CRASH_AT").as_deref() == Ok(step) {
        std::process::exit(86);
    }
}

#[cfg(test)]
mod publication_tests {
    use super::*;
    use serde_json::json;

    thread_local! {
        static PROBE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    pub(super) fn probe(app: &AppState) {
        if PROBE.get() {
            let store = app.store.try_read().expect("publication blocked searches");
            assert!(store.indices.contains_key("old"));
            assert!(!store.indices.contains_key("new"));
        }
    }

    #[test]
    fn searches_can_read_during_publication_io() {
        let root = crate::test_scratch::Scratch::new("publication");
        let app = AppState::open_with_data_dir(&root).unwrap();
        app.create_index("old", None, json!({}), Default::default());
        PROBE.set(true);
        restore(&app);
        PROBE.set(false);
        assert!(app.index_exists("new"));
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn restore(app: &AppState) {
        app.restore_logical_index(
            "new",
            IndexMapping::default(),
            json!({}),
            BTreeMap::from([("archive".into(), json!({}))]),
            vec![("1".into(), json!({"v":1}))],
        )
        .unwrap();
    }

    fn crash_and_reopen(test: &str, step: &str, verify: impl FnOnce(&AppState)) {
        let root = crate::test_scratch::Scratch::new("publication");
        // The child stops without cleaning up after itself.
        let spill = crate::test_scratch::Scratch::new("publication-spill");
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("state::publication_tests::{test}")])
            .env("SURCH_TEST_CRASH_AT", step)
            .env("SURCH_TEST_DATA_DIR", root.as_path())
            .env("TMPDIR", spill.as_path())
            .status()
            .unwrap();
        assert_eq!(status.code(), Some(86), "{step}");
        let app = AppState::open_with_data_dir(&root).unwrap();
        assert!(!root.join("PENDING").exists());
        assert!(!std::fs::read_dir(root.join("tmp")).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("restore-")));
        verify(&app);
        drop(app);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn scroll_delete_crash() {
        if let Some(root) = std::env::var_os("SURCH_TEST_DATA_DIR") {
            let app = AppState::open_with_data_dir(std::path::Path::new(&root)).unwrap();
            app.index_document("docs", "gone", json!({"name":"gone"}));
            app.index_document("docs", "kept", json!({"name":"old"}));
            app.refresh_index("docs").unwrap();
            let pin = app.scroll_snapshot(&["docs".into()]).unwrap();
            let results = app.apply_document_writes(vec![
                DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: "kept".into(),
                    source: json!({"name":"changed"}),
                },
                DocumentWriteOperation::Delete {
                    index: "docs".into(),
                    id: "gone".into(),
                },
            ]);
            for (result, seq_no) in results.iter().zip([2, 3]) {
                let DocumentWriteResult::Applied { revision, .. } = result else {
                    panic!("{result:?}")
                };
                assert_eq!(*revision, DocumentRevision { seq_no, version: 2 });
            }
            app.refresh_index("docs").unwrap();
            assert_eq!(pin.documents_for_term("docs", "name", "gone"), ["gone"]);
            let next = app.scroll_snapshot(&["docs".into()]).unwrap();
            app.index_document("docs", "fresh", json!({"name":"fresh"}));
            app.refresh_index("docs").unwrap();
            assert!(!app.store.read().unwrap().indices["docs"]
                .dense
                .frozen
                .is_empty());
            drop((pin, next));
            app.index_document("docs", "tail", json!({"name":"tail"}));
            app.refresh_index("docs").unwrap();
            assert!(app.store.read().unwrap().indices["docs"]
                .dense
                .frozen
                .is_empty());
            let _pin = app.scroll_snapshot(&["docs".into()]).unwrap();
            app.index_document("docs", "uncommitted", json!({"name":"lost"}));
            crash_at("scroll-pending");
            unreachable!();
        }
        crash_and_reopen("scroll_delete_crash", "scroll-pending", |app| {
            assert_eq!(app.count("docs"), 3);
            assert!(app.get_document("docs", "gone").is_none());
            assert!(app.documents_for_term("docs", "name", "gone").is_empty());
            assert!(app.get_document("docs", "uncommitted").is_none());
            assert_eq!(
                app.get_document_with_revision("docs", "kept").unwrap().1,
                DocumentRevision {
                    seq_no: 2,
                    version: 2
                }
            );
            assert_eq!(app.documents_for_term("docs", "name", "fresh"), ["fresh"]);
        });
    }

    /// A reader that finds an unpublished overwrite (it published, then the
    /// write landed before its read guard) must not trust the published term
    /// frequencies: they still count the superseded document, although both
    /// live counts are equal.
    #[test]
    fn unpublished_overwrite_disables_the_doc_value_frequencies() {
        let app = AppState::default();
        app.index_document("docs", "a", json!({"city": "paris"}));
        app.index_document("docs", "b", json!({"city": "lyon"}));
        app.refresh_index("docs").unwrap();
        let covers = |app: &AppState| {
            let store = app.store.read().unwrap();
            let data = &store.indices["docs"];
            let counts_agree = data.index.live_doc_count() == data.live_count as usize;
            let reader = IndexReader {
                index: "docs",
                data,
                bounded_search: app.bounded_search,
            };
            (counts_agree, reader.index_covers_live_documents())
        };
        assert_eq!(covers(&app), (true, true));
        app.apply_document_writes(vec![DocumentWriteOperation::Index {
            index: "docs".into(),
            id: "a".into(),
            source: json!({"city": "lille"}),
        }]);
        assert!(!app.store.read().unwrap().indices["docs"].generation_is_empty());
        assert_eq!(covers(&app), (true, false));
    }

    /// Publishes triggered by reads add to the last id layer and prefix layer,
    /// unless a scroll reads them; answers are those of one layer each.
    #[test]
    fn read_triggered_publishes_share_one_layer() {
        let app = AppState::default();
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "name",
            FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(
                surch_index::mapping::FieldPrefixes {
                    min_chars: 2,
                    max_chars: 5,
                },
            )),
        );
        app.set_mapping("docs", mapping);
        let layers = || {
            let store = app.store.read().unwrap();
            let data = &store.indices["docs"];
            let prefixes = data.index.prefix_postings_count("name", "mar");
            (
                data.published_layers.len(),
                data.index.prefix_layer_count(),
                prefixes,
            )
        };
        let publish = |id: &str, name: &str| {
            app.index_document("docs", id, json!({"name": name}));
            app.ensure_terms_ready("docs");
        };
        for n in 0..10 {
            publish(&n.to_string(), "marie");
        }
        publish("3", "paul");
        app.delete_document("docs", "4");
        app.ensure_terms_ready("docs");
        assert_eq!(layers(), (1, 1, 8));
        assert!(app.get_document("docs", "4").is_none());
        assert_eq!(app.get_document("docs", "3").unwrap()["name"], "paul");
        assert_eq!(app.count("docs"), 9);

        let pin = app.scroll_snapshot(&["docs".into()]).unwrap();
        publish("10", "marthe");
        publish("5", "luc");
        assert_eq!(layers(), (2, 2, 8));
        assert_eq!(pin.document_count("docs"), 9);
        assert_eq!(pin.get_document("docs", "5").unwrap()["name"], "marie");

        let revision = |id: &str| app.get_document_with_revision("docs", id).unwrap().1;
        let before = revision("5");
        app.refresh_index("docs").unwrap();
        assert_eq!(layers().0, 0);
        assert_eq!(revision("5"), before);
        publish("4", "marc");
        assert_eq!(revision("4").version, 3, "goes on from the delete");
    }

    /// The request validation asks for a field's values before the search
    /// publishes: a field whose first values are pending has values.
    #[test]
    fn field_has_values_sees_the_pending_generation() {
        let app = AppState::default();
        app.index_document("docs", "a", json!({"name": "dupont"}));
        app.refresh_index("docs").unwrap();
        app.apply_document_writes(vec![DocumentWriteOperation::Index {
            index: "docs".into(),
            id: "b".into(),
            source: json!({"city": "lille"}),
        }]);
        assert!(app.index_field_has_values("docs", "city"));
        assert!(!app.index_field_has_values("docs", "other"));
    }

    /// Refreshing the gauges reads the pending generation without publishing
    /// it.
    #[test]
    fn gauge_snapshot_does_not_publish_the_pending_generation() {
        let app = AppState::default();
        app.index_document("docs", "a", json!({"name": "dupont"}));
        refresh_memory_gauges(&app, "docs");
        let snapshot = app.index_gauge_snapshot("docs").unwrap();
        assert_eq!(snapshot.doc_count, 1);
        assert!(snapshot.usage.postings_builder_bytes > 0);
        assert!(!app.store.read().unwrap().indices["docs"].generation_is_empty());
        assert_eq!(app.documents_for_term("docs", "name", "dupont"), ["a"]);
        let snapshot = app.index_gauge_snapshot("docs").unwrap();
        assert_eq!(snapshot.usage.postings_builder_bytes, 0);
        assert!(app.index_gauge_snapshot("missing").is_none());
    }

    /// T-crash (M2, `.design-review.md` §5): a crash with an unpublished
    /// generation — even one a search already published in RAM — loses
    /// exactly the uncommitted operations; the reopened state is the
    /// last MANIFEST commit with its sequence counter intact. The
    /// `m2-committed` cut (refresh persisted the generation) survives.
    #[test]
    fn m2_generation_crash() {
        if let Some(root) = std::env::var_os("SURCH_TEST_DATA_DIR") {
            let step = std::env::var("SURCH_TEST_CRASH_AT").unwrap_or_default();
            let app = AppState::open_with_data_dir(std::path::Path::new(&root)).unwrap();
            app.create_index("docs", None, json!({}), BTreeMap::new());
            app.apply_document_writes(vec![
                DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: "a".into(),
                    source: json!({"body": "alpha original"}),
                },
                DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: "b".into(),
                    source: json!({"body": "bravo"}),
                },
            ]);
            app.refresh_index("docs").unwrap();
            let results = app.apply_document_writes(vec![
                DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: "a".into(),
                    source: json!({"body": "alpha changed"}),
                },
                DocumentWriteOperation::Delete {
                    index: "docs".into(),
                    id: "b".into(),
                },
                DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: "d".into(),
                    source: json!({"body": "delta"}),
                },
            ]);
            for (result, (seq_no, version)) in results.iter().zip([(2, 2), (3, 2), (4, 1)]) {
                let DocumentWriteResult::Applied { revision, .. } = result else {
                    panic!("{result:?}");
                };
                assert_eq!(*revision, DocumentRevision { seq_no, version });
            }
            // A search publishes the generation in RAM (no persist).
            assert_eq!(app.documents_for_term("docs", "body", "changed"), ["a"]);
            if step == "m2-committed" {
                app.apply_document_writes(vec![DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id: "e".into(),
                    source: json!({"body": "echo"}),
                }]);
                app.refresh_index("docs").unwrap();
                crash_at("m2-committed");
                unreachable!();
            }
            app.apply_document_writes(vec![DocumentWriteOperation::Index {
                index: "docs".into(),
                id: "e".into(),
                source: json!({"body": "echo"}),
            }]);
            crash_at("m2-unpublished");
            unreachable!();
        }
        crash_and_reopen("m2_generation_crash", "m2-unpublished", |app| {
            assert_eq!(app.count("docs"), 2);
            assert_eq!(
                app.get_document_with_revision("docs", "a"),
                Some((
                    json!({"body": "alpha original"}),
                    DocumentRevision {
                        seq_no: 0,
                        version: 1
                    }
                ))
            );
            assert_eq!(
                app.get_document_with_revision("docs", "b"),
                Some((
                    json!({"body": "bravo"}),
                    DocumentRevision {
                        seq_no: 1,
                        version: 1
                    }
                ))
            );
            assert!(app.get_document("docs", "d").is_none());
            assert!(app.get_document("docs", "e").is_none());
            // The committed sequence counter survived: the next write
            // continues at seq_no 2 (no replay divergence leaked).
            app.index_document("docs", "a", json!({"body": "alpha again"}));
            assert_eq!(
                app.get_document_with_revision("docs", "a").unwrap().1,
                DocumentRevision {
                    seq_no: 2,
                    version: 2
                }
            );
        });
        crash_and_reopen("m2_generation_crash", "m2-committed", |app| {
            assert_eq!(app.count("docs"), 3);
            assert_eq!(
                app.get_document_with_revision("docs", "a"),
                Some((
                    json!({"body": "alpha changed"}),
                    DocumentRevision {
                        seq_no: 2,
                        version: 2
                    }
                ))
            );
            assert!(app.get_document("docs", "b").is_none());
            assert_eq!(
                app.get_document_with_revision("docs", "e"),
                Some((
                    json!({"body": "echo"}),
                    DocumentRevision {
                        seq_no: 5,
                        version: 1
                    }
                ))
            );
            app.index_document("docs", "a", json!({"body": "alpha third"}));
            assert_eq!(
                app.get_document_with_revision("docs", "a").unwrap().1,
                DocumentRevision {
                    seq_no: 6,
                    version: 3
                }
            );
        });
    }

    #[test]
    fn remove_index_crash() {
        if let Some(root) = std::env::var_os("SURCH_TEST_DATA_DIR") {
            let app = AppState::open_with_data_dir(std::path::Path::new(&root)).unwrap();
            for name in ["old", "older", "next"] {
                app.create_index(name, None, json!({}), BTreeMap::new());
            }
            app.apply_alias_actions(&[
                AliasActionOp::RemoveIndex {
                    index: "old".into(),
                },
                AliasActionOp::RemoveIndex {
                    index: "older".into(),
                },
                AliasActionOp::Add {
                    index: "next".into(),
                    alias: "live".into(),
                    definition: json!({}),
                },
            ])
            .unwrap();
            panic!("missed fault");
        }
        for step in ["delete-committed", "delete-intent", "graveyard"] {
            crash_and_reopen("remove_index_crash", step, |app| {
                let committed = step != "delete-intent";
                assert_eq!(app.alias_exists("live"), committed, "{step}");
                for name in ["old", "older"] {
                    assert_eq!(app.index_exists(name), !committed, "{step}");
                }
                if committed {
                    app.create_index("old", None, json!({}), BTreeMap::new());
                }
            });
        }
    }

    #[test]
    fn restore_crash() {
        if let Some(root) = std::env::var_os("SURCH_TEST_DATA_DIR") {
            let app = AppState::open_with_data_dir(std::path::Path::new(&root)).unwrap();
            app.create_index(
                "old",
                None,
                json!({}),
                BTreeMap::from([("live".into(), json!({}))]),
            );
            restore(&app);
            panic!("missed fault");
        }
        for step in [
            "staged",
            "intent",
            "renamed",
            "synced",
            "opened",
            "committed",
            "published",
        ] {
            crash_and_reopen("restore_crash", step, |app| {
                assert_eq!(app.indices_for_alias("live"), ["old"]);
                let committed = matches!(step, "committed" | "published");
                assert_eq!(app.index_exists("new"), committed, "{step}");
                assert_eq!(app.alias_exists("archive"), committed, "{step}");
                if !committed {
                    restore(app);
                }
                assert_eq!(app.indices_for_alias("archive"), ["new"]);
                assert_eq!(app.document_count("new"), 1);
            });
        }
    }

    /// T-diff (M2, `.design-review.md` §5 invariant): the published
    /// state after each publish equals the serial engine after the
    /// same op prefix, at the same cuts. Side A sequences into
    /// generations and publishes only on read (`ensure_terms_ready`);
    /// side B finalizes (publish + densify) after every op — the
    /// Lot-C serial materialize-everywhere shape. Per-op write results
    /// (revisions), realtime GETs, counts, and published term hits
    /// must agree at every cut, including delete→recreate version
    /// continuation inside one unpublished generation.
    #[test]
    fn t_diff_serial_published_state_matches_serial_engine() {
        let mut rng: u64 = 0x7D1F_5EED_0003;
        let mut next_rand = move || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        let key_space = 24usize;
        let terms = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];
        let mut script: Vec<DocumentWriteOperation> = Vec::new();
        for step in 0..400usize {
            let id = format!("k{}", next_rand() as usize % key_space);
            let body = format!(
                "{} {} {}",
                terms[next_rand() as usize % terms.len()],
                terms[next_rand() as usize % terms.len()],
                step
            );
            let op = match next_rand() % 100 {
                0..=54 => DocumentWriteOperation::Index {
                    index: "docs".into(),
                    id,
                    source: json!({ "body": body }),
                },
                55..=69 => DocumentWriteOperation::Create {
                    index: "docs".into(),
                    id,
                    source: json!({ "body": body }),
                },
                70..=84 => DocumentWriteOperation::Delete {
                    index: "docs".into(),
                    id,
                },
                _ => DocumentWriteOperation::Update {
                    index: "docs".into(),
                    id,
                    change: DocumentUpdate {
                        doc: json!({ "body": body }).as_object().unwrap().clone(),
                        upsert: None,
                        doc_as_upsert: false,
                        detect_noop: true,
                    },
                },
            };
            script.push(op);
        }

        let gen = AppState::default();
        let serial = AppState::default();
        for app in [&gen, &serial] {
            app.create_index("docs", None, json!({}), BTreeMap::new());
        }
        for (step, op) in script.iter().enumerate() {
            let result_gen = gen.apply_document_writes(vec![op.clone()]);
            let result_serial = serial.apply_document_writes(vec![op.clone()]);
            assert_eq!(
                result_gen, result_serial,
                "step {step}: write result diverged"
            );
            serial.refresh_index("docs").unwrap();

            assert_eq!(
                gen.count("docs"),
                serial.count("docs"),
                "step {step}: count"
            );
            for k in 0..key_space {
                let id = format!("k{k}");
                assert_eq!(
                    gen.get_document_with_revision("docs", &id),
                    serial.get_document_with_revision("docs", &id),
                    "step {step}: realtime get {id}"
                );
            }
            // Published cut: A's search-triggered publish must expose
            // exactly B's finalized state.
            gen.ensure_terms_ready("docs");
            for term in terms {
                assert_eq!(
                    gen.documents_for_term("docs", "body", term),
                    serial.documents_for_term("docs", "body", term),
                    "step {step}: term hits {term}"
                );
            }
        }
        assert_eq!(
            gen.documents("docs"),
            serial.documents("docs"),
            "final documents listing diverged"
        );
    }

    #[test]
    fn densify_upsert_matches_densify_full_oracle_and_disk_reopen() {
        let mut rng: u64 = 0xD3A5_1F70_9042_0001;
        let mut next_rand = || {
            rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = rng;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };

        let mut upsert_idx = InMemoryIndex::new(IndexMapping::default(), json!({}));
        let mut oracle_idx = InMemoryIndex::new(IndexMapping::default(), json!({}));
        let key_space = 48usize;

        for step in 0..1_200usize {
            let id = format!("k{}", next_rand() as usize % key_space);
            let op = next_rand() % 100;
            if op < 70 {
                let doc = json!({ "v": step as u64, "k": id });
                let e1 = upsert_idx.resolve_uid(&id);
                let e2 = oracle_idx.resolve_uid(&id);
                assert_eq!(e1, e2, "step {step} resolve_uid mismatch before upsert");
                upsert_idx.upsert_document_deferred(&id, &doc, e1);
                oracle_idx.upsert_document_deferred(&id, &doc, e2);
            } else {
                let e1 = upsert_idx.resolve_uid(&id);
                let e2 = oracle_idx.resolve_uid(&id);
                assert_eq!(e1, e2, "step {step} resolve_uid mismatch before delete");
                if let Some(d) = e1 {
                    upsert_idx.delete_document_deferred(&id, d);
                    oracle_idx.delete_document_deferred(&id, d);
                }
            }

            if step % 23 == 0 {
                // Lot M2: the upsert side publishes + folds
                // incrementally; the oracle side stays one unpublished
                // generation until the one-shot finalize at the end.
                // Realtime lookups must agree at every cut regardless
                // of fold timing (exact dense-shape equality is
                // asserted after both sides finalize, below).
                upsert_idx
                    .finalize_terms_for_refresh()
                    .expect("finalize upsert");
                assert_eq!(upsert_idx.live_count, oracle_idx.live_count);
                assert_eq!(upsert_idx.next_doc_id, oracle_idx.next_doc_id);

                // Compare every uid lookup and every doc_id accessor.
                for k in 0..key_space {
                    let id = format!("k{k}");
                    assert_eq!(
                        upsert_idx.resolve_uid(&id),
                        oracle_idx.resolve_uid(&id),
                        "step {step} resolve_uid({id})"
                    );
                }
                for d in 0..upsert_idx.next_doc_id {
                    assert_eq!(
                        upsert_idx.realtime_uid_for_doc_id(d).as_deref(),
                        oracle_idx.realtime_uid_for_doc_id(d).as_deref(),
                        "step {step} uid_for_doc_id({d})"
                    );
                    assert_eq!(
                        upsert_idx.realtime_is_live_document(d),
                        oracle_idx.realtime_is_live_document(d),
                        "step {step} is_live_document({d})"
                    );
                    let blob_key = |b: Option<SourceBlob>| {
                        b.map(|blob| match blob {
                            SourceBlob::OnDisk {
                                offset,
                                length,
                                codec,
                            } => (offset, length, codec),
                            SourceBlob::Compressed(_) => unreachable!(),
                        })
                    };
                    assert_eq!(
                        blob_key(upsert_idx.realtime_blob_for_doc_id(d)),
                        blob_key(oracle_idx.realtime_blob_for_doc_id(d)),
                        "step {step} blob_for_doc_id({d})"
                    );
                }
            }
        }

        // Persist the upsert-densified id maps (with stale CSR spans and zeroed slots)
        // and verify disk-backed IdMapRegions decode + accessors + to_heap()!
        let ids_dir = crate::test_scratch::Scratch::new("idmap-upsert");
        let ids_path = ids_dir.join("upsert.ids");
        oracle_idx
            .finalize_terms_for_refresh()
            .expect("oracle finalize");
        upsert_idx
            .finalize_terms_for_refresh()
            .expect("final densify upsert");
        let forward = |index: &InMemoryIndex| {
            assert_eq!(index.dense.forward.count(), 1);
            let single = index.dense.forward.single().unwrap();
            single.map(|tier| tier.as_bytes().to_vec())
        };
        assert_eq!(
            forward(&upsert_idx),
            forward(&oracle_idx),
            "forward FST bytes differ after one-shot fold"
        );
        assert_eq!(
            upsert_idx.dense.doc_count(),
            oracle_idx.dense.doc_count(),
            "dense doc_count differs after one-shot fold"
        );
        let mut writer = FramedWriter::create(&ids_path, IDMAP_KIND, 1).expect("create ids file");
        upsert_idx
            .encode_id_maps(&mut writer)
            .expect("encode id maps");
        writer.finish().expect("finish ids file");

        let mut reader = FramedReader::open(&ids_path, IDMAP_KIND, 1).expect("open ids file");
        let decoded =
            decode_id_maps_on_disk(&mut reader, &ids_path, upsert_idx.next_doc_id, &|_| true)
                .expect("decode_id_maps_on_disk");
        assert!(decoded.shape_ok && decoded.slots_ok);
        for d in 0..upsert_idx.next_doc_id {
            assert_eq!(
                decoded.maps.uid(d).as_deref(),
                upsert_idx.dense.uid(d).as_deref(),
                "disk uid({d})"
            );
            assert_eq!(
                decoded.maps.has_uid(d),
                upsert_idx.dense.has_uid(d),
                "disk has_uid({d})"
            );
            assert_eq!(
                decoded.maps.has_blob(d),
                upsert_idx.dense.has_blob(d),
                "disk has_blob({d})"
            );
            let blob_key = |b: Option<SourceBlob>| {
                b.map(|blob| match blob {
                    SourceBlob::OnDisk {
                        offset,
                        length,
                        codec,
                    } => (offset, length, codec),
                    SourceBlob::Compressed(_) => unreachable!(),
                })
            };
            assert_eq!(
                blob_key(decoded.maps.blob(d)),
                blob_key(upsert_idx.dense.blob(d)),
                "disk blob({d})"
            );
        }
        // `to_heap()` must accept stale CSR spans paired with zeroed slots.
        let disk = decoded.maps.disk.as_ref().expect("disk regions");
        let (_, _, _, heap_docs) = disk.to_heap().expect("to_heap with stale CSR spans");
        assert_eq!(heap_docs.len(), upsert_idx.next_doc_id as usize);
    }

    #[test]
    fn bulk_lot_c_mapping_change_hook_forces_fallback_and_reanalyzes() {
        let mut initial = IndexMapping::new();
        initial.set_field_mapping("name", FieldMapping::new(FieldType::Keyword, None));
        let mut state = AppState::default();
        state.create_index(
            "hook-idx",
            Some(initial),
            serde_json::json!({}),
            BTreeMap::new(),
        );

        // Install a test hook that fires strictly between off-lock prepare
        // and write-lock commit, changing `name` from keyword to text.
        let hook_state = state.clone();
        let fired = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let fired_clone = Arc::clone(&fired);
        state.before_bulk_commit = Some(Arc::new(move || {
            fired_clone.store(true, std::sync::atomic::Ordering::SeqCst);
            let mut updated = IndexMapping::new();
            updated.set_field_mapping(
                "name",
                FieldMapping::new(FieldType::Text, Some(AnalyzerName::Standard)),
            );
            hook_state.set_mapping("hook-idx", updated);
        }));

        let fallbacks_before = BULK_IN_LOCK_FALLBACKS.with(|c| c.get());
        let results = state.apply_document_writes(vec![
            DocumentWriteOperation::Index {
                index: "hook-idx".to_owned(),
                id: "1".to_owned(),
                source: serde_json::json!({ "name": "Jean Dupont" }),
            },
            DocumentWriteOperation::Index {
                index: "hook-idx".to_owned(),
                id: "2".to_owned(),
                source: serde_json::json!({ "name": "Marie Curie" }),
            },
        ]);
        assert!(fired.load(std::sync::atomic::Ordering::SeqCst));
        assert_eq!(results.len(), 2);
        let fallbacks_after = BULK_IN_LOCK_FALLBACKS.with(|c| c.get());
        assert_eq!(
            fallbacks_after,
            fallbacks_before + 1,
            "mapping Arc change between prepare and commit must trigger in-lock fallback"
        );

        // Must be analyzed under the NEW text mapping (tokenized lowercase),
        // not the stale keyword snapshot ("Jean Dupont").
        state.ensure_terms_ready("hook-idx");
        let hits = state
            .store
            .read()
            .unwrap()
            .indices
            .get("hook-idx")
            .unwrap()
            .term_hits("name", "dupont");
        assert_eq!(hits, vec!["1".to_owned()]);
    }

    #[test]
    fn bulk_lot_c_paths_dispatch_expected_fast_and_fallback_routes() {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("name", FieldMapping::new(FieldType::Text, None));
        let state = AppState::default();
        state.create_index(
            "route-idx",
            Some(mapping),
            serde_json::json!({}),
            BTreeMap::new(),
        );

        let fast0 = BULK_PARALLEL_PREPARE_COMMITS.with(|c| c.get());
        let fb0 = BULK_IN_LOCK_FALLBACKS.with(|c| c.get());

        // Known fields -> parallel prepare fast path.
        let _ = state.apply_document_writes(vec![
            DocumentWriteOperation::Index {
                index: "route-idx".to_owned(),
                id: "1".to_owned(),
                source: serde_json::json!({ "name": "alpha" }),
            },
            DocumentWriteOperation::Create {
                index: "route-idx".to_owned(),
                id: "2".to_owned(),
                source: serde_json::json!({ "name": "beta" }),
            },
        ]);
        assert_eq!(
            BULK_PARALLEL_PREPARE_COMMITS.with(|c| c.get()),
            fast0 + 1,
            "known-field batch must use parallel prepare path"
        );
        assert_eq!(BULK_IN_LOCK_FALLBACKS.with(|c| c.get()), fb0);

        // Unknown field -> whole-batch in-lock fallback.
        let _ = state.apply_document_writes(vec![
            DocumentWriteOperation::Index {
                index: "route-idx".to_owned(),
                id: "3".to_owned(),
                source: serde_json::json!({ "name": "gamma" }),
            },
            DocumentWriteOperation::Index {
                index: "route-idx".to_owned(),
                id: "4".to_owned(),
                source: serde_json::json!({ "name": "delta", "extra": 42 }),
            },
        ]);
        assert_eq!(
            BULK_IN_LOCK_FALLBACKS.with(|c| c.get()),
            fb0 + 1,
            "unknown field must trigger in-lock fallback"
        );

        // `_update` -> prepared as the others, on the document it found.
        let _ = state.apply_document_writes(vec![DocumentWriteOperation::Update {
            index: "route-idx".to_owned(),
            id: "1".to_owned(),
            change: DocumentUpdate {
                doc: serde_json::json!({ "name": "alpha updated" })
                    .as_object()
                    .unwrap()
                    .clone(),
                upsert: None,
                doc_as_upsert: false,
                detect_noop: false,
            },
        }]);
        assert_eq!(
            BULK_PARALLEL_PREPARE_COMMITS.with(|c| c.get()),
            fast0 + 2,
            "_update batch must use parallel prepare path"
        );
        assert_eq!(BULK_IN_LOCK_FALLBACKS.with(|c| c.get()), fb0 + 1);

        assert_eq!(state.count("route-idx"), 4);
    }

    #[test]
    fn bulk_lot_c_merge_preanalyzed_error_mid_batch_falls_back_for_remaining_docs() {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "title",
            FieldMapping::new(FieldType::Text, Some(AnalyzerName::Standard)),
        );
        mapping.set_field_mapping("tag", FieldMapping::new(FieldType::Keyword, None));
        let state = AppState::default();
        state.create_index(
            "merge-err-idx",
            Some(mapping),
            serde_json::json!({}),
            BTreeMap::new(),
        );

        let fast0 = BULK_PARALLEL_PREPARE_COMMITS.with(|c| c.get());
        FAIL_MERGE_PREANALYZED_AT_DOC_ID.with(|c| c.set(Some(2)));

        let ops = (0..5)
            .map(|i| DocumentWriteOperation::Index {
                index: "merge-err-idx".to_owned(),
                id: format!("d{i}"),
                source: serde_json::json!({
                    "title": format!("tok{i}"),
                    "tag": format!("k{i}"),
                }),
            })
            .collect();
        let results = state.apply_document_writes(ops);

        assert_eq!(
            BULK_PARALLEL_PREPARE_COMMITS.with(|c| c.get()),
            fast0 + 1,
            "batch must enter the parallel prepare path"
        );
        assert_eq!(
            FAIL_MERGE_PREANALYZED_AT_DOC_ID.with(|c| c.get()),
            None,
            "mid-batch merge error hook must have fired"
        );
        assert_eq!(results.len(), 5);
        for (i, res) in results.iter().enumerate() {
            assert!(
                matches!(
                    res,
                    DocumentWriteResult::Applied {
                        id,
                        outcome: DocumentWriteOutcome::Created,
                        ..
                    } if id == &format!("d{i}")
                ),
                "unexpected result for doc {i}: {res:?}"
            );
        }
        assert_eq!(state.count("merge-err-idx"), 5);

        state.ensure_terms_ready("merge-err-idx");
        let store = state.store.read().unwrap();
        let data = store.indices.get("merge-err-idx").unwrap();
        for i in 0..5 {
            assert_eq!(
                data.term_hits("title", &format!("tok{i}")),
                vec![format!("d{i}")],
                "doc d{i} must be searchable by title after mid-batch fallback"
            );
            assert_eq!(
                data.term_hits("tag", &format!("k{i}")),
                vec![format!("d{i}")],
                "doc d{i} must be searchable by tag after mid-batch fallback"
            );
        }
    }

    /// A batch with a refused document leaves the sub-field column an accepted
    /// batch does: values interned in doc-id order, the refused document's own
    /// new value included.
    #[test]
    fn a_retried_document_keeps_the_sub_field_dictionary_order() {
        let column = |fail_at: Option<u32>| {
            let mut mapping = IndexMapping::new();
            mapping.set_field_mapping(
                "name",
                FieldMapping::new(FieldType::Text, None).with_subfields(BTreeMap::from([(
                    "raw".to_owned(),
                    FieldMapping::new(FieldType::Keyword, None),
                )])),
            );
            let state = AppState::default();
            state.create_index("docs", Some(mapping), json!({}), BTreeMap::new());
            FAIL_MERGE_PREANALYZED_AT_DOC_ID.with(|cell| cell.set(fail_at));
            let write = |i: u32| DocumentWriteOperation::Index {
                index: "docs".into(),
                id: format!("d{}", i % 6),
                source: json!({"name": format!("name {i}")}),
            };
            // The last two operations overwrite the first two.
            state.apply_document_writes((0..8).map(write).collect());
            assert_eq!(
                FAIL_MERGE_PREANALYZED_AT_DOC_ID.with(|cell| cell.get()),
                None
            );
            state.ensure_terms_ready("docs");
            let store = state.store.read().unwrap();
            let mut column = Vec::new();
            let walked = store.indices["docs"].index.for_each_subfield_column(
                "name.raw",
                |_, _| true,
                |doc_base, values| {
                    let dict: Vec<String> = values.dict().iter().map(|v| v.to_string()).collect();
                    column.push((doc_base, dict, values.codes().to_vec()));
                    Ok::<(), SubfieldColumnReadError>(())
                },
            );
            walked.expect("a resident column reads");
            column
        };
        let accepted = column(None);
        assert_eq!(accepted.len(), 1);
        assert_eq!(accepted[0].1.len(), 6);
        assert_eq!(column(Some(3)), accepted);
    }

    #[test]
    fn bulk_lot_c_value_kinds_parity_on_intra_batch_kind_change() {
        fn make_mapping() -> IndexMapping {
            let mut mapping = IndexMapping::new();
            mapping.set_field_mapping(
                "title",
                FieldMapping::new(FieldType::Text, Some(AnalyzerName::Standard)),
            );
            mapping.set_field_mapping("tag", FieldMapping::new(FieldType::Keyword, None));
            mapping
        }

        let make_overwrite_batch = |index: &str| {
            vec![
                DocumentWriteOperation::Index {
                    index: index.to_owned(),
                    id: "same".to_owned(),
                    source: serde_json::json!({ "title": "first", "tag": "alpha" }),
                },
                DocumentWriteOperation::Index {
                    index: index.to_owned(),
                    id: "same".to_owned(),
                    source: serde_json::json!({ "title": "second", "tag": 42 }),
                },
            ]
        };

        let prep_state = AppState::default();
        prep_state.create_index(
            "vk-prep",
            Some(make_mapping()),
            serde_json::json!({}),
            BTreeMap::new(),
        );
        let fast0 = BULK_PARALLEL_PREPARE_COMMITS.with(|c| c.get());
        let _ = prep_state.apply_document_writes(make_overwrite_batch("vk-prep"));
        assert_eq!(
            BULK_PARALLEL_PREPARE_COMMITS.with(|c| c.get()),
            fast0 + 1,
            "prepared state must take the fast path"
        );

        let mut fb_state = AppState::default();
        fb_state.create_index(
            "vk-fb",
            Some(make_mapping()),
            serde_json::json!({}),
            BTreeMap::new(),
        );
        let hook_state = fb_state.clone();
        fb_state.before_bulk_commit = Some(Arc::new(move || {
            // Swap in an identical mapping Arc so `Arc::ptr_eq` fails and the
            // exact same batch runs through `apply_document_write_batch_in_lock`.
            hook_state.set_mapping("vk-fb", make_mapping());
        }));
        let fb0 = BULK_IN_LOCK_FALLBACKS.with(|c| c.get());
        let _ = fb_state.apply_document_writes(make_overwrite_batch("vk-fb"));
        assert_eq!(
            BULK_IN_LOCK_FALLBACKS.with(|c| c.get()),
            fb0 + 1,
            "fallback state must take the in-lock fallback path"
        );

        // Lot M3: the kinds of a batch join the view when it is published.
        prep_state.ensure_terms_ready("vk-prep");
        fb_state.ensure_terms_ready("vk-fb");
        let prep_store = prep_state.store.read().unwrap();
        let prep_vk = &prep_store.indices.get("vk-prep").unwrap().value_kinds;
        let fb_store = fb_state.store.read().unwrap();
        let fb_vk = &fb_store.indices.get("vk-fb").unwrap().value_kinds;
        assert_eq!(prep_vk.is_unknown(), fb_vk.is_unknown());
        assert_eq!(prep_vk.by_field(), fb_vk.by_field());
        assert_eq!(prep_vk.kind("tag"), None);
        assert_eq!(fb_vk.kind("tag"), None);
        drop(prep_store);
        drop(fb_store);

        // Also verify parity when an intra-batch write is deleted before commit
        // (all docs superseded, leaving nothing to append).
        let make_delete_batch = |index: &str| {
            vec![
                DocumentWriteOperation::Index {
                    index: index.to_owned(),
                    id: "ephemeral".to_owned(),
                    source: serde_json::json!({ "title": "gone", "tag": "temp" }),
                },
                DocumentWriteOperation::Delete {
                    index: index.to_owned(),
                    id: "ephemeral".to_owned(),
                },
            ]
        };
        let prep_del = AppState::default();
        prep_del.create_index(
            "vk-del-prep",
            Some(make_mapping()),
            serde_json::json!({}),
            BTreeMap::new(),
        );
        let _ = prep_del.apply_document_writes(make_delete_batch("vk-del-prep"));

        let mut fb_del = AppState::default();
        fb_del.create_index(
            "vk-del-fb",
            Some(make_mapping()),
            serde_json::json!({}),
            BTreeMap::new(),
        );
        let hook_del = fb_del.clone();
        fb_del.before_bulk_commit = Some(Arc::new(move || {
            hook_del.set_mapping("vk-del-fb", make_mapping());
        }));
        let _ = fb_del.apply_document_writes(make_delete_batch("vk-del-fb"));

        prep_del.ensure_terms_ready("vk-del-prep");
        fb_del.ensure_terms_ready("vk-del-fb");
        let prep_del_store = prep_del.store.read().unwrap();
        let fb_del_store = fb_del.store.read().unwrap();
        assert_eq!(
            prep_del_store
                .indices
                .get("vk-del-prep")
                .unwrap()
                .value_kinds
                .by_field(),
            fb_del_store
                .indices
                .get("vk-del-fb")
                .unwrap()
                .value_kinds
                .by_field(),
        );
    }
}
