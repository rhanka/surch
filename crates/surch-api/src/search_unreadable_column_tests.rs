//! F17 lot P0: a sub-field column that cannot be read, above 2 048 matched
//! documents.
//!
//! The answer must be a 500 that names the column, never a 200 with missing
//! results. Two forms of the same request reach the two paths:
//!
//! * [`Form::DocValues`], `size: 0`, answered from the columns;
//! * [`Form::General`], with sorted hits, answered by the general path, which
//!   reads the column of every segment, matched or not (decision D3).
//!
//! The damage is real: the column file of one segment is cut to 4 bytes after
//! the index was written, closed and reopened. One test per case, so that the
//! list of failures is exact.

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fs::File;
use std::path::PathBuf;
use std::rc::Rc;

use axum::body::{to_bytes, Body};
use axum::http::{Request, StatusCode};
use serde_json::{json, Value};
use surch_index::document_index::take_subfield_whole_column_reads_for_test;
use surch_index::mapping::IndexMapping;
use surch_index::postings::OwnFiles;
use surch_types::execution::{test_checkpoints, CancelCause, ExecutionContext, Stage};
use tower::ServiceExt;

use super::doc_values_aggs::{
    set_doc_values_aggs_override_for_test, take_doc_values_aggs_served_for_test,
};
use super::l1c_tests::serialized;
use super::{
    parse_search_request, run_search, run_search_checked, run_search_with_context,
    set_streaming_terms_disabled_for_test, take_streaming_terms_served_for_test, OpenSearchError,
    SearchResponse,
};
use crate::persist::{encode_index_dir_name, IndexManifest};
use crate::state::{
    take_subfield_projections_for_test, AppState, DocumentWriteOperation, DocumentWriteResult,
};
use crate::test_scratch::Scratch;
use crate::{app_router_with_state, AppRouterState};

const INDEX: &str = "deces";
const DECES_DEFINITION: &str =
    include_str!("../../../tests/matchid_compat/deces/mapping_real.json");

const QUERY_FAILURE: &str = "search_phase_execution_exception";
const UNREADABLE: &str = "failed to read keyword column [NOM.raw]";

/// `(matched, other)` documents of each batch. With several batches, each one
/// is a segment: a write is cut every 1 024 documents, so none is larger.
type Batches = &'static [(usize, usize)];

const ONE_SEGMENT: Batches = &[(2_049, 300)];
const THREE_SEGMENTS: Batches = &[(683, 100), (683, 100), (683, 100)];
/// The second segment holds no matched document.
const UNMATCHED_SEGMENT: Batches = &[(700, 0), (0, 300), (700, 0), (649, 0)];
const AT_THE_LIMIT: Batches = &[(2_048, 300)];

struct Person {
    id: String,
    matched: bool,
    nom: String,
    prenom: &'static str,
}

impl Person {
    fn write(&self) -> DocumentWriteOperation {
        DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: self.id.clone(),
            source: json!({
                "UID": self.id,
                "NOM": self.nom,
                "PRENOM": self.prenom,
                "SEXE": if self.matched { "F" } else { "M" },
            }),
        }
    }
}

/// Matched documents share five last names and three first names. The others
/// have names of their own.
fn people(batches: Batches) -> Vec<Vec<Person>> {
    const NOMS: [&str; 5] = ["DUPONT", "Martin", "Le Gall", "BERNARD", "Petit"];
    const PRENOMS: [&str; 3] = ["Jean", "MARIE", "Pierre"];
    let mut next = 0_usize;
    let mut person = |matched: bool| {
        let n = next;
        next += 1;
        let (nom, prenom) = if matched {
            (NOMS[n % 5].to_owned(), PRENOMS[n % 3])
        } else {
            (format!("ZULU{}", n % 7), "ZOE")
        };
        Person {
            id: format!("p{n:05}"),
            matched,
            nom,
            prenom,
        }
    };
    batches
        .iter()
        .map(|&(matched, other)| {
            let slots = 0..matched + other;
            slots.map(|slot| person(slot < matched)).collect()
        })
        .collect()
}

