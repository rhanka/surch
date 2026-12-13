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
            .all(|result| matches!(result, DocumentWriteResult::Applied { status: 200, .. })));
        state.refresh_index(INDEX);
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
                "timestamp": "2020-01-01",
            }),
            status: 201,
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|result| matches!(result, DocumentWriteResult::Applied { status: 201, .. })));
    state.refresh_index(INDEX);

    let indices = [INDEX.to_owned()];
    // The term narrows the nested bool to one document. Main's multi-match
    // and both fast conjunctions return all 2,049, so the nested date range
    // declines and the final source check accepts `bat`.
    for (required, expected) in [
        (json!({"term": {"a": "yes"}}), 0),
        (json!({"multi_match": {"query": "yes", "fields": ["a"]}}), 1),
        (
            json!({"bool": {"must": [
                {"term": {"a": "yes"}}, {"term": {"a": "yes"}}
            ]}}),
            1,
        ),
        (
            json!({"bool": {"must": [
                {"match": {"a": "yes"}}, {"match": {"label": "bat cat dog"}}
            ]}}),
            1,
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
            assert_eq!(old_candidates.exact, expected == 0);
            assert_eq!(candidates.exact, old_candidates.exact, "{body}");
            assert_eq!(candidates.ids, old_candidates.ids, "{body}");

            let search = || run_search_checked(&state, &indices, &request).unwrap().hits;
            let old = with_main_candidates(search);
            assert_eq!(old.total.as_ref().unwrap().value, expected, "{body}");
            if expected == 1 {
                assert_eq!(old.hits[0]["_source"]["label"], "bat", "{body}");
            }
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

const FUZZY_WORD: &str = "fuzzable";

fn fuzzy_vocabulary() -> Vec<String> {
    let mut terms = vec![FUZZY_WORD.to_owned()];
    for (position, count) in [(7, 25), (6, 23)] {
        terms.extend(
            (b'a'..=b'z')
                .filter(|&letter| letter != FUZZY_WORD.as_bytes()[position])
                .take(count)
                .map(|letter| {
                    let mut term = FUZZY_WORD.as_bytes().to_vec();
                    term[position] = letter;
                    String::from_utf8(term).unwrap()
                }),
        );
    }
    // The last term only matches at edit distance one with transpositions.
    terms.push("fuzzalbe".to_owned());
    terms
}

fn fuzzy_fixture(count: usize, seed: u64, merge_fanin: usize) -> AppState {
    let state = AppState::default();
    let mut mapping = IndexMapping::new();
    mapping.set_field_mapping("label", FieldMapping::new(FieldType::Text, None));
    mapping.set_field_mapping("keyword", FieldMapping::new(FieldType::Keyword, None));
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, true);
    state.set_flush_budget_bytes_override(INDEX, Some(1));
    state.set_merge_fanin_override(INDEX, merge_fanin);
    state.set_merge_max_docs_override(INDEX, None);

    let terms = fuzzy_vocabulary();
    let mut random = Random(seed);
    let batch = count / 4;
    for start in (0..count).step_by(batch) {
        let writes = (start..start + batch)
            .map(|id| {
                // Unequal df, ties, multiple matching terms, varying norms
                // and frequencies. The swap term is absent in three segments.
                let term = if id < terms.len() - 1 {
                    id
                } else if id == count - 1 {
                    terms.len() - 1
                } else {
                    let variant = random.below(terms.len() - 1);
                    random.pick(&[0, 0, variant])
                };
                let value = &terms[term];
                let label = match random.below(6) {
                    0 => format!("{value} {value}"),
                    1 => format!("{value} {} other", terms[(term + 1) % (terms.len() - 1)]),
                    _ => value.clone(),
                };
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: format!("doc-{id:06}"),
                    source: json!({"label": label, "keyword": value}),
                    status: 201,
                }
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|result| matches!(result, DocumentWriteResult::Applied { status: 201, .. })));
    }
    state.refresh_index(INDEX);
    state
}

