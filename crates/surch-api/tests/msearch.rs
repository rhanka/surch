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

async fn msearch_request(router: &Router, path: &str, body: String) -> axum::response::Response {
    router
        .clone()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri(path)
                .header("content-type", "application/x-ndjson")
                .body(Body::from(body))
                .expect("request should build"),
        )
        .await
        .expect("router should respond")
}

async fn post_msearch(router: &Router, path: &str, body: String) -> serde_json::Value {
    let response = msearch_request(router, path, body).await;
    assert_eq!(response.status(), StatusCode::OK);
    response_json(response).await
}

#[tokio::test]
async fn msearch_rejects_invalid_max_concurrent_searches_with_the_es_error_shape() {
    let router = app_router();
    for path in ["/_msearch", "/products/_msearch"] {
        for value in ["0", "-1", "abc", "1.5", "2147483648", ""] {
            let response = msearch_request(
                &router,
                &format!("{path}?max_concurrent_searches={value}"),
                "{\"index\":\"products\"}\n{}\n".to_owned(),
            )
            .await;
            assert_eq!(response.status(), StatusCode::BAD_REQUEST);
            let body = response_json(response).await;
            assert_eq!(body["status"], 400);
            let error = &body["error"];
            assert_eq!(error["type"], "illegal_argument_exception");
            assert_eq!(error["root_cause"][0]["type"], error["type"]);
            assert_eq!(error["root_cause"][0]["reason"], error["reason"]);
            if matches!(value, "0" | "-1") {
                assert_eq!(
                    error["reason"],
                    "maxConcurrentSearchRequests must be positive"
                );
            } else {
                assert_eq!(
                    error["reason"],
                    format!("Failed to parse int parameter [max_concurrent_searches] with value [{value}]")
                );
                assert_eq!(error["caused_by"]["type"], "number_format_exception");
            }
        }
    }
}

#[tokio::test]
async fn msearch_returns_one_response_per_query_pair() {
    let router = app_router();
    index_doc(&router, "products", "sku-1", r#"{"name":"desk"}"#).await;
    index_doc(&router, "products", "sku-2", r#"{"name":"chair"}"#).await;

    let body = "{\"index\":\"products\"}\n\
                {\"query\":{\"match_all\":{}}}\n\
                {\"index\":\"products\"}\n\
                {\"query\":{\"term\":{\"name\":\"desk\"}}}\n"
        .to_owned();

    let response = post_msearch(&router, "/_msearch?max_concurrent_searches=2", body).await;
    let responses = response["responses"].as_array().expect("responses array");

    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["status"], 200);
    assert_eq!(responses[0]["hits"]["total"]["value"], 2);
    assert_eq!(responses[1]["status"], 200);
    assert_eq!(responses[1]["hits"]["total"]["value"], 1);
    assert_eq!(responses[1]["hits"]["hits"][0]["_id"], "sku-1");
}

#[tokio::test]
async fn msearch_uses_path_index_when_header_omits_index() {
    let router = app_router();
    index_doc(&router, "products", "sku-1", r#"{"name":"desk"}"#).await;

    let body = "{}\n\
                {\"query\":{\"match_all\":{}}}\n"
        .to_owned();

    let response = post_msearch(&router, "/products/_msearch", body).await;
    let responses = response["responses"].as_array().expect("responses array");

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["status"], 200);
    assert_eq!(responses[0]["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn msearch_reports_missing_index_per_pair_without_failing_the_batch() {
    let router = app_router();
    index_doc(&router, "products", "sku-1", r#"{"name":"desk"}"#).await;

    let body = "{\"index\":\"products\"}\n\
                {\"query\":{\"match_all\":{}}}\n\
                {\"index\":\"missing\"}\n\
                {\"query\":{\"match_all\":{}}}\n"
        .to_owned();

    let response = post_msearch(&router, "/_msearch", body).await;
    let responses = response["responses"].as_array().expect("responses array");

    assert_eq!(responses.len(), 2);
    assert_eq!(responses[0]["status"], 200);
    assert_eq!(responses[1]["status"], 404);
    assert_eq!(responses[1]["error"]["type"], "index_not_found_exception");
}

#[tokio::test]
async fn msearch_returns_highlight_fragments_in_search_response() {
    let router = app_router();
    index_doc(
        &router,
        "products",
        "sku-1",
        r#"{"description":"Rust search engine with safe indexing"}"#,
    )
    .await;

    let body = "{\"index\":\"products\"}\n\
                {\"query\":{\"match\":{\"description\":\"rust search\"}},\"highlight\":{\"fields\":{\"description\":{}}},\"_source\":false}\n"
        .to_owned();

    let response = post_msearch(&router, "/_msearch", body).await;
    let responses = response["responses"].as_array().expect("responses array");

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["status"], 200);

    let hits = responses[0]["hits"]["hits"].as_array().expect("hits array");
    assert_eq!(hits.len(), 1);
    assert_eq!(
        hits[0]["highlight"]["description"],
        serde_json::json!(["<em>Rust</em> <em>search</em> engine with safe indexing"])
    );
}

#[tokio::test]
async fn msearch_reports_invalid_query_body_per_pair() {
    let router = app_router();
    index_doc(&router, "products", "sku-1", r#"{"name":"desk"}"#).await;

    let body = "{\"index\":\"products\"}\n\
                {\"query\":{\"regexp\":{\"name\":\"des.*\"}}}\n"
        .to_owned();

    let response = post_msearch(&router, "/_msearch", body).await;
    let responses = response["responses"].as_array().expect("responses array");

    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0]["status"], 400);
    assert_eq!(responses[0]["error"]["type"], "parsing_exception");
}

#[tokio::test]
async fn msearch_rejects_empty_body_with_opensearch_error() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_msearch")
                .header("content-type", "application/x-ndjson")
                .body(Body::from(""))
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
                "reason": "_msearch request must contain at least one search"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn msearch_rejects_unpaired_lines_with_opensearch_error() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::POST)
                .uri("/_msearch")
                .header("content-type", "application/x-ndjson")
                .body(Body::from("{\"index\":\"products\"}\n"))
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
                "reason": "_msearch NDJSON must contain header/body pairs"
            },
            "status": 400
        })
    );
}

