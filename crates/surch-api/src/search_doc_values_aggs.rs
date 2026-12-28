//! MVP L1c: aggregations served from doc values instead of `_source`.
//!
//! The general path ([`super::run_search_paths`]) hydrates every matched
//! document (`/agg` without criteria: the whole index, 29.3 M documents on
//! matchID) and reads each aggregated field from `_source`. This path
//! resolves the matched set as internal ids only (a bitset), applies
//! `min_score` with the source-independent scorer, and reads each field
//! from the index:
//!
//! * a multi-field sub-field with a write-time column (`NOM.raw`): the
//!   column codes, segment by segment (the values `subfield_projection`
//!   returns), plus per-segment lists of extra values for filtered
//!   multivalued terms and cardinality when those lists are available;
//! * a top-level scalar field whose every indexed value provably rebuilds
//!   from its single index term ([`DocValueKind`]): the term dictionary x
//!   postings.
//!
//! Values are then counted once per distinct value and fed to the SAME
//! finishing code as the `_source` path (`finish_terms_aggregation`,
//! `finish_date_histogram_aggregation`, `finish_composite_aggregation`), so
//! the response bytes are identical. Any shape it cannot serve exactly
//! returns `None` and keeps the general path.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap};
use std::hash::{BuildHasherDefault, Hasher};
use std::rc::Rc;
use std::time::Instant;

use serde_json::Value;
use surch_index::document_index::SubfieldLists;
use surch_index::mapping::IndexMapping;
use surch_types::execution::{ExecutionContext, Stage};

use super::{
    below_min_score, build_hit, build_search_response_with_total, candidate_set_is_exact,
    composite_after_terms, date_value_epoch_days, finish_composite_aggregation,
    finish_date_histogram_aggregation, finish_terms_aggregation, is_default_score_sort,
    matches_every_document, posting_candidates, record_terms_count, resolve_total_hits,
    round_days_to_interval, score_for_query, scoring_needs_source, term_read_error, AggResult,
    AggSpec, AggregationResults, CandidateCtx, Candidates, CompositeCounts, CompositeSource,
    CompositeSourceKind, FieldValueView, OpenSearchError, SearchQuery, SearchRequest,
    SearchResponse, SearchScoringContext, SubfieldProjections, TermsKey, MILLIS_PER_DAY,
};
use crate::state::{
    term_field_is_object, AppState, DocBitSet, DocValueKind, EveryValue, IndexReader,
};

/// Up to this many matched documents the general path (hydrate + read
/// `_source`) is cheaper than walking a field's whole column / postings
/// — for fields read from the term dictionary x postings. Aggregations
/// whose fields ALL have write-time sub-field columns bypass the
/// threshold if every multivalued field has lists. Declining column
/// reads sent small sets to the general path,
/// which built a whole-index projection map per sub-field (28.9 M
/// entries for the 509-document matchID `/agg` request — the fewer
/// documents matched, the more memory it cost). The general path now
/// reads those values per matched id for small sets too, so either
/// way a small set costs O(matched + buckets), never O(index).
///
/// PR #32 round 3: this is the single small-set gate
/// ([`super::SMALL_MATCHED_SET_MAX`]). Above it, the doc-values walks
/// below are exactly main's (whole-column code mapping, dense
/// ordinals); at or below it they run the selective readers.
const DOC_VALUES_MIN_MATCHED: u64 = super::SMALL_MATCHED_SET_MAX;

/// Composite sources served here (the tuple of per-source key ids is packed
/// in a `u128`).
const MAX_COMPOSITE_SOURCES: usize = 4;

/// Documents one request may read, per field, to build the lists it lacks.
const LIST_BUILD_MAX_DOCS: u32 = 262_144;

#[cfg(test)]
thread_local! {
    static LIST_BUILD_MAX_DOCS_FOR_TEST: std::cell::Cell<Option<u32>> =
        const { std::cell::Cell::new(None) };
}

fn list_build_max_docs() -> u32 {
    #[cfg(test)]
    if let Some(limit) = LIST_BUILD_MAX_DOCS_FOR_TEST.get() {
        return limit;
    }
    LIST_BUILD_MAX_DOCS
}

/// Test hook: the build limit on this thread (`Some(0)`: build nothing).
#[cfg(test)]
pub(crate) fn set_list_build_max_docs_for_test(limit: Option<u32>) {
    LIST_BUILD_MAX_DOCS_FOR_TEST.set(limit);
}

/// Re-review P0: bytes the walk memo of one request keeps between
/// aggregations, all fields together, counting the value and count tables
/// and the string bytes of the values ([`FieldWalk::memo_bytes`]). A walk
/// that would exceed it is not kept (walked again).
const MEMO_MAX_BYTES: usize = 64 << 20;

