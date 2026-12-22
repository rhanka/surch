//! When the writes of an index become visible to searches (lot M5 of the
//! segment writer design).
//!
//! | `index.refresh_interval` | Searches, `_count`, aggregations, scrolls |
//! |---|---|
//! | absent or `null` | every write acknowledged before the read: the read publishes what is pending |
//! | a duration | the last publish; reads never wait. The [ticker](self::ticker) publishes at each interval |
//! | `-1` (or a zero duration) | the last publish; nothing publishes periodically |
//!
//! Under an explicit policy the published view is all a search sees, counts
//! included, so a count always agrees with the hits. Whatever publishes makes
//! writes visible, before the interval ends if need be: `refresh=true`,
//! `_refresh` and any other commit, an administrative operation, a generation
//! that reached the flush budget.
//!
//! Reads by `_id`, `_update` and conditional writes are realtime under every
//! policy. A publish is not a commit: only `_refresh`, the idle commit of small
//! indices and administrative operations write to the data directory.

use std::sync::atomic::{AtomicI64, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, OnceLock, Weak};
use std::time::Duration;

use super::index_writer::IndexWriter;
use super::*;

pub(crate) const REFRESH_INTERVAL: &str = "index.refresh_interval";

/// `refresh=wait_for` requests that may wait on one index. The next one
/// publishes at once, as Elasticsearch does past `index.max_refresh_listeners`.
const MAX_WAITERS: usize = 1_000;

/// How long a due index whose last generation is still being sealed is left
/// alone. Freezing another one would not show it any sooner.
const BUSY_RETRY: Duration = Duration::from_millis(20);

/// How late a periodic publish may be before a `wait_for` request stops
/// counting on it and publishes itself.
const LATE_PUBLISH: Duration = Duration::from_secs(1);

/// How often a `wait_for` request looks whether its index was deleted, or its
/// policy changed.
const WAIT_SLICE: Duration = Duration::from_millis(100);

/// How long nobody writes to an index before it is idle. Tests decide for
/// themselves.
const IDLE_AFTER: Option<Duration> = if cfg!(test) {
    None
} else {
    Some(Duration::from_secs(5))
};

/// How often the ticker looks for idle indices, while one may become so.
const IDLE_LOOK: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshPolicy {
    /// A read publishes what is pending.
    OnRead,
    /// The ticker publishes at this interval.
    Every(Duration),
    /// Only a request publishes.
    OnRequest,
}

impl RefreshPolicy {
    /// The policy `settings` ask for, in any of the spellings an index keeps
    /// them in. `Err` is the Elasticsearch reason of the refusal.
    pub(crate) fn from_settings(settings: &Value) -> Result<Self, String> {
        let flat = crate::snapshot_es::service::flatten_index_settings(settings)?;
        flat.get(REFRESH_INTERVAL)
            .map_or(Ok(Self::OnRead), Self::parse)
    }

    fn parse(value: &Value) -> Result<Self, String> {
        let text = match value {
            Value::Null => return Ok(Self::OnRead),
            Value::String(text) => text.trim().to_owned(),
            other => other.to_string(),
        };
        if text == "-1" {
            return Ok(Self::OnRequest);
        }
        let interval = crate::cluster::parse_time_value(&text).ok_or_else(|| {
            format!(
                "failed to parse setting [{REFRESH_INTERVAL}] with value [{text}] as a time \
                 value: unit is missing or unrecognized"
            )
        })?;
        Ok(match interval.as_millis() {
            0 => Self::OnRequest,
            _ => Self::Every(interval),
        })
    }

    /// Whether reads leave the pending writes alone.
    pub(crate) fn is_explicit(self) -> bool {
        self != Self::OnRead
    }
}

/// The refresh side of an [`IndexWriter`].
pub(super) struct RefreshState {
    /// Milliseconds between two periodic publishes, or one of the constants
    /// below.
    policy: AtomicI64,
    /// When the ticker last looked at the index, in milliseconds of
    /// [`now_ms`].
    ticked: AtomicU64,
    waiters: AtomicUsize,
    /// Notified after each publish.
    published: tokio::sync::Notify,
}

const ON_READ: i64 = -2;
const ON_REQUEST: i64 = -1;

