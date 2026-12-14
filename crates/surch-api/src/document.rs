use axum::{
    extract::{OriginalUri, Path, State},
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::index::validate_index_name;
use crate::{
    state::{
        AppState, DocumentRevision, DocumentUpdate, DocumentWriteError, DocumentWriteOperation,
        DocumentWriteOutcome, DocumentWriteResult,
    },
    OpenSearchError,
};

/// Elasticsearch 7 document write response, shared with bulk items.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DocumentResponse {
    #[serde(rename = "_index")]
    pub index: String,
    #[serde(rename = "_type")]
    doc_type: &'static str,
    #[serde(rename = "_id")]
    pub id: String,
    #[serde(rename = "_version")]
    pub version: u64,
    pub result: DocumentWriteOutcome,
    #[serde(rename = "_shards")]
    pub shards: DocumentShards,
    #[serde(rename = "_seq_no")]
    pub seq_no: u64,
    #[serde(rename = "_primary_term")]
    pub primary_term: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DocumentShards {
    pub total: u8,
    pub successful: u8,
    pub failed: u8,
}

impl DocumentResponse {
    pub(crate) fn new(
        index: String,
        id: String,
        result: DocumentWriteOutcome,
        revision: DocumentRevision,
    ) -> Self {
        let written = u8::from(result != DocumentWriteOutcome::Noop);
        Self {
            index,
            doc_type: "_doc",
            id,
            version: revision.version,
            result,
            shards: DocumentShards {
                total: written,
                successful: written,
                failed: 0,
            },
            seq_no: revision.seq_no,
            primary_term: 1,
        }
    }
}

pub async fn document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Index { id, body })
}

/// `POST /{index}/_doc` lets the server assign the document ID.
pub async fn auto_id_document_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::AutoId { body })
}

pub async fn create_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Create { id, body })
}

pub async fn update_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Update { id, body })
}

pub async fn delete_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
) -> Response {
    document_write(state, target, WriteRequest::Delete { id })
}

pub async fn document_without_id_method_not_allowed(
    method: Method,
    OriginalUri(uri): OriginalUri,
) -> impl IntoResponse {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(header::ALLOW, "POST")],
        Json(json!({
            "error": format!("Incorrect HTTP method for uri [{uri}] and method [{method}], allowed: [POST]"),
            "status": 405,
        })),
    )
}

enum WriteRequest {
    AutoId { body: String },
    Index { id: String, body: String },
    Create { id: String, body: String },
    Update { id: String, body: String },
    Delete { id: String },
}

impl WriteRequest {
    fn id(&self) -> Option<&str> {
        match self {
            Self::AutoId { .. } => None,
            Self::Index { id, .. }
            | Self::Create { id, .. }
            | Self::Update { id, .. }
            | Self::Delete { id } => Some(id),
        }
    }

    fn into_operation(self, index: String) -> Result<DocumentWriteOperation, OpenSearchError> {
        Ok(match self {
            Self::AutoId { body } => DocumentWriteOperation::CreateWithGeneratedId {
                index,
                source: parse_document_source(&body)?,
            },
            Self::Index { id, body } => DocumentWriteOperation::Index {
                index,
                id,
                source: parse_document_source(&body)?,
            },
            Self::Create { id, body } => DocumentWriteOperation::Create {
                index,
                id,
                source: parse_document_source(&body)?,
            },
            Self::Update { id, body } => {
                let change =
                    parse_document_update(parse_document_source(&body)?).map_err(|reason| {
                        OpenSearchError::request(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            reason,
                            None,
                        )
                    })?;
                DocumentWriteOperation::Update { index, id, change }
            }
            Self::Delete { id } => DocumentWriteOperation::Delete { index, id },
        })
    }
}

fn document_write(state: AppState, target: String, request: WriteRequest) -> Response {
    if let Err(error) = validate_index_name(&target) {
        return error.into_response();
    }

    if request.id().is_some_and(|id| id.trim().is_empty()) {
        return OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "document id must not be empty",
        )
        .into_response();
    }

    let index = match state.resolve_write_target(&target) {
        Ok(index) => index,
        Err(reason) => {
            return OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "illegal_argument_exception",
                reason,
            )
            .into_response();
        }
    };

    let operation = match request.into_operation(index) {
        Ok(operation) => operation,
        Err(error) => return error.into_response(),
    };

    match state
        .apply_document_writes(vec![operation])
        .pop()
        .expect("one result for one write")
    {
        DocumentWriteResult::Applied {
            index,
            id,
            outcome,
            revision,
        } => {
            if matches!(
                outcome,
                DocumentWriteOutcome::Created
                    | DocumentWriteOutcome::Updated
                    | DocumentWriteOutcome::Deleted
            ) {
                crate::stats::refresh_memory_gauges(&state, &index);
            }
            let status =
                StatusCode::from_u16(outcome.status()).expect("valid document write status");
            let document = DocumentResponse::new(index, id, outcome, revision);
            if status == StatusCode::CREATED {
                // Elasticsearch answers a created document with the URI a
                // client reads it back from.
                let location = format!(
                    "/{}/_doc/{}",
                    encode_path_segment(&document.index),
                    encode_path_segment(&document.id)
                );
                (status, [(header::LOCATION, location)], Json(document)).into_response()
            } else {
                (status, Json(document)).into_response()
            }
        }
        DocumentWriteResult::Failed { index, id, error } => {
            document_write_error(&index, &id, error)
        }
    }
}

