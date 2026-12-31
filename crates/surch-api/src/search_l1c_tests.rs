//! MVP L1c guards.
//!
//! 1. Aggregations served from doc values
//!    ([`super::doc_values_aggs::run_doc_values_aggregations`]) return byte
//!    for byte what the general path returns (hydrate every matched
//!    document, read `_source`), for the deces-backend `/agg` shapes, on
//!    RAM / multi-segment / disk-backed layouts, with deleted documents,
//!    missing values, normalised keywords, integers, dates and composite
//!    `after` paging; fields whose values do not provably rebuild from the
//!    index keep the general path.
//! 2. The merged fuzzy pass ([`super::batch_term_group`]) gives every
//!    candidate the same `f32` score bits as the per-document scorer.
//! 3. PR #33: a whole-index request with aggregations AND hits — the
//!    deces-backend `/agg` envelope `bool.must[function_score.query.
//!    bool.must[]]` and its shorter forms — is served from doc values with
//!    only the hit window hydrated, `_score` / `max_score` / hits / total /
//!    buckets byte-identical to the general path. A request-level
//!    `min_score` filters that one constant (all live documents or none,
//!    as the general path retains); a `function_score.min_score` declared
//!    inside the query keeps main's path. Every other shape keeps main's
//!    path and main's bytes, including each shape the review listed.

use std::collections::BTreeMap;

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request},
};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::doc_values_aggs::{
    set_doc_values_aggs_override_for_test, take_doc_ordinal_layouts_for_test,
    take_doc_values_aggs_served_for_test, take_whole_index_shortcut_served_for_test,
};
use super::{
    parse_search_request, posting_candidates, run_search, run_search_checked, score_for_query,
    set_field_sort_key_chunk_for_test, set_field_sort_topk_disabled_for_test,
    set_fuzzy_batch_disabled_for_test, set_keyword_sort_topk_disabled_for_test,
    set_ordered_sort_disabled_for_test, set_ordered_sort_max_postings_for_test,
    set_sorted_match_all_top_disabled_for_test, take_exact_bool_topk_served_for_test,
    take_field_sort_topk_served_for_test, take_keyword_sort_topk_served_for_test,
    take_ordered_sort_served_for_test, CandidateCtx, SearchScoringContext,
};
use crate::{
    app_router_with_state,
    state::{
        set_subfield_read_fail_for_test, take_subfield_projections_for_test,
        take_subfield_reads_for_test, AppState, DocumentWriteOperation, EveryValue,
    },
    AppRouterState,
};
use surch_index::document_index::{
    take_subfield_whole_column_reads_for_test, take_subfield_whole_dict_reads_for_test,
};

const DECES_INDEX_REAL: &str =
    include_str!("../../../tests/matchid_compat/deces/mapping_real.json");

/// The definition without its `refresh_interval`: these tests are about the
/// default visibility, where a search publishes the writes that precede it.
fn definition_refreshed_on_read() -> String {
    let mut definition: Value = serde_json::from_str(DECES_INDEX_REAL).expect("json");
    let index = definition["settings"]["index"].as_object_mut();
    let removed = index.expect("index settings").remove("refresh_interval");
    assert!(removed.is_some(), "the definition sets an interval");
    definition.to_string()
}
pub(super) const INDEX: &str = "deces";

#[derive(Clone, Copy, Debug)]
pub(super) enum Layout {
    /// One RAM segment with no deletes (clean doc-values fast path).
    SingleRam,
    /// One RAM segment, documents deleted after the bulk (tombstoned).
    SingleRamWithDeletes,
    /// One segment per bulk chunk (flush budget 1 byte), RAM postings.
    MultiSegment,
    /// Disk-backed postings and spilled sub-field columns, with deletes.
    DiskBackedWithDeletes,
    /// Disk-backed and one segment per bulk chunk.
    DiskMultiSegment,
}

pub(super) const LAYOUTS: [Layout; 5] = [
    Layout::SingleRam,
    Layout::SingleRamWithDeletes,
    Layout::MultiSegment,
    Layout::DiskBackedWithDeletes,
    Layout::DiskMultiSegment,
];

pub(super) async fn send(router: &axum::Router, method: Method, uri: &str, body: String) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body readable");
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

const NOMS: &[&str] = &["DUPONT", "DUPOND", "Martin", "MATRIN", "Le Gall", "N'DIAYE"];
const PRENOMS: &[&str] = &["JEAN PIERRE", "Jean", "MARIE", "Pierre", "JÉRÔME", "JEANNE"];
const COMMUNES: &[&str] = &["Paris", "Saint-Étienne", "Ajaccio", "BASTIA", "lyon"];
const DEPARTEMENTS: &[&str] = &["75", "42", "2A", "2b", "69", "06"];

/// Deces-like documents: some fields missing, keywords needing the `norm`
/// normalizer (`2A` -> `2a`), integer ages, `yyyyMMdd` dates (one
/// unparsable), sub-field columns on `NOM` / `COMMUNE_DECES`.
fn corpus(total: usize) -> Vec<(String, Value)> {
    let mut seed: u64 = 0x11c0_2026_1115_0001;
    let mut next = move |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    (0..total)
        .map(|n| {
            let nom = NOMS[next(NOMS.len() as u64) as usize];
            let prenoms = PRENOMS[next(PRENOMS.len() as u64) as usize];
            let source_value = ["2020-M01", "2020-m02"][next(2) as usize];
            let mut source = json!({
                "UID": format!("uid{n:05}"),
                "NOM": nom,
                "PRENOM": prenoms.split(' ').next().unwrap_or(prenoms),
                "PRENOMS": prenoms,
                "PRENOMS_NOM": format!("{prenoms} {nom}"),
                "PRENOM_NOM": format!("{prenoms} {nom}"),
                "SOURCE": source_value,
            });
            if n % 9 != 4 {
                source["SEXE"] = json!(if next(2) == 0 { "M" } else { "F" });
            }
            if n % 11 != 5 {
                source["DEPARTEMENT_DECES"] =
                    json!(DEPARTEMENTS[next(DEPARTEMENTS.len() as u64) as usize]);
            }
            if n % 13 != 6 {
                source["COMMUNE_DECES"] = json!(COMMUNES[next(COMMUNES.len() as u64) as usize]);
            }
            if n % 7 != 3 {
                source["AGE_DECES"] = json!(20 + next(80));
            }
            let year = 1950 + next(70);
            let date = if n == 17 {
                "00000000".to_owned()
            } else {
                format!("{year}{:02}{:02}", 1 + next(12), 1 + next(28))
            };
            if n % 5 != 2 {
                source["DATE_DECES_NORM"] = json!(date);
                source["DATE_DECES"] = json!(date);
            }
            if n % 6 != 1 {
                let birth = format!("{}{:02}{:02}", year - 30, 1 + next(12), 1 + next(28));
                source["DATE_NAISSANCE_NORM"] = json!(birth);
                source["DATE_NAISSANCE"] = json!(birth);
            }
            (format!("d{n:05}"), source)
        })
        .collect()
}

pub(super) async fn build(
    layout: Layout,
    docs: &[(String, Value)],
    extra: &[(String, Value)],
) -> AppState {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(
        &router,
        Method::PUT,
        &format!("/{INDEX}"),
        definition_refreshed_on_read(),
    )
    .await;
    assert_eq!(created["acknowledged"], true, "PUT /{INDEX}: {created}");
    state.set_merge_fanin_override(INDEX, 0);
    let (multi, disk, deletes) = match layout {
        Layout::SingleRam => (false, false, false),
        Layout::SingleRamWithDeletes => (false, false, true),
        Layout::MultiSegment => (true, false, false),
        Layout::DiskBackedWithDeletes => (false, true, true),
        Layout::DiskMultiSegment => (true, true, false),
    };
    state.set_flush_budget_bytes_override(INDEX, multi.then_some(1));
    if disk {
        state.set_postings_disk_enabled(INDEX, true);
    }
    let all: Vec<&(String, Value)> = docs.iter().chain(extra).collect();
    for chunk in all.chunks(all.len().div_ceil(4).max(1)) {
        let mut ndjson = String::new();
        for (id, source) in chunk {
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n"));
        }
        let body = send(&router, Method::POST, &format!("/{INDEX}/_bulk"), ndjson).await;
        assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    }
    if deletes {
        for id in ["d00000", "d00001", "d00017", "d00100", "d00333"] {
            send(
                &router,
                Method::DELETE,
                &format!("/{INDEX}/_doc/{id}"),
                String::new(),
            )
            .await;
        }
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

pub(super) fn serialized(mut response: super::SearchResponse) -> String {
    response.took = 0;
    String::from_utf8(crate::es_json::to_es_json_vec(&response).expect("serializes")).expect("utf8")
}

/// The general (`_source`) path and the doc-values path on `body`;
/// returns both serialized responses and whether doc values served it.
fn both_paths(state: &AppState, body: &Value) -> (String, String, bool) {
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let indices = vec![INDEX.to_owned()];
    set_doc_values_aggs_override_for_test(Some(false));
    let reference = serialized(run_search(state, &indices, &request));
    take_doc_values_aggs_served_for_test();
    super::take_streaming_terms_served_for_test();
    set_doc_values_aggs_override_for_test(Some(true));
    let fast = serialized(run_search(state, &indices, &request));
    set_doc_values_aggs_override_for_test(None);
    let served = take_doc_values_aggs_served_for_test() > 0;
    (reference, fast, served)
}

fn fuzzy_should(field: &str, value: &str) -> Value {
    json!({"bool": {"must": [{"match": {field: {"query": value, "fuzziness": "auto"}}}],
                    "should": [{"match": {format!("{field}.raw"): value}}]}})
}

/// deces-backend `nameQuery` (fuzzy) for first + last name.
fn name_query(first: &str, last: &str) -> Value {
    let first_name = |value: &str| {
        json!({"bool": {
        "must": [{"match": {"PRENOMS": {"query": value, "fuzziness": "auto"}}}],
        "should": [
            {"match": {"PRENOM": {"query": value, "boost": 4}}},
            {"match": {"PRENOM": {"query": value, "fuzziness": "auto", "boost": 2}}},
            {"match": {"PRENOMS": value}}
        ]}})
    };
    json!({"bool": {"minimum_should_match": 1, "should": [
        {"bool": {"should": [first_name(first), fuzzy_should("NOM", last)],
                  "minimum_should_match": 2, "boost": 2}},
        {"bool": {"should": [first_name(last), fuzzy_should("NOM", first)],
                  "minimum_should_match": 2, "boost": 0.5}}
    ]}})
}

/// `buildRequest` envelope, `size: 0`.
fn agg_body(matched: Value, min_score: f64, aggs: Value) -> Value {
    json!({
        "min_score": min_score, "track_total_hits": true,
        "_source": ["UID", "NOM"],
        "query": {"bool": {"must": [matched]}},
        "sort": [{"_score": "desc"}], "size": 0,
        "aggs": aggs,
    })
}

fn no_criteria() -> Value {
    json!({"function_score": {"query": {"bool": {"must": []}}}})
}

fn histogram(field: &str) -> Value {
    json!({"date_histogram": {"field": field, "calendar_interval": "month", "format": "yyyyMMdd"}})
}

/// deces-backend `buildAggregation` composite (+ cardinalities on page 1).
fn composite(sources: &[(&str, &str)], after: Option<&Value>) -> Value {
    let list: Vec<Value> = sources
        .iter()
        .map(|(name, field)| {
            if field.ends_with("_NORM") {
                json!({*name: histogram(field)})
            } else {
                json!({*name: {"terms": {"field": field}}})
            }
        })
        .collect();
    let mut aggs = json!({"bucketResults": {"composite": {"size": 7, "sources": list}}});
    match after {
        Some(after) => aggs["bucketResults"]["composite"]["after"] = after.clone(),
        None => {
            for (name, field) in sources {
                aggs[format!("{name}_count")] = json!({"cardinality": {"field": field}});
            }
        }
    }
    aggs
}

fn criteria() -> Vec<(&'static str, Value, f64)> {
    vec![
        ("no criteria", no_criteria(), 0.0),
        ("no query", Value::Null, 0.0),
        ("name fuzzy", name_query("Jean", "Dupont"), 0.0),
        (
            "fuzzy prenoms min_score 1.5",
            json!({"match": {"PRENOMS": {"query": "jean pierre", "fuzziness": "auto"}}}),
            1.5,
        ),
        (
            "death range + sex",
            json!({"bool": {"must": [
                {"range": {"DATE_DECES": {"gte": "19900000"}}},
                {"match": {"SEXE": "F"}}
            ]}}),
            0.0,
        ),
        (
            "match_all min_score above the constant",
            json!({"match_all": {}}),
            2.0,
        ),
    ]
}

fn single_aggs() -> Vec<Value> {
    vec![
        json!({"deathDepartment": {"terms": {"field": "DEPARTEMENT_DECES", "size": 4}}}),
        json!({"sex": {"terms": {"field": "SEXE", "size": 10}}}),
        json!({"deathAge": {"terms": {"field": "AGE_DECES", "size": 15}}}),
        json!({"lastName": {"terms": {"field": "NOM.raw", "size": 3}}}),
        json!({"deathCity": {"terms": {"field": "COMMUNE_DECES.raw", "size": 100}}}),
        json!({"source": {"terms": {"field": "SOURCE", "size": 100}}}),
        json!({"deathDate": histogram("DATE_DECES_NORM")}),
        json!({"birthDate": histogram("DATE_NAISSANCE_NORM")}),
        json!({"rawDate": {"date_histogram": {"field": "DATE_DECES.raw", "calendar_interval": "year"}}}),
        json!({"c1": {"cardinality": {"field": "COMMUNE_DECES.raw"}},
               "c2": {"cardinality": {"field": "AGE_DECES"}},
               "c3": {"cardinality": {"field": "DEPARTEMENT_DECES"}}}),
    ]
}

fn composite_sets() -> Vec<Vec<(&'static str, &'static str)>> {
    vec![
        vec![("sex", "SEXE"), ("deathDepartment", "DEPARTEMENT_DECES")],
        vec![
            ("deathCity", "COMMUNE_DECES.raw"),
            ("deathDate", "DATE_DECES_NORM"),
        ],
        vec![
            ("deathAge", "AGE_DECES"),
            ("sex", "SEXE"),
            ("lastName", "NOM.raw"),
        ],
        // deces-backend `agg_last_sex_birthdate`: each source field also
        // carries a `cardinality` (page 0), read once per request.
        vec![("sex", "SEXE"), ("birthDate", "DATE_NAISSANCE_NORM")],
        // `agg_q_departments` shape (the corpus has no birth department).
        vec![
            ("deathDepartment", "DEPARTEMENT_DECES"),
            ("deathAge", "AGE_DECES"),
            ("sex", "SEXE"),
        ],
    ]
}

async fn assert_paths_agree(state: &AppState, layout: Layout, expect_served: bool) {
    for (label, matched, min_score) in criteria() {
        let make = |aggs: Value| {
            let mut body = agg_body(matched.clone(), min_score, aggs);
            if matched.is_null() {
                body.as_object_mut().expect("object").remove("query");
            }
            body
        };
        for aggs in single_aggs() {
            let body = make(aggs);
            let (reference, fast, served) = both_paths(state, &body);
            assert_eq!(fast, reference, "{layout:?} {label}: {body}");
            assert_eq!(served, expect_served, "{layout:?} {label}: {body}");
        }
        for sources in composite_sets() {
            // Page through the whole composite like deces-backend does.
            let mut after: Option<Value> = None;
            for page in 0..200 {
                let body = make(composite(&sources, after.as_ref()));
                let (reference, fast, served) = both_paths(state, &body);
                assert_eq!(fast, reference, "{layout:?} {label} page {page}: {body}");
                assert_eq!(served, expect_served, "{layout:?} {label}: {body}");
                let parsed: Value = serde_json::from_str(&fast).expect("json");
                match parsed["aggregations"]["bucketResults"].get("after_key") {
                    Some(key) => after = Some(key.clone()),
                    None => break,
                }
                assert!(page < 199, "composite paging never ended");
            }
        }
    }
}

#[tokio::test]
async fn doc_values_aggregations_equal_the_source_path() {
    let docs = corpus(700);
    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        // Tombstoned layouts are served too: the walks skip dead documents,
        // only the counts taken from the document frequencies decline.
        assert_paths_agree(&state, layout, true).await;
    }
}

#[tokio::test]
async fn f16_multivalued_keyword_terms_counts_each_distinct_value_per_document() {
    const FIELD: &str = "COMMUNE_NAISSANCE.raw";
    const A: &str = "aubelune";
    const B: &str = "belrivage";

    let docs = [
        (
            "f16-ab".to_owned(),
            json!({"COMMUNE_NAISSANCE": ["Aubelune", "Belrivage"]}),
        ),
        (
            "f16-ba".to_owned(),
            json!({"COMMUNE_NAISSANCE": ["Belrivage", "Aubelune"]}),
        ),
        ("f16-a".to_owned(), json!({"COMMUNE_NAISSANCE": "Aubelune"})),
    ];
    let state = build(Layout::SingleRam, &docs, &[]).await;
    let mapping = state.mapping(INDEX).expect("effective mapping");
    let commune = &mapping["properties"]["COMMUNE_NAISSANCE"];
    let raw = &commune["fields"]["raw"];
    assert_eq!(commune["type"], "text");
    assert_eq!(commune["analyzer"], "norm");
    assert_eq!(raw["type"], "keyword");
    assert_eq!(raw["normalizer"], "norm");
    assert!(
        state.has_subfield_column(INDEX, FIELD),
        "missing {FIELD} column"
    );
    assert_eq!(state.document_count(INDEX), 3);

    let body = json!({
        "size": 0,
        "track_total_hits": true,
        "aggs": {"communes": {"terms": {"field": FIELD, "size": 2}}}
    });
    let request = parse_search_request(&body.to_string()).expect("valid request");
    take_doc_values_aggs_served_for_test();
    let automatic = serialized(run_search(&state, &[INDEX.to_owned()], &request));
    let automatic_served = take_doc_values_aggs_served_for_test() > 0;
    let (reference, fast, served) = both_paths(&state, &body);

    let expected = BTreeMap::from([(A, 3_u64), (B, 2_u64)]);
    let mut mismatches = Vec::new();
    for (path, doc_values_served, response) in [
        ("automatic", automatic_served, automatic),
        ("forced_general", false, reference),
        ("forced_doc_values", served, fast),
    ] {
        let parsed: Value = serde_json::from_str(&response).expect("search response");
        let buckets = parsed["aggregations"]["communes"]["buckets"]
            .as_array()
            .expect("terms buckets");
        let counts: BTreeMap<_, _> = buckets
            .iter()
            .map(|bucket| {
                (
                    bucket["key"].as_str().expect("keyword key"),
                    bucket["doc_count"].as_u64().expect("document count"),
                )
            })
            .collect();
        let mass: u64 = counts.values().sum();
        eprintln!(
            "{path}: doc_values_served={doc_values_served} total={} buckets={counts:?} mass={mass}",
            parsed["hits"]["total"]["value"]
        );
        assert_eq!(parsed["hits"]["total"]["value"], 3, "{path}");
        assert_eq!(parsed["hits"]["hits"], json!([]), "{path}");
        assert_eq!(buckets.len(), counts.len(), "{path}: duplicate bucket keys");
        if counts != expected || mass != 5 {
            mismatches.push(format!("{path}: buckets={counts:?} mass={mass}"));
        }
    }
    assert!(automatic_served, "automatic doc-values routing declined");
    assert!(served, "forced doc values declined");
    assert!(
        mismatches.is_empty(),
        "expected {expected:?}, mass=5; {}",
        mismatches.join("; ")
    );
}

/// Overwrites and deletes leave dead documents in the postings and columns
/// until a merge: the doc-values path still counts the live ones only, for
/// published writes as for the ones the search itself publishes.
#[tokio::test]
async fn doc_values_aggregations_skip_overwritten_and_deleted_documents() {
    let docs = corpus(2_600);
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        let mut live: BTreeMap<String, Value> = docs.iter().cloned().collect();
        for round in 0..3_usize {
            // Overwrites that move a document to another bucket, one of them
            // new, overwrites of overwrites, and deletes.
            let mut writes = Vec::new();
            for (n, (id, source)) in docs.iter().enumerate().skip(round * 40).take(120) {
                let (index, id) = (INDEX.to_owned(), id.clone());
                if n % 3 == 0 {
                    live.remove(&id);
                    writes.push(DocumentWriteOperation::Delete { index, id });
                    continue;
                }
                let mut source = source.clone();
                source["DEPARTEMENT_DECES"] = json!(format!("R{round}{}", n % 2));
                source["SEXE"] = json!("X");
                live.insert(id.clone(), source.clone());
                writes.push(DocumentWriteOperation::Index { index, id, source });
            }
            state.apply_document_writes(writes);
            if round == 1 {
                state.refresh_index(INDEX).expect("refresh");
            }
            for field in ["DEPARTEMENT_DECES", "SEXE", "NOM.raw"] {
                let aggs = json!({"by": {"terms": {"field": field, "size": 1000}}});
                let mut body = agg_body(no_criteria(), 0.0, aggs);
                body.as_object_mut().expect("object").remove("query");
                let (reference, fast, served) = both_paths(&state, &body);
                assert_eq!(fast, reference, "{layout:?} round {round} {field}");
                assert!(served, "{layout:?} round {round} {field}");

                let mut expected: BTreeMap<String, u64> = BTreeMap::new();
                for source in live.values() {
                    let value = &source[field.trim_end_matches(".raw")];
                    if let Some(value) = value.as_str() {
                        // This field alone has a lowercase normalizer.
                        let key = match field {
                            "DEPARTEMENT_DECES" => value.to_lowercase(),
                            _ => value.to_owned(),
                        };
                        *expected.entry(key).or_default() += 1;
                    }
                }
                let response: Value = serde_json::from_str(&fast).expect("json");
                let buckets = response["aggregations"]["by"]["buckets"].as_array();
                let counted: BTreeMap<String, u64> = buckets
                    .expect("buckets")
                    .iter()
                    .map(|bucket| {
                        let key = bucket["key"].as_str().expect("key").to_owned();
                        (key, bucket["doc_count"].as_u64().expect("count"))
                    })
                    .collect();
                if field == "NOM.raw" {
                    // The sub-field is normalised: compare totals.
                    assert_eq!(
                        counted.values().sum::<u64>(),
                        expected.values().sum::<u64>()
                    );
                } else {
                    assert_eq!(counted, expected, "{layout:?} round {round} {field}");
                }
            }
            let dead = state
                .with_search_reader(INDEX, |reader| reader.expect("index").has_unpurged_dead());
            assert!(dead, "dead documents are still in the index");
        }
    }
}

#[tokio::test]
async fn replacement_in_one_bulk_leaves_a_hole_without_unpurged_deletes() {
    let state = build(Layout::SingleRam, &[], &[]).await;
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let bulk = concat!(
        "{\"index\":{\"_id\":\"same\"}}\n{\"NOM\":\"DUPONT\"}\n",
        "{\"index\":{\"_id\":\"same\"}}\n{\"NOM\":\"MARTIN\"}\n",
    );
    let indexed = send(
        &router,
        Method::POST,
        &format!("/{INDEX}/_bulk?refresh=true"),
        bulk.to_owned(),
    )
    .await;
    assert_eq!(indexed["errors"], false, "{indexed}");
    assert_eq!(indexed["items"][0]["index"]["result"], "created");
    assert_eq!(indexed["items"][1]["index"]["result"], "updated");
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.expect("index reader");
        let index = reader.document_index_for_test();
        assert_eq!(index.live_doc_count(), 1);
        assert!(index.has_tombstones());
        assert!(!index.has_unpurged_dead());
        assert_eq!(index.deleted_docs(), 0);
    });
}

/// A composite aggregation body over `(name, field)` sources (`_NORM`
/// fields by month, others by terms).
fn composite_agg(sources: &[(&str, &str)]) -> Value {
    let mut aggs = composite(sources, None);
    aggs["bucketResults"].take()
}

/// Requests whose aggregations share fields across composites and other
/// aggregations, in several orders (the per-request walk memo keeps,
/// strips or drops per-document ordinals between them).
fn memo_shapes() -> Vec<Value> {
    let card = |field: &str| json!({"cardinality": {"field": field}});
    vec![
        // Two disjoint composites (no ordinals kept between them).
        json!({
            "a": composite_agg(&[("sex", "SEXE"), ("birthDate", "DATE_NAISSANCE_NORM")]),
            "b": composite_agg(&[("deathDepartment", "DEPARTEMENT_DECES"), ("deathAge", "AGE_DECES")]),
        }),
        // Cardinalities before the composite, then after it.
        json!({
            "c1": card("SEXE"), "c2": card("DATE_NAISSANCE_NORM"),
            "b": composite_agg(&[("sex", "SEXE"), ("birthDate", "DATE_NAISSANCE_NORM")]),
        }),
        json!({
            "b": composite_agg(&[("sex", "SEXE"), ("birthDate", "DATE_NAISSANCE_NORM")]),
            "c1": card("SEXE"), "c2": card("DATE_NAISSANCE_NORM"),
        }),
        // One field under several transformations: month and terms
        // composite sources, a histogram, terms and a cardinality.
        json!({
            "h": histogram("DATE_DECES_NORM"),
            "m": composite_agg(&[("deathDate", "DATE_DECES_NORM")]),
            "t": {"terms": {"field": "DATE_DECES_NORM", "size": 5}},
            "s": composite_agg(&[("sex", "SEXE"), ("deathDate", "DATE_DECES_NORM")]),
            "c": card("DATE_DECES_NORM"),
        }),
        // A terms composite source, then a monthly one, on the same field.
        json!({
            "t": {"composite": {"size": 7, "sources": [
                {"deathDay": {"terms": {"field": "DATE_DECES_NORM"}}}
            ]}},
            "m": composite_agg(&[("deathDate", "DATE_DECES_NORM")]),
            "c": card("DATE_DECES_NORM"),
        }),
        // More fields needing ordinals later than the budget (largest
        // composite: 2 sources) and a composite that drops foreign ones.
        json!({
            "c1": card("SEXE"), "c2": card("AGE_DECES"), "c3": card("DEPARTEMENT_DECES"),
            "x": composite_agg(&[("sex", "SEXE")]),
            "y": composite_agg(&[("deathAge", "AGE_DECES"), ("deathDepartment", "DEPARTEMENT_DECES")]),
            "z": composite_agg(&[("sex", "SEXE"), ("deathAge", "AGE_DECES")]),
        }),
    ]
}

#[tokio::test]
async fn the_walk_memo_answers_like_the_source_path_in_any_aggregation_order() {
    let docs = corpus(700);
    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        // Walks (kept, refused) per budget, over every criterion.
        let mut admissions = [(0usize, 0usize); 3];
        // `criteria()` includes a `min_score` that keeps no document.
        for (label, matched, min_score) in criteria() {
            // Default byte budget, none (nothing kept), and one that keeps
            // some walks and refuses others.
            for (slot, budget) in [None, Some(0), Some(4096)].into_iter().enumerate() {
                super::doc_values_aggs::set_memo_max_bytes_override(budget);
                super::doc_values_aggs::take_memo_admissions();
                for aggs in memo_shapes() {
                    let mut body = agg_body(matched.clone(), min_score, aggs);
                    if matched.is_null() {
                        body.as_object_mut().expect("object").remove("query");
                    }
                    let (reference, fast, served) = both_paths(&state, &body);
                    assert_eq!(fast, reference, "{layout:?} {label} {budget:?}: {body}");
                    assert!(served, "{layout:?} {label} {budget:?}: {body}");
                }
                let (kept, refused) = super::doc_values_aggs::take_memo_admissions();
                admissions[slot].0 += kept;
                admissions[slot].1 += refused;
            }
            super::doc_values_aggs::set_memo_max_bytes_override(None);
        }
        let [default, none, partial] = admissions;
        assert!(
            default.0 > 0 && default.1 == 0,
            "{layout:?} default budget: {default:?}"
        );
        assert_eq!(none.0, 0, "{layout:?} no budget keeps nothing: {none:?}");
        assert!(
            partial.0 > 0 && partial.1 > 0,
            "{layout:?} partial budget: {partial:?}"
        );
    }
}

#[tokio::test]
async fn fields_that_do_not_rebuild_from_terms_keep_the_source_path() {
    let docs = corpus(120);
    // One value per field kind the index terms cannot rebuild: a number on
    // a keyword, an array, and an empty string (no term).
    let odd = vec![
        (
            "odd1".to_owned(),
            json!({"UID": "o1", "SEXE": 1, "NOM": "X"}),
        ),
        (
            "odd2".to_owned(),
            json!({"UID": "o2", "DEPARTEMENT_DECES": ["75", "2A"], "NOM": "Y"}),
        ),
        ("odd3".to_owned(), json!({"UID": "o3", "SOURCE": ""})),
    ];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &odd).await;
        for aggs in [
            json!({"sex": {"terms": {"field": "SEXE"}}}),
            json!({"d": {"terms": {"field": "DEPARTEMENT_DECES"}}}),
            json!({"s": {"cardinality": {"field": "SOURCE"}}}),
            composite(&[("sex", "SEXE"), ("lastName", "NOM.raw")], None),
        ] {
            let body = agg_body(no_criteria(), 0.0, aggs);
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?}: {body}");
            assert!(!served, "{layout:?}: doc values served {body}");
        }
        // The clean fields of the same index are still served.
        let body = agg_body(
            no_criteria(),
            0.0,
            json!({"n": {"terms": {"field": "NOM.raw"}}, "d": histogram("DATE_DECES_NORM")}),
        );
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: {body}");
        assert!(served, "{layout:?}: {body}");
    }
}

#[tokio::test]
async fn integer_count_scans_use_the_index_terms() {
    for age in [json!(87.0), json!([87.0, 88.0])] {
        let docs = [("age".to_owned(), json!({"AGE_DECES": age}))];
        let state = build(Layout::SingleRam, &docs, &[]).await;
        let router = app_router_with_state(AppRouterState {
            app: state,
            ..Default::default()
        });
        for query in [
            json!({"terms": {"AGE_DECES": [87]}}),
            json!({"bool": {"must": [
                {"term": {"AGE_DECES": 87}}, {"range": {"AGE_DECES": {"gte": 87, "lte": 88}}}
            ]}}),
            json!({"bool": {"must": [
                {"term": {"AGE_DECES": "87.0"}}, {"exists": {"field": "AGE_DECES"}}
            ]}}),
        ] {
            let body = json!({"query": query, "track_total_hits": true}).to_string();
            let count = send(
                &router,
                Method::POST,
                &format!("/{INDEX}/_count"),
                body.clone(),
            )
            .await;
            let search = send(&router, Method::POST, &format!("/{INDEX}/_search"), body).await;
            assert_eq!(count["count"], 1, "{query}: {count}");
            assert_eq!(search["hits"]["total"]["value"], 1, "{query}: {search}");
        }
    }
}

#[tokio::test]
async fn integer_fields_coerce_like_elasticsearch() {
    let docs: Vec<_> = [
        json!(87),
        json!(87.0),
        json!("87"),
        json!("87.0"),
        json!("087"),
        json!("+87"),
        json!(8.5),
        json!(-8.5),
        json!(-0.5),
        json!(-0.0),
        json!("-0"),
        json!(""),
        Value::Null,
    ]
    .into_iter()
    .enumerate()
    .map(|(id, age)| (id.to_string(), json!({"AGE_DECES": age})))
    .collect();
    let state = build(Layout::DiskMultiSegment, &docs, &[]).await;
    let body = agg_body(
        no_criteria(),
        0.0,
        json!({"age": {"terms": {"field": "AGE_DECES"}}}),
    );
    let (reference, fast, served) = both_paths(&state, &body);
    assert_eq!(reference, fast);
    assert!(served);
    assert_eq!(super::take_streaming_terms_served_for_test(), 0);
    let response: Value = serde_json::from_str(&fast).unwrap();
    let buckets = response["aggregations"]["age"]["buckets"]
        .as_array()
        .unwrap();
    assert_eq!(buckets.len(), 4);
    assert_eq!(buckets[0]["key"].as_f64(), Some(87.0));
    assert_eq!(buckets[0]["doc_count"], 6);
    assert_eq!(buckets[1]["key"].as_f64(), Some(0.0));
    assert_eq!(buckets[1]["doc_count"], 3);
    assert_eq!(buckets[2]["key"].as_f64(), Some(-8.0));
    assert_eq!(buckets[3]["key"].as_f64(), Some(8.0));

    let router = app_router_with_state(AppRouterState {
        app: state,
        ..Default::default()
    });
    for (query, expected) in [
        (json!({"term": {"AGE_DECES": 87.0}}), 6),
        (json!({"match": {"AGE_DECES": "87.0"}}), 6),
        (json!({"term": {"AGE_DECES": 8.5}}), 0),
        (json!({"exists": {"field": "AGE_DECES"}}), 11),
    ] {
        let body = json!({"query": query, "track_total_hits": true}).to_string();
        let response = send(&router, Method::POST, &format!("/{INDEX}/_search"), body).await;
        assert_eq!(
            response["hits"]["total"]["value"], expected,
            "{query}: {response}"
        );
    }
}

