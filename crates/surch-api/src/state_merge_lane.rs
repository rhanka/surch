//! Background segment merges of an index (lot M4 of the segment writer
//! design).
//!
//! A merge pins its inputs under the store read lock, builds with no lock, and
//! takes the store write lock only to swap the merged segment in
//! ([`surch_index::document_index::merge_lane`]). No write waits for one,
//! unless so many segments wait to be merged that the writer which just filled
//! a generation gives the merges a moment ([`MAX_BACK_PRESSURE`]).
//!
//! One merge runs at a time per index. Whoever holds the [`Turn`] of the
//! [`Lane`] runs it: usually a thread started when a publish leaves something
//! to merge, and gone when nothing is left; or a reader, for the few
//! milliseconds that keep a small index in one segment.
//!
//! A commit waits for the merge in progress up to [`commit_wait`], then asks it
//! to give up; it is planned again after the commit. The same merge is not
//! interrupted for ever: past [`MAX_CANCELS`] the commit goes on beside it,
//! which is safe, as an install finds the deaths a commit folded.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, MutexGuard};
use std::time::Duration;

use super::index_writer::IndexWriter;
use super::*;
use surch_index::document_index::merge_lane::{MergePlan, MergeScope, ReplacedRun};

/// Longest a writer that filled a generation waits for merges that lag.
const MAX_BACK_PRESSURE: Duration = Duration::from_secs(1);

/// Commits in a row that may interrupt the merges of an index.
const MAX_CANCELS: u32 = 3;

/// Merges up to this many documents take milliseconds: a reader waits for them
/// and they need no permit.
const SMALL_MERGE_DOCS: u64 = 4_096;

const POISONED: &str = "merge lane lock should not be poisoned";

/// `SURCH_COMMIT_MERGE_WAIT_MS`: how long a commit waits for a merge in
/// progress before it interrupts it.
fn commit_wait() -> Duration {
    static WAIT: std::sync::OnceLock<Duration> = std::sync::OnceLock::new();
    *WAIT.get_or_init(|| {
        let value = std::env::var("SURCH_COMMIT_MERGE_WAIT_MS").ok();
        let wait = value.and_then(|value| value.trim().parse().ok());
        Duration::from_millis(wait.unwrap_or(2_000))
    })
}

/// Background work of one kind on an index, one piece at a time.
#[derive(Default)]
pub(super) struct Lane {
    state: Mutex<LaneState>,
    changed: Condvar,
    /// The piece in progress should give up.
    cancel: AtomicBool,
}

#[derive(Default)]
struct LaneState {
    /// Somebody holds the turn.
    busy: bool,
    /// Documents of the piece in progress, once it is known.
    docs: Option<u64>,
    /// The background thread is running.
    running: bool,
    /// More work came up since that thread last looked.
    again: bool,
    /// Commits in progress: nothing starts.
    held: usize,
    /// Pieces interrupted since the last one that finished.
    cancelled: u32,
}

/// The right to run one piece of work.
pub(super) struct Turn<'a>(&'a Lane);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        {
            let mut state = self.0.lock();
            state.busy = false;
            state.docs = None;
        }
        self.0.changed.notify_all();
    }
}

/// Nothing starts in the lane of an index while a commit holds it. What was
/// interrupted is planned again when the guard is dropped, which must happen
/// after the store and the gate are released.
pub(super) struct Hold {
    state: AppState,
    index: String,
    writer: Arc<IndexWriter>,
    interrupted: bool,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let lane = &self.writer.merges;
        lane.lock().held -= 1;
        lane.changed.notify_all();
        if self.interrupted && !std::thread::panicking() {
            self.state.start_merges(&self.index, &self.writer);
        }
    }
}

impl Lane {
    /// A few flags, valid whatever their last holder was doing.
    fn lock(&self) -> MutexGuard<'_, LaneState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, LaneState>) -> MutexGuard<'a, LaneState> {
        self.changed.wait(state).expect(POISONED)
    }

