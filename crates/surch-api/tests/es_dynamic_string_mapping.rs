//! ES 8.6.1 dynamic mapping of strings and `ignore_above` on `keyword`
//! fields. Expectations are derived from the ES 8.6.1 source (no live ES):
//! - `DynamicFieldsBuilder.java:314-320`: a dynamic string is `text` with a
//!   `keyword` sub-field, `ignore_above: 256`;
//! - `DynamicFieldsBuilder.java:67-80`, `RootObjectMapper.java:64`: a numeric
//!   string stays a string field (`numeric_detection` off by default);
//! - `KeywordFieldMapper.java:988`: a value with
//!   `value.length() > ignore_above` (UTF-16 code units) is not indexed.

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::app_router;
use tower::ServiceExt;

async fn call(router: &Router, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .expect("request builds"),
        )
        .await
        .expect("router responds");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("body collects");
    (
        status,
        serde_json::from_slice(&bytes).expect("body is JSON"),
    )
}

async fn put_doc(router: &Router, index: &str, id: &str, source: Value) {
    let (status, _) = call(
        router,
        Method::PUT,
        &format!("/{index}/_doc/{id}?refresh=true"),
        source,
    )
    .await;
    assert!(status.is_success(), "indexing {id} failed: {status}");
}

fn hit_ids(body: &Value) -> Vec<String> {
    body["hits"]["hits"]
        .as_array()
        .expect("hits array")
        .iter()
        .map(|hit| hit["_id"].as_str().expect("_id").to_owned())
        .collect()
}

fn dynamic_string_mapping() -> Value {
    json!({"type": "text", "fields": {"keyword": {"type": "keyword", "ignore_above": 256}}})
}

#[tokio::test]
async fn dynamic_strings_map_as_text_with_keyword_subfield() {
    let router = app_router();
    put_doc(
        &router,
        "dyn",
        "1",
        json!({
            "name": "Alpha",
            "zip": "75011",
            "ratio": "1.5",
            "tags": ["red", "blue"],
            "count": 3,
            "flag": true
        }),
    )
    .await;

    let (status, body) = call(&router, Method::GET, "/dyn/_mapping", Value::Null).await;
    assert_eq!(status, StatusCode::OK);
    let properties = &body["dyn"]["mappings"]["properties"];
    assert_eq!(properties["name"], dynamic_string_mapping());
    // A numeric string is not detected as a number (numeric_detection off).
    assert_eq!(properties["zip"], dynamic_string_mapping());
    assert_eq!(properties["ratio"], dynamic_string_mapping());
    // An array takes the mapping of its elements.
    assert_eq!(properties["tags"], dynamic_string_mapping());
    assert!(properties["count"].get("fields").is_none());
    assert!(properties["flag"].get("fields").is_none());
}

