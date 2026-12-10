//! OpenSearch-compatible `/_msearch` and `/{index}/_msearch` endpoints.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
};
use rayon::prelude::*;
use serde_json::{json, Value};

use crate::{
    index::validate_index_name,
    search::{parse_search_request, run_search_checked, validate_sort_fields},
    state::AppState,
    OpenSearchError,
};

/// Axum handler for `POST /_msearch` (NDJSON, no default index).
pub async fn msearch_state_handler(
    State(state): State<AppState>,
    body: String,
) -> impl IntoResponse {
    run_msearch_blocking(state, None, body).await
}

/// Axum handler for `POST /{index}/_msearch` with the path index as default.
pub async fn index_msearch_state_handler(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: String,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&index) {
        return error.into_response();
    }
    run_msearch_blocking(state, Some(index), body).await
}

/// The searches of one `_msearch` are CPU-bound: run them on a blocking
/// thread so a 50-row link chunk never stalls the async workers that serve
/// the other requests.
async fn run_msearch_blocking(
    state: AppState,
    default_index: Option<String>,
    body: String,
) -> axum::response::Response {
    match tokio::task::spawn_blocking(move || {
        handle_msearch(&state, default_index.as_deref(), &body)
    })
    .await
    {
        Ok(response) => response,
        Err(error) => {
            // The detail (a storage fault names files) stays in the server
            // log; the client gets the generic reason of the panic layer.
            tracing::error!(target: "surch_api", %error, "msearch worker failed");
            OpenSearchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "exception",
                "internal server error",
            )
            .into_response()
        }
    }
}

fn handle_msearch(
    state: &AppState,
    default_index: Option<&str>,
    body: &str,
) -> axum::response::Response {
    let started_at = std::time::Instant::now();
    match parse_msearch_pairs(body, default_index) {
        Ok(pairs) => {
            // ES runs the searches of a multi-search concurrently
            // (`max_concurrent_searches`); Surch spreads them over the
            // rayon pool, whose size follows the CPUs the process may use
            // (cgroup quota and affinity): one thread under a 1-core cap,
            // so the capped campaign measures the same work as before.
            // `collect` keeps the request order of `responses`.
            let responses: Vec<Value> = pairs
                .into_par_iter()
                .map(|pair| isolated_pair_response(state, pair))
                .collect();
            // L2b: ES 8.6.1 `MultiSearchResponse.toXContent`
            // (MultiSearchResponse.java:153-171) writes `took` (whole
            // request, ms) then `responses`; each item is the search
            // response body followed by `status`. `preserve_order` keeps
            // this literal order.
            let took = started_at.elapsed().as_millis() as u64;
            crate::es_json::es_json_response(&json!({ "took": took, "responses": responses }))
        }
        Err(error) => error.into_response(),
    }
}

#[derive(Debug)]
enum PairResolution {
    Ready { index: String, query_body: String },
    HeaderError(OpenSearchError),
}

fn parse_msearch_pairs(
    body: &str,
    default_index: Option<&str>,
) -> Result<Vec<PairResolution>, OpenSearchError> {
    let lines: Vec<&str> = body
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    if lines.is_empty() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "_msearch request must contain at least one search",
        ));
    }
    if !lines.len().is_multiple_of(2) {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "_msearch NDJSON must contain header/body pairs",
        ));
    }

    let mut pairs = Vec::with_capacity(lines.len() / 2);
    for chunk in lines.chunks(2) {
        let header = chunk[0];
        let query_body = chunk[1].to_owned();
        match resolve_header(header, default_index) {
            Ok(index) => pairs.push(PairResolution::Ready { index, query_body }),
            Err(error) => pairs.push(PairResolution::HeaderError(error)),
        }
    }

    Ok(pairs)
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

/// One search of the batch; a panic in it (a storage fault on a reopened
/// index) answers that item with a generic 500 instead of failing every
/// search of the batch, as ES answers a failed search per item. The
/// detail stays in the server log. Read paths hold no write lock, so no
/// lock is left poisoned.
fn isolated_pair_response(state: &AppState, pair: PairResolution) -> Value {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        build_pair_response(state, pair)
    }))
    .unwrap_or_else(|panic| {
        let reason = panic
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| {
                panic
                    .downcast_ref::<&str>()
                    .map(|reason| (*reason).to_owned())
            })
            .unwrap_or_default();
        tracing::error!(target: "surch_api", %reason, "msearch item panicked");
        error_to_value(&OpenSearchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "exception",
            "internal server error",
        ))
    })
}

fn build_pair_response(state: &AppState, pair: PairResolution) -> Value {
    match pair {
        PairResolution::HeaderError(error) => error_to_value(&error),
        PairResolution::Ready { index, query_body } => {
            let resolved = state.resolve_index(&index);
            if resolved.is_empty() {
                return error_to_value(&OpenSearchError::index_not_found(&index));
            }
            match parse_search_request(&query_body) {
                Ok(request) => {
                    if let Err(error) = validate_sort_fields(state, &resolved, &request) {
                        return error_to_value(&error);
                    }
                    let response = match run_search_checked(state, &resolved, &request) {
                        Ok(response) => response,
                        Err(error) => return error_to_value(&error.for_shard_index(&resolved[0])),
                    };
                    let mut value =
                        serde_json::to_value(response).expect("search response should serialize");
                    value
                        .as_object_mut()
                        .expect("search response is a json object")
                        .insert("status".to_owned(), json!(200));
                    value
                }
                Err(error) => error_to_value(&error.for_shard_index(&resolved[0])),
            }
        }
    }
}

fn error_to_value(error: &OpenSearchError) -> Value {
    serde_json::to_value(error).expect("error envelope should serialize")
}
