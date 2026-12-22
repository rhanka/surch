//! Elasticsearch 7 request-shape validation shared by the document write
//! routes and the `_bulk` items.
//!
//! Elasticsearch validates a write before any shard sees it
//! (`IndexRequest.validate`, `UpdateRequest.validate`,
//! `DeleteRequest.validate`) and `BulkRequest.validate` merges the errors of
//! every item into a single `ActionRequestValidationException`. A request
//! that fails validation answers HTTP 400 and changes nothing, which is why
//! the checks below run before a write is dispatched. Genuine revision
//! conflicts stay 409 and are decided by the shard, not here.

use axum::http::StatusCode;

use crate::state::{ConditionalWrite, DocumentUpdate};
use crate::OpenSearchError;

/// `SequenceNumbers.UNASSIGNED_SEQ_NO`: the value Elasticsearch reads when
/// `if_seq_no` is absent, from a query string or from `_bulk` metadata.
pub const UNASSIGNED_SEQ_NO: i64 = -2;

/// `SequenceNumbers.UNASSIGNED_PRIMARY_TERM`: the default of
/// `if_primary_term`, and "no primary term assigned" on a document.
pub const UNASSIGNED_PRIMARY_TERM: i64 = 0;

/// `DocWriteRequest.validateSeqNoBasedCASParams` on an `internal` version:
/// Surch keeps no request-visible version, so every write rejects the
/// parameter instead of silently ignoring a concurrency control the caller
/// believed in.
const INTERNAL_VERSIONING_REASON: &str = "internal versioning can not be used for optimistic \
                                          concurrency control. Please use `if_seq_no` and \
                                          `if_primary_term` instead";

/// `if_seq_no` + `if_primary_term` exactly as the request carried them,
/// defaulted to Elasticsearch's unassigned sentinels. A present but
/// unassigned value (`if_primary_term=0`, `if_seq_no=-2`) therefore reads
/// like an absent one before validation, and only a validated pair reaches
/// [`ConditionalWrite`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WriteCondition {
    pub if_seq_no: i64,
    pub if_primary_term: i64,
}

impl Default for WriteCondition {
    fn default() -> Self {
        Self {
            if_seq_no: UNASSIGNED_SEQ_NO,
            if_primary_term: UNASSIGNED_PRIMARY_TERM,
        }
    }
}

impl WriteCondition {
    /// Whether the request supplied either half: Elasticsearch treats the
    /// pair as a compare-and-set request as soon as one is assigned
    /// (`IndexRequest.validate`).
    pub fn is_set(self) -> bool {
        self.if_seq_no != UNASSIGNED_SEQ_NO || self.if_primary_term != UNASSIGNED_PRIMARY_TERM
    }

    /// The revision this write must replace, `None` for an unconditional
    /// write. Callers validate the pair first, so a set pair always carries
    /// both halves.
    pub fn required(self) -> Option<ConditionalWrite> {
        self.is_set().then_some(ConditionalWrite {
            seq_no: self.if_seq_no,
            primary_term: self.if_primary_term,
        })
    }

    /// Override the halves `later` assigns. An `_update` body is read after
    /// the query string (`RestUpdateAction` runs `fromXContent` last), so the
    /// body wins field by field.
    pub fn overridden_by(self, later: Self) -> Self {
        Self {
            if_seq_no: if later.if_seq_no == UNASSIGNED_SEQ_NO {
                self.if_seq_no
            } else {
                later.if_seq_no
            },
            if_primary_term: if later.if_primary_term == UNASSIGNED_PRIMARY_TERM {
                self.if_primary_term
            } else {
                later.if_primary_term
            },
        }
    }
}

/// The write parameters a request may carry, decoded from its query string
/// (every document route) or read from one `_bulk` item's action line.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WriteParameters {
    pub condition: WriteCondition,
    /// `version` as the signed long Elasticsearch reads, `None` when absent.
    pub version: Option<i64>,
    pub version_type: Option<String>,
    /// `retry_on_conflict` of an `_update`, 0 (Elasticsearch's default) when
    /// absent.
    pub retry_on_conflict: i64,
}

/// When a write is answered, relative to its visibility in searches. Neither
/// barrier makes it durable: `_refresh` does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RefreshParameter {
    /// `refresh=false`: at once.
    None,
    /// `refresh=true`: once it is published, which the request does.
    Immediate,
    /// `refresh=wait_for`: once something published it.
    WaitFor,
}

