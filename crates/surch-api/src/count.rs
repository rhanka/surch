use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Serialize;
use serde_json::Value;
use surch_index::mapping::{AnalyzerName, FieldType, IndexMapping, ResolvedAnalyzer};
use surch_index::roaring::RoaringDocSet;

use crate::{
    index::validate_index_name,
    search::{
        exists_field_matches, multi_match_matches, parse_exists_clause, parse_multi_match_clause,
        parse_prefix_clause, parse_range_bounds, parse_terms_clause, parse_wildcard_clause,
        prefix_field_matches, prefix_read_error, range_field_matches, term_read_error,
        wildcard_field_matches, MatchOperator, RangeBounds, TrackTotalHits,
    },
    state::AppState,
    OpenSearchError,
};

/// OpenSearch-compatible `_count` request body for the P0 bootstrap surface.
#[derive(Clone, Debug, PartialEq)]
pub struct CountRequest {
    pub query: Option<CountQuery>,
    pub track_total_hits: Option<TrackTotalHits>,
}

/// Supported P0 `_count` queries.
#[derive(Clone, Debug, PartialEq)]
pub enum CountQuery {
    MatchAll,
    Term {
        field: String,
        value: String,
    },
    BoolMust(Vec<CountQuery>),
    Range {
        field: String,
        bounds: RangeBounds,
    },
    Exists {
        field: String,
    },
    Terms {
        field: String,
        values: Vec<String>,
    },
    Prefix {
        field: String,
        value: String,
    },
    Wildcard {
        field: String,
        pattern: String,
    },
    MultiMatch {
        query: String,
        fields: Vec<String>,
        operator: MatchOperator,
    },
}

/// OpenSearch-compatible `_count` response for the bootstrap engine-less API.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CountResponse {
    pub count: u64,
    #[serde(rename = "_shards")]
    pub shards: CountShards,
}

/// OpenSearch-compatible shard summary for `_count`.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CountShards {
    pub total: u64,
    pub successful: u64,
    pub skipped: u64,
    pub failed: u64,
}

/// Build a deterministic P0 OpenSearch-compatible `_count` response.
pub fn build_count_response(count: u64) -> CountResponse {
    CountResponse {
        count,
        shards: CountShards {
            total: 1,
            successful: 1,
            skipped: 0,
            failed: 0,
        },
    }
}

/// Axum handler for the OpenSearch-compatible `/{index}/_count` endpoint.
pub async fn count_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
    body: String,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&target) {
        return error.into_response();
    }
    let indices = state.resolve_index(&target);
    if indices.is_empty() {
        return OpenSearchError::index_not_found(&target).into_response();
    }

    match parse_count_request(&body) {
        Ok(request) => {
            let plafond = plafond_de_comptage(request.track_total_hits.as_ref());
            // Plafonner CHAQUE index à `limit` conserve la valeur rapportée :
            // en notant `S = Σ c_i` et `S' = Σ min(c_i, limit)`, on a
            // `min(S', limit) == min(S, limit)` — si `S <= limit` aucun
            // plafond ne se déclenche et `S' == S`, sinon `S' >= limit` donc
            // les deux minimums valent `limit`.
            let mut count: u64 = 0;
            for index in &indices {
                match count_matches(&state, index, &request, plafond) {
                    Ok(index_count) => count += index_count,
                    Err(error) => return error.into_response(),
                }
            }
            let count = valeur_rapportee(count, request.track_total_hits.as_ref());

            (StatusCode::OK, Json(build_count_response(count))).into_response()
        }
        Err(error) => error.into_response(),
    }
}

/// Chantier C1 — plafond de comptage AUTORISÉ par un mode `track_total_hits`.
///
/// `None` = comptage EXHAUSTIF obligatoire. C'est le cas de `Exact`
/// (`track_total_hits: true`), où toute terminaison anticipée du comptage est
/// interdite, mais AUSSI du mode par défaut et de `Disabled` : contrairement
/// à `_search`, qui plafonne à 10 000 par défaut, `_count` rend un total
/// exact dans ces deux modes. S'y arrêter tôt changerait la réponse.
///
/// Seul `UpTo(limit)` plafonne la valeur rapportée
/// ([`valeur_rapportee`]) — c'est donc le seul mode où cesser de compter est
/// invisible du client.
fn plafond_de_comptage(mode: Option<&TrackTotalHits>) -> Option<u64> {
    match mode {
        Some(TrackTotalHits::UpTo(limit)) => Some(*limit),
        Some(TrackTotalHits::Disabled) | Some(TrackTotalHits::Exact) | None => None,
    }
}

/// Valeur `count` rapportée par `_count` à partir du compte accumulé.
/// Inchangée par C1 : c'est le contrat observable.
fn valeur_rapportee(count: u64, mode: Option<&TrackTotalHits>) -> u64 {
    match mode {
        Some(TrackTotalHits::UpTo(limit)) => count.min(*limit),
        Some(TrackTotalHits::Disabled) | Some(TrackTotalHits::Exact) | None => count,
    }
}

/// Compte les éléments d'un itérateur, en cessant de le tirer dès le plafond
/// atteint. `None` = comptage exhaustif, le seul comportement autorisé quand
/// la valeur rapportée n'est pas plafonnée.
fn compter_avec_plafond<I: Iterator>(iterateur: I, plafond: Option<u64>) -> u64 {
    match plafond {
        None => iterateur.count() as u64,
        Some(plafond) => {
            let plafond = usize::try_from(plafond).unwrap_or(usize::MAX);
            iterateur.take(plafond).count() as u64
        }
    }
}

