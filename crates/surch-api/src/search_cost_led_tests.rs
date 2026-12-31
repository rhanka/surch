use super::*;
use crate::state::{
    inject_term_read_error_for_field_for_test, DocumentWriteOperation, DocumentWriteOutcome,
    DocumentWriteResult,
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
    mapping.set_field_mapping("timestamp", FieldMapping::new(FieldType::Date, None));
    let mut dates = FieldMapping::new(FieldType::Text, None);
    dates.index_prefixes = Some(FieldPrefixes {
        min_chars: 2,
        max_chars: 5,
    });
    mapping.set_field_mapping("date", dates);
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, !matches!(layout, Layout::Ram));
    state.set_merge_fanin_override(INDEX, 0);
    let segment_budget = matches!(layout, Layout::MultiSegment).then_some(1);
    state.set_flush_budget_bytes_override(INDEX, segment_budget);
    let batch_size = if segment_budget.is_some() {
        count.div_ceil(4)
    } else {
        count
    };
    for start in (0..count).step_by(batch_size) {
        let end = (start + batch_size).min(count);
        let writes = (start..end).map(|id| {
            let label = if id == 0 {
                "quartz"
            } else if id % 18 == 4 {
                "bat bat"
            } else if id % 18 == 10 {
                "cat cat"
            } else {
                ["amber green", "amber", "garnet", "bat", "cat", "rat"][id % 6]
            };
            DocumentWriteOperation::Index {
                index: INDEX.to_owned(),
                id: format!("doc-{id:06}"),
                source: json!({
                    "category": if id % 2 == 0 { "even" } else { "odd" },
                    "region": if id == 0 { "rare" } else { ["north", "south"][id % 2] },
                    "label": label,
                    "date": if id == 0 { "19000101".to_owned() } else { format!("20{:02}0101", id % 10) },
                    "timestamp": format!("20{:02}-01-01", id % 10),
                    "number": id % 13,
                }),
            }
        }).collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|result| { matches!(result, DocumentWriteResult::Applied { .. }) }));
    }
    state.refresh_index(INDEX).unwrap();
    assert_eq!(
        state.index_segment_count(INDEX) > 1,
        segment_budget.is_some()
    );
    assert_eq!(
        state.with_search_reader(INDEX, |reader| reader.unwrap().postings_disk_backed()),
        !matches!(layout, Layout::Ram)
    );
    if !matches!(layout, Layout::Ram) {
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
        match self.below(9) {
            0 => json!({"term": {"region": self.pick(&["north", "south", "rare", "absent"])}}),
            1 => json!({"term": {"category": self.pick(&["even", "odd"])}}),
            2 => json!({"match": {"label": {
                "query": self.pick(&["amber", "amber green", "quartz", "absent"]),
                "operator": self.pick(&["and", "or"])
            }}}),
            3 => json!({"prefix": {"date": self.pick(&["20", "2001", "190001", "19", "29"])}}),
            4 => json!({"fuzzy": {"label": {
                "value": self.pick(&["ambr", "garnet", "quarz", "cat", "absent"]),
                "fuzziness": self.pick(&[0, 1, 2]),
                "max_expansions": self.pick(&[1, 2, 50])
            }}}),
            5 => json!({"range": {"number": {"gte": self.below(8), "lt": 8 + self.below(7)}}}),
            6 => json!({"range": {"timestamp": {
                "gte": format!("20{:02}-01-01", self.below(5)),
                "lt": format!("20{:02}-01-01", 5 + self.below(5))
            }}}),
            7 => json!({"multi_match": {
                "query": self.pick(&["amber", "amber green", "quartz"]),
                "fields": ["label", "label.raw"],
                "operator": self.pick(&["and", "or"])
            }}),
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

fn with_main_candidates<T>(run: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            MAIN_CANDIDATES.set(self.0);
        }
    }
    let _restore = Restore(MAIN_CANDIDATES.replace(true));
    run()
}

#[test]
fn differential_random_trees_preserve_order_totals_and_score_bits() {
    for layout in [Layout::Disk, Layout::Ram, Layout::MultiSegment] {
        let state = fixture(layout, 192);
        check_random_tree_parity(&state, layout, "before deletes");
        // Deletion rebuilds the postings, so test the original multi-segment
        // layout before the writes as well as the live set after them.
        let deletes: Vec<_> = (5..192)
            .step_by(11)
            .map(|id| DocumentWriteOperation::Delete {
                index: INDEX.to_owned(),
                id: format!("doc-{id:06}"),
            })
            .collect();
        assert!(state
            .apply_document_writes(deletes)
            .iter()
            .all(|result| matches!(
                result,
                DocumentWriteResult::Applied {
                    outcome: DocumentWriteOutcome::Deleted,
                    ..
                }
            )));
        state.refresh_index(INDEX).unwrap();
        check_random_tree_parity(&state, layout, "after deletes");
    }
}

