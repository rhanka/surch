//! Lot B end-to-end tests for tombstone overwrites and deletes.
//!
//! Covers:
//! - version/seq_no ladder (create -> update -> update -> delete -> recreate)
//! - intra-batch `[alpha, beta, delete, gamma]` (no rebuild, exact outcomes)
//! - overwrite/delete across active, sealed-RAM, sealed-disk (`*_DISK=1` +
//!   tiny flush/densify overrides + reopen), builder-resident, and merged docs
//! - scroll isolation (pin -> overwrite 50% / delete 25% -> drain == original)
//! - restart round-trip with pending and folded tombstones
//! - logical v1 and physical v2 snapshot round-trips with tombstones
//! - field JSON kind change across overwrite (terms aggregation stays exact)
//! - deterministic state-machine property test ("no double visibility") vs a
//!   `BTreeMap` oracle across index/create/delete/update/retry/refresh/flush/merge

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::{
    app_router_with_state,
    snapshot::{build_index_tarball_for_es_snapshot, restore_index_tarball_for_es_snapshot},
    state::{set_idmap_disk_override, set_prefix_disk_override, AppState},
    AppRouterState,
};
use surch_index::mapping::{FieldMapping, FieldPrefixes, FieldType, IndexMapping};
use tower::ServiceExt;

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir =
            std::env::temp_dir().join(format!("surch-lotb-{tag}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn sub(&self, name: &str) -> PathBuf {
        let p = self.0.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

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

fn prefix_mapping() -> IndexMapping {
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping(
        "name",
        FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(FieldPrefixes {
            min_chars: 2,
            max_chars: 8,
        })),
    );
    mapping.set_field_mapping("tag", FieldMapping::new(FieldType::Keyword, None));
    mapping.set_field_mapping("val", FieldMapping::new(FieldType::Long, None));
    mapping
}

fn hit_ids(resp: &Value) -> Vec<String> {
    resp["hits"]["hits"]
        .as_array()
        .unwrap_or(&Vec::new())
        .iter()
        .map(|h| h["_id"].as_str().unwrap().to_owned())
        .collect()
}

fn sorted_hit_ids(resp: &Value) -> Vec<String> {
    let mut ids = hit_ids(resp);
    ids.sort();
    ids
}

#[tokio::test]
async fn version_seq_ladder_and_intrabatch_alpha_beta_delete_gamma() {
    let app = AppState::default();
    let router = router_for(app.clone());
    app.create_index("t", Some(prefix_mapping()), json!({}), BTreeMap::new());
    AppState::reset_bulk_perf_counters();

    // Create -> update -> update -> delete -> recreate (within retention window).
    let (s, v) = send(
        &router,
        Method::PUT,
        "/t/_doc/ladder",
        json!({"name": "v1word"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["_version"], 1);
    let seq0 = v["_seq_no"].as_u64().unwrap();

    let (s, v) = send(
        &router,
        Method::PUT,
        "/t/_doc/ladder",
        json!({"name": "v2word"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["_version"], 2);
    assert_eq!(v["_seq_no"], seq0 + 1);

    let (s, v) = send(
        &router,
        Method::PUT,
        "/t/_doc/ladder",
        json!({"name": "v3word"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["_version"], 3);
    assert_eq!(v["_seq_no"], seq0 + 2);

    let (s, v) = send(&router, Method::DELETE, "/t/_doc/ladder", String::new()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["result"], "deleted");
    assert_eq!(v["_version"], 4);
    assert_eq!(v["_seq_no"], seq0 + 3);

    let (s, v) = send(
        &router,
        Method::PUT,
        "/t/_doc/ladder",
        json!({"name": "v5word"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["_version"], 5);
    assert_eq!(v["_seq_no"], seq0 + 4);

    // Intra-batch [alpha, beta, delete, gamma] on fresh id "ib".
    let bulk_body = [
        r#"{"index":{"_index":"t","_id":"ib"}}"#,
        r#"{"name":"alphaword","tag":"alpha"}"#,
        r#"{"index":{"_index":"t","_id":"ib"}}"#,
        r#"{"name":"betaword","tag":"beta"}"#,
        r#"{"delete":{"_index":"t","_id":"ib"}}"#,
        r#"{"index":{"_index":"t","_id":"ib"}}"#,
        r#"{"name":"gammaword","tag":"gamma"}"#,
    ]
    .join("\n")
        + "\n";
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_body).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], false);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    assert_eq!(items[0]["index"]["result"], "created");
    assert_eq!(items[0]["index"]["_version"], 1);
    assert_eq!(items[1]["index"]["result"], "updated");
    assert_eq!(items[1]["index"]["_version"], 2);
    assert_eq!(items[2]["delete"]["result"], "deleted");
    assert_eq!(items[2]["delete"]["_version"], 3);
    assert_eq!(items[3]["index"]["result"], "created");
    assert_eq!(items[3]["index"]["_version"], 4);
    let seqs: Vec<u64> = [
        items[0]["index"]["_seq_no"].as_u64().unwrap(),
        items[1]["index"]["_seq_no"].as_u64().unwrap(),
        items[2]["delete"]["_seq_no"].as_u64().unwrap(),
        items[3]["index"]["_seq_no"].as_u64().unwrap(),
    ]
    .to_vec();
    assert!(
        seqs.windows(2).all(|w| w[0] < w[1]),
        "seq_nos must be strictly increasing: {seqs:?}"
    );

    assert_eq!(app.count("t"), 2);
    for old_word in ["v1word", "v2word", "v3word", "alphaword", "betaword"] {
        let (_, r) = send(
            &router,
            Method::POST,
            "/t/_search",
            json!({"query": {"match": {"name": old_word}}, "track_total_hits": true}).to_string(),
        )
        .await;
        assert_eq!(
            r["hits"]["total"]["value"], 0,
            "stale word {old_word} returned hits"
        );
        assert!(
            hit_ids(&r).is_empty(),
            "stale word {old_word} returned hits"
        );
    }
    for (live_word, expected_id) in [("v5word", "ladder"), ("gammaword", "ib")] {
        let (_, r) = send(
            &router,
            Method::POST,
            "/t/_search",
            json!({"query": {"match": {"name": live_word}}, "track_total_hits": true}).to_string(),
        )
        .await;
        assert_eq!(r["hits"]["total"]["value"], 1);
        assert_eq!(hit_ids(&r), vec![expected_id]);
    }
    assert_eq!(
        AppState::bulk_perf_counters().rebuild_index_calls,
        0,
        "CRUD overwrites/deletes must never trigger rebuild_index"
    );
}

#[tokio::test]
async fn overwrite_delete_across_active_sealed_disk_merged_and_reopen() {
    let dir = TestDir::new("disk-reopen");
    // Enable all three disk-backed modes (postings, prefix, idmap) via test overrides.
    set_prefix_disk_override(Some(true));
    set_idmap_disk_override(Some(true));

    let index_name = "diskidx";
    {
        let app = AppState::open_with_data_dir(&dir.0).unwrap();
        let router = router_for(app.clone());
        app.create_index(
            index_name,
            Some(prefix_mapping()),
            json!({}),
            BTreeMap::new(),
        );
        app.set_postings_disk_enabled(index_name, true);
        app.set_flush_budget_bytes_override(index_name, Some(1));
        app.set_densify_budget_docs_override(index_name, Some(4));
        app.set_merge_fanin_override(index_name, 0);
        AppState::reset_bulk_perf_counters();

        // Phase 1: insert 20 docs across tiny sealed disk segments.
        for batch in 0..4 {
            let mut body = String::new();
            for i in 0..5 {
                let id = batch * 5 + i;
                body.push_str(&format!(
                    "{{\"index\":{{\"_index\":\"{index_name}\",\"_id\":\"d{id}\"}}}}\n\
                     {{\"name\":\"orig{id} tokenold{id}\",\"tag\":\"old\",\"val\":{id}}}\n"
                ));
            }
            let (s, resp) = send(&router, Method::POST, "/_bulk", body).await;
            assert_eq!(s, StatusCode::OK);
            assert_eq!(resp["errors"], false);
        }
        send(
            &router,
            Method::POST,
            &format!("/{index_name}/_refresh"),
            String::new(),
        )
        .await;

        // Phase 2: overwrite 0..6 (sealed-disk), delete 6..10 (sealed-disk),
        // insert builder-resident 20..24, and overwrite one builder-resident doc.
        let mut mixed = String::new();
        for id in 0..6 {
            mixed.push_str(&format!(
                "{{\"index\":{{\"_index\":\"{index_name}\",\"_id\":\"d{id}\"}}}}\n\
                 {{\"name\":\"new{id} tokennew{id}\",\"tag\":\"new\",\"val\":{}}}\n",
                id + 100
            ));
        }
        for id in 6..10 {
            mixed.push_str(&format!(
                "{{\"delete\":{{\"_index\":\"{index_name}\",\"_id\":\"d{id}\"}}}}\n"
            ));
        }
        for id in 20..24 {
            mixed.push_str(&format!(
                "{{\"index\":{{\"_index\":\"{index_name}\",\"_id\":\"d{id}\"}}}}\n\
                 {{\"name\":\"fresh{id}\",\"tag\":\"fresh\",\"val\":{id}}}\n"
            ));
        }
        let (s, resp) = send(&router, Method::POST, "/_bulk", mixed).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(resp["errors"], false);
        assert_eq!(app.count(index_name), 20);

        // Refresh (persist fold runs here, disarming SegmentPersistCache).
        send(
            &router,
            Method::POST,
            &format!("/{index_name}/_refresh"),
            String::new(),
        )
        .await;

        // Phase 3: delete one more doc WITHOUT merging so the persisted segment
        // carries a folded tombstone with stale dictionary postings & prefix sets.
        let (s, _) = send(
            &router,
            Method::DELETE,
            &format!("/{index_name}/_doc/d12"),
            String::new(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        send(
            &router,
            Method::POST,
            &format!("/{index_name}/_refresh"),
            String::new(),
        )
        .await;
        assert_eq!(app.count(index_name), 19);

        // Verify live search BEFORE reopen: term, prefix, fuzzy.
        for dead in ["tokenold0", "tokenold6", "orig12"] {
            let (_, r) = send(
                &router,
                Method::POST,
                &format!("/{index_name}/_search"),
                json!({"query": {"match": {"name": dead}}, "track_total_hits": true}).to_string(),
            )
            .await;
            assert_eq!(
                r["hits"]["total"]["value"], 0,
                "pre-reopen dead term {dead}"
            );
        }
        let (_, r) = send(
            &router,
            Method::POST,
            &format!("/{index_name}/_search"),
            json!({"query": {"prefix": {"name": "tokenold"}}, "track_total_hits": true})
                .to_string(),
        )
        .await;
        let ids = sorted_hit_ids(&r);
        for dead_id in [
            "d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8", "d9", "d12",
        ] {
            assert!(
                !ids.contains(&dead_id.to_owned()),
                "prefix leaked {dead_id}"
            );
        }
        assert_eq!(AppState::bulk_perf_counters().rebuild_index_calls, 0);
    }

    // Reopen from disk with all *_DISK=1 overrides active.
    {
        let app = AppState::open_with_data_dir(&dir.0).unwrap();
        let router = router_for(app.clone());
        assert_eq!(app.count(index_name), 19);
        for dead_id in ["d6", "d7", "d8", "d9", "d12"] {
            let (s, _) = send(
                &router,
                Method::GET,
                &format!("/{index_name}/_doc/{dead_id}"),
                String::new(),
            )
            .await;
            assert_eq!(s, StatusCode::NOT_FOUND, "reopen resurrected {dead_id}");
        }
        for id in 0..6 {
            let (s, doc) = send(
                &router,
                Method::GET,
                &format!("/{index_name}/_doc/d{id}"),
                String::new(),
            )
            .await;
            assert_eq!(s, StatusCode::OK);
            assert_eq!(doc["_source"]["tag"], "new");
            let (_, r) = send(
                &router,
                Method::POST,
                &format!("/{index_name}/_search"),
                json!({"query": {"match": {"name": format!("tokenold{id}")}}, "track_total_hits": true}).to_string(),
            )
            .await;
            assert_eq!(
                r["hits"]["total"]["value"], 0,
                "reopen resurrected old term for d{id}"
            );
            let (_, r) = send(
                &router,
                Method::POST,
                &format!("/{index_name}/_search"),
                json!({"query": {"match": {"name": format!("tokennew{id}")}}, "track_total_hits": true}).to_string(),
            )
            .await;
            assert_eq!(hit_ids(&r), vec![format!("d{id}")]);
        }
        let (_, r) = send(
            &router,
            Method::POST,
            &format!("/{index_name}/_search"),
            json!({"query": {"match": {"name": {"query": "orig12", "fuzziness": 1}}}, "track_total_hits": true}).to_string(),
        )
        .await;
        assert!(
            !hit_ids(&r).contains(&"d12".to_owned()),
            "fuzzy resurrected d12 after reopen"
        );

        // Trigger another overwrite + merge AFTER disk reopen (exercises idmap to_heap with stale CSR spans!).
        app.set_merge_fanin_override(index_name, 2);
        let (s, _) = send(
            &router,
            Method::PUT,
            &format!("/{index_name}/_doc/d15"),
            json!({"name": "afterreopen", "tag": "post", "val": 999}).to_string(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        send(
            &router,
            Method::POST,
            &format!("/{index_name}/_refresh"),
            String::new(),
        )
        .await;
        assert_eq!(app.count(index_name), 19);
        let (_, r) = send(
            &router,
            Method::POST,
            &format!("/{index_name}/_search"),
            json!({"query": {"match": {"name": "orig15"}}, "track_total_hits": true}).to_string(),
        )
        .await;
        assert_eq!(r["hits"]["total"]["value"], 0);
        let (_, r) = send(
            &router,
            Method::POST,
            &format!("/{index_name}/_search"),
            json!({"query": {"match": {"name": "afterreopen"}}, "track_total_hits": true})
                .to_string(),
        )
        .await;
        assert_eq!(hit_ids(&r), vec!["d15"]);
    }

    set_prefix_disk_override(None);
    set_idmap_disk_override(None);
}

#[tokio::test]
async fn scroll_isolation_with_overwrites_and_deletes() {
    let app = AppState::default();
    let router = router_for(app.clone());
    app.create_index("sc", Some(prefix_mapping()), json!({}), BTreeMap::new());
    let mut bulk = String::new();
    for i in 0..40 {
        bulk.push_str(&format!(
            "{{\"index\":{{\"_index\":\"sc\",\"_id\":\"s{i:02}\"}}}}\n\
             {{\"name\":\"origval{i:02} shared\",\"tag\":\"v1\",\"val\":{i}}}\n"
        ));
    }
    send(&router, Method::POST, "/_bulk", bulk).await;
    send(&router, Method::POST, "/sc/_refresh", String::new()).await;

    // Pin a scroll over the original 40 docs (page size 10).
    let (s, first) = send(
        &router,
        Method::POST,
        "/sc/_search?scroll=1m",
        json!({"query": {"match": {"name": "shared"}}, "size": 10}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let mut scroll_id = first["_scroll_id"].as_str().unwrap().to_owned();
    let mut seen: BTreeMap<String, String> = BTreeMap::new();
    for h in first["hits"]["hits"].as_array().unwrap() {
        seen.insert(
            h["_id"].as_str().unwrap().to_owned(),
            h["_source"]["tag"].as_str().unwrap().to_owned(),
        );
    }

    // Overwrite 50% (0..20) and delete 25% (20..30) while the scroll is open.
    let mut mutate = String::new();
    for i in 0..20 {
        mutate.push_str(&format!(
            "{{\"index\":{{\"_index\":\"sc\",\"_id\":\"s{i:02}\"}}}}\n\
             {{\"name\":\"updatedval{i:02} shared\",\"tag\":\"v2\",\"val\":{i}}}\n"
        ));
    }
    for i in 20..30 {
        mutate.push_str(&format!(
            "{{\"delete\":{{\"_index\":\"sc\",\"_id\":\"s{i:02}\"}}}}\n"
        ));
    }
    send(&router, Method::POST, "/_bulk", mutate).await;
    send(&router, Method::POST, "/sc/_refresh", String::new()).await;
    assert_eq!(app.count("sc"), 30);

    // Drain the scroll: must return all 40 original documents with tag "v1".
    loop {
        let (s, page) = send(
            &router,
            Method::POST,
            "/_search/scroll",
            json!({"scroll": "1m", "scroll_id": scroll_id}).to_string(),
        )
        .await;
        assert_eq!(s, StatusCode::OK);
        let hits = page["hits"]["hits"].as_array().unwrap();
        if hits.is_empty() {
            break;
        }
        scroll_id = page["_scroll_id"].as_str().unwrap().to_owned();
        for h in hits {
            let id = h["_id"].as_str().unwrap().to_owned();
            let tag = h["_source"]["tag"].as_str().unwrap().to_owned();
            assert!(
                seen.insert(id, tag).is_none(),
                "scroll returned duplicate doc"
            );
        }
    }
    assert_eq!(seen.len(), 40, "scroll must see all 40 original docs");
    assert!(
        seen.values().all(|t| t == "v1"),
        "scroll must observe original v1 documents only"
    );
}

#[tokio::test]
async fn logical_and_physical_snapshot_round_trips_preserve_tombstones() {
    let dir = TestDir::new("snapshots");
    let src_dir = dir.sub("src");
    let repo_dir = dir.sub("repo");
    let dst_dir = dir.sub("dst");

    // Source node with real data dir, overwrites, and deletes.
    let src_app = AppState::open_with_data_dir(&src_dir).unwrap();
    let src_router = router_for(src_app.clone());
    src_app.create_index("snap", Some(prefix_mapping()), json!({}), BTreeMap::new());
    src_app.set_postings_disk_enabled("snap", true);
    let mut bulk = String::new();
    for i in 0..10 {
        bulk.push_str(&format!(
            "{{\"index\":{{\"_index\":\"snap\",\"_id\":\"id{i}\"}}}}\n\
             {{\"name\":\"old{i}\",\"tag\":\"old\",\"val\":{i}}}\n"
        ));
    }
    send(&src_router, Method::POST, "/_bulk", bulk).await;
    send(&src_router, Method::POST, "/snap/_refresh", String::new()).await;

    // Overwrite 0..3 and delete 3..6.
    let mut muts = String::new();
    for i in 0..3 {
        muts.push_str(&format!(
            "{{\"index\":{{\"_index\":\"snap\",\"_id\":\"id{i}\"}}}}\n\
             {{\"name\":\"new{i}\",\"tag\":\"new\",\"val\":{}}}\n",
            i + 100
        ));
    }
    for i in 3..6 {
        muts.push_str(&format!(
            "{{\"delete\":{{\"_index\":\"snap\",\"_id\":\"id{i}\"}}}}\n"
        ));
    }
    send(&src_router, Method::POST, "/_bulk", muts).await;
    send(&src_router, Method::POST, "/snap/_refresh", String::new()).await;
    assert_eq!(src_app.count("snap"), 7);

    // 1. Logical v1 tarball round-trip.
    let metadata = src_app.index_metadata("snap").expect("index metadata");
    let docs = src_app.documents("snap");
    let tarball = build_index_tarball_for_es_snapshot("snap", &metadata, &docs).unwrap();
    let expected_meta = surch_api::snapshot_es::service::IndexSnapshotMetadata {
        index: "snap".to_owned(),
        doc_count: docs.len() as u64,
        aliases: metadata.aliases.clone(),
        format_version: 1,
        snapshot_uuid: "lotb-logical".to_owned(),
        mapping: metadata.mapping.clone(),
        settings: metadata.settings.clone(),
        segments: None,
    };
    let logical_dst = AppState::default();
    let logical_router = router_for(logical_dst.clone());
    restore_index_tarball_for_es_snapshot(
        &logical_dst,
        "snap_logical",
        &tarball,
        &expected_meta,
        |_| Ok(()),
        false,
    )
    .unwrap();
    assert_eq!(logical_dst.count("snap_logical"), 7);
    for i in 0..3 {
        let (_, doc) = send(
            &logical_router,
            Method::GET,
            &format!("/snap_logical/_doc/id{i}"),
            String::new(),
        )
        .await;
        assert_eq!(doc["_source"]["tag"], "new");
    }
    for i in 3..6 {
        let (s, _) = send(
            &logical_router,
            Method::GET,
            &format!("/snap_logical/_doc/id{i}"),
            String::new(),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "logical snapshot resurrected id{i}"
        );
    }

    // 2. Physical v2 snapshot round-trip.
    let (s, _) = send(
        &src_router,
        Method::PUT,
        "/_snapshot/local",
        json!({"type": "fs", "settings": {"location": repo_dir.to_string_lossy()}}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &src_router,
        Method::PUT,
        "/_snapshot/local/s1?wait_for_completion=true",
        json!({"indices": "snap"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);

    let dst_app = AppState::open_with_data_dir(&dst_dir).unwrap();
    let dst_router = router_for(dst_app.clone());
    let (s, _) = send(
        &dst_router,
        Method::PUT,
        "/_snapshot/local",
        json!({"type": "fs", "settings": {"location": repo_dir.to_string_lossy(), "readonly": true}}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let (s, _) = send(
        &dst_router,
        Method::POST,
        "/_snapshot/local/s1/_restore?wait_for_completion=true",
        json!({"indices": "snap", "rename_pattern": "snap", "rename_replacement": "snap_phys"})
            .to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(dst_app.count("snap_phys"), 7);
    for i in 0..3 {
        let (_, doc) = send(
            &dst_router,
            Method::GET,
            &format!("/snap_phys/_doc/id{i}"),
            String::new(),
        )
        .await;
        assert_eq!(doc["_source"]["tag"], "new");
        let (_, r) = send(
            &dst_router,
            Method::POST,
            "/snap_phys/_search",
            json!({"query": {"match": {"name": format!("old{i}")}}, "track_total_hits": true})
                .to_string(),
        )
        .await;
        assert_eq!(
            r["hits"]["total"]["value"], 0,
            "physical snapshot resurrected old{i}"
        );
    }
    for i in 3..6 {
        let (s, _) = send(
            &dst_router,
            Method::GET,
            &format!("/snap_phys/_doc/id{i}"),
            String::new(),
        )
        .await;
        assert_eq!(
            s,
            StatusCode::NOT_FOUND,
            "physical snapshot resurrected id{i}"
        );
    }
}

#[tokio::test]
async fn state_machine_no_double_visibility_matches_btreemap_oracle() {
    let app = AppState::default();
    let router = router_for(app.clone());
    app.create_index("sm", Some(prefix_mapping()), json!({}), BTreeMap::new());
    app.set_flush_budget_bytes_override("sm", Some(256));
    app.set_merge_fanin_override("sm", 2);
    AppState::reset_bulk_perf_counters();

    let mut rng: u64 = 0x107B_57A7_E000_0001;
    let mut next_rand = || {
        rng = rng.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = rng;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    };

    let key_space = 80usize;
    let mut oracle: BTreeMap<String, (String, String)> = BTreeMap::new(); // id -> (word, tag)
    let mut prev_bulk: Option<String> = None;

    for step in 0..90usize {
        let op = next_rand() % 100;
        if op < 55 {
            // Random mixed bulk batch (index, create, delete, update).
            let n = 1 + (next_rand() as usize % 12);
            let mut body = String::new();
            let mut applied = Vec::new();
            for _ in 0..n {
                let k = next_rand() as usize % key_space;
                let id = format!("k{k:02}");
                let kind = next_rand() % 10;
                if kind < 5 {
                    let word = format!("tok{}", next_rand() % 20);
                    let tag = format!("g{}", next_rand() % 5);
                    body.push_str(&format!(
                        "{{\"index\":{{\"_index\":\"sm\",\"_id\":\"{id}\"}}}}\n\
                         {{\"name\":\"{word}\",\"tag\":\"{tag}\",\"val\":{step}}}\n"
                    ));
                    oracle.insert(id.clone(), (word.clone(), tag.clone()));
                    applied.push((id, word, tag));
                } else if kind < 7 {
                    let word = format!("tok{}", next_rand() % 20);
                    let tag = format!("g{}", next_rand() % 5);
                    body.push_str(&format!(
                        "{{\"create\":{{\"_index\":\"sm\",\"_id\":\"{id}\"}}}}\n\
                         {{\"name\":\"{word}\",\"tag\":\"{tag}\",\"val\":{step}}}\n"
                    ));
                    if !oracle.contains_key(&id) {
                        oracle.insert(id.clone(), (word.clone(), tag.clone()));
                        applied.push((id, word, tag));
                    }
                } else if kind < 9 {
                    body.push_str(&format!(
                        "{{\"delete\":{{\"_index\":\"sm\",\"_id\":\"{id}\"}}}}\n"
                    ));
                    oracle.remove(&id);
                } else {
                    let tag = format!("g{}", next_rand() % 5);
                    body.push_str(&format!(
                        "{{\"update\":{{\"_index\":\"sm\",\"_id\":\"{id}\"}}}}\n\
                         {{\"doc\":{{\"tag\":\"{tag}\"}}}}\n"
                    ));
                    if let Some(entry) = oracle.get_mut(&id) {
                        entry.1 = tag.clone();
                        applied.push((id, entry.0.clone(), tag));
                    }
                }
            }
            let (s, _) = send(&router, Method::POST, "/_bulk", body.clone()).await;
            assert_eq!(s, StatusCode::OK, "step {step}");
            if !applied.is_empty() {
                prev_bulk = Some(body);
            }
        } else if op < 70 {
            // Retry previous index-only bulk batch (idempotent overwrite semantics).
            if let Some(ref prev_body) = prev_bulk {
                // Only replay index actions so oracle update stays trivial.
                let mut replay = String::new();
                let lines: Vec<&str> = prev_body.lines().collect();
                let mut i = 0;
                while i < lines.len() {
                    let action: Value = serde_json::from_str(lines[i]).unwrap();
                    if let Some(idx) = action.get("index") {
                        let id = idx["_id"].as_str().unwrap().to_owned();
                        let doc: Value = serde_json::from_str(lines[i + 1]).unwrap();
                        let word = doc["name"].as_str().unwrap().to_owned();
                        let tag = doc["tag"].as_str().unwrap().to_owned();
                        replay.push_str(lines[i]);
                        replay.push('\n');
                        replay.push_str(lines[i + 1]);
                        replay.push('\n');
                        oracle.insert(id, (word, tag));
                        i += 2;
                    } else if action.get("create").is_some() || action.get("update").is_some() {
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                if !replay.is_empty() {
                    let (s, _) = send(&router, Method::POST, "/_bulk", replay).await;
                    assert_eq!(s, StatusCode::OK, "step {step} retry");
                }
            }
        } else if op < 85 {
            send(&router, Method::POST, "/sm/_refresh", String::new()).await;
        } else {
            // Force a flush/merge cycle.
            send(&router, Method::POST, "/sm/_refresh", String::new()).await;
        }

        // Verify invariants against oracle after EVERY step.
        assert_eq!(app.count("sm"), oracle.len() as u64, "step {step} _count");

        let probe_word = format!("tok{}", step % 20);
        let expected_ids: BTreeSet<String> = oracle
            .iter()
            .filter(|(_, (w, _))| w == &probe_word)
            .map(|(id, _)| id.clone())
            .collect();
        let (_, search_resp) = send(
            &router,
            Method::POST,
            "/sm/_search",
            json!({
                "query": {"match": {"name": probe_word}},
                "size": key_space * 2,
                "track_total_hits": true
            })
            .to_string(),
        )
        .await;
        let raw_hits = hit_ids(&search_resp);
        let unique_hits: BTreeSet<String> = raw_hits.iter().cloned().collect();
        assert_eq!(
            raw_hits.len(),
            unique_hits.len(),
            "step {step} double visibility for {probe_word}: {raw_hits:?}"
        );
        assert_eq!(
            unique_hits, expected_ids,
            "step {step} match mismatch for {probe_word}"
        );
        assert_eq!(
            search_resp["hits"]["total"]["value"].as_u64().unwrap(),
            expected_ids.len() as u64,
            "step {step} total_hits mismatch"
        );

        // Verify terms agg on keyword field matches oracle.
        let mut expected_tags: BTreeMap<String, u64> = BTreeMap::new();
        for (_, tag) in oracle.values() {
            *expected_tags.entry(tag.clone()).or_insert(0) += 1;
        }
        let (_, agg_resp) = send(
            &router,
            Method::POST,
            "/sm/_search",
            json!({
                "size": 0,
                "aggs": {"tags": {"terms": {"field": "tag", "size": 20}}}
            })
            .to_string(),
        )
        .await;
        let actual_tags: BTreeMap<String, u64> = agg_resp["aggregations"]["tags"]["buckets"]
            .as_array()
            .unwrap()
            .iter()
            .map(|b| {
                (
                    b["key"].as_str().unwrap().to_owned(),
                    b["doc_count"].as_u64().unwrap(),
                )
            })
            .collect();
        assert_eq!(actual_tags, expected_tags, "step {step} terms agg mismatch");
    }

    assert_eq!(
        AppState::bulk_perf_counters().rebuild_index_calls,
        0,
        "state machine must never call rebuild_index"
    );
}

/// Lot B review P2-3: retry of a committed bulk re-resolves to the live id
/// and mints again — the retry returns `updated` with version +1, not
/// `created`.
#[tokio::test]
async fn retry_of_committed_bulk_returns_updated_with_version_plus_one() {
    let app = AppState::default();
    let router = router_for(app.clone());
    app.create_index("retry", Some(prefix_mapping()), json!({}), BTreeMap::new());
    AppState::reset_bulk_perf_counters();

    let bulk_body = "{\"index\":{\"_index\":\"retry\",\"_id\":\"r1\"}}\n\
                     {\"name\":\"first\",\"tag\":\"a\",\"val\":1}\n";

    // First commit: created, version 1.
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_body.to_owned()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], false);
    assert_eq!(body["items"][0]["index"]["result"], "created");
    assert_eq!(body["items"][0]["index"]["_version"], 1);
    let seq0 = body["items"][0]["index"]["_seq_no"].as_u64().unwrap();

    // Retry the exact same bulk: updated, version 2, seq_no +1.
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_body.to_owned()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], false);
    assert_eq!(
        body["items"][0]["index"]["result"], "updated",
        "retry of a committed bulk must return updated, not created"
    );
    assert_eq!(body["items"][0]["index"]["_version"], 2);
    assert_eq!(
        body["items"][0]["index"]["_seq_no"].as_u64().unwrap(),
        seq0 + 1
    );

    // Third retry: version 3.
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_body.to_owned()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["items"][0]["index"]["result"], "updated");
    assert_eq!(body["items"][0]["index"]["_version"], 3);

    // Exactly one live doc, no double visibility.
    assert_eq!(app.count("retry"), 1);
    let (_, r) = send(
        &router,
        Method::POST,
        "/retry/_search",
        json!({"query": {"match": {"name": "first"}}, "track_total_hits": true}).to_string(),
    )
    .await;
    assert_eq!(r["hits"]["total"]["value"], 1);
    assert_eq!(hit_ids(&r), vec!["r1"]);

    assert_eq!(AppState::bulk_perf_counters().rebuild_index_calls, 0);
}

/// Lot B review P2-3: `if_seq_no`/`if_primary_term` conflict on the mint-new
/// (overwrite) path — a stale condition fails the item with a 409 conflict
/// and changes nothing.
#[tokio::test]
async fn if_seq_no_conflict_on_mint_new_overwrite_path() {
    let app = AppState::default();
    let router = router_for(app.clone());
    app.create_index("cond", Some(prefix_mapping()), json!({}), BTreeMap::new());
    AppState::reset_bulk_perf_counters();

    // Seed doc "c1" (version 1, seq_no 0).
    let (s, v) = send(
        &router,
        Method::PUT,
        "/cond/_doc/c1",
        json!({"name": "original", "tag": "v1"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["_version"], 1);
    let seq0 = v["_seq_no"].as_u64().unwrap();

    // Overwrite with the CORRECT if_seq_no: succeeds (mint-new path).
    let bulk_ok = format!(
        "{{\"index\":{{\"_index\":\"cond\",\"_id\":\"c1\",\"if_seq_no\":{seq0},\"if_primary_term\":1}}}}\n\
         {{\"name\":\"updated\",\"tag\":\"v2\"}}\n"
    );
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_ok).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], false);
    assert_eq!(body["items"][0]["index"]["result"], "updated");
    assert_eq!(body["items"][0]["index"]["_version"], 2);
    let seq1 = body["items"][0]["index"]["_seq_no"].as_u64().unwrap();

    // Overwrite with a STALE if_seq_no (the original seq0, now superseded):
    // must conflict on the mint-new path.
    let bulk_stale = format!(
        "{{\"index\":{{\"_index\":\"cond\",\"_id\":\"c1\",\"if_seq_no\":{seq0},\"if_primary_term\":1}}}}\n\
         {{\"name\":\"stale\",\"tag\":\"v3\"}}\n"
    );
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_stale).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], true);
    assert_eq!(body["items"][0]["index"]["status"], 409);
    assert_eq!(
        body["items"][0]["index"]["error"]["type"],
        "version_conflict_engine_exception"
    );

    // The document is unchanged: still version 2 with tag v2.
    let (s, doc) = send(&router, Method::GET, "/cond/_doc/c1", String::new()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(doc["_version"], 2);
    assert_eq!(doc["_seq_no"], seq1);
    assert_eq!(doc["_source"]["tag"], "v2");
    assert_eq!(doc["_source"]["name"], "updated");

    // Delete with a stale if_seq_no also conflicts.
    let bulk_del_stale = format!(
        "{{\"delete\":{{\"_index\":\"cond\",\"_id\":\"c1\",\"if_seq_no\":{seq0},\"if_primary_term\":1}}}}\n"
    );
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_del_stale).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], true);
    assert_eq!(body["items"][0]["delete"]["status"], 409);

    // Doc still exists.
    let (s, _) = send(&router, Method::GET, "/cond/_doc/c1", String::new()).await;
    assert_eq!(s, StatusCode::OK);

    assert_eq!(AppState::bulk_perf_counters().rebuild_index_calls, 0);
}

/// Lot B review P2-3: `op_type=create` (bulk `create` action) conflict on an
/// existing id — the create must fail with a 409 version conflict and leave
/// the existing document untouched.
#[tokio::test]
async fn create_action_conflict_on_existing_id() {
    let app = AppState::default();
    let router = router_for(app.clone());
    app.create_index("create", Some(prefix_mapping()), json!({}), BTreeMap::new());
    AppState::reset_bulk_perf_counters();

    // Seed doc "k1" via index action.
    let (s, v) = send(
        &router,
        Method::PUT,
        "/create/_doc/k1",
        json!({"name": "original", "tag": "first"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["_version"], 1);

    // Bulk create on the same id: must conflict.
    let bulk = "{\"create\":{\"_index\":\"create\",\"_id\":\"k1\"}}\n\
                {\"name\":\"intruder\",\"tag\":\"second\"}\n";
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk.to_owned()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], true);
    assert_eq!(body["items"][0]["create"]["status"], 409);
    assert_eq!(
        body["items"][0]["create"]["error"]["type"],
        "version_conflict_engine_exception"
    );

    // The original document is untouched.
    let (s, doc) = send(&router, Method::GET, "/create/_doc/k1", String::new()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(doc["_version"], 1);
    assert_eq!(doc["_source"]["name"], "original");
    assert_eq!(doc["_source"]["tag"], "first");

    // Create on a fresh id succeeds.
    let bulk_fresh = "{\"create\":{\"_index\":\"create\",\"_id\":\"k2\"}}\n\
                      {\"name\":\"fresh\",\"tag\":\"new\"}\n";
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_fresh.to_owned()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], false);
    assert_eq!(body["items"][0]["create"]["result"], "created");
    assert_eq!(body["items"][0]["create"]["_version"], 1);

    // Intra-batch: index then create on the same fresh id — the create
    // conflicts because the index already created it within the batch.
    let bulk_intra = "{\"index\":{\"_index\":\"create\",\"_id\":\"k3\"}}\n\
                      {\"name\":\"first\",\"tag\":\"a\"}\n\
                      {\"create\":{\"_index\":\"create\",\"_id\":\"k3\"}}\n\
                      {\"name\":\"second\",\"tag\":\"b\"}\n";
    let (s, body) = send(&router, Method::POST, "/_bulk", bulk_intra.to_owned()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(body["errors"], true);
    assert_eq!(body["items"][0]["index"]["result"], "created");
    assert_eq!(body["items"][1]["create"]["status"], 409);

    // k3 has the first doc's content.
    let (s, doc) = send(&router, Method::GET, "/create/_doc/k3", String::new()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(doc["_source"]["name"], "first");

    assert_eq!(app.count("create"), 3); // k1, k2, k3
    assert_eq!(AppState::bulk_perf_counters().rebuild_index_calls, 0);
}

/// Lot B review P2-3: field JSON kind change across overwrite — the header
/// claims this is covered; pin it here. A field that changes JSON kind
/// (e.g. string -> number) across an overwrite must not corrupt terms
/// aggregations on other fields, and `value_kinds` monotone union is safe
/// by construction (stale kinds only force decline to `_source`).
#[tokio::test]
async fn field_json_kind_change_across_overwrite() {
    let app = AppState::default();
    let router = router_for(app.clone());
    app.create_index("kinds", Some(prefix_mapping()), json!({}), BTreeMap::new());
    AppState::reset_bulk_perf_counters();

    // Doc with "val" as a number and "tag" as a keyword.
    let (s, v) = send(
        &router,
        Method::PUT,
        "/kinds/_doc/f1",
        json!({"name": "alpha", "tag": "one", "val": 42}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    assert_eq!(v["_version"], 1);

    // Overwrite: "val" changes from number to string (JSON kind change).
    let (s, v) = send(
        &router,
        Method::PUT,
        "/kinds/_doc/f1",
        json!({"name": "beta", "tag": "two", "val": "not-a-number"}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["_version"], 2);

    // Overwrite back: "val" returns to a number.
    let (s, v) = send(
        &router,
        Method::PUT,
        "/kinds/_doc/f1",
        json!({"name": "gamma", "tag": "three", "val": 99}).to_string(),
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(v["_version"], 3);

    // Terms aggregation on "tag" stays exact across the kind changes.
    let (_, r) = send(
        &router,
        Method::POST,
        "/kinds/_search",
        json!({
            "size": 0,
            "aggs": {"tags": {"terms": {"field": "tag", "size": 10}}}
        })
        .to_string(),
    )
    .await;
    let buckets: Vec<(String, u64)> = r["aggregations"]["tags"]["buckets"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| {
            (
                b["key"].as_str().unwrap().to_owned(),
                b["doc_count"].as_u64().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        buckets,
        vec![("three".to_owned(), 1)],
        "terms agg must reflect only the live doc's current tag"
    );

    // Search on the current name finds the doc; stale names don't.
    for (word, expected) in [("alpha", 0), ("beta", 0), ("gamma", 1)] {
        let (_, r) = send(
            &router,
            Method::POST,
            "/kinds/_search",
            json!({"query": {"match": {"name": word}}, "track_total_hits": true}).to_string(),
        )
        .await;
        assert_eq!(
            r["hits"]["total"]["value"].as_u64().unwrap(),
            expected,
            "match on {word}"
        );
    }

    // GET returns the latest source with the numeric val.
    let (s, doc) = send(&router, Method::GET, "/kinds/_doc/f1", String::new()).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(doc["_source"]["name"], "gamma");
    assert_eq!(doc["_source"]["val"], 99);

    assert_eq!(app.count("kinds"), 1);
    assert_eq!(AppState::bulk_perf_counters().rebuild_index_calls, 0);
}