fn count_matches(
    state: &AppState,
    index: &str,
    request: &CountRequest,
    plafond: Option<u64>,
) -> Result<u64, OpenSearchError> {
    match request.query.as_ref() {
        None => Ok(state.count(index)),
        Some(query) => count_query_matches(state, index, query, plafond),
    }
}

fn count_query_matches(
    state: &AppState,
    index: &str,
    query: &CountQuery,
    plafond: Option<u64>,
) -> Result<u64, OpenSearchError> {
    let mapping = state.index_mapping(index).unwrap_or_default();
    match query {
        // Ces deux formes lisent un compteur déjà tenu : il n'y a aucun
        // parcours à interrompre, le plafond n'aurait rien à économiser.
        CountQuery::MatchAll => Ok(state.count(index)),
        CountQuery::Term { field, value } => state
            .documents_for_term_internal_checked(index, field, value)
            .map(|ids| ids.len() as u64)
            .map_err(|error| term_read_error(index, field, value, error)),
        CountQuery::BoolMust(clauses) => count_bool_must(state, index, clauses, plafond, &mapping),
        // P1-3: an exact prefix counts straight off its roaring set; a
        // non-exact prefix keeps the current `_source` path.
        CountQuery::Prefix { field, value } => {
            match state.exact_prefix_doc_set(index, field, value) {
                Ok(Some(set)) => Ok(set.len() as u64),
                Ok(None) => Ok(compter_avec_plafond(
                    state
                        .documents(index)
                        .into_iter()
                        .filter(|document| query_matches(query, &document.source, &mapping)),
                    plafond,
                )),
                Err(error) => Err(prefix_read_error(index, field, value, error)),
            }
        }
        CountQuery::Range { .. }
        | CountQuery::Exists { .. }
        | CountQuery::Terms { .. }
        | CountQuery::Wildcard { .. }
        | CountQuery::MultiMatch { .. } => Ok(compter_avec_plafond(
            state
                .documents(index)
                .into_iter()
                .filter(|document| query_matches(query, &document.source, &mapping)),
            plafond,
        )),
    }
}

/// P1-3: the exact candidate set of one `_count` clause as a roaring set,
/// when the clause is postings-resolvable (`term`, exact `prefix`, or a
/// `bool.must` of those). `Ok(None)` = not resolvable here (the caller
/// keeps its current path); `Err` = a failed exact-prefix read (P1-4).
///
/// Round-4 P0-2: a clause is resolved by its postings only when they
/// provably equal the [`query_matches`] `_source` predicate the plain
/// path evaluates (see [`term_clause_fully_resolved`] /
/// [`prefix_clause_fully_resolved`]). Otherwise the clause stays a
/// residual check on the candidates and no postings are read for it.
fn resolve_count_clause(
    state: &AppState,
    index: &str,
    clause: &CountQuery,
    mapping: &IndexMapping,
) -> Result<Option<RoaringDocSet>, OpenSearchError> {
    match clause {
        CountQuery::Term { field, value } => {
            if !term_clause_fully_resolved(state, index, mapping, field, value) {
                return Ok(None);
            }
            // P0-1: checked read — a failed `term` postings read in an
            // exact intersection is the ES-shaped 500, never a partial
            // count answered with 200.
            let mut ids = state
                .documents_for_term_internal_checked(index, field, value)
                .map_err(|error| term_read_error(index, field, value, error))?;
            ids.sort_unstable();
            ids.dedup();
            Ok(Some(RoaringDocSet::from_sorted(&ids)))
        }
        CountQuery::Prefix { field, value } => {
            if !prefix_clause_fully_resolved(state, index, mapping, field, value) {
                return Ok(None);
            }
            match state.exact_prefix_doc_set(index, field, value) {
                Ok(set) => Ok(set),
                Err(error) => Err(prefix_read_error(index, field, value, error)),
            }
        }
        CountQuery::BoolMust(nested) => intersect_candidate_sets(state, index, nested, mapping),
        _ => Ok(None),
    }
}

/// Largest field dictionary the P0-2 equivalence gate enumerates to
/// prove a clause's postings equal its `_source` predicate over the
/// actual stored values. Above it the clause stays residual.
const COUNT_DICTIONARY_MAX_TERMS: usize = 262_144;

