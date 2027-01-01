//! MVP L1b guard: no query shape deces-backend's `buildRequest.ts` can emit
//! reaches the `_source` full scan (`full_scan_documents`, counted per
//! thread), and every shape returns exactly the brute-force match set.
//!
//! The bodies are built by a Rust port of `buildRequest.ts` / `queries.ts`
//! (matchID `packages/deces-backend/src`, functions named alike) fed with
//! synthetic inputs: simple `q` search, `id` lookup (`_msearch`), advanced
//! search (fuzzy and exact), the adaptive link block and the advanced block
//! (link `_msearch` chunks, `track_total_hits: false`), and the `/agg`
//! shapes (terms, date_histogram, composite + cardinality, `after`). The
//! index is created through `PUT /deces` with the real `deces_index.yml`
//! definition (`tests/matchid_compat/deces/mapping_real.json`, lot L2):
//! custom `norm` analyzer and normalizer with the `alphanum`
//! `pattern_replace` char filter, `DATE_*` text fields on the default
//! `standard` analyzer with `index_prefixes{4,6}`.
//!
//! Each shape runs on three layouts (single RAM segment, multi-segment,
//! disk-backed postings), through `_search` and `_msearch`, and its match
//! set is compared with `query_matches` over every stored document.

use std::collections::{BTreeMap, BTreeSet};

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request},
};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::{
    parse_search_request, prefix_field_matches, query_matches, run_search,
    set_exact_bool_topk_disabled_for_test, set_exact_prefix_topk_disabled_for_test,
    set_field_sort_topk_disabled_for_test, set_keyword_sort_topk_disabled_for_test,
    set_streaming_terms_disabled_for_test, set_term_scan_source_check_max_for_test,
    take_exact_bool_topk_served_for_test, take_exact_prefix_topk_served_for_test,
    take_field_sort_topk_served_for_test, take_full_scan_fallbacks_for_test,
    take_keyword_sort_topk_served_for_test, MatchOperator, SearchQuery,
};
use crate::{
    app_router_with_state,
    state::{
        arm_terms_ready_transitions_for_test, inject_prefix_read_error_for_test,
        inject_term_read_error_for_field_for_test, inject_term_read_error_for_test,
        prefix_is_exact, take_exact_prefix_constructions_for_test, take_fuzzy_expansions_for_test,
        AppState,
    },
    AppRouterState,
};

// ---------------------------------------------------------------------------
// Fixture: real deces mapping + synthetic corpus.
// ---------------------------------------------------------------------------

/// matchID `deces_index.yml` as ES receives it (provenance in
/// `tests/matchid_compat/deces/README.md`).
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

const NOMS: &[&str] = &[
    "DUPONT", "DUPOND", "DURAND", "MARTIN", "MATRIN", "BERNARD", "PETIT", "LEROY", "MOREAU",
];
const PRENOMS: &[&str] = &[
    "JEAN PIERRE",
    "JEAN",
    "MARIE LOUISE",
    "MARIE",
    "PIERRE",
    "LOUIS",
    "ANNE",
];
const COMMUNES: &[(&str, &str, &str, f64, f64)] = &[
    ("Paris", "75056", "75", 48.8566, 2.3522),
    ("Lyon", "69123", "69", 45.7640, 4.8357),
    ("Marseille", "13055", "13", 43.2965, 5.3698),
    ("Saint-Etienne", "42218", "42", 45.4397, 4.3872),
];

struct Rng(u64);
impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n.max(1) as u64) as usize
    }
}

fn corpus(total: usize) -> Vec<(String, Value)> {
    let mut rng = Rng(0x5eed_1b0b_2026_1115);
    (0..total)
        .map(|n| {
            let nom = NOMS[rng.below(NOMS.len())];
            let prenoms = PRENOMS[rng.below(PRENOMS.len())];
            let prenom = prenoms.split(' ').next().unwrap_or(prenoms);
            let birth_year = 1900 + rng.below(91);
            let birth = format!(
                "{birth_year}{:02}{:02}",
                1 + rng.below(12),
                1 + rng.below(28)
            );
            let age = 20 + rng.below(80);
            let death = format!(
                "{}{:02}{:02}",
                birth_year + age,
                1 + rng.below(12),
                1 + rng.below(28)
            );
            let (commune_n, insee_n, dep_n, lat_n, lon_n) = COMMUNES[rng.below(COMMUNES.len())];
            let (commune_d, insee_d, dep_d, lat_d, lon_d) = COMMUNES[rng.below(COMMUNES.len())];
            let jitter = |rng: &mut Rng| (rng.below(2000) as f64 - 1000.0) / 100_000.0;
            let uid = format!("uid{n:05}");
            // Same RNG draw order as before: birth lat, birth lon, death lat, death lon.
            let (gn_lat, gn_lon) = (lat_n + jitter(&mut rng), lon_n + jitter(&mut rng));
            let (gd_lat, gd_lon) = (lat_d + jitter(&mut rng), lon_d + jitter(&mut rng));
            // matchID dataprep writes geopoint_2d as WKT `POINT (lon lat)`.
            let geopoint_deces = format!("POINT ({gd_lon} {gd_lat})");
            let source = json!({
                "UID": uid,
                "SOURCE": format!("deces-{}-m{:02}", birth_year + age, 1 + n % 12),
                "SOURCE_LINE": n,
                "NOM": nom,
                "PRENOM": prenom,
                "PRENOMS": prenoms,
                "PRENOMS_NOM": format!("{prenoms} {nom}"),
                "PRENOM_NOM": format!("{prenom} {nom}"),
                "SEXE": if n % 2 == 0 { "M" } else { "F" },
                "DATE_NAISSANCE": birth,
                "DATE_NAISSANCE_NORM": birth,
                "COMMUNE_NAISSANCE": commune_n,
                "CODE_INSEE_NAISSANCE": insee_n,
                "CODE_POSTAL_NAISSANCE": format!("{dep_n}000"),
                "CODE_INSEE_NAISSANCE_HISTORIQUE": [insee_n, format!("{dep_n}999")],
                "DEPARTEMENT_NAISSANCE": dep_n,
                "PAYS_NAISSANCE": "France",
                // Object shape on one field, and on the other the WKT
                // `POINT (lon lat)` string matchID dataprep really writes.
                "GEOPOINT_NAISSANCE": {"lat": gn_lat, "lon": gn_lon},
                "GEOPOINT_DECES": geopoint_deces,
                "DATE_DECES": death,
                "DATE_DECES_NORM": death,
                "AGE_DECES": age,
                "COMMUNE_DECES": commune_d,
                "CODE_INSEE_DECES": insee_d,
                "CODE_POSTAL_DECES": format!("{dep_d}000"),
                "CODE_INSEE_DECES_HISTORIQUE": insee_d,
                "DEPARTEMENT_DECES": dep_d,
                "PAYS_DECES": "France",
            });
            (uid, source)
        })
        .collect()
}

#[derive(Clone, Copy, Debug)]
enum Layout {
    SingleRam,
    MultiSegment,
    DiskBacked,
}

const INDEX: &str = "deces";

