//! M1 foundations for the concurrent-writer architecture (lot M1 of
//! `.design-review.md` §5, skeleton `.design-fable.md` §1.2/§1.7/§1.8): a pure
//! generation seal ([`seal_generation`]), per-batch eager column blocks
//! ([`ColumnBlock`]), writer-private slot builders ([`SlotBuilder`]), an
//! explicit published mode for tombstoning ([`TombstoneMode`]), and the
//! publish-time segment install ([`DocumentIndex::install_sealed_segment`]).
//!
//! Lot M2 routes every publish of the serial engine through this module;
//! M3 adds the concurrent writer slots on top of the same seal.
//!
//! Design contracts implemented here:
//!
//! - **S-eq** (`.design-fable.md` §1.7): for the same set of
//!   `(doc_id, AnalyzedDocument)` and the same doc-id range,
//!   `seal_generation` over P slot builders produces the segment the serial
//!   engine produces (`merge_analyzed` in doc-id order, then
//!   `materialize_active_segment_terms`). The production build sorts and
//!   dedups every posting list, so postings do not depend on which slot a
//!   document went to; per-batch [`ColumnBlock`]s are sorted by `doc_base`
//!   before concatenation so `SubfieldColumn` dictionary interning and eager
//!   columns are in exact ascending `doc_id` order too. The seal pins the
//!   disk flag and the P2 integrity budget explicitly (review amendment 6 /
//!   claim B-5).
//! - **Tiling**: a generation with a non-empty doc range always produces
//!   one segment, even when no document survives, so published segments
//!   keep tiling `[0, next_doc_id)`. A generation with an empty range
//!   produces none.
//! - **Published mode**: once generations are published, the published
//!   `DocumentIndex` is never dirty and holds no private active segment, so
//!   `tombstone_docs` must take the overlay branch for every segment. The
//!   mode is explicit instead of relying on `Arc` reference counts
//!   (`.design-fable.md` §1.8, `install_sealed_segment` note).

use std::collections::BTreeMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;

use rayon::prelude::*;

use super::batch::{index_build_pool, AnalyzedBatch, BatchTarget, NOT_INSERTED};
use super::integrity_budget::IntegrityShare;
use super::prefix_layers::{PrefixJoin, PrefixLayer};
use super::{
    AnalyzedDocument, DocumentIndex, DocumentIndexError, FieldLengthStats, LiveDocsBitset,
    PrefixMap, Segment, SubfieldColumn,
};
use crate::postings::PostingsBuilder;
use crate::roaring::RoaringDocSet;

/// Eager columns for one contiguous batch of documents
/// (`[doc_base, doc_base + doc_count)`), indexed locally by
/// `doc_id - doc_base` (`.design-fable.md` §1.2).
///
/// Keeping columns per batch avoids `P × generation_docs` sparse-vector
/// blowup across writer slots and lets `seal_generation` concatenate blocks
/// in ascending `doc_base` order so `SubfieldColumn` dictionary interning
/// matches the serial seal byte for byte.
#[derive(Debug, Default)]
pub struct ColumnBlock {
    doc_base: u32,
    doc_count: u32,
    field_stats: BTreeMap<String, FieldLengthStats>,
    subfield_values: BTreeMap<String, SubfieldColumn>,
    live_docs: LiveDocsBitset,
}

impl ColumnBlock {
    /// Start an empty column block covering `[doc_base, doc_base + doc_count)`.
    pub fn new(doc_base: u32, doc_count: u32) -> Self {
        Self {
            doc_base,
            doc_count,
            ..Self::default()
        }
    }

    /// First global doc id covered by this batch (inclusive).
    pub fn doc_base(&self) -> u32 {
        self.doc_base
    }

    /// Number of global doc ids covered by this batch.
    pub fn doc_count(&self) -> u32 {
        self.doc_count
    }

    /// Number of documents recorded into this block (feeds the seal-time
    /// accounting check in `.design-fable.md` §2.7).
    pub fn live_doc_count(&self) -> usize {
        self.live_docs.count()
    }

    /// Whether `doc_id` falls inside this block's range.
    fn covers(&self, doc_id: u32) -> bool {
        doc_id >= self.doc_base && doc_id - self.doc_base < self.doc_count
    }
}

/// One writer-private slot builder: the per-document state
/// `DocumentIndex::merge_analyzed` mutates, held privately by one writer
/// thread inside the current generation (`.design-fable.md` §1.2).
///
/// Postings and prefixes keep GLOBAL doc ids, like every segment; eager
/// columns live in per-batch [`ColumnBlock`]s indexed locally to each batch.
#[derive(Default)]
pub struct SlotBuilder {
    postings: PostingsBuilder,
    prefixes: PrefixMap,
    blocks: Vec<ColumnBlock>,
}

impl SlotBuilder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Whether a document of this slot holds an indexed value for `field`.
    pub fn field_has_values(&self, field: &str) -> bool {
        self.blocks
            .iter()
            .filter_map(|block| block.field_stats.get(field))
            .any(|stats| stats.doc_count > 0)
    }

    /// Heap byte estimate of the retained postings builder, for the
    /// generation's flush-budget accounting.
    pub fn memory_bytes(&self) -> u64 {
        self.postings.memory_bytes()
    }

    /// Sum of recorded live document counts across all blocks held by this
    /// slot (feeds the seal-time accounting check in `.design-fable.md` §2.7).
    pub fn block_live_count(&self) -> usize {
        self.blocks.iter().map(ColumnBlock::live_doc_count).sum()
    }

    /// Insert one sequenced batch covering `[doc_base, doc_base + doc_count)`.
    /// `docs` must contain surviving documents in ascending `doc_id` order
    /// within that range (intra-batch superseded documents may be omitted).
    ///
    /// A batch that starts exactly where the slot's last [`ColumnBlock`] ends
    /// extends that block, so a slot fed contiguous ranges keeps ONE block
    /// built by the same column writes as the serial seal. Any other batch
    /// opens its own block: the ids in between may still come from elsewhere,
    /// and blocks must not overlap. A caller that knows them to be dead passes
    /// a range that includes them.
    ///
    /// Each document is validated before its first mutation: a rejected
    /// document leaves no trace in the slot, every other document of the
    /// batch is inserted exactly once, and the rejected ids are returned. They
    /// cannot be inserted later: a block interns its values in doc-id order.
    pub fn insert_batch(
        &mut self,
        doc_base: u32,
        doc_count: u32,
        docs: Vec<(u32, AnalyzedDocument)>,
    ) -> std::result::Result<(), RejectedDocuments> {
        let (doc_ids, documents): (Vec<u32>, Vec<AnalyzedDocument>) = docs.into_iter().unzip();
        let mut batch = AnalyzedBatch::new((0..).zip(documents));
        self.insert_analyzed(doc_base, doc_count, &mut batch, &doc_ids)
    }

    /// [`Self::insert_batch`] for a batch already grouped by field. `doc_ids`
    /// gives the doc id of every position of the batch, or [`NOT_INSERTED`].
    /// The batch is left with what the slot did not keep, for the caller to
    /// drop wherever that costs least.
    pub fn insert_analyzed(
        &mut self,
        doc_base: u32,
        doc_count: u32,
        batch: &mut AnalyzedBatch,
        doc_ids: &[u32],
    ) -> std::result::Result<(), RejectedDocuments> {
        debug_assert!(batch
            .docs()
            .iter()
            .map(|&position| doc_ids[position as usize])
            .filter(|&doc_id| doc_id != NOT_INSERTED)
            .is_sorted_by(|left, right| left < right));
        let extends_last = self
            .blocks
            .last()
            .is_some_and(|last| last.doc_base.saturating_add(last.doc_count) == doc_base);
        let block_idx = if extends_last {
            let last = self.blocks.len() - 1;
            let block = &mut self.blocks[last];
            block.doc_count = doc_base + doc_count - block.doc_base;
            last
        } else {
            self.blocks.push(ColumnBlock::new(doc_base, doc_count));
            self.blocks.len() - 1
        };

        let block = &mut self.blocks[block_idx];
        for &position in batch.docs() {
            let doc_id = doc_ids[position as usize];
            if doc_id != NOT_INSERTED {
                assert!(block.covers(doc_id), "doc_id {doc_id} out of its batch");
                block.live_docs.insert(doc_id - block.doc_base);
            }
        }
        batch.insert_into(
            doc_ids,
            BatchTarget {
                postings: &mut self.postings,
                prefixes: &mut self.prefixes,
                field_stats: &mut block.field_stats,
                subfield_values: &mut block.subfield_values,
                block_base: block.doc_base,
            },
        );
        let rejected: Vec<_> = batch
            .take_rejected()
            .into_iter()
            .map(|(position, error)| (doc_ids[position as usize], error))
            .filter(|&(doc_id, _)| doc_id != NOT_INSERTED)
            .collect();
        if self.blocks[block_idx].live_doc_count() == 0 {
            self.blocks.remove(block_idx);
        }
        if rejected.is_empty() {
            Ok(())
        } else {
            Err(RejectedDocuments { rejected })
        }
    }

    /// Convenience wrapper for inserting a single document (a batch of 1).
    pub fn insert_one(
        &mut self,
        doc_id: u32,
        document: AnalyzedDocument,
    ) -> std::result::Result<(), RejectedDocuments> {
        self.insert_batch(doc_id, 1, vec![(doc_id, document)])
    }
}

/// Documents [`SlotBuilder::insert_batch`] refused, each with its reason.
/// None of them left anything in the slot; every other document of the batch
/// was inserted.
#[derive(Debug)]
pub struct RejectedDocuments {
    pub rejected: Vec<(u32, DocumentIndexError)>,
}

impl std::fmt::Display for RejectedDocuments {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} document(s) rejected", self.rejected.len())?;
        if let Some((doc_id, error)) = self.rejected.first() {
            write!(f, ", first doc_id {doc_id}: {error}")?;
        }
        Ok(())
    }
}

