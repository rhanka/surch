//! A shared FIFO admission queue and dedicated blocking search threads.

use std::{
    collections::VecDeque,
    env,
    future::Future,
    num::NonZeroUsize,
    panic::{catch_unwind, AssertUnwindSafe},
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex,
    },
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};

use axum::response::{IntoResponse, Response};
use surch_types::execution::{CancelCause, ExecutionContext};
use tokio::sync::{oneshot, Notify};

use crate::{metrics::SearchExecutorMetrics, state::AppState, OpenSearchError};

const DEFAULT_QUEUE_BYTES: usize = 16 * 1024 * 1024;
/// Heap one search may hold, in bytes; `0` removes the limit. The server can
/// use up to this much per worker (`SURCH_SEARCH_THREADS`) beside its indices.
pub(crate) const MEMORY_LIMIT: &str = "SURCH_SEARCH_MEMORY_LIMIT_BYTES";
/// Above the id lists and bitsets of a broad query on 29 M documents (116 MiB
/// per list of every id, 4 MiB per bitset), far below hydrating them.
const DEFAULT_MEMORY_LIMIT: u64 = 512 * 1024 * 1024;
/// A request that held this much returns its pages to the OS once answered.
/// jemalloc only does so while the arena is in use, and the arena of an idle
/// worker is not: each worker would keep the pages of its largest request.
const PURGE_AFTER_BYTES: u64 = 64 * 1024 * 1024;

/// Longest time one search may run on its worker, in milliseconds; `0` removes
/// the limit. It counts from the start of the execution, like the `timeout` of
/// the request, and the shorter of the two applies.
pub(crate) const MAX_DURATION: &str = "SURCH_SEARCH_MAX_DURATION_MS";
const DEFAULT_MAX_DURATION_MS: u64 = 60_000;

struct Config {
    workers: NonZeroUsize,
    queue_capacity: Option<usize>,
    queue_bytes: usize,
    memory_limit: u64,
    max_duration: Option<Duration>,
}

impl Config {
    fn from_env() -> Self {
        let workers = env_number("SURCH_SEARCH_THREADS").unwrap_or_else(|| {
            // On Linux std uses CPU affinity (including the cpuset) and the
            // effective cgroup CPU quota, rounded down to at least one core.
            thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)
        });
        Self {
            workers,
            queue_capacity: env_number("SURCH_SEARCH_QUEUE_CAPACITY"),
            queue_bytes: env_number("SURCH_SEARCH_QUEUE_BYTES").unwrap_or(DEFAULT_QUEUE_BYTES),
            memory_limit: env_number(MEMORY_LIMIT).unwrap_or(DEFAULT_MEMORY_LIMIT),
            max_duration: max_duration(env_number(MAX_DURATION)),
        }
    }

    /// The token of one request, cancelled past the memory limit.
    fn execution_context(&self) -> ExecutionContext {
        let context = ExecutionContext::cancellable();
        match self.memory_limit {
            0 => context,
            limit => context.with_memory_limit(limit, crate::stats::thread_heap_bytes),
        }
    }

    fn queue_capacity(&self) -> usize {
        self.queue_capacity
            .unwrap_or_else(|| self.workers.get().saturating_mul(2))
    }
}

fn max_duration(millis: Option<u64>) -> Option<Duration> {
    match millis.unwrap_or(DEFAULT_MAX_DURATION_MS) {
        0 => None,
        millis => Some(Duration::from_millis(millis)),
    }
}

pub(crate) fn env_number<T: std::str::FromStr>(name: &str) -> Option<T> {
    env::var(name).ok()?.trim().parse().ok()
}

#[derive(Clone, Copy)]
pub(crate) enum Endpoint {
    Search,
    Count,
    MultiSearch,
    MultiSearchItem,
    Scroll,
}

impl Endpoint {
    fn label(self) -> &'static str {
        match self {
            Self::Search => "_search",
            Self::Count => "_count",
            Self::MultiSearch => "_msearch",
            Self::MultiSearchItem => "_msearch_item",
            Self::Scroll => "scroll",
        }
    }
}

