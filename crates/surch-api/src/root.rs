use axum::Json;
use serde::Serialize;

/// OpenSearch wire-compatibility version Surch emulates. Bump when the
/// emulated wire contract changes; never derived from `CARGO_PKG_VERSION`.
pub const OPENSEARCH_COMPAT_VERSION: &str = "2.17.1";

/// Elasticsearch wire-compatibility version Surch advertises when
/// `SURCH_ELASTIC_PRODUCT_COMPAT` is enabled. Matches the ES version used by
/// matchID production and by `es-oracle`.
pub const ELASTICSEARCH_COMPAT_VERSION: &str = "8.6.1";

const ELASTICSEARCH_LUCENE_VERSION: &str = "9.4.2";
const ELASTICSEARCH_MIN_WIRE_COMPAT_VERSION: &str = "7.17.0";
const ELASTICSEARCH_MIN_INDEX_COMPAT_VERSION: &str = "7.0.0";

const NODE_NAME: &str = "surch-node-0";
const CLUSTER_NAME: &str = "surch-cluster";
const CLUSTER_UUID: &str = "00000000-0000-0000-0000-000000000000";

/// Deterministic root response for OpenSearch (default) and Elasticsearch
/// product-compat modes.
///
/// Convention (mirrors Quickwit's `quickwit_version` + `elasticsearch_version`
/// split): `version.number` carries the wire-compat version that clients check
/// against, while `surch_version` exposes the Surch binary version
/// (`CARGO_PKG_VERSION`) for operators.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RootResponse {
    pub name: &'static str,
    pub cluster_name: &'static str,
    pub cluster_uuid: &'static str,
    pub version: RootVersion,
    pub surch_version: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub opensearch_compat_version: Option<&'static str>,
    pub tagline: &'static str,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct RootVersion {
    pub number: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub distribution: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_flavor: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_type: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub build_snapshot: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lucene_version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_wire_compatibility_version: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub minimum_index_compatibility_version: Option<&'static str>,
}

/// Axum handler for `GET /`.
///
/// This 6f21b85-based bench branch has no `AppState.elastic_product_compat`
/// field: the mode comes from `SURCH_ELASTIC_PRODUCT_COMPAT` via
/// [`crate::elastic_product_compat_enabled`], read once per process (same
/// `OnceLock` the `x-elastic-product` header middleware uses), so the root
/// identity and the product header can never disagree.
pub async fn root_handler() -> Json<RootResponse> {
    Json(root_response_for(crate::elastic_product_compat_enabled()))
}

/// Build a deterministic bootstrap response compatible with OpenSearch clients.
pub fn root_response() -> RootResponse {
    root_response_for(false)
}

/// Build a deterministic root response for the given product-compat mode.
pub fn root_response_for(elastic_product_compat: bool) -> RootResponse {
    if elastic_product_compat {
        RootResponse {
            name: NODE_NAME,
            cluster_name: CLUSTER_NAME,
            cluster_uuid: CLUSTER_UUID,
            version: RootVersion {
                number: ELASTICSEARCH_COMPAT_VERSION,
                distribution: None,
                build_flavor: Some("default"),
                build_type: Some("docker"),
                build_snapshot: Some(false),
                lucene_version: Some(ELASTICSEARCH_LUCENE_VERSION),
                minimum_wire_compatibility_version: Some(ELASTICSEARCH_MIN_WIRE_COMPAT_VERSION),
                minimum_index_compatibility_version: Some(ELASTICSEARCH_MIN_INDEX_COMPAT_VERSION),
            },
            surch_version: env!("CARGO_PKG_VERSION"),
            opensearch_compat_version: None,
            tagline: "You Know, for Search",
        }
    } else {
        RootResponse {
            name: NODE_NAME,
            cluster_name: CLUSTER_NAME,
            cluster_uuid: CLUSTER_UUID,
            version: RootVersion {
                number: OPENSEARCH_COMPAT_VERSION,
                distribution: Some("opensearch"),
                build_flavor: None,
                build_type: None,
                build_snapshot: None,
                lucene_version: None,
                minimum_wire_compatibility_version: None,
                minimum_index_compatibility_version: None,
            },
            surch_version: env!("CARGO_PKG_VERSION"),
            opensearch_compat_version: Some(OPENSEARCH_COMPAT_VERSION),
            tagline: "The OpenSearch Project: https://opensearch.org/",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_root_response_matches_opensearch_identity_byte_for_byte() {
        let actual = serde_json::to_string_pretty(&root_response_for(false))
            .expect("opensearch root response should serialize");
        let expected = format!(
            concat!(
                "{{\n",
                "  \"name\": \"surch-node-0\",\n",
                "  \"cluster_name\": \"surch-cluster\",\n",
                "  \"cluster_uuid\": \"00000000-0000-0000-0000-000000000000\",\n",
                "  \"version\": {{\n",
                "    \"number\": \"2.17.1\",\n",
                "    \"distribution\": \"opensearch\"\n",
                "  }},\n",
                "  \"surch_version\": \"{}\",\n",
                "  \"opensearch_compat_version\": \"2.17.1\",\n",
                "  \"tagline\": \"The OpenSearch Project: https://opensearch.org/\"\n",
                "}}"
            ),
            env!("CARGO_PKG_VERSION")
        );
        assert_eq!(actual, expected);
        assert_eq!(root_response(), root_response_for(false));
    }

    #[test]
    fn elastic_compat_root_response_matches_elasticsearch_shape() {
        let value = serde_json::to_value(root_response_for(true))
            .expect("elasticsearch root response should serialize");

        assert_eq!(
            value,
            serde_json::json!({
                "name": "surch-node-0",
                "cluster_name": "surch-cluster",
                "cluster_uuid": "00000000-0000-0000-0000-000000000000",
                "version": {
                    "number": ELASTICSEARCH_COMPAT_VERSION,
                    "build_flavor": "default",
                    "build_type": "docker",
                    "build_snapshot": false,
                    "lucene_version": "9.4.2",
                    "minimum_wire_compatibility_version": "7.17.0",
                    "minimum_index_compatibility_version": "7.0.0"
                },
                "surch_version": env!("CARGO_PKG_VERSION"),
                "tagline": "You Know, for Search"
            })
        );
        assert!(
            value.get("opensearch_compat_version").is_none(),
            "opensearch_compat_version must be omitted in compat mode"
        );
        assert!(
            value["version"].get("distribution").is_none(),
            "version.distribution must be omitted in compat mode"
        );
    }

    #[test]
    fn elastic_compat_root_satisfies_es_py_7_17_product_check() {
        let value = serde_json::to_value(root_response_for(true))
            .expect("elasticsearch root response should serialize");

        let number = value["version"]["number"]
            .as_str()
            .expect("version.number should be a string");
        let mut parts = number.split('.');
        let major: u32 = parts
            .next()
            .expect("major version missing")
            .parse()
            .expect("major version should be numeric");
        let minor: u32 = parts
            .next()
            .expect("minor version missing")
            .parse()
            .expect("minor version should be numeric");
        assert!(major >= 7, "expected major >= 7, got {number}");
        assert!(
            (major, minor) >= (7, 14),
            "expected (major, minor) >= (7, 14), got {number}"
        );
        assert_eq!(value["version"]["build_flavor"], "default");
        assert_eq!(value["tagline"], "You Know, for Search");
    }
}
