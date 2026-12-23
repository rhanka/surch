//! The per-index writer (lot M3 of the segment writer design): everything a
//! document write mutates before it is published, outside the store lock.
//!
//! A write batch goes through four steps:
//!
//! 1. **prepare**, no lock: analyse, serialise and resolve the `_id`s against
//!    an immutable snapshot of the id maps ([`WriterSnapshot`]). A partial
//!    update is applied to the document its `_id` has at that time;
//! 2. **sequence**, under [`IndexWriter::seq`]: mint doc ids and sequence
//!    numbers together, decide the revisions, append the `_source`. An update
//!    whose document was replaced since it was prepared is done again here;
//! 3. **insert**, no lock but the lease of one private slot: merge the
//!    postings and columns into the current generation
//!    ([`GenerationSlots`]). The write is acknowledged after this step;
//! 4. **rotate**, when the generation reaches the flush budget: freeze it and
//!    queue it. A background lane seals it into a segment off every lock, then
//!    installs it under the store lock, in generation order.
//!
//! A read that needs the latest writes freezes the current generation and
//! drains the queue itself ([`AppState::ensure_terms_ready`]), so searches see
//! what they saw when writes were serial.
//!
//! [`InMemoryIndex`] is the *published* view: it only changes when a
//! generation is installed or when an administrative operation holds the gate
//! exclusively. Once that gate is held and the queue is drained the view is
//! the whole truth, and the sequencer state is dropped; the next write
//! rebuilds it from the view.
//!
//! Lock order. `a -> b`: `b` is requested while holding `a`. `catalog` and
//! `store` are global, the others belong to one index. `commit` is a
//! [`CommitTurn`], `turn` that of a lane.
//!
//! ```text
//! commit  -> catalog -> gate -> seq
//!                               several commits, then several gates under
//!                               catalog, each by index name
//! catalog -> store
//! gate    -> store
//! commit, gate -> turn          a commit folds and merges what is left
//! commit, gate, turn -> publishing
//!                               a commit publishes, and pins what it writes
//! publishing -> history, store, seq
//!                               a publish and its base; the pin of a commit;
//!                               one at a time
//! turn    -> store, seq, synced a plan or an install, then the new base; never
//!                               two together
//! seq     -> store.read         first activation; _source of a folded document
//!                               for an update, with both leaves given back
//! seq     -> snapshot, frozen, slots
//! frozen  -> slots              does the oldest generation wait for a batch
//! seq     -> list of the ticker the index is no longer idle
//! seq     -> history.read, source.write
//!                               both held together (`Leaves`), in any order
//! store   -> snapshot, frozen   first activation; showing an extended mapping
//! store   -> history            reads of published revisions; commit
//! store   -> source             pin at an install, flush at a fold or a
//!                               commit, gauges
//! store   -> synced             a commit that owns the index; never the reverse
//! store, history -> syncing     the same, before its manifest
//! ```
//!
//! - `snapshot`, `frozen`, `slots`, `history`, `source` and `synced` are
//!   leaves: nothing else is requested while holding one, except `slots` and
//!   the two of `Leaves`. The queues of [`super::background`] come after
//!   everything. These cannot form a cycle: only the holder of the sequencer
//!   takes both without the store, every other thread holds at most one of
//!   them and waits for nothing. One exception: a commit that owns the index
//!   holds `history` while it writes, and waits for `syncing`.
//! - `syncing` is inside [`SyncFaults`]. Its holder runs one `fsync`, or
//!   writes one manifest, and waits for nothing.
//! - `gate` is never requested while holding `seq` or `store`, nor `seq` while
//!   holding `store`. One exception for `seq`: [`InMemoryIndex::publish_pending`],
//!   which reaches it only for an index that no other thread writes to.
//! - Whoever holds the turn of a lane ([`super::merge_lane`]) never requests
//!   `commit`, `catalog` nor `gate`. The state of a lane is a leaf. Nobody
//!   holds two turns, but a `_refresh`: `tier_merges`, then `folds`.
//! - A `_refresh` holds its `commit` throughout, and takes neither `catalog`
//!   nor `gate`: it writes its files holding no other lock but the turn of
//!   `tier_merges`.
//! - The shared side of `gate` is held through the insert of a chunk, the
//!   exclusive side while waiting for the queue. A step of the queue is taken
//!   under `frozen` and run without it; a seal waits for the tickets of its
//!   generation holding no lock, and not at all on a background thread. The
//!   holder of a ticket waits for the leaves and for a slot, whose holder waits
//!   for nothing.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Condvar, MutexGuard, RwLockReadGuard, RwLockWriteGuard};

use super::background::{Class, Job};
use super::closing::WeakState;
use super::commit::{CommitLock, CommitTurn};
use super::fold_lane::ForwardTiers;
use super::id_layers::{IdEntry, IdLayer, IdLayerBuilder};
use super::merge_lane::{Hold, Lane};
use super::refresh_policy::RefreshState;
use super::sync_lane::SyncedData;
use super::write_buffers::HeldBytes;
use super::write_history::{HistoryOp, HistoryOpKind, HistoryView};
use super::*;
use surch_index::document_index::generation::{
    seal_generation, FrozenGeneration, SealedGeneration, SlotBuilder,
};
use surch_index::document_index::integrity_budget::IntegrityShare;

/// Generations that may be frozen and not yet published when a full one is
/// rotated. Past it a writer that fills the current generation helps sealing
/// before it goes on: this, and a bounded wait for lanes that lag, are the only
/// back-pressure on writes, and never reject one. A seal takes less time than
/// filling the next generation, and each more in the queue would hold another
/// flush budget of memory. A read freezes what it needs whatever the queue
/// holds, and then drains it, so the queue may hold more generations, usually
/// far below the flush budget.
const MAX_FROZEN: usize = 1;

/// Documents and bytes of `_source` one sequencer hold may cover. A larger
/// bulk is sequenced in several holds; a larger document has its own.
const CHUNK_MAX_DOCS: usize = 1_024;
const CHUNK_MAX_BYTES: usize = 2 << 20;

/// Partial updates one sequencer hold may cover. Those whose document another
/// writer replaces between their preparation and that hold are done again under
/// it, and the more documents the chunks of the others hold, the more there
/// are.
const CHUNK_MAX_UPDATES: usize = 64;

/// Id layers are merged whatever their sizes up to this many ids.
const TINY_LAYER_IDS: usize = 4096;

/// Attempts at preparing a chunk off the sequencer before it is sequenced
/// under whatever mapping is current.
const PREPARE_ATTEMPTS: usize = 2;

/// History operations replayed per hold of the history lock.
const REPLAY_SLICE: usize = 1_024;

/// Fewest documents worth handing to the thread pool.
const FAN_OUT_MIN_DOCS: usize = 32;

const NO_BUDGET: u64 = u64::MAX;

const POISONED: &str = "index writer lock should not be poisoned";

fn writer_slots() -> usize {
    static SLOTS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *SLOTS.get_or_init(|| {
        let slots = writer_slots_from(
            std::env::var("SURCH_WRITER_SLOTS").ok().as_deref(),
            std::thread::available_parallelism().map_or(1, usize::from),
        );
        // The unit tests need a second slot, however small the machine.
        if cfg!(test) {
            slots.max(2)
        } else {
            slots
        }
    })
}

/// `SURCH_WRITER_SLOTS`, or a quarter of the cores, between 1 and 8. Each slot
/// has its own term dictionary, so more slots trade memory and seal time for
/// insert parallelism.
fn writer_slots_from(value: Option<&str>, cores: usize) -> usize {
    value
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|&slots| slots > 0)
        .unwrap_or_else(|| (cores / 4).clamp(1, 8))
}

/// Write batches being processed in the whole process. A few of them share
/// the thread pool; with more, each keeps to its own thread, which costs less
/// than queueing behind one another in the pool.
static WRITES_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

pub(super) struct WriteInFlight;

impl WriteInFlight {
    pub(super) fn enter() -> Self {
        WRITES_IN_FLIGHT.fetch_add(1, Ordering::Relaxed);
        Self
    }

    fn fans_out() -> bool {
        WRITES_IN_FLIGHT.load(Ordering::Relaxed) <= (rayon::current_num_threads() / 8).max(1)
    }
}

impl Drop for WriteInFlight {
    fn drop(&mut self) {
        WRITES_IN_FLIGHT.fetch_sub(1, Ordering::Relaxed);
    }
}

/// `items` mapped in order, on the thread pool when it is worth it.
fn map_items<T: Sync, R: Send>(items: &[T], map: impl Fn(&T) -> R + Sync + Send) -> Vec<R> {
    if items.len() >= FAN_OUT_MIN_DOCS && WriteInFlight::fans_out() {
        items.par_iter().map(map).collect()
    } else {
        items.iter().map(map).collect()
    }
}

// --- Gate -----------------------------------------------------------------

/// Shared by write batches, exclusive for administrative operations. A
/// waiting exclusive holder goes first, so that a steady flow of writes cannot
/// starve a refresh. A batch enters it once and never nests.
#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    changed: Condvar,
}

#[derive(Default)]
struct GateState {
    shared: usize,
    exclusive: bool,
    waiting: usize,
    /// The index was deleted: a batch that finds it must look the index up
    /// again.
    closed: bool,
}

pub(super) struct SharedGate(Arc<IndexWriter>);

impl Drop for SharedGate {
    fn drop(&mut self) {
        let gate = &self.0.gate;
        gate.lock().shared -= 1;
        gate.changed.notify_all();
    }
}

pub(super) struct ExclusiveGate(Arc<IndexWriter>);

impl Drop for ExclusiveGate {
    fn drop(&mut self) {
        let gate = &self.0.gate;
        gate.lock().exclusive = false;
        gate.changed.notify_all();
    }
}

impl Gate {
    /// The state is a few counters, valid whatever the holder was doing.
    fn lock(&self) -> MutexGuard<'_, GateState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn wait<'a>(&self, state: MutexGuard<'a, GateState>) -> MutexGuard<'a, GateState> {
        self.changed
            .wait(state)
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

// --- Generation slots -----------------------------------------------------

/// The slot builders of one generation. Batches insert concurrently, each in a
/// slot it leases alone; the most recently used slot is handed out first, so
/// that a light load fills a single one.
pub(super) struct GenerationSlots {
    state: Mutex<SlotsState>,
    changed: Condvar,
    bytes: AtomicU64,
    /// Those of the index, which counts them until the slots are dropped.
    held: Arc<HeldBytes>,
}

#[derive(Default)]
struct SlotsState {
    idle: Vec<SlotBuilder>,
    created: usize,
    /// Batches sequenced into the generation and not yet inserted.
    tickets: usize,
    /// Submits the seal again, once they are. It only queues: the batch that
    /// runs it still holds the gate.
    parked: Option<Job>,
    value_kinds: doc_values::FieldValueKinds,
}

impl GenerationSlots {
    fn new(held: &Arc<HeldBytes>) -> Self {
        Self {
            state: Mutex::default(),
            changed: Condvar::new(),
            bytes: AtomicU64::new(0),
            held: Arc::clone(held),
        }
    }

    /// Leave `submit` to the last batch to be inserted. `false` when none is
    /// left. For a frozen generation: no batch is added to it.
    fn park(&self, submit: impl FnOnce() + Send + 'static) -> bool {
        let mut state = self.lock();
        let waits = state.tickets > 0;
        if waits {
            state.parked = Some(Box::new(submit));
        }
        waits
    }

    fn lock(&self) -> MutexGuard<'_, SlotsState> {
        self.state.lock().expect(POISONED)
    }

    pub(super) fn memory_bytes(&self) -> u64 {
        self.bytes.load(Ordering::Relaxed)
    }

    /// Lease a slot, waiting for one when all of them are in use. The holder
    /// of a lease waits for nothing, so the wait ends.
    fn lease(&self) -> SlotLease<'_> {
        let mut state = self.lock();
        let slot = loop {
            if let Some(slot) = state.idle.pop() {
                break slot;
            }
            if state.created < writer_slots() {
                state.created += 1;
                break SlotBuilder::new();
            }
            state = self.changed.wait(state).expect(POISONED);
        };
        SlotLease {
            slots: self,
            before: slot.memory_bytes(),
            slot,
        }
    }

    /// Wait until every sequenced batch is inserted, then take the content.
    fn take_complete(&self) -> (Vec<SlotBuilder>, doc_values::FieldValueKinds) {
        let mut state = self.lock();
        while state.tickets > 0 {
            state = self.changed.wait(state).expect(POISONED);
        }
        (
            std::mem::take(&mut state.idle),
            std::mem::take(&mut state.value_kinds),
        )
    }
}

impl Drop for GenerationSlots {
    fn drop(&mut self) {
        self.held.sub(self.memory_bytes());
    }
}

struct SlotLease<'a> {
    slots: &'a GenerationSlots,
    slot: SlotBuilder,
    before: u64,
}

impl Drop for SlotLease<'_> {
    fn drop(&mut self) {
        let slot = std::mem::take(&mut self.slot);
        let added = slot.memory_bytes().saturating_sub(self.before);
        self.slots.bytes.fetch_add(added, Ordering::Relaxed);
        self.slots.held.add(added);
        if let Ok(mut state) = self.slots.state.lock() {
            state.idle.push(slot);
        }
        self.slots.changed.notify_all();
    }
}

