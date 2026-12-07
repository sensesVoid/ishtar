//! AGT-04 API tests: create/list/get/cancel/retry/events/executions/
//! tool-calls; `202`; `Idempotency-Key` replay; `task.created`;
//! invalid objective; invalid transition; version conflict; `404`;
//! filters; cancelled interrupt. Real Postgres + fake gateway.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, ModelGateway, ModelSummary, PromptReceipt, ProviderSummary,
};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgExecutionRepository, PgMessageRepository,
    PgProjectRepository, PgReadiness, PgSessionRepository, PgTaskRepository, PgToolCallRepository,
};
use ishtar_domain::task::TaskStatus;
use ishtar_events::{EventBus, PgEventStore};
use ishtar_orchestrator::TaskService;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Default)]
struct FakeGateway {
    interrupts: AtomicUsize,
    sender: Option<tokio::sync::broadcast::Sender<GatewayEvent>>,
}

#[async_trait::async_trait]
impl ModelGateway for FakeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Ok(GatewayHealth {
            version: "fake".into(),
            urls: vec![],
        })
    }
    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn create_session(
        &self,
        _r: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        Ok(GatewaySession {
            id: "s".into(),
            title: None,
            model_provider: None,
            model_id: None,
            raw: json!({}),
        })
    }
    async fn archive_session(&self, _s: &str) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn prompt(
        &self,
        session_id: &str,
        _r: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        Ok(PromptReceipt {
            message_id: "m".into(),
            session_id: session_id.into(),
            raw: json!({}),
        })
    }
    async fn interrupt(&self, _s: &str) -> Result<(), GatewayError> {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn messages(&self, _s: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        Ok(vec![])
    }
    async fn set_instructions(
        &self,
        _s: &str,
        _e: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
        match &self.sender {
            Some(sender) => sender.subscribe(),
            None => tokio::sync::broadcast::channel(16).0.subscribe(),
        }
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn state(pool: PgPool, gateway: Arc<FakeGateway>) -> AppState {
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let tasks = Arc::new(TaskService::new(
        PgTaskRepository::new(pool.clone(), bus.clone()),
        PgExecutionRepository::new(pool.clone()),
        PgToolCallRepository::new(pool.clone()),
    ));
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let gateway_dyn: Arc<dyn ModelGateway> = gateway;
    AppState::new(
        settings(),
        readiness,
        projects,
        Arc::new(PgSessionRepository::new(pool.clone(), bus.clone())),
        Arc::new(PgMessageRepository::new(pool.clone(), bus.clone())),
        gateway_dyn,
        artifacts,
        events,
        bus,
    )
    .with_tasks(tasks)
}

async fn insert_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'Do.')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn insert_project(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO projects (id, name) VALUES ($1, 'P')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap()
}

fn req(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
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
    let response = app.clone().oneshot(req(method, uri, body)).await.unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn send_with_headers(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> (StatusCode, Value) {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer test-token");
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    for (k, v) in headers {
        builder = builder.header(*k, *v);
    }
    let response = app
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.unwrap_or_default().to_owned()))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

fn task_body(agent_id: Uuid, objective: &str) -> String {
    json!({"agent_id": agent_id, "objective": objective}).to_string()
}

async fn create_task(app: &axum::Router, agent_id: Uuid, objective: &str) -> Value {
    let (status, value) = send(
        app,
        "POST",
        "/api/v1/tasks",
        Some(&task_body(agent_id, objective)),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "create body: {value}");
    value
}

// ---------- create ----------

#[sqlx::test]
async fn create_202_defaults_task_created_event_and_validation(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), Arc::new(FakeGateway::default())));
    let agent_id = insert_agent(&pool).await;
    let project_id = insert_project(&pool).await;

    let (status, created) = send(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(
            &json!({
                "project_id": project_id,
                "agent_id": agent_id,
                "objective": "Summarize the repo"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(created["status"], "CREATED");
    assert_eq!(created["version"], 1);
    assert_eq!(created["success_criteria"], json!({}));
    assert_eq!(created["budget"], json!({}));
    assert_eq!(created["usage"], json!({}));
    assert_eq!(created["agent_id"], json!(agent_id));
    assert_eq!(created["project_id"], json!(project_id));
    let id = created["id"].as_str().unwrap().to_owned();

    let created_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'task.created' AND aggregate_id = $1",
    )
    .bind(Uuid::parse_str(&id).unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(created_events, 1);

    // invalid objective
    for objective in ["", "   ", &"x".repeat(8001)] {
        let (status, body) = send(
            &app,
            "POST",
            "/api/v1/tasks",
            Some(&task_body(agent_id, objective)),
        )
        .await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{objective}");
        assert_eq!(body["error"]["code"], "validation_error");
    }
    // objective required
    let (status, _) = send(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(&json!({"agent_id": agent_id}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // agent id required
    let (status, _) = send(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(&json!({"objective": "x"}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // unknown agent
    let (status, body) = send(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(&task_body(Uuid::now_v7(), "x")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    // explicitly provided success_criteria/budget are honoured
    let (status, created2) = send(
        &app, "POST", "/api/v1/tasks",
        Some(&json!({"agent_id": agent_id, "objective": "y", "success_criteria": {"min_artifacts": 1}, "budget": {"max_tokens": 5}}).to_string()),
    ).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(created2["success_criteria"], json!({"min_artifacts": 1}));
    assert_eq!(created2["budget"], json!({"max_tokens": 5}));
}

#[sqlx::test]
async fn idempotency_key_replay_returns_original_no_duplicates(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), Arc::new(FakeGateway::default())));
    let agent_id = insert_agent(&pool).await;

    let body = task_body(agent_id, "Original");
    let (status1, first) = send_with_headers(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(&body),
        &[("Idempotency-Key", "abc-123")],
    )
    .await;
    assert_eq!(status1, StatusCode::ACCEPTED);
    let events_after_first: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&pool)
        .await
        .unwrap();

    let (status2, replay) = send_with_headers(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(&task_body(agent_id, "Different")),
        &[("Idempotency-Key", "abc-123")],
    )
    .await;
    assert_eq!(status2, StatusCode::ACCEPTED);
    assert_eq!(replay, first, "replay returns original task");
    let events_after_replay: i64 = sqlx::query_scalar("SELECT count(*) FROM events")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(events_after_replay, events_after_first);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);

    // no key => create normally
    let _ = create_task(&app, agent_id, "Other").await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM tasks")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);
}

// ---------- list/get ----------

#[sqlx::test]
async fn list_filters_and_get_and_404(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), Arc::new(FakeGateway::default())));
    let agent_a = insert_agent(&pool).await;
    let agent_b = insert_agent(&pool).await;
    let project = insert_project(&pool).await;

    let t1 = create_task(&app, agent_a, "a").await;
    let _t2 = create_task(&app, agent_b, "b").await;

    // project-specific create
    let (status, t3) = send(
        &app,
        "POST",
        "/api/v1/tasks",
        Some(&json!({"agent_id": agent_a, "objective": "c", "project_id": project}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let t3_id = t3["id"].as_str().unwrap().to_owned();
    let (_, _) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{t3_id}/cancel"),
        Some("{}"),
    )
    .await;

    let (_, list) = send(&app, "GET", "/api/v1/tasks", None).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 3);

    let (_, list) = send(
        &app,
        "GET",
        &format!("/api/v1/tasks?agent_id={agent_a}"),
        None,
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 2);

    let (_, list) = send(
        &app,
        "GET",
        &format!("/api/v1/tasks?project_id={project}"),
        None,
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);

    let (_, list) = send(&app, "GET", "/api/v1/tasks?status=CANCELLED", None).await;
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], t3["id"]);

    let (_, list) = send(
        &app,
        "GET",
        &format!("/api/v1/tasks?status=CANCELLED&agent_id={agent_a}&project_id={project}"),
        None,
    )
    .await;
    assert_eq!(list["items"].as_array().unwrap().len(), 1);

    // status validation
    let (status, _) = send(&app, "GET", "/api/v1/tasks?status=bogus", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(&app, "GET", "/api/v1/tasks?status=created", None).await;
    assert_eq!(status, StatusCode::OK); // case-insensitive parse

    // get
    let id = t1["id"].as_str().unwrap();
    let (status, fetched) = send(&app, "GET", &format!("/api/v1/tasks/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["id"], t1["id"]);

    // 404s
    let missing = Uuid::now_v7();
    for (method, uri, body) in [
        ("GET", format!("/api/v1/tasks/{missing}"), None),
        (
            "POST",
            format!("/api/v1/tasks/{missing}/cancel"),
            Some("{}".to_owned()),
        ),
        (
            "POST",
            format!("/api/v1/tasks/{missing}/retry"),
            Some("{}".to_owned()),
        ),
        ("GET", format!("/api/v1/tasks/{missing}/events"), None),
        ("GET", format!("/api/v1/tasks/{missing}/executions"), None),
        ("GET", format!("/api/v1/executions/{missing}"), None),
        (
            "GET",
            format!("/api/v1/executions/{missing}/tool-calls"),
            None,
        ),
    ] {
        let (status, body_val) = send(&app, method, &uri, body.as_deref()).await;
        assert_eq!(
            status,
            StatusCode::NOT_FOUND,
            "{method} {uri} -> {body_val}"
        );
    }
}

// ---------- cancel ----------

#[sqlx::test]
async fn cancel_idempotent_invalid_transition_version_conflict_and_interrupt(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = Arc::new(FakeGateway::default());
    let app = router(state(pool.clone(), gateway.clone()));
    let agent_id = insert_agent(&pool).await;

    let created = create_task(&app, agent_id, "x").await;
    let id = created["id"].as_str().unwrap().to_owned();

    // empty body + {} accepted
    let (status, cancelled) = send(&app, "POST", &format!("/api/v1/tasks/{id}/cancel"), None).await;
    assert_eq!(status, StatusCode::OK, "{cancelled}");
    assert_eq!(cancelled["status"], "CANCELLED");
    let version = cancelled["version"].as_i64().unwrap();

    let events_after_first: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE aggregate_id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();

    // replays return current; no duplicated event
    let (status, again) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id}/cancel"),
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again, cancelled);
    let (status, again2) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id}/cancel"),
        Some(&json!({"expected_version": version}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(again2, cancelled);
    let events_after_replays: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE aggregate_id = $1")
            .bind(Uuid::parse_str(&id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(events_after_first, events_after_replays);

    // invalid transition (CANCELLED is not `invalid`—already-cancelled
    // returns current; check a `COMPLETED` task instead).
    let completed = create_task(&app, agent_id, "y").await;
    let cid = completed["id"].as_str().unwrap().to_owned();
    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    tasks
        .transition(
            Uuid::parse_str(&cid).unwrap(),
            TaskStatus::Planning,
            json!({}),
        )
        .await
        .unwrap();
    tasks
        .transition(Uuid::parse_str(&cid).unwrap(), TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(
            Uuid::parse_str(&cid).unwrap(),
            TaskStatus::Running,
            json!({}),
        )
        .await
        .unwrap();
    tasks
        .transition(
            Uuid::parse_str(&cid).unwrap(),
            TaskStatus::Validating,
            json!({}),
        )
        .await
        .unwrap();
    tasks
        .transition(
            Uuid::parse_str(&cid).unwrap(),
            TaskStatus::Completed,
            json!({}),
        )
        .await
        .unwrap();
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{cid}/cancel"),
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "invalid_transition");

    // version conflict
    let created3 = create_task(&app, agent_id, "z").await;
    let id3 = created3["id"].as_str().unwrap().to_owned();
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id3}/cancel"),
        Some(&json!({"expected_version": 99}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "version_conflict");
    let details = body["error"]["details"].clone();
    assert_eq!(details["current_version"], 1);

    // 422 on malformed
    let (status, _) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id3}/cancel"),
        Some("{not json"),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    let (status, _) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id3}/cancel"),
        Some(r#"{"expected_version":"x"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);

    // interrupt on in-flight execution
    let created4 = create_task(&app, agent_id, "w").await;
    let id4 = created4["id"].as_str().unwrap().to_owned();
    let uid4 = Uuid::parse_str(&id4).unwrap();
    tasks
        .transition(uid4, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(uid4, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(uid4, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    let executions = PgExecutionRepository::new(pool.clone());
    let execution = executions.create_next(uid4).await.unwrap();
    executions
        .set_opencode_session_id(execution.id, "ses_live")
        .await
        .unwrap();
    let interrupts_before = gateway.interrupts.load(Ordering::SeqCst);
    let (status, _) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id4}/cancel"),
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        gateway.interrupts.load(Ordering::SeqCst) > interrupts_before,
        "interrupt attempted"
    );
}

// ---------- retry ----------

#[sqlx::test]
async fn retry_failed_expired_version_conflict_invalid_keeps_history(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), Arc::new(FakeGateway::default())));
    let agent_id = insert_agent(&pool).await;

    let created = create_task(&app, agent_id, "x").await;
    let id = created["id"].as_str().unwrap().to_owned();
    let uid = Uuid::parse_str(&id).unwrap();

    // invalid from CREATED
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id}/retry"),
        Some("{}"),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "invalid_transition");

    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    let executions = PgExecutionRepository::new(pool.clone());
    tasks
        .transition(uid, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(uid, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(uid, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    let exec1 = executions.create_next(uid).await.unwrap();
    executions
        .finish(
            exec1.id,
            ishtar_domain::task::ExecutionStatus::Failed,
            json!({}),
            Some(json!({"code":"x","message":"y"})),
        )
        .await
        .unwrap();
    tasks
        .transition(
            uid,
            TaskStatus::Failed,
            json!({"error":{"code":"x","message":"y"}}),
        )
        .await
        .unwrap();

    let failed = tasks.get(uid).await.unwrap().unwrap();
    let version = failed.version;

    // stale expected_version
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id}/retry"),
        Some(&json!({"expected_version": version - 1}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["code"], "version_conflict");
    assert_eq!(body["error"]["details"]["current_version"], version);

    // retry ok
    let (status, retried) = send(
        &app,
        "POST",
        &format!("/api/v1/tasks/{id}/retry"),
        Some(&json!({"expected_version": version}).to_string()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{retried}");
    assert_eq!(retried["status"], "READY");
    assert_eq!(retried["version"], version + 1);
    assert!(retried["error"].is_null());
    assert!(retried["ended_at"].is_null());
    // return current task after retry
    let (_, fetched) = send(&app, "GET", &format!("/api/v1/tasks/{id}"), None).await;
    assert_eq!(fetched, retried);

    // previous executions preserved
    let (_, execs) = send(&app, "GET", &format!("/api/v1/tasks/{id}/executions"), None).await;
    let items = execs["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["attempt"], 1);
    assert_eq!(items[0]["status"], "FAILED");
}

// ---------- events ----------

#[sqlx::test]
async fn events_ascending_seq_after_filters_task_execution_tool(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), Arc::new(FakeGateway::default())));
    let agent_id = insert_agent(&pool).await;

    let task = create_task(&app, agent_id, "x").await;
    let id = task["id"].as_str().unwrap().to_owned();
    let uid = Uuid::parse_str(&id).unwrap();
    let other = create_task(&app, agent_id, "y").await;
    let other_id = Uuid::parse_str(other["id"].as_str().unwrap()).unwrap();

    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    tasks
        .transition(uid, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(other_id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(uid, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(uid, TaskStatus::Running, json!({}))
        .await
        .unwrap();

    let executions = PgExecutionRepository::new(pool.clone());
    let execution = executions.create_next(uid).await.unwrap();
    let _other_exec = executions.create_next(other_id).await.unwrap();

    let event_store = PgEventStore::new(pool.clone(), EventBus::new());
    ishtar_core::ports::EventStore::append(
        &event_store,
        ishtar_core::ports::NewEvent::new(
            "execution.started",
            ishtar_protocol::AggregateRef {
                r#type: "execution".into(),
                id: execution.id,
            },
            json!({"execution_id": execution.id, "task_id": uid, "agent_id": agent_id}),
        ),
    )
    .await
    .unwrap();
    ishtar_core::ports::EventStore::append(
        &event_store,
        ishtar_core::ports::NewEvent::new(
            "tool_call.completed",
            ishtar_protocol::AggregateRef { r#type: "execution".into(), id: execution.id },
            json!({"execution_id": execution.id, "task_id": uid, "tool_key": "artifact.create", "result": {"artifact_id": Uuid::now_v7()}}),
        ),
    ).await.unwrap();

    let (_, events) = send(&app, "GET", &format!("/api/v1/tasks/{id}/events"), None).await;
    let items = events["items"].as_array().unwrap();
    let seqs: Vec<i64> = items.iter().map(|e| e["seq"].as_i64().unwrap()).collect();
    let mut sorted = seqs.clone();
    sorted.sort();
    assert_eq!(seqs, sorted, "ascending seq");
    let types: Vec<&str> = items.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert!(types.contains(&"task.created"));
    assert!(types.contains(&"task.status_changed"));
    assert!(types.contains(&"execution.started"));
    assert!(types.contains(&"tool_call.completed"));
    // no other task's events
    for event in items {
        let etype = event["type"].as_str().unwrap();
        let task_match = event["data"]["task_id"].as_str() == Some(id.as_str())
            || event["aggregate"]["id"].as_str() == Some(id.as_str());
        let exec_match = event["data"]["task_id"].as_str() == Some(id.as_str());
        assert!(task_match || exec_match, "unrelated event {etype}: {event}");
    }
    let total = seqs.len();

    // strictly seq > after
    let mid = seqs[total / 2];
    let (_, rest) = send(
        &app,
        "GET",
        &format!("/api/v1/tasks/{id}/events?after={mid}"),
        None,
    )
    .await;
    let rest_items = rest["items"].as_array().unwrap();
    assert!(rest_items.iter().all(|e| e["seq"].as_i64().unwrap() > mid));
    let rest_seqs: Vec<i64> = rest_items
        .iter()
        .map(|e| e["seq"].as_i64().unwrap())
        .collect();
    let expected: Vec<i64> = seqs.iter().copied().filter(|s| *s > mid).collect();
    assert_eq!(rest_seqs, expected);

    // after=0 returns everything; after=last returns nothing
    let (_, all) = send(
        &app,
        "GET",
        &format!("/api/v1/tasks/{id}/events?after=0"),
        None,
    )
    .await;
    assert_eq!(all["items"].as_array().unwrap().len(), total);
    let last = *seqs.last().unwrap();
    let (_, none) = send(
        &app,
        "GET",
        &format!("/api/v1/tasks/{id}/events?after={last}"),
        None,
    )
    .await;
    assert!(none["items"].as_array().unwrap().is_empty());
}

// ---------- executions + tool calls ----------

#[sqlx::test]
async fn execution_get_tool_calls_list_all_attempts(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), Arc::new(FakeGateway::default())));
    let agent_id = insert_agent(&pool).await;

    let task = create_task(&app, agent_id, "x").await;
    let uid = Uuid::parse_str(task["id"].as_str().unwrap()).unwrap();
    let executions = PgExecutionRepository::new(pool.clone());
    let tool_calls = PgToolCallRepository::new(pool.clone());

    let e1 = executions.create_next(uid).await.unwrap();
    tool_calls
        .record_started(
            e1.id,
            "artifact.create",
            Some(json!({"name":"a"})),
            Some("low".into()),
            Some("call1".into()),
        )
        .await
        .unwrap();
    tool_calls
        .record_completed(
            e1.id,
            "artifact.create",
            None,
            Some(json!({"artifact_id": Uuid::now_v7()})),
            Some("call1".into()),
            None,
        )
        .await
        .unwrap();
    tool_calls
        .record_failed(
            e1.id,
            "web.search",
            Some(json!({"query":"x"})),
            Some("boom".into()),
            Some("call2".into()),
            Some("medium".into()),
        )
        .await
        .unwrap();
    executions
        .finish(
            e1.id,
            ishtar_domain::task::ExecutionStatus::Failed,
            json!({"tokens":1}),
            Some(json!({"code":"x","message":"y"})),
        )
        .await
        .unwrap();

    let e2 = executions.create_next(uid).await.unwrap();
    executions
        .finish(
            e2.id,
            ishtar_domain::task::ExecutionStatus::Succeeded,
            json!({}),
            None,
        )
        .await
        .unwrap();

    // GET /executions/{id}
    let (status, exec) = send(&app, "GET", &format!("/api/v1/executions/{}", e1.id), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(exec["id"], json!(e1.id));
    assert_eq!(exec["attempt"], 1);
    assert_eq!(exec["status"], "FAILED");
    assert_eq!(exec["error"]["code"], "x");
    assert!(!exec["ended_at"].is_null());

    // GET /executions/{id}/tool-calls
    let (status, calls) = send(
        &app,
        "GET",
        &format!("/api/v1/executions/{}/tool-calls", e1.id),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = calls["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    let completed = items
        .iter()
        .find(|c| c["tool_key"] == "artifact.create")
        .unwrap();
    assert_eq!(completed["status"], "succeeded");
    assert!(completed["result"].is_object(), "output persisted");
    assert_eq!(completed["risk"], "low");
    let failed = items
        .iter()
        .find(|c| c["tool_key"] == "web.search")
        .unwrap();
    assert_eq!(failed["status"], "failed");
    assert_eq!(failed["error"], json!("boom"));
    assert_eq!(failed["risk"], "medium");
    assert!(completed["approval_id"].is_null());

    // prior attempts + current; no history deletion
    let (_, execs) = send(
        &app,
        "GET",
        &format!("/api/v1/tasks/{}/executions", task["id"].as_str().unwrap()),
        None,
    )
    .await;
    let attempts: Vec<i64> = execs["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["attempt"].as_i64().unwrap())
        .collect();
    assert_eq!(attempts, vec![1, 2]);
}
