//! Process-local ES scroll contexts. A checked-out page holds its slot
//! until it advances, rolls back, or a concurrent clear removes it.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    Json,
};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Condvar, Mutex, OnceLock, Weak,
    },
    time::{Duration, Instant},
};
use uuid::Uuid;

use crate::{search::SearchRequest, state::AppState, OpenSearchError};

const DEFAULT_SCROLL_TTL: Duration = Duration::from_secs(60);
const MAX_OPEN: &str = "search.max_open_scroll_context";
const DEFAULT_MAX_OPEN: usize = 500;
const MAX_BYTES: &str = "search.max_open_scroll_bytes";
const PINNED_BYTES: &str = "surch_scroll_pinned_bytes";

fn default_max_bytes() -> u64 {
    static LIMIT: OnceLock<u64> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        let configured = std::env::var("SURCH_MEMORY_LIMIT_BYTES")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|v| *v > 0);
        // A container normally mounts its own cgroup at the root. A
        // systemd service can also inherit a tighter parent slice limit.
        let group = std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default();
        let root = std::path::Path::new("/sys/fs/cgroup");
        let relative = group
            .lines()
            .find_map(|line| line.strip_prefix("0::/"))
            .filter(|path| !path.split('/').any(|p| p == "..") && !path.starts_with('/'))
            .unwrap_or_default();
        let limits = root.join(relative);
        let cgroup = limits
            .ancestors()
            .take_while(|dir| dir.starts_with(root))
            .filter_map(|dir| std::fs::read_to_string(dir.join("memory.max")).ok())
            .filter_map(|value| value.trim().parse::<u64>().ok());
        configured
            .into_iter()
            .chain(cgroup)
            .min()
            .map_or(8 << 30, |cap| (cap / 4).max(8 << 30))
    })
}

#[derive(Debug)]
pub(crate) struct Charge {
    used: Arc<AtomicU64>,
    bytes: AtomicU64,
}

impl Drop for Charge {
    fn drop(&mut self) {
        let bytes = *self.bytes.get_mut();
        self.used.fetch_sub(bytes, Ordering::Relaxed);
        metrics::gauge!(PINNED_BYTES).decrement(bytes as f64);
    }
}

// Allocation identities are valid for the lifetime of the snapshot.
// Never keep an Arc to the allocation in the accounting registry.
#[derive(Default, Debug)]
pub(crate) struct Generation {
    pub(crate) allocations: OnceLock<Vec<(usize, u64)>>,
}

#[derive(Default)]
struct Pinned {
    bytes: u64,
    permit: Weak<Charge>,
}

impl Pinned {
    // Writes are always admitted. When the writer drops a shared
    // allocation its cost applies to subsequent scroll admissions.
    fn retire(&self, charge: &Charge) {
        if charge.bytes.swap(self.bytes, Ordering::Relaxed) == 0 {
            charge.used.fetch_add(self.bytes, Ordering::Relaxed);
            metrics::gauge!(PINNED_BYTES).increment(self.bytes as f64);
        }
    }
}

#[derive(Clone)]
pub(crate) struct ScrollContext {
    pub indices: Vec<String>,
    pub snapshot: AppState,
    pub request: SearchRequest,
    pub cursor: usize,
    pub size: usize,
    pub expires_at: Instant,
}

#[derive(Default)]
struct Registry {
    // Only published IDs are clearable. None marks a checked-out page.
    opening: usize,
    entries: HashMap<String, Option<ScrollContext>>,
    // Explicit-clear tombstones (fix3 P1): `clear()` records the
    // clear sequence per targeted id, and for `_all`. Expiry purges
    // in `live()` never touch these, so a rollback can tell an
    // expired successor (restore the original) from an explicit
    // clear of the old id, the successor, or `_all` (never restore).
    // Bounded (fix4 P1, tightened fix5 P1): a rollback captured at
    // seq `s` consults only the tombstones of ITS old id and ITS
    // successor with seq `> s`. `clear()` therefore records a
    // tombstone only for an id watched by at least one pending
    // rollback (the union of their old/successor pairs), and
    // `purge_cleared` retains only tombstones some pending rollback
    // can still observe — all of them go when none is pending, since
    // any future rollback captures a sequence at least as recent.
    // The map thus stays ≤ 2 × pending rollbacks however much
    // unrelated clear traffic (404s of never-published ids) arrives,
    // and `purge_cleared` returns capacity when the load falls well
    // below the allocation (emptied map included). Publications register
    // their watched pair in `pending_rollbacks` under the registry
    // lock and `PendingRollbackGuard` unregisters it when the
    // rollback closure settles or is discarded at commit, so a late
    // rollback is never defeated by an early purge while its
    // tombstone can still matter. `clear_all_seq` is a single scalar
    // and needs no history: the latest `_all` clear defeats every
    // older capture.
    clear_seq: u64,
    clear_all_seq: u64,
    cleared: HashMap<String, u64>,
    pending_rollbacks: Vec<PendingRollback>,
    persistent: Option<usize>,
    transient: Option<usize>,
    persistent_bytes: Option<u64>,
    transient_bytes: Option<u64>,
    reaping: bool,
}

/// One arbitrated publication whose deferred rollback has not
/// settled yet: the sequence captured at publication and the only
/// two ids that rollback ever consults (its old id, when the page
/// advanced an existing scroll, and its successor). The successor
/// is unique per publication, so it identifies the slot.
struct PendingRollback {
    clear_seq: u64,
    old_id: Option<String>,
    successor: String,
}

impl PendingRollback {
    fn watches(&self, id: &str) -> bool {
        self.successor == id || self.old_id.as_deref() == Some(id)
    }
}

impl Registry {
    fn watches_pending(&self, id: &str) -> bool {
        self.pending_rollbacks
            .iter()
            .any(|pending| pending.watches(id))
    }

    fn purge_cleared(&mut self) {
        let pending = &self.pending_rollbacks;
        self.cleared.retain(|id, seq| {
            pending
                .iter()
                .any(|rollback| rollback.clear_seq < *seq && rollback.watches(id))
        });
        // Return capacity when the load falls well below the
        // allocation (fix6 P1; the emptied map is the len == 0 case
        // of fix5 P1): shrink_to_fit when len * 4 <= capacity, above
        // a small capacity floor. Triggered here, at purges (clears,
        // `live()` passes, rollback settlements), never on the
        // insertion path: during growth len stays above capacity / 4,
        // and after a shrink the capacity fits the load again, so
        // shrinks are geometrically spaced on the way down —
        // amortized, never one per clear — while a collapsed load
        // (e.g. one still-useful tombstone after N-1 settlements) no
        // longer retains the historical peak allocation.
        if self.cleared.capacity() > 8
            && self.cleared.len().saturating_mul(4) <= self.cleared.capacity()
        {
            self.cleared.shrink_to_fit();
        }
    }
}

/// Destroy contexts extracted from the registry one by one, each
/// under its own unwind boundary (fix6 P2, same pattern as
/// `drop_deferred`): a context drop can panic through a snapshot
/// charge, and destroying the extracted vec in block lets a second
/// panicking destructor fire while the first panic unwinds —
/// aborting the process. Popping one entry at a time confines every
/// destructor panic to its own `catch_unwind` before the next entry
/// is touched. Callers invoke this only after releasing the
/// registry lock (a context drop can re-enter the registry).
fn drop_extracted_isolated(mut extracted: Vec<(String, Option<ScrollContext>)>) {
    while let Some(entry) = extracted.pop() {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(entry)));
    }
}