struct Job {
    id: u64,
    request_bytes: usize,
    submitted_at: Instant,
    run: Work,
    batch: Option<Arc<BatchReservation>>,
}

type Work = Box<dyn FnOnce(&Shared, Instant, Option<Arc<BatchReservation>>) + Send>;

pub(crate) struct BatchReservation {
    shared: Arc<Shared>,
    bytes: usize,
}

impl Drop for BatchReservation {
    fn drop(&mut self) {
        let mut queue = self.shared.queue.lock().unwrap();
        queue.batches -= 1;
        queue.reserved_bytes -= self.bytes;
        self.shared.metrics.queue_bytes.decrement(self.bytes as f64);
    }
}

pub(crate) struct BatchItemAdmission {
    pub(crate) use_default_concurrency: bool,
    pub(crate) abandoned: Arc<AtomicBool>,
    pub(crate) reservation: Arc<BatchReservation>,
}

struct Submission {
    id: u64,
    batch: Option<Arc<BatchReservation>>,
}

struct PendingJob<T> {
    context: ExecutionContext,
    /// The payload pairs the result with the worker's success
    /// classification (`response_work`: HTTP status class, or
    /// `Result::is_ok` for typed work). Poll commits deferred
    /// publications only on a classified success (fix3 P1).
    receiver: oneshot::Receiver<(Result<T, OpenSearchError>, bool)>,
    reservation: Option<(Arc<Shared>, u64)>,
}

impl<T> Future for PendingJob<T> {
    type Output = Result<T, OpenSearchError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = std::task::ready!(Pin::new(&mut self.receiver).poll(cx));
        self.reservation = None;
        match result {
            // The response crossed the executor boundary. Commit
            // only a classified success: an `Err` value (converted
            // worker panic, cancellation) or a failure-classified
            // response (e.g. HTTP 500) rolls every deferred
            // publication back instead of consuming it.
            Ok((value, success)) => {
                if success && value.is_ok() {
                    self.context.commit_delivered();
                } else {
                    self.context.rollback_undelivered();
                }
                Poll::Ready(value)
            }
            Err(error) => {
                self.context.rollback_undelivered();
                tracing::error!(%error, "search worker dropped its response");
                Poll::Ready(Err(OpenSearchError::internal_server_error()))
            }
        }
    }
}

impl<T> Drop for PendingJob<T> {
    fn drop(&mut self) {
        if let Some((shared, id)) = self.reservation.take() {
            // No poll ever obtained the response. Record abandonment
            // unconditionally — it lands even when `finish()` already
            // won the CAS (the residual P1-2 window) — and cancel
            // BEFORE closing the receiver. Once the receiver is closed
            // no response can be delivered, so a worker must no longer
            // be able to win `finish()` and commit a scroll rotation
            // whose new id would only exist in the undeliverable
            // response (preexisting P1-2: replaying the old id then
            // answered 404). Cancelling first makes the disconnect
            // visible to every finish arbitration (scroll advance under
            // the registry lock, cache publication, pending-served flush)
            // before delivery becomes impossible; the worker observes the
            // cancellation and rolls its page back under the old id. A
            // worker taking the job concurrently still sees the disconnect,
            // through `checkpoint()` instead of `is_closed()`.
            //
            // If `finish()` already won, cancel loses — the deferred
            // settlement below is then the rollback path: publications
            // the worker already made (scroll successor, cache entry)
            // are undone and the deferred served record discarded, so
            // the old scroll id stays replayable and nothing counts as
            // served for a response nobody read. The settlement takes
            // the deferred lock, which a publishing worker holds across
            // its finish arbitration, abandonment check, publication
            // and rollback registration — so check+publish+register is
            // atomic against this rollback.
            self.context.mark_abandoned();
            self.context.cancel(CancelCause::ClientDisconnected);
            #[cfg(test)]
            pause_before_close_if_armed();
            self.receiver.close();
            self.context.rollback_undelivered();
            shared.cancel_pending(id);
        } else {
            self.receiver.close();
        }
    }
}

