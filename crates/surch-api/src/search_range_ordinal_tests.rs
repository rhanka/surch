//! CPU lot 4a.2 guards: a `range` clause that a selective sibling clause has
//! already restricted (`within`) reads the certified lexical column of those
//! candidates ([`super::restricted_range_ordinal_candidates`]) instead of
//! walking the range's term dictionary and unioning its postings.
//!
//! Every case asserts the two regimes return the SAME bytes — hits, `total`,
//! order — and, where the layout has no deletes, the same documents as the
//! `_source` oracle ([`query_matches`], which is what the sibling arm
//! verifies). The cost choice itself is pinned at the `_source` arm's
//! threshold: 2 047 / 2 048 candidates stay on that arm, 2 049 cross into the
//! column, and all three answer identically.

use std::collections::BTreeSet;

use axum::http::Method;
use serde_json::{json, Value};

use super::l1c_tests::{
    build, lot0b_scrape, lot0b_series, send, serialized, Layout, INDEX, LAYOUTS,
};
use super::{
    parse_search_request, query_matches, run_search, run_search_checked,
    set_range_ordinal_disabled_for_test, set_term_scan_source_check_max_for_test,
    take_range_ordinal_estimates_for_test, take_range_ordinal_served_for_test,
};
use crate::state::{set_subfield_read_fail_for_test, AppState};
use crate::{app_router_with_state, AppRouterState};

const DECES_INDEX_REAL: &str =
    include_str!("../../../tests/matchid_compat/deces/mapping_real.json");

const NOMS: [&str; 3] = ["DUPONT", "Dupond", "LE GALL"];
const DEPARTEMENTS: [&str; 3] = ["75", "42", "69"];

/// One deces document: `UID`, optionally `SEXE`, `DEPARTEMENT_DECES` and a
/// `DATE_NAISSANCE` value (with its `_NORM` twin, which the certificate must
/// never assimilate). `NOM` keeps a `.raw` keyword sub-field with a
/// normaliser in the fixture, so the refusal cases have a real field.
fn doc(uid: usize, sexe: Option<&str>, departement: Option<&str>, date: Option<&str>) -> Value {
    let mut source = json!({"UID": format!("uid{uid:05}"), "NOM": NOMS[uid % NOMS.len()]});
    if let Some(sexe) = sexe {
        source["SEXE"] = json!(sexe);
    }
    if let Some(departement) = departement {
        source["DEPARTEMENT_DECES"] = json!(departement);
    }
    if let Some(date) = date {
        source["DATE_NAISSANCE"] = json!(date);
        // `yyyyMMdd`, and nothing else: the `date` field must stay out of
        // every lexical decision (`""` would not parse).
        if date.len() == 8 && date.bytes().all(|byte| byte.is_ascii_digit()) {
            source["DATE_NAISSANCE_NORM"] = json!(date);
        }
    }
    source
}

/// The boundary corpus: exactly 2 047 / 2 048 / 2 049 documents per keyword
/// department, so a `term` sibling clause produces a `within` of exactly that
/// size around the `_source` arm's 2 048 threshold. Dates are inserted in
/// descending order — the segment's local codes are never in lexical order —
/// and one document in thirteen carries no date at all.
fn boundary_corpus() -> Vec<(String, Value)> {
    let mut docs = Vec::new();
    for (departement, count) in [("75", 2_047_usize), ("42", 2_048), ("69", 2_049)] {
        for index in 0..count {
            let date = (index % 13 != 7).then(|| {
                let year = 1999 - (index % 60) as u32;
                format!("{year}{:02}{:02}", 1 + index % 12, 1 + index % 28)
            });
            let number = docs.len();
            docs.push((
                format!("d{number:05}"),
                doc(number, None, Some(departement), date.as_deref()),
            ));
        }
    }
    docs
}

