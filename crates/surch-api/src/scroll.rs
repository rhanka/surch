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
    // Fixed pending-rotation table (D1/D2, P1-2): one case per
    // deferred rotation published WITH an old id, reserved under
    // the registry lock at publication. `clear()` only flips the
    // `cleared` flag inside the cases matching its target (old id,
    // successor, or every case for `_all`) — it never needs new
    // storage, so no targeted clear can be lost, even at
    // saturation, and expiry (which never marks) stays
    // distinguishable from an explicit clear. The block allocates
    // lazily on first use and lives until the registry itself is
    // destroyed (last `Arc<Shared>` drop, A7): 65_016 structural
    // bytes per live registry at most.
    pending: Option<Box<PendingTable>>,
    persistent: Option<usize>,
    transient: Option<usize>,
    persistent_bytes: Option<u64>,
    transient_bytes: Option<u64>,
    reaping: bool,
}

/// Fixed capacity of the pending table (D2): twice the default
/// `search.max_open_scroll_context` limit of 500. A budget choice,
/// not a value derivable from workers, queue, or the configurable
/// open limit.
const PENDING_CAPACITY: usize = 1000;

/// Fixed-layout pending table (D1): active cases are the prefix
/// `rows[..len]`, insertion appends, settlement swap-removes with
/// the last active case and zeroes the freed slot. `repr(C)` with
/// the length prefix puts the structural budget at 8 + 1000 * 65
/// bytes for the block, plus 8 for the `Option<Box<_>>` —
/// 65_016 bytes per live registry, allocator overhead excluded.
#[repr(C)]
struct PendingTable {
    len: usize,
    rows: [PendingRollback; PENDING_CAPACITY],
}

impl PendingTable {
    /// Allocate the one fixed block on the heap, zeroed, without
    /// ever materializing it on the stack (A5; this crate denies
    /// `unsafe_code`, so the raw-pointer route is unavailable):
    /// the rows come from a `vec![...; PENDING_CAPACITY]`
    /// converted into a boxed slice, then into a boxed array, and
    /// the table struct literal is boxed directly — the only
    /// stack temporary is one 65-byte zero case.
    fn allocate() -> Box<Self> {
        let rows: Box<[PendingRollback; PENDING_CAPACITY]> =
            vec![PendingRollback::ZERO; PENDING_CAPACITY]
                .into_boxed_slice()
                .try_into()
                .unwrap_or_else(|_| panic!("vec length is PENDING_CAPACITY by construction"));
        Box::new(Self {
            len: 0,
            rows: *rows,
        })
    }
}

/// One deferred rotation with an old id, not yet settled: both
/// 32-byte ids it can be cleared by, and whether any such clear
/// (or `_all`) landed since publication. The successor is unique
/// per publication and identifies the case at settlement; no case
/// index is kept, since swap-removal moves cases (D5).
#[repr(C)]
#[derive(Clone, Copy)]
struct PendingRollback {
    old_id: [u8; 32],
    successor: [u8; 32],
    cleared: bool,
}

impl PendingRollback {
    const ZERO: Self = Self {
        old_id: [0; 32],
        successor: [0; 32],
        cleared: false,
    };
}

/// Verified 32-byte id conversion (A5): generated scroll ids are
/// 32 hex bytes by construction (`generate_scroll_id` /
/// `is_surch_scroll_id`); any other input converts to `None` and
/// callers skip it instead of panicking.
fn pending_id_bytes(id: &str) -> Option<[u8; 32]> {
    <[u8; 32]>::try_from(id.as_bytes()).ok()
}

impl Registry {
    fn pending_len(&self) -> usize {
        self.pending.as_ref().map_or(0, |table| table.len)
    }

    /// Explicit `work_pending` for the spawn-only primitive (A3a):
    /// entries present or an admission in flight. Pending cases
    /// alone are NOT work — the reaper may exit with cases
    /// outstanding (D6).
    fn work_pending(&self) -> bool {
        !self.entries.is_empty() || self.opening > 0
    }

    /// Saturation check WITHOUT allocating: a `None` table has
    /// every case free.
    fn pending_has_capacity(&self) -> bool {
        self.pending_len() < PENDING_CAPACITY
    }

    /// Append one case at `rows[len]`, allocating the fixed block
    /// on first use. Returns `false` when full (caller checks
    /// saturation first under the same lock, D4/A1).
    fn pending_insert(&mut self, case: PendingRollback) -> bool {
        let table = self.pending.get_or_insert_with(PendingTable::allocate);
        if table.len >= PENDING_CAPACITY {
            return false;
        }
        table.rows[table.len] = case;
        table.len += 1;
        true
    }

    /// Swap-remove the case identified by its successor and return
    /// it: settlement (rollback read or commit discard) frees
    /// exactly its own case, the last active case moves into the
    /// hole keeping its own marker, and the freed tail slot is
    /// zeroed so a reused case starts virgin (I7/I8). A `None`
    /// table allocates nothing (A5, guard on an unarbed path).
    fn pending_remove_by_successor(&mut self, successor: &[u8; 32]) -> Option<PendingRollback> {
        let table = self.pending.as_mut()?;
        let position = table.rows[..table.len]
            .iter()
            .position(|case| &case.successor == successor)?;
        let removed = table.rows[position];
        table.len -= 1;
        let last = table.len;
        table.rows[position] = table.rows[last];
        table.rows[last] = PendingRollback::ZERO;
        Some(removed)
    }

