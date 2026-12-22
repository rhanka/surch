//! Lot M2 integration tests (`.design-review.md` §5 M2, `.design-fable.md` §6.1/§6.2 W2):
//!
//! - **T-diff (serial schedules)**: deterministic seeded RNG state machine
//!   interleaving `index`, `create`, `update` (partial / upsert / noop),
//!   `delete`, conditional writes (`if_seq_no` / `if_primary_term`), multi-op
//!   batches with intra-batch supersession, dynamic fields, publish, merge,
//!   densify, commit/reopen, and scroll pinning against both a `BTreeMap` model
//!   and a mono-segment serial `AppState` oracle.
//! - **Delete then recreate**: `_version` and `_seq_no` go on across publishes,
//!   densifies and a reopen.
//! - **Terms aggregation after an overwrite**, with no explicit refresh.
//! - **T-crash**: crash-before-commit with unpublished generations, with
//!   published-uncommitted generations (segments + id layers + dead bits +
//!   pending tombstones), and between persist steps (orphan files, unrenamed
//!   `MANIFEST.tmp`, trailing `source.dat` bytes), verified across RAM and each
//!   `SURCH_POSTINGS_DISK`, `SURCH_PREFIX_DISK`, `SURCH_IDMAP_DISK` mode.
//! - **M2 invariants**: small-index merge-on-publish stays mono-segment,
//!   large-segment tail + small delta publishes O(delta) without merging the
//!   large segment, and the published `DocumentIndex` never holds a dirty
//!   `PostingsBuilder`.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use axum::body::{to_bytes, Body};
use axum::http::{Method, Request, StatusCode};
use serde_json::{json, Value};
use surch_api::state::{
    set_idmap_disk_override, set_prefix_disk_override, AppState, ConditionalWrite,
    DocumentRevision, DocumentUpdate, DocumentWriteError, DocumentWriteOperation,
    DocumentWriteOutcome, DocumentWriteResult,
};
use surch_api::{app_router_with_state, AppRouterState};
use surch_index::mapping::{AnalyzerName, FieldMapping, FieldPrefixes, FieldType, IndexMapping};
use tower::ServiceExt;

/// Hand-rolled seeded splitmix64 RNG (`proptest`/`loom` are not in the workspace).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

struct TempTestDir(PathBuf);

impl TempTestDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "surch-m2-{tag}-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create test temp dir");
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempTestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Process-global guard for the `PREFIX_DISK_OVERRIDE` / `IDMAP_DISK_OVERRIDE`
/// hooks used in `T-crash`.
static DISK_OVERRIDE_LOCK: Mutex<()> = Mutex::new(());

struct DiskOverrideGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl DiskOverrideGuard {
    fn set(prefix_disk: bool, idmap_disk: bool) -> Self {
        let lock = DISK_OVERRIDE_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        set_prefix_disk_override(Some(prefix_disk));
        set_idmap_disk_override(Some(idmap_disk));
        Self { _lock: lock }
    }
}

impl Drop for DiskOverrideGuard {
    fn drop(&mut self) {
        set_prefix_disk_override(None);
        set_idmap_disk_override(None);
    }
}

fn test_mapping() -> IndexMapping {
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping(
        "name",
        FieldMapping::new(FieldType::Text, Some(AnalyzerName::Standard))
            .with_index_prefixes(Some(FieldPrefixes {
                min_chars: 2,
                max_chars: 5,
            }))
            .with_subfields(BTreeMap::from([(
                "raw".to_owned(),
                FieldMapping::new(FieldType::Keyword, None),
            )])),
    );
    mapping.set_field_mapping("city", FieldMapping::new(FieldType::Keyword, None));
    mapping.set_field_mapping("score_tag", FieldMapping::new(FieldType::Integer, None));
    mapping
}

async fn search_json(router: &axum::Router, index: &str, body: Value) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/{index}/_search"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("build search request"),
        )
        .await
        .expect("search router");
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("read body");
    serde_json::from_slice(&bytes).expect("valid search json")
}

fn hit_ids(body: &Value) -> BTreeSet<String> {
    body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("_id").to_owned())
        .collect()
}

