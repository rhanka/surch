use axum::{
    extract::{OriginalUri, Path, RawQuery, State},
    http::{header, Method, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::index::validate_index_name;
use crate::write_validation::{
    validation_error, validation_errors, RefreshParameter, WriteCondition, WriteParameters,
    WriteRequestKind, UNASSIGNED_PRIMARY_TERM, UNASSIGNED_SEQ_NO,
};
use crate::{
    state::{
        AppState, AwaitedWrites, ConditionalWrite, DocumentRevision, DocumentUpdate,
        DocumentWriteError, DocumentWriteOperation, DocumentWriteOutcome, DocumentWriteResult,
        PRIMARY_TERM,
    },
    OpenSearchError,
};

/// Elasticsearch 7 document write response, shared with bulk items.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct DocumentResponse {
    #[serde(rename = "_index")]
    pub index: String,
    #[serde(rename = "_type", skip_serializing_if = "Option::is_none")]
    doc_type: Option<&'static str>,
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
        doc_type: Option<&'static str>,
    ) -> Self {
        let written = u8::from(result != DocumentWriteOutcome::Noop);
        Self {
            index,
            doc_type,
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
    document_write(state, target, WriteRequest::Index { id, body }, query).await
}

/// `POST /{index}/_doc` lets the server assign the document ID.
pub async fn auto_id_document_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
    RawQuery(query): RawQuery,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::AutoId { body }, query).await
}

pub async fn create_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Create { id, body }, query).await
}

pub async fn update_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
    body: String,
) -> Response {
    document_write(state, target, WriteRequest::Update { id, body }, query).await
}

