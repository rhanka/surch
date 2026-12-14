use axum::{
    body::{to_bytes, Body},
    http::{header, Method, Request, StatusCode},
};
use serde_json::json;
use surch_api::app_router;
use tower::ServiceExt;

async fn response_json(response: axum::response::Response<Body>) -> serde_json::Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");

    serde_json::from_slice(&body).expect("response body should be json")
}

#[tokio::test]
async fn document_router_indexes_object_fixture_with_put() {
    let request_body = include_str!("../../../tests/opensearch_compat/document/index_request.json");
    let expected_response: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/opensearch_compat/document/bootstrap_response.json"
    ))
    .expect("response fixture should be valid json");

    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products/_doc/sku-1")
                .header("content-type", "application/json")
                .body(Body::from(request_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response_json(response).await, expected_response);
}

#[tokio::test]
async fn document_router_indexes_object_fixture_with_post() {
    let request_body = include_str!("../../../tests/opensearch_compat/document/index_request.json");
    let expected_response: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/opensearch_compat/document/bootstrap_response.json"
    ))
    .expect("response fixture should be valid json");

    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_doc/sku-1")
                .header("content-type", "application/json")
                .body(Body::from(request_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response_json(response).await, expected_response);
}

#[tokio::test]
async fn document_router_indexes_with_generated_id_and_returns_its_location() {
    let router = app_router();
    let response = router
        .clone()
        .oneshot(
            Request::post("/products/_doc")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"desk"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let location = response.headers()[header::LOCATION]
        .to_str()
        .unwrap()
        .to_owned();
    let response = response_json(response).await;
    let id = response["_id"].as_str().unwrap();
    assert_eq!(id.len(), 20);
    assert!(id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    assert_eq!(location, format!("/products/_doc/{id}"));
    assert_eq!(
        response,
        json!({
            "_index": "products", "_type": "_doc", "_id": id, "_version": 1,
            "result": "created", "_shards": {"total": 1, "successful": 1, "failed": 0},
            "_seq_no": 0, "_primary_term": 1
        }),
    );

    let response = router
        .oneshot(Request::get(location).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["_id"], id);
    assert_eq!(response["_source"], json!({"name": "desk"}));
}

#[tokio::test]
async fn document_router_rejects_put_without_id() {
    let response = app_router()
        .oneshot(
            Request::put("/products/_doc")
                .body(Body::from(r#"{"name":"desk"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(response.headers()[header::ALLOW], "POST");
    assert_eq!(
        response_json(response).await,
        json!({
            "error": "Incorrect HTTP method for uri [/products/_doc] and method [PUT], allowed: [POST]",
            "status": 405
        }),
    );
}

#[tokio::test]
async fn document_router_rejects_non_object_source_with_opensearch_error() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products/_doc/sku-1")
                .header("content-type", "application/json")
                .body(Body::from(r#"["not", "an", "object"]"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "type": "parsing_exception",
                "reason": "document source must be an object"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn document_router_rejects_invalid_json_with_opensearch_error() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products/_doc/sku-1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"desk""#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "type": "parsing_exception",
                "reason": "EOF while parsing an object at line 1 column 14"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn document_router_rejects_invalid_index_name() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/Products/_doc/sku-1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"desk"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "type": "parsing_exception",
                "reason": "invalid index name"
            },
            "status": 400
        })
    );
}
