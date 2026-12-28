//! Who an [`AppState`] belongs to, and what happens when nobody has it any
//! more.
//!
//! Its owners are the handles that requests, tests and embedders hold. The
//! background threads only have a [`WeakState`]: queued work keeps neither the
//! state alive nor the lock of its data directory. They [enter](WeakState::enter)
//! the state for one piece of work.
//!
//! The last owner to go closes the state: no piece of work starts, merges and
//! folds in progress are asked to give up, and the drop waits for the pieces in
//! progress. Once it returns the files of the state are closed, the temporary
//! ones are removed, and its data directory can be opened again. One exception:
//! the drop gives up on a piece that takes longer than [`LONGEST_WAIT`], and the
//! directory stays locked until that piece ends. The lanes of a closed state
//! may look busy for ever: nobody is left to wait for them. Closing commits
//! nothing: a server that stops commits first, and what was
//! acknowledged since the last commit is lost as it was before.

use std::cell::Cell;
use std::sync::{Condvar, MutexGuard, OnceLock, Weak};

use super::background::Background;
use super::index_writer::IndexWriter;
use super::*;

/// How long the last owner waits. A piece of work ends well before, unless the
/// disk is stuck.
const LONGEST_WAIT: Duration = Duration::from_secs(60);
/// A merge may start, and forget that it was cancelled, just before the state
/// is closed: ask again.
const ASK_AGAIN: Duration = Duration::from_millis(20);

/// The background work in progress on a state.
#[derive(Default)]
struct Presence {
    state: Mutex<Working>,
    left: Condvar,
}

#[derive(Default)]
struct Working {
    closed: bool,
    next: u64,
    /// The writer each piece of work is about, if it is about one.
    pieces: Vec<(u64, Weak<IndexWriter>)>,
}

impl Presence {
    /// A leaf for the locks. Valid whatever its last holder was doing.
    fn lock(&self) -> MutexGuard<'_, Working> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

thread_local! {
    /// This thread does a piece of background work.
    static WORKS: Cell<bool> = const { Cell::new(false) };
}

/// Shared by the owners of a state. The first field of [`AppState`], so that it
/// is dropped while the state is still whole.
#[derive(Clone)]
pub(super) struct Ownership {
    /// `None` for a piece of background work.
    _owner: Option<Arc<Owner>>,
    presence: Arc<Presence>,
}

impl Ownership {
    pub(super) fn new() -> Self {
        let presence = Arc::<Presence>::default();
        Self {
            _owner: Some(Arc::new(Owner(Arc::clone(&presence)))),
            presence,
        }
    }
}

struct Owner(Arc<Presence>);

impl Drop for Owner {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.closed = true;
        // Background work never owns the state; should it ever, it must not
        // wait for itself.
        if WORKS.try_with(Cell::get).unwrap_or(true) {
            return;
        }
        let deadline = Instant::now() + LONGEST_WAIT;
        while !state.pieces.is_empty() {
            if Instant::now() >= deadline {
                tracing::error!("closing while background work is in progress");
                return;
            }
            for writer in state.pieces.iter().filter_map(|(_, w)| w.upgrade()) {
                writer.cancel_lanes();
            }
            let woken = self.0.left.wait_timeout(state, ASK_AGAIN);
            state = woken.unwrap_or_else(std::sync::PoisonError::into_inner).0;
        }
    }
}