impl Default for RefreshState {
    fn default() -> Self {
        Self {
            policy: AtomicI64::new(ON_READ),
            ticked: AtomicU64::new(0),
            waiters: AtomicUsize::new(0),
            published: tokio::sync::Notify::new(),
        }
    }
}

impl RefreshState {
    pub(super) fn policy(&self) -> RefreshPolicy {
        match self.policy.load(Ordering::Acquire) {
            ON_READ => RefreshPolicy::OnRead,
            ON_REQUEST => RefreshPolicy::OnRequest,
            millis => RefreshPolicy::Every(Duration::from_millis(millis.unsigned_abs())),
        }
    }

    pub(super) fn set_policy(&self, policy: RefreshPolicy) {
        let value = match policy {
            RefreshPolicy::OnRead => ON_READ,
            RefreshPolicy::OnRequest => ON_REQUEST,
            RefreshPolicy::Every(interval) => {
                i64::try_from(interval.as_millis()).map_or(i64::MAX, |millis| millis.max(1))
            }
        };
        self.ticked.store(now_ms(), Ordering::Relaxed);
        self.policy.store(value, Ordering::Release);
    }

    pub(super) fn is_explicit(&self) -> bool {
        self.policy().is_explicit()
    }

    pub(super) fn notify_published(&self) {
        self.published.notify_waiters();
    }

    /// When the ticker should publish next; `None` without an interval.
    fn due_at(&self) -> Option<u64> {
        let RefreshPolicy::Every(interval) = self.policy() else {
            return None;
        };
        let ticked = self.ticked.load(Ordering::Relaxed);
        Some(ticked.saturating_add(interval.as_millis() as u64))
    }
}

/// Milliseconds of a monotonic clock, since its first use.
pub(super) fn now_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// The writes a `refresh=wait_for` request waits to see published.
pub(crate) struct AwaitedWrites {
    index: String,
    writer: Arc<IndexWriter>,
    /// They are in the generations below this one.
    through: u64,
}

struct Waiter<'a>(&'a RefreshState);

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.0.waiters.fetch_sub(1, Ordering::Relaxed);
    }
}

impl InMemoryIndex {
    /// Follow the refresh policy of the settings. One they cannot express was
    /// refused when they were set; if an older version stored it, the index
    /// behaves as if it was absent.
    pub(super) fn follow_refresh_settings(&self) {
        let policy = RefreshPolicy::from_settings(&self.settings).unwrap_or_else(|reason| {
            tracing::warn!(%reason, "ignoring the refresh interval of an index");
            RefreshPolicy::OnRead
        });
        self.writer.refresh.set_policy(policy);
    }

    /// Whether reads of this index see its published view only.
    pub(super) fn reads_published_only(&self) -> bool {
        self.writer.refresh.is_explicit()
    }

    /// Documents a search of the index sees once it publishes what its policy
    /// asks for.
    pub(super) fn searchable_count(&self) -> u32 {
        match self.reads_published_only() {
            true => self.live_count,
            false => self.writer.live_count(),
        }
    }
}

impl AppState {
    /// Publish the writes sequenced so far on `index`, whatever its refresh
    /// policy. They are searchable afterwards, not committed.
    pub(crate) fn publish_now(&self, index: &str) {
        if let Err(error) = self.publish_pending(index) {
            tracing::warn!(%error, index, "generation publish deferred");
        }
    }

    /// Whether a read of `index` publishes nothing.
    pub(super) fn reads_published_only(&self, index: &str) -> bool {
        let store = self.store.read().expect("state lock");
        let data = store.indices.get(index);
        data.is_some_and(InMemoryIndex::reads_published_only)
    }

    /// The writes sequenced so far on `index`, to wait for with
    /// [`Self::wait_published`].
    pub(crate) fn awaited_writes(&self, index: &str) -> Option<AwaitedWrites> {
        let writer = self.writer_of(index)?;
        Some(AwaitedWrites {
            index: index.to_owned(),
            through: writer.sequenced_through(),
            writer,
        })
    }

