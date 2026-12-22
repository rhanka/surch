//! Background folds of the id layers into the dense id maps of an index, and
//! background merges of its forward maps (lot M4b of the segment writer
//! design).
//!
//! The dense maps are made of immutable pieces: chunks of document slots over
//! adjacent document ranges, and [`ForwardTier`]s, one FST per fold, where the
//! newest one that knows an `_id` answers for it. A fold therefore never
//! touches what is already there. As a segment merge ([`super::merge_lane`]),
//! it runs in three steps:
//!
//! 1. plan, under the store read lock: pin the oldest published layers;
//! 2. build, with no lock: one chunk and one tier. A delete leaves a marker in
//!    the tier, as long as an older tier may know the `_id`;
//! 3. install, under the store write lock: swap the layers for them. Then the
//!    writer takes the new base.
//!
//! A document that died since the plan needs nothing: its bit in
//! [`DeadBits`] hides its slot, and the layer that killed it, newer than the
//! folded ones, answers for its `_id`. Only a commit, which folds every layer
//! first, writes those deaths in the slots and clears the bits.
//!
//! Tiers of similar sizes are merged on a lane of their own, so that the merge
//! of large ones, which takes a minute per ten million `_id`s or so, never
//! holds up the folds. An index with a data directory ends its commits with
//! one tier, the only shape the persisted format knows.
//!
//! Lock order: a lane turn is taken before any other lock. Plans and installs
//! take the store alone; the sequencer is taken after the store is released.

use std::sync::atomic::{AtomicBool, Ordering};

use surch_index::document_index::prefix_layers::{stack_run_due, MAX_STACK_LAYERS};

use super::id_layers::{DeadBits, IdEntry, IdLayer};
use super::index_writer::IndexWriter;
use super::merge_lane::{Lane, Permit, LOOK_AGAIN};
use super::*;

#[path = "state_tier_build.rs"]
mod tier_build;

/// What a tier answers for an `_id` whose last state in it is deleted.
const DELETED: u64 = u64::MAX;

/// Newest tiers up to this many `_id`s together are merged by the fold that
/// added the last one, which takes milliseconds.
const SMALL_TIER_IDS: usize = if cfg!(test) { 64 } else { 1 << 16 };

/// Newest chunks up to this many bytes together are always joined.
const TINY_CHUNK_BYTES: usize = 64 * 1024;

/// Chunks from this size on are never copied again.
const LARGE_CHUNK_BYTES: usize = 1 << 20;

/// `_id`s handled between two looks at a cancel flag.
const CANCEL_EVERY: usize = 4_096;

/// Folds behind, in budgets, from which writers give them a moment.
const LAGGING_BUDGETS: u64 = 4;

// --- Forward maps -----------------------------------------------------------

/// One immutable `_id` → document map.
#[derive(Debug)]
pub(super) struct ForwardTier(Map<Vec<u8>>);

/// The forward maps of an index, oldest first.
#[derive(Clone, Debug, Default)]
pub(super) struct ForwardTiers(Vec<Arc<ForwardTier>>);

impl ForwardTiers {
    /// The document `id` resolves to, which may have died since.
    pub(super) fn get(&self, id: &str) -> Option<u32> {
        let mut newest_first = self.0.iter().rev();
        let value = newest_first.find_map(|tier| tier.0.get(id.as_bytes()))?;
        (value != DELETED).then_some(value as u32)
    }

    pub(super) fn from_map(map: Option<Map<Vec<u8>>>) -> Self {
        Self(map.into_iter().map(ForwardTier).map(Arc::new).collect())
    }

    pub(super) fn count(&self) -> usize {
        self.0.len()
    }

    pub(super) fn bytes(&self) -> u64 {
        let bytes = |tier: &Arc<ForwardTier>| tier.0.as_fst().as_bytes().len() as u64;
        self.0.iter().map(bytes).sum()
    }