fn write_batches(state: &AppState, batches: Batches, disk: bool) {
    let definition: Value = serde_json::from_str(DECES_DEFINITION).expect("json");
    let properties = &definition["mappings"]["properties"];
    let mapping = IndexMapping::from_properties_value(properties).expect("mapping");
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, disk);
    state.set_merge_fanin_override(INDEX, 0);
    let budget = (batches.len() > 1).then_some(1);
    state.set_flush_budget_bytes_override(INDEX, budget);
    for batch in people(batches) {
        let writes = batch.iter().map(Person::write).collect();
        for result in state.apply_document_writes(writes) {
            assert!(matches!(result, DocumentWriteResult::Applied { .. }));
        }
    }
    state.refresh_index(INDEX).expect("index refreshes");
}

/// An index written on disk, closed and reopened, each segment with its own
/// column file.
struct DiskIndex {
    state: AppState,
    dir: Scratch,
    _own_files: OwnFiles,
}

impl DiskIndex {
    fn new(batches: Batches) -> Self {
        let own_files = OwnFiles::new();
        let dir = Scratch::new("unreadable-column");
        let state = AppState::open_with_data_dir(&dir).expect("data dir");
        write_batches(&state, batches, true);
        drop(state);
        let state = AppState::open_with_data_dir(&dir).expect("data dir");
        let index = Self {
            state,
            dir,
            _own_files: own_files,
        };
        assert_eq!(index.column_files().len(), batches.len());
        index
    }

    /// The column file of each segment, in document order.
    fn column_files(&self) -> Vec<PathBuf> {
        let indices = self.dir.join("indices");
        let index_dir = indices.join(encode_index_dir_name(INDEX));
        let manifest = IndexManifest::read(&index_dir).expect("manifest");
        let segments = manifest.segments.iter();
        let files = segments.filter_map(|segment| segment.subfields.as_ref());
        files.map(|file| index_dir.join(&file.name)).collect()
    }

    fn truncate_columns(&self, position: usize) {
        let files = self.column_files();
        let opened = File::options().write(true).open(&files[position]);
        let file = opened.expect("column file opens");
        assert!(file.metadata().expect("metadata").len() > 4);
        file.set_len(4).expect("column file truncates");
    }
}

#[derive(Clone, Copy, Debug)]
enum Form {
    DocValues,
    General,
}

fn search_body(form: Form) -> Value {
    let mut body = json!({
        "query": {"match": {"SEXE": "F"}},
        "track_total_hits": true,
        "size": 0,
        "aggs": {
            "composite": {"composite": {"size": 100, "sources": [
                {"nom": {"terms": {"field": "NOM.raw"}}},
                {"prenom": {"terms": {"field": "PRENOM.raw"}}},
            ]}},
            "distinct_nom": {"cardinality": {"field": "NOM.raw"}},
            "distinct_prenom": {"cardinality": {"field": "PRENOM.raw"}},
        },
    });
    if matches!(form, Form::General) {
        body["size"] = json!(10);
        body["sort"] = json!([{"NOM.raw": "asc"}]);
    }
    body
}

/// A single aggregation, for the two cancellation tests.
fn cardinality_body() -> Value {
    json!({
        "query": {"match": {"SEXE": "F"}},
        "track_total_hits": true,
        "size": 0,
        "aggs": {"distinct_nom": {"cardinality": {"field": "NOM.raw"}}},
    })
}

/// Work of one in-process request: answers of the doc-values path,
/// whole-index projections of the general path, whole columns read from disk.
/// Since the 429 lot the large general leg builds no whole-index
/// projection either (second component 0 there too): its disposable
/// probe still reads every spilled column whole and discards it, so
/// the third component keeps its whole-index value — only the
/// retained O(index) map build is gone.
type Work = [u64; 3];

fn take_work() -> Work {
    [
        take_doc_values_aggs_served_for_test(),
        take_subfield_projections_for_test(),
        take_subfield_whole_column_reads_for_test(),
    ]
}

/// The answer before the damage. `work` proves the path taken.
fn healthy_answer(state: &AppState, body: &Value, work: Work) -> Value {
    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_work();
    let response = run_search(state, &[INDEX.to_owned()], &request);
    assert_eq!(take_work(), work, "path taken by {body}");
    serde_json::from_str(&serialized(response)).expect("json")
}

