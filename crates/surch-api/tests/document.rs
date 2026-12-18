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
            // Elasticsearch auto-creates the target of an index, create or
            // update write, never of a delete. `TransportUpdateAction` creates
            // a missing index before reading the document, so an update without
            // an upsert leaves the index behind and only the document is
            // missing.
            Method::POST,
            "/absent/_update/missing",
            r#"{"doc":{"a":1}}"#,
            404,
            json!({
                "type": "document_missing_exception", "reason": "[_doc][missing]: document missing",
                "index": "absent", "index_uuid": "_na_", "shard": "0"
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
    // The failing update left its auto-created index behind, with no document
    // in it: the index answers, the document does not.
    let response = router
        .clone()
        .oneshot(Request::get("/absent").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = router
        .oneshot(
            Request::get("/absent/_doc/missing")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let mut expected = json!({"_index": "absent", "_id": "missing", "found": false});
    if !response.headers().contains_key("x-elastic-product") {
        expected["_type"] = json!("_doc");
    }
    assert_eq!(response_json(response).await, expected);
}

#[tokio::test]
async fn document_routes_honour_es7_conditional_writes() {
    let router = app_router();
    let written = |index: &str, result: &str, version, seq_no, shards| {
        json!({
            "_index": index, "_type": "_doc", "_id": "1", "_version": version,
            "result": result, "_shards": {"total": shards, "successful": shards, "failed": 0},
            "_seq_no": seq_no, "_primary_term": 1
        })
    };
    let writes = [
        (
            Method::PUT,
            "/counters/_doc/1",
            r#"{"a":1}"#,
            201,
            written("counters", "created", 1, 0, 1),
        ),
        // A satisfied condition applies the write.
        (
            Method::PUT,
            "/counters/_doc/1?if_seq_no=0&if_primary_term=1",
            r#"{"a":2}"#,
            200,
            written("counters", "updated", 2, 1, 1),
        ),
        (
            Method::POST,
            "/counters/_update/1?if_seq_no=1&if_primary_term=1",
            r#"{"doc":{"b":2}}"#,
            200,
            written("counters", "updated", 3, 2, 1),
        ),
        (
            Method::DELETE,
            "/counters/_doc/1?if_seq_no=2&if_primary_term=1",
            "",
            200,
            written("counters", "deleted", 4, 3, 1),
        ),
    ];
    for (method, path, body, status, expected) in writes {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), status, "{path}");
        assert_eq!(response_json(response).await, expected, "{path}");
    }

    // Every mismatch answers the Elasticsearch 7 conflict reason built from
    // the real persisted revision, and changes nothing.
    let conflicts = [
        (
            Method::PUT,
            "/counters/_doc/1?if_seq_no=0&if_primary_term=1",
            r#"{"a":3}"#,
            "[1]: version conflict, required seqNo [0], primary term [1]. but no document was found",
        ),
        (
            Method::PUT,
            "/counters/_doc/1?if_seq_no=3&if_primary_term=2",
            r#"{"a":3}"#,
            "[1]: version conflict, required seqNo [3], primary term [2]. but no document was found",
        ),
        (
            Method::POST,
            "/counters/_update/1?if_seq_no=3&if_primary_term=1",
            r#"{"doc":{"a":3}}"#,
            "[_doc][1]: document missing",
        ),
        (
            Method::DELETE,
            "/counters/_doc/1?if_seq_no=3&if_primary_term=1",
            "",
            "[1]: version conflict, required seqNo [3], primary term [1]. but no document was found",
        ),
    ];
    for (method, path, body, reason) in conflicts {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let expected = if reason.starts_with("[_doc]") {
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
            json!({
                "type": "document_missing_exception", "reason": reason,
                "shard": "0", "index": "counters", "index_uuid": "_na_"
            })
        } else {
            assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
            json!({
                "type": "version_conflict_engine_exception", "reason": reason,
                "shard": "0", "index": "counters", "index_uuid": "_na_"
            })
        };
        let mut error = expected.clone();
        error["root_cause"] = json!([expected]);
        let status = response.status().as_u16();
        assert_eq!(
            response_json(response).await,
            json!({"error": error, "status": status}),
            "{path}"
        );
    }

    // Recreate the document and conflict against a live revision, then check
    // that the rejected writes left the stored revision untouched.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/counters/_doc/1?if_seq_no=3&if_primary_term=1")
                .body(Body::from(r#"{"a":9}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/counters/_doc/1")
                .body(Body::from(r#"{"a":9}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(response_json(response).await["_seq_no"], 4);
    for (method, path, body, reason) in [
        (
            Method::PUT,
            "/counters/_doc/1?if_seq_no=3&if_primary_term=1",
            r#"{"a":10}"#,
            "[1]: version conflict, required seqNo [3], primary term [1]. current document has seqNo [4] and primary term [1]",
        ),
        (
            Method::POST,
            "/counters/_update/1?if_seq_no=0&if_primary_term=1",
            r#"{"doc":{"a":10}}"#,
            "[1]: version conflict, required seqNo [0], primary term [1]. current document has seqNo [4] and primary term [1]",
        ),
        (
            Method::DELETE,
            "/counters/_doc/1?if_seq_no=0&if_primary_term=1",
            "",
            "[1]: version conflict, required seqNo [0], primary term [1]. current document has seqNo [4] and primary term [1]",
        ),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT, "{path}");
        assert_eq!(
            response_json(response).await["error"]["reason"],
            json!(reason),
            "{path}"
        );
    }
    let response = router
        .clone()
        .oneshot(
            Request::get("/counters/_doc/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let document = response_json(response).await;
    assert_eq!(document["_source"], json!({"a": 9}));
    // Elasticsearch keeps a delete's version for `index.gc_deletes` (60 s):
    // recreating the id inside that window continues from the tombstone.
    assert_eq!(document["_version"], 5);
    assert_eq!(document["_seq_no"], 4);

    // The request-shape rejections Elasticsearch validates before writing.
    let rejected = [
        (
            "PUT",
            "/counters/_create/2?if_seq_no=0&if_primary_term=1",
            "{}",
            "action_request_validation_exception",
            "Validation Failed: 1: create operations do not support compare and set. use index instead;",
        ),
        (
            "POST",
            "/counters/_update/1?if_seq_no=4&if_primary_term=1",
            r#"{"doc":{"a":1},"upsert":{"a":2}}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: upsert requests don't support `if_seq_no` and `if_primary_term`;",
        ),
        (
            "POST",
            "/counters/_doc/1?if_seq_no=4",
            r#"{"a":1}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: ifSeqNo is set, but primary term is [0];",
        ),
        (
            "POST",
            "/counters/_doc/1?if_primary_term=2",
            r#"{"a":1}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: ifSeqNo is unassigned, but primary term is [2];",
        ),
        (
            "POST",
            "/counters/_doc/1?if_seq_no=soon&if_primary_term=1",
            r#"{"a":1}"#,
            "illegal_argument_exception",
            "Failed to parse long parameter [if_seq_no] with value [soon]",
        ),
        (
            "POST",
            "/counters/_doc/1?if_seq_no=9223372036854775808&if_primary_term=1",
            r#"{"a":1}"#,
            "illegal_argument_exception",
            "Failed to parse long parameter [if_seq_no] with value [9223372036854775808]",
        ),
        (
            "POST",
            "/counters/_update/1?retry_on_conflict=soon",
            r#"{"doc":{"a":1}}"#,
            "illegal_argument_exception",
            "Failed to parse int parameter [retry_on_conflict] with value [soon]",
        ),
        // `if_primary_term=0` is Elasticsearch's unassigned primary term, so
        // the pair is a validation error and never a 409.
        (
            "PUT",
            "/counters/_doc/1?if_seq_no=0&if_primary_term=0",
            r#"{"a":1}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: ifSeqNo is set, but primary term is [0];",
        ),
        (
            "POST",
            "/counters/_update/1?if_seq_no=4&if_primary_term=1",
            r#"{"doc":{"a":1},"doc_as_upsert":true}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: compare and write operations can not be used with upsert;",
        ),
        (
            "POST",
            "/counters/_update/1?if_seq_no=4&if_primary_term=1&retry_on_conflict=2",
            r#"{"doc":{"a":1}}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: compare and write operations can not be retried;",
        ),
        // Surch implements no document versioning: `version` / `version_type`
        // are refused instead of silently ignored, so a client that believed
        // in an optimistic concurrency control gets a 400, not a write.
        (
            "PUT",
            "/counters/_doc/1?version=2",
            r#"{"a":1}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: internal versioning can not be used for optimistic concurrency \
             control. Please use `if_seq_no` and `if_primary_term` instead;",
        ),
        (
            "POST",
            "/counters/_update/1?version=2",
            r#"{"doc":{"a":1}}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: internal versioning can not be used for optimistic concurrency \
             control. Please use `if_seq_no` and `if_primary_term` instead;",
        ),
        (
            "DELETE",
            "/counters/_doc/1?version=1",
            "",
            "action_request_validation_exception",
            "Validation Failed: 1: internal versioning can not be used for optimistic concurrency \
             control. Please use `if_seq_no` and `if_primary_term` instead;",
        ),
        (
            "PUT",
            "/counters/_doc/1?version=2&version_type=external",
            r#"{"a":1}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: version_type [external] is not supported: surch keeps revisions \
             with `if_seq_no` and `if_primary_term` only;",
        ),
        (
            "PUT",
            "/counters/_create/2?version=2",
            r#"{"a":1}"#,
            "action_request_validation_exception",
            "Validation Failed: 1: create operations do not support explicit versions. use index \
             instead;",
        ),
    ];
    for (method, path, body, error_type, reason) in rejected {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(method)
                    .uri(path)
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{path}");
        assert_eq!(
            response_json(response).await,
            json!({
                "error": {
                    "root_cause": [{"type": error_type, "reason": reason}],
                    "type": error_type, "reason": reason
                },
                "status": 400
            }),
            "{path}"
        );
    }

    // None of the rejected requests reached the index.
    let response = router
        .clone()
        .oneshot(
            Request::get("/counters/_doc/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let document = response_json(response).await;
    assert_eq!(document["_source"], json!({"a": 9}));
    assert_eq!(document["_version"], 5);
    assert_eq!(document["_seq_no"], 4);

    // Query parameter names and values are percent-decoded before validation:
    // `if%5Fseq%5Fno` is the `if_seq_no` a client may send, and must reach
    // the compare-and-set rather than fall through to an unconditional write.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/counters/_doc/1?if%5Fseq%5Fno=4&if%5Fprimary%5Fterm=1")
                .body(Body::from(r#"{"a":10}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await,
        written("counters", "updated", 6, 5, 1)
    );
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::DELETE)
                .uri("/counters/_doc/1?if%5Fseq%5Fno=99&if%5Fprimary%5Fterm=1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let response = router
        .clone()
        .oneshot(
            Request::get("/counters/_doc/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let document = response_json(response).await;
    assert_eq!(document["_source"], json!({"a": 10}));

    // Elasticsearch 7 also reads the compare-and-set pair from an `_update`
    // body (`UpdateRequest.PARSER`), after the query string it overrides.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/counters/_update/1")
                .body(Body::from(
                    r#"{"doc":{"b":1},"if_seq_no":5,"if_primary_term":1}"#,
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await,
        written("counters", "updated", 7, 6, 1)
    );
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/counters/_update/1?if_primary_term=1")
                .body(Body::from(r#"{"doc":{"c":1},"if_seq_no":6}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response_json(response).await,
        written("counters", "updated", 8, 7, 1)
    );
    for (body, reason) in [
        (
            r#"{"doc":{"b":2},"if_seq_no":5,"if_primary_term":1}"#,
            "[1]: version conflict, required seqNo [5], primary term [1]. current document has \
             seqNo [7] and primary term [1]",
        ),
        (
            r#"{"doc":{"b":2},"if_seq_no":0}"#,
            "Validation Failed: 1: ifSeqNo is set, but primary term is [0];",
        ),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/counters/_update/1")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        let expected = if reason.starts_with("Validation Failed") {
            assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{body}");
            json!({
                "error": {
                    "root_cause": [{
                        "type": "action_request_validation_exception", "reason": reason
                    }],
                    "type": "action_request_validation_exception", "reason": reason
                },
                "status": 400
            })
        } else {
            assert_eq!(response.status(), StatusCode::CONFLICT, "{body}");
            let cause = json!({
                "type": "version_conflict_engine_exception", "reason": reason,
                "shard": "0", "index": "counters", "index_uuid": "_na_"
            });
            let mut error = cause.clone();
            error["root_cause"] = json!([cause]);
            json!({"error": error, "status": 409})
        };
        assert_eq!(response_json(response).await, expected, "{body}");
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