fn check_random_tree_parity(state: &AppState, layout: Layout, stage: &str) {
    let indices = [INDEX.to_owned()];
    let mut random = Random(42);
    for case in 0..256 {
        check_generated_request(state, &indices, random.tree(3), case, (layout, stage));
    }
}

fn check_generated_request(
    state: &AppState,
    indices: &[String],
    query: Value,
    case: usize,
    context: impl std::fmt::Debug,
) {
    let (request, body) = generated_request(query, case);
    let search = || run_search_checked(state, indices, &request).unwrap().hits;
    let old = with_main_candidates(search);
    assert_hits_and_score_bits(
        &search(),
        &old,
        &format!("{context:?}, case {case}: {body}"),
    );
}

fn generated_request(query: Value, case: usize) -> (SearchRequest, Value) {
    let mut body = json!({
        "query": query, "track_total_hits": true,
        "from": case % 4, "size": 32, "_source": false, "sort": [{"_score": "desc"}]
    });
    if !case.is_multiple_of(3) {
        body["min_score"] = json!([0.0, 0.25, 1.25, 3.0][case % 4]);
    }
    (parse_search_request(&body.to_string()).unwrap(), body)
}

fn assert_hits_and_score_bits(new: &SearchHits, old: &SearchHits, context: &str) {
    assert_eq!(new, old, "{context}");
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

#[test]
fn differential_generated_queries_cross_the_source_check_threshold() {
    let indices = [INDEX.to_owned()];
    for (layout, half) in [
        (Layout::Ram, TERM_SCAN_SOURCE_CHECK_MAX - 1),
        (Layout::Disk, TERM_SCAN_SOURCE_CHECK_MAX),
        (Layout::MultiSegment, TERM_SCAN_SOURCE_CHECK_MAX + 1),
    ] {
        let state = fixture(layout, half * 2);
        let mut random = Random(42);
        for case in 0..64 {
            // Both category terms have exactly `half` matches. The first
            // deferred clause sees this cardinality even when the generated
            // tree later narrows the result to a few documents.
            let category = random.pick(&["even", "odd"]);
            let cutoff = format!("20{:02}-01-01", random.below(10));
            let query = json!({"bool": {
                "must": [
                    {"term": {"category": category}},
                    {"range": {"timestamp": {"gte": cutoff}}}
                ],
                "should": [
                    random.tree(2), random.leaf(),
                    {"range": {"timestamp": {"lt": "2001-01-01"}}}
                ],
                "minimum_should_match": 1
            }});
            check_generated_request(&state, &indices, query, case, (layout, half));
        }
    }
}

#[test]
fn nested_date_scan_resolves_after_the_broader_sibling() {
    let state = AppState::default();
    let mut mapping = IndexMapping::new();
    for field in ["a", "b"] {
        mapping.set_field_mapping(field, FieldMapping::new(FieldType::Keyword, None));
    }
    mapping.set_field_mapping("label", FieldMapping::new(FieldType::Text, None));
    mapping.set_field_mapping("timestamp", FieldMapping::new(FieldType::Date, None));
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    let writes = (0..4098)
        .map(|id| DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: id.to_string(),
            source: json!({
                "a": if id < 2049 { "yes" } else { "no" },
                "b": if id == 0 || id >= 2049 { "yes" } else { "no" },
                "label": match id { 0 => "bat", 1 => "cat", _ => "dog" },
                // One array value: the date dictionary is not certified, so
                // the nested range declines as this case needs.
                "timestamp": if id == 4097 { json!(["2020-01-01"]) } else { json!("2020-01-01") },
            }),
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|result| matches!(
            result,
            DocumentWriteResult::Applied {
                outcome: DocumentWriteOutcome::Created,
                ..
            }
        )));
    state.refresh_index(INDEX).unwrap();

    let indices = [INDEX.to_owned()];
    // The term narrows the nested bool to one document. Main's multi-match
    // and both fast conjunctions return all 2,049, so the nested date range
    // declines. Source verification must still enforce the one-term fuzzy
    // expansion, which keeps `cat` and excludes `bat`.
    for (required, exact) in [
        (json!({"term": {"a": "yes"}}), true),
        (
            json!({"multi_match": {"query": "yes", "fields": ["a"]}}),
            false,
        ),
        (
            json!({"bool": {"must": [
                {"term": {"a": "yes"}}, {"term": {"a": "yes"}}
            ]}}),
            false,
        ),
        (
            json!({"bool": {"must": [
                {"match": {"a": "yes"}}, {"match": {"label": "bat cat dog"}}
            ]}}),
            false,
        ),
    ] {
        let nested = json!({"bool": {
            "must": [required],
            "should": [
                {"range": {"timestamp": {"gte": "2021-01-01"}}},
                {"fuzzy": {"label": {"value": "cat", "fuzziness": 1, "max_expansions": 1}}}
            ],
            "minimum_should_match": 1
        }});
        for outer_range_at in [None, Some(0), Some(2)] {
            let mut must = vec![nested.clone(), json!({"term": {"b": "yes"}})];
            if let Some(at) = outer_range_at {
                must.insert(at, json!({"range": {"timestamp": {"gte": "2020-01-01"}}}));
            }
            let body = json!({
                "query": {"bool": {"must": must}},
                "track_total_hits": true,
                "sort": [{"b": "asc"}]
            });
            let request = parse_search_request(&body.to_string()).unwrap();
            let query = request.query.as_ref().unwrap();
            let resolve = || {
                posting_candidates(&CandidateCtx::new(&state, INDEX), query, None)
                    .unwrap()
                    .unwrap()
            };
            let old_candidates = with_main_candidates(resolve);
            let candidates = resolve();
            assert_eq!(old_candidates.exact, exact);
            assert_eq!(candidates.exact, old_candidates.exact, "{body}");
            assert_eq!(candidates.ids, old_candidates.ids, "{body}");

            let search = || run_search_checked(&state, &indices, &request).unwrap().hits;
            let old = with_main_candidates(search);
            assert_eq!(old.total.as_ref().unwrap().value, 0, "{body}");
            assert!(old.hits.is_empty(), "{body}");
            assert_eq!(search(), old, "{body}");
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
    let (old, old_work) = PostingsDecodeWork::measure(|| with_main_candidates(resolve));
    let (new, new_work) = PostingsDecodeWork::measure(resolve);
    assert!(old.exact && new.exact);
    assert_eq!(new.ids, old.ids);
    assert_eq!(new.ids.len(), 1);
    assert_eq!(old_work.postings, 16_386);
    assert_eq!(new_work.postings, 130);
    assert_eq!((old_work.blocks, new_work.blocks), (130, 3));
    assert!(new_work.postings * 100 < old_work.postings);

    // This counter isolates recall. The scorer has its own work assertion.
    let indices = [INDEX.to_owned()];
    let old = with_main_candidates(|| run_search(&state, &indices, &request));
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

struct RemoveDir(std::path::PathBuf);

impl Drop for RemoveDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn disk_fixture_dir() -> RemoveDir {
    let root = std::env::temp_dir().join(format!(
        "surch-cost-led-{}-{}",
        std::process::id(),
        std::time::SystemTime::UNIX_EPOCH
            .elapsed()
            .unwrap()
            .as_nanos(),
    ));
    RemoveDir(root)
}

fn reopened_disk_fixture(count: usize) -> (AppState, RemoveDir) {
    let dir = disk_fixture_dir();
    let state = AppState::open_with_data_dir(&dir.0).unwrap();
    build_fixture(&state, Layout::Disk, count);
    drop(state);
    let state = AppState::open_with_data_dir(&dir.0).unwrap();
    if std::env::var("SURCH_PREFIX_DISK").as_deref() == Ok("1") {
        assert!(state.index_prefix_postings_on_disk(INDEX));
    }
    if std::env::var("SURCH_IDMAP_DISK").as_deref() == Ok("1") {
        assert!(state.index_id_maps_on_disk(INDEX));
    }

    assert!(state.with_search_reader(INDEX, |reader| reader.unwrap().postings_disk_backed()));
    (state, dir)
}

#[test]
fn reopened_disk_index_reports_work_per_request() {
    let (state, _dir) = reopened_disk_fixture(512);
    let request = dense_shape();
    let indices = [INDEX.to_owned()];
    let old = with_main_candidates(|| run_search(&state, &indices, &request)).hits;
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

fn with_main_scoring<T>(operation: impl FnOnce() -> T) -> T {
    struct Restore(bool);
    impl Drop for Restore {
        fn drop(&mut self) {
            MAIN_SCORING.set(self.0);
        }
    }
    let _restore = Restore(MAIN_SCORING.replace(true));
    operation()
}

fn assert_postings_counts(state: &AppState) {
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.unwrap();
        for (field, term) in [
            ("category", "even"),
            ("region", "rare"),
            ("label", "green"),
            ("label", "amber"),
            ("label", "missing"),
            ("label.raw", "amber green"),
        ] {
            let len = if reader.postings_disk_backed() {
                reader
                    .decode_term_for_scoring_checked(field, term)
                    .unwrap()
                    .map_or(0, |(ids, freqs)| {
                        assert_eq!(ids.len(), freqs.len());
                        assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
                        ids.len() as u64
                    })
            } else {
                reader
                    .term_scoring_view_checked(field, term)
                    .unwrap()
                    .doc_ids
                    .len() as u64
            };
            let cost = reader.candidate_term_cost(field, term).unwrap();
            // Pre-merge BM25/cost df includes tombstoned docs (ES/Lucene rule),
            // so cost is exact when clean and >= live decoded length when tombstoned.
            if reader.index_covers_live_documents() && !reader.has_unpurged_dead() {
                assert_eq!(cost, len, "{field}={term}");
            } else {
                assert!(cost >= len, "{field}={term}: cost {cost} < live {len}");
            }
        }
    });
}

#[test]
fn scoring_cursor_matches_frozen_main_across_layouts_and_deletes() {
    for layout in [Layout::Disk, Layout::MultiSegment, Layout::Ram] {
        let state = fixture(layout, 384);
        let indices = [INDEX.to_owned()];
        for after_delete in [false, true] {
            if after_delete {
                for id in [0, 5, 6, 83, 97, 203] {
                    state.delete_document(INDEX, &format!("doc-{id:06}"));
                }
            }
            assert_postings_counts(&state);
            let mut random = Random(72);
            let blended = json!({
                "bool": {
                    "must": [{"match": {"category": "even"}}],
                    "should": [
                        {"fuzzy": {"label": {"value": "qwartz", "fuzziness": 2, "boost": 1.75}}},
                        {"fuzzy": {"label": {"value": "garnet", "fuzziness": 2, "boost": 0.25}}},
                        {"match": {"label.raw": "amber green"}},
                        {"match": {"label.raw": "cat"}},
                        {"fuzzy": {"label": {"value": "ambr", "fuzziness": 2}}},
                        {"prefix": {"date": "2002"}},
                        {"range": {"number": {"gte": 2, "lte": 5}}}
                    ]
                }
            });
            let fuzzy_disjunction = json!({"bool": {
                "must": [{"match": {"category": "even"}}],
                "should": [
                    {"fuzzy": {"label": {"value": "cat", "fuzziness": 1}}},
                    {"term": {"label.raw": "cat"}}
                ]
            }});
            let function_score = json!({"function_score": {
                "query": blended,
                "functions": [{"filter": {"match": {"category": "even"}}, "weight": 2.5}],
                "boost_mode": "sum", "boost": 1.25
            }});
            let focused = [function_score, fuzzy_disjunction];
            for (case, query) in (0..192)
                .map(|_| random.tree(3))
                .chain(focused.into_iter().cycle().take(8))
                .enumerate()
            {
                let (request, body) = generated_request(query, case);
                let search = || run_search_checked(&state, &indices, &request).unwrap().hits;
                let old = with_main_scoring(search);
                assert_hits_and_score_bits(
                    &search(),
                    &old,
                    &format!("{layout:?}, deleted={after_delete}, {body}"),
                );
            }
        }
    }
}

#[test]
fn reopened_disk_scoring_skips_dense_required_postings() {
    let (state, _dir) = reopened_disk_fixture(32_768);
    let request = dense_shape();
    let indices = [INDEX.to_owned()];
    let query = request.query.as_ref().unwrap();
    let (candidates, recall_work) = PostingsDecodeWork::measure(|| {
        let ctx = CandidateCtx::new(&state, INDEX);
        posting_candidates(&ctx, query, None).unwrap().unwrap()
    });
    assert!(candidates.exact);
    assert_eq!(candidates.ids, [0]);
    let measure_request = || {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let response = metrics::with_local_recorder(&recorder, || {
            run_search_checked(&state, &indices, &request).unwrap()
        });
        let scrape = handle.render();
        let sum = |name: &str| -> u64 {
            let key = format!("{name}_sum ");
            scrape
                .lines()
                .find_map(|line| line.strip_prefix(&key))
                .unwrap()
                .parse::<f64>()
                .unwrap() as u64
        };
        (
            response.hits,
            sum("surch_score_ctx_load_us"),
            sum("surch_postings_decoded"),
        )
    };
    let (old, old_load_us, old_postings) = with_main_scoring(measure_request);
    let (new, new_load_us, new_postings) = measure_request();
    assert_hits_and_score_bits(&new, &old, "dense synthetic disk conjunction");
    assert_eq!(new.total.unwrap().value, 1);

    let recall = recall_work.postings;
    let old_scoring = old_postings - recall;
    let new_scoring = new_postings - recall;
    eprintln!("recall postings {recall}; scoring postings {old_scoring} -> {new_scoring}, context load {old_load_us} -> {new_load_us} us (fixed cost, printed only); request postings {old_postings} -> {new_postings}");
    assert_eq!(recall, 130);
    assert_eq!(old_scoring, 16_387);
    assert_eq!(
        new_scoring, 2,
        "only fuzzy text and optional keyword are probed"
    );
    assert!(new_postings * 100 < old_postings);
}

#[test]
fn scoring_only_postings_error_reaches_the_search_envelope() {
    let state = fixture(Layout::Disk, 128);
    let request = dense_shape();
    // The optional keyword clause is never read by candidate resolution.
    inject_term_read_error_for_field_for_test("label.raw");
    let error = run_search_checked(&state, &[INDEX.to_owned()], &request).unwrap_err();
    assert_eq!(error.status, 500);
    assert_eq!(error.error.error_type, "search_phase_execution_exception");
    assert!(error
        .error
        .root_cause
        .unwrap()
        .to_string()
        .contains("label.raw=quartz"));
}

#[test]
fn maxscore_decline_reuses_materialized_frequencies() {
    let state = fixture(Layout::Disk, 384);
    let query = SearchQuery::MultiMatch {
        query: "amber".to_owned(),
        fields: vec!["label".to_owned(), "missing".to_owned()],
        operator: MatchOperator::Or,
    };
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.unwrap();
        let mut context =
            SearchScoringContext::new_prepared(&reader, &query, None, None, true).unwrap();
        context.prepare_maxscore().unwrap();
        let SearchQuery::MultiMatch {
            query: value,
            fields,
            ..
        } = &query
        else {
            unreachable!();
        };
        assert!(maxscore_multi_match(fields, value, 10, &context).is_none());
        let reference = with_main_scoring(|| {
            SearchScoringContext::new_prepared(&reader, &query, None, None, true).unwrap()
        });
        let ((), work) = PostingsDecodeWork::measure(|| {
            for doc in [1, 5, 6, 383] {
                assert_eq!(
                    score_for_query(&query, doc, &context, None)
                        .unwrap()
                        .to_bits(),
                    score_for_query(&query, doc, &reference, None)
                        .unwrap()
                        .to_bits()
                );
            }
        });
        assert_eq!((work.postings, work.blocks), (0, 0));
    });
}