async fn send(router: &axum::Router, method: Method, uri: &str, body: String) -> Value {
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

async fn build(layout: Layout, docs: &[(String, Value)]) -> (axum::Router, AppState) {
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
    match layout {
        Layout::SingleRam => state.set_flush_budget_bytes_override(INDEX, None),
        Layout::MultiSegment => state.set_flush_budget_bytes_override(INDEX, Some(1)),
        Layout::DiskBacked => {
            state.set_flush_budget_bytes_override(INDEX, None);
            state.set_postings_disk_enabled(INDEX, true);
        }
    }
    for chunk in docs.chunks(docs.len().div_ceil(5).max(1)) {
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
    match layout {
        Layout::SingleRam => assert_eq!(state.index_segment_count(INDEX), 1),
        Layout::MultiSegment => assert!(state.index_segment_count(INDEX) > 1),
        Layout::DiskBacked => assert!(state.index_disk_postings_bytes(INDEX).unwrap_or(0) > 0),
    }
    (router, state)
}

// ---------------------------------------------------------------------------
// Port of `queries.ts` (same names, same shapes).
// ---------------------------------------------------------------------------

fn prefix_query(field: &str, value: &str) -> Value {
    json!({"prefix": {field: value}})
}

fn match_query(field: &str, value: Value) -> Value {
    json!({"match": {field: value}})
}

/// `fuzzy`: `Value::Bool(false)` for the exact form, otherwise the
/// `fuzziness` value (`"auto"` or an edit count).
fn fuzzy_term_query(field: &str, value: &str, fuzzy: Value) -> Value {
    if fuzzy == Value::Bool(false) {
        match_query(field, json!(value))
    } else {
        json!({"match": {field: {"query": value, "fuzziness": fuzzy}}})
    }
}

fn fuzzy_should_term_query(field: &str, value: &str, fuzzy: bool) -> Value {
    if fuzzy {
        json!({"bool": {
            "must": [{"match": {field: {"query": value, "fuzziness": "auto"}}}],
            "should": [{"match": {format!("{field}.raw"): value}}]
        }})
    } else {
        match_query(&format!("{field}.raw"), json!(value))
    }
}

fn first_name_query(fields: [&str; 2], value: &str, fuzzy: bool) -> Value {
    if fuzzy {
        json!({"bool": {
            "must": [{"match": {fields[1]: {"query": value, "fuzziness": "auto"}}}],
            "should": [
                {"match": {fields[0]: {"query": value, "boost": 4}}},
                {"match": {fields[0]: {"query": value, "fuzziness": "auto", "boost": 2}}},
                {"match": {fields[1]: value}}
            ]
        }})
    } else {
        match_query(fields[0], json!(value))
    }
}

#[derive(Clone, Default)]
struct Name {
    first: Option<&'static str>,
    last: Option<&'static str>,
    legal: Option<&'static str>,
}

fn name_query(value: &Name, fuzzy: bool, must: bool) -> Value {
    let both = value.first.is_some() && value.last.is_some();
    let min_should: i64 = (if both { 2 } else { 1 }) - i64::from(!must);
    if fuzzy {
        let mut first_should = Vec::new();
        if let Some(first) = value.first {
            first_should.push(first_name_query(["PRENOM", "PRENOMS"], first, true));
        }
        if let Some(last) = value.last {
            first_should.push(fuzzy_should_term_query("NOM", last, true));
        }
        if let Some(legal) = value.legal {
            first_should.push(fuzzy_should_term_query("NOM", legal, true));
        }
        let mut should = vec![json!({"bool": {
            "should": first_should, "minimum_should_match": min_should, "boost": 2
        }})];
        if let (Some(first), Some(last)) = (value.first, value.last) {
            should.push(json!({"bool": {
                "should": [
                    first_name_query(["PRENOM", "PRENOMS"], last, true),
                    fuzzy_should_term_query("NOM", first, true)
                ],
                "minimum_should_match": min_should,
                "boost": 0.5
            }}));
        }
        json!({"bool": {"minimum_should_match": 1, "should": should}})
    } else {
        let mut should = Vec::new();
        if let Some(first) = value.first {
            should.push(match_query("PRENOM", json!(first)));
        }
        if let Some(last) = value.last {
            should.push(match_query("NOM", json!(last)));
        }
        if let Some(legal) = value.legal {
            should.push(match_query("NOM", json!(legal)));
        }
        json!({"bool": {"minimum_should_match": min_should, "should": should}})
    }
}

#[tokio::test]
async fn nested_should_counts_direct_clauses_after_fuzzy_expansion() {
    let name = name_query(
        &Name {
            first: Some("zulvex"),
            last: Some("qqqqqq"),
            legal: Some("xxxxxx"),
        },
        true,
        true,
    );
    let branches = name["bool"]["should"][0]["bool"]["should"]
        .as_array()
        .unwrap();
    let required = [
        json!({"match": {"SEXE": "M"}}),
        fuzzy_should_term_query("DATE_NAISSANCE", "19700101", true),
        fuzzy_should_term_query("COMMUNE_NAISSANCE", "vorthex", true),
    ];
    let with_names = |names: &Value| {
        let mut must = required.to_vec();
        must.push(names.clone());
        json!({"bool": {"must": must}})
    };
    let full_query = with_names(&name);
    // A match-all child cannot provide a postings set. Putting it under
    // the last name branch makes the resolver leave MSM to hit verification.
    let mut verify_topk = full_query.clone();
    let last = &mut verify_topk["bool"]["must"][3]["bool"]["should"][0]["bool"]["should"][2];
    *last = json!({"bool": {"minimum_should_match": 2, "should": [last, {"match_all": {}}]}});
    // Exists is evaluated on _source and also rules out the exact top-K gate.
    let mut verify_general = full_query.clone();
    verify_general["bool"]["must"][3]["bool"]["should"][0]["bool"]["should"][2] =
        json!({"exists": {"field": "absent"}});
    // Resolve no candidates or fuzzy expansions before the full scan.
    let full_scan = json!({"bool": {"should": [{"exists": {"field": "absent"}}, full_query]}});
    let indices = [INDEX.to_owned()];

    for (layout, count) in [
        (Layout::SingleRam, 1),
        (Layout::SingleRam, 70),
        (Layout::DiskBacked, 70),
    ] {
        let mut docs = Vec::new();
        let mut expected = BTreeSet::new();
        for n in 0..count {
            let mut source = json!({
                "UID": format!("keep-{n:03}"), "SEXE": "M", "DATE_NAISSANCE": "19700101",
                "COMMUNE_NAISSANCE": "vorthex", "PRENOM": "wazmik", "PRENOMS": "zulvex",
                "NOM": "qqqqqq"
            });
            let id = format!("keep-{n:03}");
            expected.insert(id.clone());
            docs.push((id, source.clone()));
            let id = format!("drop-{n:03}");
            source["UID"] = json!(id);
            source["NOM"] = json!("yqqqqp");
            docs.push((id, source));
        }
        // Every one-edit variant outranks the two-edit "yqqqqp" under
        // AUTO's default 50 expansions. None passes the required SEXE clause.
        for letter in ('a'..='z').filter(|&letter| letter != 'q') {
            for variant in [format!("{letter}qqqqq"), format!("q{letter}qqqq")] {
                docs.push((variant.clone(), json!({"NOM": variant, "SEXE": "F"})));
            }
        }
        let (_router, state) = build(layout, &docs).await;
        let execute = |body: &Value| {
            let request = parse_search_request(&body.to_string()).unwrap();
            serde_json::to_value(super::run_search_checked(&state, &indices, &request).unwrap())
                .unwrap()
        };
        let search =
            |query| execute(&json!({"query": query, "size": 200, "track_total_hits": true}));
        assert_eq!(hit_ids(&search(with_names(&branches[0]))).len(), 2 * count);
        assert_eq!(hit_ids(&search(with_names(&branches[1]))), expected);
        assert!(hit_ids(&search(with_names(&branches[2]))).is_empty());

        for (query, candidates_expected, score_topk, field_topk) in [
            (&full_query, Some((count, true)), true, true),
            (&verify_topk, Some((2 * count, false)), true, false),
            (&verify_general, Some((2 * count, false)), false, false),
            (&full_scan, None, false, false),
        ] {
            let parsed = super::parse_search_query(query).unwrap();
            let ctx = super::CandidateCtx::new(&state, INDEX);
            let candidates = super::posting_candidates(&ctx, &parsed, None)
                .unwrap()
                .map(|candidates| (candidates.ids.len(), candidates.exact));
            assert_eq!(candidates, candidates_expected, "{layout:?}, {query}");
            assert!(super::reduce_direct_must_conjunction(&parsed).is_none());
            assert!(super::reduce_deces_conjunction(&parsed).is_none());

            let wrapped = json!({"function_score": {"query": query}});
            for (query, sort) in [query, &wrapped].into_iter().flat_map(|query| {
                [json!([{"_score": "desc"}]), json!([{"UID": "asc"}])]
                    .into_iter()
                    .map(move |sort| (query, sort))
            }) {
                for min_score in [Some(0.0), None, Some(0.25)] {
                    let mut body = json!({
                        "query": query, "sort": sort, "size": 200, "track_total_hits": true
                    });
                    if let Some(min_score) = min_score {
                        body["min_score"] = json!(min_score);
                    }
                    take_exact_bool_topk_served_for_test();
                    take_field_sort_topk_served_for_test();
                    take_full_scan_fallbacks_for_test();
                    let response = execute(&body);
                    assert_eq!(
                        response["hits"]["total"],
                        json!({"value": count, "relation": "eq"}),
                        "{layout:?}, {body}"
                    );
                    assert_eq!(hit_ids(&response), expected, "{layout:?}, {body}");
                    let by_score = sort[0].get("_score").is_some();
                    assert_eq!(
                        take_exact_bool_topk_served_for_test(),
                        u64::from(by_score && score_topk)
                    );
                    assert_eq!(
                        take_field_sort_topk_served_for_test(),
                        u64::from(!by_score && field_topk)
                    );
                    assert_eq!(
                        take_full_scan_fallbacks_for_test(),
                        u64::from(candidates_expected.is_none())
                    );

                    let old_candidates = super::MAIN_CANDIDATES.replace(true);
                    let old_scoring = super::MAIN_SCORING.replace(true);
                    let reference = execute(&body);
                    super::MAIN_SCORING.set(old_scoring);
                    super::MAIN_CANDIDATES.set(old_candidates);
                    let score_bits = |response: &Value| {
                        response["hits"]["hits"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|hit| {
                                (
                                    hit["_id"].as_str().unwrap().to_owned(),
                                    hit["_score"].as_f64().map(f64::to_bits),
                                )
                            })
                            .collect::<BTreeMap<_, _>>()
                    };
                    assert_eq!(
                        score_bits(&response),
                        score_bits(&reference),
                        "{layout:?}, {body}"
                    );
                }
            }
        }
    }
}

/// Transformed date input (`dateRangeTransformMask`): one `YYYYMMDD` /
/// `YYYYMM` / `YYYY` string, or a `[min, max]` pair with an open side.
#[derive(Clone)]
enum DateInput {
    Single(&'static str),
    Range(Option<&'static str>, Option<&'static str>),
}

fn date_range_string_query(field: &str, value: &DateInput, fuzzy: bool) -> Value {
    match value {
        DateInput::Range(None, Some(max)) => {
            json!({"range": {field: {"lte": format!("{max:9<8}")}}})
        }
        DateInput::Range(Some(min), None) => {
            json!({"range": {field: {"gte": format!("{min:0<8}")}}})
        }
        DateInput::Range(Some(a), Some(b)) => {
            let (min, max) = if a <= b { (a, b) } else { (b, a) };
            json!({"range": {field: {"gte": format!("{min:0<8}"), "lte": format!("{max:9<8}")}}})
        }
        DateInput::Range(None, None) => unreachable!("not emitted by the masks"),
        DateInput::Single(text) if text.len() < 8 => prefix_query(field, text),
        DateInput::Single(text) => fuzzy_should_term_query(field, text, fuzzy),
    }
}

#[derive(Clone)]
enum AgeInput {
    Single(u32),
    Range(u32, u32),
}

fn age_range_string_query(field: &str, value: &AgeInput) -> Value {
    match value {
        AgeInput::Range(a, b) => {
            json!({"range": {field: {"gte": (*a).min(*b), "lte": (*a).max(*b)}}})
        }
        AgeInput::Single(age) => match_query(field, json!(age)),
    }
}

fn geo_point_query(field: &str, lat: f64, lon: f64, distance: &str) -> Value {
    json!({"bool": {
        "must": {"match_all": {}},
        "filter": {"geo_distance": {"distance": distance, field: {"lat": lat, "lon": lon}}}
    }})
}

// ---------------------------------------------------------------------------
// Port of `buildRequest.ts`.
// ---------------------------------------------------------------------------

/// The searchable inputs of `RequestInput`, in its key order (the order
/// `Object.keys(searchInput)` walks in `buildAdvancedMatch`).
#[derive(Clone, Default)]
struct Input {
    name: Option<Name>,
    sex: Option<&'static str>,
    birth_date: Option<DateInput>,
    birth_city: Option<&'static str>,
    birth_location_code: Option<&'static str>,
    birth_postal_code: Option<&'static str>,
    birth_department: Option<&'static str>,
    birth_country: Option<&'static str>,
    birth_geo_point: Option<(f64, f64, &'static str)>,
    death_date: Option<DateInput>,
    death_age: Option<AgeInput>,
    death_city: Option<&'static str>,
    death_location_code: Option<&'static str>,
    death_postal_code: Option<&'static str>,
    death_department: Option<&'static str>,
    death_country: Option<&'static str>,
    death_geo_point: Option<(f64, f64, &'static str)>,
    source: Option<&'static str>,
    fuzzy: bool,
}

/// `buildFieldRequest` for every set key, as `(key, query)` pairs.
fn field_requests(input: &Input, must: bool) -> Vec<(&'static str, Value)> {
    let fuzzy = input.fuzzy;
    let mut out = Vec::new();
    if let Some(name) = &input.name {
        out.push(("name", name_query(name, fuzzy, must)));
    }
    if let Some(sex) = input.sex {
        out.push(("sex", match_query("SEXE", json!(sex))));
    }
    if let Some(date) = &input.birth_date {
        out.push((
            "birthDate",
            date_range_string_query("DATE_NAISSANCE", date, fuzzy),
        ));
    }
    if let Some(city) = input.birth_city {
        out.push((
            "birthCity",
            fuzzy_should_term_query("COMMUNE_NAISSANCE", city, fuzzy),
        ));
    }
    if let Some(code) = input.birth_location_code {
        out.push((
            "birthLocationCode",
            match_query("CODE_INSEE_NAISSANCE_HISTORIQUE", json!(code)),
        ));
    }
    if let Some(code) = input.birth_postal_code {
        out.push((
            "birthPostalCode",
            match_query("CODE_POSTAL_NAISSANCE", json!(code)),
        ));
    }
    if let Some(dep) = input.birth_department {
        out.push((
            "birthDepartment",
            match_query("DEPARTEMENT_NAISSANCE", json!(dep)),
        ));
    }
    if let Some(country) = input.birth_country {
        out.push((
            "birthCountry",
            fuzzy_should_term_query("PAYS_NAISSANCE", country, fuzzy),
        ));
    }
    if let Some((lat, lon, distance)) = input.birth_geo_point {
        out.push((
            "birthGeoPoint",
            geo_point_query("GEOPOINT_NAISSANCE", lat, lon, distance),
        ));
    }
    if let Some(date) = &input.death_date {
        out.push((
            "deathDate",
            date_range_string_query("DATE_DECES", date, fuzzy),
        ));
    }
    if let Some(age) = &input.death_age {
        out.push(("deathAge", age_range_string_query("AGE_DECES", age)));
    }
    if let Some(city) = input.death_city {
        out.push((
            "deathCity",
            fuzzy_should_term_query("COMMUNE_DECES", city, fuzzy),
        ));
    }
    if let Some(code) = input.death_location_code {
        out.push((
            "deathLocationCode",
            match_query("CODE_INSEE_DECES_HISTORIQUE", json!(code)),
        ));
    }
    if let Some(code) = input.death_postal_code {
        out.push((
            "deathPostalCode",
            match_query("CODE_POSTAL_DECES", json!(code)),
        ));
    }
    if let Some(dep) = input.death_department {
        out.push((
            "deathDepartment",
            match_query("DEPARTEMENT_DECES", json!(dep)),
        ));
    }
    if let Some(country) = input.death_country {
        out.push((
            "deathCountry",
            fuzzy_should_term_query("PAYS_DECES", country, fuzzy),
        ));
    }
    if let Some((lat, lon, distance)) = input.death_geo_point {
        out.push((
            "deathGeoPoint",
            geo_point_query("GEOPOINT_DECES", lat, lon, distance),
        ));
    }
    if let Some(source) = input.source {
        out.push(("source", match_query("SOURCE", json!(source))));
    }
    out
}

struct Block {
    scope: &'static [&'static str],
    minimum_match: u32,
    should: bool,
}

fn build_advanced_match(input: &Input, block: Option<&Block>) -> Value {
    let must: Vec<Value> = match block {
        None => field_requests(input, true)
            .into_iter()
            .map(|(_, query)| query)
            .collect(),
        Some(block) => {
            let all = field_requests(input, false);
            let scope: Vec<Value> = all
                .iter()
                .filter(|(key, _)| block.scope.contains(key))
                .map(|(_, query)| query.clone())
                .collect();
            let others: Vec<Value> = all
                .iter()
                .filter(|(key, _)| !block.scope.contains(key))
                .map(|(_, query)| query.clone())
                .collect();
            let mut must = vec![json!({"bool": {
                "should": scope, "minimum_should_match": block.minimum_match
            }})];
            if block.should {
                must.push(json!({"bool": {"should": others}}));
            }
            must
        }
    };
    json!({"function_score": {"query": {"bool": {"must": must}}}})
}

fn build_adaptative_block_match(input: &Input, block: &Block) -> Value {
    let Some(name) = input
        .name
        .as_ref()
        .filter(|n| n.last.is_some() && n.first.is_some())
    else {
        return build_advanced_match(input, Some(block));
    };
    let (last, first) = (name.last.unwrap_or(""), name.first.unwrap_or(""));
    let mut must = vec![fuzzy_term_query(
        "PRENOMS_NOM",
        &format!("{last} {first}"),
        json!("auto"),
    )];
    let mut should = vec![match_query("NOM", json!(last))];
    if let Some(legal) = name.legal {
        should.push(match_query("NOM", json!(legal)));
    }
    if let Some(date) = &input.birth_date {
        match date {
            DateInput::Range(..) => {
                must.push(date_range_string_query("DATE_NAISSANCE", date, true));
            }
            DateInput::Single(text) => {
                must.push(json!({"bool": {
                    "should": [
                        fuzzy_term_query("DATE_NAISSANCE", text, json!(1)),
                        prefix_query("DATE_NAISSANCE", &text[..4])
                    ],
                    "minimum_should_match": 1
                }}));
                should.push(match_query("DATE_NAISSANCE", json!(text)));
            }
        }
    }
    if let Some(date) = &input.death_date {
        match date {
            DateInput::Range(..) => must.push(date_range_string_query("DATE_DECES", date, true)),
            DateInput::Single(text) => should.push(match_query("DATE_DECES", json!(text))),
        }
    }
    json!({"function_score": {"query": {"bool": {
        "must": must, "should": should, "minimum_should_match": 1
    }}}})
}

fn build_index_match(id: &str) -> Value {
    json!({"bool": {"must": [{"match": {"UID": id}}]}})
}

fn build_simple_match(q: &str) -> Value {
    let terms: Vec<&str> = q.split_whitespace().collect();
    let date: Option<String> = terms
        .iter()
        .find(|t| {
            t.len() == 10
                && t.as_bytes()[2] == b'/'
                && t.as_bytes()[5] == b'/'
                && t.chars().filter(char::is_ascii_digit).count() == 8
        })
        .map(|t| format!("{}{}{}", &t[6..10], &t[3..5], &t[0..2]));
    let stop = ["el", "d", "le", "de", "la", "los"];
    let names: Vec<&str> = terms
        .iter()
        .copied()
        .filter(|t| t.chars().any(|c| c.is_ascii_alphabetic()))
        .filter(|t| !stop.contains(&t.to_lowercase().as_str()))
        .collect();
    let names_query = (!names.is_empty()).then(|| {
        let joined = names.join(" ");
        let mut must =
            vec![json!({"match": {"PRENOMS_NOM": {"query": joined, "fuzziness": "auto"}}})];
        if names.len() == 2 {
            let pair = |nom: &str, prenom: &str| {
                json!({"bool": {"must": [
                    {"bool": {
                        "must": [{"match": {"NOM": {"query": nom, "fuzziness": "auto"}}}],
                        "should": [{"match": {"NOM": nom}}]
                    }},
                    {"bool": {
                        "must": [{"match": {"PRENOMS": {"query": prenom, "fuzziness": "auto"}}}],
                        "should": [
                            {"match": {"PRENOM": {"query": prenom, "fuzziness": "auto"}}},
                            {"match": {"PRENOM": prenom}}
                        ]
                    }}
                ]}})
            };
            must.push(json!({"bool": {"minimum_should_match": 1, "should": [
                pair(names[0], names[1]),
                pair(names[1], names[0])
            ]}}));
        }
        json!({"bool": {
            "must": must,
            "should": [
                {"match": {"PRENOM_NOM": joined}},
                {"match": {"PRENOM_NOM": {"query": joined, "fuzziness": "auto"}}}
            ]
        }})
    });
    let date_query = date.map(|date| {
        json!({"bool": {"minimum_should_match": 1, "should": [
            {"match": {"DATE_NAISSANCE": {"query": date, "fuzziness": "auto"}}},
            {"match": {"DATE_DECES": {"query": date, "fuzziness": "auto"}}}
        ]}})
    });
    match (names_query, date_query) {
        (Some(names), Some(date)) => {
            json!({"function_score": {"query": {"bool": {"must": [names], "should": [date]}}}})
        }
        (None, Some(date)) => date,
        (Some(names), None) => names,
        (None, None) => json!({"match_all": {}}),
    }
}

const REFERENCE_SORT: &[(&str, &str)] = &[
    ("firstName", "PRENOM.raw"),
    ("lastName", "NOM.raw"),
    ("sex", "SEXE"),
    ("birthDate", "DATE_NAISSANCE_NORM"),
    ("birthCity", "COMMUNE_NAISSANCE.raw"),
    ("deathDate", "DATE_DECES_NORM"),
    ("deathAge", "AGE_DECES"),
    ("deathCity", "COMMUNE_DECES.raw"),
    ("deathDepartment", "DEPARTEMENT_DECES"),
];

fn reference_field(key: &str) -> &'static str {
    REFERENCE_SORT
        .iter()
        .find(|(name, _)| *name == key)
        .map(|(_, field)| *field)
        .expect("known aggregation key")
}

fn build_aggregation(aggs: &[&str], aggs_size: u32, after_key: Option<Value>) -> Value {
    let date_histogram = |key: &str| {
        json!({"date_histogram": {
            "field": reference_field(key), "calendar_interval": "month", "format": "yyyyMMdd"
        }})
    };
    let mut request = serde_json::Map::new();
    if aggs.len() == 1 && ["birthDate", "deathDate"].contains(&aggs[0]) {
        request.insert(aggs[0].to_owned(), date_histogram(aggs[0]));
    } else if aggs.len() == 1 {
        request.insert(
            aggs[0].to_owned(),
            json!({"terms": {"field": reference_field(aggs[0]), "size": aggs_size}}),
        );
    } else {
        let sources: Vec<Value> = aggs
            .iter()
            .map(|agg| {
                if ["birthDate", "deathDate"].contains(agg) {
                    json!({*agg: date_histogram(agg)})
                } else {
                    json!({*agg: {"terms": {"field": reference_field(agg)}}})
                }
            })
            .collect();
        let mut composite = json!({"size": 1000, "sources": sources});
        match after_key {
            Some(after) => {
                composite["after"] = after;
            }
            None => {
                for agg in aggs {
                    request.insert(
                        format!("{agg}_count"),
                        json!({"cardinality": {"field": reference_field(agg)}}),
                    );
                }
            }
        }
        request.insert("bucketResults".to_owned(), json!({"composite": composite}));
    }
    Value::Object(request)
}

const SOURCE_FIELDS: &[&str] = &[
    "CODE_INSEE_DECES",
    "CODE_INSEE_NAISSANCE",
    "COMMUNE_DECES",
    "COMMUNE_NAISSANCE",
    "DATE_DECES",
    "DATE_NAISSANCE",
    "NOM",
    "PRENOM",
    "PRENOMS",
    "SEXE",
    "UID",
    "GEOPOINT_NAISSANCE",
    "GEOPOINT_DECES",
];

struct Envelope {
    full_text: bool,
    block: bool,
    size: u32,
    sort: Vec<Value>,
    aggs: Option<Value>,
}

impl Default for Envelope {
    fn default() -> Self {
        Self {
            full_text: false,
            block: false,
            size: 20,
            sort: vec![json!({"_score": "desc"})],
            aggs: None,
        }
    }
}

/// `buildRequest` body around a `buildMatch` result.
fn build_request(matched: Value, envelope: Envelope) -> Value {
    let mut body = json!({
        "min_score": if envelope.full_text { 5 } else { 0 },
        "track_total_hits": !envelope.block,
        "_source": SOURCE_FIELDS,
        "query": {"bool": {"must": [matched]}},
        "sort": envelope.sort,
        "size": envelope.size,
    });
    if envelope.size > 0 {
        body["from"] = json!(0);
    }
    if let Some(aggs) = envelope.aggs {
        body["aggs"] = aggs;
    }
    body
}

// ---------------------------------------------------------------------------
// The shape catalogue.
// ---------------------------------------------------------------------------

fn jean_dupont() -> Name {
    Name {
        first: Some("Jean"),
        last: Some("Dupont"),
        legal: None,
    }
}

fn advanced(input: Input) -> Value {
    build_request(build_advanced_match(&input, None), Envelope::default())
}

fn leak(text: &str) -> &'static str {
    Box::leak(text.to_owned().into_boxed_str())
}

/// Field values of the first corpus document matching `keep`, so the
/// synthetic inputs below hit the corpus (non-vacuous checks).
fn sample(docs: &[(String, Value)], keep: impl Fn(&Value) -> bool) -> &Value {
    &docs
        .iter()
        .find(|(_, source)| keep(source))
        .expect("corpus holds a sample")
        .1
}

/// `(label, body, transport)`: `true` sends it through `_msearch`.
fn shapes(docs: &[(String, Value)]) -> Vec<(String, Value, bool)> {
    let fuzzy = |input: Input| Input {
        fuzzy: true,
        ..input
    };
    let dupont = sample(docs, |s| s["NOM"] == "DUPONT" && s["PRENOM"] == "JEAN");
    let field = |source: &Value, name: &str| leak(source[name].as_str().unwrap_or_default());
    let birth = field(dupont, "DATE_NAISSANCE");
    let birth_city = field(dupont, "COMMUNE_NAISSANCE");
    let marseille = sample(docs, |s| s["COMMUNE_NAISSANCE"] == "Marseille");
    let marseille_source = field(marseille, "SOURCE");
    let marseille_death_dep = field(marseille, "DEPARTEMENT_DECES");
    let mut out: Vec<(String, Value, bool)> = Vec::new();
    let mut push = |label: &str, body: Value, msearch: bool| {
        out.push((label.to_owned(), body, msearch));
    };

    // Simple search (`q`), min_score 5.
    for q in [
        "jean dupont",
        "dupont",
        "dupont jean 12/03/1950",
        "12/03/1950",
        "le de",
        "marie louise martin",
    ] {
        let full_text = Envelope {
            full_text: true,
            ..Envelope::default()
        };
        push(
            &format!("simple q={q:?}"),
            build_request(build_simple_match(q), full_text),
            false,
        );
    }

    // `id` lookup (updatedIds `_msearch`).
    push(
        "index match by UID (msearch)",
        build_request(build_index_match("uid00042"), Envelope::default()),
        true,
    );

    // Advanced search, fuzzy (deces-backend default) and exact.
    for fuzzy_on in [true, false] {
        let tag = if fuzzy_on { "fuzzy" } else { "exact" };
        let base = |input: Input| Input {
            fuzzy: fuzzy_on,
            ..input
        };
        push(
            &format!("advanced {tag} first+last"),
            advanced(base(Input {
                name: Some(jean_dupont()),
                ..Input::default()
            })),
            false,
        );
        push(
            &format!("advanced {tag} first+last+legal"),
            advanced(base(Input {
                name: Some(Name {
                    legal: Some("Martin"),
                    ..jean_dupont()
                }),
                ..Input::default()
            })),
            false,
        );
        push(
            &format!("advanced {tag} last only"),
            advanced(base(Input {
                name: Some(Name {
                    last: Some("Durand"),
                    ..Name::default()
                }),
                ..Input::default()
            })),
            false,
        );
        push(
            &format!("advanced {tag} name + full birth date + birth city"),
            advanced(base(Input {
                name: Some(jean_dupont()),
                birth_date: Some(DateInput::Single(birth)),
                birth_city: Some(birth_city),
                ..Input::default()
            })),
            false,
        );
        push(
            &format!("advanced {tag} every field"),
            advanced(base(Input {
                name: Some(jean_dupont()),
                sex: Some("M"),
                birth_date: Some(DateInput::Range(Some("1920"), Some("1960"))),
                birth_city: Some("Paris"),
                birth_location_code: Some("75056"),
                birth_postal_code: Some("75000"),
                birth_department: Some("75"),
                birth_country: Some("France"),
                birth_geo_point: Some((48.8566, 2.3522, "5km")),
                death_date: Some(DateInput::Range(Some("1990"), None)),
                death_age: Some(AgeInput::Range(30, 95)),
                death_city: Some("Lyon"),
                death_location_code: Some("69123"),
                death_postal_code: Some("69000"),
                death_department: Some("69"),
                death_country: Some("France"),
                death_geo_point: Some((45.7640, 4.8357, "20km")),
                source: Some("deces-2001-m01"),
                ..Input::default()
            })),
            false,
        );
    }
    let date_shapes: Vec<(&str, DateInput)> = vec![
        ("birth year prefix", DateInput::Single(&birth[..4])),
        ("birth year-month prefix", DateInput::Single(&birth[..6])),
        ("birth range", DateInput::Range(Some("1940"), Some("1945"))),
        (
            "birth range full dates",
            DateInput::Range(Some("19400101"), Some("19451231")),
        ),
        (
            "birth lower limit",
            DateInput::Range(Some("19800101"), None),
        ),
        ("birth upper limit", DateInput::Range(None, Some("1910"))),
    ];
    for (label, date) in date_shapes {
        push(
            &format!("advanced name + {label}"),
            advanced(fuzzy(Input {
                name: Some(jean_dupont()),
                birth_date: Some(date.clone()),
                ..Input::default()
            })),
            false,
        );
        push(
            &format!("advanced {label} alone"),
            advanced(fuzzy(Input {
                birth_date: Some(date),
                ..Input::default()
            })),
            false,
        );
    }
    push(
        "advanced lastSeenAliveDate (death > date) + name",
        advanced(fuzzy(Input {
            name: Some(jean_dupont()),
            death_date: Some(DateInput::Range(Some("20000101"), None)),
            ..Input::default()
        })),
        false,
    );
    push(
        "advanced death age exact + sex",
        advanced(fuzzy(Input {
            sex: Some("F"),
            death_age: Some(AgeInput::Single(85)),
            ..Input::default()
        })),
        false,
    );
    push(
        "advanced death age range alone",
        advanced(fuzzy(Input {
            death_age: Some(AgeInput::Range(60, 70)),
            ..Input::default()
        })),
        false,
    );
    push(
        "advanced birth geo point alone",
        advanced(fuzzy(Input {
            birth_geo_point: Some((48.8566, 2.3522, "2km")),
            ..Input::default()
        })),
        false,
    );
    push(
        "advanced death geo point (lat,lon string) + name",
        advanced(fuzzy(Input {
            name: Some(jean_dupont()),
            death_geo_point: Some((45.4397, 4.3872, "10km")),
            ..Input::default()
        })),
        false,
    );
    push(
        "advanced city/country/codes + source",
        advanced(fuzzy(Input {
            birth_city: Some("Marseile"),
            birth_country: Some("France"),
            death_department: Some(marseille_death_dep),
            source: Some(marseille_source),
            ..Input::default()
        })),
        false,
    );
    let sorted = Envelope {
        sort: vec![
            json!({"NOM.raw": "asc"}),
            json!({"DATE_NAISSANCE_NORM": "desc"}),
        ],
        ..Envelope::default()
    };
    push(
        "advanced name sorted by lastName, birthDate",
        build_request(
            build_advanced_match(
                &fuzzy(Input {
                    name: Some(jean_dupont()),
                    ..Input::default()
                }),
                None,
            ),
            sorted,
        ),
        false,
    );
    push(
        "advanced without criteria (function_score over empty bool)",
        advanced(fuzzy(Input::default())),
        false,
    );

    // Link: adaptive block (`_msearch` chunks, track_total_hits false).
    let link_block = Block {
        scope: &["name", "birthDate"],
        minimum_match: 1,
        should: true,
    };
    let link = |input: Input| {
        build_request(
            build_adaptative_block_match(&input, &link_block),
            Envelope {
                block: true,
                ..Envelope::default()
            },
        )
    };
    push(
        "link block name + full birth date",
        link(fuzzy(Input {
            name: Some(jean_dupont()),
            birth_date: Some(DateInput::Single(birth)),
            ..Input::default()
        })),
        true,
    );
    push(
        "link block name + legal + birth range + death range",
        link(fuzzy(Input {
            name: Some(Name {
                legal: Some("Martin"),
                ..jean_dupont()
            }),
            birth_date: Some(DateInput::Range(Some("1930"), Some("1960"))),
            death_date: Some(DateInput::Range(Some("1990"), Some("2010"))),
            ..Input::default()
        })),
        true,
    );
    push(
        "link block name + exact death date + city",
        link(fuzzy(Input {
            name: Some(jean_dupont()),
            death_date: Some(DateInput::Single("20010412")),
            birth_city: Some("Paris"),
            ..Input::default()
        })),
        true,
    );
    push(
        "link block without first name (advanced block)",
        link(fuzzy(Input {
            name: Some(Name {
                last: Some("Dupont"),
                ..Name::default()
            }),
            birth_date: Some(DateInput::Range(Some("1930"), Some("1960"))),
            birth_city: Some("Lyon"),
            sex: Some("M"),
            ..Input::default()
        })),
        true,
    );
    push(
        "link block without first name, no other field",
        link(fuzzy(Input {
            name: Some(Name {
                last: Some("Durand"),
                ..Name::default()
            }),
            birth_date: Some(DateInput::Single("1950")),
            ..Input::default()
        })),
        true,
    );

    // `/agg`: size 0, aggregations, `/agg` without criteria.
    let agg = |input: Input, aggs: &[&str], after: Option<Value>| {
        build_request(
            build_advanced_match(&input, None),
            Envelope {
                size: 0,
                aggs: Some(build_aggregation(aggs, 250, after)),
                ..Envelope::default()
            },
        )
    };
    push(
        "agg terms sex, name criteria",
        agg(
            fuzzy(Input {
                name: Some(jean_dupont()),
                ..Input::default()
            }),
            &["sex"],
            None,
        ),
        false,
    );
    push(
        "agg date_histogram birthDate, birth range criteria",
        agg(
            fuzzy(Input {
                birth_date: Some(DateInput::Range(Some("1930"), Some("1960"))),
                ..Input::default()
            }),
            &["birthDate"],
            None,
        ),
        false,
    );
    push(
        "agg composite + cardinality, city criteria",
        agg(
            fuzzy(Input {
                death_city: Some("Lyon"),
                ..Input::default()
            }),
            &["lastName", "deathDepartment", "deathDate"],
            None,
        ),
        false,
    );
    push(
        "agg composite after key, age range criteria",
        agg(
            fuzzy(Input {
                death_age: Some(AgeInput::Range(50, 90)),
                ..Input::default()
            }),
            &["lastName", "sex"],
            Some(json!({"lastName": "dupont", "sex": "F"})),
        ),
        false,
    );
    push(
        "agg terms without criteria",
        agg(fuzzy(Input::default()), &["deathCity"], None),
        false,
    );
    out
}

// ---------------------------------------------------------------------------
// Execution.
// ---------------------------------------------------------------------------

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

/// Every stored document `query_matches` accepts — the brute-force oracle.
fn brute_force(state: &AppState, query: &Value) -> BTreeSet<String> {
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

async fn run_shape(
    router: &axum::Router,
    state: &AppState,
    label: &str,
    body: &Value,
    msearch: bool,
    layout: Layout,
) -> usize {
    // 1. The real request, through the transport deces-backend uses.
    let response = if msearch {
        let ndjson = format!("{}\n{}\n", json!({"index": INDEX}), body);
        let multi = send(router, Method::POST, "/_msearch", ndjson).await;
        multi["responses"][0].clone()
    } else {
        send(
            router,
            Method::POST,
            &format!("/{INDEX}/_search?request_cache=false"),
            body.to_string(),
        )
        .await
    };
    assert!(
        response["hits"].is_object(),
        "{label} ({layout:?}) failed: {response}"
    );
    // The HTTP transport executes on a different thread. Replay the exact
    // body locally so the path guard can read its thread-local counter.
    take_full_scan_fallbacks_for_test();
    let request = parse_search_request(&body.to_string()).expect("request parses");
    run_search(&state.for_bounded_search(), &[INDEX.to_owned()], &request);
    assert_eq!(
        take_full_scan_fallbacks_for_test(),
        0,
        "{label} ({layout:?}) took the _source full scan"
    );

    // 2. Its match set (no min_score, no window) against brute force.
    let query = body["query"].clone();
    let request = parse_search_request(
        &json!({"query": query, "size": 10_000, "track_total_hits": true}).to_string(),
    )
    .expect("match-set request parses");
    let matched = run_search(state, &[INDEX.to_owned()], &request);
    assert_eq!(
        take_full_scan_fallbacks_for_test(),
        0,
        "{label} ({layout:?}) match-set run took the _source full scan"
    );
    let matched = serde_json::to_value(matched).expect("response serialises");
    let expected = brute_force(state, &query);
    assert_eq!(
        hit_ids(&matched),
        expected,
        "{label} ({layout:?}): postings match set differs from brute force"
    );
    expected.len()
}

#[test]
fn every_build_request_shape_is_served_without_full_scan() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let shapes = shapes(&docs);
    assert_eq!(shapes.len(), 47, "buildRequest.ts shapes under guard");
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (router, state) = build(layout, &docs).await;
            let mut empty = Vec::new();
            // `Some(0)`: range / geo clauses always walk their term
            // dictionary, even restricted to a small sibling set; `None`:
            // production threshold (small sets checked on `_source`).
            for source_check_max in [Some(0), None] {
                set_term_scan_source_check_max_for_test(source_check_max);
                for (label, body, msearch) in &shapes {
                    let matched = run_shape(&router, &state, label, body, *msearch, layout).await;
                    if matched == 0 && source_check_max.is_none() {
                        empty.push(label.clone());
                    }
                }
            }
            set_term_scan_source_check_max_for_test(None);
            // The synthetic inputs are chosen to hit the corpus: an empty
            // match set would make a shape's check vacuous. Only the
            // "every field" conjunctions may legitimately match nothing.
            // Lot L2 closed the former `DATE_NAISSANCE.raw` /
            // `COMMUNE_NAISSANCE.raw` exception: a `match` on a keyword
            // sub-field now analyses the query with its normalizer.
            empty.retain(|label| !label.ends_with("every field"));
            assert!(
                empty.is_empty(),
                "{layout:?}: shapes with an empty match set: {empty:?}"
            );
        });
    }
}