#[tokio::test]
async fn integer_readers_and_write_counter_distinguish_absent_and_refused_values() {
    let router = crate::app_router();
    let mapping = json!({"mappings":{"properties":{
        "age": {"type": "short", "fields": {"raw": {"type": "keyword"}}},
        "single": {"type": "float"}, "double": {"type": "double"}, "keyword": {"type": "keyword"},
        "case": {"type": "keyword"}
    }}});
    let created = send(&router, Method::PUT, "/int-readers", mapping.to_string()).await;
    assert_eq!(created["acknowledged"], true);
    let scrape_refusals = || async {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/_prometheus_metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = std::str::from_utf8(&body).unwrap();
        let line = body
            .lines()
            .find(|line| {
                line.starts_with("surch_integer_values_refused_total{")
                    && line.contains("index=\"int-readers\"")
                    && line.contains("field=\"age\"")
            })
            .expect("counter registered on first write");
        line.split_whitespace()
            .last()
            .unwrap()
            .parse::<u64>()
            .unwrap()
    };
    let response = send(
        &router,
        Method::PUT,
        "/int-readers/_doc/scalar",
        json!({
            "age": 87.0, "single": 87.0, "double": 87.0, "keyword": "87.0", "case": "scalar"
        })
        .to_string(),
    )
    .await;
    assert_eq!(response["result"], "created");
    assert_eq!(scrape_refusals().await, 0);
    let bulk = concat!(
        "{\"index\":{\"_id\":\"absent\"}}\n{\"age\":[\"\",null]}\n",
        "{\"index\":{\"_id\":\"array\"}}\n{\"age\":[87.0,[88.0,\"abc\",\"\"]],\"case\":\"array\"}\n",
        "{\"index\":{\"_id\":\"white\"}}\n{\"age\":\"   \",\"case\":\"white\"}\n",
        "{\"index\":{\"_id\":\"refused\"}}\n{\"age\":\"NaN\",\"case\":\"refused\"}\n",
        "{\"create\":{\"_id\":\"scalar\"}}\n{\"age\":40000}\n",
        "{\"index\":{\"_id\":\"empty\"}}\n{\"age\":\"\"}\n",
    );
    let result = send(&router, Method::POST, "/int-readers/_bulk", bulk.to_owned()).await;
    assert_eq!(result["items"][4]["create"]["status"], 409);
    assert_eq!(result["items"][5]["index"]["status"], 201);
    assert_eq!(scrape_refusals().await, 3);
    for (query, total) in [
        (json!({"exists": {"field": "age"}}), 4),
        (json!({"terms": {"age": ["87.0"]}}), 2),
        (json!({"term": {"age": "   "}}), 0),
    ] {
        let response = send(
            &router,
            Method::POST,
            "/int-readers/_count",
            json!({"query": query}).to_string(),
        )
        .await;
        assert_eq!(response["count"], total, "{query}: {response}");
    }
    let response = send(
        &router,
        Method::POST,
        "/int-readers/_search",
        json!({
            "sort":[{"age":{"order":"desc","missing":87.0}}],
            "aggs": {"values":{"terms":{"field":"age"}}}
        })
        .to_string(),
    )
    .await;
    let hits = response["hits"]["hits"].as_array().unwrap();
    assert_eq!(hits[0]["_id"], "array");
    assert_eq!(hits[0]["sort"], json!([88]));
    for hit in &hits[1..] {
        assert_eq!(hit["sort"], json!([87]));
    }
    let buckets = response["aggregations"]["values"]["buckets"]
        .as_array()
        .unwrap();
    for key in ["   ", "NaN", "abc"] {
        assert!(
            buckets
                .iter()
                .any(|bucket| bucket["key"] == key && bucket["doc_count"] == 1),
            "{key:?}: {buckets:?}"
        );
    }
    assert!(
        buckets.iter().all(|bucket| bucket["key"] != ""),
        "{buckets:?}"
    );
    for (id, expected) in [
        ("array", 3.0),
        ("white", 3.0),
        ("refused", 3.0),
        ("scalar", 87.0),
    ] {
        let response = send(
            &router,
            Method::POST,
            "/int-readers/_search",
            json!({
                "query": {"function_score": {"query": {"term":{"case":id}},
                    "functions": [{"field_value_factor":{"field":"age","missing":3}}], "boost_mode":"replace"}}
            })
            .to_string(),
        )
        .await;
        assert_eq!(
            response["hits"]["hits"][0]["_score"].as_f64(),
            Some(expected),
            "{id}: {response}"
        );
    }
    for field in ["single", "double", "keyword", "age.raw"] {
        for (term, expected) in [("87.0", if field == "age.raw" { 2 } else { 1 }), ("87", 0)] {
            let response = send(
                &router,
                Method::POST,
                "/int-readers/_search",
                json!({"query": {"term": {field: term}}, "track_total_hits": true}).to_string(),
            )
            .await;
            assert_eq!(
                response["hits"]["total"]["value"], expected,
                "{field}: {response}"
            );
        }
    }
    assert_eq!(scrape_refusals().await, 3);
}

#[tokio::test]
async fn small_matched_sets_and_other_shapes_keep_the_general_path() {
    let state = build(Layout::SingleRamWithDeletes, &corpus(200), &[]).await;
    let indices = vec![INDEX.to_owned()];
    for body in [
        // Below the doc-values threshold (no override): general path.
        agg_body(
            no_criteria(),
            0.0,
            json!({"s": {"terms": {"field": "SEXE"}}}),
        ),
        // Hits requested, a superset candidate set, a full-scan clause.
        json!({"size": 1, "aggs": {"s": {"terms": {"field": "SEXE"}}}}),
        json!({"size": 0, "query": {"bool": {"must_not": [{"match": {"SEXE": "M"}}]}},
               "aggs": {"s": {"terms": {"field": "SEXE"}}}}),
        json!({"size": 0, "query": {"wildcard": {"NOM": "dup*"}},
               "aggs": {"s": {"terms": {"field": "SEXE"}}}}),
        // A text field is not a doc-values field.
        json!({"size": 0, "aggs": {"s": {"terms": {"field": "NOM"}}}}),
    ] {
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_doc_values_aggs_served_for_test();
        run_search(&state, &indices, &request);
        assert_eq!(take_doc_values_aggs_served_for_test(), 0, "{body}");
    }
}

/// Threshold docs: the first `matched` of `total` carry `NOM=DUPONT`
/// (the only documents a `match NOM=dupont` selects), every document
/// carries the sub-field columns the threshold bodies aggregate, with
/// a few missing values. Ids avoid the delete list of `build`.
fn threshold_docs(total: usize, matched: usize) -> Vec<(String, Value)> {
    const COMMUNES: [&str; 4] = ["Paris", "Lyon", "Ajaccio", "Bastia"];
    (0..total)
        .map(|n| {
            let mut source = json!({
                "UID": format!("t{n:05}"),
                "NOM": if n < matched {
                    "DUPONT".to_owned()
                } else {
                    format!("ZULU{}", n % 9)
                },
                "PRENOM": "JEAN",
                "SEXE": if n % 2 == 0 { "M" } else { "F" },
                "DATE_NAISSANCE_NORM": format!("{}0101", 1950 + (n % 5)),
                "DATE_DECES_NORM": format!("{}0601", 2000 + (n % 7)),
            });
            if n % 11 != 5 {
                source["COMMUNE_NAISSANCE"] = json!(COMMUNES[n % COMMUNES.len()]);
            }
            if n % 13 != 6 {
                source["DATE_NAISSANCE"] = json!(format!("{}0101", 1950 + (n % 5)));
            }
            (format!("t{n:05}"), source)
        })
        .collect()
}

/// All-subfield-column aggregations (composite + cardinalities +
/// date_histogram + terms), paged by `after` when `after` is given.
fn threshold_aggs(after: Option<&Value>) -> Value {
    let mut composite_agg = json!({
        "bucketResults": {"composite": {"size": 7, "sources": [
            {"nom": {"terms": {"field": "NOM.raw"}}},
            {"commune": {"terms": {"field": "COMMUNE_NAISSANCE.raw"}}},
            {"birth": {"date_histogram": {"field": "DATE_NAISSANCE.raw",
                                           "calendar_interval": "year"}}},
        ]}},
        "nom_card": {"cardinality": {"field": "NOM.raw"}},
        "commune_card": {"cardinality": {"field": "COMMUNE_NAISSANCE.raw"}},
        "birth_hist": {"date_histogram": {"field": "DATE_NAISSANCE.raw",
                                           "calendar_interval": "year"}},
        "names": {"terms": {"field": "NOM.raw", "size": 3}},
    });
    if let Some(after) = after {
        composite_agg["bucketResults"]["composite"]["after"] = after.clone();
    }
    composite_agg
}

fn threshold_body(min_score: f64, after: Option<&Value>) -> Value {
    json!({
        "min_score": min_score, "track_total_hits": true, "size": 0,
        "query": {"match": {"NOM": "dupont"}},
        "sort": [{"_score": "desc"}],
        "aggs": threshold_aggs(after),
    })
}

/// Aggregations over matched sets of size 0, 1, a few, just under, at
/// and just over `DOC_VALUES_MIN_MATCHED` (2 048), and the whole index:
/// the sub-field-column bodies are served by the doc-values path at
/// EVERY size (the default routing below builds no whole-index
/// projection), and every answer — composite pages included, with
/// and without `min_score` — is byte-identical to the general path.
/// PR #32 round 3: sizes at or below the threshold walk the columns
/// selectively; sizes above it take main's walk (proven by counters
/// in `large_dense_matched_set_takes_the_main_paths`).
#[tokio::test]
async fn subfield_aggs_at_every_matched_size_equal_the_source_path() {
    let indices = vec![INDEX.to_owned()];
    for (total, matched) in [
        (300usize, 0usize),
        (300, 1),
        (300, 3),
        (2_600, 2_047),
        (2_600, 2_048),
        (2_600, 2_049),
        (2_100, 2_100),
    ] {
        let docs = threshold_docs(total, matched);
        for layout in [Layout::SingleRamWithDeletes, Layout::DiskMultiSegment] {
            let state = build(layout, &docs, &[]).await;
            let mut after: Option<Value> = None;
            for page in 0..50 {
                let body = threshold_body(0.0, after.as_ref());
                let (reference, fast, served) = both_paths(&state, &body);
                assert_eq!(
                    fast, reference,
                    "{layout:?} matched={matched} page {page}: {body}"
                );
                assert!(
                    served,
                    "{layout:?} matched={matched}: forced doc values declined"
                );
                // Default routing (no override): still served, still
                // identical, and still no whole-index projection.
                let request = parse_search_request(&body.to_string()).expect("valid");
                take_doc_values_aggs_served_for_test();
                take_subfield_projections_for_test();
                let default = serialized(run_search(&state, &indices, &request));
                assert_eq!(
                    default, reference,
                    "{layout:?} matched={matched}: default routing"
                );
                assert_eq!(
                    take_doc_values_aggs_served_for_test(),
                    1,
                    "{layout:?} matched={matched}: small sub-field sets must be served"
                );
                assert_eq!(
                    take_subfield_projections_for_test(),
                    0,
                    "{layout:?} matched={matched}: whole-index projection built"
                );
                let parsed: Value = serde_json::from_str(&default).expect("json");
                assert_eq!(
                    parsed["hits"]["total"]["value"],
                    json!(matched),
                    "{layout:?} matched={matched} page {page}"
                );
                match parsed["aggregations"]["bucketResults"].get("after_key") {
                    Some(key) => after = Some(key.clone()),
                    None => break,
                }
                assert!(page < 49, "composite paging never ended");
            }
            // Same bodies under a `min_score` that keeps the set and
            // one that empties it: identical either way.
            for min_score in [0.5, 999.0] {
                let body = threshold_body(min_score, None);
                let (reference, fast, _) = both_paths(&state, &body);
                assert_eq!(
                    fast, reference,
                    "{layout:?} matched={matched} min={min_score}"
                );
            }
        }
    }
}

/// Work-counting proof: a 3-document matched set over a 3 000-document
/// index builds NO whole-index sub-field projection on either path —
/// the general path (doc values forced off, sort + aggregations on
/// sub-fields, hits requested) reads each column once through the
/// bounded per-id reader, and the doc-values path answers the `size: 0`
/// shape directly. With every column read forced to fail, both paths
/// answer the ES-shaped 500 instead of a partial 200; an empty matched
/// set reads no column at all and still answers.
#[tokio::test]
async fn small_matched_set_builds_no_whole_index_projection() {
    let docs = threshold_docs(3_000, 3);
    let indices = vec![INDEX.to_owned()];
    for layout in [Layout::SingleRamWithDeletes, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        // General path: field sort on `NOM.raw` + sub-field aggregations.
        let body = json!({
            "query": {"match": {"NOM": "dupont"}},
            "sort": [{"NOM.raw": "asc"}], "size": 10, "track_total_hits": true,
            "aggs": {
                "names": {"terms": {"field": "NOM.raw"}},
                "communes": {"cardinality": {"field": "COMMUNE_NAISSANCE.raw"}},
            },
        });
        let request = parse_search_request(&body.to_string()).expect("valid");
        set_doc_values_aggs_override_for_test(Some(false));
        take_subfield_projections_for_test();
        take_subfield_reads_for_test();
        let response = run_search_checked(&state, &indices, &request)
            .expect("the general path answers over the matched set");
        assert_eq!(
            take_subfield_projections_for_test(),
            0,
            "{layout:?}: whole-index projection built"
        );
        assert!(
            take_subfield_reads_for_test() >= 2,
            "{layout:?}: bounded per-id column reads expected"
        );
        let value = serde_json::to_value(&response).expect("json");
        assert_eq!(
            value["hits"]["total"],
            json!({"value": 3, "relation": "eq"}),
            "{value}"
        );
        let ids: Vec<&str> = value["hits"]["hits"]
            .as_array()
            .expect("hits")
            .iter()
            .map(|hit| hit["_id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, ["t00000", "t00001", "t00002"], "{layout:?}: {value}");
        assert_eq!(
            value["aggregations"]["names"]["buckets"],
            json!([{"key": "dupont", "doc_count": 3}]),
            "{layout:?}: {value}"
        );
        assert_eq!(
            value["aggregations"]["communes"]["value"],
            json!(3),
            "{layout:?}: {value}"
        );

        // The same request with unreadable columns: ES-shaped 500.
        set_subfield_read_fail_for_test(true);
        let error = run_search_checked(&state, &indices, &request)
            .expect_err("an unreadable column must fail the search");
        set_subfield_read_fail_for_test(false);
        set_doc_values_aggs_override_for_test(None);
        assert_eq!(error.status, 500, "{layout:?}");
        let error_value = serde_json::to_value(&error).expect("json");
        assert_eq!(
            error_value["error"]["type"],
            "search_phase_execution_exception"
        );
        assert!(
            error_value["error"]["caused_by"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("failed to read keyword column")),
            "{layout:?}: {error_value}"
        );

        // Doc-values path (default routing, `size: 0`): served, no
        // whole-index projection, and the same 500 on a read failure.
        let body = threshold_body(0.0, None);
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_subfield_projections_for_test();
        let ok = run_search_checked(&state, &indices, &request)
            .expect("the doc-values path answers over the matched set");
        assert_eq!(take_subfield_projections_for_test(), 0, "{layout:?}");
        assert_eq!(
            serde_json::to_value(&ok).expect("json")["hits"]["total"],
            json!({"value": 3, "relation": "eq"})
        );
        set_subfield_read_fail_for_test(true);
        let error = run_search_checked(&state, &indices, &request)
            .expect_err("an unreadable column must fail the aggregation");
        set_subfield_read_fail_for_test(false);
        assert_eq!(error.status, 500, "{layout:?}");
        let error_value = serde_json::to_value(&error).expect("json");
        assert_eq!(
            error_value["error"]["type"],
            "search_phase_execution_exception"
        );
        assert!(
            error_value["error"]["caused_by"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("failed to read keyword column")),
            "{layout:?}: {error_value}"
        );

        // Empty matched set: no column is read, even forced to fail.
        let body = json!({
            "size": 0, "track_total_hits": true,
            "query": {"match": {"NOM": "qqqqzz"}},
            "aggs": {"names": {"terms": {"field": "NOM.raw"}}},
        });
        let request = parse_search_request(&body.to_string()).expect("valid");
        set_subfield_read_fail_for_test(true);
        take_subfield_projections_for_test();
        let empty = run_search_checked(&state, &indices, &request)
            .expect("an empty matched set needs no column read");
        set_subfield_read_fail_for_test(false);
        assert_eq!(take_subfield_projections_for_test(), 0, "{layout:?}");
        assert_eq!(
            serde_json::to_value(&empty).expect("json")["hits"]["total"],
            json!({"value": 0, "relation": "eq"})
        );
    }
}

/// PR #32 round 2 memory discrimination (API level): a 3-document
/// matched set, scattered across the index (first / middle / last
/// document), over a high-cardinality `NOM.raw` column (one distinct
/// value per unmatched document) reads no whole spilled column and —
/// on the single-segment layout — no whole dictionary either, on BOTH
/// the doc-values path (default routing) and the general path
/// (one-pass matched projections). Answers stay byte-identical to
/// the other path. On the multi-segment layout the whole-dictionary
/// counter is not asserted: a per-document segment's one-entry
/// dictionary is legitimately O(matched in segment).
#[tokio::test]
async fn sparse_matched_set_over_high_cardinality_column_reads_no_whole_dict_or_column() {
    const TOTAL: usize = 6_000;
    const MATCHED_AT: [usize; 3] = [0, 2_999, TOTAL - 1];
    let docs: Vec<(String, Value)> = (0..TOTAL)
        .map(|n| {
            let mut source = json!({
                "UID": format!("h{n:05}"),
                "NOM": if MATCHED_AT.contains(&n) {
                    "DUPONT".to_owned()
                } else {
                    format!("ZULU{n:05}")
                },
                "PRENOM": "JEAN",
                "SEXE": if n % 2 == 0 { "M" } else { "F" },
                "DATE_NAISSANCE_NORM": format!("{}0101", 1950 + (n % 5)),
                "DATE_DECES_NORM": format!("{}0601", 2000 + (n % 7)),
            });
            if n % 11 != 5 {
                source["COMMUNE_NAISSANCE"] = json!(["Paris", "Lyon", "Ajaccio", "Bastia"][n % 4]);
            }
            (format!("h{n:05}"), source)
        })
        .collect();
    let indices = vec![INDEX.to_owned()];
    // `size: 0` doc-values shape, aggregations on the high-cardinality
    // column only (other columns' tiny dictionaries would legitimately
    // take the bounded whole-dict read).
    let agg_body = json!({
        "track_total_hits": true, "size": 0,
        "query": {"match": {"NOM": "dupont"}},
        "sort": [{"_score": "desc"}],
        "aggs": {
            "bucketResults": {"composite": {"size": 100, "sources": [
                {"nom": {"terms": {"field": "NOM.raw"}}},
            ]}},
            "nom_card": {"cardinality": {"field": "NOM.raw"}},
            "names": {"terms": {"field": "NOM.raw"}},
        },
    });
    for layout in [Layout::DiskBackedWithDeletes, Layout::DiskMultiSegment] {
        let single_segment = matches!(layout, Layout::DiskBackedWithDeletes);
        let state = build(layout, &docs, &[]).await;
        let (reference, fast, served) = both_paths(&state, &agg_body);
        assert_eq!(fast, reference, "{layout:?}: {agg_body}");
        assert!(served, "{layout:?}: forced doc values declined");
        let parsed: Value = serde_json::from_str(&fast).expect("json");
        assert_eq!(parsed["hits"]["total"]["value"], json!(3), "{layout:?}");
        assert_eq!(
            parsed["aggregations"]["nom_card"]["value"],
            json!(1),
            "{layout:?}"
        );
        assert_eq!(
            parsed["aggregations"]["bucketResults"]["buckets"],
            json!([{"key": {"nom": "dupont"}, "doc_count": 3}]),
            "{layout:?}: {parsed}"
        );

        // Default routing (doc values): selective reads only.
        let request = parse_search_request(&agg_body.to_string()).expect("valid");
        take_doc_values_aggs_served_for_test();
        take_subfield_projections_for_test();
        take_subfield_whole_column_reads_for_test();
        take_subfield_whole_dict_reads_for_test();
        let default = serialized(run_search(&state, &indices, &request));
        assert_eq!(default, reference, "{layout:?}: default routing");
        assert_eq!(take_doc_values_aggs_served_for_test(), 1, "{layout:?}");
        assert_eq!(take_subfield_projections_for_test(), 0, "{layout:?}");
        assert_eq!(
            take_subfield_whole_column_reads_for_test(),
            0,
            "{layout:?}: whole spilled column materialised for a 3-document set"
        );
        if single_segment {
            assert_eq!(
                take_subfield_whole_dict_reads_for_test(),
                0,
                "{layout:?}: whole high-cardinality dictionary rebuilt for a 3-document set"
            );
        }

        // General path (doc values off, sort + agg on NOM.raw, hits):
        // one-pass matched projections, still no whole reads.
        let body = json!({
            "query": {"match": {"NOM": "dupont"}},
            "sort": [{"NOM.raw": "asc"}], "size": 10, "track_total_hits": true,
            "aggs": {"names": {"terms": {"field": "NOM.raw"}}},
        });
        let request = parse_search_request(&body.to_string()).expect("valid");
        set_doc_values_aggs_override_for_test(Some(false));
        take_subfield_projections_for_test();
        take_subfield_reads_for_test();
        take_subfield_whole_column_reads_for_test();
        take_subfield_whole_dict_reads_for_test();
        let response = run_search_checked(&state, &indices, &request)
            .expect("the general path answers over the matched set");
        set_doc_values_aggs_override_for_test(None);
        assert_eq!(take_subfield_projections_for_test(), 0, "{layout:?}");
        assert!(
            take_subfield_reads_for_test() >= 1,
            "{layout:?}: bounded streaming column read expected"
        );
        assert_eq!(
            take_subfield_whole_column_reads_for_test(),
            0,
            "{layout:?}: general path materialised a whole spilled column"
        );
        if single_segment {
            assert_eq!(
                take_subfield_whole_dict_reads_for_test(),
                0,
                "{layout:?}: general path rebuilt the whole dictionary"
            );
        }
        let value = serde_json::to_value(&response).expect("json");
        assert_eq!(
            value["hits"]["total"],
            json!({"value": 3, "relation": "eq"}),
            "{value}"
        );
        assert_eq!(
            value["aggregations"]["names"]["buckets"],
            json!([{"key": "dupont", "doc_count": 3}]),
            "{value}"
        );
    }
}

/// PR #32 round 3 gate proof, by counters: a large DENSE matched set
/// (3 000 of 3 000) takes main's doc-values path — it materialises
/// the spilled columns whole and lays composite ordinals out densely
/// by doc id — while the general path probes each spilled column
/// whole and discards it, then streams only the matched values
/// (429 lot: no whole-index projection map is built any more; the
/// probe keeps decision D3's error surface). A 3-document set over
/// the same index shape builds no whole-index projection,
/// materialises no whole column, and lays its ordinals out
/// compactly. Answers stay byte-identical across the two paths at
/// both sizes.
#[tokio::test]
async fn large_dense_matched_set_takes_the_main_paths() {
    let indices = vec![INDEX.to_owned()];
    let body = threshold_body(0.0, None);
    let request = parse_search_request(&body.to_string()).expect("valid");

    // Large dense leg.
    let state = build(
        Layout::DiskBackedWithDeletes,
        &threshold_docs(3_000, 3_000),
        &[],
    )
    .await;
    set_doc_values_aggs_override_for_test(Some(false));
    take_subfield_projections_for_test();
    take_subfield_whole_column_reads_for_test();
    let reference = serialized(run_search(&state, &indices, &request));
    assert_eq!(
        take_subfield_projections_for_test(),
        0,
        "large general path must not build a whole-index projection (429 lot)"
    );
    assert!(
        take_subfield_whole_column_reads_for_test() >= 1,
        "large general path must probe every spilled column whole (decision D3)"
    );
    take_doc_values_aggs_served_for_test();
    take_doc_ordinal_layouts_for_test();
    take_subfield_whole_column_reads_for_test();
    take_subfield_projections_for_test();
    set_doc_values_aggs_override_for_test(Some(true));
    let fast = serialized(run_search(&state, &indices, &request));
    set_doc_values_aggs_override_for_test(None);
    assert_eq!(fast, reference, "large dense set: doc values vs general");
    assert_eq!(take_doc_values_aggs_served_for_test(), 1);
    let (dense, compact) = take_doc_ordinal_layouts_for_test();
    assert!(
        dense >= 1 && compact == 0,
        "large composite must use main's dense ordinals, got dense={dense} compact={compact}"
    );
    assert!(
        take_subfield_whole_column_reads_for_test() >= 1,
        "large doc-values walk must materialise spilled columns whole (main)"
    );
    assert_eq!(take_subfield_projections_for_test(), 0);

    // Small counterpart leg.
    let state = build(
        Layout::DiskBackedWithDeletes,
        &threshold_docs(3_000, 3),
        &[],
    )
    .await;
    set_doc_values_aggs_override_for_test(Some(false));
    take_subfield_projections_for_test();
    let reference = serialized(run_search(&state, &indices, &request));
    assert_eq!(
        take_subfield_projections_for_test(),
        0,
        "small general path must not build a whole-index projection"
    );
    take_doc_values_aggs_served_for_test();
    take_doc_ordinal_layouts_for_test();
    take_subfield_whole_column_reads_for_test();
    set_doc_values_aggs_override_for_test(Some(true));
    let fast = serialized(run_search(&state, &indices, &request));
    set_doc_values_aggs_override_for_test(None);
    assert_eq!(fast, reference, "small set: doc values vs general");
    assert_eq!(take_doc_values_aggs_served_for_test(), 1);
    let (dense, compact) = take_doc_ordinal_layouts_for_test();
    assert!(
        compact >= 1 && dense == 0,
        "small composite must use compact ordinals, got dense={dense} compact={compact}"
    );
    assert_eq!(
        take_subfield_whole_column_reads_for_test(),
        0,
        "small doc-values walk must not materialise a whole spilled column"
    );
}

/// PR #32 round 3 corruption: a dictionary code outside the
/// dictionary answers the ES-shaped 500 on BOTH the doc-values path
/// (default routing, `size: 0`) and the general path — never a
/// partial 200 with the corrupt document read as missing. The same
/// requests succeed before the corruption lands.
#[tokio::test]
async fn out_of_range_dictionary_code_answers_es_500() {
    let docs = threshold_docs(300, 3);
    let indices = vec![INDEX.to_owned()];
    let shapes: [(&str, Value, Option<bool>); 2] = [
        ("doc-values", threshold_body(0.0, None), None),
        (
            "general",
            json!({
                "track_total_hits": true, "size": 10,
                "query": {"match": {"NOM": "dupont"}},
                "sort": [{"_score": "desc"}],
                "aggs": {"names": {"terms": {"field": "NOM.raw"}}},
            }),
            Some(false),
        ),
    ];
    for (label, body, override_mode) in shapes {
        let state = build(Layout::SingleRamWithDeletes, &docs, &[]).await;
        let request = parse_search_request(&body.to_string()).expect("valid");
        set_doc_values_aggs_override_for_test(override_mode);
        run_search_checked(&state, &indices, &request)
            .expect("the uncorrupted column answers normally");
        assert!(
            state.corrupt_subfield_code_for_test(INDEX, "NOM.raw", 0, 9_999),
            "{label}: corruption hook must land on doc 0's resident code"
        );
        let error = run_search_checked(&state, &indices, &request)
            .expect_err("an out-of-range dictionary code must fail the search");
        set_doc_values_aggs_override_for_test(None);
        assert_eq!(error.status, 500, "{label}");
        let error_value = serde_json::to_value(&error).expect("json");
        assert_eq!(
            error_value["error"]["type"], "search_phase_execution_exception",
            "{label}: {error_value}"
        );
        assert!(
            error_value["error"]["caused_by"]["reason"]
                .as_str()
                .is_some_and(|reason| reason.contains("failed to read keyword column [NOM.raw]")),
            "{label}: {error_value}"
        );
    }
}

/// PR #32 round 2: the threshold generator really leaves
/// `DATE_NAISSANCE` missing (requests `n % 13 == 6`) — before the fix
/// the field was set unconditionally in the base JSON and merely
/// re-set by the conditional, so the missing-value case was never
/// exercised — and a large DENSE matched set (every document) keeps
/// byte-identical composite pages with missing birth dates dropped.
#[tokio::test]
async fn dense_matched_set_and_missing_birth_dates_equal_the_source_path() {
    for (n, (_, source)) in threshold_docs(50, 0).iter().enumerate() {
        assert_eq!(
            source.get("DATE_NAISSANCE").is_none(),
            n % 13 == 6,
            "doc {n}: DATE_NAISSANCE presence"
        );
    }
    let docs = threshold_docs(3_000, 3_000);
    let indices = vec![INDEX.to_owned()];
    for layout in [Layout::SingleRamWithDeletes, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        let mut after: Option<Value> = None;
        for page in 0..10 {
            let body = threshold_body(0.0, after.as_ref());
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?} page {page}: {body}");
            assert!(served, "{layout:?} page {page}");
            let request = parse_search_request(&body.to_string()).expect("valid");
            take_doc_values_aggs_served_for_test();
            let default = serialized(run_search(&state, &indices, &request));
            assert_eq!(
                default, reference,
                "{layout:?} page {page}: default routing"
            );
            assert_eq!(
                take_doc_values_aggs_served_for_test(),
                1,
                "{layout:?} page {page}"
            );
            let parsed: Value = serde_json::from_str(&default).expect("json");
            assert_eq!(parsed["hits"]["total"]["value"], json!(3_000), "{layout:?}");
            match parsed["aggregations"]["bucketResults"].get("after_key") {
                Some(key) => after = Some(key.clone()),
                None => break,
            }
            assert!(page < 9, "{layout:?}: composite paging never ended");
        }
    }
}

/// PR #32 round 2: a sparse composite over TOP-LEVEL fields (term
/// dictionary x postings, visits grouped by term — out of doc order)
/// fills its compact ordinals by prefix ranking and answers
/// byte-identically to the general path. Complements the sub-field
/// tests, whose column walk visits in doc order (synchronized walk).
#[tokio::test]
async fn sparse_term_source_composite_equals_the_source_path() {
    let docs = corpus(300);
    let body = json!({
        "track_total_hits": true, "size": 0,
        "query": {"match": {"NOM": "dupont"}},
        "aggs": {"buckets": {"composite": {"size": 100, "sources": [
            {"sex": {"terms": {"field": "SEXE"}}},
            {"age": {"terms": {"field": "AGE_DECES"}}},
        ]}}},
    });
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: {body}");
        assert!(served, "{layout:?}: forced doc values declined");
        let parsed: Value = serde_json::from_str(&fast).expect("json");
        let total = parsed["hits"]["total"]["value"].as_u64().expect("total");
        assert!(
            (1..150).contains(&total),
            "{layout:?}: expected a sparse matched set, got {total}"
        );
    }
}

/// The measured matchID shape (run E) on a small index: fuzzy `match`
/// on the name under `function_score`/`bool`, `min_score: 0`,
/// `size: 0`, `_score` sort, a composite over two keyword sub-fields
/// plus the two cardinalities on the same fields. Byte-identical to
/// the general path on every layout, served by doc values by default.
#[tokio::test]
async fn matchid_agg_shape_small_index_equals_the_source_path() {
    const NAMES: [&str; 5] = ["DUPONT", "DUPOND", "MARTIN", "DURAND", "PETIT"];
    const COMMUNES: [&str; 4] = ["Paris", "Saint-Étienne", "Ajaccio", "Lyon"];
    let docs: Vec<(String, Value)> = (0..400)
        .map(|n| {
            let mut source = json!({
                "UID": format!("m{n:04}"),
                "NOM": NAMES[n % NAMES.len()],
                "PRENOM": "JEAN",
                "SEXE": if n % 2 == 0 { "M" } else { "F" },
            });
            if n % 9 != 4 {
                source["COMMUNE_NAISSANCE"] = json!(COMMUNES[n % COMMUNES.len()]);
                source["COMMUNE_DECES"] = json!(COMMUNES[(n + 1) % COMMUNES.len()]);
            }
            (format!("m{n:04}"), source)
        })
        .collect();
    let query = json!({"function_score": {"query": {"bool": {"must": [
        {"bool": {"should": [
            {"match": {"NOM": {"query": "dupont", "fuzziness": "AUTO"}}},
            {"match": {"NOM.raw": "dupont"}},
        ], "minimum_should_match": 1}},
    ]}}}});
    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        for min_score in [0.0, 999.0] {
            let body = json!({
                "min_score": min_score, "track_total_hits": true,
                "query": query, "sort": [{"_score": "desc"}], "size": 0,
                "aggs": {
                    "bucketResults": {"composite": {"size": 1000, "sources": [
                        {"nom": {"terms": {"field": "NOM.raw"}}},
                        {"commune": {"terms": {"field": "COMMUNE_NAISSANCE.raw"}}},
                    ]}},
                    "nom_card": {"cardinality": {"field": "NOM.raw"}},
                    "commune_card": {"cardinality": {"field": "COMMUNE_NAISSANCE.raw"}},
                },
            });
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?} min={min_score}: {body}");
            let request = parse_search_request(&body.to_string()).expect("valid");
            take_doc_values_aggs_served_for_test();
            let default = serialized(run_search(&state, &[INDEX.to_owned()], &request));
            assert_eq!(
                default, reference,
                "{layout:?} min={min_score}: default routing"
            );
            assert_eq!(
                take_doc_values_aggs_served_for_test(),
                1,
                "{layout:?} min={min_score}: the matchID shape must be served"
            );
            let parsed: Value = serde_json::from_str(&default).expect("json");
            let total = parsed["hits"]["total"]["value"].as_u64().expect("total");
            if min_score == 0.0 {
                assert!(total > 0 && total < 400, "{layout:?}: total {total}");
            } else {
                assert_eq!(total, 0, "{layout:?}: min_score 999 keeps nothing");
            }
            assert!(served, "{layout:?} min={min_score}");
        }
    }
}

