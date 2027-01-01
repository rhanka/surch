//! CLI integration tests for offline v2 -> v3 migration (`surch-api migrate`)
//! and fail-closed `SURCH_INTEGER_MIGRATION_LIMIT` handling (Lot M-3).

use std::path::{Path, PathBuf};
use std::process::Command;

use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use serde_json::{json, Value};
use surch_api::{
    app_router_with_state,
    state::{
        persisted_index_manifest_summary_for_test, write_v2_unverified_integer_fixture_for_test,
        AppState,
    },
    AppRouterState,
};
use tower::ServiceExt;

struct TestDir(PathBuf);

impl TestDir {
    fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("{tag}-{}-{nanos}", std::process::id()));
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

fn surch_bin() -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_surch-api"));
    cmd.env_remove("SURCH_DATA_DIR")
        .env_remove("SURCH_INTEGER_MIGRATION_LIMIT")
        .env_remove("SURCH_MIGRATION_FLUSH_BUDGET_BYTES")
        .env_remove("SURCH_MIGRATION_MERGE_MAX_DOCS")
        .env_remove("SURCH_MERGE_MAX_DOCS")
        .env_remove("SURCH_MERGE_FANIN")
        .env_remove("SURCH_MERGE_FLOOR_DOCS")
        .env_remove("SURCH_POSTINGS_DISK")
        .env_remove("SURCH_IDMAP_DISK")
        .env_remove("SURCH_PREFIX_DISK");
    cmd
}

#[tokio::test]
async fn cli_migrate_subcommand_converts_v2_index_without_serving() {
    let dir = TestDir::new("cli-migrate-v2");
    let docs = 30u32;
    let gen0 = write_v2_unverified_integer_fixture_for_test(dir.path(), "deces", docs)
        .expect("v2 fixture writes");
    let (initial_gen, initial_versions) =
        persisted_index_manifest_summary_for_test(dir.path(), "deces").unwrap();
    assert_eq!(initial_gen, gen0);
    assert_eq!(initial_versions, vec![2]);

    // 1. Server startup refuses fail-closed when the migration limit is exceeded.
    let refused = surch_bin()
        .env("SURCH_DATA_DIR", dir.path())
        .env("SURCH_HOST", "127.0.0.1")
        .env("SURCH_PORT", "0")
        .env("SURCH_INTEGER_MIGRATION_LIMIT", "0")
        .output()
        .expect("surch-api runs");
    assert!(
        !refused.status.success(),
        "server must refuse unverified v2 index above limit"
    );
    let refused_stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(
        refused_stderr.contains("field [AGE_DECES]"),
        "expected unverified AGE_DECES error, got: {refused_stderr}"
    );
    assert_eq!(
        persisted_index_manifest_summary_for_test(dir.path(), "deces")
            .unwrap()
            .0,
        gen0
    );

    // 2. Server startup refuses fail-closed on an unparseable limit env value.
    let bad_env = surch_bin()
        .env("SURCH_DATA_DIR", dir.path())
        .env("SURCH_HOST", "127.0.0.1")
        .env("SURCH_PORT", "0")
        .env("SURCH_INTEGER_MIGRATION_LIMIT", "not-a-number")
        .output()
        .expect("surch-api runs");
    assert!(!bad_env.status.success());
    let bad_stderr = String::from_utf8_lossy(&bad_env.stderr);
    assert!(
        bad_stderr.contains("SURCH_INTEGER_MIGRATION_LIMIT"),
        "expected invalid limit error, got: {bad_stderr}"
    );

    // 3. `surch-api migrate` without `--data-dir` and without `SURCH_DATA_DIR` fails.
    let missing_dir = surch_bin()
        .arg("migrate")
        .output()
        .expect("surch-api migrate runs");
    assert!(!missing_dir.status.success());

    // 4. Offline migration via `surch-api migrate --data-dir <tmp>` converts to v3
    //    and exits 0 without binding an HTTP server, even with limit=0 in env.
    let migrated = surch_bin()
        .args(["migrate", "--data-dir"])
        .arg(dir.path())
        .env("SURCH_POSTINGS_DISK", "1")
        .env("SURCH_IDMAP_DISK", "1")
        .env("SURCH_PREFIX_DISK", "1")
        .env("SURCH_INTEGER_MIGRATION_LIMIT", "0")
        .output()
        .expect("surch-api migrate runs");
    let migrated_stderr = String::from_utf8_lossy(&migrated.stderr);
    assert!(
        migrated.status.success(),
        "surch-api migrate failed ({:?}): {migrated_stderr}",
        migrated.status
    );
    assert!(
        migrated_stderr.contains("index=deces migrated=true"),
        "expected migration report, got: {migrated_stderr}"
    );
    assert!(
        migrated_stderr.contains(&format!("reindexed={docs}")),
        "expected reindexed={docs}, got: {migrated_stderr}"
    );
    let (after_gen, after_versions) =
        persisted_index_manifest_summary_for_test(dir.path(), "deces").unwrap();
    assert_eq!(after_gen, gen0 + 1);
    assert!(!after_versions.is_empty());
    assert!(
        after_versions.iter().all(|&version| version == 3),
        "all segments must be v3 after migration, got: {after_versions:?}"
    );

    // 5. Second run (via SURCH_DATA_DIR fallback) is idempotent: exit 0, 0 reindexed,
    //    generation unchanged.
    let second = surch_bin()
        .arg("migrate")
        .env("SURCH_DATA_DIR", dir.path())
        .env("SURCH_POSTINGS_DISK", "1")
        .output()
        .expect("second surch-api migrate runs");
    let second_stderr = String::from_utf8_lossy(&second.stderr);
    assert!(
        second.status.success(),
        "second migrate failed ({:?}): {second_stderr}",
        second.status
    );
    assert!(
        second_stderr.contains("index=deces migrated=false")
            && second_stderr.contains("reindexed=0"),
        "second migrate must be a no-op, got: {second_stderr}"
    );
    assert_eq!(
        persisted_index_manifest_summary_for_test(dir.path(), "deces")
            .unwrap()
            .0,
        after_gen
    );

    // 6. Normal reopen without any migration env var serves coerced integer queries.
    let app = AppState::open_with_data_dir(dir.path()).expect("migrated v3 index reopens");
    assert_eq!(app.count("deces"), u64::from(docs));
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    for query in [
        json!({"term": {"AGE_DECES": 87}}),
        json!({"term": {"AGE_DECES": 87.0}}),
    ] {
        let search_resp = router
            .clone()
            .oneshot(
                Request::post("/deces/_search")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"size": 0, "track_total_hits": true, "query": query}).to_string(),
                    ))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(search_resp.status(), 200);
        let search_body: Value =
            serde_json::from_slice(&to_bytes(search_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(
            search_body["hits"]["total"]["value"].as_u64(),
            Some(u64::from(docs))
        );

        let count_resp = router
            .clone()
            .oneshot(
                Request::post("/deces/_count")
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"query": query}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(count_resp.status(), 200);
        let count_body: Value =
            serde_json::from_slice(&to_bytes(count_resp.into_body(), usize::MAX).await.unwrap())
                .unwrap();
        assert_eq!(count_body["count"].as_u64(), Some(u64::from(docs)));
    }
}

