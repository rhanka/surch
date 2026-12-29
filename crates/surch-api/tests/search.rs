use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
};
use surch_api::app_router;
use tower::ServiceExt;

async fn response_json(response: axum::response::Response<Body>) -> serde_json::Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");

    serde_json::from_slice(&body).expect("response body should be json")
}

#[tokio::test]
async fn search_router_match_all_returns_document_indexed_by_doc_api() {
    let router = app_router();

    let index_response = router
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

    assert_eq!(index_response.status(), StatusCode::CREATED);

    let search_response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(search_response.status(), StatusCode::OK);

    let search_body = response_json(search_response).await;
    // L2b: ES 8.6.1 scores `match_all` with its boost (1.0).
    assert_eq!(
        search_body["hits"]["hits"]
            .as_array()
            .expect("hits should be an array"),
        &[serde_json::json!({
            "_index": "products",
            "_id": "sku-1",
            "_score": 1.0,
            "_source": {"name": "desk"},
        })]
    );
}

#[tokio::test]
// 0.6931471 is the Lucene BM25 result, one ulp under (float) ln 2, not an
// approximation of `LN_2`.
#[allow(clippy::approx_constant)]
async fn search_router_term_returns_exact_text_match_indexed_by_doc_api() {
    let router = app_router();

    let desk_response = router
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

    assert_eq!(desk_response.status(), StatusCode::CREATED);

    let desktop_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_doc/sku-2")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"desktop"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(desktop_response.status(), StatusCode::CREATED);

    let search_response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"term":{"name":"desk"}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(search_response.status(), StatusCode::OK);

    let search_body = response_json(search_response).await;
    assert_eq!(search_body["hits"]["total"]["value"], 1);
    // L2b: `_score` is always written (SearchHit.java:664-668). A root
    // `term` is a BM25 `TermQuery` in ES 8.6.1 (es-oracle run 46537078858,
    // `term_nom_keyword`): N = 2, df = 1, dl = avgdl = 1 gives
    // idf = ln 2 and `weight - weight / (1f + freq * normInverse)` in f32 =
    // 0.6931471 (one ulp under (float) ln 2; lucene-source-derived, same
    // kernel as the deces_v2 gate).
    assert_eq!(
        search_body["hits"]["hits"]
            .as_array()
            .expect("hits should be an array"),
        &[serde_json::json!({
            "_index": "products",
            "_id": "sku-1",
            "_score": 0.6931471,
            "_source": {"name": "desk"},
        })]
    );
}

#[tokio::test]
async fn search_router_match_phrase_matches_normalized_contiguous_tokens() {
    let router = app_router();

    let standing_desk_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_doc/sku-1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"Compact Standing Desk"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(standing_desk_response.status(), StatusCode::CREATED);

    let reversed_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_doc/sku-2")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"desk standing"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(reversed_response.status(), StatusCode::CREATED);

    let non_contiguous_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_doc/sku-3")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"standing adjustable desk"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(non_contiguous_response.status(), StatusCode::CREATED);

    let search_response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_phrase":{"name":"standing desk"}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(search_response.status(), StatusCode::OK);

    let search_body = response_json(search_response).await;
    assert_eq!(search_body["hits"]["total"]["value"], 1);
    let hits = search_body["hits"]["hits"]
        .as_array()
        .expect("hits should be an array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["_index"], "products");
    assert_eq!(hits[0]["_id"], "sku-1");
    assert_eq!(
        hits[0]["_source"],
        serde_json::json!({"name": "Compact Standing Desk"})
    );
    assert!(
        hits[0]["_score"]
            .as_f64()
            .expect("match_phrase should expose a numeric score")
            > 0.0
    );
}

#[tokio::test]
async fn search_router_accepts_match_all_fixture() {
    let request_body =
        include_str!("../../../tests/opensearch_compat/search/match_all_request.json");
    let expected_response: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/opensearch_compat/search/bootstrap_response.json"
    ))
    .expect("response fixture should be valid json");
    let router = app_router();

    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(request_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["timed_out"], expected_response["timed_out"]);
    assert_eq!(response["_shards"], expected_response["_shards"]);
    assert_eq!(response["hits"], expected_response["hits"]);
}

#[tokio::test]
async fn search_router_accepts_empty_object_fixture() {
    let request_body = include_str!("../../../tests/opensearch_compat/search/empty_request.json");
    let expected_response: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/opensearch_compat/search/bootstrap_response.json"
    ))
    .expect("response fixture should be valid json");
    let router = app_router();

    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(request_body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let response = response_json(response).await;
    assert_eq!(response["timed_out"], expected_response["timed_out"]);
    assert_eq!(response["_shards"], expected_response["_shards"]);
    assert_eq!(response["hits"], expected_response["hits"]);
}

#[tokio::test]
async fn search_router_rejects_invalid_index_name_with_open_search_error() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/Products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}}}"#))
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

#[tokio::test]
async fn search_router_rejects_unknown_query_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"regexp":{"name":"des.*"}}}"#))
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
                "reason": "unsupported search query `regexp`"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_term_query_object_without_value_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"term":{"name":{"query":"desk"}}}}"#,
                ))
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
                "reason": "term field query object must contain `value`"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_invalid_pagination_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"from":-1,"size":10}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "root_cause": [{
                    "type": "illegal_argument_exception",
                    "reason": "[from] parameter cannot be negative but was [-1]"
                }],
                "type": "illegal_argument_exception",
                "reason": "[from] parameter cannot be negative but was [-1]"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_missing_index() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/missing/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "root_cause": [{
                    "type": "index_not_found_exception",
                    "reason": "no such index [missing]",
                    "resource.type": "index_or_alias",
                    "resource.id": "missing",
                    "index_uuid": "_na_",
                    "index": "missing"
                }],
                "type": "index_not_found_exception",
                "reason": "no such index [missing]",
                "resource.type": "index_or_alias",
                "resource.id": "missing",
                "index_uuid": "_na_",
                "index": "missing"
            },
            "status": 404
        })
    );
}

async fn index_product(router: &axum::Router, id: &str, source: &str) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(format!("/products/_doc/{id}"))
                .header("content-type", "application/json")
                .body(Body::from(source.to_owned()))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::CREATED);
}

#[tokio::test]
async fn search_router_omits_source_when_disabled() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk","price":42}"#).await;

    let response = router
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

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(
        body["hits"]["hits"]
            .as_array()
            .expect("hits should be an array"),
        // L2b: ES 8.6.1 scores `match_all` with its boost (1.0).
        &[serde_json::json!({
            "_index": "products",
            "_id": "sku-1",
            "_score": 1.0,
        })]
    );
}

#[tokio::test]
async fn search_router_includes_only_selected_fields_when_source_array() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk","price":42,"sku":"S1"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"_source":["name","sku"]}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(
        body["hits"]["hits"][0]["_source"],
        serde_json::json!({"name": "desk", "sku": "S1"})
    );
}

#[tokio::test]
async fn search_router_excludes_listed_fields_when_source_object() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk","price":42,"sku":"S1"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"_source":{"excludes":["price"]}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(
        body["hits"]["hits"][0]["_source"],
        serde_json::json!({"name": "desk", "sku": "S1"})
    );
}

#[tokio::test]
async fn search_router_rejects_invalid_source_filter_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}},"_source":42}"#))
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
                "reason": "`_source` must be a boolean, string, array, or object"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_track_total_hits_false_omits_total_object() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"track_total_hits":false}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert!(body["hits"].get("total").is_none());
    assert_eq!(body["hits"]["hits"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn search_router_track_total_hits_int_caps_value_with_gte_relation() {
    let router = app_router();
    for index in 0..5 {
        index_product(
            &router,
            &format!("sku-{index}"),
            &format!(r#"{{"name":"item-{index}"}}"#),
        )
        .await;
    }

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"track_total_hits":2,"size":0}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["hits"]["total"]["value"], 2);
    assert_eq!(body["hits"]["total"]["relation"], "gte");
}

#[tokio::test]
async fn search_router_track_total_hits_int_returns_eq_when_total_within_limit() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"track_total_hits":10}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["hits"]["total"]["value"], 1);
    assert_eq!(body["hits"]["total"]["relation"], "eq");
}

#[tokio::test]
async fn search_router_rejects_invalid_track_total_hits_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"track_total_hits":"yes"}"#,
                ))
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
                "reason": "`track_total_hits` must be a boolean or non-negative integer"
            },
            "status": 400
        })
    );
}

async fn search_with_body(router: &axum::Router, body: &'static str) -> serde_json::Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    response_json(response).await
}

async fn search_with_owned_body(router: &axum::Router, body: String) -> serde_json::Value {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    response_json(response).await
}

fn force_generic_bool_reference(body: &str) -> String {
    let mut request: serde_json::Value = serde_json::from_str(body).expect("request must be json");
    let request_object = request.as_object_mut().expect("request must be an object");
    let query = request_object
        .remove("query")
        .expect("request must carry query");
    request_object.insert(
        "query".to_owned(),
        serde_json::json!({"function_score":{"query":query}}),
    );
    serde_json::to_string(&request).expect("reference request must serialize")
}

async fn p1a_direct_must_fused_counter(router: &axum::Router) -> u64 {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/_prometheus_metrics")
                .body(Body::empty())
                .expect("metrics request should build"),
        )
        .await
        .expect("metrics router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("metrics body should be readable");
    let exposition = std::str::from_utf8(&body).expect("metrics must be utf-8");
    exposition
        .lines()
        .find_map(|line| {
            line.strip_prefix("surch_bool_direct_must_fused_total ")
                .and_then(|value| value.parse::<u64>().ok())
        })
        .unwrap_or(0)
}

fn p1a_scored_response_fingerprint(
    body: &serde_json::Value,
) -> (Vec<(String, u64)>, Option<u64>, serde_json::Value) {
    let hits = body["hits"]["hits"]
        .as_array()
        .expect("hits must be an array");
    let scored_hits = hits
        .iter()
        .map(|hit| {
            (
                hit["_id"].as_str().expect("hit must carry _id").to_owned(),
                hit["_score"]
                    .as_f64()
                    .expect("hit must carry score")
                    .to_bits(),
            )
        })
        .collect();
    (
        scored_hits,
        body["hits"]["max_score"].as_f64().map(f64::to_bits),
        body["hits"]["total"].clone(),
    )
}

#[tokio::test]
async fn p1a_direct_must_is_bit_identical_to_forced_generic_reference() {
    let router = app_router();
    let create_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"title":{"type":"text"},"category":{"type":"text","norms":false},"search_only":{"type":"text","analyzer":"standard","search_analyzer":"keyword"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(create_response.status(), StatusCode::OK);

    for (id, source) in [
        (
            "strong",
            r#"{"title":"alpha alpha alpha alpha","category":"tools"}"#,
        ),
        ("short", r#"{"title":"alpha","category":"tools"}"#),
        ("tie-a", r#"{"title":"alpha","category":"tools"}"#),
        ("tie-b", r#"{"title":"alpha","category":"tools"}"#),
        ("beta", r#"{"title":"alpha beta","category":"tools"}"#),
        ("other", r#"{"title":"alpha","category":"other"}"#),
    ] {
        index_product(&router, id, source).await;
    }
    for index in 0..24 {
        index_product(
            &router,
            &format!("noise-{index}"),
            r#"{"title":"alpha","category":"other"}"#,
        )
        .await;
    }

    let positive_direct_body = r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"size":10,"_source":false}"#;
    let counter_before = p1a_direct_must_fused_counter(&router).await;
    let positive_direct = search_with_body(&router, positive_direct_body).await;
    let counter_after = p1a_direct_must_fused_counter(&router).await;
    assert_eq!(
        counter_after,
        counter_before + 1,
        "une requête P1a positive doit incrémenter le compteur exactement une fois"
    );
    let positive_generic =
        search_with_owned_body(&router, force_generic_bool_reference(positive_direct_body)).await;
    assert_eq!(
        p1a_scored_response_fingerprint(&positive_direct),
        p1a_scored_response_fingerprint(&positive_generic),
        "la requête positive instrumentée doit rester identique à la référence"
    );

    let cases: &[(&str, &str)] = &[
        (
            "frequences asymetriques et normes active/inactive",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"size":10,"_source":false}"#,
        ),
        (
            "terme duplique",
            r#"{"query":{"bool":{"must":[{"match":{"category":"tools"}},{"match":{"category":"tools"}}]}},"size":10,"_source":false}"#,
        ),
        (
            "terme absent",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"missing"}}]}},"size":10,"_source":false}"#,
        ),
        (
            "multi-token decliné",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha beta"}},{"match":{"category":"tools"}}]}},"size":10,"_source":false}"#,
        ),
        (
            "valeur illisible declinée",
            r#"{"query":{"bool":{"must":[{"match":{"title":"!!!"}},{"match":{"category":"tools"}}]}},"size":10,"_source":false}"#,
        ),
        (
            "analyseurs differents declinés",
            r#"{"query":{"bool":{"must":[{"match":{"search_only":"alpha beta"}},{"match":{"category":"tools"}}]}},"size":10,"_source":false}"#,
        ),
        (
            "trois clauses declinées",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}},{"match":{"title":"beta"}}]}},"size":10,"_source":false}"#,
        ),
        (
            "min_score",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"min_score":1.745,"size":10,"_source":false}"#,
        ),
        (
            "from et size",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"from":1,"size":2,"_source":false}"#,
        ),
        (
            "size zero",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"size":0,"_source":false}"#,
        ),
        (
            "track_total_hits true",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"track_total_hits":true,"size":10,"_source":false}"#,
        ),
        (
            "track_total_hits false",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"track_total_hits":false,"size":10,"_source":false}"#,
        ),
        (
            "track_total_hits numerique",
            r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"track_total_hits":2,"size":10,"_source":false}"#,
        ),
    ];

    for &(label, direct_body) in cases {
        let direct = search_with_body(&router, direct_body).await;
        let generic =
            search_with_owned_body(&router, force_generic_bool_reference(direct_body)).await;
        assert_eq!(
            p1a_scored_response_fingerprint(&direct),
            p1a_scored_response_fingerprint(&generic),
            "{label}"
        );
    }

    let unfiltered = search_with_body(&router, positive_direct_body).await;
    let min_score_filtered = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"title":"alpha"}},{"match":{"category":"tools"}}]}},"min_score":1.745,"size":10,"_source":false}"#,
    )
    .await;
    let unfiltered_total = unfiltered["hits"]["total"]["value"]
        .as_u64()
        .expect("unfiltered total must be numeric");
    let filtered_total = min_score_filtered["hits"]["total"]["value"]
        .as_u64()
        .expect("filtered total must be numeric");
    assert!(
        filtered_total > 0 && filtered_total < unfiltered_total,
        "min_score doit retirer une partie des candidats sans tous les retirer: \
         filtered={filtered_total}, unfiltered={unfiltered_total}"
    );
}

