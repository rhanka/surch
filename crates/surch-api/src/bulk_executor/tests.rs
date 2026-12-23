use std::{future::Future, pin::Pin, time::Duration};

use axum::{
    body::{to_bytes, Body},
    http::{Request, StatusCode},
    response::Response,
    Router,
};
use futures_util::{future::join_all, FutureExt};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;
use crate::{state::AppState, AppRouterState};

const WAIT: Duration = Duration::from_secs(10);

type Answer = Pin<Box<dyn Future<Output = Response>>>;

fn app(workers: usize, queue_capacity: usize, queue_bytes: usize) -> (AppState, Router) {
    // As the router does, before the executor creates its gauges.
    crate::metrics::install_global().unwrap();
    let shared = AppRouterState::default();
    let state = shared.app.clone();
    state.set_bulk_executor_for_test(BulkExecutor::new(Config {
        workers: NonZeroUsize::new(workers).unwrap(),
        queue_capacity,
        queue_bytes,
    }));
    (state, crate::app_router_with_state(shared))
}

fn post(router: &Router, path: &str, body: &str) -> Answer {
    let request = Request::post(path)
        .body(Body::from(body.to_owned()))
        .unwrap();
    let response = router.clone().oneshot(request);
    Box::pin(async move { response.await.unwrap() })
}

/// Send a bulk that has to wait, and leave it in the queue.
fn queued(router: &Router, body: &str) -> Answer {
    let mut answer = post(router, "/_bulk", body);
    assert!(answer.as_mut().now_or_never().is_none(), "it has to wait");
    answer
}

async fn read(answer: Answer) -> (StatusCode, Value) {
    let response = tokio::time::timeout(WAIT, answer).await.unwrap();
    let status = response.status();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, serde_json::from_slice(&body).unwrap())
}

async fn hold_slot(state: &AppState) -> BulkSlot {
    state.bulk_executor().admit(0).await.unwrap()
}

fn waiting(state: &AppState) -> (usize, usize) {
    let queue = state.bulk_executor().queue();
    (queue.requests, queue.bytes)
}

/// `count` writes with explicit ids, like those of the dataprep.
fn batch(first: usize, count: usize) -> String {
    (first..first + count)
        .map(|id| {
            format!(
                "{{\"index\":{{\"_index\":\"deces\",\"_id\":\"{id}\"}}}}\n{{\"nom\":\"n{id}\"}}\n"
            )
        })
        .collect()
}

async fn count(router: &Router) -> u64 {
    let (status, body) = read(post(router, "/deces/_count", "")).await;
    assert_eq!(status, StatusCode::OK);
    body["count"].as_u64().unwrap()
}

fn assert_rejected((status, body): &(StatusCode, Value), limit: &str) {
    assert_eq!(*status, StatusCode::OK);
    assert_eq!(body["errors"], true);
    for item in body["items"].as_array().unwrap() {
        assert_eq!(item["index"]["status"], 429);
        assert_eq!(
            item["index"]["error"],
            json!({
                "type": "es_rejected_execution_exception",
                "reason": format!("rejected execution on surch/bulk: {limit}"),
            })
        );
    }
}

/// What the loop of the matchID dataprep (`recipes.py`) does with an answer,
/// through `helpers.bulk` of elasticsearch-py 7.17.
#[derive(Debug, PartialEq)]
enum Dataprep {
    Inserted,
    /// `BulkIndexError` naming the rejection: the same batch is sent again.
    SendsAgain,
    /// `TransportError`: the batch is given up without another attempt.
    LosesTheBatch,
}

fn dataprep((status, body): &(StatusCode, Value)) -> Dataprep {
    if !status.is_success() {
        return Dataprep::LosesTheBatch;
    }
    let failed: Vec<_> = body["items"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| !(200..300).contains(&item["index"]["status"].as_u64().unwrap()))
        .collect();
    if failed.is_empty() {
        return Dataprep::Inserted;
    }
    assert!(
        json!(failed)
            .to_string()
            .contains("es_rejected_execution_exception"),
        "the dataprep would send this batch again for ever"
    );
    Dataprep::SendsAgain
}

