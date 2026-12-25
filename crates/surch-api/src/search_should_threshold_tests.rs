//! Lot bulk msm0: a `bool` without a `must` or `filter` clause needs at least
//! one matching `should` clause, whatever `minimum_should_match` says.

use super::doc_values_aggs::set_doc_values_aggs_override_for_test;
use super::l1c_tests::{lot0b_scrape, lot0b_series, send, serialized};
use super::*;
use crate::state::{DocumentWriteOperation, DocumentWriteResult, SCANNED_DOCUMENTS};
use crate::{app_router_with_state, AppRouterState};
use axum::http::Method;
use surch_index::mapping::{FieldMapping, FieldPrefixes, FieldType};

const INDEX: &str = "threshold";

fn documents() -> Vec<(&'static str, Value)> {
    [
        ("a", "zulvex", "410001", "710001", "north"),
        ("b", "mordak", "420002", "720002", "south"),
        ("c", "zulvex", "410003", "720003", "north"),
        ("d", "quistel", "430004", "710004", "south"),
        ("e", "quistel", "440005", "710005", "south"),
        ("f", "mordak", "440006", "720006", "south"),
    ]
    .into_iter()
    .enumerate()
    .map(|(at, (id, label, code, area, zone))| {
        let source = json!({
            "label": label, "code": code, "area": area, "zone": zone, "rank": at + 1
        });
        (id, source)
    })
    .collect()
}

fn fixture(disk: bool) -> AppState {
    let mut mapping = IndexMapping::new();
    let mut label = FieldMapping::new(FieldType::Text, None);
    label.fields.insert(
        "raw".to_owned(),
        FieldMapping::new(FieldType::Keyword, None),
    );
    mapping.set_field_mapping("label", label);
    for field in ["code", "area"] {
        let mut digits = FieldMapping::new(FieldType::Text, None);
        digits.index_prefixes = Some(FieldPrefixes {
            min_chars: 2,
            max_chars: 5,
        });
        mapping.set_field_mapping(field, digits);
    }
    mapping.set_field_mapping("zone", FieldMapping::new(FieldType::Keyword, None));
    mapping.set_field_mapping("rank", FieldMapping::new(FieldType::Integer, None));
    let state = AppState::default();
    state.create_index(INDEX, Some(mapping), json!({}), Default::default());
    state.set_postings_disk_enabled(INDEX, disk);
    let writes = documents()
        .into_iter()
        .map(|(id, source)| DocumentWriteOperation::Index {
            index: INDEX.to_owned(),
            id: id.to_owned(),
            source,
        })
        .collect();
    assert!(state
        .apply_document_writes(writes)
        .iter()
        .all(|result| matches!(result, DocumentWriteResult::Applied { .. })));
    state.refresh_index(INDEX).unwrap();
    state
}

fn run(state: &AppState, body: &Value) -> Value {
    let request = parse_search_request(&body.to_string()).expect("valid request");
    let response = run_search(state, &[INDEX.to_owned()], &request);
    serde_json::from_str(&serialized(response)).expect("json")
}

fn ids(response: &Value) -> Vec<String> {
    let hits = response["hits"]["hits"].as_array().expect("hits");
    hits.iter()
        .map(|hit| hit["_id"].as_str().expect("id").to_owned())
        .collect()
}

fn csv_body(leaf: &Value, threshold: i64) -> Value {
    json!({
        "size": 20, "from": 0, "min_score": 0, "track_total_hits": true,
        "_source": ["label", "zone"], "sort": [{"_score": "desc"}],
        "query": {"bool": {"must": [{"function_score": {"query": {"bool": {"must": [
            {"bool": {"minimum_should_match": 1, "should": [
                {"bool": {"should": [leaf], "minimum_should_match": threshold}}
            ]}},
            {"bool": {"should": []}}
        ]}}}}]}}
    })
}

