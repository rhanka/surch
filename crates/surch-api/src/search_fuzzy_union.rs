//! CPU lot 6b — adaptive reduction of a fuzzy clause's expansions to a doc set.
//!
//! A fuzzy clause expands each of its tokens into up to `max_expansions`
//! dictionary terms. The EXPANSIONS are not this module's business: they are
//! computed exactly as before (`InMemoryIndex::fuzzy_expansions`, Lucene's
//! top-terms selection, `max_expansions`, prefix and transpositions). What
//! changes here is only how their postings become one doc set.
//!
//! The frozen reduction concatenated every expansion's postings, sorted the
//! concatenation and de-duplicated it, per token. On the measured
//! `fuzziness+rawsort` shape (227 expansions, 6.8 M postings, heavily
//! overlapping terms) that pass cost ~26 ms of sorting and ~17 ms of merging
//! for a result far smaller than the concatenation. Three regimes replace it,
//! chosen from the summed df of a token's expansions, the size of `within`
//! and the addressable range `[0, max_doc)` (`next_doc_id`: every slot a
//! posting can name, holes and deleted documents included):
//!
//! | Situation | Regime | Work |
//! | --- | --- | --- |
//! | small `within`, frequent expansions | [`UnionRegime::SelectiveProbe`] | the existing probes: walk `within`, seek the postings (`probe_term_doc_ids`), never decode the union |
//! | low summed df | [`UnionRegime::SortedMerge`] | ordered merge of the ascending blocks with on-line dedup — no concatenation, no sort |
//! | summed df at `max_doc / 32` or above | [`UnionRegime::DenseBitmap`] | one [`DocBitSet`] over `max_doc`, OR-ed block by block through the verified visitor, enumerated with `trailing_zeros` |
//!
//! A clause with several tokens folds them one after the other — OR between
//! the tokens of a `should`, AND under `and` — and the accumulation keeps the
//! shape the regime gave it: two dense tokens are combined word by word
//! instead of merging two id vectors, while a small `within` next to frequent
//! expansions stays on the probes.
//!
//! # Memory
//!
//! The dense regime materialises `max_doc / 8` bytes per accumulation bitmap —
//! 3.45 MiB at 28.9 M documents. A clause accumulates in ONE bitmap and
//! combines it with at most ONE other (the next token's), so a dense search
//! holds 2 bitmaps ≈ 6.89 MiB at the top of the addressable range, plus the
//! id vector of the result. No buffer is proportional to the summed df, and a
//! dense token is enumerated only once, after the last token of the clause has
//! been folded in — never bitmap to ids to bitmap.
//!
//! # Exactness
//!
//! Every regime returns the ascending, duplicate-free set the frozen
//! reduction returned: unions are ORs, conjunctions are ANDs (one token's
//! expansions are already collapsed, so a token can never satisfy several
//! tokens of its clause), `within` restricts the same membership question
//! (per block, on the bitmap's members, or by filtering the sparse side
//! against the bitmap), and a failed checked read aborts the whole clause —
//! never a prefix of it. The regime is a cost decision; it never changes the
//! candidate set observably, and
//! `documents_for_fuzzy_prepared_main_checked` keeps the frozen reduction
//! available so the parity tests drive both over the same expansions.

use surch_index::document_index::DocumentIndex;
use surch_index::postings::PostingsReadError;

use super::{sorted_intersection, sorted_union, DocBitSet, FuzzyTokenExpansion, GALLOP_RATIO};
use crate::search_phases::{
    add_fuzzy_terms, id_vector_bytes, record_temp_bytes, FuzzyStep, FuzzyStepTimer,
};

/// Divisor of the addressable doc range above which a token's expansions take
/// the dense bitmap: `max_doc / 32` summed postings, ~900 k at 28.9 M
/// documents. Below it the ordered merge stays cheaper than filling and
/// walking a 3.45 MiB bitmap.
///
/// The threshold is a calibration point, not a semantic one: both sides
/// return the same set, and the tests force each regime on the same
/// expansions.
pub(crate) const DENSE_UNION_DIVISOR: u64 = 32;

/// Largest `within` that still justifies the selective probes. Above it the
/// candidates are numerous enough that walking them costs what decoding the
/// postings costs, and the dense or merged regimes win.
const SELECTIVE_PROBE_WITHIN_MAX: usize = 1 << 16;