    /// Identity and size of each tier.
    pub(super) fn allocations(&self) -> impl Iterator<Item = (usize, u64)> + '_ {
        self.0.iter().map(|tier| {
            let bytes = tier.0.as_fst().as_bytes().len() as u64;
            (Arc::as_ptr(tier) as usize, bytes)
        })
    }

    /// The map a commit writes. Merges the tiers if several are left, which
    /// the lanes normally did before the store was locked.
    pub(super) fn single(&self) -> Result<Option<Arc<ForwardTier>>, RefreshError> {
        match &self.0[..] {
            [] => Ok(None),
            [only] => Ok(Some(Arc::clone(only))),
            tiers => {
                let plan = TierPlan {
                    tiers: tiers.to_vec(),
                    oldest: true,
                };
                plan.build(&AtomicBool::new(false), Effort::Commit)
            }
        }
    }

    /// All the tiers into one, if there are several.
    pub(super) fn plan_one(&self) -> Option<TierPlan> {
        self.plan(TierScope::One)
    }

    fn plan(&self, scope: TierScope) -> Option<TierPlan> {
        let sizes: Vec<u64> = self.0.iter().map(|tier| tier.0.len() as u64).collect();
        let mut total = 0;
        let small = sizes
            .iter()
            .rposition(|&ids| {
                total += ids;
                total > SMALL_TIER_IDS as u64
            })
            .map_or(0, |at| at + 1);
        let run = match scope {
            TierScope::Small => small..sizes.len(),
            // The small tiers are left to the folds, which would otherwise
            // overtake a long merge.
            TierScope::Large => {
                let start = stack_run_due(&sizes[..small], SMALL_TIER_IDS as u64)?;
                start..small
            }
            TierScope::One => 0..sizes.len(),
        };
        (run.len() > 1).then(|| TierPlan {
            tiers: self.0[run.clone()].to_vec(),
            oldest: run.start == 0,
        })
    }

    /// Any run of tiers, for the differential tests.
    #[cfg(test)]
    pub(super) fn plan_range(&self, run: std::ops::Range<usize>) -> TierPlan {
        TierPlan {
            tiers: self.0[run.clone()].to_vec(),
            oldest: run.start == 0,
        }
    }

    /// Swap the tiers of `plan` for `merged`. `false`, and nothing changes,
    /// when they are no longer there.
    pub(super) fn replace(&mut self, plan: &TierPlan, merged: Option<Arc<ForwardTier>>) -> bool {
        let run = &plan.tiers;
        let same = |tiers: &[Arc<ForwardTier>]| same_pieces(tiers, run);
        let Some(at) = self.0.windows(run.len()).position(same) else {
            return false;
        };
        self.0.splice(at..at + run.len(), merged);
        true
    }
}

impl ForwardTier {
    pub(super) fn as_bytes(&self) -> &[u8] {
        self.0.as_fst().as_bytes()
    }
}

fn same_pieces<T>(left: &[Arc<T>], right: &[Arc<T>]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(left, right)| Arc::ptr_eq(left, right))
}

/// Which tiers to merge.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TierScope {
    /// The newest ones, while they are small.
    Small,
    /// The larger ones, once enough of them are of similar sizes.
    Large,
    /// All of them into one.
    One,
}

/// Adjacent tiers to merge.
pub(super) struct TierPlan {
    tiers: Vec<Arc<ForwardTier>>,
    /// No tier is older: the markers of deleted `_id`s have done their work.
    oldest: bool,
}

/// How many threads a fold or a merge of forward maps may take.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Effort {
    /// One: nobody waits for it.
    Background,
    /// The pool of the commits.
    Commit,
}

/// `_id`s from which building a map on several threads pays off.
const PARALLEL_IDS: usize = if cfg!(test) { 48 } else { 1 << 16 };

impl Effort {
    /// The tier that holds `keys`, `count` of them at most.
    fn build_tier(
        self,
        keys: &(impl tier_build::Keys + Send),
        count: usize,
        cancel: &AtomicBool,
    ) -> Result<Option<Arc<ForwardTier>>, RefreshError> {
        let map = match self {
            Self::Commit if count >= PARALLEL_IDS => commit::pool().install(|| {
                // More parts than threads, as they are of any size.
                tier_build::build(keys, 8 * rayon::current_num_threads(), cancel)
            }),
            _ => tier_build::build(keys, 1, cancel),
        };
        Ok(map?.map(ForwardTier).map(Arc::new))
    }
}

fn look_at(cancel: &AtomicBool) -> Result<(), RefreshError> {
    match cancel.load(Ordering::Relaxed) {
        true => Err(MergeError::Cancelled.into()),
        false => Ok(()),
    }
}