/// What a client gets, compared with `healthy` in the test output.
async fn client_answer(state: &AppState, form: Form, healthy: &Value) -> (StatusCode, Value) {
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let request = Request::post(format!("/{INDEX}/_search"))
        .header("content-type", "application/json")
        .body(Body::from(search_body(form).to_string()))
        .expect("request builds");
    let response = router.oneshot(request).await.expect("router responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body readable");
    let mut body: Value = serde_json::from_slice(&bytes).expect("json");
    if body.get("took").is_some() {
        body["took"] = json!(0);
    }
    let same = body == *healthy;
    println!("{form:?}: HTTP {status}, equal to the healthy answer: {same}");
    println!("healthy answer: {healthy}");
    println!("client answer: {body}");
    (status, body)
}

/// The 500 that names the column, twice in a row: nothing was cached.
async fn assert_unreadable(state: &AppState, form: Form, healthy: &Value) {
    for _ in 0..2 {
        let (status, body) = client_answer(state, form, healthy).await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{body}");
        let error = &body["error"];
        assert_eq!(error["type"], QUERY_FAILURE, "{body}");
        assert_eq!(error["caused_by"]["reason"], UNREADABLE, "{body}");
    }
}

/// Cut the column file of one segment, then search.
async fn check_unreadable_segment(batches: Batches, position: usize, form: Form) {
    let index = DiskIndex::new(batches);
    let work = match form {
        Form::DocValues => [1, 0, 2 * batches.len() as u64],
        Form::General => [0, 0, 2 * batches.len() as u64],
    };
    let healthy = healthy_answer(&index.state, &search_body(form), work);
    index.truncate_columns(position);
    assert_unreadable(&index.state, form, &healthy).await;
}

#[tokio::test]
async fn unreadable_column_one_segment_doc_values() {
    check_unreadable_segment(ONE_SEGMENT, 0, Form::DocValues).await;
}

#[tokio::test]
async fn unreadable_column_one_segment_general() {
    check_unreadable_segment(ONE_SEGMENT, 0, Form::General).await;
}

#[tokio::test]
async fn unreadable_column_middle_segment_doc_values() {
    check_unreadable_segment(THREE_SEGMENTS, 1, Form::DocValues).await;
}

#[tokio::test]
async fn unreadable_column_middle_segment_general() {
    check_unreadable_segment(THREE_SEGMENTS, 1, Form::General).await;
}

/// A matched document whose code, in a column held in memory, is outside the
/// dictionary.
async fn check_code_outside_dictionary(form: Form, work: Work) {
    let state = AppState::default();
    write_batches(&state, ONE_SEGMENT, false);
    let healthy = healthy_answer(&state, &search_body(form), work);
    assert!(state.corrupt_subfield_code_for_test(INDEX, "NOM.raw", 0, 9_999));
    assert_unreadable(&state, form, &healthy).await;
}

#[tokio::test]
async fn code_outside_dictionary_doc_values() {
    check_code_outside_dictionary(Form::DocValues, [1, 0, 0]).await;
}

#[tokio::test]
async fn code_outside_dictionary_general() {
    check_code_outside_dictionary(Form::General, [0, 0, 0]).await;
}

/// Cancel at the first aggregation poll that follows the first whole-column
/// read. Returns the result and the number of whole columns read in all.
fn cancel_after_first_read(
    state: &AppState,
    cause: CancelCause,
) -> (Result<SearchResponse, OpenSearchError>, u64) {
    let body = cardinality_body().to_string();
    let request = parse_search_request(&body).expect("valid request");
    let indices = [INDEX.to_owned()];
    let context = ExecutionContext::cancellable();
    let token = context.clone();
    let reads = Rc::new(Cell::new(0));
    let seen = Rc::clone(&reads);
    take_work();
    let result = test_checkpoints::observe(
        move |stage, _| {
            if stage == Stage::Aggregation {
                seen.set(seen.get() + take_subfield_whole_column_reads_for_test());
                if seen.get() > 0 {
                    token.cancel(cause);
                }
            }
        },
        || run_search_with_context(state, &indices, &request, Some(&context)),
    );
    assert!(context.is_cancelled(), "no poll after the first read");
    let after = take_subfield_whole_column_reads_for_test();
    (result, reads.get() + after)
}

#[test]
fn cancelled_walk_stops_reading() {
    let index = DiskIndex::new(THREE_SEGMENTS);
    healthy_answer(&index.state, &cardinality_body(), [1, 0, 3]);
    let cause = CancelCause::ClientDisconnected;
    let (result, reads) = cancel_after_first_read(&index.state, cause);
    assert!(result.is_err(), "a cancelled search has no answer");
    assert_eq!(reads, 1, "whole columns read by the cancelled walk");
}

