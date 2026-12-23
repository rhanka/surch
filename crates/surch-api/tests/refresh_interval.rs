//! T-vis (lot M5): what each read API sees of a write, for every refresh
//! policy and every `refresh` parameter, over the HTTP router. An index that
//! does not set `index.refresh_interval` must answer as it always did.

use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    Router,
};
use serde_json::{json, Value};
use surch_api::{app_router_with_state, state::AppState, AppRouterState};
use tokio::sync::Semaphore;
use tower::ServiceExt;

/// An interval no test lasts long enough to see the end of.
const LONG: &str = "1h";

async fn call(router: &Router, method: Method, path: &str, body: &str) -> (StatusCode, Value) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .expect("a request");
    let response = router.clone().oneshot(request).await.expect("an answer");
    let status = response.status();
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
    (status, body)
}

async fn ok(router: &Router, method: Method, path: &str, body: Value) -> Value {
    let body = match body {
        Value::Null => String::new(),
        Value::String(raw) => raw,
        body => body.to_string(),
    };
    let (status, answer) = call(router, method, path, &body).await;
    assert!(status.is_success(), "{path}: {status} {answer}");
    answer
}

fn router_of(app: &AppState) -> Router {
    app_router_with_state(AppRouterState {
        app: app.clone(),
        ..Default::default()
    })
}

/// The index `docs`, with `interval` as its refresh interval if there is one.
async fn index_with(interval: Option<Value>) -> (Router, AppState) {
    let app = AppState::default();
    let router = router_of(&app);
    let settings = interval.map_or(
        json!({}),
        |value| json!({"index": {"refresh_interval": value}}),
    );
    let mappings = json!({"properties": {"tag": {"type": "keyword"}, "n": {"type": "integer"}}});
    let body = json!({"settings": settings, "mappings": mappings});
    ok(&router, Method::PUT, "/docs", body).await;
    (router, app)
}

/// Documents the search APIs see. They must agree, whatever they see.
async fn searchable(router: &Router) -> u64 {
    let seen = seen_by_each_api(router).await;
    let (_, first) = seen[0];
    for (api, count) in seen {
        assert_eq!(count, first, "{api}");
    }
    first
}

/// Documents each search API sees, one request after the other.
async fn seen_by_each_api(router: &Router) -> Vec<(&'static str, u64)> {
    let total = |answer: &Value| {
        let total = &answer["hits"]["total"];
        total["value"].as_u64().or(total.as_u64()).expect("a total")
    };
    let search = |query: Value| json!({"track_total_hits": true, "size": 1000, "query": query});
    let all = search(json!({"match_all": {}}));
    let answer = ok(router, Method::POST, "/docs/_search", all.clone()).await;
    let hits = answer["hits"]["hits"].as_array().unwrap().len() as u64;
    let mut seen = vec![("match_all search", total(&answer)), ("hits", hits)];

    let term = json!({"term": {"tag": "a"}});
    let answer = ok(router, Method::POST, "/docs/_search", search(term.clone())).await;
    seen.push(("term search", total(&answer)));
    let answer = ok(router, Method::POST, "/docs/_count", Value::Null).await;
    seen.push(("_count", answer["count"].as_u64().unwrap()));
    let answer = ok(router, Method::POST, "/docs/_count", json!({"query": term})).await;
    seen.push(("_count of a query", answer["count"].as_u64().unwrap()));
    let aggs = json!({"size": 0, "aggs": {"tags": {"terms": {"field": "tag"}}}});
    let answer = ok(router, Method::POST, "/docs/_search", aggs).await;
    let buckets = answer["aggregations"]["tags"]["buckets"]
        .as_array()
        .unwrap();
    let counted: u64 = buckets
        .iter()
        .map(|b| b["doc_count"].as_u64().unwrap())
        .sum();
    seen.push(("aggregation", counted));
    let answer = ok(router, Method::POST, "/docs/_search?scroll=1m", all).await;
    seen.push(("scroll", total(&answer)));
    let answer = ok(
        router,
        Method::GET,
        "/_cat/count/docs?format=json",
        Value::Null,
    )
    .await;
    let count = answer[0]["count"].as_str().unwrap().parse().unwrap();
    seen.push(("_cat/count", count));
    seen
}