/// Test-only suspension point inside `PendingJob::drop`, between
/// recording the cancellation and closing the receiver, armed per
/// thread by [`arm_drop_pause`]. Compiled out of production. The P1-2
/// regression test needs this exact window: the worker is released
/// after the cancel landed but before the close, and must observe the
/// cancellation instead of winning `finish()`.
#[cfg(test)]
pub(crate) struct DropPause {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
thread_local! {
    static DROP_PAUSE: std::cell::RefCell<Option<DropPause>> =
        const { std::cell::RefCell::new(None) };
}

/// Test-only: suspend the next `PendingJob::drop` on this thread between
/// `context.cancel(...)` and `receiver.close()` until `release` fires.
/// The pause is taken at most once per arming.
#[cfg(test)]
pub(crate) fn arm_drop_pause(pause: DropPause) {
    DROP_PAUSE.with(|slot| *slot.borrow_mut() = Some(pause));
}

#[cfg(test)]
fn pause_before_close_if_armed() {
    let pause = DROP_PAUSE.with(|slot| slot.borrow_mut().take());
    if let Some(pause) = pause {
        let _ = pause.entered.send(());
        let _ = pause.release.recv_timeout(Duration::from_secs(10));
    }
}

/// Test-only suspension point inside `ScrollPage::publish_arbitrated`,
/// after the `finish()` CAS won and before the old scroll id is
/// removed, armed per thread by [`arm_publish_pause`]. Compiled out of
/// production. The residual P1-2 window (finish wins, then the handler
/// is abandoned before any poll reads the response) needs exactly
/// this suspension: the CAS outcome is already `COMPLETED` while the
/// rotation has not happened yet.
#[cfg(test)]
pub(crate) struct PublishPause {
    entered: std::sync::mpsc::Sender<()>,
    release: std::sync::mpsc::Receiver<()>,
}

#[cfg(test)]
thread_local! {
    static PUBLISH_PAUSE: std::cell::RefCell<Option<PublishPause>> =
        const { std::cell::RefCell::new(None) };
}

/// Test-only: suspend the next arbitrated scroll publication on this
/// thread right after its winning `finish()` until `release` fires.
/// The pause is taken at most once per arming.
#[cfg(test)]
pub(crate) fn arm_publish_pause(pause: PublishPause) {
    PUBLISH_PAUSE.with(|slot| *slot.borrow_mut() = Some(pause));
}

#[cfg(test)]
pub(crate) fn pause_after_finish_if_armed() {
    let pause = PUBLISH_PAUSE.with(|slot| slot.borrow_mut().take());
    if let Some(pause) = pause {
        let _ = pause.entered.send(());
        let _ = pause.release.recv_timeout(Duration::from_secs(10));
    }
}

// Test-only suspension point inside `search_cache_put`, after the
// abandonment check passed and before the insertion and rollback
// registration, armed per thread by `arm_cache_pause`. Suspending
// the worker HERE — inside the deferred-lock region, past the check
// — is what proves the lock: an abandonment settling meanwhile must
// block on the deferred lock and then run the registered rollback,
// so the entry cannot survive. Without the lock the settlement
// would take the still-empty deferred vecs and the released worker
// would publish an entry nobody rolls back.
#[cfg(test)]
thread_local! {
    static CACHE_PAUSE: std::cell::RefCell<Option<PublishPause>> =
        const { std::cell::RefCell::new(None) };
}

/// Test-only: suspend the next cache publication on this thread right
/// after its abandonment check until `release` fires. Taken at most
/// once per arming.
#[cfg(test)]
pub(crate) fn arm_cache_pause(pause: PublishPause) {
    CACHE_PAUSE.with(|slot| *slot.borrow_mut() = Some(pause));
}

#[cfg(test)]
pub(crate) fn pause_after_abandoned_check_if_armed() {
    let pause = CACHE_PAUSE.with(|slot| slot.borrow_mut().take());
    if let Some(pause) = pause {
        let _ = pause.entered.send(());
        let _ = pause.release.recv_timeout(Duration::from_secs(10));
    }
}

#[derive(Default)]
struct Queue {
    /// Jobs with a worker slot reserved, even if the worker has yet to wake.
    ready: VecDeque<Job>,
    waiting: VecDeque<Job>,
    /// Queued unit jobs plus envelopes through the end of child execution.
    reserved_bytes: usize,
    batches: usize,
    next_id: u64,
    active: usize,
    started_workers: usize,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    work_available: Condvar,
    slot_available: Notify,
    metrics: SearchExecutorMetrics,
    max_duration: Option<Duration>,
}

pub(crate) struct SearchExecutor {
    config: Config,
    shared: Arc<Shared>,
}

impl SearchExecutor {
    pub(crate) fn from_env() -> Self {
        Self::new(Config::from_env())
    }