#[test]
fn a_geo_point_indexed_as_lon_lat_array_declines_to_the_counted_scan() {
    // The `[lon, lat]` array form is flattened into two bare numbers by the
    // indexer: the term walk cannot pair them back, so the geo filter
    // declines and the full scan (still correct) is counted.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let mut docs = corpus(40);
        docs[0].1["GEOPOINT_NAISSANCE"] = json!([2.3522, 48.8566]);
        let (_router, state) = build(Layout::SingleRam, &docs).await;
        let query = geo_point_query("GEOPOINT_NAISSANCE", 48.8566, 2.3522, "50km");
        let body = json!({"query": query, "size": 100, "track_total_hits": true});
        take_full_scan_fallbacks_for_test();
        let (status, response) = guarded_search(&state, body.to_string()).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        assert_eq!(take_full_scan_fallbacks_for_test(), 1);
        assert_eq!(hit_ids(&response), brute_force(&state, &query));
        assert!(hit_ids(&response).contains("uid00000"));
    });
}

#[test]
fn range_follows_the_es_semantics_of_each_field_type() {
    // Independent oracle: the expected sets are computed from the corpus
    // values in Rust, not with `query_matches`.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(400);
    let expect = |keep: &dyn Fn(&Value) -> bool| -> BTreeSet<String> {
        docs.iter()
            .filter(|(_, source)| keep(source))
            .map(|(id, _)| id.clone())
            .collect()
    };
    let text = |source: &Value, field: &str| source[field].as_str().unwrap_or("").to_owned();
    let cases: Vec<(&str, Value, BTreeSet<String>)> = vec![
        (
            // `text` field: TermRangeQuery over the analysed term, raw bounds.
            "text DATE_NAISSANCE gte/lte",
            json!({"range": {"DATE_NAISSANCE": {"gte": "19400000", "lte": "19459999"}}}),
            expect(&|s| {
                let d = text(s, "DATE_NAISSANCE");
                d.as_str() >= "19400000" && d.as_str() <= "19459999"
            }),
        ),
        (
            "text DATE_DECES gt/lt with numeric bounds",
            json!({"range": {"DATE_DECES": {"gt": 19900101, "lt": 20000101}}}),
            expect(&|s| {
                let d = text(s, "DATE_DECES");
                d.as_str() > "19900101" && d.as_str() < "20000101"
            }),
        ),
        (
            // `keyword` sub-field: same term walk on the `.raw` postings.
            "keyword DATE_NAISSANCE.raw lte",
            json!({"range": {"DATE_NAISSANCE.raw": {"lte": "19109999"}}}),
            expect(&|s| text(s, "DATE_NAISSANCE").as_str() <= "19109999"),
        ),
        (
            // keyword + normalizer: the bound is normalised like the terms.
            "keyword+normalizer COMMUNE_NAISSANCE.raw gte LYON lt PARIS",
            json!({"range": {"COMMUNE_NAISSANCE.raw": {"gte": "LYON", "lt": "PARIS"}}}),
            expect(&|s| {
                let c = text(s, "COMMUNE_NAISSANCE").to_lowercase();
                c.as_str() >= "lyon" && c.as_str() < "paris"
            }),
        ),
        (
            // numeric `short`: numeric order, not the terms' byte order
            // ("100" < "60" as bytes).
            "short AGE_DECES gte 60 lte 99",
            json!({"range": {"AGE_DECES": {"gte": 60, "lte": 99}}}),
            expect(&|s| (60..=99).contains(&s["AGE_DECES"].as_u64().unwrap_or(0))),
        ),
        (
            "short AGE_DECES string bound gt \"95\"",
            json!({"range": {"AGE_DECES": {"gt": "95"}}}),
            expect(&|s| s["AGE_DECES"].as_u64().unwrap_or(0) > 95),
        ),
        (
            "integer SOURCE_LINE gte 10 lt 20 (whole dictionary walk)",
            json!({"range": {"SOURCE_LINE": {"gte": 10, "lt": 20}}}),
            expect(&|s| (10..20).contains(&s["SOURCE_LINE"].as_u64().unwrap_or(0))),
        ),
    ];
    let males = expect(&|s| s["SEXE"] == "M");
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            for (label, query, expected) in &cases {
                assert!(!expected.is_empty(), "{label}: vacuous case");
                let filtered: BTreeSet<String> = expected.intersection(&males).cloned().collect();
                for (wrapped, want) in [
                    (query.clone(), expected.clone()),
                    // as a filter of a bool driven by a postings clause
                    (
                        json!({"bool": {"must": [{"match": {"SEXE": "M"}}], "filter": [query]}}),
                        filtered,
                    ),
                ] {
                    let request = parse_search_request(
                        &json!({"query": wrapped, "size": 10_000, "track_total_hits": true})
                            .to_string(),
                    )
                    .expect("request parses");
                    for source_check_max in [Some(0), None] {
                        set_term_scan_source_check_max_for_test(source_check_max);
                        take_full_scan_fallbacks_for_test();
                        let response = run_search(&state, &[INDEX.to_owned()], &request);
                        assert_eq!(
                            take_full_scan_fallbacks_for_test(),
                            0,
                            "{label} ({layout:?}) took the full scan"
                        );
                        let got = hit_ids(&serde_json::to_value(response).expect("serialises"));
                        assert_eq!(
                            got, want,
                            "{label} ({layout:?}, {source_check_max:?}): {wrapped}"
                        );
                    }
                    set_term_scan_source_check_max_for_test(None);
                }
            }
        });
    }
}

#[test]
fn keyword_prefix_is_served_on_every_layout() {
    // The keyword-prefix walk used to read the RAM postings channel, empty
    // on a disk-backed layout (silently no hit).
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(200);
    let expected: BTreeSet<String> = docs
        .iter()
        .filter(|(_, s)| {
            s["CODE_INSEE_NAISSANCE"]
                .as_str()
                .unwrap_or("")
                .starts_with("69")
        })
        .map(|(id, _)| id.clone())
        .collect();
    assert!(!expected.is_empty());
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let request = parse_search_request(
                &json!({"query": {"prefix": {"CODE_INSEE_NAISSANCE": "69"}},
                        "size": 10_000, "track_total_hits": true})
                .to_string(),
            )
            .expect("request parses");
            take_full_scan_fallbacks_for_test();
            let response = run_search(&state, &[INDEX.to_owned()], &request);
            assert_eq!(take_full_scan_fallbacks_for_test(), 0, "{layout:?}");
            let got = hit_ids(&serde_json::to_value(response).expect("serialises"));
            assert_eq!(got, expected, "{layout:?}");
        });
    }
}

/// Link lot 2: the deces birth-year `prefix` (`DATE_NAISSANCE`, text on
/// `standard` with `index_prefixes{4,6}`) is declared exact, so its
/// postings replace the `_source` re-check in candidate resolution and in
/// scoring. Proved on every layout: (1) for every birth year of the corpus,
/// and a year no document has, the postings-backed match set equals the
/// `query_matches` brute force, so membership scoring gives the score the
/// `_source` check gave; (2) the link-block shapes with a full birth date
/// are now served by the exact top-K path, with the same hits, scores and
/// totals as the general path (every link shape keeps that parity).
#[test]
fn birth_year_prefix_is_exact_and_the_link_block_takes_the_topk_path() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let mut years: BTreeSet<String> = docs
        .iter()
        .filter_map(|(_, doc)| doc["DATE_NAISSANCE"].as_str())
        .filter(|date| date.len() >= 4)
        .map(|date| date[..4].to_owned())
        .collect();
    assert!(years.len() > 10, "corpus birth years: {years:?}");
    years.insert("1799".to_owned());
    let link_shapes: Vec<(String, Value)> = shapes(&docs)
        .into_iter()
        .filter(|(label, body, _)| {
            label.starts_with("link block") && body.to_string().contains("\"prefix\"")
        })
        .map(|(label, body, _)| (label, body))
        .collect();
    assert!(!link_shapes.is_empty(), "link shapes with a year prefix");
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let mapping = state.index_mapping(INDEX).expect("mapping");
            assert!(
                prefix_is_exact(&mapping, "DATE_NAISSANCE", "194"),
                "below min_chars: the base field's terms"
            );
            assert!(
                prefix_is_exact(&mapping, "DATE_NAISSANCE", "1945031"),
                "above max_chars: the base field's terms"
            );
            assert!(
                !prefix_is_exact(&mapping, "NOM", "dupo"),
                "no index_prefixes"
            );
            for year in &years {
                assert!(prefix_is_exact(&mapping, "DATE_NAISSANCE", year), "{year}");
                let query = json!({"prefix": {"DATE_NAISSANCE": year}});
                let request = parse_search_request(
                    &json!({"query": query, "size": 10_000, "track_total_hits": true}).to_string(),
                )
                .expect("prefix request parses");
                let response =
                    serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
                assert_eq!(
                    hit_ids(&response),
                    brute_force(&state, &query),
                    "{layout:?} prefix {year}"
                );
            }
            for (label, body) in &link_shapes {
                let request = parse_search_request(&body.to_string()).expect("link parses");
                take_exact_bool_topk_served_for_test();
                take_fuzzy_expansions_for_test();
                let fast =
                    serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
                let expanded = take_fuzzy_expansions_for_test();
                // The shapes without a first name fall back to the advanced
                // block (`function_score`). With range clauses, their path is
                // out of scope. "no other field" has a year prefix instead and
                // takes the exact path: only its expansion count is unchecked.
                if !label.contains("without first name") {
                    assert_eq!(
                        take_exact_bool_topk_served_for_test(),
                        1,
                        "{label} ({layout:?}) not served by the exact top-K path"
                    );
                    // Link lot 3: candidate resolution and scoring share the
                    // expansions, so each distinct fuzzy clause is expanded
                    // once per query.
                    let query = request.query.as_ref().expect("query");
                    let mut clauses = Vec::new();
                    super::collect_fuzzy_clauses(query, &mut clauses);
                    let distinct: BTreeSet<String> = clauses
                        .into_iter()
                        .filter_map(super::fuzzy_clause_key)
                        .map(|key| format!("{key:?}"))
                        .collect();
                    assert_eq!(
                        expanded,
                        distinct.len() as u64,
                        "{label} ({layout:?}): fuzzy clauses expanded more than once"
                    );
                } else if label.ends_with("no other field") {
                    assert_eq!(
                        take_exact_bool_topk_served_for_test(),
                        1,
                        "{label} ({layout:?}) not served by the exact top-K path"
                    );
                }
                set_exact_bool_topk_disabled_for_test(true);
                let reference =
                    serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
                set_exact_bool_topk_disabled_for_test(false);
                assert_eq!(fast["hits"], reference["hits"], "{label} ({layout:?})");
                assert!(
                    fast["hits"]["hits"]
                        .as_array()
                        .is_some_and(|hits| !hits.is_empty()),
                    "{label} ({layout:?}) matched nothing"
                );
            }
        });
    }
}

