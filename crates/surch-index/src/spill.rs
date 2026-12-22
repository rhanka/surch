//! Where the bytes of a sealed segment live: its postings and its sub-field
//! columns.
//!
//! A segment is written once, append only, then read at given offsets until it
//! is dropped. Its bytes are in one of three places:
//!
//! - a file of its own, once they are more than [`SMALL_BYTES`];
//! - a file shared with the small segments of every index. A server may hold
//!   thousands of small indices, and each open file counts against the limit of
//!   the process;
//! - the heap: while they are few and the segment is being written, and when
//!   the disk refuses them (no file descriptor left, no space). What a seal
//!   writes exists nowhere else, so it must not depend on the disk.
//!
//! Positional reads and writes only: no `mmap`, no `unsafe`.

use std::io::{Error, ErrorKind, Result};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Up to this size a segment has no file of its own.
const SMALL_BYTES: usize = 256 << 10;

/// Directory for new spill tempfiles: the configured one, else `TMPDIR`.
pub(crate) fn temp_path(kind: &str) -> PathBuf {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::UNIX_EPOCH
        .elapsed()
        .map_or(0, |since| since.as_nanos());
    let name = format!("surch-{kind}-{}-{seq}-{nanos}.dat", std::process::id());
    crate::postings::spill_dir().join(name)
}

/// What to do with bytes the disk refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Refused {
    /// Keep the whole segment in the heap.
    Keep,
    /// Fail the append.
    Fail,
}

/// See the module documentation.
#[derive(Debug)]
pub(crate) struct SpillFile {
    place: Place,
    len: u64,
    /// Names the files of its own.
    kind: &'static str,
    refused: Refused,
    #[cfg(test)]
    checked_reads: std::sync::atomic::AtomicU64,
    #[cfg(test)]
    last_checked_read_len: std::sync::atomic::AtomicU64,
    /// Bytes a test left in the file.
    #[cfg(test)]
    left: std::sync::atomic::AtomicU64,
}

#[derive(Debug)]
enum Place {
    Heap(Vec<u8>),
    #[cfg(unix)]
    Own(files::OwnFile),
    #[cfg(unix)]
    Shared(files::Region),
}

/// The bytes of a segment, for a commit to name in its directory.
pub(crate) enum Stored<'a> {
    /// The first `len` bytes of a file, trimmed to them.
    File { path: &'a Path, len: u64 },
    /// Bytes without a file of their own.
    Bytes(Vec<u8>),
}

impl SpillFile {
    fn new(kind: &'static str, refused: Refused) -> Self {
        Self::at(Place::Heap(Vec::new()), 0, kind, refused)
    }

    fn at(place: Place, len: u64, kind: &'static str, refused: Refused) -> Self {
        Self {
            place,
            len,
            kind,
            refused,
            #[cfg(test)]
            checked_reads: Default::default(),
            #[cfg(test)]
            last_checked_read_len: Default::default(),
            #[cfg(test)]
            left: u64::MAX.into(),
        }
    }

    /// For bytes that exist nowhere else: an append only fails if the disk
    /// refuses the bytes and does not give back the earlier ones either.
    pub(crate) fn for_seal(kind: &'static str) -> Self {
        Self::new(kind, Refused::Keep)
    }

    /// For bytes the caller can do without, or make again: what the disk
    /// refuses fails the append, however large the heap is.
    pub(crate) fn for_merge(kind: &'static str) -> Self {
        Self::new(kind, Refused::Fail)
    }

    /// Reopen the first `len` bytes of a file of the data directory. The file
    /// belongs to the manifest of the index: it is neither changed nor removed.
    pub(crate) fn open_persisted(path: &Path, len: u64, kind: &'static str) -> Result<Self> {
        #[cfg(unix)]
        let place = files::open_persisted(path, len)?;
        #[cfg(not(unix))]
        let place = {
            let mut bytes = std::fs::read(path)?;
            bytes.truncate(len as usize);
            Place::Heap(bytes)
        };
        Ok(Self::at(place, len, kind, Refused::Fail))
    }

    /// Append `bytes` and return their offset. `None` if the disk refused them.
    /// Callers batch a whole field or column into one call.
    pub(crate) fn append(&mut self, bytes: &[u8]) -> Option<u64> {
        let offset = self.len;
        self.store(bytes)?;
        self.len += bytes.len() as u64;
        Some(offset)
    }

