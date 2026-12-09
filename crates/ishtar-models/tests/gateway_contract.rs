//! Contract tests for the pinned OpenCode adapter (COR-01).
//!
//! Responses are served by wiremock from the recorded fixtures in
//! `integrations/opencode/fixtures/`. The live smoke test at the bottom is
//! `#[ignore]`d: run it against a standalone server with
//! `OPENCODE_BASE_URL` / `OPENCODE_AUTH_TOKEN` set.

use std::path::PathBuf;
use std::time::Duration;

use ishtar_core::{
    CreateGatewaySession, GatewayError, GatewayEventKind, GatewayPrompt, GenerateTextRequest,
    InstructionEntry, ModelGateway, ModelRef,
};
use ishtar_models::{OpenCodeGateway, OpenCodeGatewayConfig};
use serde_json::{Value, json};
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../integrations/opencode/fixtures")
        .join(name)
}

fn fixture_json(name: &str) -> Value {
    let text = std::fs::read_to_string(fixture_path(name))
        .unwrap_or_else(|e| panic!("cannot read fixture {name}: {e}"));
    serde_json::from_str(&text).unwrap_or_else(|e| panic!("fixture {name} is not JSON: {e}"))
}

fn fixture_text(name: &str) -> String {
    std::fs::read_to_string(fixture_path(name))
        .unwrap_or_else(|e| panic!("cannot read fixture {name}: {e}"))
}

fn config_for(server: &MockServer) -> OpenCodeGatewayConfig {
    OpenCodeGatewayConfig {
        base_url: server.uri(),
        auth_token: None,
        timeout: Duration::from_secs(5),
    }
}

/// Gateway without the background event task (keeps non-event tests quiet).
fn gateway(server: &MockServer) -> OpenCodeGateway {
    OpenCodeGateway::with_event_stream(config_for(server), false).unwrap()
}

#[tokio::test]
async fn lists_providers_and_models() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/provider"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("providers.json")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/model"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("models.json")))
        .mount(&server)
        .await;

    let gateway = gateway(&server);
    let providers = gateway.list_providers().await.unwrap();
    let models = gateway.list_models().await.unwrap();
    assert_eq!(providers[0].id, "opencode");
    assert!(
        models
            .iter()
            .any(|m| m.provider_id == "opencode" && m.tools)
    );
    let deepseek = models
        .iter()
        .find(|m| m.model_id == "deepseek-v4.1-flash-free")
        .unwrap();
    assert_eq!(deepseek.context_limit, Some(131_072));
    assert_eq!(deepseek.output_limit, Some(8_192));
    assert!(deepseek.enabled);
}

#[tokio::test]
async fn health_parses_info_fixture() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("info.json")))
        .mount(&server)
        .await;

    let health = gateway(&server).health().await.unwrap();
    assert_eq!(health.version, "2.4.3");
    assert_eq!(health.urls.len(), 1);
}

#[tokio::test]
async fn maps_upstream_502_to_gateway_error() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/model"))
        .respond_with(ResponseTemplate::new(502).set_body_string("bad gateway"))
        .mount(&server)
        .await;

    match gateway(&server).list_models().await {
        Err(GatewayError::Upstream(502, body)) => assert!(body.contains("bad gateway")),
        other => panic!("expected Upstream(502, _), got {other:?}"),
    }
}

#[tokio::test]
async fn maps_auth_not_found_and_conflict_errors() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/info"))
        .respond_with(ResponseTemplate::new(401).set_body_string("unauthorized"))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/session/ses_missing/message"))
        .respond_with(ResponseTemplate::new(404).set_body_string("Session not found"))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/api/session/ses_busy/interrupt"))
        .respond_with(ResponseTemplate::new(409).set_body_string("busy"))
        .mount(&server)
        .await;

    let gateway = gateway(&server);
    assert!(matches!(
        gateway.health().await,
        Err(GatewayError::Unauthorized)
    ));
    assert!(matches!(
        gateway.messages("ses_missing").await,
        Err(GatewayError::NotFound(_))
    ));
    assert!(matches!(
        gateway.interrupt("ses_busy").await,
        Err(GatewayError::Conflict(_))
    ));
}