impl TierPlan {
    /// The state of each `_id` in the newest of the tiers that know it.
    pub(super) fn build(
        &self,
        cancel: &AtomicBool,
        effort: Effort,
    ) -> Result<Option<Arc<ForwardTier>>, RefreshError> {
        let maps: Vec<_> = self.tiers.iter().map(|tier| &tier.0).collect();
        let count = maps.iter().map(|map| map.len()).sum();
        let skipped = self.oldest.then_some(DELETED);
        effort.build_tier(&tier_build::Newest { maps, skipped }, count, cancel)
    }
}

// --- Folds ------------------------------------------------------------------

/// The oldest published layers, to fold into the dense maps.
pub(super) struct FoldPlan {
    layers: Vec<Arc<IdLayer>>,
    dead: Arc<DeadBits>,
    /// Newest chunks, copied into the new one.
    joined: Vec<Arc<IdChunk>>,
    /// No tier is there yet.
    oldest: bool,
    /// Keeps publishes from merging `layers` with later ones, until the plan
    /// is installed or dropped.
    _pin: Arc<usize>,
}

/// How many of the oldest published layers each fold in progress reads.
#[derive(Debug, Default)]
pub(super) struct FoldPin(Mutex<Vec<std::sync::Weak<usize>>>);

impl FoldPin {
    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<std::sync::Weak<usize>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Pin the `layers` oldest layers until the result is dropped. The caller
    /// that owns the index may plan a fold beside the one of the lane.
    fn pin(&self, layers: usize) -> Arc<usize> {
        let pin = Arc::new(layers);
        let mut pins = self.lock();
        pins.retain(|pin| pin.strong_count() > 0);
        pins.push(Arc::downgrade(&pin));
        pin
    }

    fn layers(&self) -> usize {
        let pins = self.lock();
        let live = pins.iter().filter_map(std::sync::Weak::upgrade);
        live.map(|layers| *layers).max().unwrap_or(0)
    }
}

/// What the layers of a plan become. No chunk when they minted no document, no
/// tier when they leave nothing to say.
#[derive(Clone)]
pub(super) struct Folded {
    chunk: Option<Arc<IdChunk>>,
    tier: Option<Arc<ForwardTier>>,
}

impl FoldPlan {
    /// Fold `layers`, all those above `dense`, for the owner of both.
    pub(super) fn of_layers(
        layers: Vec<Arc<IdLayer>>,
        dead: Arc<DeadBits>,
        dense: &DenseIdMaps,
    ) -> Result<Option<Self>, RefreshError> {
        match layers.first() {
            None => return Ok(None),
            Some(first) if first.doc_base != dense.doc_count() => return Err(RefreshError::IdMaps),
            Some(_) => {}
        }
        Ok(Some(Self {
            layers,
            dead,
            joined: Vec::new(),
            oldest: dense.forward.count() == 0,
            // The view of the caller is its own: nobody joins its layers.
            _pin: Arc::default(),
        }))
    }

    fn docs(&self) -> std::ops::Range<u32> {
        let first = self.layers.first().expect("a plan holds a layer");
        let last = self.layers.last().expect("a plan holds a layer");
        first.doc_base..last.doc_end
    }

    pub(super) fn build(
        &self,
        cancel: &AtomicBool,
        effort: Effort,
    ) -> Result<Folded, RefreshError> {
        let (chunk, tier) = match effort {
            Effort::Background => (self.build_chunk(cancel), self.build_tier(cancel, effort)),
            Effort::Commit => commit::pool().join(
                || self.build_chunk(cancel),
                || self.build_tier(cancel, effort),
            ),
        };
        Ok(Folded {
            chunk: chunk?.map(Arc::new),
            tier: tier?,
        })
    }

