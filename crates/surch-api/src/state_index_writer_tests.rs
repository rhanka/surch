//! Lot M3 tests of the per-index writer.
//!
//! - **T-diff, concurrent schedules**: one thread runs the steps of several
//!   logical writers and of two seal lanes in a seeded order, against a serial
//!   engine and a model.
//! - **T-pause (a)(b)(c)**: overwrite and delete a document whose previous
//!   version is in another slot, frozen and unsealed, sealed and unpublished.
//! - **T-pause (d)**: the same while the segment that holds the previous
//!   version is being merged (lot M4).
//! - **T-pause (e)**: the same while the id layer that holds it is being
//!   folded (lot M4b).
//! - A merge that fails in the background.
//! - Commits, crashes and deletions of the index while the lane is busy.
//! - **T-stress**: thirty writer threads, searches, scrolls and refreshes, in
//!   memory and with a data directory.
//! - **Chaos**: the same with budgets so small that every lane always works,
//!   and snapshots; then exact scores, and a reopen.
//! - The concurrent tests again with compressed `_source` blocks, in a
//!   process of their own.
//! - Mapping evolution, and retries of a batch that did or did not finish.

use super::*;
use serde_json::json;
use std::sync::mpsc;
use std::time::Duration;
use surch_index::document_index::merge_lane::{MergePlan, MergeScope, MergedRun};

#[path = "state_shared_work_tests.rs"]
mod shared_work;

const DOCS: &str = "docs";
const WORDS: [&str; 6] = ["alpha", "bravo", "charlie", "delta", "echo", "foxtrot"];
const TAGS: [&str; 4] = ["red", "green", "blue", "grey"];

#[test]
fn legacy_integer_segments_migrate_or_upgrade_before_serving() {
    for (value, raw, old_type, expected_term, migrates) in [
        (json!(87), "87", FieldType::Integer, "87", false),
        (json!(87.0), "87.0", FieldType::Double, "87", true),
        (json!(40000), "40000", FieldType::Integer, "40000", true),
    ] {
        let root = crate::test_scratch::Scratch::new("integer-v2");
        let dir = root
            .join("indices")
            .join(crate::persist::encode_index_dir_name(DOCS));
        let mapping_with = |kind| {
            let mut mapping = IndexMapping::new();
            mapping.set_field_mapping("age", FieldMapping::new(kind, None));
            mapping
        };
        let old_mapping = mapping_with(old_type);
        {
            let app = AppState::open_with_data_dir(&root).unwrap();
            app.create_index(DOCS, Some(old_mapping.clone()), json!({}), BTreeMap::new());
            app.apply_document_writes(vec![index_op("age", json!({"age": value}))]);
            app.refresh_index(DOCS).unwrap();
        }
        let (_, mut index) = InMemoryIndex::open_persisted(&dir, true).unwrap();
        index.mapping = Arc::new(mapping_with(FieldType::Short));
        index.persist_opened(DOCS).unwrap();
        drop(index);

        let mut legacy = IndexManifest::read(&dir).unwrap();
        legacy.segments[0] = surch_index::document_index::write_v2_segment_for_test(
            &dir,
            legacy.next_file_id,
            &old_mapping,
            &[(0, vec![("age".to_owned(), raw.to_owned())])],
        )
        .unwrap();
        legacy.next_file_id += 1;
        legacy.write(&dir).unwrap();
        if migrates {
            let error = InMemoryIndex::open_persisted_with_integer_migration_limit(&dir, true, 0)
                .expect_err("legacy terms require migration");
            assert!(error.to_string().contains("field [age]"));
            assert_eq!(
                IndexManifest::read(&dir).unwrap().generation,
                legacy.generation
            );
        }
        let (_, mut opened) = InMemoryIndex::open_persisted(&dir, true).unwrap();
        let manifest = IndexManifest::read(&dir).unwrap();
        assert_eq!(manifest.generation, legacy.generation + u64::from(migrates));
        assert_eq!(opened.index.term_doc_ids("age", expected_term), vec![0]);
        if !migrates {
            opened.persist_opened(DOCS).unwrap();
            let current = IndexManifest::read(&dir).unwrap();
            assert_ne!(legacy.segments[0].meta.name, current.segments[0].meta.name);
            assert_eq!(legacy.segments[0].postings, current.segments[0].postings);
            assert_eq!(legacy.segments[0].subfields, current.segments[0].subfields);
            let (_, reopened) = InMemoryIndex::open_persisted(&dir, true).unwrap();
            assert!(!reopened.index.has_v2_segments());
            drop((opened, reopened));
            {
                let app = AppState::open_with_data_dir(&root).unwrap();
                app.apply_document_writes(vec![index_op("array", json!({"age": [87.0, 88.0]}))]);
                app.refresh_index(DOCS).unwrap();
            }
            let (_, reopened) =
                InMemoryIndex::open_persisted_with_integer_migration_limit(&dir, true, 0).unwrap();
            assert_eq!(reopened.index.term_doc_ids("age", "87").len(), 2);
        }
    }
}

/// Build a v2 index whose `AGE_DECES` field is mapped as `short` while its
/// `_source` and `value_kinds` hold `87.0` (unverified non-integer), then
/// corrupt the `.seg` payload past its 52-byte framed header so any attempt to
/// decode the segment body fails with a checksum/corrupt error.
fn build_v2_unverified_integer_corrupt_body_fixture(
    tag: &str,
) -> (
    crate::test_scratch::Scratch,
    std::path::PathBuf,
    IndexManifest,
) {
    let root = crate::test_scratch::Scratch::new(tag);
    let dir = root
        .join("indices")
        .join(crate::persist::encode_index_dir_name(DOCS));
    let mapping_with = |kind| {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("AGE_DECES", FieldMapping::new(kind, None));
        mapping
    };
    let old_mapping = mapping_with(FieldType::Double);
    {
        let app = AppState::open_with_data_dir(&root).unwrap();
        app.create_index(DOCS, Some(old_mapping.clone()), json!({}), BTreeMap::new());
        app.apply_document_writes(vec![index_op("d0", json!({"AGE_DECES": 87.0}))]);
        app.refresh_index(DOCS).unwrap();
    }
    let (_, mut index) = InMemoryIndex::open_persisted(&dir, true).unwrap();
    index.mapping = Arc::new(mapping_with(FieldType::Short));
    index.persist_opened(DOCS).unwrap();
    drop(index);

    let mut legacy = IndexManifest::read(&dir).unwrap();
    legacy.segments[0] = surch_index::document_index::write_v2_segment_for_test(
        &dir,
        legacy.next_file_id,
        &old_mapping,
        &[(0, vec![("AGE_DECES".to_owned(), "87.0".to_owned())])],
    )
    .unwrap();
    legacy.next_file_id += 1;
    legacy.write(&dir).unwrap();

    // Corrupt every payload byte after the 52-byte framed header while keeping
    // the header (magic, kind, version=2, payload_len, expected_hash) and file
    // length intact: peeking the header succeeds, decoding the body must fail.
    let seg_path = dir.join(&legacy.segments[0].meta.name);
    let mut bytes = std::fs::read(&seg_path).unwrap();
    assert!(bytes.len() > 52, "segment file must carry a payload");
    bytes[52..].fill(0xFF);
    std::fs::write(&seg_path, &bytes).unwrap();

    (root, dir, legacy)
}

#[test]
fn open_refuses_v2_unverified_integer_without_decoding_segments() {
    let (_root, dir, legacy) =
        build_v2_unverified_integer_corrupt_body_fixture("m1-refuse-lazy-seg");
    let before = DocumentIndex::thread_segment_decode_count();
    let error = InMemoryIndex::open_persisted_with_integer_migration_limit(&dir, true, 0)
        .expect_err("unverified v2 integer above limit must be refused");
    let decoded = DocumentIndex::thread_segment_decode_count() - before;
    assert!(
        error
            .to_string()
            .contains("unverified v2 integer terms in field [AGE_DECES]"),
        "expected unverified integer refusal, got: {error}"
    );
    assert_eq!(decoded, 0, "refusal must not decode any .seg payload");
    assert_eq!(
        IndexManifest::read(&dir).unwrap().generation,
        legacy.generation
    );
}

#[test]
fn open_migrates_v2_unverified_integer_without_decoding_segments() {
    let (_root, dir, legacy) =
        build_v2_unverified_integer_corrupt_body_fixture("m1-migrate-lazy-seg");
    let before = DocumentIndex::thread_segment_decode_count();
    let (_, opened) = InMemoryIndex::open_persisted_with_integer_migration_limit(
        &dir, true, 1_000_000,
    )
    .expect("v2 unverified integer under limit must migrate from _source without decoding .seg");
    let decoded = DocumentIndex::thread_segment_decode_count() - before;
    assert_eq!(
        decoded, 0,
        "migration must skip decoding legacy .seg payloads"
    );
    assert_eq!(opened.index.term_doc_ids("AGE_DECES", "87"), vec![0]);
    assert!(!opened.index.has_v2_segments());
    let migrated_manifest = IndexManifest::read(&dir).unwrap();
    assert_eq!(migrated_manifest.generation, legacy.generation + 1);
    drop(opened);

    let (_, reopened) = InMemoryIndex::open_persisted_with_integer_migration_limit(&dir, true, 0)
        .expect("migrated v3 index must reopen cleanly under limit 0");
    assert_eq!(reopened.index.term_doc_ids("AGE_DECES", "87"), vec![0]);
    assert_eq!(
        IndexManifest::read(&dir).unwrap().generation,
        migrated_manifest.generation
    );
}

fn build_streaming_v2_fixture(
    tag: &str,
    total_docs: u32,
    deleted: &BTreeSet<u32>,
    poison_doc: Option<u32>,
) -> (
    crate::test_scratch::Scratch,
    std::path::PathBuf,
    IndexManifest,
) {
    let root = crate::test_scratch::Scratch::new(tag);
    let dir = root
        .join("indices")
        .join(crate::persist::encode_index_dir_name(DOCS));
    let mapping_with = |age_type| {
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("AGE_DECES", FieldMapping::new(age_type, None));
        mapping.set_field_mapping(
            "DATE_DECES",
            FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(
                surch_index::mapping::FieldPrefixes {
                    min_chars: 4,
                    max_chars: 6,
                },
            )),
        );
        mapping.set_field_mapping("NOM", FieldMapping::new(FieldType::Text, None));
        mapping
    };
    let old_mapping = mapping_with(FieldType::Keyword);
    let new_mapping = mapping_with(FieldType::Short);
    {
        let app = AppState::open_with_data_dir(&root).unwrap();
        app.create_index(DOCS, Some(old_mapping.clone()), json!({}), BTreeMap::new());
        let mut writes = Vec::with_capacity(total_docs as usize);
        for i in 0..total_docs {
            let mut doc = serde_json::Map::new();
            match i % 4 {
                0 => {
                    doc.insert("AGE_DECES".to_owned(), json!(87.0));
                }
                1 => {
                    doc.insert("AGE_DECES".to_owned(), json!(87));
                }
                2 => {
                    doc.insert("AGE_DECES".to_owned(), json!(""));
                }
                _ => {}
            }
            doc.insert(
                "DATE_DECES".to_owned(),
                json!(format!(
                    "19{:02}{:02}{:02}",
                    40 + (i % 60),
                    1 + (i % 12),
                    1 + (i % 28)
                )),
            );
            doc.insert(
                "NOM".to_owned(),
                json!(format!(
                    "famille_{i} quartier_{} commune_{}",
                    i % 37,
                    i % 53
                )),
            );
            if poison_doc == Some(i) {
                doc.insert(String::new(), json!("boom"));
            }
            writes.push(index_op(&format!("d{i}"), Value::Object(doc)));
        }
        app.apply_document_writes(writes);
        if let Some(poison) = poison_doc {
            assert!(
                app.get_document(DOCS, &format!("d{poison}")).is_some(),
                "poisoned doc {poison} must remain stored in _source"
            );
        }
        if !deleted.is_empty() {
            let deletes: Vec<_> = deleted
                .iter()
                .map(|i| delete_op(&format!("d{i}")))
                .collect();
            app.apply_document_writes(deletes);
        }
        app.refresh_index(DOCS).unwrap();
    }
    let (_, mut index) = InMemoryIndex::open_persisted(&dir, true).unwrap();
    index.mapping = Arc::new(new_mapping);
    index.persist_opened(DOCS).unwrap();
    drop(index);

    let mut legacy = IndexManifest::read(&dir).unwrap();
    legacy.segments = vec![surch_index::document_index::write_v2_segment_for_test(
        &dir,
        legacy.next_file_id,
        &old_mapping,
        &[(0, vec![("AGE_DECES".to_owned(), "87.0".to_owned())])],
    )
    .unwrap()];
    legacy.next_file_id += 1;
    legacy.write(&dir).unwrap();
    legacy.collect_garbage(&dir).unwrap();
    (root, dir, legacy)
}

#[test]
fn migrate_legacy_segments_streams_multiple_contiguous_v3_segments() {
    use tower::ServiceExt;

    let total_docs = 250u32;
    let mut deleted = BTreeSet::new();
    deleted.extend(0..5);
    deleted.extend(120..128);
    deleted.extend(245..250);
    let live_ids: Vec<u32> = (0..total_docs).filter(|i| !deleted.contains(i)).collect();
    let expected_live = live_ids.len();
    let expected_age_87 = live_ids
        .iter()
        .filter(|&&i| i % 4 == 0 || i % 4 == 1)
        .count() as u64;
    let expected_age_absent = live_ids
        .iter()
        .filter(|&&i| i % 4 == 2 || i % 4 == 3)
        .count() as u64;
    let expected_prefix_1940 = live_ids.iter().filter(|&&i| i % 60 == 0).count() as u64;
    assert!(expected_prefix_1940 > 0);

    let (root, dir, legacy) =
        build_streaming_v2_fixture("m2-stream-v3", total_docs, &deleted, None);
    let ids_before = legacy.ids.clone();
    let source_len_before = legacy.source_len;
    let gen_before = legacy.generation;

    let merge_cap = 120u64;
    let mut options = OpenPersistedOptions::new(true, DEFAULT_INTEGER_MIGRATION_LIMIT);
    options.migration_flush_budget = Some(8 << 10);
    options.migration_merge_max_docs = Some(merge_cap);
    options.force_postings_disk = Some(true);
    options.force_idmap_disk = Some(true);
    options.force_prefix_disk = Some(true);

    let (_, migrated, stats) = InMemoryIndex::open_persisted_detailed(&dir, options)
        .expect("streaming v2->v3 migration must succeed");
    let stats = stats.expect("migration must run");
    assert_eq!(stats.reindexed, expected_live);
    assert!(
        stats.chunks_sealed > migrated.index.data_segment_count(),
        "expected migration merges to compact {} chunks below {} data segments",
        stats.chunks_sealed,
        migrated.index.data_segment_count()
    );
    assert!(stats.merges_completed > 0);
    assert!(
        migrated.index.segment_count() > 2,
        "expected > 2 segments (multiple sealed + empty active), got {}",
        migrated.index.segment_count()
    );
    let bounds = migrated.index.segment_doc_bounds();
    assert!(bounds.len() > 2, "bounds={bounds:?}");
    assert_eq!(bounds.first().unwrap().0, 0);
    assert_eq!(bounds.last().unwrap().1, total_docs);
    for &(start, end) in &bounds[..bounds.len() - 1] {
        assert!(
            u64::from(end - start) <= merge_cap,
            "sealed segment [{start}, {end}) exceeded merge_max_docs cap {merge_cap}: {bounds:?}"
        );
    }
    for pair in bounds.windows(2) {
        assert_eq!(
            pair[0].1, pair[1].0,
            "segments must tile [0, {total_docs}) contiguously: {bounds:?}"
        );
    }
    assert_eq!(migrated.index.deleted_docs(), 0);
    assert!(!migrated.index.has_unpurged_dead());
    assert_eq!(
        migrated
            .index
            .postings_p2_integrity_metrics()
            .fallback_fields,
        0
    );
    if cfg!(unix) {
        assert!(
            migrated.index.prefix_postings_on_disk(),
            "prefix postings must be re-anchored on disk after migration"
        );
        assert!(migrated.dense.disk.is_some());
    }
    assert!(!migrated.index.has_v2_segments());

    let manifest_after = IndexManifest::read(&dir).unwrap();
    assert_eq!(manifest_after.generation, gen_before + 1);
    assert!(manifest_after.segments.len() > 2);
    assert_eq!(
        manifest_after.ids, ids_before,
        "ids-*.ids must not be rewritten by migration"
    );
    assert_eq!(
        manifest_after.source_len, source_len_before,
        "source.dat must not be rewritten by migration"
    );
    drop(migrated);

    // Reopen through AppState and verify _search == _count parity + _forcemerge.
    let app = AppState::open_with_data_dir(&root).expect("migrated v3 index reopens");
    assert_eq!(app.count(DOCS), expected_live as u64);
    assert_eq!(app.deleted_docs(DOCS), 0);
    assert!(app.index_segment_count(DOCS) > 2);
    assert_eq!(
        app.index_p2_integrity_metrics(DOCS)
            .unwrap()
            .fallback_fields,
        0
    );
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let router = crate::app_router_with_state(crate::AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    let check_parity = |query: Value, expected: u64, label: &str| {
        let router = router.clone();
        runtime.block_on(async move {
            let search_req = axum::http::Request::post("/docs/_search")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(
                    json!({"size": 0, "track_total_hits": true, "query": query}).to_string(),
                ))
                .unwrap();
            let search_resp = router.clone().oneshot(search_req).await.unwrap();
            assert_eq!(search_resp.status(), axum::http::StatusCode::OK, "{label}");
            let search_bytes = axum::body::to_bytes(search_resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let search_json: Value = serde_json::from_slice(&search_bytes).unwrap();
            let search_total = search_json["hits"]["total"]["value"].as_u64().unwrap();

            let count_req = axum::http::Request::post("/docs/_count")
                .header("content-type", "application/json")
                .body(axum::body::Body::from(json!({"query": query}).to_string()))
                .unwrap();
            let count_resp = router.oneshot(count_req).await.unwrap();
            assert_eq!(count_resp.status(), axum::http::StatusCode::OK, "{label}");
            let count_bytes = axum::body::to_bytes(count_resp.into_body(), usize::MAX)
                .await
                .unwrap();
            let count_json: Value = serde_json::from_slice(&count_bytes).unwrap();
            let count_total = count_json["count"].as_u64().unwrap();

            assert_eq!(search_total, expected, "{label}: _search");
            assert_eq!(count_total, expected, "{label}: _count");
        });
    };
    check_parity(
        json!({"term": {"AGE_DECES": 87}}),
        expected_age_87,
        "age=87",
    );
    check_parity(
        json!({"term": {"AGE_DECES": 87.0}}),
        expected_age_87,
        "age=87.0",
    );
    check_parity(
        json!({"exists": {"field": "AGE_DECES"}}),
        expected_age_87,
        "age exists (excludes absent and empty string)",
    );
    // `_count` only supports `bool.must`, so verify absent/empty `AGE_DECES`
    // through `_search` and cross-check its complement against `_count(exists)`.
    runtime.block_on(async {
        let absent_query = json!({"bool": {"must_not": [{"exists": {"field": "AGE_DECES"}}]}});
        let search_req = axum::http::Request::post("/docs/_search")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                json!({"size": 0, "track_total_hits": true, "query": absent_query}).to_string(),
            ))
            .unwrap();
        let search_resp = router.clone().oneshot(search_req).await.unwrap();
        assert_eq!(search_resp.status(), axum::http::StatusCode::OK);
        let search_bytes = axum::body::to_bytes(search_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let search_json: Value = serde_json::from_slice(&search_bytes).unwrap();
        assert_eq!(
            search_json["hits"]["total"]["value"].as_u64().unwrap(),
            expected_age_absent,
            "age absent/empty: _search"
        );
        assert_eq!(expected_age_87 + expected_age_absent, expected_live as u64);
    });
    check_parity(
        json!({"prefix": {"DATE_DECES": "1940"}}),
        expected_prefix_1940,
        "prefix DATE_DECES 1940",
    );

    // Force-merge to 1 segment must succeed after streaming migration.
    runtime.block_on(async {
        let req = axum::http::Request::post("/docs/_forcemerge?max_num_segments=1")
            .body(axum::body::Body::empty())
            .unwrap();
        let resp = router.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
    });
    assert!(app.index_segment_count(DOCS) <= 2);
    assert_eq!(app.deleted_docs(DOCS), 0);
    check_parity(
        json!({"term": {"AGE_DECES": 87}}),
        expected_age_87,
        "age=87 after forcemerge",
    );
    drop((router, app, runtime));

    // Fail-closed: an analysis failure at doc #180 (after earlier chunks were
    // already sealed to disk) must abort without bumping MANIFEST or leaving
    // orphan v3 files in the index directory.
    let (_root_fail, dir_fail, legacy_fail) =
        build_streaming_v2_fixture("m2-stream-fail-closed", total_docs, &deleted, Some(180));
    let files_before: BTreeSet<String> = std::fs::read_dir(&dir_fail)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    let error = InMemoryIndex::open_persisted_detailed(&dir_fail, options)
        .expect_err("analysis failure at doc 180 must refuse migration fail-closed");
    assert!(
        error.to_string().contains("document 180"),
        "expected failure on document 180, got: {error}"
    );
    assert_eq!(
        IndexManifest::read(&dir_fail).unwrap().generation,
        legacy_fail.generation,
        "MANIFEST must stay at the legacy generation after a failed migration"
    );
    let files_after: BTreeSet<String> = std::fs::read_dir(&dir_fail)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(
        files_after, files_before,
        "failed migration must leave no orphan files in the index directory"
    );
}