thread_local! {
    static MEMO_MAX_BYTES_OVERRIDE: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

fn memo_max_bytes() -> usize {
    MEMO_MAX_BYTES_OVERRIDE
        .with(std::cell::Cell::get)
        .unwrap_or(MEMO_MAX_BYTES)
}

/// Test hook: the byte budget of the walk memo on this thread.
#[cfg(test)]
pub(crate) fn set_memo_max_bytes_override(budget: Option<usize>) {
    MEMO_MAX_BYTES_OVERRIDE.with(|cell| cell.set(budget));
}

#[cfg(test)]
thread_local! {
    /// (walks kept, walks refused by the budget) on this thread.
    static MEMO_ADMISSIONS: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
}

/// Test hook: walks kept and refused by the budget since the last call.
#[cfg(test)]
pub(crate) fn take_memo_admissions() -> (usize, usize) {
    MEMO_ADMISSIONS.with(|cell| cell.replace((0, 0)))
}

/// FxHash-style hasher for the bounded composite page table (packed
/// `u128` rank tuples): SipHash on 29 M integer lookups per page is
/// wasted work, and the table never exceeds the page size.
#[derive(Default)]
struct PackedHasher(u64);

impl PackedHasher {
    fn add(&mut self, word: u64) {
        self.0 = (self.0.rotate_left(5) ^ word).wrapping_mul(0x51_7c_c1_b7_27_22_0a_95);
    }
}

impl Hasher for PackedHasher {
    fn finish(&self) -> u64 {
        self.0
    }

    fn write(&mut self, bytes: &[u8]) {
        for chunk in bytes.chunks(8) {
            let mut word = 0u64;
            for (i, &byte) in chunk.iter().enumerate() {
                word |= u64::from(byte) << (8 * i);
            }
            self.add(word);
        }
    }

    fn write_u64(&mut self, value: u64) {
        self.add(value);
    }

    fn write_u128(&mut self, value: u128) {
        self.add(value as u64);
        self.add((value >> 64) as u64);
    }
}

type PackedCounts = HashMap<u128, u64, BuildHasherDefault<PackedHasher>>;

#[cfg(test)]
thread_local! {
    /// Test hooks: `Some(false)` disables this path (brute-force reference),
    /// `Some(true)` forces it even below [`DOC_VALUES_MIN_MATCHED`].
    static DOC_VALUES_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Number of requests this path answered on this thread.
    static DOC_VALUES_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// Number of requests the PR #33 whole-index shortcut answered on this
    /// thread (a subset of [`DOC_VALUES_SERVED`]).
    static WHOLE_INDEX_SHORTCUT_SERVED: std::cell::Cell<u64> =
        const { std::cell::Cell::new(0) };
    /// Composite ordinal layouts built on this thread since the last
    /// take: `(dense, compact)` — PR #32 round 3 counter proving large
    /// matched sets take main's dense layout and small sets the
    /// compact one.
    static DOC_ORDINALS_LAYOUTS: std::cell::Cell<(u64, u64)> = const { std::cell::Cell::new((0, 0)) };
    /// Values ranked by [`source_keys`] on this thread since the last take:
    /// one per value whose key was built, for each composite source.
    static RANKED_VALUES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// O3-b.0 attribution (test only, zero production cost): live
    /// candidate documents after posting resolution and the small-set
    /// gate, before `min_score` filtering, once per served request.
    static CANDIDATE_DOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// O3-b.0 attribution (test only): values examined by
    /// [`source_keys`] since the last take — every walk value iterated,
    /// including those no matched document carries (`count == 0`, never
    /// ranked), per composite source. Charged once per source after
    /// its iteration loop completes, so a call aborted by
    /// cancellation/error contributes nothing for that source: totals
    /// cover completed `source_keys` calls, not partial work before
    /// an abort.
    static SOURCE_KEYS_VALUES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// O3-b.0 attribution (test only): documents examined by the
    /// bounded-page loop of [`composite`] since the last take, one per
    /// matched document iterated (kept, refused or dropped alike).
    /// Accumulated locally and charged once after the loop completes,
    /// so an aborted pass contributes nothing for that pass.
    static COMPOSITE_DOC_LOOP_DOCS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
    /// O3-b.0 attribution (test only): accumulated phase durations in
    /// nanoseconds since the last take, `(candidates, walk,
    /// source_keys, doc_loop)`. `candidates` covers only the
    /// [`super::posting_candidates`] call itself, recorded when that
    /// call is made whatever its outcome (`Ok(Some(_))`, `Ok(None)`
    /// or `Err`): a whole-index request makes no such call and
    /// contributes nothing, and live-bitset construction, the
    /// small-set gate and `min_score` filtering are outside it.
    /// `walk` covers each `for_each_doc_value` call (memo hits
    /// excluded); `source_keys` covers the ranking rebuild without
    /// its walk; `doc_loop` covers the bounded-page pass.
    static PHASE_NS: std::cell::Cell<(u128, u128, u128, u128)> =
        const { std::cell::Cell::new((0, 0, 0, 0)) };
}

#[cfg(test)]
pub(crate) fn set_doc_values_aggs_override_for_test(mode: Option<bool>) {
    DOC_VALUES_OVERRIDE.with(|cell| cell.set(mode));
}

#[cfg(test)]
pub(crate) fn take_doc_values_aggs_served_for_test() -> u64 {
    DOC_VALUES_SERVED.with(|cell| cell.replace(0))
}

/// Test hook: requests the PR #33 whole-index shortcut served on this
/// thread since the last call.
#[cfg(test)]
pub(crate) fn take_whole_index_shortcut_served_for_test() -> u64 {
    WHOLE_INDEX_SHORTCUT_SERVED.with(|cell| cell.replace(0))
}

/// Test hook: `(dense, compact)` composite ordinal layouts built on
/// this thread since the last call (PR #32 round 3).
#[cfg(test)]
pub(crate) fn take_doc_ordinal_layouts_for_test() -> (u64, u64) {
    DOC_ORDINALS_LAYOUTS.with(|cell| cell.replace((0, 0)))
}

/// Test hook: values ranked for composite sources on this thread since the
/// last call.
#[cfg(test)]
pub(crate) fn take_ranked_values_for_test() -> u64 {
    RANKED_VALUES.with(|cell| cell.replace(0))
}

/// Test hook (O3-b.0): live candidate documents counted on this thread
/// since the last call.
#[cfg(test)]
pub(crate) fn take_candidate_docs_for_test() -> u64 {
    CANDIDATE_DOCS.with(|cell| cell.replace(0))
}

/// Test hook (O3-b.0): values examined by [`source_keys`] on this thread
/// since the last call (completed calls only; see `SOURCE_KEYS_VALUES`).
#[cfg(test)]
pub(crate) fn take_source_keys_values_for_test() -> u64 {
    SOURCE_KEYS_VALUES.with(|cell| cell.replace(0))
}

/// Test hook (O3-b.0): documents examined by the bounded-page loop on
/// this thread since the last call (completed passes only).
#[cfg(test)]
pub(crate) fn take_composite_doc_loop_docs_for_test() -> u64 {
    COMPOSITE_DOC_LOOP_DOCS.with(|cell| cell.replace(0))
}

/// Test hook (O3-b.0): accumulated phase durations (nanoseconds) on this
/// thread since the last call, `(candidates, walk, source_keys,
/// doc_loop)`.
#[cfg(test)]
pub(crate) fn take_phase_ns_for_test() -> (u128, u128, u128, u128) {
    PHASE_NS.with(|cell| cell.replace((0, 0, 0, 0)))
}

#[cfg(test)]
fn record_candidate_docs(count: u64) {
    CANDIDATE_DOCS.with(|cell| cell.set(cell.get().saturating_add(count)));
}

#[cfg(test)]
fn record_source_keys_values(count: u64) {
    SOURCE_KEYS_VALUES.with(|cell| cell.set(cell.get().saturating_add(count)));
}

#[cfg(test)]
fn record_composite_doc_loop_docs(count: u64) {
    COMPOSITE_DOC_LOOP_DOCS.with(|cell| cell.set(cell.get().saturating_add(count)));
}

#[cfg(test)]
fn count_composite_doc_loop_doc(count: &mut u64) {
    *count = count.saturating_add(1);
}

#[cfg(test)]
fn record_candidates_ns(started: Instant) {
    PHASE_NS.with(|cell| {
        let (value, walk, source_keys, doc_loop) = cell.get();
        cell.set((
            value.saturating_add(started.elapsed().as_nanos()),
            walk,
            source_keys,
            doc_loop,
        ));
    });
}

#[cfg(test)]
fn record_walk_ns(started: Instant) {
    PHASE_NS.with(|cell| {
        let (candidates, value, source_keys, doc_loop) = cell.get();
        cell.set((
            candidates,
            value.saturating_add(started.elapsed().as_nanos()),
            source_keys,
            doc_loop,
        ));
    });
}

#[cfg(test)]
fn record_source_keys_ns(started: Instant) {
    PHASE_NS.with(|cell| {
        let (candidates, walk, value, doc_loop) = cell.get();
        cell.set((
            candidates,
            walk,
            value.saturating_add(started.elapsed().as_nanos()),
            doc_loop,
        ));
    });
}

#[cfg(test)]
fn record_doc_loop_ns(started: Instant) {
    PHASE_NS.with(|cell| {
        let (candidates, walk, source_keys, value) = cell.get();
        cell.set((
            candidates,
            walk,
            source_keys,
            value.saturating_add(started.elapsed().as_nanos()),
        ));
    });
}

fn override_mode() -> Option<bool> {
    #[cfg(test)]
    {
        DOC_VALUES_OVERRIDE.with(std::cell::Cell::get)
    }
    #[cfg(not(test))]
    {
        None
    }
}

fn record_served() {
    metrics::counter!("surch_aggs_doc_values_total").increment(1);
    #[cfg(test)]
    DOC_VALUES_SERVED.with(|cell| cell.set(cell.get() + 1));
}

/// PR #33: one request answered by the whole-index shortcut
/// ([`super::whole_index_shortcut_score`]) instead of hydrating the whole
/// index for hits.
fn record_shortcut_served() {
    metrics::counter!("surch_aggs_doc_values_shortcut_total").increment(1);
    #[cfg(test)]
    WHOLE_INDEX_SHORTCUT_SERVED.with(|cell| cell.set(cell.get() + 1));
}

/// Where an aggregated field's values are read from: the sub-field column
/// (`None`) or the term dictionary of a top-level field (`Some(kind)`).
type DocValuesSource = Option<DocValueKind>;

fn doc_values_source(reader: &IndexReader<'_>, field: &str) -> Option<DocValuesSource> {
    // Fix3 P1 (relecture fix2) : meme priorite litterale que
    // `resolve_field` — si le champ vise se resout `object` (cle
    // litterale masquant le multi-champ, ou sous-champ objet), la
    // colonne du multi-champ ne doit pas etre servie pour ce champ :
    // declin vers le chemin general, qui rend zero bucket comme
    // `size: 10`.
    if term_field_is_object(reader.mapping(), field) {
        return None;
    }
    if field.contains('.') {
        // The general path's matched projections: only dotted paths are sub-fields;
        // without a column the general path reads the parent `_source`.
        return reader.has_subfield_column(field).then_some(None);
    }
    reader.doc_value_kind(field).map(Some)
}

fn agg_fields(spec: &AggSpec) -> Vec<&str> {
    match spec {
        AggSpec::Terms { field, .. }
        | AggSpec::DateHistogram { field, .. }
        | AggSpec::Cardinality { field } => vec![field.as_str()],
        AggSpec::Composite { sources, .. } => sources.iter().map(source_field).collect(),
    }
}

fn source_field(source: &CompositeSource) -> &str {
    match &source.kind {
        CompositeSourceKind::Terms { field } | CompositeSourceKind::DateHistogram { field, .. } => {
            field
        }
    }
}

/// Search with aggregations over one index, served without hydrating
/// every matched `_source`: `size: 0` requests (the deces-backend `/agg`
/// shape), and `size > 0` requests whose query matches every document
/// with one constant score under the default `_score` sort (the hit
/// window is then the first matched ids, hydrated only for the page —
/// the general path materialised the whole index for such a request).
/// `constant_score` / `scoring_enabled` are the ones
/// [`super::run_search_paths`] computed for the request. When it declines
/// after resolving the query's candidate set, that set is left in
/// `resolved` for the general path to reuse (no second resolution).
pub(super) fn run_doc_values_aggregations(
    state: &AppState,
    indices: &[String],
    request: &SearchRequest,
    constant_score: Option<f64>,
    scoring_enabled: bool,
    started_at: Instant,
    resolved: &mut Option<super::ResolvedCandidates>,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    let forced = match override_mode() {
        Some(false) => return Ok(None),
        Some(true) => true,
        None => false,
    };
    if indices.len() != 1 || request.aggs.is_empty() {
        return Ok(None);
    }
    let index = indices[0].as_str();
    let query = request.query.as_ref();
    let min_score = request.min_score.filter(|_| scoring_enabled);
    let every_document = query.is_none_or(matches_every_document);
    // PR #33 (additive): main serves hits here only for a query whose
    // constant score it already priced (`constant_score.is_some()`), so a
    // whole-index wrapper the general path leaves to the scorer
    // (`bool.must[match_all]`, the deces-backend
    // `bool.must[function_score.query.bool.must[]]`) hydrated the whole
    // index to compute a score it could have known. The shortcut prices
    // exactly those shapes ([`super::whole_index_shortcut_score`], which
    // declines every other query and needs hits, the default `_score`
    // order and no highlight), so the gate below serves them and
    // every other request keeps main's decision. A REQUEST-LEVEL
    // `min_score` does not decline it (round 5): the price is ONE constant
    // for every live document, and the general path retains each document
    // whose score is not below the minimum, so either every live document
    // passes (`c >= min_score`) or none does — the same
    // [`below_min_score`] comparison on the same constant, applied below.
    // The deces-backend `buildRequest` always sends `"min_score": 0`, and
    // declining it hydrated the whole index for a score that cannot filter
    // anything. A `function_score.min_score`, declared INSIDE the query,
    // still declines in [`super::whole_index_shortcut_score`]. Main's own
    // price keeps priority whenever it exists, value included (review round
    // 4, P1): it multiplies the boosts top-down, which is not what Lucene's
    // rewrite folds, and the two differ on `function_score` chains around a
    // match-all — `boost: -0.0` keeps its sign there (`-0.0`), and
    // `1e20 * 1e20` around a `boost: 0` clause is `inf * 0`, i.e. `NaN`,
    // where the rewrite's `ConstantZero` scores `+0.0`. So the shortcut is
    // only consulted when main priced nothing, and the body below reads
    // `constant_score`, which then carries either price.
    let shortcut = if constant_score.is_none()
        && request.size != Some(0)
        && request.highlight.is_none()
        && is_default_score_sort(&request.sort)
    {
        query.and_then(super::whole_index_shortcut_score)
    } else {
        None
    };
    let shortcut_served = shortcut.is_some();
    let constant_score = constant_score.or(shortcut);
    // A request that returns hits is served here only when the hit order
    // needs no scoring pass: whole-index match, one constant score (so
    // every document ties and the page is the first matched ids in
    // internal order, as the general path's stable sort leaves them),
    // default `_score` sort, no highlight. Anything else keeps the
    // general path unchanged.
    if request.size != Some(0)
        && !(every_document
            && constant_score.is_some()
            && is_default_score_sort(&request.sort)
            && request.highlight.is_none())
    {
        return Ok(None);
    }
    // Terms429 lot 2a (architect review P1-1/P1-2): a root bool carrying
    // exact `term` exclusions migrates here when every clause and every
    // aggregated field is certified — resolved and counted under ONE
    // `with_materialized_terms_reader` guard. Any other shape keeps the
    // historical routes below untouched (`resolved` is never set: the
    // intermediate candidates of a declined migration are abandoned).
    if request.size == Some(0) && min_score.is_none_or(|min| (min as f32) <= 0.0) {
        if let Some((positives, exclusions)) = query.and_then(mustnot_plan) {
            return run_mustnot_doc_values(
                state,
                index,
                request,
                &positives,
                &exclusions,
                forced,
                started_at,
            );
        }
    }
    let ctx = CandidateCtx::new(state, index);
    if !every_document && !query.is_some_and(|query| candidate_set_is_exact(query, &ctx)) {
        return Ok(None);
    }
    let score_each = min_score.is_some() && constant_score.is_none();
    if score_each && query.is_some_and(|query| scoring_needs_source(query, &ctx)) {
        return Ok(None);
    }
    // A source-independent score is a sum of non-negative terms (boosts
    // are parsed `>= 0`, BM25 weights and fuzzy similarities are clamped
    // `>= 0`), so `min_score <= 0` (deces-backend `/agg` with criteria
    // sends `0`) filters nothing: no per-document scoring then.
    let min_score = min_score.filter(|min| !(score_each && (*min as f32) <= 0.0));

    // Field sources and index coverage first (cheap, before resolving).
    let servable = state.with_search_reader(index, |reader| {
        let Some(reader) = reader else {
            return false;
        };
        reader.published_index_is_complete()
            && request.aggs.iter().all(|(_, spec)| {
                if matches!(spec, AggSpec::Composite { sources, .. }
                    if sources.is_empty() || sources.len() > MAX_COMPOSITE_SOURCES)
                {
                    return false;
                }
                agg_fields(spec)
                    .into_iter()
                    .all(|field| doc_values_source(&reader, field).is_some())
            })
    });
    if !servable {
        return Ok(None);
    }

    // Candidate ids (internal), `None` = every live document.
    let snapshot = min_score.and_then(|_| state.scoring_postings_snapshot(index));
    let candidates: Option<Candidates> = match query {
        Some(query) if !every_document => {
            // O3-b.0: time only the resolver call (see `PHASE_NS` for
            // which outcomes contribute); binding its result first
            // keeps `?` and the early returns below outside the
            // timed interval.
            #[cfg(test)]
            let candidates_started = Instant::now();
            let resolved_candidates = posting_candidates(&ctx, query, None);
            #[cfg(test)]
            record_candidates_ns(candidates_started);
            let Some(candidates) = resolved_candidates? else {
                return Ok(None);
            };
            if !candidates.exact {
                *resolved = Some((candidates, ctx.exact_prefix_terms.borrow().clone()));
                return Ok(None);
            }
            Some(candidates)
        }
        _ => None,
    };

    let served = state.with_search_reader(
        index,
        |reader| -> Result<Option<SearchResponse>, OpenSearchError> {
            let Some(reader) = reader else {
                return Ok(None);
            };
            if !reader.published_index_is_complete() {
                return Ok(None);
            }
            let mut sources: BTreeMap<&str, DocValuesSource> = BTreeMap::new();
            let mut from_postings = BTreeSet::new();
            for (_, spec) in &request.aggs {
                for field in agg_fields(spec) {
                    let Some(source) = doc_values_source(&reader, field) else {
                        return Ok(None);
                    };
                    if source.is_none()
                        && matches!(spec, AggSpec::Terms { .. } | AggSpec::Cardinality { .. })
                    {
                        match reader.every_value(field) {
                            EveryValue::Column => {}
                            EveryValue::Postings => {
                                from_postings.insert(field);
                            }
                            EveryValue::Source => return Ok(None),
                        }
                    }
                    sources.insert(field, source);
                }
            }
            let mut matched = match &candidates {
                None => reader.live_doc_bitset(),
                Some(candidates) => reader.live_bitset_of(candidates.ids.iter().copied()),
            };
            // Below the threshold the general path (hydrate the matched
            // documents, read their values) is cheaper — except when
            // every aggregated field has a write-time column: those
            // walks read segment columns over the matched set only, and
            // declining them used to cost a whole-index projection map.
            // Above the threshold this path runs exactly as on main.
            let all_subfield_columns = sources.values().all(|source| source.is_none());
            let small = matched.count() <= DOC_VALUES_MIN_MATCHED;
            if !forced && !all_subfield_columns && small {
                return Ok(None);
            }
            #[cfg(test)]
            record_candidate_docs(matched.count());

            // Check that the scorer can serve this request before warming lists.
            let scoring = if let (Some(_), None, Some(query)) = (min_score, constant_score, query) {
                let context = SearchScoringContext::new_prepared(
                    &reader,
                    query,
                    Some(&ctx.fuzzy_expansions.borrow()),
                    Some(&ctx.exact_prefix_terms.borrow()),
                    candidates.is_some()
                        && snapshot.is_some()
                        && snapshot == reader.scoring_postings_snapshot(),
                )?;
                // Each side reads the mapping independently. Confirm every
                // prefix resolved by the candidate path is scorable here.
                if !context.holds_exact_prefixes(query, &ctx) {
                    return Ok(None);
                }
                Some((query, context))
            } else {
                None
            };

            // Decide the route for every field before scoring changes the
            // selection and before any aggregation runs.
            let mut lists = BTreeMap::new();
            if candidates.is_some() || (min_score.is_some() && constant_score.is_none()) {
                let limit = list_build_max_docs();
                let buildable = from_postings
                    .iter()
                    .all(|field| reader.subfield_lists_servable(field, &matched, limit));
                let general_on_refusal = small && !forced && candidates.is_some();
                if !buildable && general_on_refusal {
                    return Ok(None);
                }
                // If any field declined, use what is already cached.
                let limit = if buildable { limit } else { 0 };
                for &field in &from_postings {
                    match reader.subfield_lists(field, &matched, limit)? {
                        Some(ready) => {
                            lists.insert(field, ready);
                        }
                        None if general_on_refusal => return Ok(None),
                        None => {}
                    }
                }
            }

            if let Some(min) = min_score {
                match (constant_score, scoring) {
                    (Some(constant), _) => {
                        // One constant for every live document: the general
                        // path's `retain(|doc| !below_min_score(doc.score,
                        // min))` keeps all of them when that constant is not
                        // below the minimum and none otherwise — the same
                        // comparison on the same value, whether the constant
                        // is main's price or the PR #33 shortcut's (round 5:
                        // a top-level `min_score` no longer declines the
                        // shortcut, and the empty set still counts and
                        // aggregates as the general path does).
                        if below_min_score(constant, min) {
                            matched = DocBitSet::with_len(matched.len());
                        }
                    }
                    (None, Some((query, mut scoring_context))) => {
                        let ids: Vec<u32> = matched.iter().collect();
                        scoring_context.prepare_batch(query, &ids);
                        let mut kept = DocBitSet::with_len(matched.len());
                        for (slot, &id) in ids.iter().enumerate() {
                            scoring_context.set_batch_slot(&ids, slot)?;
                            let score = score_for_query(query, id, &scoring_context, None)?;
                            if !below_min_score(score, min) {
                                kept.insert(id);
                            }
                        }
                        matched = kept;
                    }
                    (None, None) => {}
                }
            }

            // Every document the index holds is matched: a top-level field's
            // per-value counts are its terms' document frequencies.
            let scope = Scope {
                matched: &matched,
                whole_index: candidates.is_none()
                    && reader.index_covers_live_documents()
                    && !matched.is_empty()
                    && matched.count() == reader.index_live_doc_count(),
                walks: FieldWalks::for_request(request, &from_postings),
                from_postings,
                lists,
            };
            let mapping = reader.mapping();
            let mut results: Vec<(String, AggResult)> = Vec::with_capacity(request.aggs.len());
            for (name, spec) in &request.aggs {
                Stage::Aggregation.check()?;
                // Round-4 P0-1: a failed read of an aggregated field's
                // postings propagates as the 500 out of this path —
                // never a partial bucket with 200, and never the
                // general `_source` hydration as a retry (the caller
                // propagates the error the same way).
                let Some(result) = aggregate(&reader, spec, &sources, &scope, mapping)? else {
                    return Ok(None);
                };
                results.push((name.clone(), result));
            }

            let total = matched.count();
            // Hits (size > 0 gate above): every matched document carries
            // the same constant score, so the general path's stable
            // `_score` sort leaves them in matched (internal id) order
            // and only the `[from, from+size)` window is hydrated.
            let hits = if request.size == Some(0) {
                Vec::new()
            } else {
                let from = usize::try_from(request.from.unwrap_or(0)).unwrap_or(usize::MAX);
                let size = usize::try_from(request.size.unwrap_or(10)).unwrap_or(usize::MAX);
                let score = match (scoring_enabled, constant_score) {
                    (true, score) => score,
                    (false, _) => None,
                };
                let ids: Vec<u32> = matched.iter().skip(from).take(size).collect();
                reader
                    .documents_by_internal_ids(&ids)
                    .iter()
                    .map(|doc| {
                        build_hit(
                            doc,
                            request.source.as_ref(),
                            score,
                            request.highlight.as_ref(),
                            request.query.as_ref(),
                        )
                    })
                    .collect()
            };
            let mut response = build_search_response_with_total(
                hits,
                resolve_total_hits(total, request.track_total_hits.as_ref()),
                started_at.elapsed().as_millis() as u64,
            );
            // As the general path: `max_score` over the whole matched
            // set (here the constant score), `null` when scoring is off
            // or nothing matched; `size: 0` keeps `null`.
            response.hits.max_score = match (scoring_enabled, constant_score, total) {
                (true, Some(score), total) if total > 0 && request.size != Some(0) => Some(score),
                _ => None,
            };
            response.aggregations = Some(AggregationResults(results));
            #[cfg(test)]
            super::terms_finish_phase_for_test(super::TermsFinishPhase::LastTermsPostSort);
            // Design revision D5 (re-review): the last checkpoint
            // arbitrates AFTER the response is fully assembled (hits
            // hydration included), immediately before any served
            // counter moves, and the active cause is re-verified just
            // before the increment — a cancellation winning after the
            // checkpoint's cause read still serves nothing.
            Stage::Aggregation.check()?;
            if let Some(Err(cause)) = ExecutionContext::check_active() {
                return Err(OpenSearchError::from(cause));
            }
            record_served();
            if shortcut_served {
                record_shortcut_served();
            }
            Ok(Some(response))
        },
    );
    let served = served?;
    if served.is_none() {
        *resolved =
            candidates.map(|candidates| (candidates, ctx.exact_prefix_terms.borrow().clone()));
    }
    Ok(served)
}

/// `(field, value)` term clauses extracted from one bool (lot 2a plan).
type TermClauses<'q> = Vec<(&'q str, &'q str)>;

/// Terms429 lot 2a: the certified clause shape of a root bool carrying
/// `must_not` exclusions — positives (`must`/`filter`) and exclusions as
/// `(field, value)` term clauses resolvable exactly from the postings of
/// the SAME reader that counts. `None` declines the whole migration to
/// the general path: a `should` clause (first increment, clean §4.1), a
/// non-`term` clause anywhere, or a blank value (the postings hold no
/// blank term while a keyword `_source` check would match one — the
/// asymmetry must never be subtracted nor intersected). The clause
/// FIELDS' certification (`doc_value_kind == String`) happens under
/// the reader guard in [`run_mustnot_doc_values`], not here.
fn mustnot_plan(query: &SearchQuery) -> Option<(TermClauses<'_>, TermClauses<'_>)> {
    let SearchQuery::Bool {
        must,
        filter,
        should,
        must_not,
        ..
    } = query
    else {
        return None;
    };
    if must_not.is_empty() || !should.is_empty() {
        return None;
    }
    fn term_clause(clause: &SearchQuery) -> Option<Option<(&str, &str)>> {
        match clause {
            SearchQuery::Term { field, value } if !value.trim().is_empty() => {
                Some(Some((field.as_str(), value.as_str())))
            }
            SearchQuery::MatchAll { .. } => Some(None),
            _ => None,
        }
    }
    let mut positives = Vec::new();
    for clause in must.iter().chain(filter.iter()) {
        positives.push(term_clause(clause)?);
    }
    let mut exclusions = Vec::new();
    for clause in must_not {
        match term_clause(clause)? {
            Some(term) => exclusions.push(term),
            // A `match_all` exclusion removes every document: certified
            // by construction, but it is not a term read — decline.
            None => return None,
        }
    }
    Some((positives.into_iter().flatten().collect(), exclusions))
}

/// Terms429 lot 2a (architect review P1-1): resolve the certified
/// positives and exclusions and count the aggregations under ONE
/// [`AppState::with_materialized_terms_reader`] guard — the same
/// `IndexReader` builds the live mask, subtracts the exclusions and
/// walks the aggregated fields, so a concurrent publication answers
/// entirely from one generation or retries. No `CandidateCtx`/
/// `AppState` callback runs inside the guard. Declines (`Ok(None)`,
/// intermediate candidates abandoned, `resolved` untouched) when a
/// retry round is exhausted, the index is missing or incomplete, or
/// any aggregated field is not a certified top-level keyword
/// (`doc_value_kind == Some(String)` — P1-2: dotted sub-fields wait
/// for lot 2b, every other proof declines). A failed postings read
/// propagates as the typed 500 (`term_read_error`), never a partial
/// 200; cancellation checkpoints precede every clause read.
///
/// Review P1-1: every selection clause (positive AND exclusion) is
/// certified under this same guard, with the aggregated field's
/// discipline: top-level (no dot) and `doc_value_kind == String`.
/// That proof is what makes the postings resolution of a `term`
/// equal the general path's `_source` predicate — one verbatim term
/// per string value, no object serialisation, no analysis split, no
/// prefix side table. Any clause field without that proof (object,
/// text, integer, unmapped, sub-field, or values that are not all
/// strings) declines the whole migration.
///
/// Review P1-2 (F17): a sort clause on a dotted field with a
/// write-time column also declines. At `size: 0` hits are empty, so
/// sort order is unobservable here — but the general path validates
/// every segment's column for such a sort above the small-set gate,
/// and an unreadable column there is a 500 this path would turn
/// into a partial 200. Sorts needing no column (top-level, `_score`,
/// or dotted without a column, read from `_source` by the general
/// path) stay admitted.
fn run_mustnot_doc_values(
    state: &AppState,
    index: &str,
    request: &SearchRequest,
    positives: &[(&str, &str)],
    exclusions: &[(&str, &str)],
    forced: bool,
    started_at: Instant,
) -> Result<Option<SearchResponse>, OpenSearchError> {
    let served = state.with_materialized_terms_reader(index, |reader| {
        let Some(reader) = reader else {
            return Ok(None);
        };
        if !reader.published_index_is_complete() {
            return Ok(None);
        }
        let mut sources: BTreeMap<&str, DocValuesSource> = BTreeMap::new();
        for (_, spec) in &request.aggs {
            let field = match spec {
                AggSpec::Terms { field, .. } | AggSpec::Cardinality { field } => field.as_str(),
                // DateHistogram / Composite sources are lot 2b territory.
                _ => return Ok(None),
            };
            if field.contains('.') || reader.doc_value_kind(field) != Some(DocValueKind::String) {
                return Ok(None);
            }
            sources.insert(field, Some(DocValueKind::String));
        }
        // Review P1-1: certify every selection clause under this guard
        // with the aggregated field's discipline, before resolving any
        // of them. A single non-certifiable clause field (object,
        // text, integer, unmapped, sub-field, non-string values)
        // declines the whole migration to the general path.
        for &(field, _) in positives.iter().chain(exclusions.iter()) {
            if field.contains('.') || reader.doc_value_kind(field) != Some(DocValueKind::String) {
                return Ok(None);
            }
        }
        // Review P1-2: a sort requiring a sub-field column declines —
        // the general path's all-segment column validation (F17) is
        // not preserved by this `size: 0` route.
        for clause in &request.sort {
            if clause.field != "_score"
                && clause.field.contains('.')
                && reader.has_subfield_column(&clause.field)
            {
                return Ok(None);
            }
        }
        let mut matched = reader.live_doc_bitset();
        for &(field, value) in positives {
            Stage::Expansion.check()?;
            let ids = reader
                .candidate_term_hits(field, value, None, None)
                .map_err(|error| term_read_error(index, field, value, error))?;
            matched.intersect_with(&reader.live_bitset_of(ids));
        }
        for &(field, value) in exclusions {
            Stage::Expansion.check()?;
            let ids = reader
                .candidate_term_hits(field, value, None, None)
                .map_err(|error| term_read_error(index, field, value, error))?;
            matched.difference_with(&reader.live_bitset_of(ids));
        }
        // The historical small-set gate, unchanged: at or below the
        // threshold the general path answers (same response, other route).
        if !forced && matched.count() <= DOC_VALUES_MIN_MATCHED {
            return Ok(None);
        }
        #[cfg(test)]
        record_candidate_docs(matched.count());
        let no_postings: BTreeSet<&str> = BTreeSet::new();
        let scope = Scope {
            matched: &matched,
            // A filtered selection is never the whole-index shortcut,
            // even when an exclusion turned out inactive (clean §4.3).
            whole_index: false,
            walks: FieldWalks::for_request(request, &no_postings),
            from_postings: no_postings,
            lists: BTreeMap::new(),
        };
        let mapping = reader.mapping();
        let mut results: Vec<(String, AggResult)> = Vec::with_capacity(request.aggs.len());
        for (name, spec) in &request.aggs {
            Stage::Aggregation.check()?;
            let Some(result) = aggregate(&reader, spec, &sources, &scope, mapping)? else {
                return Ok(None);
            };
            results.push((name.clone(), result));
        }
        let total = matched.count();
        let mut response = build_search_response_with_total(
            Vec::new(),
            resolve_total_hits(total, request.track_total_hits.as_ref()),
            started_at.elapsed().as_millis() as u64,
        );
        response.aggregations = Some(AggregationResults(results));
        #[cfg(test)]
        super::terms_finish_phase_for_test(super::TermsFinishPhase::LastTermsPostSort);
        // Design revision D5 (re-review): same last checkpoint as the
        // historical branch — after full assembly, immediately before
        // the counter, with the active cause re-verified.
        Stage::Aggregation.check()?;
        if let Some(Err(cause)) = ExecutionContext::check_active() {
            return Err(OpenSearchError::from(cause));
        }
        record_served();
        Ok(Some(response))
    });
    match served {
        // Every retry round lost its race: decline cleanly — the
        // general path re-resolves from scratch on a fresh view.
        None => Ok(None),
        Some(served) => served,
    }
}

/// The matched documents of one request.
struct Scope<'m> {
    matched: &'m DocBitSet,
    /// `matched` is every document the index holds (checked against
    /// `IndexReader::index_covers_live_documents` upstream).
    whole_index: bool,
    /// Shared walks for readers that use the same values of a field.
    walks: FieldWalks<'m>,
    from_postings: BTreeSet<&'m str>,
    lists: BTreeMap<&'m str, SubfieldLists<'m>>,
}

