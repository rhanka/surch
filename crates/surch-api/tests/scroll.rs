//! Integration tests for the `_search?scroll=…` / `POST /_search/scroll`
//! lifecycle (matchID intake batch §2.9).

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
};
use serde_json::{json, Value};
use surch_api::app_router;
use tower::ServiceExt;

async fn response_json(response: axum::response::Response<Body>) -> Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");
    serde_json::from_slice(&body).expect("response body should be JSON")
}

/// Index 5 documents under `docs/_doc/<id>` so we can paginate a known
/// fixture corpus by 2-row pages.
async fn seed_five_docs(router: &axum::Router) {
    for (id, name) in [
        ("d1", "alpha"),
        ("d2", "beta"),
        ("d3", "gamma"),
        ("d4", "delta"),
        ("d5", "epsilon"),
    ] {
        let body = format!(r#"{{"name":"{name}"}}"#);
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri(format!("/docs/_doc/{id}"))
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");
        assert_eq!(response.status(), StatusCode::CREATED, "doc {id} indexed");
    }
}

#[tokio::test]
async fn search_with_scroll_returns_scroll_id_and_first_page() {
    let router = app_router();
    seed_five_docs(&router).await;

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/docs/_search?scroll=1m")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}},"size":2}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    let scroll_id = body
        .get("_scroll_id")
        .and_then(Value::as_str)
        .expect("first page should expose _scroll_id");
    assert!(!scroll_id.is_empty(), "scroll id should not be empty");

    let hits = body["hits"]["hits"]
        .as_array()
        .expect("hits should be an array");
    assert_eq!(hits.len(), 2, "first page returns size=2 hits");
    assert_eq!(
        body["hits"]["total"]["value"].as_u64(),
        Some(5),
        "total reflects the full corpus"
    );
}

#[tokio::test]
async fn scroll_followup_returns_next_page_and_eventually_empty() {
    let router = app_router();
    seed_five_docs(&router).await;

    let initial = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/docs/_search?scroll=1m")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}},"size":2}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(initial.status(), StatusCode::OK);
    let initial_body = response_json(initial).await;
    let mut scroll_id = initial_body["_scroll_id"]
        .as_str()
        .expect("first page should expose _scroll_id")
        .to_string();
    let mut seen = initial_body["hits"]["hits"]
        .as_array()
        .expect("hits should be an array")
        .len();

    // Second page — should contain the next 2 docs and a fresh scroll id.
    let next_body = format!(r#"{{"scroll":"1m","scroll_id":"{scroll_id}"}}"#);
    let next = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_search/scroll")
                .header("content-type", "application/json")
                .body(Body::from(next_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(next.status(), StatusCode::OK);
    let next_json = response_json(next).await;
    let next_hits = next_json["hits"]["hits"]
        .as_array()
        .expect("hits should be an array");
    assert_eq!(next_hits.len(), 2, "second page returns the next 2 docs");
    seen += next_hits.len();
    scroll_id = next_json["_scroll_id"]
        .as_str()
        .expect("non-empty page should keep returning a scroll id")
        .to_string();

    // Third page — should be the trailing single doc.
    let third_body = format!(r#"{{"scroll":"1m","scroll_id":"{scroll_id}"}}"#);
    let third = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_search/scroll")
                .header("content-type", "application/json")
                .body(Body::from(third_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(third.status(), StatusCode::OK);
    let third_json = response_json(third).await;
    let third_hits = third_json["hits"]["hits"]
        .as_array()
        .expect("hits should be an array");
    assert_eq!(third_hits.len(), 1, "third page returns the tail doc");
    seen += third_hits.len();
    assert_eq!(seen, 5, "scroll iterates the full corpus exactly once");

    // The third page exhausted the corpus; the scroll context is not
    // reinstalled, so a follow-up scroll with its id is treated as a
    // missing context. We accept either the new id (empty next page)
    // or — when the cursor sat exactly on `total` — its absence.
    if let Some(tail_id) = third_json["_scroll_id"].as_str() {
        let tail_body = format!(r#"{{"scroll":"1m","scroll_id":"{tail_id}"}}"#);
        let tail = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_search/scroll")
                    .header("content-type", "application/json")
                    .body(Body::from(tail_body))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");
        assert_eq!(tail.status(), StatusCode::OK);
        let tail_json = response_json(tail).await;
        assert_eq!(
            tail_json["hits"]["hits"]
                .as_array()
                .expect("hits should be an array")
                .len(),
            0,
            "scroll past the tail returns an empty page"
        );
    }
}

#[tokio::test]
async fn scroll_unknown_id_returns_404() {
    let router = app_router();
    seed_five_docs(&router).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_search/scroll")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"scroll":"1m","scroll_id":"deadbeefdeadbeefdeadbeefdeadbeef"}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let body = response_json(response).await;
    assert_eq!(
        body["error"]["type"].as_str(),
        Some("search_phase_execution_exception"),
        "ES scroll query phase"
    );
}

/// A scroll id Surch could not have issued is rejected as ES 8.6.1 does
/// (es-oracle pass 6, `invalid_scroll_id`): 400 "Cannot parse scroll id",
/// caused by the decoder or the first length check; an id whose failure
/// is not reproduced (padding) keeps the missing-context 404.
#[tokio::test]
async fn scroll_unparsable_id_returns_the_es_400() {
    let router = app_router();
    seed_five_docs(&router).await;
    let cases = [
        (
            "abc",
            serde_json::json!({"type": "e_o_f_exception",
                               "reason": "tried to read: 105 bytes but only 1 remaining"}),
        ),
        (
            "ab+c",
            serde_json::json!({"type": "illegal_argument_exception",
                               "reason": "Illegal base64 character 2b"}),
        ),
        (
            "A",
            serde_json::json!({"type": "illegal_argument_exception",
                               "reason": "Input byte[] should at least have 2 bytes for base64 bytes"}),
        ),
        (
            "aécd",
            serde_json::json!({"type": "illegal_argument_exception",
                               "reason": "Illegal base64 character -17"}),
        ),
        (
            "abcde",
            serde_json::json!({"type": "illegal_argument_exception",
                               "reason": "Last unit does not have enough valid bits"}),
        ),
    ];
    for (id, cause) in cases {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_search/scroll")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        serde_json::json!({"scroll": "1m", "scroll_id": id}).to_string(),
                    ))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{id}");
        assert_eq!(
            response_json(response).await,
            serde_json::json!({
                "error": {
                    "root_cause": [{"type": "illegal_argument_exception",
                                    "reason": "Cannot parse scroll id"}],
                    "type": "illegal_argument_exception",
                    "reason": "Cannot parse scroll id",
                    "caused_by": cause
                },
                "status": 400
            }),
            "{id}"
        );
    }
}

#[tokio::test]
async fn scroll_id_with_padding_keeps_the_missing_context_404() {
    let router = app_router();
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_search/scroll")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"scroll":"1m","scroll_id":"AA=="}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

async fn call(
    router: &axum::Router,
    method: Method,
    path: &str,
    body: Value,
    status: u16,
) -> Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status().as_u16(), status, "{path}");
    response_json(response).await
}

async fn open(router: &axum::Router, ttl: &str, status: u16) -> Value {
    call(
        router,
        Method::POST,
        &format!("/docs/_search?scroll={ttl}"),
        json!({"size":2}),
        status,
    )
    .await
}

#[tokio::test]
async fn scroll_pins_the_original_hits_sources_and_total_across_refresh() {
    let router = app_router();
    seed_five_docs(&router).await;
    let first = open(&router, "1m", 200).await;
    let before = call(
        &router,
        Method::POST,
        "/docs/_search",
        json!({"from":2,"size":2}),
        200,
    )
    .await;
    call(
        &router,
        Method::PUT,
        "/docs/_doc/d3",
        json!({"name":"changed"}),
        200,
    )
    .await;
    call(&router, Method::DELETE, "/docs/_doc/d4", json!({}), 200).await;
    call(&router, Method::POST, "/docs/_refresh", json!({}), 200).await;
    let next = call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":first["_scroll_id"],"scroll":"1m"}),
        200,
    )
    .await;
    assert_eq!(next["hits"], before["hits"]);
    assert_eq!(open(&router, "1m", 200).await["hits"]["total"]["value"], 4);
}

#[tokio::test]
async fn scroll_limit_clear_and_all_release_capacity() {
    let router = app_router();
    seed_five_docs(&router).await;
    call(
        &router,
        Method::PUT,
        "/_cluster/settings",
        json!({"persistent":{"search.max_open_scroll_context":1}}),
        200,
    )
    .await;
    let first = open(&router, "1m", 200).await;
    let rejected = open(&router, "1m", 429).await;
    assert_eq!(
        rejected["error"]["root_cause"][0]["type"],
        "too_many_scroll_contexts_exception"
    );
    let next = call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":first["_scroll_id"],"scroll":"1m"}),
        200,
    )
    .await;
    let ids = json!({"scroll_id":[next["_scroll_id"],next["_scroll_id"]]});
    assert_eq!(
        call(&router, Method::DELETE, "/_search/scroll", ids.clone(), 200).await,
        json!({"succeeded":true,"num_freed":1})
    );
    assert_eq!(
        call(&router, Method::DELETE, "/_search/scroll", ids, 404).await,
        json!({"succeeded":true,"num_freed":0})
    );
    call(
        &router,
        Method::PUT,
        "/_cluster/settings",
        json!({"persistent":{"search.max_open_scroll_context":null}}),
        200,
    )
    .await;
    let one = open(&router, "1m", 200).await;
    open(&router, "1m", 200).await;
    assert_eq!(
        call(
            &router,
            Method::DELETE,
            "/_search/scroll/_all",
            json!({}),
            200
        )
        .await,
        json!({"succeeded":true,"num_freed":2})
    );
    call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":one["_scroll_id"]}),
        404,
    )
    .await;
}

#[tokio::test]
async fn scroll_expiry_and_renewal() {
    let router = app_router();
    seed_five_docs(&router).await;
    let expired = open(&router, "1ms", 200).await;
    let first = open(&router, "250ms", 200).await;
    let next = call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":first["_scroll_id"],"scroll":"1m"}),
        200,
    )
    .await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let missing = call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":expired["_scroll_id"]}),
        404,
    )
    .await;
    assert_eq!(
        missing["error"]["root_cause"][0]["type"],
        "search_context_missing_exception"
    );
    call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":next["_scroll_id"],"scroll":"1m"}),
        200,
    )
    .await;
}