    fn new(config: Config) -> Self {
        let metrics = SearchExecutorMetrics::new();
        metrics.workers.increment(config.workers.get() as f64);
        metrics
            .queue_capacity
            .increment(config.queue_capacity() as f64);
        let max_duration = config.max_duration;
        Self {
            config,
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue::default()),
                work_available: Condvar::new(),
                slot_available: Notify::new(),
                metrics,
                max_duration,
            }),
        }
    }

    pub(crate) fn default_msearch_concurrency(&self) -> usize {
        self.config.workers.get().min(10)
    }

    #[cfg(test)]
    pub(crate) fn job_count(&self) -> usize {
        let queue = self.shared.queue.lock().unwrap();
        queue.active + queue.ready.len() + queue.waiting.len()
    }

    fn try_submit(
        &self,
        endpoint: Endpoint,
        job: &mut Option<Job>,
        wait_for_child_slot: bool,
    ) -> Result<Option<Submission>, OpenSearchError> {
        let submitted_at = Instant::now();
        let request_bytes = job.as_ref().unwrap().request_bytes;
        let mut queue = self.shared.queue.lock().unwrap();
        let occupied = queue.active + queue.ready.len();
        let workers = self.config.workers.get();
        let needs_to_wait = occupied == workers;
        let capacity = self.config.queue_capacity();
        let batch_capacity = capacity.saturating_sub(1);
        let is_envelope = matches!(endpoint, Endpoint::MultiSearch);
        let wait_capacity = if is_envelope || matches!(endpoint, Endpoint::MultiSearchItem) {
            batch_capacity
        } else {
            capacity
        };
        if needs_to_wait && queue.waiting.len() >= wait_capacity {
            // Default-concurrency children can retry. Their parent already holds
            // a count and byte reservation, and contributes at most ten waiters.
            if wait_for_child_slot {
                return Ok(None);
            }
            return Err(reject(
                endpoint,
                "queue_full",
                format!("queue capacity [{capacity}]"),
            ));
        }
        if is_envelope && queue.batches >= workers.saturating_add(batch_capacity) {
            return Err(reject(
                endpoint,
                "queue_full",
                format!("queue capacity [{capacity}]"),
            ));
        }
        if (needs_to_wait || is_envelope)
            && request_bytes > self.config.queue_bytes - queue.reserved_bytes
        {
            return Err(reject(
                endpoint,
                "queue_bytes",
                format!("queue byte budget [{}] bytes", self.config.queue_bytes),
            ));
        }
        if !needs_to_wait && occupied == queue.started_workers {
            // Start on demand so an idle router does not allocate a thread per CPU.
            let shared = Arc::clone(&self.shared);
            thread::Builder::new()
                .name(format!("surch-search-{}", queue.started_workers))
                .spawn(move || worker(&shared))
                .map_err(|error| {
                    tracing::error!(%error, "could not start search worker");
                    record_item_admission(endpoint, "rejected");
                    OpenSearchError::internal_server_error()
                })?;
            queue.started_workers += 1;
        }

        let id = queue.next_id;
        queue.next_id = id.wrapping_add(1);
        let mut job = job.take().unwrap();
        job.id = id;
        job.submitted_at = submitted_at;
        if needs_to_wait || is_envelope {
            queue.reserved_bytes += request_bytes;
            self.shared
                .metrics
                .queue_bytes
                .increment(request_bytes as f64);
        }
        let batch = is_envelope.then(|| {
            queue.batches += 1;
            Arc::new(BatchReservation {
                shared: Arc::clone(&self.shared),
                bytes: request_bytes,
            })
        });
        if is_envelope {
            job.batch.clone_from(&batch);
        }
        if needs_to_wait {
            queue.waiting.push_back(job);
            self.shared.metrics.queue_depth.increment(1.0);
        } else {
            queue.ready.push_back(job);
            self.shared.work_available.notify_one();
        }
        record_item_admission(endpoint, "admitted");
        Ok(Some(Submission { id, batch }))
    }

    #[cfg(test)]
    fn submit(
        &self,
        endpoint: Endpoint,
        request_bytes: usize,
        work: Box<dyn FnOnce(&ExecutionContext) -> Response + Send>,
    ) -> Result<PendingJob<Response>, OpenSearchError> {
        let (job, mut pending) = prepare_job(
            self.config.execution_context(),
            endpoint,
            request_bytes,
            None,
            response_work(work),
        );
        let submission = self.try_submit(endpoint, &mut Some(job), false)?.unwrap();
        pending.reservation = Some((Arc::clone(&self.shared), submission.id));
        Ok(pending)
    }
}

