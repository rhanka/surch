use axum::{
    extract::{rejection::QueryRejection, Path, Query, State},
    http::StatusCode,
    response::IntoResponse,
    Json,
};
use serde::Serialize;
use serde_json::{json, Map, Value};
use std::collections::BTreeMap;

use surch_index::mapping::IndexMapping;

use crate::{
    state::{AppState, ForceMergeMode, RefreshError},
    OpenSearchError,
};

const INDEX_NAME_FORBIDDEN_CHARACTERS: [char; 14] = [
    ':', '"', '*', '+', '/', '\\', '|', '?', '#', '>', '<', ',', ' ', '\t',
];

/// MVP L2b: settings key holding the index creation date, as ES 8.6.1
/// `IndexMetadata.SETTING_CREATION_DATE` (`index.creation_date`, epoch
/// millis serialized as a string). Surch stores index settings without
/// the `index.` prefix and `GET /:index` wraps them under `index`.
pub(crate) const CREATION_DATE_SETTING: &str = "creation_date";

/// MVP L2b: stamp the creation date (now, epoch millis) into the settings
/// of an index being created, unless the settings already carry one (a
/// restored or migrated index keeps its original date, as ES restore
/// does).
pub(crate) fn stamp_creation_date(settings: &mut Value) {
    if creation_date_millis(settings).is_some() {
        return;
    }
    if !settings.is_object() {
        *settings = Value::Object(Map::new());
    }
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0);
    let target = match settings.get_mut("index") {
        Some(Value::Object(index)) => index,
        _ => settings.as_object_mut().expect("settings is an object"),
    };
    target.insert(
        CREATION_DATE_SETTING.to_owned(),
        Value::String(millis.to_string()),
    );
}

/// MVP L2b: the index creation date (epoch millis) recorded in `settings`
/// (`creation_date` or `index.creation_date`, string or number).
pub(crate) fn creation_date_millis(settings: &Value) -> Option<i64> {
    let value = settings
        .get(CREATION_DATE_SETTING)
        .or_else(|| settings.get("index")?.get(CREATION_DATE_SETTING))?;
    match value {
        Value::String(text) => text.trim().parse().ok(),
        Value::Number(number) => number.as_i64(),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct CreateIndexResponse {
    pub acknowledged: bool,
    pub shards_acknowledged: bool,
    pub index: String,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AcknowledgedResponse {
    pub acknowledged: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RefreshResponse {
    #[serde(rename = "_shards")]
    pub shards: RefreshShards,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RefreshShards {
    pub total: u64,
    pub successful: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct MappingsResponse {
    #[serde(rename = "mappings")]
    pub mappings: Value,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
struct IndexMappingsResponse {
    #[serde(flatten)]
    pub entries: BTreeMap<String, MappingsResponse>,
}

#[derive(Clone, Debug)]
struct CreateIndexRequest {
    pub mapping: IndexMapping,
    pub settings: Value,
    pub aliases: BTreeMap<String, Value>,
}

pub async fn create_index_handler(
    State(state): State<AppState>,
    Path(index): Path<String>,
    body: String,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&index) {
        return error.into_response();
    }

    let request = match parse_create_index_request(&body) {
        Ok(request) => request,
        Err(error) => return error.into_response(),
    };

    if state.index_exists(&index) {
        return OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "resource_already_exists_exception",
            format!("index [{index}] already exists"),
        )
        .into_response();
    }

    if let Err(error) = state.try_create_index(
        &index,
        Some(request.mapping),
        request.settings,
        request.aliases,
    ) {
        return OpenSearchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "index_creation_exception",
            error.to_string(),
        )
        .into_response();
    }

    (
        StatusCode::OK,
        Json(CreateIndexResponse {
            acknowledged: true,
            shards_acknowledged: true,
            index,
        }),
    )
        .into_response()
}

pub async fn index_metadata_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&target) {
        return error.into_response();
    }

    let indices = state.resolve_index(&target);
    if indices.is_empty() {
        return OpenSearchError::index_not_found(&target).into_response();
    };

    let mut entries = Map::new();
    for index in indices {
        if let Some(metadata) = state.index_metadata(&index) {
            let mut aliases = Map::new();
            for (alias, definition) in metadata.aliases {
                aliases.insert(alias, definition);
            }
            entries.insert(
                index,
                json!({
                    "aliases": aliases,
                    "mappings": metadata.mapping,
                    "settings": {
                        "index": metadata.settings
                    }
                }),
            );
        }
    }

    (StatusCode::OK, Json(Value::Object(entries))).into_response()
}

pub async fn delete_index_handler(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&index) {
        return error.into_response();
    }

    if !state.index_exists(&index) {
        return OpenSearchError::index_not_found(&index).into_response();
    }

    if let Err(error) = state.try_delete_index(&index) {
        return OpenSearchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "index_deletion_exception",
            error.to_string(),
        )
        .into_response();
    }

    (
        StatusCode::OK,
        Json(AcknowledgedResponse { acknowledged: true }),
    )
        .into_response()
}