    /// Wait until `writes` are published. With a periodic refresh, by the next
    /// one; otherwise nothing will come, so publish them now. Occupies no
    /// thread meanwhile. Returns if the index is deleted.
    pub(crate) async fn wait_published(&self, writes: AwaitedWrites) {
        let refresh = &writes.writer.refresh;
        let waiting = refresh.waiters.fetch_add(1, Ordering::Relaxed);
        let _waiter = Waiter(refresh);
        let started = Instant::now();
        loop {
            let published = refresh.published.notified();
            tokio::pin!(published);
            published.as_mut().enable();
            if writes.writer.has_published(writes.through) {
                return;
            }
            let current = self.writer_of(&writes.index);
            if !current.is_some_and(|current| Arc::ptr_eq(&current, &writes.writer)) {
                return;
            }
            let periodic = match refresh.policy() {
                RefreshPolicy::Every(interval) => {
                    waiting < MAX_WAITERS && started.elapsed() < interval + LATE_PUBLISH
                }
                _ => false,
            };
            if !periodic {
                let (state, index) = (self.clone(), writes.index.clone());
                let publish = tokio::task::spawn_blocking(move || state.publish_now(&index));
                if let Err(error) = publish.await {
                    tracing::error!(%error, "refresh task failed");
                }
                return;
            }
            let _ = tokio::time::timeout(WAIT_SLICE, published).await;
        }
    }

    /// Have the ticker look after the indices of this state, if one of them
    /// has a refresh interval. To call when an index appears or its settings
    /// change.
    pub(super) fn schedule_refreshes(&self) {
        let periodic = {
            let store = self.store.read().expect("state lock");
            let mut indices = store.indices.values();
            indices.any(|data| data.writer.refresh.due_at().is_some())
        };
        if periodic {
            ticker::watch(self, Duration::ZERO);
        }
    }

    /// Have the ticker look for idle indices: one is written to.
    pub(super) fn watch_idleness(&self) {
        if IDLE_AFTER.is_some() {
            ticker::watch(self, IDLE_LOOK);
        }
    }

    /// One pass of the ticker. Returns the milliseconds until the next one,
    /// `None` when nothing calls for it.
    fn look_after_indices(&self) -> Option<u64> {
        let refresh = self.refresh_due_indices();
        let watched = IDLE_AFTER.is_some_and(|idle| self.release_idle_indices(idle));
        let look = watched.then_some(IDLE_LOOK.as_millis() as u64);
        refresh.into_iter().chain(look).min()
    }

    /// Start publishing every index whose interval elapsed. Returns the
    /// milliseconds until the next one is due, `None` when none has an
    /// interval. Never waits for a seal: the lane of the index does the work.
    fn refresh_due_indices(&self) -> Option<u64> {
        let now = now_ms();
        let mut next: Option<u64> = None;
        let mut due = Vec::new();
        {
            let store = self.store.read().expect("state lock");
            for (name, data) in &store.indices {
                let Some(at) = data.writer.refresh.due_at() else {
                    continue;
                };
                let mut at = at;
                if at <= now {
                    let pending = !data.generation_is_empty();
                    if pending && data.writer.is_sealing() {
                        at = now + BUSY_RETRY.as_millis() as u64;
                    } else {
                        data.writer.refresh.ticked.store(now, Ordering::Relaxed);
                        at = data.writer.refresh.due_at().unwrap_or(at);
                        if pending {
                            due.push((name.clone(), Arc::clone(&data.writer)));
                        }
                    }
                }
                next = Some(next.map_or(at, |next| next.min(at)));
            }
        }
        for (name, writer) in due {
            // One index in a bad state must not stop the others from being
            // refreshed.
            let publish = std::panic::AssertUnwindSafe(|| self.start_publish(&name, &writer));
            if std::panic::catch_unwind(publish).is_err() {
                tracing::error!(index = %name, "periodic refresh failed");
            }
        }
        next.map(|next| next.saturating_sub(now_ms()))
    }
}

/// The one thread of the process that publishes periodically, and finds the
/// indices that became idle.
mod ticker {
    use super::*;

    /// An [`AppState`] the ticker does not keep alive.
    struct Watched {
        store: Weak<RwLock<MemoryStore>>,
        search_cache: Weak<RwLock<BTreeMap<String, IndexSearchCache>>>,
        catalog: Weak<std::sync::Mutex<()>>,
        search_executor: Weak<OnceLock<crate::search_executor::SearchExecutor>>,
        scroll_table: Weak<ScrollTable>,
        background: Weak<background::Background>,
        indexing_budget: u64,
        elastic_product_compat: bool,
        bounded_search: bool,
        phase_metrics: bool,
        due_at: u64,
    }