/// An [`AppState`] that background work does not keep alive.
#[derive(Clone)]
pub(super) struct WeakState {
    presence: Arc<Presence>,
    pub(super) store: Weak<RwLock<MemoryStore>>,
    search_cache: Weak<RwLock<BTreeMap<String, IndexSearchCache>>>,
    catalog: Weak<Mutex<()>>,
    search_executor: Weak<OnceLock<crate::search_executor::SearchExecutor>>,
    bulk_executor: Weak<OnceLock<crate::bulk_executor::BulkExecutor>>,
    scroll_table: Weak<ScrollTable>,
    background: Weak<Background>,
    indexing_budget: u64,
    elastic_product_compat: bool,
    bounded_search: bool,
    phase_metrics: bool,
    #[cfg(test)]
    before_cache_put: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_bulk_commit: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    on_pause_point: Option<Arc<dyn Fn(index_writer::PausePoint) + Send + Sync>>,
    #[cfg(test)]
    before_subfield_streaming_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    after_streaming_block_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_streaming_pin_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    after_candidate_resolution_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_pinned_fallback_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    after_missing_pin_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    before_scroll_advance_for_test: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl WeakState {
    pub(super) fn new(state: &AppState) -> Self {
        Self {
            presence: Arc::clone(&state.ownership.presence),
            store: Arc::downgrade(&state.store),
            search_cache: Arc::downgrade(&state.search_cache),
            catalog: Arc::downgrade(&state.catalog),
            search_executor: Arc::downgrade(&state.search_executor),
            bulk_executor: Arc::downgrade(&state.bulk_executor),
            scroll_table: Arc::downgrade(&state.scroll_table),
            background: Arc::downgrade(&state.background),
            indexing_budget: state.indexing_budget,
            elastic_product_compat: state.elastic_product_compat,
            bounded_search: state.bounded_search,
            phase_metrics: state.phase_metrics,
            #[cfg(test)]
            before_cache_put: state.before_cache_put.clone(),
            #[cfg(test)]
            before_bulk_commit: state.before_bulk_commit.clone(),
            #[cfg(test)]
            on_pause_point: state.on_pause_point.clone(),
            #[cfg(test)]
            before_subfield_streaming_for_test: state.before_subfield_streaming_for_test.clone(),
            #[cfg(test)]
            after_streaming_block_for_test: state.after_streaming_block_for_test.clone(),
            #[cfg(test)]
            before_streaming_pin_for_test: state.before_streaming_pin_for_test.clone(),
            #[cfg(test)]
            after_candidate_resolution_for_test: state.after_candidate_resolution_for_test.clone(),
            #[cfg(test)]
            before_pinned_fallback_for_test: state.before_pinned_fallback_for_test.clone(),
            #[cfg(test)]
            after_missing_pin_for_test: state.after_missing_pin_for_test.clone(),
            #[cfg(test)]
            before_scroll_advance_for_test: state.before_scroll_advance_for_test.clone(),
        }
    }

    /// The hooks of the tests are not for the ticker.
    pub(super) fn without_hooks(self) -> Self {
        #[cfg(test)]
        return Self {
            before_cache_put: None,
            before_bulk_commit: None,
            on_pause_point: None,
            before_subfield_streaming_for_test: None,
            after_streaming_block_for_test: None,
            before_streaming_pin_for_test: None,
            after_candidate_resolution_for_test: None,
            before_pinned_fallback_for_test: None,
            after_missing_pin_for_test: None,
            before_scroll_advance_for_test: None,
            ..self
        };
        #[cfg(not(test))]
        self
    }

    /// The state for one piece of work, about `writer` if it is about one.
    /// `None` once it is closed.
    pub(super) fn enter(&self, writer: &Weak<IndexWriter>) -> Option<Guest> {
        let piece = {
            let mut working = self.presence.lock();
            if working.closed {
                return None;
            }
            let piece = working.next;
            working.next += 1;
            working.pieces.push((piece, writer.clone()));
            piece
        };
        let pass = Pass {
            presence: Arc::clone(&self.presence),
            piece,
            before: WORKS.replace(true),
        };
        Some(Guest {
            state: self.upgrade()?,
            _pass: pass,
        })
    }

    /// Names every field, so that a new one is not forgotten here.
    fn upgrade(&self) -> Option<AppState> {
        Some(AppState {
            ownership: Ownership {
                _owner: None,
                presence: Arc::clone(&self.presence),
            },
            store: self.store.upgrade()?,
            search_cache: self.search_cache.upgrade()?,
            catalog: self.catalog.upgrade()?,
            search_executor: self.search_executor.upgrade()?,
            bulk_executor: self.bulk_executor.upgrade()?,
            scroll_table: self.scroll_table.upgrade()?,
            background: self.background.upgrade()?,
            indexing_budget: self.indexing_budget,
            elastic_product_compat: self.elastic_product_compat,
            bounded_search: self.bounded_search,
            phase_metrics: self.phase_metrics,
            #[cfg(test)]
            before_cache_put: self.before_cache_put.clone(),
            #[cfg(test)]
            before_bulk_commit: self.before_bulk_commit.clone(),
            #[cfg(test)]
            on_pause_point: self.on_pause_point.clone(),
            #[cfg(test)]
            before_subfield_streaming_for_test: self.before_subfield_streaming_for_test.clone(),
            #[cfg(test)]
            after_streaming_block_for_test: self.after_streaming_block_for_test.clone(),
            #[cfg(test)]
            before_streaming_pin_for_test: self.before_streaming_pin_for_test.clone(),
            #[cfg(test)]
            after_candidate_resolution_for_test: self.after_candidate_resolution_for_test.clone(),
            #[cfg(test)]
            before_pinned_fallback_for_test: self.before_pinned_fallback_for_test.clone(),
            #[cfg(test)]
            after_missing_pin_for_test: self.after_missing_pin_for_test.clone(),
            #[cfg(test)]
            before_scroll_advance_for_test: self.before_scroll_advance_for_test.clone(),
        })
    }
}

/// The state, lent to a piece of background work. What the work takes from it
/// must be dropped before.
pub(super) struct Guest {
    state: AppState,
    /// Dropped last: the owner that waits for it has the state to itself.
    _pass: Pass,
}

impl std::ops::Deref for Guest {
    type Target = AppState;
    fn deref(&self) -> &AppState {
        &self.state
    }
}

struct Pass {
    presence: Arc<Presence>,
    piece: u64,
    before: bool,
}

impl Drop for Pass {
    fn drop(&mut self) {
        WORKS.set(self.before);
        let mut working = self.presence.lock();
        working.pieces.retain(|(piece, _)| *piece != self.piece);
        drop(working);
        self.presence.left.notify_all();
    }
}
