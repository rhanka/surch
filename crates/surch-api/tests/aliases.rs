use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use surch_api::app_router;
use tower::ServiceExt;

async fn response_json(response: axum::response::Response<Body>) -> serde_json::Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");
    serde_json::from_slice(&body).expect("response body should be json")
}

async fn create_index(router: &Router, name: &str) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri(format!("/{name}"))
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(response.status().is_success());
}

async fn post_aliases(router: &Router, body: &'static str) -> serde_json::Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_aliases")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    response_json(response).await
}

async fn get_json(router: &Router, path: &str) -> (StatusCode, serde_json::Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(path)
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    let status = response.status();
    (status, response_json(response).await)
}

#[tokio::test]
async fn aliases_action_add_creates_alias_pointing_at_index() {
    let router = app_router();
    create_index(&router, "products_v1").await;

    let body = post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"products_v1","alias":"products"}}]}"#,
    )
    .await;
    assert_eq!(body, serde_json::json!({"acknowledged": true}));

    let (status, response) = get_json(&router, "/_alias").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        serde_json::json!({
            "products_v1": {"aliases": {"products": {}}}
        })
    );
}

#[tokio::test]
async fn aliases_action_supports_atomic_add_and_remove() {
    let router = app_router();
    create_index(&router, "products_v0").await;
    create_index(&router, "products_v1").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"products_v0","alias":"products"}}]}"#,
    )
    .await;

    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"products_v1","alias":"products"}},
            {"remove":{"index":"products_v0","alias":"products"}}
        ]}"#,
    )
    .await;

    let (status, response) = get_json(&router, "/_alias/products").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        serde_json::json!({
            "products_v1": {"aliases": {"products": {}}}
        })
    );
}

#[tokio::test]
async fn aliases_action_preserves_definition_and_uses_write_index() {
    let router = app_router();
    create_index(&router, "logs_a").await;
    create_index(&router, "logs_b").await;

    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_a","alias":"logs","routing":"archive","is_write_index":false}},
            {"add":{"index":"logs_b","alias":"logs","routing":"current","is_write_index":true}}
        ]}"#,
    )
    .await;

    let (status, aliases) = get_json(&router, "/_alias/logs").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        aliases,
        serde_json::json!({
            "logs_a": {"aliases": {"logs": {"routing": "archive", "is_write_index": false}}},
            "logs_b": {"aliases": {"logs": {"routing": "current", "is_write_index": true}}}
        })
    );

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/logs/_doc/1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"event":"hello"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    assert_eq!(body["_index"], "logs_b");

    let (status, search) = get_json(&router, "/logs_b/_search").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(search["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn aliases_action_rejects_add_on_missing_index() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_aliases")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"actions":[{"add":{"index":"missing","alias":"foo"}}]}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await["error"]["type"],
        "index_not_found_exception"
    );
}

#[tokio::test]
async fn aliases_rejects_empty_actions_with_opensearch_error() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_aliases")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"actions":[]}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await["error"]["reason"],
        "_aliases `actions` must not be empty"
    );
}

#[tokio::test]
async fn put_index_alias_creates_alias_via_shortcut() {
    let router = app_router();
    create_index(&router, "logs_2026").await;

    let put_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/logs_2026/_alias/logs")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(put_response.status(), StatusCode::OK);

    let (status, response) = get_json(&router, "/logs_2026/_alias").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        serde_json::json!({
            "logs_2026": {"aliases": {"logs": {}}}
        })
    );
}

#[tokio::test]
async fn delete_index_alias_removes_alias_via_shortcut() {
    let router = app_router();
    create_index(&router, "metrics").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"metrics","alias":"current_metrics"}}]}"#,
    )
    .await;

    let delete_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/metrics/_alias/current_metrics")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(delete_response.status(), StatusCode::OK);

    let (status, response) = get_json(&router, "/_alias").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        serde_json::json!({
            "metrics": {"aliases": {}}
        })
    );
}

#[tokio::test]
async fn delete_index_drops_associated_aliases() {
    let router = app_router();
    create_index(&router, "ephemeral").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"ephemeral","alias":"alias_a"}}]}"#,
    )
    .await;

    let delete_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/ephemeral")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(delete_response.status(), StatusCode::OK);

    let (status, response) = get_json(&router, "/_alias").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response, serde_json::json!({}));
}

