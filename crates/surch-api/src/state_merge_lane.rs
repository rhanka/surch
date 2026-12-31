//! Background segment merges of an index (lot M4 of the segment writer
//! design).
//!
//! A merge pins its inputs under the store read lock, builds with no lock, and
//! takes the store write lock only to swap the merged segment in
//! ([`surch_index::document_index::merge_lane`]). No write waits for one,
//! unless so many segments wait to be merged that the writer which just filled
//! a generation gives the merges a moment ([`MAX_BACK_PRESSURE`]).
//!
//! One merge runs at a time per index, and one more of small segments behind a
//! long one. Whoever holds the [`Turn`] of the [`Lane`] runs it: usually a
//! thread of [`super::background`], from the publish that leaves something to
//! merge until nothing is left; or a reader, for the few milliseconds that keep
//! a small index in one segment.
//!
//! A commit waits for the merge in progress up to [`commit_wait`], then asks it
//! to give up; it is planned again after the commit. The same merge is not
//! interrupted for ever: past [`MAX_CANCELS`] the commit goes on beside it,
//! which is safe, as an install finds the deaths a commit folded.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, MutexGuard};
use std::time::Duration;

use super::background::{Class, Job, Progress};
use super::index_writer::IndexWriter;
use super::*;
use surch_index::document_index::merge_lane::{MergePlan, MergeScope, ReplacedRun};

/// Longest a writer that filled a generation waits for merges that lag.
const MAX_BACK_PRESSURE: Duration = Duration::from_secs(1);

/// Commits in a row that may interrupt the merges of an index.
const MAX_CANCELS: u32 = 3;

/// Merges up to this many documents take milliseconds: a reader waits for
/// them.
const SMALL_MERGE_DOCS: u64 = 4_096;

/// Pause of the test hooks between two looks at the lanes.
pub(super) const LOOK_AGAIN: Duration = Duration::from_millis(10);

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
    /// Documents of the merge in progress, once they are known.
    docs: Option<std::ops::Range<u32>>,
    /// The lane has a background job, wherever it is.
    running: bool,
    /// A thread runs it now.
    working: bool,
    /// More work came up since it last looked.
    again: bool,
    /// Submits the job again: it found the turn taken.
    parked: Option<Job>,
    /// Commits in progress: nothing starts.
    held: usize,
    /// A commit interrupted work, or kept some from starting.
    missed: bool,
    /// Pieces interrupted since the last one that finished.
    cancelled: u32,
}

impl LaneState {
    fn large(&self) -> Option<u32> {
        let docs = self.docs.as_ref()?;
        (docs.len() as u64 > SMALL_MERGE_DOCS).then_some(docs.end)
    }
}

/// The right to run one piece of work.
pub(super) struct Turn<'a>(&'a Lane);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let parked = {
            let mut state = self.0.lock();
            state.busy = false;
            state.docs = None;
            state.parked.take()
        };
        self.0.changed.notify_all();
        if let Some(submit) = parked {
            submit();
        }
    }
}

/// A [`Turn`] for somebody who does not wait.
pub(super) enum TryTurn<'a> {
    Taken(Turn<'a>),
    /// Somebody else has it.
    Busy,
    /// A commit holds the lane. The work is planned again after it.
    Held,
}

/// Nothing starts in the lane of an index while a commit holds it. What it
/// interrupted or kept from starting is planned again when the last guard is
/// dropped, which must happen after the store and the gate are released.
pub(super) struct Hold {
    state: AppState,
    index: String,
    writer: Arc<IndexWriter>,
}

impl Drop for Hold {
    fn drop(&mut self) {
        let lane = &self.writer.merges;
        let missed = {
            let mut state = lane.lock();
            state.held -= 1;
            state.held == 0 && std::mem::take(&mut state.missed)
        };
        lane.changed.notify_all();
        if missed && !std::thread::panicking() {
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
                state.missed = true;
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
            if state.large().is_some() || Instant::now() >= deadline {
                return None;
            }
            state = self.wait_until(state, deadline);
        }
    }

