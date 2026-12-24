//! Latency of a write over HTTP, alone and while a long filtered scan runs.
//!
//! The write is `PUT _doc?refresh=true`: publishing is the step that takes the
//! store's write lock, so it waits for any reader that holds the store. The
//! scan reads a pinned view instead, and has no switch back to a read under
//! the lock: its remaining time, printed too, is only an estimate of what a
//! lock held for the whole scan would add to the first write.
//!
//! One test, one process: no other test competes for the CPU.

use std::{
    io::Write,
    time::{Duration, Instant},
};

use serde_json::{json, Value};
use surch_api::{
    app_router_with_state,
    state::{DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};

/// Two million JSON values to parse for each scan.
const DOCS: usize = 4_000;
const VALUES: usize = 500;
const BASELINE_WRITES: usize = 30;
const ROUNDS: usize = 3;
/// Writes that must complete before each scan does. Behind a lock held for the
/// whole scan none would, or one if its answer overtook that of the scan.
const MIN_WRITES: usize = 3;
/// Far above any expected latency: a write that waits longer is stuck.
const WRITE_LIMIT: Duration = Duration::from_secs(5);

fn source(rank: usize) -> Value {
    json!({"rank": rank, "values": vec![7; VALUES]})
}

fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1_000.0
}

/// Print a measure even though the test passes: libtest captures `println!`,
/// not what is written to the stream itself.
fn report(line: &str) {
    let line = format!("\n[write-latency] {line}\n");
    std::io::stderr().write_all(line.as_bytes()).unwrap();
}

fn report_latencies(what: &str, latencies: &[Duration]) {
    let mut sorted = latencies.to_vec();
    sorted.sort();
    report(&format!(
        "{what}: writes={} first={:.2}ms median={:.2}ms max={:.2}ms",
        sorted.len(),
        millis(latencies[0]),
        millis(sorted[sorted.len() / 2]),
        millis(sorted[sorted.len() - 1]),
    ));
}

struct Client {
    http: reqwest::Client,
    base: String,
    /// Rank of the next written document, above those the scan matches.
    next: usize,
}

impl Client {
    /// Index and publish one new document.
    async fn write(&mut self) -> Duration {
        let rank = self.next;
        self.next += 1;
        let request = self
            .http
            .put(format!("{}/people/_doc/{rank}?refresh=true", self.base))
            .body(source(rank).to_string());
        let started = Instant::now();
        let response = tokio::time::timeout(WRITE_LIMIT, request.send())
            .await
            .expect("a write completes within its limit")
            .unwrap();
        let latency = started.elapsed();
        assert_eq!(response.status(), 201);
        latency
    }

    /// Start a `range` count that reads every document and matches the initial
    /// ones. Returns their number and the duration of the request.
    fn scan(&self) -> tokio::task::JoinHandle<(Value, Duration)> {
        let query = json!({"query": {"range": {"rank": {"gte": 0, "lt": DOCS}}}});
        let request = self
            .http
            .post(format!("{}/people/_count", self.base))
            .body(query.to_string());
        tokio::spawn(async move {
            let started = Instant::now();
            let response = request.send().await.unwrap();
            let elapsed = started.elapsed();
            assert_eq!(response.status(), 200);
            let answer: Value = response.json().await.unwrap();
            (answer["count"].clone(), elapsed)
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn writes_progress_during_a_long_filtered_scan() {
    std::env::set_var("SURCH_SEARCH_THREADS", "1");
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    for chunk in (0..DOCS).collect::<Vec<_>>().chunks(1_000) {
        let writes = chunk
            .iter()
            .map(|&rank| DocumentWriteOperation::Index {
                index: "people".to_owned(),
                id: rank.to_string(),
                source: source(rank),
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
    let mut client = Client {
        http: reqwest::Client::builder().no_proxy().build().unwrap(),
        base,
        next: DOCS,
    };

    // Warm up both paths, then take the references: each one alone.
    client.write().await;
    client.scan().await.unwrap();
    let mut baseline = Vec::new();
    for _ in 0..BASELINE_WRITES {
        baseline.push(client.write().await);
    }
    report_latencies("baseline, no scan", &baseline);
    let (count, scan_alone) = client.scan().await.unwrap();
    assert_eq!(count, DOCS);
    report(&format!("scan alone: {:.2}ms", millis(scan_alone)));

    for round in 1..=ROUNDS {
        let scan_started = Instant::now();
        let scan = client.scan();
        // Well after the scan took its view, well before it ends.
        tokio::time::sleep(scan_alone / 5).await;
        let first_write = scan_started.elapsed();
        let mut during = Vec::new();
        loop {
            let latency = client.write().await;
            // Only the writes that ran entirely beside the scan count.
            if scan.is_finished() {
                break;
            }
            during.push(latency);
        }
        let (count, scan_time) = scan.await.unwrap();
        // The scan answers from the documents it started with.
        assert_eq!(count, DOCS);
        assert!(
            during.len() >= MIN_WRITES,
            "round {round}: {} writes completed during a scan of {:.2}ms",
            during.len(),
            millis(scan_time)
        );
        report_latencies(&format!("during scan, round {round}"), &during);
        report(&format!(
            "round {round}: scan={:.2}ms, left at the first write={:.2}ms",
            millis(scan_time),
            millis(scan_time.saturating_sub(first_write))
        ));
    }
}