/// Per-document composite ordinals (ordinal plus one, `0` = no value),
/// in one of two layouts chosen by matched-set size and density
/// (PR #32 round 3): `Dense` is indexed directly by doc id — O(1) per
/// visit, exactly main's access pattern, used for matched sets above
/// [`DOC_VALUES_MIN_MATCHED`] that cover at least half of the
/// index-wide range; `Compact` is aligned with the ascending matched
/// ids — one entry per matched document, used for small sets (at most
/// `DOC_VALUES_MIN_MATCHED`) and for large sparse ones, where a dense
/// array would cost O(index) per source for O(matched) results.
#[derive(Clone)]
enum DocOrdinals {
    Dense(Vec<u32>),
    Compact(Vec<u32>),
}

impl DocOrdinals {
    /// The ordinal plus one stored for `doc`, the `slot`-th matched
    /// document (ascending) and `doc` itself — the layout decides
    /// which coordinate indexes it. `0` when out of range.
    fn at(&self, doc: u32, slot: usize) -> u32 {
        match self {
            DocOrdinals::Dense(by_doc) => by_doc.get(doc as usize).copied().unwrap_or(0),
            DocOrdinals::Compact(by_slot) => by_slot.get(slot).copied().unwrap_or(0),
        }
    }
}

/// The values of one field over the matched documents: per ordinal value
/// its document count and, for a composite source, each MATCHED
/// document's ordinal plus one (`0` = no value) in the layout
/// [`DocOrdinals`] selects for the set's size. Clones share the
/// buffers.
#[derive(Clone)]
struct FieldWalk {
    values: Rc<Vec<Value>>,
    counts: Rc<Vec<u64>>,
    doc_ordinals: Option<Rc<DocOrdinals>>,
}