// Test-only: force the next actual reaper spawn attempts to fail,
// so a fixture can exercise the spawn-failure degradation path.
// Counted (A4): each actual spawn attempt consumes one programmed
// failure; `reaping` stays false and attempts past the programmed
// count spawn normally.
#[cfg(test)]
thread_local! {
    static FAIL_NEXT_SPAWNS: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn fail_next_reaper_spawn_for_test() {
    fail_next_n_spawns_for_test(1);
}

#[cfg(test)]
fn fail_next_n_spawns_for_test(n: u32) {
    FAIL_NEXT_SPAWNS.with(|count| count.set(n));
}

#[derive(Default)]
struct Shared {
    registry: Mutex<Registry>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> std::sync::MutexGuard<'_, Registry> {
        self.registry
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn live(&self) -> std::sync::MutexGuard<'_, Registry> {
        let mut registry = self.lock();
        loop {
            let now = Instant::now();
            let expired: Vec<_> = registry
                .entries
                .extract_if(|_, ctx| ctx.as_ref().is_some_and(|c| c.expires_at <= now))
                .collect();
            if expired.is_empty() {
                registry.purge_cleared();
                return registry;
            }
            // The last reader can free an entire retired generation.
            drop(registry);
            drop_extracted_isolated(expired);
            registry = self.lock();
        }
    }

    // Arm the expiry sleeper when the registry holds work and none
    // is running (fix4 P1): every empty -> nonempty transition —
    // reservation, publication, rollback reinsertion — goes through
    // here, so a reaper that stopped on an empty registry is rearmed
    // instead of leaving a restored entry pinned past its expiry
    // until the next access. False only when the thread cannot be
    // spawned; `reaping` then stays false, so EVERY later call
    // retries the spawn instead of latching the failure — and every
    // registry mutation goes through here (reservation, publication,
    // clear, rollback reinsertion, page-drop restore), so the retry
    // happens at the next mutation. A successful rollback spawns at
    // most this one shared reaper, never a thread per rollback.
    //
    // Bounded degradation (fix6 P2): the rollback's synchronous
    // fallback on spawn failure is a single pass at a fixed instant,
    // so a restored original expiring AFTER that pass is not purged
    // by it. If the spawn keeps failing (e.g. OS thread exhaustion)
    // and no further registry activity occurs, such entries stay
    // pinned past their expiry until the next access (`live()`
    // purges on access) — the same semantics as a registry with no
    // reaper at all. This is accepted and bounded: the pin lasts
    // only until the next mutation retries the spawn, and a
    // successful retry rearms the reaper, which then purges at the
    // untouched expiry without needing a `live()` access.
    fn ensure_reaping(shared: &Arc<Shared>, registry: &mut Registry) -> bool {
        if registry.reaping {
            return true;
        }
        #[cfg(test)]
        if FAIL_NEXT_SPAWNS.with(|count| {
            let remaining = count.get();
            count.set(remaining.saturating_sub(1));
            remaining > 0
        }) {
            return false;
        }
        let shared = shared.clone();
        let spawned = std::thread::Builder::new()
            .name("surch-scroll-expiry".into())
            .spawn(move || shared.reap())
            .is_ok();
        if spawned {
            registry.reaping = true;
        }
        spawned
    }

    // One sleeper per nonempty table, including when HTTP traffic stops.
    fn reap(&self) {
        loop {
            let mut registry = self.live();
            if registry.entries.is_empty() && registry.opening == 0 {
                registry.reaping = false;
                return;
            }
            let next = registry
                .entries
                .values()
                .flatten()
                .map(|c| c.expires_at)
                .min();
            drop(match next {
                Some(at) => {
                    self.changed
                        .wait_timeout(registry, at.saturating_duration_since(Instant::now()))
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .0
                }
                None => self
                    .changed
                    .wait(registry)
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            });
        }
    }
}

/// Unregisters one pending deferred rollback when its closure leaves
/// the deferred vecs — after the rollback ran, or when commit
/// discards it without running (fix4 P1). Captured by the rollback
/// closure registered in `publish_arbitrated`; dropping it purges
/// the tombstones that closure was the last to observe.
struct PendingRollbackGuard {
    shared: Arc<Shared>,
    successor: String,
}

impl Drop for PendingRollbackGuard {
    fn drop(&mut self) {
        let mut registry = self.shared.lock();
        if let Some(position) = registry
            .pending_rollbacks
            .iter()
            .position(|pending| pending.successor == self.successor)
        {
            registry.pending_rollbacks.swap_remove(position);
        }
        registry.purge_cleared();
    }
}

#[derive(Default)]
pub struct ScrollTable {
    pinned: Mutex<HashMap<String, HashMap<usize, Pinned>>>,
    shared: Arc<Shared>,
    used: Arc<AtomicU64>,
}

impl Drop for ScrollTable {
    fn drop(&mut self) {
        let entries = std::mem::take(&mut self.shared.lock().entries);
        drop(entries);
        self.shared.changed.notify_one();
    }
}

pub(crate) struct ScrollPage<'a> {
    table: &'a ScrollTable,
    id: Option<String>,
    original: Option<ScrollContext>,
    committed: bool,
}

impl ScrollPage<'_> {
    pub(crate) fn context(&self) -> &ScrollContext {
        self.original.as_ref().unwrap()
    }

    // Production advances arbitrate terminal completion
    // (`advance_arbitrated`); the plain form remains for the scroll
    // unit tests.
    #[cfg(test)]
    pub(crate) fn advance(mut self, returned: usize, ttl: Duration) -> Option<String> {
        let mut ctx = self.original.take().unwrap();
        ctx.cursor = ctx.cursor.saturating_add(returned);
        ctx.expires_at = Instant::now() + ttl;
        self.publish(ctx)
    }

    /// [`Self::advance`] through [`Self::publish_arbitrated`]: the
    /// advanced context is a CLONE of the original, so a disconnect
    /// winning the arbitration rolls the page back under its old id
    /// (drop restores the untouched original), never advancing past a
    /// page the client never received.
    pub(crate) fn advance_arbitrated(
        self,
        returned: usize,
        ttl: Duration,
        context: &surch_types::execution::ExecutionContext,
    ) -> Result<Option<String>, surch_types::execution::CancelCause> {
        let mut ctx = self.original.as_ref().unwrap().clone();
        ctx.cursor = ctx.cursor.saturating_add(returned);
        ctx.expires_at = Instant::now() + ttl;
        self.publish_arbitrated(ctx, context)
    }

    #[cfg(test)]
    pub(crate) fn publish(mut self, ctx: ScrollContext) -> Option<String> {
        let mut registry = self.table.shared.lock();
        // A clear wins even if it raced a successful page.
        if let Some(id) = &self.id {
            registry.entries.remove(id)?;
        } else {
            registry.opening -= 1;
        }
        let id = generate_scroll_id();
        registry.entries.insert(id.clone(), Some(ctx));
        self.committed = true;
        self.table.shared.changed.notify_one();
        Some(id)
    }

    /// [`Self::publish`] arbitrated against the request's terminal
    /// completion UNDER the registry lock (terms429 lot 3 re-review2
    /// P1-2): the finish CAS and the publish are one atomic step
    /// against a concurrent disconnect, mirroring
    /// `search_cache_put`. A disconnect that wins leaves the page
    /// uncommitted — its drop restores the original context under the
    /// old id, so the page can be replayed — and yields its cause. A
    /// clear that wins yields `Ok(None)`.
    ///
    /// Residual P1-2: winning the CAS is not consumption. On the
    /// executor path the publication is optimistic — the deferred
    /// lock is held across the CAS, the abandonment check, the
    /// publication and the rollback registration, and the rollback
    /// (remove the successor, restore the original under the old id
    /// at its original expiry) runs only if the handler future is
    /// dropped before a poll reads the response. A poll obtaining
    /// the response commits the rotation by discarding the rollback.
    /// `committed` here only suppresses this page's own drop-restore;
    /// definitive consumption is the deferred settlement.
    pub(crate) fn publish_arbitrated(
        mut self,
        ctx: ScrollContext,
        context: &surch_types::execution::ExecutionContext,
    ) -> Result<Option<String>, surch_types::execution::CancelCause> {
        let mut registry = self.table.shared.lock();
        let mut deferred = context.lock_deferred_delivery();
        context.finish()?;
        #[cfg(test)]
        crate::search_executor::pause_after_finish_if_armed();
        if context.is_abandoned() {
            return Err(surch_types::execution::CancelCause::ClientDisconnected);
        }
        // A clear wins even if it raced a successful page.
        if let Some(id) = &self.id {
            if registry.entries.remove(id).is_none() {
                return Ok(None);
            }
        } else {
            registry.opening -= 1;
        }
        let id = generate_scroll_id();
        registry.entries.insert(id.clone(), Some(ctx));
        if deferred.is_armed() {
            let shared = self.table.shared.clone();
            let successor = id.clone();
            let old_id = self.id.clone();
            let original = self.original.clone();
            let clear_seq = registry.clear_seq;
            // Keep the tombstones this rollback can still observe
            // alive: register the watched (old, successor) pair and
            // the captured sequence as pending until the closure
            // settles or is discarded (fix4 P1, fix5 P1). Registration
            // happens under the same registry lock as the insertion,
            // so any later clear of either id reaches `clear()` with
            // this pair already watched.
            registry.pending_rollbacks.push(PendingRollback {
                clear_seq,
                old_id: old_id.clone(),
                successor: successor.clone(),
            });
            let guard = PendingRollbackGuard {
                shared: self.table.shared.clone(),
                successor: successor.clone(),
            };
            deferred.defer_rollback(Box::new(move || {
                let mut registry = shared.lock();
                registry.entries.remove(&successor);
                // An explicit clear of the old id, of the successor,
                // or `_all` after this publication wins: the original
                // must not be resurrected. Mere expiry of the
                // successor (purged by `live()`/reaper, tombstone-free)
                // also leaves the successor absent here, but restores
                // the original at its untouched expiry.
                let explicitly_cleared = registry.clear_all_seq > clear_seq
                    || old_id.as_ref().is_some_and(|id| {
                        registry.cleared.get(id).is_some_and(|seq| *seq > clear_seq)
                    })
                    || registry
                        .cleared
                        .get(&successor)
                        .is_some_and(|seq| *seq > clear_seq);
                if !explicitly_cleared {
                    if let (Some(old_id), Some(original)) = (old_id, original) {
                        registry.entries.entry(old_id).or_insert(Some(original));
                    }
                }
                // The reinsertion above may be an empty -> nonempty
                // transition after the reaper stopped on an expired
                // successor: re-arm it through the same path as
                // every other insertion (fix4 P1), under the same
                // lock that decides the reaper's exit.
                if !Shared::ensure_reaping(&shared, &mut registry) {
                    // Fix5 P2 (spawn failure): no reaper is running and
                    // none will be until the next insertion retries
                    // (`reaping` stays false, so the failure is
                    // recoverable there rather than lost). Degrade
                    // explicitly instead of leaving the restored
                    // original pinned past its expiry until that next
                    // access: synchronously purge the currently
                    // expired entries — including the just-restored
                    // original when its untouched expiry has already
                    // passed — under the same discipline as `live()`
                    // (extract under the lock, drop the contexts only
                    // after releasing it, since a context drop can
                    // re-enter the registry). This runs only on the
                    // spawn-failure path; a successful rollback spawns
                    // at most the one shared reaper, never a thread
                    // per rollback. Entries expiring AFTER this fixed
                    // instant (a future-dated restored original) are
                    // not purged here: they rely on the next registry
                    // mutation retrying the spawn through
                    // `ensure_reaping` — see its bounded-degradation
                    // note. Extracted contexts are destroyed one by
                    // one under isolated unwind boundaries (fix6 P2),
                    // never as a block (double-panic abort).
                    let now = Instant::now();
                    let expired: Vec<_> = registry
                        .entries
                        .extract_if(|_, ctx| ctx.as_ref().is_some_and(|c| c.expires_at <= now))
                        .collect();
                    drop(registry);
                    drop_extracted_isolated(expired);
                    registry = shared.lock();
                    registry.purge_cleared();
                }
                drop(registry);
                shared.changed.notify_one();
                // Unregister this pending rollback (and purge the
                // tombstones only it could observe) now that the
                // registry lock is released.
                drop(guard);
            }));
        }
        // Publication is a registry mutation: retry a previously
        // failed reaper spawn here too (fix6 P2), as at every other
        // mutation. Failure degrades as documented on
        // `ensure_reaping` (pinned until the next access/mutation).
        let _ = Shared::ensure_reaping(&self.table.shared, &mut registry);
        self.committed = true;
        self.table.shared.changed.notify_one();
        Ok(Some(id))
    }
}

