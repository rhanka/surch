use super::*;

fn scroll_fixture() -> (AppState, String) {
    let state = AppState::default().for_bounded_search();
    for id in ["a", "b", "c"] {
        state.index_document("products", id, json!({"name":"desk"}));
    }
    let id = state.scroll_table.insert(ScrollContext {
        index: "products".into(),
        request: parse_search_request(r#"{"size":1}"#).unwrap(),
        cursor: 1,
        size: 1,
        expires_at: Instant::now() + std::time::Duration::from_secs(60),
    });
    (state, id)
}

#[test]
fn cancellation_scroll_abort_preserves_original_id_and_offset() {
    let (state, id) = scroll_fixture();
    let body = json!({"scroll_id":id,"scroll":"1m"}).to_string();
    let expired = ExecutionContext::new(Instant::now(), None);
    let response = handle_scroll(&state, &body, &expired, Instant::now());
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    assert_eq!(state.scroll_table.take(&id).unwrap().cursor, 1);
}

async fn response_json(response: axum::response::Response) -> Value {
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn scroll_ignores_query_timeout_and_delivers_each_document_once() {
    let state = AppState::default().for_bounded_search();
    for id in ["a", "b", "c"] {
        state.index_document("products", id, json!({"name":"desk"}));
    }
    let params = HashMap::from([("scroll".to_owned(), "1m".to_owned())]);
    let mut page = response_json(handle_search(
        &state,
        "products",
        &params,
        r#"{"size":1,"timeout":"0ms"}"#,
        &ExecutionContext::cancellable(),
        Instant::now(),
    ))
    .await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        assert_eq!(page["timed_out"], false);
        ids.push(page["hits"]["hits"][0]["_id"].as_str().unwrap().to_owned());
        let body = json!({"scroll_id":page["_scroll_id"],"scroll":"1m"}).to_string();
        page = response_json(handle_scroll(
            &state,
            &body,
            &ExecutionContext::cancellable(),
            Instant::now(),
        ))
        .await;
    }
    assert_eq!(page["hits"]["hits"], json!([]));
    ids.sort();
    assert_eq!(ids, ["a", "b", "c"]);
}

#[test]
fn scroll_never_publishes_a_truncated_page() {
    let (state, id) = scroll_fixture();
    let body = json!({"scroll_id":id,"scroll":"1m"}).to_string();
    let timeout = ExecutionContext::query_only(Instant::now());
    let response = handle_scroll(&state, &body, &timeout, Instant::now());
    assert!(!response.status().is_success());
    assert_eq!(state.scroll_table.take(&id).unwrap().cursor, 1);
}

#[test]
fn partial_total_is_a_lower_bound_unless_disabled() {
    let state = AppState::default();
    for mode in [json!(true), json!(3), json!(false)] {
        let body = json!({"timeout":"0ms","track_total_hits":mode});
        let request = parse_search_request(&body.to_string()).unwrap();
        let partial = run_search_checked(&state, &["products".into()], &request).unwrap();
        assert!(partial.timed_out);
        assert_eq!(
            json!(partial.shards),
            json!({"total":1,"successful":1,"skipped":0,"failed":0})
        );
        if mode == false {
            assert!(partial.hits.total.is_none());
        } else {
            assert_eq!(
                json!(partial.hits.total),
                json!({"value":0,"relation":"gte"})
            );
        }
    }
}

#[test]
fn partial_fallback_includes_each_requested_empty_aggregation() {
    let body = json!({"timeout":"0ms","aggs":{
        "tags":{"terms":{"field":"tag"}},
        "days":{"date_histogram":{"field":"date","calendar_interval":"day"}},
        "unique":{"cardinality":{"field":"id"}},
        "page":{"composite":{"sources":[{"key":{"terms":{"field":"tag"}}}]}}
    }});
    let request = parse_search_request(&body.to_string()).unwrap();
    let partial = run_search_checked(&AppState::default(), &["products".into()], &request).unwrap();
    assert!(partial.timed_out);
    assert_eq!(
        json!(partial)["aggregations"],
        json!({
            "tags":{"doc_count_error_upper_bound":0,"sum_other_doc_count":0,"buckets":[]},
            "days":{"buckets":[]},"unique":{"value":0},"page":{"buckets":[]}
        })
    );
}
