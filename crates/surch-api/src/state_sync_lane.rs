//! Makes the data of an index durable ahead of its commits (lot M5 of the
//! segment writer design).
//!
//! What a bulk load leaves in the page cache takes seconds to reach the disk,
//! and as long to hash. A sealed or merged segment never changes, and neither
//! does the `_source` once written, so a thread of the index does both as soon
//! as a segment is published or a piece of `_source` is full. A commit then
//! links files that are already on the disk, and only writes what is left.
//!
//! Nothing here is visible or named by a manifest: losing it costs the next
//! commit some time. A disk that refuses the data is another matter. The
//! system may not say so again to the commit, which then fails; see
//! [`SyncFaults`].

use surch_index::document_index::SyncedSegments;

use super::background::{Class, Progress};
use super::commit::{SourceChunk, SOURCE_HASH_BYTES};
use super::index_writer::IndexWriter;
use super::merge_lane::TryTurn;
use super::*;

/// Data files smaller than this are left to the commits.
const MIN_SEGMENT_BYTES: u64 = 8 << 20;

/// Bytes of `_source` that are worth starting the thread.
const MIN_SOURCE_BYTES: u64 = 64 << 20;

/// What is durable and hashed, and that no commit names yet.
#[derive(Clone, Default)]
pub(super) struct SyncedData {
    pub(super) segments: SyncedSegments,
    pub(super) source: SyncedSource,
}

/// Adjacent pieces of the `_source` file, in order.
#[derive(Clone, Default)]
pub(super) struct SyncedSource(Vec<SyncedPiece>);

#[derive(Clone, Copy)]
struct SyncedPiece {
    start: u64,
    end: u64,
    hash: [u8; 32],
}

impl SyncedSource {
    /// The pieces that follow one another from `from` and end before `to`, as
    /// a manifest records them.
    pub(super) fn between(&self, from: u64, to: u64) -> Vec<SourceChunk> {
        let mut at = from;
        let mut pieces = Vec::new();
        for piece in &self.0 {
            if piece.start == at && piece.end <= to {
                at = piece.end;
                pieces.push((piece.end, piece.hash));
            }
        }
        pieces
    }

    /// Where the next piece starts, in a file committed up to `committed`.
    fn end(&self, committed: u64) -> u64 {
        let known = self.between(committed, u64::MAX);
        known.last().map_or(committed, |&(end, _)| end)
    }

    /// Forget the pieces a commit up to `committed` has named or passed over.
    pub(super) fn forget_below(&mut self, committed: u64) {
        self.0.retain(|piece| piece.start >= committed);
    }
}

impl AppState {
    /// Have a background thread make durable what the last publish or
    /// merge left. Not during a commit: it does so itself, and both would write
    /// and hash the same files. It calls this again when it is done.
    pub(super) fn start_syncs(&self, index: &str, writer: &Arc<IndexWriter>) {
        if !writer.commits.is_taken() && self.sync_due(index, writer) {
            self.start_work(
                Class::Disk,
                index,
                writer,
                |writer| &writer.syncs,
                Self::sync_step,
            );
        }
    }

    /// The next piece to make durable, on a background thread.
    fn sync_step(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        class: Class,
    ) -> Result<Progress, RefreshError> {
        let _turn = match writer.syncs.try_turn() {
            TryTurn::Taken(turn) => turn,
            TryTurn::Busy => return Ok(Progress::Blocked),
            TryTurn::Held => return Ok(Progress::Done),
        };
        Ok(match self.sync_once(index, writer, MIN_SEGMENT_BYTES)? {
            true => Progress::More(class),
            false => Progress::Done,
        })
    }

    fn sync_due(&self, index: &str, writer: &Arc<IndexWriter>) -> bool {
        let Some(committed) = self.committed_source(index, writer) else {
            return false;
        };
        if writer.sync_faults.check(std::path::Path::new("")).is_err() {
            return false;
        }
        let written = writer.source().bytes_written();
        let durable = writer.synced().source.end(committed);
        written >= durable + MIN_SOURCE_BYTES
            || self
                .plan_segment_sync(index, writer, MIN_SEGMENT_BYTES)
                .is_some()
    }

    /// Bytes of `_source` the last commit covers. `None` for an index without
    /// a data directory.
    fn committed_source(&self, index: &str, writer: &Arc<IndexWriter>) -> Option<u64> {
        let store = self.store.read().expect("store lock");
        store.data_dir.as_ref()?;
        let data = store.indices.get(index)?;
        let state = data.persist.as_ref();
        Arc::ptr_eq(&data.writer, writer).then(|| state.map_or(0, |state| state.source_len))
    }

    pub(super) fn plan_segment_sync(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        min_bytes: u64,
    ) -> Option<surch_index::document_index::SegmentSync> {
        // A copy: a commit that owns the index takes this lock under the store.
        let synced = writer.synced().segments.clone();
        self.with_view(index, writer, |data| {
            let cache = data.persist.as_ref().map(|state| &state.segment_cache);
            data.index.plan_segment_sync(cache, &synced, min_bytes)
        })
        .flatten()
    }

    /// Make durable, on this thread, every segment of `min_bytes` or more and
    /// every full piece of `_source`.
    #[cfg(test)]
    pub(super) fn run_syncs(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        min_bytes: u64,
    ) -> Result<(), RefreshError> {
        while let Some(_turn) = writer.syncs.turn(true) {
            if !self.sync_once(index, writer, min_bytes)? {
                break;
            }
        }
        Ok(())
    }

    /// Make one more piece durable. `false` when none is left. The caller holds
    /// the turn of the lane.
    fn sync_once(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        min_bytes: u64,
    ) -> Result<bool, RefreshError> {
        let Some(committed) = self.committed_source(index, writer) else {
            return Ok(false);
        };
        let started = Instant::now();
        let source = self.sync_source_piece(writer, committed)?;
        let segment = self.plan_segment_sync(index, writer, min_bytes);
        if let Some(segment) = &segment {
            let files = segment.run(&writer.sync_faults)?;
            writer.synced().segments.insert(segment, files);
        }
        if !source && segment.is_none() {
            return Ok(false);
        }
        SYNCS.record(started.elapsed());
        Ok(true)
    }

    /// `false` when the next piece is not full yet.
    fn sync_source_piece(
        &self,
        writer: &IndexWriter,
        committed: u64,
    ) -> Result<bool, PersistError> {
        let start = writer.synced().source.end(committed);
        let end = start + SOURCE_HASH_BYTES;
        let source = writer.source().segment.pin();
        if source.bytes_written() < end {
            return Ok(false);
        }
        source.wait_written();
        let faults = &writer.sync_faults;
        faults.sync(source.path(), || source.sync_written())?;
        let hash = hash_file_range(source.path(), start, end)?;
        let piece = SyncedPiece { start, end, hash };
        writer.synced().source.0.push(piece);
        Ok(true)
    }
}