#[tokio::test]
async fn bulks_wait_for_a_slot_and_only_those_past_the_capacity_are_rejected() {
    let (state, router) = app(1, 2, DEFAULT_QUEUE_BYTES);
    let slot = hold_slot(&state).await;
    let bodies = [batch(0, 2), batch(2, 2)];
    let answers = bodies.each_ref().map(|body| queued(&router, body));
    let bytes = bodies[0].len() + bodies[1].len();
    assert_eq!(waiting(&state), (2, bytes));

    for _ in 0..2 {
        let rejected = read(post(&router, "/_bulk", &batch(4, 3))).await;
        assert_rejected(&rejected, "queue capacity [2]");
        assert_eq!(rejected.1["items"].as_array().unwrap().len(), 3);
        assert_eq!(waiting(&state), (2, bytes));
    }

    drop(slot);
    for answer in answers {
        let (status, body) = read(answer).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["errors"], false);
    }
    assert_eq!(waiting(&state), (0, 0));
    assert_eq!(count(&router).await, 4, "nothing of a rejected bulk");
}

#[tokio::test]
async fn the_byte_budget_bounds_the_queue_but_not_an_idle_server() {
    let body = batch(0, 2);
    let (state, router) = app(1, 10, body.len());
    let larger = batch(0, 20);
    let (_, idle) = read(post(&router, "/_bulk", &larger)).await;
    assert_eq!(idle["errors"], false, "a free slot admits any size");

    let slot = hold_slot(&state).await;
    let limit = format!("queue byte budget [{}] bytes", body.len());
    let too_large = read(post(&router, "/_bulk", &larger)).await;
    assert_rejected(&too_large, &limit);
    let answer = queued(&router, &body);
    let next = read(post(&router, "/_bulk", &body)).await;
    assert_rejected(&next, &limit);

    drop(slot);
    assert_eq!(read(answer).await.1["errors"], false);
    assert_eq!(waiting(&state), (0, 0));
}

#[tokio::test]
async fn a_zero_capacity_rejects_only_when_every_slot_is_taken() {
    let (state, router) = app(2, 0, DEFAULT_QUEUE_BYTES);
    let first = hold_slot(&state).await;
    let (_, body) = read(post(&router, "/_bulk", &batch(0, 1))).await;
    assert_eq!(body["errors"], false);
    let _second = hold_slot(&state).await;
    let rejected = read(post(&router, "/_bulk", &batch(1, 1))).await;
    assert_rejected(&rejected, "queue capacity [0]");
    drop(first);
    let (_, body) = read(post(&router, "/_bulk", &batch(1, 1))).await;
    assert_eq!(body["errors"], false);
}

#[tokio::test]
async fn a_client_that_leaves_the_queue_gives_its_place_back_and_writes_nothing() {
    let (state, router) = app(1, 1, DEFAULT_QUEUE_BYTES);
    let slot = hold_slot(&state).await;
    let gone = queued(&router, &batch(0, 5));
    drop(gone);
    assert_eq!(waiting(&state), (0, 0));

    let answer = queued(&router, &batch(5, 1));
    drop(slot);
    assert_eq!(read(answer).await.1["errors"], false);
    assert_eq!(count(&router).await, 1);
}

#[tokio::test]
async fn waiting_bulks_are_admitted_in_order_and_a_panic_frees_the_slot() {
    let (state, _) = app(1, 3, DEFAULT_QUEUE_BYTES);
    let slot = hold_slot(&state).await;
    let executor = state.bulk_executor();
    let mut first = Box::pin(executor.admit(1));
    let mut second = Box::pin(executor.admit(1));
    assert!(first.as_mut().now_or_never().is_none());
    assert!(second.as_mut().now_or_never().is_none());

    let work = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        panic!("bulk failure");
    });
    assert!(work.await.unwrap_err().is_panic());

    assert!(second.as_mut().now_or_never().is_none(), "not its turn");
    let slot = first.as_mut().now_or_never().unwrap().unwrap();
    assert!(second.as_mut().now_or_never().is_none());
    drop(slot);
    assert!(second.as_mut().now_or_never().unwrap().is_ok());
}

