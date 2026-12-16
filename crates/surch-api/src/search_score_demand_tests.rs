//! CPU Lot 3: the score a request really asks for, and the sort options
//! Surch must preserve before it may answer that nothing observes it.
//!
//! Lot 3a — ES 7 `sort` parity at parse time. `track_scores` was accepted
//! by [`super::ES_SEARCH_BODY_KEYS`] and then dropped, and the per-clause
//! options (`missing`, `mode`, `unmapped_type`) were ignored: an option a
//! parser throws away is not a proof of invisibility. With a field sort,
//! `_score` and `max_score` stay `null` unless `track_scores: true`
//! (`SearchPhaseController.java:384-392, 421-428`,
//! `TopDocsCollectorContext.java:278-292`); with `track_scores: true` the
//! returned hits carry their score and `max_score` is the best score of
//! the returned page (the rule `docs/wp-d-matchid/l2b-response-shapes.md`
//! already applies to a scroll page).
//!
//! Lot 3b — one score-demand decision per request
//! ([`super::ScoreDemand`]): a field sort with no `_score` clause, no
//! `min_score` and no `track_scores` prepares no scorer at all, and the
//! answer is unchanged.
//!
//! Every expectation below is checked on EVERY dispatch that can answer
//! the request (each fast path disabled in turn, down to the general
//! path): an option that changes the score, the order or the `sort` values
//! must reach all of them, or the fast paths have to decline it.

use axum::http::Method;
use serde_json::{json, Value};

use super::l1c_tests::{build, lot0b_scrape, lot0b_series, send, serialized, Layout, INDEX};
use super::{
    parse_search_request, run_search, score_demand, set_field_sort_topk_disabled_for_test,
    set_keyword_sort_topk_disabled_for_test, set_ordered_sort_disabled_for_test,
    set_sorted_match_all_top_disabled_for_test, take_field_sort_topk_served_for_test,
    take_keyword_sort_topk_served_for_test, take_scored_documents_for_test,
    take_scorers_prepared_for_test, ScoreDemand, SortMissing, SortMode, SortOrder,
};
use crate::state::AppState;
use crate::{app_router_with_state, AppRouterState};
use surch_index::mapping::FieldType;

/// Deces-shaped corpus: `AGE_DECES` missing on `a3`, `NOM` missing on
/// `a5`, `SEXE` present everywhere but on `a2` (M), so a `match` on
/// `SEXE: F` matches four documents with three distinct ages.
const DOCS: &[(&str, &str)] = &[
    (
        "a1",
        r#"{"UID":"u1","NOM":"ALPHA","SEXE":"F","AGE_DECES":40,"DATE_NAISSANCE":"19800101"}"#,
    ),
    (
        "a2",
        r#"{"UID":"u2","NOM":"BRAVO","SEXE":"M","AGE_DECES":71,"DATE_NAISSANCE":"19850203"}"#,
    ),
    (
        "a3",
        r#"{"UID":"u3","NOM":"CHARLIE","SEXE":"F","DATE_NAISSANCE":"19900101"}"#,
    ),
    (
        "a4",
        r#"{"UID":"u4","NOM":"DELTA","SEXE":"F","AGE_DECES":12,"DATE_NAISSANCE":"19920615"}"#,
    ),
    (
        "a5",
        r#"{"UID":"u5","SEXE":"F","AGE_DECES":55,"DATE_NAISSANCE":"19870401"}"#,
    ),
];

fn corpus() -> Vec<(String, Value)> {
    DOCS.iter()
        .map(|(id, source)| {
            (
                (*id).to_owned(),
                serde_json::from_str(source).expect("json"),
            )
        })
        .collect()
}

async fn deces() -> AppState {
    build(Layout::SingleRamWithDeletes, &corpus(), &[]).await
}

/// A second index, mapped by hand: the deces mapping is `dynamic: false` and
/// carries no `float` / `double` field, and ES reports a different `missing`
/// sentinel for those types.
const MEASURES: &str = "measures";
const MEASURES_MAPPING: &str = r#"{"mappings":{"dynamic":false,"properties":{
    "UID":{"type":"keyword"},"SEXE":{"type":"keyword"},
    "SCORE":{"type":"double"},"RATIO":{"type":"float"}}}}"#;

/// `m1` carries neither float field, so a `_first` / `_last` clause moves it
/// and reports the type's sentinel; `m2` / `m3` carry both.
fn measure_corpus() -> Vec<(String, Value)> {
    vec![
        ("m1".to_owned(), json!({"UID": "u1", "SEXE": "F"})),
        (
            "m2".to_owned(),
            json!({"UID": "u2", "SEXE": "F", "SCORE": 1.5, "RATIO": 0.5}),
        ),
        (
            "m3".to_owned(),
            json!({"UID": "u3", "SEXE": "F", "SCORE": 2.5, "RATIO": 1.5}),
        ),
    ]
}

async fn measures() -> AppState {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(
        &router,
        Method::PUT,
        &format!("/{MEASURES}"),
        MEASURES_MAPPING.to_owned(),
    )
    .await;
    assert_eq!(created["acknowledged"], true, "PUT /{MEASURES}: {created}");
    let mut ndjson = String::new();
    for (id, source) in measure_corpus() {
        ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n"));
    }
    let bulk = send(&router, Method::POST, &format!("/{MEASURES}/_bulk"), ndjson).await;
    assert_eq!(bulk["errors"], false, "bulk failed: {bulk:?}");
    send(
        &router,
        Method::POST,
        &format!("/{MEASURES}/_refresh"),
        String::new(),
    )
    .await;
    state
}

/// The deces `rawsort` root: a scoring query over the four `F` documents.
fn female_query() -> Value {
    json!({"bool": {"must": [{"match": {"SEXE": "F"}}]}})
}

