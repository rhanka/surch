//! OpenSearch-compatible `/_msearch` and `/{index}/_msearch` endpoints.

use std::{
    collections::HashMap,
    future::Future,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Instant,
};

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
};
use futures_util::{stream, StreamExt};
use serde::Serialize;
use serde_json::{json, Value};
use surch_types::execution::{ExecutionContext, Stage};

use crate::{
    index::validate_index_name,
    search::{parse_search_request, run_search_with_context, validate_sort_fields},
    search_executor::{
        execute_msearch_envelope, execute_msearch_item, BatchItemAdmission, BatchReservation,
    },
    state::AppState,
    OpenSearchError,
};

/// Axum handler for `POST /_msearch` (NDJSON, no default index).
pub async fn msearch_state_handler(
    State(state): State<AppState>,
    Query(params): Query<HashMap<String, String>>,
    body: String,
) -> impl IntoResponse {
    execute_msearch(&state, None, &params, body)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

/// Axum handler for `POST /{index}/_msearch` with the path index as default.
pub async fn index_msearch_state_handler(
    State(state): State<AppState>,
    Path(index): Path<String>,
    Query(params): Query<HashMap<String, String>>,
    body: String,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&index) {
        return error.into_response();
    }
    execute_msearch(&state, Some(index), &params, body)
        .await
        .unwrap_or_else(IntoResponse::into_response)
}

async fn execute_msearch(
    state: &AppState,
    default_index: Option<String>,
    params: &HashMap<String, String>,
    body: String,
) -> Result<Response, OpenSearchError> {
    let received_at = Instant::now();
    let concurrency = params
        .get("max_concurrent_searches")
        .map(|value| parse_concurrency(value))
        .transpose()?;
    let max_concurrent_searches =
        concurrency.unwrap_or_else(|| state.search_executor().default_msearch_concurrency());

    let (pairs, reservation) = execute_msearch_envelope(state, body.len(), move |_| {
        parse_msearch_pairs(&body, default_index.as_deref())
    })
    .await?;

    let responses = run_items(
        pairs,
        max_concurrent_searches,
        concurrency.is_none(),
        reservation,
        |item, admission| {
            let submitted_at = Instant::now();
            let worker_state = state.for_bounded_search();
            // The envelope was admitted with the whole NDJSON body. Dispatch
            // moves an already-owned item into the queue without copying it.
            execute_msearch_item(state, admission, move |context| {
                build_pair_response(&worker_state, item?, context, submitted_at)
            })
        },
    )
    .await;
    Ok(crate::es_json::es_json_response(&MultiSearchResponse {
        took: received_at.elapsed().as_millis() as u64,
        responses,
    }))
}

#[derive(Serialize)]
struct MultiSearchResponse {
    took: u64,
    responses: Vec<Value>,
}

fn parse_concurrency(value: &str) -> Result<usize, OpenSearchError> {
    let concurrency = value.parse::<i32>().map_err(|_| {
        OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!("Failed to parse int parameter [max_concurrent_searches] with value [{value}]"),
            Some((
                "number_format_exception",
                format!("For input string: \"{value}\""),
            )),
        )
    })?;
    if concurrency < 1 {
        return Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            "maxConcurrentSearchRequests must be positive",
            None,
        ));
    }
    Ok(concurrency as usize)
}

pub(crate) async fn run_items<T, F>(
    items: Vec<T>,
    concurrency: usize,
    use_default_concurrency: bool,
    reservation: Arc<BatchReservation>,
    run: impl Fn(T, BatchItemAdmission) -> F,
) -> Vec<Value>
where
    F: Future<Output = Result<Value, OpenSearchError>>,
{
    let mut responses = vec![Value::Null; items.len()];
    let abandoned = Arc::new(AtomicBool::new(false));
    let mut completed = stream::iter(items.into_iter().enumerate())
        .map(|(position, item)| {
            let result = run(
                item,
                BatchItemAdmission {
                    use_default_concurrency,
                    abandoned: Arc::clone(&abandoned),
                    reservation: Arc::clone(&reservation),
                },
            );
            async move { (position, result.await) }
        })
        .buffer_unordered(concurrency);
    // On drop, mark the whole batch before its individual receivers close.
    let _abandon = AbandonItems(&abandoned);
    while let Some((position, result)) = completed.next().await {
        responses[position] = result.unwrap_or_else(|error| {
            serde_json::to_value(error).expect("error envelope should serialize")
        });
    }
    responses
}

struct AbandonItems<'a>(&'a AtomicBool);

impl Drop for AbandonItems<'_> {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

struct SearchItem {
    index: String,
    query_body: String,
}

fn parse_msearch_pairs(
    body: &str,
    default_index: Option<&str>,
) -> Result<Vec<Result<SearchItem, OpenSearchError>>, OpenSearchError> {
    let lines: Vec<&str> = body
        .lines()
        .take_while(Stage::Expansion.continuing())
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "_msearch request must contain at least one search",
        ));
    }
    let (pairs, remainder) = lines.as_chunks::<2>();
    if !remainder.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "_msearch NDJSON must contain header/body pairs",
        ));
    }

    Ok(pairs
        .iter()
        .take_while(Stage::Expansion.continuing())
        .map(|[header, query_body]| {
            resolve_header(header, default_index).map(|index| SearchItem {
                index,
                query_body: (*query_body).to_owned(),
            })
        })
        .collect())
}

fn resolve_header(header: &str, default_index: Option<&str>) -> Result<String, OpenSearchError> {
    let value: Value = serde_json::from_str(header).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            format!("invalid _msearch header: {error}"),
        )
    })?;

    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "_msearch header must be a JSON object",
        )
    })?;

    let header_index = match object.get("index") {
        Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
        Some(Value::String(_)) => {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "_msearch header `index` must not be empty",
            ));
        }
        Some(_) => {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "_msearch header `index` must be a string",
            ));
        }
        None => None,
    };

    let resolved = header_index
        .or_else(|| default_index.map(str::to_owned))
        .ok_or_else(|| {
            OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "_msearch header is missing `index`",
            )
        })?;

    validate_index_name(&resolved)?;
    Ok(resolved)
}

fn build_pair_response(
    state: &AppState,
    item: SearchItem,
    context: &ExecutionContext,
    submitted_at: Instant,
) -> Result<Value, OpenSearchError> {
    let resolved = state.resolve_index(&item.index);
    if resolved.is_empty() {
        return Err(OpenSearchError::index_not_found(&item.index));
    }

    let request = parse_search_request(&item.query_body)
        .map_err(|error| error.for_shard_index(&resolved[0]))?;
    validate_sort_fields(state, &resolved, &request)?;
    let mut response = run_search_with_context(state, &resolved, &request, Some(context))
        .map_err(|error| error.for_shard_index(&resolved[0]))?;
    response.took = submitted_at.elapsed().as_millis() as u64;
    let mut value = serde_json::to_value(response).expect("search response should serialize");
    value
        .as_object_mut()
        .expect("search response is a json object")
        .insert("status".to_owned(), json!(200));
    Ok(value)
}