    /// The slots of every document of the layers; those of a dead one are
    /// empty.
    fn build_chunk(&self, cancel: &AtomicBool) -> Result<Option<IdChunk>, RefreshError> {
        let docs = self.docs();
        if docs.is_empty() {
            return Ok(None);
        }
        let start = self.joined.first().map_or(docs.start, |chunk| chunk.start);
        let slots = (docs.end - start) as usize;
        let mut chunk = IdChunk {
            start,
            reverse_uids: Vec::new(),
            reverse_offsets: Vec::with_capacity(slots + 1),
            documents: Vec::with_capacity(slots),
        };
        chunk.reverse_offsets.push(0);
        for older in &self.joined {
            let base = chunk.reverse_uids.len() as u32;
            let ends = older.reverse_offsets.iter().skip(1);
            chunk.reverse_offsets.extend(ends.map(|end| base + end));
            chunk.reverse_uids.extend_from_slice(&older.reverse_uids);
            chunk.documents.extend_from_slice(&older.documents);
        }
        let mut next = docs.start;
        for layer in &self.layers {
            if layer.doc_base != next {
                return Err(RefreshError::IdMaps);
            }
            next = layer.doc_end;
            for doc_id in layer.doc_base..layer.doc_end {
                if (doc_id as usize).is_multiple_of(CANCEL_EVERY) {
                    look_at(cancel)?;
                }
                let live = !self.dead.contains(doc_id);
                let slot = match (live, layer.uid(doc_id), layer.blob(doc_id)) {
                    (false, ..) | (_, None, None) => 0,
                    (true, Some(uid), Some(blob)) => {
                        chunk.reverse_uids.extend_from_slice(uid.as_bytes());
                        pack_source_blob(blob)
                    }
                    // A live document has both or none.
                    _ => return Err(RefreshError::IdMaps),
                };
                chunk.documents.push(slot);
                let end = u32::try_from(chunk.reverse_uids.len());
                chunk
                    .reverse_offsets
                    .push(end.map_err(|_| RefreshError::IdMaps)?);
            }
        }
        chunk.reverse_uids.shrink_to_fit();
        Ok(Some(chunk))
    }

    /// The last state of every `_id` the layers mention.
    fn build_tier(
        &self,
        cancel: &AtomicBool,
        effort: Effort,
    ) -> Result<Option<Arc<ForwardTier>>, RefreshError> {
        let ids = self.layers.iter().map(|layer| layer.forward.len()).sum();
        let mut states: Vec<(&str, usize, u64)> = Vec::with_capacity(ids);
        for (age, layer) in self.layers.iter().rev().enumerate() {
            look_at(cancel)?;
            states.extend(layer.forward.iter().map(|(id, entry)| match entry {
                IdEntry::Live { doc_id } => (id.as_ref(), age, u64::from(*doc_id)),
                IdEntry::Deleted { .. } => (id.as_ref(), age, DELETED),
            }));
        }
        look_at(cancel)?;
        match effort {
            Effort::Background => states.sort_unstable_by_key(|&(id, age, _)| (id, age)),
            Effort::Commit => states.par_sort_unstable_by_key(|&(id, age, _)| (id, age)),
        }
        look_at(cancel)?;
        states.dedup_by_key(|&mut (id, ..)| id);
        let states = states.into_iter().map(|(id, _, value)| (id, value));
        let states: Vec<_> = states
            .filter(|&(_, value)| value != DELETED || !self.oldest)
            .collect();
        effort.build_tier(&tier_build::Sorted(&states), states.len(), cancel)
    }
}

impl IdChunk {
    fn bytes(&self) -> usize {
        self.documents.capacity() * 8
            + self.reverse_offsets.capacity() * 4
            + self.reverse_uids.capacity()
    }
}

impl DenseIdMaps {
    /// Add what the layers above these maps became.
    pub(super) fn push_fold(&mut self, folded: Folded) {
        if let Some(chunk) = folded.chunk {
            self.frozen = self.filled_chunks();
            self.tail = chunk;
        }
        self.forward.0.extend(folded.tier);
    }

    /// Chunks that hold a document, oldest first.
    pub(super) fn filled_chunks(&self) -> Vec<Arc<IdChunk>> {
        let chunks = self.frozen.iter().chain(std::iter::once(&self.tail));
        chunks
            .filter(|chunk| !chunk.documents.is_empty())
            .cloned()
            .collect()
    }

