//! Layered id maps of the generation-based write path (lots M1/M2 of
//! `.design-review.md` §5, skeleton `.design-fable.md` §2.3): the layered
//! id map (`IdLayer`), the layered lookup chain over a dense base
//! (`LayeredIdMap`), the global `dead` doc-id bitset (`DeadBits`), and the
//! M4b tiered forward-FST dense backend (`ForwardFstTier` /
//! `LayeredDenseIdMaps`).
//!
//! `InMemoryIndex` reads and writes its ids through the layers, over the
//! monolithic [`DenseIdMaps`]. The tiered forward FST is not used yet: it is
//! the shape M4b (mandatory after the M0/S5 failure at 29 M ids) builds on.
//! The dense base is behind the [`DenseForward`] trait so that the tiered FST
//! stack can replace the monolithic `fst::Map` without changing the layer
//! logic or incurring `O(N)` per-tranche rebuilds.
//!
//! Design contracts implemented here (`.design-fable.md` §2.3,
//! `.design-review.md` §4/§5):
//!
//! - One layer per generation, or per run of small adjacent generations
//!   ([`IdLayer::absorb`]). Every operation on an `_id` writes
//!   an entry for it in the current layer (an overwrite writes `Live(new)`,
//!   a delete writes `Deleted { version, expires_at }`); within a layer the
//!   entry is replaced in place, so a layer holds the last state of the
//!   `_id` in its generation. Newest-first lookup therefore returns the last
//!   state overall, and an `_id` absent from every layer has not been
//!   written since the dense base, so the base answer is current.
//! - Doc-id keyed helpers check `dead` FIRST (the position
//!   `deleted_since_dense` has today), then locate the layer by doc range
//!   (O(log L) binary search over `doc_end`) or the dense chunks.
//! - `dead` is independent of the index overlay on purpose: overlay bits
//!   are cleared by merges, id-map liveness is cleared by densify/commit,
//!   and an unindexed document must stay live in the id map. Bits are set at
//!   publish for every tombstone target of the generation; `dead` is
//!   grow-only between commits (1 bit per minted doc id: ~3.7 MB at 29.4 M)
//!   and reset at commit only after all layers are folded and dead dense
//!   slots have been zeroed with chunk COW (review amendment 5).
//! - Folding layers `..k` into a [`ForwardFstTier`] + [`IdChunk`] is
//!   `O(folded log folded)` with zero touch of older tiers or chunks;
//!   compacting adjacent tiers streams through `fst::map::OpBuilder::union`
//!   keeping the newest tier's `doc_id` and dropping dead entries, with
//!   carry-over deletes remaining masked by `dead` at lookup time.

use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;

use fst::map::OpBuilder;
use fst::{Map, MapBuilder, Streamer};

use super::write_history::DocumentRevision;
use super::{pack_source_blob, unpack_document_slot, DenseIdMaps, IdChunk, SourceBlob};

/// The last state of one `_id` inside one generation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum IdEntry {
    /// The `_id` resolves to this live doc id.
    Live { doc_id: u32 },
    /// The `_id` was deleted in this generation; `version` and `expires_at`
    /// support delete→recreate version continuation across unpublished layers
    /// (`.design-fable.md` §2.3/§2.5).
    Deleted { version: u64, expires_at: u64 },
}

/// Ids a layer may hold after absorbing the next generation. It bounds the
/// absorption itself; the layers an `_id` lookup visits between two densifies
/// are then a few dozen at most, however many publishes reads trigger.
pub const MAX_ABSORBED_IDS: usize = 1 << 16;

/// One generation's id-map layer. Immutable once frozen: the writer mutates
/// its own current layer through [`IdLayerBuilder`] and freezes it into an
/// `IdLayer` at rotation; lookups only ever see frozen layers plus the
/// writer's current builder.
#[derive(Clone, Debug, Default)]
pub struct IdLayer {
    /// Generation ordinal (monotonic per index).
    pub generation: u64,
    /// Doc ids minted by the generation: `[doc_base, doc_end)`.
    pub doc_base: u32,
    pub doc_end: u32,
    /// Every `_id` written in the generation → its last state in it.
    pub forward: HashMap<Arc<str>, IdEntry>,
    /// `doc_id - doc_base` → `_id` (`None`: superseded inside its generation
    /// or deleted before freeze).
    pub reverse: Vec<Option<Arc<str>>>,
    /// `doc_id - doc_base` → `_source` handle.
    pub documents: Vec<Option<SourceBlob>>,
    /// `doc_id - doc_base` → revision decided at sequencing time (lot M2:
    /// realtime reads and condition checks for unpublished documents read
    /// it here; the published history carries the same revision after
    /// publish replay). `None` until [`IdLayerBuilder::record_revision`]
    /// fills the slot; slots of superseded documents keep their revision.
    pub revisions: Vec<Option<DocumentRevision>>,
    /// Doc ids killed by the generation, any age, sorted & deduped at freeze.
    pub tombstones: Vec<u32>,
    /// Live-document delta of the generation (+1 per fresh insert, −1 per
    /// successful delete, 0 per overwrite).
    pub live_delta: i64,
}

impl IdLayer {
    /// Whether this layer covers `doc_id`.
    pub fn covers(&self, doc_id: u32) -> bool {
        doc_id >= self.doc_base && doc_id < self.doc_end
    }

    /// The `_id` of a doc id minted by this layer.
    pub fn uid(&self, doc_id: u32) -> Option<&Arc<str>> {
        if !self.covers(doc_id) {
            return None;
        }
        self.reverse
            .get((doc_id - self.doc_base) as usize)
            .and_then(Option::as_ref)
    }

    /// The `_source` handle of a doc id minted by this layer.
    pub fn blob(&self, doc_id: u32) -> Option<&SourceBlob> {
        if !self.covers(doc_id) {
            return None;
        }
        self.documents
            .get((doc_id - self.doc_base) as usize)
            .and_then(Option::as_ref)
    }

    /// Whether `doc_id` has a live uid in this layer without cloning.
    pub fn has_uid(&self, doc_id: u32) -> bool {
        self.uid(doc_id).is_some()
    }

    /// Whether `doc_id` has a live `_source` handle in this layer without cloning.
    pub fn has_blob(&self, doc_id: u32) -> bool {
        self.blob(doc_id).is_some()
    }

    /// Extend this layer with the generation that follows it, in time
    /// proportional to that generation: lookups then answer what they did
    /// with the two layers stacked.
    pub fn absorb(&mut self, newer: IdLayer) {
        debug_assert_eq!(self.doc_end, newer.doc_base);
        self.generation = newer.generation;
        self.doc_end = newer.doc_end;
        self.forward.extend(newer.forward);
        self.reverse.extend(newer.reverse);
        self.documents.extend(newer.documents);
        self.revisions.extend(newer.revisions);
        self.tombstones.extend(newer.tombstones);
        self.tombstones.sort();
        self.tombstones.dedup();
        self.live_delta += newer.live_delta;
    }

    /// The revision decided for `doc_id` when this generation minted it.
    pub fn revision(&self, doc_id: u32) -> Option<DocumentRevision> {
        if !self.covers(doc_id) {
            return None;
        }
        self.revisions
            .get((doc_id - self.doc_base) as usize)
            .copied()
            .flatten()
    }
}