/// Proof that a batch was sequenced into a generation and is not inserted yet:
/// the seal waits for it.
struct Ticket(Arc<GenerationSlots>);

impl Ticket {
    fn new(slots: &Arc<GenerationSlots>) -> Self {
        slots.lock().tickets += 1;
        Self(Arc::clone(slots))
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut parked = None;
        if let Ok(mut state) = self.0.state.lock() {
            state.tickets -= 1;
            if state.tickets == 0 {
                parked = state.parked.take();
            }
        }
        self.0.changed.notify_all();
        if let Some(submit) = parked {
            submit();
        }
    }
}

// --- Id maps seen by the sequencer ----------------------------------------

/// The id maps below the current generation. Immutable: a publish or a
/// rotation replaces it.
#[derive(Default)]
pub(super) struct IdBase {
    /// Forward maps of the dense base. Only they are shared with the published
    /// view, which stays the sole owner of its [`DenseIdMaps`].
    pub(super) forward: ForwardTiers,
    /// Every generation below this one is folded into `forward`.
    pub(super) folded_below: u64,
    /// The other ones, oldest first, published or not.
    pub(super) layers: Vec<Arc<IdLayer>>,
    /// Version of the published id maps it comes from.
    pub(super) version: u64,
}

/// What the id maps say of an `_id`.
#[derive(Clone, Debug)]
enum Resolved {
    /// Its last state in the newest layer that mentions it.
    Layer(IdEntry),
    /// No layer mentions it: the dense base answers.
    Dense(Option<u32>),
}

impl Resolved {
    fn live(&self) -> Option<u32> {
        match self {
            Self::Layer(IdEntry::Live { doc_id }) => Some(*doc_id),
            Self::Layer(IdEntry::Deleted { .. }) => None,
            Self::Dense(doc_id) => *doc_id,
        }
    }
}

impl IdBase {
    /// The entry of `id` in the newest layer of generation `since` or later.
    fn layer_entry(&self, id: &str, since: u64) -> Option<&IdEntry> {
        self.layers
            .iter()
            .rev()
            .take_while(|layer| layer.generation >= since)
            .find_map(|layer| layer.forward.get(id))
    }

    /// Every operation on an `_id` leaves an entry in a layer until the layer
    /// is folded, then in a forward map, so they need no filter on dead
    /// documents.
    fn resolve(&self, id: &str) -> Resolved {
        match self.layer_entry(id, 0) {
            Some(entry) => Resolved::Layer(entry.clone()),
            None => Resolved::Dense(self.forward.get(id)),
        }
    }

    fn blob(&self, doc_id: u32) -> Option<SourceBlob> {
        let at = self.layers.partition_point(|layer| layer.doc_end <= doc_id);
        self.layers.get(at)?.blob(doc_id).cloned()
    }
}

/// What a batch prepares against, readable without the sequencer.
#[derive(Clone)]
pub(super) struct WriterSnapshot {
    mapping: Arc<IndexMapping>,
    tracker: Arc<doc_values::OwnedKindTracker>,
    base: Arc<IdBase>,
    /// `base` holds every operation of the generations below this one.
    covers_below: u64,
}

// --- Sequencer ------------------------------------------------------------

#[derive(Default)]
pub(super) struct Sequencer {
    /// `None` until the first write, and after an administrative operation:
    /// nothing is pending then and the published view is the whole truth.
    active: Option<Active>,
}

/// The generation being written.
struct Active {
    mapping: Arc<IndexMapping>,
    tracker: Arc<doc_values::OwnedKindTracker>,
    base: Arc<IdBase>,
    generation: u64,
    builder: IdLayerBuilder,
    ops: Vec<HistoryOp>,
    slots: Arc<GenerationSlots>,
    next_seq_no: u64,
    live_count: u32,
}

impl Active {
    fn snapshot(&self) -> WriterSnapshot {
        WriterSnapshot {
            mapping: Arc::clone(&self.mapping),
            tracker: Arc::clone(&self.tracker),
            base: Arc::clone(&self.base),
            covers_below: self.generation,
        }
    }

    /// Resolve `id`, starting from what was resolved against an older base
    /// when nothing that base missed has been folded away since.
    fn lookup(&self, id: &str, earlier: Option<(&Resolved, u64)>) -> Resolved {
        if let Some(entry) = self.builder.entry(id) {
            return Resolved::Layer(entry.clone());
        }
        match earlier {
            Some((resolved, covers_below)) if self.base.folded_below <= covers_below => self
                .base
                .layer_entry(id, covers_below)
                .map_or_else(|| resolved.clone(), |entry| Resolved::Layer(entry.clone())),
            _ => self.base.resolve(id),
        }
    }

    /// `_source` of a document no fold has reached.
    fn blob(&self, doc_id: u32) -> Option<SourceBlob> {
        if doc_id >= self.builder.doc_base() {
            return self.builder.blob(doc_id).cloned();
        }
        self.base.blob(doc_id)
    }

    fn revision(&self, history: &WriteHistory, doc_id: u32) -> DocumentRevision {
        self.history_view(history).revision(doc_id)
    }

    fn history_view<'a>(&'a self, history: &'a WriteHistory) -> SequencerView<'a> {
        SequencerView {
            published: history,
            layers: &self.base.layers,
            current: &self.builder,
        }
    }

    fn log(&mut self, kind: HistoryOpKind, id: Arc<str>, revision: DocumentRevision, now: u64) {
        self.ops.push(HistoryOp {
            kind,
            id,
            revision,
            now,
        });
        self.next_seq_no += 1;
    }

    /// Give `id` a new document. The one it replaces dies in the same
    /// generation.
    fn upsert(
        &mut self,
        history: &WriteHistory,
        id: &str,
        resolved: &Resolved,
        blob: SourceBlob,
        now: u64,
    ) -> (u32, DocumentRevision) {
        let existing = resolved.live();
        let new_doc_id = self.builder.next_doc_id();
        let revision = {
            let view = DecisionView {
                view: self.history_view(history),
                resolved,
            };
            match existing {
                Some(old) => {
                    WriteHistory::decide_overwrite(&view, self.next_seq_no, old, new_doc_id)
                }
                None => {
                    WriteHistory::decide_upsert(&view, self.next_seq_no, id, new_doc_id, false, now)
                }
            }
        };
        let doc_id = self.builder.record_upsert(id, blob, existing);
        debug_assert_eq!(doc_id, new_doc_id);
        self.builder.record_revision(doc_id, revision);
        let kind = match existing {
            Some(old_doc_id) => HistoryOpKind::Overwrite {
                old_doc_id,
                new_doc_id,
            },
            None => {
                self.live_count += 1;
                HistoryOpKind::Upsert {
                    doc_id,
                    existed: false,
                }
            }
        };
        let id = Arc::clone(self.builder.uid(doc_id).expect("just recorded"));
        self.log(kind, id, revision, now);
        (doc_id, revision)
    }

    /// Delete `id`. A missing `_id` still consumes a sequence number and
    /// leaves a delete record.
    fn delete(
        &mut self,
        history: &WriteHistory,
        id: &str,
        resolved: &Resolved,
        now: u64,
    ) -> DocumentRevision {
        let existing = resolved.live();
        let revision = {
            let view = DecisionView {
                view: self.history_view(history),
                resolved,
            };
            WriteHistory::decide_delete(&view, self.next_seq_no, id, existing, now)
        };
        self.builder.record_delete(
            id,
            existing,
            revision.version,
            now + write_history::DELETE_RETENTION_MS,
        );
        if existing.is_some() {
            self.live_count -= 1;
        }
        self.log(
            HistoryOpKind::Delete { doc_id: existing },
            Arc::from(id),
            revision,
            now,
        );
        revision
    }
}

/// The history a decision on an already resolved `_id` is taken against: its
/// delete record, if any, was found together with it.
struct DecisionView<'a> {
    view: SequencerView<'a>,
    resolved: &'a Resolved,
}

impl HistoryView for DecisionView<'_> {
    fn revision(&self, doc_id: u32) -> DocumentRevision {
        self.view.revision(doc_id)
    }

    fn live_deleted_version(&self, id: &str, now: u64) -> Option<u64> {
        match self.resolved {
            Resolved::Layer(IdEntry::Deleted {
                version,
                expires_at,
            }) => (*expires_at > now).then_some(*version),
            Resolved::Layer(IdEntry::Live { .. }) => None,
            Resolved::Dense(_) => self.view.published.live_deleted_version(id, now),
        }
    }
}

// --- Frozen queue ---------------------------------------------------------

/// Whether the memory gauges of the index miss a write made one document at a
/// time. Computing them reads every document, so it is left to whoever asks for
/// them, and not done more than a small part of the time.
#[derive(Default)]
pub(super) struct StaleGauges {
    stale: AtomicBool,
    /// When they may be computed again, in milliseconds.
    not_before: AtomicU64,
}

impl StaleGauges {
    pub(super) fn note(&self) {
        self.stale.store(true, Ordering::Relaxed);
    }

    pub(super) fn take(&self) -> bool {
        refresh_policy::now_ms() >= self.not_before.load(Ordering::Relaxed)
            && self.stale.swap(false, Ordering::Relaxed)
    }

    pub(super) fn computed_in(&self, elapsed: Duration) {
        let pause = 20 * elapsed.as_millis() as u64;
        self.not_before
            .store(refresh_policy::now_ms() + pause, Ordering::Relaxed);
    }
}

/// A generation no write will touch again, once the batches already sequenced
/// into it are inserted.
struct FrozenWrites {
    layer: Arc<IdLayer>,
    ops: Vec<HistoryOp>,
    slots: Arc<GenerationSlots>,
    next_seq_no: u64,
    live_count: u32,
}

/// A sealed generation, ready to be installed in the published view.
pub(super) struct SealedWrites {
    /// To drop once the segment is installed.
    _integrity: IntegrityShare,
    pub(super) layer: Arc<IdLayer>,
    /// The tombstones of `layer`, sorted.
    pub(super) deaths: Vec<u32>,
    ops: Vec<HistoryOp>,
    pub(super) segment: Option<SealedGeneration>,
    pub(super) value_kinds: doc_values::FieldValueKinds,
    pub(super) next_seq_no: u64,
    pub(super) live_count: u32,
}

impl SealedWrites {
    /// See [`DocumentIndex::plan_prefix_join`].
    fn plan_prefix_join(&self, data: &InMemoryIndex) -> PrefixJoin {
        let pinned = data.scroll_pins.prefix_layers();
        let segment = self.segment.as_ref();
        segment.map_or_else(PrefixJoin::default, |segment| {
            data.index.plan_prefix_join(segment, pinned)
        })
    }

    fn build_prefix_join(&self, join: &mut PrefixJoin) {
        if let Some(segment) = &self.segment {
            join.build(segment);
        }
    }
}

enum FrozenState {
    Pending(FrozenWrites),
    /// Being sealed or installed by some thread.
    Busy,
    Sealed(SealedWrites),
}

struct FrozenEntry {
    generation: u64,
    state: FrozenState,
}

#[derive(Default)]
struct FrozenQueue {
    /// Oldest first, at consecutive generations.
    entries: VecDeque<FrozenEntry>,
    /// Every generation below this one is published.
    published_below: u64,
    /// The queue has a background job, wherever it is.
    lane_running: bool,
    /// It found the oldest generation in the hands of another thread, which
    /// submits it again.
    lane_parked: bool,
    /// A seal or an install panicked: its generation is lost, so nothing that
    /// follows it may be published.
    failed: bool,
}

enum Step {
    Seal(u64, FrozenWrites),
    Publish(u64, SealedWrites),
}

impl FrozenQueue {
    /// The next piece of work, unless a thread has it: seal, then install the
    /// oldest generation. The next one is sealed once it is installed, because
    /// a seal spends what the published segments leave of the integrity budget
    /// of the index.
    fn take_step(&mut self) -> Option<Step> {
        let front = self.entries.front_mut()?;
        match std::mem::replace(&mut front.state, FrozenState::Busy) {
            FrozenState::Pending(frozen) => Some(Step::Seal(front.generation, frozen)),
            FrozenState::Sealed(sealed) => Some(Step::Publish(front.generation, sealed)),
            FrozenState::Busy => None,
        }
    }
}

/// Marks the queue failed when the thread working on a step unwinds, so that
/// the threads waiting for that step fail instead of waiting for ever.
struct StepGuard<'a>(&'a IndexWriter);

impl Drop for StepGuard<'_> {
    fn drop(&mut self) {
        if std::thread::panicking() {
            if let Ok(mut queue) = self.0.frozen.lock() {
                queue.failed = true;
            }
            self.0.frozen_changed.notify_all();
        }
    }
}

// --- Writer ---------------------------------------------------------------

