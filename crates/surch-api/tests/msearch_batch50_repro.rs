//! Bounded diagnostic for the second matchID replay's fast _msearch failures.
//! Run this test in CI with --nocapture to retain the journal even on success.
//! The response cache used by _search is bypassed by _msearch's item handler.
//! The executor still reserves a count and NDJSON bytes per admitted envelope.

use std::{
    collections::BTreeMap,
    fmt::Write as _,
    fs,
    future::{poll_fn, Future},
    panic::AssertUnwindSafe,
    path::PathBuf,
    pin::Pin,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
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
use tokio::{
    sync::{oneshot, Barrier},
    task::{coop, JoinSet},
    time::{sleep, timeout, timeout_at},
};
use tower::ServiceExt;

const INDEX: &str = "batch-replay";
const DOCS: usize = 240;
const ERROR_BODY_BYTES: usize = 768;
const TIGHT_QUEUE: u64 = 2; // Explicit small queue for the capacity control.
const PUBLISHED_QUEUE: u64 = 1_000;
const REQUEST_DEADLINE: Duration = Duration::from_secs(55);
const PRODUCTION_BUDGET: Duration = Duration::from_secs(15);
const READ_INTERVAL: Duration = Duration::from_millis(10);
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
    queue_capacity: Option<u64>,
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
    max_envelope_ms: u128,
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

async fn fixture(queue_capacity: Option<u64>, t_ms: Option<u64>, report: &mut Report) -> Router {
    // This integration binary contains a single test. Each router captures its
    // executor settings at construction, before this process changes them again.
    let search_keys: Vec<_> = std::env::vars_os()
        .map(|(key, _)| key)
        .filter(|key| key.as_encoded_bytes().starts_with(b"SURCH_SEARCH_"))
        .collect();
    for key in search_keys {
        std::env::remove_var(key);
    }
    std::env::set_var("SURCH_SEARCH_THREADS", "1");
    if let Some(capacity) = queue_capacity {
        std::env::set_var("SURCH_SEARCH_QUEUE_CAPACITY", capacity.to_string());
    }
    if let Some(t_ms) = t_ms {
        std::env::set_var("SURCH_SEARCH_QUEUE_MAX_WAIT_MS", t_ms.to_string());
    }
    let router = surch_api::app_router();
    if timeout(Duration::from_secs(5), async {
        while metrics(&router).await.gauge("workers") != Some(1) {
            sleep(READ_INTERVAL).await;
        }
    })
    .await
    .is_err()
    {
        report
            .checks
            .push("expected one search worker within 5 s of opening the fixture".to_owned());
    }
    let mapping = json!({"mappings": {"properties": {
        "name": {"type": "text"},
        "city": {"type": "keyword"},
        "birth": {"type": "date", "format": "yyyyMMdd"},
    }}});
    let created = timeout(
        REQUEST_DEADLINE,
        router.clone().oneshot(
            Request::put(format!("/{INDEX}"))
                .header("content-type", "application/json")
                .body(Body::from(mapping.to_string()))
                .unwrap(),
        ),
    )
    .await
    .expect("create-index request timed out")
    .unwrap();
    if created.status() != StatusCode::OK {
        report
            .checks
            .push(format!("create-index returned HTTP {}", created.status()));
    }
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
    let (status, body) = timeout(REQUEST_DEADLINE, async {
        let response = post(&router, "/_bulk?refresh=true", "application/x-ndjson", bulk).await;
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice::<Value>(&bytes).unwrap())
    })
    .await
    .expect("fixture bulk request timed out");
    if status != StatusCode::OK
        || body["errors"] != false
        || body["items"].as_array().map(Vec::len) != Some(DOCS)
    {
        report.checks.push(format!(
            "fixture bulk did not index {DOCS} documents (HTTP {status}): {body}"
        ));
    }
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

struct Metrics(String);

impl Metrics {
    fn sum(&self, name: &str, labels: &[&str]) -> Option<u64> {
        let mut samples = self.0.lines().filter_map(|line| {
            let (series, value) = line.split_once(' ')?;
            let suffix = series.strip_prefix(name)?;
            let actual_labels = if suffix.is_empty() {
                ""
            } else {
                suffix.strip_prefix('{')?.strip_suffix('}')?
            };
            labels
                .iter()
                .all(|label| actual_labels.split(',').any(|actual| actual == *label))
                .then(|| value.parse::<u64>().expect("integer Prometheus sample"))
        });
        samples.next().map(|first| first + samples.sum::<u64>())
    }

    fn gauge(&self, name: &str) -> Option<u64> {
        self.sum(&format!("surch_search_executor_{name}"), &[])
    }

    fn counter(&self, name: &str, labels: &[&str]) -> u64 {
        self.sum(name, labels).unwrap_or(0)
    }
}

async fn metrics(router: &Router) -> Metrics {
    timeout(REQUEST_DEADLINE, async {
        let response = router
            .clone()
            .oneshot(
                Request::get("/_prometheus_metrics")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        let status = response.status();
        let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        if status != StatusCode::OK {
            return Err(status);
        }
        Ok(Metrics(String::from_utf8(bytes.to_vec()).unwrap()))
    })
    .await
    .expect("metrics request timed out")
    .expect("metrics endpoint returned an error")
}

async fn cache_hits(router: &Router) -> u64 {
    metrics(router)
        .await
        .counter("surch_search_cache_hit_total", &[])
}

/// A full Tokio channel yields with an empty budget. Poll the HTTP request
/// under that same constraint to stop at the envelope's first channel read.
async fn poll_to_admission<F: Future + ?Sized>(
    mut request: Pin<&mut F>,
) -> Option<Poll<F::Output>> {
    poll_fn(|cx| {
        for _ in 0..=u8::MAX {
            match coop::poll_proceed(cx) {
                Poll::Ready(unit) => unit.made_progress(),
                Poll::Pending => return Poll::Ready(Some(request.as_mut().poll(cx))),
            }
        }
        Poll::Ready(None)
    })
    .await
}

async fn check_coop(report: &mut Report) {
    let (tx, mut rx) = oneshot::channel();
    if tx.send(7).is_err()
        || !matches!(
            poll_to_admission(Pin::new(&mut rx)).await,
            Some(Poll::Pending)
        )
        || !matches!(timeout(REQUEST_DEADLINE, rx).await, Ok(Ok(7)))
    {
        report.checks.push(
            "poll_to_admission did not suspend a full Tokio oneshot and resume with its value"
                .to_owned(),
        );
    }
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
            (None, Some(429), "es_rejected_execution_exception")
                if reason.contains("queue wait limit [") =>
            {
                "queue_wait"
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

struct Observation {
    failed_responses: usize,
    failures: Vec<Failure>,
    totals: Vec<Option<Value>>,
    elapsed: Duration,
}

impl Observation {
    fn envelope_failure(failure: Failure, elapsed: Duration) -> Self {
        Self {
            failed_responses: 1,
            failures: vec![failure],
            totals: Vec::new(),
            elapsed,
        }
    }
}

async fn observe(
    case: Case,
    batch: usize,
    response: Option<Response>,
    elapsed: Duration,
) -> Observation {
    let Some(response) = response else {
        return Observation::envelope_failure(
            Failure::new(
                case,
                batch,
                None,
                (None, None),
                "harness deadline expired before receiving an HTTP response",
                &Value::Null,
                elapsed,
            ),
            elapsed,
        );
    };
    let status = response.status().as_u16();
    let bytes = match to_bytes(response.into_body(), usize::MAX).await {
        Ok(bytes) => bytes,
        Err(error) => {
            return Observation::envelope_failure(
                Failure::new(
                    case,
                    batch,
                    None,
                    (Some(status), None),
                    &format!("could not read HTTP body: {error}"),
                    &Value::Null,
                    elapsed,
                ),
                elapsed,
            );
        }
    };
    let body = serde_json::from_slice::<Value>(&bytes).unwrap_or(Value::Null);
    if status != 200 || !body["responses"].is_array() {
        return Observation::envelope_failure(
            Failure::new(
                case,
                batch,
                None,
                (Some(status), None),
                &String::from_utf8_lossy(&bytes),
                &body,
                elapsed,
            ),
            elapsed,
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
    let totals = items
        .iter()
        .take(case.batch_size)
        .map(|item| (!failed_item(item)).then(|| item["hits"]["total"].clone()))
        .collect();
    Observation {
        failed_responses: expected,
        failures,
        totals,
        elapsed,
    }
}

impl Report {
    fn record_case(
        &mut self,
        case: Case,
        observations: Vec<Observation>,
        budget: usize,
        hits: u64,
        wall: Duration,
    ) {
        let mut signals = BTreeMap::new();
        let mut affected_queries = 0;
        let mut failed_responses = 0;
        let batch_count = observations.len();
        let mut max_envelope = Duration::ZERO;
        for observation in observations {
            max_envelope = max_envelope.max(observation.elapsed);
            failed_responses += observation.failed_responses;
            for failure in observation.failures {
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
            max_envelope_ms: max_envelope.as_millis(),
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

const WAITED: &str = "surch_search_waited_total";
const ABANDONED: &str = "surch_search_queue_abandoned_total";
const REJECTED: &str = "surch_search_rejected_total";
const ITEMS: &str = "surch_msearch_items_total";
const MSEARCH: &str = r#"endpoint="_msearch""#;

fn check_gauge(report: &mut Report, sample: &Metrics, case: &str, name: &str, expected: u64) {
    let actual = sample.gauge(name);
    if actual != Some(expected) {
        report.checks.push(format!(
            "{case}: expected {name}={expected}, got {actual:?}"
        ));
    }
}

fn check_idle(report: &mut Report, sample: &Metrics, case: Case) {
    for name in ["active", "queue_depth", "queue_bytes", "open_envelopes"] {
        check_gauge(report, sample, case.name, name, 0);
    }
}

async fn finish_batch(
    case: Case,
    batch: usize,
    request: impl Future<Output = Response>,
    first: Option<Poll<(Response, Duration)>>,
    started: Instant,
) -> Observation {
    let deadline = (started + REQUEST_DEADLINE).into();
    let (response, elapsed) = match first {
        Some(Poll::Ready((response, elapsed))) => (Some(response), elapsed),
        Some(Poll::Pending) => (timeout_at(deadline, request).await.ok(), started.elapsed()),
        None => {
            let mut failure = Failure::new(
                case,
                batch,
                None,
                (None, None),
                "poll_to_admission did not poll the request",
                &Value::Null,
                started.elapsed(),
            );
            failure.signal = "admission_not_polled";
            return Observation::envelope_failure(failure, started.elapsed());
        }
    };
    match timeout_at(deadline, observe(case, batch, response, elapsed)).await {
        Ok(observation) => observation,
        Err(_) => observe(case, batch, None, started.elapsed()).await,
    }
}

async fn timed_batch(router: &Router, case: Case, batch: usize, body: String) -> Observation {
    let started = Instant::now();
    finish_batch(
        case,
        batch,
        send_batch(router, BATCH_PATH, body),
        Some(Poll::Pending),
        started,
    )
    .await
}

fn timestamp_response(
    first: Option<Poll<Response>>,
    started: Instant,
) -> Option<Poll<(Response, Duration)>> {
    first.map(|poll| poll.map(|response| (response, started.elapsed())))
}

fn capacity_refusal(observation: &Observation, capacity: u64) -> bool {
    matches!(observation.failures.as_slice(), [failure]
        if failure.signal == "envelope_queue_or_in_flight"
            && failure.error_body.contains(&format!("queue capacity [{capacity}]")))
}

struct CaseRun {
    wall: Duration,
    totals: Vec<Option<Value>>,
}

async fn run_case(
    router: &Router,
    report: &mut Report,
    case: Case,
    e1: Option<Duration>,
    reference: Option<&[Option<Value>]>,
) -> CaseRun {
    let published = case.name == "published_default";
    let production = published && case.batch_size == 50 && case.concurrency == 3;
    let probe = published
        && matches!(case.regime, Regime::Fresh)
        && case.batch_size == 50
        && case.concurrency == 32;
    let path = match case.max_concurrent_searches {
        Some(limit) => format!("{BATCH_PATH}?max_concurrent_searches={limit}"),
        None => BATCH_PATH.to_owned(),
    };
    let barrier = Arc::new(Barrier::new(case.concurrency + 1));
    let reserved = Arc::new(AtomicU64::new(0));
    let before = metrics(router).await;
    let mut sends = JoinSet::new();
    for batch in 0..case.concurrency {
        let (router, path, barrier, reserved) = (
            router.clone(),
            path.clone(),
            barrier.clone(),
            reserved.clone(),
        );
        let body = batch_body(case, batch, report.summaries.len() * 32 * 50);
        sends.spawn(async move {
            let bytes = body.len() as u64;
            let mut request = Box::pin(send_batch(&router, &path, body));
            barrier.wait().await;
            let started = Instant::now();
            let first = timestamp_response(poll_to_admission(request.as_mut()).await, started);
            if matches!(first, Some(Poll::Pending)) {
                reserved.fetch_add(bytes, Ordering::Relaxed);
            }
            barrier.wait().await;
            barrier.wait().await;
            (
                batch,
                finish_batch(case, batch, request, first, started).await,
            )
        });
    }

    barrier.wait().await;
    barrier.wait().await;
    if probe {
        let status = timeout(
            REQUEST_DEADLINE,
            post(
                router,
                SEARCH_PATH,
                "application/json",
                query(0, 0).to_string(),
            ),
        )
        .await
        .ok()
        .map(|response| response.status());
        if status != Some(StatusCode::OK) {
            report.checks.push(format!(
                "50x32 search probe expected HTTP 200, got {status:?}"
            ));
        }
    }
    let held = metrics(router).await;
    check_gauge(
        report,
        &held,
        case.name,
        "queue_bytes",
        reserved.load(Ordering::Relaxed),
    );
    if probe {
        let depth = held.gauge("queue_depth");
        let open = held.gauge("open_envelopes");
        if !matches!(depth, Some(30..)) || !matches!(open, Some(1 | 2)) {
            report.checks.push(format!("50x32 probe expected at least 30 waiting and 1 or 2 open, got {depth:?} waiting and {open:?} open"));
        }
    }

    let started = Instant::now();
    barrier.wait().await;
    let mut observations = Vec::with_capacity(case.concurrency);
    let mut next_sample = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(100),
        Duration::from_millis(100),
    );
    while !sends.is_empty() {
        tokio::select! {
            biased;
            result = sends.join_next() => {
                match result {
                    Some(Ok(result)) => observations.push(result),
                    Some(Err(error)) => report.checks.push(format!("{}: batch task failed: {error}", case.name)),
                    None => break,
                }
            }
            _ = next_sample.tick(), if probe => {
                let open = metrics(router).await.gauge("open_envelopes");
                if !matches!(open, Some(0..=2)) {
                    report.checks.push(format!("50x32 probe expected 0 to 2 open envelopes, got {open:?}"));
                }
            }
        }
    }
    let wall = started.elapsed();
    observations.sort_unstable_by_key(|(batch, _)| *batch);
    let observations: Vec<_> = observations.into_iter().map(|(_, result)| result).collect();
    let after = metrics(router).await;
    check_idle(report, &after, case);
    let admitted = after
        .counter(ITEMS, &[r#"outcome="admitted""#])
        .saturating_sub(before.counter(ITEMS, &[r#"outcome="admitted""#]));
    let cache_metric = "surch_search_cache_hit_total";
    let hits = after
        .counter(cache_metric, &[])
        .saturating_sub(before.counter(cache_metric, &[]));
    if hits != 0 {
        report.checks.push(format!(
            "{}: _msearch used the _search response cache ({hits} hits)",
            case.name
        ));
    }
    if let Some(e1) = e1 {
        let limit = (4 * e1 * admitted as u32 / 50).max(Duration::from_secs(5));
        if wall > limit {
            report.checks.push(format!(
                "{}: {}x{} took {wall:?}, limit {limit:?} for {admitted} admitted items",
                case.name, case.batch_size, case.concurrency
            ));
        }
    }

    let budget = if published {
        let waited = after
            .counter(WAITED, &[MSEARCH])
            .saturating_sub(before.counter(WAITED, &[MSEARCH]));
        if waited < case.concurrency.saturating_sub(2) as u64 {
            report.checks.push(format!(
                "published default {}x{}: only {waited} envelopes waited",
                case.batch_size, case.concurrency
            ));
        }
        if admitted != (case.batch_size * case.concurrency) as u64
            || after.counter(ITEMS, &[r#"outcome="rejected""#])
                != before.counter(ITEMS, &[r#"outcome="rejected""#])
            || after.counter(REJECTED, &[]) != before.counter(REJECTED, &[])
        {
            report.checks.push(format!("published default {}x{}: expected {} admitted items and no rejections, got {admitted} admissions", case.batch_size, case.concurrency, case.batch_size * case.concurrency));
        }
        for name in [WAITED, ABANDONED] {
            if after.sum(name, &[r#"endpoint="_msearch_item""#]).is_some() {
                report
                    .checks
                    .push(format!("{name} contains an _msearch_item series"));
            }
        }
        if let Some(reference) = reference {
            for (batch, observation) in observations.iter().enumerate() {
                for (position, total) in observation.totals.iter().enumerate() {
                    if total.is_some() && reference.get(position) != Some(total) {
                        report.checks.push(format!("published default {}x{}: hits.total changed at batch {batch}, item {position}", case.batch_size, case.concurrency));
                    }
                }
            }
        }
        if production {
            for (batch, observation) in observations.iter().enumerate() {
                if observation.elapsed >= PRODUCTION_BUDGET {
                    report.checks.push(format!("production shape 50x3: envelope {batch} took {:?}, expected under {PRODUCTION_BUDGET:?}", observation.elapsed));
                }
            }
        }
        0
    } else {
        let refused = observations
            .iter()
            .filter(|observation| capacity_refusal(observation, TIGHT_QUEUE))
            .count();
        let minimum = case.concurrency.saturating_sub(3);
        let maximum = case.concurrency.saturating_sub(2);
        if !(minimum..=maximum).contains(&refused) {
            report.checks.push(format!("small queue {}x{}: expected {minimum} to {maximum} capacity refusals, got {refused}", case.batch_size, case.concurrency));
        }
        // Any item error or envelope failure with another reason exceeds this budget.
        refused
    };
    let totals = observations
        .first()
        .map_or_else(Vec::new, |observation| observation.totals.clone());
    report.record_case(case, observations, budget, hits, wall);
    CaseRun { wall, totals }
}

async fn cache_control(router: &Router, report: &mut Report) {
    // Warm the _search response cache with a query also used in the repeated
    // _msearch regime. A positive hit here verifies the metric can see it.
    let before = cache_hits(router).await;
    for _ in 0..2 {
        let status = timeout(
            REQUEST_DEADLINE,
            post(
                router,
                SEARCH_PATH,
                "application/json",
                query(0, 0).to_string(),
            ),
        )
        .await
        .ok()
        .map(|response| response.status());
        if status != Some(StatusCode::OK) {
            report
                .checks
                .push(format!("cache control expected HTTP 200, got {status:?}"));
        }
    }
    let delta = cache_hits(router).await.saturating_sub(before);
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
        queue_capacity: Some(TIGHT_QUEUE),
        max_concurrent_searches: None,
    };
    // Exercise both error scopes even when every measured search succeeds.
    let started = Instant::now();
    let envelope = timed_batch(router, case, 0, "{}\n".to_owned()).await;
    let body = format!(
        "{{}}\n{}\n{{\"index\":\"absent\"}}\n{}\n",
        query(0, 0),
        query(1, 0)
    );
    let items = timed_batch(router, case, 1, body).await;
    if !matches!(envelope.failures.as_slice(), [error]
        if error.http_status == Some(400)
            && error.position.is_none()
            && error.error_type == "parsing_exception")
        || !matches!(items.failures.as_slice(), [error]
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
        queue_capacity: Some(1),
        max_concurrent_searches: None,
    };
    let started = Instant::now();
    let body = batch_body(case, 0, 0);
    let reserved_bytes = body.len() as u64;
    let mut held = Box::pin(send_batch(router, BATCH_PATH, body.clone()));
    let first = timestamp_response(poll_to_admission(held.as_mut()).await, started);
    if !matches!(first, Some(Poll::Pending)) {
        report
            .checks
            .push("in-flight control could not hold the first envelope open".to_owned());
        let observed = finish_batch(case, 0, held, first, started).await;
        report.record_case(case, vec![observed], 0, 0, started.elapsed());
        return;
    }

    // With one worker, the sentinel finishes after the held envelope's parse.
    // Reserved bytes should still account for the entire envelope.
    let status = timeout(
        REQUEST_DEADLINE,
        post(
            router,
            SEARCH_PATH,
            "application/json",
            query(0, 0).to_string(),
        ),
    )
    .await
    .ok()
    .map(|response| response.status());
    if status != Some(StatusCode::OK) {
        report.checks.push(format!(
            "in-flight control sentinel expected HTTP 200, got {status:?}"
        ));
    }
    let sample = metrics(router).await;
    check_gauge(report, &sample, case.name, "active", 0);
    check_gauge(report, &sample, case.name, "queue_depth", 0);
    check_gauge(report, &sample, case.name, "queue_bytes", reserved_bytes);

    let excess = timed_batch(router, case, 1, body).await;
    let released = finish_batch(case, 0, held, first, started).await;
    let retry = timed_batch(router, case, 2, batch_body(case, 2, 0)).await;
    if !capacity_refusal(&excess, 1)
        || released.failed_responses != 0
        || retry.failed_responses != 0
    {
        report.checks.push(
            "in-flight control expected only the overlapping envelope to receive HTTP 429"
                .to_owned(),
        );
    }
    report.record_case(case, vec![released, excess, retry], 1, 0, started.elapsed());
}

async fn short_wait(router: &Router, report: &mut Report, case: Case, t_ms: u64) {
    let started = Instant::now();
    let t = Duration::from_millis(t_ms);
    let body = batch_body(case, 0, 0);
    let reserved_bytes = 2 * body.len() as u64;
    let completed = "surch_search_executor_completed_total";
    let success = &[r#"outcome="success""#];
    let completed_before = metrics(router).await.counter(completed, success);

    let mut h1 = Box::pin(send_batch(router, BATCH_PATH, body.clone()));
    let mut h2 = Box::pin(send_batch(router, BATCH_PATH, body.clone()));
    let h1_started = Instant::now();
    let first = timestamp_response(poll_to_admission(h1.as_mut()).await, h1_started);
    let h2_started = Instant::now();
    let second = timestamp_response(poll_to_admission(h2.as_mut()).await, h2_started);

    let mut refusals = Vec::new();
    if !matches!(first, Some(Poll::Pending)) || !matches!(second, Some(Poll::Pending)) {
        report
            .checks
            .push("short wait: could not retain both envelopes".to_owned());
    } else if timeout(REQUEST_DEADLINE, async {
        loop {
            // A scrape is not an atomic snapshot. Read the queue gauges after
            // observing both completions, which workers count before leaving.
            if metrics(router).await.counter(completed, success) >= completed_before + 2 {
                let queue = metrics(router).await;
                if queue.gauge("active") == Some(0) && queue.gauge("queue_depth") == Some(0) {
                    break;
                }
            }
            sleep(READ_INTERVAL).await;
        }
    })
    .await
    .is_err()
    {
        report.checks.push(
            "short wait: both parses did not finish and leave the worker idle within the deadline"
                .to_owned(),
        );
    } else {
        let before = metrics(router).await;
        check_gauge(report, &before, case.name, "queue_bytes", reserved_bytes);
        check_gauge(report, &before, case.name, "open_envelopes", 2);

        let (third, fourth) = tokio::join!(
            timed_batch(router, case, 2, body.clone()),
            timed_batch(router, case, 3, body),
        );
        let reason = format!("queue wait limit [{t_ms}] ms");
        for (batch, observation) in [(2, third), (3, fourth)] {
            if observation.elapsed < t
                || !matches!(observation.failures.as_slice(), [failure]
                    if failure.signal == "queue_wait" && failure.error_body.contains(&reason))
            {
                report.checks.push(format!("short wait: envelope {batch} expected HTTP 429 with {reason} after at least {t:?}, got {:?} after {:?}", observation.failures.iter().map(|failure| failure.signal).collect::<Vec<_>>(), observation.elapsed));
            }
            refusals.push(observation);
        }
        let after = metrics(router).await;
        check_gauge(report, &after, case.name, "queue_bytes", reserved_bytes);
        check_gauge(report, &after, case.name, "open_envelopes", 2);
        for (metric, labels, expected) in [
            (WAITED, &[MSEARCH][..], 2),
            (REJECTED, &[MSEARCH, r#"reason="queue_wait""#][..], 2),
            (ABANDONED, &[][..], 0),
        ] {
            let count = after.counter(metric, labels);
            let baseline = before.counter(metric, labels);
            if count != baseline + expected {
                report.checks.push(format!("short wait: {metric} {labels:?} expected +{expected}, went from {baseline} to {count}"));
            }
        }
    }

    // Release both futures even if a check above failed. A ready response is
    // already saved, so finish_batch will never poll its request a second time.
    let released_first = finish_batch(case, 0, h1, first, h1_started).await;
    let released_second = finish_batch(case, 1, h2, second, h2_started).await;
    if released_first.failed_responses != 0 || released_second.failed_responses != 0 {
        report
            .checks
            .push("short wait: each retained envelope must return 50 successful items".to_owned());
    }
    let after = metrics(router).await;
    check_idle(report, &after, case);
    let mut observations = vec![released_first, released_second];
    observations.extend(refusals);
    report.record_case(case, observations, 2, 0, started.elapsed());
}

fn publish(report: &Report, elapsed: Duration) {
    // Keep the files for the CI caller. Emit the journal before reporting the
    // test verdict so ordinary cargo test failure output includes it.
    let dir = std::env::var_os("RUNNER_TEMP")
        .map_or_else(std::env::temp_dir, PathBuf::from)
        .join(format!("surch-batch50-{}", uuid::Uuid::new_v4()));
    let mut journal = String::new();
    for failure in &report.journal {
        writeln!(journal, "{}", serde_json::to_string(failure).unwrap()).unwrap();
    }

    let mut regimes = BTreeMap::new();
    for summary in &report.summaries {
        let regime = match summary.case.name {
            "published_default" => "published_default",
            "small_queue" | "serial_items" => "small_queue",
            "short_wait" => "short_wait",
            _ => continue,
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
}

async fn run_all(report: &mut Report) {
    check_coop(report).await;

    let published = fixture(None, None, report).await;
    let defaults = metrics(&published).await;
    check_gauge(report, &defaults, "published default", "workers", 1);
    check_gauge(
        report,
        &defaults,
        "published default",
        "queue_capacity",
        PUBLISHED_QUEUE,
    );
    let default_case = Case {
        name: "published_default",
        regime: Regime::Fresh,
        batch_size: 50,
        concurrency: 1,
        queue_capacity: defaults.gauge("queue_capacity"),
        max_concurrent_searches: Some(1),
    };
    let CaseRun {
        wall: e1,
        totals: totals50,
    } = run_case(&published, report, default_case, None, None).await;
    let projected = 32 * e1;
    if projected > Duration::from_secs(45) {
        report.checks.push(format!(
            "runner too slow: 50x1 took {e1:?}, projecting {projected:?} for 50x32 (limit 45 s)"
        ));
        return;
    }
    let totals20 = run_case(
        &published,
        report,
        Case {
            batch_size: 20,
            ..default_case
        },
        Some(e1),
        None,
    )
    .await
    .totals;
    for (batch_size, reference) in [(50, totals50.as_slice()), (20, totals20.as_slice())] {
        for concurrency in [4, 16, 32] {
            run_case(
                &published,
                report,
                Case {
                    batch_size,
                    concurrency,
                    max_concurrent_searches: Some(concurrency),
                    ..default_case
                },
                Some(e1),
                Some(reference),
            )
            .await;
        }
    }
    run_case(
        &published,
        report,
        Case {
            regime: Regime::Repeated,
            concurrency: 32,
            max_concurrent_searches: Some(32),
            ..default_case
        },
        Some(e1),
        Some(&totals50),
    )
    .await;
    run_case(
        &published,
        report,
        Case {
            concurrency: 3,
            max_concurrent_searches: None,
            ..default_case
        },
        Some(e1),
        Some(&totals50),
    )
    .await;
    drop(published);

    let tight = fixture(Some(TIGHT_QUEUE), None, report).await;
    let capacity = metrics(&tight).await;
    check_gauge(
        report,
        &capacity,
        "small queue",
        "queue_capacity",
        TIGHT_QUEUE,
    );
    cache_control(&tight, report).await;
    journal_control(&tight, report).await;
    let tight_case = Case {
        name: "small_queue",
        queue_capacity: capacity.gauge("queue_capacity"),
        ..default_case
    };
    for regime in [Regime::Fresh, Regime::Repeated] {
        for batch_size in [50, 20] {
            for concurrency in [1, 4, 16, 32] {
                run_case(
                    &tight,
                    report,
                    Case {
                        regime,
                        batch_size,
                        concurrency,
                        max_concurrent_searches: Some(concurrency),
                        ..tight_case
                    },
                    Some(e1),
                    None,
                )
                .await;
            }
        }
        run_case(
            &tight,
            report,
            Case {
                name: "serial_items",
                regime,
                concurrency: 32,
                ..tight_case
            },
            Some(e1),
            None,
        )
        .await;
    }
    drop(tight);

    // Use these exact integer milliseconds in the environment, error reason
    // and latency comparison so sub-millisecond rounding cannot fail the test.
    let t_ms = (e1.as_millis() / 4).clamp(50, 5_000) as u64;
    let short = fixture(None, Some(t_ms), report).await;
    let sample = metrics(&short).await;
    short_wait(
        &short,
        report,
        Case {
            name: "short_wait",
            regime: Regime::Control,
            concurrency: 4,
            queue_capacity: sample.gauge("queue_capacity"),
            max_concurrent_searches: None,
            ..default_case
        },
        t_ms,
    )
    .await;
    drop(short);

    let one_envelope = fixture(Some(1), None, report).await;
    in_flight_control(&one_envelope, report).await;
    drop(one_envelope);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn batch50_and_batch20_under_concurrent_msearch() -> Result<(), &'static str> {
    let started = Instant::now();
    let mut report = Report::default();
    let result = timeout(
        Duration::from_secs(300),
        futures_util::FutureExt::catch_unwind(AssertUnwindSafe(run_all(&mut report))),
    )
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(panic)) => {
            let message = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("unknown panic");
            report
                .checks
                .push(format!("batch50 harness panicked: {message}"));
        }
        Err(_) => report
            .checks
            .push("batch50 exceeded the 300 s harness deadline".to_owned()),
    }
    publish(&report, started.elapsed());
    if report.checks.is_empty() {
        Ok(())
    } else {
        Err("batch50 checks failed; see the journal and summary")
    }
}