/// The mutable current layer of a writer. Freeze it into an [`IdLayer`] at
/// rotation; until then lookups see it as the newest layer.
#[derive(Debug, Default)]
pub struct IdLayerBuilder {
    generation: u64,
    doc_base: u32,
    next_doc_id: u32,
    forward: HashMap<Arc<str>, IdEntry>,
    reverse: Vec<Option<Arc<str>>>,
    documents: Vec<Option<SourceBlob>>,
    revisions: Vec<Option<DocumentRevision>>,
    tombstones: Vec<u32>,
    live_delta: i64,
}

impl IdLayerBuilder {
    /// Start a generation covering doc ids from `doc_base`, with the given
    /// generation ordinal.
    pub fn new(generation: u64, doc_base: u32) -> Self {
        Self {
            generation,
            doc_base,
            next_doc_id: doc_base,
            ..Self::default()
        }
    }

    /// First doc id covered by this generation.
    pub fn doc_base(&self) -> u32 {
        self.doc_base
    }

    /// The doc id the next minted document will get.
    pub fn next_doc_id(&self) -> u32 {
        self.next_doc_id
    }

    /// Record a fresh insert or a mint-new overwrite: `id` now resolves to
    /// the newly minted doc id, and the superseded `old_doc_id` (if any) is
    /// tombstoned. Returns the minted doc id.
    pub fn record_upsert(&mut self, id: &str, blob: SourceBlob, old_doc_id: Option<u32>) -> u32 {
        let doc_id = self.next_doc_id;
        self.next_doc_id += 1;
        let uid: Arc<str> = Arc::from(id);
        let local = (doc_id - self.doc_base) as usize;
        if self.reverse.len() <= local {
            self.reverse.resize(local + 1, None);
            self.documents.resize(local + 1, None);
            self.revisions.resize(local + 1, None);
        }
        self.reverse[local] = Some(Arc::clone(&uid));
        self.documents[local] = Some(blob);
        self.forward.insert(uid, IdEntry::Live { doc_id });
        match old_doc_id {
            Some(old) => {
                // Retract layer-local slots if the superseded doc was minted
                // in this generation, and record the tombstone uniformly for
                // publish-time `dead` installation.
                if old >= self.doc_base && old < doc_id {
                    let old_local = (old - self.doc_base) as usize;
                    if let Some(slot) = self.reverse.get_mut(old_local) {
                        *slot = None;
                    }
                    if let Some(slot) = self.documents.get_mut(old_local) {
                        *slot = None;
                    }
                }
                self.tombstones.push(old);
            }
            None => self.live_delta += 1,
        }
        doc_id
    }

    /// Record a delete: `id` becomes absent (retaining `version` and
    /// `expires_at` for delete→recreate version continuation) and `doc_id`
    /// (when the id was live) is tombstoned with `live_delta -= 1`.
    pub fn record_delete(&mut self, id: &str, doc_id: Option<u32>, version: u64, expires_at: u64) {
        self.forward.insert(
            Arc::from(id),
            IdEntry::Deleted {
                version,
                expires_at,
            },
        );
        if let Some(doc_id) = doc_id {
            if doc_id >= self.doc_base && doc_id < self.next_doc_id {
                let local = (doc_id - self.doc_base) as usize;
                if let Some(slot) = self.reverse.get_mut(local) {
                    *slot = None;
                }
                if let Some(slot) = self.documents.get_mut(local) {
                    *slot = None;
                }
            }
            self.tombstones.push(doc_id);
            self.live_delta -= 1;
        }
    }

    /// Record the revision decided for a document this builder minted.
    /// Lot M2 sequencing decides the revision first (against the layered
    /// history view), mints through [`Self::record_upsert`], then fills
    /// the slot here so realtime reads of the unpublished document see
    /// the acknowledged `(version, seq_no)` before publish replay.
    pub fn record_revision(&mut self, doc_id: u32, revision: DocumentRevision) {
        let local = (doc_id - self.doc_base) as usize;
        if self.revisions.len() <= local {
            self.revisions.resize(local + 1, None);
        }
        self.revisions[local] = Some(revision);
    }

    /// The shared `_id` of a live document this builder minted.
    pub fn uid(&self, doc_id: u32) -> Option<&Arc<str>> {
        let local = doc_id.checked_sub(self.doc_base)?;
        self.reverse.get(local as usize)?.as_ref()
    }

    /// Doc ids this builder killed so far.
    #[cfg(test)]
    pub(super) fn tombstones(&self) -> &[u32] {
        &self.tombstones
    }

    /// The `_source` handle of a live document this builder minted.
    pub fn blob(&self, doc_id: u32) -> Option<&SourceBlob> {
        let local = doc_id.checked_sub(self.doc_base)?;
        self.documents.get(local as usize)?.as_ref()
    }

    /// The last state recorded for `id` in this builder, if written here.
    pub fn entry(&self, id: &str) -> Option<&IdEntry> {
        self.forward.get(id)
    }

    /// The revision recorded for `doc_id` minted by this builder, if any.
    pub fn revision(&self, doc_id: u32) -> Option<DocumentRevision> {
        if doc_id < self.doc_base || doc_id >= self.next_doc_id {
            return None;
        }
        self.revisions
            .get((doc_id - self.doc_base) as usize)
            .copied()
            .flatten()
    }

    /// Freeze into an immutable [`IdLayer`]. Tombstones are sorted and
    /// deduplicated; trailing `None` slots beyond `doc_end` are trimmed.
    pub fn freeze(self) -> IdLayer {
        let doc_end = self.next_doc_id;
        let mut tombstones = self.tombstones;
        tombstones.sort_unstable();
        tombstones.dedup();
        let used = (doc_end - self.doc_base) as usize;
        let mut reverse = self.reverse;
        let mut documents = self.documents;
        let mut revisions = self.revisions;
        reverse.truncate(used);
        documents.truncate(used);
        revisions.truncate(used);
        IdLayer {
            generation: self.generation,
            doc_base: self.doc_base,
            doc_end,
            forward: self.forward,
            reverse,
            documents,
            revisions,
            tombstones,
            live_delta: self.live_delta,
        }
    }
}

/// The dense base of the layered lookup: today the monolithic
/// [`DenseIdMaps`], tomorrow the M4b [`LayeredDenseIdMaps`] tiered
/// forward-FST stack. Lookups go newest-layer-first and fall through to the
/// base only on a miss everywhere above.
pub trait DenseForward {
    /// `doc_id` for `uid` in the dense base, without regard to pending
    /// `dead` bits (the caller filters through `dead`).
    fn forward_get(&self, uid: &str) -> Option<u32>;
    /// UID for `doc_id` in the dense base; `None` for a hole or out of range.
    fn uid(&self, doc_id: u32) -> Option<Cow<'_, str>>;
    /// `_source` handle for `doc_id` in the dense base; `None` for a hole or
    /// out of range.
    fn blob(&self, doc_id: u32) -> Option<SourceBlob>;
    /// Whether `doc_id` has a non-hole uid (avoids I/O on disk-backed maps).
    fn has_uid(&self, doc_id: u32) -> bool {
        self.uid(doc_id).is_some()
    }
    /// Whether `doc_id` has a non-hole `_source` handle (avoids I/O on
    /// disk-backed maps).
    fn has_blob(&self, doc_id: u32) -> bool {
        self.blob(doc_id).is_some()
    }
    /// Number of doc ids the dense base covers (live or holes).
    fn doc_count(&self) -> u32;
}