#[tokio::test]
async fn dynamic_string_sorts_on_keyword_subfield_and_refuses_the_text_field() {
    let router = app_router();
    put_doc(&router, "dyn", "1", json!({"name": "bravo"})).await;
    put_doc(&router, "dyn", "2", json!({"name": "Alpha"})).await;
    put_doc(&router, "dyn", "3", json!({"name": "charlie"})).await;

    // `name.keyword` holds the verbatim value: byte order, uppercase first.
    let (status, body) = call(
        &router,
        Method::POST,
        "/dyn/_search",
        json!({"sort": [{"name.keyword": "asc"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hit_ids(&body), ["2", "1", "3"]);
    assert_eq!(body["hits"]["hits"][0]["sort"], json!(["Alpha"]));

    let (status, body) = call(
        &router,
        Method::POST,
        "/dyn/_search",
        json!({"query": {"match": {"name": "alpha bravo charlie"}}, "sort": [{"name.keyword": "desc"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(hit_ids(&body), ["3", "1", "2"]);

    // The `text` field itself has no fielddata: ES 400.
    let (status, body) = call(
        &router,
        Method::POST,
        "/dyn/_search",
        json!({"sort": [{"name": "asc"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["status"], 400);
    assert_eq!(body["error"]["type"], "search_phase_execution_exception");
    assert_eq!(
        body["error"]["root_cause"][0]["type"],
        "illegal_argument_exception"
    );
    let reason = body["error"]["root_cause"][0]["reason"]
        .as_str()
        .expect("reason");
    assert!(
        reason.starts_with("Fielddata is disabled on [name] in [dyn]."),
        "{reason}"
    );
    assert_eq!(body["error"]["failed_shards"][0]["index"], "dyn");
}

#[tokio::test]
async fn dynamic_keyword_subfield_ignores_values_above_256_chars() {
    let router = app_router();
    let at_limit = "a".repeat(256);
    let above_limit = "b".repeat(257);
    put_doc(&router, "dyn", "short", json!({"name": "zulu"})).await;
    put_doc(&router, "dyn", "limit", json!({"name": at_limit})).await;
    put_doc(&router, "dyn", "long", json!({"name": above_limit})).await;

    // Not indexed in the keyword sub-field...
    let (_, body) = call(
        &router,
        Method::POST,
        "/dyn/_search",
        json!({"query": {"term": {"name.keyword": above_limit}}}),
    )
    .await;
    assert_eq!(hit_ids(&body), Vec::<String>::new());
    let (_, body) = call(
        &router,
        Method::POST,
        "/dyn/_search",
        json!({"query": {"term": {"name.keyword": at_limit}}}),
    )
    .await;
    assert_eq!(hit_ids(&body), ["limit"]);

    // ...but the parent `text` field still indexes it, and `_source` keeps it.
    let (_, body) = call(
        &router,
        Method::POST,
        "/dyn/_search",
        json!({"query": {"match": {"name": above_limit}}}),
    )
    .await;
    assert_eq!(hit_ids(&body), ["long"]);
    assert_eq!(
        body["hits"]["hits"][0]["_source"]["name"],
        json!(above_limit)
    );

    // Sort: the ignored document has no value, it sorts last either way.
    for (order, expected) in [
        ("asc", ["limit", "short", "long"]),
        ("desc", ["short", "limit", "long"]),
    ] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/dyn/_search",
            json!({"sort": [{"name.keyword": order}]}),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(hit_ids(&body), expected, "order {order}");
        assert_eq!(body["hits"]["hits"][2]["sort"], json!([null]));

        // Same answer through the general (non match_all) path.
        let (_, body) = call(
            &router,
            Method::POST,
            "/dyn/_search",
            json!({"query": {"exists": {"field": "name"}}, "sort": [{"name.keyword": order}]}),
        )
        .await;
        assert_eq!(hit_ids(&body), expected, "general path, order {order}");
        assert_eq!(body["hits"]["hits"][2]["sort"], json!([null]));
    }

    // Aggregation: no bucket for the ignored value.
    let (_, body) = call(
        &router,
        Method::POST,
        "/dyn/_search",
        json!({"size": 0, "aggs": {"names": {"terms": {"field": "name.keyword"}}}}),
    )
    .await;
    let keys: Vec<&str> = body["aggregations"]["names"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .map(|bucket| bucket["key"].as_str().expect("key"))
        .collect();
    assert_eq!(keys, [at_limit.as_str(), "zulu"]);
}

#[tokio::test]
async fn explicit_ignore_above_on_top_level_keyword() {
    let router = app_router();
    let (status, _) = call(
        &router,
        Method::PUT,
        "/kw",
        json!({"mappings": {"properties": {
            "code": {"type": "keyword", "ignore_above": 4},
            "label": {"type": "text", "fields": {"raw": {"type": "keyword", "ignore_above": 3}}}
        }}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (_, body) = call(&router, Method::GET, "/kw/_mapping", Value::Null).await;
    let properties = &body["kw"]["mappings"]["properties"];
    assert_eq!(
        properties["code"],
        json!({"type": "keyword", "ignore_above": 4})
    );
    assert_eq!(
        properties["label"]["fields"]["raw"],
        json!({"type": "keyword", "ignore_above": 3})
    );

    put_doc(&router, "kw", "1", json!({"code": "abcd", "label": "abc"})).await;
    put_doc(
        &router,
        "kw",
        "2",
        json!({"code": "abcde", "label": "abcd"}),
    )
    .await;
    // Java `String.length()` counts UTF-16 code units: U+1F600 is two units,
    // so three of them (6 units) exceed 4 while "éééé" (4 units) does not.
    put_doc(&router, "kw", "3", json!({"code": "éééé", "label": "é"})).await;
    put_doc(
        &router,
        "kw",
        "4",
        json!({"code": "\u{1F600}\u{1F600}\u{1F600}", "label": "\u{1F600}\u{1F600}"}),
    )
    .await;

    for (value, expected) in [
        ("abcd", vec!["1"]),
        ("abcde", vec![]),
        ("éééé", vec!["3"]),
        ("\u{1F600}\u{1F600}\u{1F600}", vec![]),
    ] {
        let (_, body) = call(
            &router,
            Method::POST,
            "/kw/_search",
            json!({"query": {"term": {"code": value}}}),
        )
        .await;
        assert_eq!(hit_ids(&body), expected, "term code={value}");
    }
    // Sub-field limit 3: "abcd" and the two-emoji value (4 units) are dropped.
    for (value, expected) in [
        ("abc", vec!["1"]),
        ("abcd", vec![]),
        ("é", vec!["3"]),
        ("\u{1F600}\u{1F600}", vec![]),
    ] {
        let (_, body) = call(
            &router,
            Method::POST,
            "/kw/_search",
            json!({"query": {"term": {"label.raw": value}}}),
        )
        .await;
        assert_eq!(hit_ids(&body), expected, "term label.raw={value}");
    }

    // Sort and aggregation on the top-level keyword skip the ignored values.
    let (status, body) = call(
        &router,
        Method::POST,
        "/kw/_search",
        json!({"sort": [{"code": "asc"}]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&hit_ids(&body)[..2], ["1", "3"]);
    assert_eq!(body["hits"]["hits"][2]["sort"], json!([null]));
    assert_eq!(body["hits"]["hits"][3]["sort"], json!([null]));

    let (_, body) = call(
        &router,
        Method::POST,
        "/kw/_search",
        json!({"size": 0, "aggs": {"codes": {"terms": {"field": "code"}}}}),
    )
    .await;
    let keys: Vec<&str> = body["aggregations"]["codes"]["buckets"]
        .as_array()
        .expect("buckets")
        .iter()
        .map(|bucket| bucket["key"].as_str().expect("key"))
        .collect();
    assert_eq!(keys, ["abcd", "éééé"]);
}

#[tokio::test]
async fn ignore_above_is_rejected_outside_keyword_fields() {
    let router = app_router();
    let (status, _) = call(
        &router,
        Method::PUT,
        "/bad",
        json!({"mappings": {"properties": {"title": {"type": "text", "ignore_above": 10}}}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let (status, _) = call(
        &router,
        Method::PUT,
        "/bad2",
        json!({"mappings": {"properties": {"code": {"type": "keyword", "ignore_above": "x"}}}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}