impl std::error::Error for RejectedDocuments {}

/// The seal inputs: the generation's slot builders, its doc-id range, the
/// tombstone targets that fall INSIDE the range, and the pinned build
/// parameters.
///
/// `disk_enabled` and `p2_integrity_max_bytes` are pinned by the caller so
/// the seal is byte-identical to the serial seal it replaces (S-eq): the
/// serial path resolves the disk flag per index and computes the P2 budget
/// by excluding the other segments, and a generation seal must reproduce
/// both decisions exactly (review claim B-5 / amendment 6).
pub struct FrozenGeneration {
    /// Slot builders holding the generation's documents, in any order.
    pub slots: Vec<SlotBuilder>,
    /// First global doc id of the generation (inclusive).
    pub doc_base: u32,
    /// One past the last global doc id of the generation (exclusive).
    pub doc_end: u32,
    /// Global doc ids inside `[doc_base, doc_end)` tombstoned by this
    /// generation (overwrites/deletes of documents minted by it). Their
    /// live bits are cleared in the sealed segment; their postings stay in
    /// the dictionary and are filtered by the bit, exactly like
    /// builder-resident documents today.
    pub intra_tombstones: Vec<u32>,
    /// Disk-backed postings/columns flag, pinned from the serial seal.
    pub disk_enabled: bool,
    /// P2 integrity budget, pinned from the serial seal.
    pub p2_integrity_max_bytes: u64,
}

/// One sealed generation: the contiguous segment plus the generation's
/// immutable prefix layer, ready for O(1) installation at publish.
pub struct SealedGeneration {
    pub(super) segment: Arc<Segment>,
    pub(super) prefix_layer: Arc<PrefixMap>,
    pub(super) doc_base: u32,
    pub(super) doc_end: u32,
}

impl SealedGeneration {
    /// First global doc id of the generation (inclusive).
    pub fn doc_base(&self) -> u32 {
        self.doc_base
    }

    /// One past the last global doc id of the generation (exclusive).
    pub fn doc_end(&self) -> u32 {
        self.doc_end
    }

    /// Total doc-id span covered by the sealed segment (`doc_end - doc_base`).
    pub fn doc_count(&self) -> u32 {
        self.doc_end - self.doc_base
    }

    /// Number of live documents in the sealed segment (after
    /// intra-generation tombstones and any intra-batch superseded holes).
    pub fn live_doc_count(&self) -> usize {
        self.segment.live_docs.count()
    }

    /// Whether the sealed segment has any dead or hole doc ids inside its
    /// span (`live_doc_count() < doc_count()`).
    pub fn has_dead_docs(&self) -> bool {
        self.segment.live_docs.count() < self.segment.doc_count as usize
    }
}

/// Seal one frozen generation into a single contiguous segment.
///
/// Pure function of the frozen inputs: no shared state is read or mutated,
/// so it can run on a background lane off the write path. Returns `None`
/// for an empty doc range (a deletes-only generation produces no segment);
/// a non-empty range always produces exactly one segment, even when every
/// document in it is tombstoned, so published segments keep tiling
/// `[0, next_doc_id)` and `merge_segments_run` keeps accepting adjacent
/// runs.
///
/// The seal performs:
/// 1. K-way union of the slots' postings per `(field, term)` followed by the
///    production `build_with_disk_flag_and_p2_integrity_limit` (which sorts
///    and dedups every posting list).
/// 2. Concatenation of all [`ColumnBlock`]s sorted in ascending `doc_base`
///    order into one segment's `field_stats`, `subfield_values`, and
///    `live_docs` (dead documents stay in the statistics, matching today's
///    BM25 parity rule in `.design-review.md` §3).
/// 3. Clearing live bits for `intra_tombstones` falling inside
///    `[doc_base, doc_end)` on the still-private segment.
/// 4. Union of the slots' prefix maps into one `Arc<PrefixMap>`.
pub fn seal_generation(frozen: FrozenGeneration) -> Option<SealedGeneration> {
    let doc_count = frozen.doc_end.checked_sub(frozen.doc_base)?;
    if doc_count == 0 {
        return None;
    }
    let FrozenGeneration {
        slots,
        doc_base,
        doc_end,
        intra_tombstones,
        disk_enabled,
        p2_integrity_max_bytes,
    } = frozen;

    let mut postings = Vec::with_capacity(slots.len());
    let mut prefixes = Vec::with_capacity(slots.len());
    let mut blocks = Vec::new();
    for slot in slots {
        postings.push(slot.postings);
        prefixes.push((0, slot.prefixes));
        blocks.extend(slot.blocks);
    }

    // Ascending `doc_base`, so that `SubfieldColumn` interning and dense
    // column writes follow exact ascending `doc_id` order (S-eq).
    blocks.sort_unstable_by_key(ColumnBlock::doc_base);
    let mut field_stats = Vec::with_capacity(blocks.len());
    let mut subfield_values = Vec::with_capacity(blocks.len());
    let mut live_docs = LiveDocsBitset::default();
    for block in blocks {
        let block_offset = block
            .doc_base
            .checked_sub(doc_base)
            .expect("ColumnBlock::doc_base must be >= generation doc_base");
        debug_assert!(
            block.doc_base.saturating_add(block.doc_count) <= doc_end,
            "ColumnBlock [{}..{}) exceeds generation doc_end {doc_end}",
            block.doc_base,
            block.doc_base.saturating_add(block.doc_count)
        );
        field_stats.push((block_offset, block.field_stats));
        subfield_values.push((block_offset, block.subfield_values));
        merge_live_docs(&mut live_docs, block.live_docs, block_offset);
    }

    // Nothing is shared between two fields, nor between a dictionary and a
    // column: a generation spread over many slots seals about as fast as one
    // that fills a single slot.
    let (terms, (prefix_layer, (field_stats, subfield_values))) = index_build_pool(|| {
        rayon::join(
            || PostingsBuilder::build_union(postings, disk_enabled, p2_integrity_max_bytes),
            || {
                rayon::join(
                    || {
                        union_by_key(prefixes, |target, other, _| {
                            merge_prefix_sets(target, &other)
                        })
                    },
                    || {
                        rayon::join(
                            || union_by_key(field_stats, merge_field_stats),
                            || union_by_key(subfield_values, merge_subfield_column),
                        )
                    },
                )
            },
        )
    });

    let mut segment = Segment {
        terms,
        field_stats,
        subfield_values,
        live_docs,
        unpurged_dead: 0,
        doc_base,
        doc_count,
        subfield_segment: None,
    };
    // Intra-generation tombstones clear live bits in the new, still private
    // segment; their postings stay in the dictionary and are filtered by
    // the bit, exactly like builder-resident documents today.
    for &global_id in &intra_tombstones {
        if global_id >= doc_base && global_id < doc_end {
            segment.remove_live_document(global_id - doc_base);
        }
    }
    segment.seal_subfield_columns(disk_enabled);

    Some(SealedGeneration {
        segment: Arc::new(segment),
        prefix_layer: Arc::new(prefix_layer),
        doc_base,
        doc_end,
    })
}

/// Union maps, in order, each at its own offset in the generation: the first
/// value of a key is kept as it is when it starts there, the others go through
/// `merge`. Keys are independent, hence merged in parallel.
fn union_by_key<V: Default + Send>(
    maps: Vec<(u32, BTreeMap<String, V>)>,
    merge: impl Fn(&mut V, V, u32) + Sync,
) -> BTreeMap<String, V> {
    let mut parts: BTreeMap<String, Vec<(u32, V)>> = BTreeMap::new();
    for (offset, map) in maps {
        for (key, value) in map {
            parts.entry(key).or_default().push((offset, value));
        }
    }
    let parts: Vec<_> = parts.into_iter().collect();
    let union = parts.into_par_iter().with_max_len(1).map(|(key, parts)| {
        let mut parts = parts.into_iter().peekable();
        let mut union = match parts.next_if(|(offset, _)| *offset == 0) {
            Some((_, first)) => first,
            None => V::default(),
        };
        for (offset, value) in parts {
            merge(&mut union, value, offset);
        }
        (key, union)
    });
    union.collect::<Vec<_>>().into_iter().collect()
}

/// Concatenate one block's `FieldLengthStats` into the generation's stats at
/// `block_offset = block.doc_base - gen.doc_base`.
fn merge_field_stats(entry: &mut FieldLengthStats, stats: FieldLengthStats, block_offset: u32) {
    let offset = block_offset as usize;
    entry.doc_count = entry.doc_count.saturating_add(stats.doc_count);
    entry.total_terms = entry.total_terms.saturating_add(stats.total_terms);
    if stats.min_doc_len > 0 && (entry.min_doc_len == 0 || stats.min_doc_len < entry.min_doc_len) {
        entry.min_doc_len = stats.min_doc_len;
    }
    for (local_idx, &byte) in stats.doc_len_dense.iter().enumerate() {
        if byte != 0 {
            let dst = offset + local_idx;
            if entry.doc_len_dense.len() <= dst {
                entry.doc_len_dense.resize(dst + 1, 0);
            }
            entry.doc_len_dense[dst] = byte;
        }
    }
}