#[tokio::test]
async fn value_kinds_survive_a_restart_from_the_data_directory() {
    let root = crate::test_scratch::Scratch::new("l1c-kinds");
    let docs = corpus(150);
    let body = agg_body(
        no_criteria(),
        0.0,
        composite(&[("sex", "SEXE"), ("deathAge", "AGE_DECES")], None),
    );
    let before = {
        let state = AppState::open_with_data_dir(&root).expect("data dir");
        let router = app_router_with_state(AppRouterState {
            app: state.clone(),
            ..Default::default()
        });
        send(
            &router,
            Method::PUT,
            &format!("/{INDEX}"),
            definition_refreshed_on_read(),
        )
        .await;
        let mut ndjson = String::new();
        for (id, source) in &docs {
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n"));
        }
        send(&router, Method::POST, &format!("/{INDEX}/_bulk"), ndjson).await;
        send(
            &router,
            Method::POST,
            &format!("/{INDEX}/_refresh"),
            String::new(),
        )
        .await;
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference);
        assert!(served);
        fast
    };
    let state = AppState::open_with_data_dir(&root).expect("data dir reopens");
    let (reference, fast, served) = both_paths(&state, &body);
    assert_eq!(fast, reference);
    assert_eq!(fast, before);
    assert!(served, "the reopened index lost its value kinds");
    drop(state);
    let _ = std::fs::remove_dir_all(&root);
}

/// Per candidate `(id, f32 score bits)` of `query`, scored like the
/// generic exact path, with or without the merged fuzzy pass.
fn candidate_scores(state: &AppState, query: &super::SearchQuery, batch: bool) -> Vec<(u32, u32)> {
    let ctx = CandidateCtx::new(state, INDEX);
    let candidates = posting_candidates(&ctx, query, None)
        .expect("candidate resolution succeeds")
        .expect("postings-backed");
    let ids: Vec<u32> = candidates.ids.into_iter().collect();
    set_fuzzy_batch_disabled_for_test(!batch);
    let scores = state.with_search_reader(INDEX, |reader| {
        let reader = reader.expect("index");
        let mut scoring = SearchScoringContext::new(&reader, query).expect("scoring context");
        scoring.prepare_batch(query, &ids);
        // L7: a plan without a disjunction of two term leaves (a fuzzy
        // token with a single expansion) has nothing to merge.
        if !batch || ids.len() < super::FUZZY_BATCH_MIN_IDS {
            assert!(scoring.group_batch.is_empty(), "batch preparation");
        }
        ids.iter()
            .enumerate()
            .map(|(slot, &id)| {
                scoring.set_batch_slot(&ids, slot).unwrap();
                let score = score_for_query(query, id, &scoring, None).unwrap() as f32;
                (id, score.to_bits())
            })
            .collect()
    });
    set_fuzzy_batch_disabled_for_test(false);
    scores
}

fn fuzzy_shapes() -> Vec<Value> {
    vec![
        json!({"match": {"PRENOMS": {"query": "jean pierre", "fuzziness": "auto"}}}),
        json!({"match": {"PRENOMS": {"query": "jean jean pierre", "fuzziness": "auto",
                                     "operator": "and"}}}),
        json!({"match": {"NOM": {"query": "dupont", "fuzziness": 2, "boost": 3}}}),
        json!({"fuzzy": {"NOM": {"value": "martin", "fuzziness": 1}}}),
        json!({"match": {"NOM.raw": {"query": "dupont", "fuzziness": "auto"}}}),
        json!({"match": {"SEXE": {"query": "m", "fuzziness": 1}}}),
        name_query("Jean", "Dupont"),
        json!({"function_score": {"boost": 1.5, "query": {"bool": {"boost": 0.7, "should": [
            {"match": {"PRENOMS_NOM": {"query": "jean dupont", "fuzziness": "auto"}}},
            {"match": {"PRENOM_NOM": {"query": "pierre", "fuzziness": "auto", "boost": 2}}}
        ], "minimum_should_match": 1}}}}),
    ]
}

#[tokio::test]
async fn merged_fuzzy_pass_scores_bit_identical_to_the_per_document_scorer() {
    let docs = corpus(700);
    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        for shape in fuzzy_shapes() {
            let query = super::parse_search_query(&shape).expect("valid query");
            let reference = candidate_scores(&state, &query, false);
            let merged = candidate_scores(&state, &query, true);
            assert_eq!(merged, reference, "{layout:?}: {shape}");
        }
    }
}

#[tokio::test]
async fn merged_fuzzy_pass_keeps_search_responses_identical() {
    let docs = corpus(700);
    let indices = vec![INDEX.to_owned()];
    for layout in [Layout::SingleRamWithDeletes, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for shape in fuzzy_shapes() {
            for (min_score, size) in [(0.0, 700), (1.0, 20)] {
                let body = json!({"query": shape, "min_score": min_score,
                                  "track_total_hits": true, "size": size,
                                  "_source": ["UID"]});
                let request = parse_search_request(&body.to_string()).expect("valid");
                set_fuzzy_batch_disabled_for_test(true);
                let reference = serialized(run_search(&state, &indices, &request));
                set_fuzzy_batch_disabled_for_test(false);
                let merged = serialized(run_search(&state, &indices, &request));
                assert_eq!(merged, reference, "{layout:?}: {body}");
            }
        }
    }
}

/// A document whose analysis yields a blank term (`"--"` through the deces
/// `norm` normalizer gives `"  "`) used to stop the batch merge
/// (`PostingsError::EmptyTerm`), leaving it and the following documents out
/// of the index. Whitespace-only terms are now indexed like ES does and
/// empty terms are skipped, so the index covers every live document and the
/// doc-values path serves the same answer as the `_source` path.
#[tokio::test]
async fn a_blank_term_document_is_indexed_with_the_rest_of_its_batch() {
    let docs = corpus(120);
    let blank = vec![("blank".to_owned(), json!({"UID": "b1", "SOURCE": "--"}))];
    let mut after = blank.clone();
    after.extend(
        corpus(130)
            .into_iter()
            .skip(120)
            .map(|(id, source)| (format!("{id}x"), source)),
    );
    let state = build(Layout::SingleRam, &docs, &after).await;
    let covers = state.with_search_reader(INDEX, |reader| {
        reader.expect("index").index_covers_live_documents()
    });
    assert!(
        covers,
        "a blank-term document must not stop the batch merge"
    );
    for aggs in [
        json!({"sex": {"terms": {"field": "SEXE"}}}),
        json!({"n": {"terms": {"field": "NOM.raw"}}}),
    ] {
        let body = agg_body(no_criteria(), 0.0, aggs);
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{body}");
        assert!(served, "doc values declined {body}");
    }
}

/// Field-sorted searches served by `run_topk_field_sort` (sort keys read in
/// chunks, only the window hydrated) return byte for byte what the general
/// path returns (every match hydrated, then sorted): ascending and
/// descending dates with missing values, ties on equal dates and names,
/// a `_score` tie-break clause, a stored sub-field, a short, `from` paging,
/// a window larger than the match set, `size: 0` and `min_score`; sort keys
/// read in chunks of 7 (many chunk boundaries) and of the default size.
#[tokio::test]
async fn field_sorted_topk_equals_the_general_path() {
    let docs = corpus(700);
    let queries = [
        fuzzy_should("NOM", "Le Gall"),
        fuzzy_should("NOM", "DUPONT"),
        json!({"function_score": {"query": fuzzy_should("NOM", "Martin")}}),
        name_query("Jean", "Dupont"),
    ];
    let sorts = [
        json!([{"DATE_NAISSANCE_NORM": "asc"}]),
        json!([{"DATE_NAISSANCE_NORM": "desc"}]),
        json!([{"DATE_DECES_NORM": "desc"}, {"_score": "desc"}]),
        json!([{"NOM.raw": "asc"}, {"DATE_NAISSANCE_NORM": "asc"}]),
        json!([{"AGE_DECES": "asc"}]),
    ];
    let windows = [(0, 10), (7, 20), (0, 1000), (0, 0)];
    for (layout, chunk) in LAYOUTS
        .into_iter()
        .flat_map(|layout| [(layout, Some(7)), (layout, None)])
    {
        set_field_sort_key_chunk_for_test(chunk);
        let state = build(layout, &docs, &[]).await;
        let indices = vec![INDEX.to_owned()];
        for query in &queries {
            for sort in &sorts {
                for (from, size) in windows {
                    for min_score in [None, Some(0.0), Some(4.0)] {
                        let mut body = json!({
                            "query": query, "sort": sort, "from": from, "size": size,
                            "track_total_hits": true,
                        });
                        if let Some(min) = min_score {
                            body["min_score"] = json!(min);
                        }
                        let request = parse_search_request(&body.to_string()).expect("valid");
                        set_field_sort_topk_disabled_for_test(true);
                        let reference = serialized(run_search(&state, &indices, &request));
                        set_field_sort_topk_disabled_for_test(false);
                        take_field_sort_topk_served_for_test();
                        let fast = serialized(run_search(&state, &indices, &request));
                        let served = take_field_sort_topk_served_for_test() > 0;
                        assert_eq!(fast, reference, "{layout:?}: {body}");
                        assert!(served, "{layout:?}: field-sort top-K not served {body}");
                    }
                }
            }
        }
    }
    set_field_sort_key_chunk_for_test(None);
}

#[tokio::test]
async fn field_sorted_topk_orders_integer_subfields_with_missing_last() {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(
        &router,
        Method::PUT,
        "/integer-subfield-sort",
        json!({"mappings": {"properties": {
            "tag": {"type": "keyword"},
            "parent": {"type": "keyword", "fields": {"num": {"type": "integer"}}}
        }}})
        .to_string(),
    )
    .await;
    assert_eq!(created["acknowledged"], true);
    let bulk = concat!(
        "{\"index\":{\"_id\":\"missing\"}}\n{\"tag\":\"keep\"}\n",
        "{\"index\":{\"_id\":\"ten\"}}\n{\"tag\":\"keep\",\"parent\":\"10\"}\n",
        "{\"index\":{\"_id\":\"two\"}}\n{\"tag\":\"keep\",\"parent\":\"2\"}\n",
    );
    let indexed = send(
        &router,
        Method::POST,
        "/integer-subfield-sort/_bulk?refresh=true",
        bulk.to_owned(),
    )
    .await;
    assert_eq!(indexed["errors"], false, "{indexed}");
    assert!(state.has_subfield_column("integer-subfield-sort", "parent.num"));

    // Call `run_search` on the test thread so the thread-local top-K served
    // counter observes `run_topk_field_sort` (HTTP routes run on search
    // executor worker threads).
    let indices = ["integer-subfield-sort".to_owned()];
    let request = parse_search_request(
        &json!({
            "query": {"bool": {"must": [{"term": {"tag": "keep"}}]}},
            "sort": [{"parent.num": "asc"}],
            "size": 3
        })
        .to_string(),
    )
    .expect("valid");
    set_field_sort_topk_disabled_for_test(true);
    let reference = serialized(run_search(&state, &indices, &request));
    set_field_sort_topk_disabled_for_test(false);
    take_field_sort_topk_served_for_test();
    let fast = serialized(run_search(&state, &indices, &request));
    assert_eq!(take_field_sort_topk_served_for_test(), 1, "{fast}");
    assert_eq!(fast, reference);
    let response: Value = serde_json::from_str(&fast).expect("json");
    let hits = response["hits"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 3);
    assert_eq!(hits[0]["_id"], "two");
    assert_eq!(hits[0]["sort"], json!([2]));
    assert_eq!(hits[1]["_id"], "ten");
    assert_eq!(hits[1]["sort"], json!([10]));
    assert_eq!(hits[2]["_id"], "missing");
    assert_eq!(hits[2]["sort"], json!([i64::MAX]));
}

#[tokio::test]
async fn integer_sort_missing_uses_the_first_integer_mapping_in_an_alias() {
    let router = crate::app_router();
    for (index, properties) in [
        ("a-unmapped", json!({})),
        ("b-integer", json!({"age": {"type": "integer"}})),
    ] {
        let created = send(
            &router,
            Method::PUT,
            &format!("/{index}"),
            json!({"aliases": {"age-alias": {}}, "mappings": {"properties": properties}})
                .to_string(),
        )
        .await;
        assert_eq!(created["acknowledged"], true, "{created}");
    }
    let bulk = concat!(
        "{\"index\":{\"_id\":\"older\"}}\n{\"age\":100}\n",
        "{\"index\":{\"_id\":\"missing\"}}\n{}\n",
    );
    let indexed = send(
        &router,
        Method::POST,
        "/b-integer/_bulk?refresh=true",
        bulk.to_owned(),
    )
    .await;
    assert_eq!(indexed["errors"], false, "{indexed}");

    let response = send(
        &router,
        Method::POST,
        "/age-alias/_search",
        json!({"sort": [{"age": {"order": "asc", "missing": 87.0, "unmapped_type": "integer"}}]})
            .to_string(),
    )
    .await;
    let hits = response["hits"]["hits"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["_id"], "missing");
    assert_eq!(hits[0]["sort"], json!([87]));
    assert_eq!(hits[1]["_id"], "older");
}

/// Sort lot 1: a single-clause sort on a certified string field (dates
/// stored as `yyyyMMdd` strings, `keyword`) is ordered by walking the
/// field's terms; the response is byte for byte the one of the `_source`
/// key path, on every layout (deletes, several segments, disk postings),
/// both directions, missing values, ties, paging past the matches,
/// `size: 0` and `min_score`. Several clauses keep the `_source` path.
#[tokio::test]
async fn ordered_term_sort_equals_the_source_key_path() {
    let docs = corpus(700);
    let queries = [
        fuzzy_should("NOM", "Le Gall"),
        fuzzy_should("NOM", "DUPONT"),
        json!({"function_score": {"query": fuzzy_should("NOM", "Martin")}}),
        name_query("Jean", "Dupont"),
    ];
    let walked = [
        json!([{"DATE_NAISSANCE_NORM": "asc"}]),
        json!([{"DATE_NAISSANCE_NORM": "desc"}]),
        json!([{"DATE_DECES_NORM": {"order": "desc"}}]),
        json!([{"SEXE": "asc"}]),
    ];
    let declined = [
        json!([{"DATE_DECES_NORM": "desc"}, {"_score": "desc"}]),
        json!([{"NOM.raw": "asc"}]),
        json!([{"AGE_DECES": "asc"}]),
    ];
    let windows = [(0, 10), (7, 20), (0, 1000), (0, 0), (2000, 10)];
    // Review: updates (the old internal id deleted, the new one with
    // another date or without the field).
    let updates = vec![
        (
            "d00004".to_owned(),
            json!({"UID": "u4", "NOM": "DUPONT", "PRENOMS": "Jean",
                   "DATE_NAISSANCE_NORM": "18990101", "DATE_DECES_NORM": "19700101",
                   "SEXE": "M"}),
        ),
        (
            "d00010".to_owned(),
            json!({"UID": "u10", "NOM": "DUPONT", "PRENOMS": "Jean"}),
        ),
    ];
    for layout in LAYOUTS {
        let state = build(layout, &docs, &updates).await;
        let indices = vec![INDEX.to_owned()];
        for query in &queries {
            for (sort, served) in walked
                .iter()
                .map(|sort| (sort, true))
                .chain(declined.iter().map(|sort| (sort, false)))
            {
                for (from, size) in windows {
                    for min_score in [None, Some(0.0), Some(4.0)] {
                        let mut body = json!({
                            "query": query, "sort": sort, "from": from, "size": size,
                            "track_total_hits": true,
                        });
                        if let Some(min) = min_score {
                            body["min_score"] = json!(min);
                        }
                        let request = parse_search_request(&body.to_string()).expect("valid");
                        set_ordered_sort_disabled_for_test(true);
                        let reference = serialized(run_search(&state, &indices, &request));
                        set_ordered_sort_disabled_for_test(false);
                        take_ordered_sort_served_for_test();
                        let fast = serialized(run_search(&state, &indices, &request));
                        assert_eq!(fast, reference, "{layout:?}: {body}");
                        assert_eq!(
                            take_ordered_sort_served_for_test() > 0,
                            served,
                            "{layout:?}: {body}"
                        );
                    }
                }
            }
        }
    }
}

/// Sort lot 1 review B3: an explicit `null` sorts as a missing value, last
/// in both directions (Elasticsearch semantics): the same hits, in the same
/// order, with the same total, as when the field is absent from the
/// document. Past the posting budget, the walk gives way to the `_source`
/// key path, which answers the same.
#[tokio::test]
async fn ordered_term_sort_puts_nulls_with_missing_values_and_honours_its_budget() {
    let docs = corpus(300);
    let with_null = vec![(
        "n1".to_owned(),
        json!({"UID": "n1", "NOM": "DUPONT", "PRENOMS": "Jean",
               "DATE_NAISSANCE_NORM": null}),
    )];
    let without = vec![(
        "n1".to_owned(),
        json!({"UID": "n1", "NOM": "DUPONT", "PRENOMS": "Jean"}),
    )];
    let indices = vec![INDEX.to_owned()];
    let ids_and_total = |response: String| {
        let value: Value = serde_json::from_str(&response).expect("json");
        let ids: Vec<Value> = value["hits"]["hits"]
            .as_array()
            .expect("hits")
            .iter()
            .map(|hit| hit["_id"].clone())
            .collect();
        (ids, value["hits"]["total"].clone())
    };
    for layout in LAYOUTS {
        let null_state = build(layout, &docs, &with_null).await;
        let absent_state = build(layout, &docs, &without).await;
        for order in ["asc", "desc"] {
            let body = json!({"query": fuzzy_should("NOM", "DUPONT"),
                              "sort": [{"DATE_NAISSANCE_NORM": order}],
                              "size": 1000, "track_total_hits": true, "_source": ["UID"]});
            let request = parse_search_request(&body.to_string()).expect("valid");
            take_ordered_sort_served_for_test();
            let walked_null = serialized(run_search(&null_state, &indices, &request));
            assert_eq!(take_ordered_sort_served_for_test(), 1, "{layout:?} {order}");
            // Re-review B3: the `_source` key path and the general path
            // answer the same (a `null` is a missing value everywhere).
            set_ordered_sort_disabled_for_test(true);
            let key_path = serialized(run_search(&null_state, &indices, &request));
            set_field_sort_topk_disabled_for_test(true);
            let general = serialized(run_search(&null_state, &indices, &request));
            set_field_sort_topk_disabled_for_test(false);
            set_ordered_sort_disabled_for_test(false);
            assert_eq!(walked_null, key_path, "{layout:?} {order}");
            assert_eq!(walked_null, general, "{layout:?} {order}");
            let nulled = ids_and_total(walked_null);
            let absent = ids_and_total(serialized(run_search(&absent_state, &indices, &request)));
            assert_eq!(nulled, absent, "{layout:?} {order}");
            assert_eq!(
                nulled.0.last(),
                Some(&json!("n1")),
                "{layout:?} {order}: the null document sorts last"
            );

            set_ordered_sort_max_postings_for_test(Some(1));
            take_ordered_sort_served_for_test();
            let reference = serialized(run_search(&absent_state, &indices, &request));
            let budgeted = take_ordered_sort_served_for_test();
            set_ordered_sort_max_postings_for_test(None);
            let walked = serialized(run_search(&absent_state, &indices, &request));
            assert_eq!(budgeted, 0, "{layout:?} {order}: the budget must decline");
            assert_eq!(walked, reference, "{layout:?} {order}");
            take_ordered_sort_served_for_test();
        }
    }
}

/// A non-integer sort field whose values are not all scalars of one kind (an
/// array, or strings mixed with numbers) has no total order under
/// `compare_values`: the field-sort top-K declines it and the general path
/// answers. Mapped integer fields coerce and reduce every value to a scalar
/// integer (or missing), so they keep a total order and stay on the top-K path.
#[tokio::test]
async fn field_sorted_topk_declines_keys_without_a_total_order() {
    let docs = corpus(200);
    let cases = [
        (
            "SEXE",
            [(
                "multi".to_owned(),
                json!({"UID": "m1", "NOM": "DUPONT", "SEXE": ["M", "F"]}),
            )],
            0,
        ),
        (
            "SEXE",
            [(
                "mixed".to_owned(),
                json!({"UID": "m2", "NOM": "DUPONT", "SEXE": 1}),
            )],
            0,
        ),
        (
            "AGE_DECES",
            [(
                "multi".to_owned(),
                json!({"UID": "m3", "NOM": "DUPONT", "AGE_DECES": [41, 39]}),
            )],
            1,
        ),
        (
            "AGE_DECES",
            [(
                "mixed".to_owned(),
                json!({"UID": "m4", "NOM": "DUPONT", "AGE_DECES": "40"}),
            )],
            1,
        ),
    ];
    for (field, extra, expected_served) in cases {
        let state = build(Layout::SingleRamWithDeletes, &docs, &extra).await;
        let indices = vec![INDEX.to_owned()];
        let body = json!({"query": fuzzy_should("NOM", "DUPONT"),
                          "sort": [{field: "asc"}], "size": 5});
        let request = parse_search_request(&body.to_string()).expect("valid");
        set_field_sort_topk_disabled_for_test(true);
        let reference = serialized(run_search(&state, &indices, &request));
        set_field_sort_topk_disabled_for_test(false);
        take_field_sort_topk_served_for_test();
        let fast = serialized(run_search(&state, &indices, &request));
        assert_eq!(fast, reference, "{body}");
        assert_eq!(
            take_field_sort_topk_served_for_test(),
            expected_served,
            "{extra:?}"
        );
    }
}