fn agg_buckets(body: &Value) -> BTreeMap<String, u64> {
    body["aggregations"]["by_city"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .map(|b| {
            (
                b["key"].as_str().expect("key").to_owned(),
                b["doc_count"].as_u64().expect("doc_count"),
            )
        })
        .collect()
}

const NAMES: &[&str] = &[
    "dupont", "dupre", "martin", "martinez", "bernard", "philippe", "robert", "laurent",
];
const CITIES: &[&str] = &["paris", "lyon", "lille", "nantes", "bordeaux"];

fn make_doc(rng: &mut Rng, step: usize, dynamic_extra: bool) -> Value {
    let n1 = NAMES[rng.below(NAMES.len() as u64) as usize];
    let n2 = NAMES[rng.below(NAMES.len() as u64) as usize];
    let city = CITIES[rng.below(CITIES.len() as u64) as usize];
    let tag = (step % 17) as i64;
    if dynamic_extra {
        json!({
            "name": format!("{n1} {n2}"),
            "city": city,
            "score_tag": tag,
            "extra_dyn": format!("dyn_{}", step % 5),
        })
    } else {
        json!({
            "name": format!("{n1} {n2}"),
            "city": city,
            "score_tag": tag,
        })
    }
}

/// Reference BTreeMap model tracking exact live documents, deleted versions,
/// and gap-free monotonic `_seq_no` for T-diff.
#[derive(Default)]
struct Model {
    live: BTreeMap<String, (Value, DocumentRevision)>,
    deleted_version: BTreeMap<String, u64>,
    next_seq_no: u64,
}

fn cond_satisfied(c: ConditionalWrite, current: Option<DocumentRevision>) -> bool {
    c.primary_term == 1
        && current.is_some_and(|cur| u64::try_from(c.seq_no).is_ok_and(|s| s == cur.seq_no))
}

impl Model {
    fn apply_op(
        &mut self,
        op: &DocumentWriteOperation,
        cond: Option<ConditionalWrite>,
    ) -> Result<(DocumentWriteOutcome, DocumentRevision), DocumentWriteError> {
        match op {
            DocumentWriteOperation::Index { id, source, .. } => {
                let current = self.live.get(id).map(|(_, r)| *r);
                if let Some(c) = cond {
                    if !cond_satisfied(c, current) {
                        return Err(DocumentWriteError::SequenceConflict {
                            required: c,
                            current,
                        });
                    }
                }
                let seq_no = self.next_seq_no;
                self.next_seq_no += 1;
                let (outcome, version) = match current {
                    Some(prev) => (DocumentWriteOutcome::Updated, prev.version + 1),
                    None => (
                        DocumentWriteOutcome::Created,
                        self.deleted_version.remove(id).map_or(1, |v| v + 1),
                    ),
                };
                let rev = DocumentRevision { version, seq_no };
                self.live.insert(id.clone(), (source.clone(), rev));
                Ok((outcome, rev))
            }
            DocumentWriteOperation::Create { id, source, .. } => {
                let current = self.live.get(id).map(|(_, r)| *r);
                if let Some(c) = cond {
                    if !cond_satisfied(c, current) {
                        return Err(DocumentWriteError::SequenceConflict {
                            required: c,
                            current,
                        });
                    }
                }
                if let Some(prev) = current {
                    return Err(DocumentWriteError::VersionConflict {
                        version: prev.version,
                    });
                }
                let seq_no = self.next_seq_no;
                self.next_seq_no += 1;
                let version = self.deleted_version.remove(id).map_or(1, |v| v + 1);
                let rev = DocumentRevision { version, seq_no };
                self.live.insert(id.clone(), (source.clone(), rev));
                Ok((DocumentWriteOutcome::Created, rev))
            }
            DocumentWriteOperation::Delete { id, .. } => {
                let current = self.live.get(id).map(|(_, r)| *r);
                if let Some(c) = cond {
                    if !cond_satisfied(c, current) {
                        return Err(DocumentWriteError::SequenceConflict {
                            required: c,
                            current,
                        });
                    }
                }
                let seq_no = self.next_seq_no;
                self.next_seq_no += 1;
                let (outcome, prev_v) = match self.live.remove(id) {
                    Some((_, rev)) => (DocumentWriteOutcome::Deleted, rev.version),
                    None => (
                        DocumentWriteOutcome::NotFound,
                        self.deleted_version.get(id).copied().unwrap_or(0),
                    ),
                };
                let rev = DocumentRevision {
                    version: prev_v + 1,
                    seq_no,
                };
                self.deleted_version.insert(id.clone(), rev.version);
                Ok((outcome, rev))
            }
            DocumentWriteOperation::Update { id, change, .. } => {
                let current = self.live.get(id).map(|(_, r)| *r);
                if let Some(c) = cond {
                    if current.is_some() && !cond_satisfied(c, current) {
                        return Err(DocumentWriteError::SequenceConflict {
                            required: c,
                            current,
                        });
                    }
                }
                if let Some((existing_src, prev_rev)) = self.live.get(id).cloned() {
                    let mut merged = existing_src.as_object().expect("obj").clone();
                    let mut changed = false;
                    for (k, v) in &change.doc {
                        if merged.get(k) != Some(v) {
                            merged.insert(k.clone(), v.clone());
                            changed = true;
                        }
                    }
                    if change.detect_noop && !changed {
                        return Ok((DocumentWriteOutcome::Noop, prev_rev));
                    }
                    let seq_no = self.next_seq_no;
                    self.next_seq_no += 1;
                    let rev = DocumentRevision {
                        version: prev_rev.version + 1,
                        seq_no,
                    };
                    self.live.insert(id.clone(), (Value::Object(merged), rev));
                    Ok((DocumentWriteOutcome::Updated, rev))
                } else if let Some(upsert) = &change.upsert {
                    let seq_no = self.next_seq_no;
                    self.next_seq_no += 1;
                    let version = self.deleted_version.remove(id).map_or(1, |v| v + 1);
                    let rev = DocumentRevision { version, seq_no };
                    self.live
                        .insert(id.clone(), (Value::Object(upsert.clone()), rev));
                    Ok((DocumentWriteOutcome::Created, rev))
                } else {
                    Err(DocumentWriteError::DocumentMissing)
                }
            }
            DocumentWriteOperation::CreateWithGeneratedId { .. } => {
                unreachable!("T-diff uses explicit ids")
            }
        }
    }

    fn expected_city_buckets(&self) -> BTreeMap<String, u64> {
        let mut counts = BTreeMap::new();
        for (doc, _) in self.live.values() {
            if let Some(city) = doc.get("city").and_then(Value::as_str) {
                *counts.entry(city.to_owned()).or_insert(0) += 1;
            }
        }
        counts
    }

    fn expected_term_hits(&self, token: &str) -> BTreeSet<String> {
        self.live
            .iter()
            .filter_map(|(id, (doc, _))| {
                let name = doc.get("name")?.as_str()?;
                name.split_whitespace()
                    .any(|t| t == token)
                    .then(|| id.clone())
            })
            .collect()
    }

    fn expected_prefix_hits(&self, prefix: &str) -> BTreeSet<String> {
        self.live
            .iter()
            .filter_map(|(id, (doc, _))| {
                let name = doc.get("name")?.as_str()?;
                name.split_whitespace()
                    .any(|t| t.starts_with(prefix))
                    .then(|| id.clone())
            })
            .collect()
    }
}

/// T-diff (M2, `.design-review.md` §5 / `.design-fable.md` §6.1):
/// Serial schedules with seeded RNG interleaving single/batch writes,
/// overwrites, deletes, creates, partial `_update` (incl. noop & upsert),
/// conditional writes, intra-batch supersession, dynamic fields, budget
/// rotations, small-index merges, densifies, scrolls, and commits/reopens.
/// Checks real-time GET after EVERY sequenced op (before publish), and exact
/// `_count`, GET, term/prefix/fuzzy/aggregation hit sets vs BOTH the BTreeMap
/// model AND a mono-segment serial oracle after EVERY publish.
#[tokio::test]
async fn t_diff_serial_schedules_match_btree_and_mono_oracle() {
    const INDEX: &str = "tdiff";
    const KEY_SPACE: usize = 36;

    for &disk_enabled in &[false, true] {
        let dir = TempTestDir::new(if disk_enabled {
            "tdiff-disk"
        } else {
            "tdiff-ram"
        });
        let mut rng = Rng(0x7D1F_F000_0001 ^ u64::from(disk_enabled));

        let mut sut = AppState::open_with_data_dir(dir.path()).expect("open sut dir");
        sut.create_index(INDEX, Some(test_mapping()), json!({}), BTreeMap::new());
        sut.set_postings_disk_enabled(INDEX, disk_enabled);
        // Tiny budgets so rotation, tiered merge, merge-on-publish, and densify
        // all fire repeatedly during the schedule.
        sut.set_flush_budget_bytes_override(INDEX, Some(1024));
        sut.set_densify_budget_docs_override(INDEX, Some(12));
        sut.set_merge_fanin_override(INDEX, 3);
        sut.set_merge_floor_docs_override(INDEX, 8);

        let oracle = AppState::default();
        oracle.create_index(INDEX, Some(test_mapping()), json!({}), BTreeMap::new());
        oracle.set_postings_disk_enabled(INDEX, false);
        oracle.set_flush_budget_bytes_override(INDEX, None);
        oracle.set_densify_budget_docs_override(INDEX, None);
        oracle.set_merge_fanin_override(INDEX, 0);

        let mut model = Model::default();
        let mut pinned_scrolls: Vec<(String, u64, BTreeMap<String, Value>)> = Vec::new();
        let mut router_sut = app_router_with_state(AppRouterState {
            app: sut.clone(),
            ..Default::default()
        });
        let router_oracle = app_router_with_state(AppRouterState {
            app: oracle.clone(),
            ..Default::default()
        });

        for step in 0..220usize {
            // Build a batch of 1..=6 ops (mixing single-op and multi-op batches
            // including intra-batch overwrite/delete supersession).
            let batch_len = 1 + (rng.below(6) as usize);
            let mut batch: Vec<(DocumentWriteOperation, Option<ConditionalWrite>)> =
                Vec::with_capacity(batch_len);
            let add_dynamic = step == 75;

            for item in 0..batch_len {
                let id = format!("k{}", rng.below(KEY_SPACE as u64));
                let pick = rng.below(100);
                let op = if pick < 45 {
                    DocumentWriteOperation::Index {
                        index: INDEX.to_owned(),
                        id,
                        source: make_doc(&mut rng, step * 10 + item, add_dynamic && item == 0),
                    }
                } else if pick < 60 {
                    DocumentWriteOperation::Create {
                        index: INDEX.to_owned(),
                        id,
                        source: make_doc(&mut rng, step * 10 + item, false),
                    }
                } else if pick < 78 {
                    DocumentWriteOperation::Delete {
                        index: INDEX.to_owned(),
                        id,
                    }
                } else {
                    let mut doc = serde_json::Map::new();
                    let new_city = CITIES[rng.below(CITIES.len() as u64) as usize];
                    doc.insert("city".to_owned(), json!(new_city));
                    let upsert = if rng.below(3) == 0 {
                        make_doc(&mut rng, step * 10 + item, false)
                            .as_object()
                            .cloned()
                    } else {
                        None
                    };
                    DocumentWriteOperation::Update {
                        index: INDEX.to_owned(),
                        id,
                        change: DocumentUpdate {
                            doc,
                            upsert,
                            doc_as_upsert: false,
                            detect_noop: rng.below(2) == 0,
                        },
                    }
                };
                // 15% of ops carry an `if_seq_no` / `if_primary_term` check
                // (half matching current, half stale to exercise 409 conflicts).
                let cond = if rng.below(100) < 15 {
                    let target_id = match &op {
                        DocumentWriteOperation::Index { id, .. }
                        | DocumentWriteOperation::Create { id, .. }
                        | DocumentWriteOperation::Delete { id, .. }
                        | DocumentWriteOperation::Update { id, .. } => id.as_str(),
                        DocumentWriteOperation::CreateWithGeneratedId { .. } => unreachable!(),
                    };
                    let seq_no = if rng.below(2) == 0 {
                        model.live.get(target_id).map_or(0, |(_, rev)| rev.seq_no)
                    } else {
                        999_999
                    };
                    Some(ConditionalWrite {
                        seq_no: seq_no as i64,
                        primary_term: 1,
                    })
                } else {
                    None
                };
                batch.push((op, cond));
            }

            // Apply to model, SUT, and mono-segment oracle.
            let expected: Vec<_> = batch
                .iter()
                .map(|(op, cond)| model.apply_op(op, *cond))
                .collect();
            let sut_res = sut.apply_conditional_document_writes(batch.clone());
            let oracle_res = oracle.apply_conditional_document_writes(batch);

            // Per-item results (outcome, version, seq_no, conflict error) must
            // match BOTH the BTreeMap model AND the serial oracle verbatim.
            assert_eq!(
                sut_res, oracle_res,
                "disk={disk_enabled} step {step}: SUT vs oracle results diverged"
            );
            for (i, (res, exp)) in sut_res.iter().zip(expected.iter()).enumerate() {
                match (res, exp) {
                    (
                        DocumentWriteResult::Applied {
                            outcome, revision, ..
                        },
                        Ok((exp_outcome, exp_rev)),
                    ) => {
                        assert_eq!(
                            (outcome, revision),
                            (exp_outcome, exp_rev),
                            "disk={disk_enabled} step {step} item {i}: applied mismatch"
                        );
                    }
                    (DocumentWriteResult::Failed { error, .. }, Err(exp_err)) => {
                        assert_eq!(
                            error, exp_err,
                            "disk={disk_enabled} step {step} item {i}: error mismatch"
                        );
                    }
                    _ => panic!(
                        "disk={disk_enabled} step {step} item {i}: result={res:?} expected={exp:?}"
                    ),
                }
            }

            // BEFORE publish: real-time GET must match the model on every key!
            for k in 0..KEY_SPACE {
                let id = format!("k{k}");
                let expected_doc = model.live.get(&id).map(|(s, _)| s.clone());
                assert_eq!(
                    sut.get_document(INDEX, &id),
                    expected_doc,
                    "disk={disk_enabled} step {step}: real-time GET({id}) before publish"
                );
            }

            // Periodically trigger publish (read-triggered), check full parity
            // across count/GET/term/prefix/fuzzy/agg, and occasionally pin a
            // scroll or commit+reopen!
            let do_check = step % 7 == 0 || step == 219;
            if !do_check {
                continue;
            }

            sut.ensure_terms_ready(INDEX);
            oracle.ensure_terms_ready(INDEX);

            // 1. Exact _count.
            assert_eq!(
                sut.count(INDEX),
                model.live.len() as u64,
                "disk={disk_enabled} step {step}: _count mismatch"
            );
            assert_eq!(sut.count(INDEX), oracle.count(INDEX));

            // 2. Term hits, prefix hits, fuzzy hits, and terms aggregation.
            for token in ["dupont", "martin", "robert"] {
                let sut_hits: BTreeSet<String> = sut
                    .documents_for_term(INDEX, "name", token)
                    .into_iter()
                    .collect();
                assert_eq!(
                    sut_hits,
                    model.expected_term_hits(token),
                    "disk={disk_enabled} step {step}: term({token}) vs model"
                );
                let oracle_hits: BTreeSet<String> = oracle
                    .documents_for_term(INDEX, "name", token)
                    .into_iter()
                    .collect();
                assert_eq!(sut_hits, oracle_hits);
            }

            for prefix in ["du", "mar", "ph"] {
                let q = json!({
                    "size": KEY_SPACE * 2,
                    "query": { "prefix": { "name": prefix } }
                });
                let sut_body = search_json(&router_sut, INDEX, q.clone()).await;
                let oracle_body = search_json(&router_oracle, INDEX, q).await;
                let sut_ids = hit_ids(&sut_body);
                assert_eq!(
                    sut_ids,
                    model.expected_prefix_hits(prefix),
                    "disk={disk_enabled} step {step}: prefix({prefix}) vs model"
                );
                assert_eq!(sut_ids, hit_ids(&oracle_body));
            }

            let fuzzy_q = json!({
                "size": KEY_SPACE * 2,
                "query": { "match": { "name": { "query": "dupon", "fuzziness": 1 } } }
            });
            let sut_fuzzy = search_json(&router_sut, INDEX, fuzzy_q.clone()).await;
            let oracle_fuzzy = search_json(&router_oracle, INDEX, fuzzy_q).await;
            assert_eq!(
                hit_ids(&sut_fuzzy),
                hit_ids(&oracle_fuzzy),
                "disk={disk_enabled} step {step}: fuzzy hit-set vs oracle"
            );

            let agg_q = json!({
                "size": 0,
                "aggs": { "by_city": { "terms": { "field": "city", "size": 10 } } }
            });
            let sut_agg = search_json(&router_sut, INDEX, agg_q.clone()).await;
            let oracle_agg = search_json(&router_oracle, INDEX, agg_q).await;
            assert_eq!(
                agg_buckets(&sut_agg),
                model.expected_city_buckets(),
                "disk={disk_enabled} step {step}: city agg vs model"
            );
            assert_eq!(agg_buckets(&sut_agg), agg_buckets(&oracle_agg));

            // 3. Open a scroll every ~35 steps and verify previously pinned
            //    scrolls stay completely isolated across subsequent writes,
            //    merges, and densifies.
            if step % 35 == 0 && pinned_scrolls.len() < 3 && !model.live.is_empty() {
                let resp = router_sut
                    .clone()
                    .oneshot(
                        Request::builder()
                            .method(Method::POST)
                            .uri(format!("/{INDEX}/_search?scroll=2m"))
                            .header("content-type", "application/json")
                            .body(Body::from(
                                json!({"size": 1, "query": {"match_all": {}}}).to_string(),
                            ))
                            .expect("scroll open"),
                    )
                    .await
                    .expect("scroll router");
                assert_eq!(resp.status(), StatusCode::OK);
                let body: Value =
                    serde_json::from_slice(&to_bytes(resp.into_body(), usize::MAX).await.unwrap())
                        .unwrap();
                let scroll_id = body["_scroll_id"].as_str().expect("scroll_id").to_owned();
                let snapshot_docs: BTreeMap<String, Value> = model
                    .live
                    .iter()
                    .map(|(k, (v, _))| (k.clone(), v.clone()))
                    .collect();
                pinned_scrolls.push((scroll_id, model.live.len() as u64, snapshot_docs));
            }

            // 4. Periodically commit + reopen from disk and assert full parity.
            if step == 105 || step == 219 {
                // Drain and verify every pinned scroll before closing the process.
                for (scroll_id, expected_total, expected_docs) in pinned_scrolls.drain(..) {
                    let mut seen = BTreeMap::new();
                    let mut sid = scroll_id;
                    loop {
                        let resp = router_sut
                            .clone()
                            .oneshot(
                                Request::builder()
                                    .method(Method::POST)
                                    .uri("/_search/scroll")
                                    .header("content-type", "application/json")
                                    .body(Body::from(
                                        json!({"scroll": "2m", "scroll_id": sid}).to_string(),
                                    ))
                                    .expect("scroll page"),
                            )
                            .await
                            .expect("scroll router");
                        assert_eq!(resp.status(), StatusCode::OK);
                        let body: Value = serde_json::from_slice(
                            &to_bytes(resp.into_body(), usize::MAX).await.unwrap(),
                        )
                        .unwrap();
                        let hits = body["hits"]["hits"].as_array().expect("hits");
                        if hits.is_empty() {
                            break;
                        }
                        for h in hits {
                            let id = h["_id"].as_str().unwrap().to_owned();
                            seen.insert(id, h["_source"].clone());
                        }
                        sid = body["_scroll_id"].as_str().unwrap().to_owned();
                    }
                    // The initial page fetched 1 doc; remaining pages cover the rest.
                    assert_eq!(seen.len() as u64 + 1, expected_total);
                    for (id, src) in &seen {
                        assert_eq!(expected_docs.get(id), Some(src));
                    }
                }

                sut.refresh_index(INDEX).expect("commit sut");
                drop(router_sut);
                drop(sut);

                sut = AppState::open_with_data_dir(dir.path()).expect("reopen sut");
                sut.set_postings_disk_enabled(INDEX, disk_enabled);
                sut.set_flush_budget_bytes_override(INDEX, Some(1024));
                sut.set_densify_budget_docs_override(INDEX, Some(12));
                sut.set_merge_fanin_override(INDEX, 3);
                sut.set_merge_floor_docs_override(INDEX, 8);
                router_sut = app_router_with_state(AppRouterState {
                    app: sut.clone(),
                    ..Default::default()
                });

                assert_eq!(
                    sut.count(INDEX),
                    model.live.len() as u64,
                    "disk={disk_enabled} step {step}: reopened _count mismatch"
                );
                for k in 0..KEY_SPACE {
                    let id = format!("k{k}");
                    assert_eq!(
                        sut.get_document(INDEX, &id),
                        model.live.get(&id).map(|(s, _)| s.clone()),
                        "disk={disk_enabled} step {step}: reopened GET({id}) mismatch"
                    );
                }
            }
        }
    }
}

/// T-crash (M2, `.design-review.md` §5):
/// Crash before commit with:
/// (a) an unpublished generation (inserts, overwrites, deletes),
/// (b) published-uncommitted generations (segments + id layers + dead bits +
///     pending tombstones + inline merges/densify, never persisted),
/// (c) partial persist artifacts (orphan segment/id/meta files, unrenamed
///     `MANIFEST.tmp`, trailing uncommitted bytes appended to `source.dat`).
/// Reopen MUST equal the last committed generation with 0 ghosts and 0
/// resurrected tombstones, tested under RAM and every `*_DISK=1` flag.
#[tokio::test]
async fn t_crash_reopen_equals_last_commit_under_all_disk_modes() {
    const INDEX: &str = "crash";

    let modes = [
        ("ram", false, false, false),
        ("postings_disk", true, false, false),
        ("prefix_disk", false, true, false),
        ("idmap_disk", false, false, true),
        ("all_disk", true, true, true),
    ];

    for (label, postings_disk, prefix_disk, idmap_disk) in modes {
        let _guard = DiskOverrideGuard::set(prefix_disk, idmap_disk);
        let dir = TempTestDir::new(&format!("tcrash-{label}"));

        // --- Committed generation 1 (with live docs, an overwrite, and a tombstone) ---
        {
            let app = AppState::open_with_data_dir(dir.path()).expect("open fresh");
            app.create_index(INDEX, Some(test_mapping()), json!({}), BTreeMap::new());
            app.set_postings_disk_enabled(INDEX, postings_disk);
            app.set_flush_budget_bytes_override(INDEX, Some(512));
            app.set_densify_budget_docs_override(INDEX, Some(8));
            app.set_merge_fanin_override(INDEX, 4);

            let ops: Vec<_> = (0..20)
                .map(|i| DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: format!("doc-{i}"),
                    source: json!({
                        "name": format!("dupont alpha{i}"),
                        "city": if i % 2 == 0 { "paris" } else { "lyon" },
                        "score_tag": i,
                    }),
                })
                .collect();
            app.apply_document_writes(ops);
            // Overwrite doc-2 and delete doc-5 BEFORE commit.
            app.apply_document_writes(vec![
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: "doc-2".to_owned(),
                    source: json!({
                        "name": "martin committed",
                        "city": "lille",
                        "score_tag": 200,
                    }),
                },
                DocumentWriteOperation::Delete {
                    index: INDEX.to_owned(),
                    id: "doc-5".to_owned(),
                },
            ]);
            app.refresh_index(INDEX).expect("commit gen 1");
        }

        // Helper verifying reopened state matches committed gen 1 exactly.
        let verify_gen1 = |app: &AppState, phase: &str| {
            assert_eq!(app.count(INDEX), 19, "{label}/{phase}: count");
            assert_eq!(
                app.get_document(INDEX, "doc-5"),
                None,
                "{label}/{phase}: deleted doc-5 must not resurrect"
            );
            assert_eq!(
                app.get_document(INDEX, "doc-2").unwrap()["name"],
                "martin committed",
                "{label}/{phase}: doc-2 committed value"
            );
            assert_eq!(
                app.get_document(INDEX, "doc-0").unwrap()["name"],
                "dupont alpha0",
                "{label}/{phase}: doc-0 committed value"
            );
            assert_eq!(
                app.get_document(INDEX, "unpub-1"),
                None,
                "{label}/{phase}: unpublished doc must vanish"
            );
            assert_eq!(
                app.get_document(INDEX, "pub-uncommitted-1"),
                None,
                "{label}/{phase}: published-uncommitted doc must vanish"
            );
            let dupont_hits: BTreeSet<String> = app
                .documents_for_term(INDEX, "name", "dupont")
                .into_iter()
                .collect();
            assert!(
                !dupont_hits.contains("doc-5"),
                "{label}/{phase}: ghost in postings"
            );
            assert!(
                !dupont_hits.contains("doc-2"),
                "{label}/{phase}: old doc-2 in postings"
            );
            assert_eq!(dupont_hits.len(), 18, "{label}/{phase}: dupont hits");
            let martin_hits = app.documents_for_term(INDEX, "name", "martin");
            assert_eq!(martin_hits, vec!["doc-2"], "{label}/{phase}: martin hits");
        };

        // --- Crash case (a): unpublished generation dropped without commit ---
        {
            let app = AppState::open_with_data_dir(dir.path()).expect("reopen before (a)");
            assert_eq!(app.index_prefix_postings_on_disk(INDEX), prefix_disk);
            assert_eq!(app.index_id_maps_on_disk(INDEX), idmap_disk);
            verify_gen1(&app, "pre-a");

            app.set_postings_disk_enabled(INDEX, postings_disk);
            app.set_flush_budget_bytes_override(INDEX, None);
            // Write into the unpublished generation (not published, not committed).
            app.apply_document_writes(vec![
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: "unpub-1".to_owned(),
                    source: json!({"name": "dupont ghost", "city": "paris", "score_tag": 999}),
                },
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: "doc-0".to_owned(),
                    source: json!({"name": "bernard overwritten", "city": "lyon", "score_tag": 998}),
                },
                DocumentWriteOperation::Delete {
                    index: INDEX.to_owned(),
                    id: "doc-2".to_owned(),
                },
            ]);
            // Real-time GET sees the uncommitted writes right before the crash.
            assert!(app.get_document(INDEX, "unpub-1").is_some());
            assert!(app.get_document(INDEX, "doc-2").is_none());
            // Drop without commit (simulates SIGKILL with unpublished generation).
        }
        {
            let app = AppState::open_with_data_dir(dir.path()).expect("reopen after (a)");
            verify_gen1(&app, "after-crash-a");
        }

        // --- Crash case (b): published-uncommitted generations dropped without commit ---
        {
            let app = AppState::open_with_data_dir(dir.path()).expect("reopen before (b)");
            app.set_postings_disk_enabled(INDEX, postings_disk);
            app.set_flush_budget_bytes_override(INDEX, Some(256));
            app.set_densify_budget_docs_override(INDEX, Some(5));
            app.set_merge_fanin_override(INDEX, 2);

            for wave in 0..4 {
                let ops: Vec<_> = (0..6)
                    .map(|j| DocumentWriteOperation::Index {
                        index: INDEX.to_owned(),
                        id: format!("pub-uncommitted-{}", wave * 6 + j),
                        source: json!({
                            "name": "dupont transient",
                            "city": "nantes",
                            "score_tag": wave * 10 + j,
                        }),
                    })
                    .collect();
                app.apply_document_writes(ops);
                // Force publish (segments + id layers + dead bits + tombstones +
                // inline merges & densifies), STILL without calling refresh_index!
                app.ensure_terms_ready(INDEX);
            }
            // Also overwrite & delete committed docs and publish them!
            app.apply_document_writes(vec![
                DocumentWriteOperation::Delete {
                    index: INDEX.to_owned(),
                    id: "doc-0".to_owned(),
                },
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: "doc-5".to_owned(),
                    source: json!({"name": "dupont recreated", "city": "paris", "score_tag": 55}),
                },
            ]);
            app.ensure_terms_ready(INDEX);
            assert!(app.get_document(INDEX, "doc-0").is_none());
            assert!(app.get_document(INDEX, "doc-5").is_some());
            // Drop without calling refresh_index (simulates SIGKILL with published-uncommitted state).
        }
        {
            let app = AppState::open_with_data_dir(dir.path()).expect("reopen after (b)");
            verify_gen1(&app, "after-crash-b");
        }

        // --- Crash case (c): partial persist artifacts + trailing source.dat bytes ---
        {
            let idx_dir = dir.path().join("indices").join(format!("i-{INDEX}"));
            std::fs::write(idx_dir.join("seg-99999999.seg"), b"orphan-seg").expect("orphan seg");
            std::fs::write(idx_dir.join("seg-99999999.pst"), b"orphan-pst").expect("orphan pst");
            std::fs::write(idx_dir.join("meta-99999999.meta"), b"orphan-meta")
                .expect("orphan meta");
            std::fs::write(idx_dir.join("ids-99999999.ids"), b"orphan-ids").expect("orphan ids");
            std::fs::write(
                idx_dir.join("MANIFEST.tmp.1234.5678.9"),
                b"half-written-manifest",
            )
            .expect("manifest tmp");
            let source_path = idx_dir.join("source.dat");
            let committed_len = std::fs::metadata(&source_path).expect("source meta").len();
            {
                let mut f = OpenOptions::new()
                    .append(true)
                    .open(&source_path)
                    .expect("open source.dat");
                f.write_all(b"uncommitted-trailing-bytes-from-crashed-generation")
                    .expect("append trailing");
                f.sync_all().expect("sync");
            }
            assert!(std::fs::metadata(&source_path).unwrap().len() > committed_len);

            let app = AppState::open_with_data_dir(dir.path()).expect("reopen after (c)");
            verify_gen1(&app, "after-crash-c");
            assert!(
                !idx_dir.join("seg-99999999.seg").exists(),
                "{label}: orphan .seg must be swept on reopen"
            );
            assert!(
                !idx_dir.join("MANIFEST.tmp.1234.5678.9").exists(),
                "{label}: MANIFEST.tmp.* must be swept on reopen"
            );
            assert_eq!(
                std::fs::metadata(&source_path).unwrap().len(),
                committed_len,
                "{label}: source.dat must truncate back to committed prefix"
            );

            // And writes + commit after recovery succeed cleanly!
            app.set_postings_disk_enabled(INDEX, postings_disk);
            app.index_document(
                INDEX,
                "post-recovery",
                json!({"name": "robert recovered", "city": "bordeaux", "score_tag": 77}),
            );
            app.refresh_index(INDEX).expect("post-recovery commit");
        }
        {
            let app = AppState::open_with_data_dir(dir.path()).expect("final reopen");
            assert_eq!(app.count(INDEX), 20, "{label}: post-recovery count");
            assert_eq!(
                app.documents_for_term(INDEX, "name", "recovered"),
                vec!["post-recovery"]
            );
        }
    }
}

