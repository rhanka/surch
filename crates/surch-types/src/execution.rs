//! Request-scoped cooperative cancellation for search execution.

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Instant,
};

const RUNNING: u8 = 0;
const COMPLETED: u8 = 1;

/// The first cause to cancel an execution is retained across all its clones.
#[derive(Clone, Copy, Debug, Eq, PartialEq, thiserror::Error)]
#[repr(u8)]
pub enum CancelCause {
    #[error("search client disconnected")]
    ClientDisconnected = 2,
    #[error("search server deadline exceeded")]
    ServerDeadline = 3,
    #[error("search query timed out")]
    QueryTimeout = 4,
    #[error("search memory limit exceeded")]
    MemoryLimit = 5,
}

/// Heap bytes the CURRENT thread has allocated and not freed, relative to an
/// arbitrary origin. Negative when it freed memory other threads allocated.
pub type ThreadHeapMeter = fn() -> i64;

/// Heap one request may hold on the thread that executes it.
#[derive(Debug)]
struct MemoryBudget {
    limit: u64,
    meter: ThreadHeapMeter,
    /// Highest use seen at a checkpoint.
    peak: AtomicU64,
}

/// Actions deferred until the executor response is settled: rolled
/// back when the handler future is dropped before any poll reads the
/// response, committed (rollbacks discarded, `on_delivered` run) when
/// a poll obtains the response. Scroll rotation and cache publication
/// register rollbacks here on the executor path; the deferred
/// streaming-served record registers as `on_delivered`. Without
/// arming (in-process calls) nothing is deferred.
pub type DeferredAction = Box<dyn FnOnce() + Send>;

pub struct DeferredDelivery {
    armed: bool,
    rollbacks: Vec<DeferredAction>,
    on_delivered: Vec<DeferredAction>,
}

impl std::fmt::Debug for DeferredDelivery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeferredDelivery")
            .field("armed", &self.armed)
            .field("rollbacks", &self.rollbacks.len())
            .field("on_delivered", &self.on_delivered.len())
            .finish()
    }
}

/// Handle on the deferred-delivery state, held across a scroll
/// publication's finish arbitration so the abandonment check, the
/// publication and the rollback registration are one atomic step
/// against a concurrent handler drop (which marks abandonment, then
/// takes the same lock to settle).
pub struct DeferredDeliveryGuard<'a>(MutexGuard<'a, DeferredDelivery>);

impl DeferredDeliveryGuard<'_> {
    pub fn is_armed(&self) -> bool {
        self.0.armed
    }

    pub fn defer_rollback(&mut self, rollback: DeferredAction) {
        self.0.rollbacks.push(rollback);
    }

    pub fn defer_on_delivered(&mut self, on_delivered: DeferredAction) {
        self.0.on_delivered.push(on_delivered);
    }
}

/// Run one deferred settlement action under its own unwind boundary
/// (fix3 P2, see [`ExecutionContext::commit_delivered`]). The default
/// panic hook still reports the panic; only its propagation stops.
fn run_deferred_action(action: DeferredAction) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(action));
}

/// Discard deferred actions under the same unwind boundary (fix4
/// P2): dropping a discarded closure can panic through a captured
/// payload's destructor (e.g. a scroll snapshot charge reaching the
/// metrics recorder), and that panic must neither unwind the
/// settlement nor skip the surviving callbacks/rollbacks.
///
/// Fix5 P2 (double panic): each element is destroyed under its OWN
/// boundary, drained one by one. A single boundary around the whole
/// vec still aborts when a second destructor panics while the first
/// panic is unwinding through the vec's own drop; popping one
/// element at a time confines every destructor panic to its own
/// `catch_unwind` before the next element is touched.
fn drop_deferred(mut actions: Vec<DeferredAction>) {
    while let Some(action) = actions.pop() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(action)));
    }
}

