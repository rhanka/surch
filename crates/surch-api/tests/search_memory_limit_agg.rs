//! 429 regression, in its own test binary: a large filtered aggregation
//! on a sub-field, answered by the general path, stays within its
//! memory limit. This file is a separate binary (hence process) from
//! `search_memory_limit.rs` on purpose, like `scroll_memory.rs` keeps
//! its RSS samples apart: the per-request heap meter reads the worker
//! thread's allocator counters, the limit comes from the process
//! environment, and the cancellation/purge metrics are process-global
//! — a second memory test in one binary reads counters the first one
//! already moved (run 52140746414: the sibling test then read
//! `memory_limit = 2.0` where it asserted `1.0`). No in-process
//! serialization can un-count them; process separation is the isolation.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;

use serde_json::{json, Value};
use surch_api::{
    app_router_with_state,
    state::{DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};
use surch_index::mapping::IndexMapping;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const MIB: u64 = 1024 * 1024;
/// Per-request cap, derived below: 11/2 MiB.
const LIMIT: u64 = 11 * MIB / 2;
const DOCS: usize = 12_000;
/// Matched documents: 12 000 minus the 9 334 excluded by `must_not`.
const MATCHED: u64 = 2_666;

/// 429 regression (diagnostic §4): the general path retained a
/// whole-index projection map beside its matched results, so a filtered
/// sub-field aggregation tripped the per-request memory limit although
/// it only reads the matched documents. The probe fix (83ec7d4)
/// validates each column whole and discards it, then streams only the
/// matched values. This test pins that property under a derived cap.
///
/// Terms429 lot 3 successor: the same shape is now counted by the
/// streaming general collector (no matched `_source` retained at
/// all), so the analytic live set below is a conservative upper
/// bound — the cap derivation and the exact-bucket assertions are
/// unchanged.
///
/// Fixture: 12 000 documents with 512-byte `ville` values in three
/// groups; `must` + `must_not` retains 2 666 (above the 2 048
/// small-set gate; the `must_not` declines the doc-values path, so the
/// general path runs). Live at the post-collection checkpoint — the
/// first `Stage::Scoring` poll after the projections are collected,
/// with the same set live at the `Aggregation` polls (plus ~1 KiB of
/// per-document key/value clones):
///
/// - matched documents: Vec capacity allowance 4 096 slots × 64 B
///   (`ScoredDocument` = `StoredDocument` 56 B + score 8 B) = 262 144 B,
///   plus per-document heap for the index and id strings
///   (2 666 × 32 B; 6-byte strings in 16-byte bins) = 85 312 B;
/// - matched projection map: 2 666 entries × 633 B = 1 687 578 B
///   (576-byte leaf bin ≈ 105 B/entry at the ~5.5 occupancy ascending
///   inserts leave, both `String` structs included; 16-byte bin for
///   the 6-byte public-id key; 512-byte heap for the value);
/// - miscellaneous allowance (mapping clone, outer map, two-bucket
///   counts): 32 768 B.
///
/// Analytic live set after the fix: 2 067 802 B ≈ 1.97 MiB. The
/// matching-phase transients (candidate ids, pairs/docs/scored
/// buffers) stay under 1 MiB by the same arithmetic, and the probe
/// borrows the resident column in place (spilled worst case: one
/// segment's codes, 48 KiB, dead before the collection). CI evidence
/// for the factor: the previous fixture (2 666 × ~160-byte values,
/// 6 000 documents) had a 1 022 KiB analytic live set yet tripped a
/// 1 280 KiB cap in CI (run 52140746414) — real ≥ 1.25× analytic on a
/// calc that lacked the capacity and size-class allowances above
/// (recomputed for that fixture, the present arithmetic gives
/// 1 102 KiB). Apply factor 3/2: after-fix bound 3 101 703 B
/// ≈ 2.96 MiB.
///
/// Before the probe fix, the same checkpoint held a whole-index map
/// of 12 000 entries keyed by internal id: 12 000 × 582 B = 6 984 000 B
/// (384-byte leaf bin ≈ 70 B/entry including the `(u32, String)`
/// structs; 512-byte value heap; conservative — a public-id key would
/// cost more), for 7 364 224 B ≈ 7.02 MiB analytic, ≈ 10.53 MiB with
/// the same factor. Map-to-map the fixture separates by 4.14× in
/// bytes, 3.56× on the whole live set.
///
/// Cap: geometric mean of the factored bounds,
/// sqrt(2.96 × 10.53) ≈ 5.58 MiB, taken as 11/2 MiB = 5 767 168 B.
/// Headroom after the fix: 1.86× over the factored bound (2.79× over
/// the analytic set). Without the fix the analytic set alone is
/// 1.28× the cap, so the measured request still answers 429; with it,
/// 200 with exact buckets. A warm-up request runs first (status
/// ignored, body consumed): the first request on a worker pays
/// one-time lazy initialization retained on that thread and counted
/// in its heap delta. That cannot hide the regression — the
/// whole-index map was retained on every request.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_filtered_aggregation_on_a_subfield_stays_within_its_memory_limit() {
    std::env::set_var("SURCH_SEARCH_THREADS", "1");
    std::env::set_var("SURCH_SEARCH_MEMORY_LIMIT_BYTES", LIMIT.to_string());
    let shared = AppRouterState::default();
    let state = shared.app.clone();

    let properties = json!({
        "ville": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("villes", Some(mapping), json!({}), Default::default());
    // 512-byte values: "ville-g1-" (9 bytes) + 503 filler bytes.
    let ville = |grp: &str| format!("ville-{grp}-{}", "x".repeat(503));
    debug_assert_eq!(ville("g0").len(), 512);
    let group = |n: usize| {
        if n < 9_334 {
            "g0"
        } else if n < 10_667 {
            "g1"
        } else {
            "g2"
        }
    };
    for chunk in (0..DOCS).collect::<Vec<_>>().chunks(1_000) {
        let writes = chunk
            .iter()
            .map(|&n| {
                let grp = group(n);
                DocumentWriteOperation::Index {
                    index: "villes".to_owned(),
                    id: format!("d{n:05}"),
                    source: json!({"ville": ville(grp), "pays": "xx", "grp": grp}),
                }
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    }
    state.refresh_index("villes").unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app_router_with_state(shared))
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let body = json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "g0"}}],
        }},
        "aggs": {"villes": {"terms": {"field": "ville.raw", "size": 10}}},
    });
    let search = || {
        client
            .post(format!("{base}/villes/_search?request_cache=false"))
            .body(body.to_string())
    };
    let (v1, v2) = (ville("g1"), ville("g2"));
    let expected = BTreeMap::from([(v1.as_str(), 1_333_u64), (v2.as_str(), 1_333)]);

    // Warm-up: absorb one-time lazy initialization on the worker (see
    // the derivation above), then measure. Both measured attempts must
    // answer exactly, under the limit.
    let warm = search().send().await.unwrap();
    let _ = warm.bytes().await;
    for attempt in 0..2 {
        let response = search().send().await.unwrap();
        assert_eq!(response.status(), 200, "attempt {attempt}");
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["hits"]["total"]["value"], MATCHED, "{answer}");
        let buckets = answer["aggregations"]["villes"]["buckets"]
            .as_array()
            .expect("terms buckets");
        let counts: BTreeMap<&str, u64> = buckets
            .iter()
            .map(|bucket| {
                (
                    bucket["key"].as_str().expect("keyword key"),
                    bucket["doc_count"].as_u64().expect("document count"),
                )
            })
            .collect();
        assert_eq!(counts, expected, "{answer}");
    }
}
