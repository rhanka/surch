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
use surch_types::execution::ExecutionContext;
use tokio::sync::{oneshot, Notify};

use crate::{metrics::SearchExecutorMetrics, state::AppState, OpenSearchError};

// The context carries the ceiling now. Enforcement belongs to the follow-up
// cancellation checkpoints and HTTP timeout handling.
const SERVER_CEILING: Duration = Duration::from_secs(5);
const DEFAULT_QUEUE_BYTES: usize = 16 * 1024 * 1024;

struct Config {
    workers: NonZeroUsize,
    queue_capacity: Option<usize>,
    queue_bytes: usize,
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
        }
    }

    fn queue_capacity(&self) -> usize {
        self.queue_capacity
            .unwrap_or_else(|| self.workers.get().saturating_mul(2))
    }
}

fn env_number<T: std::str::FromStr>(name: &str) -> Option<T> {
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
}

type Work = Box<dyn FnOnce(&Shared, Instant) + Send>;

pub(crate) struct BatchItemAdmission {
    pub(crate) use_default_concurrency: bool,
    pub(crate) abandoned: Arc<AtomicBool>,
}

struct PendingJob<T> {
    receiver: oneshot::Receiver<Result<T, OpenSearchError>>,
    reservation: Option<(Arc<Shared>, u64)>,
}

impl<T> Future for PendingJob<T> {
    type Output = Result<T, OpenSearchError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = std::task::ready!(Pin::new(&mut self.receiver).poll(cx));
        self.reservation = None;
        Poll::Ready(result.unwrap_or_else(|error| {
            tracing::error!(%error, "search worker dropped its response");
            Err(OpenSearchError::internal_server_error())
        }))
    }
}

impl<T> Drop for PendingJob<T> {
    fn drop(&mut self) {
        // Close first so a worker taking the job concurrently sees the disconnect.
        self.receiver.close();
        if let Some((shared, id)) = self.reservation.take() {
            shared.cancel_pending(id);
        }
    }
}

#[derive(Default)]
struct Queue {
    /// Jobs with a worker slot reserved, even if the worker has yet to wake.
    ready: VecDeque<Job>,
    waiting: VecDeque<Job>,
    waiting_bytes: usize,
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
        Self {
            config,
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue::default()),
                work_available: Condvar::new(),
                slot_available: Notify::new(),
                metrics,
            }),
        }
    }

    pub(crate) fn default_msearch_concurrency(&self) -> usize {
        self.config.workers.get().min(10)
    }

    fn try_submit(
        &self,
        endpoint: Endpoint,
        job: &mut Option<Job>,
        reserve_unit_slot: bool,
    ) -> Result<Option<u64>, OpenSearchError> {
        let submitted_at = Instant::now();
        let request_bytes = job.as_ref().unwrap().request_bytes;
        let mut queue = self.shared.queue.lock().unwrap();
        let occupied = queue.active + queue.ready.len();
        let needs_to_wait = occupied == self.config.workers.get();
        if needs_to_wait {
            let capacity = self.config.queue_capacity();
            if !reserve_unit_slot && queue.waiting.len() == capacity {
                return Err(reject(
                    endpoint,
                    "queue_full",
                    format!("queue capacity [{capacity}]"),
                ));
            }
            if request_bytes > self.config.queue_bytes - queue.waiting_bytes {
                return Err(reject(
                    endpoint,
                    "queue_bytes",
                    format!("queue byte budget [{}] bytes", self.config.queue_bytes),
                ));
            }
            // Envelopes and their children share the batch side of the queue.
            // Leave one waiting slot for unit requests.
            if reserve_unit_slot && queue.waiting.len() >= capacity - 1 {
                return Ok(None);
            }
        } else if occupied == queue.started_workers {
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
        if needs_to_wait {
            queue.waiting_bytes += request_bytes;
            queue.waiting.push_back(job);
            self.shared.metrics.queue_depth.increment(1.0);
            self.shared
                .metrics
                .queue_bytes
                .increment(request_bytes as f64);
        } else {
            queue.ready.push_back(job);
            self.shared.work_available.notify_one();
        }
        record_item_admission(endpoint, "admitted");
        Ok(Some(id))
    }

    #[cfg(test)]
    fn submit(
        &self,
        endpoint: Endpoint,
        request_bytes: usize,
        work: Box<dyn FnOnce(&ExecutionContext) -> Response + Send>,
    ) -> Result<PendingJob<Response>, OpenSearchError> {
        let (job, mut pending) = prepare_job(endpoint, request_bytes, None, response_work(work));
        let id = self.try_submit(endpoint, &mut Some(job), false)?.unwrap();
        pending.reservation = Some((Arc::clone(&self.shared), id));
        Ok(pending)
    }
}