#[test]
fn csv_shape_matches_only_its_should_clause_on_the_exact_bool_path() {
    for disk in [false, true] {
        let state = fixture(disk);
        for leaf in [
            json!({"prefix": {"code": "41"}}),
            json!({"match": {"label": "zulvex"}}),
        ] {
            let mut zero = Value::Null;
            SCANNED_DOCUMENTS.set(0);
            let scrape = lot0b_scrape(|| zero = run(&state, &csv_body(&leaf, 0)));
            let scanned = SCANNED_DOCUMENTS.get();
            let served = |path: &str| {
                lot0b_series(
                    &scrape,
                    &format!("surch_search_path_total{{path=\"{path}\"}}"),
                )
            };
            let observed = (
                ids(&zero),
                zero["hits"]["total"]["value"].as_u64(),
                served("topk_exact_bool"),
                served("general"),
                scanned,
            );
            let expected = (
                vec!["a".to_owned(), "c".to_owned()],
                Some(2),
                Some(1.0),
                None,
                0,
            );
            assert_eq!(observed, expected, "disk {disk}, {leaf}");
            // Same order, scores and totals as with 1, byte for byte.
            assert_eq!(
                zero,
                run(&state, &csv_body(&leaf, 1)),
                "disk {disk}, {leaf}"
            );
        }
    }
}

#[test]
fn effective_threshold_needs_one_should_without_a_required_clause() {
    for (resolved, has_required, should_len, expected) in [
        (0, false, 1, 1),
        (0, false, 3, 1),
        (1, false, 3, 1),
        (2, false, 3, 2),
        (0, false, 0, 0),
        (0, true, 2, 0),
        (1, true, 2, 1),
    ] {
        assert_eq!(
            effective_minimum_should_match(resolved, has_required, should_len),
            expected,
            "({resolved}, {has_required}, {should_len})"
        );
    }
    let parse = |threshold: Value| {
        let query = json!({"bool": {"should": [a()], "minimum_should_match": threshold}});
        parse_search_query(&query).expect("valid query")
    };
    for threshold in [json!(0), json!(-1), json!("0"), json!("0%"), json!("50%")] {
        assert_eq!(parse(threshold.clone()), parse(json!(1)), "{threshold}");
    }
}

fn prefix(field: &str, value: &str) -> Value {
    json!({"prefix": { (field): value }})
}

/// Records a, c.
fn a() -> Value {
    prefix("code", "41")
}

/// Record b.
fn b() -> Value {
    prefix("code", "42")
}

/// No record.
fn x() -> Value {
    prefix("code", "99")
}

/// Records a, d, e.
fn r() -> Value {
    prefix("area", "71")
}

fn everything() -> Value {
    json!({"match_all": {}})
}

fn empty_bool() -> Value {
    json!({"bool": {}})
}

/// The zero group: records a, c.
fn z() -> Value {
    json!({"bool": {"should": [a()], "minimum_should_match": 0}})
}

fn csv_query(peer: Value) -> Value {
    json!({"bool": {"must": [{"function_score": {"query": {"bool": {"must": [
        {"bool": {"minimum_should_match": 1, "should": [z()]}},
        peer
    ]}}}}]}})
}