/// Whether the postings of `term {field, value}` provably equal
/// [`term_field_matches`] over every `_source` in the index, so a mixed
/// count may drop the clause's residual check (round-4 P0-2).
///
/// The postings lookup term is `term_query_value` — on a `text` field
/// the FIRST analysed token, so `term NOM "dupont martin"` reads the
/// `dupont` postings while the `_source` predicate, comparing whole
/// normalized tokens, matches nothing (the review scenario: main and
/// Elasticsearch count 0, the ungated mixed count counted 1). Case and
/// accents diverge the same way whenever the index analyzer and
/// `normalize_text` fold differently, and a normalizer rewrites stored
/// values before indexing, so dictionary terms no longer are the
/// stored values. The gate therefore admits only verbatim-indexed
/// scalar types (keyword / date / numeric / boolean) with the builtin
/// keyword analyzer, no normalizer and no `ignore_above`, a value that
/// is already its own normalized single token and its own posting
/// term — and then still proves, over the actual dictionary (which for
/// these fields IS the set of stored values), that the predicate and
/// the postings agree on every term: a stored `M` beside a query `m`
/// declines here, as does any multi-token stored value.
fn term_clause_fully_resolved(
    state: &AppState,
    index: &str,
    mapping: &IndexMapping,
    field: &str,
    value: &str,
) -> bool {
    if field.contains('.') {
        return false;
    }
    let Some(fm) = mapping.resolve_field(field) else {
        return false;
    };
    if !matches!(
        fm.field_type,
        FieldType::Keyword
            | FieldType::Date
            | FieldType::Integer
            | FieldType::Long
            | FieldType::Short
            | FieldType::Byte
            | FieldType::Float
            | FieldType::Double
            | FieldType::Boolean
    ) {
        return false;
    }
    if fm.normalizer.is_some() || fm.custom_normalizer.is_some() || fm.ignore_above.is_some() {
        return false;
    }
    if !matches!(
        mapping.index_analyzer(field),
        ResolvedAnalyzer::Builtin(AnalyzerName::Keyword)
    ) {
        return false;
    }
    let posting_term = mapping.term_query_value(field, value);
    let source_query = normalize_text(value);
    if posting_term != value || source_query != posting_term {
        return false;
    }
    if tokenize_for_search(value) != [source_query.clone()] {
        return false;
    }
    if mapping.ignores_value(field, value) {
        return false;
    }
    // Doc-level shape: the dictionary proof below is per term, so it is
    // sound only when every stored value produced exactly the term(s)
    // the predicate reads — no array/object value flattened element-wise
    // into the postings while `term_field_matches` reads no text from it.
    if !state.count_resolution_shape_proven(index, field) {
        return false;
    }
    let Some(terms) = state.dictionary_terms_up_to(index, field, COUNT_DICTIONARY_MAX_TERMS) else {
        return false;
    };
    terms.iter().all(|term| {
        tokenize_for_search(term)
            .iter()
            .any(|token| token == &source_query)
            == (term == &posting_term)
    })
}

/// Whether the exact-prefix postings of `prefix {field, value}`
/// provably equal [`prefix_field_matches`] over every `_source` in the
/// index (round-4 P0-2, the prefix twin of
/// [`term_clause_fully_resolved`]): the normalized prefix must be its
/// own posting prefix and a single token, the field must carry no
/// normalizer / `ignore_above` and a builtin index analyzer, and every
/// dictionary term must agree — the predicate sees a token starting
/// with the prefix exactly when the term does. A multi-token or
/// punctuation-bearing prefix, an accented prefix on an analyzer that
/// keeps accents, or a stored value whose tokens straddle the prefix
/// all decline here and stay residual checks.
fn prefix_clause_fully_resolved(
    state: &AppState,
    index: &str,
    mapping: &IndexMapping,
    field: &str,
    prefix: &str,
) -> bool {
    if field.contains('.') {
        return false;
    }
    let Some(fm) = mapping.resolve_field(field) else {
        return false;
    };
    if matches!(
        fm.field_type,
        FieldType::GeoPoint | FieldType::Object | FieldType::Array | FieldType::Unknown
    ) {
        return false;
    }
    if fm.normalizer.is_some() || fm.custom_normalizer.is_some() || fm.ignore_above.is_some() {
        return false;
    }
    if !matches!(mapping.index_analyzer(field), ResolvedAnalyzer::Builtin(_)) {
        return false;
    }
    let source_prefix = normalize_text(prefix);
    let posting_prefix = mapping.term_query_value(field, prefix);
    if source_prefix.is_empty() || posting_prefix != source_prefix {
        return false;
    }
    if tokenize_for_search(prefix) != [source_prefix.clone()] {
        return false;
    }
    // Doc-level shape, as in [`term_clause_fully_resolved`]: no object or
    // non-scalar-array value whose flattened terms the predicate cannot
    // read back element-wise.
    if !state.count_resolution_shape_proven(index, field) {
        return false;
    }
    let Some(terms) = state.dictionary_terms_up_to(index, field, COUNT_DICTIONARY_MAX_TERMS) else {
        return false;
    };
    terms.iter().all(|term| {
        tokenize_for_search(term)
            .iter()
            .any(|token| token.starts_with(&source_prefix))
            == term.starts_with(&posting_prefix)
    })
}

/// The intersection of the candidate sets of `clauses` as one roaring set,
/// or `None` when any clause is not postings-resolvable. The smallest set
/// drives the membership tests, so a wide prefix beside a selective term
/// never materialises beyond its compact bitmap.
fn intersect_candidate_sets(
    state: &AppState,
    index: &str,
    clauses: &[CountQuery],
    mapping: &IndexMapping,
) -> Result<Option<RoaringDocSet>, OpenSearchError> {
    let mut sets: Vec<RoaringDocSet> = Vec::with_capacity(clauses.len());
    for clause in clauses {
        match resolve_count_clause(state, index, clause, mapping)? {
            Some(set) => sets.push(set),
            None => return Ok(None),
        }
    }
    if sets.len() == 1 {
        // One clause (`bool.must` of one resolvable clause): its set IS
        // the intersection — no id vec just to recount it.
        return Ok(sets.pop());
    }
    sets.sort_by_key(RoaringDocSet::len);
    let Some((smallest, rest)) = sets.split_first() else {
        return Ok(None);
    };
    let ids: Vec<u32> = smallest
        .iter()
        .filter(|id| rest.iter().all(|set| set.contains(*id)))
        .collect();
    Ok(Some(RoaringDocSet::from_sorted(&ids)))
}