    /// The newest chunks a fold of `docs` documents copies into its own, so
    /// that small folds neither pile up nor copy a slot more than a few times.
    /// The first `pinned` ones stay: a scroll would keep the replaced copy in
    /// memory. The fan-out limit wins over that.
    fn chunks_to_join(&self, docs: u32, pinned: usize) -> Vec<Arc<IdChunk>> {
        let mut chunks = self.filled_chunks();
        let small = chunks
            .iter()
            .rposition(|chunk| chunk.bytes() >= LARGE_CHUNK_BYTES)
            .map_or(0, |at| at + 1);
        let mut from = chunks.len();
        // An `_id` takes some twenty bytes beside its slot and its offset.
        let mut total = docs as usize * 32;
        while from > small.max(pinned) {
            let previous = chunks[from - 1].bytes();
            if total + previous > TINY_CHUNK_BYTES && previous > 2 * total {
                break;
            }
            total += previous;
            from -= 1;
        }
        if chunks.len() - small >= MAX_STACK_LAYERS {
            from = from.min(small + MAX_STACK_LAYERS / 2);
        }
        chunks.split_off(from)
    }

    /// Empty the slots of the dead documents. Copies a chunk only when a
    /// scroll reads it and it holds one.
    pub(super) fn empty_dead_slots(&mut self, dead: &DeadBits) {
        let mut dead = dead.iter().peekable();
        let chunks = self
            .frozen
            .iter_mut()
            .chain(std::iter::once(&mut self.tail));
        for chunk in chunks {
            let end = chunk.start + chunk.documents.len() as u32;
            while let Some(doc_id) = dead.next_if(|&doc_id| doc_id < end) {
                let at = (doc_id - chunk.start) as usize;
                if chunk.documents[at] != 0 {
                    Arc::make_mut(chunk).documents[at] = 0;
                }
            }
        }
    }
}

/// The immutable pieces an open scroll reads. Whoever replaced one with a copy
/// would leave both in memory, so small publishes and folds leave them alone.
#[derive(Debug)]
pub(super) struct ScrollPin {
    chunks: usize,
    prefix_layers: usize,
}

/// The pins of the open scrolls. A pin lives in the view of its scroll and
/// nowhere else.
#[derive(Debug, Default)]
pub(super) struct ScrollPins(Mutex<Vec<std::sync::Weak<ScrollPin>>>);

impl ScrollPins {
    pub(super) fn pin(&self, data: &InMemoryIndex) -> Arc<ScrollPin> {
        let pin = Arc::new(ScrollPin {
            chunks: data.dense.filled_chunks().len(),
            prefix_layers: data.index.prefix_layer_count(),
        });
        let mut pins = self.lock();
        pins.retain(|pin| pin.strong_count() > 0);
        pins.push(Arc::downgrade(&pin));
        pin
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Vec<std::sync::Weak<ScrollPin>>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn most(&self, pieces: impl Fn(&ScrollPin) -> usize) -> usize {
        let pins = self.lock();
        let open = pins.iter().filter_map(std::sync::Weak::upgrade);
        open.map(|pin| pieces(&pin)).max().unwrap_or(0)
    }

    /// Oldest chunks of the dense maps to leave alone.
    fn chunks(&self) -> usize {
        self.most(|pin| pin.chunks)
    }

    /// Oldest prefix layers to leave alone.
    pub(super) fn prefix_layers(&self) -> usize {
        self.most(|pin| pin.prefix_layers)
    }
}

impl InMemoryIndex {
    /// Documents of the published layers.
    fn unfolded_docs(&self) -> u64 {
        let end = self.published_layers.last().map(|layer| layer.doc_end);
        end.map_or(0, |end| u64::from(end - self.dense.doc_count()))
    }

    fn fold_due(&self) -> bool {
        let budget = self.resolved_densify_budget_docs();
        budget.is_some_and(|budget| self.unfolded_docs() >= budget)
    }

    fn folds_lag(&self) -> bool {
        let budget = self.resolved_densify_budget_docs();
        budget.is_some_and(|budget| self.unfolded_docs() / LAGGING_BUDGETS >= budget)
    }

    /// How many of the oldest published layers stay as they are: those a scroll
    /// or a fold reads.
    pub(super) fn pinned_layers(&self) -> usize {
        let pinned = self.pinned_layers.load(Ordering::Relaxed);
        pinned.max(self.fold_pin.layers())
    }

    /// Fold every published layer. Pins them, so that the publishes of the
    /// meantime leave them as they are.
    pub(super) fn plan_fold(&self) -> Option<FoldPlan> {
        if self.published_layers.is_empty() || self.dense.disk.is_some() {
            return None;
        }
        let layers = self.published_layers.clone();
        let pin = self.fold_pin.pin(layers.len());
        let docs = self.unfolded_docs() as u32;
        let joined = match docs {
            0 => Vec::new(),
            docs => self.dense.chunks_to_join(docs, self.scroll_pins.chunks()),
        };
        Some(FoldPlan {
            layers,
            dead: Arc::clone(&self.dead),
            joined,
            oldest: self.dense.forward.count() == 0,
            _pin: pin,
        })
    }

