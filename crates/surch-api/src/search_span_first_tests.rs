use super::{
    parse_search_request, run_search_checked, scored_pair_ordering,
    take_exact_bool_topk_served_for_test, take_full_scan_fallbacks_for_test,
    take_scored_documents_for_test, take_scorers_prepared_for_test, SearchResponse, SpanScoreBound,
    TopN, EXACT_BOOL_TOPK_DISABLED,
};
use crate::state::{take_span_source_reads_for_test, AppState, DocumentWriteOperation};
use serde_json::{json, Value};
use std::cell::RefCell;
use std::collections::BinaryHeap;
use std::sync::{mpsc, Arc};
use std::time::Duration;
use surch_index::mapping::{AnalysisSettings, IndexMapping};

const INDEX: &str = "span-topk";

thread_local! {
    static ON_RANKING_STARTED: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

pub(super) fn on_ranking_started() {
    if let Some(hook) = ON_RANKING_STARTED.take() {
        hook();
    }
}

fn index(disk: bool) -> AppState {
    let app = AppState::default();
    app.create_index(INDEX, None, json!({}), Default::default());
    app.set_postings_disk_enabled(INDEX, disk);
    app
}

fn span(term: &str, end: u32) -> Value {
    json!({"span_first": {"match": {"span_term": {"name": term}}, "end": end}})
}

fn query(term: &str) -> Value {
    json!({"bool": {"must": {"match": {"anchor": "required"}}, "should": span(term, 1)}})
}

fn search(app: &AppState, body: &Value) -> SearchResponse {
    let request = parse_search_request(&body.to_string()).unwrap();
    run_search_checked(app, &[INDEX.to_owned()], &request).unwrap()
}

fn reference(app: &AppState, body: &Value) -> SearchResponse {
    let previous = EXACT_BOOL_TOPK_DISABLED.replace(true);
    let response = search(app, body);
    EXACT_BOOL_TOPK_DISABLED.set(previous);
    response
}

fn scores(response: &SearchResponse) -> Vec<(&str, u32)> {
    response
        .hits
        .hits
        .iter()
        .map(|hit| {
            (
                hit["_id"].as_str().unwrap(),
                (hit["_score"].as_f64().unwrap() as f32).to_bits(),
            )
        })
        .collect()
}

fn assert_same_hits(fast: &SearchResponse, slow: &SearchResponse) {
    assert_eq!(scores(fast), scores(slow));
    assert_eq!(
        fast.hits.max_score.map(|score| (score as f32).to_bits()),
        slow.hits.max_score.map(|score| (score as f32).to_bits()),
    );
    assert_eq!(fast.hits.total, slow.hits.total);
}

#[test]
fn span_topk_matches_reference_on_generated_windows() {
    for disk in [false, true] {
        let app = index(disk);
        let mut seed = 137_u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            seed >> 32
        };
        for id in 0..96 {
            let words = ["Martin", "Paul", "Jean"];
            let first = words[(next() % 3) as usize];
            let second = words[(next() % 3) as usize];
            let trailing = words[(next() % 3) as usize];
            app.index_document(
                INDEX,
                &id.to_string(),
                json!({
                    "anchor": "required",
                    "name": format!("{first} {second} {trailing}"),
                    "city": if next() % 2 == 0 { "Paris" } else { "Lyon" },
                    "country": if next() % 2 == 0 { "France" } else { "Suisse" }
                }),
            );
        }
        app.refresh_index(INDEX).unwrap();
        take_exact_bool_topk_served_for_test();
        take_full_scan_fallbacks_for_test();
        for term in ["martin", "paul", "jean", "MARTIN", "absent"] {
            for msm in 1..=3 {
                for (from, size) in [(0, 1), (0, 10), (5, 10), (100, 20)] {
                    let body = json!({"size": size, "from": from, "track_total_hits": true,
                        "query": {"bool": {"must": {"match": {"anchor": "required"}}, "should": {
                            "bool": {"minimum_should_match": msm, "should": [
                                span(term, 1), {"match": {"name": "Paul"}},
                                {"match": {"city": "Paris"}}, {"match": {"country": "France"}}
                            ]}
                        }}}
                    });
                    assert_same_hits(&search(&app, &body), &reference(&app, &body));
                }
            }
        }
        assert_eq!(take_exact_bool_topk_served_for_test(), 60);
        assert_eq!(take_full_scan_fallbacks_for_test(), 0);
    }
}