/// See the [module documentation](self).
pub(super) struct IndexWriter {
    gate: Gate,
    seq: Mutex<Sequencer>,
    snapshot: RwLock<Option<WriterSnapshot>>,
    /// The `_source` store. The published view reads through a pin of it.
    source: RwLock<SourceStore>,
    /// Revisions of the published documents; the layers answer first for the
    /// others.
    history: RwLock<WriteHistory>,
    frozen: Mutex<FrozenQueue>,
    frozen_changed: Condvar,
    /// Next sequence number and live documents, unpublished writes included.
    next_seq_no: AtomicU64,
    live_count: AtomicU32,
    /// Writes acknowledged so far.
    acknowledged: AtomicU64,
    /// When the last one was, in milliseconds of [`refresh_policy::now_ms`].
    written_at: AtomicU64,
    /// Bytes of the generations that are not sealed.
    pub(super) held: Arc<HeldBytes>,
    /// Whether the memory gauges miss a write.
    pub(super) gauges: StaleGauges,
    flush_budget: AtomicU64,
    /// Set with a forced flush budget: a write that fills a generation returns
    /// once it is published. Keeps forced layouts deterministic.
    publish_inline: AtomicBool,
    /// Segment merges of the published view.
    pub(super) merges: Lane,
    /// Merges of small segments behind a long merge.
    pub(super) small_merges: Lane,
    /// Folds of the published id layers.
    pub(super) folds: Lane,
    /// Merges of the forward maps the folds leave.
    pub(super) tier_merges: Lane,
    /// When reads see the writes.
    pub(super) refresh: RefreshState,
    /// Held by a publish while the history is ahead of the published view.
    publishing: Mutex<()>,
    pub(super) commits: CommitLock,
    /// Data made durable ahead of the commits.
    pub(super) syncs: Lane,
    synced: Mutex<SyncedData>,
    /// What `syncs`, or a commit, could not make durable.
    pub(super) sync_faults: SyncFaults,
}

impl std::fmt::Debug for IndexWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IndexWriter")
            .field("next_seq_no", &self.next_seq_no)
            .field("live_count", &self.live_count)
            .finish_non_exhaustive()
    }
}

impl IndexWriter {
    pub(super) fn new(
        source: SourceStore,
        history: WriteHistory,
        live_count: u32,
        flush_budget: Option<u64>,
    ) -> Self {
        Self {
            gate: Gate::default(),
            seq: Mutex::default(),
            snapshot: RwLock::default(),
            source: RwLock::new(source),
            next_seq_no: AtomicU64::new(history.next_seq_no),
            history: RwLock::new(history),
            frozen: Mutex::default(),
            frozen_changed: Condvar::new(),
            live_count: AtomicU32::new(live_count),
            acknowledged: AtomicU64::new(0),
            written_at: AtomicU64::new(0),
            held: Arc::default(),
            gauges: StaleGauges::default(),
            flush_budget: AtomicU64::new(flush_budget.unwrap_or(NO_BUDGET)),
            publish_inline: AtomicBool::new(false),
            merges: Lane::default(),
            small_merges: Lane::default(),
            folds: Lane::default(),
            tier_merges: Lane::default(),
            refresh: RefreshState::default(),
            publishing: Mutex::default(),
            commits: CommitLock::default(),
            syncs: Lane::default(),
            synced: Mutex::default(),
            sync_faults: SyncFaults::default(),
        }
    }

    pub(super) fn next_seq_no(&self) -> u64 {
        self.next_seq_no.load(Ordering::Acquire)
    }

    pub(super) fn live_count(&self) -> u32 {
        self.live_count.load(Ordering::Acquire)
    }

    pub(super) fn acknowledged(&self) -> u64 {
        self.acknowledged.load(Ordering::Acquire)
    }

    pub(super) fn force_flush_budget(&self, budget: Option<u64>) {
        self.publish_inline.store(true, Ordering::Relaxed);
        self.flush_budget
            .store(budget.unwrap_or(NO_BUDGET), Ordering::Relaxed);
    }

    /// Test hook: rotate at a forced budget through the background lane, as
    /// production does.
    #[cfg(test)]
    pub(super) fn publish_in_background(&self) {
        self.publish_inline.store(false, Ordering::Relaxed);
    }

    pub(super) fn source(&self) -> RwLockReadGuard<'_, SourceStore> {
        self.source.read().expect(POISONED)
    }

    pub(super) fn source_mut(&self) -> RwLockWriteGuard<'_, SourceStore> {
        self.source.write().expect(POISONED)
    }

    pub(super) fn history(&self) -> RwLockReadGuard<'_, WriteHistory> {
        self.history.read().expect(POISONED)
    }

    pub(super) fn history_mut(&self) -> RwLockWriteGuard<'_, WriteHistory> {
        self.history.write().expect(POISONED)
    }

    /// No publish is halfway while the guard lives. Taken before the store and
    /// the history.
    pub(super) fn publishing(&self) -> MutexGuard<'_, ()> {
        self.publishing.lock().expect(POISONED)
    }

    /// A leaf, that a commit takes under the store: hold it for a moment, and
    /// request nothing meanwhile.
    pub(super) fn synced(&self) -> MutexGuard<'_, SyncedData> {
        self.synced.lock().expect(POISONED)
    }

    fn lock_seq(&self) -> MutexGuard<'_, Sequencer> {
        self.seq.lock().expect(POISONED)
    }

    fn lock_frozen(&self) -> MutexGuard<'_, FrozenQueue> {
        let queue = self.frozen.lock().expect(POISONED);
        assert!(!queue.failed, "a generation of this index was lost");
        queue
    }

    /// Bytes of the generation being written; none if the sequencer is lost.
    pub(super) fn open_bytes(&self) -> u64 {
        let Ok(seq) = self.seq.lock() else {
            return 0;
        };
        let active = seq.active.as_ref();
        active.map_or(0, |active| active.slots.memory_bytes())
    }

    /// Whether the sequencer has a state.
    pub(super) fn is_active(&self) -> bool {
        let snapshot = self.snapshot.read();
        snapshot.is_ok_and(|snapshot| snapshot.is_some())
    }

    /// Time since the last write.
    pub(super) fn idle_for(&self) -> Duration {
        let written_at = self.written_at.load(Ordering::Relaxed);
        Duration::from_millis(refresh_policy::now_ms().saturating_sub(written_at))
    }

    fn note_write(&self) {
        self.written_at
            .store(refresh_policy::now_ms(), Ordering::Relaxed);
    }

    /// Whether a frozen generation is on its way to the published view.
    pub(super) fn is_queued(&self) -> bool {
        let queue = self.frozen.lock();
        queue.is_ok_and(|queue| !queue.failed && !queue.entries.is_empty())
    }

    /// Whether every write is published.
    pub(super) fn holds_nothing(&self) -> bool {
        let Ok(seq) = self.seq.lock() else {
            return false;
        };
        let written = seq.active.as_ref().is_some_and(|a| !a.ops.is_empty());
        let queue = self.frozen.lock();
        !written && queue.is_ok_and(|queue| !queue.failed && queue.entries.is_empty())
    }

    /// Forget the sequencer state of an index that holds nothing, and give the
    /// disk space reserved for its next writes back. `false` if somebody uses
    /// it.
    pub(super) fn release(self: &Arc<Self>) -> bool {
        let Some(_gate) = self.try_enter_exclusive() else {
            return false;
        };
        if !self.holds_nothing() {
            return false;
        }
        self.deactivate();
        self.source_mut().trim();
        true
    }

    /// Bytes of the generation being written.
    pub(super) fn pending_bytes(&self) -> u64 {
        let seq = self.lock_seq();
        seq.active
            .as_ref()
            .map_or(0, |active| active.slots.memory_bytes())
    }

    /// `None` when the index was deleted.
    fn enter(self: &Arc<Self>) -> Option<SharedGate> {
        let started = Instant::now();
        let mut state = self.gate.lock();
        while state.exclusive || state.waiting > 0 {
            state = self.gate.wait(state);
        }
        if state.closed {
            return None;
        }
        state.shared += 1;
        drop(state);
        GATE_WAITS.record(started.elapsed());
        Some(SharedGate(Arc::clone(self)))
    }

    fn enter_exclusive(self: &Arc<Self>) -> ExclusiveGate {
        let mut state = self.gate.lock();
        state.waiting += 1;
        while state.exclusive || state.shared > 0 {
            state = self.gate.wait(state);
        }
        state.waiting -= 1;
        state.exclusive = true;
        ExclusiveGate(Arc::clone(self))
    }

    /// `None` when somebody holds the gate or waits for it, or the index is
    /// gone.
    fn try_enter_exclusive(self: &Arc<Self>) -> Option<ExclusiveGate> {
        let mut state = self.gate.lock();
        if state.exclusive || state.shared > 0 || state.waiting > 0 || state.closed {
            return None;
        }
        state.exclusive = true;
        Some(ExclusiveGate(Arc::clone(self)))
    }

    /// The index is gone: batches that still hold this writer look it up
    /// again. The caller holds the gate exclusively.
    pub(super) fn close(&self) {
        self.gate.lock().closed = true;
        self.cancel_lanes();
        self.refresh.notify_published();
    }

    /// Ask the merges and folds in progress to give up. Not the syncs: a piece
    /// of theirs is one `fsync`, which nothing interrupts.
    pub(super) fn cancel_lanes(&self) {
        let merges = [&self.merges, &self.small_merges];
        for lane in merges.into_iter().chain([&self.folds, &self.tier_merges]) {
            lane.cancel();
        }
    }

    /// The generation below which everything sequenced so far is.
    pub(super) fn sequenced_through(&self) -> u64 {
        let seq = self.lock_seq();
        let through = |active: &Active| active.generation + u64::from(!active.ops.is_empty());
        seq.active.as_ref().map_or(0, through)
    }

    /// Whether every generation below `through` is published.
    pub(super) fn has_published(&self, through: u64) -> bool {
        self.lock_frozen().published_below >= through
    }

    /// Whether a frozen generation waits to be published.
    pub(super) fn is_sealing(&self) -> bool {
        !self.lock_frozen().entries.is_empty()
    }

    pub(super) fn publishes_inline(&self) -> bool {
        self.publish_inline.load(Ordering::Relaxed)
    }

    /// The published view this writer publishes to, if it is still the one of
    /// `index`.
    pub(super) fn view_mut<'a>(
        self: &Arc<Self>,
        store: &'a mut MemoryStore,
        index: &str,
    ) -> Option<&'a mut InMemoryIndex> {
        let data = store.indices.get_mut(index)?;
        Arc::ptr_eq(&data.writer, self).then_some(data)
    }

    /// Start a generation on top of the published view. `false` when the view
    /// still reads its id maps from disk.
    fn activate(&self, seq: &mut Sequencer, data: &InMemoryIndex) -> bool {
        if seq.active.is_some() {
            return true;
        }
        if data.dense.disk.is_some() || data.index.prefix_postings_on_disk() {
            return false;
        }
        let generation = data.generation_ordinal;
        self.lock_frozen().published_below = generation;
        let active = Active {
            mapping: Arc::clone(&data.mapping),
            tracker: Arc::new(doc_values::OwnedKindTracker::new(&data.mapping)),
            base: Arc::new(data.id_base()),
            generation,
            builder: IdLayerBuilder::new(generation, data.next_doc_id),
            ops: Vec::new(),
            slots: Arc::new(GenerationSlots::new(&self.held)),
            next_seq_no: data.published_next_seq_no,
            live_count: data.live_count,
        };
        self.set_snapshot(Some(active.snapshot()));
        seq.active = Some(active);
        self.note_write();
        true
    }

    fn set_snapshot(&self, snapshot: Option<WriterSnapshot>) {
        *self.snapshot.write().expect(POISONED) = snapshot;
    }

    /// Forget the sequencer state. Nothing may be pending, and the caller
    /// must hold the gate exclusively.
    fn deactivate(&self) {
        let mut seq = self.lock_seq();
        debug_assert!(seq
            .active
            .as_ref()
            .is_none_or(|active| active.ops.is_empty()));
        seq.active = None;
        self.set_snapshot(None);
    }

    /// Close the generation being written, if it holds anything, and queue it.
    /// Returns the generation below which everything sequenced so far is.
    ///
    /// Only hands the content over: what takes a time that grows with it is
    /// left to [`seal`], which holds no lock.
    fn freeze(&self, seq: &mut Sequencer) -> u64 {
        let Some(active) = &mut seq.active else {
            return 0;
        };
        if active.ops.is_empty() {
            return active.generation;
        }
        let hold = Instant::now();
        let generation = active.generation;
        active.generation += 1;
        let next = active.builder.successor();
        let next_ops = Vec::with_capacity(id_layers::room_for_next(active.ops.len()));
        let layer = Arc::new(std::mem::replace(&mut active.builder, next).freeze());
        let mut layers = active.base.layers.clone();
        layers.push(Arc::clone(&layer));
        active.base = Arc::new(IdBase {
            forward: active.base.forward.clone(),
            folded_below: active.base.folded_below,
            layers,
            version: active.base.version,
        });
        let frozen = FrozenWrites {
            layer,
            ops: std::mem::replace(&mut active.ops, next_ops),
            slots: std::mem::replace(
                &mut active.slots,
                Arc::new(GenerationSlots::new(&self.held)),
            ),
            next_seq_no: active.next_seq_no,
            live_count: active.live_count,
        };
        self.set_snapshot(Some(active.snapshot()));
        self.lock_frozen().entries.push_back(FrozenEntry {
            generation,
            state: FrozenState::Pending(frozen),
        });
        self.frozen_changed.notify_all();
        SEQUENCER_HOLDS.record(hold.elapsed());
        generation + 1
    }

    /// Install the base a publish or a fold left behind, below the generations
    /// that are still queued. Publishes and folds take turns under the store
    /// lock, not here: a base that comes after a newer one is dropped.
    pub(super) fn rebase(&self, mut base: IdBase, published_below: u64) {
        let mut seq = self.lock_seq();
        let Some(active) = &mut seq.active else {
            return;
        };
        if base.version < active.base.version {
            return;
        }
        base.layers.extend(
            active
                .base
                .layers
                .iter()
                .filter(|layer| layer.generation >= published_below)
                .cloned(),
        );
        active.base = Arc::new(base);
        self.set_snapshot(Some(active.snapshot()));
    }

    /// Advance the published history by the operations of one generation, in
    /// sequence order. The layer of the generation answers for them until it
    /// is folded, so no reader sees the history halfway.
    fn replay(&self, ops: Vec<HistoryOp>) {
        let started = Instant::now();
        for slice in ops.chunks(REPLAY_SLICE) {
            let mut history = self.history_mut();
            for op in slice {
                let replayed = history.replay_op(op);
                if replayed != op.revision {
                    metrics::counter!("surch_history_replay_mismatch_total").increment(1);
                    debug_assert_eq!(
                        replayed, op.revision,
                        "history replay diverged from sequencing decision"
                    );
                }
            }
        }
        PUBLISH_REPLAYS.record(started.elapsed());
    }
}