/// Default dense threshold for an addressable range of `max_doc` slots
/// (`next_doc_id`, holes included).
pub(crate) const fn dense_union_threshold(max_doc: u32) -> u64 {
    let threshold = (max_doc as u64) / DENSE_UNION_DIVISOR;
    if threshold == 0 {
        1
    } else {
        threshold
    }
}

/// How one token's expansions are reduced to its doc set.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnionRegime {
    /// Small `within` next to expansions that dwarf it: the existing
    /// selective probes (each term read restricted to the candidates).
    SelectiveProbe,
    /// Low summed df: ordered merge of the ascending blocks, dedup on line.
    SortedMerge,
    /// Large summed df: a dense bitmap fed by the verified block visitor.
    DenseBitmap,
}

/// The per-regime counters the tests read back
/// ([`take_union_regimes_for_test`]).
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct UnionRegimeCounts {
    pub(crate) selective_probe: u64,
    pub(crate) sorted_merge: u64,
    pub(crate) dense_bitmap: u64,
    /// Combinations of two dense token sets done word by word (CPU lot 6b.2).
    pub(crate) dense_combinations: u64,
}

#[cfg(test)]
mod regimes_for_test {
    use std::cell::Cell;

    use super::{UnionRegime, UnionRegimeCounts};

    #[derive(Clone, Copy, Default)]
    struct Counts {
        selective_probe: u64,
        sorted_merge: u64,
        dense_bitmap: u64,
        dense_combinations: u64,
    }

    const ZERO: Counts = Counts {
        selective_probe: 0,
        sorted_merge: 0,
        dense_bitmap: 0,
        dense_combinations: 0,
    };

    thread_local! {
        static COUNTS: Cell<Counts> = const { Cell::new(ZERO) };
    }

    /// Count one regime choice on the current thread.
    pub(super) fn record(regime: UnionRegime) {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            match regime {
                UnionRegime::SelectiveProbe => {
                    current.selective_probe = current.selective_probe.saturating_add(1);
                }
                UnionRegime::SortedMerge => {
                    current.sorted_merge = current.sorted_merge.saturating_add(1);
                }
                UnionRegime::DenseBitmap => {
                    current.dense_bitmap = current.dense_bitmap.saturating_add(1);
                }
            }
            counts.set(current);
        });
    }

    /// Count one word-wise combination of two dense token sets.
    pub(super) fn record_combination() {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            current.dense_combinations = current.dense_combinations.saturating_add(1);
            counts.set(current);
        });
    }

    /// The regimes taken on this thread since the last call, and reset.
    pub(crate) fn take() -> UnionRegimeCounts {
        let counts = COUNTS.with(|counts| counts.replace(Counts::default()));
        UnionRegimeCounts {
            selective_probe: counts.selective_probe,
            sorted_merge: counts.sorted_merge,
            dense_bitmap: counts.dense_bitmap,
            dense_combinations: counts.dense_combinations,
        }
    }
}

#[cfg(test)]
pub(crate) use regimes_for_test::take as take_union_regimes_for_test;

/// What one clause's reduction reads from: the index, the field, the
/// addressable range and the resolved dense threshold.
pub(crate) struct UnionContext<'a> {
    pub(crate) index: &'a DocumentIndex,
    pub(crate) field: &'a str,
    /// `next_doc_id` of the index.
    pub(crate) max_doc: u32,
    pub(crate) dense_threshold: u64,
}

/// Reduce a clause's expansions to its doc set: per token the union of its
/// expansions, then the tokens combined with OR, or AND when
/// `require_all_terms`.
///
/// `read_term` is the restricted reader of the caller (the production one
/// probes and intersects `within`). It is consumed only by the
/// [`UnionRegime::SelectiveProbe`] regime; the other two read the postings
/// block by block through [`DocumentIndex::visit_term_doc_ids_checked`].
pub(crate) fn reduce_expansions(
    context: &UnionContext<'_>,
    expansions: &[FuzzyTokenExpansion],
    require_all_terms: bool,
    within: Option<&[u32]>,
    read_term: &mut dyn FnMut(&str) -> Result<Vec<u32>, PostingsReadError>,
) -> Result<Vec<u32>, PostingsReadError> {
    if expansions.is_empty() {
        return Ok(Vec::new());
    }
    let mut matches: Option<TokenSet> = None;
    for expansion in expansions {
        let token = token_set(context, expansion, within, read_term)?;
        matches = Some(match matches {
            None => token,
            // Lot 0b: the four costs of a fuzzy expansion stay separated —
            // each token's own union/dedup in `token_set`, the tokens'
            // combination here, each on its own series and never summed into
            // a parent.
            Some(previous) => combine(previous, token, require_all_terms),
        });
        if require_all_terms && matches.as_ref().is_some_and(TokenSet::is_empty) {
            break;
        }
    }
    Ok(matches
        .unwrap_or(TokenSet::Sparse(Vec::new()))
        .into_ids(within))
}