/// Candidates hydrated at a time by the mixed-count path below: the
/// transient `_source` footprint stays bounded whatever the candidate
/// count (the whole-index `documents(index)` hydrate is what OOM-killed
/// the 28.9 M probe).
const COUNT_CANDIDATE_BATCH: usize = 4096;

/// PR #29 review #13.92 (P1-3): count a `bool.must`. The postings-
/// resolvable clauses (`term`, exact `prefix`, nested such bools —
/// each only when its postings provably equal its `_source` predicate,
/// round-4 P0-2) keep their intersected candidate set; the remaining
/// clauses are evaluated ONLY on those candidates, hydrated in
/// bounded batches streamed from the intersection — never
/// `state.documents(index)` over the whole index while any resolvable
/// clause exists. With no resolvable clause the `_source` path below is
/// the only option left. A failed read in a resolvable clause
/// propagates as the 500 (P0-1) before any counting.
fn count_bool_must(
    state: &AppState,
    index: &str,
    clauses: &[CountQuery],
    plafond: Option<u64>,
    mapping: &IndexMapping,
) -> Result<u64, OpenSearchError> {
    let mut sets: Vec<RoaringDocSet> = Vec::new();
    let mut remaining: Vec<&CountQuery> = Vec::new();
    for clause in clauses {
        match resolve_count_clause(state, index, clause, mapping)? {
            Some(set) => sets.push(set),
            None => remaining.push(clause),
        }
    }
    if sets.is_empty() {
        let whole = CountQuery::BoolMust(clauses.to_vec());
        return Ok(compter_avec_plafond(
            state
                .documents(index)
                .into_iter()
                .filter(|document| query_matches(&whole, &document.source, mapping)),
            plafond,
        ));
    }
    sets.sort_by_key(RoaringDocSet::len);
    let (smallest, rest) = sets.split_first().expect("sets is non-empty");
    if remaining.is_empty() {
        // Pure resolvable bool: count the intersection cardinality
        // directly off the smallest set (P2) — no intermediate id Vec.
        return Ok(compter_avec_plafond(
            smallest
                .iter()
                .filter(|id| rest.iter().all(|set| set.contains(*id))),
            plafond,
        ));
    }
    // Round-4 P2: stream the candidates out of the intersection
    // iterator into one bounded hydration batch at a time — never a
    // full `Vec<u32>` of every candidate (28.9 M ids were ~110 MiB).
    let mut count: u64 = 0;
    let mut batch: Vec<u32> = Vec::with_capacity(COUNT_CANDIDATE_BATCH);
    let mut stop = false;
    for id in smallest
        .iter()
        .filter(|id| rest.iter().all(|set| set.contains(*id)))
    {
        batch.push(id);
        if batch.len() == COUNT_CANDIDATE_BATCH {
            stop = count_residual_batch(
                state, index, &batch, &remaining, mapping, plafond, &mut count,
            );
            batch.clear();
            if stop {
                break;
            }
        }
    }
    if !stop && !batch.is_empty() {
        count_residual_batch(
            state, index, &batch, &remaining, mapping, plafond, &mut count,
        );
    }
    Ok(count)
}

/// Hydrate one bounded batch of mixed-count candidates and count those
/// satisfying every residual clause. Returns `true` once the plafond
/// is reached (the caller stops streaming).
fn count_residual_batch(
    state: &AppState,
    index: &str,
    batch: &[u32],
    remaining: &[&CountQuery],
    mapping: &IndexMapping,
    plafond: Option<u64>,
    count: &mut u64,
) -> bool {
    for (_, source) in state.sources_with_internal_ids(index, batch) {
        if remaining
            .iter()
            .all(|clause| query_matches(clause, &source, mapping))
        {
            *count += 1;
            if plafond.is_some_and(|limit| *count >= limit) {
                return true;
            }
        }
    }
    false
}

fn parse_count_request(body: &str) -> Result<CountRequest, OpenSearchError> {
    if body.trim().is_empty() {
        return Ok(CountRequest {
            query: None,
            track_total_hits: None,
        });
    }

    let value: Value = serde_json::from_str(body).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            error.to_string(),
        )
    })?;

    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "count request body must be an object",
        )
    })?;

    let query = object.get("query").map(parse_count_query).transpose()?;
    let track_total_hits = object
        .get("track_total_hits")
        .map(parse_track_total_hits)
        .transpose()?;

    Ok(CountRequest {
        query,
        track_total_hits,
    })
}

fn parse_track_total_hits(value: &Value) -> Result<TrackTotalHits, OpenSearchError> {
    match value {
        Value::Bool(true) => Ok(TrackTotalHits::Exact),
        Value::Bool(false) => Ok(TrackTotalHits::Disabled),
        Value::Number(number) => {
            let limit = number.as_u64().ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "`track_total_hits` must be a non-negative integer or boolean",
                )
            })?;
            Ok(TrackTotalHits::UpTo(limit))
        }
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "`track_total_hits` must be a boolean or non-negative integer",
        )),
    }
}