#[test]
fn migrate_legacy_segments_peak_memory_is_bounded_by_chunk_budget() {
    let total_docs = 20_000u32;
    let deleted = BTreeSet::new();
    let (_root, dir, legacy) =
        build_streaming_v2_fixture("m2-peak-slot-mem", total_docs, &deleted, None);
    let budget: u64 = 64 << 10;
    let mut options = OpenPersistedOptions::new(true, DEFAULT_INTEGER_MIGRATION_LIMIT);
    options.migration_flush_budget = Some(budget);
    options.force_postings_disk = Some(true);

    let (_, migrated, stats) = InMemoryIndex::open_persisted_detailed(&dir, options)
        .expect("20k streaming migration must succeed");
    let stats = stats.expect("migration must run");
    assert_eq!(stats.reindexed, total_docs as usize);
    assert!(
        stats.chunks_sealed > 2,
        "expected multiple chunks for 20k docs at 64 KiB budget, got {}",
        stats.chunks_sealed
    );
    assert!(
        stats.merges_completed > 0,
        "expected default tiered migration merges to run across {} chunks",
        stats.chunks_sealed
    );
    assert_eq!(
        migrated.index.data_segment_count(),
        1,
        "default migration merge cap ({DEFAULT_MIGRATION_MERGE_MAX_DOCS}) should compact 20k docs into 1 data segment, got {}",
        migrated.index.data_segment_count()
    );
    assert_eq!(
        migrated.index.segment_doc_bounds(),
        vec![(0, total_docs), (total_docs, total_docs)]
    );
    assert!(stats.max_slot_bytes > 0);
    assert!(
        stats.max_slot_bytes <= 2 * budget,
        "SlotBuilder peak {} bytes exceeded 2 * budget ({} bytes)",
        stats.max_slot_bytes,
        2 * budget
    );
    assert_eq!(
        IndexManifest::read(&dir).unwrap().generation,
        legacy.generation + 1
    );
    assert_eq!(migrated.index.live_doc_count(), total_docs as usize);
    assert_eq!(migrated.index.deleted_docs(), 0);
    assert_eq!(
        migrated
            .index
            .postings_p2_integrity_metrics()
            .fallback_fields,
        0
    );
}

#[test]
fn migrate_legacy_segments_bounds_final_segments_under_merge_max_docs() {
    let total_docs = 20_000u32;
    let mut deleted = BTreeSet::new();
    deleted.extend(0..25);
    deleted.extend(10_000..10_050);
    deleted.extend(19_975..20_000);
    let expected_live = (total_docs as usize) - deleted.len();
    let expected_age_87 = (0..total_docs)
        .filter(|i| !deleted.contains(i) && (i % 4 == 0 || i % 4 == 1))
        .count() as u64;

    let (root, dir, legacy) =
        build_streaming_v2_fixture("m2-tiered-merge-cap", total_docs, &deleted, None);
    let merge_cap = 5_000u64;
    let mut options = OpenPersistedOptions::new(true, DEFAULT_INTEGER_MIGRATION_LIMIT);
    options.migration_flush_budget = Some(32 << 10);
    options.migration_merge_max_docs = Some(merge_cap);
    options.force_postings_disk = Some(true);
    options.force_idmap_disk = Some(true);
    options.force_prefix_disk = Some(true);

    let (_, migrated, stats) = InMemoryIndex::open_persisted_detailed(&dir, options)
        .expect("capped tiered migration must succeed");
    let stats = stats.expect("migration must run");
    assert_eq!(stats.reindexed, expected_live);
    assert!(
        stats.chunks_sealed >= 20,
        "expected >= 20 chunks for 20k docs at 32 KiB budget, got {}",
        stats.chunks_sealed
    );
    assert!(
        stats.merges_completed > 0,
        "expected tiered merges across {} chunks",
        stats.chunks_sealed
    );
    let data_segments = migrated.index.data_segment_count();
    assert!(
        (2..=10).contains(&data_segments),
        "expected bounded data segments in 2..=10 under cap={merge_cap} (from {} chunks), got {data_segments}",
        stats.chunks_sealed
    );
    let bounds = migrated.index.segment_doc_bounds();
    assert_eq!(bounds.first().unwrap().0, 0);
    assert_eq!(bounds.last().unwrap().1, total_docs);
    for pair in bounds.windows(2) {
        assert_eq!(
            pair[0].1, pair[1].0,
            "bounds must be contiguous: {bounds:?}"
        );
    }
    for &(start, end) in &bounds[..bounds.len() - 1] {
        assert!(
            u64::from(end - start) <= merge_cap,
            "sealed segment [{start}, {end}) exceeded cap {merge_cap}: {bounds:?}"
        );
    }
    assert_eq!(migrated.index.live_doc_count(), expected_live);
    assert_eq!(migrated.index.deleted_docs(), 0);
    assert!(!migrated.index.has_unpurged_dead());
    assert_eq!(
        migrated
            .index
            .postings_p2_integrity_metrics()
            .fallback_fields,
        0
    );
    let manifest_after = IndexManifest::read(&dir).unwrap();
    assert_eq!(manifest_after.generation, legacy.generation + 1);
    assert_eq!(manifest_after.segments.len(), data_segments + 1);
    drop(migrated);

    let app = AppState::open_with_data_dir(&root).expect("reopen migrated index");
    assert_eq!(app.count(DOCS), expected_live as u64);
    assert_eq!(app.deleted_docs(DOCS), 0);
    assert_eq!(app.index_segment_count(DOCS), data_segments);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let router = crate::app_router_with_state(crate::AppRouterState {
        app,
        ..Default::default()
    });
    runtime.block_on(async {
        use tower::ServiceExt;
        let query = json!({"term": {"AGE_DECES": 87}});
        let search_req = axum::http::Request::post("/docs/_search")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(
                json!({"size": 0, "track_total_hits": true, "query": query}).to_string(),
            ))
            .unwrap();
        let search_resp = router.clone().oneshot(search_req).await.unwrap();
        assert_eq!(search_resp.status(), axum::http::StatusCode::OK);
        let search_bytes = axum::body::to_bytes(search_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let search_json: Value = serde_json::from_slice(&search_bytes).unwrap();
        assert_eq!(
            search_json["hits"]["total"]["value"].as_u64(),
            Some(expected_age_87)
        );

        let count_req = axum::http::Request::post("/docs/_count")
            .header("content-type", "application/json")
            .body(axum::body::Body::from(json!({"query": query}).to_string()))
            .unwrap();
        let count_resp = router.oneshot(count_req).await.unwrap();
        assert_eq!(count_resp.status(), axum::http::StatusCode::OK);
        let count_bytes = axum::body::to_bytes(count_resp.into_body(), usize::MAX)
            .await
            .unwrap();
        let count_json: Value = serde_json::from_slice(&count_bytes).unwrap();
        assert_eq!(count_json["count"].as_u64(), Some(expected_age_87));
    });
}

#[test]
fn migrate_legacy_segments_refuses_ram_only_above_one_million_live_docs() {
    let (_root, dir, _legacy) =
        build_v2_unverified_integer_corrupt_body_fixture("m2-ram-guard-over-1m");
    let (_, mut opened) = InMemoryIndex::open_persisted(&dir, true).unwrap();
    opened.live_count = DEFAULT_INTEGER_MIGRATION_LIMIT + 1;
    Arc::make_mut(&mut opened.index).set_postings_disk_enabled(false);
    let error = opened
        .migrate_legacy_segments()
        .expect_err("RAM-only migration above 1_000_000 live docs must be refused");
    assert!(
        error.to_string().contains("SURCH_POSTINGS_DISK=1"),
        "expected SURCH_POSTINGS_DISK=1 refusal, got: {error}"
    );
}

#[test]
fn integer_migration_limit_env_parses_and_fails_closed() {
    assert_eq!(
        integer_migration_limit_from(None).unwrap(),
        DEFAULT_INTEGER_MIGRATION_LIMIT
    );
    assert_eq!(integer_migration_limit_from(Some("0")).unwrap(), 0);
    assert_eq!(
        integer_migration_limit_from(Some("50000000")).unwrap(),
        50_000_000
    );
    assert_eq!(integer_migration_limit_from(Some(" 42 ")).unwrap(), 42);
    for invalid in ["", "   ", "abc", "-1", "+10", "4294967296"] {
        assert!(
            integer_migration_limit_from(Some(invalid)).is_err(),
            "invalid SURCH_INTEGER_MIGRATION_LIMIT={invalid:?} must fail closed"
        );
    }

    assert_eq!(
        migration_flush_budget_bytes_from(None, None),
        DEFAULT_MIGRATION_FLUSH_BUDGET_BYTES
    );
    assert_eq!(
        migration_flush_budget_bytes_from(None, Some(32 << 20)),
        32 << 20
    );
    assert_eq!(
        migration_flush_budget_bytes_from(Some("8192"), Some(256 << 20)),
        8192
    );
    assert_eq!(
        migration_flush_budget_bytes_from(Some("0"), None),
        DEFAULT_MIGRATION_FLUSH_BUDGET_BYTES
    );
    assert_eq!(
        migration_flush_budget_bytes_from(Some("invalid"), None),
        DEFAULT_MIGRATION_FLUSH_BUDGET_BYTES
    );

    assert!(
        (3_000_000..=4_000_000).contains(&DEFAULT_MIGRATION_MERGE_MAX_DOCS),
        "default migration merge cap should be in 3M..=4M"
    );
    assert_eq!(
        migration_merge_max_docs_from(None, None),
        DEFAULT_MIGRATION_MERGE_MAX_DOCS
    );
    assert_eq!(
        migration_merge_max_docs_from(None, Some(2_000_000)),
        2_000_000
    );
    assert_eq!(
        migration_merge_max_docs_from(None, Some(7_000_000)),
        DEFAULT_MIGRATION_MERGE_MAX_DOCS
    );
    assert_eq!(
        migration_merge_max_docs_from(Some("4000000"), None),
        4_000_000
    );
    assert_eq!(
        migration_merge_max_docs_from(Some(" 4000000 "), Some(2_000_000)),
        2_000_000
    );
    assert_eq!(
        migration_merge_max_docs_from(Some("1500000"), Some(2_000_000)),
        1_500_000
    );
    assert_eq!(
        migration_merge_max_docs_from(Some("4000000"), Some(0)),
        4_000_000
    );
    assert_eq!(
        migration_merge_max_docs_from(Some("0"), None),
        DEFAULT_MIGRATION_MERGE_MAX_DOCS
    );
    assert_eq!(
        migration_merge_max_docs_from(Some("0"), Some(1_000_000)),
        1_000_000
    );
    assert_eq!(
        migration_merge_max_docs_from(Some("invalid"), None),
        DEFAULT_MIGRATION_MERGE_MAX_DOCS
    );
    assert_eq!(
        migration_merge_max_docs_from(Some("-5"), Some(1_000_000)),
        1_000_000
    );
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn pick<'a>(&mut self, choices: &[&'a str]) -> &'a str {
        choices[self.below(choices.len())]
    }
}

fn new_app() -> AppState {
    let app = AppState::default();
    create_docs(&app);
    app
}

fn create_docs(app: &AppState) {
    let mut mapping = IndexMapping::new();
    let prefixes = surch_index::mapping::FieldPrefixes {
        min_chars: 2,
        max_chars: 5,
    };
    mapping.set_field_mapping(
        "body",
        FieldMapping::new(FieldType::Text, None).with_index_prefixes(Some(prefixes)),
    );
    mapping.set_field_mapping("tag", FieldMapping::new(FieldType::Keyword, None));
    app.create_index(DOCS, Some(mapping), json!({}), BTreeMap::new());
}

fn index_op(id: &str, source: Value) -> DocumentWriteOperation {
    DocumentWriteOperation::Index {
        index: DOCS.into(),
        id: id.into(),
        source,
    }
}

fn create_op(id: &str, source: Value) -> DocumentWriteOperation {
    DocumentWriteOperation::Create {
        index: DOCS.into(),
        id: id.into(),
        source,
    }
}

fn delete_op(id: &str) -> DocumentWriteOperation {
    DocumentWriteOperation::Delete {
        index: DOCS.into(),
        id: id.into(),
    }
}

fn update_op(id: &str, doc: Value, upsert: Option<Value>) -> DocumentWriteOperation {
    let object = |value: Value| value.as_object().expect("an object").clone();
    DocumentWriteOperation::Update {
        index: DOCS.into(),
        id: id.into(),
        change: DocumentUpdate {
            doc: object(doc),
            upsert: upsert.map(object),
            doc_as_upsert: false,
            detect_noop: true,
        },
    }
}

type Write = (DocumentWriteOperation, Option<ConditionalWrite>);

/// The chunk of a request made of `writes`.
fn items_of(writes: &[Write]) -> Vec<WriteItem> {
    let writes = writes.iter().cloned().enumerate();
    writes
        .map(|(position, (operation, condition))| {
            let (id, action) = match operation {
                DocumentWriteOperation::Index { id, source, .. } => {
                    (id, WriteAction::Index(source))
                }
                DocumentWriteOperation::Create { id, source, .. } => {
                    (id, WriteAction::Create(source))
                }
                DocumentWriteOperation::Update { id, change, .. } => {
                    (id, WriteAction::Update(change))
                }
                DocumentWriteOperation::Delete { id, .. } => (id, WriteAction::Delete),
                DocumentWriteOperation::CreateWithGeneratedId { .. } => unreachable!(),
            };
            WriteItem {
                position,
                id,
                action,
                condition,
            }
        })
        .collect()
}

/// A write batch whose steps the test runs one by one.
struct Batch {
    writes: Vec<Write>,
    items: Vec<WriteItem>,
    prepared: PreparedChunk,
    attempt: usize,
    results: Vec<Option<DocumentWriteResult>>,
    sequenced: Option<(SharedGate, SequencedChunk)>,
}

impl Batch {
    fn prepare(app: &AppState, writes: Vec<Write>) -> Self {
        let writer = app.writer_of(DOCS).unwrap();
        let items = items_of(&writes);
        let prepared = app.prepare_chunk(DOCS, &writer, &items, 0);
        Self {
            results: writes.iter().map(|_| None).collect(),
            writes,
            items,
            prepared: prepared.expect("the index is there"),
            attempt: 0,
            sequenced: None,
        }
    }

    fn of(app: &AppState, operations: Vec<DocumentWriteOperation>) -> Self {
        Self::prepare(app, operations.into_iter().map(|op| (op, None)).collect())
    }

    /// `false` when the mapping moved: the batch was prepared again.
    fn try_sequence(&mut self, app: &AppState) -> bool {
        let writer = app.writer_of(DOCS).unwrap();
        let outcome = app.sequence_chunk(
            DOCS,
            &writer,
            &mut self.items,
            &self.prepared,
            None,
            &mut || unreachable!("no generated id"),
            &mut self.results,
        );
        match outcome {
            Ok(sequenced) => {
                self.sequenced = Some(sequenced);
                true
            }
            Err(Unsequenced::StaleMapping) => {
                self.attempt += 1;
                self.prepared = app
                    .prepare_chunk(DOCS, &writer, &self.items, self.attempt)
                    .expect("the index is there");
                false
            }
            Err(Unsequenced::StaleIndex) => panic!("the index was not replaced"),
        }
    }

    fn sequence(&mut self, app: &AppState) -> Vec<DocumentWriteResult> {
        while !self.try_sequence(app) {}
        self.answers()
    }

    fn answers(&self) -> Vec<DocumentWriteResult> {
        let results = self.results.iter().cloned();
        results.map(|result| result.expect("answered")).collect()
    }

    fn insert(mut self, app: &AppState) {
        let writer = app.writer_of(DOCS).unwrap();
        let sequenced = self.sequenced.take().expect("sequenced");
        insert_chunk(
            DOCS,
            &writer,
            &self.items,
            self.prepared.documents.take(),
            sequenced,
        );
    }
}

fn search(app: &AppState, body: Value) -> Value {
    let request = crate::search::parse_search_request(&body.to_string()).expect("valid request");
    let response = crate::search::run_search(app, &[DOCS.to_owned()], &request);
    serde_json::to_value(response).expect("a JSON response")
}

/// Ids of the documents that match `query`; no document may match twice.
fn hits(app: &AppState, query: Value) -> BTreeSet<String> {
    let response = search(app, json!({"size": 5000, "query": query}));
    let found = response["hits"]["hits"].as_array().expect("hits").clone();
    let ids: BTreeSet<String> = found
        .iter()
        .map(|hit| hit["_id"].as_str().expect("an id").to_owned())
        .collect();
    assert_eq!(ids.len(), found.len(), "a document is returned twice");
    ids
}