    #[cfg(unix)]
    fn store(&mut self, bytes: &[u8]) -> Option<()> {
        let refused = match &mut self.place {
            Place::Heap(held) if held.len() + bytes.len() <= files::small_bytes() => {
                held.extend_from_slice(bytes);
                return Some(());
            }
            Place::Heap(held) => match files::OwnFile::create(self.kind, held, bytes) {
                Ok(file) => {
                    self.place = Place::Own(file);
                    return Some(());
                }
                Err(error) => error,
            },
            Place::Own(file) => match file.write(bytes, self.len) {
                Ok(()) => return Some(()),
                Err(error) => error,
            },
            // Sealed: nothing is appended any more.
            Place::Shared(_) => return None,
        };
        if self.refused == Refused::Fail {
            return None;
        }
        tracing::warn!(error = %refused, kind = self.kind, bytes = self.len,
            "the disk refused a sealed segment, which stays in memory");
        if matches!(self.place, Place::Own(_)) {
            self.place = Place::Heap(self.bytes().ok()?);
        }
        if let Place::Heap(held) = &mut self.place {
            held.extend_from_slice(bytes);
        }
        Some(())
    }

    #[cfg(not(unix))]
    fn store(&mut self, bytes: &[u8]) -> Option<()> {
        let Place::Heap(held) = &mut self.place;
        held.extend_from_slice(bytes);
        Some(())
    }

    /// Everything is written. Bytes still in the heap leave it if the disk
    /// takes them.
    pub(crate) fn sealed(mut self) -> Arc<Self> {
        if let Place::Heap(held) = &mut self.place {
            #[cfg(unix)]
            if (1..=SMALL_BYTES).contains(&held.len()) {
                if let Ok(region) = files::Region::store(held) {
                    self.place = Place::Shared(region);
                    return Arc::new(self);
                }
            }
            held.shrink_to_fit();
        }
        Arc::new(self)
    }

    pub(crate) fn contains_range(&self, offset: u64, length: u32) -> bool {
        offset
            .checked_add(u64::from(length))
            .is_some_and(|end| end <= self.len)
    }

    /// The `length` bytes at `offset`.
    pub(crate) fn read_checked(&self, offset: u64, length: u32) -> Result<Vec<u8>> {
        #[cfg(test)]
        {
            use std::sync::atomic::Ordering;
            self.checked_reads.fetch_add(1, Ordering::Relaxed);
            self.last_checked_read_len
                .store(u64::from(length), Ordering::Relaxed);
        }
        if offset.checked_add(u64::from(length)).is_none() {
            return Err(ErrorKind::InvalidInput.into());
        }
        if !self.contains_range(offset, length) {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        self.read_at(offset, length as usize)
    }

    /// [`Self::read_checked`] for the readers that make no difference between
    /// errors.
    pub(crate) fn read(&self, offset: u64, length: u32) -> Option<Vec<u8>> {
        if !self.contains_range(offset, length) {
            return None;
        }
        self.read_at(offset, length as usize).ok()
    }

    fn read_at(&self, offset: u64, length: usize) -> Result<Vec<u8>> {
        #[cfg(test)]
        if offset + length as u64 > self.left.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        match &self.place {
            Place::Heap(held) => {
                let start = usize::try_from(offset).map_err(|_| ErrorKind::InvalidInput)?;
                let bytes = held.get(start..).and_then(|rest| rest.get(..length));
                bytes
                    .map(<[u8]>::to_vec)
                    .ok_or_else(|| Error::from(ErrorKind::UnexpectedEof))
            }
            #[cfg(unix)]
            Place::Own(file) => file.read(offset, length),
            #[cfg(unix)]
            Place::Shared(region) => region.read(offset, length),
        }
    }

    fn bytes(&self) -> Result<Vec<u8>> {
        let length = usize::try_from(self.len).map_err(|_| ErrorKind::FileTooLarge)?;
        self.read_at(0, length)
    }

    /// What a commit names. Fails if the file lost bytes: they must not come
    /// back as zeros.
    pub(crate) fn stored(&self) -> Result<Stored<'_>> {
        #[cfg(unix)]
        if let Place::Own(file) = &self.place {
            file.trim(self.len)?;
            let (path, len) = (file.path(), self.len);
            return Ok(Stored::File { path, len });
        }
        self.bytes().map(Stored::Bytes)
    }

    /// Bytes appended so far.
    pub(crate) fn bytes_written(&self) -> u64 {
        self.len
    }
}