impl FieldWalk {
    /// Heap bytes of the value and count tables, string bytes included
    /// (the per-document ordinals have their own bound).
    fn memo_bytes(&self) -> usize {
        let strings: usize = self
            .values
            .iter()
            .map(|value| match value {
                Value::String(text) => text.capacity(),
                _ => 0,
            })
            .sum();
        self.values.capacity() * std::mem::size_of::<Value>()
            + strings
            + self.counts.capacity() * std::mem::size_of::<u64>()
    }

    fn without_ordinals(&self) -> Self {
        Self {
            values: Rc::clone(&self.values),
            counts: Rc::clone(&self.counts),
            doc_ordinals: None,
        }
    }
}

/// Aggregations of the request still to read one field.
#[derive(Clone, Copy, Default)]
struct FieldReads {
    total: usize,
    /// Among them, composite sources (they need per-document ordinals).
    composite: usize,
}

/// Per-request memo of [`FieldWalk`]s.
///
/// A walk stays in the memo only while a later aggregation of the request
/// reads its field, and keeps its per-document ordinals ([`DocOrdinals`]:
/// one `u32` per matched document for a small set, or per index
/// document (main's dense layout) for a large one) only while a later
/// composite source
/// reads it. The ordinal arrays alive at once never exceed the
/// unmemoised path's peak (one
/// per source of the composite being counted): at most
/// `max_kept_ordinals` (the largest composite's source count) are kept
/// between aggregations, and those of fields a composite does not read are
/// dropped before it counts. A field over the budget is walked again.
/// The value tables kept (all fields) stay within [`MEMO_MAX_BYTES`].
/// The bound is per request: concurrent requests each hold their own
/// arrays, as the unmemoised path already did.
struct FieldWalks<'r> {
    left: RefCell<BTreeMap<&'r str, FieldReads>>,
    done: RefCell<BTreeMap<&'r str, FieldWalk>>,
    max_kept_ordinals: usize,
}

