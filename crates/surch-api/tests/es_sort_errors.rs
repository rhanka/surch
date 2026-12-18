//! MVP L2b: error answers identical to Elasticsearch 8.6.1 for a sort on a
//! `text` field (es-oracle run 46498178536, `sort_date_naissance_asc` and
//! `sort_match_date_deces_desc` on the real deces mapping): HTTP 400,
//! `search_phase_execution_exception` with ES's `root_cause` /
//! `failed_shards` / `caused_by` layout; inside `_msearch` the same envelope
//! is the failing response. `fielddata: true` is refused at mapping time.

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::app_router;
use tower::ServiceExt;

async fn call(
    router: &Router,
    method: Method,
    path: &str,
    content_type: &str,
    body: String,
) -> (StatusCode, Value) {
    let response = router
        .clone()
        .oneshot(
            Request::builder()
                .method(method)
                .uri(path)
                .header("content-type", content_type)
                .body(Body::from(body))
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

async fn deces_router() -> Router {
    let router = app_router();
    let mapping = json!({"mappings": {"properties": {
        "NOM": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "AGE_DECES": {"type":"short"}, "when": {"type":"date"}, "ratio":{"type":"double"},
        "ts_long":{"type":"long"}, "ts_ns":{"type":"long"},
        "DATE_NAISSANCE": {"type": "text", "fields": {"raw": {"type": "keyword"}}}
    }}});
    let (status, _) = call(
        &router,
        Method::PUT,
        "/deces",
        "application/json",
        mapping.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let bulk = concat!(
        "{\"index\":{\"_index\":\"deces\",\"_id\":\"1\"}}\n",
        "{\"AGE_DECES\":91,\"ts_long\":1609459200123,\"ts_ns\":1609459200123456790,\"when\":\"2021-02-03\",\"ratio\":1.9,\"NOM\":\"MARTIN\",\"DATE_NAISSANCE\":\"19300101\"}\n",
        "{\"index\":{\"_index\":\"deces\",\"_id\":\"2\"}}\n",
        "{\"AGE_DECES\":84,\"ts_long\":1577923200123,\"ts_ns\":1609459200123456789,\"when\":\"2020-01-02\",\"ratio\":1.5,\"NOM\":\"DURAND\",\"DATE_NAISSANCE\":\"19200101\"}\n",
    );
    let (status, _) = call(
        &router,
        Method::POST,
        "/_bulk?refresh=true",
        "application/x-ndjson",
        bulk.to_owned(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    router
}

fn fielddata_reason(field: &str) -> String {
    format!(
        "Fielddata is disabled on [{field}] in [deces]. Text fields are not optimised for \
         operations that require per-document field data like aggregations and sorting, so \
         these operations are disabled by default. Please use a keyword field instead. \
         Alternatively, set fielddata=true on [{field}] in order to load field data by \
         uninverting the inverted index. Note that this can use significant memory."
    )
}

/// ES 8.6.1 body (es-oracle run 46498178536), node id aside.
fn es_text_sort_error(field: &str) -> Value {
    let cause = json!({"type": "illegal_argument_exception", "reason": fielddata_reason(field)});
    json!({
        "error": {
            "root_cause": [cause],
            "type": "search_phase_execution_exception",
            "reason": "all shards failed",
            "phase": "query",
            "grouped": true,
            "failed_shards": [{"shard": 0, "index": "deces", "node": "surch-node-0", "reason": cause}],
            "caused_by": {"type": "illegal_argument_exception", "reason": fielddata_reason(field), "caused_by": cause}
        },
        "status": 400
    })
}

#[tokio::test]
async fn fielddata_failure_precedes_sort_conversions_but_follows_option_parsing() {
    let router = deces_router().await;
    for options in [
        json!({"numeric_type":"date"}),
        json!({"format":"yyyy-MM-dd"}),
        json!({"format":"EEEE", "numeric_type":"double", "unmapped_type":"dense_vector"}),
    ] {
        let (status, body) = search(&router, json!({"NOM":options})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body, es_text_sort_error("NOM"));
    }
    let (_, plain) = search(&router, json!({"absent":{"unmapped_type":"text"}})).await;
    let (status, converted) = search(
        &router,
        json!({"absent":{"unmapped_type":"text","numeric_type":"long"}}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(converted, plain);

    let (status, body) = search(&router, json!({"NOM":{"numeric_type":"invalid"}})).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body["error"]["type"], "illegal_argument_exception");
    assert!(body["error"]["reason"]
        .as_str()
        .unwrap()
        .contains("invalid value for [numeric_type]"));
}

#[tokio::test]
async fn sort_on_text_field_answers_es_400() {
    let router = deces_router().await;
    let (status, body) = call(
        &router,
        Method::POST,
        "/deces/_search",
        "application/json",
        json!({"query": {"match_all": {}}, "sort": [{"DATE_NAISSANCE": "asc"}], "size": 5})
            .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(body, es_text_sort_error("DATE_NAISSANCE"));
    // Key order is part of the contract (byte-level comparisons).
    let keys: Vec<&str> = body["error"]
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        keys,
        [
            "root_cause",
            "type",
            "reason",
            "phase",
            "grouped",
            "failed_shards",
            "caused_by"
        ]
    );
}

#[tokio::test]
async fn sort_on_keyword_subfield_and_score_still_work() {
    let router = deces_router().await;
    for sort in [
        json!([{"NOM.raw": "asc"}]),
        json!(["_score"]),
        json!([{"_doc": "asc"}]),
    ] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/deces/_search",
            "application/json",
            json!({"query": {"match_all": {}}, "sort": sort}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{sort}: {body}");
        assert_eq!(body["hits"]["total"]["value"], 2);
    }
}

#[tokio::test]
async fn msearch_returns_the_text_sort_error_in_place() {
    let router = deces_router().await;
    let ndjson = concat!(
        "{\"index\":\"deces\"}\n",
        "{\"query\":{\"match\":{\"NOM\":\"MARTIN\"}},\"sort\":[{\"NOM\":\"desc\"}]}\n",
        "{\"index\":\"deces\"}\n",
        "{\"query\":{\"match\":{\"NOM\":\"MARTIN\"}}}\n",
    );
    let (status, body) = call(
        &router,
        Method::POST,
        "/_msearch",
        "application/x-ndjson",
        ndjson.to_owned(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["responses"][0], es_text_sort_error("NOM"));
    assert_eq!(body["responses"][1]["hits"]["total"]["value"], 1);
}

#[tokio::test]
async fn fielddata_true_is_refused_at_mapping_time() {
    let router = app_router();
    let (status, body) = call(
        &router,
        Method::PUT,
        "/other",
        "application/json",
        json!({"mappings": {"properties": {"NOM": {"type": "text", "fielddata": true}}}})
            .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    let (status, _) = call(
        &router,
        Method::PUT,
        "/other",
        "application/json",
        json!({"mappings": {"properties": {"NOM": {"type": "text", "fielddata": false}}}})
            .to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
}

/// matchID API replay (divergence C): `terms` on the `text` field `NOM`
/// is ES 8.6.1's 400 fielddata error; the same aggregation on the keyword
/// sub-field `NOM.raw` answers buckets. `cardinality`, `date_histogram`
/// and `composite` sources go through the same fielddata check.
#[tokio::test]
async fn aggregation_on_text_field_answers_es_400() {
    let router = deces_router().await;
    for aggs in [
        json!({"noms": {"terms": {"field": "NOM", "size": 20000}}}),
        json!({"n": {"cardinality": {"field": "NOM"}}}),
        json!({"c": {"composite": {"sources": [{"nom": {"terms": {"field": "NOM"}}}]}}}),
    ] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/deces/_search",
            "application/json",
            json!({"size": 0, "aggs": aggs}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{aggs}: {body}");
        assert_eq!(body, es_text_sort_error("NOM"), "{aggs}");
    }
    let (status, body) = call(
        &router,
        Method::POST,
        "/deces/_search",
        "application/json",
        json!({"size": 0, "aggs": {"noms": {"terms": {"field": "NOM.raw"}}}}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body["aggregations"]["noms"]["buckets"]
            .as_array()
            .map(Vec::len),
        Some(2)
    );
}

// ES 7.17 FieldSortBuilder and ScoreSortBuilder use independent ObjectParsers.
// The location of an unknown option is the opening quote of its name.
#[tokio::test]
async fn unknown_sort_options_have_request_errors() {
    let router = deces_router().await;
    for (field, option, parser, hint) in [
        (
            "NOM.raw",
            "unmapped_typ",
            "field_sort",
            " did you mean [unmapped_type]?",
        ),
        ("NOM.raw", "bogus", "field_sort", ""),
        ("_score", "missing", "_score", ""),
        ("_score", "mode", "_score", ""),
        ("_score", "unmapped_type", "_score", ""),
    ] {
        let request = format!(
            r#"{{"sort":[{{"{field}":{{
  "{option}":"min"}}}}]}}"#
        );
        let (status, body) = call(
            &router,
            Method::POST,
            "/deces/_search",
            "application/json",
            request,
        )
        .await;
        let reason = format!("[2:3] [{parser}] unknown field [{option}]{hint}");
        let cause = json!({"type":"x_content_parse_exception","reason":reason});
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        assert_eq!(
            body,
            json!({"error":{"root_cause":[cause],"type":cause["type"],"reason":reason},"status":400})
        );
    }
    let (status, body) = call(
        &router,
        Method::POST,
        "/deces/_search",
        "application/json",
        r#"{"sort":{"NOM.raw":{"nested":{"path":"name"}}}}"#.into(),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        body["error"]["reason"],
        "nested sort is not supported by Surch"
    );
}

// ES 7.17 SearchExecutionContext.buildAnonymousFieldType and TextFieldMapper.
#[tokio::test]
async fn unmapped_sort_type_must_resolve_to_a_sortable_field() {
    let router = deces_router().await;
    for (ty, reason) in [
        ("oops", "No mapper found for type [oops]".to_owned()),
        (
            "object",
            "Mapper for type [object] must be a leaf field".to_owned(),
        ),
        (
            "text",
            fielddata_reason("__anonymous_")
                .split_once(". ")
                .unwrap()
                .1
                .to_owned(),
        ),
    ] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/deces/_search",
            "application/json",
            json!({"sort":{"absent":{"unmapped_type":ty}}}).to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ty}: {body}");
        assert_eq!(body["status"], 400);
        assert_eq!(body["error"]["type"], "search_phase_execution_exception");
        assert_eq!(
            body["error"]["root_cause"][0],
            json!({"type":"illegal_argument_exception","reason":reason})
        );
    }
    let (status, body) = call(
        &router,
        Method::POST,
        "/deces/_search",
        "application/json",
        json!({"sort":{"NOM.raw":{"unmapped_type":"text"}}}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
}

#[tokio::test]
async fn unsortable_anonymous_mappers_fail_only_for_absent_fields() {
    let router = deces_router().await;
    for (ty, kind, reason) in [
        ("percolator", "illegal_argument_exception", "Fielddata is not supported on field [__anonymous_] of type [percolator]"),
        ("dense_vector", "mapper_parsing_exception", "Missing required parameter [dims] for field [__anonymous_]"),
        ("join", "illegal_argument_exception", "Fielddata is not supported on field [__anonymous_] of type [join]"),
        ("nested", "illegal_argument_exception", "Mapper for type [nested] must be a leaf field"),
        ("geo_shape", "illegal_argument_exception", "can't sort on geo_shape field without using specific sorting feature, like geo_distance"),
        ("geo_point", "illegal_argument_exception", "can't sort on geo_point or point field without using specific sorting feature, like geo_distance"),
        ("rank_feature", "illegal_argument_exception", "[rank_feature] fields do not support sorting, scripting or aggregating"),
        ("alias", "mapper_parsing_exception", "The [path] property must be specified for field [__anonymous_]."),
    ] {
        let (status, body) = search(&router, json!({"absent":{"unmapped_type":ty}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{ty}: {body}");
        assert_eq!(body["error"]["type"], "search_phase_execution_exception");
        let cause = json!({"type":kind,"reason":reason});
        assert_eq!(body["error"]["root_cause"][0], cause, "{ty}");
        assert_eq!(body["error"]["failed_shards"][0]["reason"], cause);
        let (status, body) = search(&router, json!({"NOM.raw":{"unmapped_type":ty}})).await;
        assert_eq!(status, StatusCode::OK, "{ty}: {body}");
        assert_eq!(body["hits"]["hits"][0]["sort"], json!(["DURAND"]));
    }
}

// ES 7 MultiValueMode uses all numeric doc values, including duplicates.
// [2, 2, 8] gives avg 4, sum 12 and median 2. Until the column exposes
// that sequence, a client must be able to diagnose every refusal.
#[tokio::test]
async fn aggregate_sort_modes_report_the_numeric_doc_values_gap() {
    let router = app_router();
    let (status, _) = call(
        &router,
        Method::PUT,
        "/numbers",
        "application/json",
        json!({"mappings":{"properties":{"n":{"type":"long"}}}}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(
        &router,
        Method::PUT,
        "/numbers/_doc/1",
        "application/json",
        json!({"n":[2,2,8]}).to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    for mode in ["avg", "sum", "median"] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/numbers/_search",
            "application/json",
            json!({"sort":[{"n":{"mode":mode}}]}).to_string(),
        )
        .await;
        let reason = format!("sort mode [{mode}] is not supported by Surch");
        let cause = json!({"type":"parsing_exception","reason":reason});
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            body,
            json!({"error":{"root_cause":[cause],"type":"parsing_exception","reason":reason},"status":400})
        );
    }
}

async fn search(router: &Router, sort: Value) -> (StatusCode, Value) {
    call(
        router,
        Method::POST,
        "/deces/_search",
        "application/json",
        json!({"sort":sort}).to_string(),
    )
    .await
}

#[tokio::test]
async fn numeric_date_sorts_use_target_units_and_preserve_nanosecond_order() {
    let router = deces_router().await;
    for (sort, expected) in [
        (
            json!({"ts_long":{"numeric_type":"date","format":"yyyy-MM-dd"}}),
            json!("2020-01-02"),
        ),
        (
            json!({"ts_long":{"numeric_type":"date"}}),
            json!(1577923200123_i64),
        ),
        (
            json!({"ts_ns":{"numeric_type":"date_nanos"}}),
            json!(1609459200123456789_i64),
        ),
        (
            json!({"ts_ns":{"numeric_type":"date_nanos","format":"strict_date_optional_time_nanos"}}),
            json!("2021-01-01T00:00:00.123456789Z"),
        ),
        (
            json!({"ts_ns":{"numeric_type":"date_nanos","format":"epoch_millis"}}),
            json!("1609459200123.456789"),
        ),
        (
            json!({"ratio":{"numeric_type":"date","format":"epoch_millis"}}),
            json!("1"),
        ),
    ] {
        let (status, body) = search(&router, json!([sort,{"AGE_DECES":"desc"}])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["hits"]["hits"][0]["sort"][0], expected, "{sort}");
        if sort.get("ts_ns").is_some() {
            assert_eq!(body["hits"]["hits"][0]["_id"], "2");
        }
    }
}

#[tokio::test]
async fn date_sort_patterns_follow_the_utc_formatter() {
    let router = deces_router().await;
    for (format, expected) in [
        (
            "dd-MM-uuuu 'at' H:m:s.SSS xxx",
            "02-01-2020 at 0:0:0.123 +00:00",
        ),
        ("yy/M/d 'o''clock' '' X", "20/1/2 o'clock ' Z"),
        (
            "HHmmss.SSSSSSSSSxxxx||epoch_millis",
            "000000.123000000+0000",
        ),
        ("yyyy MM dd ZZZZ", "2020 01 02 GMT"),
        ("strict_year_month", "2020-01"),
    ] {
        let (status, body) = search(
            &router,
            json!({"ts_long":{"numeric_type":"date","format":format}}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{format}: {body}");
        assert_eq!(
            body["hits"]["hits"][0]["sort"],
            json!([expected]),
            "{format}"
        );
    }
    for format in [
        "EEEE, MMMM d",
        "YYYY-'W'ww",
        "yyyy-MM-dd[ HH:mm]",
        "yyyy-MM-dd 'open",
        "SSSSSSSSSS",
    ] {
        let (status, body) = search(&router, json!({"when":{"format":format}})).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{format}: {body}");
        assert_eq!(
            body["error"]["root_cause"][0],
            json!({
                "type":"illegal_argument_exception",
                "reason":format!("[format] [{format}] on [when] is not supported by Surch")
            })
        );
    }
}

#[tokio::test]
async fn numeric_type_and_date_format_render_the_selected_key() {
    let router = deces_router().await;
    for (sort, expected) in [
        (
            json!({"AGE_DECES":{"order":"desc","numeric_type":"long"}}),
            json!(91),
        ),
        (json!({"ratio":{"numeric_type":"double"}}), json!(1.5)),
        (json!({"AGE_DECES":{"numeric_type":"double"}}), json!(84.0)),
        (json!({"ratio":{"numeric_type":"long"}}), json!(1)),
        (
            json!({"when":{"numeric_type":"date","format":"yyyy-MM-dd"}}),
            json!("2020-01-02"),
        ),
        (
            json!({"when":{"format":"strict_date_optional_time"}}),
            json!("2020-01-02T00:00:00.000Z"),
        ),
    ] {
        let (status, body) = search(&router, json!([sort])).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["hits"]["hits"][0]["sort"], json!([expected]));
    }
    let (status, body) = search(
        &router,
        json!([{"ratio":{"numeric_type":"long"}},{"AGE_DECES":"desc"}]),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"]["hits"][0]["sort"], json!([1, 91]));
    for (sort, option) in [
        (json!({"NOM.raw":{"numeric_type":"long"}}), "numeric_type"),
        (json!({"AGE_DECES":{"format":"yyyy"}}), "format"),
        (json!({"when":{"format":"unsupported"}}), "format"),
        (
            json!({"when":{"numeric_type":"date_nanos"}}),
            "numeric_type",
        ),
    ] {
        let (status, body) = search(&router, sort).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let reason = body["error"]["root_cause"][0]["reason"].as_str().unwrap();
        assert!(
            reason.contains(option) && reason.ends_with("is not supported by Surch"),
            "{body}"
        );
    }
}

#[tokio::test]
async fn unmapped_type_is_only_resolved_for_an_absent_field() {
    let router = deces_router().await;
    let (status, body) = search(&router, json!([{"NOM.raw":{"unmapped_type":"oops"}}])).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"]["hits"][0]["sort"], json!(["DURAND"]));
    let (status, body) = search(
        &router,
        json!({"absent":{"unmapped_type":"date_nanos","numeric_type":"date_nanos"}}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["hits"]["hits"][0]["sort"], json!([i64::MAX]));
    for (ty, missing) in [
        ("date_nanos", json!(i64::MAX)),
        ("unsigned_long", json!(u64::MAX)),
        ("half_float", json!("Infinity")),
        ("scaled_float", json!("Infinity")),
        ("ip", Value::Null),
        ("wildcard", Value::Null),
        ("version", Value::Null),
        ("constant_keyword", Value::Null),
        ("integer_range", Value::Null),
    ] {
        let (status, body) = search(
            &router,
            json!([{"absent":{"unmapped_type":ty}}, {"AGE_DECES":"desc"}]),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{ty} {body}");
        assert_eq!(
            body["hits"]["hits"][0]["sort"],
            json!([missing, 91]),
            "{ty}"
        );
        assert_eq!(
            body["hits"]["hits"][1]["sort"],
            json!([missing, 84]),
            "{ty}"
        );
    }
}

#[tokio::test]
async fn special_sort_keys_report_the_unsupported_sort() {
    let router = deces_router().await;
    for key in ["_geo_distance", "_script"] {
        let (status, body) = search(&router, json!([{(key):{"field":"value"}}])).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let reason = format!("{key} sort is not supported by Surch");
        assert_eq!(
            body["error"]["root_cause"][0],
            json!({"type":"parsing_exception","reason":reason})
        );
    }
}

#[tokio::test]
async fn inert_search_sections_and_explain_false_are_accepted() {
    let router = deces_router().await;
    for request in [
        json!({"explain":false}),
        json!({"script_fields":{},"suggest":{},"rescore":[],"profile":false,"explain":false}),
    ] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/deces/_search",
            "application/json",
            request.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["hits"]["total"]["value"], 2);
        assert!(body["hits"]["hits"][0].get("_explanation").is_none());
        let (status, multi) = call(
            &router,
            Method::POST,
            "/_msearch",
            "application/x-ndjson",
            format!("{{\"index\":\"deces\"}}\n{request}\n"),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(multi["responses"][0]["status"], 200, "{multi}");
        assert_eq!(multi["responses"][0]["hits"], body["hits"]);
    }
}

#[tokio::test]
async fn rejected_sections_have_stable_es_errors() {
    let router = deces_router().await;
    for (request, reason) in [
        (
            json!({"search_after":[]}),
            "Values must contains at least one value.",
        ),
        (
            json!({"collapse":null}),
            "Unknown key for a VALUE_NULL in [collapse].",
        ),
        (
            json!({"profile":true,"collapse":{"field":"NOM.raw"}}),
            "collapse is not supported by Surch",
        ),
        (
            json!({"collapse":{"field":"NOM.raw"},"profile":true}),
            "collapse is not supported by Surch",
        ),
    ] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/deces/_search",
            "application/json",
            request.to_string(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["root_cause"][0]["reason"], reason, "{body}");
    }
}

#[tokio::test]
async fn sort_errors_follow_option_and_clause_order() {
    let router = deces_router().await;
    for (request, expected) in [
        (
            r#"{"sort":[{"NOM":{"order":"bogus","bogus":1}}]}"#,
            "No enum constant org.elasticsearch.search.sort.SortOrder.BOGUS",
        ),
        (
            r#"{"sort":[{"NOM":{"bogus":1,"order":"bogus"}}]}"#,
            "[1:18] [field_sort] unknown field [bogus]",
        ),
        (
            r#"{"sort":["_score",{"NOM":{"order":"asc"}},{"NOM":{
  "order":"bogus"}}]}"#,
            "No enum constant org.elasticsearch.search.sort.SortOrder.BOGUS",
        ),
    ] {
        let (status, body) = call(
            &router,
            Method::POST,
            "/deces/_search",
            "application/json",
            request.into(),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["reason"], expected, "{body}");
        if request.contains('\n') {
            assert_eq!(body["error"]["line"], 2);
            assert_eq!(body["error"]["col"], 11);
        }
    }
}
