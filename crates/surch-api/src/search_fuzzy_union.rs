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
//! | low summed df | [`UnionRegime::SparseAppend`] | append every ascending block to ONE buffer (one copy per posting, one order check per block), then one sort + dedup if the order broke |
//! | summed df at `max_doc / 32` or above | [`UnionRegime::DenseBitmap`] | one [`DocBitSet`] over `max_doc`, OR-ed block by block through the verified visitor, enumerated with `trailing_zeros` |
//!
//! Both sparse regimes accumulate through [`SparseUnion`], whose per-block cost
//! is `O(block)` — one `extend_from_slice` and ONE comparison against the last
//! id written. A token therefore costs `O(postings)` whatever its number of
//! blocks, and no block allocates (the buffer is reserved once, from the
//! token's summed df) nor re-walks what the previous blocks wrote. That
//! invariant is what CPU lot 6b.3 restores, and it is what the fused
//! [`FuzzyStep::PostingsUnion`] timer measures: the first cut of lot 6b merged
//! every block into the ids accumulated so far, so a token of `b` blocks over
//! `n` postings re-walked `Θ(n·b)` ids — 3 405 blocks of 128 over 434 k
//! postings cost 8.7 s of a debug build where the append costs 122 ms — and its
//! `within` restriction restarted its candidate cursor at 0 for every block
//! (682 ms on the same shape, `within` of 451 563 ids). Both costs landed in
//! `surch_dbg_postings_decode_us`, because the verified visitor times its
//! consumer: a per-posting decode time of 814 ns where the same postings
//! decode at 5 ns is the signature of a callback that stopped being `O(block)`.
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
//! id vector of the result. A dense token is enumerated only once, after the
//! last token of the clause has been folded in — never bitmap to ids to bitmap.
//!
//! Those two bitmaps belong to a [`UnionScratch`] the SEARCH owns (CPU lot
//! 6b.4) and hands back to every fuzzy clause it resolves: the measured mixed
//! sample allocated one 3.6 MB bitmap per dense token, zeroed it whole and
//! walked it whole, which is the 13-14 ms of `surch_dbg_fuzzy_dedup_us` the
//! `fuzziness+prefix` shapes paid for a 434 k-posting union. A recycled bitmap
//! keeps its allocation and zeroes only the words it set ([`DocBitSet::clear`]),
//! and its walks are bounded by the same word range.
//!
//! A sparse token holds ONE id vector of its own postings — 4 bytes per
//! posting, the size the frozen reduction's concatenation had, without its
//! per-term copies. [`sparse_capacity`] reserves it up front, but the two
//! sparse regimes do not get the same guarantee out of that reservation:
//!
//! * the append regime hands every block to the vector unfiltered, so the
//!   reservation IS the token's summed df and the vector never grows. The
//!   regime's own threshold bounds it: `max_doc / 32` postings, 3.45 MiB at
//!   28.9 M documents.
//! * the probe regime reserves `min(summed_df, within.len())` — at most the
//!   65 536 candidates of `within`, 256 KiB — but appends one restricted list
//!   per expansion, each up to `min(df_term, within.len())`. A probed token
//!   therefore holds up to `min(summed_df, terms · within.len())` ids and its
//!   vector GROWS past the reservation, reallocating (by doubling, so the
//!   allocated buffer can reach twice the ids it holds). With
//!   `max_expansions` at its default 50 that ceiling is 50 × 256 KiB ≈
//!   12.5 MiB of ids, and this regime bounds neither factor: a `within`
//!   dwarfed by the postings is exactly what it selects for. The reservation
//!   is a first guess of the result size, never a cap — only the summed df
//!   bounds what the vector can hold.
//!
//! # Exactness
//!
//! Every regime returns the ascending, duplicate-free set the frozen
//! reduction returned: unions are ORs, conjunctions are ANDs (one token's
//! expansions are already collapsed, so a token can never satisfy several
//! tokens of its clause), and `within` restricts the same membership question
//! (one galloping intersection at the end of a sparse token, on the bitmap's
//! members for the dense one, or by filtering the sparse side against the
//! bitmap). A failed checked read aborts the whole clause — never a prefix of
//! it. The regime is a cost decision; it never changes the candidate set
//! observably, and `documents_for_fuzzy_prepared_main_checked` keeps the frozen
//! reduction available so the parity tests drive both over the same expansions.
//!
//! Ids at or past `max_doc` are the one membership the shapes could disagree
//! on: a dense bitmap DROPS them ([`DocBitSet::insert_block`], which is
//! [`DocBitSet::insert`] per block), while an id vector keeps whatever the
//! postings or the `within` list held, and a sparse side folded into a dense
//! one loses them there or to [`DocBitSet::contains`]. Such an id names no
//! document — `max_doc` is `next_doc_id`, the first free slot — so the
//! difference is unobservable in a result; it only means a dense clause bounds
//! its members by the address range and a sparse clause does not.

