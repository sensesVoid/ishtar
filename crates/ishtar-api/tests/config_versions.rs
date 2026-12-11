//! EXT-02 generic configuration versioning HTTP tests against real
//! Postgres (one isolated database per test): every configuration
//! write appends exactly one `config_versions` snapshot, telemetry
//! never does, rollback appends a new version, secrets never appear
//! in snapshots/diffs/events, and the agent read model is served
//! from `agent_versions` without duplication.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_agents::{AgentService, ImprovementService, MemorySkillResolver};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, ModelGateway, ModelSummary, ProjectRepository,
    ProviderSummary, SkillRepository, ToolRepository,
};
use ishtar_core::services::ConfigVersionService;
use ishtar_database::{
    MIGRATOR, PgAgentRepository, PgArtifactRepository, PgConfigVersionRepository,
    PgImprovementRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository, PgToolRepository,
};
use ishtar_events::{EventBus, PgEventStore};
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
            "no model in config tests".to_owned(),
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
    let gateway = FakeGateway::new();
    let gateway_dyn: Arc<dyn ModelGateway> = gateway;
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-ext02-test-{}", Uuid::now_v7())),
        )),
        projects.clone() as Arc<dyn ProjectRepository>,
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));

    let resolver: Arc<dyn SkillRepository> = Arc::new(MemorySkillResolver::unavailable());
    let agent_repo = Arc::new(PgAgentRepository::new(pool.clone(), bus.clone()));
    let agents = Arc::new(AgentService::new(
        agent_repo.clone() as Arc<dyn ishtar_core::ports::AgentRepository>,
        resolver.clone(),
    ));
    let tool_repo: Arc<dyn ToolRepository> = Arc::new(PgToolRepository::new(pool.clone()));
    let improvements = Arc::new(ImprovementService::new(
        Arc::new(PgImprovementRepository::new(pool.clone())),
        agents.clone(),
        resolver.clone(),
        tool_repo.clone(),
        gateway_dyn.clone(),
    ));
    let workflows = Arc::new(ishtar_scheduler::PgWorkflowRepository::new(
        pool.clone(),
        bus.clone(),
    ));
    let schedules = Arc::new(ishtar_scheduler::PgScheduleRepository::new(
        pool.clone(),
        bus.clone(),
    ));
    let config_versions = ConfigVersionService::new(Arc::new(
        PgConfigVersionRepository::new(pool.clone(), bus.clone())
            .with_agents(agent_repo.clone() as Arc<dyn ishtar_core::ports::AgentRepository>),
    ))
    .with_workflow_restore(workflows.clone())
    .with_schedule_restore(schedules.clone());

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
    .with_agents(agents)
    .with_tool_repository(tool_repo)
    .with_improvements(improvements)
    .with_workflows(workflows)
    .with_schedules(schedules)
    .with_config_versions(Arc::new(config_versions));
    router(state)
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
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

async fn send_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: &Value,
) -> (StatusCode, Value) {
    send(app, method, uri, Some(&body.to_string())).await
}

