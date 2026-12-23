//! Bounded admission of `_bulk` requests.
//!
//! Modeled on [`crate::search_executor`]: a fixed number of requests are
//! applied at once, the next ones wait in a FIFO queue, and a request is
//! rejected only when all slots are taken and the queue is past its capacity
//! or its byte budget. An idle server admits any request.
//!
//! The work itself stays on Tokio's blocking pool, so that a semaphore, which
//! is fair, is enough: there are no threads to manage here. A request dropped
//! while it waits leaves the queue; one being applied keeps its slot until it
//! is done, whether or not its client is still there.

use std::{
    num::NonZeroUsize,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    thread,
    time::Instant,
};

use tokio::sync::{OwnedSemaphorePermit, Semaphore};

use crate::{metrics::BulkExecutorMetrics, search_executor::env_number};

/// `thread_pool.write.queue_size` of Elasticsearch 8. A rejection costs its
/// client one of a few attempts, so waiting is the rule.
const DEFAULT_QUEUE_CAPACITY: usize = 10_000;

/// Sixteen bodies of the largest size the routes accept, or about a thousand
/// of the usual size of a few hundred documents.
const DEFAULT_QUEUE_BYTES: usize = 256 * 1024 * 1024;

struct Config {
    workers: NonZeroUsize,
    queue_capacity: usize,
    queue_bytes: usize,
}

impl Config {
    fn from_env() -> Self {
        Self {
            workers: env_number("SURCH_BULK_THREADS")
                .unwrap_or_else(|| thread::available_parallelism().unwrap_or(NonZeroUsize::MIN)),
            queue_capacity: env_number("SURCH_BULK_QUEUE_CAPACITY")
                .unwrap_or(DEFAULT_QUEUE_CAPACITY),
            queue_bytes: env_number("SURCH_BULK_QUEUE_BYTES").unwrap_or(DEFAULT_QUEUE_BYTES),
        }
    }
}

/// The requests waiting for a slot.
#[derive(Default)]
struct Queue {
    requests: usize,
    bytes: usize,
}

pub(crate) struct BulkExecutor {
    config: Config,
    slots: Arc<Semaphore>,
    queue: Mutex<Queue>,
    metrics: BulkExecutorMetrics,
}

/// The right to apply one request. To be moved into the work it admits.
pub(crate) struct BulkSlot {
    _permit: OwnedSemaphorePermit,
    active: metrics::Gauge,
}

impl Drop for BulkSlot {
    fn drop(&mut self) {
        self.active.decrement(1.0);
    }
}

/// The limit a rejected request ran into.
#[derive(Debug)]
pub(crate) struct BulkRejection {
    limit: String,
}

impl BulkRejection {
    pub(crate) fn reason(&self) -> String {
        format!("rejected execution on surch/bulk: {}", self.limit)
    }
}

/// A place in the queue, given back when the request is admitted or dropped.
struct Waiting<'a> {
    executor: &'a BulkExecutor,
    bytes: usize,
}

impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        let mut queue = self.executor.queue();
        queue.requests -= 1;
        queue.bytes -= self.bytes;
        self.executor.metrics.queue_depth.decrement(1.0);
        self.executor
            .metrics
            .queue_bytes
            .decrement(self.bytes as f64);
    }
}

impl BulkExecutor {
    pub(crate) fn from_env() -> Self {
        Self::new(Config::from_env())
    }

    fn new(config: Config) -> Self {
        let metrics = BulkExecutorMetrics::new();
        metrics.workers.increment(config.workers.get() as f64);
        metrics
            .queue_capacity
            .increment(config.queue_capacity as f64);
        Self {
            slots: Arc::new(Semaphore::new(
                config.workers.get().min(Semaphore::MAX_PERMITS),
            )),
            config,
            queue: Mutex::default(),
            metrics,
        }
    }

    /// Two counters, valid whatever the holder was doing.
    fn queue(&self) -> MutexGuard<'_, Queue> {
        self.queue.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Wait for a slot, or fail at once if the queue is full.
    pub(crate) async fn admit(&self, request_bytes: usize) -> Result<BulkSlot, BulkRejection> {
        let submitted_at = Instant::now();
        // A released permit goes to the first waiter, if any, so this never
        // overtakes the queue.
        let permit = match Arc::clone(&self.slots).try_acquire_owned() {
            Ok(permit) => permit,
            Err(_) => {
                let _waiting = self.enqueue(request_bytes)?;
                Arc::clone(&self.slots)
                    .acquire_owned()
                    .await
                    .expect("the semaphore is never closed")
            }
        };
        self.metrics
            .queue_wait
            .record(submitted_at.elapsed().as_secs_f64());
        self.metrics.active.increment(1.0);
        Ok(BulkSlot {
            _permit: permit,
            active: self.metrics.active.clone(),
        })
    }

    fn enqueue(&self, bytes: usize) -> Result<Waiting<'_>, BulkRejection> {
        let Config {
            queue_capacity,
            queue_bytes,
            ..
        } = self.config;
        let mut queue = self.queue();
        if queue.requests >= queue_capacity {
            return Err(reject(
                "queue_full",
                format!("queue capacity [{queue_capacity}]"),
            ));
        }
        if bytes > queue_bytes - queue.bytes {
            return Err(reject(
                "queue_bytes",
                format!("queue byte budget [{queue_bytes}] bytes"),
            ));
        }
        queue.requests += 1;
        queue.bytes += bytes;
        self.metrics.queue_depth.increment(1.0);
        self.metrics.queue_bytes.increment(bytes as f64);
        Ok(Waiting {
            executor: self,
            bytes,
        })
    }
}

fn reject(reason: &'static str, limit: String) -> BulkRejection {
    metrics::counter!("surch_bulk_rejected_total", "reason" => reason).increment(1);
    BulkRejection { limit }
}

impl Drop for BulkExecutor {
    fn drop(&mut self) {
        self.metrics
            .workers
            .decrement(self.config.workers.get() as f64);
        self.metrics
            .queue_capacity
            .decrement(self.config.queue_capacity as f64);
    }
}

#[cfg(test)]
mod tests;