impl Drop for ScrollPage<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        let mut registry = self.table.shared.lock();
        if let Some(id) = &self.id {
            if let Some(slot) = registry.entries.get_mut(id) {
                *slot = self.original.take();
            }
        } else {
            registry.opening = registry.opening.saturating_sub(1);
        }
        // Restoring the original is a registry mutation: retry a
        // previously failed reaper spawn here too (fix6 P2).
        if !registry.entries.is_empty() || registry.opening > 0 {
            let _ = Shared::ensure_reaping(&self.table.shared, &mut registry);
        }
        self.table.shared.changed.notify_one();
    }
}

impl ScrollTable {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn pin_allocations(
        &self,
        index: &str,
        allocations: &[(usize, u64)],
        live: &std::collections::HashSet<usize>,
        charges: &mut Vec<Arc<Charge>>,
    ) -> Result<(), OpenSearchError> {
        let mut registry = self.pinned.lock().unwrap();
        let pins = registry.entry(index.into()).or_default();
        pins.retain(|_, pin| pin.permit.strong_count() > 0);
        for &(id, bytes) in allocations {
            if bytes == 0 {
                continue;
            }
            let pin = pins.entry(id).or_default();
            let charge = if let Some(charge) = pin.permit.upgrade() {
                charge
            } else {
                let charge = self.charge(index, if live.contains(&id) { 0 } else { bytes })?;
                pin.bytes = bytes;
                pin.permit = Arc::downgrade(&charge);
                charge
            };
            charges.push(charge);
        }
        Ok(())
    }

    pub(crate) fn reconcile(&self, live_ids: impl Fn(&str) -> std::collections::HashSet<usize>) {
        if self.used.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.pinned.lock().unwrap().retain(|index, pins| {
            let live = live_ids(index);
            pins.retain(|id, pin| {
                let Some(charge) = pin.permit.upgrade() else {
                    return false;
                };
                if !live.contains(id) {
                    pin.retire(&charge);
                }
                true
            });
            !pins.is_empty()
        });
    }