/// Out-of-bounds prefix lot: a birth-date `prefix` outside the
/// `index_prefixes{4,6}` window (1-3 or 7+ characters) is answered from the
/// base field's terms, as Elasticsearch does, instead of scanning every
/// `_source` (which ran out of memory on 28.9 M documents). On every
/// layout: no full scan, the match set equals the `query_matches` brute
/// force, and as an optional clause it scores by membership.
#[test]
fn birth_date_prefix_outside_the_window_reads_the_terms() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let dates: Vec<String> = docs
        .iter()
        .filter_map(|(_, doc)| doc["DATE_NAISSANCE"].as_str())
        .filter(|date| date.len() == 8)
        .map(str::to_owned)
        .collect();
    assert!(dates.len() > 100, "corpus birth dates");
    let mut prefixes: BTreeSet<String> = dates.iter().map(|date| date[..3].to_owned()).collect();
    prefixes.extend(dates.iter().take(20).map(|date| date[..7].to_owned()));
    prefixes.extend(dates.iter().take(5).cloned());
    for absent in ["1", "19", "179", "1799123", "179912310"] {
        prefixes.insert(absent.to_owned());
    }
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let mapping = state.index_mapping(INDEX).expect("mapping");
            let mut matched = 0;
            for prefix in &prefixes {
                assert!(
                    prefix_is_exact(&mapping, "DATE_NAISSANCE", prefix),
                    "{prefix}"
                );
                let query = json!({"prefix": {"DATE_NAISSANCE": prefix}});
                let request = parse_search_request(
                    &json!({"query": query, "size": 10_000, "track_total_hits": true}).to_string(),
                )
                .expect("prefix request parses");
                take_full_scan_fallbacks_for_test();
                let response =
                    serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
                assert_eq!(
                    take_full_scan_fallbacks_for_test(),
                    0,
                    "{layout:?} prefix {prefix}: full scan"
                );
                let expected = brute_force(&state, &query);
                matched += usize::from(!expected.is_empty());
                assert_eq!(hit_ids(&response), expected, "{layout:?} prefix {prefix}");

                // Optional clause (matchID sends no boost on `prefix`): 2 on a
                // match, 1 otherwise.
                let scored = json!({
                    "query": {"bool": {
                        "must": [{"match_all": {}}],
                        "should": [{"prefix": {"DATE_NAISSANCE": prefix}}]
                    }},
                    "size": 10_000,
                    "track_total_hits": true
                });
                let request = parse_search_request(&scored.to_string()).expect("parses");
                let response =
                    serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
                let hits = response["hits"]["hits"].as_array().expect("hits");
                assert_eq!(hits.len(), docs.len(), "{layout:?} {prefix}: every doc");
                // Exact scores (PR #29 review, P2): the optional clause
                // adds exactly its constant 1.0 on a match.
                let mut boosted: BTreeSet<String> = BTreeSet::new();
                for hit in hits {
                    let id = hit["_id"].as_str().expect("id").to_owned();
                    let score = hit["_score"].as_f64().expect("score");
                    if expected.contains(&id) {
                        assert_eq!(score, 2.0, "{layout:?} {prefix}: matched score");
                        boosted.insert(id);
                    } else {
                        assert_eq!(score, 1.0, "{layout:?} {prefix}: unmatched score");
                    }
                }
                assert_eq!(boosted, expected, "{layout:?} {prefix}: scored set");
            }
            assert!(matched > 20, "{layout:?}: prefixes matching something");
        });
    }
}

async fn refresh_index(router: &axum::Router) {
    send(
        router,
        Method::POST,
        &format!("/{INDEX}/_refresh"),
        String::new(),
    )
    .await;
}

async fn bulk_index_one(router: &axum::Router, id: &str, source: &Value) {
    let ndjson = format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n{source}\n");
    let body = send(router, Method::POST, &format!("/{INDEX}/_bulk"), ndjson).await;
    assert_eq!(body["errors"], false, "bulk one {id}: {body:?}");
    refresh_index(router).await;
}

/// Every listed out-of-window prefix on `DATE_NAISSANCE` returns exactly
/// the brute-force match set and never reaches the `_source` full scan.
async fn assert_out_of_window_prefixes(state: &AppState, prefixes: &[&str], layout: Layout) {
    let indices = [INDEX.to_owned()];
    for prefix in prefixes {
        let query = json!({"prefix": {"DATE_NAISSANCE": prefix}});
        let request = parse_search_request(
            &json!({"query": query, "size": 10_000, "track_total_hits": true}).to_string(),
        )
        .expect("prefix request parses");
        take_full_scan_fallbacks_for_test();
        let response = serde_json::to_value(run_search(state, &indices, &request)).expect("json");
        assert_eq!(
            take_full_scan_fallbacks_for_test(),
            0,
            "{layout:?} prefix {prefix}: full scan"
        );
        assert_eq!(
            hit_ids(&response),
            brute_force(state, &query),
            "{layout:?} prefix {prefix}"
        );
    }
}

/// PR #29 review (P1): a wide ROOT prefix (`19`, size 10 — the shape that
/// OOM-killed the 28.9 M probe through the general path's full
/// hydration) is served by the exact top-K path: only the requested
/// window is hydrated, `size: 0` counts without a single hit, and both
/// agree hit-for-hit with the general path (test-switch reference).
#[test]
fn root_wide_prefix_window_and_count_take_the_exact_topk_path() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (_, doc) in &docs {
        if let Some(date) = doc["DATE_NAISSANCE"].as_str() {
            *counts.entry(date[..3].to_owned()).or_default() += 1;
        }
    }
    let (prefix, wide) = counts
        .iter()
        .max_by_key(|(_, count)| *count)
        .expect("birth dates");
    assert!(*wide >= 50, "wide prefix {prefix}: {wide} docs");
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let query = json!({"prefix": {"DATE_NAISSANCE": prefix}});
            let expected: Vec<String> = brute_force(&state, &query).into_iter().collect();
            assert_eq!(expected.len(), *wide, "{layout:?}: oracle size");

            let window = |from: u64, size: u64| {
                parse_search_request(
                    &json!({"query": query, "from": from, "size": size,
                            "track_total_hits": true})
                    .to_string(),
                )
                .expect("window parses")
            };
            let run = |state: &AppState, request: &super::SearchRequest| {
                serde_json::to_value(run_search(state, &indices, request)).expect("json")
            };
            let hit_order = |response: &Value| -> Vec<String> {
                response["hits"]["hits"]
                    .as_array()
                    .expect("hits")
                    .iter()
                    .map(|hit| hit["_id"].as_str().expect("id").to_owned())
                    .collect()
            };

            // Window at the root: served by the exact prefix top-K.
            take_exact_prefix_topk_served_for_test();
            take_full_scan_fallbacks_for_test();
            let fast = run(&state, &window(0, 10));
            assert_eq!(
                take_exact_prefix_topk_served_for_test(),
                1,
                "{layout:?} prefix {prefix}: not on the exact top-K path"
            );
            assert_eq!(
                take_full_scan_fallbacks_for_test(),
                0,
                "{layout:?}: full scan"
            );
            assert_eq!(hit_order(&fast), expected[..10], "{layout:?}: first window");
            assert_eq!(
                fast["hits"]["total"]["value"], *wide as u64,
                "{layout:?}: total"
            );
            assert_eq!(fast["hits"]["total"]["relation"], "eq", "{layout:?}: total");

            // `from` offset window, still ascending internal order.
            let paged = run(&state, &window(5, 10));
            assert_eq!(
                hit_order(&paged),
                expected[5..15],
                "{layout:?}: paged window"
            );

            // `size: 0` counts from the set: no hits, exact total.
            take_exact_prefix_topk_served_for_test();
            let counted = run(
                &state,
                &parse_search_request(
                    &json!({"query": query, "size": 0, "track_total_hits": true}).to_string(),
                )
                .expect("count parses"),
            );
            assert_eq!(
                take_exact_prefix_topk_served_for_test(),
                1,
                "{layout:?}: count path"
            );
            assert!(counted["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert_eq!(
                counted["hits"]["total"]["value"], *wide as u64,
                "{layout:?}: count"
            );

            // General-path reference (dedicated path disabled): identical
            // hits and totals for the window and the count.
            set_exact_prefix_topk_disabled_for_test(true);
            let reference = run(&state, &window(0, 10));
            let reference_count = run(
                &state,
                &parse_search_request(
                    &json!({"query": query, "size": 0, "track_total_hits": true}).to_string(),
                )
                .expect("count parses"),
            );
            set_exact_prefix_topk_disabled_for_test(false);
            assert_eq!(fast["hits"], reference["hits"], "{layout:?}: window parity");
            assert_eq!(
                counted["hits"], reference_count["hits"],
                "{layout:?}: count parity"
            );
        });
    }
}

/// PR #29 review (P2): the out-of-window prefix set tracks deletes,
/// updates (old terms gone, new terms in) and reinsertion, and a
/// multi-valued document matching through several terms is counted
/// once. Every phase re-checks every prefix against brute force.
#[test]
fn out_of_window_prefix_tracks_delete_update_reinsert_and_multi_valued_docs() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let dated = |id: &str, birth: Value, birth_norm: &str| {
        (
            id.to_owned(),
            json!({
                "UID": id, "NOM": "DUPONT", "SEXE": "M",
                "DATE_NAISSANCE": birth, "DATE_NAISSANCE_NORM": birth_norm,
                "DATE_DECES": "20000101", "DATE_DECES_NORM": "20000101",
            }),
        )
    };
    let docs = vec![
        dated("u1", json!("19450101"), "19450101"),
        // Multi-valued: two birth dates, both under prefix `194`.
        dated("u2", json!(["19450101", "19460202"]), "19460101"),
        dated("u3", json!("19460101"), "19460101"),
        dated("u4", json!("19500101"), "19500101"),
        (
            "u5".to_owned(),
            json!({"UID": "u5", "NOM": "MARTIN", "SEXE": "F"}),
        ),
    ];
    let prefixes = [
        "1", "194", "1945", "1946", "1945010", "19450101", "195", "180",
    ];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (router, state) = build(layout, &docs).await;
            assert_out_of_window_prefixes(&state, &prefixes, layout).await;

            // Delete the multi-valued document: it leaves every prefix.
            send(
                &router,
                Method::DELETE,
                &format!("/{INDEX}/_doc/u2"),
                String::new(),
            )
            .await;
            refresh_index(&router).await;
            assert_out_of_window_prefixes(&state, &prefixes, layout).await;

            // Update u3 onto a new decade prefix: `194` loses it, `195` gains it.
            bulk_index_one(&router, "u3", &dated("u3", json!("19510101"), "19510101").1).await;
            assert_out_of_window_prefixes(&state, &prefixes, layout).await;

            // Reinsert u2 under a previously absent prefix.
            bulk_index_one(&router, "u2", &dated("u2", json!("18000101"), "18000101").1).await;
            assert_out_of_window_prefixes(&state, &prefixes, layout).await;
        });
    }
}

/// PR #29 review (P2): a selective clause ANDed with a very wide
/// out-of-window prefix (both orders), exact required/duplicate prefix
/// scores (1.0 / 2.0), and the same prefix under a terms aggregation, an
/// explicit field sort and `size: 0` counting — all against brute force.
#[test]
fn wide_prefix_beside_selective_clause_exact_scores_aggs_sort_and_count() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let mut name_counts: std::collections::BTreeMap<String, usize> =
        std::collections::BTreeMap::new();
    for (_, doc) in &docs {
        if let Some(nom) = doc["NOM"].as_str() {
            *name_counts.entry(nom.to_owned()).or_default() += 1;
        }
    }
    let rare_nom = name_counts
        .iter()
        .min_by_key(|(_, count)| *count)
        .expect("names")
        .0
        .to_lowercase();
    let prefix3 = docs[0].1["DATE_NAISSANCE"].as_str().expect("birth date")[..3].to_owned();
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let run = |body: &Value| {
                let request = parse_search_request(&body.to_string()).expect("parses");
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json")
            };

            // Selective `match` AND wide prefix `19`, in both clause orders.
            for must in [
                json!([{"prefix": {"DATE_NAISSANCE": "19"}}, {"match": {"NOM": rare_nom}}]),
                json!([{"match": {"NOM": rare_nom}}, {"prefix": {"DATE_NAISSANCE": "19"}}]),
            ] {
                let query = json!({"bool": {"must": must}});
                take_full_scan_fallbacks_for_test();
                let response = run(&json!({"query": query, "size": 10_000,
                                            "track_total_hits": true}));
                assert_eq!(
                    take_full_scan_fallbacks_for_test(),
                    0,
                    "{layout:?}: full scan"
                );
                assert_eq!(
                    hit_ids(&response),
                    brute_force(&state, &query),
                    "{layout:?}: selective AND wide"
                );
            }

            // Required prefix: every hit scores exactly 1.0.
            let query = json!({"bool": {"must": [{"prefix": {"DATE_NAISSANCE": prefix3}}]}});
            let response = run(&json!({"query": query, "size": 10_000}));
            let expected = brute_force(&state, &query);
            assert!(!expected.is_empty(), "{layout:?}: prefix matches");
            assert_eq!(hit_ids(&response), expected, "{layout:?}: must prefix");
            for hit in response["hits"]["hits"].as_array().expect("hits") {
                assert_eq!(hit["_score"].as_f64(), Some(1.0), "{layout:?}: must score");
            }

            // The same clause twice: scores sum to exactly 2.0 (and the
            // shared set is built once — scores prove the reuse).
            let query = json!({"bool": {"must": [
                {"prefix": {"DATE_NAISSANCE": prefix3}},
                {"prefix": {"DATE_NAISSANCE": prefix3}},
            ]}});
            let response = run(&json!({"query": query, "size": 10_000}));
            assert_eq!(
                hit_ids(&response),
                expected,
                "{layout:?}: duplicated prefix"
            );
            for hit in response["hits"]["hits"].as_array().expect("hits") {
                assert_eq!(
                    hit["_score"].as_f64(),
                    Some(2.0),
                    "{layout:?}: duplicate score"
                );
            }

            // Aggregations over the prefix match set + exact count.
            let query = json!({"prefix": {"DATE_NAISSANCE": prefix3}});
            let response = run(&json!({
                "query": query, "size": 0, "track_total_hits": true,
                "aggs": {"sexes": {"terms": {"field": "SEXE", "size": 10}}},
            }));
            let parsed = parse_search_request(&json!({"query": query}).to_string())
                .expect("oracle parses")
                .query
                .expect("query present");
            let mapping = state.index_mapping(INDEX).expect("mapping");
            let mut sexes: std::collections::BTreeMap<String, u64> =
                std::collections::BTreeMap::new();
            for document in state
                .documents(INDEX)
                .into_iter()
                .filter(|document| query_matches(&parsed, &document.source, &mapping))
            {
                if let Some(sexe) = document.source["SEXE"].as_str() {
                    *sexes.entry(sexe.to_owned()).or_default() += 1;
                }
            }
            assert_eq!(
                response["hits"]["total"]["value"],
                expected.len() as u64,
                "{layout:?}: agg total"
            );
            let mut buckets: std::collections::BTreeMap<String, u64> =
                std::collections::BTreeMap::new();
            for bucket in response["aggregations"]["sexes"]["buckets"]
                .as_array()
                .expect("buckets")
            {
                buckets.insert(
                    bucket["key"].as_str().expect("key").to_owned(),
                    bucket["doc_count"].as_u64().expect("doc_count"),
                );
            }
            assert_eq!(buckets, sexes, "{layout:?}: terms agg over prefix");

            // Explicit field sort over the prefix match set: ascending
            // birth date, ties in ascending internal order.
            let response = run(&json!({
                "query": query, "size": 10_000,
                "sort": [{"DATE_NAISSANCE_NORM": {"order": "asc"}}],
            }));
            let mut sorted: Vec<String> = state
                .documents(INDEX)
                .into_iter()
                .filter(|document| query_matches(&parsed, &document.source, &mapping))
                .collect::<Vec<_>>()
                .into_iter()
                .map(|document| document.id)
                .collect();
            // Order by the sort key over the stored sources (stable).
            let sources: std::collections::BTreeMap<String, String> = state
                .documents(INDEX)
                .into_iter()
                .map(|document| {
                    (
                        document.id.clone(),
                        document.source["DATE_NAISSANCE_NORM"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    )
                })
                .collect();
            sorted.sort_by(|left, right| sources[left].cmp(&sources[right]));
            let got: Vec<String> = response["hits"]["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .map(|hit| hit["_id"].as_str().expect("id").to_owned())
                .collect();
            assert_eq!(got, sorted, "{layout:?}: field-sorted prefix");
        });
    }
}

/// Review of 28a19e4, F1: a nested bool resolved inside `within` may come
/// back empty and exact (its unrestricted set would have been a superset,
/// it carries a `must_not`); the enclosing set is then exact. Its match set
/// must still equal the brute force, on every layout.
#[test]
fn a_nested_bool_emptied_by_its_restriction_keeps_the_match_set() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let query = json!({"bool": {
        "must": [{"match": {"NOM": "dupont"}}],
        "should": [
            {"bool": {"must": [{"match": {"NOM": "martin"}}],
                      "must_not": [{"match": {"SEXE": "F"}}]}},
            {"match": {"NOM": "dupont"}}
        ],
        "minimum_should_match": 1
    }});
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let request = parse_search_request(
                &json!({"query": query, "size": 10_000, "track_total_hits": true}).to_string(),
            )
            .expect("parses");
            let response =
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
            let expected = brute_force(&state, &query);
            assert!(!expected.is_empty(), "{layout:?}: corpus has no dupont");
            assert_eq!(hit_ids(&response), expected, "{layout:?}");
        });
    }
}

/// Review of f803627, F2: the `_source` prefix predicate matches each
/// scalar of an array, as ES (and the prefix postings) do, so a query that
/// still re-checks `_source` (here a `must_not`) keeps such a document.
#[test]
fn the_source_prefix_predicate_matches_array_elements() {
    let source = json!({"f": ["1801-03-01", 1945], "g": "ok", "o": {"x": "1945"}});
    assert!(prefix_field_matches(&source, "f", "1801"));
    assert!(prefix_field_matches(&source, "f", "1945"));
    assert!(!prefix_field_matches(&source, "f", "1946"));
    assert!(
        !prefix_field_matches(&source, "o", "1945"),
        "objects are not scalars"
    );
    assert!(prefix_field_matches(
        &json!({"f": "1945-03-01"}),
        "f",
        "1945"
    ));
}