fn tag_counts(app: &AppState) -> BTreeMap<String, u64> {
    let response = search(
        app,
        json!({"size": 0, "aggs": {"tags": {"terms": {"field": "tag", "size": 50}}}}),
    );
    let buckets = response["aggregations"]["tags"]["buckets"].as_array();
    buckets
        .expect("buckets")
        .iter()
        .map(|bucket| {
            let key = bucket["key"].as_str().expect("a key").to_owned();
            (key, bucket["doc_count"].as_u64().expect("a count"))
        })
        .collect()
}

type Documents = BTreeMap<String, (Value, DocumentRevision)>;

/// Everything the published view answers.
#[derive(Clone, Debug, PartialEq)]
struct Observed {
    count: u64,
    documents: Documents,
    hits: BTreeMap<String, BTreeSet<String>>,
    tags: BTreeMap<String, u64>,
}

/// The published view, without publishing anything.
fn published_view(app: &AppState) -> AppState {
    let pinned = |set: Option<usize>| {
        let store = app.store.read().unwrap();
        let layers = &store.indices[DOCS].pinned_layers;
        let before = layers.load(Ordering::Relaxed);
        if let Some(value) = set {
            layers.store(value, Ordering::Relaxed);
        }
        before
    };
    // The observation must not change which layers may be merged.
    let before = pinned(None);
    let view = app.pin_published_view(&[DOCS.to_owned()]).unwrap();
    pinned(Some(before));
    view
}

fn observe_hits(view: &AppState) -> BTreeMap<String, BTreeSet<String>> {
    let mut queries = vec![json!({"match_all": {}})];
    for word in WORDS {
        queries.push(json!({"term": {"body": word}}));
        queries.push(json!({"prefix": {"body": word[..3]}}));
    }
    queries.push(json!({"fuzzy": {"body": {"value": "brave", "fuzziness": 1}}}));
    queries.push(json!({"fuzzy": {"body": {"value": "dekta", "fuzziness": 1}}}));
    queries.push(json!({"match": {"body": "echo alpha"}}));
    for field in 0..3 {
        queries.push(json!({"match": {format!("dyn{field}"): "bravo"}}));
    }
    for tag in TAGS {
        queries.push(json!({"term": {"tag": tag}}));
    }
    queries
        .into_iter()
        .map(|query| (query.to_string(), hits(view, query)))
        .collect()
}

fn observe(app: &AppState) -> Observed {
    let documents = {
        let store = app.store.read().unwrap();
        let data = &store.indices[DOCS];
        // Every query also filters dead documents by the id maps, which would
        // hide a tombstone the index missed.
        assert_eq!(
            data.index.live_doc_count(),
            data.live_count as usize,
            "live documents of the index and of the id maps"
        );
        let ids = data.live_doc_ids().map(|doc_id| {
            let id = data.uid_for_doc_id(doc_id).expect("a live document");
            id.into_owned()
        });
        ids.map(|id| {
            let document = data.published_document(&id).expect("a live document");
            (id, (document.source, document.revision))
        })
        .collect()
    };
    let view = published_view(app);
    Observed {
        count: view.count(DOCS),
        documents,
        hits: observe_hits(&view),
        tags: tag_counts(&view),
    }
}

/// What the write API must answer, one operation at a time.
#[derive(Default)]
struct Model {
    documents: Documents,
    deleted: BTreeMap<String, u64>,
    next_seq_no: u64,
}

impl Model {
    fn revise(&mut self, id: &str) -> DocumentRevision {
        let version = match self.documents.get(id) {
            Some((_, revision)) => revision.version,
            None => self.deleted.get(id).copied().unwrap_or(0),
        } + 1;
        let seq_no = self.next_seq_no;
        self.next_seq_no += 1;
        DocumentRevision { version, seq_no }
    }

    fn put(&mut self, id: &str, source: Value) -> (DocumentWriteOutcome, DocumentRevision) {
        let revision = self.revise(id);
        self.deleted.remove(id);
        let before = self.documents.insert(id.to_owned(), (source, revision));
        let outcome = match before {
            Some(_) => DocumentWriteOutcome::Updated,
            None => DocumentWriteOutcome::Created,
        };
        (outcome, revision)
    }

    fn apply(&mut self, (operation, condition): &Write) -> DocumentWriteResult {
        let (id, update) = match operation {
            DocumentWriteOperation::Index { id, .. }
            | DocumentWriteOperation::Create { id, .. }
            | DocumentWriteOperation::Delete { id, .. } => (id, false),
            DocumentWriteOperation::Update { id, .. } => (id, true),
            DocumentWriteOperation::CreateWithGeneratedId { .. } => unreachable!(),
        };
        let current = self.documents.get(id).cloned();
        let revision = current.as_ref().map(|(_, revision)| *revision);
        let refused = condition.filter(|required| {
            (!update || revision.is_some()) && !required.is_satisfied_by(revision)
        });
        let result = if let Some(required) = refused {
            Err(DocumentWriteError::SequenceConflict {
                required,
                current: revision,
            })
        } else {
            match operation {
                DocumentWriteOperation::Index { source, .. } => Ok(self.put(id, source.clone())),
                DocumentWriteOperation::Create { source, .. } => match revision {
                    Some(DocumentRevision { version, .. }) => {
                        Err(DocumentWriteError::VersionConflict { version })
                    }
                    None => Ok(self.put(id, source.clone())),
                },
                DocumentWriteOperation::Update { change, .. } => match current {
                    Some((Value::Object(mut source), revision)) => {
                        if merge_document_fields(&mut source, change.doc.clone()) {
                            Ok(self.put(id, Value::Object(source)))
                        } else {
                            Ok((DocumentWriteOutcome::Noop, revision))
                        }
                    }
                    Some(_) => unreachable!("sources are objects"),
                    None => match &change.upsert {
                        Some(upsert) => Ok(self.put(id, Value::Object(upsert.clone()))),
                        None => Err(DocumentWriteError::DocumentMissing),
                    },
                },
                DocumentWriteOperation::Delete { .. } => {
                    let revision = self.revise(id);
                    self.deleted.insert(id.clone(), revision.version);
                    let outcome = match self.documents.remove(id) {
                        Some(_) => DocumentWriteOutcome::Deleted,
                        None => DocumentWriteOutcome::NotFound,
                    };
                    Ok((outcome, revision))
                }
                DocumentWriteOperation::CreateWithGeneratedId { .. } => unreachable!(),
            }
        };
        let (index, id) = (DOCS.to_owned(), id.clone());
        match result {
            Ok((outcome, revision)) => DocumentWriteResult::Applied {
                index,
                id,
                outcome,
                revision,
            },
            Err(error) => DocumentWriteResult::Failed { index, id, error },
        }
    }
}

// --- T-diff ---------------------------------------------------------------

const KEYS: usize = 20;

fn random_source(rng: &mut Rng) -> Value {
    let mut source = json!({
        "body": format!("{} {}", rng.pick(&WORDS), rng.pick(&WORDS)),
        "tag": rng.pick(&TAGS),
    });
    if rng.below(12) == 0 {
        source[format!("dyn{}", rng.below(3))] = json!(rng.pick(&WORDS));
    }
    source
}

fn random_batch(rng: &mut Rng, model: &Model) -> Vec<Write> {
    (0..1 + rng.below(6))
        .map(|_| {
            let id = format!("k{}", rng.below(KEYS));
            // Read now, compared when the batch is sequenced.
            let condition = (rng.below(8) == 0).then(|| {
                let known = model.documents.get(&id);
                ConditionalWrite {
                    seq_no: known.map_or(3, |(_, revision)| revision.seq_no as i64),
                    primary_term: 1,
                }
            });
            let operation = match rng.below(100) {
                0..=49 => index_op(&id, random_source(rng)),
                50..=59 => create_op(&id, random_source(rng)),
                60..=79 => {
                    let upsert = (rng.below(2) == 0).then(|| random_source(rng));
                    update_op(&id, json!({"tag": rng.pick(&TAGS)}), upsert)
                }
                _ => delete_op(&id),
            };
            (operation, condition)
        })
        .collect()
}

struct Schedule {
    app: AppState,
    writer: Arc<IndexWriter>,
    serial: AppState,
    model: Model,
    rng: Rng,
    batches: Vec<Option<Batch>>,
    lanes: [Option<Step>; 2],
    /// What the view must answer once every generation below is published.
    cuts: BTreeMap<u64, Observed>,
    scrolls: Vec<(AppState, BTreeMap<String, BTreeSet<String>>)>,
    /// A merge between two of its steps.
    merge: Option<(MergePlan, Option<MergedRun>)>,
    mapped: usize,
    /// How often each kind of step ran.
    ran: BTreeMap<&'static str, usize>,
}

impl Schedule {
    fn new(seed: u64) -> Self {
        let app = new_app();
        // Merges run in the steps below, not in a thread of their own.
        app.set_flush_budget_bytes_override(DOCS, None);
        app.set_merge_fanin_override(DOCS, 2);
        app.set_merge_floor_docs_override(DOCS, 4);
        Self {
            writer: app.writer_of(DOCS).unwrap(),
            app,
            serial: new_app(),
            model: Model::default(),
            rng: Rng(seed),
            batches: (0..4).map(|_| None).collect(),
            lanes: [None, None],
            cuts: BTreeMap::new(),
            scrolls: Vec::new(),
            merge: None,
            mapped: 0,
            ran: BTreeMap::new(),
        }
    }

    fn ran(&mut self, step: &'static str) {
        *self.ran.entry(step).or_default() += 1;
    }

    /// What the serial engine answers after every operation sequenced so far.
    fn expected(&self) -> Observed {
        self.serial.ensure_terms_ready(DOCS);
        let expected = observe(&self.serial);
        assert_eq!(expected.documents, self.model.documents, "serial engine");
        expected
    }

    fn assert_realtime(&self) {
        assert_eq!(self.app.count(DOCS), self.model.documents.len() as u64);
        for key in 0..KEYS {
            let id = format!("k{key}");
            assert_eq!(
                self.app.get_document_with_revision(DOCS, &id),
                self.model.documents.get(&id).cloned(),
                "realtime get {id}"
            );
        }
    }

    fn step_batch(&mut self) {
        let at = self.rng.below(self.batches.len());
        let Some(mut batch) = self.batches[at].take() else {
            let writes = random_batch(&mut self.rng, &self.model);
            self.batches[at] = Some(Batch::prepare(&self.app, writes));
            self.ran("prepare");
            return;
        };
        if batch.sequenced.is_some() {
            // Another batch may hold the slot this one would reuse.
            let slots = Arc::clone(&batch.sequenced.as_ref().unwrap().1.ticket.0);
            let busy = self.rng.below(3).min(writer_slots() - 1);
            let leases: Vec<SlotLease<'_>> = (0..busy).map(|_| slots.lease()).collect();
            batch.insert(&self.app);
            drop(leases);
            self.ran("insert");
            return;
        }
        if batch.try_sequence(&self.app) {
            let answers = batch.answers();
            let model: Vec<_> = batch.writes.iter().map(|w| self.model.apply(w)).collect();
            assert_eq!(answers, model, "answers against the model");
            let serial = self
                .serial
                .apply_conditional_document_writes(batch.writes.clone());
            assert_eq!(answers, serial, "answers against the serial engine");
            self.assert_realtime();
            self.ran("sequence");
        } else {
            self.ran("prepare again");
        }
        self.batches[at] = Some(batch);
    }

    fn step_freeze(&mut self) {
        if self.writer.lock_frozen().entries.len() >= 3 {
            return;
        }
        let through = self.writer.freeze(&mut self.writer.lock_seq());
        if !self.cuts.contains_key(&through) {
            let expected = self.expected();
            self.cuts.insert(through, expected);
        }
        self.ran("freeze");
    }

    fn step_lane(&mut self) {
        let at = self.rng.below(self.lanes.len());
        let step = match self.lanes[at].take() {
            Some(Step::Seal(generation, frozen)) if frozen.slots.lock().tickets > 0 => {
                // The seal would wait for a batch that this thread runs.
                self.lanes[at] = Some(Step::Seal(generation, frozen));
                return;
            }
            Some(step) => step,
            None => {
                self.lanes[at] = self.writer.lock_frozen().take_step();
                return;
            }
        };
        let published = match &step {
            Step::Publish(generation, _) => Some(generation + 1),
            Step::Seal(..) => None,
        };
        self.app.run_step(DOCS, &self.writer, step);
        match published {
            Some(through) => {
                let expected = self.cuts.remove(&through).expect("a recorded cut");
                assert_eq!(observe(&self.app), expected, "published below {through}");
                self.assert_realtime();
                self.ran("publish");
            }
            None => self.ran("seal"),
        }
    }

    /// Plan, build or install a merge. Anything may run between two steps,
    /// other merges included.
    fn step_merge(&mut self) {
        match self.merge.take() {
            None => {
                let store = self.app.store.read().unwrap();
                let plan = store.indices[DOCS].index.plan_merge(MergeScope::All);
                self.merge = plan.unwrap().map(|plan| (plan, None));
            }
            Some((plan, None)) => {
                let merged = plan.build(&AtomicBool::new(false)).unwrap();
                self.merge = Some((plan, Some(merged)));
            }
            Some((plan, Some(merged))) => {
                let before = observe(&self.app);
                let replaced = {
                    let mut store = self.app.publish_lock();
                    let data = store.indices.get_mut(DOCS).unwrap();
                    Arc::make_mut(&mut data.index).install_merge(plan, merged)
                };
                assert_eq!(observe(&self.app), before, "a merge changed the view");
                self.ran(match replaced {
                    Some(_) => "merge",
                    None => "refuse a merge",
                });
            }
        }
    }

    /// Whether a drain on this thread finds nothing to wait for.
    fn may_drain(&self) -> bool {
        let mut batches = self.batches.iter().flatten();
        self.lanes.iter().all(Option::is_none) && batches.all(|batch| batch.sequenced.is_none())
    }

    fn assert_all_published(&self) {
        assert_eq!(observe(&self.app), self.expected(), "everything published");
        self.assert_realtime();
    }

    fn step_read(&mut self) {
        if self.may_drain() {
            self.app.ensure_terms_ready(DOCS);
            self.assert_all_published();
            self.ran("read");
        }
    }

    fn step_refresh(&mut self) {
        if self.may_drain() {
            self.app.refresh_index(DOCS).unwrap();
            self.assert_all_published();
            self.ran("refresh");
        }
    }

    fn step_put_mapping(&mut self) {
        if self.may_drain() {
            let field = FieldMapping::new(FieldType::Keyword, None);
            let fields = [(format!("put{}", self.mapped), field)];
            self.mapped += 1;
            for app in [&self.app, &self.serial] {
                app.merge_field_mappings(DOCS, &fields).unwrap();
            }
            self.assert_all_published();
            self.ran("put mapping");
        }
    }

    fn step_scroll(&mut self) {
        if self.scrolls.len() == 3 {
            let (view, expected) = self.scrolls.remove(0);
            assert_eq!(observe_hits(&view), expected, "a scroll moved");
        }
        let view = self.app.pin_published_view(&[DOCS.to_owned()]).unwrap();
        let expected = observe_hits(&view);
        self.scrolls.push((view, expected));
        self.ran("scroll");
    }

    fn run(mut self, steps: usize) -> BTreeMap<&'static str, usize> {
        for _ in 0..steps {
            match self.rng.below(100) {
                0..=59 => self.step_batch(),
                60..=67 => self.step_freeze(),
                68..=89 => self.step_lane(),
                90..=93 => self.step_read(),
                94..=95 => self.step_refresh(),
                96..=97 => self.step_put_mapping(),
                _ => self.step_scroll(),
            }
            if self.rng.below(4) == 0 {
                self.step_merge();
            }
        }
        while self.batches.iter().any(Option::is_some) {
            for at in 0..self.batches.len() {
                if let Some(mut batch) = self.batches[at].take() {
                    if batch.sequenced.is_none() {
                        batch.sequence(&self.app);
                        for write in &batch.writes {
                            self.model.apply(write);
                        }
                        self.serial
                            .apply_conditional_document_writes(batch.writes.clone());
                    }
                    batch.insert(&self.app);
                }
            }
        }
        while self.lanes.iter().any(Option::is_some) {
            self.step_lane();
        }
        self.app.ensure_terms_ready(DOCS);
        self.assert_all_published();
        for (view, expected) in &self.scrolls {
            assert_eq!(&observe_hits(view), expected, "a scroll moved");
        }
        self.ran
    }
}

fn t_diff(seeds: std::ops::Range<u64>) {
    let mut ran = BTreeMap::<&str, usize>::new();
    for seed in seeds {
        // The seed of a failing schedule is in the captured output.
        println!("schedule {seed}");
        for (step, count) in Schedule::new(seed).run(500) {
            *ran.entry(step).or_default() += count;
        }
    }
    println!("{ran:?}");
    for step in [
        "prepare",
        "prepare again",
        "sequence",
        "insert",
        "freeze",
        "seal",
        "publish",
        "read",
        "refresh",
        "put mapping",
        "scroll",
        "merge",
        "refuse a merge",
    ] {
        assert!(ran.contains_key(step), "no schedule ran {step}");
    }
}

#[test]
fn t_diff_concurrent_schedules_0() {
    t_diff(0..6);
}

#[test]
fn t_diff_concurrent_schedules_1() {
    t_diff(6..12);
}

#[test]
fn t_diff_concurrent_schedules_2() {
    t_diff(12..18);
}

#[test]
fn t_diff_concurrent_schedules_3() {
    t_diff(18..24);
}

// --- T-pause --------------------------------------------------------------

/// Holds the background lane at one pause point, once.
struct Pause {
    reached: mpsc::Receiver<()>,
    resume: mpsc::Sender<()>,
}

fn paused_app(at: PausePoint) -> (AppState, Pause) {
    pause_app(AppState::default(), at)
}

fn pause_app(app: AppState, at: PausePoint) -> (AppState, Pause) {
    let (reach, reached) = mpsc::channel();
    let (resume, resumed) = mpsc::channel();
    let once = Mutex::new(Some((reach, resumed)));
    let hook = move |point| {
        if point == at {
            let hold = once.lock().unwrap().take();
            if let Some((reach, resumed)) = hold {
                reach.send(()).unwrap();
                resumed.recv().unwrap();
            }
        }
    };
    let app = AppState {
        on_pause_point: Some(Arc::new(hook)),
        ..app
    };
    create_docs(&app);
    (app, Pause { reached, resume })
}

fn old_version(id: &str) -> DocumentWriteOperation {
    index_op(id, json!({"body": format!("alpha {id}"), "tag": "red"}))
}

fn new_version(id: &str) -> DocumentWriteOperation {
    index_op(id, json!({"body": format!("bravo {id}"), "tag": "blue"}))
}

/// `over` is overwritten, `gone` deleted, `back` deleted and written again.
fn change_old_versions(app: &AppState) {
    let results = app.apply_document_writes(vec![
        new_version("over"),
        delete_op("gone"),
        delete_op("back"),
        new_version("back"),
    ]);
    let versions: Vec<u64> = results
        .iter()
        .map(|result| match result {
            DocumentWriteResult::Applied { revision, .. } => revision.version,
            DocumentWriteResult::Failed { .. } => panic!("{result:?}"),
        })
        .collect();
    assert_eq!(versions, [2, 2, 2, 3]);
}

const OLD_IDS: [&str; 4] = ["over", "gone", "back", "kept"];

