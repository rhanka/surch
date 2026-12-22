//! Lot C end-to-end tests for parallel prepare outside the write lock.
//!
//! Covers:
//! - mapping-evolution matrix: new field at doc 0, new field at doc 250, and
//!   concurrent dynamic-field batches racing known-field batches
//! - `_update` batches going through whole-batch in-lock fallback bit-identically
//!   (doc merge, upsert, detect_noop, missing doc, revision ladder)
//! - 30 writers x 200 bulks + 4 searchers stress test: 0 lost docs, exact
//!   `_count`, and sampled GET sweep

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::{app_router_with_state, state::AppState, AppRouterState};
use tower::ServiceExt;

fn router_for(app: AppState) -> Router {
    app_router_with_state(AppRouterState {
        app,
        ..Default::default()
    })
}

async fn send(router: &Router, method: Method, uri: &str, body: String) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = to_bytes(resp.into_body(), usize::MAX).await.unwrap();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|e| {
            panic!(
                "invalid json ({e}) for {uri}: {}",
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, json)
}

async fn create_base_index(router: &Router, name: &str) {
    let (status, _) = send(
        router,
        Method::PUT,
        &format!("/{name}"),
        json!({
            "mappings": {
                "properties": {
                    "title": { "type": "text" },
                    "tag": { "type": "keyword" },
                    "seq": { "type": "long" }
                }
            }
        })
        .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn mapping_evolution_new_field_at_doc_0_and_250() {
    for trigger_pos in [0usize, 250usize] {
        let state = AppState::default();
        let router = router_for(state.clone());
        let index = format!("lotc-evo-{trigger_pos}");
        create_base_index(&router, &index).await;

        let mut body = String::new();
        for i in 0..300usize {
            body.push_str(&format!(
                "{{\"index\":{{\"_index\":\"{index}\",\"_id\":\"d{i}\"}}}}\n"
            ));
            if i == trigger_pos {
                body.push_str(&format!(
                    "{{\"title\":\"doc {i}\",\"tag\":\"t\",\"seq\":{i},\"novel\":\"spark{trigger_pos}\"}}\n"
                ));
            } else {
                body.push_str(&format!(
                    "{{\"title\":\"doc {i}\",\"tag\":\"t\",\"seq\":{i}}}\n"
                ));
            }
        }
        let (status, resp) = send(&router, Method::POST, "/_bulk", body).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(resp["errors"], false);
        assert_eq!(resp["items"].as_array().unwrap().len(), 300);
        for (i, item) in resp["items"].as_array().unwrap().iter().enumerate() {
            assert_eq!(item["index"]["_id"], format!("d{i}"));
            assert_eq!(item["index"]["status"], 201);
            assert_eq!(item["index"]["_seq_no"], i as u64);
        }

        assert_eq!(state.count(&index), 300);
        state.ensure_terms_ready(&index);

        let (status, search) = send(
            &router,
            Method::POST,
            &format!("/{index}/_search"),
            json!({ "query": { "match": { "novel": format!("spark{trigger_pos}") } } }).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let hits = search["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["_id"], format!("d{trigger_pos}"));
    }
}

#[tokio::test]
async fn mapping_evolution_concurrent_batches_preserve_all_fields() {
    let state = AppState::default();
    let router = router_for(state.clone());
    create_base_index(&router, "lotc-conc").await;

    let mut handles = Vec::new();
    for w in 0..8usize {
        let router = router.clone();
        handles.push(tokio::spawn(async move {
            let mut body = String::new();
            for i in 0..100usize {
                let id = format!("w{w}-{i}");
                body.push_str(&format!(
                    "{{\"index\":{{\"_index\":\"lotc-conc\",\"_id\":\"{id}\"}}}}\n"
                ));
                if w % 2 == 0 && i == 50 {
                    body.push_str(&format!(
                        "{{\"title\":\"hello {w} {i}\",\"tag\":\"k{w}\",\"seq\":{i},\"dyn_w{w}\":\"found{w}\"}}\n"
                    ));
                } else {
                    body.push_str(&format!(
                        "{{\"title\":\"hello {w} {i}\",\"tag\":\"k{w}\",\"seq\":{i}}}\n"
                    ));
                }
            }
            let (status, resp) = send(&router, Method::POST, "/_bulk", body).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(resp["errors"], false);
        }));
    }
    for h in handles {
        h.await.unwrap();
    }

    assert_eq!(state.count("lotc-conc"), 800);
    state.ensure_terms_ready("lotc-conc");
    for w in (0..8usize).step_by(2) {
        let (status, search) = send(
            &router,
            Method::POST,
            "/lotc-conc/_search",
            json!({ "query": { "match": { format!("dyn_w{w}"): format!("found{w}") } } })
                .to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        let hits = search["hits"]["hits"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["_id"], format!("w{w}-50"));
    }
}

#[tokio::test]
async fn update_batch_fallback_is_exact() {
    let state = AppState::default();
    let router = router_for(state.clone());
    create_base_index(&router, "lotc-upd").await;

    let seed = [
        json!({ "index": { "_index": "lotc-upd", "_id": "a" } }),
        json!({ "title": "alpha one", "tag": "t1", "seq": 1 }),
        json!({ "index": { "_index": "lotc-upd", "_id": "b" } }),
        json!({ "title": "beta one", "tag": "t2", "seq": 2 }),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let (status, resp) = send(&router, Method::POST, "/_bulk", seed).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["errors"], false);

    // Mixed batch containing `_update` (merge + upsert + noop + missing) plus
    // a regular `index` — whole batch takes the fallback path and commits in
    // body order.
    let mixed = [
        json!({ "update": { "_index": "lotc-upd", "_id": "a" } }),
        json!({ "doc": { "title": "alpha two" } }),
        json!({ "update": { "_index": "lotc-upd", "_id": "b" } }),
        json!({ "doc": { "tag": "t2" }, "detect_noop": true }),
        json!({ "update": { "_index": "lotc-upd", "_id": "c" } }),
        json!({ "doc": { "title": "gamma" }, "upsert": { "title": "gamma upserted", "tag": "t3", "seq": 3 } }),
        json!({ "update": { "_index": "lotc-upd", "_id": "missing" } }),
        json!({ "doc": { "title": "nope" } }),
        json!({ "index": { "_index": "lotc-upd", "_id": "d" } }),
        json!({ "title": "delta", "tag": "t4", "seq": 4 }),
    ]
    .iter()
    .map(|v| v.to_string())
    .collect::<Vec<_>>()
    .join("\n")
        + "\n";
    let (status, resp) = send(&router, Method::POST, "/_bulk", mixed).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(resp["errors"], true);
    let items = resp["items"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert_eq!(items[0]["update"]["result"], "updated");
    assert_eq!(items[0]["update"]["_version"], 2);
    assert_eq!(items[1]["update"]["result"], "noop");
    assert_eq!(items[1]["update"]["_version"], 1);
    assert_eq!(items[2]["update"]["result"], "created");
    assert_eq!(items[2]["update"]["_version"], 1);
    assert_eq!(items[3]["update"]["status"], 404);
    assert_eq!(items[4]["index"]["result"], "created");
    assert_eq!(items[4]["index"]["_version"], 1);

    let (status, doc_a) = send(&router, Method::GET, "/lotc-upd/_doc/a", String::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc_a["_source"]["title"], "alpha two");
    assert_eq!(doc_a["_source"]["tag"], "t1");
    assert_eq!(doc_a["_source"]["seq"], 1);

    let (status, doc_c) = send(&router, Method::GET, "/lotc-upd/_doc/c", String::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(doc_c["_source"]["title"], "gamma upserted");
    assert_eq!(state.count("lotc-upd"), 4);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stress_30_writers_200_bulks_plus_4_searchers() {
    const WRITERS: usize = 30;
    const BULKS_PER_WRITER: usize = 200;
    const DOCS_PER_BULK: usize = 10;
    const SEARCHERS: usize = 4;

    let state = AppState::default();
    let router = router_for(state.clone());
    create_base_index(&router, "lotc-stress").await;

    let done = Arc::new(AtomicBool::new(false));
    let mut writer_handles = Vec::with_capacity(WRITERS);

    for w in 0..WRITERS {
        let router = router.clone();
        writer_handles.push(tokio::spawn(async move {
            let mut body = String::with_capacity(DOCS_PER_BULK * 120);
            for b in 0..BULKS_PER_WRITER {
                body.clear();
                for i in 0..DOCS_PER_BULK {
                    let id = format!("w{w}-b{b}-i{i}");
                    let seq = b * DOCS_PER_BULK + i;
                    body.push_str(&format!(
                        "{{\"index\":{{\"_index\":\"lotc-stress\",\"_id\":\"{id}\"}}}}\n\
                         {{\"title\":\"writer {w} batch {b} item {i}\",\"tag\":\"w{w}\",\"seq\":{seq}}}\n"
                    ));
                }
                let (status, resp) = send(&router, Method::POST, "/_bulk", body.clone()).await;
                assert_eq!(status, StatusCode::OK, "w={w} b={b} status={status}");
                assert_eq!(resp["errors"], false, "w={w} b={b} errors={resp}");
                assert_eq!(resp["items"].as_array().unwrap().len(), DOCS_PER_BULK);
            }
        }));
    }

    let mut searcher_handles = Vec::with_capacity(SEARCHERS);
    for s in 0..SEARCHERS {
        let router = router.clone();
        let done = Arc::clone(&done);
        searcher_handles.push(tokio::spawn(async move {
            let mut queries = 0usize;
            while !done.load(Ordering::Relaxed) {
                let target_w = (s + queries) % WRITERS;
                let (status, resp) = send(
                    &router,
                    Method::POST,
                    "/lotc-stress/_search",
                    json!({
                        "size": 5,
                        "query": { "term": { "tag": format!("w{target_w}") } }
                    })
                    .to_string(),
                )
                .await;
                assert_eq!(status, StatusCode::OK, "searcher {s} failed: {resp}");
                queries += 1;
                tokio::task::yield_now().await;
            }
            queries
        }));
    }

    for h in writer_handles {
        h.await.unwrap();
    }
    done.store(true, Ordering::Relaxed);
    for h in searcher_handles {
        let _ = h.await.unwrap();
    }

    let expected = (WRITERS * BULKS_PER_WRITER * DOCS_PER_BULK) as u64;
    assert_eq!(state.count("lotc-stress"), expected);

    // Sampled GET sweep verifying exact `_source` across all writers/batches.
    let mut checked = HashSet::new();
    for w in 0..WRITERS {
        for b in [0usize, 50, 100, 150, BULKS_PER_WRITER - 1] {
            let i = (w + b) % DOCS_PER_BULK;
            let id = format!("w{w}-b{b}-i{i}");
            assert!(checked.insert(id.clone()));
            let (status, doc) = send(
                &router,
                Method::GET,
                &format!("/lotc-stress/_doc/{id}"),
                String::new(),
            )
            .await;
            assert_eq!(status, StatusCode::OK, "missing doc {id}");
            assert_eq!(doc["found"], true, "doc {id} not found");
            assert_eq!(doc["_source"]["tag"], format!("w{w}"));
            assert_eq!(doc["_source"]["seq"], (b * DOCS_PER_BULK + i) as u64);
        }
    }
    assert_eq!(checked.len(), WRITERS * 5);

    // The process ends with this test: background work in progress would leave
    // its files behind.
    assert!(state.wait_for_lanes("lotc-stress", Duration::from_secs(60)));
    let (status, _) = send(&router, Method::DELETE, "/lotc-stress", String::new()).await;
    assert_eq!(status, StatusCode::OK);
}