/// Link lot 3 review F2: the fuzzy clause key is injective — the former
/// separator-joined string made these two clauses collide — and every
/// expansion parameter yields its own key.
#[test]
fn fuzzy_clause_keys_never_collide() {
    let clause = |field: &str, value: &str, edits: u8, prefix: usize, max: usize, tr: bool| {
        SearchQuery::Fuzzy {
            field: field.to_owned(),
            value: value.to_owned(),
            fuzziness: surch_search::fuzzy::Fuzziness::Edits(edits),
            operator: MatchOperator::Or,
            prefix_length: prefix,
            max_expansions: max,
            transpositions: tr,
            boost: 1.0,
        }
    };
    let keys: Vec<_> = [
        clause("a", "b\u{1f}charlie", 1, 0, 50, true),
        clause("a\u{1f}b", "charlie", 1, 0, 50, true),
        clause("a", "b", 1, 0, 50, true),
        clause("a", "b", 2, 0, 50, true),
        clause("a", "b", 1, 1, 50, true),
        clause("a", "b", 1, 0, 49, true),
        clause("a", "b", 1, 0, 50, false),
    ]
    .iter()
    .map(|query| super::fuzzy_clause_key(query).expect("fuzzy clause"))
    .collect();
    for (i, left) in keys.iter().enumerate() {
        for right in &keys[i + 1..] {
            assert_ne!(left, right);
        }
    }
    assert_eq!(
        super::fuzzy_clause_key(&SearchQuery::MatchAll { boost: 1.0 }),
        None
    );
}

/// Like [`send`] but keeps the HTTP status (the 500 assertions).
async fn send_status(
    router: &axum::Router,
    method: Method,
    uri: &str,
    body: String,
) -> (axum::http::StatusCode, Value) {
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
    response_payload(response).await
}

// Guard requests keep fault injection and counters on the same thread.
async fn guarded_search(state: &AppState, body: String) -> (axum::http::StatusCode, Value) {
    response_payload(super::search_with_test_instrumentation(state, INDEX, &body)).await
}

async fn guarded_count(state: &AppState, body: String) -> (axum::http::StatusCode, Value) {
    response_payload(crate::count::handle_count(
        &state.for_bounded_search(),
        INDEX,
        &body,
    ))
    .await
}

async fn response_payload(response: axum::response::Response) -> (axum::http::StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body readable");
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

/// PR #29 re-review (P1-2): a root wide prefix with an explicit field sort
/// takes the bounded field-sort top-K (sort keys in chunks, only the
/// window hydrated) like its bool-wrapped twin — never the general path's
/// full `_source` hydration of every match. Same window, order and total
/// as the general path (test-switch reference).
#[test]
fn root_prefix_with_field_sort_takes_the_bounded_topk_path() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    for (_, doc) in &docs {
        if let Some(date) = doc["DATE_NAISSANCE"].as_str() {
            *counts.entry(date[..3].to_owned()).or_default() += 1;
        }
    }
    let (prefix, wide) = counts
        .iter()
        .max_by_key(|(_, count)| *count)
        .expect("birth dates");
    assert!(*wide >= 50, "wide prefix {prefix}: {wide} docs");
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let query = json!({"prefix": {"DATE_NAISSANCE": prefix}});
            let mapping = state.index_mapping(INDEX).expect("mapping");
            let parsed = parse_search_request(&json!({"query": query}).to_string())
                .expect("oracle parses")
                .query
                .expect("query present");
            // Expected order: stable sort by DATE_NAISSANCE_NORM over the
            // stored (internal-id) order, as the general path produces.
            let mut expected: Vec<String> = state
                .documents(INDEX)
                .into_iter()
                .filter(|document| query_matches(&parsed, &document.source, &mapping))
                .map(|document| document.id)
                .collect();
            assert_eq!(expected.len(), *wide, "{layout:?}: oracle size");
            let sources: std::collections::BTreeMap<String, String> = state
                .documents(INDEX)
                .into_iter()
                .map(|document| {
                    (
                        document.id.clone(),
                        document.source["DATE_NAISSANCE_NORM"]
                            .as_str()
                            .unwrap_or_default()
                            .to_owned(),
                    )
                })
                .collect();
            expected.sort_by(|left, right| sources[left].cmp(&sources[right]));

            let body = json!({
                "query": query, "size": 25,
                "sort": [{"DATE_NAISSANCE_NORM": {"order": "asc"}}],
                "track_total_hits": true,
            });
            let request = parse_search_request(&body.to_string()).expect("parses");
            take_field_sort_topk_served_for_test();
            take_full_scan_fallbacks_for_test();
            let fast = serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
            assert_eq!(
                take_field_sort_topk_served_for_test(),
                1,
                "{layout:?} prefix {prefix}: not on the field-sort top-K path"
            );
            assert_eq!(
                take_full_scan_fallbacks_for_test(),
                0,
                "{layout:?}: full scan"
            );
            assert_eq!(
                fast["hits"]["total"]["value"], *wide as u64,
                "{layout:?}: total"
            );
            let got: Vec<String> = fast["hits"]["hits"]
                .as_array()
                .expect("hits")
                .iter()
                .map(|hit| hit["_id"].as_str().expect("id").to_owned())
                .collect();
            assert_eq!(got, expected[..25], "{layout:?}: sorted window");
            for hit in fast["hits"]["hits"].as_array().expect("hits") {
                assert!(
                    hit["_score"].is_null(),
                    "{layout:?}: field sort hides score"
                );
                assert!(hit["sort"].is_array(), "{layout:?}: sort values");
            }

            // General-path reference (dedicated path disabled): identical
            // hits (took aside).
            set_field_sort_topk_disabled_for_test(true);
            let reference =
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
            set_field_sort_topk_disabled_for_test(false);
            assert_eq!(fast["hits"], reference["hits"], "{layout:?}: sort parity");

            // `min_score` above the constant 1.0 empties the result on the
            // same bounded path.
            let mut filtered_body = body.clone();
            filtered_body["min_score"] = json!(2.0);
            let filtered_request =
                parse_search_request(&filtered_body.to_string()).expect("parses");
            let filtered = serde_json::to_value(run_search(&state, &indices, &filtered_request))
                .expect("json");
            assert_eq!(
                filtered["hits"]["total"]["value"], 0,
                "{layout:?}: min_score total"
            );
            assert!(filtered["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
        });
    }
}

/// PR #29 re-review (P2-2): a root `prefix` is an ES constant-score query
/// — hits carry `_score: 1.0` under the score sort, `max_score` is 1.0,
/// and `min_score` filters on that constant (kept at 0.5, emptied at 2.0),
/// on the exact top-K path and on the general path alike.
#[test]
fn root_prefix_scores_its_constant_and_honours_min_score() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let prefix3 = docs[0].1["DATE_NAISSANCE"].as_str().expect("birth date")[..3].to_owned();
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let query = json!({"prefix": {"DATE_NAISSANCE": prefix3}});
            let expected = brute_force(&state, &query);
            assert!(!expected.is_empty(), "{layout:?}: prefix matches");
            let run = |body: &Value| {
                let request = parse_search_request(&body.to_string()).expect("parses");
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json")
            };

            let response = run(&json!({"query": query, "size": 10,
                                        "track_total_hits": true}));
            assert_eq!(
                response["hits"]["total"]["value"],
                expected.len() as u64,
                "{layout:?}: total"
            );
            assert_eq!(
                response["hits"]["max_score"],
                json!(1.0),
                "{layout:?}: max_score"
            );
            for hit in response["hits"]["hits"].as_array().expect("hits") {
                assert_eq!(hit["_score"], json!(1.0), "{layout:?}: hit score");
            }

            let kept = run(&json!({"query": query, "size": 10, "min_score": 0.5,
                                   "track_total_hits": true}));
            assert_eq!(
                kept["hits"]["total"]["value"],
                expected.len() as u64,
                "{layout:?}: min_score 0.5 keeps all"
            );
            let dropped = run(&json!({"query": query, "size": 10, "min_score": 2.0,
                                      "track_total_hits": true}));
            assert_eq!(
                dropped["hits"]["total"]["value"], 0,
                "{layout:?}: min_score 2.0 drops all"
            );
            assert!(dropped["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert!(
                dropped["hits"]["max_score"].is_null(),
                "{layout:?}: max_score"
            );

            // General-path reference (exact top-K disabled): same scores.
            set_exact_prefix_topk_disabled_for_test(true);
            let reference = run(&json!({"query": query, "size": 10,
                                         "track_total_hits": true}));
            set_exact_prefix_topk_disabled_for_test(false);
            assert_eq!(
                reference["hits"]["max_score"],
                json!(1.0),
                "{layout:?}: reference max_score"
            );
            for hit in reference["hits"]["hits"].as_array().expect("hits") {
                assert_eq!(hit["_score"], json!(1.0), "{layout:?}: reference score");
            }
            assert_eq!(
                response["hits"]["hits"], reference["hits"]["hits"],
                "{layout:?}: score parity"
            );
        });
    }
}

/// PR #131 (es-oracle pass 8): root `exists` and bare `function_score`
/// wrappers around `range`/`exists` score their ES constant (`1.0`, or the
/// `function_score` boost) under the default score sort, honour `min_score`
/// (including with `terms` aggs), null `max_score` on `size: 0` or empty
/// results, and preserve parity between `run_topk_exact_bool` and the general
/// path.
#[test]
fn root_exists_and_function_score_constant_queries_score_and_honour_min_score() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs: Vec<(String, Value)> = (0..120)
        .map(|n| {
            let uid = format!("uid{n:05}");
            let mut source = json!({
                "UID": uid,
                "NOM": NOMS[n % NOMS.len()],
                "SEXE": if n % 2 == 0 { "M" } else { "F" },
                "DATE_NAISSANCE": format!("{}{:02}{:02}", 1920 + n % 60, 1 + n % 12, 1 + n % 28),
                "DATE_NAISSANCE_NORM": format!("{}{:02}{:02}", 1920 + n % 60, 1 + n % 12, 1 + n % 28),
            });
            if n % 2 == 0 {
                source["AGE_DECES"] = json!(20 + (n % 80));
            }
            (uid, source)
        })
        .collect();
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let run = |body: &Value| {
                let request = parse_search_request(&body.to_string()).expect("parses");
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json")
            };

            // 1. Root `exists` (matching subset + empty field).
            let exists_query = json!({"exists": {"field": "AGE_DECES"}});
            let expected_exists = brute_force(&state, &exists_query);
            assert!(!expected_exists.is_empty(), "{layout:?}: exists matches");
            assert!(
                expected_exists.len() < docs.len(),
                "{layout:?}: exists matches a strict subset"
            );

            let plain = run(&json!({
                "query": exists_query,
                "size": 10,
                "track_total_hits": true
            }));
            assert_eq!(
                plain["hits"]["total"]["value"],
                expected_exists.len() as u64,
                "{layout:?}: exists total"
            );
            assert_eq!(
                plain["hits"]["max_score"],
                json!(1.0),
                "{layout:?}: exists max_score"
            );
            for hit in plain["hits"]["hits"].as_array().expect("hits") {
                assert_eq!(hit["_score"], json!(1.0), "{layout:?}: exists _score");
            }

            let kept = run(&json!({
                "query": exists_query,
                "size": 10,
                "min_score": 0.5,
                "track_total_hits": true
            }));
            assert_eq!(
                kept["hits"]["total"]["value"],
                expected_exists.len() as u64,
                "{layout:?}: exists min_score 0.5 keeps all"
            );
            assert_eq!(kept["hits"]["max_score"], json!(1.0));

            let dropped = run(&json!({
                "query": exists_query,
                "size": 10,
                "min_score": 2.0,
                "track_total_hits": true
            }));
            assert_eq!(
                dropped["hits"]["total"]["value"], 0,
                "{layout:?}: exists min_score 2.0 drops all"
            );
            assert!(dropped["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert!(
                dropped["hits"]["max_score"].is_null(),
                "{layout:?}: exists dropped max_score"
            );

            let size_zero = run(&json!({
                "query": exists_query,
                "size": 0,
                "track_total_hits": true
            }));
            assert_eq!(
                size_zero["hits"]["total"]["value"],
                expected_exists.len() as u64
            );
            assert!(size_zero["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert!(size_zero["hits"]["max_score"].is_null());

            let empty_exists = run(&json!({
                "query": {"exists": {"field": "DATE_DECES"}},
                "size": 10,
                "track_total_hits": true
            }));
            assert_eq!(empty_exists["hits"]["total"]["value"], 0);
            assert!(empty_exists["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert!(empty_exists["hits"]["max_score"].is_null());

            // 2. Bare `function_score` (no `functions`) over `range` and `exists`,
            //    with default boost (1.0) and boost 2.0, fast vs general parity.
            let range_query = json!({"range": {"AGE_DECES": {"gte": 40, "lte": 70}}});
            for (name, inner, expect_exact_bool) in [
                ("range", range_query.clone(), true),
                ("exists", exists_query.clone(), false),
            ] {
                let expected = brute_force(&state, &inner);
                assert!(!expected.is_empty(), "{layout:?} {name}: inner matches");
                for (boost, expected_score, keep_min, drop_min) in
                    [(None, 1.0, 0.5, 2.0), (Some(2.0), 2.0, 1.5, 2.5)]
                {
                    let mut fs = json!({"query": inner});
                    if let Some(b) = boost {
                        fs["boost"] = json!(b);
                    }
                    let wrapped = json!({"function_score": fs});
                    let body = json!({
                        "query": wrapped,
                        "size": 10,
                        "track_total_hits": true
                    });

                    take_exact_bool_topk_served_for_test();
                    let fast = run(&body);
                    let served = take_exact_bool_topk_served_for_test();
                    if expect_exact_bool {
                        assert_eq!(
                            served, 1,
                            "{layout:?} {name} boost={boost:?}: exact bool top-K serves function_score/range"
                        );
                    }
                    set_exact_bool_topk_disabled_for_test(true);
                    let reference = run(&body);
                    set_exact_bool_topk_disabled_for_test(false);
                    assert_eq!(
                        fast["hits"], reference["hits"],
                        "{layout:?} {name} boost={boost:?}: fast vs general parity"
                    );
                    assert_eq!(fast["hits"]["total"]["value"], expected.len() as u64);
                    assert_eq!(fast["hits"]["max_score"], json!(expected_score));
                    for hit in fast["hits"]["hits"].as_array().expect("hits") {
                        assert_eq!(hit["_score"], json!(expected_score));
                    }

                    let kept = run(&json!({
                        "query": wrapped,
                        "size": 10,
                        "min_score": keep_min,
                        "track_total_hits": true
                    }));
                    assert_eq!(kept["hits"]["total"]["value"], expected.len() as u64);
                    assert_eq!(kept["hits"]["max_score"], json!(expected_score));

                    let dropped = run(&json!({
                        "query": wrapped,
                        "size": 10,
                        "min_score": drop_min,
                        "track_total_hits": true
                    }));
                    assert_eq!(dropped["hits"]["total"]["value"], 0);
                    assert!(dropped["hits"]["hits"]
                        .as_array()
                        .is_some_and(Vec::is_empty));
                    assert!(dropped["hits"]["max_score"].is_null());
                }
            }

            // 3. `terms` aggregation with `min_score` on root `range` / `exists`.
            for (name, query) in [("range", range_query), ("exists", exists_query)] {
                let expected = brute_force(&state, &query);
                let kept_agg = run(&json!({
                    "query": query,
                    "size": 0,
                    "min_score": 0.5,
                    "track_total_hits": true,
                    "aggs": {"sex": {"terms": {"field": "SEXE"}}}
                }));
                assert_eq!(
                    kept_agg["hits"]["total"]["value"],
                    expected.len() as u64,
                    "{layout:?} {name}: agg min_score 0.5 total"
                );
                assert!(kept_agg["hits"]["max_score"].is_null());
                let bucket_sum: u64 = kept_agg["aggregations"]["sex"]["buckets"]
                    .as_array()
                    .expect("buckets")
                    .iter()
                    .map(|b| b["doc_count"].as_u64().expect("doc_count"))
                    .sum();
                assert_eq!(bucket_sum, expected.len() as u64);

                let dropped_agg = run(&json!({
                    "query": query,
                    "size": 0,
                    "min_score": 2.0,
                    "track_total_hits": true,
                    "aggs": {"sex": {"terms": {"field": "SEXE"}}}
                }));
                assert_eq!(
                    dropped_agg["hits"]["total"]["value"], 0,
                    "{layout:?} {name}: agg min_score 2.0 total"
                );
                assert!(dropped_agg["hits"]["max_score"].is_null());
                assert!(dropped_agg["aggregations"]["sex"]["buckets"]
                    .as_array()
                    .is_some_and(Vec::is_empty));
            }
        });
    }
}

/// PR #133 (es-oracle pass 9, RED run 53146542845): root `terms`, `wildcard`,
/// `geo_distance`, `geo_bounding_box`, and `geo_polygon` (plus bare
/// `function_score` over `terms` / `wildcard`) score their ES constant
/// (`1.0`, or the `function_score` boost) under the default score sort,
/// honour `min_score` (including with `terms` aggs), and match ES `max_score`
/// semantics on `size: 0`, `from > total`, and empty results across all three
/// layouts.
#[test]
fn root_terms_wildcard_and_geo_score_their_constant_and_honour_min_score() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(120);
    let indices = [INDEX.to_owned()];

    let leaf_cases = [
        (
            "terms",
            json!({"terms": {"DEPARTEMENT_NAISSANCE": ["75", "69"]}}),
            json!({"terms": {"DEPARTEMENT_NAISSANCE": ["99"]}}),
        ),
        (
            "wildcard",
            json!({"wildcard": {"NOM": "du*"}}),
            json!({"wildcard": {"NOM": "zzz*"}}),
        ),
        (
            "geo_distance",
            json!({"geo_distance": {"distance": "50km", "GEOPOINT_NAISSANCE": {"lat": 48.8566, "lon": 2.3522}}}),
            json!({"geo_distance": {"distance": "10km", "GEOPOINT_NAISSANCE": {"lat": 0.0, "lon": 0.0}}}),
        ),
        (
            "geo_bounding_box",
            json!({"geo_bounding_box": {"GEOPOINT_NAISSANCE": {
                "top_left": {"lat": 49.5, "lon": 1.5},
                "bottom_right": {"lat": 45.0, "lon": 5.5}
            }}}),
            json!({"geo_bounding_box": {"GEOPOINT_NAISSANCE": {
                "top_left": {"lat": 10.0, "lon": 0.0},
                "bottom_right": {"lat": 5.0, "lon": 5.0}
            }}}),
        ),
        (
            "geo_polygon",
            json!({"geo_polygon": {"GEOPOINT_NAISSANCE": {"points": [
                {"lat": 48.0, "lon": 1.0},
                {"lat": 48.0, "lon": 3.5},
                {"lat": 49.5, "lon": 3.5},
                {"lat": 49.5, "lon": 1.0}
            ]}}}),
            json!({"geo_polygon": {"GEOPOINT_NAISSANCE": {"points": [
                {"lat": 5.0, "lon": 0.0},
                {"lat": 5.0, "lon": 5.0},
                {"lat": 10.0, "lon": 5.0}
            ]}}}),
        ),
    ];

    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let run = |body: &Value| {
                let request = parse_search_request(&body.to_string()).expect("parses");
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json")
            };

            for (name, query, empty_query) in &leaf_cases {
                let expected = brute_force(&state, query);
                assert!(!expected.is_empty(), "{layout:?} {name}: must match");
                assert!(
                    expected.len() < docs.len(),
                    "{layout:?} {name}: strict subset"
                );

                let plain = run(&json!({
                    "query": query,
                    "size": 10,
                    "track_total_hits": true
                }));
                assert_eq!(
                    plain["hits"]["total"]["value"],
                    expected.len() as u64,
                    "{layout:?} {name}: total"
                );
                assert_eq!(
                    plain["hits"]["max_score"],
                    json!(1.0),
                    "{layout:?} {name}: max_score"
                );
                let hits = plain["hits"]["hits"].as_array().expect("hits");
                assert!(!hits.is_empty(), "{layout:?} {name}: non-empty page");
                for hit in hits {
                    assert_eq!(hit["_score"], json!(1.0), "{layout:?} {name}: _score");
                }

                let kept = run(&json!({
                    "query": query,
                    "size": 10,
                    "min_score": 0.5,
                    "track_total_hits": true
                }));
                assert_eq!(
                    kept["hits"]["total"]["value"],
                    expected.len() as u64,
                    "{layout:?} {name}: min_score 0.5 keeps all"
                );
                assert_eq!(kept["hits"]["max_score"], json!(1.0));

                let dropped = run(&json!({
                    "query": query,
                    "size": 10,
                    "min_score": 2.0,
                    "track_total_hits": true
                }));
                assert_eq!(
                    dropped["hits"]["total"]["value"], 0,
                    "{layout:?} {name}: min_score 2.0 drops all"
                );
                assert!(dropped["hits"]["hits"]
                    .as_array()
                    .is_some_and(Vec::is_empty));
                assert!(dropped["hits"]["max_score"].is_null());

                let size_zero = run(&json!({
                    "query": query,
                    "size": 0,
                    "track_total_hits": true
                }));
                assert_eq!(size_zero["hits"]["total"]["value"], expected.len() as u64);
                assert!(size_zero["hits"]["hits"]
                    .as_array()
                    .is_some_and(Vec::is_empty));
                assert!(size_zero["hits"]["max_score"].is_null());

                let past_end = run(&json!({
                    "query": query,
                    "from": 9_000,
                    "size": 10,
                    "track_total_hits": true
                }));
                assert_eq!(past_end["hits"]["total"]["value"], expected.len() as u64);
                assert!(past_end["hits"]["hits"]
                    .as_array()
                    .is_some_and(Vec::is_empty));
                assert_eq!(past_end["hits"]["max_score"], json!(1.0));

                let empty = run(&json!({
                    "query": empty_query,
                    "size": 10,
                    "track_total_hits": true
                }));
                assert_eq!(empty["hits"]["total"]["value"], 0);
                assert!(empty["hits"]["hits"].as_array().is_some_and(Vec::is_empty));
                assert!(empty["hits"]["max_score"].is_null());

                let kept_agg = run(&json!({
                    "query": query,
                    "size": 0,
                    "min_score": 0.5,
                    "track_total_hits": true,
                    "aggs": {"sex": {"terms": {"field": "SEXE"}}}
                }));
                assert_eq!(
                    kept_agg["hits"]["total"]["value"],
                    expected.len() as u64,
                    "{layout:?} {name}: agg min_score 0.5"
                );
                assert!(kept_agg["hits"]["max_score"].is_null());
                let bucket_sum: u64 = kept_agg["aggregations"]["sex"]["buckets"]
                    .as_array()
                    .expect("buckets")
                    .iter()
                    .map(|b| b["doc_count"].as_u64().expect("doc_count"))
                    .sum();
                assert_eq!(bucket_sum, expected.len() as u64);

                let dropped_agg = run(&json!({
                    "query": query,
                    "size": 0,
                    "min_score": 2.0,
                    "track_total_hits": true,
                    "aggs": {"sex": {"terms": {"field": "SEXE"}}}
                }));
                assert_eq!(
                    dropped_agg["hits"]["total"]["value"], 0,
                    "{layout:?} {name}: agg min_score 2.0"
                );
                assert!(dropped_agg["hits"]["max_score"].is_null());
                assert!(dropped_agg["aggregations"]["sex"]["buckets"]
                    .as_array()
                    .is_some_and(Vec::is_empty));
            }

            // Bare `function_score` (no `functions`) over `terms` and `wildcard`
            // with default boost (1.0), 2.0, and 0.0.
            for (name, inner) in [("terms", &leaf_cases[0].1), ("wildcard", &leaf_cases[1].1)] {
                let expected = brute_force(&state, inner);
                for (boost, expected_score, keep_min, drop_min) in [
                    (None, 1.0, 0.5, 2.0),
                    (Some(2.0), 2.0, 1.5, 2.5),
                    (Some(0.0), 0.0, 0.0, 0.1),
                ] {
                    let mut fs = json!({"query": inner});
                    if let Some(b) = boost {
                        fs["boost"] = json!(b);
                    }
                    let wrapped = json!({"function_score": fs});

                    let plain = run(&json!({
                        "query": wrapped,
                        "size": 10,
                        "track_total_hits": true
                    }));
                    assert_eq!(
                        plain["hits"]["total"]["value"],
                        expected.len() as u64,
                        "{layout:?} function_score/{name} boost={boost:?}: total"
                    );
                    assert_eq!(
                        plain["hits"]["max_score"],
                        json!(expected_score),
                        "{layout:?} function_score/{name} boost={boost:?}: max_score"
                    );
                    for hit in plain["hits"]["hits"].as_array().expect("hits") {
                        assert_eq!(
                            hit["_score"],
                            json!(expected_score),
                            "{layout:?} function_score/{name} boost={boost:?}: _score"
                        );
                    }

                    let kept = run(&json!({
                        "query": wrapped,
                        "size": 10,
                        "min_score": keep_min,
                        "track_total_hits": true
                    }));
                    assert_eq!(kept["hits"]["total"]["value"], expected.len() as u64);
                    assert_eq!(kept["hits"]["max_score"], json!(expected_score));

                    let dropped = run(&json!({
                        "query": wrapped,
                        "size": 10,
                        "min_score": drop_min,
                        "track_total_hits": true
                    }));
                    assert_eq!(dropped["hits"]["total"]["value"], 0);
                    assert!(dropped["hits"]["hits"]
                        .as_array()
                        .is_some_and(Vec::is_empty));
                    assert!(dropped["hits"]["max_score"].is_null());

                    let size_zero = run(&json!({
                        "query": wrapped,
                        "size": 0,
                        "track_total_hits": true
                    }));
                    assert_eq!(size_zero["hits"]["total"]["value"], expected.len() as u64);
                    assert!(size_zero["hits"]["max_score"].is_null());

                    let past_end = run(&json!({
                        "query": wrapped,
                        "from": 9_000,
                        "size": 10,
                        "track_total_hits": true
                    }));
                    assert_eq!(past_end["hits"]["total"]["value"], expected.len() as u64);
                    assert!(past_end["hits"]["hits"]
                        .as_array()
                        .is_some_and(Vec::is_empty));
                    assert_eq!(past_end["hits"]["max_score"], json!(expected_score));
                }
            }
        });
    }
}