/// Seal `frozen` once its last batch is inserted. Holds no lock. `reserve` is
/// [`DocumentIndex::reserve_seal`] on the published view.
fn seal(
    frozen: FrozenWrites,
    reserve: impl FnOnce(&[SlotBuilder]) -> (bool, IntegrityShare),
) -> SealedWrites {
    let FrozenWrites {
        layer,
        ops,
        slots,
        next_seq_no,
        live_count,
    } = frozen;
    let (content, value_kinds) = slots.take_complete();
    let started = Instant::now();
    let (disk_enabled, integrity) = reserve(&content);
    let mut deaths = layer.tombstones.clone();
    deaths.sort_unstable();
    deaths.dedup();
    let own = deaths.partition_point(|&target| target < layer.doc_base);
    let segment = seal_generation(FrozenGeneration {
        slots: content,
        doc_base: layer.doc_base,
        doc_end: layer.doc_end,
        intra_tombstones: deaths[own..].to_vec(),
        disk_enabled,
        p2_integrity_max_bytes: integrity.max_bytes(),
    });
    PUBLISH_SEALS.record(started.elapsed());
    SealedWrites {
        _integrity: integrity,
        layer,
        deaths,
        ops,
        segment,
        value_kinds,
        next_seq_no,
        live_count,
    }
}

/// The newest published layers, and the one that takes their place with the
/// layer of the next generation.
pub(super) struct LayerJoin {
    pub(super) replaced: Vec<Arc<IdLayer>>,
    pub(super) joined: Arc<IdLayer>,
}

/// Join `newest` to the small layers before it. Neighbours are merged when they
/// are tiny or their sizes are close, so each id is copied a logarithmic number
/// of times and a lookup crosses few layers, however many publishes reads
/// trigger. The first `pinned` layers stay as they are.
pub(super) fn join_layers(
    published: &[Arc<IdLayer>],
    pinned: usize,
    newest: &Arc<IdLayer>,
) -> LayerJoin {
    let mut kept = published.len();
    let mut ids = newest.forward.len();
    while kept > pinned {
        let previous = published[kept - 1].forward.len();
        let total = previous + ids;
        if total > TINY_LAYER_IDS && (previous > 2 * ids || total > id_layers::MAX_ABSORBED_IDS) {
            break;
        }
        ids = total;
        kept -= 1;
    }
    let replaced = published[kept..].to_vec();
    let joined = match replaced.split_first() {
        None => Arc::clone(newest),
        Some((first, others)) => {
            let mut joined = IdLayer::clone(first);
            for layer in others.iter().chain([newest]) {
                joined.absorb(IdLayer::clone(layer));
            }
            Arc::new(joined)
        }
    };
    LayerJoin { replaced, joined }
}

// --- Write batches --------------------------------------------------------

/// One operation of a batch on one index.
pub(super) struct WriteItem {
    /// Rank of the operation in the request.
    position: usize,
    id: String,
    action: WriteAction,
    condition: Option<ConditionalWrite>,
}

enum WriteAction {
    Index(Value),
    Create(Value),
    /// Its id is a candidate until it is sequenced.
    CreateWithGeneratedId(Value),
    Update(DocumentUpdate),
    Delete,
}

impl WriteItem {
    fn source(&self) -> Option<&Value> {
        match &self.action {
            WriteAction::Index(source)
            | WriteAction::Create(source)
            | WriteAction::CreateWithGeneratedId(source) => Some(source),
            WriteAction::Update(_) | WriteAction::Delete => None,
        }
    }

    /// About the size of the JSON the request brings. An update counts for its
    /// partial document: the whole one is not read yet.
    fn json_bytes(&self) -> usize {
        fn object(fields: &serde_json::Map<String, Value>) -> usize {
            let fields = fields.iter();
            2 + fields
                .map(|(name, value)| name.len() + 4 + json(value))
                .sum::<usize>()
        }
        fn json(value: &Value) -> usize {
            match value {
                Value::Null | Value::Bool(_) => 5,
                Value::Number(_) => 8,
                Value::String(text) => text.len() + 2,
                Value::Array(values) => 2 + values.iter().map(|v| json(v) + 1).sum::<usize>(),
                Value::Object(fields) => object(fields),
            }
        }
        match &self.action {
            WriteAction::Update(change) => {
                object(&change.doc) + change.upsert.as_ref().map_or(0, object)
            }
            _ => self.source().map_or(0, json),
        }
    }
}

/// What a batch does to one index, in body order.
#[derive(Default)]
struct IndexBatch {
    auto_create: bool,
    items: Vec<WriteItem>,
}

/// A chunk prepared off the sequencer.
struct PreparedChunk {
    snapshot: WriterSnapshot,
    /// Each `_id` against the snapshot.
    resolved: Vec<Resolved>,
    /// `_source` handles of the folded documents the chunk updates.
    dense_blobs: HashMap<u32, SourceBlob>,
    /// `None` when the chunk has to be sequenced under the current mapping: a
    /// field to map, or a document whose analysis failed.
    documents: Option<PreparedDocuments>,
    /// How long finding what the updates start from held the sequencer.
    observing: Duration,
}

struct PreparedDocuments {
    /// Documents named by their rank in the chunk.
    batch: AnalyzedBatch,
    items: Vec<PreparedItem>,
}

enum PreparedItem {
    /// Left to the sequencer: a delete, or an update of a document that an
    /// earlier item of the chunk writes.
    Unprepared,
    Write(PreparedWrite),
    /// What an update makes of the document `observed`. It holds as long as
    /// the `_id` resolves to that same document: every write gives the `_id` a
    /// new doc id, and none is ever given twice. Otherwise the sequencer does
    /// the update again, on the document it finds.
    Update {
        observed: Option<u32>,
        outcome: PreparedUpdate,
    },
}

enum PreparedUpdate {
    Write(PreparedWrite),
    Noop,
    /// There is no document, and no `upsert` either.
    Missing,
}

struct PreparedWrite {
    kinds: Vec<u8>,
    serialized: Vec<u8>,
}

impl PreparedItem {
    fn write(&self) -> Option<&PreparedWrite> {
        match self {
            Self::Write(write)
            | Self::Update {
                outcome: PreparedUpdate::Write(write),
                ..
            } => Some(write),
            _ => None,
        }
    }
}

impl PreparedChunk {
    /// What was prepared for the update at `rank`, if its `_id` still resolves
    /// to the document it was prepared from.
    fn update(&self, rank: usize, existing: Option<u32>) -> Option<&PreparedUpdate> {
        match &self.documents.as_ref()?.items[rank] {
            PreparedItem::Update { observed, outcome } if *observed == existing => Some(outcome),
            _ => None,
        }
    }

    /// About the bytes of `_source` the chunk stores.
    fn source_bytes(&self, items: &[WriteItem]) -> u64 {
        let bytes: usize = match &self.documents {
            Some(documents) => {
                let writes = documents.items.iter().filter_map(PreparedItem::write);
                writes.map(|write| write.serialized.len()).sum()
            }
            None => items.iter().map(WriteItem::json_bytes).sum(),
        };
        bytes as u64
    }
}

/// The document an update starts from.
struct Observed {
    doc_id: Option<u32>,
    /// Set if there is one.
    blob: Option<SourceBlob>,
}

/// What `change` makes of the document `observed`: `Err` when there is nothing
/// to write.
fn updated_source(
    change: &DocumentUpdate,
    observed: &Observed,
    source: &SourceStore,
) -> Result<Value, PreparedUpdate> {
    let Some(blob) = &observed.blob else {
        let upsert = change.upsert.clone().map(Value::Object);
        return upsert.ok_or(PreparedUpdate::Missing);
    };
    let Value::Object(mut merged) = parse_source_blob(blob, source) else {
        unreachable!("document sources are JSON objects");
    };
    let changed = merge_document_fields(&mut merged, change.doc.clone());
    match change.detect_noop && !changed {
        true => Err(PreparedUpdate::Noop),
        false => Ok(Value::Object(merged)),
    }
}

/// A chunk that has its doc ids and sequence numbers, not inserted yet.
struct SequencedChunk {
    ticket: Ticket,
    doc_base: u32,
    doc_end: u32,
    /// Doc id of each item; [`NOT_INSERTED`] when it wrote no document or a
    /// later item superseded it.
    doc_ids: Vec<u32>,
    /// Union of the value kinds of the prepared documents that were written,
    /// and the tracker that found them.
    kinds: (Arc<doc_values::OwnedKindTracker>, Vec<u8>),
    /// Documents to analyse: they were not prepared, or not from the document
    /// the sequencer found.
    sources: Vec<(u32, Value)>,
    mapping: Arc<IndexMapping>,
    tracker: Arc<doc_values::OwnedKindTracker>,
    mapping_changed: bool,
    /// Whether the chunk changed a document.
    touched: bool,
    /// Updates done under the sequencer though the chunk was prepared: another
    /// write, of this chunk or not, replaced their document.
    redone: u64,
}

/// The two leaf locks of a sequencer hold, taken when first needed and given
/// back before anything else is locked.
struct Leaves<'a> {
    writer: &'a IndexWriter,
    history: Option<RwLockReadGuard<'a, WriteHistory>>,
    source: Option<RwLockWriteGuard<'a, SourceStore>>,
}

impl<'a> Leaves<'a> {
    fn new(writer: &'a IndexWriter) -> Self {
        Self {
            writer,
            history: None,
            source: None,
        }
    }

    fn history(&mut self) -> &WriteHistory {
        let writer = self.writer;
        self.history.get_or_insert_with(|| writer.history())
    }

    fn source(&mut self) -> &mut SourceStore {
        let writer = self.writer;
        self.source.get_or_insert_with(|| writer.source_mut())
    }

    fn release(&mut self) {
        self.history = None;
        self.source = None;
    }
}

/// Whether every field the chunk brings is mapped. One that is not is mapped
/// under the sequencer, in the order of the documents that introduce them.
fn fields_are_mapped(mapping: &IndexMapping, items: &[WriteItem]) -> bool {
    let known = |fields: &serde_json::Map<String, Value>| {
        let mut names = fields.keys();
        names.all(|field| mapping.has_field(field))
    };
    items.iter().all(|item| match &item.action {
        WriteAction::Update(change) => {
            known(&change.doc) && change.upsert.as_ref().is_none_or(known)
        }
        _ => {
            let fields = item.source().and_then(Value::as_object);
            fields.is_none_or(known)
        }
    })
}

/// `observed` holds what each update starts from, or `None` to leave the item
/// to the sequencer. `source` is where it reads the documents.
fn prepare_documents(
    snapshot: &WriterSnapshot,
    items: &[WriteItem],
    observed: Vec<Option<Observed>>,
    source: Option<&SourceStore>,
) -> Option<PreparedDocuments> {
    let mapping = &snapshot.mapping;
    let write = |source: &Value| {
        // Of a document stored before its fields were mapped.
        let fields = source.as_object();
        if fields.is_some_and(|fields| fields.keys().any(|field| !mapping.has_field(field))) {
            return None;
        }
        let fields = indexed_fields_for_document(source, mapping);
        let analyzed = surch_index::document_index::analyze_document(&fields, mapping).ok()?;
        let kinds = snapshot.tracker.classify_bits(source);
        let serialized =
            serde_json::to_vec(source).expect("a validated _source serialises to JSON");
        Some((analyzed, PreparedWrite { kinds, serialized }))
    };
    let work: Vec<_> = items.iter().zip(observed).collect();
    let prepared = map_items(&work, |(item, observed)| {
        let change = match &item.action {
            WriteAction::Delete => return Some((None, PreparedItem::Unprepared)),
            WriteAction::Update(change) => change,
            _ => {
                let (analyzed, write) = write(item.source()?)?;
                return Some((Some(analyzed), PreparedItem::Write(write)));
            }
        };
        let (Some(observed), Some(source)) = (observed, source) else {
            return Some((None, PreparedItem::Unprepared));
        };
        let (analyzed, outcome) = match updated_source(change, observed, source) {
            Ok(updated) => {
                let (analyzed, write) = write(&updated)?;
                (Some(analyzed), PreparedUpdate::Write(write))
            }
            Err(nothing) => (None, nothing),
        };
        let observed = observed.doc_id;
        Some((analyzed, PreparedItem::Update { observed, outcome }))
    });
    let mut documents = Vec::with_capacity(items.len());
    let mut prepared_items = Vec::with_capacity(items.len());
    for (rank, prepared) in (0..).zip(prepared) {
        let (document, item) = prepared?;
        documents.extend(document.map(|document| (rank, document)));
        prepared_items.push(item);
    }
    Some(PreparedDocuments {
        batch: AnalyzedBatch::new(documents),
        items: prepared_items,
    })
}

