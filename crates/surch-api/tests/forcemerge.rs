use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use std::{collections::BTreeSet, fmt::Write as _, path::PathBuf};
use surch_api::{app_router_with_state, state::AppState, AppRouterState};
use tower::ServiceExt;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let nanos = std::time::UNIX_EPOCH.elapsed().unwrap().as_nanos();
        let path =
            std::env::temp_dir().join(format!("surch-forcemerge-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }

    fn segments(&self) -> BTreeSet<PathBuf> {
        let dir = std::fs::read_dir(self.0.join("indices"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "seg"))
            .collect()
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open(dir: &TestDir) -> (AppState, Router) {
    let state = AppState::open_with_data_dir(&dir.0).unwrap();
    let router = app_router_with_state(AppRouterState {
        app: state.clone(),
        ..Default::default()
    });
    (state, router)
}

async fn send(router: &Router, method: Method, path: &str, body: String) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::from(body))
        .unwrap();
    let response = router.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

async fn ok(router: &Router, method: Method, path: &str, body: String) -> Value {
    let (status, text) = send(router, method, path, body).await;
    assert!(status.is_success(), "{path}: {status} {text}");
    serde_json::from_str(&text).unwrap()
}

async fn deleted(router: &Router) -> u64 {
    let value = ok(
        router,
        Method::GET,
        "/_cat/indices/merge-docs?format=json&h=docs.deleted",
        String::new(),
    )
    .await;
    value[0]["docs.deleted"].as_str().unwrap().parse().unwrap()
}

async fn check_deleted_gauge(router: &Router, expected: u64) {
    let (status, text) = send(router, Method::GET, "/_prometheus_metrics", String::new()).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        text.lines()
            .any(|line| line
                == format!("surch_index_deleted_docs{{index=\"merge-docs\"}} {expected}")),
        "deleted docs gauge: {text}"
    );
}

async fn bulk(router: &Router, count: usize, name: &str) {
    let mut ndjson = String::new();
    for id in 0..count {
        writeln!(ndjson, "{}", json!({"index": {"_id": id.to_string()}})).unwrap();
        writeln!(ndjson, "{}", json!({"name": name})).unwrap();
    }
    assert_eq!(
        ok(router, Method::POST, "/merge-docs/_bulk", ndjson).await["errors"],
        false
    );
}

#[tokio::test]
async fn force_merge_preserves_the_manifest_flush_contract() {
    let dir = TestDir::new();
    let route = "/merge-docs/_forcemerge?max_num_segments=1";
    {
        let (state, router) = open(&dir);
        ok(
            &router,
            Method::PUT,
            "/merge-docs",
            json!({"mappings": {"properties": {
                "name": {"type": "text", "index_prefixes": {"min_chars": 2, "max_chars": 5}}
            }}})
            .to_string(),
        )
        .await;
        state.set_merge_fanin_override("merge-docs", 0);
        state.set_merge_floor_docs_override("merge-docs", 0);
        let empty = dir.segments();
        assert_eq!(
            ok(&router, Method::POST, route, String::new()).await,
            json!({"_shards": {"total": 1, "successful": 1, "failed": 0}})
        );
        assert_eq!(dir.segments(), empty);

        bulk(&router, 20, "marie").await;
        ok(&router, Method::POST, "/merge-docs/_refresh", String::new()).await;
        let single = dir.segments();
        ok(&router, Method::POST, route, String::new()).await;
        assert_eq!(dir.segments(), single);

        bulk(&router, 11, "jean").await;
        ok(&router, Method::POST, "/merge-docs/_refresh", String::new()).await;
        assert_eq!(deleted(&router).await, 11);
        check_deleted_gauge(&router, 11).await;
        let segments = dir.segments();
        ok(
            &router,
            Method::POST,
            &format!("{route}&flush=false"),
            String::new(),
        )
        .await;
        assert_eq!(state.index_segment_count("merge-docs"), 1);
        assert_eq!(deleted(&router).await, 0);
        assert_eq!(dir.segments(), segments);
    }
    {
        let (state, router) = open(&dir);
        assert_eq!(state.index_segment_count("merge-docs"), 2);
        assert_eq!(deleted(&router).await, 11);
        ok(
            &router,
            Method::POST,
            &format!("{route}&only_expunge_deletes=false"),
            String::new(),
        )
        .await;
        assert_eq!(state.index_segment_count("merge-docs"), 1);
        assert_eq!(deleted(&router).await, 0);
        check_deleted_gauge(&router, 0).await;
        let result = ok(
            &router,
            Method::POST,
            "/merge-docs/_search",
            json!({
                "query": {"prefix": {"name": "mar"}}, "track_total_hits": true
            })
            .to_string(),
        )
        .await;
        assert_eq!(result["hits"]["total"]["value"], 9);
        let files = dir.segments();
        ok(&router, Method::POST, route, String::new()).await;
        assert_eq!(dir.segments(), files);
    }
    let (state, router) = open(&dir);
    assert_eq!(state.index_segment_count("merge-docs"), 1);
    assert_eq!(deleted(&router).await, 0);
    ok(&router, Method::DELETE, "/merge-docs/_doc/0", String::new()).await;
    ok(&router, Method::POST, "/merge-docs/_refresh", String::new()).await;
    assert_eq!(deleted(&router).await, 1);
    ok(
        &router,
        Method::POST,
        "/merge-docs/_forcemerge?only_expunge_deletes=true&flush",
        String::new(),
    )
    .await;
    assert_eq!(deleted(&router).await, 0);
    ok(&router, Method::DELETE, "/merge-docs", String::new()).await;
    check_deleted_gauge(&router, 0).await;
}

#[tokio::test]
async fn force_merge_resolves_aliases_and_rejects_invalid_params() {
    let dir = TestDir::new();
    let (_, router) = open(&dir);
    for index in ["first", "second"] {
        ok(
            &router,
            Method::PUT,
            &format!("/{index}"),
            json!({"aliases": {"both": {}}}).to_string(),
        )
        .await;
    }
    let result = ok(
        &router,
        Method::POST,
        "/both/_forcemerge?max_num_segments=1",
        String::new(),
    )
    .await;
    assert_eq!(
        result,
        json!({"_shards": {"total": 2, "successful": 2, "failed": 0}})
    );
    for query in [
        "max_num_segments=1&only_expunge_deletes=true",
        "max_num_segments=0&only_expunge_deletes=true",
        "max_num_segments=2",
        "max_num_segments=abc",
        "flush=maybe",
        "wait_for_completion=false",
        "unexpected=true",
    ] {
        let (status, body) = send(
            &router,
            Method::POST,
            &format!("/both/_forcemerge?{query}"),
            String::new(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
    }
    let (status, _) = send(&router, Method::POST, "/missing/_forcemerge", String::new()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