    pub(crate) fn charge(&self, index: &str, bytes: u64) -> Result<Arc<Charge>, OpenSearchError> {
        let registry = self.shared.lock();
        let limit = registry
            .transient_bytes
            .or(registry.persistent_bytes)
            .unwrap_or_else(default_max_bytes);
        self.used.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
            used.checked_add(bytes).filter(|sum| *sum <= limit)
        }).map_err(|used| OpenSearchError::query_shard_failure(
            StatusCode::TOO_MANY_REQUESTS, index, "circuit_breaking_exception",
            &format!("Scroll needs [{bytes}] bytes with [{used}] pinned, exceeding [{MAX_BYTES}] of [{limit}]"),
        ))?;
        metrics::gauge!(PINNED_BYTES).increment(bytes as f64);
        Ok(Arc::new(Charge {
            used: self.used.clone(),
            bytes: bytes.into(),
        }))
    }

    pub(crate) fn reserve(&self, index: &str) -> Result<ScrollPage<'_>, OpenSearchError> {
        let mut registry = self.shared.live();
        let limit = registry
            .transient
            .or(registry.persistent)
            .unwrap_or(DEFAULT_MAX_OPEN);
        if registry.entries.len() + registry.opening >= limit {
            return Err(OpenSearchError::query_shard_failure(
                StatusCode::TOO_MANY_REQUESTS,
                index,
                "too_many_scroll_contexts_exception",
                &format!("Trying to create too many scroll contexts. Must be less than or equal to: [{limit}]. This limit can be set by changing the [{MAX_OPEN}] setting."),
            ));
        }
        if !Shared::ensure_reaping(&self.shared, &mut registry) {
            return Err(OpenSearchError::internal_server_error());
        }
        registry.opening += 1;
        Ok(ScrollPage {
            table: self,
            id: None,
            original: None,
            committed: false,
        })
    }

    pub(crate) fn page(&self, id: &str) -> Option<ScrollPage<'_>> {
        let mut registry = self.shared.live();
        Some(ScrollPage {
            table: self,
            id: Some(id.to_owned()),
            original: Some(registry.entries.get_mut(id)?.take()?),
            committed: false,
        })
    }

    pub(crate) fn clear(&self, ids: &[&str]) -> usize {
        let mut registry = self.shared.live();
        registry.clear_seq += 1;
        let seq = registry.clear_seq;
        if ids == ["_all"] {
            registry.clear_all_seq = seq;
        } else {
            for id in ids {
                // Fix5 P1: only a pending rollback can ever observe
                // this tombstone, and only for its own old id or
                // successor. Clears of any other id — including 404s
                // of never-published ids — leave no trace, so the map
                // stays bounded by 2 × pending rollbacks under
                // arbitrary unrelated clear traffic.
                if registry.watches_pending(id) {
                    registry.cleared.insert((*id).to_owned(), seq);
                }
            }
        }
        // Reclaim tombstones no pending rollback can observe
        // (fix4 P1); the ones just written predate no pending
        // capture only when no rollback is pending at all.
        registry.purge_cleared();
        let removed: Vec<_> = if ids == ["_all"] {
            registry
                .entries
                .drain()
                .map(|(_, context)| context)
                .collect()
        } else {
            ids.iter()
                .filter_map(|id| registry.entries.remove(*id))
                .collect()
        };
        // Registry mutation (fix6 P2): retry a previously failed
        // reaper spawn while work remains, so expiry supervision
        // resumes at the next activity instead of latching dead.
        if !registry.entries.is_empty() || registry.opening > 0 {
            let _ = Shared::ensure_reaping(&self.shared, &mut registry);
        }
        drop(registry);
        self.shared.changed.notify_one();
        removed.len()
    }

    #[cfg(test)]
    pub(crate) fn insert(&self, ctx: ScrollContext) -> String {
        self.reserve(&ctx.indices[0]).unwrap().publish(ctx).unwrap()
    }

    #[cfg(test)]
    pub(crate) fn take(&self, id: &str) -> Option<ScrollContext> {
        let mut registry = self.shared.live();
        self.shared.changed.notify_one();
        registry.entries.remove(id).flatten()
    }

    /// Test-only count of explicit-clear tombstones retained in the
    /// registry (fix4 P1: the map must stay bounded over the registry
    /// lifetime, including clears of unknown ids that answer 404).
    #[cfg(test)]
    pub(crate) fn cleared_len_for_test(&self) -> usize {
        self.shared.lock().cleared.len()
    }

    /// Test-only allocated capacity of the tombstone map: a map whose
    /// load fell well below its peak allocation must return capacity
    /// near the residual load, not retain the peak for the registry's
    /// lifetime.
    #[cfg(test)]
    pub(crate) fn cleared_capacity_for_test(&self) -> usize {
        self.shared.lock().cleared.capacity()
    }

    /// Test-only count of pending deferred rotations (D1 table:
    /// active cases; pre-D1 shim over `pending_rollbacks`).
    #[cfg(test)]
    pub(crate) fn pending_len_for_test(&self) -> usize {
        self.shared.lock().pending_rollbacks.len()
    }

    /// Test-only address of the pending storage allocation, if any
    /// (D1: the fixed table block; pre-D1 shim: the vec buffer).
    #[cfg(test)]
    pub(crate) fn pending_ptr_for_test(&self) -> Option<usize> {
        let registry = self.shared.lock();
        let pending = &registry.pending_rollbacks;
        if pending.capacity() == 0 {
            None
        } else {
            Some(pending.as_ptr() as usize)
        }
    }

    /// Test-only cleared flag of the pending rotation whose
    /// successor is `successor` (D1 case flag; pre-D1 shim derives
    /// it from the tombstone sequences).
    #[cfg(test)]
    pub(crate) fn pending_cleared_for_test(&self, successor: &str) -> Option<bool> {
        let registry = self.shared.lock();
        registry.pending_rollbacks.iter().find_map(|pending| {
            (pending.successor == successor).then(|| {
                registry.clear_all_seq > pending.clear_seq
                    || pending.old_id.as_ref().is_some_and(|old| {
                        registry
                            .cleared
                            .get(old)
                            .is_some_and(|seq| *seq > pending.clear_seq)
                    })
                    || registry
                        .cleared
                        .get(successor)
                        .is_some_and(|seq| *seq > pending.clear_seq)
            })
        })
    }

    /// Test-only count of pending rotations marked cleared.
    #[cfg(test)]
    pub(crate) fn pending_cleared_count_for_test(&self) -> usize {
        let registry = self.shared.lock();
        registry
            .pending_rollbacks
            .iter()
            .filter(|pending| {
                registry.clear_all_seq > pending.clear_seq
                    || pending.old_id.as_ref().is_some_and(|old| {
                        registry
                            .cleared
                            .get(old)
                            .is_some_and(|seq| *seq > pending.clear_seq)
                    })
                    || registry
                        .cleared
                        .get(&pending.successor)
                        .is_some_and(|seq| *seq > pending.clear_seq)
            })
            .count()
    }

    /// Test-only snapshot of the published entries after the `live()`
    /// expiry purge, as `(id, cursor, expires_at)`; a checked-out page
    /// (empty slot) is not published and stays out of the snapshot. Lets
    /// a test observe a rotation directly — old id gone AND a successor
    /// id present with the advanced cursor — instead of inferring it
    /// from a later 404, which expiry of a restored page could also
    /// explain.
    #[cfg(test)]
    pub(crate) fn published_for_test(&self) -> Vec<(String, usize, Instant)> {
        self.shared
            .live()
            .entries
            .iter()
            .filter_map(|(id, ctx)| {
                ctx.as_ref()
                    .map(|ctx| (id.clone(), ctx.cursor, ctx.expires_at))
            })
            .collect()
    }
}

fn invalid(reason: &str) -> OpenSearchError {
    OpenSearchError::request(
        StatusCode::BAD_REQUEST,
        "illegal_argument_exception",
        reason,
        None,
    )
}

pub(crate) async fn clear_scroll(
    State(state): State<AppState>,
    path: Option<Path<String>>,
    body: String,
) -> Result<(StatusCode, Json<Value>), OpenSearchError> {
    let value;
    let ids: Vec<&str> = if let Some(Path(ref ids)) = path {
        ids.split(',').collect()
    } else {
        value = serde_json::from_str::<Value>(&body).map_err(|_| invalid("Malformed content"))?;
        match &value["scroll_id"] {
            Value::String(id) => vec![id],
            Value::Array(list) => list
                .iter()
                .map(|id| id.as_str().ok_or_else(|| invalid("Invalid scroll_id")))
                .collect::<Result<_, _>>()?,
            _ => return Err(invalid("no scroll ids specified")),
        }
    };
    if ids.is_empty() || ids.contains(&"") {
        return Err(invalid("no scroll ids specified"));
    }
    // Validate the whole request first: a bad ID must not partially
    // clear earlier entries. A well-formed expired ID still returns 404.
    if ids != ["_all"] {
        if let Some(id) = ids.iter().find(|id| !crate::search::is_surch_scroll_id(id)) {
            return Err(OpenSearchError::request(
                StatusCode::BAD_REQUEST,
                "illegal_argument_exception",
                "Cannot parse scroll id",
                crate::search::scroll_id_parse_cause(id),
            ));
        }
    }
    let freed = state.scroll_table.clear(&ids);
    let status = if freed == 0 {
        StatusCode::NOT_FOUND
    } else {
        StatusCode::OK
    };
    Ok((status, Json(json!({"succeeded":true, "num_freed":freed}))))
}

pub(crate) async fn get_settings(State(state): State<AppState>) -> Json<Value> {
    let registry = state.scroll_table.shared.lock();
    let mut output = json!({"persistent":{},"transient":{}});
    for (group, count, bytes) in [
        ("persistent", registry.persistent, registry.persistent_bytes),
        ("transient", registry.transient, registry.transient_bytes),
    ] {
        if let Some(n) = count {
            output[group]["search"]["max_open_scroll_context"] = json!(n.to_string());
        }
        if let Some(n) = bytes {
            output[group]["search"]["max_open_scroll_bytes"] = json!(n.to_string());
        }
    }
    Json(output)
}