/// Shared cancellation state and monotonic deadlines for one request.
#[derive(Clone, Debug)]
pub struct ExecutionContext {
    status: Arc<AtomicU8>,
    deadline: Option<(Instant, CancelCause)>,
    memory: Option<Arc<MemoryBudget>>,
    /// Reading of the meter when the executing thread entered the context.
    memory_origin: i64,
    /// A service counter (the streaming terms collector's) whose
    /// increment is deferred until every service arbitration of the
    /// request (scroll advance, cache publication, handler exit) has
    /// passed. Marked by the collector, flushed — terminal finish
    /// arbitration, then increment — by the outermost search boundary
    /// that owns those arbitrations (terms429 lot 3 re-review2 P1-2).
    pending_served: Arc<AtomicBool>,
    /// Set unconditionally by the executor when the handler future is
    /// dropped before its response was polled — including when the
    /// drop's `cancel()` loses against a `finish()` that already won.
    /// Unlike the status CAS this flag never loses, so a publication
    /// arbitrating after the abandonment can still stand down (and a
    /// settlement taking the deferred lock after it can roll back).
    abandoned: Arc<AtomicBool>,
    /// Deferred-delivery settlement (see [`DeferredDelivery`]): armed
    /// by the executor, settled exactly once by the first of poll
    /// (commit) and drop-without-poll (rollback).
    deferred: Arc<Mutex<DeferredDelivery>>,
}

impl ExecutionContext {
    /// No wall-clock limit: the search executor adds the server's when the
    /// request starts to run ([`Self::with_server_deadline`]). Dropping the
    /// pending response still cancels its work, including while queued.
    pub fn cancellable() -> Self {
        Self {
            status: Arc::new(AtomicU8::new(RUNNING)),
            deadline: None,
            memory: None,
            memory_origin: 0,
            pending_served: Arc::new(AtomicBool::new(false)),
            abandoned: Arc::new(AtomicBool::new(false)),
            deferred: Arc::new(Mutex::new(DeferredDelivery {
                armed: false,
                rollbacks: Vec::new(),
                on_delivered: Vec::new(),
            })),
        }
    }

    /// Cancel the request with [`CancelCause::MemoryLimit`] at the first
    /// checkpoint where it holds more than `limit` bytes of heap. The
    /// overshoot is what it allocates between two checkpoints.
    pub fn with_memory_limit(mut self, limit: u64, meter: ThreadHeapMeter) -> Self {
        self.memory = Some(Arc::new(MemoryBudget {
            limit,
            meter,
            peak: AtomicU64::new(0),
        }));
        self
    }

    /// Highest heap use seen at a checkpoint of this request, in bytes. 0
    /// without a memory limit.
    pub fn peak_memory(&self) -> u64 {
        self.memory
            .as_ref()
            .map_or(0, |memory| memory.peak.load(Ordering::Relaxed))
    }

    /// Sample the meter into the budget's high-water mark without
    /// arbitrating: the peak concurrent heap since the request began,
    /// including allocations freed again before the next checkpoint
    /// (terms429 lot 3 re-review2 P1-3 — e.g. a sort's scratch buffer).
    /// [`Self::check_memory`] compares this peak, not the instantaneous
    /// reading, against the budget at every checkpoint.
    fn sample_memory(&self) -> u64 {
        let Some(memory) = &self.memory else {
            return 0;
        };
        let used = (memory.meter)().saturating_sub(self.memory_origin);
        let used = u64::try_from(used).unwrap_or(0);
        memory.peak.fetch_max(used, Ordering::Relaxed);
        memory.peak.load(Ordering::Relaxed)
    }

    fn check_memory(&self) -> Result<(), CancelCause> {
        let Some(memory) = &self.memory else {
            return Ok(());
        };
        let peak = self.sample_memory();
        if peak > memory.limit {
            self.cancel(CancelCause::MemoryLimit);
            return self.cancel_cause().map_or(Ok(()), Err);
        }
        Ok(())
    }

    /// Mark this request's deferred service counter (see
    /// `pending_served`): the caller flushes it after its own service
    /// arbitrations pass.
    pub fn mark_pending_served(&self) {
        self.pending_served.store(true, Ordering::Relaxed);
    }

    /// Take (and clear) this request's deferred service mark.
    pub fn take_pending_served(&self) -> bool {
        self.pending_served.swap(false, Ordering::Relaxed)
    }

    /// Record that the handler future was dropped before its response
    /// was polled. Unconditional: it lands even when a concurrent
    /// `finish()` already completed the status CAS.
    pub fn mark_abandoned(&self) {
        self.abandoned.store(true, Ordering::Release);
    }