/// Damage done to the file under a segment.
#[cfg(all(test, unix))]
impl SpillFile {
    fn overwrite(&self, bytes: &[u8], offset: u64) -> bool {
        use std::os::unix::fs::FileExt;
        let (file, start) = match &self.place {
            Place::Heap(_) => return false,
            Place::Own(own) => (own.file(), 0),
            Place::Shared(region) => region.file(),
        };
        file.write_all_at(bytes, start + offset).is_ok()
    }

    pub(crate) fn test_flip_byte(&self, offset: u64) -> bool {
        self.test_xor_byte(offset, 1)
    }

    pub(crate) fn test_xor_byte(&self, offset: u64, mask: u8) -> bool {
        self.read(offset, 1)
            .is_some_and(|byte| self.overwrite(&[byte[0] ^ mask], offset))
    }

    pub(crate) fn test_truncate(&self, length: u64) -> bool {
        self.left.store(length, std::sync::atomic::Ordering::SeqCst);
        match &self.place {
            Place::Own(own) => own.file().set_len(length).is_ok(),
            _ => true,
        }
    }

    pub(crate) fn test_swap_ranges(&self, left: u64, right: u64, length: usize) -> bool {
        let (Ok(a), Ok(b)) = (self.read_at(left, length), self.read_at(right, length)) else {
            return false;
        };
        self.overwrite(&b, left) && self.overwrite(&a, right)
    }

    pub(crate) fn test_reset_checked_reads(&self) {
        use std::sync::atomic::Ordering;
        self.checked_reads.store(0, Ordering::Relaxed);
        self.last_checked_read_len.store(0, Ordering::Relaxed);
    }

    pub(crate) fn test_checked_read_snapshot(&self) -> (u64, u64) {
        use std::sync::atomic::Ordering;
        (
            self.checked_reads.load(Ordering::Relaxed),
            self.last_checked_read_len.load(Ordering::Relaxed),
        )
    }

    /// The file of a segment that has its own.
    pub(crate) fn test_path(&self) -> Option<&Path> {
        match &self.place {
            Place::Own(own) => Some(own.path()),
            _ => None,
        }
    }
}

