//! Request-scoped cooperative cancellation for search execution.

use std::{
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering},
        Arc,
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