#[cfg(unix)]
#[test]
fn scoring_rejects_a_corrupt_df_in_a_segment_without_candidates() {
    let _own_files = surch_index::postings::OwnFiles::new();
    use std::os::unix::fs::FileExt;

    let dir = disk_fixture_dir();
    let state = AppState::open_with_data_dir(&dir.0).unwrap();
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("label", FieldMapping::new(FieldType::Text, None));
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, true);
    state.set_merge_fanin_override(INDEX, 0);
    state.set_flush_budget_bytes_override(INDEX, Some(1));
    for docs in [
        [("hit", "shared select"), ("other", "other")],
        [("second-1", "shared"), ("second-2", "shared")],
    ] {
        let writes = docs
            .into_iter()
            .map(|(id, label)| DocumentWriteOperation::Index {
                index: INDEX.to_owned(),
                id: id.to_owned(),
                source: json!({"label": label}),
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|result| matches!(result, DocumentWriteResult::Applied { .. })));
    }
    state.refresh_index(INDEX).unwrap();
    drop(state);
    let state = AppState::open_with_data_dir(&dir.0).unwrap();

    let (request, _) = generated_request(
        json!({"bool": {
            "must": [{"match": {"label": "select"}}],
            "should": [{"match": {"label": "shared"}}]
        }}),
        0,
    );
    let indices = [INDEX.to_owned()];
    let search = || run_search_checked(&state, &indices, &request);
    let healthy = search().unwrap().hits;
    assert_eq!(healthy.total.unwrap().value, 1);
    assert_eq!(healthy.hits[0]["_id"], "hit");

    let index_dir = dir
        .0
        .join("indices")
        .join(crate::persist::encode_index_dir_name(INDEX));
    let manifest = crate::persist::IndexManifest::read(&index_dir).unwrap();
    let postings = manifest.segments[1].postings.as_ref().unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(index_dir.join(&postings.name))
        .unwrap();
    // This segment contains only `label=shared`. Its 28-byte term entry
    // ends the file, with the df at byte 12 inside the entry.
    let offset = file.metadata().unwrap().len() - 28 + 12;
    let mut df = [0; 4];
    file.read_exact_at(&mut df, offset).unwrap();
    assert_eq!(u32::from_le_bytes(df), 2);
    file.write_all_at(&1u32.to_le_bytes(), offset).unwrap();

    for error in [
        search().unwrap_err(),
        with_main_scoring(search).unwrap_err(),
    ] {
        assert_eq!(error.status, 500);
        assert_eq!(error.error.error_type, "search_phase_execution_exception");
        let cause = error.error.root_cause.unwrap().to_string();
        assert!(
            cause.contains("label=shared") && cause.contains("Corrupt"),
            "{cause}"
        );
    }
}