    /// Mark every case whose old id or successor is `target`
    /// (I3): chains mark both neighbouring rotations. Unknown or
    /// non-32-byte targets match nothing and leave no trace (I6).
    fn pending_mark_cleared(&mut self, target: &[u8; 32]) {
        if let Some(table) = &mut self.pending {
            for case in &mut table.rows[..table.len] {
                if &case.old_id == target || &case.successor == target {
                    case.cleared = true;
                }
            }
        }
    }

    /// `_all`: mark every active case (D4).
    fn pending_mark_all_cleared(&mut self) {
        if let Some(table) = &mut self.pending {
            for case in &mut table.rows[..table.len] {
                case.cleared = true;
            }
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
                return registry;
            }
            // The last reader can free an entire retired generation.
            drop(registry);
            drop_extracted_isolated(expired);
            registry = self.lock();
        }
    }

    // Spawn-only reaper arming primitive (A3a), called under the
    // registry lock: it NEVER purges expired entries and NEVER
    // releases the lock — expiry extraction belongs to the safe
    // post-mutation points (`live()`, the rollback fallback, A3b).
    // `work_pending` is explicit by contract: entries present OR
    // `opening > 0` at the call site, OR admission imminent in
    // `reserve()` (where no entry exists yet). With no work and no
    // running reaper it spawns nothing and reports `false`.
    //
    // Retry contract (D6): this is the single spawn path shared by
    // every mutation event — `reserve()`, page checkout,
    // arbitrated publication, `clear()` (even on 404), pending
    // commit, pending rollback, `ScrollPage::drop`, and
    // `update_settings()` — so a reaper that stopped on an empty
    // registry, or whose spawn failed, is rearmed at the next such
    // event instead of leaving a restored entry pinned past its
    // expiry until the next access. `reaping` is written `true`
    // only after a successful spawn; on failure it stays `false`
    // and the next event retries. At most this one shared reaper
    // is ever spawned, never a thread per mutation.
    //
    // Admission rule ("regle chaude", A3a): `reserve()` calls this
    // twice with `work_pending = true` and REFUSES admission
    // (`internal_server_error`, `opening` untouched) only after
    // both attempts fail — a first admission with no thread
    // budget may not silently proceed unsleepered, and a single
    // transient failure must not refuse either. Every other event
    // is non-refusing: `publish_arbitrated` ignores the result.
    //
    // Bounded degradation (D7/A3): after two failed attempts (the
    // rollback pairs its attempt with a synchronous purge pass and
    // ONE immediate second attempt if work remains, A3b) and no
    // further registry activity, future-dated entries stay pinned
    // past their expiry until the next access (`live()` purges on
    // access) or the next mutation event retries the spawn — the
    // same semantics as a registry with no reaper at all. There is
    // deliberately NO active retry loop: silence plus two spawn
    // refusals pins until the next event, by design.
    fn ensure_reaping(shared: &Arc<Shared>, registry: &mut Registry, work_pending: bool) -> bool {
        if registry.reaping {
            return true;
        }
        if !work_pending {
            return false;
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

/// Settles one pending deferred rotation when its closure leaves
/// the deferred vecs — after the rollback ran, or when commit
/// discards it without running (D5/A2). Captured by the rollback
/// closure registered in `publish_arbitrated`.
///
/// Sequencing (A2, no disarming): on the rollback path the closure
/// itself swap-removes the case under the registry lock and reads
/// its `cleared` flag in the same critical section, releases the
/// lock, and only then drops this guard — whose search by
/// successor then finds nothing and no-ops. On the commit path
/// this drop IS the settlement: it swap-removes the case without
/// restoration. Either way the drop is a D6 mutation event for
/// the reaper: it retries the spawn-only primitive when work
/// remains (the rollback closure's post-purge second attempt is
/// the other half of its two-attempt budget, A3b).
struct PendingRollbackGuard {
    shared: Arc<Shared>,
    successor: String,
}

impl Drop for PendingRollbackGuard {
    fn drop(&mut self) {
        let mut registry = self.shared.lock();
        if let Some(successor) = pending_id_bytes(&self.successor) {
            registry.pending_remove_by_successor(&successor);
        }
        let work = registry.work_pending();
        let _ = Shared::ensure_reaping(&self.shared, &mut registry, work);
        drop(registry);
        self.shared.changed.notify_one();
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
    ) -> Result<Option<String>, OpenSearchError> {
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
    ///
    /// Saturation (D4): an armed rotation WITH an old id needs a
    /// pending case, reserved here under both locks before
    /// anything is consumed. A full table rejects with 429
    /// (`es_rejected_execution_exception`) BEFORE the old entry is
    /// removed and before `opening` is decremented — the page
    /// drops uncommitted, restoring the original under its old
    /// id, cursor and expiry untouched, and the rotation replays
    /// once a case settles. Initial openings (no old id) and
    /// unarmed publications use no case (D3).
    pub(crate) fn publish_arbitrated(
        mut self,
        ctx: ScrollContext,
        context: &surch_types::execution::ExecutionContext,
    ) -> Result<Option<String>, OpenSearchError> {
        let mut registry = self.table.shared.lock();
        let mut deferred = context.lock_deferred_delivery();
        context.finish().map_err(OpenSearchError::from)?;
        #[cfg(test)]
        crate::search_executor::pause_after_finish_if_armed();
        if context.is_abandoned() {
            return Err(OpenSearchError::from(
                surch_types::execution::CancelCause::ClientDisconnected,
            ));
        }
        // A1 order under both locks, no relaxation: finish() /
        // abandonment above unchanged, then PRESENCE WITHOUT
        // REMOVAL — a clear that already won yields the existing
        // `Ok(None)` (404) with nothing consumed here (this page's
        // drop finds no slot to restore into).
        if let Some(id) = &self.id {
            if !registry.entries.contains_key(id) {
                return Ok(None);
            }
        }
        let id = generate_scroll_id();
        // Saturation next, still before any removal or the
        // `opening` decrement: only an armed rotation carrying an
        // old id reserves a case. Ids are 32-byte by construction;
        // a non-convertible old id (unreachable in production)
        // needs no case and keeps its caseless rollback.
        let case = match (&self.id, deferred.is_armed()) {
            (Some(old_id), true) => match (pending_id_bytes(old_id), pending_id_bytes(&id)) {
                (Some(old), Some(successor)) => Some(PendingRollback {
                    old_id: old,
                    successor,
                    cleared: false,
                }),
                _ => None,
            },
            _ => None,
        };
        if case.is_some() && !registry.pending_has_capacity() {
            return Err(OpenSearchError::search_rejected(
                "pending scroll rotations limit [1000]",
            ));
        }
        // Removal, successor insertion, case reservation and
        // rollback registration all happen in this same critical
        // section, so a concurrent clear of either id either
        // precedes publication (presence check / 404 above) or
        // lands on the already-registered case (D5).
        if let Some(old_id) = &self.id {
            registry.entries.remove(old_id);
        } else {
            registry.opening -= 1;
        }
        registry.entries.insert(id.clone(), Some(ctx));
        if let Some(case) = case {
            registry.pending_insert(case);
        }
        if deferred.is_armed() {
            let shared = self.table.shared.clone();
            let successor = id.clone();
            let old_id = self.id.clone();
            let original = self.original.clone();
            // The pending case (when this rotation carries an old
            // id) was reserved above in this same critical section:
            // any later clear of either id lands on it. Initial
            // openings register no case and keep the caseless
            // rollback below (remove the successor, nothing to
            // restore), as do non-convertible old ids.
            let guard = PendingRollbackGuard {
                shared: self.table.shared.clone(),
                successor: successor.clone(),
            };
            deferred.defer_rollback(Box::new(move || {
                let mut registry = shared.lock();
                registry.entries.remove(&successor);
                // A2 sequencing: read the marker and swap-remove
                // THIS case under the same lock as the successor
                // removal and the restore decision. An explicit
                // clear of the old id, of the successor, or `_all`
                // after publication wins: the original must not be
                // resurrected (I3/I5). Mere expiry of the successor
                // (purged by `live()`/reaper; expiry never marks)
                // leaves the flag false, so the original restores
                // at its untouched expiry (I4). A caseless rollback
                // (initial opening) finds no case and restores
                // nothing, `original`/`old_id` being `None` there.
                let explicitly_cleared = match pending_id_bytes(&successor)
                    .and_then(|successor| registry.pending_remove_by_successor(&successor))
                {
                    Some(case) => case.cleared,
                    None => false,
                };
                if !explicitly_cleared {
                    if let (Some(old_id), Some(original)) = (old_id, original) {
                        registry.entries.entry(old_id).or_insert(Some(original));
                    }
                }
                drop(registry);
                shared.changed.notify_one();
                // A2: only now drop the guard, lock released. Its
                // successor search finds no case (removed above)
                // and no-ops; its drop is also this event's FIRST
                // reaper spawn attempt (D6 rollback event).
                drop(guard);
                // A3b post-mutation purge point (rollback only;
                // `live()` purges at every other access): extract
                // the entries expired at a fixed instant —
                // including a just-restored original whose untouched
                // expiry already passed — under the `live()`
                // discipline: extract under the lock, destroy the
                // contexts only after releasing it (a context drop
                // can re-enter the registry), each under its own
                // unwind boundary via `drop_extracted_isolated`
                // (fix6 P2, never a block double-panic).
                let expired = {
                    let mut registry = shared.lock();
                    let now = Instant::now();
                    registry
                        .entries
                        .extract_if(|_, ctx| ctx.as_ref().is_some_and(|c| c.expires_at <= now))
                        .collect::<Vec<_>>()
                };
                drop_extracted_isolated(expired);
                // Second and last attempt of this event, ONLY if
                // work subsists after the purge (A3b): a single
                // transient spawn failure recovers here with no
                // further activity; two failures leave `reaping`
                // false for the next D6 event (D7 degradation, no
                // active loop).
                let mut registry = shared.lock();
                let work = registry.work_pending();
                let _ = Shared::ensure_reaping(&shared, &mut registry, work);
            }));
        }
        // Publication is a D6 mutation event: retry a previously
        // failed reaper spawn, non-refusing (A3a) — failure
        // degrades as documented on `ensure_reaping` (pinned
        // until the next access/event). Work is explicit: the
        // successor was just inserted.
        let work = registry.work_pending();
        let _ = Shared::ensure_reaping(&self.table.shared, &mut registry, work);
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
        // Restoring the original is a D6 mutation event: retry a
        // previously failed reaper spawn when work remains.
        let work = registry.work_pending();
        let _ = Shared::ensure_reaping(&self.table.shared, &mut registry, work);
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
        // Hot admission rule (A3a): TWO spawn-only attempts with
        // admission imminent (`work_pending = true` even though no
        // entry exists yet); refuse only after both fail, leaving
        // `opening` untouched. One transient failure must not
        // refuse admission.
        if !Shared::ensure_reaping(&self.shared, &mut registry, true)
            && !Shared::ensure_reaping(&self.shared, &mut registry, true)
        {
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
        let original = registry.entries.get_mut(id).and_then(|slot| slot.take());
        // Page checkout is a D6 mutation event (production `page`;
        // the cfg(test) `take` helper below is excluded, A7):
        // retry the reaper spawn now — on a hit while the page is
        // held, not only when it drops; on a miss likewise, the
        // `live()` purge above already ran. The checked-out slot
        // keeps `entries` nonempty, so work is explicit.
        let work = registry.work_pending();
        let _ = Shared::ensure_reaping(&self.shared, &mut registry, work);
        original.map(|original| ScrollPage {
            table: self,
            id: Some(id.to_owned()),
            original: Some(original),
            committed: false,
        })
    }

    pub(crate) fn clear(&self, ids: &[&str]) -> usize {
        // `live()` first: expired entries purge here, but expiry
        // never marks a case (I4) — marking below runs regardless
        // of whether the entry is still present, so a clear of an
        // already-expired successor still defeats its rollback.
        let mut registry = self.shared.live();
        // D4 marking ONLY: flipping `cleared` inside existing
        // fixed cases needs no new storage, so every targeted
        // clear is honored even at saturation and even when it
        // answers 404 (`num_freed` below counts only entries
        // actually removed, I6). `_all` marks every active case.
        // Non-32-byte ids are skipped without panicking (A5) and
        // unwatched ids match no case: no trace either way.
        if ids == ["_all"] {
            registry.pending_mark_all_cleared();
        } else {
            for id in ids {
                if let Some(target) = pending_id_bytes(id) {
                    registry.pending_mark_cleared(&target);
                }
            }
        }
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
        // Clear is a D6 mutation event — retry even on a 404
        // (`removed` empty): expiry supervision resumes at the
        // next activity instead of latching dead. The primitive
        // itself decides on explicit work.
        let work = registry.work_pending();
        let _ = Shared::ensure_reaping(&self.shared, &mut registry, work);
        drop(registry);
        self.shared.changed.notify_one();
        removed.len()
    }

    #[cfg(test)]
    pub(crate) fn insert(&self, ctx: ScrollContext) -> String {
        self.reserve(&ctx.indices[0]).unwrap().publish(ctx).unwrap()
    }

    // cfg(test) helpers `publish`/`take` are NOT D6 mutation
    // events (A7): no reaper retry here — fixtures that need the
    // event use the production paths (`page`, `publish_arbitrated`).
    #[cfg(test)]
    pub(crate) fn take(&self, id: &str) -> Option<ScrollContext> {
        let mut registry = self.shared.live();
        self.shared.changed.notify_one();
        registry.entries.remove(id).flatten()
    }

    /// Test-only count of active pending cases (D1 table length).
    /// Replaces the pre-D1 tombstone-map observations: the fixed
    /// block is the only clear-related storage left.
    #[cfg(test)]
    pub(crate) fn pending_len_for_test(&self) -> usize {
        self.shared.lock().pending_len()
    }

    /// Test-only address of the fixed pending block, if allocated
    /// (A6: the living allocation — pointer must stay stable
    /// through 1000 -> 1 -> 0 -> reuse transitions).
    #[cfg(test)]
    pub(crate) fn pending_ptr_for_test(&self) -> Option<usize> {
        self.shared
            .lock()
            .pending
            .as_ref()
            .map(|table| std::ptr::addr_of!(**table) as usize)
    }

    /// Test-only cleared flag of the pending case whose successor
    /// is `successor`; `None` when no such case is active.
    #[cfg(test)]
    pub(crate) fn pending_cleared_for_test(&self, successor: &str) -> Option<bool> {
        let registry = self.shared.lock();
        let successor = pending_id_bytes(successor)?;
        let table = registry.pending.as_ref()?;
        table.rows[..table.len]
            .iter()
            .find(|case| case.successor == successor)
            .map(|case| case.cleared)
    }

    /// Test-only count of active pending cases marked cleared.
    #[cfg(test)]
    pub(crate) fn pending_cleared_count_for_test(&self) -> usize {
        let registry = self.shared.lock();
        registry.pending.as_ref().map_or(0, |table| {
            table.rows[..table.len]
                .iter()
                .filter(|case| case.cleared)
                .count()
        })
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
    // Settings application is a D6 mutation event: retry the
    // reaper spawn after the parameters are in, then wake a
    // running sleeper to recompute its wake-up.
    let work = registry.work_pending();
    let _ = Shared::ensure_reaping(&state.scroll_table.shared, &mut registry, work);
    drop(registry);
    state.scroll_table.shared.changed.notify_one();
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

    /// Fix4 P1 (tombstones), D1 form: repeated clears — including
    /// of unknown ids answering 404 — must leave no trace at all.
    /// With no deferred rollback pending there is no case to mark,
    /// and clearing alone must never allocate the fixed block.
    #[test]
    fn scroll_cleared_tombstones_stay_bounded_without_pending_rollback() {
        let table = ScrollTable::new();
        for i in 0..512 {
            table.clear(&[&format!("{i:032x}")]);
        }
        assert_eq!(
            table.pending_len_for_test(),
            0,
            "clears with no pending rollback must leave no case behind"
        );
        assert_eq!(
            table.pending_ptr_for_test(),
            None,
            "clearing alone must not allocate the pending block"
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
        // Inverse order (D8): the targeted clear lands FIRST, then
        // unrelated clears intervene — the marker must survive the
        // later traffic exactly the same.
        let old_id = table.insert(context(Duration::from_secs(60)));
        let (successor, ctx) = rotate(&table, &old_id, Duration::from_secs(60));
        assert_eq!(table.clear(&[&successor]), 1);
        for i in 0..64 {
            table.clear(&[&format!("{i:032x}")]);
        }
        ctx.rollback_undelivered();
        assert!(
            table.published_for_test().is_empty(),
            "a clear preceding unrelated clears must still defeat the rollback"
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

    /// Fix5 P1 (tombstone bound), D1 form: while a rollback is
    /// pending, clears of ids it does not watch — here 512
    /// never-published ids whose clears answer 404 — must mark
    /// nothing and consume nothing. The one real case and its
    /// fixed block stay put, and after settlement the block is
    /// retained at the same address with length zero (the D1
    /// replacement for the old capacity-return assertions: the
    /// physical budget never grows with clear traffic).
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
        let ptr = table.pending_ptr_for_test();
        assert_eq!(table.pending_len_for_test(), 1);
        for i in 0..512 {
            table.clear(&[&format!("{i:032x}")]);
        }
        assert_eq!(
            table.pending_cleared_count_for_test(),
            0,
            "clears of unwatched ids must mark no case"
        );
        assert_eq!(table.pending_len_for_test(), 1);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        ctx.rollback_undelivered();
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(
            table.pending_ptr_for_test(),
            ptr,
            "the fixed block must be retained, pointer-stable, at load zero"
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
        // and succeeds. Explicit work_pending=true (A3a primitive):
        // the registry is empty here, so this manual retry stands
        // in for an imminent admission.
        {
            let mut registry = table.shared.lock();
            assert!(Shared::ensure_reaping(&table.shared, &mut registry, true));
            assert!(registry.reaping);
        }
    }

    /// Fix6 P1 (tombstone capacity), D1 physical form: N targeted
    /// clears mark N cases inside the ONE fixed block; settling
    /// N-1 of the pending rollbacks (keeping the last marker
    /// useful) drops the physical load 64 -> 1 -> 0 at a CONSTANT
    /// block address — no variable storage ever grew, so there is
    /// no peak allocation to return. The last marker must still
    /// defeat its rollback (nominal guard).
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
        for successor in &successors {
            assert_eq!(table.clear(&[successor]), 1);
        }
        assert_eq!(
            table.pending_len_for_test(),
            N,
            "each watched clear must mark its existing case"
        );
        assert_eq!(table.pending_cleared_count_for_test(), N);
        let ptr = table.pending_ptr_for_test();
        assert!(ptr.is_some());
        // Settle N-1 rollbacks, keeping the last marker useful.
        for ctx in &contexts[..N - 1] {
            ctx.commit_delivered();
        }
        assert_eq!(table.pending_len_for_test(), 1);
        assert_eq!(table.pending_cleared_count_for_test(), 1);
        assert_eq!(
            table.pending_ptr_for_test(),
            ptr,
            "the physical block must not move or shrink at load 1"
        );
        // Nominal guard: the last useful marker still blocks the
        // restoration of its original.
        contexts[N - 1].rollback_undelivered();
        assert!(
            table.published_for_test().is_empty(),
            "the last useful marker must still defeat the rollback"
        );
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(
            table.pending_ptr_for_test(),
            ptr,
            "the physical block must be retained at load 0"
        );
    }

    /// Fix6 P2 (future expiry after spawn failure), D7/A4 form:
    /// TWO counted spawn failures are injected so BOTH rollback
    /// attempts miss (guard attempt + post-purge second attempt,
    /// A3b) — the degraded case. The synchronous fallback is a
    /// single pass at a fixed instant — a restored original
    /// expiring AFTER that pass survives it. The next registry
    /// mutation retries the spawn through `ensure_reaping`; once
    /// it succeeds, the reaper alone (raw lock only below, no
    /// further `live()`) purges the original at its untouched
    /// expiry.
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

        fail_next_n_spawns_for_test(2);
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

    /// D8: 1 000 unsettled deferred rotations occupy the fixed
    /// physical budget — 65_016 structural bytes (D2), one living
    /// allocation whose address is stable through the
    /// 1000 -> 1 -> 0 -> reuse transitions (A6), and clearing both
    /// ids of every rotation marks cases in place without moving
    /// or growing anything.
    #[test]
    fn scroll_pending_table_has_fixed_physical_budget() {
        assert_eq!(std::mem::size_of::<PendingRollback>(), 65);
        assert_eq!(std::mem::size_of::<PendingTable>(), 65_008);
        assert_eq!(std::mem::size_of::<Option<Box<PendingTable>>>(), 8);
        assert_eq!(
            std::mem::size_of::<PendingTable>() + std::mem::size_of::<Option<Box<PendingTable>>>(),
            65_016,
            "structural budget per live registry (D2)"
        );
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
        for ctx in &contexts[..999] {
            ctx.commit_delivered();
        }
        assert_eq!(table.pending_len_for_test(), 1);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        contexts[999].rollback_undelivered();
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        // Reuse after full settlement: same living block, and the
        // recycled case starts virgin (cleared=false, I7).
        let old = table.insert(context(Duration::from_secs(60)));
        let (successor, ctx) = rotate(&table, &old, Duration::from_secs(60));
        assert_eq!(table.pending_len_for_test(), 1);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        assert_eq!(table.pending_cleared_for_test(&successor), Some(false));
        ctx.commit_delivered();
    }

    /// D8: the 1 001st deferred rotation is rejected 429 before
    /// publication without consuming the old id, cursor, or
    /// expiry (A1: saturation precedes every consumption); after
    /// one settlement the replay succeeds.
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
        match result {
            Err(error) => {
                assert_eq!(error.status, 429);
                assert_eq!(error.error.error_type, "es_rejected_execution_exception");
                assert!(
                    error
                        .error
                        .reason
                        .contains("pending scroll rotations limit [1000]"),
                    "unexpected rejection reason: {}",
                    error.error.reason
                );
            }
            Ok(successor) => panic!(
                "the 1001st rotation must be rejected, got {successor:?} \
                 pending_len={}",
                table.pending_len_for_test()
            ),
        }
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

    /// D8: a single spawn failure during a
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

    /// D8: after a double spawn failure left the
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

    /// D8: same preparation; taking a page is the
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

    /// D8: same preparation; a settings update is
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

    /// Garde-fou D4: at a FULL table, targeted clears are still
    /// honored in every form — old id, successor, already-expired
    /// successor, and `_all` — with no resurrection anywhere (I5).
    #[test]
    fn scroll_pending_table_full_honors_targeted_clear() {
        let table = ScrollTable::new();
        let (pairs, contexts) = saturate_pending(&table, 999);
        let old_expired = table.insert(context(Duration::from_secs(60)));
        let (succ_expired, ctx_expired) = rotate(&table, &old_expired, Duration::from_millis(20));
        assert_eq!(table.pending_len_for_test(), 1000);
        let published_contains = |id: &str| {
            table
                .published_for_test()
                .iter()
                .any(|(published, _, _)| published == id)
        };

        // Old-id clear (404: the entry was replaced by the successor).
        let (old0, succ0) = &pairs[0];
        assert_eq!(table.clear(&[old0]), 0);
        assert_eq!(table.pending_cleared_for_test(succ0), Some(true));
        contexts[0].rollback_undelivered();
        assert!(!published_contains(old0), "old-id clear must block restore");
        assert_eq!(table.pending_len_for_test(), 999);

        // Successor clear.
        let (old1, succ1) = &pairs[1];
        assert_eq!(table.clear(&[succ1]), 1);
        assert_eq!(table.pending_cleared_for_test(succ1), Some(true));
        contexts[1].rollback_undelivered();
        assert!(
            !published_contains(old1),
            "successor clear must block restore"
        );
        assert_eq!(table.pending_len_for_test(), 998);

        // Already-expired successor: expiry alone never marks (I4),
        // but a clear landing after expiry still marks (I5).
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !table.shared.lock().entries.contains_key(&succ_expired) {
                break;
            }
            assert!(Instant::now() < deadline, "successor never expired out");
            std::thread::sleep(Duration::from_millis(2));
        }
        assert_eq!(table.pending_cleared_for_test(&succ_expired), Some(false));
        assert_eq!(table.clear(&[&old_expired]), 0);
        assert_eq!(table.pending_cleared_for_test(&succ_expired), Some(true));
        ctx_expired.rollback_undelivered();
        assert!(
            !published_contains(&old_expired),
            "clear after successor expiry must block restore"
        );
        assert_eq!(table.pending_len_for_test(), 997);

        // `_all` marks every remaining case and drains the entries.
        assert_eq!(table.clear(&["_all"]), 997);
        assert_eq!(table.pending_cleared_count_for_test(), 997);
        contexts[2].rollback_undelivered();
        assert!(
            !published_contains(&pairs[2].0),
            "_all clear must block restore"
        );
    }

    /// Garde-fou D4/I6: at a full table, 512 unknown clears before
    /// AND after a targeted clear change neither the occupation,
    /// the block address, nor the marker count beyond the target.
    #[test]
    fn scroll_pending_table_full_ignores_unrelated_clears() {
        let table = ScrollTable::new();
        let (pairs, _contexts) = saturate_pending(&table, 1000);
        let ptr = table.pending_ptr_for_test();
        assert_eq!(table.pending_len_for_test(), 1000);
        assert_eq!(table.pending_cleared_count_for_test(), 0);
        for i in 0..512 {
            assert_eq!(table.clear(&[&format!("{i:032x}")]), 0);
        }
        assert_eq!(table.pending_len_for_test(), 1000);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        assert_eq!(table.pending_cleared_count_for_test(), 0);
        let (old0, succ0) = &pairs[0];
        assert_eq!(table.clear(&[old0]), 0);
        assert_eq!(table.pending_cleared_for_test(succ0), Some(true));
        for i in 1000..1512 {
            assert_eq!(table.clear(&[&format!("{i:032x}")]), 0);
        }
        assert_eq!(table.pending_len_for_test(), 1000);
        assert_eq!(table.pending_ptr_for_test(), ptr);
        assert_eq!(table.pending_cleared_count_for_test(), 1);
        assert_eq!(table.pending_cleared_for_test(succ0), Some(true));
    }

    /// Garde-fous D5/A6: swap-removal preserves the moved case's
    /// marker (explicit sequence: mark the last case, commit the
    /// middle one, roll back the marked last one), the freed slot
    /// is reused without inheriting its marker (I7/I8), and a
    /// chained clear of B marks both A->B and B->C (I3).
    #[test]
    fn scroll_pending_swap_remove_preserves_other_markers() {
        let table = ScrollTable::new();
        let published_contains = |id: &str| {
            table
                .published_for_test()
                .iter()
                .any(|(published, _, _)| published == id)
        };

        // Chain I3: A -> B -> C, clear(B) marks both cases.
        let a = table.insert(context(Duration::from_secs(60)));
        let (b, ctx_ab) = rotate(&table, &a, Duration::from_secs(60));
        let (c, ctx_bc) = rotate(&table, &b, Duration::from_secs(60));
        assert_eq!(table.pending_len_for_test(), 2);
        assert_eq!(table.clear(&[&b]), 0);
        assert_eq!(table.pending_cleared_for_test(&b), Some(true));
        assert_eq!(table.pending_cleared_for_test(&c), Some(true));
        ctx_bc.rollback_undelivered();
        assert!(!published_contains(&b), "clear(B) must block B->C restore");
        assert_eq!(table.pending_cleared_for_test(&b), Some(true));
        ctx_ab.rollback_undelivered();
        assert!(!published_contains(&a), "clear(B) must block A->B restore");
        assert_eq!(table.pending_len_for_test(), 0);

        // Explicit swap sequence over three independent cases.
        let x = table.insert(context(Duration::from_secs(60)));
        let (sx, ctx_x) = rotate(&table, &x, Duration::from_secs(60));
        let y = table.insert(context(Duration::from_secs(60)));
        let (sy, ctx_y) = rotate(&table, &y, Duration::from_secs(60));
        let z = table.insert(context(Duration::from_secs(60)));
        let (sz, ctx_z) = rotate(&table, &z, Duration::from_secs(60));
        assert_eq!(table.clear(&[&sz]), 1);
        assert_eq!(table.pending_cleared_for_test(&sz), Some(true));
        // Commit the MIDDLE case: the last case (marked Z) moves
        // into its hole and must keep its marker.
        ctx_y.commit_delivered();
        assert_eq!(table.pending_len_for_test(), 2);
        assert_eq!(table.pending_cleared_for_test(&sz), Some(true));
        assert_eq!(table.pending_cleared_for_test(&sx), Some(false));
        assert_eq!(table.pending_cleared_for_test(&sy), None);
        ctx_z.rollback_undelivered();
        assert!(!published_contains(&z), "the moved marker must still win");
        assert!(published_contains(&sx));
        // Reuse: a fresh rotation in a recycled case starts virgin.
        let w = table.insert(context(Duration::from_secs(60)));
        let (sw, ctx_w) = rotate(&table, &w, Duration::from_secs(60));
        assert_eq!(table.pending_cleared_for_test(&sw), Some(false));
        ctx_w.rollback_undelivered();
        assert!(
            published_contains(&w),
            "a reused case must not inherit a stale marker"
        );
        ctx_x.commit_delivered();
    }

    /// Garde-fou D1/I7: a clear landing BEFORE a rotation's
    /// publication leaves no trace that can poison a later,
    /// unrelated rotation — temporal separation without any
    /// sequence counter.
    #[test]
    fn scroll_pending_clear_before_publication_does_not_poison_future_rotation() {
        let table = ScrollTable::new();
        let id = table.insert(context(Duration::from_secs(60)));
        let page = table.page(&id).unwrap();
        assert_eq!(table.clear(&[&id]), 1);
        assert!(page.advance(1, Duration::from_secs(60)).is_none());
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(table.pending_ptr_for_test(), None);
        assert_eq!(table.clear(&["ffffffffffffffffffffffffffffffff"]), 0);
        let later = table.insert(context(Duration::from_secs(60)));
        let (successor, ctx) = rotate(&table, &later, Duration::from_secs(60));
        assert_eq!(table.pending_cleared_for_test(&successor), Some(false));
        ctx.rollback_undelivered();
        assert!(
            table
                .published_for_test()
                .iter()
                .any(|(published, _, _)| published == &later),
            "the pre-publication clear must not poison this rollback"
        );
    }

    /// Garde-fou D7: after two counted spawn failures there is NO
    /// active retry loop (`reaping` stays false in silence); the
    /// next mutation event retries and re-arms autonomously.
    #[test]
    fn scroll_reaper_repeated_spawn_failure_retries_on_next_event() {
        let table = ScrollTable::new();
        let original = table.insert(context(Duration::from_millis(1500)));
        let (_successor, ctx) = rotate(&table, &original, Duration::from_millis(20));
        wait_reaper_stopped(&table);
        fail_next_n_spawns_for_test(2);
        ctx.rollback_undelivered();
        {
            let registry = table.shared.lock();
            assert!(!registry.reaping);
            assert_eq!(registry.entries.len(), 1);
        }
        std::thread::sleep(Duration::from_millis(150));
        {
            let registry = table.shared.lock();
            assert!(
                !registry.reaping,
                "two failures must not spin an active retry loop"
            );
            assert!(registry.entries.contains_key(&original));
        }
        assert_eq!(table.clear(&["ffffffffffffffffffffffffffffffff"]), 0);
        assert!(table.shared.lock().reaping);
        wait_entries_empty(&table);
    }

    /// Garde-fou D3/A4: an initial arbitrated publication (no old
    /// id) uses NO pending case and allocates no block; its
    /// caseless rollback removes the successor, its commit keeps
    /// it.
    #[test]
    fn scroll_initial_arbitrated_publication_uses_no_pending_case() {
        let table = ScrollTable::new();
        let ctx = armed_ctx();
        let slot = table.reserve("docs").unwrap();
        let _successor = slot
            .publish_arbitrated(context(Duration::from_secs(60)), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(table.pending_ptr_for_test(), None);
        ctx.rollback_undelivered();
        assert!(
            table.published_for_test().is_empty(),
            "the caseless rollback must remove the successor"
        );
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(table.pending_ptr_for_test(), None);

        let ctx = armed_ctx();
        let slot = table.reserve("docs").unwrap();
        let successor = slot
            .publish_arbitrated(context(Duration::from_secs(60)), &ctx)
            .unwrap()
            .unwrap();
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(table.pending_ptr_for_test(), None);
        ctx.commit_delivered();
        assert!(
            table
                .published_for_test()
                .iter()
                .any(|(published, _, _)| published == &successor),
            "the commit must keep the initial successor"
        );
        assert_eq!(table.pending_len_for_test(), 0);
        assert_eq!(table.pending_ptr_for_test(), None);
    }

    /// Garde-fou regle chaude (A3a): `reserve()` retries the spawn
    /// ONCE — a single transient failure admits, two failures
    /// refuse with the opening count untouched, and the next
    /// reserve after the injected failures admits again.
    #[test]
    fn scroll_reserve_retries_spawn_once_before_refusing() {
        let table = ScrollTable::new();
        fail_next_n_spawns_for_test(1);
        let slot = table
            .reserve("docs")
            .expect("one transient spawn failure must not refuse admission");
        assert!(table.shared.lock().reaping);
        drop(slot);
        wait_reaper_stopped(&table);

        fail_next_n_spawns_for_test(2);
        match table.reserve("docs") {
            Err(error) => assert_eq!(error.status, 500),
            Ok(_) => panic!("two spawn failures must refuse admission"),
        }
        {
            let registry = table.shared.lock();
            assert_eq!(registry.opening, 0, "a refused reserve consumes no opening");
            assert!(registry.entries.is_empty());
            assert!(!registry.reaping);
        }
        let slot = table
            .reserve("docs")
            .expect("admission must succeed once injected failures are consumed");
        drop(slot);
    }
}
