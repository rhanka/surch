use std::{
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    task::{Context, Waker},
    time::{Duration, Instant},
};

use axum::{
    body::{to_bytes, Body},
    extract::{Path, Query, State},
    http::{Request, StatusCode},
};
use futures_util::FutureExt;
use serde_json::{json, Value};
use tokio::sync::Notify;
use tower::ServiceExt;

use super::*;
use crate::{
    msearch::{index_msearch_state_handler, run_items},
    search::{parse_search_request, run_search_with_context},
    state::{DocumentWriteOperation, DocumentWriteResult},
    AppRouterState,
};

const WAIT: Duration = Duration::from_secs(10);

fn executor(workers: usize, queue_capacity: usize, queue_bytes: usize) -> SearchExecutor {
    executor_with_max_duration(workers, queue_capacity, queue_bytes, None)
}

fn executor_with_max_duration(
    workers: usize,
    queue_capacity: usize,
    queue_bytes: usize,
    max_duration: Option<Duration>,
) -> SearchExecutor {
    SearchExecutor::new(Config {
        workers: NonZeroUsize::new(workers).unwrap(),
        queue_capacity,
        max_wait: None,
        queue_bytes,
        memory_limit: DEFAULT_MEMORY_LIMIT,
        max_duration,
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
    let (_, reservation) = execute_msearch_envelope(&state, 40, |_| Ok(()))
        .await
        .unwrap();
    let (started, mut starts) = tokio::sync::mpsc::unbounded_channel();
    let (releases, gates): (Vec<_>, Vec<_>) = (0..4).map(|_| mpsc::channel()).unzip();

    let mut batch = Box::pin(run_items(
        gates.into_iter().enumerate().collect(),
        2,
        reservation,
        |(item, gate), admission| {
            let started = started.clone();
            execute_msearch_item(&state, admission, move |_| {
                started.send(item).unwrap();
                gate.recv_timeout(WAIT).unwrap();
                Ok(json!(item))
            })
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
        assert_eq!(queue.waiting_len() + queue.children.len(), 0);
        assert_eq!(queue.reserved_bytes, 40);
    }
    releases[1].send(()).unwrap();
    for (next, release) in releases.iter().enumerate().skip(2) {
        tokio::select! {
            started = starts.recv() => assert_eq!(started, Some(next)),
            _ = &mut batch => panic!("the first child is still running"),
            _ = tokio::time::sleep(WAIT) => panic!("finished child must make room for the next one"),
        }
        assert_eq!(
            state
                .search_executor()
                .shared
                .queue
                .lock()
                .unwrap()
                .reserved_bytes,
            40
        );
        release.send(()).unwrap();
    }
    releases[0].send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, batch).await.unwrap(),
        vec![json!(0), json!(1), json!(2), json!(3)]
    );
    let queue = state.search_executor().shared.queue.lock().unwrap();
    assert_eq!(queue.reserved_bytes, 0);
    assert_eq!(queue.batches, 0);
}

fn post(router: &axum::Router, path: &str, body: String) -> impl Future<Output = Response> {
    let response = router
        .clone()
        .oneshot(Request::post(path).body(Body::from(body)).unwrap());
    async move { response.await.unwrap() }
}

const QUEUE_DELAY: Duration = Duration::from_millis(30);

#[tokio::test]
async fn excess_msearch_envelopes_get_global_rejections_and_leave_a_unit_slot() {
    const BATCH: &str = "{}\n{}\n";
    // In the first case the batch side is full. In the second it has
    // another slot, but the next body would exceed the shared byte budget.
    for (capacity, budget, limit) in [
        (3, 20, "queue capacity [3]"),
        (4, 14, "queue byte budget [14] bytes"),
    ] {
        let shared = AppRouterState::default();
        let state = shared.app.clone();
        state.set_search_executor_for_test(executor(1, capacity, budget));
        state.index_document("products", "sku-1", json!({"name": "desk"}));
        let router = crate::app_router_with_state(shared);
        let executor = state.search_executor();
        let (release, worker) = hold_worker(executor);
        let mut admitted = Vec::new();

        for _ in 0..8 {
            let mut envelope = Box::pin(post(&router, "/products/_msearch", BATCH.to_owned()));
            match envelope.as_mut().now_or_never() {
                None => admitted.push(envelope),
                Some(response) => assert_search_rejection(response, limit).await,
            }
            let queue = executor.shared.queue.lock().unwrap();
            assert_eq!(queue.waiting_envelopes.len(), admitted.len());
            assert_eq!(queue.batches, admitted.len());
            assert_eq!(queue.reserved_bytes, admitted.len() * BATCH.len());
            assert!(queue.reserved_bytes <= budget);
        }
        assert_eq!(admitted.len(), 2);

        let mut unit = Box::pin(post(&router, "/products/_search", "{}".to_owned()));
        assert_pending(unit.as_mut());
        assert_eq!(executor.shared.queue.lock().unwrap().reserved_bytes, 14);

        drop(admitted);
        {
            let queue = executor.shared.queue.lock().unwrap();
            assert_eq!(queue.waiting_units.len(), 1);
            assert_eq!(queue.batches, 0);
            assert_eq!(queue.reserved_bytes, 2);
        }
        release.send(()).unwrap();
        assert_eq!(worker.await.status(), StatusCode::OK);
        assert_eq!(
            tokio::time::timeout(WAIT, unit).await.unwrap().status(),
            StatusCode::OK
        );
        assert_eq!(executor.shared.queue.lock().unwrap().reserved_bytes, 0);
    }
}

async fn assert_search_rejection(response: Response, limit: &str) {
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let cause = json!({
        "type": "es_rejected_execution_exception",
        "reason": format!("rejected execution on surch/search: {limit}"),
    });
    assert_eq!(
        read_json(response).await,
        json!({
            "error": {"root_cause": [cause.clone()], "type": cause["type"], "reason": cause["reason"]},
            "status": 429,
        })
    );
}

#[tokio::test]
async fn parsed_envelopes_keep_their_count_reservation_with_an_idle_worker() {
    for capacity in [0, 1] {
        let shared = AppRouterState::default();
        let state = shared.app.clone();
        state.set_search_executor_for_test(executor(1, capacity, DEFAULT_QUEUE_BYTES));
        let router = crate::app_router_with_state(shared);
        let (_, reservation) = execute_msearch_envelope(&state, 6, |_| Ok(()))
            .await
            .unwrap();
        {
            let queue = state.search_executor().shared.queue.lock().unwrap();
            assert_eq!(queue.batches, 1);
            assert_eq!(queue.active, 0);
            assert_eq!(queue.waiting_len() + queue.children.len(), 0);
        }

        let mut excess = Box::pin(post(&router, "/products/_msearch", "{}\n{}\n".to_owned()));
        let response = excess
            .as_mut()
            .now_or_never()
            .expect("excess must not wait");
        assert_search_rejection(response, &format!("queue capacity [{capacity}]")).await;
        drop(reservation);
        assert_eq!(
            post(&router, "/products/_msearch", "{}\n{}\n".to_owned())
                .await
                .status(),
            StatusCode::OK
        );
    }
}

#[tokio::test]
async fn took_includes_queue_wait_on_cached_searches_scroll_pages_and_msearch() {
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.index_document("products", "sku-2", json!({"name": "chair"}));
    state.refresh_index("products").unwrap();
    let router = crate::app_router_with_state(shared);
    let cached = post(&router, "/products/_search", "{}".to_owned()).await;
    assert_eq!(cached.status(), StatusCode::OK);
    let initial_page = post(
        &router,
        "/products/_search?scroll=1m",
        r#"{"size":1}"#.to_owned(),
    )
    .await;
    assert_eq!(initial_page.status(), StatusCode::OK);
    let first_page = read_json(initial_page).await;
    let scroll_body = json!({"scroll":"1m", "scroll_id": first_page["_scroll_id"]}).to_string();

    for (path, body) in [
        ("/products/_search", "{}".to_owned()),
        ("/products/_search?request_cache=false", "{}".to_owned()),
        ("/_search/scroll", scroll_body),
        ("/products/_msearch", "{}\n{}\n".to_owned()),
    ] {
        let (release, worker) = hold_worker(state.search_executor());
        let mut response = Box::pin(post(&router, path, body));
        assert_pending(response.as_mut());
        tokio::time::sleep(QUEUE_DELAY).await;
        release.send(()).unwrap();
        assert_eq!(worker.await.status(), StatusCode::OK);
        let response = tokio::time::timeout(WAIT, response).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let took = read_json(response).await["took"].as_u64().unwrap();
        assert!(
            took >= QUEUE_DELAY.as_millis() as u64,
            "{path} took {took} ms"
        );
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
async fn msearch_items_wait_and_all_succeed_inside_an_admitted_envelope() {
    crate::metrics::install_global().unwrap();
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 3, DEFAULT_QUEUE_BYTES));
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
            .children
            .len(),
        2
    );
    tokio::time::sleep(QUEUE_DELAY).await;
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
        let item_took = item["took"].as_u64().unwrap();
        assert!(item_took >= QUEUE_DELAY.as_millis() as u64);
        assert!(item_took <= took);
    }
    for item in &items[2..] {
        assert_eq!(item["status"], 200);
    }

    let response = crate::metrics::prometheus_handler(axum::extract::State(state)).await;
    let metrics = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let metrics = std::str::from_utf8(&metrics).unwrap();
    assert!(metrics.lines().any(|line| {
        line.starts_with("surch_msearch_items_total{")
            && line.contains("endpoint=\"_msearch\"")
            && line.contains("outcome=\"admitted\"")
    }));
}