#[tokio::test]
async fn scroll_bytes_limit_is_separate_from_count_and_released_on_clear() {
    let router = app_router();
    seed_five_docs(&router).await;
    let settings = |n| json!({"transient":{"search.max_open_scroll_bytes":n}});
    call(&router, Method::PUT, "/_cluster/settings", settings(1), 200).await;
    let failed = open(&router, "1m", 429).await;
    assert_eq!(
        failed["error"]["root_cause"][0]["type"],
        "circuit_breaking_exception"
    );
    call(
        &router,
        Method::PUT,
        "/_cluster/settings",
        settings(1_000_000),
        200,
    )
    .await;
    let id = open(&router, "1m", 200).await;
    call(&router, Method::PUT, "/_cluster/settings", settings(1), 200).await;
    let next = call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":id["_scroll_id"]}),
        200,
    )
    .await;
    assert_eq!(next["hits"]["hits"].as_array().unwrap().len(), 2);
    open(&router, "1m", 429).await;
    assert_eq!(
        call(
            &router,
            Method::DELETE,
            "/_search/scroll/_all",
            json!({}),
            200
        )
        .await["num_freed"],
        1
    );
    call(
        &router,
        Method::PUT,
        "/_cluster/settings",
        settings(1_000_000),
        200,
    )
    .await;
    open(&router, "1m", 200).await;
}