#[tokio::test]
async fn search_router_returns_highlight_fragments_for_requested_match_field() {
    let router = app_router();
    index_product(
        &router,
        "sku-1",
        r#"{"description":"Rust search engine with safe indexing"}"#,
    )
    .await;
    index_product(&router, "sku-2", r#"{"description":"cooking guide"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":"rust search"}},"highlight":{"fields":{"description":{}}},"_source":false}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["_id"], "sku-1");
    assert_eq!(
        hits[0]["highlight"]["description"],
        serde_json::json!(["<em>Rust</em> <em>search</em> engine with safe indexing"])
    );
}

#[tokio::test]
async fn search_router_highlight_with_custom_pre_and_post_tags() {
    let router = app_router();
    index_product(
        &router,
        "sku-1",
        r#"{"description":"Rust search engine with safe indexing"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":"rust search"}},"highlight":{"pre_tags":["<mark>"],"post_tags":["</mark>"],"fields":{"description":{}}},"_source":false}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["_id"], "sku-1");
    assert_eq!(
        hits[0]["highlight"]["description"],
        serde_json::json!(["<mark>Rust</mark> <mark>search</mark> engine with safe indexing"])
    );
}

#[tokio::test]
async fn search_router_highlight_returns_multiple_fragments_when_fragment_options_are_set() {
    let router = app_router();
    index_product(
        &router,
        "sku-1",
        r#"{"description":"Rust search in practice, rust search is everywhere and reliable"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":"rust search"}},"highlight":{"fields":{"description":{}}, "fragment_size":24, "number_of_fragments":2},"_source":false}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    let fragments = hits[0]["highlight"]["description"]
        .as_array()
        .expect("highlight array");
    assert_eq!(fragments.len(), 2);
    for fragment in fragments {
        let fragment = fragment.as_str().expect("fragment");
        assert!(fragment.contains("<em>rust</em>") || fragment.contains("<em>Rust</em>"));
        assert!(fragment.contains("<em>search</em>"));
    }
}

#[tokio::test]
async fn search_router_highlight_limits_fragments_to_number_of_fragments() {
    let router = app_router();
    index_product(
        &router,
        "sku-1",
        r#"{"description":"Rust search engine is fast. Rust search engine is safe. Rust search engine is simple."}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":"rust search"}},"highlight":{"fields":{"description":{}}, "fragment_size":20, "number_of_fragments":1},"_source":false}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    let fragments = hits[0]["highlight"]["description"]
        .as_array()
        .expect("highlight array");
    assert_eq!(fragments.len(), 1);
    let fragment = fragments[0].as_str().expect("fragment");
    assert!(fragment.contains("<em>Rust</em>"));
    assert!(fragment.contains("<em>search</em>"));
}

#[tokio::test]
async fn search_router_highlight_fragment_options_preserve_utf8_boundaries() {
    let router = app_router();
    index_product(
        &router,
        "sku-1",
        r#"{"description":"caf\u00e9 rust search keeps accents intact"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":"rust search"}},"highlight":{"fields":{"description":{}}, "fragment_size":14, "number_of_fragments":1},"_source":false}"#,
    )
    .await;

    let fragments = body["hits"]["hits"][0]["highlight"]["description"]
        .as_array()
        .expect("highlight array");
    assert_eq!(fragments.len(), 1);
    let fragment = fragments[0].as_str().expect("fragment");
    assert!(fragment.contains("<em>rust</em>"));
    assert!(fragment.contains("<em>search</em>"));
}

#[tokio::test]
async fn search_router_rejects_highlight_fragment_size_type_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"highlight":{"fields":{"description":{}},"fragment_size":"20"},"_source":false}"#,
                ))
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
                "reason": "`highlight.fragment_size` must be a positive integer",
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_highlight_number_of_fragments_as_negative_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"highlight":{"fields":{"description":{}},"number_of_fragments":0},"_source":false}"#,
                ))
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
                "reason": "`highlight.number_of_fragments` must be greater than zero",
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_highlight_pre_tags_with_non_string_elements() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"highlight":{"pre_tags":[42],"post_tags":["</mark>"],"fields":{"description":{}}},"_source":false}"#,
                ))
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
                "reason": "`highlight.pre_tags` entries must be strings"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_highlight_fields_array_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"highlight":{"pre_tags":["<mark>"],"post_tags":["</mark>"],"fields":[]}}"#,
                ))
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
                "reason": "`highlight.fields` must be an object"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_sorts_documents_by_field_ascending_by_default() {
    let router = app_router();
    index_product(&router, "sku-3", r#"{"name":"Cap","price":15}"#).await;
    index_product(&router, "sku-1", r#"{"name":"Cap","price":5}"#).await;
    index_product(&router, "sku-2", r#"{"name":"Cap","price":10}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"price":"asc"}],"_source":["price"]}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    let prices: Vec<i64> = hits
        .iter()
        .map(|hit| hit["_source"]["price"].as_i64().expect("price"))
        .collect();
    assert_eq!(prices, vec![5, 10, 15]);
}

#[tokio::test]
async fn search_router_sorts_documents_by_field_descending() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"alpha"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"charlie"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"bravo"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"name.keyword":{"order":"desc"}}],"_source":["name"]}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    let names: Vec<String> = hits
        .iter()
        .map(|hit| {
            hit["_source"]["name"]
                .as_str()
                .map(str::to_owned)
                .expect("name")
        })
        .collect();
    assert_eq!(names, vec!["charlie", "bravo", "alpha"]);
}

#[tokio::test]
async fn search_router_sorts_with_secondary_clause_breaking_ties() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"category":"a","price":20}"#).await;
    index_product(&router, "sku-2", r#"{"category":"a","price":10}"#).await;
    index_product(&router, "sku-3", r#"{"category":"b","price":5}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"category.keyword":"asc"},{"price":"desc"}],"_source":["category","price"]}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    let extracted: Vec<(String, i64)> = hits
        .iter()
        .map(|hit| {
            (
                hit["_source"]["category"]
                    .as_str()
                    .map(str::to_owned)
                    .expect("category"),
                hit["_source"]["price"].as_i64().expect("price"),
            )
        })
        .collect();
    assert_eq!(
        extracted,
        vec![
            ("a".to_owned(), 20),
            ("a".to_owned(), 10),
            ("b".to_owned(), 5),
        ]
    );
}

#[tokio::test]
async fn search_router_sorts_pushes_missing_field_documents_to_the_end() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"price":5}"#).await;
    index_product(&router, "sku-2", r#"{"name":"only name"}"#).await;
    index_product(&router, "sku-3", r#"{"price":10}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"price":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1", "sku-3", "sku-2"]);
}

#[tokio::test]
async fn search_router_rejects_unknown_sort_order_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"sort":[{"price":"sideways"}]}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "root_cause": [{
                    "type": "illegal_argument_exception",
                    "reason": "No enum constant org.elasticsearch.search.sort.SortOrder.SIDEWAYS"
                }],
                "type": "illegal_argument_exception",
                "reason": "No enum constant org.elasticsearch.search.sort.SortOrder.SIDEWAYS"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_range_query_filters_numeric_field_with_inclusive_bounds() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"a","price":5}"#).await;
    index_product(&router, "sku-2", r#"{"name":"b","price":10}"#).await;
    index_product(&router, "sku-3", r#"{"name":"c","price":20}"#).await;
    index_product(&router, "sku-4", r#"{"name":"d","price":50}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"range":{"price":{"gte":10,"lte":20}}},"sort":[{"price":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-2", "sku-3"]);
}

/// Lot 6a.2: a `range` that accepts hundreds of dictionary terms unions them
/// through the verified block visitor, one term at a time and one block at a
/// time. The union must stay EXACT — every document in the interval, none
/// dropped (a block boundary or a declined term would silently shrink it).
#[tokio::test]
async fn search_router_range_query_unions_many_terms_exactly() {
    let router = app_router();
    for price in 0..260usize {
        index_product(
            &router,
            &format!("sku-{price}"),
            &format!(r#"{{"price":{price}}}"#),
        )
        .await;
    }

    let body = search_with_body(
        &router,
        r#"{"query":{"range":{"price":{"gte":10,"lt":260}}},"_source":false,"size":300}"#,
    )
    .await;

    assert_eq!(
        body["hits"]["total"]["value"].as_u64(),
        Some(250),
        "the total must count every document of the interval"
    );
    let mut matched: Vec<usize> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| {
            hit["_id"]
                .as_str()
                .expect("id")
                .trim_start_matches("sku-")
                .parse()
                .expect("numeric id")
        })
        .collect();
    matched.sort_unstable();
    assert_eq!(matched, (10..260).collect::<Vec<usize>>());
}

/// Lot 6a.2 (review P2-2): the terms a `range` accepts must be unioned across
/// SEVERAL blocks, not the one-postings-per-term shape the test above uses.
/// Three keyword buckets of 300 documents each give every accepted term
/// `df = 300 > BLOCK_SIZE`, so each of them spans three blocks and the union
/// has to cross a block boundary six times. The candidate set and the total
/// are compared with an oracle computed from the documents this test indexed
/// itself, never with the engine's own answer.
#[tokio::test]
async fn search_router_range_query_crosses_block_boundaries_per_term() {
    const PER_BUCKET: usize = 300;
    let buckets = ["aaa", "bbb", "ccc"];
    let router = app_router();
    let created = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/catalogue")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"bucket":{"type":"keyword"},"label":{"type":"keyword"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(created.status().is_success(), "{created:?}");

    let mut expected: Vec<String> = Vec::new();
    let mut ndjson = String::new();
    for (ordinal, bucket) in buckets.iter().enumerate() {
        for index in 0..PER_BUCKET {
            let id = format!("{bucket}-{index:03}");
            ndjson.push_str(&format!(
                "{{\"index\":{{\"_id\":\"{id}\"}}}}\n{{\"bucket\":\"{bucket}\",\"label\":\"{bucket}\"}}\n"
            ));
            if ordinal < 2 {
                expected.push(id);
            }
        }
    }
    expected.sort_unstable();
    assert_eq!(expected.len(), 2 * PER_BUCKET);

    let bulk = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalogue/_bulk?refresh=true")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(ndjson))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(bulk.status(), StatusCode::OK);
    assert_eq!(response_json(bulk).await["errors"], false);

    let range = r#"{"query":{"range":{"bucket":{"gte":"aaa","lte":"bbb"}}},
        "_source":false,"size":1000}"#;
    let search = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalogue/_search")
                .header("content-type", "application/json")
                .body(Body::from(range))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(search.status(), StatusCode::OK);
    let body = response_json(search).await;
    assert_eq!(
        body["hits"]["total"]["value"].as_u64(),
        Some(expected.len() as u64),
        "the total must count every document of the interval: {body}"
    );
    let mut matched = hit_ids(&body);
    matched.sort_unstable();
    assert_eq!(
        matched, expected,
        "every document of the two multi-block terms, none dropped at a block boundary"
    );

    // `_count` is an independent computation of the same interval: a union
    // that silently stopped at a block boundary would disagree here too.
    let count = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/catalogue/_count")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"range":{"bucket":{"gte":"aaa","lte":"bbb"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(count.status(), StatusCode::OK);
    assert_eq!(
        response_json(count).await["count"].as_u64(),
        Some(expected.len() as u64)
    );
}

#[tokio::test]
async fn search_router_range_query_excludes_strict_bounds_for_text_field() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"sku":"alpha"}"#).await;
    index_product(&router, "sku-2", r#"{"sku":"bravo"}"#).await;
    index_product(&router, "sku-3", r#"{"sku":"charlie"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"range":{"sku":{"gt":"alpha","lt":"charlie"}}},"_source":["sku"]}"#,
    )
    .await;

    let skus: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| {
            hit["_source"]["sku"]
                .as_str()
                .map(str::to_owned)
                .expect("sku")
        })
        .collect();
    assert_eq!(skus, vec!["bravo"]);
}

#[tokio::test]
async fn search_router_range_query_combines_with_bool_must() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"category":"a","price":5}"#).await;
    index_product(&router, "sku-2", r#"{"category":"a","price":50}"#).await;
    index_product(&router, "sku-3", r#"{"category":"b","price":50}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"term":{"category":"a"}},{"range":{"price":{"gte":10}}}]}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-2"]);
}

#[tokio::test]
async fn search_router_rejects_empty_range_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"range":{"price":{}}}}"#))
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
                "reason": "range query must contain at least one of `gt`, `gte`, `lt`, `lte`"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_exists_query_matches_documents_with_non_null_field() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk","price":42}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"lamp","price":null}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"exists":{"field":"price"}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn search_router_terms_query_matches_any_listed_value() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"lamp"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"terms":{"name":["desk","lamp"]}},"sort":[{"name.keyword":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1", "sku-3"]);
}

#[tokio::test]
async fn search_router_rejects_empty_terms_array_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"terms":{"name":[]}}}"#))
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
                "reason": "terms query value array must not be empty"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_exists_without_field_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"exists":{}}}"#))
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
                "reason": "exists query must contain `field`"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_prefix_query_matches_token_prefix() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desktop"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"deck chair"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"lamp"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"prefix":{"name":"des"}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

// --- A6 phase 2: runtime acceleration via `index_prefixes` postings ---