/// MVP M1 (review F3): a conjunction of two terms above the roaring
/// threshold (df > 4096: `SEXE` and `SOURCE` over 10 000 documents) answers
/// the same on the RAM layout, which keeps the side tables and takes the
/// bitmap fast path, and on the disk layout, which builds none: hits,
/// scores and totals, for the fused (`bool.must`) and recall-only
/// (`bool.filter`) shapes.
#[tokio::test]
async fn frequent_term_conjunction_answers_alike_with_and_without_roaring_tables() {
    let docs = corpus(10_000);
    let ram = build(Layout::SingleRamWithDeletes, &docs, &[]).await;
    let disk = build(Layout::DiskBackedWithDeletes, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    let bodies = [
        json!({"query": {"bool": {"must": [{"match": {"SEXE": "M"}},
                                           {"match": {"SOURCE": "2020-M01"}}]}},
               "size": 25, "track_total_hits": true}),
        json!({"query": {"bool": {"filter": [{"term": {"SEXE": "F"}},
                                             {"term": {"SOURCE": "2020-m02"}}]}},
               "size": 25, "track_total_hits": true}),
    ];
    for body in bodies {
        let request = parse_search_request(&body.to_string()).expect("valid");
        let from_ram = serialized(run_search(&ram, &indices, &request));
        let from_disk = serialized(run_search(&disk, &indices, &request));
        assert_eq!(from_ram, from_disk, "{body}");
        assert!(from_ram.contains("\"total\""), "{from_ram}");
    }
}

/// Brute-force reference: every bounded sort path disabled, the general
/// path (hydrate every match, stable-sort) answers.
fn general_serialized(
    state: &AppState,
    indices: &[String],
    request: &super::SearchRequest,
) -> String {
    set_keyword_sort_topk_disabled_for_test(true);
    set_field_sort_topk_disabled_for_test(true);
    set_ordered_sort_disabled_for_test(true);
    set_sorted_match_all_top_disabled_for_test(true);
    let reference = serialized(run_search(state, indices, request));
    set_keyword_sort_topk_disabled_for_test(false);
    set_field_sort_topk_disabled_for_test(false);
    set_ordered_sort_disabled_for_test(false);
    set_sorted_match_all_top_disabled_for_test(false);
    reference
}

/// Bounded keyword field sort vs the brute-force general path: several
/// keys, both directions, missing values, ties on equal names, a
/// `_score` clause, `from` beyond the hits, `size: 0`, `min_score`,
/// deletes, on every layout — including the s1/s2/s3 shapes and the
/// empty-conjunction shape that OOMed the matchID replay.
#[tokio::test]
async fn keyword_field_sort_topk_equals_the_general_path() {
    let docs = corpus(700);
    let sort_name = json!([{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]);
    let queries = [
        // s2 shape: one broad clause under a bool.
        json!({"bool": {"must": [{"match": {"SEXE": "F"}}]}}),
        // s3 shape: a conjunction with an empty result.
        json!({"bool": {"must": [{"match": {"SEXE": "F"}},
                                  {"match": {"DATE_NAISSANCE.raw": "18000101"}}]}}),
        // sexsortname shape: the broad clause alone, root match.
        json!({"match": {"SEXE": "M"}}),
        // s1 shapes: match_all, and no query at all.
        json!({"match_all": {}}),
        fuzzy_should("NOM", "DUPONT"),
        // The run-D shape: broad musts + every-should-required names.
        json!({"bool": {
            "must": [{"match": {"SEXE": "M"}},
                     {"match": {"DATE_NAISSANCE.raw": "19500101"}}],
            "should": [{"match": {"PRENOM": "Jean"}}, {"match": {"NOM": "Dupont"}}],
            "minimum_should_match": 2}}),
    ];
    let sorts = [
        sort_name.clone(),
        json!([{"NOM.raw": "desc"}]),
        json!([{"PRENOM.raw": "asc"}, {"NOM.raw": "desc"}]),
        json!([{"NOM.raw": "asc"}, {"_score": "desc"}]),
        json!([{"SEXE": "asc"}, {"NOM.raw": "asc"}]),
    ];
    let windows = [(0, 10), (7, 20), (0, 0), (2000, 10)];
    for (layout, chunk) in LAYOUTS
        .into_iter()
        .flat_map(|layout| [(layout, Some(7)), (layout, None)])
    {
        set_field_sort_key_chunk_for_test(chunk);
        let state = build(layout, &docs, &[]).await;
        let indices = vec![INDEX.to_owned()];
        for query in &queries {
            for sort in &sorts {
                for (from, size) in windows {
                    for min_score in [None, Some(0.0)] {
                        let mut body = json!({
                            "query": query, "sort": sort, "from": from, "size": size,
                            "track_total_hits": true,
                        });
                        if let Some(min) = min_score {
                            body["min_score"] = json!(min);
                        }
                        if *sort == sort_name && query == &json!({"match_all": {}}) {
                            body.as_object_mut().expect("object").remove("query");
                        }
                        let request = parse_search_request(&body.to_string()).expect("valid");
                        let reference = general_serialized(&state, &indices, &request);
                        let fast = serialized(run_search(&state, &indices, &request));
                        assert_eq!(fast, reference, "{layout:?}: {body}");
                    }
                }
            }
        }
    }
    set_field_sort_key_chunk_for_test(None);
}

/// The mandatory root-cause shape: an empty conjunction sorted by name
/// answers at once and builds NO per-document sort structure — proven
/// by forcing every stored-column read to fail: the empty answer must
/// still succeed, with zero column reads.
#[tokio::test]
async fn keyword_sort_empty_conjunction_reads_no_column() {
    let docs = corpus(300);
    for layout in [Layout::SingleRamWithDeletes, Layout::DiskBackedWithDeletes] {
        let state = build(layout, &docs, &[]).await;
        let indices = vec![INDEX.to_owned()];
        for body in [
            // s3.json: 0 hits.
            json!({"track_total_hits": true, "size": 10, "from": 0,
                   "query": {"bool": {"must": [{"match": {"SEXE": "F"}},
                                                {"match": {"DATE_NAISSANCE.raw": "18000101"}}]}},
                   "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]}),
            // s2 shape filtered away entirely by min_score.
            json!({"track_total_hits": true, "size": 10, "from": 0, "min_score": 999.0,
                   "query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
                   "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]}),
        ] {
            let request = parse_search_request(&body.to_string()).expect("valid");
            set_subfield_read_fail_for_test(true);
            take_subfield_reads_for_test();
            take_keyword_sort_topk_served_for_test();
            let response = run_search_checked(&state, &indices, &request)
                .expect("an empty result needs no column read");
            set_subfield_read_fail_for_test(false);
            assert_eq!(take_subfield_reads_for_test(), 0, "{layout:?}: {body}");
            assert_eq!(
                take_keyword_sort_topk_served_for_test(),
                1,
                "{layout:?}: {body}"
            );
            let value = serde_json::to_value(&response).expect("json");
            assert_eq!(value["hits"]["hits"], json!([]), "{layout:?}: {body}");
            assert_eq!(
                value["hits"]["total"],
                json!({"value": 0, "relation": "eq"})
            );
            assert_eq!(value["hits"]["max_score"], Value::Null);
        }
    }
}

/// A stored column that cannot be read back answers the ES-shaped 500
/// (`search_phase_execution_exception`, status 500), never a partial
/// 200 — through `run_search_checked` and through the HTTP handler.
#[tokio::test]
async fn keyword_sort_unreadable_column_answers_es_500() {
    let docs = corpus(120);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    let body = json!({"track_total_hits": true, "size": 10, "from": 0,
                      "query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
                      "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]});
    let request = parse_search_request(&body.to_string()).expect("valid");
    set_subfield_read_fail_for_test(true);
    let error = run_search_checked(&state, &indices, &request)
        .expect_err("an unreadable column must fail the search");
    assert_eq!(error.status, 500);
    let value = serde_json::to_value(&error).expect("json");
    assert_eq!(value["error"]["type"], "search_phase_execution_exception");
    assert_eq!(value["error"]["reason"], "all shards failed");
    assert_eq!(value["error"]["failed_shards"][0]["index"], INDEX);
    assert!(
        value["error"]["caused_by"]["reason"]
            .as_str()
            .is_some_and(|reason| reason.contains("NOM.raw")),
        "{value}"
    );
    // Render the HTTP response on the thread with the armed fault.
    let response = super::search_with_test_instrumentation(&state, INDEX, &body.to_string());
    assert_eq!(
        response.status(),
        axum::http::StatusCode::INTERNAL_SERVER_ERROR
    );
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let http_value: Value = serde_json::from_slice(&bytes).expect("json");
    assert_eq!(http_value["status"], 500);
    assert_eq!(
        http_value["error"]["type"],
        "search_phase_execution_exception"
    );
    assert!(http_value.get("hits").is_none(), "{http_value}");
    set_subfield_read_fail_for_test(false);
    // The same request succeeds once the column reads again.
    assert!(run_search_checked(&state, &indices, &request).is_ok());
}

/// Multi-valued keyword field, ES rule: ascending sorts by the minimum
/// value, descending by the maximum; missing (absent or explicit
/// `null`) sorts last in both orders; the reported `sort` value is the
/// same min/max. (The general path compares arrays as equal, so this
/// asserts the ES expectation directly, computed by hand here.)
#[tokio::test]
async fn keyword_sort_multi_valued_uses_min_asc_max_desc() {
    let docs = vec![
        (
            "m0".to_owned(),
            json!({"NOM": "DUPONT", "SEXE": ["M", "F"]}),
        ),
        ("m1".to_owned(), json!({"NOM": "DUPONT", "SEXE": ["M"]})),
        (
            "m2".to_owned(),
            json!({"NOM": "DUPONT", "SEXE": ["Z", "A"]}),
        ),
        ("m3".to_owned(), json!({"NOM": "DUPONT"})),
        (
            "m4".to_owned(),
            json!({"NOM": "DUPONT", "SEXE": ["M", "M"]}),
        ),
        ("m5".to_owned(), json!({"NOM": "DUPONT", "SEXE": null})),
    ];
    let state = build(Layout::SingleRamWithDeletes, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    // The match_all term walk would place a multi-valued document in
    // several term groups; the bounded path must serve this instead.
    set_sorted_match_all_top_disabled_for_test(true);
    let cases = [
        ("asc", vec!["m2", "m0", "m1", "m4", "m3", "m5"]),
        ("desc", vec!["m2", "m0", "m1", "m4", "m3", "m5"]),
    ];
    for (order, expected) in cases {
        let body = json!({"query": {"match_all": {}}, "sort": [{"SEXE": order}],
                          "size": 10, "track_total_hits": true});
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_keyword_sort_topk_served_for_test();
        let value = serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
        assert_eq!(take_keyword_sort_topk_served_for_test(), 1, "{body}");
        let ids: Vec<&str> = value["hits"]["hits"]
            .as_array()
            .expect("hits")
            .iter()
            .map(|hit| hit["_id"].as_str().expect("id"))
            .collect();
        assert_eq!(ids, expected, "{body}");
        let sort_of = |id: &str| {
            value["hits"]["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .find(|hit| hit["_id"] == id)
                .expect("hit")["sort"][0]
                .clone()
        };
        if order == "asc" {
            assert_eq!(sort_of("m0"), json!("F"));
            assert_eq!(sort_of("m2"), json!("A"));
        } else {
            assert_eq!(sort_of("m0"), json!("M"));
            assert_eq!(sort_of("m2"), json!("Z"));
        }
        assert_eq!(sort_of("m3"), Value::Null);
        assert_eq!(sort_of("m5"), Value::Null);
        assert_eq!(
            value["hits"]["total"],
            json!({"value": 6, "relation": "eq"})
        );
    }
    set_sorted_match_all_top_disabled_for_test(false);
}

/// The three synthetic shapes of the brief (sd/s1.json, s2.json,
/// s3.json) on a small index: the bounded path serves each, s3 reads
/// no column at all. Timings are printed for the report (run with
/// `--nocapture`); correctness is asserted.
#[tokio::test]
async fn keyword_sort_s1_s2_s3_shapes() {
    let docs = corpus(3000);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    set_sorted_match_all_top_disabled_for_test(true);
    for (name, body) in [
        (
            "s1",
            json!({"track_total_hits": true, "size": 10, "from": 0,
                      "query": {"match_all": {}},
                      "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]}),
        ),
        (
            "s2",
            json!({"track_total_hits": true, "size": 10, "from": 0, "min_score": 0,
                      "query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
                      "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]}),
        ),
        (
            "s3",
            json!({"track_total_hits": true, "size": 10, "from": 0,
                      "query": {"bool": {"must": [{"match": {"SEXE": "F"}},
                                                    {"match": {"DATE_NAISSANCE.raw": "18000101"}}]}},
                      "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]}),
        ),
    ] {
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_keyword_sort_topk_served_for_test();
        take_subfield_reads_for_test();
        let started = std::time::Instant::now();
        let response = run_search(&state, &indices, &request);
        let elapsed = started.elapsed();
        let served = take_keyword_sort_topk_served_for_test();
        let reads = take_subfield_reads_for_test();
        println!("keyword-sort {name}: {elapsed:?} served={served} column_reads={reads}");
        assert_eq!(served, 1, "{body}");
        assert_eq!(response.hits.hits.len(), if name == "s3" { 0 } else { 10 });
        if name == "s3" {
            assert_eq!(
                reads, 0,
                "s3 must not build any per-document sort structure"
            );
            assert_eq!(response.hits.total.map(|total| total.value), Some(0));
        }
        // The bounded answer is the brute-force answer.
        assert_eq!(
            serialized(run_search(&state, &indices, &request)),
            general_serialized(&state, &indices, &request),
            "{body}"
        );
    }
    set_sorted_match_all_top_disabled_for_test(false);
}

/// Regression (measured at 28.9 M documents, main vs the first
/// keyword-sort round): a request without a keyword sort clause must
/// take exactly main's path. The bounded keyword path must not
/// intercept a `_score` sort (birth4 / bfl shapes: a prefix under
/// `function_score` under `bool`, sorted by `_score`) nor a date sort
/// (b4sortbirth shape: the same query sorted by
/// `DATE_NAISSANCE_NORM`), which main's prefix-aware score and
/// field-sort paths serve. Path counters prove which path answered.
#[tokio::test]
async fn keyword_sort_path_declines_score_and_date_sorts() {
    let docs = corpus(300);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    let prefix_query = json!({"bool": {"must": [{"function_score": {"query":
        {"bool": {"must": [{"prefix": {"DATE_NAISSANCE": "1950"}}]}}}}]}});
    // `_score` sorts: the keyword path serves none of them; the first
    // two (birth4 / bfl-like) are served by main's exact-bool top-K.
    for (body, exact_bool) in [
        (
            json!({"query": prefix_query, "sort": [{"_score": "desc"}],
                   "size": 20, "min_score": 0, "track_total_hits": true}),
            true,
        ),
        (
            json!({"query": {"bool": {"must": [{"function_score": {"query": {"bool": {"must": [
                {"prefix": {"DATE_NAISSANCE": "1950"}}, {"match": {"NOM": "DUPONT"}}]}}}}]}},
                   "sort": [{"_score": "desc"}],
                   "size": 20, "min_score": 0, "track_total_hits": true}),
            true,
        ),
        // A pure ascending `_score` sort has no keyword clause either.
        (
            json!({"query": {"prefix": {"DATE_NAISSANCE": "1950"}},
                   "sort": [{"_score": "asc"}], "size": 20, "track_total_hits": true}),
            false,
        ),
    ] {
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_keyword_sort_topk_served_for_test();
        take_exact_bool_topk_served_for_test();
        let fast = serialized(run_search(&state, &indices, &request));
        assert_eq!(
            take_keyword_sort_topk_served_for_test(),
            0,
            "the keyword path intercepted a non-keyword sort: {body}"
        );
        if exact_bool {
            assert_eq!(take_exact_bool_topk_served_for_test(), 1, "{body}");
        }
        assert_eq!(
            fast,
            general_serialized(&state, &indices, &request),
            "{body}"
        );
    }
    // Date sorts keep main's field-sort path (including the production
    // mixed shape `[date asc, NOM.raw asc]`).
    for sort in [
        json!([{"DATE_NAISSANCE_NORM": "asc"}]),
        json!([{"DATE_NAISSANCE_NORM": "asc"}, {"NOM.raw": "asc"}]),
    ] {
        let body = json!({"query": prefix_query, "sort": sort,
                         "size": 20, "track_total_hits": true});
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_keyword_sort_topk_served_for_test();
        take_field_sort_topk_served_for_test();
        let fast = serialized(run_search(&state, &indices, &request));
        assert_eq!(take_keyword_sort_topk_served_for_test(), 0, "{body}");
        assert_eq!(take_field_sort_topk_served_for_test(), 1, "{body}");
        assert_eq!(
            fast,
            general_serialized(&state, &indices, &request),
            "{body}"
        );
    }
}

/// P1 (review): a chunked sort must materialise each touched segment
/// column at most once per request, not once per chunk. With a 7-doc
/// chunk over many candidates, the mixed keyword sort reads its one
/// column exactly once, and the field-sort path reads its column once
/// for ranking plus once for the window's sort values.
#[tokio::test]
async fn chunked_field_sorts_read_each_column_once_per_request() {
    let docs = corpus(300);
    let indices = vec![INDEX.to_owned()];
    set_field_sort_key_chunk_for_test(Some(7));
    for layout in [Layout::SingleRamWithDeletes, Layout::DiskBackedWithDeletes] {
        let state = build(layout, &docs, &[]).await;
        // Mixed keyword sort: stored column `NOM.raw` + `_source` clause
        // `SEXE`, over far more candidates than one chunk.
        let body = json!({"query": {"match": {"SEXE": "F"}},
                         "sort": [{"NOM.raw": "asc"}, {"SEXE": "asc"}],
                         "size": 10, "track_total_hits": true});
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_keyword_sort_topk_served_for_test();
        take_subfield_reads_for_test();
        let fast = serialized(run_search(&state, &indices, &request));
        assert_eq!(take_keyword_sort_topk_served_for_test(), 1, "{layout:?}");
        assert_eq!(
            take_subfield_reads_for_test(),
            1,
            "{layout:?}: one column, materialised once per request"
        );
        assert_eq!(
            fast,
            general_serialized(&state, &indices, &request),
            "{layout:?}"
        );

        // Field-sort path: the date clause declines the keyword path.
        let body = json!({"query": fuzzy_should("NOM", "DUPONT"),
                         "sort": [{"NOM.raw": "asc"}, {"DATE_NAISSANCE_NORM": "asc"}],
                         "size": 10, "track_total_hits": true});
        let request = parse_search_request(&body.to_string()).expect("valid");
        take_field_sort_topk_served_for_test();
        take_subfield_reads_for_test();
        let fast = serialized(run_search(&state, &indices, &request));
        assert_eq!(take_field_sort_topk_served_for_test(), 1, "{layout:?}");
        assert_eq!(
            take_subfield_reads_for_test(),
            2,
            "{layout:?}: ranking snapshot + window values, never per chunk"
        );
        assert_eq!(
            fast,
            general_serialized(&state, &indices, &request),
            "{layout:?}"
        );
    }
    set_field_sort_key_chunk_for_test(None);
}

/// P2: `size: 0` on the keyword path extracts no key, reads no column
/// and hydrates no `_source` for keys — proven by forcing every column
/// read to fail while the answer (all matches as `total`) succeeds.
#[tokio::test]
async fn keyword_sort_size_zero_reads_no_column() {
    let docs = corpus(300);
    let state = build(Layout::DiskBackedWithDeletes, &docs, &[]).await;
    let indices = vec![INDEX.to_owned()];
    for body in [
        // Streaming shape (every clause a stored column).
        json!({"query": {"match": {"SEXE": "F"}},
               "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}],
               "size": 0, "track_total_hits": true}),
        // Mixed shape (stored column + `_source` clause, `min_score`).
        json!({"query": {"match": {"SEXE": "F"}},
               "sort": [{"NOM.raw": "asc"}, {"SEXE": "asc"}],
               "size": 0, "min_score": 0, "track_total_hits": true}),
    ] {
        let request = parse_search_request(&body.to_string()).expect("valid");
        set_subfield_read_fail_for_test(true);
        take_subfield_reads_for_test();
        take_keyword_sort_topk_served_for_test();
        let response =
            run_search_checked(&state, &indices, &request).expect("size 0 needs no column read");
        set_subfield_read_fail_for_test(false);
        assert_eq!(take_subfield_reads_for_test(), 0, "{body}");
        assert_eq!(take_keyword_sort_topk_served_for_test(), 1, "{body}");
        let fast = serialized(response);
        assert_eq!(
            fast,
            general_serialized(&state, &indices, &request),
            "{body}"
        );
    }
}

/// Documents whose composite keys cycle in descending order, so a
/// bounded page must evict admitted keys and refuse reappearing ones:
/// the exact-count guarantee of the bounded selection.
fn descending_docs() -> Vec<(String, Value)> {
    const NAMES: &[&str] = &[
        "ZUBER", "WAGNER", "VOGEL", "ULRICH", "STEINER", "SCHMIDT", "ROTH", "REUTER", "QUAST",
        "PFEIFFER", "OSWALD", "NAUMANN",
    ];
    (0..300)
        .map(|n| {
            let sexe = ["M", "F", "X"][n % 3];
            let departement = ["75", "42", "01", "69"][(n / 5) % 4];
            let mut source = json!({
                "UID": format!("e{n:04}"),
                "SEXE": sexe,
                "DEPARTEMENT_DECES": departement,
            });
            if n % 17 == 0 {
                source.as_object_mut().expect("object").remove("SEXE");
            }
            if n % 19 != 0 {
                source["NOM"] = json!(NAMES[n % NAMES.len()]);
            }
            if n % 23 == 0 {
                source
                    .as_object_mut()
                    .expect("object")
                    .remove("DEPARTEMENT_DECES");
            }
            (format!("e{n:04}"), source)
        })
        .collect()
}

fn terms_sources(list: &[(&str, &str)]) -> Value {
    Value::Array(
        list.iter()
            .map(|(name, field)| json!({*name: {"terms": {"field": field}}}))
            .collect(),
    )
}

fn composite_page_body(sources: &Value, size: u64, after: Option<&Value>) -> Value {
    let mut composite = json!({"size": size, "sources": sources});
    if let Some(after) = after {
        composite["after"] = after.clone();
    }
    json!({
        "query": {"match_all": {}},
        "size": 0,
        "track_total_hits": true,
        "aggs": {"bucketResults": {"composite": composite}},
    })
}

/// Both paths on `body`; asserts they serve and agree byte for byte and
/// returns the parsed fast response.
fn agree_parsed(state: &AppState, body: &Value) -> Value {
    let (reference, fast, served) = both_paths(state, body);
    assert_eq!(fast, reference, "{body}");
    assert!(served, "doc values did not serve {body}");
    serde_json::from_str(&fast).expect("json")
}

fn composite_buckets_of(parsed: &Value) -> Vec<Value> {
    parsed["aggregations"]["bucketResults"]["buckets"]
        .as_array()
        .expect("buckets array")
        .clone()
}

/// Lexicographic comparison of two composite key objects over string or
/// numeric components (the brute-force oracle for `after` filtering).
fn key_cmp(key: &Value, after: &Value, names: &[&str]) -> std::cmp::Ordering {
    for name in names {
        let ordering = match (&key[*name], &after[*name]) {
            (Value::String(left), Value::String(right)) => left.cmp(right),
            (Value::Number(left), Value::Number(right)) => left
                .as_i64()
                .zip(right.as_i64())
                .map_or(std::cmp::Ordering::Equal, |(l, r)| l.cmp(&r)),
            _ => std::cmp::Ordering::Equal,
        };
        if ordering != std::cmp::Ordering::Equal {
            return ordering;
        }
    }
    std::cmp::Ordering::Equal
}

/// One bounded page must equal the brute-force slice of the full
/// enumeration (size larger than the bucket count) strictly after
/// `after`, with `after_key` on the last returned bucket only.
fn assert_page(
    state: &AppState,
    sources: &Value,
    names: &[&str],
    full: &[Value],
    size: u64,
    after: Option<&Value>,
) {
    let body = composite_page_body(sources, size, after);
    let parsed = agree_parsed(state, &body);
    let expected: Vec<Value> = match after {
        None => full.to_vec(),
        Some(after) => full
            .iter()
            .filter(|bucket| key_cmp(&bucket["key"], after, names) == std::cmp::Ordering::Greater)
            .cloned()
            .collect(),
    };
    let expected: Vec<Value> = expected.into_iter().take(size as usize).collect();
    assert_eq!(composite_buckets_of(&parsed), expected, "{body}");
    match expected.last() {
        Some(bucket) => assert_eq!(
            parsed["aggregations"]["bucketResults"]["after_key"], bucket["key"],
            "{body}"
        ),
        None => assert!(
            parsed["aggregations"]["bucketResults"]
                .get("after_key")
                .is_none(),
            "{body}"
        ),
    }
}

/// Paging a bounded composite (sizes 1, 2, 7 and more than the bucket
/// count) through every `after` position — start, middle, last key,
/// beyond the last key, an absent cursor component — reproduces the
/// full enumeration exactly (buckets, order, counts, `after_key`), on
/// RAM-with-deletes and disk multi-segment layouts, over documents
/// with missing source values and descending key cycles.
#[tokio::test]
async fn composite_bounded_pages_match_full_enumeration() {
    let mut docs = corpus(700);
    docs.extend(descending_docs());
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for (names, fields) in [
            (
                &["sex", "lastName"][..],
                &[("sex", "SEXE"), ("lastName", "NOM.raw")][..],
            ),
            (
                &["sex", "lastName", "deathDepartment"][..],
                &[
                    ("sex", "SEXE"),
                    ("lastName", "NOM.raw"),
                    ("deathDepartment", "DEPARTEMENT_DECES"),
                ][..],
            ),
        ] {
            let sources = terms_sources(fields);
            let full = composite_buckets_of(&agree_parsed(
                &state,
                &composite_page_body(&sources, 10_000, None),
            ));
            assert!(full.len() > 20, "{layout:?} {names:?}: {:?}", full.len());
            // A page of size 0 is empty, without `after_key`, on both paths.
            assert_page(&state, &sources, names, &full, 0, None);
            // Page through at small sizes: concatenation is the full list.
            for page_size in [1u64, 2, 7] {
                let mut after: Option<Value> = None;
                let mut seen: Vec<Value> = Vec::new();
                let mut terminated = false;
                for _ in 0..(full.len() + 2) {
                    let parsed = agree_parsed(
                        &state,
                        &composite_page_body(&sources, page_size, after.as_ref()),
                    );
                    let buckets = composite_buckets_of(&parsed);
                    if buckets.is_empty() {
                        assert!(
                            parsed["aggregations"]["bucketResults"]
                                .get("after_key")
                                .is_none(),
                            "{layout:?} {names:?} page {page_size}"
                        );
                        terminated = true;
                        break;
                    }
                    seen.extend(buckets);
                    after = Some(parsed["aggregations"]["bucketResults"]["after_key"].clone());
                }
                assert!(
                    terminated,
                    "{layout:?} {names:?} page {page_size} never ended"
                );
                assert_eq!(seen, full, "{layout:?} {names:?} page {page_size}");
            }
            // `after` at the start, middle, last key and beyond it;
            // size 1, a middle size, and larger than the bucket count.
            let last = full.last().expect("full list")["key"].clone();
            let mut beyond = last.clone();
            let last_name = names[names.len() - 1];
            beyond[last_name] = json!(format!(
                "{}~",
                beyond[last_name].as_str().expect("key text")
            ));
            for after in [
                Some(full[0]["key"].clone()),
                Some(full[full.len() / 2]["key"].clone()),
                Some(last.clone()),
                Some(beyond),
                // Absent cursor components (values no document carries):
                // between the sexes, and before every last name.
                Some(json!({"sex": "F0", "lastName": "dupont0", "deathDepartment": "00"})),
            ] {
                for size in [1u64, 3, 10_000] {
                    assert_page(&state, &sources, names, &full, size, after.as_ref());
                }
            }
            // A cursor missing a source name: the paths must agree
            // (the missing component compares as JSON null, which the
            // brute-force string oracle does not model).
            let body = composite_page_body(&sources, 3, Some(&json!({"sex": "F"})));
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?} {names:?}: {body}");
            assert!(served, "{layout:?} {names:?}: {body}");
        }
    }
}

/// A single `date_histogram` composite source (numeric epoch-millis
/// keys): bounded pages against the full enumeration, `after` as a
/// middle/last/beyond numeric cursor, and an unparsable string cursor
/// (both paths agree; the page is empty).
#[tokio::test]
async fn composite_bounded_date_source_pages_match_full_enumeration() {
    let docs = corpus(700);
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        let sources = json!([{"deathDate": {"date_histogram": {
            "field": "DATE_DECES_NORM", "calendar_interval": "month",
        }}}]);
        let names = &["deathDate"][..];
        let full = composite_buckets_of(&agree_parsed(
            &state,
            &composite_page_body(&sources, 10_000, None),
        ));
        assert!(full.len() > 12, "{layout:?}: {:?}", full.len());
        for after in [
            Some(full[full.len() / 2]["key"].clone()),
            Some(full.last().expect("full list")["key"].clone()),
        ] {
            for size in [1u64, 3, 10_000] {
                assert_page(&state, &sources, names, &full, size, after.as_ref());
            }
        }
        let last_millis = full.last().expect("full list")["key"]["deathDate"]
            .as_i64()
            .expect("millis");
        assert_page(
            &state,
            &sources,
            names,
            &full,
            5,
            Some(&json!({"deathDate": last_millis + 40 * 86_400_000})),
        );
        // Paging through at size 3 reproduces the full list.
        let mut after: Option<Value> = None;
        let mut seen: Vec<Value> = Vec::new();
        for _ in 0..(full.len() + 2) {
            let parsed = agree_parsed(&state, &composite_page_body(&sources, 3, after.as_ref()));
            let buckets = composite_buckets_of(&parsed);
            if buckets.is_empty() {
                break;
            }
            seen.extend(buckets);
            after = Some(parsed["aggregations"]["bucketResults"]["after_key"].clone());
        }
        assert_eq!(seen, full, "{layout:?}");
        let body = composite_page_body(&sources, 3, Some(&json!({"deathDate": "19621301"})));
        let parsed = agree_parsed(&state, &body);
        assert!(composite_buckets_of(&parsed).is_empty(), "{layout:?}");
    }
}

/// Aggregations with `size > 0` on a whole-index match (constant score,
/// default `_score` sort): the doc-values path serves hits + aggs and
/// matches the general path byte for byte — windows, `_source` filter,
/// totals, `max_score`, `min_score` above the constant, `from` past
/// the end. A field sort keeps the general path.
#[tokio::test]
async fn aggregations_with_hits_on_whole_index_match_agree() {
    let mut docs = corpus(400);
    docs.extend(descending_docs());
    let aggs = json!({
        "sex": {"terms": {"field": "SEXE", "size": 10}},
        "bucketResults": {"composite": {"size": 3, "sources": [
            {"sex": {"terms": {"field": "SEXE"}}},
            {"lastName": {"terms": {"field": "NOM.raw"}}},
        ]}},
    });
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        let served_bodies = [
            json!({"query": {"match_all": {}}, "sort": [{"_score": "desc"}],
                   "size": 20, "from": 0, "track_total_hits": true,
                   "_source": ["UID", "NOM"], "aggs": aggs}),
            json!({"query": {"match_all": {}}, "sort": [{"_score": "desc"}],
                   "size": 7, "from": 5, "track_total_hits": true,
                   "_source": ["UID", "NOM"], "aggs": aggs}),
            json!({"size": 3, "track_total_hits": true, "aggs": aggs}),
            json!({"query": {"match_all": {}}, "sort": [{"_score": "desc"}],
                   "size": 20, "min_score": 2.0, "track_total_hits": true,
                   "_source": ["UID", "NOM"], "aggs": aggs}),
            json!({"query": {"match_all": {}}, "sort": [{"_score": "desc"}],
                   "size": 20, "from": 900, "track_total_hits": true,
                   "_source": ["UID", "NOM"], "aggs": aggs}),
            json!({"query": {"match_all": {}}, "sort": [{"_score": "desc"}],
                   "size": 3, "track_total_hits": true, "_source": false, "aggs": aggs}),
        ];
        for body in &served_bodies {
            let (reference, fast, served) = both_paths(&state, body);
            assert_eq!(fast, reference, "{layout:?}: {body}");
            assert!(served, "{layout:?}: doc values did not serve {body}");
        }
        // The empty-function_score whole-index shape (deces-backend
        // `/agg` with criteria) with hits: byte-identical either way.
        let body = json!({"query": no_criteria(), "sort": [{"_score": "desc"}],
                         "size": 5, "track_total_hits": true,
                         "_source": ["UID", "NOM"], "aggs": aggs});
        let (reference, fast, _served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: {body}");
        // A field sort with aggregations keeps the general path.
        let body = json!({"query": {"match_all": {}}, "sort": [{"NOM.raw": "asc"}],
                         "size": 20, "track_total_hits": true, "aggs": aggs});
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: {body}");
        assert!(!served, "{layout:?}: doc values served {body}");
    }
}

/// The `(_score of every hit, max_score)` of a serialized response, in the
/// `f32` Surch scores with (the response carries that value).
fn hit_scores(response: &str) -> (Vec<f32>, Option<f32>) {
    let parsed: Value = serde_json::from_str(response).expect("response json");
    let scores = parsed["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_score"].as_f64().expect("hit `_score`") as f32)
        .collect();
    (
        scores,
        parsed["hits"]["max_score"]
            .as_f64()
            .map(|score| score as f32),
    )
}

/// PR #33 and its review (P1-5, P1-6, P1-7): every shape the review listed
/// keeps main's decision, path and bytes EXACTLY. The whole-index shortcut
/// never claims them (`take_whole_index_shortcut_served_for_test` stays 0)
/// and the doc-values path serves them only when main's own
/// `constant_score` already did — the `function_score.min_score` envelope,
/// whose constant score main has always priced. The four others keep the
/// general path (doc values declines, no hydration is skipped) and answer
/// the same bytes as before.
#[tokio::test]
async fn review_shapes_keep_main_decision_and_bytes() {
    let mut docs = corpus(400);
    docs.extend(descending_docs());
    let aggs = json!({
        "sex": {"terms": {"field": "SEXE", "size": 10}},
        "lastName": {"terms": {"field": "NOM.raw", "size": 5}},
        "sexCount": {"cardinality": {"field": "SEXE"}},
    });
    // (name, query, main served it from doc values?)
    let shapes: [(&str, Value, bool); 5] = [
        (
            "P1-5: function_score without functions, match_all, min_score 1.5",
            json!({"function_score": {"query": {"match_all": {}}, "min_score": 1.5}}),
            true,
        ),
        (
            "P1-6: bool.filter of a bool.must[match_all] with an optional should",
            json!({"bool": {"filter": [
                {"bool": {"must": [{"match_all": {}}],
                          "should": [{"term": {"SEXE": "M"}}]}}]}}),
            false,
        ),
        (
            "P1-7: bool.must[match_all] with minimum_should_match 1",
            json!({"bool": {"must": [{"match_all": {}}], "minimum_should_match": 1}}),
            false,
        ),
        (
            "bool.filter[match_all]",
            json!({"bool": {"filter": [{"match_all": {}}]}}),
            false,
        ),
        (
            "two must match_all clauses",
            json!({"bool": {"must": [{"match_all": {}}, {"match_all": {}}]}}),
            false,
        ),
    ];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for (name, query, main_serves) in &shapes {
            let body = json!({"query": query, "sort": [{"_score": "desc"}], "size": 20,
                              "track_total_hits": true, "aggs": aggs});
            take_whole_index_shortcut_served_for_test();
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?} {name}: {body}");
            assert_eq!(
                served, *main_serves,
                "{layout:?} {name}: not main's path: {body}"
            );
            assert_eq!(
                take_whole_index_shortcut_served_for_test(),
                0,
                "{layout:?} {name}: the PR #33 shortcut claimed a review shape: {body}"
            );
        }
        // The review's P1-7 shape without aggregations: main's constant top-K
        // serves it without hydrating (the shortcut is not involved either).
        let body = json!({"query": {"bool": {"must": [{"match_all": {}}],
                                             "minimum_should_match": 1}},
                          "sort": [{"_score": "desc"}], "size": 20, "track_total_hits": true});
        take_whole_index_shortcut_served_for_test();
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: msm without aggs: {body}");
        assert!(!served, "{layout:?}: doc values served a hit-only request");
        assert_eq!(
            take_whole_index_shortcut_served_for_test(),
            0,
            "{layout:?}: the shortcut claimed a request without aggregations"
        );
    }
}

/// PR #33 (additive): the shapes the doc-values path may now serve with hits
/// are exactly the deces-backend `/agg` envelope
/// `bool.must[function_score.query.bool.must[]]` and its shorter forms. Each
/// is served from doc values with `_score`, `max_score`, hit order, total
/// and buckets byte-identical to the general path, for every window, page,
/// `_source` filter and unboosted wrapper. The `function_score`-over-
/// `match_all` form is one main prices itself: it is served here on main's
/// price, and the shortcut counter stays 0 for it.
#[tokio::test]
async fn whole_index_envelopes_serve_hits_from_doc_values() {
    let mut docs = corpus(400);
    docs.extend(descending_docs());
    let aggs = json!({
        "sex": {"terms": {"field": "SEXE", "size": 10}},
        "lastName": {"terms": {"field": "NOM.raw", "size": 5}},
        "sexCount": {"cardinality": {"field": "SEXE"}},
        "bucketResults": {"composite": {"size": 3, "sources": [
            {"sex": {"terms": {"field": "SEXE"}}},
            {"lastName": {"terms": {"field": "NOM.raw"}}},
        ]}},
    });
    // (name, query, the shortcut serves it — main prices no constant score)
    let queries = [
        // The deces-backend `/agg` envelope: a root `bool` is a scoring
        // query, so main prices no constant score and the branch serves it.
        (
            "deces envelope",
            json!({"bool": {"must": [no_criteria()]}}),
            true,
        ),
        // An empty `bool` folds to a `match_all` at parse time, so a
        // `function_score` chain around it is one main prices itself: the
        // request stays served from doc values, on main's price.
        (
            "function_score over bool.must[]",
            json!({"function_score": {"query": {"bool": {"must": []}}}}),
            false,
        ),
        (
            "function_score over match_all",
            json!({"function_score": {"query": {"match_all": {}}}}),
            false,
        ),
        (
            "bool.must[match_all]",
            json!({"bool": {"must": [{"match_all": {}}]}}),
            true,
        ),
    ];
    // (name, request fields, the shortcut must serve it)
    let windows = [
        ("no sort", json!({"size": 20}), true),
        (
            "score sort",
            json!({"sort": [{"_score": "desc"}], "size": 20}),
            true,
        ),
        (
            "page",
            json!({"sort": [{"_score": "desc"}], "size": 7, "from": 5}),
            true,
        ),
        (
            "past the end",
            json!({"sort": [{"_score": "desc"}], "size": 20, "from": 900}),
            true,
        ),
        (
            "no source",
            json!({"sort": [{"_score": "desc"}], "size": 3, "_source": false}),
            true,
        ),
        // `size: 0` is main's aggregation path (the shortcut needs hits).
        (
            "no hits",
            json!({"sort": [{"_score": "desc"}], "size": 0}),
            false,
        ),
    ];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for (name, query, shortcut) in &queries {
            for (window, extra, serves_hits) in &windows {
                let mut body = extra.clone();
                body["query"] = query.clone();
                body["track_total_hits"] = json!(true);
                body["aggs"] = aggs.clone();
                let case = format!("{layout:?} {name} / {window}");
                take_whole_index_shortcut_served_for_test();
                let (reference, fast, served) = both_paths(&state, &body);
                assert_eq!(fast, reference, "{case}: {body}");
                assert!(served, "{case}: doc values did not serve {body}");
                assert_eq!(
                    take_whole_index_shortcut_served_for_test(),
                    u64::from(*shortcut && *serves_hits),
                    "{case}: shortcut counter: {body}"
                );
                let (scores, max_score) = hit_scores(&fast);
                assert!(
                    scores.iter().all(|score| *score == 1.0),
                    "{case}: `_score` is the wrapper's constant: {fast}"
                );
                if *window == "no hits" {
                    // ES's `EmptyTopDocsCollectorContext`: `max_score` is null.
                    assert_eq!(max_score, None, "{case}: {fast}");
                } else {
                    assert_eq!(max_score, Some(1.0), "{case}: {fast}");
                }
            }
        }
    }
}

/// PR #33 review (P1-1): the shortcut's price is the general scorer's, bit
/// for bit, for boosts that are not exactly representable in binary (0.1,
/// 0.7, 0.8, 0.9, 1.3) nested up to four wrappers deep. Lucene's rewrite
/// folds adjacent boosts bottom-up (`BoostQuery.rewrite`:
/// `new BoostQuery(in.query, boost * in.boost)`), and `f32` multiplication
/// is not associative: `bool{boost:0.7}.must[bool{boost:0.8}.must
/// [match_all{boost:0.9}]]` scores `0.7 * (0.8 * 0.9) =
/// 0.5039999485015869`, where a top-down product gives `(0.7 * 0.8) * 0.9 =
/// 0.5040000081062317`. Every case is also compared byte for byte with the
/// general path, which is the reference the price must match. The one case
/// main prices itself (`function_score` chains over `match_all`) keeps
/// main's price: it is only compared, never claimed by the shortcut.
#[tokio::test]
async fn whole_index_envelopes_fold_boosts_like_the_general_scorer() {
    let mut docs = corpus(400);
    docs.extend(descending_docs());
    let aggs = json!({
        "sex": {"terms": {"field": "SEXE", "size": 10}},
        "sexCount": {"cardinality": {"field": "SEXE"}},
    });
    // The review's counter-example, with the literal the review measured.
    let review_shape = json!({"bool": {"boost": 0.7, "must": [
        {"bool": {"boost": 0.8, "must": [{"match_all": {"boost": 0.9}}]}}]}});
    assert_ne!(
        f64::from(0.9_f32 * (0.8_f32 * 0.7_f32)),
        0.503_999_948_501_586_9,
        "the review's counter-example must tell the two orders apart"
    );
    // (name, query, the score the general scorer gives every document, the
    // shortcut serves it)
    let cases: [(&str, Value, f64, bool); 5] = [
        (
            "review counter-example",
            review_shape,
            0.503_999_948_501_586_9,
            true,
        ),
        (
            "deces envelope, three boosts",
            json!({"bool": {"boost": 1.3, "must": [
                {"function_score": {"boost": 0.7,
                                    "query": {"bool": {"must": [{"match_all": {"boost": 0.9}}]}}}}]}}),
            // `function_score` passes its boost down to the sub-weight, which
            // is the `bool`'s single `match_all` clause folded with it.
            f64::from(0.9_f32 * (1.3_f32 * 0.7_f32)),
            true,
        ),
        (
            "bool.must[match_all], two boosts",
            json!({"bool": {"boost": 0.1, "must": [{"match_all": {"boost": 1.3}}]}}),
            f64::from(0.1_f32 * 1.3_f32),
            true,
        ),
        // Main prices this wrapper itself (`constant_match_all_score_f32`),
        // and its top-down product is the folded value here — the request
        // stays on main's price, the shortcut does not claim it.
        (
            "function_score over match_all, three boosts",
            json!({"function_score": {"boost": 0.1,
                                      "query": {"function_score": {"boost": 0.1,
                                                                "query": {"match_all": {"boost": 1.3}}}}}}),
            f64::from(1.3_f32 * (0.1_f32 * 0.1_f32)),
            false,
        ),
        (
            "deces envelope, four boosts",
            json!({"bool": {"boost": 0.1, "must": [
                {"function_score": {"boost": 1.3, "query": {"bool": {"boost": 0.7,
                    "must": [{"match_all": {"boost": 0.8}}]}}}}]}}),
            // The innermost `bool` folds its own boost into the `match_all`
            // one first: `(0.7 * 0.8)`, then the two outer boosts.
            f64::from((0.7_f32 * 0.8_f32) * (0.1_f32 * 1.3_f32)),
            true,
        ),
    ];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for (name, query, expected, shortcut) in &cases {
            for extra in [
                json!({"sort": [{"_score": "desc"}], "size": 20}),
                json!({"sort": [{"_score": "desc"}], "size": 3, "from": 5}),
            ] {
                let mut body = extra.clone();
                body["query"] = query.clone();
                body["track_total_hits"] = json!(true);
                body["aggs"] = aggs.clone();
                let case = format!("{layout:?} {name}: {body}");
                take_whole_index_shortcut_served_for_test();
                let (reference, fast, served) = both_paths(&state, &body);
                assert_eq!(fast, reference, "{case}");
                assert!(served, "{case}: doc values did not serve the request");
                assert_eq!(
                    take_whole_index_shortcut_served_for_test(),
                    u64::from(*shortcut),
                    "{case}: the shortcut counter"
                );
                let (scores, max_score) = hit_scores(&fast);
                assert!(
                    scores.iter().all(|score| *score == *expected as f32),
                    "{case}: `_score` must be the general scorer's `{expected}`: {fast}"
                );
                assert_eq!(max_score, Some(*expected as f32), "{case}: {fast}");
            }
        }
    }
}

/// The raw JSON `(_score of every hit, max_score)` of a serialized
/// response, kept as values: `-0.0` and the `null` a `NaN` serialises to
/// are main's own bytes.
fn raw_hit_scores(response: &str) -> (Vec<Value>, Value) {
    let parsed: Value = serde_json::from_str(response).expect("response json");
    let scores = parsed["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_score"].clone())
        .collect();
    (scores, parsed["hits"]["max_score"].clone())
}

/// PR #33 review round 4 (P1): where main prices the whole-index score
/// itself, main keeps that price — the shortcut is only consulted when main
/// priced nothing (`constant_score.is_none()`). Two counter-examples:
/// `function_score{boost: -0.0}` around a `match_all` scores `-0.0` on main
/// (`clause_boost(-0.0) * 1.0`, sign kept), and two nested
/// `function_score{boost: 1e20}` around `match_all{boost: 0}` fold to `NaN`
/// (`1e20 * 1e20` is `inf` in `f32`, then `0 * inf`). Lucene's rewrite turns
/// that zero boost into `ConstantZero`, whose score is `+0.0`: folded, it
/// would replace main's `-0.0` and `NaN` with `0.0`. Both requests keep
/// main's price and main's bytes with the shortcut counter at 0, while the
/// deces-backend envelope main does not price (`function_score` over
/// `bool.must[]`, a root `bool` being a scoring query) is still served by
/// the new branch.
#[tokio::test]
async fn main_prices_the_whole_index_envelope_before_the_shortcut() {
    let mut docs = corpus(400);
    docs.extend(descending_docs());
    let aggs = json!({
        "sex": {"terms": {"field": "SEXE", "size": 10}},
        "sexCount": {"cardinality": {"field": "SEXE"}},
    });
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        // Counter-example 1: `-0.0` keeps its sign through main's top-down
        // product, and is serialised `-0.0`.
        let body = json!({
            "query": {"function_score": {"boost": -0.0_f64, "query": {"match_all": {}}}},
            "sort": [{"_score": "desc"}], "size": 20, "track_total_hits": true,
            "aggs": aggs.clone(),
        });
        take_whole_index_shortcut_served_for_test();
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: -0.0 boost: {body}");
        assert!(
            served,
            "{layout:?}: doc values did not serve the -0.0 request: {body}"
        );
        assert_eq!(
            take_whole_index_shortcut_served_for_test(),
            0,
            "{layout:?}: the shortcut replaced main's -0.0 price: {body}"
        );
        let (scores, max_score) = raw_hit_scores(&fast);
        assert!(!scores.is_empty(), "{layout:?}: no hits: {fast}");
        assert!(
            scores.iter().all(|score| score
                .as_f64()
                .is_some_and(|score| score == 0.0 && score.is_sign_negative())),
            "{layout:?}: main's `_score` is `-0.0`: {fast}"
        );
        assert!(
            max_score
                .as_f64()
                .is_some_and(|score| score == 0.0 && score.is_sign_negative()),
            "{layout:?}: main's `max_score` is `-0.0`: {fast}"
        );
        // Counter-example 2: `0 * inf` is `NaN` on main, serialised `null`
        // for `_score` and `max_score` alike.
        let body = json!({
            "query": {"function_score": {"boost": 1e20_f64, "query": {"function_score": {
                "boost": 1e20_f64, "query": {"match_all": {"boost": 0}}}}}},
            "sort": [{"_score": "desc"}], "size": 20, "track_total_hits": true,
            "aggs": aggs.clone(),
        });
        take_whole_index_shortcut_served_for_test();
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: NaN fold: {body}");
        assert!(
            served,
            "{layout:?}: doc values did not serve the NaN request: {body}"
        );
        assert_eq!(
            take_whole_index_shortcut_served_for_test(),
            0,
            "{layout:?}: the shortcut replaced main's NaN price: {body}"
        );
        let (scores, max_score) = raw_hit_scores(&fast);
        assert!(!scores.is_empty(), "{layout:?}: no hits: {fast}");
        assert!(
            scores.iter().all(Value::is_null),
            "{layout:?}: main's `_score` is a `NaN`, serialised `null`: {fast}"
        );
        assert!(
            max_score.is_null(),
            "{layout:?}: main's `max_score` is a `NaN`, serialised `null`: {fast}"
        );
        // The deces-backend `/agg` shape main does not price — a root `bool`
        // is a scoring query — is still the new branch's: `_score` 1.0,
        // `max_score` 1.0, main's bytes.
        let body = json!({"query": {"bool": {"must": [no_criteria()]}},
                          "sort": [{"_score": "desc"}],
                          "size": 20, "track_total_hits": true, "aggs": aggs.clone()});
        take_whole_index_shortcut_served_for_test();
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: deces envelope: {body}");
        assert!(
            served,
            "{layout:?}: doc values did not serve the deces envelope: {body}"
        );
        assert_eq!(
            take_whole_index_shortcut_served_for_test(),
            1,
            "{layout:?}: the shortcut did not serve the deces envelope: {body}"
        );
        let (scores, max_score) = raw_hit_scores(&fast);
        assert!(
            scores.iter().all(|score| score.as_f64() == Some(1.0)),
            "{layout:?}: the envelope's `_score` is 1.0: {fast}"
        );
        assert_eq!(
            max_score.as_f64(),
            Some(1.0),
            "{layout:?}: the envelope's `max_score` is 1.0: {fast}"
        );
    }
}

/// PR #33: everything outside the accepted envelope keeps main's path and
/// bytes. An `_score` ascending sort, a field sort or a highlight all send
/// the request to the general path exactly as on main — the shortcut never
/// claims them. A REQUEST-LEVEL `min_score` no longer declines the shortcut
/// (round 5): it filters the one whole-index constant, keeping every live
/// document or none, so it is checked right below instead.
#[tokio::test]
async fn whole_index_envelopes_keep_the_general_path_for_every_other_request() {
    let mut docs = corpus(400);
    docs.extend(descending_docs());
    let aggs = json!({
        "sex": {"terms": {"field": "SEXE", "size": 10}},
        "sexCount": {"cardinality": {"field": "SEXE"}},
    });
    let bodies = [
        json!({"sort": [{"_score": "asc"}], "size": 20}),
        json!({"sort": [{"NOM.raw": "asc"}], "size": 20}),
        json!({"sort": [{"_score": "desc"}], "size": 20, "highlight": {
            "fields": {"NOM": {}}}}),
        // `min_score` under a sort the shortcut declines keeps the general
        // path as it did before round 5.
        json!({"min_score": 0, "sort": [{"_score": "asc"}], "size": 20}),
        json!({"min_score": 2.0, "sort": [{"NOM.raw": "asc"}], "size": 20}),
    ];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for extra in &bodies {
            let mut body = extra.clone();
            // A root `bool` is a query main does not price a constant score
            // for (`is_scoring_query`), so the doc-values path declines it and
            // the general path answers.
            body["query"] = json!({"bool": {"must": [{"match_all": {}}]}});
            body["track_total_hits"] = json!(true);
            body["aggs"] = aggs.clone();
            take_whole_index_shortcut_served_for_test();
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?}: {body}");
            assert!(
                !served,
                "{layout:?}: doc values served {body} where main declines"
            );
            assert_eq!(
                take_whole_index_shortcut_served_for_test(),
                0,
                "{layout:?}: the shortcut claimed {body}"
            );
        }
        // Round 5: a request-level `min_score` filters the whole-index
        // constant exactly as the general path's `retain` does — 0 and 0.5
        // keep every live document, 2.0 is above the 1.0 constant and keeps
        // none — and the shortcut still serves the request (counter 1).
        for (min_score, keeps) in [(0.0, true), (0.5, true), (2.0, false)] {
            let body = json!({
                "query": {"bool": {"must": [{"match_all": {}}]}},
                "min_score": min_score, "sort": [{"_score": "desc"}],
                "size": 20, "track_total_hits": true, "aggs": aggs,
            });
            take_whole_index_shortcut_served_for_test();
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?}: min_score {min_score}: {body}");
            assert!(served, "{layout:?}: min_score {min_score}: {body}");
            assert_eq!(
                take_whole_index_shortcut_served_for_test(),
                1,
                "{layout:?}: the shortcut declined min_score {min_score}: {body}"
            );
            let parsed: Value = serde_json::from_str(&fast).expect("json");
            let total = parsed["hits"]["total"]["value"]
                .as_u64()
                .expect("hits total");
            assert_eq!(
                total > 0,
                keeps,
                "{layout:?}: min_score {min_score}: {fast}"
            );
        }
        // A bare `match_all` is a shape main already prices, so main serves
        // it and the new branch stays out of it.
        let body = json!({"query": {"match_all": {}}, "sort": [{"_score": "desc"}],
                          "size": 20, "track_total_hits": true, "aggs": aggs});
        take_whole_index_shortcut_served_for_test();
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: match_all: {body}");
        assert!(served, "{layout:?}: main serves match_all: {body}");
        assert_eq!(
            take_whole_index_shortcut_served_for_test(),
            0,
            "{layout:?}: the shortcut claimed match_all: {body}"
        );
        // Main prices the `function_score` envelope itself, so a request-level
        // `min_score` still gets the doc-values path there — the shortcut
        // declines it (P1-5) and changes nothing about that decision.
        let body = json!({"query": no_criteria(), "min_score": 2.0,
                          "sort": [{"_score": "desc"}], "size": 20,
                          "track_total_hits": true, "aggs": aggs});
        take_whole_index_shortcut_served_for_test();
        let (reference, fast, served) = both_paths(&state, &body);
        assert_eq!(fast, reference, "{layout:?}: min_score envelope: {body}");
        assert!(
            served,
            "{layout:?}: main serves the envelope under min_score: {body}"
        );
        assert_eq!(
            take_whole_index_shortcut_served_for_test(),
            0,
            "{layout:?}: the shortcut claimed {body}"
        );
        // Queries outside the structural gate: a scoring function reads
        // `_source`, a FILTER clause scores `0` and can narrow the match set,
        // a `should` clause makes the match set vary.
        for query in [
            json!({"function_score": {"query": {"match_all": {}},
                                      "functions": [{"weight": 2}]}}),
            json!({"bool": {"must": [{"match_all": {}}],
                            "must_not": [{"term": {"SEXE": "M"}}]}}),
            json!({"bool": {"should": [{"match_all": {}}],
                            "minimum_should_match": 1}}),
            json!({"function_score": {"query": {"bool": {"must": [{"match_all": {}}]}},
                                      "min_score": 1.5}}),
        ] {
            let body = json!({"query": query, "sort": [{"_score": "desc"}], "size": 20,
                              "track_total_hits": true, "aggs": aggs});
            take_whole_index_shortcut_served_for_test();
            let (reference, fast, served) = both_paths(&state, &body);
            assert_eq!(fast, reference, "{layout:?}: not priced: {body}");
            assert!(!served, "{layout:?}: doc values served {body}");
            assert_eq!(
                take_whole_index_shortcut_served_for_test(),
                0,
                "{layout:?}: the shortcut claimed {body}"
            );
        }
    }
}

/// PR #33: the branch is taken without any test override — a production
/// request whose aggregated fields all have write-time sub-field columns
/// (the small-set gate main applies to postings-based fields does not
/// decline it) is served from doc values, with only the hit window hydrated,
/// and answers what the general path answers. A `function_score` around a
/// `match_all` is one main prices itself: it stays served from doc values,
/// on main's price, so the shortcut counter is 0 for it.
#[tokio::test]
async fn whole_index_envelopes_serve_without_the_test_override() {
    let mut docs = corpus(400);
    docs.extend(descending_docs());
    let aggs = json!({"lastName": {"terms": {"field": "NOM.raw", "size": 5}}});
    // (body, the shortcut serves it — main prices no constant score)
    let bodies = [
        // An empty `bool` folds to a `match_all`, so main prices these two.
        (json!({"query": no_criteria(), "size": 20}), false),
        (
            json!({"query": {"bool": {"must": [{"match_all": {}}]}}, "size": 3, "from": 2}),
            true,
        ),
        (
            json!({"query": {"function_score": {"query": {"match_all": {}}}}, "size": 5}),
            false,
        ),
    ];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for (body, shortcut_serves) in &bodies {
            let mut body = body.clone();
            body["track_total_hits"] = json!(true);
            body["aggs"] = aggs.clone();
            let request = parse_search_request(&body.to_string()).expect("valid request");
            let indices = vec![INDEX.to_owned()];
            set_doc_values_aggs_override_for_test(Some(false));
            let reference = serialized(run_search(&state, &indices, &request));
            take_doc_values_aggs_served_for_test();
            set_doc_values_aggs_override_for_test(None);
            take_whole_index_shortcut_served_for_test();
            let fast = serialized(run_search(&state, &indices, &request));
            let served = take_doc_values_aggs_served_for_test();
            let shortcut = take_whole_index_shortcut_served_for_test();
            assert_eq!(fast, reference, "{layout:?}: {body}");
            assert_eq!(served, 1, "{layout:?}: doc values did not serve {body}");
            assert_eq!(
                shortcut,
                u64::from(*shortcut_serves),
                "{layout:?}: the shortcut counter: {body}"
            );
        }
    }
}

/// The exact deces-backend `buildRequest` body of PR #33 round 5 (field
/// names only): `min_score` (`0` in production, the literal the builder
/// sends), `track_total_hits`, 29 `_source` includes — `DATE_DECES_NORM`
/// twice, as the real builder emits it — the
/// `bool.must[function_score.query.bool.must[]]` envelope, `size` 20,
/// `from` 0 and the `SEXE` terms aggregation. The `sort` clause is absent
/// from the no-sort variant.
fn deces_backend_body(min_score: Value, sort: Option<Value>) -> Value {
    let mut body = json!({
        "min_score": min_score,
        "track_total_hits": true,
        "_source": [
            "CODE_INSEE_DECES", "CODE_INSEE_DECES_HISTORIQUE", "CODE_INSEE_NAISSANCE",
            "CODE_INSEE_NAISSANCE_HISTORIQUE", "CODE_POSTAL_NAISSANCE", "CODE_POSTAL_DECES",
            "COMMUNE_DECES", "COMMUNE_NAISSANCE", "DATE_DECES", "DATE_DECES_NORM",
            "DATE_NAISSANCE", "DATE_DECES_NORM", "AGE_DECES", "DEPARTEMENT_DECES",
            "DEPARTEMENT_NAISSANCE", "NOM", "PRENOM", "PRENOMS", "NUM_DECES", "PAYS_DECES",
            "PAYS_DECES_CODEISO3", "PAYS_NAISSANCE", "PAYS_NAISSANCE_CODEISO3",
            "GEOPOINT_NAISSANCE", "GEOPOINT_DECES", "SEXE", "UID", "SOURCE", "SOURCE_LINE",
        ],
        "aggs": {"sex": {"terms": {"field": "SEXE", "size": 10}}},
        "query": {"bool": {"must": [no_criteria()]}},
        "size": 20, "from": 0,
    });
    if let Some(sort) = sort {
        body["sort"] = sort;
    }
    body
}

/// PR #33 round 5: the real deces-backend `/agg` body still OOM-killed
/// 28.9 M documents on 2eb849d — `buildRequest` always sends a top-level
/// `"min_score": 0`, which the round-3 shortcut gate declined, so the
/// general path hydrated the whole index to compute a score it could have
/// known. On an index ABOVE `DOC_VALUES_MIN_MATCHED` (more than 2 048 live
/// documents: the `SEXE` aggregation reads a top-level field from its
/// postings, so that small-set gate is the one that applies), the exact
/// body, its no-sort variant and `min_score` 0, 0.5, 1.0 and 2.0 against
/// the constant 1.0 are served by the shortcut in PRODUCTION routing (no
/// test override): the first three keep every live document, 2.0 keeps
/// none, and hits, `_score`, `max_score`, total and buckets are
/// byte-identical to the general path.
#[tokio::test]
async fn deces_backend_body_with_min_score_is_served_above_the_threshold() {
    let docs = corpus(2_600);
    let indices = vec![INDEX.to_owned()];
    let score_sort = json!([{"_score": "desc"}]);
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        // Live documents the constant keeps, learned from `min_score: 0`
        // (every live document passes it, as on the general path).
        let mut live: Option<u64> = None;
        for (name, sort) in [("exact body", Some(score_sort.clone())), ("no sort", None)] {
            // (the `min_score` literal, whether the 1.0 constant clears it)
            for (min_score, keeps) in [
                (json!(0), true),
                (json!(0.5), true),
                (json!(1.0), true),
                (json!(2.0), false),
            ] {
                let case = format!("{layout:?} {name} min_score {min_score}");
                let body = deces_backend_body(min_score, sort.clone());
                let request = parse_search_request(&body.to_string()).expect("valid request");
                set_doc_values_aggs_override_for_test(Some(false));
                let reference = serialized(run_search(&state, &indices, &request));
                take_doc_values_aggs_served_for_test();
                set_doc_values_aggs_override_for_test(None);
                take_whole_index_shortcut_served_for_test();
                let fast = serialized(run_search(&state, &indices, &request));
                let served = take_doc_values_aggs_served_for_test();
                let shortcut = take_whole_index_shortcut_served_for_test();
                assert_eq!(fast, reference, "{case}: {body}");
                assert_eq!(served, 1, "{case}: doc values did not serve {body}");
                assert_eq!(shortcut, 1, "{case}: the shortcut declined {body}");
                let parsed: Value = serde_json::from_str(&fast).expect("json");
                let total = parsed["hits"]["total"]["value"]
                    .as_u64()
                    .expect("hits total");
                let hits = parsed["hits"]["hits"].as_array().expect("hits");
                let buckets = parsed["aggregations"]["sex"]["buckets"]
                    .as_array()
                    .expect("sex buckets")
                    .clone();
                if keeps {
                    // Every live document passes `c >= min_score`: the set is
                    // the whole index, which is what makes the shortcut's
                    // one-constant price exact.
                    assert!(
                        total > 2_048,
                        "{case}: {total} live documents is not above the threshold"
                    );
                    assert_eq!(
                        *live.get_or_insert(total),
                        total,
                        "{case}: the constant must keep every live document: {fast}"
                    );
                    assert_eq!(hits.len(), 20, "{case}: the hit window: {fast}");
                    assert!(!buckets.is_empty(), "{case}: no bucket: {fast}");
                    assert_eq!(
                        parsed["hits"]["max_score"],
                        json!(1.0),
                        "{case}: max_score is the constant: {fast}"
                    );
                    for hit in hits {
                        assert_eq!(
                            hit["_score"],
                            json!(1.0),
                            "{case}: `_score` is the constant: {fast}"
                        );
                        // The `_source` include list keeps the listed keys
                        // only (the corpus carries `PRENOM_NOM`, absent from
                        // the list).
                        assert!(hit["_source"]["UID"].is_string(), "{case}: {fast}");
                        assert!(
                            hit["_source"].get("PRENOM_NOM").is_none(),
                            "{case}: the include list was not applied: {fast}"
                        );
                        if sort.is_none() {
                            assert!(hit.get("sort").is_none(), "{case}: {fast}");
                        }
                    }
                } else {
                    // 2.0 is above the constant: no live document passes, and
                    // the empty answer counts and aggregates as the general
                    // path does.
                    assert_eq!(total, 0, "{case}: {fast}");
                    assert!(hits.is_empty(), "{case}: {fast}");
                    assert!(buckets.is_empty(), "{case}: {fast}");
                    assert!(parsed["hits"]["max_score"].is_null(), "{case}: {fast}");
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// CPU Lot 0b: exact per-path, per-phase attribution.
//
// `surch_dbg_generic_recall_us` used to be fed only by
// [`super::run_topk_exact_bool`], which refuses every non-`_score` sort.
// A `.raw` keyword sort therefore ran its recall on the keyword-sort path
// while the only recall histogram in the process belonged to the score
// path. The counters below name the path that really answered and the
// reason each fast path refused.
// ---------------------------------------------------------------------------

/// The scrape of one fresh local recorder that observed `operation`.
pub(super) fn lot0b_scrape(operation: impl FnOnce()) -> String {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, operation);
    handle.render()
}

/// The value of the series whose full rendered key (name plus labels) is
/// `key`, e.g. `surch_search_path_total{path="general"}`.
pub(super) fn lot0b_series(scrape: &str, key: &str) -> Option<f64> {
    scrape.lines().find_map(|line| {
        let (series, value) = line.rsplit_once(' ')?;
        if series != key {
            return None;
        }
        value.parse::<f64>().ok()
    })
}

/// No attribution series may fall back to an unlabelled/unknown path: the
/// path that refused or ran a phase is always known.
fn lot0b_assert_no_unknown_path(scrape: &str) {
    assert!(
        !scrape.contains("path=\"unknown\""),
        "an attribution series lost its path label: {scrape}"
    );
}

/// RED (Lot 0b): a `.raw` keyword sort is served by the keyword-sort path
/// and its recall is attributed to THAT path, never to the score path.
#[tokio::test]
async fn lot0b_raw_keyword_sort_is_attributed_to_the_keyword_sort_path() {
    let docs = corpus(3000);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[])
        .await
        .for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    set_sorted_match_all_top_disabled_for_test(true);
    // The deces `rawsort` shape: a score query sorted by two `.raw`
    // keyword sub-fields. `run_topk_exact_bool` refuses it (non-score
    // sort), `run_topk_keyword_sort` serves it.
    let body = json!({"track_total_hits": true, "size": 10, "from": 0, "min_score": 0,
                      "query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
                      "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]});
    let request = parse_search_request(&body.to_string()).expect("valid");
    take_keyword_sort_topk_served_for_test();
    take_exact_bool_topk_served_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    set_sorted_match_all_top_disabled_for_test(false);

    assert_eq!(
        take_keyword_sort_topk_served_for_test(),
        1,
        "the keyword-sort path must serve this shape: {body}"
    );
    assert_eq!(take_exact_bool_topk_served_for_test(), 0, "{body}");

    // 1. The served path is named.
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_search_path_total{path=\"topk_keyword_sort\"}"
        ),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        lot0b_series(&scrape, "surch_search_path_total{path=\"general\"}"),
        None,
        "{scrape}"
    );
    // 2. The recall this request really ran belongs to the keyword-sort
    //    path, and the score path's recall series never appears.
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_dbg_generic_recall_us_count{path=\"topk_keyword_sort\"}"
        ),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_dbg_generic_recall_us_count{path=\"topk_exact_bool\"}"
        ),
        None,
        "{scrape}"
    );
    assert_eq!(
        lot0b_series(&scrape, "surch_search_path_total{path=\"topk_exact_bool\"}"),
        None,
        "{scrape}"
    );
    // 3. The score path's refusal carries its reason.
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_search_fallback_total{path=\"topk_exact_bool\",reason=\"non_score_sort\"}"
        ),
        Some(1.0),
        "{scrape}"
    );
    lot0b_assert_no_unknown_path(&scrape);
}

/// The score path keeps its own attribution when it really serves: the
/// exact-bool top-K records recall, the keyword-sort path records none.
#[tokio::test]
async fn lot0b_score_path_keeps_its_own_recall_attribution() {
    let docs = corpus(300);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[])
        .await
        .for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    let prefix_query = json!({"bool": {"must": [{"function_score": {"query":
        {"bool": {"must": [{"prefix": {"DATE_NAISSANCE": "1950"}}]}}}}]}});
    let body = json!({"query": prefix_query, "sort": [{"_score": "desc"}],
                      "size": 20, "min_score": 0, "track_total_hits": true});
    let request = parse_search_request(&body.to_string()).expect("valid");
    take_exact_bool_topk_served_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    assert_eq!(take_exact_bool_topk_served_for_test(), 1, "{body}");

    assert_eq!(
        lot0b_series(&scrape, "surch_search_path_total{path=\"topk_exact_bool\"}"),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_dbg_generic_recall_us_count{path=\"topk_exact_bool\"}"
        ),
        Some(1.0),
        "{scrape}"
    );
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_dbg_generic_recall_us_count{path=\"topk_keyword_sort\"}"
        ),
        None,
        "{scrape}"
    );
    lot0b_assert_no_unknown_path(&scrape);
}

/// A refused fast path records one reason per gate it trips, and the
/// general path is named when it answers.
#[tokio::test]
async fn lot0b_fallback_reasons_name_every_refusing_path() {
    let docs = corpus(300);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[])
        .await
        .for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    set_sorted_match_all_top_disabled_for_test(true);
    // `highlight` is refused by every top-K path: with a `.raw` sort the
    // score path trips `non_score_sort` first, the keyword and field-sort
    // paths trip `highlight`, and the general path answers.
    let body = json!({"track_total_hits": true, "size": 10,
                      "query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
                      "sort": [{"NOM.raw": "asc"}],
                      "highlight": {"fields": {"NOM": {}}}});
    let request = parse_search_request(&body.to_string()).expect("valid");
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    set_sorted_match_all_top_disabled_for_test(false);

    assert_eq!(
        lot0b_series(&scrape, "surch_search_path_total{path=\"general\"}"),
        Some(1.0),
        "{scrape}"
    );
    for (path, reason) in [
        ("topk_exact_bool", "non_score_sort"),
        ("topk_keyword_sort", "highlight"),
        ("topk_field_sort", "highlight"),
        ("topk_search", "non_score_sort"),
    ] {
        assert_eq!(
            lot0b_series(
                &scrape,
                &format!("surch_search_fallback_total{{path=\"{path}\",reason=\"{reason}\"}}")
            ),
            Some(1.0),
            "{path}/{reason} missing: {scrape}"
        );
    }
    lot0b_assert_no_unknown_path(&scrape);
}

