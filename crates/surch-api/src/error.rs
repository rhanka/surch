use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Serialize;
use serde_json::{json, Value};

/// Node id written in `failed_shards[*].node` (ES writes its random node
/// id there; the oracle normalises that field on both engines).
pub const NODE_ID: &str = "surch-node-0";

/// Reusable OpenSearch-compatible error response envelope.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OpenSearchError {
    pub error: OpenSearchErrorBody,
    pub status: u16,
}

impl From<surch_types::execution::CancelCause> for OpenSearchError {
    fn from(cause: surch_types::execution::CancelCause) -> Self {
        use surch_types::execution::CancelCause;
        let (code, kind) = match cause {
            CancelCause::ClientDisconnected => {
                (StatusCode::REQUEST_TIMEOUT, "task_cancelled_exception")
            }
            CancelCause::QueryTimeout => (StatusCode::GATEWAY_TIMEOUT, "timeout_exception"),
            // Elasticsearch has no such ceiling. The closest it answers is a
            // search past its `timeout` that may not return partial results:
            // `SearchTimeoutException`, 504 in 8.x (429 since 9.1). A partial
            // 200 would hide a truncated answer from a client that set no
            // `timeout`.
            CancelCause::ServerDeadline => {
                return Self::new(
                    StatusCode::GATEWAY_TIMEOUT,
                    "timeout_exception",
                    format!("{cause}, see [{}]", crate::search_executor::MAX_DURATION),
                );
            }
            // Type and status of the ES `request` circuit breaker.
            CancelCause::MemoryLimit => {
                return Self::request(
                    StatusCode::TOO_MANY_REQUESTS,
                    "circuit_breaking_exception",
                    format!(
                        "[request] Data too large: {cause}, see [{}]",
                        crate::search_executor::MEMORY_LIMIT
                    ),
                    None,
                );
            }
        };
        Self::new(code, kind, cause.to_string())
    }
}

impl OpenSearchError {
    pub(crate) fn search_rejected(limit: &str) -> Self {
        Self::request(
            StatusCode::TOO_MANY_REQUESTS,
            "es_rejected_execution_exception",
            format!("rejected execution on surch/search: {limit}"),
            None,
        )
    }

    pub(crate) fn internal_server_error() -> Self {
        Self::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "exception",
            "internal server error",
        )
    }

    /// Build an OpenSearch-compatible error envelope from public type/reason/status fields.
    pub fn new(
        status_code: StatusCode,
        error_type: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        Self {
            error: OpenSearchErrorBody {
                root_cause: None,
                error_type: error_type.into(),
                reason: reason.into(),
                details: None,
                fields: None,
            },
            status: status_code.as_u16(),
        }
    }

    /// ES 8.6.1 envelope of a query-phase failure on the single shard of
    /// `index` (`SearchPhaseExecutionException`, "all shards failed"):
    /// `root_cause`, `failed_shards[0].reason` and a two-level `caused_by`
    /// all carry the shard's cause, exactly as ES writes them, e.g. for a
    /// sort on a `text` field without fielddata.
    pub fn query_shard_failure(
        status_code: StatusCode,
        index: &str,
        cause_type: &str,
        cause_reason: &str,
    ) -> Self {
        let cause = json!({ "type": cause_type, "reason": cause_reason });
        Self {
            error: OpenSearchErrorBody {
                root_cause: Some(Box::new(json!([cause.clone()]))),
                error_type: "search_phase_execution_exception".to_owned(),
                reason: "all shards failed".to_owned(),
                details: Some(Box::new(OpenSearchErrorDetails {
                    phase: "query".to_owned(),
                    grouped: true,
                    failed_shards: json!([{
                        "shard": 0,
                        "index": index,
                        "node": NODE_ID,
                        "reason": cause.clone(),
                    }]),
                    caused_by: json!({
                        "type": cause_type,
                        "reason": cause_reason,
                        "caused_by": cause,
                    }),
                })),
                fields: None,
            },
            status: status_code.as_u16(),
        }
    }
}

impl OpenSearchError {
    /// ES 8.6.1 `ParsingException` with its token location: `line` and
    /// `col` follow `reason` in the error and in its `root_cause`.
    pub fn located(error_type: &str, reason: impl Into<String>, line: usize, col: usize) -> Self {
        let reason = reason.into();
        let mut fields = serde_json::Map::new();
        fields.insert("line".to_owned(), json!(line));
        fields.insert("col".to_owned(), json!(col));
        Self {
            error: OpenSearchErrorBody {
                root_cause: Some(Box::new(json!([{
                    "type": error_type,
                    "reason": reason,
                    "line": line,
                    "col": col,
                }]))),
                error_type: error_type.to_owned(),
                reason,
                details: None,
                fields: Some(Box::new(fields)),
            },
            status: StatusCode::BAD_REQUEST.as_u16(),
        }
    }