    /// Swap the layers of `plan` for what they became. `false`, and nothing
    /// changes, when they or the chunks to join are no longer there. The
    /// caller drops `plan`, and what it pins, off the lock.
    pub(super) fn install_fold(&mut self, plan: &FoldPlan, folded: Folded) -> bool {
        let count = plan.layers.len();
        let layers = self.published_layers.get(..count);
        if !layers.is_some_and(|layers| same_pieces(layers, &plan.layers))
            || self.dense.disk.is_some()
            || self.dense.doc_count() != plan.docs().start
            || plan.oldest != (self.dense.forward.count() == 0)
        {
            return false;
        }
        let mut chunks = self.dense.filled_chunks();
        let kept = chunks.len().checked_sub(plan.joined.len());
        if !kept.is_some_and(|kept| same_pieces(&chunks[kept..], &plan.joined)) {
            return false;
        }
        let dense = Arc::make_mut(&mut self.dense);
        if let Some(chunk) = folded.chunk {
            chunks.truncate(chunks.len() - plan.joined.len());
            dense.frozen = chunks;
            dense.tail = chunk;
        }
        dense.forward.0.extend(folded.tier);
        self.published_layers.drain(..count);
        let pinned = self.pinned_layers.get_mut();
        *pinned = pinned.saturating_sub(count);
        // Every plan starts at the oldest layer: the others that are left can
        // no longer be installed, and have nothing to keep apart.
        self.fold_pin = FoldPin::default();
        self.folded_below = plan.layers[count - 1].generation + 1;
        self.dense_epoch += 1;
        self.note_id_maps_changed();
        true
    }

    /// Swap the tiers of `plan` for `merged`; see [`ForwardTiers::replace`].
    /// The maps say the same: what a commit wrote of them stays valid.
    pub(super) fn install_tiers(
        &mut self,
        plan: &TierPlan,
        merged: Option<Arc<ForwardTier>>,
    ) -> bool {
        if self.dense.disk.is_some() {
            return false;
        }
        let replaced = Arc::make_mut(&mut self.dense).forward.replace(plan, merged);
        if replaced {
            self.note_id_maps_changed();
        }
        replaced
    }

    fn note_id_maps_changed(&mut self) {
        self.id_maps_version += 1;
        self.scroll_generation = Arc::default();
    }

    /// Fold on this thread, for the caller that owns the index.
    pub(super) fn fold_in_place(&mut self) -> Result<(), RefreshError> {
        let never = AtomicBool::new(false);
        if let Some(plan) = self.plan_fold() {
            let folded = plan.build(&never, Effort::Commit)?;
            if !self.install_fold(&plan, folded) {
                return Err(RefreshError::IdMaps);
            }
        }
        if let Some(plan) = self.dense.forward.plan(TierScope::Small) {
            let merged = plan.build(&never, Effort::Commit)?;
            self.install_tiers(&plan, merged);
        }
        Ok(())
    }
}

// --- Lanes ------------------------------------------------------------------

/// Work of one lane, until nothing is left of it.
type LaneWork = fn(&AppState, &str, &Arc<IndexWriter>) -> Result<(), RefreshError>;

impl AppState {
    /// Fold the published layers while they reach the budget, or whatever
    /// there is of them, once. Waits for the fold in progress.
    pub(super) fn run_folds(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        all: bool,
    ) -> Result<(), RefreshError> {
        while let Some(_turn) = writer.folds.turn(true) {
            let plan = self.with_view(index, writer, |data| {
                (all || data.fold_due()).then(|| data.plan_fold()).flatten()
            });
            let Some(plan) = plan.flatten() else {
                break;
            };
            let started = Instant::now();
            let effort = match all {
                true => Effort::Commit,
                false => Effort::Background,
            };
            let folded = plan.build(writer.folds.cancel_flag(), effort);
            let folded = folded.inspect_err(id_maps_failed)?;
            #[cfg(test)]
            self.pause_point(index_writer::PausePoint::FoldInstall);
            FOLD_BUILDS.record(started.elapsed());
            self.install_ids(index, writer, |data| data.install_fold(&plan, folded));
            DENSIFY_FIRINGS.fetch_add(1, Ordering::Relaxed);
            let elapsed = started.elapsed().as_nanos() as u64;
            DENSIFY_NS.fetch_add(elapsed, Ordering::Relaxed);
            self.merge_tiers(index, writer, TierScope::Small, writer.folds.cancel_flag())?;
            if all {
                break;
            }
        }
        Ok(())
    }

