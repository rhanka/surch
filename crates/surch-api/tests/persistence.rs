//! MVP L6 gate — persistent index: restart without re-indexing
//! (`plan/mvp-matchid.md` L6, `docs/ops/persistence.md`).
//!
//! Every test builds state through the public HTTP router on top of
//! `AppState::open_with_data_dir`, records a battery of responses, drops
//! EVERY handle on the state (router included, which also releases the data
//! directory lock), reopens the directory and requires the very same bytes
//! back — `took` excepted, it is wall-clock time. The battery replays the
//! frozen matchID `deces` slice with its v2 mapping (custom analyzers,
//! `raw`/`autocomplete` multi-fields) and the `deces_v1` replay set, plus
//! fuzzy / range / prefix / sort / aggregation / alias / geo / date requests
//! and documents updated and deleted between two refreshes.
//!
//! Test data directories live under `$TMPDIR/l6-data/` (override with
//! `SURCH_L6_TEST_DIR`) and are removed when each test ends.

use std::path::{Path, PathBuf};

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request},
    Router,
};
use serde_json::{json, Value};
use surch_api::{app_router_with_state, state::AppState, AppRouterState};
use surch_index::mapping::IndexMapping;
use tower::ServiceExt;

const MAPPING_V2: &str = include_str!("../../../tests/matchid_compat/deces/mapping_v2.json");
const SLICE_NDJSON: &str = include_str!("../../../tests/matchid_compat/deces/slice-1000.ndjson");
const REPLAY: &str = "../../tests/matchid_compat/replays/deces_v1.json";

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let base = std::env::var_os("SURCH_L6_TEST_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = base.join(format!("{tag}-{}-{nanos}", std::process::id()));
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

fn open(dir: &Path) -> (Router, AppState) {
    let app = AppState::open_with_data_dir(dir).expect("data directory opens");
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    (router, app)
}

#[derive(Clone)]
struct Call {
    method: Method,
    path: String,
    body: String,
    ndjson: bool,
}

impl Call {
    fn new(method: Method, path: &str, body: Value) -> Self {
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

    fn ndjson(path: &str, lines: String) -> Self {
        Self {
            method: Method::POST,
            path: path.to_owned(),
            body: lines,
            ndjson: true,
        }
    }
}

async fn call(router: &Router, call: &Call) -> (u16, Vec<u8>) {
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
    (status, bytes)
}

#[tokio::test]
async fn committed_write_revisions_survive_reopen_and_metadata_only_deletes() {
    let dir = TestDir::new("write-revisions");
    let (router, app) = open(dir.path());
    let write = |method, id: &str, body| Call::new(method, &format!("/products/_doc/{id}"), body);
    for (request, expected) in [
        (write(Method::PUT, "1", json!({"label":"one"})), 201),
        (write(Method::PUT, "1", json!({"label":"one updated"})), 200),
        (write(Method::PUT, "2", json!({"label":"two"})), 201),
        (write(Method::PUT, "3", json!({"label":"three"})), 201),
        (write(Method::DELETE, "3", Value::Null), 200),
    ] {
        assert_eq!(call(&router, &request).await.0, expected);
    }
    app.refresh_index("products").unwrap();
    assert_eq!(
        call(&router, &write(Method::DELETE, "3", Value::Null))
            .await
            .0,
        404
    );
    let mut previous = Default::default();
    assert!(app
        .auto_commit_idle_small_indices(&mut previous, 100)
        .is_empty());
    assert_eq!(
        app.auto_commit_idle_small_indices(&mut previous, 100),
        ["products"]
    );
    drop(router);
    drop(app);

    let (router, _app) = open(dir.path());
    let checks = [
        (
            Call::new(
                Method::POST,
                "/products/_update/1",
                json!({"doc":{"label":"one updated"}}),
            ),
            200,
            "1",
            "noop",
            2,
            1,
            0,
        ),
        (
            Call::new(
                Method::POST,
                "/products/_update/2",
                json!({"doc":{"label":"two"}}),
            ),
            200,
            "2",
            "noop",
            1,
            2,
            0,
        ),
        (
            write(Method::PUT, "3", json!({"label":"three again"})),
            201,
            "3",
            "created",
            4,
            6,
            1,
        ),
        (
            write(Method::PUT, "1", json!({"label":"one again"})),
            200,
            "1",
            "updated",
            3,
            7,
            1,
        ),
    ];
    for (request, status, id, result, version, seq_no, shards) in checks {
        let (actual_status, body) = call(&router, &request).await;
        assert_eq!(actual_status, status);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!({
                "_index": "products", "_type": "_doc", "_id": id, "_version": version,
                "result": result, "_seq_no": seq_no, "_primary_term": 1,
                "_shards": {"total": shards, "successful": shards, "failed": 0}
            })
        );
    }
}

async fn must(router: &Router, request: Call) -> Vec<u8> {
    let (status, body) = call(router, &request).await;
    assert!(
        (200..300).contains(&status),
        "{} {} -> {status}: {}",
        request.method,
        request.path,
        String::from_utf8_lossy(&body)
    );
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    assert_ne!(
        parsed.get("errors"),
        Some(&Value::Bool(true)),
        "{} reported item errors: {}",
        request.path,
        String::from_utf8_lossy(&body)
    );
    body
}

/// Replace every `"took":<digits>` value by `0` — the only field allowed to
/// differ between two executions of the same request. Everything else is
/// compared byte for byte (scores, sort values, aggregation buckets, order).
fn normalize(bytes: &[u8]) -> Vec<u8> {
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

fn slice_chunks(chunks: usize) -> Vec<String> {
    let lines: Vec<&str> = SLICE_NDJSON.lines().filter(|l| !l.is_empty()).collect();
    let docs = lines.len() / 2;
    let per = docs.div_ceil(chunks);
    lines
        .chunks(per * 2)
        .map(|chunk| {
            let mut out = chunk.join("\n");
            out.push('\n');
            out
        })
        .collect()
}

fn places_ndjson(range: std::ops::Range<usize>, variant: &str) -> String {
    const KINDS: [&str; 3] = ["museum", "park", "station"];
    let mut out = String::new();
    for i in range {
        let lat = 43.0 + (i % 17) as f64 * 0.37;
        let lon = -1.0 + (i % 13) as f64 * 0.41;
        let year = 1990 + (i % 30);
        let month = 1 + (i % 12);
        out.push_str(&format!(
            "{{\"index\":{{\"_index\":\"places\",\"_id\":\"p{i}\"}}}}\n"
        ));
        out.push_str(
            &json!({
                "name": format!("{variant} {} place {}", KINDS[i % 3], i % 7),
                "kind": KINDS[i % 3],
                "location": {"lat": lat, "lon": lon},
                "opened": format!("{year}{month:02}15"),
                "rating": (i % 5) as f64 + 0.5,
            })
            .to_string(),
        );
        out.push('\n');
    }
    out
}

/// Build the two indices + aliases, with a refresh after each write wave.
async fn load(router: &Router, app: &AppState) {
    let mapping: Value = serde_json::from_str(MAPPING_V2).unwrap();
    must(router, Call::new(Method::PUT, "/deces", mapping)).await;
    // Disk-backed postings + one sealed segment per bulk chunk + no merge:
    // the reopened index must serve a genuinely multi-segment layout.
    app.set_postings_disk_enabled("deces", true);
    app.set_flush_budget_bytes_override("deces", Some(1));
    app.set_merge_fanin_override("deces", 0);
    for chunk in slice_chunks(4) {
        must(router, Call::ndjson("/_bulk", chunk)).await;
    }
    must(
        router,
        Call::new(Method::POST, "/deces/_refresh", Value::Null),
    )
    .await;
    assert!(
        app.index_segment_count("deces") >= 4,
        "deces must be multi-segment"
    );

    must(
        router,
        Call::new(
            Method::PUT,
            "/places",
            json!({
                "settings": {"number_of_replicas": 0},
                "mappings": {"properties": {
                    "name": {"type": "text", "analyzer": "standard"},
                    "kind": {"type": "keyword"},
                    "location": {"type": "geo_point"},
                    "opened": {"type": "date", "format": "yyyyMMdd"},
                    "rating": {"type": "float"}
                }},
                "aliases": {"landmarks": {}}
            }),
        ),
    )
    .await;
    must(router, Call::ndjson("/_bulk", places_ndjson(0..60, "old"))).await;
    must(
        router,
        Call::new(Method::POST, "/places/_refresh", Value::Null),
    )
    .await;
    // Second wave: updates of existing ids, deletes, fresh inserts.
    let mut wave = places_ndjson(10..20, "new");
    for i in [3, 4, 25, 59] {
        wave.push_str(&format!(
            "{{\"delete\":{{\"_index\":\"places\",\"_id\":\"p{i}\"}}}}\n"
        ));
    }
    wave.push_str(&places_ndjson(60..75, "fresh"));
    must(router, Call::ndjson("/_bulk", wave)).await;
    must(
        router,
        Call::new(Method::POST, "/places/_refresh", Value::Null),
    )
    .await;

    must(
        router,
        Call::new(
            Method::POST,
            "/_aliases",
            json!({"actions": [
                {"add": {"index": "deces", "alias": "everything"}},
                {"add": {"index": "places", "alias": "everything"}},
                {"add": {"index": "deces", "alias": "deces-current", "is_write_index": true}}
            ]}),
        ),
    )
    .await;
}

fn replay_calls() -> Vec<Call> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(REPLAY);
    let manifest = matchid_replay::load_replay(path.to_str().unwrap()).expect("replay parses");
    let mut calls = Vec::new();
    for entry in manifest.requests {
        if entry.skip.is_some() || entry.request.path.contains("scroll") {
            continue;
        }
        let method = Method::from_bytes(entry.request.method.as_bytes()).unwrap();
        match (&entry.request.body, &entry.request.body_ndjson) {
            (_, Some(lines)) => {
                let mut body = String::new();
                for line in lines {
                    body.push_str(&line.to_string());
                    body.push('\n');
                }
                calls.push(Call {
                    method,
                    path: entry.request.path.clone(),
                    body,
                    ndjson: true,
                });
            }
            (Some(body), None) => calls.push(Call::new(method, &entry.request.path, body.clone())),
            (None, None) => calls.push(Call::new(method, &entry.request.path, Value::Null)),
        }
    }
    assert!(calls.len() >= 25, "replay set unexpectedly small");
    calls
}

fn battery() -> Vec<Call> {
    let mut calls = replay_calls();
    let search = |path: &str, body: Value| Call::new(Method::POST, path, body);
    calls.extend([
        search("/deces/_search", json!({"query": {"fuzzy": {"NOM": {"value": "DUPOMT", "fuzziness": "AUTO"}}}, "size": 7})),
        search("/deces/_search", json!({"query": {"match": {"NOM": {"query": "martn", "fuzziness": 1}}}, "size": 7})),
        search("/deces/_search", json!({"query": {"range": {"SOURCE_LINE": {"gte": 100, "lte": 260}}}, "sort": [{"SOURCE_LINE": "desc"}], "size": 9})),
        search("/deces/_search", json!({"query": {"range": {"DATE_DECES": {"gte": "19900101", "lt": "20000101"}}}, "size": 5})),
        search("/deces/_search", json!({"size": 0, "aggs": {"sexe": {"terms": {"field": "SEXE"}}, "communes": {"cardinality": {"field": "COMMUNE_DECES"}}, "sources": {"terms": {"field": "SOURCE", "size": 3}}}})),
        search("/deces/_search", json!({"query": {"match": {"PRENOMS": "MARIE"}}, "sort": [{"NOM.raw": "asc"}, {"SOURCE_LINE": "asc"}], "size": 12})),
        search("/deces/_search", json!({"query": {"prefix": {"NOM": "dup"}}, "size": 6})),
        search("/deces/_search", json!({"query": {"match": {"NOM.autocomplete": "mar"}}, "size": 6})),
        search("/deces/_search", json!({"query": {"bool": {"must": [{"match": {"NOM": "MARTIN"}}], "filter": [{"term": {"SEXE": "F"}}], "should": [{"match": {"PRENOMS": "MARIE"}}]}}, "size": 10})),
        search("/deces/_search", json!({"query": {"terms": {"COMMUNE_DECES": ["BREST", "LEHAVRE", "ANGERS"]}}, "size": 4})),
        search("/deces/_search", json!({"query": {"multi_match": {"query": "JEAN DUPONT", "fields": ["NOM", "PRENOMS"]}}, "size": 8})),
        search("/deces/_search", json!({"query": {"match_all": {}}, "size": 3, "from": 997})),
        search("/deces/_count", json!({"query": {"term": {"SEXE": "F"}}})),
        search("/deces-current/_search", json!({"query": {"match": {"NOM": "BERNARD"}}, "size": 4})),
        search("/everything/_search", json!({"query": {"match_all": {}}, "size": 5})),
        search("/places/_search", json!({"query": {"geo_distance": {"distance": "120km", "location": {"lat": 44.5, "lon": 0.6}}}, "size": 50})),
        search("/places/_search", json!({"query": {"geo_bounding_box": {"location": {"top_left": {"lat": 47.0, "lon": -1.0}, "bottom_right": {"lat": 44.0, "lon": 2.0}}}}, "size": 50})),
        search("/places/_search", json!({"query": {"range": {"opened": {"gte": "20000101"}}}, "size": 0, "aggs": {"per_year": {"date_histogram": {"field": "opened", "calendar_interval": "year"}}, "kinds": {"terms": {"field": "kind"}}}})),
        search("/places/_search", json!({"query": {"match": {"name": "new museum place"}}, "size": 20})),
        search("/landmarks/_search", json!({"query": {"term": {"kind": "park"}}, "sort": [{"rating": "desc"}], "size": 20})),
        search("/places/_count", Value::Null),
        search("/deces/_mget", json!({"ids": ["deces_00042", "deces_00999", "missing"]})),
        search("/places/_mget", json!({"ids": ["p12", "p4", "p61"]})),
        Call::new(Method::GET, "/deces/_mapping", Value::Null),
        Call::new(Method::GET, "/deces", Value::Null),
        Call::new(Method::GET, "/places", Value::Null),
        Call::new(Method::GET, "/_alias", Value::Null),
    ]);
    calls
}

async fn record(router: &Router, calls: &[Call]) -> Vec<(u16, Vec<u8>)> {
    let mut out = Vec::with_capacity(calls.len());
    for request in calls {
        let (status, body) = call(router, request).await;
        out.push((status, normalize(&body)));
    }
    out
}

fn assert_same(label: &str, calls: &[Call], before: &[(u16, Vec<u8>)], after: &[(u16, Vec<u8>)]) {
    assert_eq!(before.len(), after.len());
    for ((request, left), right) in calls.iter().zip(before).zip(after) {
        assert_eq!(
            left,
            right,
            "{label}: {} {} {} diverged after reopen\nbefore: {}\nafter:  {}",
            request.method,
            request.path,
            request.body,
            String::from_utf8_lossy(&left.1),
            String::from_utf8_lossy(&right.1)
        );
    }
}

/// The id-map mode override is process-wide: the two round trips below
/// set it explicitly and never overlap, so each exercises its own mode
/// (review P1.4).
static ID_MAP_MODE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[tokio::test]
async fn reopen_serves_byte_identical_responses() {
    let _mode = ID_MAP_MODE.lock().await;
    surch_api::state::set_idmap_disk_override(Some(false));
    round_trip("roundtrip", false).await;
    surch_api::state::set_idmap_disk_override(None);
}

/// Memory lot M4: the same gate with the id maps read from their persisted
/// file. The override is process-wide, so other tests of this binary that
/// reopen meanwhile read from disk too, which must not change a response.
#[tokio::test]
async fn reopen_with_id_maps_on_disk_serves_byte_identical_responses() {
    let _mode = ID_MAP_MODE.lock().await;
    surch_api::state::set_idmap_disk_override(Some(true));
    round_trip("roundtrip-idmap-disk", true).await;
    surch_api::state::set_idmap_disk_override(None);
}

async fn round_trip(tag: &str, id_maps_on_disk: bool) {
    let dir = TestDir::new(tag);
    let calls = battery();

    let (router, app) = open(dir.path());
    load(&router, &app).await;
    let before = record(&router, &calls).await;
    let failed: Vec<String> = calls
        .iter()
        .zip(&before)
        // A sort on the text field `NOM` (replay `sort_nom_desc`) is the
        // ES 8.6.1 400 (fielddata disabled); it is still compared below.
        .filter(|(request, (status, body))| {
            *status != 200
                && !(*status == 400
                    && request.body.contains("\"sort\":[{\"NOM\":")
                    && String::from_utf8_lossy(body).contains("Fielddata is disabled on [NOM]"))
        })
        .map(|(request, (status, body))| {
            format!(
                "{status} {} {} -> {}",
                request.path,
                request.body,
                String::from_utf8_lossy(body)
            )
        })
        .collect();
    assert!(failed.is_empty(), "unexpected failures: {failed:#?}");
    let segments = app.index_segment_count("deces");
    drop(router);
    drop(app);

    let (router, app) = open(dir.path());
    assert_eq!(
        app.index_segment_count("deces"),
        segments,
        "segment layout survives"
    );
    assert_eq!(
        app.index_id_maps_on_disk("deces"),
        id_maps_on_disk,
        "deces reopened in the expected mode"
    );
    let after = record(&router, &calls).await;
    assert_same("first reopen", &calls, &before, &after);
    // Proof that nothing was re-analysed: no term dictionary was built by
    // the reopen nor by the 50+ requests served from it.
    assert_eq!(app.index_terms_build_count("deces"), 0);
    assert_eq!(app.index_terms_build_count("places"), 0);

    // Writes after a reopen follow the post-refresh rebuild path, and the
    // next refresh commits a new generation that also reopens identically.
    let mut late = places_ndjson(75..90, "late");
    late.push_str("{\"delete\":{\"_index\":\"places\",\"_id\":\"p70\"}}\n");
    must(&router, Call::ndjson("/_bulk", late)).await;
    must(
        &router,
        Call::new(Method::POST, "/places/_refresh", Value::Null),
    )
    .await;
    let second = record(&router, &calls).await;
    assert_ne!(second, after, "the extra writes must be visible");
    if id_maps_on_disk {
        // A write materializes the maps back into the heap; the untouched
        // index keeps reading from disk.
        assert!(!app.index_id_maps_on_disk("places"));
        assert!(app.index_id_maps_on_disk("deces"));
    }
    drop(router);
    drop(app);

    let (router, _app) = open(dir.path());
    let third = record(&router, &calls).await;
    assert_same("second reopen", &calls, &second, &third);
}

#[tokio::test]
async fn unset_data_dir_keeps_in_memory_engine_identical() {
    // Same workload on the historical in-memory engine: persistence must not
    // change a single response byte.
    let dir = TestDir::new("parity");
    let calls = battery();
    let (router, app) = open(dir.path());
    load(&router, &app).await;
    let persisted = record(&router, &calls).await;
    drop(router);
    drop(app);

    let app = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    load(&router, &app).await;
    let memory = record(&router, &calls).await;
    // L2b: the two engines created their indices at different instants, so
    // `index.creation_date` (wall clock, like `took`) is the one value
    // allowed to differ between these two runs. Reopening the SAME data
    // directory (the other tests) still compares it byte for byte.
    let mask = |runs: Vec<(u16, Vec<u8>)>| -> Vec<(u16, Vec<u8>)> {
        runs.into_iter()
            .map(|(status, body)| (status, mask_creation_date(&body)))
            .collect()
    };
    assert_same(
        "in-memory vs persisted",
        &calls,
        &mask(memory),
        &mask(persisted),
    );
    assert!(app.data_dir().is_none());
}

/// Replace every `"creation_date":"<digits>"` value by `"0"`.
fn mask_creation_date(bytes: &[u8]) -> Vec<u8> {
    const KEY: &[u8] = b"\"creation_date\":\"";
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

fn index_dir(root: &Path, name: &str) -> PathBuf {
    root.join("indices").join(format!("i-{name}"))
}

fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

fn files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

#[tokio::test]
async fn crash_before_manifest_rename_reopens_previous_generation() {
    let dir = TestDir::new("crash");
    let calls = battery();
    let (router, app) = open(dir.path());
    load(&router, &app).await;
    let committed = record(&router, &calls).await;

    // Disk state of generation G for `places`, saved before G+1 is written.
    let places = index_dir(dir.path(), "places");
    let backup = dir.path().join("backup-places");
    copy_dir(&places, &backup);
    let committed_files = files(&places);

    must(
        &router,
        Call::ndjson("/_bulk", places_ndjson(100..140, "crashed")),
    )
    .await;
    must(
        &router,
        Call::new(Method::POST, "/places/_refresh", Value::Null),
    )
    .await;
    drop(router);
    drop(app);

    // Simulate a crash between "new generation files written" and "manifest
    // renamed": restore every file of G (manifest included, nothing garbage
    // collected yet) but keep the G+1 files and the longer `source.dat`, and
    // leave a half-written manifest behind.
    for name in &committed_files {
        if name != "source.dat" {
            std::fs::copy(backup.join(name), places.join(name)).unwrap();
        }
    }
    std::fs::remove_dir_all(&backup).unwrap();
    std::fs::write(places.join("MANIFEST.tmp.4242.1.0"), b"half written").unwrap();
    // An index directory whose first manifest never landed.
    let ghost = index_dir(dir.path(), "ghost");
    std::fs::create_dir_all(&ghost).unwrap();
    std::fs::write(ghost.join("seg-00000001.seg"), b"orphan").unwrap();
    // A spill tempfile of the dead process.
    std::fs::write(
        dir.path().join("tmp").join("surch-postings-1-2-3.dat"),
        b"x",
    )
    .unwrap();

    let (router, app) = open(dir.path());
    let reopened = record(&router, &calls).await;
    assert_same("crash recovery", &calls, &committed, &reopened);
    assert!(!ghost.exists(), "uncommitted index directory is removed");
    assert!(!app.index_names().contains(&"ghost".to_owned()));
    assert_eq!(
        files(&places),
        committed_files,
        "orphans of G+1 are collected"
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("tmp")).unwrap().count(),
        0,
        "spill leftovers are swept"
    );
}

#[tokio::test]
async fn corrupt_truncated_or_foreign_version_files_fail_closed() {
    let dir = TestDir::new("failclosed");
    let (router, app) = open(dir.path());
    load(&router, &app).await;
    drop(router);
    drop(app);
    let deces = index_dir(dir.path(), "deces");
    let pick = |suffix: &str| -> PathBuf {
        let name = files(&deces)
            .into_iter()
            .find(|name| name.ends_with(suffix))
            .unwrap_or_else(|| panic!("no *{suffix} file"));
        deces.join(name)
    };

    let expect_error = |what: &str, needle: &str| {
        let error = AppState::open_with_data_dir(dir.path())
            .err()
            .unwrap_or_else(|| panic!("{what}: open must fail closed"))
            .to_string();
        assert!(error.contains(needle), "{what}: unexpected error {error}");
    };

    // Truncated postings segment.
    let pst = pick(".pst");
    let original = std::fs::read(&pst).unwrap();
    std::fs::write(&pst, &original[..original.len() / 2]).unwrap();
    expect_error("truncated .pst", "truncated or resized");
    std::fs::write(&pst, &original).unwrap();

    // Bit flip inside committed `_source` bytes.
    let source = deces.join("source.dat");
    let original = std::fs::read(&source).unwrap();
    let mut flipped = original.clone();
    flipped[original.len() / 3] ^= 0x20;
    std::fs::write(&source, &flipped).unwrap();
    expect_error("flipped source.dat", "checksum mismatch");
    std::fs::write(&source, &original).unwrap();

    // Truncated segment metadata.
    let seg = pick(".seg");
    let original = std::fs::read(&seg).unwrap();
    std::fs::write(&seg, &original[..original.len() - 5]).unwrap();
    expect_error("truncated .seg", "truncated or resized");
    std::fs::write(&seg, &original).unwrap();

    // Manifest written by a future format version.
    let manifest = deces.join("MANIFEST");
    let original = std::fs::read(&manifest).unwrap();
    let mut future = original.clone();
    future[8..12].copy_from_slice(&2u32.to_le_bytes());
    std::fs::write(&manifest, &future).unwrap();
    expect_error("manifest v2", "format version 2");
    std::fs::write(&manifest, &original).unwrap();

    // Segment file from another format version.
    let original = std::fs::read(&seg).unwrap();
    let mut future = original.clone();
    future[8..12].copy_from_slice(&9u32.to_le_bytes());
    std::fs::write(&seg, &future).unwrap();
    expect_error("segment v9", "format version 9");
    std::fs::write(&seg, &original).unwrap();

    // Untouched again: opens.
    let (_router, app) = open(dir.path());
    assert_eq!(app.count("deces"), 1000);
}

#[tokio::test]
async fn data_dir_is_exclusive_and_deletes_are_durable() {
    let dir = TestDir::new("lock");
    let (router, app) = open(dir.path());
    load(&router, &app).await;
    assert!(
        AppState::open_with_data_dir(dir.path()).is_err(),
        "a second process state on the same directory is refused"
    );
    must(&router, Call::new(Method::DELETE, "/places", Value::Null)).await;
    assert!(!index_dir(dir.path(), "places").exists());
    drop(router);
    drop(app);

    let (router, app) = open(dir.path());
    assert_eq!(app.index_names(), vec!["deces".to_owned()]);
    let aliases = must(&router, Call::new(Method::GET, "/_alias", Value::Null)).await;
    let aliases: Value = serde_json::from_slice(&aliases).unwrap();
    assert!(aliases.get("places").is_none(), "{aliases}");
    assert!(
        aliases["deces"]["aliases"].get("everything").is_some(),
        "{aliases}"
    );
}

#[tokio::test]
async fn mapping_change_and_out_of_refresh_commits_stay_consistent() {
    let dir = TestDir::new("mapping");
    let (router, app) = open(dir.path());
    must(
        &router,
        Call::new(
            Method::PUT,
            "/places",
            json!({"mappings": {"properties": {"name": {"type": "text"}, "kind": {"type": "keyword"}}}}),
        ),
    )
    .await;
    // Documents NOT refreshed, then a mapping change: it seals and commits
    // postings, id maps and `_source` together.
    must(&router, Call::ndjson("/_bulk", places_ndjson(0..30, "m"))).await;
    must(
        &router,
        Call::new(
            Method::PUT,
            "/places/_mapping",
            json!({"properties": {"note": {"type": "keyword"}}}),
        ),
    )
    .await;
    // More un-refreshed documents, then an explicit re-create through the
    // state API: the commit must seal them too, never persist postings that
    // reference doc ids the id maps do not know.
    must(&router, Call::ndjson("/_bulk", places_ndjson(30..45, "n"))).await;
    app.create_index("places", None, json!({}), Default::default());
    let calls = vec![
        Call::new(Method::GET, "/places/_mapping", Value::Null),
        Call::new(
            Method::POST,
            "/places/_search",
            json!({"query": {"match": {"name": "place"}}, "size": 50}),
        ),
        Call::new(
            Method::POST,
            "/places/_search",
            json!({"query": {"range": {"rating": {"gte": 2}}}, "sort": [{"rating": "asc"}], "size": 50}),
        ),
        Call::new(Method::POST, "/places/_count", Value::Null),
    ];
    let before = record(&router, &calls).await;
    assert!(before.iter().all(|(status, _)| *status == 200));
    assert!(String::from_utf8_lossy(&before[0].1).contains("\"note\""));
    assert!(String::from_utf8_lossy(&before[3].1).contains("\"count\":45"));
    drop(router);
    drop(app);

    let (router, _app) = open(dir.path());
    let after = record(&router, &calls).await;
    assert_same("mapping change", &calls, &before, &after);
}

/// matchID restore Job: `PUT <marker>/_doc/deces` with no `_refresh`. With
/// no translog, the idle auto-commit is what makes that acknowledged write
/// survive a restart (the main binary runs it every
/// `SURCH_AUTO_COMMIT_INTERVAL_MS`; the tick is driven by hand here).
#[tokio::test]
async fn idle_auto_commit_makes_an_unrefreshed_marker_write_durable() {
    let dir = TestDir::new("idle-commit");
    let marker =
        r#"{"snapshot_name":"esdata_53836a67_c62c0ccb","updated_at":"2026-11-16T10:00:00Z"}"#;
    {
        let (router, app) = open(dir.path());
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::PUT)
                    .uri("/.matchid-restore-state/_doc/deces")
                    .header("content-type", "application/json")
                    .body(Body::from(marker))
                    .expect("request builds"),
            )
            .await
            .expect("router responds");
        assert!(response.status().is_success());

        let mut previous = std::collections::BTreeMap::new();
        // First tick only records the write fingerprint; nothing is idle yet.
        assert!(app
            .auto_commit_idle_small_indices(&mut previous, 100_000)
            .is_empty());
        // Second tick: no write in between, the small index is committed.
        assert_eq!(
            app.auto_commit_idle_small_indices(&mut previous, 100_000),
            vec![".matchid-restore-state".to_owned()]
        );
        // Nothing left to commit afterwards.
        assert!(app
            .auto_commit_idle_small_indices(&mut previous, 100_000)
            .is_empty());
    }

    let (router, _app) = open(dir.path());
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/.matchid-restore-state/_doc/deces")
                .body(Body::empty())
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    assert_eq!(response.status(), 200, "marker lost across restart");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body");
    let doc: Value = serde_json::from_slice(&body).expect("json");
    assert_eq!(doc["_source"]["snapshot_name"], "esdata_53836a67_c62c0ccb");
}

