use axum::{
    extract::{Path, RawQuery, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::time::Instant;
use thiserror::Error;

use crate::bulk_executor::BulkRejection;
use crate::document::{parse_document_update, DocumentResponse};
use crate::index::validate_index_name;
use crate::state::{
    AppState, AwaitedWrites, ConditionalWrite, DocumentUpdate, DocumentWriteOperation,
    DocumentWriteResult,
};
use crate::write_validation::{
    validation_error, validation_errors, RefreshParameter, WriteCondition, WriteParameters,
    WriteRequestKind, UNASSIGNED_PRIMARY_TERM, UNASSIGNED_SEQ_NO,
};
use crate::OpenSearchError;

/// One parsed OpenSearch `_bulk` NDJSON operation.
#[derive(Clone, Debug, PartialEq)]
pub enum BulkOperation {
    Index {
        index: Option<String>,
        id: Option<String>,
        source: Value,
        parameters: WriteParameters,
    },
    Create {
        index: Option<String>,
        id: Option<String>,
        source: Value,
        parameters: WriteParameters,
    },
    Delete {
        index: Option<String>,
        id: Option<String>,
        parameters: WriteParameters,
    },
    Update {
        index: Option<String>,
        id: Option<String>,
        source: Value,
        parameters: WriteParameters,
    },
}

/// OpenSearch-compatible `_bulk` response for parsed operations.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BulkResponse {
    pub took: u64,
    pub errors: bool,
    pub items: Vec<BulkResponseItem>,
}

/// One item in an OpenSearch-compatible `_bulk` response.
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BulkResponseItem {
    Index(BulkItemStatus),
    Create(BulkItemStatus),
    Delete(BulkItemStatus),
    Update(BulkItemStatus),
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum BulkItemStatus {
    Write {
        #[serde(flatten)]
        document: DocumentResponse,
        status: u16,
    },
    Error {
        #[serde(rename = "_index", skip_serializing_if = "Option::is_none")]
        index: Option<String>,
        #[serde(rename = "_type", skip_serializing_if = "Option::is_none")]
        doc_type: Option<&'static str>,
        #[serde(rename = "_id", skip_serializing_if = "Option::is_none")]
        id: Option<Option<String>>,
        status: u16,
        error: BulkItemError,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct BulkItemError {
    #[serde(rename = "type")]
    pub error_type: String,
    pub reason: String,
}

/// Error returned when `_bulk` NDJSON cannot be parsed into valid operations.
#[derive(Debug, Error)]
pub enum BulkParseError {
    #[error("invalid bulk action json at line {line}: {source}")]
    InvalidActionJson {
        line: usize,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid bulk source json at line {line}: {source}")]
    InvalidSourceJson {
        line: usize,
        action: &'static str,
        #[source]
        source: serde_json::Error,
    },
    #[error("invalid bulk action at line {line}: {reason}")]
    InvalidAction { line: usize, reason: &'static str },
    #[error("unknown bulk action `{action}` at line {line}")]
    UnknownAction { line: usize, action: String },
    #[error("missing source line after `{action}` action at line {line}")]
    MissingSource { line: usize, action: &'static str },
    #[error("bulk {action} source line at line {line} must be a JSON object")]
    SourceNotObject { line: usize, action: &'static str },
}

/// A `_bulk` item that failed to parse, pinned to its original position so
/// the rest of the body can still be applied instead of failing the whole
/// request. Mirrors OpenSearch's per-item bulk error semantics: only the
/// item at fault is rejected (HTTP 200, `errors:true`, a 400 item status),
/// the remaining well-formed items are applied normally.
#[derive(Debug)]
pub struct BulkParseItemError {
    pub index: Option<String>,
    pub id: Option<String>,
    pub error: BulkParseError,
}

/// One parsed `_bulk` NDJSON item: a valid operation ready to be applied,
/// or a `BulkParseItemError` for a line that failed to parse. `parse_bulk_ndjson`
/// yields one of these per action/source pair in body order, so downstream
/// response building can slot per-item errors into the response `items`
/// array at the same position a successfully applied item would occupy.
pub type BulkItemParseResult = Result<BulkOperation, BulkParseItemError>;

/// Apply parsed operations to a fresh store for the standalone bulk handler.
pub fn build_bulk_response(
    operations: &[BulkItemParseResult],
    took: u64,
) -> Result<BulkResponse, OpenSearchError> {
    let state = AppState::default();
    let doc_type = state.document_type();
    let owned: Vec<Result<BulkOperation, BulkResponseItem>> = operations
        .iter()
        .map(|item| match item {
            Ok(operation) => Ok(operation.clone()),
            Err(parse_error) => Err(bulk_response_item_for_parse_error(parse_error, doc_type)),
        })
        .collect();
    let (items, errors, _) = apply_bulk_operations(&state, owned, RefreshParameter::None)?;
    Ok(BulkResponse {
        took,
        errors,
        items,
    })
}

/// Axum handler for the OpenSearch-compatible `_bulk` endpoint.
pub async fn bulk_state_handler(
    State(state): State<AppState>,
    RawQuery(query): RawQuery,
    body: String,
) -> impl IntoResponse {
    let started_at = Instant::now();
    let doc_type = state.document_type();
    let request_bytes = body.len();
    let parsed = parse_bulk_ndjson(&body);
    drop(body);
    match require_any_valid_operation(parsed) {
        Ok(operations) => {
            let operations = into_owned_or_response_error(operations, doc_type);
            bulk_response(
                state,
                operations,
                request_bytes,
                started_at,
                query.as_deref(),
            )
            .await
        }
        Err(error) => bulk_parse_error_response(error),
    }
}

/// Axum handler for `POST|PUT /:index/_bulk` with path-index default.
pub async fn index_bulk_state_handler(
    State(state): State<AppState>,
    Path(index): Path<String>,
    RawQuery(query): RawQuery,
    body: String,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&index) {
        return error.into_response();
    }

    let started_at = Instant::now();
    let doc_type = state.document_type();
    let request_bytes = body.len();
    let parsed = parse_bulk_ndjson(&body);
    drop(body);
    match require_any_valid_operation(parsed) {
        Ok(operations) => {
            let operations = operations
                .into_iter()
                .map(|operation| match operation {
                    Ok(operation) => Ok(apply_default_index(operation, Some(index.as_str()))),
                    Err(parse_error) => {
                        Err(bulk_response_item_for_parse_error(&parse_error, doc_type))
                    }
                })
                .collect();

            bulk_response(
                state,
                operations,
                request_bytes,
                started_at,
                query.as_deref(),
            )
            .await
        }
        Err(error) => bulk_parse_error_response(error),
    }
}

/// State-less `_bulk` handler used by parser/response bootstrap tests.
pub async fn bulk_handler(body: String) -> impl IntoResponse {
    match require_any_valid_operation(parse_bulk_ndjson(&body)) {
        Ok(operations) => match build_bulk_response(&operations, 0) {
            Ok(response) => (StatusCode::OK, Json(response)).into_response(),
            Err(error) => error.into_response(),
        },
        Err(error) => bulk_parse_error_response(error),
    }
}

fn into_owned_or_response_error(
    operations: Vec<BulkItemParseResult>,
    doc_type: Option<&'static str>,
) -> Vec<Result<BulkOperation, BulkResponseItem>> {
    operations
        .into_iter()
        .map(|item| match item {
            Ok(operation) => Ok(operation),
            Err(parse_error) => Err(bulk_response_item_for_parse_error(&parse_error, doc_type)),
        })
        .collect()
}

/// Answer one parsed body: a request-shape rejection rejects the whole bulk
/// (`BulkRequest.validate`), everything the dispatch reports per item keeps
/// its own status in a 200 response. Runs the bulk apply on Tokio's blocking
/// pool so HTTP I/O workers remain responsive during write-lock contention.
/// It first waits for a slot of the bulk executor.
async fn bulk_response(
    state: AppState,
    operations: Vec<Result<BulkOperation, BulkResponseItem>>,
    request_bytes: usize,
    started_at: Instant,
    query: Option<&str>,
) -> Response {
    let refresh = match crate::write_validation::refresh_requested(query) {
        Ok(refresh) => refresh,
        Err(error) => return error.into_response(),
    };
    let slot = match state.bulk_executor().admit(request_bytes).await {
        Ok(slot) => slot,
        Err(rejection) => {
            let items = rejected_bulk_items(operations, &rejection, state.document_type());
            return bulk_ok_response(started_at, true, items);
        }
    };
    let writer = state.clone();
    let result = tokio::task::spawn_blocking(move || {
        let _slot = slot;
        apply_bulk_operations(&writer, operations, refresh)
    })
    .await;
    match result {
        Ok(Ok((items, errors, awaited))) => {
            for writes in awaited {
                state.wait_published(writes).await;
            }
            bulk_ok_response(started_at, errors, items)
        }
        Ok(Err(error)) => error.into_response(),
        Err(join_error) => {
            tracing::error!(target: "surch_api", error = %join_error, "bulk blocking task failed");
            OpenSearchError::internal_server_error().into_response()
        }
    }
}

fn bulk_ok_response(started_at: Instant, errors: bool, items: Vec<BulkResponseItem>) -> Response {
    let took = started_at.elapsed().as_millis() as u64;
    let response = BulkResponse {
        took,
        errors,
        items,
    };
    (StatusCode::OK, Json(response)).into_response()
}

/// The answer to a body none of which was applied, for lack of room in the
/// queue: a 429 on each item in a 200 response, as Elasticsearch reports the
/// rejections of its write thread pool.
///
/// Not a 429 on the request: the matchID dataprep sends a batch again when its
/// items carry `es_rejected_execution_exception`, but gives it up at once, and
/// loses its documents, on an HTTP 429 (`helpers.bulk` of elasticsearch-py
/// 7.17 raises a `TransportError`, which its loop does not retry).
fn rejected_bulk_items(
    operations: Vec<Result<BulkOperation, BulkResponseItem>>,
    rejection: &BulkRejection,
    doc_type: Option<&'static str>,
) -> Vec<BulkResponseItem> {
    let reason = rejection.reason();
    let reject = |operation| {
        let (kind, index, id) = match operation {
            BulkOperation::Index { index, id, .. } => (BulkActionKind::Index, index, id),
            BulkOperation::Create { index, id, .. } => (BulkActionKind::Create, index, id),
            BulkOperation::Delete { index, id, .. } => (BulkActionKind::Delete, index, id),
            BulkOperation::Update { index, id, .. } => (BulkActionKind::Update, index, id),
        };
        kind.wrap(item_status_with_error(
            doc_type,
            index.as_deref(),
            id.as_deref(),
            StatusCode::TOO_MANY_REQUESTS.as_u16(),
            "es_rejected_execution_exception",
            &reason,
        ))
    };
    operations
        .into_iter()
        .map(|item| item.map_or_else(|unparsed| unparsed, reject))
        .collect()
}

fn apply_bulk_operations(
    state: &AppState,
    operations: Vec<Result<BulkOperation, BulkResponseItem>>,
    refresh: RefreshParameter,
) -> Result<(Vec<BulkResponseItem>, bool, Vec<AwaitedWrites>), OpenSearchError> {
    let prepared = prepare_bulk_items(state, operations)?;
    let mut items = vec![None; prepared.len()];
    let mut writes = Vec::new();
    let mut positions = Vec::new();

    for (position, item) in prepared.into_iter().enumerate() {
        match item {
            Ok(item) => {
                positions.push((position, item.kind));
                writes.push((item.operation, item.condition));
            }
            Err(item) => items[position] = Some(item),
        }
    }

    let write_results = state.apply_conditional_document_writes(writes);
    let mut awaited = Vec::new();
    if refresh != RefreshParameter::None {
        let mut seen = std::collections::HashSet::new();
        for result in &write_results {
            if let DocumentWriteResult::Applied { index, .. } = result {
                if !seen.insert(index) {
                    continue;
                }
                match refresh {
                    RefreshParameter::WaitFor => awaited.extend(state.awaited_writes(index)),
                    _ => state.publish_now(index),
                }
            }
        }
    }
    for ((position, kind), result) in positions.into_iter().zip(write_results) {
        items[position] = Some(bulk_item_from_write_result(
            kind,
            result,
            state.document_type(),
        ));
    }

    let items = items
        .into_iter()
        .map(|item| item.expect("each bulk operation should yield a response item"))
        .collect::<Vec<_>>();
    let has_error = items.iter().any(item_has_error);

    Ok((items, has_error, awaited))
}

#[derive(Clone, Copy)]
enum BulkActionKind {
    Index,
    Create,
    Delete,
    Update,
}

impl BulkActionKind {
    fn wrap(self, status: BulkItemStatus) -> BulkResponseItem {
        match self {
            Self::Index => BulkResponseItem::Index(status),
            Self::Create => BulkResponseItem::Create(status),
            Self::Delete => BulkResponseItem::Delete(status),
            Self::Update => BulkResponseItem::Update(status),
        }
    }
}

/// One validated `_bulk` item, ready to dispatch.
struct PreparedBulkItem {
    kind: BulkActionKind,
    operation: DocumentWriteOperation,
    condition: Option<ConditionalWrite>,
}

/// One `_bulk` item resolved against its action line and body, before its
/// write target is looked up: enough to validate the request shape of the
/// whole body without touching the store.
struct BulkItemRequest {
    kind: BulkActionKind,
    index: Option<String>,
    id: Option<String>,
    parameters: WriteParameters,
    source: Option<Value>,
    change: Option<DocumentUpdate>,
}

impl BulkItemRequest {
    /// The request shape Elasticsearch validates for this action. An `index`
    /// item without an id is dispatched as a create with a generated id, and
    /// a create has no document to compare a condition with
    /// (`IndexRequest.validate`).
    fn validation_kind(&self) -> WriteRequestKind {
        match self.kind {
            BulkActionKind::Index if self.id.is_some() => WriteRequestKind::Index,
            BulkActionKind::Index | BulkActionKind::Create => WriteRequestKind::Create,
            BulkActionKind::Delete => WriteRequestKind::Delete,
            BulkActionKind::Update => WriteRequestKind::Update,
        }
    }
}

/// Resolve, validate and target every item of one parsed body.
///
/// `BulkRequest.validate` runs over the whole body before Elasticsearch
/// dispatches anything, and what it reports rejects the request as a whole:
/// the same here, so a body holding one malformed conditional write writes
/// nothing. Parse failures and the checks that need the store (a missing
/// `_index`, a write target an alias cannot resolve) keep their per-item
/// status, and a genuine revision conflict stays the shard's 409.
fn prepare_bulk_items(
    state: &AppState,
    operations: Vec<Result<BulkOperation, BulkResponseItem>>,
) -> Result<Vec<Result<PreparedBulkItem, BulkResponseItem>>, OpenSearchError> {
    let mut requests = Vec::with_capacity(operations.len());
    let mut errors = Vec::new();
    let doc_type = state.document_type();
    for item in operations {
        match item {
            Ok(operation) => match resolve_bulk_request(operation, doc_type) {
                Ok(request) => {
                    errors.extend(validation_errors(
                        request.validation_kind(),
                        request.id.is_some(),
                        &request.parameters,
                        request.change.as_ref(),
                    ));
                    requests.push(Ok(request));
                }
                Err(item) => requests.push(Err(item)),
            },
            Err(item) => requests.push(Err(item)),
        }
    }
    if !errors.is_empty() {
        return Err(validation_error(&errors));
    }

    let mut target_cache: HashMap<String, Result<String, String>> = HashMap::new();
    Ok(requests
        .into_iter()
        .map(|request| match request {
            Ok(request) => dispatch_bulk_request(state, request, &mut target_cache),
            Err(item) => Err(item),
        })
        .collect())
}

/// Resolve one parsed operation into the request it describes: its write
/// parameters, and for an `_update` the parsed body (the only action whose
/// body can still make the request shape invalid).
fn resolve_bulk_request(
    operation: BulkOperation,
    doc_type: Option<&'static str>,
) -> Result<BulkItemRequest, BulkResponseItem> {
    let (kind, index, id, mut parameters, source) = match operation {
        BulkOperation::Index {
            index,
            id,
            source,
            parameters,
        } => (BulkActionKind::Index, index, id, parameters, Some(source)),
        BulkOperation::Create {
            index,
            id,
            source,
            parameters,
        } => (BulkActionKind::Create, index, id, parameters, Some(source)),
        BulkOperation::Delete {
            index,
            id,
            parameters,
        } => (BulkActionKind::Delete, index, id, parameters, None),
        BulkOperation::Update {
            index,
            id,
            source,
            parameters,
        } => (BulkActionKind::Update, index, id, parameters, Some(source)),
    };

    let (source, change) = match (kind, source) {
        (BulkActionKind::Update, Some(source)) => match parse_document_update(source) {
            Ok((change, body_condition)) => {
                // An `_update` body may carry the compare-and-set pair too,
                // after the action line (`UpdateRequest.PARSER`).
                parameters.condition = parameters.condition.overridden_by(body_condition);
                (None, Some(change))
            }
            Err(reason) => {
                return Err(kind.wrap(item_status_with_error(
                    doc_type,
                    index.as_deref(),
                    id.as_deref(),
                    400,
                    "parsing_exception",
                    &reason,
                )));
            }
        },
        (_, source) => (source, None),
    };

    Ok(BulkItemRequest {
        kind,
        index,
        id,
        parameters,
        source,
        change,
    })
}

/// Resolve the write target and build the operation to apply. Every
/// request-shape check already ran, so the only failures left here are the
/// ones Elasticsearch reports per item.
fn dispatch_bulk_request(
    state: &AppState,
    request: BulkItemRequest,
    target_cache: &mut HashMap<String, Result<String, String>>,
) -> Result<PreparedBulkItem, BulkResponseItem> {
    let BulkItemRequest {
        kind,
        index,
        id,
        parameters,
        source,
        change,
    } = request;
    let index = resolve_bulk_target(state, index.as_deref(), id.as_deref(), target_cache)
        .map_err(|status| kind.wrap(status))?;
    let condition = parameters.condition.required();
    let operation = match (kind, source, id) {
        (BulkActionKind::Index | BulkActionKind::Create, Some(source), None) => {
            DocumentWriteOperation::CreateWithGeneratedId { index, source }
        }
        (BulkActionKind::Index, Some(source), Some(id)) => {
            DocumentWriteOperation::Index { index, id, source }
        }
        (BulkActionKind::Create, Some(source), Some(id)) => {
            DocumentWriteOperation::Create { index, id, source }
        }
        (BulkActionKind::Update, None, Some(id)) => DocumentWriteOperation::Update {
            index,
            id,
            change: change.expect("a dispatched update item carries its parsed body"),
        },
        (BulkActionKind::Delete, None, Some(id)) => DocumentWriteOperation::Delete { index, id },
        _ => unreachable!(
            "request validation rejects every item without the id or body its action needs"
        ),
    };

    Ok(PreparedBulkItem {
        kind,
        operation,
        condition,
    })
}

fn resolve_bulk_target(
    state: &AppState,
    index: Option<&str>,
    id: Option<&str>,
    target_cache: &mut HashMap<String, Result<String, String>>,
) -> Result<String, BulkItemStatus> {
    let Some(index) = index else {
        return Err(item_status_with_error(
            state.document_type(),
            None,
            id,
            400,
            "illegal_argument_exception",
            "missing _index in bulk operation metadata",
        ));
    };
    let resolved = if let Some(cached) = target_cache.get(index) {
        cached
    } else {
        let lookup = state.resolve_write_target(index);
        target_cache.entry(index.to_owned()).or_insert(lookup)
    };
    match resolved {
        Ok(target) => Ok(target.clone()),
        Err(reason) => Err(item_status_with_error(
            state.document_type(),
            Some(index),
            id,
            400,
            "illegal_argument_exception",
            reason,
        )),
    }
}

fn bulk_item_from_write_result(
    kind: BulkActionKind,
    result: DocumentWriteResult,
    doc_type: Option<&'static str>,
) -> BulkResponseItem {
    let status = match result {
        DocumentWriteResult::Applied {
            index,
            id,
            outcome,
            revision,
        } => BulkItemStatus::Write {
            document: DocumentResponse::new(index, id, outcome, revision, doc_type),
            status: outcome.status(),
        },
        DocumentWriteResult::Failed { index, id, error } => {
            let (error_type, status, reason) = error.es_error(&index, &id);
            item_status_with_error(
                doc_type,
                Some(&index),
                Some(&id),
                status,
                error_type,
                &reason,
            )
        }
    };

    kind.wrap(status)
}

fn item_has_error(item: &BulkResponseItem) -> bool {
    match item {
        BulkResponseItem::Index(status)
        | BulkResponseItem::Create(status)
        | BulkResponseItem::Delete(status)
        | BulkResponseItem::Update(status) => matches!(status, BulkItemStatus::Error { .. }),
    }
}

/// Render a `BulkParseItemError` as an OpenSearch-compatible response item
/// (HTTP 400, `parse_exception`). The wrapper key mirrors the recognized
/// action when the failure carries one (a bad `_index`/`_id` or a broken
/// source line still knows whether the caller meant `index`/`create`/
/// `update`); anything else (malformed JSON, an unknown action name) has no
/// action to key off of and defaults to `index`, the most common shape.
fn bulk_response_item_for_parse_error(
    item_error: &BulkParseItemError,
    doc_type: Option<&'static str>,
) -> BulkResponseItem {
    let status = item_status_with_error(
        doc_type,
        item_error.index.as_deref(),
        item_error.id.as_deref(),
        400,
        "parse_exception",
        &item_error.error.to_string(),
    );

    match &item_error.error {
        BulkParseError::MissingSource { action, .. }
        | BulkParseError::SourceNotObject { action, .. }
        | BulkParseError::InvalidSourceJson { action, .. } => match *action {
            "create" => BulkResponseItem::Create(status),
            "update" => BulkResponseItem::Update(status),
            _ => BulkResponseItem::Index(status),
        },
        _ => BulkResponseItem::Index(status),
    }
}

fn apply_default_index(operation: BulkOperation, default_index: Option<&str>) -> BulkOperation {
    let index = |index: Option<String>| index.or_else(|| default_index.map(str::to_owned));
    match operation {
        BulkOperation::Index {
            index: target,
            id,
            source,
            parameters,
        } => BulkOperation::Index {
            index: index(target),
            id,
            source,
            parameters,
        },
        BulkOperation::Create {
            index: target,
            id,
            source,
            parameters,
        } => BulkOperation::Create {
            index: index(target),
            id,
            source,
            parameters,
        },
        BulkOperation::Delete {
            index: target,
            id,
            parameters,
        } => BulkOperation::Delete {
            index: index(target),
            id,
            parameters,
        },
        BulkOperation::Update {
            index: target,
            id,
            source,
            parameters,
        } => BulkOperation::Update {
            index: index(target),
            id,
            source,
            parameters,
        },
    }
}

/// Guard between the per-item parse results and the OpenSearch-compatible
/// partial response: when at least one item parsed into a valid operation,
/// the body is applied item-by-item (`errors:true`, HTTP 200, a 400 status
/// on the faulty items) exactly like the rest of `_bulk`'s per-item error
/// handling. The sole remaining case for a top-level 400 is a body where
/// every single line failed to parse (nothing at all could be applied);
/// that case keeps surfacing the first parse error, matching the prior
/// tout-ou-rien behavior for a wholly-invalid payload. An empty body (no
/// lines at all) is not an error either way, so it is passed through.
fn require_any_valid_operation(
    operations: Vec<BulkItemParseResult>,
) -> Result<Vec<BulkItemParseResult>, BulkParseError> {
    if operations.is_empty() || operations.iter().any(Result::is_ok) {
        return Ok(operations);
    }

    let error = operations
        .into_iter()
        .find_map(|operation| operation.err().map(|item_error| item_error.error))
        .expect("a non-empty all-error operations list has at least one error");

    Err(error)
}

fn bulk_parse_error_response(error: BulkParseError) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({
            "error": {
                "type": "parse_exception",
                "reason": error.to_string(),
            },
            "status": 400,
        })),
    )
        .into_response()
}

fn item_status_with_error(
    doc_type: Option<&'static str>,
    index: Option<&str>,
    id: Option<&str>,
    status: u16,
    error_type: &str,
    reason: &str,
) -> BulkItemStatus {
    BulkItemStatus::Error {
        index: index.map(ToString::to_string),
        // Elasticsearch 7 serialises `_type: "_doc"` on every bulk item,
        // errors included, whatever the item's index/id metadata was.
        doc_type,
        id: id.map(|id| Some(id.to_owned())),
        status,
        error: BulkItemError {
            error_type: error_type.to_owned(),
            reason: reason.to_owned(),
        },
    }
}

#[derive(Clone, Debug, PartialEq)]
struct BulkMetadata {
    index: Option<String>,
    id: Option<String>,
    parameters: WriteParameters,
}

/// Parse an OpenSearch-compatible `_bulk` NDJSON body into per-item
/// results, one per action/source pair in body order. A malformed action
/// line or source line no longer aborts the whole request: it yields a
/// `BulkParseItemError` at its position and parsing resumes at the next
/// action line, matching OpenSearch's per-item bulk semantics (the caller
/// decides whether the resulting mix of `Ok`/`Err` items still contains
/// anything to apply; see `require_any_valid_operation`).
pub fn parse_bulk_ndjson(input: &str) -> Vec<BulkItemParseResult> {
    let mut lines = input.lines().enumerate().peekable();
    let mut items = Vec::new();

    while let Some((action_line_index, action_line)) = lines.next() {
        let line = action_line_index + 1;

        match parse_action_line(action_line, line) {
            Ok((action, metadata)) => match action.as_str() {
                "index" => items.push(match parse_required_source(&mut lines, line, "index") {
                    Ok(source) => Ok(BulkOperation::Index {
                        index: metadata.index,
                        id: metadata.id,
                        source,
                        parameters: metadata.parameters,
                    }),
                    Err(error) => Err(BulkParseItemError {
                        index: metadata.index,
                        id: metadata.id,
                        error,
                    }),
                }),
                "create" => items.push(match parse_required_source(&mut lines, line, "create") {
                    Ok(source) => Ok(BulkOperation::Create {
                        index: metadata.index,
                        id: metadata.id,
                        source,
                        parameters: metadata.parameters,
                    }),
                    Err(error) => Err(BulkParseItemError {
                        index: metadata.index,
                        id: metadata.id,
                        error,
                    }),
                }),
                "delete" => items.push(Ok(BulkOperation::Delete {
                    index: metadata.index,
                    id: metadata.id,
                    parameters: metadata.parameters,
                })),
                "update" => items.push(match parse_required_source(&mut lines, line, "update") {
                    Ok(source) => Ok(BulkOperation::Update {
                        index: metadata.index,
                        id: metadata.id,
                        source,
                        parameters: metadata.parameters,
                    }),
                    Err(error) => Err(BulkParseItemError {
                        index: metadata.index,
                        id: metadata.id,
                        error,
                    }),
                }),
                _ => items.push(Err(BulkParseItemError {
                    index: metadata.index,
                    id: metadata.id,
                    error: BulkParseError::UnknownAction { line, action },
                })),
            },
            Err((Some(action), error)) => {
                // The action name was recovered even though something else
                // about the line was invalid (typically a bad `_index`/
                // `_id`). When that action expects a source line, discard
                // the paired line now, so the next loop iteration resyncs
                // on the following action line instead of misreading an
                // orphaned source line as a new one.
                if matches!(action.as_str(), "index" | "create" | "update") {
                    let _ = lines.next();
                }
                items.push(Err(BulkParseItemError {
                    index: None,
                    id: None,
                    error,
                }));
            }
            Err((None, error)) => {
                // No action name could be recovered at all (malformed JSON,
                // or the wrong shape): there is no reliable arity to resync
                // against, so parsing simply resumes at the next line.
                items.push(Err(BulkParseItemError {
                    index: None,
                    id: None,
                    error,
                }));
            }
        }
    }

    items
}

/// Result of parsing just the action line: either the action name with its
/// fully validated metadata, or a failure that may still carry the
/// recovered action name (`Some`) when the JSON shape was recognizable
/// enough to identify which of `index`/`create`/`delete`/`update` was
/// requested, even though something else about the line was invalid.
type ActionLineResult = Result<(String, BulkMetadata), (Option<String>, BulkParseError)>;

fn parse_action_line(action_line: &str, line: usize) -> ActionLineResult {
    let value: Value = serde_json::from_str(action_line)
        .map_err(|source| (None, BulkParseError::InvalidActionJson { line, source }))?;

    let object = value.as_object().ok_or((
        None,
        BulkParseError::InvalidAction {
            line,
            reason: "action line must be a JSON object",
        },
    ))?;

    if object.len() != 1 {
        return Err((
            None,
            BulkParseError::InvalidAction {
                line,
                reason: "action line must contain exactly one action",
            },
        ));
    }

    let (action, metadata) = object.iter().next().expect("object has one action");

    match parse_metadata(metadata, line) {
        Ok(metadata) => Ok((action.clone(), metadata)),
        Err(error) => Err((Some(action.clone()), error)),
    }
}

fn parse_metadata(value: &Value, line: usize) -> Result<BulkMetadata, BulkParseError> {
    let object = value.as_object().ok_or(BulkParseError::InvalidAction {
        line,
        reason: "action metadata must be a JSON object",
    })?;

    let index = optional_string_field(object.get("_index"), line, "_index")?;
    let id = optional_string_field(object.get("_id"), line, "_id")?;
    // Every other field an action line may carry is one Elasticsearch reads
    // into the write request: `if_seq_no` / `if_primary_term` decide the
    // compare-and-set, `version` / `version_type` are refused by the request
    // validation, and `retry_on_conflict` only matters next to a condition.
    let parameters = WriteParameters {
        condition: WriteCondition {
            if_seq_no: optional_long_field(object.get("if_seq_no"), line, "if_seq_no")?
                .unwrap_or(UNASSIGNED_SEQ_NO),
            if_primary_term: optional_long_field(
                object.get("if_primary_term"),
                line,
                "if_primary_term",
            )?
            .unwrap_or(UNASSIGNED_PRIMARY_TERM),
        },
        version: optional_long_field(object.get("version"), line, "version")?,
        version_type: optional_version_type(object.get("version_type"), line)?,
        retry_on_conflict: optional_int_field(object.get("retry_on_conflict"), line)?
            .map(i64::from)
            .unwrap_or_default(),
    };

    Ok(BulkMetadata {
        index,
        id,
        parameters,
    })
}

/// A signed Java `long` metadata field: `if_seq_no` and `version` are read
/// as longs, so their whole Elasticsearch domain is accepted here and
/// rejected by the request validation when it cannot be honoured.
fn optional_long_field(
    value: Option<&Value>,
    line: usize,
    field: &'static str,
) -> Result<Option<i64>, BulkParseError> {
    match value {
        Some(Value::Null) | None => Ok(None),
        Some(value) => value
            .as_i64()
            .map(Some)
            .ok_or(BulkParseError::InvalidAction {
                line,
                reason: match field {
                    "if_seq_no" => "if_seq_no metadata must be an integer",
                    "if_primary_term" => "if_primary_term metadata must be an integer",
                    _ => "version metadata must be an integer",
                },
            }),
    }
}

fn optional_int_field(value: Option<&Value>, line: usize) -> Result<Option<i32>, BulkParseError> {
    match value {
        Some(Value::Null) | None => Ok(None),
        Some(value) => value
            .as_i64()
            .and_then(|value| i32::try_from(value).ok())
            .map(Some)
            .ok_or(BulkParseError::InvalidAction {
                line,
                reason: "retry_on_conflict metadata must be an integer",
            }),
    }
}

fn optional_version_type(
    value: Option<&Value>,
    line: usize,
) -> Result<Option<String>, BulkParseError> {
    match value {
        Some(Value::Null) | None => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.clone())),
        Some(_) => Err(BulkParseError::InvalidAction {
            line,
            reason: "version_type metadata must be a string",
        }),
    }
}

fn optional_string_field(
    value: Option<&Value>,
    line: usize,
    field: &'static str,
) -> Result<Option<String>, BulkParseError> {
    match value {
        Some(Value::String(value)) => {
            if value.is_empty() {
                return Err(BulkParseError::InvalidAction {
                    line,
                    reason: match field {
                        "_index" => "_index metadata must not be empty",
                        "_id" => "_id metadata must not be empty",
                        _ => "metadata field must not be empty",
                    },
                });
            }
            if field == "_index" && validate_index_name(value).is_err() {
                return Err(BulkParseError::InvalidAction {
                    line,
                    reason: "_index metadata must be a valid index name",
                });
            }
            Ok(Some(value.clone()))
        }
        Some(Value::Null) if field == "_id" => Ok(None),
        Some(_) => Err(BulkParseError::InvalidAction {
            line,
            reason: match field {
                "_index" => "_index metadata must be a string",
                "_id" => "_id metadata must be a string",
                _ => "metadata field must be a string",
            },
        }),
        None => Ok(None),
    }
}

fn parse_required_source<'a, I>(
    lines: &mut std::iter::Peekable<I>,
    action_line: usize,
    action: &'static str,
) -> Result<Value, BulkParseError>
where
    I: Iterator<Item = (usize, &'a str)>,
{
    let (source_line_index, source_line) = lines.next().ok_or(BulkParseError::MissingSource {
        line: action_line,
        action,
    })?;
    let line = source_line_index + 1;

    let source: Value =
        serde_json::from_str(source_line).map_err(|source| BulkParseError::InvalidSourceJson {
            line,
            action,
            source,
        })?;
    if !source.is_object() {
        return Err(BulkParseError::SourceNotObject { line, action });
    }

    Ok(source)
}
