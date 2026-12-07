//! Generative-action gateway HTTP tests (GUI-04): validated dispatch of
//! FilterTable / RefreshData / ExportTable / SubmitForm against a real
//! Postgres (one isolated database per test), with the embedded OpenUI
//! contract. Messages are seeded through the repositories with an
//! `openui` part carrying OpenUI Lang source, exactly the shape GUI-03
//! renders and GUI-06 will persist.

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, to_bytes};
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, MessageRepository, ModelGateway, ModelSummary,
    ProjectRepository, PromptReceipt, ProviderSummary, SessionRepository,
};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgAuditRepository, PgMessageRepository, PgProjectRepository,
    PgReadiness, PgSessionRepository,
};
use ishtar_domain::message::{
    MessageRole, MessageStatus, NewMessage, NewMessagePart, OutputMode, PartType,
};
use ishtar_domain::project::NewProject;
use ishtar_domain::session::{NewSession, SessionStatus};
use ishtar_events::{EventBus, PgEventStore};
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

const VERSION_JSON: &str = include_str!("../../../contracts/openui/version.json");

fn registry_hash() -> String {
    let version: Value = serde_json::from_str(VERSION_JSON).unwrap();
    version["hash"].as_str().unwrap().to_owned()
}

#[derive(Clone)]
struct StubGateway {
    sender: tokio::sync::broadcast::Sender<GatewayEvent>,
}

impl StubGateway {
    fn new() -> Self {
        let (sender, _) = tokio::sync::broadcast::channel(16);
        Self { sender }
    }
    fn unavailable<T>() -> Result<T, GatewayError> {
        Err(GatewayError::Unavailable("stub gateway".to_owned()))
    }
}

#[async_trait::async_trait]
impl ModelGateway for StubGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Self::unavailable()
    }
    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
        Self::unavailable()
    }
    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        Self::unavailable()
    }
    async fn create_session(
        &self,
        request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        Ok(GatewaySession {
            id: "ses_stub_1".to_owned(),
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
            message_id: "msg_stub_1".to_owned(),
            session_id: session_id.to_owned(),
            raw: json!({}),
        })
    }
    async fn interrupt(&self, _session_id: &str) -> Result<(), GatewayError> {
        Self::unavailable()
    }
    async fn messages(&self, _session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        Self::unavailable()
    }
    async fn set_instructions(
        &self,
        _session_id: &str,
        _entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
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

fn temp_data_dir() -> PathBuf {
    std::env::temp_dir().join(format!("ishtar-generative-test-{}", Uuid::now_v7()))
}

fn state(pool: PgPool, bus: EventBus, data_dir: PathBuf, with_audit: bool) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(data_dir)),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let app = AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        Arc::new(StubGateway::new()),
        artifacts,
        events,
        bus.clone(),
    );
    if with_audit {
        app.with_audit_repository(Arc::new(PgAuditRepository::new(pool, bus)))
    } else {
        app
    }
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn post_action(body: &Value) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/generative/actions")
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn action_body(message_id: Uuid, action: &str, args: Value) -> Value {
    json!({
        "message_id": message_id,
        "registry_hash": registry_hash(),
        "action": action,
        "args": args,
    })
}

const DASHBOARD_SOURCE: &str = r#"root = Stack([table, form], "md")
table = DataTable("t1", [{key: "name", label: "Name"}, {key: "region", label: "Region"}], [{name: "alpha", region: "EMEA"}, {name: "beta", region: "APAC"}, {name: "gamma", region: "EMEA"}])
form = Form("project-form", [{name: "title", label: "Title", kind: "text", required: true}])"#;

