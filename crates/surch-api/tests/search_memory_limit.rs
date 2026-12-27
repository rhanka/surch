//! Memory of one search over HTTP, on the server's allocator (jemalloc): a
//! request stops at its limit, and the process gives the memory back to the
//! OS once the request completed, was refused, or lost its client. The pages
//! that other threads keep free for themselves stay theirs.
//!
//! Serialized tests in one process: resident memory and the
//! environment are global, so the tests below never run at once.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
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

/// Serializes the tests of this file: they share the process
/// environment (`SURCH_SEARCH_THREADS`, the memory limit) and the
/// allocator statistics.
async fn serial() -> tokio::sync::MutexGuard<'static, ()> {
    static SERIAL: std::sync::OnceLock<tokio::sync::Mutex<()>> = std::sync::OnceLock::new();
    SERIAL
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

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
    let _serial = serial().await;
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

/// 429 regression (diagnostic §4): a large filtered aggregation on a
/// sub-field, answered by the general path, stays within its memory
/// limit. The limit is derived, not picked: at the checkpoint right
/// after the projections are collected, the live set is the matched
/// documents plus the projection map held beside them.
///
/// 6 000 documents carry a ~160-byte `ville` value in three groups.
/// The `must_not` makes the candidate set inexact, so the doc-values
/// path declines and the general path runs; it retains 2 666
/// documents (above the 2 048 small-set gate). Live at that
/// checkpoint, after the fix: the matched documents
/// (2 666 × (64-byte `ScoredDocument` slot + 16-byte id bin +
/// 16-byte index bin) ≈ 250 KiB; sources are `Arc`-shared with the
/// index, never copied) and the matched projection map
/// (2 666 × (160-byte value + 16-byte key) ≈ 458 KiB, plus B-tree
/// nodes ≈ 298 KiB at the ~6/11 leaf occupancy ascending inserts
/// leave, 576-byte leaf bin) — ≈ 1 022 KiB in all. The disposable
/// probe (resident column borrowed in place, dropped per segment)
/// and the streaming temporaries are already dead by then, and no
/// poll runs inside the collection, so neither ever counts. Before
/// the probe fix the same checkpoint held a whole-index map of
/// 6 000 entries (≈ 1 698 KiB by the same arithmetic), for
/// ≈ 1 964 KiB live — above the 1 280 KiB (5/4 MiB) limit, hence
/// the `429 circuit_breaking_exception` although the aggregation
/// only ever reads the matched documents. The fix streams the
/// matched projections behind that probe, so the request answers
/// under the limit with exact buckets. The peak stays far below
/// the purge threshold, so this test leaves the purge and
/// cancellation counters the other test reads untouched.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_filtered_aggregation_on_a_subfield_stays_within_its_memory_limit() {
    let _serial = serial().await;
    std::env::set_var("SURCH_SEARCH_THREADS", "1");
    std::env::set_var("SURCH_SEARCH_MEMORY_LIMIT_BYTES", (5 * MIB / 4).to_string());
    let shared = AppRouterState::default();
    let state = shared.app.clone();

    let properties = json!({
        "ville": {"type": "text", "fields": {"raw": {"type": "keyword"}}},
        "pays": {"type": "keyword"},
        "grp": {"type": "keyword"},
    });
    let mapping = IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("villes", Some(mapping), json!({}), Default::default());
    let ville = |grp: &str| format!("ville-{grp}-{}", "x".repeat(151));
    let group = |n: usize| {
        if n < 3334 {
            "g0"
        } else if n < 4667 {
            "g1"
        } else {
            "g2"
        }
    };
    for chunk in (0..6_000_usize).collect::<Vec<_>>().chunks(1_000) {
        let writes = chunk
            .iter()
            .map(|&n| {
                let grp = group(n);
                DocumentWriteOperation::Index {
                    index: "villes".to_owned(),
                    id: format!("d{n:05}"),
                    source: json!({"ville": ville(grp), "pays": "xx", "grp": grp}),
                }
            })
            .collect();
        assert!(state
            .apply_document_writes(writes)
            .iter()
            .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));
    }
    state.refresh_index("villes").unwrap();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move {
        axum::serve(listener, app_router_with_state(shared))
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let body = json!({
        "size": 0,
        "track_total_hits": true,
        "query": {"bool": {
            "must": [{"term": {"pays": "xx"}}],
            "must_not": [{"term": {"grp": "g0"}}],
        }},
        "aggs": {"villes": {"terms": {"field": "ville.raw", "size": 10}}},
    });
    let search = || {
        client
            .post(format!("{base}/villes/_search?request_cache=false"))
            .body(body.to_string())
    };
    let (v1, v2) = (ville("g1"), ville("g2"));
    let expected = BTreeMap::from([(v1.as_str(), 1333_u64), (v2.as_str(), 1333)]);

    // The first request warms the worker's caches; the second is the
    // measured one. Both must answer exactly, under the limit.
    for attempt in 0..2 {
        let response = search().send().await.unwrap();
        assert_eq!(response.status(), 200, "attempt {attempt}");
        let answer: Value = response.json().await.unwrap();
        assert_eq!(answer["hits"]["total"]["value"], 2666, "{answer}");
        let buckets = answer["aggregations"]["villes"]["buckets"]
            .as_array()
            .expect("terms buckets");
        let counts: BTreeMap<&str, u64> = buckets
            .iter()
            .map(|bucket| {
                (
                    bucket["key"].as_str().expect("keyword key"),
                    bucket["doc_count"].as_u64().expect("document count"),
                )
            })
            .collect();
        assert_eq!(counts, expected, "{answer}");
    }
}