    /// Merge the tiers of `scope`. `false` when there was nothing to merge.
    /// The caller holds the turn of the lane that does.
    fn merge_tiers(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        scope: TierScope,
        cancel: &AtomicBool,
    ) -> Result<bool, RefreshError> {
        let plan = self.with_view(index, writer, |data| data.dense.forward.plan(scope));
        let Some(plan) = plan.flatten() else {
            return Ok(false);
        };
        let started = Instant::now();
        let effort = match scope {
            TierScope::One => Effort::Commit,
            TierScope::Small | TierScope::Large => Effort::Background,
        };
        let merged = plan.build(cancel, effort).inspect_err(id_maps_failed)?;
        TIER_MERGES.record(started.elapsed());
        #[cfg(test)]
        if scope == TierScope::Large {
            self.pause_point(index_writer::PausePoint::TierInstall);
        }
        self.install_ids(index, writer, |data| data.install_tiers(&plan, merged));
        Ok(true)
    }

    /// Change the published id maps by `install`, then show them to the
    /// writer.
    fn install_ids(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
        install: impl FnOnce(&mut InMemoryIndex) -> bool,
    ) {
        let mut store = self.publish_lock();
        let hold = Instant::now();
        let base = writer
            .view_mut(&mut store, index)
            .and_then(|data| install(data).then(|| (data.id_base(), data.generation_ordinal)));
        drop(store);
        let held = hold.elapsed();
        FOLD_INSTALLS.record(held);
        WRITE_LOCK_HOLDS.record(held);
        if let Some((base, published_below)) = base {
            writer.rebase(base, published_below);
        }
    }

    fn run_tier_merges(&self, index: &str, writer: &Arc<IndexWriter>) -> Result<(), RefreshError> {
        while let Some(_turn) = writer.tier_merges.turn(true) {
            let cancel = writer.tier_merges.cancel_flag();
            let _permit = Permit::acquire(cancel);
            match self.merge_tiers(index, writer, TierScope::Large, cancel) {
                Ok(true) => {}
                Ok(false) | Err(RefreshError::Merge(MergeError::Cancelled)) => break,
                Err(error) => return Err(error),
            }
        }
        Ok(())
    }

    /// Have the background threads fold and merge whatever the last publish
    /// left to do. Returns whether something is due.
    pub(super) fn start_folds(&self, index: &str, writer: &Arc<IndexWriter>) -> bool {
        let due = self.with_view(index, writer, |data| {
            let tiers = data.dense.forward.plan(TierScope::Large).is_some();
            (data.fold_due() && data.dense.disk.is_none(), tiers)
        });
        let (folds, tiers) = due.unwrap_or_default();
        if folds {
            let work: LaneWork = |state, index, writer| {
                state.run_folds(index, writer, false)?;
                state.start_folds(index, writer);
                Ok(())
            };
            self.start_thread("surch-fold", index, writer, |writer| &writer.folds, work);
        }
        if tiers {
            let work: LaneWork = Self::run_tier_merges;
            self.start_thread(
                "surch-ids",
                index,
                writer,
                |writer| &writer.tier_merges,
                work,
            );
        }
        folds || tiers
    }

    /// Folds after a publish this thread waited for. The lanes do them, except
    /// under a forced budget, so that forced layouts stay deterministic.
    pub(super) fn settle_folds(
        &self,
        index: &str,
        writer: &Arc<IndexWriter>,
    ) -> Result<(), RefreshError> {
        let forced = self.with_view(index, writer, |data| {
            matches!(
                data.densify_budget_override,
                DensifyBudgetOverride::Forced(_)
            )
        });
        if forced == Some(true) || writer.publishes_inline() {
            self.run_folds(index, writer, false)?;
        }
        self.start_folds(index, writer);
        Ok(())
    }