use surch_index::document_index::DocumentIndex;
use surch_index::postings::PostingsReadError;

use super::{sorted_intersection, sorted_union, DocBitSet, FuzzyTokenExpansion, GALLOP_RATIO};
use crate::search_phases::{
    add_fuzzy_terms, id_vector_bytes, record_temp_bytes, FuzzyStep, FuzzyStepTimer,
};

/// Divisor of the addressable doc range above which a token's expansions take
/// the dense bitmap: `max_doc / 32` summed postings, ~903 k at 28.9 M
/// documents — the figure CPU lot 6b's design calibrated, restored by lot 6b.4.
///
/// Lot 6b.3 lowered it to `512` (`max_doc / 512` summed postings, ~56 k at
/// 28.9 M documents) from a microbenchmark that timed the bitmap FILL and one
/// enumeration only — a recycled, already-zeroed bitmap, warmed by the
/// preceding iteration, with no `within` restriction. The request-level
/// measurement of the same lot says the opposite on the shapes it was meant to
/// serve (`fuzziness+prefix(+rawsort)(+deep)` of the mixed median sample,
/// summed df 434 024 / 465 078, address range 28.9 M): the canonical requests
/// went from 17.1 / 14.4 ms CPU to 30.6 / 27.7 ms, `surch_dbg_temp_bytes` from
/// 71 100 to 3 615 000 (one `max_doc / 8` bitmap), and the new
/// `surch_dbg_fuzzy_dedup_us` recorded 14 535 / 12 964 µs for the enumeration.
/// The per-token costs the microbenchmark left out are the ones that dominate
/// at `max_doc / 66` postings: a 3.6 MB `vec![0; …]` per token (allocation,
/// first-touch of 882 fresh pages, then free), a full-width word walk, and a
/// `within` restriction over candidates spread across the whole range. A sparse
/// append of the same 434 k postings plus one sort — the pre-6b reduction —
/// costs 4.0 ms.
///
/// So the crossover is the design's `32`, not `512`, and it is stated per
/// TOKEN (a token is what allocates the bitmap). Below it, no bitmap is
/// materialised at all — the sparse append is `6a`'s work minus its per-term
/// copies, never more. Above it the fill is `O(postings)` against a sort of
/// `O(postings · log postings)`, and lot 6b.4 made the two other costs of the
/// regime theirs: the bitmap is allocated once per search
/// ([`UnionScratch`]) and only the words it set are cleared, enumerated or
/// restricted.
///
/// The threshold is a calibration point, not a semantic one: both sides
/// return the same set, and the tests force each regime on the same
/// expansions.
pub(crate) const DENSE_UNION_DIVISOR: u64 = 32;

/// Largest dense bitmap the regime will materialise (CPU lot 6b.3): the bitmap
/// is `max_doc / 8` bytes, so above 134 217 728 addressable slots it would cost
/// more than `16 MiB` — 537 MiB at the top of the `u32` range — and the
/// expanded ids are appended and sorted instead. Below the cap the measured
/// crossover of [`DENSE_UNION_DIVISOR`] decides, so the sort this cap falls
/// back to is the `6a` behaviour: bounded by the postings, never by the
/// address range.
const DENSE_UNION_MAX_BYTES: u64 = 16 << 20;

/// Largest `within` that still justifies the selective probes. Above it the
/// candidates are numerous enough that walking them costs what decoding the
/// postings costs, and the dense or appended regimes win.
const SELECTIVE_PROBE_WITHIN_MAX: usize = 1 << 16;

/// Default dense threshold for an addressable range of `max_doc` slots
/// (`next_doc_id`, holes included): [`DENSE_UNION_DIVISOR`], or `u64::MAX`
/// (never dense) when the bitmap would exceed [`DENSE_UNION_MAX_BYTES`].
pub(crate) const fn dense_union_threshold(max_doc: u32) -> u64 {
    if ((max_doc as u64) / 8) > DENSE_UNION_MAX_BYTES {
        return u64::MAX;
    }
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
    /// Low summed df: the ascending blocks appended to one buffer, sorted and
    /// de-duplicated once if they did not arrive in order.
    SparseAppend,
    /// Large summed df: a dense bitmap fed by the verified block visitor.
    DenseBitmap,
}