impl DenseForward for DenseIdMaps {
    fn forward_get(&self, uid: &str) -> Option<u32> {
        self.forward_get(uid)
    }

    fn uid(&self, doc_id: u32) -> Option<Cow<'_, str>> {
        self.uid(doc_id)
    }

    fn blob(&self, doc_id: u32) -> Option<SourceBlob> {
        self.blob(doc_id)
    }

    fn has_uid(&self, doc_id: u32) -> bool {
        self.has_uid(doc_id)
    }

    fn has_blob(&self, doc_id: u32) -> bool {
        self.has_blob(doc_id)
    }

    fn doc_count(&self) -> u32 {
        self.doc_count()
    }
}

/// The global dead doc-id bitset: replaces `deleted_since_dense`. Bits are
/// set at publish for every tombstone target of the generation; grow-only
/// between commits (1 bit per minted doc id: ~3.7 MB at 29.4 M docs) and
/// reset at commit only after all layers are folded and dead dense slots
/// have been zeroed. Behind an `Arc` in the published view so a scroll can
/// share it (`Arc::make_mut` copies only when shared).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DeadBits {
    bits: Vec<u64>,
    count: usize,
}

impl DeadBits {
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark `doc_id` dead. Idempotent.
    pub fn insert(&mut self, doc_id: u32) {
        let idx = doc_id as usize;
        let word = idx / 64;
        if word >= self.bits.len() {
            self.bits.resize(word + 1, 0);
        }
        let mask = 1u64 << (idx % 64);
        if self.bits[word] & mask == 0 {
            self.bits[word] |= mask;
            self.count += 1;
        }
    }

    /// Mark every doc id in `doc_ids` dead.
    pub fn extend_from_slice(&mut self, doc_ids: &[u32]) {
        for &doc_id in doc_ids {
            self.insert(doc_id);
        }
    }

    /// Whether `doc_id` is dead. Doc ids past the highest one ever inserted
    /// are simply absent (never resized).
    pub fn contains(&self, doc_id: u32) -> bool {
        let idx = doc_id as usize;
        let word = idx / 64;
        self.bits
            .get(word)
            .is_some_and(|w| w & (1u64 << (idx % 64)) != 0)
    }

    /// Number of dead doc ids, O(1).
    pub fn count(&self) -> usize {
        self.count
    }

    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// Reset at commit, after all layers are folded and the dense slots of
    /// dead documents have been zeroed.
    pub fn clear(&mut self) {
        self.bits.clear();
        self.count = 0;
    }

    /// Forget every dead doc id below `boundary` (lot M2 densify: the
    /// folded dense slots encode those deaths as holes, so the bits have
    /// done their work). Bits at or above `boundary` — tombstones of the
    /// still-current generation — survive. Word storage is shrunk from
    /// the front only logically: fully-below words are zeroed in place
    /// (doc ids are absolute indices, so no shifting is possible or
    /// needed), keeping the clear O(words below boundary).
    pub fn clear_below(&mut self, boundary: u32) {
        if boundary == 0 || self.bits.is_empty() {
            return;
        }
        let full_words = (boundary as usize) / 64;
        let mut cleared = 0usize;
        for word in self.bits.iter_mut().take(full_words) {
            cleared += word.count_ones() as usize;
            *word = 0;
        }
        let rem = (boundary as usize) % 64;
        if rem > 0 {
            if let Some(word) = self.bits.get_mut(full_words) {
                let mask = (1u64 << rem) - 1;
                cleared += (*word & mask).count_ones() as usize;
                *word &= !mask;
            }
        }
        self.count -= cleared.min(self.count);
    }

    /// Number of backing `u64` words allocated (memory accounting).
    pub fn word_count(&self) -> usize {
        self.bits.len()
    }

    /// Dead doc ids in ascending order.
    pub fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.bits.iter().enumerate().flat_map(|(word, &bits)| {
            let base = (word * 64) as u32;
            (0..64u32).filter_map(move |bit| (bits & (1u64 << bit) != 0).then_some(base + bit))
        })
    }
}

/// The layered id map: a dense base plus a stack of frozen layers (oldest
/// first, non-overlapping ascending `[doc_base, doc_end)`), with the
/// writer's current layer as the newest entry. Lookups go newest-first; the
/// first hit wins.
pub struct LayeredIdMap<'a, D: DenseForward> {
    /// The dense base (today [`DenseIdMaps`], tomorrow [`LayeredDenseIdMaps`]).
    pub dense: &'a D,
    /// Frozen layers, OLDEST first; lookups scan newest first for `_id` and
    /// binary search by `doc_end` for `doc_id`.
    pub layers: &'a [Arc<IdLayer>],
    /// The writer's current (mutable) layer, newest of all. `None` for a
    /// purely published view.
    pub current: Option<&'a IdLayerBuilder>,
    /// The global dead bitset, checked FIRST by every doc-id keyed helper.
    pub dead: &'a DeadBits,
}