pub async fn refresh_index_handler(
    State(state): State<AppState>,
    Path(index): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&index) {
        return error.into_response();
    }

    // It seals, waits for merges and writes files: not on an I/O thread.
    match tokio::task::spawn_blocking(move || state.refresh_index(&index)).await {
        Ok(Ok(())) => {}
        Ok(Err(error)) => {
            return OpenSearchError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "index_shard_exception",
                error.to_string(),
            )
            .into_response();
        }
        Err(error) => {
            tracing::error!(target: "surch_api", %error, "refresh task failed");
            return OpenSearchError::internal_server_error().into_response();
        }
    }

    (
        StatusCode::OK,
        Json(RefreshResponse {
            shards: RefreshShards {
                total: 1,
                successful: 1,
                failed: 0,
            },
        }),
    )
        .into_response()
}

fn force_merge_params(
    params: BTreeMap<String, String>,
) -> Result<(ForceMergeMode, bool), OpenSearchError> {
    let bad = |reason| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            reason,
        )
    };
    let mut max = -1;
    let mut expunge = false;
    let mut flush = true;
    for (name, value) in params {
        let parse_bool = || match value.as_str() {
            "" | "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(bad(format!(
                "failed to parse [{name}] with value [{value}] as a boolean"
            ))),
        };
        match name.as_str() {
            "max_num_segments" => {
                max = value.parse::<i32>().map_err(|_| {
                    bad(format!(
                        "failed to parse [max_num_segments] with value [{value}] as an integer"
                    ))
                })?;
            }
            "only_expunge_deletes" => expunge = parse_bool()?,
            "flush" => flush = parse_bool()?,
            "wait_for_completion" => {
                if !parse_bool()? {
                    return Err(bad("wait_for_completion=false is unsupported".to_owned()));
                }
            }
            _ => return Err(bad(format!("unknown parameter [{name}]"))),
        }
    }
    if expunge && max != -1 {
        return Err(bad(
            "cannot set only_expunge_deletes and max_num_segments at the same time".to_owned(),
        ));
    }
    if max > 1 {
        return Err(bad("max_num_segments must be at most 1".to_owned()));
    }
    let mode = if expunge {
        ForceMergeMode::ExpungeDeletes
    } else if max == 1 {
        ForceMergeMode::OneSegment
    } else {
        ForceMergeMode::Policy
    };
    Ok((mode, flush))
}