fn reject(endpoint: Endpoint, reason: &'static str, limit: String) -> OpenSearchError {
    metrics::counter!("surch_search_rejected_total", "endpoint" => endpoint.label(), "reason" => reason)
        .increment(1);
    record_item_admission(endpoint, "rejected");
    OpenSearchError::search_rejected(&limit)
}

fn cause_label(cause: CancelCause) -> &'static str {
    match cause {
        CancelCause::ClientDisconnected => "client_disconnected",
        CancelCause::ServerDeadline => "server_deadline",
        CancelCause::QueryTimeout => "query_timeout",
        CancelCause::MemoryLimit => "memory_limit",
    }
}

fn record_item_admission(endpoint: Endpoint, outcome: &'static str) {
    if matches!(endpoint, Endpoint::MultiSearchItem) {
        metrics::counter!("surch_msearch_items_total", "endpoint" => "_msearch", "outcome" => outcome)
            .increment(1);
    }
}

impl Drop for SearchExecutor {
    fn drop(&mut self) {
        // Workers own only Shared. Once the owner goes away, drain accepted
        // jobs and exit without blocking the thread dropping the last owner.
        let mut queue = self.shared.queue.lock().unwrap();
        queue.closed = true;
        self.shared
            .metrics
            .workers
            .decrement(self.config.workers.get() as f64);
        self.shared
            .metrics
            .queue_capacity
            .decrement(self.config.queue_capacity() as f64);
        self.shared.work_available.notify_all();
    }
}

impl Shared {
    fn next_job(&self) -> Option<Job> {
        let queue = self.queue.lock().unwrap();
        let mut queue = self
            .work_available
            .wait_while(queue, |queue| queue.ready.is_empty() && !queue.closed)
            .unwrap();
        let job = queue.ready.pop_front()?;
        queue.active += 1;
        self.metrics.active.increment(1.0);
        Some(job)
    }

    fn finish_job(&self) {
        let mut queue = self.queue.lock().unwrap();
        queue.active -= 1;
        self.metrics.active.decrement(1.0);
        self.promote_waiting(&mut queue);
        drop(queue);
        self.slot_available.notify_waiters();
    }

    fn promote_waiting(&self, queue: &mut Queue) {
        if let Some(next) = self.remove_waiting(queue, 0) {
            queue.ready.push_back(next);
            self.work_available.notify_one();
        }
    }

    fn cancel_pending(&self, id: u64) {
        let removed = {
            let mut queue = self.queue.lock().unwrap();
            if let Some(position) = queue.waiting.iter().position(|job| job.id == id) {
                self.remove_waiting(&mut queue, position)
            } else if let Some(position) = queue.ready.iter().position(|job| job.id == id) {
                let removed = queue.ready.remove(position);
                self.promote_waiting(&mut queue);
                removed
            } else {
                None
            }
        };
        if removed.is_some() {
            self.slot_available.notify_waiters();
        }
        // The job may own the last AppState. Drop it outside the queue lock.
        drop(removed);
    }