impl<'r> FieldWalks<'r> {
    fn for_request(request: &'r SearchRequest, from_postings: &BTreeSet<&str>) -> Self {
        let mut left: BTreeMap<&'r str, FieldReads> = BTreeMap::new();
        let mut max_kept_ordinals = 0;
        for (_, spec) in &request.aggs {
            match spec {
                AggSpec::Terms { field, .. } | AggSpec::Cardinality { field }
                    if from_postings.contains(field.as_str()) => {}
                AggSpec::Terms { field, .. }
                | AggSpec::DateHistogram { field, .. }
                | AggSpec::Cardinality { field } => {
                    left.entry(field.as_str()).or_default().total += 1;
                }
                AggSpec::Composite { sources, .. } => {
                    // Review P2: a composite over more sources than the
                    // doc-values path counts never uses the memo's
                    // ordinals; the budget stays within the path's bound.
                    max_kept_ordinals =
                        max_kept_ordinals.max(sources.len().min(MAX_COMPOSITE_SOURCES));
                    for source in sources {
                        let reads = left.entry(source_field(source)).or_default();
                        reads.total += 1;
                        reads.composite += 1;
                    }
                }
            }
        }
        Self {
            left: RefCell::new(left),
            done: RefCell::new(BTreeMap::new()),
            max_kept_ordinals,
        }
    }