    /// Take the turn if it is free.
    pub(super) fn try_turn(&self) -> TryTurn<'_> {
        let mut state = self.lock();
        if state.held > 0 {
            state.missed = true;
            return TryTurn::Held;
        }
        if state.busy {
            return TryTurn::Busy;
        }
        state.busy = true;
        self.cancel.store(false, Ordering::Relaxed);
        TryTurn::Taken(Turn(self))
    }

    /// Leave `submit` to whoever has the turn, to be called when it is free.
    /// `false` if it is free by now.
    pub(super) fn park(&self, submit: Job) -> bool {
        let mut state = self.lock();
        if state.busy {
            state.parked = Some(submit);
        }
        state.busy
    }

    /// Wait until no commit holds the lane.
    fn wait_released(&self) {
        let mut state = self.lock();
        while state.held > 0 {
            state = self.wait(state);
        }
    }

    /// End of the merge in progress, if others need not wait for it.
    fn large_end(&self) -> Option<u32> {
        self.lock().large()
    }

    /// Whether nothing runs.
    pub(super) fn is_idle(&self) -> bool {
        let state = self.lock();
        !state.busy && !state.running
    }

    /// Wait until nothing runs. `false` past `deadline`.
    pub(super) fn wait_idle(&self, deadline: Instant) -> bool {
        let mut state = self.lock();
        while state.busy || state.running {
            if Instant::now() >= deadline {
                return false;
            }
            state = self.wait_until(state, deadline);
        }
        true
    }

    /// Wait until `deadline` while the lane works and `lags` holds.
    fn wait_while(&self, deadline: Instant, lags: impl Fn() -> bool) {
        while Instant::now() < deadline && lags() {
            let state = self.lock();
            if !state.busy && !state.running {
                return;
            }
            drop(self.wait_until(state, deadline));
        }
    }

    pub(super) fn cancel_flag(&self) -> &AtomicBool {
        &self.cancel
    }

    /// Ask the piece in progress to give up, whatever became of its index.
    pub(super) fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    /// Claim the background job. `false` when there is one already: it will look
    /// again before it stops.
    pub(super) fn claim_work(&self) -> bool {
        let mut state = self.lock();
        state.again = true;
        !std::mem::replace(&mut state.running, true)
    }

    /// The background job is about to look for work.
    pub(super) fn work_starts(&self) {
        let mut state = self.lock();
        state.again = false;
        state.working = true;
    }

    /// The background job left its thread, and is not over.
    pub(super) fn work_pauses(&self) {
        self.lock().working = false;
        self.changed.notify_all();
    }

    /// The background job found nothing left. `false` when something came up in
    /// the meantime.
    pub(super) fn work_stops(&self) -> bool {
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
    /// `deadline`, but not for a job that waits for a thread, then interrupt
    /// it. A build looks at the flag for each term and for each source of a
    /// column, but not while it completes the dictionary of a field, nor during
    /// one read or write. It gets another [`commit_wait`] to stop; then the
    /// commit goes on beside it, as past [`MAX_CANCELS`].
    fn hold(&self, deadline: Instant) {
        let mut state = self.lock();
        while (state.busy || state.working) && Instant::now() < deadline {
            state = self.wait_until(state, deadline);
        }
        state.held += 1;
        state.missed |= state.busy || state.running;
        if state.busy && state.cancelled < MAX_CANCELS {
            self.cancel();
            let deadline = Instant::now() + commit_wait();
            while state.busy && Instant::now() < deadline {
                state = self.wait_until(state, deadline);
            }
        }
    }

    /// Have the next commits go on beside the merge in progress.
    #[cfg(test)]
    pub(super) fn exhaust_cancels(&self) {
        self.lock().cancelled = MAX_CANCELS;
    }
}