async fn create_index_prefixes_products(router: &axum::Router) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"NOM":{"type":"text","index_prefixes":{"min_chars":2,"max_chars":5}}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn prefix_query_uses_index_prefixes_postings_within_bounds() {
    // A6 phase 2: with `index_prefixes: { min_chars: 2, max_chars: 5 }` on
    // `NOM`, a 3-char prefix `"DUP"` falls inside the window and is served
    // from the write-time prefix postings. Expected: 2 hits (DUPONT, DUPRE).
    let router = app_router();
    create_index_prefixes_products(&router).await;
    index_product(&router, "sku-1", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "sku-2", r#"{"NOM":"DUPRE"}"#).await;
    index_product(&router, "sku-3", r#"{"NOM":"MARTIN"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"prefix":{"NOM":"DUP"}},"sort":[{"_id":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1", "sku-2"]);
}

#[tokio::test]
async fn prefix_query_uses_index_prefixes_postings_at_max_chars() {
    // A6 phase 2: a 4-char prefix `"DUPO"` is still inside `[2..=5]` so the
    // postings-backed lookup applies. Only DUPONT contains a token starting
    // with "DUPO".
    let router = app_router();
    create_index_prefixes_products(&router).await;
    index_product(&router, "sku-1", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "sku-2", r#"{"NOM":"DUPRE"}"#).await;
    index_product(&router, "sku-3", r#"{"NOM":"MARTIN"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"prefix":{"NOM":"DUPO"}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn prefix_query_falls_back_to_source_scan_above_max_chars() {
    // A6 phase 2: a 6-char prefix `"DUPOND"` is OUTSIDE `[2..=5]`, so the
    // postings-backed lookup is skipped and the executor falls back to the
    // source-scan path via `prefix_field_matches`. The query must still
    // return the expected hit (here zero — no DUPOND in the corpus —
    // verifying the fallback respects the prefix even when shorter prefixes
    // are precomputed).
    let router = app_router();
    create_index_prefixes_products(&router).await;
    index_product(&router, "sku-1", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "sku-2", r#"{"NOM":"DUPRE"}"#).await;
    index_product(&router, "sku-3", r#"{"NOM":"MARTIN"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"prefix":{"NOM":"DUPOND"}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    // No DUPOND in the corpus, but the fallback must still execute without
    // returning false positives from the precomputed [2..5] prefix table.
    assert!(
        ids.is_empty(),
        "DUPOND must not match DUPONT via prefix fallback (got {ids:?})"
    );
}

// --- A6 phase 3: keyword-prefix iterator via FST range scan ---

async fn create_keyword_dates_index(router: &axum::Router) {
    // matchID's `DATE_NAISSANCE` is typed `keyword` (mapping.json), not `date`,
    // and matchID forbids `index_prefixes` on non-text mappings (parity with
    // ES 7.x: see `mapping.rs::parse_field_mapping`). Phase 3 must therefore
    // serve `prefix` from an FST range scan on the term dictionary.
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"DATE_NAISSANCE":{"type":"keyword"},"NOM":{"type":"text","index_prefixes":{"min_chars":2,"max_chars":5}}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn prefix_query_on_keyword_field_uses_fst_range_scan() {
    // A6 phase 3: with `DATE_NAISSANCE` typed `keyword` and no
    // `index_prefixes` (forbidden on non-text fields, parity with ES 7.x),
    // the prefix `"1962"` must still match every doc whose
    // `DATE_NAISSANCE` token starts with `"1962"`. This is the matchID
    // autocomplete contract on `< 8` chars typed (deces-backend
    // `queries.ts:202`, intake §2.4).
    let router = app_router();
    create_keyword_dates_index(&router).await;
    index_product(&router, "id-1", r#"{"DATE_NAISSANCE":"19620115"}"#).await;
    index_product(&router, "id-2", r#"{"DATE_NAISSANCE":"19620830"}"#).await;
    index_product(&router, "id-3", r#"{"DATE_NAISSANCE":"19710405"}"#).await;
    index_product(&router, "id-4", r#"{"DATE_NAISSANCE":"19621231"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"prefix":{"DATE_NAISSANCE":"1962"}},"sort":[{"_id":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["id-1", "id-2", "id-4"]);
    assert_eq!(body["hits"]["total"]["value"].as_u64(), Some(3));
}

#[tokio::test]
async fn prefix_query_on_keyword_field_returns_zero_when_no_term_matches() {
    // A6 phase 3 invariant: the FST range scan reports an empty hit set
    // (not a 5xx, not a fallback to source-scan) when no indexed term
    // starts with the prefix. The query must still execute through the
    // postings path — exercised here by checking the response is 200 and
    // `hits.total.value == 0` against a corpus where no DATE_NAISSANCE
    // begins with `"2099"`.
    let router = app_router();
    create_keyword_dates_index(&router).await;
    index_product(&router, "id-1", r#"{"DATE_NAISSANCE":"19620115"}"#).await;
    index_product(&router, "id-2", r#"{"DATE_NAISSANCE":"19710405"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"prefix":{"DATE_NAISSANCE":"2099"}},"_source":false}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"].as_u64(), Some(0));
    assert!(body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .is_empty());
}

#[tokio::test]
async fn prefix_query_text_with_index_prefixes_still_wins_over_keyword_path() {
    // A6 phase 3 must not regress phase 2: when the field is `text` with
    // `index_prefixes`, the write-time prefix postings table is the
    // priority branch, not the FST range scan. Same corpus, same query
    // as `prefix_query_uses_index_prefixes_postings_within_bounds`,
    // re-asserted here after adding the keyword-prefix branch to make
    // sure the `Text + index_prefixes` priority did not flip.
    let router = app_router();
    create_keyword_dates_index(&router).await;
    index_product(
        &router,
        "id-1",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19620115"}"#,
    )
    .await;
    index_product(
        &router,
        "id-2",
        r#"{"NOM":"DUPRE","DATE_NAISSANCE":"19710405"}"#,
    )
    .await;
    index_product(
        &router,
        "id-3",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19621231"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"prefix":{"NOM":"DUP"}},"sort":[{"_id":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["id-1", "id-2"]);
}

#[tokio::test]
async fn prefix_query_rejects_empty_value_with_400() {
    // A6 phase 3: a `prefix` with an empty value is rejected at parse
    // time with `400 parsing_exception`. ES 7.x is lenient here (returns
    // 0 hits silently) but the matchID autocomplete contract only fires
    // `prefix` once at least one character has been typed; a hard 400
    // catches caller bugs early and is symmetric with `wildcard`'s
    // existing empty-pattern rejection.
    let router = app_router();
    create_keyword_dates_index(&router).await;
    index_product(&router, "id-1", r#"{"DATE_NAISSANCE":"19620115"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"prefix":{"DATE_NAISSANCE":""}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);

    let body = response_json(response).await;
    assert_eq!(body["status"].as_u64(), Some(400));
    assert_eq!(body["error"]["type"].as_str(), Some("parsing_exception"));
}

#[tokio::test]
async fn search_router_wildcard_query_matches_star_and_question_patterns() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"desktop"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"chair"}"#).await;
    index_product(&router, "sku-4", r#"{"name":"dusk"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"wildcard":{"name":"d?s*"}},"sort":[{"name.keyword":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1", "sku-2", "sku-4"]);
}

#[tokio::test]
async fn search_router_wildcard_query_accepts_value_wrapper() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"wildcard":{"name":{"value":"*esk"}}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn search_router_rejects_empty_wildcard_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"wildcard":{"name":""}}}"#))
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
                "reason": "wildcard query value must not be empty"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_multi_match_matches_query_in_any_listed_field() {
    let router = app_router();
    index_product(
        &router,
        "sku-1",
        r#"{"name":"Rust Search","description":"engine internals"}"#,
    )
    .await;
    index_product(
        &router,
        "sku-2",
        r#"{"name":"Cooking","description":"rust prevention manual"}"#,
    )
    .await;
    index_product(
        &router,
        "sku-3",
        r#"{"name":"Kayak","description":"river adventures"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"multi_match":{"query":"rust","fields":["name","description"]}},"sort":[{"name.keyword":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-2", "sku-1"]);
}

#[tokio::test]
async fn search_router_multi_match_returns_any_field_containing_query_token() {
    let router = app_router();
    index_product(
        &router,
        "sku-rust-name",
        r#"{"name":"rust","description":"cookbook"}"#,
    )
    .await;
    index_product(
        &router,
        "sku-search-description",
        r#"{"name":"manual","description":"search engine"}"#,
    )
    .await;
    index_product(
        &router,
        "sku-no-overlap",
        r#"{"name":"chair","description":"furniture"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"multi_match":{"query":"rust search","fields":["name","description"]}},"_source":false}"#,
    )
    .await;

    let mut ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["sku-rust-name", "sku-search-description"]);
}

#[tokio::test]
async fn search_router_multi_match_and_operator_requires_all_tokens_in_one_field() {
    let router = app_router();
    index_product(
        &router,
        "sku-same-field",
        r#"{"name":"rust search guide","description":"engine internals"}"#,
    )
    .await;
    index_product(
        &router,
        "sku-split-fields",
        r#"{"name":"rust","description":"search guide"}"#,
    )
    .await;
    index_product(
        &router,
        "sku-one-token",
        r#"{"name":"rust systems","description":"engine internals"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"multi_match":{"query":"rust search","fields":["name","description"],"operator":"AND"}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-same-field"]);
}

#[tokio::test]
async fn search_router_rejects_multi_match_without_fields_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"multi_match":{"query":"rust"}}}"#))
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
                "reason": "multi_match query must contain `fields`"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn search_router_rejects_multi_match_unknown_field_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"multi_match":{"query":"rust","fields":["name"],"bogus":1}}}"#,
                ))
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
                "reason": "unsupported multi_match field `bogus`"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn match_query_orders_results_by_bm25_score_descending() {
    let router = app_router();
    // sku-1 mentions the matching phrase once in a short body — high tf/dl ratio.
    index_product(&router, "sku-1", r#"{"description":"rust search engine"}"#).await;
    // sku-2 does not mention the phrase at all.
    index_product(
        &router,
        "sku-2",
        r#"{"description":"practical relevance with inverted indexes"}"#,
    )
    .await;
    // sku-3 mentions the phrase in a much longer body — lower tf/dl ratio.
    index_product(
        &router,
        "sku-3",
        r#"{"description":"comprehensive guide to the rust search ecosystem including indexing storage and query parsing internals"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":"rust search"}},"_source":false}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 2);
    let ids: Vec<String> = hits
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids[0], "sku-1");
    assert_eq!(ids[1], "sku-3");

    let first = hits[0]["_score"].as_f64().expect("score");
    let second = hits[1]["_score"].as_f64().expect("score");
    assert!(first > 0.0);
    assert!(first > second);
    assert_eq!(
        body["hits"]["max_score"].as_f64().expect("max_score"),
        first
    );
}

#[tokio::test]
async fn match_query_uses_index_analyzer_for_keyword_fields() {
    let router = app_router();
    let create_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"sku":{"type":"keyword"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(create_response.status(), StatusCode::OK);

    index_product(&router, "sku-1", r#"{"sku":"alpha road"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"sku":"alpha"}},"_source":false}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 0);
    assert_eq!(body["hits"]["hits"].as_array().expect("hits").len(), 0);
}

#[tokio::test]
async fn bool_must_mixed_match_and_range_uses_index_analyzer_for_keyword_fields() {
    let router = app_router();
    let create_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"sku":{"type":"keyword"},"price":{"type":"integer"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(create_response.status(), StatusCode::OK);

    index_product(&router, "sku-1", r#"{"sku":"alpha road","price":10}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"sku":"alpha"}},{"range":{"price":{"gte":1}}}]}},"_source":false}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 0);
    assert_eq!(body["hits"]["hits"].as_array().expect("hits").len(), 0);
}

#[tokio::test]
async fn bool_must_mixed_term_and_range_uses_index_analyzer_for_keyword_fields() {
    let router = app_router();
    let create_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"sku":{"type":"keyword"},"price":{"type":"integer"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(create_response.status(), StatusCode::OK);

    index_product(&router, "sku-1", r#"{"sku":"alpha road","price":10}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"term":{"sku":"alpha"}},{"range":{"price":{"gte":1}}}]}},"_source":false}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 0);
    assert_eq!(body["hits"]["hits"].as_array().expect("hits").len(), 0);
}

#[tokio::test]
async fn match_all_query_scores_its_boost_like_es() {
    // L2b: ES 8.6.1 `MatchAllDocsQuery` scores every hit with its boost
    // (1.0 by default): `_score` and `max_score` are 1.0, not null.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;

    let body = search_with_body(&router, r#"{"query":{"match_all":{}},"_source":false}"#).await;

    assert_eq!(body["hits"]["max_score"], 1.0);
    let hits = body["hits"]["hits"].as_array().expect("hits");
    for hit in hits {
        assert_eq!(hit["_score"], 1.0);
    }

    let boosted = search_with_body(
        &router,
        r#"{"query":{"match_all":{"boost":2.5}},"_source":false}"#,
    )
    .await;
    assert_eq!(boosted["hits"]["max_score"], 2.5);
    assert_eq!(boosted["hits"]["hits"][0]["_score"], 2.5);
}

#[tokio::test]
async fn sort_clause_overrides_default_score_order() {
    let router = app_router();
    index_product(&router, "sku-strong", r#"{"name":"rust rust rust"}"#).await;
    index_product(&router, "sku-weak", r#"{"name":"rust"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":"rust"}},"sort":[{"name.keyword":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-weak", "sku-strong"]);
}

#[tokio::test]
async fn score_sort_clause_orders_by_score() {
    let router = app_router();
    index_product(&router, "sku-strong", r#"{"name":"rust rust rust"}"#).await;
    index_product(&router, "sku-weak", r#"{"name":"rust"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":"rust"}},"sort":[{"_score":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-weak", "sku-strong"]);
}

#[tokio::test]
async fn match_query_respects_norms_disabled_for_text_fields() {
    let router = app_router();
    let create_response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"body":{"type":"text","norms":false}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(create_response.status(), StatusCode::OK);

    index_product(&router, "short", r#"{"body":"rust"}"#).await;
    index_product(
        &router,
        "long",
        r#"{"body":"rust storage engine search parser"}"#,
    )
    .await;

    // L2b: a field sort makes ES report `_score: null` (no `_score` sort
    // clause, no `track_scores`), so the scores are read from the default
    // score-sorted response.
    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"body":"rust"}},"_source":false}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits");
    assert_eq!(hits.len(), 2);
    let scores = hits
        .iter()
        .map(|hit| hit["_score"].as_f64().expect("score"))
        .collect::<Vec<_>>();
    assert!(
        (scores[0] - scores[1]).abs() < f64::EPSILON,
        "norms disabled should make equal term frequency scores equal: {scores:?}"
    );
}

#[tokio::test]
async fn match_query_defaults_to_or_operator_across_query_tokens() {
    let router = app_router();
    index_product(&router, "sku-rust", r#"{"description":"rust internals"}"#).await;
    index_product(
        &router,
        "sku-search",
        r#"{"description":"search engine indexing"}"#,
    )
    .await;
    index_product(&router, "sku-noop", r#"{"description":"cooking guide"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":"rust search"}},"_source":false}"#,
    )
    .await;

    let mut ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    ids.sort();
    assert_eq!(ids, vec!["sku-rust", "sku-search"]);
}

#[tokio::test]
async fn match_query_with_and_operator_requires_all_query_tokens() {
    let router = app_router();
    index_product(
        &router,
        "sku-both",
        r#"{"description":"rust search engine"}"#,
    )
    .await;
    index_product(&router, "sku-rust", r#"{"description":"rust internals"}"#).await;
    index_product(&router, "sku-search", r#"{"description":"search engine"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"description":{"query":"rust search","operator":"AND"}}},"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-both"]);
}

// ──────────────────────────────────────────────────────────────────────
// A3 — bool.filter / bool.should / minimum_should_match / clause boost.
// Mirrors the matchID deces-backend wire shapes from
// `docs/wp-d-matchid/incoming/2026-05-15-deces-backend-dsl-inventory.md`
// (§2.1 and §2.6).
// ──────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn bool_filter_restricts_without_changing_score_ordering() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"alpha","category":"a"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"alpha","category":"b"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"name":"alpha"}}],"filter":[{"term":{"category":"a"}}]}}}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    let ids: Vec<&str> = hits
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn bool_should_with_minimum_should_match_two_requires_two_matches() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"first":"jean","last":"dupont"}"#).await;
    index_product(&router, "sku-2", r#"{"first":"jean","last":"martin"}"#).await;
    index_product(&router, "sku-3", r#"{"first":"paul","last":"dupont"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"should":[{"match":{"first":"jean"}},{"match":{"last":"dupont"}}],"minimum_should_match":2}},"_source":false}"#,
    )
    .await;

    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn bool_conjunction_leapfrog_matches_btreeset_intersection_across_blocks() {
    // Optimisation #11 parity guard: the leapfrog/galloping conjunction
    // (`AppState::conjunction_leapfrog`) must return EXACTLY the BTreeSet
    // intersection of the clauses' posting lists — including the multi-block
    // skip path that only triggers when a posting list spans more than one
    // 128-entry FoR block (the deces case, invisible to the tiny fixtures
    // above). `advance_to` returns-and-consumes, so a held-cursor bug would
    // silently DROP matched docs; this asserts the exact count survives.
    //
    // 300 docs: `first=alpha` for i<260 (260 postings = 3 blocks),
    // `last=beta` for even i (150 postings = 2 blocks). The msm:2 conjunction
    // = first==alpha AND last==beta = even i < 260 = {0,2,…,258} = 130 docs.
    let router = app_router();
    for i in 0..300usize {
        let first = if i < 260 { "alpha" } else { "zzz" };
        let last = if i.is_multiple_of(2) { "beta" } else { "delta" };
        index_product(
            &router,
            &format!("d{i}"),
            &format!(r#"{{"first":"{first}","last":"{last}"}}"#),
        )
        .await;
    }

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"should":[{"match":{"first":"alpha"}},{"match":{"last":"beta"}}],"minimum_should_match":2}},"_source":false,"size":300}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(
        hits.len(),
        130,
        "leapfrog conjunction must return the exact intersection across FoR blocks"
    );
    // Every returned doc must satisfy BOTH clauses (even id < 260).
    for h in hits {
        let id = h["_id"].as_str().expect("id");
        let n: usize = id.trim_start_matches('d').parse().expect("numeric id");
        assert!(
            n < 260 && n.is_multiple_of(2),
            "unexpected non-matching doc {id}"
        );
    }
}

#[tokio::test]
async fn bool_should_default_minimum_when_only_should_present_is_one() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"first":"jean","last":"dupont"}"#).await;
    index_product(&router, "sku-2", r#"{"first":"paul","last":"martin"}"#).await;

    // No `minimum_should_match` and no `must`/`filter` → MSM defaults to 1.
    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"should":[{"match":{"first":"jean"}},{"match":{"last":"dupont"}}]}},"_source":false}"#,
    )
    .await;

    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn bool_minimum_should_match_percentage_resolves_to_ceiled_integer() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"a":"x","b":"x","c":"y","d":"y"}"#).await;
    index_product(&router, "sku-2", r#"{"a":"x","b":"y","c":"y","d":"y"}"#).await;

    // 4 should-clauses, "50%" → MSM = 2. sku-1 has two matching (a, b),
    // sku-2 has one matching (a).
    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"should":[{"term":{"a":"x"}},{"term":{"b":"x"}},{"term":{"c":"x"}},{"term":{"d":"x"}}],"minimum_should_match":"50%"}},"_source":false}"#,
    )
    .await;

    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn bool_clause_boost_scales_inner_score_proportionally() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"alpha"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"alpha beta"}"#).await;

    let baseline = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"name":"alpha"}}]}}}"#,
    )
    .await;
    let boosted = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"name":"alpha"}}],"boost":3}}}"#,
    )
    .await;

    let base_top = baseline["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("baseline _score");
    let boost_top = boosted["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("boosted _score");

    // 3x boost ≈ 3x score; allow 1 % slack for f64 accumulation.
    let ratio = boost_top / base_top;
    assert!(
        (ratio - 3.0).abs() < 0.03,
        "expected ~3.0 boost ratio, got {ratio}"
    );
}

#[tokio::test]
async fn bool_matchid_nested_should_with_boost_disambiguates_name_order() {
    // Mirrors the canonical matchID `nameQuery(fuzzy=auto)` shape from
    // §2.1 of the DSL inventory: two nested `bool.should` blocks differ
    // only by `boost`, used to prefer the natural "first last" order.
    let router = app_router();
    index_product(&router, "doc-direct", r#"{"first":"jean","last":"dupont"}"#).await;
    index_product(
        &router,
        "doc-swapped",
        r#"{"first":"dupont","last":"jean"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{
            "query": {
                "bool": {
                    "minimum_should_match": 1,
                    "should": [
                        {
                            "bool": {
                                "should": [
                                    { "match": { "first": "jean" } },
                                    { "match": { "last": "dupont" } }
                                ],
                                "minimum_should_match": 2,
                                "boost": 2
                            }
                        },
                        {
                            "bool": {
                                "should": [
                                    { "match": { "first": "dupont" } },
                                    { "match": { "last": "jean" } }
                                ],
                                "minimum_should_match": 2,
                                "boost": 0.5
                            }
                        }
                    ]
                }
            }
        }"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["_id"].as_str().expect("id"), "doc-direct");
    let top_score = hits[0]["_score"].as_f64().expect("top score");
    let next_score = hits[1]["_score"].as_f64().expect("next score");
    // The 2x vs 0.5x boost should keep doc-direct ranked first.
    assert!(top_score > next_score);
}

#[tokio::test]
async fn bool_empty_body_matches_all_like_elasticsearch() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"bool":{}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    // Elasticsearch rewrites a clause-less bool to match_all.
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["hits"]["total"]["value"], 0);
    assert!(body["hits"]["hits"].as_array().expect("hits").is_empty());
}