/// Every phase the answering path runs is recorded under THAT path: the
/// field-sort top-K (ordered term walk) reports recall, sort keys, selection
/// and hydration as `path="topk_field_sort"`, and no other path's phase
/// series appears. CPU Lot 3b: this request reads no score (a field sort
/// without `_score`, `min_score` or `track_scores`), so the path prepares no
/// scorer and records no scoring phase at all.
#[tokio::test]
async fn lot0b_each_phase_is_attributed_to_the_path_that_ran_it() {
    let docs = corpus(400);
    let state = build(Layout::MultiSegment, &docs, &[])
        .await
        .for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    let body = json!({"query": {"prefix": {"DATE_NAISSANCE": "195"}}, "size": 10,
                      "sort": [{"DATE_NAISSANCE_NORM": {"order": "asc"}}],
                      "track_total_hits": true});
    let request = parse_search_request(&body.to_string()).expect("valid");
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
        lot0b_series(&scrape, "surch_search_path_total{path=\"topk_field_sort\"}"),
        Some(1.0),
        "{scrape}"
    );
    for series in [
        "surch_dbg_generic_recall_us",
        "surch_dbg_recall_candidates",
        "surch_dbg_sort_keys_us",
        "surch_dbg_selection_us",
        "surch_dbg_hydration_us",
    ] {
        assert_eq!(
            lot0b_series(
                &scrape,
                &format!("{series}_count{{path=\"topk_field_sort\"}}")
            ),
            Some(1.0),
            "{series} missing for the answering path: {scrape}"
        );
        for other in ["topk_exact_bool", "topk_keyword_sort", "general"] {
            assert_eq!(
                lot0b_series(&scrape, &format!("{series}_count{{path=\"{other}\"}}")),
                None,
                "{series} leaked to {other}: {scrape}"
            );
        }
    }
    // No score consumer in this request (CPU Lot 3b): the scoring phase is
    // absent on every path, not only unattributed.
    for path in [
        "topk_field_sort",
        "topk_exact_bool",
        "topk_keyword_sort",
        "general",
    ] {
        assert_eq!(
            lot0b_series(
                &scrape,
                &format!("surch_dbg_scoring_us_count{{path=\"{path}\"}}")
            ),
            None,
            "the scoring phase must be absent ({path}): {scrape}"
        );
    }
    // The peak temporary bytes of the attempt belong to the answering path.
    assert!(
        lot0b_series(
            &scrape,
            "surch_dbg_temp_bytes_sum{path=\"topk_field_sort\"}"
        )
        .is_some_and(|bytes| bytes >= 1.0),
        "peak temporary bytes missing for the answering path: {scrape}"
    );
    lot0b_assert_no_unknown_path(&scrape);
}

// ---------------------------------------------------------------------------
// CPU Lot 0b: the switch. Attribution is a benchmark instrument
// (`SURCH_PHASE_METRICS=1`), so the production path must not pay for it.
// ---------------------------------------------------------------------------

/// Switch OFF — the production default: no phase histogram, no refusal
/// counter, and `surch_search_path_total{path}` is the one attribution series
/// still emitted, next to the metrics main already recorded.
#[tokio::test]
async fn lot0b_switch_off_keeps_the_path_counter_and_emits_no_phase() {
    let docs = corpus(3000);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[])
        .await
        .for_phase_metrics(false);
    let indices = vec![INDEX.to_owned()];
    set_sorted_match_all_top_disabled_for_test(true);
    // The same `.raw` shape the attribution tests use: it trips refusals and
    // runs recall, scoring, sort keys, selection and hydration — every phase
    // the ON path would record.
    let body = json!({"track_total_hits": true, "size": 10, "from": 0, "min_score": 0,
                      "query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
                      "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]});
    let request = parse_search_request(&body.to_string()).expect("valid");
    take_keyword_sort_topk_served_for_test();
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    set_sorted_match_all_top_disabled_for_test(false);

    assert_eq!(
        take_keyword_sort_topk_served_for_test(),
        1,
        "the keyword-sort path must serve this shape: {body}"
    );
    // 1. The path counter survives the switch.
    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_search_path_total{path=\"topk_keyword_sort\"}"
        ),
        Some(1.0),
        "{scrape}"
    );
    // 2. No attribution series is emitted at all.
    for series in [
        "surch_search_fallback_total",
        "surch_dbg_generic_recall_us",
        "surch_dbg_recall_candidates",
        "surch_dbg_candidates_before",
        "surch_dbg_candidates_after",
        "surch_dbg_source_verify_us",
        "surch_dbg_source_verify_reads",
        "surch_dbg_scoring_us",
        "surch_dbg_sort_keys_us",
        "surch_dbg_selection_us",
        "surch_dbg_hydration_us",
        "surch_dbg_temp_bytes",
        "surch_dbg_postings_terms_visited",
        "surch_dbg_postings_terms_accepted",
        "surch_dbg_postings_visited",
        "surch_dbg_postings_decode_us",
        "surch_dbg_postings_validate_us",
        "surch_dbg_fuzzy_expansions",
        "surch_dbg_fuzzy_postings_union_us",
        "surch_dbg_fuzzy_dedup_us",
        "surch_dbg_fuzzy_tokens_union_us",
        "surch_dbg_fuzzy_tokens_intersect_us",
    ] {
        assert!(
            !scrape.contains(series),
            "{series} must not be emitted with the switch off: {scrape}"
        );
    }
    // 3. Main's metrics keep their names and their unconditional recording.
    for series in [
        "surch_score_ctx_load_us_sum",
        "surch_fuzzy_expand_us_sum",
        "surch_postings_decoded_sum",
        "surch_blocks_decoded_sum",
    ] {
        assert!(
            scrape.contains(series),
            "{series} is a pre-Lot 0b metric and must keep being recorded: {scrape}"
        );
    }
}

/// The same shape under the switch ON records what OFF does not: the OFF test
/// above would pass on an attribution that never worked, this one pins the
/// difference to the switch alone.
#[tokio::test]
async fn lot0b_switch_on_records_what_the_off_path_omits() {
    let docs = corpus(3000);
    let state = build(Layout::SingleRamWithDeletes, &docs, &[])
        .await
        .for_phase_metrics(true);
    let indices = vec![INDEX.to_owned()];
    set_sorted_match_all_top_disabled_for_test(true);
    let body = json!({"track_total_hits": true, "size": 10, "from": 0, "min_score": 0,
                      "query": {"bool": {"must": [{"match": {"SEXE": "F"}}]}},
                      "sort": [{"NOM.raw": "asc"}, {"PRENOM.raw": "asc"}]});
    let request = parse_search_request(&body.to_string()).expect("valid");
    let scrape = lot0b_scrape(|| {
        run_search(&state, &indices, &request);
    });
    set_sorted_match_all_top_disabled_for_test(false);

    assert_eq!(
        lot0b_series(
            &scrape,
            "surch_search_path_total{path=\"topk_keyword_sort\"}"
        ),
        Some(1.0),
        "{scrape}"
    );
    for series in ["surch_dbg_generic_recall_us", "surch_dbg_sort_keys_us"] {
        assert_eq!(
            lot0b_series(
                &scrape,
                &format!("{series}_count{{path=\"topk_keyword_sort\"}}")
            ),
            Some(1.0),
            "{series} must be recorded with the switch on: {scrape}"
        );
    }
    assert!(
        scrape.contains("surch_search_fallback_total"),
        "refusals must be counted with the switch on: {scrape}"
    );
    lot0b_assert_no_unknown_path(&scrape);
}

fn bulk_msm0_body(query: Value) -> Value {
    json!({
        "query": query, "sort": [{"_score": "desc"}], "size": 20, "_source": ["NOM"]
    })
}

/// Submit 50 identical searches so each item's result can be checked against
/// the same hand-computed oracle.
async fn bulk_msm0_batch(router: &axum::Router, query: Value) -> Vec<Value> {
    let body = bulk_msm0_body(query);
    let response = send(
        router,
        Method::POST,
        &format!("/{INDEX}/_msearch?max_concurrent_searches=2"),
        format!("{{}}\n{body}\n").repeat(50),
    )
    .await;
    let items = response["responses"]
        .as_array()
        .unwrap_or_else(|| panic!("invalid _msearch response: {response}"));
    assert_eq!(items.len(), 50);
    items
        .iter()
        .map(|item| {
            let hits = item["hits"]["hits"]
                .as_array()
                .unwrap_or_else(|| panic!("_msearch item did not return hits: {item}"));
            json!({
                "total": item["hits"]["total"],
                "hits": hits.iter().map(|hit| json!([
                    hit["_id"], hit["_score"], hit["_source"]
                ])).collect::<Vec<_>>()
            })
        })
        .collect()
}