/// M2 structural invariants:
/// - small indices stay mono-segment across repeated publish cycles (merge-on-publish);
/// - a large trailing segment + small delta publishes O(delta) without merging
///   the large segment;
/// - read-after-write after a bulk leaves zero `PostingsBuilder` resident on
///   the published `DocumentIndex`.
#[test]
fn m2_small_index_merge_on_publish_and_large_tail_delta_publish() {
    const INDEX: &str = "m2-inv";
    let app = AppState::default();
    app.create_index(INDEX, Some(test_mapping()), json!({}), BTreeMap::new());
    app.set_postings_disk_enabled(INDEX, false);
    app.set_merge_fanin_override(INDEX, 8);
    app.set_merge_floor_docs_override(INDEX, 64);

    // 5 write+search cycles of 10 docs each (50 <= floor 64) stay mono-segment.
    for wave in 0..5usize {
        let ops: Vec<_> = (0..10)
            .map(|i| DocumentWriteOperation::Index {
                index: INDEX.to_owned(),
                id: format!("s-{}", wave * 10 + i),
                source: json!({"name": "dupont", "city": "paris", "score_tag": i}),
            })
            .collect();
        app.apply_document_writes(ops);
        app.ensure_terms_ready(INDEX);
        assert_eq!(app.count(INDEX), ((wave + 1) * 10) as u64);
        assert_eq!(
            app.index_segment_count(INDEX),
            1,
            "wave {wave}: small index under floor must stay mono-segment"
        );
        let usage = app.index_memory_usage(INDEX).expect("usage");
        assert_eq!(
            usage.postings_builder_bytes, 0,
            "published DocumentIndex must never retain a PostingsBuilder"
        );
    }

    // Add a 100-doc generation (> floor 64): must NOT merge with the 50-doc
    // segment, and a subsequent 5-doc delta must NOT merge with the 100-doc
    // segment either.
    let large_ops: Vec<_> = (0..100)
        .map(|i| DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: format!("l-{i}"),
            source: json!({"name": "martin", "city": "lyon", "score_tag": i}),
        })
        .collect();
    app.apply_document_writes(large_ops);
    app.ensure_terms_ready(INDEX);
    assert_eq!(app.count(INDEX), 150);
    assert_eq!(app.index_segment_count(INDEX), 2);

    let delta_ops: Vec<_> = (0..5)
        .map(|i| DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: format!("d-{i}"),
            source: json!({"name": "robert", "city": "lille", "score_tag": i}),
        })
        .collect();
    app.apply_document_writes(delta_ops);
    app.ensure_terms_ready(INDEX);
    assert_eq!(app.count(INDEX), 155);
    assert_eq!(app.index_segment_count(INDEX), 3);
    assert_eq!(app.documents_for_term(INDEX, "name", "robert").len(), 5);
}