/// Ordered ids and scores. The total is the number of entries.
type Page = Vec<(&'static str, f64)>;

struct Row {
    name: String,
    query: Value,
    page: Page,
}

/// `"a2 c1"`: record a with score 2, then record c with score 1.
fn page(text: &'static str) -> Page {
    text.split_whitespace()
        .map(|hit| (&hit[..1], hit[1..].parse().expect("score")))
        .collect()
}

/// The truth table of the lot: expected pages are written by hand from the
/// Elasticsearch 8.6.1 rules, never computed by Surch.
fn rows() -> Vec<Row> {
    let mut rows = Vec::new();
    // `Value::Null` stands for an absent threshold.
    let mut push = |name: &str, thresholds: &[Value], clauses: Value, page: Page| {
        for threshold in thresholds {
            let mut query = json!({ "bool": clauses });
            let mut name = name.to_owned();
            if !threshold.is_null() {
                query["bool"]["minimum_should_match"] = threshold.clone();
                name = format!("{name} {threshold}");
            }
            let page = page.clone();
            rows.push(Row { name, query, page });
        }
    };
    let absent = Value::Null;
    let zero = [json!(0)];
    let one = [json!(1)];
    let optional = [absent.clone(), json!(0)];
    let none = [absent.clone()];

    let only_a = json!({"should": [a()]});
    push("T1", &none, only_a.clone(), page("a1 c1"));
    push("T2", &zero, only_a.clone(), page("a1 c1"));
    push("T3", &one, only_a.clone(), page("a1 c1"));
    let to_zero = [json!("0"), json!("0%"), json!("50%"), json!(-1)];
    push("T4", &to_zero, only_a, page("a1 c1"));
    push("T5", &zero, json!({"should": [a(), b()]}), page("a1 b1 c1"));
    let a_r = json!({"should": [a(), r()]});
    push("T6", &[json!(2), json!("100%")], a_r.clone(), page("a2"));
    let one_of_two = [json!(-1), json!("50%")];
    push("T7", &one_of_two, a_r.clone(), page("a2 c1 d1 e1"));
    push("T8", &[json!(-2), json!(-9)], a_r, page("a2 c1 d1 e1"));
    push(
        "T9",
        &[json!("25%")],
        json!({"should": [a(), b(), r()]}),
        page("a2 b1 c1 d1 e1"),
    );
    push("T10", &zero, json!({"should": [x()]}), page(""));
    let all_at_one = || page("a1 b1 c1 d1 e1 f1");
    push(
        "T11",
        &zero,
        json!({"should": [empty_bool()]}),
        all_at_one(),
    );
    let a_and_all = || page("a2 c2 b1 d1 e1 f1");
    push(
        "T12",
        &zero,
        json!({"should": [a(), empty_bool()]}),
        a_and_all(),
    );

    let r_then_a = json!({"must": [r()], "should": [a()]});
    push("T13", &optional, r_then_a.clone(), page("a2 d1 e1"));
    push("T14", &one, r_then_a.clone(), page("a2"));
    push(
        "T15",
        &[json!(2)],
        json!({"must": [r()], "should": [a(), b()]}),
        page(""),
    );
    let all_then_a = json!({"must": [empty_bool()], "should": [a()]});
    push("T16", &optional, all_then_a.clone(), a_and_all());
    push("T17", &one, all_then_a, page("a2 c2"));
    push(
        "T18",
        &zero,
        json!({"must": [], "filter": [], "should": [a()]}),
        page("a1 c1"),
    );
    let filter_r = json!({"filter": [r()], "should": [a()]});
    push("T19", &optional, filter_r.clone(), page("a1 d0 e0"));
    push("T20", &one, filter_r, page("a1"));
    push(
        "T21",
        &optional,
        json!({"filter": [empty_bool()], "should": [a()]}),
        page("a1 c1 b0 d0 e0 f0"),
    );
    let not_r = json!({"must_not": [r()], "should": [a(), b()]});
    push("T22", &none, not_r.clone(), page("b1 c1"));
    push("T23", &zero, not_r.clone(), page("b1 c1"));
    push("T24", &one, not_r, page("b1 c1"));
    push(
        "T25",
        &optional,
        json!({"must_not": [r()]}),
        page("b0 c0 f0"),
    );
    let ignored = [absent.clone(), json!(0), json!(1), json!(5)];
    push("T26 {}", &ignored, json!({}), all_at_one());
    push(
        "T26 empty arrays",
        &ignored,
        json!({"must": [], "filter": [], "must_not": [], "should": []}),
        all_at_one(),
    );
    push("T27", &one, json!({"should": [z(), b()]}), page("a1 b1 c1"));
    push(
        "T28",
        &[json!(2)],
        json!({"should": [z(), r()]}),
        page("a2"),
    );
    push("T31", &none, json!({"filter": [z()]}), page("a0 c0"));
    push(
        "T32",
        &none,
        json!({"must": [everything()], "filter": [z()]}),
        page("a1 c1"),
    );
    push(
        "T33",
        &none,
        json!({"must": [everything()], "must_not": [z()]}),
        page("b1 d1 e1 f1"),
    );

    // Negative and percentage thresholds beside a required clause: here 0
    // and 1 return different pages, so the resolved value is visible.
    let to_zero = [json!(-1), json!("0%"), json!("50%")];
    push("T35", &to_zero, r_then_a, page("a2 d1 e1"));
    push(
        "T36",
        &[json!("25%")],
        json!({"must": [r()], "should": [a(), b(), r()]}),
        page("a3 d2 e2"),
    );

    // Several scored `match` / `term` clauses: `should_drives` and the batched
    // term groups of `weigh_bool` only serve these. In both fields each record
    // has one token, so ES 8.6.1 scores ln(1 + (6 - df + 0.5) / (df + 0.5)).
    let two = 2.8_f64.ln();
    let four = (1.0 + 2.5 / 4.5_f64).ln();
    let label = |value: &str| json!({"match": {"label": value}});
    let zone = |value: &str| json!({"term": {"zone": value}});
    push(
        "T5 match",
        &optional,
        json!({"should": [label("zulvex"), label("mordak")]}),
        vec![("a", two), ("b", two), ("c", two), ("f", two)],
    );
    push(
        "T5 term",
        &optional,
        json!({"should": [zone("north"), zone("south")]}),
        vec![
            ("a", two),
            ("c", two),
            ("b", four),
            ("d", four),
            ("e", four),
            ("f", four),
        ],
    );
    push(
        "T5 match and term",
        &optional,
        json!({"should": [label("zulvex"), zone("north")]}),
        vec![("a", 2.0 * two), ("c", 2.0 * two)],
    );
    push(
        "T23 match",
        &optional,
        json!({"must_not": [r()], "should": [label("zulvex"), label("quistel")]}),
        vec![("c", two)],
    );
    push(
        "T23 match and term",
        &optional,
        json!({"must_not": [r()], "should": [label("zulvex"), zone("north")]}),
        vec![("c", 2.0 * two)],
    );

    for (name, query, page) in [
        (
            "T29",
            csv_query(json!({"bool": {"should": []}})),
            page("a2 c2"),
        ),
        (
            "T30",
            csv_query(json!({"bool": {"should": [r()]}})),
            page("a2"),
        ),
        (
            "T34",
            json!({"function_score": {
                "query": everything(), "functions": [{"filter": z(), "weight": 2}]
            }}),
            page("a2 c2 b1 d1 e1 f1"),
        ),
    ] {
        let name = name.to_owned();
        rows.push(Row { name, query, page });
    }
    rows
}

fn row(name: &str) -> Row {
    rows()
        .into_iter()
        .find(|row| row.name == name)
        .unwrap_or_else(|| panic!("no row {name}"))
}

fn assert_page(state: &AppState, query: &Value, expected: &[(&str, f64)], label: &str) {
    let response = run(
        state,
        &json!({"size": 10, "track_total_hits": true, "query": query}),
    );
    let hits = response["hits"]["hits"].as_array().expect("hits");
    let same = hits.len() == expected.len()
        && hits.iter().zip(expected).all(|(hit, (id, score))| {
            hit["_id"] == *id
                && hit["_score"]
                    .as_f64()
                    .is_some_and(|actual| (actual - score).abs() < 1e-6)
        });
    assert!(
        same && response["hits"]["total"] == json!({"value": expected.len(), "relation": "eq"}),
        "{label}: {query}\nexpected {expected:?}\nobserved {}",
        response["hits"]
    );
}

#[test]
fn truth_table_holds_in_every_context_and_on_both_paths() {
    let served_exactly = ["T2 0", "T5 0", "T29", "T30", "T32"];
    let rows = rows();
    for name in served_exactly {
        assert!(rows.iter().any(|row| row.name == name), "{name}");
    }
    for disk in [false, true] {
        let state = fixture(disk);
        for exact_disabled in [false, true] {
            set_exact_bool_topk_disabled_for_test(exact_disabled);
            for Row { name, query, page } in &rows {
                let label = format!("{name}, disk {disk}, exact path disabled {exact_disabled}");
                take_exact_bool_topk_served_for_test();
                assert_page(&state, query, page, &label);
                let served = take_exact_bool_topk_served_for_test();
                if !exact_disabled && served_exactly.contains(&name.as_str()) {
                    assert_eq!(served, 1, "{label}: not served by the exact path");
                }
                // A nested `bool` with only `must_not` is a separate defect.
                if name.starts_with("T25") {
                    continue;
                }
                let matched = |id: &str| page.iter().any(|(hit, _)| *hit == id);
                let in_order = |keep: bool, score: f64| -> Page {
                    ["a", "b", "c", "d", "e", "f"]
                        .into_iter()
                        .filter(|id| matched(id) == keep)
                        .map(|id| (id, score))
                        .collect()
                };
                for (context, wrapped, expected) in [
                    ("must", json!({"bool": {"must": [query]}}), page.clone()),
                    (
                        "function_score",
                        json!({"function_score": {"query": query}}),
                        page.clone(),
                    ),
                    (
                        "filter",
                        json!({"bool": {"filter": [query]}}),
                        in_order(true, 0.0),
                    ),
                    (
                        "must_not",
                        json!({"bool": {"must": [everything()], "must_not": [query]}}),
                        in_order(false, 1.0),
                    ),
                ] {
                    assert_page(&state, &wrapped, &expected, &format!("{label}, {context}"));
                }
            }
        }
        set_exact_bool_topk_disabled_for_test(false);
    }
}

#[test]
fn sorts_and_aggregations_see_only_the_matching_records() {
    for disk in [false, true] {
        let state = fixture(disk);
        for (name, by_label, by_rank, zones) in [
            ("T2 0", vec!["a", "c"], vec!["c", "a"], vec![("north", 2)]),
            ("T29", vec!["a", "c"], vec!["c", "a"], vec![("north", 2)]),
            (
                "T23 0",
                vec!["b", "c"],
                vec!["c", "b"],
                vec![("north", 1), ("south", 1)],
            ),
            ("T30", vec!["a"], vec!["a"], vec![("north", 1)]),
        ] {
            let query = row(name).query;
            for (sort, expected) in [
                (json!([{"label.raw": "asc"}]), &by_label),
                (json!([{"rank": "desc"}]), &by_rank),
            ] {
                let response = run(
                    &state,
                    &json!({"size": 10, "track_total_hits": true, "query": query, "sort": sort}),
                );
                let label = format!("{name}, disk {disk}, {sort}");
                assert_eq!(ids(&response), *expected, "{label}");
                assert_eq!(
                    response["hits"]["total"]["value"],
                    expected.len(),
                    "{label}"
                );
            }
            for mode in [Some(true), Some(false), None] {
                set_doc_values_aggs_override_for_test(mode);
                let response = run(
                    &state,
                    &json!({"size": 0, "track_total_hits": true, "query": query,
                            "aggs": {"zones": {"terms": {"field": "zone"}}}}),
                );
                set_doc_values_aggs_override_for_test(None);
                let label = format!("{name}, disk {disk}, doc values {mode:?}");
                let expected: Vec<Value> = zones
                    .iter()
                    .map(|(key, count)| json!({"key": key, "doc_count": count}))
                    .collect();
                assert_eq!(
                    response["aggregations"]["zones"]["buckets"],
                    json!(expected),
                    "{label}"
                );
                assert_eq!(
                    response["hits"]["total"]["value"],
                    by_label.len(),
                    "{label}"
                );
            }
        }
    }
}

#[tokio::test]
async fn http_search_msearch_and_scroll_apply_the_same_threshold() {
    let router = app_router_with_state(AppRouterState {
        app: fixture(true),
        ..Default::default()
    });
    for name in ["T2 0", "T3 1", "T1"] {
        let query = row(name).query;
        let body = json!({"size": 10, "track_total_hits": true, "query": query});
        let search = format!("/{INDEX}/_search");
        // The second answer may come from the response cache.
        for attempt in 0..2 {
            let response = send(&router, Method::POST, &search, body.to_string()).await;
            assert_eq!(ids(&response), ["a", "c"], "{name}, attempt {attempt}");
        }
        let lines = format!("{}\n{body}\n", json!({"index": INDEX}));
        let response = send(&router, Method::POST, "/_msearch", lines).await;
        assert_eq!(ids(&response["responses"][0]), ["a", "c"], "{name}");

        let body = json!({"size": 1, "query": query}).to_string();
        let uri = format!("{search}?scroll=1m");
        let mut response = send(&router, Method::POST, &uri, body).await;
        let mut pages = vec![ids(&response)];
        for _ in 0..2 {
            let next = json!({"scroll": "1m", "scroll_id": response["_scroll_id"]}).to_string();
            response = send(&router, Method::POST, "/_search/scroll", next).await;
            pages.push(ids(&response));
        }
        assert_eq!(pages, [vec!["a"], vec!["c"], vec![]], "{name}");
    }
}

/// Reads the request and `_source` JSON only, nothing from `search.rs`.
fn oracle(query: &Value, source: &Value) -> Option<f64> {
    let (kind, body) = query.as_object().unwrap().iter().next().unwrap();
    match kind.as_str() {
        "match_all" => Some(1.0),
        "prefix" => {
            let (field, value) = body.as_object().unwrap().iter().next().unwrap();
            let text = source[field.as_str()].as_str().unwrap();
            text.starts_with(value.as_str().unwrap()).then_some(1.0)
        }
        "function_score" => oracle(&body["query"], source),
        "bool" => {
            let clauses = |key: &str| body[key].as_array().cloned().unwrap_or_default();
            let score = |clause: &Value| oracle(clause, source);
            let (must, filter) = (clauses("must"), clauses("filter"));
            let (must_not, should) = (clauses("must_not"), clauses("should"));
            if [&must, &filter, &must_not, &should]
                .iter()
                .all(|bucket| bucket.is_empty())
            {
                return Some(1.0);
            }
            if must_not.iter().any(|clause| score(clause).is_some())
                || filter.iter().any(|clause| score(clause).is_none())
            {
                return None;
            }
            let required: Vec<f64> = must.iter().map(score).collect::<Option<_>>()?;
            let optional: Vec<f64> = should.iter().filter_map(score).collect();
            let declared = body["minimum_should_match"].as_u64().unwrap_or(0) as usize;
            let no_required = must.is_empty() && filter.is_empty() && !should.is_empty();
            let needed = if no_required {
                declared.max(1)
            } else {
                declared
            };
            (optional.len() >= needed)
                .then(|| required.iter().sum::<f64>() + optional.iter().sum::<f64>())
        }
        other => panic!("unexpected clause {other}"),
    }
}

/// Deterministic xorshift, as in `search_cost_led_tests.rs`.
struct Random(u64);

impl Random {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }

    fn leaf(&mut self) -> Value {
        match self.below(6) {
            0 => a(),
            1 => b(),
            2 => x(),
            3 => r(),
            4 => everything(),
            _ => empty_bool(),
        }
    }

    fn tree(&mut self, depth: usize) -> Value {
        if depth == 0 {
            return self.leaf();
        }
        if self.below(6) == 0 {
            return json!({"function_score": {"query": self.tree(depth - 1)}});
        }
        let mut buckets = [(); 4].map(|()| {
            (0..self.below(3))
                .map(|_| match self.below(2) {
                    0 => self.tree(depth - 1),
                    _ => self.leaf(),
                })
                .collect::<Vec<_>>()
        });
        // Never a `bool` with only `must_not`: nested, it is a separate defect.
        if buckets[..3].iter().all(Vec::is_empty) {
            buckets[2].push(self.leaf());
        }
        let [must, filter, should, must_not] = buckets;
        let mut query = json!({"bool": {
            "must": must, "filter": filter, "should": should, "must_not": must_not
        }});
        if !should.is_empty() && self.below(2) == 0 {
            query["bool"]["minimum_should_match"] = json!(self.below(should.len() + 1));
        }
        query
    }
}