pub async fn force_merge_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
    query: Result<Query<BTreeMap<String, String>>, QueryRejection>,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&target) {
        return error.into_response();
    }
    let params = match query {
        Ok(Query(params)) => params,
        Err(error) => {
            return OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "illegal_argument_exception",
                error.to_string(),
            )
            .into_response()
        }
    };
    let (mode, flush) = match force_merge_params(params) {
        Ok(params) => params,
        Err(error) => return error.into_response(),
    };
    let indices = state.resolve_index(&target);
    if indices.is_empty() {
        return OpenSearchError::index_not_found(&target).into_response();
    }
    let total = indices.len() as u64;
    match tokio::task::spawn_blocking(move || {
        for index in indices {
            state.force_merge(&index, mode)?;
            if flush {
                state.refresh_index(&index)?;
            } else {
                crate::stats::refresh_memory_gauges(&state, &index);
            }
        }
        Ok::<_, RefreshError>(())
    })
    .await
    {
        Ok(Ok(())) => Json(RefreshResponse {
            shards: RefreshShards {
                total,
                successful: total,
                failed: 0,
            },
        })
        .into_response(),
        Ok(Err(error @ RefreshError::UnmergeableBase)) => OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            error.to_string(),
        )
        .into_response(),
        Ok(Err(error)) => OpenSearchError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "index_shard_exception",
            error.to_string(),
        )
        .into_response(),
        Err(error) => {
            tracing::error!(target: "surch_api", %error, "force merge task failed");
            OpenSearchError::internal_server_error().into_response()
        }
    }
}

pub async fn mapping_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&target) {
        return error.into_response();
    }

    let indices = state.resolve_index(&target);
    if indices.is_empty() {
        return OpenSearchError::index_not_found(&target).into_response();
    }

    let mut entries = BTreeMap::new();
    for index in indices {
        if let Some(mapping) = state.mapping(&index) {
            entries.insert(index, MappingsResponse { mappings: mapping });
        }
    }
    (StatusCode::OK, Json(IndexMappingsResponse { entries })).into_response()
}

pub async fn put_mapping_handler(
    State(state): State<AppState>,
    Path(target): Path<String>,
    body: String,
) -> impl IntoResponse {
    if let Err(error) = validate_index_name(&target) {
        return error.into_response();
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
    if !state.index_exists(&index) {
        return OpenSearchError::index_not_found(&index).into_response();
    }

    let properties = match parse_put_mapping_request(&body) {
        Ok(value) => value,
        Err(error) => return error.into_response(),
    };
    let mapping = match IndexMapping::from_properties_value(&properties) {
        Ok(mapping) => mapping,
        Err(error) => {
            return OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "mapper_parsing_exception",
                error.to_string(),
            )
            .into_response();
        }
    };

    let fields: Vec<_> = mapping
        .fields()
        .map(|(field, mapping)| (field.to_owned(), mapping.clone()))
        .collect();
    if let Err(reason) = state.merge_field_mappings(&index, &fields) {
        return OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "illegal_argument_exception",
            reason,
        )
        .into_response();
    }

    (
        StatusCode::OK,
        Json(AcknowledgedResponse { acknowledged: true }),
    )
        .into_response()
}

fn parse_put_mapping_request(body: &str) -> Result<Value, OpenSearchError> {
    if body.trim().is_empty() {
        return Ok(json!({}));
    }
    let value: Value = serde_json::from_str(body).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            error.to_string(),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "_mapping request body must be an object",
        )
    })?;
    if let Some(properties) = object.get("properties") {
        parse_properties_object(Some(properties), "properties")
    } else {
        // Allow the request body to be the properties map directly.
        Ok(Value::Object(object.clone()))
    }
}

pub async fn mappings_handler(State(state): State<AppState>) -> impl IntoResponse {
    let mappings = state.all_mappings();
    if mappings.is_empty() {
        return (StatusCode::OK, Json(json!({}))).into_response();
    }

    let entries = mappings
        .into_iter()
        .map(|(index, mapping)| (index, MappingsResponse { mappings: mapping }))
        .collect();

    (StatusCode::OK, Json(IndexMappingsResponse { entries })).into_response()
}