/// Which fast paths a run disables, so one request can be answered by each
/// dispatch in turn.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Dispatch {
    /// The production dispatcher, every fast path enabled.
    Default,
    /// The `/version` term-dictionary walk disabled.
    NoSortedMatchAllTop,
    /// The bounded keyword sort disabled.
    NoKeywordSort,
    /// The field-sort top-K disabled (and the keyword sort, which would
    /// otherwise take the keyword shapes).
    NoFieldSort,
    /// Only the field-sort top-K disabled: a keyword shape must reach the
    /// bounded keyword sort (`NoFieldSort` disables it too).
    NoFieldSortOnly,
    /// The ordered term walk disabled: the field-sort top-K reads its keys
    /// from `_source` instead.
    NoOrderedWalk,
    /// Every field-sorted top-K disabled.
    Reference,
}

/// Applies the switches of `dispatch` for the lifetime of the guard, and
/// restores the default dispatch on drop (a failing assertion must not
/// leak a switch into the next test on this thread).
struct Switches;

impl Switches {
    fn apply(dispatch: Dispatch) -> Self {
        set_sorted_match_all_top_disabled_for_test(matches!(
            dispatch,
            Dispatch::NoSortedMatchAllTop | Dispatch::Reference
        ));
        set_keyword_sort_topk_disabled_for_test(matches!(
            dispatch,
            Dispatch::NoKeywordSort | Dispatch::NoFieldSort | Dispatch::Reference
        ));
        set_field_sort_topk_disabled_for_test(matches!(
            dispatch,
            Dispatch::NoFieldSort | Dispatch::NoFieldSortOnly | Dispatch::Reference
        ));
        set_ordered_sort_disabled_for_test(dispatch == Dispatch::NoOrderedWalk);
        Self
    }
}

impl Drop for Switches {
    fn drop(&mut self) {
        set_sorted_match_all_top_disabled_for_test(false);
        set_keyword_sort_topk_disabled_for_test(false);
        set_field_sort_topk_disabled_for_test(false);
        set_ordered_sort_disabled_for_test(false);
    }
}

/// The serialized answer of every dispatch that can serve `body`, as
/// `(dispatch, answer)`, against any index (a test that needs its own
/// mapping).
fn answers_on(state: &AppState, index: &str, body: &Value) -> Vec<(Dispatch, String)> {
    const DISPATCHES: [Dispatch; 6] = [
        Dispatch::Default,
        Dispatch::NoSortedMatchAllTop,
        Dispatch::NoKeywordSort,
        Dispatch::NoFieldSort,
        Dispatch::NoOrderedWalk,
        Dispatch::Reference,
    ];
    DISPATCHES
        .iter()
        .map(|&dispatch| {
            let _switches = Switches::apply(dispatch);
            let request = parse_search_request(&body.to_string()).expect("valid request");
            let indices = vec![index.to_owned()];
            (dispatch, serialized(run_search(state, &indices, &request)))
        })
        .collect()
}

/// Every dispatch answers the same bytes; returns the parsed answer.
fn same_answer(state: &AppState, body: &Value) -> Value {
    same_answer_on(state, INDEX, body)
}

/// [`same_answer`] against any index.
fn same_answer_on(state: &AppState, index: &str, body: &Value) -> Value {
    let answers = answers_on(state, index, body);
    let (_, expected) = &answers[0];
    for (dispatch, answer) in &answers[1..] {
        assert_eq!(answer, expected, "{dispatch:?} diverged on {body}");
    }
    serde_json::from_str(expected).expect("answer is JSON")
}

fn hit_ids(answer: &Value) -> Vec<String> {
    answer["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id").to_owned())
        .collect()
}

fn sort_column(answer: &Value, clause: usize) -> Vec<Value> {
    answer["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["sort"][clause].clone())
        .collect()
}

/// The `_score` of every hit; a `null` one is a failure, never a `0.0`.
fn hit_scores(answer: &Value) -> Vec<f64> {
    answer["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| {
            hit["_score"]
                .as_f64()
                .unwrap_or_else(|| panic!("a reported hit carries its score: {hit}"))
        })
        .collect()
}

/// The `max_score` ES reports for a page: the best score of its hits.
fn best_of(scores: &[f64]) -> f64 {
    scores.iter().copied().fold(f64::NEG_INFINITY, f64::max)
}

// ---------------------------------------------------------------------------
// Lot 3a: the parse keeps what the request said.
// ---------------------------------------------------------------------------

/// `track_scores` is part of the request, and so is every per-clause
/// option Surch honours: dropping one at parse time made the score-demand
/// decision of Lot 3b unsound.
#[test]
fn sort_options_and_track_scores_survive_parsing() {
    let request = parse_search_request(
        r#"{"track_scores":true,"sort":[
            {"NOM.raw":{"order":"desc","missing":"_first","unmapped_type":"keyword"}},
            {"AGE_DECES":{"missing":0}},
            "DATE_NAISSANCE_NORM"
        ]}"#,
    )
    .expect("valid request");

    assert_eq!(request.track_scores, Some(true), "track_scores was dropped");
    assert_eq!(request.sort[0].order, SortOrder::Desc);
    assert_eq!(request.sort[0].missing, SortMissing::First);
    assert_eq!(request.sort[0].unmapped_type, Some(FieldType::Keyword));
    assert_eq!(request.sort[1].missing, SortMissing::Value(json!(0)));
    assert_eq!(request.sort[1].unmapped_type, None);
    // ES's defaults: `order: asc`, `missing: _last`, no type override.
    assert_eq!(request.sort[2].order, SortOrder::Asc);
    assert_eq!(request.sort[2].missing, SortMissing::Last);
    assert_eq!(request.sort[2].unmapped_type, None);

    let plain = parse_search_request(r#"{"sort":["NOM.raw"]}"#).expect("valid request");
    assert_eq!(plain.track_scores, None);
    assert_eq!(plain.sort[0].missing, SortMissing::Last);
    assert_eq!(plain.sort[0].mode, None);
}