/// What became of one planned merge.
enum Merged {
    Done,
    /// The layout it was planned on is gone: look again.
    Refused,
    Cancelled,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ForceMergeMode {
    Policy,
    OneSegment,
    ExpungeDeletes,
}

impl AppState {
    /// Run every merge `scope` asks for, on this thread. Stops early when a
    /// commit holds or interrupts the lane. A successful merge resets the
    /// caller's consecutive interruption count. The caller holds no lock.
    fn run_merges(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        scope: MergeScope,
        interruptions: &mut u32,
    ) -> Result<bool, RefreshError> {
        let all = scope == MergeScope::All;
        while let Some(turn) = writer.merges.turn(all) {
            if all && self.merge_prefixes(index, writer) {
                *interruptions = 0;
                continue;
            }
            if turn.0.cancel_flag().load(Ordering::Relaxed) {
                return Ok(false);
            }
            let planned = self.with_view(index, writer, |data| {
                (data.index.plan_merge(scope), data.index.merge_pending())
            });
            let Some((planned, pending)) = planned else {
                return Ok(true);
            };
            let Some(plan) = planned? else {
                if pending && all {
                    // The small merges waited for this one.
                    self.settle_merge_retry(index, writer);
                    continue;
                }
                return Ok(true);
            };
            match self.run_merge(index, writer, plan, &turn)? {
                Merged::Done => *interruptions = 0,
                Merged::Refused => {}
                Merged::Cancelled => return Ok(false),
            }
        }
        if !all && writer.merges.large_end().is_some() {
            self.run_small_merges_from(index, writer)?;
        }
        Ok(false)
    }

    /// The next merge that is due, on a background thread.
    fn merge_step(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        class: Class,
    ) -> Result<Progress, RefreshError> {
        let turn = match writer.merges.try_turn() {
            TryTurn::Taken(turn) => turn,
            TryTurn::Busy => return Ok(Progress::Blocked),
            TryTurn::Held => return Ok(Progress::Done),
        };
        if self.merge_prefixes(index, writer) {
            return Ok(Progress::More(Class::Short));
        }
        let planned = self.with_view(index, writer, |data| {
            let plan = data.index.plan_merge(MergeScope::All);
            (plan, data.index.merge_pending())
        });
        let Some((planned, pending)) = planned else {
            return Ok(Progress::Done);
        };
        let Some(plan) = planned? else {
            if pending {
                // The small merges waited for the one that failed.
                self.settle_merge_retry(index, writer);
                return Ok(Progress::More(Class::Short));
            }
            return Ok(Progress::Done);
        };
        if plan.docs() > SMALL_MERGE_DOCS && class != Class::Long {
            return Ok(Progress::More(Class::Long));
        }
        Ok(match self.run_merge(index, writer, plan, &turn)? {
            Merged::Done | Merged::Refused => Progress::More(Class::Short),
            Merged::Cancelled => Progress::Done,
        })
    }

    /// The next merge of small segments behind a long one, on a background
    /// thread.
    fn small_merge_step(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        _: Class,
    ) -> Result<Progress, RefreshError> {
        // Without a long merge, the other lane does it.
        if writer.merges.large_end().is_none() {
            return Ok(Progress::Done);
        }
        let turn = match writer.small_merges.try_turn() {
            TryTurn::Taken(turn) => turn,
            TryTurn::Busy => return Ok(Progress::Blocked),
            TryTurn::Held => return Ok(Progress::Done),
        };
        let Some(end) = writer.merges.large_end() else {
            return Ok(Progress::Done);
        };
        let plan = self.with_view(index, writer, |data| data.index.plan_small_merge_from(end));
        let Some(plan) = plan.transpose()?.flatten() else {
            return Ok(Progress::Done);
        };
        Ok(match self.run_merge(index, writer, plan, &turn)? {
            Merged::Done | Merged::Refused => Progress::More(Class::Short),
            Merged::Cancelled => Progress::Done,
        })
    }