    pub fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::Acquire)
    }

    /// Arm deferred delivery: publications register rollbacks and the
    /// served flush defers its record until settlement. The executor
    /// arms every submitted job; in-process contexts stay unarmed and
    /// settle immediately at their existing arbitration points.
    pub fn arm_deferred_delivery(&self) {
        self.lock_deferred().armed = true;
    }

    pub fn deferred_delivery_armed(&self) -> bool {
        self.lock_deferred().armed
    }

    pub fn lock_deferred_delivery(&self) -> DeferredDeliveryGuard<'_> {
        DeferredDeliveryGuard(self.lock_deferred())
    }

    /// Register a rollback to run iff the response is abandoned
    /// before being polled.
    pub fn defer_rollback(&self, rollback: impl FnOnce() + Send + 'static) {
        self.lock_deferred().rollbacks.push(Box::new(rollback));
    }

    /// Register an action to run iff a poll obtains the response.
    pub fn defer_on_delivered(&self, on_delivered: impl FnOnce() + Send + 'static) {
        self.lock_deferred()
            .on_delivered
            .push(Box::new(on_delivered));
    }

    /// Settle as delivered (a poll obtained the response): discard
    /// the rollbacks, run the on-delivered actions. Later settlements
    /// are no-ops.
    ///
    /// Fix3 P2: each action runs under its own unwind boundary. The
    /// reservation is already taken and the rollbacks discarded when
    /// this runs, so a panicking on-delivered callback (e.g. the
    /// served record) must not unwind the poll that obtained the
    /// response nor skip the remaining callbacks — the delivery is
    /// already a fact, and the panic hook has reported the panic.
    pub fn commit_delivered(&self) {
        let (rollbacks, on_delivered) = self.take_deferred();
        drop_deferred(rollbacks);
        for action in on_delivered {
            run_deferred_action(action);
        }
    }

    /// Settle as abandoned (the future was dropped without a poll
    /// obtaining the response): discard the on-delivered actions, run
    /// the rollbacks. Later settlements are no-ops. Actions run under
    /// the same per-action unwind boundary as commit: this path runs
    /// from `Drop`, where an unwind would abort, and one panicking
    /// rollback must not skip the rest.
    pub fn rollback_undelivered(&self) {
        let (rollbacks, on_delivered) = self.take_deferred();
        drop_deferred(on_delivered);
        for rollback in rollbacks {
            run_deferred_action(rollback);
        }
    }

    fn lock_deferred(&self) -> MutexGuard<'_, DeferredDelivery> {
        self.deferred
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn take_deferred(&self) -> (Vec<DeferredAction>, Vec<DeferredAction>) {
        #[cfg(feature = "test-checkpoints")]
        test_checkpoints::signal_settle_attempt();
        let mut deferred = self.lock_deferred();
        let taken = (
            std::mem::take(&mut deferred.rollbacks),
            std::mem::take(&mut deferred.on_delivered),
        );
        #[cfg(feature = "test-checkpoints")]
        test_checkpoints::signal_drained();
        taken
    }

    /// Test-only (feature `test-checkpoints`): whether the deferred
    /// lock is currently held by another thread (`try_lock` would
    /// block). Lets a fixture synchronise on REAL lock contention —
    /// a settlement parked on the lock a suspended publisher holds —
    /// instead of racing the publisher's release against the
    /// settlement's drain.
    #[cfg(feature = "test-checkpoints")]
    pub fn deferred_lock_contended_for_test(&self) -> bool {
        matches!(
            self.deferred.try_lock(),
            Err(std::sync::TryLockError::WouldBlock)
        )
    }

    pub fn new(server_deadline: Instant, query_deadline: Option<Instant>) -> Self {
        let deadline = match query_deadline {
            Some(query) if query < server_deadline => (query, CancelCause::QueryTimeout),
            _ => (server_deadline, CancelCause::ServerDeadline),
        };
        Self {
            deadline: Some(deadline),
            ..Self::cancellable()
        }
    }

    /// Cap the execution at `deadline`, whatever the client asked for: the
    /// earliest deadline wins, and past this one the request fails with
    /// [`CancelCause::ServerDeadline`] instead of a partial answer.
    pub fn with_server_deadline(mut self, deadline: Instant) -> Self {
        if self.deadline.is_none_or(|(end, _)| deadline < end) {
            self.deadline = Some((deadline, CancelCause::ServerDeadline));
        }
        self
    }

    /// Use the same cancellation state with the per-item query deadline.
    pub fn with_query_deadline(&self, deadline: Instant) -> Self {
        let mut query = self.clone();
        if self.deadline.is_none_or(|(end, _)| deadline < end) {
            query.deadline = Some((deadline, CancelCause::QueryTimeout));
        }
        query
    }

    /// A direct in-process search has no executor deadline.
    pub fn query_only(deadline: Instant) -> Self {
        Self {
            deadline: Some((deadline, CancelCause::QueryTimeout)),
            ..Self::cancellable()
        }
    }

    /// Search is synchronous on a dedicated worker. Restore the previous
    /// context even for nested searches and unwinding. Never span an await.
    /// The caller must check the terminal cause before publishing results.
    pub fn enter<T>(&self, work: impl FnOnce() -> T) -> T {
        struct Restore(Option<ExecutionContext>);
        impl Drop for Restore {
            fn drop(&mut self) {
                ACTIVE.set(self.0.take());
            }
        }
        let mut entered = self.clone();
        if let Some(memory) = &self.memory {
            // Nested phases of one request share a single origin.
            entered.memory_origin = ACTIVE
                .with_borrow(|active| {
                    active
                        .as_ref()
                        .filter(|outer| Arc::ptr_eq(&outer.status, &self.status))
                        .map(|outer| outer.memory_origin)
                })
                .unwrap_or_else(|| (memory.meter)());
        }
        let _restore = Restore(ACTIVE.replace(Some(entered)));
        work()
    }

    /// Return whether this cause won the race against cancellation or completion.
    pub fn cancel(&self, cause: CancelCause) -> bool {
        self.transition(cause as u8)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_cause().is_some()
    }

    /// Test-only state read (feature `test-checkpoints`, compiled out of
    /// production like [`test_checkpoints`]): whether the status is
    /// `COMPLETED`, as opposed to still `RUNNING`. `checkpoint() == Ok(())`
    /// cannot tell the two apart (both carry no cancellation cause), so a
    /// test proving `finish()` won a race needs this direct observation.
    #[cfg(feature = "test-checkpoints")]
    pub fn is_completed_for_test(&self) -> bool {
        self.status.load(Ordering::Relaxed) == COMPLETED
    }

    /// Observe the first cancellation cause, checking applicable deadlines.
    pub fn checkpoint(&self) -> Result<(), CancelCause> {
        if let Some((deadline, cause)) = self.deadline {
            if Instant::now() >= deadline {
                self.cancel(cause);
            }
        }
        self.cancel_cause().map_or(Ok(()), Err)
    }

    /// Arbitrate a concurrent disconnect without starting a new deadline
    /// check after the last unit of work has completed.
    pub fn finish(&self) -> Result<(), CancelCause> {
        self.try_complete();
        self.cancel_cause().map_or(Ok(()), Err)
    }

    /// Non-terminal arbitration on the executing thread's active
    /// context (see [`Self::enter`]): `None` when no context is active
    /// (an in-process search nothing can cancel), otherwise the
    /// context's [`Self::checkpoint`] verdict WITHOUT marking it
    /// complete. A collector nested inside a search uses this to mark
    /// its deferred service counter ([`Self::mark_pending_served`])
    /// instead of completing the request before the enclosing
    /// handler's scroll/cache arbitrations have run (terms429 lot 3
    /// re-review2 P1-2).
    pub fn check_active() -> Option<Result<(), CancelCause>> {
        ACTIVE.with_borrow(|active| active.as_ref().map(|context| context.checkpoint()))
    }

    /// Mark the active context's deferred service counter. Returns
    /// whether a context was active to mark.
    pub fn mark_active_pending_served() -> bool {
        ACTIVE.with_borrow(|active| match active {
            Some(context) => {
                context.mark_pending_served();
                true
            }
            None => false,
        })
    }

    /// Sample the active context's heap meter into its high-water
    /// mark (see [`Self::sample_memory`]), without arbitrating. A
    /// long allocation-heavy stretch with no checkpoint of its own
    /// (a sort, a counts reconstruction) samples through here so the
    /// next checkpoint compares the budget against the peak actually
    /// reached, not the heap still live after the stretch freed its
    /// temporaries (re-review2 P1-3).
    pub fn sample_active_memory() {
        ACTIVE.with_borrow(|active| {
            if let Some(context) = active {
                context.sample_memory();
            }
        });
    }

    /// Mark execution complete if no cancellation has been recorded.
    pub fn try_complete(&self) -> bool {
        self.transition(COMPLETED)
    }

    fn transition(&self, terminal: u8) -> bool {
        self.status
            .compare_exchange(RUNNING, terminal, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    }

    fn cancel_cause(&self) -> Option<CancelCause> {
        match self.status.load(Ordering::Relaxed) {
            RUNNING | COMPLETED => None,
            status if status == CancelCause::ClientDisconnected as u8 => {
                Some(CancelCause::ClientDisconnected)
            }
            status if status == CancelCause::ServerDeadline as u8 => {
                Some(CancelCause::ServerDeadline)
            }
            status if status == CancelCause::QueryTimeout as u8 => Some(CancelCause::QueryTimeout),
            status if status == CancelCause::MemoryLimit as u8 => Some(CancelCause::MemoryLimit),
            _ => unreachable!("invalid execution state"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn first_cancellation_survives_other_causes_and_completion() {
        let context = ExecutionContext::new(Instant::now(), None);
        assert!(context.clone().cancel(CancelCause::ClientDisconnected));
        assert!(!context.cancel(CancelCause::QueryTimeout));
        assert!(!context.try_complete());
        assert!(context.is_cancelled());
        assert_eq!(context.checkpoint(), Err(CancelCause::ClientDisconnected));
    }

    #[test]
    fn completion_and_cancellation_have_one_winner() {
        let context = ExecutionContext::new(Instant::now(), None);
        let (completed, cancelled) = std::thread::scope(|scope| {
            let cancellation = scope.spawn(|| context.cancel(CancelCause::ClientDisconnected));
            (context.try_complete(), cancellation.join().unwrap())
        });
        assert_ne!(completed, cancelled);
        assert_eq!(context.is_cancelled(), cancelled);
        assert_eq!(
            context.checkpoint(),
            if completed {
                Ok(())
            } else {
                Err(CancelCause::ClientDisconnected)
            },
        );
    }

    #[test]
    fn memory_limit_counts_from_entry_and_cancels_every_clone() {
        thread_local! {
            static HELD: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
        }
        // What the thread held before the request is not charged to it.
        HELD.set(1_000);
        let context = ExecutionContext::cancellable().with_memory_limit(100, || HELD.get());
        context.enter(|| {
            HELD.set(1_100);
            assert_eq!(Stage::Hydration.check(), Ok(()));
            // A nested phase keeps the origin of the request.
            context.enter(|| {
                HELD.set(1_101);
                assert_eq!(Stage::Scoring.check(), Err(CancelCause::MemoryLimit));
            });
            HELD.set(1_000);
            assert_eq!(Stage::Scoring.check(), Err(CancelCause::MemoryLimit));
        });
        assert_eq!(context.peak_memory(), 101);
        assert_eq!(context.finish(), Err(CancelCause::MemoryLimit));

        // Freeing what others allocated is not a negative use.
        let context = ExecutionContext::cancellable().with_memory_limit(100, || HELD.get());
        context.enter(|| {
            HELD.set(0);
            assert_eq!(Stage::Hydration.check(), Ok(()));
        });
        assert_eq!(context.peak_memory(), 0);
    }

    #[test]
    fn sampled_peak_between_checkpoints_is_compared_at_the_next_checkpoint() {
        thread_local! {
            static HELD_PEAK: std::cell::Cell<i64> = const { std::cell::Cell::new(0) };
        }
        // Re-review2 P1-3: an allocation-heavy stretch (a sort) samples
        // its high-water mark while its temporaries are live, then frees
        // them. The next checkpoint must refuse against the SAMPLED peak
        // even though the heap still live fits the budget again.
        HELD_PEAK.set(0);
        let context = ExecutionContext::cancellable().with_memory_limit(100, || HELD_PEAK.get());
        context.enter(|| {
            HELD_PEAK.set(10);
            assert_eq!(Stage::Aggregation.check(), Ok(()));
            // The stretch peaks far over the budget, sampled live...
            HELD_PEAK.set(500);
            ExecutionContext::sample_active_memory();
            // ...and frees everything before the next checkpoint.
            HELD_PEAK.set(10);
            assert_eq!(context.peak_memory(), 500);
            assert_eq!(
                Stage::Aggregation.check(),
                Err(CancelCause::MemoryLimit),
                "the checkpoint compares the sampled high-water mark, \
                 not the heap still live"
            );
        });
        assert_eq!(context.finish(), Err(CancelCause::MemoryLimit));

        // Deferred service marking is take-once per request.
        let context = ExecutionContext::cancellable();
        assert!(!context.take_pending_served());
        context.mark_pending_served();
        assert!(context.take_pending_served());
        assert!(!context.take_pending_served());
        // Clones share the mark (nested phases of one request).
        context.mark_pending_served();
        assert!(context.clone().take_pending_served());
    }

    #[test]
    fn a_panicking_on_delivered_action_neither_unwinds_commit_nor_skips_peers() {
        let context = ExecutionContext::cancellable();
        context.arm_deferred_delivery();
        let rolled_back = Arc::new(AtomicBool::new(false));
        let after_panic = Arc::new(AtomicBool::new(false));
        let flag = rolled_back.clone();
        context.defer_rollback(move || flag.store(true, Ordering::Relaxed));
        context.defer_on_delivered(|| panic!("on-delivered fixture panic"));
        let flag = after_panic.clone();
        context.defer_on_delivered(move || flag.store(true, Ordering::Relaxed));
        // Must return normally: the poll that obtained the response
        // still settles as delivered.
        context.commit_delivered();
        assert!(
            !rolled_back.load(Ordering::Relaxed),
            "commit discards rollbacks"
        );
        assert!(
            after_panic.load(Ordering::Relaxed),
            "a panicking callback does not skip the remaining callbacks"
        );
    }

    #[test]
    fn commit_delivered_survives_panicking_rollback_destructor() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("rollback destructor fixture panic");
            }
        }
        let context = ExecutionContext::cancellable();
        context.arm_deferred_delivery();
        let payload = PanicOnDrop;
        context.defer_rollback(move || drop(payload));
        let delivered = Arc::new(AtomicBool::new(false));
        let flag = delivered.clone();
        context.defer_on_delivered(move || flag.store(true, Ordering::Relaxed));
        // Discarding the rollbacks drops the closure above; its
        // captured payload panics in Drop. The commit must contain
        // that panic and still run the on-delivered actions.
        context.commit_delivered();
        assert!(
            delivered.load(Ordering::Relaxed),
            "a panicking rollback destructor must not skip on-delivered actions"
        );
    }

    #[test]
    fn rollback_undelivered_survives_panicking_on_delivered_destructor() {
        struct PanicOnDrop;
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                panic!("on-delivered destructor fixture panic");
            }
        }
        let context = ExecutionContext::cancellable();
        context.arm_deferred_delivery();
        let payload = PanicOnDrop;
        context.defer_on_delivered(move || drop(payload));
        let rolled_back = Arc::new(AtomicBool::new(false));
        let flag = rolled_back.clone();
        context.defer_rollback(move || flag.store(true, Ordering::Relaxed));
        // Discarding the on-delivered actions drops the closure
        // above from the rollback path (which runs under Drop, where
        // an unwind would abort). Contain it and run the rollbacks.
        context.rollback_undelivered();
        assert!(
            rolled_back.load(Ordering::Relaxed),
            "a panicking on-delivered destructor must not skip rollbacks"
        );
    }

    /// Fix5 P2 (double panic while discarding): TWO discarded
    /// rollbacks panic in their destructors. Each element must be
    /// destroyed under its own unwind boundary (drained one by one):
    /// a single boundary around the whole vec lets the second panic
    /// fire while the first is unwinding and aborts the process.
    #[test]
    fn commit_delivered_survives_two_panicking_rollback_destructors() {
        struct PanicOnDrop(Arc<AtomicU64>);
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
                panic!("rollback destructor fixture panic");
            }
        }
        let dropped = Arc::new(AtomicU64::new(0));
        let context = ExecutionContext::cancellable();
        context.arm_deferred_delivery();
        for _ in 0..2 {
            let payload = PanicOnDrop(dropped.clone());
            context.defer_rollback(move || drop(payload));
        }
        let delivered = Arc::new(AtomicBool::new(false));
        let flag = delivered.clone();
        context.defer_on_delivered(move || flag.store(true, Ordering::Relaxed));
        context.commit_delivered();
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            2,
            "both panicking destructors must be contained individually"
        );
        assert!(
            delivered.load(Ordering::Relaxed),
            "on-delivered actions must run after both discarded destructors panic"
        );
    }

    /// Fix5 P2 (double panic while discarding, abandon side): two
    /// discarded on-delivered actions panic in their destructors on
    /// the rollback path (under `Drop`, where an abort is fatal).
    #[test]
    fn rollback_undelivered_survives_two_panicking_on_delivered_destructors() {
        struct PanicOnDrop(Arc<AtomicU64>);
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
                panic!("on-delivered destructor fixture panic");
            }
        }
        let dropped = Arc::new(AtomicU64::new(0));
        let context = ExecutionContext::cancellable();
        context.arm_deferred_delivery();
        for _ in 0..2 {
            let payload = PanicOnDrop(dropped.clone());
            context.defer_on_delivered(move || drop(payload));
        }
        let rolled_back = Arc::new(AtomicBool::new(false));
        let flag = rolled_back.clone();
        context.defer_rollback(move || flag.store(true, Ordering::Relaxed));
        context.rollback_undelivered();
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            2,
            "both panicking destructors must be contained individually"
        );
        assert!(
            rolled_back.load(Ordering::Relaxed),
            "rollbacks must run after both discarded destructors panic"
        );
    }

    #[test]
    fn hydration_polls_more_often_than_cheap_stages() {
        let context = ExecutionContext::cancellable();
        context.cancel(CancelCause::ClientDisconnected);
        context.enter(|| {
            assert!(Stage::Hydration.at(64).is_err());
            assert!(Stage::Scoring.at(64).is_ok());
            assert!(Stage::Scoring.at(1024).is_err());
        });
    }

    #[test]
    fn the_earliest_of_the_server_and_query_deadlines_wins() {
        let now = Instant::now();
        let future = now + Duration::from_secs(60);
        let capped = |cap| ExecutionContext::cancellable().with_server_deadline(cap);
        assert_eq!(capped(future).checkpoint(), Ok(()));
        assert_eq!(
            capped(now).with_query_deadline(future).checkpoint(),
            Err(CancelCause::ServerDeadline)
        );
        assert_eq!(
            capped(future).with_query_deadline(now).checkpoint(),
            Err(CancelCause::QueryTimeout)
        );
        // The cap never extends a deadline that is already set.
        assert_eq!(
            ExecutionContext::query_only(now)
                .with_server_deadline(future)
                .checkpoint(),
            Err(CancelCause::QueryTimeout)
        );
    }

    #[test]
    fn checkpoint_reports_the_first_deadline() {
        let now = Instant::now();
        let future = now + Duration::from_secs(60);
        let pending = ExecutionContext::new(future, Some(future));
        assert_eq!(pending.checkpoint(), Ok(()));
        assert_eq!(
            ExecutionContext::new(future, Some(now)).checkpoint(),
            Err(CancelCause::QueryTimeout)
        );
        assert_eq!(
            ExecutionContext::new(now, Some(future)).checkpoint(),
            Err(CancelCause::ServerDeadline)
        );
        assert_eq!(
            ExecutionContext::new(now, None).checkpoint(),
            Err(CancelCause::ServerDeadline)
        );
    }
}