// Dynamic settings on this single node. Validate both groups before
// applying either. Null restores the lower-priority setting.
pub(crate) async fn update_settings(
    State(state): State<AppState>,
    body: String,
) -> Result<Json<Value>, OpenSearchError> {
    let value: Value = serde_json::from_str(&body).map_err(|_| invalid("Malformed content"))?;
    let groups = value
        .as_object()
        .ok_or_else(|| invalid("Expected settings"))?;
    let mut updates = Vec::new();
    let mut output = json!({"acknowledged":true,"persistent":{},"transient":{}});
    for (group, values) in groups {
        if !matches!(group.as_str(), "persistent" | "transient") || !values.is_object() {
            return Err(invalid("Expected persistent or transient settings"));
        }
        // Unrelated cluster settings are accepted as single-node no-ops.
        for (key, field) in [
            (MAX_OPEN, "max_open_scroll_context"),
            (MAX_BYTES, "max_open_scroll_bytes"),
        ] {
            let Some(value) = values.get(key).or_else(|| values.get("search")?.get(field)) else {
                continue;
            };
            let limit = if value.is_null() {
                None
            } else {
                let n = value
                    .as_u64()
                    .or_else(|| value.as_str()?.parse().ok())
                    .filter(|n| key != MAX_OPEN || *n <= i32::MAX as u64)
                    .ok_or_else(|| invalid(&format!("Invalid {key}")))?;
                output[group]["search"][field] = json!(n.to_string());
                Some(n)
            };
            updates.push((group, key == MAX_BYTES, limit));
        }
    }
    let mut registry = state.scroll_table.shared.lock();
    for (group, bytes, limit) in updates {
        match (group.as_str(), bytes) {
            ("persistent", true) => registry.persistent_bytes = limit,
            (_, true) => registry.transient_bytes = limit,
            ("persistent", false) => registry.persistent = limit.map(|n| n as usize),
            (_, false) => registry.transient = limit.map(|n| n as usize),
        }
    }
    Ok(Json(output))
}

/// Preserve the legacy matchID fallback for invalid keepalives.
pub fn parse_scroll_ttl(keepalive: &str) -> Duration {
    let trimmed = keepalive.trim();
    if trimmed.is_empty() {
        return DEFAULT_SCROLL_TTL;
    }
    // Split into digits + suffix (longest suffix first to handle `ms`).
    for (suffix, unit) in [
        ("ms", Duration::from_millis(1)),
        ("s", Duration::from_secs(1)),
        ("m", Duration::from_secs(60)),
        ("h", Duration::from_secs(3_600)),
    ] {
        if let Some(prefix) = trimmed.strip_suffix(suffix) {
            if let Ok(n) = prefix.trim().parse::<u64>() {
                return unit.saturating_mul(n.min(u32::MAX as u64) as u32);
            }
        }
    }
    if let Ok(n) = trimmed.parse::<u32>() {
        return Duration::from_secs(u64::from(n));
    }
    DEFAULT_SCROLL_TTL
}