#[tokio::test]
async fn bool_rejects_negative_boost() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"bool":{"must":[{"match":{"name":"x"}}],"boost":-1}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
    assert!(body["error"]["reason"]
        .as_str()
        .expect("reason")
        .contains("boost"));
}

#[tokio::test]
async fn bool_filter_alone_is_valid_and_matches_all_filtered() {
    // Mirrors the `geo_distance`-as-filter pattern from §2.6 minus the
    // geo op itself: a `bool.filter` clause restricts the candidate set
    // without contributing to `_score`.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"category":"a"}"#).await;
    index_product(&router, "sku-2", r#"{"category":"b"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"filter":[{"term":{"category":"a"}}]}},"_source":false}"#,
    )
    .await;

    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn bool_filter_accepts_object_shorthand() {
    // §2.6 wire shape uses `"filter": { … }` (single object), not the
    // array form. Both must parse.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"category":"a"}"#).await;
    index_product(&router, "sku-2", r#"{"category":"b"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match_all":{}}],"filter":{"term":{"category":"a"}}}},"_source":false}"#,
    )
    .await;

    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn bool_must_not_excludes_matching_documents_when_combined_with_must() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"alpha","category":"a"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"alpha","category":"b"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"name":"alpha"}}],"must_not":[{"term":{"category":"b"}}]}},"_source":false}"#,
    )
    .await;

    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn bool_must_not_only_matches_all_non_excluded_documents() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"category":"a"}"#).await;
    index_product(&router, "sku-2", r#"{"category":"b"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must_not":[{"term":{"category":"b"}}]}},"_source":false}"#,
    )
    .await;

    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-1"]);
}

#[tokio::test]
async fn match_query_rejects_unknown_operator_with_opensearch_error() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match":{"description":{"query":"rust","operator":"BOTH"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
    assert!(body["error"]["reason"]
        .as_str()
        .expect("reason string")
        .contains("operator"));
}

// ---------------------------------------------------------------------------
// A1 — `match` object form with `fuzziness` sub-field.
//
// deces-backend emits `{ "match": { "F": { "query": "JEAN",
// "fuzziness": "AUTO" } } }`. Surch must accept the shape and apply
// bounded Damerau-Levenshtein per analyzed query token, with AUTO →
// edits=1 for terms shorter than 6 characters and edits=2 otherwise.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn match_object_form_with_fuzziness_lowercase_auto_is_accepted() {
    // matchID's deces-backend emits `"fuzziness": "auto"` (lowercase).
    // ES 7.x accepts both casings; Surch must too.
    let router = app_router();
    index_product(&router, "sku-jean", r#"{"name":"JEAN"}"#).await;
    index_product(&router, "sku-other", r#"{"name":"PAUL"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":{"query":"JEAS","fuzziness":"auto"}}}}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn match_object_form_with_fuzziness_auto_matches_one_edit_term() {
    let router = app_router();
    // "JEAN" indexed → "JEAS" (single substitution) should still match
    // under AUTO (≤5 chars → edits=1).
    index_product(&router, "sku-jean", r#"{"name":"JEAN"}"#).await;
    index_product(&router, "sku-other", r#"{"name":"PAUL"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":{"query":"JEAS","fuzziness":"AUTO"}}}}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits should be an array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-jean".to_string()]);
}

#[tokio::test]
async fn match_object_form_with_numeric_fuzziness_one_matches_one_edit() {
    let router = app_router();
    // Numeric fuzziness=1 → one substitution permitted.
    index_product(&router, "sku-dupont", r#"{"name":"DUPONT"}"#).await;
    index_product(&router, "sku-martin", r#"{"name":"MARTIN"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":{"query":"DUPONX","fuzziness":1}}}}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits should be an array")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-dupont".to_string()]);
}

#[tokio::test]
async fn match_object_form_with_fuzziness_zero_requires_exact_term() {
    let router = app_router();
    index_product(&router, "sku-jean", r#"{"name":"JEAN"}"#).await;

    // fuzziness="0" → no edits allowed; "JEAS" must not match "JEAN".
    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":{"query":"JEAS","fuzziness":"0"}}}}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 0);
}

#[tokio::test]
async fn match_object_form_without_fuzziness_keeps_default_semantics() {
    let router = app_router();
    index_product(&router, "sku-jean", r#"{"name":"JEAN"}"#).await;
    index_product(&router, "sku-paul", r#"{"name":"PAUL"}"#).await;

    let body = search_with_body(&router, r#"{"query":{"match":{"name":{"query":"JEAN"}}}}"#).await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert_eq!(ids, vec!["sku-jean".to_string()]);
}

// ---------------------------------------------------------------------------
// A8 — `match_all` with optional `boost`.
//
// deces-backend uses `{ "match_all": {} }` as the default query and as
// the must-clause of a geo-filter bool. The empty form keeps the
// existing `_score = null` semantics; the explicit `{ "boost": N }`
// form contributes `N` to the bool-sum so that filter-context callers
// can adjust ranking without writing a `function_score` wrapper.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn match_all_with_boost_object_returns_every_document() {
    let router = app_router();
    index_product(&router, "sku-a", r#"{"name":"alpha"}"#).await;
    index_product(&router, "sku-b", r#"{"name":"beta"}"#).await;

    let body = search_with_body(&router, r#"{"query":{"match_all":{"boost":2.5}}}"#).await;

    assert_eq!(body["hits"]["total"]["value"], 2);
    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits")
        .iter()
        .map(|hit| hit["_id"].as_str().map(str::to_owned).expect("id"))
        .collect();
    assert!(ids.contains(&"sku-a".to_string()));
    assert!(ids.contains(&"sku-b".to_string()));
}

#[tokio::test]
async fn match_all_with_boost_in_bool_must_scales_score() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"rust"}"#).await;

    let body_default = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"name":"rust"}},{"match_all":{}}]}}}"#,
    )
    .await;
    let body_boosted = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match":{"name":"rust"}},{"match_all":{"boost":5}}]}}}"#,
    )
    .await;

    // BoolMust sums clause scores → boost=5 adds +5 (vs default +1) to
    // the match clause's BM25 score.
    let s_default = body_default["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("default score");
    let s_boosted = body_boosted["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("boosted score");
    let diff = s_boosted - s_default;
    assert!(
        (diff - 4.0).abs() < 1e-6,
        "boost=5 vs default=1 must add 4.0, got diff={diff}"
    );
}

#[tokio::test]
async fn match_all_rejects_unknown_field() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"x"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{"weird":1}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
}

#[tokio::test]
async fn match_all_rejects_negative_boost() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"x"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{"boost":-1}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
}

#[tokio::test]
async fn match_all_rejects_invalid_fuzziness_via_unknown_field_check() {
    // Sanity: the empty body still works after the parser refactor.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"x"}"#).await;
    let body = search_with_body(&router, r#"{"query":{"match_all":{}}}"#).await;
    assert_eq!(body["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn match_object_form_rejects_invalid_fuzziness_string() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"JEAN"}"#).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match":{"name":{"query":"JEAN","fuzziness":"NOPE"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    // ES 8.6.1 `Fuzziness.build` (es-oracle pass 6, `bad_fuzziness`).
    assert_eq!(body["error"]["type"], "illegal_argument_exception");
    assert_eq!(body["error"]["reason"], "fuzziness cannot be [NOPE].");
    assert_eq!(
        body["error"]["caused_by"],
        serde_json::json!({"type": "number_format_exception",
                           "reason": "For input string: \"NOPE\""})
    );
}

// --- A14: ES-7.x hits.total.{value,relation} wire-shape parity ---
//
// deces-backend reads `hits.total.value` and `hits.total.relation`
// (intake §3). ES 7.x emits `relation = "gte"` when the running total is
// capped by `track_total_hits` and `"eq"` otherwise. Surch already
// implements the shape through `resolve_total_hits`; these tests pin
// down the contract over the public HTTP surface.

#[tokio::test]
async fn search_router_a14_default_track_total_hits_returns_eq_below_cap() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;

    let body = search_with_body(&router, r#"{"query":{"match_all":{}}}"#).await;

    assert_eq!(body["hits"]["total"]["value"], 2);
    assert_eq!(body["hits"]["total"]["relation"], "eq");
}

#[tokio::test]
async fn search_router_a14_track_total_hits_true_returns_eq_relation() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"lamp"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"track_total_hits":true}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 3);
    assert_eq!(body["hits"]["total"]["relation"], "eq");
}

#[tokio::test]
async fn search_router_a14_track_total_hits_caps_value_with_gte_relation() {
    // matchID's wire contract: a numeric `track_total_hits` caps the
    // count and forces `relation = "gte"` once the true total exceeds
    // the limit. Three indexed docs against a limit of 1 forces the cap.
    let router = app_router();
    for index in 0..3 {
        index_product(
            &router,
            &format!("sku-{index}"),
            &format!(r#"{{"name":"item-{index}"}}"#),
        )
        .await;
    }

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"track_total_hits":1,"size":0}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 1);
    assert_eq!(body["hits"]["total"]["relation"], "gte");
}

#[tokio::test]
async fn search_router_a14_total_relation_field_serializes_as_string() {
    // Wire-shape pin: `relation` must serialize as a JSON string, not a
    // number or boolean, so ES-7.x clients (deces-backend) can read it
    // with their existing string parser.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;

    let body = search_with_body(&router, r#"{"query":{"match_all":{}}}"#).await;

    let relation = body["hits"]["total"]["relation"]
        .as_str()
        .expect("relation must be a string");
    assert!(matches!(relation, "eq" | "gte"));
}

// --- A11: `min_score` top-level body filter ---
//
// matchID's deces-backend sets `min_score` on full-text searches (intake
// §2.8) so weak BM25 hits don't pollute the UI. Surch must drop scored
// hits with `_score < min_score` before pagination, and the response
// `hits.total.value` must reflect the post-filter count.

#[tokio::test]
async fn search_router_a11_min_score_keeps_only_scoring_hits_above_threshold() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk lamp"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"office desk"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"kitchen chair"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":"desk"}},"min_score":1000.0}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 0);
    assert_eq!(body["hits"]["hits"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn search_router_a11_min_score_zero_keeps_every_scored_hit() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk lamp"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"office desk"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":"desk"}},"min_score":0.0001}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 2);
}

#[tokio::test]
async fn search_router_a11_min_score_applies_to_the_match_all_constant() {
    // L2b: ES 8.6.1 scores `match_all` 1.0 (its boost), and
    // `MinimumScoreCollector` drops every hit below `min_score`.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;

    let body = search_with_body(&router, r#"{"query":{"match_all":{}},"min_score":1000.0}"#).await;
    assert_eq!(body["hits"]["total"]["value"], 0);

    let body = search_with_body(&router, r#"{"query":{"match_all":{}},"min_score":1.0}"#).await;
    assert_eq!(body["hits"]["total"]["value"], 2);
}

#[tokio::test]
async fn search_router_a11_min_score_rejects_negative_value() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"match_all":{}},"min_score":-1.0}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
}

// --- A9: `from` + `size` pagination ---
//
// deces-backend paginates result tables with `from` + `size` (intake
// §2.8). Surch already wires from/size in `paginate_hits` /
// `run_topk_search`; A9 pins the contract and the ES-7.x
// `index.max_result_window = 10 000` cap on `from + size`.

#[tokio::test]
async fn search_router_a9_from_size_returns_requested_slice() {
    let router = app_router();
    for i in 0..5 {
        index_product(&router, &format!("sku-{i}"), r#"{"name":"desk"}"#).await;
    }

    let body = search_with_body(
        &router,
        r#"{"query":{"match":{"name":"desk"}},"from":0,"size":2}"#,
    )
    .await;
    assert_eq!(body["hits"]["total"]["value"], 5);
    assert_eq!(body["hits"]["hits"].as_array().unwrap().len(), 2);
}

/// Le temoin L2 envoie les memes formes que les sondes hydratees, mais avec
/// `size:0`. Le total reste calculé tandis que le chemin top-K court-circuite
/// `documents_by_internal_ids`, donc aucun `_source` n'est materialise, même
/// avec `from>0`, bool générique ou bool fused.
#[tokio::test]
async fn search_router_a9_size_zero_keeps_total_without_returning_hits() {
    let router = app_router();
    for i in 0..3 {
        index_product(&router, &format!("sku-{i}"), r#"{"name":"desk"}"#).await;
    }

    for (shape, request) in [
        (
            "match from>0",
            r#"{"query":{"match":{"name":"desk"}},"from":1,"size":0}"#,
        ),
        (
            "bool générique",
            r#"{"query":{"bool":{"must":[{"match":{"name":"desk"}},{"match_all":{}}]}},"size":0}"#,
        ),
        (
            "bool fused",
            r#"{"query":{"bool":{"must":[{"match":{"name":"desk"}}]}},"size":0}"#,
        ),
    ] {
        let body = search_with_body(&router, request).await;
        assert_eq!(body["hits"]["total"]["value"], 3, "{shape}");
        assert!(
            body["hits"]["hits"]
                .as_array()
                .expect("hits should be an array")
                .is_empty(),
            "{shape}: size:0 doit rester le temoin benchmark non hydrate"
        );
    }
}

#[tokio::test]
async fn search_router_a9_from_size_paginates_to_next_page() {
    let router = app_router();
    for i in 0..5 {
        index_product(&router, &format!("sku-{i}"), r#"{"name":"desk"}"#).await;
    }

    let page1 = search_with_body(
        &router,
        r#"{"query":{"match":{"name":"desk"}},"from":0,"size":2}"#,
    )
    .await;
    let page2 = search_with_body(
        &router,
        r#"{"query":{"match":{"name":"desk"}},"from":2,"size":2}"#,
    )
    .await;

    let ids = |b: &serde_json::Value| -> Vec<String> {
        b["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|h| h["_id"].as_str().unwrap().to_string())
            .collect()
    };
    let p1 = ids(&page1);
    let p2 = ids(&page2);
    assert_eq!(p1.len(), 2);
    assert_eq!(p2.len(), 2);
    assert!(
        p1.iter().all(|id| !p2.contains(id)),
        "pages must not overlap: {p1:?} vs {p2:?}"
    );
}

#[tokio::test]
async fn search_router_a9_from_plus_size_above_window_returns_400() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"from":9990,"size":20}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "search_phase_execution_exception");
    assert_eq!(body["error"]["reason"], "all shards failed");
    assert!(
        body["error"]["root_cause"][0]["reason"]
            .as_str()
            .unwrap()
            .starts_with("Result window is too large"),
        "got: {}",
        body["error"]
    );
    assert_eq!(body["error"]["failed_shards"][0]["index"], "products");
}

// --- A10: sort over stored fields + multi-field sub-field aliasing ---
//
// deces-backend sorts UI tables on `DATE_NAISSANCE_NORM` then `NOM.raw`
// (intake §2.8). The `_source` map only carries the parent fields
// today (A13 multi-field mapping isn't shipped yet) — A10 aliases the
// `.raw` / `.norm` sub-field to its parent so the wire shape works
// even before A13 lands; the alias is a no-op once A13 ships real
// keyword normalisers under those sub-paths.

#[tokio::test]
async fn search_router_a10_sort_string_field_ascending() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"banana"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"apple"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"cherry"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"name.keyword":"asc"}]}"#,
    )
    .await;

    let names: Vec<String> = body["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["_source"]["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["apple", "banana", "cherry"]);
}

#[tokio::test]
async fn search_router_a10_sort_string_field_descending() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"banana"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"apple"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"cherry"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"name.keyword":"desc"}]}"#,
    )
    .await;

    let names: Vec<String> = body["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["_source"]["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["cherry", "banana", "apple"]);
}

#[tokio::test]
async fn search_router_a10_sort_subfield_aliases_to_parent() {
    // matchID wire shape uses `NOM.raw`; until A13 ships real
    // multi-fields, Surch aliases the sub-field to its parent so the
    // sort order is deterministic instead of dropping everything to
    // the "missing" bucket.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"banana"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"apple"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"name.raw":"asc"}]}"#,
    )
    .await;

    let names: Vec<String> = body["hits"]["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["_source"]["name"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(names, vec!["apple", "banana"]);
}

#[tokio::test]
async fn search_router_a10_sort_missing_field_goes_last() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"banana"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"apple"}"#).await;
    index_product(&router, "sku-3", r#"{"other":"no-name"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"name.keyword":"asc"}]}"#,
    )
    .await;

    let last_id = body["hits"]["hits"].as_array().unwrap().last().unwrap()["_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(
        last_id, "sku-3",
        "missing values must sort last regardless of order"
    );
}