/// Places where a long-running search can hand control back to its caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Expansion,
    Decode,
    Scoring,
    Aggregation,
    Hydration,
}

thread_local! {
    static ACTIVE: std::cell::RefCell<Option<ExecutionContext>> = const { std::cell::RefCell::new(None) };
}

impl Stage {
    /// The common path is one mask and a branch. No clock or TLS access
    /// between polls. Pass a dense offset, never a sparse document id.
    #[inline]
    pub fn at(self, offset: usize) -> Result<(), CancelCause> {
        // Each hydrated document is a disk read, a JSON parse and kilobytes
        // of heap: poll often enough to bound both delay and overshoot.
        let mask = if matches!(self, Self::Hydration) {
            63
        } else {
            1023
        };
        if offset & mask == 0 {
            self.check()?;
        }
        Ok(())
    }

    pub fn check(self) -> Result<(), CancelCause> {
        ACTIVE.with_borrow(|active| {
            if let Some(context) = active {
                context.checkpoint()?;
                context.check_memory()?;
                #[cfg(feature = "test-checkpoints")]
                test_checkpoints::OBSERVER.with_borrow_mut(|observer| {
                    if let Some(observe) = observer {
                        observe(self, context);
                    }
                });
            }
            Ok(())
        })
    }

    /// Stop an infallible, request-local collector. Its partial state
    /// cannot escape the enclosing search's terminal cause check.
    pub fn continuing<T>(self) -> impl FnMut(&T) -> bool {
        let mut offset = 0;
        move |_| {
            let keep = self.at(offset).is_ok();
            offset += 1;
            keep
        }
    }
}

