//! `range` on a `date` field (matchID `DATE_NAISSANCE_NORM`) answered from
//! the field's term dictionary instead of a full `_source` scan, and a root
//! `range` paginated without hydrating its whole match set.
//!
//! Oracle: [`query_matches`] on every live document's `_source`, the
//! predicate the full scan applied.

use std::collections::BTreeSet;

use serde_json::{json, Value};

use super::l1c_tests::{build, serialized, Layout, INDEX, LAYOUTS};
use super::{
    parse_search_request, query_matches, run_search, run_search_checked,
    take_full_scan_fallbacks_for_test, ROOT_RANGE_TOPK_DISABLED,
};
use crate::state::{inject_term_read_error_for_test, AppState};

const FIELD: &str = "DATE_NAISSANCE_NORM";

/// Descending dates over 1920-1979, one document in seven without any, and
/// values `yyyyMMdd` cannot parse (the INSEE placeholders).
fn corpus(total: usize) -> Vec<(String, Value)> {
    (0..total)
        .map(|n| {
            let mut source = json!({
                "UID": format!("uid{n:05}"),
                "SEXE": if n % 2 == 0 { "F" } else { "M" },
            });
            let date = match n % 50 {
                11 => "19400000".to_owned(),
                23 => "00000000".to_owned(),
                _ => format!("{}{:02}{:02}", 1979 - n % 60, 1 + n % 12, 1 + n % 28),
            };
            if n % 7 != 3 {
                source[FIELD] = json!(date);
                source["DATE_NAISSANCE"] = json!(date);
            }
            (format!("d{n:05}"), source)
        })
        .collect()
}

fn bounds() -> Vec<Value> {
    vec![
        json!({"gte": "19400101", "lte": "19401231"}),
        json!({"gt": "19400101", "lt": "19410101"}),
        json!({"gte": "19700101"}),
        json!({"lt": "19250101"}),
        json!({"gte": "now-70y", "lte": "now"}),
        json!({"gte": "20990101"}),
        // A number is `epoch_millis` for ES.
        json!({"lte": 0}),
    ]
}

fn oracle(state: &AppState, query: &Value) -> BTreeSet<String> {
    let request = parse_search_request(&json!({"query": query}).to_string()).expect("parses");
    let mapping = state.index_mapping(INDEX).expect("mapped");
    let query = request.query.expect("query");
    state
        .documents(INDEX)
        .into_iter()
        .filter(|document| query_matches(&query, &document.source, &mapping))
        .map(|document| document.id)
        .collect()
}

fn run(state: &AppState, body: &Value) -> Value {
    let request = parse_search_request(&body.to_string()).expect("parses");
    serde_json::from_str(&serialized(run_search(
        state,
        &[INDEX.to_owned()],
        &request,
    )))
    .expect("json")
}

fn hit_ids(response: &Value) -> BTreeSet<String> {
    response["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id").to_owned())
        .collect()
}

#[tokio::test]
async fn date_range_never_scans_the_sources_and_matches_them() {
    // More than `TERM_SCAN_SOURCE_CHECK_MAX` documents per `SEXE`, so the
    // sibling clause does not take the small-set `_source` check.
    let docs = corpus(4_400);
    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        for bounds in bounds() {
            let range = json!({"range": {FIELD: bounds}});
            for query in [
                range.clone(),
                json!({"bool": {"filter": [range]}}),
                json!({"bool": {"must": [{"term": {"SEXE": "F"}}], "filter": [range]}}),
                json!({"bool": {"should": [range, {"term": {"UID": "uid00003"}}],
                                "minimum_should_match": 1}}),
                json!({"bool": {"must": [
                    {"bool": {"must": [{"term": {"SEXE": "F"}}],
                              "should": [range, {"term": {"UID": "uid00004"}}],
                              "minimum_should_match": 1}},
                    {"range": {"DATE_NAISSANCE": {"lt": "19750101"}}}
                ]}}),
            ] {
                let expected = oracle(&state, &query);
                take_full_scan_fallbacks_for_test();
                let response = run(
                    &state,
                    &json!({"query": query, "size": 10_000, "track_total_hits": true}),
                );
                assert_eq!(
                    take_full_scan_fallbacks_for_test(),
                    0,
                    "{layout:?} scanned every _source for {query}"
                );
                assert_eq!(hit_ids(&response), expected, "{layout:?} {query}");
                assert_eq!(
                    response["hits"]["total"]["value"],
                    json!(expected.len()),
                    "{layout:?} {query}"
                );
            }
        }
    }
}

