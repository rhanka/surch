use std::collections::HashSet;

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::{app_router, app_router_with_state, state::AppState, AppRouterState};
use tower::ServiceExt;

async fn response_json(response: axum::response::Response<Body>) -> serde_json::Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");

    serde_json::from_slice(&body).expect("response body should be json")
}

async fn post_bulk(router: Router, path: &str, body: impl Into<Body>) -> Value {
    let (status, response) = post_bulk_with_status(router, path, body).await;
    assert_eq!(status, StatusCode::OK);
    response
}

async fn post_bulk_with_status(
    router: Router,
    path: &str,
    body: impl Into<Body>,
) -> (StatusCode, Value) {
    let response = router
        .oneshot(
            Request::post(path)
                .header("content-type", "application/x-ndjson")
                .body(body.into())
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, response_json(response).await)
}

fn assert_created_with_generated_id(item: &Value, index: &str, seq_no: u64) -> String {
    let id = item["_id"].as_str().expect("generated ID");
    assert_eq!(id.len(), 20);
    assert!(id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'));
    assert_eq!(
        *item,
        json!({
            "_index": index, "_type": "_doc", "_id": id, "_version": 1,
            "result": "created", "_shards": {"total": 1, "successful": 1, "failed": 0},
            "_seq_no": seq_no, "_primary_term": 1, "status": 201
        }),
    );
    id.to_owned()
}

#[tokio::test]
async fn bulk_router_accepts_post_bulk_http_fixture() {
    let request_body =
        include_str!("../../../tests/opensearch_compat/bulk/http_bulk_request.ndjson");
    let expected_response: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/opensearch_compat/bulk/http_bulk_response.json"
    ))
    .expect("response fixture should be valid json");

    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(request_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["errors"], expected_response["errors"]);
    assert_eq!(response["items"], expected_response["items"]);
}

#[tokio::test]
async fn bulk_router_accepts_body_above_axum_default_limit() {
    const AXUM_DEFAULT_BODY_LIMIT_BYTES: usize = 2_097_152;

    let oversized_label = "r".repeat(AXUM_DEFAULT_BODY_LIMIT_BYTES);
    let request_body = format!(
        "{{\"index\":{{\"_index\":\"ban_demo\",\"_id\":\"large-ban-bulk\"}}}}\n\
         {{\"label\":\"{oversized_label}\"}}\n"
    );
    assert!(request_body.len() > AXUM_DEFAULT_BODY_LIMIT_BYTES);

    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(request_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn bulk_router_does_not_accept_unknown_route_as_success() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/unknown")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert!(!response.status().is_success());
}

#[tokio::test]
async fn bulk_router_accepts_index_route_with_default_index() {
    let router = app_router();

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"1"}}
{"title":"first item"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["errors"], false);
    assert_eq!(response["items"][0]["index"]["_index"], "catalog");

    let search_response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(search_response.status(), StatusCode::OK);
    let search_response = response_json(search_response).await;
    assert_eq!(search_response["hits"]["hits"][0]["_id"], "1");
}

#[tokio::test]
async fn bulk_router_makes_batched_documents_searchable() {
    let router = app_router();

    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"1"}}
{"title":"alpha road"}
{"index":{"_id":"2"}}
{"title":"beta road"}
{"index":{"_id":"3"}}
{"title":"alpha square"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["errors"], false);
    assert_eq!(response["items"].as_array().expect("items array").len(), 3);

    let search_response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match":{"title":"alpha"}},"size":10}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(search_response.status(), StatusCode::OK);
    let search_response = response_json(search_response).await;
    assert_eq!(search_response["hits"]["total"]["value"], 2);
}

