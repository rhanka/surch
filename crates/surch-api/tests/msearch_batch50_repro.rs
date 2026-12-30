//! Bounded diagnostic for the second matchID replay's fast _msearch failures.
//! Run this test in CI with --nocapture to retain the journal even on success.
//! The response cache used by _search is bypassed by _msearch's item handler.
//! The executor still reserves a count and NDJSON bytes per admitted envelope.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    future::{poll_fn, Future},
    path::PathBuf,
    sync::Arc,
    task::Poll,
    time::{Duration, Instant},
};

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    response::Response,
    Router,
};
use serde::Serialize;
use serde_json::{json, Value};
use tokio::{sync::Barrier, task::JoinSet};
use tower::ServiceExt;

const INDEX: &str = "batch-replay";
const DOCS: usize = 240;
const ERROR_BODY_BYTES: usize = 768;
const TIGHT_QUEUE: usize = 2; // Default queue capacity with one search worker.
const ROOMY_QUEUE: usize = 32 * 32 + 1; // Covers every child of 32 envelopes.
const REQUEST_DEADLINE: Duration = Duration::from_secs(10);
const FRESH_BUDGET: usize = 0;
const REPEATED_BUDGET: usize = 0;
const BATCH_PATH: &str = "/batch-replay/_msearch";
const SEARCH_PATH: &str = "/batch-replay/_search";

#[derive(Clone, Copy, Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Regime {
    Fresh,
    Repeated,
    Control,
}

#[derive(Clone, Copy, Serialize)]
struct Case {
    name: &'static str,
    regime: Regime,
    batch_size: usize,
    concurrency: usize,
    queue_capacity: usize,
    max_concurrent_searches: Option<usize>,
}

#[derive(Serialize)]
struct Failure {
    case: Case,
    batch: usize,
    // Zero-based item position. null identifies an envelope failure.
    position: Option<usize>,
    http_status: Option<u16>,
    item_status: Option<u64>,
    error_type: String,
    error_body: String,
    truncated: bool,
    elapsed_ms: u128,
    signal: &'static str,
}

#[derive(Serialize)]
struct Summary {
    case: Case,
    queries_sent: usize,
    failed_responses: usize,
    affected_queries: usize,
    budget: usize,
    signals: BTreeMap<&'static str, usize>,
    response_cache_hits: u64,
    wall_ms: u128,
}

#[derive(Default)]
struct Report {
    journal: Vec<Failure>,
    summaries: Vec<Summary>,
    checks: Vec<String>,
    scalar_cache_hits: u64,
}

