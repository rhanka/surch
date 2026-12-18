use super::*;

fn scroll_fixture() -> (AppState, String) {
    let state = AppState::default().for_bounded_search();
    for id in ["a", "b", "c"] {
        state.index_document("products", id, json!({"name":"desk"}));
    }
    state.refresh_index("products").unwrap();
    let id = state.scroll_table.insert(ScrollContext {
        indices: vec!["products".into()],
        snapshot: state.scroll_snapshot(&["products".into()]).unwrap(),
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
    state.refresh_index("products").unwrap();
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

#[test]
fn timeout_uses_shared_time_values_and_requires_units_for_nonzero_numbers() {
    for text in ["1s", "25ms", "5micros", "1nanos", "0", "2d"] {
        let body = json!({"timeout":text});
        let request = parse_search_request(&body.to_string()).unwrap();
        assert_eq!(request.timeout, crate::cluster::parse_time_value(text));
    }
    for value in [json!(5000), json!("5000"), json!("1M"), json!(false)] {
        let body = json!({"timeout":value});
        assert_eq!(
            parse_search_request(&body.to_string()).unwrap_err().status,
            400
        );
    }
    assert_eq!(
        parse_search_request(r#"{"timeout":0}"#).unwrap().timeout,
        Some(std::time::Duration::ZERO)
    );
    assert_eq!(
        parse_search_request(r#"{"timeout":-1}"#).unwrap().timeout,
        None
    );
}

// Replayed offline through ES 8.6.1 SearchSourceBuilder.parseXContent.
#[test]
fn timeout_es_861_scalar_forms() {
    for (token, reason) in [
        ("5000", "unit is missing or unrecognized"),
        ("0.0", "unit is missing or unrecognized"),
        (r#""1.5s""#, "fractional time values are not supported"),
        (r#""-2ms""#, "negative durations are not supported"),
    ] {
        let body = format!(r#"{{"timeout":{token}}}"#);
        let error = parse_search_request(&body).unwrap_err();
        assert_eq!(error.status, 400);
        assert_eq!(error.error.error_type, "illegal_argument_exception");
        assert!(error.error.reason.ends_with(reason), "{error:?}");
    }
    for (text, expected) in [
        ("5 MS", Some(std::time::Duration::from_millis(5))),
        ("+1m", Some(std::time::Duration::from_secs(60))),
        ("00", Some(std::time::Duration::ZERO)),
        ("-1ms", None),
        ("-01", None),
    ] {
        let body = json!({"timeout":text});
        assert_eq!(
            parse_search_request(&body.to_string()).unwrap().timeout,
            expected
        );
    }
}

#[tokio::test]
async fn body_timeout_bypasses_existing_cache_entries_and_never_inserts() {
    let state = AppState::default();
    state.index_document("products", "sku", json!({"name":"desk"}));
    let search = |body| {
        handle_search(
            &state,
            "products",
            &HashMap::new(),
            body,
            &ExecutionContext::cancellable(),
            Instant::now(),
        )
    };
    for body in [r#"{"timeout":"0ms"}"#, r#"{"time\u006fut":"0ms"}"#] {
        state.search_cache_put(
            "products",
            &state.search_cache_generation("products"),
            hash_search_body(body),
            br#"{"took":0,"timed_out":false}"#.to_vec(),
            false,
            &ExecutionContext::cancellable(),
        );
        assert_eq!(response_json(search(body)).await["timed_out"], true);
    }
    for body in [r#"{"timeout":"1h"}"#, r#"{"timeout":"-1"}"#] {
        assert_eq!(response_json(search(body)).await["timed_out"], false);
        assert!(state
            .search_cache_get("products", hash_search_body(body))
            .is_none());
    }
    let normal = r#"{"query":{"term":{"timeout":"value"}}}"#;
    assert_eq!(response_json(search(normal)).await["timed_out"], false);
    assert!(state
        .search_cache_get("products", hash_search_body(normal))
        .is_some());
}

#[tokio::test]
async fn refresh_between_search_and_cache_publication_discards_old_result() {
    let state = AppState::default();
    state.index_document("products", "a", json!({"name":"desk"}));
    let mut racing = state.clone();
    let writer = state.clone();
    racing.before_cache_put = Some(std::sync::Arc::new(move || {
        writer.index_document("products", "b", json!({"name":"chair"}));
        writer.refresh_index("products").unwrap();
    }));
    let search = |state| {
        handle_search(
            state,
            "products",
            &HashMap::new(),
            "{}",
            &ExecutionContext::cancellable(),
            Instant::now(),
        )
    };
    let total = |page: Value| page["hits"]["total"]["value"].as_u64().unwrap();
    assert_eq!(total(response_json(search(&racing)).await), 1);
    assert_eq!(total(response_json(search(&state)).await), 2);
    assert!(state
        .search_cache_get("products", hash_search_body("{}"))
        .is_some());
}
