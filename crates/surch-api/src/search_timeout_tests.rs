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