const BATCH_TEST_VOCABULARY: &[&str] = &[
    "bat", "cat", "rat", "mat", "hat", "cot", "cut", "dog", "fog", "log", "amber", "green",
];

fn append_random_batch(state: &AppState, random: &mut Random, first: usize, count: usize) {
    let writes = (first..first + count)
        .map(|id| {
            let label = (0..1 + random.below(9))
                .map(|_| random.pick(BATCH_TEST_VOCABULARY))
                .collect::<Vec<_>>()
                .join(" ");
            DocumentWriteOperation::Index {
                index: INDEX.to_owned(),
                id: id.to_string(),
                source: json!({
                    "label": label,
                    "group": random.pick(&["a", "b"]),
                    "number": random.below(19),
                }),
            }
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|result| matches!(
            result,
            DocumentWriteResult::Applied {
                outcome: DocumentWriteOutcome::Created,
                ..
            }
        )));
}

fn check_scoring_batches(state: &AppState, random: &mut Random, layout: &str, stage: &str) {
    let indices = [INDEX.to_owned()];
    let segmented_walk =
        state.with_search_reader(INDEX, |reader| reader.unwrap().postings_disk_backed());
    for case in 0usize..36 {
        let token = random.pick(&["bat", "cat", "rat", "mat", "hat"]);
        let other = random.pick(&["cot", "cut", "dog", "fog", "log", "amber"]);
        let fuzzy = json!({"match": {"label": {
            "query": format!("{token} {other}"), "fuzziness": 1,
            "boost": random.pick(&[0.25, 1.0, 3.125])
        }}});
        let exact = json!({"match": {"label": {
            "query": format!("{token} {other} green {token}"), "operator": "or"
        }}});
        let nested = json!({"bool": {
            "must": [{"match": {"group": "a"}}],
            "should": [
                {"function_score": {"query": fuzzy.clone(), "boost": 0.75}},
                {"function_score": {"query": exact.clone(), "boost": 1.25}},
                {"term": {"label": token}}
            ],
            "minimum_should_match": random.below(3)
        }});
        let query = match case % 6 {
            0 => fuzzy,
            1 => exact,
            2 => json!({"function_score": {"query": nested}}),
            3 => json!({"function_score": {
                "query": nested,
                "functions": [
                    {"filter": {"term": {"group": "a"}}, "weight": 0.25},
                    {"field_value_factor": {"field": "number", "factor": 0.75}}
                ],
                "score_mode": "sum", "boost_mode": "multiply"
            }}),
            4 => json!({"bool": {
                "must": [{"term": {"label": token}}, fuzzy],
                "should": [{"function_score": {"query": exact}}]
            }}),
            _ => json!({"bool": {
                "should": [
                    {"term": {"label": token}}, {"term": {"label": other}},
                    {"term": {"label": "green"}}, {"term": {"label": "amber"}}
                ], "minimum_should_match": 2
            }}),
        };
        let sort = if case.is_multiple_of(2) {
            json!([{"_score": "desc"}])
        } else {
            json!([{"number": random.pick(&["asc", "desc"])}, {"_score": "desc"}])
        };
        let mut body = json!({
            "query": query, "from": random.below(4), "size": 1024, "sort": sort,
            "_source": false, "track_scores": true,
            "track_total_hits": random.pick(&[json!(true), json!(false), json!(37)].each_ref())
        });
        if !case.is_multiple_of(4) {
            body["min_score"] = json!(random.pick(&[0.0, 0.35, 1.25, 3.0]));
        }
        let request = parse_search_request(&body.to_string()).unwrap();
        let search = || run_search_checked(state, &indices, &request).unwrap().hits;
        let context = format!("{layout} {stage}, case {case}: {body}");
        DISK_SCORE_BATCHES.set(0);
        let reference = {
            set_fuzzy_batch_disabled_for_test(true);
            let hits = search();
            set_fuzzy_batch_disabled_for_test(false);
            hits
        };
        assert_eq!(DISK_SCORE_BATCHES.get(), 0, "reference: {context}");
        let hits = search();
        if segmented_walk {
            assert!(DISK_SCORE_BATCHES.get() >= 2, "batch boundary: {context}");
        } else {
            assert_eq!(DISK_SCORE_BATCHES.get(), 0, "single RAM segment: {context}");
        }
        assert_hits_and_score_bits(&hits, &reference, &context);
    }
}