    /// ES 8.6.1 `range` bound that the `date` field format cannot parse
    /// (`DateFieldMapper.parseToLong`): a query-phase shard failure whose
    /// `parse_exception` wraps the `illegal_argument_exception`, itself
    /// caused by Java's `DateTimeParseException` when it is known.
    pub fn date_bound_failure(
        index: &str,
        text: &str,
        format: &str,
        cause: Option<String>,
    ) -> Self {
        let inner = format!("failed to parse date field [{text}] with format [{format}]");
        let reason = format!("{inner}: [{inner}]");
        let mut illegal = json!({ "type": "illegal_argument_exception", "reason": inner });
        if let Some(cause) = cause {
            illegal["caused_by"] = json!({ "type": "date_time_parse_exception", "reason": cause });
        }
        Self {
            error: OpenSearchErrorBody {
                root_cause: Some(Box::new(
                    json!([{ "type": "parse_exception", "reason": reason }]),
                )),
                error_type: "search_phase_execution_exception".to_owned(),
                reason: "all shards failed".to_owned(),
                details: Some(Box::new(OpenSearchErrorDetails {
                    phase: "query".to_owned(),
                    grouped: true,
                    failed_shards: json!([{
                        "shard": 0,
                        "index": index,
                        "node": NODE_ID,
                        "reason": {
                            "type": "parse_exception",
                            "reason": reason,
                            "caused_by": illegal,
                        },
                    }]),
                    caused_by: Value::Null,
                })),
                fields: None,
            },
            status: StatusCode::BAD_REQUEST.as_u16(),
        }
    }

    /// ES 8.6.1 `JavaDateMathParser.parseDateTime` on an empty `date` range
    /// bound: a bare `parse_exception` (`cannot parse empty date`), no cause,
    /// as the shard failure of `index`.
    pub fn empty_date_failure(index: &str) -> Self {
        let mut error = Self::date_bound_failure(index, "", "", None);
        let reason = "cannot parse empty date";
        if let Some(root) = error.error.root_cause.as_deref_mut() {
            *root = json!([{ "type": "parse_exception", "reason": reason }]);
        }
        if let Some(details) = error.error.details.as_deref_mut() {
            details.failed_shards[0]["reason"] =
                json!({ "type": "parse_exception", "reason": reason });
        }
        error
    }

    /// ES 8.6.1 envelope of a request-level exception: `root_cause` repeats
    /// `type` / `reason`, and an optional cause is written as `caused_by`
    /// (e.g. `illegal_argument_exception` for `size: -1`).
    pub fn request(
        status_code: StatusCode,
        error_type: &str,
        reason: impl Into<String>,
        caused_by: Option<(&str, String)>,
    ) -> Self {
        let reason = reason.into();
        let fields = caused_by.map(|(cause_type, cause_reason)| {
            let mut fields = serde_json::Map::new();
            fields.insert(
                "caused_by".to_owned(),
                json!({ "type": cause_type, "reason": cause_reason }),
            );
            Box::new(fields)
        });
        Self {
            error: OpenSearchErrorBody {
                root_cause: Some(Box::new(json!([{ "type": error_type, "reason": reason }]))),
                error_type: error_type.to_owned(),
                reason,
                details: None,
                fields,
            },
            status: status_code.as_u16(),
        }
    }

    /// Set the index of every `failed_shards` entry written without one
    /// (errors raised while parsing, before the target index is known).
    #[must_use]
    pub fn for_shard_index(mut self, index: &str) -> Self {
        if let Some(details) = self.error.details.as_mut() {
            if let Some(shards) = details.failed_shards.as_array_mut() {
                for shard in shards {
                    if shard.get("index").and_then(Value::as_str) == Some("") {
                        shard["index"] = json!(index);
                    }
                }
            }
        }
        self
    }