/// Analyse documents that could not be prepared, or were refused. One that
/// still fails stays retrievable, and is counted as unindexed.
fn analyze_sources<'a>(
    sources: impl IntoIterator<Item = (u32, &'a Value)>,
    mapping: &IndexMapping,
) -> AnalyzedBatch {
    let sources: Vec<(u32, &Value)> = sources.into_iter().collect();
    let analyzed = map_items(&sources, |&(rank, source)| {
        let fields = indexed_fields_for_document(source, mapping);
        let document = surch_index::document_index::analyze_document(&fields, mapping);
        (rank, document)
    });
    AnalyzedBatch::new(analyzed.into_iter().filter_map(|(rank, document)| {
        document
            .inspect_err(|error| {
                tracing::warn!(%error, "document stays retrievable but unindexed");
                metrics::counter!("surch_unindexed_docs_total").increment(1);
            })
            .ok()
            .map(|document| (rank, document))
    }))
}

impl IndexWriter {
    /// Step 2: the whole chunk in one sequencer hold. `dense_blob` reads the
    /// published view.
    #[allow(clippy::too_many_arguments)]
    fn sequence(
        &self,
        active: &mut Active,
        index: &str,
        items: &mut [WriteItem],
        prepared: &PreparedChunk,
        reserved: Option<&HashSet<String>>,
        generate_id: &mut dyn FnMut() -> String,
        dense_blob: &dyn Fn(u32) -> Option<SourceBlob>,
        results: &mut [Option<DocumentWriteResult>],
    ) -> SequencedChunk {
        let mode = source_write_mode();
        let mut leaves = Leaves::new(self);
        let doc_base = active.builder.next_doc_id();
        // Rank of the item that minted each doc id of the chunk.
        let mut minted_by: Vec<u32> = Vec::with_capacity(items.len());
        let mut doc_ids = vec![NOT_INSERTED; items.len()];
        let mut kinds: Vec<u8> = Vec::new();
        let kinds_tracker = Arc::clone(&active.tracker);
        let mut sources = Vec::new();
        let mut mapping_changed = false;
        let mut touched = false;
        let mut redone = 0;
        let ticket = Ticket::new(&active.slots);

        for (rank, item) in items.iter_mut().enumerate() {
            let now = write_history::now_ms();
            let covers_below = prepared.snapshot.covers_below;
            let mut resolved =
                active.lookup(&item.id, Some((&prepared.resolved[rank], covers_below)));
            if let WriteAction::CreateWithGeneratedId(_) = item.action {
                // The id is final once it is recorded, in this same hold.
                while resolved.live().is_some()
                    || reserved.is_some_and(|reserved| reserved.contains(&item.id))
                {
                    item.id = generate_id();
                    resolved = active.lookup(&item.id, None);
                }
            }
            let id = item.id.as_str();
            let existing = resolved.live();
            let mut answer = |result: Result<(DocumentWriteOutcome, DocumentRevision), _>| {
                let (index, id) = (index.to_owned(), id.to_owned());
                results[item.position] = Some(match result {
                    Ok((outcome, revision)) => DocumentWriteResult::Applied {
                        index,
                        id,
                        outcome,
                        revision,
                    },
                    Err(error) => DocumentWriteResult::Failed { index, id, error },
                });
            };

            let update = matches!(item.action, WriteAction::Update(_));
            if let Some(required) = item.condition {
                let current = existing.map(|doc_id| active.revision(leaves.history(), doc_id));
                // `_update` reads the document before it writes, so a missing
                // target keeps its own `document_missing_exception` (or its
                // upsert) below; every other write compares here, and a
                // missing document is then the conflict's current state.
                if (!update || current.is_some()) && !required.is_satisfied_by(current) {
                    answer(Err(DocumentWriteError::SequenceConflict {
                        required,
                        current,
                    }));
                    continue;
                }
            }

            // The document to write, unless it was prepared.
            let mut source = None;
            match &mut item.action {
                WriteAction::Delete => {
                    let revision = active.delete(leaves.history(), id, &resolved, now);
                    let outcome = match existing {
                        Some(doc_id) => {
                            touched = true;
                            if let Some(local) = doc_id.checked_sub(doc_base) {
                                doc_ids[minted_by[local as usize] as usize] = NOT_INSERTED;
                            }
                            DocumentWriteOutcome::Deleted
                        }
                        None => DocumentWriteOutcome::NotFound,
                    };
                    answer(Ok((outcome, revision)));
                    continue;
                }
                WriteAction::Create(_) | WriteAction::CreateWithGeneratedId(_)
                    if existing.is_some() =>
                {
                    let doc_id = existing.expect("matched above");
                    let version = active.revision(leaves.history(), doc_id).version;
                    answer(Err(DocumentWriteError::VersionConflict { version }));
                    continue;
                }
                WriteAction::Index(value)
                | WriteAction::Create(value)
                | WriteAction::CreateWithGeneratedId(value) => {
                    if prepared.documents.is_none() {
                        source = Some(std::mem::take(value));
                    }
                }
                WriteAction::Update(change) => {
                    let detect_noop = change.detect_noop;
                    let ready = prepared.update(rank, existing);
                    redone += u64::from(ready.is_none() && prepared.documents.is_some());
                    if let Some(outcome) = ready {
                        match (outcome, existing) {
                            (PreparedUpdate::Write(_), _) => {}
                            (PreparedUpdate::Noop, Some(doc_id)) => {
                                let revision = active.revision(leaves.history(), doc_id);
                                answer(Ok((DocumentWriteOutcome::Noop, revision)));
                                continue;
                            }
                            (PreparedUpdate::Noop | PreparedUpdate::Missing, _) => {
                                answer(Err(DocumentWriteError::DocumentMissing));
                                continue;
                            }
                        }
                    } else if let Some(doc_id) = existing {
                        let patch = std::mem::take(&mut change.doc);
                        let blob = active
                            .blob(doc_id)
                            .or_else(|| prepared.dense_blobs.get(&doc_id).cloned())
                            .or_else(|| {
                                leaves.release();
                                dense_blob(doc_id)
                            })
                            .expect("a live document has a source");
                        let Value::Object(mut merged) = parse_source_blob(&blob, leaves.source())
                        else {
                            unreachable!("document sources are JSON objects");
                        };
                        let changed = merge_document_fields(&mut merged, patch);
                        if detect_noop && !changed {
                            let revision = active.revision(leaves.history(), doc_id);
                            answer(Ok((DocumentWriteOutcome::Noop, revision)));
                            continue;
                        }
                        source = Some(Value::Object(merged));
                    } else if let Some(upsert) = change.upsert.take() {
                        source = Some(Value::Object(upsert));
                    } else {
                        answer(Err(DocumentWriteError::DocumentMissing));
                        continue;
                    }
                }
            }

            let write = match &source {
                Some(_) => None,
                None => prepared
                    .documents
                    .as_ref()
                    .and_then(|documents| documents.items[rank].write()),
            };
            let stored = match &source {
                Some(source) => {
                    let unknown = source.as_object().is_some_and(|object| {
                        object.keys().any(|field| !active.mapping.has_field(field))
                    });
                    if unknown {
                        Arc::make_mut(&mut active.mapping).ensure_fields(source);
                        mapping_changed = true;
                    }
                    let serialized =
                        serde_json::to_vec(source).expect("a validated _source serialises to JSON");
                    store_source_deferred(leaves.source(), &serialized, mode)
                }
                None => {
                    let write = write.expect("a write operation has a prepared payload");
                    store_source_deferred(leaves.source(), &write.serialized, mode)
                }
            };
            let blob = match stored {
                Ok(blob) => blob,
                Err(error) => {
                    // The `_id` keeps the document it has.
                    let reason = error.to_string();
                    answer(Err(DocumentWriteError::Storage { reason }));
                    continue;
                }
            };
            if let Some(write) = write {
                if kinds.is_empty() {
                    kinds.clone_from(&write.kinds);
                } else {
                    for (all, bits) in kinds.iter_mut().zip(&write.kinds) {
                        *all |= bits;
                    }
                }
            }
            let (doc_id, revision) = active.upsert(leaves.history(), id, &resolved, blob, now);
            touched = true;
            debug_assert_eq!((doc_id - doc_base) as usize, minted_by.len());
            minted_by.push(rank as u32);
            doc_ids[rank] = doc_id;
            if let Some(source) = source {
                sources.push((rank as u32, source));
            }
            let outcome = match existing {
                Some(old) => {
                    if let Some(local) = old.checked_sub(doc_base) {
                        doc_ids[minted_by[local as usize] as usize] = NOT_INSERTED;
                    }
                    DocumentWriteOutcome::Updated
                }
                None => DocumentWriteOutcome::Created,
            };
            answer(Ok((outcome, revision)));
        }
        drop(leaves);

        if mapping_changed {
            active.tracker = Arc::new(doc_values::OwnedKindTracker::new(&active.mapping));
            self.set_snapshot(Some(active.snapshot()));
        }
        self.live_count.store(active.live_count, Ordering::Release);
        self.next_seq_no
            .store(active.next_seq_no, Ordering::Release);
        SequencedChunk {
            ticket,
            doc_base,
            doc_end: active.builder.next_doc_id(),
            doc_ids,
            kinds: (kinds_tracker, kinds),
            sources,
            mapping: Arc::clone(&active.mapping),
            tracker: Arc::clone(&active.tracker),
            mapping_changed,
            touched,
            redone,
        }
    }
}

/// Step 3: make the sequenced documents searchable by the next publish.
/// Returns the bytes of their generation.
fn insert(items: &[WriteItem], prepared: Option<PreparedDocuments>, chunk: SequencedChunk) -> u64 {
    let SequencedChunk {
        ticket,
        doc_base,
        doc_end,
        doc_ids,
        kinds: (prepared_tracker, prepared_kinds),
        sources,
        mapping,
        tracker,
        ..
    } = chunk;
    let slots = &ticket.0;
    if doc_end == doc_base {
        return slots.memory_bytes();
    }
    let inserted = |rank: u32| doc_ids[rank as usize] != NOT_INSERTED;
    // The kinds cover every document written, superseded ones included. Those
    // of the prepared ones are kept apart: the chunk may have extended the
    // mapping since.
    let mut kinds: Vec<u8> = Vec::new();
    for (_, source) in &sources {
        let bits = tracker.classify_bits(source);
        if kinds.is_empty() {
            kinds = bits;
        } else {
            for (all, bits) in kinds.iter_mut().zip(bits) {
                *all |= bits;
            }
        }
    }
    let live = || -> AnalyzedBatch {
        analyze_sources(
            sources
                .iter()
                .filter(|(rank, _)| inserted(*rank))
                .map(|(rank, source)| (*rank, source)),
            &mapping,
        )
    };
    let mut batch = match prepared {
        Some(PreparedDocuments {
            mut batch,
            items: prepared,
        }) => {
            if !sources.is_empty() {
                let redone: Vec<u32> = sources.iter().map(|&(rank, _)| rank).collect();
                batch.replace_documents(&redone, live());
            }
            let refused = batch.rejected().iter().any(|&(rank, _)| inserted(rank));
            #[cfg(test)]
            let refused = refused || take_forced_insert_failure(&doc_ids);
            if refused {
                // Nothing reached a slot yet: derive the whole chunk again, so
                // that each document is inserted at most once.
                tracing::warn!("generation insert refused a document; analysing its batch again");
                let mut updated: BTreeMap<u32, Value> = sources.into_iter().collect();
                for ((rank, item), prepared) in (0..).zip(items).zip(&prepared) {
                    if let (None, Some(write)) = (item.source(), prepared.write()) {
                        updated.entry(rank).or_insert_with(|| {
                            serde_json::from_slice(&write.serialized).expect("just serialised")
                        });
                    }
                }
                analyze_sources(
                    (0..)
                        .zip(items)
                        .filter(|&(rank, _)| inserted(rank))
                        .filter_map(|(rank, item)| {
                            Some((rank, item.source().or_else(|| updated.get(&rank))?))
                        }),
                    &mapping,
                )
            } else {
                batch
            }
        }
        None => live(),
    };
    if !WriteInFlight::fans_out() {
        batch.merge_on_this_thread();
    }
    {
        let mut lease = slots.lease();
        if let Err(error) =
            lease
                .slot
                .insert_analyzed(doc_base, doc_end - doc_base, &mut batch, &doc_ids)
        {
            tracing::warn!(%error, "documents stay retrievable but unindexed");
            metrics::counter!("surch_unindexed_docs_total").increment(error.rejected.len() as u64);
        }
    }
    for (tracker, kinds) in [(prepared_tracker, prepared_kinds), (tracker, kinds)] {
        if !kinds.is_empty() {
            tracker.merge_bits(&mut slots.lock().value_kinds, &kinds);
        }
    }
    slots.memory_bytes()
}