pub(crate) fn refresh_requested(query: Option<&str>) -> Result<RefreshParameter, OpenSearchError> {
    let mut refresh = RefreshParameter::None;
    for (name, value) in parse_query_parameters(query)? {
        if name == "refresh" {
            refresh = match value.as_str() {
                "" | "true" => RefreshParameter::Immediate,
                "wait_for" => RefreshParameter::WaitFor,
                "false" => RefreshParameter::None,
                _ => {
                    return Err(OpenSearchError::new(
                        StatusCode::BAD_REQUEST,
                        "illegal_argument_exception",
                        format!("Unknown value for refresh: [{value}]"),
                    ))
                }
            };
        }
    }
    Ok(refresh)
}

impl WriteParameters {
    pub fn from_query(query: Option<&str>) -> Result<Self, OpenSearchError> {
        let mut parameters = Self::default();
        for (name, value) in parse_query_parameters(query)? {
            match name.as_str() {
                "if_seq_no" => {
                    parameters.condition.if_seq_no = parse_long_parameter(&name, &value)?
                }
                "if_primary_term" => {
                    parameters.condition.if_primary_term = parse_long_parameter(&name, &value)?
                }
                "version" => parameters.version = Some(parse_long_parameter(&name, &value)?),
                "version_type" => parameters.version_type = Some(value),
                "retry_on_conflict" => {
                    parameters.retry_on_conflict = parse_int_parameter(&name, &value)?
                }
                _ => {}
            }
        }
        Ok(parameters)
    }
}

/// The request shape of one write, as far as validation distinguishes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteRequestKind {
    Index,
    /// `_create`, an auto-id `POST _doc`, and a `_bulk` `create` item (or an
    /// `index` item without an id, which Elasticsearch assigns an id to).
    Create,
    Delete,
    Update,
}

impl WriteRequestKind {
    fn requires_id(self) -> bool {
        matches!(self, Self::Delete | Self::Update)
    }
}

/// The request-level validation errors of one write, numbered in this order
/// by [`validation_message`]; empty when Elasticsearch would accept the
/// request shape and leave the outcome to the shard.
///
/// `has_id` is `false` only for a write Elasticsearch generates an id for,
/// `change` carries the parsed `_update` body of an update.
pub fn validation_errors(
    kind: WriteRequestKind,
    has_id: bool,
    parameters: &WriteParameters,
    change: Option<&DocumentUpdate>,
) -> Vec<String> {
    let mut errors = Vec::new();
    // `DeleteRequest.validate` / `UpdateRequest.validate`: an id is required
    // by both before anything else is looked at.
    if !has_id && kind.requires_id() {
        errors.push("id is missing".to_owned());
    }

    if kind == WriteRequestKind::Create {
        // `IndexRequest.validate` answers the create branch and returns
        // there, so a `_create` with a version reports that version problem
        // instead of a compare-and-set one.
        match (parameters.version, parameters.version_type.as_deref()) {
            (_, Some(version_type)) if version_type != "internal" => errors.push(
                "create operations only support internal versioning. use index instead".to_owned(),
            ),
            (Some(_), _) => errors.push(
                "create operations do not support explicit versions. use index instead".to_owned(),
            ),
            (None, _) if parameters.condition.is_set() => errors.push(
                "create operations do not support compare and set. use index instead".to_owned(),
            ),
            _ => {}
        }
        return errors;
    }

    errors.extend(version_errors(parameters));
    if parameters.condition.is_set() && parameters.version.is_some() {
        errors.push("compare and write operations can not use versioning".to_owned());
    }
    errors.extend(condition_errors(parameters.condition));

    if let (WriteRequestKind::Update, Some(change)) = (kind, change) {
        if parameters.condition.is_set() {
            if parameters.retry_on_conflict > 0 {
                errors.push("compare and write operations can not be retried".to_owned());
            }
            // `doc_as_upsert` and an explicit `upsert` are separate checks in
            // `UpdateRequest.validate`, hence the separate wording.
            if change.doc_as_upsert {
                errors.push("compare and write operations can not be used with upsert".to_owned());
            }
            if change.upsert.is_some() && !change.doc_as_upsert {
                errors.push(
                    "upsert requests don't support `if_seq_no` and `if_primary_term`".to_owned(),
                );
            }
        }
    }

    errors
}

/// `version` / `version_type` of a write. Surch implements neither external
/// nor internal versioning, so both are refused: a `_version` a client sends
/// must not turn into an unconditional write.
fn version_errors(parameters: &WriteParameters) -> Vec<String> {
    match parameters.version_type.as_deref() {
        // `internal` is the default version type, and the one Elasticsearch
        // itself refuses for optimistic concurrency control.
        None | Some("internal") => parameters
            .version
            .map(|_| INTERNAL_VERSIONING_REASON.to_owned())
            .into_iter()
            .collect(),
        Some(version_type) => vec![format!(
            "version_type [{version_type}] is not supported: surch keeps revisions with \
             `if_seq_no` and `if_primary_term` only"
        )],
    }
}