/// One token's doc set after the union of its expansions (CPU lot 6b.2).
///
/// The dense regime stays a bitmap from one token to the next: combining two
/// token sets is then a word-wise pass over `max_doc / 64` words instead of a
/// merge of two id vectors, and the bitmaps are enumerated once, at the end of
/// the clause. A bitmap cannot hold one doc twice, so the dense side never
/// needs the de-duplication the other two regimes merge away.
enum TokenSet {
    /// Ascending, duplicate-free ids — always already inside `within` (the
    /// merge regime retains the candidates block by block, the probe regime
    /// reads every term restricted to them).
    Sparse(Vec<u32>),
    /// Members over `[0, max_doc)`, not yet enumerated nor restricted.
    Dense(DocBitSet),
}

impl TokenSet {
    fn is_empty(&self) -> bool {
        match self {
            Self::Sparse(ids) => ids.is_empty(),
            Self::Dense(set) => set.count() == 0,
        }
    }

    /// The ascending, duplicate-free ids of the set, restricted to `within` —
    /// the same list whichever regime built the set.
    fn into_ids(self, within: Option<&[u32]>) -> Vec<u32> {
        match self {
            Self::Sparse(ids) => ids,
            Self::Dense(set) => {
                // `surch_dbg_fuzzy_dedup_us` measures the ascending walk that
                // materialises the unique ids: a bitmap holds none twice, so
                // the de-duplication itself is free.
                let _dedup = FuzzyStepTimer::start(FuzzyStep::Dedup);
                let ids = match within {
                    Some(within) => set.restricted_members(within),
                    None => {
                        let mut ids = Vec::with_capacity(set.count() as usize);
                        ids.extend(set.iter());
                        ids
                    }
                };
                record_temp_bytes(id_vector_bytes(ids.capacity() as u64));
                ids
            }
        }
    }
}

/// Fold one token's set into the clause's accumulation, per operator.
///
/// Both sides are consumed, so at most two bitmaps are alive at any point:
/// the accumulation and the token being folded in.
fn combine(accumulated: TokenSet, next: TokenSet, require_all_terms: bool) -> TokenSet {
    if require_all_terms {
        let _intersect = FuzzyStepTimer::start(FuzzyStep::TokensIntersect);
        intersection(accumulated, next)
    } else {
        let _union = FuzzyStepTimer::start(FuzzyStep::TokensUnion);
        union(accumulated, next)
    }
}

/// `accumulated ∪ next`.
fn union(accumulated: TokenSet, next: TokenSet) -> TokenSet {
    match (accumulated, next) {
        (TokenSet::Sparse(previous), TokenSet::Sparse(next)) => {
            TokenSet::Sparse(sorted_union(&previous, &next))
        }
        (TokenSet::Dense(mut accumulated), TokenSet::Dense(next)) => {
            #[cfg(test)]
            regimes_for_test::record_combination();
            accumulated.union_with(&next);
            TokenSet::Dense(accumulated)
        }
        // A dense accumulation absorbs an id vector for one forward pass.
        (TokenSet::Dense(mut accumulated), TokenSet::Sparse(next)) => {
            accumulated.insert_block(&next);
            TokenSet::Dense(accumulated)
        }
        (TokenSet::Sparse(previous), TokenSet::Dense(mut next)) => {
            next.insert_block(&previous);
            TokenSet::Dense(next)
        }
    }
}

