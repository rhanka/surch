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
    assert_eq!(response.headers()[header::LOCATION], "/products/_doc/sku-1");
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
    assert_eq!(response.headers()[header::LOCATION], "/products/_doc/sku-1");
    assert_eq!(response_json(response).await, expected_response);
}

#[tokio::test]
async fn document_routes_share_versions_sequences_and_es7_response_shape() {
    let router = app_router();
    let writes = [
        (
            Method::PUT,
            "/products/_doc/a%20b%2Bc%2Fd",
            r#"{"n":{"a":1,"b":2}}"#,
            201,
            "created",
            1,
            0,
            "a b+c/d",
        ),
        (
            Method::POST,
            "/products/_doc/a%20b%2Bc%2Fd",
            r#"{"n":{"a":1,"b":2}}"#,
            200,
            "updated",
            2,
            1,
            "a b+c/d",
        ),
        (
            Method::POST,
            "/products/_update/a%20b%2Bc%2Fd",
            r#"{"doc":{"n":{"a":3}}}"#,
            200,
            "updated",
            3,
            2,
            "a b+c/d",
        ),
        (
            Method::POST,
            "/products/_update/a%20b%2Bc%2Fd",
            r#"{"doc":{"n":{"a":3}}}"#,
            200,
            "noop",
            3,
            2,
            "a b+c/d",
        ),
        (
            Method::POST,
            "/products/_update/a%20b%2Bc%2Fd",
            r#"{"doc":{"n":{"a":3}},"detect_noop":false}"#,
            200,
            "updated",
            4,
            3,
            "a b+c/d",
        ),
        (
            Method::PUT,
            "/products/_create/other",
            "{}",
            201,
            "created",
            1,
            4,
            "other",
        ),
        (
            Method::POST,
            "/products/_create/another",
            "{}",
            201,
            "created",
            1,
            5,
            "another",
        ),
        (
            Method::DELETE,
            "/products/_doc/other",
            "",
            200,
            "deleted",
            2,
            6,
            "other",
        ),
        (
            Method::DELETE,
            "/products/_doc/other",
            "",
            404,
            "not_found",
            3,
            7,
            "other",
        ),
        (
            Method::DELETE,
            "/products/_doc/never-seen",
            "",
            404,
            "not_found",
            1,
            8,
            "never-seen",
        ),
        (
            Method::POST,
            "/products/_update/other",
            r#"{"doc":{"name":"returned"},"doc_as_upsert":true}"#,
            201,
            "created",
            4,
            9,
            "other",
        ),
    ];
    for (method, path, source, status, result, version, seq_no, id) in writes {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .header("content-type", "application/json")
                    .body(Body::from(source))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{path}");
        let location = response.headers().get(header::LOCATION);
        if status == 201 {
            let encoded = match id {
                "a b+c/d" => "a%20b%2Bc%2Fd",
                id => id,
            };
            assert_eq!(
                location.unwrap(),
                format!("/products/_doc/{encoded}").as_str()
            );
        } else {
            assert!(location.is_none());
        }
        let shards = u8::from(result != "noop");
        assert_eq!(
            response_json(response).await,
            json!({
                "_index": "products", "_type": "_doc", "_id": id,
                "_version": version, "result": result, "_seq_no": seq_no, "_primary_term": 1,
                "_shards": {"total": shards, "successful": shards, "failed": 0}
            }),
            "{path}"
        );
    }

    let response = router
        .oneshot(
            Request::get("/products/_doc/a%20b%2Bc%2Fd")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let document = response_json(response).await;
    assert_eq!(document["_source"], json!({"n":{"a":3,"b":2}}));
    assert_eq!(document["_version"], 4);
    assert_eq!(document["_seq_no"], 3);
}

#[tokio::test]
async fn document_routes_report_missing_and_conflicting_writes_as_errors() {
    let router = app_router();
    let response = router
        .clone()
        .oneshot(
            Request::post("/products/_create/existing")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let calls = [
        (
            Method::PUT,
            "/products/_create/existing",
            "{}",
            409,
            json!({
                "type": "version_conflict_engine_exception", "reason": "[existing]: version conflict, document already exists (current version [1])",
                "index": "products", "index_uuid": "_na_", "shard": "0"
            }),
        ),
        (
            Method::POST,
            "/products/_update/missing",
            r#"{"doc":{}}"#,
            404,
            json!({
                "type": "document_missing_exception", "reason": "[_doc][missing]: document missing",
                "index": "products", "index_uuid": "_na_", "shard": "0"
            }),
        ),
        (
            Method::DELETE,
            "/absent/_doc/missing",
            "",
            404,
            json!({
                "type": "index_not_found_exception", "reason": "no such index [absent]",
                "index": "absent", "index_uuid": "_na_", "resource.type": "index_expression", "resource.id": "absent"
            }),
        ),
        (
            // Elasticsearch auto-creates the target of an index or create
            // write, never of an update without an upsert.
            Method::POST,
            "/absent/_update/missing",
            r#"{"doc":{"a":1}}"#,
            404,
            json!({
                "type": "index_not_found_exception", "reason": "no such index [absent]",
                "index": "absent", "index_uuid": "_na_", "resource.type": "index_expression", "resource.id": "absent"
            }),
        ),
    ];
    for (method, path, source, status, cause) in calls {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::from(source))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status);
        assert!(response.headers().get(header::LOCATION).is_none());
        let mut error = cause.clone();
        error["root_cause"] = json!([cause]);
        assert_eq!(
            response_json(response).await,
            json!({"error": error, "status": status})
        );
    }
}

#[tokio::test]
async fn document_update_with_upsert_creates_its_missing_index() {
    let router = app_router();
    let response = router
        .clone()
        .oneshot(
            Request::post("/fresh/_update/1")
                .body(Body::from(r#"{"doc":{"a":1},"upsert":{"a":2}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response.headers()[header::LOCATION], "/fresh/_doc/1");
    assert_eq!(
        response_json(response).await,
        json!({
            "_index": "fresh", "_type": "_doc", "_id": "1", "_version": 1,
            "result": "created", "_shards": {"total": 1, "successful": 1, "failed": 0},
            "_seq_no": 0, "_primary_term": 1
        }),
    );
    let response = router
        .oneshot(Request::get("/fresh/_doc/1").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response_json(response).await["_source"], json!({"a": 2}));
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