    /// ES 8.6.1 `IndexNotFoundException` (404): `root_cause` repeats the
    /// exception, both carrying `resource.type`, `resource.id`,
    /// `index_uuid` and `index` (es-oracle pass 6, `unknown_index_search`).
    pub fn index_not_found(index: &str) -> Self {
        let reason = format!("no such index [{index}]");
        let mut fields = serde_json::Map::new();
        fields.insert("resource.type".to_owned(), json!("index_or_alias"));
        fields.insert("resource.id".to_owned(), json!(index));
        fields.insert("index_uuid".to_owned(), json!("_na_"));
        fields.insert("index".to_owned(), json!(index));
        let mut cause = serde_json::Map::new();
        cause.insert("type".to_owned(), json!("index_not_found_exception"));
        cause.insert("reason".to_owned(), json!(reason));
        cause.extend(fields.clone());
        Self {
            error: OpenSearchErrorBody {
                root_cause: Some(Box::new(json!([Value::Object(cause)]))),
                error_type: "index_not_found_exception".to_owned(),
                reason,
                details: None,
                fields: Some(Box::new(fields)),
            },
            status: StatusCode::NOT_FOUND.as_u16(),
        }
    }
}

impl IntoResponse for OpenSearchError {
    fn into_response(self) -> Response {
        let status = StatusCode::from_u16(self.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        (status, Json(self)).into_response()
    }
}

/// Inner OpenSearch-compatible error object. Field order is ES's
/// (`ElasticsearchException.generateThrowableXContent`): `root_cause`,
/// `type`, `reason`, then the exception's own fields, then `caused_by`.
/// The optional fields are absent unless an ES-shaped constructor sets them.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OpenSearchErrorBody {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub root_cause: Option<Box<Value>>,
    #[serde(rename = "type")]
    pub error_type: String,
    pub reason: String,
    /// Boxed so the common two-field error stays small (`result_large_err`).
    #[serde(flatten)]
    pub details: Option<Box<OpenSearchErrorDetails>>,
    /// The exception's own metadata fields, in ES order (e.g. the
    /// `resource.*` / `index` fields of an `IndexNotFoundException`).
    #[serde(flatten)]
    pub fields: Option<Box<serde_json::Map<String, Value>>>,
}

/// Fields ES writes after `reason` for a search phase failure.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct OpenSearchErrorDetails {
    pub phase: String,
    pub grouped: bool,
    pub failed_shards: Value,
    /// Absent when ES writes none (a shard failure of the query phase
    /// raised while building the query, e.g. a date bound).
    #[serde(skip_serializing_if = "Value::is_null")]
    pub caused_by: Value,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_error_keeps_its_two_fields() {
        let error = OpenSearchError::new(StatusCode::BAD_REQUEST, "parsing_exception", "bad");
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            r#"{"error":{"type":"parsing_exception","reason":"bad"},"status":400}"#
        );
    }

    /// ES 8.6.1 body of a search on an unknown index (es-oracle pass 6).
    #[test]
    fn index_not_found_matches_es_envelope() {
        assert_eq!(
            serde_json::to_string(&OpenSearchError::index_not_found("nope")).unwrap(),
            concat!(
                r#"{"error":{"root_cause":[{"type":"index_not_found_exception","#,
                r#""reason":"no such index [nope]","resource.type":"index_or_alias","#,
                r#""resource.id":"nope","index_uuid":"_na_","index":"nope"}],"#,
                r#""type":"index_not_found_exception","reason":"no such index [nope]","#,
                r#""resource.type":"index_or_alias","resource.id":"nope","index_uuid":"_na_","#,
                r#""index":"nope"},"status":404}"#
            )
        );
    }

    /// Shape and key order of ES 8.6.1's answer to a sort on a `text` field
    /// (es-oracle run 46498178536, `sort_date_naissance_asc`), node id aside.
    #[test]
    fn query_shard_failure_matches_es_envelope() {
        let error = OpenSearchError::query_shard_failure(
            StatusCode::BAD_REQUEST,
            "deces",
            "illegal_argument_exception",
            "R",
        );
        assert_eq!(
            serde_json::to_string(&error).unwrap(),
            concat!(
                r#"{"error":{"root_cause":[{"type":"illegal_argument_exception","reason":"R"}],"#,
                r#""type":"search_phase_execution_exception","reason":"all shards failed","#,
                r#""phase":"query","grouped":true,"failed_shards":[{"shard":0,"index":"deces","#,
                r#""node":"surch-node-0","reason":{"type":"illegal_argument_exception","reason":"R"}}],"#,
                r#""caused_by":{"type":"illegal_argument_exception","reason":"R","#,
                r#""caused_by":{"type":"illegal_argument_exception","reason":"R"}}},"status":400}"#
            )
        );
    }
}
