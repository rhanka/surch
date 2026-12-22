//! Integration tests for the ES-parity `_snapshot` REST surface
//! (`C-SNAPSHOT-S1`).
//!
//! Every test drives the public HTTP router via `tower::ServiceExt`,
//! exactly as a real Elasticsearch client would. Repository storage
//! is the on-disk `FsRepository`; each test allocates a per-PID, per-
//! test temporary directory under `std::env::temp_dir()`.

use axum::{
    body::{to_bytes, Body},
    http::{header, Method, Request, StatusCode},
};
use serde_json::{json, Value};
use std::path::PathBuf;
use surch_api::app_router;
use tower::ServiceExt;

/// A directory of a test, removed when it goes out of scope, whether the test
/// passed or not.
struct Scratch(std::path::PathBuf);

impl Scratch {
    fn new(tag: &str) -> Self {
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let nanos = std::time::UNIX_EPOCH
            .elapsed()
            .map_or(0, |elapsed| elapsed.as_nanos());
        let name = format!(
            "surch-test-{tag}-{}-{nanos}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).expect("scratch directory");
        Self(dir)
    }
}

impl std::ops::Deref for Scratch {
    type Target = std::path::PathBuf;
    fn deref(&self) -> &std::path::PathBuf {
        &self.0
    }
}

impl AsRef<std::path::Path> for Scratch {
    fn as_ref(&self) -> &std::path::Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn tempdir(tag: &str) -> Scratch {
    Scratch::new(tag)
}

async fn read_json(response: axum::response::Response<Body>) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|err| {
            panic!(
                "body should be json (got {} bytes, err={err}, raw={:?})",
                bytes.len(),
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, json)
}

async fn put(router: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    read_json(response).await
}

async fn post(router: &axum::Router, uri: &str, body: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(uri)
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    read_json(response).await
}

async fn get(router: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(uri)
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    read_json(response).await
}

async fn delete_(router: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri(uri)
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    read_json(response).await
}

async fn bulk_index(router: &axum::Router, index: &str, docs: &[(String, Value)]) {
    let mut ndjson = String::new();
    for (id, source) in docs {
        ndjson.push_str(
            &serde_json::to_string(&json!({
                "index": { "_index": index, "_id": id }
            }))
            .unwrap(),
        );
        ndjson.push('\n');
        ndjson.push_str(&source.to_string());
        ndjson.push('\n');
    }
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_bulk")
                .header(header::CONTENT_TYPE, "application/x-ndjson")
                .body(Body::from(ndjson))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(response.status().is_success());
}

#[tokio::test]
async fn put_fs_repository_then_get_returns_metadata() {
    let router = app_router();
    let dir = tempdir("put-fs");

    let (status, body) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "PUT repo body: {body}");
    assert_eq!(body, json!({ "acknowledged": true }));

    let (status, body) = get(&router, "/_snapshot/local").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["local"]["type"], json!("fs"));
    assert_eq!(
        body["local"]["settings"]["location"],
        json!(dir.display().to_string())
    );
}