/// Reads by `_id` see every acknowledged write, whatever the policy.
async fn assert_realtime(router: &Router, id: &str, n: Option<u64>) {
    let (status, answer) = call(router, Method::GET, &format!("/docs/_doc/{id}"), "").await;
    assert_eq!(status == StatusCode::OK, n.is_some(), "GET {id}");
    if let Some(n) = n {
        assert_eq!(answer["_source"]["n"], json!(n), "GET {id}");
    }
    let answer = ok(router, Method::POST, "/docs/_mget", json!({"ids": [id]})).await;
    assert_eq!(answer["docs"][0]["found"], json!(n.is_some()), "_mget {id}");
}

fn bulk(ids: std::ops::Range<usize>) -> Value {
    let lines = ids.map(|id| {
        let action = json!({"index": {"_index": "docs", "_id": format!("b{id}")}});
        format!("{action}\n{}\n", json!({"tag": "a", "n": id}))
    });
    Value::String(lines.collect())
}

/// Every policy, `refresh` parameter and write API. `shown` says whether a
/// search sees the write once it is answered.
#[tokio::test]
async fn visibility_matrix() {
    let on_read = [None, Some(Value::Null)];
    let explicit = [json!(LONG), json!("-1"), json!(-1), json!("0s")];
    let policies = on_read.into_iter().chain(explicit.into_iter().map(Some));
    for policy in policies {
        let realtime = matches!(policy, None | Some(Value::Null));
        for refresh in [
            "",
            "refresh=false",
            "refresh=true",
            "refresh",
            "refresh=wait_for",
        ] {
            if policy == Some(json!(LONG)) && refresh == "refresh=wait_for" {
                // Would wait for the ticker: see the test below.
                continue;
            }
            let shown = realtime || !matches!(refresh, "" | "refresh=false");
            let context = format!("{policy:?} with [{refresh}]");
            let (router, _app) = index_with(policy.clone()).await;
            let mut expected = 0;
            let mut written = 0;

            let doc = json!({"tag": "a", "n": 1});
            let path = format!("/docs/_doc/d1?{refresh}");
            ok(&router, Method::PUT, &path, doc).await;
            assert_realtime(&router, "d1", Some(1)).await;
            written += 1;
            expected += u64::from(shown);
            assert_eq!(searchable(&router).await, expected, "index, {context}");

            ok(
                &router,
                Method::POST,
                &format!("/_bulk?{refresh}"),
                bulk(0..3),
            )
            .await;
            assert_realtime(&router, "b2", Some(2)).await;
            written += 3;
            expected += 3 * u64::from(shown);
            assert_eq!(searchable(&router).await, expected, "_bulk, {context}");

            let path = format!("/docs/_update/d1?{refresh}");
            ok(&router, Method::POST, &path, json!({"doc": {"n": 7}})).await;
            assert_realtime(&router, "d1", Some(7)).await;
            assert_eq!(searchable(&router).await, expected, "_update, {context}");
            let changed = json!({"query": {"term": {"n": 7}}});
            let answer = ok(&router, Method::POST, "/docs/_count", changed).await;
            assert_eq!(answer["count"], json!(u64::from(shown)), "{context}");

            let path = format!("/docs/_doc/b0?{refresh}");
            ok(&router, Method::DELETE, &path, Value::Null).await;
            assert_realtime(&router, "b0", None).await;
            written -= 1;
            expected -= u64::from(shown);
            assert_eq!(searchable(&router).await, expected, "delete, {context}");

            ok(&router, Method::POST, "/docs/_refresh", Value::Null).await;
            assert_eq!(searchable(&router).await, written, "_refresh, {context}");
        }
    }
}