#[tokio::test]
async fn shutdown_refuses_waiting_and_new_requests_and_drains_open_msearch() {
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    state.set_search_executor_for_test(executor(1, 3, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    let router = crate::app_router_with_state(shared);
    let (mut batch, release, worker) = parsed_msearch_with_busy_worker(&state, 4, 5).await;
    assert_pending(batch.as_mut());
    let mut unit = Box::pin(post(&router, "/products/_search", "{}".to_owned()));
    let mut envelope = Box::pin(post(&router, "/products/_msearch", "{}\n{}\n".to_owned()));
    assert_pending(unit.as_mut());
    assert_pending(envelope.as_mut());

    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || state.refuse_waiting_searches());
    for response in [unit, envelope] {
        let response = tokio::time::timeout(WAIT, response).await.unwrap();
        assert_search_rejection(response, SHUTDOWN_REASON).await;
    }
    release.send(()).unwrap();
    assert_eq!(worker.await.unwrap().status(), StatusCode::OK);
    let response = tokio::time::timeout(WAIT, batch).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    let items = body["responses"].as_array().unwrap();
    assert_eq!(items.len(), 5);
    assert!(items.iter().all(|item| item["status"] == 200));
    wait_for_queue(state.search_executor(), 0, 0).await;

    let response = metrics::with_local_recorder(&recorder, || {
        post(&router, "/products/_search", "{}".to_owned())
            .now_or_never()
            .expect("new search must be refused at admission")
    });
    assert_search_rejection(response, SHUTDOWN_REASON).await;
    let report = handle.render();
    assert!(
        report.contains(r#"surch_search_rejected_total{endpoint="_msearch",reason="shutdown"} 1"#)
    );
    assert!(
        report.contains(r#"surch_search_rejected_total{endpoint="_search",reason="shutdown"} 2"#)
    );
    assert!(!report.contains("surch_search_queue_abandoned_total"));
    let queue = state.search_executor().shared.queue.lock().unwrap();
    assert_eq!(queue.open_envelopes, 0);
    assert_eq!(queue.batches, 0);
    assert_eq!(queue.reserved_bytes, 0);
}

#[test]
fn queue_wait_expiry_refuses_both_http_lanes_without_executing_them() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
            .block_on(async {
                let state = AppState::default();
                state.set_search_executor_for_test(SearchExecutor::new(Config {
                    workers: NonZeroUsize::MIN,
                    queue_capacity: 3,
                    queue_bytes: 16,
                    memory_limit: 0,
                    max_wait: Some(Duration::from_millis(10)),
                    max_duration: None,
                }));
                let executor = state.search_executor();
                let (release, worker) = hold_worker(executor);
                for endpoint in [Endpoint::Search, Endpoint::MultiSearch] {
                    let started_at = Instant::now();
                    let response = tokio::time::timeout(
                        WAIT,
                        execute(state.clone(), endpoint, 8, |_, _| {
                            panic!("expired job ran on a worker")
                        }),
                    )
                    .await
                    .unwrap();
                    assert!(started_at.elapsed() >= Duration::from_millis(10));
                    assert_search_rejection(response, "queue wait limit [10] ms").await;
                    let queue = executor.shared.queue.lock().unwrap();
                    assert_eq!(queue.waiting_len(), 0);
                    assert_eq!(queue.reserved_bytes, 0);
                    assert_eq!(queue.batches, 0);
                }
                release.send(()).unwrap();
                assert_eq!(worker.await.status(), StatusCode::OK);
                wait_for_queue(executor, 0, 0).await;
            });
    });
    let report = handle.render();
    for endpoint in ["_search", "_msearch"] {
        assert!(report.contains(&format!(
            r#"surch_search_waited_total{{endpoint="{endpoint}"}} 1"#
        )));
        assert!(report.contains(&format!(
            r#"surch_search_rejected_total{{endpoint="{endpoint}",reason="queue_wait"}} 1"#
        )));
    }
    assert!(!report.contains("surch_search_queue_abandoned_total"));
}

#[tokio::test]
async fn queue_deadline_leaves_a_promoted_request_on_its_worker() {
    let state = AppState::default();
    state.set_search_executor_for_test(SearchExecutor::new(Config {
        workers: NonZeroUsize::MIN,
        queue_capacity: 3,
        queue_bytes: 16,
        memory_limit: 0,
        max_wait: Some(Duration::from_millis(10)),
        max_duration: None,
    }));
    let executor = state.search_executor();
    let (release, worker) = hold_worker(executor);
    let (finish, gate) = mpsc::channel();
    let mut queued = Box::pin(execute(state.clone(), Endpoint::Search, 8, move |_, _| {
        gate.recv_timeout(WAIT).unwrap();
        StatusCode::OK.into_response()
    }));
    assert_pending(queued.as_mut());
    release.send(()).unwrap();
    assert_eq!(worker.await.status(), StatusCode::OK);

    tokio::time::sleep(QUEUE_DELAY).await;
    assert_pending(queued.as_mut());
    finish.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(WAIT, queued).await.unwrap().status(),
        StatusCode::OK
    );
    wait_for_queue(executor, 0, 0).await;
}

#[test]
fn disconnected_http_clients_release_waiting_unit_and_envelope_reservations() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let shared = AppRouterState::default();
                let state = shared.app.clone();
                state.set_search_executor_for_test(executor(1, 3, DEFAULT_QUEUE_BYTES));
                let executor = state.search_executor();
                let (release, worker) = hold_worker(executor);
                for (path, body) in [
                    ("/products/_search", "{}"),
                    ("/products/_msearch", "{}\n{}\n"),
                ] {
                    let (client, server) = start_http_request(shared.clone(), path, body).await;
                    wait_for_queue(executor, 1, 1).await;
                    assert_eq!(
                        executor.shared.queue.lock().unwrap().reserved_bytes,
                        body.len()
                    );
                    drop(client);
                    tokio::time::timeout(WAIT, server).await.unwrap().unwrap();
                    let queue = executor.shared.queue.lock().unwrap();
                    assert_eq!(queue.waiting_len(), 0);
                    assert_eq!(queue.reserved_bytes, 0);
                    assert_eq!(queue.batches, 0);
                }
                release.send(()).unwrap();
                assert_eq!(worker.await.status(), StatusCode::OK);
            });
    });
    let report = handle.render();
    for endpoint in ["_search", "_msearch"] {
        assert!(report.contains(&format!(
            r#"surch_search_queue_abandoned_total{{endpoint="{endpoint}"}} 1"#
        )));
    }
}

#[tokio::test]
async fn idle_worker_opens_next_envelope_after_open_reservation_drops() {
    for workers in [1, 4] {
        let state = AppState::default();
        state.set_search_executor_for_test(executor(workers, 10, DEFAULT_QUEUE_BYTES));
        let executor = state.search_executor();
        let limit = 2 * workers;
        let mut open = Vec::new();
        for _ in 0..limit {
            let (_, reservation) = execute_msearch_envelope(&state, 1, |_| Ok(()))
                .await
                .unwrap();
            open.push(reservation);
        }
        let mut cancelled = Box::pin(execute_msearch_envelope(&state, 1, |_| Ok(())));
        let mut next = Box::pin(execute_msearch_envelope(&state, 1, |_| Ok(())));
        assert_pending(cancelled.as_mut());
        assert_pending(next.as_mut());
        let delayed_drop = {
            let queue = executor.shared.queue.lock().unwrap();
            assert_eq!(queue.started_workers, 1);
            assert_eq!(queue.open_envelopes, limit);
            let waiting = queue.waiting_envelopes.front().unwrap();
            Arc::clone(waiting.batch.as_ref().unwrap())
        };
        drop(cancelled);
        assert_eq!(executor.shared.queue.lock().unwrap().open_envelopes, limit);

        // At four workers, block the only started thread to exercise promotion
        // onto a newly started worker. At one, promotion must wake it from idle.
        let busy = (workers > 1).then(|| hold_worker(executor));
        drop(open.pop().unwrap());
        let (_, next) = tokio::time::timeout(WAIT, next).await.unwrap().unwrap();
        {
            let queue = executor.shared.queue.lock().unwrap();
            assert_eq!(queue.started_workers, if workers == 1 { 1 } else { 2 });
            assert_eq!(queue.open_envelopes, limit);
            assert_eq!(queue.batches, limit + 1);
        }
        if let Some((release, worker)) = busy {
            release.send(()).unwrap();
            worker.await;
        }
        drop((next, open, delayed_drop));
        wait_for_queue(executor, 0, 0).await;
        let queue = executor.shared.queue.lock().unwrap();
        assert_eq!(queue.open_envelopes, 0);
        assert_eq!(queue.batches, 0);
        assert_eq!(queue.reserved_bytes, 0);
    }
}

#[tokio::test]
async fn direct_envelope_start_sets_the_next_lane_and_fifo_order() {
    let executor = executor(1, 5, DEFAULT_QUEUE_BYTES);
    let (release, gate) = mpsc::channel();
    let direct = executor
        .submit(
            Endpoint::MultiSearch,
            1,
            Box::new(move |_| {
                gate.recv_timeout(WAIT).unwrap();
                StatusCode::OK.into_response()
            }),
        )
        .unwrap();
    let (started, observed) = mpsc::channel();
    let mut waiting = Vec::new();
    for (id, endpoint) in [
        (0, Endpoint::MultiSearch),
        (1, Endpoint::MultiSearch),
        (2, Endpoint::Search),
        (3, Endpoint::Search),
    ] {
        let started = started.clone();
        waiting.push(
            executor
                .submit(
                    endpoint,
                    1,
                    Box::new(move |_| {
                        started.send(id).unwrap();
                        StatusCode::OK.into_response()
                    }),
                )
                .unwrap(),
        );
    }
    release.send(()).unwrap();
    assert_eq!(direct.await.unwrap().status(), StatusCode::OK);
    for job in waiting {
        assert_eq!(job.await.unwrap().status(), StatusCode::OK);
    }
    drop(started);
    assert_eq!(observed.into_iter().collect::<Vec<_>>(), [2, 0, 3, 1]);
    wait_for_queue(&executor, 0, 0).await;
}

#[tokio::test]
async fn default_wait_capacity_counts_http_requests_and_reserves_one_unit_slot() {
    for endpoint in [Endpoint::Search, Endpoint::MultiSearch] {
        let executor = executor(1, DEFAULT_QUEUE_CAPACITY, DEFAULT_QUEUE_BYTES);
        let (release, worker) = hold_worker(&executor);
        let submit =
            |endpoint| executor.submit(endpoint, 1, Box::new(|_| StatusCode::OK.into_response()));
        let capacity = match endpoint {
            Endpoint::MultiSearch => 999,
            _ => 1000,
        };
        let waiting: Vec<_> = (0..capacity).map(|_| submit(endpoint).unwrap()).collect();
        assert_search_rejection(
            submit(endpoint).err().unwrap().into_response(),
            "queue capacity [1000]",
        )
        .await;
        let reserved = match endpoint {
            Endpoint::MultiSearch => Some(submit(Endpoint::Search).unwrap()),
            _ => None,
        };
        assert_eq!(executor.shared.queue.lock().unwrap().waiting_len(), 1000);
        drop((waiting, reserved));
        assert_eq!(executor.shared.queue.lock().unwrap().reserved_bytes, 0);
        release.send(()).unwrap();
        assert_eq!(worker.await.status(), StatusCode::OK);
        wait_for_queue(&executor, 0, 0).await;
    }
}

#[tokio::test]
async fn only_a_direct_unit_request_can_exceed_the_queue_byte_budget() {
    let executor = executor(1, 3, 4);
    let submit =
        |endpoint| executor.submit(endpoint, 5, Box::new(|_| StatusCode::OK.into_response()));
    assert_eq!(
        submit(Endpoint::Search).unwrap().await.unwrap().status(),
        StatusCode::OK
    );
    assert_search_rejection(
        submit(Endpoint::MultiSearch).err().unwrap().into_response(),
        "queue byte budget [4] bytes",
    )
    .await;
    let (release, worker) = hold_worker(&executor);
    for endpoint in [Endpoint::Search, Endpoint::MultiSearch] {
        assert_search_rejection(
            submit(endpoint).err().unwrap().into_response(),
            "queue byte budget [4] bytes",
        )
        .await;
    }
    release.send(()).unwrap();
    assert_eq!(worker.await.status(), StatusCode::OK);
}

#[tokio::test]
async fn dropping_an_msearch_envelope_holds_bytes_until_the_worker_drops_its_child() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 3, DEFAULT_QUEUE_BYTES));
    let (mut batch, release, worker) = parsed_msearch_with_busy_worker(&state, 2, 50).await;
    assert_pending(batch.as_mut());
    let executor = state.search_executor();
    let (release_child, child_gate) = mpsc::channel();
    let (started, child_running) = oneshot::channel();
    let (done, child_done) = oneshot::channel();
    {
        let mut queue = executor.shared.queue.lock().unwrap();
        assert_eq!(queue.children.len(), 2);
        assert_eq!(queue.reserved_bytes, 300);
        let child = queue.children.front_mut().unwrap();
        let run = std::mem::replace(&mut child.run, Box::new(|_, _, _| unreachable!()));
        child.run = Box::new(move |shared, submitted_at, batch| {
            started.send(()).unwrap();
            child_gate.recv_timeout(WAIT).unwrap();
            run(shared, submitted_at, batch);
            done.send(()).unwrap();
        });
    }
    release.send(()).unwrap();
    assert_eq!(worker.await.unwrap().status(), StatusCode::OK);
    tokio::time::timeout(WAIT, child_running)
        .await
        .unwrap()
        .unwrap();

    drop(batch);
    {
        let queue = executor.shared.queue.lock().unwrap();
        assert_eq!(queue.waiting_len() + queue.children.len(), 0);
        assert_eq!(queue.reserved_bytes, 300);
        assert_eq!(queue.batches, 1);
        assert_eq!(queue.active, 1);
    }
    release_child.send(()).unwrap();
    tokio::time::timeout(WAIT, child_done)
        .await
        .unwrap()
        .unwrap();
    let queue = executor.shared.queue.lock().unwrap();
    assert_eq!(queue.reserved_bytes, 0);
    assert_eq!(queue.batches, 0);
}