/// Concatenate one block's sub-field column at
/// `block_offset = block.doc_base - gen.doc_base`.
///
/// The merge goes by DICTIONARY: every entry of the block's `dict` is
/// interned in order, then codes are written through the resulting remap.
/// Interning only code-referenced values would drop the entries a
/// multi-valued sub-field leaves behind (the serial seal interns every value
/// of the document, the last one wins the code) and permute the dictionary.
/// Blocks arrive in ascending `doc_base` order, so concatenating their
/// dictionaries yields the serial first-seen order.
fn merge_subfield_column(entry: &mut SubfieldColumn, column: SubfieldColumn, block_offset: u32) {
    let remap: Vec<u32> = column
        .dict
        .into_iter()
        .map(|value| entry.intern(value.into_string()))
        .collect();
    let offset = block_offset as usize;
    if entry.codes.len() < offset + column.codes.len() {
        entry
            .codes
            .resize(offset + column.codes.len(), SubfieldColumn::ABSENT);
    }
    for (local_id, &code) in column.codes.iter().enumerate() {
        if code != SubfieldColumn::ABSENT {
            entry.codes[offset + local_id] = remap[code as usize];
        }
    }
}

/// Union one block's live-docs bits into the generation's bitset at
/// `block_offset = block.doc_base - gen.doc_base`.
fn merge_live_docs(target: &mut LiveDocsBitset, other: LiveDocsBitset, block_offset: u32) {
    for (word_idx, &word) in other.bits.iter().enumerate() {
        let mut remaining = word;
        let base_bit = (word_idx * 64) as u32;
        while remaining != 0 {
            let tz = remaining.trailing_zeros();
            target.insert(block_offset + base_bit + tz);
            remaining &= remaining - 1;
        }
    }
}

type PrefixSets = BTreeMap<String, RoaringDocSet>;

/// Union the prefixes of one field, in time proportional to `other`.
fn merge_prefix_sets(target: &mut PrefixSets, other: &PrefixSets) {
    for (prefix, set) in other {
        let Some(target_set) = target.get_mut(prefix) else {
            target.insert(prefix.clone(), set.clone());
            continue;
        };
        for doc_id in set.iter() {
            target_set.insert(doc_id);
        }
    }
}

/// Union `other` into `target`, in time proportional to `other`.
pub(super) fn merge_prefixes(target: &mut PrefixMap, other: &PrefixMap) {
    for (field, prefixes) in other {
        merge_prefix_sets(target.entry(field.clone()).or_default(), prefixes);
    }
}

/// Which branch `tombstone_docs` must take for a target segment.
///
/// Today the branch is inferred from `Arc` reference counts (active-private
/// segment → clear `live_docs` in place; anything shared or persisted →
/// `pending_tombstones` overlay). Once generations are published, the
/// published `DocumentIndex` is never dirty and holds no private active
/// segment, so every published segment must take the overlay branch. The
/// design makes the mode explicit rather than relying on reference counts
/// (`.design-fable.md` §1.8); the inferred mode remains the default so
/// production behaviour is unchanged until a lot wires the explicit mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TombstoneMode {
    /// In place in the `live_docs` of the active segment when nobody else owns
    /// it (`Arc::get_mut`), otherwise in the `pending_tombstones` overlay.
    Inferred,
    /// Published index: every segment is sealed and possibly scroll-shared
    /// or persisted, so every target enters the `pending_tombstones`
    /// overlay; no segment is ever mutated in place.
    Published,
}

impl DocumentIndex {
    /// `tombstone_docs` with an explicit mode. `TombstoneMode::Inferred` is
    /// byte-identical to [`DocumentIndex::tombstone_docs`]; the `Published`
    /// mode forces the overlay branch for every segment. Not wired into any
    /// write path in M1.
    pub fn tombstone_docs_mode(&mut self, global_ids: &[u32], mode: TombstoneMode) {
        match mode {
            TombstoneMode::Inferred => self.tombstone_docs(global_ids),
            TombstoneMode::Published => self.tombstone_docs_published(global_ids),
        }
    }

    /// Published-mode tombstoning: every target enters the
    /// `pending_tombstones` overlay (the Lot B path); no segment's
    /// `live_docs` is mutated in place. Idempotent: a bit already present is
    /// left alone, and `tombstone_epoch` / `has_tombstones` move exactly
    /// like the inferred path's overlay branch.
    fn tombstone_docs_published(&mut self, global_ids: &[u32]) {
        if global_ids.is_empty() {
            return;
        }
        let mut pending_mut = false;
        let mut newly_dead = false;
        for &global_id in global_ids {
            let Some(seg_idx) = self
                .segments
                .partition_point(|segment| segment.doc_base <= global_id)
                .checked_sub(1)
            else {
                continue;
            };
            let local = global_id - self.segments[seg_idx].doc_base;
            if !self.segments[seg_idx].live_docs.contains(local) {
                continue;
            }
            if !pending_mut && self.pending_tombstones.contains(global_id) {
                continue;
            }
            let pending = Arc::make_mut(&mut self.pending_tombstones);
            pending_mut = true;
            pending.insert(global_id);
            self.has_tombstones = true;
            self.has_unpurged_dead = true;
            newly_dead = true;
        }
        if newly_dead {
            self.tombstone_epoch = self.tombstone_epoch.wrapping_add(1);
        }
    }

    /// Install one sealed generation at publish: push its segment and its
    /// prefix layer (both O(1) `Arc::clone`), latch `has_tombstones` if the
    /// segment carries intra-generation tombstones or superseded holes, and
    /// advance the doc-id high-water hint.
    ///
    /// A trailing EMPTY segment sitting at the generation's `doc_base` (the
    /// fresh active segment a new `DocumentIndex` starts with, which covers
    /// no doc id) is replaced rather than kept, so the installed segments
    /// keep tiling `[0, next_doc_id)` with no zero-coverage hole. The
    /// published index never grows an active segment from this path.
    ///
    /// Prefix layers stay in ascending doc-id order: sets a reopen or a fold
    /// left in `prefix_postings`, read after every frozen layer, are frozen
    /// first when this generation brings newer ones.
    pub fn install_sealed_segment(&mut self, sealed: &SealedGeneration) {
        self.install_joined_segment(sealed, PrefixJoin::default());
    }