#[tokio::test]
async fn bulk_router_generates_ids_for_index_and_create() {
    let router = app_router();
    let response = post_bulk(
        router.clone(),
        "/_bulk",
        r#"{"index":{"_index":"products"}}
{"title":"chair"}
{"create":{"_index":"products","_id":null}}
{"title":"table"}
"#,
    )
    .await;
    assert_eq!(response["errors"], false);

    let mut ids = HashSet::new();
    for (position, (action, title)) in [("index", "chair"), ("create", "table")]
        .into_iter()
        .enumerate()
    {
        let id = assert_created_with_generated_id(
            &response["items"][position][action],
            "products",
            position as u64,
        );
        let response = router
            .clone()
            .oneshot(
                Request::get(format!("/products/_doc/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let response = response_json(response).await;
        assert_eq!(response["_id"], id);
        assert_eq!(response["_source"], json!({"title": title}));
        assert!(ids.insert(id));
    }

    let response = router
        .oneshot(
            Request::post("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}}}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    let hits: HashSet<_> = response["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|hit| hit["_id"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(hits, ids);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn bulk_router_generates_unique_ids_within_and_across_concurrent_bulks() {
    const REPEATS: usize = 128;
    let router = app_router();
    let index = tokio::spawn(post_bulk(
        router.clone(),
        "/products/_bulk",
        "{\"index\":{}}\n{\"title\":\"chair\"}\n".repeat(REPEATS),
    ));
    let create = tokio::spawn(post_bulk(
        router,
        "/products/_bulk",
        "{\"create\":{}}\n{\"title\":\"table\"}\n".repeat(REPEATS),
    ));

    let mut ids = HashSet::new();
    let mut sequences = HashSet::new();
    for (action, response) in [
        ("index", index.await.unwrap()),
        ("create", create.await.unwrap()),
    ] {
        assert_eq!(response["errors"], false);
        let items = response["items"].as_array().unwrap();
        assert_eq!(items.len(), REPEATS);
        for item in items {
            let seq_no = item[action]["_seq_no"].as_u64().unwrap();
            assert!(ids.insert(assert_created_with_generated_id(
                &item[action],
                "products",
                seq_no
            )));
            assert!(sequences.insert(seq_no));
        }
    }
    assert_eq!(sequences, (0..(2 * REPEATS) as u64).collect());
}

#[tokio::test]
async fn bulk_router_reports_duplicate_create_as_conflict() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"create":{"_id":"sku-1"}}
{"name":"first"}
{"create":{"_id":"sku-1"}}
{"name":"second"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["errors"], true);
    assert_eq!(
        response["items"][1],
        json!({"create": {
            "_index": "catalog", "_type": "_doc", "_id": "sku-1", "status": 409,
            "error": {
                "type": "version_conflict_engine_exception",
                "reason": "[sku-1]: version conflict, document already exists (current version [1])"
            }
        }})
    );
}

#[tokio::test]
async fn bulk_router_reports_real_revisions_and_results_in_request_order() {
    let router = app_router();
    let response = post_bulk(
        router.clone(),
        "/products/_bulk",
        r#"{"index":{"_id":"1"}}
{"name":"desk","count":0}
{"create":{"_id":"1"}}
{}
{"index":{"_id":"1"}}
{"name":"desk","count":1}
{"update":{"_id":"1"}}
{"doc":{"count":2}}
{"update":{"_id":"1"}}
{"doc":{"count":2}}
{"update":{"_id":"2"}}
{"doc":{"count":2}}
{"delete":{"_id":"1"}}
{"delete":{"_id":"1"}}
{"update":{"_id":"1"}}
{"doc":{"count":3},"upsert":{"count":4}}
{"delete":{"_index":"other","_id":"1"}}
{"create":{"_index":"other","_id":"1"}}
{}
{"delete":{"_index":"absent","_id":"1"}}
"#,
    )
    .await;
    let write = |action: &str, index, status, result, version, seq_no, shards| {
        json!({
            action: {
                "_index": index, "_type": "_doc", "_id": "1", "_version": version,
                "result": result, "_shards": {"total": shards, "successful": shards, "failed": 0},
                "_seq_no": seq_no, "_primary_term": 1, "status": status
            }
        })
    };
    // Elasticsearch serialises `_type: "_doc"` on error items too.
    let failed = |action: &str, index, id, status, error: serde_json::Value| {
        json!({
            action: {
                "_index": index, "_type": "_doc", "_id": id, "status": status, "error": error
            }
        })
    };
    assert_eq!(response["errors"], true);
    assert_eq!(
        response["items"],
        json!([
            write("index", "products", 201, "created", 1, 0, 1),
            failed(
                "create",
                "products",
                "1",
                409,
                json!({
                    "type": "version_conflict_engine_exception",
                    "reason": "[1]: version conflict, document already exists (current version [1])"
                })
            ),
            write("index", "products", 200, "updated", 2, 1, 1),
            write("update", "products", 200, "updated", 3, 2, 1),
            write("update", "products", 200, "noop", 3, 2, 0),
            failed(
                "update",
                "products",
                "2",
                404,
                json!({
                    "type": "document_missing_exception",
                    "reason": "[_doc][2]: document missing"
                })
            ),
            write("delete", "products", 200, "deleted", 4, 3, 1),
            write("delete", "products", 404, "not_found", 5, 4, 1),
            write("update", "products", 201, "created", 6, 5, 1),
            write("delete", "other", 404, "not_found", 1, 0, 1),
            write("create", "other", 201, "created", 2, 1, 1),
            failed(
                "delete",
                "absent",
                "1",
                404,
                json!({
                    "type": "index_not_found_exception",
                    "reason": "no such index [absent]"
                })
            )
        ])
    );
    let document = router
        .oneshot(
            Request::get("/products/_doc/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response_json(document).await["_source"], json!({"count":4}));
}

/// Elasticsearch 7 `if_seq_no` / `if_primary_term` bulk item metadata: the
/// condition is compared with the persisted revision, a satisfied one applies
/// the item, a mismatch fails it with the conflict reason, and the shapes
/// Elasticsearch rejects before writing answer validation items.
#[tokio::test]
async fn bulk_router_honours_es7_conditional_item_metadata() {
    let router = app_router();
    let response = post_bulk(
        router.clone(),
        "/_bulk",
        r#"{"index":{"_index":"cond","_id":"1"}}
{"a":1}
{"index":{"_index":"cond","_id":"1","if_seq_no":0,"if_primary_term":1}}
{"a":2}
{"update":{"_index":"cond","_id":"1","if_seq_no":1,"if_primary_term":1}}
{"doc":{"b":1}}
{"delete":{"_index":"cond","_id":"1","if_seq_no":1,"if_primary_term":1}}
{"delete":{"_index":"cond","_id":"1","if_seq_no":2,"if_primary_term":1}}
{"index":{"_index":"cond","_id":"2","if_seq_no":4,"if_primary_term":1}}
{"x":1}
"#,
    )
    .await;
    let write = |action: &str, id: &str, status, result, version, seq_no| {
        json!({action: {
            "_index": "cond", "_type": "_doc", "_id": id, "_version": version,
            "result": result, "_shards": {"total": 1, "successful": 1, "failed": 0},
            "_seq_no": seq_no, "_primary_term": 1, "status": status
        }})
    };
    let failed = |action: &str, id: &str, status, error: serde_json::Value| {
        json!({action: {
            "_index": "cond", "_type": "_doc", "_id": id, "status": status, "error": error
        }})
    };
    assert_eq!(response["errors"], true);
    assert_eq!(
        response["items"],
        json!([
            write("index", "1", 201, "created", 1, 0),
            write("index", "1", 200, "updated", 2, 1),
            write("update", "1", 200, "updated", 3, 2),
            failed(
                "delete",
                "1",
                409,
                json!({
                    "type": "version_conflict_engine_exception",
                    "reason": "[1]: version conflict, required seqNo [1], primary term [1]. \
                               current document has seqNo [2] and primary term [1]"
                })
            ),
            write("delete", "1", 200, "deleted", 4, 3),
            failed(
                "index",
                "2",
                409,
                json!({
                    "type": "version_conflict_engine_exception",
                    "reason": "[2]: version conflict, required seqNo [4], primary term [1]. \
                               but no document was found"
                })
            )
        ])
    );

    // The re-created document carries the next sequence (4, version 5).
    let response = post_bulk(
        router.clone(),
        "/_bulk",
        r#"{"index":{"_index":"cond","_id":"1"}}
{"a":5}
"#,
    )
    .await;
    assert_eq!(
        response["items"],
        json!([write("index", "1", 201, "created", 5, 4)])
    );

    // An `_update` body carries the compare-and-set pair too
    // (`UpdateRequest.PARSER`), and the body is read after the action line:
    // it overrides the stale action-line pair field by field.
    let response = post_bulk(
        router.clone(),
        "/_bulk",
        r#"{"update":{"_index":"cond","_id":"1","if_seq_no":0,"if_primary_term":1}}
{"doc":{"b":1},"if_seq_no":4}
"#,
    )
    .await;
    assert_eq!(response["errors"], false);
    assert_eq!(
        response["items"],
        json!([write("update", "1", 200, "updated", 6, 5)])
    );

    let response = post_bulk(
        router,
        "/_bulk",
        r#"{"update":{"_index":"cond","_id":"1","if_seq_no":5,"if_primary_term":1}}
{"doc":{"c":1},"if_seq_no":3}
"#,
    )
    .await;
    assert_eq!(response["errors"], true);
    assert_eq!(
        response["items"],
        json!([failed(
            "update",
            "1",
            409,
            json!({
                "type": "version_conflict_engine_exception",
                "reason": "[1]: version conflict, required seqNo [3], primary term [1]. \
                           current document has seqNo [5] and primary term [1]"
            })
        )])
    );
}

/// Elasticsearch 7 `BulkRequest.validate` rejects the whole body when one
/// item is a malformed request shape, and `ValidationException#getMessage`
/// numbers every reason in item order. Nothing is written: `errors:true`
/// partial responses are reserved for the failures the shard reports.
#[tokio::test]
async fn bulk_router_rejects_the_whole_body_when_one_item_is_an_invalid_request() {
    let router = app_router();
    let seeded = post_bulk(
        router.clone(),
        "/_bulk",
        r#"{"index":{"_index":"valid","_id":"kept"}}
{"a":1}
"#,
    )
    .await;
    assert_eq!(seeded["errors"], false);

    let (status, response) = post_bulk_with_status(
        router.clone(),
        "/_bulk",
        r#"{"index":{"_index":"valid","_id":"kept"}}
{"a":2}
{"create":{"_index":"valid","_id":"3","if_seq_no":0,"if_primary_term":1}}
{}
{"index":{"_index":"valid","_id":"4","if_seq_no":0}}
{"a":1}
{"update":{"_index":"valid","_id":"kept","if_seq_no":0,"if_primary_term":1}}
{"doc":{"a":3},"upsert":{"a":4}}
{"update":{"_index":"valid","_id":"kept","if_seq_no":0,"if_primary_term":1}}
{"doc":{"a":3},"doc_as_upsert":true}
{"delete":{"_index":"valid","_id":"4","if_seq_no":0,"if_primary_term":0}}
{"update":{"_index":"valid","_id":"kept","if_seq_no":0,"if_primary_term":1,"retry_on_conflict":3}}
{"doc":{"a":3}}
"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let reason = "Validation Failed: \
                  1: create operations do not support compare and set. use index instead;\
                  2: ifSeqNo is set, but primary term is [0];\
                  3: upsert requests don't support `if_seq_no` and `if_primary_term`;\
                  4: compare and write operations can not be used with upsert;\
                  5: ifSeqNo is set, but primary term is [0];\
                  6: compare and write operations can not be retried;";
    assert_eq!(
        response,
        json!({
            "error": {
                "root_cause": [{
                    "type": "action_request_validation_exception",
                    "reason": reason
                }],
                "type": "action_request_validation_exception",
                "reason": reason
            },
            "status": 400
        })
    );

    // The valid `index` item that preceded the invalid ones was not applied,
    // and no new document exists.
    let kept = router
        .clone()
        .oneshot(
            Request::get("/valid/_doc/kept")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let kept = response_json(kept).await;
    assert_eq!(kept["_source"], json!({"a": 1}));
    assert_eq!(kept["_seq_no"], 0);
    for id in ["3", "4"] {
        let missing = router
            .clone()
            .oneshot(
                Request::get(format!("/valid/_doc/{id}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(missing.status(), StatusCode::NOT_FOUND, "{id}");
    }
}

/// `version` / `version_type` reach the same request validation: Surch does
/// not implement document versioning, so instead of writing unconditionally
/// it answers the 400 Elasticsearch gives for internal versioning.
#[tokio::test]
async fn bulk_router_rejects_version_metadata_of_any_item() {
    let router = app_router();
    for (action, reason) in [
        (
            r#"{"index":{"_index":"versions","_id":"1","version":2}}
{"a":1}
"#,
            "Validation Failed: 1: internal versioning can not be used for optimistic concurrency \
             control. Please use `if_seq_no` and `if_primary_term` instead;",
        ),
        (
            r#"{"delete":{"_index":"versions","_id":"1","version":2}}
"#,
            "Validation Failed: 1: internal versioning can not be used for optimistic concurrency \
             control. Please use `if_seq_no` and `if_primary_term` instead;",
        ),
        (
            r#"{"create":{"_index":"versions","_id":"1","version_type":"external","version":2}}
{"a":1}
"#,
            "Validation Failed: 1: create operations only support internal versioning. use index \
             instead;",
        ),
    ] {
        let (status, response) = post_bulk_with_status(router.clone(), "/_bulk", action).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{action}");
        assert_eq!(
            response["error"],
            json!({
                "root_cause": [{"type": "action_request_validation_exception", "reason": reason}],
                "type": "action_request_validation_exception",
                "reason": reason
            }),
            "{action}"
        );
    }

    // Nothing was written by any of the rejected bodies.
    let response = router
        .oneshot(
            Request::get("/versions/_doc/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
}

/// A `_bulk` body whose items all lack the id their action needs is a
/// request validation failure too, not a partial response
/// (`BulkRequest.validate` numbers every item's `id is missing`).
#[tokio::test]
async fn bulk_router_rejects_items_without_the_id_their_action_needs() {
    let router = app_router();
    let (status, response) = post_bulk_with_status(
        router,
        "/products/_bulk",
        r#"{"update":{}}
{"doc":{"title":"ignored"}}
{"index":{}}
{"title":"generated"}
{"delete":{}}
{"create":{"_id":"explicit"}}
{"title":"explicit"}
"#,
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let reason = "Validation Failed: 1: id is missing;2: id is missing;";
    assert_eq!(
        response,
        json!({
            "error": {
                "root_cause": [{
                    "type": "action_request_validation_exception",
                    "reason": reason
                }],
                "type": "action_request_validation_exception",
                "reason": reason
            },
            "status": 400
        })
    );
}

/// Elasticsearch 7 auto-creates the target of an `index`/`create`/`update`
/// item, never of a `delete` item (`TransportBulkAction` collects every
/// non-delete index before it dispatches the items). An update item without
/// an `upsert` therefore creates its index and then fails with the
/// `document_missing_exception` error item; a delete item against a missing
/// index answers `index_not_found_exception` without applying.
#[tokio::test]
async fn bulk_router_creates_the_index_of_every_item_elasticsearch_would() {
    let router = app_router();
    let response = post_bulk(
        router.clone(),
        "/_bulk",
        r#"{"update":{"_index":"upserted","_id":"1"}}
{"doc":{"a":1},"upsert":{"a":2}}
{"update":{"_index":"upserted","_id":"1"}}
{"doc":{"a":3}}
{"update":{"_index":"plain","_id":"1"}}
{"doc":{"a":1}}
{"delete":{"_index":"gone","_id":"1"}}
"#,
    )
    .await;
    let write = |result, version, seq_no, status| {
        json!({"update": {
            "_index": "upserted", "_type": "_doc", "_id": "1", "_version": version,
            "result": result, "_shards": {"total": 1, "successful": 1, "failed": 0},
            "_seq_no": seq_no, "_primary_term": 1, "status": status
        }})
    };
    assert_eq!(response["errors"], true);
    assert_eq!(
        response["items"],
        json!([
            write("created", 1, 0, 201),
            write("updated", 2, 1, 200),
            {"update": {"_index": "plain", "_type": "_doc", "_id": "1", "status": 404,
                "error": {"type": "document_missing_exception", "reason": "[_doc][1]: document missing"}}},
            {"delete": {"_index": "gone", "_type": "_doc", "_id": "1", "status": 404,
                "error": {"type": "index_not_found_exception", "reason": "no such index [gone]"}}}
        ])
    );
    let document = router
        .clone()
        .oneshot(
            Request::get("/upserted/_doc/1")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response_json(document).await["_source"], json!({"a":3}));
    // The failing update created `plain` and left it empty.
    let plain = router
        .clone()
        .oneshot(Request::get("/plain").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(plain.status(), StatusCode::OK);
    let missing = router
        .clone()
        .oneshot(Request::get("/plain/_doc/1").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    // The delete item never creates its index.
    let gone = router
        .oneshot(Request::get("/gone").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
}

/// Guards Track A `wp-a-perf-followups.md` Lot 1: sequential `_bulk`
/// POSTs against the same index must accumulate without re-indexing
/// the cumulative document store at each chunk. The shape mirrors
/// `scripts/bench/trec-covid-ndcg.sh` which splits the BEIR corpus
/// into ~21 chunks and POSTs them one by one before a single
/// `_refresh`. All previously-ingested docs must remain searchable
/// after each subsequent chunk lands.
#[tokio::test]
async fn bulk_router_accumulates_across_multiple_chunks() {
    let router = app_router();

    const CHUNKS: usize = 3;
    const PER_CHUNK: usize = 80;

    for chunk in 0..CHUNKS {
        let mut ndjson = String::new();
        for i in 0..PER_CHUNK {
            let doc_id = chunk * PER_CHUNK + i;
            // `uniquetermNNN` is a single token per doc and per chunk so a
            // targeted search can isolate exactly one doc later.
            ndjson.push_str(&format!(
                "{{\"index\":{{\"_id\":\"{doc_id}\"}}}}\n{{\"title\":\"uniqueterm{doc_id}\"}}\n"
            ));
        }

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/catalog/_bulk")
                    .header("content-type", "application/x-ndjson")
                    .body(Body::from(ndjson))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");

        assert_eq!(response.status(), StatusCode::OK);
        let body = response_json(response).await;
        assert_eq!(body["errors"], false, "chunk {chunk} surfaced errors");
        assert_eq!(
            body["items"].as_array().expect("items array").len(),
            PER_CHUNK,
            "chunk {chunk} item count"
        );

        let search_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/catalog/_search")
                    .header("content-type", "application/json")
                    .body(Body::from(format!(
                        r#"{{"query":{{"match_all":{{}}}},"size":{}}}"#,
                        (chunk + 1) * PER_CHUNK
                    )))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");

        assert_eq!(search_response.status(), StatusCode::OK);
        let search_body = response_json(search_response).await;
        let expected_total = ((chunk + 1) * PER_CHUNK) as u64;
        assert_eq!(
            search_body["hits"]["total"]["value"].as_u64(),
            Some(expected_total),
            "search after chunk {chunk} should see {expected_total} docs"
        );
    }

    // After all chunks, an `_mget` for a doc that landed in the FIRST
    // chunk must still return its source — guards that the incremental
    // append path keeps earlier doc state addressable after later
    // chunks landed.
    let by_id = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_mget")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"docs":[{"_index":"catalog","_id":"5"}]}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(by_id.status(), StatusCode::OK);
    let by_id_body = response_json(by_id).await;
    assert_eq!(by_id_body["docs"][0]["_id"], "5");
    assert_eq!(by_id_body["docs"][0]["found"], true);
    assert_eq!(by_id_body["docs"][0]["_source"]["title"], "uniqueterm5");
}

/// Guards Track A `wp-a-perf-followups.md` Lot 1.5: when a caller
/// issues `_bulk` -> `_refresh` -> `_bulk` -> `_search`, the search
/// must see BOTH the pre-refresh and post-refresh docs. The refresh
/// drops the in-memory `PostingsBuilder` snapshot (recovers ~1 GiB
/// on long-text corpora), so the second bulk falls back to a
/// one-shot full rebuild that re-includes the earlier docs.
#[tokio::test]
async fn bulk_router_bulk_refresh_bulk_search_preserves_old_docs() {
    let router = app_router();

    // First batch: 3 docs.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"a1"}}
{"title":"alphaone"}
{"index":{"_id":"a2"}}
{"title":"alphatwo"}
{"index":{"_id":"a3"}}
{"title":"alphathree"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);

    // Refresh: drops the PostingsBuilder snapshot.
    let refresh = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_refresh")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(refresh.status(), StatusCode::OK);

    // Second batch: 2 fresh docs after refresh.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"b1"}}
{"title":"betaone"}
{"index":{"_id":"b2"}}
{"title":"betatwo"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);

    // match_all sees both batches (cumulative).
    let search = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}},"size":20}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(search.status(), StatusCode::OK);
    let body = response_json(search).await;
    assert_eq!(
        body["hits"]["total"]["value"].as_u64(),
        Some(5),
        "cumulative match_all must see pre-refresh + post-refresh docs"
    );

    // Targeted search for a pre-refresh term: postings must still be
    // present after the post-refresh rebuild.
    let pre_refresh = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match":{"title":"alphatwo"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    let pre_body = response_json(pre_refresh).await;
    assert_eq!(
        pre_body["hits"]["total"]["value"].as_u64(),
        Some(1),
        "pre-refresh unique term must survive the second bulk"
    );
    assert_eq!(pre_body["hits"]["hits"][0]["_id"], "a2");

    // Targeted search for a post-refresh term too.
    let post_refresh = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match":{"title":"betaone"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    let post_body = response_json(post_refresh).await;
    assert_eq!(
        post_body["hits"]["total"]["value"].as_u64(),
        Some(1),
        "post-refresh unique term must be searchable"
    );
    assert_eq!(post_body["hits"]["hits"][0]["_id"], "b1");
}

#[tokio::test]
async fn bulk_router_rejects_non_object_source_with_parse_error() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_index":"products","_id":"sku-1"}}
42
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
}

/// S0 fix (design-segments-pic-borne): a malformed source line for one doc
/// in the middle of a batch must only fail that one item — the rest of
/// the batch is applied normally, matching OpenSearch's per-item `_bulk`
/// semantics instead of discarding the whole request (the measured
/// production bug: 10 000 docs lost for one bad JSON line).
#[tokio::test]
async fn bulk_router_recovers_from_invalid_source_json_mid_batch() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"1"}}
{"title":"doc one"}
{"index":{"_id":"2"}}
{"title":"doc two"
{"index":{"_id":"3"}}
{"title":"doc three"}
{"index":{"_id":"4"}}
{"title":"doc four"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["errors"], true);

    let items = body["items"].as_array().expect("items array");
    assert_eq!(
        items.len(),
        4,
        "the malformed doc still reserves its position"
    );
    assert_eq!(items[0]["index"]["status"], 201);
    assert_eq!(items[1]["index"]["status"], 400);
    assert_eq!(items[1]["index"]["error"]["type"], "parse_exception");
    assert_eq!(items[2]["index"]["status"], 201);
    assert_eq!(items[3]["index"]["status"], 201);
}

/// S0 fix: same guarantee as above, but the malformed line is the action
/// line itself. Since the action JSON is unrecoverable, the parser cannot
/// know whether a source line was expected, so it resyncs by resuming at
/// the very next line — which here is a fresh, valid action line rather
/// than an orphaned source line.
#[tokio::test]
async fn bulk_router_recovers_from_invalid_action_line_mid_batch() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"1"}}
{"title":"doc one"}
{"index":{"_id":"2""}
{"index":{"_id":"3"}}
{"title":"doc three"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["errors"], true);

    let items = body["items"].as_array().expect("items array");
    assert_eq!(
        items.len(),
        3,
        "the malformed action line still reserves its position"
    );
    assert_eq!(items[0]["index"]["status"], 201);
    assert_eq!(items[1]["index"]["status"], 400);
    assert_eq!(items[1]["index"]["error"]["type"], "parse_exception");
    assert_eq!(items[2]["index"]["status"], 201);
}

/// S0 fix: a body where nothing at all could be parsed (no NDJSON action
/// line recognizable) is the sole remaining case that still fails the
/// whole request with a top-level 400 — there is nothing partial to
/// apply, so this preserves the prior tout-ou-rien behavior exactly.
#[tokio::test]
async fn bulk_router_rejects_wholly_invalid_body_as_global_bad_request() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from("not ndjson at all\nneither is this\n"))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["status"], 400);
    assert_eq!(body["error"]["type"], "parse_exception");
}

/// S0 fix edge case: the invalid doc sits in the LAST position, past the
/// last valid pair, with no trailing source line at all (end of input).
/// Resync must not panic or infinite-loop on the exhausted line iterator,
/// and the earlier valid docs must still be applied.
#[tokio::test]
async fn bulk_router_recovers_from_invalid_doc_at_last_position() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"1"}}
{"title":"doc one"}
{"index":{"_id":"2"}}
{"title":"doc two"}
{"index":{"_id":"3"}}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["errors"], true);

    let items = body["items"].as_array().expect("items array");
    assert_eq!(
        items.len(),
        3,
        "the trailing action without a source line still reserves its position"
    );
    assert_eq!(items[0]["index"]["status"], 201);
    assert_eq!(items[1]["index"]["status"], 201);
    assert_eq!(items[2]["index"]["status"], 400);
    assert_eq!(items[2]["index"]["error"]["type"], "parse_exception");
    assert_eq!(
        items[2]["index"]["error"]["reason"],
        "missing source line after `index` action at line 5"
    );
}

/// Guards Track A `wp-a-perf-followups.md` Lot 1.6: N sequential
/// `_bulk` POSTs followed by a single `_refresh` must trigger ONE
/// FST rebuild — not N. The previous behaviour rebuilt the term
/// dictionary on every `_bulk` chunk via
/// `DocumentIndex::add_documents_with_mapping`, which made the bulk
/// path quadratic on cumulative terms and accounted for most of the
/// Surch / OpenSearch gap on TREC-COVID. Lot 1.6 defers the rebuild
/// to the next read-after-write boundary (search or refresh), so
/// the `terms_build_count` instrumentation can prove the new
/// schedule.
#[tokio::test]
async fn bulk_router_lot1_6_defers_terms_build_across_chunks() {
    let shared = AppRouterState::default();
    let app: AppState = shared.app.clone();
    let router = app_router_with_state(shared);

    const CHUNKS: usize = 5;
    const PER_CHUNK: usize = 50;

    // Baseline: untouched index has zero rebuilds. We assert the
    // counter from `AppState::index_terms_build_count`, which is a
    // per-`InMemoryIndex` counter (no cross-test pollution).
    assert_eq!(app.index_terms_build_count("catalog"), 0);

    for chunk in 0..CHUNKS {
        let mut ndjson = String::new();
        for i in 0..PER_CHUNK {
            let doc_id = chunk * PER_CHUNK + i;
            ndjson.push_str(&format!(
                "{{\"index\":{{\"_id\":\"{doc_id}\"}}}}\n{{\"title\":\"uniqueterm{doc_id}\"}}\n"
            ));
        }

        let response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::POST)
                    .uri("/catalog/_bulk")
                    .header("content-type", "application/x-ndjson")
                    .body(Body::from(ndjson))
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");
        assert_eq!(response.status(), StatusCode::OK);
    }

    // After CHUNKS bulks WITHOUT any intervening search or refresh,
    // the FST has not been rebuilt — the writes are still parked in
    // the `PostingsBuilder` snapshot.
    assert_eq!(
        app.index_terms_build_count("catalog"),
        0,
        "deferred build invariant: {CHUNKS} `_bulk` chunks should not rebuild the FST \
         before the first read-after-write boundary",
    );

    // A `_refresh` materializes the FST exactly once (via
    // `IndexData::finalize_terms_for_refresh`) before freeing the
    // `PostingsBuilder` snapshot.
    let refresh = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_refresh")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(refresh.status(), StatusCode::OK);

    assert_eq!(
        app.index_terms_build_count("catalog"),
        1,
        "`_refresh` after {CHUNKS} bulks should rebuild the FST exactly once",
    );

    // A subsequent `_search` does not re-rebuild — `terms_dirty` is
    // already clear, so `ensure_terms_ready` is a no-op.
    let search = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(format!(
                    r#"{{"query":{{"match_all":{{}}}},"size":{}}}"#,
                    CHUNKS * PER_CHUNK
                )))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(search.status(), StatusCode::OK);
    let search_body = response_json(search).await;
    assert_eq!(
        search_body["hits"]["total"]["value"].as_u64(),
        Some((CHUNKS * PER_CHUNK) as u64),
        "every bulked doc must surface in the post-refresh search"
    );
    assert_eq!(
        app.index_terms_build_count("catalog"),
        1,
        "a clean search after refresh must not retrigger the FST rebuild",
    );
}

/// Guards Track A `wp-a-perf-followups.md` Lot 1.6: when a search
/// arrives between two `_bulk` POSTs (no `_refresh`), the search
/// MUST materialize the deferred FST so the new docs are visible.
/// The second bulk also defers, so a follow-up search materializes
/// again — but never more than once per quiet→write→read cycle.
#[tokio::test]
async fn bulk_router_lot1_6_search_between_bulks_materializes_once_per_cycle() {
    let shared = AppRouterState::default();
    let app: AppState = shared.app.clone();
    let router = app_router_with_state(shared);

    // First bulk → defer.
    let _ = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"1"}}
{"title":"alpha"}
{"index":{"_id":"2"}}
{"title":"beta"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(app.index_terms_build_count("catalog"), 0);

    // Search → materialize (count = 1).
    let _ = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match":{"title":"alpha"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(app.index_terms_build_count("catalog"), 1);

    // Quiet second search → no extra materialize.
    let _ = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match":{"title":"alpha"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(app.index_terms_build_count("catalog"), 1);

    // Second bulk → defer again.
    let _ = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_bulk")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    r#"{"index":{"_id":"3"}}
{"title":"gamma"}
"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(app.index_terms_build_count("catalog"), 1);

    // Search after second bulk → materialize again (count = 2).
    let search = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalog/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match":{"title":"gamma"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    let body = response_json(search).await;
    assert_eq!(
        body["hits"]["total"]["value"].as_u64(),
        Some(1),
        "post-bulk search must see the freshly-bulked `gamma` doc",
    );
    assert_eq!(
        app.index_terms_build_count("catalog"),
        2,
        "second write→read cycle must trigger exactly one extra FST rebuild",
    );
}

#[tokio::test]
async fn bulk_lot1_mixed_batch_and_dynamic_field_parity() {
    let app = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });

    // Seed initial docs so the mixed batch exercises update, delete, and _update.
    let seed = post_bulk(
        router.clone(),
        "/_bulk?refresh=true",
        concat!(
            "{\"index\":{\"_index\":\"lot1\",\"_id\":\"upd\"}}\n",
            "{\"title\":\"oldalpha\",\"tag\":\"v1\"}\n",
            "{\"index\":{\"_index\":\"lot1\",\"_id\":\"del\"}}\n",
            "{\"title\":\"goneterm\"}\n",
            "{\"index\":{\"_index\":\"lot1\",\"_id\":\"pat\"}}\n",
            "{\"title\":\"patchme\",\"note\":\"keep\"}\n",
        ),
    )
    .await;
    assert_eq!(seed["errors"], false);

    // Mixed batch: fresh insert + overwrite + delete + _update + dynamic new fields mid-batch.
    let mixed = post_bulk(
        router.clone(),
        "/_bulk?refresh=true",
        concat!(
            "{\"index\":{\"_index\":\"lot1\",\"_id\":\"fresh1\"}}\n",
            "{\"title\":\"freshone\",\"dyn_num\":10,\"dyn_tag\":\"one\"}\n",
            "{\"index\":{\"_index\":\"lot1\",\"_id\":\"fresh2\"}}\n",
            "{\"title\":\"freshtwo\",\"dyn_num\":20,\"dyn_tag\":\"two\",\"extra_obj\":{\"nested\":\"ok\"}}\n",
            "{\"index\":{\"_index\":\"lot1\",\"_id\":\"upd\"}}\n",
            "{\"title\":\"newalpha\",\"tag\":\"v2\"}\n",
            "{\"delete\":{\"_index\":\"lot1\",\"_id\":\"del\"}}\n",
            "{\"update\":{\"_index\":\"lot1\",\"_id\":\"pat\"}}\n",
            "{\"doc\":{\"title\":\"patched\",\"extra\":\"added\"}}\n",
        ),
    )
    .await;
    assert_eq!(mixed["errors"], false);
    assert_eq!(mixed["items"][0]["index"]["result"], "created");
    assert_eq!(mixed["items"][1]["index"]["result"], "created");
    assert_eq!(mixed["items"][2]["index"]["result"], "updated");
    assert_eq!(mixed["items"][3]["delete"]["result"], "deleted");
    assert_eq!(mixed["items"][4]["update"]["result"], "updated");

    // Fresh-only batch with a dynamic field introduced mid-batch (exercises append_prepared_to_index).
    let fresh_dyn = post_bulk(
        router.clone(),
        "/lot1/_bulk?refresh=true",
        concat!(
            "{\"index\":{\"_id\":\"dyn1\"}}\n",
            "{\"title\":\"dynalpha\"}\n",
            "{\"index\":{\"_id\":\"dyn2\"}}\n",
            "{\"title\":\"dynbeta\",\"late_code\":42,\"late_label\":\"lbl\"}\n",
            "{\"index\":{\"_id\":\"dyn3\"}}\n",
            "{\"title\":\"dyngamma\",\"late_code\":99,\"late_label\":\"lbl\"}\n",
        ),
    )
    .await;
    assert_eq!(fresh_dyn["errors"], false);

    // Count must reflect: fresh1, fresh2, upd, pat, dyn1, dyn2, dyn3 (7 docs; del removed).
    let count_resp = router
        .clone()
        .oneshot(
            Request::get("/lot1/_count")
                .body(Body::empty())
                .expect("count request"),
        )
        .await
        .expect("count response");
    assert_eq!(count_resp.status(), StatusCode::OK);
    assert_eq!(response_json(count_resp).await["count"], 7);

    // Term hits verify exact indexing and removal of superseded terms.
    for (term, expected_hits) in [
        ("freshone", 1),
        ("freshtwo", 1),
        ("newalpha", 1),
        ("oldalpha", 0),
        ("goneterm", 0),
        ("patched", 1),
        ("patchme", 0),
        ("dynbeta", 1),
        ("dyngamma", 1),
    ] {
        let search_resp = router
            .clone()
            .oneshot(
                Request::post("/lot1/_search")
                    .header("content-type", "application/json")
                    .body(Body::from(
                        json!({"query": {"match": {"title": term}}}).to_string(),
                    ))
                    .expect("search request"),
            )
            .await
            .expect("search response");
        let body = response_json(search_resp).await;
        assert_eq!(
            body["hits"]["total"]["value"].as_u64(),
            Some(expected_hits),
            "unexpected hit count for title term `{term}`"
        );
    }

    // Check dynamic field _source preservation and terms search on late_code.
    let get_resp = router
        .clone()
        .oneshot(
            Request::get("/lot1/_doc/pat")
                .body(Body::empty())
                .expect("get request"),
        )
        .await
        .expect("get response");
    let get_body = response_json(get_resp).await;
    assert_eq!(
        get_body["_source"],
        json!({"title": "patched", "note": "keep", "extra": "added"})
    );

    let late_search = router
        .oneshot(
            Request::post("/lot1/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    json!({"query": {"term": {"late_code": 42}}}).to_string(),
                ))
                .expect("late search request"),
        )
        .await
        .expect("late search response");
    let late_body = response_json(late_search).await;
    assert_eq!(late_body["hits"]["total"]["value"].as_u64(), Some(1));
    assert_eq!(late_body["hits"]["hits"][0]["_id"], "dyn2");
}