#[test]
fn expired_timeout_partial_total() {
    let index = DiskIndex::new(ONE_SEGMENT);
    healthy_answer(&index.state, &cardinality_body(), [1, 0, 1]);
    let cause = CancelCause::QueryTimeout;
    let (result, _) = cancel_after_first_read(&index.state, cause);
    let response = result.expect("an expired timeout is a partial answer");
    let answer = serde_json::to_value(&response).expect("json");
    assert_eq!(answer["timed_out"], true, "{answer}");
    let total = json!({"value": 0, "relation": "gte"});
    assert_eq!(answer["hits"]["total"], total, "{answer}");
    // The fallback computes the aggregations over zero documents.
    let aggregations = json!({"distinct_nom": {"value": 0}});
    assert_eq!(answer["aggregations"], aggregations, "{answer}");
}

/// Lot 1 terms429 (§5.3) : cancel at the first Aggregation poll that
/// follows the first whole-column read of the GENERAL path's disposable
/// validation probe (matched set above 2 048, so the probe runs). The
/// general body is the historical-D3 form (sorted hits + aggs).
fn cancel_general_after_first_read(
    state: &AppState,
    cause: CancelCause,
) -> (Result<SearchResponse, OpenSearchError>, u64, bool) {
    let body = search_body(Form::General).to_string();
    let request = parse_search_request(&body).expect("valid request");
    let indices = [INDEX.to_owned()];
    let context = ExecutionContext::cancellable();
    let token = context.clone();
    let reads = Rc::new(Cell::new(0));
    let seen = Rc::clone(&reads);
    take_work();
    let result = test_checkpoints::observe(
        move |stage, _| {
            if stage == Stage::Aggregation {
                seen.set(seen.get() + take_subfield_whole_column_reads_for_test());
                if seen.get() > 0 {
                    token.cancel(cause);
                }
            }
        },
        || run_search_with_context(state, &indices, &request, Some(&context)),
    );
    let cancelled = context.is_cancelled();
    let after = take_subfield_whole_column_reads_for_test();
    (result, reads.get() + after, cancelled)
}

/// §5.3 precedence, proved against the unreadable column behind the
/// cancellation point: the validation walk stops at the checkpoint
/// after the first segment (1 whole column read) and the terminal
/// cause is the cancellation, not the 500 of the last segment. Before
/// the lot-1 checkpoints the probe read on to the truncated segment
/// and answered 500 without ever observing the cancellation.
#[test]
fn cancelled_validation_stops_before_unreadable_segment() {
    let index = DiskIndex::new(THREE_SEGMENTS);
    healthy_answer(&index.state, &search_body(Form::General), [0, 0, 6]);
    index.truncate_columns(2);
    let (result, reads, cancelled) =
        cancel_general_after_first_read(&index.state, CancelCause::ClientDisconnected);
    assert!(
        cancelled,
        "a poll after the first read must observe the cancel"
    );
    assert!(
        result.is_err(),
        "a cancelled search has no answer: {result:?}"
    );
    assert_eq!(reads, 1, "whole columns read by the cancelled validation");
}

/// Same stop, query-timeout cause: `run_search_with_context` arbitrates
/// to the partial answer (§5.3), never the 500 behind the checkpoint.
#[test]
fn timeout_during_general_validation_is_partial_not_500() {
    let index = DiskIndex::new(THREE_SEGMENTS);
    healthy_answer(&index.state, &search_body(Form::General), [0, 0, 6]);
    index.truncate_columns(2);
    let (result, reads, cancelled) =
        cancel_general_after_first_read(&index.state, CancelCause::QueryTimeout);
    assert!(cancelled);
    assert_eq!(reads, 1, "whole columns read by the timed-out validation");
    let response = result.expect("an expired timeout is a partial answer");
    let answer = serde_json::to_value(&response).expect("json");
    assert_eq!(answer["timed_out"], true, "{answer}");
    let total = json!({"value": 0, "relation": "gte"});
    assert_eq!(answer["hits"]["total"], total, "{answer}");
    assert_eq!(
        answer["aggregations"]["distinct_nom"],
        json!({"value": 0}),
        "{answer}"
    );
}