async fn index_doc(router: &Router, index: &str, id: &str, source: &str) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/{index}/_doc/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(source.to_owned()))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn search_through_alias_returns_documents_from_pointed_index() {
    let router = app_router();
    create_index(&router, "products_v1").await;
    index_doc(&router, "products_v1", "sku-1", r#"{"name":"desk"}"#).await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"products_v1","alias":"products"}}]}"#,
    )
    .await;

    let search_response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}},"_source":false}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(search_response.status(), StatusCode::OK);
    let body = response_json(search_response).await;
    assert_eq!(body["hits"]["total"]["value"], 1);
    assert_eq!(body["hits"]["hits"][0]["_index"], "products_v1");
    assert_eq!(body["hits"]["hits"][0]["_id"], "sku-1");
}

#[tokio::test]
async fn search_through_alias_fans_out_over_multiple_indices() {
    let router = app_router();
    create_index(&router, "logs_2025").await;
    create_index(&router, "logs_2026").await;
    index_doc(&router, "logs_2025", "a", r#"{"message":"old"}"#).await;
    index_doc(&router, "logs_2026", "b", r#"{"message":"recent"}"#).await;
    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_2025","alias":"logs"}},
            {"add":{"index":"logs_2026","alias":"logs"}}
        ]}"#,
    )
    .await;

    let body = response_json(
        router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/logs/_search")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"query":{"match_all":{}},"_source":false}"#))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond"),
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 2);
    let mut hit_indices: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_index"].as_str().map(str::to_owned).expect("index"))
        .collect();
    hit_indices.sort();
    assert_eq!(hit_indices, vec!["logs_2025", "logs_2026"]);
}

#[tokio::test]
async fn count_through_alias_sums_documents_across_pointed_indices() {
    let router = app_router();
    create_index(&router, "logs_2025").await;
    create_index(&router, "logs_2026").await;
    index_doc(&router, "logs_2025", "a", r#"{"level":"info"}"#).await;
    index_doc(&router, "logs_2025", "b", r#"{"level":"warn"}"#).await;
    index_doc(&router, "logs_2026", "c", r#"{"level":"info"}"#).await;
    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_2025","alias":"logs"}},
            {"add":{"index":"logs_2026","alias":"logs"}}
        ]}"#,
    )
    .await;

    let body = response_json(
        router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/logs/_count")
                    .header("content-type", "application/json")
                    .body(Body::from(r#"{"query":{"match_all":{}}}"#))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond"),
    )
    .await;
    assert_eq!(body["count"], 3);
}

#[tokio::test]
async fn get_alias_by_name_returns_404_when_unknown() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/_alias/missing_alias")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    // ES 8.6.1 `RestGetAliasesAction` writes the missing alias by hand:
    // `error` is a string, not an exception object (matchID API replay,
    // tmp/studies/es-to-rust/exec-fix-report.md, divergence B).
    assert_eq!(
        response_json(response).await,
        serde_json::json!({"error": "alias [missing_alias] missing", "status": 404})
    );
}

#[tokio::test]
async fn get_index_alias_by_name_reports_missing_alias_as_es_string() {
    let router = app_router();
    create_index(&router, "deces").await;
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/deces/_alias/deces")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({"error": "alias [deces] missing", "status": 404})
    );
}

#[tokio::test]
async fn field_caps_through_alias_aggregates_pointed_indices() {
    let router = app_router();
    create_index(&router, "products_v1").await;
    index_doc(
        &router,
        "products_v1",
        "sku-1",
        r#"{"name":"desk","price":42}"#,
    )
    .await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"products_v1","alias":"products"}}]}"#,
    )
    .await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_field_caps")
                .header("content-type", "application/json")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["indices"], serde_json::json!(["products_v1"]));
    assert!(body["fields"].get("name").is_some());
    assert!(body["fields"].get("price").is_some());
}

#[tokio::test]
async fn analyze_through_alias_validates_target_and_runs_analyzer() {
    let router = app_router();
    create_index(&router, "logs_2026").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"logs_2026","alias":"logs"}}]}"#,
    )
    .await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/logs/_analyze")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"text":"Hello World"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["tokens"][0]["token"], "hello");
    assert_eq!(body["tokens"][1]["token"], "world");
}