fn document_write_error(index: &str, id: &str, error: DocumentWriteError) -> Response {
    let (status, mut cause) = match error {
        DocumentWriteError::IndexMissing => (
            StatusCode::NOT_FOUND,
            json!({
                "type": "index_not_found_exception", "reason": format!("no such index [{index}]"),
                "resource.type": "index_expression", "resource.id": index,
            }),
        ),
        DocumentWriteError::DocumentMissing => (
            StatusCode::NOT_FOUND,
            json!({
                "type": "document_missing_exception", "reason": format!("[_doc][{id}]: document missing"), "shard": "0",
            }),
        ),
        DocumentWriteError::VersionConflict { version } => (
            StatusCode::CONFLICT,
            json!({
                "type": "version_conflict_engine_exception",
                "reason": format!("[{id}]: version conflict, document already exists (current version [{version}])"),
                "shard": "0",
            }),
        ),
    };
    cause["index"] = json!(index);
    cause["index_uuid"] = json!("_na_");
    let mut error = cause.clone();
    error["root_cause"] = json!([cause]);
    (
        status,
        Json(json!({ "error": error, "status": status.as_u16() })),
    )
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    doc: Option<serde_json::Map<String, Value>>,
    upsert: Option<serde_json::Map<String, Value>>,
    detect_noop: Option<bool>,
    #[serde(default)]
    doc_as_upsert: bool,
}

pub(crate) fn parse_document_update(source: Value) -> Result<DocumentUpdate, String> {
    let UpdateBody {
        doc,
        mut upsert,
        detect_noop,
        doc_as_upsert,
    } = serde_json::from_value(source).map_err(|error| error.to_string())?;
    let doc = doc.ok_or_else(|| "an update requires a doc".to_owned())?;
    if doc_as_upsert {
        upsert = Some(doc.clone());
    }
    Ok(DocumentUpdate {
        doc,
        upsert,
        detect_noop: detect_noop.unwrap_or(true),
    })
}

/// `GET /{index}/_doc/{id}` (ES get API). L6.2: the matchID restore Job
/// reads its marker document this way before deciding whether to restore;
/// without the route the marker always read as absent and every later
/// monthly restore was skipped.
pub async fn get_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&target) {
        return error.into_response();
    }
    let indices = state.resolve_index(&target);
    let index = match indices.as_slice() {
        [] => {
            return OpenSearchError::new(
                StatusCode::NOT_FOUND,
                "index_not_found_exception",
                format!("no such index [{target}]"),
            )
            .into_response()
        }
        [single] => single.clone(),
        _ => {
            return OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "illegal_argument_exception",
                format!(
                    "alias [{target}] has more than one index associated with it [{}], can't \
                     execute a single index op",
                    indices.join(", ")
                ),
            )
            .into_response()
        }
    };
    match state.get_document_with_revision(&index, &id) {
        Some((source, revision)) => (
            StatusCode::OK,
            Json(serde_json::json!({
                "_index": index,
                "_id": id,
                "_version": revision.version,
                "_seq_no": revision.seq_no,
                "_primary_term": 1,
                "found": true,
                "_source": source,
            })),
        )
            .into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({ "_index": index, "_id": id, "found": false })),
        )
            .into_response(),
    }
}

const HEX_DIGITS: [u8; 16] = *b"0123456789ABCDEF";

/// Percent-encode one URI path segment: every byte outside the unreserved
/// set is escaped. A path segment has no space encoding of its own, so a
/// `+` in an id stays `%2B` and a space becomes `%20`, and the `Location`
/// header points back at the document a client just wrote.
fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(byte));
            }
            _ => {
                encoded.push('%');
                encoded.push(char::from(HEX_DIGITS[usize::from(byte >> 4)]));
                encoded.push(char::from(HEX_DIGITS[usize::from(byte & 0x0f)]));
            }
        }
    }
    encoded
}

fn parse_document_source(body: &str) -> Result<Value, OpenSearchError> {
    if body.trim().is_empty() {
        return Err(OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "parse_exception",
            "request body is required",
            None,
        ));
    }
    let value: Value = serde_json::from_str(body).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            error.to_string(),
        )
    })?;

    if value.as_object().is_none() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "document source must be an object",
        ));
    }

    Ok(value)
}