/// `accumulated ∩ next`.
fn intersection(accumulated: TokenSet, next: TokenSet) -> TokenSet {
    match (accumulated, next) {
        (TokenSet::Sparse(previous), TokenSet::Sparse(next)) => {
            TokenSet::Sparse(sorted_intersection(&previous, &next))
        }
        (TokenSet::Dense(mut accumulated), TokenSet::Dense(next)) => {
            #[cfg(test)]
            regimes_for_test::record_combination();
            accumulated.intersect_with(&next);
            TokenSet::Dense(accumulated)
        }
        // Filtering the sparse side by the bitmap keeps the `within` invariant
        // of the sparse shape, and stops the clause as early as the dense side
        // does once nothing survives.
        (TokenSet::Sparse(previous), TokenSet::Dense(next)) => TokenSet::Sparse(
            previous
                .into_iter()
                .filter(|&doc| next.contains(doc))
                .collect(),
        ),
        (TokenSet::Dense(accumulated), TokenSet::Sparse(next)) => TokenSet::Sparse(
            next.into_iter()
                .filter(|&doc| accumulated.contains(doc))
                .collect(),
        ),
    }
}

/// The doc set of ONE token: the union of the postings of its expanded terms.
fn token_set(
    context: &UnionContext<'_>,
    expansion: &FuzzyTokenExpansion,
    within: Option<&[u32]>,
    read_term: &mut dyn FnMut(&str) -> Result<Vec<u32>, PostingsReadError>,
) -> Result<TokenSet, PostingsReadError> {
    let summed_df = summed_doc_freq(context, expansion)?;
    let regime = choose_regime(context, within, summed_df);
    #[cfg(test)]
    regimes_for_test::record(regime);
    let set = match regime {
        UnionRegime::DenseBitmap => TokenSet::Dense(dense_token_bitmap(context, expansion)?),
        UnionRegime::SelectiveProbe => {
            TokenSet::Sparse(probed_token_doc_ids(expansion, read_term)?)
        }
        UnionRegime::SortedMerge => {
            TokenSet::Sparse(merged_token_doc_ids(context, expansion, within)?)
        }
    };
    add_fuzzy_terms(expansion.terms.len() as u64);
    Ok(set)
}

/// Summed df of a token's expansions — a dictionary statistic, never a
/// postings decode.
fn summed_doc_freq(
    context: &UnionContext<'_>,
    expansion: &FuzzyTokenExpansion,
) -> Result<u64, PostingsReadError> {
    let mut total = 0u64;
    for scored in &expansion.terms {
        total = total.saturating_add(
            context
                .index
                .estimated_term_doc_freq(context.field, &scored.term)?,
        );
    }
    Ok(total)
}

/// The three-regime decision. `within` first: a small candidate set next to
/// expansions that dwarf it is served by the existing probes, which never
/// decode a posting the candidates do not need.
fn choose_regime(
    context: &UnionContext<'_>,
    within: Option<&[u32]>,
    summed_df: u64,
) -> UnionRegime {
    if let Some(within) = within {
        let candidates = within.len().max(1) as u64;
        if within.len() <= SELECTIVE_PROBE_WITHIN_MAX
            && summed_df >= candidates.saturating_mul(GALLOP_RATIO as u64)
        {
            return UnionRegime::SelectiveProbe;
        }
    }
    if summed_df >= context.dense_threshold {
        return UnionRegime::DenseBitmap;
    }
    UnionRegime::SortedMerge
}

/// Dense regime: one bitmap over `[0, max_doc)`, OR-ed straight from the
/// verified blocks. It is neither enumerated nor restricted here — the clause
/// combines it with the other tokens first and materialises once.
fn dense_token_bitmap(
    context: &UnionContext<'_>,
    expansion: &FuzzyTokenExpansion,
) -> Result<DocBitSet, PostingsReadError> {
    let mut set = DocBitSet::with_len(context.max_doc);
    {
        let _union = FuzzyStepTimer::start(FuzzyStep::PostingsUnion);
        for scored in &expansion.terms {
            // A failed read aborts the clause: the bitmap accumulated so far
            // is dropped whole, never answered as a prefix of the union.
            context
                .index
                .visit_term_doc_ids_checked(context.field, &scored.term, |block| {
                    set.insert_block(block);
                })?;
        }
    }
    record_temp_bytes(set.bytes());
    Ok(set)
}