    /// [`Self::install_sealed_segment`], the prefix layer joined to the small
    /// ones before it as [`Self::plan_prefix_join`] chose.
    pub fn install_joined_segment(&mut self, sealed: &SealedGeneration, join: PrefixJoin) {
        if let Some(last) = self.segments.last() {
            if last.doc_base == sealed.doc_base
                && last.doc_count == 0
                && last.live_docs.count() == 0
            {
                self.segments.pop();
            }
        }
        self.segments.push(Arc::clone(&sealed.segment));
        if !sealed.prefix_layer.is_empty() {
            debug_assert!(self.prefix_disk.is_none(), "prefix postings read back");
            if !self.prefix_postings.is_empty() {
                self.frozen_prefixes.push(PrefixLayer {
                    doc_end: sealed.doc_base,
                    sets: std::mem::take(&mut self.prefix_postings),
                });
            }
            self.push_prefix_layer(sealed.doc_end, &sealed.prefix_layer, join);
        }
        self.has_unpurged_dead |= sealed.segment.unpurged_dead > 0;
        if sealed.has_dead_docs() {
            self.has_tombstones = true;
        }
        self.terms_dirty = false;
        self.next_doc_id_hint = self.next_doc_id_hint.max(sealed.doc_end);
        self.terms_build_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Lot M2 publish support: stamp the trailing segment's
    /// `doc_count` from the doc-id hint when it is a legacy
    /// mono-segment active segment (reopened pre-M2 state: one segment
    /// covering `[0, next_doc_id)` with `doc_count == 0`). Without this,
    /// installing the first generation segment would leave an empty
    /// range at the head of the tiling. The trailing EMPTY active
    /// segment the publish path itself maintains (`doc_base == hint`)
    /// is untouched.
    pub fn seal_trailing_segment_doc_count(&mut self) {
        let hint = self.next_doc_id_hint;
        if let Some(last) = self.segments.last_mut() {
            if last.doc_count == 0 && hint > last.doc_base {
                Arc::make_mut(last).doc_count = hint - last.doc_base;
            }
        }
    }

    /// Lot M2 publish support: the `(disk_enabled, p2_integrity budget)`
    /// a generation seal must pin to stay byte-identical to the serial
    /// seal (S-eq, review amendment 6). The budget excludes the trailing
    /// active segment — exactly the range the serial
    /// `materialize_active_segment_terms` excludes — so the new segment
    /// receives the same share the active segment would have.
    pub fn generation_seal_params(&self) -> (bool, u64) {
        let active = self.segments.len().saturating_sub(1);
        (
            self.resolved_postings_disk_enabled(),
            self.p2_integrity_budget_excluding(active..active + 1),
        )
    }

    /// [`Self::generation_seal_params`] for a generation sealed while merges
    /// go on: it reserves its share of the integrity budget, to be held until
    /// the generation is installed.
    pub fn reserve_seal(&self, slots: &[SlotBuilder]) -> (bool, IntegrityShare) {
        let active = self.segments.len().saturating_sub(1);
        let needed = PostingsBuilder::integrity_bound(slots.iter().map(|slot| &slot.postings));
        (
            self.resolved_postings_disk_enabled(),
            self.reserve_integrity(active..self.segments.len(), needed),
        )
    }

    /// Lot M2 publish support: the flush budget a generation rotates at
    /// (summed slot-builder bytes), resolved exactly like
    /// [`Self::maybe_flush_by_budget`] resolves it.
    pub fn generation_flush_budget_bytes(&self) -> Option<u64> {
        self.resolved_flush_budget_bytes()
    }

    /// Lot M2 publish support: count one generation seal in the same
    /// process-wide flush counters [`Self::maybe_flush_by_budget`]
    /// feeds, so bench `flsh` rows keep their meaning across the
    /// structural switch.
    pub fn note_generation_sealed(&self, elapsed: std::time::Duration) {
        super::FLUSH_FIRINGS.fetch_add(1, Ordering::Relaxed);
        super::FLUSH_NS.fetch_add(elapsed.as_nanos() as u64, Ordering::Relaxed);
    }

    /// Lot M2 publish support: restore the trailing-active invariant
    /// [`Self::install_sealed_segment`] leaves behind. The published
    /// index always ends in one empty segment at `doc_base` (covering no
    /// doc id), which every sealed-run consumer (`find_eligible_merge_run`'s
    /// `sealed_end`, persist, reopen) relies on; the generation writer
    /// never writes into it.
    pub fn push_empty_active_segment(&mut self, doc_base: u32) {
        self.segments.push(Arc::new(Segment {
            doc_base,
            ..Segment::default()
        }));
    }

    /// Lot M2: merge-on-publish for small indices
    /// (`.design-fable.md` §1.9). After a generation install, collapse
    /// the trailing run of sub-floor segments (the last segment can be
    /// the floor-sized remainder) into one segment while their total
    /// stays within the merge floor, then run the usual tiered cascade
    /// ([`Self::maybe_merge_after_seal`]). A small index, one the run covers
    /// whole, therefore stays mono-segment after every publish. Behind larger
    /// segments the run waits for the merge fan-in, so that a document is not
    /// merged again by each publish that follows it. With the floor disabled
    /// (`0`) this is exactly the pre-M2 cascade.
    ///
    /// Failure semantics mirror the cascade: a failed run keeps its
    /// inputs, arms `MergeRetry` (fail-closed at persist), and returns
    /// the error; earlier collapsed runs stand and their overlay bits
    /// clear only once the whole publish merge succeeds.
    pub fn merge_on_publish(&mut self) -> std::result::Result<(), super::MergeError> {
        let mut merged_ranges: Vec<(u32, u32)> = Vec::new();
        while self.merge_retry.is_none() {
            let Some((start, end)) = self.small_run_due() else {
                break;
            };
            match self.merge_segments_run(start, end) {
                Ok(range) => merged_ranges.push(range),
                Err(error) => {
                    self.defer_merge(&error);
                    return Err(error);
                }
            }
        }
        // The overlay keeps the tombstones of the collapsed ranges until every
        // run above succeeded (the cascade clears its own).
        self.clear_merged_tombstones(&merged_ranges);
        self.maybe_merge_after_seal()
    }

    /// The trailing run of sealed segments a publish collapses, half-open:
    /// segments below `floor_docs` (the last one may reach it), holding at
    /// most `max_docs` in total.
    fn trailing_small_run(
        &self,
        min_start: usize,
        floor_docs: u64,
        max_docs: u64,
    ) -> (usize, usize) {
        let end = self.segments.len().saturating_sub(1);
        let mut start = end;
        let mut total: u64 = 0;
        while start > min_start {
            let docs = u64::from(self.segments[start - 1].doc_count);
            if docs == 0 || (docs >= floor_docs && start < end) || total + docs > max_docs {
                break;
            }
            total += docs;
            start -= 1;
        }
        (start, end)
    }

    /// The run of small segments to collapse next, if any.
    pub(super) fn small_run_due(&self) -> Option<(usize, usize)> {
        self.small_run_due_from(self.first_mergeable())
    }

    /// The same, among the segments from `min_start` on.
    pub(super) fn small_run_due_from(&self, min_start: usize) -> Option<(usize, usize)> {
        let floor_docs = self.resolved_merge_floor_docs();
        // The fan-in reversibility flag (`0`/`1` = merging disabled)
        // disables the floor collapse too, exactly as it disables the
        // tiered cascade.
        let fanin = self.resolved_merge_fanin();
        if floor_docs == 0 || fanin < 2 {
            return None;
        }
        // `SURCH_MERGE_MAX_DOCS` bounds the transient of a merge: a cap
        // configured below the floor also caps the floor collapse. As in
        // `scroll_overflow_run`, the segment fan-out limit wins over it: past
        // `MAX_SCROLL_LAYERS` small segments, the cheapest adjacent pair is
        // merged, one that fits the cap if there is any.
        let max_run_docs = self
            .resolved_merge_max_docs()
            .map_or(floor_docs, |cap| cap.min(floor_docs));
        let (start, end) = self.trailing_small_run(min_start, floor_docs, max_run_docs);
        let (uncapped, _) = self.trailing_small_run(min_start, floor_docs, floor_docs);
        let due = if uncapped == 0 { 2 } else { fanin };
        if end - start >= due {
            return Some((start, end));
        }
        if end - uncapped <= super::MAX_SCROLL_LAYERS {
            return None;
        }
        let pair_docs = |i: &usize| {
            let docs = |segment: &Segment| u64::from(segment.doc_count);
            docs(&self.segments[*i]) + docs(&self.segments[*i + 1])
        };
        let start = (uncapped..end - 1)
            .min_by_key(pair_docs)
            .expect("more than two segments");
        Some((start, start + 2))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::document_index::persist::SegmentPersistCache;
    use crate::mapping::{FieldMapping, FieldPrefixes, FieldType, IndexMapping};

    /// Hand-rolled seeded RNG (splitmix64), per the design's test
    /// discipline: `proptest`/`loom` are not in the workspace and are not
    /// added.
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

    fn test_mapping() -> IndexMapping {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "name",
            FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(FieldPrefixes {
                min_chars: 2,
                max_chars: 5,
            })),
        );
        mapping.set_field_mapping("city", FieldMapping::new(FieldType::Keyword, None));
        mapping.set_field_mapping("name.raw", FieldMapping::new(FieldType::Keyword, None));
        mapping
    }

    /// Random document corpus covering `[doc_base, doc_base + doc_count)`.
    struct Corpus {
        docs: Vec<(u32, Vec<(String, String)>)>,
        analyzed: Vec<(u32, AnalyzedDocument)>,
    }

    fn make_corpus(rng: &mut Rng, doc_base: u32, doc_count: u32, mapping: &IndexMapping) -> Corpus {
        const FIRST: [&str; 6] = ["DUPONT", "DUPRE", "MARTIN", "BERNARD", "PHILIPPE", "ROBERT"];
        const CITIES: [&str; 5] = ["PARIS", "LYON", "MARSEILLE", "LILLE", "BORDEAUX"];
        let mut docs = Vec::with_capacity(doc_count as usize);
        let mut analyzed = Vec::with_capacity(doc_count as usize);
        for offset in 0..doc_count {
            let doc_id = doc_base + offset;
            let first = FIRST[rng.below(FIRST.len() as u64) as usize];
            let city = CITIES[rng.below(CITIES.len() as u64) as usize];
            let mut fields = vec![
                ("name".to_string(), first.to_string()),
                ("city".to_string(), city.to_string()),
            ];
            // Occasionally omit `name.raw` so ABSENT subfield holes are tested too.
            if rng.below(5) != 0 {
                fields.push(("name.raw".to_string(), first.to_string()));
            }
            // A multi-valued field on some docs exercises postings dedup-merge.
            if rng.below(4) == 0 {
                fields.push(("name".to_string(), first.to_string()));
            }
            let document =
                crate::document_index::analyze_document(&fields, mapping).expect("analyze doc");
            docs.push((doc_id, fields));
            analyzed.push((doc_id, document));
        }
        Corpus { docs, analyzed }
    }