impl<'a, D: DenseForward> LayeredIdMap<'a, D> {
    /// Locate the unique frozen layer covering `doc_id` in `O(log L)`.
    /// Using `doc_end <= doc_id` automatically skips empty deletes-only
    /// layers (`doc_base == doc_end`).
    fn layer_for_doc_id(&self, doc_id: u32) -> Option<&'a IdLayer> {
        let idx = self.layers.partition_point(|layer| layer.doc_end <= doc_id);
        self.layers
            .get(idx)
            .map(Arc::as_ref)
            .filter(|layer| layer.covers(doc_id))
    }

    /// Resolve `_id` to its live doc id: current layer, then frozen layers
    /// newest first, then the dense base (filtered by `dead`). The first hit
    /// wins; a `Deleted` entry means absent.
    pub fn resolve_uid(&self, id: &str) -> Option<u32> {
        if let Some(current) = self.current {
            if let Some(entry) = current.forward.get(id) {
                return match entry {
                    IdEntry::Live { doc_id } => Some(*doc_id),
                    IdEntry::Deleted { .. } => None,
                };
            }
        }
        for layer in self.layers.iter().rev() {
            if let Some(entry) = layer.forward.get(id) {
                return match entry {
                    IdEntry::Live { doc_id } => Some(*doc_id),
                    IdEntry::Deleted { .. } => None,
                };
            }
        }
        let doc_id = self.dense.forward_get(id)?;
        if self.dead.contains(doc_id) {
            None
        } else {
            Some(doc_id)
        }
    }

    /// UID for `doc_id`: `dead` FIRST (a tombstoned doc id can never become
    /// live again), then current layer, then binary search over frozen
    /// layers, then the dense base.
    pub fn uid_for_doc_id(&self, doc_id: u32) -> Option<Cow<'a, str>> {
        if self.dead.contains(doc_id) {
            return None;
        }
        if let Some(current) = self.current {
            if doc_id >= current.doc_base && doc_id < current.next_doc_id {
                return current
                    .reverse
                    .get((doc_id - current.doc_base) as usize)
                    .and_then(Option::as_ref)
                    .map(|uid| Cow::Borrowed(uid.as_ref()));
            }
        }
        if let Some(layer) = self.layer_for_doc_id(doc_id) {
            return layer.uid(doc_id).map(|uid| Cow::Borrowed(uid.as_ref()));
        }
        if doc_id < self.dense.doc_count() {
            self.dense.uid(doc_id)
        } else {
            None
        }
    }

    /// `_source` handle for `doc_id`: same order as [`Self::uid_for_doc_id`].
    pub fn blob_for_doc_id(&self, doc_id: u32) -> Option<SourceBlob> {
        if self.dead.contains(doc_id) {
            return None;
        }
        if let Some(current) = self.current {
            if doc_id >= current.doc_base && doc_id < current.next_doc_id {
                return current
                    .documents
                    .get((doc_id - current.doc_base) as usize)
                    .and_then(Option::as_ref)
                    .cloned();
            }
        }
        if let Some(layer) = self.layer_for_doc_id(doc_id) {
            return layer.blob(doc_id).cloned();
        }
        if doc_id < self.dense.doc_count() {
            self.dense.blob(doc_id)
        } else {
            None
        }
    }

    /// Whether `doc_id` is a live document with a stored `_source`: the
    /// contract of `InMemoryIndex::is_live_document`, with zero I/O on a
    /// disk-backed dense base.
    pub fn is_live_document(&self, doc_id: u32) -> bool {
        if self.dead.contains(doc_id) {
            return false;
        }
        if let Some(current) = self.current {
            if doc_id >= current.doc_base && doc_id < current.next_doc_id {
                let idx = (doc_id - current.doc_base) as usize;
                let has_uid = current.reverse.get(idx).is_some_and(Option::is_some);
                let has_blob = current.documents.get(idx).is_some_and(Option::is_some);
                return has_uid && has_blob;
            }
        }
        if let Some(layer) = self.layer_for_doc_id(doc_id) {
            return layer.has_uid(doc_id) && layer.has_blob(doc_id);
        }
        doc_id < self.dense.doc_count() && self.dense.has_uid(doc_id) && self.dense.has_blob(doc_id)
    }

    /// Live doc ids in ascending order (`0..next_doc_id`, holes skipped) —
    /// the insertion-order contract of `InMemoryIndex::live_doc_ids`.
    pub fn live_doc_ids(&self, next_doc_id: u32) -> impl Iterator<Item = u32> + '_ {
        (0..next_doc_id).filter(move |&doc_id| self.is_live_document(doc_id))
    }

    /// The live count: `dense_live` plus every layer's delta (`+1` per fresh
    /// insert, `-1` per delete of a live document, `0` per overwrite).
    pub fn live_count(&self, dense_live: u64) -> u64 {
        let layer_delta: i64 = self
            .layers
            .iter()
            .map(|layer| layer.live_delta)
            .sum::<i64>()
            + self.current.map_or(0, |current| current.live_delta);
        (dense_live as i64 + layer_delta).max(0) as u64
    }
}

/// One immutable forward-FST tier covering a contiguous doc-id span
/// `[doc_base, doc_end)` (M4b layered forward FST, `.design-review.md` §5).
///
/// Built strictly from the folded `IdLayer`s in `O(folded log folded)`
/// without rebuilding older tiers. Lookups scan tiers newest-first.
#[derive(Debug)]
pub struct ForwardFstTier {
    pub doc_base: u32,
    pub doc_end: u32,
    map: Option<Map<Vec<u8>>>,
}

impl ForwardFstTier {
    /// Look up `uid` in this tier's immutable FST.
    pub fn get(&self, uid: &str) -> Option<u32> {
        self.map
            .as_ref()?
            .get(uid.as_bytes())
            .map(|value| value as u32)
    }

    /// Raw FST map, if this tier has any surviving entries.
    pub fn map(&self) -> Option<&Map<Vec<u8>>> {
        self.map.as_ref()
    }
}

/// Result of folding a prefix of frozen [`IdLayer`]s into one
/// [`ForwardFstTier`] and one [`IdChunk`].
///
/// Even when the folded prefix is deletes-only (`doc_base == doc_end`, so
/// `tier` and `chunk` are `None`), `live_delta` still carries the negative
/// live-count adjustment to fold into `dense_live`.
#[derive(Debug)]
pub struct FoldedTier {
    pub tier: Option<Arc<ForwardFstTier>>,
    pub chunk: Option<Arc<IdChunk>>,
    pub live_delta: i64,
}

/// Fold a contiguous prefix of frozen layers (oldest-first) into one
/// immutable [`ForwardFstTier`] and one [`IdChunk`] in
/// `O(folded_docs log folded_docs)` — never touching older tiers or chunks.
///
/// Any doc id marked in `dead` (or tombstoned by a later layer inside
/// `layers`) becomes a hole (`slot == 0`, empty reverse span) and is omitted
/// from the new forward FST.
pub fn fold_layers_into_tier(layers: &[Arc<IdLayer>], dead: &DeadBits) -> FoldedTier {
    if layers.is_empty() {
        return FoldedTier {
            tier: None,
            chunk: None,
            live_delta: 0,
        };
    }
    let doc_base = layers.first().expect("non-empty").doc_base;
    let doc_end = layers.last().expect("non-empty").doc_end;
    let live_delta: i64 = layers.iter().map(|l| l.live_delta).sum();
    if doc_end <= doc_base {
        return FoldedTier {
            tier: None,
            chunk: None,
            live_delta,
        };
    }

    // Also include any tombstones inside `layers` targeting `[doc_base, doc_end)`
    // in case a caller folds layers before installing their tombstones into `dead`.
    let mut local_dead = DeadBits::new();
    for layer in layers {
        for &t in &layer.tombstones {
            if t >= doc_base && t < doc_end && !dead.contains(t) {
                local_dead.insert(t);
            }
        }
    }

    let span = (doc_end - doc_base) as usize;
    let mut documents: Vec<u64> = Vec::with_capacity(span);
    let mut reverse_uids: Vec<u8> = Vec::new();
    let mut reverse_offsets: Vec<u32> = Vec::with_capacity(span + 1);
    reverse_offsets.push(0);
    let mut forward_entries: Vec<(Arc<str>, u32)> = Vec::new();

    let mut layer_idx = 0usize;
    for doc_id in doc_base..doc_end {
        while layer_idx < layers.len() && layers[layer_idx].doc_end <= doc_id {
            layer_idx += 1;
        }
        let is_dead = dead.contains(doc_id) || local_dead.contains(doc_id);
        let layer = layers.get(layer_idx);
        if !is_dead {
            if let Some(layer) = layer.filter(|l| l.covers(doc_id)) {
                if let (Some(uid), Some(blob)) = (layer.uid(doc_id), layer.blob(doc_id)) {
                    documents.push(pack_source_blob(blob));
                    reverse_uids.extend_from_slice(uid.as_bytes());
                    reverse_offsets.push(reverse_uids.len() as u32);
                    forward_entries.push((Arc::clone(uid), doc_id));
                    continue;
                }
            }
        }
        documents.push(0);
        reverse_offsets.push(reverse_uids.len() as u32);
    }

    forward_entries.sort_unstable_by(|a, b| a.0.as_bytes().cmp(b.0.as_bytes()));
    debug_assert!(
        forward_entries
            .windows(2)
            .all(|pair| pair[0].0.as_bytes() < pair[1].0.as_bytes()),
        "folded tier must have unique uids after filtering intra-range tombstones"
    );

    let map = if forward_entries.is_empty() {
        None
    } else {
        let mut builder = MapBuilder::memory();
        for (uid, doc_id) in &forward_entries {
            builder
                .insert(uid.as_bytes(), u64::from(*doc_id))
                .expect("sorted unique uids insert cleanly into fst::MapBuilder");
        }
        let bytes = builder
            .into_inner()
            .expect("fst::MapBuilder memory writer never fails");
        Some(Map::new(bytes).expect("valid fst::Map bytes"))
    };

    FoldedTier {
        tier: Some(Arc::new(ForwardFstTier {
            doc_base,
            doc_end,
            map,
        })),
        chunk: Some(Arc::new(IdChunk {
            start: doc_base,
            reverse_uids,
            reverse_offsets,
            documents,
        })),
        live_delta,
    }
}