fn parse_count_query(value: &Value) -> Result<CountQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "count query must be an object",
        )
    })?;

    if object.len() != 1 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "count query must contain exactly one query type",
        ));
    }

    let (query_type, query_body) = object.iter().next().expect("object has one query type");
    match query_type.as_str() {
        "match_all" if query_body.as_object().is_some_and(|body| body.is_empty()) => {
            Ok(CountQuery::MatchAll)
        }
        "match_all" => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "match_all query body must be an empty object",
        )),
        "term" => parse_term_query(query_body),
        "bool" => parse_bool_query(query_body),
        "range" => parse_range_count_query(query_body),
        "exists" => {
            let field = parse_exists_clause(query_body)?;
            Ok(CountQuery::Exists { field })
        }
        "terms" => {
            let (field, values) = parse_terms_clause(query_body)?;
            Ok(CountQuery::Terms { field, values })
        }
        "prefix" => {
            let (field, value) = parse_prefix_clause(query_body)?;
            Ok(CountQuery::Prefix { field, value })
        }
        "wildcard" => {
            let (field, pattern) = parse_wildcard_clause(query_body)?;
            Ok(CountQuery::Wildcard { field, pattern })
        }
        "multi_match" => {
            let (query, fields, operator) = parse_multi_match_clause(query_body)?;
            Ok(CountQuery::MultiMatch {
                query,
                fields,
                operator,
            })
        }
        unknown => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("unsupported count query `{unknown}`"),
        )),
    }
}

fn parse_range_count_query(value: &Value) -> Result<CountQuery, OpenSearchError> {
    let (field, body) = parse_single_field_query("range", value)?;
    let bounds = parse_range_bounds(body)?;
    Ok(CountQuery::Range { field, bounds })
}

fn parse_term_query(value: &Value) -> Result<CountQuery, OpenSearchError> {
    let (field, value) = parse_single_field_query("term", value)?;
    let value = parse_term_value(value)?;

    Ok(CountQuery::Term { field, value })
}

fn parse_bool_query(value: &Value) -> Result<CountQuery, OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "bool query body must be an object",
        )
    })?;

    let must = object
        .get("must")
        .and_then(Value::as_array)
        .filter(|must| !must.is_empty())
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "bool.must must be a non-empty array",
            )
        })?;

    let clauses = must
        .iter()
        .map(parse_count_query)
        .collect::<Result<Vec<_>, _>>()?;

    Ok(CountQuery::BoolMust(clauses))
}

fn parse_single_field_query<'a>(
    query_type: &str,
    value: &'a Value,
) -> Result<(String, &'a Value), OpenSearchError> {
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{query_type} query body must be an object"),
        )
    })?;

    if object.len() != 1 {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("{query_type} query must contain exactly one field"),
        ));
    }

    let (field, value) = object.iter().next().expect("object has one field");
    Ok((field.clone(), value))
}

fn parse_term_value(value: &Value) -> Result<String, OpenSearchError> {
    match value {
        Value::String(text) => Ok(text.clone()),
        Value::Number(number) => Ok(number.to_string()),
        Value::Bool(flag) => Ok(flag.to_string()),
        Value::Object(object) => object
            .get("value")
            .ok_or_else(|| {
                OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "term field query object must contain `value`",
                )
            })
            .and_then(parse_term_value),
        _ => Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "term query value must be a scalar value",
        )),
    }
}

fn query_matches(query: &CountQuery, source: &Value, mapping: &IndexMapping) -> bool {
    match query {
        CountQuery::MatchAll => true,
        CountQuery::Term { field, value } => term_field_matches(source, field, value),
        CountQuery::BoolMust(clauses) => clauses
            .iter()
            .all(|clause| query_matches(clause, source, mapping)),
        CountQuery::Range { field, bounds } => range_field_matches(source, field, bounds, mapping),
        CountQuery::Exists { field } => exists_field_matches(source, field, mapping),
        CountQuery::Terms { field, values } => values
            .iter()
            .any(|value| term_field_matches(source, field, value)),
        CountQuery::Prefix { field, value } => prefix_field_matches(source, field, value),
        CountQuery::Wildcard { field, pattern } => wildcard_field_matches(source, field, pattern),
        CountQuery::MultiMatch {
            query,
            fields,
            operator,
        } => multi_match_matches(source, fields, query, *operator),
    }
}

fn term_field_matches(source: &Value, field: &str, query: &str) -> bool {
    let query = normalize_text(query);
    if query.is_empty() {
        return false;
    }

    field_text(source, field)
        .map(|value| {
            tokenize_for_search(&value)
                .iter()
                .any(|field_token| field_token == &query)
        })
        .unwrap_or(false)
}

