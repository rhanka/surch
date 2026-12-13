//! A shared FIFO admission queue and dedicated blocking search threads.

use std::{
    collections::VecDeque,
    env,
    future::Future,
    num::NonZeroUsize,
    panic::{catch_unwind, AssertUnwindSafe},
    pin::Pin,
    sync::{Arc, Condvar, Mutex},
    task::{Context, Poll},
    thread,
    time::{Duration, Instant},
};

use axum::response::{IntoResponse, Response};
use surch_types::execution::ExecutionContext;
use tokio::sync::oneshot;

use crate::{metrics::SearchExecutorMetrics, state::AppState, OpenSearchError};

// The context carries the ceiling now. Enforcement belongs to the follow-up
// cancellation checkpoints and HTTP timeout handling.
const SERVER_CEILING: Duration = Duration::from_secs(5);
const DEFAULT_QUEUE_BYTES: usize = 16 * 1024 * 1024;

struct Config {
    workers: NonZeroUsize,
    queue_capacity: usize,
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
            queue_capacity: env_number("SURCH_SEARCH_QUEUE_CAPACITY")
                .unwrap_or_else(|| workers.get().saturating_mul(2)),
            queue_bytes: env_number("SURCH_SEARCH_QUEUE_BYTES").unwrap_or(DEFAULT_QUEUE_BYTES),
        }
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
    Scroll,
}

impl Endpoint {
    fn label(self) -> &'static str {
        match self {
            Self::Search => "_search",
            Self::Count => "_count",
            Self::MultiSearch => "_msearch",
            Self::Scroll => "scroll",
        }
    }
}

type Work = Box<dyn FnOnce(&ExecutionContext) -> Response + Send>;

struct Job {
    endpoint: Endpoint,
    submitted_at: Instant,
    request_bytes: usize,
    context: ExecutionContext,
    work: Work,
    result: oneshot::Sender<Response>,
}

struct PendingJob {
    receiver: oneshot::Receiver<Response>,
    waiting: Option<(Arc<Shared>, u64)>,
}

impl Future for PendingJob {
    type Output = Result<Response, oneshot::error::RecvError>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let result = Pin::new(&mut self.receiver).poll(cx);
        if result.is_ready() {
            self.waiting = None;
        }
        result
    }
}

impl Drop for PendingJob {
    fn drop(&mut self) {
        // Close first so a worker taking the job concurrently sees the disconnect.
        self.receiver.close();
        if let Some((shared, id)) = self.waiting.take() {
            let removed = {
                let mut queue = shared.queue.lock().unwrap();
                let position = queue
                    .waiting
                    .iter()
                    .position(|(waiting_id, _)| *waiting_id == id);
                position.and_then(|position| shared.remove_waiting(&mut queue, position))
            };
            // The job may own the last AppState. Drop it outside the queue lock.
            drop(removed);
        }
    }
}

#[derive(Default)]
struct Queue {
    /// Jobs with a worker slot reserved, even if the worker has yet to wake.
    ready: VecDeque<Job>,
    waiting: VecDeque<(u64, Job)>,
    waiting_bytes: usize,
    next_waiting_id: u64,
    active: usize,
    started_workers: usize,
    closed: bool,
}