/// PR #133 (audit §4.4): enabling `is_scoring_query` on `Geo*` unlocks
/// `run_topk_exact_bool`, `run_topk_field_sort`, `run_topk_keyword_sort`,
/// and `run_doc_values_aggregations` for bare `Geo*` and `FunctionScore(Geo*)`.
/// Verify each unlocked fast path serves its shapes and matches the general
/// path byte-for-byte on `hits` and `aggregations` across all three layouts.
#[test]
fn geo_and_function_score_geo_unlocked_fast_paths_match_general_path() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(120);
    let indices = [INDEX.to_owned()];

    let geo_cases = [
        (
            "geo_distance",
            json!({"geo_distance": {"distance": "50km", "GEOPOINT_NAISSANCE": {"lat": 48.8566, "lon": 2.3522}}}),
        ),
        (
            "geo_bounding_box",
            json!({"geo_bounding_box": {"GEOPOINT_NAISSANCE": {
                "top_left": {"lat": 49.5, "lon": 1.5},
                "bottom_right": {"lat": 45.0, "lon": 5.5}
            }}}),
        ),
        (
            "geo_polygon",
            json!({"geo_polygon": {"GEOPOINT_NAISSANCE": {"points": [
                {"lat": 48.0, "lon": 1.0},
                {"lat": 48.0, "lon": 3.5},
                {"lat": 49.5, "lon": 3.5},
                {"lat": 49.5, "lon": 1.0}
            ]}}}),
        ),
    ];
    let boosts = [
        (None, 1.0, 0.5, 2.0),
        (Some(2.0), 2.0, 1.5, 2.5),
        (Some(0.0), 0.0, 0.0, 0.1),
    ];

    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let run = |body: &Value| {
                let request = parse_search_request(&body.to_string()).expect("parses");
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json")
            };
            let run_general = |body: &Value| {
                set_exact_bool_topk_disabled_for_test(true);
                set_field_sort_topk_disabled_for_test(true);
                set_keyword_sort_topk_disabled_for_test(true);
                set_streaming_terms_disabled_for_test(true);
                super::doc_values_aggs::set_doc_values_aggs_override_for_test(Some(false));
                let reference = run(body);
                super::doc_values_aggs::set_doc_values_aggs_override_for_test(None);
                set_streaming_terms_disabled_for_test(false);
                set_keyword_sort_topk_disabled_for_test(false);
                set_field_sort_topk_disabled_for_test(false);
                set_exact_bool_topk_disabled_for_test(false);
                reference
            };

            for (name, geo_query) in &geo_cases {
                let expected = brute_force(&state, geo_query);
                assert!(!expected.is_empty(), "{layout:?} {name}: must match");

                // 1. Bare `Geo*` on `run_topk_keyword_sort` (`NOM.raw` asc)
                //    with `track_scores`, `_score` sort clause, and `min_score`.
                for body in [
                    json!({"query": geo_query, "sort": [{"NOM.raw": "asc"}], "size": 10,
                           "track_scores": true, "track_total_hits": true}),
                    json!({"query": geo_query, "sort": [{"NOM.raw": "asc"}, {"_score": "desc"}],
                           "size": 10, "track_total_hits": true}),
                    json!({"query": geo_query, "sort": [{"NOM.raw": "asc"}], "size": 10,
                           "min_score": 0.5, "track_scores": true, "track_total_hits": true}),
                    json!({"query": geo_query, "sort": [{"NOM.raw": "asc"}], "size": 10,
                           "min_score": 2.0, "track_scores": true, "track_total_hits": true}),
                    json!({"query": geo_query, "sort": [{"NOM.raw": "asc"}], "size": 0,
                           "track_scores": true, "track_total_hits": true}),
                    json!({"query": geo_query, "sort": [{"NOM.raw": "asc"}], "from": 9_000,
                           "size": 10, "track_scores": true, "track_total_hits": true}),
                ] {
                    take_keyword_sort_topk_served_for_test();
                    let fast = run(&body);
                    assert_eq!(
                        take_keyword_sort_topk_served_for_test(),
                        1,
                        "{layout:?} bare {name}: keyword sort must serve {body}"
                    );
                    let reference = run_general(&body);
                    assert_eq!(
                        fast["hits"], reference["hits"],
                        "{layout:?} bare {name}: keyword sort parity {body}"
                    );
                }

                // 2. Bare `Geo*` on `run_doc_values_aggregations` (`size: 0` + `min_score`).
                for (min_score, expect_total) in [(0.5, expected.len() as u64), (2.0, 0)] {
                    let body = json!({
                        "query": geo_query,
                        "size": 0,
                        "min_score": min_score,
                        "track_total_hits": true,
                        "aggs": {"sex": {"terms": {"field": "SEXE"}}}
                    });
                    super::doc_values_aggs::set_doc_values_aggs_override_for_test(Some(true));
                    super::doc_values_aggs::take_doc_values_aggs_served_for_test();
                    let fast = run(&body);
                    let served = super::doc_values_aggs::take_doc_values_aggs_served_for_test();
                    super::doc_values_aggs::set_doc_values_aggs_override_for_test(None);
                    assert_eq!(
                        served, 1,
                        "{layout:?} bare {name}: doc_values_aggs must serve {body}"
                    );
                    let reference = run_general(&body);
                    assert_eq!(
                        fast["hits"], reference["hits"],
                        "{layout:?} bare {name}: doc_values_aggs hits parity {body}"
                    );
                    assert_eq!(
                        fast["aggregations"], reference["aggregations"],
                        "{layout:?} bare {name}: doc_values_aggs aggs parity {body}"
                    );
                    assert_eq!(fast["hits"]["total"]["value"], expect_total);
                }

                // 3. `FunctionScore(functions: [], Geo*)` across boosts (absent / 2.0 / 0.0)
                //    on `run_topk_exact_bool`, `run_topk_field_sort`, `run_topk_keyword_sort`,
                //    and `run_doc_values_aggregations`.
                for (boost, expected_score, keep_min, drop_min) in boosts {
                    let mut fs = json!({"query": geo_query});
                    if let Some(b) = boost {
                        fs["boost"] = json!(b);
                    }
                    let wrapped = json!({"function_score": fs});

                    // 3a. `run_topk_exact_bool` (default score sort).
                    for (label, body, expect_total, expect_max) in [
                        (
                            "plain",
                            json!({"query": wrapped, "size": 10, "track_total_hits": true}),
                            expected.len() as u64,
                            json!(expected_score),
                        ),
                        (
                            "min_keep",
                            json!({"query": wrapped, "size": 10, "min_score": keep_min,
                                   "track_total_hits": true}),
                            expected.len() as u64,
                            json!(expected_score),
                        ),
                        (
                            "min_drop",
                            json!({"query": wrapped, "size": 10, "min_score": drop_min,
                                   "track_total_hits": true}),
                            0,
                            Value::Null,
                        ),
                        (
                            "size_0",
                            json!({"query": wrapped, "size": 0, "track_total_hits": true}),
                            expected.len() as u64,
                            Value::Null,
                        ),
                        (
                            "from_gt_total",
                            json!({"query": wrapped, "from": 9_000, "size": 10,
                                   "track_total_hits": true}),
                            expected.len() as u64,
                            json!(expected_score),
                        ),
                    ] {
                        take_exact_bool_topk_served_for_test();
                        let fast = run(&body);
                        assert_eq!(
                            take_exact_bool_topk_served_for_test(),
                            1,
                            "{layout:?} fs/{name} boost={boost:?} {label}: exact_bool must serve"
                        );
                        let reference = run_general(&body);
                        assert_eq!(
                            fast["hits"], reference["hits"],
                            "{layout:?} fs/{name} boost={boost:?} {label}: exact_bool parity"
                        );
                        assert_eq!(fast["hits"]["total"]["value"], expect_total);
                        assert_eq!(fast["hits"]["max_score"], expect_max);
                        for hit in fast["hits"]["hits"].as_array().expect("hits") {
                            assert_eq!(hit["_score"], json!(expected_score));
                        }
                    }

                    // 3b. `run_topk_field_sort` (numeric `AGE_DECES` sort).
                    for body in [
                        json!({"query": wrapped, "sort": [{"AGE_DECES": "asc"}], "size": 10,
                               "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"AGE_DECES": "asc"}], "size": 10,
                               "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"AGE_DECES": "asc"}, {"_score": "desc"}],
                               "size": 10, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"AGE_DECES": "asc"}], "size": 10,
                               "min_score": keep_min, "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"AGE_DECES": "asc"}], "size": 10,
                               "min_score": drop_min, "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"AGE_DECES": "asc"}], "size": 0,
                               "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"AGE_DECES": "asc"}], "from": 9_000,
                               "size": 10, "track_scores": true, "track_total_hits": true}),
                    ] {
                        take_field_sort_topk_served_for_test();
                        let fast = run(&body);
                        assert_eq!(
                            take_field_sort_topk_served_for_test(),
                            1,
                            "{layout:?} fs/{name} boost={boost:?}: field_sort must serve {body}"
                        );
                        let reference = run_general(&body);
                        assert_eq!(
                            fast["hits"], reference["hits"],
                            "{layout:?} fs/{name} boost={boost:?}: field_sort parity {body}"
                        );
                    }

                    // 3c. `run_topk_keyword_sort` (stored `NOM.raw` column).
                    for body in [
                        json!({"query": wrapped, "sort": [{"NOM.raw": "asc"}], "size": 10,
                               "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"NOM.raw": "asc"}, {"_score": "desc"}],
                               "size": 10, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"NOM.raw": "asc"}], "size": 10,
                               "min_score": keep_min, "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"NOM.raw": "asc"}], "size": 10,
                               "min_score": drop_min, "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"NOM.raw": "asc"}], "size": 0,
                               "track_scores": true, "track_total_hits": true}),
                        json!({"query": wrapped, "sort": [{"NOM.raw": "asc"}], "from": 9_000,
                               "size": 10, "track_scores": true, "track_total_hits": true}),
                    ] {
                        take_keyword_sort_topk_served_for_test();
                        let fast = run(&body);
                        assert_eq!(
                            take_keyword_sort_topk_served_for_test(),
                            1,
                            "{layout:?} fs/{name} boost={boost:?}: keyword_sort must serve {body}"
                        );
                        let reference = run_general(&body);
                        assert_eq!(
                            fast["hits"], reference["hits"],
                            "{layout:?} fs/{name} boost={boost:?}: keyword_sort parity {body}"
                        );
                    }

                    // 3d. `run_doc_values_aggregations` (`size: 0` + `min_score`).
                    for (min_score, expect_total) in
                        [(keep_min, expected.len() as u64), (drop_min, 0)]
                    {
                        let body = json!({
                            "query": wrapped,
                            "size": 0,
                            "min_score": min_score,
                            "track_total_hits": true,
                            "aggs": {"sex": {"terms": {"field": "SEXE"}}}
                        });
                        super::doc_values_aggs::set_doc_values_aggs_override_for_test(Some(true));
                        super::doc_values_aggs::take_doc_values_aggs_served_for_test();
                        let fast = run(&body);
                        let served = super::doc_values_aggs::take_doc_values_aggs_served_for_test();
                        super::doc_values_aggs::set_doc_values_aggs_override_for_test(None);
                        assert_eq!(
                            served, 1,
                            "{layout:?} fs/{name} boost={boost:?}: doc_values_aggs must serve {body}"
                        );
                        let reference = run_general(&body);
                        assert_eq!(
                            fast["hits"], reference["hits"],
                            "{layout:?} fs/{name} boost={boost:?}: doc_values_aggs hits parity {body}"
                        );
                        assert_eq!(
                            fast["aggregations"], reference["aggregations"],
                            "{layout:?} fs/{name} boost={boost:?}: doc_values_aggs aggs parity {body}"
                        );
                        assert_eq!(fast["hits"]["total"]["value"], expect_total);
                    }
                }
            }
        });
    }
}