#[test]
fn term_at_a_time_scoring_preserves_hit_order_totals_and_score_bits() {
    // Cut through both postings blocks and segment boundaries.
    DISK_SCORE_BATCH_TEST_CHUNK.set(Some(97));
    let docs_per_write = 768;
    for (disk, segmented, layout) in [
        (false, false, "RAM"),
        (false, true, "segmented RAM"),
        (true, false, "disk"),
        (true, true, "segmented disk"),
    ] {
        let state = AppState::default();
        let mut mapping = IndexMapping::new();
        mapping.set_field_mapping("label", FieldMapping::new(FieldType::Text, None));
        mapping.set_field_mapping("group", FieldMapping::new(FieldType::Keyword, None));
        mapping.set_field_mapping("number", FieldMapping::new(FieldType::Integer, None));
        state.create_index(INDEX, Some(mapping), json!({}), Default::default());
        state.set_postings_disk_enabled(INDEX, disk);
        state.set_merge_fanin_override(INDEX, 0);
        state.set_flush_budget_bytes_override(INDEX, segmented.then_some(1));

        let batch_count = if segmented { 3 } else { 1 };
        let mut random = Random(if disk { 51 } else { 28 });
        for batch in 0..batch_count {
            append_random_batch(&state, &mut random, batch * docs_per_write, docs_per_write);
        }
        // A refresh drops the indexing builder. The next write would
        // rebuild the whole index and bypass the tiered merge.
        state.ensure_terms_ready(INDEX);
        // Lot M2: `index_segment_count` counts data segments (the
        // trailing empty active segment is excluded).
        assert_eq!(
            state.index_segment_count(INDEX),
            if segmented { batch_count } else { 1 }
        );
        let integrity = state.index_p2_integrity_metrics(INDEX).unwrap();
        assert_eq!(integrity.integrity_bytes > 0, disk, "{layout}");
        check_scoring_batches(&state, &mut random, layout, "before writes");

        let mut indexed = batch_count * docs_per_write;
        if segmented {
            state.set_merge_fanin_override(INDEX, 4);
            state.set_merge_max_docs_override(INDEX, None);
            append_random_batch(&state, &mut random, indexed, docs_per_write);
            indexed += docs_per_write;
            // Four sealed segments became one (empty active excluded).
            assert_eq!(state.index_segment_count(INDEX), 1, "{layout} merged");
            state.refresh_index(INDEX).unwrap();
            check_scoring_batches(&state, &mut random, layout, "after merge");
        }
        let deletes = (7..indexed)
            .step_by(13)
            .map(|id| DocumentWriteOperation::Delete {
                index: INDEX.to_owned(),
                id: id.to_string(),
            })
            .collect();
        assert!(state
            .apply_document_writes(deletes)
            .iter()
            .all(|result| matches!(
                result,
                DocumentWriteResult::Applied {
                    outcome: DocumentWriteOutcome::Deleted,
                    ..
                }
            )));
        state.refresh_index(INDEX).unwrap();
        assert!(state.count(INDEX) < indexed as u64);
        check_scoring_batches(&state, &mut random, layout, "after deletes");
    }
    DISK_SCORE_BATCH_TEST_CHUNK.set(None);
}

