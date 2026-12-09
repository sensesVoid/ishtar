//! EXT-03 external MCP server HTTP tests against real Postgres:
//! secret-scrubbed responses, validation/SSRF rejections, versioned
//! updates, lifecycle actions, capabilities, assignment shortcut,
//! and deletion — all through the public `/api/v1/mcp` surface.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, McpServerRepository, ModelGateway, ModelSummary,
    NewToolRecord, ProjectRepository, ProviderSummary, Risk, ToolDescriptor, ToolRepository,
};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgMcpServerRepository, PgMessageRepository,
    PgProjectRepository, PgReadiness, PgSessionRepository, PgToolRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_mcp::McpManager;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

struct FakeGateway {
    counter: AtomicUsize,
    sender: broadcast::Sender<GatewayEvent>,
}

impl FakeGateway {
    fn new() -> Arc<Self> {
        let (sender, _) = broadcast::channel(16);
        Arc::new(Self {
            counter: AtomicUsize::new(0),
            sender,
        })
    }
}

#[async_trait::async_trait]
impl ModelGateway for FakeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Ok(GatewayHealth {
            version: "fake".to_owned(),
            urls: Vec::new(),
        })
    }
    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
        Ok(Vec::new())
    }
    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        Ok(Vec::new())
    }
    async fn create_session(
        &self,
        request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(GatewaySession {
            id: format!("ses_fake_{n}"),
            title: request.title,
            model_provider: None,
            model_id: None,
            raw: json!({}),
        })
    }
    async fn archive_session(&self, _session_id: &str) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn prompt(
        &self,
        session_id: &str,
        _request: GatewayPrompt,
    ) -> Result<ishtar_core::ports::PromptReceipt, GatewayError> {
        Ok(ishtar_core::ports::PromptReceipt {
            message_id: "msg_fake_1".to_owned(),
            session_id: session_id.to_owned(),
            raw: json!({}),
        })
    }
    async fn interrupt(&self, _session_id: &str) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn messages(&self, _session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        Ok(Vec::new())
    }
    async fn set_instructions(
        &self,
        _session_id: &str,
        _entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn generate_text(
        &self,
        _request: ishtar_core::ports::GenerateTextRequest,
    ) -> Result<String, GatewayError> {
        Err(GatewayError::Unavailable(
            "no model in mcp tests".to_owned(),
        ))
    }
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn boot(pool: PgPool) -> axum::Router {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let gateway_dyn: Arc<dyn ModelGateway> = FakeGateway::new();
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-ext03-api-{}", Uuid::now_v7())),
        )),
        projects.clone() as Arc<dyn ProjectRepository>,
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let tool_repo: Arc<dyn ToolRepository> = Arc::new(PgToolRepository::new(pool.clone()));
    let mcp_repo: Arc<dyn McpServerRepository> = Arc::new(PgMcpServerRepository::new(pool.clone()));
    let data_dir = std::env::temp_dir().join(format!("ishtar-ext03-api-data-{}", Uuid::now_v7()));
    let manager = Arc::new(
        McpManager::new(mcp_repo, tool_repo.clone(), data_dir)
            .with_events(events.clone())
            .with_secret_resolver(|reference| {
                (reference == "FAKE_KEY").then(|| "resolved-fake-secret".to_owned())
            }),
    );
    let state = AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        gateway_dyn,
        artifacts,
        events,
        bus,
    )
    .with_tool_repository(tool_repo)
    .with_mcp_manager(manager);
    router(state)
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

fn request(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer test-token");
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(Body::from(body.unwrap_or_default().to_owned()))
        .unwrap()
}

async fn send_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(method, uri, Some(&body.to_string())))
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn send_empty(app: &axum::Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(method, uri, None))
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

fn stdio_body(name: &str) -> Value {
    json!({
        "name": name,
        "transport": "stdio",
        "config": {
            "command": "ishtar-ext03-no-such-binary-xyz",
            "args": [],
            "env": { "MY_SECRET": { "secret_ref": "FAKE_KEY" } }
        }
    })
}