    /// Distinct values held by the memo, all fields together.
    fn kept_bytes(&self) -> usize {
        self.done.borrow().values().map(FieldWalk::memo_bytes).sum()
    }

    /// Ordinal arrays held by the memo.
    fn kept_ordinals(&self) -> usize {
        self.done
            .borrow()
            .values()
            .filter(|walk| walk.doc_ordinals.is_some())
            .count()
    }

    /// Before a composite over `fields` counts: drop the kept ordinals of
    /// every other field (walked again by a later composite if needed).
    fn release_ordinals_except(&self, fields: &[&str]) {
        for (field, walk) in self.done.borrow_mut().iter_mut() {
            if !fields.contains(field) {
                walk.doc_ordinals = None;
            }
        }
    }
}

/// Per ordinal value of `field` over the matched documents, with its
/// document count (and the per-document ordinals for a composite source),
/// walked once per request within the memo budget of [`FieldWalks`].
/// `Err` is a failed postings read of the aggregated field (round-4
/// P0-1): the caller answers the 500, never a partial bucket and never
/// a `_source` retry after the error.
fn field_walk<'s>(
    reader: &IndexReader<'_>,
    field: &'s str,
    source: DocValuesSource,
    scope: &Scope<'s>,
    composite: bool,
) -> Result<Option<FieldWalk>, OpenSearchError> {
    let walks = &scope.walks;
    let left = {
        let mut all = walks.left.borrow_mut();
        let reads = all.entry(field).or_default();
        reads.total = reads.total.saturating_sub(1);
        if composite {
            reads.composite = reads.composite.saturating_sub(1);
        }
        *reads
    };
    let memo = walks.done.borrow_mut().remove(field);
    let walk = match memo {
        Some(walk) if !composite || walk.doc_ordinals.is_some() => walk,
        _ => {
            let ordinals = composite
                || (left.composite > 0 && walks.kept_ordinals() < walks.max_kept_ordinals);
            let Some(walk) = walk_field(reader, field, source, scope, ordinals)? else {
                return Ok(None);
            };
            walk
        }
    };
    let budget = memo_max_bytes();
    // A budget of 0 keeps nothing, even an empty walk.
    let fits = budget > 0 && walks.kept_bytes() + walk.memo_bytes() <= budget;
    #[cfg(test)]
    if left.total > 0 {
        MEMO_ADMISSIONS.with(|cell| {
            let (kept, refused) = cell.get();
            cell.set(if fits {
                (kept + 1, refused)
            } else {
                (kept, refused + 1)
            });
        });
    }
    if left.total > 0 && fits {
        let keep_ordinals = walk.doc_ordinals.is_some()
            && left.composite > 0
            && walks.kept_ordinals() < walks.max_kept_ordinals;
        let kept = if keep_ordinals {
            walk.clone()
        } else {
            walk.without_ordinals()
        };
        walks.done.borrow_mut().insert(field, kept);
    }
    Ok(Some(walk))
}

fn walk_field(
    reader: &IndexReader<'_>,
    field: &str,
    source: DocValuesSource,
    scope: &Scope<'_>,
    with_ordinals: bool,
) -> Result<Option<FieldWalk>, OpenSearchError> {
    let matched = scope.matched;
    if matched.is_empty() {
        // Nothing to count (e.g. every candidate under `min_score`): the
        // `_source` path sees no document either.
        return Ok(Some(FieldWalk {
            values: Rc::new(Vec::new()),
            counts: Rc::new(Vec::new()),
            doc_ordinals: with_ordinals.then(|| Rc::new(DocOrdinals::Compact(Vec::new()))),
        }));
    }
    if let (true, false, Some(kind)) = (scope.whole_index, with_ordinals, source) {
        if let Some((values, counts)) = reader.doc_value_frequencies(field, kind) {
            return Ok(Some(FieldWalk {
                values: Rc::new(values),
                counts: Rc::new(counts),
                doc_ordinals: None,
            }));
        }
    }
    let mut counts: Vec<u64> = Vec::new();
    // Per-document ordinals (PR #32 round 3), layout by matched-set
    // size and density: large dense sets (more than
    // `DOC_VALUES_MIN_MATCHED` matched documents covering at least
    // half of `matched.len()`) keep main's dense array indexed
    // directly by doc id — O(1) per visit, no temporary matched-id
    // vector and no per-visit search, exactly main's pattern. Small
    // and large sparse sets keep one entry per matched
    // document, filled by a synchronized walk of the ascending
    // matched ids against the visits (the sub-field column walk
    // visits in ascending order): the cursor advances monotonically,
    // with no matched-id vector and no binary search. The
    // term-dictionary walk visits grouped by term — out of doc
    // order — so the first backwards visit switches the filler to
    // O(1) ranking by bitset prefix popcounts (8 bytes per 64 slots,
    // built once for the walk), still without a matched-id vector.
    let dense = with_ordinals
        && matched.count() > DOC_VALUES_MIN_MATCHED
        && u64::from(matched.len()) <= matched.count().saturating_mul(2);
    #[cfg(test)]
    if with_ordinals {
        DOC_ORDINALS_LAYOUTS.with(|cell| {
            let (dense_count, compact_count) = cell.get();
            cell.set(if dense {
                (dense_count + 1, compact_count)
            } else {
                (dense_count, compact_count + 1)
            });
        });
    }
    let mut ordinals_buf: Option<Vec<u32>> = with_ordinals.then(|| {
        if dense {
            vec![0u32; matched.len() as usize]
        } else {
            vec![0u32; matched.count() as usize]
        }
    });
    let mut cursor = matched.iter().peekable();
    let mut cursor_slot = 0_usize;
    let mut last_doc: Option<u32> = None;
    let mut prefix_counts: Option<Vec<u64>> = None;
    #[cfg(test)]
    let walk_started = Instant::now();
    let Some(values) = reader.for_each_doc_value(field, source, matched, |doc, ordinal| {
        let slot = ordinal as usize;
        if slot >= counts.len() {
            counts.resize(slot + 1, 0);
        }
        counts[slot] += 1;
        if let Some(buf) = ordinals_buf.as_mut() {
            if dense {
                buf[doc as usize] = ordinal + 1;
            } else if prefix_counts.is_some() {
                let slot = matched.rank_with_prefix(prefix_counts.as_ref().expect("built"), doc);
                buf[slot] = ordinal + 1;
            } else if last_doc == Some(doc) {
                // A repeated visit for the same document overwrites
                // the slot the synchronized walk just filled.
                if cursor_slot > 0 {
                    buf[cursor_slot - 1] = ordinal + 1;
                }
            } else if last_doc.is_some_and(|last| doc < last) {
                let prefix = matched.prefix_counts();
                let slot = matched.rank_with_prefix(&prefix, doc);
                buf[slot] = ordinal + 1;
                prefix_counts = Some(prefix);
            } else {
                while cursor.peek().is_some_and(|&next| next < doc) {
                    cursor.next();
                    cursor_slot += 1;
                }
                if cursor.peek() == Some(&doc) {
                    cursor.next();
                    buf[cursor_slot] = ordinal + 1;
                    cursor_slot += 1;
                }
            }
        }
        last_doc = Some(doc);
    })?
    else {
        return Ok(None);
    };
    #[cfg(test)]
    record_walk_ns(walk_started);
    counts.resize(values.len(), 0);
    Ok(Some(FieldWalk {
        values: Rc::new(values),
        counts: Rc::new(counts),
        doc_ordinals: ordinals_buf.map(|buf| {
            Rc::new(if dense {
                DocOrdinals::Dense(buf)
            } else {
                DocOrdinals::Compact(buf)
            })
        }),
    }))
}

