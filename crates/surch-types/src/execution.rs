//! Request-scoped cooperative cancellation for search execution.

use std::{
    sync::{
        atomic::{AtomicU8, Ordering},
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
}

/// Shared cancellation state and monotonic deadlines for one request.
#[derive(Clone, Debug)]
pub struct ExecutionContext {
    status: Arc<AtomicU8>,
    server_deadline: Instant,
    query_deadline: Option<Instant>,
}

impl ExecutionContext {
    pub fn new(server_deadline: Instant, query_deadline: Option<Instant>) -> Self {
        Self {
            status: Arc::new(AtomicU8::new(RUNNING)),
            server_deadline,
            query_deadline,
        }
    }

    /// Return whether this cause won the race against cancellation or completion.
    pub fn cancel(&self, cause: CancelCause) -> bool {
        self.transition(cause as u8)
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancel_cause().is_some()
    }

    /// Observe the first cancellation cause, checking applicable deadlines.
    pub fn checkpoint(&self) -> Result<(), CancelCause> {
        let (deadline, cause) = match self.query_deadline {
            Some(query) if query < self.server_deadline => (query, CancelCause::QueryTimeout),
            _ => (self.server_deadline, CancelCause::ServerDeadline),
        };
        if Instant::now() >= deadline {
            self.cancel(cause);
        }
        self.cancel_cause().map_or(Ok(()), Err)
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

/// Test-only observation on the synchronous search thread. The observer
/// runs just after a successful poll to simulate the worst point to cancel.
#[cfg(feature = "test-checkpoints")]
pub mod test_checkpoints {
    use super::Stage;
    use std::cell::RefCell;

    type Observer = Box<dyn FnMut(Stage)>;
    thread_local! {
        pub(super) static OBSERVER: RefCell<Option<Observer>> = const { RefCell::new(None) };
    }

    pub fn observe<T>(observer: impl FnMut(Stage) + 'static, run: impl FnOnce() -> T) -> T {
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