/// Opposite precedence pin (unchanged by lot 1): when the unreadable
/// segment is read before any checkpoint can observe a cancellation,
/// the 500 still wins and the context was never cancelled.
#[test]
fn unreadable_first_segment_still_500_before_any_cancel() {
    let index = DiskIndex::new(ONE_SEGMENT);
    healthy_answer(&index.state, &search_body(Form::General), [0, 0, 2]);
    index.truncate_columns(0);
    let (result, _reads, cancelled) =
        cancel_general_after_first_read(&index.state, CancelCause::ClientDisconnected);
    assert!(!cancelled, "no poll follows the first (failing) read");
    let error = result.expect_err("the unreadable column fails the search");
    assert_eq!(error.status, 500, "{error:?}");
    assert_eq!(error.error.error_type, QUERY_FAILURE, "{error:?}");
    let caused_by = &error
        .error
        .details
        .as_deref()
        .expect("shard failure details")
        .caused_by;
    assert_eq!(caused_by["reason"], UNREADABLE, "{error:?}");
}

/// Decision D3: the general path reads every segment, so it fails even when
/// the unreadable one holds no matched document.
#[tokio::test]
async fn unreadable_segment_without_match_general() {
    check_unreadable_segment(UNMATCHED_SEGMENT, 1, Form::General).await;
}

/// The doc-values path does not read that segment: its answer stays exact.
#[tokio::test]
async fn unreadable_segment_without_match_doc_values() {
    let index = DiskIndex::new(UNMATCHED_SEGMENT);
    let form = Form::DocValues;
    let healthy = healthy_answer(&index.state, &search_body(form), [1, 0, 6]);
    index.truncate_columns(1);
    let (status, body) = client_answer(&index.state, form, &healthy).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, healthy);
}

/// At the limit, both paths already answer the 500: that must not change.
#[tokio::test]
async fn unreadable_column_at_2048() {
    let index = DiskIndex::new(AT_THE_LIMIT);
    let doc_values = search_body(Form::DocValues);
    let general = search_body(Form::General);
    let doc_values = healthy_answer(&index.state, &doc_values, [1, 0, 0]);
    let general = healthy_answer(&index.state, &general, [0, 0, 0]);
    index.truncate_columns(0);
    assert_unreadable(&index.state, Form::DocValues, &doc_values).await;
    assert_unreadable(&index.state, Form::General, &general).await;
}

fn expected_aggregations(matched: &[&Person]) -> Value {
    let mut pairs: BTreeMap<(String, String), u64> = BTreeMap::new();
    for person in matched {
        let pair = (person.nom.to_lowercase(), person.prenom.to_lowercase());
        *pairs.entry(pair).or_default() += 1;
    }
    let key = |(nom, prenom): &(String, String)| json!({"nom": nom, "prenom": prenom});
    let buckets: Vec<Value> = pairs
        .iter()
        .map(|(pair, count)| json!({"key": key(pair), "doc_count": count}))
        .collect();
    let last = pairs.last_key_value().map(|(pair, _)| key(pair));
    json!({
        "composite": {"after_key": last, "buckets": buckets},
        "distinct_nom": {"value": 5},
        "distinct_prenom": {"value": 3},
    })
}

/// Healthy columns: the answers computed from the documents, and one
/// whole-column read per field and segment, on both paths.
#[tokio::test]
async fn healthy_columns() {
    let index = DiskIndex::new(THREE_SEGMENTS);
    let people = people(THREE_SEGMENTS);
    let everyone = people.iter().flatten();
    let mut matched: Vec<&Person> = everyone.filter(|person| person.matched).collect();
    assert_eq!(matched.len(), 2_049);
    let aggregations = expected_aggregations(&matched);
    let total = json!({"value": 2_049, "relation": "eq"});
    // The sort is stable: equal names stay in document order.
    matched.sort_by_key(|person| person.nom.to_lowercase());

    for (form, work, size) in [
        (Form::DocValues, [1, 0, 6], 0),
        (Form::General, [0, 0, 6], 10),
    ] {
        let healthy = healthy_answer(&index.state, &search_body(form), work);
        assert_eq!(healthy["hits"]["total"], total, "{form:?}");
        assert_eq!(healthy["aggregations"], aggregations, "{form:?}");
        let hits = healthy["hits"]["hits"].as_array().expect("hits");
        assert_eq!(hits.len(), size, "{form:?}");
        for (hit, person) in hits.iter().zip(&matched) {
            assert_eq!(hit["_id"], person.id.as_str());
            assert_eq!(hit["sort"], json!([person.nom.to_lowercase()]));
        }
        let (status, body) = client_answer(&index.state, form, &healthy).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body, healthy, "{form:?}");
    }
}