#[test]
fn span_heap_can_improve_an_equal_score_with_a_smaller_id() {
    let mut top = TopN::new(1, scored_pair_ordering);
    top.push((5.0, 100));
    let mut pending = BinaryHeap::from([
        SpanScoreBound {
            upper: 5.0,
            lower: 2.0,
            id: 9,
        },
        SpanScoreBound {
            upper: 5.0,
            lower: 2.0,
            id: 7,
        },
    ]);
    let best = pending.pop().unwrap();
    assert_eq!(best.id, 7);
    assert!(scored_pair_ordering(top.worst_when_full().unwrap(), &(best.upper, best.id)).is_gt());
    top.push((best.upper, best.id));
    assert_eq!(top.into_sorted_vec(), [(5.0, 7)]);
}

fn metric(app: &AppState, body: &Value) -> (SearchResponse, String) {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let response = metrics::with_local_recorder(&recorder, || search(app, body));
    (response, recorder.handle().render())
}

#[test]
fn span_topk_counts_reads_only_for_the_final_window() {
    let app = index(false);
    for id in 0..8 {
        app.index_document(
            INDEX,
            &id.to_string(),
            json!({
                "anchor": "required",
                "name": if id < 2 { "Martin Martin" } else { "Paul Martin" }
            }),
        );
    }
    app.refresh_index(INDEX).unwrap();

    let body = json!({"from": 1, "size": 1, "query": query("martin")});
    take_span_source_reads_for_test();
    let (hits, metrics) = metric(&app, &body);
    assert_same_hits(&hits, &reference(&app, &body));
    assert_eq!(take_span_source_reads_for_test(), 2);
    assert!(metrics.contains("surch_span_first_requests_total{regime=\"lazy_topk\"} 1"));
    assert!(metrics.contains("surch_span_first_reads_total{outcome=\"window_hit\"} 1"));
    assert!(metrics.contains("surch_span_first_reads_total{outcome=\"discarded\"} 1"));
    assert!(metrics.contains("surch_span_first_uncertain_skipped_total 6"));

    let (hits, metrics) = metric(&app, &json!({"size": 2, "query": query("MARTIN")}));
    assert_eq!(take_span_source_reads_for_test(), 2);
    let omitted = search(
        &app,
        &json!({"size": 2, "query": {"match": {"anchor": "required"}}}),
    );
    assert_same_hits(&hits, &omitted);
    assert!(metrics.contains("surch_span_first_requests_total{regime=\"dict_miss_noop\"} 1"));
    assert!(!metrics.contains("surch_span_first_reads_total"));

    for (term, regime) in [("martin", "lazy_topk"), ("MARTIN", "dict_miss_noop")] {
        for from in [0, 50] {
            take_scorers_prepared_for_test();
            take_scored_documents_for_test();
            let (response, metrics) = metric(
                &app,
                &json!({
                    "from": from, "size": 0, "query": query(term)
                }),
            );
            assert_eq!(response.hits.total.unwrap().value, 8);
            assert!(response.hits.max_score.is_none());
            assert!(response.hits.hits.is_empty());
            assert_eq!(take_scorers_prepared_for_test(), 0);
            assert_eq!(take_scored_documents_for_test(), 0);
            assert_eq!(take_span_source_reads_for_test(), 0);
            assert!(metrics.contains(&format!(
                "surch_span_first_requests_total{{regime=\"{regime}\"}} 1"
            )));
            assert!(!metrics.contains("surch_span_first_reads_total"));
            assert!(!metrics.contains("surch_span_first_discarded_reads"));
        }
    }
}

#[test]
fn span_topk_declines_when_analysis_can_stack_the_same_term() {
    let app = AppState::default();
    let mut mapping = IndexMapping::from_properties_value(&json!({
        "name": {"type": "text", "analyzer": "stacked"},
        "anchor": {"type": "text"}
    }))
    .unwrap();
    mapping.set_analysis(AnalysisSettings::from_analysis_value(&json!({
        "filter": {
            "fold_keep": {"type": "asciifolding", "preserve_original": true},
            "fold": {"type": "asciifolding"}
        },
        "analyzer": {
            "stacked": {"type": "custom", "tokenizer": "standard", "filter": ["lowercase", "fold_keep", "fold"]}
        }
    })).unwrap());
    app.create_index(INDEX, Some(mapping), json!({}), Default::default());
    app.index_document(INDEX, "1", json!({"anchor": "required", "name": "Martín"}));
    app.refresh_index(INDEX).unwrap();
    let body = json!({"query": query("martin")});
    let (response, metrics) = metric(&app, &body);
    assert_same_hits(&response, &reference(&app, &body));
    assert!(metrics.contains("surch_span_first_requests_total{regime=\"general_fallback\"} 1"));
}