/// The bounded root path returns the general path's bytes, on the `date` field
/// and on the analysed text twin.
#[tokio::test]
async fn root_range_window_is_the_general_path_page() {
    let docs = corpus(1_200);
    for layout in LAYOUTS {
        let state = build(layout, &docs, &[]).await;
        for field in [FIELD, "DATE_NAISSANCE"] {
            let query = json!({"range": {field: {"gte": "19400101", "lte": "19451231"}}});
            for body in [
                json!({"query": query}),
                json!({"query": query, "from": 7, "size": 5, "_source": ["UID"]}),
                json!({"query": query, "size": 0}),
                json!({"query": query, "from": 9_000}),
                json!({"query": query, "track_total_hits": 10}),
                json!({"query": query, "min_score": 5.0}),
                json!({"query": query, "sort": [{FIELD: "asc"}], "size": 9}),
                json!({"query": query, "sort": [{FIELD: "desc"}], "from": 3, "size": 9}),
                json!({"query": query, "sort": [{FIELD: "asc"}], "track_scores": true}),
            ] {
                let sorted = body.get("sort").is_some();
                let fast = run(&state, &body);
                ROOT_RANGE_TOPK_DISABLED.with(|cell| cell.set(true));
                super::set_field_sort_topk_disabled_for_test(true);
                let reference = run(&state, &body);
                super::set_field_sort_topk_disabled_for_test(false);
                ROOT_RANGE_TOPK_DISABLED.with(|cell| cell.set(false));
                assert_eq!(fast.to_string(), reference.to_string(), "{layout:?} {body}");
                if !sorted {
                    let size_zero = body.get("size") == Some(&json!(0));
                    let filtered_out = body
                        .get("min_score")
                        .and_then(Value::as_f64)
                        .is_some_and(|min| min > 1.0);
                    if filtered_out {
                        assert_eq!(fast["hits"]["max_score"], Value::Null, "{body}");
                        assert_eq!(fast["hits"]["total"]["value"], json!(0), "{body}");
                        assert!(
                            fast["hits"]["hits"].as_array().is_some_and(Vec::is_empty),
                            "{body}"
                        );
                    } else if size_zero {
                        assert_eq!(fast["hits"]["max_score"], Value::Null, "{body}");
                        assert!(
                            fast["hits"]["hits"].as_array().is_some_and(Vec::is_empty),
                            "{body}"
                        );
                    } else {
                        assert!(
                            fast["hits"]["total"]["value"]
                                .as_u64()
                                .is_some_and(|total| total > 0),
                            "{body}"
                        );
                        assert_eq!(fast["hits"]["max_score"], json!(1.0), "{body}");
                        let hits = fast["hits"]["hits"].as_array().expect("hits");
                        if body.get("from") == Some(&json!(9_000)) {
                            assert!(hits.is_empty(), "{body}");
                        } else {
                            assert!(!hits.is_empty(), "{body}");
                            for hit in hits {
                                assert_eq!(hit["_score"], json!(1.0), "{body}");
                            }
                        }
                    }
                }
            }
        }
    }
}

/// Without the one-term-per-value certificate the dictionary proves nothing:
/// the `_source` scan still answers.
#[tokio::test]
async fn mixed_date_kinds_keep_the_source_scan() {
    let extra = [
        ("x1".to_owned(), json!({"UID": "x1", FIELD: 19_400_615})),
        (
            "x2".to_owned(),
            json!({"UID": "x2", FIELD: ["19400616", "19500101"]}),
        ),
    ];
    let state = build(LAYOUTS[0], &corpus(300), &extra).await;
    let query = json!({"range": {FIELD: {"gte": "19400101", "lte": "19401231"}}});
    let expected = oracle(&state, &query);
    assert!(expected.contains("x1"));
    take_full_scan_fallbacks_for_test();
    let response = run(&state, &json!({"query": query, "size": 1_000}));
    assert_eq!(take_full_scan_fallbacks_for_test(), 1);
    assert_eq!(hit_ids(&response), expected);
}