#[tokio::test]
async fn put_unknown_repository_type_is_rejected() {
    // `gcs` is intentionally unwired — `s3` (incl. R2 / MinIO / GCS
    // interop endpoint) is the only non-fs backend in C-SNAPSHOT-S2.
    let router = app_router();
    let (status, body) = put(
        &router,
        "/_snapshot/cloud",
        json!({
            "type": "gcs",
            "settings": { "bucket": "irrelevant" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], json!("repository_exception"));
    let reason = body["error"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("gcs") && reason.contains("not supported"),
        "reason should mention unsupported type, got `{reason}`"
    );
}

#[tokio::test]
async fn snapshot_take_and_get_reports_success() {
    let router = app_router();
    let dir = tempdir("take");

    // Register repository.
    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Build a 100-doc index.
    let (status, _) = put(
        &router,
        "/source",
        json!({
            "mappings": {
                "properties": {
                    "title": { "type": "text" },
                    "category": { "type": "keyword" }
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let docs: Vec<(String, Value)> = (0_u32..100_u32)
        .map(|n| {
            let category = if n.is_multiple_of(2) {
                "science"
            } else {
                "fiction"
            };
            (
                format!("doc-{n}"),
                json!({
                    "title": format!("alpha beta gamma {n}"),
                    "category": category,
                }),
            )
        })
        .collect();
    bulk_index(&router, "source", &docs).await;

    // Take the snapshot.
    let (status, body) = put(
        &router,
        "/_snapshot/local/snap-1",
        json!({ "indices": "source", "include_global_state": false }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "take body: {body}");
    assert_eq!(body["snapshot"]["snapshot"], json!("snap-1"));
    assert_eq!(body["snapshot"]["state"], json!("SUCCESS"));
    assert_eq!(body["snapshot"]["indices"], json!(["source"]));

    // Fetch metadata.
    let (status, body) = get(&router, "/_snapshot/local/snap-1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["snapshots"][0]["snapshot"], json!("snap-1"));
    assert_eq!(body["snapshots"][0]["state"], json!("SUCCESS"));
}

#[tokio::test]
async fn snapshot_get_all_returns_every_snapshot_in_repository() {
    let router = app_router();
    let dir = tempdir("get-all");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = put(&router, "/idx", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    bulk_index(
        &router,
        "idx",
        &[("doc-1".into(), json!({ "title": "alpha", "category": "x" }))],
    )
    .await;

    let (status, body) = put(
        &router,
        "/_snapshot/local/snap-a",
        json!({ "indices": "idx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "snap-a take body: {body}");

    let (status, body) = put(
        &router,
        "/_snapshot/local/snap-b",
        json!({ "indices": "idx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "snap-b take body: {body}");

    let (status, body) = get(&router, "/_snapshot/local/_all").await;
    assert_eq!(status, StatusCode::OK, "get all body: {body}");
    assert_eq!(body["snapshots"].as_array().map(Vec::len), Some(2));
    assert_eq!(body["snapshots"][0]["snapshot"], json!("snap-a"));
    assert_eq!(body["snapshots"][0]["state"], json!("SUCCESS"));
    assert_eq!(body["snapshots"][1]["snapshot"], json!("snap-b"));
    assert_eq!(body["snapshots"][1]["state"], json!("SUCCESS"));
}

#[tokio::test]
async fn snapshot_delete_then_get_returns_404() {
    let router = app_router();
    let dir = tempdir("delete");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = put(&router, "/idx", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    bulk_index(
        &router,
        "idx",
        &[("doc-1".into(), json!({ "title": "alpha", "category": "x" }))],
    )
    .await;

    let (status, _) = put(
        &router,
        "/_snapshot/local/snap-2",
        json!({ "indices": "idx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = delete_(&router, "/_snapshot/local/snap-2").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({ "acknowledged": true }));

    let (status, body) = get(&router, "/_snapshot/local/snap-2").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], json!("snapshot_missing_exception"));
}

#[tokio::test]
async fn snapshot_restore_round_trip_brings_docs_back() {
    let router = app_router();
    let dir = tempdir("restore");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = put(
        &router,
        "/source",
        json!({
            "mappings": {
                "properties": {
                    "title": { "type": "text" },
                    "category": { "type": "keyword" }
                }
            }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let docs: Vec<(String, Value)> = (0_u32..100_u32)
        .map(|n| {
            let category = if n.is_multiple_of(2) {
                "science"
            } else {
                "fiction"
            };
            (
                format!("doc-{n}"),
                json!({
                    "title": format!("alpha beta gamma {n}"),
                    "category": category,
                }),
            )
        })
        .collect();
    bulk_index(&router, "source", &docs).await;

    let (status, _) = put(
        &router,
        "/_snapshot/local/snap-3",
        json!({ "indices": "source" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    // Drop the live index entirely.
    let (status, _) = delete_(&router, "/source").await;
    assert_eq!(status, StatusCode::OK);

    // Restore from the snapshot.
    let (status, body) = post(
        &router,
        "/_snapshot/local/snap-3/_restore",
        json!({ "indices": "source" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "restore body: {body}");
    assert_eq!(body["snapshot"]["indices"], json!(["source"]));

    // Same match query → same hit count.
    let (status, body) = post(
        &router,
        "/source/_search",
        json!({ "query": { "match": { "title": "alpha" } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let total = body["hits"]["total"]["value"]
        .as_u64()
        .expect("hits.total.value should be number");
    assert_eq!(total, 100, "every doc must come back after restore");

    // Keyword mapping survives the round trip.
    let (status, body) = post(
        &router,
        "/source/_search",
        json!({ "query": { "match": { "category": "science" } } }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let total = body["hits"]["total"]["value"]
        .as_u64()
        .expect("hits.total.value should be number");
    assert_eq!(total, 50, "keyword mapping must round-trip");
}

#[tokio::test]
async fn snapshot_restore_over_existing_index_returns_snapshot_exception() {
    let router = app_router();
    let dir = tempdir("restore-conflict");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = put(&router, "/source", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    bulk_index(
        &router,
        "source",
        &[("doc-1".into(), json!({ "title": "alpha" }))],
    )
    .await;

    let (status, _) = put(
        &router,
        "/_snapshot/local/snap-conflict",
        json!({ "indices": "source" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = post(
        &router,
        "/_snapshot/local/snap-conflict/_restore",
        json!({ "indices": "source" }),
    )
    .await;
    // L6.2: ES 8.6.1 `RestoreService` raises a `SnapshotRestoreException`
    // (no REST status of its own -> 500), `[repo:snap/uuid] cannot restore
    // index [x] because an open index with same name already exists ...`.
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body["error"]["type"], json!("snapshot_restore_exception"));
    let reason = body["error"]["reason"].as_str().unwrap_or_default();
    assert!(
        reason.contains("cannot restore index [source]") && reason.contains("already exists"),
        "reason should explain the existing-index restore conflict, got `{reason}`"
    );
}

#[tokio::test]
async fn snapshot_take_when_repository_missing_returns_404() {
    let router = app_router();

    let (status, _) = put(&router, "/whatever", json!({})).await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = put(
        &router,
        "/_snapshot/never_registered/snap-x",
        json!({ "indices": "whatever" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["type"], json!("repository_missing_exception"));
}

#[tokio::test]
async fn verify_known_repository_returns_local_node() {
    let router = app_router();
    let dir = tempdir("verify-ok");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = post(&router, "/_snapshot/local/_verify", json!({})).await;
    assert_eq!(status, StatusCode::OK, "verify body: {body}");
    assert_eq!(body["nodes"]["local"]["name"], json!("surch"));

    let (status, body) = get(&router, "/_snapshot/local/_verify").await;
    assert_eq!(status, StatusCode::OK, "verify GET body: {body}");
    assert_eq!(body["nodes"]["local"]["name"], json!("surch"));
}

#[tokio::test]
async fn verify_unknown_repository_returns_404() {
    let router = app_router();
    let (status, body) = post(&router, "/_snapshot/missing/_verify", json!({})).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "verify body: {body}");
    assert_eq!(body["error"]["type"], json!("repository_missing_exception"));
}

#[tokio::test]
async fn snapshot_status_global_is_empty_for_synchronous_takes() {
    let router = app_router();
    let dir = tempdir("status-global");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = get(&router, "/_snapshot/_status").await;
    assert_eq!(status, StatusCode::OK, "global status body: {body}");
    assert_eq!(body, json!({ "snapshots": [] }));

    let (status, body) = get(&router, "/_snapshot/local/_status").await;
    assert_eq!(status, StatusCode::OK, "repo status body: {body}");
    assert_eq!(body, json!({ "snapshots": [] }));
}

#[tokio::test]
async fn snapshot_status_repo_unknown_repository_returns_404() {
    let router = app_router();
    let (status, body) = get(&router, "/_snapshot/missing/_status").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["error"]["type"], json!("repository_missing_exception"));
}

#[tokio::test]
async fn snapshot_status_one_returns_success_shape_for_terminal_take() {
    let router = app_router();
    let dir = tempdir("status-one");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = put(&router, "/idx", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    bulk_index(
        &router,
        "idx",
        &[("d1".into(), json!({ "title": "alpha", "category": "x" }))],
    )
    .await;

    let (status, body) = put(
        &router,
        "/_snapshot/local/snap-1",
        json!({ "indices": "idx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "take body: {body}");

    let (status, body) = get(&router, "/_snapshot/local/snap-1/_status").await;
    assert_eq!(status, StatusCode::OK, "status body: {body}");
    let snap = &body["snapshots"][0];
    assert_eq!(snap["snapshot"], json!("snap-1"));
    assert_eq!(snap["repository"], json!("local"));
    assert_eq!(snap["state"], json!("SUCCESS"));
    assert_eq!(snap["shards_stats"]["total"], json!(1));
    assert_eq!(snap["shards_stats"]["done"], json!(1));
    assert_eq!(snap["shards_stats"]["failed"], json!(0));
    assert!(
        snap["indices"]["idx"].is_object(),
        "indices entry missing: {body}"
    );
}

#[tokio::test]
async fn snapshot_status_one_all_returns_every_snapshot() {
    let router = app_router();
    let dir = tempdir("status-all");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = put(&router, "/idx", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    bulk_index(
        &router,
        "idx",
        &[("d1".into(), json!({ "title": "alpha", "category": "x" }))],
    )
    .await;

    for name in ["snap-a", "snap-b"] {
        let (status, body) = put(
            &router,
            &format!("/_snapshot/local/{name}"),
            json!({ "indices": "idx" }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{name} body: {body}");
    }

    let (status, body) = get(&router, "/_snapshot/local/_all/_status").await;
    assert_eq!(status, StatusCode::OK, "status _all body: {body}");
    assert_eq!(
        body["snapshots"].as_array().map(Vec::len),
        Some(2),
        "expected two snapshots, got: {body}"
    );
}

#[tokio::test]
async fn snapshot_status_one_missing_snapshot_returns_404() {
    let router = app_router();
    let dir = tempdir("status-missing");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = get(&router, "/_snapshot/local/never-taken/_status").await;
    assert_eq!(status, StatusCode::NOT_FOUND, "body: {body}");
    assert_eq!(body["error"]["type"], json!("snapshot_missing_exception"));
}

#[tokio::test]
async fn double_take_with_same_name_is_rejected() {
    let router = app_router();
    let dir = tempdir("double");

    let (status, _) = put(
        &router,
        "/_snapshot/local",
        json!({
            "type": "fs",
            "settings": { "location": dir.display().to_string() }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, _) = put(&router, "/idx", json!({})).await;
    assert_eq!(status, StatusCode::OK);
    bulk_index(
        &router,
        "idx",
        &[("doc-1".into(), json!({ "title": "alpha", "category": "x" }))],
    )
    .await;

    let (status, _) = put(
        &router,
        "/_snapshot/local/snap-dup",
        json!({ "indices": "idx" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, body) = put(
        &router,
        "/_snapshot/local/snap-dup",
        json!({ "indices": "idx" }),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["type"],
        json!("invalid_snapshot_name_exception")
    );
}