/// The `validateSeqNoBasedCASParams` pairing rules.
fn condition_errors(condition: WriteCondition) -> Vec<String> {
    let mut errors = Vec::new();
    if condition.if_seq_no != UNASSIGNED_SEQ_NO
        && condition.if_primary_term == UNASSIGNED_PRIMARY_TERM
    {
        errors.push("ifSeqNo is set, but primary term is [0]".to_owned());
    }
    if condition.if_primary_term != UNASSIGNED_PRIMARY_TERM
        && condition.if_seq_no == UNASSIGNED_SEQ_NO
    {
        errors.push(format!(
            "ifSeqNo is unassigned, but primary term is [{}]",
            condition.if_primary_term
        ));
    }
    errors
}

/// The `ActionRequestValidationException` reason of every error, in order:
/// `Validation Failed: 1: first;2: second;`, exactly as
/// `ValidationException#getMessage` writes it.
pub fn validation_message(errors: &[String]) -> String {
    let mut message = String::from("Validation Failed: ");
    for (position, error) in errors.iter().enumerate() {
        message.push_str(&format!("{}: {error};", position + 1));
    }
    message
}

/// 400 `action_request_validation_exception` carrying every error, the
/// response Elasticsearch gives a request whose shape it rejects.
pub fn validation_error(errors: &[String]) -> OpenSearchError {
    OpenSearchError::request(
        StatusCode::BAD_REQUEST,
        "action_request_validation_exception",
        validation_message(errors),
        None,
    )
}

/// Decode a raw query string into `(name, value)` pairs. Names and values
/// are percent-decoded before anything reads them: `if%5Fseq%5Fno` is the
/// `if_seq_no` an Elasticsearch client may send, and must not fall through
/// to an unconditional write.
pub fn parse_query_parameters(
    query: Option<&str>,
) -> Result<Vec<(String, String)>, OpenSearchError> {
    let Some(query) = query else {
        return Ok(Vec::new());
    };
    query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
            Ok((
                decode_query_component(name)?,
                decode_query_component(value)?,
            ))
        })
        .collect()
}

/// Decode one query string name or value the way the Elasticsearch REST
/// layer reads a URI: `%XX` escapes become bytes, `+` becomes a space
/// (`application/x-www-form-urlencoded`).
fn decode_query_component(raw: &str) -> Result<String, OpenSearchError> {
    if !raw.contains(['%', '+']) {
        return Ok(raw.to_owned());
    }
    let bytes = raw.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut position = 0;
    while let Some(&byte) = bytes.get(position) {
        match byte {
            b'+' => {
                decoded.push(b' ');
                position += 1;
            }
            b'%' => {
                let high = bytes.get(position + 1).and_then(|byte| hex_digit(*byte));
                let low = bytes.get(position + 2).and_then(|byte| hex_digit(*byte));
                let (Some(high), Some(low)) = (high, low) else {
                    return Err(undecodable_parameter(raw));
                };
                decoded.push((high << 4) | low);
                position += 3;
            }
            byte => {
                decoded.push(byte);
                position += 1;
            }
        }
    }
    String::from_utf8(decoded).map_err(|_| undecodable_parameter(raw))
}

fn hex_digit(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

fn undecodable_parameter(raw: &str) -> OpenSearchError {
    OpenSearchError::request(
        StatusCode::BAD_REQUEST,
        "illegal_argument_exception",
        format!("Failed to decode query parameter [{raw}]"),
        None,
    )
}

/// `RestRequest.paramAsLong`.
fn parse_long_parameter(name: &str, value: &str) -> Result<i64, OpenSearchError> {
    value
        .parse()
        .map_err(|_| unparsable_parameter("long", name, value))
}

/// `RestRequest.paramAsInt`.
fn parse_int_parameter(name: &str, value: &str) -> Result<i64, OpenSearchError> {
    value
        .parse::<i32>()
        .map(i64::from)
        .map_err(|_| unparsable_parameter("int", name, value))
}

fn unparsable_parameter(kind: &str, name: &str, value: &str) -> OpenSearchError {
    OpenSearchError::request(
        StatusCode::BAD_REQUEST,
        "illegal_argument_exception",
        format!("Failed to parse {kind} parameter [{name}] with value [{value}]"),
        None,
    )
}