async fn post(router: &Router, path: &str, content_type: &str, body: String) -> Response {
    router
        .clone()
        .oneshot(
            Request::post(path)
                .header("content-type", content_type)
                .body(Body::from(body))
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn send_batch(router: &Router, path: &str, body: String) -> Response {
    post(router, path, "application/x-ndjson", body).await
}

async fn fixture(queue_capacity: usize) -> Router {
    // This integration binary contains a single test. Each router captures its
    // executor settings at construction, before this process changes them again.
    std::env::set_var("SURCH_SEARCH_THREADS", "1");
    std::env::set_var("SURCH_SEARCH_QUEUE_CAPACITY", queue_capacity.to_string());
    std::env::set_var("SURCH_SEARCH_QUEUE_BYTES", (16 * 1024 * 1024).to_string());
    let router = surch_api::app_router();
    let mapping = json!({"mappings": {"properties": {
        "name": {"type": "text"},
        "city": {"type": "keyword"},
        "birth": {"type": "date", "format": "yyyyMMdd"},
    }}});
    let created = router
        .clone()
        .oneshot(
            Request::put(format!("/{INDEX}"))
                .header("content-type", "application/json")
                .body(Body::from(mapping.to_string()))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::OK);
    let mut bulk = String::new();
    for id in 0..DOCS {
        let action = json!({"index": {"_index": INDEX, "_id": id.to_string()}});
        let document = json!({
            "name": if id % 2 == 0 { "martin jules" } else { "jules martin" },
            "city": if id % 3 == 0 { "paris" } else { "lyon" },
            "birth": format!("198001{:02}", id % 24 + 1),
        });
        writeln!(bulk, "{action}\n{document}").unwrap();
    }
    let response = post(&router, "/_bulk?refresh=true", "application/x-ndjson", bulk).await;
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let body: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(body["errors"], false, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), DOCS);
    router
}

fn query(slot: usize, variant: usize) -> Value {
    json!({
        "size": 2,
        "_source": false,
        "query": {"bool": {
            "must": [
                {"range": {"birth": {
                    "gte": format!("198001{:02}", slot % 12 + 1),
                    "lte": "19800124"
                }}}
            ],
            "should": [
                {"span_first": {"match": {"span_term": {"name": "martin"}}, "end": 1}},
                {"term": {"city": "paris"}},
                // Keep the workload identical between regimes while giving
                // each fresh request a distinct DSL body on a real field.
                {"term": {"city": format!("probe{variant:05}")}}
            ],
            "minimum_should_match": 1
        }}
    })
}

fn batch_body(case: Case, batch: usize, fresh_offset: usize) -> String {
    let mut body = String::new();
    for position in 0..case.batch_size {
        let variant = match case.regime {
            Regime::Fresh => 1 + fresh_offset + batch * case.batch_size + position,
            Regime::Repeated | Regime::Control => 0,
        };
        writeln!(body, "{{}}\n{}", query(position, variant)).unwrap();
    }
    body
}

async fn metric(router: &Router, name: &str) -> u64 {
    let response = router
        .clone()
        .oneshot(
            Request::get("/_prometheus_metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    std::str::from_utf8(&bytes)
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        .map_or(0, |sample| sample.parse().unwrap())
}

async fn cache_hits(router: &Router) -> u64 {
    metric(router, "surch_search_cache_hit_total").await
}

fn bounded_body(body: &str) -> (&str, bool) {
    let mut end = body.len().min(ERROR_BODY_BYTES);
    while !body.is_char_boundary(end) {
        end -= 1;
    }
    (&body[..end], end < body.len())
}

impl Failure {
    fn new(
        case: Case,
        batch: usize,
        position: Option<usize>,
        statuses: (Option<u16>, Option<u64>),
        error_body: &str,
        parsed: &Value,
        elapsed: Duration,
    ) -> Self {
        let (http_status, item_status) = statuses;
        let error_type = parsed["error"]["type"].as_str().unwrap_or_else(|| {
            if parsed["timed_out"] == true {
                "timed_out"
            } else {
                "missing_engine_error_type"
            }
        });
        let reason = parsed["error"]["reason"].as_str().unwrap_or_default();
        let signal = match (item_status, http_status, error_type) {
            (_, None, _) => "harness_deadline",
            (Some(429), Some(200), "es_rejected_execution_exception")
                if reason.contains("queue capacity [") =>
            {
                "item_queue_full"
            }
            (None, Some(429), "es_rejected_execution_exception")
                if reason.contains("queue capacity [") =>
            {
                // Both branches in try_submit send exactly the same reason.
                "envelope_queue_or_in_flight"
            }
            (None, Some(429), "es_rejected_execution_exception")
                if reason.contains("queue byte budget [") =>
            {
                "envelope_queue_bytes"
            }
            _ => "other",
        };
        let (error_body, truncated) = bounded_body(error_body);
        Self {
            case,
            batch,
            position,
            http_status,
            item_status,
            error_type: error_type.to_owned(),
            error_body: error_body.to_owned(),
            truncated,
            elapsed_ms: elapsed.as_millis(),
            signal,
        }
    }
}

fn failed_item(item: &Value) -> bool {
    item["status"] != 200
        || item.get("error").is_some()
        || item["timed_out"] == true
        || item["hits"]["total"]["value"]
            .as_u64()
            .is_none_or(|hits| hits == 0)
}

async fn observe(
    case: Case,
    batch: usize,
    response: Option<Response>,
    elapsed: Duration,
) -> (usize, Vec<Failure>) {
    let Some(response) = response else {
        return (
            1,
            vec![Failure::new(
                case,
                batch,
                None,
                (None, None),
                "harness deadline expired before receiving an HTTP response",
                &Value::Null,
                elapsed,
            )],
        );
    };
    let status = response.status().as_u16();
    let bytes = match to_bytes(response.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return (
                1,
                vec![Failure::new(
                    case,
                    batch,
                    None,
                    (Some(status), None),
                    &format!("could not read HTTP body: {error}"),
                    &Value::Null,
                    elapsed,
                )],
            );
        }
    };
    let body = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    if status != 200 || !body["responses"].is_array() {
        return (
            1,
            vec![Failure::new(
                case,
                batch,
                None,
                (Some(status), None),
                &String::from_utf8_lossy(&bytes),
                &body,
                elapsed,
            )],
        );
    }

    let items = body["responses"].as_array().unwrap();
    let missing = case.batch_size.saturating_sub(items.len());
    let extra = items.len().saturating_sub(case.batch_size);
    let expected = missing
        + extra
        + items
            .iter()
            .take(case.batch_size)
            .filter(|item| failed_item(item))
            .count();
    let mut failures = Vec::new();
    for (position, item) in items.iter().enumerate() {
        if position >= case.batch_size || failed_item(item) {
            failures.push(Failure::new(
                case,
                batch,
                Some(position),
                (Some(status), item["status"].as_u64()),
                &item.to_string(),
                item,
                elapsed,
            ));
        }
    }
    for position in items.len()..case.batch_size {
        failures.push(Failure::new(
            case,
            batch,
            Some(position),
            (Some(status), None),
            "item missing from responses array",
            &Value::Null,
            elapsed,
        ));
    }
    (expected, failures)
}

impl Report {
    fn record_case(
        &mut self,
        case: Case,
        observations: Vec<(usize, Vec<Failure>)>,
        budget: usize,
        hits: u64,
        wall: Duration,
    ) {
        let mut signals = BTreeMap::new();
        let mut affected_queries = 0;
        let mut failed_responses = 0;
        let batch_count = observations.len();
        for (expected, failures) in observations {
            failed_responses += expected;
            for failure in failures {
                *signals.entry(failure.signal).or_insert(0) += 1;
                affected_queries += failure.position.map_or(case.batch_size, |position| {
                    usize::from(position < case.batch_size)
                });
                self.journal.push(failure);
            }
        }
        self.summaries.push(Summary {
            case,
            queries_sent: batch_count * case.batch_size,
            failed_responses,
            affected_queries,
            budget,
            signals,
            response_cache_hits: hits,
            wall_ms: wall.as_millis(),
        });
        if failed_responses > budget {
            self.checks.push(format!(
                "{} {:?}: batch={}, concurrency={}, {failed_responses} failed responses, budget={budget}",
                case.name,
                case.regime,
                case.batch_size,
                case.concurrency
            ));
        }
    }
}

async fn run_case(router: &Router, report: &mut Report, case: Case) {
    let path = match case.max_concurrent_searches {
        Some(limit) => format!("{BATCH_PATH}?max_concurrent_searches={limit}"),
        None => BATCH_PATH.to_owned(),
    };
    let barrier = Arc::new(Barrier::new(case.concurrency + 1));
    let before = cache_hits(router).await;
    let mut sends = JoinSet::new();
    for batch in 0..case.concurrency {
        let (router, path, barrier) = (router.clone(), path.clone(), barrier.clone());
        let body = batch_body(case, batch, report.summaries.len() * 32 * 50);
        sends.spawn(async move {
            barrier.wait().await;
            let started = Instant::now();
            let response = tokio::time::timeout(REQUEST_DEADLINE, send_batch(&router, &path, body))
                .await
                .ok();
            (
                batch,
                observe(case, batch, response, started.elapsed()).await,
            )
        });
    }

    let started = Instant::now();
    barrier.wait().await;
    let mut observations = Vec::with_capacity(case.concurrency);
    while let Some(result) = sends.join_next().await {
        observations.push(result.expect("batch task completed"));
    }
    observations.sort_unstable_by_key(|(batch, _)| *batch);
    let wall = started.elapsed();
    let hits = cache_hits(router).await - before;
    if hits != 0 {
        report.checks.push(format!(
            "{}: _msearch used the _search response cache ({hits} hits)",
            case.name
        ));
    }
    let budget = match case.regime {
        Regime::Fresh => FRESH_BUDGET,
        Regime::Repeated => REPEATED_BUDGET,
        Regime::Control => unreachable!("controls run outside the load matrix"),
    };
    report.record_case(
        case,
        observations.into_iter().map(|(_, result)| result).collect(),
        budget,
        hits,
        wall,
    );
}

async fn cache_control(router: &Router, report: &mut Report) {
    // Warm the _search response cache with a query also used in the repeated
    // _msearch regime. A positive hit here verifies the metric can see it.
    let before = cache_hits(router).await;
    for _ in 0..2 {
        let response = post(
            router,
            SEARCH_PATH,
            "application/json",
            query(0, 0).to_string(),
        )
        .await;
        if response.status() != StatusCode::OK {
            report
                .checks
                .push(format!("cache control returned HTTP {}", response.status()));
        }
    }
    let delta = cache_hits(router).await - before;
    report.scalar_cache_hits = delta;
    println!("_search response cache control: {delta} hits for two identical searches");
    if delta != 1 {
        report.checks.push(format!(
            "_search cache control expected one hit, got {delta}"
        ));
    }
}

async fn journal_control(router: &Router, report: &mut Report) {
    let case = Case {
        name: "journal_control",
        regime: Regime::Control,
        batch_size: 2,
        concurrency: 1,
        queue_capacity: TIGHT_QUEUE,
        max_concurrent_searches: None,
    };
    // Exercise both error scopes even when every measured search succeeds.
    let started = Instant::now();
    let envelope = send_batch(router, BATCH_PATH, "{}\n".to_owned()).await;
    let envelope = observe(case, 0, Some(envelope), started.elapsed()).await;
    let body = format!(
        "{{}}\n{}\n{{\"index\":\"absent\"}}\n{}\n",
        query(0, 0),
        query(1, 0)
    );
    let items = send_batch(router, BATCH_PATH, body).await;
    let items = observe(case, 1, Some(items), started.elapsed()).await;
    if !matches!(envelope.1.as_slice(), [error]
        if error.http_status == Some(400)
            && error.position.is_none()
            && error.error_type == "parsing_exception")
        || !matches!(items.1.as_slice(), [error]
            if error.http_status == Some(200)
                && error.item_status == Some(404)
                && error.position == Some(1)
                && error.error_type == "index_not_found_exception")
    {
        report
            .checks
            .push("journal control expected HTTP 400 and item 404 at position 1".to_owned());
    }
    report.record_case(case, vec![envelope, items], 2, 0, started.elapsed());
}

async fn in_flight_control(router: &Router, report: &mut Report) {
    let case = Case {
        name: "in_flight_control",
        regime: Regime::Control,
        batch_size: 20,
        concurrency: 2,
        queue_capacity: 1,
        max_concurrent_searches: None,
    };
    let started = Instant::now();
    let body = batch_body(case, 0, 0);
    let reserved_bytes = body.len() as u64;
    let mut held = Box::pin(send_batch(router, BATCH_PATH, body.clone()));
    let first_poll = poll_fn(|cx| Poll::Ready(held.as_mut().poll(cx))).await;
    let Poll::Pending = first_poll else {
        report
            .checks
            .push("in-flight control could not hold the first envelope open".to_owned());
        if let Poll::Ready(response) = first_poll {
            let observed = observe(case, 0, Some(response), started.elapsed()).await;
            report.record_case(case, vec![observed], 0, 0, started.elapsed());
        }
        return;
    };

    // With one worker, this sentinel can finish only after any job submitted
    // by the suspended future. The suspended future cannot submit more jobs.
    // Bytes still reserved afterwards prove the first envelope is still live.
    let sentinel = post(
        router,
        SEARCH_PATH,
        "application/json",
        query(0, 0).to_string(),
    )
    .await;
    let actual_bytes = metric(router, "surch_search_executor_queue_bytes").await;
    if sentinel.status() != StatusCode::OK
        || metric(router, "surch_search_executor_active").await != 0
        || metric(router, "surch_search_executor_queue_depth").await != 0
        || actual_bytes != reserved_bytes
    {
        report.checks.push(format!(
            "in-flight control expected an idle queue with one live reservation ({reserved_bytes} bytes, got {actual_bytes})"
        ));
    }
    let excess = send_batch(router, BATCH_PATH, body).await;
    let excess = observe(case, 1, Some(excess), started.elapsed()).await;
    let released = observe(case, 0, Some(held.await), started.elapsed()).await;
    let retry = send_batch(router, BATCH_PATH, batch_body(case, 2, 0)).await;
    let retry = observe(case, 2, Some(retry), started.elapsed()).await;
    if !matches!(excess.1.as_slice(), [error] if error.signal == "envelope_queue_or_in_flight")
        || released.0 != 0
        || retry.0 != 0
    {
        report.checks.push(
            "in-flight control expected only the overlapping envelope to receive HTTP 429"
                .to_owned(),
        );
    }
    report.record_case(case, vec![released, excess, retry], 1, 0, started.elapsed());
}

fn publish(report: &Report, elapsed: Duration) {
    // Keep the files for the CI caller. The full journal is also emitted before
    // asserting the budget so ordinary cargo test failure output includes it.
    let dir = std::env::var_os("RUNNER_TEMP")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("surch-batch50-{}", uuid::Uuid::new_v4()));
    let mut journal = String::new();
    for failure in &report.journal {
        writeln!(journal, "{}", serde_json::to_string(failure).unwrap()).unwrap();
    }

    let mut regimes = BTreeMap::new();
    for summary in &report.summaries {
        let regime = match summary.case.regime {
            Regime::Fresh => "fresh",
            Regime::Repeated => "repeated",
            Regime::Control => continue,
        };
        let (sent, failures, affected) = regimes.entry(regime).or_insert((0, 0, 0));
        *sent += summary.queries_sent;
        *failures += summary.failed_responses;
        *affected += summary.affected_queries;
    }
    let regimes: BTreeMap<_, _> = regimes.into_iter().map(|(regime, (sent, failed, affected))| {
        (regime, json!({
            "queries_sent": sent,
            "failed_responses": failed,
            "affected_queries": affected,
            "verdict": if failed == 0 { "not_reproduced_at_this_scale" } else { "failures_observed" },
        }))
    }).collect();
    let summary = json!({
        "regimes": regimes,
        "cases": report.summaries,
        "scalar_search_cache_hits": report.scalar_cache_hits,
        "failed_checks": report.checks,
        "wall_ms": elapsed.as_millis(),
    });
    let summary_json = serde_json::to_string_pretty(&summary).unwrap();
    println!(
        "batch50 journal {}\n{journal}batch50 summary\n{summary_json}",
        dir.display()
    );

    fs::create_dir_all(&dir).unwrap();
    let journal_path = dir.join("errors.jsonl");
    let summary_path = dir.join("summary.json");
    fs::write(&journal_path, journal).unwrap();
    fs::write(&summary_path, summary_json).unwrap();

    let reloaded: Vec<Value> = fs::read_to_string(journal_path)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let expected: Vec<_> = report
        .journal
        .iter()
        .map(|entry| serde_json::to_value(entry).unwrap())
        .collect();
    assert_eq!(reloaded, expected, "journal lost an entry or field on disk");
    for case in &report.summaries {
        let key = serde_json::to_value(case.case).unwrap();
        let found = reloaded.iter().filter(|entry| entry["case"] == key).count();
        assert_eq!(
            found, case.failed_responses,
            "wire failure count differs from journal for {key}"
        );
    }
    let reloaded_summary: Value = serde_json::from_slice(&fs::read(summary_path).unwrap()).unwrap();
    assert_eq!(reloaded_summary, summary, "summary changed on disk");
    println!("batch50 journal verified: {} records", reloaded.len());
    assert!(
        report.checks.is_empty(),
        "batch50 checks failed; see journal and summary above"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch50_and_batch20_under_concurrent_msearch() {
    let started = Instant::now();
    let mut report = Report::default();
    let tight = fixture(TIGHT_QUEUE).await;
    cache_control(&tight, &mut report).await;
    journal_control(&tight, &mut report).await;

    for regime in [Regime::Fresh, Regime::Repeated] {
        for batch_size in [50, 20] {
            for concurrency in [1, 4, 16, 32] {
                run_case(
                    &tight,
                    &mut report,
                    Case {
                        name: "matrix",
                        regime,
                        batch_size,
                        concurrency,
                        queue_capacity: TIGHT_QUEUE,
                        // The deployed replay value is unknown. This mirrors the
                        // checked-in load driver's coupling of the two knobs.
                        max_concurrent_searches: Some(concurrency),
                    },
                )
                .await;
            }
        }
        run_case(
            &tight,
            &mut report,
            Case {
                name: "serial_items",
                regime,
                batch_size: 50,
                concurrency: 32,
                queue_capacity: TIGHT_QUEUE,
                max_concurrent_searches: Some(1),
            },
        )
        .await;
    }
    drop(tight);

    let roomy = fixture(ROOMY_QUEUE).await;
    for regime in [Regime::Fresh, Regime::Repeated] {
        run_case(
            &roomy,
            &mut report,
            Case {
                name: "roomy_queue",
                regime,
                batch_size: 50,
                concurrency: 32,
                queue_capacity: ROOMY_QUEUE,
                max_concurrent_searches: Some(32),
            },
        )
        .await;
    }
    drop(roomy);

    let one_envelope = fixture(1).await;
    in_flight_control(&one_envelope, &mut report).await;
    publish(&report, started.elapsed());
}