/// `mode` only ever moves a MULTI-valued sort key, which Surch reduces the
/// ES default way (min ascending, max descending) on one path only: an
/// explicit mode is preserved, the two implemented values are accepted,
/// and the modes Surch does not compute are refused as such rather than
/// silently answered with the default order.
#[test]
fn sort_mode_is_preserved_and_unimplemented_modes_are_refused() {
    let request =
        parse_search_request(r#"{"sort":[{"NOM.raw":{"mode":"max"}}]}"#).expect("valid request");
    assert_eq!(request.sort[0].mode, Some(SortMode::Max));

    for mode in ["avg", "sum", "median"] {
        let error = parse_search_request(&format!(
            r#"{{"sort":[{{"AGE_DECES":{{"mode":"{mode}"}}}}]}}"#
        ))
        .expect_err("an unimplemented sort mode must be refused");
        assert_eq!(error.error.error_type, "parsing_exception");
        assert!(
            error.error.reason.contains(mode),
            "the refusal must name the mode: {}",
            error.error.reason
        );
    }

    // ES `SortMode.fromString`: an unknown mode is its own error.
    let error = parse_search_request(r#"{"sort":[{"AGE_DECES":{"mode":"bogus"}}]}"#)
        .expect_err("an unknown sort mode must be refused");
    assert_eq!(error.error.reason, "Unsupported sort mode: [bogus]");
}

/// `track_scores` is a boolean to ES (`parser.booleanValue`); a scalar of
/// another kind is a parse error, never a silent `false`.
#[test]
fn track_scores_must_be_a_boolean() {
    let error = parse_search_request(r#"{"track_scores":"true"}"#)
        .expect_err("a string track_scores must be refused");
    assert_eq!(error.error.error_type, "parsing_exception");
    assert!(
        error.error.reason.contains("track_scores"),
        "{}",
        error.error.reason
    );
}

// ---------------------------------------------------------------------------
// Lot 3a: what `_score` and `max_score` say with a field sort.
// ---------------------------------------------------------------------------

/// A field sort asks for no score: `_score` is `null` on every hit and
/// `max_score` is `null`, whether `track_scores` is absent or `false`.
#[tokio::test]
async fn field_sort_without_track_scores_reports_no_score() {
    let state = deces().await;
    for track_scores in [Value::Null, json!(false)] {
        let mut body = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                              "size": 10, "track_total_hits": true});
        if !track_scores.is_null() {
            body["track_scores"] = track_scores;
        }
        let answer = same_answer(&state, &body);
        assert!(answer["hits"]["max_score"].is_null(), "{body}: {answer}");
        for hit in answer["hits"]["hits"].as_array().expect("hits") {
            assert!(hit["_score"].is_null(), "{body}: {hit}");
        }
    }
}

/// `track_scores: true` on a field sort: every returned hit carries the
/// score the score sort would have given it, and `max_score` is the best
/// score of the returned page.
#[tokio::test]
async fn track_scores_with_a_field_sort_reports_the_page_scores() {
    let state = deces().await;
    let body = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                      "size": 10, "track_scores": true, "track_total_hits": true});
    let answer = same_answer(&state, &body);
    let ids = hit_ids(&answer);
    assert_eq!(ids, ["a4", "a1", "a5", "a3"], "{answer}");

    let scores: Vec<f64> = answer["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| {
            hit["_score"]
                .as_f64()
                .unwrap_or_else(|| panic!("a tracked hit carries its score: {hit}"))
        })
        .collect();
    let max = answer["hits"]["max_score"]
        .as_f64()
        .unwrap_or_else(|| panic!("max_score is tracked: {answer}"));
    let best = scores.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    assert_eq!(
        max, best,
        "max_score is the best score of the page: {answer}"
    );

    // The score is the one the SAME document gets under the default sort,
    // so `track_scores` reports a score, it does not compute another one.
    let scored = same_answer(
        &state,
        &json!({"query": female_query(), "size": 10, "track_total_hits": true}),
    );
    for hit in answer["hits"]["hits"].as_array().expect("hits") {
        let id = hit["_id"].as_str().expect("_id");
        let reference = scored["hits"]["hits"]
            .as_array()
            .expect("hits")
            .iter()
            .find(|other| other["_id"] == id)
            .unwrap_or_else(|| panic!("{id} in the score-sorted answer"));
        assert_eq!(
            hit["_score"].as_f64().map(f64::to_bits),
            reference["_score"].as_f64().map(f64::to_bits),
            "{id}: {answer}"
        );
    }
    // A field sort still wins over the score: the order is the age order.
    assert_eq!(
        sort_column(&answer, 0),
        [json!(12), json!(40), json!(55), json!(i64::MAX)]
    );
}

/// A paged field sort reports the score of the page it returned, and the
/// hits outside the page keep their place: `track_scores` never reorders.
#[tokio::test]
async fn track_scores_does_not_reorder_and_follows_the_page() {
    let state = deces().await;
    let body = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                      "from": 1, "size": 2, "track_scores": true});
    let answer = same_answer(&state, &body);
    assert_eq!(hit_ids(&answer), ["a1", "a5"], "{answer}");
    let scores: Vec<f64> = answer["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_score"].as_f64().expect("score"))
        .collect();
    let max = answer["hits"]["max_score"].as_f64().expect("max_score");
    assert_eq!(
        max,
        scores.iter().copied().fold(f64::NEG_INFINITY, f64::max)
    );
}