fn generate_scroll_id() -> String {
    // UUID v4 → 32 hex chars, opaque + URL-safe + collision-resistant.
    // Matches the "base64-ish random" shape we promised; clients
    // treat the id as opaque so the exact encoding does not matter.
    Uuid::new_v4().simple().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::SearchRequest;

    fn empty_request() -> SearchRequest {
        SearchRequest {
            timeout: None,
            query: None,
            from: None,
            size: None,
            source: None,
            track_total_hits: None,
            sort: Vec::new(),
            highlight: None,
            min_score: None,
            track_scores: None,
            aggs: Vec::new(),
        }
    }

    #[test]
    fn parse_scroll_ttl_known_suffixes() {
        assert_eq!(parse_scroll_ttl("1m"), Duration::from_secs(60));
        assert_eq!(parse_scroll_ttl("30s"), Duration::from_secs(30));
        assert_eq!(parse_scroll_ttl("2h"), Duration::from_secs(7_200));
        assert_eq!(parse_scroll_ttl("500ms"), Duration::from_millis(500));
        assert_eq!(parse_scroll_ttl("5"), Duration::from_secs(5));
    }

    #[test]
    fn parse_scroll_ttl_garbage_falls_back_to_default() {
        assert_eq!(parse_scroll_ttl(""), DEFAULT_SCROLL_TTL);
        assert_eq!(parse_scroll_ttl("nope"), DEFAULT_SCROLL_TTL);
        assert_eq!(parse_scroll_ttl("1d"), DEFAULT_SCROLL_TTL);
    }

    #[test]
    fn scroll_budget_tracks_the_process_memory_cap() {
        // Exercise startup configuration without changing the environment
        // of other tests or relying on their initialization order.
        if std::env::var_os("SURCH_TEST_SCROLL_CHILD").is_none() {
            let status = std::process::Command::new(std::env::current_exe().unwrap())
                .arg("scroll_budget_tracks_the_process_memory_cap")
                .env("SURCH_TEST_SCROLL_CHILD", "1")
                .env("SURCH_MEMORY_LIMIT_BYTES", "4096")
                .status()
                .unwrap();
            assert!(status.success());
            return;
        }
        let table = ScrollTable::new();
        assert_eq!(default_max_bytes(), 8 << 30);
        let full = table.charge("docs", 8 << 30).unwrap();
        assert!(table.charge("docs", 1).is_err());
        drop(full);
        assert_eq!(table.used.load(Ordering::Relaxed), 0);
        table.shared.lock().persistent_bytes = Some(2048);
        assert!(table.charge("docs", 2048).is_ok());
    }

    #[test]
    fn scroll_charges_only_retired_allocations() {
        let app = AppState::default();
        let table = &app.scroll_table;
        app.index_document(
            "docs",
            "1",
            json!({"name": (0..1024).map(|n| format!("term{n}")).collect::<Vec<_>>() }),
        );
        app.refresh_index("docs").unwrap();
        let pin = || {
            let view = app.scroll_snapshot(&["docs".into()]).unwrap();
            view.charge_scroll(&app, "docs", 0).unwrap();
            view
        };
        let context = 8192 + 2 * 4;
        let a = pin();
        assert_eq!(table.used.load(Ordering::Relaxed), context);
        table.shared.lock().persistent_bytes = Some(2 * context);
        let b = pin();
        assert_eq!(table.used.load(Ordering::Relaxed), 2 * context);
        drop(b);
        app.index_document("docs", "2", json!({"name":"fresh"}));
        app.refresh_index("docs").unwrap();
        let after_append = table.used.load(Ordering::Relaxed);
        // Lot M2: merge-on-publish retired the writer's copy of the
        // pinned segment into the merged segment, so the pin now
        // carries the retired segment at its real bytes on top of its
        // flat pin charge.
        assert!(after_append > context);
        app.delete_document("docs", "1");
        // Tombstones keep the pinned segment alive without retiring it; a
        // mapping change rebuilds and retires the old allocation.
        assert_eq!(table.used.load(Ordering::Relaxed), after_append);
        app.set_mapping("docs", surch_index::mapping::IndexMapping::default());
        assert!(table.used.load(Ordering::Relaxed) > after_append);
        assert!(table.charge("docs", context).is_err());
        drop(a);
        assert_eq!(table.used.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn generation_charge_is_shared_and_released_by_the_last_reader() {
        let table = ScrollTable::new();
        let mut a = vec![];
        let mut b = vec![];
        let live = [1].into_iter().collect();
        for charges in [&mut a, &mut b] {
            table
                .pin_allocations("docs", &[(1, 16 << 30)], &live, charges)
                .unwrap();
        }
        assert_eq!(table.used.load(Ordering::Relaxed), 0);
        assert!(Arc::ptr_eq(&a[0], &b[0]));
        let context = table.charge("docs", 8192).unwrap();
        table.reconcile(|_| Default::default());
        drop(context);
        drop(a);
        assert_eq!(table.used.load(Ordering::Relaxed), 16 << 30);
        drop(b);
        assert_eq!(table.used.load(Ordering::Relaxed), 0);
        assert!(table.charge("docs", u64::MAX).is_err());
    }

    #[test]
    fn scroll_table_insert_take_roundtrip() {
        let table = ScrollTable::new();
        let ctx = ScrollContext {
            indices: vec!["deces".into()],
            snapshot: AppState::default(),
            request: empty_request(),
            cursor: 0,
            size: 1000,
            expires_at: Instant::now() + Duration::from_secs(60),
        };
        let id = table.insert(ctx);
        let taken = table.take(&id).expect("scroll id should be present");
        assert_eq!(taken.indices, ["deces"]);
        assert_eq!(taken.cursor, 0);
        assert_eq!(taken.size, 1000);
        assert!(table.take(&id).is_none(), "second take should miss");
    }

    #[test]
    fn scroll_table_unknown_id_returns_none() {
        let table = ScrollTable::new();
        assert!(table.take("does-not-exist").is_none());
    }

    #[test]
    fn scroll_table_drops_expired_entries() {
        let table = ScrollTable::new();
        let expired = ScrollContext {
            indices: vec!["deces".into()],
            snapshot: AppState::default(),
            request: empty_request(),
            cursor: 0,
            size: 1000,
            expires_at: Instant::now() - Duration::from_secs(1),
        };
        let id = table.insert(expired);
        assert!(table.take(&id).is_none());
    }

    fn context(ttl: Duration) -> ScrollContext {
        ScrollContext {
            indices: vec!["docs".into()],
            snapshot: AppState::default(),
            request: empty_request(),
            cursor: 1,
            size: 1,
            expires_at: Instant::now() + ttl,
        }
    }

    #[test]
    fn scroll_releases_snapshot_and_sleeper_without_another_request() {
        let table = ScrollTable::new();
        let ctx = context(Duration::from_millis(20));
        let snapshot = Arc::downgrade(&ctx.snapshot.scroll_table);
        table.insert(ctx);
        let start = Instant::now();
        while snapshot.upgrade().is_some() || Arc::strong_count(&table.shared) != 1 {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    #[test]
    fn review_clear_all_ignores_initial_reservations() {
        let table = ScrollTable::new();
        let slot = table.reserve("docs").unwrap();
        table.insert(context(Duration::from_secs(30)));
        assert_eq!(table.clear(&["_all"]), 1);
        let id = slot.publish(context(Duration::from_secs(30))).unwrap();
        assert!(table.page(&id).is_some());
    }

    #[test]
    fn review_page_drop_recovers_poisoned_registry() {
        let table = ScrollTable::new();
        let page = table.reserve("docs").unwrap();
        let _ = std::panic::catch_unwind(|| {
            let _guard = table.shared.registry.lock().unwrap();
            panic!("poison");
        });
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(page)));
        table.shared.registry.clear_poison();
        assert!(result.is_ok());
    }

    #[test]
    fn scroll_clear_wins_against_both_commit_and_rollback() {
        let table = ScrollTable::new();
        table.shared.registry.lock().unwrap().transient = Some(1);
        for commit in [true, false] {
            let ttl = Duration::from_secs(60);
            let id = table.insert(context(ttl));
            let page = table.page(&id).unwrap();
            assert!(table.reserve("docs").is_err());
            assert_eq!(table.clear(&[&id]), 1);
            if commit {
                assert!(page.advance(1, ttl).is_none());
            } else {
                drop(page);
            }
            assert!(table.page(&id).is_none());
            assert!(table.reserve("docs").is_ok());
        }
    }

    /// Fix4 P1 (tombstones): repeated clears — including of unknown
    /// ids answering 404 — must not grow the `cleared` map without
    /// bound. With no deferred rollback pending, every tombstone is
    /// already irrelevant to any future rollback (whose captured
    /// clear sequence is at least as recent), so the map must drain.
    #[test]
    fn scroll_cleared_tombstones_stay_bounded_without_pending_rollback() {
        let table = ScrollTable::new();
        for i in 0..512 {
            table.clear(&[&format!("{i:032x}")]);
        }
        assert_eq!(
            table.cleared_len_for_test(),
            0,
            "tombstones with no pending rollback must be purged, not retained"
        );
    }

    /// Fix4 P1 (tombstones): while a deferred rollback is pending, a
    /// late explicit clear of its successor must still be honored
    /// however many unrelated clears intervene — the purge must only
    /// reclaim tombstones no pending rollback can observe.
    #[test]
    fn scroll_pending_rollback_honors_late_clear_amid_unrelated_clears() {
        use surch_types::execution::ExecutionContext;
        let table = ScrollTable::new();
        let old_id = table.insert(context(Duration::from_secs(60)));
        let ctx = ExecutionContext::cancellable();
        ctx.arm_deferred_delivery();
        let page = table.page(&old_id).unwrap();
        let successor = page
            .advance_arbitrated(1, Duration::from_secs(60), &ctx)
            .unwrap()
            .unwrap();
        for i in 0..64 {
            table.clear(&[&format!("{i:032x}")]);
        }
        assert_eq!(table.clear(&[&successor]), 1);
        ctx.rollback_undelivered();
        assert!(
            table.published_for_test().is_empty(),
            "the late clear of the successor must defeat the pending rollback"
        );
    }

    /// Fix4 P1 (reaper re-arm): when the successor was the last entry
    /// and expired, the reaper purges it and stops. The rollback then
    /// reinserts the original (empty -&gt; nonempty transition): it must
    /// re-arm the reaper through the same path as other insertions, or
    /// the restored snapshot stays pinned past its expiry until the
    /// next registry access. Observation uses the raw lock only —
    /// `live()` would purge by itself and mask the defect.
    #[test]
    fn scroll_rollback_reinsertion_rearms_reaper() {
        use surch_types::execution::ExecutionContext;
        let table = ScrollTable::new();
        let original = table.insert(context(Duration::from_millis(600)));
        let ctx = ExecutionContext::cancellable();
        ctx.arm_deferred_delivery();
        let page = table.page(&original).unwrap();
        page.advance_arbitrated(1, Duration::from_millis(30), &ctx)
            .unwrap()
            .unwrap();

        // The reaper alone (no `live()` access from here) purges the
        // 30ms successor and stops on the empty registry.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() && !registry.reaping {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "reaper never purged the successor and stopped"
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        ctx.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert_eq!(
                registry.entries.len(),
                1,
                "the rollback must reinsert the original"
            );
            assert!(
                registry.reaping,
                "the rollback reinsertion must re-arm the reaper"
            );
        }

        // No further registry access: the re-armed reaper alone must
        // purge the restored entry at its original expiry.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "restored entry was never purged without another registry access"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Fix5 P1 (tombstone bound): while a rollback is pending, clears
    /// of ids it does not watch — here 512 never-published ids whose
    /// clears answer 404 — must leave no tombstone at all. A rollback
    /// captured at seq `s` consults only its own old id and its own
    /// successor, so the map stays bounded by twice the number of
    /// pending rollbacks however much unrelated clear traffic arrives.
    /// After settlement the emptied map also returns its capacity.
    #[test]
    fn scroll_pending_rollback_does_not_retain_unrelated_clears() {
        use surch_types::execution::ExecutionContext;
        let table = ScrollTable::new();
        let old_id = table.insert(context(Duration::from_secs(60)));
        let ctx = ExecutionContext::cancellable();
        ctx.arm_deferred_delivery();
        let page = table.page(&old_id).unwrap();
        let _successor = page
            .advance_arbitrated(1, Duration::from_secs(60), &ctx)
            .unwrap()
            .unwrap();
        for i in 0..512 {
            table.clear(&[&format!("{i:032x}")]);
        }
        assert_eq!(
            table.cleared_len_for_test(),
            0,
            "clears of ids no pending rollback watches must leave no tombstone"
        );
        ctx.rollback_undelivered();
        assert_eq!(table.cleared_len_for_test(), 0);
        assert_eq!(
            table.cleared_capacity_for_test(),
            0,
            "an emptied tombstone map must return its capacity"
        );
    }

    /// Fix5 P2 (spawn failure): when the rollback's reaper spawn
    /// fails, the failure must not be silently lost — the restored
    /// original cannot stay pinned past its expiry until the next
    /// access. The rollback degrades to a synchronous purge of the
    /// expired entries (here the restored original, already past its
    /// original expiry), `reaping` stays false so the next insertion
    /// retries the spawn, and that retry succeeds.
    #[test]
    fn scroll_rollback_spawn_failure_purges_expired_synchronously() {
        use surch_types::execution::ExecutionContext;
        let table = ScrollTable::new();
        let original = table.insert(context(Duration::from_millis(50)));
        let ctx = ExecutionContext::cancellable();
        ctx.arm_deferred_delivery();
        let page = table.page(&original).unwrap();
        page.advance_arbitrated(1, Duration::from_millis(20), &ctx)
            .unwrap()
            .unwrap();

        // The reaper alone purges the 20ms successor and stops; the
        // original's 50ms expiry passes too (raw lock only: `live()`
        // would purge by itself and mask the defect).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() && !registry.reaping {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "reaper never purged the successor and stopped"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        std::thread::sleep(Duration::from_millis(60));

        fail_next_reaper_spawn_for_test();
        ctx.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert!(
                registry.entries.is_empty(),
                "spawn failure must degrade to a synchronous purge, not leave the restored original pinned"
            );
            assert!(
                !registry.reaping,
                "a failed spawn stays retryable: the reaping flag must stay false"
            );
        }
        // The failure was not lost: the next ensure retries the spawn
        // and succeeds.
        {
            let mut registry = table.shared.lock();
            assert!(Shared::ensure_reaping(&table.shared, &mut registry));
            assert!(registry.reaping);
        }
    }

    /// Fix6 P1 (tombstone capacity): allocating N targeted tombstones
    /// grows the `cleared` map to its peak allocation; settling N-1 of
    /// the pending rollbacks (keeping the last marker useful) must
    /// return the capacity near the residual load (1), not retain the
    /// peak for the registry's lifetime. The emptied-map shrink of
    /// fix5 does not cover this case, and the fix5 fixture (512
    /// unrelated clears) never allocates a tombstone at all. The last
    /// tombstone must still defeat its rollback (nominal guard).
    #[test]
    fn scroll_cleared_capacity_returns_when_load_falls() {
        use surch_types::execution::ExecutionContext;
        const N: usize = 64;
        let table = ScrollTable::new();
        let mut contexts = Vec::new();
        let mut successors = Vec::new();
        for _ in 0..N {
            let old_id = table.insert(context(Duration::from_secs(60)));
            let ctx = ExecutionContext::cancellable();
            ctx.arm_deferred_delivery();
            let page = table.page(&old_id).unwrap();
            let successor = page
                .advance_arbitrated(1, Duration::from_secs(60), &ctx)
                .unwrap()
                .unwrap();
            successors.push(successor);
            contexts.push(ctx);
        }
        // Targeted clears of watched successors allocate N real
        // tombstones (one per pending rollback).
        for successor in &successors {
            assert_eq!(table.clear(&[successor]), 1);
        }
        assert_eq!(
            table.cleared_len_for_test(),
            N,
            "each watched clear must leave a real tombstone"
        );
        let peak = table.cleared_capacity_for_test();
        assert!(peak >= N, "peak capacity {peak} must cover {N} tombstones");
        // Settle N-1 rollbacks, keeping the last marker useful.
        for ctx in &contexts[..N - 1] {
            ctx.commit_delivered();
        }
        assert_eq!(table.cleared_len_for_test(), 1);
        let residual = table.cleared_capacity_for_test();
        assert!(
            residual <= 16,
            "capacity must fall back near the residual load (1), peak={peak} residual={residual}"
        );
        // Nominal guard: the last useful tombstone still blocks the
        // restoration of its original.
        contexts[N - 1].rollback_undelivered();
        assert!(
            table.published_for_test().is_empty(),
            "the last useful tombstone must still defeat the rollback"
        );
        assert_eq!(table.cleared_len_for_test(), 0);
    }

    /// Fix6 P2 (future expiry after spawn failure): when the
    /// rollback's spawn fails, the synchronous fallback is a single
    /// pass at a fixed instant — a restored original expiring AFTER
    /// that pass survives it. The next registry mutation retries the
    /// spawn through `ensure_reaping`; once it succeeds, the reaper
    /// alone (raw lock only below, no further `live()`) purges the
    /// original at its untouched expiry.
    #[test]
    fn scroll_rollback_spawn_failure_future_expiry_purged_after_next_ensure() {
        use surch_types::execution::ExecutionContext;
        let table = ScrollTable::new();
        let original = table.insert(context(Duration::from_millis(1500)));
        let ctx = ExecutionContext::cancellable();
        ctx.arm_deferred_delivery();
        let page = table.page(&original).unwrap();
        page.advance_arbitrated(1, Duration::from_millis(20), &ctx)
            .unwrap()
            .unwrap();

        // The reaper alone purges the 20ms successor and stops; the
        // original's 1500ms expiry is still far in the future (raw
        // lock only: `live()` would purge by itself and mask it).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() && !registry.reaping {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "reaper never purged the successor and stopped"
            );
            std::thread::sleep(Duration::from_millis(2));
        }

        fail_next_reaper_spawn_for_test();
        ctx.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert_eq!(
                registry.entries.len(),
                1,
                "a future-dated restored original survives the single synchronous fallback pass"
            );
            assert!(
                !registry.reaping,
                "a failed spawn stays retryable: the reaping flag must stay false"
            );
            let restored = registry.entries.values().next().unwrap().as_ref().unwrap();
            assert!(
                restored.expires_at > Instant::now(),
                "fixture requires a future expiry at rollback time"
            );
        }
        // The next registry mutation retries the spawn through
        // `ensure_reaping` (a clear of an unknown id removes nothing).
        assert_eq!(table.clear(&["ffffffffffffffffffffffffffffffff"]), 0);
        {
            let registry = table.shared.lock();
            assert!(
                registry.reaping,
                "the registry mutation must retry the spawn and re-arm the reaper"
            );
        }
        // No further registry access (`live()` would purge by itself):
        // the re-armed reaper alone purges at the original expiry.
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "restored entry was never purged without another registry access"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    /// Fix6 P2 (fallback double panic): the synchronous purge of the
    /// spawn-failure fallback extracts the expired contexts (here the
    /// restored original plus two charges panicking in their
    /// destructors, carried by the snapshot) and destroys them outside
    /// the lock. Each destruction needs its own unwind boundary
    /// (same pattern as `drop_deferred`): destroying the extracted vec
    /// in block lets the second panic fire while the first unwinds
    /// and aborts the process.
    #[test]
    fn scroll_rollback_spawn_failure_fallback_isolates_panicking_drops() {
        use surch_types::execution::ExecutionContext;
        struct PanicOnDrop(Arc<AtomicU64>);
        impl Drop for PanicOnDrop {
            fn drop(&mut self) {
                self.0.fetch_add(1, Ordering::Relaxed);
                panic!("scroll fallback destructor fixture panic");
            }
        }
        let dropped = Arc::new(AtomicU64::new(0));
        let table = ScrollTable::new();
        let original = table.insert(context(Duration::from_millis(50)));
        let ctx = ExecutionContext::cancellable();
        ctx.arm_deferred_delivery();
        let page = table.page(&original).unwrap();
        page.advance_arbitrated(1, Duration::from_millis(20), &ctx)
            .unwrap()
            .unwrap();

        // The reaper alone purges the 20ms successor and stops (raw
        // lock only, as in the fix5 spawn-failure fixture).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() && !registry.reaping {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "reaper never purged the successor and stopped"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
        // Two already-expired panicking charges, inserted under the
        // raw lock (no `live()` purge, and no reaper is running).
        {
            let mut registry = table.shared.lock();
            for i in 0..2 {
                let mut panicking = context(Duration::from_secs(60));
                panicking.expires_at = Instant::now() - Duration::from_secs(1);
                let payload = PanicOnDrop(dropped.clone());
                panicking.snapshot.before_cache_put = Some(Arc::new(move || {
                    let _ = std::hint::black_box(&payload);
                }));
                registry
                    .entries
                    .insert(format!("panicking-{i}"), Some(panicking));
            }
        }
        std::thread::sleep(Duration::from_millis(60));

        fail_next_reaper_spawn_for_test();
        ctx.rollback_undelivered();
        assert_eq!(
            dropped.load(Ordering::Relaxed),
            2,
            "both panicking destructors must be contained individually"
        );
        {
            let registry = table.shared.lock();
            assert!(
                registry.entries.is_empty(),
                "fallback must purge every expired entry despite panicking drops"
            );
            assert!(
                !registry.reaping,
                "a failed spawn stays retryable: the reaping flag must stay false"
            );
        }
    }

    fn wait_reaper_stopped(table: &ScrollTable) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() && !registry.reaping {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "reaper never purged the entries and stopped"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn wait_entries_empty(table: &ScrollTable) {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            {
                let registry = table.shared.lock();
                if registry.entries.is_empty() {
                    break;
                }
            }
            assert!(
                Instant::now() < deadline,
                "entries were never purged without another registry access"
            );
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn armed_ctx() -> surch_types::execution::ExecutionContext {
        let ctx = surch_types::execution::ExecutionContext::cancellable();
        ctx.arm_deferred_delivery();
        ctx
    }

    fn rotate(
        table: &ScrollTable,
        old: &str,
        successor_ttl: Duration,
    ) -> (String, surch_types::execution::ExecutionContext) {
        let ctx = armed_ctx();
        let page = table.page(old).unwrap();
        let successor = page
            .advance_arbitrated(1, successor_ttl, &ctx)
            .unwrap()
            .unwrap();
        (successor, ctx)
    }

    fn saturate_pending(
        table: &ScrollTable,
        n: usize,
    ) -> (
        Vec<(String, String)>,
        Vec<surch_types::execution::ExecutionContext>,
    ) {
        table.shared.lock().transient = Some(100_000);
        let mut pairs = Vec::with_capacity(n);
        let mut contexts = Vec::with_capacity(n);
        for _ in 0..n {
            let old = table.insert(context(Duration::from_secs(60)));
            let (successor, ctx) = rotate(table, &old, Duration::from_secs(60));
            pairs.push((old, successor));
            contexts.push(ctx);
        }
        (pairs, contexts)
    }

    /// D8 (red on 3e4cced): 1 000 unsettled deferred rotations must
    /// occupy a fixed physical budget — one marker per rotation at
    /// most, pointer-stable until the last case settles.
    #[test]
    fn scroll_pending_table_has_fixed_physical_budget() {
        let table = ScrollTable::new();
        assert_eq!(table.pending_ptr_for_test(), None);
        let (pairs, contexts) = saturate_pending(&table, 1000);
        assert_eq!(table.pending_len_for_test(), 1000);
        let ptr = table.pending_ptr_for_test();
        assert!(ptr.is_some(), "the pending storage must be allocated");
        for (old, successor) in &pairs {
            table.clear(&[old]);
            assert_eq!(table.clear(&[successor]), 1);
        }
        assert_eq!(table.pending_len_for_test(), 1000);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        assert_eq!(table.pending_cleared_count_for_test(), 1000);
        assert!(
            table.cleared_capacity_for_test() <= 1000,
            "variable tombstone storage must not exceed one marker per \
             pending rotation, capacity={}",
            table.cleared_capacity_for_test()
        );
        for ctx in &contexts[..999] {
            ctx.commit_delivered();
        }
        assert_eq!(table.pending_len_for_test(), 1);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        contexts[999].rollback_undelivered();
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(table.pending_ptr_for_test(), ptr);
    }

    /// D8 (red on 3e4cced): the 1 001st deferred rotation is
    /// rejected before publication without consuming the old id;
    /// after one settlement the replay succeeds.
    #[test]
    fn scroll_pending_table_full_rejects_rotation_without_consuming_old_id() {
        let table = ScrollTable::new();
        let (_pairs, contexts) = saturate_pending(&table, 1000);
        assert_eq!(table.pending_len_for_test(), 1000);
        let victim = table.insert(context(Duration::from_secs(60)));
        let (cursor, expires_at) = {
            let page = table.page(&victim).unwrap();
            (page.context().cursor, page.context().expires_at)
        };
        let ctx = armed_ctx();
        let page = table.page(&victim).unwrap();
        let result = page.advance_arbitrated(1, Duration::from_secs(60), &ctx);
        assert!(
            result.is_err(),
            "the 1001st rotation must be rejected, got {result:?} \
             pending_len={}",
            table.pending_len_for_test()
        );
        assert_eq!(table.pending_len_for_test(), 1000);
        // The rejected page dropped above restored the original:
        // old id, cursor and expiry intact.
        let page = table
            .page(&victim)
            .expect("the old id must survive a saturation rejection");
        assert_eq!(page.context().cursor, cursor);
        assert_eq!(page.context().expires_at, expires_at);
        drop(page);
        contexts[0].commit_delivered();
        assert_eq!(table.pending_len_for_test(), 999);
        let ctx = armed_ctx();
        let page = table.page(&victim).unwrap();
        let successor = page
            .advance_arbitrated(1, Duration::from_secs(60), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(table.pending_len_for_test(), 1000);
        assert!(table.page(&successor).is_some());
    }

    /// D8 (red on 3e4cced): a single spawn failure during a
    /// rollback reinsertion is retried immediately after the
    /// synchronous purge pass, so the reaper restarts and purges
    /// the future-dated restored original with no further activity.
    #[test]
    fn scroll_rollback_single_spawn_failure_recovers_without_activity() {
        let table = ScrollTable::new();
        let original = table.insert(context(Duration::from_millis(500)));
        let (_successor, ctx) = rotate(&table, &original, Duration::from_millis(20));
        wait_reaper_stopped(&table);
        fail_next_n_spawns_for_test(1);
        ctx.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert_eq!(registry.entries.len(), 1);
            assert!(
                registry.reaping,
                "a single spawn failure must be retried at once, not \
                 left pinned until the next access"
            );
        }
        wait_entries_empty(&table);
    }

    /// D8 (red on 3e4cced): after a double spawn failure left the
    /// reaper disarmed (`reaping == false`, restored entry present),
    /// settling a pending rotation by COMMIT is the next mutation
    /// event: it must restart the reaper, which then purges the
    /// restored entry autonomously.
    #[test]
    fn scroll_reaper_retry_on_pending_commit() {
        let table = ScrollTable::new();
        let original_a = table.insert(context(Duration::from_millis(800)));
        let (_succ_a, ctx_a) = rotate(&table, &original_a, Duration::from_millis(20));
        let original_b = table.insert(context(Duration::from_millis(800)));
        let (_succ_b, ctx_b) = rotate(&table, &original_b, Duration::from_millis(20));
        wait_reaper_stopped(&table);
        fail_next_n_spawns_for_test(2);
        ctx_a.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert!(
                !registry.reaping,
                "preparation: double spawn failure must leave the reaper disarmed"
            );
            assert_eq!(
                registry.entries.len(),
                1,
                "preparation: the restored entry must be present"
            );
        }
        ctx_b.commit_delivered();
        {
            let registry = table.shared.lock();
            assert!(
                registry.reaping,
                "the pending commit must retry the reaper spawn"
            );
        }
        wait_entries_empty(&table);
    }

    /// D8 (red on 3e4cced): same preparation; taking a page is the
    /// next mutation event and must restart the reaper before the
    /// page is dropped.
    #[test]
    fn scroll_reaper_retry_on_page_checkout() {
        let table = ScrollTable::new();
        let original = table.insert(context(Duration::from_millis(800)));
        let (_successor, ctx) = rotate(&table, &original, Duration::from_millis(20));
        wait_reaper_stopped(&table);
        fail_next_n_spawns_for_test(2);
        ctx.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert!(
                !registry.reaping,
                "preparation: double spawn failure must leave the reaper disarmed"
            );
            assert_eq!(registry.entries.len(), 1);
        }
        let page = table.page(&original).expect("the restored entry must page");
        {
            let registry = table.shared.lock();
            assert!(
                registry.reaping,
                "the page checkout must retry the reaper spawn"
            );
        }
        drop(page);
        wait_entries_empty(&table);
    }

    /// D8 (red on 3e4cced): same preparation; a settings update is
    /// the next mutation event and must restart the reaper.
    #[tokio::test]
    async fn scroll_reaper_retry_on_settings_update() {
        let app = AppState::default();
        let table = &app.scroll_table;
        let original = table.insert(context(Duration::from_millis(800)));
        let (_successor, ctx) = rotate(table, &original, Duration::from_millis(20));
        wait_reaper_stopped(table);
        fail_next_n_spawns_for_test(2);
        ctx.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert!(
                !registry.reaping,
                "preparation: double spawn failure must leave the reaper disarmed"
            );
            assert_eq!(registry.entries.len(), 1);
        }
        let _ = update_settings(
            State(app.clone()),
            r#"{"transient":{"search.max_open_scroll_context":"500"}}"#.to_owned(),
        )
        .await
        .unwrap();
        {
            let registry = table.shared.lock();
            assert!(
                registry.reaping,
                "the settings update must retry the reaper spawn"
            );
        }
        wait_entries_empty(table);
    }
}