/// A busy or large index is never auto-committed: committing would make the
/// next write rebuild the whole index.
#[tokio::test]
async fn idle_auto_commit_skips_busy_and_large_indices() {
    let dir = TestDir::new("idle-commit-skip");
    let (router, app) = open(dir.path());
    let put = |id: u32| {
        Request::builder()
            .method(Method::PUT)
            .uri(format!("/big/_doc/{id}"))
            .header("content-type", "application/json")
            .body(Body::from(format!(r#"{{"n":{id}}}"#)))
            .expect("request builds")
    };
    for id in 0..3 {
        assert!(router
            .clone()
            .oneshot(put(id))
            .await
            .unwrap()
            .status()
            .is_success());
    }
    let mut previous = std::collections::BTreeMap::new();
    // Over the size bound (2 docs): never committed, however idle.
    for _ in 0..3 {
        assert!(app
            .auto_commit_idle_small_indices(&mut previous, 2)
            .is_empty());
    }
    // Under the bound but written between every tick: never idle.
    for id in 3..6 {
        assert!(app
            .auto_commit_idle_small_indices(&mut previous, 100)
            .is_empty());
        assert!(router
            .clone()
            .oneshot(put(id))
            .await
            .unwrap()
            .status()
            .is_success());
    }
}

#[tokio::test]
async fn marker_publication_crash_and_alias_io_error_keep_last_commit() {
    let root = TestDir::new("marker");
    let marker = ".matchid-restore-state";
    let dir = index_dir(root.path(), marker);
    let aliases = root.path().join("ALIASES");
    let swap = Call::new(
        Method::POST,
        "/_aliases",
        json!({"actions":[
            {"remove":{"index":"old","alias":"deces"}},
            {"add":{"index":"new","alias":"deces"}}
        ]}),
    );
    {
        let (router, app) = open(root.path());
        for index in ["old", "new"] {
            app.index_document(index, "1", json!({"name":index}));
            app.refresh_index(index).unwrap();
        }
        assert!(app.add_alias("old", "deces"));
        app.index_document(marker, "deces", json!({"snapshot_name":"old"}));
        app.refresh_index(marker).unwrap();
        let saved = root.path().join("saved");
        copy_dir(&dir, &saved);
        app.index_document(marker, "deces", json!({"snapshot_name":"new"}));
        app.refresh_index(marker).unwrap();
        // Reconstruct both possible directory states around rename. Even
        // a complete, synced transient manifest cannot commit a generation.
        std::fs::copy(dir.join("MANIFEST"), dir.join("MANIFEST.tmp.99.1.0")).unwrap();
        for name in files(&saved) {
            if name != "source.dat" {
                std::fs::copy(saved.join(&name), dir.join(name)).unwrap();
            }
        }
        std::fs::copy(&aliases, root.path().join("ALIASES.tmp.99.1.1")).unwrap();
        drop(router);
    }
    {
        let (router, _) = open(root.path());
        assert!(!dir.join("MANIFEST.tmp.99.1.0").exists());
        assert!(!root.path().join("ALIASES.tmp.99.1.1").exists());
        let marker_read = Call::new(
            Method::GET,
            "/.matchid-restore-state/_doc/deces",
            Value::Null,
        );
        let doc: Value = serde_json::from_slice(&must(&router, marker_read).await).unwrap();
        assert_eq!(doc["_source"]["snapshot_name"], "old");
        let saved = root.path().join("previous-aliases");
        std::fs::rename(&aliases, &saved).unwrap();
        std::fs::create_dir(&aliases).unwrap();
        let (status, _) = call(&router, &swap).await;
        std::fs::remove_dir(&aliases).unwrap();
        std::fs::rename(saved, &aliases).unwrap();
        assert_eq!(status, 500, "failed alias publication was acknowledged");
        let read = Call::new(Method::GET, "/_alias/deces", Value::Null);
        let current: Value = serde_json::from_slice(&must(&router, read).await).unwrap();
        assert!(current.get("old").is_some() && current.get("new").is_none());
        must(&router, swap).await;
    }
    let (router, _) = open(root.path());
    let read = Call::new(Method::GET, "/_alias/deces", Value::Null);
    let current: Value = serde_json::from_slice(&must(&router, read).await).unwrap();
    assert!(current.get("new").is_some() && current.get("old").is_none());
}

#[test]
fn future_meta_refuses_downgrade_before_collecting_unknown_files() {
    let root = TestDir::new("downgrade");
    {
        let (_, app) = open(root.path());
        // Write the newest supported META layout before forging a future version.
        let mapping = IndexMapping::from_properties_value(&json!({
            "name": {"type": "text", "index_options": "freqs"}
        }))
        .unwrap();
        app.create_index("deces", Some(mapping), json!({}), Default::default());
        app.index_document("deces", "1", json!({"name":"old"}));
        app.refresh_index("deces").unwrap();
    }
    let dir = index_dir(root.path(), "deces");
    let meta = dir.join(
        files(&dir)
            .into_iter()
            .find(|f| f.ends_with(".meta"))
            .unwrap(),
    );
    let original = std::fs::read(&meta).unwrap();
    let current = u32::from_le_bytes(original[8..12].try_into().unwrap());
    let sidecar = dir.join("future-format.data");
    std::fs::write(&sidecar, b"unknown to this binary").unwrap();
    for version in [current + 1, u32::MAX] {
        let mut future = original.clone();
        future[8..12].copy_from_slice(&version.to_le_bytes());
        std::fs::write(&meta, &future).unwrap();
        let error = AppState::open_with_data_dir(root.path())
            .err()
            .expect("must reject a future META")
            .to_string();
        assert!(
            error.contains(".meta")
                && error.contains(&format!("format version {version}"))
                && error.contains(&format!("version {current}")),
            "{error}"
        );
        assert_eq!(std::fs::read(&meta).unwrap(), future);
        assert!(
            sidecar.exists(),
            "unsupported generation was garbage collected"
        );
    }
    std::fs::write(meta, original).unwrap();
    let (_, app) = open(root.path());
    assert_eq!(app.document_count("deces"), 1);
}

#[tokio::test]
async fn single_alias_write_failures_leave_memory_and_disk_unchanged() {
    let root = TestDir::new("single-alias");
    let (router, app) = open(root.path());
    app.create_index("old", None, json!({}), Default::default());
    assert!(app.add_alias("old", "live"));
    let aliases = root.path().join("ALIASES");
    let saved = root.path().join("saved");
    std::fs::rename(&aliases, &saved).unwrap();
    std::fs::create_dir(&aliases).unwrap();
    for request in [
        Call::new(Method::PUT, "/old/_alias/new", Value::Null),
        Call::new(Method::DELETE, "/old/_alias/live", Value::Null),
        Call::new(Method::PUT, "/created", json!({"aliases":{"new":{}}})),
    ] {
        let (status, body) = call(&router, &request).await;
        assert_eq!(status, 500, "{}", String::from_utf8_lossy(&body));
        let error: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(error["status"], 500);
        assert!(error["error"]["type"].is_string());
        assert_eq!(app.aliases_for_index("old"), ["live"]);
        assert!(!app.index_or_alias_exists("new"));
        assert!(!app.index_exists("created"));
    }
    std::fs::remove_dir(&aliases).unwrap();
    std::fs::rename(saved, &aliases).unwrap();
    drop((router, app));
    let (_, app) = open(root.path());
    assert_eq!(app.aliases_for_index("old"), ["live"]);
    assert!(!app.index_exists("created"));
}

#[test]
fn recovery_preserves_unknown_generation_names_and_directories() {
    let root = TestDir::new("owned");
    {
        let (_, app) = open(root.path());
        app.create_index("items", None, json!({}), Default::default());
    }
    let dir = index_dir(root.path(), "items");
    let unknown = [
        "notes.tmp.1.2.3",
        "seg-00000042.future",
        "meta-invalid.meta",
        "other.pst",
    ];
    for name in unknown {
        std::fs::write(dir.join(name), "sidecar").unwrap();
    }
    std::fs::create_dir(dir.join("seg-00000345.seg")).unwrap();
    std::fs::write(dir.join("seg-00000042.pst"), "orphan").unwrap();
    let (_, app) = open(root.path());
    assert!(app.index_exists("items"));
    assert!(dir.join("seg-00000345.seg").is_dir());
    for name in unknown {
        assert_eq!(std::fs::read(dir.join(name)).unwrap(), b"sidecar");
    }
    assert!(!dir.join("seg-00000042.pst").exists());
}

#[test]
fn graveyard_rename_fits_even_when_the_index_name_fills_the_component() {
    let root = TestDir::new("graveyard");
    let name = "a".repeat(250);
    {
        let (_, app) = open(root.path());
        app.create_index(&name, None, json!({}), Default::default());
        app.apply_alias_actions(&[surch_api::state::AliasActionOp::RemoveIndex {
            index: name.clone(),
        }])
        .unwrap();
    }
    let (_, app) = open(root.path());
    assert!(!app.index_exists(&name));
    assert!(!root.path().join("PENDING").exists());
}

// Exercise real signal delivery with auto-commit disabled and no _refresh.
#[cfg(target_os = "linux")]
async fn sigterm_after_restore(
    dir: &TestDir,
    fail_journal: bool,
) -> (std::process::ExitStatus, String) {
    use std::{process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, BufReader};

    let mut server = tokio::process::Command::new(env!("CARGO_BIN_EXE_surch-api"))
        .env("SURCH_DATA_DIR", dir.path())
        .env("SURCH_AUTO_COMMIT_INTERVAL_MS", "0")
        .env("SURCH_HOST", "127.0.0.1")
        .env("SURCH_PORT", "0")
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(server.stderr.take().unwrap()).lines();
    let url = tokio::time::timeout(Duration::from_secs(15), async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if let Some(url) = line.strip_prefix("surch-api listening on ") {
                return url.to_owned();
            }
        }
        panic!("server exited during startup");
    })
    .await
    .expect("server started");

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap();
    let archive = surch_api::snapshot::build_index_tarball_for_es_snapshot(
        "source",
        &surch_api::state::IndexMetadata {
            aliases: [("live".into(), json!({}))].into(),
            mapping: json!({}),
            settings: json!({}),
        },
        &[],
    )
    .unwrap();
    let restore = |target: &str| {
        client
            .post(format!("{url}/_surch/snapshot/import?index={target}"))
            .body(archive.clone())
            .send()
    };
    assert_eq!(restore("beta").await.unwrap().status(), 200);
    let pending = dir.path().join("PENDING");
    assert!(!pending.exists());
    for index in ["alpha", "beta"] {
        let response = client
            .put(format!("{url}/{index}/_doc/1?refresh=false"))
            .json(&json!({"marker": index}))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 201);
    }
    if fail_journal {
        // Block the next intent rename. Removing the obstruction must
        // not lift the catalog's recovery fence before restart.
        std::fs::create_dir(&pending).unwrap();
        let failed = restore("gamma").await.unwrap();
        assert_eq!(failed.status(), 400);
        assert!(failed.text().await.unwrap().contains("PENDING"));
        std::fs::remove_dir(&pending).unwrap();
    }
    assert!(std::process::Command::new("kill")
        .arg("-TERM")
        .arg(server.id().unwrap().to_string())
        .status()
        .unwrap()
        .success());
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut stderr = String::new();
        while let Some(line) = lines.next_line().await.unwrap() {
            stderr.push_str(&line);
            stderr.push('\n');
        }
        (server.wait().await.unwrap(), stderr)
    })
    .await
    .expect("server drained")
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sigterm_commits_pending_writes_to_every_index() {
    let dir = TestDir::new("sigterm");
    let (status, stderr) = sigterm_after_restore(&dir, false).await;
    assert!(status.success(), "{status}: {stderr}");
    let reopened = AppState::open_with_data_dir(dir.path()).unwrap();
    assert_eq!(reopened.indices_for_alias("live"), ["beta"]);
    for index in ["alpha", "beta"] {
        assert_eq!(
            reopened.get_document(index, "1"),
            Some(json!({"marker": index}))
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn sigterm_reports_every_commit_blocked_by_restore_journal_failure() {
    let dir = TestDir::new("sigterm-fenced");
    let (status, stderr) = sigterm_after_restore(&dir, true).await;
    assert_eq!(status.code(), Some(1), "{stderr}");
    for index in ["alpha", "beta"] {
        let failure = format!("shutdown commit failed for {index}: index persistence failed");
        assert!(stderr.contains(&failure), "{stderr}");
    }
    let reopened = AppState::open_with_data_dir(dir.path()).unwrap();
    assert_eq!(reopened.indices_for_alias("live"), ["beta"]);
    assert!(!reopened.index_exists("gamma"));
    assert_eq!(reopened.get_document("beta", "1"), None);
}