/// With a `_score` clause inside a field sort the hits carry their score
/// whatever `track_scores` says: the clause itself is the request.
#[tokio::test]
async fn a_score_sort_clause_reports_the_score_without_track_scores() {
    let state = deces().await;
    let body = json!({"query": female_query(),
                      "sort": [{"AGE_DECES": "asc"}, {"_score": "desc"}], "size": 10});
    let answer = same_answer(&state, &body);
    for hit in answer["hits"]["hits"].as_array().expect("hits") {
        assert!(hit["_score"].is_number(), "{hit}");
    }
}

/// CPU Lot 3a review (P1-2): a query Surch never scores (`range`, `exists`,
/// `terms` are constant-score queries in ES) still has a score — its boost,
/// `1.0` here. A request that reports it (`track_scores`, a `_score` clause)
/// reports that constant on both sides: `_score: 1.0` on every hit and
/// `max_score: 1.0`. `null` scores next to a numeric `max_score` is a shape
/// ES 7 cannot render.
#[tokio::test]
async fn track_scores_on_a_constant_score_query_reports_the_es_constant() {
    let state = deces().await;
    let cases = [
        ("range", json!({"range": {"AGE_DECES": {"gte": 40}}})),
        ("exists", json!({"exists": {"field": "NOM"}})),
        ("terms", json!({"terms": {"SEXE": ["F"]}})),
    ];
    for (name, query) in cases {
        let mut body = json!({"query": query.clone(), "sort": [{"NOM.raw": {"order": "asc"}}],
                              "size": 10, "track_scores": true, "track_total_hits": true});
        let tracked = same_answer(&state, &body);
        let hits = tracked["hits"]["hits"].as_array().expect("hits");
        assert!(!hits.is_empty(), "{name}: no hit to check: {tracked}");
        for hit in hits {
            assert_eq!(
                hit["_score"],
                json!(1.0),
                "{name}: ES reports the constant score: {tracked}"
            );
        }
        assert_eq!(
            tracked["hits"]["max_score"],
            json!(1.0),
            "{name}: `max_score` is the same constant: {tracked}"
        );

        // `track_scores` reports the score, it never moves a document.
        body.as_object_mut().expect("object").remove("track_scores");
        let plain = same_answer(&state, &body);
        assert_eq!(hit_ids(&plain), hit_ids(&tracked), "{name}: {body}");
        assert_eq!(
            plain["hits"]["total"], tracked["hits"]["total"],
            "{name}: {body}"
        );
        assert_eq!(
            sort_column(&plain, 0),
            sort_column(&tracked, 0),
            "{name}: {body}"
        );
        for hit in plain["hits"]["hits"].as_array().expect("hits") {
            assert!(
                hit["_score"].is_null(),
                "{name}: a field sort without `track_scores` reports no score: {hit}"
            );
        }

        // A `_score` clause reads the same constant: the hit and its `sort`
        // entry agree, as ES renders them.
        let with_score_sort = json!({"query": query, "sort": [{"NOM.raw": "asc"}, {"_score": "desc"}],
                   "size": 10});
        let clause = same_answer(&state, &with_score_sort);
        for hit in clause["hits"]["hits"].as_array().expect("hits") {
            assert_eq!(hit["_score"], json!(1.0), "{name}: {clause}");
            assert_eq!(hit["sort"][1], json!(1.0), "{name}: {clause}");
        }
        assert!(
            clause["hits"]["max_score"].is_null(),
            "{name}: no `track_scores`, no `max_score`: {clause}"
        );
    }
}

