//! Memory lot M4 (`SURCH_IDMAP_DISK=1`), review fixes: a reopened index whose
//! id maps stay in their persisted file answers like the heap decode on a
//! corpus large enough for the doc-values aggregations (more than
//! `DOC_VALUES_MIN_MATCHED` = 2 048 matched documents), fails a request
//! with a 500 (never "no such document") on a storage fault without
//! poisoning the store lock, and serves concurrent reads while a first
//! write brings the maps back to the heap.
//!
//! The id-map mode override is process-wide, so every scenario runs in one
//! test, in sequence, in its own test binary.

#![cfg(unix)]

use std::path::{Path, PathBuf};

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request},
    Router,
};
use serde_json::{json, Value};
use surch_api::{app_router_with_state, state::AppState, AppRouterState};
use tower::ServiceExt;

const DOCS: usize = 3_000;
const NAMES: [&str; 7] = [
    "martin", "bernard", "dubois", "thomas", "robert", "richard", "petit",
];

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "surch-idmap-disk-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Clone)]
struct Call {
    method: Method,
    path: String,
    body: String,
    ndjson: bool,
}

impl Call {
    fn json(method: Method, path: &str, body: Value) -> Self {
        Self {
            method,
            path: path.to_owned(),
            body: if body.is_null() {
                String::new()
            } else {
                body.to_string()
            },
            ndjson: false,
        }
    }

    fn search(body: Value) -> Self {
        Self::json(Method::POST, "/big/_search?request_cache=false", body)
    }

    fn bulk(lines: String) -> Self {
        Self {
            method: Method::POST,
            path: "/_bulk".to_owned(),
            body: lines,
            ndjson: true,
        }
    }
}