#[cfg(unix)]
mod files {
    use std::fs::{File, OpenOptions};
    use std::io::{ErrorKind, Result};
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex, Weak};

    use super::{temp_path, Place, SMALL_BYTES};

    /// Logical growth of a file of its own, so that an append does not extend
    /// it: a sparse `set_len`, which reserves nothing.
    const EXTEND_CHUNK: u64 = 64 << 20;

    /// A shared file takes no more regions past this size. It goes away with
    /// the last of them, so at worst a small segment holds this much disk.
    const SHARED_BYTES: u64 = 4 << 20;

    #[cfg(not(test))]
    pub(super) fn small_bytes() -> usize {
        SMALL_BYTES
    }

    #[cfg(test)]
    pub(super) fn small_bytes() -> usize {
        match super::own_files::wanted() {
            true => 0,
            false => SMALL_BYTES,
        }
    }

    fn create(path: &Path) -> Result<File> {
        #[cfg(test)]
        if super::tests::REFUSES.get() {
            return Err(std::io::Error::from_raw_os_error(24));
        }
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
    }

    #[derive(Debug)]
    pub(super) struct OwnFile {
        file: File,
        extended: u64,
        path: PathBuf,
        /// It belongs to the data directory.
        persistent: bool,
    }

    impl OwnFile {
        /// A new file that starts with `held`, then `bytes`.
        pub(super) fn create(kind: &str, held: &[u8], bytes: &[u8]) -> Result<Self> {
            let path = temp_path(kind);
            let mut own = Self {
                file: create(&path)?,
                extended: 0,
                path,
                persistent: false,
            };
            own.write(held, 0)?;
            own.write(bytes, held.len() as u64)?;
            Ok(own)
        }

        pub(super) fn write(&mut self, bytes: &[u8], offset: u64) -> Result<()> {
            #[cfg(test)]
            if super::tests::REFUSES.get() {
                return Err(std::io::Error::from_raw_os_error(28));
            }
            let end = offset + bytes.len() as u64;
            if end > self.extended {
                let grown = end.next_multiple_of(EXTEND_CHUNK);
                // Without it the write extends the file: slower, as correct.
                if self.file.set_len(grown).is_ok() {
                    self.extended = grown;
                }
            }
            self.file.write_all_at(bytes, offset)
        }

        pub(super) fn read(&self, offset: u64, length: usize) -> Result<Vec<u8>> {
            let mut bytes = vec![0; length];
            self.file.read_exact_at(&mut bytes, offset)?;
            Ok(bytes)
        }

        /// Drop what the file has past the `len` bytes written.
        pub(super) fn trim(&self, len: u64) -> Result<()> {
            if self.file.metadata()?.len() < len {
                return Err(ErrorKind::UnexpectedEof.into());
            }
            if self.persistent {
                return Ok(());
            }
            self.file.set_len(len)
        }

        pub(super) fn path(&self) -> &Path {
            &self.path
        }

        #[cfg(test)]
        pub(super) fn file(&self) -> &File {
            &self.file
        }
    }

    impl Drop for OwnFile {
        fn drop(&mut self) {
            if !self.persistent {
                let _ = std::fs::remove_file(&self.path);
            }
        }
    }

    pub(super) fn open_persisted(path: &Path, len: u64) -> Result<Place> {
        let file = File::open(path)?;
        let found = file.metadata()?.len();
        if found < len {
            let reason = format!("{}: {found} bytes, manifest expects {len}", path.display());
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, reason));
        }
        let own = OwnFile {
            file,
            extended: found,
            path: path.to_path_buf(),
            persistent: true,
        };
        if len <= small_bytes() as u64 {
            let bytes = own.read(0, len as usize)?;
            if let Ok(region) = Region::store(&bytes) {
                return Ok(Place::Shared(region));
            }
        }
        Ok(Place::Own(own))
    }

    /// A piece of a shared file.
    #[derive(Debug)]
    pub(super) struct Region {
        file: Arc<File>,
        start: u64,
    }

    /// The shared file that still takes regions.
    struct Filling {
        file: Weak<File>,
        dir: PathBuf,
        used: u64,
    }

    static FILLING: Mutex<Option<Filling>> = Mutex::new(None);

    impl Region {
        pub(super) fn store(bytes: &[u8]) -> Result<Self> {
            let region = Self::reserve(bytes.len() as u64)?;
            region.file.write_all_at(bytes, region.start)?;
            Ok(region)
        }

        fn reserve(length: u64) -> Result<Self> {
            let dir = crate::postings::spill_dir();
            let mut filling = FILLING
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(shared) = filling.as_mut() {
                let room = shared.dir == dir && shared.used + length <= SHARED_BYTES;
                if let (true, Some(file)) = (room, shared.file.upgrade()) {
                    let start = shared.used;
                    shared.used += length;
                    return Ok(Self { file, start });
                }
            }
            let path = temp_path("shared");
            let file = Arc::new(create(&path)?);
            // Nobody opens it again: it goes away with its last region, or
            // with the process.
            let _ = std::fs::remove_file(&path);
            *filling = Some(Filling {
                file: Arc::downgrade(&file),
                dir,
                used: length,
            });
            Ok(Self { file, start: 0 })
        }

        pub(super) fn read(&self, offset: u64, length: usize) -> Result<Vec<u8>> {
            let mut bytes = vec![0; length];
            self.file.read_exact_at(&mut bytes, self.start + offset)?;
            Ok(bytes)
        }

        #[cfg(test)]
        pub(super) fn file(&self) -> (&File, u64) {
            (&self.file, self.start)
        }
    }
}