    /// `name` is a text field with a REAL `name.raw` keyword sub-field.
    fn subfield_mapping() -> IndexMapping {
        let mut subfields = BTreeMap::new();
        subfields.insert(
            "raw".to_owned(),
            FieldMapping::new(FieldType::Keyword, None),
        );
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "name",
            FieldMapping::new(FieldType::Text, None)
                .with_index_prefixes(Some(FieldPrefixes {
                    min_chars: 2,
                    max_chars: 4,
                }))
                .with_subfields(subfields),
        );
        mapping.set_field_mapping("city", FieldMapping::new(FieldType::Keyword, None));
        mapping
    }

    /// Corpus for [`subfield_mapping`]: `name` carries 0 to 3 values, so the
    /// serial column interns values no code ends up referencing, and some doc
    /// ids are holes (documents superseded inside their batch).
    fn make_multi_valued_corpus(
        rng: &mut Rng,
        doc_base: u32,
        doc_count: u32,
        mapping: &IndexMapping,
    ) -> Corpus {
        let mut docs = Vec::new();
        let mut analyzed = Vec::new();
        for doc_id in doc_base..doc_base + doc_count {
            // The last id stays so the serial range ends where the seal does.
            if rng.below(6) == 0 && doc_id + 1 != doc_base + doc_count {
                continue;
            }
            let mut fields = vec![("city".to_string(), "PARIS".to_string())];
            for _ in 0..rng.below(4) {
                fields.push(("name".to_string(), format!("N{}", rng.below(90))));
            }
            let document =
                crate::document_index::analyze_document(&fields, mapping).expect("analyze doc");
            docs.push((doc_id, fields));
            analyzed.push((doc_id, document));
        }
        Corpus { docs, analyzed }
    }

    /// Decode every `(field, term)` posting list of a dictionary into a
    /// comparable form: `(field, term, doc_ids, freqs)`. Works for both
    /// RAM-resident and disk-backed dictionaries.
    fn decode_dictionary(
        dict: &crate::postings::TermDictionary,
    ) -> Vec<(String, String, Vec<u32>, Vec<u32>)> {
        let mut out = Vec::new();
        for field in dict.field_names() {
            for term in dict.terms(&field) {
                let (doc_ids, freqs) = if dict.disk_backed() {
                    dict.decode_from_segment(&field, &term)
                        .unwrap_or_else(|| panic!("decode {field}/{term} from segment"))
                } else {
                    let mut postings = dict
                        .postings(&field, &term)
                        .unwrap_or_else(|| panic!("postings {field}/{term}"));
                    let mut doc_ids = Vec::new();
                    let mut freqs = Vec::new();
                    for posting in postings.by_ref() {
                        doc_ids.push(posting.doc_id);
                        freqs.push(posting.freq);
                    }
                    (doc_ids, freqs)
                };
                out.push((field.clone(), term, doc_ids, freqs));
            }
        }
        out
    }

    /// Comparable form of a prefix map: `(field, prefix, sorted doc ids)`.
    fn prefix_map_sorted(map: &PrefixMap) -> Vec<(String, String, Vec<u32>)> {
        let mut out = Vec::new();
        for (field, prefixes) in map {
            for (prefix, set) in prefixes {
                out.push((field.clone(), prefix.clone(), set.iter().collect()));
            }
        }
        out
    }

    /// Persist a single-segment index into a fresh temp subdir and return
    /// `(seg_bytes, pst_bytes, sub_bytes)` for exact byte-for-byte S-eq checks.
    fn persist_single_segment_bytes(
        index: &DocumentIndex,
        tag: &str,
    ) -> (Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>) {
        let dir = crate::test_scratch::Scratch::new(tag);
        let cache = SegmentPersistCache::default();
        let mut next_id = 1u64;
        let (persisted, _) = index
            .persist_segments(&dir, &cache, &mut next_id)
            .expect("persist_segments");
        assert_eq!(persisted.len(), 1);
        let entry = &persisted[0];
        let seg = std::fs::read(dir.join(&entry.meta.name)).expect("read .seg");
        let pst = entry
            .postings
            .as_ref()
            .map(|p| std::fs::read(dir.join(&p.name)).expect("read .pst"));
        let sub = entry
            .subfields
            .as_ref()
            .map(|p| std::fs::read(dir.join(&p.name)).expect("read .sub"));
        (seg, pst, sub)
    }

    /// Lot M6: a batch whose documents are partly replaced is the batch of the
    /// new documents, whatever the replaced ones held.
    #[test]
    fn replaced_documents_leave_no_trace_in_a_batch() {
        for (kind, mapping, make) in [
            ("flat", test_mapping(), make_corpus as CorpusMaker),
            ("multi", subfield_mapping(), make_multi_valued_corpus),
        ] {
            let mut rng = Rng(0x4E91_ACED);
            for round in 0..40 {
                let count = 1 + rng.below(40) as u32;
                let old = make(&mut rng, 0, count, &mapping).analyzed;
                let new = make(&mut rng, 0, count, &mapping).analyzed;
                // A replaced document may also have nothing left to say.
                let replaced: Vec<u32> = (0..count).filter(|_| rng.below(3) == 0).collect();
                let lost: Vec<u32> = replaced
                    .iter()
                    .copied()
                    .filter(|_| rng.below(5) == 0)
                    .collect();
                let is_new = |doc: u32| replaced.contains(&doc) && !lost.contains(&doc);
                let newer = new.into_iter().filter(|(doc, _)| is_new(*doc));
                let newer: Vec<_> = newer.collect();
                let mut expected: BTreeMap<u32, _> = old.iter().cloned().collect();
                expected.retain(|doc, _| !replaced.contains(doc));
                expected.extend(newer.iter().cloned());

                let mut batch = AnalyzedBatch::new(old);
                batch.replace_documents(&replaced, AnalyzedBatch::new(newer));
                let doc_ids: Vec<u32> = (0..count)
                    .map(|doc| match rng.below(6) {
                        0 => super::super::batch::NOT_INSERTED,
                        _ => doc,
                    })
                    .collect();
                let sealed = [batch, AnalyzedBatch::new(expected)].map(|mut batch| {
                    let mut slot = SlotBuilder::new();
                    slot.insert_analyzed(0, count, &mut batch, &doc_ids)
                        .expect("insert_analyzed");
                    let bytes = slot.memory_bytes();
                    let sealed = seal_generation(FrozenGeneration {
                        slots: vec![slot],
                        doc_base: 0,
                        doc_end: count,
                        intra_tombstones: Vec::new(),
                        disk_enabled: false,
                        p2_integrity_max_bytes: 0,
                    });
                    (bytes, sealed.expect("documents were minted"))
                });
                let [(bytes, replaced), (expected_bytes, expected)] = sealed;
                let context = format!("{kind} round {round}");
                assert_eq!(bytes, expected_bytes, "{context}");
                assert_eq!(
                    decode_dictionary(&replaced.segment.terms),
                    decode_dictionary(&expected.segment.terms),
                    "{context}"
                );
                assert_eq!(
                    replaced.segment.field_stats, expected.segment.field_stats,
                    "{context}"
                );
                assert_eq!(
                    replaced.segment.live_docs.bits, expected.segment.live_docs.bits,
                    "{context}"
                );
                let columns = |sealed: &SealedGeneration| {
                    let columns = sealed.segment.subfield_values.iter();
                    let columns = columns.map(|(path, column)| {
                        let column =
                            column.materialized(sealed.segment.subfield_segment.as_deref());
                        (path.clone(), column.dict.clone(), column.codes.clone())
                    });
                    columns.collect::<Vec<_>>()
                };
                assert_eq!(columns(&replaced), columns(&expected), "{context}");
                assert_eq!(
                    prefix_map_sorted(&replaced.prefix_layer),
                    prefix_map_sorted(&expected.prefix_layer),
                    "{context}"
                );
            }
        }
    }

    /// T-seal (M1, `.design-review.md` §5 / `.design-fable.md` §6.1): S-eq.
    /// `seal_generation` over P slots with shuffled per-batch [`ColumnBlock`]s
    /// must equal the serial seal — decoded term dictionary, column stats,
    /// live docs, materialized `SubfieldColumn` `dict` + `codes` (under both
    /// `disk_enabled = false` and `true`), prefix layer, AND persisted
    /// `.seg`/`.pst`/`.sub` bytes — with disk flag and P2 budget pinned
    /// identically on both sides.
    #[test]
    fn t_seal_generation_equals_serial_seal() {
        assert_seal_parity("flat", &test_mapping(), make_corpus);
    }

    /// T-seal with multi-valued fields over a real sub-field: the serial
    /// column keeps dictionary entries that no document's code references, and
    /// the multi-block seal must keep the same ones in the same order.
    #[test]
    fn t_seal_multi_valued_subfield_equals_serial_seal() {
        assert_seal_parity("multi", &subfield_mapping(), make_multi_valued_corpus);
    }

    type CorpusMaker = fn(&mut Rng, u32, u32, &IndexMapping) -> Corpus;

    fn assert_seal_parity(kind: &str, mapping: &IndexMapping, make: CorpusMaker) {
        let mut multi_block_seals = 0usize;
        let p2_budget = crate::postings::P2_INTEGRITY_MAX_BYTES;

        for &disk_enabled in &[false, true] {
            let mut rng = Rng(0x5EA1_0000 + u64::from(disk_enabled));
            for round in 0..8 {
                let doc_count = 40 + rng.below(160) as u32;
                let corpus = make(&mut rng, 0, doc_count, mapping);

                // Serial engine: add_document in doc-id order, then serial seal
                // with disk flag pinned per index.
                let mut serial = DocumentIndex::new();
                serial.set_postings_disk_enabled(disk_enabled);
                // Mono-segment serial seal (the budget code default would
                // rotate + trailing-active; pin it off for this oracle).
                serial.set_flush_budget_bytes_override(None);
                for (doc_id, fields) in &corpus.docs {
                    serial
                        .add_document_with_mapping(*doc_id, fields.clone(), mapping)
                        .expect("serial add_document");
                }
                serial
                    .materialize_terms_and_finalize_postings()
                    .expect("serial seal");

                // Partition corpus into contiguous batches of varying sizes
                // (1..=25) and deal those batches in SHUFFLED order across P
                // slots so out-of-order slot assignment is genuinely exercised.
                let mut batches = Vec::new();
                let mut cursor = 0usize;
                while cursor < corpus.analyzed.len() {
                    let len = (1 + rng.below(25) as usize).min(corpus.analyzed.len() - cursor);
                    let base = corpus.analyzed[cursor].0;
                    let slice = corpus.analyzed[cursor..cursor + len].to_vec();
                    let count = slice[len - 1].0 - base + 1;
                    batches.push((base, count, slice));
                    cursor += len;
                }
                // Fisher-Yates shuffle of batch arrival order across slots.
                for i in (1..batches.len()).rev() {
                    let j = rng.below((i + 1) as u64) as usize;
                    batches.swap(i, j);
                }

                let slot_count = 1 + rng.below(4) as usize;
                let mut slots: Vec<SlotBuilder> =
                    (0..slot_count).map(|_| SlotBuilder::new()).collect();
                for (base, count, docs) in batches {
                    let slot = rng.below(slot_count as u64) as usize;
                    slots[slot]
                        .insert_batch(base, count, docs)
                        .expect("slot insert_batch");
                }
                let accounted: usize = slots.iter().map(SlotBuilder::block_live_count).sum();
                assert_eq!(accounted, corpus.docs.len());
                let blocks: usize = slots.iter().map(|slot| slot.blocks.len()).sum();
                multi_block_seals += usize::from(blocks > 1);

                // Random intra-generation tombstones.
                let mut tombstones: Vec<u32> =
                    (0..doc_count).filter(|_| rng.below(3) == 0).collect();
                tombstones.sort_unstable();
                if !tombstones.is_empty() {
                    serial.tombstone_docs(&tombstones);
                }
                // Stamp serial segment's doc_count to match a sealed segment
                // (mono-segment serial leaves doc_count == 0 until rotated).
                Arc::make_mut(&mut serial.segments[0]).doc_count = doc_count;

                let sealed = seal_generation(FrozenGeneration {
                    slots,
                    doc_base: 0,
                    doc_end: doc_count,
                    intra_tombstones: tombstones,
                    disk_enabled,
                    p2_integrity_max_bytes: p2_budget,
                })
                .expect("non-empty generation seals");

                assert_eq!(
                    serial.segments.len(),
                    1,
                    "serial index must stay mono-segment"
                );
                let serial_segment = &serial.segments[0];

                // 1. Term dictionary: identical decoded content on both sides.
                assert_eq!(
                    decode_dictionary(&serial_segment.terms),
                    decode_dictionary(&sealed.segment.terms),
                    "round {round} disk={disk_enabled}: term dictionary diverged"
                );

                // 2. Column statistics: identical per-field stats.
                assert_eq!(
                    serial_segment.field_stats, sealed.segment.field_stats,
                    "round {round} disk={disk_enabled}: field stats diverged"
                );

                // 3. Live docs: identical bitsets after intra-generation tombstones.
                assert_eq!(
                    serial_segment.live_docs.bits, sealed.segment.live_docs.bits,
                    "round {round} disk={disk_enabled}: live docs diverged"
                );
                assert_eq!(
                    serial_segment.live_docs.count, sealed.segment.live_docs.count,
                    "round {round} disk={disk_enabled}: live doc count diverged"
                );

                // 4. Materialized sub-field columns (works for BOTH disk=false
                //    AND disk=true): exact `dict` + `codes` equality proves
                //    interning order matches serial seal byte for byte.
                let serial_col = serial_segment
                    .subfield_values
                    .get("name.raw")
                    .map(|c| c.materialized(serial_segment.subfield_segment.as_deref()));
                let sealed_col = sealed
                    .segment
                    .subfield_values
                    .get("name.raw")
                    .map(|c| c.materialized(sealed.segment.subfield_segment.as_deref()));
                assert_eq!(serial_col.is_some(), sealed_col.is_some());
                if let (Some(sc), Some(gc)) = (serial_col, sealed_col) {
                    assert_eq!(
                        sc.dict, gc.dict,
                        "round {round} disk={disk_enabled}: subfield dict order diverged"
                    );
                    assert_eq!(
                        sc.codes, gc.codes,
                        "round {round} disk={disk_enabled}: subfield codes diverged"
                    );
                    assert!(
                        !sc.dict.is_empty(),
                        "round {round} disk={disk_enabled}: materialized subfield must be non-empty"
                    );
                }

                // 5. Prefix layer equality.
                assert_eq!(
                    prefix_map_sorted(&serial.prefix_postings),
                    prefix_map_sorted(&sealed.prefix_layer),
                    "round {round} disk={disk_enabled}: prefix layer diverged"
                );

                // 6. Persisted segment bytes (.seg, .pst, .sub): bit-identical.
                let mut sealed_index = DocumentIndex::new();
                sealed_index.set_postings_disk_enabled(disk_enabled);
                sealed_index.install_sealed_segment(&sealed);
                let (s_seg, s_pst, s_sub) = persist_single_segment_bytes(
                    &serial,
                    &format!("{kind}-serial-{disk_enabled}-{round}"),
                );
                let (g_seg, g_pst, g_sub) = persist_single_segment_bytes(
                    &sealed_index,
                    &format!("{kind}-sealed-{disk_enabled}-{round}"),
                );
                assert_eq!(
                    s_seg, g_seg,
                    "round {round} disk={disk_enabled}: persisted .seg bytes diverged"
                );
                assert_eq!(
                    s_pst, g_pst,
                    "round {round} disk={disk_enabled}: persisted .pst bytes diverged"
                );
                assert_eq!(
                    s_sub, g_sub,
                    "round {round} disk={disk_enabled}: persisted .sub bytes diverged"
                );
            }
        }
        assert!(
            multi_block_seals > 0,
            "{kind}: no round exercised the multi-block seal"
        );
    }

    /// The smallest case of the above: `name: ["A", "B"]` interns `A` and
    /// `B` serially although only `B` is the stored value. The two documents
    /// sit in two slots, so the seal goes through the block merge.
    #[test]
    fn seal_keeps_dictionary_entries_no_document_references() {
        let mapping = subfield_mapping();
        let corpus: Vec<Vec<(String, String)>> = vec![
            vec![("name".into(), "Z".into())],
            vec![("name".into(), "A".into()), ("name".into(), "B".into())],
        ];
        let mut serial = DocumentIndex::new();
        serial.set_postings_disk_enabled(true);
        serial.set_flush_budget_bytes_override(None);
        let mut slots = vec![SlotBuilder::new(), SlotBuilder::new()];
        for (doc_id, fields) in corpus.iter().enumerate() {
            serial
                .add_document_with_mapping(doc_id as u32, fields.clone(), &mapping)
                .expect("serial add");
            slots[1 - doc_id]
                .insert_one(
                    doc_id as u32,
                    crate::document_index::analyze_document(fields, &mapping).expect("analyze"),
                )
                .expect("slot insert");
        }
        serial
            .materialize_terms_and_finalize_postings()
            .expect("serial seal");
        Arc::make_mut(&mut serial.segments[0]).doc_count = 2;
        let sealed = seal_generation(FrozenGeneration {
            slots,
            doc_base: 0,
            doc_end: 2,
            intra_tombstones: Vec::new(),
            disk_enabled: true,
            p2_integrity_max_bytes: crate::postings::P2_INTEGRITY_MAX_BYTES,
        })
        .expect("seal");
        let column = sealed.segment.subfield_values["name.raw"]
            .materialized(sealed.segment.subfield_segment.as_deref())
            .into_owned();
        let dict: Vec<&str> = column.dict.iter().map(AsRef::as_ref).collect();
        assert_eq!(dict, ["Z", "A", "B"]);
        assert_eq!(column.codes, [0, 2]);

        let mut sealed_index = DocumentIndex::new();
        sealed_index.set_postings_disk_enabled(true);
        sealed_index.install_sealed_segment(&sealed);
        assert_eq!(
            persist_single_segment_bytes(&serial, "orphan-serial"),
            persist_single_segment_bytes(&sealed_index, "orphan-sealed"),
            "persisted bytes diverged"
        );
    }

    /// Contiguous batches share one block, a small hole does not split it, a
    /// large one does.
    #[test]
    fn contiguous_batches_coalesce_into_one_block() {
        let mapping = test_mapping();
        let mut rng = Rng(0xC0A1);
        let mut slot = SlotBuilder::new();
        let mut insert = |slot: &mut SlotBuilder, base: u32| {
            let corpus = make_corpus(&mut rng, base, 4, &mapping);
            slot.insert_batch(base, 4, corpus.analyzed).expect("insert");
        };
        insert(&mut slot, 10);
        insert(&mut slot, 14);
        assert_eq!(slot.blocks.len(), 1);
        assert_eq!(slot.blocks[0].doc_base(), 10);
        assert_eq!(slot.blocks[0].doc_count(), 8);
        insert(&mut slot, 20);
        assert_eq!(slot.blocks.len(), 2, "a gap may belong to another slot");
        insert(&mut slot, 0);
        assert_eq!(slot.blocks.len(), 3, "an earlier batch opens its own block");
        assert_eq!(slot.block_live_count(), 16);
    }

    /// A refused document leaves nothing behind and does not stop its batch:
    /// the slot is the one its other documents give, down to the bytes.
    #[test]
    fn a_refused_document_leaves_the_slot_of_its_batch_without_it() {
        let mapping = subfield_mapping();
        let corpus = make_multi_valued_corpus(&mut Rng(0xFA11), 0, 40, &mapping);
        let mut broken = corpus.analyzed.clone();
        broken[3]
            .1
            .postings
            .push((" ".to_owned(), "term".to_owned(), vec![0]));
        let mut survivors = corpus.analyzed;
        survivors.remove(3);
        for disk_enabled in [false, true] {
            let mut slot = SlotBuilder::new();
            let refusal = slot.insert_batch(0, 40, broken.clone());
            let rejected = refusal.expect_err("one refusal").rejected;
            assert_eq!(rejected.len(), 1);
            assert_eq!(rejected[0].0, broken[3].0);
            assert_eq!(slot.block_live_count(), survivors.len());
            let mut clean = SlotBuilder::new();
            clean.insert_batch(0, 40, survivors.clone()).expect("clean");
            // The build merges a posting pushed twice into one, so compare
            // them before the seal.
            assert_eq!(slot.postings, clean.postings);
            assert_eq!(slot.blocks[0].field_stats, clean.blocks[0].field_stats);
            let persisted = |slot: SlotBuilder, tag: &str| {
                let sealed = seal_generation(FrozenGeneration {
                    slots: vec![slot],
                    doc_base: 0,
                    doc_end: 40,
                    intra_tombstones: Vec::new(),
                    disk_enabled,
                    p2_integrity_max_bytes: crate::postings::P2_INTEGRITY_MAX_BYTES,
                })
                .expect("seal");
                let mut index = DocumentIndex::new();
                index.set_postings_disk_enabled(disk_enabled);
                index.install_sealed_segment(&sealed);
                persist_single_segment_bytes(&index, tag)
            };
            assert!(
                persisted(slot, "refused") == persisted(clean, "clean"),
                "persisted bytes differ, disk={disk_enabled}"
            );
        }
    }

    /// A large batch (its fields are merged on the pool) with documents that
    /// must not be inserted gives the slot its survivors give one by one: no
    /// entry is left behind for a term, prefix or value only dead documents
    /// carry.
    #[test]
    fn a_batch_with_dead_documents_equals_its_survivors_one_by_one() {
        let mapping = subfield_mapping();
        let corpus = make_multi_valued_corpus(&mut Rng(0xBA7C), 0, 1_500, &mapping);
        let count = 1_500;
        let dead = |doc_id: u32| doc_id % 7 == 3 || (600..700).contains(&doc_id);

        let mut one_by_one = SlotBuilder::new();
        for (doc_id, document) in &corpus.analyzed {
            if !dead(*doc_id) {
                one_by_one
                    .insert_one(*doc_id, document.clone())
                    .expect("insert");
            }
        }
        let (mut doc_ids, documents): (Vec<u32>, Vec<_>) = corpus.analyzed.into_iter().unzip();
        for doc_id in &mut doc_ids {
            if dead(*doc_id) {
                *doc_id = NOT_INSERTED;
            }
        }
        let mut batched = SlotBuilder::new();
        batched
            .insert_analyzed(
                0,
                count,
                &mut AnalyzedBatch::new((0..).zip(documents)),
                &doc_ids,
            )
            .expect("insert");
        assert_eq!(batched.blocks.len(), 1);
        assert_eq!(batched.block_live_count(), one_by_one.block_live_count());
        assert_eq!(
            batched.postings, one_by_one.postings,
            "same terms, same postings in the same order"
        );

        let seal = |slot: SlotBuilder| {
            seal_generation(FrozenGeneration {
                slots: vec![slot],
                doc_base: 0,
                doc_end: count,
                intra_tombstones: Vec::new(),
                disk_enabled: false,
                p2_integrity_max_bytes: crate::postings::P2_INTEGRITY_MAX_BYTES,
            })
            .expect("seal")
        };
        let (batched, one_by_one) = (seal(batched), seal(one_by_one));
        assert_eq!(
            decode_dictionary(&batched.segment.terms),
            decode_dictionary(&one_by_one.segment.terms)
        );
        assert_eq!(batched.segment.field_stats, one_by_one.segment.field_stats);
        let columns = |sealed: &SealedGeneration| -> Vec<_> {
            let values = sealed.segment.subfield_values.iter();
            values
                .map(|(path, column)| (path.clone(), column.dict.clone(), column.codes.clone()))
                .collect()
        };
        assert_eq!(columns(&batched), columns(&one_by_one));
        assert!(!columns(&batched).is_empty());
        let prefixes = |sealed: &SealedGeneration| -> Vec<_> {
            let fields = sealed.prefix_layer.iter();
            fields
                .flat_map(|(field, sets)| {
                    sets.iter().map(move |(prefix, set)| {
                        (
                            field.clone(),
                            prefix.clone(),
                            set.iter().collect::<Vec<_>>(),
                        )
                    })
                })
                .collect()
        };
        assert_eq!(prefixes(&batched), prefixes(&one_by_one));
        assert!(!prefixes(&batched).is_empty());
    }

    /// T-seal multi-generation with non-zero `doc_base`, superseded holes, and
    /// cross-generation tombstones: verifies `seal_generation` +
    /// `install_sealed_segment` + `TombstoneMode::Published` produce identical
    /// queryable state to the serial engine, including the `has_tombstones`
    /// latch for intra-generation dead docs.
    #[test]
    fn t_seal_nonzero_doc_base_multi_generation_and_latch() {
        let mapping = test_mapping();
        let p2 = crate::postings::P2_INTEGRITY_MAX_BYTES;
        let mut rng = Rng(0xB05E_2222);

        let n0 = 30u32;
        let n1 = 35u32;
        let c0 = make_corpus(&mut rng, 0, n0, &mapping);
        let c1 = make_corpus(&mut rng, n0, n1, &mapping);

        // Serial baseline with flush between gen 0 and gen 1.
        let mut serial = DocumentIndex::new();
        serial.set_postings_disk_enabled(false);
        for (doc_id, fields) in &c0.docs {
            serial
                .add_document_with_mapping(*doc_id, fields.clone(), &mapping)
                .expect("serial g0");
        }
        for (doc_id, fields) in &c1.docs {
            serial
                .add_document_with_mapping(*doc_id, fields.clone(), &mapping)
                .expect("serial g1");
        }
        serial
            .materialize_terms_and_finalize_postings()
            .expect("serial seal");
        let gen0_intra_dead = vec![2, 11, 29];
        let gen1_intra_dead = vec![n0 + 1, n0 + 17];
        let cross_gen_dead = vec![5, 19];
        serial.tombstone_docs(&gen0_intra_dead);
        serial.tombstone_docs(&gen1_intra_dead);
        serial.tombstone_docs(&cross_gen_dead);

        // Seal gen 0 [0, n0) across 2 slots.
        let mut slots0 = vec![SlotBuilder::new(), SlotBuilder::new()];
        slots0[1]
            .insert_batch(15, n0 - 15, c0.analyzed[15..].to_vec())
            .unwrap();
        slots0[0]
            .insert_batch(0, 15, c0.analyzed[..15].to_vec())
            .unwrap();
        let sealed0 = seal_generation(FrozenGeneration {
            slots: slots0,
            doc_base: 0,
            doc_end: n0,
            intra_tombstones: gen0_intra_dead,
            disk_enabled: false,
            p2_integrity_max_bytes: p2,
        })
        .expect("seal gen 0");

        // Seal gen 1 [n0, n0 + n1) across 3 slots (non-zero doc_base!).
        let mut slots1 = vec![SlotBuilder::new(), SlotBuilder::new(), SlotBuilder::new()];
        slots1[2]
            .insert_batch(n0 + 20, n1 - 20, c1.analyzed[20..].to_vec())
            .unwrap();
        slots1[0]
            .insert_batch(n0, 10, c1.analyzed[..10].to_vec())
            .unwrap();
        slots1[1]
            .insert_batch(n0 + 10, 10, c1.analyzed[10..20].to_vec())
            .unwrap();
        let sealed1 = seal_generation(FrozenGeneration {
            slots: slots1,
            doc_base: n0,
            doc_end: n0 + n1,
            intra_tombstones: gen1_intra_dead,
            disk_enabled: false,
            p2_integrity_max_bytes: p2,
        })
        .expect("seal gen 1");

        let mut published = DocumentIndex::new();
        published.set_postings_disk_enabled(false);
        published.install_sealed_segment(&sealed0);
        // Intra-generation tombstones MUST latch `has_tombstones` on install!
        assert!(
            published.has_tombstones,
            "install_sealed_segment must latch has_tombstones for intra-generation tombstones"
        );
        assert!(published.has_unpurged_dead());
        assert_eq!(published.deleted_docs(), 3);
        published.install_sealed_segment(&sealed1);
        published.tombstone_docs_mode(&cross_gen_dead, TombstoneMode::Published);
        assert!(published.has_unpurged_dead());
        assert_eq!(published.deleted_docs(), 7);

        assert_eq!(published.segments.len(), 2);
        assert_eq!(published.segments[0].doc_base, 0);
        assert_eq!(published.segments[0].doc_count, n0);
        assert_eq!(published.segments[1].doc_base, n0);
        assert_eq!(published.segments[1].doc_count, n1);
        assert_eq!(published.doc_ids(), serial.doc_ids());

        // Verify term queries, prefix queries, and subfields match serial.
        for term in ["dupont", "martin", "bernard"] {
            assert_eq!(
                published.term_doc_ids("name", term),
                serial.term_doc_ids("name", term),
                "term_doc_ids mismatch for {term}"
            );
        }
        for prefix in ["du", "ma", "ph"] {
            let pub_ids: Vec<u32> = published
                .prefix_postings("name", prefix)
                .map(|s| s.iter().collect())
                .unwrap_or_default();
            let ser_ids: Vec<u32> = serial
                .prefix_postings("name", prefix)
                .map(|s| s.iter().collect())
                .unwrap_or_default();
            assert_eq!(pub_ids, ser_ids, "prefix_postings mismatch for {prefix}");
        }
        for doc_id in published.doc_ids() {
            assert_eq!(
                published.subfield_value("name.raw", doc_id),
                serial.subfield_value("name.raw", doc_id),
                "subfield_value mismatch for doc {doc_id}"
            );
        }
    }

    /// T-seal edge cases: an empty range produces no segment; a fully
    /// tombstoned non-empty range still produces exactly one segment
    /// (tiling); tombstones outside the range are ignored.
    #[test]
    fn seal_generation_tiling_edges() {
        let mapping = test_mapping();
        let mut rng = Rng(0x7E11_1111);
        let corpus = make_corpus(&mut rng, 0, 8, &mapping);
        let p2 = crate::postings::P2_INTEGRITY_MAX_BYTES;

        // Empty range: no segment.
        let empty = seal_generation(FrozenGeneration {
            slots: vec![SlotBuilder::new()],
            doc_base: 5,
            doc_end: 5,
            intra_tombstones: vec![],
            disk_enabled: false,
            p2_integrity_max_bytes: p2,
        });
        assert!(empty.is_none(), "empty range must produce no segment");

        // Fully tombstoned non-empty range: exactly one segment, zero live.
        let mut slots: Vec<SlotBuilder> = (0..2).map(|_| SlotBuilder::new()).collect();
        for (doc_id, document) in &corpus.analyzed {
            slots[(doc_id % 2) as usize]
                .insert_one(*doc_id, document.clone())
                .expect("slot insert_one");
        }
        let sealed = seal_generation(FrozenGeneration {
            slots,
            doc_base: 0,
            doc_end: 8,
            intra_tombstones: (0..8).collect(),
            disk_enabled: false,
            p2_integrity_max_bytes: p2,
        })
        .expect("non-empty range always seals");
        assert_eq!(sealed.live_doc_count(), 0);
        assert!(sealed.has_dead_docs());
        assert_eq!(sealed.doc_base(), 0);
        assert_eq!(sealed.doc_end(), 8);

        // Tombstones outside the range are ignored.
        let mut slots: Vec<SlotBuilder> = vec![SlotBuilder::new()];
        slots[0]
            .insert_batch(0, 4, corpus.analyzed[..4].to_vec())
            .expect("slot insert_batch");
        let sealed = seal_generation(FrozenGeneration {
            slots,
            doc_base: 0,
            doc_end: 4,
            intra_tombstones: vec![100, 200, 7],
            disk_enabled: false,
            p2_integrity_max_bytes: p2,
        })
        .expect("seal with out-of-range tombstones");
        assert_eq!(sealed.live_doc_count(), 4);
        assert!(!sealed.has_dead_docs());
    }

    /// The explicit published tombstone mode must match the inferred
    /// mode's overlay branch: same pending bits, same epoch/has_tombstones
    /// moves, same effective live docs — and on a private active segment
    /// the published mode must NOT mutate the segment in place.
    #[test]
    fn tombstone_mode_published_matches_overlay_branch() {
        let mapping = test_mapping();
        let mut rng = Rng(0xA0E_0001);
        let corpus = make_corpus(&mut rng, 0, 16, &mapping);

        let build_index = |pin_active: bool| {
            let mut index = DocumentIndex::new();
            for (doc_id, fields) in &corpus.docs {
                index
                    .add_document_with_mapping(*doc_id, fields.clone(), &mapping)
                    .expect("add_document");
            }
            index
                .materialize_terms_and_finalize_postings()
                .expect("seal");
            let pinned = pin_active.then(|| Arc::clone(&index.segments[0]));
            (index, pinned)
        };

        // Pinned (shared) active segment: inferred and published agree.
        let (mut inferred, _p1) = build_index(true);
        let (mut published, _p2) = build_index(true);
        let targets: Vec<u32> = vec![1, 3, 5, 5, 9, 1000];
        inferred.tombstone_docs_mode(&targets, TombstoneMode::Inferred);
        published.tombstone_docs_mode(&targets, TombstoneMode::Published);
        assert_eq!(
            inferred.pending_tombstones.bits, published.pending_tombstones.bits,
            "pending overlay diverged"
        );
        assert_eq!(
            inferred.tombstone_epoch, published.tombstone_epoch,
            "tombstone epoch diverged"
        );
        assert_eq!(
            inferred.has_tombstones, published.has_tombstones,
            "has_tombstones diverged"
        );
        assert!(published.has_unpurged_dead());
        assert_eq!(published.deleted_docs(), inferred.deleted_docs());
        assert_eq!(
            inferred.doc_ids(),
            published.doc_ids(),
            "live doc ids diverged"
        );

        // Private active segment: the inferred mode clears live_docs in
        // place; the published mode must route through the overlay and
        // leave the segment untouched, with the same effective liveness.
        let (mut inferred_private, _) = build_index(false);
        let (mut published_private, _) = build_index(false);
        let segment_bits_before = published_private.segments[0].live_docs.bits.clone();
        inferred_private.tombstone_docs_mode(&[2, 4], TombstoneMode::Inferred);
        published_private.tombstone_docs_mode(&[2, 4], TombstoneMode::Published);
        assert!(
            published_private.pending_tombstones.contains(2)
                && published_private.pending_tombstones.contains(4),
            "published mode must route every target through the overlay"
        );
        assert_eq!(
            published_private.segments[0].live_docs.bits, segment_bits_before,
            "published mode must never mutate a segment in place"
        );
        assert_eq!(
            inferred_private.doc_ids(),
            published_private.doc_ids(),
            "effective live doc ids must agree whichever branch is taken"
        );
    }

    /// `install_sealed_segment` pushes the segment and its prefix layer and
    /// advances the doc-id hint; the installed segment is readable through
    /// the ordinary multi-segment read path.
    #[test]
    fn install_sealed_segment_pushes_segment_and_prefix_layer() {
        let mapping = test_mapping();
        let mut rng = Rng(0x1A57_A110_0001);
        let corpus = make_corpus(&mut rng, 0, 12, &mapping);
        let p2 = crate::postings::P2_INTEGRITY_MAX_BYTES;

        let mut slots: Vec<SlotBuilder> = (0..3).map(|_| SlotBuilder::new()).collect();
        for (doc_id, document) in &corpus.analyzed {
            slots[(doc_id % 3) as usize]
                .insert_one(*doc_id, document.clone())
                .expect("slot insert_one");
        }
        let sealed = seal_generation(FrozenGeneration {
            slots,
            doc_base: 0,
            doc_end: 12,
            intra_tombstones: vec![3, 7],
            disk_enabled: false,
            p2_integrity_max_bytes: p2,
        })
        .expect("seal");

        let mut index = DocumentIndex::new();
        index.install_sealed_segment(&sealed);
        assert_eq!(index.segments.len(), 1);
        assert_eq!(index.segments[0].doc_base, 0);
        assert_eq!(index.segments[0].doc_count, 12);
        assert_eq!(index.next_doc_id_hint, 12);
        assert_eq!(index.frozen_prefixes.len(), 1);
        assert!(index.has_tombstones);
        let live = index.doc_ids();
        assert!(!live.contains(&3) && !live.contains(&7));
        assert_eq!(live.len(), 10);
    }

    /// Lot M2: merge-floor env resolution mirrors the budget defaults —
    /// unset/unparseable yields the code default, explicit `0` disables.
    #[test]
    fn merge_floor_env_resolution_defaults_and_disables() {
        use super::super::{merge_floor_docs_from, DEFAULT_MERGE_FLOOR_DOCS};
        assert_eq!(merge_floor_docs_from(None), DEFAULT_MERGE_FLOOR_DOCS);
        assert_eq!(merge_floor_docs_from(Some("")), DEFAULT_MERGE_FLOOR_DOCS);
        assert_eq!(
            merge_floor_docs_from(Some("not-a-number")),
            DEFAULT_MERGE_FLOOR_DOCS
        );
        assert_eq!(merge_floor_docs_from(Some("0")), 0);
        assert_eq!(merge_floor_docs_from(Some(" 0 ")), 0);
        assert_eq!(merge_floor_docs_from(Some("8192")), 8192);
    }

    /// Lot M2 merge-on-publish: trailing sub-floor generations collapse
    /// into one segment (small indices stay mono-segment), live docs
    /// are preserved, and a disabled floor leaves the layout untouched.
    #[test]
    fn merge_on_publish_collapses_trailing_small_segments() {
        let mapping = test_mapping();
        let p2 = crate::postings::P2_INTEGRITY_MAX_BYTES;

        fn publish_generations(index: &mut DocumentIndex, mapping: &IndexMapping, p2: u64) {
            let mut rng = Rng(0x1A57_A110_0002);
            for gen in 0..3u32 {
                let base = gen * 3;
                let corpus = make_corpus(&mut rng, base, 3, mapping);
                let mut slot = SlotBuilder::new();
                slot.insert_batch(base, 3, corpus.analyzed)
                    .expect("slot insert_batch");
                let sealed = seal_generation(FrozenGeneration {
                    slots: vec![slot],
                    doc_base: base,
                    doc_end: base + 3,
                    intra_tombstones: Vec::new(),
                    disk_enabled: false,
                    p2_integrity_max_bytes: p2,
                })
                .expect("seal");
                index.install_sealed_segment(&sealed);
                index.push_empty_active_segment(base + 3);
            }
        }

        // Floor enabled (default via override): 3 tiny generations merge
        // into one sealed segment plus the trailing empty active.
        let mut merged = DocumentIndex::new();
        merged.set_merge_floor_docs_override(4096);
        publish_generations(&mut merged, &mapping, p2);
        assert_eq!(merged.segments.len(), 4, "3 sealed generations + active");
        merged.merge_on_publish().expect("merge-on-publish");
        assert_eq!(merged.segments.len(), 2, "collapsed sealed pair + active");
        assert_eq!(merged.segments[0].doc_base, 0);
        assert_eq!(merged.segments[0].doc_count, 9);
        assert_eq!(merged.doc_ids().len(), 9, "live docs preserved by collapse");

        // A merge cap below the floor bounds the collapse too: no merged
        // segment may exceed it (3-doc generations, cap 6).
        let mut capped = DocumentIndex::new();
        capped.set_merge_floor_docs_override(4096);
        capped.set_merge_max_docs_override(Some(6));
        publish_generations(&mut capped, &mapping, p2);
        capped.merge_on_publish().expect("merge-on-publish capped");
        let counts: Vec<u32> = capped.segments.iter().map(|s| s.doc_count).collect();
        assert_eq!(counts, [3, 6, 0]);

        // The cap holds however small it is, except for the fan-out limit:
        // past it the cheapest pair is merged, never the whole run.
        let mut tiny_cap = DocumentIndex::new();
        tiny_cap.set_merge_floor_docs_override(4096);
        tiny_cap.set_merge_max_docs_override(Some(5));
        let mut rng = Rng(0x1A57_A110_0003);
        for gen in 0..40u32 {
            let base = gen * 3;
            let mut slot = SlotBuilder::new();
            slot.insert_batch(base, 3, make_corpus(&mut rng, base, 3, &mapping).analyzed)
                .expect("slot insert_batch");
            let sealed = seal_generation(FrozenGeneration {
                slots: vec![slot],
                doc_base: base,
                doc_end: base + 3,
                intra_tombstones: Vec::new(),
                disk_enabled: false,
                p2_integrity_max_bytes: p2,
            })
            .expect("seal");
            tiny_cap.install_sealed_segment(&sealed);
            tiny_cap.push_empty_active_segment(base + 3);
            tiny_cap.merge_on_publish().expect("merge-on-publish");
            let counts: Vec<u32> = tiny_cap.segments.iter().map(|s| s.doc_count).collect();
            assert!(
                counts.len() <= super::super::MAX_SCROLL_LAYERS + 1,
                "{counts:?}"
            );
            assert!(counts.iter().all(|&docs| docs <= 12), "{counts:?}");
        }
        assert_eq!(tiny_cap.doc_ids().len(), 120);

        // Floor disabled: merge-on-publish is the pre-M2 cascade only —
        // 3 segments stay below fan-in 8, so nothing merges.
        let mut plain = DocumentIndex::new();
        plain.set_merge_floor_docs_override(0);
        publish_generations(&mut plain, &mapping, p2);
        plain.merge_on_publish().expect("merge-on-publish disabled");
        assert_eq!(plain.segments.len(), 4);
    }
}