    fn remove_waiting(&self, queue: &mut Queue, position: usize) -> Option<Job> {
        let job = queue.waiting.remove(position)?;
        self.metrics.queue_depth.decrement(1.0);
        if job.batch.is_none() {
            queue.reserved_bytes -= job.request_bytes;
            self.metrics.queue_bytes.decrement(job.request_bytes as f64);
        }
        Some(job)
    }
}

fn worker(shared: &Shared) {
    while let Some(job) = shared.next_job() {
        (job.run)(shared, job.submitted_at, job.batch);
    }
}

fn prepare_job<T: Send + 'static>(
    pending_context: ExecutionContext,
    endpoint: Endpoint,
    request_bytes: usize,
    batch_item: Option<BatchItemAdmission>,
    work: impl FnOnce(&ExecutionContext) -> (Result<T, OpenSearchError>, bool) + Send + 'static,
) -> (Job, PendingJob<T>) {
    pending_context.arm_deferred_delivery();
    let (result, receiver) = oneshot::channel();
    let context = pending_context.clone();
    let executed = pending_context.clone();
    let (abandoned, batch) = batch_item
        .map(|item| (item.abandoned, item.reservation))
        .unzip();
    let run: Work = Box::new(move |shared, submitted_at, batch| {
        let started = Instant::now();
        let deadline = shared
            .max_duration
            .and_then(|max_duration| started.checked_add(max_duration));
        let context = match deadline {
            Some(deadline) => context.with_server_deadline(deadline),
            None => context,
        };
        let mut skipped = false;
        let run = || {
            // Dropping the closure also runs user destructors. Keep this
            // inside the same unwind boundary as running the job.
            if result.is_closed() || abandoned.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                skipped = true;
                drop(work);
                return (Err(CancelCause::ClientDisconnected.into()), false);
            }
            if let Err(cause) = context.checkpoint() {
                skipped = cause == CancelCause::ClientDisconnected;
                return (Err(cause.into()), false);
            }
            let result = if matches!(endpoint, Endpoint::Count | Endpoint::MultiSearch) {
                context.enter(|| work(&context))
            } else {
                work(&context)
            };
            // The search boundary alone translates a query timeout to
            // a flagged partial response. Queue time contributes only to took.
            match context.finish() {
                Ok(()) | Err(CancelCause::QueryTimeout) => result,
                Err(cause) => {
                    metrics::counter!("surch_search_cancelled_total", "cause" => cause_label(cause))
                        .increment(1);
                    (Err(cause.into()), false)
                }
            }
        };
        let ((value, success), outcome) = match catch_unwind(AssertUnwindSafe(run)) {
            Ok((value, true)) => ((value, true), "success"),
            Ok((value, false)) => ((value, false), "error"),
            Err(panic) => ((Err(crate::panic_error(panic)), false), "panic"),
        };
        drop(batch);
        if skipped && outcome != "panic" {
            shared.finish_job();
            let _ = result.send((value, success));
            return;
        }
        let elapsed = started.elapsed();
        shared
            .metrics
            .queue_wait
            .record((started - submitted_at).as_secs_f64());
        metrics::histogram!("surch_search_execution_seconds", "endpoint" => endpoint.label(), "outcome" => outcome)
            .record(elapsed.as_secs_f64());
        metrics::counter!("surch_search_executor_completed_total", "outcome" => outcome)
            .increment(1);
        if executed.peak_memory() < PURGE_AFTER_BYTES {
            shared.finish_job();
            let _ = result.send((value, success));
            return;
        }
        // The request's own memory is freed by now, whatever its outcome.
        // Answer first: only this worker waits for the purge, and it keeps its
        // slot so that the next request goes to a worker that is free.
        let _ = result.send((value, success));
        let purge = Instant::now();
        crate::stats::purge_thread_arena();
        metrics::histogram!("surch_search_purge_seconds").record(purge.elapsed().as_secs_f64());
        shared.finish_job();
    });
    (
        Job {
            id: 0,
            request_bytes,
            submitted_at: Instant::now(),
            run,
            batch,
        },
        PendingJob {
            context: pending_context,
            receiver,
            reservation: None,
        },
    )
}