#[tokio::test]
async fn maps_upstream_429_with_retry_after_to_rate_limited() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/session/ses_test/prompt"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "7")
                .set_body_string("slow down"),
        )
        .mount(&server)
        .await;

    let key = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_0003);
    match gateway(&server)
        .prompt(
            "ses_test",
            GatewayPrompt {
                text: "hello".to_owned(),
                model: None,
                agent: None,
                skills: Vec::new(),
                files: Vec::new(),
                idempotency_key: key,
            },
        )
        .await
    {
        Err(GatewayError::RateLimited {
            retry_after,
            message,
        }) => {
            assert_eq!(retry_after.as_deref(), Some("7"));
            assert_eq!(message, "slow down");
        }
        other => panic!("expected RateLimited with Retry-After, got {other:?}"),
    }
}

#[tokio::test]
async fn prompt_sends_idempotency_id_and_text() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/session/ses_test/prompt"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {
                "id": "msg_from_server",
                "sessionID": "ses_test",
                "type": "user",
                "payload": {"text": "hello gateway"}
            }
        })))
        .mount(&server)
        .await;

    let key = Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_0001);
    let receipt = gateway(&server)
        .prompt(
            "ses_test",
            GatewayPrompt {
                text: "hello gateway".to_owned(),
                model: None,
                agent: None,
                skills: Vec::new(),
                files: Vec::new(),
                idempotency_key: key,
            },
        )
        .await
        .unwrap();
    assert_eq!(receipt.session_id, "ses_test");
    assert_eq!(receipt.message_id, "msg_from_server");

    let requests = server.received_requests().await.expect("requests recorded");
    let prompt_request = requests
        .iter()
        .find(|r| r.method == wiremock::http::Method::POST)
        .expect("a POST was sent");
    let body: Value = serde_json::from_slice(&prompt_request.body).unwrap();
    assert_eq!(body["text"], "hello gateway");
    assert_eq!(body["id"], format!("msg_{}", key.simple()));
}

#[tokio::test]
async fn generate_text_posts_prompt_and_model_and_returns_text() {
    // EXT-01: Context7-verified stateless route
    // `POST /api/experimental/generate/text`
    // (`{prompt, model?}` → `{data:{text}}`).
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/experimental/generate/text"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"text": "{\"proposal\": {}, \"rationale\": \"r\"}"}
        })))
        .mount(&server)
        .await;

    let text = gateway(&server)
        .generate_text(GenerateTextRequest {
            prompt: "propose something".to_owned(),
            model: Some(ModelRef {
                provider_id: "opencode".to_owned(),
                model_id: "small-model".to_owned(),
                variant: None,
            }),
        })
        .await
        .unwrap();
    assert_eq!(text, "{\"proposal\": {}, \"rationale\": \"r\"}");

    let requests = server.received_requests().await.expect("requests recorded");
    let request = requests
        .iter()
        .find(|r| r.method == wiremock::http::Method::POST)
        .expect("a POST was sent");
    let body: Value = serde_json::from_slice(&request.body).unwrap();
    assert_eq!(body["prompt"], "propose something");
    assert_eq!(body["model"]["id"], "small-model");
    assert_eq!(body["model"]["providerID"], "opencode");
}

#[tokio::test]
async fn session_create_messages_interrupt_and_instructions() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/session"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("session.json")))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/session/ses_db190f6a8ffeBtfzWJLOXiN6OF/message"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("messages.json")))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(
            "/api/session/ses_db190f6a8ffeBtfzWJLOXiN6OF/interrupt",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"interrupted": true})))
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path(
            "/api/experimental/session/ses_db190f6a8ffeBtfzWJLOXiN6OF/instructions/entries/ishtar.project.name",
        ))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let gateway = gateway(&server);
    let session = gateway
        .create_session(CreateGatewaySession {
            title: Some("Implement COR-01 OpenCode adapter".to_owned()),
            model: Some(ModelRef {
                provider_id: "opencode".to_owned(),
                model_id: "deepseek-v4.1-flash-free".to_owned(),
                variant: None,
            }),
            agent: None,
            metadata: Value::Null,
        })
        .await
        .unwrap();
    assert_eq!(session.id, "ses_db190f6a8ffeBtfzWJLOXiN6OF");
    assert_eq!(session.model_provider.as_deref(), Some("opencode"));
    assert_eq!(
        session.model_id.as_deref(),
        Some("deepseek-v4.1-flash-free")
    );

    let messages = gateway.messages(&session.id).await.unwrap();
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0].role, "user");
    assert_eq!(messages[1].role, "assistant");

    gateway.interrupt(&session.id).await.unwrap();
    gateway
        .set_instructions(
            &session.id,
            vec![InstructionEntry {
                key: "ishtar.project.name".to_owned(),
                value: "Q1 Research".to_owned(),
            }],
        )
        .await
        .unwrap();

    let requests = server.received_requests().await.expect("requests recorded");
    let put = requests
        .iter()
        .find(|r| r.method == wiremock::http::Method::PUT)
        .expect("an instructions PUT was sent");
    let body: Value = serde_json::from_slice(&put.body).unwrap();
    assert_eq!(body["value"], "Q1 Research");
}