/// Test-only observation on the synchronous search thread. The observer
/// runs just after a successful poll to simulate the worst point to cancel.
#[cfg(feature = "test-checkpoints")]
pub mod test_checkpoints {
    use super::{ExecutionContext, Stage};
    use std::cell::RefCell;

    type Observer = Box<dyn FnMut(Stage, &ExecutionContext)>;
    thread_local! {
        pub(super) static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }

    thread_local! {
        static SETTLE_SIGNAL: RefCell<Option<std::sync::mpsc::Sender<()>>> =
            const { RefCell::new(None) };
    }

    thread_local! {
        static DRAINED_SIGNAL: RefCell<Option<std::sync::mpsc::Sender<()>>> =
            const { RefCell::new(None) };
    }

    /// Test-only: arm a one-shot signal fired when this thread next
    /// attempts a deferred settlement (`take_deferred`, before it
    /// takes the deferred lock). Lets a fixture release a suspended
    /// publisher only once the abandoning settlement is known to be
    /// attempting the lock — with the lock held across publication
    /// the settlement blocks and then runs the registered rollback;
    /// without it the settlement takes the still-empty vecs and the
    /// later registration is lost. Taken at most once per arming.
    pub fn arm_settle_signal(tx: std::sync::mpsc::Sender<()>) {
        SETTLE_SIGNAL.with(|slot| *slot.borrow_mut() = Some(tx));
    }