fn response_work(
    work: impl FnOnce(&ExecutionContext) -> Response,
) -> impl FnOnce(&ExecutionContext) -> (Result<Response, OpenSearchError>, bool) {
    move |context| {
        let response = work(context);
        let success = response.status().is_success();
        (Ok(response), success)
    }
}

pub(crate) async fn execute(
    state: AppState,
    endpoint: Endpoint,
    request_bytes: usize,
    work: impl FnOnce(AppState, &ExecutionContext) -> Response + Send + 'static,
) -> Response {
    let span = tracing::Span::current();
    let worker_state = state.for_bounded_search();
    execute_job(
        &state,
        endpoint,
        request_bytes,
        None,
        response_work(move |context| span.in_scope(|| work(worker_state, context))),
    )
    .await
    .map(|(response, _)| response)
    .unwrap_or_else(IntoResponse::into_response)
}

pub(crate) async fn execute_msearch_envelope<T: Send + 'static>(
    state: &AppState,
    request_bytes: usize,
    work: impl FnOnce(&ExecutionContext) -> Result<T, OpenSearchError> + Send + 'static,
) -> Result<(T, Arc<BatchReservation>), OpenSearchError> {
    let (value, batch) =
        execute_search_work(state, Endpoint::MultiSearch, request_bytes, None, work).await?;
    Ok((value, batch.expect("admitted envelope has a reservation")))
}

pub(crate) async fn execute_msearch_item<T: Send + 'static>(
    state: &AppState,
    admission: BatchItemAdmission,
    work: impl FnOnce(&ExecutionContext) -> Result<T, OpenSearchError> + Send + 'static,
) -> Result<T, OpenSearchError> {
    execute_search_work(state, Endpoint::MultiSearchItem, 0, Some(admission), work)
        .await
        .map(|(value, _)| value)
}

async fn execute_search_work<T: Send + 'static>(
    state: &AppState,
    endpoint: Endpoint,
    request_bytes: usize,
    batch_item: Option<BatchItemAdmission>,
    work: impl FnOnce(&ExecutionContext) -> Result<T, OpenSearchError> + Send + 'static,
) -> Result<(T, Option<Arc<BatchReservation>>), OpenSearchError> {
    let span = tracing::Span::current();
    execute_job(state, endpoint, request_bytes, batch_item, move |context| {
        let result = span.in_scope(|| work(context));
        let success = result.is_ok();
        (result, success)
    })
    .await
}

async fn execute_job<T: Send + 'static>(
    state: &AppState,
    endpoint: Endpoint,
    request_bytes: usize,
    batch_item: Option<BatchItemAdmission>,
    work: impl FnOnce(&ExecutionContext) -> (Result<T, OpenSearchError>, bool) + Send + 'static,
) -> Result<(T, Option<Arc<BatchReservation>>), OpenSearchError> {
    let executor = state.search_executor();
    let wait_for_child_slot = executor.config.queue_capacity() > 0
        && batch_item
            .as_ref()
            .is_some_and(|item| item.use_default_concurrency);
    let (job, mut pending) = prepare_job(
        executor.config.execution_context(),
        endpoint,
        request_bytes,
        batch_item,
        work,
    );
    let mut job = Some(job);
    loop {
        // notify_waiters also wakes a Notified created before its first poll.
        let slot_available = wait_for_child_slot.then(|| executor.shared.slot_available.notified());
        if let Some(submission) = executor.try_submit(endpoint, &mut job, wait_for_child_slot)? {
            pending.reservation = Some((Arc::clone(&executor.shared), submission.id));
            return Ok((pending.await?, submission.batch));
        }
        slot_available
            .expect("only children with a reserved envelope can wait outside the queue")
            .await;
    }
}

#[cfg(test)]
mod tests;