    /// Collapse the small segments behind a long merge that ends at document
    /// `end`, which would otherwise let one segment pile up per publish. The
    /// two merges take disjoint runs, and an install finds its run by its
    /// documents, so neither disturbs the other.
    fn run_small_merges_from(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
    ) -> Result<(), RefreshError> {
        while let Some(turn) = writer.small_merges.turn(true) {
            let Some(end) = writer.merges.large_end() else {
                break;
            };
            let plan = self.with_view(index, writer, |data| data.index.plan_small_merge_from(end));
            let Some(plan) = plan.transpose()?.flatten() else {
                break;
            };
            if matches!(
                self.run_merge(index, writer, plan, &turn)?,
                Merged::Cancelled
            ) {
                break;
            }
        }
        Ok(())
    }

    /// Merge the prefix layers that are due. `false` when none is. The caller
    /// holds the turn of the merges.
    fn merge_prefixes(&self, index: &str, writer: &Arc<IndexWriter>) -> bool {
        let plan = self.with_view(index, writer, |data| data.index.plan_prefix_merge());
        let Some(plan) = plan.flatten() else {
            return false;
        };
        let Some(merged) = plan.build(writer.merges.cancel_flag()) else {
            return false;
        };
        let mut store = self.publish_lock();
        let installed = writer.view_mut(&mut store, index).is_some_and(|data| {
            data.scroll_generation = Arc::default();
            Arc::make_mut(&mut data.index).install_prefix_merge(&plan, merged)
        });
        drop(store);
        installed
    }

