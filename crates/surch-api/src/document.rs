use axum::{
    extract::{OriginalUri, Path, RawQuery, State},
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::index::validate_index_name;
use crate::{
    state::{
        AppState, ConditionalWrite, DocumentRevision, DocumentUpdate, DocumentWriteError,
        DocumentWriteOperation, DocumentWriteOutcome, DocumentWriteResult, PRIMARY_TERM,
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
            primary_term: PRIMARY_TERM,
        }
    }
}

pub async fn document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Index { id, body }, query)
}

/// `POST /{index}/_doc` lets the server assign the document ID.
pub async fn auto_id_document_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
    RawQuery(query): RawQuery,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::AutoId { body }, query)
}

pub async fn create_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Create { id, body }, query)
}

pub async fn update_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Update { id, body }, query)
}

pub async fn delete_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    document_write(state, target, WriteRequest::Delete { id }, query)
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

    /// Whether Elasticsearch 7 dispatches this route as `OpType.CREATE`
    /// (`_create`, and an auto-id `POST _doc`), the operations that have no
    /// existing document to compare a condition with.
    fn is_create(&self) -> bool {
        matches!(self, Self::AutoId { .. } | Self::Create { .. })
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

fn document_write(
    state: AppState,
    target: String,
    request: WriteRequest,
    query: Option<String>,
) -> Response {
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

    let condition = match parse_conditional_write(query.as_deref()) {
        Ok(condition) => condition,
        Err(error) => return error.into_response(),
    };
    // Elasticsearch rejects a compare-and-set that has no revision to
    // compare against: a `_create`/auto-id write would always start from a
    // missing document, and an upsert creates one (`IndexRequest.validate`,
    // `UpdateRequest.validate`).
    if condition.is_some() && request.is_create() {
        return validation_error(
            "create operations do not support compare and set. use index instead",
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
    if condition.is_some()
        && matches!(&operation, DocumentWriteOperation::Update { change, .. } if change.upsert.is_some())
    {
        return validation_error("upsert requests don't support `if_seq_no` and `if_primary_term`")
            .into_response();
    }

    match state
        .apply_conditional_document_writes(vec![(operation, condition)])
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
    let (error_type, status, reason) = error.es_error(index, id);
    let mut cause = json!({ "type": error_type, "reason": reason });
    cause["index"] = json!(index);
    cause["index_uuid"] = json!("_na_");
    match error {
        DocumentWriteError::IndexMissing => {
            cause["resource.type"] = json!("index_expression");
            cause["resource.id"] = json!(index);
        }
        _ => cause["shard"] = json!("0"),
    }
    let mut error = cause.clone();
    error["root_cause"] = json!([cause]);
    (
        StatusCode::from_u16(status).expect("a document write failure has a status"),
        Json(json!({ "error": error, "status": status })),
    )
        .into_response()
}

/// `if_seq_no` + `if_primary_term` of a write request, parsed from the raw
/// query string. Every other parameter a write route may carry (`refresh`,
/// `timeout`, `version`, ...) stays ignored, exactly as before: Surch does
/// not implement internal versioning, so the compare-and-set pair is the
/// only concurrency control a write route has to honour.
fn parse_conditional_write(
    query: Option<&str>,
) -> Result<Option<ConditionalWrite>, OpenSearchError> {
    let Some(query) = query else {
        return Ok(None);
    };
    let mut seq_no = None;
    let mut primary_term = None;
    for pair in query.split('&').filter(|pair| !pair.is_empty()) {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        match name {
            "if_seq_no" => seq_no = Some(parse_query_u64(name, value)?),
            "if_primary_term" => primary_term = Some(parse_query_u64(name, value)?),
            _ => {}
        }
    }
    match (seq_no, primary_term) {
        (None, None) => Ok(None),
        (Some(seq_no), Some(primary_term)) => Ok(Some(ConditionalWrite {
            seq_no,
            primary_term,
        })),
        (Some(_), None) => Err(validation_error("ifSeqNo is set, but primary term is [0]")),
        (None, Some(primary_term)) => Err(validation_error(&format!(
            "ifSeqNo is unassigned, but primary term is [{primary_term}]"
        ))),
    }
}

fn parse_query_u64(name: &str, value: &str) -> Result<u64, OpenSearchError> {
    value.parse().map_err(|_| {
        OpenSearchError::request(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            format!("Failed to parse int parameter [{name}] with value [{value}]"),
            None,
        )
    })
}

fn validation_error(reason: &str) -> OpenSearchError {
    OpenSearchError::request(
        StatusCode::BAD_REQUEST,
        "action_request_validation_exception",
        format!("Validation Failed: 1: {reason};"),
        None,
    )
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