fn assert_changed_realtime(app: &AppState) {
    assert_eq!(app.count(DOCS), 3);
    assert_eq!(app.get_document(DOCS, "gone"), None);
    for (id, tag, version) in [("over", "blue", 2), ("back", "blue", 3), ("kept", "red", 1)] {
        let (source, revision) = app.get_document_with_revision(DOCS, id).unwrap();
        assert_eq!(
            (source["tag"].as_str(), revision.version),
            (Some(tag), version)
        );
    }
}

/// No query resurrects an old version, whatever engine path serves it.
fn assert_changed_published(app: &AppState) {
    observe(app);
    let set = |ids: &[&str]| ids.iter().map(|&id| id.to_owned()).collect::<BTreeSet<_>>();
    let (old, new) = (set(&["kept"]), set(&["back", "over"]));
    for (field, before, after) in [("body", "alpha", "bravo"), ("tag", "red", "blue")] {
        assert_eq!(hits(app, json!({"term": {field: before}})), old);
        assert_eq!(hits(app, json!({"term": {field: after}})), new);
    }
    assert_eq!(hits(app, json!({"prefix": {"body": "alp"}})), old);
    assert_eq!(hits(app, json!({"prefix": {"body": "bra"}})), new);
    for (value, expected) in [("alpja", &old), ("bravi", &new)] {
        let query = json!({"fuzzy": {"body": {"value": value, "fuzziness": 1}}});
        assert_eq!(&hits(app, query), expected);
    }
    assert_eq!(
        hits(app, json!({"match_all": {}})),
        set(&["back", "kept", "over"])
    );
    let counts = BTreeMap::from([("blue".to_owned(), 2), ("red".to_owned(), 1)]);
    assert_eq!(tag_counts(app), counts);
    assert_changed_realtime(app);
}

fn assert_changed_after_every_fold(app: &AppState) {
    app.ensure_terms_ready(DOCS);
    assert_changed_published(app);
    app.refresh_index(DOCS).unwrap();
    assert_changed_published(app);
}

/// T-pause (a): the old version is in another slot of the same generation.
#[test]
fn t_pause_old_version_in_another_slot() {
    let app = new_app();
    let writer = app.writer_of(DOCS).unwrap();
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    let slots = {
        let seq = writer.lock_seq();
        Arc::clone(&seq.active.as_ref().unwrap().slots)
    };
    {
        let _first = slots.lease();
        change_old_versions(&app);
    }
    assert_eq!(slots.lock().created, 2, "the changes went to another slot");
    assert_changed_realtime(&app);
    assert_changed_after_every_fold(&app);
}

/// The old versions are in a generation held at `at` by the lane; `back` is
/// written a last time while it is held.
fn t_pause_background(at: PausePoint) {
    let (app, pause) = paused_app(at);
    let writer = app.writer_of(DOCS).unwrap();
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    writer.freeze(&mut writer.lock_seq());
    app.start_lane(DOCS, &writer);
    pause.reached.recv().unwrap();

    // Writes and realtime reads go on while the lane is held.
    change_old_versions(&app);
    assert_changed_realtime(&app);
    assert!(hits(&published_view(&app), json!({"match_all": {}})).is_empty());
    // A search waits for the lane, and sees the writes made before it.
    let searcher = std::thread::spawn({
        let app = app.clone();
        move || assert_changed_after_every_fold(&app)
    });
    pause.resume.send(()).unwrap();
    searcher.join().unwrap();
    assert_changed_after_every_fold(&app);
}

/// The seal and the fold work beside everybody else: neither the store nor the
/// sequencer is held before, nor once their result is ready to install.
#[test]
fn the_seal_and_the_fold_hold_no_lock_while_they_work() {
    for at in [
        PausePoint::Seal,
        PausePoint::Publish,
        PausePoint::FoldInstall,
    ] {
        let (app, pause) = paused_app(at);
        let writer = app.writer_of(DOCS).unwrap();
        app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
        let lane = std::thread::spawn({
            let (app, writer) = (app.clone(), Arc::clone(&writer));
            move || {
                publish_only(&app);
                app.run_folds(DOCS, &writer, true).unwrap();
            }
        });
        pause.reached.recv().unwrap();
        assert!(app.store.try_write().is_ok(), "{at:?} holds the store");
        assert!(writer.seq.try_lock().is_ok(), "{at:?} holds the sequencer");
        change_old_versions(&app);
        assert_changed_realtime(&app);
        pause.resume.send(()).unwrap();
        lane.join().unwrap();
        assert_changed_after_every_fold(&app);
    }
}

/// The rotation reserves what the next generation needs, so that no write of a
/// steady load waits for a map that grows under the sequencer.
#[test]
fn a_rotation_leaves_room_for_the_next_generation() {
    const DOCUMENTS: usize = 2_000;
    let app = new_app();
    let writer = app.writer_of(DOCS).unwrap();
    let room = || {
        let seq = writer.lock_seq();
        let active = seq.active.as_ref().unwrap();
        (active.builder.room(), active.ops.capacity())
    };
    app.apply_document_writes(numbered(0..DOCUMENTS));
    publish_only(&app);
    let reserved = room();
    assert!(reserved.0.iter().all(|&room| room >= DOCUMENTS));
    assert!(reserved.1 >= DOCUMENTS);
    // Overwrites and new documents alike.
    app.apply_document_writes(numbered(DOCUMENTS / 2..DOCUMENTS / 2 + DOCUMENTS));
    assert_eq!(room(), reserved, "the generation grew");
    app.ensure_terms_ready(DOCS);
    assert_eq!(app.count(DOCS) as usize, DOCUMENTS / 2 + DOCUMENTS);
    let all = hits(&app, json!({"match_all": {}}));
    assert_eq!(all.len(), DOCUMENTS / 2 + DOCUMENTS);
}

/// Documents that die in any order, those of older generations mixed with
/// those of the same one, disappear with the publish that shows the new ones.
#[test]
fn deaths_in_any_order_are_published_together() {
    const IDS: usize = 40;
    let app = new_app();
    let write = |id: usize, tag: &str| {
        let source = json!({"body": "alpha", "tag": tag});
        index_op(&format!("n{id}"), source)
    };
    let dead = || app.store.read().unwrap().indices[DOCS].dead.count();
    app.apply_document_writes((0..IDS).map(|id| write(id, "red")).collect());
    publish_only(&app);
    assert_eq!(dead(), 0);

    // Each document dies newest first; every other one dies twice.
    let twice = (0..IDS).rev().step_by(2).map(|id| write(id, "grey"));
    let writes = twice.chain((0..IDS).rev().map(|id| write(id, "blue")));
    app.apply_document_writes(writes.collect());
    app.apply_document_writes(vec![delete_op("n7"), delete_op("n30")]);
    let before = published_view(&app);
    assert_eq!(tag_counts(&before), BTreeMap::from([("red".into(), 40)]));

    publish_only(&app);
    assert_eq!(dead(), IDS + IDS / 2 + 2);
    let blue = BTreeMap::from([("blue".to_owned(), 38)]);
    assert_eq!(tag_counts(&app), blue);
    assert_eq!(
        hits(&app, json!({"term": {"body": "alpha"}})).len(),
        IDS - 2
    );
    assert_eq!(tag_counts(&before), BTreeMap::from([("red".into(), 40)]));
    app.refresh_index(DOCS).unwrap();
    assert_eq!(dead(), 0);
    assert_eq!(tag_counts(&app), blue);
}

/// T-pause (b): the old version is in a frozen generation nobody sealed yet.
#[test]
fn t_pause_old_version_frozen_and_unsealed() {
    t_pause_background(PausePoint::Seal);
}

/// T-pause (c): the old version is sealed and not published yet.
#[test]
fn t_pause_old_version_sealed_and_unpublished() {
    t_pause_background(PausePoint::Publish);
}

/// Publish what is pending, and nothing else: no merge runs on this thread.
fn publish_only(app: &AppState) {
    let writer = app.writer_of(DOCS).unwrap();
    let through = writer.freeze(&mut writer.lock_seq());
    app.drain_through(DOCS, &writer, through).unwrap();
}

fn segments(app: &AppState) -> usize {
    app.index_segment_count(DOCS)
}

/// Live and dead documents each word of the bodies has postings for.
fn body_frequencies(app: &AppState) -> BTreeMap<String, u64> {
    let store = app.store.read().unwrap();
    let frequencies = store.indices[DOCS].index.term_doc_freqs("body");
    frequencies.expect("a field").into_iter().collect()
}

/// The old versions in two segments, whose merge is held at `at`.
fn app_with_paused_merge(at: PausePoint) -> (AppState, Pause) {
    pause_merge(AppState::default(), at)
}

fn pause_merge(app: AppState, at: PausePoint) -> (AppState, Pause) {
    let (app, pause) = pause_app(app, at);
    for ids in OLD_IDS.chunks(2) {
        app.apply_document_writes(ids.iter().copied().map(old_version).collect());
        publish_only(&app);
    }
    pause.reached.recv().unwrap();
    assert_eq!(segments(&app), 2);
    (app, pause)
}

const MERGES_END: Duration = Duration::from_secs(30);

#[test]
fn forcemerge_lanes_drain_small_work_and_retry_a_cancelled_build() {
    let (app, pause) = paused_app(PausePoint::MergeBuild);
    app.set_merge_fanin_override(DOCS, 0);
    app.set_merge_floor_docs_override(DOCS, 0);
    for id in ["over", "gone"] {
        app.apply_document_writes(vec![old_version(id)]);
        publish_only(&app);
    }
    assert_eq!(segments(&app), 2);
    let writer = app.writer_of(DOCS).unwrap();
    let small_turn = writer.small_merges.turn(true).unwrap();
    let background = {
        let app = app.clone();
        std::thread::spawn(move || app.force_merge(DOCS, ForceMergeMode::OneSegment))
    };
    let deadline = Instant::now() + MERGES_END;
    while writer.merges.is_idle() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    let reached_early = pause.reached.try_recv().is_ok();
    drop(small_turn);
    if !reached_early {
        pause.reached.recv_timeout(MERGES_END).unwrap();
    }
    writer.merges.cancel();
    pause.resume.send(()).unwrap();
    background.join().unwrap().unwrap();
    assert!(
        !reached_early,
        "the full build must wait for the small lane"
    );
    assert_eq!(segments(&app), 1);
}

#[test]
fn forcemerge_lanes_retry_after_commit_in_both_merge_modes() {
    for mode in [ForceMergeMode::OneSegment, ForceMergeMode::Policy] {
        let (app, pause) = paused_app(PausePoint::MergeBuild);
        app.set_merge_fanin_override(DOCS, 0);
        app.set_merge_floor_docs_override(DOCS, 0);
        for id in ["over", "gone"] {
            app.apply_document_writes(vec![old_version(id)]);
            app.refresh_index(DOCS).unwrap();
        }
        assert_eq!(segments(&app), 2);
        if mode == ForceMergeMode::Policy {
            app.set_merge_fanin_override(DOCS, 2);
        }
        let writer = app.writer_of(DOCS).unwrap();
        std::thread::scope(|scope| {
            let merge = scope.spawn(|| app.force_merge(DOCS, mode));
            pause.reached.recv_timeout(MERGES_END).unwrap();
            let commit = scope.spawn(|| drop(app.settle_for_commit(DOCS).unwrap()));
            let deadline = Instant::now() + MERGES_END;
            while !writer.merges.cancel_flag().load(Ordering::Relaxed) && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
            }
            let cancelled = writer.merges.cancel_flag().load(Ordering::Relaxed);
            pause.resume.send(()).unwrap();
            commit.join().unwrap();
            merge.join().unwrap().unwrap();
            assert!(cancelled, "commit interrupted the first build");
        });
        assert_eq!(segments(&app), 1);
    }
}

/// T-pause (d): the old versions are in the segments being merged. They die
/// before the merge is built, or before it is installed.
#[test]
fn t_pause_old_version_in_a_merging_run() {
    for at in [PausePoint::MergeBuild, PausePoint::MergeInstall] {
        let (app, pause) = app_with_paused_merge(at);
        let scroll = published_view(&app);
        let pinned = observe_hits(&scroll);

        change_old_versions(&app);
        assert_changed_realtime(&app);
        publish_only(&app);
        assert_changed_published(&app);

        pause.resume.send(()).unwrap();
        assert!(app.wait_for_merges(DOCS, MERGES_END));
        assert_eq!(segments(&app), 1, "merged");
        assert_changed_published(&app);
        // The scroll still reads the segments the merge replaced.
        assert_eq!(observe_hits(&scroll), pinned);

        app.expunge_deletes(DOCS).unwrap();
        assert_changed_published(&app);
        assert_changed_after_every_fold(&app);
        assert_eq!(observe_hits(&scroll), pinned);
    }
}

/// A commit that owns the index, as a snapshot or the creation of an index
/// that exists, interrupts the merge it has waited for long enough, and the
/// merge is done again afterwards. The next version of a document that died in the
/// meantime is not lost either.
#[test]
fn a_commit_interrupts_a_long_merge() {
    let (app, pause) = app_with_paused_merge(PausePoint::MergeBuild);
    let writer = app.writer_of(DOCS).unwrap();
    change_old_versions(&app);
    publish_only(&app);
    std::thread::scope(|scope| {
        let commit = scope.spawn(|| create_docs(&app));
        while !writer.merges.cancel_flag().load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(5));
        }
        // The merge is still in the way: writes are not.
        app.apply_document_writes(vec![old_version("late")]);
        pause.resume.send(()).unwrap();
        commit.join().unwrap();
    });
    app.apply_document_writes(vec![delete_op("late")]);
    assert!(app.wait_for_merges(DOCS, MERGES_END));
    assert_changed_after_every_fold(&app);
    assert_eq!(segments(&app), 1);
}

/// A `_refresh` neither waits for a long merge nor interrupts it, and what it
/// commits is whole.
#[test]
fn a_refresh_completes_beside_a_long_merge() {
    for at in [PausePoint::MergeBuild, PausePoint::MergeInstall] {
        let dir = DataRoot::new();
        let (app, pause) = pause_merge(dir.open(), at);
        let writer = app.writer_of(DOCS).unwrap();
        change_old_versions(&app);
        app.refresh_index(DOCS).unwrap();
        assert!(!writer.merges.cancel_flag().load(Ordering::Relaxed));
        assert_changed_published(&app);
        app.apply_document_writes(vec![old_version("late")]);
        app.refresh_index(DOCS).unwrap();
        assert_eq!(app.count(DOCS), 4);
        assert!(!writer.merges.is_idle());
        assert_eq!(observe(&crash_image(&dir).open()), observe(&app));
        app.apply_document_writes(vec![delete_op("late")]);
        pause.resume.send(()).unwrap();
        assert!(app.wait_for_merges(DOCS, MERGES_END));
        assert_changed_after_every_fold(&app);
        assert!(app.wait_for_merges(DOCS, MERGES_END));
        assert_eq!(segments(&app), 1);
        app.expunge_deletes(DOCS).unwrap();
        assert_eq!(body_frequencies(&app)["alpha"], 1);
        app.refresh_index(DOCS).unwrap();
        let last = observe(&app);
        drop((writer, app));
        assert_eq!(observe(&dir.open()), last);
    }
}

/// A commit that owns the index does not wait for ever for a merge it
/// interrupted, nor interrupts the same one for ever: it goes on beside it. The
/// deaths it writes in the segments being merged are found by the install.
#[test]
fn a_commit_goes_on_beside_a_merge() {
    let commit_beside = |exhausted: bool| {
        let dir = DataRoot::new();
        let (app, pause) = pause_merge(dir.open(), PausePoint::MergeInstall);
        let writer = app.writer_of(DOCS).unwrap();
        if exhausted {
            writer.merges.exhaust_cancels();
        }
        change_old_versions(&app);
        create_docs(&app);
        let interrupted = writer.merges.cancel_flag().load(Ordering::Relaxed);
        assert_eq!(interrupted, !exhausted);
        let sizes = {
            let store = app.store.read().unwrap();
            store.indices[DOCS].index.sealed_segment_sizes()
        };
        let dead: u32 = sizes[..2].iter().map(|(_, dead)| dead).sum();
        assert_eq!(dead, 3, "in the segments: {sizes:?}");
        assert_changed_published(&app);
        let committed = observe(&app);

        pause.resume.send(()).unwrap();
        assert!(app.wait_for_merges(DOCS, MERGES_END));
        assert_eq!(segments(&app), 1);
        assert_eq!(observe(&app), committed);
        app.expunge_deletes(DOCS).unwrap();
        assert_eq!(body_frequencies(&app)["alpha"], 1);
        assert_changed_after_every_fold(&app);
        drop((writer, app));
        assert_eq!(observe(&dir.open()), committed);
    };
    std::thread::scope(|scope| {
        scope.spawn(|| commit_beside(true));
        scope.spawn(|| commit_beside(false));
    });
}