#[test]
fn span_topk_routes_other_shapes_to_the_reference() {
    let app = index(false);
    app.index_document(
        INDEX,
        "one",
        json!({"anchor":"required", "name":"Martin Paul"}),
    );
    app.refresh_index(INDEX).unwrap();
    let anchor = json!({"match": {"anchor": "required"}});
    take_exact_bool_topk_served_for_test();
    for body in [
        json!({"query": {"bool": {"must": anchor, "should": [span("martin", 1), span("paul", 1)]}}}),
        json!({"query": {"bool": {"must": anchor, "should": span("martin", 2)}}}),
        json!({"query": {"bool": {"must": anchor, "must_not": span("paul", 1)}}}),
        json!({"query": query("martin"), "min_score": 0}),
        json!({"query": {"function_score": {"query": query("martin"), "functions": [{"weight": 2}]}}}),
        json!({"query": query("martin"), "sort": ["_doc"], "track_scores": true}),
        json!({"query": query("martin"), "size": 0, "min_score": 0, "aggs": {
            "anchors": {"terms": {"field": "anchor.raw"}}
        }}),
    ] {
        let (response, metrics) = metric(&app, &body);
        assert_same_hits(&response, &reference(&app, &body));
        assert!(metrics.contains("surch_span_first_requests_total{regime=\"general_fallback\"} 1"));
    }
    assert_eq!(take_exact_bool_topk_served_for_test(), 0);
}

#[test]
fn span_topk_refresh_between_recall_and_ranking_uses_live_ids_and_new_dictionary() {
    for disk in [false, true] {
        let mut app = index(disk);
        for id in ["delete", "replace", "keep"] {
            app.index_document(INDEX, id, json!({"anchor":"required", "name":"Paul"}));
        }
        app.refresh_index(INDEX).unwrap();
        let writer = app.clone();
        app.after_candidate_resolution_for_test = Some(Arc::new(move || {
            writer.apply_document_writes(vec![
                DocumentWriteOperation::Delete {
                    index: INDEX.to_owned(),
                    id: "delete".to_owned(),
                },
                DocumentWriteOperation::Index {
                    index: INDEX.to_owned(),
                    id: "replace".to_owned(),
                    source: json!({"name":"Martin"}),
                },
            ]);
            writer.refresh_index(INDEX).unwrap();
        }));
        let body = json!({"query": query("martin")});
        let (response, metrics) = metric(&app, &body);
        assert_eq!(response.hits.total.as_ref().unwrap().value, 1);
        assert_eq!(response.hits.hits[0]["_id"], "keep");
        assert!(metrics.contains("surch_span_first_requests_total{regime=\"lazy_topk\"} 1"));
        app.after_candidate_resolution_for_test = None;
        assert_same_hits(&response, &reference(&app, &body));
    }
}

#[test]
fn span_topk_does_not_reacquire_the_reader_with_a_bulk_writer_waiting() {
    let app = index(true);
    app.index_document(
        INDEX,
        "first",
        json!({"anchor":"required", "name":"Martin"}),
    );
    app.refresh_index(INDEX).unwrap();
    let (start, in_ranking) = mpsc::channel();
    let (attempted, attempt) = mpsc::channel();
    let (published, publication) = mpsc::channel();
    let writer_state = app.clone();
    let writer = std::thread::spawn(move || {
        in_ranking.recv_timeout(Duration::from_secs(3)).unwrap();
        attempted.send(()).unwrap();
        writer_state.apply_document_writes(vec![DocumentWriteOperation::Delete {
            index: INDEX.to_owned(),
            id: "first".to_owned(),
        }]);
        writer_state.refresh_index(INDEX).unwrap();
        let _ = published.send(());
    });
    let (done, result) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        ON_RANKING_STARTED.replace(Some(Box::new(move || {
            start.send(()).unwrap();
            attempt.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(matches!(
                publication.recv_timeout(Duration::from_millis(20)),
                Err(mpsc::RecvTimeoutError::Timeout)
            ));
        })));
        done.send(search(&app, &json!({"query": query("martin")})))
            .unwrap();
    });
    let response = result
        .recv_timeout(Duration::from_secs(4))
        .expect("ranking completes while the writer waits");
    assert_eq!(response.hits.hits[0]["_id"], "first");
    reader.join().unwrap();
    writer.join().unwrap();
}