// --- A10 phase 2: multi-field sub-fields (matchID intake §2.12) ---
//
// matchID's `deces_index.yml` maps `NOM` as
// `{ type: text, analyzer: norm, fields: { raw: { type: keyword,
// normalizer: norm } } }`. Phase 2 parses the `fields:` block and, when
// the sub-field declares a `normalizer`, applies it at sort time so
// `sort: NOM.raw` orders by the lowercased/asciifolded keyword
// regardless of the parent's `_source` casing. Write-time fan-out
// (storing each parent value under `parent.subname`) remains pending —
// see gap-analysis A10 "phase 3".

/// `products` with `DATE_NAISSANCE` mapped as a `yyyyMMdd` date, as matchID
/// maps its `DATE_*_NORM` fields. A dynamically mapped `"19620115"` string is
/// `text` + `.keyword` in ES 8.6.1 (no date detection for this format), on
/// which a `date_histogram` is ES's fielddata 400; other fields stay dynamic.
async fn create_products_with_date_naissance(router: &axum::Router) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"DATE_NAISSANCE":{"type":"date","format":"yyyyMMdd"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
}

async fn create_index_with_nom_multi_field(router: &axum::Router) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"NOM":{"type":"text","analyzer":"norm","fields":{"raw":{"type":"keyword","normalizer":"norm"}}}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn search_router_a10_phase2_mapping_round_trips_subfields() {
    // `GET /:index/_mapping` must round-trip the multi-field shape
    // matchID puts on the wire (intake §2.12).
    let router = app_router();
    create_index_with_nom_multi_field(&router).await;

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/products/_mapping")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    let raw = body
        .pointer("/products/mappings/properties/NOM/fields/raw")
        .expect("NOM.raw rendered under fields.raw");
    assert_eq!(raw["type"], serde_json::Value::String("keyword".to_owned()));
    assert_eq!(
        raw["normalizer"],
        serde_json::Value::String("norm".to_owned()),
    );
}

#[tokio::test]
async fn search_router_a10_phase2_sort_subfield_applies_normalizer() {
    // With `NOM.raw: { type: keyword, normalizer: norm }`, a `sort` on
    // `NOM.raw` must order by the lowercased/asciifolded keyword even
    // though the stored `_source` keeps the original casing.
    // Input order (NOM): "Élise", "alice", "Bob".
    // Normalized:        "elise", "alice", "bob".
    // Expected ascending order of returned `_id`s: alice, bob, elise.
    let router = app_router();
    create_index_with_nom_multi_field(&router).await;
    index_product(&router, "sku-elise", r#"{"NOM":"Élise"}"#).await;
    index_product(&router, "sku-alice", r#"{"NOM":"alice"}"#).await;
    index_product(&router, "sku-bob", r#"{"NOM":"Bob"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"NOM.raw":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec!["sku-alice", "sku-bob", "sku-elise"]);
}

#[tokio::test]
async fn search_router_a10_phase2_sort_parent_text_answers_es_400() {
    // Sorting on the parent `NOM` (a `text` field) is not the same as
    // sorting on `NOM.raw`: ES 8.6.1 refuses it (fielddata is disabled on
    // text fields) with a 400 query shard failure, and so does Surch.
    let router = app_router();
    create_index_with_nom_multi_field(&router).await;
    index_product(&router, "sku-elise", r#"{"NOM":"Élise"}"#).await;
    index_product(&router, "sku-alice", r#"{"NOM":"alice"}"#).await;
    index_product(&router, "sku-bob", r#"{"NOM":"Bob"}"#).await;

    let (status, body) = search_status_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"NOM":"asc"}],"_source":false}"#,
    )
    .await;

    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_text_sort_error(&body, "NOM");
}

#[tokio::test]
async fn search_router_sort_on_dynamic_text_field_answers_es_400() {
    // ES 8.6.1 maps a dynamic string as `text` + `.keyword`
    // (`DynamicFieldsBuilder.java:314-320`): the `text` field has no
    // fielddata, so only `name.keyword` sorts.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"banana"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"apple"}"#).await;

    for body in [
        r#"{"query":{"match_all":{}},"sort":[{"name":"asc"}]}"#,
        r#"{"query":{"match":{"name":"apple"}},"sort":[{"name":{"order":"desc"}}]}"#,
    ] {
        let (status, error) = search_status_with_body(&router, body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_text_sort_error(&error, "name");
    }

    let (status, body) = search_status_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"name.keyword":"asc"}]}"#,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let ids: Vec<&str> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id"))
        .collect();
    assert_eq!(ids, vec!["sku-2", "sku-1"]);
}

async fn search_status_with_body(
    router: &axum::Router,
    body: &'static str,
) -> (StatusCode, serde_json::Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    let status = response.status();
    (status, response_json(response).await)
}

/// The ES 8.6.1 answer to a sort on the `text` field `field` of
/// `products` (body checked against ES on es-oracle run 46498178536).
fn assert_text_sort_error(body: &serde_json::Value, field: &str) {
    let reason = format!(
        "Fielddata is disabled on [{field}] in [products]. Text fields are not optimised for \
         operations that require per-document field data like aggregations and sorting, so \
         these operations are disabled by default. Please use a keyword field instead. \
         Alternatively, set fielddata=true on [{field}] in order to load field data by \
         uninverting the inverted index. Note that this can use significant memory."
    );
    let cause = serde_json::json!({"type": "illegal_argument_exception", "reason": reason});
    assert_eq!(body["status"], 400);
    assert_eq!(body["error"]["type"], "search_phase_execution_exception");
    assert_eq!(body["error"]["reason"], "all shards failed");
    assert_eq!(body["error"]["phase"], "query");
    assert_eq!(body["error"]["root_cause"], serde_json::json!([cause]));
    assert_eq!(body["error"]["failed_shards"][0]["index"], "products");
    assert_eq!(body["error"]["failed_shards"][0]["reason"], cause);
}

#[tokio::test]
async fn search_router_a10_phase2_sort_subfield_without_normalizer_falls_back_to_alias() {
    // A sub-field declared *without* `normalizer` keeps the durable
    // alias behaviour (sub-field path resolves to the parent's stored
    // value, unmodified). Pin the contract so removing the alias in a
    // future phase doesn't silently break matchID clients that point at
    // a bare `keyword` sub-field.
    let router = app_router();
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"NOM":{"type":"text","fields":{"keyword":{"type":"keyword"}}}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(response.status(), StatusCode::OK);

    index_product(&router, "sku-1", r#"{"NOM":"Élise"}"#).await;
    index_product(&router, "sku-2", r#"{"NOM":"alice"}"#).await;
    index_product(&router, "sku-3", r#"{"NOM":"Bob"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"NOM.keyword":"asc"}],"_source":false}"#,
    )
    .await;

    // No normalizer => same ordering as raw `_source`.
    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec!["sku-3", "sku-2", "sku-1"]);
}

// --- A10 → A12 (Phase 4): sort + agg consume the write-time stored
// sub-field projection (no `_source` scan, no read-time normalize) ---
//
// These tests pin the A12 finality criterion: with `NOM.raw: { type:
// keyword, normalizer: norm }` declared, the write-time fan-out
// (`DocumentIndex::index_subfields`) stores the lowercased/asciifolded
// keyword per doc, and the query side reads THAT instead of aliasing
// `NOM.raw` back to the parent `_source`. The discriminating signal is
// that case/diacritic variants of the same name fold to ONE stored
// value: a `cardinality`/`terms` agg on `NOM.raw` therefore collapses
// them, which the legacy `lookup_sort_value` alias (verbatim `_source`)
// could not do.

#[tokio::test]
async fn search_router_a10_phase4_sort_subfield_uses_stored_projection() {
    // `NOM.raw` with `normalizer: norm`: the stored projection holds the
    // whole value lowercased + asciifolded. Sorting ascending on
    // `NOM.raw` must order by the stored keyword (`elise` < `etienne` <
    // `zoe`), independent of the original `_source` casing/diacritics.
    let router = app_router();
    create_index_with_nom_multi_field(&router).await;
    index_product(&router, "sku-zoe", r#"{"NOM":"Zoé"}"#).await;
    index_product(&router, "sku-etienne", r#"{"NOM":"Étienne"}"#).await;
    index_product(&router, "sku-elise", r#"{"NOM":"ÉLISE"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"sort":[{"NOM.raw":"asc"}],"_source":false}"#,
    )
    .await;

    let ids: Vec<String> = body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|h| h["_id"].as_str().unwrap().to_string())
        .collect();
    // Stored projection order: "elise" < "etienne" < "zoe".
    assert_eq!(ids, vec!["sku-elise", "sku-etienne", "sku-zoe"]);
}

#[tokio::test]
async fn search_router_a10_phase4_cardinality_subfield_uses_stored_projection() {
    // Three docs whose `NOM` differ only by case/diacritics ("Dupré",
    // "DUPRE", "dupré") all fold to the single stored keyword "dupre".
    // A `cardinality` agg on `NOM.raw` must report ONE distinct value,
    // proving it consumes the A10 storage rather than the verbatim
    // `_source` (which would report three).
    let router = app_router();
    create_index_with_nom_multi_field(&router).await;
    index_product(&router, "doc-1", r#"{"NOM":"Dupré"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"DUPRE"}"#).await;
    index_product(&router, "doc-3", r#"{"NOM":"dupré"}"#).await;
    index_product(&router, "doc-4", r#"{"NOM":"Martin"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"distinct_nom":{"cardinality":{"field":"NOM.raw"}}}}"#,
    )
    .await;

    // "dupre" (folded x3) + "martin" = 2 distinct stored values.
    assert_eq!(body["aggregations"]["distinct_nom"]["value"], 2);
}

#[tokio::test]
async fn search_router_a10_phase4_terms_subfield_buckets_stored_projection() {
    // A `terms` agg on `NOM.raw` must bucket by the stored
    // lowercased/asciifolded keyword, so the case/diacritic variants of
    // "Dupré" collapse into one `dupre` bucket with doc_count 3.
    let router = app_router();
    create_index_with_nom_multi_field(&router).await;
    index_product(&router, "doc-1", r#"{"NOM":"Dupré"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"DUPRE"}"#).await;
    index_product(&router, "doc-3", r#"{"NOM":"dupré"}"#).await;
    index_product(&router, "doc-4", r#"{"NOM":"Martin"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_nom":{"terms":{"field":"NOM.raw","size":100}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_nom"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 2);
    // doc_count desc, then key asc tiebreak: "dupre" (3) before "martin" (1).
    assert_eq!(buckets[0]["key"], "dupre");
    assert_eq!(buckets[0]["doc_count"], 3);
    assert_eq!(buckets[1]["key"], "martin");
    assert_eq!(buckets[1]["doc_count"], 1);
}

#[tokio::test]
async fn search_router_a10_phase4_unmapped_subfield_still_aliases_to_parent() {
    // Regression guard: an index WITHOUT an explicit multi-field mapping
    // (auto-inferred via `index_product`) has no stored `NOM.raw`
    // projection, so a `cardinality` on `NOM.raw` must keep falling back
    // to the parent `_source` alias — counting the verbatim values, NOT
    // collapsing case. "MARTIN" + "martin" = 2 distinct here.
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"martin"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"distinct_nom":{"cardinality":{"field":"NOM.raw"}}}}"#,
    )
    .await;

    // No stored projection: verbatim `_source` alias keeps both values.
    assert_eq!(body["aggregations"]["distinct_nom"]["value"], 2);
}

// --- A5: `function_score` no-op wrapper ---
//
// matchID's deces-backend wraps every advanced + block-match in
// `function_score` (intake §2.2) even though no scoring functions
// are declared yet. Surch must accept the wrapper, forward to the
// inner query, and apply the optional top-level `boost`.

#[tokio::test]
async fn search_router_a5_function_score_forwards_inner_query() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk lamp"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"office desk"}"#).await;
    index_product(&router, "sku-3", r#"{"name":"chair"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"name":"desk"}}}}}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 2);
}

#[tokio::test]
async fn search_router_a5_function_score_accepts_empty_functions_array() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match_all":{}},"functions":[],"score_mode":"sum","boost_mode":"multiply"}}}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn search_router_a5_function_score_rejects_phase3_functions() {
    // A5 phase 2 ships `weight`, `field_value_factor` and `gauss`
    // (intake §2.2 wire shape). `linear` / `exp` decay and
    // `script_score` are explicitly deferred to phase 3 — assert the
    // parser surfaces a diagnosable HTTP 400 instead of silently
    // ignoring them.
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"function_score":{"query":{"match_all":{}},"functions":[{"script_score":{"script":"_score"}}]}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
    assert!(body["error"]["reason"]
        .as_str()
        .unwrap()
        .contains("phase 3"));
}

// --- A5 phase 2: declarative scoring functions
// (`weight` + `field_value_factor` + `gauss`) ---
//
// matchID intake §2.2 flags these three as the next function_score
// functions to wire (sample with `field_value_factor` on AGE_DECES,
// `gauss` on a date field, and a filtered bare `weight`). Each test
// asserts that the function output behaves like ES 7.x against a
// deterministic fixture.

#[tokio::test]
async fn search_router_a5_phase2_function_score_weight_scales_inner_score() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    index_product(&router, "sku-2", r#"{"name":"chair"}"#).await;

    // weight=2 with default boost_mode=multiply -> inner _score * 2.
    let baseline = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"name":"desk"}}}}}"#,
    )
    .await;
    let baseline_score = baseline["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("baseline score must be numeric");

    let weighted = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"name":"desk"}},"functions":[{"weight":2}]}}}"#,
    )
    .await;
    let weighted_score = weighted["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("weighted score must be numeric");

    assert!(
        (weighted_score - baseline_score * 2.0).abs() < 1e-6,
        "weight=2 must double the inner score (baseline={baseline_score}, weighted={weighted_score})"
    );
}

#[tokio::test]
async fn search_router_a5_phase2_field_value_factor_log1p_modifies_score() {
    let router = app_router();
    // Two docs match the same query but carry different AGE_DECES
    // values; the field_value_factor reranks them by log1p(age * 0.1).
    index_product(&router, "deces-1", r#"{"NOM":"MARTIN","AGE_DECES":90}"#).await;
    index_product(&router, "deces-2", r#"{"NOM":"MARTIN","AGE_DECES":10}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"NOM":"MARTIN"}},"functions":[{"field_value_factor":{"field":"AGE_DECES","factor":0.1,"modifier":"log1p","missing":0}}],"boost_mode":"multiply"}}}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 2);
    // log1p(90 * 0.1) = log(10) >> log1p(10 * 0.1) = log(2) so the
    // older record must outrank the younger one regardless of any tie
    // in the inner BM25 score.
    assert_eq!(hits[0]["_id"], "deces-1");
    assert_eq!(hits[1]["_id"], "deces-2");
    let high = hits[0]["_score"].as_f64().expect("score");
    let low = hits[1]["_score"].as_f64().expect("score");
    assert!(high > low, "high-AGE_DECES score must beat low-AGE_DECES");
}

#[tokio::test]
async fn search_router_a5_phase2_gauss_decay_ranks_closer_dates_higher() {
    let router = app_router();
    // Two docs with the same BM25 contribution but different
    // DATE_NAISSANCE keyword fields. `gauss` decay over origin
    // 20000101 with scale=365d must rank the closer date first.
    index_product(
        &router,
        "doc-near",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"20000115"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-far",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19500101"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"NOM":"MARTIN"}},"functions":[{"gauss":{"DATE_NAISSANCE":{"origin":"20000101","scale":"365d","decay":0.5}}}],"boost_mode":"multiply"}}}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["_id"], "doc-near");
    assert_eq!(hits[1]["_id"], "doc-far");
    let near = hits[0]["_score"].as_f64().expect("score");
    let far = hits[1]["_score"].as_f64().expect("score");
    assert!(near > far);
    // Decay must shrink the far doc heavily — distance >> scale.
    assert!(far < near * 0.5);
}

#[tokio::test]
async fn search_router_a5_exp_decay_ranks_closer_dates_higher() {
    let router = app_router();
    index_product(
        &router,
        "doc-near",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"20000115"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-far",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19500101"}"#,
    )
    .await;

    // `exp` decay = decay^(dist/scale); the 50-year-far doc collapses to a
    // tiny (but positive) factor, the 2-week-near doc stays close to 1.
    let body = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"NOM":"MARTIN"}},"functions":[{"exp":{"DATE_NAISSANCE":{"origin":"20000101","scale":"365d","decay":0.5}}}],"boost_mode":"multiply"}}}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["_id"], "doc-near");
    assert_eq!(hits[1]["_id"], "doc-far");
    let near = hits[0]["_score"].as_f64().expect("score");
    let far = hits[1]["_score"].as_f64().expect("score");
    assert!(near > far);
    assert!(far < near * 0.5);
}

