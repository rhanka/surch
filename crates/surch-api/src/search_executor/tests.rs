use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    task::{Context, Waker},
};

use axum::{body::to_bytes, extract::State, http::StatusCode};
use serde_json::{json, Value};

use super::*;
use crate::{
    search::{parse_search_request, run_search_with_context},
    state::{DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};

const WAIT: Duration = Duration::from_secs(10);

fn executor(workers: usize, queue_capacity: usize, queue_bytes: usize) -> SearchExecutor {
    SearchExecutor::new(Config {
        workers: NonZeroUsize::new(workers).unwrap(),
        queue_capacity,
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
        panicked.await.unwrap().status(),
        StatusCode::INTERNAL_SERVER_ERROR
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