/// The all-value counts for multivalued terms and cardinality stay
/// independent of the single-value walk used by composite.
fn every_value_walk<'s>(
    reader: &IndexReader<'_>,
    field: &'s str,
    source: DocValuesSource,
    scope: &Scope<'s>,
) -> Result<Option<FieldWalk>, OpenSearchError> {
    if scope.matched.is_empty() {
        return Ok(Some(FieldWalk {
            values: Rc::new(Vec::new()),
            counts: Rc::new(Vec::new()),
            doc_ordinals: None,
        }));
    }
    if let Some(lists) = scope.lists.get(field) {
        let counted = reader.listed_value_counts(field, lists, scope.matched)?;
        let (values, counts): (Vec<_>, Vec<_>) = counted
            .into_iter()
            .map(|(value, count)| (Value::String(value), count))
            .unzip();
        return Ok(Some(FieldWalk {
            values: Rc::new(values),
            counts: Rc::new(counts),
            doc_ordinals: None,
        }));
    }
    if scope.from_postings.contains(field) {
        walk_field(reader, field, Some(DocValueKind::String), scope, false)
    } else {
        field_walk(reader, field, source, scope, false)
    }
}

fn aggregate<'s>(
    reader: &IndexReader<'_>,
    spec: &'s AggSpec,
    sources: &BTreeMap<&str, DocValuesSource>,
    scope: &Scope<'s>,
    mapping: &IndexMapping,
) -> Result<Option<AggResult>, OpenSearchError> {
    let no_projections = SubfieldProjections::default();
    match spec {
        AggSpec::Terms { field, size } => {
            let Some(source) = sources.get(field.as_str()).copied() else {
                return Ok(None);
            };
            let Some(walk) = every_value_walk(reader, field, source, scope)? else {
                return Ok(None);
            };
            let mut by_key: BTreeMap<TermsKey, (Value, u64)> = BTreeMap::new();
            for (slot, (value, &count)) in walk.values.iter().zip(walk.counts.iter()).enumerate() {
                Stage::Aggregation.at(slot)?;
                if count > 0 {
                    record_terms_count(&mut by_key, value, count);
                }
            }
            // Design revision D5: the fallible finalizer propagates —
            // a refusal here declines nothing, it cancels the request.
            Ok(Some(finish_terms_aggregation(by_key, *size)?))
        }
        AggSpec::DateHistogram {
            field,
            calendar_interval,
            format,
        } => {
            let view = FieldValueView::new(field, Some(mapping), &no_projections);
            let field_format = view.date_format_or_default().to_owned();
            let Some(source) = sources.get(field.as_str()).copied() else {
                return Ok(None);
            };
            let Some(walk) = field_walk(reader, field, source, scope, false)? else {
                return Ok(None);
            };
            let mut by_bucket: BTreeMap<i64, u64> = BTreeMap::new();
            for (slot, (value, &count)) in walk.values.iter().zip(walk.counts.iter()).enumerate() {
                Stage::Aggregation.at(slot)?;
                if count == 0 {
                    continue;
                }
                if let Some(days) = date_value_epoch_days(value, &field_format) {
                    *by_bucket
                        .entry(round_days_to_interval(days, *calendar_interval))
                        .or_insert(0) += count;
                }
            }
            Ok(Some(finish_date_histogram_aggregation(
                &by_bucket,
                *calendar_interval,
                format.as_deref().unwrap_or(&field_format),
            )))
        }
        AggSpec::Cardinality { field } => {
            let Some(source) = sources.get(field.as_str()).copied() else {
                return Ok(None);
            };
            let Some(walk) = every_value_walk(reader, field, source, scope)? else {
                return Ok(None);
            };
            let distinct = if scope.from_postings.contains(field.as_str()) {
                // Each value comes once: no need to compare the strings.
                walk.counts
                    .iter()
                    .take_while(Stage::Aggregation.continuing())
                    .filter(|count| **count > 0)
                    .count()
            } else {
                walk.values
                    .iter()
                    .zip(walk.counts.iter())
                    .take_while(Stage::Aggregation.continuing())
                    .filter(|(value, count)| **count > 0 && !value.is_null())
                    .map(|(value, _)| TermsKey::from_value(value))
                    .collect::<BTreeSet<TermsKey>>()
                    .len()
            };
            Ok(Some(AggResult::Value {
                value: Value::from(distinct as u64),
            }))
        }
        AggSpec::Composite {
            sources: composite_sources,
            size,
            after,
        } => composite(
            reader,
            composite_sources,
            *size,
            after.as_ref(),
            sources,
            scope,
            mapping,
        ),
    }
}

/// One composite source read over the matched set: the distinct response
/// keys ordered by the composite key order (the source's contribution to
/// the sort), and per document the key rank plus one (`0` = the document
/// has no key for this source and is dropped, ES `missing_bucket:
/// false`). Ranks compare as small integers, so a composite key packs
/// into a `u128` whose integer order is the composite order.
struct SourceKeys {
    /// `(TermsKey, response value)` by rank (ascending `TermsKey`).
    keys: Vec<(TermsKey, Value)>,
    /// Ordinal -> rank plus one (`0`: no key, or no matched document).
    ordinal_keys: Vec<u32>,
    /// Per-document ordinal plus one (`0`: no value), in the layout
    /// the walk's matched-set size chose ([`DocOrdinals`]).
    doc_ordinals: Rc<DocOrdinals>,
}

impl SourceKeys {
    /// The matched document `doc` at ascending matched `slot`'s rank
    /// plus one, `0` when it has none.
    fn doc_key(&self, doc: u32, slot: usize) -> u32 {
        match self.doc_ordinals.at(doc, slot) {
            ordinal if ordinal != 0 => self.ordinal_keys[(ordinal - 1) as usize],
            _ => 0,
        }
    }
}