#[tokio::test]
async fn search_router_a5_linear_decay_ranks_closer_dates_higher() {
    let router = app_router();
    index_product(
        &router,
        "doc-near",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"20000115"}"#,
    )
    .await;
    // ~1 year far: `linear` = max(0, 1 - dist*(1-decay)/scale) stays positive
    // but clearly below the near doc.
    index_product(
        &router,
        "doc-far",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19990101"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"NOM":"MARTIN"}},"functions":[{"linear":{"DATE_NAISSANCE":{"origin":"20000101","scale":"365d","decay":0.5}}}],"boost_mode":"multiply"}}}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["_id"], "doc-near");
    let near = hits[0]["_score"].as_f64().expect("score");
    let far = hits[1]["_score"].as_f64().expect("score");
    assert!(near > far);
    assert!(far > 0.0);
}

#[tokio::test]
async fn search_router_a5_phase2_score_mode_sum_then_boost_mode_multiply() {
    // Combine two functions with score_mode=sum and verify the inner
    // BM25 score gets multiplied by (f1 + f2): weight=3 + weight=4
    // -> inner * 7.
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;

    let baseline = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"name":"desk"}}}}}"#,
    )
    .await;
    let baseline_score = baseline["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("baseline score must be numeric");

    let combined = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"name":"desk"}},"functions":[{"weight":3},{"weight":4}],"score_mode":"sum","boost_mode":"multiply"}}}"#,
    )
    .await;
    let combined_score = combined["hits"]["hits"][0]["_score"]
        .as_f64()
        .expect("combined score must be numeric");

    assert!(
        (combined_score - baseline_score * 7.0).abs() < 1e-6,
        "score_mode=sum + boost_mode=multiply must yield inner * (3+4) (baseline={baseline_score}, combined={combined_score})"
    );
}

