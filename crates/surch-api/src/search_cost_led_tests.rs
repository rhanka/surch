use super::*;
use crate::state::{
    inject_term_read_error_for_field_for_test, DocumentWriteOperation, DocumentWriteResult,
};
use surch_index::mapping::{FieldMapping, FieldPrefixes};
use surch_index::postings::PostingsDecodeWork;

const INDEX: &str = "synthetic";

#[derive(Clone, Copy, Debug)]
enum Layout {
    Disk,
    Ram,
    MultiSegment,
}

fn fixture(layout: Layout, count: usize) -> AppState {
    let state = AppState::default();
    build_fixture(&state, layout, count);
    state
}

fn build_fixture(state: &AppState, layout: Layout, count: usize) {
    let mut mapping = IndexMapping::new();
    for field in ["category", "region"] {
        mapping.set_field_mapping(field, FieldMapping::new(FieldType::Keyword, None));
    }
    let mut label = FieldMapping::new(FieldType::Text, None);
    label.fields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None),
    );
    mapping.set_field_mapping("label", label);
    mapping.set_field_mapping("number", FieldMapping::new(FieldType::Integer, None));
    let mut dates = FieldMapping::new(FieldType::Text, None);
    dates.index_prefixes = Some(FieldPrefixes {
        min_chars: 2,
        max_chars: 5,
    });
    mapping.set_field_mapping("date", dates);
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, matches!(layout, Layout::Disk));
    state.set_merge_fanin_override(INDEX, 0);
    let segment_budget = matches!(layout, Layout::MultiSegment).then_some(1);
    state.set_flush_budget_bytes_override(INDEX, segment_budget);
    for start in (0..count).step_by(count.div_ceil(4)) {
        let end = (start + count.div_ceil(4)).min(count);
        let writes = (start..end).map(|id| {
            let label = if id == 0 { "quartz" } else { ["amber green", "amber", "garnet"][id % 3] };
            DocumentWriteOperation::Index {
                index: INDEX.to_owned(),
                id: format!("doc-{id:06}"),
                source: json!({
                    "category": if id % 2 == 0 { "even" } else { "odd" },
                    "region": if id == 0 { "rare" } else { ["north", "south"][id % 2] },
                    "label": label,
                    "date": if id == 0 { "19000101".to_owned() } else { format!("20{:02}0101", id % 10) },
                    "number": id % 13,
                }),
                status: 201,
            }
        }).collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|result| { matches!(result, DocumentWriteResult::Applied { .. }) }));
    }
    state.refresh_index(INDEX);
    assert_eq!(
        state.index_segment_count(INDEX) > 1,
        segment_budget.is_some()
    );
    if matches!(layout, Layout::Disk) {
        assert!(state.index_disk_postings_bytes(INDEX).unwrap() > 0);
    }
}

// Deterministic generator. Vary the tree shape, each bool slot, the minimum
// should match, and which leaves are selective or absent on this fixture.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn pick<T: Copy>(&mut self, choices: &[T]) -> T {
        choices[self.below(choices.len())]
    }

    fn leaf(&mut self) -> Value {
        match self.below(7) {
            0 => json!({"term": {"region": self.pick(&["north", "south", "rare", "absent"])}}),
            1 => json!({"term": {"category": self.pick(&["even", "odd"])}}),
            2 => json!({"match": {"label": {
                "query": self.pick(&["amber", "amber green", "quartz", "absent"]),
                "operator": self.pick(&["and", "or"])
            }}}),
            3 => json!({"prefix": {"date": self.pick(&["20", "2001", "190001", "19", "29"])}}),
            4 => json!({"fuzzy": {"label": {
                "value": self.pick(&["ambr", "garnet", "quarz", "absent"]),
                "fuzziness": self.pick(&[0, 1, 2])
            }}}),
            5 => json!({"range": {"number": {"gte": self.below(8), "lt": 8 + self.below(7)}}}),
            _ => json!({"match_all": {}}),
        }
    }

    fn tree(&mut self, depth: usize) -> Value {
        if depth == 0 {
            return self.leaf();
        }
        let mut clause = serde_json::Map::new();
        for slot in ["must", "filter", "should", "must_not"] {
            let children: Vec<_> = (0..self.below(4))
                .map(|_| match self.below(5) {
                    0 => self.tree(depth - 1),
                    1 => json!({"function_score": {"query": self.tree(depth - 1), "boost": 1.25}}),
                    _ => self.leaf(),
                })
                .collect();
            if slot == "should" && !children.is_empty() {
                clause.insert(
                    "minimum_should_match".to_owned(),
                    json!(self.below(children.len() + 1)),
                );
            }
            if !children.is_empty() {
                clause.insert(slot.to_owned(), json!(children));
            }
        }
        json!({"bool": clause})
    }
}

fn written_order<T>(run: impl FnOnce() -> T) -> T {
    let previous = WRITTEN_ORDER_CANDIDATES.replace(true);
    let result = run();
    WRITTEN_ORDER_CANDIDATES.set(previous);
    result
}