/// Step 3 of a chunk, up to the point where it may be acknowledged.
fn insert_chunk(
    writer: &IndexWriter,
    items: &[WriteItem],
    documents: Option<PreparedDocuments>,
    (gate, sequenced): (SharedGate, SequencedChunk),
) -> u64 {
    let bytes = insert(items, documents, sequenced);
    writer.acknowledged.fetch_add(1, Ordering::Release);
    drop(gate);
    bytes
}

/// Why a prepared chunk has to be prepared again.
enum Unsequenced {
    /// The index was deleted or replaced, or its id maps were on disk.
    StaleIndex,
    /// The mapping changed since the chunk was prepared.
    StaleMapping,
}

/// How the chunks of a request were sequenced, for the tests that pin which
/// path a batch takes.
#[derive(Default)]
struct BatchPaths {
    under_sequencer: bool,
}

impl AppState {
    pub(super) fn apply_document_write_batch(
        &self,
        operations: Vec<(DocumentWriteOperation, Option<ConditionalWrite>)>,
        mut generate_id: impl FnMut() -> String,
    ) -> Vec<DocumentWriteResult> {
        if operations.is_empty() {
            return Vec::new();
        }
        let _in_flight = WriteInFlight::enter();
        // Reserve explicit IDs even when their actions occur later in the
        // batch. Later requests can still address a generated ID as any
        // document ID.
        let mut explicit_ids = HashMap::<String, HashSet<String>>::new();
        let has_generated_ids = operations.iter().any(|(operation, _)| {
            matches!(
                operation,
                DocumentWriteOperation::CreateWithGeneratedId { .. }
            )
        });
        if has_generated_ids {
            for (operation, _) in &operations {
                match operation {
                    DocumentWriteOperation::Index { index, id, .. }
                    | DocumentWriteOperation::Create { index, id, .. }
                    | DocumentWriteOperation::Update { index, id, .. }
                    | DocumentWriteOperation::Delete { index, id } => {
                        explicit_ids
                            .entry(index.clone())
                            .or_default()
                            .insert(id.clone());
                    }
                    DocumentWriteOperation::CreateWithGeneratedId { .. } => {}
                }
            }
        }
        let mut results: Vec<Option<DocumentWriteResult>> =
            operations.iter().map(|_| None).collect();
        let mut batches: BTreeMap<String, IndexBatch> = BTreeMap::new();
        for (position, (operation, condition)) in operations.into_iter().enumerate() {
            let (index, id, action) = match operation {
                DocumentWriteOperation::Index { index, id, source } => {
                    (index, id, WriteAction::Index(source))
                }
                DocumentWriteOperation::Create { index, id, source } => {
                    (index, id, WriteAction::Create(source))
                }
                DocumentWriteOperation::CreateWithGeneratedId { index, source } => (
                    index,
                    generate_id(),
                    WriteAction::CreateWithGeneratedId(source),
                ),
                DocumentWriteOperation::Update { index, id, change } => {
                    (index, id, WriteAction::Update(change))
                }
                DocumentWriteOperation::Delete { index, id } => (index, id, WriteAction::Delete),
            };
            let item = WriteItem {
                position,
                id,
                // Elasticsearch auto-creates the target of an index, create or
                // update write, never of a delete: `TransportUpdateAction`
                // creates a missing index before it reads the document, so an
                // update without an `upsert` still leaves the index behind
                // when it then fails with `document_missing_exception`.
                action,
                condition,
            };
            if !batches.contains_key(&index) {
                batches.insert(index.clone(), IndexBatch::default());
            }
            let batch = batches.get_mut(&index).expect("inserted above");
            batch.auto_create |= !matches!(item.action, WriteAction::Delete);
            batch.items.push(item);
        }

        // Elasticsearch creates the batch's write targets before dispatching
        // items. A delete alone cannot create an index, but a delete preceding
        // an index/create (or an upserting update) in that same index gets a
        // shard sequence.
        for (index, batch) in &batches {
            if batch.auto_create {
                self.create_index_for_write(index);
            }
        }
        let mut paths = BatchPaths::default();
        for (index, batch) in &mut batches {
            let reserved = explicit_ids.get(index);
            let mut touched = false;
            for chunk in chunks(&mut batch.items) {
                touched |= self.write_chunk(
                    index,
                    batch.auto_create,
                    chunk,
                    reserved,
                    &mut generate_id,
                    &mut results,
                    &mut paths,
                );
            }
            // Under an explicit refresh policy the writes show nothing yet: the
            // publish that does drops the cached answers.
            if touched && !self.reads_published_only(index) {
                // Lot 1.6: no `refresh_memory_gauges` between bulk chunks, the
                // accounting walks the term dictionary. The gauges are
                // refreshed at the next `/_surch/stats` query, the next
                // `_refresh`, or any single-doc PUT/DELETE.
                self.invalidate_search_cache(index);
            }
        }
        #[cfg(test)]
        {
            let counter = if paths.under_sequencer {
                &BULK_IN_LOCK_FALLBACKS
            } else {
                &BULK_PARALLEL_PREPARE_COMMITS
            };
            counter.with(|count| count.set(count.get() + 1));
        }
        results
            .into_iter()
            .map(|result| result.expect("every operation is answered"))
            .collect()
    }

    fn create_index_for_write(&self, index: &str) {
        if self.index_exists(index) {
            return;
        }
        create_index_if_missing(
            &mut self.catalog_write(),
            index,
            IndexMapping::default(),
            Value::Object(Default::default()),
            BTreeMap::new(),
        );
        self.schedule_refreshes();
    }