/// CPU Lot 3a review (P1-2, residual): a `function_score` WRAPPER is the
/// deces-backend shape — `{"function_score":{"query":{"range":…}}}`. The
/// wrapper delegates to the inner query, so the request asks for a field
/// sort and the answer computes each hit's score anyway (the inner constant
/// 1.0, since an empty `function_score` scores its sub-query); a request
/// that reports it (`track_scores`, a `_score` clause) must therefore render
/// that score on the hit, exactly the value a `_score` clause sorts on. A
/// numeric `max_score` beside `_score: null` hits is a shape ES 7 cannot
/// render, whatever the wrapper.
#[tokio::test]
async fn track_scores_through_a_wrapper_reports_the_score_it_computed() {
    let state = deces().await;
    let cases = [
        (
            "function_score/range",
            json!({"function_score": {"query": {"range": {"AGE_DECES": {"gte": 40}}}}}),
        ),
        (
            "function_score/exists",
            json!({"function_score": {"query": {"exists": {"field": "NOM"}}}}),
        ),
        (
            "function_score/terms",
            json!({"function_score": {"query": {"terms": {"SEXE": ["F"]}}}}),
        ),
        (
            "function_score/bool-filter",
            json!({"function_score": {"query": {"bool": {
                "filter": [{"range": {"AGE_DECES": {"gte": 40}}}]
            }}}}),
        ),
    ];
    for (name, query) in cases {
        let tracked = same_answer(
            &state,
            &json!({"query": query.clone(), "sort": [{"NOM.raw": "asc"}],
                    "size": 10, "track_scores": true, "track_total_hits": true}),
        );
        let hits = tracked["hits"]["hits"].as_array().expect("hits");
        assert!(!hits.is_empty(), "{name}: no hit to check: {tracked}");
        let scores = hit_scores(&tracked);
        assert_eq!(
            tracked["hits"]["max_score"].as_f64(),
            Some(best_of(&scores)),
            "{name}: `max_score` is the best score of the page it returned: {tracked}"
        );

        // `track_scores` reports a score, it moves nothing.
        let plain = same_answer(
            &state,
            &json!({"query": query.clone(), "sort": [{"NOM.raw": "asc"}],
                    "size": 10, "track_total_hits": true}),
        );
        assert_eq!(hit_ids(&plain), hit_ids(&tracked), "{name}: {plain}");
        assert_eq!(
            plain["hits"]["total"], tracked["hits"]["total"],
            "{name}: {plain}"
        );
        assert_eq!(
            sort_column(&plain, 0),
            sort_column(&tracked, 0),
            "{name}: {plain}"
        );
        assert!(
            plain["hits"]["max_score"].is_null(),
            "{name}: no `track_scores`, no `max_score`: {plain}"
        );
        for hit in plain["hits"]["hits"].as_array().expect("hits") {
            assert!(
                hit["_score"].is_null(),
                "{name}: a field sort without `track_scores` reports no score: {hit}"
            );
        }

        // A `_score` clause reads the same computed score: the hit and its
        // `sort` entry agree, as ES renders them.
        let clause = same_answer(
            &state,
            &json!({"query": query, "sort": [{"NOM.raw": "asc"}, {"_score": "desc"}],
                    "size": 10, "track_total_hits": true}),
        );
        let clause_scores = hit_scores(&clause);
        for hit in clause["hits"]["hits"].as_array().expect("hits") {
            assert_eq!(
                hit["_score"], hit["sort"][1],
                "{name}: the hit reports the score its `_score` clause sorted on: {hit}"
            );
        }
        assert!(
            clause["hits"]["max_score"].is_null(),
            "{name}: no `track_scores`, no `max_score`: {clause}"
        );
        // Same documents, same query, one score: `track_scores` and a
        // `_score` clause read it from the same place.
        for (hit, score) in clause["hits"]["hits"]
            .as_array()
            .expect("hits")
            .iter()
            .zip(&clause_scores)
        {
            let id = hit["_id"].as_str().expect("_id");
            let tracked_hit = hits
                .iter()
                .find(|other| other["_id"] == id)
                .unwrap_or_else(|| panic!("{name}: {id} in the tracked answer: {tracked}"));
            assert_eq!(
                tracked_hit["_score"].as_f64(),
                Some(*score),
                "{name}: {id} reports one score on both sides"
            );
        }
    }
}

/// The deces-backend request of the review, byte for byte: a `range` under a
/// `function_score`, sorted on `NOM.raw`, `track_scores: true`. ES 7 scores
/// it the inner constant (`1.0`) times the empty function set
/// (`CustomBoostFactorScorer.score`, no function => the sub-query score), so
/// every hit carries `_score: 1.0` and `max_score` is that same `1.0` — the
/// score the answer already computed for the document.
#[tokio::test]
async fn the_deces_function_score_sort_reports_the_constant_it_computed() {
    let state = deces().await;
    let body = json!({"query": {"function_score": {"query": {"range": {"AGE_DECES": {"gte": 40}}}}},
                      "sort": [{"NOM.raw": "asc"}], "size": 10, "track_scores": true,
                      "track_total_hits": true});
    let answer = same_answer(&state, &body);
    assert_eq!(hit_ids(&answer), ["a1", "a2", "a5"], "{answer}");
    assert_eq!(answer["hits"]["total"]["value"], json!(3), "{answer}");
    for hit in answer["hits"]["hits"].as_array().expect("hits") {
        assert_eq!(
            hit["_score"],
            json!(1.0),
            "the inner constant 1.0 is the score: {hit}"
        );
    }
    assert_eq!(answer["hits"]["max_score"], json!(1.0), "{answer}");
}

// ---------------------------------------------------------------------------
// Lot 3a: `missing`.
// ---------------------------------------------------------------------------

/// ES `missing` on a keyword sort: `_last` (the default) keeps a document
/// without a value after every document with one, `_first` puts it before,
/// in both directions.
#[tokio::test]
async fn missing_first_and_last_on_a_keyword_sort() {
    let state = deces().await;
    let keyword = |missing: Value| {
        let mut clause = json!({"order": "asc"});
        if !missing.is_null() {
            clause["missing"] = missing;
        }
        json!({"query": female_query(), "sort": [{"NOM.raw": clause}], "size": 10})
    };

    // Default (`_last`): `a5` carries no `NOM`.
    let last = same_answer(&state, &keyword(Value::Null));
    assert_eq!(hit_ids(&last), ["a1", "a3", "a4", "a5"], "{last}");
    assert_eq!(
        sort_column(&last, 0),
        [
            json!("alpha"),
            json!("charlie"),
            json!("delta"),
            Value::Null
        ]
    );
    // An explicit `_last` answers the same as the default.
    assert_eq!(same_answer(&state, &keyword(json!("_last"))), last);

    let first = same_answer(&state, &keyword(json!("_first")));
    assert_eq!(hit_ids(&first), ["a5", "a1", "a3", "a4"], "{first}");

    let descending = same_answer(
        &state,
        &json!({"query": female_query(), "sort": [{"NOM.raw": {"order": "desc", "missing": "_first"}}],
                "size": 10}),
    );
    assert_eq!(
        hit_ids(&descending),
        ["a5", "a4", "a3", "a1"],
        "{descending}"
    );
}

