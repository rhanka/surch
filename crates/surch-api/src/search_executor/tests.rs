use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    task::{Context, Waker},
};

use axum::{
    body::to_bytes,
    extract::{Path, Query, State},
    http::StatusCode,
};
use serde_json::{json, Value};

use super::*;
use crate::{
    msearch::{index_msearch_state_handler, run_items},
    search::{parse_search_request, run_search_with_context, search_handler},
    state::{DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};

const WAIT: Duration = Duration::from_secs(10);

fn executor(workers: usize, queue_capacity: usize, queue_bytes: usize) -> SearchExecutor {
    SearchExecutor::new(Config {
        workers: NonZeroUsize::new(workers).unwrap(),
        queue_capacity: Some(queue_capacity),
        queue_bytes,
    })
}

fn hold_worker(executor: &SearchExecutor) -> (mpsc::Sender<()>, impl Future<Output = Response>) {
    let (release, hold) = mpsc::channel();
    let active = executor
        .submit(
            Endpoint::Search,
            0,
            Box::new(move |_| {
                hold.recv_timeout(WAIT).unwrap();
                StatusCode::OK.into_response()
            }),
        )
        .unwrap();
    (release, async move { active.await.unwrap() })
}

fn assert_pending<F: Future>(future: Pin<&mut F>) {
    assert!(future
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
}

async fn read_json(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), usize::MAX).await.unwrap()).unwrap()
}

#[tokio::test]
async fn msearch_items_complete_out_of_order_within_the_envelope_bound() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(3, 2, DEFAULT_QUEUE_BYTES));
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let (releases, gates): (Vec<_>, Vec<_>) = (0..4).map(|_| mpsc::channel()).unzip();

    let mut batch = Box::pin(run_items(
        gates.into_iter().enumerate().collect(),
        2,
        false,
        |(item, gate), admission| {
            let started = started.clone();
            execute_search_work(
                &state,
                Endpoint::MultiSearchItem,
                0,
                Some(admission),
                move |_| {
                    started.send(item).unwrap();
                    gate.recv_timeout(WAIT).unwrap();
                    Ok(json!(item))
                },
            )
        },
    ));
    assert_pending(batch.as_mut());
    let first = tokio::time::timeout(WAIT, starts.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(WAIT, starts.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first.min(second), 0);
    assert_eq!(first.max(second), 1);
    {
        let queue = state.search_executor().shared.queue.lock().unwrap();
        assert_eq!(queue.active, 2);
        assert!(queue.ready.is_empty());
        assert!(queue.waiting.is_empty());
    }
    releases[1].send(()).unwrap();
    for (next, release) in releases.iter().enumerate().skip(2) {
        tokio::select! {
            started = starts.recv() => assert_eq!(started, Some(next)),
            _ = &mut batch => panic!("the first child is still running"),
            _ = tokio::time::sleep(WAIT) => panic!("finished child must make room for the next one"),
        }
        release.send(()).unwrap();
    }
    releases[0].send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, batch).await.unwrap(),
        vec![json!(0), json!(1), json!(2), json!(3)]
    );
}