fn parse_create_index_request(body: &str) -> Result<CreateIndexRequest, OpenSearchError> {
    if body.trim().is_empty() {
        return Ok(CreateIndexRequest {
            mapping: IndexMapping::default(),
            settings: json!({}),
            aliases: BTreeMap::new(),
        });
    }

    let value: Value = serde_json::from_str(body).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            error.to_string(),
        )
    })?;
    let object = value.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "index request body must be an object",
        )
    })?;

    for key in object.keys() {
        if !matches!(key.as_str(), "settings" | "mappings" | "aliases") {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("create index body contains unsupported field `{key}`"),
            ));
        }
    }

    let settings = parse_create_index_settings(object.get("settings"))?;
    crate::index_settings::validate_refresh_interval(&settings)?;
    let aliases = parse_create_index_aliases(object.get("aliases"))?;

    let mapping = match object.get("mappings") {
        Some(Value::Object(mappings)) => {
            if let Some(properties) = mappings.get("properties") {
                parse_properties_object(Some(properties), "mappings.properties")?
            } else if matches!(mappings.get("_doc"), Some(Value::Object(_doc_mapping))) {
                parse_properties_object(
                    mappings
                        .get("_doc")
                        .and_then(|doc_mapping| doc_mapping.get("properties")),
                    "mappings._doc.properties",
                )?
            } else if mappings.is_empty() {
                json!({})
            } else {
                return Err(OpenSearchError::new(
                    StatusCode::BAD_REQUEST,
                    "parsing_exception",
                    "index request `mappings` body is invalid",
                ));
            }
        }
        Some(_) => {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "index request `mappings` must be an object",
            ));
        }
        None => json!({}),
    };
    let mut mapping = IndexMapping::from_properties_value(&mapping).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "mapper_parsing_exception",
            error.to_string(),
        )
    })?;

    // A1/A13: capture the `settings.analysis` block (edge_ngram tokenizers,
    // user-defined analyzers/normalizers) onto the stored mapping so custom
    // analyzers resolve at index + query time. Absent/empty analysis yields
    // the default (no-op) settings.
    let analysis = IndexMapping::from_index_settings_value(&settings).map_err(|error| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "mapper_parsing_exception",
            error.to_string(),
        )
    })?;
    mapping.set_analysis(analysis);

    Ok(CreateIndexRequest {
        mapping,
        settings,
        aliases,
    })
}

fn parse_create_index_settings(settings: Option<&Value>) -> Result<Value, OpenSearchError> {
    let Some(settings) = settings else {
        return Ok(json!({}));
    };
    if !settings.is_object() {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "index request `settings` must be an object",
        ));
    }
    Ok(settings.clone())
}

fn parse_create_index_aliases(
    aliases: Option<&Value>,
) -> Result<BTreeMap<String, Value>, OpenSearchError> {
    let Some(aliases) = aliases else {
        return Ok(BTreeMap::new());
    };
    let aliases = aliases.as_object().ok_or_else(|| {
        OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "index request `aliases` must be an object",
        )
    })?;

    let mut definitions = BTreeMap::new();
    for (alias, body) in aliases {
        if alias.trim().is_empty() {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                "index request `aliases` names must not be empty",
            ));
        }
        if !body.is_object() {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("index request `aliases.{alias}` must be an object"),
            ));
        }
        definitions.insert(alias.clone(), body.clone());
    }
    Ok(definitions)
}

fn parse_properties_object(
    properties: Option<&Value>,
    context: &str,
) -> Result<Value, OpenSearchError> {
    if let Some(properties) = properties {
        if !properties.is_object() {
            return Err(OpenSearchError::new(
                StatusCode::BAD_REQUEST,
                "parsing_exception",
                format!("{context} must be an object"),
            ));
        }

        return Ok(properties.clone());
    }

    Ok(json!({}))
}

pub fn validate_index_name(index: &str) -> Result<(), OpenSearchError> {
    let trimmed = index.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('_')
        || trimmed.starts_with('-')
        || trimmed.contains(',')
        || trimmed
            .chars()
            .any(|character| INDEX_NAME_FORBIDDEN_CHARACTERS.contains(&character))
        || trimmed
            .chars()
            .any(|character| character.is_ascii_uppercase())
    {
        return Err(OpenSearchError::new(
            StatusCode::BAD_REQUEST,
            "parsing_exception",
            "invalid index name",
        ));
    }

    Ok(())
}