// ---------------------------------------------------------------------
// Revue lot 2a P1-2 : `size: 0`, `terms` top-level, exclusions
// `term` certifiees, mais tri `NOM.raw`. Le general valide la colonne
// du tri sur tous les segments (2 049 retenus > 2 048, sonde de
// validation du lot 1) ; la voie migree ne la lit jamais. La voie
// migree doit decliner entierement des que le tri exige une colonne.
// Statuts des deux voies affiches avant/apres dommage.
// ---------------------------------------------------------------------

fn lot2a_sort_body() -> Value {
    json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"bool": {"must_not": [{"term": {"SEXE": "M"}}]}},
        "sort": [{"NOM.raw": "asc"}],
        "aggs": {"values": {"terms": {"field": "SEXE", "size": 10}}},
    })
}

fn lot2a_sort_run(state: &AppState, mode: Option<bool>) -> (Result<Value, OpenSearchError>, usize) {
    let request = parse_search_request(&lot2a_sort_body().to_string()).expect("valid request");
    take_doc_values_aggs_served_for_test();
    set_doc_values_aggs_override_for_test(mode);
    let result = run_search_checked(state, &[INDEX.to_owned()], &request);
    set_doc_values_aggs_override_for_test(None);
    let served = take_doc_values_aggs_served_for_test() as usize;
    (
        result.map(|response| serde_json::from_str(&serialized(response)).expect("response JSON")),
        served,
    )
}

fn lot2a_status(result: &Result<Value, OpenSearchError>) -> u16 {
    match result {
        Ok(_) => 200,
        Err(error) => error.status,
    }
}

fn lot2a_sexe_buckets(response: &Value) -> BTreeMap<String, u64> {
    response["aggregations"]["values"]["buckets"]
        .as_array()
        .expect("terms buckets")
        .iter()
        .map(|bucket| {
            (
                bucket["key"].as_str().expect("string key").to_owned(),
                bucket["doc_count"].as_u64().expect("document count"),
            )
        })
        .collect()
}

fn lot2a_assert_column_500(result: &Result<Value, OpenSearchError>, route: &str) {
    let error = result
        .as_ref()
        .expect_err("the unreadable sort column must fail the search");
    assert_eq!(error.status, 500, "{route}: {error:?}");
    assert_eq!(error.error.error_type, QUERY_FAILURE, "{route}: {error:?}");
    let caused_by = &error
        .error
        .details
        .as_deref()
        .expect("shard failure details")
        .caused_by;
    assert_eq!(caused_by["reason"], UNREADABLE, "{route}: {error:?}");
}