#[tokio::test]
async fn three_default_msearch_windows_admit_all_items_and_leave_room_for_a_unit_search() {
    let state = AppRouterState::default().app;
    // Match the one-core deployment without depending on the test host's quota.
    state.set_search_executor_for_test(SearchExecutor::new(Config {
        workers: NonZeroUsize::MIN,
        queue_capacity: None,
        queue_bytes: DEFAULT_QUEUE_BYTES,
    }));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    let concurrency = state.search_executor().default_msearch_concurrency();
    assert_eq!(concurrency, 1);

    let (first_started, first_running) = oneshot::channel();
    let (release_first, first_gate) = mpsc::channel();
    let (release_last, last_gate) = mpsc::channel();
    let mut gates: Vec<_> = (0..50).map(|_| None).collect();
    gates[0] = Some((Some(first_started), first_gate));
    gates[49] = Some((None, last_gate));
    let mut first_batch = Box::pin(run_items(gates, concurrency, true, |gate, admission| {
        execute_search_work(
            &state,
            Endpoint::MultiSearchItem,
            4,
            Some(admission),
            move |_| {
                if let Some((started, gate)) = gate {
                    if let Some(started) = started {
                        started.send(()).unwrap();
                    }
                    gate.recv_timeout(WAIT).unwrap();
                }
                Ok(json!({"status": 200}))
            },
        )
    }));
    assert_pending(first_batch.as_mut());
    tokio::time::timeout(WAIT, first_running)
        .await
        .unwrap()
        .unwrap();

    // A second envelope occupies one waiting slot. The third waits for a
    // slot inside its async task and leaves room for the real _search handler.
    let run_batch = || {
        run_items(vec![(); 50], concurrency, true, |(), admission| {
            execute_search_work(
                &state,
                Endpoint::MultiSearchItem,
                4,
                Some(admission),
                |_| Ok(json!({"status": 200})),
            )
        })
    };
    let mut second_batch = Box::pin(run_batch());
    let mut third_batch = Box::pin(run_batch());
    assert_pending(second_batch.as_mut());
    assert_pending(third_batch.as_mut());
    {
        let queue = state.search_executor().shared.queue.lock().unwrap();
        assert_eq!(queue.waiting.len(), 1);
        assert_eq!(queue.waiting_bytes, 4);
    }

    let mut unit = Box::pin(search_handler(
        State(state.clone()),
        Path("products".to_owned()),
        Query(Default::default()),
        "{}".to_owned(),
    ));
    assert_pending(unit.as_mut());
    release_first.send(()).unwrap();
    let mut batches = Box::pin(async { tokio::join!(&mut first_batch, second_batch, third_batch) });
    let unit = tokio::select! {
        unit = &mut unit => unit.into_response(),
        _ = &mut batches => panic!("the batch finished before the unit search"),
        _ = tokio::time::sleep(WAIT) => panic!("the unit search starved behind the batch"),
    };
    assert_eq!(unit.status(), StatusCode::OK);
    assert_eq!(read_json(unit).await["hits"]["hits"][0]["_id"], "sku-1");
    release_last.send(()).unwrap();
    let (first, second, third) = tokio::time::timeout(WAIT, batches).await.unwrap();
    for responses in [first, second, third] {
        assert_eq!(responses, vec![json!({"status": 200}); 50]);
    }
}

// Queue the real envelope behind one worker, then hold that worker again
// between parsing and polling the envelope's child jobs.
async fn parsed_msearch_with_busy_worker(
    state: &AppState,
    concurrency: usize,
    items: usize,
) -> (
    Pin<Box<impl Future<Output = Response>>>,
    mpsc::Sender<()>,
    PendingJob<Response>,
) {
    let executor = state.search_executor();
    let (release_initial, initial) = hold_worker(executor);
    let mut batch = Box::pin({
        let state = state.clone();
        async move {
            index_msearch_state_handler(
                State(state),
                Path("products".to_owned()),
                Query(
                    [(
                        "max_concurrent_searches".to_owned(),
                        concurrency.to_string(),
                    )]
                    .into(),
                ),
                "{}\n{}\n".repeat(items),
            )
            .await
            .into_response()
        }
    });
    assert_pending(batch.as_mut());
    let (release, gate) = mpsc::channel();
    let (started, running) = oneshot::channel();
    let worker = executor
        .submit(
            Endpoint::Search,
            0,
            Box::new(move |_| {
                started.send(()).unwrap();
                gate.recv_timeout(WAIT).unwrap();
                StatusCode::OK.into_response()
            }),
        )
        .unwrap();
    release_initial.send(()).unwrap();
    assert_eq!(initial.await.status(), StatusCode::OK);
    tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    (batch, release, worker)
}