    /// Wait until `deadline` at the latest.
    fn wait_until<'a>(
        &self,
        state: MutexGuard<'a, LaneState>,
        deadline: Instant,
    ) -> MutexGuard<'a, LaneState> {
        let left = deadline.saturating_duration_since(Instant::now());
        self.changed.wait_timeout(state, left).expect(POISONED).0
    }

    /// Wait for the turn. `None` while a commit holds the lane. A caller that
    /// is not `patient` waits for a small piece only, and [`commit_wait`] at
    /// most.
    pub(super) fn turn(&self, patient: bool) -> Option<Turn<'_>> {
        let deadline = Instant::now() + commit_wait();
        let mut state = self.lock();
        loop {
            if state.held > 0 {
                return None;
            }
            if !state.busy {
                state.busy = true;
                self.cancel.store(false, Ordering::Relaxed);
                return Some(Turn(self));
            }
            if patient {
                state = self.wait(state);
                continue;
            }
            let large = state.docs.is_some_and(|docs| docs > SMALL_MERGE_DOCS);
            if large || Instant::now() >= deadline {
                return None;
            }
            state = self.wait_until(state, deadline);
        }
    }

    pub(super) fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }

    /// Ask the piece in progress to give up, whatever became of its index.
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Claim the background thread. `false` when it runs already: it will look
    /// again before it stops.
    pub(super) fn claim_thread(&self) -> bool {
        let mut state = self.lock();
        state.again = true;
        !std::mem::replace(&mut state.running, true)
    }

    /// The background thread is about to look for work.
    pub(super) fn thread_looks(&self) {
        self.lock().again = false;
    }

    /// The background thread found nothing left. `false` when something came
    /// up in the meantime.
    pub(super) fn thread_stops(&self) -> bool {
        let mut state = self.lock();
        if state.again && state.held == 0 {
            return false;
        }
        state.running = false;
        drop(state);
        self.changed.notify_all();
        true
    }

    /// Hold the lane for a commit: wait for what is in progress until
    /// `deadline`, then interrupt it. Returns whether work may be left.
    fn hold(&self, deadline: Instant) -> bool {
        let mut state = self.lock();
        while (state.busy || state.running) && Instant::now() < deadline {
            state = self.wait_until(state, deadline);
        }
        state.held += 1;
        let interrupted = state.busy || state.running;
        if state.busy && state.cancelled < MAX_CANCELS {
            self.cancel();
            while state.busy {
                state = self.wait(state);
            }
        }
        interrupted
    }
}

/// Merges of more than [`SMALL_MERGE_DOCS`] running in the process, bounded so
/// that many indices do not all merge at once.
#[derive(Default)]
struct Permits {
    used: Mutex<usize>,
    released: Condvar,
}

struct Permit;

static PERMITS: Permits = Permits {
    used: Mutex::new(0),
    released: Condvar::new(),
};

impl Permits {
    /// `None` once `cancel` is set.
    fn acquire(&self, cancel: &AtomicBool) -> Option<Permit> {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let limit = (cores / 8).clamp(1, 4);
        let mut used = self.used.lock().expect(POISONED);
        while *used >= limit {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let look_again = Duration::from_millis(50);
            used = self
                .released
                .wait_timeout(used, look_again)
                .expect(POISONED)
                .0;
        }
        *used += 1;
        Some(Permit)
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        *PERMITS
            .used
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) -= 1;
        PERMITS.released.notify_one();
    }
}

/// What became of one planned merge.
enum Merged {
    /// Installed, or refused because the index moved on: look again.
    Done,
    Cancelled,
}

impl AppState {
    /// Run every merge `scope` asks for, on this thread. Stops early when a
    /// commit holds or interrupts the lane. The caller holds no lock.
    fn run_merges(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        scope: MergeScope,
    ) -> Result<(), RefreshError> {
        while let Some(turn) = writer.merges.turn(scope == MergeScope::All) {
            let planned = self.with_view(index, writer, |data| {
                (data.index.plan_merge(scope), data.index.merge_pending())
            });
            let Some((planned, pending)) = planned else {
                return Ok(());
            };
            let Some(plan) = planned? else {
                if pending && scope == MergeScope::All {
                    self.settle_merge_retry(index, writer);
                }
                return Ok(());
            };
            if let Merged::Cancelled = self.run_merge(index, writer, plan, &turn)? {
                return Ok(());
            }
        }
        Ok(())
    }

    /// The merge that failed is no longer due.
    fn settle_merge_retry(&self, index: &str, writer: &Arc<IndexWriter>) {
        let mut store = self.publish_lock();
        if let Some(data) = writer.view_mut(&mut store, index) {
            if matches!(data.index.plan_merge(MergeScope::All), Ok(None)) {
                Arc::make_mut(&mut data.index).merges_settled();
            }
        }
    }

    fn run_merge(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        plan: MergePlan,
        turn: &Turn<'_>,
    ) -> Result<Merged, RefreshError> {
        let lane = turn.0;
        lane.lock().docs = Some(plan.docs());
        lane.changed.notify_all();
        let _permit = match plan.docs() > SMALL_MERGE_DOCS {
            true => PERMITS.acquire(lane.cancel_flag()),
            false => None,
        };
        #[cfg(test)]
        self.pause_point(index_writer::PausePoint::MergeBuild);
        let started = Instant::now();
        let built = plan.build(lane.cancel_flag());
        MERGE_BUILDS.record(started.elapsed());
        #[cfg(test)]
        self.pause_point(index_writer::PausePoint::MergeInstall);
        let merged = match built {
            Ok(merged) => merged,
            Err(MergeError::Cancelled) => {
                metrics::counter!("surch_merge_cancelled_total").increment(1);
                lane.lock().cancelled += 1;
                return Ok(Merged::Cancelled);
            }
            Err(error) => {
                let mut store = self.publish_lock();
                if let Some(data) = writer.view_mut(&mut store, index) {
                    if data.index.same_layout(&plan) {
                        Arc::make_mut(&mut data.index).defer_merge(&error);
                    }
                }
                return Err(error.into());
            }
        };
        lane.lock().cancelled = 0;
        let mut store = self.publish_lock();
        let hold = Instant::now();
        let replaced: Option<ReplacedRun> = writer.view_mut(&mut store, index).and_then(|data| {
            let replaced = Arc::make_mut(&mut data.index).install_merge(plan, merged)?;
            data.scroll_generation = Arc::default();
            Some(replaced)
        });
        drop(store);
        let held = hold.elapsed();
        MERGE_INSTALLS.record(held);
        WRITE_LOCK_HOLDS.record(held);
        if replaced.is_some_and(|replaced| replaced.purged) {
            // The statistics lost the documents that were dead.
            self.invalidate_search_cache(index);
        }
        Ok(Merged::Done)
    }

