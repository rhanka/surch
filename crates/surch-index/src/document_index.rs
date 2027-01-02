use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::time::{Duration, Instant};

use rayon::prelude::*;
use thiserror::Error;

use crate::mapping::{AnalysisSettings, IndexMapping, ResolvedAnalyzer};
use crate::postings::{
    for_each_common_doc, merge_term_dictionaries_filtered, postings_disk_enabled, BlockMeta,
    BlockedEncodeStats, CheckedPostings, DiskPostingsAdvance, DiskPostingsCursor,
    MergedFieldTermStats, P2IntegrityMetrics, PostingsBlockSkipIter, PostingsBuilder, PostingsEnum,
    PostingsError, PostingsList, PostingsReadError, TermDictionary, TermsEnum,
    P2_INTEGRITY_MAX_BYTES,
};
use crate::roaring::RoaringDocSet;
use crate::stored_fields::{StoredDocument, StoredFieldsError};

pub type Result<T> = std::result::Result<T, DocumentIndexError>;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum DocumentIndexError {
    #[error("duplicate doc id: {doc_id}")]
    DuplicateDocId { doc_id: u32 },
    #[error("document field name must not be empty")]
    EmptyFieldName,
    #[error(transparent)]
    StoredFields(#[from] StoredFieldsError),
    #[error(transparent)]
    Postings(#[from] PostingsError),
    /// Memory lot M3: the prefix postings left on disk could not be read
    /// back before a write (detail logged; no server path in the message).
    #[error("prefix postings cannot be read back")]
    PrefixPostingsUnreadable,
}

/// Failure of one candidate merge. The sealed inputs stay available for retry.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum MergeError {
    #[error("postings for field {field}, participant {participant}: {error:?}")]
    Postings {
        field: String,
        participant: usize,
        error: PostingsReadError,
    },
    #[error("cannot build or verify the merged term dictionary")]
    Dictionary,
    #[error("cannot encode or write merged segment")]
    Output,
    #[error("inconsistent segment ranges or postings order")]
    InvalidRun,
    #[error(transparent)]
    Subfield(#[from] SubfieldColumnReadError),
    /// The merge gave up because it was asked to. Nothing failed.
    #[error("merge cancelled")]
    Cancelled,
}

impl MergeError {
    fn reason(&self) -> &'static str {
        match self {
            Self::Postings {
                error: PostingsReadError::Io,
                ..
            } => "postings_io",
            Self::Postings {
                error: PostingsReadError::Corrupt,
                ..
            } => "postings_corrupt",
            Self::Postings {
                error: PostingsReadError::MissingCoverage,
                ..
            } => "postings_missing",
            Self::Postings {
                error: PostingsReadError::Cancelled,
                ..
            } => "cancelled",
            Self::Dictionary => "dictionary",
            Self::Output => "output",
            Self::InvalidRun => "invalid_run",
            Self::Subfield(_) => "subfield",
            Self::Cancelled => "cancelled",
        }
    }
}

type MergeResult<T> = std::result::Result<T, MergeError>;

/// Only failed indices retain a deadline. Measure from the end of the
/// failed attempt so a slow cascade cannot consume its own retry delay.
#[derive(Debug, Clone)]
struct MergeRetry {
    error: MergeError,
    retry_at: Instant,
    delay: Duration,
}

impl MergeRetry {
    fn deferred(&self) -> bool {
        Instant::now() < self.retry_at
    }
}

/// Lot C Phase 1 lever A: dense bit-vector backing `Segment::live_docs`.
///
/// `doc_id`s are dense (`0..next_doc_id`), so `bits[doc_id / 64]` bit
/// `doc_id % 64` records presence — one bit per doc_id instead of the
/// ~32 B/entry a `BTreeSet<u32>` node costs. `bits` grows by
/// resize-on-write to the highest doc_id seen (never shrinks on its own,
/// same convention as `FieldLengthStats::doc_len_dense`), and `count`
/// tracks the number of set bits so `live_doc_count()` stays O(1) instead
/// of a full bitmap scan.
#[derive(Debug, Default, Clone)]
pub(super) struct LiveDocsBitset {
    pub(super) bits: Vec<u64>,
    pub(super) count: usize,
}

impl LiveDocsBitset {
    /// Marks `doc_id` live. Idempotent: inserting an already-live doc_id
    /// does not double-count it (mirrors `BTreeSet::insert`).
    pub(super) fn insert(&mut self, doc_id: u32) {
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

    /// Marks `doc_id` dead. Returns `true` iff it was previously live.
    pub(super) fn remove(&mut self, doc_id: u32) -> bool {
        let idx = doc_id as usize;
        let word = idx / 64;
        let Some(slot) = self.bits.get_mut(word) else {
            return false;
        };
        let mask = 1u64 << (idx % 64);
        if *slot & mask == 0 {
            return false;
        }
        *slot &= !mask;
        self.count -= 1;
        true
    }

    /// Whether `doc_id` is currently live. `doc_id`s past the highest one
    /// ever inserted are simply absent (never resized), so this is a safe
    /// bounds-checked lookup rather than a panic.
    pub(super) fn contains(&self, doc_id: u32) -> bool {
        let idx = doc_id as usize;
        let word = idx / 64;
        self.bits
            .get(word)
            .is_some_and(|w| w & (1u64 << (idx % 64)) != 0)
    }

    /// Marked doc_ids in `[from, to)`, ascending.
    pub(super) fn iter_range(&self, from: u32, to: u32) -> impl Iterator<Item = u32> + '_ {
        let words = (from as usize / 64)..(to as usize).div_ceil(64).min(self.bits.len());
        words.flat_map(move |word| {
            let base = word as u32 * 64;
            let mut bits = self.bits[word];
            if base < from {
                bits &= u64::MAX << (from - base);
            }
            if to - base < 64 {
                bits &= (1 << (to - base)) - 1;
            }
            std::iter::from_fn(move || {
                let bit = (bits != 0).then(|| bits.trailing_zeros())?;
                bits &= bits - 1;
                Some(base + bit)
            })
        })
    }

    /// Number of live doc_ids (population count), O(1).
    pub(super) fn count(&self) -> usize {
        self.count
    }

    fn is_empty(&self) -> bool {
        self.count == 0
    }

    fn clear(&mut self) {
        self.bits.clear();
        self.count = 0;
    }

    /// Returns whether any bit in `[start, end)` is set.
    fn any_in_range(&self, start: u32, end: u32) -> bool {
        if start >= end || self.count == 0 {
            return false;
        }
        let max_bits = self.bits.len().saturating_mul(64);
        let lo = (start as usize).min(max_bits);
        let hi = (end as usize).min(max_bits);
        if lo >= hi {
            return false;
        }
        let first_word = lo / 64;
        let last_word = (hi - 1) / 64;
        for word_idx in first_word..=last_word {
            let mut mask = !0u64;
            if word_idx == first_word {
                mask &= !0u64 << (lo % 64);
            }
            if word_idx == last_word {
                let rem = hi % 64;
                if rem != 0 {
                    mask &= (1u64 << rem) - 1;
                }
            }
            if self.bits[word_idx] & mask != 0 {
                return true;
            }
        }
        false
    }

    /// Clears every set bit in `[start, end)` and returns how many were set.
    fn clear_range(&mut self, start: u32, end: u32) -> usize {
        if start >= end || self.count == 0 {
            return 0;
        }
        let max_bits = self.bits.len().saturating_mul(64);
        let lo = (start as usize).min(max_bits);
        let hi = (end as usize).min(max_bits);
        if lo >= hi {
            return 0;
        }
        let first_word = lo / 64;
        let last_word = (hi - 1) / 64;
        let mut cleared = 0usize;
        for word_idx in first_word..=last_word {
            let mut mask = !0u64;
            if word_idx == first_word {
                mask &= !0u64 << (lo % 64);
            }
            if word_idx == last_word {
                let rem = hi % 64;
                if rem != 0 {
                    mask &= (1u64 << rem) - 1;
                }
            }
            let hit = self.bits[word_idx] & mask;
            if hit != 0 {
                cleared += hit.count_ones() as usize;
                self.bits[word_idx] &= !mask;
            }
        }
        self.count = self.count.saturating_sub(cleared);
        cleared
    }

    /// Ascending doc_id iteration — same contract as the previous
    /// `BTreeSet<u32>::iter()`. Uses the same trailing-zeros bit-clearing
    /// trick as [`crate::roaring`]'s container intersection.
    fn iter(&self) -> impl Iterator<Item = u32> + '_ {
        self.bits.iter().enumerate().flat_map(|(word_idx, &word)| {
            let base = (word_idx as u32) * 64;
            let mut remaining = word;
            std::iter::from_fn(move || {
                if remaining == 0 {
                    None
                } else {
                    let bit = remaining.trailing_zeros();
                    remaining &= remaining - 1;
                    Some(base + bit)
                }
            })
        })
    }

    /// Approximate heap bytes held by the bitmap: `bits` capacity only
    /// (`count` is stack-resident). Used by
    /// [`DocumentIndex::live_docs_bytes`].
    fn memory_bytes(&self) -> u64 {
        (self.bits.capacity() * std::mem::size_of::<u64>()) as u64
    }
}

/// The spilled sub-field columns of one sealed [`Segment`], in one append per
/// column (never one per value: that cost 43 % of the indexing throughput).
use crate::spill::SpillFile as SubfieldSegment;

pub mod batch;
pub mod generation;
pub mod integrity_budget;
pub mod merge_lane;
mod persist;
pub mod prefix_layers;
mod range_ordinal;
#[cfg(test)]
mod range_ordinal_tests;
mod segment_list;
mod subfield_extras;
#[cfg(test)]
mod subfield_extras_tests;
pub use persist::{
    recompute_distinct_field_stats, set_prefix_cache_override, write_legacy_segment_for_test,
    write_v2_segment_for_test, DistinctStatsError, DistinctStatsReport, FieldDistinctStatsReport,
    PersistedSegment, SegmentDistinctStatsReport, SegmentPersistCache, SegmentSync, SyncedSegments,
    SEGMENT_FORMAT_VERSION,
};
use range_ordinal::OrdinalSlot;
pub use range_ordinal::{RangeOrdinalBounds, RangeOrdinalMap};
use segment_list::SegmentList;
use subfield_extras::ExtrasSlot;
pub use subfield_extras::{SubfieldExtrasError, SubfieldLists};

/// Memory lot M3: a prefix posting borrowed from the heap, or shared with
/// the read cache of postings left on disk (never copied per lookup).
#[derive(Debug, Clone)]
pub enum PrefixSet<'a> {
    Heap(&'a RoaringDocSet),
    Disk(Arc<RoaringDocSet>),
    /// Out-of-bounds prefix lot: built from the term dictionary for a
    /// prefix outside the `index_prefixes` window
    /// ([`DocumentIndex::term_prefix_doc_set`]).
    Terms(Arc<RoaringDocSet>),
}

impl std::ops::Deref for PrefixSet<'_> {
    type Target = RoaringDocSet;

    fn deref(&self) -> &RoaringDocSet {
        match self {
            PrefixSet::Heap(set) => set,
            PrefixSet::Disk(set) | PrefixSet::Terms(set) => set,
        }
    }
}

/// Memory lot M3: prefix postings read back from disk for a writer, with
/// the on-disk postings they came from.
#[derive(Debug)]
pub struct PrefixReadBack {
    sets: BTreeMap<String, BTreeMap<String, RoaringDocSet>>,
    from: Arc<persist::PrefixPostingsOnDisk>,
}

pub(super) type PrefixMap = BTreeMap<String, BTreeMap<String, RoaringDocSet>>;

/// Maximum additional sealed layers beside the original scroll reader.
pub const MAX_SCROLL_LAYERS: usize = 16;

#[derive(Debug, Clone)]
pub struct DocumentIndex {
    /// Sealed-or-active, per-generation index state — see [`Segment`] for
    /// what it bundles and why.
    ///
    /// Plan segments (`docs/paper/design-segments-pic-borne-2026-07-05.md`):
    /// **S1** kept `Vec<Arc<Segment>>` at length EXACTLY 1 (the pure
    /// structural refactor step, bit-identical to the pre-segment
    /// layout). **S2** (budget-triggered flush, [`Self::maybe_flush_by_budget`],
    /// and `_refresh`, [`Self::materialize_terms_and_finalize_postings`])
    /// can genuinely append more — `segments.len()` stays `1` forever
    /// only while the flush budget is disabled (explicit
    /// `SURCH_FLUSH_BUDGET_BYTES=0`, the S1 reversibility flag; unset
    /// now defaults to 256 MiB).
    ///
    /// Every eager write (`merge_analyzed`) mutates the ACTIVE segment
    /// (`segments.last()`) in place via `Arc::make_mut` (never clones:
    /// nothing else ever holds a second strong reference to a live
    /// segment), so this costs nothing extra over a direct-field layout.
    /// Every read goes through [`Self::segment`] (`segments[0]`
    /// passthrough — valid only when the caller has established
    /// `segment_count() == 1`, see that method's doc) or, where the
    /// aggregation is meaningful for every segment count (BM25
    /// doc_count/avg_doc_len, byte accounting, `live_doc_count`,
    /// `postings_disk_backed`/`decode_from_segment`'s owned merge), a
    /// real `Σ`/merge over `segments.iter()`.
    segments: SegmentList,
    postings_builder: PostingsBuilder,
    /// A6 phase 2: per-field write-time prefix expansion. Populated only for
    /// fields whose `FieldMapping::index_prefixes` is `Some(_)`. The inner map
    /// is keyed by the normalized prefix (length in `[min_chars..=max_chars]`)
    /// and the value is the set of doc ids that contain at least one token
    /// starting with that prefix. Kept separate from the regular postings so
    /// the BM25 hot path (`doc_freq`, `term_freq`, norms) is unaffected.
    ///
    /// Deliberately NOT part of [`Segment`] for S1: the design's sealed
    /// bundle scopes to term dictionary / length stats / sub-fields /
    /// live-docs — prefix postings stay a plain `DocumentIndex` field,
    /// same as before this refactor (a documented, deliberately narrow
    /// scope decision — see the S1 write-up).
    pub(super) prefix_postings: Arc<PrefixMap>,
    // Each frozen layer covers a disjoint interval of global doc IDs.
    pub(super) frozen_prefixes: Vec<prefix_layers::PrefixLayer>,
    // First delta after the original reader. The pre-fork mono segment
    // may have no sealed doc_count, so never include it in a delta merge.
    scroll_base: Option<usize>,
    /// Memory lot M3: the prefix postings of an index reopened with its
    /// state file as `prefix_file` stay in that file and are read per
    /// query; `prefix_postings` is then empty. Any write reads them back
    /// into `prefix_postings` first ([`Self::materialize_prefix_postings`]).
    prefix_disk: Option<Arc<persist::PrefixPostingsOnDisk>>,
    /// Track A `wp-a-perf-followups.md` Lot 1.6: deferred-FST-build flag.
    /// `true` when `postings_builder` has accumulated writes that the
    /// `terms` FST does not yet reflect. A subsequent
    /// `materialize_terms()` rebuilds `terms` from the builder and
    /// clears the flag. Reads of `terms`/`postings`/`block_metas` on a
    /// dirty index return a stale snapshot, so the caller
    /// (surch-api `AppState`) is expected to materialize before
    /// exposing the index to a search request — the bulk-then-search
    /// `bulk_router_*` tests guard this contract.
    terms_dirty: bool,
    /// Track A `wp-a-perf-followups.md` Lot 1.6: per-index instrumentation
    /// counter incremented every time `materialize_terms` actually rebuilt
    /// `terms` (i.e. when `terms_dirty` was set). Wrapped in an `Arc` so a
    /// `Clone` of the index keeps observing the same counter — the
    /// `bulk_router_*` test snapshots the counter pre-bulk and asserts
    /// the rebuild count stayed ~constant across many chunks.
    pub(super) terms_build_count: Arc<AtomicU64>,
    /// Lot C `C1b` sous-pas 2: per-index override for the disk-backed
    /// postings read path, bypassing the process-wide
    /// [`crate::postings::postings_disk_enabled`] flag. `None`
    /// (`derive(Default)`) means "use the process-wide flag" — the
    /// production default, unchanged from before this override existed.
    /// `Some(_)` is set via [`Self::set_postings_disk_enabled`], primarily
    /// by tests that need a flag-ON and a flag-OFF index side by side in
    /// the SAME process (the global `OnceLock` cannot flip mid-run — see
    /// `postings_disk_enabled`'s doc comment). Consulted by
    /// [`Self::resolved_postings_disk_enabled`] at every
    /// `PostingsBuilder::build_with_disk_flag` call site.
    postings_disk_enabled_override: Option<bool>,
    /// Plan segments S2: one past the highest GLOBAL doc_id ever merged
    /// into the currently-active segment (i.e. the doc_id the NEXT write
    /// will use, assuming the caller's monotonic-non-reused contract —
    /// see `surch-api::InMemoryIndex::next_doc_id`). Updated at the end
    /// of every [`Self::merge_analyzed`] call. Used to (a) know the
    /// active segment's `doc_base` to hand to a freshly-pushed successor
    /// at seal time, and (b) detect whether the active segment is empty
    /// (`next_doc_id_hint == active.doc_base`) so sealing it twice in a
    /// row (e.g. two `_refresh` calls with no write in between) does not
    /// push a useless empty segment. Reset to `0` by [`Self::clear`].
    pub(super) next_doc_id_hint: u32,
    /// Plan segments S2: per-index override for the flush-by-budget
    /// threshold, bypassing the process-wide `SURCH_FLUSH_BUDGET_BYTES`
    /// env var — same rationale as `postings_disk_enabled_override` (a
    /// single test binary cannot flip an `OnceLock`-cached env read
    /// mid-run). See [`FlushBudgetOverride`].
    flush_budget_override: FlushBudgetOverride,
    /// Plan segments S3: per-index override for the merge fan-in, same
    /// rationale/pattern as `flush_budget_override` — see
    /// [`MergeFaninOverride`].
    merge_fanin_override: MergeFaninOverride,
    /// Plan segments S3b (`docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §S3b, "cap de taille de tier"): per-index override for the
    /// tiered-merge doc-count cap, same rationale/pattern as
    /// `merge_fanin_override` — see [`MergeMaxDocsOverride`].
    merge_max_docs_override: MergeMaxDocsOverride,
    /// Lot M2 merge floor (`SURCH_MERGE_FLOOR_DOCS`): segments smaller
    /// than the floor count as floor-sized during tiered-run selection
    /// and are collapsed by merge-on-publish, so frequent tiny
    /// generation publishes keep small indices mono-segment. Same
    /// override rationale as `merge_fanin_override`.
    merge_floor_override: MergeFloorOverride,
    // A budget seal can leave no dirty builder or id overlays. Persistence
    // must still retry an aborted merge before linking any generation.
    merge_retry: Option<MergeRetry>,
    /// See [`merge_lane::next_layout_epoch`].
    layout_epoch: u64,
    /// Global-doc_id bits of tombstoned documents belonging to sealed,
    /// scroll-shared, or previously-persisted segments (so we never
    /// `Arc::make_mut` a segment). Folded into `Segment::live_docs` on merge
    /// and persist.
    pub(super) pending_tombstones: Arc<LiveDocsBitset>,
    /// Fast-path latch: `true` whenever `pending_tombstones` is non-empty or
    /// any segment has fewer live docs than its covered doc-id span. Prefix
    /// lists and columns may still reference holes left by a postings purge.
    pub(super) has_tombstones: bool,
    /// Postings may still reference dead documents.
    pub(super) has_unpurged_dead: bool,
    /// Monotonic epoch bumped whenever the set of dead doc ids changes: in
    /// [`Self::tombstone_docs`] when an id newly becomes dead, and on
    /// fold/merge-clear of `pending_tombstones`. Readers that snapshot
    /// postings-derived state (e.g. `surch-api`'s `ScoringPostingsSnapshot`)
    /// include it so a delete-only batch — which touches no term dictionary
    /// and no segment count — still invalidates the snapshot.
    pub(super) tombstone_epoch: u64,
    /// What the builds in progress may add to the resident integrity proofs.
    integrity_ledger: Arc<integrity_budget::IntegrityLedger>,
    /// Set only by the persisted reopen path: at least one loaded segment
    /// is format v1, whose dictionary may lack the synthesized `""`
    /// keyword term. The server rebuilds such an index from `_source`
    /// right after reopen ([`Self::has_v1_segments`]); dictionaries
    /// built in RAM by this build are always postings-complete.
    has_v1_segments: bool,
    /// At least one loaded segment predates integer coercion.
    has_v2_segments: bool,
    #[cfg(test)]
    p2_integrity_max_bytes_override: Option<u64>,
}

/// Per-segment effective-liveness predicate passed to cursors only when
/// `DocumentIndex::has_unpurged_dead` is `true`.
#[derive(Debug, Clone, Copy)]
pub struct LiveFilter<'a> {
    doc_base: u32,
    live_docs: &'a LiveDocsBitset,
    pending: &'a LiveDocsBitset,
}

impl LiveFilter<'_> {
    #[inline]
    fn is_live(&self, global_id: u32) -> bool {
        global_id >= self.doc_base
            && self.live_docs.contains(global_id - self.doc_base)
            && !self.pending.contains(global_id)
    }
}

/// Avance commune aux curseurs RAM et disque d'un segment. Le chemin P2 doit
/// distinguer une fin normale d'une lecture disque défaillante pour ne jamais
/// publier les hits déjà accumulés avant l'erreur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SegmentPostingsAdvance {
    Found(u32),
    Exhausted,
    Error,
}

/// Curseur d'un terme dans un seul segment. Les variantes restent internes au
/// constructeur : les consommateurs ne voient que les opérations communes
/// d'avance, de fréquence et de `df` local.
#[derive(Debug)]
pub enum SegmentPostingsCursor<'a> {
    Disk(DiskPostingsCursor<'a>),
    Ram {
        iter: PostingsBlockSkipIter<'a>,
        freqs: &'a [u32],
        local_df: u64,
    },
    Filtered {
        inner: Box<SegmentPostingsCursor<'a>>,
        filter: LiveFilter<'a>,
    },
}

impl SegmentPostingsCursor<'_> {
    /// `df` du terme dans ce seul segment, utilisé pour choisir localement le
    /// driver le plus rare. Le scoring conserve séparément le `df` global.
    pub fn local_df(&self) -> u64 {
        match self {
            Self::Disk(cursor) => cursor.doc_freq() as u64,
            Self::Ram { local_df, .. } => *local_df,
            Self::Filtered { inner, .. } => inner.local_df(),
        }
    }

    /// Avance monotone qui préserve la provenance d'une erreur disque.
    pub fn advance_to_with_status(&mut self, target: u32) -> SegmentPostingsAdvance {
        match self {
            Self::Disk(cursor) => match cursor.advance_to_with_status(target) {
                DiskPostingsAdvance::Found(doc_id) => SegmentPostingsAdvance::Found(doc_id),
                DiskPostingsAdvance::Exhausted => SegmentPostingsAdvance::Exhausted,
                DiskPostingsAdvance::Error => SegmentPostingsAdvance::Error,
            },
            Self::Ram { iter, .. } => match iter.advance_to(target) {
                Some(doc_id) => SegmentPostingsAdvance::Found(doc_id),
                None => SegmentPostingsAdvance::Exhausted,
            },
            Self::Filtered { inner, filter } => {
                let mut next = target;
                loop {
                    match inner.advance_to_with_status(next) {
                        SegmentPostingsAdvance::Found(doc_id) => {
                            if filter.is_live(doc_id) {
                                return SegmentPostingsAdvance::Found(doc_id);
                            }
                            match doc_id.checked_add(1) {
                                Some(after) => next = after,
                                None => return SegmentPostingsAdvance::Exhausted,
                            }
                        }
                        other => return other,
                    }
                }
            }
        }
    }

    fn advance_to_canonical_with_status(&mut self, target: u32) -> SegmentPostingsAdvance {
        match self {
            Self::Disk(cursor) => match cursor.advance_to_canonical(target) {
                DiskPostingsAdvance::Found(doc_id) => SegmentPostingsAdvance::Found(doc_id),
                DiskPostingsAdvance::Exhausted => SegmentPostingsAdvance::Exhausted,
                DiskPostingsAdvance::Error => SegmentPostingsAdvance::Error,
            },
            Self::Ram { .. } => self.advance_to_with_status(target),
            Self::Filtered { inner, filter } => {
                let mut next = target;
                loop {
                    match inner.advance_to_canonical_with_status(next) {
                        SegmentPostingsAdvance::Found(doc_id) => {
                            if filter.is_live(doc_id) {
                                return SegmentPostingsAdvance::Found(doc_id);
                            }
                            match doc_id.checked_add(1) {
                                Some(after) => next = after,
                                None => return SegmentPostingsAdvance::Exhausted,
                            }
                        }
                        other => return other,
                    }
                }
            }
        }
    }

    fn should_probe(&self, targets: &[u32]) -> bool {
        match self {
            Self::Disk(cursor) => cursor.should_probe(targets),
            Self::Ram { .. } => true,
            Self::Filtered { inner, .. } => inner.should_probe(targets),
        }
    }

    /// Fréquence du document renvoyé par la dernière avance réussie.
    pub fn freq(&self) -> u32 {
        match self {
            Self::Disk(cursor) => cursor.freq(),
            Self::Ram { iter, freqs, .. } => freqs
                .get(iter.position().saturating_sub(1))
                .copied()
                .unwrap_or_default(),
            Self::Filtered { inner, .. } => inner.freq(),
        }
    }

    /// Compteurs de blocs pour un curseur disque ; un curseur RAM ne charge
    /// aucun bloc FoR depuis le segment persistant.
    pub fn disk_block_counts(&self) -> Option<(u64, u64)> {
        match self {
            Self::Disk(cursor) => Some((cursor.blocks_read() as u64, cursor.blocks_total() as u64)),
            Self::Ram { .. } => None,
            Self::Filtered { inner, .. } => inner.disk_block_counts(),
        }
    }
}

/// Vue checked d'un terme alignée sur tous les segments de l'index. Une case
/// `None` désigne une absence réelle dans ce segment, jamais une erreur de
/// lecture ; `global_df` additionne les `df` locaux avant tout scoring BM25.
#[derive(Debug)]
pub struct SegmentedPostings<'a> {
    per_segment: Vec<Option<SegmentPostingsCursor<'a>>>,
    global_df: u64,
}

/// Erreur de construction d'une vue P2. Elle conserve les compteurs des
/// curseurs déjà ouverts : un repli ne doit pas faire disparaître le coût
/// disque observé avant l'erreur.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentedPostingsError {
    reason: PostingsReadError,
    blocks_read: u64,
    blocks_total: u64,
}

impl SegmentedPostingsError {
    fn from_partial(
        reason: PostingsReadError,
        per_segment: &[Option<SegmentPostingsCursor<'_>>],
    ) -> Self {
        let (blocks_read, blocks_total) = disk_block_counts(per_segment);
        Self {
            reason,
            blocks_read,
            blocks_total,
        }
    }

    /// Cause checked qui interdit de publier une vue partielle.
    pub fn reason(&self) -> PostingsReadError {
        self.reason
    }

    /// Compteurs des curseurs ouverts avant l'échec de construction.
    pub fn disk_block_counts(&self) -> (u64, u64) {
        (self.blocks_read, self.blocks_total)
    }
}

fn disk_block_counts(per_segment: &[Option<SegmentPostingsCursor<'_>>]) -> (u64, u64) {
    per_segment
        .iter()
        .flatten()
        .filter_map(SegmentPostingsCursor::disk_block_counts)
        .fold((0, 0), |(read, total), (cursor_read, cursor_total)| {
            (
                read.saturating_add(cursor_read),
                total.saturating_add(cursor_total),
            )
        })
}

impl<'a> SegmentedPostings<'a> {
    /// Somme des `df` locaux sur tous les segments qui portent ce terme.
    pub fn global_df(&self) -> u64 {
        self.global_df
    }

    /// Curseur du terme dans le segment demandé, ou `None` si le terme y est
    /// réellement absent.
    pub fn cursor_at_mut(&mut self, segment_idx: usize) -> Option<&mut SegmentPostingsCursor<'a>> {
        self.per_segment.get_mut(segment_idx)?.as_mut()
    }

    /// Compteurs cumulés des curseurs disque de cette vue. La collecte se
    /// fait après la tentative P2 afin d'inclure aussi les termes ouverts
    /// avant une erreur de construction ou un segment localement incomplet.
    pub fn disk_block_counts(&self) -> (u64, u64) {
        disk_block_counts(&self.per_segment)
    }
}

/// Query-local frequency lookup. Only the segment covering the current
/// candidate needs an open cursor for each walk, even when a term spans
/// many segments. The two walks share a directory within the same segment.
/// Each resident directory uses one 12-byte entry per 128 postings on
/// 64-bit targets, and each walk caches at most 1 KiB of decoded postings.
#[derive(Debug)]
pub struct TermFrequencyCursor<'a> {
    index: &'a DocumentIndex,
    field: String,
    term: String,
    doc_freq: u64,
    decoded: BTreeMap<usize, DecodedTerm>,
    segment_idx: Option<usize>,
    postings: Option<FrequencyPostings<'a>>,
    last_target: u32,
    batch_segment: Option<usize>,
    batch_postings: Option<DiskPostingsCursor<'a>>,
}

type DecodedTerm = (Vec<u32>, Vec<u32>);

#[derive(Debug)]
enum FrequencyPostings<'a> {
    Ram(PostingsList<'a>),
    Disk {
        cursor: DiskPostingsCursor<'a>,
        current: Option<u32>,
        exhausted: bool,
    },
}

impl<'a> TermFrequencyCursor<'a> {
    pub fn doc_freq(&self) -> u64 {
        self.doc_freq
    }

    /// Materialize all postings for consumers that need complete slices.
    /// Transfer any lists already decoded while checking df or seeking.
    pub fn into_postings(mut self) -> CheckedPostings<DecodedTerm> {
        let mut postings = if self.index.postings_disk_backed() {
            self.index.decode_from_segments_checked_raw(
                &self.field,
                &self.term,
                &mut self.decoded,
            )?
        } else {
            self.index
                .postings_with_block_metas_checked(&self.field, &self.term)?
                .map(|list| (list.doc_ids().to_vec(), list.freqs().to_vec()))
        };
        // Validate against raw dictionary df before tombstone filtering.
        if postings.as_ref().map_or(0, |(ids, _)| ids.len() as u64) != self.doc_freq {
            return Err(PostingsReadError::Corrupt);
        }
        if self.index.has_unpurged_dead {
            if let Some((ids, freqs)) = postings.as_mut() {
                self.index.filter_postings_in_place(ids, freqs);
                if ids.is_empty() {
                    postings = None;
                }
            }
        }
        Ok(postings)
    }

    /// Release the batch walk when the scorer abandons it. Returns whether
    /// a disk cursor was dropped. Ordinary frequency lookups remain usable.
    pub fn clear_batch_postings(&mut self) -> bool {
        self.batch_segment = None;
        self.batch_postings.take().is_some()
    }

    fn open_disk_cursor(&self, segment_idx: usize) -> CheckedPostings<DiskPostingsCursor<'a>> {
        if self.batch_segment == Some(segment_idx) {
            return Ok(self
                .batch_postings
                .as_ref()
                .map(DiskPostingsCursor::restart_with_shared_directory));
        }
        if let (true, Some(FrequencyPostings::Disk { cursor, .. })) =
            (self.segment_idx == Some(segment_idx), &self.postings)
        {
            return Ok(Some(cursor.restart_with_shared_directory()));
        }
        self.index.segments[segment_idx]
            .terms
            .disk_cursor_p2_checked(&self.field, &self.term)
    }

    /// Visit the frequencies of a sorted batch of candidates. Batches must
    /// be disjoint and ascending. The merge has its own cursor so ordinary
    /// lookups of this term can still interleave with it.
    ///
    /// Returns false if the attested directory cannot be opened. The caller
    /// must discard the partial batch and use the ordinary checked scorer,
    /// which can fall back to verifying the full payload.
    pub fn visit_matches(
        &mut self,
        mut targets: &[u32],
        mut visit: impl FnMut(usize, u32),
    ) -> std::result::Result<bool, PostingsReadError> {
        let segments = &self.index.segments;
        let mut base = 0;
        while let Some(&first) = targets.first() {
            let idx = segments
                .partition_point(|segment| segment.doc_base <= first)
                .saturating_sub(1);
            let end = segments.get(idx + 1).map_or(targets.len(), |next| {
                targets.partition_point(|&id| id < next.doc_base)
            });
            let (local, rest) = targets.split_at(end);
            let terms = &segments[idx].terms;
            let has_unpurged_dead = self.index.has_unpurged_dead;
            let filter = has_unpurged_dead.then(|| self.index.live_filter(idx));
            let mut visit_local = |slot, freq| {
                if filter.is_none_or(|f| f.is_live(local[slot])) {
                    visit(base + slot, freq);
                }
            };
            if let Some((ids, freqs)) = self.decoded.get(&idx) {
                for_each_common_doc(local, ids, |slot, posting| {
                    visit_local(slot, freqs[posting])
                });
            } else if terms.disk_backed() {
                if self.batch_segment != Some(idx) {
                    self.clear_batch_postings();
                    match self.open_disk_cursor(idx) {
                        Ok(cursor) => self.batch_postings = cursor,
                        Err(_) => return Ok(false),
                    }
                    self.batch_segment = Some(idx);
                }
                if let Some(cursor) = &mut self.batch_postings {
                    cursor.visit_matches(local, visit_local)?;
                }
            } else if let Some(list) =
                terms.postings_with_block_metas_checked(&self.field, &self.term)?
            {
                for_each_common_doc(local, list.doc_ids(), |slot, posting| {
                    visit_local(slot, list.freqs()[posting]);
                });
            }
            base += end;
            targets = rest;
        }
        Ok(true)
    }

    /// Ascending targets reuse the current block and retain the next posting
    /// across misses. A backwards lookup reopens the cursor.
    pub fn frequency(&mut self, target: u32) -> std::result::Result<u64, PostingsReadError> {
        if self.doc_freq == 0 {
            return Ok(0);
        }
        if self.index.has_unpurged_dead && !self.index.is_live(target) {
            return Ok(0);
        }
        let segments = &self.index.segments;
        if self.segment_idx.is_none_or(|idx| {
            target < self.last_target
                || segments
                    .get(idx + 1)
                    .is_some_and(|next| target >= next.doc_base)
        }) {
            let segment_idx = segments
                .partition_point(|segment| segment.doc_base <= target)
                .saturating_sub(1);
            if self.segment_idx != Some(segment_idx) {
                self.segment_idx = None;
                self.postings = None;
            }
            let terms = &segments[segment_idx].terms;
            self.postings = if self.decoded.contains_key(&segment_idx) {
                None
            } else if terms.disk_backed() {
                match self.open_disk_cursor(segment_idx) {
                    Ok(cursor) => cursor.map(|cursor| FrequencyPostings::Disk {
                        cursor,
                        current: None,
                        exhausted: false,
                    }),
                    Err(_) => {
                        // Keep the verified full decode for later probes,
                        // including when a lookup returns to this segment.
                        if let Some(decoded) =
                            terms.decode_from_segment_checked(&self.field, &self.term)?
                        {
                            self.decoded.insert(segment_idx, decoded);
                        }
                        None
                    }
                }
            } else {
                terms
                    .postings_with_block_metas_checked(&self.field, &self.term)?
                    .map(FrequencyPostings::Ram)
            };
            self.segment_idx = Some(segment_idx);
        }
        self.last_target = target;
        match &mut self.postings {
            None => Ok(self
                .segment_idx
                .and_then(|idx| self.decoded.get(&idx))
                .map_or(0, |(ids, freqs)| frequency_in_slices(ids, freqs, target))),
            Some(FrequencyPostings::Ram(list)) => {
                Ok(frequency_in_slices(list.doc_ids(), list.freqs(), target))
            }
            Some(FrequencyPostings::Disk {
                cursor,
                current,
                exhausted,
            }) => {
                if !*exhausted && current.is_none_or(|id| id < target) {
                    *current = match cursor.advance_to_canonical(target) {
                        DiskPostingsAdvance::Found(doc_id) => Some(doc_id),
                        DiskPostingsAdvance::Exhausted => {
                            *exhausted = true;
                            None
                        }
                        DiskPostingsAdvance::Error => return Err(PostingsReadError::Corrupt),
                    };
                }
                Ok(if *current == Some(target) {
                    u64::from(cursor.freq())
                } else {
                    0
                })
            }
        }
    }
}

fn frequency_in_slices(ids: &[u32], freqs: &[u32], target: u32) -> u64 {
    ids.binary_search(&target)
        .ok()
        .map_or(0, |pos| u64::from(freqs[pos]))
}

/// Plan segments S2: resolution mode for [`DocumentIndex::maybe_flush_by_budget`]
/// and the `_refresh`-time seal. `UseEnv` (the `Default`) reads
/// [`flush_budget_bytes`] (the process-wide `SURCH_FLUSH_BUDGET_BYTES`
/// `OnceLock`) — production default. `Forced(_)` is set via
/// [`DocumentIndex::set_flush_budget_bytes_override`] so a test can pin an
/// exact budget (or force "no budget") on ONE index instance,
/// independently of the env var and of any other test in the same
/// process.
#[derive(Debug, Clone, Copy, Default)]
enum FlushBudgetOverride {
    #[default]
    UseEnv,
    Forced(Option<u64>),
}

/// Plan segments S3 (`docs/paper/design-segments-pic-borne-2026-07-05.md`,
/// merge tiered inline): resolution mode for
/// [`DocumentIndex::maybe_merge_after_seal`]. `UseEnv` (the `Default`)
/// reads [`merge_fanin_bytes`] (the process-wide `SURCH_MERGE_FANIN`
/// `OnceLock`) — production default. `Forced(_)` is set via
/// [`DocumentIndex::set_merge_fanin_override`] so a test can pin an exact
/// fan-in (or `0`, the merge-disabled reversibility flag) on ONE index
/// instance, independently of the env var and of any other test in the
/// same process — same rationale as [`FlushBudgetOverride`].
#[derive(Debug, Clone, Copy, Default)]
enum MergeFaninOverride {
    #[default]
    UseEnv,
    Forced(usize),
}

/// Plan segments S3: env-configured tiered-merge fan-in threshold, read
/// ONCE per process (mirrors [`flush_budget_bytes`]'s established
/// `OnceLock` pattern). Defaults to `8` when unset or unparseable — a
/// LogMergePolicy-style fan-in that keeps a 28M-doc corpus at a budget of
/// a few hundred MiB from accumulating 100+ segments (the design doc's
/// "sans merge, le fan-out FST × S tue la latence"). `0` disables merging
/// entirely — the S3 reversibility flag: [`DocumentIndex::maybe_merge_after_seal`]
/// is then always a no-op and `segments` only ever grows, bit-identical to
/// S2 without this feature. A `1` is treated the same as `0` (a "run" of
/// one segment is not a merge).
fn merge_fanin_bytes() -> usize {
    static FANIN: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    *FANIN.get_or_init(|| {
        std::env::var("SURCH_MERGE_FANIN")
            .ok()
            .and_then(|value| value.trim().parse::<usize>().ok())
            .unwrap_or(8)
    })
}

/// Plan segments S3b (`docs/paper/design-segments-pic-borne-2026-07-05.md`
/// §S3b, "cap de taille de tier"): resolution mode for
/// [`DocumentIndex::find_eligible_merge_run`]'s doc-count cap. `UseEnv`
/// (the `Default`) reads [`merge_max_docs`] (the process-wide
/// `SURCH_MERGE_MAX_DOCS` `OnceLock`) — production default. `Forced(_)`
/// is set via [`DocumentIndex::set_merge_max_docs_override`] so a test can
/// pin an exact cap (or `None`, "no cap") on ONE index instance,
/// independently of the env var and of any other test in the same
/// process — same rationale as [`FlushBudgetOverride`]/[`MergeFaninOverride`].
#[derive(Debug, Clone, Copy, Default)]
enum MergeMaxDocsOverride {
    #[default]
    UseEnv,
    Forced(Option<u64>),
}

/// Plan segments S3b: env-configured cap, in TOTAL DOCUMENTS, on a
/// tiered-merge run's `Σ doc_count` — read ONCE per process (mirrors
/// [`merge_fanin_bytes`]'s established `OnceLock` pattern). `None` when
/// unset, empty, `"0"`, or unparseable — the reversibility flag: with no
/// cap configured, [`DocumentIndex::find_eligible_merge_run`] never
/// rejects a run on size, bit-identical to before this feature existed.
///
/// The measured 28M@4g wall (`docs/paper/design-segments-pic-borne-2026-07-05.md`,
/// "PLANCHER 28M FINAL"): the transient `DocumentIndex::merge_segments_run`
/// builds (merged term dictionary payload, per-field `doc_len_dense`
/// concat, merged sub-field columns) before spilling scales with the
/// MERGED run's `Σ doc_count` — at the corpus's LAST tier that is the
/// whole corpus (~28M docs) by construction (the tiered policy keeps
/// merging comparably-sized runs upward with no ceiling). `Some(cap)`
/// makes [`DocumentIndex::find_eligible_merge_run`] refuse to extend a
/// candidate run past `cap` total docs, bounding that transient to
/// `O(cap)` instead of `O(corpus)` — at the cost of more, smaller final
/// segments (the read path already fans out over `Vec<Arc<Segment>>`, see
/// the design doc's "read-path multi-segment"). A segment that already
/// reached (or exceeds) the cap on its own simply stops being eligible
/// for any further run (`sizes[start] > cap` alone already fails the very
/// first `candidate_sum` check), which is the intended terminal state —
/// not a bug: a ~28M segment already discharged its whole transient once
/// and should not be re-merged into something bigger under a cap that
/// exists specifically to prevent that.
fn merge_max_docs() -> Option<u64> {
    static MAX_DOCS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MAX_DOCS.get_or_init(|| {
        std::env::var("SURCH_MERGE_MAX_DOCS")
            .ok()
            .and_then(|value| value.trim().parse::<u64>().ok())
            .filter(|&docs| docs > 0)
    })
}

/// Lot M2: resolution mode for the merge floor. `UseEnv` (the `Default`)
/// reads [`merge_floor_docs`]; `Forced(_)` is set via
/// [`DocumentIndex::set_merge_floor_docs_override`].
#[derive(Debug, Clone, Copy, Default)]
enum MergeFloorOverride {
    #[default]
    UseEnv,
    Forced(u64),
}

/// Code default for the merge floor (lot M2, `.design-review.md` §5):
/// segments under this many docs count as floor-sized in tiered-run
/// selection and trailing sub-floor segments collapse at publish
/// (merge-on-publish), keeping small indices mono-segment under
/// frequent generation publishes.
const DEFAULT_MERGE_FLOOR_DOCS: u64 = 4096;

/// Pure env-value resolution for [`merge_floor_docs`]: unset, empty, or
/// unparseable yields [`DEFAULT_MERGE_FLOOR_DOCS`]; an explicit `"0"`
/// disables the floor (the reversibility flag: run selection and
/// merge-on-publish behave exactly as before lot M2).
fn merge_floor_docs_from(value: Option<&str>) -> u64 {
    match value
        .map(str::trim)
        .and_then(|value| value.parse::<u64>().ok())
    {
        Some(docs) => docs,
        None => DEFAULT_MERGE_FLOOR_DOCS,
    }
}

/// Lot M2: env-configured merge floor in docs, read ONCE per process.
fn merge_floor_docs() -> u64 {
    static FLOOR: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *FLOOR.get_or_init(|| {
        merge_floor_docs_from(std::env::var("SURCH_MERGE_FLOOR_DOCS").ok().as_deref())
    })
}

impl Default for DocumentIndex {
    fn default() -> Self {
        Self {
            segments: vec![Arc::new(Segment::default())].into(),
            postings_builder: PostingsBuilder::new(),
            prefix_postings: Arc::default(),
            frozen_prefixes: Vec::new(),
            scroll_base: None,
            prefix_disk: None,
            terms_dirty: false,
            terms_build_count: Arc::new(AtomicU64::new(0)),
            postings_disk_enabled_override: None,
            next_doc_id_hint: 0,
            flush_budget_override: FlushBudgetOverride::UseEnv,
            merge_fanin_override: MergeFaninOverride::UseEnv,
            merge_max_docs_override: MergeMaxDocsOverride::UseEnv,
            merge_floor_override: MergeFloorOverride::UseEnv,
            merge_retry: None,
            layout_epoch: merge_lane::next_layout_epoch(),
            pending_tombstones: Arc::default(),
            has_tombstones: false,
            has_unpurged_dead: false,
            tombstone_epoch: 0,
            integrity_ledger: Arc::default(),
            has_v1_segments: false,
            has_v2_segments: false,
            #[cfg(test)]
            p2_integrity_max_bytes_override: None,
        }
    }
}

/// Code default for the flush-by-budget threshold (256 MiB), applied
/// when `SURCH_FLUSH_BUDGET_BYTES` is unset or unparseable so bounded
/// memory no longer depends on the deployment env.
const DEFAULT_FLUSH_BUDGET_BYTES: u64 = 268_435_456;

/// Pure env-value resolution for [`flush_budget_bytes`]: unset, empty,
/// or unparseable yields [`DEFAULT_FLUSH_BUDGET_BYTES`]; an explicit
/// `"0"` disables the budget (`None`, the S1 reversibility flag); any
/// other value is used as-is.
fn flush_budget_bytes_from(value: Option<&str>) -> Option<u64> {
    match value
        .map(str::trim)
        .and_then(|value| value.parse::<u64>().ok())
    {
        Some(0) => None,
        Some(bytes) => Some(bytes),
        None => Some(DEFAULT_FLUSH_BUDGET_BYTES),
    }
}

/// Plan segments S2: env-configured flush-by-budget threshold in bytes,
/// read ONCE per process (mirrors [`crate::postings::postings_disk_enabled`]'s
/// established `OnceLock` pattern). Defaults to
/// [`DEFAULT_FLUSH_BUDGET_BYTES`] (256 MiB) when unset; an explicit `"0"`
/// disables the budget — the S1 reversibility flag: with no budget,
/// [`DocumentIndex::maybe_flush_by_budget`] is always a no-op and
/// `_refresh` never seals a new segment either, so `DocumentIndex` stays
/// forever mono-segment, bit-identical to before this feature existed.
static FLUSH_FIRINGS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static FLUSH_NS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

fn flush_budget_bytes() -> Option<u64> {
    static BUDGET: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *BUDGET.get_or_init(|| {
        flush_budget_bytes_from(std::env::var("SURCH_FLUSH_BUDGET_BYTES").ok().as_deref())
    })
}

/// Plan segments **S1** (`docs/paper/design-segments-pic-borne-2026-07-05.md`):
/// an immutable-per-generation bundle of the index state that is safe to
/// seal and share. Groups exactly the four pieces of state the design
/// calls "sealed at refresh": the term dictionary (with its disk-backed
/// postings segment), the per-field BM25 length stats, the sub-field
/// projection columns, and the live-doc presence bitset.
///
/// S1 scope: `DocumentIndex` always holds `Vec<Arc<Segment>>` of length
/// EXACTLY 1 — the pure structural refactor step, bit-identical to the
/// pre-segment layout by construction (a single segment IS the whole
/// index).
///
/// Plan segments **S2**: budget-triggered flush (env
/// `SURCH_FLUSH_BUDGET_BYTES`, see [`flush_budget_bytes`]) and `_refresh`
/// can now seal the currently-active segment and APPEND a fresh one, so
/// `segments.len()` can genuinely exceed 1. Segments are always kept in
/// ascending [`Segment::doc_base`] order (only ever pushed, never
/// reordered), and each one covers a CONTIGUOUS range of GLOBAL doc_ids
/// `[doc_base, doc_base + doc_count)`. Per the design's divergence note
/// (resolved for S2): **postings keep GLOBAL doc_ids** in their FoR lists
/// (no remap needed — a segment's own postings only ever reference
/// doc_ids inside its own range, which is already true by construction),
/// while the EAGER per-doc columns (`field_stats.doc_len_dense`,
/// `subfield_values`' `SubfieldColumn.codes`, `live_docs`) are indexed
/// LOCALLY (`doc_id - doc_base`) so a late segment's dense arrays stay
/// sized to ITS OWN doc count instead of the whole corpus (the "maladie
/// B" this avoids — see the design doc's diagnostic).
#[derive(Debug, Default, Clone)]
struct Segment {
    /// Term dictionary: FST + postings (RAM or disk-backed), sealed by
    /// the last `materialize_terms` / `materialize_terms_and_finalize_postings`.
    /// Postings inside store GLOBAL doc_ids (see the struct doc above).
    pub(super) terms: TermDictionary,
    /// Per-field BM25 length stats, indexed LOCALLY (`doc_id - doc_base`
    /// — see the struct doc). Unlike `terms`, updated eagerly by every
    /// `merge_analyzed` call (never deferred behind `terms_dirty`) —
    /// moving it into `Segment` does not change when it becomes visible
    /// to readers, only where it physically lives.
    pub(super) field_stats: BTreeMap<String, FieldLengthStats>,
    /// A10 (Phase 4) write-time sub-field projections, indexed LOCALLY
    /// (see [`SubfieldColumn`]'s doc comment for the full per-doc
    /// contract, and the struct doc above for the local-indexing
    /// rationale) — unchanged behaviour otherwise, only relocated from
    /// `DocumentIndex`.
    pub(super) subfield_values: BTreeMap<String, SubfieldColumn>,
    /// Live document ids in this generation (presence bitset), indexed
    /// LOCALLY — see [`LiveDocsBitset`]'s doc comment for the encoding.
    /// Updated eagerly by `merge_analyzed`, same as `field_stats`.
    pub(super) live_docs: LiveDocsBitset,
    /// Dead documents that still affect postings and scoring statistics.
    pub(super) unpurged_dead: u32,
    /// Plan segments S2: the smallest GLOBAL doc_id this segment covers.
    /// Fixed once, at the moment the segment is created (either the
    /// first-ever segment, always `0`, or a freshly-pushed segment after
    /// a budget flush / `_refresh` seal, set to `DocumentIndex`'s
    /// `next_doc_id_hint` at that instant) — never mutated afterwards.
    /// Every eager column above is indexed by `global_doc_id - doc_base`.
    pub(super) doc_base: u32,
    /// Plan segments S2: number of doc_ids this SEALED segment covers
    /// (`next_doc_id_hint - doc_base` at the moment it was sealed).
    /// Meaningless (`0`) for the currently-active (not yet sealed)
    /// segment — nothing reads it until sealing sets it.
    pub(super) doc_count: u32,
    /// Plan segments S5c: shared, `pread`-addressed file backing every
    /// disk-spilled column of `subfield_values` (`None` while the column
    /// is being written, while `SURCH_POSTINGS_DISK` is off, or if no
    /// column of this segment was actually spilled — see
    /// [`Self::seal_subfield_columns`]). Exactly one instance per sealed
    /// segment, `Arc`-shared the same way `TermDictionary::postings_segment`
    /// is, dropped (and its tempfile removed) once no `Segment` still
    /// references it.
    pub(super) subfield_segment: Option<Arc<SubfieldSegment>>,
}

impl Segment {
    fn remove_live_document(&mut self, local_id: u32) -> bool {
        if self.live_docs.remove(local_id) {
            self.unpurged_dead += 1;
            true
        } else {
            false
        }
    }

    fn doc_span(&self, next_base: u32) -> u32 {
        if self.doc_count == 0 {
            next_base.saturating_sub(self.doc_base)
        } else {
            self.doc_count
        }
    }

    /// One segment of [`DocumentIndex::visit_term_doc_ids_checked`], dead
    /// documents included.
    fn visit_term_doc_ids_checked(
        &self,
        field: &str,
        term: &str,
        mut emit: impl FnMut(&[u32]),
    ) -> core::result::Result<(), PostingsReadError> {
        if self.terms.disk_backed() {
            return self.terms.visit_term_doc_ids_checked(field, term, emit);
        }
        let Some(list) = self.terms.postings_with_block_metas_checked(field, term)? else {
            return Ok(());
        };
        for (i, chunk) in list.doc_ids().chunks(4096).enumerate() {
            if i > 0 {
                surch_types::execution::Stage::Decode
                    .check()
                    .map_err(|_| PostingsReadError::Cancelled)?;
            }
            emit(chunk);
        }
        Ok(())
    }
}

impl Segment {
    /// Plan segments S5c (`docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §S5c): finalize (clear write-time interning, matches every other
    /// sealed segment's contract) and, best-effort, disk-back every column
    /// of `self.subfield_values` into ONE shared per-segment file.
    ///
    /// Only the ordinary seal uses this method. During merge,
    /// `merge_subfield_column_streamed` writes directly to the output.
    ///
    /// Idempotent: calling this twice on an already-sealed segment is a
    /// strict no-op — every column's `intern_index` is already empty, and
    /// the `needs_spill` gate below sees nothing left to spill, so no file
    /// is even created (a `_refresh` with no write in between must not
    /// churn a tempfile per call).
    ///
    /// A segment that ALREADY holds a `subfield_segment` file never spills
    /// again either: its spilled columns' descriptors point into THAT
    /// file, and replacing it with a fresh one would silently corrupt
    /// their offsets. (Unreachable anyway — a sealed segment never gains
    /// new column data, see [`SubfieldColumn::set`]'s guard — but the gate
    /// makes the corruption structurally impossible rather than merely
    /// unreached.)
    ///
    /// `disk_enabled == false` (the flag-off default) makes this exactly
    /// the historical `column.finalize()` loop: no file is even created,
    /// every column stays fully resident, bit-identical to before this
    /// feature existed.
    pub(super) fn seal_subfield_columns(&mut self, disk_enabled: bool) {
        let needs_spill = disk_enabled
            && self.subfield_segment.is_none()
            && self
                .subfield_values
                .values()
                .any(|column| column.disk.is_none() && !column.dict.is_empty());
        // A column the disk refuses stays resident.
        let mut store = needs_spill.then(|| SubfieldSegment::for_merge("subfields"));
        let mut any_spilled = false;
        for column in self.subfield_values.values_mut() {
            column.finalize();
            if let Some(store) = store.as_mut() {
                if column.spill(store) {
                    any_spilled = true;
                }
            }
        }
        if any_spilled {
            self.subfield_segment = store.map(SubfieldSegment::sealed);
        }
    }
}

/// Lot C Phase 1 lever 2: dense, dict-interned column backing
/// `Segment::subfield_values` for ONE qualified sub-field path
/// (`"NOM.raw"`).
///
/// Replaces `BTreeMap<u32, String>` (one B-tree node + one heap `String`
/// per doc) with:
///
/// - `dict`: the distinct values actually seen, deduplicated. French
///   surnames/prefixes are extremely repetitive, so `dict.len()` is
///   orders of magnitude smaller than the doc count.
/// - `codes`: one `u32` per `doc_id`, `u32::MAX` ([`SubfieldColumn::ABSENT`])
///   meaning "this doc has no value for this path". Grows by
///   resize-on-write exactly like `FieldLengthStats::doc_len_dense` — the
///   array is only as long as the highest `doc_id` written so far, NOT
///   bounded by the live doc count (deletes leave holes, `doc_id`s are
///   never reused, see `surch-api::InMemoryIndex::next_doc_id`).
/// - `intern_index`: write-time-only `value -> code` lookup so repeated
///   `add_documents_with_mapping*` batches within the same index
///   generation reuse the same code for a value seen before, instead of
///   re-scanning `dict` (O(1) amortized insert instead of O(dict.len())).
///   Its keys duplicate the SAME distinct strings already held by `dict`
///   (one extra small allocation per DISTINCT value, not per doc), which
///   is intentionally simple: on this workload `dict.len()` is tiny next
///   to `codes.len()`, so the duplication is noise compared to the
///   millions of eliminated per-doc `String`/B-tree-node allocations.
///
/// A doc absent from a path (parent field missing/empty for that doc)
/// MUST stay `ABSENT`, never an interned empty string — sort/agg parity
/// with the ES oracle depends on distinguishing "no value" from "empty
/// string value" (flagged in the Lot C Phase 1 lever 2 triple consensus).
///
/// Plan segments **S5c** (`docs/paper/design-segments-pic-borne-2026-07-05.md`
/// §S5c): once a segment is sealed, `dict`+`codes` are BOTH
/// `O(corpus)`-adjacent RESIDENT arrays — `codes` is genuinely `O(docs ×
/// columns)` (a dense, doc-indexed array; the "maladie B" driver this
/// whole S5 lift targets), while `dict` is `O(distinct values)`, bounded
/// by the real-world vocabulary (surnames/communes/dates saturate long
/// before the corpus does) rather than by doc count. Every real consumer
/// (`DocumentIndex::subfield_projection`'s sort/agg reader, the S3 merge)
/// reads the WHOLE column in one sequential pass, never a single random
/// `doc_id` — see the design doc's access-pattern study — so `dict` and
/// `codes` are spilled TOGETHER, in one batched `append()` per column
/// ([`Self::spill`]), rather than splitting them across two files/regions:
/// they are always consumed together, and `dict` is small enough that
/// separating it would only add bookkeeping for no query-time benefit.
/// `disk` records the resulting `pread` descriptor; `dict`/`codes` are
/// then emptied (`Vec::new()`, 0 bytes) and every read goes through
/// [`Self::materialized`] instead.
#[derive(Debug, Default, Clone)]
pub struct SubfieldColumn {
    pub(super) dict: Vec<Box<str>>,
    pub(super) codes: Vec<u32>,
    intern_index: HashMap<Box<str>, u32>,
    /// `Some(_)` once this column's `dict`+`codes` have been spilled (see
    /// [`Self::spill`]) — `None` is the flag-off default AND the state of
    /// every column still being written to (a column is only ever spilled
    /// once, at seal time, by [`Segment::seal_subfield_columns`]).
    disk: Option<SubfieldColumnDisk>,
    /// CPU lot 4a.1: the certified ordinal map of this column (code ->
    /// lexical rank), built at most once and invalidated when the segment
    /// lengths it depends on move — see
    /// [`range_ordinal`](self::range_ordinal). Shared with clones (a
    /// request snapshot reuses the map instead of rebuilding it).
    ordinal: OrdinalSlot,
    /// Extra values held in the sealed segment's postings.
    extras: ExtrasSlot,
}

/// Plan segments S5c: `pread` descriptor for one disk-spilled
/// [`SubfieldColumn`]. All fields are `u32`/`u64` SCALARS — O(1) per
/// column (a handful of `.raw`/`.norm` paths per index), never O(docs) or
/// O(distinct values): this descriptor is the ENTIRE resident cost of a
/// spilled column.
#[derive(Debug, Clone, Copy, Default)]
struct SubfieldColumnDisk {
    /// Segment-absolute byte offset of the `(dict_len + 1)`-entry `u32`
    /// LE CSR offsets table (`dict_offsets[i]..dict_offsets[i+1]` spans
    /// dict entry `i`'s bytes inside `dict_bytes`).
    dict_offsets_base: u64,
    /// Number of distinct values (`dict.len()` at spill time).
    dict_len: u32,
    /// Segment-absolute byte offset of the concatenated UTF-8 dict bytes.
    dict_bytes_base: u64,
    /// Total byte length of the concatenated dict bytes.
    dict_bytes_len: u32,
    /// Segment-absolute byte offset of the `codes` table (`codes_len` LE
    /// `u32` entries, same values `SubfieldColumn::codes` held —
    /// `ABSENT` sentinel included).
    codes_base: u64,
    /// Number of `u32` entries in the codes table (`codes.len()` at spill
    /// time).
    codes_len: u32,
}

/// A spilled sub-field column could not be read back (`pread` failure or
/// a truncated/corrupt segment file). The sort and aggregation readers
/// propagate this error, so the query side can answer an
/// Elasticsearch-shaped 500 rather than a partial 200; only
/// [`SubfieldColumn::materialized`] degrades such a column to EMPTY.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubfieldColumnReadError {
    /// Qualified sub-field path whose column failed to read (`NOM.raw`).
    pub field_path: String,
}

impl std::fmt::Display for SubfieldColumnReadError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "failed to read sub-field column [{}]",
            self.field_path
        )
    }
}

impl std::error::Error for SubfieldColumnReadError {}

/// PR #32 round 2: spilled-column reads are selective and capped. The
/// codes table is read in blocks of this many codes (64 KiB of `pread`
/// payload at most), never whole; a segment's dictionary is read whole
/// only when it is provably O(matched in the segment)
/// (`dict_len <= WHOLE_DICT_PER_LOCAL * matched + WHOLE_DICT_SLACK`),
/// otherwise only the entries of codes actually present among the
/// requested documents are read (two grouped `pread`s per distinct
/// code: its offsets pair, then its bytes).
const SELECTIVE_CODE_BLOCK_DOCS: u32 = 16_384;
const WHOLE_DICT_PER_LOCAL: usize = 4;
const WHOLE_DICT_SLACK: usize = 4_096;
/// Streaming passes pull matched ids into blocks of this size, so the
/// id buffer is O(1) however large the matched set is.
const STREAMING_ID_BLOCK: usize = 8_192;

thread_local! {
    /// Whole spilled columns read back (`read_spilled`: dict + codes)
    /// on this thread since the last take. The selective readers must
    /// leave this at zero; only the legacy whole-column consumers
    /// (the whole-index projection map, the keyword-sort snapshot)
    /// increment it.
    static SUBFIELD_WHOLE_COLUMN_READS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    /// Whole spilled dictionaries read back (`read_spilled_dict`) on
    /// this thread since the last take. A selective read of a sparse
    /// matched set against a large vocabulary must leave this at zero.
    static SUBFIELD_WHOLE_DICT_READS: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
}

/// Test hook: whole spilled columns read back on this thread since the
/// last call.
pub fn take_subfield_whole_column_reads_for_test() -> u64 {
    SUBFIELD_WHOLE_COLUMN_READS.with(|cell| cell.replace(0))
}

/// Test hook: whole spilled dictionaries read back on this thread
/// since the last call.
pub fn take_subfield_whole_dict_reads_for_test() -> u64 {
    SUBFIELD_WHOLE_DICT_READS.with(|cell| cell.replace(0))
}

fn count_whole_column_read() {
    SUBFIELD_WHOLE_COLUMN_READS.with(|cell| cell.set(cell.get().saturating_add(1)));
}

fn count_whole_dict_read() {
    SUBFIELD_WHOLE_DICT_READS.with(|cell| cell.set(cell.get().saturating_add(1)));
}

/// Selective per-segment column reader (PR #32 round 2): serves stored
/// values for requested LOCAL doc ids in ascending order without ever
/// materialising a whole spilled column. Resident columns are read
/// zero-copy in place. Spilled columns read their codes in blocks of
/// at most [`SELECTIVE_CODE_BLOCK_DOCS`] codes and resolve dictionary
/// entries either from one whole-dict read — taken only when the
/// dictionary is O(matched in this segment) by the rule on
/// [`SELECTIVE_CODE_BLOCK_DOCS`] — or per distinct present code. The
/// block and cache alive at once are therefore bounded by the block
/// size plus the distinct values of the requested documents, never by
/// the segment size. PR #32 round 3: this reader serves the SMALL
/// matched-set path only (callers gate on at most 2 048 ids); large
/// sets keep the whole-column readers below. [`SubfieldLists`] also uses
/// it at any selection size. A
/// code outside the dictionary (corrupt column) is a
/// [`SubfieldColumnReadError`], never a missing value: `ABSENT` stays
/// strictly distinct from an invalid code.
struct SelectiveSubfieldColumn<'c> {
    column: &'c SubfieldColumn,
    store: Option<&'c SubfieldSegment>,
    field_path: String,
    whole_dict: bool,
    whole_dict_loaded: Option<Vec<Box<str>>>,
    cache: HashMap<u32, Box<str>>,
    block_start: u32,
    block_bytes: Vec<u8>,
}

impl<'c> SelectiveSubfieldColumn<'c> {
    fn new(
        column: &'c SubfieldColumn,
        store: Option<&'c SubfieldSegment>,
        field_path: &str,
        matched_in_segment: usize,
    ) -> Self {
        let whole_dict = column.disk.is_some_and(|disk| {
            (disk.dict_len as usize)
                <= matched_in_segment
                    .saturating_mul(WHOLE_DICT_PER_LOCAL)
                    .saturating_add(WHOLE_DICT_SLACK)
        });
        Self {
            column,
            store,
            field_path: field_path.to_owned(),
            whole_dict,
            whole_dict_loaded: None,
            cache: HashMap::new(),
            block_start: 0,
            block_bytes: Vec::new(),
        }
    }

    fn error(&self) -> SubfieldColumnReadError {
        SubfieldColumnReadError {
            field_path: self.field_path.clone(),
        }
    }

    /// Stored value for LOCAL `local`, `None` when the document
    /// carries none (or past the codes table). Locals must arrive in
    /// ascending order for the block cache to serve them; a backwards
    /// jump simply refills the block.
    fn value_at(
        &mut self,
        local: u32,
    ) -> std::result::Result<Option<&str>, SubfieldColumnReadError> {
        let Some(code) = self.code_at(local)? else {
            return Ok(None);
        };
        self.value_for_code(code).map(Some)
    }

    /// CPU lot 4a.2: the dictionary CODE of LOCAL `local` — `None` when the
    /// document carries no value ([`SubfieldColumn::ABSENT`] or past the
    /// codes table), [`SubfieldColumnReadError`] when the stored code is
    /// outside the dictionary (corruption, never a missing value). Reads the
    /// codes region only: the ordinal restriction never needs the strings.
    fn code_at(&mut self, local: u32) -> std::result::Result<Option<u32>, SubfieldColumnReadError> {
        let Some(disk) = self.column.disk else {
            return match self.column.codes.get(local as usize) {
                Some(&code) if code != SubfieldColumn::ABSENT => {
                    if (code as usize) < self.column.dict.len() {
                        Ok(Some(code))
                    } else {
                        Err(self.error())
                    }
                }
                // No entry past the codes table, or the `ABSENT`
                // sentinel: the document carries no value.
                _ => Ok(None),
            };
        };
        if local >= disk.codes_len {
            return Ok(None);
        }
        let in_block = !self.block_bytes.is_empty()
            && local >= self.block_start
            && ((local - self.block_start) as usize) < self.block_bytes.len() / 4;
        if !in_block {
            let span = SELECTIVE_CODE_BLOCK_DOCS.min(disk.codes_len - local);
            let bytes_len = span.saturating_mul(4);
            let offset = disk
                .codes_base
                .saturating_add(u64::from(local).saturating_mul(4));
            self.block_bytes = self
                .store
                .and_then(|store| store.read(offset, bytes_len))
                .ok_or_else(|| self.error())?;
            self.block_start = local;
        }
        let at = ((local - self.block_start) * 4) as usize;
        let code = u32::from_le_bytes(
            self.block_bytes[at..at + 4]
                .try_into()
                .expect("a codes block holds whole u32 entries"),
        );
        if code == SubfieldColumn::ABSENT {
            return Ok(None);
        }
        if code >= disk.dict_len {
            // Corruption, not absence: the caller answers the typed
            // read error (the ES-shaped 500), never a missing value.
            return Err(self.error());
        }
        Ok(Some(code))
    }

    /// The dictionary value of a CODE already known to be inside the
    /// dictionary ([`Self::code_at`] validated it).
    fn value_for_code(&mut self, code: u32) -> std::result::Result<&str, SubfieldColumnReadError> {
        let Some(disk) = self.column.disk else {
            return self
                .column
                .dict
                .get(code as usize)
                .map(|value| value.as_ref())
                .ok_or_else(|| self.error());
        };
        self.dict_value(code, disk)
    }

    fn dict_value(
        &mut self,
        code: u32,
        disk: SubfieldColumnDisk,
    ) -> std::result::Result<&str, SubfieldColumnReadError> {
        if self.whole_dict {
            if self.whole_dict_loaded.is_none() {
                let dict = self
                    .store
                    .and_then(|store| SubfieldColumn::read_spilled_dict(disk, store))
                    .ok_or_else(|| self.error())?;
                self.whole_dict_loaded = Some(dict);
            }
            return self
                .whole_dict_loaded
                .as_ref()
                .expect("whole dict just loaded")
                .get(code as usize)
                .map(|value| value.as_ref())
                .ok_or_else(|| self.error());
        }
        if self.cache.contains_key(&code) {
            let value = self.cache.get(&code).expect("checked above");
            return Ok(value.as_ref());
        }
        let value = self
            .store
            .and_then(|store| SubfieldColumn::read_spilled_dict_entry(disk, store, code))
            .ok_or_else(|| self.error())?;
        self.cache.insert(code, value);
        self.cache
            .get(&code)
            .map(|value| value.as_ref())
            .ok_or_else(|| self.error())
    }
}

/// Owned once-per-request snapshot of one sub-field column (keyword-sort
/// readers only — deliberately NOT one of the selective readers below):
/// the `dict`+`codes` of every segment the request's ids reach into,
/// materialised exactly once, plus each segment's `[doc_base, end)`
/// range. Lookups borrow from the snapshot, so a chunked caller reads
/// each touched segment column once however many chunks it takes —
/// never one whole-column materialisation per chunk. Its memory bound
/// is precise: the sum of the touched segment columns themselves
/// (codes at 4 bytes per document of each touched segment, plus each
/// dictionary), held once per request per sorted clause and dropped
/// when ranking ends — independent of the chunk count, dependent on
/// the touched segment sizes. That trade (segment-sized memory for
/// zero-copy random access over every candidate, read once) is the
/// keyword-sort path's contract and is left as is (PR #32 round 3
/// leaves mixed-sort snapshots untouched); the small-set aggregation
/// and general-sort readers use the selective readers, whose memory
/// is bounded by the matched set instead.
#[derive(Debug, Clone)]
pub struct SubfieldValuesSnapshot {
    segments: Vec<(u32, u32, SubfieldColumn)>,
}

impl SubfieldValuesSnapshot {
    /// Stored value of `id` (`None` = no segment snapshot covers it, or
    /// the document carries no value).
    pub fn value_for_id(&self, id: u32) -> Option<&str> {
        let slot = self.segments.partition_point(|(base, _, _)| *base <= id);
        let (base, end, column) = self.segments.get(slot.checked_sub(1)?)?;
        if id >= *end {
            return None;
        }
        column.get(id - base)
    }
}

impl SubfieldColumn {
    /// Sentinel `codes` entry meaning "no value for this doc_id".
    pub const ABSENT: u32 = u32::MAX;

    /// Record `value` for `doc_id`, interning it into `dict` (reusing the
    /// code of an already-seen equal value). Resizes `codes` with the
    /// `ABSENT` sentinel exactly like `FieldLengthStats::record_doc_len`
    /// resizes `doc_len_dense` with `0` — every position between the
    /// previous length and `doc_id` that has no explicit `set()` call
    /// stays `ABSENT`.
    pub(super) fn set(&mut self, doc_id: u32, value: String) {
        // Plan segments S5c: writing into an already-spilled column would
        // be silently INVISIBLE to reads (`materialized` ignores the
        // resident `dict`/`codes` once `disk` is `Some`). Unreachable by
        // the same guarantee that makes `finalize()`'s intern-index drop
        // safe (the first write after ANY seal targets either a FRESH
        // active segment's brand-new column, or follows a full
        // `DocumentIndex::clear()` — see `finalize()`'s doc comment), so
        // this is a loud debug-build guard, not a release branch.
        debug_assert!(
            self.disk.is_none(),
            "SubfieldColumn::set on a disk-spilled (sealed) column — writes must \
             target the fresh active segment's own column"
        );
        let code = self.intern(value);
        let idx = doc_id as usize;
        if idx >= self.codes.len() {
            self.codes.resize(idx + 1, Self::ABSENT);
        }
        self.codes[idx] = code;
    }

    /// Returns the existing code for `value` if already interned,
    /// otherwise allocates the next code and stores `value` in `dict`
    /// (and, duplicated, as the `intern_index` key — see the struct docs).
    fn intern(&mut self, value: String) -> u32 {
        if let Some(&code) = self.intern_index.get(value.as_str()) {
            return code;
        }
        debug_assert!(
            self.dict.len() < Self::ABSENT as usize,
            "sub-field dictionary exceeded u32::MAX - 1 distinct values"
        );
        let code = self.dict.len() as u32;
        let boxed: Box<str> = value.into_boxed_str();
        self.intern_index.insert(boxed.clone(), code);
        self.dict.push(boxed);
        code
    }

    /// Stored value for `doc_id`, zero-copy borrowed from `dict`. `None`
    /// when `doc_id` is out of range or its code is the `ABSENT` sentinel.
    ///
    /// PR #32 round 3: this infallible accessor keeps main's contract — a
    /// code outside `dict` violates the column invariant (enforced at
    /// write and persist time) and panics rather than reading as a
    /// missing value. The fallible readers answer that corruption with
    /// [`SubfieldColumnReadError`] instead: the selective small-set
    /// readers check every code, and the whole-column readers surface
    /// unreadable spilled columns through `materialized_result`.
    pub fn get(&self, doc_id: u32) -> Option<&str> {
        let code = *self.codes.get(doc_id as usize)?;
        if code == Self::ABSENT {
            None
        } else {
            Some(self.dict[code as usize].as_ref())
        }
    }

    /// MVP L1c: the distinct values, indexed by code (read accessor for the
    /// aggregation doc-values path; empty on a spilled column, read it
    /// through [`DocumentIndex::for_each_subfield_value_streaming`]).
    pub fn dict(&self) -> &[Box<str>] {
        &self.dict
    }

    /// MVP L1c: one code per LOCAL doc id ([`Self::ABSENT`] = no value),
    /// as long as the highest doc id written + 1.
    pub fn codes(&self) -> &[u32] {
        &self.codes
    }

    /// `(doc_id, value)` pairs in ascending `doc_id` order, `ABSENT`
    /// entries omitted — the exact iteration contract the previous
    /// `BTreeMap<u32, String>::iter()` provided.
    pub fn iter(&self) -> impl Iterator<Item = (u32, &str)> {
        self.codes
            .iter()
            .enumerate()
            .filter(|&(_, &code)| code != Self::ABSENT)
            .map(|(idx, &code)| (idx as u32, self.dict[code as usize].as_ref()))
    }

    /// Lot C `C2` : libere `intern_index`. Provably write-only after this
    /// point (grep audit: the only reader is `intern()` itself, called
    /// exclusively from the write path `set()`/`add_documents_with_mapping*`
    /// — `get()`/`iter()` above read `dict`/`codes`, never `intern_index`).
    /// `dict`/`codes` are left untouched (still required for reads).
    ///
    /// Called once per `_refresh` (mirrors `DocumentIndex::finalize_postings`
    /// dropping the builder). A subsequent append uses a new active
    /// segment, while a rebuild clears all columns before reuse.
    ///
    /// Plan segments S2: also called when a budget flush seals the active
    /// segment (`DocumentIndex::maybe_flush_by_budget`). Safe for the
    /// same write-only reason, with an even simpler successor guarantee:
    /// the very next `set()` after a flush targets the FRESH active
    /// segment's own brand-new column (`entry(path).or_default()` on an
    /// empty map), never this sealed one — a sealed segment's columns are
    /// immutable for the rest of their life.
    ///
    /// Plan segments S5c: called from [`Segment::seal_subfield_columns`]
    /// (the single place that now seals a segment's whole
    /// `subfield_values` map), immediately before that same call
    /// best-effort attempts [`Self::spill`] — `intern_index` must already
    /// be empty by the time `spill` runs so its byte accounting
    /// (`memory_bytes`) is exact.
    fn finalize(&mut self) {
        self.intern_index = HashMap::new();
    }

    /// Plan segments S5c (`docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §S5c, following the S5a/S5b template): best-effort disk-back the
    /// WHOLE column (`dict` + `codes`) into `store` with exactly ONE
    /// `append()` call. The C0 lesson (commit `af94e52`, reverted the same
    /// day: one `pwrite` PER VALUE cost -43 % indexation throughput) is
    /// why this is called ONCE PER COLUMN, only from
    /// [`Segment::seal_subfield_columns`] at seal time — never from the
    /// write path (`merge_analyzed`/[`Self::set`]).
    ///
    /// Layout: `[dict_offsets: (dict.len()+1) × u32 LE CSR] [dict_bytes:
    /// UTF-8, concatenated] [codes: codes.len() × u32 LE]`. The three
    /// region boundaries are cheap scalars kept resident in
    /// [`SubfieldColumnDisk`] — O(columns), not O(corpus).
    ///
    /// No-op (`false`, stays fully resident) when already spilled or
    /// empty (nothing to gain — an empty column costs 0 bytes already).
    /// On an `append` failure the column ALSO stays resident: best-effort,
    /// matches `postings::persist_or_keep_term_directory`'s contract — a
    /// disk-back feature must never lose data or panic.
    fn spill(&mut self, store: &mut SubfieldSegment) -> bool {
        if self.disk.is_some() || self.dict.is_empty() {
            return false;
        }
        // The descriptor's length fields — and [`SubfieldSegment::read`]'s
        // `length` parameter — are `u32`: a column whose dict bytes,
        // offsets-table bytes (`(dict.len()+1) × 4`) or codes-table bytes
        // (`codes.len() × 4`) could not round-trip through a `u32` must
        // REFUSE to spill (stay resident, still correct) rather than
        // saturate the offsets below into a blob [`Self::read_spilled`]
        // could never read back whole. Unreachable on real corpora (a
        // segment's codes are bounded by its own doc_count, and gigabytes
        // of DISTINCT value bytes in one column dwarf every observed
        // dict), so this is a guard, not a branch that ever costs
        // anything.
        let max_u32 = u32::MAX as usize;
        let dict_total_bytes: usize = self.dict.iter().map(|value| value.len()).sum();
        if dict_total_bytes > max_u32
            || self.dict.len() >= max_u32 / 4
            || self.codes.len() > max_u32 / 4
        {
            return false;
        }
        let mut dict_offsets: Vec<u32> = Vec::with_capacity(self.dict.len() + 1);
        let mut dict_bytes: Vec<u8> = Vec::new();
        let mut offset = 0u32;
        dict_offsets.push(0);
        for value in &self.dict {
            offset = offset.saturating_add(value.len() as u32);
            dict_offsets.push(offset);
            dict_bytes.extend_from_slice(value.as_bytes());
        }
        let codes_len = self.codes.len();
        let mut blob = Vec::with_capacity(
            dict_offsets
                .len()
                .saturating_mul(4)
                .saturating_add(dict_bytes.len())
                .saturating_add(codes_len.saturating_mul(4)),
        );
        for entry in &dict_offsets {
            blob.extend_from_slice(&entry.to_le_bytes());
        }
        blob.extend_from_slice(&dict_bytes);
        for &code in &self.codes {
            blob.extend_from_slice(&code.to_le_bytes());
        }
        let Some(base) = store.append(&blob) else {
            return false;
        };
        let dict_offsets_len = (dict_offsets.len() as u64).saturating_mul(4);
        let dict_bytes_base = base.saturating_add(dict_offsets_len);
        let codes_base = dict_bytes_base.saturating_add(dict_bytes.len() as u64);
        self.disk = Some(SubfieldColumnDisk {
            dict_offsets_base: base,
            dict_len: self.dict.len() as u32,
            dict_bytes_base,
            dict_bytes_len: dict_bytes.len() as u32,
            codes_base,
            codes_len: codes_len as u32,
        });
        self.dict = Vec::new();
        self.codes = Vec::new();
        true
    }

    /// Plan segments S5c: resident-or-`pread` accessor — mirrors
    /// `postings::FieldPostings::term_entry`'s single-accessor pattern.
    /// Returns a zero-copy borrow when this column was never spilled
    /// (`disk.is_none()`: the flag-off default, or a column too small to
    /// have been spilled), otherwise reads the WHOLE `dict`+`codes` blob
    /// back with exactly THREE grouped `pread`s (offsets, dict bytes,
    /// codes — never one `pread` per value): matches the full-column-scan
    /// access pattern of every real consumer
    /// (`DocumentIndex::subfield_projection`'s sort/agg reader and the S3
    /// merge, see the design doc's §S5c access-pattern study), which all
    /// read through [`Self::materialized_result`]. Here a `pread`
    /// failure (file gone, truncated…) degrades to an EMPTY column
    /// (`Cow::Owned(SubfieldColumn::default())`) rather than panicking:
    /// kept for [`DocumentIndex::subfield_value`] and the tests only.
    /// `store` is `None` when the owning segment's file failed to
    /// open or disk-back is off, in which case a spilled column cannot
    /// legitimately exist in practice.
    fn materialized(&self, store: Option<&SubfieldSegment>) -> Cow<'_, SubfieldColumn> {
        self.materialized_result(store, "")
            .unwrap_or_else(|_| Cow::Owned(SubfieldColumn::default()))
    }

    /// Fallible counterpart of [`Self::materialized`]: a spilled column
    /// whose blob cannot be read back (no store, `pread` failure, corrupt
    /// lengths) is an [`SubfieldColumnReadError`] naming `field_path`,
    /// never a silently emptied column. A resident column never fails.
    fn materialized_result(
        &self,
        store: Option<&SubfieldSegment>,
        field_path: &str,
    ) -> std::result::Result<Cow<'_, SubfieldColumn>, SubfieldColumnReadError> {
        let Some(disk) = self.disk else {
            return Ok(Cow::Borrowed(self));
        };
        let rebuilt = store
            .and_then(|store| Self::read_spilled(disk, store))
            .ok_or_else(|| SubfieldColumnReadError {
                field_path: field_path.to_owned(),
            })?;
        Ok(Cow::Owned(rebuilt))
    }

    /// Plan segments S3b (`docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §S3b): the DICT-only half of [`Self::materialized`] — 2 grouped
    /// `pread`s (offsets, dict bytes) when spilled, skipping the
    /// potentially large codes region entirely — used by the S3b streamed
    /// merge's dict pass (`merge_subfield_column_streamed`), which needs
    /// every source's vocabulary but not yet its per-doc codes. A resident
    /// column (never spilled) returns a cheap clone of `self.dict`
    /// (already in RAM, no I/O). `None` on any I/O/decode failure — same
    /// failure contract as `read_spilled_dict`. The merge propagates it.
    fn dict_only(&self, store: Option<&SubfieldSegment>) -> Option<Vec<Box<str>>> {
        let Some(disk) = self.disk else {
            return Some(self.dict.clone());
        };
        Self::read_spilled_dict(disk, store?)
    }

    /// Plan segments S3b: the CODES-only half of [`Self::materialized`] —
    /// 1 `pread` when spilled, WITHOUT re-reading the dict header (already
    /// consumed by [`Self::dict_only`] in the streamed merge's first pass)
    /// — used by the streamed merge's codes pass. A resident column
    /// returns a cheap clone of `self.codes`. `None` on any I/O/decode
    /// failure (same rationale as `dict_only`).
    fn codes_only(&self, store: Option<&SubfieldSegment>) -> Option<Vec<u32>> {
        let Some(disk) = self.disk else {
            return Some(self.codes.clone());
        };
        Self::read_spilled_codes(disk, store?)
    }

    /// Decode a spilled column's DICT region only — factored out of
    /// [`Self::read_spilled`] so [`Self::dict_only`] can skip the codes
    /// `pread` entirely. Returns `None` on any I/O or decode failure.
    fn read_spilled_dict(
        disk: SubfieldColumnDisk,
        store: &SubfieldSegment,
    ) -> Option<Vec<Box<str>>> {
        count_whole_dict_read();
        let offsets_len = u32::try_from((u64::from(disk.dict_len) + 1).saturating_mul(4)).ok()?;
        let offsets_bytes = store.read(disk.dict_offsets_base, offsets_len)?;
        let dict_bytes = store.read(disk.dict_bytes_base, disk.dict_bytes_len)?;

        let mut offsets = Vec::with_capacity(disk.dict_len as usize + 1);
        for chunk in offsets_bytes.as_chunks::<4>().0 {
            offsets.push(u32::from_le_bytes(*chunk));
        }
        if offsets.first() != Some(&0) || offsets.last() != Some(&disk.dict_bytes_len) {
            return None;
        }
        let mut dict = Vec::with_capacity(disk.dict_len as usize);
        for window in offsets.windows(2) {
            let (start, end) = (window[0] as usize, window[1] as usize);
            let slice = dict_bytes.get(start..end)?;
            dict.push(String::from_utf8(slice.to_vec()).ok()?.into_boxed_str());
        }
        Some(dict)
    }

    /// Decode a spilled column's CODES region only — factored out of
    /// [`Self::read_spilled`] so [`Self::codes_only`] can skip the dict
    /// `pread`s entirely. Returns `None` on any I/O or decode failure.
    fn read_spilled_codes(disk: SubfieldColumnDisk, store: &SubfieldSegment) -> Option<Vec<u32>> {
        let codes_bytes = store.read(disk.codes_base, disk.codes_len.checked_mul(4)?)?;
        let mut codes = Vec::with_capacity(disk.codes_len as usize);
        for chunk in codes_bytes.as_chunks::<4>().0 {
            codes.push(u32::from_le_bytes(*chunk));
        }
        Some(codes)
    }

    /// Decode a spilled column's blob back into an owned, fully resident
    /// [`SubfieldColumn`] (`disk: None`) — the inverse of [`Self::spill`].
    /// Returns `None` on any I/O or decode failure (truncated file,
    /// corrupt length…), letting the caller fall back to an empty column
    /// rather than panicking.
    /// Decode ONE spilled dictionary entry (`code`, already validated
    /// `< dict_len` by the caller) with two grouped `pread`s: the
    /// `[offsets[code], offsets[code + 1]]` pair, then the entry bytes.
    /// `None` on any I/O or decode failure (truncated file, offsets
    /// outside the dict bytes, invalid UTF-8).
    fn read_spilled_dict_entry(
        disk: SubfieldColumnDisk,
        store: &SubfieldSegment,
        code: u32,
    ) -> Option<Box<str>> {
        let offsets = store.read(
            disk.dict_offsets_base
                .saturating_add(u64::from(code).saturating_mul(4)),
            8,
        )?;
        let start = u32::from_le_bytes(offsets[0..4].try_into().ok()?) as usize;
        let end = u32::from_le_bytes(offsets[4..8].try_into().ok()?) as usize;
        if start > end || end > disk.dict_bytes_len as usize {
            return None;
        }
        let bytes = store.read(
            disk.dict_bytes_base.saturating_add(start as u64),
            u32::try_from(end - start).ok()?,
        )?;
        String::from_utf8(bytes).ok().map(String::into_boxed_str)
    }

    fn read_spilled(disk: SubfieldColumnDisk, store: &SubfieldSegment) -> Option<SubfieldColumn> {
        count_whole_column_read();
        let dict = Self::read_spilled_dict(disk, store)?;
        let codes = Self::read_spilled_codes(disk, store)?;
        Some(SubfieldColumn {
            dict,
            codes,
            intern_index: HashMap::new(),
            disk: None,
            ordinal: OrdinalSlot::default(),
            extras: ExtrasSlot::default(),
        })
    }

    /// Lot C Phase 1 lever 2 memory accounting: approximate heap bytes
    /// held by this column, for [`crate::memory::document_index_memory_usage`].
    /// `dict`: one `Box<str>` fat-pointer header (16 B on 64-bit) + UTF-8
    /// bytes per DISTINCT value. `codes`: 4 B per `doc_id` slot (dense,
    /// includes `ABSENT` holes — same accounting convention as
    /// `field_stats_bytes` counting the full `doc_len_dense` slice).
    /// `intern_index`: duplicate `Box<str>` keys over the same distinct
    /// values as `dict`, plus a conservative per-entry hash-table
    /// overhead — bounded by `dict.len()`, negligible next to `codes`.
    ///
    /// Plan segments S5c: `dict`/`codes`/`intern_index` are all empty once
    /// [`Self::spill`] succeeded, so this naturally reads ~0 for a spilled
    /// column (just the tiny [`SubfieldColumnDisk`] descriptor, added
    /// explicitly below for an exact count) — no separate branch needed.
    ///
    /// CPU lot 4a review (P2): the cached ordinal map
    /// (`range_ordinal::RangeOrdinalMap`, two `u32` per distinct value) is
    /// resident memory this column pins for an index that answered a
    /// restricted `range`, so it is counted too — a gauge that ignored it
    /// would under-report by 8 B per distinct value, per segment and field.
    pub fn memory_bytes(&self) -> u64 {
        let box_str_header = std::mem::size_of::<Box<str>>() as u64;
        let dict_bytes: u64 = self
            .dict
            .iter()
            .map(|value| box_str_header + value.len() as u64)
            .sum();
        let codes_bytes = self.codes.len() as u64 * std::mem::size_of::<u32>() as u64;
        // Conservative per-entry overhead for the `HashMap` bucket
        // metadata (hash + control byte + pointer-sized slack), on top of
        // the duplicated `Box<str>` key.
        let intern_entry_overhead = box_str_header + std::mem::size_of::<u32>() as u64 + 16;
        let intern_bytes: u64 = self
            .intern_index
            .keys()
            .map(|value| intern_entry_overhead + value.len() as u64)
            .sum();
        let disk_descriptor_bytes = if self.disk.is_some() {
            std::mem::size_of::<SubfieldColumnDisk>() as u64
        } else {
            0
        };
        dict_bytes
            + codes_bytes
            + intern_bytes
            + disk_descriptor_bytes
            + self.ordinal_map_bytes()
            + self.extras_bytes()
    }
}

/// Lucene-compatible 1-byte length quantization used by [`FieldLengthStats`]
/// to store the per-doc field length the BM25 scorer reads. Bit-identical
/// mirror of `surch_search::small_float`; the canonical reference, full
/// test vectors and documentation live there. We duplicate the encoder
/// here only because `surch-search` already depends on `surch-index`
/// (cannot import upward); a CI parity test
/// (`crates/surch-search/tests/small_float_parity.rs`) asserts the two
/// implementations produce byte-identical output for every input the
/// indexer can record.
mod small_float {
    /// Lucene `NUM_FREE_VALUES = 255 - longToInt4(Integer.MAX_VALUE) = 24`.
    /// Inputs strictly below this round-trip lossless.
    const NUM_FREE_VALUES: u32 = 24;

    #[inline]
    fn long_to_int4(value: u64) -> u32 {
        let num_bits = 64 - value.leading_zeros();
        if num_bits < 4 {
            return value as u32;
        }
        let shift = num_bits - 4;
        let mantissa = (value >> shift) as u32 & 0x07;
        let exponent = shift + 1;
        mantissa | (exponent << 3)
    }

    #[inline]
    fn int4_to_long(encoded: u32) -> u64 {
        let bits = (encoded & 0x07) as u64;
        let exp = encoded >> 3;
        if exp == 0 {
            bits
        } else {
            (bits | 0x08) << (exp - 1)
        }
    }

    #[inline]
    pub(super) fn int_to_byte4(value: u32) -> u8 {
        if value < NUM_FREE_VALUES {
            return value as u8;
        }
        let offset = (value - NUM_FREE_VALUES) as u64;
        let encoded = long_to_int4(offset);
        (NUM_FREE_VALUES + encoded) as u8
    }

    #[inline]
    pub(super) fn byte4_to_int(byte: u8) -> u32 {
        let i = byte as u32;
        if i < NUM_FREE_VALUES {
            return i;
        }
        let decoded = NUM_FREE_VALUES as u64 + int4_to_long(i - NUM_FREE_VALUES);
        decoded.min(u32::MAX as u64) as u32
    }
}

/// Per-field length statistics recorded during analysis for BM25 norms.
///
/// `doc_len_dense` is indexed directly by internal `doc_id` (which is dense:
/// `0..n`), with `0` as the "absent" sentinel — a real recorded `doc_len`
/// always quantizes to a non-zero byte (`record_doc_len` skips `0` raw
/// lengths and `int_to_byte4(1) = 1`).
///
/// Each entry is a **Lucene `SmallFloat`-quantized 1-byte length** (mirrors
/// `BM25Similarity.computeNorm`), not the raw token count. This:
///
/// 1. closes the TREC-COVID NDCG@10 parity gap (Surch 0.4750 → ≥ 0.4902 OS,
///    see `docs/paper/ndcg-trec-covid-rootcause-22.md` #22 — the gap is
///    entirely caused by Surch scoring with exact `doc_len` while Lucene
///    scored with the quantized bucket, so the top-K ordering inside the
///    same candidate set diverged);
/// 2. cuts `field_stats_bytes` from 8 B/doc to 1 B/doc — ~65 MiB freed on
///    the deces 1.36 M × ~6 indexed fields corpus, half of the
///    `field_stats` memory ledger.
///
/// `total_terms` continues to track the **raw** sum (so `avg_doc_len`
/// matches Lucene's `CollectionStatistics.sumTotalTermFreq / docCount`,
/// which is unaffected by per-doc quantization).
///
/// `doc_len(doc_id)` returns the quantized-then-reconstructed length —
/// the same value Lucene feeds to BM25 — so callers see the SAME number
/// Lucene would on the same input. Same for `min_doc_len()`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct FieldLengthStats {
    pub doc_count: u64,
    pub total_terms: u64,
    /// One byte per `doc_id`, `0` = absent, otherwise the Lucene
    /// `SmallFloat` encoded length (see [`small_float`]).
    pub(super) doc_len_dense: Vec<u8>,
    /// Smallest **reconstructed** `doc_len` (`0` = none), maintained
    /// incrementally so the WAND block-max upper bound does not re-scan
    /// the whole dense slice per query. Kept in the same domain as
    /// `doc_len(doc_id)` so the scorer can feed it directly to
    /// `Bm25TermScorer::score`.
    pub(super) min_doc_len: u64,
}

impl FieldLengthStats {
    pub(super) fn record_doc_len(&mut self, doc_id: u32, doc_len: u64, norms_enabled: bool) {
        if doc_len == 0 {
            return;
        }
        if !norms_enabled {
            // L7: no per-doc norm, but `sumTotalTermFreq` still feeds
            // Lucene's `avgFieldLength` (`LENGTH_TABLE[1] / avgdl` in the
            // norm cache). For keyword fields (`IndexOptions.DOCS`) Lucene
            // reports `sumTotalTermFreq == sumDocFreq`; `analyze_document`
            // emits `doc_len` as the distinct-term count per document, so
            // repeated values (including normalized-form collisions)
            // count once here.
            self.doc_count += 1;
            self.total_terms += doc_len;
            return;
        }
        let idx = doc_id as usize;
        if idx >= self.doc_len_dense.len() {
            self.doc_len_dense.resize(idx + 1, 0);
        }
        // Saturate the raw length into the `u32` domain the Lucene
        // encoder expects — field lengths are bounded by token counts
        // in a single doc, which never approach `u32::MAX` in
        // practice; saturation is a defensive no-op that keeps the
        // function infallible.
        let raw = doc_len.min(u32::MAX as u64) as u32;
        let encoded = small_float::int_to_byte4(raw);
        let previous_byte = self.doc_len_dense[idx];
        let previous_reconstructed = if previous_byte == 0 {
            0
        } else {
            small_float::byte4_to_int(previous_byte) as u64
        };
        if previous_byte != 0 {
            // We do not store the raw `doc_len` (only the quantized
            // byte), so on the rare in-place overwrite path we
            // subtract the reconstructed bucket length. The bulk-load
            // path never overwrites (each `doc_id` is recorded once,
            // `previous_byte` is `0`), so this branch is dead in
            // production. On the rare update path the drift is
            // bounded by one bucket of quantization error on a single
            // doc — negligible vs `total_terms` of the whole corpus.
            self.total_terms = self.total_terms.saturating_sub(previous_reconstructed);
        } else {
            self.doc_count += 1;
        }
        self.doc_len_dense[idx] = encoded;
        self.total_terms += doc_len;
        let reconstructed = small_float::byte4_to_int(encoded) as u64;
        // Maintain the running minimum on the reconstructed (Lucene-
        // bucketed) length, so it matches the value `doc_len(doc_id)`
        // returns and the scorer consumes directly. The common path
        // (lower minimum, or first record) is O(1); the rare overwrite
        // that RAISES the minimum forces a recompute scan.
        if self.min_doc_len == 0 || reconstructed < self.min_doc_len {
            self.min_doc_len = reconstructed;
        } else if previous_reconstructed == self.min_doc_len
            && reconstructed > previous_reconstructed
        {
            self.min_doc_len = self
                .doc_len_dense
                .iter()
                .copied()
                .filter(|&byte| byte > 0)
                .map(|byte| small_float::byte4_to_int(byte) as u64)
                .min()
                .unwrap_or(0);
        }
    }

    pub fn avg_doc_len(&self) -> Option<f64> {
        (self.doc_count > 0 && self.total_terms > 0)
            .then(|| self.total_terms as f64 / self.doc_count as f64)
    }

    /// The smallest reconstructed `doc_len` (Lucene quantized, O(1)
    /// lookup), or `None` when no length was recorded (e.g. norms
    /// disabled).
    pub fn min_doc_len(&self) -> Option<u64> {
        (self.min_doc_len > 0).then_some(self.min_doc_len)
    }

    /// Lucene-quantized `doc_len` for `doc_id`, or `None` when no
    /// length was recorded. Same value `BM25Similarity` would feed its
    /// scoring formula on the same input.
    pub fn doc_len(&self, doc_id: u32) -> Option<u64> {
        self.doc_len_dense
            .get(doc_id as usize)
            .copied()
            .filter(|&byte| byte > 0)
            .map(|byte| small_float::byte4_to_int(byte) as u64)
    }

    /// The dense per-`doc_id` quantized length byte slice (`0` =
    /// absent), for zero-copy consumption by the scoring context.
    /// Indexed by `doc_id`. Each byte is the Lucene `SmallFloat`
    /// encoding; callers must reconstruct via
    /// [`decode_doc_len_byte`] before feeding it to BM25.
    pub fn doc_len_dense(&self) -> &[u8] {
        &self.doc_len_dense
    }
}

/// Decode a single `doc_len_dense` byte to its reconstructed Lucene
/// `SmallFloat` length. Returns `0` when the byte is `0` (absent),
/// otherwise the same value `doc_len(doc_id)` would return.
#[inline]
pub fn decode_doc_len_byte(byte: u8) -> u64 {
    if byte == 0 {
        0
    } else {
        small_float::byte4_to_int(byte) as u64
    }
}

/// Plan segments S1: `Σ`-aggregated BM25 length stats for one field,
/// across every sealed segment — see
/// [`DocumentIndex::field_stats_aggregated`]. `doc_count`/`total_terms`
/// are the raw sums (same domain as [`FieldLengthStats::doc_count`] /
/// `total_terms`); [`Self::avg_doc_len`] reproduces
/// [`FieldLengthStats::avg_doc_len`]'s exact formula (`total_terms as
/// f64 / doc_count as f64`, same guard), just fed the summed inputs —
/// with one segment the sum is a no-op, so the division is the SAME
/// single floating-point operation, bit-for-bit.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AggregatedFieldStats {
    pub doc_count: u64,
    pub total_terms: u64,
    /// `0` means "no segment recorded a length" (norms disabled or no
    /// docs), mirroring [`FieldLengthStats::min_doc_len`]'s sentinel.
    pub min_doc_len: u64,
}

impl AggregatedFieldStats {
    /// Same formula and guard as [`FieldLengthStats::avg_doc_len`]:
    /// `None` unless both the doc count and the term count are
    /// positive.
    pub fn avg_doc_len(&self) -> Option<f64> {
        (self.doc_count > 0 && self.total_terms > 0)
            .then(|| self.total_terms as f64 / self.doc_count as f64)
    }

    /// `None` when no segment ever recorded a length (mirrors
    /// [`FieldLengthStats::min_doc_len`]).
    pub fn min_doc_len(&self) -> Option<u64> {
        (self.min_doc_len > 0).then_some(self.min_doc_len)
    }
}

impl DocumentIndex {
    fn p2_integrity_max_bytes(&self) -> u64 {
        #[cfg(test)]
        if let Some(max_bytes) = self.p2_integrity_max_bytes_override {
            return max_bytes;
        }
        P2_INTEGRITY_MAX_BYTES
    }

    /// Réserve au segment reconstruit la part encore libre du plafond P3
    /// global. Les segments remplacés sont exclus : leurs digests tombent au
    /// moment où le nouveau dictionnaire atomique prend leur place. Ce que les
    /// constructions en cours ont réservé n'est plus libre.
    fn p2_integrity_budget_excluding(&self, excluded: std::ops::Range<usize>) -> u64 {
        let used = self
            .segments
            .iter()
            .enumerate()
            .filter(|(index, _)| !excluded.contains(index))
            .map(|(_, segment)| segment.terms.p2_integrity_metrics().integrity_bytes)
            .fold(0u64, u64::saturating_add);
        self.p2_integrity_max_bytes()
            .saturating_sub(used)
            .saturating_sub(self.integrity_ledger.reserved())
    }

    #[cfg(test)]
    fn set_p2_integrity_max_bytes_for_test(&mut self, max_bytes: u64) {
        self.p2_integrity_max_bytes_override = Some(max_bytes);
    }

    pub fn new() -> Self {
        Self::default()
    }

    /// Plan segments S2: read-only handle on `segments[0]`. Valid ONLY
    /// when the caller has already established `segments.len() == 1`
    /// (e.g. via [`Self::segment_count`] or the multi-segment-aware
    /// [`Self::postings_disk_backed`] returning `false`) — every method
    /// below that still routes through this accessor (`terms`,
    /// `postings`, `block_metas`, `postings_with_block_metas`,
    /// `disk_cursor`, `field_stats`) is ITSELF only ever called from such
    /// a single-segment-gated call site (see the design's S2 read-path
    /// note), so `segments[0]` and "the only segment" coincide there.
    /// With budget flush unset (the S1 reversibility flag) that is
    /// unconditionally true forever — bit-identical to S1.
    fn segment(&self) -> &Segment {
        &self.segments[0]
    }

    /// Plan segments S2: mutable handle on the CURRENTLY ACTIVE segment
    /// — the one eager writes (`merge_analyzed`) and the next
    /// `materialize_terms*` target — which is always `segments.last()`.
    /// Scroll readers share only sealed segments. A writer either starts
    /// a private active segment or replaces the list before a rebuild.
    fn segment_mut(&mut self) -> &mut Segment {
        Arc::make_mut(
            self.segments
                .last_mut()
                .expect("DocumentIndex always holds at least one segment"),
        )
    }

    /// Plan segments S2: number of sealed/active segments currently held.
    /// Without a flush budget this stays at one unless a writer has
    /// appended beside a pinned scroll generation.
    pub fn segment_count(&self) -> usize {
        self.segments.len()
    }

    /// Lot M2: number of segments holding data — the raw count minus
    /// the trailing empty active segment the generation publish path
    /// maintains (`doc_count == 0`, no live docs). A fresh or
    /// never-written index still reports `1` (its sole segment).
    pub fn data_segment_count(&self) -> usize {
        let mut count = self.segments.len();
        if count > 1 {
            if let Some(last) = self.segments.last() {
                if last.doc_count == 0 && last.live_docs.is_empty() {
                    count -= 1;
                }
            }
        }
        count
    }

    /// Plan segments S2: read-only handle on the currently active
    /// (last) segment — the immutable counterpart of [`Self::segment_mut`].
    fn active_segment(&self) -> &Segment {
        self.segments
            .last()
            .expect("DocumentIndex always holds at least one segment")
    }

    /// Plan segments S2: per-index override for the flush-by-budget
    /// threshold — see [`FlushBudgetOverride`]. MUST be called before any
    /// document is indexed to take effect deterministically (mirrors
    /// [`Self::set_postings_disk_enabled`]'s contract). `None` forces "no
    /// budget" (mono-segment) regardless of the env var; `Some(bytes)`
    /// forces that exact budget.
    pub fn set_flush_budget_bytes_override(&mut self, budget: Option<u64>) {
        self.flush_budget_override = FlushBudgetOverride::Forced(budget);
    }

    /// Plan segments S2: the flush-by-budget threshold this index should
    /// use right now — the per-index override if one was set, otherwise
    /// the process-wide [`flush_budget_bytes`] env var.
    fn resolved_flush_budget_bytes(&self) -> Option<u64> {
        match self.flush_budget_override {
            FlushBudgetOverride::UseEnv => flush_budget_bytes(),
            FlushBudgetOverride::Forced(budget) => budget,
        }
    }

    /// Plan segments S3: per-index override for the tiered-merge fan-in —
    /// see [`MergeFaninOverride`]. MUST be called before any document is
    /// indexed to take effect deterministically (mirrors
    /// [`Self::set_flush_budget_bytes_override`]'s contract). `0` forces
    /// "merge disabled" regardless of the env var; any other value forces
    /// that exact fan-in.
    /// Fuzzy union lot: turns the merged fuzzy dictionary on or off for
    /// this index with explicit byte budgets, bypassing `SURCH_FUZZY_UNION*`
    /// (tests). `None` restores the env.
    #[doc(hidden)]
    pub fn set_fuzzy_union_override(&mut self, value: Option<(bool, usize, usize)>) {
        self.segments
            .set_union_override(value.map(|(enabled, max_field, max_total)| {
                (
                    enabled,
                    segment_list::UnionBudget {
                        max_field,
                        max_total,
                    },
                )
            }));
    }

    pub fn set_merge_fanin_override(&mut self, fanin: usize) {
        self.merge_fanin_override = MergeFaninOverride::Forced(fanin);
    }

    /// Plan segments S3: the tiered-merge fan-in this index should use
    /// right now — the per-index override if one was set, otherwise the
    /// process-wide [`merge_fanin_bytes`] env var.
    fn resolved_merge_fanin(&self) -> usize {
        match self.merge_fanin_override {
            MergeFaninOverride::UseEnv => merge_fanin_bytes(),
            MergeFaninOverride::Forced(fanin) => fanin,
        }
    }

    /// Plan segments S3b: per-index override for the tiered-merge doc-count
    /// cap — see [`MergeMaxDocsOverride`]. MUST be called before any
    /// document is indexed to take effect deterministically (mirrors
    /// [`Self::set_flush_budget_bytes_override`]'s contract). `None` forces
    /// "no cap" regardless of the env var; `Some(docs)` forces that exact
    /// cap.
    pub fn set_merge_max_docs_override(&mut self, max_docs: Option<u64>) {
        self.merge_max_docs_override = MergeMaxDocsOverride::Forced(max_docs);
    }

    /// Plan segments S3b: the tiered-merge doc-count cap this index should
    /// use right now — the per-index override if one was set, otherwise
    /// the process-wide [`merge_max_docs`] env var.
    fn resolved_merge_max_docs(&self) -> Option<u64> {
        match self.merge_max_docs_override {
            MergeMaxDocsOverride::UseEnv => merge_max_docs(),
            MergeMaxDocsOverride::Forced(max_docs) => max_docs,
        }
    }

    /// Lot M2: pin the merge floor on ONE index instance (`0` disables
    /// it), independently of the process-wide env var. Same rationale as
    /// [`Self::set_merge_max_docs_override`].
    pub fn set_merge_floor_docs_override(&mut self, floor_docs: u64) {
        self.merge_floor_override = MergeFloorOverride::Forced(floor_docs);
    }

    /// Lot M2: the merge floor in docs this index should use right now.
    fn resolved_merge_floor_docs(&self) -> u64 {
        match self.merge_floor_override {
            MergeFloorOverride::UseEnv => merge_floor_docs(),
            MergeFloorOverride::Forced(floor_docs) => floor_docs,
        }
    }

    /// Plan segments S2: materialize the active segment's pending
    /// `postings_builder`/sub-field-intern state IN PLACE — byte-for-byte
    /// the work [`Self::materialize_terms_and_finalize_postings`] always
    /// did before this refactor, just factored out so both the budget
    /// check and the `_refresh` path can share it without duplicating the
    /// no-clone builder move.
    fn materialize_active_segment_terms(&mut self) {
        // Plan segments S5c: resolved once, unconditionally — `terms`'s
        // disk mode and `subfield_values`' disk-back share the SAME
        // process flag (`SURCH_POSTINGS_DISK`, no new knob), so both
        // producers of a sealed segment must agree on it regardless of
        // which `if` branch below actually rebuilds `terms`.
        let disk_enabled = self.resolved_postings_disk_enabled();
        if self.terms_dirty {
            let active = self.segments.len() - 1;
            let p2_integrity_budget = self.p2_integrity_budget_excluding(active..active + 1);
            let builder = std::mem::replace(&mut self.postings_builder, PostingsBuilder::new());
            let new_terms = builder
                .build_with_disk_flag_and_p2_integrity_limit(disk_enabled, p2_integrity_budget);
            self.segment_mut().terms = new_terms;
            self.terms_dirty = false;
            self.terms_build_count.fetch_add(1, Ordering::Relaxed);
        } else {
            self.postings_builder = PostingsBuilder::new();
        }
        self.segment_mut().seal_subfield_columns(disk_enabled);
    }

    /// Plan segments S2: if the active segment actually holds at least
    /// one document (`next_doc_id_hint > active.doc_base` — a freshly
    /// sealed-and-replaced segment starts empty, so re-sealing it again
    /// with nothing written in between would be a wasted no-op entry),
    /// stamp its final `doc_count` and APPEND a fresh, empty `Segment` to
    /// `self.segments`, which becomes the new active one. Must be called
    /// AFTER [`Self::materialize_active_segment_terms`] so the
    /// about-to-be-former-active segment's `terms`/`subfield_values` are
    /// already sealed.
    fn start_new_active_segment_if_nonempty(&mut self) {
        let active_doc_base = self.active_segment().doc_base;
        if self.next_doc_id_hint <= active_doc_base {
            return;
        }
        self.segment_mut().doc_count = self.next_doc_id_hint - active_doc_base;
        self.segments.push(Arc::new(Segment {
            doc_base: self.next_doc_id_hint,
            ..Segment::default()
        }));
    }

    /// Plan segments S3 (`docs/paper/design-segments-pic-borne-2026-07-05.md`,
    /// "merge tiered inline sur runs adjacents"): after a seal has just
    /// appended a fresh sealed segment (`start_new_active_segment_if_nonempty`),
    /// repeatedly find and merge the longest eligible run of ADJACENT,
    /// comparably-sized SEALED segments — never the currently-active
    /// (last, still-being-written) one — until none remains. Merges can
    /// cascade: a freshly-merged segment becomes a candidate for the next
    /// tier up on a LATER call (each call only merges runs that exist
    /// RIGHT NOW; a merge changes segment sizes, so the search restarts
    /// from scratch after every merge inside the `while` loop below).
    ///
    /// No-op — and therefore free, a single `OnceLock`/override read plus
    /// an O(sealed segments) scan that finds nothing — when the resolved
    /// fan-in is `< 2` (`SURCH_MERGE_FANIN=0`, the S3 reversibility flag,
    /// or a forced `1`, which is not a merge). With budget flush unset
    /// (S1/S2 reversibility) `segments.len()` never exceeds 1, so there is
    /// never more than zero sealed segments to consider either way.
    fn maybe_merge_after_seal(&mut self) -> MergeResult<()> {
        if self.merge_fanin_due() < 2 {
            return self
                .merge_retry
                .as_ref()
                .map_or(Ok(()), |retry| Err(retry.error.clone()));
        }
        if let Some(retry) = &self.merge_retry {
            if retry.deferred() {
                return Err(retry.error.clone());
            }
        }
        // Keep only Arc handles. A later failure in a cascade also rolls
        // back the earlier splices, without cloning the postings builder.
        let mut original = None;
        let mut merged_ranges: Vec<(u32, u32)> = Vec::new();
        while let Some((start, end)) = self.tiered_run_due() {
            let inputs = original.get_or_insert_with(|| self.segments.clone());
            match self.merge_segments_run(start, end) {
                Ok(range) => merged_ranges.push(range),
                Err(error) => {
                    self.segments = std::mem::take(inputs);
                    self.defer_merge(&error);
                    return Err(error);
                }
            }
        }
        // Only clear overlay bits once the entire cascade has succeeded, so a
        // rollback retains every tombstone against the unmerged segments.
        self.clear_merged_tombstones(&merged_ranges);
        self.merge_retry = None;
        Ok(())
    }

    /// First segment merges may take. The one before it, if any, comes from a
    /// file written before segments recorded their size: it stays apart.
    ///
    /// Scrolls need no protection here. A scroll pins the whole index: merging
    /// replaces segments in another list than its own.
    fn first_mergeable(&self) -> usize {
        self.scroll_base.unwrap_or(0)
    }

    fn merge_fanin_due(&self) -> usize {
        match self.resolved_merge_fanin() {
            0 | 1 if self.scroll_base.is_some() => usize::MAX,
            fanin => fanin,
        }
    }

    /// The run the tiered policy merges next.
    fn tiered_run_due(&self) -> Option<(usize, usize)> {
        let (first, fanin) = (self.first_mergeable(), self.merge_fanin_due());
        if fanin < 2 {
            return None;
        }
        let max_docs = self.resolved_merge_max_docs();
        self.find_eligible_merge_run(first, fanin, max_docs, self.resolved_merge_floor_docs())
            .or_else(|| self.scroll_overflow_run(max_docs))
    }

    // Tier ratios can leave no eligible run beside the unstamped base: then
    // merge the cheapest pair.
    fn scroll_overflow_run(&self, max_docs: Option<u64>) -> Option<(usize, usize)> {
        let base = self.scroll_base?;
        let end = self.segments.len() - 1;
        if end <= base + MAX_SCROLL_LAYERS {
            return None;
        }
        (base..end - 1)
            .map(|i| {
                (
                    i,
                    u64::from(self.segments[i].doc_count)
                        + u64::from(self.segments[i + 1].doc_count),
                )
            })
            // A tier limit is a preference here. If no pair fits, the
            // hard fan-out limit wins. Never merge the base.
            .min_by_key(|&(_, docs)| (max_docs.is_some_and(|cap| docs > cap), docs))
            .map(|(i, _)| (i, i + 2))
    }

    /// A failed compaction must be retried before committing a generation.
    pub fn merge_pending(&self) -> bool {
        self.merge_retry.is_some()
    }

    /// Why [`Self::merge_pending`] holds.
    pub fn merge_failure(&self) -> Option<&MergeError> {
        self.merge_retry.as_ref().map(|retry| &retry.error)
    }

    /// Plan segments S3: the longest run of ADJACENT, comparably-sized
    /// SEALED segments (`self.segments[..len-1]` — the last entry is
    /// always the currently-active, not-yet-sealed segment, see
    /// [`Self::active_segment`]) whose length is `>= fanin`, as a
    /// half-open `[start, end)` index range. "Comparably-sized" (the
    /// design doc's LogMergePolicy-style policy): every segment's
    /// `doc_count` inside the run stays within ~10x of the run's smallest
    /// — tracked incrementally as a running `(min, max)` over `doc_count`
    /// while extending a candidate run rightward. Ties (same longest
    /// length) are broken leftmost. Returns `None` when no eligible run
    /// exists (including the trivial "fewer than `fanin` sealed segments
    /// at all" case).
    ///
    /// Plan segments S3b (`docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §S3b, "cap de taille de tier"): `max_docs` (when `Some`, from
    /// [`Self::resolved_merge_max_docs`]) ALSO bounds the running `Σ
    /// doc_count` of a candidate run — extension stops the moment the NEXT
    /// segment would push the run's total past the cap, exactly like the
    /// existing size-ratio bound above (same `while` loop, one more early
    /// `break`). This bounds [`Self::merge_segments_run`]'s transient (the
    /// merged term dictionary/field-stats/sub-field columns it builds
    /// before spilling) to `O(cap)` instead of `O(corpus)` at the
    /// corpus's last tier — the measured 28M@4g wall (design doc,
    /// "PLANCHER 28M FINAL"). `None` (the default, unset env) preserves
    /// the pre-S3b behaviour exactly (no size ceiling, only the ratio
    /// bound).
    fn find_eligible_merge_run(
        &self,
        first: usize,
        fanin: usize,
        max_docs: Option<u64>,
        floor_docs: u64,
    ) -> Option<(usize, usize)> {
        /// Segments inside an eligible run must stay within this ratio of
        /// the run's smallest `doc_count` — the design doc's "~10×".
        const SIZE_RATIO: u64 = 10;

        let sealed_end = self.segments.len().saturating_sub(1);
        if sealed_end.saturating_sub(first) < fanin {
            return None;
        }
        let sizes: Vec<u64> = self.segments[..sealed_end]
            .iter()
            .map(|s| u64::from(s.doc_count))
            .collect();
        // Lot M2 merge floor: sub-floor segments count as floor-sized
        // for the size-ratio test only; the `max_docs` cap below still
        // bounds the run's ACTUAL merged doc count (its transient).
        let effective = |docs: u64| docs.max(floor_docs);

        let mut best: Option<(usize, usize)> = None;
        for start in first..sizes.len() {
            let mut end = start + 1;
            let mut run_min = effective(sizes[start]);
            let mut run_max = effective(sizes[start]);
            let mut run_sum = sizes[start];
            while end < sizes.len() {
                let candidate_min = run_min.min(effective(sizes[end]));
                let candidate_max = run_max.max(effective(sizes[end]));
                if candidate_max > candidate_min.saturating_mul(SIZE_RATIO) {
                    break;
                }
                let candidate_sum = run_sum.saturating_add(sizes[end]);
                if let Some(cap) = max_docs {
                    if candidate_sum > cap {
                        break;
                    }
                }
                run_min = candidate_min;
                run_max = candidate_max;
                run_sum = candidate_sum;
                end += 1;
            }
            let len = end - start;
            if len >= fanin {
                let is_longer = match best {
                    None => true,
                    Some((best_start, best_end)) => len > best_end - best_start,
                };
                if is_longer {
                    best = Some((start, end));
                }
            }
        }
        best
    }

    /// Plan segments S3: merge sealed segments `self.segments[start..end]`
    /// (an ADJACENT run — `start`/`end` are always produced by
    /// [`Self::find_eligible_merge_run`], never called with an arbitrary
    /// range) into ONE new sealed segment, replacing them in place.
    ///
    /// Doc_ids stay GLOBAL and are never renumbered (Fable's arbitrage):
    /// the merged segment's `doc_base` is the run's first segment's own
    /// `doc_base`, and `doc_count` is the Σ of the run's — the run is
    /// contiguous by construction (segments are only ever pushed with
    /// `doc_base == previous doc_base + previous doc_count`, see
    /// [`Self::start_new_active_segment_if_nonempty`]), so this covers
    /// exactly the same global doc_id range as the run did, with no gaps.
    ///
    /// `terms` streams through [`crate::postings::merge_term_dictionaries`]
    /// (bounded memory: one merged term's postings at a time). The eager
    /// per-doc columns (`field_stats`, `subfield_values`, `live_docs`) are
    /// concatenated with a per-segment LOCAL offset equal to that
    /// segment's `doc_base` minus the merged segment's own `doc_base` —
    /// exactly "ancien local + offset du segment dans le run", since the
    /// run's contiguity makes that offset equal to the cumulative
    /// `doc_count` of the run's earlier segments.
    ///
    /// This is the serial form, for an index the caller owns: the merge lane
    /// runs the same plan and build without holding the index
    /// ([`merge_lane`]).
    fn merge_segments_run(&mut self, start: usize, end: usize) -> MergeResult<(u32, u32)> {
        let plan = self.plan_run(start, end)?;
        let range = plan.range();
        let merged = plan.build(&AtomicBool::new(false))?;
        self.segments
            .splice(start..end, std::iter::once(merged.into_segment()));
        Ok(range)
    }

    /// Plan segments S2: if `postings_builder.memory_bytes()` has reached
    /// the configured flush budget, seal the active segment (materialize
    /// its terms, finalize sub-field interning) and start a fresh active
    /// one — turning what used to be a single ever-growing builder into
    /// real, appended, immutable segments. This is what bounds the
    /// indexation memory pic (the design's diagnostic "maladie A").
    ///
    /// Plan segments S3: also runs the tiered-merge policy right after the
    /// seal ([`Self::maybe_merge_after_seal`]) — a no-op when
    /// `SURCH_MERGE_FANIN=0`/forced off, so this stays the exact S2
    /// behaviour when merging is disabled.
    ///
    /// Call this ONCE PER BULK CHUNK, after merging the chunk's documents
    /// (`surch-api::InMemoryIndex::append_to_index`) — NEVER from the
    /// `rebuild_index()` replay path, which must always reproduce a
    /// mono-segment index (tombstone reclamation lands in S4). No-op
    /// (and therefore free — a single `OnceLock` read) when the flush
    /// budget is disabled (`SURCH_FLUSH_BUDGET_BYTES=0`, the S1
    /// reversibility flag).
    pub fn maybe_flush_by_budget(&mut self) -> MergeResult<()> {
        // A dirty scroll can freeze a delta without an explicit refresh.
        if self
            .scroll_base
            .is_some_and(|base| self.segments.len() > base + MAX_SCROLL_LAYERS + 1)
        {
            self.maybe_merge_after_seal()?;
        }
        let Some(budget) = self.resolved_flush_budget_bytes() else {
            return Ok(());
        };
        if self.postings_builder.memory_bytes() < budget {
            return Ok(());
        }
        let flush_started = std::time::Instant::now();
        self.materialize_active_segment_terms();
        self.start_new_active_segment_if_nonempty();
        // Compaction is optional for a budget seal. Let the caller drain
        // its ID overlays without logging the same fault on every chunk.
        let result = if self.merge_retry.as_ref().is_some_and(MergeRetry::deferred) {
            Ok(())
        } else {
            self.maybe_merge_after_seal()
        };
        FLUSH_FIRINGS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        FLUSH_NS.fetch_add(
            flush_started.elapsed().as_nanos() as u64,
            std::sync::atomic::Ordering::Relaxed,
        );
        result
    }

    /// Process-wide flush-by-budget counters: `(firings, elapsed_ns)`.
    pub fn flush_stats() -> (u64, u64) {
        (
            FLUSH_FIRINGS.load(std::sync::atomic::Ordering::Relaxed),
            FLUSH_NS.load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Reset process-wide flush-by-budget counters (benchmark helper).
    pub fn reset_flush_stats() {
        FLUSH_FIRINGS.store(0, std::sync::atomic::Ordering::Relaxed);
        FLUSH_NS.store(0, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn add_document<I, K, V>(&mut self, doc_id: u32, fields: I) -> Result<()>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.add_document_with_mapping(doc_id, fields, &IndexMapping::default())
    }

    pub fn add_document_with_mapping<I, K, V>(
        &mut self,
        doc_id: u32,
        fields: I,
        mapping: &IndexMapping,
    ) -> Result<()>
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.add_documents_with_mapping([(doc_id, fields)], mapping)
    }

    pub fn add_documents_with_mapping<D, I, K, V>(
        &mut self,
        documents: D,
        mapping: &IndexMapping,
    ) -> Result<()>
    where
        D: IntoIterator<Item = (u32, I)>,
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.add_documents_with_mapping_internal(documents, mapping, /* defer */ false)
    }

    /// Track A `wp-a-perf-followups.md` Lot 1.6: bulk-path variant of
    /// [`add_documents_with_mapping`] that does NOT rebuild the FST
    /// term dictionary. The caller is responsible for invoking
    /// [`materialize_terms`] before any read of `terms`/`postings`
    /// that requires post-write visibility.
    ///
    /// Used by the bulk write path
    /// (`surch-api::AppState::apply_document_writes` →
    /// `IndexData::append_to_index` / `rebuild_index`) so 21
    /// consecutive `_bulk` POSTs only trigger one cumulative rebuild
    /// (at the next `_refresh` or first search) instead of 21
    /// quadratic per-chunk rebuilds. The single-doc and integration
    /// tests keep using the materializing variant so the existing
    /// `index.terms()` / `index.postings()` call sites stay correct
    /// without a materialize call.
    pub fn add_documents_with_mapping_deferred<D, I, K, V>(
        &mut self,
        documents: D,
        mapping: &IndexMapping,
    ) -> Result<()>
    where
        D: IntoIterator<Item = (u32, I)>,
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.add_documents_with_mapping_internal(documents, mapping, /* defer */ true)
    }

    fn add_documents_with_mapping_internal<D, I, K, V>(
        &mut self,
        documents: D,
        mapping: &IndexMapping,
        defer_terms_build: bool,
    ) -> Result<()>
    where
        D: IntoIterator<Item = (u32, I)>,
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let mut seen = BTreeSet::new();
        // Plan segments S2: a genuinely NEW doc_id can only ever land in
        // the ACTIVE segment's own range — doc_ids are monotonic and
        // never reused (guaranteed by the caller, see
        // `surch-api::InMemoryIndex::next_doc_id`), so a doc_id BELOW the
        // active segment's `doc_base` necessarily re-uses an id an
        // already-sealed segment's range consumed: rejected as a
        // duplicate (keeps `merge_analyzed`'s `doc_id >= doc_base`
        // invariant a true invariant instead of a reachable panic).
        // Within the active range, the check is the same live-docs probe
        // as S1, just translated to the segment's LOCAL indexing — with
        // one segment `doc_base == 0`, so local == global, bit-identical.
        let active = self.active_segment();
        let active_doc_base = active.doc_base;
        let documents = documents
            .into_iter()
            .map(|(doc_id, fields)| {
                let is_duplicate = match doc_id.checked_sub(active_doc_base) {
                    // Below the active segment's range: an id a sealed
                    // segment already consumed (never reused upstream).
                    None => true,
                    Some(local) => active.live_docs.contains(local),
                };
                if is_duplicate || !seen.insert(doc_id) {
                    return Err(DocumentIndexError::DuplicateDocId { doc_id });
                }

                let fields = fields
                    .into_iter()
                    .map(|(name, value)| (name.into(), value.into()))
                    .collect::<Vec<_>>();

                for (name, _) in &fields {
                    if name.trim().is_empty() {
                        return Err(DocumentIndexError::EmptyFieldName);
                    }
                }

                Ok((doc_id, fields))
            })
            .collect::<Result<Vec<(u32, Vec<(String, String)>)>>>()?;

        // Track A: parallelise the CPU-heavy per-document analysis (tokenise,
        // asciifold/lowercase, prefix fan-out, sub-field re-analysis) across
        // cores with rayon — it is a pure function of (doc, mapping). Only the
        // merge into the shared `postings_builder`/side-tables stays serial.
        // Document order is preserved by `collect`, so the postings are
        // byte-identical to the previous serial path (parity-preserving).
        let analyzed: Vec<(u32, AnalyzedDocument)> = documents
            .into_par_iter()
            .map(|(doc_id, fields)| {
                analyze_document(&fields, mapping).map(|analyzed| (doc_id, analyzed))
            })
            .collect::<Result<Vec<_>>>()?;
        for (doc_id, document) in analyzed {
            self.merge_analyzed(doc_id, document)?;
        }

        if defer_terms_build {
            // Lot 1.6: defer the FST rebuild. Reads of `terms` /
            // `postings` see the pre-write snapshot until the caller
            // invokes `materialize_terms()` (e.g. at refresh time, or
            // right before exposing the index to a search request).
            // The bulk path used to call
            // `self.postings_builder.clone().build()` here, which
            // rebuilt the entire FST from cumulative postings on
            // every chunk — O(total_terms_so_far) per `_bulk` POST.
            self.terms_dirty = true;
        } else {
            // Legacy path: materialize immediately so direct callers
            // (single-doc paths and unit tests) can read `terms` /
            // `postings` without an explicit `materialize_terms()`.
            let disk_enabled = self.resolved_postings_disk_enabled();
            let active = self.segments.len() - 1;
            let p2_integrity_budget = self.p2_integrity_budget_excluding(active..active + 1);
            let new_terms = self
                .postings_builder
                .clone()
                .build_with_disk_flag_and_p2_integrity_limit(disk_enabled, p2_integrity_budget);
            self.segment_mut().terms = new_terms;
            self.terms_dirty = false;
            self.terms_build_count.fetch_add(1, Ordering::Relaxed);
        }

        Ok(())
    }

    /// Track A `wp-a-perf-followups.md` Lot 1.6: rebuild the term
    /// dictionary FST from the live `PostingsBuilder` snapshot if and
    /// only if writes have happened since the last rebuild. No-op when
    /// the index is clean (idempotent), so callers can call it
    /// liberally at the top of any read path without paying the
    /// rebuild cost on a quiet index.
    ///
    /// Must be called before any read of `terms`/`postings`/`block_metas`
    /// that requires post-write visibility. The bulk write path in
    /// `surch-api::AppState::apply_document_writes` skips this call so
    /// 21 consecutive `_bulk` POSTs only trigger one cumulative
    /// rebuild — either at `_refresh` (via `finalize_postings`'s
    /// preamble) or at the first search after the writes.
    pub fn materialize_terms(&mut self) {
        if !self.terms_dirty {
            return;
        }
        let terms = self.prepare_terms();
        self.install_terms(terms);
    }

    /// Build under a shared lock. Install only if the writer generation
    /// is unchanged when the caller acquires exclusive access.
    pub fn prepare_terms(&self) -> TermDictionary {
        let active = self.segments.len() - 1;
        self.postings_builder
            .clone()
            .build_with_disk_flag_and_p2_integrity_limit(
                self.resolved_postings_disk_enabled(),
                self.p2_integrity_budget_excluding(active..active + 1),
            )
    }

    pub fn install_terms(&mut self, terms: TermDictionary) {
        debug_assert!(self.terms_dirty);
        self.segment_mut().terms = terms;
        self.terms_dirty = false;
        self.terms_build_count.fetch_add(1, Ordering::Relaxed);
    }

    /// Lot 1.6: whether `terms` reflects every write seen so far. A
    /// `true` return means a `materialize_terms()` call is required
    /// before any read that depends on the post-write FST state.
    pub fn terms_dirty(&self) -> bool {
        self.terms_dirty
    }

    /// Lot 1.6: number of times `materialize_terms` actually rebuilt
    /// the FST on this index instance. Used by the `bulk_router_*`
    /// tests to prove that N `_bulk` chunks no longer trigger N FST
    /// rebuilds. Cheap atomic load; not on any hot path.
    pub fn terms_build_count(&self) -> u64 {
        self.terms_build_count.load(Ordering::Relaxed)
    }

    /// Drop the internal `PostingsBuilder` state once the caller is done
    /// adding documents in the current generation. The builder holds a
    /// duplicate of every indexed posting (~half of the index RAM on BAN
    /// Paris 25k), so freeing it after a batch is a big memory win.
    ///
    /// After this call any further `add_document*` call starts a fresh
    /// builder, and the previously indexed postings remain accessible via
    /// `terms()` / `postings()`. Mixing `finalize_postings` with
    /// incremental adds therefore breaks the snapshot semantics — only
    /// callers that follow a `clear()` + batch + finalize lifecycle
    /// should use it.
    ///
    /// Lot 1.6: callers MUST `materialize_terms()` first so the FST
    /// reflects every pending write before the builder is dropped.
    /// Otherwise the deferred writes are lost.
    pub fn finalize_postings(&mut self) {
        debug_assert!(
            !self.terms_dirty,
            "finalize_postings called while terms_dirty=true — caller must materialize_terms() first \
             to avoid losing pending writes"
        );
        self.postings_builder = PostingsBuilder::new();
    }

    /// Lot C Phase 0 : fusionne `materialize_terms()` + `finalize_postings()`
    /// pour le chemin `_refresh`, SANS le clone du builder.
    ///
    /// `materialize_terms()` doit rester clone-based (un search entre deux
    /// bulks matérialise le FST mais le builder doit conserver l'historique
    /// pour les writes incrémentaux suivants). Mais au `_refresh` le builder
    /// est droppé juste après : on le sort donc par `mem::replace` et on
    /// build depuis la valeur possédée, économisant une copie pleine du
    /// builder (~la moitié de la RAM d'index) au pic du refresh. C'est le
    /// prérequis anti-OOM pour tourner sous une limite mémoire (Lot C).
    ///
    /// À n'utiliser QUE là où le builder n'est plus nécessaire ensuite (le
    /// cycle de refresh) — sur le chemin search, utiliser `materialize_terms()`.
    ///
    /// Plan segments S2 : ce scellement matérialise TOUJOURS les postings
    /// de l'actif en place (Lot C `C2` : meme mouvement pour le builder
    /// d'interning des sub-fields — voir `SubfieldColumn::finalize` pour
    /// la preuve qu'il est sans danger de le vider ici, write-only,
    /// toujours repeuple depuis zero par le prochain write via
    /// `clear()`). Si le budget de flush est actif
    /// (`SURCH_FLUSH_BUDGET_BYTES`, défaut code 256 MiB quand unset),
    /// `_refresh` referme EN PLUS la génération courante comme un
    /// segment scellé de plus (même mécanique que
    /// [`Self::maybe_flush_by_budget`]) — "un segment de plus par
    /// refresh". Budget désactivé (`SURCH_FLUSH_BUDGET_BYTES=0`, flag
    /// de réversibilité S1) : ce scellement reste EXACTEMENT l'ancien
    /// comportement, remplace `segments[0]` en place, pour toujours
    /// mono-segment.
    ///
    /// Plan segments S3 : lance ENSUITE la politique de merge tiered
    /// ([`Self::maybe_merge_after_seal`]) — no-op quand
    /// `SURCH_MERGE_FANIN=0`/forcé off, donc ce chemin reste EXACTEMENT le
    /// comportement S2 quand le merge est désactivé.
    pub fn materialize_terms_and_finalize_postings(&mut self) -> MergeResult<()> {
        self.materialize_active_segment_terms();
        if self.scroll_base.is_some() || self.resolved_flush_budget_bytes().is_some() {
            self.start_new_active_segment_if_nonempty();
            self.maybe_merge_after_seal()?;
        }
        Ok(())
    }

    /// Plan segments S2: `rebuild_index()` (update/delete/`set_mapping`
    /// on the `surch-api` side) always calls this FIRST, then repopulates
    /// from every currently-live doc — it must always reproduce a
    /// mono-segment index (tombstone-aware merge lands in S4), regardless
    /// of how many segments a prior budget flush / `_refresh` had sealed.
    pub fn clear(&mut self) {
        self.layout_epoch = merge_lane::next_layout_epoch();
        self.merge_retry = None;
        self.pending_tombstones = Arc::default();
        self.has_tombstones = false;
        self.has_unpurged_dead = false;
        self.postings_builder = PostingsBuilder::new();
        self.prefix_disk = None;
        self.prefix_postings = Arc::default();
        self.frozen_prefixes.clear();
        self.scroll_base = None;
        self.has_v1_segments = false;
        self.has_v2_segments = false;
        // The fresh `TermDictionary::default()` is in sync with the
        // fresh `PostingsBuilder::new()` (both empty), so the index is
        // clean as far as the deferred-rebuild contract is concerned.
        // Keep the per-index counter (an `Arc<AtomicU64>`) untouched
        // so cumulative diagnostics across rebuilds remain coherent.
        self.terms_dirty = false;
        self.next_doc_id_hint = 0;
        if self.segments.len() == 1 && Arc::get_mut(&mut self.segments[0]).is_some() {
            // S1 fast path (also the ONLY path when budget flush is
            // unset): reset the single sealed segment's contents in
            // place (through `Arc::make_mut`, same no-clone guarantee as
            // every other write path) rather than replacing `segments[0]`
            // wholesale, so `live_docs`' bitmap keeps its allocated
            // capacity across a `rebuild_index()` cycle exactly like
            // before this refactor (`LiveDocsBitset::clear()` does not
            // deallocate). `doc_base` is reset to `0` — bit-identical to
            // S1, where it is implicitly always `0`.
            let segment = self.segment_mut();
            segment.live_docs.clear();
            segment.unpurged_dead = 0;
            segment.terms = TermDictionary::default();
            segment.field_stats.clear();
            segment.subfield_values.clear();
            // Plan segments S5c: every column was just cleared, so any
            // spilled file this segment held is now dead weight — drop it
            // (removes the tempfile via `Drop`) rather than leaking it
            // until the segment itself is replaced.
            segment.subfield_segment = None;
            segment.doc_base = 0;
            segment.doc_count = 0;
        } else {
            // S2: coming back from a genuinely multi-segment state (a
            // budget flush had fired before this rebuild). Collapse to a
            // single fresh segment — `rebuild_index()` always reproduces
            // a mono-segment index. Loses the `live_docs` capacity-reuse
            // micro-optimisation above, which only matters on the
            // already-rare update/delete/set_mapping path, not the bulk
            // hot path this feature targets.
            self.segments = vec![Arc::new(Segment::default())].into();
        }
    }

    /// Plan segments S2: GLOBAL live doc_ids across every sealed segment.
    /// `live_docs` is indexed LOCALLY per segment (see [`Segment`]'s doc),
    /// so each segment's local ids are offset back by its own `doc_base`
    /// before being collected — a no-op offset (`+ 0`) when there is only
    /// one segment, i.e. bit-identical to S1.
    /// Fast-path latch: `true` when any tombstone overlay bit or segment
    /// live-docs hole may leave dead doc ids in postings or prefix sets.
    pub fn has_tombstones(&self) -> bool {
        self.has_tombstones
    }

    /// Whether the postings still need dead-document filtering.
    pub fn has_unpurged_dead(&self) -> bool {
        self.has_unpurged_dead
    }

    /// Number of deleted documents still included in the postings statistics.
    pub fn deleted_docs(&self) -> u64 {
        self.segments
            .iter()
            .map(|segment| u64::from(segment.unpurged_dead))
            .sum::<u64>()
            + self.pending_tombstones.count() as u64
    }

    /// Whether the persisted reopen loaded at least one format-v2 segment.
    pub fn has_v2_segments(&self) -> bool {
        self.has_v2_segments
    }

    /// Whether the persisted reopen loaded at least one format-v1 segment,
    /// whose dictionary may lack the synthesized `""` keyword term
    /// (postings completion). The caller (the server's persisted reopen)
    /// rebuilds the index from `_source` when this is `true`, which
    /// re-indexes every document through the current analysis and
    /// produces postings-complete dictionaries; the flag clears with
    /// [`Self::clear`], which that rebuild starts with.
    pub fn has_v1_segments(&self) -> bool {
        self.has_v1_segments
    }

    /// Monotonic epoch of the dead-doc-id set: bumped in
    /// [`Self::tombstone_docs`] when an id newly becomes dead and on
    /// fold/merge-clear of the pending overlay. Included in scoring
    /// postings snapshots so delete-only writes invalidate them.
    pub fn tombstone_epoch(&self) -> u64 {
        self.tombstone_epoch
    }

    /// Whether any tombstone is waiting in the overlay to be folded into a
    /// segment's `live_docs` on merge or persist.
    pub fn has_pending_tombstones(&self) -> bool {
        !self.pending_tombstones.is_empty()
    }

    /// The GLOBAL doc_ids each segment covers: the first one, and the end.
    pub(super) fn segment_bounds(&self) -> Vec<(u32, u32)> {
        let seg_count = self.segments.len();
        self.segments
            .iter()
            .enumerate()
            .map(|(seg_idx, segment)| {
                let lo = segment.doc_base;
                let hi = if segment.doc_count == 0 {
                    if seg_idx + 1 == seg_count {
                        self.next_doc_id_hint
                    } else {
                        self.segments[seg_idx + 1].doc_base
                    }
                } else {
                    lo.saturating_add(segment.doc_count)
                };
                (lo, hi)
            })
            .collect()
    }

    /// Folds `pending_tombstones` into each affected segment's `live_docs`
    /// bitset and returns the segment indices whose `.seg` file must be
    /// rewritten by [`Self::persist_segments_dirty`].
    ///
    /// For any segment referenced by a scroll reader or a `Weak` inside
    /// `SegmentPersistCache`, `Arc::make_mut` forks a new `Arc<Segment>`
    /// (preserving the old snapshot and missing the cache naturally). The
    /// returned index list additionally guarantees a cache bypass even if a
    /// segment was uniquely owned and mutated in place.
    pub fn fold_pending_tombstones(&mut self) -> Vec<usize> {
        if self.pending_tombstones.is_empty() {
            return Vec::new();
        }
        let pending = std::mem::take(&mut self.pending_tombstones);
        let dead: Vec<u32> = pending.iter().collect();
        let bounds = self.segment_bounds();
        let mut dirty = Vec::new();
        let mut cursor = 0usize;
        for (seg_idx, segment) in self.segments.iter_mut().enumerate() {
            let (lo, hi) = bounds[seg_idx];
            while cursor < dead.len() && dead[cursor] < lo {
                cursor += 1;
            }
            let start = cursor;
            while cursor < dead.len() && dead[cursor] < hi {
                cursor += 1;
            }
            if start == cursor {
                continue;
            }
            let seg_mut = Arc::make_mut(segment);
            let mut changed = false;
            for &global_id in &dead[start..cursor] {
                if seg_mut.remove_live_document(global_id - lo) {
                    changed = true;
                }
            }
            if changed {
                dirty.push(seg_idx);
            }
        }
        self.recompute_has_tombstones();
        self.tombstone_epoch = self.tombstone_epoch.wrapping_add(1);
        dirty
    }

    #[inline]
    fn live_filter(&self, segment_idx: usize) -> LiveFilter<'_> {
        let segment = &self.segments[segment_idx];
        LiveFilter {
            doc_base: segment.doc_base,
            live_docs: &segment.live_docs,
            pending: &self.pending_tombstones,
        }
    }

    #[inline]
    pub fn is_live(&self, global_id: u32) -> bool {
        if self.has_tombstones && self.pending_tombstones.contains(global_id) {
            return false;
        }
        let idx = self
            .segments
            .partition_point(|segment| segment.doc_base <= global_id);
        let Some(segment) = idx.checked_sub(1).and_then(|i| self.segments.get(i)) else {
            return false;
        };
        segment.live_docs.contains(global_id - segment.doc_base)
    }

    #[inline]
    fn is_live_in_segment(&self, segment_idx: usize, global_id: u32) -> bool {
        if self.has_tombstones && self.pending_tombstones.contains(global_id) {
            return false;
        }
        let segment = &self.segments[segment_idx];
        global_id >= segment.doc_base && segment.live_docs.contains(global_id - segment.doc_base)
    }

    fn filter_postings_in_place(&self, doc_ids: &mut Vec<u32>, freqs: &mut Vec<u32>) {
        debug_assert_eq!(doc_ids.len(), freqs.len());
        let mut write = 0usize;
        for read in 0..doc_ids.len() {
            let id = doc_ids[read];
            if self.is_live(id) {
                doc_ids[write] = id;
                freqs[write] = freqs[read];
                write += 1;
            }
        }
        doc_ids.truncate(write);
        freqs.truncate(write);
    }

    /// Marks `global_ids` dead without deep-cloning sealed, scroll-shared, or
    /// previously-persisted segments. Active-private segment ids clear
    /// `live_docs` directly; all others enter `pending_tombstones`.
    ///
    /// Idempotent across the private transition (Lot B review P2-1): if an id
    /// was first tombstoned via the pending overlay and the segment later
    /// becomes active-private, the direct `remove` also clears the pending
    /// bit so `live_doc_count` does not double-count the dead id.
    pub fn tombstone_docs(&mut self, global_ids: &[u32]) {
        if global_ids.is_empty() {
            return;
        }
        let last_idx = self.segments.len() - 1;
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
            // Only the active segment, and only while nothing else can see it:
            // `get_mut` proves it.
            if seg_idx == last_idx {
                if let Some(segment) = Arc::get_mut(&mut self.segments[seg_idx]) {
                    let was_live = segment.remove_live_document(local);
                    // Clear any pending bit for this id: the direct remove
                    // above (or a prior remove) already made it dead, so the
                    // overlay must not count it a second time.
                    if self.pending_tombstones.contains(global_id) {
                        let pending = Arc::make_mut(&mut self.pending_tombstones);
                        pending_mut = true;
                        pending.remove(global_id);
                    }
                    if was_live {
                        self.has_tombstones = true;
                        self.has_unpurged_dead = true;
                        newly_dead = true;
                    }
                    continue;
                }
            }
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

    /// Recompute the liveness and postings flags after reopening, folding,
    /// or installing a merge.
    pub(crate) fn recompute_has_tombstones(&mut self) {
        let pending = !self.pending_tombstones.is_empty();
        self.has_tombstones = pending;
        self.has_unpurged_dead = pending;
        for (idx, segment) in self.segments.iter().enumerate() {
            let next_base = self
                .segments
                .get(idx + 1)
                .map_or(self.next_doc_id_hint, |next| next.doc_base);
            self.has_tombstones |= segment.live_docs.count() < segment.doc_span(next_base) as usize;
            self.has_unpurged_dead |= segment.unpurged_dead > 0;
        }
    }

    pub fn doc_ids(&self) -> Vec<u32> {
        let has_pending = !self.pending_tombstones.is_empty();
        self.segments
            .iter()
            .flat_map(|segment| {
                let doc_base = segment.doc_base;
                segment
                    .live_docs
                    .iter()
                    .map(move |local| local + doc_base)
                    .filter(move |&global| {
                        !has_pending || !self.pending_tombstones.contains(global)
                    })
            })
            .collect()
    }

    /// Stored field retrieval is the caller's responsibility (sources live
    /// in `surch-api::AppState`); this method only returns the previously
    /// indexed analyzed fields when a stored-fields writer has been wired
    /// in, which is not the in-memory path. Always returns `None` for the
    /// current `DocumentIndex` layout.
    pub fn stored_document(&self, _doc_id: u32) -> Option<&StoredDocument> {
        None
    }

    /// Single-segment passthrough (`segments[0]`). Enumerating terms
    /// across N real segments would need a genuine k-way-merged
    /// `TermsEnum` (streaming FST merge, S3's tiered-merge territory) —
    /// out of scope here: this method is only ever used by this crate's
    /// own single-segment tests/admin tooling (grep-audited), never by
    /// any `surch-api` read path, so it is left untouched.
    pub fn terms(&self, field: &str) -> TermsEnum {
        self.segment().terms.terms(field)
    }

    /// Single-segment passthrough (`segments[0]`). Plan segments S2: every
    /// `surch-api::state` call site is gated behind
    /// [`Self::postings_disk_backed`] returning `false`, which (per that
    /// method's doc) is only possible when `segment_count() == 1` — so
    /// this is never reached in a genuinely multi-segment index; left
    /// unchanged (no extra allocation on the RAM hot path).
    ///
    /// Lot B: UNFILTERED — returns raw postings including tombstoned doc
    /// ids when `has_unpurged_dead()` is `true`. Callers must gate on
    /// `!postings_disk_backed()` (which includes `!has_unpurged_dead()`);
    /// the `debug_assert!` catches a caller that forgets in debug builds.
    pub fn postings(&self, field: &str, term: &str) -> Option<PostingsEnum<'_>> {
        debug_assert!(
            !self.has_unpurged_dead(),
            "DocumentIndex::postings is unfiltered; gate on !postings_disk_backed() \
             (which includes !has_unpurged_dead()) or use a filtered reader"
        );
        self.segment().terms.postings(field, term)
    }

    /// Returns the pre-computed per-block stats for `(field, term)`,
    /// aligned with [`postings`] chunks of 128 entries. See
    /// [`crate::postings::BlockMeta`] for the schema. Single-segment
    /// passthrough, see [`Self::postings`]'s doc for why this is safe
    /// unchanged under S2. UNFILTERED like [`Self::postings`]: callers
    /// must gate on `!postings_disk_backed()`.
    pub fn block_metas(&self, field: &str, term: &str) -> Option<&[BlockMeta]> {
        debug_assert!(
            !self.has_unpurged_dead(),
            "DocumentIndex::block_metas is unfiltered; gate on !postings_disk_backed() \
             (which includes !has_unpurged_dead()) or use a filtered reader"
        );
        self.segment().terms.block_metas(field, term)
    }

    /// Runtime view that ties a term's postings to its FoR-aligned block
    /// metadata in a single lookup. The search scoring path prefers this
    /// over separate [`postings`]/[`block_metas`] calls so it can borrow
    /// both zero-copy from the live term dictionary. Single-segment
    /// passthrough, see [`Self::postings`]'s doc for why this is safe
    /// unchanged under S2 (every call site is gated behind
    /// `!postings_disk_backed()`, itself gated on `segment_count() == 1`).
    /// UNFILTERED like [`Self::postings`]: callers must gate on
    /// `!postings_disk_backed()`.
    pub fn postings_with_block_metas(&self, field: &str, term: &str) -> Option<PostingsList<'_>> {
        debug_assert!(
            !self.has_unpurged_dead(),
            "DocumentIndex::postings_with_block_metas is unfiltered; gate on \
             !postings_disk_backed() (which includes !has_unpurged_dead()) or use a \
             filtered reader"
        );
        self.segment().terms.postings_with_block_metas(field, term)
    }

    /// Lot C `C1b` sous-pas 2: whether THIS index's currently-built
    /// `TermDictionary` is disk-backed (`doc_ids_flat`/`freqs_flat`
    /// empty, the segment + persisted block directory are the sole
    /// source of truth). Read-path callers (`surch-api::state`) branch
    /// on this — not on the process-wide
    /// [`crate::postings::postings_disk_enabled`] flag — so a query
    /// always agrees with what the dictionary it is about to read
    /// actually contains.
    ///
    /// Plan segments S2: `true` whenever there is more than one segment,
    /// REGARDLESS of any individual segment's own RAM/disk layout — this
    /// is the single switch every `surch-api::state` call site already
    /// branches on to pick its "owned, correct-first" fallback
    /// ([`Self::decode_from_segment`]/`disk_cursor`-based) over the
    /// zero-copy RAM path, so reusing it also routes multi-segment
    /// queries through that same owned/merged fallback with ZERO changes
    /// to those call sites — see the design's S2 read-path note. With
    /// exactly one segment (the S1 case, forever true while the flush
    /// budget is disabled with `SURCH_FLUSH_BUDGET_BYTES=0`) this reduces to that
    /// segment's own flag, bit-identical to before this refactor.
    pub fn postings_disk_backed(&self) -> bool {
        // Lot M2: the trailing empty active segment does not count —
        // a published mono-segment index keeps the RAM fast paths.
        self.data_segment_count() > 1
            || self.has_unpurged_dead
            || self.segment().terms.disk_backed()
    }

    /// Lot C `C1b` sous-pas 2: block-addressed disk cursor over
    /// `(field, term)`'s postings — the production read path for the
    /// conjunction/leapfrog functions in `surch-api::state` when
    /// [`Self::postings_disk_backed`] is `true`. See
    /// [`crate::postings::TermDictionary::disk_cursor`].
    ///
    /// Reste le wrapper historique mono-segment, volontairement lossy. P2
    /// construit sa vue multi-segment avec [`Self::segmented_postings_checked`]
    /// afin de préserver la distinction absence/erreur dans chaque segment.
    pub fn disk_cursor(&self, field: &str, term: &str) -> Option<DiskPostingsCursor<'_>> {
        self.segment().terms.disk_cursor(field, term)
    }

    /// Variante vérifiée du curseur mono-segment. Les appelants historiques
    /// conservent [`Self::disk_cursor`] et son `Option` volontairement lossy.
    pub fn disk_cursor_checked(
        &self,
        field: &str,
        term: &str,
    ) -> CheckedPostings<DiskPostingsCursor<'_>> {
        self.segment().terms.disk_cursor_checked(field, term)
    }

    /// Vue checked d'un terme sur tous les segments, destinée aux
    /// conjonctions P2. Une absence réelle ne vide que la case du segment
    /// concerné ; une erreur de lecture ou de métadonnée interrompt la
    /// construction entière afin que l'appelant puisse revenir au chemin de
    /// référence sans publier un résultat partiel.
    pub fn segmented_postings_checked(
        &self,
        field: &str,
        term: &str,
    ) -> core::result::Result<Option<SegmentedPostings<'_>>, SegmentedPostingsError> {
        let integrity = self.postings_p2_integrity_metrics();
        if integrity.integrity_bytes > P2_INTEGRITY_MAX_BYTES || integrity.fallback_fields != 0 {
            // Le plafond est global à l'index, pas local à un segment. Une
            // attestation incomplète ou trop grande ne peut donc servir aucun
            // saut P2 : le routeur repartira du lecteur générique sans publier
            // de résultat partiel ni d'état de scoring intermédiaire.
            return Err(SegmentedPostingsError::from_partial(
                PostingsReadError::Corrupt,
                &[],
            ));
        }
        let mut per_segment = Vec::with_capacity(self.segments.len());
        let mut global_df = 0u64;
        let mut any = false;

        for (seg_idx, segment) in self.segments.iter().enumerate() {
            let cursor: CheckedPostings<SegmentPostingsCursor<'_>> = if segment.terms.disk_backed()
            {
                segment
                    .terms
                    .disk_cursor_p2_checked(field, term)
                    .map(|cursor| cursor.map(SegmentPostingsCursor::Disk))
            } else {
                match segment.terms.postings_with_block_metas_checked(field, term) {
                    Ok(Some(list)) => {
                        let local_df = list.doc_freq_from_block_metas() as u64;
                        match list.skip_iter() {
                            Ok(Some(iter)) => Ok(Some(SegmentPostingsCursor::Ram {
                                iter,
                                freqs: list.freqs(),
                                local_df,
                            })),
                            _ => Err(PostingsReadError::Corrupt),
                        }
                    }
                    Ok(None) => Ok(None),
                    Err(error) => Err(error),
                }
            };

            let cursor = match cursor {
                Ok(cursor) => cursor,
                Err(error) => {
                    return Err(SegmentedPostingsError::from_partial(error, &per_segment))
                }
            };
            if let Some(cursor) = cursor {
                let local_df = cursor.local_df();
                let cursor = if self.has_unpurged_dead {
                    SegmentPostingsCursor::Filtered {
                        inner: Box::new(cursor),
                        filter: self.live_filter(seg_idx),
                    }
                } else {
                    cursor
                };
                per_segment.push(Some(cursor));
                global_df = match global_df.checked_add(local_df) {
                    Some(global_df) => global_df,
                    None => {
                        return Err(SegmentedPostingsError::from_partial(
                            PostingsReadError::Corrupt,
                            &per_segment,
                        ));
                    }
                };
                any = true;
            } else {
                per_segment.push(None);
            }
        }

        Ok(any.then_some(SegmentedPostings {
            per_segment,
            global_df,
        }))
    }

    /// Lot C `C1b` sous-pas 2: decode `(field, term)`'s FULL postings
    /// from the disk segment into owned `Vec`s — the production read
    /// path for the OR-match scoring arena (`SearchScoringContext`,
    /// surch-api) and for candidate-resolution helpers that already
    /// collect into an owned structure (`match_hits_internal`,
    /// `conjunction_of_matches`) when [`Self::postings_disk_backed`] is
    /// `true`. See [`crate::postings::TermDictionary::decode_from_segment`].
    ///
    /// Plan segments S2: with exactly one segment this is the unchanged
    /// S1 passthrough (no extra allocation, pure disk read — the C1b
    /// contract). With more than one, this MERGES every segment's own
    /// postings (concatenated in ascending `doc_base` order — each
    /// segment's postings only ever cover its own contiguous doc_id
    /// range, so the concatenation is already globally doc_id-ascending,
    /// no re-sort needed). Per segment the source is picked by ITS OWN
    /// layout: a RAM-backed segment is read from its resident
    /// `doc_ids_flat`/`freqs_flat` channels (authoritative — cannot have
    /// lost coverage), a disk-backed one from its persisted segment via
    /// `TermDictionary::decode_from_segment`. Deliberately NOT the
    /// SHADOW disk copy for a RAM segment: shadow writes are best-effort
    /// (an I/O failure leaves sentinel `(0, 0)` descriptors without ever
    /// being a correctness problem for the RAM engine), so relying on
    /// them here could silently drop a term's postings. Returns `None`
    /// only when NO segment has any postings for `(field, term)`.
    pub fn decode_from_segment(&self, field: &str, term: &str) -> Option<(Vec<u32>, Vec<u32>)> {
        let mut result = if self.data_segment_count() == 1 {
            let segment = self.segment();
            if segment.terms.disk_backed() {
                segment.terms.decode_from_segment(field, term)
            } else {
                segment
                    .terms
                    .postings_with_block_metas(field, term)
                    .map(|list| (list.doc_ids().to_vec(), list.freqs().to_vec()))
            }
        } else {
            let mut doc_ids = Vec::new();
            let mut freqs = Vec::new();
            let mut any = false;
            for segment in &self.segments {
                if segment.terms.disk_backed() {
                    if let Some((ids, fr)) = segment.terms.decode_from_segment(field, term) {
                        any = true;
                        doc_ids.extend(ids);
                        freqs.extend(fr);
                    }
                } else if let Some(list) = segment.terms.postings_with_block_metas(field, term) {
                    any = true;
                    doc_ids.extend_from_slice(list.doc_ids());
                    freqs.extend_from_slice(list.freqs());
                }
            }
            any.then_some((doc_ids, freqs))
        };
        if self.has_unpurged_dead {
            if let Some((ids, freqs)) = result.as_mut() {
                self.filter_postings_in_place(ids, freqs);
                if ids.is_empty() {
                    return None;
                }
            }
        }
        result
    }

    /// Variante vérifiée de la fusion des postings. Un terme absent d'un
    /// segment n'ajoute rien ; une lecture disque impossible invalide toute
    /// la fusion, afin qu'un futur chemin rapide ne publie jamais un préfixe.
    pub fn decode_from_segment_checked(
        &self,
        field: &str,
        term: &str,
    ) -> CheckedPostings<(Vec<u32>, Vec<u32>)> {
        self.decode_from_segments_checked(field, term, &mut BTreeMap::new())
    }

    fn decode_from_segments_checked(
        &self,
        field: &str,
        term: &str,
        decoded: &mut BTreeMap<usize, DecodedTerm>,
    ) -> CheckedPostings<DecodedTerm> {
        let mut result = self.decode_from_segments_checked_raw(field, term, decoded)?;
        if self.has_unpurged_dead {
            if let Some((ids, freqs)) = result.as_mut() {
                self.filter_postings_in_place(ids, freqs);
                if ids.is_empty() {
                    return Ok(None);
                }
            }
        }
        Ok(result)
    }

    fn decode_from_segments_checked_raw(
        &self,
        field: &str,
        term: &str,
        decoded: &mut BTreeMap<usize, DecodedTerm>,
    ) -> CheckedPostings<DecodedTerm> {
        if self.data_segment_count() == 1 {
            if let Some(postings) = decoded.remove(&0) {
                return Ok(Some(postings));
            }
            let segment = self.segment();
            return if segment.terms.disk_backed() {
                segment.terms.decode_from_segment_checked(field, term)
            } else {
                Ok(segment
                    .terms
                    .postings_with_block_metas_checked(field, term)?
                    .map(|list| (list.doc_ids().to_vec(), list.freqs().to_vec())))
            };
        }
        let mut doc_ids = Vec::new();
        let mut freqs = Vec::new();
        let mut any = false;
        for (idx, segment) in self.segments.iter().enumerate() {
            if segment.terms.disk_backed() {
                let postings = match decoded.remove(&idx) {
                    Some(postings) => Some(postings),
                    None => segment.terms.decode_from_segment_checked(field, term)?,
                };
                if let Some((ids, fr)) = postings {
                    any = true;
                    doc_ids.extend(ids);
                    freqs.extend(fr);
                }
            } else if let Some(list) = segment
                .terms
                .postings_with_block_metas_checked(field, term)?
            {
                any = true;
                doc_ids.extend_from_slice(list.doc_ids());
                freqs.extend_from_slice(list.freqs());
            }
        }
        Ok(any.then_some((doc_ids, freqs)))
    }

    /// Lot C `C1b` sous-pas 2: per-index override for the disk-backed
    /// postings flag, bypassing the process-wide
    /// [`crate::postings::postings_disk_enabled`] `OnceLock` — see
    /// `postings_disk_enabled_override`'s field doc. MUST be called
    /// before any document is indexed: it only takes effect at the next
    /// `PostingsBuilder::build_with_disk_flag` call (the next
    /// materialize/`_refresh`), and does not retroactively convert an
    /// already-built `TermDictionary`'s RAM/disk layout.
    pub fn set_postings_disk_enabled(&mut self, enabled: bool) {
        self.postings_disk_enabled_override = Some(enabled);
    }

    /// Lot C `C1b` sous-pas 2: the disk-backed flag value the NEXT
    /// `PostingsBuilder::build_with_disk_flag` call should use — the
    /// per-index override if one was set, otherwise the process-wide
    /// [`crate::postings::postings_disk_enabled`] flag (the historical,
    /// unoverridden default).
    fn resolved_postings_disk_enabled(&self) -> bool {
        self.postings_disk_enabled_override
            .unwrap_or_else(postings_disk_enabled)
    }

    /// `segments[0]`'s own stats. The BM25-facing aggregate (`Σ
    /// doc_count` / `Σ total_terms / Σ doc_count`) lives on
    /// [`Self::field_stats_aggregated`]; this accessor stays for the
    /// zero-copy `doc_len_dense` borrow, valid when the caller has
    /// established `segment_count() == 1` (see
    /// `surch-api::AppState::field_scoring_stats`'s fast path) —
    /// [`Self::field_stats_segments`] is the genuine multi-segment
    /// counterpart.
    pub fn field_stats(&self, field: &str) -> Option<&FieldLengthStats> {
        self.segment().field_stats.get(field)
    }

    /// BM25 stats aggregated GLOBALLY across every sealed segment —
    /// `Σ doc_count`, `Σ total_terms / Σ doc_count` for `avg_doc_len`,
    /// min-of-mins for `min_doc_len`. Non-negotiable for oracle parity
    /// once `segments.len() > 1` (S2+): the design mandates BM25 idf/avg
    /// be computed over the WHOLE corpus, not per segment. With exactly
    /// one segment (S1) every `Σ` reduces to that segment's own value —
    /// same single addition/division operation `FieldLengthStats`'s own
    /// `avg_doc_len()`/`min_doc_len()` used to perform directly, so the
    /// result is bit-for-bit identical to the pre-segment code path.
    /// Returns `None` when no segment has ever recorded stats for
    /// `field` (mirrors the previous `field_stats(field)?` early-return).
    pub fn field_stats_aggregated(&self, field: &str) -> Option<AggregatedFieldStats> {
        let mut doc_count = 0u64;
        let mut total_terms = 0u64;
        let mut min_doc_len = 0u64;
        let mut found = false;
        for segment in &self.segments {
            let Some(stats) = segment.field_stats.get(field) else {
                continue;
            };
            found = true;
            doc_count += stats.doc_count;
            total_terms += stats.total_terms;
            if let Some(segment_min) = stats.min_doc_len() {
                min_doc_len = if min_doc_len == 0 {
                    segment_min
                } else {
                    min_doc_len.min(segment_min)
                };
            }
        }
        found.then_some(AggregatedFieldStats {
            doc_count,
            total_terms,
            min_doc_len,
        })
    }

    /// Plan segments S2: `(doc_base, FieldLengthStats)` pairs for `field`,
    /// one per sealed segment that recorded any stats for it, in
    /// ascending `doc_base` order. Used by
    /// `surch-api::AppState::field_scoring_stats` to resolve
    /// `doc_len(global_doc_id)` through the right segment
    /// (`partition_point` over `doc_base`) once `segment_count() > 1` —
    /// the `segment_count() == 1` fast path there uses
    /// [`Self::field_stats`] directly instead (zero-copy, no `Vec`
    /// allocation), so this is only ever called in the genuinely
    /// multi-segment case.
    pub fn field_stats_segments(&self, field: &str) -> Vec<(u32, &FieldLengthStats)> {
        self.segments
            .iter()
            .filter_map(|segment| {
                segment
                    .field_stats
                    .get(field)
                    .map(|stats| (segment.doc_base, stats))
            })
            .collect()
    }

    /// Returns the in-memory `field -> FieldLengthStats` map for
    /// `segments[0]`. Plan segments S2: kept for the existing
    /// single-segment callers/tests; [`Self::field_stats_maps`] is the
    /// genuine multi-segment counterpart (used by the memory accounting
    /// walker in `crate::memory`, which must reach every segment's own
    /// map, not just one).
    pub fn field_stats_map(&self) -> &BTreeMap<String, FieldLengthStats> {
        &self.segment().field_stats
    }

    /// Plan segments S2: the `field -> FieldLengthStats` map of EVERY
    /// sealed segment, for `crate::memory`'s byte-accounting walker to
    /// sum over the whole index instead of just `segments[0]`. With
    /// exactly one segment this yields the same single map
    /// [`Self::field_stats_map`] does, wrapped in a one-element `Vec`.
    pub fn field_stats_maps(&self) -> Vec<&BTreeMap<String, FieldLengthStats>> {
        self.segments.iter().map(|s| &s.field_stats).collect()
    }

    /// Returns the names of every field that currently has indexed
    /// postings, in lexicographic order. Used by the memory accounting
    /// helper to enumerate every `(field, term)` pair. Plan segments S1:
    /// single-segment passthrough, see [`Self::terms`]'s doc.
    pub fn field_names(&self) -> Vec<String> {
        self.segment().terms.field_names()
    }

    /// #17 memory accounting: total FST byte size across fields, summed
    /// over every sealed segment (Σ — with one segment, S1, this is that
    /// segment's own byte count, unchanged from before this refactor).
    pub fn fst_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.terms.fst_bytes()).sum()
    }

    /// Lot C Phase 1 memory accounting: real bytes held by the flat
    /// postings buffers (term strings + `doc_ids_flat` + `freqs_flat`,
    /// summed over fields AND over every sealed segment). See
    /// [`crate::postings::TermDictionary::postings_bytes`].
    pub fn postings_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.terms.postings_bytes()).sum()
    }

    /// #17 memory accounting: total bytes held by precomputed roaring
    /// bitmaps, summed over every sealed segment.
    pub fn roaring_bytes(&self) -> u64 {
        self.segments.iter().map(|s| s.terms.roaring_bytes()).sum()
    }

    /// #17 memory accounting: per-term `Vec<BlockMeta>` capacity bytes,
    /// summed over every sealed segment.
    pub fn block_metas_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| s.terms.block_metas_bytes())
            .sum()
    }

    /// Plan segments S5 (`docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §"Dimensionnement S5"): RESIDENT per-term CSR/directory metadata
    /// bytes (`offsets`, `block_offsets`, `segment_descriptors`,
    /// `block_directory`, `block_dir_offsets`) that no other gauge counted
    /// before this — see
    /// [`crate::postings::TermDictionary::postings_directory_bytes`] for
    /// la justification complète. S5b déverse les cinq tableaux de service
    /// sous `SURCH_POSTINGS_DISK`, mais P3 conserve les digests BLAKE3 et
    /// descripteurs de pages ; cette jauge les compte sur tous les segments
    /// scellés.
    pub fn postings_directory_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| s.terms.postings_directory_bytes())
            .sum()
    }

    /// Agrège les compteurs P3 de tous les segments scellés. Les réponses de
    /// recherche restent indépendantes de ces métriques : elles servent au
    /// gate mémoire/intégrité et à diagnostiquer un déclin vers le générique.
    pub fn postings_p2_integrity_metrics(&self) -> P2IntegrityMetrics {
        self.segments
            .iter()
            .fold(P2IntegrityMetrics::default(), |mut total, segment| {
                let metrics = segment.terms.p2_integrity_metrics();
                total.integrity_bytes = total
                    .integrity_bytes
                    .saturating_add(metrics.integrity_bytes);
                total.integrity_pages = total
                    .integrity_pages
                    .saturating_add(metrics.integrity_pages);
                total.verified_bytes = total.verified_bytes.saturating_add(metrics.verified_bytes);
                total.hash_failures = total.hash_failures.saturating_add(metrics.hash_failures);
                total.fallbacks = total.fallbacks.saturating_add(metrics.fallbacks);
                total.fallback_fields = total
                    .fallback_fields
                    .saturating_add(metrics.fallback_fields);
                total.term_occurrences = total
                    .term_occurrences
                    .saturating_add(metrics.term_occurrences);
                total.blocks = total.blocks.saturating_add(metrics.blocks);
                total.fields = total.fields.saturating_add(metrics.fields);
                total.term_payload_bytes = total
                    .term_payload_bytes
                    .saturating_add(metrics.term_payload_bytes);
                total.csr_bytes = total.csr_bytes.saturating_add(metrics.csr_bytes);
                total.directory_bytes = total
                    .directory_bytes
                    .saturating_add(metrics.directory_bytes);
                total
            })
    }

    /// #17c memory accounting: Vec capacity slack across every term's
    /// `Vec<Posting>` and `Vec<u32>` channels. Surfaces the bytes
    /// allocated-but-unused after the FST build — typically up to ~50 %
    /// of the live `postings_bytes` because of `Vec`'s geometric growth
    /// (~doubling) leaving the last realloc half-filled. Summed over
    /// every sealed segment.
    pub fn postings_capacity_slack_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| s.terms.postings_capacity_slack_bytes())
            .sum()
    }

    /// Lot C `C1a-batché`: bytes physically written to the SHADOW disk
    /// postings segment (`surch_index_disk_postings_bytes`), summed over
    /// every sealed segment. See
    /// [`crate::postings::TermDictionary::postings_segment_bytes`] — this
    /// is a raw disk-footprint measurement, deliberately NOT part of
    /// [`crate::memory::MemoryUsage`] (the segment is SHADOW: the same
    /// bytes are, today, ALSO fully resident via `postings_bytes`, so
    /// adding this in would double-count against the RAM total).
    pub fn postings_segment_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| s.terms.postings_segment_bytes())
            .sum()
    }

    /// Lot C `C1a-batché` hardening: number of terms with no disk
    /// coverage because their FoR encode failed at build time
    /// (`surch_index_disk_postings_skipped_terms`), summed over every
    /// sealed segment. See
    /// [`crate::postings::TermDictionary::postings_segment_skipped_terms`]
    /// for the diagnostic pairing with [`Self::postings_segment_bytes`].
    pub fn postings_segment_skipped_terms(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| s.terms.postings_segment_skipped_terms())
            .sum()
    }

    /// D2 : ventilation cumulée des octets écrits par le codec de postings
    /// (canal doc_id, canal freq, blocs, blocs à canal freq omis), sommée
    /// sur tous les segments portés par l'index — le segment actif compris
    /// dès qu'il a été construit, comme [`Self::postings_segment_bytes`].
    /// Alimente les jauges
    /// `surch_index_postings_codec_*` — sans elles, un canal `freq` qui ne
    /// s'omettrait jamais rendrait le gain disque annoncé invérifiable.
    pub fn postings_codec_stats(&self) -> BlockedEncodeStats {
        let mut total = BlockedEncodeStats::default();
        for segment in &self.segments {
            total.merge(segment.terms.postings_codec_stats());
        }
        total
    }

    /// Plan segments S5c: raw disk-footprint of the sub-field spill
    /// segments (`surch_index_disk_subfield_values_bytes`), summed over
    /// every sealed segment — mirrors [`Self::postings_segment_bytes`]'s
    /// pairing with `subfield_values_bytes`: deliberately NOT part of
    /// [`crate::memory::MemoryUsage`] (these are bytes ON DISK/page-cache,
    /// the RAM the same values used to occupy is exactly what
    /// `subfield_values_bytes` stops counting once spilled — summing both
    /// would double-count nothing, but they measure different axes: RAM
    /// vs disk footprint).
    pub fn subfield_segment_bytes(&self) -> u64 {
        self.segments
            .iter()
            .filter_map(|s| s.subfield_segment.as_ref())
            .map(|store| store.bytes_written())
            .sum()
    }

    /// #17c memory accounting: taille on-heap du `PostingsBuilder` retenu.
    /// Lot 1.5 garde le builder live entre rebuilds incrémentaux, donc
    /// pour 1.36 M docs ça peut peser GROS et n'était pas compté ailleurs.
    /// Suspect #1 du gap heap ~4 GiB sur deces (cf docs/paper/scoreboard-2026-06-10-mesured.md).
    /// Unaffected by the segments refactor: `postings_builder` is the
    /// active builder, not sealed segment state.
    pub fn postings_builder_bytes(&self) -> u64 {
        self.postings_builder.memory_bytes()
    }

    /// #17c walker complet: real heap bytes held by the `live_docs`
    /// presence bitmap (Lot C Phase 1 lever A), summed over every sealed
    /// segment. One bit per doc_id, resized to the highest doc_id seen —
    /// replaces the previous `BTreeSet<u32>` lazy approximation (~32
    /// B/entry incl. node overhead, ~43 MiB on the deces 1.36 M corpus)
    /// with an exact `bits.capacity()` read (~170 KiB on the same
    /// corpus).
    pub fn live_docs_bytes(&self) -> u64 {
        self.segments
            .iter()
            .map(|s| s.live_docs.memory_bytes())
            .sum()
    }

    /// Returns the in-memory prefix-postings side table. Empty for fields
    /// that did not declare `index_prefixes`, and empty while the postings
    /// stay on disk (memory lot M3): it lists heap sets, not which prefixes
    /// exist (see [`Self::field_has_prefix_postings`] and
    /// [`Self::prefix_postings`]). Its one caller, the memory accounting
    /// helper, counts heap bytes, so 0 there is the resident heap.
    pub fn prefix_postings_map(&self) -> &BTreeMap<String, BTreeMap<String, RoaringDocSet>> {
        &self.prefix_postings
    }

    pub(crate) fn prefix_maps(&self) -> impl Iterator<Item = &PrefixMap> {
        self.frozen_prefixes
            .iter()
            .map(|layer| &layer.sets)
            .chain(std::iter::once(&self.prefix_postings))
            .map(Arc::as_ref)
    }

    pub fn prefix_layer_count(&self) -> usize {
        self.frozen_prefixes.len() + usize::from(!self.prefix_postings.is_empty())
    }

    /// Snapshot accounting by Arc identity. The writer only enumerates
    /// identities. Size estimation runs on an immutable scroll view.
    pub fn scroll_allocations(&self, measure: bool) -> Vec<(usize, u64)> {
        let mut out = Vec::new();
        let mut part = Self::default();
        for segment in &self.segments {
            let bytes = if measure {
                part.segments = vec![segment.clone()].into();
                crate::memory::document_index_memory_usage(&part).total_bytes()
            } else {
                0
            };
            out.push((Arc::as_ptr(segment) as usize, bytes));
        }
        for layer in self
            .frozen_prefixes
            .iter()
            .map(|layer| &layer.sets)
            .chain(std::iter::once(&self.prefix_postings))
        {
            let bytes = if measure {
                part.prefix_postings = layer.clone();
                crate::memory::prefix_postings_bytes(&part)
            } else {
                0
            };
            out.push((Arc::as_ptr(layer) as usize, bytes));
        }
        if let Some(disk) = &self.prefix_disk {
            out.push((
                Arc::as_ptr(disk) as usize,
                if measure {
                    self.disk_prefix_heap_bytes()
                } else {
                    0
                },
            ));
        }
        out
    }

    /// Test hook: whether another index, or a merge in progress, holds one of
    /// the segments.
    #[doc(hidden)]
    pub fn shares_segments(&self) -> bool {
        self.segments.iter().any(|s| Arc::strong_count(s) > 1)
    }

    /// A6 phase 2: lookup the write-time prefix postings for `(field, prefix)`.
    ///
    /// Returns `Some(&RoaringDocSet)` iff `field` was indexed with
    /// `index_prefixes` AND `prefix` has a length (in chars) within
    /// `[min_chars..=max_chars]` of that mapping. Callers that fall outside
    /// the bounds must fall back to the source-scan path.
    ///
    /// Memory lot M3: borrowed from the heap, or read from the state file
    /// when the index was reopened with its prefix postings on disk (shared
    /// with the read cache; a read failure panics, see
    /// `PrefixPostingsOnDisk::get`).
    pub fn prefix_postings(&self, field: &str, prefix: &str) -> Option<PrefixSet<'_>> {
        if self.has_tombstones {
            let mut filtered = RoaringDocSet::default();
            if let Some(disk) = &self.prefix_disk {
                let raw = disk.get(field, prefix)?;
                for id in raw.iter() {
                    if self.is_live(id) {
                        filtered.insert(id);
                    }
                }
            } else {
                let mut any = false;
                for set in self.prefix_maps().filter_map(|m| m.get(field)?.get(prefix)) {
                    any = true;
                    for id in set.iter() {
                        if self.is_live(id) {
                            filtered.insert(id);
                        }
                    }
                }
                if !any {
                    return None;
                }
            }
            return (!filtered.is_empty()).then(|| PrefixSet::Terms(Arc::new(filtered)));
        }
        if let Some(disk) = &self.prefix_disk {
            return disk.get(field, prefix).map(PrefixSet::Disk);
        }
        let mut sets = self.prefix_maps().filter_map(|m| m.get(field)?.get(prefix));
        let first = sets.next()?;
        let Some(second) = sets.next() else {
            return Some(PrefixSet::Heap(first));
        };
        let mut union = first.clone();
        for set in std::iter::once(second).chain(sets) {
            for id in set.iter() {
                union.insert(id);
            }
        }
        Some(PrefixSet::Terms(Arc::new(union)))
    }

    /// Checked form of [`Self::prefix_postings`] (round-7 P2): `Ok(None)` when
    /// nothing holds the prefix, `Err` when the on-disk list could not be read
    /// — where the infallible form panics through the router's panic layer, the
    /// API answers its typed `prefix_read_error` 500 instead. The heap path has
    /// no read failure to report.
    pub fn prefix_postings_checked(
        &self,
        field: &str,
        prefix: &str,
    ) -> core::result::Result<Option<PrefixSet<'_>>, PostingsReadError> {
        if let Some(disk) = &self.prefix_disk {
            return match disk.get_checked(field, prefix) {
                Some(Ok(set)) => {
                    if !self.has_tombstones {
                        return Ok(Some(PrefixSet::Disk(set)));
                    }
                    let mut filtered = RoaringDocSet::default();
                    for id in set.iter() {
                        if self.is_live(id) {
                            filtered.insert(id);
                        }
                    }
                    Ok((!filtered.is_empty()).then(|| PrefixSet::Terms(Arc::new(filtered))))
                }
                Some(Err(err)) => Err(err),
                None => Ok(None),
            };
        }
        Ok(self.prefix_postings(field, prefix))
    }

    /// Live cardinality from the prefix table.
    pub fn prefix_postings_count(&self, field: &str, prefix: &str) -> u64 {
        if self.has_tombstones {
            return self
                .prefix_postings(field, prefix)
                .map_or(0, |set| set.len() as u64);
        }
        self.prefix_postings_raw_count(field, prefix)
    }

    /// Raw (unfiltered) cardinality from the prefix table without loading ids.
    /// Used by the persist encoder so the persisted count always matches the
    /// raw id list written immediately after it.
    pub(crate) fn prefix_postings_raw_count(&self, field: &str, prefix: &str) -> u64 {
        if let Some(disk) = &self.prefix_disk {
            return disk.postings_count(field, prefix);
        }
        self.prefix_maps()
            .filter_map(|m| m.get(field)?.get(prefix))
            .map(|s| s.len() as u64)
            .sum()
    }

    /// Memory lot M3: whether the prefix postings are read from the state
    /// file rather than held in the heap.
    pub fn prefix_postings_on_disk(&self) -> bool {
        self.prefix_disk.is_some()
    }

    /// Memory lot M3: the prefix postings left on disk read back into heap
    /// sets (`None` when they are already in the heap), for a writer that
    /// reads them before taking its write lock.
    pub fn prefix_postings_read_back(
        &self,
    ) -> Option<surch_store::persist::Result<PrefixReadBack>> {
        self.prefix_disk.as_ref().map(|disk| {
            disk.to_heap().map(|sets| PrefixReadBack {
                sets,
                from: Arc::clone(disk),
            })
        })
    }

    /// Memory lot M3: installs [`Self::prefix_postings_read_back`]'s sets,
    /// only into the very postings they were read from (never into an index
    /// replaced or written in the meantime).
    pub fn install_prefix_postings(&mut self, read_back: PrefixReadBack) {
        if self
            .prefix_disk
            .as_ref()
            .is_some_and(|disk| Arc::ptr_eq(disk, &read_back.from))
        {
            self.prefix_disk = None;
            self.prefix_postings = read_back.sets.into();
        }
    }

    /// Memory lot M3: read prefix postings left on disk back into the heap,
    /// before a write mutates them. The disk postings are dropped only once
    /// the read back succeeded: on failure the write is refused with
    /// [`DocumentIndexError::PrefixPostingsUnreadable`] (no panic under the
    /// caller's write lock) and the index keeps serving its postings.
    pub fn materialize_prefix_postings(&mut self) -> Result<()> {
        let Some(disk) = self.prefix_disk.as_ref() else {
            return Ok(());
        };
        let heap = disk.to_heap().map_err(|error| {
            tracing::error!(%error, "prefix postings cannot be read back; write refused");
            DocumentIndexError::PrefixPostingsUnreadable
        })?;
        self.prefix_postings = heap.into();
        self.prefix_disk = None;
        Ok(())
    }

    /// Whether `field` carries an `index_prefixes` write-time postings list.
    /// Used by the query path to decide between the postings-backed lookup
    /// and the source-scan fallback.
    pub fn field_has_prefix_postings(&self, field: &str) -> bool {
        self.prefix_maps().any(|m| m.contains_key(field))
            || self
                .prefix_disk
                .as_ref()
                .is_some_and(|disk| disk.has_field(field))
    }

    /// A6 phase 3: union of doc ids across every term of `field` whose
    /// bytes start with `prefix`. Delegates to
    /// [`TermDictionary::prefix_doc_ids`]; see that method for the cost
    /// model. The keyword-prefix iterator uses this on fields that did
    /// not declare `index_prefixes` (e.g. matchID's `DATE_NAISSANCE`).
    /// Plan segments S1: genuine union over every sealed segment's own
    /// `BTreeSet<u32>` — with one segment (S1) this collects exactly the
    /// same set the previous direct-field call returned (a `BTreeSet`
    /// built from one source is identical to that source).
    pub fn term_prefix_doc_ids(&self, field: &str, prefix: &str) -> BTreeSet<u32> {
        // MVP L1b: the RAM `doc_ids_flat` channel read by
        // `TermDictionary::prefix_doc_ids` is intentionally empty on a
        // disk-backed or multi-segment-decoded layout, which made a keyword
        // prefix silently match nothing there. Walk the FST range and fetch
        // each term's postings through the layout-aware `term_doc_ids`.
        if self.postings_disk_backed() {
            let upper = crate::postings::prefix_upper_bound(prefix.as_bytes());
            let upper = match upper.as_deref() {
                Some(bytes) => std::ops::Bound::Excluded(bytes),
                None => std::ops::Bound::Unbounded,
            };
            let mut out = BTreeSet::new();
            for term in self.range_terms(field, std::ops::Bound::Included(prefix.as_bytes()), upper)
            {
                out.extend(self.term_doc_ids(field, &term));
            }
            return out;
        }
        self.segments
            .iter()
            .flat_map(|segment| segment.terms.prefix_doc_ids(field, prefix))
            .collect()
    }

    /// Out-of-bounds prefix lot: the documents holding a term of `field`
    /// that starts with `prefix`, as one set. Elasticsearch answers a
    /// `prefix` query outside a field's `index_prefixes` window with a
    /// prefix query on the base field's terms; this is that set. The union
    /// is folded DIRECTLY into a [`RoaringDocSet`] — no `Vec<u32>` of every
    /// matching id and no `BTreeSet` (on a prefix matching millions of
    /// documents the `Vec` alone is ~110 MiB at 28.9 M ids, the `BTreeSet`
    /// several times that; the roaring bitmap is compact until the
    /// candidate path's own representation).
    ///
    /// Checked (PR #29 review, P0): on a disk-backed or multi-segment
    /// layout every term's postings go through
    /// [`Self::visit_term_doc_ids_checked`], and one unreadable term
    /// fails the WHOLE build — a partial union must never be published as
    /// the exact prefix set. Callers decline (no exact set) on `Err`.
    /// The RAM path reads the resident `doc_ids_flat` channel, which has
    /// no read error to propagate.
    ///
    /// Lot 6a.2: the union is fed block by block straight into the roaring
    /// set, so the `df` identifiers of a term are never materialized.
    pub fn term_prefix_doc_set(
        &self,
        field: &str,
        prefix: &str,
    ) -> core::result::Result<RoaringDocSet, PostingsReadError> {
        let mut set = RoaringDocSet::default();
        if self.postings_disk_backed() {
            let upper = crate::postings::prefix_upper_bound(prefix.as_bytes());
            let upper = match upper.as_deref() {
                Some(bytes) => std::ops::Bound::Excluded(bytes),
                None => std::ops::Bound::Unbounded,
            };
            for term in self.range_terms(field, std::ops::Bound::Included(prefix.as_bytes()), upper)
            {
                self.visit_term_doc_ids_checked(field, &term, |block| {
                    for &doc_id in block {
                        set.insert(doc_id);
                    }
                })?;
            }
        } else {
            for segment in &self.segments {
                segment.terms.extend_prefix_doc_set(field, prefix, &mut set);
            }
        }
        Ok(set)
    }

    /// MVP L1b: terms of `field` in the byte range `(lower, upper)` across
    /// EVERY sealed segment (Lucene `TermRangeQuery` term walk), each term
    /// once, sorted by bytes. FST-only, hence layout-independent: fetch the
    /// postings of each term with [`Self::term_doc_ids`].
    pub fn range_terms(
        &self,
        field: &str,
        lower: std::ops::Bound<&[u8]>,
        upper: std::ops::Bound<&[u8]>,
    ) -> Vec<String> {
        if self.data_segment_count() == 1 {
            return self.segment().terms.range_terms(field, lower, upper);
        }
        let merged: BTreeSet<String> = self
            .segments
            .iter()
            .flat_map(|segment| segment.terms.range_terms(field, lower, upper))
            .collect();
        merged.into_iter().collect()
    }

    /// MVP L1c: every term of `field` across EVERY sealed segment with its
    /// total postings count (the sum of the per-segment document
    /// frequencies — segments cover disjoint doc ids), sorted by bytes, from
    /// the term metadata only (no postings payload read). `None` when a
    /// segment's term table cannot be read.
    pub fn term_doc_freqs(&self, field: &str) -> Option<Vec<(String, u64)>> {
        if self.data_segment_count() == 1 {
            return self.segment().terms.term_doc_freqs(field);
        }
        let mut merged: BTreeMap<String, u64> = BTreeMap::new();
        for segment in &self.segments {
            for (term, count) in segment.terms.term_doc_freqs(field)? {
                *merged.entry(term).or_insert(0) += count;
            }
        }
        Some(merged.into_iter().collect())
    }

    /// MVP L1: fuzzy term expansion of `field` across EVERY sealed segment.
    /// Each segment's FST is walked with the same automaton
    /// ([`TermDictionary::fuzzy_terms`]); a term present in several segments
    /// is reported once (its distance to the query does not depend on the
    /// segment). Result sorted by term bytes. Layout-independent: works on
    /// RAM-resident and disk-backed segments alike, since only the resident
    /// FST is read — callers fetch postings per selected term through
    /// [`Self::postings`] (single RAM segment) or
    /// [`Self::decode_from_segment`] (disk-backed / multi-segment).
    pub fn fuzzy_terms(
        &self,
        field: &str,
        automaton: &crate::fuzzy::DamerauLevenshteinAutomaton,
    ) -> Vec<crate::fuzzy::FuzzyTermHit> {
        // Fuzzy DFA lot: compile the query's automaton once for every
        // segment walk; same hits, edits and order (see
        // `CompiledFuzzyAutomaton`), the interpreted automaton otherwise.
        match automaton.compile() {
            Some(compiled) => self.fuzzy_terms_with(field, &compiled),
            None => self.fuzzy_terms_with(field, automaton),
        }
    }

    fn fuzzy_terms_with<A: crate::fuzzy::FuzzyAutomaton>(
        &self,
        field: &str,
        automaton: &A,
    ) -> Vec<crate::fuzzy::FuzzyTermHit>
    where
        A::State: Clone,
    {
        if self.data_segment_count() == 1 {
            return self.segment().terms.fuzzy_terms(field, automaton);
        }
        // Fuzzy union lot: one walk of the merged dictionary of the field
        // (sorted union of every segment's keys) — the same unique terms,
        // edits and byte order as the per-segment merge below.
        if let Some(union) = self.segments.fuzzy_union(field) {
            return crate::postings::fuzzy_walk(union.fst(), automaton);
        }
        self.fuzzy_terms_segment_walks(field, automaton)
    }

    /// One walk per segment merged by term: the reference of the fuzzy
    /// union (and its fallback).
    fn fuzzy_terms_segment_walks<A: crate::fuzzy::FuzzyAutomaton>(
        &self,
        field: &str,
        automaton: &A,
    ) -> Vec<crate::fuzzy::FuzzyTermHit>
    where
        A::State: Clone,
    {
        let mut merged: BTreeMap<String, u8> = BTreeMap::new();
        for segment in &self.segments {
            for hit in segment.terms.fuzzy_terms(field, automaton) {
                merged.entry(hit.term).or_insert(hit.edits);
            }
        }
        merged
            .into_iter()
            .map(|(term, edits)| crate::fuzzy::FuzzyTermHit { term, edits })
            .collect()
    }

    /// Checked passthrough of [`Self::postings_with_block_metas`] for the
    /// single RAM segment. Callers gate on `!postings_disk_backed()`
    /// (which implies one segment, see that method), exactly like the
    /// lossy form. UNFILTERED like [`Self::postings`]: callers must gate
    /// on `!postings_disk_backed()`.
    pub fn postings_with_block_metas_checked(
        &self,
        field: &str,
        term: &str,
    ) -> CheckedPostings<PostingsList<'_>> {
        debug_assert!(
            !self.has_unpurged_dead(),
            "DocumentIndex::postings_with_block_metas_checked is unfiltered; gate on \
             !postings_disk_backed() (which includes !has_unpurged_dead()) or use a \
             filtered reader"
        );
        self.segment()
            .terms
            .postings_with_block_metas_checked(field, term)
    }

    /// Visiteur vérifié multi-segment (lot 6a.2) : parcourt `(field, term)`
    /// segment par segment et bloc par bloc, en tranches d'identifiants
    /// ordonnées, SANS vecteur global d'identifiants ni de fréquences.
    ///
    /// Les segments couvrent des plages de `doc_id` disjointes et croissantes,
    /// donc la concaténation des tranches visitées est globalement croissante
    /// — le même argument que [`Self::decode_from_segment`]. Chaque segment
    /// est lu selon sa PROPRE disposition : disque →
    /// [`TermDictionary::visit_term_doc_ids_checked`], RAM → sa tranche
    /// résidente, empruntée par tranches de 4 096 identifiants au plus.
    ///
    /// Un terme absent de tous les segments ne visite rien (`Ok(())`) ; un
    /// terme résolu mais illisible, y compris dans le DERNIER segment ou le
    /// dernier bloc, est une [`PostingsReadError`] — l'appelant jette alors
    /// ce qu'il a accumulé, jamais un préfixe de l'union.
    pub fn visit_term_doc_ids_checked(
        &self,
        field: &str,
        term: &str,
        mut visitor: impl FnMut(&[u32]),
    ) -> core::result::Result<(), PostingsReadError> {
        let mut live_buf = Vec::new();
        for (seg_idx, segment) in self.segments.iter().enumerate() {
            let filter = self.has_unpurged_dead.then(|| self.live_filter(seg_idx));
            segment.visit_term_doc_ids_checked(field, term, |block| {
                if let Some(filter) = filter {
                    live_buf.clear();
                    live_buf.extend(block.iter().copied().filter(|&id| filter.is_live(id)));
                    if !live_buf.is_empty() {
                        visitor(&live_buf);
                    }
                } else {
                    visitor(block);
                }
            })?;
        }
        Ok(())
    }

    /// Checked form of [`Self::term_doc_ids`]: `Ok` carries the full
    /// ascending doc-id list (empty when the term is absent from every
    /// segment); a resolved-but-unreadable term is
    /// [`PostingsReadError`], never a partial or empty list. Disk-backed
    /// and multi-segment layouts decode through
    /// [`Self::visit_term_doc_ids_checked`]; the single RAM segment
    /// validates its resident channels through
    /// [`Self::postings_with_block_metas_checked`].
    ///
    /// Lot 6a.2: the list is filled block by block from the verified visitor,
    /// so the frequencies (never used here) are neither materialized nor
    /// re-encoded for this call.
    pub fn term_doc_ids_checked(
        &self,
        field: &str,
        term: &str,
    ) -> core::result::Result<Vec<u32>, PostingsReadError> {
        let mut doc_ids = Vec::new();
        self.visit_term_doc_ids_checked(field, term, |block| {
            doc_ids.extend_from_slice(block);
        })?;
        Ok(doc_ids)
    }

    /// Sum of per-segment term counts, with no postings decode.
    pub fn estimated_term_doc_freq(
        &self,
        field: &str,
        term: &str,
    ) -> std::result::Result<u64, PostingsReadError> {
        self.segments.iter().try_fold(0u64, |total, segment| {
            Ok(total.saturating_add(segment.terms.estimated_term_doc_freq(field, term)?))
        })
    }

    /// Bind a scoring cursor to one term and check its df across every
    /// segment. Attested lists stay on disk until the scorer probes them.
    pub fn term_frequency_cursor(
        &self,
        field: &str,
        term: &str,
    ) -> std::result::Result<TermFrequencyCursor<'_>, PostingsReadError> {
        let mut doc_freq = 0u64;
        let mut decoded = BTreeMap::new();
        for (idx, segment) in self.segments.iter().enumerate() {
            let terms = &segment.terms;
            let local_df = if terms.disk_backed() {
                match terms.attested_term_doc_freq(field, term)? {
                    Some(count) => count,
                    None => {
                        let Some(postings) = terms.decode_from_segment_checked(field, term)? else {
                            continue;
                        };
                        let count = postings.0.len() as u64;
                        decoded.insert(idx, postings);
                        count
                    }
                }
            } else {
                terms
                    .postings_with_block_metas_checked(field, term)?
                    .map_or(0, |list| list.doc_ids().len() as u64)
            };
            doc_freq = doc_freq
                .checked_add(local_df)
                .ok_or(PostingsReadError::Corrupt)?;
        }
        Ok(TermFrequencyCursor {
            index: self,
            field: field.to_owned(),
            term: term.to_owned(),
            doc_freq,
            decoded,
            segment_idx: None,
            postings: None,
            last_target: 0,
            batch_segment: None,
            batch_postings: None,
        })
    }

    /// Intersect a sorted candidate set with a term using checked cursors.
    /// A cursor that cannot be opened declines to the checked full reader.
    pub fn probe_term_doc_ids(
        &self,
        field: &str,
        term: &str,
        mut within: &[u32],
    ) -> CheckedPostings<Vec<u32>> {
        let mut postings = match self.segmented_postings_checked(field, term) {
            Ok(Some(postings)) => postings,
            Ok(None) => return Ok(Some(Vec::new())),
            Err(_) => return Ok(None),
        };
        let mut hits = Vec::new();
        for segment_idx in 0..self.segments.len() {
            let end = self
                .segments
                .get(segment_idx + 1)
                .map_or(within.len(), |next| {
                    within.partition_point(|&id| id < next.doc_base)
                });
            let (targets, rest) = within.split_at(end);
            within = rest;
            let Some(cursor) = postings.cursor_at_mut(segment_idx) else {
                continue;
            };
            if !cursor.should_probe(targets) {
                let (ids, _) = self.segments[segment_idx]
                    .terms
                    .decode_from_segment_checked(field, term)?
                    .ok_or(PostingsReadError::Corrupt)?;
                hits.extend(targets.iter().copied().filter(|&id| {
                    (!self.has_unpurged_dead || self.is_live_in_segment(segment_idx, id))
                        && ids.binary_search(&id).is_ok()
                }));
                continue;
            }
            // Advance consumes the posting it returns. Hold an overshoot
            // in case a later candidate is that very posting.
            let mut current = None;
            for &target in targets {
                if current.is_none_or(|id| id < target) {
                    let advance = cursor.advance_to_canonical_with_status(target);
                    current = match advance {
                        SegmentPostingsAdvance::Found(id) => Some(id),
                        SegmentPostingsAdvance::Exhausted => break,
                        SegmentPostingsAdvance::Error => return Err(PostingsReadError::Corrupt),
                    };
                }
                if current == Some(target) {
                    hits.push(target);
                }
            }
        }
        Ok(Some(hits))
    }

    /// MVP L1: the full doc-id list of `(field, term)` whatever the layout —
    /// the zero-copy RAM channel when the index is a single RAM segment,
    /// otherwise the merged owned decode ([`Self::decode_from_segment`]).
    /// Ascending, one entry per doc. Empty when the term is absent.
    pub fn term_doc_ids(&self, field: &str, term: &str) -> Vec<u32> {
        if self.postings_disk_backed() {
            return self
                .decode_from_segment(field, term)
                .map(|(doc_ids, _freqs)| doc_ids)
                .unwrap_or_default();
        }
        self.postings(field, term)
            .into_iter()
            .flat_map(|postings| postings.map(|posting| posting.doc_id))
            .collect()
    }

    /// Plan segments S1: `Σ` over every sealed segment's live-doc count
    /// — with one segment this is that segment's own `count()`, O(1),
    /// unchanged from before this refactor.
    pub fn live_doc_count(&self) -> usize {
        let total: usize = self.segments.iter().map(|s| s.live_docs.count()).sum();
        if self.has_tombstones {
            total.saturating_sub(self.pending_tombstones.count())
        } else {
            total
        }
    }

    pub fn live_docs(&self) -> Vec<u32> {
        self.doc_ids()
    }

    /// Serial merge of a pre-analyzed document (produced off-lock by the pure
    /// `analyze_document`) into the shared postings builder and side-tables.
    /// This is the ONLY part of bulk indexing that mutates shared state, so it
    /// stays serial; the CPU-heavy analysis runs in parallel beforehand. The
    /// merge is cheap (inserts of already-computed terms) and preserves the
    /// previous serial path's output exactly (documents merged in input order).
    ///
    /// Plan segments S1: `subfield_values`/`field_stats`/`live_docs` now
    /// live on the single active [`Segment`] (mutated in place via
    /// [`Self::segment_mut`]); `prefix_postings`/`postings_builder` stay
    /// direct `DocumentIndex` fields, untouched. The two `segment_mut()`
    /// calls below are scoped to their own block so each mutable borrow
    /// ends before the next `self.prefix_postings`/`self.postings_builder`
    /// statement — same field-mutation order as before this refactor, so
    /// the merged state is identical.
    ///
    /// Plan segments S2: `postings_builder`/`prefix_postings` keep the
    /// GLOBAL `doc_id` unchanged (postings never need a remap — see the
    /// design note on [`Segment`]). The active segment's own eager
    /// columns (`subfield_values`, `field_stats`, `live_docs`) are
    /// indexed by the LOCAL id (`doc_id - active.doc_base`) instead —
    /// with budget flush unset the active segment's `doc_base` is always
    /// `0`, so `local_doc_id == doc_id` and every write below is
    /// byte-for-byte the S1 behaviour.
    /// Merge one pre-analyzed document under `doc_id` into the active segment,
    /// deferring term-dictionary materialization until [`Self::materialize_terms`].
    ///
    /// Duplicate checks run here against the active segment's range and live
    /// bitset before any mutation so a rejected `doc_id` leaves the index intact.
    pub fn merge_preanalyzed(&mut self, doc_id: u32, document: AnalyzedDocument) -> Result<()> {
        let active = self.active_segment();
        let is_duplicate = match doc_id.checked_sub(active.doc_base) {
            None => true,
            Some(local) => active.live_docs.contains(local),
        };
        if is_duplicate {
            return Err(DocumentIndexError::DuplicateDocId { doc_id });
        }
        self.merge_analyzed(doc_id, document)?;
        self.terms_dirty = true;
        Ok(())
    }

    fn merge_analyzed(&mut self, doc_id: u32, document: AnalyzedDocument) -> Result<()> {
        self.materialize_prefix_postings()?;
        let local_doc_id = doc_id.checked_sub(self.active_segment().doc_base).expect(
            "doc_id must be >= the active segment's doc_base (monotonic, \
                 non-reused doc_id invariant)",
        );
        {
            let segment = self.segment_mut();
            for (path, stored) in document.subfield_values {
                segment
                    .subfield_values
                    .entry(path)
                    .or_default()
                    .set(local_doc_id, stored);
            }
        }
        for (field, prefix) in document.prefixes {
            Arc::make_mut(&mut self.prefix_postings)
                .entry(field)
                .or_default()
                .entry(prefix)
                .or_default()
                .insert(doc_id);
        }
        for (field, term, positions) in document.postings {
            // An empty term produced by tokenization is still not indexed;
            // skipping it here keeps one odd value from aborting the merge
            // of the rest of the batch, which used to leave documents
            // missing from the index while their `_source` stayed served.
            // The synthesized empty KEYWORD value is not a tokenization
            // product: it arrives apart (`empty_keyword_values`) and is
            // indexed below through its dedicated builder entry.
            if term.is_empty() {
                continue;
            }
            self.postings_builder.add(field, term, doc_id, positions)?;
        }
        for field in document.empty_keyword_values {
            self.postings_builder
                .add_empty_keyword_value(field, doc_id, vec![0])?;
        }
        {
            let segment = self.segment_mut();
            for (field, doc_len, norms_enabled) in document.field_lengths {
                segment
                    .field_stats
                    .entry(field)
                    .or_default()
                    .record_doc_len(local_doc_id, doc_len, norms_enabled);
            }
            segment.live_docs.insert(local_doc_id);
        }
        self.next_doc_id_hint = self.next_doc_id_hint.max(doc_id.saturating_add(1));
        Ok(())
    }

    /// A10 (Phase 4): stored projected value for `(field_path, doc_id)`.
    ///
    /// Returns `Some(value)` when `field_path` is a declared multi-field
    /// sub-field (`parent.sub`) that was fanned out at write time for this
    /// doc, with the sub-field's analyzer/normalizer already applied. The
    /// query side uses this for `sort`/`agg`/`composite` on `.raw`/`.norm`
    /// without re-normalizing the parent's `_source` on read. Returns `None`
    /// for top-level fields and for docs missing the sub-field value.
    ///
    /// Plan segments S2: `doc_id` is a GLOBAL id; `SubfieldColumn` is
    /// indexed LOCALLY per segment (see [`Segment`]'s doc), so this
    /// resolves the owning segment via `partition_point` over `doc_base`
    /// (segments are always kept in ascending `doc_base` order) before
    /// indexing locally. With exactly one segment `doc_base` is always
    /// `0`, so the fast path below is the exact pre-S2 global lookup.
    ///
    /// Plan segments S5c: this is NOT a hot production path (grep-audited:
    /// only this crate's own tests call it; the real sort/agg reader is
    /// [`Self::subfield_projection`]), so it is allowed to pay a
    /// materialize-then-copy cost on a spilled column — hence `Option<String>`
    /// rather than the previous zero-copy `Option<&str>` (a borrow into a
    /// column that may now be a locally-rebuilt temporary cannot outlive
    /// this call).
    pub fn subfield_value(&self, field_path: &str, doc_id: u32) -> Option<String> {
        if self.data_segment_count() == 1 {
            let segment = self.segment();
            let column = segment.subfield_values.get(field_path)?;
            return column
                .materialized(segment.subfield_segment.as_deref())
                .get(doc_id)
                .map(str::to_string);
        }
        let idx = self.segments.partition_point(|s| s.doc_base <= doc_id);
        if idx == 0 {
            return None;
        }
        let segment = &self.segments[idx - 1];
        let local = doc_id - segment.doc_base;
        let column = segment.subfield_values.get(field_path)?;
        column
            .materialized(segment.subfield_segment.as_deref())
            .get(local)
            .map(str::to_string)
    }

    /// Test hook (PR #32 round 3): overwrite the resident code of global
    /// `doc_id` in `field_path`'s column with `code`, simulating a
    /// corrupt column whose code is outside its dictionary. Returns
    /// `false` when no resident column entry covers the document
    /// (spilled columns keep their codes on disk and are corrupted by
    /// the index-crate tests directly). Unconditional like the
    /// `take_subfield_*_for_test` counters: cross-crate tests compile
    /// this crate without `cfg(test)`.
    #[doc(hidden)]
    pub fn corrupt_subfield_code_for_test(
        &mut self,
        field_path: &str,
        doc_id: u32,
        code: u32,
    ) -> bool {
        let idx = self.segments.partition_point(|s| s.doc_base <= doc_id);
        let Some(slot) = idx.checked_sub(1) else {
            return false;
        };
        // Segments sit behind `Arc`; `make_mut` clones the segment
        // only if another owner still shares it (test hook only).
        let segment = std::sync::Arc::make_mut(
            self.segments
                .get_mut(slot)
                .expect("partition point is in range"),
        );
        let local = (doc_id - segment.doc_base) as usize;
        let Some(column) = segment.subfield_values.get_mut(field_path) else {
            return false;
        };
        if column.disk.is_some() || local >= column.codes.len() {
            return false;
        }
        column.codes[local] = code;
        true
    }

    /// A10 (Phase 4): whether `field_path` carries write-time fanned-out
    /// sub-field projections. Used by the query side to choose between the
    /// stored sub-field and the legacy `lookup_sort_value` parent alias.
    /// Plan segments S1: true iff ANY segment carries the path (with one
    /// segment, identical to the previous single-map lookup).
    pub fn has_subfield_values(&self, field_path: &str) -> bool {
        self.segments
            .iter()
            .any(|segment| segment.subfield_values.contains_key(field_path))
    }

    /// Whether the statistics prove that no document holds two *distinct*
    /// values of `path`. With distinct-term (no-norms) counting (C.1),
    /// `total_terms == doc_count` means at most one distinct term per
    /// document: a repeated identical value (e.g. `["A", "A"]`) remains
    /// single-valued. `false` means "not proven".
    pub fn subfield_is_single_valued(&self, parent: &str, path: &str) -> bool {
        self.segments
            .iter()
            .all(|segment| match segment.field_stats.get(path) {
                Some(stats) => {
                    stats.doc_count > 0
                        && stats.doc_len_dense().is_empty()
                        && stats.total_terms == stats.doc_count
                        && segment
                            .field_stats
                            .get(parent)
                            .is_some_and(|parent| stats.doc_count >= parent.doc_count)
                }
                None => !segment.subfield_values.contains_key(path),
            })
    }

    /// Cross-crate test hook for simulating sealed segments written without sub-field statistics.
    #[doc(hidden)]
    pub fn forget_subfield_stats_for_test(&mut self, field_path: &str) -> usize {
        let mut forgotten = 0;
        for segment in &mut self.segments {
            if segment.field_stats.contains_key(field_path) {
                Arc::make_mut(segment).field_stats.remove(field_path);
                forgotten += 1;
            }
        }
        forgotten
    }

    /// A10 (Phase 4): the per-doc stored sub-field projection map of
    /// `segments[0]`. Plan segments S2: kept for the existing
    /// single-segment callers/tests; [`Self::subfield_values_maps`] is the
    /// genuine multi-segment counterpart.
    pub fn subfield_values_map(&self) -> &BTreeMap<String, SubfieldColumn> {
        &self.segment().subfield_values
    }

    /// Plan segments S2: `(doc_base, subfield_values)` pairs across every
    /// sealed segment, in ascending `doc_base` order. Used by the memory
    /// accounting walker (`crate::memory::subfield_values_bytes`, which
    /// only needs the byte totals, `doc_base` unused there) and by
    /// `surch-api::AppState::subfield_projection` (sort/agg on a
    /// `.raw`/`.norm` sub-field), which DOES need `doc_base`:
    /// `SubfieldColumn::iter()`'s yielded `doc_id`s are LOCAL to their
    /// owning segment (see [`Segment`]'s doc), so a caller resolving a
    /// GLOBAL doc_id (e.g. `uid_for_doc_id`) must add the segment's own
    /// `doc_base` back. With exactly one segment this yields the same
    /// single map [`Self::subfield_values_map`] does (with `doc_base ==
    /// 0`), wrapped in a one-element `Vec`.
    pub fn subfield_values_maps(&self) -> Vec<(u32, &BTreeMap<String, SubfieldColumn>)> {
        self.segments
            .iter()
            .map(|s| (s.doc_base, &s.subfield_values))
            .collect()
    }

    /// Plan segments S5c (`docs/paper/design-segments-pic-borne-2026-07-05.md`
    /// §S5c): GLOBAL `(doc_id, value)` pairs for `field_path` across every
    /// sealed segment that declares it, transparently materializing any
    /// disk-spilled [`SubfieldColumn`] (one bulk `pread` per source
    /// segment via [`SubfieldColumn::materialized_result`], never one per doc —
    /// matches the full-column-scan access pattern the design doc's §S5c
    /// study found for `AppState::subfield_projection`'s sort/agg reader,
    /// the sole production caller of this method). Returns `Ok(None)` iff no
    /// segment ever declared the path (mirrors [`Self::has_subfield_values`]).
    /// A column that cannot be read back, or a code outside its dictionary,
    /// is a [`SubfieldColumnReadError`], never missing pairs.
    ///
    /// Replaces the historical pattern of the caller walking
    /// [`Self::subfield_values_maps`] and calling `SubfieldColumn::iter()`
    /// itself: that pattern cannot survive a spilled column (it has no way
    /// to hand the owning segment's `subfield_segment` file handle back to
    /// `iter()`), so the whole "resolve segment, materialize, offset
    /// `doc_base`" plumbing now lives here, next to the segment/disk
    /// internals it depends on.
    /// MVP L1c: visit `field_path`'s column segment by segment, as
    /// `(doc_base, column)` with the column materialized (a disk-spilled
    /// column is read back with the same grouped `pread`s as
    /// [`Self::subfield_projection`], one segment at a time, and dropped
    /// before the next one). `wanted(start, end)` is asked first with the
    /// segment's GLOBAL doc-id range `[start, end)`; a segment it rejects
    /// is skipped without any I/O. Returns `Ok(false)` iff no segment
    /// declares the path (same contract as [`Self::has_subfield_values`]).
    /// The first error, a [`SubfieldColumnReadError`] or one returned by
    /// `visit`, ends the walk: no later segment is asked for, read or
    /// visited, and the caller must discard what it already visited.
    ///
    /// PR #32 round 3: this whole-column reader is the LARGE matched-set
    /// path; small sets use
    /// [`Self::for_each_subfield_value_streaming`] instead.
    ///
    /// Terms429 lot 1 (§5.3): `checkpoint` is polled before each
    /// wanted segment is materialised and after each visit, so a
    /// cancellation stops the walk without reading later segments.
    /// It returns the walk's error type: a cancellation must travel
    /// as its own error, never as a `false` from `wanted` (which
    /// would silently skip a segment the caller required).
    pub fn for_each_subfield_column_checked<E: From<SubfieldColumnReadError>>(
        &self,
        field_path: &str,
        mut wanted: impl FnMut(u32, u32) -> bool,
        mut visit: impl FnMut(u32, &SubfieldColumn) -> std::result::Result<(), E>,
        mut checkpoint: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<bool, E> {
        let mut found = false;
        for (position, segment) in self.segments.iter().enumerate() {
            let Some(column) = segment.subfield_values.get(field_path) else {
                continue;
            };
            found = true;
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            if !wanted(segment.doc_base, end) {
                continue;
            }
            checkpoint()?;
            let materialized =
                column.materialized_result(segment.subfield_segment.as_deref(), field_path)?;
            visit(segment.doc_base, &materialized)?;
            checkpoint()?;
        }
        Ok(found)
    }

    /// [`Self::for_each_subfield_column_checked`] without cancellation
    /// checkpoints: the historical walk, with its exact error surface
    /// and `found` contract.
    pub fn for_each_subfield_column<E: From<SubfieldColumnReadError>>(
        &self,
        field_path: &str,
        wanted: impl FnMut(u32, u32) -> bool,
        visit: impl FnMut(u32, &SubfieldColumn) -> std::result::Result<(), E>,
    ) -> std::result::Result<bool, E> {
        self.for_each_subfield_column_checked(field_path, wanted, visit, || Ok(()))
    }

    /// Disposable health probe (429 lot): validate every segment
    /// declaring `field_path` with EXACTLY the error surface of
    /// [`Self::subfield_projection`] — each column materialised once
    /// through [`SubfieldColumn::materialized_result`] (a spilled
    /// column read back whole: dictionary offsets, dictionary bytes
    /// and codes, so a truncated interior block fails here just as it
    /// does there; a resident column borrowed in place), then every
    /// code checked against its dictionary — and dropped before the
    /// next segment. Nothing is retained: the only extra memory live
    /// at once is one segment's materialised column, held only for
    /// the visit. Returns `Ok(false)` iff no segment declares the
    /// path, and the same [`SubfieldColumnReadError`] naming
    /// `field_path` as the projection on the first unreadable segment
    /// or out-of-range code, matched or not. The general search path
    /// runs this probe before streaming the matched documents'
    /// values, so a large matched set keeps the whole-index path's
    /// decision-D3 answer (500 even when the unreadable segment holds
    /// no matched document) without retaining its O(index) maps.
    pub fn validate_subfield_column(
        &self,
        field_path: &str,
    ) -> std::result::Result<bool, SubfieldColumnReadError> {
        self.validate_subfield_column_checked(field_path, || Ok(()))
    }

    /// Checkpointed form of [`Self::validate_subfield_column`]
    /// (terms429 lot 1, §5.3): same validation and error surface,
    /// but `checkpoint` is polled before each segment materialisation
    /// (via the checked walk), between 1024-code chunks of the code
    /// scan, and after each segment. A checkpoint error ends the
    /// probe at once — no later segment is read — and travels as
    /// `E`, distinct from a [`SubfieldColumnReadError`], so callers
    /// arbitrate cancellation instead of answering the column 500.
    pub fn validate_subfield_column_checked<E: From<SubfieldColumnReadError>>(
        &self,
        field_path: &str,
        checkpoint: impl FnMut() -> std::result::Result<(), E>,
    ) -> std::result::Result<bool, E> {
        // One checkpoint shared by the walk (segment boundaries) and
        // the code scan (inside the visit): calls are sequential, so
        // a RefCell borrow per poll never overlaps.
        let checkpoint = std::cell::RefCell::new(checkpoint);
        self.for_each_subfield_column_checked(
            field_path,
            |_, _| true,
            |_, column| {
                let dict_len = column.dict().len();
                for chunk in column.codes().chunks(1024) {
                    if chunk
                        .iter()
                        .any(|&code| code != SubfieldColumn::ABSENT && code as usize >= dict_len)
                    {
                        return Err(column_error(field_path).into());
                    }
                    checkpoint.borrow_mut()()?;
                }
                Ok(())
            },
            || checkpoint.borrow_mut()(),
        )
    }

    /// PR #32 round 3 (small matched sets only): stream `field_path`'s
    /// stored values over an
    /// ascending, unique id iterator, visiting `(global_doc_id, value)`
    /// once per id that carries a value, in ascending order. Ids are
    /// pulled lazily in blocks of [`STREAMING_ID_BLOCK`] — the caller
    /// never materialises its whole matched set for this read — and
    /// each touched segment is served by one
    /// [`SelectiveSubfieldColumn`]: resident columns zero-copy, spilled
    /// columns by capped code blocks plus per-code dictionary reads
    /// (a whole dictionary only when it is O(matched in the segment),
    /// see [`SelectiveSubfieldColumn`]). `segment_count(start, end)`
    /// reports how many of the ids fall in a segment's global range
    /// (the whole-dictionary decision needs it before the ids arrive);
    /// it is asked only for segments declaring the path. Returns
    /// `false` iff no segment declares the path; a spilled column a
    /// visited id actually reads cannot be read back is a
    /// [`SubfieldColumnReadError`] naming `field_path`, never a
    /// silently emptied value — values already visited must be
    /// discarded by the caller. A segment no id reaches into is never
    /// read and cannot fail.
    pub fn for_each_subfield_value_streaming(
        &self,
        field_path: &str,
        mut segment_count: impl FnMut(u32, u32) -> usize,
        ids: impl Iterator<Item = u32>,
        mut visit: impl FnMut(u32, &str),
    ) -> std::result::Result<bool, SubfieldColumnReadError> {
        if !self.has_subfield_values(field_path) {
            return Ok(false);
        }
        let mut ids = ids.peekable();
        let mut block: Vec<u32> = Vec::new();
        for (position, segment) in self.segments.iter().enumerate() {
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            while ids.peek().is_some_and(|id| *id < segment.doc_base) {
                ids.next();
            }
            let Some(column) = segment.subfield_values.get(field_path) else {
                while ids.peek().is_some_and(|id| *id < end) {
                    ids.next();
                }
                continue;
            };
            let mut provider = SelectiveSubfieldColumn::new(
                column,
                segment.subfield_segment.as_deref(),
                field_path,
                segment_count(segment.doc_base, end),
            );
            loop {
                block.clear();
                while block.len() < STREAMING_ID_BLOCK && ids.peek().is_some_and(|id| *id < end) {
                    let id = ids.next().expect("peeked id is present");
                    block.push(id - segment.doc_base);
                }
                if block.is_empty() {
                    break;
                }
                for &local in &block {
                    if let Some(value) = provider.value_at(local)? {
                        visit(segment.doc_base + local, value);
                    }
                }
            }
        }
        Ok(true)
    }

    pub fn subfield_projection(
        &self,
        field_path: &str,
    ) -> std::result::Result<Option<BTreeMap<u32, String>>, SubfieldColumnReadError> {
        let mut found = false;
        let mut projection = BTreeMap::new();
        for segment in &self.segments {
            let Some(column) = segment.subfield_values.get(field_path) else {
                continue;
            };
            found = true;
            let materialized =
                column.materialized_result(segment.subfield_segment.as_deref(), field_path)?;
            for (local, &code) in materialized.codes.iter().enumerate() {
                if code == SubfieldColumn::ABSENT {
                    continue;
                }
                let value = materialized
                    .dict
                    .get(code as usize)
                    .ok_or_else(|| column_error(field_path))?;
                projection.insert(segment.doc_base + local as u32, value.to_string());
            }
        }
        Ok(found.then_some(projection))
    }

    /// Bounded keyword-sort reader, once per request: an owned
    /// snapshot of `field_path`'s column in every segment `ids`
    /// reaches into (each touched segment column materialised exactly
    /// once), for chunked callers that look values up by id as they
    /// go. `Ok(None)` iff no segment ever declared the path; a spilled
    /// column that cannot be read back is an
    /// [`SubfieldColumnReadError`], never a silently emptied value.
    pub fn subfield_snapshot_for_ids(
        &self,
        field_path: &str,
        ids: &[u32],
    ) -> std::result::Result<Option<SubfieldValuesSnapshot>, SubfieldColumnReadError> {
        if !self.has_subfield_values(field_path) {
            return Ok(None);
        }
        let mut segments = Vec::new();
        for (position, segment) in self.segments.iter().enumerate() {
            let Some(column) = segment.subfield_values.get(field_path) else {
                continue;
            };
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            if !ids.iter().any(|id| *id >= segment.doc_base && *id < end) {
                continue;
            }
            let owned = match column
                .materialized_result(segment.subfield_segment.as_deref(), field_path)?
            {
                Cow::Borrowed(borrowed) => SubfieldColumn {
                    dict: borrowed.dict.clone(),
                    codes: borrowed.codes.clone(),
                    intern_index: HashMap::new(),
                    disk: None,
                    ordinal: OrdinalSlot::default(),
                    extras: ExtrasSlot::default(),
                },
                Cow::Owned(owned) => owned,
            };
            segments.push((segment.doc_base, end, owned));
        }
        Ok(Some(SubfieldValuesSnapshot { segments }))
    }

    /// Bounded keyword-sort reader: the stored value of `field_path` for
    /// every id of `ids`, aligned with `ids` (`None` element = the
    /// document carries no value). `Ok(None)` iff no segment ever
    /// declared the path (the caller keeps its legacy fallback); a
    /// spilled column that cannot be read back is an
    /// [`SubfieldColumnReadError`], never a silently emptied value.
    /// Each segment's column is materialized at most once here, and only
    /// when `ids` actually reaches into that segment — the caller keeps
    /// this bounded by calling it per chunk of candidate ids.
    ///
    /// PR #32 round 3: this is main's whole-column reader, kept for
    /// LARGE id sets (the caller gates: more than 2 048 ids); small id
    /// sets use [`Self::subfield_values_for_ids_selective`].
    pub fn subfield_values_for_ids(
        &self,
        field_path: &str,
        ids: &[u32],
    ) -> std::result::Result<Option<Vec<Option<String>>>, SubfieldColumnReadError> {
        if !self.has_subfield_values(field_path) {
            return Ok(None);
        }
        let mut values = vec![None; ids.len()];
        for (position, segment) in self.segments.iter().enumerate() {
            let Some(column) = segment.subfield_values.get(field_path) else {
                continue;
            };
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            if !ids.iter().any(|id| *id >= segment.doc_base && *id < end) {
                continue;
            }
            let materialized =
                column.materialized_result(segment.subfield_segment.as_deref(), field_path)?;
            for (slot, &id) in ids.iter().enumerate() {
                if id >= segment.doc_base && id < end {
                    values[slot] = materialized.get(id - segment.doc_base).map(str::to_string);
                }
            }
        }
        Ok(Some(values))
    }

    /// Bounded reader (PR #32 round 3, SMALL id sets only — callers
    /// gate on at most 2 048 ids): the stored value of `field_path` for
    /// every id of `ids`, aligned with `ids` (`None` element = the
    /// document carries no value; `ids` need not be sorted). `Ok(None)`
    /// iff no segment ever declared the path (the caller keeps its
    /// legacy fallback); a spilled column a requested id reads cannot
    /// be read back — or a code outside the dictionary — is a
    /// [`SubfieldColumnReadError`], never a silently emptied or missing
    /// value. Reads are selective: each touched segment serves its ids
    /// through ONE capped [`SelectiveSubfieldColumn`] for the whole
    /// call (code blocks plus per-code or provably-bounded whole
    /// dictionary reads), never a whole-column materialisation; a
    /// segment no id reaches into is not read.
    pub fn subfield_values_for_ids_selective(
        &self,
        field_path: &str,
        ids: &[u32],
    ) -> std::result::Result<Option<Vec<Option<String>>>, SubfieldColumnReadError> {
        if !self.has_subfield_values(field_path) {
            return Ok(None);
        }
        let mut values = vec![None; ids.len()];
        for (position, segment) in self.segments.iter().enumerate() {
            let Some(column) = segment.subfield_values.get(field_path) else {
                continue;
            };
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            // (local id, slot) hits in this segment, ascending by local
            // id for the selective reader's block cache.
            let mut hits: Vec<(u32, usize)> = Vec::new();
            for (slot, &id) in ids.iter().enumerate() {
                if id >= segment.doc_base && id < end {
                    hits.push((id - segment.doc_base, slot));
                }
            }
            if hits.is_empty() {
                continue;
            }
            hits.sort_unstable();
            let mut provider = SelectiveSubfieldColumn::new(
                column,
                segment.subfield_segment.as_deref(),
                field_path,
                hits.len(),
            );
            for (local, slot) in hits {
                values[slot] = provider.value_at(local)?.map(str::to_string);
            }
        }
        Ok(Some(values))
    }

    /// Bounded keyword-sort reader, multi-field: `visit(global_doc_id,
    /// values)` once per id of `ids` (ascending, deduplicated), where
    /// `values[i]` is the stored value of `field_paths[i]` for that
    /// document (`None` = no value, or the owning segment never declared
    /// the path). Segments are visited in ascending order and each
    /// segment's columns are materialized at most once, so the whole
    /// pass over `ids` reads every touched column exactly once. Returns
    /// one `found` flag per path (`true` iff some segment declares it);
    /// a spilled column that cannot be read back aborts the pass with
    /// [`SubfieldColumnReadError`] — values already visited must be
    /// discarded by the caller, never answered partially.
    ///
    /// PR #32 round 3: this is main's whole-column reader (values
    /// borrowed from the materialized columns), kept for LARGE id sets
    /// (the caller gates: more than 2 048 ids); small id sets use
    /// [`Self::for_each_subfield_values_selective`].
    pub fn for_each_subfield_values(
        &self,
        field_paths: &[&str],
        ids: &[u32],
        mut visit: impl FnMut(u32, &[Option<&str>]),
    ) -> std::result::Result<Vec<bool>, SubfieldColumnReadError> {
        debug_assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "for_each_subfield_values expects ascending unique ids"
        );
        let mut found = vec![false; field_paths.len()];
        let mut next = 0_usize;
        for (position, segment) in self.segments.iter().enumerate() {
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            while next < ids.len() && ids[next] < segment.doc_base {
                // An id below this segment belongs to no segment (only
                // possible before the first): report every path missing.
                visit(ids[next], &vec![None; field_paths.len()]);
                next += 1;
            }
            let slice_end = ids[next..]
                .iter()
                .position(|id| *id >= end)
                .map_or(ids.len(), |offset| next + offset);
            let mut columns: Vec<Option<Cow<'_, SubfieldColumn>>> =
                Vec::with_capacity(field_paths.len());
            for (slot, path) in field_paths.iter().enumerate() {
                match segment.subfield_values.get(*path) {
                    Some(column) => {
                        found[slot] = true;
                        // A segment no candidate reaches into is never
                        // read: its column cannot fail this query.
                        let materialized = (next < slice_end).then(|| {
                            column.materialized_result(segment.subfield_segment.as_deref(), path)
                        });
                        columns.push(match materialized {
                            Some(materialized) => Some(materialized?),
                            None => None,
                        });
                    }
                    None => columns.push(None),
                }
            }
            let mut values: Vec<Option<&str>> = vec![None; field_paths.len()];
            for (offset, &id) in ids[next..slice_end].iter().enumerate() {
                if surch_types::execution::Stage::Scoring.at(offset).is_err() {
                    return Ok(found);
                }
                for (slot, column) in columns.iter().enumerate() {
                    values[slot] = column
                        .as_deref()
                        .and_then(|column| column.get(id - segment.doc_base));
                }
                visit(id, &values);
            }
            next = slice_end;
            if next >= ids.len() {
                break;
            }
        }
        // Ids past the last segment's range (cannot happen for live ids,
        // whose segments cover every assigned doc id): report missing.
        while next < ids.len() {
            visit(ids[next], &vec![None; field_paths.len()]);
            next += 1;
        }
        Ok(found)
    }

    /// Bounded reader, multi-field (PR #32 round 3, SMALL id sets only
    /// — callers gate on at most 2 048 ids): `visit(global_doc_id,
    /// values)` once per id of `ids` (ascending, deduplicated), where
    /// `values[i]` is the stored value of `field_paths[i]` for that
    /// document (`None` = no value, or the owning segment never declared
    /// the path). Segments are visited in ascending order, each touched
    /// segment served by ONE capped [`SelectiveSubfieldColumn`] per
    /// path for the whole pass, so the pass reads every touched
    /// column's requested codes and dictionary entries exactly once and
    /// never materialises a whole spilled column. Returns one `found`
    /// flag per path (`true` iff a segment visited before the ids ran
    /// out declares it); a spilled column a visited id reads cannot be
    /// read back — or a code outside the dictionary — aborts the pass
    /// with [`SubfieldColumnReadError`] — values already visited must
    /// be discarded by the caller, never answered partially.
    pub fn for_each_subfield_values_selective(
        &self,
        field_paths: &[&str],
        ids: &[u32],
        mut visit: impl FnMut(u32, &[Option<&str>]),
    ) -> std::result::Result<Vec<bool>, SubfieldColumnReadError> {
        debug_assert!(
            ids.windows(2).all(|pair| pair[0] < pair[1]),
            "for_each_subfield_values expects ascending unique ids"
        );
        let mut found = vec![false; field_paths.len()];
        let mut next = 0_usize;
        for (position, segment) in self.segments.iter().enumerate() {
            let end = self
                .segments
                .get(position + 1)
                .map_or(u32::MAX, |next| next.doc_base);
            while next < ids.len() && ids[next] < segment.doc_base {
                // An id below this segment belongs to no segment (only
                // possible before the first): report every path missing.
                visit(ids[next], &vec![None; field_paths.len()]);
                next += 1;
            }
            let slice_end = ids[next..]
                .iter()
                .position(|id| *id >= end)
                .map_or(ids.len(), |offset| next + offset);
            let mut providers: Vec<Option<SelectiveSubfieldColumn<'_>>> =
                Vec::with_capacity(field_paths.len());
            for (slot, path) in field_paths.iter().enumerate() {
                match segment.subfield_values.get(*path) {
                    Some(column) => {
                        found[slot] = true;
                        // Provider construction does no I/O: a segment
                        // no candidate reaches into (`next == slice_end`)
                        // never reads, so its column cannot fail.
                        providers.push(Some(SelectiveSubfieldColumn::new(
                            column,
                            segment.subfield_segment.as_deref(),
                            path,
                            slice_end - next,
                        )));
                    }
                    None => providers.push(None),
                }
            }
            // Per-id values are copied into one reused owned buffer
            // (one string per path), then re-borrowed as the
            // `&[Option<&str>]` the visit contract hands out: borrowing
            // every provider at once into a reused buffer cannot
            // re-borrow the providers for the next id. The buffer is
            // O(paths), never O(slice).
            let mut owned: Vec<Option<String>> = vec![None; field_paths.len()];
            for (offset, &id) in ids[next..slice_end].iter().enumerate() {
                if surch_types::execution::Stage::Scoring.at(offset).is_err() {
                    return Ok(found);
                }
                for (slot, provider) in providers.iter_mut().enumerate() {
                    owned[slot] = match provider {
                        Some(provider) => provider
                            .value_at(id - segment.doc_base)?
                            .map(str::to_string),
                        None => None,
                    };
                }
                // Re-borrow the owned buffer for the visit contract.
                // The reference view lives in this iteration's scope
                // (a stack array for the usual few paths, a scoped
                // Vec beyond), so the next id may mutate `owned`.
                if field_paths.len() <= 8 {
                    let mut refs: [Option<&str>; 8] = [None; 8];
                    for (slot, value) in owned.iter().enumerate() {
                        refs[slot] = value.as_deref();
                    }
                    visit(id, &refs[..field_paths.len()]);
                } else {
                    let refs: Vec<Option<&str>> =
                        owned.iter().map(|value| value.as_deref()).collect();
                    visit(id, &refs);
                }
            }
            next = slice_end;
            if next >= ids.len() {
                break;
            }
        }
        // Ids past the last segment's range (cannot happen for live ids,
        // whose segments cover every assigned doc id): report missing.
        while next < ids.len() {
            visit(ids[next], &vec![None; field_paths.len()]);
            next += 1;
        }
        Ok(found)
    }
}

/// Plan segments S3: merge `run`'s per-field [`FieldLengthStats`] into one
/// map, indexed LOCALLY to the merged segment (the run-relative offset —
/// each source segment's own `doc_count` bytes, in run order, see
/// [`merge_live_docs`] for the same offset applied to `live_docs`). For
/// each field present in at least one of `run`'s
/// segments, `doc_count`/`total_terms` are summed directly from each
/// source's own EXACT (non-quantized) fields — never re-derived from
/// `doc_len_dense` (the design doc's explicit warning: that channel is
/// Lucene-`SmallFloat`-quantized, re-deriving `total_terms` from it would
/// drift `avg_doc_len` and break oracle parity) — exactly the same Σ
/// [`DocumentIndex::field_stats_aggregated`] already performs across
/// segments for BM25 stats today. `doc_len_dense` itself is a genuine
/// per-doc concat: each source segment's own dense byte slice, padded
/// with the `0` ("absent") sentinel up to that segment's `doc_count` when
/// short (a field can stop being written before every doc in the source
/// segment, or be entirely absent from a source), so segment `i`'s bytes
/// always land at the SAME local offset the run's doc_id offset uses for
/// `live_docs`/`subfield_values` below.
/// A field with no recorded length anywhere in the run (no norms) keeps an
/// empty column (memory lot M2): offsets only matter for non-zero bytes.
fn merge_field_stats(
    run: &[Arc<Segment>],
    _merged_doc_base: u32,
    live_docs: &LiveDocsBitset,
    filtered_term_stats: Option<&BTreeMap<String, MergedFieldTermStats>>,
) -> MergeResult<BTreeMap<String, FieldLengthStats>> {
    let mut field_names: BTreeSet<&str> = BTreeSet::new();
    for segment in run {
        field_names.extend(segment.field_stats.keys().map(String::as_str));
    }

    let mut merged = BTreeMap::new();
    for field in field_names {
        // Memory lot M2: a field without any recorded length in the run
        // (no norms: keyword, date, numeric) keeps an empty column instead
        // of a run-sized one of zeros; readers treat "empty" and "0" alike
        // (`doc_len` filters `byte > 0` behind `.get`).
        let any_length = run.iter().any(|segment| {
            segment
                .field_stats
                .get(field)
                .is_some_and(|stats| stats.doc_len_dense().iter().any(|&byte| byte > 0))
        });
        let mut doc_len_dense: Vec<u8> = Vec::new();
        if any_length {
            // Exact fit: no growth slack on a run-sized column.
            doc_len_dense.reserve_exact(run.iter().map(|segment| segment.doc_count as usize).sum());
        }
        let mut doc_count = 0u64;
        let mut total_terms = 0u64;
        let mut min_doc_len = 0u64;
        for segment in run {
            let segment_len = segment.doc_count as usize;
            match segment.field_stats.get(field) {
                Some(stats) => {
                    if filtered_term_stats.is_none() {
                        doc_count = doc_count
                            .checked_add(stats.doc_count)
                            .ok_or(MergeError::InvalidRun)?;
                        total_terms = total_terms
                            .checked_add(stats.total_terms)
                            .ok_or(MergeError::InvalidRun)?;
                        if let Some(segment_min) = stats.min_doc_len() {
                            min_doc_len = if min_doc_len == 0 {
                                segment_min
                            } else {
                                min_doc_len.min(segment_min)
                            };
                        }
                    }
                    let bytes = stats.doc_len_dense();
                    if bytes.len() > segment_len {
                        return Err(MergeError::InvalidRun);
                    }
                    if !any_length {
                        continue;
                    }
                    doc_len_dense.extend_from_slice(bytes);
                    if bytes.len() < segment_len {
                        doc_len_dense.resize(doc_len_dense.len() + (segment_len - bytes.len()), 0);
                    }
                }
                None => {
                    if any_length {
                        doc_len_dense.resize(doc_len_dense.len() + segment_len, 0);
                    }
                }
            }
        }
        if let Some(term_stats_by_field) = filtered_term_stats {
            let term_stats = term_stats_by_field.get(field).copied().unwrap_or_default();
            total_terms = term_stats.total_terms;
            if any_length {
                let mut live_doc_count = 0u64;
                let mut live_min_len = 0u64;
                for (local, byte) in doc_len_dense.iter_mut().enumerate() {
                    if *byte == 0 {
                        continue;
                    }
                    if live_docs.contains(local as u32) {
                        live_doc_count += 1;
                        let decoded = small_float::byte4_to_int(*byte) as u64;
                        live_min_len = if live_min_len == 0 {
                            decoded
                        } else {
                            live_min_len.min(decoded)
                        };
                    } else {
                        *byte = 0;
                    }
                }
                if live_doc_count == 0 {
                    doc_len_dense.clear();
                }
                doc_count = live_doc_count;
                min_doc_len = live_min_len;
            } else {
                // No-norms (`DOCS`) field: `total_terms` is Σdf over the
                // surviving terms, not Σfreq — occurrence counts would
                // reintroduce intra-document collisions at merge time.
                // Known perimeter gap: this branch still applies to
                // every no-norms field, including `text` with
                // `norms: false`, whose mono-segment stats now count
                // occurrences (C.1 keyword restriction); no field-type
                // signal reaches this merge context yet.
                doc_count = term_stats.distinct_docs;
                total_terms = term_stats.distinct_term_docs;
                min_doc_len = 0;
            }
            if doc_count == 0 && total_terms == 0 {
                continue;
            }
        }
        merged.insert(
            field.to_string(),
            FieldLengthStats {
                doc_count,
                total_terms,
                doc_len_dense,
                min_doc_len,
            },
        );
    }
    Ok(merged)
}

/// Plan segments S3b (`docs/paper/design-segments-pic-borne-2026-07-05.md`
/// §S3b, "spill incrémental des colonnes fusionnées pendant le merge"):
/// merge `run`'s per-path [`SubfieldColumn`]s into one map, indexed
/// LOCALLY to the merged segment, and (best-effort, when `disk_enabled`)
/// spill every path DIRECTLY into a fresh per-merge [`SubfieldSegment`]
/// file — returned alongside the map for the caller
/// ([`DocumentIndex::merge_segments_run`]) to stash on the merged
/// `Segment` — instead of the pre-S3b two-step "build the whole merged
/// column resident, THEN spill it" (S5c's `seal_subfield_columns`, called
/// after this function used to return a fully resident map).
///
/// The pre-S3b resident build was the diagnosed transient at the corpus's
/// LAST merge tier (design doc, "PLANCHER 28M FINAL"): a run's `Σ
/// doc_count` codes, for EVERY path, held resident simultaneously (all
/// paths are inserted into `merged` before any of them gets spilled) —
/// ~28M × 4 B × (number of sub-field columns). S3b eliminates the "many
/// full columns resident at once" half of that by streaming each path
/// through [`merge_subfield_column_streamed`] (dict pass, then
/// source-by-source codes pass, `append()`ed directly — never a resident
/// `Σ doc_count`-sized `codes` array) — a successfully streamed column's
/// resulting [`SubfieldColumn`] is already spilled (`dict`/`codes` empty)
/// the moment it lands in `merged`. If no spill file can be created, use
/// the checked resident merge. An unreadable source always aborts.
type MergedColumns = (
    BTreeMap<String, SubfieldColumn>,
    Option<Arc<SubfieldSegment>>,
);

fn merge_subfield_values(
    run: &[Arc<Segment>],
    disk_enabled: bool,
    cancel: &AtomicBool,
) -> MergeResult<MergedColumns> {
    let mut paths: BTreeSet<&str> = BTreeSet::new();
    for segment in run {
        paths.extend(segment.subfield_values.keys().map(String::as_str));
    }

    let mut store = disk_enabled.then(|| SubfieldSegment::for_merge("subfields"));

    let mut merged = BTreeMap::new();
    for path in paths {
        if cancel.load(Ordering::Relaxed) {
            return Err(MergeError::Cancelled);
        }
        let mut column = match store.as_mut() {
            Some(store) => merge_subfield_column_streamed(run, path, store, cancel)?,
            None => merge_subfield_column_resident(run, path, cancel)?,
        };
        column.finalize();
        merged.insert(path.to_string(), column);
    }
    let any_spilled = merged.values().any(|column| column.disk.is_some());
    Ok((
        merged,
        store.filter(|_| any_spilled).map(SubfieldSegment::sealed),
    ))
}

fn look_at(cancel: &AtomicBool) -> MergeResult<()> {
    match cancel.load(Ordering::Relaxed) {
        true => Err(MergeError::Cancelled),
        false => Ok(()),
    }
}

fn column_error(path: &str) -> SubfieldColumnReadError {
    SubfieldColumnReadError {
        field_path: path.to_owned(),
    }
}

/// Plan segments S3b: the historical (pre-S3b) resident merge body for
/// ONE sub-field path — "union des dicts + remap des codes": `set()`
/// re-interns each value into the NEW column's own `dict`, so a value
/// shared by several source segments' dictionaries collapses to ONE code
/// in the merged column instead of concatenating raw code integers (which
/// would be wrong the moment two source segments assigned the same code
/// to two DIFFERENT values). Kept as the fallback [`merge_subfield_values`]
/// uses when the streamed path ([`merge_subfield_column_streamed`]) is
/// unavailable (disk disabled or no output file).
///
/// A SOURCE segment's own column may already be disk-spilled — `pread`s
/// go through [`SubfieldColumn::materialized_result`], called ONCE PER SOURCE
/// SEGMENT (a bulk read, not one per doc) before the per-doc loop below
/// reads it, so this never pays one `pread` per value even when merging
/// already-spilled sources.
fn merge_subfield_column_resident(
    run: &[Arc<Segment>],
    path: &str,
    cancel: &AtomicBool,
) -> MergeResult<SubfieldColumn> {
    let mut column = SubfieldColumn::default();
    let mut run_offset: u32 = 0;
    for segment in run {
        look_at(cancel)?;
        if let Some(source) = segment.subfield_values.get(path) {
            let materialized =
                source.materialized_result(segment.subfield_segment.as_deref(), path)?;
            if materialized.codes.len() > segment.doc_count as usize {
                return Err(column_error(path).into());
            }
            for (local, &code) in materialized.codes.iter().enumerate() {
                if code != SubfieldColumn::ABSENT {
                    let value = materialized
                        .dict
                        .get(code as usize)
                        .ok_or_else(|| column_error(path))?;
                    column.set(run_offset + local as u32, value.to_string());
                }
            }
        }
        run_offset += segment.doc_count;
    }
    Ok(column)
}

/// Plan segments S3b: STREAMED merge+spill of ONE sub-field
/// `path`'s column across `run`, appending DIRECTLY into `store` — never
/// materializes the merged column's `codes` (the run's `Σ doc_count`, the
/// diagnosed transient) as one resident array.
///
/// Two passes, matching the on-disk layout's ordering constraint (the
/// dict header must be fully known — and written — before the codes
/// region that follows it):
///
/// 1. **Dict pass**: for each source (in run order), fetch just its OWN
///    dict via [`SubfieldColumn::dict_only`] (2 grouped `pread`s when
///    spilled — skips the, potentially large, codes region entirely) and
///    re-intern every value into a fresh accumulator column, remembering
///    the resulting `old_code -> merged_code` remap table (bounded by
///    that ONE source's vocabulary, never by doc count). The merged dict
///    (bounded by total DISTINCT values, not doc count — see
///    [`SubfieldColumn`]'s struct doc) is then written ONCE via
///    [`write_subfield_dict_header`].
/// 2. **Codes pass**: for each source (in the SAME run order), fetch just
///    its OWN codes via [`SubfieldColumn::codes_only`] (1 `pread` when
///    spilled — the dict header is never re-read), translate them through
///    that source's remap table, and [`append_codes_chunk`] the result
///    DIRECTLY to `store` — ONE `append()` per SOURCE SEGMENT (bounded by
///    the run's fan-in, never per document — the C0 lesson,
///    `subfield_segment`'s module doc). `store.append` is a monotonic
///    writer, so consecutive per-source chunks land contiguously with no
///    gaps, exactly matching [`SubfieldColumn::spill`]'s single-blob
///    `codes` region — the reader ([`SubfieldColumn::read_spilled`]) does
///    one `pread` over the whole span and cannot tell it was written in
///    several calls.
///
/// No retry through a lossy reader after a failed read or write.
fn merge_subfield_column_streamed(
    run: &[Arc<Segment>],
    path: &str,
    store: &mut SubfieldSegment,
    cancel: &AtomicBool,
) -> MergeResult<SubfieldColumn> {
    // Pass 1: union dict + per-source remap tables.
    let mut dict_column = SubfieldColumn::default();
    let mut remaps: Vec<Option<Vec<u32>>> = Vec::with_capacity(run.len());
    for segment in run {
        look_at(cancel)?;
        match segment.subfield_values.get(path) {
            Some(source) => {
                let dict = source
                    .dict_only(segment.subfield_segment.as_deref())
                    .ok_or_else(|| column_error(path))?;
                let mut remap = Vec::with_capacity(dict.len());
                for value in dict {
                    remap.push(dict_column.intern(String::from(value)));
                }
                remaps.push(Some(remap));
            }
            None => remaps.push(None),
        }
    }
    if dict_column.dict.is_empty() {
        // Still validate that all source codes are ABSENT.
        return merge_subfield_column_resident(run, path, cancel);
    }
    let dict_len = dict_column.dict.len() as u32;
    let (dict_offsets_base, dict_bytes_base, dict_bytes_len) =
        write_subfield_dict_header(&dict_column.dict, store).ok_or(MergeError::Output)?;

    // Pass 2: stream each source's own codes, remapped, appended directly.
    let mut codes_base: Option<u64> = None;
    let mut codes_len: u64 = 0;
    for (segment, remap) in run.iter().zip(remaps.iter()) {
        look_at(cancel)?;
        let translated = match remap {
            Some(remap) => {
                let source = segment
                    .subfield_values
                    .get(path)
                    .expect("a remap was only built above when this source's path is present");
                let source_codes = source
                    .codes_only(segment.subfield_segment.as_deref())
                    .ok_or_else(|| column_error(path))?;
                translate_source_codes(&source_codes, segment.doc_count, remap)
                    .ok_or_else(|| column_error(path))?
            }
            None => vec![SubfieldColumn::ABSENT; segment.doc_count as usize],
        };
        let base = append_codes_chunk(&translated, store).ok_or(MergeError::Output)?;
        if codes_base.is_none() {
            codes_base = Some(base);
        }
        codes_len += translated.len() as u64;
    }
    let codes_base =
        codes_base.unwrap_or_else(|| dict_bytes_base.saturating_add(u64::from(dict_bytes_len)));
    let codes_len = u32::try_from(codes_len).map_err(|_| MergeError::Output)?;

    Ok(SubfieldColumn {
        dict: Vec::new(),
        codes: Vec::new(),
        intern_index: HashMap::new(),
        disk: Some(SubfieldColumnDisk {
            dict_offsets_base,
            dict_len,
            dict_bytes_base,
            dict_bytes_len,
            codes_base,
            codes_len,
        }),
        ordinal: OrdinalSlot::default(),
        extras: ExtrasSlot::default(),
    })
}

/// Plan segments S3b: encode+append just the dict header (CSR offsets +
/// UTF-8 bytes) portion of the S5c on-disk column layout — the STREAMED
/// counterpart of [`SubfieldColumn::spill`]'s combined blob, letting the
/// codes region ([`append_codes_chunk`]) follow afterwards, source by
/// source, without ever holding the merged codes array in RAM. Returns
/// `(dict_offsets_base, dict_bytes_base, dict_bytes_len)` — the
/// [`SubfieldColumnDisk`] fields this call determines — or `None` on the
/// same u32-overflow guard [`SubfieldColumn::spill`] uses, or an `append`
/// I/O failure.
fn write_subfield_dict_header(
    dict: &[Box<str>],
    store: &mut SubfieldSegment,
) -> Option<(u64, u64, u32)> {
    let max_u32 = u32::MAX as usize;
    let dict_total_bytes: usize = dict.iter().map(|value| value.len()).sum();
    if dict_total_bytes > max_u32 || dict.len() >= max_u32 / 4 {
        return None;
    }
    let mut dict_offsets: Vec<u32> = Vec::with_capacity(dict.len() + 1);
    let mut dict_bytes: Vec<u8> = Vec::new();
    let mut offset = 0u32;
    dict_offsets.push(0);
    for value in dict {
        offset = offset.saturating_add(value.len() as u32);
        dict_offsets.push(offset);
        dict_bytes.extend_from_slice(value.as_bytes());
    }
    let mut blob = Vec::with_capacity(
        dict_offsets
            .len()
            .saturating_mul(4)
            .saturating_add(dict_bytes.len()),
    );
    for entry in &dict_offsets {
        blob.extend_from_slice(&entry.to_le_bytes());
    }
    blob.extend_from_slice(&dict_bytes);
    let base = store.append(&blob)?;
    let dict_offsets_len = (dict_offsets.len() as u64).saturating_mul(4);
    let dict_bytes_base = base.saturating_add(dict_offsets_len);
    Some((base, dict_bytes_base, dict_bytes.len() as u32))
}

/// Plan segments S3b: translate ONE source segment's OWN `codes` (local to
/// that source, length `<= segment.doc_count`, resize-on-write like every
/// other dense per-doc column) through `remap` (`old_code -> merged_code`,
/// built by [`merge_subfield_column_streamed`]'s dict pass), producing
/// exactly `doc_count` entries — positions past `source_codes.len()`, and
/// the [`SubfieldColumn::ABSENT`] sentinel itself, both translate to
/// `ABSENT` (never looked up in `remap`), matching
/// [`merge_subfield_column_resident`]'s "absent stays absent" semantics.
/// A non-sentinel code outside the dictionary is corruption.
fn translate_source_codes(source_codes: &[u32], doc_count: u32, remap: &[u32]) -> Option<Vec<u32>> {
    if source_codes.len() > doc_count as usize {
        return None;
    }
    let mut out = Vec::with_capacity(doc_count as usize);
    for &code in source_codes {
        out.push(if code == SubfieldColumn::ABSENT {
            code
        } else {
            *remap.get(code as usize)?
        });
    }
    out.resize(doc_count as usize, SubfieldColumn::ABSENT);
    Some(out)
}

/// Plan segments S3b: append one source's already-remapped `codes` chunk
/// to `store` as ONE `append()` call (bounded by the run's fan-in — never
/// per document, the C0 lesson) — the STREAMED counterpart of
/// [`SubfieldColumn::spill`]'s codes region. Returns the byte offset the
/// chunk starts at (the FIRST call's return value becomes the merged
/// column's `codes_base`; later calls land contiguously right after,
/// since `store.append` is a monotonic writer).
fn append_codes_chunk(codes: &[u32], store: &mut SubfieldSegment) -> Option<u64> {
    let max_u32 = u32::MAX as usize;
    if codes.len() > max_u32 / 4 {
        return None;
    }
    let mut blob = Vec::with_capacity(codes.len() * 4);
    for &code in codes {
        blob.extend_from_slice(&code.to_le_bytes());
    }
    store.append(&blob)
}

/// Plan segments S3: merge `run`'s per-segment [`LiveDocsBitset`]s into
/// one, remapping each segment's LOCAL doc_ids to the merged segment's own
/// local indexing — `segment.doc_base - merged_doc_base` is that
/// segment's cumulative offset inside the run (the run is contiguous by
/// construction, see [`DocumentIndex::merge_segments_run`]'s doc comment).
/// S3 carries no tombstones yet, so this is a pure concatenation: no
/// doc_id is ever dropped or deduplicated (a run's segments cover
/// disjoint doc_id ranges by construction).
fn merge_live_docs(
    run: &[Arc<Segment>],
    merged_doc_base: u32,
    pending: &LiveDocsBitset,
) -> MergeResult<LiveDocsBitset> {
    let mut merged = LiveDocsBitset::default();
    for segment in run {
        let offset = segment.doc_base - merged_doc_base;
        let before = merged.count();
        let mut expected = segment.live_docs.count();
        for local in segment.live_docs.iter() {
            if local >= segment.doc_count {
                return Err(MergeError::InvalidRun);
            }
            if pending.contains(segment.doc_base + local) {
                expected -= 1;
                continue;
            }
            merged.insert(local + offset);
        }
        if merged.count() - before != expected {
            return Err(MergeError::InvalidRun);
        }
    }
    Ok(merged)
}

/// Plan segments S3 observability: emit one `tracing::debug!` per
/// completed segment merge (run size, resulting doc_count, wall-clock
/// duration) — the design doc's "log debug par merge". Kept as its own
/// tiny function (rather than an inline `tracing::debug!` call at the
/// single call site) so the event's shape is documented once.
fn tracing_log_segment_merge(
    merged_segment_count: usize,
    merged_doc_count: u32,
    elapsed: std::time::Duration,
) {
    tracing::debug!(
        merged_segment_count,
        merged_doc_count,
        elapsed_ms = elapsed.as_secs_f64() * 1000.0,
        "surch_index: segment merge completed"
    );
}

/// A10 (Phase 4): the analyzed term carrying the lowest position increment,
/// i.e. the first token of the analyzed stream. For a keyword/normalizer
/// sub-field this is the whole normalized value (single token); for a text
/// sub-field it is the leading token. `None` when the value analyzed to no
/// tokens (empty / whitespace-only source).
/// Pure, off-lock analysis output for one document. Produced in parallel by
/// [`analyze_document`] and merged serially by
/// [`DocumentIndex::merge_preanalyzed`].
#[derive(Debug, Clone)]
pub struct AnalyzedDocument {
    /// Main + sub-field postings: `(field path, term, positions)`.
    pub(super) postings: Vec<(String, String, Vec<u32>)>,
    /// Field paths whose `keyword` value analyzed to no token (the empty
    /// string): Lucene indexes `""` as that field's term, so insertion
    /// synthesizes the posting `(path, "", [0])` through
    /// `PostingsBuilder::add_empty_keyword_value`. Carried apart from
    /// `postings` so an empty term produced by tokenization stays
    /// refused/skipped exactly as before — only this synthesized keyword
    /// value may enter the dictionary as `""`.
    pub(super) empty_keyword_values: Vec<String>,
    /// `index_prefixes` fan-out: `(field, prefix)`.
    pub(super) prefixes: Vec<(String, String)>,
    /// Sub-field stored projections: `(qualified path, stored value)`.
    pub(super) subfield_values: Vec<(String, String)>,
    /// Per-field length stats: `(field, doc_len, norms_enabled)`.
    pub(super) field_lengths: Vec<(String, u64, bool)>,
}

/// Analyze one document into an [`AnalyzedDocument`] without touching any shared
/// index state — a pure function of `(fields, mapping)`, so it runs in parallel
/// across documents and outside the store write lock. Mirrors the previous
/// serial `add_validated_document` exactly (same tokens, prefix fan-out,
/// sub-field projections).
pub fn analyze_document(
    fields: &[(String, String)],
    mapping: &IndexMapping,
) -> Result<AnalyzedDocument> {
    for (name, _) in fields {
        if name.trim().is_empty() {
            return Err(DocumentIndexError::EmptyFieldName);
        }
    }

    let mut field_lengths = BTreeMap::<String, (u64, bool)>::new();
    let mut postings: Vec<(String, String, Vec<u32>)> = Vec::new();
    let mut empty_keyword_values: Vec<String> = Vec::new();
    let mut prefixes: Vec<(String, String)> = Vec::new();
    let mut subfield_values: Vec<(String, String)> = Vec::new();
    // No-norms KEYWORD fields (Lucene `DOCS`, top-level or `.raw`
    // sub-field) count distinct terms per document
    // (`sumTotalTermFreq == Σdf`), not occurrences: normalized-form
    // collisions between values of one document count once. A `text`
    // field with `norms: false` keeps occurrence counting even without
    // norms (Lucene `DOCS_AND_FREQS…`): `sumTotalTermFreq` still feeds
    // `avgFieldLength`. One set per qualified field path; the empty
    // keyword term `""` enters it once when a non-ignored keyword value
    // analyzes to no token.
    let mut distinct_field_terms = BTreeMap::<String, BTreeSet<String>>::new();

    for (field, value) in fields {
        let field_mapping = mapping.field(field);
        // L2: the field's ES analysis chain (custom analyzer / normalizer
        // from `settings.analysis`, `standard` default for text, verbatim
        // for keyword and other types).
        let analyzer = match field_mapping {
            Some(field_mapping) => field_mapping.index_analyzer(mapping.analysis()),
            None => mapping.analysis().default_index_analyzer(),
        };
        let norms_enabled = field_mapping.is_none_or(|field| field.norms_enabled());
        let index_prefixes = field_mapping.and_then(|m| m.index_prefixes);

        // `ignore_above`: a keyword value longer than the limit is not
        // indexed at all (ES `KeywordFieldMapper.indexValue` returns before
        // adding the term), so it has no postings and does not count in the
        // field statistics. Its multi-field sub-fields still parse the value
        // on their own, each with its own limit.
        let ignored = field_mapping.is_some_and(|m| m.ignores_value(value));
        let analyzed = if ignored {
            BTreeMap::new()
        } else {
            analyzed_terms(&analyzer, value)
        };
        let token_count = if ignored {
            0
        } else {
            keyword_value_count(
                field_mapping.map(|m| m.field_type),
                analyzed
                    .values()
                    .map(|positions| positions.len() as u64)
                    .sum::<u64>(),
            )
        };
        // Distinct counting is keyword-only (Lucene `DOCS`); every other
        // no-norms field keeps occurrence counting (the tuple keeps
        // `norms_enabled == false`, so no per-doc norm is recorded).
        let is_keyword =
            field_mapping.is_some_and(|m| m.field_type == crate::mapping::FieldType::Keyword);
        if norms_enabled || !is_keyword {
            if token_count > 0 {
                let (doc_len, field_norms_enabled) = field_lengths
                    .entry(field.clone())
                    .or_insert((0, norms_enabled));
                *doc_len += token_count;
                *field_norms_enabled = *field_norms_enabled || norms_enabled;
            }
        } else if !ignored {
            // Distinct-term counting (`DOCS`, keyword fields only):
            // accumulate the emitted terms; `doc_len` is materialized
            // from the set size below. A `text` field with explicit
            // `norms: false` never reaches here: it stays on occurrence
            // counting above (Lucene `DOCS_AND_FREQS…` semantics; the
            // restriction is by field type, not by norms alone). A
            // keyword value analyzing to no token contributes the
            // empty term once (the `keyword_value_count` role), instead
            // of +1 per value.
            if analyzed.is_empty() {
                distinct_field_terms
                    .entry(field.clone())
                    .or_default()
                    .insert(String::new());
            } else {
                distinct_field_terms
                    .entry(field.clone())
                    .or_default()
                    .extend(analyzed.keys().cloned());
            }
        }
        // Postings completion, top-level twin of the sub-field synthesis
        // below: a `keyword` field whose value analyzed to no token
        // (the empty string — the analyzer legitimately emits nothing
        // for it) still indexes Lucene's `""` term. Same condition as
        // `keyword_value_count` counting the value once, minus the
        // `ignore_above` exclusion above. A non-keyword field, or a
        // value that produced any token, synthesizes nothing.
        if !ignored
            && analyzed.is_empty()
            && field_mapping.is_some_and(|m| m.field_type == crate::mapping::FieldType::Keyword)
        {
            empty_keyword_values.push(field.clone());
        }

        // A6 phase 2: prefix fan-out (formerly `index_prefix_terms`).
        if let Some(pfx) = index_prefixes {
            for term in analyzed.keys() {
                let chars: Vec<char> = term.chars().collect();
                let token_len = chars.len();
                if token_len < pfx.min_chars {
                    continue;
                }
                let upper = token_len.min(pfx.max_chars);
                for k in pfx.min_chars..=upper {
                    prefixes.push((field.clone(), chars[..k].iter().collect()));
                }
            }
        }

        // A10 (Phase 4): multi-field sub-field fan-out (formerly `index_subfields`).
        if let Some(field_mapping) = field_mapping {
            if field_mapping.has_subfields() {
                for (sub_name, sub_mapping) in field_mapping.subfields() {
                    if sub_mapping.ignores_value(value) {
                        continue;
                    }
                    let path = format!("{field}.{sub_name}");
                    let analyzed_sub = subfield_terms(sub_mapping, value, mapping.analysis());
                    match lowest_position_term(&analyzed_sub) {
                        Some(stored) => subfield_values.push((path.clone(), stored)),
                        // Lucene indexes a keyword field's empty string as a
                        // term (see `keyword_value_count`): a keyword value
                        // with no token stores "" in the column, not nothing,
                        // and postings completion indexes that same "" term
                        // under the sub-field path (synthesis is the only
                        // store path — the analyzed stream holds nothing).
                        None if sub_mapping.field_type == crate::mapping::FieldType::Keyword => {
                            subfield_values.push((path.clone(), String::new()));
                            empty_keyword_values.push(path.clone());
                        }
                        None => {}
                    }
                    // L7: a multi-field sub-field (`NOM.raw`) is its own
                    // Lucene field with its own `CollectionStatistics`
                    // (`docCount`, `sumTotalTermFreq`): record its length
                    // like any top-level field so BM25 can score it.
                    let sub_token_count = keyword_value_count(
                        Some(sub_mapping.field_type),
                        analyzed_sub
                            .values()
                            .map(|positions| positions.len() as u64)
                            .sum::<u64>(),
                    );
                    let sub_norms = sub_mapping.norms_enabled();
                    // Same keyword-only restriction as the top-level
                    // field above.
                    let sub_is_keyword =
                        sub_mapping.field_type == crate::mapping::FieldType::Keyword;
                    if sub_norms || !sub_is_keyword {
                        if sub_token_count > 0 {
                            let (doc_len, field_norms_enabled) =
                                field_lengths.entry(path.clone()).or_insert((0, sub_norms));
                            *doc_len += sub_token_count;
                            *field_norms_enabled = *field_norms_enabled || sub_norms;
                        }
                    } else if analyzed_sub.is_empty() {
                        // Same distinct-set empty-term rule as the
                        // top-level field above (`ignores_value` already
                        // continued past ignored values); keyword-only
                        // by the guard above.
                        distinct_field_terms
                            .entry(path.clone())
                            .or_default()
                            .insert(String::new());
                    } else {
                        distinct_field_terms
                            .entry(path.clone())
                            .or_default()
                            .extend(analyzed_sub.keys().cloned());
                    }
                    for (term, positions) in analyzed_sub {
                        postings.push((path.clone(), term, positions));
                    }
                }
            }
        }

        for (term, positions) in analyzed {
            postings.push((field.clone(), term, positions));
        }
    }

    // Distinct sets are the sole source for their (keyword no-norms)
    // paths: the occurrence branch above never carries those paths.
    for (field, terms) in distinct_field_terms {
        field_lengths.insert(field, (terms.len() as u64, false));
    }

    let field_lengths = field_lengths
        .into_iter()
        .map(|(field, (doc_len, norms_enabled))| (field, doc_len, norms_enabled))
        .collect();

    Ok(AnalyzedDocument {
        postings,
        empty_keyword_values,
        prefixes,
        subfield_values,
        field_lengths,
    })
}

fn lowest_position_term(analyzed: &BTreeMap<String, Vec<u32>>) -> Option<String> {
    analyzed
        .iter()
        .filter_map(|(term, positions)| positions.iter().min().map(|pos| (*pos, term.clone())))
        .min_by_key(|(pos, _)| *pos)
        .map(|(_, term)| term)
}

/// Optimisation #2: the per-doc term map is keyed on the **term only** — the
/// field name is constant for the whole call and is attached once per unique
/// term by the caller when it emits postings. The previous
/// `entry((field.to_owned(), term))` cloned the field `String` on EVERY token
/// (O(tokens), even repeated tokens that collapse into one entry) and carried
/// the field bytes through every BTreeMap key comparison. Matches Lucene's
/// single `FieldInvertState` (field identity never re-materialised per token).
///
/// Positions follow the token position increments (stacked tokens such as
/// `asciifolding.preserve_original` share a position).
/// L7: number of indexed values a field contributes to its
/// `CollectionStatistics` (`docCount`, `sumTotalTermFreq`). Lucene indexes
/// the empty string of a `keyword` field as one term (`KeywordFieldMapper`
/// keeps `""`), so a keyword value whose analysis yields no token still
/// counts once; a `text` value with no token does not. Postings completion
/// indexes that same `""` term (see `empty_keyword_values` in
/// `analyze_document`), so the statistics and the postings now agree.
fn keyword_value_count(field_type: Option<crate::mapping::FieldType>, token_count: u64) -> u64 {
    if token_count == 0 && field_type == Some(crate::mapping::FieldType::Keyword) {
        1
    } else {
        token_count
    }
}

fn analyzed_terms(analyzer: &ResolvedAnalyzer, value: &str) -> BTreeMap<String, Vec<u32>> {
    let mut terms = BTreeMap::<String, Vec<u32>>::new();
    let mut position = 0_u32;

    for token in analyzer.tokens(value) {
        position += token.position_increment;
        terms
            .entry(token.term)
            .or_default()
            .push(position.saturating_sub(1));
    }

    terms
}

/// A10 (Phase 4): analyze the parent `value` for a multi-field sub-field
/// with the sub-field's own ES analysis chain
/// ([`crate::mapping::FieldMapping::index_analyzer`]): a `keyword` sub-field
/// with a `normalizer` stores the WHOLE value passed through that
/// normalizer (one token: `"Saint-Étienne"` -> `"saint etienne"` with the
/// deces `norm`), a `keyword` without one stores the value verbatim, a
/// `text` sub-field tokenizes with its (custom or builtin) analyzer.
fn subfield_terms(
    sub_mapping: &crate::mapping::FieldMapping,
    value: &str,
    analysis: &AnalysisSettings,
) -> BTreeMap<String, Vec<u32>> {
    analyzed_terms(&sub_mapping.index_analyzer(analysis), value)
}

/// The value `analyze_document` stores in the column for one parent value.
pub fn stored_subfield_value(
    sub: &crate::mapping::FieldMapping,
    value: &str,
    analysis: &AnalysisSettings,
) -> Option<String> {
    if sub.ignores_value(value) {
        return None;
    }
    match lowest_position_term(&subfield_terms(sub, value, analysis)) {
        Some(stored) => Some(stored),
        // Mirror of the writer column projection in `analyze_document`:
        // a keyword value with no token is Lucene's empty-string term.
        None if sub.field_type == crate::mapping::FieldType::Keyword => Some(String::new()),
        None => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::{AnalyzerName, FieldMapping, FieldPrefixes, FieldType};

    fn mapping_with_prefixes(field: &str, prefixes: FieldPrefixes) -> IndexMapping {
        let mut mapping = IndexMapping::new();
        let field_mapping =
            FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(prefixes));
        mapping.set_field_mapping(field, field_mapping);
        mapping
    }

    #[test]
    fn prefix_postings_populated_for_indexed_prefixes_field() {
        // ES default: min=2, max=5. Each analyzed token contributes prefixes
        // of length 2..=min(len, 5).
        let mapping = mapping_with_prefixes(
            "name",
            FieldPrefixes {
                min_chars: 2,
                max_chars: 5,
            },
        );
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("name", "DUPONT")], &mapping)
            .expect("doc 1");
        index
            .add_document_with_mapping(2, [("name", "DUPRE")], &mapping)
            .expect("doc 2");
        index
            .add_document_with_mapping(3, [("name", "MARTIN")], &mapping)
            .expect("doc 3");

        // "DUP" (3 chars, in [2..=5]): docs 1 and 2.
        let hits = index
            .prefix_postings("name", "dup")
            .expect("prefix postings present for dup");
        assert_eq!(hits.iter().collect::<Vec<_>>(), vec![1, 2]);

        // "MAR" (3 chars, in [2..=5]): doc 3.
        let hits = index
            .prefix_postings("name", "mar")
            .expect("prefix postings present for mar");
        assert_eq!(hits.iter().collect::<Vec<_>>(), vec![3]);
    }

    #[test]
    fn prefix_postings_clipped_at_max_chars() {
        // Prefix at exactly `max_chars` is recorded; longer prefixes are not.
        let mapping = mapping_with_prefixes(
            "name",
            FieldPrefixes {
                min_chars: 2,
                max_chars: 4,
            },
        );
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("name", "DUPONT")], &mapping)
            .expect("doc 1");

        assert!(index.prefix_postings("name", "dupo").is_some());
        // 5 chars > max_chars=4: not recorded; caller must fall back to scan.
        assert!(index.prefix_postings("name", "dupon").is_none());
    }

    #[test]
    fn prefix_postings_absent_when_field_lacks_index_prefixes() {
        // No `index_prefixes` on field => no prefix postings table populated.
        let mapping = IndexMapping::new();
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("name", "DUPONT")], &mapping)
            .expect("doc 1");
        assert!(!index.field_has_prefix_postings("name"));
        assert!(index.prefix_postings("name", "dup").is_none());
    }

    // ---------------------------------------------------------------------
    // A10 (Phase 4): write-time fan-out of multi-field sub-fields
    // ---------------------------------------------------------------------

    /// matchID's `NOM: { type: text, analyzer: norm, fields: { raw: {
    /// type: keyword, normalizer: norm } } }` (intake §2.12).
    fn nom_multi_field_mapping() -> IndexMapping {
        let mut subfields = BTreeMap::new();
        subfields.insert(
            "raw".to_owned(),
            FieldMapping::new(FieldType::Keyword, None).with_normalizer(Some(AnalyzerName::Norm)),
        );
        let nom =
            FieldMapping::new(FieldType::Text, Some(AnalyzerName::Norm)).with_subfields(subfields);
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("NOM", nom);
        mapping
    }

    #[test]
    fn subfield_fanned_out_stores_normalized_keyword_value() {
        // `NOM.raw` is a keyword sub-field with `normalizer: norm`. The
        // write-time fan-out must store the whole parent value lowercased
        // and asciifolded as a single token (parity with ES keyword +
        // normalizer), NOT the per-word `norm`-analyzer tokens of the
        // text parent.
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("NOM", "Étienne DUPRÉ")], &mapping)
            .expect("doc 1");

        assert!(index.has_subfield_values("NOM.raw"));
        // Whole value, lowercased + asciifolded, single keyword token.
        assert_eq!(
            index.subfield_value("NOM.raw", 1).as_deref(),
            Some("etienne dupre")
        );
        // The parent field is untouched: no stored projection on "NOM".
        assert!(!index.has_subfield_values("NOM"));
        assert!(index.subfield_value("NOM", 1).is_none());
    }

    #[test]
    fn subfield_fanned_out_is_searchable_via_postings() {
        // The fanned-out keyword token is also indexed into the regular
        // postings under the qualified `NOM.raw` path, so a `term` lookup
        // on the sub-field resolves through the FST like any other field.
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("NOM", "DUPONT")], &mapping)
            .expect("doc 1");
        index
            .add_document_with_mapping(2, [("NOM", "Dupré")], &mapping)
            .expect("doc 2");

        // `NOM.raw` holds the whole normalized value as one keyword token.
        let postings = index
            .postings("NOM.raw", "dupont")
            .expect("NOM.raw=dupont postings present");
        let doc_ids: Vec<u32> = postings.into_iter().map(|p| p.doc_id).collect();
        assert_eq!(doc_ids, vec![1]);

        let postings = index
            .postings("NOM.raw", "dupre")
            .expect("NOM.raw=dupre postings present (asciifolded)");
        let doc_ids: Vec<u32> = postings.into_iter().map(|p| p.doc_id).collect();
        assert_eq!(doc_ids, vec![2]);

        // The parent text field keeps its own `norm`-analyzed postings.
        assert!(index.postings("NOM", "dupont").is_some());
    }

    /// matchID-style autocomplete sub-field: `NOM: { type: text, fields: {
    /// autocomplete: { type: text, analyzer: autocomplete_analyzer } } }`
    /// with `settings.analysis` declaring the edge_ngram tokenizer +
    /// lowercase/asciifolding chain.
    fn nom_autocomplete_mapping() -> IndexMapping {
        let mut subfields = BTreeMap::new();
        subfields.insert(
            "autocomplete".to_owned(),
            FieldMapping::new(FieldType::Text, None)
                .with_custom_analyzer(Some("autocomplete_analyzer".to_owned())),
        );
        let nom =
            FieldMapping::new(FieldType::Text, Some(AnalyzerName::Norm)).with_subfields(subfields);
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("NOM", nom);
        let analysis = IndexMapping::from_index_settings_value(&serde_json::json!({
            "analysis": {
                "tokenizer": {
                    "edge_ngram_tokenizer": {
                        "type": "edge_ngram",
                        "min_gram": 2,
                        "max_gram": 4,
                        "token_chars": ["letter", "digit"]
                    }
                },
                "analyzer": {
                    "autocomplete_analyzer": {
                        "tokenizer": "edge_ngram_tokenizer",
                        "filter": ["lowercase", "asciifolding"]
                    }
                }
            }
        }))
        .expect("analysis settings parse");
        mapping.set_analysis(analysis);
        mapping
    }

    #[test]
    fn edge_ngram_subfield_fans_out_prefix_postings() {
        // A1/A13: a text sub-field with a custom `autocomplete_analyzer`
        // (edge_ngram min 2 / max 4 + lowercase + asciifolding) must index
        // every prefix of the parent value as postings under the qualified
        // `NOM.autocomplete` path.
        let mapping = nom_autocomplete_mapping();
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("NOM", "Dupont")], &mapping)
            .expect("doc 1");

        // Prefixes of "Dupont" length 2..=4, lowercased + asciifolded.
        for prefix in ["du", "dup", "dupo"] {
            let postings = index
                .postings("NOM.autocomplete", prefix)
                .unwrap_or_else(|| panic!("NOM.autocomplete={prefix} postings present"));
            let doc_ids: Vec<u32> = postings.into_iter().map(|p| p.doc_id).collect();
            assert_eq!(doc_ids, vec![1], "prefix {prefix}");
        }
        // max_gram is 4, so length-5/6 prefixes are NOT emitted.
        assert!(index.postings("NOM.autocomplete", "dupon").is_none());
        assert!(index.postings("NOM.autocomplete", "dupont").is_none());
        // The parent text field keeps its own `norm`-analyzed postings.
        assert!(index.postings("NOM", "dupont").is_some());
    }

    #[test]
    fn no_subfield_fan_out_when_field_has_no_subfields() {
        // A plain text field declares no `fields:` block => the side-table
        // stays empty and `term` lookups on a fabricated `.raw` path miss.
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("NOM", FieldMapping::new(FieldType::Text, None));
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("NOM", "DUPONT")], &mapping)
            .expect("doc 1");

        assert!(!index.has_subfield_values("NOM.raw"));
        assert!(index.subfield_value("NOM.raw", 1).is_none());
        assert!(index.subfield_values_map().is_empty());
        assert!(index.postings("NOM.raw", "dupont").is_none());
    }

    #[test]
    fn keyword_subfield_without_normalizer_stores_verbatim_value() {
        // A keyword sub-field with no `normalizer` stores the untouched
        // value as a single token (keyword analyzer is identity), so case
        // and diacritics are preserved.
        let mut subfields = BTreeMap::new();
        subfields.insert(
            "exact".to_owned(),
            FieldMapping::new(FieldType::Keyword, None),
        );
        let nom = FieldMapping::new(FieldType::Text, None).with_subfields(subfields);
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("NOM", nom);

        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("NOM", "Dupré Martin")], &mapping)
            .expect("doc 1");

        assert_eq!(
            index.subfield_value("NOM.exact", 1).as_deref(),
            Some("Dupré Martin")
        );
    }

    #[test]
    fn subfield_fan_out_cleared_on_index_clear() {
        // `clear()` must drop the sub-field side-table so a fresh
        // generation does not leak the previous projections.
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("NOM", "DUPONT")], &mapping)
            .expect("doc 1");
        assert!(index.has_subfield_values("NOM.raw"));

        index.clear();
        assert!(!index.has_subfield_values("NOM.raw"));
        assert!(index.subfield_value("NOM.raw", 1).is_none());
        assert!(index.subfield_values_map().is_empty());
    }

    // ---------------------------------------------------------------------
    // Plan segments S1: `Vec<Arc<Segment>>` structural gate.
    // ---------------------------------------------------------------------

    /// After any build/refresh, `DocumentIndex` must hold EXACTLY one
    /// segment (S1 scope — see `docs/paper/design-segments-pic-borne-2026-07-05.md`),
    /// and the read-path aggregates must equal that single segment's own
    /// values via the identical arithmetic (Σ of one term / a single
    /// division), never a different computation that merely happens to
    /// agree numerically.
    #[test]
    fn single_segment_invariant_and_aggregated_stats_match_the_segment() {
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("name", "dupont martin")], &IndexMapping::default())
            .expect("doc 1");
        index
            .add_document_with_mapping(2, [("name", "dupre")], &IndexMapping::default())
            .expect("doc 2");

        assert_eq!(
            index.segments.len(),
            1,
            "S1: DocumentIndex must always hold exactly one segment"
        );
        let segment = &index.segments[0];

        let field_stats = segment
            .field_stats
            .get("name")
            .expect("segment recorded stats for \"name\"");
        let aggregated = index
            .field_stats_aggregated("name")
            .expect("aggregated stats for \"name\"");

        assert_eq!(aggregated.doc_count, field_stats.doc_count);
        assert_eq!(aggregated.total_terms, field_stats.total_terms);
        assert_eq!(aggregated.avg_doc_len(), field_stats.avg_doc_len());
        assert_eq!(aggregated.min_doc_len(), field_stats.min_doc_len());

        // Every other read-path aggregate agrees with the single sealed
        // segment's own value too (Σ over one term).
        assert_eq!(index.live_doc_count(), segment.live_docs.count());
        assert_eq!(
            index.doc_ids(),
            segment.live_docs.iter().collect::<Vec<_>>()
        );
        assert_eq!(index.fst_bytes(), segment.terms.fst_bytes());
        assert_eq!(index.postings_bytes(), segment.terms.postings_bytes());
        assert_eq!(index.live_docs_bytes(), segment.live_docs.memory_bytes());
    }

    /// `clear()` must reset the single segment's contents (not shrink
    /// `segments` itself) so the S1 invariant holds even across a full
    /// `rebuild_index()` cycle (delete/update on the surch-api side).
    #[test]
    fn clear_keeps_single_segment_invariant_and_empties_it() {
        let mut index = DocumentIndex::new();
        index
            .add_document_with_mapping(1, [("name", "dupont")], &IndexMapping::default())
            .expect("doc 1");
        assert_eq!(index.segments.len(), 1);

        index.clear();

        assert_eq!(
            index.segments.len(),
            1,
            "clear() must not drop below the S1 invariant of exactly one segment"
        );
        assert_eq!(index.live_doc_count(), 0);
        assert!(index.field_stats("name").is_none());
        assert!(index.field_stats_aggregated("name").is_none());
    }

    // ---------------------------------------------------------------------
    // Plan segments S2: budget-triggered flush → real multi-segment.
    // ---------------------------------------------------------------------

    /// Multi-segment fixture: NOM multi-field mapping (so sub-field
    /// columns cross a segment boundary too), a per-doc unique NOM value
    /// and a BODY token (`commun`) shared by every doc (so one posting
    /// list genuinely spans segments). Budget forced to 1 byte (any
    /// non-empty builder crosses it) and the disk-postings override
    /// pinned OFF, so the test is deterministic regardless of the
    /// process's `SURCH_FLUSH_BUDGET_BYTES` / `SURCH_POSTINGS_DISK` env.
    ///
    /// Layout produced: docs 0-1 sealed by an explicit
    /// `maybe_flush_by_budget` (the per-chunk call site), docs 2-3 sealed
    /// by `materialize_terms_and_finalize_postings` (the `_refresh` call
    /// site), plus the fresh empty active segment = 3 segments.
    fn multi_segment_index() -> (DocumentIndex, IndexMapping) {
        multi_segment_index_with_disk(false)
    }

    fn multi_segment_index_with_disk(disk_enabled: bool) -> (DocumentIndex, IndexMapping) {
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_postings_disk_enabled(disk_enabled);
        // Plan segments S3: merge pinned OFF so the exact 3-segment layout
        // asserted below stays deterministic under any ambient
        // `SURCH_MERGE_FANIN` (same rationale as the two pins above).
        index.set_merge_fanin_override(0);

        index
            .add_documents_with_mapping_deferred(
                [
                    (0, [("NOM", "Dupont Martin"), ("BODY", "commun")]),
                    (1, [("NOM", "Dupré"), ("BODY", "commun")]),
                ],
                &mapping,
            )
            .expect("docs 0-1");
        index.maybe_flush_by_budget().unwrap();
        index
            .add_documents_with_mapping_deferred(
                [
                    (2, [("NOM", "Bernard"), ("BODY", "commun")]),
                    (3, [("NOM", "Petit Durand"), ("BODY", "commun")]),
                ],
                &mapping,
            )
            .expect("docs 2-3");
        index.materialize_terms_and_finalize_postings().unwrap();
        (index, mapping)
    }

    #[test]
    fn verified_block_visitor_unions_segments_without_global_vectors() {
        // Lot 6a.2 : le visiteur multi-segment doit rendre la MÊME union que
        // le décodeur vérifié de référence (concaténation des segments dans
        // l'ordre des doc_id), bloc par bloc, et rester muet sur un terme
        // absent. Les trois dispositions de segment sont couvertes.
        for disk_enabled in [false, true] {
            let (index, _) = multi_segment_index_with_disk(disk_enabled);
            let reference = index
                .decode_from_segment_checked("BODY", "commun")
                .expect("checked decode")
                .expect("BODY=commun exists")
                .0;
            assert_eq!(reference, vec![0, 1, 2, 3], "reference union");

            let mut blocks = Vec::new();
            index
                .visit_term_doc_ids_checked("BODY", "commun", |block| blocks.push(block.to_vec()))
                .expect("verified visit");
            assert!(blocks.len() >= 2, "one block run per segment at least");
            for block in &blocks {
                assert!(
                    block.windows(2).all(|pair| pair[0] < pair[1]),
                    "[disk={disk_enabled}] each block must stay ascending"
                );
            }
            assert!(
                blocks
                    .windows(2)
                    .all(|pair| pair[0].last() < pair[1].first()),
                "[disk={disk_enabled}] segment blocks must concatenate in doc_id order"
            );
            assert_eq!(
                blocks.into_iter().flatten().collect::<Vec<u32>>(),
                reference,
                "[disk={disk_enabled}] the visitor must reproduce the reference union"
            );
            assert_eq!(
                index.term_doc_ids_checked("BODY", "commun"),
                Ok(reference),
                "[disk={disk_enabled}] the checked list is the same union"
            );

            let mut visited = 0usize;
            index
                .visit_term_doc_ids_checked("BODY", "absent", |_| visited += 1)
                .expect("an absent term is not an error");
            assert_eq!(
                visited, 0,
                "[disk={disk_enabled}] absent term visits nothing"
            );
            let mut visited = 0usize;
            index
                .visit_term_doc_ids_checked("absent", "commun", |_| visited += 1)
                .expect("an absent field is not an error");
            assert_eq!(
                visited, 0,
                "[disk={disk_enabled}] absent field visits nothing"
            );
        }
    }

    #[test]
    fn term_prefix_doc_set_still_unions_every_visited_term() {
        // Lot 6a.2 : la consommation directe des blocs doit rendre EXACTEMENT
        // le même ensemble qu'avant sur une marche de préfixe qui traverse
        // beaucoup de termes (600 termes, un document chacun).
        const DOCS: u32 = 600;
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(true);
        for doc_id in 0..DOCS {
            let term = format!("ab{doc_id:04}");
            index
                .add_documents_with_mapping_deferred(
                    std::iter::once((doc_id, [("tag", term.as_str())])),
                    &IndexMapping::default(),
                )
                .expect("document");
        }
        index.materialize_terms_and_finalize_postings().unwrap();

        let set = index
            .term_prefix_doc_set("tag", "ab")
            .expect("prefix union");
        assert_eq!(set.len(), DOCS as usize, "every document of the prefix");
        for doc_id in 0..DOCS {
            assert!(set.contains(doc_id), "doc {doc_id} must be in the union");
        }

        // The narrower prefix keeps the same per-block consumption and only
        // the documents whose term matches.
        let narrow = index
            .term_prefix_doc_set("tag", "ab001")
            .expect("narrow prefix union");
        assert_eq!(narrow.len(), 10, "ab0010..ab0019");
        assert!(!narrow.contains(0) && narrow.contains(10) && narrow.contains(19));
    }

    #[test]
    fn p2_integrity_budget_is_global_across_sealed_segments() {
        let mapping = IndexMapping::default();
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(true);
        index.set_flush_budget_bytes_override(Some(1));
        index.set_merge_fanin_override(0);
        // Une région d'entrées et une de répertoire pour un champ minuscule
        // tiennent dans ce budget. Le second segment doit donc décliner P2
        // plutôt que publier une seconde table de la même taille.
        index.set_p2_integrity_max_bytes_for_test(128);

        index
            .add_documents_with_mapping_deferred([(0, [("body", "commun")])], &mapping)
            .expect("premier segment");
        index.maybe_flush_by_budget().unwrap();
        index
            .add_documents_with_mapping_deferred([(1, [("body", "commun")])], &mapping)
            .expect("second segment");
        index.materialize_terms_and_finalize_postings().unwrap();

        let metrics = index.postings_p2_integrity_metrics();
        assert!(
            metrics.integrity_bytes <= 128,
            "le total indexé doit rester dans le budget global"
        );
        assert!(
            metrics.fallback_fields > 0,
            "le segment sans budget doit rendre le déclin P2 observable"
        );
        assert!(
            index.segmented_postings_checked("body", "commun").is_err(),
            "une preuve incomplète doit décliner avant tout curseur P2"
        );
    }

    fn collect_segmented_doc_ids(postings: &mut SegmentedPostings<'_>) -> Vec<u32> {
        let mut doc_ids = Vec::new();
        for cursor in postings.per_segment.iter_mut().flatten() {
            let mut target = 0u32;
            loop {
                match cursor.advance_to_with_status(target) {
                    SegmentPostingsAdvance::Found(doc_id) => {
                        doc_ids.push(doc_id);
                        target = doc_id.saturating_add(1);
                    }
                    SegmentPostingsAdvance::Exhausted => break,
                    SegmentPostingsAdvance::Error => {
                        panic!("la fixture P2 ne doit pas avoir d'erreur de lecture")
                    }
                }
            }
        }
        doc_ids
    }

    /// Fixture multi-segment avec un premier posting assez large pour que
    /// retirer sa dernière entrée laisse les slices RAM dans les bornes,
    /// mais désaligne le nombre de métadonnées de blocs.
    fn multi_segment_index_with_large_common_term() -> DocumentIndex {
        multi_segment_index_with_common_term_postings(crate::postings::BLOCK_SIZE as u32 + 1)
    }

    /// Variante volontairement intra-bloc : 130 postings puis une
    /// troncature `130 -> 129` gardent deux métadonnées de bloc. Elle
    /// vérifie donc que la complétude checked ne dépend pas seulement de
    /// l'alignement du nombre de blocs.
    fn multi_segment_index_with_intra_block_common_term() -> DocumentIndex {
        multi_segment_index_with_common_term_postings(crate::postings::BLOCK_SIZE as u32 + 2)
    }

    fn multi_segment_index_with_common_term_postings(first_segment_postings: u32) -> DocumentIndex {
        let mapping = IndexMapping::default();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_postings_disk_enabled(false);
        index.set_merge_fanin_override(0);

        let first_segment: Vec<_> = (0..first_segment_postings)
            .map(|doc_id| (doc_id, [("BODY", "commun")]))
            .collect();
        index
            .add_documents_with_mapping_deferred(first_segment, &mapping)
            .expect("premier segment large");
        index.maybe_flush_by_budget().unwrap();
        index
            .add_documents_with_mapping_deferred(
                [(first_segment_postings, [("BODY", "commun")])],
                &mapping,
            )
            .expect("second segment");
        index.materialize_terms_and_finalize_postings().unwrap();
        index
    }

    /// Fuzzy union lot: a multi-segment index whose segments share some
    /// name terms and hold others alone.
    fn fuzzy_union_index() -> DocumentIndex {
        let mapping = IndexMapping::default();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_postings_disk_enabled(false);
        index.set_merge_fanin_override(0);
        index.set_fuzzy_union_override(Some((true, 32 << 20, usize::MAX)));
        let batches: [&[&str]; 4] = [
            &["martin", "martine", "marton", "dupont", "hélène"],
            &["martin", "matrin", "durand", "helene", "maryin"],
            &["mrtin", "martinez", "dupond", "élodie", "marie"],
            &["martin", "zartin", "marie", "mari", "maria"],
        ];
        let mut next = 0u32;
        for batch in batches {
            let docs: Vec<_> = batch
                .iter()
                .map(|name| {
                    next += 1;
                    (next - 1, [("NAME", *name)])
                })
                .collect();
            index
                .add_documents_with_mapping_deferred(docs, &mapping)
                .expect("batch");
            index.maybe_flush_by_budget().unwrap();
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        index
    }

    fn fuzzy_union_queries() -> Vec<crate::fuzzy::DamerauLevenshteinAutomaton> {
        let mut out = Vec::new();
        for query in ["martin", "marie", "helene", "dupont", "zz", "é"] {
            for (k, prefix, transpositions) in
                [(2, 0, true), (1, 0, true), (2, 1, false), (1, 2, true)]
            {
                out.push(crate::fuzzy::DamerauLevenshteinAutomaton::new(
                    query,
                    k,
                    prefix,
                    transpositions,
                ));
            }
        }
        out
    }

    #[test]
    fn fuzzy_union_walk_matches_the_segment_walks() {
        let index = fuzzy_union_index();
        assert!(index.segment_count() > 2, "multi-segment fixture");
        for automaton in fuzzy_union_queries() {
            let reference = index.fuzzy_terms_segment_walks("NAME", &automaton);
            assert_eq!(
                index.fuzzy_terms("NAME", &automaton),
                reference,
                "{automaton:?}"
            );
            let compiled = automaton.compile().expect("compiles");
            assert_eq!(
                index.fuzzy_terms_segment_walks("NAME", &compiled),
                reference,
                "{automaton:?} compiled"
            );
        }
        assert!(
            index.segments.fuzzy_union("NAME").is_some(),
            "the union served"
        );
        assert!(index.segments.fuzzy_union("ABSENT").is_none());
        assert!(index
            .fuzzy_terms("ABSENT", &fuzzy_union_queries()[0])
            .is_empty());
        // Review 5.4: the union walked directly, interpreted and compiled.
        let union = index.segments.fuzzy_union("NAME").expect("union");
        for automaton in fuzzy_union_queries() {
            let reference = index.fuzzy_terms_segment_walks("NAME", &automaton);
            assert_eq!(
                crate::postings::fuzzy_walk(union.fst(), &automaton),
                reference
            );
            let compiled = automaton.compile().expect("compiles");
            assert_eq!(
                crate::postings::fuzzy_walk(union.fst(), &compiled),
                reference
            );
        }
        assert_eq!(index.segments.union_builds(), 1, "built once");
        // Review 1.4: no cell for a field no segment holds.
        assert!(!index.segments.has_union_cell("ABSENT"));
    }

    #[test]
    fn fuzzy_union_is_on_by_default_switchable_and_budgeted() {
        let query = crate::fuzzy::DamerauLevenshteinAutomaton::new("martin", 2, 0, true);
        let mut index = fuzzy_union_index();
        let reference = index.fuzzy_terms_segment_walks("NAME", &query);

        // Off: segment walks, nothing built.
        index.set_fuzzy_union_override(Some((false, 32 << 20, usize::MAX)));
        assert_eq!(index.fuzzy_terms("NAME", &query), reference);
        assert_eq!(index.segments.union_builds(), 0);
        index.set_fuzzy_union_override(None);
        if std::env::var("SURCH_FUZZY_UNION").is_err() {
            assert!(
                index.segments.fuzzy_union("NAME").is_some(),
                "on by default"
            );
        }

        // Per-field budget too small: refused for good, same hits.
        index.set_fuzzy_union_override(Some((true, 8, usize::MAX)));
        let builds = index.segments.union_builds();
        assert_eq!(index.fuzzy_terms("NAME", &query), reference);
        assert_eq!(index.fuzzy_terms("NAME", &query), reference);
        assert_eq!(
            index.segments.union_builds(),
            builds + 1,
            "a TooLarge refusal is kept"
        );

        // Process budget exhausted: refused, retried once the budget grows.
        index.set_fuzzy_union_override(Some((true, 32 << 20, 0)));
        assert_eq!(index.fuzzy_terms("NAME", &query), reference);
        assert!(index.segments.fuzzy_union("NAME").is_none());
        index.set_fuzzy_union_override(Some((true, 32 << 20, usize::MAX)));
        assert_eq!(index.fuzzy_terms("NAME", &query), reference);
        let union = index
            .segments
            .fuzzy_union("NAME")
            .expect("built with budget");
        assert!(
            union.reserved_bytes() >= union.fst().size(),
            "reservation covers the buffer"
        );
    }

    #[test]
    fn fuzzy_union_is_rebuilt_after_every_mutation() {
        let mapping = IndexMapping::default();
        let mut index = fuzzy_union_index();
        let query = crate::fuzzy::DamerauLevenshteinAutomaton::new("martin", 2, 0, true);
        let before = index.fuzzy_terms("NAME", &query);
        assert!(!before.iter().any(|hit| hit.term == "martyn"));

        // New term in the active segment, then refresh: no stale union.
        let next = index.doc_ids().last().copied().unwrap_or(0) + 1;
        index
            .add_documents_with_mapping_deferred([(next, [("NAME", "martyn")])], &mapping)
            .expect("add");
        index.materialize_terms_and_finalize_postings().unwrap();
        let after = index.fuzzy_terms("NAME", &query);
        assert!(after.iter().any(|hit| hit.term == "martyn"), "{after:?}");
        assert_eq!(after, index.fuzzy_terms_segment_walks("NAME", &query));

        // Budget flush (new segment), then another term.
        index.maybe_flush_by_budget().unwrap();
        index
            .add_documents_with_mapping_deferred([(next + 1, [("NAME", "mart")])], &mapping)
            .expect("add");
        index.materialize_terms_and_finalize_postings().unwrap();
        let after_flush = index.fuzzy_terms("NAME", &query);
        assert!(
            after_flush.iter().any(|hit| hit.term == "mart"),
            "{after_flush:?}"
        );
        assert_eq!(after_flush, index.fuzzy_terms_segment_walks("NAME", &query));

        // A clone starts with an empty cache and answers alike.
        let clone = index.clone();
        assert_eq!(clone.fuzzy_terms("NAME", &query), after_flush);
    }

    #[test]
    fn fuzzy_union_concurrent_first_use_builds_once() {
        let index = fuzzy_union_index();
        let query = crate::fuzzy::DamerauLevenshteinAutomaton::new("marie", 2, 0, true);
        let reference = index.fuzzy_terms_segment_walks("NAME", &query);
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            let handles: Vec<_> = (0..4)
                .map(|_| {
                    scope.spawn(|| {
                        barrier.wait();
                        index.fuzzy_terms("NAME", &query)
                    })
                })
                .collect();
            for handle in handles {
                assert_eq!(handle.join().expect("thread"), reference);
            }
        });
        assert_eq!(
            index.segments.union_builds(),
            1,
            "one build for 4 first readers"
        );
        assert!(
            index.segments.fuzzy_union("NAME").is_some(),
            "the union served"
        );
    }

    #[test]
    fn fuzzy_union_follows_merge_reset_and_clones() {
        let mapping = IndexMapping::default();
        let query = crate::fuzzy::DamerauLevenshteinAutomaton::new("martin", 2, 0, true);
        let check = |index: &DocumentIndex| {
            let reference = index.fuzzy_terms_segment_walks("NAME", &query);
            assert_eq!(index.fuzzy_terms("NAME", &query), reference);
            reference
        };

        // Segment merges (fan-in 2) while names are added.
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_postings_disk_enabled(false);
        index.set_merge_fanin_override(2);
        index.set_fuzzy_union_override(Some((true, 32 << 20, usize::MAX)));
        let names = [
            "martin", "marton", "matrin", "martyn", "mrtin", "martine", "zartin",
        ];
        for (doc, name) in names.iter().enumerate() {
            index
                .add_documents_with_mapping_deferred([(doc as u32, [("NAME", *name)])], &mapping)
                .expect("add");
            index.maybe_flush_by_budget().unwrap();
            index.materialize_terms_and_finalize_postings().unwrap();
            let hits = check(&index);
            assert!(
                hits.iter().any(|hit| hit.term == *name),
                "{name} after merge"
            );
        }

        // Two clones cached, then mutated independently.
        let mut left = index.clone();
        let mut right = index.clone();
        check(&left);
        check(&right);
        left.add_documents_with_mapping_deferred([(100, [("NAME", "martyx")])], &mapping)
            .expect("add");
        left.materialize_terms_and_finalize_postings().unwrap();
        assert!(check(&left).iter().any(|hit| hit.term == "martyx"));
        assert!(!check(&right).iter().any(|hit| hit.term == "martyx"));
        right
            .add_documents_with_mapping_deferred([(100, [("NAME", "martyy")])], &mapping)
            .expect("add");
        right.materialize_terms_and_finalize_postings().unwrap();
        assert!(check(&right).iter().any(|hit| hit.term == "martyy"));
        assert!(!check(&left).iter().any(|hit| hit.term == "martyy"));

        // Reset: no former term survives.
        index.clear();
        assert!(check(&index).is_empty());
    }

    #[test]
    fn budget_flush_seals_real_segments_with_global_reads_intact() {
        let (index, _mapping) = multi_segment_index();

        assert_eq!(
            index.segment_count(),
            3,
            "expected two sealed segments (budget flush + refresh) plus the fresh active one"
        );
        assert_eq!(index.segments[0].doc_base, 0);
        assert_eq!(index.segments[0].doc_count, 2);
        assert_eq!(index.segments[1].doc_base, 2);
        assert_eq!(index.segments[1].doc_count, 2);
        assert_eq!(index.segments[2].doc_base, 4, "fresh active segment");

        // Global doc_id reads across segments: live docs, counts, BM25 Σ.
        assert_eq!(index.doc_ids(), vec![0, 1, 2, 3]);
        assert_eq!(index.live_doc_count(), 4);
        let aggregated = index
            .field_stats_aggregated("NOM")
            .expect("aggregated stats for NOM across segments");
        assert_eq!(aggregated.doc_count, 4);
        // "Dupont Martin"(2) + "Dupré"(1) + "Bernard"(1) + "Petit Durand"(2)
        assert_eq!(aggregated.total_terms, 6);
        assert_eq!(aggregated.avg_doc_len(), Some(1.5));

        // Multi-segment forces the owned/merged read path.
        assert!(index.postings_disk_backed());
        let (doc_ids, freqs) = index
            .decode_from_segment("BODY", "commun")
            .expect("BODY=commun spans every segment");
        assert_eq!(doc_ids, vec![0, 1, 2, 3]);
        assert_eq!(freqs, vec![1, 1, 1, 1]);
        // A term entirely inside the SECOND segment resolves too (its
        // postings keep GLOBAL doc_ids — no remap).
        let (doc_ids, _freqs) = index
            .decode_from_segment("NOM", "bernard")
            .expect("NOM=bernard lives in the second sealed segment");
        assert_eq!(doc_ids, vec![2]);
    }

    #[test]
    fn p2_segmented_postings_checked_couvre_ram_disque_mixte_et_df_global() {
        let (ram, _) = multi_segment_index_with_disk(false);
        let (disk, _) = multi_segment_index_with_disk(true);
        let (mut mixed, _) = multi_segment_index_with_disk(false);
        Arc::make_mut(&mut mixed.segments[1]).terms = disk.segments[1].terms.clone();

        let assert_layout =
            |label: &str, index: &DocumentIndex, expected_first: bool, expected_second: bool| {
                let mut postings = index
                    .segmented_postings_checked("BODY", "commun")
                    .expect("la lecture checked doit réussir")
                    .expect("BODY=commun doit exister dans des segments");
                assert_eq!(postings.global_df(), 4, "[{label}] df global");
                assert_eq!(postings.per_segment.len(), 3, "[{label}] cases alignées");
                assert_eq!(
                    matches!(
                        postings.per_segment[0].as_ref(),
                        Some(SegmentPostingsCursor::Disk(_))
                    ),
                    expected_first,
                    "[{label}] variante du premier segment"
                );
                assert_eq!(
                    matches!(
                        postings.per_segment[1].as_ref(),
                        Some(SegmentPostingsCursor::Disk(_))
                    ),
                    expected_second,
                    "[{label}] variante du second segment"
                );
                assert!(
                    postings.per_segment[2].is_none(),
                    "[{label}] le segment actif vide doit rester une absence locale"
                );
                assert_eq!(
                    collect_segmented_doc_ids(&mut postings),
                    vec![0, 1, 2, 3],
                    "[{label}] les segments doivent se concaténer par doc_id"
                );
            };

        assert_layout("RAM", &ram, false, false);
        assert_layout("disque", &disk, true, true);
        assert_layout("mixte", &mixed, false, true);
    }

    #[test]
    fn p2_segmented_postings_checked_refuse_un_segment_illisible_sans_vue_partielle() {
        let (mut index, _) = multi_segment_index_with_disk(true);
        Arc::make_mut(&mut index.segments[1])
            .terms
            .test_remove_postings_segment();

        let error = index
            .segmented_postings_checked("BODY", "commun")
            .expect_err("le second segment illisible doit interrompre la vue P2");
        assert_eq!(
            error.reason(),
            crate::postings::PostingsReadError::MissingCoverage
        );
        assert_eq!(
            error.disk_block_counts(),
            (0, 1),
            "le curseur du premier segment doit rester compté après l'échec tardif"
        );
    }

    #[cfg(unix)]
    #[test]
    fn candidate_probe_propagates_a_late_block_error() {
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(true);
        let block_size = crate::postings::BLOCK_SIZE as u32;
        index
            .add_documents_with_mapping_deferred(
                (0..4 * block_size).map(|id| (id, [("body", "dense")])),
                &IndexMapping::default(),
            )
            .unwrap();
        index.materialize_terms_and_finalize_postings().unwrap();
        let targets = [0, 3 * block_size];
        assert_eq!(
            index.probe_term_doc_ids("body", "dense", &targets),
            Ok(Some(targets.to_vec()))
        );
        let mut frequencies = index.term_frequency_cursor("body", "dense").unwrap();
        assert_eq!(frequencies.frequency(0), Ok(1));
        index
            .segment()
            .terms
            .test_corrupt_last_block_padding("body", "dense");
        assert_eq!(
            index.term_doc_ids_checked("body", "dense"),
            Err(PostingsReadError::Corrupt)
        );
        assert_eq!(
            index.probe_term_doc_ids("body", "dense", &[0]),
            Ok(Some(vec![0]))
        );
        assert_eq!(
            index.probe_term_doc_ids("body", "dense", &targets),
            Err(PostingsReadError::Corrupt)
        );
        assert_eq!(
            frequencies.frequency(targets[1]),
            Err(PostingsReadError::Corrupt)
        );
    }

    #[test]
    fn scoring_walks_share_one_disk_directory_in_either_open_order() {
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(true);
        let block_size = crate::postings::BLOCK_SIZE as u32;
        index
            .add_documents_with_mapping_deferred(
                (0..3 * block_size).map(|id| (id, [("body", "dense dense")])),
                &IndexMapping::default(),
            )
            .unwrap();
        index.materialize_terms_and_finalize_postings().unwrap();

        for batch_first in [true, false] {
            let mut term = index.term_frequency_cursor("body", "dense").unwrap();
            if !batch_first {
                assert_eq!(term.frequency(0), Ok(2));
            }
            let mut matches = Vec::new();
            assert_eq!(
                term.visit_matches(&[block_size - 1, block_size], |slot, freq| {
                    matches.push((slot, freq));
                }),
                Ok(true)
            );
            assert_eq!(matches, [(0, 2), (1, 2)]);
            assert_eq!(term.frequency(0), Ok(2));
            let Some(FrequencyPostings::Disk { cursor, .. }) = &term.postings else {
                panic!("ordinary scoring did not open a disk cursor");
            };
            assert!(cursor.shares_directory_with(term.batch_postings.as_ref().unwrap()));

            assert!(term.clear_batch_postings());
            assert!(term.batch_postings.is_none());
            assert_eq!(term.frequency(2 * block_size), Ok(2));
        }
    }

    #[test]
    fn scoring_cursor_reuses_the_verified_decode_without_attestation() {
        use crate::postings::{PostingsDecodeWork, BLOCK_SIZE};

        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(true);
        index.set_p2_integrity_max_bytes_for_test(0);
        let count = (2 * BLOCK_SIZE) as u32;
        index
            .add_documents_with_mapping_deferred(
                (0..count).map(|id| (id, [("body", "dense dense")])),
                &IndexMapping::default(),
            )
            .unwrap();
        index.materialize_terms_and_finalize_postings().unwrap();
        assert_eq!(index.postings_p2_integrity_metrics().integrity_pages, 0);

        let ((), work) = PostingsDecodeWork::measure(|| {
            let mut cursor = index.term_frequency_cursor("body", "dense").unwrap();
            assert_eq!(cursor.doc_freq(), u64::from(count));
            assert_eq!(cursor.frequency(0), Ok(2));
            assert_eq!(cursor.frequency(count - 1), Ok(2));
            assert_eq!(cursor.frequency(1), Ok(2));
            assert_eq!(cursor.frequency(count), Ok(0));
            assert_eq!(
                cursor.into_postings().unwrap().unwrap().0.len(),
                count as usize
            );
        });
        assert_eq!((work.postings, work.blocks), (u64::from(count), 2));
    }

    #[test]
    fn candidate_probe_decodes_scattered_targets_in_one_pass() {
        use crate::postings::{PostingsDecodeWork, BLOCK_SIZE};

        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(true);
        index
            .add_documents_with_mapping_deferred(
                (0..(4 * BLOCK_SIZE) as u32).map(|id| (id, [("body", "dense")])),
                &IndexMapping::default(),
            )
            .unwrap();
        index.materialize_terms_and_finalize_postings().unwrap();
        let scattered = [0, BLOCK_SIZE as u32, (2 * BLOCK_SIZE) as u32];
        let (hits, work) =
            PostingsDecodeWork::measure(|| index.probe_term_doc_ids("body", "dense", &scattered));
        assert_eq!(hits, Ok(Some(scattered.to_vec())));
        assert_eq!(
            work.blocks, 4,
            "decode the whole term without probing first"
        );
    }

    #[test]
    fn checked_multi_segment_propage_un_segment_disque_illisible() {
        let (mut index, _mapping) = multi_segment_index_with_disk(true);
        Arc::make_mut(&mut index.segments[1])
            .terms
            .test_remove_postings_segment();

        assert_eq!(
            index.decode_from_segment_checked("BODY", "commun"),
            Err(crate::postings::PostingsReadError::MissingCoverage),
            "un segment illisible ne doit pas publier les segments lus avant lui"
        );
    }

    /// PR #29 review (P0): the prefix union built from the term
    /// dictionary is checked — one unreadable term (here the second
    /// disk segment's whole postings segment removed) fails the WHOLE
    /// build, and the healthy index returns the full union. A partial
    /// set must never come back as if it were the exact prefix set.
    #[test]
    fn term_prefix_doc_set_refuse_un_segment_illisible_sans_union_partielle() {
        let (index, _mapping) = multi_segment_index_with_disk(true);
        let set = index
            .term_prefix_doc_set("BODY", "com")
            .expect("healthy union");
        assert_eq!(set.len(), 4, "every document holds BODY=commun");
        for doc_id in 0..4 {
            assert!(set.contains(doc_id), "doc {doc_id} in the union");
        }
        assert!(
            index
                .term_prefix_doc_set("BODY", "zzz")
                .expect("absent prefix reads fine")
                .is_empty(),
            "no term starts with zzz"
        );

        let (mut index, _mapping) = multi_segment_index_with_disk(true);
        Arc::make_mut(&mut index.segments[1])
            .terms
            .test_remove_postings_segment();
        let error = index
            .term_prefix_doc_set("BODY", "com")
            .expect_err("one unreadable term must fail the whole prefix set");
        assert_eq!(error, crate::postings::PostingsReadError::MissingCoverage);
    }

    #[test]
    fn checked_multi_segment_rejette_un_prefixe_ram_borne() {
        let mut index = multi_segment_index_with_large_common_term();
        assert!(
            Arc::make_mut(&mut index.segments[0])
                .terms
                .test_truncate_ram_term_metadata("BODY", "commun"),
            "la fixture doit contenir un terme RAM dont le préfixe reste borné"
        );

        assert_eq!(
            index.decode_from_segment_checked("BODY", "commun"),
            Err(crate::postings::PostingsReadError::Corrupt),
            "un préfixe RAM borné ne doit pas être publié par la fusion"
        );
    }

    #[test]
    fn checked_multi_segment_rejette_la_troncature_ram_intra_bloc_130_vers_129() {
        let mut index = multi_segment_index_with_intra_block_common_term();
        assert_eq!(
            index.segments[0]
                .terms
                .postings("BODY", "commun")
                .expect("la fixture doit contenir le terme")
                .count(),
            130,
            "le premier segment doit reproduire le cas source 130 -> 129"
        );
        assert!(
            Arc::make_mut(&mut index.segments[0])
                .terms
                .test_truncate_ram_term_metadata("BODY", "commun"),
            "la fixture doit réduire exactement 130 postings RAM à 129"
        );

        assert_eq!(
            index.decode_from_segment_checked("BODY", "commun"),
            Err(crate::postings::PostingsReadError::Corrupt),
            "la lecture checked doit refuser 130 -> 129 même avec deux blocs"
        );
    }

    #[test]
    fn subfields_and_doc_len_resolve_across_segment_boundaries() {
        let (index, _mapping) = multi_segment_index();

        // Sub-field columns are LOCAL per segment; the public API takes a
        // GLOBAL doc_id and must route it through the right segment.
        assert_eq!(
            index.subfield_value("NOM.raw", 0).as_deref(),
            Some("dupont martin")
        );
        assert_eq!(index.subfield_value("NOM.raw", 1).as_deref(), Some("dupre"));
        assert_eq!(
            index.subfield_value("NOM.raw", 2).as_deref(),
            Some("bernard")
        );
        assert_eq!(
            index.subfield_value("NOM.raw", 3).as_deref(),
            Some("petit durand")
        );
        assert_eq!(
            index.subfield_value("NOM.raw", 4),
            None,
            "doc_id 4 was never written (empty active segment)"
        );

        // doc_len is exposed per segment with its doc_base, LOCAL indexing.
        let per_segment = index.field_stats_segments("NOM");
        assert_eq!(per_segment.len(), 2, "two sealed segments recorded NOM");
        let (base0, stats0) = per_segment[0];
        let (base1, stats1) = per_segment[1];
        assert_eq!(base0, 0);
        assert_eq!(base1, 2);
        assert_eq!(stats0.doc_len(0), Some(2), "doc 0: 'Dupont Martin'");
        assert_eq!(stats0.doc_len(1), Some(1), "doc 1: 'Dupré'");
        assert_eq!(stats1.doc_len(0), Some(1), "doc 2 locally 0: 'Bernard'");
        assert_eq!(
            stats1.doc_len(1),
            Some(2),
            "doc 3 locally 1: 'Petit Durand'"
        );
        // The dense arrays are sized to their OWN segment, not the corpus
        // (the design's "maladie B" guard).
        assert!(stats1.doc_len_dense().len() <= 2);
    }

    #[test]
    fn stale_doc_id_below_active_doc_base_is_rejected_as_duplicate() {
        let (mut index, mapping) = multi_segment_index();
        // doc_id 1 belongs to the FIRST sealed segment's range — re-adding
        // it must be the same `DuplicateDocId` error S1 raised, never a
        // panic in `merge_analyzed`'s local-id translation.
        let err = index
            .add_documents_with_mapping_deferred([(1, [("NOM", "Rejoue")])], &mapping)
            .expect_err("re-using a sealed segment's doc_id must fail");
        assert_eq!(err, DocumentIndexError::DuplicateDocId { doc_id: 1 });
    }

    #[test]
    fn clear_collapses_multi_segment_back_to_one() {
        let (mut index, mapping) = multi_segment_index();
        assert!(index.segment_count() > 1);

        index.clear();

        assert_eq!(
            index.segment_count(),
            1,
            "rebuild_index()'s clear() must always reproduce a mono-segment index"
        );
        assert_eq!(index.live_doc_count(), 0);
        assert_eq!(index.doc_ids(), Vec::<u32>::new());
        // The rebuild replay starts over from doc_id 0 — accepted again.
        index
            .add_documents_with_mapping_deferred([(0, [("NOM", "Neuf")])], &mapping)
            .expect("doc_id 0 must be insertable again after clear()");
        assert_eq!(index.doc_ids(), vec![0]);
    }

    #[test]
    fn refresh_seals_the_delta_as_one_more_segment() {
        // Budget too high for any per-chunk flush: only the `_refresh`
        // sealing (`materialize_terms_and_finalize_postings` with a budget
        // CONFIGURED) creates segments.
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(u64::MAX));
        index.set_postings_disk_enabled(false);
        // Plan segments S3: merge pinned OFF — the exact segment counts
        // asserted below must not depend on the ambient `SURCH_MERGE_FANIN`.
        index.set_merge_fanin_override(0);

        index
            .add_documents_with_mapping_deferred([(0, [("NOM", "Dupont")])], &mapping)
            .expect("doc 0");
        index.maybe_flush_by_budget().unwrap();
        assert_eq!(
            index.segment_count(),
            1,
            "a huge budget must not flush mid-ingestion"
        );
        index.materialize_terms_and_finalize_postings().unwrap();
        assert_eq!(index.segment_count(), 2, "refresh sealed generation 1");

        index
            .add_documents_with_mapping_deferred([(1, [("NOM", "Dupré")])], &mapping)
            .expect("doc 1");
        index.materialize_terms_and_finalize_postings().unwrap();
        assert_eq!(index.segment_count(), 3, "refresh sealed generation 2");

        // A refresh with NOTHING written in between must not push a
        // useless empty segment.
        index.materialize_terms_and_finalize_postings().unwrap();
        assert_eq!(index.segment_count(), 3, "empty delta seals nothing");

        assert_eq!(index.doc_ids(), vec![0, 1]);
        assert_eq!(
            index.subfield_value("NOM.raw", 0).as_deref(),
            Some("dupont")
        );
        assert_eq!(index.subfield_value("NOM.raw", 1).as_deref(), Some("dupre"));
    }

    #[test]
    fn flush_budget_env_resolution_defaults_and_disables() {
        // Unset (and unparseable) yields the code default (256 MiB).
        assert_eq!(
            flush_budget_bytes_from(None),
            Some(DEFAULT_FLUSH_BUDGET_BYTES)
        );
        assert_eq!(DEFAULT_FLUSH_BUDGET_BYTES, 268_435_456);
        assert_eq!(
            flush_budget_bytes_from(Some("")),
            Some(DEFAULT_FLUSH_BUDGET_BYTES)
        );
        assert_eq!(
            flush_budget_bytes_from(Some("not-a-number")),
            Some(DEFAULT_FLUSH_BUDGET_BYTES)
        );
        // An explicit `0` disables the budget.
        assert_eq!(flush_budget_bytes_from(Some("0")), None);
        assert_eq!(flush_budget_bytes_from(Some(" 0 ")), None);
        // An explicit value is used as-is.
        assert_eq!(flush_budget_bytes_from(Some("1024")), Some(1024));
        assert_eq!(
            flush_budget_bytes_from(Some("268435456")),
            Some(268_435_456)
        );
    }

    #[test]
    fn budget_forced_off_stays_mono_segment_regardless_of_env() {
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        // `Forced(None)`: the S1 reversibility contract, pinned so this
        // test stays green even under `SURCH_FLUSH_BUDGET_BYTES=... cargo test`.
        index.set_flush_budget_bytes_override(None);
        // Pinned OFF for the same determinism reason (`SURCH_POSTINGS_DISK`),
        // so the `postings_disk_backed()` assertion below is unambiguous.
        index.set_postings_disk_enabled(false);

        index
            .add_documents_with_mapping_deferred(
                [(0, [("NOM", "Dupont")]), (1, [("NOM", "Dupré")])],
                &mapping,
            )
            .expect("docs 0-1");
        index.maybe_flush_by_budget().unwrap();
        assert_eq!(
            index.segment_count(),
            1,
            "budget off: maybe_flush_by_budget must be a strict no-op"
        );
        index.materialize_terms_and_finalize_postings().unwrap();

        assert_eq!(
            index.segment_count(),
            1,
            "budget off must keep the historical mono-segment layout forever \
             (refresh replaces segments[0] in place, never appends)"
        );
        assert_eq!(index.segments[0].doc_base, 0);
        assert!(!index.postings_disk_backed());
        assert_eq!(index.doc_ids(), vec![0, 1]);
        assert_eq!(
            index.subfield_value("NOM.raw", 0).as_deref(),
            Some("dupont")
        );
        assert_eq!(index.subfield_value("NOM.raw", 1).as_deref(), Some("dupre"));
    }

    // ---------------------------------------------------------------------
    // Plan segments S3: tiered merge (`docs/paper/design-segments-pic-borne-2026-07-05.md`)
    // ---------------------------------------------------------------------

    /// Deterministic `doc_count`-doc corpus (5 cycling `NOM` values, a
    /// shared `BODY` term so at least one term spans every segment), one
    /// doc PER CHUNK with a forced tiny budget so every chunk seals its
    /// own segment (mirrors `surch-api`'s "call `maybe_flush_by_budget`
    /// once per bulk chunk" contract), then a final `_refresh`-style seal.
    /// `fanin`/`disk_enabled` are forced explicitly — never read from the
    /// process env — so the test is deterministic regardless of
    /// `SURCH_MERGE_FANIN`/`SURCH_POSTINGS_DISK` in the ambient test
    /// process (same rationale as every other override in this module).
    fn build_merge_test_index(
        doc_count: u32,
        fanin: usize,
        disk_enabled: bool,
    ) -> (DocumentIndex, IndexMapping) {
        build_merge_test_index_with_cap(doc_count, fanin, disk_enabled, None)
    }

    /// Same corpus/knobs as [`build_merge_test_index`], plus an explicit
    /// [`DocumentIndex::set_merge_max_docs_override`] — Plan segments S3b
    /// (`docs/paper/design-segments-pic-borne-2026-07-05.md` §S3b, "cap de
    /// taille de tier"). `max_docs: None` reproduces `build_merge_test_index`
    /// exactly (the reversibility default).
    fn build_merge_test_index_with_cap(
        doc_count: u32,
        fanin: usize,
        disk_enabled: bool,
        max_docs: Option<u64>,
    ) -> (DocumentIndex, IndexMapping) {
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_merge_fanin_override(fanin);
        index.set_postings_disk_enabled(disk_enabled);
        index.set_merge_max_docs_override(max_docs);

        const NAMES: [&str; 5] = [
            "Dupont Martin",
            "Dupré",
            "Bernard",
            "Petit Durand",
            "Lefèvre Noir",
        ];
        for doc_id in 0..doc_count {
            let name = NAMES[doc_id as usize % NAMES.len()];
            index
                .add_documents_with_mapping_deferred(
                    [(doc_id, [("NOM", name), ("BODY", "commun lorem")])],
                    &mapping,
                )
                .unwrap_or_else(|err| panic!("doc {doc_id} should index: {err:?}"));
            index.maybe_flush_by_budget().unwrap();
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        (index, mapping)
    }

    #[test]
    fn merge_fanin_zero_never_merges() {
        // S3 reversibility flag: `SURCH_MERGE_FANIN=0` (forced here via the
        // per-index override) must reproduce EXACTLY the S2 layout — one
        // sealed segment per doc (budget=1 flushes every chunk) plus the
        // fresh active one, unaffected by the merge feature existing at all.
        const DOC_COUNT: u32 = 10;
        let (index, _mapping) = build_merge_test_index(DOC_COUNT, 0, false);
        assert_eq!(
            index.segment_count(),
            DOC_COUNT as usize + 1,
            "fanin=0 must never merge"
        );
    }

    /// Global `doc_len` of `field` read through the per-segment columns.
    fn global_doc_len(index: &DocumentIndex, field: &str, doc: u32) -> Option<u64> {
        index
            .field_stats_segments(field)
            .into_iter()
            .rev()
            .find(|(base, _)| *base <= doc)
            .and_then(|(base, stats)| stats.doc_len(doc - base))
    }

    #[test]
    fn merge_keeps_no_norms_columns_empty_and_pads_text_gaps() {
        // Memory lot M2. `NOM.raw` (keyword, no norms) records no length:
        // its merged column stays empty instead of run-sized zeros. `NOM`
        // (text) is absent from every odd document's segment: its merged
        // column keeps the zero padding there so offsets do not shift.
        const DOC_COUNT: u32 = 12;
        let mapping = nom_multi_field_mapping();
        let build = |fanin: usize| {
            let mut index = DocumentIndex::new();
            index.set_flush_budget_bytes_override(Some(1));
            index.set_merge_fanin_override(fanin);
            for doc_id in 0..DOC_COUNT {
                let fields: Vec<(&str, &str)> = if doc_id % 2 == 0 {
                    vec![("NOM", "Dupont Martin"), ("BODY", "commun")]
                } else {
                    vec![("BODY", "commun lorem ipsum")]
                };
                index
                    .add_documents_with_mapping_deferred([(doc_id, fields)], &mapping)
                    .expect("doc indexes");
                index.maybe_flush_by_budget().unwrap();
            }
            index.materialize_terms_and_finalize_postings().unwrap();
            index
        };
        let merged = build(3);
        let oracle = build(0);
        assert!(merged.segment_count() < oracle.segment_count());

        let raw = merged.field_stats_segments("NOM.raw");
        assert!(!raw.is_empty(), "NOM.raw keeps its BM25 counters");
        for (base, stats) in raw {
            assert!(
                stats.doc_len_dense().is_empty(),
                "segment at {base}: no-norms column must stay empty"
            );
        }
        assert_eq!(
            merged.field_stats_aggregated("NOM.raw"),
            oracle.field_stats_aggregated("NOM.raw")
        );
        for field in ["NOM", "BODY"] {
            for doc in 0..DOC_COUNT {
                assert_eq!(
                    global_doc_len(&merged, field, doc),
                    global_doc_len(&oracle, field, doc),
                    "{field} doc {doc}"
                );
            }
        }
        assert_eq!(global_doc_len(&merged, "NOM", 0), Some(2));
        assert_eq!(global_doc_len(&merged, "NOM", 1), None);
        assert_eq!(global_doc_len(&merged, "NOM", 10), Some(2));
    }

    #[test]
    fn merge_cascades_and_matches_unmerged_oracle() {
        const DOC_COUNT: u32 = 40;
        // `merged`: fan-in 3 forces real, cascading merges. `oracle`: the
        // SAME corpus with merging disabled (fanin=0) — a known-correct
        // multi-segment layout (proven by the S2 tests above) used as the
        // ground truth every read below must agree with bit-for-bit.
        let (merged, _mapping) = build_merge_test_index(DOC_COUNT, 3, false);
        let (oracle, _mapping) = build_merge_test_index(DOC_COUNT, 0, false);

        assert_eq!(
            oracle.segment_count(),
            DOC_COUNT as usize + 1,
            "sanity: the un-merged oracle must have one segment per doc"
        );
        assert!(
            merged.segment_count() < oracle.segment_count(),
            "merge (fanin=3) must produce fewer segments than the unmerged \
             oracle: merged={}, oracle={}",
            merged.segment_count(),
            oracle.segment_count()
        );
        assert!(
            merged.segment_count() <= 15,
            "merge should have cascaded well below one segment per doc \
             (LogMergePolicy-style tiering), got {} segments for {DOC_COUNT} docs",
            merged.segment_count()
        );

        // Global doc-id / live-doc reads agree exactly.
        assert_eq!(merged.doc_ids(), oracle.doc_ids());
        assert_eq!(merged.live_doc_count(), oracle.live_doc_count());

        // (b) BM25 stats aggregated per field agree exactly — doc_count,
        // total_terms, min_doc_len (avg_doc_len is derived from the first
        // two, see `AggregatedFieldStats::avg_doc_len`), summed during the
        // merge's field_stats concat, never re-derived from the quantized
        // `doc_len_dense` byte.
        for field in ["NOM", "BODY"] {
            assert_eq!(
                merged.field_stats_aggregated(field),
                oracle.field_stats_aggregated(field),
                "field_stats_aggregated diverged for {field}"
            );
        }

        // Per-term postings (doc_freq + doc_ids + freqs) agree exactly —
        // the proxy for "search results identical" at this crate's level
        // (BM25 scoring itself lives in `surch-api`; see
        // `segment_merge_parity.rs` for the end-to-end `_search` gate).
        for term in ["commun", "lorem"] {
            let sorted_pairs = |index: &DocumentIndex| -> Vec<(u32, u32)> {
                let (ids, freqs) = index
                    .decode_from_segment("BODY", term)
                    .unwrap_or_else(|| panic!("BODY={term} must be present"));
                let mut pairs: Vec<(u32, u32)> = ids.into_iter().zip(freqs).collect();
                pairs.sort_unstable();
                pairs
            };
            assert_eq!(
                sorted_pairs(&merged),
                sorted_pairs(&oracle),
                "BODY={term} postings diverged between merged and oracle"
            );
        }
        for name in [
            "dupont martin",
            "dupre",
            "bernard",
            "petit durand",
            "lefevre noir",
        ] {
            assert_eq!(
                merged.decode_from_segment("NOM.raw", name),
                oracle.decode_from_segment("NOM.raw", name),
                "NOM.raw={name} postings diverged between merged and oracle"
            );
        }

        // (e) sub-field values (dict remap) and doc_len (dense concat with
        // local-offset remap) agree for EVERY doc — proof the merge's
        // per-segment offset arithmetic survived cascading merges.
        // `resolve_doc_len` reproduces `surch-api`'s multi-segment
        // resolution (last segment whose `doc_base <= doc_id`, then LOCAL
        // indexing) — a local index past a segment's own range reads the
        // dense slice out of bounds and yields `None`, never a wrong byte.
        let resolve_doc_len = |index: &DocumentIndex, field: &str, doc_id: u32| -> Option<u64> {
            index
                .field_stats_segments(field)
                .into_iter()
                .rev()
                .find(|(doc_base, _)| *doc_base <= doc_id)
                .and_then(|(doc_base, stats)| stats.doc_len(doc_id - doc_base))
        };
        for doc_id in 0..DOC_COUNT {
            assert_eq!(
                merged.subfield_value("NOM.raw", doc_id),
                oracle.subfield_value("NOM.raw", doc_id),
                "NOM.raw diverged for doc {doc_id}"
            );
            for field in ["NOM", "BODY"] {
                assert_eq!(
                    resolve_doc_len(&merged, field, doc_id),
                    resolve_doc_len(&oracle, field, doc_id),
                    "doc_len diverged for doc {doc_id} field {field}"
                );
                assert!(
                    resolve_doc_len(&merged, field, doc_id).is_some(),
                    "every doc has a recorded {field} length in this corpus \
                     (guards against a trivially-equal None == None pass)"
                );
            }
        }
    }

    #[test]
    fn merge_cap_bounds_run_doc_count_and_matches_unmerged_oracle() {
        // Plan segments S3b (`docs/paper/design-segments-pic-borne-2026-07-05.md`
        // §S3b, "cap de taille de tier"): a small `SURCH_MERGE_MAX_DOCS`
        // cap must (a) still cascade merges up to the cap, (b) never let
        // any sealed segment's `doc_count` exceed it, and (c) still
        // produce results identical to the unmerged oracle — the cap only
        // changes segmentation granularity, never correctness.
        const DOC_COUNT: u32 = 60;
        const FANIN: usize = 3;
        const CAP: u64 = 5;
        let (capped, _mapping) =
            build_merge_test_index_with_cap(DOC_COUNT, FANIN, false, Some(CAP));
        let (uncapped, _mapping) = build_merge_test_index(DOC_COUNT, FANIN, false);
        let (oracle, _mapping) = build_merge_test_index(DOC_COUNT, 0, false);

        let sealed_end = capped.segments.len() - 1;
        assert!(
            capped.segments[..sealed_end]
                .iter()
                .all(|segment| u64::from(segment.doc_count) <= CAP),
            "every sealed segment must respect the {CAP}-doc cap, got sizes {:?}",
            capped.segments[..sealed_end]
                .iter()
                .map(|s| s.doc_count)
                .collect::<Vec<_>>()
        );
        assert!(
            capped.segment_count() > uncapped.segment_count(),
            "a small cap must force MORE (smaller) segments than the \
             uncapped merge policy: capped={}, uncapped={}",
            capped.segment_count(),
            uncapped.segment_count()
        );
        assert!(
            capped.segment_count() < oracle.segment_count(),
            "the cap must still cascade merges below one segment per doc: \
             capped={}, oracle={}",
            capped.segment_count(),
            oracle.segment_count()
        );

        // Parity vs the unmerged oracle: the cap must never lose or
        // duplicate data, only change how many segments it lands in.
        assert_eq!(capped.doc_ids(), oracle.doc_ids());
        assert_eq!(capped.live_doc_count(), oracle.live_doc_count());
        for field in ["NOM", "BODY"] {
            assert_eq!(
                capped.field_stats_aggregated(field),
                oracle.field_stats_aggregated(field),
                "field_stats_aggregated diverged for {field} under a cap"
            );
        }
        for term in ["commun", "lorem"] {
            let sorted_pairs = |index: &DocumentIndex| -> Vec<(u32, u32)> {
                let (ids, freqs) = index
                    .decode_from_segment("BODY", term)
                    .unwrap_or_else(|| panic!("BODY={term} must be present"));
                let mut pairs: Vec<(u32, u32)> = ids.into_iter().zip(freqs).collect();
                pairs.sort_unstable();
                pairs
            };
            assert_eq!(
                sorted_pairs(&capped),
                sorted_pairs(&oracle),
                "BODY={term} postings diverged under a cap"
            );
        }
        for doc_id in 0..DOC_COUNT {
            assert_eq!(
                capped.subfield_value("NOM.raw", doc_id),
                oracle.subfield_value("NOM.raw", doc_id),
                "NOM.raw diverged for doc {doc_id} under a cap"
            );
        }
    }

    #[test]
    fn merge_ram_and_disk_modes_produce_identical_reads() {
        // (d) the same merge policy driving a RAM-backed vs a disk-backed
        // `TermDictionary` per source segment must read back identically —
        // `merge_term_dictionaries` branches per SOURCE (`disk_backed()`),
        // not on a single global assumption.
        const DOC_COUNT: u32 = 24;
        let (ram, _mapping) = build_merge_test_index(DOC_COUNT, 3, false);
        let (disk, _mapping) = build_merge_test_index(DOC_COUNT, 3, true);

        assert!(ram.segment_count() > 1, "sanity: merge must have run");
        assert_eq!(ram.doc_ids(), disk.doc_ids());
        assert_eq!(ram.live_doc_count(), disk.live_doc_count());
        for field in ["NOM", "BODY"] {
            assert_eq!(
                ram.field_stats_aggregated(field),
                disk.field_stats_aggregated(field),
                "field_stats_aggregated diverged RAM vs disk for {field}"
            );
        }
        for term in ["commun", "lorem"] {
            let sorted_pairs = |index: &DocumentIndex| -> Vec<(u32, u32)> {
                let (ids, freqs) = index
                    .decode_from_segment("BODY", term)
                    .unwrap_or_else(|| panic!("BODY={term} must be present"));
                let mut pairs: Vec<(u32, u32)> = ids.into_iter().zip(freqs).collect();
                pairs.sort_unstable();
                pairs
            };
            assert_eq!(
                sorted_pairs(&ram),
                sorted_pairs(&disk),
                "BODY={term} postings diverged RAM vs disk merged reads"
            );
        }
        for doc_id in 0..DOC_COUNT {
            assert_eq!(
                ram.subfield_value("NOM.raw", doc_id),
                disk.subfield_value("NOM.raw", doc_id),
                "NOM.raw diverged RAM vs disk for doc {doc_id}"
            );
        }
        // Plan segments S5c: same corpus, now via the FULL-COLUMN-SCAN
        // accessor `AppState::subfield_projection` actually uses — must
        // agree exactly with the per-doc accessor above.
        assert_eq!(
            ram.subfield_projection("NOM.raw"),
            disk.subfield_projection("NOM.raw"),
            "subfield_projection diverged RAM vs disk merged reads"
        );
        // White-box: prove this test actually exercised the spilled merge
        // path (`merge_subfield_values` reading from an ALREADY-spilled
        // source, since `build_merge_test_index(_, _, true)` spills at
        // EVERY per-chunk seal before any cascade even runs), not a
        // silent resident fallback — and that the merged segment itself
        // was re-spilled, now via the S3b STREAMED path
        // (`merge_subfield_column_streamed`, see
        // `merge_subfield_streamed_matches_resident_merge` below for the
        // dedicated streamed-vs-resident parity check).
        assert!(
            disk.subfield_segment_bytes() > 0,
            "merged disk-enabled index must have spilled subfield bytes on disk"
        );
        assert_eq!(
            ram.subfield_segment_bytes(),
            0,
            "RAM-mode index must never create a subfield segment file"
        );
        for segment in &disk.segments[..disk.segments.len() - 1] {
            if let Some(column) = segment.subfield_values.get("NOM.raw") {
                assert!(
                    column.disk.is_some(),
                    "every sealed segment's NOM.raw column must be spilled under disk_enabled"
                );
            }
        }
    }

    #[test]
    fn merge_subfield_streamed_matches_resident_merge() {
        // Plan segments S3b (`docs/paper/design-segments-pic-borne-2026-07-05.md`
        // §S3b): white-box parity between the new STREAMED merge+spill
        // (`merge_subfield_column_streamed` — dict pass, then a
        // per-SOURCE codes pass appended directly to a fresh file, NEVER
        // holding the run's whole `Σ doc_count`-sized `codes` array
        // resident) and the historical fully-resident merge
        // (`merge_subfield_column_resident`, kept as the best-effort
        // fallback) — both consuming the SAME already-spilled source
        // segments, so this exercises `SubfieldColumn::dict_only`/
        // `codes_only`'s `pread` paths, not their resident-clone
        // shortcuts.
        const DOC_COUNT: u32 = 11;
        let (index, _mapping) = build_merge_test_index(DOC_COUNT, 0, true);
        // fanin=0: never auto-merges, so every doc got its OWN sealed
        // segment — `run` is exactly the sealed prefix (excludes the
        // final, still-empty active segment).
        let run: &[Arc<Segment>] = &index.segments[..index.segments.len() - 1];
        assert!(run.len() >= 3, "sanity: need several sources to merge");
        assert!(
            run.iter().all(|segment| segment
                .subfield_values
                .get("NOM.raw")
                .is_some_and(|column| column.disk.is_some())),
            "every source's NOM.raw column must already be spilled for this test \
             to actually exercise dict_only/codes_only's pread paths"
        );

        let mut store = SubfieldSegment::for_merge("subfields");
        let [go_on, cancelled] = [false, true].map(AtomicBool::new);
        let streamed = merge_subfield_column_streamed(run, "NOM.raw", &mut store, &go_on)
            .expect("streaming must succeed under normal (non-failing) I/O");
        assert!(
            streamed.disk.is_some(),
            "a successful streamed merge must produce an already-spilled column"
        );
        let resident = merge_subfield_column_resident(run, "NOM.raw", &go_on).unwrap();
        for interrupted in [
            merge_subfield_column_streamed(run, "NOM.raw", &mut store, &cancelled),
            merge_subfield_column_resident(run, "NOM.raw", &cancelled),
        ] {
            assert!(matches!(interrupted, Err(MergeError::Cancelled)));
        }
        assert!(
            resident.disk.is_none(),
            "the resident fallback must produce a RAM column (nothing to \
             compare against otherwise)"
        );

        let merged_doc_count: u32 = run.iter().map(|segment| segment.doc_count).sum();
        let streamed_materialized = streamed.materialized(Some(&store));
        for doc_id in 0..merged_doc_count {
            assert_eq!(
                streamed_materialized.get(doc_id),
                resident.get(doc_id),
                "streamed vs resident merge diverged for local doc_id {doc_id}"
            );
        }
    }

    #[test]
    fn subfield_spill_is_transparent_across_a_plain_seal() {
        // Plan segments S5c: NOT a merge scenario — exercises the ordinary
        // seal path (`materialize_terms_and_finalize_postings` →
        // `Segment::seal_subfield_columns`) directly on a mono-segment
        // index, forcing exactly one real `_refresh` so the column is
        // genuinely spilled (not merely finalized). Compares against a RAM
        // oracle built from the SAME corpus with the flag off.
        let mapping = nom_multi_field_mapping();
        const DOC_COUNT: u32 = 30;

        let build = |disk_enabled: bool| -> DocumentIndex {
            let mut index = DocumentIndex::new();
            // Pinned deterministic regardless of ambient env (same
            // rationale as every other override in this module): forcing
            // "no budget" keeps this a single-segment test, isolating the
            // ordinary seal path from S3's merge path (covered separately
            // by `merge_ram_and_disk_modes_produce_identical_reads`).
            index.set_flush_budget_bytes_override(None);
            index.set_postings_disk_enabled(disk_enabled);
            for doc_id in 0..DOC_COUNT {
                index
                    .add_documents_with_mapping_deferred(
                        [(doc_id, [("NOM", format!("Nom Numero {doc_id}"))])],
                        &mapping,
                    )
                    .unwrap_or_else(|err| panic!("doc {doc_id}: {err:?}"));
            }
            index.materialize_terms_and_finalize_postings().unwrap();
            index
        };

        let ram = build(false);
        let disk = build(true);
        assert_eq!(ram.segment_count(), 1, "sanity: mono-segment RAM oracle");
        assert_eq!(disk.segment_count(), 1, "sanity: mono-segment disk index");

        // White-box: the disk-enabled index actually spilled — proves the
        // parity checks below exercise the pread path, not a silent
        // resident fallback.
        let disk_segment = &disk.segments[0];
        assert!(
            disk_segment.subfield_segment.is_some(),
            "disk-enabled seal must create a shared subfield segment file"
        );
        let disk_column = disk_segment
            .subfield_values
            .get("NOM.raw")
            .expect("NOM.raw column present");
        assert!(disk_column.disk.is_some(), "column must be spilled");
        assert!(
            disk_column.dict.is_empty() && disk_column.codes.is_empty(),
            "resident dict/codes must be emptied once spilled"
        );
        let ram_segment = &ram.segments[0];
        assert!(ram_segment.subfield_segment.is_none());
        let ram_column = ram_segment
            .subfield_values
            .get("NOM.raw")
            .expect("NOM.raw column present (ram)");
        assert!(ram_column.disk.is_none());

        // Parity: single-doc accessor.
        for doc_id in 0..DOC_COUNT {
            assert_eq!(
                ram.subfield_value("NOM.raw", doc_id),
                disk.subfield_value("NOM.raw", doc_id),
                "NOM.raw diverged for doc {doc_id}"
            );
        }
        // Parity: the full-column-scan accessor sort/agg actually uses.
        assert_eq!(
            ram.subfield_projection("NOM.raw"),
            disk.subfield_projection("NOM.raw"),
            "subfield_projection diverged flag on vs off"
        );
        assert!(
            ram.subfield_projection("NOM.raw")
                .expect("a resident column reads")
                .is_some_and(|projection| projection.len() as u32 == DOC_COUNT),
            "sanity: every doc has a NOM.raw value in this fixture"
        );

        // Gauge: resident bytes collapse, disk footprint appears — the
        // `~0 (ou la moitié spillée)` gate from the design doc.
        assert!(
            disk_column.memory_bytes() < ram_column.memory_bytes(),
            "spilled column ({} bytes) must be smaller than the resident \
             one ({} bytes)",
            disk_column.memory_bytes(),
            ram_column.memory_bytes()
        );
        assert!(disk.subfield_segment_bytes() > 0);
        assert_eq!(ram.subfield_segment_bytes(), 0);
    }

    /// L7: Lucene indexes the empty string of a `keyword` field as a term,
    /// so such a document counts in the field's `docCount` and
    /// `sumTotalTermFreq` (ES 8.6.1 explain, run 46489311724:
    /// `COMMUNE_NAISSANCE.raw` N=10000 with 14 empty values). A `text`
    /// field with no token does not count.
    #[test]
    fn empty_keyword_value_counts_in_field_doc_count_like_lucene() {
        let mapping = IndexMapping::from_properties_value(&serde_json::json!({
            "COMMUNE": { "type": "text", "fields": { "raw": { "type": "keyword" } } },
            "CODE": { "type": "keyword" }
        }))
        .expect("mapping parses");
        let mut index = DocumentIndex::new();
        index
            .add_documents_with_mapping(
                [
                    (0, vec![("COMMUNE", "PARIS"), ("CODE", "75056")]),
                    (1, vec![("COMMUNE", ""), ("CODE", "")]),
                ],
                &mapping,
            )
            .expect("both documents index");
        let count = |field: &str| {
            index
                .field_stats_aggregated(field)
                .map(|s| (s.doc_count, s.total_terms))
        };
        assert_eq!(count("COMMUNE.raw"), Some((2, 2)));
        assert_eq!(count("CODE"), Some((2, 2)));
        assert_eq!(count("COMMUNE"), Some((1, 1)));
        // Postings completion: the empty keyword value is an actual term
        // of the keyword field and of the keyword sub-field, while the
        // `text` parent still indexes no term for it.
        assert_eq!(index.term_doc_ids("CODE", ""), vec![1]);
        assert_eq!(index.term_doc_ids("COMMUNE.raw", ""), vec![1]);
        assert!(index.term_doc_ids("COMMUNE", "").is_empty());
    }

    /// ES 8.6.1 `KeywordFieldMapper.java:988`: a keyword value longer than
    /// `ignore_above` (UTF-16 code units) is not indexed. It has no
    /// postings, no stored sub-field projection, and does not count in the
    /// field's `docCount` / `sumTotalTermFreq`; the parent `text` field and
    /// the other sub-fields are unaffected.
    #[test]
    fn keyword_value_above_ignore_above_is_not_indexed_nor_counted() {
        let mapping = IndexMapping::from_properties_value(&serde_json::json!({
            "NOM": { "type": "text", "fields": {
                "raw": { "type": "keyword", "ignore_above": 5 },
                "full": { "type": "keyword" }
            } },
            "CODE": { "type": "keyword", "ignore_above": 5 }
        }))
        .expect("mapping parses");
        let mut index = DocumentIndex::new();
        index
            .add_documents_with_mapping(
                [
                    (0, vec![("NOM", "abcde"), ("CODE", "12345")]),
                    (1, vec![("NOM", "abcdef"), ("CODE", "123456")]),
                    // Two characters outside the BMP: 4 UTF-16 units each
                    // pair, 6 units in total for three of them.
                    (
                        2,
                        vec![("NOM", "\u{1F600}\u{1F600}\u{1F600}"), ("CODE", "")],
                    ),
                ],
                &mapping,
            )
            .expect("documents index");
        let count = |field: &str| {
            index
                .field_stats_aggregated(field)
                .map(|s| (s.doc_count, s.total_terms))
        };
        assert_eq!(count("NOM.raw"), Some((1, 1)));
        assert_eq!(count("NOM.full"), Some((3, 3)));
        // The empty value still counts (it is not above the limit).
        assert_eq!(count("CODE"), Some((2, 2)));

        assert!(index.postings("NOM.raw", "abcde").is_some());
        assert!(index.postings("NOM.raw", "abcdef").is_none());
        assert!(index.postings("NOM.full", "abcdef").is_some());
        assert!(index.postings("CODE", "12345").is_some());
        assert!(index.postings("CODE", "123456").is_none());

        assert_eq!(index.subfield_value("NOM.raw", 0).as_deref(), Some("abcde"));
        assert_eq!(index.subfield_value("NOM.raw", 1), None);
        assert_eq!(index.subfield_value("NOM.raw", 2), None);
        assert_eq!(
            index.subfield_value("NOM.full", 1).as_deref(),
            Some("abcdef")
        );
    }

    /// Bounded keyword-sort readers (`subfield_values_for_ids` /
    /// `for_each_subfield_values`) agree with the per-doc accessor on
    /// every layout: single resident segment, sealed resident segments,
    /// spilled disk segments and merged disk segments. Missing values
    /// stay missing, an undeclared path reports not-found, and a
    /// truncated spilled segment file is an error, never empty values.
    #[test]
    fn bounded_subfield_readers_match_subfield_value_on_every_layout() {
        let mapping = nom_multi_field_mapping();
        const DOC_COUNT: u32 = 30;
        let build_single = |disk_enabled: bool| {
            let mut index = DocumentIndex::new();
            index.set_flush_budget_bytes_override(None);
            index.set_merge_fanin_override(0);
            index.set_postings_disk_enabled(disk_enabled);
            for doc_id in 0..DOC_COUNT {
                let fields: Vec<(&str, &str)> = if doc_id % 3 == 2 {
                    vec![("BODY", "commun")]
                } else {
                    let nom = match doc_id % 5 {
                        0 => "Dupont",
                        1 => "Durand",
                        2 => "Bernard",
                        3 => "Petit",
                        _ => "Martin",
                    };
                    vec![("NOM", nom), ("BODY", "commun")]
                };
                index
                    .add_documents_with_mapping_deferred([(doc_id, fields)], &mapping)
                    .expect("doc indexes");
            }
            index.materialize_terms_and_finalize_postings().unwrap();
            index
        };
        let layouts: Vec<(&str, DocumentIndex)> = vec![
            ("single-ram", build_single(false)),
            ("single-disk", build_single(true)),
            ("multi-ram", build_merge_test_index(DOC_COUNT, 0, false).0),
            ("multi-disk", build_merge_test_index(DOC_COUNT, 0, true).0),
            ("merged-disk", build_merge_test_index(DOC_COUNT, 3, true).0),
        ];
        let ids: Vec<u32> = (0..DOC_COUNT).step_by(2).collect();
        for (name, index) in &layouts {
            let expected: Vec<Option<String>> = ids
                .iter()
                .map(|&id| index.subfield_value("NOM.raw", id))
                .collect();
            assert_eq!(
                index.subfield_values_for_ids("NOM.raw", &ids),
                Ok(Some(expected.clone())),
                "{name}"
            );
            assert_eq!(
                index.subfield_values_for_ids_selective("NOM.raw", &ids),
                Ok(Some(expected.clone())),
                "{name}: selective reader"
            );
            let mut streamed: Vec<Option<String>> = Vec::new();
            let found = index
                .for_each_subfield_values(&["NOM.raw", "NOM.absent"], &ids, |_id, values| {
                    streamed.push(values[0].map(str::to_string));
                    assert_eq!(values[1], None, "{name}: undeclared path stays missing");
                })
                .expect("bounded reader succeeds");
            assert_eq!(found, vec![true, false], "{name}");
            assert_eq!(streamed, expected, "{name}");
            let mut streamed_selective: Vec<Option<String>> = Vec::new();
            let found_selective = index
                .for_each_subfield_values_selective(
                    &["NOM.raw", "NOM.absent"],
                    &ids,
                    |_id, values| {
                        streamed_selective.push(values[0].map(str::to_string));
                        assert_eq!(values[1], None, "{name}: undeclared path stays missing");
                    },
                )
                .expect("selective multi-field reader succeeds");
            assert_eq!(found_selective, vec![true, false], "{name}");
            assert_eq!(
                streamed_selective, expected,
                "{name}: selective multi-field"
            );
            assert_eq!(
                index.subfield_values_for_ids("NOM.absent", &ids),
                Ok(None),
                "{name}: undeclared path is not found"
            );
            assert_eq!(
                index.subfield_values_for_ids("NOM.raw", &[]),
                Ok(Some(Vec::new())),
                "{name}: no ids, no values"
            );
        }
    }

    /// PR #32 memory discrimination: a sparse id set against a
    /// high-cardinality spilled column (one distinct value per
    /// document) reads NO whole column and NO whole dictionary on any
    /// selective reader, while a dense id set covering the segment
    /// reads its dictionary whole exactly once (provably
    /// O(matched)) and still never a whole column (codes stay
    /// block-capped). The main-named whole-column readers instead
    /// materialise the touched segment column exactly once, as on
    /// main. Values agree with the per-doc accessor.
    #[test]
    fn selective_readers_skip_whole_dict_and_column_for_sparse_ids() {
        let mapping = nom_multi_field_mapping();
        const DOC_COUNT: u32 = 6_000;
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(None);
        index.set_merge_fanin_override(0);
        index.set_postings_disk_enabled(true);
        for doc_id in 0..DOC_COUNT {
            let nom = format!("Name{doc_id}");
            index
                .add_documents_with_mapping_deferred(
                    [(doc_id, [("NOM", nom.as_str()), ("BODY", "commun")])],
                    &mapping,
                )
                .expect("doc indexes");
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        assert!(
            index.segments[0]
                .subfield_values
                .get("NOM.raw")
                .expect("NOM.raw column present")
                .disk
                .is_some(),
            "sanity: the high-cardinality column must be spilled"
        );

        // Sparse: three scattered documents of 6 000 (the dictionary
        // of 6 000 entries still exceeds the whole-dict bound for
        // three matched documents: 4 * 3 + 4 096).
        let ids = [5_u32, 3_456, 5_999];
        let expected: Vec<Option<String>> = ids
            .iter()
            .map(|&id| index.subfield_value("NOM.raw", id))
            .collect();
        assert!(expected.iter().all(Option::is_some), "{expected:?}");

        take_subfield_whole_column_reads_for_test();
        take_subfield_whole_dict_reads_for_test();
        assert_eq!(
            index.subfield_values_for_ids_selective("NOM.raw", &ids),
            Ok(Some(expected.clone()))
        );
        assert_eq!(take_subfield_whole_column_reads_for_test(), 0);
        assert_eq!(take_subfield_whole_dict_reads_for_test(), 0);

        let mut streamed: Vec<(u32, String)> = Vec::new();
        let found = index
            .for_each_subfield_value_streaming(
                "NOM.raw",
                |start, end| ids.iter().filter(|id| **id >= start && **id < end).count(),
                ids.iter().copied(),
                |doc, value| streamed.push((doc, value.to_owned())),
            )
            .expect("streaming reader succeeds");
        assert!(found);
        assert_eq!(
            streamed,
            ids.iter()
                .zip(expected.iter())
                .map(|(&id, value)| (id, value.clone().expect("present")))
                .collect::<Vec<_>>()
        );
        assert_eq!(take_subfield_whole_column_reads_for_test(), 0);
        assert_eq!(take_subfield_whole_dict_reads_for_test(), 0);

        let mut multi: Vec<Option<String>> = Vec::new();
        let found = index
            .for_each_subfield_values_selective(&["NOM.raw"], &ids, |_id, values| {
                multi.push(values[0].map(str::to_string));
            })
            .expect("multi-field reader succeeds");
        assert_eq!(found, vec![true]);
        assert_eq!(multi, expected);
        assert_eq!(take_subfield_whole_column_reads_for_test(), 0);
        assert_eq!(take_subfield_whole_dict_reads_for_test(), 0);

        // Dense: every document. The dictionary (6 000 entries) is
        // O(matched), so exactly one bounded whole-dict read is taken;
        // the codes table is still read in capped blocks only.
        // Expected values are the `norm` normalizer's output for the
        // indexed names (the sparse leg above checked the same values
        // through the per-doc accessor).
        let all_ids: Vec<u32> = (0..DOC_COUNT).collect();
        let expected_all: Vec<Option<String>> = all_ids
            .iter()
            .map(|&id| Some(format!("name{id}")))
            .collect();
        take_subfield_whole_column_reads_for_test();
        take_subfield_whole_dict_reads_for_test();
        assert_eq!(
            index.subfield_values_for_ids_selective("NOM.raw", &all_ids),
            Ok(Some(expected_all.clone()))
        );
        assert_eq!(take_subfield_whole_column_reads_for_test(), 0);
        assert_eq!(take_subfield_whole_dict_reads_for_test(), 1);

        // The main-named readers (the large-set path) materialise the
        // touched column exactly once instead: one whole-column read
        // (its grouped dictionary read rides along).
        take_subfield_whole_column_reads_for_test();
        take_subfield_whole_dict_reads_for_test();
        assert_eq!(
            index.subfield_values_for_ids("NOM.raw", &all_ids),
            Ok(Some(expected_all))
        );
        assert_eq!(take_subfield_whole_column_reads_for_test(), 1);
        assert_eq!(take_subfield_whole_dict_reads_for_test(), 1);
    }

    #[test]
    fn bounded_subfield_reader_errors_on_a_truncated_spilled_column() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(None);
        index.set_merge_fanin_override(0);
        index.set_postings_disk_enabled(true);
        for doc_id in 0..8_u32 {
            index
                .add_documents_with_mapping_deferred([(doc_id, [("NOM", "Dupont")])], &mapping)
                .expect("doc indexes");
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        let segment = &index.segments[0];
        let column = segment
            .subfield_values
            .get("NOM.raw")
            .expect("NOM.raw column present");
        assert!(column.disk.is_some(), "sanity: column must be spilled");
        let path = segment
            .subfield_segment
            .as_ref()
            .and_then(|store| store.test_path())
            .expect("spilled segment backing path")
            .to_path_buf();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .expect("segment file opens")
            .set_len(4)
            .expect("segment file truncates");

        let error = index
            .subfield_values_for_ids("NOM.raw", &[0, 1])
            .expect_err("a truncated spilled column must error, not answer empty");
        assert_eq!(error.field_path, "NOM.raw");
        let streamed = index.for_each_subfield_values(&["NOM.raw"], &[0, 1], |_id, _values| {});
        assert_eq!(streamed.expect_err("streamed reader must error too"), error);
        // F17 P0.3: the whole-column reader fails too, instead of handing
        // out an empty column.
        assert_eq!(index.subfield_projection("NOM.raw"), Err(error));
    }

    /// Two documents per segment, one distinct `NOM.raw` each. The caller
    /// holds `OwnFiles`, so each segment has its own column file.
    fn spilled_nom_segments(segments: u32) -> DocumentIndex {
        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_merge_fanin_override(0);
        index.set_postings_disk_enabled(true);
        for segment in 0..segments {
            for doc_id in [2 * segment, 2 * segment + 1] {
                let nom = format!("Name{doc_id}");
                index
                    .add_documents_with_mapping_deferred([(doc_id, [("NOM", nom)])], &mapping)
                    .expect("doc indexes");
            }
            index.maybe_flush_by_budget().expect("segment seals");
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        index
    }

    fn names(ids: [u32; 2]) -> Vec<String> {
        ids.map(|id| format!("name{id}")).to_vec()
    }

    /// Really cut the column file of one segment to 4 bytes.
    fn truncate_nom_column(index: &DocumentIndex, position: usize) {
        let segment = &index.segments[position];
        let column = &segment.subfield_values["NOM.raw"];
        assert!(column.disk.is_some(), "the column must be spilled");
        let store = segment.subfield_segment.as_ref().expect("column store");
        let path = store.test_path().expect("a file of its own");
        assert!(store.test_truncate(4));
        let length = std::fs::metadata(path).expect("file metadata").len();
        assert_eq!(length, 4, "the file itself must be cut");
    }

    /// `(doc_base, values)` of each segment visited.
    type WalkedColumns = Vec<(u32, Vec<String>)>;

    /// Walk the whole columns into `visited`, which keeps what came before
    /// an error.
    fn walk_nom_columns(
        index: &DocumentIndex,
        wanted: impl FnMut(u32, u32) -> bool,
        visited: &mut WalkedColumns,
    ) -> std::result::Result<bool, SubfieldColumnReadError> {
        index.for_each_subfield_column("NOM.raw", wanted, |doc_base, column| {
            let values = column.iter().map(|(_, value)| value.to_owned());
            visited.push((doc_base, values.collect()));
            Ok(())
        })
    }

    /// F17 P0.3: both whole-column readers report a truncated column.
    #[test]
    fn whole_column_readers_report_a_truncated_column_in_one_segment() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let index = spilled_nom_segments(1);
        let mut visited = Vec::new();
        let walked = walk_nom_columns(&index, |_, _| true, &mut visited);
        assert_eq!(walked, Ok(true));
        assert_eq!(visited, [(0, names([0, 1]))]);

        truncate_nom_column(&index, 0);
        visited.clear();
        let walked = walk_nom_columns(&index, |_, _| true, &mut visited);
        let error = column_error("NOM.raw");
        assert_eq!(walked, Err(error.clone()));
        assert!(visited.is_empty(), "an unreadable column is not visited");
        assert_eq!(index.subfield_projection("NOM.raw"), Err(error));
    }

    /// F17 P0.3: with the middle segment of three truncated, the walk ends
    /// there and the projection is an error, not the other two segments.
    #[test]
    fn whole_column_readers_report_a_truncated_column_in_the_middle_segment() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let index = spilled_nom_segments(3);
        let healthy = [(0, names([0, 1])), (2, names([2, 3])), (4, names([4, 5]))];
        let mut visited = Vec::new();
        let walked = walk_nom_columns(&index, |_, _| true, &mut visited);
        assert_eq!(walked, Ok(true));
        assert_eq!(visited, healthy);

        truncate_nom_column(&index, 1);
        visited.clear();
        let walked = walk_nom_columns(&index, |_, _| true, &mut visited);
        let error = column_error("NOM.raw");
        assert_eq!(walked, Err(error.clone()));
        assert_eq!(visited, healthy[..1]);
        assert_eq!(index.subfield_projection("NOM.raw"), Err(error));
    }

    /// A segment refused by `wanted` is not read, so its damage is not seen.
    #[test]
    fn whole_column_walk_does_not_read_a_refused_segment() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let index = spilled_nom_segments(3);
        truncate_nom_column(&index, 1);
        let mut visited = Vec::new();
        take_subfield_whole_column_reads_for_test();
        let walked = walk_nom_columns(&index, |start, _| start != 2, &mut visited);
        assert_eq!(walked, Ok(true));
        assert_eq!(take_subfield_whole_column_reads_for_test(), 2);
        assert_eq!(visited, [(0, names([0, 1])), (4, names([4, 5]))]);
    }

    /// An error from the visitor ends the walk: no later segment is asked
    /// for, read or visited.
    #[test]
    fn whole_column_walk_stops_at_the_first_visitor_error() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let index = spilled_nom_segments(3);
        let mut asked = Vec::new();
        let mut visited = Vec::new();
        take_subfield_whole_column_reads_for_test();
        let walked = index.for_each_subfield_column(
            "NOM.raw",
            |start, _| {
                asked.push(start);
                true
            },
            |doc_base, _| {
                visited.push(doc_base);
                Err(column_error("visitor"))
            },
        );
        assert_eq!(walked, Err(column_error("visitor")));
        assert_eq!(take_subfield_whole_column_reads_for_test(), 1);
        assert_eq!(asked, [0]);
        assert_eq!(visited, [0]);
    }

    /// 429 lot: the disposable probe answers exactly the projection's
    /// errors — a truncated spilled segment, an out-of-range code,
    /// resident or spilled — and nothing for an undeclared path.
    #[test]
    fn validate_subfield_column_matches_the_projection_errors() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let index = spilled_nom_segments(3);
        assert_eq!(index.validate_subfield_column("NOM.raw"), Ok(true));
        assert_eq!(index.validate_subfield_column("NOM.absent"), Ok(false));

        truncate_nom_column(&index, 1);
        let error = column_error("NOM.raw");
        assert_eq!(
            index.validate_subfield_column("NOM.raw"),
            Err(error.clone())
        );
        assert_eq!(index.subfield_projection("NOM.raw"), Err(error));

        let index = spilled_nom_segments(1);
        overwrite_first_nom_code(&index, 9_999);
        assert_eq!(
            index.validate_subfield_column("NOM.raw"),
            Err(column_error("NOM.raw"))
        );

        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(None);
        index.set_postings_disk_enabled(false);
        for (doc_id, nom) in [(0_u32, "Name0"), (1, "Name1")] {
            index
                .add_documents_with_mapping_deferred([(doc_id, [("NOM", nom)])], &mapping)
                .expect("doc indexes");
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        assert_eq!(index.validate_subfield_column("NOM.raw"), Ok(true));
        assert!(index.corrupt_subfield_code_for_test("NOM.raw", 0, 9_999));
        assert_eq!(
            index.validate_subfield_column("NOM.raw"),
            Err(column_error("NOM.raw"))
        );
    }

    /// Terms429 lot 1 (§5.3): the checkpointed probe stops at the
    /// checkpoint error without reading later segments, and an
    /// always-Ok checkpoint reproduces the plain probe exactly.
    #[test]
    fn validate_subfield_column_checked_stops_at_the_checkpoint() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let index = spilled_nom_segments(3);
        #[derive(Debug, PartialEq)]
        enum Stop {
            Column(SubfieldColumnReadError),
            Checkpoint,
        }
        impl From<SubfieldColumnReadError> for Stop {
            fn from(error: SubfieldColumnReadError) -> Self {
                Stop::Column(error)
            }
        }
        assert_eq!(
            index.validate_subfield_column_checked::<Stop>("NOM.raw", || Ok(())),
            Ok(true)
        );
        assert_eq!(
            index.validate_subfield_column_checked::<Stop>("NOM.absent", || Ok(())),
            Ok(false)
        );
        let calls = std::cell::Cell::new(0_u32);
        take_subfield_whole_column_reads_for_test();
        let result = index.validate_subfield_column_checked::<Stop>("NOM.raw", || {
            calls.set(calls.get() + 1);
            if calls.get() >= 2 {
                Err(Stop::Checkpoint)
            } else {
                Ok(())
            }
        });
        assert_eq!(result, Err(Stop::Checkpoint));
        assert_eq!(
            take_subfield_whole_column_reads_for_test(),
            1,
            "only the first segment was materialised"
        );
    }

    /// A code outside the dictionary is an error of the projection, for a
    /// column held in memory and for a spilled one.
    #[test]
    fn subfield_projection_reports_a_code_outside_the_dictionary() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let healthy = BTreeMap::from([0, 1].map(|id| (id, format!("name{id}"))));

        let mapping = nom_multi_field_mapping();
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(None);
        index.set_postings_disk_enabled(false);
        for (doc_id, nom) in [(0_u32, "Name0"), (1, "Name1")] {
            index
                .add_documents_with_mapping_deferred([(doc_id, [("NOM", nom)])], &mapping)
                .expect("doc indexes");
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        let projection = index.subfield_projection("NOM.raw");
        assert_eq!(projection, Ok(Some(healthy.clone())));
        assert!(index.corrupt_subfield_code_for_test("NOM.raw", 0, 9_999));
        let projection = index.subfield_projection("NOM.raw");
        assert_eq!(projection, Err(column_error("NOM.raw")));

        let index = spilled_nom_segments(1);
        let projection = index.subfield_projection("NOM.raw");
        assert_eq!(projection, Ok(Some(healthy)));
        overwrite_first_nom_code(&index, 9_999);
        let projection = index.subfield_projection("NOM.raw");
        assert_eq!(projection, Err(column_error("NOM.raw")));
    }

    /// Overwrite the code of the first document in the column file.
    fn overwrite_first_nom_code(index: &DocumentIndex, code: u32) {
        use std::os::unix::fs::FileExt;
        let segment = &index.segments[0];
        let column = &segment.subfield_values["NOM.raw"];
        let disk = column.disk.expect("the column must be spilled");
        let store = segment.subfield_segment.as_ref().expect("column store");
        let path = store.test_path().expect("a file of its own");
        let opened = std::fs::File::options().write(true).open(path);
        let file = opened.expect("column file opens");
        file.write_all_at(&code.to_le_bytes(), disk.codes_base)
            .expect("corrupt code lands");
    }

    /// PR #32 round 3: the selective readers cross the streaming
    /// 8 192-id block and the 16 384-code block boundaries inside one
    /// large segment: sparse ids straddling the code-block boundary
    /// read per-code (no whole column, no whole dictionary), and a
    /// run of 9 004 ids refills the id block and reads the codes in
    /// capped blocks with at most one provably-bounded whole
    /// dictionary. Every value agrees with its document.
    #[test]
    fn selective_readers_cross_id_and_code_block_boundaries() {
        let mapping = nom_multi_field_mapping();
        const DOC_COUNT: u32 = 20_000;
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(None);
        index.set_merge_fanin_override(0);
        index.set_postings_disk_enabled(true);
        for doc_id in 0..DOC_COUNT {
            let nom = format!("Name{doc_id}");
            index
                .add_documents_with_mapping_deferred(
                    [(doc_id, [("NOM", nom.as_str()), ("BODY", "commun")])],
                    &mapping,
                )
                .expect("doc indexes");
        }
        index.materialize_terms_and_finalize_postings().unwrap();
        assert!(
            index.segments[0]
                .subfield_values
                .get("NOM.raw")
                .expect("NOM.raw column present")
                .disk
                .is_some(),
            "sanity: the high-cardinality column must be spilled"
        );
        let expected = |ids: &[u32]| -> Vec<Option<String>> {
            ids.iter().map(|&id| Some(format!("name{id}"))).collect()
        };

        // Sparse: five ids straddling the 16 384-code block boundary.
        let sparse = [0_u32, 8_192, 16_383, 16_384, 19_999];
        take_subfield_whole_column_reads_for_test();
        take_subfield_whole_dict_reads_for_test();
        assert_eq!(
            index.subfield_values_for_ids_selective("NOM.raw", &sparse),
            Ok(Some(expected(&sparse)))
        );
        assert_eq!(take_subfield_whole_column_reads_for_test(), 0);
        assert_eq!(take_subfield_whole_dict_reads_for_test(), 0);
        let mut multi: Vec<Option<String>> = Vec::new();
        let found = index
            .for_each_subfield_values_selective(&["NOM.raw"], &sparse, |_id, values| {
                multi.push(values[0].map(str::to_string));
            })
            .expect("selective multi-field reader succeeds");
        assert_eq!(found, vec![true]);
        assert_eq!(multi, expected(&sparse));

        // Crossing the 8 192-id streaming block: 9 000 consecutive ids
        // plus the code-block straddlers, streamed in one pass with
        // ONE reader for the segment.
        let mut many: Vec<u32> = (0..9_000).collect();
        many.extend([16_383, 16_384, 16_385, 19_999]);
        let mut streamed: Vec<(u32, String)> = Vec::new();
        take_subfield_whole_column_reads_for_test();
        take_subfield_whole_dict_reads_for_test();
        let found = index
            .for_each_subfield_value_streaming(
                "NOM.raw",
                |start, end| {
                    let lo = many.partition_point(|id| *id < start);
                    let hi = many.partition_point(|id| *id < end);
                    hi - lo
                },
                many.iter().copied(),
                |doc, value| streamed.push((doc, value.to_owned())),
            )
            .expect("streaming reader succeeds");
        assert!(found);
        let want: Vec<(u32, String)> = many.iter().map(|&id| (id, format!("name{id}"))).collect();
        assert_eq!(streamed, want);
        assert_eq!(take_subfield_whole_column_reads_for_test(), 0);
        // 20 000-entry dictionary <= 4 * 9 004 + 4 096: one bounded
        // whole-dictionary read for the whole pass, never one per block.
        assert_eq!(take_subfield_whole_dict_reads_for_test(), 1);
    }

    /// PR #32 round 3 corruption: a dictionary code outside the
    /// dictionary is a typed `SubfieldColumnReadError` on every
    /// selective reader (resident and spilled alike), never a missing
    /// value — while a genuine `ABSENT` entry still reads as missing.
    #[test]
    fn selective_readers_error_on_an_out_of_range_dictionary_code() {
        let _own_files = crate::spill::own_files::OwnFiles::new();
        let mapping = nom_multi_field_mapping();
        let build = |disk_enabled: bool| {
            let mut index = DocumentIndex::new();
            index.set_flush_budget_bytes_override(None);
            index.set_merge_fanin_override(0);
            index.set_postings_disk_enabled(disk_enabled);
            for doc_id in 0..3_u32 {
                let fields: Vec<(&str, &str)> = match doc_id {
                    0 => vec![("NOM", "Dupont"), ("BODY", "commun")],
                    1 => vec![("BODY", "commun")],
                    _ => vec![("NOM", "Durand"), ("BODY", "commun")],
                };
                index
                    .add_documents_with_mapping_deferred([(doc_id, fields)], &mapping)
                    .expect("doc indexes");
            }
            index.materialize_terms_and_finalize_postings().unwrap();
            index
        };

        // Resident column.
        let mut index = build(false);
        assert_eq!(
            index.subfield_values_for_ids_selective("NOM.raw", &[0, 1, 2]),
            Ok(Some(vec![
                Some("dupont".to_owned()),
                None,
                Some("durand".to_owned()),
            ]))
        );
        assert!(index.corrupt_subfield_code_for_test("NOM.raw", 0, 9_999));
        let error = index
            .subfield_values_for_ids_selective("NOM.raw", &[0])
            .expect_err("an out-of-range code must error, not read as missing");
        assert_eq!(error.field_path, "NOM.raw");
        // ABSENT stays distinct: the value-less document still reads None.
        assert_eq!(
            index.subfield_values_for_ids_selective("NOM.raw", &[1]),
            Ok(Some(vec![None]))
        );
        let streamed = index.for_each_subfield_value_streaming(
            "NOM.raw",
            |start, end| usize::from(end > start),
            [0_u32, 1, 2].into_iter(),
            |_doc, _value| {},
        );
        assert_eq!(
            streamed.expect_err("streaming reader must error on corruption"),
            error
        );
        let multi =
            index.for_each_subfield_values_selective(&["NOM.raw"], &[0, 1, 2], |_id, _values| {});
        assert_eq!(
            multi.expect_err("multi-field selective reader must error on corruption"),
            error
        );

        // Spilled column: overwrite doc 0's code in the segment file.
        let index = build(true);
        let (codes_base, path) = {
            let segment = &index.segments[0];
            let column = segment
                .subfield_values
                .get("NOM.raw")
                .expect("NOM.raw column present");
            let disk = column.disk.expect("sanity: column must be spilled");
            let path = segment
                .subfield_segment
                .as_ref()
                .and_then(|store| store.test_path())
                .expect("spilled segment backing path")
                .to_path_buf();
            (disk.codes_base, path)
        };
        {
            use std::io::{Seek, SeekFrom, Write as _};
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .open(&path)
                .expect("segment file opens");
            file.seek(SeekFrom::Start(codes_base))
                .expect("seek to doc 0's code");
            file.write_all(&9_999_u32.to_le_bytes())
                .expect("corrupt code lands");
        }
        let error = index
            .subfield_values_for_ids_selective("NOM.raw", &[0])
            .expect_err("a spilled out-of-range code must error, not read as missing");
        assert_eq!(error.field_path, "NOM.raw");
        assert_eq!(
            index.subfield_values_for_ids_selective("NOM.raw", &[1]),
            Ok(Some(vec![None])),
            "ABSENT stays distinct on the spilled column too"
        );
    }

    #[test]
    fn merge_filters_tombstoned_postings_and_recomputes_stats_ram_and_disk() {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "body",
            crate::mapping::FieldMapping::new(crate::mapping::FieldType::Text, None),
        );
        mapping.set_field_mapping(
            "tag",
            crate::mapping::FieldMapping::new(crate::mapping::FieldType::Keyword, None),
        );

        for disk_enabled in [false, true] {
            let mut index = DocumentIndex::new();
            index.set_postings_disk_enabled(disk_enabled);
            index.set_flush_budget_bytes_override(Some(1));
            index.set_merge_fanin_override(0);

            // Seal three separate segments (doc_ids 0, 1, 2).
            index
                .add_documents_with_mapping_deferred(
                    [(0u32, vec![("body", "deadonly alpha"), ("tag", "t0")])],
                    &mapping,
                )
                .unwrap();
            index.maybe_flush_by_budget().unwrap();
            index
                .add_documents_with_mapping_deferred(
                    [(1u32, vec![("body", "alpha beta gamma"), ("tag", "t1")])],
                    &mapping,
                )
                .unwrap();
            index.maybe_flush_by_budget().unwrap();
            index
                .add_documents_with_mapping_deferred(
                    [(2u32, vec![("body", "deadonly delta"), ("tag", "t2")])],
                    &mapping,
                )
                .unwrap();
            index.maybe_flush_by_budget().unwrap();
            assert!(index.segment_count() >= 3);

            // Pre-merge BM25 stats must still include dead docs (ES/Lucene rule).
            let pre_body = index.field_stats_aggregated("body").unwrap();
            let pre_tag = index.field_stats_aggregated("tag").unwrap();
            index.tombstone_docs(&[0, 2]);
            assert_eq!(index.live_doc_count(), 1);
            assert_eq!(index.live_docs(), vec![1]);
            assert_eq!(
                index.field_stats_aggregated("body").unwrap().doc_count,
                pre_body.doc_count
            );
            assert_eq!(
                index.field_stats_aggregated("body").unwrap().total_terms,
                pre_body.total_terms
            );
            assert_eq!(
                index.field_stats_aggregated("tag").unwrap().doc_count,
                pre_tag.doc_count
            );
            // Filtered readers hide dead docs immediately.
            assert!(index.term_doc_ids("body", "deadonly").is_empty());
            assert_eq!(index.term_doc_ids("body", "alpha"), vec![1]);

            // Trigger merge across the three sealed segments.
            index.set_merge_fanin_override(2);
            index.maybe_merge_after_seal().unwrap();
            assert!(
                index.pending_tombstones.is_empty(),
                "overlay bits must be cleared after merge (disk={disk_enabled})"
            );

            // Dead-only terms must be stripped from the merged dictionary.
            let merged_seg = &index.segments[0];
            assert!(merged_seg
                .terms
                .decode_from_segment("body", "deadonly")
                .is_none());
            assert!(merged_seg.terms.postings("body", "deadonly").is_none());
            assert!(merged_seg.terms.decode_from_segment("tag", "t0").is_none());
            assert!(merged_seg.terms.decode_from_segment("tag", "t2").is_none());

            // Post-merge stats must reflect surviving doc 1 only.
            let body_stats = index.field_stats_aggregated("body").unwrap();
            assert_eq!(body_stats.doc_count, 1, "disk={disk_enabled}");
            assert_eq!(body_stats.total_terms, 3, "disk={disk_enabled}");
            assert_eq!(body_stats.min_doc_len, 3, "disk={disk_enabled}");
            let tag_stats = index.field_stats_aggregated("tag").unwrap();
            assert_eq!(tag_stats.doc_count, 1, "disk={disk_enabled}");
            assert_eq!(tag_stats.total_terms, 1, "disk={disk_enabled}");
            assert_eq!(index.live_doc_count(), 1);
            assert_eq!(index.live_docs(), vec![1]);
            assert_eq!(index.term_doc_ids("body", "alpha"), vec![1]);
            assert_eq!(index.term_doc_ids("tag", "t1"), vec![1]);
        }
    }

    /// Postings completion: an empty keyword value carries a real posting,
    /// so a tombstone-filtered merge recomputing keyword stats from the
    /// surviving postings counts it exactly — the former merge-stats
    /// epsilon (stats counted a value no posting held) is gone.
    #[test]
    fn merge_counts_the_empty_keyword_value_from_its_posting() {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "kw",
            crate::mapping::FieldMapping::new(crate::mapping::FieldType::Keyword, None),
        );
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(false);
        index.set_flush_budget_bytes_override(Some(1));
        index.set_merge_fanin_override(0);

        index
            .add_documents_with_mapping_deferred([(0u32, vec![("kw", "")])], &mapping)
            .unwrap();
        index.maybe_flush_by_budget().unwrap();
        index
            .add_documents_with_mapping_deferred([(1u32, vec![("kw", "live")])], &mapping)
            .unwrap();
        index.maybe_flush_by_budget().unwrap();
        index
            .add_documents_with_mapping_deferred([(2u32, vec![("kw", "dead")])], &mapping)
            .unwrap();
        index.maybe_flush_by_budget().unwrap();

        // Pre-merge: all 3 docs counted (including empty keyword doc 0).
        let pre = index.field_stats_aggregated("kw").unwrap();
        assert_eq!(pre.doc_count, 3);
        assert_eq!(pre.total_terms, 3);

        index.tombstone_docs(&[2]);
        index.set_merge_fanin_override(2);
        index.maybe_merge_after_seal().unwrap();

        // Post-merge: doc 0's empty keyword has a posting like any other
        // value, so the postings-based recompute counts both live docs.
        let post = index.field_stats_aggregated("kw").unwrap();
        assert_eq!(post.doc_count, 2);
        assert_eq!(post.total_terms, 2);
        assert_eq!(index.term_doc_ids("kw", ""), vec![0]);
        assert_eq!(index.live_doc_count(), 2);
    }

    // --- T2b (distinct-values correctif, note section D): multi-field
    // corpus discriminating occurrence / surface-distinct /
    // normalized-distinct semantics on a `text` + `keyword .raw` pair,
    // with a top-level keyword sibling (`CODE_HISTORIQUE`) pinning field
    // isolation. Synthetic values only.

    /// Variant A (legacy harness mapping): `COMMUNE` text `analyzer: Norm`
    /// with a `raw` keyword sub-field `normalizer: Norm` (no settings: the
    /// legacy lowercase + asciifold chain on the whole value), plus the
    /// `CODE_HISTORIQUE` keyword sibling under the same normalizer.
    fn commune_t2b_mapping_a() -> IndexMapping {
        let mut subfields = BTreeMap::new();
        subfields.insert(
            "raw".to_owned(),
            FieldMapping::new(FieldType::Keyword, None).with_normalizer(Some(AnalyzerName::Norm)),
        );
        let commune =
            FieldMapping::new(FieldType::Text, Some(AnalyzerName::Norm)).with_subfields(subfields);
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("COMMUNE", commune);
        mapping.set_field_mapping(
            "CODE_HISTORIQUE",
            FieldMapping::new(FieldType::Keyword, None).with_normalizer(Some(AnalyzerName::Norm)),
        );
        mapping
    }

    /// Variant B (custom settings, reduced from the real matchID `norm`
    /// definitions): the `alphanum` char_filter turns punctuation into a
    /// space before tokenization, so `"SAINT-EXEMPLE"` and `"SAINT EXEMPLE"`
    /// collide as one keyword term — the A/B discriminant.
    fn commune_t2b_mapping_b() -> IndexMapping {
        let properties = serde_json::json!({
            "COMMUNE": {
                "type": "text",
                "analyzer": "norm",
                "fields": {"raw": {"type": "keyword", "normalizer": "norm"}}
            },
            "CODE_HISTORIQUE": {"type": "keyword", "normalizer": "norm"}
        });
        let mut mapping =
            IndexMapping::from_properties_value(&properties).expect("t2b properties parse");
        let settings = serde_json::json!({
            "analysis": {
                "analyzer": {
                    "norm": {
                        "tokenizer": "standard",
                        "char_filter": ["alphanum"],
                        "filter": ["asciifolding", "lowercase"]
                    }
                },
                "normalizer": {
                    "norm": {
                        "type": "custom",
                        "char_filter": ["alphanum"],
                        "filter": ["asciifolding", "lowercase"]
                    }
                },
                "char_filter": {
                    "alphanum": {
                        "type": "pattern_replace",
                        "pattern": "[^\\p{L}\\d]",
                        "replacement": " "
                    }
                }
            }
        });
        mapping.set_analysis(
            IndexMapping::from_index_settings_value(&settings).expect("t2b analysis compiles"),
        );
        mapping
    }

    /// T2b corpus (note section D.2): d1 collides in A and B (case+accent),
    /// d2 collides in B only (punctuation to space), d3 is a literal
    /// duplicate, d5 is the empty value, d4/d8 carry only the sibling field.
    fn commune_t2b_corpus() -> Vec<(u32, Vec<(&'static str, &'static str)>)> {
        vec![
            (0, vec![("COMMUNE", "Nordville")]),
            (
                1,
                vec![("COMMUNE", "Évreux-Exemple"), ("COMMUNE", "Evreux-Exemple")],
            ),
            (
                2,
                vec![("COMMUNE", "SAINT-EXEMPLE"), ("COMMUNE", "SAINT EXEMPLE")],
            ),
            (
                3,
                vec![("COMMUNE", "Lille-Exemple"), ("COMMUNE", "Lille-Exemple")],
            ),
            (4, vec![("CODE_HISTORIQUE", "75000")]),
            (5, vec![("COMMUNE", "")]),
            (
                6,
                vec![("COMMUNE", "Lille-Exemple"), ("COMMUNE", "Roisel-Exemple")],
            ),
            (
                7,
                vec![
                    ("COMMUNE", "Arras-Exemple"),
                    ("CODE_HISTORIQUE", "62000"),
                    ("CODE_HISTORIQUE", "62100"),
                ],
            ),
            (8, vec![("CODE_HISTORIQUE", "13000")]),
        ]
    }

    #[test]
    fn t2b_mono_segment_distinct_norm_semantics() {
        // (variant label, mapping, `COMMUNE.raw` total_terms, d1 raw term)
        let variants: [(&str, IndexMapping, u64, &str); 2] = [
            ("A legacy", commune_t2b_mapping_a(), 9, "evreux-exemple"),
            ("B custom", commune_t2b_mapping_b(), 8, "evreux exemple"),
        ];
        for (label, mapping, raw_total_terms, evreux_term) in variants {
            let mut index = DocumentIndex::new();
            index.set_postings_disk_enabled(false);
            index.set_flush_budget_bytes_override(None);
            index.set_merge_fanin_override(0);
            index
                .add_documents_with_mapping(commune_t2b_corpus(), &mapping)
                .expect("t2b corpus indexes");

            let counts = |field: &str| {
                index
                    .field_stats_aggregated(field)
                    .map(|s| (s.doc_count, s.total_terms))
            };
            // H-norm: distinct normalized forms per document (d5 `""` incl.).
            assert_eq!(
                counts("COMMUNE.raw"),
                Some((7, raw_total_terms)),
                "{label} COMMUNE.raw"
            );
            // Parent `text` (norms): occurrence semantics untouched —
            // the standard tokenizer breaks hyphens, so each hyphenated
            // value emits 2 tokens: d0:1 + d1:2+2 + d2:2+2 + d3:2+2 +
            // d6:2+2 + d7:2 = 19 over 6 docs (d5 tokenless).
            assert_eq!(counts("COMMUNE"), Some((6, 19)), "{label} COMMUNE parent");
            // Sibling isolation: no leak between fields either way.
            // CODE_HISTORIQUE is carried by d4 (1 value), d7 (2 values)
            // and d8 (1 value): doc_count = 3, total_terms = 4.
            assert_eq!(
                counts("CODE_HISTORIQUE"),
                Some((3, 4)),
                "{label} CODE_HISTORIQUE"
            );
            // Postings unchanged by C.1: the collided d1 term keeps its
            // occurrence frequency (2) under a single posting (df 1).
            let postings = index
                .postings("COMMUNE.raw", evreux_term)
                .expect("d1 collided term postings present");
            let postings: Vec<_> = postings.into_iter().collect();
            assert_eq!(postings.len(), 1, "{label} d1 df");
            assert_eq!(postings[0].doc_id, 1, "{label} d1 posting doc");
            assert_eq!(postings[0].freq, 2, "{label} d1 posting freq");
        }
    }

    #[test]
    fn t2b_flush_invariance_and_filtered_merge() {
        // (variant label, mapping, flush `COMMUNE.raw` total_terms,
        // post-filtered-merge total_terms)
        let variants: [(&str, IndexMapping, u64, u64); 2] = [
            ("A legacy", commune_t2b_mapping_a(), 9, 7),
            ("B custom", commune_t2b_mapping_b(), 8, 6),
        ];
        for (label, mapping, raw_total_terms, filtered_total_terms) in variants {
            let mut index = DocumentIndex::new();
            index.set_postings_disk_enabled(false);
            index.set_flush_budget_bytes_override(Some(1));
            index.set_merge_fanin_override(0);
            for (doc_id, fields) in commune_t2b_corpus() {
                index
                    .add_documents_with_mapping_deferred([(doc_id, fields)], &mapping)
                    .expect("t2b deferred add");
                index.maybe_flush_by_budget().expect("t2b flush");
            }
            assert!(
                index.segment_count() >= 8,
                "{label}: budget=1 must seal many segments, got {}",
                index.segment_count()
            );
            let counts = |index: &DocumentIndex, field: &str| {
                index
                    .field_stats_aggregated(field)
                    .map(|s| (s.doc_count, s.total_terms))
            };
            assert_eq!(
                counts(&index, "COMMUNE.raw"),
                Some((7, raw_total_terms)),
                "{label} flush invariance"
            );

            // Filtered merge after tombstoning d6: `total_terms` is Σdf of
            // the survivors (C.2) — d0:1 + d1:1 + d2:2(A)/1(B) + d3:1 +
            // d5 `"":1` + d7:1 — while `doc_count` recounts the 6 surviving
            // posting carriers (d5 included via its `""` posting, cf.
            // `merge_counts_the_empty_keyword_value_from_its_posting`).
            // Without C.2 this would read Σfreq = 9 in both variants.
            index.tombstone_docs(&[6]);
            index.set_merge_fanin_override(2);
            index.maybe_merge_after_seal().expect("filtered merge");
            assert!(
                index.pending_tombstones.is_empty(),
                "{label}: overlay bits must clear after the filtered merge"
            );
            assert_eq!(
                counts(&index, "COMMUNE.raw"),
                Some((6, filtered_total_terms)),
                "{label} filtered merge"
            );
        }
    }

    #[test]
    fn t2b_large_leg_variant_b_distinct_counts() {
        // Note section D.5: 10,000 present docs in variant B — 8,100
        // single-valued, 1,600 two distinct normalized forms, 300
        // surface-distinct collision pairs (d1 shape). H-norm (correctif):
        // 11,600; H-occ and H-surf would both give 11,900 here.
        let mapping = commune_t2b_mapping_b();
        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(false);
        index.set_flush_budget_bytes_override(None);
        index.set_merge_fanin_override(0);

        let mut docs: Vec<(u32, Vec<(&str, &str)>)> = Vec::with_capacity(10_000);
        let mut doc_id = 0u32;
        for _ in 0..8_100 {
            docs.push((doc_id, vec![("COMMUNE", "Nordville")]));
            doc_id += 1;
        }
        for _ in 0..1_600 {
            docs.push((
                doc_id,
                vec![("COMMUNE", "Lille-Exemple"), ("COMMUNE", "Roisel-Exemple")],
            ));
            doc_id += 1;
        }
        for _ in 0..300 {
            docs.push((
                doc_id,
                vec![("COMMUNE", "Évreux-Exemple"), ("COMMUNE", "Evreux-Exemple")],
            ));
            doc_id += 1;
        }
        index
            .add_documents_with_mapping(docs, &mapping)
            .expect("t2b large leg corpus indexes");

        let stats = index
            .field_stats_aggregated("COMMUNE.raw")
            .expect("COMMUNE.raw stats recorded");
        assert_eq!(stats.doc_count, 10_000);
        assert_eq!(stats.total_terms, 11_600);
        assert_eq!(stats.avg_doc_len(), Some(11_600.0 / 10_000.0));
    }

    /// Lot B review P2-1: `tombstone_docs` must be idempotent across the
    /// private transition. Tombstone once via the pending overlay (segment
    /// not active-private), then again after the segment becomes
    /// active-private — the direct `remove` must clear the pending bit so
    /// `live_doc_count` does not undercount by 1 until fold/merge.
    #[test]
    fn tombstone_docs_is_idempotent_across_the_private_transition() {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "body",
            crate::mapping::FieldMapping::new(crate::mapping::FieldType::Text, None),
        );

        let mut index = DocumentIndex::new();
        index.set_postings_disk_enabled(false);
        index
            .add_documents_with_mapping_deferred(
                [
                    (0u32, vec![("body", "alpha")]),
                    (1u32, vec![("body", "beta")]),
                ],
                &mapping,
            )
            .unwrap();
        assert_eq!(index.live_doc_count(), 2);

        // Simulate the segment being shared (e.g. pinned by a scroll) so the
        // first tombstone goes through the pending overlay instead of the
        // direct active-private path.
        let shared = Arc::clone(&index.segments[0]);
        index.tombstone_docs(&[0]);
        assert!(
            index.has_pending_tombstones(),
            "first tombstone on a shared segment must use the pending overlay"
        );
        assert_eq!(index.live_doc_count(), 1);

        // Release the share: the segment is now active-private. Tombstoning
        // the same id again must clear the pending bit (the direct remove
        // handles it) instead of leaving it set.
        drop(shared);
        index.tombstone_docs(&[0]);
        assert_eq!(
            index.live_doc_count(),
            1,
            "re-tombstoning must not double-count the dead id"
        );
        assert!(
            !index.has_pending_tombstones(),
            "direct path must clear the pending bit for the same id"
        );

        // Triple-tombstone for good measure: still a no-op.
        index.tombstone_docs(&[0]);
        assert_eq!(index.live_doc_count(), 1);
        assert!(!index.has_pending_tombstones());

        // Doc 1 is untouched.
        index.tombstone_docs(&[1]);
        assert_eq!(index.live_doc_count(), 0);
    }

    #[test]
    fn analyze_document_and_merge_preanalyzed_match_and_guard_errors() {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping(
            "title",
            FieldMapping::new(FieldType::Text, Some(AnalyzerName::Standard)),
        );
        mapping.set_field_mapping("tag", FieldMapping::new(FieldType::Keyword, None));

        // Empty field name rejected before analysis touches any index.
        let empty = vec![("  ".to_owned(), "oops".to_owned())];
        assert!(matches!(
            analyze_document(&empty, &mapping),
            Err(DocumentIndexError::EmptyFieldName)
        ));

        let fields = vec![
            ("title".to_owned(), "Hello Rust World".to_owned()),
            ("tag".to_owned(), "alpha".to_owned()),
        ];
        let analyzed = analyze_document(&fields, &mapping).expect("valid document");

        let mut index = DocumentIndex::new();
        index
            .merge_preanalyzed(0, analyzed.clone())
            .expect("first merge succeeds");
        assert!(index.terms_dirty());
        index.materialize_terms();
        assert_eq!(index.live_doc_count(), 1);
        assert_eq!(index.term_doc_ids("title", "rust"), vec![0]);
        assert_eq!(index.term_doc_ids("tag", "alpha"), vec![0]);

        // Duplicate doc_id rejected without mutating index state.
        assert!(matches!(
            index.merge_preanalyzed(0, analyzed),
            Err(DocumentIndexError::DuplicateDocId { doc_id: 0 })
        ));
        assert_eq!(index.live_doc_count(), 1);
        assert_eq!(index.term_doc_ids("title", "rust"), vec![0]);
    }

    /// Postings completion synthesis: only a `keyword` value with no
    /// analyzed token synthesizes the empty term — a `text` sub-field
    /// with the same empty value synthesizes nothing, and no `""` ever
    /// rides in the tokenization postings.
    #[test]
    fn analyze_document_synthesizes_empty_term_only_for_keyword_values() {
        let mapping = IndexMapping::from_properties_value(&serde_json::json!({
            "CODE": { "type": "keyword" },
            "CITY": { "type": "text", "fields": { "raw": { "type": "keyword" } } },
            "NOTE": { "type": "text", "fields": { "raw": { "type": "text" } } }
        }))
        .expect("mapping parses");

        let fields = vec![
            ("CODE".to_owned(), String::new()),
            ("CITY".to_owned(), String::new()),
            ("NOTE".to_owned(), String::new()),
        ];
        let analyzed = analyze_document(&fields, &mapping).expect("valid document");
        assert_eq!(analyzed.empty_keyword_values, vec!["CODE", "CITY.raw"]);
        assert!(
            analyzed
                .postings
                .iter()
                .all(|(_, term, _)| !term.is_empty()),
            "no empty term comes from tokenization: {:?}",
            analyzed.postings
        );
        assert_eq!(
            analyzed.subfield_values,
            vec![("CITY.raw".to_owned(), String::new())]
        );

        let fields = vec![
            ("CODE".to_owned(), "75056".to_owned()),
            ("CITY".to_owned(), "Paris".to_owned()),
        ];
        let analyzed = analyze_document(&fields, &mapping).expect("valid document");
        assert!(analyzed.empty_keyword_values.is_empty());
    }
}

#[cfg(test)]
mod subfield_aggregation_tests {
    use super::*;
    use serde_json::json;

    fn city_mapping(subfield: serde_json::Value) -> IndexMapping {
        IndexMapping::from_properties_value(&json!({
            "city": {"type": "text", "fields": {"raw": subfield}}
        }))
        .unwrap()
    }

    #[test]
    fn subfield_certification_checks_values_coverage_and_norms() {
        let mapping = city_mapping(json!({"type": "keyword"}));
        for (values, expected) in [
            (&["A"][..], true),
            (&["A", "B"][..], false),
            // C.1 distinct-term counting: ["A", "A"] is one distinct
            // term for one document, hence single-valued (former
            // occurrence semantics expected false here).
            (&["A", "A"][..], true),
            (&["", "A"][..], false),
            (&["--"][..], false), // No parent statistics.
        ] {
            let mut index = DocumentIndex::new();
            index
                .add_documents_with_mapping(
                    [(0, values.iter().map(|&value| ("city", value)))],
                    &mapping,
                )
                .unwrap();
            assert_eq!(
                index.subfield_is_single_valued("city", "city.raw"),
                expected,
                "{values:?}"
            );
        }

        let mut index = DocumentIndex::new();
        index
            .add_documents_with_mapping([(0, [("city", "A")])], &mapping)
            .unwrap();
        assert!(index.subfield_is_single_valued("city", "city.raw"));
        let stats = index.segment_mut().field_stats.remove("city.raw").unwrap();
        assert!(index.has_subfield_values("city.raw"));
        assert!(!index.subfield_is_single_valued("city", "city.raw"));
        index
            .segment_mut()
            .field_stats
            .insert("city.raw".into(), stats);
        index.segment_mut().field_stats.remove("city").unwrap();
        assert!(!index.subfield_is_single_valued("city", "city.raw"));
        index
            .segment_mut()
            .field_stats
            .insert("city.raw".into(), FieldLengthStats::default());
        index
            .segment_mut()
            .field_stats
            .insert("city".into(), FieldLengthStats::default());
        assert!(!index.subfield_is_single_valued("city", "city.raw"));

        let norms = city_mapping(json!({"type": "keyword", "norms": true}));
        let mut index = DocumentIndex::new();
        index
            .add_documents_with_mapping([(0, [("city", "A")])], &norms)
            .unwrap();
        assert!(!index.segment().field_stats["city.raw"]
            .doc_len_dense()
            .is_empty());
        assert!(!index.subfield_is_single_valued("city", "city.raw"));
    }

    #[test]
    fn subfield_certification_tracks_active_growth_and_a_purged_merge() {
        let mapping = city_mapping(json!({"type": "keyword"}));
        let mut index = DocumentIndex::new();
        index.set_flush_budget_bytes_override(Some(1));
        index.set_merge_fanin_override(0);
        index.set_merge_max_docs_override(None);
        index
            .add_documents_with_mapping_deferred([(0, [("city", "A")])], &mapping)
            .unwrap();
        index.maybe_flush_by_budget().unwrap();
        index
            .add_documents_with_mapping_deferred([(1, [("city", "B")])], &mapping)
            .unwrap();
        assert!(index.subfield_is_single_valued("city", "city.raw"));
        index
            .add_documents_with_mapping_deferred([(2, [("city", "A"), ("city", "C")])], &mapping)
            .unwrap();
        assert!(!index.subfield_is_single_valued("city", "city.raw"));
        index.maybe_flush_by_budget().unwrap();

        // First purge a scalar document: the surviving multivalued
        // document still prevents certification.
        index.tombstone_docs(&[0]);
        index.merge_segments_run(0, 2).unwrap();
        assert_eq!(index.live_docs(), [1, 2]);
        assert!(!index.subfield_is_single_valued("city", "city.raw"));

        // Now drop the multivalued document and keep two scalar documents
        // in the purged merge.
        index
            .add_documents_with_mapping_deferred([(3, [("city", "D")])], &mapping)
            .unwrap();
        index.maybe_flush_by_budget().unwrap();
        index.tombstone_docs(&[2]);
        index.merge_segments_run(0, 2).unwrap();
        assert_eq!(index.live_docs(), [1, 3]);
        assert!(index.subfield_is_single_valued("city", "city.raw"));
    }

    #[test]
    fn stored_subfield_value_matches_writer_projection_and_literal_oracle() {
        for (sub, analysis, value, expected) in [
            (json!({"type": "keyword"}), json!({}), "AB", Some("AB")),
            (json!({"type": "keyword"}), json!({}), "", Some("")),
            (
                json!({"type": "keyword", "ignore_above": 5}),
                json!({}),
                "ABCDEF",
                None,
            ),
            (
                json!({"type": "keyword", "ignore_above": 5}),
                json!({}),
                "ABCDE",
                Some("ABCDE"),
            ),
            (
                json!({"type": "keyword", "normalizer": "lower"}),
                json!({"normalizer": {"lower": {"filter": ["lowercase"]}}}),
                "AB",
                Some("ab"),
            ),
            (
                json!({"type": "keyword", "normalizer": "trimmed"}),
                json!({"normalizer": {"trimmed": {"filter": ["trim"]}}}),
                "  ",
                Some(""),
            ),
            (
                json!({"type": "keyword", "normalizer": "folded"}),
                json!({
                    "filter": {"keep": {"type": "asciifolding", "preserve_original": true}},
                    "normalizer": {"folded": {"filter": ["keep"]}}
                }),
                "é",
                Some("e"),
            ),
            (json!({"type": "integer"}), json!({}), "42", Some("42")),
        ] {
            let mut mapping = city_mapping(sub);
            mapping.set_analysis(AnalysisSettings::from_analysis_value(&analysis).unwrap());
            let (_, subfield) = mapping.doc_values_subfield("city.raw").unwrap();
            let projection = stored_subfield_value(subfield, value, mapping.analysis());
            assert_eq!(projection.as_deref(), expected, "{value:?}");
            let analyzed = analyze_document(&[("city".into(), value.into())], &mapping).unwrap();
            let writer_projection: Vec<_> = analyzed
                .subfield_values
                .iter()
                .map(|(path, projected)| (path.as_str(), projected.as_str()))
                .collect();
            assert_eq!(
                writer_projection,
                expected
                    .map(|key| ("city.raw", key))
                    .into_iter()
                    .collect::<Vec<_>>(),
                "{value:?}"
            );
        }
    }
}