fn source_keys<'s>(
    reader: &IndexReader<'_>,
    source: &'s CompositeSource,
    doc_values: DocValuesSource,
    view: &FieldValueView<'_>,
    scope: &Scope<'s>,
) -> Result<Option<SourceKeys>, OpenSearchError> {
    let Some(walk) = field_walk(reader, source_field(source), doc_values, scope, true)? else {
        return Ok(None);
    };
    let Some(doc_ordinals) = walk.doc_ordinals.clone() else {
        return Ok(None);
    };
    let values = &walk.values;
    // Ordinal -> key id + 1 (`0`: no key, e.g. an unparsable date, or no
    // matched document). Two ordinals with the same key (dates of one
    // month) share a key id.
    // Key ids are then re-ranked by `TermsKey` order (the walk's ordinal
    // order is the column's, which need not be the composite order for
    // every value kind), so ranks compare in composite order.
    #[cfg(test)]
    let source_keys_started = Instant::now();
    let mut key_ids: BTreeMap<TermsKey, u32> = BTreeMap::new();
    let mut keys: Vec<(TermsKey, Value)> = Vec::new();
    let mut ordinal_keys: Vec<u32> = Vec::with_capacity(values.len());
    for (value, &count) in values.iter().zip(walk.counts.iter()) {
        Stage::Aggregation.at(ordinal_keys.len())?;
        if count == 0 {
            // F17 O3-a: no matched document carries this value, so none
            // looks its rank up. The entry keeps the ordinals aligned.
            ordinal_keys.push(0);
            continue;
        }
        let key = match &source.kind {
            CompositeSourceKind::Terms { .. } => {
                (!value.is_null()).then(|| (TermsKey::from_value(value), value.clone()))
            }
            CompositeSourceKind::DateHistogram {
                calendar_interval,
                format,
                ..
            } => date_value_epoch_days(value, view.date_format_or_default()).map(|days| {
                let millis = round_days_to_interval(days, *calendar_interval) * MILLIS_PER_DAY;
                let shown = match format {
                    Some(format) => Value::String(crate::es_json::format_es_date(millis, format)),
                    None => Value::from(millis),
                };
                (TermsKey::number(millis as f64), shown)
            }),
        };
        ordinal_keys.push(match key {
            None => 0,
            Some((key, shown)) => {
                #[cfg(test)]
                RANKED_VALUES.with(|cell| cell.set(cell.get() + 1));
                let next = keys.len() as u32;
                let id = *key_ids.entry(key.clone()).or_insert_with(|| {
                    keys.push((key, shown));
                    next
                });
                id + 1
            }
        });
    }
    let mut indexed: Vec<(usize, (TermsKey, Value))> = keys.into_iter().enumerate().collect();
    indexed.sort_by(|left, right| left.1 .0.cmp(&right.1 .0));
    let mut rank_of_id: Vec<u32> = vec![0; indexed.len()];
    let mut keys_by_rank: Vec<(TermsKey, Value)> = Vec::with_capacity(indexed.len());
    for (rank, (id, pair)) in indexed.into_iter().enumerate() {
        rank_of_id[id] = rank as u32;
        keys_by_rank.push(pair);
    }
    for ordinal_key in &mut ordinal_keys {
        if *ordinal_key != 0 {
            *ordinal_key = rank_of_id[(*ordinal_key - 1) as usize] + 1;
        }
    }
    #[cfg(test)]
    record_source_keys_ns(source_keys_started);
    #[cfg(test)]
    record_source_keys_values(values.len() as u64);
    Ok(Some(SourceKeys {
        keys: keys_by_rank,
        ordinal_keys,
        doc_ordinals,
    }))
}

fn composite<'s>(
    reader: &IndexReader<'_>,
    composite_sources: &'s [CompositeSource],
    size: usize,
    after: Option<&BTreeMap<String, Value>>,
    sources: &BTreeMap<&str, DocValuesSource>,
    scope: &Scope<'s>,
    mapping: &IndexMapping,
) -> Result<Option<AggResult>, OpenSearchError> {
    let matched = scope.matched;
    if composite_sources.is_empty() || composite_sources.len() > MAX_COMPOSITE_SOURCES {
        return Ok(None);
    }
    let no_projections = SubfieldProjections::default();
    let views: Vec<FieldValueView<'_>> = composite_sources
        .iter()
        .map(|source| FieldValueView::new(source_field(source), Some(mapping), &no_projections))
        .collect();
    if matched.is_empty() {
        return Ok(Some(finish_composite_aggregation(
            CompositeCounts::new(),
            composite_sources,
            &views,
            size,
            after,
        )));
    }
    let fields: Vec<&str> = composite_sources.iter().map(source_field).collect();
    scope.walks.release_ordinals_except(&fields);
    let mut per_source: Vec<SourceKeys> = Vec::with_capacity(composite_sources.len());
    for (source, view) in composite_sources.iter().zip(&views) {
        let Some(doc_values) = sources.get(source_field(source)).copied() else {
            return Ok(None);
        };
        let Some(keys) = source_keys(reader, source, doc_values, view, scope)? else {
            return Ok(None);
        };
        per_source.push(keys);
    }

    // Bounded page in one pass over the matched documents: a composite
    // key packs its per-source ranks into a `u128` (source 0 most
    // significant, at most [`MAX_COMPOSITE_SOURCES`] sources), so packed
    // integer order is the composite order. Only the `size` smallest
    // packed keys strictly greater than `after` are kept: the table
    // holds at most `size` counts and a max-heap tracks the current
    // greatest kept key (admission threshold). The threshold never
    // grows once the table is full, so a key refused or evicted
    // (greater than the threshold) can never be admitted later, and a
    // kept key was admitted at its first occurrence: every kept count
    // is exact. The `after` comparison runs on ranks: per source the
    // cursor key's rank (or its insertion point when the cursor value
    // is absent from the column) decides less/equal/greater at the
    // first source where the document key differs from the cursor.
    let after_terms = composite_after_terms(composite_sources, &views, after);
    let cursor_ranks: Vec<(usize, bool)> = match &after_terms {
        None => Vec::new(),
        Some(terms) => terms
            .iter()
            .zip(&per_source)
            .map(|(cursor_key, source)| {
                let rank = source.keys.partition_point(|(key, _)| key < cursor_key);
                let present = source
                    .keys
                    .get(rank)
                    .is_some_and(|(key, _)| key == cursor_key);
                (rank, present)
            })
            .collect(),
    };
    let has_cursor = after_terms.is_some();
    let mut table: PackedCounts =
        HashMap::with_capacity_and_hasher(size.min(4096), BuildHasherDefault::default());
    let mut heap: BinaryHeap<u128> = BinaryHeap::new();
    #[cfg(test)]
    let doc_loop_started = Instant::now();
    #[cfg(test)]
    let mut doc_loop_docs: u64 = 0;
    'docs: for (slot, doc) in matched.iter().enumerate() {
        Stage::Aggregation.at(slot)?;
        #[cfg(test)]
        count_composite_doc_loop_doc(&mut doc_loop_docs);
        let mut packed: u128 = 0;
        let mut greater = !has_cursor;
        for (position, source) in per_source.iter().enumerate() {
            let key = source.doc_key(doc, slot);
            if key == 0 {
                continue 'docs;
            }
            let rank = usize::try_from(key - 1).expect("rank fits usize");
            packed |= u128::try_from(rank).expect("rank fits u128") << (32 * (3 - position));
            if !greater {
                let (cursor_rank, present) = cursor_ranks[position];
                if rank < cursor_rank {
                    continue 'docs;
                }
                if rank > cursor_rank || !present {
                    greater = true;
                }
            }
        }
        if !greater || size == 0 {
            continue;
        }
        // The heap holds exactly the table's keys (one push per insert,
        // the evicted maximum is popped), so its top is the admission
        // threshold: a key above it is neither kept nor admittable, and
        // is refused without a hash lookup (the common case once the
        // page has filled with its smallest keys).
        if table.len() >= size {
            if let Some(&max) = heap.peek() {
                if packed > max {
                    continue;
                }
            }
        }
        if let Some(count) = table.get_mut(&packed) {
            *count += 1;
            continue;
        }
        if table.len() < size {
            table.insert(packed, 1);
            heap.push(packed);
            continue;
        }
        if let Some(&max) = heap.peek() {
            if packed < max {
                table.remove(&max);
                heap.pop();
                table.insert(packed, 1);
                heap.push(packed);
            }
        }
    }
    #[cfg(test)]
    record_doc_loop_ns(doc_loop_started);
    #[cfg(test)]
    record_composite_doc_loop_docs(doc_loop_docs);

    let mut counts: CompositeCounts = BTreeMap::new();
    for (packed, count) in table {
        let mut key = Vec::with_capacity(per_source.len());
        let mut shown = Vec::with_capacity(per_source.len());
        for (position, source) in per_source.iter().enumerate() {
            let rank = ((packed >> (32 * (3 - position))) & u128::from(u32::MAX)) as usize;
            let (terms_key, value) = &source.keys[rank];
            key.push(terms_key.clone());
            shown.push(value.clone());
        }
        counts.insert(key, (shown, count));
    }
    Ok(Some(finish_composite_aggregation(
        counts,
        composite_sources,
        &views,
        size,
        after,
    )))
}

#[cfg(test)]
#[path = "search_doc_values_aggs_tests.rs"]
mod search_doc_values_aggs_tests;