#[tokio::test]
async fn msearch_returns_item_rejections_inside_a_successful_envelope() {
    crate::metrics::install_global().unwrap();
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    let (mut batch, release, worker) = parsed_msearch_with_busy_worker(&state, 4, 4).await;
    assert_pending(batch.as_mut());
    assert_eq!(
        state
            .search_executor()
            .shared
            .queue
            .lock()
            .unwrap()
            .waiting
            .len(),
        2
    );
    release.send(()).unwrap();
    assert_eq!(worker.await.unwrap().status(), StatusCode::OK);
    let response = tokio::time::timeout(WAIT, batch).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    let took = body["took"].as_u64().unwrap();
    let items = body["responses"].as_array().unwrap();
    assert_eq!(items.len(), 4);
    for item in &items[..2] {
        assert_eq!(item["status"], 200);
        assert!(item["took"].as_u64().unwrap() <= took);
    }
    for item in &items[2..] {
        let cause = json!({
            "type": "es_rejected_execution_exception",
            "reason": "rejected execution on surch/search: queue capacity [2]",
        });
        assert_eq!(
            item,
            &json!({
                "error": {"root_cause": [cause.clone()], "type": cause["type"], "reason": cause["reason"]},
                "status": 429,
            })
        );
    }

    let response = crate::metrics::prometheus_handler().await;
    let metrics = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let metrics = std::str::from_utf8(&metrics).unwrap();
    for outcome in ["admitted", "rejected"] {
        assert!(metrics.lines().any(|line| {
            line.starts_with("surch_msearch_items_total{")
                && line.contains("endpoint=\"_msearch\"")
                && line.contains(&format!("outcome=\"{outcome}\""))
        }));
    }
}

#[tokio::test]
async fn dropping_an_msearch_envelope_releases_all_waiting_children() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    let (mut batch, release, worker) = parsed_msearch_with_busy_worker(&state, 2, 50).await;
    assert_pending(batch.as_mut());
    let executor = state.search_executor();
    {
        let queue = executor.shared.queue.lock().unwrap();
        assert_eq!(queue.waiting.len(), 2);
        assert_eq!(queue.waiting_bytes, 8);
    }
    drop(batch);
    {
        let queue = executor.shared.queue.lock().unwrap();
        assert!(queue.waiting.is_empty());
        assert_eq!(queue.waiting_bytes, 0);
        assert_eq!(queue.active, 1);
    }
    release.send(()).unwrap();
    assert_eq!(worker.await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn workers_skip_abandoned_items_even_before_their_receivers_close() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 1, DEFAULT_QUEUE_BYTES));
    let (release, active) = hold_worker(state.search_executor());
    let abandoned = Arc::new(AtomicBool::new(false));
    let ran = Arc::new(AtomicBool::new(false));
    let mut item = Box::pin(execute_search_work(
        &state,
        Endpoint::MultiSearchItem,
        4,
        Some(BatchItemAdmission {
            use_default_concurrency: false,
            abandoned: Arc::clone(&abandoned),
        }),
        {
            let ran = Arc::clone(&ran);
            move |_| {
                ran.store(true, Ordering::Relaxed);
                Ok(())
            }
        },
    ));
    assert_pending(item.as_mut());
    abandoned.store(true, Ordering::Release);
    release.send(()).unwrap();
    assert_eq!(active.await.status(), StatusCode::OK);
    let result = tokio::time::timeout(WAIT, item.as_mut()).await.unwrap();
    assert!(result.is_err());
    assert!(!ran.load(Ordering::Relaxed));
}