    pub(super) fn writer_of(&self, index: &str) -> Option<Arc<IndexWriter>> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get(index)?;
        Some(Arc::clone(&data.writer))
    }

    /// Run `read` on the published view `writer` publishes to, if it is still
    /// the one of `index`.
    pub(super) fn with_view<R>(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        read: impl FnOnce(&InMemoryIndex) -> R,
    ) -> Option<R> {
        let store = self
            .store
            .read()
            .expect("in-memory API state lock should not be poisoned");
        let data = store.indices.get(index)?;
        Arc::ptr_eq(&data.writer, writer).then(|| read(data))
    }

    /// The sequencer of `index`, ready to write. `None` when the index has to
    /// be looked up again: deleted, replaced, or its id maps were on disk.
    fn active_sequencer<'a>(
        &self,
        index: &str,
        writer: &'a Arc<IndexWriter>,
    ) -> Option<MutexGuard<'a, Sequencer>> {
        let mut seq = writer.lock_seq();
        if seq.active.is_none() {
            if self.with_view(index, writer, |data| writer.activate(&mut seq, data)) != Some(true) {
                drop(seq);
                self.bring_id_maps_to_heap(index);
                return None;
            }
            self.watch_idleness();
        }
        Some(seq)
    }

    /// Step 1. `None` when the index has to be looked up again.
    fn prepare_chunk(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        items: &[WriteItem],
        attempt: usize,
    ) -> Option<PreparedChunk> {
        let snapshot = writer.snapshot.read().expect(POISONED).clone();
        let snapshot = match snapshot {
            Some(snapshot) => snapshot,
            None => {
                let _gate = writer.enter()?;
                let seq = self.active_sequencer(index, writer)?;
                seq.active.as_ref()?.snapshot()
            }
        };
        let resolved = map_items(items, |item| snapshot.base.resolve(&item.id));
        let updated: Vec<u32> = items
            .iter()
            .zip(&resolved)
            .filter_map(|(item, resolved)| match (&item.action, resolved) {
                (WriteAction::Update(_), Resolved::Dense(doc_id)) => *doc_id,
                _ => None,
            })
            .collect();
        let dense_blobs = if updated.is_empty() {
            HashMap::new()
        } else {
            self.with_view(index, writer, |data| {
                let blobs = updated.into_iter();
                blobs
                    .filter_map(|doc_id| Some((doc_id, data.dense_blob(doc_id)?)))
                    .collect()
            })?
        };
        let mut observing = Duration::ZERO;
        let documents = if attempt < PREPARE_ATTEMPTS && fields_are_mapped(&snapshot.mapping, items)
        {
            let observed;
            (observed, observing) =
                writer.observe_updates(items, &resolved, &snapshot, &dense_blobs)?;
            // Taken after the documents were found, so it holds them. A pin
            // keeps the sequencer from waiting for these reads.
            let source = (observed.iter().any(Option::is_some)).then(|| writer.source().pin());
            prepare_documents(&snapshot, items, observed, source.as_ref())
        } else {
            None
        };
        Some(PreparedChunk {
            snapshot,
            resolved,
            dense_blobs,
            documents,
            observing,
        })
    }

    /// Write one chunk. Returns whether it changed a document.
    #[allow(clippy::too_many_arguments)]
    fn write_chunk(
        &self,
        index: &str,
        auto_create: bool,
        items: &mut [WriteItem],
        reserved: Option<&HashSet<String>>,
        generate_id: &mut dyn FnMut() -> String,
        results: &mut [Option<DocumentWriteResult>],
        paths: &mut BatchPaths,
    ) -> bool {
        let mut attempt = 0;
        loop {
            let Some(writer) = self.writer_of(index) else {
                if auto_create {
                    self.create_index_for_write(index);
                    continue;
                }
                for item in items {
                    results[item.position] = Some(DocumentWriteResult::Failed {
                        index: index.to_owned(),
                        id: item.id.clone(),
                        error: DocumentWriteError::IndexMissing,
                    });
                }
                return false;
            };
            let Some(mut prepared) = self.prepare_chunk(index, &writer, items, attempt) else {
                continue;
            };
            #[cfg(test)]
            if prepared.documents.is_some() {
                if let Some(hook) = &self.before_bulk_commit {
                    hook();
                }
            }

            writer.grow_source(prepared.source_bytes(items));
            let sequenced = match self.sequence_chunk(
                index,
                &writer,
                items,
                &prepared,
                reserved,
                generate_id,
                results,
            ) {
                Ok(sequenced) => sequenced,
                Err(stale) => {
                    if !prepared.observing.is_zero() {
                        SEQUENCER_HOLDS.record(prepared.observing);
                    }
                    attempt += usize::from(matches!(stale, Unsequenced::StaleMapping));
                    continue;
                }
            };
            paths.under_sequencer |= prepared.documents.is_none();
            if let Err(error) = writer.write_full_blocks() {
                // The documents are complete in memory. Those that come next
                // are refused if there is no room left.
                tracing::error!(%index, %error, "could not write the _source, keeping it in memory");
            }
            let touched = sequenced.1.touched;
            let bytes = insert_chunk(&writer, items, prepared.documents.take(), sequenced);
            writer.note_write();
            self.rotate_if_full(index, &writer, bytes);
            self.keep_within_budget(index, &writer);
            return touched;
        }
    }

    /// Step 2 of a chunk, and the mapping it extended made visible.
    #[allow(clippy::too_many_arguments)]
    fn sequence_chunk(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        items: &mut [WriteItem],
        prepared: &PreparedChunk,
        reserved: Option<&HashSet<String>>,
        generate_id: &mut dyn FnMut() -> String,
        results: &mut [Option<DocumentWriteResult>],
    ) -> Result<(SharedGate, SequencedChunk), Unsequenced> {
        let gate = writer.enter().ok_or(Unsequenced::StaleIndex)?;
        let mut seq = self
            .active_sequencer(index, writer)
            .ok_or(Unsequenced::StaleIndex)?;
        let hold = Instant::now();
        let active = seq.active.as_mut().expect("activated above");
        if prepared.documents.is_some() && !Arc::ptr_eq(&active.mapping, &prepared.snapshot.mapping)
        {
            return Err(Unsequenced::StaleMapping);
        }
        let sequenced = writer.sequence(
            active,
            index,
            items,
            prepared,
            reserved,
            generate_id,
            &|doc_id| {
                self.with_view(index, writer, |data| data.dense_blob(doc_id))
                    .flatten()
            },
            results,
        );
        drop(seq);
        SEQUENCER_HOLDS.record(prepared.observing + hold.elapsed());
        UPDATES_REDONE.fetch_add(sequenced.redone, Ordering::Relaxed);
        if sequenced.mapping_changed {
            self.publish_mapping(index, writer);
        }
        Ok((gate, sequenced))
    }

    /// Show the mapping the sequencer extended, before the write that
    /// extended it is acknowledged. The sequencer only ever adds fields, and
    /// the latest mapping is read under the store lock: a slower writer cannot
    /// bring an older one back.
    fn publish_mapping(&self, index: &str, writer: &Arc<IndexWriter>) {
        let mut store = self.publish_lock();
        if let Some(data) = store.indices.get_mut(index) {
            if Arc::ptr_eq(&data.writer, writer) {
                let snapshot = writer.snapshot.read().expect(POISONED);
                if let Some(snapshot) = snapshot.as_ref() {
                    data.mapping = Arc::clone(&snapshot.mapping);
                }
            }
        }
        drop(store);
        // The answers of an index with an explicit refresh policy outlive the
        // writes, not the mapping they were computed with.
        self.invalidate_search_cache(index);
    }

    /// The store lock for a change readers must see at once.
    pub(super) fn publish_lock(&self) -> StoreWrite<'_> {
        StoreWrite {
            store: self
                .store
                .write()
                .expect("in-memory API state lock should not be poisoned"),
            table: &self.scroll_table,
        }
    }

    /// Step 4: once the generation holds the flush budget, freeze it and let
    /// the lane seal it. `bytes` is the size the caller's batch left it at.
    fn rotate_if_full(&self, index: &str, writer: &Arc<IndexWriter>, bytes: u64) {
        let budget = writer.flush_budget.load(Ordering::Relaxed);
        if budget == NO_BUDGET || bytes < budget {
            return;
        }
        let through = loop {
            {
                let mut seq = writer.lock_seq();
                let full = seq
                    .active
                    .as_ref()
                    .is_some_and(|active| active.slots.memory_bytes() >= budget);
                if !full {
                    break None;
                }
                if writer.lock_frozen().entries.len() < MAX_FROZEN {
                    break Some(writer.freeze(&mut seq));
                }
            }
            // The queue is full: help until it is not.
            let relieved = |queue: &FrozenQueue| queue.entries.len() < MAX_FROZEN;
            self.log_deferred(index, self.drain_until(index, writer, relieved));
        };
        if writer.publishes_inline() {
            // Also waits for a generation another write just rotated.
            let through = through.unwrap_or_else(|| {
                let queue = writer.lock_frozen();
                queue.published_below + queue.entries.len() as u64
            });
            self.log_deferred(index, self.drain_through(index, writer, through));
        } else if through.is_some() {
            self.start_lane(index, writer);
            self.wait_for_lagging_lanes(index, writer);
        }
    }

    /// The segments are installed and the state is consistent whatever the
    /// merge or the fold did: report the failure apart from the writes.
    pub(super) fn log_deferred(&self, index: &str, result: Result<(), RefreshError>) {
        if let Err(error) = result {
            tracing::warn!(%index, %error, "bulk compaction deferred");
        }
    }

    /// Seal and publish in the background until nothing is queued.
    fn start_lane(&self, index: &str, writer: &Arc<IndexWriter>) {
        if !std::mem::replace(&mut writer.lock_frozen().lane_running, true) {
            self.submit_lane(index, writer);
        }
    }

    fn submit_lane(&self, index: &str, writer: &Arc<IndexWriter>) {
        let job = self.lane_job(index, writer);
        self.background.submit(Class::Short, job);
    }

    fn lane_job(&self, index: &str, writer: &Arc<IndexWriter>) -> Job {
        let (state, index) = (WeakState::new(self), index.to_owned());
        let writer = Arc::downgrade(writer);
        Box::new(move || {
            if let Some(state) = state.enter(&writer) {
                if let Some(writer) = writer.upgrade() {
                    state.run_lane(&index, &writer);
                }
            }
        })
    }

    /// Seal the oldest generation and publish it, on a background thread, then
    /// leave the next one for the next turn of the index. Waits for nobody.
    fn run_lane(&self, index: &str, writer: &Arc<IndexWriter>) {
        loop {
            let step = {
                let mut queue = writer.lock_frozen();
                let Some(front) = queue.entries.front() else {
                    queue.lane_running = false;
                    return;
                };
                if let FrozenState::Pending(frozen) = &front.state {
                    let background = Arc::clone(&self.background);
                    let lane = self.lane_job(index, writer);
                    let submit = move || background.submit(Class::Short, lane);
                    if frozen.slots.park(submit) {
                        return;
                    }
                }
                let Some(step) = queue.take_step() else {
                    queue.lane_parked = true;
                    return;
                };
                step
            };
            let published = matches!(step, Step::Publish(..));
            self.run_step(index, writer, step);
            if published {
                break;
            }
        }
        self.submit_lane(index, writer);
    }

    /// Seal and publish what `writer` has frozen, on this thread.
    pub(super) fn help_sealing(&self, index: &str, writer: &Arc<IndexWriter>) {
        let empty = |queue: &FrozenQueue| queue.entries.is_empty();
        self.log_deferred(index, self.drain_until(index, writer, empty));
    }

    fn drain_through(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        generation: u64,
    ) -> Result<(), RefreshError> {
        self.drain_until(index, writer, |queue| queue.published_below >= generation)
    }

    /// Seal and publish frozen generations, along with whoever else does,
    /// until `done`. Under a forced budget, also merge and fold what that leaves
    /// due, and return the first failure. The caller holds neither a lock nor
    /// a ticket.
    fn drain_until(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        done: impl Fn(&FrozenQueue) -> bool,
    ) -> Result<(), RefreshError> {
        let mut queue = writer.lock_frozen();
        while !done(&queue) {
            let Some(step) = queue.take_step() else {
                queue = writer.frozen_changed.wait(queue).expect(POISONED);
                assert!(!queue.failed, "a generation of this index was lost");
                continue;
            };
            drop(queue);
            self.run_step(index, writer, step);
            queue = writer.lock_frozen();
        }
        drop(queue);
        match writer.publishes_inline() {
            true => self.settle_lanes(index, writer),
            false => Ok(()),
        }
    }

    /// What a publish leaves to merge and to fold, once the thread that waited
    /// for it holds nothing.
    fn settle_lanes(&self, index: &str, writer: &Arc<IndexWriter>) -> Result<(), RefreshError> {
        let folded = self.settle_folds(index, writer);
        folded.and(self.settle_merges(index, writer))
    }

    fn run_step(&self, index: &str, writer: &Arc<IndexWriter>, step: Step) {
        let _guard = StepGuard(writer);
        match step {
            Step::Seal(generation, frozen) => {
                #[cfg(test)]
                self.pause_point(PausePoint::Seal);
                let sealed = seal(frozen, |slots| {
                    let reserved =
                        self.with_view(index, writer, |data| data.index.reserve_seal(slots));
                    // An index deleted meanwhile: the result is dropped.
                    reserved.unwrap_or_else(|| DocumentIndex::new().reserve_seal(slots))
                });
                let mut queue = writer.lock_frozen();
                let entry = queue
                    .entries
                    .iter_mut()
                    .find(|entry| entry.generation == generation)
                    .expect("a busy generation stays queued");
                entry.state = FrozenState::Sealed(sealed);
            }
            Step::Publish(generation, sealed) => {
                #[cfg(test)]
                self.pause_point(PausePoint::Publish);
                self.publish_sealed(index, writer, sealed);
                let mut queue = writer.lock_frozen();
                queue.entries.pop_front();
                queue.published_below = generation + 1;
                let parked = std::mem::take(&mut queue.lane_parked);
                drop(queue);
                writer.frozen_changed.notify_all();
                writer.refresh.notify_published();
                if parked {
                    self.submit_lane(index, writer);
                }
                if !writer.publishes_inline() {
                    self.start_folds(index, writer);
                    self.start_merges(index, writer);
                    self.start_syncs(index, writer);
                }
                return;
            }
        }
        writer.frozen_changed.notify_all();
    }

    /// Install one sealed generation: the only store-lock section of a write.
    /// The new version of a document and the death of the previous one become
    /// visible in it together.
    fn publish_sealed(&self, index: &str, writer: &Arc<IndexWriter>, mut sealed: SealedWrites) {
        let _publishing = writer.publishing();
        writer.replay(std::mem::take(&mut sealed.ops));
        // The queue lets one publish run at a time. A fold or a merge may still
        // take the layers seen here away: the install checks.
        let Some((layers, pinned, mut prefixes)) = self.with_view(index, writer, |data| {
            let pinned = data.pinned_layers();
            let prefixes = sealed.plan_prefix_join(data);
            (data.published_layers.clone(), pinned, prefixes)
        }) else {
            return;
        };
        let layers = join_layers(&layers, pinned, &sealed.layer);
        sealed.build_prefix_join(&mut prefixes);
        let mut store = self.publish_lock();
        let hold = Instant::now();
        let Some(data) = writer.view_mut(&mut store, index) else {
            return;
        };
        data.install_generation(sealed, &layers, prefixes);
        let (base, published_below) = (data.id_base(), data.generation_ordinal);
        drop(store);
        let held = hold.elapsed();
        PUBLISH_HOLDS.record(held);
        WRITE_LOCK_HOLDS.record(held);
        PUBLICATIONS.fetch_add(1, Ordering::Relaxed);
        PUBLICATIONS_NS.fetch_add(held.as_nanos() as u64, Ordering::Relaxed);
        writer.rebase(base, published_below);
        if writer.refresh.is_explicit() {
            // The writes did not: nothing they changed was visible.
            self.invalidate_search_cache(index);
        }
    }

    /// Have the lane publish what is pending, without waiting for it.
    pub(super) fn start_publish(&self, index: &str, writer: &Arc<IndexWriter>) {
        if writer.publishes_inline() {
            self.publish_now(index);
            return;
        }
        writer.freeze(&mut writer.lock_seq());
        self.start_lane(index, writer);
    }

    /// Publish every write sequenced before the call.
    pub(super) fn publish_pending(&self, index: &str) -> Result<(), RefreshError> {
        let Some(writer) = self.writer_of(index) else {
            return Ok(());
        };
        if self.with_view(index, &writer, InMemoryIndex::generation_is_empty) != Some(false) {
            return Ok(());
        }
        let published = self.publish_through(index, &writer, writer.sequenced_through());
        published.and(self.settle_lanes(index, &writer))
    }

    /// Publish the generations below `through`, the current one included if it
    /// is among them.
    ///
    /// While a generation is being sealed the current one is left open: its
    /// seal could not start, and the reads that arrive meanwhile share it.
    /// However many wait, one seal cycle then answers them all, instead of one
    /// for the few writes that came between two of them.
    fn publish_through(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        through: u64,
    ) -> Result<(), RefreshError> {
        let mut outcome = Ok(());
        loop {
            let idle_or_done =
                |queue: &FrozenQueue| queue.published_below >= through || queue.entries.is_empty();
            let drained = self.drain_until(index, writer, idle_or_done);
            outcome = outcome.and(drained);
            if writer.has_published(through) {
                return outcome;
            }
            let mut seq = writer.lock_seq();
            match &seq.active {
                // An administrative operation published everything.
                None => return outcome,
                // Unless another thread just did.
                Some(active) if active.generation < through => {
                    writer.freeze(&mut seq);
                }
                Some(_) => {}
            }
        }
    }

    /// The store lock for an administrative operation on `indices`: no write
    /// is in progress on them, none is pending, and none starts until the
    /// guard is dropped. A merge that fails while draining stays armed in the
    /// index, whose next refresh or commit reports it.
    pub(super) fn admin_write<'a>(
        &self,
        indices: impl IntoIterator<Item = &'a str>,
    ) -> AdminWrite<'_> {
        self.exclusive_write(indices, false)
    }

    fn exclusive_write<'a>(
        &self,
        indices: impl IntoIterator<Item = &'a str>,
        commits: bool,
    ) -> AdminWrite<'_> {
        let indices: BTreeSet<&str> = indices.into_iter().collect();
        // Most of the work, while writes still go on.
        for index in &indices {
            self.log_deferred(index, self.publish_pending(index));
        }
        let (catalog, turns) = self.own_indices(&indices);
        let blocked = Instant::now();
        let mut gates = Vec::with_capacity(indices.len());
        let mut drained = Vec::new();
        for index in indices {
            let Some(writer) = self.writer_of(index) else {
                continue;
            };
            gates.push(writer.enter_exclusive());
            self.log_deferred(index, self.publish_pending(index));
            writer.deactivate();
            if commits {
                drained.push((index, writer));
            }
        }
        // A commit may take long to prepare. The gates keep its indices as they
        // are, so the others may come and go meanwhile.
        let mut catalog = Some(catalog);
        if !drained.is_empty() {
            catalog = None;
            for (index, writer) in drained {
                self.prepare_id_maps_for_commit(index, &writer);
            }
        }
        let store = self.publish_lock();
        drop(catalog);
        AdminWrite {
            commits: commits.then_some(blocked),
            store,
            _gates: gates,
            _turns: turns,
            _holds: Vec::new(),
        }
    }

    /// The catalog lock, and the commit turns of `indices`, in the order of
    /// their names: nobody else commits, replaces or deletes them.
    fn own_indices(&self, indices: &BTreeSet<&str>) -> (MutexGuard<'_, ()>, Vec<CommitTurn>) {
        loop {
            let writers = indices.iter().filter_map(|index| self.writer_of(index));
            let turns: Vec<_> = writers.map(CommitTurn::wait).collect();
            let catalog = self.catalog.lock().expect("catalog lock");
            // An index may have been created or replaced until then.
            let mut held = turns.iter();
            let current = indices.iter().filter_map(|index| self.writer_of(index));
            if current
                .into_iter()
                .all(|writer| held.any(|turn| turn.is_of(&writer)))
            {
                return (catalog, turns);
            }
        }
    }

    /// [`Self::admin_write`] for an operation that commits `index`. What it
    /// waits for, it waits for before writes are held up.
    pub(super) fn commit_write(&self, index: &str) -> AdminWrite<'_> {
        let hold = CommitStep::Settle.time(|| self.settle_for_commit(index));
        let mut write = self.exclusive_write([index], true);
        write._holds.extend(hold);
        write
    }
}