/// CPU Lot 3a review (P1-3): a custom `missing` on a keyword sort is the
/// absent document's key AND its reported `sort` value — the declared value
/// as itself, on every dispatch. The bounded keyword path used to print
/// `null` there while the reference path printed the value.
#[tokio::test]
async fn custom_missing_on_a_keyword_sort_reaches_every_dispatch() {
    let state = deces().await;
    let ascending = same_answer(
        &state,
        &json!({"query": female_query(),
                "sort": [{"NOM.raw": {"order": "asc", "missing": "aaa"}}], "size": 10}),
    );
    assert_eq!(hit_ids(&ascending), ["a5", "a1", "a3", "a4"], "{ascending}");
    assert_eq!(
        sort_column(&ascending, 0),
        [
            json!("aaa"),
            json!("alpha"),
            json!("charlie"),
            json!("delta")
        ],
        "a custom `missing` is the reported sort value: {ascending}"
    );

    // Descending: the declared value still decides the position — a small
    // one now sorts the absent document last — and is still what the hit
    // reports.
    let descending = same_answer(
        &state,
        &json!({"query": female_query(),
                "sort": [{"NOM.raw": {"order": "desc", "missing": "aaa"}}], "size": 10}),
    );
    assert_eq!(
        hit_ids(&descending),
        ["a4", "a3", "a1", "a5"],
        "{descending}"
    );
    assert_eq!(
        sort_column(&descending, 0),
        [
            json!("delta"),
            json!("charlie"),
            json!("alpha"),
            json!("aaa")
        ],
        "{descending}"
    );
}

/// ES `missing` on a numeric sort: the absent document takes the declared
/// value, so it is ordered and reported as if the field carried it.
#[tokio::test]
async fn missing_custom_value_on_a_numeric_sort() {
    let state = deces().await;
    let body = json!({"query": female_query(),
                      "sort": [{"AGE_DECES": {"order": "asc", "missing": 20}}], "size": 10});
    let answer = same_answer(&state, &body);
    assert_eq!(hit_ids(&answer), ["a4", "a3", "a1", "a5"], "{answer}");
    assert_eq!(
        sort_column(&answer, 0),
        [json!(12), json!(20), json!(40), json!(55)],
        "{answer}"
    );
}

/// A numeric sort reports ES's `_last` sentinel for an absent value
/// (`Long.MAX_VALUE` ascending, `Long.MIN_VALUE` descending); `_first`
/// swaps it, in both directions.
#[tokio::test]
async fn missing_first_swaps_the_numeric_sentinel() {
    let state = deces().await;
    let ascending = same_answer(
        &state,
        &json!({"query": female_query(), "sort": [{"AGE_DECES": {"order": "asc", "missing": "_first"}}],
                "size": 10}),
    );
    assert_eq!(hit_ids(&ascending), ["a3", "a4", "a1", "a5"], "{ascending}");
    assert_eq!(
        sort_column(&ascending, 0),
        [json!(i64::MIN), json!(12), json!(40), json!(55)],
        "{ascending}"
    );

    let descending = same_answer(
        &state,
        &json!({"query": female_query(), "sort": [{"AGE_DECES": {"order": "desc", "missing": "_first"}}],
                "size": 10}),
    );
    assert_eq!(
        hit_ids(&descending),
        ["a3", "a5", "a1", "a4"],
        "{descending}"
    );
    assert_eq!(
        sort_column(&descending, 0),
        [json!(i64::MAX), json!(55), json!(40), json!(12)],
        "{descending}"
    );
}

/// CPU Lot 3a review (P1-4): `missing: "_first"` on a `float` / `double`
/// sort reports ES 7's sentinel for the absent document — `-Infinity`
/// ascending, `Infinity` descending — as integers and dates already do; the
/// default `_last` reports the other one. The document with no value moves
/// first with `_first` in BOTH orders, and last with `_last`.
#[tokio::test]
async fn missing_first_on_a_float_sort_reports_the_es_sentinel() {
    let state = measures().await;
    let body = |field: &str, order: &str, missing: &str| {
        let mut clause = serde_json::Map::new();
        clause.insert(
            field.to_owned(),
            json!({"order": order, "missing": missing}),
        );
        json!({"query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
               "sort": [Value::Object(clause)], "size": 10})
    };

    for (field, low, high) in [("SCORE", 1.5, 2.5), ("RATIO", 0.5, 1.5)] {
        let ascending = same_answer_on(&state, MEASURES, &body(field, "asc", "_first"));
        assert_eq!(
            hit_ids(&ascending),
            ["m1", "m2", "m3"],
            "{field}: {ascending}"
        );
        assert_eq!(
            sort_column(&ascending, 0),
            [json!("-Infinity"), json!(low), json!(high)],
            "{field}: `_first` reports ES's ascending sentinel: {ascending}"
        );

        let descending = same_answer_on(&state, MEASURES, &body(field, "desc", "_first"));
        assert_eq!(
            hit_ids(&descending),
            ["m1", "m3", "m2"],
            "{field}: {descending}"
        );
        assert_eq!(
            sort_column(&descending, 0),
            [json!("Infinity"), json!(high), json!(low)],
            "{field}: `_first` reports ES's descending sentinel: {descending}"
        );

        // The default `_last` keeps the other sentinel, and moves the
        // absent document to the other side.
        let last = same_answer_on(&state, MEASURES, &body(field, "asc", "_last"));
        assert_eq!(hit_ids(&last), ["m2", "m3", "m1"], "{field}: {last}");
        assert_eq!(
            sort_column(&last, 0),
            [json!(low), json!(high), json!("Infinity")],
            "{field}: {last}"
        );
    }

    // The clause reaches the field-sort top-K, which renders through the
    // same `sort_value_for_type` as the reference path.
    let request =
        parse_search_request(&body("SCORE", "asc", "_first").to_string()).expect("valid request");
    let indices = vec![MEASURES.to_owned()];
    {
        let _switches = Switches::apply(Dispatch::Default);
        take_field_sort_topk_served_for_test();
        run_search(&state, &indices, &request);
        assert_eq!(
            take_field_sort_topk_served_for_test(),
            1,
            "the field-sort path must serve a `double` sort clause"
        );
    }
}

// ---------------------------------------------------------------------------
// Lot 3a: `mode` and `unmapped_type`.
// ---------------------------------------------------------------------------