/// The paths that serve 50 runs of the same search. They run on this thread
/// with a local recorder: the process-wide counters also move with the tests
/// that run at the same time.
fn bulk_msm0_paths(state: &AppState, query: Value) -> BTreeMap<String, u64> {
    let request = parse_search_request(&bulk_msm0_body(query).to_string()).expect("valid request");
    let indices = [INDEX.to_owned()];
    lot0b_scrape(|| {
        for _ in 0..50 {
            run_search(state, &indices, &request);
        }
    })
    .lines()
    .filter_map(|line| {
        let (path, count) = line
            .strip_prefix("surch_search_path_total{path=\"")?
            .split_once("\"} ")?;
        Some((path.to_owned(), count.parse().expect("path counter")))
    })
    .collect()
}

fn bulk_msm0_matches(item: &Value, expected: &[(&str, &str, f64)], ordered: bool) -> bool {
    let hits = item["hits"].as_array().expect("observed hits");
    if item["total"] != json!({"value": expected.len(), "relation": "eq"})
        || hits.len() != expected.len()
    {
        return false;
    }
    let mut hits: Vec<_> = hits.iter().collect();
    if !ordered {
        hits.sort_by_key(|hit| hit[0].as_str());
    }
    hits.iter().zip(expected).all(|(hit, (id, name, score))| {
        hit[0] == *id
            && (score.is_nan()
                || hit[1]
                    .as_f64()
                    .is_some_and(|actual| (actual - score).abs() < 1e-6))
            && hit[2] == json!({"NOM": name})
    })
}

fn bulk_msm0_log(label: &str, expected: &[(&str, &str, f64)], items: &[Value]) {
    let mut counts = BTreeMap::new();
    for item in items {
        *counts.entry(item.to_string()).or_insert(0) += 1;
    }
    println!(
        "bulk_msm0 {label} expected_total={} expected_hits={expected:?} observed_counts={counts:?}",
        expected.len()
    );
}

#[tokio::test]
async fn bulk_msm0_matchid_oracle_and_neighbors() {
    let docs = [
        ("a", "zalfune", "vespique"),
        ("b", "vorlume", "vespique"),
        ("c", "nerfale", "tulvane"),
    ]
    .map(|(id, name, given)| (id.to_owned(), json!({"NOM": name, "PRENOM": given})));
    let state = build(Layout::SingleRam, &docs, &[]).await;
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let name_match = json!({"match": {"NOM": "zalfune"}});
    // Lucene BM25 with three one-token documents and df=tf=1. At average
    // field length, the TF multiplier is 1/(1+k1). ES 8.6.1 scores with
    // `LegacyBM25Similarity` (LegacyBM25Similarity.java:66-67), whose boost
    // is (1+k1): both factors cancel and the idf remains.
    let bm25 = (1.0_f64 + 2.5 / 1.5).ln();
    let name_only = [("a", "zalfune", bm25)];
    // `match_all` matches the three documents. It adds 1 to each score as a
    // `must` clause and nothing as a `filter` clause.
    let required = json!({"match_all": {}});
    let mut green_failures = Vec::new();
    for (kind, base) in [("must", 1.0), ("filter", 0.0)] {
        for threshold in [Some(0), None, Some(1)] {
            let label = format!("neighbor {kind} threshold={threshold:?}");
            let mut query = json!({"bool": { (kind): [required], "should": [name_match] }});
            if let Some(threshold) = threshold {
                query["bool"]["minimum_should_match"] = json!(threshold);
            }
            let expected = [
                ("a", "zalfune", base + bm25),
                ("b", "vorlume", base),
                ("c", "nerfale", base),
            ];
            let expected = &expected[..if threshold == Some(1) { 1 } else { 3 }];
            let items = bulk_msm0_batch(&router, query).await;
            bulk_msm0_log(&label, expected, &items);
            if !items
                .iter()
                .all(|item| bulk_msm0_matches(item, expected, true))
            {
                green_failures.push(label);
            }
        }
    }
    let empty = json!({"bool": {"should": []}});
    // The empty-bool witness only requires all documents to match.
    let all = [
        ("a", "zalfune", f64::NAN),
        ("b", "vorlume", f64::NAN),
        ("c", "nerfale", f64::NAN),
    ];
    for (label, query, expected, ordered) in [
        (
            "neighbor implicit should",
            json!({"bool": {"should": [name_match]}}),
            &name_only[..],
            true,
        ),
        ("neighbor empty bool", empty.clone(), &all[..], false),
    ] {
        let items = bulk_msm0_batch(&router, query).await;
        bulk_msm0_log(label, expected, &items);
        if !items
            .iter()
            .all(|item| bulk_msm0_matches(item, expected, ordered))
        {
            green_failures.push(label.to_owned());
        }
    }
    println!("bulk_msm0 neighbor_failures={green_failures:?}");

    let mut red_failures = Vec::new();
    for (label, wrap) in [("GROUPE", 0), ("BLOC", 1), ("forme complète", 2)] {
        let query = |threshold| {
            let group =
                json!({"bool": {"minimum_should_match": threshold, "should": [name_match]}});
            if wrap == 0 {
                return group;
            }
            let block = json!({"bool": {"minimum_should_match": 1, "should": [group]}});
            if wrap == 1 {
                return block;
            }
            json!({"bool": {"must": [{"function_score": {
                "query": {"bool": {"must": [block, empty]}}
            }}]}})
        };
        // ES compiles the empty bool to a scoring MatchAllDocsQuery in
        // the inner must. The unconfigured function_score keeps that sum.
        let expected = [("a", "zalfune", bm25 + if wrap == 2 { 1.0 } else { 0.0 })];
        let items = bulk_msm0_batch(&router, query(0)).await;
        let routes = bulk_msm0_paths(&state, query(0));
        bulk_msm0_log(&format!("{label} seuil=0"), &expected, &items);
        println!("bulk_msm0 {label} seuil=0 routes={routes:?}");
        if !items
            .iter()
            .all(|item| bulk_msm0_matches(item, &expected, true))
        {
            println!("bulk_msm0 RED_ORACLE {label}");
            red_failures.push(format!("{label}: oracle"));
        }
        if routes.values().sum::<u64>() != 50 || routes.contains_key("general") {
            println!("bulk_msm0 ROUTE_MISMATCH {label} {routes:?}");
            red_failures.push(format!("{label}: routage"));
        }

        let threshold_one = bulk_msm0_batch(&router, query(1)).await;
        bulk_msm0_log(&format!("{label} seuil=1"), &expected, &threshold_one);
        if !threshold_one
            .iter()
            .all(|item| bulk_msm0_matches(item, &expected, true))
        {
            green_failures.push(format!("{label}: témoin seuil 1"));
        }
        if items != threshold_one {
            red_failures.push(format!("{label}: écart avec seuil 1"));
        }
    }
    assert!(
        green_failures.is_empty() && red_failures.is_empty(),
        "témoins en échec: {green_failures:?} ; écarts seuil 0: {red_failures:?}"
    );
}

fn f16_city_docs() -> [(String, Value); 3] {
    [
        (
            "city-0".into(),
            json!({"COMMUNE_NAISSANCE": ["C", "B"], "NOM": "DUPONT"}),
        ),
        (
            "city-1".into(),
            json!({"COMMUNE_NAISSANCE": ["A", "B", "A"], "NOM": "DUPONT"}),
        ),
        (
            "city-2".into(),
            json!({"COMMUNE_NAISSANCE": "A", "NOM": "DUPONT"}),
        ),
    ]
}

fn f16_aggs(field: &str, size: usize) -> Value {
    json!({
        "size": 0,
        "track_total_hits": true,
        "aggs": {
            "values": {"terms": {"field": field, "size": size}},
            "distinct": {"cardinality": {"field": field}}
        }
    })
}

fn f16_search(
    state: &AppState,
    indices: &[String],
    request: &super::SearchRequest,
    mode: Option<bool>,
) -> (Value, usize) {
    take_doc_values_aggs_served_for_test();
    set_doc_values_aggs_override_for_test(mode);
    let result = run_search_checked(state, indices, request);
    set_doc_values_aggs_override_for_test(None);
    let response = result.expect("search succeeds");
    assert!(!response.timed_out);
    (
        serde_json::from_str(&serialized(response)).expect("search JSON"),
        take_doc_values_aggs_served_for_test() as usize,
    )
}

fn f16_assert_counts(response: &Value, expected: &[(&str, u64)]) {
    let aggregations = &response["aggregations"];
    let buckets = aggregations["values"]["buckets"].as_array().expect("terms");
    let actual: BTreeMap<_, _> = buckets
        .iter()
        .map(|bucket| {
            (
                bucket["key"].as_str().expect("string key"),
                bucket["doc_count"].as_u64().expect("document count"),
            )
        })
        .collect();
    assert_eq!(buckets.len(), actual.len(), "duplicate buckets");
    assert_eq!(actual, expected.iter().copied().collect());
    assert_eq!(aggregations["distinct"]["value"], json!(expected.len()));
}

#[tokio::test]
async fn f16_death_commune_counts_each_distinct_value_per_document() {
    const FIELD: &str = "COMMUNE_DECES.raw";
    let docs = [
        (
            "death-1".into(),
            json!({"COMMUNE_DECES": ["Lyon", "PARIS", "lyon"]}),
        ),
        (
            "death-2".into(),
            json!({"COMMUNE_DECES": ["Paris", "Nîmes"]}),
        ),
        ("death-3".into(), json!({"COMMUNE_DECES": "Lyon"})),
    ];
    let state = build(Layout::SingleRam, &docs, &[]).await;
    let mapping = state.mapping(INDEX).expect("effective mapping");
    let commune = &mapping["properties"]["COMMUNE_DECES"];
    let raw = &commune["fields"]["raw"];
    assert_eq!(commune["type"], "text");
    assert_eq!(commune["analyzer"], "norm");
    assert_eq!(raw["type"], "keyword");
    assert_eq!(raw["normalizer"], "norm");
    assert!(state.has_subfield_column(INDEX, FIELD));

    let indices = [INDEX.to_owned()];
    let request = parse_search_request(&f16_aggs(FIELD, 3).to_string()).unwrap();
    for (path, mode) in [
        ("automatic", None),
        ("forced_general", Some(false)),
        ("forced_doc_values", Some(true)),
    ] {
        let (response, served) = f16_search(&state, &indices, &request, mode);
        assert_eq!(served, usize::from(mode != Some(false)), "{path}");
        assert_eq!(response["hits"]["total"]["value"], 3, "{path}");
        f16_assert_counts(&response, &[("lyon", 2), ("nimes", 1), ("paris", 2)]);
        let buckets = response["aggregations"]["values"]["buckets"]
            .as_array()
            .unwrap();
        let mass: u64 = buckets
            .iter()
            .map(|bucket| bucket["doc_count"].as_u64().unwrap())
            .sum();
        eprintln!("{path}: doc_values_served={served} buckets={buckets:?} mass={mass}");
        assert_eq!(mass, 5, "{path}");
    }
}

#[tokio::test]
async fn f16_never_last_keys_and_repetitions_on_all_layouts() {
    let extra = [("d00000".into(), json!({"COMMUNE_NAISSANCE": ["A", "D"]}))];
    let indices = [INDEX.to_owned()];
    let request = parse_search_request(&f16_aggs("COMMUNE_NAISSANCE.raw", 10).to_string()).unwrap();
    for layout in LAYOUTS {
        let deleted = matches!(
            layout,
            Layout::SingleRamWithDeletes | Layout::DiskBackedWithDeletes
        );
        let state = build(layout, &f16_city_docs(), if deleted { &extra } else { &[] }).await;
        for mode in [None, Some(true), Some(false)] {
            let (response, served) = f16_search(&state, &indices, &request, mode);
            assert_eq!(
                served,
                usize::from(mode != Some(false)),
                "{layout:?} {mode:?}"
            );
            f16_assert_counts(&response, &[("a", 2), ("b", 2), ("c", 1)]);
        }
    }
}

#[tokio::test]
async fn f16_truncated_terms_count_other_documents() {
    let docs = [
        (
            "ab".into(),
            json!({"COMMUNE_NAISSANCE": ["Aubelune", "Belrivage"]}),
        ),
        (
            "ba".into(),
            json!({"COMMUNE_NAISSANCE": ["Belrivage", "Aubelune"]}),
        ),
        ("a".into(), json!({"COMMUNE_NAISSANCE": "Aubelune"})),
    ];
    let state = build(Layout::SingleRam, &docs, &[]).await;
    let request = parse_search_request(&f16_aggs("COMMUNE_NAISSANCE.raw", 1).to_string()).unwrap();
    for mode in [None, Some(true), Some(false)] {
        let (response, _) = f16_search(&state, &[INDEX.to_owned()], &request, mode);
        let terms = &response["aggregations"]["values"];
        assert_eq!(terms["buckets"], json!([{"key":"aubelune","doc_count":3}]));
        assert_eq!(terms["sum_other_doc_count"], 2);
    }
}

#[tokio::test]
async fn f16_source_and_postings_handle_collisions_and_nested_arrays() {
    let docs = [
        (
            "0".into(),
            json!({"COMMUNE_NAISSANCE": ["Saint-Étienne", "SAINT ETIENNE"]}),
        ),
        ("1".into(), json!({"COMMUNE_NAISSANCE": null})),
        ("2".into(), json!({"COMMUNE_NAISSANCE": []})),
        ("3".into(), json!({})),
        (
            "4".into(),
            json!({"COMMUNE_NAISSANCE": [["Lyon", null], ["Paris", "Lyon"]]}),
        ),
        ("5".into(), json!({"COMMUNE_NAISSANCE": "--"})),
    ];
    let state = build(Layout::DiskMultiSegment, &docs, &[]).await;
    let request = parse_search_request(&f16_aggs("COMMUNE_NAISSANCE.raw", 10).to_string()).unwrap();
    for mode in [None, Some(true), Some(false)] {
        let (response, served) = f16_search(&state, &[INDEX.to_owned()], &request, mode);
        assert_eq!(served, usize::from(mode != Some(false)));
        f16_assert_counts(
            &response,
            &[("  ", 1), ("lyon", 1), ("paris", 1), ("saint etienne", 1)],
        );
    }
}

#[tokio::test]
async fn f16_empty_string_city_value_counts_empty_key_on_all_paths() {
    // Invented values only. The multi-valued document routes the
    // automatic/doc-values modes to Postings; the general (_source) mode
    // reads each value through `stored_subfield_value`.
    let docs = [
        ("empty".into(), json!({"COMMUNE_NAISSANCE": ""})),
        ("aubelune".into(), json!({"COMMUNE_NAISSANCE": "Aubelune"})),
        (
            "both".into(),
            json!({"COMMUNE_NAISSANCE": ["Belrivage", "Aubelune"]}),
        ),
        ("dashes".into(), json!({"COMMUNE_NAISSANCE": "--"})),
        ("absent".into(), json!({})),
    ];
    let indices = [INDEX.to_owned()];
    let request = parse_search_request(&f16_aggs("COMMUNE_NAISSANCE.raw", 10).to_string()).unwrap();
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for mode in [None, Some(true), Some(false)] {
            let (response, served) = f16_search(&state, &indices, &request, mode);
            assert_eq!(
                served,
                usize::from(mode != Some(false)),
                "{layout:?} {mode:?}"
            );
            // Postings completion: "" is an indexed keyword term now, so
            // the empty key counts in EVERY mode (cardinality 4) — the
            // former Postings-only gap is closed.
            f16_assert_counts(
                &response,
                &[("", 1), ("  ", 1), ("aubelune", 2), ("belrivage", 1)],
            );
        }
    }
}

#[tokio::test]
async fn f16_empty_keyword_range_search_and_count_agree() {
    // P1 after postings completion: the empty keyword term is in the
    // dictionary, so the FST range walk of `_search` finds the document,
    // while `_count` evaluates the same range on `_source` through
    // `range_field_matches`, whose index terms for `""` are empty. Both
    // counters must agree (1) on a top-level keyword (`SEXE`) and on a
    // keyword sub-field (`COMMUNE_NAISSANCE.raw`).
    let docs = [
        ("empty".into(), json!({"SEXE": "", "COMMUNE_NAISSANCE": ""})),
        (
            "other".into(),
            json!({"SEXE": "F", "COMMUNE_NAISSANCE": "Aubelune"}),
        ),
        ("absent".into(), json!({})),
    ];
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        let router = app_router_with_state(AppRouterState {
            app: state.clone(),
            ..Default::default()
        });
        for field in ["SEXE", "COMMUNE_NAISSANCE.raw"] {
            let range = json!({"range": {field: {"gte": "", "lte": ""}}});
            let request = parse_search_request(
                &json!({
                    "query": range.clone(),
                    "track_total_hits": true,
                    "size": 10,
                })
                .to_string(),
            )
            .unwrap();
            let (response, _) = f16_search(&state, &indices, &request, None);
            let search_total = response["hits"]["total"]["value"]
                .as_u64()
                .expect("search total");
            let count_response = send(
                &router,
                Method::POST,
                &format!("/{INDEX}/_count"),
                json!({"query": range}).to_string(),
            )
            .await;
            let count_total = count_response["count"].as_u64().expect("count total");
            eprintln!(
                "{layout:?} {field}: _search={search_total} _count={count_total} \
                 count_response={count_response}"
            );
            assert_eq!(search_total, 1, "{layout:?} {field}: _search total");
            assert_eq!(
                count_total, search_total,
                "{layout:?} {field}: _count must agree with _search"
            );
        }
    }
}

async fn f16_router_totals(router: &axum::Router, index: &str, query: &Value) -> (u64, u64) {
    let search = send(
        router,
        Method::POST,
        &format!("/{index}/_search"),
        json!({"query": query, "track_total_hits": true, "size": 10}).to_string(),
    )
    .await;
    let search_total = search["hits"]["total"]["value"]
        .as_u64()
        .unwrap_or_else(|| panic!("search total in {search}"));
    let count = send(
        router,
        Method::POST,
        &format!("/{index}/_count"),
        json!({"query": query}).to_string(),
    )
    .await;
    let count_total = count["count"]
        .as_u64()
        .unwrap_or_else(|| panic!("count total in {count}"));
    (search_total, count_total)
}

#[tokio::test]
async fn f16_historical_segment_range_search_and_count_agree() {
    // P1 (re-review of 5e5df91): a segment persisted before postings
    // completion carries no `""` posting for `{"kw":""}`, so the FST
    // range walk of `_search` missed the document while the `_source`
    // predicate behind `_count` synthesized it. The reopened historical
    // segment must agree with a fresh one — alone, and beside a fresh
    // segment in a mixed index. The fixture segment is genuinely legacy:
    // persisted at format v1 with the `""` postings stripped (see
    // `write_legacy_segment_for_test`), swapped into a real data
    // directory, then reopened through the production path.
    let definition = json!({
        "settings": {},
        "mappings": {"properties": {
            "kw": {"type": "keyword"},
            "city": {"type": "text", "fields": {"raw": {"type": "keyword"}}}
        }}
    });
    let mapping = surch_index::mapping::IndexMapping::from_properties_value(
        &definition["mappings"]["properties"],
    )
    .expect("fixture mapping parses");
    let empty_fields = |kw: &str, city: &str| {
        vec![
            ("kw".to_owned(), kw.to_owned()),
            ("city".to_owned(), city.to_owned()),
        ]
    };
    for mixed in [false, true] {
        let root =
            crate::test_scratch::Scratch::new(if mixed { "l1c-hist-mixed" } else { "l1c-hist" });
        {
            let state = AppState::open_with_data_dir(&root).expect("data dir");
            let router = app_router_with_state(AppRouterState {
                app: state.clone(),
                ..Default::default()
            });
            let created = send(&router, Method::PUT, "/hist", definition.to_string()).await;
            assert_eq!(created["acknowledged"], true, "PUT /hist: {created}");
            state.set_merge_fanin_override("hist", 0);
            if mixed {
                state.set_flush_budget_bytes_override("hist", Some(1));
            }
            let bulk = |ndjson: String| {
                let router = router.clone();
                async move { send(&router, Method::POST, "/hist/_bulk", ndjson).await }
            };
            let first = if mixed {
                "{\"index\":{\"_id\":\"0\"}}\n{\"kw\":\"\",\"city\":\"\"}\n".to_owned()
            } else {
                concat!(
                    "{\"index\":{\"_id\":\"0\"}}\n{\"kw\":\"\",\"city\":\"\"}\n",
                    "{\"index\":{\"_id\":\"1\"}}\n{\"kw\":\"F\",\"city\":\"Aubelune\"}\n",
                )
                .to_owned()
            };
            assert_eq!(bulk(first).await["errors"], false);
            if mixed {
                let second = "{\"index\":{\"_id\":\"1\"}}\n{\"kw\":\"\",\"city\":\"\"}\n";
                assert_eq!(bulk(second.to_owned()).await["errors"], false);
            }
            send(&router, Method::POST, "/hist/_refresh", String::new()).await;
        }
        let dir = root
            .join("indices")
            .join(crate::persist::encode_index_dir_name("hist"));
        let mut manifest = crate::persist::IndexManifest::read(&dir).expect("manifest");
        // Sealed segment(s) plus the empty active segment a `_refresh`
        // leaves behind; only sealed segments carry documents.
        assert!(
            manifest.segments.len() >= if mixed { 2 } else { 1 },
            "fixture segment count (mixed={mixed}): {:?}",
            manifest.segments.len()
        );
        let legacy_docs = if mixed {
            vec![(0, empty_fields("", ""))]
        } else {
            vec![
                (0, empty_fields("", "")),
                (1, empty_fields("F", "Aubelune")),
            ]
        };
        let file_id: u64 = manifest.segments[0]
            .meta
            .name
            .trim_start_matches("seg-")
            .trim_end_matches(".seg")
            .parse()
            .expect("segment file id parses");
        manifest.segments[0] = surch_index::document_index::write_legacy_segment_for_test(
            &dir,
            file_id,
            &mapping,
            &legacy_docs,
        )
        .expect("legacy segment writes");
        manifest.write(&dir).expect("manifest rewritten");
        let state = AppState::open_with_data_dir(&root).expect("data dir reopens");
        let router = app_router_with_state(AppRouterState {
            app: state.clone(),
            ..Default::default()
        });
        let expected = if mixed { 2 } else { 1 };
        for field in ["kw", "city.raw"] {
            let range = json!({"range": {field: {"gte": "", "lte": ""}}});
            let (search_total, count_total) = f16_router_totals(&router, "hist", &range).await;
            eprintln!(
                "mixed={mixed} {field}: _search={search_total} _count={count_total} \
                 expected={expected}"
            );
            assert_eq!(
                search_total, expected,
                "mixed={mixed} {field}: _search total"
            );
            assert_eq!(
                count_total, expected,
                "mixed={mixed} {field}: _count must agree with _search"
            );
        }
        drop(state);
        drop(router);
        let _ = std::fs::remove_dir_all(&root);
    }
}