async fn wait_for_queue(executor: &SearchExecutor, active: usize, waiting: usize) {
    tokio::time::timeout(WAIT, async {
        loop {
            {
                let queue = executor.shared.queue.lock().unwrap();
                if queue.active == active && queue.waiting.len() == waiting {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("expected number of active and waiting searches");
}

#[tokio::test]
async fn search_routes_share_admission_and_http_stays_responsive_under_load() {
    const WORKERS: usize = 2;
    const CAPACITY: usize = 2;
    crate::metrics::install_global().unwrap();
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    state.set_search_executor_for_test(executor(WORKERS, CAPACITY, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.index_document("products", "sku-2", json!({"name": "chair"}));
    let writes = (0..1024)
        .map(|id| DocumentWriteOperation::Index {
            index: "load".to_owned(),
            id: id.to_string(),
            source: json!({"id": id, "name": "search executor load fixture"}),
            status: 201,
        })
        .collect();
    let written = state.apply_document_writes(writes);
    assert_eq!(written.len(), 1024);
    assert!(written
        .iter()
        .all(|item| matches!(item, DocumentWriteResult::Applied { .. })));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        axum::serve(listener, crate::app_router_with_state(shared))
            .await
            .unwrap();
    });
    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .build()
        .unwrap();
    let first_page: Value = client
        .post(format!("{base}/products/_search?scroll=1m"))
        .body(r#"{"size":1}"#)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    let scroll_body = json!({"scroll":"1m", "scroll_id": first_page["_scroll_id"]}).to_string();

    // Keep two workers doing real search work until HTTP has answered while
    // both are occupied. Drop releases the workers on assertion failures.
    struct StopLoad(Arc<AtomicBool>);
    impl Drop for StopLoad {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    let load = StopLoad(Arc::new(AtomicBool::new(false)));
    let executor = state.search_executor();
    let mut active = Vec::new();
    for _ in 0..WORKERS {
        let stop = Arc::clone(&load.0);
        let worker_state = state.for_bounded_search();
        let (started, ready) = oneshot::channel();
        let receiver = executor
            .submit(
                Endpoint::Search,
                0,
                Box::new(move |context| {
                    let thread = thread::current();
                    assert!(thread.name().unwrap().starts_with("surch-search-"));
                    let request = parse_search_request(r#"{"size":1024}"#).unwrap();
                    let indices = ["load".to_owned()];
                    let search = || {
                        let result = run_search_with_context(
                            &worker_state,
                            &indices,
                            &request,
                            Some(context),
                        )
                        .unwrap();
                        assert_eq!(result.hits.hits.len(), 1024);
                    };
                    search();
                    started.send(()).unwrap();
                    while !stop.load(Ordering::Relaxed) {
                        search();
                    }
                    StatusCode::OK.into_response()
                }),
            )
            .unwrap();
        tokio::time::timeout(WAIT, ready).await.unwrap().unwrap();
        active.push(receiver);
    }

    let search = client
        .post(format!("{base}/products/_search?request_cache=false"))
        .body(r#"{"query":{"match_all":{}},"size":1}"#);
    let waiting_search = tokio::spawn(search.send());
    wait_for_queue(executor, WORKERS, 1).await;
    let count = client.post(format!("{base}/products/_count")).body("{}");
    let waiting_count = tokio::spawn(count.send());
    wait_for_queue(executor, WORKERS, CAPACITY).await;

    let root = tokio::time::timeout(Duration::from_secs(2), client.get(&base).send())
        .await
        .expect("root answers while search workers are occupied")
        .unwrap();
    assert_eq!(root.status(), StatusCode::OK);

    for (path, body) in [
        ("/products/_search", "{}"),
        ("/products/_count", "{}"),
        ("/_msearch", "{\"index\":\"products\"}\n{}\n"),
        ("/products/_msearch", "{}\n{}\n"),
        ("/products/_search?scroll=1m", "{}"),
        ("/_search/scroll", &scroll_body),
    ] {
        let response = client
            .post(format!("{base}{path}"))
            .body(body.to_owned())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS, "{path}");
        assert_eq!(
            response.text().await.unwrap(),
            concat!(
                r#"{"error":{"root_cause":[{"type":"es_rejected_execution_exception","reason":"#,
                r#""rejected execution on surch/search: queue capacity [2]"}],"#,
                r#""type":"es_rejected_execution_exception","reason":"rejected execution on surch/search: queue capacity [2]"},"status":429}"#,
            )
        );
    }
    wait_for_queue(executor, WORKERS, CAPACITY).await;
    drop(load);
    for job in active {
        assert_eq!(job.await.unwrap().status(), StatusCode::OK);
    }

    let search = waiting_search
        .await
        .unwrap()
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    let took = serde_json::from_str::<Value>(&search).unwrap()["took"]
        .as_u64()
        .unwrap();
    // Match the response bytes, allowing the existing elapsed-time field.
    assert_eq!(
        search,
        format!(
            concat!(
                r#"{{"took":{},"timed_out":false,"_shards":{{"total":1,"successful":1,"skipped":0,"failed":0}},"#,
                r#""hits":{{"total":{{"value":2,"relation":"eq"}},"max_score":1.0,"hits":["#,
                r#"{{"_index":"products","_id":"sku-1","_score":1.0,"_source":{{"name":"desk"}}}}]}}}}"#,
            ),
            took
        )
    );
    let count = waiting_count
        .await
        .unwrap()
        .unwrap()
        .error_for_status()
        .unwrap()
        .text()
        .await
        .unwrap();
    assert_eq!(
        count,
        r#"{"count":2,"_shards":{"total":1,"successful":1,"skipped":0,"failed":0}}"#
    );

    let next: Value = client
        .post(format!("{base}/_search/scroll"))
        .body(scroll_body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(next["hits"]["hits"][0]["_id"], "sku-2");

    let metrics = client
        .get(format!("{base}/_prometheus_metrics"))
        .send()
        .await
        .unwrap()
        .text()
        .await
        .unwrap();
    for name in [
        "surch_search_executor_workers",
        "surch_search_executor_active",
        "surch_search_executor_queue_depth",
        "surch_search_executor_queue_bytes",
        "surch_search_executor_queue_capacity",
        "surch_search_queue_wait_seconds_count",
        "surch_search_rejected_total",
        "surch_search_execution_seconds_count",
    ] {
        assert!(metrics.contains(name), "missing {name}");
    }
    server.abort();
}

#[tokio::test]
async fn errors_and_panics_reuse_the_execution_slot() {
    let executor = executor(1, 0, 0);
    let (worker, thread_id) = oneshot::channel();
    let failed = executor
        .submit(
            Endpoint::Search,
            0,
            Box::new(move |_| {
                worker.send(thread::current().id()).unwrap();
                parse_search_request("invalid JSON")
                    .unwrap_err()
                    .into_response()
            }),
        )
        .unwrap();
    assert_eq!(failed.await.unwrap().status(), StatusCode::BAD_REQUEST);
    let thread_id = thread_id.await.unwrap();

    let panicked = executor
        .submit(Endpoint::Search, 0, Box::new(|_| panic!("search failure")))
        .unwrap();
    assert_eq!(
        panicked.await.unwrap_err().status,
        StatusCode::INTERNAL_SERVER_ERROR.as_u16()
    );

    let recovered = executor
        .submit(
            Endpoint::Search,
            0,
            Box::new(move |_| {
                assert_eq!(thread::current().id(), thread_id);
                StatusCode::OK.into_response()
            }),
        )
        .unwrap();
    assert_eq!(recovered.await.unwrap().status(), StatusCode::OK);
}

#[tokio::test]
async fn dropping_a_waiting_search_releases_its_slot_and_bytes() {
    let executor = executor(1, 1, 4);
    let (release, active) = hold_worker(&executor);
    let ran = Arc::new(AtomicBool::new(false));
    let abandoned = executor
        .submit(Endpoint::Search, 4, {
            let ran = Arc::clone(&ran);
            Box::new(move |_| {
                ran.store(true, Ordering::Relaxed);
                StatusCode::OK.into_response()
            })
        })
        .unwrap();
    assert_eq!(executor.shared.queue.lock().unwrap().waiting.len(), 1);
    drop(abandoned);

    let next = executor
        .submit(
            Endpoint::Search,
            4,
            Box::new(|_| StatusCode::OK.into_response()),
        )
        .expect("the replacement needs the cancelled job's slot and four bytes");
    release.send(()).unwrap();
    assert_eq!(active.await.status(), StatusCode::OK);
    assert_eq!(next.await.unwrap().status(), StatusCode::OK);
    assert!(!ran.load(Ordering::Relaxed));
}

#[tokio::test]
async fn a_worker_skips_a_disconnected_job_reserved_for_execution() {
    let executor = executor(1, 1, 4);
    let shared = Arc::clone(&executor.shared);
    // Control when the worker starts so the first job is still ready on drop.
    shared.queue.lock().unwrap().started_workers = 1;
    let ran = Arc::new(AtomicBool::new(false));
    let abandoned = executor
        .submit(Endpoint::Search, 0, {
            let ran = Arc::clone(&ran);
            Box::new(move |_| {
                ran.store(true, Ordering::Relaxed);
                StatusCode::OK.into_response()
            })
        })
        .unwrap();
    let next = executor
        .submit(
            Endpoint::Search,
            4,
            Box::new(|_| StatusCode::OK.into_response()),
        )
        .unwrap();
    drop(abandoned);
    drop(executor);

    worker(&shared);
    assert_eq!(next.await.unwrap().status(), StatusCode::OK);
    assert!(!ran.load(Ordering::Relaxed));
}

#[tokio::test]
async fn dropping_a_waiting_scroll_leaves_its_next_page_available() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.index_document("products", "sku-2", json!({"name": "chair"}));
    let first = crate::search::search_handler(
        State(state.clone()),
        axum::extract::Path("products".to_owned()),
        axum::extract::Query([("scroll".to_owned(), "1m".to_owned())].into()),
        r#"{"size":1}"#.to_owned(),
    )
    .await
    .into_response();
    assert_eq!(first.status(), StatusCode::OK);
    let first: Value =
        serde_json::from_slice(&to_bytes(first.into_body(), usize::MAX).await.unwrap()).unwrap();
    let body = json!({"scroll_id": first["_scroll_id"]}).to_string();

    let executor = state.search_executor();
    let (release, active) = hold_worker(executor);
    let mut abandoned = Box::pin(crate::search::scroll_handler(
        State(state.clone()),
        body.clone(),
    ));
    assert!(abandoned
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    assert_eq!(executor.shared.queue.lock().unwrap().waiting.len(), 1);
    drop(abandoned);

    release.send(()).unwrap();
    assert_eq!(active.await.status(), StatusCode::OK);
    let retry = crate::search::scroll_handler(State(state), body)
        .await
        .into_response();
    assert_eq!(retry.status(), StatusCode::OK);
    let next: Value =
        serde_json::from_slice(&to_bytes(retry.into_body(), usize::MAX).await.unwrap()).unwrap();
    assert_eq!(next["hits"]["hits"][0]["_id"], "sku-2");
}

#[tokio::test]
async fn queued_bytes_are_bounded_and_jobs_drain_in_fifo_order() {
    let executor = executor(1, 2, 4);
    let (release, hold) = mpsc::channel();
    let active = executor
        .submit(
            Endpoint::Search,
            0,
            Box::new(move |_| {
                hold.recv_timeout(WAIT).unwrap();
                StatusCode::OK.into_response()
            }),
        )
        .unwrap();
    let (order, received) = mpsc::channel();
    let first = executor
        .submit(Endpoint::Search, 3, {
            let order = order.clone();
            Box::new(move |_| {
                order.send(1).unwrap();
                StatusCode::OK.into_response()
            })
        })
        .unwrap();
    let exceeds_bytes = executor.submit(
        Endpoint::Search,
        2,
        Box::new(|_| panic!("must be rejected")),
    );
    let Err(error) = exceeds_bytes else {
        panic!("the request must exceed the queue byte budget");
    };
    assert_eq!(error.status, 429);
    assert_eq!(
        error.error.reason,
        "rejected execution on surch/search: queue byte budget [4] bytes"
    );
    assert_eq!(
        error.error.root_cause.unwrap()[0]["reason"],
        error.error.reason
    );
    let second = executor
        .submit(
            Endpoint::Search,
            1,
            Box::new(move |_| {
                order.send(2).unwrap();
                StatusCode::OK.into_response()
            }),
        )
        .unwrap();

    let workers = Arc::downgrade(&executor.shared);
    drop(executor);
    release.send(()).unwrap();
    for job in [active, first, second] {
        assert_eq!(job.await.unwrap().status(), StatusCode::OK);
    }
    assert_eq!(received.into_iter().collect::<Vec<_>>(), [1, 2]);
    tokio::time::timeout(WAIT, async {
        while workers.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await
    .expect("search workers shut down after draining");
}