/// A mixed corpus for the shape cases: `SEXE` and `DEPARTEMENT_DECES` drive
/// the `within` (a third of the documents are feminine, and the departments
/// cut across that third, so the sibling conjunction keeps about a ninth of
/// them), dates cycle through values inside and outside the tested windows,
/// and every fifth document carries none. (The empty
/// value has its own case: it disqualifies its segment's certificate, see
/// [`lot4a_an_empty_value_keeps_the_term_walk`].)
fn small_corpus() -> Vec<(String, Value)> {
    const DATES: [&str; 12] = [
        "19400101", "19450101", "19500101", "19550101", "19600101", "19650101", "19700101",
        "19750101", "19800101", "19850101", "19900101", "19991231",
    ];
    (0..480)
        .map(|number| {
            let date = (number % 5 != 2).then(|| DATES[number % DATES.len()]);
            let sexe = if number % 3 == 0 { "F" } else { "M" };
            (
                format!("d{number:05}"),
                doc(
                    number,
                    Some(sexe),
                    Some(DEPARTEMENTS[(number / 3) % DEPARTEMENTS.len()]),
                    date,
                ),
            )
        })
        .collect()
}

/// The measured family's write path: one sealed segment per bulk chunk (flush
/// budget of 1 byte so every chunk seals) with the tiered RAM merge ON
/// (fan-in 2, disk-back off), so the corpus always ends on MERGED segments
/// whose `.raw` columns are resident. [`build`] pins the fan-in to 0 (never
/// merge), which would hide anything a merge does to a column.
async fn build_merged(docs: &[(String, Value)]) -> AppState {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(
        &router,
        Method::PUT,
        &format!("/{INDEX}"),
        DECES_INDEX_REAL.to_owned(),
    )
    .await;
    assert_eq!(created["acknowledged"], true, "PUT /{INDEX}: {created}");
    state.set_merge_fanin_override(INDEX, 2);
    state.set_flush_budget_bytes_override(INDEX, Some(1));
    for chunk in docs.chunks(docs.len().div_ceil(4).max(1)) {
        let mut ndjson = String::new();
        for (id, source) in chunk {
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n"));
        }
        let body = send(&router, Method::POST, &format!("/{INDEX}/_bulk"), ndjson).await;
        assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    }
    send(
        &router,
        Method::POST,
        &format!("/{INDEX}/_refresh"),
        String::new(),
    )
    .await;
    state
}

/// The shape cases and whether the certified column may answer them. The
/// sibling clause keeps about an eighth of the documents, the windows below
/// cover whole years, so the cost choice is unambiguous: only the refused
/// certificates and the windows that read no postings at all keep the walk.
fn small_cases() -> Vec<(&'static str, Value, bool)> {
    vec![
        (
            "inclusive window",
            json!({"range": {"DATE_NAISSANCE": {"gte": "19500101", "lte": "19850101"}}}),
            true,
        ),
        (
            "exclusive window",
            json!({"range": {"DATE_NAISSANCE": {"gt": "19500101", "lt": "19850101"}}}),
            true,
        ),
        (
            "mixed window",
            json!({"range": {"DATE_NAISSANCE": {"gt": "19500101", "lte": "19850101"}}}),
            true,
        ),
        (
            "universal window",
            json!({"range": {"DATE_NAISSANCE": {"gte": "00000000", "lte": "99999999"}}}),
            true,
        ),
        (
            "lower bound only",
            json!({"range": {"DATE_NAISSANCE": {"gte": "19750101"}}}),
            true,
        ),
        (
            "prefix-length bounds",
            json!({"range": {"DATE_NAISSANCE": {"gte": "1950", "lt": "1985"}}}),
            true,
        ),
        (
            // No indexed value lies in this window (the analysed values are
            // whole `yyyyMMdd` strings): the walk reads no postings at all,
            // so the cost choice keeps it — and both sides answer empty.
            "window below every value",
            json!({"range": {"DATE_NAISSANCE": {"gte": "1950", "lt": "1951"}}}),
            false,
        ),
        (
            "empty window",
            json!({"range": {"DATE_NAISSANCE": {"gt": "19991231"}}}),
            false,
        ),
        (
            "contradictory bounds",
            json!({"range": {"DATE_NAISSANCE": {"gt": "19991231", "lt": "19400101"}}}),
            false,
        ),
        (
            "raw sub-field",
            json!({"range": {"DATE_NAISSANCE.raw": {"gte": "19500101", "lt": "19850101"}}}),
            true,
        ),
        (
            "date _NORM field",
            json!({"range": {"DATE_NAISSANCE_NORM": {"gte": "19500101", "lt": "19850101"}}}),
            false,
        ),
        (
            "normalised raw column",
            json!({"range": {"NOM.raw": {"gte": "dupont"}}}),
            false,
        ),
    ]
}