#[tokio::test]
async fn default_concurrency_child_waits_with_its_envelopes_reservation() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 1, 6));
    let (_, reservation) = execute_msearch_envelope(&state, 6, |_| Ok(()))
        .await
        .unwrap();
    let executor = state.search_executor();
    let (release, worker) = hold_worker(executor);
    let mut batch = Box::pin(run_items(vec![()], 1, reservation, |(), admission| {
        execute_msearch_item(&state, admission, |_| Ok(json!(200)))
    }));
    assert_pending(batch.as_mut());
    {
        let queue = executor.shared.queue.lock().unwrap();
        assert_eq!(queue.children.len(), 1);
        assert_eq!(queue.waiting_len(), 0);
        assert_eq!(queue.reserved_bytes, 6);
        assert_eq!(queue.batches, 1);
    }
    release.send(()).unwrap();
    assert_eq!(worker.await.status(), StatusCode::OK);
    assert_eq!(
        tokio::time::timeout(WAIT, batch).await.unwrap(),
        vec![json!(200)]
    );
    assert_eq!(executor.shared.queue.lock().unwrap().reserved_bytes, 0);
}

#[tokio::test]
async fn workers_skip_abandoned_items_even_before_their_receivers_close() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    let (_, reservation) = execute_msearch_envelope(&state, 4, |_| Ok(()))
        .await
        .unwrap();
    let (release, active) = hold_worker(state.search_executor());
    let abandoned = Arc::new(AtomicBool::new(false));
    let ran = Arc::new(AtomicBool::new(false));
    let mut item = Box::pin(execute_msearch_item(
        &state,
        BatchItemAdmission {
            abandoned: Arc::clone(&abandoned),
            reservation,
        },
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
                if queue.active == active
                    && queue.ready.is_empty()
                    && queue.waiting_len() + queue.children.len() == waiting
                {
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
    state.refresh_index("products").unwrap();
    let writes = (0..1024)
        .map(|id| DocumentWriteOperation::Index {
            index: "load".to_owned(),
            id: id.to_string(),
            source: json!({"id": id, "name": "search executor load fixture"}),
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
    let error = panicked.await.unwrap_err().into_response();
    assert_eq!(error.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = read_json(error).await;
    assert_eq!(body["status"], 500);
    assert_eq!(body["error"]["type"], "exception");
    assert_eq!(body["error"]["reason"], "internal server error");
    assert_eq!(executor.job_count(), 0);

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
    assert_eq!(executor.shared.queue.lock().unwrap().waiting_units.len(), 1);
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
    state.refresh_index("products").unwrap();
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
    assert_eq!(executor.shared.queue.lock().unwrap().waiting_units.len(), 1);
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

/// Page TTL of the two P1-2 tests below: 10x `WAIT`. Every wait in the
/// window is bounded by a `WAIT` timeout that panics on expiry (worker
/// hold, gate, `entered`, running signal, queue drain), so the
/// cumulative wait budget stays under `P1_2_PAGE_TTL` by construction —
/// and both tests additionally assert the elapsed time since page
/// creation is still below the TTL at the registry observation. The
/// original `WAIT` TTL let a restored-but-unrotated page expire during
/// cumulative waits, so expiry alone could explain the replay 404 and
/// the test could stay green without `advance()` ever consuming the id
/// (review NO-GO on the first version of this test).
const P1_2_PAGE_TTL: Duration = Duration::from_secs(100);

/// One open P1-2 window: the scroll worker is gated at its first engine
/// checkpoint and the abandoning `Drop` is suspended after recording
/// the cancellation, before closing the receiver, on `drop_thread`.
/// Releasing `gate_tx` now exposes the worker to the landed cancel;
/// releasing `pause_release_tx` first lets `Drop` finish closing while
/// the worker is still gated. Both orders must preserve the old id.
struct P12Window {
    state: crate::state::AppState,
    context: surch_types::execution::ExecutionContext,
    gate_tx: mpsc::Sender<()>,
    pause_release_tx: mpsc::Sender<()>,
    drop_thread: std::thread::JoinHandle<()>,
    old_id: String,
    body: String,
    created_at: Instant,
}

async fn open_p12_window() -> P12Window {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.index_document("products", "sku-2", json!({"name": "chair"}));
    state.refresh_index("products").unwrap();
    let created_at = Instant::now();
    let old_id = state.scroll_table.insert(crate::scroll::ScrollContext {
        indices: vec!["products".into()],
        snapshot: state.scroll_snapshot(&["products".into()]).unwrap(),
        request: parse_search_request(r#"{"size":1}"#).unwrap(),
        cursor: 1,
        size: 1,
        expires_at: created_at + P1_2_PAGE_TTL,
    });
    let body = json!({"scroll_id": old_id, "scroll": "1m"}).to_string();
    let executor = state.search_executor();
    let (release_worker, active) = hold_worker(executor);
    let mut abandoned = Box::pin(crate::search::scroll_handler(
        State(state.clone()),
        body.clone(),
    ));
    assert_pending(abandoned.as_mut());
    assert_eq!(executor.shared.queue.lock().unwrap().waiting_units.len(), 1);

    // Hold the worker at its first checkpoint, after the page checkout
    // and before `finish()` (same queue rewrite as
    // `disconnect_running_request`, gated instead of spinning).
    let (running_tx, running) = oneshot::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    {
        let mut queue = executor.shared.queue.lock().unwrap();
        let job = queue.waiting_units.front_mut().unwrap();
        let run = std::mem::replace(&mut job.run, Box::new(|_, _, _| unreachable!()));
        job.run = Box::new(move |shared, submitted, batch| {
            let mut started = Some(running_tx);
            let mut gate = Some(gate_rx);
            surch_types::execution::test_checkpoints::observe(
                move |_, context| {
                    if let Some(tx) = started.take() {
                        tx.send(context.clone()).unwrap();
                        gate.take().unwrap().recv_timeout(WAIT).unwrap();
                    }
                },
                || run(shared, submitted, batch),
            );
        });
    }
    release_worker.send(()).unwrap();
    assert_eq!(active.await.status(), StatusCode::OK);
    let context = tokio::time::timeout(WAIT, running).await.unwrap().unwrap();

    // Abandon the request on a helper thread: its `Drop` records the
    // cancellation, signals `entered`, then suspends before the close.
    let (entered_tx, entered) = mpsc::channel();
    let (pause_release_tx, pause_release) = mpsc::channel();
    let pause = DropPause {
        entered: entered_tx,
        release: pause_release,
    };
    let drop_thread = std::thread::spawn(move || {
        arm_drop_pause(pause);
        drop(abandoned);
    });
    entered.recv_timeout(WAIT).unwrap();
    assert_eq!(
        executor.job_count(),
        1,
        "worker must still be running inside the window"
    );
    P12Window {
        state,
        context,
        gate_tx,
        pause_release_tx,
        drop_thread,
        old_id,
        body,
        created_at,
    }
}

/// Regression test for the preexisting P1-2 defect on `main` @ `a473fd2`
/// (classification `.remote/terms429-lot3-classification-codex-2712.md`,
/// demonstrated by PR #114; lot 3 is PR #113, whose `finish()` arbitration
/// under the registry lock this test must not weaken).
/// `PendingJob::drop` used to close the receiver BEFORE cancelling the
/// context. A worker that won `finish()` in between still ran `advance()`,
/// which consumed the old scroll id and published a new one; the response
/// carrying the new id was sent to the closed receiver and lost, so
/// replaying with the old id answered 404 although no page had ever been
/// delivered. The late cancel landed on an already-completed context and
/// could not roll the rotation back.
///
/// Same window and release order as the #114 characterization (worker
/// released while the abandoning `Drop` is suspended), opposite
/// expectation: the cancellation must be recorded before the receiver is
/// closed, so the released worker observes it, `advance()` arbitrates
/// against it and rolls the page back under the old id, and the replay
/// below answers 200. This test FAILS on the defective close-before-cancel
/// order (replay 404, `search_context_missing_exception`) and passes once
/// the cancel precedes the close. The control test
/// `p1_2_control_cancel_wins_before_finish_preserves_old_id` asserts the
/// same preserved outcome with the opposite release order.
///
/// Determinism: the single worker is held at its first engine checkpoint
/// (after the scroll page checkout, before `finish()`), the pending job
/// is dropped on a helper thread whose cfg(test) pause suspends `Drop`
/// inside the abandon sequence (see `arm_drop_pause` in the parent
/// module; test-only, thread-local, no production behavior change), and
/// only then is the worker released. Preservation is observed DIRECTLY
/// in the registry (`published_for_test`) while still inside the page
/// TTL: the old id itself, at its original cursor and expiry. Expiry
/// cannot explain either outcome — a rotated page would publish a
/// successor id at the advanced cursor, an expired one nothing at all.
/// The 200 replay is only the final consequence.
#[tokio::test]
async fn preexisting_p1_2_scroll_old_id_preserved_on_http_abandon() {
    let window = open_p12_window().await;

    // Release the worker while the abandoning Drop is suspended: the
    // cancellation recorded by Drop must win the arbitration, the
    // worker must not complete, and `advance()` must roll back instead
    // of consuming the old id for a response that will never be read.
    window.gate_tx.send(()).unwrap();
    wait_for_queue(window.state.search_executor(), 0, 0).await;
    assert_eq!(window.state.search_executor().job_count(), 0);
    assert_eq!(
        window.context.checkpoint(),
        Err(surch_types::execution::CancelCause::ClientDisconnected),
        "the disconnect cancel must have landed before the worker was released"
    );
    assert!(
        !window.context.is_completed_for_test(),
        "a cancelled context must not read COMPLETED \
         (checkpoint Ok alone accepts both RUNNING and COMPLETED)"
    );

    window.pause_release_tx.send(()).unwrap();
    window.drop_thread.join().unwrap();
    assert!(
        window.context.is_cancelled() && !window.context.is_completed_for_test(),
        "the abandoning Drop must leave the context cancelled, never completed"
    );

    // Direct preservation observation, after the window closed (worker
    // released, queue drained, Drop released) and still inside the
    // page TTL — expiry is causally excluded at this point.
    let elapsed = window.created_at.elapsed();
    assert!(
        elapsed < P1_2_PAGE_TTL,
        "registry observation at {elapsed:?} must precede page expiry \
         ({P1_2_PAGE_TTL:?}) for the survival below to prove preservation"
    );
    let published = window.state.scroll_table.published_for_test();
    assert_eq!(
        published.len(),
        1,
        "exactly the restored page may be published (a rotation would \
         publish a successor, an expired page none), published: {published:?}"
    );
    let (id, cursor, expires_at) = &published[0];
    assert_eq!(
        id, &window.old_id,
        "the old scroll id itself must survive (no rotation on abandon)"
    );
    assert_eq!(
        *cursor, 1,
        "the restored page must carry its original cursor (advance rolled back)"
    );
    assert_eq!(
        *expires_at,
        window.created_at + P1_2_PAGE_TTL,
        "the restored page must carry its original expiry, untouched"
    );

    // Final consequence of the preserved page: replaying the old id
    // answers 200 with the next hit instead of 404.
    let replay = crate::search::scroll_handler(State(window.state), window.body)
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = read_json(replay).await;
    assert_eq!(replay["hits"]["hits"][0]["_id"], "sku-2");
}

/// Control for the regression test above: same window, opposite release
/// order — the withheld cancel lands BEFORE the gated worker runs, so
/// cancellation wins, `finish()` never completes, `advance()` never
/// consumes the old id, and the page drop restores it. The registry
/// observation below (old id still published at cursor 1, inside the
/// TTL) and the 200 replay are exactly the preserved outcome the
/// regression test asserts on its own release order; together they pin
/// that preservation comes from the cancel arbitration, not from the
/// worker merely being slow.
#[tokio::test]
async fn p1_2_control_cancel_wins_before_finish_preserves_old_id() {
    let window = open_p12_window().await;

    // Let the cancel win: release the suspended Drop while the worker
    // is still gated at its first checkpoint.
    window.pause_release_tx.send(()).unwrap();
    window.drop_thread.join().unwrap();
    assert_eq!(
        window.context.checkpoint(),
        Err(surch_types::execution::CancelCause::ClientDisconnected),
        "the cancel must have won before finish()"
    );
    assert!(
        !window.context.is_completed_for_test(),
        "a cancelled context must not read COMPLETED"
    );
    assert_eq!(
        window.state.search_executor().job_count(),
        1,
        "worker must still be gated when the cancel lands"
    );

    window.gate_tx.send(()).unwrap();
    wait_for_queue(window.state.search_executor(), 0, 0).await;
    assert_eq!(window.state.search_executor().job_count(), 0);

    // No rotation: inside the TTL, the restored page still publishes
    // the OLD id at its ORIGINAL cursor — the exact negation of the
    // characterization's registry assertions.
    let elapsed = window.created_at.elapsed();
    assert!(
        elapsed < P1_2_PAGE_TTL,
        "registry observation at {elapsed:?} must precede page expiry \
         ({P1_2_PAGE_TTL:?})"
    );
    let published = window.state.scroll_table.published_for_test();
    assert_eq!(
        published.len(),
        1,
        "the restored page must still be published, published: {published:?}"
    );
    let (id, cursor, expires_at) = &published[0];
    assert_eq!(
        id, &window.old_id,
        "without rotation the old id itself must survive"
    );
    assert_eq!(
        *cursor, 1,
        "the restored page must carry its original cursor (advance never ran)"
    );
    assert_eq!(
        *expires_at,
        window.created_at + P1_2_PAGE_TTL,
        "the restored page must carry its original expiry, untouched"
    );

    // Replay therefore still works — 200 with the next hit — which is
    // what the characterization must stop answering once fixed.
    let replay = crate::search::scroll_handler(State(window.state), window.body)
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = read_json(replay).await;
    assert_eq!(replay["hits"]["hits"][0]["_id"], "sku-2");
}

/// Residual P1-2 window (re-review of `f10bb61`): `finish()` wins its
/// CAS inside `publish_arbitrated`, the handler is then abandoned
/// before any `poll()` reads the response, the abandoning
/// `cancel()` loses on `COMPLETED`, the page is nevertheless marked
/// committed and the successor id exists only in a response that can
/// no longer be delivered — replaying the old id answers 404.
/// F1 suspends the worker right after the winning CAS (before the old
/// id is removed) and abandons during the suspension; F2 drops the
/// future only after the worker drained, with no poll reader. Both
/// must restore the old id (200 `sku-2` on replay) and count nothing
/// served for the lost page.
///
/// The stored request carries a `terms` agg. Served-counter
/// coverage differs by page size: the streaming gate admits only
/// `size: 0` shapes, so the `size: 1` F1/F2 fixtures never set the
/// served mark (their `take == 0` assertions only prove no record ran
/// on this thread) — the restoration assertions carry their signal.
/// The `size: 0` fixture below does set the mark on the worker; on
/// the fixed code its record is deferred to settlement, so abandon
/// counts 0 on this (polling) thread and the delivered replay
/// counts 1. The worker thread's own counter is never observable
/// from these tests.
struct P12FinishWindow {
    state: crate::state::AppState,
    context: surch_types::execution::ExecutionContext,
    gate_tx: mpsc::Sender<()>,
    publish_entered: mpsc::Receiver<()>,
    publish_release_tx: mpsc::Sender<()>,
    /// Signalled by the queue wrapper AFTER the wrapped job `run`
    /// returns — i.e. after its `send` was attempted inside `run`
    /// (finish-before-send ordering inside `run` cannot satisfy this
    /// signal early). F2-style fixtures drop the future only once
    /// this fires, so the drop provably happens after the send with
    /// no poll reader, without relying on an empty queue alone.
    worker_done: mpsc::Receiver<()>,
    old_id: String,
    body: String,
    created_at: Instant,
    abandoned: std::pin::Pin<Box<dyn Future<Output = Response> + Send>>,
}

async fn open_p12_finish_window(size: usize, cursor: usize, scroll_ttl: &str) -> P12FinishWindow {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    let properties = json!({"name": {"type": "keyword"}});
    let mapping =
        surch_index::mapping::IndexMapping::from_properties_value(&properties).expect("mapping");
    state.create_index("products", Some(mapping), json!({}), Default::default());
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.index_document("products", "sku-2", json!({"name": "chair"}));
    state.refresh_index("products").unwrap();
    let created_at = Instant::now();
    let old_id = state.scroll_table.insert(crate::scroll::ScrollContext {
        indices: vec!["products".into()],
        snapshot: state.scroll_snapshot(&["products".into()]).unwrap(),
        request: parse_search_request(&format!(
            r#"{{"size":{size},"aggs":{{"names":{{"terms":{{"field":"name","size":10}}}}}}}}"#
        ))
        .unwrap(),
        cursor,
        size,
        expires_at: created_at + P1_2_PAGE_TTL,
    });
    let body = json!({"scroll_id": old_id, "scroll": scroll_ttl}).to_string();
    let executor = state.search_executor();
    let (release_worker, active) = hold_worker(executor);
    let abandoned: std::pin::Pin<Box<dyn Future<Output = Response> + Send>> = Box::pin(
        crate::search::scroll_handler(State(state.clone()), body.clone()),
    );
    let mut abandoned = abandoned;
    assert!(abandoned
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    assert_eq!(executor.shared.queue.lock().unwrap().waiting_units.len(), 1);

    // Gate the worker at its first checkpoint (after page checkout) and
    // arm the post-CAS publish pause on the worker thread.
    let (running_tx, running) = oneshot::channel();
    let (gate_tx, gate_rx) = mpsc::channel();
    let (publish_entered_tx, publish_entered) = mpsc::channel();
    let (publish_release_tx, publish_release) = mpsc::channel();
    let (worker_done_tx, worker_done) = mpsc::channel();
    {
        let mut queue = executor.shared.queue.lock().unwrap();
        let job = queue.waiting_units.front_mut().unwrap();
        let run = std::mem::replace(&mut job.run, Box::new(|_, _, _| unreachable!()));
        job.run = Box::new(move |shared, submitted, batch| {
            let mut started = Some(running_tx);
            let mut gate = Some(gate_rx);
            let mut entered = Some(publish_entered_tx);
            let mut release = Some(publish_release);
            let mut done = Some(worker_done_tx);
            surch_types::execution::test_checkpoints::observe(
                move |_, context| {
                    if let Some(tx) = started.take() {
                        arm_publish_pause(PublishPause {
                            entered: entered.take().unwrap(),
                            release: release.take().unwrap(),
                        });
                        tx.send(context.clone()).unwrap();
                        gate.take().unwrap().recv_timeout(WAIT).unwrap();
                    }
                },
                || run(shared, submitted, batch),
            );
            if let Some(tx) = done.take() {
                let _ = tx.send(());
            }
        });
    }
    release_worker.send(()).unwrap();
    assert_eq!(active.await.status(), StatusCode::OK);
    let context = tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    P12FinishWindow {
        state,
        context,
        gate_tx,
        publish_entered,
        publish_release_tx,
        worker_done,
        old_id,
        body,
        created_at,
        abandoned,
    }
}

fn assert_p12_finish_restored(window: &P12FinishWindow) {
    let elapsed = window.created_at.elapsed();
    assert!(
        elapsed < P1_2_PAGE_TTL,
        "registry observation at {elapsed:?} must precede page expiry ({P1_2_PAGE_TTL:?})"
    );
    let published = window.state.scroll_table.published_for_test();
    assert_eq!(
        published.len(),
        1,
        "exactly the restored page may be published, published: {published:?}"
    );
    let (id, cursor, expires_at) = &published[0];
    assert_eq!(id, &window.old_id, "the old scroll id itself must survive");
    assert_eq!(
        *cursor, 1,
        "the restored page must carry its original cursor"
    );
    assert_eq!(
        *expires_at,
        window.created_at + P1_2_PAGE_TTL,
        "the restored page must carry its original expiry, untouched"
    );
}

/// F1: the worker is suspended after the winning `finish()` CAS,
/// before the old id is removed; the handler future is dropped
/// during the suspension; only then does the worker resume.
/// The abandoning `Drop` is entered through its cfg(test) pause
/// (after `mark_abandoned`/`cancel`, before the receiver close):
/// the `entered` signal — not a sleep — proves the Drop is inside
/// the abandon sequence and suspended there while the worker is
/// released, so the publication+registration must win the deferred
/// lock ahead of the rollback settlement that follows the close.
#[tokio::test]
async fn p1_2_f1_finish_wins_suspended_abandon_restores_old_id() {
    let mut window = open_p12_finish_window(1, 1, "1m").await;
    crate::search::take_streaming_terms_served_for_test();

    window.gate_tx.send(()).unwrap();
    // Reached only via the winning CAS in publish_arbitrated.
    window
        .publish_entered
        .recv_timeout(WAIT)
        .expect("worker must suspend after finish() wins");
    assert!(
        window.context.is_completed_for_test(),
        "finish() must have won before the suspension"
    );

    // Abandon on a helper thread while the worker is suspended. Arm
    // the Drop pause so entry into the abandon sequence is signalled
    // synchronously: `entered` fires after abandonment+cancel are
    // recorded and before the receiver closes, with the thread then
    // suspended — the worker is released only after that signal.
    let (drop_entered_tx, drop_entered) = mpsc::channel();
    let (drop_release_tx, drop_release) = mpsc::channel();
    let abandoned = std::mem::replace(&mut window.abandoned, Box::pin(std::future::pending()));
    let drop_thread = std::thread::spawn(move || {
        arm_drop_pause(DropPause {
            entered: drop_entered_tx,
            release: drop_release,
        });
        drop(abandoned);
    });
    drop_entered
        .recv_timeout(WAIT)
        .expect("abandoning Drop must enter its pause on the helper thread");

    window.publish_release_tx.send(()).unwrap();
    window
        .worker_done
        .recv_timeout(WAIT)
        .expect("worker must publish, register its rollback and finish its run");
    drop_release_tx.send(()).unwrap();
    drop_thread.join().unwrap();
    wait_for_queue(window.state.search_executor(), 0, 0).await;
    assert_eq!(
        crate::search::take_streaming_terms_served_for_test(),
        0,
        "a page lost to abandonment after finish() won is not served"
    );
    assert_p12_finish_restored(&window);

    let replay = crate::search::scroll_handler(State(window.state.clone()), window.body.clone())
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = read_json(replay).await;
    assert_eq!(replay["hits"]["hits"][0]["_id"], "sku-2");
}

/// F2: the worker runs to completion and its wrapped `run` returns
/// (the `worker_done` signal fires only after the send inside `run`
/// was attempted, so the response provably entered — or was refused
/// by — the oneshot buffer) but no `poll()` ever reads it; dropping
/// the future must still restore the old id.
#[tokio::test]
async fn p1_2_f2_finish_wins_no_poll_reader_restores_old_id() {
    let mut window = open_p12_finish_window(1, 1, "1m").await;
    crate::search::take_streaming_terms_served_for_test();

    window.gate_tx.send(()).unwrap();
    // Let the worker pass its post-CAS suspension immediately: F2 is
    // the no-reader variant, not the suspended-worker variant.
    window.publish_entered.recv_timeout(WAIT).unwrap();
    window.publish_release_tx.send(()).unwrap();
    window
        .worker_done
        .recv_timeout(WAIT)
        .expect("worker run must return, its send already attempted");
    assert_eq!(window.state.search_executor().job_count(), 0);
    assert!(
        window.context.is_completed_for_test(),
        "finish() must have won during the completed page"
    );

    // No poll reader: drop the never-polled future.
    drop(std::mem::replace(
        &mut window.abandoned,
        Box::pin(std::future::pending()),
    ));
    assert_eq!(
        crate::search::take_streaming_terms_served_for_test(),
        0,
        "an undelivered page is not served"
    );
    assert_p12_finish_restored(&window);

    let replay = crate::search::scroll_handler(State(window.state.clone()), window.body.clone())
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = read_json(replay).await;
    assert_eq!(replay["hits"]["hits"][0]["_id"], "sku-2");
}

/// Served deferral with a marked request: a `size: 0` scroll page
/// enters the streaming gate, so the worker marks pending-served and
/// the handler flush defers the record. Abandoning after drain (no
/// poll) must discard it — nothing served, old id restored — and the
/// delivered replay must commit it exactly once at poll.
#[tokio::test]
async fn p1_2_deferred_served_discarded_on_abandon_committed_at_poll() {
    let mut window = open_p12_finish_window(0, 0, "1m").await;
    crate::search::take_streaming_terms_served_for_test();

    window.gate_tx.send(()).unwrap();
    window.publish_entered.recv_timeout(WAIT).unwrap();
    window.publish_release_tx.send(()).unwrap();
    window
        .worker_done
        .recv_timeout(WAIT)
        .expect("worker run must return, its send already attempted");
    assert!(window.context.is_completed_for_test());

    drop(std::mem::replace(
        &mut window.abandoned,
        Box::pin(std::future::pending()),
    ));
    assert_eq!(
        crate::search::take_streaming_terms_served_for_test(),
        0,
        "the deferred served record must be discarded on abandonment"
    );
    let published = window.state.scroll_table.published_for_test();
    assert_eq!(published.len(), 1, "published: {published:?}");
    assert_eq!(published[0].0, window.old_id);
    assert_eq!(published[0].1, 0);

    let replay = crate::search::scroll_handler(State(window.state.clone()), window.body.clone())
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    assert_eq!(
        crate::search::take_streaming_terms_served_for_test(),
        1,
        "the delivered replay commits its deferred served record at poll"
    );
}

/// Fix3 P1 (scroll): the successor expires (1ms keepalive, purged by
/// `live()`) before the abandoning rollback runs. Expiry of the
/// successor must not lose the still-valid original: replaying the
/// old id answers 200.
#[tokio::test]
async fn p1_2_scroll_successor_expiry_restores_old_id() {
    let mut window = open_p12_finish_window(1, 1, "1ms").await;
    crate::search::take_streaming_terms_served_for_test();

    window.gate_tx.send(()).unwrap();
    window.publish_entered.recv_timeout(WAIT).unwrap();
    window.publish_release_tx.send(()).unwrap();
    window.worker_done.recv_timeout(WAIT).unwrap();

    // Let the 1ms successor expire and be purged by a live() pass.
    let deadline = Instant::now() + WAIT;
    while !window.state.scroll_table.published_for_test().is_empty() {
        assert!(Instant::now() < deadline, "successor never expired/purged");
        tokio::time::sleep(Duration::from_millis(1)).await;
    }

    drop(std::mem::replace(
        &mut window.abandoned,
        Box::pin(std::future::pending()),
    ));
    assert_eq!(crate::search::take_streaming_terms_served_for_test(), 0);
    assert_p12_finish_restored(&window);

    let replay = crate::search::scroll_handler(State(window.state.clone()), window.body.clone())
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = read_json(replay).await;
    assert_eq!(replay["hits"]["hits"][0]["_id"], "sku-2");
}

/// Fix3 P1 (scroll): an explicit clear — of the old id after the
/// optimistic publication, of the successor, or `_all` — must win
/// over the rollback: no resurrection, replay 404.
#[tokio::test]
async fn p1_2_scroll_explicit_clear_prevents_restore() {
    for target in ["old", "successor", "_all"] {
        let mut window = open_p12_finish_window(1, 1, "1m").await;
        window.gate_tx.send(()).unwrap();
        window.publish_entered.recv_timeout(WAIT).unwrap();
        window.publish_release_tx.send(()).unwrap();
        window.worker_done.recv_timeout(WAIT).unwrap();

        let published = window.state.scroll_table.published_for_test();
        assert_eq!(published.len(), 1, "published: {published:?}");
        let successor = published[0].0.clone();
        assert_ne!(successor, window.old_id);
        match target {
            "old" => {
                window.state.scroll_table.clear(&[&window.old_id]);
            }
            "successor" => {
                window.state.scroll_table.clear(&[&successor]);
            }
            _ => {
                window.state.scroll_table.clear(&["_all"]);
            }
        }

        drop(std::mem::replace(
            &mut window.abandoned,
            Box::pin(std::future::pending()),
        ));
        assert!(
            window.state.scroll_table.published_for_test().is_empty(),
            "clear of {target} must not be undone by the rollback"
        );
        let replay =
            crate::search::scroll_handler(State(window.state.clone()), window.body.clone())
                .await
                .into_response();
        assert_eq!(
            replay.status(),
            StatusCode::NOT_FOUND,
            "clear target {target}"
        );
    }
}

/// Fix3 P1 (cache), fix4 P2 (proof): the worker is suspended inside
/// `search_cache_put` AFTER its abandonment check passed, still
/// holding the deferred lock, before inserting/registering. The
/// handler is abandoned during the suspension (its Drop signals
/// entry into the abandon sequence, then suspends before the
/// receiver close). The Drop is then released INTO its settlement
/// attempt while the worker is still suspended past the check: the
/// attempt signal is what releases the worker to insert and
/// register. With the deferred lock held across check+insert+
/// register, the settlement blocks on it and afterwards runs the
/// registered rollback — no entry survives. Suspending past the
/// check with the settlement attempting during the window is what
/// proves the lock: drop the lock and the settlement takes the
/// still-empty deferred vecs, the released worker publishes an
/// entry nobody rolls back, and the cache-miss assertion below
/// fails.
///
/// Fix5 P2 (deterministic proof): the worker is released only once
/// the REAL order is observed — either the deferred lock reports
/// contention (the suspended worker holds it and the settlement is
/// parked on it, so the released registration is necessarily
/// drained and rolled back), or the settlement's drained signal
/// fires first (the no-lock order: vecs already taken empty before
/// the worker is released, so its entry necessarily survives and
/// the assertion fails, every run). No release-vs-drain race
/// remains for the mutation to slip through.
#[tokio::test]
async fn p1_2_cache_put_suspended_after_abandoned_check_abandon_removes_entry() {
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.refresh_index("products").unwrap();
    let executor = state.search_executor();
    let (release_worker, active) = hold_worker(executor);
    let mut future: std::pin::Pin<Box<dyn Future<Output = Response> + Send>> = Box::pin(post(
        &crate::app_router_with_state(shared),
        "/products/_search",
        "{}".to_owned(),
    ));
    assert!(future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
        .is_pending());
    assert_eq!(executor.shared.queue.lock().unwrap().waiting_units.len(), 1);

    let (running_tx, running) = oneshot::channel();
    let (publish_entered_tx, publish_entered) = mpsc::channel();
    let (publish_release_tx, publish_release) = mpsc::channel();
    {
        let mut queue = executor.shared.queue.lock().unwrap();
        let job = queue.waiting_units.front_mut().unwrap();
        let run = std::mem::replace(&mut job.run, Box::new(|_, _, _| unreachable!()));
        job.run = Box::new(move |shared, submitted, batch| {
            let mut started = Some(running_tx);
            let mut entered = Some(publish_entered_tx);
            let mut release = Some(publish_release);
            surch_types::execution::test_checkpoints::observe(
                move |_, context| {
                    if let Some(tx) = started.take() {
                        arm_cache_pause(PublishPause {
                            entered: entered.take().unwrap(),
                            release: release.take().unwrap(),
                        });
                        tx.send(context.clone()).unwrap();
                    }
                },
                || run(shared, submitted, batch),
            );
        });
    }
    release_worker.send(()).unwrap();
    assert_eq!(active.await.status(), StatusCode::OK);
    let context = tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    publish_entered
        .recv_timeout(WAIT)
        .expect("worker must suspend inside search_cache_put after its abandonment check");
    assert!(
        !context.is_abandoned(),
        "the worker passed its abandonment check before the suspension"
    );

    // Abandon during the suspension, synchronised on the Drop pause:
    // `drop_entered` fires after abandonment+cancel are recorded and
    // before the receiver closes, with the thread then suspended.
    // The helper also arms the settle-attempt and drained signals:
    // after the Drop pause releases it, it closes the receiver and
    // attempts the deferred settlement while the worker is STILL
    // suspended past its abandonment check. The worker is released
    // only on observed contention or observed drain (below).
    let (drop_entered_tx, drop_entered) = mpsc::channel();
    let (drop_release_tx, drop_release) = mpsc::channel();
    let (settle_tx, settle) = mpsc::channel();
    let (drained_tx, drained) = mpsc::channel();
    let abandoned = std::mem::replace(&mut future, Box::pin(std::future::pending()));
    let drop_thread = std::thread::spawn(move || {
        arm_drop_pause(DropPause {
            entered: drop_entered_tx,
            release: drop_release,
        });
        surch_types::execution::test_checkpoints::arm_settle_signal(settle_tx);
        surch_types::execution::test_checkpoints::arm_drained_signal(drained_tx);
        drop(abandoned);
    });
    drop_entered
        .recv_timeout(WAIT)
        .expect("abandoning Drop must enter its pause on the helper thread");

    // Let the Drop run into its settlement attempt while the worker
    // is suspended holding the deferred lock (real code): the
    // attempt blocks on that lock. Without the lock it would take
    // the still-empty deferred vecs right here.
    drop_release_tx.send(()).unwrap();
    settle
        .recv_timeout(WAIT)
        .expect("settlement must attempt take_deferred during the worker suspension");

    // Fix5 P2: release the worker only on the OBSERVED order. While
    // the worker is suspended it either holds the deferred lock
    // (contention probe: the settlement is parked on that lock and
    // cannot drain until the released worker registers and unlocks)
    // or it does not (the settlement drains the still-empty vecs,
    // the drained signal fires, and the worker is released only
    // afterwards — necessarily too late). Polling the probe between
    // short drained waits decides which order holds; there is no
    // window left for the no-lock variant to pass.
    let deadline = Instant::now() + WAIT;
    loop {
        if context.deferred_lock_contended_for_test() {
            break;
        }
        match drained.recv_timeout(Duration::from_millis(2)) {
            Ok(()) => break,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                assert!(
                    Instant::now() < deadline,
                    "settlement neither contended nor drained during the worker suspension"
                );
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("drained signal channel closed during the worker suspension")
            }
        }
    }

    // Release the worker past the check: it inserts, registers its
    // rollback and releases the deferred lock; the blocked
    // settlement then takes the vecs and runs that rollback. (In the
    // no-lock order observed above the settlement is already over
    // and the entry survives — the assertion below must fail.)
    publish_release_tx.send(()).unwrap();
    drop_thread.join().unwrap();
    wait_for_queue(executor, 0, 0).await;
    assert_eq!(executor.job_count(), 0);
    assert!(
        state
            .search_cache_get("products", crate::search::hash_search_body("{}"))
            .is_none(),
        "an abandoned cache publication must not survive its rollback"
    );
}

/// Fix3 P1 (cache identity): two armed requests publish byte-identical
/// entries under the same key (took is zeroed for the cache). The
/// first request's rollback must not erase the second request's
/// already-delivered entry: identity is per-insertion, not content.
#[test]
fn search_cache_rollback_uses_insertion_identity_not_bytes() {
    let state = crate::state::AppState::default();
    let generation = state.search_cache_generation("products");
    let first = ExecutionContext::cancellable();
    first.arm_deferred_delivery();
    let second = ExecutionContext::cancellable();
    second.arm_deferred_delivery();
    state.search_cache_put("products", &generation, 7, b"same".to_vec(), false, &first);
    state.search_cache_put("products", &generation, 7, b"same".to_vec(), false, &second);
    second.commit_delivered();
    first.rollback_undelivered();
    assert_eq!(
        state.search_cache_get("products", 7),
        Some((b"same".to_vec(), false)),
        "the second (delivered) publication survives the first rollback"
    );
}

/// Fix3 P1 (cache replacement): rolling back a publication that
/// replaced an existing entry restores the replaced entry — the
/// cache returns to its pre-publication state, nothing is erased
/// that this request did not itself insert.
#[test]
fn search_cache_put_replacement_rollback_restores_replaced_entry() {
    let state = crate::state::AppState::default();
    let generation = state.search_cache_generation("products");
    let delivered = ExecutionContext::cancellable();
    state.search_cache_put(
        "products",
        &generation,
        7,
        b"old".to_vec(),
        false,
        &delivered,
    );
    let abandoned = ExecutionContext::cancellable();
    abandoned.arm_deferred_delivery();
    state.search_cache_put(
        "products",
        &generation,
        7,
        b"new".to_vec(),
        false,
        &abandoned,
    );
    abandoned.rollback_undelivered();
    assert_eq!(
        state.search_cache_get("products", 7),
        Some((b"old".to_vec(), false)),
        "rollback of the replacement restores the replaced entry"
    );
}

/// Fix4 P1 (cache chain): A inserts, B replaces A, then A is
/// abandoned (its rollback is a no-op against B), then B is
/// abandoned too. B's rollback must not resurrect A through
/// `previous`: A's own request was abandoned and no rollback of A
/// remains to remove it, so the key must miss.
#[test]
fn search_cache_successive_abandons_do_not_resurrect_first_entry() {
    let state = crate::state::AppState::default();
    let generation = state.search_cache_generation("products");
    let a_ctx = ExecutionContext::cancellable();
    a_ctx.arm_deferred_delivery();
    let b_ctx = ExecutionContext::cancellable();
    b_ctx.arm_deferred_delivery();
    state.search_cache_put("products", &generation, 7, b"a".to_vec(), false, &a_ctx);
    state.search_cache_put("products", &generation, 7, b"b".to_vec(), false, &b_ctx);

    a_ctx.rollback_undelivered();
    assert_eq!(
        state.search_cache_get("products", 7),
        Some((b"b".to_vec(), false)),
        "A's abandonment against B's entry is a no-op"
    );

    b_ctx.rollback_undelivered();
    assert_eq!(
        state.search_cache_get("products", 7),
        None,
        "B's rollback must not resurrect the abandoned A via previous"
    );
}

/// Fix4 P1 (cache chain, nominal): B is delivered and A abandoned.
/// A's rollback is a no-op and B's delivered entry must stay.
#[test]
fn search_cache_delivered_replacement_survives_first_abandon() {
    let state = crate::state::AppState::default();
    let generation = state.search_cache_generation("products");
    let a_ctx = ExecutionContext::cancellable();
    a_ctx.arm_deferred_delivery();
    let b_ctx = ExecutionContext::cancellable();
    b_ctx.arm_deferred_delivery();
    state.search_cache_put("products", &generation, 7, b"a".to_vec(), false, &a_ctx);
    state.search_cache_put("products", &generation, 7, b"b".to_vec(), false, &b_ctx);

    b_ctx.commit_delivered();
    a_ctx.rollback_undelivered();
    assert_eq!(
        state.search_cache_get("products", 7),
        Some((b"b".to_vec(), false)),
        "the delivered replacement survives the first request's abandonment"
    );
}

/// Fix4 P2 (cache capacity): an abandoned insertion that evicted
/// another key at capacity is removed by its rollback; the evicted
/// entry is NOT restored (accepted eviction semantics, see
/// `search_cache_put`): the insertion's eviction stands like that of
/// a delivered insertion.
#[test]
fn search_cache_abandoned_insert_evicts_without_restoring_evicted() {
    let state = crate::state::AppState::default();
    let generation = state.search_cache_generation("products");
    let delivered = ExecutionContext::cancellable();
    // SEARCH_CACHE_CAPACITY (state.rs) is 256: keys 0..=255 fill it.
    for key in 0..256 {
        state.search_cache_put(
            "products",
            &generation,
            key,
            format!("v{key}").into_bytes(),
            false,
            &delivered,
        );
    }
    let abandoned = ExecutionContext::cancellable();
    abandoned.arm_deferred_delivery();
    state.search_cache_put(
        "products",
        &generation,
        999,
        b"new".to_vec(),
        false,
        &abandoned,
    );
    assert_eq!(
        state.search_cache_get("products", 0),
        None,
        "the new-key insertion evicts the oldest entry at capacity"
    );

    abandoned.rollback_undelivered();
    assert_eq!(
        state.search_cache_get("products", 999),
        None,
        "the abandoned entry itself is always removed"
    );
    assert_eq!(
        state.search_cache_get("products", 0),
        None,
        "accepted semantics: the evicted entry is not restored"
    );
    assert_eq!(
        state.search_cache_get("products", 1),
        Some((b"v1".to_vec(), false)),
        "entries the insertion did not evict are untouched"
    );
}

/// Fix3 P1 (commit on error): a worker panic after the scroll
/// publication, converted by the executor into `Err` on the channel,
/// must roll back at poll, not commit — the old id stays replayable.
/// The work closure publishes through the real arbitrated advance
/// and then panics, the most bounded post-publication error lever.
#[tokio::test]
async fn p1_2_panic_after_scroll_publication_rolls_back() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.index_document("products", "sku-2", json!({"name": "chair"}));
    state.refresh_index("products").unwrap();
    let created_at = Instant::now();
    let old_id = state.scroll_table.insert(crate::scroll::ScrollContext {
        indices: vec!["products".into()],
        snapshot: state.scroll_snapshot(&["products".into()]).unwrap(),
        request: parse_search_request(r#"{"size":1}"#).unwrap(),
        cursor: 1,
        size: 1,
        expires_at: created_at + P1_2_PAGE_TTL,
    });
    let body = json!({"scroll_id": old_id.clone(), "scroll": "1m"}).to_string();
    let page_state = state.clone();
    let page_id = old_id.clone();
    let pending = state
        .search_executor()
        .submit(
            Endpoint::Scroll,
            0,
            Box::new(move |context| {
                let slot = page_state.scroll_table.page(&page_id).unwrap();
                slot.advance_arbitrated(1, Duration::from_secs(60), context)
                    .unwrap()
                    .unwrap();
                panic!("post-publication panic fixture")
            }),
        )
        .unwrap();
    let error = pending.await.unwrap_err();
    assert_eq!(error.status, StatusCode::INTERNAL_SERVER_ERROR);

    let published = state.scroll_table.published_for_test();
    assert_eq!(published.len(), 1, "published: {published:?}");
    assert_eq!(
        published[0].0, old_id,
        "the panic must roll the rotation back"
    );
    assert_eq!(published[0].1, 1);
    assert_eq!(published[0].2, created_at + P1_2_PAGE_TTL);

    let replay = crate::search::scroll_handler(State(state), body)
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = read_json(replay).await;
    assert_eq!(replay["hits"]["hits"][0]["_id"], "sku-2");
}

/// Fix3 P1 (commit on error): a 200-classified-bytes response whose
/// status `response_work` classes as failure (HTTP 500) must roll
/// back its scroll publication at poll, never commit it.
#[tokio::test]
async fn poll_500_response_rolls_back_scroll_publication() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku-1", json!({"name": "desk"}));
    state.index_document("products", "sku-2", json!({"name": "chair"}));
    state.refresh_index("products").unwrap();
    let created_at = Instant::now();
    let old_id = state.scroll_table.insert(crate::scroll::ScrollContext {
        indices: vec!["products".into()],
        snapshot: state.scroll_snapshot(&["products".into()]).unwrap(),
        request: parse_search_request(r#"{"size":1}"#).unwrap(),
        cursor: 1,
        size: 1,
        expires_at: created_at + P1_2_PAGE_TTL,
    });
    let body = json!({"scroll_id": old_id.clone(), "scroll": "1m"}).to_string();
    let page_state = state.clone();
    let page_id = old_id.clone();
    let pending = state
        .search_executor()
        .submit(
            Endpoint::Scroll,
            0,
            Box::new(move |context| {
                let slot = page_state.scroll_table.page(&page_id).unwrap();
                slot.advance_arbitrated(1, Duration::from_secs(60), context)
                    .unwrap()
                    .unwrap();
                StatusCode::INTERNAL_SERVER_ERROR.into_response()
            }),
        )
        .unwrap();
    let response = pending.await.unwrap();
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);

    let published = state.scroll_table.published_for_test();
    assert_eq!(published.len(), 1, "published: {published:?}");
    assert_eq!(
        published[0].0, old_id,
        "the 500 must roll the rotation back"
    );
    assert_eq!(published[0].1, 1);

    let replay = crate::search::scroll_handler(State(state), body)
        .await
        .into_response();
    assert_eq!(replay.status(), StatusCode::OK);
    let replay: Value = read_json(replay).await;
    assert_eq!(replay["hits"]["hits"][0]["_id"], "sku-2");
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

#[tokio::test]
async fn cancellation_http_disconnect_releases_running_worker() {
    disconnect_running_request(AppRouterState::default(), "/products/_search", "").await;
}

#[tokio::test]
async fn cancellation_http_disconnect_stops_count_scan() {
    disconnect_running_request(
        AppRouterState::default(),
        "/products/_count",
        r#"{"query":{"exists":{"field":"name"}}}"#,
    )
    .await;
}

#[test]
fn cancellation_count_cannot_publish_an_interrupted_scan() {
    let state = AppState::default().for_bounded_search();
    state.index_document("products", "sku", json!({"name":"desk"}));
    let context = ExecutionContext::cancellable();
    let response = surch_types::execution::test_checkpoints::observe(
        |_, token| {
            token.cancel(CancelCause::ClientDisconnected);
        },
        || {
            context.enter(|| {
                crate::count::handle_count(
                    &state,
                    "products",
                    r#"{"query":{"exists":{"field":"name"}}}"#,
                )
            })
        },
    );
    assert!(context.is_cancelled());
    assert_eq!(response.status(), StatusCode::REQUEST_TIMEOUT);
}

#[tokio::test]
async fn cancellation_http_disconnect_leaves_scroll_retryable() {
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    state.index_document("products", "sku2", json!({"name":"chair"}));
    state.index_document("products", "sku", json!({"name":"desk"}));
    state.refresh_index("products").unwrap();
    let id = state.scroll_table.insert(crate::scroll::ScrollContext {
        indices: vec!["products".into()],
        snapshot: state.scroll_snapshot(&["products".into()]).unwrap(),
        request: parse_search_request(r#"{"size":1}"#).unwrap(),
        cursor: 1,
        size: 1,
        expires_at: Instant::now() + WAIT,
    });
    let body = json!({"scroll_id":id,"scroll":"1m"}).to_string();
    disconnect_running_request(shared, "/_search/scroll", &body).await;
    let ctx = state
        .scroll_table
        .take(&id)
        .expect("retry with the same id");
    assert_eq!(ctx.cursor, 1);
}

async fn start_http_request(
    shared: AppRouterState,
    path: &str,
    body: &str,
) -> (tokio::io::DuplexStream, tokio::task::JoinHandle<()>) {
    use hyper_util::{
        rt::{TokioExecutor, TokioIo},
        server::conn::auto::Builder,
        service::TowerToHyperService,
    };
    use tokio::io::AsyncWriteExt;

    // A real HTTP/1 connection to the production router without a socket.
    let (mut client, server) = tokio::io::duplex(1024);
    let task = tokio::spawn(async move {
        let service = TowerToHyperService::new(crate::app_router_with_state(shared));
        // Hyper closes the request on EOF. A disconnect can also
        // surface as an incomplete HTTP message on the server side.
        let _ = Builder::new(TokioExecutor::new())
            .serve_connection_with_upgrades(TokioIo::new(server), service)
            .await;
    });
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: localhost\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    (client, task)
}

#[tokio::test]
async fn http_disconnect_after_serialization_prevents_cache_publication() {
    let mut shared = AppRouterState::default();
    let state = shared.app.clone();
    state.index_document("products", "sku", json!({"name":"desk"}));
    let (release, resume) = mpsc::channel();
    let resume = Mutex::new(resume);
    let serialized = Arc::new(Notify::new());
    let ready = serialized.clone();
    shared.app.before_cache_put = Some(Arc::new(move || {
        ready.notify_one();
        resume.lock().unwrap().recv_timeout(WAIT).unwrap();
    }));
    let (client, server) = start_http_request(shared, "/products/_search", "{}").await;
    tokio::time::timeout(WAIT, serialized.notified())
        .await
        .unwrap();
    drop(client);
    // Wait for Hyper to drop the handler and its PendingJob before
    // allowing the worker to publish its already serialized response.
    tokio::time::timeout(WAIT, server).await.unwrap().unwrap();
    release.send(()).unwrap();
    wait_for_queue(state.search_executor(), 0, 0).await;
    assert_eq!(state.search_executor().job_count(), 0);
    assert!(state
        .search_cache_get("products", crate::search::hash_search_body("{}"))
        .is_none());
}

async fn disconnect_running_request(shared: AppRouterState, path: &str, body: &str) {
    use surch_types::execution::test_checkpoints;

    let state = shared.app.clone();
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    state.index_document("products", "sku", json!({"name":"desk"}));
    let executor = state.search_executor();
    let (release, active) = hold_worker(executor);
    let (client, task) = start_http_request(shared, path, body).await;
    wait_for_queue(executor, 1, 1).await;
    // Pause at the first real engine checkpoint. The client closes only
    // once the search is running, so queue removal cannot satisfy the test.
    let (started, running) = oneshot::channel();
    {
        let mut queue = executor.shared.queue.lock().unwrap();
        let job = queue.waiting_units.front_mut().unwrap();
        let run = std::mem::replace(&mut job.run, Box::new(|_, _, _| unreachable!()));
        job.run = Box::new(move |shared, submitted, batch| {
            let mut started = Some(started);
            test_checkpoints::observe(
                move |_, context| {
                    if let Some(tx) = started.take() {
                        tx.send(context.clone()).unwrap();
                        let started = Instant::now();
                        while context.checkpoint().is_ok() {
                            assert!(
                                started.elapsed() < WAIT,
                                "worker did not observe disconnect"
                            );
                            thread::sleep(Duration::from_millis(1));
                        }
                    }
                },
                || run(shared, submitted, batch),
            );
        });
    }
    release.send(()).unwrap();
    active.await;
    let context = tokio::time::timeout(WAIT, running).await.unwrap().unwrap();
    drop(client);
    tokio::time::timeout(
        Duration::from_secs(1),
        wait_for_queue(state.search_executor(), 0, 0),
    )
    .await
    .expect("disconnected search still running");
    assert_eq!(executor.job_count(), 0);
    task.abort();
    assert_eq!(
        context.checkpoint(),
        Err(surch_types::execution::CancelCause::ClientDisconnected)
    );
}

#[tokio::test]
async fn cancellation_parent_drop_stops_all_running_children() {
    let state = AppRouterState::default().app;
    state.set_search_executor_for_test(executor(2, 3, DEFAULT_QUEUE_BYTES));
    let (_, reservation) = execute_msearch_envelope(&state, 40, |_| Ok(()))
        .await
        .unwrap();
    let (started, mut running) = tokio::sync::mpsc::unbounded_channel();
    let mut batch = Box::pin(run_items(vec![(); 3], 2, reservation, |(), admission| {
        let started = started.clone();
        execute_msearch_item(&state, admission, move |context| {
            started.send(context.clone()).unwrap();
            while context.checkpoint().is_ok() {
                thread::sleep(Duration::from_millis(1));
            }
            Ok(Value::Null)
        })
    }));
    assert_pending(batch.as_mut());
    let first = tokio::time::timeout(WAIT, running.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(WAIT, running.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(state.search_executor().job_count(), 2);
    drop(batch);
    tokio::time::timeout(
        Duration::from_secs(1),
        wait_for_queue(state.search_executor(), 0, 0),
    )
    .await
    .expect("orphaned msearch children");
    assert_eq!(state.search_executor().job_count(), 0);
    assert_eq!(
        state.search_executor().shared.queue.lock().unwrap().batches,
        0
    );
    assert!(first.is_cancelled() && second.is_cancelled());
    assert_eq!(
        state
            .search_executor()
            .shared
            .queue
            .lock()
            .unwrap()
            .reserved_bytes,
        0
    );
}

#[test]
fn cancellation_server_deadline_never_returns_a_partial_success() {
    let state = AppState::default();
    state.index_document("products", "sku", json!({"name":"desk"}));
    let expired = ExecutionContext::new(Instant::now(), None);
    let result = run_search_with_context(
        &state,
        &["products".into()],
        &parse_search_request("{}").unwrap(),
        Some(&expired),
    );
    assert_eq!(result.unwrap_err().status, 504);
}

#[tokio::test]
async fn cancellation_search_timeout_body_url_cache_and_items() {
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    shared
        .app
        .index_document("products", "sku", json!({"name":"desk"}));
    let router = crate::app_router_with_state(shared);
    for (url, body, timed_out) in [
        ("", "{}", false),
        ("?timeout=0ms", "{}", true),
        ("", r#"{"timeout":"0ms"}"#, true),
        ("?timeout=-1", r#"{"timeout":"0ms"}"#, false),
        ("", r#"{"timeout":"0ms"}"#, true),
        ("", "{}", false),
    ] {
        let response = router
            .clone()
            .oneshot(
                Request::post(format!("/products/_search{url}"))
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let result = read_json(response).await;
        assert_eq!(result["timed_out"], timed_out, "{url} {body}");
        assert_eq!(state.search_executor().job_count(), 0);
        assert_eq!(
            result["hits"]["hits"].as_array().unwrap().len(),
            usize::from(!timed_out)
        );
    }
    let response = router
        .oneshot(
            Request::post("/products/_msearch")
                .body(Body::from(
                    "{}\n{\"timeout\":\"0ms\"}\n{}\n{}\n{}\n{\"timeout\":\"oops\"}\n",
                ))
                .unwrap(),
        )
        .await
        .unwrap();
    let result = read_json(response).await;
    let items = &result["responses"];
    assert_eq!(items[0]["status"], 200);
    assert_eq!(items[0]["timed_out"], true);
    assert_eq!(items[1]["timed_out"], false);
    assert_eq!(items[1]["hits"]["total"]["value"], 1);
    assert_eq!(items[2]["status"], 400);
    assert_eq!(state.search_executor().job_count(), 0);
}

#[test]
fn cancellation_stops_each_stage_before_another_batch_can_complete() {
    use std::{cell::Cell, rc::Rc};
    use surch_types::execution::{test_checkpoints, CancelCause, Stage};

    let state = AppState::default().for_bounded_search();
    state.create_index("books", None, json!({}), Default::default());
    state.set_postings_disk_enabled("books", true);
    let indices = ["books".to_owned()];
    state.apply_document_writes(
        (0..4096)
            .map(|id| DocumentWriteOperation::Index {
                index: indices[0].clone(),
                id: id.to_string(),
                source: json!({"title":format!("common word{id:04}"), "year": id % 10}),
            })
            .collect(),
    );
    state.ensure_terms_ready("books");
    for (stage, body) in [
        (
            Stage::Expansion,
            json!({"query":{"fuzzy":{"title":{"value":"word0000","fuzziness":2}}}}),
        ),
        (
            Stage::Decode,
            json!({"query":{"term":{"title":"common"}},"size":0}),
        ),
        (
            Stage::Scoring,
            json!({"query":{"bool":{"must":[{"match":{"title":"common"}}]}}}),
        ),
        (
            Stage::Aggregation,
            json!({"size":1,"aggs":{"years":{"terms":{"field":"year"}}}}),
        ),
        (Stage::Hydration, json!({"size":4096})),
    ] {
        let request = parse_search_request(&body.to_string()).unwrap();
        for cause in [
            CancelCause::ClientDisconnected,
            CancelCause::ServerDeadline,
            CancelCause::QueryTimeout,
        ] {
            let context = ExecutionContext::new(Instant::now() + WAIT, None);
            let token = context.clone();
            let cancelled = Rc::new(Cell::new(None));
            let mark = Rc::clone(&cancelled);
            let mut polls = 0;
            let result = test_checkpoints::observe(
                move |current, _| {
                    if current == stage {
                        polls += 1;
                        if polls < 2 {
                            return;
                        }
                        assert!(
                            token.cancel(cause),
                            "continued past cancellation at {stage:?}"
                        );
                        mark.set(Some(Instant::now()));
                    }
                },
                || run_search_with_context(&state, &indices, &request, Some(&context)),
            );
            let latency = cancelled
                .get()
                .unwrap_or_else(|| panic!("no {stage:?} checkpoint"))
                .elapsed();
            eprintln!("{stage:?} {cause:?} stop latency {latency:?}");
            assert!(latency < Duration::from_secs(1));
            match cause {
                CancelCause::QueryTimeout => {
                    let partial = result.unwrap();
                    assert!(partial.timed_out);
                    assert_eq!(partial.hits.total.as_ref().unwrap().relation, "gte");
                    if stage == Stage::Hydration {
                        // Hydration polls every 64 documents.
                        assert_eq!(partial.hits.hits.len(), 128);
                    }
                }
                _ => assert!(result.is_err(), "internal cancellation returned success"),
            }
        }
        // The next search on this same worker must have fresh state.
        let next = ExecutionContext::new(Instant::now() + WAIT, None);
        let result = run_search_with_context(&state, &indices, &request, Some(&next)).unwrap();
        assert!(!result.timed_out);
        assert!(result.hits.total.unwrap().value > 0);
    }
}

#[tokio::test]
async fn cancellation_queue_wait_does_not_expire_a_live_request() {
    let executor = executor(1, 1, DEFAULT_QUEUE_BYTES);
    for endpoint in [Endpoint::Search, Endpoint::Scroll] {
        let (release, worker) = hold_worker(&executor);
        let pending = executor
            .submit(
                endpoint,
                0,
                Box::new(|context| {
                    context.checkpoint().unwrap();
                    StatusCode::OK.into_response()
                }),
            )
            .unwrap();
        executor
            .shared
            .queue
            .lock()
            .unwrap()
            .waiting_units
            .front_mut()
            .unwrap()
            .submitted_at -= WAIT;
        release.send(()).unwrap();
        worker.await;
        assert_eq!(pending.await.unwrap().status(), StatusCode::OK);
    }
    wait_for_queue(&executor, 0, 0).await;
}

#[test]
fn cancellation_finish_does_not_expire_a_computed_result() {
    let context = ExecutionContext::new(Instant::now(), None);
    assert_eq!(context.finish(), Ok(()));
}

#[tokio::test]
async fn abandoned_child_panicking_on_drop_releases_job_and_worker() {
    struct PanicOnDrop;
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            panic!("abandoned child cleanup");
        }
    }
    let state = AppState::default();
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    let (worker, reservation) = execute_msearch_envelope(&state, 4, |_| Ok(thread::current().id()))
        .await
        .unwrap();
    let guard = PanicOnDrop;
    let result = execute_msearch_item(
        &state,
        BatchItemAdmission {
            abandoned: Arc::new(AtomicBool::new(true)),
            reservation,
        },
        move |_| {
            drop(guard);
            Ok(())
        },
    )
    .await;
    assert_eq!(result.unwrap_err().status, 500);
    let executor = state.search_executor();
    assert_eq!(executor.job_count(), 0);
    let (next, _) = tokio::time::timeout(
        WAIT,
        execute_msearch_envelope(&state, 4, |_| Ok(thread::current().id())),
    )
    .await
    .unwrap()
    .unwrap();
    assert_eq!(next, worker);
}

#[test]
fn review_abandoned_job_skips_completion_and_wait_metrics() {
    let recorder = metrics_exporter_prometheus::PrometheusBuilder::new().build_recorder();
    let handle = recorder.handle();
    metrics::with_local_recorder(&recorder, || {
        let exec = executor(1, 2, DEFAULT_QUEUE_BYTES);
        let (job, pending) = prepare_job::<()>(
            ExecutionContext::cancellable(),
            Endpoint::Search,
            0,
            None,
            |_| panic!("abandoned"),
        );
        drop(pending);
        exec.shared.queue.lock().unwrap().active = 1;
        (job.run)(&exec.shared, job.submitted_at, job.batch);
        assert_eq!(exec.job_count(), 0);
    });
    let report = handle.render();
    assert!(
        !report.contains("surch_search_executor_completed_total"),
        "{report}"
    );
    assert!(
        !report.contains("surch_search_queue_wait_seconds_count 1"),
        "{report}"
    );
}

/// Documents a worker read for one scan of `total` documents whose client
/// leaves (`disconnect`) or whose request deadline expires at the third poll.
async fn documents_read_by_an_interrupted_scan(
    path: &str,
    body: &str,
    total: u64,
    interrupt: Option<CancelCause>,
) -> u64 {
    use crate::state::SCANNED_DOCUMENTS;
    use surch_types::execution::{test_checkpoints, Stage};

    let shared = AppRouterState::default();
    let state = shared.app.clone();
    state.set_search_executor_for_test(executor(1, 2, DEFAULT_QUEUE_BYTES));
    let writes = (0..total)
        .map(|id| DocumentWriteOperation::Index {
            index: "products".to_owned(),
            id: id.to_string(),
            source: json!({"name": "desk"}),
        })
        .collect();
    state.apply_document_writes(writes);
    state.refresh_index("products").unwrap();
    let executor = state.search_executor();
    let (release, active) = hold_worker(executor);
    let (client, server) = start_http_request(shared, path, body).await;
    wait_for_queue(executor, 1, 1).await;
    let (reached, mid_scan) = oneshot::channel();
    let (report, scanned) = oneshot::channel();
    {
        let mut queue = executor.shared.queue.lock().unwrap();
        let job = queue.waiting_units.front_mut().unwrap();
        let run = std::mem::replace(&mut job.run, Box::new(|_, _, _| unreachable!()));
        job.run = Box::new(move |shared, submitted, batch| {
            SCANNED_DOCUMENTS.set(0);
            let mut reached = Some(reached);
            let mut polls = 0;
            test_checkpoints::observe(
                move |stage, context| {
                    polls += u32::from(stage == Stage::Hydration);
                    if interrupt.is_none() || polls != 3 {
                        return;
                    }
                    let Some(reached) = reached.take() else {
                        return;
                    };
                    reached.send(()).unwrap();
                    if interrupt != Some(CancelCause::ClientDisconnected) {
                        context.cancel(interrupt.unwrap());
                    }
                    // The disconnect comes from the connection itself.
                    let started = Instant::now();
                    while !context.is_cancelled() {
                        assert!(started.elapsed() < WAIT, "disconnect not observed");
                        thread::sleep(Duration::from_millis(1));
                    }
                },
                || run(shared, submitted, batch),
            );
            report.send(SCANNED_DOCUMENTS.get()).unwrap();
        });
    }
    release.send(()).unwrap();
    active.await;
    let mut client = Some(client);
    if interrupt.is_some() {
        tokio::time::timeout(WAIT, mid_scan).await.unwrap().unwrap();
        if interrupt == Some(CancelCause::ClientDisconnected) {
            drop(client.take());
        }
    }
    let scanned = tokio::time::timeout(WAIT, scanned).await.unwrap().unwrap();
    assert_eq!(executor.job_count(), 0);
    server.abort();
    scanned
}

/// The documents read stop advancing, not only the response: at most one
/// polling interval (64 documents) after the interruption.
#[tokio::test]
async fn cancellation_mid_scan_stops_reading_documents() {
    const TOTAL: u64 = 5_000;
    for (path, body) in [
        (
            "/products/_search?request_cache=false",
            r#"{"query":{"wildcard":{"name":{"value":"nothing*"}}}}"#,
        ),
        (
            "/products/_count",
            r#"{"query":{"exists":{"field":"name"}}}"#,
        ),
    ] {
        assert_eq!(
            documents_read_by_an_interrupted_scan(path, body, TOTAL, None).await,
            TOTAL,
            "{path} scans the whole index when nothing interrupts it"
        );
        for cause in [CancelCause::ClientDisconnected, CancelCause::QueryTimeout] {
            let read = documents_read_by_an_interrupted_scan(path, body, TOTAL, Some(cause)).await;
            assert!(
                (128..=192).contains(&read),
                "{path} read {read} documents of {TOTAL} after {cause:?} at the 128th"
            );
        }
    }
}

#[test]
fn search_limits_use_the_published_defaults_and_zero_disables_time_limits() {
    assert_eq!(DEFAULT_QUEUE_CAPACITY, 1000);
    assert_eq!(DEFAULT_QUEUE_BYTES, 64 * 1024 * 1024);
    for default in [DEFAULT_MAX_DURATION_MS, DEFAULT_MAX_WAIT_MS] {
        assert_eq!(
            configured_duration(None, default),
            Some(Duration::from_secs(60))
        );
        assert_eq!(
            configured_duration(Some(50), default),
            Some(Duration::from_millis(50))
        );
        assert_eq!(configured_duration(Some(0), default), None);
    }
}

/// A scan that takes 5 ms per polling interval, hence 400 ms at least, on a
/// server limited to `max_duration`: its response and the documents it read.
async fn slow_scan(max_duration: Option<Duration>, timeout: Option<&str>) -> (Response, u64) {
    use crate::state::SCANNED_DOCUMENTS;
    use surch_types::execution::{test_checkpoints, Stage};

    let state = AppState::default().for_bounded_search();
    let writes = (0..SLOW_SCAN_DOCS)
        .map(|id| DocumentWriteOperation::Index {
            index: "products".to_owned(),
            id: id.to_string(),
            source: json!({"name": "desk"}),
        })
        .collect();
    state.apply_document_writes(writes);
    state.refresh_index("products").unwrap();
    let mut body = json!({"query": {"wildcard": {"name": {"value": "nothing*"}}}});
    if let Some(timeout) = timeout {
        body["timeout"] = json!(timeout);
    }
    let request = parse_search_request(&body.to_string()).unwrap();
    let exec = executor_with_max_duration(1, 2, DEFAULT_QUEUE_BYTES, max_duration);
    let (report, scanned) = mpsc::channel();
    let response = exec
        .submit(
            Endpoint::Search,
            0,
            Box::new(move |context| {
                SCANNED_DOCUMENTS.set(0);
                let result = test_checkpoints::observe(
                    |stage, _| {
                        if stage == Stage::Hydration {
                            thread::sleep(Duration::from_millis(5));
                        }
                    },
                    || {
                        run_search_with_context(
                            &state,
                            &["products".to_owned()],
                            &request,
                            Some(context),
                        )
                    },
                );
                report.send(SCANNED_DOCUMENTS.get()).unwrap();
                match result {
                    Ok(response) => axum::Json(response).into_response(),
                    Err(error) => error.into_response(),
                }
            }),
        )
        .unwrap()
        .await
        .unwrap_or_else(IntoResponse::into_response);
    assert_eq!(exec.job_count(), 0);
    (response, scanned.recv_timeout(WAIT).unwrap())
}

const SLOW_SCAN_DOCS: u64 = 5_120;

#[tokio::test]
async fn server_limit_stops_a_search_without_client_timeout() {
    let limit = Some(Duration::from_millis(50));

    // No limit, no timeout: the scan reads everything.
    let (response, read) = slow_scan(None, None).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read, SLOW_SCAN_DOCS);

    // The limit applies without a client timeout, and under a longer one.
    for timeout in [None, Some("1m")] {
        let (response, read) = slow_scan(limit, timeout).await;
        assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
        let error = read_json(response).await;
        assert_eq!(error["error"]["type"], "timeout_exception");
        let reason = error["error"]["reason"].as_str().unwrap();
        assert!(reason.contains(MAX_DURATION), "{reason}");
        assert!(
            read < SLOW_SCAN_DOCS / 2,
            "timeout {timeout:?}: read {read} documents"
        );
    }

    // A shorter client timeout keeps its partial answer.
    let (response, read) = slow_scan(Some(Duration::from_secs(60)), Some("50ms")).await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(read_json(response).await["timed_out"], true);
    assert!(read < SLOW_SCAN_DOCS / 2, "read {read} documents");
}