pub async fn delete_document_handler(
    State(state): State<AppState>,
    Path((target, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    document_write(state, target, WriteRequest::Delete { id }, query).await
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

    /// The request shape Elasticsearch validates: `_create` and an auto-id
    /// `POST _doc` are dispatched as `OpType.CREATE`, so they have no
    /// document to compare a condition with.
    fn kind(&self) -> WriteRequestKind {
        match self {
            Self::AutoId { .. } | Self::Create { .. } => WriteRequestKind::Create,
            Self::Index { .. } => WriteRequestKind::Index,
            Self::Update { .. } => WriteRequestKind::Update,
            Self::Delete { .. } => WriteRequestKind::Delete,
        }
    }

    /// Parse the body into the write it dispatches, with the compare-and-set
    /// pair an `_update` body may carry on its own.
    fn into_operation(
        self,
        index: String,
    ) -> Result<(DocumentWriteOperation, WriteCondition), OpenSearchError> {
        Ok(match self {
            Self::AutoId { body } => (
                DocumentWriteOperation::CreateWithGeneratedId {
                    index,
                    source: parse_document_source(&body)?,
                },
                WriteCondition::default(),
            ),
            Self::Index { id, body } => (
                DocumentWriteOperation::Index {
                    index,
                    id,
                    source: parse_document_source(&body)?,
                },
                WriteCondition::default(),
            ),
            Self::Create { id, body } => (
                DocumentWriteOperation::Create {
                    index,
                    id,
                    source: parse_document_source(&body)?,
                },
                WriteCondition::default(),
            ),
            Self::Update { id, body } => {
                let (change, condition) = parse_document_update(parse_document_source(&body)?)
                    .map_err(|reason| {
                        OpenSearchError::request(
                            StatusCode::BAD_REQUEST,
                            "parsing_exception",
                            reason,
                            None,
                        )
                    })?;
                (
                    DocumentWriteOperation::Update { index, id, change },
                    condition,
                )
            }
            Self::Delete { id } => (
                DocumentWriteOperation::Delete { index, id },
                WriteCondition::default(),
            ),
        })
    }
}

/// Writes run on Tokio's blocking pool, like `_bulk`: one may wait for the
/// sequencer of its index, or for a refresh.
async fn document_write(
    state: AppState,
    target: String,
    request: WriteRequest,
    query: Option<String>,
) -> Response {
    let writer = state.clone();
    let write = move || {
        let mut awaited = None;
        let response = apply_document_write(&writer, target, request, query, &mut awaited);
        (response, awaited)
    };
    match tokio::task::spawn_blocking(write).await {
        Ok((response, awaited)) => {
            if let Some(writes) = awaited {
                state.wait_published(writes).await;
            }
            response
        }
        Err(error) => {
            tracing::error!(target: "surch_api", %error, "document write task failed");
            OpenSearchError::internal_server_error().into_response()
        }
    }
}

/// `awaited` receives the write if the answer has to wait until it is published.
fn apply_document_write(
    state: &AppState,
    target: String,
    request: WriteRequest,
    query: Option<String>,
    awaited: &mut Option<AwaitedWrites>,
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

    let refresh = match crate::write_validation::refresh_requested(query.as_deref()) {
        Ok(refresh) => refresh,
        Err(error) => return error.into_response(),
    };
    let mut parameters = match WriteParameters::from_query(query.as_deref()) {
        Ok(parameters) => parameters,
        Err(error) => return error.into_response(),
    };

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

    let kind = request.kind();
    let has_id = request.id().is_some();
    let (operation, body_condition) = match request.into_operation(index) {
        Ok(parsed) => parsed,
        Err(error) => return error.into_response(),
    };
    // An `_update` body may carry the compare-and-set pair too; Elasticsearch
    // reads it after the query string, so the body wins field by field.
    parameters.condition = parameters.condition.overridden_by(body_condition);

    // Elasticsearch validates the request shape before anything is written
    // (`IndexRequest.validate`, `UpdateRequest.validate`,
    // `DeleteRequest.validate`): a compare-and-set a route cannot honour, a
    // version Surch does not implement, or an id the action needs answer 400
    // and leave the index untouched.
    let change = match &operation {
        DocumentWriteOperation::Update { change, .. } => Some(change),
        _ => None,
    };
    let errors = validation_errors(kind, has_id, &parameters, change);
    if !errors.is_empty() {
        return validation_error(&errors).into_response();
    }
    let condition: Option<ConditionalWrite> = parameters.condition.required();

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
            match refresh {
                RefreshParameter::None => {}
                RefreshParameter::Immediate => state.publish_now(&index),
                RefreshParameter::WaitFor => *awaited = state.awaited_writes(&index),
            }
            if matches!(
                outcome,
                DocumentWriteOutcome::Created
                    | DocumentWriteOutcome::Updated
                    | DocumentWriteOutcome::Deleted
            ) {
                crate::stats::refresh_memory_gauges(state, &index);
            }
            let status =
                StatusCode::from_u16(outcome.status()).expect("valid document write status");
            let document =
                DocumentResponse::new(index, id, outcome, revision, state.document_type());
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

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct UpdateBody {
    doc: Option<serde_json::Map<String, Value>>,
    upsert: Option<serde_json::Map<String, Value>>,
    detect_noop: Option<bool>,
    #[serde(default)]
    doc_as_upsert: bool,
    /// Elasticsearch 7 also reads the compare-and-set pair from an `_update`
    /// body (`UpdateRequest.PARSER` declares both fields), after the query
    /// string the route already parsed.
    if_seq_no: Option<i64>,
    if_primary_term: Option<i64>,
}

/// Parse one `_update` body into the change to apply and the compare-and-set
/// pair it carried itself (`UpdateRequest.fromXContent`).
pub(crate) fn parse_document_update(
    source: Value,
) -> Result<(DocumentUpdate, WriteCondition), String> {
    let UpdateBody {
        doc,
        mut upsert,
        detect_noop,
        doc_as_upsert,
        if_seq_no,
        if_primary_term,
    } = serde_json::from_value(source).map_err(|error| error.to_string())?;
    let doc = doc.ok_or_else(|| "an update requires a doc".to_owned())?;
    if doc_as_upsert {
        // `doc_as_upsert` is the upsert document, but the flag stays needed:
        // `UpdateRequest.validate` words its rejection differently from an
        // explicit `upsert`.
        upsert = Some(doc.clone());
    }
    Ok((
        DocumentUpdate {
            doc,
            upsert,
            doc_as_upsert,
            detect_noop: detect_noop.unwrap_or(true),
        },
        WriteCondition {
            if_seq_no: if_seq_no.unwrap_or(UNASSIGNED_SEQ_NO),
            if_primary_term: if_primary_term.unwrap_or(UNASSIGNED_PRIMARY_TERM),
        },
    ))
}

/// ES 7 GetResult writes _type on found and missing documents alike.
pub(crate) fn get_metadata(state: &AppState, index: &str, id: &str) -> Value {
    let mut doc = json!({ "_index": index });
    if let Some(ty) = state.document_type() {
        doc["_type"] = json!(ty);
    }
    doc["_id"] = json!(id);
    doc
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
    let mut doc = get_metadata(&state, &index, &id);
    let Some((source, revision)) = state.get_document_with_revision(&index, &id) else {
        doc["found"] = Value::Bool(false);
        return (StatusCode::NOT_FOUND, Json(doc)).into_response();
    };
    doc["_version"] = revision.version.into();
    doc["_seq_no"] = revision.seq_no.into();
    doc["_primary_term"] = PRIMARY_TERM.into();
    doc["found"] = Value::Bool(true);
    doc["_source"] = source;
    Json(doc).into_response()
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