/// One search body: a postings clause drives, the range clause is its filter.
fn range_body(range: &Value) -> Value {
    json!({
        "track_total_hits": true,
        "size": 10_000,
        "query": {"bool": {
            "must": [
                {"match": {"SEXE": "F"}},
                {"term": {"DEPARTEMENT_DECES": "75"}},
            ],
            "filter": [range],
        }},
    })
}

/// Both regimes on `body`: the term walk (the column switched off) and the
/// column enabled, plus how many `range` clauses the column answered.
fn both_regimes(state: &AppState, body: &Value) -> (String, String, u64) {
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = vec![INDEX.to_owned()];
    set_range_ordinal_disabled_for_test(true);
    take_range_ordinal_served_for_test();
    let walk = serialized(run_search(state, &indices, &request));
    set_range_ordinal_disabled_for_test(false);
    let column = serialized(run_search(state, &indices, &request));
    let served = take_range_ordinal_served_for_test();
    (walk, column, served)
}

fn hit_ids(response: &Value) -> BTreeSet<String> {
    response["hits"]["hits"]
        .as_array()
        .map(|hits| {
            hits.iter()
                .filter_map(|hit| hit["_id"].as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// Every stored document `query` matches, decided on `_source` by the very
/// predicate the small-set sibling arm uses — an oracle that never reads the
/// certified column.
fn oracle(state: &AppState, query: &Value) -> BTreeSet<String> {
    let parsed = parse_search_request(&json!({"query": query}).to_string())
        .expect("oracle query parses")
        .query
        .expect("query present");
    let mapping = state.index_mapping(INDEX).expect("mapping");
    state
        .documents(INDEX)
        .into_iter()
        .filter(|document| query_matches(&parsed, &document.source, &mapping))
        .map(|document| document.id)
        .collect()
}

fn total(response: &Value) -> u64 {
    response["hits"]["total"]["value"].as_u64().unwrap_or(0)
}

/// The cost choice, at the boundary: 2 047 and 2 048 candidates are still
/// verified on `_source` by the arm above this one, 2 049 cross into the
/// certified column — and all three sizes answer the same bytes, over the
/// same documents, with or without the `_source` arm in the way.
#[tokio::test]
async fn lot4a_the_boundary_of_the_source_arm_hands_over_to_the_column() {
    let docs = boundary_corpus();
    let state = build(Layout::MultiSegment, &docs, &[])
        .await
        .for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    for (departement, count) in [("75", 2_047_usize), ("42", 2_048), ("69", 2_049)] {
        let body = json!({
            "track_total_hits": true,
            "size": 10_000,
            "query": {"bool": {
                "must": [{"term": {"DEPARTEMENT_DECES": departement}}],
                "filter": [{"range": {"DATE_NAISSANCE": {"gte": "19000101", "lte": "20001231"}}}],
            }},
        });
        let request = parse_search_request(&body.to_string()).expect("valid request");
        // 1. Production thresholds: which arm owns the clause.
        let scrape = lot0b_scrape(|| {
            run_search(&state, &indices, &request);
        });
        let ordinal = lot0b_series(&scrape, "surch_dbg_range_regime_total{regime=\"ordinal\"}");
        let verify = lot0b_series(
            &scrape,
            "surch_dbg_range_regime_total{regime=\"source_verify\"}",
        );
        if count <= 2_048 {
            assert_eq!(verify, Some(1.0), "{departement}: {scrape}");
            assert_eq!(ordinal, None, "{departement}: {scrape}");
        } else {
            assert_eq!(ordinal, Some(1.0), "{departement}: {scrape}");
            assert_eq!(verify, None, "{departement}: {scrape}");
        }
        // 2. With the `_source` arm out of the way, both regimes answer the
        //    same bytes and the column serves every size.
        set_term_scan_source_check_max_for_test(Some(0));
        let (walk, column, served) = both_regimes(&state, &body);
        set_term_scan_source_check_max_for_test(None);
        assert_eq!(
            served, 1,
            "{departement}: the column must serve {count} candidates"
        );
        assert_eq!(column, walk, "{departement}: column and walk differ");
        // 3. The `_source` oracle agrees with both, totals included.
        let expected = oracle(&state, &body["query"]);
        let response = serde_json::to_value(run_search(&state, &indices, &request))
            .expect("response serialises");
        assert_eq!(
            hit_ids(&response),
            expected,
            "{departement}: the hits are not the oracle's"
        );
        assert_eq!(
            total(&response),
            expected.len() as u64,
            "{departement}: the total is not the oracle's"
        );
    }
    set_range_ordinal_disabled_for_test(false);
}

/// Every restricted shape, on every layout: the column and the walk agree byte
/// for byte and document for document, and only the shapes a certificate and a
/// cost choice admit are served from the column.
#[tokio::test]
async fn lot4a_every_restricted_shape_answers_like_the_term_walk() {
    let docs = small_corpus();
    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        let indices = vec![INDEX.to_owned()];
        for (label, range, admits_column) in small_cases() {
            let body = range_body(&range);
            set_term_scan_source_check_max_for_test(Some(0));
            let (walk, column, served) = both_regimes(&state, &body);
            set_term_scan_source_check_max_for_test(None);
            assert_eq!(
                column, walk,
                "{label} ({layout:?}): the column and the term walk differ"
            );
            assert_eq!(
                served,
                u64::from(admits_column),
                "{label} ({layout:?}): unexpected regime"
            );
            // Deletes are the only thing the oracle cannot see; the two
            // delete-free layouts must match it exactly.
            if matches!(layout, Layout::MultiSegment | Layout::DiskMultiSegment) {
                let expected = oracle(&state, &body["query"]);
                let response = serde_json::to_value(run_search(
                    &state,
                    &indices,
                    &parse_search_request(&body.to_string()).expect("valid"),
                ))
                .expect("serialises");
                assert_eq!(hit_ids(&response), expected, "{label} ({layout:?})");
                assert_eq!(
                    total(&response),
                    expected.len() as u64,
                    "{label} ({layout:?})"
                );
            }
        }
    }
    set_term_scan_source_check_max_for_test(None);
    set_range_ordinal_disabled_for_test(false);
}

/// A multi-valued document refuses the certificate for its whole segment: the
/// clause keeps the walk (a `range` matches a document whose ANY value is in
/// the window, which a one-code-per-document column cannot answer). The same
/// index without that document is served from the column, so the refusal is
/// the certificate's and not an accident.
#[tokio::test]
async fn lot4a_a_multi_valued_document_keeps_the_term_walk() {
    let range = json!({"range": {"DATE_NAISSANCE": {"gte": "19000101", "lte": "19991231"}}});
    let body = range_body(&range);
    let mut single = Vec::new();
    for number in 0..90 {
        let date = ["19400101", "19550101", "19650101"][number % 3];
        let sexe = if number % 2 == 0 { "F" } else { "M" };
        single.push((
            format!("d{number:05}"),
            doc(
                number,
                Some(sexe),
                Some(DEPARTEMENTS[number % DEPARTEMENTS.len()]),
                Some(date),
            ),
        ));
    }
    let mut multi = single.clone();
    // `d00006` is feminine and in department 75: the second value is the
    // only one a one-code-per-document column could not answer.
    multi[6].1["DATE_NAISSANCE"] = json!(["19400101", "19550601"]);

    let state = build(Layout::MultiSegment, &single, &[]).await;
    set_term_scan_source_check_max_for_test(Some(0));
    let (walk, column, served) = both_regimes(&state, &body);
    assert_eq!(column, walk, "single-valued: column and walk differ");
    assert_eq!(served, 1, "single-valued: the column must serve");

    let state = build(Layout::MultiSegment, &multi, &[]).await;
    let (walk, column, served) = both_regimes(&state, &body);
    set_term_scan_source_check_max_for_test(None);
    assert_eq!(column, walk, "multi-valued: column and walk differ");
    assert_eq!(served, 0, "multi-valued: the certificate must refuse");
    let expected = oracle(&state, &body["query"]);
    assert!(
        expected.contains("d00006"),
        "the fixture's second value must be the one that matches"
    );
    let response = serde_json::to_value(run_search(
        &state,
        &[INDEX.to_owned()],
        &parse_search_request(&body.to_string()).expect("valid"),
    ))
    .expect("serialises");
    assert_eq!(hit_ids(&response), expected, "multi-valued");
    set_range_ordinal_disabled_for_test(false);
}

/// A column that cannot be read back fails the shard: an unreadable code is
/// never a silently missing document.
#[tokio::test]
async fn lot4a_an_unreadable_column_fails_the_shard_instead_of_dropping_documents() {
    let docs = small_corpus();
    let state = build(Layout::MultiSegment, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    let body = range_body(&json!({"range": {"DATE_NAISSANCE": {"gte": "19500101"}}}));
    let request = parse_search_request(&body.to_string()).expect("valid request");
    set_term_scan_source_check_max_for_test(Some(0));
    take_range_ordinal_served_for_test();
    assert!(
        run_search_checked(&state, &indices, &request).is_ok(),
        "the fixture must resolve"
    );
    assert_eq!(
        take_range_ordinal_served_for_test(),
        1,
        "the column must serve"
    );
    set_subfield_read_fail_for_test(true);
    let failed = run_search_checked(&state, &indices, &request);
    set_subfield_read_fail_for_test(false);
    set_term_scan_source_check_max_for_test(None);
    assert!(
        failed.is_err(),
        "an unreadable column must fail the shard, got {failed:?}"
    );
    assert_eq!(
        take_range_ordinal_served_for_test(),
        0,
        "a failed read must not count as served"
    );
    set_range_ordinal_disabled_for_test(false);
}

/// An empty value disqualifies the certificate of its segment: the `raw`
/// column stores a code for it while the analysed parent indexes no term at
/// all, so the two sides would disagree on "no match". The clause keeps the
/// walk, and a range still never matches that document.
#[tokio::test]
async fn lot4a_an_empty_value_keeps_the_term_walk() {
    let docs = small_corpus();
    let empty = vec![(
        "d00999".to_owned(),
        doc(999, Some("F"), Some("75"), Some("")),
    )];
    let state = build(Layout::MultiSegment, &docs, &empty).await;
    let body = range_body(&json!({"range": {"DATE_NAISSANCE": {"gte": "19000101"}}}));
    set_term_scan_source_check_max_for_test(Some(0));
    let (walk, column, served) = both_regimes(&state, &body);
    set_term_scan_source_check_max_for_test(None);
    assert_eq!(column, walk, "the empty value changed the answer");
    assert_eq!(served, 0, "the certificate must refuse this segment");
    let expected = oracle(&state, &body["query"]);
    assert!(
        !expected.contains("d00999"),
        "a range never matches an empty value"
    );
    let response = serde_json::to_value(run_search(
        &state,
        &[INDEX.to_owned()],
        &parse_search_request(&body.to_string()).expect("valid"),
    ))
    .expect("serialises");
    assert_eq!(hit_ids(&response), expected, "empty value");
    set_range_ordinal_disabled_for_test(false);
}

/// The regime label is a benchmark instrument: emitted for an attributed
/// search (`SURCH_PHASE_METRICS=1`), absent otherwise, and the answer is the
/// same either way.
#[tokio::test]
async fn lot4a_the_regime_label_exists_only_for_an_attributed_search() {
    let docs = small_corpus();
    let state = build(Layout::MultiSegment, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    let body = range_body(&json!({"range": {"DATE_NAISSANCE": {"gte": "19500101"}}}));
    let request = parse_search_request(&body.to_string()).expect("valid request");
    set_term_scan_source_check_max_for_test(Some(0));
    let quiet = state.for_phase_metrics(false);
    let scrape = lot0b_scrape(|| {
        run_search(&quiet, &indices, &request);
    });
    assert_eq!(
        lot0b_series(&scrape, "surch_dbg_range_regime_total{regime=\"ordinal\"}"),
        None,
        "the regime label leaked into a production search: {scrape}"
    );
    let attributed = state.for_phase_metrics(true);
    let scrape = lot0b_scrape(|| {
        run_search(&attributed, &indices, &request);
    });
    assert_eq!(
        lot0b_series(&scrape, "surch_dbg_range_regime_total{regime=\"ordinal\"}"),
        Some(1.0),
        "the ordinal regime must be labelled: {scrape}"
    );
    set_term_scan_source_check_max_for_test(None);
    set_range_ordinal_disabled_for_test(false);
}

/// The certificate must validate the `.raw` COLUMN, not just the parent's
/// statistics — review P0.
///
/// The corpus is the review's: 6 000 deces documents carrying
/// `DATE_NAISSANCE: [" ", "19900101"]`, written the way the measured family
/// writes them (one sealed segment per bulk chunk, RAM merges on). The
/// analysed parent indexes only `19900101` (a blank has no token under the
/// standard analyzer), so the parent's `sumTotalTermFreq` equals its
/// `docCount` and the pre-review certificate stopped there — while the
/// `DATE_NAISSANCE.raw` FIELD indexes BOTH values and its column, one code per
/// document, kept only the last one (`19900101`).
///
/// `range DATE_NAISSANCE.raw {lt: "0"}` therefore finds the term `" "` (df
/// 6 000) in the term walk and keeps the 2 500 documents the sibling clause
/// selected, but the column's dictionary has no value below `"0"` and answered
/// 0 hits and a total of 0 — a false negative. Both regimes must return the
/// term walk's answer, so the certificate has to refuse this column.
#[tokio::test]
async fn lot4a_a_raw_column_that_dropped_a_value_keeps_the_term_walk() {
    let docs: Vec<(String, Value)> = (0..6_000)
        .map(|number| {
            let mut source = json!({
                "UID": format!("uid{number:05}"),
                "NOM": NOMS[number % NOMS.len()],
                "SEXE": "F",
                "DEPARTEMENT_DECES": if number < 2_500 { "75" } else { "42" },
            });
            source["DATE_NAISSANCE"] = json!([" ", "19900101"]);
            source["DATE_NAISSANCE_NORM"] = json!("19900101");
            (format!("d{number:05}"), source)
        })
        .collect();
    let state = build_merged(&docs).await;
    let indices = vec![INDEX.to_owned()];
    let body = json!({
        "track_total_hits": true,
        "size": 10_000,
        "query": {"bool": {
            "must": [{"term": {"DEPARTEMENT_DECES": "75"}}],
            "filter": [{"range": {"DATE_NAISSANCE.raw": {"lt": "0"}}}],
        }},
    });
    let (walk, column, served) = both_regimes(&state, &body);
    assert_eq!(
        served, 0,
        "a column that dropped one of the values its field indexes must refuse the certificate"
    );
    assert_eq!(
        column, walk,
        "the column answered differently from the term walk"
    );
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let response =
        serde_json::to_value(run_search(&state, &indices, &request)).expect("serialises");
    assert_eq!(
        total(&response),
        2_500,
        "the blank is below \"0\": the term walk keeps every sibling candidate"
    );
    assert_eq!(
        hit_ids(&response),
        oracle(&state, &body["query"]),
        "the answer must be the `_source` oracle's"
    );
}

/// A segment the sibling clause reaches but which declares no `raw` column
/// must refuse the WHOLE regime — review P1.
///
/// Skipping such a segment silently subtracts its documents from the answer
/// the day its `.raw` postings hold a value (the column is a cache of the
/// field's index, not a proof that the field is empty). Fail closed: the
/// clause keeps the term walk, exactly like a segment whose certificate
/// refuses.
#[tokio::test]
async fn lot4a_a_segment_without_the_column_makes_the_regime_refuse() {
    // Four bulk chunks of 1 500 documents; the LAST chunk carries no
    // `DATE_NAISSANCE` at all, so its segment declares no `.raw` column. The
    // sibling clause keeps every other document, across all four chunks.
    let docs: Vec<(String, Value)> = (0..6_000)
        .map(|number| {
            let date = (number < 4_500)
                .then(|| format!("1990{:02}{:02}", 1 + number % 12, 1 + number % 28));
            let sexe = if number % 2 == 0 { "F" } else { "M" };
            let departement = if number % 2 == 0 { "75" } else { "42" };
            (
                format!("d{number:05}"),
                doc(number, Some(sexe), Some(departement), date.as_deref()),
            )
        })
        .collect();
    let state = build(Layout::MultiSegment, &docs, &[]).await;
    let body = json!({
        "track_total_hits": true,
        "size": 10_000,
        "query": {"bool": {
            "must": [{"term": {"DEPARTEMENT_DECES": "75"}}],
            "filter": [{"range": {"DATE_NAISSANCE": {"gte": "19000101", "lte": "19991231"}}}],
        }},
    });
    let (walk, column, served) = both_regimes(&state, &body);
    assert_eq!(
        served, 0,
        "a reached segment without the column must refuse the whole regime"
    );
    assert_eq!(
        column, walk,
        "the column answered differently from the term walk"
    );
}

/// An uncertified restricted `range` must not pay the posting estimate —
/// review P2. The certificate is decided first, so a clause no column can
/// serve (a normalised `.raw` column) costs one refusal and nothing else; a
/// certified one still walks the estimate exactly once, and serves.
#[tokio::test]
async fn lot4a_an_uncertified_range_never_pays_the_posting_estimate() {
    let docs = small_corpus();
    let state = build(Layout::MultiSegment, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    set_term_scan_source_check_max_for_test(Some(0));
    let restrict = |range: Value| {
        json!({
            "track_total_hits": true,
            "size": 10_000,
            "query": {"bool": {
                "must": [{"term": {"DEPARTEMENT_DECES": "75"}}],
                "filter": [range],
            }},
        })
    };
    // `NOM.raw` carries the `norm` normaliser: no certificate.
    let body = restrict(json!({"range": {"NOM.raw": {"gte": "dupont"}}}));
    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_range_ordinal_served_for_test();
    take_range_ordinal_estimates_for_test();
    let _ = run_search(&state, &indices, &request);
    assert_eq!(
        take_range_ordinal_served_for_test(),
        0,
        "a normalised column is never admitted"
    );
    assert_eq!(
        take_range_ordinal_estimates_for_test(),
        0,
        "an uncertified range must not walk the term dictionary for its estimate"
    );
    // Positive control: a certified column pays exactly one estimate, then
    // reads its codes.
    let body =
        restrict(json!({"range": {"DATE_NAISSANCE": {"gte": "19000101", "lte": "19991231"}}}));
    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_range_ordinal_served_for_test();
    take_range_ordinal_estimates_for_test();
    let _ = run_search(&state, &indices, &request);
    assert_eq!(
        take_range_ordinal_estimates_for_test(),
        1,
        "a certified range still compares the walk's cost once"
    );
    assert_eq!(
        take_range_ordinal_served_for_test(),
        1,
        "and serves from the column"
    );
    set_term_scan_source_check_max_for_test(None);
    set_range_ordinal_disabled_for_test(false);
}