#[tokio::test]
async fn review_missing_context_matches_es_861() {
    let router = app_router();
    let id = "deadbeefdeadbeefdeadbeefdeadbeef";
    let response = call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":id}),
        404,
    )
    .await;
    let cause = json!({"type":"search_context_missing_exception","reason":format!("No search context found for id [{id}]")});
    assert_eq!(
        response,
        json!({"error":{"root_cause":[cause],"type":"search_phase_execution_exception",
        "reason":"all shards failed","phase":"query","grouped":true,
        "failed_shards":[{"shard":-1,"index":null,"reason":cause}],"caused_by":cause},"status":404})
    );
}

#[tokio::test]
async fn review_clear_validates_entire_list_before_freeing() {
    let router = app_router();
    seed_five_docs(&router).await;
    let id = open(&router, "1m", 200).await;
    for bad in ["abc", "AA==", "invalid!", "invalid"] {
        let response = call(
            &router,
            Method::DELETE,
            "/_search/scroll",
            json!({"scroll_id":[id["_scroll_id"],bad]}),
            400,
        )
        .await;
        assert_eq!(response["error"]["reason"], "Cannot parse scroll id");
    }
    call(
        &router,
        Method::POST,
        "/_search/scroll",
        json!({"scroll_id":id["_scroll_id"]}),
        200,
    )
    .await;
}

