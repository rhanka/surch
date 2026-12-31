//! T2b (dossier correctif §4.2): the 829-841 fuzzy+aggregation family must
//! stay on the doc-values fast path on a 200 000-document matchID-shaped
//! corpus with float `AGE_DECES` values (`87.0` etc.).
//!
//! Blocking check (timing-free): for each of the five forms (829 `SEXE`,
//! 831 `DEPARTEMENT_NAISSANCE`, 832 `DATE_DECES_NORM`, 836 `AGE_DECES`,
//! 841 `PRENOM.raw`), `surch_aggs_doc_values_total` increments and
//! `surch_aggs_streaming_terms_total` stays unchanged.
//!
//! Soft non-blocking guard: median(836) <= 3 * median(829) in the same
//! process (logged under `--nocapture`; pre-fix ratio exceeded 52 on 31/12).

use std::time::{Duration, Instant};

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::{
    app_router_with_state,
    state::{AppState, DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};
use tower::ServiceExt;

const INDEX: &str = "deces";
const MAPPING_REAL: &str = include_str!("../../../tests/matchid_compat/deces/mapping_real.json");

// Release runs (the dedicated CI job) exercise the full 200 000-document T2b
// fixture. Debug runs (`cargo test --workspace`) keep a fast multi-segment
// corpus strictly above `SMALL_MATCHED_SET_MAX` (2 048) so the fast-path
// assertions still run without pushing the debug CI job past its 20-minute cap.
#[cfg(not(debug_assertions))]
const DOCS: usize = 200_000;
#[cfg(debug_assertions)]
const DOCS: usize = 4_000;

#[cfg(not(debug_assertions))]
const BATCH_SIZE: usize = 5_000;
#[cfg(debug_assertions)]
const BATCH_SIZE: usize = 1_000;

// 0.54% duplicate rewrites per batch, matching the 31/12 dataprep rate.
#[cfg(not(debug_assertions))]
const REWRITES_PER_BATCH: usize = 27;
#[cfg(debug_assertions)]
const REWRITES_PER_BATCH: usize = 6;

#[cfg(not(debug_assertions))]
const REFRESH_EVERY: usize = 50_000;
#[cfg(debug_assertions)]
const REFRESH_EVERY: usize = 2_000;

const MEASURED_PASSES: usize = 5;
const SOFT_RATIO_LIMIT: u32 = 3;
const SEED: u64 = 0x5eed_0836_2026_1231;

const SOURCE_FIELDS: &[&str] = &[
    "CODE_INSEE_DECES",
    "CODE_INSEE_DECES_HISTORIQUE",
    "CODE_INSEE_NAISSANCE",
    "CODE_INSEE_NAISSANCE_HISTORIQUE",
    "CODE_POSTAL_NAISSANCE",
    "CODE_POSTAL_DECES",
    "COMMUNE_DECES",
    "COMMUNE_NAISSANCE",
    "DATE_DECES",
    "DATE_DECES_NORM",
    "DATE_NAISSANCE",
    "DATE_DECES_NORM",
    "AGE_DECES",
    "DEPARTEMENT_DECES",
    "DEPARTEMENT_NAISSANCE",
    "NOM",
    "PRENOM",
    "PRENOMS",
    "NUM_DECES",
    "PAYS_DECES",
    "PAYS_DECES_CODEISO3",
    "PAYS_NAISSANCE",
    "PAYS_NAISSANCE_CODEISO3",
    "GEOPOINT_NAISSANCE",
    "GEOPOINT_DECES",
    "SEXE",
    "UID",
    "SOURCE",
    "SOURCE_LINE",
];

struct Form {
    label: &'static str,
    agg_name: &'static str,
    agg: Value,
}

fn family_829_841() -> [Form; 5] {
    [
        Form {
            label: "829_SEXE",
            agg_name: "sex",
            agg: json!({"sex": {"terms": {"field": "SEXE", "size": 100}}}),
        },
        Form {
            label: "831_DEPARTEMENT_NAISSANCE",
            agg_name: "birthDepartment",
            agg: json!({
                "birthDepartment": {"terms": {"field": "DEPARTEMENT_NAISSANCE", "size": 100}}
            }),
        },
        Form {
            label: "832_DATE_DECES_NORM",
            agg_name: "deathDate",
            agg: json!({
                "deathDate": {
                    "date_histogram": {
                        "field": "DATE_DECES_NORM",
                        "calendar_interval": "month",
                        "format": "yyyyMMdd"
                    }
                }
            }),
        },
        Form {
            label: "836_AGE_DECES",
            agg_name: "deathAge",
            agg: json!({"deathAge": {"terms": {"field": "AGE_DECES", "size": 100}}}),
        },
        Form {
            label: "841_PRENOM_RAW",
            agg_name: "firstName",
            agg: json!({"firstName": {"terms": {"field": "PRENOM.raw", "size": 100}}}),
        },
    ]
}

fn form_body(agg: &Value) -> String {
    let body = json!({
        "min_score": 0,
        "track_total_hits": true,
        "_source": SOURCE_FIELDS,
        "aggs": agg,
        "query": {
            "bool": {
                "must": [
                    {
                        "function_score": {
                            "query": {
                                "bool": {
                                    "must": [
                                        {
                                            "bool": {
                                                "must": [
                                                    {
                                                        "match": {
                                                            "PAYS_DECES": {
                                                                "query": "FRANCE",
                                                                "fuzziness": "auto"
                                                            }
                                                        }
                                                    }
                                                ],
                                                "should": [
                                                    {"match": {"PAYS_DECES.raw": "FRANCE"}}
                                                ]
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }
                ]
            }
        },
        "sort": [{"_score": "desc"}],
        "size": 0
    });
    body.to_string()
}

fn mix(id: usize) -> u64 {
    let mut x = (id as u64).wrapping_add(SEED);
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^ (x >> 31)
}

fn format_date(day: usize, year: usize) -> String {
    format!("{year:04}{:02}{:02}", day / 28 % 12 + 1, day % 28 + 1)
}

fn department(bucket: usize) -> String {
    match bucket % 97 {
        0 => "2A".to_owned(),
        1 => "2B".to_owned(),
        n => format!("{n:02}"),
    }
}

fn document(id: usize) -> DocumentWriteOperation {
    let h = mix(id) as usize;
    let uid = format!("1fef198f-825a-4c1c-9962-{id:012x}");
    let birth = format_date(h, 1890 + (h / 336) % 110);
    let death = format_date(h.wrapping_add(17), 1970 + (h / 336) % 56);
    // Keep AGE_DECES as a JSON float (e.g. 87.0) to match pandas dataprep
    // output that triggered the 836 streaming-terms regression pre-PR #127.
    let age = (20 + h % 80) as f64;
    // Almost-constant PAYS_DECES (99.8% FRANCE, 0.1% 1-edit fuzzy neighbor
    // FRANCES, 0.1% unmatched BELGIQUE) so fuzzy expansion stays non-trivial
    // while keeping matched < total (no whole-index shortcut).
    let pays_deces = match id % 1_000 {
        0 => "BELGIQUE",
        1 => "FRANCES",
        _ => "FRANCE",
    };
    DocumentWriteOperation::Index {
        index: INDEX.into(),
        id: uid.clone(),
        source: json!({
            "UID": uid,
            "NOM": format!("nom{}", h % 20_000),
            "PRENOM": format!("prenom{}", h % 2_000),
            "SEXE": if h.is_multiple_of(2) { "M" } else { "F" },
            "DEPARTEMENT_NAISSANCE": department(h),
            "DATE_NAISSANCE": birth,
            "DATE_NAISSANCE_NORM": birth,
            "DATE_DECES": death,
            "DATE_DECES_NORM": death,
            "AGE_DECES": age,
            "PAYS_DECES": pays_deces,
        }),
    }
}

async fn send_json(router: &Router, method: Method, uri: &str, body: String) -> Value {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .expect("request builds");
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    if status != StatusCode::OK {
        let text = String::from_utf8_lossy(&bytes);
        panic!("{uri}: unexpected status {status}: {text}");
    }
    serde_json::from_slice(&bytes).expect("response is JSON")
}

async fn agg_path_counters(router: &Router) -> (u64, u64) {
    let request = Request::builder()
        .method(Method::GET)
        .uri("/_prometheus_metrics")
        .body(Body::empty())
        .expect("metrics request builds");
    let response = router.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let exposition = std::str::from_utf8(&bytes).expect("metrics exposition is UTF-8");
    let sample = |name: &str| {
        exposition
            .lines()
            .find_map(|line| {
                line.strip_prefix(name)
                    .and_then(|rest| rest.strip_prefix(' '))
                    .and_then(|value| value.parse::<u64>().ok())
            })
            .unwrap_or(0)
    };
    let doc_values = sample("surch_aggs_doc_values_total");
    let streaming = sample("surch_aggs_streaming_terms_total");
    (doc_values, streaming)
}

async fn build_fixture() -> Router {
    let app = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    let index_uri = format!("/{INDEX}");
    let created = send_json(&router, Method::PUT, &index_uri, MAPPING_REAL.to_owned()).await;
    assert_eq!(created["acknowledged"], true, "create index: {created}");
    // Keep sealed segments distinct and avoid background merges during timing.
    app.set_merge_fanin_override(INDEX, 0);

    let started = Instant::now();
    for start in (0..DOCS).step_by(BATCH_SIZE) {
        let writes = (start..start + BATCH_SIZE)
            .chain(start..start + REWRITES_PER_BATCH)
            .map(document)
            .collect();
        let all_applied = app
            .apply_document_writes(writes)
            .iter()
            .all(|result| matches!(result, DocumentWriteResult::Applied { .. }));
        assert!(all_applied, "bulk write batch at {start} failed");
        if (start + BATCH_SIZE).is_multiple_of(REFRESH_EVERY) {
            app.refresh_index(INDEX).expect("seal segment");
        }
    }
    let segments = app.index_segment_count(INDEX);
    assert_eq!(app.document_count(INDEX), DOCS as u64);
    assert!(segments > 1, "expected multiple segments, got {segments}");
    let elapsed = started.elapsed();
    println!("T2b fixture: docs={DOCS} segments={segments} indexed_in={elapsed:?}");
    router
}

async fn run_form(
    router: &Router,
    uri: &str,
    form: &Form,
    body: &str,
    expected: u64,
) -> (Duration, usize) {
    let (dv_before, st_before) = agg_path_counters(router).await;
    let started = Instant::now();
    let response = send_json(router, Method::POST, uri, body.to_owned()).await;
    let elapsed = started.elapsed();
    let (dv_after, st_after) = agg_path_counters(router).await;

    let label = form.label;
    assert!(
        dv_after > dv_before,
        "T2b {label}: surch_aggs_doc_values_total did not increase ({dv_before}->{dv_after})"
    );
    assert_eq!(
        st_after, st_before,
        "T2b {label}: surch_aggs_streaming_terms_total moved ({st_before}->{st_after})"
    );

    let matched = response["hits"]["total"]["value"]
        .as_u64()
        .expect("hits.total.value");
    assert_eq!(matched, expected, "T2b {label}: unexpected matched count");
    let agg_result = &response["aggregations"][form.agg_name];
    let buckets = agg_result["buckets"].as_array().map_or(0, Vec::len);
    assert!(
        buckets > 0,
        "T2b {label}: missing or empty buckets: {agg_result}"
    );
    (elapsed, buckets)
}

#[tokio::test]
async fn family_829_841_stays_on_doc_values_fast_path() {
    let router = build_fixture().await;
    let uri = format!("/{INDEX}/_search?request_cache=false");
    let expected = (DOCS - DOCS / 1_000) as u64;
    let forms = family_829_841();
    let bodies: Vec<String> = forms.iter().map(|form| form_body(&form.agg)).collect();

    // Warm-up pass: verify every form takes the doc-values fast path before timing.
    let mut bucket_counts = [0usize; 5];
    for (i, form) in forms.iter().enumerate() {
        let (_, buckets) = run_form(&router, &uri, form, &bodies[i], expected).await;
        bucket_counts[i] = buckets;
    }

    // Interleaved measured passes so runner jitter affects 829 and 836 symmetrically.
    let mut timings: [Vec<Duration>; 5] = Default::default();
    for _ in 0..MEASURED_PASSES {
        for (i, form) in forms.iter().enumerate() {
            let (elapsed, _) = run_form(&router, &uri, form, &bodies[i], expected).await;
            timings[i].push(elapsed);
        }
    }

    let mut medians = [Duration::ZERO; 5];
    for (i, form) in forms.iter().enumerate() {
        timings[i].sort();
        let median = timings[i][MEASURED_PASSES / 2];
        let min = timings[i][0];
        let max = timings[i][MEASURED_PASSES - 1];
        medians[i] = median;
        let label = form.label;
        let buckets = bucket_counts[i];
        println!("T2b {label}: buckets={buckets} median={median:?} min={min:?} max={max:?}");
    }

    // Soft non-blocking guard (dossier §4.2): median(836) <= 3 * median(829).
    // Pre-fix ratio on 31/12 exceeded 52; on fixed main it is ~1.
    let median_829 = medians[0];
    let median_836 = medians[3];
    let ratio = median_836.as_secs_f64() / median_829.as_secs_f64().max(1e-9);
    let within_soft_budget = median_836 <= median_829.saturating_mul(SOFT_RATIO_LIMIT);
    println!("T2b ratio 836/829: {ratio:.2} (836={median_836:?}, 829={median_829:?})");
    println!("T2b soft budget: ratio<=3.00 within_budget={within_soft_budget}");
    if !within_soft_budget {
        eprintln!("T2b soft warning: 836/829 ratio={ratio:.2} exceeded {SOFT_RATIO_LIMIT}.00");
    }
}
