//! Memory of the writes that are not published yet, over all the indices (lot
//! M6 of the segment writer design).
//!
//! Each index rotates its generation at its own flush budget, so a few busy
//! indices may hold that budget each, and many quiet ones a little. Two things
//! bound the sum:
//!
//! - past [`indexing_budget`], the largest open generations are closed first,
//!   and sealed by the background threads. The write that finds the budget
//!   exceeded does it; if the seals do not keep up it helps, then waits for
//!   them a bounded time. No write is refused.
//! - an index nobody writes to publishes what it holds, then forgets the state
//!   of its sequencer: the next write builds it again.
//!
//! Closing a generation publishes it, so writes may become visible before the
//! refresh interval ends, as when a generation reaches its own budget. An idle
//! index with `refresh_interval: -1` is left alone: only a request, or a
//! budget, shows its writes.
//!
//! The bytes are those the flush budget counts: postings under construction,
//! until they are sealed.

use std::sync::atomic::{AtomicU64, Ordering};

use super::index_writer::IndexWriter;
use super::refresh_policy::RefreshPolicy;
use super::*;

const DEFAULT_BUDGET: u64 = 1 << 30;

/// Longest a write waits for the seals to make room.
const MAX_WAIT: Duration = Duration::from_secs(1);

/// `SURCH_INDEXING_BUFFER_BYTES`, or four times the default flush budget: one
/// index, which holds two generations at most, never reaches it.
pub(super) fn indexing_budget() -> u64 {
    static BUDGET: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| budget_from(std::env::var("SURCH_INDEXING_BUFFER_BYTES").ok()))
}

fn budget_from(value: Option<String>) -> u64 {
    value
        .and_then(|value| value.trim().parse().ok())
        .filter(|&bytes| bytes > 0)
        .unwrap_or(DEFAULT_BUDGET)
}

/// Bytes held by every index of the process. Says at no cost that there is
/// nothing to do.
static HELD: AtomicU64 = AtomicU64::new(0);

/// Bytes held by one index, in open and closed generations.
#[derive(Default)]
pub(super) struct HeldBytes(AtomicU64);

impl HeldBytes {
    pub(super) fn add(&self, bytes: u64) {
        self.0.fetch_add(bytes, Ordering::Relaxed);
        HELD.fetch_add(bytes, Ordering::Relaxed);
    }

    pub(super) fn sub(&self, bytes: u64) {
        self.0.fetch_sub(bytes, Ordering::Relaxed);
        HELD.fetch_sub(bytes, Ordering::Relaxed);
    }

    pub(super) fn get(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// An open generation.
struct Open {
    index: String,
    writer: Arc<IndexWriter>,
    bytes: u64,
}

impl AppState {
    fn writers(&self) -> Vec<(String, Arc<IndexWriter>)> {
        let store = self.store.read().expect("state lock");
        let writers = store.indices.iter();
        writers
            .map(|(name, data)| (name.clone(), Arc::clone(&data.writer)))
            .collect()
    }

    /// Unpublished bytes of the indices of this state.
    pub(super) fn held_bytes(&self) -> u64 {
        let store = self.store.read().expect("state lock");
        let held = store.indices.values().map(|data| data.writer.held.get());
        held.sum()
    }

    /// Bring the unpublished writes back under the budget. The caller just
    /// wrote to `writer`, and holds nothing.
    pub(super) fn keep_within_budget(&self, index: &str, writer: &Arc<IndexWriter>) {
        let budget = self.indexing_budget;
        if HELD.load(Ordering::Relaxed) <= budget || self.held_bytes() <= budget {
            return;
        }
        self.close_largest(budget);
        // What is closed goes away as it is sealed. A margin keeps the writers
        // going meanwhile.
        let limit = budget.saturating_add(budget / 4);
        if self.held_bytes() <= limit {
            return;
        }
        self.help_sealing(index, writer);
        let deadline = Instant::now() + MAX_WAIT;
        while self.held_bytes() > limit && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Close the largest open generations, until the others hold three
    /// quarters of `budget` at most. One thread at a time: the others would
    /// close more than needed.
    fn close_largest(&self, budget: u64) {
        static CLOSING: Mutex<()> = Mutex::new(());
        let _closing = match CLOSING.try_lock() {
            Ok(closing) => closing,
            Err(std::sync::TryLockError::Poisoned(closing)) => closing.into_inner(),
            Err(std::sync::TryLockError::WouldBlock) => return,
        };
        let writers = self.writers().into_iter();
        let open = writers.filter_map(|(index, writer)| {
            let bytes = match writer.held.get() {
                0 => 0,
                _ => writer.open_bytes(),
            };
            (bytes > 0).then_some(Open {
                index,
                writer,
                bytes,
            })
        });
        let mut open: Vec<Open> = open.collect();
        open.sort_by_key(|open| std::cmp::Reverse(open.bytes));
        let mut left: u64 = open.iter().map(|open| open.bytes).sum();
        for Open {
            index,
            writer,
            bytes,
        } in open
        {
            if left <= budget / 4 * 3 {
                break;
            }
            self.publish_apart(&index, &writer);
            left -= bytes;
        }
    }

    /// [`Self::start_publish`] for the sake of the others: an index in a bad
    /// state is not their problem.
    fn publish_apart(&self, index: &str, writer: &Arc<IndexWriter>) {
        let publish = std::panic::AssertUnwindSafe(|| self.start_publish(index, writer));
        if std::panic::catch_unwind(publish).is_err() {
            tracing::error!(%index, "could not publish the writes of an index");
        }
    }

    /// Let go of the memory of the indices nobody wrote to for `idle`. Returns
    /// whether there is some left to look at later.
    pub(super) fn release_idle_indices(&self, idle: Duration) -> bool {
        let mut left = false;
        for (index, writer) in self.writers() {
            if !writer.is_active() {
                continue;
            }
            if writer.idle_for() < idle {
                left = true;
            } else if writer.holds_nothing() {
                left |= !writer.release();
            } else {
                left = true;
                // Those with an interval are published by the ticker.
                if writer.refresh.policy() == RefreshPolicy::OnRead && !writer.is_queued() {
                    self.publish_apart(&index, &writer);
                }
            }
        }
        left
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn budget_setting() {
        let budget = |value: &str| budget_from(Some(value.to_owned()));
        assert_eq!(budget_from(None), DEFAULT_BUDGET);
        assert_eq!(budget(" 4096 "), 4096);
        assert_eq!(budget("0"), DEFAULT_BUDGET);
        assert_eq!(budget("lots"), DEFAULT_BUDGET);
    }
}