#[tokio::test]
async fn archive_session_patches_archived_true() {
    let server = MockServer::start().await;
    Mock::given(method("PATCH"))
        .and(path("/api/session/ses_archive_me"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "data": {"id": "ses_archive_me", "archived": true}
        })))
        .mount(&server)
        .await;

    gateway(&server)
        .archive_session("ses_archive_me")
        .await
        .unwrap();

    let requests = server.received_requests().await.expect("requests recorded");
    let patch = requests
        .iter()
        .find(|r| r.method == wiremock::http::Method::PATCH)
        .expect("a PATCH was sent");
    let body: Value = serde_json::from_slice(&patch.body).unwrap();
    assert_eq!(body["archived"], true);
}

#[tokio::test]
async fn bare_array_provider_and_model_responses_are_accepted() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/provider"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "bare", "name": "Bare", "activation": "enabled"}
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/model"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([
            {"id": "bare/m1", "providerID": "bare", "modelID": "m1", "name": "M1",
             "capabilities": {"tools": true}, "enabled": true,
             "limit": {"context": 1000, "output": 100}}
        ])))
        .mount(&server)
        .await;

    let gateway = gateway(&server);
    assert_eq!(gateway.list_providers().await.unwrap()[0].id, "bare");
    let models = gateway.list_models().await.unwrap();
    assert_eq!(models[0].model_id, "m1");
    assert!(models[0].tools);
}

#[tokio::test]
async fn auth_token_is_sent_as_basic_opencode_credentials() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/info"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture_json("info.json")))
        .mount(&server)
        .await;

    let config = OpenCodeGatewayConfig {
        auth_token: Some("secret-pw".to_owned()),
        ..config_for(&server)
    };
    let gateway = OpenCodeGateway::with_event_stream(config, false).unwrap();
    gateway.health().await.unwrap();

    let requests = server.received_requests().await.expect("requests recorded");
    let header = requests[0]
        .headers
        .get("authorization")
        .expect("authorization header sent");
    // base64("opencode:secret-pw")
    assert_eq!(header.to_str().unwrap(), "Basic b3BlbmNvZGU6c2VjcmV0LXB3");
}

#[tokio::test]
async fn event_stream_normalizes_text_and_tool_events() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/api/event"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(fixture_text("event-stream.txt")),
        )
        .mount(&server)
        .await;

    let gateway = OpenCodeGateway::new(config_for(&server)).unwrap();
    let mut receiver = gateway.subscribe();
    let collect = async {
        let mut kinds = Vec::new();
        loop {
            match receiver.recv().await {
                Ok(event) => {
                    let done = event.kind == GatewayEventKind::ExecutionSucceeded;
                    kinds.push(event.kind);
                    if done {
                        break;
                    }
                }
                Err(RecvError::Lagged(_)) => continue,
                Err(RecvError::Closed) => break,
            }
        }
        kinds
    };
    let kinds = tokio::time::timeout(Duration::from_secs(10), collect)
        .await
        .expect("event stream should deliver the fixture sequence");
    assert_eq!(
        kinds,
        vec![
            GatewayEventKind::SessionCreated,
            GatewayEventKind::ExecutionStarted,
            GatewayEventKind::TextStarted,
            GatewayEventKind::TextDelta,
            GatewayEventKind::TextEnded,
            GatewayEventKind::ToolInputStarted,
            GatewayEventKind::ToolCalled,
            GatewayEventKind::ToolSucceeded,
            GatewayEventKind::ExecutionSucceeded,
        ]
    );

    // The live server rejects a comma-joined `types=` parameter (400);
    // the subscription must use repeated `types=` query parameters.
    let requests = server.received_requests().await.expect("requests recorded");
    let event_request = requests
        .iter()
        .find(|r| r.url.path() == "/api/event")
        .expect("an event subscription request was sent");
    let query = event_request.url.query().unwrap_or_default();
    assert!(
        query.contains("types=session.text.delta"),
        "query was: {query}"
    );
    assert!(
        query.matches("types=").count() > 1,
        "types must repeat, not comma-join: {query}"
    );
    assert!(!query.contains(','), "query was: {query}");
}