async fn f16_trim_index(docs: &[(String, Value)]) -> axum::Router {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let definition = json!({
        "settings": {"analysis": {"normalizer": {"trimmed": {"filter": ["trim"]}}}},
        "mappings": {"properties": {"kw": {"type": "keyword", "normalizer": "trimmed"}}}
    });
    let created = send(&router, Method::PUT, "/trimidx", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /trimidx: {created}");
    let mut ndjson = String::new();
    for (id, source) in docs {
        ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n"));
    }
    let body = send(&router, Method::POST, "/trimidx/_bulk", ndjson).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(&router, Method::POST, "/trimidx/_refresh", String::new()).await;
    router
}

#[tokio::test]
async fn f16_trim_multi_match_search_and_count_agree() {
    // P1 (re-review of 5e5df91): with a `trim` normalizer the query `" "`
    // analyses to the token `""`, which `_search` finds through the
    // synthesized posting of `{"kw":""}` while `_count` scored the
    // unmapped predicate (`split_whitespace` yields no token). Both must
    // count exactly the empty document — not the `" "` document, whose
    // analysis `[""]` the indexer discards.
    let router = f16_trim_index(&[
        ("empty".into(), json!({"kw": ""})),
        ("blank".into(), json!({"kw": " "})),
        ("padded".into(), json!({"kw": " a "})),
    ])
    .await;
    let query = json!({"multi_match": {"query": " ", "fields": ["kw"]}});
    let (search_total, count_total) = f16_router_totals(&router, "trimidx", &query).await;
    eprintln!("multi_match trim: _search={search_total} _count={count_total} expected=1");
    assert_eq!(search_total, 1, "multi_match trim: _search total");
    assert_eq!(
        count_total, 1,
        "multi_match trim: _count must agree with _search"
    );
}

#[tokio::test]
async fn f16_trim_blank_value_range_search_and_count_agree() {
    // P2 (re-review of 5e5df91): `{"kw":" "}` under `trim` analyses to
    // `[""]`; the indexer discards that tokenization product (only the
    // synthesized keyword-empty term is indexed), but the range
    // predicate kept it, so `_count` counted the blank document the
    // FST walk never finds. The range `["",""]` counts only `{"kw":""}`.
    let router = f16_trim_index(&[
        ("empty".into(), json!({"kw": ""})),
        ("blank".into(), json!({"kw": " "})),
        ("padded".into(), json!({"kw": " a "})),
    ])
    .await;
    let range = json!({"range": {"kw": {"gte": "", "lte": ""}}});
    let (search_total, count_total) = f16_router_totals(&router, "trimidx", &range).await;
    eprintln!("range trim blank: _search={search_total} _count={count_total} expected=1");
    assert_eq!(search_total, 1, "range trim blank: _search total");
    assert_eq!(
        count_total, 1,
        "range trim blank: _count must agree with _search"
    );
}

/// Build a persisted data directory whose committed segment is then
/// swapped for a genuine format-v1 segment (same artefact as
/// [`f16_historical_segment_range_search_and_count_agree`]), over the
/// two documents `{"kw":"","city":""}` and `{"kw":"F","city":"Aubelune"}`.
/// With `poison`, the second document's `_source` additionally carries
/// an empty field name (`"": "boom"`): the current analysis refuses it
/// (`EmptyFieldName`), so a migration that re-analyses `_source` must
/// fail on it — the swapped-in segment describes the unpoisoned
/// document, which is exactly the injection (a legacy `_source` the
/// new analysis cannot reindex). Returns the root and the manifest
/// generation committed before the swap.
async fn f16_legacy_dir_with_poison(poison: bool) -> (crate::test_scratch::Scratch, u64) {
    let definition = json!({
        "settings": {},
        "mappings": {"properties": {
            "kw": {"type": "keyword"},
            "city": {"type": "text", "fields": {"raw": {"type": "keyword"}}}
        }}
    });
    let mapping = surch_index::mapping::IndexMapping::from_properties_value(
        &definition["mappings"]["properties"],
    )
    .expect("fixture mapping parses");
    let root = crate::test_scratch::Scratch::new("l1c-hist-migration");
    {
        let state = AppState::open_with_data_dir(&root).expect("data dir");
        let router = app_router_with_state(AppRouterState {
            app: state.clone(),
            ..Default::default()
        });
        let created = send(&router, Method::PUT, "/hist", definition.to_string()).await;
        assert_eq!(created["acknowledged"], true, "PUT /hist: {created}");
        let second = if poison {
            "{\"index\":{\"_id\":\"1\"}}\n{\"kw\":\"F\",\"city\":\"Aubelune\",\"\":\"boom\"}\n"
        } else {
            "{\"index\":{\"_id\":\"1\"}}\n{\"kw\":\"F\",\"city\":\"Aubelune\"}\n"
        };
        let bulk = "{\"index\":{\"_id\":\"0\"}}\n{\"kw\":\"\",\"city\":\"\"}\n".to_owned() + second;
        let body = send(&router, Method::POST, "/hist/_bulk", bulk).await;
        if !poison {
            assert_eq!(body["errors"], false, "bulk: {body}");
        }
        // The poisoned document stays retrievable from `_source` even
        // though the current analysis cannot index it.
        let fetched = send(&router, Method::GET, "/hist/_doc/1", String::new()).await;
        assert_eq!(fetched["found"], true, "doc 1 retrievable: {fetched}");
        send(&router, Method::POST, "/hist/_refresh", String::new()).await;
    }
    let dir = root
        .join("indices")
        .join(crate::persist::encode_index_dir_name("hist"));
    let mut manifest = crate::persist::IndexManifest::read(&dir).expect("manifest");
    assert!(
        !manifest.segments.is_empty(),
        "fixture segment count: {:?}",
        manifest.segments.len()
    );
    let generation_before = manifest.generation;
    let file_id: u64 = manifest.segments[0]
        .meta
        .name
        .trim_start_matches("seg-")
        .trim_end_matches(".seg")
        .parse()
        .expect("segment file id parses");
    let legacy_docs = vec![
        (
            0,
            vec![
                ("kw".to_owned(), String::new()),
                ("city".to_owned(), String::new()),
            ],
        ),
        (
            1,
            vec![
                ("kw".to_owned(), "F".to_owned()),
                ("city".to_owned(), "Aubelune".to_owned()),
            ],
        ),
    ];
    manifest.segments[0] = surch_index::document_index::write_legacy_segment_for_test(
        &dir,
        file_id,
        &mapping,
        &legacy_docs,
    )
    .expect("legacy segment writes");
    manifest.write(&dir).expect("manifest rewritten");
    (root, generation_before)
}

#[tokio::test]
async fn f16_historical_migration_is_committed_before_service() {
    // P1 (3rd cross-review of 44a324b): the v1→v2 migration used to
    // rebuild in memory only, so every restart redid it and no disk
    // state proved it had run. The migration must now be committed
    // (segment v2 + manifest generation) before the index serves: the
    // first reopen bumps the generation exactly once, and a second
    // reopen commits nothing because the on-disk segments are already
    // format 2. Parity `_search == _count == 1` holds on both opens.
    let (root, generation_before) = f16_legacy_dir_with_poison(false).await;
    let dir = root
        .join("indices")
        .join(crate::persist::encode_index_dir_name("hist"));
    for open_number in [1, 2] {
        let state = AppState::open_with_data_dir(&root).expect("legacy data dir reopens");
        let router = app_router_with_state(AppRouterState {
            app: state.clone(),
            ..Default::default()
        });
        for field in ["kw", "city.raw"] {
            let range = json!({"range": {field: {"gte": "", "lte": ""}}});
            let (search_total, count_total) = f16_router_totals(&router, "hist", &range).await;
            eprintln!(
                "open {open_number} {field}: _search={search_total} _count={count_total} \
                 expected=1"
            );
            assert_eq!(search_total, 1, "open {open_number} {field}: _search total");
            assert_eq!(
                count_total, 1,
                "open {open_number} {field}: _count must agree with _search"
            );
        }
        drop(state);
        drop(router);
        let manifest = crate::persist::IndexManifest::read(&dir).expect("manifest after open");
        eprintln!(
            "open {open_number}: generation {} (before swap {generation_before})",
            manifest.generation
        );
        assert_eq!(
            manifest.generation,
            generation_before + 1,
            "open {open_number}: the migration commit must be on disk exactly once"
        );
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn f16_historical_migration_failure_refuses_the_open() {
    // P1 (3rd cross-review of 44a324b), fail-closed branch: a live
    // `_source` document the current analysis rejects sits in the
    // middle of the migration stream. The reopen must refuse to open
    // (no generation committed, nothing served) — never serve the
    // partially rebuilt index with a warning, as the tolerant
    // mapping-change rebuild does.
    let (root, generation_before) = f16_legacy_dir_with_poison(true).await;
    match AppState::open_with_data_dir(&root) {
        Ok(_) => panic!(
            "a migration that cannot reindex every live document must refuse the open, \
             not serve a partially rebuilt index"
        ),
        Err(error) => {
            eprintln!("refused open: {error}");
        }
    }
    let dir = root
        .join("indices")
        .join(crate::persist::encode_index_dir_name("hist"));
    let manifest =
        crate::persist::IndexManifest::read(&dir).expect("manifest survives the refused open");
    assert_eq!(
        manifest.generation, generation_before,
        "no migration generation may be committed when the rebuild fails"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn f16_exotic_normalizer_empty_multi_match_search_and_count_agree() {
    // P1 (3rd cross-review of 44a324b): a normalizer that maps `""` to
    // `" "` (then trims back to `""`) and erases `"x"` gives
    // `{"kw":"x"}` the synthesized `""` posting, and analyses the
    // `multi_match` query `""` to `[""]`. `_search` discards the raw
    // empty query before analysis (0 hits); `_count` analysed it and
    // counted the document (1, also under `bool.must`). Both must now
    // apply the same raw-empty guard and agree on 0.
    let definition = json!({
        "settings": {"analysis": {
            "char_filter": {
                "empty_to_space": {"type": "pattern_replace", "pattern": "^$", "replacement": " "},
                "erase_x": {"type": "pattern_replace", "pattern": "^x$", "replacement": ""}
            },
            "normalizer": {"exotic": {"type": "custom",
                "char_filter": ["empty_to_space", "erase_x"], "filter": ["trim"]}}
        }},
        "mappings": {"properties": {"kw": {"type": "keyword", "normalizer": "exotic"}}}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/exotic", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /exotic: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"x-doc\"}}\n{\"kw\":\"x\"}\n",
        "{\"index\":{\"_id\":\"y-doc\"}}\n{\"kw\":\"y\"}\n",
    );
    let body = send(&router, Method::POST, "/exotic/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(&router, Method::POST, "/exotic/_refresh", String::new()).await;

    let empty = json!({"multi_match": {"query": "", "fields": ["kw"]}});
    let (search_total, count_total) = f16_router_totals(&router, "exotic", &empty).await;
    eprintln!(
        "multi_match raw-empty query: _search={search_total} _count={count_total} expected=0"
    );
    assert_eq!(search_total, 0, "multi_match raw-empty: _search total");
    assert_eq!(
        count_total, 0,
        "multi_match raw-empty: _count must agree with _search"
    );

    let must = json!({"bool": {"must": [empty]}});
    let (search_total, count_total) = f16_router_totals(&router, "exotic", &must).await;
    eprintln!(
        "bool.must multi_match raw-empty: _search={search_total} _count={count_total} expected=0"
    );
    assert_eq!(
        search_total, 0,
        "bool.must multi_match raw-empty: _search total"
    );
    assert_eq!(
        count_total, 0,
        "bool.must multi_match raw-empty: _count must agree with _search"
    );

    // Control: the index itself answers normally.
    let control = json!({"multi_match": {"query": "y", "fields": ["kw"]}});
    let (search_total, count_total) = f16_router_totals(&router, "exotic", &control).await;
    eprintln!("multi_match control: _search={search_total} _count={count_total} expected=1");
    assert_eq!(search_total, 1, "multi_match control: _search total");
    assert_eq!(count_total, 1, "multi_match control: _count total");
}

#[tokio::test]
async fn f16_term_guard_trim_empty_token_search_and_count_agree() {
    // Unified term guard (separate lot from PR #109): a raw `""` term is
    // rejected on every `_search`/`_count` path, while a raw non-empty
    // value that normalizes to `""` (`" "` under `trim`) addresses the
    // synthesized `""` posting of `{"kw":""}` — on the root-term checked
    // path, the generic candidate path, the leapfrog conjunction, the
    // `_count` term conjunction, the `_count` `_source` scan (forced by
    // a sibling `range`), and the `_search` source verification (forced
    // by a `must_not` that excludes nothing). The `" "` document carries
    // no `""` posting (its analysis `[""]` is discarded at index time).
    let definition = json!({
        "settings": {"analysis": {"normalizer": {"trimmed": {"filter": ["trim"]}}}},
        "mappings": {"properties": {
            "kw": {"type": "keyword", "normalizer": "trimmed"},
            "tag": {"type": "keyword"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/termguard", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /termguard: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"empty\"}}\n{\"kw\":\"\",\"tag\":\"ok\"}\n",
        "{\"index\":{\"_id\":\"blank\"}}\n{\"kw\":\" \",\"tag\":\"ok\"}\n",
        "{\"index\":{\"_id\":\"other\"}}\n{\"kw\":\"x\",\"tag\":\"ok\"}\n",
    );
    let body = send(&router, Method::POST, "/termguard/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(&router, Method::POST, "/termguard/_refresh", String::new()).await;

    let term = |field: &str, value: &str| json!({"term": {field: value}});
    let bool_must = |clauses: Vec<Value>| json!({"bool": {"must": clauses}});
    let nested = |kw_value: &str, must_not: Option<Value>| {
        let mut outer = json!({"bool": {"must": [
            {"bool": {"must": [term("kw", kw_value), term("tag", "ok")]}},
            {"range": {"tag": {"gte": "ok", "lte": "ok"}}}
        ]}});
        if let Some(must_not) = must_not {
            outer["bool"]["must_not"] = json!([must_not]);
        }
        outer
    };
    let cases: Vec<(&str, Value, u64)> = vec![
        ("root term blank", term("kw", " "), 1),
        ("root term raw-empty", term("kw", ""), 0),
        ("bool 1-term blank", bool_must(vec![term("kw", " ")]), 1),
        ("bool 1-term raw-empty", bool_must(vec![term("kw", "")]), 0),
        (
            "bool 2-term blank",
            bool_must(vec![term("kw", " "), term("tag", "ok")]),
            1,
        ),
        (
            "bool 2-term raw-empty",
            bool_must(vec![term("kw", ""), term("tag", "ok")]),
            0,
        ),
        ("nested-under-range blank", nested(" ", None), 1),
        ("nested-under-range raw-empty", nested("", None), 0),
        (
            "nested source-verify blank",
            nested(" ", Some(term("tag", "nope"))),
            1,
        ),
        ("terms blank+x", json!({"terms": {"kw": [" ", "x"]}}), 2),
        ("terms raw-empty", json!({"terms": {"kw": [""]}}), 0),
    ];
    for (label, query, expected) in cases {
        let (search_total, count_total) = f16_router_totals(&router, "termguard", &query).await;
        eprintln!("term guard trim {label}: _search={search_total} _count={count_total} expected={expected}");
        assert_eq!(
            search_total, expected,
            "term guard trim {label}: _search total"
        );
        assert_eq!(
            count_total, expected,
            "term guard trim {label}: _count must agree with _search"
        );
    }
}

#[tokio::test]
async fn f16_term_guard_exotic_raw_empty_leapfrog_search_and_count_agree() {
    // Same unified guard under the exotic normalizer of
    // `f16_exotic_normalizer_empty_multi_match_search_and_count_agree`
    // (`""`→space then trim, erases `"x"`): `{"kw":"x"}` carries the
    // synthesized `""` posting. A raw `""` term in a two-term `bool`
    // conjunction must NOT reach that posting through
    // `conjunction_leapfrog` (which analyzes without a raw-empty guard
    // on the PR #109 tree: `_search=1` / `_count=0`), while raw `" "`
    // normalizes to `""` and legitimately matches it on both endpoints.
    let definition = json!({
        "settings": {"analysis": {
            "char_filter": {
                "empty_to_space": {"type": "pattern_replace", "pattern": "^$", "replacement": " "},
                "erase_x": {"type": "pattern_replace", "pattern": "^x$", "replacement": ""}
            },
            "normalizer": {"exotic": {"type": "custom",
                "char_filter": ["empty_to_space", "erase_x"], "filter": ["trim"]}}
        }},
        "mappings": {"properties": {
            "kw": {"type": "keyword", "normalizer": "exotic"},
            "tag": {"type": "keyword"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/exoticguard", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /exoticguard: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"x-doc\"}}\n{\"kw\":\"x\",\"tag\":\"ok\"}\n",
        "{\"index\":{\"_id\":\"y-doc\"}}\n{\"kw\":\"y\",\"tag\":\"ok\"}\n",
    );
    let body = send(&router, Method::POST, "/exoticguard/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(
        &router,
        Method::POST,
        "/exoticguard/_refresh",
        String::new(),
    )
    .await;

    let term = |field: &str, value: &str| json!({"term": {field: value}});
    let bool_must = |clauses: Vec<Value>| json!({"bool": {"must": clauses}});
    let nested = |kw_value: &str| {
        json!({"bool": {"must": [
            {"bool": {"must": [term("kw", kw_value), term("tag", "ok")]}},
            {"range": {"tag": {"gte": "ok", "lte": "ok"}}}
        ]}})
    };
    let cases: Vec<(&str, Value, u64)> = vec![
        (
            "bool 2-term raw-empty",
            bool_must(vec![term("kw", ""), term("tag", "ok")]),
            0,
        ),
        (
            "bool 2-term blank",
            bool_must(vec![term("kw", " "), term("tag", "ok")]),
            1,
        ),
        ("bool 1-term raw-empty", bool_must(vec![term("kw", "")]), 0),
        ("bool 1-term blank", bool_must(vec![term("kw", " ")]), 1),
        ("root term raw-empty", term("kw", ""), 0),
        ("root term blank", term("kw", " "), 1),
        ("nested-under-range raw-empty", nested(""), 0),
        ("nested-under-range blank", nested(" "), 1),
        (
            "control bool 2-term y",
            bool_must(vec![term("kw", "y"), term("tag", "ok")]),
            1,
        ),
    ];
    for (label, query, expected) in cases {
        let (search_total, count_total) = f16_router_totals(&router, "exoticguard", &query).await;
        eprintln!("term guard exotic {label}: _search={search_total} _count={count_total} expected={expected}");
        assert_eq!(
            search_total, expected,
            "term guard exotic {label}: _search total"
        );
        assert_eq!(
            count_total, expected,
            "term guard exotic {label}: _count must agree with _search"
        );
    }
}

#[tokio::test]
async fn f16_term_guard_scorer_raw_empty_leaf_contributes_nothing() {
    // P1 scoring (review of 184023a): the BM25 scorer normalized term
    // leaves directly, without the unified guard. On the trim index
    // (`{"kw":""}` carries the synthesized `""` posting), a raw `" "` must
    // contributes once via that posting, while a raw `""` should leaf —
    // rejected by every candidate path — must contribute NOTHING. Before
    // the fix both leaves normalized to `""` and scored twice, which also
    // let the doubled score pass a `min_score` the single contribution
    // cannot reach.
    let definition = json!({
        "settings": {"analysis": {"normalizer": {"trimmed": {"filter": ["trim"]}}}},
        "mappings": {"properties": {
            "kw": {"type": "keyword", "normalizer": "trimmed"},
            "tag": {"type": "keyword"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(
        &router,
        Method::PUT,
        "/termguardscore",
        definition.to_string(),
    )
    .await;
    assert_eq!(
        created["acknowledged"], true,
        "PUT /termguardscore: {created}"
    );
    let bulk = concat!(
        "{\"index\":{\"_id\":\"empty\"}}\n{\"kw\":\"\",\"tag\":\"ok\"}\n",
        "{\"index\":{\"_id\":\"blank\"}}\n{\"kw\":\" \",\"tag\":\"ok\"}\n",
        "{\"index\":{\"_id\":\"other\"}}\n{\"kw\":\"x\",\"tag\":\"ok\"}\n",
    );
    let body = send(
        &router,
        Method::POST,
        "/termguardscore/_bulk",
        bulk.to_owned(),
    )
    .await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(
        &router,
        Method::POST,
        "/termguardscore/_refresh",
        String::new(),
    )
    .await;

    let term = |field: &str, value: &str| json!({"term": {field: value}});
    let score_of = |router: &axum::Router, query: Value, min_score: Option<f64>| {
        let router = router.clone();
        let index = "termguardscore".to_owned();
        async move {
            let mut request = json!({"query": query, "track_total_hits": true, "size": 10});
            if let Some(min_score) = min_score {
                request["min_score"] = json!(min_score);
            }
            let search = send(
                &router,
                Method::POST,
                &format!("/{index}/_search"),
                request.to_string(),
            )
            .await;
            let total = search["hits"]["total"]["value"]
                .as_u64()
                .unwrap_or_else(|| panic!("search total in {search}"));
            let score = search["hits"]["hits"]
                .as_array()
                .and_then(|hits| hits.first())
                .and_then(|hit| hit["_score"].as_f64());
            (total, score)
        }
    };

    let must_blank = json!({"bool": {"must": [term("kw", " ")]}});
    let must_blank_raw_empty_should = json!({"bool": {
        "must": [term("kw", " ")],
        "should": [term("kw", "")]
    }});
    let (total_alone, score_alone) = score_of(&router, must_blank.clone(), None).await;
    let (total_both, score_both) =
        score_of(&router, must_blank_raw_empty_should.clone(), None).await;
    eprintln!(
        "term guard scorer: must-blank alone total={total_alone} score={score_alone:?}; \
         +raw-empty should total={total_both} score={score_both:?}"
    );
    assert_eq!(total_alone, 1, "must blank alone: _search total");
    assert_eq!(
        total_both, 1,
        "must blank + raw-empty should: _search total"
    );
    let score_alone = score_alone.expect("a hit carries _score");
    let score_both = score_both.expect("a hit carries _score");
    assert!(score_alone > 0.0, "blank must scores via the empty posting");
    assert_eq!(
        score_both, score_alone,
        "a raw-empty term leaf contributes no BM25 score"
    );

    // Same mechanism through `min_score`: halfway between the single and
    // the doubled contribution, only the doubled (buggy) score passes.
    let midpoint = score_alone * 1.5;
    let (total_min, _) = score_of(&router, must_blank_raw_empty_should, Some(midpoint)).await;
    eprintln!("term guard scorer: min_score={midpoint} total={total_min} expected=0");
    assert_eq!(
        total_min, 0,
        "min_score between the single and doubled contributions must filter the hit"
    );
}

#[tokio::test]
async fn f16_term_guard_exotic_mixed_match_term_bool_restores_base() {
    // P1 regression (review of 184023a): under the exotic normalizer
    // (`""`->space, erases `"x"`, trim), `{"kw":"x"}` carries the
    // synthesized `""` posting. On the guard-less base f5a5058,
    // `must=[match(kw,""), term(tag,"ok")]` matched 1 via the leapfrog
    // (the raw-empty MATCH leaf analysed to the single `""` token); the
    // unified guard declined the leapfrog on the match leaf, the term
    // sibling blocked the match-only fallback, and the generic candidate
    // rejected the match leaf — total 0. The guard applies to TERM
    // leaves only: match leaves (including raw `""`) keep the base
    // semantics exactly. (`_count` has no `match` clause, so this
    // witness is `_search`-only, like the base behaviour it restores.)
    let definition = json!({
        "settings": {"analysis": {
            "char_filter": {
                "empty_to_space": {"type": "pattern_replace", "pattern": "^$", "replacement": " "},
                "erase_x": {"type": "pattern_replace", "pattern": "^x$", "replacement": ""}
            },
            "normalizer": {"exotic": {"type": "custom",
                "char_filter": ["empty_to_space", "erase_x"], "filter": ["trim"]}}
        }},
        "mappings": {"properties": {
            "kw": {"type": "keyword", "normalizer": "exotic"},
            "tag": {"type": "keyword"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/exoticmixed", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /exoticmixed: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"x-doc\"}}\n{\"kw\":\"x\",\"tag\":\"ok\"}\n",
        "{\"index\":{\"_id\":\"y-doc\"}}\n{\"kw\":\"y\",\"tag\":\"ok\"}\n",
    );
    let body = send(&router, Method::POST, "/exoticmixed/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(
        &router,
        Method::POST,
        "/exoticmixed/_refresh",
        String::new(),
    )
    .await;

    let term = |field: &str, value: &str| json!({"term": {field: value}});
    let matched = |field: &str, value: &str| json!({"match": {field: value}});
    let bool_must = |clauses: Vec<Value>| json!({"bool": {"must": clauses}});
    let cases: Vec<(&str, Value, u64)> = vec![
        (
            "mixed raw-empty match + term",
            bool_must(vec![matched("kw", ""), term("tag", "ok")]),
            1,
        ),
        (
            "mixed raw-empty term + match",
            bool_must(vec![term("tag", "ok"), matched("kw", "")]),
            1,
        ),
        (
            "control raw-empty term + term",
            bool_must(vec![term("kw", ""), term("tag", "ok")]),
            0,
        ),
        (
            "control raw-empty match + match",
            bool_must(vec![matched("kw", ""), matched("tag", "ok")]),
            1,
        ),
        (
            "mixed blank match + term",
            bool_must(vec![matched("kw", " "), term("tag", "ok")]),
            1,
        ),
        (
            "control y term + term",
            bool_must(vec![term("kw", "y"), term("tag", "ok")]),
            1,
        ),
    ];
    for (label, query, expected) in cases {
        let search = send(
            &router,
            Method::POST,
            "/exoticmixed/_search",
            json!({"query": query, "track_total_hits": true, "size": 10}).to_string(),
        )
        .await;
        let total = search["hits"]["total"]["value"]
            .as_u64()
            .unwrap_or_else(|| panic!("search total in {search}"));
        eprintln!("mixed exotic {label}: _search={total} expected={expected}");
        assert_eq!(total, expected, "mixed exotic {label}: _search total");
    }
}

#[test]
fn f16_logical_restore_refuses_a_document_the_analysis_rejects() {
    // P1-1 (4th cross-review of 4641464): an archive holding
    // `{"kw":""}` and `{"kw":"","":"boom"}` counts both `_source`
    // documents as live on the ordinary write path, but
    // `analyze_sources` discards the second (`EmptyFieldName`) after
    // the count. The logical restore checked only `live_count` and
    // published the partial index (`_search=1` / `_count=2` on the
    // `["",""]` range). It must refuse — publish nothing — whenever
    // the documents actually indexed fall short of the archive, the
    // same discipline as the physical restore's segment
    // `live_doc_count` check. A complete nominal restore is still
    // accepted.
    let definition = json!({
        "mappings": {"properties": {"kw": {"type": "keyword"}}}
    });
    let mapping = surch_index::mapping::IndexMapping::from_properties_value(
        &definition["mappings"]["properties"],
    )
    .expect("fixture mapping parses");
    let app = AppState::default();

    let restored = app.restore_logical_index(
        "nominal",
        mapping.clone(),
        json!({}),
        BTreeMap::new(),
        vec![
            ("0".into(), json!({"kw": ""})),
            ("1".into(), json!({"kw": "x"})),
        ],
    );
    eprintln!("logical restore nominal: {restored:?}");
    assert_eq!(restored.expect("complete restore is accepted"), 2);
    assert!(app.index_exists("nominal"), "nominal restore published");

    let refused = app.restore_logical_index(
        "partial",
        mapping,
        json!({}),
        BTreeMap::new(),
        vec![
            ("0".into(), json!({"kw": ""})),
            ("1".into(), json!({"kw": "", "": "boom"})),
        ],
    );
    eprintln!("logical restore with rejected document: {refused:?}");
    assert!(
        refused.is_err(),
        "a restore that cannot index every archived document must refuse, not publish a partial index"
    );
    assert!(
        !app.index_exists("partial"),
        "the refused restore must publish nothing"
    );
}

#[tokio::test]
async fn f16_object_value_on_erasing_keyword_search_and_count_agree() {
    // P1-2 (4th cross-review of 4641464): on a `keyword` whose
    // normalizer erases the exact text `{}` then trims, indexing
    // `{"kw":{}}` serializes the object to `"{}"` at write time and
    // synthesizes the `""` posting, while the `_source` predicate
    // discarded objects outright — `_search=1` / `_count=0` on both
    // the `["",""]` range and `multi_match` with query `" "`. The
    // predicate must evaluate the same serialized form the indexer
    // indexed. The `{"kw":"z"}` control proves neither query is
    // blanket-accepting.
    let definition = json!({
        "settings": {"analysis": {
            "char_filter": {
                "erase_empty_object": {"type": "pattern_replace", "pattern": "^\\{\\}$", "replacement": ""}
            },
            "normalizer": {"eraser": {"type": "custom",
                "char_filter": ["erase_empty_object"], "filter": ["trim"]}}
        }},
        "mappings": {"properties": {"kw": {"type": "keyword", "normalizer": "eraser"}}}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/objkw", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /objkw: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"obj-doc\"}}\n{\"kw\":{}}\n",
        "{\"index\":{\"_id\":\"z-doc\"}}\n{\"kw\":\"z\"}\n",
    );
    let body = send(&router, Method::POST, "/objkw/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(&router, Method::POST, "/objkw/_refresh", String::new()).await;

    let range = json!({"range": {"kw": {"gte": "", "lte": ""}}});
    let (search_total, count_total) = f16_router_totals(&router, "objkw", &range).await;
    eprintln!("object range [\"\",\"\"]: _search={search_total} _count={count_total} expected=1");
    assert_eq!(search_total, 1, "object range: _search total");
    assert_eq!(
        count_total, 1,
        "object range: _count must agree with _search"
    );

    let multi = json!({"multi_match": {"query": " ", "fields": ["kw"]}});
    let (search_total, count_total) = f16_router_totals(&router, "objkw", &multi).await;
    eprintln!("object multi_match: _search={search_total} _count={count_total} expected=1");
    assert_eq!(search_total, 1, "object multi_match: _search total");
    assert_eq!(
        count_total, 1,
        "object multi_match: _count must agree with _search"
    );
}

#[tokio::test]
async fn f16_literal_field_shadowing_subfield_search_and_count_agree() {
    // P1 (5th cross-review of cde2252): the mapping declares BOTH
    // `p` with a `raw` keyword sub-field under the `eraser`
    // normalizer AND a literal top-level `p.raw` keyword without a
    // normalizer. The indexer resolves the collision toward the
    // SUB-FIELD: `analyze_document` fans the parent `p` value out
    // under the path `p.raw` with the sub-field chain
    // (`document_index.rs`, `subfield_terms`), never consulting the
    // literal declaration — so `{"p":[[{}]]}` writes the `""`
    // posting under `p.raw`. The `_source` predicate resolved
    // toward the LITERAL (`source_path` returns `p.raw` itself
    // when a literal field exists, and `resolve_field` is
    // literal-first), found no `p.raw` key in the document, and
    // `_count` returned 0 where `_search` returned 1. The
    // predicate must mirror the indexer: parent key, sub-field
    // chain. The scalar case (`" Hello "` -> `"Hello"` by the
    // sub-field `trim`, verbatim under the literal) proves the
    // alignment is not limited to the empty key.
    let definition = json!({
        "settings": {"analysis": {
            "char_filter": {
                "erase_empty_object": {"type": "pattern_replace", "pattern": "^\\{\\}$", "replacement": ""}
            },
            "normalizer": {"eraser": {"type": "custom",
                "char_filter": ["erase_empty_object"], "filter": ["trim"]}}
        }},
        "mappings": {"properties": {
            "p": {"type": "keyword", "fields": {"raw": {"type": "keyword", "normalizer": "eraser"}}},
            "p.raw": {"type": "keyword"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/collide", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /collide: {created}");
    // P2 (6th cross-review of 710c89b): the fixture also carries the
    // literal key alone and both keys in one document, so the union
    // of the two writings is probed from every side — the `["",""]`
    // range then counts obj + literal-only + both (3) and the
    // `[Hello,Hello]` range counts scalar + both-parent (2).
    let bulk = concat!(
        "{\"index\":{\"_id\":\"obj-doc\"}}\n{\"p\":[[{}]]}\n",
        "{\"index\":{\"_id\":\"scalar-doc\"}}\n{\"p\":\" Hello \"}\n",
        "{\"index\":{\"_id\":\"control-doc\"}}\n{\"p\":\"zzz\"}\n",
        "{\"index\":{\"_id\":\"literal-doc\"}}\n{\"p.raw\":\"\"}\n",
        "{\"index\":{\"_id\":\"both-doc\"}}\n{\"p\":\" Hello \",\"p.raw\":\"\"}\n",
    );
    let body = send(&router, Method::POST, "/collide/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(&router, Method::POST, "/collide/_refresh", String::new()).await;

    let range = json!({"range": {"p.raw": {"gte": "", "lte": ""}}});
    let (search_total, count_total) = f16_router_totals(&router, "collide", &range).await;
    eprintln!(
        "collision range [\"\",\"\"]: _search={search_total} _count={count_total} expected=3"
    );
    assert_eq!(search_total, 3, "collision empty range: _search total");
    assert_eq!(
        count_total, 3,
        "collision empty range: _count must agree with _search"
    );

    let range = json!({"range": {"p.raw": {"gte": "Hello", "lte": "Hello"}}});
    let (search_total, count_total) = f16_router_totals(&router, "collide", &range).await;
    eprintln!(
        "collision range [Hello,Hello]: _search={search_total} _count={count_total} expected=2"
    );
    assert_eq!(search_total, 2, "collision scalar range: _search total");
    assert_eq!(
        count_total, 2,
        "collision scalar range: _count must agree with _search"
    );
}

#[tokio::test]
async fn f16_dotted_subfield_name_collision_search_and_count_agree() {
    // P1-1 (6th cross-review of 710c89b): the mapping declares `p`
    // with a keyword sub-field NAMED `a.raw` AND a literal `p.a.raw`
    // keyword. The indexer fans the parent value out under the path
    // `p.a.raw` (`{field}.{sub_name}`), so `{"p":""}` writes the `""`
    // posting there. The `_source` predicate split the queried field
    // at its LAST dot (`p.a` + `raw`), found no `p.a` parent, and
    // read only the absent literal key: `_search=1`, `_count=0` on
    // `["",""]`. The predicate must try every split point against
    // the declared sub-fields, mirroring the indexer. The fixture
    // covers the parent key alone, the literal key alone, both keys
    // in one document, on the empty range and on a scalar range.
    let definition = json!({
        "settings": {},
        "mappings": {"properties": {
            "p": {"type": "keyword", "fields": {"a.raw": {"type": "keyword"}}},
            "p.a.raw": {"type": "keyword"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/dotted", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /dotted: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"parent-empty\"}}\n{\"p\":\"\"}\n",
        "{\"index\":{\"_id\":\"literal-empty\"}}\n{\"p.a.raw\":\"\"}\n",
        "{\"index\":{\"_id\":\"both\"}}\n{\"p\":\"x\",\"p.a.raw\":\"\"}\n",
        "{\"index\":{\"_id\":\"control\"}}\n{\"p\":\"zzz\",\"p.a.raw\":\"yyy\"}\n",
        "{\"index\":{\"_id\":\"parent-hello\"}}\n{\"p\":\"Hello\"}\n",
        "{\"index\":{\"_id\":\"literal-hello\"}}\n{\"p.a.raw\":\"Hello\"}\n",
    );
    let body = send(&router, Method::POST, "/dotted/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(&router, Method::POST, "/dotted/_refresh", String::new()).await;

    let range = json!({"range": {"p.a.raw": {"gte": "", "lte": ""}}});
    let (search_total, count_total) = f16_router_totals(&router, "dotted", &range).await;
    eprintln!(
        "dotted-subfield range [\"\",\"\"]: _search={search_total} _count={count_total} expected=3"
    );
    assert_eq!(search_total, 3, "dotted empty range: _search total");
    assert_eq!(
        count_total, 3,
        "dotted empty range: _count must agree with _search"
    );

    let range = json!({"range": {"p.a.raw": {"gte": "Hello", "lte": "Hello"}}});
    let (search_total, count_total) = f16_router_totals(&router, "dotted", &range).await;
    eprintln!(
        "dotted-subfield range [Hello,Hello]: _search={search_total} _count={count_total} expected=2"
    );
    assert_eq!(search_total, 2, "dotted scalar range: _search total");
    assert_eq!(
        count_total, 2,
        "dotted scalar range: _count must agree with _search"
    );
}

#[tokio::test]
async fn f16_empty_field_name_document_search_and_count_agree() {
    // P1-2 (6th cross-review of 710c89b): `{"p":"","":"boom"}` is
    // accepted by the HTTP parse, its `_source` is retained, but
    // `analyze_document` rejects the WHOLE document
    // (`EmptyFieldName`), so it carries no posting at all. The
    // `_source` predicate synthesized the parent's `""` anyway:
    // `_search=0`, `_count=1` on `["",""]`. A document the analysis
    // refuses has no index terms on ANY field — the predicate must
    // mirror that refusal. The plain-keyword index proves the same
    // false positive without any collision (pre-existing write-side
    // retention of a retrievable but unindexed document, pinned by
    // the GET below).
    let definition = json!({
        "settings": {},
        "mappings": {"properties": {
            "p": {"type": "keyword", "fields": {"raw": {"type": "keyword"}}},
            "p.raw": {"type": "keyword"},
            "kw": {"type": "keyword"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/poisoned", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /poisoned: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"poison\"}}\n{\"p\":\"\",\"kw\":\"\",\"\":\"boom\"}\n",
        "{\"index\":{\"_id\":\"control\"}}\n{\"p\":\"\",\"kw\":\"\"}\n",
    );
    let body = send(&router, Method::POST, "/poisoned/_bulk", bulk.to_owned()).await;
    eprintln!("poisoned bulk: {body}");
    // Pre-existing write-side behaviour, classified in the PR
    // comment: the unindexable document is silently accepted
    // (`created`, no bulk error) and stays retrievable by id; only
    // its field postings are absent. This lot aligns the `_source`
    // predicates on that absence; refusing the document at write
    // time is the separate clean fix the conductor arbitrates.
    assert_eq!(body["errors"], false, "poisoned bulk acceptance: {body}");
    send(&router, Method::POST, "/poisoned/_refresh", String::new()).await;
    let fetched = send(&router, Method::GET, "/poisoned/_doc/poison", String::new()).await;
    eprintln!(
        "poisoned doc by id: found={} source={}",
        fetched["found"], fetched["_source"]
    );
    assert_eq!(
        fetched["found"], true,
        "poisoned doc stays retrievable: {fetched}"
    );

    let match_all = json!({"match_all": {}});
    let (search_total, count_total) = f16_router_totals(&router, "poisoned", &match_all).await;
    eprintln!("poisoned match_all: _search={search_total} _count={count_total} expected=2/2");
    assert_eq!(search_total, 2, "poisoned match_all: _search total");
    assert_eq!(count_total, 2, "poisoned match_all: _count total");

    let range = json!({"range": {"p.raw": {"gte": "", "lte": ""}}});
    let (search_total, count_total) = f16_router_totals(&router, "poisoned", &range).await;
    eprintln!(
        "poisoned collision range [\"\",\"\"]: _search={search_total} _count={count_total} expected=1"
    );
    assert_eq!(search_total, 1, "poisoned collision range: _search total");
    assert_eq!(
        count_total, 1,
        "poisoned collision range: _count must agree with _search"
    );

    let range = json!({"range": {"kw": {"gte": "", "lte": ""}}});
    let (search_total, count_total) = f16_router_totals(&router, "poisoned", &range).await;
    eprintln!(
        "poisoned plain range [\"\",\"\"]: _search={search_total} _count={count_total} expected=1"
    );
    assert_eq!(search_total, 1, "poisoned plain range: _search total");
    assert_eq!(
        count_total, 1,
        "poisoned plain range: _count must agree with _search"
    );
}

#[tokio::test]
async fn f16_date_literal_collision_search_and_count_agree() {
    // P1-3 (6th cross-review of 710c89b): `p` carries a keyword `raw`
    // sub-field and the literal `p.raw` is a `date`. The postings of
    // `p.raw` are the UNION of both writings, so the `_search` date
    // shortcut — which rebuilds a value from every term and applies
    // the date predicate, lexical fallback included — accepted the
    // keyword sub-field's `""` term (and a date-looking keyword
    // term) as date values: `_search=3`, `_count=1` under
    // `lte:"20000101"` while `_count` reads only the literal date
    // key. The shortcut's certificate (every term rebuilds a value
    // OF THE LITERAL FIELD) is void under the collision, so it must
    // decline and leave the `_source` predicate — the literal
    // reading `_count` applies — to answer. The plain `d` date field
    // beside it proves the shortcut still serves without collision.
    let definition = json!({
        "settings": {},
        "mappings": {"properties": {
            "p": {"type": "keyword", "fields": {"raw": {"type": "keyword"}}},
            "p.raw": {"type": "date"},
            "d": {"type": "date"}
        }}
    });
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    let created = send(&router, Method::PUT, "/datecollide", definition.to_string()).await;
    assert_eq!(created["acknowledged"], true, "PUT /datecollide: {created}");
    let bulk = concat!(
        "{\"index\":{\"_id\":\"parent-empty\"}}\n{\"p\":\"\"}\n",
        "{\"index\":{\"_id\":\"literal-out\"}}\n{\"p.raw\":\"20260101\"}\n",
        "{\"index\":{\"_id\":\"literal-in\"}}\n{\"p.raw\":\"19990101\"}\n",
        "{\"index\":{\"_id\":\"parent-date-like\"}}\n{\"p\":\"19990101\"}\n",
        "{\"index\":{\"_id\":\"plain-in\"}}\n{\"d\":\"19990101\"}\n",
        "{\"index\":{\"_id\":\"plain-out\"}}\n{\"d\":\"20260101\"}\n",
    );
    let body = send(&router, Method::POST, "/datecollide/_bulk", bulk.to_owned()).await;
    assert_eq!(body["errors"], false, "bulk failed: {body:?}");
    send(
        &router,
        Method::POST,
        "/datecollide/_refresh",
        String::new(),
    )
    .await;

    let range = json!({"range": {"p.raw": {"lte": "20000101"}}});
    let (search_total, count_total) = f16_router_totals(&router, "datecollide", &range).await;
    eprintln!("date collision lte20000101: _search={search_total} _count={count_total} expected=1");
    assert_eq!(search_total, 1, "date collision range: _search total");
    assert_eq!(
        count_total, 1,
        "date collision range: _count must agree with _search"
    );

    let range = json!({"range": {"d": {"lte": "20000101"}}});
    let (search_total, count_total) = f16_router_totals(&router, "datecollide", &range).await;
    eprintln!("date plain lte20000101: _search={search_total} _count={count_total} expected=1");
    assert_eq!(search_total, 1, "date plain range: _search total");
    assert_eq!(
        count_total, 1,
        "date plain range: _count must agree with _search"
    );
}

async fn f16_custom_index(
    router: &axum::Router,
    index: &str,
    sub: Value,
    analysis: Value,
    docs: &[Value],
) {
    let definition = json!({
        "settings": {"analysis": analysis},
        "mappings": {"properties": {"city": {"type": "text", "fields": {"raw": sub}}}}
    });
    let created = send(
        router,
        Method::PUT,
        &format!("/{index}"),
        definition.to_string(),
    )
    .await;
    assert_eq!(created["acknowledged"], true, "{created}");
    let mut ndjson = String::new();
    for (id, value) in docs.iter().enumerate() {
        ndjson.push_str(&format!(
            "{{\"index\":{{\"_id\":\"{id}\"}}}}\n{}\n",
            json!({"city": value})
        ));
    }
    let result = send(router, Method::POST, &format!("/{index}/_bulk"), ndjson).await;
    assert_eq!(result["errors"], false, "{result}");
    let refreshed = send(
        router,
        Method::POST,
        &format!("/{index}/_refresh"),
        String::new(),
    )
    .await;
    assert!(refreshed.get("error").is_none(), "{refreshed}");
}

#[tokio::test]
async fn f16_ignore_above_is_applied_per_value() {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    f16_custom_index(
        &router,
        INDEX,
        json!({"type": "keyword", "ignore_above": 5}),
        json!({}),
        &[json!(["ABCDEF", "AB"]), json!(["AB", "ABCDEF"])],
    )
    .await;
    let request = parse_search_request(&f16_aggs("city.raw", 10).to_string()).unwrap();
    for mode in [None, Some(true), Some(false)] {
        let (response, _) = f16_search(&state, &[INDEX.to_owned()], &request, mode);
        f16_assert_counts(&response, &[("AB", 2)]);
    }
}

#[tokio::test]
async fn f16_postings_threshold_for_filtered_and_whole_index_requests() {
    let indices = [INDEX.to_owned()];
    for matched in [2_047, 2_048, 2_049] {
        for filtered in [false, true] {
            let docs: Vec<_> = (0..matched + usize::from(filtered))
                .map(|n| {
                    let name = if n < matched { "DUPONT" } else { "OTHER" };
                    let cities = if n % 2 == 0 {
                        json!(["A", "B", "A"])
                    } else {
                        json!(["C", "B"])
                    };
                    (
                        format!("city-{n}"),
                        json!({"NOM": name, "COMMUNE_NAISSANCE": cities}),
                    )
                })
                .collect();
            // Recount the input documents independently of either aggregation path.
            let mut expected = BTreeMap::new();
            for (_, doc) in &docs[..matched] {
                let values: std::collections::BTreeSet<_> = doc["COMMUNE_NAISSANCE"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap().to_ascii_lowercase())
                    .collect();
                for value in values {
                    *expected.entry(value).or_insert(0u64) += 1;
                }
            }
            let expected: Vec<_> = expected
                .iter()
                .map(|(key, &count)| (key.as_str(), count))
                .collect();
            let mut body = f16_aggs("COMMUNE_NAISSANCE.raw", 10);
            if filtered {
                body["query"] = json!({"term": {"NOM.raw": "dupont"}});
            }
            let request = parse_search_request(&body.to_string()).unwrap();
            let state = build(Layout::SingleRam, &docs, &[]).await;
            for mode in [None, Some(true), Some(false)] {
                let (response, served) = f16_search(&state, &indices, &request, mode);
                let expected_served = mode.unwrap_or(true);
                assert_eq!(
                    served,
                    usize::from(expected_served),
                    "{matched} {filtered} {mode:?}"
                );
                assert_eq!(response["hits"]["total"]["value"], matched);
                f16_assert_counts(&response, &expected);
            }
        }
    }
}

#[tokio::test]
async fn f16_terms_with_hits_and_field_sort() {
    let state = build(Layout::SingleRam, &f16_city_docs(), &[]).await;
    let mut body = f16_aggs("COMMUNE_NAISSANCE.raw", 10);
    body["size"] = json!(1);
    body["sort"] = json!([{"NOM.raw": "asc"}]);
    let request = parse_search_request(&body.to_string()).unwrap();
    let (response, served) = f16_search(&state, &[INDEX.to_owned()], &request, None);
    assert_eq!(served, 0);
    assert_eq!(response["hits"]["hits"].as_array().unwrap().len(), 1);
    f16_assert_counts(&response, &[("a", 2), ("b", 2), ("c", 1)]);
}

#[tokio::test]
async fn f16_multi_index_uses_each_mapping_with_identical_ids() {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    f16_custom_index(
        &router,
        "normalized",
        json!({"type": "keyword", "normalizer": "norm"}),
        json!({"normalizer": {"norm": {"filter": ["lowercase"]}}}),
        &[json!(["A", "B"])],
    )
    .await;
    f16_custom_index(
        &router,
        "literal",
        json!({"type": "keyword"}),
        json!({}),
        &[json!(["A", "b"])],
    )
    .await;
    let request = parse_search_request(&f16_aggs("city.raw", 10).to_string()).unwrap();
    for indices in [
        ["normalized".into(), "literal".into()],
        ["literal".into(), "normalized".into()],
    ] {
        let (response, served) = f16_search(&state, &indices, &request, None);
        assert_eq!(served, 0);
        f16_assert_counts(&response, &[("A", 1), ("a", 1), ("b", 2)]);
    }
}

#[tokio::test]
async fn f16_postings_stay_outside_the_composite_memo() {
    use super::doc_values_aggs::set_memo_max_bytes_override;

    let state = build(Layout::SingleRam, &f16_city_docs(), &[]).await;
    let indices = [INDEX.to_owned()];
    let mut body = f16_aggs("COMMUNE_NAISSANCE.raw", 10);
    body["aggs"]["composite"] = json!({"composite": {
        "size": 10,
        "sources": [{"city": {"terms": {"field": "COMMUNE_NAISSANCE.raw"}}}]
    }});
    let mut request = parse_search_request(&body.to_string()).unwrap();
    request.aggs.sort_by_key(|(name, _)| name != "composite");
    let mut composite_only = request.clone();
    composite_only.aggs.retain(|(name, _)| name == "composite");
    let composite_bytes = |mut response: super::SearchResponse| {
        response
            .aggregations
            .as_mut()
            .unwrap()
            .0
            .retain(|(name, _)| name == "composite");
        serialized(response)
    };
    for budget in [None, Some(0), Some(4_096)] {
        set_memo_max_bytes_override(budget);
        let baseline = composite_bytes(run_search(&state, &indices, &composite_only));
        for _ in 0..2 {
            take_doc_values_aggs_served_for_test();
            let response = run_search(&state, &indices, &request);
            assert_eq!(take_doc_values_aggs_served_for_test(), 1);
            assert_eq!(composite_bytes(response.clone()), baseline);
            let parsed = serde_json::from_str(&serialized(response)).unwrap();
            f16_assert_counts(&parsed, &[("a", 2), ("b", 2), ("c", 1)]);
            request.aggs.reverse();
        }
        set_memo_max_bytes_override(None);
    }
}

#[tokio::test]
async fn f16_postings_read_fault_returns_http_500_without_buckets() {
    let extra = [("d00000".into(), json!({"COMMUNE_NAISSANCE": ["D", "E"]}))];
    let state = build(Layout::DiskBackedWithDeletes, &f16_city_docs(), &extra).await;
    crate::state::inject_term_read_error_for_field_for_test("COMMUNE_NAISSANCE.raw");
    let body = f16_aggs("COMMUNE_NAISSANCE.raw", 10);
    let response = super::search_with_test_instrumentation(&state, INDEX, &body.to_string());
    assert_eq!(response.status().as_u16(), 500);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let value: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(value["error"]["type"], "search_phase_execution_exception");
    assert!(value.get("aggregations").is_none(), "{value}");
}

#[tokio::test]
async fn f16_trim_and_preserve_original_use_source() {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    f16_custom_index(
        &router,
        "trimmed",
        json!({"type": "keyword", "normalizer": "trimmed"}),
        json!({"normalizer": {"trimmed": {"filter": ["trim"]}}}),
        &[json!(["  ", " B "])],
    )
    .await;
    f16_custom_index(
        &router,
        "folded",
        json!({"type": "keyword", "normalizer": "folded"}),
        json!({
            "filter": {"keep": {"type": "asciifolding", "preserve_original": true}},
            "normalizer": {"folded": {"filter": ["keep"]}}
        }),
        &[json!(["é", "B"])],
    )
    .await;
    let request = parse_search_request(&f16_aggs("city.raw", 10).to_string()).unwrap();
    for (index, expected) in [
        ("trimmed", [("", 1), ("B", 1)]),
        ("folded", [("B", 1), ("e", 1)]),
    ] {
        for mode in [None, Some(true), Some(false)] {
            let (response, served) = f16_search(&state, &[index.to_owned()], &request, mode);
            assert_eq!(served, 0, "{index} {mode:?}");
            f16_assert_counts(&response, &expected);
        }
    }
}

#[tokio::test]
async fn f16_top_level_keyword_array_counts_each_document_once() {
    let docs = [(
        "one".into(),
        json!({"SEXE": ["F", "F"], "AGE_DECES": [1, 1.0]}),
    )];
    let state = build(Layout::SingleRam, &docs, &[]).await;
    let indices = [INDEX.to_owned()];
    let request = parse_search_request(&f16_aggs("SEXE", 10).to_string()).unwrap();
    let (response, served) = f16_search(&state, &indices, &request, Some(false));
    assert_eq!(served, 0);
    f16_assert_counts(&response, &[("F", 1)]);

    let request = parse_search_request(&f16_aggs("AGE_DECES", 10).to_string()).unwrap();
    let (response, _) = f16_search(&state, &indices, &request, Some(false));
    let buckets = &response["aggregations"]["values"]["buckets"];
    assert_eq!(buckets, &json!([{"key": 1, "doc_count": 1}]));
    assert!(
        buckets[0]["key"].as_i64().is_some(),
        "keep the first key representation"
    );
}

#[tokio::test]
async fn f16_cancel_inside_range_terms_and_then_replay() {
    use std::{cell::Cell, rc::Rc};
    use surch_types::execution::{test_checkpoints, CancelCause, ExecutionContext, Stage};

    // The observer runs after a successful poll. Give the term enumeration
    // enough entries to reach its next poll and discard the terms collected.
    let other: Vec<_> = (0..1_025).map(|n| format!("z{n:04}")).collect();
    let mut docs = vec![("many".into(), json!({"COMMUNE_NAISSANCE": other}))];
    docs.extend(f16_city_docs());
    let dead = [("d00000".into(), json!({"COMMUNE_NAISSANCE": ["A", "D"]}))];
    let state = build(Layout::SingleRamWithDeletes, &docs, &dead).await;
    let indices = [INDEX.to_owned()];
    let mut body = f16_aggs("COMMUNE_NAISSANCE.raw", 3);
    body["aggs"].as_object_mut().unwrap().remove("distinct");
    let request = parse_search_request(&body.to_string()).unwrap();

    // Healthy enumeration reaches past the second Expansion poll
    // (offset 1024), so a cancellation at the first poll is discarded
    // by the NEXT poll inside `range_terms` itself.
    let healthy_terms = state.with_search_reader(INDEX, |reader| {
        reader
            .expect("index reader")
            .document_index_for_test()
            .range_terms(
                "COMMUNE_NAISSANCE.raw",
                std::ops::Bound::Unbounded,
                std::ops::Bound::Unbounded,
            )
    });
    assert!(
        healthy_terms.len() > 1_024,
        "healthy enumeration must reach the second poll: {} terms",
        healthy_terms.len()
    );

    for cause in [CancelCause::ClientDisconnected, CancelCause::QueryTimeout] {
        let context = ExecutionContext::cancellable();
        let saw_expansion = Rc::new(Cell::new(false));
        let observed_expansion = Rc::clone(&saw_expansion);
        let mut aggregation_started = false;
        take_doc_values_aggs_served_for_test();
        let result = test_checkpoints::observe(
            move |stage, token| {
                if stage == Stage::Aggregation {
                    aggregation_started = true;
                }
                if stage == Stage::Expansion && aggregation_started {
                    observed_expansion.set(true);
                    assert!(token.cancel(cause));
                }
            },
            || super::run_search_with_context(&state, &indices, &request, Some(&context)),
        );
        assert!(
            saw_expansion.get(),
            "the aggregation must enter range_terms"
        );
        // Direct source observation (lot 3 re-review D5): call
        // `range_terms` itself under the same witness — the returned
        // list, not the partial response shape, is the proof. Healthy
        // it returns every term (asserted above); cancelled
        // mid-enumeration it returns `[]`, discarded at the next poll.
        let direct_context = ExecutionContext::cancellable();
        let direct_token = direct_context.clone();
        let direct_seen = Rc::new(Cell::new(false));
        let direct_flag = Rc::clone(&direct_seen);
        let direct_terms = test_checkpoints::observe(
            move |stage, _| {
                if stage == Stage::Expansion {
                    direct_flag.set(true);
                    assert!(direct_token.cancel(cause));
                }
            },
            || {
                state.with_search_reader(INDEX, |reader| {
                    direct_context.enter(|| {
                        reader
                            .expect("index reader")
                            .document_index_for_test()
                            .range_terms(
                                "COMMUNE_NAISSANCE.raw",
                                std::ops::Bound::Unbounded,
                                std::ops::Bound::Unbounded,
                            )
                    })
                })
            },
        );
        assert!(
            direct_seen.get(),
            "the direct call must enter the enumeration"
        );
        assert!(
            direct_terms.is_empty(),
            "range_terms must return [] under cancellation, got {} terms",
            direct_terms.len()
        );
        // Design revision D5: the last checkpoint now arbitrates
        // before `record_served`, so a cancelled finalization serves
        // nothing (served = 0 below, exact replay at the end).
        assert_eq!(
            take_doc_values_aggs_served_for_test(),
            0,
            "a cancelled finalization is not served"
        );
        match cause {
            CancelCause::ClientDisconnected => assert!(result.is_err()),
            CancelCause::QueryTimeout => {
                let response =
                    serde_json::to_value(result.expect("partial timeout response")).unwrap();
                assert_eq!(response["timed_out"], true);
                assert_eq!(response["aggregations"]["values"]["buckets"], json!([]));
            }
            _ => unreachable!(),
        }
    }

    let (response, served) = f16_search(&state, &indices, &request, None);
    assert_eq!(served, 1);
    assert_eq!(
        response["aggregations"]["values"]["buckets"],
        json!([
            {"key": "a", "doc_count": 2}, {"key": "b", "doc_count": 2}, {"key": "c", "doc_count": 1}
        ])
    );
    assert_eq!(
        response["aggregations"]["values"]["sum_other_doc_count"],
        1_025
    );
}

#[tokio::test]
async fn f16_norms_after_purged_merge_require_postings() {
    let state = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    f16_custom_index(
        &router,
        INDEX,
        json!({"type": "keyword", "norms": true}),
        json!({}),
        &[json!(["A", "B"]), json!("DEAD")],
    )
    .await;
    state.set_merge_fanin_override(INDEX, 0);
    state.set_merge_max_docs_override(INDEX, None);
    state.set_flush_budget_bytes_override(INDEX, Some(1));
    state.delete_document(INDEX, "1");
    state.refresh_index(INDEX).unwrap();
    assert_eq!(state.index_segment_count(INDEX), 1);
    state.set_merge_fanin_override(INDEX, 2);
    state.index_document(INDEX, "empty", json!({"city": [""]}));
    state.refresh_index(INDEX).unwrap();
    assert_eq!(state.index_segment_count(INDEX), 1, "segments must merge");
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.expect("index reader");
        assert_eq!(reader.index_live_doc_count(), 2);
        let stats = reader
            .field_scoring_stats("city.raw")
            .expect("merged field stats");
        assert_eq!(stats.doc_count, 2);
        // Postings completion: the purged merge recomputes the stats
        // from the surviving postings, which now include the "" term —
        // 3 terms over 2 documents, so the counts alone no longer
        // (falsely) certify single-valuedness; `every_value` below
        // still requires Postings.
        assert_eq!(stats.avg_doc_len, 1.5, "merged stats count the empty term");
        assert_eq!(
            reader.every_value("city.raw"),
            crate::state::EveryValue::Postings
        );
    });

    let request = parse_search_request(&f16_aggs("city.raw", 10).to_string()).unwrap();
    for mode in [None, Some(true), Some(false)] {
        let (response, served) = f16_search(&state, &[INDEX.to_owned()], &request, mode);
        assert_eq!(served, usize::from(mode != Some(false)));
        // Postings completion: "" counts in every mode now (see
        // `f16_empty_string_city_value_counts_empty_key_on_all_paths`).
        f16_assert_counts(&response, &[("", 1), ("A", 1), ("B", 1)]);
    }
}

const F16_PARENT: &str = "COMMUNE_NAISSANCE";
const F16_RAW: &str = "COMMUNE_NAISSANCE.raw";

fn f16_sealed_segments(state: &AppState) -> Vec<(u32, u32)> {
    state.with_search_reader(INDEX, |reader| {
        reader
            .expect("index reader")
            .document_index_for_test()
            .sealed_segment_sizes()
    })
}

fn f16_assert_unknown_value_kinds(state: &AppState) {
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.expect("index reader");
        assert!(reader.value_kinds_unknown_for_test());
        assert_eq!(reader.every_value(F16_RAW), EveryValue::Postings);
    });
}

fn f16_assert_misleading_counters(state: &AppState, terms: [&str; 3]) {
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.expect("index reader");
        assert!(
            !reader.has_unpurged_dead(),
            "a purge would repair the counters"
        );
        let index = reader.document_index_for_test();

        let sub = index.field_stats_segments(F16_RAW);
        assert_eq!(sub.len(), 1);
        assert_eq!((sub[0].1.doc_count, sub[0].1.total_terms), (1, 1));
        assert!(sub[0].1.doc_len_dense().is_empty());

        let parent = index.field_stats_segments(F16_PARENT);
        assert_eq!(parent.len(), 1);
        assert_eq!(parent[0].1.doc_count, 1);

        let postings = index.term_doc_freqs(F16_RAW).expect("postings");
        assert_eq!(postings, terms.map(|term| (term.to_owned(), 1)));
    });
}

#[tokio::test]
async fn f16_pre_l7_value_kinds_survive_commit_merge_and_reopen() {
    let root = crate::test_scratch::Scratch::new("f16-pre-l7");
    {
        let state = AppState::open_with_data_dir(&root).expect("data directory opens");
        let router = app_router_with_state(AppRouterState {
            app: state.clone(),
            ..Default::default()
        });
        let created = send(
            &router,
            Method::PUT,
            &format!("/{INDEX}"),
            definition_refreshed_on_read(),
        )
        .await;
        assert_eq!(created["acknowledged"], true, "PUT /{INDEX}: {created}");
        state.set_merge_fanin_override(INDEX, 0);
        state.index_document(INDEX, "f16-1", json!({F16_PARENT: ["Paris", "Lyon"]}));
        assert_eq!(state.make_pre_l7_for_test(INDEX, F16_RAW), 1);
        state.refresh_index(INDEX).expect("commit pre-L7 segment");
    }

    {
        let state = AppState::open_with_data_dir(&root).expect("pre-L7 index reopens");
        state.set_merge_fanin_override(INDEX, 0);
        f16_assert_unknown_value_kinds(&state);

        state.index_document(INDEX, "f16-2", json!({F16_PARENT: "--"}));
        state.refresh_index(INDEX).expect("seal second segment");
        assert_eq!(f16_sealed_segments(&state), [(1, 0), (1, 0)]);

        state.set_merge_max_docs_override(INDEX, None);
        state.set_merge_floor_docs_override(INDEX, 4096);
        state.set_merge_fanin_override(INDEX, 2);
        assert!(state.wait_for_merges(INDEX, std::time::Duration::from_secs(30)));
        assert_eq!(f16_sealed_segments(&state), [(2, 0)]);
        state.refresh_index(INDEX).expect("commit merged segment");
    }

    let state = AppState::open_with_data_dir(&root).expect("merged index reopens");
    assert_eq!(f16_sealed_segments(&state), [(2, 0)]);
    f16_assert_misleading_counters(&state, ["  ", "lyon", "paris"]);
    f16_assert_unknown_value_kinds(&state);

    let indices = [INDEX.to_owned()];
    let request = parse_search_request(&f16_aggs(F16_RAW, 10).to_string()).unwrap();
    for mode in [None, Some(false), Some(true)] {
        let (response, served) = f16_search(&state, &indices, &request, mode);
        assert_eq!(served, usize::from(mode != Some(false)), "{mode:?}");
        assert_eq!(response["hits"]["total"]["value"], 2);
        f16_assert_counts(&response, &[("  ", 1), ("lyon", 1), ("paris", 1)]);
    }
}

fn f16_measured(state: &AppState, request: &super::SearchRequest) -> (Value, usize, u64) {
    use surch_index::postings::PostingsDecodeWork;

    let indices = [INDEX.to_owned()];
    let ((response, served), work) =
        PostingsDecodeWork::measure(|| f16_search(state, &indices, request, None));
    (response, served, work.postings)
}

/// One group of documents per size, selected by a filter. The second request
/// on the city must decode no more postings than one on a single-valued field.
async fn f16_check_filtered_route(sizes: &[usize]) {
    let mut docs = Vec::new();
    for &size in sizes {
        for n in 0..size {
            let cities = if n % 2 == 0 {
                json!(["A", "B", "A"])
            } else {
                json!(["C", "B"])
            };
            let name = format!("g{size}");
            let source = json!({"NOM": name, "PRENOM": "JEAN", "COMMUNE_NAISSANCE": cities});
            docs.push((format!("g{size}-{n}"), source));
        }
    }
    for layout in [Layout::SingleRam, Layout::DiskMultiSegment] {
        let state = build(layout, &docs, &[]).await;
        for &size in sizes {
            let request = |field: &str| {
                let mut body = f16_aggs(field, 10);
                body["query"] = json!({"term": {"NOM.raw": format!("g{size}")}});
                parse_search_request(&body.to_string()).unwrap()
            };
            let (_, _, baseline) = f16_measured(&state, &request("PRENOM.raw"));
            let count = size as u64;
            let mut expected = vec![("a", count.div_ceil(2)), ("b", count)];
            if count > 1 {
                expected.push(("c", count / 2));
            }
            for repeated in [false, true] {
                let label = format!("{layout:?} {size} repeated={repeated}");
                let (response, served, decoded) =
                    f16_measured(&state, &request("COMMUNE_NAISSANCE.raw"));
                assert_eq!(served, 1, "{label}");
                assert_eq!(response["hits"]["total"]["value"], count, "{label}");
                f16_assert_counts(&response, &expected);
                assert!(
                    !repeated || decoded <= baseline,
                    "{label}: {decoded} > {baseline}"
                );
            }
        }
    }
}

#[tokio::test]
async fn f16_small_filtered_requests_are_served_from_lists() {
    f16_check_filtered_route(&[1, 2, 1_980, 2_047, 2_048]).await;
}

#[tokio::test]
async fn f16_large_filtered_requests_are_served_from_lists() {
    f16_check_filtered_route(&[2_049, 4_096]).await;
}

fn f16_filtered_aggs(field: &str, name: &str, size: usize) -> Value {
    let mut body = f16_aggs(field, size);
    body["query"] = json!({"term": {"NOM.raw": name}});
    body
}

#[tokio::test]
async fn f16_lists_match_a_recount_on_every_layout() {
    use super::doc_values_aggs::set_list_build_max_docs_for_test;

    let mut city_terms = vec![
        ("Paris".to_owned(), "paris".to_owned()),
        ("Saint-Étienne".to_owned(), "saint etienne".to_owned()),
        ("SAINT ETIENNE".to_owned(), "saint etienne".to_owned()),
        ("--".to_owned(), "  ".to_owned()),
    ];
    city_terms.extend((0..40).map(|n| (format!("VILLE {n}"), format!("ville {n}"))));
    let normalized: BTreeMap<_, _> = city_terms
        .iter()
        .map(|(city, term)| (city.as_str(), term.as_str()))
        .collect();
    let group = |n| match n {
        0..499 => "small",
        499..2_999 => "large",
        _ => "one",
    };
    let mut seed = 0x11c0_2026_1115_0001_u64;
    let docs: Vec<_> = (0..3_000)
        .map(|n| {
            let mut source = json!({"NOM": group(n)});
            if n % 5 == 0 {
                match n / 5 % 3 {
                    0 => source["COMMUNE_NAISSANCE"] = Value::Null,
                    1 => source["COMMUNE_NAISSANCE"] = json!([]),
                    _ => {}
                }
            } else {
                let cities: Vec<_> = (0..n % 5)
                    .map(|at| {
                        if at != 2 {
                            seed ^= seed << 13;
                            seed ^= seed >> 7;
                            seed ^= seed << 17;
                        }
                        &city_terms[seed as usize % city_terms.len()].0
                    })
                    .collect();
                source["COMMUNE_NAISSANCE"] = json!(cities);
            }
            (format!("d{n:05}"), source)
        })
        .collect();

    let indices = [INDEX.to_owned()];
    let check = |state: &AppState, live: &BTreeMap<String, Value>, stage| {
        for name in ["small", "large", "one"] {
            let mut expected = BTreeMap::new();
            let mut total = 0;
            for source in live.values().filter(|source| source["NOM"] == name) {
                total += 1;
                if let Some(cities) = source["COMMUNE_NAISSANCE"].as_array() {
                    let unique: std::collections::BTreeSet<_> = cities
                        .iter()
                        .map(|city| normalized[city.as_str().unwrap()])
                        .collect();
                    for city in unique {
                        *expected.entry(city).or_insert(0) += 1;
                    }
                }
            }
            // General at limit 0 for small selections, postings at limit 0
            // for wide selections, then warm the lists in automatic mode.
            let (limit, mode, served) = match stage {
                0 => (Some(0), None, usize::from(total > 2_048)),
                1 => (Some(0), Some(true), 1),
                _ => (None, None, 1),
            };
            let req =
                parse_search_request(&f16_filtered_aggs(F16_RAW, name, 100).to_string()).unwrap();
            set_list_build_max_docs_for_test(limit);
            let (response, actual_served) = f16_search(state, &indices, &req, mode);
            set_list_build_max_docs_for_test(None);
            assert_eq!(actual_served, served, "{name}, stage {stage}");
            assert_eq!(response["hits"]["total"]["value"], total);
            f16_assert_counts(&response, &expected.into_iter().collect::<Vec<_>>());
        }
    };

    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        let mut live: BTreeMap<_, _> = docs.iter().cloned().collect();
        if matches!(
            layout,
            Layout::SingleRamWithDeletes | Layout::DiskBackedWithDeletes
        ) {
            for id in ["d00000", "d00001", "d00017", "d00100", "d00333"] {
                live.remove(id);
            }
        }
        for stage in 0..=2 {
            check(&state, &live, stage);
        }
        let router = app_router_with_state(AppRouterState {
            app: state.clone(),
            ..Default::default()
        });
        let mut ndjson = String::new();
        for n in 490..510 {
            let id = format!("d{n:05}");
            let source = json!({"NOM": group(n), "COMMUNE_NAISSANCE": ["--", "Paris", "Paris"]});
            ndjson.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n"));
            live.insert(id, source);
        }
        for n in 510..530 {
            let id = format!("d{n:05}");
            ndjson.push_str(&format!("{{\"delete\":{{\"_id\":\"{id}\"}}}}\n"));
            live.remove(&id);
        }
        let response = send(&router, Method::POST, &format!("/{INDEX}/_bulk"), ndjson).await;
        assert_eq!(response["errors"], false);
        send(
            &router,
            Method::POST,
            &format!("/{INDEX}/_refresh"),
            String::new(),
        )
        .await;
        check(&state, &live, 3);
    }
}

#[tokio::test]
async fn f16_cancelled_requests_store_no_partial_list() {
    use surch_types::execution::{test_checkpoints, CancelCause, ExecutionContext, Stage};

    let indices = [INDEX.to_owned()];
    let request =
        parse_search_request(&f16_filtered_aggs(F16_RAW, "dupont", 10).to_string()).unwrap();
    for cause in [CancelCause::ClientDisconnected, CancelCause::QueryTimeout] {
        for checkpoint in 1.. {
            let state = build(Layout::DiskMultiSegment, &f16_city_docs(), &[]).await;
            let context = ExecutionContext::cancellable();
            let mut polls = 0;
            let result = test_checkpoints::observe(
                move |stage, token| {
                    if stage == Stage::Aggregation {
                        polls += 1;
                        if polls == checkpoint {
                            assert!(token.cancel(cause));
                        }
                    }
                },
                || super::run_search_with_context(&state, &indices, &request, Some(&context)),
            );
            let cancelled = match cause {
                CancelCause::ClientDisconnected => result.is_err(),
                CancelCause::QueryTimeout => result.unwrap().timed_out,
                _ => unreachable!(),
            };
            let (response, served) = f16_search(&state, &indices, &request, None);
            assert_eq!(served, 1, "checkpoint {checkpoint}");
            f16_assert_counts(&response, &[("a", 2), ("b", 2), ("c", 1)]);
            if !cancelled {
                assert!(checkpoint > 1);
                break;
            }
        }
    }
}

#[tokio::test]
async fn f16_list_faults_answer_500_then_recover() {
    let body = f16_filtered_aggs(F16_RAW, "dupont", 10);
    let request = parse_search_request(&body.to_string()).unwrap();
    for postings_fault in [true, false] {
        let state = build(Layout::SingleRam, &f16_city_docs(), &[]).await;
        if postings_fault {
            crate::state::inject_term_read_error_for_field_for_test(F16_RAW);
        } else {
            assert!(state.corrupt_subfield_code_for_test(INDEX, F16_RAW, 0, 9_999));
        }
        let response = super::search_with_test_instrumentation(&state, INDEX, &body.to_string());
        assert_eq!(response.status().as_u16(), 500);
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let value: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(value["error"]["type"], "search_phase_execution_exception");
        assert!(value.get("aggregations").is_none(), "{value}");
        if !postings_fault {
            assert!(state.corrupt_subfield_code_for_test(INDEX, F16_RAW, 0, 1));
        }
        let (response, served) = f16_search(&state, &[INDEX.to_owned()], &request, None);
        assert_eq!(served, 1);
        f16_assert_counts(&response, &[("a", 2), ("b", 2), ("c", 1)]);
    }
}

#[tokio::test]
async fn f16_one_field_without_a_list_decides_the_route() {
    use super::doc_values_aggs::set_list_build_max_docs_for_test;

    for size in [2_048, 2_049] {
        let docs: Vec<_> = (0..size).map(|n| {
            (format!("city-{n}"), json!({
                "NOM": "DUPONT", "COMMUNE_NAISSANCE": ["A", "B"], "COMMUNE_DECES": ["C", "D"]
            }))
        }).collect();
        let state = build(Layout::SingleRam, &docs, &[]).await;
        let mut body = f16_filtered_aggs(F16_RAW, "dupont", 10);
        let request = parse_search_request(&body.to_string()).unwrap();
        let indices = [INDEX.to_owned()];
        assert_eq!(f16_search(&state, &indices, &request, None).1, 1);
        body["aggs"]["death"] = json!({"terms": {"field": "COMMUNE_DECES.raw"}});
        let request = parse_search_request(&body.to_string()).unwrap();
        let (expected, _) = f16_search(&state, &indices, &request, Some(false));

        set_list_build_max_docs_for_test(Some(0));
        let (response, served) = f16_search(&state, &indices, &request, None);
        set_list_build_max_docs_for_test(None);
        assert_eq!(served, usize::from(size > 2_048));
        assert_eq!(response, expected);
        assert_eq!(f16_search(&state, &indices, &request, None), (expected, 1));
    }
}

#[tokio::test]
async fn f16_small_requests_mixing_aggregations() {
    let mut docs = f16_city_docs();
    for (_, source) in &mut docs {
        source["SEXE"] = json!("M");
    }
    let state = build(Layout::SingleRam, &docs, &[]).await;
    let mut body = f16_filtered_aggs(F16_RAW, "dupont", 10);
    body["aggs"]["extra"] =
        json!({"composite": {"sources": [{"city": {"terms": {"field": F16_RAW}}}]}});
    let (general, fast, served) = both_paths(&state, &body);
    assert!(served);
    assert_eq!(general, fast);
    let request = parse_search_request(&body.to_string()).unwrap();
    assert_eq!(f16_search(&state, &[INDEX.to_owned()], &request, None).1, 1);

    body["aggs"]["extra"] = json!({"terms": {"field": "SEXE"}});
    let request = parse_search_request(&body.to_string()).unwrap();
    let indices = [INDEX.to_owned()];
    let (expected, _) = f16_search(&state, &indices, &request, Some(false));
    assert_eq!(f16_search(&state, &indices, &request, None), (expected, 0));
}

#[tokio::test]
async fn f16_min_score_applies_after_the_route() {
    let docs: Vec<_> = (0..2_060)
        .map(|n| {
            let first_name = if n < 2_040 { "JEAN" } else { "MARIE" };
            (
                format!("city-{n}"),
                json!({
                    "NOM": "DUPONT", "PRENOM": first_name, "COMMUNE_NAISSANCE": ["A", "B"]
                }),
            )
        })
        .collect();
    let indices = [INDEX.to_owned()];
    let mut body = f16_aggs(F16_RAW, 10);
    for must in [
        json!({"term": {"NOM.raw": "dupont"}}),
        json!({"match_all": {}}),
    ] {
        let state = build(Layout::DiskMultiSegment, &docs, &[]).await;
        body["query"] = json!({"bool": {
            "must": [must],
            "should": [{"match": {"PRENOM": {"query": "jean", "boost": 100000}}}]
        }});
        for (min_score, total) in [(5.0, 2_040), (1e9, 0)] {
            body["min_score"] = json!(min_score);
            let request = parse_search_request(&body.to_string()).unwrap();
            let (expected, _) = f16_search(&state, &indices, &request, Some(false));
            assert_eq!(expected["hits"]["total"]["value"], total);
            assert_eq!(f16_search(&state, &indices, &request, None), (expected, 1));
        }
    }
}

#[tokio::test]
async fn f16_only_multivalued_fields_build_a_list() {
    let mut docs = f16_city_docs();
    for (_, source) in &mut docs {
        source["PRENOM"] = json!("JEAN");
    }
    let state = build(Layout::SingleRam, &docs, &[]).await;
    let bytes = || {
        state.with_search_reader(INDEX, |reader| {
            surch_index::memory::document_index_memory_usage(
                reader.unwrap().document_index_for_test(),
            )
            .subfield_values_bytes
        })
    };
    let before = bytes();
    for (field, expected) in [
        ("PRENOM.raw", &[("jean", 3)][..]),
        (F16_RAW, &[("a", 2), ("b", 2), ("c", 1)]),
    ] {
        let request =
            parse_search_request(&f16_filtered_aggs(field, "dupont", 10).to_string()).unwrap();
        let (response, served) = f16_search(&state, &[INDEX.to_owned()], &request, None);
        assert_eq!(served, 1);
        f16_assert_counts(&response, expected);
        if field == F16_RAW {
            assert!(bytes() > before);
        } else {
            assert_eq!(bytes(), before);
        }
    }
}