#[test]
fn lot2a_sort_subfield_column_truncated_segment_matches_general() {
    // 2 049 matched ("F") + un segment central sans aucun matched.
    let index = DiskIndex::new(UNMATCHED_SEGMENT);
    let (general, served_general) = lot2a_sort_run(&index.state, Some(false));
    let (migrated, healthy_served_migrated) = lot2a_sort_run(&index.state, Some(true));
    let Ok(general) = &general else {
        panic!("healthy general must answer: {general:?}");
    };
    let Ok(migrated) = &migrated else {
        panic!("healthy migrated must answer: {migrated:?}");
    };
    let general_total = general["hits"]["total"]["value"].clone();
    let migrated_total = migrated["hits"]["total"]["value"].clone();
    let general_buckets = lot2a_sexe_buckets(general);
    let migrated_buckets = lot2a_sexe_buckets(migrated);
    println!(
        "healthy: general total={general_total} buckets={general_buckets:?} served={served_general}; \
         migrated total={migrated_total} buckets={migrated_buckets:?} served={healthy_served_migrated}"
    );
    assert_eq!(general_total, json!(2_049), "{general}");
    assert_eq!(general_buckets, BTreeMap::from([("F".to_owned(), 2_049)]));
    assert_eq!(served_general, 0);
    assert_eq!(migrated_total, general_total, "{migrated}");
    assert_eq!(migrated_buckets, general_buckets, "{migrated}");
    // Le tri exige la colonne NOM.raw : pas de service migre, meme
    // intact. Assert apres le volet endommage pour que le rouge
    // affiche les statuts des deux voies dans les deux etats.

    // Colonne du segment sans matched tronquee a 4 octets.
    index.truncate_columns(1);
    let (general, served_general) = lot2a_sort_run(&index.state, Some(false));
    let (migrated, served_migrated) = lot2a_sort_run(&index.state, Some(true));
    println!(
        "damaged: general status={} served={served_general}; \
         migrated status={} served={served_migrated}",
        lot2a_status(&general),
        lot2a_status(&migrated),
    );
    assert_eq!(
        lot2a_status(&migrated),
        lot2a_status(&general),
        "damaged routes must agree: healthy general total={general_total} \
         healthy migrated total={migrated_total} healthy served={healthy_served_migrated}; \
         damaged general={general:?} served={served_general}; \
         migrated={migrated:?} served={served_migrated}"
    );
    lot2a_assert_column_500(&general, "general");
    lot2a_assert_column_500(&migrated, "migrated (declined to general)");
    assert_eq!(
        served_migrated, 0,
        "damaged migrated must decline, never serve"
    );
    assert_eq!(
        healthy_served_migrated, 0,
        "healthy migrated must also decline (sort requires the column); \
         healthy migrated total={migrated_total} buckets={migrated_buckets:?}"
    );
}

// ---------------------------------------------------------------------
// Lot 3 terms429 (§6) : le collecteur streaming sert la forme
// `size: 0` terms/cardinality sur NOM.raw que les doc-values declinent
// (must_not + sous-champ). Contrat F17 herite du general : au-dessus
// de 2 048 retenus, la sonde valide TOUS les segments declarant la
// colonne (decision D3, segment sans matched compris) ; a 2 048, la
// lecture selective des seuls matched. Jamais de 200 partiel : le
// comptage en flux a lieu avant la validation, mais une erreur de
// colonne abandonne la reponse entiere.
// ---------------------------------------------------------------------

fn lot3_body() -> Value {
    json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"bool": {"must_not": [{"term": {"SEXE": "M"}}]}},
        "aggs": {
            "values": {"terms": {"field": "NOM.raw", "size": 10}},
            "distinct_nom": {"cardinality": {"field": "NOM.raw"}},
        },
    })
}

fn lot3_run(state: &AppState, disabled: bool) -> (Result<Value, OpenSearchError>, usize, usize) {
    let request = parse_search_request(&lot3_body().to_string()).expect("valid request");
    take_doc_values_aggs_served_for_test();
    take_streaming_terms_served_for_test();
    set_streaming_terms_disabled_for_test(disabled);
    let result = run_search_checked(state, &[INDEX.to_owned()], &request);
    set_streaming_terms_disabled_for_test(false);
    let dv = take_doc_values_aggs_served_for_test() as usize;
    let streaming = take_streaming_terms_served_for_test() as usize;
    (
        result.map(|response| serde_json::from_str(&serialized(response)).expect("response JSON")),
        dv,
        streaming,
    )
}

fn lot3_without_took(mut response: Value) -> Value {
    response
        .as_object_mut()
        .expect("response object")
        .remove("took");
    response
}

fn lot3_assert_healthy_parity(state: &AppState) -> Value {
    let (streamed, dv, streaming) = lot3_run(state, false);
    let streamed = streamed.expect("healthy streaming answer");
    assert_eq!(
        (dv, streaming),
        (0, 1),
        "lot3 shape must be served by the streaming collector: {streamed}"
    );
    let (general, dv_general, streaming_general) = lot3_run(state, true);
    let general = general.expect("healthy general answer");
    assert_eq!(
        (dv_general, streaming_general),
        (0, 0),
        "the disabled reference must be the historical general path"
    );
    assert_eq!(
        lot3_without_took(streamed.clone()),
        lot3_without_took(general),
        "streaming must answer byte-identical to the general path (took aside)"
    );
    streamed
}

fn lot3_assert_unreadable_both_routes(state: &AppState) {
    for disabled in [false, true] {
        let (result, dv, streaming) = lot3_run(state, disabled);
        assert_eq!(
            (dv, streaming),
            (0, 0),
            "disabled={disabled}: a damaged column is never served"
        );
        lot2a_assert_column_500(&result, if disabled { "general" } else { "streaming" });
    }
}