struct Shared {
    queue: Mutex<Queue>,
    work_available: Condvar,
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
            .increment(config.queue_capacity as f64);
        Self {
            config,
            shared: Arc::new(Shared {
                queue: Mutex::new(Queue::default()),
                work_available: Condvar::new(),
                metrics,
            }),
        }
    }

    fn submit(
        &self,
        endpoint: Endpoint,
        request_bytes: usize,
        work: Work,
    ) -> Result<PendingJob, OpenSearchError> {
        let submitted_at = Instant::now();
        let mut queue = self.shared.queue.lock().unwrap();
        let occupied = queue.active + queue.ready.len();
        let needs_to_wait = occupied == self.config.workers.get();
        if needs_to_wait {
            let rejection = if queue.waiting.len() == self.config.queue_capacity {
                Some((
                    "queue_full",
                    format!("queue capacity [{}]", self.config.queue_capacity),
                ))
            } else if request_bytes > self.config.queue_bytes - queue.waiting_bytes {
                Some((
                    "queue_bytes",
                    format!("queue byte budget [{}] bytes", self.config.queue_bytes),
                ))
            } else {
                None
            };
            if let Some((reason, limit)) = rejection {
                metrics::counter!("surch_search_rejected_total", "endpoint" => endpoint.label(), "reason" => reason)
                    .increment(1);
                return Err(OpenSearchError::search_rejected(&limit));
            }
        } else if occupied == queue.started_workers {
            // Start on demand so an idle router does not allocate a thread per CPU.
            let shared = Arc::clone(&self.shared);
            thread::Builder::new()
                .name(format!("surch-search-{}", queue.started_workers))
                .spawn(move || worker(&shared))
                .map_err(|error| {
                    tracing::error!(%error, "could not start search worker");
                    OpenSearchError::internal_server_error()
                })?;
            queue.started_workers += 1;
        }

        let (result, receiver) = oneshot::channel();
        let job = Job {
            endpoint,
            submitted_at,
            request_bytes,
            context: ExecutionContext::new(submitted_at + SERVER_CEILING, None),
            work,
            result,
        };
        let waiting = if needs_to_wait {
            let id = queue.next_waiting_id;
            queue.next_waiting_id = id.wrapping_add(1);
            queue.waiting_bytes += request_bytes;
            queue.waiting.push_back((id, job));
            self.shared.metrics.queue_depth.increment(1.0);
            self.shared
                .metrics
                .queue_bytes
                .increment(request_bytes as f64);
            Some((Arc::clone(&self.shared), id))
        } else {
            queue.ready.push_back(job);
            self.shared.work_available.notify_one();
            None
        };
        Ok(PendingJob { receiver, waiting })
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
            .decrement(self.config.queue_capacity as f64);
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
        if let Some(next) = self.remove_waiting(&mut queue, 0) {
            queue.ready.push_back(next);
            self.work_available.notify_one();
        }
    }

    fn remove_waiting(&self, queue: &mut Queue, position: usize) -> Option<Job> {
        let (_, job) = queue.waiting.remove(position)?;
        queue.waiting_bytes -= job.request_bytes;
        self.metrics.queue_depth.decrement(1.0);
        self.metrics.queue_bytes.decrement(job.request_bytes as f64);
        Some(job)
    }
}

fn worker(shared: &Shared) {
    while let Some(job) = shared.next_job() {
        let Job {
            endpoint,
            submitted_at,
            context,
            work,
            result,
            ..
        } = job;
        let started = Instant::now();
        if result.is_closed() {
            shared.finish_job();
            continue;
        }
        let (response, outcome) = match catch_unwind(AssertUnwindSafe(|| work(&context))) {
            Ok(response) => {
                let outcome = if response.status().is_success() {
                    "success"
                } else {
                    "error"
                };
                (response, outcome)
            }
            Err(panic) => (crate::panic_response(panic), "panic"),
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
        let _ = result.send(response);
    }
}

pub(crate) async fn execute(
    state: AppState,
    endpoint: Endpoint,
    request_bytes: usize,
    work: impl FnOnce(AppState, &ExecutionContext) -> Response + Send + 'static,
) -> Response {
    let worker_state = state.for_bounded_search();
    let span = tracing::Span::current();
    let result = state.search_executor().submit(
        endpoint,
        request_bytes,
        Box::new(move |context| span.in_scope(|| work(worker_state, context))),
    );
    match result {
        Ok(receiver) => receiver.await.unwrap_or_else(|error| {
            tracing::error!(%error, "search worker dropped its response");
            OpenSearchError::internal_server_error().into_response()
        }),
        Err(error) => error.into_response(),
    }
}

#[cfg(test)]
mod tests;