/// Publishes make merges due while a commit holds the lane: they are done once
/// it lets go, though nothing else is published. A direct publish that finds a
/// generation taken merges nothing.
#[test]
fn merges_due_during_a_commit_are_done_after_it() {
    let app = new_app();
    let writer = app.writer_of(DOCS).unwrap();
    let hold = app.settle_for_commit(DOCS).unwrap();
    for id in ["over", "gone"] {
        app.apply_document_writes(vec![old_version(id)]);
        publish_only(&app);
    }
    assert_eq!(segments(&app), 2);

    app.apply_document_writes(vec![old_version("back")]);
    writer.freeze(&mut writer.lock_seq());
    let step = writer.lock_frozen().take_step().unwrap();
    {
        let mut store = app.store.write().unwrap();
        let data = store.indices.get_mut(DOCS).unwrap();
        assert!(matches!(data.publish_pending(), Err(RefreshError::Busy)));
    }
    assert_eq!(segments(&app), 2, "left alone");
    app.run_step(DOCS, &writer, step);
    publish_only(&app);
    assert_eq!(segments(&app), 3);

    // The threads these publishes started found the lane held.
    let deadline = Instant::now() + MERGES_END;
    assert!(writer.merges.wait_idle(deadline));
    assert_eq!(segments(&app), 3);
    drop(hold);
    while segments(&app) > 1 {
        assert!(Instant::now() < deadline, "nobody merges");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// An expunge whose install a rebuild refuses starts again: the segments of
/// the new layout are not skipped.
#[test]
fn an_expunge_overtaken_by_a_rebuild_starts_again() {
    let (app, pause) = paused_app(PausePoint::MergeInstall);
    app.set_merge_fanin_override(DOCS, 1);
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    publish_only(&app);
    app.apply_document_writes(vec![delete_op("gone")]);
    std::thread::scope(|scope| {
        let expunge = scope.spawn(|| app.expunge_deletes(DOCS));
        pause.reached.recv().unwrap();
        let field = FieldMapping::new(FieldType::Keyword, None);
        app.merge_field_mappings(DOCS, &[("late".to_owned(), field)])
            .unwrap();
        app.apply_document_writes(vec![delete_op("kept"), old_version("late")]);
        publish_only(&app);
        assert_eq!(body_frequencies(&app)["alpha"], 4);
        pause.resume.send(()).unwrap();
        expunge.join().unwrap().unwrap();
    });
    assert_eq!(body_frequencies(&app)["alpha"], 3);
    assert_eq!(app.count(DOCS), 3);
}

/// A merge planned before a rebuild of the index is dropped.
#[test]
fn a_rebuild_refuses_the_merge_it_overtakes() {
    let (app, pause) = app_with_paused_merge(PausePoint::MergeInstall);
    let field = FieldMapping::new(FieldType::Keyword, None);
    app.merge_field_mappings(DOCS, &[("late".to_owned(), field)])
        .unwrap();
    let before = observe(&app);
    pause.resume.send(()).unwrap();
    assert!(app.wait_for_merges(DOCS, MERGES_END));
    assert_eq!(observe(&app), before);
    change_old_versions(&app);
    assert_changed_after_every_fold(&app);
}

/// Forward maps and published id layers.
fn id_maps(app: &AppState) -> (usize, usize) {
    let (tiers, layers, _) = app.id_map_shape(DOCS).unwrap();
    (tiers, layers)
}

/// T-pause (e): the old versions are in the layer being folded. They die once
/// their slots and their forward map are built.
#[test]
fn t_pause_old_version_in_a_folding_layer() {
    for commit in [false, true] {
        let (app, pause) = paused_app(PausePoint::FoldInstall);
        let writer = app.writer_of(DOCS).unwrap();
        app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
        publish_only(&app);
        std::thread::scope(|scope| {
            let fold = scope.spawn(|| match commit {
                true => app.refresh_index(DOCS),
                false => app.run_folds(DOCS, &writer, true),
            });
            pause.reached.recv().unwrap();
            assert_eq!(id_maps(&app), (0, 1));
            let scroll = published_view(&app);
            let pinned = observe_hits(&scroll);

            change_old_versions(&app);
            assert_changed_realtime(&app);
            publish_only(&app);
            assert_eq!(id_maps(&app), (0, 2), "the pinned layer stays apart");
            assert_changed_published(&app);

            pause.resume.send(()).unwrap();
            fold.join().unwrap().unwrap();
            let after = if commit { (1, 0) } else { (1, 1) };
            assert_eq!(id_maps(&app), after);
            assert_changed_published(&app);
            assert_eq!(observe_hits(&scroll), pinned);

            // The deletes reach a tier of their own, then none.
            app.run_folds(DOCS, &writer, true).unwrap();
            assert_changed_published(&app);
            assert_changed_after_every_fold(&app);
            assert_eq!(id_maps(&app), (1, 0));
            assert_eq!(observe_hits(&scroll), pinned);
        });
    }
}

/// A fold overtaken by an operation that folds everything itself is dropped,
/// and the writer does not go back to the base it would have left.
#[test]
fn a_rebuild_refuses_the_fold_it_overtakes() {
    let (app, pause) = paused_app(PausePoint::FoldInstall);
    let writer = app.writer_of(DOCS).unwrap();
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    publish_only(&app);
    std::thread::scope(|scope| {
        let fold = scope.spawn(|| app.run_folds(DOCS, &writer, true));
        pause.reached.recv().unwrap();
        let field = FieldMapping::new(FieldType::Keyword, None);
        app.merge_field_mappings(DOCS, &[("late".to_owned(), field)])
            .unwrap();
        change_old_versions(&app);
        pause.resume.send(()).unwrap();
        fold.join().unwrap().unwrap();
    });
    assert_changed_realtime(&app);
    assert_changed_after_every_fold(&app);
}

/// A fold that is given up, whatever the reason, lets publishes join its
/// layers again.
#[test]
fn a_fold_given_up_releases_its_layers() {
    let app = new_app();
    let publish = |id: &str| {
        app.apply_document_writes(vec![old_version(id)]);
        publish_only(&app);
        id_maps(&app)
    };
    assert_eq!(publish("over"), (0, 1));
    let plan = app.store.read().unwrap().indices[DOCS].plan_fold();
    assert_eq!(publish("gone"), (0, 2), "the pinned layer stays apart");
    assert_eq!(publish("back"), (0, 2));
    drop(plan.expect("a layer to fold"));
    assert_eq!(publish("kept"), (0, 1));
    change_old_versions(&app);
    assert_changed_after_every_fold(&app);
}

/// Two folds in progress. Every plan starts at the oldest layer, so once one is
/// installed the other is refused: it needs no pin any more.
#[test]
fn a_fold_installed_rules_the_others_out() {
    use crate::state::fold_lane::Effort;
    let never = AtomicBool::new(false);
    for newest_first in [false, true] {
        let app = new_app();
        let mut plans = ["over", "gone"].map(|id| {
            app.apply_document_writes(vec![old_version(id)]);
            publish_only(&app);
            let plan = app.store.read().unwrap().indices[DOCS].plan_fold();
            plan.expect("a layer to fold")
        });
        assert_eq!(id_maps(&app), (0, 2));
        if newest_first {
            plans.reverse();
        }
        let folded = plans
            .each_ref()
            .map(|plan| plan.build(&never, Effort::Commit).unwrap());
        let mut store = app.store.write().unwrap();
        let data = store.indices.get_mut(DOCS).unwrap();
        let plans = plans.iter().zip(folded);
        let installed: Vec<_> = plans
            .map(|(plan, folded)| data.install_fold(plan, folded))
            .collect();
        assert_eq!(installed, [true, false], "{newest_first}");
    }
}

/// The old versions are in the forward maps the lane is merging. They die, and
/// two come back, before the merge is installed.
#[test]
fn t_pause_old_version_in_a_merging_forward_map() {
    const TIERS: usize = 8;
    let (app, pause) = paused_app(PausePoint::TierInstall);
    app.set_densify_budget_docs_override(DOCS, Some(1));
    let fillers = |round: usize| (0..70).map(move |n| format!("filler{round}x{n}"));
    for round in 0..TIERS {
        let mut writes: Vec<_> = fillers(round).map(|id| old_version(&id)).collect();
        if round == TIERS / 2 {
            writes.extend(OLD_IDS.map(old_version));
        }
        app.apply_document_writes(writes);
        app.ensure_terms_ready(DOCS);
    }
    pause.reached.recv().unwrap();
    assert_eq!(id_maps(&app), (TIERS, 0));
    let scroll = published_view(&app);
    let pinned = observe_hits(&scroll);

    let deletes = (0..TIERS).flat_map(fillers).map(|id| delete_op(&id));
    app.apply_document_writes(deletes.collect());
    change_old_versions(&app);
    assert_changed_realtime(&app);
    app.ensure_terms_ready(DOCS);
    assert_eq!(id_maps(&app), (TIERS + 1, 0));
    assert_changed_published(&app);

    pause.resume.send(()).unwrap();
    assert!(app.wait_for_lanes(DOCS, MERGES_END));
    assert_eq!(id_maps(&app), (2, 0));
    assert_changed_published(&app);
    assert_eq!(observe_hits(&scroll), pinned);
    assert_changed_after_every_fold(&app);
}

/// Folds that each leave a forward map: the lane keeps their number low, and
/// every `_id` resolves to its last state, through the published view and
/// through the writer.
#[test]
fn forward_maps_merge_in_the_background() {
    const ROUNDS: usize = 60;
    const IDS: usize = 90;
    let app = new_app();
    app.set_densify_budget_docs_override(DOCS, Some(1));
    let mut live = BTreeMap::new();
    for round in 0..ROUNDS {
        let mut writes = Vec::new();
        for n in 0..IDS {
            // One id in three comes back every round, dead or alive.
            let id = match n % 3 {
                0 => format!("shared{n}"),
                _ => format!("own{round}x{n}"),
            };
            if n % 3 == 0 && (n + round) % 5 == 0 {
                writes.push(delete_op(&id));
                live.remove(&id);
            } else {
                writes.push(index_op(
                    &id,
                    json!({"body": "alpha", "tag": "red", "n": round}),
                ));
                live.insert(id, round);
            }
        }
        app.apply_document_writes(writes);
        app.ensure_terms_ready(DOCS);
        assert_eq!(id_maps(&app).1, 0, "folded by the publish");
    }
    assert!(app.wait_for_lanes(DOCS, MERGES_END));
    let (tiers, _) = id_maps(&app);
    assert!((2..=16).contains(&tiers), "{tiers} forward maps");
    let check = |app: &AppState| {
        assert_eq!(app.count(DOCS), live.len() as u64);
        for n in (0..IDS).step_by(3) {
            let id = format!("shared{n}");
            let found = app
                .get_document(DOCS, &id)
                .map(|source| source["n"].clone());
            assert_eq!(found, live.get(&id).map(|round| json!(round)), "{id}");
        }
        assert_eq!(app.get_document(DOCS, "own0x1").unwrap()["n"], 0);
        assert_eq!(app.get_document(DOCS, "own0x0"), None);
    };
    check(&app);
    // With a write pending, the writer answers from its own base.
    app.apply_document_writes(vec![index_op("shared0", json!({"body": "alpha", "n": 0}))]);
    app.apply_document_writes(vec![match live.get("shared0") {
        Some(round) => index_op(
            "shared0",
            json!({"body": "alpha", "tag": "red", "n": round}),
        ),
        None => delete_op("shared0"),
    }]);
    check(&app);
    app.refresh_index(DOCS).unwrap();
    check(&app);
}

/// Publishes go on, and leave few segments, behind a merge that takes long.
#[test]
fn small_segments_collapse_behind_a_long_merge() {
    let (app, pause) = paused_app(PausePoint::MergeBuild);
    app.set_merge_fanin_override(DOCS, 2);
    for half in 0..2 {
        let writes = (0..3_000).map(|n| index_op(&format!("{half}x{n}"), json!({"tag": "red"})));
        app.apply_document_writes(writes.collect());
        publish_only(&app);
    }
    pause.reached.recv().unwrap();
    for n in 0..60 {
        app.apply_document_writes(vec![index_op(&format!("small{n}"), json!({"tag": "blue"}))]);
        assert_eq!(hits(&app, json!({"term": {"tag": "blue"}})).len(), n + 1);
        assert!(segments(&app) <= 4, "{} segments", segments(&app));
    }
    pause.resume.send(()).unwrap();
    assert!(app.wait_for_merges(DOCS, MERGES_END));
    assert_eq!(app.count(DOCS), 6_060);
    assert_eq!(hits(&app, json!({"term": {"tag": "blue"}})).len(), 60);
    assert_eq!(tag_counts(&app)["red"], 6_000);
}

/// A merge fails on the background lane: its inputs stay, searches and writes
/// go on, no commit succeeds until a retry does.
#[test]
fn a_failed_background_merge_keeps_its_inputs_and_blocks_commits() {
    let _own_files = surch_index::postings::OwnFiles::new();
    let dir = DataRoot::new();
    let (app, pause) = pause_app(dir.open(), PausePoint::MergeBuild);
    app.set_postings_disk_enabled(DOCS, true);
    app.refresh_index(DOCS).unwrap();
    let manifest = dir.0.join(format!("indices/i-{DOCS}/MANIFEST"));
    let committed = std::fs::read(&manifest).unwrap();
    for ids in OLD_IDS.chunks(2) {
        app.apply_document_writes(ids.iter().copied().map(old_version).collect());
        publish_only(&app);
    }
    pause.reached.recv().unwrap();
    // The spill file of the first segment, by another name.
    let spill = {
        let scratch = dir.0.join("scratch");
        std::fs::create_dir_all(&scratch).unwrap();
        let store = app.store.read().unwrap();
        let index = &store.indices[DOCS].index;
        let persisted = index.persist_segments(&scratch, &Default::default(), &mut 1);
        let (entries, _) = persisted.unwrap();
        let mut spills = entries.iter().filter_map(|entry| entry.postings.as_ref());
        scratch.join(&spills.next().expect("postings on disk").name)
    };
    let intact = std::fs::read(&spill).unwrap();
    std::fs::write(&spill, []).unwrap();
    pause.resume.send(()).unwrap();
    assert!(!app.wait_for_merges(DOCS, MERGES_END), "not settled");
    assert!(!app.wait_for_lanes(DOCS, MERGES_END), "not settled");
    assert_eq!(segments(&app), 2, "the inputs stay");

    assert!(matches!(
        app.refresh_index(DOCS),
        Err(RefreshError::Merge(MergeError::Postings { .. }))
    ));
    assert_eq!(std::fs::read(&manifest).unwrap(), committed);
    change_old_versions(&app);
    assert_changed_realtime(&app);
    app.ensure_terms_ready(DOCS);
    assert_eq!(app.count(DOCS), 3);

    std::fs::write(&spill, intact).unwrap();
    {
        let mut store = app.publish_lock();
        let data = store.indices.get_mut(DOCS).unwrap();
        Arc::make_mut(&mut data.index).retry_merge_now();
    }
    assert_changed_after_every_fold(&app);
    assert!(app.wait_for_merges(DOCS, MERGES_END));
    assert_changed_published(&app);
    drop(app);
    assert_changed_published(&dir.open());
}

/// T-crash with a lane in flight: whatever the lane was doing, what is on disk
/// is the last commit.
#[test]
fn t_crash_with_a_lane_in_flight_reopens_the_last_commit() {
    for at in [
        PausePoint::Seal,
        PausePoint::Publish,
        PausePoint::MergeBuild,
        PausePoint::MergeInstall,
        PausePoint::FoldInstall,
    ] {
        let dir = DataRoot::new();
        let committed = {
            let app = dir.open();
            create_docs(&app);
            app.set_postings_disk_enabled(DOCS, true);
            app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
            change_old_versions(&app);
            app.refresh_index(DOCS).unwrap();
            observe(&app)
        };
        let (app, pause) = pause_app(dir.open(), at);
        assert_eq!(observe(&app), committed);
        app.set_postings_disk_enabled(DOCS, true);
        app.set_densify_budget_docs_override(DOCS, Some(1));
        let writer = app.writer_of(DOCS).unwrap();
        for ids in [["over", "new"], ["gone", "back"]] {
            let mut writes: Vec<_> = ids.map(old_version).to_vec();
            writes.push(delete_op("kept"));
            app.apply_document_writes(writes);
            writer.freeze(&mut writer.lock_seq());
            app.start_lane(DOCS, &writer);
        }
        pause.reached.recv().unwrap();
        let crashed = crash_image(&dir);
        assert_eq!(observe(&crashed.open()), committed, "{at:?}");

        // Without the crash, everything written is there after a commit.
        pause.resume.send(()).unwrap();
        app.refresh_index(DOCS).unwrap();
        assert!(app.wait_for_lanes(DOCS, MERGES_END));
        let last = observe(&app);
        assert_eq!(app.count(DOCS), 4);
        assert_eq!(app.get_document(DOCS, "kept"), None);
        drop((writer, app));
        assert_eq!(observe(&dir.open()), last, "{at:?}");
    }
}

// --- Commits while the lane is busy ----------------------------------------

/// A data directory, removed with the test.
struct DataRoot(std::path::PathBuf);

impl DataRoot {
    fn new() -> Self {
        Self(std::env::temp_dir().join(uuid::Uuid::new_v4().to_string()))
    }

    /// The state that had the directory before gave it back when it was
    /// dropped, whatever was in progress.
    fn open(&self) -> AppState {
        AppState::open_with_data_dir(&self.0).unwrap()
    }
}

impl Drop for DataRoot {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A persistent index whose old versions the lane holds at `at`, and whose
/// new versions are in the generation being written.
fn persistent_app_with_busy_lane(root: &DataRoot, at: PausePoint) -> (AppState, Pause) {
    let (app, pause) = pause_app(root.open(), at);
    let writer = app.writer_of(DOCS).unwrap();
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    writer.freeze(&mut writer.lock_seq());
    app.start_lane(DOCS, &writer);
    pause.reached.recv().unwrap();
    change_old_versions(&app);
    (app, pause)
}

/// Creating an index that exists commits it, which must wait for the
/// generation the lane holds instead of taking it.
fn create_existing_index_with_busy_lane(at: PausePoint) {
    let root = DataRoot::new();
    let (app, pause) = persistent_app_with_busy_lane(&root, at);
    let creator = std::thread::spawn({
        let app = app.clone();
        move || create_docs(&app)
    });
    // Enough for a creation that does not wait to do its damage.
    std::thread::sleep(Duration::from_millis(200));
    assert!(!creator.is_finished(), "the creation did not wait");
    assert_changed_realtime(&app);
    pause.resume.send(()).unwrap();
    creator.join().unwrap();
    assert_changed_published(&app);
    let committed = observe(&app);
    // Acknowledged after the commit, never committed: a restart loses it.
    app.apply_document_writes(vec![new_version("late")]);
    drop(app);
    let reopened = root.open();
    assert_eq!(observe(&reopened), committed);
    assert_changed_after_every_fold(&reopened);
}

#[test]
fn create_existing_index_while_the_lane_seals() {
    create_existing_index_with_busy_lane(PausePoint::Seal);
}

#[test]
fn create_existing_index_while_the_lane_publishes() {
    create_existing_index_with_busy_lane(PausePoint::Publish);
}

/// A direct publish by a caller that did not drain the queue fails, and
/// leaves the generation to the thread that works on it.
#[test]
fn direct_publish_refuses_a_generation_it_does_not_own() {
    for at in [PausePoint::Seal, PausePoint::Publish] {
        let root = DataRoot::new();
        let (app, pause) = persistent_app_with_busy_lane(&root, at);
        {
            let mut store = app.store.write().unwrap();
            let data = store.indices.get_mut(DOCS).unwrap();
            assert!(matches!(data.publish_pending(), Err(RefreshError::Busy)));
            assert_eq!(data.writer.lock_frozen().entries.len(), 2);
        }
        assert_changed_realtime(&app);
        pause.resume.send(()).unwrap();
        assert_changed_after_every_fold(&app);
    }
}

/// Copy of what a crash would leave on disk at this moment.
fn crash_image(root: &DataRoot) -> DataRoot {
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            let target = to.join(entry.file_name());
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &target);
            } else {
                std::fs::copy(entry.path(), target).unwrap();
            }
        }
    }
    let image = DataRoot::new();
    copy(&root.0, &image.0);
    image
}

/// A crash while the lane is busy leaves the last commit, whole. A refresh
/// that starts then waits for the lane and commits everything acknowledged.
#[test]
fn reopen_with_a_seal_in_flight() {
    for at in [PausePoint::Seal, PausePoint::Publish] {
        let root = DataRoot::new();
        {
            let app = root.open();
            create_docs(&app);
            app.apply_document_writes(vec![old_version("kept"), old_version("over")]);
            app.refresh_index(DOCS).unwrap();
        }
        let (app, pause) = pause_app(root.open(), at);
        let committed = observe(&app);
        assert_eq!(committed.count, 2);
        let writer = app.writer_of(DOCS).unwrap();
        app.apply_document_writes(vec![old_version("gone"), old_version("back")]);
        writer.freeze(&mut writer.lock_seq());
        app.start_lane(DOCS, &writer);
        pause.reached.recv().unwrap();
        change_old_versions(&app);

        let crashed = crash_image(&root);
        assert_eq!(observe(&crashed.open()), committed, "after a crash {at:?}");

        let refresher = std::thread::spawn({
            let app = app.clone();
            move || app.refresh_index(DOCS).unwrap()
        });
        std::thread::sleep(Duration::from_millis(50));
        assert!(!refresher.is_finished(), "the refresh did not wait");
        pause.resume.send(()).unwrap();
        refresher.join().unwrap();
        let refreshed = observe(&app);
        drop((app, writer));
        let reopened = root.open();
        assert_eq!(observe(&reopened), refreshed);
        assert_changed_after_every_fold(&reopened);
    }
}