    impl Watched {
        fn new(state: &AppState) -> Self {
            Self {
                store: Arc::downgrade(&state.store),
                search_cache: Arc::downgrade(&state.search_cache),
                catalog: Arc::downgrade(&state.catalog),
                search_executor: Arc::downgrade(&state.search_executor),
                scroll_table: Arc::downgrade(&state.scroll_table),
                background: Arc::downgrade(&state.background),
                indexing_budget: state.indexing_budget,
                elastic_product_compat: state.elastic_product_compat,
                bounded_search: state.bounded_search,
                phase_metrics: state.phase_metrics,
                due_at: 0,
            }
        }

        /// Names every field, so that a new one is not forgotten here.
        fn upgrade(&self) -> Option<AppState> {
            Some(AppState {
                store: self.store.upgrade()?,
                search_cache: self.search_cache.upgrade()?,
                catalog: self.catalog.upgrade()?,
                search_executor: self.search_executor.upgrade()?,
                scroll_table: self.scroll_table.upgrade()?,
                background: self.background.upgrade()?,
                indexing_budget: self.indexing_budget,
                elastic_product_compat: self.elastic_product_compat,
                bounded_search: self.bounded_search,
                phase_metrics: self.phase_metrics,
                #[cfg(test)]
                before_cache_put: None,
                #[cfg(test)]
                before_bulk_commit: None,
                #[cfg(test)]
                on_pause_point: None,
            })
        }
    }

    #[derive(Default)]
    struct Ticker {
        watched: Mutex<Vec<Watched>>,
        changed: Condvar,
    }

    static TICKER: OnceLock<Ticker> = OnceLock::new();

    /// Look at `state` `within` that time.
    pub(super) fn watch(state: &AppState, within: Duration) {
        let due_at = now_ms().saturating_add(within.as_millis() as u64);
        let mut start = false;
        let ticker = TICKER.get_or_init(|| {
            start = true;
            Ticker::default()
        });
        {
            let mut watched = ticker.lock();
            let store = Arc::as_ptr(&state.store);
            match watched.iter_mut().find(|w| w.store.as_ptr() == store) {
                Some(known) => known.due_at = known.due_at.min(due_at),
                None => watched.push(Watched {
                    due_at,
                    ..Watched::new(state)
                }),
            }
        }
        ticker.changed.notify_all();
        if start {
            let spawned = std::thread::Builder::new()
                .name("surch-refresh".to_owned())
                .spawn(move || ticker.run());
            if let Err(error) = spawned {
                tracing::error!(%error, "no thread to refresh periodically");
            }
        }
    }

    impl Ticker {
        /// A list of weak references, valid whatever its last holder was doing.
        fn lock(&self) -> std::sync::MutexGuard<'_, Vec<Watched>> {
            self.watched
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        fn run(&self) {
            let mut watched = self.lock();
            loop {
                let now = now_ms();
                watched.retain(|watched| watched.store.strong_count() > 0);
                let due = watched.iter_mut().find(|watched| watched.due_at <= now);
                if let Some(due) = due {
                    // Looked at again after the pass, or when a setting
                    // changes.
                    due.due_at = u64::MAX;
                    let (state, store) = (due.upgrade(), due.store.clone());
                    drop(watched);
                    let next = state.and_then(|state| state.look_after_indices());
                    watched = self.lock();
                    let known = watched.iter_mut().find(|w| w.store.ptr_eq(&store));
                    if let (Some(known), Some(next)) = (known, next) {
                        known.due_at = known.due_at.min(now_ms().saturating_add(next.max(1)));
                    }
                    continue;
                }
                let next = watched.iter().map(|watched| watched.due_at).min();
                let sleep = next.map_or(3_600_000, |next| (next - now).min(3_600_000));
                let sleep = Duration::from_millis(sleep);
                let woken = self.changed.wait_timeout(watched, sleep);
                watched = woken.unwrap_or_else(std::sync::PoisonError::into_inner).0;
            }
        }
    }
}