/// Streaming K-way compaction of an adjacent run of [`ForwardFstTier`]s
/// (oldest-first) into one tier (M4b background tier compaction).
///
/// For each key present in one or more tiers, keeps the entry from the
/// **newest** tier (highest index) and drops it if `is_live(doc_id)` is
/// `false` (i.e. dead in `dead` or zeroed at a prior commit). Any delete
/// arriving concurrently after the snapshot is taken stays masked by `dead`
/// at lookup time (carry-over delete safety).
pub fn compact_forward_tiers(
    tiers: &[Arc<ForwardFstTier>],
    is_live: impl Fn(u32) -> bool,
) -> Arc<ForwardFstTier> {
    assert!(!tiers.is_empty(), "compact_forward_tiers requires ≥ 1 tier");
    let doc_base = tiers.first().expect("non-empty").doc_base;
    let doc_end = tiers.last().expect("non-empty").doc_end;

    let maps: Vec<&Map<Vec<u8>>> = tiers.iter().filter_map(|t| t.map.as_ref()).collect();
    if maps.is_empty() {
        return Arc::new(ForwardFstTier {
            doc_base,
            doc_end,
            map: None,
        });
    }

    let mut op = OpBuilder::new();
    for map in &maps {
        op = op.add(map.stream());
    }
    let mut union = op.union();
    let mut builder = MapBuilder::memory();
    let mut emitted = false;
    while let Some((key, indexed_values)) = union.next() {
        let newest = indexed_values
            .iter()
            .max_by_key(|iv| iv.index)
            .expect("union yields at least one value");
        let doc_id = newest.value as u32;
        if is_live(doc_id) {
            builder
                .insert(key, u64::from(doc_id))
                .expect("union stream yields strictly ascending keys");
            emitted = true;
        }
    }

    let map = if emitted {
        let bytes = builder
            .into_inner()
            .expect("fst::MapBuilder memory writer never fails");
        Some(Map::new(bytes).expect("valid compacted fst::Map bytes"))
    } else {
        None
    };

    Arc::new(ForwardFstTier {
        doc_base,
        doc_end,
        map,
    })
}

/// M4b dense id-map backend: a stack of immutable [`ForwardFstTier`]s
/// (oldest-first) paired with reverse + `_source` [`IdChunk`]s.
///
/// Implements [`DenseForward`] so [`LayeredIdMap`] works identically over
/// either monolithic [`DenseIdMaps`] (M2) or tiered [`LayeredDenseIdMaps`]
/// (M4b).
#[derive(Debug, Default, Clone)]
pub struct LayeredDenseIdMaps {
    tiers: Vec<Arc<ForwardFstTier>>,
    chunks: Vec<Arc<IdChunk>>,
}

impl LayeredDenseIdMaps {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn tier_count(&self) -> usize {
        self.tiers.len()
    }

    pub fn tiers(&self) -> &[Arc<ForwardFstTier>] {
        &self.tiers
    }

    pub fn chunks(&self) -> &[Arc<IdChunk>] {
        &self.chunks
    }

    /// Install a newly folded [`FoldedTier`] (appended in ascending doc-id
    /// order).
    pub fn install_folded(&mut self, folded: FoldedTier) {
        if let Some(tier) = folded.tier {
            debug_assert!(
                self.tiers
                    .last()
                    .is_none_or(|prev| prev.doc_end == tier.doc_base),
                "folded tiers must tile ascending doc-id ranges"
            );
            self.tiers.push(tier);
        }
        if let Some(chunk) = folded.chunk {
            debug_assert!(
                self.chunks
                    .last()
                    .is_none_or(|prev| { prev.start + prev.documents.len() as u32 == chunk.start }),
                "folded chunks must tile ascending doc-id ranges"
            );
            self.chunks.push(chunk);
        }
    }

    /// Replace an adjacent run of tiers `start..end` with their compacted
    /// [`ForwardFstTier`].
    pub fn replace_tiers(&mut self, start: usize, end: usize, compacted: Arc<ForwardFstTier>) {
        debug_assert!(start < end && end <= self.tiers.len());
        debug_assert_eq!(self.tiers[start].doc_base, compacted.doc_base);
        debug_assert_eq!(self.tiers[end - 1].doc_end, compacted.doc_end);
        self.tiers.splice(start..end, std::iter::once(compacted));
    }

    /// Zero the packed `_source` slot for every dead doc id in `dead`,
    /// cloning only the specific [`IdChunk`]s shared with a pinned scroll
    /// reader (`Arc::make_mut` COW, `.design-review.md` §4 amendment 5).
    ///
    /// Call at commit ONLY after every [`IdLayer`] has been folded into
    /// `self` so that clearing `dead` afterwards cannot resurrect an entry
    /// sitting in an unfolded immutable layer.
    pub fn zero_dead_slots(&mut self, dead: &DeadBits) {
        if dead.is_empty() || self.chunks.is_empty() {
            return;
        }
        let mut ci = 0usize;
        let doc_count = self.doc_count();
        for doc_id in dead.iter() {
            if doc_id >= doc_count {
                break;
            }
            while ci + 1 < self.chunks.len() && self.chunks[ci + 1].start <= doc_id {
                ci += 1;
            }
            let local = (doc_id - self.chunks[ci].start) as usize;
            if self.chunks[ci].documents.get(local).copied().unwrap_or(0) != 0 {
                let chunk = Arc::make_mut(&mut self.chunks[ci]);
                chunk.documents[local] = 0;
            }
        }
    }

    fn locate_chunk(&self, doc_id: u32) -> Option<(&IdChunk, usize)> {
        if self.chunks.is_empty() {
            return None;
        }
        let idx = self
            .chunks
            .partition_point(|chunk| chunk.start <= doc_id)
            .checked_sub(1)?;
        let chunk = &self.chunks[idx];
        let local = (doc_id - chunk.start) as usize;
        if local < chunk.documents.len() {
            Some((chunk, local))
        } else {
            None
        }
    }
}

impl DenseForward for LayeredDenseIdMaps {
    fn forward_get(&self, uid: &str) -> Option<u32> {
        // Newest-first across immutable FST tiers. Stop at the FIRST tier
        // containing `uid`: if its slot was already zeroed at a prior commit
        // (after which `dead` was cleared), any older tier's entry for `uid`
        // is strictly older and also dead, so return `None` immediately.
        for tier in self.tiers.iter().rev() {
            if let Some(doc_id) = tier.get(uid) {
                return if self.has_blob(doc_id) {
                    Some(doc_id)
                } else {
                    None
                };
            }
        }
        None
    }