/// PR #29 re-review (P1-3), reduced in round 6 (review #14.19): only
/// `/_count` on a single root exact prefix counts from the checked
/// term/prefix set — proved by the construction counter (the term
/// union is built, no `_source` scan of the whole index serves the
/// count) — on all three layouts. A bool of exact prefixes and a
/// non-exact prefix take exactly `main`'s path (no set built, same
/// answer as the brute force).
#[test]
fn count_endpoint_counts_exact_prefix_from_candidates() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (router, state) = build(layout, &docs).await;
            let count = |body: Value| guarded_count(&state, body.to_string());

            // Root exact (out-of-window) prefix.
            let query = json!({"prefix": {"DATE_NAISSANCE": "19"}});
            let expected = brute_force(&state, &query).len() as u64;
            assert!(expected > 0, "{layout:?}: prefix 19 matches");
            take_exact_prefix_constructions_for_test();
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: root prefix count");
            assert_eq!(
                take_exact_prefix_constructions_for_test(),
                1,
                "{layout:?}: counted from the built candidate set"
            );

            // Bool of two exact prefixes (wide AND narrow): not a
            // single root prefix, so exactly `main`'s path answers —
            // no exact-prefix set is built and the count is the brute
            // force.
            let bool_query = json!({"bool": {"must": [
                {"prefix": {"DATE_NAISSANCE": "19"}},
                {"prefix": {"DATE_NAISSANCE": "194"}},
            ]}});
            let expected = brute_force(&state, &bool_query).len() as u64;
            take_exact_prefix_constructions_for_test();
            let (status, body) = count(json!({"query": bool_query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: bool prefix count");
            assert_eq!(
                take_exact_prefix_constructions_for_test(),
                0,
                "{layout:?}: bool prefix count must not build an exact-prefix set"
            );

            // Non-exact prefix (NOM has no index_prefixes): current path,
            // same answer as brute force.
            let query = json!({"prefix": {"NOM": "dupo"}});
            let expected = brute_force(&state, &query).len() as u64;
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: inexact prefix count");

            // Round-7 P2: the same root prefix count across a delete, a
            // replace that leaves the set, a replace that re-enters it and a
            // final recount — each compared with the brute force.
            let query = json!({"prefix": {"DATE_NAISSANCE": "19"}});
            let expected = brute_force(&state, &query).len() as u64;
            assert!(expected > 2, "{layout:?}: prefix 19 matches");
            let (deleted, replaced) = (docs[0].0.as_str(), docs[1].0.as_str());
            assert!(
                brute_force(&state, &query).contains(deleted),
                "{layout:?}: {deleted} is in the prefix set"
            );

            // The document routes expose no `DELETE /{INDEX}/_doc/{id}`: a
            // document is deleted through the bulk API.
            let deleted_body = send(
                &router,
                Method::POST,
                &format!("/{INDEX}/_bulk"),
                format!("{{\"delete\":{{\"_id\":\"{deleted}\"}}}}\n"),
            )
            .await;
            assert_eq!(
                deleted_body["errors"], false,
                "{layout:?}: bulk delete {deleted_body:?}"
            );
            refresh_index(&router).await;
            let expected = expected - 1;
            take_exact_prefix_constructions_for_test();
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: count after delete");
            assert_eq!(
                take_exact_prefix_constructions_for_test(),
                1,
                "{layout:?}: count after delete still reads the exact set"
            );
            assert_eq!(
                brute_force(&state, &query).len() as u64,
                expected,
                "{layout:?}: brute force after delete"
            );

            let original = docs[1].1.clone();
            let mut replaced_source = original.clone();
            replaced_source["DATE_NAISSANCE"] = json!("20000101");
            replaced_source["DATE_NAISSANCE_NORM"] = json!("20000101");
            bulk_index_one(&router, replaced, &replaced_source).await;
            let expected = expected - 1;
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["count"], expected,
                "{layout:?}: count after the replace left the set"
            );

            bulk_index_one(&router, replaced, &original).await;
            let expected = expected + 1;
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["count"], expected,
                "{layout:?}: recount after the replace re-entered the set"
            );
            assert_eq!(
                brute_force(&state, &query).len() as u64,
                expected,
                "{layout:?}: brute force after the recount"
            );
        });
    }
}

/// PR #29 review #14.28 (P1): a write landing BETWEEN the term dictionary
/// materialisation and the read guard used to make a root exact prefix
/// answer an empty set — `/_count` a 200 with `count: 0`, `_search` a
/// `total: 0` — for documents that exist before and after it. The
/// transition is injected deterministically (no sleep, no thread): each
/// armed id is deleted inside that window, and every phase must still
/// answer the brute force.
#[test]
fn write_between_materialisation_and_read_guard_keeps_the_prefix_answer() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let query = json!({"prefix": {"DATE_NAISSANCE": "195"}});
            let expected = brute_force(&state, &query);
            assert!(!expected.is_empty(), "{layout:?}: prefix matches");
            assert!(
                expected.len() < docs.len() / 2,
                "{layout:?}: the prefix leaves unrelated documents to delete"
            );
            let victims: Vec<&str> = docs
                .iter()
                .map(|(id, _)| id.as_str())
                .filter(|id| !expected.contains(*id))
                .take(3)
                .collect();
            assert_eq!(victims.len(), 3, "{layout:?}: three unrelated documents");
            let live = state.count(INDEX);

            // `/_count` on the root exact prefix: the checked dictionary
            // union.
            arm_terms_ready_transitions_for_test(&[victims[0]]);
            let (status, body) = guarded_count(&state, json!({"query": query}).to_string()).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["count"],
                json!(expected.len()),
                "{layout:?}: root prefix count"
            );
            assert_eq!(
                state.count(INDEX),
                live - 1,
                "{layout:?}: the count transition fired"
            );

            // Root prefix `size: 0`: the total comes from the exact top-K
            // path's roaring set.
            arm_terms_ready_transitions_for_test(&[victims[1]]);
            take_exact_prefix_topk_served_for_test();
            let (status, body) = guarded_search(
                &state,
                json!({"query": query, "size": 0, "track_total_hits": true}).to_string(),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["hits"]["total"]["value"],
                json!(expected.len()),
                "{layout:?}: root prefix total"
            );
            assert_eq!(
                body["hits"]["total"]["relation"], "eq",
                "{layout:?}: root prefix total is exact"
            );
            assert_eq!(
                take_exact_prefix_topk_served_for_test(),
                1,
                "{layout:?}: the exact prefix top-K path served the count"
            );
            assert_eq!(
                state.count(INDEX),
                live - 2,
                "{layout:?}: the total transition fired"
            );

            // Bool-wrapped prefix: candidate resolution's shared prefix set.
            arm_terms_ready_transitions_for_test(&[victims[2]]);
            let (status, body) = guarded_search(
                &state,
                json!({
                    "query": {"bool": {"must": [query]}},
                    "size": 0,
                    "track_total_hits": true,
                })
                .to_string(),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["hits"]["total"]["value"],
                json!(expected.len()),
                "{layout:?}: candidate prefix total"
            );
            assert_eq!(
                state.count(INDEX),
                live - 3,
                "{layout:?}: the candidate transition fired"
            );
        });
    }
}

/// PR #29 review #14.28 (P1): when every retry loses the race — three armed
/// writes, the bound — the two dictionary readers take their declared
/// non-dictionary outcome: `/_count` answers `main`'s `_source` count (no
/// exact set built), the candidate path fails with the typed
/// `prefix_read_error` 500. Neither ever answers the stale dictionary.
#[test]
fn exhausted_retries_fall_back_instead_of_answering_the_stale_dictionary() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    runtime.block_on(async {
        // The fallback never touches the dictionary, so one layout proves
        // it: single RAM segment.
        let (_router, state) = build(Layout::SingleRam, &docs).await;
        let query = json!({"prefix": {"DATE_NAISSANCE": "195"}});
        let expected = brute_force(&state, &query);
        assert!(!expected.is_empty(), "prefix matches");
        let victims: Vec<&str> = docs
            .iter()
            .map(|(id, _)| id.as_str())
            .filter(|id| !expected.contains(*id))
            .take(6)
            .collect();
        assert_eq!(victims.len(), 6, "six unrelated documents");

        // `/_count`: three lost rounds decline the dictionary count, and
        // `main`'s `_source` path answers the same number.
        arm_terms_ready_transitions_for_test(&victims[..3]);
        take_exact_prefix_constructions_for_test();
        let (status, body) = guarded_count(&state, json!({"query": query}).to_string()).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body}");
        assert_eq!(body["count"], json!(expected.len()), "count fallback");
        assert_eq!(
            take_exact_prefix_constructions_for_test(),
            0,
            "the count fallback must not build an exact-prefix set"
        );

        // Candidate resolution has no non-dictionary path for an
        // out-of-window exact prefix: it answers the typed 500.
        arm_terms_ready_transitions_for_test(&victims[3..]);
        let (status, body) = guarded_search(
            &state,
            json!({"query": {"bool": {"must": [query]}}, "size": 0}).to_string(),
        )
        .await;
        assert_read_error_500(
            status,
            &body,
            "failed to read postings for exact prefix",
            "exhausted candidate prefix",
        );

        // Both armed writes landed: no retry was skipped to reach them.
        assert_eq!(state.count(INDEX), docs.len() as u64 - 6, "writes landed");
    });
}

/// PR #29 re-review (P1-4): an injected exact-prefix postings read error
/// answers an explicit ES-shaped 500 at the API — root prefix, bool-wrapped
/// prefix and `/_count` alike — and never falls back to the unbounded
/// `_source` scan. The injection is consumed: the next healthy read
/// answers 200 again.
#[test]
fn injected_prefix_read_error_answers_500_at_the_api() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    runtime.block_on(async {
        let (_router, state) = build(Layout::SingleRam, &docs).await;
        let root_body = json!({"query": {"prefix": {"DATE_NAISSANCE": "19"}},
                               "size": 10, "track_total_hits": true})
        .to_string();

        // Healthy baseline.
        take_full_scan_fallbacks_for_test();
        let (status, body) = guarded_search(&state, root_body.clone()).await;
        assert_eq!(status, axum::http::StatusCode::OK, "baseline: {body}");
        assert_eq!(
            take_full_scan_fallbacks_for_test(),
            0,
            "baseline: full scan"
        );

        let assert_500 = |status: axum::http::StatusCode, body: &Value, label: &str| {
            assert_eq!(
                status,
                axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                "{label}: {body}"
            );
            assert_eq!(body["status"], 500, "{label}: {body}");
            assert_eq!(
                body["error"]["type"], "search_phase_execution_exception",
                "{label}: {body}"
            );
            assert_eq!(
                body["error"]["reason"], "all shards failed",
                "{label}: {body}"
            );
            let reason = body["error"]["failed_shards"][0]["reason"]["reason"]
                .as_str()
                .expect("shard reason");
            assert!(
                reason.contains("failed to read postings for exact prefix"),
                "{label}: {reason}"
            );
        };

        // Root prefix.
        inject_prefix_read_error_for_test();
        take_full_scan_fallbacks_for_test();
        let (status, body) = guarded_search(&state, root_body.clone()).await;
        assert_500(status, &body, "root prefix");
        assert_eq!(
            take_full_scan_fallbacks_for_test(),
            0,
            "root prefix: unbounded scan fallback"
        );

        // Bool-wrapped prefix (candidate resolution declines the same way).
        inject_prefix_read_error_for_test();
        let bool_body = json!({"query": {"bool": {"must": [
            {"prefix": {"DATE_NAISSANCE": "19"}},
            {"match": {"NOM": "dupont"}},
        ]}}, "size": 10})
        .to_string();
        let (status, body) = guarded_search(&state, bool_body).await;
        assert_500(status, &body, "bool prefix");

        // `/_count` on the exact prefix.
        inject_prefix_read_error_for_test();
        let (status, body) = guarded_count(
            &state,
            json!({"query": {"prefix": {"DATE_NAISSANCE": "19"}}}).to_string(),
        )
        .await;
        assert_500(status, &body, "count prefix");

        // Injection consumed: the healthy read answers again.
        let (status, body) = guarded_search(&state, root_body).await;
        assert_eq!(status, axum::http::StatusCode::OK, "recovery: {body}");
        assert!(!body["hits"]["hits"].as_array().expect("hits").is_empty());
    });
}

/// PR #29 re-review (P2-1): identical prefix clauses build their shared
/// term-dictionary set ONCE per query — in candidate resolution (required
/// duplicates) and in scoring (optional `should` duplicates the candidate
/// phase never prepared) — while scoring still counts each occurrence.
#[test]
fn duplicate_prefix_clauses_build_the_set_once() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    let prefix3 = docs[0].1["DATE_NAISSANCE"].as_str().expect("birth date")[..3].to_owned();
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let run = |body: &Value| {
                let request = parse_search_request(&body.to_string()).expect("parses");
                serde_json::to_value(run_search(&state, &indices, &request)).expect("json")
            };

            // Required duplicates: one construction, score sums both (2.0).
            let query = json!({"bool": {"must": [
                {"prefix": {"DATE_NAISSANCE": prefix3}},
                {"prefix": {"DATE_NAISSANCE": prefix3}},
            ]}});
            take_exact_prefix_constructions_for_test();
            let response = run(&json!({"query": query, "size": 10_000}));
            assert_eq!(
                take_exact_prefix_constructions_for_test(),
                1,
                "{layout:?}: required duplicates built the set more than once"
            );
            let expected = brute_force(&state, &query);
            assert_eq!(hit_ids(&response), expected, "{layout:?}: duplicates");
            for hit in response["hits"]["hits"].as_array().expect("hits") {
                assert_eq!(hit["_score"].as_f64(), Some(2.0), "{layout:?}: score");
            }

            // Optional duplicates (minimum_should_match: 0): the candidate
            // phase does not resolve `should`, so the scoring context loads
            // the set — once, although it scores twice (matched hits:
            // match_all 1.0 + 2 x prefix 1.0 = 3.0; others 1.0).
            let query = json!({"bool": {
                "must": [{"match_all": {}}],
                "should": [
                    {"prefix": {"DATE_NAISSANCE": prefix3}},
                    {"prefix": {"DATE_NAISSANCE": prefix3}},
                ],
                "minimum_should_match": 0,
            }});
            take_exact_prefix_constructions_for_test();
            let response = run(&json!({"query": query, "size": 10_000,
                                        "track_total_hits": true}));
            assert_eq!(
                take_exact_prefix_constructions_for_test(),
                1,
                "{layout:?}: optional duplicates built the set more than once"
            );
            let expected = brute_force(&state, &query);
            assert_eq!(
                hit_ids(&response),
                expected,
                "{layout:?}: optional duplicates"
            );
            // The bool matches every document (msm 0); the prefix-matching
            // subset is the boosted one.
            let matched = brute_force(&state, &json!({"prefix": {"DATE_NAISSANCE": prefix3}}));
            for hit in response["hits"]["hits"].as_array().expect("hits") {
                let id = hit["_id"].as_str().expect("id");
                let want = if matched.contains(id) { 3.0 } else { 1.0 };
                assert_eq!(
                    hit["_score"].as_f64(),
                    Some(want),
                    "{layout:?}: optional score for {id}"
                );
            }
        });
    }
}

/// Shared shape of the ES-shaped 500 a failed postings read answers.
fn assert_read_error_500(status: axum::http::StatusCode, body: &Value, needle: &str, label: &str) {
    assert_eq!(
        status,
        axum::http::StatusCode::INTERNAL_SERVER_ERROR,
        "{label}: {body}"
    );
    assert_eq!(body["status"], 500, "{label}: {body}");
    assert_eq!(
        body["error"]["type"], "search_phase_execution_exception",
        "{label}: {body}"
    );
    assert_eq!(
        body["error"]["reason"], "all shards failed",
        "{label}: {body}"
    );
    let reason = body["error"]["failed_shards"][0]["reason"]["reason"]
        .as_str()
        .expect("shard reason");
    assert!(reason.contains(needle), "{label}: {reason}");
}

/// PR #29 review #13.92 (P0-1): a failed `term`/`match` postings read in
/// an exact candidate intersection answers the explicit 500 — never a
/// partial set with 200 — on the RAM, disk-backed and multi-segment
/// layouts alike. The injection is consumed: the next healthy read
/// answers 200 again. (`/_count` is out of this test's scope since
/// round 6: only its root exact-prefix case reads checked postings —
/// see `injected_prefix_read_error_answers_500_at_the_api` and
/// `count::root_prefix_count_tests` — every other count shape takes
/// exactly `main`'s path, the `term` count included.)
#[test]
fn injected_term_read_error_answers_500_in_search() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (router, state) = build(layout, &docs).await;
            let count_uri = format!("/{INDEX}/_count");
            let needle = "failed to read postings for term";

            // Healthy baselines.
            let bool_count = json!({"query": {"bool": {"must": [
                {"term": {"NOM": "DUPONT"}},
                {"prefix": {"DATE_NAISSANCE": "19"}},
            ]}}});
            let expected = brute_force(
                &state,
                &json!({"bool": {"must": [
                    {"term": {"NOM": "DUPONT"}},
                    {"prefix": {"DATE_NAISSANCE": "19"}},
                ]}}),
            )
            .len() as u64;
            assert!(expected > 0, "{layout:?}: bool count oracle");
            let (status, body) =
                send_status(&router, Method::POST, &count_uri, bool_count.to_string()).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: healthy bool count");

            // `/_count` bool: not a single root exact prefix, so it
            // takes exactly `main`'s path — the term intersection
            // declines at the `prefix` clause and the `_source` scan
            // answers the exact count.
            let (status, body) =
                send_status(&router, Method::POST, &count_uri, bool_count.to_string()).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: main-path bool count");

            // Search candidate intersection: `prefix` + `match`.
            inject_term_read_error_for_test();
            let (status, body) = guarded_search(&state, json!({"query": {"bool": {"must": [
                    {"prefix": {"DATE_NAISSANCE": "19"}},
                    {"match": {"NOM": "dupont"}},
                ]}}, "size": 10})
                .to_string(),
            )
            .await;
            assert_read_error_500(status, &body, needle, "search bool match");

            // Search root `term` (general path).
            inject_term_read_error_for_test();
            let (status, body) = guarded_search(&state, json!({"query": {"term": {"NOM": "DUPONT"}}, "size": 10}).to_string(),
            )
            .await;
            assert_read_error_500(status, &body, needle, "search root term");

            // Root exact `fuzzy` (fuzziness 0, round-4 P2): the failed
            // read surfaces as the 500 instead of being absorbed by
            // the no-edits expansion and rediscovered on a second read.
            inject_term_read_error_for_test();
            let (status, body) = guarded_search(&state, json!({"query": {"fuzzy": {"NOM": {"value": "dupont", "fuzziness": 0}}}, "size": 10})
                    .to_string(),
            )
            .await;
            assert_read_error_500(status, &body, needle, "search root fuzzy exact");

            // Injection consumed: healthy reads answer again.
            let (status, body) =
                send_status(&router, Method::POST, &count_uri, bool_count.to_string()).await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "{layout:?}: recovery {body}"
            );
            assert_eq!(body["count"], expected, "{layout:?}: recovery count");
        });
    }
}