#[tokio::test]
async fn lot3_unreadable_middle_segment_matches_general() {
    let index = DiskIndex::new(THREE_SEGMENTS);
    let healthy = lot3_assert_healthy_parity(&index.state);
    assert_eq!(healthy["hits"]["total"]["value"], 2_049, "{healthy}");
    index.truncate_columns(1);
    lot3_assert_unreadable_both_routes(&index.state);
}

#[tokio::test]
async fn lot3_unreadable_unmatched_segment_matches_general() {
    // Decision D3 heritee : > 2 048 retenus, le segment central sans
    // aucun matched est valide et son illisibilite echoue la requete.
    let index = DiskIndex::new(UNMATCHED_SEGMENT);
    let healthy = lot3_assert_healthy_parity(&index.state);
    assert_eq!(healthy["hits"]["total"]["value"], 2_049, "{healthy}");
    index.truncate_columns(1);
    lot3_assert_unreadable_both_routes(&index.state);
}

#[tokio::test]
async fn lot3_unreadable_at_2048_matches_general() {
    let index = DiskIndex::new(AT_THE_LIMIT);
    let healthy = lot3_assert_healthy_parity(&index.state);
    assert_eq!(healthy["hits"]["total"]["value"], 2_048, "{healthy}");
    index.truncate_columns(0);
    lot3_assert_unreadable_both_routes(&index.state);
}

/// Cancel at the first Aggregation poll that follows the first
/// whole-column read of the streaming validation probe.
fn lot3_cancel_after_first_read(
    state: &AppState,
    cause: CancelCause,
) -> (Result<SearchResponse, OpenSearchError>, u64, bool) {
    let body = lot3_body().to_string();
    let request = parse_search_request(&body).expect("valid request");
    let indices = [INDEX.to_owned()];
    let context = ExecutionContext::cancellable();
    let token = context.clone();
    let reads = Rc::new(Cell::new(0));
    let seen = Rc::clone(&reads);
    take_work();
    take_streaming_terms_served_for_test();
    let result = test_checkpoints::observe(
        move |stage, _| {
            if stage == Stage::Aggregation {
                seen.set(seen.get() + take_subfield_whole_column_reads_for_test());
                if seen.get() > 0 {
                    token.cancel(cause);
                }
            }
        },
        || run_search_with_context(state, &indices, &request, Some(&context)),
    );
    let cancelled = context.is_cancelled();
    let after = take_subfield_whole_column_reads_for_test();
    (result, reads.get() + after, cancelled)
}

#[test]
fn lot3_cancelled_validation_stops_before_unreadable_segment() {
    let index = DiskIndex::new(THREE_SEGMENTS);
    let _healthy = lot3_assert_healthy_parity(&index.state);
    index.truncate_columns(2);
    let (result, reads, cancelled) =
        lot3_cancel_after_first_read(&index.state, CancelCause::ClientDisconnected);
    assert!(
        cancelled,
        "a poll after the first read must observe the cancel"
    );
    assert!(
        result.is_err(),
        "a cancelled search has no answer: {result:?}"
    );
    assert_eq!(reads, 1, "whole columns read by the cancelled validation");
    assert_eq!(
        take_streaming_terms_served_for_test(),
        0,
        "a cancelled collection is not served"
    );
}

#[test]
fn lot3_timeout_during_validation_is_partial_not_500() {
    let index = DiskIndex::new(THREE_SEGMENTS);
    let _healthy = lot3_assert_healthy_parity(&index.state);
    index.truncate_columns(2);
    let (result, reads, cancelled) =
        lot3_cancel_after_first_read(&index.state, CancelCause::QueryTimeout);
    assert!(cancelled);
    assert_eq!(reads, 1, "whole columns read by the timed-out validation");
    let response = result.expect("an expired timeout is a partial answer");
    let answer = serde_json::to_value(&response).expect("json");
    assert_eq!(answer["timed_out"], true, "{answer}");
    let total = json!({"value": 0, "relation": "gte"});
    assert_eq!(answer["hits"]["total"], total, "{answer}");
    assert_eq!(
        answer["aggregations"]["distinct_nom"],
        json!({"value": 0}),
        "{answer}"
    );
}