#[tokio::test]
async fn cli_migrate_bounds_final_segments_with_defaults_and_env_caps() {
    let docs = 600u32;

    // 1. Multi-chunk migration with default merge env absent (and even with
    //    ambient SURCH_MERGE_FANIN=0): target still uses fanin=8 and the
    //    default 3.5M doc cap, compacting ~30+ chunks into 1 data segment (+ active).
    let dir_default = TestDir::new("cli-migrate-merge-default");
    let gen0 = write_v2_unverified_integer_fixture_for_test(dir_default.path(), "deces", docs)
        .expect("v2 fixture writes");
    let out_default = surch_bin()
        .args(["migrate", "--data-dir"])
        .arg(dir_default.path())
        .env("SURCH_POSTINGS_DISK", "1")
        .env("SURCH_IDMAP_DISK", "1")
        .env("SURCH_PREFIX_DISK", "1")
        .env("SURCH_MIGRATION_FLUSH_BUDGET_BYTES", "2048")
        .env("SURCH_MERGE_FANIN", "0")
        .output()
        .expect("surch-api migrate runs");
    let stderr_default = String::from_utf8_lossy(&out_default.stderr);
    assert!(
        out_default.status.success(),
        "default multi-chunk migrate failed: {stderr_default}"
    );
    assert!(
        stderr_default.contains(&format!("reindexed={docs}")),
        "expected reindexed={docs}, got: {stderr_default}"
    );
    let (gen_default, versions_default) =
        persisted_index_manifest_summary_for_test(dir_default.path(), "deces").unwrap();
    assert_eq!(gen_default, gen0 + 1);
    assert!(
        versions_default.len() <= 2,
        "expected <= 2 manifest segments (1 sealed + active) under default cap, got {:?}",
        versions_default
    );
    assert!(versions_default.iter().all(|&v| v == 3));
    let app_default = AppState::open_with_data_dir(dir_default.path()).expect("reopen default");
    assert_eq!(app_default.count("deces"), u64::from(docs));
    assert_eq!(app_default.index_segment_count("deces"), 1);

    // 2. SURCH_MIGRATION_MERGE_MAX_DOCS respects a lower SURCH_MERGE_MAX_DOCS:
    //    600 docs across ~30+ chunks capped at 150 docs/segment produces bounded
    //    multi-segment v3 output without merging past 150.
    let dir_capped = TestDir::new("cli-migrate-merge-capped");
    let gen_cap0 = write_v2_unverified_integer_fixture_for_test(dir_capped.path(), "deces", docs)
        .expect("v2 fixture writes");
    let out_capped = surch_bin()
        .args(["migrate", "--data-dir"])
        .arg(dir_capped.path())
        .env("SURCH_POSTINGS_DISK", "1")
        .env("SURCH_IDMAP_DISK", "1")
        .env("SURCH_PREFIX_DISK", "1")
        .env("SURCH_MIGRATION_FLUSH_BUDGET_BYTES", "2048")
        .env("SURCH_MIGRATION_MERGE_MAX_DOCS", "400")
        .env("SURCH_MERGE_MAX_DOCS", "150")
        .output()
        .expect("surch-api migrate runs");
    let stderr_capped = String::from_utf8_lossy(&out_capped.stderr);
    assert!(
        out_capped.status.success(),
        "capped multi-chunk migrate failed: {stderr_capped}"
    );
    assert!(
        stderr_capped.contains(&format!("reindexed={docs}")),
        "expected reindexed={docs}, got: {stderr_capped}"
    );
    let (gen_cap1, versions_capped) =
        persisted_index_manifest_summary_for_test(dir_capped.path(), "deces").unwrap();
    assert_eq!(gen_cap1, gen_cap0 + 1);
    assert!(
        versions_capped.len() > 2 && versions_capped.len() <= 8,
        "expected bounded multi-segment manifest (3..=8 segments) under SURCH_MERGE_MAX_DOCS=150, got {:?}",
        versions_capped
    );
    assert!(versions_capped.iter().all(|&v| v == 3));
    let app_capped = AppState::open_with_data_dir(dir_capped.path()).expect("reopen capped");
    assert_eq!(app_capped.count("deces"), u64::from(docs));
    assert_eq!(
        app_capped.index_segment_count("deces"),
        versions_capped.len() - 1
    );

    // 3. SURCH_MIGRATION_MERGE_MAX_DOCS alone (with SURCH_MERGE_MAX_DOCS unset)
    //    bounds the merged segments to <= 250 docs.
    let dir_mig_cap = TestDir::new("cli-migrate-merge-env-only");
    let gen_mig0 = write_v2_unverified_integer_fixture_for_test(dir_mig_cap.path(), "deces", docs)
        .expect("v2 fixture writes");
    let out_mig_cap = surch_bin()
        .args(["migrate", "--data-dir"])
        .arg(dir_mig_cap.path())
        .env("SURCH_POSTINGS_DISK", "1")
        .env("SURCH_IDMAP_DISK", "1")
        .env("SURCH_PREFIX_DISK", "1")
        .env("SURCH_MIGRATION_FLUSH_BUDGET_BYTES", "2048")
        .env("SURCH_MIGRATION_MERGE_MAX_DOCS", "250")
        .output()
        .expect("surch-api migrate runs");
    let stderr_mig_cap = String::from_utf8_lossy(&out_mig_cap.stderr);
    assert!(
        out_mig_cap.status.success(),
        "SURCH_MIGRATION_MERGE_MAX_DOCS migrate failed: {stderr_mig_cap}"
    );
    let (gen_mig1, versions_mig_cap) =
        persisted_index_manifest_summary_for_test(dir_mig_cap.path(), "deces").unwrap();
    assert_eq!(gen_mig1, gen_mig0 + 1);
    assert!(
        versions_mig_cap.len() > 2 && versions_mig_cap.len() <= 6,
        "expected bounded multi-segment manifest (3..=6 segments) under SURCH_MIGRATION_MERGE_MAX_DOCS=250, got {:?}",
        versions_mig_cap
    );
    assert!(versions_mig_cap.iter().all(|&v| v == 3));
    let app_mig_cap = AppState::open_with_data_dir(dir_mig_cap.path()).expect("reopen mig cap");
    assert_eq!(app_mig_cap.count("deces"), u64::from(docs));
    assert_eq!(
        app_mig_cap.index_segment_count("deces"),
        versions_mig_cap.len() - 1
    );
}