/// The index is deleted and created again while batches are written to it and
/// the lane works: each acknowledged write is in the index it was made to, and
/// none reaches the next one.
#[test]
fn delete_index_racing_writes() {
    const WRITERS: usize = 8;
    const ROUNDS: usize = 12;
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    // Even while an index is there for good, odd from the start of a deletion
    // to the end of the creation that follows it.
    let epoch = AtomicUsize::new(0);
    let done = AtomicBool::new(false);
    let last = 2 * ROUNDS;
    let writes: Vec<(String, usize, usize, bool)> = std::thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|thread| {
                let (app, epoch, done) = (&app, &epoch, &done);
                scope.spawn(move || {
                    let mut writes = Vec::new();
                    let (mut batch, mut current, mut started) = (0, 0, 0);
                    let mut finished = false;
                    while !finished {
                        // One more batch once the index is there for good.
                        finished = done.load(Ordering::SeqCst);
                        let before = epoch.load(Ordering::SeqCst);
                        if current != before {
                            (current, started) = (before, 0);
                        }
                        if started == 60 && !finished {
                            // Keeps the index small enough for one search.
                            std::thread::sleep(Duration::from_millis(1));
                            continue;
                        }
                        started += 1;
                        batch += 1;
                        let ids: Vec<_> =
                            (0..4).map(|n| format!("w{thread}b{batch}n{n}")).collect();
                        // Deletes alone do not create the index: they may find
                        // it missing.
                        let deletes = batch % 4 == 0 && !finished;
                        let operations = ids.iter().map(|id| {
                            if deletes {
                                return delete_op(id);
                            }
                            index_op(id, json!({"body": format!("alpha {id}"), "tag": "red"}))
                        });
                        let results = app.apply_document_writes(operations.collect());
                        let after = epoch.load(Ordering::SeqCst);
                        for (id, result) in ids.into_iter().zip(results) {
                            let indexed = match result {
                                DocumentWriteResult::Applied { outcome, .. } => {
                                    outcome == DocumentWriteOutcome::Created
                                }
                                DocumentWriteResult::Failed {
                                    error: DocumentWriteError::IndexMissing,
                                    ..
                                } if deletes => false,
                                failed => panic!("{failed:?}"),
                            };
                            writes.push((id, before, after, indexed));
                        }
                    }
                    writes
                })
            })
            .collect();
        for _ in 0..ROUNDS {
            app.set_flush_budget_bytes_override(DOCS, Some(16 * 1024));
            if let Some(writer) = app.writer_of(DOCS) {
                writer.publish_in_background();
            }
            std::thread::sleep(Duration::from_millis(25));
            epoch.fetch_add(1, Ordering::SeqCst);
            app.try_delete_index(DOCS).unwrap();
            // Unless a write already did, with the mapping it needs.
            create_docs(&app);
            epoch.fetch_add(1, Ordering::SeqCst);
        }
        std::thread::sleep(Duration::from_millis(25));
        done.store(true, Ordering::SeqCst);
        let writers = writers.into_iter().map(|writer| writer.join());
        writers
            .flat_map(|writes| writes.expect("a writer"))
            .collect()
    });

    let found = hits(&app, json!({"match_all": {}}));
    assert_eq!(app.count(DOCS), found.len() as u64);
    assert_eq!(hits(&app, json!({"term": {"body": "alpha"}})), found);
    let (mut kept, mut dropped) = (0, 0);
    for (id, before, after, indexed) in &writes {
        let live = app.get_document(DOCS, id).is_some();
        assert_eq!(live, found.contains(id), "{id}");
        if !indexed {
            assert!(!live, "{id}");
        } else if *before == last {
            assert!(live, "{id} was acknowledged by the last index");
            kept += 1;
        } else if *after < last - 1 {
            assert!(!live, "{id} was written to a deleted index");
            dropped += 1;
        }
    }
    assert!(kept > 0 && dropped > 0, "{kept} kept, {dropped} dropped");

    app.refresh_index(DOCS).unwrap();
    let refreshed = observe(&app);
    drop(app);
    assert_eq!(observe(&root.open()), refreshed);
}

/// The index is deleted, and maybe created again, between the preparation of a
/// batch and its sequencing: the batch goes to the index that is there, never
/// to the writer of the deleted one.
#[test]
fn delete_index_between_prepare_and_sequence() {
    for recreate in [false, true] {
        let mut app = new_app();
        app.apply_document_writes(vec![old_version("gone")]);
        let old = app.writer_of(DOCS).unwrap();
        let (other, once) = (app.clone(), AtomicBool::new(false));
        app.before_bulk_commit = Some(Arc::new(move || {
            if !once.swap(true, Ordering::Relaxed) {
                other.delete_index(DOCS);
                if recreate {
                    create_docs(&other);
                }
            }
        }));
        let results = app.apply_document_writes(vec![new_version("over"), delete_op("gone")]);
        let outcomes = results.iter().map(|result| match result {
            DocumentWriteResult::Applied {
                outcome, revision, ..
            } => (*outcome, revision.seq_no),
            DocumentWriteResult::Failed { .. } => panic!("{result:?}"),
        });
        // Numbered from zero, in an index that never held `gone`.
        assert_eq!(
            outcomes.collect::<Vec<_>>(),
            [
                (DocumentWriteOutcome::Created, 0),
                (DocumentWriteOutcome::NotFound, 1)
            ]
        );
        assert!(!Arc::ptr_eq(&old, &app.writer_of(DOCS).unwrap()));
        assert_eq!(app.count(DOCS), 1);
        assert!(app.get_document(DOCS, "over").is_some());
        let over = BTreeSet::from(["over".to_owned()]);
        assert_eq!(hits(&app, json!({"match_all": {}})), over);
        app.refresh_index(DOCS).unwrap();
        assert_eq!(hits(&app, json!({"term": {"body": "bravo"}})), over);
    }
}

/// The same for a partial update: the writer of the deleted index refuses it.
#[test]
fn writer_of_a_deleted_index_refuses_an_update() {
    let app = new_app();
    app.apply_document_writes(vec![old_version("gone")]);
    let old = app.writer_of(DOCS).unwrap();
    let source = json!({"body": "bravo", "tag": "blue"});
    let update = update_op("gone", source.clone(), Some(source));
    let mut batch = Batch::of(&app, vec![update]);
    app.delete_index(DOCS);
    create_docs(&app);
    let sequenced = app.sequence_chunk(
        DOCS,
        &old,
        &mut batch.items,
        &batch.prepared,
        None,
        &mut || unreachable!("no generated id"),
        &mut batch.results,
    );
    assert!(matches!(sequenced, Err(Unsequenced::StaleIndex)));
    assert_eq!(app.count(DOCS), 0);
    // Whatever its lanes were doing is of no use.
    for lane in [&old.merges, &old.small_merges, &old.folds, &old.tier_merges] {
        assert!(lane.cancel_flag().load(Ordering::Relaxed));
    }
}

// --- T-stress -------------------------------------------------------------

/// Every write to one `_id`, whichever thread made it.
type History = BTreeMap<String, Vec<(DocumentRevision, DocumentWriteOutcome, Option<Value>)>>;

fn stress_writer(app: &AppState, thread: usize, batches: usize) -> History {
    let mut rng = Rng(0x57E5_5000 + thread as u64);
    let mut history = History::new();
    for batch in 0..batches {
        let mut writes = Vec::new();
        for op in 0..1 + rng.below(12) {
            let id = format!("s{}", rng.below(60));
            let stamp = format!("t{thread}b{batch}o{op}");
            let source = json!({
                "body": format!("{} {id}", rng.pick(&WORDS)),
                "tag": rng.pick(&TAGS),
                "stamp": stamp,
            });
            writes.push(match rng.below(10) {
                0..=5 => index_op(&id, source),
                6 => create_op(&id, source),
                7 => update_op(&id, json!({"stamp": stamp}), Some(source)),
                _ => delete_op(&id),
            });
        }
        let own = format!("own{thread}x{batch}");
        let document = json!({"body": own, "tag": "own"});
        writes.push(index_op(&own, document.clone()));
        let results = app.apply_document_writes(writes.clone());
        assert_eq!(results.len(), writes.len());
        // A realtime read, whatever became of its `_source` block.
        assert_eq!(app.get_document(DOCS, &own), Some(document));
        for (write, result) in writes.into_iter().zip(results) {
            let DocumentWriteResult::Applied {
                id,
                outcome,
                revision,
                ..
            } = result
            else {
                assert!(matches!(write, DocumentWriteOperation::Create { .. }));
                continue;
            };
            let source = match write {
                DocumentWriteOperation::Index { source, .. }
                | DocumentWriteOperation::Create { source, .. } => Some(source),
                DocumentWriteOperation::Update { change, .. } => Some(change.doc["stamp"].clone()),
                _ => None,
            };
            let entry = history.entry(id).or_default();
            entry.push((revision, outcome, source));
        }
        if rng.below(6) == 0 {
            // A search started after the acknowledgement finds the write.
            let found = hits(app, json!({"term": {"body": own}}));
            assert_eq!(found, BTreeSet::from([own]));
        }
    }
    history
}

fn stamp(source: &Value) -> &Value {
    source.get("stamp").unwrap_or(source)
}

/// T-stress: every acknowledged write is found, in one consistent order.
#[test]
fn t_stress_thirty_writers_with_searches_scrolls_and_refreshes() {
    t_stress(&new_app());
}

/// The same when each refresh also commits; the index is opened again at the
/// end.
#[test]
fn t_stress_thirty_writers_with_commits() {
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    t_stress(&app);
    app.refresh_index(DOCS).unwrap();
    let refreshed = observe(&app);
    drop(app);
    assert_eq!(observe(&root.open()), refreshed);
}

/// The tests of this file that run threads, with `_source` compressed in
/// blocks. The mode is read once per process, hence the child.
#[test]
fn concurrent_tests_with_compressed_source() {
    let tests = [
        "create_existing_index_while_the_lane_publishes",
        "create_existing_index_while_the_lane_seals",
        "delete_index_racing_writes",
        "mapping_evolution_concurrent_dynamic_batches",
        "reopen_with_a_seal_in_flight",
        "source_is_compressed_when_asked",
        "t_diff_concurrent_schedules_0",
        "t_pause_old_version_frozen_and_unsealed",
        "t_pause_old_version_in_another_slot",
        "t_pause_old_version_sealed_and_unpublished",
        "t_stress_thirty_writers_with_commits",
        "t_stress_thirty_writers_with_searches_scrolls_and_refreshes",
        "shared_work::a_full_disk_refuses_writes_and_loses_none",
        "shared_work::an_idle_index_holds_nothing",
        "shared_work::letting_go_races_writes",
        "shared_work::small_indices_reserve_little_disk",
        "shared_work::t_stress_updates_only",
        "shared_work::updates_race_every_other_write",
    ];
    let module = module_path!().split_once("::").expect("a module path").1;
    let output = std::process::Command::new(std::env::current_exe().unwrap())
        .arg("--exact")
        .args(tests.map(|test| format!("{module}::{test}")))
        .env("SURCH_SOURCE_COMPRESS", "1")
        .env_remove("SURCH_SOURCE_COMPRESS_MODE")
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    let ran = format!("test result: ok. {} passed", tests.len());
    assert!(output.status.success() && text.contains(&ran), "{text}");
}

#[test]
fn source_is_compressed_when_asked() {
    let asked = std::env::var("SURCH_SOURCE_COMPRESS").is_ok_and(|value| value == "1");
    assert_eq!(!matches!(source_write_mode(), SourceWriteMode::Raw), asked);
}

fn t_stress(app: &AppState) {
    app.set_flush_budget_bytes_override(DOCS, Some(48 * 1024));
    app.writer_of(DOCS).unwrap().publish_in_background();
    let publications = PUBLICATIONS.load(Ordering::Relaxed);
    stress(app, (30, 40), 4, || app.refresh_index(DOCS).unwrap());
    assert!(PUBLICATIONS.load(Ordering::Relaxed) > publications + 10);
}

/// Writers, readers that also scroll, and a thread that refreshes, all at
/// once. Every acknowledged write must be found, in one consistent order.
/// Returns the live documents.
fn stress(
    app: &AppState,
    (writers, batches): (usize, usize),
    readers: u64,
    refresh: impl Fn() + Sync,
) -> BTreeMap<String, Value> {
    let done = AtomicBool::new(false);
    let mut history = History::new();
    std::thread::scope(|scope| {
        for reader in 0..readers {
            let done = &done;
            scope.spawn(move || {
                let mut rng = Rng(0x5EA7_0000 + reader);
                while !done.load(Ordering::Relaxed) {
                    let word = rng.pick(&WORDS);
                    // `hits` refuses a document returned in two versions.
                    hits(app, json!({"term": {"body": word}}));
                    hits(app, json!({"prefix": {"body": word[..3]}}));
                    let view = app.scroll_snapshot(&[DOCS.to_owned()]).unwrap();
                    let first = hits(&view, json!({"match_all": {}}));
                    assert_eq!(first.len() as u64, view.count(DOCS));
                    assert_eq!(tag_counts(&view).values().sum::<u64>(), view.count(DOCS));
                    std::thread::sleep(Duration::from_millis(2));
                    assert_eq!(hits(&view, json!({"match_all": {}})), first);
                }
            });
        }
        scope.spawn(|| {
            while !done.load(Ordering::Relaxed) {
                refresh();
                std::thread::sleep(Duration::from_millis(15));
            }
        });
        let writers: Vec<_> = (0..writers)
            .map(|thread| scope.spawn(move || stress_writer(app, thread, batches)))
            .collect();
        let histories: Vec<_> = writers.into_iter().map(|writer| writer.join()).collect();
        done.store(true, Ordering::Relaxed);
        for writes in histories {
            for (id, writes) in writes.expect("a writer") {
                history.entry(id).or_default().extend(writes);
            }
        }
    });

    let mut sequence_numbers = Vec::new();
    let mut live = BTreeMap::new();
    for (id, mut writes) in history {
        writes.sort_by_key(|(revision, ..)| revision.seq_no);
        let mut alive = false;
        for (version, (revision, outcome, _)) in (1..).zip(&writes) {
            assert_eq!(revision.version, version, "{id}: {writes:?}");
            let expected = match outcome {
                DocumentWriteOutcome::Created | DocumentWriteOutcome::NotFound => false,
                DocumentWriteOutcome::Updated | DocumentWriteOutcome::Deleted => true,
                DocumentWriteOutcome::Noop => unreachable!("every stamp is new"),
            };
            assert_eq!(alive, expected, "{id}: {writes:?}");
            alive = matches!(
                outcome,
                DocumentWriteOutcome::Created | DocumentWriteOutcome::Updated
            );
            sequence_numbers.push(revision.seq_no);
        }
        let found = app.get_document_with_revision(DOCS, &id);
        let (last, _, source) = writes.last().unwrap();
        assert_eq!(found.is_some(), alive, "{id}");
        if let Some((document, revision)) = found {
            assert_eq!(revision, *last, "{id}");
            assert_eq!(stamp(&document), stamp(source.as_ref().unwrap()), "{id}");
            live.insert(id, document);
        }
    }
    sequence_numbers.sort_unstable();
    let gap_free: Vec<u64> = (0..sequence_numbers.len() as u64).collect();
    assert_eq!(sequence_numbers, gap_free);
    assert_holds(app, &live);
    live
}

/// `app` holds the documents of `live` and no other, whichever way it is asked.
fn assert_holds(app: &AppState, live: &BTreeMap<String, Value>) {
    assert_eq!(app.count(DOCS), live.len() as u64);
    let ids: BTreeSet<String> = live.keys().cloned().collect();
    assert_eq!(hits(app, json!({"match_all": {}})), ids);
    for word in WORDS {
        let holds = |body: &Value| body.as_str().unwrap().split(' ').any(|term| term == word);
        let expected: BTreeSet<String> = live
            .iter()
            .filter(|(_, document)| holds(&document["body"]))
            .map(|(id, _)| id.clone())
            .collect();
        assert_eq!(hits(app, json!({"term": {"body": word}})), expected);
        assert_eq!(hits(app, json!({"prefix": {"body": word[..3]}})), expected);
    }
    let mut tags = BTreeMap::<String, u64>::new();
    for document in live.values() {
        *tags
            .entry(document["tag"].as_str().unwrap().into())
            .or_default() += 1;
    }
    assert_eq!(tag_counts(app), tags);
}

/// Score of each document a query finds.
fn scores(app: &AppState, query: Value) -> BTreeMap<String, String> {
    let found = search(app, json!({"query": query, "size": 10_000}));
    let hits = found["hits"]["hits"].as_array().unwrap();
    hits.iter()
        .map(|hit| {
            let id = hit["_id"].as_str().unwrap().to_owned();
            (id, hit["_score"].to_string())
        })
        .collect()
}

/// Chaos: sixteen writers of mixed operations and eight readers that scroll,
/// with commits and snapshots, on budgets that keep every lane at work.
#[test]
fn chaos_every_lane_at_work() {
    let dir = DataRoot::new();
    let app = dir.open();
    create_docs(&app);
    app.set_postings_disk_enabled(DOCS, true);
    app.set_flush_budget_bytes_override(DOCS, Some(6 * 1024));
    app.set_densify_budget_docs_override(DOCS, Some(40));
    app.set_merge_fanin_override(DOCS, 3);
    app.set_merge_floor_docs_override(DOCS, 64);
    app.writer_of(DOCS).unwrap().publish_in_background();
    let turns = AtomicU64::new(0);
    let live = stress(&app, (16, 60), 8, || {
        match turns.fetch_add(1, Ordering::Relaxed) % 4 {
            0 => app.refresh_index(DOCS).unwrap(),
            1 => drop(app.pin_index_for_snapshot(DOCS).unwrap()),
            2 => app.ensure_terms_ready(DOCS),
            _ => app.expunge_deletes(DOCS).unwrap(),
        }
        let (tiers, layers, _) = app.id_map_shape(DOCS).unwrap();
        assert!(tiers <= 40 && layers <= 40, "{tiers} maps, {layers} layers");
    });
    assert!(turns.load(Ordering::Relaxed) >= 4);
    assert!(app.wait_for_lanes(DOCS, MERGES_END));
    assert_holds(&app, &live);

    app.expunge_deletes(DOCS).unwrap();
    app.refresh_index(DOCS).unwrap();
    assert!(app.wait_for_lanes(DOCS, MERGES_END));
    let sizes = app.store.read().unwrap().indices[DOCS]
        .index
        .sealed_segment_sizes();
    // A dead document keeps its place in its segment, and none of its postings.
    let alive: u32 = sizes.iter().map(|(docs, dead)| docs - dead).sum();
    assert_eq!(alive as usize, live.len(), "{sizes:?}");
    let frequencies = body_frequencies(&app);
    for word in WORDS {
        let holds = |source: &&Value| source["body"].as_str().unwrap().contains(word);
        let expected = live.values().filter(holds).count() as u64;
        let found = frequencies.get(word).copied().unwrap_or(0);
        assert_eq!(found, expected, "{word}");
    }
    let serial = new_app();
    for (id, source) in &live {
        serial.apply_document_writes(vec![index_op(id, source.clone())]);
    }
    let compare = |app: &AppState| {
        for word in WORDS {
            let query = json!({"match": {"body": word}});
            assert_eq!(scores(app, query.clone()), scores(&serial, query), "{word}");
        }
    };
    compare(&app);
    drop(app);
    let reopened = dir.open();
    assert_holds(&reopened, &live);
    compare(&reopened);
}