/// PR #131 (es-oracle pass 8): a root `range` on `short`, `date`, or `keyword`
/// scores its ES constant `1.0` (`_score: 1.0`, `max_score: 1.0`, `null` on
/// `size: 0` or empty result, `1.0` when `from > total` with `total > 0`) and
/// honours `min_score` (`0.5` keeps all, `2.0` drops all), with byte-for-byte
/// parity between `run_topk_root_range` / `run_topk_field_sort` and the
/// general path.
#[tokio::test]
async fn root_range_scores_its_constant_and_honours_min_score() {
    let docs: Vec<(String, Value)> = (0..180)
        .map(|n| {
            let mut source = json!({
                "UID": format!("uid{n:05}"),
                "SEXE": if n % 2 == 0 { "F" } else { "M" },
                FIELD: format!("{}{:02}{:02}", 1930 + n % 50, 1 + n % 12, 1 + n % 28),
            });
            if n % 7 != 3 {
                source["AGE_DECES"] = json!((n as i64 % 110) - 10);
            }
            (format!("d{n:05}"), source)
        })
        .collect();
    let layouts = [
        Layout::SingleRam,
        Layout::MultiSegment,
        Layout::DiskBackedWithDeletes,
    ];
    for layout in layouts {
        let state = build(layout, &docs, &[]).await;
        let run_both = |body: &Value| {
            let fast = run(&state, body);
            ROOT_RANGE_TOPK_DISABLED.with(|cell| cell.set(true));
            super::set_field_sort_topk_disabled_for_test(true);
            let reference = run(&state, body);
            super::set_field_sort_topk_disabled_for_test(false);
            ROOT_RANGE_TOPK_DISABLED.with(|cell| cell.set(false));
            assert_eq!(fast.to_string(), reference.to_string(), "{layout:?} {body}");
            fast
        };

        let cases = [
            (
                "short",
                json!({"range": {"AGE_DECES": {"gte": 8, "lte": 87}}}),
                json!({"range": {"AGE_DECES": {"gt": 200}}}),
            ),
            (
                "date",
                json!({"range": {FIELD: {"gte": "19400101", "lte": "19551231"}}}),
                json!({"range": {FIELD: {"gte": "20990101"}}}),
            ),
            (
                "keyword",
                json!({"range": {"UID": {"gte": "uid00010", "lte": "uid00049"}}}),
                json!({"range": {"UID": {"gte": "zzz"}}}),
            ),
        ];

        for (kind, query, empty_query) in cases {
            let expected = oracle(&state, &query);
            assert!(!expected.is_empty(), "{layout:?} {kind}: range must match");

            let plain = run_both(&json!({
                "query": query,
                "size": 10,
                "track_total_hits": true
            }));
            assert_eq!(
                plain["hits"]["total"]["value"],
                json!(expected.len()),
                "{layout:?} {kind}: total"
            );
            assert_eq!(
                plain["hits"]["max_score"],
                json!(1.0),
                "{layout:?} {kind}: max_score"
            );
            let hits = plain["hits"]["hits"].as_array().expect("hits");
            assert!(!hits.is_empty(), "{layout:?} {kind}: hits");
            for hit in hits {
                assert_eq!(hit["_score"], json!(1.0), "{layout:?} {kind}: _score");
            }

            let kept = run_both(&json!({
                "query": query,
                "size": 10,
                "min_score": 0.5,
                "track_total_hits": true
            }));
            assert_eq!(
                kept["hits"]["total"]["value"],
                json!(expected.len()),
                "{layout:?} {kind}: min_score 0.5 keeps all"
            );
            assert_eq!(kept["hits"]["max_score"], json!(1.0));

            let dropped = run_both(&json!({
                "query": query,
                "size": 10,
                "min_score": 2.0,
                "track_total_hits": true
            }));
            assert_eq!(
                dropped["hits"]["total"]["value"],
                json!(0),
                "{layout:?} {kind}: min_score 2.0 drops all"
            );
            assert!(dropped["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert_eq!(dropped["hits"]["max_score"], Value::Null);

            let size_zero = run_both(&json!({
                "query": query,
                "size": 0,
                "track_total_hits": true
            }));
            assert_eq!(size_zero["hits"]["total"]["value"], json!(expected.len()));
            assert!(size_zero["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert_eq!(size_zero["hits"]["max_score"], Value::Null);

            let past_end = run_both(&json!({
                "query": query,
                "from": 9_000,
                "size": 10,
                "track_total_hits": true
            }));
            assert_eq!(past_end["hits"]["total"]["value"], json!(expected.len()));
            assert!(past_end["hits"]["hits"]
                .as_array()
                .is_some_and(Vec::is_empty));
            assert_eq!(past_end["hits"]["max_score"], json!(1.0));

            let empty = run_both(&json!({
                "query": empty_query,
                "size": 10,
                "track_total_hits": true
            }));
            assert_eq!(empty["hits"]["total"]["value"], json!(0));
            assert!(empty["hits"]["hits"].as_array().is_some_and(Vec::is_empty));
            assert_eq!(empty["hits"]["max_score"], Value::Null);

            // Field-sorted range honours `min_score` identically on
            // `run_topk_field_sort` and the general path.
            let sorted_dropped = run_both(&json!({
                "query": query,
                "sort": [{FIELD: "asc"}],
                "min_score": 2.0,
                "size": 10,
                "track_total_hits": true
            }));
            assert_eq!(sorted_dropped["hits"]["total"]["value"], json!(0));
            assert_eq!(sorted_dropped["hits"]["max_score"], Value::Null);
        }
    }
}

/// A failed postings read is the 500, never a partial answer.
#[tokio::test]
async fn date_range_read_failure_is_an_error() {
    let state = build(LAYOUTS[0], &corpus(300), &[]).await;
    let body = json!({"query": {"range": {FIELD: {"gte": "19400101"}}}});
    let request = parse_search_request(&body.to_string()).expect("parses");
    inject_term_read_error_for_test();
    assert!(run_search_checked(&state, &[INDEX.to_owned()], &request).is_err());
}