fn field_text(source: &Value, field: &str) -> Option<String> {
    match source.get(field)? {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

fn tokenize_for_search(value: &str) -> Vec<String> {
    normalize_text(value)
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

fn normalize_text(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .map(fold_search_char)
        .collect()
}

fn fold_search_char(character: char) -> char {
    match character {
        '\u{00e0}' | '\u{00e1}' | '\u{00e2}' | '\u{00e3}' | '\u{00e4}' | '\u{00e5}' => 'a',
        '\u{00e7}' => 'c',
        '\u{00e8}' | '\u{00e9}' | '\u{00ea}' | '\u{00eb}' => 'e',
        '\u{00ec}' | '\u{00ed}' | '\u{00ee}' | '\u{00ef}' => 'i',
        '\u{00f1}' => 'n',
        '\u{00f2}' | '\u{00f3}' | '\u{00f4}' | '\u{00f5}' | '\u{00f6}' => 'o',
        '\u{00f9}' | '\u{00fa}' | '\u{00fb}' | '\u{00fc}' => 'u',
        '\u{00fd}' | '\u{00ff}' => 'y',
        character if character.is_alphanumeric() => character,
        _ => ' ',
    }
}

/// Chantier C1 — terminaison anticipée du COMPTAGE de `_count`.
///
/// Deux invariants, verrouillés contre le comptage exhaustif comme oracle :
///
/// 1. la valeur RAPPORTÉE est identique avec et sans plafond, dans tous les
///    modes de `track_total_hits` ;
/// 2. le mode `Exact` — comme le mode par défaut et `Disabled`, qui rendent
///    eux aussi un total exact sur `_count` — n'obtient JAMAIS de plafond,
///    donc compte toujours exhaustivement.
#[cfg(test)]
mod c1_comptage_tests {
    use serde_json::json;

    use super::{count_query_matches, plafond_de_comptage, valeur_rapportee, CountQuery};
    use crate::search::TrackTotalHits;
    use crate::state::{AppState, DocumentWriteOperation};

    fn etat(index: &str, docs: usize) -> AppState {
        let state = AppState::default();
        state.create_index(index, None, json!({}), Default::default());
        let operations = (0..docs)
            .map(|doc_id| DocumentWriteOperation::Index {
                index: index.to_owned(),
                id: doc_id.to_string(),
                source: json!({ "nom": "martin", "rang": doc_id.to_string() }),
                status: 201,
            })
            .collect();
        state.apply_document_writes(operations);
        state.refresh_index(index);
        state
    }

    fn modes(total: u64) -> Vec<Option<TrackTotalHits>> {
        vec![
            None,
            Some(TrackTotalHits::Exact),
            Some(TrackTotalHits::Disabled),
            Some(TrackTotalHits::UpTo(0)),
            Some(TrackTotalHits::UpTo(1)),
            Some(TrackTotalHits::UpTo(total.saturating_sub(1))),
            Some(TrackTotalHits::UpTo(total)),
            Some(TrackTotalHits::UpTo(total + 1)),
            Some(TrackTotalHits::UpTo(total * 10)),
        ]
    }

    /// `exists` passe par le balayage plafonnable ; `term` et `match_all`
    /// lisent un compteur déjà tenu et ne sont jamais plafonnés.
    fn requetes() -> Vec<CountQuery> {
        vec![
            CountQuery::MatchAll,
            CountQuery::Term {
                field: "nom".to_owned(),
                value: "martin".to_owned(),
            },
            CountQuery::Exists {
                field: "nom".to_owned(),
            },
            CountQuery::Prefix {
                field: "nom".to_owned(),
                value: "mar".to_owned(),
            },
        ]
    }

    #[test]
    fn la_valeur_rapportee_est_identique_avec_et_sans_plafond() {
        let index = "c1-count";
        let total = 250u64;
        let state = etat(index, total as usize);
        for query in requetes() {
            // Oracle : le comptage exhaustif, celui d'avant C1.
            let exhaustif =
                count_query_matches(&state, index, &query, None).expect("count succeeds");
            assert!(exhaustif > 0, "oracle exhaustif vide pour {query:?}");
            for mode in modes(total) {
                let plafond = plafond_de_comptage(mode.as_ref());
                let plafonne =
                    count_query_matches(&state, index, &query, plafond).expect("count succeeds");
                assert_eq!(
                    valeur_rapportee(plafonne, mode.as_ref()),
                    valeur_rapportee(exhaustif, mode.as_ref()),
                    "valeur rapportée modifiée par le plafond ({mode:?}, {query:?})"
                );
            }
        }
    }

    #[test]
    fn les_modes_exhaustifs_n_obtiennent_jamais_de_plafond() {
        for mode in [
            None,
            Some(TrackTotalHits::Exact),
            Some(TrackTotalHits::Disabled),
        ] {
            assert_eq!(
                plafond_de_comptage(mode.as_ref()),
                None,
                "aucun plafond n'est licite dans ce mode : {mode:?}"
            );
        }
        // Seul `UpTo` autorise l'arrêt.
        assert_eq!(
            plafond_de_comptage(Some(&TrackTotalHits::UpTo(42))),
            Some(42)
        );
    }

    #[test]
    fn le_mode_exact_compte_exhaustivement() {
        let index = "c1-count-exact";
        let total = 250u64;
        let state = etat(index, total as usize);
        let query = CountQuery::Exists {
            field: "nom".to_owned(),
        };
        let plafond = plafond_de_comptage(Some(&TrackTotalHits::Exact));
        let compte = count_query_matches(&state, index, &query, plafond).expect("count succeeds");
        assert_eq!(compte, total, "le mode Exact ne doit jamais s'arrêter tôt");
        assert_eq!(
            valeur_rapportee(compte, Some(&TrackTotalHits::Exact)),
            total
        );
    }

    /// Le plafond doit RÉELLEMENT interrompre le balayage, sinon la
    /// terminaison anticipée est prouvée à vide.
    #[test]
    fn le_plafond_interrompt_reellement_le_balayage() {
        let index = "c1-count-plafond";
        let total = 250u64;
        let state = etat(index, total as usize);
        let query = CountQuery::Exists {
            field: "nom".to_owned(),
        };
        let compte = count_query_matches(&state, index, &query, Some(10)).expect("count succeeds");
        assert_eq!(
            compte, 10,
            "le balayage doit cesser au plafond, pas compter les {total} documents"
        );
    }
}

/// Round-4 P0-2: a mixed `/_count` (resolvable clauses + residual
/// clauses) must give the same nominal result as the plain whole-index
/// `_source` count (the `main` behaviour, which is also Elasticsearch
/// on the review scenario): a clause counts as resolved by its
/// postings only when they provably equal the `_source` predicate
/// ([`super::query_matches`]), otherwise it stays a residual check on
/// the candidates. Every case is asserted against that brute force.
#[cfg(test)]
mod p0_2_mixed_count_tests {
    use serde_json::{json, Value};

    use super::{
        count_query_matches, prefix_clause_fully_resolved, query_matches,
        term_clause_fully_resolved, CountQuery,
    };
    use crate::state::{AppState, DocumentWriteOperation};

    fn etat(index: &str, docs: Vec<Value>) -> AppState {
        let mapping = surch_index::mapping::IndexMapping::from_properties_value(&json!({
            "NOM": {"type": "text"},
            "PRENOM": {"type": "text"},
            "DATE_NAISSANCE": {"type": "text", "index_prefixes": {"min_chars": 4, "max_chars": 6}},
            "SEXE": {"type": "keyword"},
            "CODE": {"type": "keyword", "normalizer": "norm"},
            "PAYS": {"type": "keyword"},
        }))
        .expect("valid mapping");
        let state = AppState::default();
        state.create_index(index, Some(mapping), json!({}), Default::default());
        let mut operations = Vec::with_capacity(docs.len());
        for (id, source) in docs.into_iter().enumerate() {
            operations.push(DocumentWriteOperation::Index {
                index: index.to_owned(),
                id: id.to_string(),
                source,
                status: 201,
            });
        }
        for chunk in operations.chunks(1_500) {
            state.apply_document_writes(chunk.to_vec());
        }
        state.refresh_index(index);
        state
    }

    fn brute_force(state: &AppState, index: &str, query: &CountQuery) -> u64 {
        let mapping = state.index_mapping(index).expect("mapping");
        state
            .documents(index)
            .iter()
            .filter(|document| query_matches(query, &document.source, &mapping))
            .count() as u64
    }

    fn mixed(clause: CountQuery) -> CountQuery {
        CountQuery::BoolMust(vec![
            clause,
            CountQuery::Prefix {
                field: "DATE_NAISSANCE".to_owned(),
                value: "19".to_owned(),
            },
            CountQuery::Exists {
                field: "PRENOM".to_owned(),
            },
        ])
    }

    #[test]
    fn mixed_term_clauses_match_the_brute_force() {
        let index = "mixed-count-p0-2";
        let docs = vec![
            json!({"NOM": "dupont", "PRENOM": "jean", "DATE_NAISSANCE": "19500101", "SEXE": "M", "CODE": "Émile", "PAYS": "france"}),
            json!({"NOM": "martin", "PRENOM": "jean", "DATE_NAISSANCE": "19500101", "SEXE": "F", "CODE": "émile", "PAYS": "espagne"}),
            json!({"NOM": "Émile", "PRENOM": "jean", "DATE_NAISSANCE": "19600101", "SEXE": "M", "CODE": "durand", "PAYS": "france"}),
            json!({"NOM": "dupont martin", "PRENOM": "marie", "DATE_NAISSANCE": "19500101", "SEXE": "F", "CODE": "petit", "PAYS": "france"}),
            json!({"NOM": "DUPONT", "DATE_NAISSANCE": "20000101", "SEXE": "M", "CODE": "petit", "PAYS": "france"}),
            json!({"NOM": "durand", "DATE_NAISSANCE": "19500101", "SEXE": "F", "CODE": "petit", "PAYS": "espagne"}),
        ];
        let state = etat(index, docs);
        let mapping = state.index_mapping(index).expect("mapping");

        // The gate itself: only the lowercase-keyword identity resolves.
        for (field, value, expected) in [
            ("NOM", "dupont", false),
            ("NOM", "dupont martin", false),
            ("SEXE", "M", false),
            ("SEXE", "m", false),
            ("CODE", "emile", false),
            ("PAYS", "france", true),
            ("PAYS", "France", false),
        ] {
            assert_eq!(
                term_clause_fully_resolved(&state, index, &mapping, field, value),
                expected,
                "term gate {field}={value:?}"
            );
        }
        for (field, value, expected) in [
            ("DATE_NAISSANCE", "19", true),
            ("NOM", "em", false),
            ("NOM", "ém", false),
            ("NOM", "dupont martin", false),
            ("SEXE", "m", false),
            ("SEXE", "M", false),
        ] {
            assert_eq!(
                prefix_clause_fully_resolved(&state, index, &mapping, field, value),
                expected,
                "prefix gate {field}={value:?}"
            );
        }

        let term = |field: &str, value: &str| CountQuery::Term {
            field: field.to_owned(),
            value: value.to_owned(),
        };
        // (clause, expected brute-force count over the mixed bool)
        let cases: Vec<(CountQuery, u64)> = vec![
            // Review scenario: multi-token value on a text field.
            (term("NOM", "dupont martin"), 0),
            // Case, on text and on keyword (both directions).
            (term("NOM", "DUPONT"), 2),
            (term("NOM", "dupont"), 2),
            (term("SEXE", "M"), 2),
            (term("SEXE", "m"), 2),
            // Accents, on text and on a normalizer keyword.
            (term("NOM", "emile"), 1),
            (term("NOM", "émile"), 1),
            (term("CODE", "emile"), 2),
            (term("CODE", "ÉMILE"), 2),
            // Keyword without normalizer, resolved by postings.
            (term("PAYS", "france"), 3),
            (term("PAYS", "France"), 3),
        ];
        for (clause, expected) in cases {
            let query = mixed(clause);
            let brute = brute_force(&state, index, &query);
            assert_eq!(brute, expected, "brute force {query:?}");
            let counted =
                count_query_matches(&state, index, &query, None).expect("mixed count succeeds");
            assert_eq!(counted, brute, "mixed count {query:?}");
        }

        // An accented prefix on a text field, beside a resolved term:
        // residual on the term's candidates, brute-force result.
        let query = CountQuery::BoolMust(vec![
            CountQuery::Prefix {
                field: "NOM".to_owned(),
                value: "em".to_owned(),
            },
            term("PAYS", "france"),
            CountQuery::Exists {
                field: "PRENOM".to_owned(),
            },
        ]);
        let brute = brute_force(&state, index, &query);
        assert_eq!(brute, 1, "accented prefix brute force");
        assert_eq!(
            count_query_matches(&state, index, &query, None).expect("mixed count succeeds"),
            brute,
            "accented prefix mixed count"
        );
    }

    /// Round-4 P2: the mixed count streams its candidates into bounded
    /// 4096 batches (no full id vector); 9 000 candidates cross several
    /// batches, residual included, and a plafond stops mid-stream.
    #[test]
    fn mixed_count_streams_across_several_batches() {
        let index = "mixed-count-batches";
        let docs: Vec<Value> = (0..9_000)
            .map(|i| {
                json!({
                    "NOM": "dupont",
                    "PRENOM": "jean",
                    "DATE_NAISSANCE": format!("19{:02}0101", i % 90 + 10),
                    "SEXE": if i % 2 == 0 { "M" } else { "F" },
                    "CODE": "petit",
                    "PAYS": "france",
                })
            })
            .collect();
        let state = etat(index, docs);

        let all = CountQuery::BoolMust(vec![
            CountQuery::Prefix {
                field: "DATE_NAISSANCE".to_owned(),
                value: "19".to_owned(),
            },
            CountQuery::Exists {
                field: "PRENOM".to_owned(),
            },
        ]);
        assert_eq!(brute_force(&state, index, &all), 9_000);
        assert_eq!(
            count_query_matches(&state, index, &all, None).expect("count succeeds"),
            9_000,
            "9000 candidates over several 4096 batches"
        );
        assert_eq!(
            count_query_matches(&state, index, &all, Some(5_000)).expect("count succeeds"),
            5_000,
            "plafond stops the stream across batches"
        );

        // A residual term clause evaluated on every streamed batch.
        let with_term = |value: &str| {
            CountQuery::BoolMust(vec![
                CountQuery::Term {
                    field: "NOM".to_owned(),
                    value: value.to_owned(),
                },
                CountQuery::Prefix {
                    field: "DATE_NAISSANCE".to_owned(),
                    value: "19".to_owned(),
                },
                CountQuery::Exists {
                    field: "PRENOM".to_owned(),
                },
            ])
        };
        assert_eq!(
            count_query_matches(&state, index, &with_term("dupont martin"), None)
                .expect("count succeeds"),
            0,
            "multi-token residual over several batches"
        );
        assert_eq!(
            count_query_matches(&state, index, &with_term("dupont"), None).expect("count succeeds"),
            9_000,
            "single-token residual over several batches"
        );
    }

    /// Round-4 P0-2 (shape hardening): the per-term dictionary proof is
    /// not doc-level sound when a value is an array — indexing flattens
    /// it element-wise into the postings while the `term` `_source`
    /// predicate reads no text from an array. The mixed count must keep
    /// such a clause residual and match the brute force; a flat scalar
    /// array on the prefix field still resolves, because the `prefix`
    /// predicate reads arrays element-wise like the postings.
    #[test]
    fn mixed_count_array_values_stay_residual() {
        let index = "mixed-count-arrays";
        let docs = vec![
            json!({"NOM": "dupont", "PRENOM": "jean", "DATE_NAISSANCE": "19500101", "SEXE": "M", "CODE": "petit", "PAYS": "france"}),
            json!({"NOM": "dupont", "PRENOM": "jean", "DATE_NAISSANCE": "19500101", "SEXE": "M", "CODE": "petit", "PAYS": ["france"]}),
            json!({"NOM": "dupont", "PRENOM": "jean", "DATE_NAISSANCE": ["19500101"], "SEXE": "M", "CODE": "petit", "PAYS": ["espagne"]}),
        ];
        let state = etat(index, docs);
        let mapping = state.index_mapping(index).expect("mapping");

        assert!(
            !term_clause_fully_resolved(&state, index, &mapping, "PAYS", "france"),
            "array-carrying keyword field must not resolve by postings"
        );
        assert!(
            prefix_clause_fully_resolved(&state, index, &mapping, "DATE_NAISSANCE", "19"),
            "flat scalar array on the text prefix field still resolves"
        );

        let term = |field: &str, value: &str| CountQuery::Term {
            field: field.to_owned(),
            value: value.to_owned(),
        };
        for clause in [term("PAYS", "france"), term("PAYS", "espagne")] {
            let query = mixed(clause);
            let brute = brute_force(&state, index, &query);
            assert_eq!(
                count_query_matches(&state, index, &query, None).expect("mixed count succeeds"),
                brute,
                "array term mixed count {query:?}"
            );
        }
        // The scalar doc counts, the array doc does not (brute force),
        // and the DATE flat-array doc is a prefix candidate either way.
        let query = mixed(term("PAYS", "france"));
        assert_eq!(brute_force(&state, index, &query), 1);
    }
}