/// Seed a project + session + one completed assistant message. When
/// `openui` is true the message carries a single `openui` part with the
/// dashboard source; otherwise it carries a plain text part.
async fn seed(pool: &PgPool, bus: &EventBus, openui: bool) -> (Uuid, Uuid) {
    let projects = PgProjectRepository::new(pool.clone(), bus.clone());
    let project = projects
        .create(NewProject {
            name: "Atlas".to_owned(),
            description: None,
            instructions: String::new(),
        })
        .await
        .unwrap();

    let sessions = PgSessionRepository::new(pool.clone(), bus.clone());
    let session = sessions
        .create(NewSession {
            project_id: Some(project.id),
            title: "Generative seed".to_owned(),
            opencode_session_id: Some(format!("ses_seed_{}", Uuid::now_v7())),
            model_provider: Some("fake".to_owned()),
            model_id: Some("fast".to_owned()),
            status: SessionStatus::Active,
            metadata: json!({}),
        })
        .await
        .unwrap();

    let messages = PgMessageRepository::new(pool.clone(), bus.clone());
    let (part_type, content) = if openui {
        (
            PartType::Openui,
            json!({"text": DASHBOARD_SOURCE, "status": "completed"}),
        )
    } else {
        (
            PartType::Text,
            json!({"text": "plain answer", "status": "completed"}),
        )
    };
    let message = messages
        .create_message(NewMessage {
            session_id: session.id,
            opencode_message_id: Some(format!("msg_seed_{}", Uuid::now_v7())),
            role: MessageRole::Assistant,
            status: MessageStatus::Completed,
            model_provider: Some("fake".to_owned()),
            model_id: Some("fast".to_owned()),
            attempt: 1,
            output_mode: if openui {
                OutputMode::Openui
            } else {
                OutputMode::Text
            },
            content: json!({}),
            parts: vec![NewMessagePart {
                ordinal: 0,
                part_type,
                content,
                metadata: json!({}),
            }],
        })
        .await
        .unwrap();
    (project.id, message.id)
}