#[test]
fn differential_random_trees_preserve_order_totals_and_score_bits() {
    for layout in [Layout::Disk, Layout::Ram, Layout::MultiSegment] {
        let state = fixture(layout, 192);
        let indices = [INDEX.to_owned()];
        let mut random = Random(42);
        for case in 0..256 {
            let mut body = json!({
                "query": random.tree(3), "track_total_hits": true,
                "from": case % 4, "size": 32, "_source": false, "sort": [{"_score": "desc"}]
            });
            if case % 3 != 0 {
                body["min_score"] = json!([0.0, 0.25, 1.25, 3.0][case % 4]);
            }
            let request = parse_search_request(&body.to_string()).unwrap();
            let old = written_order(|| run_search(&state, &indices, &request)).hits;
            let new = run_search(&state, &indices, &request).hits;
            assert_eq!(new, old, "{layout:?}, case {case}: {body}");
            assert_eq!(
                new.max_score.map(f64::to_bits),
                old.max_score.map(f64::to_bits)
            );
            for (new, old) in new.hits.iter().zip(&old.hits) {
                assert_eq!(
                    new["_score"].as_f64().map(f64::to_bits),
                    old["_score"].as_f64().map(f64::to_bits)
                );
            }
        }
    }
}

fn dense_shape() -> SearchRequest {
    parse_search_request(
        &json!({
            "min_score": 0, "track_total_hits": true, "size": 100, "sort": [{"_score": "desc"}],
            "query": {"bool": {"must": [{"function_score": {"query": {"bool": {"must": [
                {"match": {"category": "even"}},
                {"bool": {"must": [{"match": {"label": {"query": "quarz", "fuzziness": "auto"}}}],
                          "should": [{"match": {"label.raw": "quartz"}}]}},
                {"prefix": {"date": "1900"}},
                {"match": {"region": "rare"}}
            ]}}}}]}}
        })
        .to_string(),
    )
    .unwrap()
}

#[test]
fn disk_conjunction_decodes_only_the_dense_block_it_probes() {
    let state = fixture(Layout::Disk, 32_768);
    let request = dense_shape();
    let query = request.query.as_ref().unwrap();
    let resolve = || {
        let ctx = CandidateCtx::new(&state, INDEX);
        posting_candidates(&ctx, query, None).unwrap().unwrap()
    };
    let (old, old_work) = PostingsDecodeWork::measure(|| written_order(resolve));
    let (new, new_work) = PostingsDecodeWork::measure(resolve);
    assert!(old.exact && new.exact);
    assert_eq!(new.ids, old.ids);
    assert_eq!(new.ids.len(), 1);
    assert_eq!(old_work.postings, 16_386);
    assert_eq!(new_work.postings, 130);
    assert_eq!((old_work.blocks, new_work.blocks), (130, 3));
    assert!(new_work.postings * 100 < old_work.postings);

    // The scorer still decodes the dense term. A request-wide claim must
    // include that work, which is outside the candidate resolver.
    let indices = [INDEX.to_owned()];
    let old = written_order(|| run_search(&state, &indices, &request));
    assert_eq!(run_search(&state, &indices, &request).hits, old.hits);
}

#[test]
fn checked_dense_clause_read_error_reaches_the_search_envelope() {
    let state = fixture(Layout::Disk, 128);
    let request = dense_shape();
    inject_term_read_error_for_field_for_test("category");
    let error = run_search_checked(&state, &[INDEX.to_owned()], &request).unwrap_err();
    assert_eq!(error.status, 500);
    assert_eq!(error.error.error_type, "search_phase_execution_exception");
    assert!(error
        .error
        .root_cause
        .unwrap()
        .to_string()
        .contains("category=even"));
    assert_eq!(
        run_search(&state, &[INDEX.to_owned()], &request)
            .hits
            .total
            .unwrap()
            .value,
        1
    );
}

#[test]
fn reopened_disk_index_reports_work_per_request() {
    let root = std::env::temp_dir().join(format!(
        "surch-cost-led-{}-{}",
        std::process::id(),
        std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos(),
    ));
    struct RemoveDir(std::path::PathBuf);
    impl Drop for RemoveDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    let _remove = RemoveDir(root.clone());
    let state = AppState::open_with_data_dir(&root).unwrap();
    build_fixture(&state, Layout::Disk, 512);
    drop(state);
    let state = AppState::open_with_data_dir(&root).unwrap();
    if std::env::var("SURCH_PREFIX_DISK").as_deref() == Ok("1") {
        assert!(state.index_prefix_postings_on_disk(INDEX));
    }
    if std::env::var("SURCH_IDMAP_DISK").as_deref() == Ok("1") {
        assert!(state.index_id_maps_on_disk(INDEX));
    }

    let request = dense_shape();
    let indices = [INDEX.to_owned()];
    let old = written_order(|| run_search(&state, &indices, &request)).hits;
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    let response =
        metrics::with_local_recorder(&recorder, || run_search(&state, &indices, &request));
    assert_eq!(response.hits, old);
    assert_eq!(response.hits.total.unwrap().value, 1);
    let scrape = handle.render();
    for metric in [
        "surch_score_ctx_load_us",
        "surch_fuzzy_expand_us",
        "surch_postings_decoded",
        "surch_blocks_decoded",
    ] {
        assert!(
            scrape
                .lines()
                .any(|line| line == format!("{metric}_count 1")),
            "{scrape}"
        );
    }
}