/// See [`AppState::admin_write`]. The store is released before the gates.
pub(super) struct AdminWrite<'a> {
    /// Since when a commit keeps the writes of its indices out.
    commits: Option<Instant>,
    store: StoreWrite<'a>,
    _gates: Vec<ExclusiveGate>,
    _turns: Vec<CommitTurn>,
    _holds: Vec<Hold>,
}

impl Drop for AdminWrite<'_> {
    fn drop(&mut self) {
        if let Some(since) = self.commits {
            CommitStep::Blocked.record(since.elapsed());
        }
    }
}

impl std::ops::Deref for AdminWrite<'_> {
    type Target = MemoryStore;
    fn deref(&self) -> &MemoryStore {
        &self.store
    }
}

impl std::ops::DerefMut for AdminWrite<'_> {
    fn deref_mut(&mut self) -> &mut MemoryStore {
        &mut self.store
    }
}

/// `items` cut into the chunks one sequencer hold covers.
fn chunks(mut items: &mut [WriteItem]) -> impl Iterator<Item = &mut [WriteItem]> {
    std::iter::from_fn(move || {
        let (mut bytes, mut updates) = (0, 0);
        let fits = |item: &&WriteItem| {
            let first = bytes == 0;
            bytes += item.json_bytes();
            updates += usize::from(matches!(item.action, WriteAction::Update(_)));
            first || (bytes <= CHUNK_MAX_BYTES && updates <= CHUNK_MAX_UPDATES)
        };
        let len = items.iter().take(CHUNK_MAX_DOCS).take_while(fits).count();
        let (chunk, rest) = std::mem::take(&mut items).split_at_mut(len);
        items = rest;
        (len > 0).then_some(chunk)
    })
}

// --- Realtime reads -------------------------------------------------------

/// A document as the last sequenced write left it.
pub(super) struct RealtimeDocument {
    pub(super) source: Value,
    pub(super) revision: DocumentRevision,
}

impl IndexWriter {
    /// What each update of a chunk starts from, as of now. `None` for the
    /// other items, and for an update the sequencer must do itself: an earlier
    /// item of the chunk writes the same document, or it was folded away
    /// meanwhile. `None` altogether when the index has to be looked up again.
    /// Also how long that held the sequencer.
    fn observe_updates(
        &self,
        items: &[WriteItem],
        resolved: &[Resolved],
        snapshot: &WriterSnapshot,
        dense_blobs: &HashMap<u32, SourceBlob>,
    ) -> Option<(Vec<Option<Observed>>, Duration)> {
        let is_update = |item: &WriteItem| matches!(item.action, WriteAction::Update(_));
        if !items.iter().any(is_update) {
            return Some((items.iter().map(|_| None).collect(), Duration::ZERO));
        }
        let mut seen = HashSet::with_capacity(items.len());
        let first: Vec<bool> = items.iter().map(|item| seen.insert(&*item.id)).collect();
        let seq = self.lock_seq();
        let hold = Instant::now();
        let active = seq.active.as_ref()?;
        let observed = items.iter().zip(resolved).zip(first);
        let observed = observed.map(|((item, resolved), first)| {
            if !first || !is_update(item) {
                return None;
            }
            let earlier = Some((resolved, snapshot.covers_below));
            let doc_id = active.lookup(&item.id, earlier).live();
            let blob = match doc_id {
                None => None,
                Some(doc_id) => {
                    let blob = active.blob(doc_id);
                    Some(blob.or_else(|| dense_blobs.get(&doc_id).cloned())?)
                }
            };
            Some(Observed { doc_id, blob })
        });
        let observed = observed.collect();
        drop(seq);
        Some((observed, hold.elapsed()))
    }

    /// The live document of each `_id`, with its revision, and its `_source`
    /// handle unless the published dense base holds it. `None` when nothing is
    /// pending: the published view answers.
    #[allow(clippy::type_complexity)]
    fn lookup_live(
        &self,
        ids: &[&str],
    ) -> Option<Vec<Option<(u32, DocumentRevision, Option<SourceBlob>)>>> {
        let seq = self.lock_seq();
        let active = seq.active.as_ref()?;
        let history = self.history();
        let found = ids.iter().map(|id| {
            let doc_id = active.lookup(id, None).live()?;
            Some((
                doc_id,
                active.revision(&history, doc_id),
                active.blob(doc_id),
            ))
        });
        Some(found.collect())
    }
}

impl AppState {
    /// The current document of each `_id`, unpublished writes included. `None`
    /// for an unknown index.
    pub(super) fn realtime_documents(
        &self,
        index: &str,
        ids: &[&str],
    ) -> Option<Vec<Option<RealtimeDocument>>> {
        loop {
            let writer = {
                let store = self
                    .store
                    .read()
                    .expect("in-memory API state lock should not be poisoned");
                let data = store.indices.get(index)?;
                if data.generation_is_empty() {
                    let documents = ids.iter().map(|id| data.published_document(id)).collect();
                    // The history runs ahead of the view while a later
                    // generation is being published: only trust it if there
                    // is still none.
                    if data.generation_is_empty() {
                        return Some(documents);
                    }
                }
                Arc::clone(&data.writer)
            };
            let Some(found) = writer.lookup_live(ids) else {
                continue;
            };
            // The dense slot of a document dies with it. If that happened
            // since the lookup, look the `_id` up again.
            let found = self.with_view(index, &writer, |data| {
                let complete = found.into_iter().map(|found| match found {
                    Some((doc_id, revision, None)) => {
                        let blob = data.dense_blob(doc_id)?;
                        Some(Some((blob, revision)))
                    }
                    Some((_, revision, Some(blob))) => Some(Some((blob, revision))),
                    None => Some(None),
                });
                complete.collect::<Option<Vec<_>>>()
            });
            let Some(Some(found)) = found else {
                continue;
            };
            let source = writer.source();
            let documents = found.into_iter().map(|found| {
                found.map(|(blob, revision)| RealtimeDocument {
                    source: parse_source_blob(&blob, &source),
                    revision,
                })
            });
            return Some(documents.collect());
        }
    }
}

// --- An index nobody else writes to ----------------------------------------

impl InMemoryIndex {
    /// Publish the pending writes in place, for the caller that owns the index
    /// or holds its gate exclusively. The latter drained the queue first, so
    /// nothing is left to do and the sequencer is not touched. A generation
    /// that another thread seals or publishes is left to it, with the
    /// following ones: [`RefreshError::Busy`].
    pub(super) fn publish_pending(&mut self) -> Result<(), RefreshError> {
        if self.generation_is_empty() {
            return Ok(());
        }
        let writer = Arc::clone(&self.writer);
        writer.freeze(&mut writer.lock_seq());
        let mut outcome = Ok(());
        loop {
            let entry = {
                let mut queue = writer.lock_frozen();
                match queue.entries.front() {
                    None => break,
                    Some(front) if !matches!(front.state, FrozenState::Pending(_)) => {
                        outcome = Err(RefreshError::Busy);
                        break;
                    }
                    Some(_) => queue.entries.pop_front(),
                }
            };
            let Some(FrozenState::Pending(frozen)) = entry.map(|entry| entry.state) else {
                unreachable!("checked under the same lock");
            };
            let mut sealed = seal(frozen, |slots| self.index.reserve_seal(slots));
            writer.replay(std::mem::take(&mut sealed.ops));
            let pinned = self.pinned_layers();
            let layers = join_layers(&self.published_layers, pinned, &sealed.layer);
            let mut prefixes = sealed.plan_prefix_join(self);
            sealed.build_prefix_join(&mut prefixes);
            self.install_generation(sealed, &layers, prefixes);
        }
        writer.lock_frozen().published_below = self.generation_ordinal;
        writer.rebase(self.id_base(), self.generation_ordinal);
        writer.refresh.notify_published();
        outcome.and_then(|()| self.merge_in_place())
    }
}

/// Serial writes to an index of its own, for the differential tests of the id
/// maps. Counters of the view follow the writer; lookups are realtime.
#[cfg(test)]
impl InMemoryIndex {
    fn with_active<R>(&mut self, write: impl FnOnce(&IndexWriter, &mut Active) -> R) -> R {
        let writer = Arc::clone(&self.writer);
        let mut seq = writer.lock_seq();
        if let Some(active) = &mut seq.active {
            // The tests also publish and fold the view directly.
            if active.ops.is_empty() {
                active.base = Arc::new(self.id_base());
            }
        }
        assert!(writer.activate(&mut seq, self));
        let active = seq.active.as_mut().expect("just activated");
        let result = write(&writer, active);
        self.next_doc_id = active.builder.next_doc_id();
        self.live_count = active.live_count;
        writer
            .next_seq_no
            .store(active.next_seq_no, Ordering::Release);
        writer
            .live_count
            .store(active.live_count, Ordering::Release);
        self.terms_finalized = false;
        result
    }

    pub(super) fn upsert_document_deferred(
        &mut self,
        id: &str,
        source: &Value,
        existing: Option<u32>,
    ) -> (u32, DocumentRevision) {
        self.with_active(|writer, active| {
            Arc::make_mut(&mut active.mapping).ensure_fields(source);
            let resolved = active.lookup(id, None);
            assert_eq!(resolved.live(), existing);
            let serialized = serde_json::to_vec(source).expect("a JSON source");
            let blob =
                store_source_bytes(&mut writer.source_mut(), &serialized, source_write_mode());
            active.upsert(
                &writer.history(),
                id,
                &resolved,
                blob,
                write_history::now_ms(),
            )
        })
    }

    pub(super) fn delete_document_deferred(&mut self, id: &str, doc_id: u32) {
        self.with_active(|writer, active| {
            let resolved = active.lookup(id, None);
            assert_eq!(resolved.live(), Some(doc_id));
            active.delete(&writer.history(), id, &resolved, write_history::now_ms());
        });
    }

    /// Write one document, searchable at the next publish.
    pub(super) fn upsert_document(&mut self, id: &str, source: Value) {
        let existing = self.resolve_uid(id);
        let (doc_id, _) = self.upsert_document_deferred(id, &source, existing);
        self.with_active(|_, active| {
            let mut batch = analyze_sources([(0, &source)], &active.mapping);
            let mut lease = active.slots.lease();
            lease
                .slot
                .insert_analyzed(doc_id, 1, &mut batch, &[doc_id])
                .expect("an indexable document");
        });
        self.mapping = self.with_active(|_, active| Arc::clone(&active.mapping));
    }

    /// Run `read` on the id maps with the pending generation on top.
    pub(super) fn realtime<R>(&self, read: impl FnOnce(id_layers::LayeredIdMap<'_>) -> R) -> R {
        let seq = self.writer.lock_seq();
        let current = seq.active.as_ref().map(|active| &active.builder);
        let mut dead = id_layers::DeadBits::clone(&self.dead);
        if let Some(builder) = current {
            dead.extend_from_slice(builder.tombstones());
        }
        read(id_layers::LayeredIdMap {
            dense: &self.dense,
            layers: &self.published_layers,
            current,
            dead: &dead,
        })
    }

    pub(super) fn resolve_uid(&self, id: &str) -> Option<u32> {
        self.realtime(|ids| ids.resolve_uid(id))
    }

    pub(super) fn realtime_uid_for_doc_id(&self, doc_id: u32) -> Option<String> {
        self.realtime(|ids| ids.uid_for_doc_id(doc_id).map(|uid| uid.into_owned()))
    }

    pub(super) fn realtime_blob_for_doc_id(&self, doc_id: u32) -> Option<SourceBlob> {
        self.realtime(|ids| ids.blob_for_doc_id(doc_id))
    }

    pub(super) fn realtime_is_live_document(&self, doc_id: u32) -> bool {
        self.realtime(|ids| ids.is_live_document(doc_id))
    }

    pub(super) fn realtime_live_doc_ids(&self) -> Vec<u32> {
        self.realtime(|ids| ids.live_doc_ids(self.next_doc_id).collect())
    }
}

#[cfg(test)]
#[path = "state_index_writer_tests.rs"]
mod tests;

// --- Test hooks -----------------------------------------------------------

/// Steps a test can hold a thread before.
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PausePoint {
    Seal,
    Publish,
    MergeBuild,
    MergeInstall,
    FoldInstall,
    /// Of a merge the background lane does.
    TierInstall,
    /// A commit has pinned what it writes, and written nothing.
    CommitWrite,
    /// Its files are written, and no manifest names them.
    CommitManifest,
    /// The manifest names them; the files of the generation before are there.
    CommitSweep,
    /// It is durable, and the index does not know yet.
    CommitInstall,
}

#[cfg(test)]
impl AppState {
    pub(super) fn pause_point(&self, point: PausePoint) {
        if let Some(hook) = &self.on_pause_point {
            hook(point);
        }
    }
}