    pub(super) fn signal_settle_attempt() {
        let tx = SETTLE_SIGNAL.with(|slot| slot.borrow_mut().take());
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }

    /// Test-only: arm a one-shot signal fired when this thread next
    /// completes the deferred drain inside `take_deferred` (vecs
    /// taken, still under the deferred lock). Paired with the
    /// attempt signal and a `deferred_lock_contended_for_test`
    /// probe, a fixture can tell the two orders apart
    /// deterministically: with the publisher holding the deferred
    /// lock the settlement cannot drain, so the probe reports
    /// contention and the publisher is released into the blocked
    /// settlement; without that lock the settlement drains first,
    /// the drained signal fires, and only then is the publisher
    /// released — into a settlement that is already over.
    pub fn arm_drained_signal(tx: std::sync::mpsc::Sender<()>) {
        DRAINED_SIGNAL.with(|slot| *slot.borrow_mut() = Some(tx));
    }

    pub(super) fn signal_drained() {
        let tx = DRAINED_SIGNAL.with(|slot| slot.borrow_mut().take());
        if let Some(tx) = tx {
            let _ = tx.send(());
        }
    }

    pub fn observe<T>(
        observer: impl FnMut(Stage, &ExecutionContext) + 'static,
        run: impl FnOnce() -> T,
    ) -> T {
        struct Reset;
        impl Drop for Reset {
            fn drop(&mut self) {
                OBSERVER.take();
            }
        }
        let _reset = Reset;
        OBSERVER.set(Some(Box::new(observer)));
        run()
    }
}
