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
//!   returns);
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
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::Rc;
use std::time::Instant;

use serde_json::Value;
use surch_index::mapping::IndexMapping;

use super::{
    below_min_score, build_search_response_with_total, candidate_set_is_exact,
    date_value_epoch_days, finish_composite_aggregation, finish_date_histogram_aggregation,
    finish_terms_aggregation, matches_every_document, posting_candidates, record_terms_count,
    resolve_total_hits, round_days_to_interval, score_for_query, scoring_needs_source, AggResult,
    AggSpec, AggregationResults, CandidateCtx, Candidates, CompositeCounts, CompositeSource,
    CompositeSourceKind, FieldValueView, OpenSearchError, ScoringArena, SearchRequest,
    SearchResponse, SearchScoringContext, SubfieldProjections, TermsKey, MILLIS_PER_DAY,
};
use crate::state::{AppState, DocBitSet, DocValueKind, IndexReader};

/// Up to this many matched documents the general path (hydrate + read
/// `_source`) is cheaper than walking a field's whole column / postings.
const DOC_VALUES_MIN_MATCHED: u64 = 2_048;

/// Composite sources served here (the tuple of per-source key ids is packed
/// in a `u128`).
const MAX_COMPOSITE_SOURCES: usize = 4;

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

/// Dense tuple-count table bound for a composite (`product of per-source key
/// counts`); above it the counts go to a hash map.
const MAX_DENSE_COMPOSITE_CELLS: usize = 1 << 22;