fn check_fuzzy_disjunction_parity(state: &AppState, stage: &str) {
    let indices = [INDEX.to_owned()];
    let wide = parse_search_request(
        r#"{"query":{"match":{"label":{"query":"fuzzable","fuzziness":1}}},
            "track_total_hits":true,"size":768,"_source":false}"#,
    )
    .unwrap();
    let query = wide.query.as_ref().unwrap();
    let ctx = CandidateCtx::new(state, INDEX);
    let ids = posting_candidates(&ctx, query, None).unwrap().unwrap().ids;
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.unwrap();
        let scoring = SearchScoringContext::new_prepared(
            &reader,
            query,
            Some(&ctx.fuzzy_expansions.borrow()),
            None,
            true,
        )
        .unwrap();
        assert!(
            FuzzyDisjunction::new(query, &scoring, &ids).is_some(),
            "{stage}"
        );
    });
    let search = || run_search_checked(state, &indices, &wide).unwrap().hits;
    assert_hits_and_score_bits(&search(), &with_main_scoring(search), stage);

    let mut random = Random(0x51c0);
    for case in 0_usize..96 {
        let field = random.pick(&["label", "label", "keyword"]);
        let track_total_hits = match case % 3 {
            0 => json!(true),
            1 => json!(false),
            _ => json!(37),
        };
        let mut body = json!({
            "query": {"match": {(field): {
                "query": random.pick(&[FUZZY_WORD, FUZZY_WORD, "fuzzalbe", "fuzzable fuzzable",
                                      "fuzzable fuzzalbe", "absent"]),
                "fuzziness": random.pick(&[1, 1, 2, 0]),
                "prefix_length": random.pick(&[0, 0, 5, 7]),
                "fuzzy_transpositions": case.is_multiple_of(2),
                "max_expansions": if case.is_multiple_of(3) { 1 } else { 50 },
                "operator": random.pick(&["or", "or", "and"]),
                "boost": random.pick(&[0.0, 0.375, 1.0, 1.75]),
            }}},
            "size": if case.is_multiple_of(2) { 768 } else { 32 },
            "from": case % 5,
            "min_score": random.pick(&[None, None, Some(0.25), Some(0.75), Some(2.25)]),
            "track_total_hits": track_total_hits,
            "_source": false,
        });
        if body["min_score"].is_null() {
            body.as_object_mut().unwrap().remove("min_score");
        }
        let request = parse_search_request(&body.to_string()).unwrap();
        let search = || run_search_checked(state, &indices, &request).unwrap().hits;
        let expected = with_main_scoring(search);
        assert_hits_and_score_bits(&search(), &expected, &format!("{stage}, {body}"));
    }
}

#[test]
fn disk_fuzzy_disjunction_matches_main_across_segments_deletes_and_merges() {
    for seed in [47, 101] {
        let state = fuzzy_fixture(768, seed, 0);
        let segments = state.index_segment_count(INDEX);
        assert!(segments > 2);
        check_fuzzy_disjunction_parity(&state, "unmerged");

        let deletes = (5..768)
            .step_by(11)
            .map(|id| DocumentWriteOperation::Delete {
                index: INDEX.to_owned(),
                id: format!("doc-{id:06}"),
            })
            .collect();
        assert!(state
            .apply_document_writes(deletes)
            .iter()
            .all(|result| matches!(result, DocumentWriteResult::Applied { status: 200, .. })));
        state.refresh_index(INDEX);
        check_fuzzy_disjunction_parity(&state, "after deletes");

        let merged = fuzzy_fixture(768, seed, 2);
        assert!(merged.index_segment_count(INDEX) < segments);
        check_fuzzy_disjunction_parity(&merged, "after merges");
    }
}