fn reject(endpoint: Endpoint, reason: &'static str, limit: String) -> OpenSearchError {
    metrics::counter!("surch_search_rejected_total", "endpoint" => endpoint.label(), "reason" => reason)
        .increment(1);
    record_item_admission(endpoint, "rejected");
    OpenSearchError::search_rejected(&limit)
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
        queue.waiting_bytes -= job.request_bytes;
        self.metrics.queue_depth.decrement(1.0);
        self.metrics.queue_bytes.decrement(job.request_bytes as f64);
        Some(job)
    }
}

fn worker(shared: &Shared) {
    while let Some(job) = shared.next_job() {
        (job.run)(shared, job.submitted_at);
    }
}

fn prepare_job<T: Send + 'static>(
    endpoint: Endpoint,
    request_bytes: usize,
    batch_item: Option<BatchItemAdmission>,
    work: impl FnOnce(&ExecutionContext) -> (Result<T, OpenSearchError>, bool) + Send + 'static,
) -> (Job, PendingJob<T>) {
    let (result, receiver) = oneshot::channel();
    let run: Work = Box::new(move |shared, submitted_at| {
        let started = Instant::now();
        if result.is_closed()
            || batch_item.is_some_and(|item| item.abandoned.load(Ordering::Acquire))
        {
            shared.finish_job();
            return;
        }
        let context = ExecutionContext::new(submitted_at + SERVER_CEILING, None);
        let (value, outcome) = match catch_unwind(AssertUnwindSafe(|| work(&context))) {
            Ok((value, true)) => (value, "success"),
            Ok((value, false)) => (value, "error"),
            Err(panic) => (Err(crate::panic_error(panic)), "panic"),
        };
        context.try_complete();
        let elapsed = started.elapsed();
        shared
            .metrics
            .queue_wait
            .record((started - submitted_at).as_secs_f64());
        metrics::histogram!("surch_search_execution_seconds", "endpoint" => endpoint.label(), "outcome" => outcome)
            .record(elapsed.as_secs_f64());
        metrics::counter!("surch_search_executor_completed_total", "outcome" => outcome)
            .increment(1);
        shared.finish_job();
        let _ = result.send(value);
    });
    (
        Job {
            id: 0,
            request_bytes,
            submitted_at: Instant::now(),
            run,
        },
        PendingJob {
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
    .unwrap_or_else(IntoResponse::into_response)
}

pub(crate) async fn execute_search_work<T: Send + 'static>(
    state: &AppState,
    endpoint: Endpoint,
    request_bytes: usize,
    batch_item: Option<BatchItemAdmission>,
    work: impl FnOnce(&ExecutionContext) -> Result<T, OpenSearchError> + Send + 'static,
) -> Result<T, OpenSearchError> {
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
) -> Result<T, OpenSearchError> {
    let executor = state.search_executor();
    let reserve_unit_slot = matches!(endpoint, Endpoint::MultiSearch | Endpoint::MultiSearchItem)
        && executor.config.queue_capacity.is_none();
    let use_default_concurrency = batch_item
        .as_ref()
        .is_none_or(|item| item.use_default_concurrency);
    let (job, mut pending) = prepare_job(endpoint, request_bytes, batch_item, work);
    let mut job = Some(job);
    loop {
        // notify_waiters also wakes a Notified created before its first poll.
        let slot_available = reserve_unit_slot.then(|| executor.shared.slot_available.notified());
        if let Some(id) = executor.try_submit(endpoint, &mut job, reserve_unit_slot)? {
            pending.reservation = Some((Arc::clone(&executor.shared), id));
            return pending.await;
        }
        if !use_default_concurrency {
            return Err(reject(
                endpoint,
                "queue_full",
                format!("queue capacity [{}]", executor.config.queue_capacity()),
            ));
        }
        slot_available
            .expect("only batch jobs with a reserved unit slot can wait")
            .await;
    }
}

#[cfg(test)]
mod tests;