/// An explicit `mode` is only computed where Surch reduces a multi-valued
/// key at all: every other dispatch declines it to the general path rather
/// than answering with its own default reduction.
#[tokio::test]
async fn explicit_sort_mode_reaches_the_same_answer_on_every_path() {
    let state = deces().await;
    let body = json!({"query": female_query(),
                      "sort": [{"NOM.raw": {"order": "asc", "mode": "min"}}, {"AGE_DECES": "desc"}],
                      "size": 10});
    let answer = same_answer(&state, &body);
    assert_eq!(hit_ids(&answer), ["a1", "a3", "a4", "a5"], "{answer}");
}

/// `unmapped_type` types an unmapped sort clause: the sort value is that
/// type's missing value (`Long.MAX_VALUE` for a numeric type, `null` for a
/// keyword), which is exactly what the field's doc values would report.
#[tokio::test]
async fn unmapped_type_types_the_missing_sort_value() {
    let state = deces().await;
    let numeric = same_answer(
        &state,
        &json!({"query": female_query(),
                "sort": [{"NOT_MAPPED": {"order": "asc", "unmapped_type": "long"}}], "size": 10}),
    );
    assert_eq!(
        sort_column(&numeric, 0),
        vec![json!(i64::MAX); 4],
        "{numeric}"
    );

    let keyword = same_answer(
        &state,
        &json!({"query": female_query(),
                "sort": [{"NOT_MAPPED": {"order": "asc", "unmapped_type": "keyword"}}], "size": 10}),
    );
    assert_eq!(sort_column(&keyword, 0), vec![Value::Null; 4], "{keyword}");

    // Without a type the clause reads no value at all: Surch's historical
    // `null`, kept byte-identical on every path.
    let untyped = same_answer(
        &state,
        &json!({"query": female_query(), "sort": [{"NOT_MAPPED": "asc"}], "size": 10}),
    );
    assert_eq!(sort_column(&untyped, 0), vec![Value::Null; 4], "{untyped}");
}

// ---------------------------------------------------------------------------
// Lot 3b: one score-demand decision per request.
// ---------------------------------------------------------------------------

/// A field sort with no score consumer prepares no scorer and records no
/// scoring phase, and its answer is the reference answer. `min_score` is a
/// consumer: the same shape scores again, on the same path.
#[tokio::test]
async fn a_sort_only_request_prepares_no_scorer() {
    let state = deces().await.for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    let body = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                      "size": 10, "track_total_hits": true});

    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_scorers_prepared_for_test();
    take_scored_documents_for_test();
    take_field_sort_topk_served_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    assert_eq!(
        take_field_sort_topk_served_for_test(),
        1,
        "the field-sort path must serve this shape: {body}"
    );
    assert_eq!(
        take_scorers_prepared_for_test(),
        0,
        "a field sort with no score consumer prepared a scorer: {scrape}"
    );
    assert_eq!(
        take_scored_documents_for_test(),
        0,
        "a field sort with no score consumer scored a document: {scrape}"
    );
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_dbg_scoring_us_count{path=\"topk_field_sort\"}"
        ),
        None,
        "the scoring phase must be absent: {scrape}"
    );

    // `min_score` reads every candidate's score: the phase is back.
    let filtered = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                          "size": 10, "min_score": 0});
    let request = parse_search_request(&filtered.to_string()).expect("valid request");
    take_scorers_prepared_for_test();
    take_scored_documents_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    assert_eq!(
        take_scorers_prepared_for_test(),
        1,
        "min_score must prepare a scorer: {scrape}"
    );
    assert_eq!(
        take_scored_documents_for_test(),
        4,
        "min_score scores every candidate: {scrape}"
    );
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_dbg_scoring_us_count{path=\"topk_field_sort\"}"
        ),
        Some(1.0),
        "min_score keeps the scoring phase: {scrape}"
    );

    // Whether a scorer ran, the bytes are the reference bytes: field sort
    // order, `_score` and `max_score` `null`.
    let answer = same_answer(&state, &body);
    assert_eq!(hit_ids(&answer), ["a4", "a1", "a5", "a3"], "{answer}");
    assert_eq!(
        sort_column(&answer, 0),
        [json!(12), json!(40), json!(55), json!(i64::MAX)]
    );
    assert_eq!(answer["hits"]["max_score"], Value::Null, "{answer}");
}

/// `track_scores` is a consumer of the page only: the returned hits keep
/// their score, and the documents outside the page are never scored.
#[tokio::test]
async fn track_scores_scores_the_page_and_nothing_else() {
    let state = deces().await.for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    let body = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                      "size": 1, "track_scores": true});

    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_scorers_prepared_for_test();
    take_scored_documents_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    assert_eq!(
        take_scorers_prepared_for_test(),
        1,
        "track_scores must prepare a scorer: {scrape}"
    );
    assert_eq!(
        take_scored_documents_for_test(),
        1,
        "only the returned page is scored: {scrape}"
    );
    let answer = same_answer(&state, &body);
    assert_eq!(hit_ids(&answer), ["a4"], "{answer}");
    assert!(
        answer["hits"]["hits"][0]["_score"].is_number(),
        "the tracked hit carries its score: {answer}"
    );
    assert_eq!(
        answer["hits"]["max_score"], answer["hits"]["hits"][0]["_score"],
        "max_score is the page's best (here its only) score: {answer}"
    );
}