#[test]
fn term_at_a_time_scoring_releases_all_disk_cursors_on_fallback() {
    let state = AppState::default();
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("label", FieldMapping::new(FieldType::Text, None));
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, true);
    state.set_flush_budget_bytes_override(INDEX, None);
    let count = 330;
    let writes = (0..count)
        .map(|id| DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: id.to_string(),
            source: json!({"label": if id % 2 == 0 { "cat bat bat" } else { "cat bat" }}),
        })
        .collect();
    assert_eq!(state.apply_document_writes(writes).len(), count);
    state.refresh_index(INDEX).unwrap();

    let body = json!({"query": {"bool": {
        "must": [{"term": {"label": "cat"}}],
        "should": [{"match": {"label": "bat cat"}}]
    }}, "min_score": 0, "size": count, "track_total_hits": true});
    let request = parse_search_request(&body.to_string()).unwrap();
    let indices = [INDEX.to_owned()];
    let search = || run_search_checked(&state, &indices, &request).unwrap().hits;

    DISK_SCORE_BATCHES.set(0);
    set_fuzzy_batch_disabled_for_test(true);
    let reference = search();
    set_fuzzy_batch_disabled_for_test(false);
    assert_eq!(DISK_SCORE_BATCHES.get(), 0);
    assert_eq!(reference.hits.len(), count);

    // Both terms have postings on either side of candidate 97, inside the
    // same 128-posting block. The required term also scores in the disjunction.
    DISK_SCORE_BATCH_TEST_CHUNK.set(Some(97));
    let hits = search();
    assert_eq!(DISK_SCORE_BATCHES.get(), count.div_ceil(97));
    assert_hits_and_score_bits(&hits, &reference, "postings span batch boundaries");

    DISK_SCORE_BATCHES.set(0);
    DISK_SCORE_BATCH_CURSORS_RELEASED.set(0);
    // Fill the first chunk and visit one term in the second before declining.
    DISK_SCORE_BATCH_TEST_DECLINE_AFTER.set(Some(3));
    let hits = search();
    DISK_SCORE_BATCH_TEST_DECLINE_AFTER.set(None);
    DISK_SCORE_BATCH_TEST_CHUNK.set(None);
    assert_eq!(DISK_SCORE_BATCHES.get(), 1);
    assert_eq!(DISK_SCORE_BATCH_CURSORS_RELEASED.get(), 2);
    assert_hits_and_score_bits(&hits, &reference, "fallback after a partial batch");
}