fn write(app: &AppState, index: &str, id: &str, source: Option<Value>) -> DocumentRevision {
    let (index, id) = (index.to_owned(), id.to_owned());
    let op = match source {
        Some(source) => DocumentWriteOperation::Index { index, id, source },
        None => DocumentWriteOperation::Delete { index, id },
    };
    match app.apply_document_writes(vec![op]).remove(0) {
        DocumentWriteResult::Applied { revision, .. } => revision,
        failed => panic!("write refused: {failed:?}"),
    }
}

/// A deleted `_id` written again goes on from the version of its delete, and
/// every write takes the next sequence number, wherever the publish falls.
#[test]
fn delete_then_recreate_across_a_publish_continues_the_revision() {
    const INDEX: &str = "recreate";
    let doc = |city: &str| Some(json!({"name": "dupont", "city": city}));

    #[derive(Debug, Clone, Copy)]
    enum Between {
        Nothing,
        Publish,
        Densify,
        Reopen,
    }
    for before_delete in [Between::Nothing, Between::Publish, Between::Densify] {
        for before_recreate in [
            Between::Nothing,
            Between::Publish,
            Between::Densify,
            Between::Reopen,
        ] {
            let label = format!("{before_delete:?} then {before_recreate:?}");
            let dir = TempTestDir::new("recreate");
            let mut app = AppState::open_with_data_dir(dir.path()).expect("open");
            app.create_index(INDEX, Some(test_mapping()), json!({}), BTreeMap::new());
            let go = |app: &mut AppState, step: Between| match step {
                Between::Nothing => {}
                Between::Publish => app.ensure_terms_ready(INDEX),
                Between::Densify => app.refresh_index(INDEX).expect("refresh"),
                Between::Reopen => {
                    app.refresh_index(INDEX).expect("commit");
                    // The data directory is locked by its one open state.
                    *app = AppState::default();
                    *app = AppState::open_with_data_dir(dir.path()).expect("reopen");
                }
            };
            let revision = |version, seq_no| DocumentRevision { version, seq_no };

            assert_eq!(write(&app, INDEX, "a", doc("paris")), revision(1, 0));
            assert_eq!(write(&app, INDEX, "b", doc("paris")), revision(1, 1));
            assert_eq!(write(&app, INDEX, "a", doc("lyon")), revision(2, 2));
            go(&mut app, before_delete);
            assert_eq!(write(&app, INDEX, "a", None), revision(3, 3), "{label}");
            go(&mut app, before_recreate);
            assert_eq!(app.get_document(INDEX, "a"), None, "{label}");
            assert_eq!(
                write(&app, INDEX, "a", doc("lille")),
                revision(4, 4),
                "{label}: the recreated document goes on from its delete"
            );
            go(&mut app, before_recreate);
            assert_eq!(
                write(&app, INDEX, "a", doc("nantes")),
                revision(5, 5),
                "{label}"
            );
            assert_eq!(write(&app, INDEX, "b", None), revision(2, 6), "{label}");
            assert_eq!(app.count(INDEX), 1, "{label}");
        }
    }
}

