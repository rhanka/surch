//! Memory of one search over HTTP, on the server's allocator (jemalloc): a
//! request stops at its limit, and the process gives the memory back to the
//! OS once the request completed, was refused, or lost its client. The pages
//! that other threads keep free for themselves stay theirs.
//!
//! This binary holds this single test on purpose: resident memory,
//! the environment and the process-global metrics (`surch_search_cancelled_total`,
//! purges) are per-process state, so a second memory test in this binary
//! would read counters the first one already moved — a mutex cannot
//! un-count them. The filtered-aggregation regression therefore lives in
//! its own test binary (`search_memory_limit_agg.rs`), as
//! `scroll_memory.rs` already did for its RSS samples.
#![cfg(target_os = "linux")]

use std::time::{Duration, Instant};

use serde_json::{json, Value};
use surch_api::{
    app_router_with_state,
    state::{DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};
use surch_index::mapping::IndexMapping;

#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

const MIB: u64 = 1024 * 1024;
const LIMIT: u64 = 128 * MIB;
/// Below this, a request is not worth a purge (`PURGE_AFTER_BYTES`).
const KEPT: u64 = 64 * MIB;
/// What another thread keeps free in its own arena.
const PARKED: u64 = 96 * MIB;
const DOCS: usize = 15_000;
/// Each parsed document holds about 18 KiB: 250 JSON values of 72 bytes, in a
/// vector grown to 256.
const VALUES: usize = 250;

/// Anonymous resident memory: the heap, without mapped files.
fn resident() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap();
    let line = status
        .lines()
        .find_map(|line| line.strip_prefix("RssAnon:"))
        .unwrap();
    line.trim().trim_end_matches(" kB").parse::<u64>().unwrap() * 1024
}

/// A thread that freed `PARKED` bytes and sleeps: its arena keeps the pages, as
/// an idle one does not decay. Ends when the sender is dropped.
fn park_free_pages() -> std::sync::mpsc::Sender<()> {
    let (wake, sleep) = std::sync::mpsc::channel::<()>();
    let (parked, ready) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        // One block in two stays allocated: jemalloc purges at once the free
        // ranges that reach 8 MiB.
        let blocks = (0..2 * PARKED / MIB).map(|at| (at, vec![1_u8; MIB as usize]));
        let (freed, held): (Vec<_>, Vec<_>) = blocks.partition(|(at, _)| at.is_multiple_of(2));
        drop(std::hint::black_box(freed));
        parked.send(()).unwrap();
        let _ = sleep.recv();
        drop(std::hint::black_box(held));
    });
    ready.recv().unwrap();
    wake
}

/// Bytes the application holds, whatever the allocator keeps.
fn allocated() -> u64 {
    tikv_jemalloc_ctl::epoch::advance().unwrap();
    tikv_jemalloc_ctl::stats::allocated::read().unwrap() as u64
}