/// For the tests that damage the file of a small segment.
#[cfg(test)]
pub(crate) mod own_files {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};

    static WANTED: AtomicUsize = AtomicUsize::new(0);
    static GATE: RwLock<()> = RwLock::new(());

    /// While it lives, every segment written or opened has its own file.
    pub(crate) struct OwnFiles(#[allow(dead_code)] RwLockReadGuard<'static, ()>);

    impl OwnFiles {
        pub(crate) fn new() -> Self {
            let gate = GATE.read().unwrap_or_else(PoisonError::into_inner);
            WANTED.fetch_add(1, Ordering::SeqCst);
            Self(gate)
        }
    }

    impl Drop for OwnFiles {
        fn drop(&mut self) {
            WANTED.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// While it lives, no other test has an [`OwnFiles`].
    pub(super) fn none() -> RwLockWriteGuard<'static, ()> {
        GATE.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn wanted() -> bool {
        WANTED.load(Ordering::SeqCst) > 0
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::Cell;

    use super::*;

    thread_local! {
        /// This thread gets no new file, and no byte into a file of its own.
        pub(super) static REFUSES: Cell<bool> = const { Cell::new(false) };
    }

    fn piece(at: usize) -> Vec<u8> {
        (0..100_000).map(|n| (n * 7 + at) as u8).collect()
    }

    fn check(file: &SpillFile, pieces: usize) {
        assert_eq!(file.bytes_written(), pieces as u64 * 100_000);
        for at in 0..pieces {
            let read = file.read_checked(at as u64 * 100_000, 100_000).unwrap();
            assert_eq!(read, piece(at));
        }
        assert!(file.read_checked(file.bytes_written(), 1).is_err());
        let stored = match file.stored().unwrap() {
            Stored::File { path, len } => {
                let bytes = std::fs::read(path).unwrap();
                assert_eq!(bytes.len() as u64, len);
                bytes
            }
            Stored::Bytes(bytes) => bytes,
        };
        assert_eq!(stored, (0..pieces).flat_map(piece).collect::<Vec<u8>>());
    }

    #[test]
    fn a_seal_loses_nothing_whenever_the_disk_refuses() {
        let _shared = own_files::none();
        for refused_from in 0..=6 {
            let mut file = SpillFile::for_seal("test");
            for at in 0..6 {
                REFUSES.set(at >= refused_from);
                assert_eq!(file.append(&piece(at)), Some(at as u64 * 100_000));
                check(&file, at + 1);
            }
            REFUSES.set(refused_from <= 6);
            let file = file.sealed();
            REFUSES.set(false);
            assert_eq!(file.test_path().is_some(), refused_from == 6);
            check(&file, 6);
        }
    }

    #[test]
    fn a_small_seal_stays_in_memory_without_a_shared_file() {
        let _shared = own_files::none();
        // More than what the shared file of the other tests has left.
        REFUSES.set(true);
        let kept: Vec<_> = (0..45)
            .map(|_| {
                let mut file = SpillFile::for_seal("test");
                file.append(&piece(0)).unwrap();
                file.sealed()
            })
            .collect();
        REFUSES.set(false);
        assert!(kept.iter().any(|file| matches!(file.place, Place::Heap(_))));
        kept.iter().for_each(|file| check(file, 1));
    }

    #[test]
    fn a_merge_the_disk_refuses_fails() {
        let _shared = own_files::none();
        let mut file = SpillFile::for_merge("test");
        REFUSES.set(true);
        assert!(file.append(&piece(0)).is_some());
        assert!(file.append(&piece(1)).is_some());
        assert_eq!(file.append(&piece(2)), None);
        REFUSES.set(false);
        check(&file, 2);
        assert!(file.append(&piece(2)).is_some());
        let path = file.test_path().expect("a file of its own").to_owned();
        REFUSES.set(true);
        assert_eq!(file.append(&piece(3)), None);
        REFUSES.set(false);
        check(&file, 3);
        drop(file);
        assert!(!path.exists());
    }

    #[test]
    fn small_segments_share_their_files() {
        let _shared = own_files::none();
        let small = |at| {
            let mut file = SpillFile::for_seal("test");
            file.append(&piece(at)).unwrap();
            file.sealed()
        };
        let files: Vec<_> = (0..80).map(small).collect();
        let mut shared = std::collections::BTreeSet::new();
        for (at, file) in files.iter().enumerate() {
            assert_eq!(file.read(0, 100_000).unwrap(), piece(at));
            match &file.place {
                Place::Shared(region) => shared.insert(std::ptr::from_ref(region.file().0)),
                _ => panic!("a small segment in a file of its own"),
            };
        }
        // 80 segments of 100 kB in files of 4 MiB. Other tests take room in
        // them too.
        assert!(shared.len() < 20, "{} files", shared.len());
    }

    #[test]
    fn a_reopened_file_must_hold_what_the_manifest_says() {
        let dir = crate::test_scratch::Scratch::new("spill-reopen");
        for length in [0, 1, 1_000, SMALL_BYTES + 1] {
            let path = dir.join("data");
            std::fs::write(&path, vec![9; length + 10]).unwrap();
            let len = length as u64;
            let file = SpillFile::open_persisted(&path, len, "test").unwrap();
            assert_eq!(file.bytes_written(), len);
            assert_eq!(file.read(0, length as u32), Some(vec![9; length]));
            assert_eq!(file.read(0, length as u32 + 1), None);
            drop(file);
            assert_eq!(std::fs::metadata(&path).unwrap().len(), len + 10);
            assert!(SpillFile::open_persisted(&path, len + 11, "test").is_err());
        }
    }
}