/// The per-regime and per-posting counters the tests read back
/// ([`take_union_regimes_for_test`]).
#[cfg(test)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct UnionRegimeCounts {
    pub(crate) selective_probe: u64,
    pub(crate) sparse_append: u64,
    pub(crate) dense_bitmap: u64,
    /// Combinations of two dense token sets done word by word (CPU lot 6b.2).
    pub(crate) dense_combinations: u64,
    /// Peak bytes of the dense bitmaps taken from the search's
    /// [`UnionScratch`] (CPU lot 6b.4) — the `max_doc / 8` temporary a dense
    /// token materialises, and 0 when every token of the clause stayed sparse.
    pub(crate) dense_bitmap_bytes: u64,
    /// Times the scratch had to allocate a dense bitmap instead of reusing the
    /// one a previous clause (or token) of the same search handed back.
    pub(crate) dense_bitmap_allocations: u64,
    /// Postings handed to an accumulator, sparse append or bitmap feed alike
    /// (CPU lot 6b.3): one per posting decoded, whatever the block count.
    pub(crate) postings: u64,
    /// Runs (one postings block, or one probed term list) handed to an
    /// accumulator.
    pub(crate) runs: u64,
    /// Ids that entered the one sort of their token. A sparse token pays at
    /// most one sort of its own ids; the dense regime sorts nothing.
    pub(crate) sorted: u64,
    /// Elements a `within` restriction scanned: one pass of the token's ids
    /// plus the candidates, never one pass per block.
    pub(crate) scanned: u64,
}

#[cfg(test)]
mod regimes_for_test {
    use std::cell::Cell;

    use super::{UnionRegime, UnionRegimeCounts};

    #[derive(Clone, Copy, Default)]
    struct Counts {
        selective_probe: u64,
        sparse_append: u64,
        dense_bitmap: u64,
        dense_combinations: u64,
        dense_bitmap_bytes: u64,
        dense_bitmap_allocations: u64,
        postings: u64,
        runs: u64,
        sorted: u64,
        scanned: u64,
    }

    const ZERO: Counts = Counts {
        selective_probe: 0,
        sparse_append: 0,
        dense_bitmap: 0,
        dense_combinations: 0,
        dense_bitmap_bytes: 0,
        dense_bitmap_allocations: 0,
        postings: 0,
        runs: 0,
        sorted: 0,
        scanned: 0,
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
                UnionRegime::SparseAppend => {
                    current.sparse_append = current.sparse_append.saturating_add(1);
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

    /// Count one run (`ids` postings) handed to an accumulator.
    pub(super) fn record_feed(ids: usize) {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            current.postings = current.postings.saturating_add(ids as u64);
            current.runs = current.runs.saturating_add(1);
            counts.set(current);
        });
    }