#[tokio::test]
async fn mapping_through_alias_returns_all_pointed_indices() {
    let router = app_router();
    let create_with_mapping = |name: &'static str, props: &'static str| {
        let router = router.clone();
        async move {
            let body = format!(r#"{{"mappings":{{"properties":{props}}}}}"#);
            let response = router
                .oneshot(
                    Request::builder()
                        .method(Method::PUT)
                        .uri(format!("/{name}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .expect("request should build"),
                )
                .await
                .expect("router should respond");
            assert!(response.status().is_success());
        }
    };
    create_with_mapping("logs_2025", r#"{"level":{"type":"keyword"}}"#).await;
    create_with_mapping("logs_2026", r#"{"message":{"type":"text"}}"#).await;
    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_2025","alias":"logs"}},
            {"add":{"index":"logs_2026","alias":"logs"}}
        ]}"#,
    )
    .await;

    let (status, body) = get_json(&router, "/logs/_mapping").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["logs_2025"]["mappings"]["properties"]["level"]["type"],
        "keyword"
    );
    assert_eq!(
        body["logs_2026"]["mappings"]["properties"]["message"]["type"],
        "text"
    );
}

#[tokio::test]
async fn put_mapping_through_single_target_alias_writes_to_pointed_index() {
    let router = app_router();
    create_index(&router, "products_v1").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"products_v1","alias":"products"}}]}"#,
    )
    .await;

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products/_mapping")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"properties":{"sku":{"type":"keyword"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);

    let (status, body) = get_json(&router, "/products_v1/_mapping").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["products_v1"]["mappings"]["properties"]["sku"]["type"],
        "keyword"
    );
}

#[tokio::test]
async fn put_mapping_through_multi_target_alias_returns_400() {
    let router = app_router();
    create_index(&router, "logs_a").await;
    create_index(&router, "logs_b").await;
    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_a","alias":"logs"}},
            {"add":{"index":"logs_b","alias":"logs"}}
        ]}"#,
    )
    .await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/logs/_mapping")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"properties":{"foo":{"type":"keyword"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "illegal_argument_exception");
    assert!(body["error"]["reason"]
        .as_str()
        .expect("reason string")
        .contains("no write index"));
}

#[tokio::test]
async fn document_index_through_single_target_alias_writes_to_pointed_index() {
    let router = app_router();
    create_index(&router, "products_v1").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"products_v1","alias":"products"}}]}"#,
    )
    .await;

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_doc/sku-1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"desk"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = response_json(response).await;
    assert_eq!(body["_index"], "products_v1");
    assert_eq!(body["_id"], "sku-1");

    let (status, search) = get_json(&router, "/products_v1/_search").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(search["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn bulk_index_through_single_target_alias_writes_to_pointed_index() {
    let router = app_router();
    create_index(&router, "products_v1").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"products_v1","alias":"products"}}]}"#,
    )
    .await;

    let body = "{\"index\":{\"_index\":\"products\",\"_id\":\"sku-1\"}}\n\
                {\"name\":\"desk\"}\n";
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["errors"], false);
    assert_eq!(body["items"][0]["index"]["_index"], "products_v1");

    let (status, search) = get_json(&router, "/products_v1/_search").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(search["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn bulk_index_through_multi_target_alias_reports_item_error() {
    let router = app_router();
    create_index(&router, "logs_a").await;
    create_index(&router, "logs_b").await;
    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_a","alias":"logs"}},
            {"add":{"index":"logs_b","alias":"logs"}}
        ]}"#,
    )
    .await;

    let body = "{\"index\":{\"_index\":\"logs\",\"_id\":\"1\"}}\n\
                {\"event\":\"hello\"}\n";
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["errors"], true);
    assert_eq!(body["items"][0]["index"]["status"], 400);
    assert_eq!(
        body["items"][0]["index"]["error"]["type"],
        "illegal_argument_exception"
    );
}

#[tokio::test]
async fn mget_through_alias_returns_documents_from_pointed_indices() {
    let router = app_router();
    create_index(&router, "logs_2025").await;
    create_index(&router, "logs_2026").await;
    index_doc(&router, "logs_2025", "old", r#"{"msg":"a"}"#).await;
    index_doc(&router, "logs_2026", "new", r#"{"msg":"b"}"#).await;
    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_2025","alias":"logs"}},
            {"add":{"index":"logs_2026","alias":"logs"}}
        ]}"#,
    )
    .await;

    let body = response_json(
        router
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/_mget")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        r#"{"docs":[{"_index":"logs","_id":"old"},{"_index":"logs","_id":"new"},{"_index":"logs","_id":"missing"}]}"#,
                    ))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond"),
    )
    .await;

    let docs = body["docs"].as_array().expect("docs array");
    assert_eq!(docs.len(), 3);
    let old = docs.iter().find(|d| d["_id"] == "old").expect("old doc");
    assert_eq!(old["found"], true);
    assert_eq!(old["_index"], "logs_2025");
    let new = docs.iter().find(|d| d["_id"] == "new").expect("new doc");
    assert_eq!(new["found"], true);
    assert_eq!(new["_index"], "logs_2026");
    let missing = docs
        .iter()
        .find(|d| d["_id"] == "missing")
        .expect("missing doc");
    assert_eq!(missing["found"], false);
}