async fn audit_count(pool: &PgPool) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE action = 'openui.action'")
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn event_count(pool: &PgPool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM events WHERE type = $1")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn valid_filter_table_executes_audits_and_emits_event(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "FilterTable",
            json!({"tableId": "t1", "column": "region", "value": "EMEA"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], "ok");
    assert_eq!(body["result"]["count"], 2);
    let rows = body["result"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["name"], "alpha");
    assert_eq!(rows[1]["name"], "gamma");
    assert_eq!(body["result"]["tableId"], "t1");

    // Every dispatched call audits and emits openui.action (persisted
    // before broadcast, asserted here via the durable log).
    assert_eq!(audit_count(&pool).await, 1);
    assert_eq!(event_count(&pool, "openui.action").await, 1);
    let audit_action: String =
        sqlx::query_scalar("SELECT action FROM audit_logs ORDER BY created_at DESC LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audit_action, "openui.action");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn unknown_action_returns_422_unknown_action(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "DropEverything",
            json!({}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "unknown_action");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn stale_registry_hash_returns_409(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    let mut body = action_body(
        message_id,
        "FilterTable",
        json!({"tableId": "t1", "column": "region", "value": "EMEA"}),
    );
    body["registry_hash"] =
        json!("sha256:0000000000000000000000000000000000000000000000000000000000000000");
    let response = app.oneshot(post_action(&body)).await.unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "registry_version_mismatch");
    assert_eq!(body["error"]["details"]["expected"], registry_hash());
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn bad_args_returns_422_with_json_path(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    // Missing required `value`.
    let response = app
        .clone()
        .oneshot(post_action(&action_body(
            message_id,
            "FilterTable",
            json!({"tableId": "t1", "column": "region"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "invalid_action_args");
    let path = body["error"]["details"]["path"].as_str().unwrap_or("");
    assert!(path.contains("value"), "path should name the field: {body}");

    // Wrong-typed arg.
    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "RefreshData",
            json!({"queryId": 42}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "invalid_action_args");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn export_table_creates_csv_artifact_and_emits_events(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (project_id, message_id) = seed(&pool, &bus, true).await;

    let response = app
        .clone()
        .oneshot(post_action(&action_body(
            message_id,
            "ExportTable",
            json!({"tableId": "t1", "filename": "regions.csv"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], "ok");
    let artifact_id = body["result"]["artifact_id"]
        .as_str()
        .expect("artifact_id in result")
        .to_owned();
    assert_eq!(body["result"]["artifact"]["id"], artifact_id);
    assert_eq!(body["result"]["artifact"]["name"], "regions.csv");
    assert_eq!(body["result"]["artifact"]["mime"], "text/csv");
    assert_eq!(
        body["result"]["artifact"]["project_id"],
        project_id.to_string()
    );

    // The artifact row and the artifact.created event are durable.
    assert_eq!(event_count(&pool, "artifact.created").await, 1);
    assert_eq!(event_count(&pool, "openui.action").await, 1);
    assert_eq!(audit_count(&pool).await, 1);

    // Downloading the artifact yields the CSV with header + all rows.
    let download = app
        .oneshot(
            Request::builder()
                .method("GET")
                .uri(format!("/api/v1/artifacts/{artifact_id}/download"))
                .header("authorization", "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    let bytes = to_bytes(download.into_body(), usize::MAX).await.unwrap();
    let csv = String::from_utf8(bytes.to_vec()).unwrap();
    assert_eq!(
        csv.lines().collect::<Vec<_>>(),
        vec!["name,region", "alpha,EMEA", "beta,APAC", "gamma,EMEA"]
    );
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn submit_form_returns_values_without_side_effects(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    let response = app
        .clone()
        .oneshot(post_action(&action_body(
            message_id,
            "SubmitForm",
            json!({"formId": "project-form", "values": {"title": "Plan"}}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["result"]["formId"], "project-form");
    assert_eq!(body["result"]["values"]["title"], "Plan");

    // No artifact, no domain mutation beyond audit + openui.action.
    let artifacts: i64 = sqlx::query_scalar("SELECT count(*) FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(artifacts, 0);
    assert_eq!(audit_count(&pool).await, 1);
    assert_eq!(event_count(&pool, "openui.action").await, 1);

    // A missing required field is rejected against the form schema.
    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "SubmitForm",
            json!({"formId": "project-form", "values": {}}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "invalid_action_args");
    let path = body["error"]["details"]["path"].as_str().unwrap_or("");
    assert!(path.contains("title"), "path should name the field: {body}");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn refresh_data_runs_only_allowlisted_queries(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (project_id, message_id) = seed(&pool, &bus, true).await;

    for (query_id, key) in [
        ("projects.summary", "projects"),
        ("artifacts.list", "artifacts"),
        ("sessions.recent", "sessions"),
    ] {
        let response = app
            .clone()
            .oneshot(post_action(&action_body(
                message_id,
                "RefreshData",
                json!({"queryId": query_id}),
            )))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "{query_id}");
        let body = body_json(response).await;
        assert_eq!(body["result"]["queryId"], query_id);
        assert!(
            body["result"][key].is_array(),
            "{query_id} missing {key} list: {body}"
        );
        if query_id == "projects.summary" {
            let projects = body["result"]["projects"].as_array().unwrap();
            assert!(
                projects
                    .iter()
                    .any(|p| p["id"] == project_id.to_string() && p["name"] == "Atlas"),
                "seeded project in summary: {body}"
            );
        }
        if query_id == "sessions.recent" {
            let sessions = body["result"]["sessions"].as_array().unwrap();
            assert!(
                sessions.iter().any(|s| s["title"] == "Generative seed"),
                "seeded session in recent list: {body}"
            );
        }
    }

    // Anything outside the allowlist is rejected with a JSON path.
    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "RefreshData",
            json!({"queryId": "users.list"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "invalid_action_args");
    assert_eq!(body["error"]["details"]["path"], "$.queryId");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn action_on_non_openui_message_is_422_and_missing_message_is_404(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, text_message_id) = seed(&pool, &bus, false).await;

    let response = app
        .clone()
        .oneshot(post_action(&action_body(
            text_message_id,
            "FilterTable",
            json!({"tableId": "t1", "column": "region", "value": "EMEA"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "not_openui_message");

    let response = app
        .oneshot(post_action(&action_body(
            Uuid::now_v7(),
            "FilterTable",
            json!({"tableId": "t1", "column": "region", "value": "EMEA"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn unknown_table_and_unknown_form_are_422_with_path(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    let response = app
        .clone()
        .oneshot(post_action(&action_body(
            message_id,
            "FilterTable",
            json!({"tableId": "nope", "column": "region", "value": "EMEA"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["details"]["path"], "$.tableId");

    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "SubmitForm",
            json!({"formId": "nope", "values": {"title": "x"}}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["details"]["path"], "$.formId");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn rate_limit_returns_429_after_30_actions_per_minute(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), true));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    for attempt in 1..=30 {
        let response = app
            .clone()
            .oneshot(post_action(&action_body(
                message_id,
                "FilterTable",
                json!({"tableId": "t1", "column": "region", "value": "EMEA"}),
            )))
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK, "attempt {attempt}");
    }

    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "FilterTable",
            json!({"tableId": "t1", "column": "region", "value": "EMEA"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "rate_limited");
    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn valid_action_without_audit_wiring_still_executes_and_emits_event(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let data_dir = temp_data_dir();
    // No with_audit_repository: the event-only fallback records the
    // openui.action event but no audit row.
    let app = router(state(pool.clone(), bus.clone(), data_dir.clone(), false));
    let (_project_id, message_id) = seed(&pool, &bus, true).await;

    let response = app
        .oneshot(post_action(&action_body(
            message_id,
            "FilterTable",
            json!({"tableId": "t1", "column": "region", "value": "APAC"}),
        )))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["result"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(audit_count(&pool).await, 0);
    assert_eq!(event_count(&pool, "openui.action").await, 1);
    let _ = std::fs::remove_dir_all(&data_dir);
}
