//! M1 foundations for the concurrent-writer architecture (lot M1 of
//! `.design-review.md` §5, skeleton `.design-fable.md` §1.2/§1.7/§1.8): a pure
//! generation seal ([`seal_generation`]), per-batch eager column blocks
//! ([`ColumnBlock`]), writer-private slot builders ([`SlotBuilder`]), an
//! explicit published mode for tombstoning ([`TombstoneMode`]), and the
//! publish-time segment install ([`DocumentIndex::install_sealed_segment`]).
//!
//! **Nothing in this module is wired into the write or read path yet.**
//! Production behaviour is bit-identical: no existing code calls these
//! functions. They are the library the M2/M3 lots install behind the
//! publish step.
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

use super::{
    AnalyzedDocument, DocumentIndex, FieldLengthStats, LiveDocsBitset, PrefixMap, Result, Segment,
    SubfieldColumn,
};
use crate::postings::PostingsBuilder;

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

    /// Record one document's eager columns into this block. `doc_id` must
    /// fall inside `[self.doc_base, self.doc_base + self.doc_count)`.
    pub fn record_document(
        &mut self,
        doc_id: u32,
        field_lengths: Vec<(String, u64, bool)>,
        subfield_values: Vec<(String, String)>,
    ) {
        let local_doc_id = doc_id
            .checked_sub(self.doc_base)
            .expect("doc_id must be >= ColumnBlock::doc_base");
        debug_assert!(
            local_doc_id < self.doc_count,
            "doc_id {doc_id} out of ColumnBlock range [{}..{})",
            self.doc_base,
            self.doc_base.saturating_add(self.doc_count)
        );
        for (path, stored) in subfield_values {
            self.subfield_values
                .entry(path)
                .or_default()
                .set(local_doc_id, stored);
        }
        for (field, doc_len, norms_enabled) in field_lengths {
            self.field_stats.entry(field).or_default().record_doc_len(
                local_doc_id,
                doc_len,
                norms_enabled,
            );
        }
        self.live_docs.insert(local_doc_id);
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
    pub fn insert_batch(
        &mut self,
        doc_base: u32,
        doc_count: u32,
        docs: Vec<(u32, AnalyzedDocument)>,
    ) -> Result<()> {
        let mut block = ColumnBlock::new(doc_base, doc_count);
        for (doc_id, document) in docs {
            for (field, prefix) in document.prefixes {
                self.prefixes
                    .entry(field)
                    .or_default()
                    .entry(prefix)
                    .or_default()
                    .insert(doc_id);
            }
            for (field, term, positions) in document.postings {
                // An empty term (empty keyword value) is not indexed; skipping
                // it here keeps one odd value from aborting the merge of the
                // rest of the batch, exactly like `merge_analyzed`.
                if term.is_empty() {
                    continue;
                }
                self.postings.add(field, term, doc_id, positions)?;
            }
            block.record_document(doc_id, document.field_lengths, document.subfield_values);
        }
        if block.live_doc_count() > 0 {
            self.blocks.push(block);
        }
        Ok(())
    }

    /// Convenience wrapper for inserting a single document (a batch of 1).
    pub fn insert_one(&mut self, doc_id: u32, document: AnalyzedDocument) -> Result<()> {
        self.insert_batch(doc_id, 1, vec![(doc_id, document)])
    }
}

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
    segment: Arc<Segment>,
    prefix_layer: Arc<PrefixMap>,
    doc_base: u32,
    doc_end: u32,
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

    let mut postings = PostingsBuilder::new();
    let mut prefix_layer: PrefixMap = BTreeMap::new();
    let mut all_blocks: Vec<ColumnBlock> = Vec::new();

    for slot in slots {
        postings.merge_from(slot.postings);
        merge_prefixes(&mut prefix_layer, slot.prefixes);
        all_blocks.extend(slot.blocks);
    }

    // Sort blocks in ascending `doc_base` order so `SubfieldColumn` interning
    // and dense column writes follow exact ascending `doc_id` order (S-eq).
    all_blocks.sort_unstable_by_key(ColumnBlock::doc_base);

    let mut field_stats: BTreeMap<String, FieldLengthStats> = BTreeMap::new();
    let mut subfield_values: BTreeMap<String, SubfieldColumn> = BTreeMap::new();
    let mut live_docs = LiveDocsBitset::default();

    for block in all_blocks {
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
        merge_field_stats(&mut field_stats, block.field_stats, block_offset);
        merge_subfield_values(&mut subfield_values, block.subfield_values, block_offset);
        merge_live_docs(&mut live_docs, block.live_docs, block_offset);
    }

    let terms =
        postings.build_with_disk_flag_and_p2_integrity_limit(disk_enabled, p2_integrity_max_bytes);

    let mut segment = Segment {
        terms,
        field_stats,
        subfield_values,
        live_docs,
        doc_base,
        doc_count,
        subfield_segment: None,
    };
    // Intra-generation tombstones clear live bits in the new, still private
    // segment; their postings stay in the dictionary and are filtered by
    // the bit, exactly like builder-resident documents today.
    for &global_id in &intra_tombstones {
        if global_id >= doc_base && global_id < doc_end {
            segment.live_docs.remove(global_id - doc_base);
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

/// Concatenate one block's `FieldLengthStats` into the generation's stats at
/// `block_offset = block.doc_base - gen.doc_base`.
fn merge_field_stats(
    target: &mut BTreeMap<String, FieldLengthStats>,
    other: BTreeMap<String, FieldLengthStats>,
    block_offset: u32,
) {
    let offset = block_offset as usize;
    for (field, stats) in other {
        let entry = target.entry(field).or_default();
        entry.doc_count = entry.doc_count.saturating_add(stats.doc_count);
        entry.total_terms = entry.total_terms.saturating_add(stats.total_terms);
        if stats.min_doc_len > 0
            && (entry.min_doc_len == 0 || stats.min_doc_len < entry.min_doc_len)
        {
            entry.min_doc_len = stats.min_doc_len;
        }
        if !stats.doc_len_dense.is_empty() {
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
    }
}

/// Concatenate one block's sub-field columns at
/// `block_offset = block.doc_base - gen.doc_base`. Blocks are processed in
/// ascending `doc_base` order, so write-time interning rebuilds the exact
/// `dict` and `codes` the serial seal produces.
fn merge_subfield_values(
    target: &mut BTreeMap<String, SubfieldColumn>,
    other: BTreeMap<String, SubfieldColumn>,
    block_offset: u32,
) {
    for (path, column) in other {
        let entry = target.entry(path).or_default();
        for (local_id, &code) in column.codes.iter().enumerate() {
            if code == SubfieldColumn::ABSENT {
                continue;
            }
            let value = column.dict[code as usize].to_string();
            entry.set(block_offset + local_id as u32, value);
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

/// Union one slot's prefix map into the generation's prefix layer.
fn merge_prefixes(target: &mut PrefixMap, other: PrefixMap) {
    for (field, prefixes) in other {
        let target_field = target.entry(field).or_default();
        for (prefix, set) in prefixes {
            let target_set = target_field.entry(prefix).or_default();
            for doc_id in set.iter() {
                target_set.insert(doc_id);
            }
        }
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
    /// Current behaviour: infer the branch per segment from `Arc` strong /
    /// weak counts (active-private → in-place `live_docs`, otherwise the
    /// `pending_tombstones` overlay).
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
    /// Not wired into any write path in M1; M2 routes publishes through it.
    pub fn install_sealed_segment(&mut self, sealed: &SealedGeneration) {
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
            self.frozen_prefixes.push(Arc::clone(&sealed.prefix_layer));
        }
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
    /// ([`Self::maybe_merge_after_seal`]). Small indices therefore stay
    /// mono-segment after every publish; with the floor disabled (`0`)
    /// this is exactly the pre-M2 cascade.
    ///
    /// Failure semantics mirror the cascade: a failed run keeps its
    /// inputs, arms `MergeRetry` (fail-closed at persist), and returns
    /// the error; earlier collapsed runs stand and their overlay bits
    /// clear only once the whole publish merge succeeds.
    pub fn merge_on_publish(&mut self) -> std::result::Result<(), super::MergeError> {
        // Pin safety: an M2 scroll pin holds its own forked segment
        // vector (the publish `Arc::make_mut` cloned the directory), so
        // splicing shared segment `Arc`s out of the WRITER's vector
        // cannot disturb the pin's snapshot — merges may replace
        // pinned segments freely and fanout stays bounded. The bound
        // below only mirrors the cascade's own `scroll_base` rule for
        // direct-API users of `resume_after_scroll`, whose delta-read
        // machinery (`scroll_overflow_run`) DOES depend on segment
        // identity after the base.
        let min_start = self.scroll_base.map_or(0, |base| {
            base + self.segments[base..]
                .iter()
                .rposition(|segment| Arc::strong_count(segment) > 1)
                .map_or(0, |index| index + 1)
        });
        self.merge_on_publish_bounded(min_start)
    }

    fn merge_on_publish_bounded(
        &mut self,
        min_start: usize,
    ) -> std::result::Result<(), super::MergeError> {
        let floor_docs = self.resolved_merge_floor_docs();
        // The fan-in reversibility flag (`0`/`1` = merging disabled)
        // disables the floor collapse too, exactly as it disables the
        // tiered cascade below.
        let merging_enabled = self.resolved_merge_fanin() >= 2;
        let mut merged_ranges: Vec<(u32, u32)> = Vec::new();
        if floor_docs > 0 && merging_enabled && self.merge_retry.is_none() {
            loop {
                let end = self.segments.len().saturating_sub(1);
                if end.saturating_sub(min_start) < 2 {
                    break;
                }
                let mut start = end;
                let mut total: u64 = 0;
                while start > min_start {
                    let docs = u64::from(self.segments[start - 1].doc_count);
                    if docs == 0 || (docs >= floor_docs && start < end) {
                        break;
                    }
                    if total + docs > floor_docs {
                        break;
                    }
                    total += docs;
                    start -= 1;
                }
                if end - start < 2 {
                    break;
                }
                match self.merge_segments_run(start, end) {
                    Ok(range) => merged_ranges.push(range),
                    Err(error) => {
                        let delay = std::time::Duration::from_secs(1);
                        self.merge_retry = Some(super::MergeRetry {
                            error: error.clone(),
                            retry_at: std::time::Instant::now() + delay,
                            delay,
                        });
                        let reason = error.reason();
                        metrics::counter!("surch_merge_aborted_total", "reason" => reason)
                            .increment(1);
                        tracing::error!(%error, reason, start, end, "merge-on-publish aborted, retaining sealed inputs");
                        return Err(error);
                    }
                }
            }
        }
        // Clear overlay bits for collapsed ranges once every run above
        // succeeded (the cascade's own ranges clear in its epilogue).
        if !merged_ranges.is_empty() && !self.pending_tombstones.is_empty() {
            let pending = Arc::make_mut(&mut self.pending_tombstones);
            for (lo, hi) in merged_ranges {
                pending.clear_range(lo, hi);
            }
            self.recompute_has_tombstones();
            self.tombstone_epoch = self.tombstone_epoch.wrapping_add(1);
        }
        self.maybe_merge_after_seal()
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
        let dir = std::env::temp_dir().join(format!("surch-t-seal-{}-{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp persist dir");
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
        let _ = std::fs::remove_dir_all(&dir);
        (seg, pst, sub)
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
        let mapping = test_mapping();
        let p2_budget = crate::postings::P2_INTEGRITY_MAX_BYTES;

        for &disk_enabled in &[false, true] {
            let mut rng = Rng(0x5EA1_0000 + u64::from(disk_enabled));
            for round in 0..8 {
                let doc_count = 40 + rng.below(160) as u32;
                let corpus = make_corpus(&mut rng, 0, doc_count, &mapping);

                // Serial engine: add_document in doc-id order, then serial seal
                // with disk flag pinned per index.
                let mut serial = DocumentIndex::new();
                serial.set_postings_disk_enabled(disk_enabled);
                // Mono-segment serial seal (the budget code default would
                // rotate + trailing-active; pin it off for this oracle).
                serial.set_flush_budget_bytes_override(None);
                for (doc_id, fields) in &corpus.docs {
                    serial
                        .add_document_with_mapping(*doc_id, fields.clone(), &mapping)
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
                    batches.push((base, len as u32, slice));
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
                assert_eq!(accounted, doc_count as usize);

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
                    &format!("serial-{disk_enabled}-{round}"),
                );
                let (g_seg, g_pst, g_sub) = persist_single_segment_bytes(
                    &sealed_index,
                    &format!("sealed-{disk_enabled}-{round}"),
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
        published.install_sealed_segment(&sealed1);
        published.tombstone_docs_mode(&cross_gen_dead, TombstoneMode::Published);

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

        // Floor disabled: merge-on-publish is the pre-M2 cascade only —
        // 3 segments stay below fan-in 8, so nothing merges.
        let mut plain = DocumentIndex::new();
        plain.set_merge_floor_docs_override(0);
        publish_generations(&mut plain, &mapping, p2);
        plain.merge_on_publish().expect("merge-on-publish disabled");
        assert_eq!(plain.segments.len(), 4);
    }
}