#[sqlx::test]
async fn crud_secret_scrubbing_and_validation(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());

    let (status, body) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &stdio_body("Api Server"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    let id = body["id"].as_str().unwrap().to_owned();
    assert_eq!(body["status"], "disabled");
    assert_eq!(body["version"], 1);
    // Secret refs are never serialized: presence only.
    let raw = body.to_string();
    assert!(!raw.contains("FAKE_KEY"), "response leaks ref name: {raw}");
    assert!(!raw.contains("resolved-fake-secret"), "{raw}");
    assert!(raw.contains("has_secret_ref"), "{raw}");
    assert_eq!(body["config"]["env"]["MY_SECRET"]["has_secret_ref"], true);
    assert!(body["config"].get("env").is_some());

    // Duplicate name → 409.
    let (status, body) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &stdio_body("Api Server"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "conflict");

    // Raw secret in config → 422, nothing persisted.
    let (status, body) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &json!({
            "name": "Raw Secret",
            "transport": "stdio",
            "config": { "command": "node", "env": { "K": "plain-secret-value" } }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "invalid_config");
    assert!(!body.to_string().contains("plain-secret-value"));

    // SSRF loopback URL → 422 ssrf_blocked.
    let (status, body) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &json!({
            "name": "Loopback",
            "transport": "http",
            "config": { "url": "http://127.0.0.1:9999/mcp" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "ssrf_blocked");

    // Bad transport → 422.
    let (status, _) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &json!({ "name": "Bad Transport", "transport": "carrier-pigeon", "config": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // List + get.
    let (status, body) = send_empty(&app, "GET", "/api/v1/mcp/servers").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    assert_eq!(body["items"][0]["id"], id);

    let (status, body) = send_empty(&app, "GET", &format!("/api/v1/mcp/servers/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Api Server");

    let (status, _) = send_empty(
        &app,
        "GET",
        &format!("/api/v1/mcp/servers/{}", Uuid::now_v7()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn update_patch_put_and_version_conflict(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let (status, created) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &stdio_body("Versioned"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    // PATCH name only → version bumps.
    let (status, body) = send_json(
        &app,
        "PATCH",
        &format!("/api/v1/mcp/servers/{id}"),
        &json!({ "name": "Versioned Renamed" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["name"], "Versioned Renamed");
    assert_eq!(body["version"], 2);

    // Stale expected_version → 409 version_conflict.
    let (status, body) = send_json(
        &app,
        "PATCH",
        &format!("/api/v1/mcp/servers/{id}"),
        &json!({ "name": "Nope", "expected_version": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");

    // Correct expected_version applies.
    let (status, body) = send_json(
        &app,
        "PATCH",
        &format!("/api/v1/mcp/servers/{id}"),
        &json!({ "name": "Versioned Again", "expected_version": 2 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], 3);

    // PUT missing required fields → 422.
    let (status, _) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/mcp/servers/{id}"),
        &json!({ "name": "Only Name" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // PUT full replace with the current version succeeds.
    let mut full = stdio_body("Versioned Again");
    full["expected_version"] = json!(3);
    let (status, body) = send_json(&app, "PUT", &format!("/api/v1/mcp/servers/{id}"), &full).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], 4);
}

#[sqlx::test]
async fn lifecycle_actions_and_test_endpoints(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let (status, created) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &stdio_body("Lifecycle"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    // Connect to a missing binary: 503, status persisted failed
    // with a bounded scrubbed last_error.
    let (status, body) =
        send_empty(&app, "POST", &format!("/api/v1/mcp/servers/{id}/connect")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "tool_unavailable");
    let (status, body) = send_empty(&app, "GET", &format!("/api/v1/mcp/servers/{id}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "failed");
    let last_error = body["last_error"].as_str().unwrap();
    assert!(last_error.len() <= 300, "{last_error}");
    assert!(!last_error.contains("FAKE_KEY"));

    // Capabilities before any discovery: empty tools.
    let (status, body) = send_empty(
        &app,
        "GET",
        &format!("/api/v1/mcp/servers/{id}/capabilities"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    // Pre-discovery capabilities are the empty snapshot ({}), which
    // clients render as no tools/resources/prompts yet.
    assert!(body["capabilities"].is_object(), "{body}");
    assert_eq!(
        body["capabilities"]["tools"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        0
    );

    // Discover while failed (not disabled): reconnect attempted and
    // fails with the same availability error.
    let (status, body) =
        send_empty(&app, "POST", &format!("/api/v1/mcp/servers/{id}/discover")).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");

    // Disable → discover is an invalid transition.
    let (status, body) =
        send_empty(&app, "POST", &format!("/api/v1/mcp/servers/{id}/disable")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "disabled");
    let (status, body) =
        send_empty(&app, "POST", &format!("/api/v1/mcp/servers/{id}/discover")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "invalid_transition");

    // Saved-server test: ephemeral, ok:false (missing binary), and
    // the stored status is untouched (still disabled).
    let (status, body) = send_empty(&app, "POST", &format!("/api/v1/mcp/servers/{id}/test")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["ok"], false);
    assert_eq!(body["error_code"], "tool_unavailable");
    let (_status, body) = send_empty(&app, "GET", &format!("/api/v1/mcp/servers/{id}")).await;
    assert_eq!(body["status"], "disabled");

    // Ephemeral config test (both spellings).
    for path in ["/api/v1/mcp/servers/test", "/api/v1/mcp/test"] {
        let (status, body) = send_json(
            &app,
            "POST",
            path,
            &json!({
                "name": "Ephemeral",
                "transport": "stdio",
                "config": { "command": "ishtar-ext03-no-such-binary-xyz", "args": [] }
            }),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        assert_eq!(body["ok"], false);
    }
    let (status, body) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/test",
        &json!({
            "transport": "stdio",
            "config": { "command": "node", "token": "plain" }
        }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "invalid_config");

    // Disconnect on disabled is a no-op success.
    let (status, body) = send_empty(
        &app,
        "POST",
        &format!("/api/v1/mcp/servers/{id}/disconnect"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "disabled");
}

#[sqlx::test]
async fn assign_flow_and_delete(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let (status, created) = send_json(
        &app,
        "POST",
        "/api/v1/mcp/servers",
        &stdio_body("Assign Server"),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    // Seed a generated tool row + a built-in row + an agent.
    let tool_repo = PgToolRepository::new(pool.clone());
    let descriptor = |key: &str| ToolDescriptor {
        key: key.to_owned(),
        name: key.to_owned(),
        description: "seeded".to_owned(),
        input_schema: json!({ "type": "object", "properties": {} }),
        output_schema: json!({}),
        risk: Risk::Medium,
        timeout: Duration::from_secs(30),
    };
    tool_repo
        .upsert(NewToolRecord {
            descriptor: descriptor("mcp.assign-server.echo"),
            handler: "mcp".to_owned(),
            enabled: true,
        })
        .await
        .unwrap();
    tool_repo
        .upsert(NewToolRecord {
            descriptor: descriptor("web.search"),
            handler: "web.search".to_owned(),
            enabled: true,
        })
        .await
        .unwrap();
    let agent_id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'Assign Agent', 'Work.')")
        .bind(agent_id)
        .execute(&pool)
        .await
        .unwrap();

    // Happy path.
    let (status, body) = send_json(
        &app,
        "POST",
        &format!("/api/v1/mcp/servers/{id}/assign"),
        &json!({ "agent_id": agent_id, "tool_key": "mcp.assign-server.echo" }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["tool_key"], "mcp.assign-server.echo");
    assert_eq!(body["enabled"], true);

    // Unknown agent → 404.
    let (status, _) = send_json(
        &app,
        "POST",
        &format!("/api/v1/mcp/servers/{id}/assign"),
        &json!({ "agent_id": Uuid::now_v7(), "tool_key": "mcp.assign-server.echo" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Built-in tool via this endpoint → 422 invalid_tool.
    let (status, body) = send_json(
        &app,
        "POST",
        &format!("/api/v1/mcp/servers/{id}/assign"),
        &json!({ "agent_id": agent_id, "tool_key": "web.search" }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "invalid_tool");

    // Unknown tool_key → 404.
    let (status, _) = send_json(
        &app,
        "POST",
        &format!("/api/v1/mcp/servers/{id}/assign"),
        &json!({ "agent_id": agent_id, "tool_key": "mcp.assign-server.nope" }),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Delete: row gone, generated tool gone, assignment cascaded.
    let (status, body) = send_empty(&app, "DELETE", &format!("/api/v1/mcp/servers/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["deleted"], true);
    let (status, _) = send_empty(&app, "GET", &format!("/api/v1/mcp/servers/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = send_empty(&app, "DELETE", &format!("/api/v1/mcp/servers/{id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(
        tool_repo
            .find_by_key("mcp.assign-server.echo")
            .await
            .unwrap()
            .is_none()
    );
    assert!(
        tool_repo
            .list_agent_tools(agent_id)
            .await
            .unwrap()
            .is_empty()
    );
}