async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "{what}: allocated {} MiB, resident {} MiB",
            allocated() / MIB,
            resident() / MIB
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// The response, and the most the process held while it was computed.
async fn with_peak(request: reqwest::RequestBuilder) -> (reqwest::Response, u64) {
    let response = tokio::spawn(request.send());
    let mut peak = 0;
    while !response.is_finished() {
        peak = peak.max(allocated());
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    (response.await.unwrap().unwrap(), peak)
}

async fn metric(client: &reqwest::Client, base: &str, line: &str) -> f64 {
    let text = client
        .get(format!("{base}/_prometheus_metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    text.lines()
        .find_map(|found| found.strip_prefix(line))
        .map_or(0.0, |value| value.trim().parse().unwrap())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_search_stays_within_its_memory_limit_and_gives_it_back() {
    std::env::set_var("SURCH_SEARCH_MEMORY_LIMIT_BYTES", LIMIT.to_string());
    std::env::set_var("SURCH_SEARCH_THREADS", "2");
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    for chunk in (0..DOCS).collect::<Vec<_>>().chunks(5_000) {
        let writes = chunk
            .iter()
            .map(|id| DocumentWriteOperation::Index {
                index: "people".to_owned(),
                id: id.to_string(),
                source: json!({
                    "part": if id % 3 == 0 { "small" } else { "large" },
                    "values": vec![7; VALUES],
                }),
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
    let search = |query: Value| {
        client
            .post(format!("{base}/people/_search?request_cache=false"))
            .body(json!({"query": query, "size": 1}).to_string())
    };
    // `wildcard` has no postings path: it scans, and holds every match.
    let part = |value: &str| json!({"wildcard": {"part": {"value": value}}});
    let everything = part("*");

    // Warm up threads and caches, then take the reference.
    let none = search(part("none*")).send().await.unwrap();
    assert_eq!(none.status(), 200);
    surch_api::stats::refresh_jemalloc_purge();
    let resident_clean = resident();
    let _other_thread = park_free_pages();
    let (allocated_before, resident_before) = (allocated(), resident());
    assert!(
        resident_before > resident_clean + 2 * PARKED - KEPT / 4,
        "with the other thread: resident {} -> {} MiB",
        resident_clean / MIB,
        resident_before / MIB
    );
    let given_back =
        || allocated() < allocated_before + 16 * MIB && resident() < resident_before + KEPT / 2;
    // A purge of every arena would take the free pages of the other thread too.
    let others_untouched = |when: &str| {
        let resident = resident();
        assert!(
            resident > resident_before - PARKED / 2,
            "{when}: resident {} -> {} MiB",
            resident_before / MIB,
            resident / MIB
        );
    };

    // 1. A scan holds its matches, not what it reads: none of 15 000 here,
    //    although the documents together exceed the limit.
    let count: Value = client
        .post(format!("{base}/people/_count"))
        .body(json!({"query": everything}).to_string())
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(count["count"], DOCS);

    // 2. Past the limit: a controlled error, never much above the limit.
    let (refused, peak) = with_peak(search(everything.clone())).await;
    assert_eq!(refused.status(), 429);
    let error: Value = refused.json().await.unwrap();
    assert_eq!(error["error"]["type"], "circuit_breaking_exception");
    let peak = peak - allocated_before;
    println!(
        "refused: peak {} MiB, limit {} MiB",
        peak / MIB,
        LIMIT / MIB
    );
    assert!(peak > KEPT, "the refused search held {} MiB", peak / MIB);
    assert!(peak < LIMIT + LIMIT / 4, "peak {} MiB", peak / MIB);
    wait_until("after a refused search", given_back).await;
    others_untouched("after a refused search");

    // 3. Under the limit: the answer, then the memory comes back.
    let (small, peak) = with_peak(search(part("small"))).await;
    println!("completed: peak {} MiB", (peak - allocated_before) / MIB);
    assert_eq!(small.status(), 200);
    let small: Value = small.json().await.unwrap();
    assert_eq!(small["hits"]["total"]["value"], DOCS / 3);
    assert!(peak - allocated_before > KEPT);
    wait_until("after a completed search", given_back).await;
    others_untouched("after a completed search");

    // 4. The client leaves while the search holds memory.
    let cancelled = "surch_search_cancelled_total{cause=\"client_disconnected\"}";
    assert_eq!(metric(&client, &base, cancelled).await, 0.0);
    let abandoned = tokio::spawn(search(everything).send());
    wait_until("a search in progress", || {
        allocated() > allocated_before + KEPT + 8 * MIB
    })
    .await;
    println!(
        "abandoned at: resident +{} MiB",
        (resident() - resident_before) / MIB
    );
    abandoned.abort();
    wait_until("after an abandoned search", given_back).await;
    others_untouched("after an abandoned search");
    println!(
        "after: allocated {} -> {} MiB, resident {} -> {} MiB",
        allocated_before / MIB,
        allocated() / MIB,
        resident_before / MIB,
        resident() / MIB
    );
    assert_eq!(metric(&client, &base, cancelled).await, 1.0);
    assert_eq!(
        metric(
            &client,
            &base,
            "surch_search_cancelled_total{cause=\"memory_limit\"}"
        )
        .await,
        1.0
    );

    // The cost of the purges can be read: one per heavy search.
    let purges = metric(&client, &base, "surch_search_purge_seconds_count").await;
    assert_eq!(purges, 3.0);

    // The server still answers.
    let after = search(part("none*")).send().await.unwrap();
    assert_eq!(after.status(), 200);
}