    /// The merge that failed is no longer due.
    fn settle_merge_retry(&self, index: &str, writer: &Arc<IndexWriter>) {
        let mut store = self.publish_lock();
        if let Some(data) = writer.view_mut(&mut store, index) {
            if matches!(data.index.merge_due(MergeScope::All), Ok(false)) {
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
        lane.lock().docs = Some(plan.doc_range());
        lane.changed.notify_all();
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
        let Some(replaced) = replaced else {
            return Ok(Merged::Refused);
        };
        if replaced.purged {
            // The statistics lost the documents that were dead.
            self.invalidate_search_cache(index);
        }
        self.start_syncs(index, writer);
        Ok(Merged::Done)
    }

    /// Have a background thread merge whatever the last publish left to merge.
    /// Returns whether something is due.
    pub(super) fn start_merges(&self, index: &str, writer: &Arc<IndexWriter>) -> bool {
        let due = self.with_view(index, writer, |data| {
            let due = match data.index.merge_due(MergeScope::All) {
                Ok(due) => due || data.index.merge_pending(),
                Err(_) => false,
            };
            due || data.index.plan_prefix_merge().is_some()
        });
        if due == Some(true) {
            if writer.merges.large_end().is_some() {
                self.start_work(
                    Class::Short,
                    index,
                    writer,
                    |writer| &writer.small_merges,
                    Self::small_merge_step,
                );
            }
            self.start_work(
                Class::Short,
                index,
                writer,
                |writer| &writer.merges,
                Self::merge_step,
            );
        }
        due == Some(true)
    }

    /// Merges after a publish this thread waited for: only what keeps a small
    /// index in one segment, the lane does the rest. Under a forced flush
    /// budget all of it, so that forced layouts stay deterministic.
    pub(super) fn settle_merges(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
    ) -> Result<(), RefreshError> {
        let mut interruptions = 0;
        if writer.publishes_inline() {
            return self
                .run_merges(index, writer, MergeScope::All, &mut interruptions)
                .map(|_| ());
        }
        let settled = self.run_merges(index, writer, MergeScope::Small, &mut interruptions);
        self.start_merges(index, writer);
        settled.map(|_| ())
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
            self.fold_for_commit(index, &writer);
        }
        writer.merges.hold(deadline);
        Some(Hold {
            state: self.clone(),
            index: index.to_owned(),
            writer,
        })
    }

    /// Wait a bounded time while merges or folds lag far behind the publishes.
    pub(super) fn wait_for_lagging_lanes(&self, index: &str, writer: &Arc<IndexWriter>) {
        let deadline = Instant::now() + MAX_BACK_PRESSURE;
        let merges_lag = |data: &InMemoryIndex| data.index.merges_lag();
        writer.merges.wait_while(deadline, || {
            self.with_view(index, writer, merges_lag) == Some(true)
        });
        writer
            .folds
            .wait_while(deadline, || self.folds_lag(index, writer));
    }

    /// Test and bench hook: wait until no merge of `index` runs or is due.
    /// `false` past `timeout`, or once a merge failed and waits for its retry.
    #[doc(hidden)]
    pub fn wait_for_merges(&self, index: &str, timeout: Duration) -> bool {
        let Some(writer) = self.writer_of(index) else {
            return true;
        };
        let deadline = Instant::now() + timeout;
        loop {
            let idle = writer.merges.is_idle();
            let due = self.start_merges(index, &writer);
            if idle && !due {
                let failed = self.with_view(index, &writer, |data| data.index.merge_pending());
                return failed != Some(true);
            }
            if !writer.merges.wait_idle(deadline) || Instant::now() >= deadline {
                return false;
            }
            // What is due may be unable to start: a commit holds the lane.
            std::thread::sleep(LOOK_AGAIN);
        }
    }

    /// Test hook: rewrite every segment that covers a dead document without
    /// it, after which scores only depend on the live documents. Waits for the
    /// commits that interrupt it.
    #[doc(hidden)]
    pub fn expunge_deletes(&self, index: &str) -> Result<(), RefreshError> {
        self.force_merge(index, ForceMergeMode::ExpungeDeletes)
    }

    pub(crate) fn force_merge(
        &self,
        index: &str,
        mode: ForceMergeMode,
    ) -> Result<(), RefreshError> {
        self.publish_pending(index)?;
        let Some(writer) = self.writer_of(index) else {
            return Ok(());
        };
        let mut interruptions = 0;
        if mode == ForceMergeMode::Policy {
            while !self.run_merges(index, &writer, MergeScope::All, &mut interruptions)? {
                wait_for_forcemerge_retry(&writer.merges, &mut interruptions)?;
            }
            return Ok(());
        }

        let mut from = 0;
        loop {
            let Some(turn) = writer.merges.turn(true) else {
                wait_for_forcemerge_retry(&writer.merges, &mut interruptions)?;
                continue;
            };
            let Some(small) = writer.small_merges.turn(true) else {
                drop(turn);
                wait_for_forcemerge_retry(&writer.small_merges, &mut interruptions)?;
                continue;
            };
            let plan = {
                let mut store = self.publish_lock();
                let Some(data) = writer.view_mut(&mut store, index) else {
                    return Ok(());
                };
                let segments = Arc::make_mut(&mut data.index);
                if mode == ForceMergeMode::OneSegment && segments.has_unmergeable_base() {
                    return Err(RefreshError::UnmergeableBase);
                }
                segments.seal_legacy_active_segment();
                match mode {
                    ForceMergeMode::OneSegment => segments.plan_forcemerge(),
                    ForceMergeMode::ExpungeDeletes => segments.plan_expunge(from),
                    ForceMergeMode::Policy => unreachable!(),
                }?
            };
            let Some(plan) = plan else {
                return Ok(());
            };
            let end = plan.doc_end();
            writer.merges.lock().docs = Some(plan.doc_range());
            drop(small);
            let result = self.run_merge(index, &writer, plan, &turn)?;
            drop(turn);
            match result {
                Merged::Done if mode == ForceMergeMode::OneSegment => return Ok(()),
                Merged::Done => {
                    from = end;
                    interruptions = 0;
                }
                Merged::Cancelled => wait_for_forcemerge_retry(&writer.merges, &mut interruptions)?,
                // A rebuild numbers the documents anew.
                Merged::Refused => from = 0,
            }
        }
    }
}

fn wait_for_forcemerge_retry(lane: &Lane, interruptions: &mut u32) -> Result<(), RefreshError> {
    *interruptions += 1;
    if *interruptions > MAX_CANCELS {
        return Err(MergeError::Cancelled.into());
    }
    lane.wait_released();
    Ok(())
}