#[tokio::test]
async fn bulk_lot1_concurrent_smoke_exact_count() {
    let app = AppState::default();
    let router = app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    });
    let tasks = 8usize;
    let bulks_per_task = 50usize;
    let docs_per_bulk = 10usize;

    let mut handles = Vec::with_capacity(tasks);
    for task_id in 0..tasks {
        let router = router.clone();
        handles.push(tokio::spawn(async move {
            for bulk_id in 0..bulks_per_task {
                let mut body = String::new();
                for doc_idx in 0..docs_per_bulk {
                    let id = format!("t{task_id}-b{bulk_id}-d{doc_idx}");
                    body.push_str(&format!("{{\"index\":{{\"_id\":\"{id}\"}}}}\n"));
                    body.push_str(&format!(
                        "{{\"title\":\"doc {id}\",\"task\":{task_id},\"seq\":{bulk_id}}}\n"
                    ));
                }
                let resp = post_bulk(router.clone(), "/concurrent_smoke/_bulk", body).await;
                assert_eq!(resp["errors"], false);
            }
        }));
    }

    for handle in handles {
        handle.await.expect("bulk writer task panicked");
    }

    let expected = (tasks * bulks_per_task * docs_per_bulk) as u64;
    let count_resp = router
        .oneshot(
            Request::get("/concurrent_smoke/_count")
                .body(Body::empty())
                .expect("count request"),
        )
        .await
        .expect("count response");
    assert_eq!(count_resp.status(), StatusCode::OK);
    assert_eq!(response_json(count_resp).await["count"], expected);
    assert_eq!(app.count("concurrent_smoke"), expected);
}