    /// Count one sort of `ids` ids.
    pub(super) fn record_sort(ids: usize) {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            current.sorted = current.sorted.saturating_add(ids as u64);
            counts.set(current);
        });
    }

    /// Count `ids` elements scanned by a `within` restriction.
    pub(super) fn record_scan(ids: usize) {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            current.scanned = current.scanned.saturating_add(ids as u64);
            counts.set(current);
        });
    }

    /// Raise the peak of the dense bitmaps the search materialised.
    pub(super) fn record_dense_bytes(bytes: u64) {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            current.dense_bitmap_bytes = current.dense_bitmap_bytes.max(bytes);
            counts.set(current);
        });
    }

    /// Count one allocation of a dense bitmap (a reuse is not one).
    pub(super) fn record_dense_allocation() {
        COUNTS.with(|counts| {
            let mut current = counts.get();
            current.dense_bitmap_allocations = current.dense_bitmap_allocations.saturating_add(1);
            counts.set(current);
        });
    }

    /// The regimes taken on this thread since the last call, and reset.
    pub(crate) fn take() -> UnionRegimeCounts {
        let counts = COUNTS.with(|counts| counts.replace(Counts::default()));
        UnionRegimeCounts {
            selective_probe: counts.selective_probe,
            sparse_append: counts.sparse_append,
            dense_bitmap: counts.dense_bitmap,
            dense_combinations: counts.dense_combinations,
            dense_bitmap_bytes: counts.dense_bitmap_bytes,
            dense_bitmap_allocations: counts.dense_bitmap_allocations,
            postings: counts.postings,
            runs: counts.runs,
            sorted: counts.sorted,
            scanned: counts.scanned,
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

/// The dense bitmaps ONE search reuses across the fuzzy clauses it resolves
/// (CPU lot 6b.4).
///
/// Before it, every dense token allocated its own `max_doc / 8` bytes — 3.45
/// MiB of `vec![0; …]` at 28.9 M documents, first-touched page by page, fully
/// walked, then dropped, per token. The measured `fuzziness+prefix` shapes paid
/// the allocation, the zeroing and the full-width walk on every request even
/// though only one or two clauses ever needed a bitmap. The scratch holds at
/// most TWO bitmaps ([`MAX_SCRATCH_BITMAPS`]): the clause's accumulation and
/// the token being folded in, exactly the two the dense fold can have alive.
/// A clause hands its bitmap back as soon as it is enumerated or replaced by a
/// sparse set, and the next clause of the same search reuses the allocation,
/// zeroing only the words the previous one set.
#[derive(Default)]
pub(crate) struct UnionScratch {
    free: Vec<DocBitSet>,
}

/// The at-most-two bitmaps a dense clause holds: the accumulation and the
/// token being folded in.
const MAX_SCRATCH_BITMAPS: usize = 2;

impl UnionScratch {
    /// A bitmap over `max_doc` slots, empty — the search's own buffer when it
    /// has one of that width, a fresh `max_doc / 8` allocation on the first
    /// dense token of the search (or of an index of a different width).
    fn take(&mut self, max_doc: u32) -> DocBitSet {
        match self.free.pop() {
            Some(mut set) if set.len() == max_doc => {
                set.clear();
                #[cfg(test)]
                regimes_for_test::record_dense_bytes(set.bytes());
                set
            }
            _ => {
                let set = DocBitSet::with_len(max_doc);
                #[cfg(test)]
                {
                    regimes_for_test::record_dense_allocation();
                    regimes_for_test::record_dense_bytes(set.bytes());
                }
                set
            }
        }
    }

    /// Hand a bitmap back for the next clause of the search. Both sides of a
    /// fold are consumed, so a recycled bitmap is never observed again.
    fn recycle(&mut self, set: DocBitSet) {
        if self.free.len() < MAX_SCRATCH_BITMAPS {
            self.free.push(set);
        }
    }
}

/// Reduce a clause's expansions to its doc set: per token the union of its
/// expansions, then the tokens combined with OR, or AND when
/// `require_all_terms`.
///
/// `read_term` is the restricted reader of the caller (the production one
/// probes and intersects `within`). It is consumed only by the
/// [`UnionRegime::SelectiveProbe`] regime; the other two read the postings
/// block by block through [`DocumentIndex::visit_term_doc_ids_checked`].
///
/// `scratch` is the search's own pair of bitmaps (CPU lot 6b.4): a dense token
/// fills one of them instead of allocating `max_doc / 8` bytes, and hands it
/// back as soon as the clause is done with it — the search allocates at most
/// once, whatever the number of fuzzy clauses and tokens it resolves.
pub(crate) fn reduce_expansions(
    context: &UnionContext<'_>,
    expansions: &[FuzzyTokenExpansion],
    require_all_terms: bool,
    within: Option<&[u32]>,
    read_term: &mut dyn FnMut(&str) -> Result<Vec<u32>, PostingsReadError>,
    scratch: &mut UnionScratch,
) -> Result<Vec<u32>, PostingsReadError> {
    if expansions.is_empty() {
        return Ok(Vec::new());
    }
    let mut matches: Option<TokenSet> = None;
    for expansion in expansions {
        let token = token_set(context, expansion, within, read_term, scratch)?;
        matches = Some(match matches {
            None => token,
            // Lot 0b: the four costs of a fuzzy expansion stay separated —
            // each token's own union/dedup in `token_set`, the tokens'
            // combination here, each on its own series and never summed into
            // a parent.
            Some(previous) => combine(scratch, previous, token, require_all_terms),
        });
        if require_all_terms && matches.as_ref().is_some_and(TokenSet::is_empty) {
            break;
        }
    }
    Ok(matches
        .unwrap_or(TokenSet::Sparse(Vec::new()))
        .into_ids(within, scratch))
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
    /// sparse regime restricts its appended ids in one pass, the probe regime
    /// reads every term restricted to them).
    Sparse(Vec<u32>),
    /// Members over `[0, max_doc)`, not yet enumerated nor restricted. It is
    /// one of the search's [`UnionScratch`] bitmaps and goes back there when
    /// the set is consumed.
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
    fn into_ids(self, within: Option<&[u32]>, scratch: &mut UnionScratch) -> Vec<u32> {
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
                scratch.recycle(set);
                ids
            }
        }
    }
}