/// PR #29 review #13.92 (P1-4): an exact prefix that candidate
/// resolution never prepares (optional `should`,
/// `minimum_should_match: 0`) fails during scoring-context
/// construction — that failure is the explicit 500, with no fallback
/// that hydrates the `must` candidates and retries the read.
#[test]
fn injected_prefix_read_error_in_optional_should_answers_500() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let body = json!({"query": {"bool": {
                "must": [{"match": {"NOM": "dupont"}}],
                "should": [{"prefix": {"DATE_NAISSANCE": "19"}}],
                "minimum_should_match": 0,
            }}, "size": 10})
            .to_string();

            let (status, resp) = guarded_search(&state, body.clone()).await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "{layout:?}: baseline {resp}"
            );
            assert!(!resp["hits"]["hits"].as_array().expect("hits").is_empty());

            inject_prefix_read_error_for_test();
            take_full_scan_fallbacks_for_test();
            let (status, resp) = guarded_search(&state, body.clone()).await;
            assert_read_error_500(
                status,
                &resp,
                "failed to read postings for exact prefix",
                "optional should prefix",
            );
            assert_eq!(
                take_full_scan_fallbacks_for_test(),
                0,
                "{layout:?}: no full-scan retry after the scoring failure"
            );

            let (status, resp) = guarded_search(&state, body).await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "{layout:?}: recovery {resp}"
            );
        });
    }
}

/// Round 6 (review #14.19): the mixed `/_count` resolution is
/// removed. A bool count is not a single root exact prefix, so it
/// takes exactly `main`'s path on every layout — no exact-prefix set
/// is built (construction counter stays at 0) and the answer is the
/// whole-index brute force, whatever the clause order.
#[test]
fn mixed_count_takes_main_path_without_building_a_prefix_set() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let count = |body: Value| guarded_count(&state, body.to_string());

            // `prefix` + `exists`: every corpus document carries NOM,
            // so the count is the prefix count — answered by `main`'s
            // whole-index path, with no exact-prefix set built.
            let query = json!({"bool": {"must": [
                {"prefix": {"DATE_NAISSANCE": "19"}},
                {"exists": {"field": "NOM"}},
            ]}});
            let expected = brute_force(&state, &query).len() as u64;
            assert!(expected > 0, "{layout:?}: mixed exists oracle");
            take_exact_prefix_constructions_for_test();
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: prefix+exists count");
            assert_eq!(
                take_exact_prefix_constructions_for_test(),
                0,
                "{layout:?}: mixed count must not build an exact-prefix set"
            );

            // `range` BEFORE the prefix, and a capped total.
            let query = json!({"bool": {"must": [
                {"range": {"AGE_DECES": {"gte": 50}}},
                {"prefix": {"DATE_NAISSANCE": "19"}},
            ]}});
            let expected = brute_force(&state, &query).len() as u64;
            assert!(
                expected > 0 && expected < 600,
                "{layout:?}: mixed range oracle"
            );
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], expected, "{layout:?}: range+prefix count");
            let (status, body) = count(json!({"query": query, "track_total_hits": 5})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(body["count"], 5, "{layout:?}: capped mixed count");

            // No prefix clause at all: same whole-index path, same answer.
            let query = json!({"bool": {"must": [
                {"exists": {"field": "NOM"}},
                {"range": {"AGE_DECES": {"gte": 50}}},
            ]}});
            let expected = brute_force(&state, &query).len() as u64;
            let (status, body) = count(json!({"query": query})).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["count"], expected,
                "{layout:?}: unresolvable bool count"
            );
        });
    }
}

/// Round-4 P0-2 (review #13.94 scenario), kept under round 6: a bool
/// `/_count` whose `term` clause carries a multi-token value on a
/// text field counts 0 — exactly `main`'s path (the term intersection
/// declines at the `prefix` clause, the `_source` predicate answers),
/// as Elasticsearch does. Single-token values count exactly the
/// brute-force set the same way.
#[test]
fn mixed_count_multi_token_term_on_text_counts_zero() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(600);
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (router, state) = build(layout, &docs).await;
            let count_uri = format!("/{INDEX}/_count");

            let query = json!({"bool": {"must": [
                {"term": {"NOM": "dupont martin"}},
                {"prefix": {"DATE_NAISSANCE": "19"}},
                {"exists": {"field": "NOM"}},
            ]}});
            let (status, body) = send_status(
                &router,
                Method::POST,
                &count_uri,
                json!({"query": query}).to_string(),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["count"], 0,
                "{layout:?}: multi-token term on text must count 0 (main/ES)"
            );

            let query = json!({"bool": {"must": [
                {"term": {"NOM": "dupont"}},
                {"prefix": {"DATE_NAISSANCE": "19"}},
                {"exists": {"field": "NOM"}},
            ]}});
            let expected = brute_force(&state, &query).len() as u64;
            assert!(expected > 0, "{layout:?}: single-token oracle");
            let (status, body) = send_status(
                &router,
                Method::POST,
                &count_uri,
                json!({"query": query}).to_string(),
            )
            .await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["count"], expected,
                "{layout:?}: single-token mixed count"
            );
        });
    }
}

/// Round-4 P0-1 (review #13.94): an out-of-window prefix query with
/// `size: 0`, more than 2048 matches and a `terms` aggregation whose
/// AGGREGATED field's postings fail to read answers the
/// Elasticsearch-shaped 500 — never a partial bucket with 200, and
/// never a full `_source` hydration after the error. The failure is
/// injected on `SEXE` (the aggregated field), not on the queried
/// `DATE_NAISSANCE`.
#[test]
fn doc_values_agg_read_error_on_aggregated_field_answers_500() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs = corpus(2_100);
    let mut expected_buckets: BTreeMap<String, u64> = BTreeMap::new();
    for (_, source) in &docs {
        *expected_buckets
            .entry(source["SEXE"].as_str().expect("SEXE").to_owned())
            .or_default() += 1;
    }
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let body = json!({
                "query": {"prefix": {"DATE_NAISSANCE": "19"}},
                "size": 0,
                "track_total_hits": true,
                "aggs": {"sexes": {"terms": {"field": "SEXE", "size": 10}}},
            })
            .to_string();

            // Healthy baseline: served by the doc-values path (> 2048
            // matches) with the exact buckets.
            super::doc_values_aggs::take_doc_values_aggs_served_for_test();
            let (status, resp) = guarded_search(&state, body.clone()).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {resp}");
            assert_eq!(
                super::doc_values_aggs::take_doc_values_aggs_served_for_test(),
                1,
                "{layout:?}: baseline must be served by doc values"
            );
            assert_eq!(
                resp["hits"]["total"]["value"], 2_100,
                "{layout:?}: agg total"
            );
            let mut buckets: BTreeMap<String, u64> = BTreeMap::new();
            for bucket in resp["aggregations"]["sexes"]["buckets"]
                .as_array()
                .expect("buckets")
            {
                buckets.insert(
                    bucket["key"].as_str().expect("key").to_owned(),
                    bucket["doc_count"].as_u64().expect("doc_count"),
                );
            }
            assert_eq!(buckets, expected_buckets, "{layout:?}: baseline buckets");

            // The aggregated field's postings fail: the 500, no
            // partial bucket, no `_source` hydration retry.
            inject_term_read_error_for_field_for_test("SEXE");
            super::doc_values_aggs::take_doc_values_aggs_served_for_test();
            take_full_scan_fallbacks_for_test();
            let (status, resp) = guarded_search(&state, body.clone()).await;
            assert_read_error_500(
                status,
                &resp,
                "failed to read postings for term [SEXE=",
                "agg aggregated field read",
            );
            assert_eq!(
                super::doc_values_aggs::take_doc_values_aggs_served_for_test(),
                0,
                "{layout:?}: failed walk must not serve a response"
            );
            assert_eq!(
                take_full_scan_fallbacks_for_test(),
                0,
                "{layout:?}: no full hydration after the agg read error"
            );

            // Injection consumed: healthy reads answer again.
            let (status, resp) = guarded_search(&state, body).await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "{layout:?}: recovery {resp}"
            );
        });
    }
}

/// Round-4 P2 (ordered walk): a failed read while walking the sort
/// field's terms answers the 500, not the bounded `_source` sort-key
/// fallback the walk used to decline into.
#[test]
fn ordered_walk_read_error_answers_500_not_source_fallback() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let docs: Vec<(String, Value)> = (0..48)
        .map(|i| {
            let id = format!("uid{i:03}");
            let source = json!({
                "NOM": "DUPONT",
                "DATE_NAISSANCE": format!("195{:02}{:02}", i % 12 + 1, i % 28 + 1),
                "DATE_NAISSANCE_NORM": format!("19{:02}0101", 50 + i),
                "SEXE": "M",
            });
            (id, source)
        })
        .collect();
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let body = json!({
                "query": {"prefix": {"DATE_NAISSANCE": "195"}},
                "size": 10,
                "sort": [{"DATE_NAISSANCE_NORM": {"order": "asc"}}],
                "track_total_hits": true,
            })
            .to_string();

            take_field_sort_topk_served_for_test();
            let (status, resp) = guarded_search(&state, body.clone()).await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "{layout:?}: baseline {resp}"
            );
            assert_eq!(
                take_field_sort_topk_served_for_test(),
                1,
                "{layout:?}: baseline must take the ordered walk"
            );

            inject_term_read_error_for_field_for_test("DATE_NAISSANCE_NORM");
            take_field_sort_topk_served_for_test();
            let (status, resp) = guarded_search(&state, body.clone()).await;
            assert_read_error_500(
                status,
                &resp,
                "failed to read postings for term [DATE_NAISSANCE_NORM=",
                "ordered walk read",
            );
            assert_eq!(
                take_field_sort_topk_served_for_test(),
                0,
                "{layout:?}: failed walk must not serve a response"
            );

            let (status, resp) = guarded_search(&state, body).await;
            assert_eq!(
                status,
                axum::http::StatusCode::OK,
                "{layout:?}: recovery {resp}"
            );
            assert_eq!(
                take_field_sort_topk_served_for_test(),
                1,
                "{layout:?}: recovery takes the ordered walk again"
            );
        });
    }
}

/// PR #29 review #13.92 (tests): the root-prefix field-sort top-K under
/// descending order, ties, missing/null sort values and `from`/`size`
/// pagination — identical hits to the general path on every layout.
#[test]
fn root_prefix_field_sort_descending_ties_missing_and_pagination() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    // 48 documents matching DATE_NAISSANCE prefix "195"; the sort field
    // is tied on two values, single-valued otherwise, and missing or
    // null on every fifth / seventh document.
    let docs: Vec<(String, Value)> = (0..48)
        .map(|i| {
            let id = format!("uid{i:03}");
            let mut source = json!({
                "NOM": "DUPONT",
                "DATE_NAISSANCE": format!("195{:02}{:02}", i % 12 + 1, i % 28 + 1),
                "AGE_DECES": 50,
            });
            match i % 5 {
                0 => {}
                1 => {
                    source["DATE_NAISSANCE_NORM"] = json!("19500101");
                }
                3 if i % 7 == 3 => {
                    source["DATE_NAISSANCE_NORM"] = Value::Null;
                }
                _ => {
                    source["DATE_NAISSANCE_NORM"] = json!(format!("19{:02}0101", 50 + i));
                }
            }
            (id, source)
        })
        .collect();
    let sort_value = |doc: &Value| doc["DATE_NAISSANCE_NORM"].as_str().map(str::to_owned);
    let expected_order = |descending: bool| {
        let mut rows: Vec<(String, Option<String>)> = docs
            .iter()
            .map(|(id, doc)| (id.clone(), sort_value(doc)))
            .collect();
        rows.sort_by(|(id_a, value_a), (id_b, value_b)| {
            match (value_a, value_b) {
                (Some(a), Some(b)) => {
                    if descending {
                        b.cmp(a)
                    } else {
                        a.cmp(b)
                    }
                }
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            }
            .then_with(|| id_a.cmp(id_b))
        });
        rows.into_iter().map(|(id, _)| id).collect::<Vec<_>>()
    };
    let present = docs
        .iter()
        .filter(|(_, doc)| sort_value(doc).is_some())
        .count();
    let indices = [INDEX.to_owned()];
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            for descending in [false, true] {
                let order = if descending { "desc" } else { "asc" };
                let expected = expected_order(descending);
                // Missing/null sort values last, in both directions.
                let tail = &expected[present..];
                assert!(
                    tail.iter().all(|id| {
                        let doc = docs.iter().find(|(doc_id, _)| doc_id == id).expect("doc");
                        sort_value(&doc.1).is_none()
                    }),
                    "{layout:?} {order}: missing values last"
                );
                for (from, size) in [(0usize, 100usize), (0, 10), (7, 13), (40, 100), (0, 0)] {
                    let body = json!({
                        "query": {"prefix": {"DATE_NAISSANCE": "195"}},
                        "from": from, "size": size,
                        "sort": [{"DATE_NAISSANCE_NORM": {"order": order}}],
                        "track_total_hits": true,
                    });
                    let request = parse_search_request(&body.to_string()).expect("parses");
                    take_field_sort_topk_served_for_test();
                    let fast =
                        serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
                    assert_eq!(
                        take_field_sort_topk_served_for_test(),
                        1,
                        "{layout:?} {order} from={from} size={size}: not on the field-sort path"
                    );
                    assert_eq!(
                        fast["hits"]["total"]["value"], 48,
                        "{layout:?} {order} from={from} size={size}: total"
                    );
                    let got: Vec<String> = fast["hits"]["hits"]
                        .as_array()
                        .expect("hits")
                        .iter()
                        .map(|hit| hit["_id"].as_str().expect("id").to_owned())
                        .collect();
                    let end = (from + size).min(expected.len());
                    assert_eq!(
                        got,
                        expected[from..end],
                        "{layout:?} {order} from={from} size={size}: window"
                    );
                    set_field_sort_topk_disabled_for_test(true);
                    let reference =
                        serde_json::to_value(run_search(&state, &indices, &request)).expect("json");
                    set_field_sort_topk_disabled_for_test(false);
                    assert_eq!(
                        fast["hits"], reference["hits"],
                        "{layout:?} {order} from={from} size={size}: general-path parity"
                    );
                }
            }
        });
    }
}

/// CPU lot 6a.2 (review P2-2): a `range` whose accepted terms EACH carry more
/// than one block of postings (`df > BLOCK_SIZE`) is unioned exactly — and it
/// is unioned through the verified block visitor.
///
/// Two independent facts pin the path. First, the answer equals an oracle
/// computed from the documents this test indexed itself (never with
/// `query_matches`), on the RAM, multi-segment and disk-backed layouts, and
/// the search does not fall back to the `_source` scan. Second, the postings
/// read failure armed on this thread is CONSUMED by the request:
/// `AppState::documents_for_term_scan_internal_checked` is its only consumer
/// on the `range` path, and that function's only postings read is
/// `DocumentIndex::visit_term_doc_ids_checked`. A `range` arm that went back
/// to the lossy `documents_for_term_scan_internal` would leave the injection
/// armed and answer 200 with hits, failing this test.
#[test]
fn range_union_walks_every_block_of_a_multi_block_term() {
    use surch_index::postings::PostingsDecodeWork;

    const PER_BUCKET: usize = 300;
    let buckets = ["aaa", "bbb", "ccc"];
    let mut docs = Vec::new();
    let mut expected: BTreeSet<String> = BTreeSet::new();
    for (ordinal, bucket) in buckets.iter().enumerate() {
        for index in 0..PER_BUCKET {
            let id = format!("{bucket}-{index:03}");
            if ordinal < 2 {
                expected.insert(id.clone());
            }
            docs.push((
                id,
                json!({"NOM": bucket, "SOURCE_LINE": ordinal * PER_BUCKET + index}),
            ));
        }
    }
    const _: () = assert!(
        PER_BUCKET > surch_index::postings::BLOCK_SIZE,
        "every accepted term must span more than one block"
    );

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let query = json!({"range": {"NOM": {"gte": "aaa", "lte": "bbb"}}});
    for layout in [Layout::SingleRam, Layout::MultiSegment, Layout::DiskBacked] {
        runtime.block_on(async {
            let (_router, state) = build(layout, &docs).await;
            let body = json!({"query": query, "size": 10_000, "track_total_hits": true});
            let request = parse_search_request(&body.to_string()).expect("request parses");
            take_full_scan_fallbacks_for_test();
            let (response, work) =
                PostingsDecodeWork::measure(|| run_search(&state, &[INDEX.to_owned()], &request));
            assert_eq!(
                take_full_scan_fallbacks_for_test(),
                0,
                "{layout:?}: the range took the full scan"
            );
            let response = serde_json::to_value(response).expect("serialises");
            assert_eq!(
                hit_ids(&response).into_iter().collect::<BTreeSet<String>>(),
                expected,
                "{layout:?}: every document of the two multi-block terms"
            );
            if matches!(layout, Layout::DiskBacked) {
                // 2 termes × 300 postings = 600, répartis sur ⌈300/128⌉ = 3
                // blocs chacun : le parcours a bien traversé chaque bloc.
                assert!(
                    work.postings >= 2 * PER_BUCKET as u64,
                    "{layout:?}: {} postings decoded, expected at least {}",
                    work.postings,
                    2 * PER_BUCKET
                );
                assert!(
                    work.blocks >= 2 * PER_BUCKET.div_ceil(128) as u64,
                    "{layout:?}: {} blocks decoded, expected at least {}",
                    work.blocks,
                    2 * PER_BUCKET.div_ceil(128)
                );
            }

            // The armed read failure must be consumed by the checked term
            // scan of this `range` — i.e. the verified visitor ran.
            inject_term_read_error_for_test();
            let (status, body) =
                guarded_search(&state, json!({"query": query, "size": 10}).to_string()).await;
            assert_read_error_500(
                status,
                &body,
                "failed to read postings for term",
                "range multi-block",
            );

            // ... and the injection is single-shot: a healthy range answers
            // 200 with the same exact union.
            let (status, body) =
                guarded_search(&state, json!({"query": query, "size": 10_000}).to_string()).await;
            assert_eq!(status, axum::http::StatusCode::OK, "{layout:?}: {body}");
            assert_eq!(
                body["hits"]["total"]["value"].as_u64(),
                Some(expected.len() as u64),
                "{layout:?}: recovered total"
            );
        });
    }
}