async fn send(router: &Router, call: &Call) -> (u16, Vec<u8>) {
    let content_type = if call.ndjson {
        "application/x-ndjson"
    } else {
        "application/json"
    };
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(call.method.clone())
                .uri(&call.path)
                .header("content-type", content_type)
                .body(Body::from(call.body.clone()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status().as_u16();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body readable")
        .to_vec();
    (status, without_took(&bytes))
}

/// `took` is the only field allowed to differ between two runs.
fn without_took(bytes: &[u8]) -> Vec<u8> {
    const KEY: &[u8] = b"\"took\":";
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(KEY) {
            out.extend_from_slice(KEY);
            i += KEY.len();
            out.push(b'0');
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    out
}

async fn must(router: &Router, call: Call) {
    let (status, body) = send(router, &call).await;
    assert!(
        (200..300).contains(&status),
        "{} {} -> {status}: {}",
        call.method,
        call.path,
        String::from_utf8_lossy(&body)
    );
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    assert_ne!(
        parsed.get("errors"),
        Some(&Value::Bool(true)),
        "{}",
        call.path
    );
}

async fn record(router: &Router, calls: &[Call]) -> Vec<(u16, Vec<u8>)> {
    let mut out = Vec::with_capacity(calls.len());
    for call in calls {
        out.push(send(router, call).await);
    }
    out
}

fn assert_same(label: &str, calls: &[Call], left: &[(u16, Vec<u8>)], right: &[(u16, Vec<u8>)]) {
    assert_eq!(left.len(), right.len());
    for ((call, left), right) in calls.iter().zip(left).zip(right) {
        assert!(
            left == right,
            "{label}: {} {} {}\nleft  {} {}\nright {} {}",
            call.method,
            call.path,
            call.body,
            left.0,
            String::from_utf8_lossy(&left.1),
            right.0,
            String::from_utf8_lossy(&right.1)
        );
    }
}

fn doc(i: usize, generation: &str) -> String {
    format!(
        "{{\"index\":{{\"_index\":\"big\",\"_id\":\"d{i:05}\"}}}}\n{}\n",
        json!({
            "NOM": NAMES[i % NAMES.len()],
            "SEXE": if i.is_multiple_of(2) { "M" } else { "F" },
            "DEP": format!("{:02}", i % 37),
            "DATE": format!("19{:02}{:02}{:02}", 20 + i % 60, 1 + i % 12, 1 + i % 28),
            "BIRTH": format!("19{:02}{:02}{:02}", 20 + i % 60, 1 + i % 12, 1 + i % 28),
            "AGE": i % 101,
            "GEN": generation,
        })
    )
}

/// 3 000 documents, then deletes and updates (holes in the id maps), each
/// wave committed by a refresh.
async fn load(router: &Router) {
    must(
        router,
        Call::json(
            Method::PUT,
            "/big",
            json!({
                "settings": {"number_of_replicas": 0},
                "mappings": {"properties": {
                    "NOM": {"type": "text"},
                    "SEXE": {"type": "keyword"},
                    "DEP": {"type": "keyword"},
                    "DATE": {"type": "date", "format": "yyyyMMdd"},
                    "BIRTH": {"type": "text",
                        "index_prefixes": {"min_chars": 4, "max_chars": 6}},
                    "AGE": {"type": "integer"},
                    "GEN": {"type": "keyword"}
                }}
            }),
        ),
    )
    .await;
    for chunk in (0..DOCS).collect::<Vec<_>>().chunks(1_000) {
        let lines: String = chunk.iter().map(|&i| doc(i, "first")).collect();
        must(router, Call::bulk(lines)).await;
    }
    must(
        router,
        Call::json(Method::POST, "/big/_refresh", Value::Null),
    )
    .await;
    let mut wave = String::new();
    for i in (0..DOCS).filter(|i| i % 75 == 0) {
        wave.push_str(&format!(
            "{{\"delete\":{{\"_index\":\"big\",\"_id\":\"d{i:05}\"}}}}\n"
        ));
    }
    for i in (0..DOCS).filter(|i| i % 150 == 7) {
        wave.push_str(&doc(i, "second"));
    }
    must(router, Call::bulk(wave)).await;
    must(
        router,
        Call::json(Method::POST, "/big/_refresh", Value::Null),
    )
    .await;
}

/// Doc-values aggregations over more than 2 048 matched documents, hit
/// hydration (sorted, deep page), id-addressed reads.
fn battery() -> Vec<Call> {
    vec![
        Call::search(json!({"size": 0, "aggs": {
            "sexe": {"terms": {"field": "SEXE"}},
            "deps": {"terms": {"field": "DEP", "size": 50}},
            "ages": {"cardinality": {"field": "AGE"}}
        }})),
        Call::search(
            json!({"size": 0, "aggs": {"pairs": {"composite": {"size": 1000, "sources": [
                {"s": {"terms": {"field": "SEXE"}}},
                {"d": {"terms": {"field": "DEP"}}}
            ]}}}}),
        ),
        Call::search(
            json!({"size": 0, "aggs": {"pairs": {"composite": {"size": 10,
                "after": {"s": "F", "d": "30"},
                "sources": [{"s": {"terms": {"field": "SEXE"}}}, {"d": {"terms": {"field": "DEP"}}}]
            }}}}),
        ),
        Call::search(json!({"size": 0, "aggs": {"years": {"date_histogram": {
            "field": "DATE", "calendar_interval": "year"
        }}}})),
        Call::search(
            json!({"size": 0, "query": {"range": {"AGE": {"gte": 5}}}, "aggs": {
                "sexe": {"terms": {"field": "SEXE"}},
                "gen": {"terms": {"field": "GEN"}}
            }}),
        ),
        Call::search(json!({"query": {"match": {"NOM": "martin"}}, "size": 20,
            "sort": [{"AGE": "desc"}, {"DEP": "asc"}]})),
        Call::search(json!({"query": {"match_all": {}}, "size": 10, "from": 2_900})),
        Call::search(json!({"query": {"term": {"GEN": "second"}}, "size": 30})),
        Call::search(json!({"query": {"prefix": {"BIRTH": "1955"}}, "size": 7})),
        Call::search(
            json!({"query": {"bool": {"must": [{"match": {"NOM": "petit"}}],
            "filter": [{"prefix": {"BIRTH": "195503"}}]}}, "size": 7}),
        ),
        Call::search(json!({"size": 0, "query": {"prefix": {"BIRTH": "1960"}},
            "aggs": {"sexe": {"terms": {"field": "SEXE"}}}})),
        Call::json(
            Method::POST,
            "/big/_mget",
            json!({"ids": ["d00001", "d00075", "d02999", "missing", "d00157"]}),
        ),
        Call::json(Method::GET, "/big/_doc/d00002", Value::Null),
        Call::json(Method::GET, "/big/_doc/d00150", Value::Null),
        Call::json(Method::GET, "/big/_count", Value::Null),
    ]
}

/// Reads the late write `late` does not change.
fn untouched_reads() -> Vec<Call> {
    vec![
        Call::search(json!({"query": {"match": {"NOM": "martin"}}, "size": 15,
            "sort": [{"AGE": "asc"}, {"DEP": "desc"}]})),
        Call::search(json!({"size": 0, "query": {"term": {"GEN": "second"}},
            "aggs": {"deps": {"terms": {"field": "DEP", "size": 50}}}})),
        Call::json(
            Method::POST,
            "/big/_mget",
            json!({"ids": ["d00003", "d01500", "d00225"]}),
        ),
    ]
}

fn late() -> Call {
    Call::bulk(
        "{\"index\":{\"_index\":\"big\",\"_id\":\"late-1\"}}\n\
         {\"NOM\":\"zzlate\",\"SEXE\":\"M\",\"DEP\":\"99\",\"DATE\":\"19990101\",\"AGE\":7,\"GEN\":\"late\"}\n"
            .to_owned(),
    )
}

fn open(dir: &Path, id_maps_on_disk: bool) -> (Router, AppState) {
    // Memory lot M3 rides along: prefix postings on disk with the id maps.
    surch_api::state::set_idmap_disk_override(Some(id_maps_on_disk));
    surch_api::state::set_prefix_disk_override(Some(id_maps_on_disk));
    let app = AppState::open_with_data_dir(dir).expect("data directory opens");
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    assert_eq!(app.index_id_maps_on_disk("big"), id_maps_on_disk);
    assert_eq!(app.index_prefix_postings_on_disk("big"), id_maps_on_disk);
    (router, app)
}

fn ids_file(dir: &Path) -> PathBuf {
    let index_dir = std::fs::read_dir(dir.join("indices"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.file_name().is_some_and(|name| name == "i-big"))
        .expect("index directory");
    std::fs::read_dir(index_dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "ids"))
        .expect("ids file")
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn id_maps_on_disk_answer_fail_and_write_like_the_heap() {
    let calls = battery();
    let reads = untouched_reads();

    // Two identical data directories: one reopened in the heap, one on disk.
    let heap_dir = TestDir::new("heap");
    let disk_dir = TestDir::new("disk");
    let mut before = Vec::new();
    for dir in [&heap_dir, &disk_dir] {
        let (router, _app) = open(dir.path(), false);
        load(&router).await;
        before.push(record(&router, &calls).await);
    }
    assert_same("two identical builds", &calls, &before[0], &before[1]);
    let before = before.remove(0);
    for (call, (status, body)) in calls.iter().zip(&before) {
        assert!(
            *status == 200 || call.path.contains("_doc/d00150"),
            "{} -> {status}: {}",
            call.path,
            String::from_utf8_lossy(body)
        );
    }

    // Heap reopen, then a late write.
    let (heap_router, _heap_app) = open(heap_dir.path(), false);
    assert_same(
        "heap reopen",
        &calls,
        &before,
        &record(&heap_router, &calls).await,
    );
    let heap_reads = record(&heap_router, &reads).await;
    must(&heap_router, late()).await;
    must(
        &heap_router,
        Call::json(Method::POST, "/big/_refresh", Value::Null),
    )
    .await;
    let heap_after_write = record(&heap_router, &calls).await;

    // Disk reopen: same answers, twice (the walk memo and the forward FST
    // are then warm), still on disk after id-addressed reads.
    let (disk_router, disk_app) = open(disk_dir.path(), true);
    assert_same(
        "disk reopen",
        &calls,
        &before,
        &record(&disk_router, &calls).await,
    );
    assert_same(
        "disk reopen, again",
        &calls,
        &before,
        &record(&disk_router, &calls).await,
    );
    assert!(disk_app.index_id_maps_on_disk("big"));

    // Concurrent reads while the first write brings the maps to the heap.
    let mut readers = Vec::new();
    for _ in 0..6 {
        let router = disk_router.clone();
        let reads = reads.clone();
        readers.push(tokio::spawn(async move {
            let mut out = Vec::new();
            for _ in 0..4 {
                out.push(record(&router, &reads).await);
                tokio::task::yield_now().await;
            }
            out
        }));
    }
    must(&disk_router, late()).await;
    for reader in readers {
        for answers in reader.await.expect("reader task") {
            assert_same("concurrent reads", &reads, &heap_reads, &answers);
        }
    }
    assert!(
        !disk_app.index_id_maps_on_disk("big"),
        "a write materializes"
    );
    must(
        &disk_router,
        Call::json(Method::POST, "/big/_refresh", Value::Null),
    )
    .await;
    assert_same(
        "after the late write",
        &calls,
        &heap_after_write,
        &record(&disk_router, &calls).await,
    );
    drop(disk_router);
    drop(disk_app);

    // Several concurrent first writes: one materialization, every write
    // applied (review P0: never one copy of the tables per writer).
    let writers_dir = TestDir::new("writers");
    {
        let (router, _app) = open(writers_dir.path(), false);
        load(&router).await;
    }
    let (router, app) = open(writers_dir.path(), true);
    let built_before = AppState::id_map_materializations();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(6));
    let mut writers = Vec::new();
    for writer in 0..6 {
        let router = router.clone();
        let barrier = barrier.clone();
        writers.push(tokio::spawn(async move {
            barrier.wait().await;
            send(
                &router,
                &Call::json(
                    Method::PUT,
                    &format!("/big/_doc/w{writer}"),
                    json!({"NOM": "WRITER", "AGE": writer}),
                ),
            )
            .await
        }));
    }
    for writer in writers {
        let (status, body) = writer.await.expect("writer task");
        assert!(
            status == 200 || status == 201,
            "concurrent first write: {status} {}",
            String::from_utf8_lossy(&body)
        );
    }
    assert_eq!(
        AppState::id_map_materializations() - built_before,
        1,
        "concurrent first writes build the heap tables once"
    );
    assert!(!app.index_id_maps_on_disk("big"));
    must(
        &router,
        Call::json(Method::POST, "/big/_refresh", Value::Null),
    )
    .await;
    let (status, body) = send(
        &router,
        &Call::search(
            json!({"query": {"match": {"NOM": "writer"}}, "size": 0, "track_total_hits": true}),
        ),
    )
    .await;
    assert_eq!(status, 200);
    let total = serde_json::from_slice::<Value>(&body).unwrap()["hits"]["total"]["value"].clone();
    assert_eq!(total, json!(6), "every concurrent write applied");
    drop(router);
    drop(app);

    // Storage fault: the ids file loses its regions under a reopened index.
    let fault_dir = TestDir::new("fault");
    {
        let (router, _app) = open(fault_dir.path(), false);
        load(&router).await;
    }
    let (router, app) = open(fault_dir.path(), true);
    let ids = ids_file(fault_dir.path());
    std::fs::OpenOptions::new()
        .write(true)
        .open(&ids)
        .unwrap()
        .set_len(64)
        .unwrap();
    let aggs_only = &calls[..5];
    // Liveness needs no read of the maps: the aggregations still answer.
    assert_same(
        "aggregations under a fault",
        aggs_only,
        &before[..5],
        &record(&router, aggs_only).await,
    );
    let hits = Call::search(json!({"query": {"match_all": {}}, "size": 5}));
    for call in [
        hits.clone(),
        Call::json(Method::GET, "/big/_doc/d00002", Value::Null),
        late(),
    ] {
        let (status, body) = send(&router, &call).await;
        assert_eq!(
            status,
            500,
            "{} {} must fail, not answer from missing maps: {}",
            call.method,
            call.path,
            String::from_utf8_lossy(&body)
        );
    }
    // The failed write left the index on disk and the store lock usable.
    assert!(app.index_id_maps_on_disk("big"));
    assert_same(
        "aggregations after the failed write",
        aggs_only,
        &before[..5],
        &record(&router, aggs_only).await,
    );
    surch_api::state::set_idmap_disk_override(None);
    surch_api::state::set_prefix_disk_override(None);
}