/// A terms aggregation right after an overwrite, with no refresh, counts the
/// new value and never the superseded one.
#[tokio::test]
async fn terms_aggregation_after_an_overwrite_drops_the_old_value() {
    const INDEX: &str = "agg-overwrite";
    let app = AppState::default();
    app.create_index(INDEX, Some(test_mapping()), json!({}), BTreeMap::new());
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    let buckets = || async {
        agg_buckets(
            &search_json(
                &router,
                INDEX,
                json!({"size": 0, "aggs": {"by_city": {"terms": {"field": "city"}}}}),
            )
            .await,
        )
    };
    let expected = |pairs: &[(&str, u64)]| -> BTreeMap<String, u64> {
        pairs.iter().map(|(k, n)| ((*k).to_owned(), *n)).collect()
    };
    for (id, city) in [("a", "paris"), ("b", "lyon"), ("c", "lyon")] {
        write(&app, INDEX, id, Some(json!({"name": id, "city": city})));
    }
    // Overwritten before any publish, then across one, then after a refresh.
    write(
        &app,
        INDEX,
        "a",
        Some(json!({"name": "a", "city": "lille"})),
    );
    assert_eq!(buckets().await, expected(&[("lille", 1), ("lyon", 2)]));
    write(
        &app,
        INDEX,
        "a",
        Some(json!({"name": "a", "city": "nantes"})),
    );
    assert_eq!(buckets().await, expected(&[("lyon", 2), ("nantes", 1)]));
    app.refresh_index(INDEX).expect("refresh");
    write(
        &app,
        INDEX,
        "b",
        Some(json!({"name": "b", "city": "nantes"})),
    );
    assert_eq!(buckets().await, expected(&[("lyon", 1), ("nantes", 2)]));
    write(&app, INDEX, "c", None);
    assert_eq!(buckets().await, expected(&[("nantes", 2)]));
}