#[cfg(unix)]
#[test]
fn malformed_scoring_block_returns_a_search_shard_error() {
    let _own_files = surch_index::postings::OwnFiles::new();
    use std::os::unix::fs::FileExt;
    use surch_codec::postings_block::{block_directory, encode_postings_blocked};

    let dir = disk_fixture_dir();
    let state = AppState::open_with_data_dir(&dir.0).unwrap();
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("label", FieldMapping::new(FieldType::Text, None));
    mapping.set_field_mapping("group", FieldMapping::new(FieldType::Keyword, None));
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, true);
    state.set_flush_budget_bytes_override(INDEX, None);
    let count = 330;
    let writes = (0..count)
        .map(|id| DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: id.to_string(),
            source: json!({"label": "cat bat bat", "group": "a"}),
        })
        .collect();
    assert_eq!(state.apply_document_writes(writes).len(), count);
    state.refresh_index(INDEX).unwrap();
    drop(state);
    let state = AppState::open_with_data_dir(&dir.0).unwrap();

    let body = json!({"query": {"bool": {
        "must": [{"term": {"group": "a"}}],
        "should": [{"match": {"label": "bat cat"}}]
    }}, "min_score": 0, "track_total_hits": true});
    let request = parse_search_request(&body.to_string()).unwrap();
    let indices = [INDEX.to_owned()];
    let search = || run_search_checked(&state, &indices, &request);
    DISK_SCORE_BATCHES.set(0);
    assert_eq!(search().unwrap().hits.total.unwrap().value, count as u64);
    assert!(DISK_SCORE_BATCHES.get() > 0);

    let index_dir = dir
        .0
        .join("indices")
        .join(crate::persist::encode_index_dir_name(INDEX));
    let manifest = crate::persist::IndexManifest::read(&index_dir).unwrap();
    let path = index_dir.join(&manifest.segments[0].postings.as_ref().unwrap().name);
    let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
    let bytes = std::fs::read(&path).unwrap();
    let ids: Vec<u32> = (0..count as u32).collect();
    // The optional term bat is the only list with tf=2. Damage its second
    // block, leaving the attested metadata and other terms intact.
    let payload = encode_postings_blocked(&ids, &vec![2; count]).unwrap();
    let offsets: Vec<_> = bytes
        .windows(payload.len())
        .enumerate()
        .filter_map(|(offset, window)| (window == payload).then_some(offset))
        .collect();
    let [start] = offsets.as_slice() else {
        panic!("expected one bat payload, found {offsets:?}");
    };
    let blocks = block_directory(&payload, count).unwrap();
    let offset = *start as u64 + u64::from(blocks[1].byte_offset_in_term_payload);
    file.write_all_at(&[0xff], offset).unwrap();

    let batch_error = search().unwrap_err();
    set_fuzzy_batch_disabled_for_test(true);
    let per_doc_error = search().unwrap_err();
    set_fuzzy_batch_disabled_for_test(false);
    for error in [batch_error, per_doc_error] {
        assert_eq!(error.status, 500);
        assert_eq!(error.error.error_type, "search_phase_execution_exception");
        let cause = error.error.root_cause.unwrap().to_string();
        assert!(
            cause.contains("label=bat") && cause.contains("Corrupt"),
            "{cause}"
        );
    }
}