#[tokio::test]
async fn document_index_through_multi_target_alias_returns_400() {
    let router = app_router();
    create_index(&router, "logs_a").await;
    create_index(&router, "logs_b").await;
    post_aliases(
        &router,
        r#"{"actions":[
            {"add":{"index":"logs_a","alias":"logs"}},
            {"add":{"index":"logs_b","alias":"logs"}}
        ]}"#,
    )
    .await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/logs/_doc/1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"event":"hello"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "illegal_argument_exception");
    assert!(body["error"]["reason"]
        .as_str()
        .expect("reason string")
        .contains("no write index is defined for alias"));
}

#[tokio::test]
async fn aliases_monthly_reload_swap_with_wildcard_remove() {
    // matchID prod reload: `remove {index:"*", alias}` + `add {new}` in one batch.
    let router = app_router();
    create_index(&router, "deces-old").await;
    create_index(&router, "deces-new").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"deces-old","alias":"deces"}}]}"#,
    )
    .await;

    post_aliases(
        &router,
        r#"{"actions":[
            {"remove":{"index":"*","alias":"deces"}},
            {"add":{"index":"deces-new","alias":"deces"}}
        ]}"#,
    )
    .await;

    let (status, response) = get_json(&router, "/_alias/deces").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        serde_json::json!({ "deces-new": {"aliases": {"deces": {}}} })
    );
}

#[tokio::test]
async fn aliases_remove_index_action_drops_index_and_its_aliases() {
    let router = app_router();
    create_index(&router, "deces").await;
    create_index(&router, "deces-new").await;

    // matchID prod reload when a concrete `deces` index exists.
    post_aliases(
        &router,
        r#"{"actions":[
            {"remove_index":{"index":"deces"}},
            {"add":{"index":"deces-new","alias":"deces"}}
        ]}"#,
    )
    .await;

    let (status, response) = get_json(&router, "/_alias/deces").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        serde_json::json!({ "deces-new": {"aliases": {"deces": {}}} })
    );
    let (status, _) = get_json(&router, "/deces-new/_alias").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn aliases_batch_is_all_or_nothing_on_missing_index() {
    let router = app_router();
    create_index(&router, "deces-old").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"deces-old","alias":"deces"}}]}"#,
    )
    .await;

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_aliases")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"actions":[
                        {"remove":{"index":"deces-old","alias":"deces"}},
                        {"add":{"index":"missing","alias":"deces"}}
                    ]}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    // The earlier `remove` must not have been applied.
    let (status, response) = get_json(&router, "/_alias/deces").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        response,
        serde_json::json!({ "deces-old": {"aliases": {"deces": {}}} })
    );
}

async fn get_text(router: &Router, path: &str) -> (StatusCode, String) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(path)
                // What curl sends by default.
                .header("accept", "*/*")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");
    (status, String::from_utf8(body.to_vec()).expect("utf8"))
}

#[tokio::test]
async fn cat_reads_of_the_matchid_restore_job_are_plain_text() {
    // matchID restore Job prune step:
    //   aliased="$(curl -fsS "$ES_URL/_cat/aliases/$ES_INDEX?h=index")"
    //   candidates="$(curl -fsS "$ES_URL/_cat/indices/$ES_INDEX-*?h=index")"
    // then compares the whitespace-separated words.
    let router = app_router();
    create_index(&router, "deces-old").await;
    create_index(&router, "deces-new").await;
    create_index(&router, "other").await;
    post_aliases(
        &router,
        r#"{"actions":[{"add":{"index":"deces-new","alias":"deces"}}]}"#,
    )
    .await;

    let (status, aliased) = get_text(&router, "/_cat/aliases/deces?h=index").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(aliased, "deces-new\n");

    let (status, candidates) = get_text(&router, "/_cat/indices/deces-*?h=index").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(candidates, "deces-new\ndeces-old\n");

    // Column aliases and verbose header, ES text table.
    let (_, verbose) = get_text(&router, "/_cat/aliases?h=a,i&v=true").await;
    assert_eq!(verbose, "a     i\ndeces deces-new\n");

    // JSON stays available on request.
    let (_, json) = get_text(&router, "/_cat/aliases/deces?h=index&format=json").await;
    assert_eq!(json, r#"[{"index":"deces-new"}]"#);
}