/// `true` once `done` is, `false` after a generous delay.
async fn eventually(mut done: impl AsyncFnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if done().await {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    false
}

/// Whether every search API ends up seeing `expected` documents, without a
/// request that publishes them.
///
/// One API is not enough to tell: a periodic publish shows the new documents,
/// then drops the cached answers. In between, `_count`, which is never cached,
/// is ahead of a `_search` answered from the cache. The others are asked only
/// once `_count` is there: each round of them opens a scroll.
async fn eventually_searchable(router: &Router, expected: u64) -> bool {
    eventually(async || {
        if searchable_total(router).await != expected {
            return false;
        }
        let seen = seen_by_each_api(router).await;
        seen.iter().all(|&(_, count)| count == expected)
    })
    .await
}

#[tokio::test]
async fn an_interval_publishes_periodically() {
    let (router, _app) = index_with(Some(json!("50ms"))).await;
    for round in 0..3 {
        ok(
            &router,
            Method::POST,
            "/_bulk",
            bulk(round * 10..round * 10 + 10),
        )
        .await;
        let expected = (round as u64 + 1) * 10;
        let shown = eventually_searchable(&router, expected).await;
        assert!(shown, "round {round}: never published");
        assert_eq!(searchable(&router).await, expected);
    }
}

async fn searchable_total(router: &Router) -> u64 {
    let answer = ok(router, Method::POST, "/docs/_count", Value::Null).await;
    answer["count"].as_u64().unwrap()
}

#[tokio::test]
async fn wait_for_answers_at_the_next_periodic_publish() {
    // The search queue holds two requests per core: more searches at once may be
    // refused.
    let searches = Arc::new(Semaphore::new(2));
    let (router, app) = index_with(Some(json!("400ms"))).await;
    // Many at once wait for the same publish, and occupy no thread.
    let started = Instant::now();
    let mut writes = Vec::new();
    for id in 0..200 {
        let (router, app) = (router.clone(), app.clone());
        let searches = Arc::clone(&searches);
        writes.push(tokio::spawn(async move {
            let path = format!("/docs/_doc/w{id}?refresh=wait_for");
            let written = ok(&router, Method::PUT, &path, json!({"tag": "a", "n": id})).await;
            // At once, without the queue: reading the count publishes nothing,
            // and the writes, all of them new documents, are published in the
            // order of their numbers.
            assert!(
                app.count("docs") > written["_seq_no"].as_u64().expect("a number"),
                "answered before it was published"
            );
            let _turn = searches.acquire().await.unwrap();
            let seen = ok(
                &router,
                Method::POST,
                "/docs/_count",
                json!({"query": {"term": {"n": id}}}),
            );
            assert_eq!(
                seen.await["count"],
                json!(1),
                "answered before it was published"
            );
        }));
    }
    for write in writes {
        write.await.unwrap();
    }
    assert!(started.elapsed() < Duration::from_secs(20));
    assert_eq!(searchable(&router).await, 200);
}

/// A request that waits must not outlive what it waits for.
#[tokio::test]
async fn wait_for_ends_when_the_policy_changes_or_the_index_goes() {
    for delete in [false, true] {
        let (router, _app) = index_with(Some(json!(LONG))).await;
        let write = {
            let router = router.clone();
            tokio::spawn(async move {
                let path = "/docs/_doc/d1?refresh=wait_for";
                ok(&router, Method::PUT, path, json!({"tag": "a"})).await
            })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!write.is_finished(), "nothing published it");
        if delete {
            ok(&router, Method::DELETE, "/docs", Value::Null).await;
        } else {
            let settings = json!({"index": {"refresh_interval": "-1"}});
            ok(&router, Method::PUT, "/docs/_settings", settings).await;
        }
        let answer = tokio::time::timeout(Duration::from_secs(20), write).await;
        assert_eq!(
            answer.expect("answered").unwrap()["result"],
            json!("created")
        );
    }
}

#[tokio::test]
async fn settings_change_the_policy_of_a_live_index() {
    let (router, _app) = index_with(None).await;
    let set = async |value: Value| {
        let settings = json!({"index": {"refresh_interval": value}});
        ok(&router, Method::PUT, "/docs/_settings", settings).await;
    };
    ok(&router, Method::POST, "/_bulk", bulk(0..5)).await;
    assert_eq!(searchable(&router).await, 5);

    set(json!("-1")).await;
    ok(&router, Method::POST, "/_bulk", bulk(5..10)).await;
    assert_eq!(searchable(&router).await, 5);
    // The same requests again, answered from the cache if it kept them.
    assert_eq!(searchable(&router).await, 5);

    set(json!("50ms")).await;
    ok(&router, Method::POST, "/_bulk", bulk(10..15)).await;
    assert!(eventually_searchable(&router, 15).await);
    assert_eq!(searchable(&router).await, 15);

    set(json!(LONG)).await;
    ok(&router, Method::POST, "/_bulk", bulk(15..20)).await;
    assert_eq!(searchable(&router).await, 15);

    // Back to the default: reads publish again, cached answers are dropped.
    set(Value::Null).await;
    assert_eq!(searchable(&router).await, 20);
    ok(&router, Method::POST, "/_bulk", bulk(20..25)).await;
    assert_eq!(searchable(&router).await, 25);
}

#[tokio::test]
async fn unusable_intervals_are_refused() {
    let app = AppState::default();
    let router = router_of(&app);
    for value in [
        json!("5"),
        json!(5),
        json!("soon"),
        json!("-2"),
        json!(true),
    ] {
        let body = json!({"settings": {"refresh_interval": value}}).to_string();
        let (status, answer) = call(&router, Method::PUT, "/refused", &body).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{value}: {answer}");
        assert_eq!(answer["error"]["type"], json!("illegal_argument_exception"));
    }
    ok(&router, Method::PUT, "/docs", json!({})).await;
    let body = json!({"index.refresh_interval": "1 parsec"}).to_string();
    let (status, _) = call(&router, Method::PUT, "/docs/_settings", &body).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    ok(&router, Method::PUT, "/docs/_doc/1", json!({"tag": "a"})).await;
    assert_eq!(
        searchable_total(&router).await,
        1,
        "the policy did not change"
    );
}

/// Every spelling Elasticsearch accepts, from a template too, where the
/// interval of the request replaces the one of the template.
#[tokio::test]
async fn the_policy_is_found_wherever_the_interval_is_set() {
    let spellings = [
        json!({"refresh_interval": "-1"}),
        json!({"index": {"refresh_interval": "-1"}}),
        json!({"index.refresh_interval": "-1"}),
    ];
    for spelling in &spellings {
        let router = router_of(&AppState::default());
        ok(&router, Method::PUT, "/docs", json!({"settings": spelling})).await;
        ok(&router, Method::PUT, "/docs/_doc/1", json!({"tag": "a"})).await;
        assert_eq!(searchable_total(&router).await, 0, "{spelling}");
        for other in &spellings {
            let router = router_of(&AppState::default());
            let mut template = json!({"template": {"settings": other}});
            template["index_patterns"] = json!(["docs*"]);
            ok(&router, Method::PUT, "/_index_template/t", template).await;
            // Created by the write: the template alone sets the policy.
            ok(&router, Method::PUT, "/docs/_doc/1", json!({"tag": "a"})).await;
            assert_eq!(searchable_total(&router).await, 0, "template {other}");
            let settings = json!(spelling.to_string().replace("-1", "50ms"));
            let settings: Value = serde_json::from_str(settings.as_str().unwrap()).unwrap();
            ok(
                &router,
                Method::PUT,
                "/docs2",
                json!({"settings": settings}),
            )
            .await;
            ok(&router, Method::PUT, "/docs2/_doc/1", json!({"tag": "a"})).await;
            let count = async || ok(&router, Method::GET, "/docs2/_count", Value::Null).await;
            let shown = eventually(async || count().await["count"] == json!(1)).await;
            assert!(shown, "{settings} over {other}");
        }
    }
}
