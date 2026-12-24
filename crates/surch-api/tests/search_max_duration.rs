//! `SURCH_SEARCH_MAX_DURATION_MS` over HTTP: a heavy search that sets no
//! `timeout` is interrupted by the server, and its worker serves the next one.
//!
//! One test, one process: the environment is global.

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use surch_api::{
    app_router_with_state,
    state::{DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};

const LIMIT: Duration = Duration::from_millis(50);
/// Two million JSON values to parse for a full scan: several times the limit
/// on any machine.
const DOCS: usize = 4_000;
const VALUES: usize = 500;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_heavy_search_without_timeout_stops_at_the_server_limit() {
    std::env::set_var(
        "SURCH_SEARCH_MAX_DURATION_MS",
        LIMIT.as_millis().to_string(),
    );
    std::env::set_var("SURCH_SEARCH_THREADS", "1");
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    for chunk in (0..DOCS).collect::<Vec<_>>().chunks(1_000) {
        let writes = chunk
            .iter()
            .map(|id| DocumentWriteOperation::Index {
                index: "people".to_owned(),
                id: id.to_string(),
                source: json!({"part": "large", "values": vec![7; VALUES]}),
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    }
    state.refresh_index("people").unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app_router_with_state(shared))
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let post = |path: &str, body: String| client.post(format!("{base}{path}")).body(body);
    // `wildcard` has no postings path: both endpoints read every document.
    let heavy = json!({"query": {"wildcard": {"part": {"value": "none*"}}}}).to_string();

    for path in ["/people/_search?request_cache=false", "/people/_count"] {
        let started = Instant::now();
        let response = post(path, heavy.clone()).send().await.unwrap();
        assert_eq!(response.status(), 504, "{path}");
        assert!(started.elapsed() >= LIMIT, "{path}");
        let error: Value = response.json().await.unwrap();
        assert_eq!(error["status"], 504, "{path}");
        assert_eq!(error["error"]["type"], "timeout_exception", "{path}");
    }

    // Each item of an `_msearch` has its own limit.
    let items = post("/people/_msearch", format!("{{}}\n{heavy}\n"))
        .send()
        .await
        .unwrap();
    assert_eq!(items.status(), 200);
    let items: Value = items.json().await.unwrap();
    assert_eq!(items["responses"][0]["status"], 504);

    let metrics = client
        .get(format!("{base}/_prometheus_metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    assert!(
        metrics.contains("surch_search_cancelled_total{cause=\"server_deadline\"} 3"),
        "{metrics}"
    );

    // The only worker is free again.
    let after = post("/people/_count", String::new()).send().await.unwrap();
    assert_eq!(after.status(), 200);
    let after: Value = after.json().await.unwrap();
    assert_eq!(after["count"], DOCS);
}