    fn uid(&self, doc_id: u32) -> Option<Cow<'_, str>> {
        let (chunk, idx) = self.locate_chunk(doc_id)?;
        // Require a non-zeroed packed slot (same guard as `DenseIdMaps::uid`).
        unpack_document_slot(*chunk.documents.get(idx)?)?;
        let start = *chunk.reverse_offsets.get(idx)?;
        let end = *chunk.reverse_offsets.get(idx + 1)?;
        if start == end {
            return None;
        }
        std::str::from_utf8(&chunk.reverse_uids[start as usize..end as usize])
            .ok()
            .map(Cow::Borrowed)
    }

    fn blob(&self, doc_id: u32) -> Option<SourceBlob> {
        let (chunk, idx) = self.locate_chunk(doc_id)?;
        let (offset, length, codec) = unpack_document_slot(*chunk.documents.get(idx)?)?;
        Some(SourceBlob::OnDisk {
            offset,
            length,
            codec,
        })
    }

    fn has_uid(&self, doc_id: u32) -> bool {
        self.uid(doc_id).is_some()
    }

    fn has_blob(&self, doc_id: u32) -> bool {
        let Some((chunk, idx)) = self.locate_chunk(doc_id) else {
            return false;
        };
        chunk
            .documents
            .get(idx)
            .is_some_and(|&slot| unpack_document_slot(slot).is_some())
    }

    fn doc_count(&self) -> u32 {
        self.chunks
            .last()
            .map_or(0, |chunk| chunk.start + chunk.documents.len() as u32)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::state::write_history::DELETE_RETENTION_MS;
    use crate::state::{InMemoryIndex, IndexMapping};

    fn blob_key(blob: &Option<SourceBlob>) -> Option<(u64, u32, u8)> {
        blob.as_ref().map(|b| match b {
            SourceBlob::OnDisk {
                offset,
                length,
                codec,
            } => (*offset, *length, *codec),
            SourceBlob::Compressed(bytes) => (0, bytes.len() as u32, u8::MAX),
        })
    }

    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
    }

    fn assert_full_equivalence<D: DenseForward>(
        overlay: &InMemoryIndex,
        oracle: &InMemoryIndex,
        layered: &LayeredIdMap<'_, D>,
        dense_live: u64,
        key_space: usize,
        context: &str,
    ) {
        let next_doc_id = overlay.next_doc_id;
        assert_eq!(oracle.next_doc_id, next_doc_id, "{context}: next_doc_id");
        assert_eq!(
            layered.live_count(dense_live),
            u64::from(overlay.live_count),
            "{context}: live_count vs overlay"
        );
        assert_eq!(
            overlay.live_count, oracle.live_count,
            "{context}: live_count vs oracle"
        );

        // Check every known key plus an always-missing sentinel key.
        for k in 0..=key_space {
            let id = if k == key_space {
                "never_written".to_string()
            } else {
                format!("k{k}")
            };
            let r_overlay = overlay.resolve_uid(&id);
            let r_oracle = oracle.resolve_uid(&id);
            let r_layered = layered.resolve_uid(&id);
            assert_eq!(
                r_layered, r_overlay,
                "{context}: resolve_uid({id}) layered vs overlay"
            );
            assert_eq!(
                r_layered, r_oracle,
                "{context}: resolve_uid({id}) layered vs oracle"
            );
        }

        // Check every doc_id in 0..=next_doc_id (including out-of-bounds).
        for doc_id in 0..=next_doc_id {
            let u_overlay = overlay.realtime_uid_for_doc_id(doc_id);
            let u_oracle = oracle.realtime_uid_for_doc_id(doc_id);
            let u_layered = layered.uid_for_doc_id(doc_id);
            assert_eq!(
                u_layered.as_deref(),
                u_overlay.as_deref(),
                "{context}: uid_for_doc_id({doc_id}) layered vs overlay"
            );
            assert_eq!(
                u_layered.as_deref(),
                u_oracle.as_deref(),
                "{context}: uid_for_doc_id({doc_id}) layered vs oracle"
            );

            let b_overlay = overlay.realtime_blob_for_doc_id(doc_id);
            let b_oracle = oracle.realtime_blob_for_doc_id(doc_id);
            let b_layered = layered.blob_for_doc_id(doc_id);
            assert_eq!(
                blob_key(&b_layered),
                blob_key(&b_overlay),
                "{context}: blob_for_doc_id({doc_id}) layered vs overlay"
            );
            assert_eq!(
                b_layered.is_some(),
                b_oracle.is_some(),
                "{context}: blob_for_doc_id({doc_id}).is_some() layered vs oracle"
            );

            assert_eq!(
                layered.is_live_document(doc_id),
                overlay.realtime_is_live_document(doc_id),
                "{context}: is_live_document({doc_id}) layered vs overlay"
            );
            assert_eq!(
                layered.is_live_document(doc_id),
                oracle.realtime_is_live_document(doc_id),
                "{context}: is_live_document({doc_id}) layered vs oracle"
            );
        }

        let live_layered: Vec<u32> = layered.live_doc_ids(next_doc_id).collect();
        let live_overlay: Vec<u32> = overlay.realtime_live_doc_ids();
        let live_oracle: Vec<u32> = oracle.realtime_live_doc_ids();
        assert_eq!(
            live_layered, live_overlay,
            "{context}: live_doc_ids layered vs overlay"
        );
        assert_eq!(
            live_layered, live_oracle,
            "{context}: live_doc_ids layered vs oracle"
        );
        assert_eq!(
            live_layered.len() as u64,
            layered.live_count(dense_live),
            "{context}: live_doc_ids.len() must equal live_count"
        );
    }

    /// T-lvm (M1, `.design-review.md` §5 / `.design-fable.md` §6.1):
    /// Layered id map (`IdLayer` + `LayeredIdMap` + `DeadBits` + M4b
    /// `LayeredDenseIdMaps`) must match both the current overlays
    /// (`InMemoryIndex::densify`) and the `densify_full` oracle across random
    /// write / freeze / partial-fold / tier-compaction (with carry-over
    /// deletes) / COW-slot-zeroing-at-commit sequences.
    #[test]
    fn t_lvm_layered_matches_overlays_and_densify_full_oracle() {
        let mut rng = Rng(0x1D_1A7E_0001_5EED);
        let key_space = 64usize;

        let mut overlay = InMemoryIndex::new(IndexMapping::default(), json!({}));
        let mut oracle = InMemoryIndex::new(IndexMapping::default(), json!({}));

        let mut dense = LayeredDenseIdMaps::new();
        let mut layers: Vec<Arc<IdLayer>> = Vec::new();
        let mut dead = DeadBits::new();
        let mut dense_live: u64 = 0;
        let mut gen_ordinal: u64 = 0;
        let mut current = IdLayerBuilder::new(gen_ordinal, 0);
        let mut version_counter: u64 = 1;

        for step in 0..3_500usize {
            let id = format!("k{}", rng.below(key_space as u64));
            let op = rng.below(100);

            // Real-time `resolve_uid` must agree on every step, even before freeze.
            let (e_overlay, e_oracle, e_layered) = {
                let view = LayeredIdMap {
                    dense: &dense,
                    layers: &layers,
                    current: Some(&current),
                    dead: &dead,
                };
                (
                    overlay.resolve_uid(&id),
                    oracle.resolve_uid(&id),
                    view.resolve_uid(&id),
                )
            };
            assert_eq!(
                e_layered, e_overlay,
                "step {step}: pre-op resolve vs overlay"
            );
            assert_eq!(e_layered, e_oracle, "step {step}: pre-op resolve vs oracle");

            if op < 65 {
                let doc = json!({ "step": step as u64, "k": id });
                let (doc_id, _) = overlay.upsert_document_deferred(&id, &doc, e_overlay);
                let (oracle_doc_id, _) = oracle.upsert_document_deferred(&id, &doc, e_oracle);
                assert_eq!(doc_id, oracle_doc_id);
                let blob = overlay
                    .realtime_blob_for_doc_id(doc_id)
                    .expect("just-inserted blob exists");
                let minted = current.record_upsert(&id, blob, e_layered);
                assert_eq!(minted, doc_id, "step {step}: minted doc_id mismatch");
            } else {
                if let Some(d) = e_overlay {
                    overlay.delete_document_deferred(&id, d);
                }
                if let Some(d) = e_oracle {
                    oracle.delete_document_deferred(&id, d);
                }
                version_counter += 1;
                current.record_delete(
                    &id,
                    e_layered,
                    version_counter,
                    1_000_000 + step as u64 + DELETE_RETENTION_MS,
                );
            }

            // Freeze / publish boundary (including occasional empty/deletes-only cuts).
            let do_freeze = rng.below(11) == 0;
            if !do_freeze {
                continue;
            }
            let frozen = Arc::new(current.freeze());
            dead.extend_from_slice(&frozen.tombstones);
            let next_doc_id = frozen.doc_end;
            layers.push(frozen);
            gen_ordinal += 1;
            current = IdLayerBuilder::new(gen_ordinal, next_doc_id);

            // Compare all three at every freeze/publish point.
            {
                let view = LayeredIdMap {
                    dense: &dense,
                    layers: &layers,
                    current: Some(&current),
                    dead: &dead,
                };
                assert_full_equivalence(
                    &overlay,
                    &oracle,
                    &view,
                    dense_live,
                    key_space,
                    &format!("step {step} after freeze"),
                );
            }

            // Occasionally trigger a partial fold of oldest `1..=layers.len()` layers
            // into a new M4b ForwardFstTier + IdChunk (leaving newer layers unfolded).
            if !layers.is_empty() && rng.below(3) == 0 {
                let fold_count = 1 + (rng.below(layers.len() as u64) as usize);
                let folded = fold_layers_into_tier(&layers[..fold_count], &dead);
                dense_live = (dense_live as i64 + folded.live_delta) as u64;
                dense.install_folded(folded);
                layers.drain(..fold_count);

                // Also densify overlay & oracle periodically.
                // Lot M2: both sides now publish + fold through the same
                // layered machinery (the library side above remains the
                // independent model compared against them).
                overlay
                    .finalize_terms_for_refresh()
                    .expect("overlay finalize");
                if !oracle.generation_is_empty() || !oracle.published_layers.is_empty() {
                    oracle
                        .finalize_terms_for_refresh()
                        .expect("oracle finalize");
                }

                let view = LayeredIdMap {
                    dense: &dense,
                    layers: &layers,
                    current: Some(&current),
                    dead: &dead,
                };
                assert_full_equivalence(
                    &overlay,
                    &oracle,
                    &view,
                    dense_live,
                    key_space,
                    &format!("step {step} after partial fold ({fold_count})"),
                );
            }

            // Occasionally compact an adjacent run of tiers with an interleaved
            // carry-over delete arriving between compaction snapshot and install!
            if dense.tier_count() >= 2 && rng.below(4) == 0 {
                let tlen = dense.tier_count();
                let start = rng.below((tlen - 1) as u64) as usize;
                let end = start + 2 + rng.below((tlen - start - 1) as u64) as usize;
                let snap_tiers = dense.tiers()[start..end].to_vec();
                let snap_dead = dead.clone();
                let dense_snap = dense.clone();
                let compacted = compact_forward_tiers(&snap_tiers, |doc_id| {
                    !snap_dead.contains(doc_id) && dense_snap.has_blob(doc_id)
                });

                // Interleave a carry-over delete targeting a doc inside `snap_tiers`
                // BEFORE installing the compacted tier (T-pause carry-over check).
                let co_id = format!("k{}", rng.below(key_space as u64));
                let co_existing = {
                    let view = LayeredIdMap {
                        dense: &dense,
                        layers: &layers,
                        current: Some(&current),
                        dead: &dead,
                    };
                    view.resolve_uid(&co_id)
                };
                if let Some(d) = co_existing {
                    overlay.delete_document_deferred(&co_id, d);
                    oracle.delete_document_deferred(&co_id, d);
                    version_counter += 1;
                    current.record_delete(
                        &co_id,
                        Some(d),
                        version_counter,
                        2_000_000 + step as u64,
                    );
                    let co_frozen = Arc::new(current.freeze());
                    dead.extend_from_slice(&co_frozen.tombstones);
                    let next_id = co_frozen.doc_end;
                    layers.push(co_frozen);
                    gen_ordinal += 1;
                    current = IdLayerBuilder::new(gen_ordinal, next_id);
                }

                // Install the compacted tier built from the PRE-delete snapshot.
                dense.replace_tiers(start, end, compacted);

                let view = LayeredIdMap {
                    dense: &dense,
                    layers: &layers,
                    current: Some(&current),
                    dead: &dead,
                };
                assert_full_equivalence(
                    &overlay,
                    &oracle,
                    &view,
                    dense_live,
                    key_space,
                    &format!("step {step} after tier compaction + carry-over delete"),
                );
            }

            // Periodically simulate a commit: fold all remaining layers, pin a
            // scroll snapshot of chunks, zero dead slots with COW, clear `dead`,
            // verify the pinned scroll chunks were NOT mutated, and verify 0
            // resurrections even with `dead.is_empty()`!
            if rng.below(15) == 0 {
                if !layers.is_empty() {
                    let folded = fold_layers_into_tier(&layers, &dead);
                    dense_live = (dense_live as i64 + folded.live_delta) as u64;
                    dense.install_folded(folded);
                    layers.clear();
                }

                // Pin every chunk like a live scroll reader and snapshot its slots.
                let scroll_chunks: Vec<Arc<IdChunk>> = dense.chunks().to_vec();
                let scroll_slots_before: Vec<Vec<u64>> =
                    scroll_chunks.iter().map(|c| c.documents.clone()).collect();

                dense.zero_dead_slots(&dead);
                dead.clear();
                assert!(dead.is_empty());

                // Amendment 5: COW chunk zeroing must never mutate a scroll-pinned chunk.
                for (chunk, before) in scroll_chunks.iter().zip(&scroll_slots_before) {
                    assert_eq!(
                        chunk.documents, *before,
                        "step {step}: zero_dead_slots mutated a scroll-pinned IdChunk!"
                    );
                }

                let view = LayeredIdMap {
                    dense: &dense,
                    layers: &layers,
                    current: Some(&current),
                    dead: &dead,
                };
                assert_full_equivalence(
                    &overlay,
                    &oracle,
                    &view,
                    dense_live,
                    key_space,
                    &format!("step {step} after commit zero_dead_slots + dead.clear()"),
                );
            }
        }

        // Final drain + equivalence check.
        let frozen = Arc::new(current.freeze());
        dead.extend_from_slice(&frozen.tombstones);
        layers.push(frozen);
        let view = LayeredIdMap {
            dense: &dense,
            layers: &layers,
            current: None,
            dead: &dead,
        };
        assert_full_equivalence(
            &overlay,
            &oracle,
            &view,
            dense_live,
            key_space,
            "final published state",
        );
    }

    /// Verify [`LayeredIdMap`] works identically over the existing monolithic
    /// [`DenseIdMaps`] via [`DenseForward`] (the M2 seam before M4b).
    #[test]
    fn t_lvm_dense_id_maps_backend_matches_overlays() {
        let mut rng = Rng(0xD3A5_E000_0042);
        let key_space = 32usize;

        let mut base_idx = InMemoryIndex::new(IndexMapping::default(), json!({}));
        let mut live_idx = InMemoryIndex::new(IndexMapping::default(), json!({}));

        // Seed a dense base of 60 docs with overwrites and deletes, then densify.
        for step in 0..100usize {
            let id = format!("s{}", rng.below(key_space as u64));
            let doc = json!({ "v": step as u64 });
            let e1 = base_idx.resolve_uid(&id);
            let e2 = live_idx.resolve_uid(&id);
            assert_eq!(e1, e2);
            if rng.below(100) < 70 {
                base_idx.upsert_document_deferred(&id, &doc, e1);
                live_idx.upsert_document_deferred(&id, &doc, e2);
            } else if let Some(d) = e1 {
                base_idx.delete_document_deferred(&id, d);
                live_idx.delete_document_deferred(&id, d);
            }
        }
        base_idx.finalize_terms_for_refresh().expect("seed densify");
        live_idx
            .finalize_terms_for_refresh()
            .expect("live seed densify");
        let dense_live = u64::from(base_idx.live_count);
        let dense_base = Arc::clone(&base_idx.dense);

        // Now apply 400 more ops across frozen layers + current builder on top
        // of the immutable `DenseIdMaps` snapshot, comparing against `live_idx`.
        let mut layers: Vec<Arc<IdLayer>> = Vec::new();
        let mut dead = DeadBits::new();
        let mut gen = 1u64;
        let mut current = IdLayerBuilder::new(gen, base_idx.next_doc_id);

        for step in 0..400usize {
            let id = format!("s{}", rng.below(key_space as u64));
            let e_live = live_idx.resolve_uid(&id);
            let e_layered = {
                let view = LayeredIdMap {
                    dense: dense_base.as_ref(),
                    layers: &layers,
                    current: Some(&current),
                    dead: &dead,
                };
                view.resolve_uid(&id)
            };
            assert_eq!(e_layered, e_live, "step {step} resolve mismatch");

            if rng.below(100) < 65 {
                let doc = json!({ "v": 1000 + step as u64 });
                let (doc_id, _) = live_idx.upsert_document_deferred(&id, &doc, e_live);
                let blob = live_idx.realtime_blob_for_doc_id(doc_id).expect("blob");
                assert_eq!(current.record_upsert(&id, blob, e_layered), doc_id);
            } else {
                if let Some(d) = e_live {
                    live_idx.delete_document_deferred(&id, d);
                }
                current.record_delete(&id, e_layered, step as u64 + 1, 9_999_999);
            }

            if step % 25 == 0 {
                let frozen = Arc::new(current.freeze());
                dead.extend_from_slice(&frozen.tombstones);
                let next = frozen.doc_end;
                layers.push(frozen);
                gen += 1;
                current = IdLayerBuilder::new(gen, next);

                let view = LayeredIdMap {
                    dense: dense_base.as_ref(),
                    layers: &layers,
                    current: Some(&current),
                    dead: &dead,
                };
                assert_full_equivalence(
                    &live_idx,
                    &live_idx,
                    &view,
                    dense_live,
                    key_space,
                    &format!("DenseIdMaps backend step {step}"),
                );
            }
        }
    }

    /// Targeted edge cases: empty / deletes-only layers at the start, middle,
    /// and end of the layer stack (binary search by `doc_end`), `DeadBits`
    /// idempotency, and out-of-range queries.
    #[test]
    fn t_lvm_deletes_only_layers_and_binary_search_edges() {
        let dense = LayeredDenseIdMaps::new();
        let mut dead = DeadBits::new();

        // Layer 0: deletes-only at doc_base 0 (missing key).
        let mut b0 = IdLayerBuilder::new(0, 0);
        b0.record_delete("missing", None, 1, 100_000);
        let l0 = Arc::new(b0.freeze());
        assert_eq!(l0.doc_base, 0);
        assert_eq!(l0.doc_end, 0);

        // Layer 1: inserts doc 0 ("a") and doc 1 ("b").
        let blob_a = SourceBlob::OnDisk {
            offset: 10,
            length: 5,
            codec: 0,
        };
        let blob_b = SourceBlob::OnDisk {
            offset: 20,
            length: 7,
            codec: 0,
        };
        let mut b1 = IdLayerBuilder::new(1, 0);
        assert_eq!(b1.record_upsert("a", blob_a.clone(), None), 0);
        assert_eq!(b1.record_upsert("b", blob_b.clone(), None), 1);
        let l1 = Arc::new(b1.freeze());

        // Layer 2: deletes-only in the middle (kills "a" = doc 0).
        let mut b2 = IdLayerBuilder::new(2, 2);
        b2.record_delete("a", Some(0), 2, 200_000);
        let l2 = Arc::new(b2.freeze());
        assert_eq!(l2.doc_base, 2);
        assert_eq!(l2.doc_end, 2);

        // Layer 3: inserts doc 2 ("c").
        let blob_c = SourceBlob::OnDisk {
            offset: 30,
            length: 9,
            codec: 0,
        };
        let mut b3 = IdLayerBuilder::new(3, 2);
        assert_eq!(b3.record_upsert("c", blob_c.clone(), None), 2);
        let l3 = Arc::new(b3.freeze());

        // Layer 4: empty layer at the end.
        let l4 = Arc::new(IdLayerBuilder::new(4, 3).freeze());

        dead.extend_from_slice(&l2.tombstones);
        dead.insert(0); // idempotent duplicate insert
        assert_eq!(dead.count(), 1);
        assert_eq!(dead.iter().collect::<Vec<_>>(), vec![0]);

        let layers = vec![l0, l1, l2, l3, l4];
        let view = LayeredIdMap {
            dense: &dense,
            layers: &layers,
            current: None,
            dead: &dead,
        };

        assert_eq!(view.resolve_uid("a"), None);
        assert_eq!(view.resolve_uid("b"), Some(1));
        assert_eq!(view.resolve_uid("c"), Some(2));
        assert_eq!(view.uid_for_doc_id(0), None);
        assert_eq!(view.uid_for_doc_id(1).as_deref(), Some("b"));
        assert_eq!(view.uid_for_doc_id(2).as_deref(), Some("c"));
        assert_eq!(view.uid_for_doc_id(3), None);
        assert_eq!(blob_key(&view.blob_for_doc_id(1)), blob_key(&Some(blob_b)));
        assert_eq!(blob_key(&view.blob_for_doc_id(2)), blob_key(&Some(blob_c)));
        assert_eq!(view.live_count(0), 2);
        assert_eq!(view.live_doc_ids(3).collect::<Vec<_>>(), vec![1, 2]);
    }
}