/// A rejection must be one the dataprep retries, and the retry must find
/// nothing of the first attempt: `_version` is 1 for every document.
#[tokio::test]
async fn the_dataprep_sends_a_rejected_batch_again_and_loses_nothing() {
    let (state, router) = app(1, 1, DEFAULT_QUEUE_BYTES);
    let slot = hold_slot(&state).await;
    let answer = queued(&router, &batch(0, 500));
    let body = batch(500, 500);

    let attempt = read(post(&router, "/_bulk", &body)).await;
    assert_eq!(dataprep(&attempt), Dataprep::SendsAgain);

    drop(slot);
    assert_eq!(dataprep(&read(answer).await), Dataprep::Inserted);
    let attempt = read(post(&router, "/_bulk", &body)).await;
    assert_eq!(dataprep(&attempt), Dataprep::Inserted);
    for item in attempt.1["items"].as_array().unwrap() {
        assert_eq!(item["index"]["status"], 201);
        assert_eq!(item["index"]["_version"], 1);
    }
    assert_eq!(count(&router).await, 1000);

    // Why the rejection is not the status of the response.
    let global = (StatusCode::TOO_MANY_REQUESTS, json!({}));
    assert_eq!(dataprep(&global), Dataprep::LosesTheBatch);
}

#[tokio::test]
async fn a_rejection_keeps_the_action_position_and_parse_error_of_each_item() {
    let (state, router) = app(1, 0, 0);
    let _slot = hold_slot(&state).await;
    let body = concat!(
        "{\"create\":{\"_id\":\"a\"}}\n{\"n\":1}\n",
        "{\"index\":{\"_id\":\"b\"}}\n[]\n",
        "{\"delete\":{\"_index\":\"other\",\"_id\":\"c\"}}\n",
        "{\"update\":{\"_id\":\"d\"}}\n{\"doc\":{\"n\":2}}\n",
        "{\"index\":{}}\n{\"n\":3}\n",
    );
    let (status, answer) = read(post(&router, "/deces/_bulk", body)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(answer["errors"], true);
    let items: Vec<_> = answer["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| {
            let (action, item) = item.as_object().unwrap().iter().next().unwrap();
            json!([action, item["_index"], item["_id"], item["status"]])
        })
        .collect();
    assert_eq!(items[0], json!(["create", "deces", "a", 429]));
    assert_eq!(items[1][0], "index");
    assert_eq!(items[1][3], 400);
    assert_eq!(items[2], json!(["delete", "other", "c", 429]));
    assert_eq!(items[3], json!(["update", "deces", "d", 429]));
    assert_eq!(items[4], json!(["index", "deces", null, 429]));
}

/// The dataprep has 30 writers: whatever the number of slots, the default
/// queue holds them all.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn thirty_writers_are_never_rejected_by_the_default_queue() {
    const WRITERS: usize = 30;
    const DOCS: usize = 50;
    let (state, router) = app(1, DEFAULT_QUEUE_CAPACITY, DEFAULT_QUEUE_BYTES);
    let slot = hold_slot(&state).await;
    let answers: Vec<_> = (0..WRITERS)
        .map(|writer| queued(&router, &batch(writer * DOCS, DOCS)))
        .collect();
    assert_eq!(waiting(&state).0, WRITERS);
    drop(slot);
    for answer in join_all(answers.into_iter().map(read)).await {
        assert_eq!(dataprep(&answer), Dataprep::Inserted);
    }
    assert_eq!(count(&router).await, (WRITERS * DOCS) as u64);
    assert_eq!(waiting(&state), (0, 0));
}

#[tokio::test]
async fn the_metrics_of_the_bulk_queue_are_exposed() {
    let (state, router) = app(1, 0, 0);
    let _slot = hold_slot(&state).await;
    read(post(&router, "/_bulk", &batch(0, 1))).await;
    let request = Request::get("/_prometheus_metrics")
        .body(Body::empty())
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    let metrics = String::from_utf8(body.to_vec()).unwrap();
    for name in [
        "surch_bulk_executor_workers",
        "surch_bulk_executor_active",
        "surch_bulk_executor_queue_depth",
        "surch_bulk_executor_queue_bytes",
        "surch_bulk_executor_queue_capacity",
        "surch_bulk_queue_wait_seconds",
        "surch_bulk_rejected_total",
    ] {
        assert!(metrics.contains(name), "missing {name}");
    }
}