// --- Bounds ---------------------------------------------------------------

/// A sequencer hold is bounded in documents and in bytes, and a document over
/// the bound is still written.
#[test]
fn chunks_are_bounded_in_documents_and_bytes() {
    let lengths = |operations: Vec<DocumentWriteOperation>| {
        let writes: Vec<Write> = operations.into_iter().map(|op| (op, None)).collect();
        let mut items = items_of(&writes);
        let mut position = 0;
        let mut lengths = Vec::new();
        for chunk in chunks(&mut items) {
            for item in chunk.iter() {
                assert_eq!(item.position, position);
                position += 1;
            }
            lengths.push(chunk.len());
        }
        assert_eq!(position, writes.len());
        lengths
    };
    let sized =
        |id: usize, bytes: usize| index_op(&id.to_string(), json!({"body": "a".repeat(bytes)}));
    let third = CHUNK_MAX_BYTES / 3;
    assert_eq!(lengths(vec![]), [0; 0]);
    assert_eq!(lengths(vec![delete_op("a"); 2_500]), [1_024, 1_024, 452]);
    let small = (0..2_500).map(|n| sized(n, 10)).collect();
    assert_eq!(lengths(small), [1_024, 1_024, 452]);
    let large = (0..5).map(|n| sized(n, third)).collect();
    assert_eq!(lengths(large), [2, 2, 1]);
    let huge = [1, 2 * CHUNK_MAX_BYTES, 1, 1, 2 * CHUNK_MAX_BYTES];
    let huge: Vec<_> = huge.iter().enumerate().map(|(n, &b)| sized(n, b)).collect();
    assert_eq!(lengths(huge.clone()), [1, 1, 2, 1]);
    let update = |id: &str| update_op(id, json!({"body": "a".repeat(third)}), None);
    assert_eq!(lengths(vec![update("a"), update("b"), update("c")]), [2, 1]);
    let updates = |count| vec![update_op("a", json!({"tag": "red"}), None); count];
    let bound = CHUNK_MAX_UPDATES;
    assert_eq!(lengths(updates(2 * bound + 1)), [bound, bound, 1]);
    let mixed = [
        vec![delete_op("a"); 500],
        updates(bound),
        vec![delete_op("a"); 500],
    ];
    assert_eq!(lengths(mixed.concat()), [1_024, bound - 24]);

    let app = new_app();
    let results = app.apply_document_writes(huge);
    let applied =
        |result: &DocumentWriteResult| matches!(result, DocumentWriteResult::Applied { .. });
    assert!(results.iter().all(applied));
    assert_eq!(hits(&app, json!({"match_all": {}})).len(), 5);
}

/// A generation is sealed once the previous one is installed: two seals would
/// each spend the whole integrity budget that is left.
#[test]
fn generations_are_sealed_one_at_a_time() {
    let app = new_app();
    let writer = app.writer_of(DOCS).unwrap();
    for id in OLD_IDS {
        app.apply_document_writes(vec![old_version(id)]);
        writer.freeze(&mut writer.lock_seq());
    }
    let take = || writer.lock_frozen().take_step();
    for generation in 0..OLD_IDS.len() as u64 {
        let seal = take().expect("a generation to seal");
        assert!(matches!(seal, Step::Seal(at, _) if at == generation));
        assert!(take().is_none(), "a second seal");
        app.run_step(DOCS, &writer, seal);
        let publish = take().expect("a generation to install");
        assert!(matches!(publish, Step::Publish(at, _) if at == generation));
        assert!(take().is_none(), "a seal before the install");
        app.run_step(DOCS, &writer, publish);
    }
    assert!(take().is_none());
    assert_eq!(
        hits(&published_view(&app), json!({"match_all": {}})).len(),
        4
    );
}

// --- Mapping evolution ----------------------------------------------------

/// A field that a bulk introduces at its first document, or in its middle,
/// is mapped and searchable as when the documents come one by one.
#[test]
fn mapping_evolution_new_field_at_document_0_and_250() {
    for introduced in [0, 250] {
        let documents: Vec<_> = (0..500)
            .map(|n| {
                let mut source = json!({"body": "alpha", "tag": "red"});
                if n >= introduced {
                    source["fresh"] = json!(format!("value{}", n % 7));
                    source["size"] = json!(n);
                }
                index_op(&n.to_string(), source)
            })
            .collect();
        let (bulk, serial) = (new_app(), new_app());
        bulk.apply_document_writes(documents.clone());
        for document in documents {
            serial.apply_document_writes(vec![document]);
        }
        assert_eq!(bulk.index_mapping(DOCS), serial.index_mapping(DOCS));
        for query in [
            json!({"match": {"fresh": "value3"}}),
            json!({"range": {"size": {"gte": 240, "lt": 260}}}),
        ] {
            let found = hits(&bulk, query.clone());
            assert!(!found.is_empty(), "{query}");
            assert_eq!(found, hits(&serial, query));
        }
        assert_eq!(bulk.count(DOCS), 500);
    }
}

/// Batches that introduce fields of their own and fields they share, with
/// types that disagree, all at once.
#[test]
fn mapping_evolution_concurrent_dynamic_batches() {
    const THREADS: usize = 8;
    const BATCHES: usize = 12;
    let app = new_app();
    std::thread::scope(|scope| {
        for thread in 0..THREADS {
            let app = &app;
            scope.spawn(move || {
                for batch in 0..BATCHES {
                    let own = format!("own_{thread}_{batch}");
                    let shared = if thread % 2 == 0 {
                        json!(batch)
                    } else {
                        json!(format!("word{batch}"))
                    };
                    let documents = (0..3).map(|n| {
                        let mut source = json!({"body": "alpha", "tag": "red"});
                        if n == 1 {
                            source[own.as_str()] = json!("delta");
                            source[format!("shared_{batch}")] = shared.clone();
                        }
                        index_op(&format!("{thread}-{batch}-{n}"), source)
                    });
                    let results = app.apply_document_writes(documents.collect());
                    assert!(results
                        .iter()
                        .all(|result| matches!(result, DocumentWriteResult::Applied { .. })));
                    // The mapping is visible once the write is acknowledged.
                    assert!(app.index_mapping(DOCS).unwrap().has_field(&own));
                }
            });
        }
    });
    let mapping = app.index_mapping(DOCS).unwrap();
    assert_eq!(app.count(DOCS), (THREADS * BATCHES * 3) as u64);
    let all = hits(&app, json!({"term": {"body": "alpha"}}));
    assert_eq!(all.len(), THREADS * BATCHES * 3);
    for batch in 0..BATCHES {
        assert!(mapping.has_field(&format!("shared_{batch}")));
        for thread in 0..THREADS {
            let own = format!("own_{thread}_{batch}");
            let found = hits(&app, json!({"match": {own.as_str(): "delta"}}));
            assert_eq!(
                found,
                BTreeSet::from([format!("{thread}-{batch}-1")]),
                "{own}"
            );
        }
    }
}

/// `PUT _mapping` between the preparation of a batch and its sequencing.
#[test]
fn mapping_evolution_put_mapping_between_prepare_and_sequence() {
    let keyword = || FieldMapping::new(FieldType::Keyword, None);
    for with_field in [false, true] {
        let app = new_app();
        let mut source = json!({"body": "alpha", "tag": "red"});
        if with_field {
            source["code"] = json!("Two Words");
        }
        let mut batch = Batch::of(&app, vec![index_op("a", source)]);
        app.merge_field_mappings(DOCS, &[("code".to_owned(), keyword())])
            .unwrap();
        assert_eq!(batch.try_sequence(&app), with_field, "prepared again");
        if !with_field {
            assert!(batch.try_sequence(&app));
        }
        batch.insert(&app);
        assert_eq!(
            app.index_mapping(DOCS).unwrap().field("code"),
            Some(&keyword())
        );
        assert_eq!(hits(&app, json!({"term": {"body": "alpha"}})).len(), 1);
        let exact = hits(&app, json!({"term": {"code": "Two Words"}}));
        assert_eq!(exact.len(), usize::from(with_field));
    }
}

// --- Retries --------------------------------------------------------------

fn retried_bulk() -> Vec<DocumentWriteOperation> {
    (0..100)
        .map(|n| {
            let body = format!("{} doc{n}", WORDS[n % WORDS.len()]);
            index_op(&n.to_string(), json!({"body": body, "tag": "red"}))
        })
        .collect()
}

fn assert_retried(app: &AppState, version: u64) {
    assert_eq!(app.count(DOCS), 100);
    for n in 0..100 {
        let found = app.get_document_with_revision(DOCS, &n.to_string());
        assert_eq!(found.unwrap().1.version, version);
    }
    app.ensure_terms_ready(DOCS);
    assert_eq!(hits(app, json!({"match_all": {}})).len(), 100);
    assert_eq!(hits(app, json!({"term": {"body": "doc7"}})).len(), 1);
    assert_eq!(tag_counts(app), BTreeMap::from([("red".to_owned(), 100)]));
}

/// The client lost the answer of a committed bulk and sends it again, while
/// the first one is in the same generation, frozen, published, or folded.
#[test]
fn retry_of_a_committed_bulk() {
    let app = new_app();
    let writer = app.writer_of(DOCS).unwrap();
    app.apply_document_writes(retried_bulk());
    app.apply_document_writes(retried_bulk());
    writer.freeze(&mut writer.lock_seq());
    app.apply_document_writes(retried_bulk());
    assert_retried(&app, 3);
    app.apply_document_writes(retried_bulk());
    app.refresh_index(DOCS).unwrap();
    app.apply_document_writes(retried_bulk());
    assert_retried(&app, 5);

    // A retried create is refused, and changes nothing.
    let create = || vec![create_op("only", json!({"body": "once"}))];
    app.apply_document_writes(create());
    let retried = app.apply_document_writes(create());
    assert!(matches!(
        retried[0],
        DocumentWriteResult::Failed {
            error: DocumentWriteError::VersionConflict { version: 1 },
            ..
        }
    ));
    assert_eq!(app.count(DOCS), 101);
}

/// The client gave up on a bulk that is still being processed, and its retry
/// overtakes it before or after the first one was sequenced.
#[test]
fn retry_of_a_bulk_in_flight() {
    for sequenced_first in [false, true] {
        let app = new_app();
        let mut first = Batch::of(&app, retried_bulk());
        let mut create = Batch::of(&app, vec![create_op("only", json!({"body": "once"}))]);
        if sequenced_first {
            first.sequence(&app);
            create.sequence(&app);
        }
        let retried = app.apply_document_writes(retried_bulk());
        assert_eq!(app.count(DOCS), 100 + u64::from(sequenced_first));
        let again = app.apply_document_writes(vec![create_op("only", json!({"body": "once"}))]);
        if !sequenced_first {
            first.sequence(&app);
            create.sequence(&app);
        }
        // Exactly one of the two creates succeeds.
        let created = |results: &[DocumentWriteResult]| {
            let applied = |result: &&DocumentWriteResult| {
                matches!(result, DocumentWriteResult::Applied { .. })
            };
            results.iter().filter(applied).count()
        };
        assert_eq!(created(&again) + created(&create.answers()), 1);
        let mut versions: Vec<u64> = first
            .answers()
            .iter()
            .chain(&retried)
            .map(|result| match result {
                DocumentWriteResult::Applied { revision, .. } => revision.version,
                DocumentWriteResult::Failed { .. } => panic!("{result:?}"),
            })
            .collect();
        versions.sort_unstable();
        assert_eq!(versions, [[1; 100], [2; 100]].concat());
        first.insert(&app);
        create.insert(&app);
        app.apply_document_writes(vec![delete_op("only")]);
        assert_retried(&app, 2);
    }
}