#[test]
#[ignore = "builds a 200,000-document disk-backed index for a paired scoring benchmark"]
fn benchmark_disk_fuzzy_disjunction() {
    const DOCS: usize = 200_000;
    let state = fuzzy_fixture(DOCS, 47, 0);
    let indices = [INDEX.to_owned()];
    let request = parse_search_request(
        &json!({
            "query": {"match": {"label": {
                "query": FUZZY_WORD, "fuzziness": 1, "max_expansions": 50
            }}},
            "min_score": 0.25, "track_total_hits": true, "size": 20, "_source": false
        })
        .to_string(),
    )
    .unwrap();
    let query = request.query.as_ref().unwrap();
    let ctx = CandidateCtx::new(&state, INDEX);
    let ids = posting_candidates(&ctx, query, None).unwrap().unwrap().ids;
    assert_eq!(ids.len(), DOCS);
    state.with_search_reader(INDEX, |reader| {
        let reader = reader.unwrap();
        let scoring = SearchScoringContext::new_prepared(
            &reader,
            query,
            Some(&ctx.fuzzy_expansions.borrow()),
            None,
            true,
        )
        .unwrap();
        let scorer = FuzzyDisjunction::new(query, &scoring, &ids).unwrap();
        assert_eq!(scorer.terms.len(), 50);
    });

    let measure = |per_document| {
        let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
        let handle = recorder.handle();
        let previous = FUZZY_BATCH_DISABLED.replace(per_document);
        let response = metrics::with_local_recorder(&recorder, || {
            run_search_checked(&state, &indices, &request).unwrap()
        });
        FUZZY_BATCH_DISABLED.set(previous);
        let scrape = handle.render();
        let sum = |metric| {
            let key = format!("{metric}_sum ");
            scrape
                .lines()
                .find_map(|line| line.strip_prefix(&key))
                .unwrap()
                .parse::<f64>()
                .unwrap()
        };
        (
            response.hits,
            [
                sum("surch_dbg_generic_recall_us"),
                sum("surch_fuzzy_expand_us"),
                sum("surch_dbg_generic_score_us"),
            ],
        )
    };

    // Warm both paths, then alternate order to reduce timing bias.
    let expected = measure(true).0;
    assert_hits_and_score_bits(&measure(false).0, &expected, "warmup");
    let mut timings: [[Vec<f64>; 3]; 2] = Default::default();
    for pair in 0_usize..5 {
        for per_document in [pair.is_multiple_of(2), !pair.is_multiple_of(2)] {
            let (actual, phases) = measure(per_document);
            assert_hits_and_score_bits(&actual, &expected, "timed run");
            for (samples, phase) in timings[usize::from(!per_document)].iter_mut().zip(phases) {
                samples.push(phase);
            }
        }
    }
    for (label, phases) in ["per-document probes", "postings merge"]
        .into_iter()
        .zip(timings)
    {
        let [recall, expand, score] = phases.map(|mut samples| {
            samples.sort_by(f64::total_cmp);
            samples[samples.len() / 2]
        });
        eprintln!(
            "{label}: {DOCS} candidates; recall {recall:.0} us (expand {expand:.0} us); \
             scoring {score:.0} us ({:.3} us/document)",
            score / DOCS as f64,
        );
    }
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
            assert_eq!(
                reader.candidate_term_cost(field, term).unwrap(),
                len,
                "{field}={term}"
            );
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

    let old_scoring = old_postings - recall_work.postings;
    let new_scoring = new_postings - recall_work.postings;
    eprintln!("scoring postings {old_scoring} -> {new_scoring}, context load {old_load_us} -> {new_load_us} us; request postings {old_postings} -> {new_postings}");
    assert_eq!(old_scoring, 16_387);
    assert_eq!(
        new_scoring, 2,
        "only fuzzy text and optional keyword are probed"
    );
    assert!(new_postings * 100 < old_postings);
    assert!(new_load_us < 2_000 || new_load_us * 8 < old_load_us);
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
                status: 201,
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|result| matches!(result, DocumentWriteResult::Applied { .. })));
    }
    state.refresh_index(INDEX);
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
