//! Project HTTP tests against a real Postgres (one isolated database per test).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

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
    MIGRATOR, PgArtifactRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use sqlx::PgPool;
use tower::ServiceExt;

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

/// Projects are the subject here, but session creation (COR-05) exercises the
/// gateway: this stub mints sequential session ids, records every
/// `set_instructions` call, and can be told to fail that call.
type RecordedInstructions = Vec<(String, Vec<InstructionEntry>)>;

#[derive(Clone)]
struct StubGateway {
    sender: tokio::sync::broadcast::Sender<GatewayEvent>,
    counter: Arc<AtomicUsize>,
    instructions: Arc<tokio::sync::Mutex<RecordedInstructions>>,
    fail_instructions: Arc<AtomicBool>,
}

impl StubGateway {
    fn new() -> Self {
        let (sender, _) = tokio::sync::broadcast::channel(16);
        Self {
            sender,
            counter: Arc::new(AtomicUsize::new(0)),
            instructions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_instructions: Arc::new(AtomicBool::new(false)),
        }
    }

    fn failing_instructions() -> Self {
        let gateway = Self::new();
        gateway.fail_instructions.store(true, Ordering::SeqCst);
        gateway
    }

    async fn instructions(&self) -> RecordedInstructions {
        self.instructions.lock().await.clone()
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
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(GatewaySession {
            id: format!("ses_stub_{n}"),
            title: request.title,
            model_provider: None,
            model_id: None,
            raw: serde_json::json!({}),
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
            raw: serde_json::json!({}),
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
        session_id: &str,
        entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        self.instructions
            .lock()
            .await
            .push((session_id.to_owned(), entries));
        if self.fail_instructions.load(Ordering::SeqCst) {
            return Err(GatewayError::Upstream(
                502,
                "instructions unavailable".to_owned(),
            ));
        }
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

fn state(pool: PgPool) -> AppState {
    state_with_gateway(pool, StubGateway::new())
}

fn state_with_gateway(pool: PgPool, gateway: StubGateway) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-test-{}", uuid::Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool, bus.clone()));
    AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        Arc::new(gateway),
        artifacts,
        events,
        bus,
    )
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn post_project(body: &'static str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/projects")
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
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

/// Create a project through the API and return its id.
async fn create_project(app: &axum::Router, body: &str) -> String {
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/projects", Some(body)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    body_json(response).await["id"].as_str().unwrap().to_owned()
}

/// Create a session through the API; returns (ishtar id, opencode id, body).
async fn create_session(app: &axum::Router, body: &str) -> (String, String, serde_json::Value) {
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/sessions", Some(body)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let value = body_json(response).await;
    (
        value["id"].as_str().unwrap().to_owned(),
        value["opencode_session_id"].as_str().unwrap().to_owned(),
        value,
    )
}

async fn get_json(app: &axum::Router, uri: &str) -> serde_json::Value {
    let response = app
        .clone()
        .oneshot(request("GET", uri, None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await
}

#[sqlx::test]
async fn create_project_emits_event_and_persists(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone()));

    let response = app
        .oneshot(post_project(
            r#"{"name":"Atlas","description":"Q1 research"}"#,
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    assert_eq!(body["name"], "Atlas");
    assert_eq!(body["description"], "Q1 research");
    assert_eq!(body["status"], "active");
    let id = body["id"].as_str().unwrap().to_owned();

    // The project and its event are written atomically.
    let event_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'project.created'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(event_count, 1);

    // And the project is actually persisted.
    let persisted: Option<String> = sqlx::query_scalar("SELECT name FROM projects WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&id).unwrap())
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(persisted.as_deref(), Some("Atlas"));
}

#[sqlx::test]
async fn list_and_get_project(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone()));

    let created = app
        .clone()
        .oneshot(post_project(r#"{"name":"Apollo"}"#))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    let id = created["id"].as_str().unwrap().to_owned();

    let list = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/projects")
                .header("authorization", "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list = body_json(list).await;
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "Apollo");

    let get = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/projects/{id}"))
                .header("authorization", "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    let get = body_json(get).await;
    assert_eq!(get["id"], id);
}

#[sqlx::test]
async fn create_project_blank_name_is_rejected(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool));

    let response = app
        .oneshot(post_project(r#"{"name":"   "}"#))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "validation_error");
}

#[sqlx::test]
async fn update_project_persists_and_emits_project_updated(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone()));
    let id = create_project(
        &app,
        r#"{"name":"Atlas","description":"old","instructions":"Old rules."}"#,
    )
    .await;

    let response = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/projects/{id}"),
            Some(
                r#"{"name":"  Atlas II  ","description":"new scope","instructions":"Be precise."}"#,
            ),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["name"], "Atlas II");
    assert_eq!(body["description"], "new scope");
    assert_eq!(body["instructions"], "Be precise.");

    // The update persisted.
    let fetched = get_json(&app, &format!("/api/v1/projects/{id}")).await;
    assert_eq!(fetched["name"], "Atlas II");
    assert_eq!(fetched["description"], "new scope");
    assert_eq!(fetched["instructions"], "Be precise.");

    let updated_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'project.updated'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(updated_events, 1);

    // An explicit null clears the description; other fields are untouched.
    let cleared = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/projects/{id}"),
            Some(r#"{"description":null}"#),
        ))
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);
    let cleared = body_json(cleared).await;
    assert!(cleared["description"].is_null());
    assert_eq!(cleared["name"], "Atlas II");
    assert_eq!(cleared["instructions"], "Be precise.");

    // A blank name is a validation error and changes nothing.
    let blank = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/projects/{id}"),
            Some(r#"{"name":"   "}"#),
        ))
        .await
        .unwrap();
    assert_eq!(blank.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let fetched = get_json(&app, &format!("/api/v1/projects/{id}")).await;
    assert_eq!(fetched["name"], "Atlas II");

    // An unknown project is a 404.
    let missing = uuid::Uuid::now_v7();
    let not_found = app
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/projects/{missing}"),
            Some(r#"{"name":"Ghost"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn archive_project_hides_from_default_list_but_sessions_remain_readable(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone()));
    let id = create_project(&app, r#"{"name":"Atlas","instructions":"Be precise."}"#).await;
    let (session_id, _, _) = create_session(
        &app,
        &format!(r#"{{"title":"Scoped","project_id":"{id}"}}"#),
    )
    .await;

    let response = app
        .clone()
        .oneshot(request("DELETE", &format!("/api/v1/projects/{id}"), None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], "archived");
    assert!(!body["archived_at"].is_null());

    let archived_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'project.archived'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(archived_events, 1);

    // Hidden from the default list, visible with include_archived, and the
    // project itself remains readable by id.
    let list = get_json(&app, "/api/v1/projects").await;
    assert_eq!(list["items"].as_array().unwrap().len(), 0);
    let archived_list = get_json(&app, "/api/v1/projects?include_archived=true").await;
    assert_eq!(archived_list["items"].as_array().unwrap().len(), 1);
    let fetched = get_json(&app, &format!("/api/v1/projects/{id}")).await;
    assert_eq!(fetched["status"], "archived");

    // Its sessions remain readable and listable under the project.
    let session = get_json(&app, &format!("/api/v1/sessions/{session_id}")).await;
    assert_eq!(session["project_id"], id);
    assert_eq!(session["status"], "active");
    let sessions = get_json(&app, &format!("/api/v1/projects/{id}/sessions")).await;
    assert_eq!(sessions["items"].as_array().unwrap().len(), 1);

    // Archiving again is idempotent: no second event.
    let again = app
        .oneshot(request("DELETE", &format!("/api/v1/projects/{id}"), None))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    let archived_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'project.archived'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(archived_events, 1);
}

#[sqlx::test]
async fn create_session_with_project_calls_instructions_with_expected_keys(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = StubGateway::new();
    let app = router(state_with_gateway(pool, gateway.clone()));
    let id = create_project(
        &app,
        r#"{"name":"Q1 Research","instructions":"Cite sources."}"#,
    )
    .await;

    let (session_id, opencode_id, body) = create_session(
        &app,
        &format!(r#"{{"title":"Research","project_id":"{id}"}}"#),
    )
    .await;
    assert_eq!(body["metadata"]["project_context"]["status"], "applied");
    assert_eq!(body["metadata"]["project_context"]["project_id"], id);
    assert_eq!(
        body["metadata"]["project_context"]["project_name"],
        "Q1 Research"
    );

    let calls = gateway.instructions().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].0, opencode_id);
    let entries = &calls[0].1;
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].key, "ishtar.project.name");
    assert_eq!(entries[0].value, "Q1 Research");
    assert_eq!(entries[1].key, "ishtar.project.instructions");
    assert_eq!(
        entries[1].value,
        "<project_context>\nCite sources.\n</project_context>"
    );
    assert_eq!(entries[2].key, "ishtar.project.id");
    assert_eq!(entries[2].value, id);

    // A session without a project makes no instructions call.
    let (_other_id, _other_opencode_id, other_body) =
        create_session(&app, r#"{"title":"Unfiled"}"#).await;
    assert!(other_body["metadata"]["project_context"].is_null());
    assert_eq!(gateway.instructions().await.len(), 1);
    let _ = session_id;
}

#[sqlx::test]
async fn instructions_failure_is_reported_but_session_remains_usable(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = StubGateway::failing_instructions();
    let app = router(state_with_gateway(pool, gateway.clone()));
    let id = create_project(
        &app,
        r#"{"name":"Q1 Research","instructions":"Cite sources."}"#,
    )
    .await;

    // Creation still succeeds; the failure is recorded on the session.
    let (session_id, opencode_id, body) = create_session(
        &app,
        &format!(r#"{{"title":"Research","project_id":"{id}"}}"#),
    )
    .await;
    assert_eq!(body["status"], "active");
    assert_eq!(body["opencode_session_id"], opencode_id);
    assert_eq!(body["metadata"]["project_context"]["status"], "failed");
    assert!(
        body["metadata"]["project_context"]["error"]
            .as_str()
            .unwrap()
            .contains("502"),
        "recorded error was: {}",
        body["metadata"]["project_context"]["error"]
    );

    // The failure survives a reload (the inspector reads it from here).
    let fetched = get_json(&app, &format!("/api/v1/sessions/{session_id}")).await;
    assert_eq!(fetched["metadata"]["project_context"]["status"], "failed");

    // And the session is still usable: a prompt is accepted.
    let prompted = app
        .oneshot(request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/messages"),
            Some(r#"{"text":"hello"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);
}

#[sqlx::test]
async fn changing_a_sessions_project_repushes_instructions(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = StubGateway::new();
    let app = router(state_with_gateway(pool, gateway.clone()));
    let project_a = create_project(&app, r#"{"name":"Alpha","instructions":"Rules A."}"#).await;
    let project_b = create_project(&app, r#"{"name":"Beta","instructions":"Rules B."}"#).await;

    let (session_id, _opencode_id, _) = create_session(
        &app,
        &format!(r#"{{"title":"Movable","project_id":"{project_a}"}}"#),
    )
    .await;
    assert_eq!(gateway.instructions().await.len(), 1);

    // Moving to project B pushes B's entries.
    let moved = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/sessions/{session_id}"),
            Some(&format!(r#"{{"project_id":"{project_b}"}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(moved.status(), StatusCode::OK);
    let moved = body_json(moved).await;
    assert_eq!(moved["project_id"], project_b);
    assert_eq!(moved["metadata"]["project_context"]["status"], "applied");
    assert_eq!(
        moved["metadata"]["project_context"]["project_id"],
        project_b
    );

    let calls = gateway.instructions().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[1].1[0].value, "Beta");
    assert_eq!(
        calls[1].1[1].value,
        "<project_context>\nRules B.\n</project_context>"
    );
    assert_eq!(calls[1].1[2].value, project_b);

    // Clearing the project pushes empty entries under the same keys.
    let cleared = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/sessions/{session_id}"),
            Some(r#"{"project_id":null}"#),
        ))
        .await
        .unwrap();
    assert_eq!(cleared.status(), StatusCode::OK);
    let cleared = body_json(cleared).await;
    assert!(cleared["project_id"].is_null());
    assert_eq!(cleared["metadata"]["project_context"]["status"], "cleared");

    let calls = gateway.instructions().await;
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[2].1[0].value, "");
    assert_eq!(calls[2].1[2].value, "");

    // An unknown project is a 404 and pushes nothing.
    let missing = uuid::Uuid::now_v7();
    let not_found = app
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/sessions/{session_id}"),
            Some(&format!(r#"{{"project_id":"{missing}"}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(not_found.status(), StatusCode::NOT_FOUND);
    assert_eq!(gateway.instructions().await.len(), 3);
}