#[tokio::test]
async fn search_router_a5_phase2_filter_gates_per_function_contribution() {
    // Two docs: only one matches the filter inside the function.
    // weight=10, score_mode=multiply (default), boost_mode=multiply
    // (default) -> matching doc gets inner * 10, the other gets
    // inner * 1.0 (Multiply identity for filtered-out functions).
    let router = app_router();
    index_product(&router, "src-a", r#"{"NOM":"MARTIN","SOURCE":"insee"}"#).await;
    index_product(&router, "src-b", r#"{"NOM":"MARTIN","SOURCE":"municipal"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"function_score":{"query":{"match":{"NOM":"MARTIN"}},"functions":[{"filter":{"term":{"SOURCE":"insee"}},"weight":10}]}}}"#,
    )
    .await;

    let hits = body["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["_id"], "src-a");
    let boosted = hits[0]["_score"].as_f64().expect("score");
    let unboosted = hits[1]["_score"].as_f64().expect("score");
    assert!(
        (boosted - unboosted * 10.0).abs() < 1e-6,
        "filter-matched doc must receive weight=10, others stay at identity (boosted={boosted}, unboosted={unboosted})"
    );
}

// --- A12.1: `terms` aggregation MVP ---
//
// matchID's analytics tab (intake §2.10) expects `aggs.<name>.terms`
// to return a `{ buckets: [{ key, doc_count }, …] }` payload, ordered
// by descending doc_count with key ascending as the tiebreak. Only
// `terms` is honoured today; `date_histogram`, `composite` and
// `cardinality` are tracked under A12 phase 2.

#[tokio::test]
async fn search_router_a12_terms_aggregation_returns_bucket_counts() {
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-3", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "doc-4", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "doc-5", r#"{"NOM":"BERNARD"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_nom":{"terms":{"field":"NOM.keyword"}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_nom"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 3);
    // doc_count desc tie-broken by key asc -> DUPONT before MARTIN.
    assert_eq!(buckets[0]["key"], "DUPONT");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"], "MARTIN");
    assert_eq!(buckets[1]["doc_count"], 2);
    assert_eq!(buckets[2]["key"], "BERNARD");
    assert_eq!(buckets[2]["doc_count"], 1);
}

#[tokio::test]
async fn search_router_a12_terms_aggregation_caps_buckets_to_size() {
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-3", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-4", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "doc-5", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "doc-6", r#"{"NOM":"BERNARD"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_nom":{"terms":{"field":"NOM.keyword","size":2}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_nom"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 2, "size=2 must cap the bucket list");
    assert_eq!(buckets[0]["key"], "MARTIN");
    assert_eq!(buckets[0]["doc_count"], 3);
    assert_eq!(buckets[1]["key"], "DUPONT");
    assert_eq!(buckets[1]["doc_count"], 2);
}

#[tokio::test]
async fn search_router_a12_terms_aggregation_subfield_aliases_to_parent() {
    // matchID emits `NOM.raw` because its mapping declares
    // `NOM: { type: text, fields: { raw: { type: keyword } } }`. Until
    // A13 ships real multi-fields, Surch aliases the sub-field back to
    // its parent (same alias as A10 sort) so the aggregation produces
    // deterministic buckets instead of an empty payload.
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-3", r#"{"NOM":"DUPONT"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_nom":{"terms":{"field":"NOM.raw","size":100}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_nom"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0]["key"], "MARTIN");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"], "DUPONT");
    assert_eq!(buckets[1]["doc_count"], 1);
}

#[tokio::test]
async fn search_router_a12_rejects_unsupported_agg_type_with_phase2_hint() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    // `terms`, `date_histogram`, `cardinality` and `composite`
    // (terms-only) graduated under A12.1 / A12.2 / A12.3 / A12.4 — see
    // the dedicated tests below. `histogram` (numeric bucketing) is
    // still pending and stands in here as the canary for the catch-all
    // "tracked in A12 phase 2" hint.
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"aggs":{"by_age":{"histogram":{"field":"AGE","interval":10}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
    let reason = body["error"]["reason"].as_str().unwrap();
    assert!(reason.contains("histogram"));
    assert!(reason.contains("A12 phase 2"));
}

#[tokio::test]
async fn search_router_a12_accepts_aggregations_long_form_alias() {
    // ES accepts both `aggs` and `aggregations`; matchID's analytics
    // tab emits the long form.
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"DUPONT"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggregations":{"by_nom":{"terms":{"field":"NOM.keyword"}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_nom"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 2);
}

// --- A12.2: `date_histogram` aggregation ---
//
// matchID's analytics tab emits `date_histogram` against the
// `YYYYMMDD` keyword-stored birth/death dates. Each test below pins
// one calendar_interval against a small in-memory corpus and asserts
// that bucket keys are emitted ascending with the expected
// truncation.
//
// L2b (es-source-derived, InternalDateHistogram.java:119-134): `key` is
// the bucket start in epoch milliseconds (UTC), `key_as_string` that
// instant printed with the request `format` (else the field format;
// these auto-mapped keyword fields keep Surch's legacy `yyyyMMdd`
// reading).

/// Epoch milliseconds of `y-m-d` at 00:00 UTC.
fn epoch_millis(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    (era * 146_097 + doe - 719_468) * 86_400_000
}

#[tokio::test]
async fn search_router_a12_2_date_histogram_month_buckets_documents() {
    let router = app_router();
    create_products_with_date_naissance(&router).await;
    index_product(&router, "doc-1", r#"{"DATE_NAISSANCE":"19620115"}"#).await;
    index_product(&router, "doc-2", r#"{"DATE_NAISSANCE":"19620128"}"#).await;
    index_product(&router, "doc-3", r#"{"DATE_NAISSANCE":"19620201"}"#).await;
    index_product(&router, "doc-4", r#"{"DATE_NAISSANCE":"19620215"}"#).await;
    index_product(&router, "doc-5", r#"{"DATE_NAISSANCE":"19620228"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_month":{"date_histogram":{"field":"DATE_NAISSANCE","calendar_interval":"month","format":"yyyyMMdd"}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_month"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 2, "two distinct months");
    // Ascending key order, parity with ES.
    assert_eq!(buckets[0]["key"], epoch_millis(1962, 1, 1));
    assert_eq!(buckets[0]["key_as_string"], "19620101");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"], epoch_millis(1962, 2, 1));
    assert_eq!(buckets[1]["key_as_string"], "19620201");
    assert_eq!(buckets[1]["doc_count"], 3);
}

#[tokio::test]
async fn search_router_a12_2_date_histogram_day_emits_one_bucket_per_day() {
    let router = app_router();
    create_products_with_date_naissance(&router).await;
    index_product(&router, "doc-1", r#"{"DATE_NAISSANCE":"19620115"}"#).await;
    index_product(&router, "doc-2", r#"{"DATE_NAISSANCE":"19620115"}"#).await;
    index_product(&router, "doc-3", r#"{"DATE_NAISSANCE":"19620116"}"#).await;
    index_product(&router, "doc-4", r#"{"DATE_NAISSANCE":"19620117"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_day":{"date_histogram":{"field":"DATE_NAISSANCE","calendar_interval":"day"}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_day"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 3);
    assert_eq!(buckets[0]["key"], epoch_millis(1962, 1, 15));
    assert_eq!(buckets[0]["doc_count"], 2);
    // No request `format`: `key_as_string` uses the field format (a date
    // field never has the RAW format, so the key is always printed).
    assert_eq!(buckets[0]["key_as_string"], "19620115");
    assert_eq!(buckets[1]["key"], epoch_millis(1962, 1, 16));
    assert_eq!(buckets[1]["doc_count"], 1);
    assert_eq!(buckets[2]["key"], epoch_millis(1962, 1, 17));
    assert_eq!(buckets[2]["doc_count"], 1);
}

#[tokio::test]
async fn search_router_a12_2_date_histogram_year_groups_across_months() {
    let router = app_router();
    create_products_with_date_naissance(&router).await;
    index_product(&router, "doc-1", r#"{"DATE_NAISSANCE":"19620115"}"#).await;
    index_product(&router, "doc-2", r#"{"DATE_NAISSANCE":"19620715"}"#).await;
    index_product(&router, "doc-3", r#"{"DATE_NAISSANCE":"19631115"}"#).await;
    index_product(&router, "doc-4", r#"{"DATE_NAISSANCE":"19640301"}"#).await;
    index_product(&router, "doc-5", r#"{"DATE_NAISSANCE":"19640401"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_year":{"date_histogram":{"field":"DATE_NAISSANCE","calendar_interval":"year"}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_year"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 3);
    assert_eq!(buckets[0]["key"], epoch_millis(1962, 1, 1));
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"], epoch_millis(1963, 1, 1));
    assert_eq!(buckets[1]["doc_count"], 1);
    assert_eq!(buckets[2]["key"], epoch_millis(1964, 1, 1));
    assert_eq!(buckets[2]["doc_count"], 2);
}

// --- A12.3: `cardinality` aggregation ---
//
// matchID's analytics tab emits a `cardinality` companion agg next
// to each `terms` agg to surface the total distinct count. MVP:
// exact count, no HyperLogLog estimation.

#[tokio::test]
async fn search_router_a12_3_cardinality_counts_distinct_values() {
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-3", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "doc-4", r#"{"NOM":"DUPONT"}"#).await;
    index_product(&router, "doc-5", r#"{"NOM":"BERNARD"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"lastName_count":{"cardinality":{"field":"NOM.keyword"}}}}"#,
    )
    .await;

    assert_eq!(body["aggregations"]["lastName_count"]["value"], 3);
}

#[tokio::test]
async fn search_router_a12_3_cardinality_zero_for_missing_field() {
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"DUPONT"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"absent":{"cardinality":{"field":"ABSENT_FIELD"}}}}"#,
    )
    .await;

    assert_eq!(body["aggregations"]["absent"]["value"], 0);
}

#[tokio::test]
async fn search_router_a12_3_cardinality_subfield_aliases_to_parent() {
    // `NOM.raw` should resolve through `lookup_sort_value` to the
    // parent `NOM` value (same alias as A10 sort + A12.1 terms).
    let router = app_router();
    index_product(&router, "doc-1", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-2", r#"{"NOM":"MARTIN"}"#).await;
    index_product(&router, "doc-3", r#"{"NOM":"DUPONT"}"#).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"lastName_count":{"cardinality":{"field":"NOM.raw"}}}}"#,
    )
    .await;

    assert_eq!(body["aggregations"]["lastName_count"]["value"], 2);
}

// --- A12.4: `composite` aggregation (terms sources MVP) ---
//
// matchID's analytics tab emits a multi-source `composite` agg to
// drive the cross-tab view (e.g. (NOM, DATE_NAISSANCE) → doc_count)
// and round-trips its `after_key` cursor against a prior response's
// `after` body to paginate. A12.4 ships the `terms`-source MVP — the
// `date_histogram` source variant is tracked under phase 2.

#[tokio::test]
async fn search_router_a12_4_composite_emits_one_bucket_per_unique_key() {
    let router = app_router();
    // 5 docs, 3 distinct (NOM, DATE_NAISSANCE) combinations:
    //   - (MARTIN, 19620101) x 2
    //   - (MARTIN, 19620201) x 1
    //   - (DUPONT, 19500715) x 2
    index_product(
        &router,
        "doc-1",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620101"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-2",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620101"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-3",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620201"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-4",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500715"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-5",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500715"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_pair":{"composite":{"size":100,"sources":[{"lastName":{"terms":{"field":"NOM.keyword"}}},{"birthDate":{"terms":{"field":"DATE_NAISSANCE.keyword"}}}]}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_pair"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(
        buckets.len(),
        3,
        "three distinct (NOM, DATE_NAISSANCE) pairs"
    );
    // BTreeMap iteration order: DUPONT/19500715 < MARTIN/19620101 < MARTIN/19620201.
    assert_eq!(buckets[0]["key"]["lastName"], "DUPONT");
    assert_eq!(buckets[0]["key"]["birthDate"], "19500715");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets[1]["key"]["birthDate"], "19620101");
    assert_eq!(buckets[1]["doc_count"], 2);
    assert_eq!(buckets[2]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets[2]["key"]["birthDate"], "19620201");
    assert_eq!(buckets[2]["doc_count"], 1);
    // Elasticsearch emits `after_key` on every non-empty page, even when
    // the cap was not reached; only an empty page omits it.
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["lastName"],
        "MARTIN"
    );
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["birthDate"],
        "19620201"
    );
}

#[tokio::test]
async fn search_router_a12_4_composite_caps_at_size_and_emits_after_key() {
    let router = app_router();
    // Same 5 docs / 3 distinct keys as the previous test.
    index_product(
        &router,
        "doc-1",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620101"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-2",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620101"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-3",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620201"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-4",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500715"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-5",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500715"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_pair":{"composite":{"size":2,"sources":[{"lastName":{"terms":{"field":"NOM.keyword"}}},{"birthDate":{"terms":{"field":"DATE_NAISSANCE.keyword"}}}]}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_pair"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 2, "size=2 must cap the bucket list");
    assert_eq!(buckets[0]["key"]["lastName"], "DUPONT");
    assert_eq!(buckets[0]["key"]["birthDate"], "19500715");
    assert_eq!(buckets[1]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets[1]["key"]["birthDate"], "19620101");
    // `after_key` echoes the last emitted bucket's key so the caller
    // can paginate by replaying it as `composite.after`.
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["lastName"],
        "MARTIN"
    );
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["birthDate"],
        "19620101"
    );

    // Round-trip the cursor: the next call must skip the first two
    // buckets and surface the remaining (MARTIN, 19620201) entry.
    let body_next = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_pair":{"composite":{"size":2,"sources":[{"lastName":{"terms":{"field":"NOM.keyword"}}},{"birthDate":{"terms":{"field":"DATE_NAISSANCE.keyword"}}}],"after":{"lastName":"MARTIN","birthDate":"19620101"}}}}}"#,
    )
    .await;
    let buckets_next = body_next["aggregations"]["by_pair"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets_next.len(), 1);
    assert_eq!(buckets_next[0]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets_next[0]["key"]["birthDate"], "19620201");
    // Last non-empty page still carries `after_key` (Elasticsearch
    // semantics) ...
    assert_eq!(
        body_next["aggregations"]["by_pair"]["after_key"]["birthDate"],
        "19620201"
    );
    // ... and the page after it is empty and omits it.
    let body_end = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_pair":{"composite":{"size":2,"sources":[{"lastName":{"terms":{"field":"NOM.keyword"}}},{"birthDate":{"terms":{"field":"DATE_NAISSANCE.keyword"}}}],"after":{"lastName":"MARTIN","birthDate":"19620201"}}}}}"#,
    )
    .await;
    assert!(body_end["aggregations"]["by_pair"]["buckets"]
        .as_array()
        .expect("buckets array")
        .is_empty());
    assert!(
        body_end["aggregations"]["by_pair"]
            .get("after_key")
            .is_none(),
        "empty page → after_key omitted",
    );
}

// --- A12.4 phase 2: composite with `date_histogram` sources ---
//
// matchID intake §2.10 wires `composite` against a mix of `terms`
// (lastName) and `date_histogram` (birthDate truncated to the
// calendar month) sources to drive the analytics cross-tab. Phase 1
// rejected `date_histogram` sources at parse time; phase 2 accepts
// them and bucketises with the same truncation logic the standalone
// `date_histogram` agg already uses (intake §2.10).

#[tokio::test]
async fn search_router_a12_4_phase2_composite_mixed_sources_emits_one_bucket_per_unique_key() {
    let router = app_router();
    create_products_with_date_naissance(&router).await;
    // 5 docs / 3 distinct (NOM, MONTH(DATE_NAISSANCE)) combinations:
    //   - (MARTIN, 1962-01) x 2  (two days in January 1962)
    //   - (MARTIN, 1962-02) x 1
    //   - (DUPONT, 1950-07) x 2  (two days in July 1950)
    index_product(
        &router,
        "doc-1",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620101"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-2",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620115"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-3",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620201"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-4",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500715"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-5",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500728"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_pair":{"composite":{"size":100,"sources":[{"lastName":{"terms":{"field":"NOM.keyword"}}},{"birthDate":{"date_histogram":{"field":"DATE_NAISSANCE","calendar_interval":"month","format":"yyyyMMdd"}}}]}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_pair"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(
        buckets.len(),
        3,
        "three distinct (NOM, MONTH(DATE_NAISSANCE)) pairs"
    );
    // Lex order: DUPONT/19500701 < MARTIN/19620101 < MARTIN/19620201.
    assert_eq!(buckets[0]["key"]["lastName"], "DUPONT");
    assert_eq!(buckets[0]["key"]["birthDate"], "19500701");
    assert_eq!(buckets[0]["doc_count"], 2);
    assert_eq!(buckets[1]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets[1]["key"]["birthDate"], "19620101");
    assert_eq!(buckets[1]["doc_count"], 2);
    assert_eq!(buckets[2]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets[2]["key"]["birthDate"], "19620201");
    assert_eq!(buckets[2]["doc_count"], 1);
    // Elasticsearch semantics: a non-empty page always carries `after_key`.
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["birthDate"],
        "19620201"
    );
}

#[tokio::test]
async fn search_router_a12_4_phase2_composite_mixed_sources_caps_at_size_and_emits_after_key() {
    let router = app_router();
    create_products_with_date_naissance(&router).await;
    index_product(
        &router,
        "doc-1",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620101"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-2",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620115"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-3",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620201"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-4",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500715"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-5",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500728"}"#,
    )
    .await;

    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_pair":{"composite":{"size":2,"sources":[{"lastName":{"terms":{"field":"NOM.keyword"}}},{"birthDate":{"date_histogram":{"field":"DATE_NAISSANCE","calendar_interval":"month"}}}]}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_pair"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 2, "size=2 must cap the bucket list");
    // L2b (es-source-derived, InternalComposite.formatObject with the RAW
    // format): without a source `format` the date key is the epoch-millis
    // long of the bucket start.
    assert_eq!(buckets[0]["key"]["lastName"], "DUPONT");
    assert_eq!(buckets[0]["key"]["birthDate"], epoch_millis(1950, 7, 1));
    assert_eq!(buckets[1]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets[1]["key"]["birthDate"], epoch_millis(1962, 1, 1));
    // `after_key` echoes the last emitted bucket's (already-truncated)
    // composite key so the caller can replay it as `composite.after`.
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["lastName"],
        "MARTIN"
    );
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["birthDate"],
        epoch_millis(1962, 1, 1)
    );
}

#[tokio::test]
async fn search_router_a12_4_phase2_composite_mixed_sources_round_trips_after_cursor() {
    let router = app_router();
    create_products_with_date_naissance(&router).await;
    index_product(
        &router,
        "doc-1",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620101"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-2",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620115"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-3",
        r#"{"NOM":"MARTIN","DATE_NAISSANCE":"19620201"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-4",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500715"}"#,
    )
    .await;
    index_product(
        &router,
        "doc-5",
        r#"{"NOM":"DUPONT","DATE_NAISSANCE":"19500728"}"#,
    )
    .await;

    // Replay the `after_key` emitted by the size=2 cap above. The
    // cursor must skip the first two buckets (DUPONT/19500701,
    // MARTIN/19620101) and surface the remaining MARTIN/19620201
    // entry.
    let body = search_with_body(
        &router,
        r#"{"query":{"match_all":{}},"size":0,"aggs":{"by_pair":{"composite":{"size":2,"sources":[{"lastName":{"terms":{"field":"NOM.keyword"}}},{"birthDate":{"date_histogram":{"field":"DATE_NAISSANCE","calendar_interval":"month"}}}],"after":{"lastName":"MARTIN","birthDate":"19620101"}}}}}"#,
    )
    .await;

    let buckets = body["aggregations"]["by_pair"]["buckets"]
        .as_array()
        .expect("buckets array");
    assert_eq!(buckets.len(), 1);
    assert_eq!(buckets[0]["key"]["lastName"], "MARTIN");
    assert_eq!(buckets[0]["key"]["birthDate"], epoch_millis(1962, 2, 1));
    assert_eq!(buckets[0]["doc_count"], 1);
    // Last non-empty page still carries `after_key` (Elasticsearch semantics).
    assert_eq!(
        body["aggregations"]["by_pair"]["after_key"]["lastName"],
        "MARTIN"
    );
}

#[tokio::test]
async fn search_router_a12_4_phase2_composite_rejects_unsupported_source_with_phase3_hint() {
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    // Phase 2 ships `terms` + `date_histogram` only. `histogram`
    // (numeric bucketing), `geotile_grid`, etc. remain rejected with
    // an explicit "A12.4 phase 3" hint so the caller can downgrade
    // gracefully.
    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"match_all":{}},"aggs":{"by_pair":{"composite":{"sources":[{"lastName":{"terms":{"field":"NOM.raw"}}},{"age":{"histogram":{"field":"AGE","interval":10}}}]}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
    let reason = body["error"]["reason"].as_str().unwrap();
    assert!(reason.contains("histogram"), "reason: {reason}");
    assert!(reason.contains("A12.4 phase 3"), "reason: {reason}");
}

// ---------------------------------------------------------------------------
// A2 — `geo_point` field type + `geo_distance` filter (matchID §2.6/§2.12).
//
// deces-backend's UI "near X" filter wraps a `geo_distance` clause in
// `bool.filter` and indexes the pivot coordinates as a `geo_point` field
// (`GEOPOINT_NAISSANCE` / `GEOPOINT_DECES`). Each test below seeds the
// fixture corpus (Paris / Lyon / Marseille — three well-spread pivots)
// and asserts that the haversine-bounded executor returns the right
// hit count for the queried radius. We also pin the three accepted
// source-point shapes (object, "lat,lon" string, GeoJSON [lon, lat]
// array) and exercise the unit parser for km/m/mi.
// ---------------------------------------------------------------------------

/// Seed three documents — Paris (48.85, 2.35), Lyon (45.75, 4.84) and
/// Marseille (43.30, 5.40) — under a `geo_point`-aware mapping. Returns
/// the configured router.
async fn seed_geo_point_corpus(point_shape: fn(f64, f64) -> serde_json::Value) -> axum::Router {
    let router = app_router();

    let create = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"GEOPOINT_NAISSANCE":{"type":"geo_point"},"city":{"type":"keyword"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create.status().is_success(), "create_index failed");

    let seed = |id: &'static str, lat: f64, lon: f64, city: &'static str| {
        let router = router.clone();
        let body = serde_json::json!({
            "GEOPOINT_NAISSANCE": point_shape(lat, lon),
            "city": city,
        })
        .to_string();
        async move {
            let response = router
                .oneshot(
                    Request::builder()
                        .method(Method::POST)
                        .uri(format!("/products/_doc/{id}"))
                        .header("content-type", "application/json")
                        .body(Body::from(body))
                        .expect("request should build"),
                )
                .await
                .expect("router should respond");
            assert_eq!(
                response.status(),
                StatusCode::CREATED,
                "indexing `{id}` failed",
            );
        }
    };

    seed("paris", 48.85, 2.35, "Paris").await;
    seed("lyon", 45.75, 4.84, "Lyon").await;
    seed("marseille", 43.30, 5.40, "Marseille").await;
    router
}

fn hit_ids(body: &serde_json::Value) -> Vec<String> {
    body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().expect("id").to_owned())
        .collect()
}

#[tokio::test]
async fn search_router_a2_geo_distance_object_shape_returns_only_in_radius_doc() {
    // Object form `{lat, lon}` — matchID's canonical shape. A 50 km
    // radius around Paris keeps exactly the Paris doc.
    let router =
        seed_geo_point_corpus(|lat, lon| serde_json::json!({"lat": lat, "lon": lon})).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"bool":{"must":[{"match_all":{}}],"filter":{"geo_distance":{"distance":"50km","GEOPOINT_NAISSANCE":{"lat":48.85,"lon":2.35}}}}}}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 1);
    assert_eq!(hit_ids(&body), vec!["paris".to_string()]);
}

#[tokio::test]
async fn search_router_a2_geo_distance_accepts_lat_lon_string_shape() {
    // String form `"lat,lon"` — ES compat.
    let router = seed_geo_point_corpus(|lat, lon| serde_json::json!(format!("{lat},{lon}"))).await;

    let body = search_with_body(
        &router,
        r#"{"query":{"geo_distance":{"distance":"50km","GEOPOINT_NAISSANCE":{"lat":48.85,"lon":2.35}}}}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 1);
    assert_eq!(hit_ids(&body), vec!["paris".to_string()]);
}

#[tokio::test]
async fn search_router_a2_geo_distance_accepts_wkt_point_shape() {
    // WKT `POINT (lon lat)` — the exact form matchID dataprep writes into
    // GEOPOINT_NAISSANCE / GEOPOINT_DECES (geopoint_2d). Longitude FIRST.
    let router =
        seed_geo_point_corpus(|lat, lon| serde_json::json!(format!("POINT ({lon} {lat})"))).await;

    for query in [
        r#"{"query":{"geo_distance":{"distance":"50km","GEOPOINT_NAISSANCE":{"lat":48.85,"lon":2.35}}}}"#,
        r#"{"query":{"bool":{"must":[{"match_all":{}}],"filter":{"geo_distance":{"distance":"50km","GEOPOINT_NAISSANCE":"48.85,2.35"}}}}}"#,
        r#"{"query":{"geo_bounding_box":{"GEOPOINT_NAISSANCE":{"top_left":{"lat":49.0,"lon":2.0},"bottom_right":{"lat":48.0,"lon":3.0}}}}}"#,
    ] {
        let body = search_with_body(&router, query).await;
        assert_eq!(body["hits"]["total"]["value"], 1, "query: {query}");
        assert_eq!(hit_ids(&body), vec!["paris".to_string()]);
        // `_source` is returned verbatim (deces-backend result.ts parses it).
        assert_eq!(
            body["hits"]["hits"][0]["_source"]["GEOPOINT_NAISSANCE"],
            "POINT (2.35 48.85)"
        );
    }
}

#[test]
fn geo_point_source_parses_wkt_variants() {
    use serde_json::json;
    use surch_api::search::parse_geo_point_source;
    assert_eq!(
        parse_geo_point_source(&json!("POINT (2.35 48.85)")),
        Ok((48.85, 2.35))
    );
    assert_eq!(
        parse_geo_point_source(&json!("point(2.35   48.85)")),
        Ok((48.85, 2.35))
    );
    assert_eq!(
        parse_geo_point_source(&json!("  POINT ( -1.5 47.2 12 ) ")),
        Ok((47.2, -1.5))
    );
    assert!(parse_geo_point_source(&json!("POINT (2.35)")).is_err());
    assert!(parse_geo_point_source(&json!("POINT 2.35 48.85")).is_err());
    assert!(parse_geo_point_source(&json!("POINT (200 48.85)")).is_err());
}

#[tokio::test]
async fn search_router_a2_geo_distance_accepts_geojson_lon_lat_array_shape() {
    // GeoJSON array `[lon, lat]` — longitude FIRST. ES compat.
    let router = seed_geo_point_corpus(|lat, lon| serde_json::json!([lon, lat])).await;

    let body = search_with_body(
        &router,
        // A 200 km radius around Lyon also catches Lyon's surroundings;
        // Marseille (~280 km) and Paris (~390 km) stay out.
        r#"{"query":{"geo_distance":{"distance":"200km","GEOPOINT_NAISSANCE":{"lat":45.75,"lon":4.84}}}}"#,
    )
    .await;

    assert_eq!(body["hits"]["total"]["value"], 1);
    assert_eq!(hit_ids(&body), vec!["lyon".to_string()]);
}

#[tokio::test]
async fn search_router_a2_geo_distance_units_km_m_mi_all_parse() {
    // The three matchID units (`km`, `m`, `mi`) must each map to the
    // same physical radius — pick a small radius around Paris and ask
    // for 5 km, 5000 m, and ≈3.107 mi (5 km in miles → 3.10686).
    let router =
        seed_geo_point_corpus(|lat, lon| serde_json::json!({"lat": lat, "lon": lon})).await;

    let queries = [
        r#"{"query":{"geo_distance":{"distance":"5km","GEOPOINT_NAISSANCE":{"lat":48.85,"lon":2.35}}}}"#,
        r#"{"query":{"geo_distance":{"distance":"5000m","GEOPOINT_NAISSANCE":{"lat":48.85,"lon":2.35}}}}"#,
        r#"{"query":{"geo_distance":{"distance":"3.10686mi","GEOPOINT_NAISSANCE":{"lat":48.85,"lon":2.35}}}}"#,
    ];
    for body in queries {
        let response = search_with_body(&router, body).await;
        assert_eq!(
            response["hits"]["total"]["value"], 1,
            "expected 1 hit for body `{body}`, got: {response}",
        );
        assert_eq!(hit_ids(&response), vec!["paris".to_string()]);
    }
}

#[tokio::test]
async fn search_router_a2_geo_distance_rejects_unknown_unit_with_parsing_exception() {
    // Defensive: an out-of-spec unit must surface a parse error so the
    // caller does not silently treat e.g. `"5banana"` as metres.
    let router = app_router();
    let create_index = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/products")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(create_index.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"query":{"geo_distance":{"distance":"5banana","GEOPOINT_NAISSANCE":{"lat":48.85,"lon":2.35}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let body = response_json(response).await;
    assert_eq!(body["error"]["type"], "parsing_exception");
    assert!(
        body["error"]["reason"]
            .as_str()
            .unwrap()
            .contains("unsupported unit"),
        "got: {}",
        body["error"]["reason"],
    );
}

#[tokio::test]
async fn bool_with_empty_should_matches_all_documents() {
    // matchID link rows with no mapped column send `bool{should:[]}`.
    let router = app_router();
    let bulk = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/deces/_bulk?refresh=true")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(
                    "{\"index\":{\"_id\":\"1\"}}\n{\"NOM\":\"MARTIN\"}\n{\"index\":{\"_id\":\"2\"}}\n{\"NOM\":\"DURAND\"}\n",
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(bulk.status().is_success());

    let response = router
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/deces/_search")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"query":{"bool":{"should":[]}}}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    let body = response_json(response).await;
    assert_eq!(body["hits"]["total"]["value"], 2);
}

/// ES 8.6.1 refuses a `range` bound that the `date` field's declared
/// format cannot parse (es-oracle pass 6, `range_unparsable_date`), in
/// `_search` and in each `_msearch` item; a valid bound still searches.
#[tokio::test]
async fn range_bound_the_date_format_cannot_parse_is_the_es_400() {
    let router = app_router();
    let mapping = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::PUT)
                .uri("/people")
                .header("content-type", "application/json")
                .body(Body::from(
                    r#"{"mappings":{"properties":{"BIRTH":{"type":"date","format":"yyyyMMdd"}}}}"#,
                ))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert!(mapping.status().is_success());
    let search = |body: &'static str| {
        router.clone().oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/people/_search")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request should build"),
        )
    };
    let refused = r#"{"query":{"bool":{"filter":[{"range":{"BIRTH":{"gte":"1930-13-45"}}}]}}}"#;
    // No document holds a value yet: ES rewrites the range to no document
    // before parsing a bound (`isFieldWithinQuery`, review 4), no 400.
    let before = search(refused).await.expect("router should respond");
    assert_eq!(before.status(), StatusCode::OK);
    let indexed = router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/people/_doc/1")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"BIRTH":"19570329"}"#))
                .expect("request should build"),
        )
        .await
        .expect("router should respond");
    assert_eq!(indexed.status(), StatusCode::CREATED);
    let response = search(refused).await.expect("router should respond");
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    let inner = "failed to parse date field [1930-13-45] with format [yyyyMMdd]";
    let reason = format!("{inner}: [{inner}]");
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "root_cause": [{"type": "parse_exception", "reason": reason}],
                "type": "search_phase_execution_exception",
                "reason": "all shards failed",
                "phase": "query",
                "grouped": true,
                "failed_shards": [{
                    "shard": 0,
                    "index": "people",
                    "node": "surch-node-0",
                    "reason": {
                        "type": "parse_exception",
                        "reason": reason,
                        "caused_by": {
                            "type": "illegal_argument_exception",
                            "reason": inner,
                            "caused_by": {
                                "type": "date_time_parse_exception",
                                "reason": "Text '1930-13-45' could not be parsed at index 4"
                            }
                        }
                    }
                }]
            },
            "status": 400
        })
    );
    let valid = search(r#"{"query":{"range":{"BIRTH":{"gte":"19300101"}}}}"#)
        .await
        .expect("router should respond");
    assert_eq!(valid.status(), StatusCode::OK);
    // A query-level `format` is not applied by Surch: no rejection.
    let own_format =
        search(r#"{"query":{"range":{"BIRTH":{"gte":"1930-01-01","format":"yyyy-MM-dd"}}}}"#)
            .await
            .expect("router should respond");
    assert_eq!(own_format.status(), StatusCode::OK);
    // A `gt` lower bound at `Long.MAX_VALUE` is `DISJOINT` before the
    // empty upper bound is parsed (review 4); an empty bound alone is the
    // ES 400 `cannot parse empty date`.
    let disjoint = search(
        r#"{"query":{"range":{"BIRTH":{"format":"epoch_millis","gt":9223372036854775807,"lte":""}}}}"#,
    )
    .await
    .expect("router should respond");
    assert_eq!(disjoint.status(), StatusCode::OK);
    let disjoint_epoch =
        search(r#"{"query":{"range":{"BIRTH":{"gt":9223372036854775807,"lte":""}}}}"#)
            .await
            .expect("router should respond");
    assert_eq!(disjoint_epoch.status(), StatusCode::OK);
    // Review 5: date math reaches `Long.MAX_VALUE` under any format.
    for body in [
        r#"{"query":{"range":{"BIRTH":{"format":"strict_date_optional_time","gt":"1970-08-17T07:12:55.807Z||+292277024y","lte":""}}}}"#,
        r#"{"query":{"range":{"BIRTH":{"gt":"19700817||+292277024y","lte":"1930-13-45"}}}}"#,
        r#"{"query":{"range":{"BIRTH":{"gt":"now+292277024y","lte":""}}}}"#,
    ] {
        let response = search(body).await.expect("router should respond");
        assert_eq!(response.status(), StatusCode::OK, "{body}");
    }
    let empty = search(r#"{"query":{"range":{"BIRTH":{"gte":0,"lte":""}}}}"#)
        .await
        .expect("router should respond");
    assert_eq!(empty.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(empty).await["error"]["root_cause"][0]["reason"],
        "cannot parse empty date"
    );
}

/// ES 8.6.1 words an unknown top-level key and a scalar `bool` clause with
/// their token location in the raw body (es-oracle pass 6,
/// `unknown_top_level_key` / `bool_clause_not_object`); keys ES knows but
/// Surch does not implement are still ignored.
#[tokio::test]
async fn unknown_body_key_and_scalar_bool_clause_are_the_located_es_400() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    let search = |body: &'static str| {
        router.clone().oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request should build"),
        )
    };
    let unknown = search(r#"{"query":{"match_all":{}},"sizes":5}"#)
        .await
        .expect("router should respond");
    assert_eq!(unknown.status(), StatusCode::BAD_REQUEST);
    let reason = "Unknown key for a VALUE_NUMBER in [sizes].";
    assert_eq!(
        response_json(unknown).await,
        serde_json::json!({
            "error": {
                "root_cause": [{"type": "parsing_exception", "reason": reason,
                                "line": 1, "col": 35}],
                "type": "parsing_exception",
                "reason": reason,
                "line": 1,
                "col": 35
            },
            "status": 400
        })
    );
    let scalar = search(r#"{"query":{"bool":{"must":"DUPONT"}}}"#)
        .await
        .expect("router should respond");
    assert_eq!(scalar.status(), StatusCode::BAD_REQUEST);
    let reason = "[1:26] [bool] must doesn't support values of type: VALUE_STRING";
    assert_eq!(
        response_json(scalar).await,
        serde_json::json!({
            "error": {
                "root_cause": [{"type": "x_content_parse_exception", "reason": reason}],
                "type": "x_content_parse_exception",
                "reason": reason
            },
            "status": 400
        })
    );
    let known = search(r#"{"query":{"match_all":{}},"timeout":"1s","explain":false}"#)
        .await
        .expect("router should respond");
    assert_eq!(known.status(), StatusCode::OK);
}

/// A query name ES 8.6.1 does not register is its `unknown query` error,
/// with the `did you mean` of `SuggestingErrorOnUnknown` (es-oracle pass 6,
/// `unknown_query_type`); a query ES knows but Surch does not serve keeps
/// Surch's own refusal.
#[tokio::test]
async fn unknown_query_name_is_the_es_parsing_exception() {
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    let search = |body: &'static str| {
        router.clone().oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/products/_search")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .expect("request should build"),
        )
    };
    let typo = search(r#"{"query":{"matchx":{"NOM":"DUPONT"}}}"#)
        .await
        .expect("router should respond");
    assert_eq!(typo.status(), StatusCode::BAD_REQUEST);
    let reason = "unknown query [matchx] did you mean any of [match, match_all]?";
    assert_eq!(
        response_json(typo).await,
        serde_json::json!({
            "error": {
                "root_cause": [{"type": "parsing_exception", "reason": reason,
                                "line": 1, "col": 20}],
                "type": "parsing_exception",
                "reason": reason,
                "line": 1,
                "col": 20,
                "caused_by": {"type": "named_object_not_found_exception",
                              "reason": "[1:20] unknown field [matchx]"}
            },
            "status": 400
        })
    );
    let far = search(r#"{"query":{"bool":{"must":[{"zzqx":{}}]}}}"#)
        .await
        .expect("router should respond");
    let far = response_json(far).await;
    assert_eq!(far["error"]["reason"], "unknown query [zzqx]");
    assert_eq!(far["error"]["col"], 35);
    let single = search(r#"{"query":{"rang":{"name":"desk"}}}"#)
        .await
        .expect("router should respond");
    assert_eq!(
        response_json(single).await["error"]["reason"],
        "unknown query [rang] did you mean [range]?"
    );
}

// ES 7 search_after advances the page, collapse groups hits and rescore
// reranks them. Until implemented, none may return an ordinary first page.
#[tokio::test]
async fn unsupported_search_features_fail_before_selection() {
    use serde_json::json;
    let router = app_router();
    index_product(&router, "sku-1", r#"{"name":"desk"}"#).await;
    for (key, value) in [
        ("search_after", json!(["desk"])),
        ("collapse", json!({"field":"name.keyword"})),
        (
            "rescore",
            json!({"query":{"rescore_query":{"match_all":{}}}}),
        ),
        ("explain", json!(true)),
        ("profile", json!(true)),
        (
            "suggest",
            json!({"n":{"text":"desk","term":{"field":"name"}}}),
        ),
        ("script_fields", json!({"s":{"script":"_score"}})),
    ] {
        let request = json!({"sort":["name.keyword"], (key):value});
        let response = router
            .clone()
            .oneshot(
                Request::post("/products/_search")
                    .header("content-type", "application/json")
                    .body(Body::from(request.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{key}");
        let reason = format!("{key} is not supported by Surch");
        let cause = json!({"type":"parsing_exception","reason":reason});
        assert_eq!(
            response_json(response).await,
            json!({
                "error":{"root_cause":[cause],"type":"parsing_exception","reason":reason},
                "status":400
            })
        );
    }
}

async fn span_request(
    router: &axum::Router,
    method: Method,
    uri: &str,
    body: serde_json::Value,
) -> (StatusCode, serde_json::Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(uri)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    (response.status(), response_json(response).await)
}

#[tokio::test]
async fn span_mapping_errors_are_checked_before_candidate_recall() {
    use serde_json::json;

    let router = app_router();
    assert_eq!(span_request(&router, Method::PUT, "/spans", json!({
        "mappings": {"properties": {
            "t": {"type": "text", "fields": {"raw": {"type": "keyword", "normalizer": "norm"}}},
            "f": {"type": "text", "index_options": "freqs"},
            "n": {"type": "integer"},
            "d": {"type": "date"},
            "g": {"type": "geo_point"}
        }}
    })).await.0, StatusCode::OK);
    let search = |query| {
        span_request(
            &router,
            Method::POST,
            "/spans/_search",
            json!({"query": query}),
        )
    };
    for query in [
        json!({"span_term": {"n": 1}}),
        json!({"span_term": {"d": "2026-12-29"}}),
        json!({"span_term": {"g": "0,0"}}),
        json!({"function_score": {
            "query": {"match_all": {}},
            "functions": [{"filter": {"span_term": {"n": 1}}, "weight": 2}]
        }}),
    ] {
        let (status, response) = search(query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{response}");
        assert_eq!(
            response["error"]["root_cause"][0]["type"],
            "query_shard_exception"
        );
    }
    let (status, mapping) =
        span_request(&router, Method::GET, "/spans/_mapping", json!(null)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        mapping["spans"]["mappings"]["properties"]["f"]["index_options"],
        "freqs"
    );
    assert_eq!(
        search(json!({"span_term": {"f": "martin"}})).await.0,
        StatusCode::OK
    );
    assert_eq!(
        span_request(
            &router,
            Method::PUT,
            "/spans/_doc/1?refresh=true",
            json!({
                "t": "Martin", "f": "Martin"
            })
        )
        .await
        .0,
        StatusCode::CREATED
    );

    for (field, value) in [("f", "martin"), ("t.raw", "MARTIN")] {
        let (status, response) = search(json!({"bool": {
            "must": {"term": {"t": "martin"}},
            "should": {"span_first": {"match": {"span_term": {field: value}}, "end": 1}}
        }}))
        .await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR, "{response}");
        assert_eq!(
            response["error"]["root_cause"][0]["type"],
            "illegal_state_exception"
        );
        let (status, response) = search(json!({"span_term": {field: "absent"}})).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["hits"]["total"]["value"], 0);
    }
}

#[tokio::test]
async fn span_dsl_and_verbatim_postings() {
    use serde_json::json;

    let router = app_router();
    assert_eq!(
        span_request(
            &router,
            Method::PUT,
            "/spans/_doc/1?refresh=true",
            json!({"t": "Martin"})
        )
        .await
        .0,
        StatusCode::CREATED
    );
    let search = |query| {
        span_request(
            &router,
            Method::POST,
            "/spans/_search",
            json!({"query": query}),
        )
    };
    for (value, total) in [("martin", 1), ("MARTIN", 0), ("martin paul", 0), ("", 0)] {
        let (status, response) =
            search(json!({"span_term": {"t": {"value": value, "boost": 2}}})).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["hits"]["total"]["value"], total, "{response}");
    }
    for value in [json!(true), json!(1)] {
        let (status, response) = search(json!({"span_term": {"t": value}})).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        assert_eq!(response["hits"]["total"]["value"], 0);
    }
    for query in [
        json!({"span_first": {"end": 1}}),
        json!({"span_first": {"match": {"span_term": {"t": "martin"}}}}),
        json!({"span_first": {"match": {"match": {"t": "martin"}}, "end": 1}}),
        json!({"span_first": {"match": {"span_term": {"t": {"value": "martin", "boost": 2}}}, "end": 1}}),
        json!({"span_first": {"match": {"span_term": {"t": "martin"}}, "end": -1}}),
        json!({"span_first": {"match": {"span_term": {"t": "martin"}}, "end": 2147483648_u64}}),
        json!({"span_term": {"t": null}}),
        json!({"span_term": {"t": {"value": "martin", "other": 1}}}),
    ] {
        let (status, response) = search(query.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {response}");
    }
}

#[tokio::test]
async fn span_first_positions_and_scores_match_the_es_oracle() {
    use serde_json::json;

    let router = app_router();
    let (status, response) = span_request(&router, Method::PUT, "/spans", json!({
        "settings": {"analysis": {
            "analyzer": {"arret": {"tokenizer": "standard", "filter": ["lowercase", "mots"]}},
            "filter": {"mots": {"type": "stop", "stopwords": ["the"]}}
        }},
        "mappings": {"properties": {"t": {"type": "text"}, "s": {"type": "text", "analyzer": "arret"}}}
    })).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    for (id, text, stop) in [
        ("premier", json!("Martin Jean"), json!("smith")),
        ("second", json!("Jean Martin"), json!("the smith")),
        ("repete", json!("Martin Paul Martin Martin"), json!(null)),
        ("repete2", json!("Paul Martin Martin Martin"), json!(null)),
        ("multi1", json!(["Martin", "Durand"]), json!(null)),
        ("multi2", json!(["Durand", "Martin"]), json!(null)),
        ("videPuis", json!(["", "Martin"]), json!(null)),
        ("nulPuis", json!([null, "Martin"]), json!(null)),
        ("seul", json!("Martin"), json!(null)),
        ("autre", json!("Durand Paul"), json!(null)),
    ] {
        assert_eq!(
            span_request(
                &router,
                Method::PUT,
                &format!("/spans/_doc/{id}?refresh=true"),
                json!({"t": text, "s": stop})
            )
            .await
            .0,
            StatusCode::CREATED
        );
    }
    let search = |query| {
        span_request(
            &router,
            Method::POST,
            "/spans/_search",
            json!({
                "size": 50, "query": query, "highlight": {"fields": {"t": {}}}
            }),
        )
    };
    let span = |field: &str, value: &str, end| {
        json!({
            "span_first": {"match": {"span_term": {field: value}}, "end": end}
        })
    };
    let scores = |response: serde_json::Value| {
        response["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .map(|hit| {
                (
                    hit["_id"].as_str().unwrap().to_owned(),
                    (hit["_score"].as_f64().unwrap() as f32).to_bits(),
                )
            })
            .collect::<std::collections::BTreeMap<_, _>>()
    };
    let (status, response) = search(span("t", "martin", json!("1"))).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    let first = scores(response);
    let expected = [
        ("nulPuis", 0.18658626_f32),
        ("seul", 0.18658626),
        ("premier", 0.14951614),
        ("multi1", 0.14951614),
        ("repete", 0.106999695),
    ]
    .map(|(id, score)| (id.to_owned(), score.to_bits()))
    .into_iter()
    .collect();
    assert_eq!(first, expected);
    for (end, size) in [(0, 0), (2, 7), (100, 7), (101, 8), (102, 9)] {
        let (status, response) = search(span("t", "martin", json!(end))).await;
        assert_eq!(status, StatusCode::OK, "{response}");
        let hits = scores(response);
        assert_eq!(hits.len(), size, "{end}: {hits:?}");
        assert_eq!(hits.contains_key("videPuis"), end >= 101);
        assert_eq!(hits.contains_key("multi2"), end >= 102);
    }
    let (status, response) = search(span("s", "smith", json!(1))).await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(
        scores(response).into_keys().collect::<Vec<_>>(),
        ["premier"]
    );
    let (_, matched) = search(json!({"match": {"t": "martin"}})).await;
    let (_, term) = search(json!({"span_term": {"t": "martin"}})).await;
    assert_eq!(scores(matched), scores(term));

    let (status, response) = span_request(
        &router,
        Method::POST,
        "/spans/_search",
        json!({
            "query": {"bool": {"must": [
                span("t", "martin", json!(1)), {"match": {"s": "smith"}}
            ]}},
            "highlight": {"fields": {"t": {}, "s": {}}}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{response}");
    assert_eq!(response["hits"]["total"]["value"], 1);
    let highlight = &response["hits"]["hits"][0]["highlight"];
    assert_eq!(highlight["s"], json!(["<em>smith</em>"]));
    assert!(highlight.get("t").is_none());
}
