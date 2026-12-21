//! Keep this test in its own process so --nocapture reports comparable
//! RSS samples. Allocator retention is platform-dependent. Pointer identity
//! is checked separately in state.rs.
use axum::{
    body::{to_bytes, Body},
    http::{Method, Request},
};
use serde_json::{json, Value};
use surch_api::{app_router_with_state, state::DocumentWriteOperation, AppRouterState};
use surch_index::mapping::{FieldMapping, FieldPrefixes, FieldType, IndexMapping};
use tower::ServiceExt;

fn report(stage: &str) {
    let Ok(status) = std::fs::read_to_string("/proc/self/status") else {
        return;
    };
    println!(
        "{stage}: {:?}",
        status
            .lines()
            .filter(|l| l.starts_with("VmRSS:") || l.starts_with("VmHWM:"))
            .collect::<Vec<_>>()
    );
}

async fn call(r: &axum::Router, m: Method, url: &str, body: &Value, status: u16) -> Value {
    let res = r
        .clone()
        .oneshot(
            Request::builder()
                .method(m)
                .uri(url)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    let code = res.status().as_u16();
    let v: Value =
        serde_json::from_slice(&to_bytes(res.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(code, status, "{v}");
    v
}

#[tokio::test]
async fn full_scroll_table_allows_bulk_and_matches_unpinned_search() {
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    let router = app_router_with_state(shared);
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping(
        "PRENOMS",
        FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(FieldPrefixes {
            min_chars: 2,
            max_chars: 10,
        })),
    );
    let index = |name: &str, n: usize| DocumentWriteOperation::Index {
        index: name.into(),
        id: n.to_string(),
        source: json!({"PRENOMS":format!("name{n:06}")}),
    };
    for name in ["live", "reference"] {
        state.create_index(name, Some(mapping.clone()), json!({}), Default::default());
        state.apply_document_writes((0..8192).map(|n| index(name, n)).collect());
        state.refresh_index(name).unwrap();
    }
    println!("heap: {:?}", state.index_memory_usage("live").unwrap());
    let open = json!({"size":1,"query":{"prefix":{"PRENOMS":"name0081"}}});
    report("before");
    let first = call(&router, Method::POST, "/live/_search?scroll=5m", &open, 200).await;
    assert_eq!(first["hits"]["total"]["value"], 92);
    report("1");
    for _ in 1..500 {
        call(&router, Method::POST, "/live/_search?scroll=5m", &open, 200).await;
    }
    report("500");
    call(&router, Method::POST, "/live/_search?scroll=5m", &open, 429).await;
    state.apply_document_writes((8192..8200).map(|n| index("live", n)).collect());
    state.refresh_index("live").unwrap();
    report("after bulk + refresh");
    let second = call(
        &router,
        Method::POST,
        "/_search/scroll",
        &json!({"scroll_id":first["_scroll_id"]}),
        200,
    )
    .await;
    assert_eq!(second["hits"]["total"]["value"], 92);
    assert_ne!(
        first["hits"]["hits"][0]["_id"],
        second["hits"]["hits"][0]["_id"]
    );
    state.apply_document_writes((8192..8200).map(|n| index("reference", n)).collect());
    state.refresh_index("reference").unwrap();
    for query in [
        open,
        json!({"query":{"match_all":{}}}),
        json!({"query":{"term":{"PRENOMS":"name008193"}}}),
        json!({"query":{"prefix":{"PRENOMS":"name0081"}},"size":100}),
    ] {
        let live = call(&router, Method::POST, "/live/_search", &query, 200).await;
        let mut expected = call(&router, Method::POST, "/reference/_search", &query, 200).await;
        for hit in expected["hits"]["hits"].as_array_mut().unwrap() {
            hit["_index"] = json!("live");
        }
        assert_eq!(live["hits"], expected["hits"]);
    }
    assert_eq!(
        call(
            &router,
            Method::DELETE,
            "/_search/scroll/_all",
            &json!({}),
            200
        )
        .await["num_freed"],
        500
    );
    report("cleared");
}

/// Compare the same append workload on a refreshed index. Keep request
/// construction, scroll admission and final refresh outside the timed region.
/// Alternate order to reduce warm-cache and CPU-frequency bias.
#[tokio::test]
#[ignore = "manual bulk timing, run with --ignored --nocapture"]
async fn bulk_timing_with_and_without_scroll() {
    println!("Append-only after refresh. Earlier results included an unpinned rebuild versus a pinned fork. Both now fork.");
    const DOCS: usize = 4096;
    const BATCH: usize = 512;
    let mut samples = [Vec::new(), Vec::new()];
    for round in 0..8 {
        for mode in [round % 2, 1 - round % 2] {
            let shared = AppRouterState::default();
            let state = shared.app.clone();
            let router = app_router_with_state(shared);
            let op = |n: usize| DocumentWriteOperation::Index {
                index: "docs".into(),
                id: n.to_string(),
                source: json!({"name":format!("marie martin {n}")}),
            };
            state.apply_document_writes((0..DOCS).map(op).collect());
            state.refresh_index("docs").unwrap();
            if mode == 1 {
                let page = call(
                    &router,
                    Method::POST,
                    "/docs/_search?scroll=5m",
                    &json!({"size":1}),
                    200,
                )
                .await;
                assert_eq!(page["hits"]["total"]["value"], DOCS);
            }
            let batches: Vec<_> = (DOCS..2 * DOCS)
                .step_by(BATCH)
                .map(|start| (start..start + BATCH).map(op).collect())
                .collect();
            let start = std::time::Instant::now();
            for batch in batches {
                state.apply_document_writes(batch);
            }
            let elapsed = start.elapsed();
            assert_eq!(state.document_count("docs") as usize, 2 * DOCS);
            if round > 0 {
                samples[mode].push(elapsed);
            }
        }
    }
    for (mode, mut times) in samples.into_iter().enumerate() {
        times.sort();
        let median = times[times.len() / 2];
        println!(
            "open_scroll={mode} docs={DOCS} batch={BATCH} times={times:?} median={median:?} docs/s={:.0}",
            DOCS as f64 / median.as_secs_f64()
        );
    }
    report("end");
}

/// Compare the same documents on one segment and at the delta ceiling.
/// Alternate requests and bypass the response cache in both arms.
#[tokio::test]
#[ignore = "manual search timing, run with --ignored --nocapture"]
async fn search_timing_at_scroll_segment_limit() {
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    let router = app_router_with_state(shared);
    let names = ["mono", "fork"];
    for name in names {
        let op = |n: usize| DocumentWriteOperation::Index {
            index: name.into(),
            id: n.to_string(),
            source: json!({"name":format!("marie group{}", n % 16)}),
        };
        let initial = if name == "mono" { 8192 } else { 4096 };
        state.apply_document_writes((0..initial).map(op).collect());
        if name == "mono" {
            // Pin the mono-segment arm explicitly: unset now defaults
            // to a 256 MiB flush budget, whose refresh seal would make
            // this 2 segments instead of 1.
            state.set_flush_budget_bytes_override(name, None);
        }
        state.refresh_index(name).unwrap();
        if name == "fork" {
            call(
                &router,
                Method::POST,
                "/fork/_search?scroll=5m",
                &json!({"size":1}),
                200,
            )
            .await;
            state.set_merge_fanin_override(name, 0);
            for start in (initial..8192).step_by(256) {
                state.apply_document_writes((start..start + 256).map(op).collect());
                state.refresh_index(name).unwrap();
            }
        }
    }
    assert_eq!(state.index_segment_count("mono"), 1);
    assert_eq!(state.index_segment_count("fork"), 18);
    let query = json!({"query":{"term":{"name":"group7"}},"size":10});
    let mut times = [vec![], vec![]];
    for round in 0..110 {
        let mut reference = None;
        for i in [round % 2, 1 - round % 2] {
            let name = names[i];
            let url = format!("/{name}/_search?request_cache=false");
            let start = std::time::Instant::now();
            let mut result = call(&router, Method::POST, &url, &query, 200).await;
            if round >= 10 {
                times[i].push(start.elapsed());
            }
            assert_eq!(result["hits"]["total"]["value"], 512);
            for hit in result["hits"]["hits"].as_array_mut().unwrap() {
                hit["_index"] = json!("docs");
            }
            if let Some(expected) = &reference {
                assert_eq!(&result["hits"], expected);
            } else {
                reference = Some(result["hits"].take());
            }
        }
    }
    for (name, mut samples) in names.into_iter().zip(times) {
        samples.sort();
        println!(
            "{name} p50={:?} p95={:?} p99={:?} max={:?}",
            samples[49], samples[94], samples[98], samples[99]
        );
    }
    report("end");
}