#[test]
fn generated_queries_agree_with_an_oracle_that_reads_only_json() {
    let states = [fixture(false), fixture(true)];
    let documents = documents();
    let mut random = Random(42);
    let mut zero_groups = 0;
    for number in 0..1_000 {
        let query = random.tree(3);
        zero_groups += usize::from(query.to_string().contains("\"minimum_should_match\":0"));
        let mut expected: Page = documents
            .iter()
            .filter_map(|(id, source)| Some((*id, oracle(&query, source)?)))
            .collect();
        // Stable: equal scores keep the insertion order.
        expected.sort_by(|left, right| right.1.total_cmp(&left.1));
        for (state, disk) in states.iter().zip([false, true]) {
            assert_page(
                state,
                &query,
                &expected,
                &format!("tree {number}, disk {disk}"),
            );
        }
    }
    assert!(zero_groups > 100, "only {zero_groups} trees declare 0");
}

/// The Elasticsearch gate must send every row of the table above.
#[test]
fn differential_replay_covers_the_truth_table() {
    let replay: Value = serde_json::from_str(include_str!(
        "../../../tests/matchid_compat/replays/should_threshold.json"
    ))
    .expect("replay");
    let requests = replay["requests"].as_array().expect("requests");
    let missing: Vec<String> = rows()
        .into_iter()
        .filter(|row| {
            !requests.iter().any(|entry| {
                entry["name"] == row.name && entry["request"]["body"]["query"] == row.query
            })
        })
        .map(|row| row.name)
        .collect();
    assert!(
        missing.is_empty(),
        "rows absent from the replay: {missing:?}"
    );
}