#[tokio::test]
async fn msearch_span_first_matchid_bool_b_requires_two_matching_clauses() {
    use serde_json::json;
    use std::fmt::Write;

    let router = app_router();
    let index = "span-matchid";
    for first in [false, true] {
        for matches in 0..=3 {
            let doc = json!({
                "matchid_date_birth_str": "19800101",
                "matchid_name_match": match (first, matches) {
                    (true, 0) => "Martin Jules Martin",
                    (false, 0) => "Jules Martin Martin",
                    (true, _) => "Martin Martin Paul",
                    (false, _) => "Paul Martin Martin",
                },
                "matchid_location_city": if matches >= 2 { "paris" } else { "lyon" },
                "matchid_location_country": if matches >= 3 { "france" } else { "suisse" },
            });
            index_doc(
                &router,
                index,
                &format!("{first}-{matches}"),
                &doc.to_string(),
            )
            .await;
        }
    }

    let mut body = String::new();
    for term in [None, Some("MARTIN"), Some("martin")] {
        let mut should = vec![
            json!({"match": {"matchid_name_match": "paul"}}),
            json!({"match": {"matchid_location_city": "paris"}}),
            json!({"match": {"matchid_location_country": "france"}}),
        ];
        if let Some(term) = term {
            should.insert(
                0,
                json!({"span_first": {
                    "match": {"span_term": {"matchid_name_match": term}},
                    "end": 1
                }}),
            );
        }
        let request = json!({"size": 10, "query": {"bool": {
            "must": [{"match": {"matchid_date_birth_str": "19800101"}}],
            "should": [{"bool": {"should": should, "minimum_should_match": 2}}]
        }}});
        writeln!(body, "{{}}\n{request}").unwrap();
    }
    let repeated_term = json!({"query": {"bool": {
        "must": {"match": {"matchid_date_birth_str": "19800101"}},
        "filter": {"bool": {
            "should": [
                {"match": {"matchid_name_match": "MARTIN"}},
                {"span_first": {
                    "match": {"span_term": {"matchid_name_match": "martin"}},
                    "end": 1
                }}
            ],
            "minimum_should_match": 2
        }}
    }}});
    writeln!(body, "{{}}\n{repeated_term}").unwrap();
    let response = post_msearch(&router, &format!("/{index}/_msearch"), body).await;
    let items = response["responses"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    for item in &items[..3] {
        assert_eq!(item["status"], 200, "{item}");
        assert!(item.get("error").is_none(), "{item}");
        assert_eq!(item["hits"]["total"]["value"], 8);
    }
    assert_eq!(items[0]["hits"], items[1]["hits"]);
    let scores = |item: &serde_json::Value, id: &str| {
        item["hits"]["hits"]
            .as_array()
            .unwrap()
            .iter()
            .find(|hit| hit["_id"] == id)
            .unwrap()["_score"]
            .as_f64()
            .unwrap()
    };
    for matches in 0..=3 {
        let first = format!("true-{matches}");
        let second = format!("false-{matches}");
        assert_eq!(scores(&items[0], &second), scores(&items[2], &second));
        if matches == 0 {
            assert_eq!(scores(&items[0], &first), scores(&items[2], &first));
        } else {
            assert!(scores(&items[2], &first) > scores(&items[0], &first));
        }
    }
    let repeated_term = &items[3];
    assert_eq!(repeated_term["status"], 200, "{repeated_term}");
    assert_eq!(repeated_term["hits"]["total"]["value"], 4);
    for hit in repeated_term["hits"]["hits"].as_array().unwrap() {
        assert!(hit["_id"].as_str().unwrap().starts_with("true-"));
    }
}