#[tokio::test]
async fn review_cluster_settings_merge_and_report_known_limits() {
    let router = app_router();
    for body in [
        json!({"persistent":{},"transient":{}}),
        json!({"persistent":{"cluster.routing.allocation.enable":"all"}}),
        json!({"persistent":{"search.max_open_scroll_bytes":200000,"search.max_open_scroll_context":8,"other":123},
               "transient":{"search":{"max_open_scroll_context":"2","other":1}}}),
    ] {
        call(&router, Method::PUT, "/_cluster/settings", body, 200).await;
    }
    let expected = json!({"persistent":{"search":{"max_open_scroll_bytes":"200000","max_open_scroll_context":"8"}},
        "transient":{"search":{"max_open_scroll_context":"2"}}});
    assert_eq!(
        call(&router, Method::GET, "/_cluster/settings", json!({}), 200).await,
        expected
    );
    call(&router, Method::PUT,"/_cluster/settings",json!({"persistent":{"search.max_open_scroll_context":3},"transient":{"search.max_open_scroll_bytes":-1}}),400).await;
    assert_eq!(
        call(&router, Method::GET, "/_cluster/settings", json!({}), 200).await,
        expected
    );
}

#[tokio::test]
async fn bulk_refresh_is_visible_before_search_and_scroll_agrees() {
    for (url, builds) in [
        ("/docs/_bulk?refresh=wait_for", 1),
        ("/_bulk?refresh=true", 1),
        ("/docs/_bulk", 0),
    ] {
        let shared = surch_api::AppRouterState::default();
        let state = shared.app.clone();
        let router = surch_api::app_router_with_state(shared);
        let body = (0..8)
            .map(|n| format!("{{\"index\":{{\"_index\":\"docs\",\"_id\":\"{n}\"}}}}\n{{\"name\":\"marie\"}}\n"))
            .collect::<String>();
        let res = router
            .clone()
            .oneshot(
                Request::post(url)
                    .header("content-type", "application/x-ndjson")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), 200);
        assert_eq!(response_json(res).await["errors"], false);
        assert_eq!(state.index_terms_build_count("docs"), builds, "{url}");
        let query = json!({"query":{"term":{"name":"marie"}}});
        let search = call(&router, Method::POST, "/docs/_search", query.clone(), 200).await;
        let scroll = call(&router, Method::POST, "/docs/_search?scroll=1m", query, 200).await;
        assert_eq!(search["hits"]["total"]["value"], 8);
        assert_eq!(scroll["hits"], search["hits"]);
    }
}

#[tokio::test]
async fn scroll_document_refresh_barriers_preserve_write_revisions() {
    let router = app_router();
    let operations = [
        (
            Method::PUT,
            "/docs/_doc/1?refresh=true",
            json!({"name":"old"}),
            201,
            1,
            1,
        ),
        (
            Method::PUT,
            "/docs/_create/2?refresh=wait_for",
            json!({"name":"other"}),
            201,
            1,
            2,
        ),
        (
            Method::POST,
            "/docs/_update/1?refresh=true",
            json!({"doc":{"name":"new"}}),
            200,
            2,
            2,
        ),
        (
            Method::DELETE,
            "/docs/_doc/2?refresh=wait_for",
            json!({}),
            200,
            2,
            1,
        ),
    ];
    for (seq, (method, url, body, status, version, count)) in operations.into_iter().enumerate() {
        let write = call(&router, method, url, body, status).await;
        assert_eq!(write["_seq_no"], seq);
        assert_eq!(write["_version"], version);
        let page = open(&router, "1m", 200).await;
        assert_eq!(page["hits"]["total"]["value"], count);
        let search = call(
            &router,
            Method::POST,
            "/docs/_search",
            json!({"size":2}),
            200,
        )
        .await;
        assert_eq!(page["hits"], search["hits"]);
        if seq == 3 {
            let updated = page["hits"]["hits"]
                .as_array()
                .unwrap()
                .iter()
                .find(|h| h["_id"] == "1")
                .expect("doc 1 present after update");
            assert_eq!(updated["_source"]["name"], "new");
        }
    }
    call(
        &router,
        Method::PUT,
        "/docs/_doc/3?refresh=invalid",
        json!({}),
        400,
    )
    .await;
    assert_eq!(open(&router, "1m", 200).await["hits"]["total"]["value"], 1);
}
