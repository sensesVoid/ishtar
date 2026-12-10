//! EXT-06: OpenCode gateway request metrics (totals, failures,
//! latency sum) recorded around every gateway HTTP call.

use std::time::Duration;

use ishtar_core::ModelGateway;
use ishtar_models::{OpenCodeGateway, OpenCodeGatewayConfig};
use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn gateway(server: &MockServer) -> OpenCodeGateway {
    OpenCodeGateway::with_event_stream(
        OpenCodeGatewayConfig {
            base_url: server.uri(),
            auth_token: None,
            timeout: Duration::from_secs(5),
        },
        false,
    )
    .unwrap()
}

#[tokio::test]
async fn gateway_records_success_and_failure_metrics() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "version": "2.4.3",
            "urls": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/provider"))
        .respond_with(ResponseTemplate::new(503).set_body_string("down"))
        .mount(&server)
        .await;

    let gateway = gateway(&server);
    let before = gateway.metrics().snapshot();
    assert_eq!(before.total, 0);
    assert_eq!(before.failures, 0);

    gateway.health().await.unwrap();
    let _ = gateway.list_providers().await;

    let snap = gateway.metrics().snapshot();
    assert_eq!(snap.total, 2, "{snap:?}");
    assert_eq!(snap.failures, 1, "{snap:?}");
    assert!(snap.sum_seconds > 0.0, "{snap:?}");

    // The port-level snapshot feeds GET /api/v1/metrics.
    let port_snap = gateway.opencode_metrics().expect("gateway exposes metrics");
    assert_eq!(port_snap, snap);
}

#[tokio::test]
async fn gateway_metrics_are_shared_with_cloned_handle() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"version":"x","urls":[]})))
        .mount(&server)
        .await;
    let gateway = gateway(&server);
    let shared = gateway.metrics();
    gateway.health().await.unwrap();
    assert_eq!(shared.snapshot().total, 1);
}