/// Probe regime: the caller's reader already restricted every term to
/// `within` (galloping probes when the postings dwarf the candidates), so the
/// union is only merged.
fn probed_token_doc_ids(
    expansion: &FuzzyTokenExpansion,
    read_term: &mut dyn FnMut(&str) -> Result<Vec<u32>, PostingsReadError>,
) -> Result<Vec<u32>, PostingsReadError> {
    let mut union = SortedUnion::default();
    {
        let _union = FuzzyStepTimer::start(FuzzyStep::PostingsUnion);
        for scored in &expansion.terms {
            union.extend_sorted(&read_term(&scored.term)?);
        }
    }
    record_temp_bytes(id_vector_bytes(union.capacity() as u64));
    Ok(union.into_ids())
}

/// Merge regime: the blocks of each expansion, intersected with `within` as
/// they arrive, merged into one ascending union with dedup on line.
fn merged_token_doc_ids(
    context: &UnionContext<'_>,
    expansion: &FuzzyTokenExpansion,
    within: Option<&[u32]>,
) -> Result<Vec<u32>, PostingsReadError> {
    let mut union = SortedUnion::default();
    let mut block_buffer: Vec<u32> = Vec::new();
    {
        let _union = FuzzyStepTimer::start(FuzzyStep::PostingsUnion);
        for scored in &expansion.terms {
            context
                .index
                .visit_term_doc_ids_checked(context.field, &scored.term, |block| match within {
                    Some(within) => {
                        retain_block(block, within, &mut block_buffer);
                        union.extend_sorted(&block_buffer);
                    }
                    None => union.extend_sorted(block),
                })?;
        }
    }
    record_temp_bytes(id_vector_bytes(union.capacity() as u64));
    Ok(union.into_ids())
}

/// `block ∩ within`, both ascending, written into `out` (cleared first).
fn retain_block(block: &[u32], within: &[u32], out: &mut Vec<u32>) {
    out.clear();
    let mut candidate = 0;
    for &doc in block {
        while candidate < within.len() && within[candidate] < doc {
            candidate += 1;
        }
        if within.get(candidate) == Some(&doc) {
            out.push(doc);
        }
    }
}

/// An ascending, duplicate-free doc-id union built one ascending block at a
/// time (CPU lot 6b).
///
/// A block that starts past the current maximum is appended (the common case:
/// consecutive blocks of ONE term, and every block of the first term); any
/// other block is merged with dedup. That is `O(total ids)` for a whole token
/// instead of the frozen `O(n log n)` sort of a concatenation, and the
/// concatenation is never materialised.
#[derive(Default)]
struct SortedUnion {
    ids: Vec<u32>,
    scratch: Vec<u32>,
}

impl SortedUnion {
    /// Merge one ascending block (it may repeat ids it already holds).
    fn extend_sorted(&mut self, block: &[u32]) {
        let Some(&first) = block.first() else {
            return;
        };
        if self.ids.last().is_none_or(|&last| last < first) {
            self.ids.extend_from_slice(block);
            return;
        }
        self.scratch.clear();
        self.scratch
            .reserve(self.ids.len().saturating_add(block.len()));
        let (mut left, mut right) = (0, 0);
        while left < self.ids.len() && right < block.len() {
            let existing = self.ids[left];
            let incoming = block[right];
            if existing < incoming {
                push_unique(&mut self.scratch, existing);
                left += 1;
            } else if incoming < existing {
                push_unique(&mut self.scratch, incoming);
                right += 1;
            } else {
                push_unique(&mut self.scratch, existing);
                left += 1;
                right += 1;
            }
        }
        for &doc in &self.ids[left..] {
            push_unique(&mut self.scratch, doc);
        }
        for &doc in &block[right..] {
            push_unique(&mut self.scratch, doc);
        }
        std::mem::swap(&mut self.ids, &mut self.scratch);
    }

    fn capacity(&self) -> usize {
        self.ids.capacity()
    }

    fn into_ids(self) -> Vec<u32> {
        self.ids
    }
}

/// Push `doc` unless the last id written is already `doc` — both inputs of
/// [`SortedUnion::extend_sorted`] are ascending.
fn push_unique(out: &mut Vec<u32>, doc: u32) {
    if out.last() != Some(&doc) {
        out.push(doc);
    }
}