#[tokio::test]
async fn unreachable_server_maps_to_unavailable() {
    let config = OpenCodeGatewayConfig {
        base_url: "http://127.0.0.1:1".to_owned(),
        auth_token: None,
        timeout: Duration::from_secs(2),
    };
    let gateway = OpenCodeGateway::with_event_stream(config, false).unwrap();
    // Unreachable within the client timeout: reqwest reports this as a
    // timeout on some platforms (the connect never answers) and as a
    // connect failure on others — both are transport failures, never a
    // successful response.
    let result = gateway.list_models().await;
    assert!(
        matches!(
            result,
            Err(GatewayError::Unavailable(_) | GatewayError::Timeout(_))
        ),
        "expected a transport failure, got {result:?}"
    );
}

/// Live smoke test against a standalone OpenCode server. Ignored by
/// default; run with:
///
/// ```text
/// $env:OPENCODE_BASE_URL = "http://127.0.0.1:4096"
/// $env:OPENCODE_AUTH_TOKEN = "<server password printed at startup>"
/// cargo test -p ishtar-models -- --ignored live_smoke
/// ```
#[tokio::test]
#[ignore = "live OpenCode smoke test; set OPENCODE_BASE_URL/OPENCODE_AUTH_TOKEN"]
async fn live_smoke_against_opencode() {
    let config = OpenCodeGatewayConfig::from_env();
    let gateway = OpenCodeGateway::new(config).unwrap();
    let mut events = gateway.subscribe();

    let health = gateway.health().await.unwrap();
    println!("opencode version: {}", health.version);
    assert!(!health.version.is_empty());

    let providers = gateway.list_providers().await.unwrap();
    println!("providers: {} loaded", providers.len());

    let models = gateway.list_models().await.unwrap();
    println!("models: {} loaded", models.len());
    assert!(!models.is_empty(), "expected at least one model");

    let session = gateway
        .create_session(CreateGatewaySession {
            title: Some("COR-01 live smoke".to_owned()),
            ..CreateGatewaySession::default()
        })
        .await
        .unwrap();
    println!("created session: {}", session.id);
    assert!(session.id.starts_with("ses_"));

    gateway
        .set_instructions(
            &session.id,
            vec![InstructionEntry {
                key: "ishtar.smoke".to_owned(),
                value: "cor-01".to_owned(),
            }],
        )
        .await
        .unwrap();

    let receipt = gateway
        .prompt(
            &session.id,
            GatewayPrompt {
                text: "Reply with exactly: pong".to_owned(),
                model: None,
                agent: None,
                skills: Vec::new(),
                files: Vec::new(),
                idempotency_key: Uuid::from_u128(0x0192_0000_0000_7000_8000_0000_0000_0002),
            },
        )
        .await
        .unwrap();
    println!("prompt accepted as: {}", receipt.message_id);

    gateway.interrupt(&session.id).await.unwrap();

    let messages = gateway.messages(&session.id).await.unwrap();
    println!("messages after prompt: {}", messages.len());

    // Best-effort: streaming events may or may not arrive before interrupt.
    if let Ok(Ok(event)) = tokio::time::timeout(Duration::from_secs(5), events.recv()).await {
        println!("first streamed event: {:?}", event.kind);
    }
}