/// The same over HTTP: the connection is dropped while the bulk runs, which
/// goes on, and the client sends it again.
#[test]
fn retry_of_a_bulk_whose_request_was_dropped() {
    use tower::ServiceExt;
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let app = new_app();
    let writer = app.writer_of(DOCS).unwrap();
    let router = crate::app_router_with_state(crate::AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    let mut body = String::new();
    for n in 0..100 {
        body.push_str(&format!("{{\"index\":{{\"_id\":\"{n}\"}}}}\n"));
        body.push_str(&format!("{{\"body\":\"alpha doc{n}\",\"tag\":\"red\"}}\n"));
    }
    let send = || {
        let request = axum::http::Request::post("/docs/_bulk")
            .header("content-type", "application/x-ndjson")
            .body(axum::body::Body::from(body.clone()))
            .unwrap();
        router.clone().oneshot(request)
    };
    runtime.block_on(async {
        // Drop the request once its write is under way.
        {
            let mut dropped = Box::pin(send());
            let mut started = false;
            while !started {
                let polled = tokio::time::timeout(Duration::from_micros(50), &mut dropped).await;
                started = polled.is_ok() || writer.next_seq_no() > 0;
            }
        }
        let response = send().await.unwrap();
        assert_eq!(response.status(), axum::http::StatusCode::OK);
    });
    // Both writes finish; the runtime waits for its blocking tasks.
    drop(runtime);
    assert_eq!(writer.next_seq_no(), 200);
    assert_retried(&app, 2);
}

// --- Refresh policies (lot M5) ----------------------------------------------

fn set_refresh_interval(app: &AppState, interval: Value) {
    assert!(app.update_index_settings(DOCS, |settings| {
        *settings = json!({"index": {"refresh_interval": interval}});
    }));
}

fn numbered(ids: std::ops::Range<usize>) -> Vec<DocumentWriteOperation> {
    let source = |id: usize| json!({"body": WORDS[id % 6], "tag": TAGS[id % 4]});
    ids.map(|id| index_op(&format!("n{id}"), source(id)))
        .collect()
}

fn generations(app: &AppState) -> u64 {
    app.store.read().unwrap().indices[DOCS].generation_ordinal
}

/// `(generation, count)` of one published snapshot, read under a single
/// store lock. Sampling the two values separately pairs a stale
/// generation with a fresh count when a publish lands between the
/// reads, which the comparison in `counts_agree_with_hits_under_load`
/// would misread as a snapshot that changed its count without
/// changing its generation.
fn published_snapshot(app: &AppState) -> (u64, u64) {
    let store = app.store.read().unwrap();
    let data = &store.indices[DOCS];
    (data.generation_ordinal, u64::from(data.searchable_count()))
}

/// However many reads wait for the same writes, one seal cycle answers them.
#[test]
fn concurrent_readers_share_one_seal_cycle() {
    let (app, pause) = paused_app(PausePoint::Seal);
    app.writer_of(DOCS).unwrap().publish_in_background();
    app.apply_document_writes(numbered(0..10));
    let read = |expected: u64| {
        let app = app.clone();
        std::thread::spawn(move || {
            let seen = hits(&app, json!({"match_all": {}})).len() as u64;
            assert!(seen >= expected, "{seen} hits of {expected} acknowledged");
        })
    };
    let first = read(10);
    pause.reached.recv().unwrap();
    // The first generation is being sealed. Each of these reads follows a
    // write of its own.
    let mut readers = Vec::new();
    for reader in 0..64 {
        app.apply_document_writes(numbered(10 + reader..11 + reader));
        readers.push(read(11 + reader as u64));
    }
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(generations(&app), 0);
    pause.resume.send(()).unwrap();
    first.join().unwrap();
    for reader in readers {
        reader.join().unwrap();
    }
    assert_eq!(generations(&app), 2, "one cycle for the 64 later reads");
    assert_eq!(app.count(DOCS), 74);
}

/// `_count` and the hits of one state of the index agree under every policy,
/// while documents come and go.
#[test]
fn counts_agree_with_hits_under_load() {
    for interval in [Value::Null, json!("20ms"), json!("-1")] {
        let explicit = !interval.is_null();
        let app = new_app();
        app.apply_document_writes(numbered(0..50));
        set_refresh_interval(&app, interval.clone());
        let done = Arc::new(AtomicBool::new(false));
        let writers: Vec<_> = (0..3)
            .map(|writer| {
                let (app, done) = (app.clone(), Arc::clone(&done));
                std::thread::spawn(move || {
                    let mut at = 100 + writer * 100_000;
                    while !done.load(Ordering::Relaxed) {
                        app.apply_document_writes(numbered(at..at + 7));
                        app.apply_document_writes(vec![delete_op(&format!("n{at}"))]);
                        at += 7;
                    }
                })
            })
            .collect();
        let started = Instant::now();
        let mut compared = 0;
        while started.elapsed() < Duration::from_millis(600) {
            let before = published_snapshot(&app);
            let request = json!({"size": 0, "track_total_hits": true,
                "aggs": {"tags": {"terms": {"field": "tag", "size": 50}}}});
            let answer = search(&app, request);
            let total = answer["hits"]["total"]["value"].as_u64().unwrap();
            let buckets = answer["aggregations"]["tags"]["buckets"].as_array();
            let counted = buckets.unwrap().iter().map(|b| b["doc_count"].as_u64());
            assert_eq!(counted.map(Option::unwrap).sum::<u64>(), total);
            let after = published_snapshot(&app);
            if explicit && before.0 == after.0 {
                assert_eq!((before.1, after.1), (total, total), "{interval}");
                compared += 1;
            }
            if interval == json!("-1") {
                assert_eq!(total, 50, "nothing asked for a refresh");
            }
        }
        done.store(true, Ordering::Relaxed);
        for writer in writers {
            writer.join().unwrap();
        }
        assert!(!explicit || compared > 0, "{interval}: nothing compared");
        app.refresh_index(DOCS).unwrap();
        let live = app.count(DOCS);
        assert_eq!(
            live,
            u64::from(app.writer_of(DOCS).unwrap().live_count()),
            "{interval}"
        );
        assert_eq!(hits_total(&app), live);
        observe(&app);
    }
}

fn hits_total(app: &AppState) -> u64 {
    let answer = search(app, json!({"size": 0, "track_total_hits": true}));
    answer["hits"]["total"]["value"].as_u64().unwrap()
}

/// `-1` for a load, then `1s` before it ends: what was hidden appears, and the
/// rest follows without anybody asking.
#[test]
fn a_load_that_turns_periodic_becomes_visible() {
    let app = new_app();
    // Small generations, sealed by the lane while the policy changes.
    app.set_flush_budget_bytes_override(DOCS, Some(64 << 10));
    app.writer_of(DOCS).unwrap().publish_in_background();
    set_refresh_interval(&app, json!("-1"));
    let written = Arc::new(AtomicUsize::new(0));
    let writers: Vec<_> = (0..4)
        .map(|writer| {
            let (app, written) = (app.clone(), Arc::clone(&written));
            std::thread::spawn(move || {
                for batch in 0..100 {
                    let at = writer * 100_000 + batch * 20;
                    app.apply_document_writes(numbered(at..at + 20));
                    written.fetch_add(20, Ordering::SeqCst);
                }
            })
        })
        .collect();
    while written.load(Ordering::SeqCst) < 2_000 {
        std::thread::yield_now();
    }
    let before = written.load(Ordering::SeqCst) as u64;
    set_refresh_interval(&app, json!("1s"));
    assert!(app.count(DOCS) >= before, "the change published them");
    for writer in writers {
        writer.join().unwrap();
    }
    let ended = Instant::now();
    while app.count(DOCS) < 8_000 {
        assert!(ended.elapsed() < Duration::from_secs(20), "never published");
        assert!(hits_total(&app) <= 8_000);
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(hits_total(&app), 8_000);
    observe(&app);
}

/// The generation the manifest of `docs` commits.
fn committed_generation(root: &DataRoot) -> u64 {
    let dir = root
        .0
        .join("indices")
        .join(crate::persist::encode_index_dir_name(DOCS));
    let manifest = IndexManifest::decode_file(&dir.join(MANIFEST_NAME));
    manifest.expect("a manifest").generation
}

/// A periodic refresh shows writes to searches and commits nothing: a crash
/// takes back what no `_refresh` asked to keep. The policy survives.
#[test]
fn a_periodic_refresh_does_not_commit() {
    let root = DataRoot::new();
    {
        let app = root.open();
        create_docs(&app);
        set_refresh_interval(&app, json!("20ms"));
        app.apply_document_writes(numbered(0..10));
        app.refresh_index(DOCS).unwrap();
        let committed = committed_generation(&root);
        app.apply_document_writes(numbered(10..30));
        let started = Instant::now();
        while app.count(DOCS) < 30 {
            assert!(started.elapsed() < Duration::from_secs(20));
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(committed_generation(&root), committed);
    }
    let app = root.open();
    assert_eq!(app.count(DOCS), 10);
    app.apply_document_writes(numbered(10..20));
    assert_eq!(hits_total(&app), 10, "reopened with its policy");
    let started = Instant::now();
    while hits_total(&app) < 20 {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
}

// --- Commits beside the writes (lot M5) ---------------------------------------

const COMMIT_POINTS: [PausePoint; 4] = [
    PausePoint::CommitWrite,
    PausePoint::CommitManifest,
    PausePoint::CommitSweep,
    PausePoint::CommitInstall,
];

fn index_dir(root: &DataRoot) -> std::path::PathBuf {
    let name = crate::persist::encode_index_dir_name(DOCS);
    root.0.join("indices").join(name)
}

fn manifest(root: &DataRoot) -> IndexManifest {
    IndexManifest::decode_file(&index_dir(root).join(MANIFEST_NAME)).expect("a manifest")
}

/// The index directory holds the files the manifest names and no other.
fn assert_no_orphans(root: &DataRoot) {
    let manifest = manifest(root);
    let segments = manifest.segments.iter().flat_map(|segment| segment.files());
    let mut named: BTreeSet<String> = segments
        .chain([&manifest.meta, &manifest.ids])
        .map(|file| file.name.clone())
        .collect();
    named.extend([MANIFEST_NAME.to_owned(), SOURCE_NAME.to_owned()]);
    let found: BTreeSet<String> = std::fs::read_dir(index_dir(root))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    assert_eq!(found, named);
}

/// T-crash during a `_refresh`: at every step what is on disk is the commit
/// before it, whole, or all it answers for. The index takes writes and shows
/// them all along, and a write made meanwhile is lost neither from the index
/// nor from the next commit.
#[test]
fn t_crash_during_a_refresh_leaves_a_whole_commit() {
    for at in COMMIT_POINTS {
        let root = DataRoot::new();
        {
            let app = root.open();
            create_docs(&app);
            app.set_postings_disk_enabled(DOCS, true);
            app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
            app.refresh_index(DOCS).unwrap();
        }
        let (app, pause) = pause_app(root.open(), at);
        app.set_postings_disk_enabled(DOCS, true);
        let before = observe(&app);
        change_old_versions(&app);
        let refresh = std::thread::spawn({
            let app = app.clone();
            move || app.refresh_index(DOCS)
        });
        pause.reached.recv().unwrap();
        let refreshed = observe(&app);
        assert_changed_published(&app);

        // Acknowledged, visible, and no part of the commit.
        app.apply_document_writes(vec![new_version("late"), delete_op("kept")]);
        app.apply_document_writes(vec![index_op("over", json!({"tag": "green"}))]);
        app.ensure_terms_ready(DOCS);
        let written = observe(&app);
        assert_eq!(written.count, 3);
        assert!(!refresh.is_finished());

        let crashed = crash_image(&root);
        {
            let reopened = crashed.open();
            let named = matches!(at, PausePoint::CommitSweep | PausePoint::CommitInstall);
            let expected = if named { &refreshed } else { &before };
            assert_eq!(&observe(&reopened), expected, "{at:?}");
            assert_no_orphans(&crashed);
            // It takes writes and commits them.
            reopened.apply_document_writes(vec![new_version("again")]);
            reopened.refresh_index(DOCS).unwrap();
        }
        assert_eq!(
            crashed.open().count(DOCS),
            expected_count(&refreshed, &before, at) + 1
        );

        pause.resume.send(()).unwrap();
        refresh.join().unwrap().unwrap();
        assert_eq!(observe(&app), written, "{at:?}");
        assert_no_orphans(&root);
        assert_eq!(observe(&crash_image(&root).open()), refreshed, "{at:?}");
        app.refresh_index(DOCS).unwrap();
        assert_eq!(observe(&app), written, "{at:?}");
        assert_no_orphans(&root);
        drop(app);
        assert_eq!(observe(&root.open()), written, "{at:?}");
    }
}

fn expected_count(refreshed: &Observed, before: &Observed, at: PausePoint) -> u64 {
    match at {
        PausePoint::CommitSweep | PausePoint::CommitInstall => refreshed.count,
        _ => before.count,
    }
}

/// A delete, a change of the settings and the creation of an index that exists
/// own the index: each waits for the commit in progress, which holds up no
/// write before them.
#[test]
fn whoever_owns_the_index_waits_for_its_commit() {
    for at in COMMIT_POINTS {
        for operation in 0..3 {
            let root = DataRoot::new();
            let (app, pause) = pause_app(root.open(), at);
            app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
            change_old_versions(&app);
            let refresh = std::thread::spawn({
                let app = app.clone();
                move || app.refresh_index(DOCS)
            });
            pause.reached.recv().unwrap();
            let owner = std::thread::spawn({
                let app = app.clone();
                move || match operation {
                    0 => app.try_delete_index(DOCS).map(|_| ()).unwrap(),
                    1 => set_refresh_interval(&app, json!("1h")),
                    _ => create_docs(&app),
                }
            });
            std::thread::sleep(Duration::from_millis(30));
            app.apply_document_writes(vec![old_version("late")]);
            assert!(!owner.is_finished(), "{at:?}: did not wait");
            pause.resume.send(()).unwrap();
            refresh.join().unwrap().unwrap();
            owner.join().unwrap();
            if operation == 0 {
                assert!(!app.index_exists(DOCS));
                create_docs(&app);
                app.apply_document_writes(vec![old_version("next")]);
                app.refresh_index(DOCS).unwrap();
            }
            app.refresh_index(DOCS).unwrap();
            let last = observe(&app);
            assert_eq!(last.count, if operation == 0 { 1 } else { 4 });
            assert_no_orphans(&root);
            drop(app);
            assert_eq!(observe(&root.open()), last);
        }
    }
}

/// A commit that fails leaves the generation before it, and the index as it
/// was. The next one writes under names of its own: a file of the failed one
/// may be the one the index reads its postings from.
#[test]
fn a_failed_commit_changes_nothing_and_reuses_no_name() {
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    app.set_postings_disk_enabled(DOCS, true);
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    app.refresh_index(DOCS).unwrap();
    let before = observe(&app);
    let first = manifest(&root);
    change_old_versions(&app);

    // Nothing can be renamed onto a directory that is not empty.
    let (path, aside) = (index_dir(&root).join(MANIFEST_NAME), root.0.join("aside"));
    std::fs::rename(&path, &aside).unwrap();
    std::fs::create_dir_all(path.join("in the way")).unwrap();
    for _ in 0..2 {
        assert!(matches!(
            app.refresh_index(DOCS),
            Err(RefreshError::Persist(_))
        ));
        assert_changed_published(&app);
    }
    std::fs::remove_dir_all(&path).unwrap();
    std::fs::rename(&aside, &path).unwrap();
    assert_eq!(observe(&crash_image(&root).open()), before);

    app.refresh_index(DOCS).unwrap();
    assert_changed_published(&app);
    let last = manifest(&root);
    assert_eq!(last.generation, first.generation + 1);
    assert!(
        last.next_file_id > first.next_file_id + 4,
        "names were reused"
    );
    assert_no_orphans(&root);
    let committed = observe(&app);
    drop(app);
    assert_eq!(observe(&root.open()), committed);
}

/// Deletes alone rewrite what says which documents live, and leave the data
/// files as they are.
#[test]
fn a_commit_of_deletes_keeps_the_data_files() {
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    app.set_postings_disk_enabled(DOCS, true);
    app.apply_document_writes(numbered(0..200));
    app.refresh_index(DOCS).unwrap();
    let before = manifest(&root);
    let data = |manifest: &IndexManifest| -> Vec<_> {
        let segments = manifest.segments.iter();
        segments
            .map(|segment| (segment.postings.clone(), segment.subfields.clone()))
            .collect()
    };
    assert!(data(&before).iter().any(|(postings, _)| postings.is_some()));
    app.refresh_index(DOCS).unwrap();
    assert_eq!(manifest(&root).segments, before.segments);

    app.apply_document_writes((0..20).map(|n| delete_op(&format!("n{n}"))).collect());
    app.refresh_index(DOCS).unwrap();
    let after = manifest(&root);
    assert_eq!(data(&after), data(&before), "same files");
    assert_ne!(after.segments, before.segments);
    assert_no_orphans(&root);
    let committed = observe(&app);
    assert_eq!(committed.count, 180);
    drop(app);
    assert_eq!(observe(&root.open()), committed);
}

/// What the background thread made durable ahead of a commit is committed with
/// the hashes it took, which are those of the files, over several commits.
#[test]
fn data_synced_ahead_is_committed_as_it_would_have_been() {
    let roots = [DataRoot::new(), DataRoot::new()];
    let apps = roots.each_ref().map(|root| {
        let app = root.open();
        create_docs(&app);
        app.set_postings_disk_enabled(DOCS, true);
        app.set_merge_fanin_override(DOCS, 64);
        app
    });
    let mut pieces = 0;
    for round in 0..4 {
        for app in &apps {
            for part in 0..3 {
                let from = round * 300 + part * 100;
                app.apply_document_writes(numbered(from..from + 100));
                publish_only(app);
            }
            app.apply_document_writes(vec![delete_op(&format!("n{}", round * 300 + 7))]);
            publish_only(app);
        }
        // The first index only.
        let writer = apps[0].writer_of(DOCS).unwrap();
        let committed = manifest(&roots[0]).source_len;
        apps[0].run_syncs(DOCS, &writer, 0).unwrap();
        let ahead = writer.synced().source.between(committed, u64::MAX);
        pieces += ahead.len();
        for app in &apps {
            app.refresh_index(DOCS).unwrap();
        }
        let [synced, plain] = roots.each_ref().map(manifest);
        for piece in &ahead {
            assert!(synced.source_chunks.contains(piece), "hashed twice");
        }
        assert_eq!(synced.source_len, plain.source_len);
        // Hashes taken ahead are those of the bytes of the committed files.
        for (root, manifest) in roots.iter().zip([&synced, &plain]) {
            for segment in &manifest.segments {
                for file in segment.postings.iter().chain(&segment.subfields) {
                    let found =
                        surch_store::persist::PersistedFile::describe(&index_dir(root), &file.name);
                    assert_eq!(&found.unwrap(), file);
                }
            }
        }
        assert!(writer
            .synced()
            .source
            .between(synced.source_len, u64::MAX)
            .is_empty());
    }
    assert!(pieces > 4, "{pieces} pieces of the source synced ahead");
    let live = apps.each_ref().map(observe);
    assert_eq!(live[0], live[1]);
    drop(apps);
    for (root, live) in roots.iter().zip(&live) {
        assert_no_orphans(root);
        assert_eq!(&observe(&root.open()), live);
    }
}

/// The disk refused data in the background. The commit that follows cannot
/// learn it from its own `fsync`: it fails, and so does every later one, while
/// the index goes on serving. A restart is back at the last commit.
#[test]
fn a_failed_background_sync_fails_the_commits() {
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    app.refresh_index(DOCS).unwrap();
    let committed = observe(&app);
    change_old_versions(&app);
    let writer = app.writer_of(DOCS).unwrap();
    let refused = || Err(std::io::Error::other("no space"));
    let noted = writer
        .sync_faults
        .sync(std::path::Path::new("spill"), refused);
    assert!(noted.is_err());
    for _ in 0..2 {
        let error = app.refresh_index(DOCS).unwrap_err();
        let RefreshError::Persist(error) = error else {
            panic!("{error:?}");
        };
        assert!(error.to_string().contains("spill: no space"), "{error}");
        assert_changed_published(&app);
    }
    assert!(app.pin_index_for_snapshot(DOCS).is_err());
    drop((writer, app));
    assert_eq!(observe(&root.open()), committed);
}

/// The same for the `fsync` of a commit: the next one could succeed although
/// the system dropped the bytes. A file that is not there is no such failure.
#[test]
fn a_failed_commit_sync_fails_the_later_commits() {
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    app.refresh_index(DOCS).unwrap();
    let committed = observe(&app);
    change_old_versions(&app);
    let writer = app.writer_of(DOCS).unwrap();

    let missing = SourceSegment::default();
    assert!(missing.sync(&writer.sync_faults).is_err());
    assert!(missing.sync_written(&writer.sync_faults).is_err());
    writer.sync_faults.check(&root.0).expect("no data was lost");

    let refuse = Arc::clone(&writer.source().segment.refuse_sync);
    refuse.store(true, Ordering::Relaxed);
    assert!(app.refresh_index(DOCS).is_err());
    refuse.store(false, Ordering::Relaxed);
    for _ in 0..2 {
        let error = app.refresh_index(DOCS).unwrap_err();
        let RefreshError::Persist(error) = error else {
            panic!("{error:?}");
        };
        assert!(error.to_string().contains("no space"), "{error}");
        assert_changed_published(&app);
    }
    drop((writer, app));
    assert_eq!(observe(&root.open()), committed);
}

/// The same, by an `fsync` that is still running when the files of the commit
/// are written: the commit waits for its outcome, and no manifest names them.
#[test]
fn a_background_sync_that_fails_last_fails_the_commit() {
    let root = DataRoot::new();
    let (app, pause) = pause_app(root.open(), PausePoint::CommitManifest);
    app.apply_document_writes(OLD_IDS.map(old_version).to_vec());
    let before = manifest(&root).generation;
    let refresh = std::thread::spawn({
        let app = app.clone();
        move || app.refresh_index(DOCS)
    });
    pause.reached.recv().unwrap();
    let (start, started) = mpsc::channel();
    let (fail, failing) = mpsc::channel();
    let writer = app.writer_of(DOCS).unwrap();
    let sync = std::thread::spawn(move || {
        writer.sync_faults.sync(std::path::Path::new("spill"), || {
            start.send(()).unwrap();
            failing.recv().unwrap();
            Err(std::io::Error::other("no space"))
        })
    });
    started.recv().unwrap();
    pause.resume.send(()).unwrap();
    std::thread::sleep(Duration::from_millis(100));
    assert!(!refresh.is_finished(), "did not wait");
    fail.send(()).unwrap();
    assert!(sync.join().unwrap().is_err());
    let refreshed = refresh.join().unwrap();
    assert!(
        matches!(refreshed, Err(RefreshError::Persist(_))),
        "{refreshed:?}"
    );
    assert_eq!(manifest(&root).generation, before);
    assert!(app.refresh_index(DOCS).is_err());
}

/// A commit that owns the index takes `synced` under the store lock. The lane
/// must not wait for the store with it in hand.
#[test]
fn the_sync_lane_waits_for_the_store_holding_nothing() {
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    let writer = app.writer_of(DOCS).unwrap();
    let store = app.store.write().unwrap();
    let plan = std::thread::spawn({
        let (app, writer) = (app.clone(), Arc::clone(&writer));
        move || app.plan_segment_sync(DOCS, &writer, 0).is_some()
    });
    std::thread::sleep(Duration::from_millis(200));
    assert!(!plan.is_finished(), "did not wait for the store");
    let free = writer.synced.try_lock().is_ok();
    drop(store);
    assert!(free, "held while waiting for the store");
    assert!(!plan.join().unwrap());
}

/// The sync lane has work all along, and threads look for more as every publish
/// does. Whoever owns the index commits it all the same.
#[test]
fn whoever_owns_the_index_commits_beside_the_sync_lane() {
    const ROUNDS: usize = 20;
    const OPERATIONS: [&str; 4] = ["settings", "mapping", "create", "snapshot"];
    let root = DataRoot::new();
    let app = root.open();
    create_docs(&app);
    app.set_postings_disk_enabled(DOCS, true);
    let done = Arc::new(AtomicBool::new(false));
    let background = |work: fn(&AppState, &Arc<IndexWriter>)| {
        let (app, done) = (app.clone(), Arc::clone(&done));
        std::thread::spawn(move || {
            while !done.load(Ordering::Relaxed) {
                work(&app, &app.writer_of(DOCS).unwrap());
            }
        })
    };
    let lanes = [
        background(|app, writer| app.run_syncs(DOCS, writer, 0).unwrap()),
        background(|app, writer| drop(app.plan_segment_sync(DOCS, writer, 0))),
    ];
    let (finish, finished) = mpsc::channel();
    let owner = std::thread::spawn({
        let app = app.clone();
        move || {
            for at in 0..ROUNDS * OPERATIONS.len() {
                app.apply_document_writes(numbered(at * 20..at * 20 + 20));
                publish_only(&app);
                let operation = OPERATIONS[at % OPERATIONS.len()];
                match operation {
                    "settings" => set_refresh_interval(&app, json!("1h")),
                    "mapping" => {
                        let field = FieldMapping::new(FieldType::Keyword, None);
                        let fields = [(format!("late{at}"), field)];
                        app.merge_field_mappings(DOCS, &fields).unwrap();
                    }
                    "create" => create_docs(&app),
                    _ => drop(app.pin_index_for_snapshot(DOCS).unwrap()),
                }
                finish.send(operation).unwrap();
            }
        }
    });
    for at in 0..ROUNDS * OPERATIONS.len() {
        let expected = OPERATIONS[at % OPERATIONS.len()];
        let operation = finished.recv_timeout(Duration::from_secs(60));
        assert_eq!(operation, Ok(expected), "operation {at} is stuck");
    }
    done.store(true, Ordering::Relaxed);
    owner.join().unwrap();
    lanes.into_iter().for_each(|lane| lane.join().unwrap());
    app.refresh_index(DOCS).unwrap();
    assert_no_orphans(&root);
    let last = observe(&app);
    assert_eq!(last.count as usize, 20 * ROUNDS * OPERATIONS.len());
    drop(app);
    assert_eq!(observe(&root.open()), last);
}
