//! AGT-07 tool registry/assignment HTTP tests against a real Postgres
//! (one isolated database per test). The in-code registry is projected
//! into the `tools` table (AGT-02); these routes are the read/assign
//! surface the Agent Manager UI consumes: list descriptors, list one
//! agent's assignments, and replace an agent's assigned tool keys.
//! Unknown keys are rejected before any mutation; unknown agents 404.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_agents::{AgentService, MemorySkillResolver};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, MemoryError, MemoryItem, MemoryPort,
    MemoryRetrievalRepository, ModelGateway, ModelSummary, NewToolRecord, PromptReceipt,
    ProviderSummary, RecallPacket, RecallRequest, Risk, ScopeRef, SkillDetail, SkillSummary,
    ToolDescriptor, ToolRepository,
};
use ishtar_database::{
    MIGRATOR, PgAgentRepository, PgArtifactRepository, PgMemoryRetrievalRepository,
    PgMessageRepository, PgProjectRepository, PgReadiness, PgSessionRepository, PgToolRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

/// Minimal gateway stub: these routes never call it.
struct FakeGateway {
    counter: AtomicUsize,
    sender: broadcast::Sender<GatewayEvent>,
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
    ) -> Result<PromptReceipt, GatewayError> {
        Ok(PromptReceipt {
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
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

/// Empty skill catalog: agent fixtures here carry no skill refs.
struct FakeMemory;

#[async_trait::async_trait]
impl MemoryPort for FakeMemory {
    async fn recall(&self, _request: RecallRequest) -> Result<RecallPacket, MemoryError> {
        Ok(RecallPacket::default())
    }
    async fn search(
        &self,
        _scope: ScopeRef,
        _query: &str,
        _limit: u64,
    ) -> Result<Vec<MemoryItem>, MemoryError> {
        Ok(Vec::new())
    }
    async fn get_fact(
        &self,
        _scope: ScopeRef,
        _id: i64,
    ) -> Result<Option<MemoryItem>, MemoryError> {
        Ok(None)
    }
    async fn list_skills(&self) -> Result<Vec<SkillSummary>, MemoryError> {
        Ok(Vec::new())
    }
    async fn get_skill(&self, _id: i64) -> Result<Option<SkillDetail>, MemoryError> {
        Ok(None)
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn state(pool: PgPool, with_tools: bool) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let (sender, _) = broadcast::channel(16);
    let gateway: Arc<dyn ModelGateway> = Arc::new(FakeGateway {
        counter: AtomicUsize::new(0),
        sender,
    });
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let retrievals: Arc<dyn MemoryRetrievalRepository> =
        Arc::new(PgMemoryRetrievalRepository::new(pool.clone()));
    let memory_dyn: Arc<dyn MemoryPort> = Arc::new(FakeMemory);
    let resolver = Arc::new(MemorySkillResolver::new(memory_dyn.clone()));
    let agents = Arc::new(AgentService::new(
        Arc::new(PgAgentRepository::new(pool.clone(), bus.clone())),
        resolver,
    ));
    let mut state = AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        gateway,
        artifacts,
        events,
        bus,
    )
    .with_memory_context(memory_dyn, retrievals)
    .with_agents(agents);
    if with_tools {
        let tool_repo: Arc<dyn ToolRepository> = Arc::new(PgToolRepository::new(pool));
        state = state.with_tool_repository(tool_repo);
    }
    state
}

fn descriptor(key: &str, risk: Risk) -> ToolDescriptor {
    ToolDescriptor {
        key: key.to_owned(),
        name: key.to_owned(),
        description: format!("{key} description"),
        input_schema: json!({ "type": "object" }),
        output_schema: json!({ "type": "object" }),
        risk,
        timeout: Duration::from_secs(30),
    }
}

async fn seed_tools(pool: &PgPool) {
    let repo = PgToolRepository::new(pool.clone());
    for (key, risk, enabled) in [
        ("web.search", Risk::Low, true),
        ("artifact.create", Risk::Low, true),
        ("filesystem.write", Risk::High, true),
        ("shell.exec", Risk::Critical, false),
    ] {
        repo.upsert(NewToolRecord {
            descriptor: descriptor(key, risk),
            handler: key.to_owned(),
            enabled,
        })
        .await
        .unwrap();
    }
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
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

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(method, uri, body))
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn create_agent(app: &axum::Router) -> Uuid {
    let (status, value) = send(
        app,
        "POST",
        "/api/v1/agents",
        Some(r#"{"name":"Researcher","instructions":"Research carefully."}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create body: {value}");
    value["id"].as_str().unwrap().parse().unwrap()
}

fn tool_keys(value: &Value) -> Vec<String> {
    value["items"]
        .as_array()
        .expect("items array")
        .iter()
        .filter_map(|item| item["tool_key"].as_str().map(str::to_owned))
        .collect()
}

#[sqlx::test]
async fn list_tools_returns_projection_with_risk_and_enabled(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    seed_tools(&pool).await;
    let app = router(state(pool, true));

    let (status, value) = send(&app, "GET", "/api/v1/tools", None).await;
    assert_eq!(status, StatusCode::OK, "body: {value}");
    let items = value["items"].as_array().expect("items");
    let keys: Vec<&str> = items
        .iter()
        .map(|item| item["key"].as_str().expect("key"))
        .collect();
    assert_eq!(
        keys,
        vec![
            "artifact.create",
            "filesystem.write",
            "shell.exec",
            "web.search"
        ]
    );
    let write = items
        .iter()
        .find(|item| item["key"] == "filesystem.write")
        .unwrap();
    assert_eq!(write["risk"], json!("high"));
    assert_eq!(write["enabled"], json!(true));
    assert_eq!(write["timeout_ms"], json!(30_000));
    let shell = items
        .iter()
        .find(|item| item["key"] == "shell.exec")
        .unwrap();
    assert_eq!(shell["risk"], json!("critical"));
    assert_eq!(
        shell["enabled"],
        json!(false),
        "instance-disabled tools stay visible but disabled"
    );
}

#[sqlx::test]
async fn tools_routes_503_when_repository_unwired(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, false));

    let (status, value) = send(&app, "GET", "/api/v1/tools", None).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "body: {value}");
    assert_eq!(value["error"]["code"], json!("tools_unavailable"));
}

#[sqlx::test]
async fn assign_replace_and_list_agent_tools(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    seed_tools(&pool).await;
    let app = router(state(pool, true));
    let agent_id = create_agent(&app).await;

    let (status, value) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{agent_id}/tools"),
        Some(r#"{"tool_keys":["web.search","filesystem.write","web.search"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {value}");
    assert_eq!(
        tool_keys(&value),
        vec!["filesystem.write", "web.search"],
        "deduped, key order"
    );
    assert!(
        value["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["enabled"] == json!(true))
    );

    let (status, value) = send(
        &app,
        "GET",
        &format!("/api/v1/agents/{agent_id}/tools"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {value}");
    assert_eq!(tool_keys(&value), vec!["filesystem.write", "web.search"]);

    // Replace semantics: omitted keys are unassigned.
    let (status, value) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{agent_id}/tools"),
        Some(r#"{"tool_keys":["artifact.create"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "body: {value}");
    assert_eq!(tool_keys(&value), vec!["artifact.create"]);

    let (status, value) = send(
        &app,
        "GET",
        &format!("/api/v1/agents/{agent_id}/tools"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tool_keys(&value), vec!["artifact.create"]);
}

#[sqlx::test]
async fn unknown_tool_key_rejected_without_partial_assignment(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    seed_tools(&pool).await;
    let app = router(state(pool, true));
    let agent_id = create_agent(&app).await;

    let (status, _) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{agent_id}/tools"),
        Some(r#"{"tool_keys":["web.search"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, value) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{agent_id}/tools"),
        Some(r#"{"tool_keys":["web.search","bogus.tool"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(value["error"]["code"], json!("unknown_tools"));
    assert_eq!(value["error"]["details"]["unknown"], json!(["bogus.tool"]));

    // Prior assignment untouched by the rejected replace.
    let (status, value) = send(
        &app,
        "GET",
        &format!("/api/v1/agents/{agent_id}/tools"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tool_keys(&value), vec!["web.search"]);
}

#[sqlx::test]
async fn disabled_tool_key_rejected_without_partial_assignment(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    seed_tools(&pool).await;
    let app = router(state(pool, true));
    let agent_id = create_agent(&app).await;

    // `shell.exec` is seeded instance-disabled: assignment must 422
    // like an unknown key, before any mutation.
    let (status, value) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{agent_id}/tools"),
        Some(r#"{"tool_keys":["web.search","shell.exec"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "body: {value}");
    assert_eq!(value["error"]["code"], json!("disabled_tools"));
    assert_eq!(value["error"]["details"]["disabled"], json!(["shell.exec"]));

    // No partial apply: the valid key was not assigned either.
    let (status, value) = send(
        &app,
        "GET",
        &format!("/api/v1/agents/{agent_id}/tools"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tool_keys(&value), Vec::<String>::new());
}

#[sqlx::test]
async fn unknown_agent_tools_routes_404(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    seed_tools(&pool).await;
    let app = router(state(pool, true));
    let missing = Uuid::now_v7();

    let (status, _) = send(
        &app,
        "GET",
        &format!("/api/v1/agents/{missing}/tools"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, _) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{missing}/tools"),
        Some(r#"{"tool_keys":["web.search"]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