async fn version_count(pool: &PgPool, entity_type: &str, entity_id: &str) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM config_versions WHERE entity_type = $1 AND entity_id = $2",
    )
    .bind(entity_type)
    .bind(entity_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn snapshot_text(pool: &PgPool, entity_type: &str, entity_id: &str) -> String {
    let rows: Vec<String> = sqlx::query_scalar(
        "SELECT snapshot::text FROM config_versions WHERE entity_type = $1 AND entity_id = $2",
    )
    .bind(entity_type)
    .bind(entity_id)
    .fetch_all(pool)
    .await
    .unwrap();
    rows.join("\n")
}

async fn create_agent(app: &axum::Router) -> Uuid {
    let (status, body) = send_json(
        app,
        "POST",
        "/api/v1/agents",
        &json!({
            "name": "Worker",
            "instructions": "Do the thing.",
            "skill_ids": []
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create agent: {body}");
    body["id"].as_str().unwrap().parse().unwrap()
}

fn notify_def(message: &str) -> Value {
    json!({"version": 1, "steps": [
        {"id": "n1", "type": "notify", "message": message}
    ]})
}

#[sqlx::test]
async fn migration_tail_is_22_and_config_versions_exists(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let max: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    // Message deletion added 0022_message_deletion after EXT-06's 0021 tail.
    assert_eq!(max, 22);
    let table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.config_versions')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(table.is_some());
    let check: Option<i64> = sqlx::query_scalar(
        "SELECT count(*) FROM information_schema.columns \
         WHERE table_name = 'scheduled_jobs' AND column_name = 'version'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(check, Some(1));
}

#[sqlx::test]
async fn workflow_create_update_run_rollback_lifecycle(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let agent_id = create_agent(&app).await;

    let (status, workflow) = send_json(
        &app,
        "POST",
        "/api/v1/workflows",
        &json!({"name": "W-One", "definition": notify_def("hi")}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{workflow}");
    let id = workflow["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert_eq!(workflow["version"], 1);
    assert_eq!(version_count(&pool, "workflow", &id.to_string()).await, 1);

    // Update without expected_version stays compatible (existing callers).
    let (status, workflow) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/workflows/{id}"),
        &json!({"name": "W-Two"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{workflow}");
    assert_eq!(workflow["version"], 2);
    assert_eq!(version_count(&pool, "workflow", &id.to_string()).await, 2);

    // Stale expected_version on the existing write path still 409s.
    let (status, body) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/workflows/{id}"),
        &json!({"name": "W-Stale", "expected_version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");

    // List is newest-first.
    let (status, list) = send(
        &app,
        "GET",
        &format!("/api/v1/config/workflow/{id}/versions"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let versions: Vec<i64> = list["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["version"].as_i64().unwrap())
        .collect();
    assert_eq!(versions, vec![2, 1]);
    assert_eq!(list["items"][1]["snapshot"]["name"], "W-One");
    assert_eq!(list["items"][0]["actor"], "local-user");

    // Diff v1 -> v2.
    let (status, diff) = send(
        &app,
        "GET",
        &format!("/api/v1/config/workflow/{id}/diff?from=1&to=2"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert_eq!(diff["from_version"], 1);
    assert_eq!(diff["to_version"], 2);
    let patch = diff["patch"].as_array().unwrap();
    assert!(
        patch
            .iter()
            .any(|op| op["op"] == "replace" && op["path"] == "/name" && op["value"] == "W-Two"),
        "{patch:?}"
    );
    assert!(
        diff["summary"]
            .as_array()
            .unwrap()
            .iter()
            .any(|line| line.as_str().unwrap().contains("/name")),
        "{diff}"
    );

    // Run creation is telemetry: no new version, no bump.
    let (status, run) = send(
        &app,
        "POST",
        &format!("/api/v1/workflows/{id}/run"),
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(version_count(&pool, "workflow", &id.to_string()).await, 2);
    let (_, current) = send(&app, "GET", &format!("/api/v1/workflows/{id}"), None).await;
    assert_eq!(current["version"], 2);

    // Rollback v1 -> new v3; history intact.
    let (status, rolled) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/workflow/{id}/rollback"),
        &json!({"version": 1, "expected_version": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rolled}");
    assert_eq!(rolled["version"], 3);
    assert_eq!(rolled["snapshot"]["name"], "W-One");
    let (_, current) = send(&app, "GET", &format!("/api/v1/workflows/{id}"), None).await;
    assert_eq!(current["name"], "W-One");
    assert_eq!(current["version"], 3);
    assert_eq!(version_count(&pool, "workflow", &id.to_string()).await, 3);

    // Stale rollback and unknown target.
    let (status, body) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/workflow/{id}/rollback"),
        &json!({"version": 1, "expected_version": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");
    assert_eq!(body["error"]["details"]["current_version"], 3);
    let (status, body) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/workflow/{id}/rollback"),
        &json!({"version": 99, "expected_version": 3}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    let _ = agent_id;
}

#[sqlx::test]
async fn workflow_snapshots_and_events_never_contain_secrets(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let agent_id = create_agent(&app).await;
    let definition = json!({"version": 1, "steps": [
        {"id": "a", "type": "agent", "agent_id": agent_id.to_string(), "objective": "x",
         "budget": {"password": "SENTINEL-PW", "_execution_token": "SENTINEL-TOK", "keep": 1},
         "success_criteria": {"api_key": "SENTINEL-KEY", "done": true}},
    ]});

    let (status, workflow) = send_json(
        &app,
        "POST",
        "/api/v1/workflows",
        &json!({"name": "Secretful", "definition": definition}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{workflow}");
    let id = workflow["id"].as_str().unwrap().parse::<Uuid>().unwrap();

    let text = snapshot_text(&pool, "workflow", &id.to_string()).await;
    for sentinel in ["SENTINEL-PW", "SENTINEL-TOK", "SENTINEL-KEY"] {
        assert!(
            !text.contains(sentinel),
            "snapshot leaked {sentinel}: {text}"
        );
    }
    let event_text: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(payload::text, ' '), '') FROM events \
         WHERE aggregate_type = 'workflow' AND aggregate_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    for sentinel in ["SENTINEL-PW", "SENTINEL-TOK", "SENTINEL-KEY"] {
        assert!(
            !event_text.contains(sentinel),
            "event leaked {sentinel}: {event_text}"
        );
    }

    // Update, then roll back: the restored definition drops secrets.
    let (status, _) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/workflows/{id}"),
        &json!({"name": "Renamed"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, rolled) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/workflow/{id}/rollback"),
        &json!({"version": 1, "expected_version": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rolled}");
    let step_budget = &rolled["snapshot"]["definition"]["steps"][0]["budget"];
    assert_eq!(step_budget["keep"], 1);
    assert!(step_budget.get("password").is_none());
    let text = snapshot_text(&pool, "workflow", &id.to_string()).await;
    assert!(!text.contains("SENTINEL-PW"), "{text}");

    // Diff response carries no secret values either.
    let (status, diff) = send(
        &app,
        "GET",
        &format!("/api/v1/config/workflow/{id}/diff?from=1&to=3"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    let diff_text = diff.to_string();
    assert!(!diff_text.contains("SENTINEL"), "{diff_text}");
}

#[sqlx::test]
async fn schedule_lifecycle_telemetry_delete_and_rollback(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let agent_id = create_agent(&app).await;

    let (status, job) = send_json(
        &app,
        "POST",
        "/api/v1/schedules",
        &json!({
            "name": "Nightly",
            "cron": "0 9 * * *",
            "agent_id": agent_id.to_string(),
            "objective": "Do it",
            "budget": {"api_key": "SENTINEL-KEY", "max_tokens": 5}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{job}");
    let id = job["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert_eq!(job["version"], 1);
    assert_eq!(version_count(&pool, "schedule", &id.to_string()).await, 1);
    let text = snapshot_text(&pool, "schedule", &id.to_string()).await;
    assert!(!text.contains("SENTINEL-KEY"), "snapshot leaked: {text}");
    assert!(text.contains("max_tokens"), "safe keys kept: {text}");

    // Update with expected_version guard.
    let (status, job) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/schedules/{id}"),
        &json!({"name": "Nightly-2", "expected_version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{job}");
    assert_eq!(job["version"], 2);

    // Disable via the enabled toggle is a config write (v3).
    let (status, job) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/schedules/{id}"),
        &json!({"enabled": false, "expected_version": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{job}");
    assert_eq!(job["version"], 3);
    assert_eq!(job["enabled"], false);

    // Stale expected_version -> 409 version_conflict.
    let (status, body) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/schedules/{id}"),
        &json!({"name": "Nope", "expected_version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");
    assert_eq!(body["error"]["details"]["current_version"], 3);

    // Run-now and advance-after-fire are telemetry: no version bump.
    let (status, _) = send(
        &app,
        "POST",
        &format!("/api/v1/schedules/{id}/run"),
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let repo = ishtar_scheduler::PgScheduleRepository::new(pool.clone(), EventBus::new());
    repo.advance_after_fire(id, chrono::Utc::now(), chrono::Utc::now())
        .await
        .unwrap();
    assert_eq!(version_count(&pool, "schedule", &id.to_string()).await, 3);
    let (_, current) = send(&app, "GET", &format!("/api/v1/schedules/{id}"), None).await;
    assert_eq!(current["version"], 3);

    // Rollback to v1 restores name + enabled (v4).
    let (status, rolled) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/schedule/{id}/rollback"),
        &json!({"version": 1, "expected_version": 3}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rolled}");
    assert_eq!(rolled["version"], 4);
    assert_eq!(rolled["snapshot"]["name"], "Nightly");
    assert_eq!(rolled["snapshot"]["enabled"], true);
    let (_, current) = send(&app, "GET", &format!("/api/v1/schedules/{id}"), None).await;
    assert_eq!(current["name"], "Nightly");
    assert_eq!(current["enabled"], true);
    assert_eq!(current["version"], 4);

    // Delete: final snapshot appended; history stays readable.
    let (status, _) = send(&app, "DELETE", &format!("/api/v1/schedules/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(version_count(&pool, "schedule", &id.to_string()).await, 5);
    let (status, list) = send(
        &app,
        "GET",
        &format!("/api/v1/config/schedule/{id}/versions"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    assert_eq!(list["items"].as_array().unwrap().len(), 5);
    let (status, _) = send(&app, "GET", &format!("/api/v1/schedules/{id}"), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn project_lifecycle_archive_and_rollback(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());

    let (status, project) = send_json(
        &app,
        "POST",
        "/api/v1/projects",
        &json!({"name": "Atlas", "description": "Maps", "instructions": "Cite sources."}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{project}");
    let id = project["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    assert_eq!(project["version"], 1);
    assert_eq!(version_count(&pool, "project", &id.to_string()).await, 1);

    // Seed secret-bearing metadata directly, then a config write must
    // snapshot it sanitized.
    sqlx::query("UPDATE projects SET metadata = $2 WHERE id = $1")
        .bind(id)
        .bind(json!({"password": "SENTINEL-PW", "theme": "dark"}))
        .execute(&pool)
        .await
        .unwrap();
    let (status, project) = send_json(
        &app,
        "PATCH",
        &format!("/api/v1/projects/{id}"),
        &json!({"name": "Atlas II", "expected_version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{project}");
    assert_eq!(project["version"], 2);
    let text = snapshot_text(&pool, "project", &id.to_string()).await;
    assert!(!text.contains("SENTINEL-PW"), "snapshot leaked: {text}");
    assert!(text.contains("dark"), "{text}");

    // Stale project patch -> 409 version_conflict.
    let (status, body) = send_json(
        &app,
        "PATCH",
        &format!("/api/v1/projects/{id}"),
        &json!({"name": "Nope", "expected_version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");
    assert_eq!(body["error"]["details"]["current_version"], 2);

    // Archive is a config write (v3).
    let (status, project) = send(&app, "DELETE", &format!("/api/v1/projects/{id}"), None).await;
    assert_eq!(status, StatusCode::OK, "{project}");
    assert_eq!(project["version"], 3);
    assert_eq!(project["status"], "archived");

    // Rollback to v1 (v4): name/instructions/status restored.
    let (status, rolled) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/project/{id}/rollback"),
        &json!({"version": 1, "expected_version": 3}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rolled}");
    assert_eq!(rolled["version"], 4);
    assert_eq!(rolled["snapshot"]["name"], "Atlas");
    assert_eq!(rolled["snapshot"]["status"], "active");
    let (_, current) = send(&app, "GET", &format!("/api/v1/projects/{id}"), None).await;
    assert_eq!(current["name"], "Atlas");
    assert_eq!(current["status"], "active");
    assert_eq!(version_count(&pool, "project", &id.to_string()).await, 4);
}

#[sqlx::test]
async fn settings_put_get_rollback_and_secret_scrubbing(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());

    let (status, body) = send(&app, "GET", "/api/v1/config/settings/settings", None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["version"], 0);
    assert_eq!(body["values"], json!({}));

    let (status, created) = send_json(
        &app,
        "PUT",
        "/api/v1/config/settings/settings",
        &json!({
            "values": {
                "theme": "dark",
                "count": 3,
                "password": "SENTINEL-PW",
                "nested": {"api_key": "SENTINEL-KEY", "secret_ref": "ref-1"}
            },
            "expected_version": 0
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{created}");
    assert_eq!(created["version"], 1);
    assert_eq!(created["snapshot"]["theme"], "dark");
    assert!(created["snapshot"].get("password").is_none());
    assert_eq!(created["snapshot"]["nested"]["secret_ref"], "ref-1");
    assert!(created["snapshot"]["nested"].get("api_key").is_none());

    let text = snapshot_text(&pool, "settings", "settings").await;
    assert!(!text.contains("SENTINEL-PW"), "{text}");
    assert!(!text.contains("SENTINEL-KEY"), "{text}");

    let (_, current) = send(&app, "GET", "/api/v1/config/settings/settings", None).await;
    assert_eq!(current["version"], 1);
    assert_eq!(current["values"]["theme"], "dark");
    assert!(current["values"].get("password").is_none());

    // Stale put -> 409.
    let (status, body) = send_json(
        &app,
        "PUT",
        "/api/v1/config/settings/settings",
        &json!({"values": {"theme": "light"}, "expected_version": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");

    let (status, _) = send_json(
        &app,
        "PUT",
        "/api/v1/config/settings/settings",
        &json!({"values": {"theme": "light"}, "expected_version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let (status, rolled) = send_json(
        &app,
        "POST",
        "/api/v1/config/settings/settings/rollback",
        &json!({"version": 1, "expected_version": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{rolled}");
    assert_eq!(rolled["version"], 3);
    let (_, current) = send(&app, "GET", "/api/v1/config/settings/settings", None).await;
    assert_eq!(current["values"]["theme"], "dark");
    assert_eq!(current["values"]["count"], 3);
    assert_eq!(current["version"], 3);

    // Wrong singleton id -> 404; unknown version -> 422/404 per route.
    let (status, _) = send(&app, "GET", "/api/v1/config/settings/other/versions", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn agent_read_model_and_ext01_rollback(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());

    let (status, agent) = send_json(
        &app,
        "POST",
        "/api/v1/agents",
        &json!({
            "name": "Researcher",
            "instructions": "V1 instructions.",
            "skill_ids": [],
            "permissions": {"allow": ["web.search"]},
            "limits": {"max_tokens": 100}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{agent}");
    let id = agent["id"].as_str().unwrap().parse::<Uuid>().unwrap();

    let (status, agent) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/agents/{id}"),
        &json!({
            "expected_version": 1,
            "instructions": "V2 instructions.",
            "permissions": {"allow": ["artifact.create"]}
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{agent}");
    assert_eq!(agent["version"], 2);

    // Unified read model: agent_versions, actor unknown, no dup rows.
    let (status, list) = send(
        &app,
        "GET",
        &format!("/api/v1/config/agent/{id}/versions"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{list}");
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["version"], 2);
    assert_eq!(items[0]["actor"], "unknown");
    assert_eq!(items[0]["snapshot"]["instructions"], "V2 instructions.");
    assert_eq!(version_count(&pool, "agent", &id.to_string()).await, 0);

    // Diff through the same read model.
    let (status, diff) = send(
        &app,
        "GET",
        &format!("/api/v1/config/agent/{id}/diff?from=1&to=2"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{diff}");
    assert!(
        diff["patch"]
            .as_array()
            .unwrap()
            .iter()
            .any(|op| op["path"] == "/instructions"),
        "{diff}"
    );

    // Rollback delegates to EXT-01: proposable fields restored,
    // current permissions preserved, history grows to v3.
    let (status, agent) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/agent/{id}/rollback"),
        &json!({"version": 1, "expected_version": 2}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{agent}");
    assert_eq!(agent["version"], 3);
    assert_eq!(agent["instructions"], "V1 instructions.");
    assert_eq!(agent["permissions"], json!({"allow": ["artifact.create"]}));
    assert_eq!(version_count(&pool, "agent", &id.to_string()).await, 0);
}

#[sqlx::test]
async fn config_validation_errors(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let unknown = Uuid::now_v7();

    let (status, body) = send(&app, "GET", "/api/v1/config/bogus/some-id/versions", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    let (status, body) = send(
        &app,
        "GET",
        "/api/v1/config/workflow/not-a-uuid/versions",
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, _) = send(
        &app,
        "GET",
        &format!("/api/v1/config/workflow/{unknown}/versions"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let (status, body) = send(
        &app,
        "GET",
        &format!("/api/v1/config/workflow/{unknown}/versions/0"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    // Diff without params -> 422.
    let (status, _) = send(
        &app,
        "GET",
        &format!("/api/v1/config/workflow/{unknown}/diff"),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // Rollback without expected_version -> 422 (required on new endpoints).
    let (status, body) = send_json(
        &app,
        "POST",
        &format!("/api/v1/config/workflow/{unknown}/rollback"),
        &json!({"version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["details"]["field"], "expected_version");

    // Settings PUT with non-object values -> 422.
    let (status, _) = send_json(
        &app,
        "PUT",
        "/api/v1/config/settings/settings",
        &json!({"values": [1, 2], "expected_version": 0}),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test]
async fn concurrent_rollbacks_only_one_wins(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = boot(pool.clone());
    let _ = create_agent(&app).await;

    let (status, workflow) = send_json(
        &app,
        "POST",
        "/api/v1/workflows",
        &json!({"name": "Race", "definition": notify_def("hi")}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{workflow}");
    let id = workflow["id"].as_str().unwrap().parse::<Uuid>().unwrap();
    let (status, workflow) = send_json(
        &app,
        "PUT",
        &format!("/api/v1/workflows/{id}"),
        &json!({"name": "Race-2"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{workflow}");

    let uri = format!("/api/v1/config/workflow/{id}/rollback");
    let payload = json!({"version": 1, "expected_version": 2}).to_string();
    let first = app.clone().oneshot(request("POST", &uri, Some(&payload)));
    let second = app.clone().oneshot(request("POST", &uri, Some(&payload)));
    let (first, second) = tokio::join!(first, second);
    let statuses = [first.unwrap().status(), second.unwrap().status()];
    let oks = statuses.iter().filter(|s| **s == StatusCode::OK).count();
    let conflicts = statuses
        .iter()
        .filter(|s| **s == StatusCode::CONFLICT)
        .count();
    assert_eq!((oks, conflicts), (1, 1), "statuses: {statuses:?}");
    assert_eq!(version_count(&pool, "workflow", &id.to_string()).await, 3);
    let (_, current) = send(&app, "GET", &format!("/api/v1/workflows/{id}"), None).await;
    assert_eq!(current["version"], 3);

    let _ = Duration::from_secs(1);
}