/// Prefix postings brought back by a reopen precede the ones published after
/// it: the next commit writes them in ascending doc-id order, so the index
/// opens again and finds both.
#[tokio::test]
async fn prefixes_written_after_a_reopen_survive_the_next_one() {
    const INDEX: &str = "prefix-reopen";
    for prefix_disk in [false, true] {
        let _mode = DiskOverrideGuard::set(prefix_disk, false);
        let dir = TempTestDir::new("prefix-reopen");
        let mut expected = BTreeSet::new();
        for round in 0..4 {
            let app = AppState::open_with_data_dir(dir.path()).expect("open");
            if round == 0 {
                app.create_index(INDEX, Some(test_mapping()), json!({}), BTreeMap::new());
            }
            for id in [format!("{round}-a"), format!("{round}-b")] {
                write(&app, INDEX, &id, Some(json!({"name": "dupont"})));
                app.ensure_terms_ready(INDEX);
                expected.insert(id);
            }
            app.refresh_index(INDEX).expect("commit");
            let router = app_router_with_state(AppRouterState {
                app,
                ..Default::default()
            });
            let query = json!({"query": {"prefix": {"name": "dup"}}, "size": 100});
            let found = hit_ids(&search_json(&router, INDEX, query).await);
            assert_eq!(found, expected, "prefix_disk={prefix_disk} round {round}");
        }
    }
}