    /// Fold every published layer, whatever the budget, for a commit.
    pub(super) fn fold_for_commit(&self, index: &str, writer: &Arc<IndexWriter>) {
        self.log_deferred(index, self.run_folds(index, writer, true));
    }

    /// Fold what is left, and leave one forward map in an index a commit is
    /// about to write. The caller holds the gate exclusively, and no other
    /// lock. What fails here is found again, and reported, by the commit.
    pub(super) fn prepare_id_maps_for_commit(&self, index: &str, writer: &Arc<IndexWriter>) {
        self.fold_for_commit(index, writer);
        let persists = self.store.read().expect("store lock").data_dir.is_some();
        let several = self.with_view(index, writer, |data| data.dense.forward.count() > 1);
        if !persists || several != Some(true) {
            return;
        }
        // What it is merging is merged again below.
        writer.tier_merges.cancel();
        if let Some(_turn) = writer.tier_merges.turn(true) {
            let never = AtomicBool::new(false);
            let merged = self.merge_tiers(index, writer, TierScope::One, &never);
            self.log_deferred(index, merged.map(|_| ()));
        }
    }

    /// Whether so many layers wait that writers should let the folds catch up.
    pub(super) fn folds_lag(&self, index: &str, writer: &Arc<IndexWriter>) -> bool {
        self.with_view(index, writer, InMemoryIndex::folds_lag) == Some(true)
    }

    /// Run `work` on the thread of `lane`, unless it runs already: it then
    /// looks for work again before it stops.
    pub(super) fn start_thread(
        &self,
        name: &str,
        index: &str,
        writer: &Arc<IndexWriter>,
        lane: fn(&IndexWriter) -> &Lane,
        work: LaneWork,
    ) {
        if !lane(writer).claim_thread() {
            return;
        }
        let (state, index, held) = (self.clone(), index.to_owned(), Arc::clone(writer));
        let run = move || loop {
            lane(&held).thread_looks();
            let done = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                state.log_deferred(&index, work(&state, &index, &held));
            }));
            if done.is_err() {
                // Nothing was installed: the index stays as it is.
                tracing::error!(%index, "background work on an index panicked");
                lane(&held).thread_looks();
            }
            if lane(&held).thread_stops() {
                return;
            }
        };
        let spawned = std::thread::Builder::new().name(name.to_owned()).spawn(run);
        if let Err(error) = spawned {
            tracing::warn!(%error, name, "no thread for background work");
            lane(writer).thread_looks();
            lane(writer).thread_stops();
        }
    }

    /// Test and bench hook: wait until no background work of `index` runs or
    /// is due. `false` past `timeout`, or once a merge failed and waits for its
    /// retry.
    #[doc(hidden)]
    pub fn wait_for_lanes(&self, index: &str, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let Some(writer) = self.writer_of(index) else {
            return true;
        };
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if !self.wait_for_merges(index, left) {
                return false;
            }
            let lanes = [
                &writer.folds,
                &writer.tier_merges,
                &writer.merges,
                &writer.syncs,
            ];
            let idle = lanes.iter().all(|lane| lane.is_idle());
            let due = self.start_folds(index, &writer);
            if idle && !due {
                return true;
            }
            let idle = lanes.iter().all(|lane| lane.wait_idle(deadline));
            if !idle || Instant::now() >= deadline {
                return false;
            }
            // A fold that fails stays due.
            std::thread::sleep(LOOK_AGAIN);
        }
    }

    /// Diagnostic: forward maps, id layers and prefix layers a lookup in
    /// `index` may visit.
    #[doc(hidden)]
    pub fn id_map_shape(&self, index: &str) -> Option<(usize, usize, usize)> {
        let store = self.store.read().expect("store lock");
        let data = store.indices.get(index)?;
        Some((
            data.dense.forward.count(),
            data.published_layers.len(),
            data.index.prefix_layer_count(),
        ))
    }
}

/// The published maps are untouched: say so, whoever deals with the failure.
fn id_maps_failed(error: &RefreshError) {
    if matches!(error, RefreshError::Merge(MergeError::Cancelled)) {
        return;
    }
    metrics::counter!("surch_merge_aborted_total", "reason" => "id_maps").increment(1);
    tracing::error!(%error, "id map merge aborted, retaining previous maps");
}