/// The bounded keyword sort follows the same demand: `track_scores` is a
/// consumer of the page only, and a request with no consumer at all
/// prepares no scorer and records no scoring phase.
#[tokio::test]
async fn a_keyword_sort_scores_the_page_only_when_tracked() {
    let state = deces().await.for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    let _switches = Switches::apply(Dispatch::NoFieldSortOnly);

    let tracked = json!({"query": female_query(), "sort": [{"NOM.raw": "asc"}],
                         "size": 1, "track_scores": true});
    let request = parse_search_request(&tracked.to_string()).expect("valid request");
    take_keyword_sort_topk_served_for_test();
    take_scorers_prepared_for_test();
    take_scored_documents_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    assert_eq!(
        take_keyword_sort_topk_served_for_test(),
        1,
        "the keyword sort must serve this shape: {tracked}"
    );
    assert_eq!(
        take_scorers_prepared_for_test(),
        1,
        "track_scores must prepare a scorer: {scrape}"
    );
    assert_eq!(
        take_scored_documents_for_test(),
        1,
        "only the returned page is scored: {scrape}"
    );

    let plain = json!({"query": female_query(), "sort": [{"NOM.raw": "asc"}],
                       "size": 1, "track_total_hits": true});
    let request = parse_search_request(&plain.to_string()).expect("valid request");
    take_keyword_sort_topk_served_for_test();
    take_scorers_prepared_for_test();
    take_scored_documents_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    assert_eq!(take_keyword_sort_topk_served_for_test(), 1, "{plain}");
    assert_eq!(
        take_scorers_prepared_for_test(),
        0,
        "a keyword sort with no score consumer prepared a scorer: {scrape}"
    );
    assert_eq!(
        take_scored_documents_for_test(),
        0,
        "a keyword sort with no score consumer scored a document: {scrape}"
    );
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_dbg_scoring_us_count{path=\"topk_keyword_sort\"}"
        ),
        None,
        "the scoring phase must be absent: {scrape}"
    );
}

// ---------------------------------------------------------------------------
// Lot 3a review (P1-1): the consumers Surch accepts and does not implement.
// ---------------------------------------------------------------------------

/// `explain`, `rescore`, `collapse`, `search_after`, `profile`, `suggest` and
/// `script_fields` are body keys ES reads the score from. Surch accepts them
/// (`ES_SEARCH_BODY_KEYS`) and never reads them, so the request must be
/// answered with the pre-lot scoring behaviour: every candidate scored, on
/// every dispatch, never the score-free shortcut. (`trigger` stands for the
/// key under test.)
#[tokio::test]
async fn declared_unimplemented_score_consumers_keep_the_reference_scoring() {
    let state = deces().await.for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    let cases: [(&str, Value); 7] = [
        ("explain", json!(true)),
        (
            "rescore",
            json!({"window_size": 10, "query": {"rescore_query": {"match_all": {}}}}),
        ),
        ("collapse", json!({"field": "NOM.raw"})),
        ("search_after", json!(["alpha", 1.23])),
        ("profile", json!(true)),
        (
            "suggest",
            json!({"suggestion": {"text": "alpha", "term": {"field": "NOM"}}}),
        ),
        (
            "script_fields",
            json!({"doubled": {"script": {"source": "doc['AGE_DECES'].value"}}}),
        ),
    ];

    for (key, value) in cases {
        // The field-sort top-K of the same request without the key prepares
        // no scorer (Lot 3b); with a declared consumer it must score every
        // candidate, exactly as before the lot.
        let mut body = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                              "size": 10, "track_total_hits": true});
        body[key] = value.clone();
        let request = parse_search_request(&body.to_string()).expect("valid request");
        assert_eq!(request.unconsumed_score_keys, vec![key], "`{key}`");
        assert_eq!(
            score_demand(&request),
            ScoreDemand::RequiredForSelection,
            "`{key}` reads the score in ES"
        );
        take_scorers_prepared_for_test();
        take_scored_documents_for_test();
        take_field_sort_topk_served_for_test();
        let scrape = lot0b_scrape(|| {
            run_search(&state, &indices, &request);
        });
        assert_eq!(
            take_field_sort_topk_served_for_test(),
            1,
            "the field-sort path must still serve `{key}`: {body}"
        );
        assert_eq!(
            take_scorers_prepared_for_test(),
            1,
            "`{key}` declares a score consumer: the scorer must be prepared: {scrape}"
        );
        assert_eq!(
            take_scored_documents_for_test(),
            4,
            "`{key}`: every candidate is scored, as before the lot: {scrape}"
        );

        // The bounded keyword sort reads the same decision.
        let mut keyword = json!({"query": female_query(), "sort": [{"NOM.raw": "asc"}],
                                 "size": 1});
        keyword[key] = value;
        {
            let _switches = Switches::apply(Dispatch::NoFieldSortOnly);
            let request = parse_search_request(&keyword.to_string()).expect("valid request");
            take_keyword_sort_topk_served_for_test();
            take_scorers_prepared_for_test();
            take_scored_documents_for_test();
            let scrape = lot0b_scrape(|| {
                run_search(&state, &indices, &request);
            });
            assert_eq!(
                take_keyword_sort_topk_served_for_test(),
                1,
                "the keyword sort must serve `{key}`: {keyword}"
            );
            assert_eq!(
                take_scorers_prepared_for_test(),
                1,
                "`{key}` on the keyword sort must prepare a scorer: {scrape}"
            );
            assert_eq!(
                take_scored_documents_for_test(),
                4,
                "`{key}` on the keyword sort scores every candidate: {scrape}"
            );
        }

        // Whatever the dispatch, the answer is unchanged by the declared key:
        // Surch still ignores it, it only refuses to skip the scoring.
        let without = json!({"query": female_query(), "sort": [{"AGE_DECES": "asc"}],
                             "size": 10, "track_total_hits": true});
        assert_eq!(
            same_answer(&state, &body),
            same_answer(&state, &without),
            "`{key}` must not change the answer"
        );
    }
}