#[cfg(test)]
thread_local! {
    /// Test hooks: `Some(false)` disables this path (brute-force reference),
    /// `Some(true)` forces it even below [`DOC_VALUES_MIN_MATCHED`].
    static DOC_VALUES_OVERRIDE: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
    /// Number of requests this path answered on this thread.
    static DOC_VALUES_SERVED: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn set_doc_values_aggs_override_for_test(mode: Option<bool>) {
    DOC_VALUES_OVERRIDE.with(|cell| cell.set(mode));
}

#[cfg(test)]
pub(crate) fn take_doc_values_aggs_served_for_test() -> u64 {
    DOC_VALUES_SERVED.with(|cell| cell.replace(0))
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

/// Where an aggregated field's values are read from: the sub-field column
/// (`None`) or the term dictionary of a top-level field (`Some(kind)`).
type DocValuesSource = Option<DocValueKind>;

fn doc_values_source(reader: &IndexReader<'_>, field: &str) -> Option<DocValuesSource> {
    if field.contains('.') {
        // `collect_subfield_projections`: only dotted paths are sub-fields;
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

/// `size: 0` search with aggregations over one index, served without
/// hydrating `_source`. `constant_score` / `scoring_enabled` are the ones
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
    if indices.len() != 1 || request.aggs.is_empty() || request.size != Some(0) {
        return Ok(None);
    }
    let index = indices[0].as_str();
    let query = request.query.as_ref();
    let min_score = request.min_score.filter(|_| scoring_enabled);
    let every_document = query.is_none_or(matches_every_document);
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
        reader.index_covers_live_documents()
            && request.aggs.iter().all(|(_, spec)| {
                agg_fields(spec)
                    .into_iter()
                    .all(|field| doc_values_source(&reader, field).is_some())
            })
    });
    if !servable {
        return Ok(None);
    }

    // Candidate ids (internal), `None` = every live document.
    let candidates: Option<Candidates> = match query {
        Some(query) if !every_document => {
            let Some(candidates) = posting_candidates(&ctx, query, None)? else {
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
            if !reader.index_covers_live_documents() {
                return Ok(None);
            }
            let mut sources: BTreeMap<&str, DocValuesSource> = BTreeMap::new();
            for (_, spec) in &request.aggs {
                for field in agg_fields(spec) {
                    let Some(source) = doc_values_source(&reader, field) else {
                        return Ok(None);
                    };
                    sources.insert(field, source);
                }
            }
            let mut matched = match &candidates {
                None => reader.live_doc_bitset(),
                Some(candidates) => reader.live_bitset_of(candidates.ids.iter().copied()),
            };
            if !forced && matched.count() <= DOC_VALUES_MIN_MATCHED {
                return Ok(None);
            }

            if let Some(min) = min_score {
                match (constant_score, query) {
                    (Some(constant), _) => {
                        if below_min_score(constant, min) {
                            matched = DocBitSet::with_len(matched.len());
                        }
                    }
                    (None, Some(query)) => {
                        let ids: Vec<u32> = matched.iter().collect();
                        let mut arena = ScoringArena::default();
                        // P1-4: fallible — a failed exact-prefix read is the
                        // 500, propagated out of this path (no decline + retry).
                        let mut scoring_context = SearchScoringContext::new_prepared(
                            &reader,
                            query,
                            &mut arena,
                            Some(&ctx.fuzzy_expansions.borrow()),
                            Some(&ctx.exact_prefix_terms.borrow()),
                        )?;
                        // Link lot 2 (review F3): `ctx` and the reader each read the mapping;
                        // decline unless every prefix `ctx` declared exact is scorable here.
                        if !scoring_context.holds_exact_prefixes(query, &ctx) {
                            return Ok(None);
                        }
                        scoring_context.prepare_batch(query, &ids);
                        let mut kept = DocBitSet::with_len(matched.len());
                        for (slot, &id) in ids.iter().enumerate() {
                            scoring_context.set_batch_slot(slot);
                            let score = score_for_query(query, id, &scoring_context, None);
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
                    && !matched.is_empty()
                    && matched.count() == reader.index_live_doc_count(),
                walks: FieldWalks::for_request(request),
            };
            let mapping = reader.mapping();
            let mut results: Vec<(String, AggResult)> = Vec::with_capacity(request.aggs.len());
            for (name, spec) in &request.aggs {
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

            record_served();
            let total = matched.count();
            let mut response = build_search_response_with_total(
                Vec::new(),
                resolve_total_hits(total, request.track_total_hits.as_ref()),
                started_at.elapsed().as_millis() as u64,
            );
            response.hits.max_score = None;
            response.aggregations = Some(AggregationResults(results));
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

/// The matched documents of one request.
struct Scope<'m> {
    matched: &'m DocBitSet,
    /// `matched` is every document the index holds (checked against
    /// `IndexReader::index_covers_live_documents` upstream).
    whole_index: bool,
    /// One walk per field for the whole request (a composite source and a
    /// `cardinality` on the same field read it once).
    walks: FieldWalks<'m>,
}

/// The values of one field over the matched documents: per ordinal value
/// its document count and, for a composite source, each document's
/// ordinal plus one (`0` = no value). Clones share the buffers.
#[derive(Clone)]
struct FieldWalk {
    values: Rc<Vec<Value>>,
    counts: Rc<Vec<u64>>,
    doc_ordinals: Option<Rc<Vec<u32>>>,
}

impl FieldWalk {
    /// Heap bytes of the value and count tables, string bytes included
    /// (the dense ordinals have their own bound).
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
/// reads its field, and keeps its per-document ordinals (one dense `u32`
/// per index document) only while a later composite source reads it. The
/// dense arrays alive at once never exceed the unmemoised path's peak (one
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
    fn for_request(request: &'r SearchRequest) -> Self {
        let mut left: BTreeMap<&'r str, FieldReads> = BTreeMap::new();
        let mut max_kept_ordinals = 0;
        for (_, spec) in &request.aggs {
            match spec {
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

    /// Dense ordinal arrays held by the memo.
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
            doc_ordinals: with_ordinals.then(|| Rc::new(Vec::new())),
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
    let mut doc_ordinals = with_ordinals.then(|| vec![0u32; matched.len() as usize]);
    let Some(values) = reader.for_each_doc_value(field, source, matched, |doc, ordinal| {
        let slot = ordinal as usize;
        if slot >= counts.len() {
            counts.resize(slot + 1, 0);
        }
        counts[slot] += 1;
        if let Some(doc_ordinals) = doc_ordinals.as_mut() {
            doc_ordinals[doc as usize] = ordinal + 1;
        }
    })?
    else {
        return Ok(None);
    };
    counts.resize(values.len(), 0);
    Ok(Some(FieldWalk {
        values: Rc::new(values),
        counts: Rc::new(counts),
        doc_ordinals: doc_ordinals.map(Rc::new),
    }))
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
            let Some(walk) = field_walk(reader, field, source, scope, false)? else {
                return Ok(None);
            };
            let mut by_key: BTreeMap<TermsKey, (Value, u64)> = BTreeMap::new();
            for (value, &count) in walk.values.iter().zip(walk.counts.iter()) {
                if count > 0 {
                    record_terms_count(&mut by_key, value, count);
                }
            }
            Ok(Some(finish_terms_aggregation(by_key, *size)))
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
            for (value, &count) in walk.values.iter().zip(walk.counts.iter()) {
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
            let Some(walk) = field_walk(reader, field, source, scope, false)? else {
                return Ok(None);
            };
            let distinct: BTreeSet<TermsKey> = walk
                .values
                .iter()
                .zip(walk.counts.iter())
                .filter(|(value, count)| **count > 0 && !value.is_null())
                .map(|(value, _)| TermsKey::from_value(value))
                .collect();
            Ok(Some(AggResult::Value {
                value: Value::from(distinct.len() as u64),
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
/// keys and, per document, the key id plus one (`0` = the document has no
/// key for this source and is dropped, ES `missing_bucket: false`).
struct SourceKeys {
    keys: Vec<(TermsKey, Value)>,
    /// Ordinal -> key id plus one (`0`: no key).
    ordinal_keys: Vec<u32>,
    /// Per document, its ordinal plus one (`0`: no value).
    doc_ordinals: Rc<Vec<u32>>,
}

impl SourceKeys {
    /// The document's key id plus one, `0` when it has none.
    fn doc_key(&self, doc: u32) -> u32 {
        match self.doc_ordinals.get(doc as usize) {
            Some(&ordinal) if ordinal != 0 => self.ordinal_keys[(ordinal - 1) as usize],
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
    // Ordinal -> key id + 1 (`0`: no key, e.g. an unparsable date). Two
    // ordinals with the same key (dates of one month) share a key id.
    let mut key_ids: BTreeMap<TermsKey, u32> = BTreeMap::new();
    let mut keys: Vec<(TermsKey, Value)> = Vec::new();
    let mut ordinal_keys: Vec<u32> = Vec::with_capacity(values.len());
    for value in values.iter() {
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
                let next = keys.len() as u32;
                let id = *key_ids.entry(key.clone()).or_insert_with(|| {
                    keys.push((key, shown));
                    next
                });
                id + 1
            }
        });
    }
    Ok(Some(SourceKeys {
        keys,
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

    // Count each tuple of key ids: dense table when small, hash map else.
    let cells = per_source.iter().try_fold(1usize, |acc, source| {
        acc.checked_mul(source.keys.len().max(1))
    });
    let mut tuple_counts: Vec<(u128, u64)> = Vec::new();
    match cells {
        Some(cells) if cells <= MAX_DENSE_COMPOSITE_CELLS => {
            let mut dense = vec![0u64; cells];
            'docs: for doc in matched.iter() {
                let mut cell = 0usize;
                for source in &per_source {
                    let key = source.doc_key(doc);
                    if key == 0 {
                        continue 'docs;
                    }
                    cell = cell * source.keys.len() + (key - 1) as usize;
                }
                dense[cell] += 1;
            }
            for (mut cell, count) in dense.into_iter().enumerate() {
                if count == 0 {
                    continue;
                }
                let mut packed = 0u128;
                for (position, source) in per_source.iter().enumerate().rev() {
                    let width = source.keys.len();
                    packed |= ((cell % width) as u128) << (32 * position);
                    cell /= width;
                }
                tuple_counts.push((packed, count));
            }
        }
        _ => {
            let mut sparse: HashMap<u128, u64> = HashMap::new();
            'docs: for doc in matched.iter() {
                let mut packed = 0u128;
                for (position, source) in per_source.iter().enumerate() {
                    let key = source.doc_key(doc);
                    if key == 0 {
                        continue 'docs;
                    }
                    packed |= u128::from(key - 1) << (32 * position);
                }
                *sparse.entry(packed).or_insert(0) += 1;
            }
            tuple_counts.extend(sparse);
        }
    }

    let mut counts: CompositeCounts = BTreeMap::new();
    for (packed, count) in tuple_counts {
        let mut key = Vec::with_capacity(per_source.len());
        let mut shown = Vec::with_capacity(per_source.len());
        for (position, source) in per_source.iter().enumerate() {
            let id = ((packed >> (32 * position)) & u128::from(u32::MAX)) as usize;
            let (terms_key, value) = &source.keys[id];
            key.push(terms_key.clone());
            shown.push(value.clone());
        }
        counts.entry(key).or_insert_with(|| (shown, 0)).1 += count;
    }
    Ok(Some(finish_composite_aggregation(
        counts,
        composite_sources,
        &views,
        size,
        after,
    )))
}