    /// Have the background thread merge whatever the last publish left to
    /// merge.
    pub(super) fn start_merges(&self, index: &str, writer: &Arc<IndexWriter>) {
        let due = self.with_view(index, writer, |data| {
            matches!(data.index.plan_merge(MergeScope::All), Ok(Some(_)))
        });
        if due != Some(true) || !writer.merges.claim_thread() {
            return;
        }
        let (state, name, lane) = (self.clone(), index.to_owned(), Arc::clone(writer));
        let run = move || {
            loop {
                lane.merges.thread_looks();
                let merged = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    state.log_deferred(&name, state.run_merges(&name, &lane, MergeScope::All));
                }));
                if merged.is_err() {
                    // Nothing was installed: the segments stay as they are.
                    tracing::error!(index = %name, "a segment merge panicked");
                    lane.merges.thread_looks();
                }
                if lane.merges.thread_stops() {
                    return;
                }
            }
        };
        let spawned = std::thread::Builder::new()
            .name("surch-merge".to_owned())
            .spawn(run);
        if let Err(error) = spawned {
            tracing::warn!(%error, "no thread to merge in the background");
            writer.merges.thread_looks();
            writer.merges.thread_stops();
        }
    }

    /// Merges after a publish this thread waited for: only what keeps a small
    /// index in one segment, the lane does the rest. Under a forced flush
    /// budget all of it, so that forced layouts stay deterministic.
    pub(super) fn settle_merges(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
    ) -> Result<(), RefreshError> {
        if writer.publishes_inline() {
            return self.run_merges(index, writer, MergeScope::All);
        }
        let settled = self.run_merges(index, writer, MergeScope::Small);
        self.start_merges(index, writer);
        settled
    }

    /// Bring the published view as close as it gets to what a commit writes,
    /// while writes and searches go on, then keep the lane idle until the
    /// guard is dropped. The error of a failed merge stays armed in the index,
    /// where the commit finds it.
    pub(super) fn settle_for_commit(&self, index: &str) -> Option<Hold> {
        let writer = self.writer_of(index)?;
        let deadline = Instant::now() + commit_wait();
        self.log_deferred(index, self.publish_pending(index));
        // An index nothing was published to since its last commit keeps its
        // layout: a restored snapshot is served as it is.
        let changed = self.with_view(index, &writer, |data| {
            !data.terms_finalized || data.index.merge_pending()
        });
        if changed == Some(true) {
            self.log_deferred(index, self.settle_merges(index, &writer));
        }
        let interrupted = writer.merges.hold(deadline);
        Some(Hold {
            state: self.clone(),
            index: index.to_owned(),
            writer,
            interrupted,
        })
    }

    /// Wait a bounded time while merges lag far behind the publishes.
    pub(super) fn wait_for_lagging_merges(&self, index: &str, writer: &Arc<IndexWriter>) {
        let deadline = Instant::now() + MAX_BACK_PRESSURE;
        let lags = || self.with_view(index, writer, |data| data.index.merges_lag()) == Some(true);
        while Instant::now() < deadline && lags() {
            let state = writer.merges.lock();
            if !state.busy && !state.running {
                return;
            }
            drop(writer.merges.wait_until(state, deadline));
        }
    }

    /// Test and bench hook: wait until no merge of `index` runs or is due.
    /// `false` past `timeout`.
    #[doc(hidden)]
    pub fn wait_for_merges(&self, index: &str, timeout: Duration) -> bool {
        let Some(writer) = self.writer_of(index) else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        loop {
            self.start_merges(index, &writer);
            let mut state = writer.merges.lock();
            if !state.busy && !state.running {
                return true;
            }
            while state.busy || state.running {
                if Instant::now() >= deadline {
                    return false;
                }
                state = writer.merges.wait_until(state, deadline);
            }
        }
    }

    /// Test hook: rewrite every segment that covers a dead document without
    /// it, after which scores only depend on the live documents.
    #[doc(hidden)]
    pub fn expunge_deletes(&self, index: &str) -> Result<(), RefreshError> {
        self.publish_pending(index)?;
        let Some(writer) = self.writer_of(index) else {
            return Ok(());
        };
        let mut from = 0;
        while let Some(turn) = writer.merges.turn(true) {
            let plan = self.with_view(index, &writer, |data| data.index.plan_expunge(from));
            let Some(plan) = plan.transpose()?.flatten() else {
                break;
            };
            let end = plan.doc_end();
            if let Merged::Done = self.run_merge(index, &writer, plan, &turn)? {
                from = end;
            }
        }
        Ok(())
    }
}