/// Fold one token's set into the clause's accumulation, per operator.
///
/// Both sides are consumed, so at most two bitmaps are alive at any point:
/// the accumulation and the token being folded in. The one that loses the fold
/// goes back to the search's scratch.
fn combine(
    scratch: &mut UnionScratch,
    accumulated: TokenSet,
    next: TokenSet,
    require_all_terms: bool,
) -> TokenSet {
    if require_all_terms {
        let _intersect = FuzzyStepTimer::start(FuzzyStep::TokensIntersect);
        intersection(scratch, accumulated, next)
    } else {
        let _union = FuzzyStepTimer::start(FuzzyStep::TokensUnion);
        union(scratch, accumulated, next)
    }
}

/// `accumulated ∪ next`.
fn union(scratch: &mut UnionScratch, accumulated: TokenSet, next: TokenSet) -> TokenSet {
    match (accumulated, next) {
        (TokenSet::Sparse(previous), TokenSet::Sparse(next)) => {
            TokenSet::Sparse(sorted_union(&previous, &next))
        }
        (TokenSet::Dense(mut accumulated), TokenSet::Dense(next)) => {
            #[cfg(test)]
            regimes_for_test::record_combination();
            accumulated.union_with(&next);
            scratch.recycle(next);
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
fn intersection(scratch: &mut UnionScratch, accumulated: TokenSet, next: TokenSet) -> TokenSet {
    match (accumulated, next) {
        (TokenSet::Sparse(previous), TokenSet::Sparse(next)) => {
            TokenSet::Sparse(sorted_intersection(&previous, &next))
        }
        (TokenSet::Dense(mut accumulated), TokenSet::Dense(next)) => {
            #[cfg(test)]
            regimes_for_test::record_combination();
            accumulated.intersect_with(&next);
            scratch.recycle(next);
            TokenSet::Dense(accumulated)
        }
        // Filtering the sparse side by the bitmap keeps the `within` invariant
        // of the sparse shape, and stops the clause as early as the dense side
        // does once nothing survives. The bitmap is done with either way.
        (TokenSet::Sparse(previous), TokenSet::Dense(next)) => {
            let kept = previous
                .into_iter()
                .filter(|&doc| next.contains(doc))
                .collect();
            scratch.recycle(next);
            TokenSet::Sparse(kept)
        }
        (TokenSet::Dense(accumulated), TokenSet::Sparse(next)) => {
            let kept = next
                .into_iter()
                .filter(|&doc| accumulated.contains(doc))
                .collect();
            scratch.recycle(accumulated);
            TokenSet::Sparse(kept)
        }
    }
}

/// The doc set of ONE token: the union of the postings of its expanded terms.
fn token_set(
    context: &UnionContext<'_>,
    expansion: &FuzzyTokenExpansion,
    within: Option<&[u32]>,
    read_term: &mut dyn FnMut(&str) -> Result<Vec<u32>, PostingsReadError>,
    scratch: &mut UnionScratch,
) -> Result<TokenSet, PostingsReadError> {
    let summed_df = summed_doc_freq(context, expansion)?;
    let regime = choose_regime(context, within, summed_df);
    #[cfg(test)]
    regimes_for_test::record(regime);
    let set = match regime {
        UnionRegime::DenseBitmap => {
            TokenSet::Dense(dense_token_bitmap(context, expansion, scratch)?)
        }
        UnionRegime::SelectiveProbe => TokenSet::Sparse(probed_token_doc_ids(
            expansion,
            read_term,
            // Every probed list is already restricted to the candidates.
            sparse_capacity(summed_df, within),
        )?),
        UnionRegime::SparseAppend => TokenSet::Sparse(appended_token_doc_ids(
            context,
            expansion,
            within,
            // The blocks are appended unfiltered: reserve the whole df.
            sparse_capacity(summed_df, None),
        )?),
    };
    add_fuzzy_terms(expansion.terms.len() as u64);
    Ok(set)
}

/// The one allocation of a sparse token: its summed df, capped by the
/// candidates when the appended ids are already restricted to them.
fn sparse_capacity(summed_df: u64, within: Option<&[u32]>) -> usize {
    let ids = match within {
        Some(within) => summed_df.min(within.len() as u64),
        None => summed_df,
    };
    usize::try_from(ids).unwrap_or(usize::MAX)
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
    UnionRegime::SparseAppend
}

/// Dense regime: one bitmap over `[0, max_doc)` — the search's own, reused
/// when it already has one (CPU lot 6b.4) — OR-ed straight from the verified
/// blocks. It is neither enumerated nor restricted here — the clause combines
/// it with the other tokens first and materialises once.
fn dense_token_bitmap(
    context: &UnionContext<'_>,
    expansion: &FuzzyTokenExpansion,
    scratch: &mut UnionScratch,
) -> Result<DocBitSet, PostingsReadError> {
    let mut set = scratch.take(context.max_doc);
    let feed = (|| -> Result<(), PostingsReadError> {
        let _union = FuzzyStepTimer::start(FuzzyStep::PostingsUnion);
        for scored in &expansion.terms {
            // A failed read aborts the clause: the bitmap accumulated so far
            // is dropped whole, never answered as a prefix of the union — but
            // it goes back to the scratch, so the search keeps its one
            // allocation even when a read fails.
            context
                .index
                .visit_term_doc_ids_checked(context.field, &scored.term, |block| {
                    #[cfg(test)]
                    regimes_for_test::record_feed(block.len());
                    set.insert_block(block);
                })?;
        }
        Ok(())
    })();
    if let Err(error) = feed {
        scratch.recycle(set);
        return Err(error);
    }
    record_temp_bytes(set.bytes());
    Ok(set)
}

/// Probe regime: the caller's reader already restricted every term to
/// `within` (galloping probes when the postings dwarf the candidates), so the
/// union only appends the read lists and de-duplicates them once.
fn probed_token_doc_ids(
    expansion: &FuzzyTokenExpansion,
    read_term: &mut dyn FnMut(&str) -> Result<Vec<u32>, PostingsReadError>,
    capacity: usize,
) -> Result<Vec<u32>, PostingsReadError> {
    let mut union = SparseUnion::with_capacity(capacity);
    {
        let _union = FuzzyStepTimer::start(FuzzyStep::PostingsUnion);
        for scored in &expansion.terms {
            union.push_run(&read_term(&scored.term)?);
        }
    }
    record_temp_bytes(id_vector_bytes(union.capacity() as u64));
    // Every list already came in restricted to `within`: no second pass.
    Ok(union.finish(None))
}

/// Sparse regime: every ascending block of every expansion appended to one
/// buffer, then sorted and de-duplicated once, and restricted to `within` in
/// one pass — the frozen reduction's work without its per-term concatenations.
fn appended_token_doc_ids(
    context: &UnionContext<'_>,
    expansion: &FuzzyTokenExpansion,
    within: Option<&[u32]>,
    capacity: usize,
) -> Result<Vec<u32>, PostingsReadError> {
    let mut union = SparseUnion::with_capacity(capacity);
    {
        let _union = FuzzyStepTimer::start(FuzzyStep::PostingsUnion);
        for scored in &expansion.terms {
            context
                .index
                .visit_term_doc_ids_checked(context.field, &scored.term, |block| {
                    union.push_run(block)
                })?;
        }
    }
    record_temp_bytes(id_vector_bytes(union.capacity() as u64));
    Ok(union.finish(within))
}

/// The ids of ONE token, appended one ascending run at a time (CPU lot 6b.3).
///
/// Every append costs `O(run.len())`: one `extend_from_slice` and ONE
/// comparison against the last id written. A token therefore costs
/// `O(postings)` whatever its block count — no run re-walks what the previous
/// ones wrote, no run allocates (the capacity is reserved once), and no run
/// scans `within` from the start.
///
/// The blocks of ONE term arrive strictly ascending, so a token whose
/// expansions do not overlap (or a token with a single expansion) is already
/// ordered and never pays a sort. When a run lands at or below the current
/// maximum the order is broken for good, and the ids are sorted and
/// de-duplicated ONCE, at the end of the token — which is exactly the frozen
/// reduction's `O(n log n)`, never the `Θ(n·b)` of a per-block merge.
struct SparseUnion {
    ids: Vec<u32>,
    /// `ids` is strictly ascending, hence free of duplicates: no sort, no
    /// dedup. Set to `false` for good by the first run that breaks the order.
    ordered: bool,
}

impl SparseUnion {
    fn with_capacity(capacity: usize) -> Self {
        Self {
            ids: Vec::with_capacity(capacity),
            ordered: true,
        }
    }

    /// Append one ascending run (the ids of one postings block, or one probed
    /// term list). Its ids must not repeat each other: the visitor guarantees
    /// it per block, `probe_term_doc_ids` per list.
    fn push_run(&mut self, run: &[u32]) {
        let Some(&first) = run.first() else {
            return;
        };
        #[cfg(test)]
        regimes_for_test::record_feed(run.len());
        if self.ordered && self.ids.last().is_some_and(|&last| last >= first) {
            self.ordered = false;
        }
        self.ids.extend_from_slice(run);
    }

    /// The ascending, duplicate-free ids of the token, restricted to `within`
    /// in one pass when it is given.
    fn finish(mut self, within: Option<&[u32]>) -> Vec<u32> {
        if !self.ordered {
            // Lot 0b: the de-duplication this token really pays — one sort of
            // its own ids, never one per block.
            let _dedup = FuzzyStepTimer::start(FuzzyStep::Dedup);
            #[cfg(test)]
            regimes_for_test::record_sort(self.ids.len());
            self.ids.sort_unstable();
            self.ids.dedup();
        }
        match within {
            Some(within) => {
                // One galloping pass instead of a candidate cursor restarted
                // for every block.
                let _union = FuzzyStepTimer::start(FuzzyStep::PostingsUnion);
                #[cfg(test)]
                regimes_for_test::record_scan(self.ids.len().saturating_add(within.len()));
                sorted_intersection(&self.ids, within)
            }
            None => self.ids,
        }
    }

    fn capacity(&self) -> usize {
        self.ids.capacity()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The measured `fuzziness+rawsort` shape of CPU lot 6b.3: 227 expansions
    /// of ~1 900 postings over a 28.9 M-doc address range — 434 k postings
    /// arriving as ~3 400 blocks of 128, the expansions interleaved with each
    /// other exactly like postings of one-edit neighbours.
    const MEASURED_TERMS: usize = 227;
    const MEASURED_POSTINGS_PER_TERM: usize = 1912;
    const MEASURED_MAX_DOC: u32 = 28_900_000;
    const BLOCK: usize = 128;

    /// One ascending run per block: the term's ids are `i · 15 731 +
    /// ⌊t / 8⌋ · 97 777` modulo `max_doc`, sorted. Eight consecutive expansions
    /// therefore share one id set — fuzzy expansions of one-edit neighbours
    /// overlap the same way — and a block of a later term lands below the
    /// previous maximum, which is what makes the token interleaved.
    fn measured_runs() -> Vec<Vec<u32>> {
        let mut runs = Vec::new();
        for term in 0..MEASURED_TERMS {
            let group = (term / 8) as u64;
            let mut ids: Vec<u32> = (0..MEASURED_POSTINGS_PER_TERM)
                .map(|i| (((i as u64) * 15_731 + group * 97_777) % MEASURED_MAX_DOC as u64) as u32)
                .collect();
            ids.sort_unstable();
            ids.dedup();
            runs.extend(ids.chunks(BLOCK).map(<[u32]>::to_vec));
        }
        runs
    }

    fn oracle(runs: &[Vec<u32>]) -> Vec<u32> {
        let mut ids: Vec<u32> = runs.iter().flatten().copied().collect();
        ids.sort_unstable();
        ids.dedup();
        ids
    }

    fn fed() -> UnionRegimeCounts {
        regimes_for_test::take()
    }

    /// CPU lot 6b.3's work invariant: a sparse token hands each of its
    /// postings to the accumulator ONCE, never once per block, and sorts them
    /// once at the end. The regression this pins re-walked the ids accumulated
    /// so far for every block — `Θ(n·b)`, 8.7 s of a debug build (461 ms
    /// release) on this exact shape where the append costs 122 ms (0.43 ms
    /// release) — and its per-block `within` cursor restarted at 0, scanning
    /// the candidates once per block (244 ms release, one pass now: 0.75 ms).
    #[test]
    fn a_sparse_token_appends_each_posting_once_whatever_its_block_count() {
        let runs = measured_runs();
        let postings: usize = runs.iter().map(Vec::len).sum();
        assert_eq!(
            runs.len(),
            MEASURED_TERMS * MEASURED_POSTINGS_PER_TERM.div_ceil(BLOCK)
        );
        assert_eq!(postings, 434_024, "the measured shape");

        let mut union = SparseUnion::with_capacity(postings);
        let reserved = union.capacity();
        for run in &runs {
            union.push_run(run);
        }
        assert_eq!(
            union.capacity(),
            reserved,
            "the buffer is reserved once: no block reallocates"
        );
        let appended = fed();
        assert_eq!(
            appended.runs,
            runs.len() as u64,
            "one run per block, never a re-feed"
        );
        assert_eq!(
            appended.postings, postings as u64,
            "each posting appended exactly once — a per-block walk of the \
             accumulation would multiply this by the block count"
        );
        assert_eq!(
            appended.sorted, 0,
            "nothing is sorted before the last block"
        );

        let ids = union.finish(None);
        let finished = fed();
        assert_eq!(
            finished.sorted, postings as u64,
            "ONE sort of the token's own ids, and it covers every posting once"
        );
        assert_eq!(finished.scanned, 0, "no `within`, no restriction pass");
        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]), "ascending");
        assert_eq!(ids, oracle(&runs));
    }

    /// The same token restricted to a broad `within` pays ONE pass over its
    /// ids and the candidates — not a candidate cursor restarted per block.
    #[test]
    fn a_sparse_token_restricts_to_within_in_one_pass() {
        let runs = measured_runs();
        let postings: usize = runs.iter().map(Vec::len).sum();
        let members = oracle(&runs);
        let within: Vec<u32> = (0..MEASURED_MAX_DOC).step_by(64).collect();
        let mut accumulator = SparseUnion::with_capacity(postings);
        for run in &runs {
            accumulator.push_run(run);
        }
        let ids = accumulator.finish(Some(&within));
        let finished = fed();
        assert_eq!(
            finished.scanned,
            (members.len() + within.len()) as u64,
            "one pass over the union and the candidates, whatever the block count"
        );
        let expected: Vec<u32> = members
            .into_iter()
            .filter(|doc| within.binary_search(doc).is_ok())
            .collect();
        assert_eq!(ids, expected);
    }

    /// The blocks of one expansion arrive strictly ascending, so a token whose
    /// expansions do not interleave never pays a sort at all.
    #[test]
    fn an_ordered_token_is_never_sorted() {
        let runs: Vec<Vec<u32>> = (0..8)
            .map(|term| (0..BLOCK as u32).map(|doc| doc + 1_000 * term).collect())
            .collect();
        let postings: usize = runs.iter().map(Vec::len).sum();
        let mut union = SparseUnion::with_capacity(postings);
        for run in &runs {
            union.push_run(run);
        }
        let ids = union.finish(None);
        let finished = fed();
        assert_eq!(finished.postings, postings as u64);
        assert_eq!(finished.sorted, 0, "ordered appends never sort");
        assert_eq!(ids, oracle(&runs));
    }

    /// An ascending run that repeats an id already appended still de-duplicates
    /// once, at the end of the token.
    #[test]
    fn a_repeated_run_is_de_duplicated_by_the_one_sort() {
        let runs: Vec<Vec<u32>> = vec![vec![0, 2, 4, 6], vec![6, 8, 10], vec![10, 12], vec![1, 3]];
        let mut union = SparseUnion::with_capacity(16);
        for run in &runs {
            union.push_run(run);
        }
        let ids = union.finish(None);
        assert_eq!(fed().sorted, 11, "one sort of the eleven appended ids");
        assert_eq!(ids, oracle(&runs));
        assert_eq!(ids, vec![0, 1, 2, 3, 4, 6, 8, 10, 12]);
    }

    /// The dense threshold divides the address range down to the measured
    /// crossover, and never asks for a bitmap larger than
    /// [`DENSE_UNION_MAX_BYTES`]: `u64::MAX` means "never dense", the same
    /// sentinel the per-index test override uses.
    #[test]
    fn the_dense_threshold_follows_the_range_and_caps_the_bitmap() {
        assert_eq!(dense_union_threshold(0), 1);
        assert_eq!(dense_union_threshold(1_024), 32);
        assert_eq!(dense_union_threshold(28_900_000), 903_125);
        // The slots whose bitmap is exactly the cap are still served densely.
        let cap = DENSE_UNION_MAX_BYTES * 8;
        assert_eq!(
            dense_union_threshold((cap + 7) as u32),
            (cap + 7) / DENSE_UNION_DIVISOR,
            "a bitmap of exactly the cap is still allowed"
        );
        assert_eq!(
            dense_union_threshold((cap + 8) as u32),
            u64::MAX,
            "one slot more would exceed the bitmap cap: sort instead"
        );
        assert_eq!(dense_union_threshold(u32::MAX), u64::MAX);
    }
}
