use axum::{
    body::{to_bytes, Body},
    http::{Method, Request, StatusCode},
    response::IntoResponse,
};
use surch_api::{app_router, app_router_with_state, state::AppState, AppRouterState};
use tower::ServiceExt;

async fn response_json(response: axum::response::Response<Body>) -> serde_json::Value {
    let body = to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("response body should be readable");

    serde_json::from_slice(&body).expect("response body should be json")
}

#[tokio::test]
async fn root_router_returns_opensearch_bootstrap_fixture() {
    let expected_response: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/opensearch_compat/root/bootstrap_response.json"
    ))
    .expect("response fixture should be valid json");

    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response_json(response).await, expected_response);
}

#[tokio::test]
async fn root_router_switches_identity_with_elastic_product_compat() {
    let expected_opensearch: serde_json::Value = serde_json::from_str(include_str!(
        "../../../tests/opensearch_compat/root/bootstrap_response.json"
    ))
    .expect("response fixture should be valid json");

    let expected_elastic = serde_json::json!({
        "name": "surch-node-0",
        "cluster_name": "surch-cluster",
        "cluster_uuid": "00000000-0000-0000-0000-000000000000",
        "version": {
            "number": surch_api::root::ELASTICSEARCH_COMPAT_VERSION,
            "build_flavor": "default",
            "build_type": "docker",
            "build_snapshot": false,
            "lucene_version": "9.4.2",
            "minimum_wire_compatibility_version": "7.17.0",
            "minimum_index_compatibility_version": "7.0.0"
        },
        "surch_version": env!("CARGO_PKG_VERSION"),
        "tagline": "You Know, for Search"
    });

    for (es_compat, expected_body) in [(false, expected_opensearch), (true, expected_elastic)] {
        let router = app_router_with_state(AppRouterState {
            app: AppState::default().with_elastic_product_compat(es_compat),
            ..Default::default()
        });

        let get_response = router
            .clone()
            .oneshot(
                Request::builder()
                    .method(Method::GET)
                    .uri("/")
                    .body(Body::empty())
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");
        assert_eq!(get_response.status(), StatusCode::OK);
        assert_eq!(
            get_response
                .headers()
                .get("x-elastic-product")
                .and_then(|v| v.to_str().ok()),
            es_compat.then_some("Elasticsearch")
        );
        let body = response_json(get_response).await;
        assert_eq!(body, expected_body, "es_compat={es_compat}");
        if es_compat {
            assert!(body["version"].get("distribution").is_none());
            assert!(body.get("opensearch_compat_version").is_none());
        }

        let head_response = router
            .oneshot(
                Request::builder()
                    .method(Method::HEAD)
                    .uri("/")
                    .body(Body::empty())
                    .expect("request should build"),
            )
            .await
            .expect("router should respond");
        assert_eq!(head_response.status(), StatusCode::OK);
        assert_eq!(
            head_response
                .headers()
                .get("x-elastic-product")
                .and_then(|v| v.to_str().ok()),
            es_compat.then_some("Elasticsearch")
        );
        let head_body = to_bytes(head_response.into_body(), usize::MAX)
            .await
            .expect("HEAD response body should be readable");
        assert!(head_body.is_empty(), "HEAD / must return an empty body");
    }
}

#[tokio::test]
async fn root_router_does_not_accept_unknown_route_as_success() {
    let response = app_router()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/unknown")
                .body(Body::empty())
                .expect("request should build"),
        )
        .await
        .expect("router should respond");

    assert!(!response.status().is_success());
}

#[tokio::test]
async fn root_error_envelope_exposes_opensearch_shape() {
    let response = surch_api::OpenSearchError::new(
        StatusCode::BAD_REQUEST,
        "parse_exception",
        "request body is invalid",
    )
    .into_response();

    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        response_json(response).await,
        serde_json::json!({
            "error": {
                "type": "parse_exception",
                "reason": "request body is invalid"
            },
            "status": 400
        })
    );
}
