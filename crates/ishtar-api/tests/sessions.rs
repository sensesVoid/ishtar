//! Session HTTP tests against a real Postgres (one isolated database per
//! test) with a fake [`ModelGateway`] (COR-02). The fake is configured per
//! test: sequential session ids, a fixed id (to exercise the duplicate
//! mapping), or a gateway failure.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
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
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

#[derive(Clone)]
enum CreateOutcome {
    Sequential,
    Fixed(String),
    Upstream(u16, String),
}

struct FakeGateway {
    outcome: CreateOutcome,
    counter: AtomicUsize,
    created: TokioMutex<Vec<CreateGatewaySession>>,
    archived: TokioMutex<Vec<String>>,
    sender: broadcast::Sender<GatewayEvent>,
}

impl FakeGateway {
    fn new(outcome: CreateOutcome) -> Arc<Self> {
        let (sender, _) = broadcast::channel(16);
        Arc::new(Self {
            outcome,
            counter: AtomicUsize::new(0),
            created: TokioMutex::new(Vec::new()),
            archived: TokioMutex::new(Vec::new()),
            sender,
        })
    }

    async fn archived_sessions(&self) -> Vec<String> {
        self.archived.lock().await.clone()
    }
}

#[async_trait]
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
        self.created.lock().await.push(request.clone());
        match &self.outcome {
            CreateOutcome::Sequential => {
                let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(GatewaySession {
                    id: format!("ses_fake_{n}"),
                    title: request.title,
                    model_provider: request
                        .model
                        .as_ref()
                        .map(|model| model.provider_id.clone()),
                    model_id: request.model.as_ref().map(|model| model.model_id.clone()),
                    raw: serde_json::json!({}),
                })
            }
            CreateOutcome::Fixed(id) => Ok(GatewaySession {
                id: id.clone(),
                title: request.title,
                model_provider: request
                    .model
                    .as_ref()
                    .map(|model| model.provider_id.clone()),
                model_id: request.model.as_ref().map(|model| model.model_id.clone()),
                raw: serde_json::json!({}),
            }),
            CreateOutcome::Upstream(status, body) => {
                Err(GatewayError::Upstream(*status, body.clone()))
            }
        }
    }

    async fn prompt(
        &self,
        _session_id: &str,
        _request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        Err(GatewayError::Unavailable("fake gateway".to_owned()))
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

    async fn archive_session(&self, session_id: &str) -> Result<(), GatewayError> {
        self.archived.lock().await.push(session_id.to_owned());
        Ok(())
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

fn state(pool: PgPool, gateway: Arc<FakeGateway>) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let gateway_dyn: Arc<dyn ModelGateway> = gateway;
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
        gateway_dyn,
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

async fn create_session(app: &axum::Router, body: &str) -> axum::response::Response {
    app.clone()
        .oneshot(request("POST", "/api/v1/sessions", Some(body)))
        .await
        .unwrap()
}

#[sqlx::test]
async fn create_persists_gateway_session_id(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(
        pool.clone(),
        FakeGateway::new(CreateOutcome::Sequential),
    ));

    let response = create_session(
        &app,
        r#"{"title":"  Atlas chat  ","model":{"provider_id":"opencode","model_id":"gpt-5"}}"#,
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    assert_eq!(body["title"], "Atlas chat");
    assert_eq!(body["status"], "active");
    assert_eq!(body["opencode_session_id"], "ses_fake_1");
    assert_eq!(body["model_provider"], "opencode");
    assert_eq!(body["model_id"], "gpt-5");
    assert!(body["last_error"].is_null());
    let id = body["id"].as_str().unwrap().to_owned();

    let persisted: Option<(String, String, Option<String>)> = sqlx::query_as(
        "SELECT status, opencode_session_id, last_error FROM sessions WHERE id = $1",
    )
    .bind(Uuid::parse_str(&id).unwrap())
    .fetch_optional(&pool)
    .await
    .unwrap();
    assert_eq!(
        persisted,
        Some(("active".to_owned(), "ses_fake_1".to_owned(), None))
    );

    let created_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'session.created'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(created_events, 1);
}

#[sqlx::test]
async fn gateway_502_marks_session_failed_and_returns_502(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(
        pool.clone(),
        FakeGateway::new(CreateOutcome::Upstream(502, "bad gateway".to_owned())),
    ));

    let response = create_session(&app, r#"{"title":"Doomed"}"#).await;
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "bad_gateway");
    let session_id = body["error"]["details"]["session_id"]
        .as_str()
        .expect("error details carry the failed session id")
        .to_owned();

    // The failed session is persisted and readable.
    let get = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/sessions/{session_id}"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    let fetched = body_json(get).await;
    assert_eq!(fetched["status"], "failed");
    assert!(
        fetched["last_error"].as_str().unwrap().contains("502"),
        "last_error was: {}",
        fetched["last_error"]
    );
    assert!(fetched["opencode_session_id"].is_null());

    let failed_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'session.failed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(failed_events, 1);
    let created_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'session.created'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(created_events, 0);
}

#[sqlx::test]
async fn rename_trims_and_rejects_blank(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeGateway::new(CreateOutcome::Sequential)));

    let created = create_session(&app, r#"{"title":"Old"}"#).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let id = body_json(created).await["id"].as_str().unwrap().to_owned();

    let renamed = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/sessions/{id}"),
            Some(r#"{"title":"  New name  "}"#),
        ))
        .await
        .unwrap();
    assert_eq!(renamed.status(), StatusCode::OK);
    assert_eq!(body_json(renamed).await["title"], "New name");

    let blank = app
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/sessions/{id}"),
            Some(r#"{"title":"   "}"#),
        ))
        .await
        .unwrap();
    assert_eq!(blank.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body_json(blank).await["error"]["code"], "validation_error");
}

#[sqlx::test]
async fn archive_hides_from_default_list(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new(CreateOutcome::Sequential);
    let app = router(state(pool, gateway.clone()));

    let created = create_session(&app, r#"{"title":"To archive"}"#).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    let id = created["id"].as_str().unwrap().to_owned();
    let opencode_id = created["opencode_session_id"].as_str().unwrap().to_owned();

    let deleted = app
        .clone()
        .oneshot(request("DELETE", &format!("/api/v1/sessions/{id}"), None))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    let archived = body_json(deleted).await;
    assert_eq!(archived["status"], "archived");
    assert!(!archived["archived_at"].is_null());

    // Local archive is authoritative, and the gateway was notified best-effort.
    assert_eq!(gateway.archived_sessions().await, vec![opencode_id]);

    let list = app
        .clone()
        .oneshot(request("GET", "/api/v1/sessions", None))
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    assert_eq!(body_json(list).await["items"].as_array().unwrap().len(), 0);

    let archived_list = app
        .clone()
        .oneshot(request("GET", "/api/v1/sessions?status=archived", None))
        .await
        .unwrap();
    assert_eq!(archived_list.status(), StatusCode::OK);
    let items = body_json(archived_list).await;
    assert_eq!(items["items"].as_array().unwrap().len(), 1);
    assert_eq!(items["items"][0]["id"], id);

    // The archived session remains readable by id.
    let get = app
        .oneshot(request("GET", &format!("/api/v1/sessions/{id}"), None))
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    assert_eq!(body_json(get).await["status"], "archived");
}

#[sqlx::test]
async fn duplicate_opencode_session_id_is_rejected(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(
        pool.clone(),
        FakeGateway::new(CreateOutcome::Fixed("ses_dup".to_owned())),
    ));

    let first = create_session(&app, r#"{"title":"First"}"#).await;
    assert_eq!(first.status(), StatusCode::CREATED);
    let first_id = body_json(first).await["id"].as_str().unwrap().to_owned();

    let second = create_session(&app, r#"{"title":"Second"}"#).await;
    assert_eq!(second.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(second).await["error"]["code"], "conflict");

    let mapped: i64 =
        sqlx::query_scalar("SELECT count(*) FROM sessions WHERE opencode_session_id = 'ses_dup'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(mapped, 1);

    // The first mapping is untouched.
    let get = app
        .oneshot(request(
            "GET",
            &format!("/api/v1/sessions/{first_id}"),
            None,
        ))
        .await
        .unwrap();
    let fetched = body_json(get).await;
    assert_eq!(fetched["status"], "active");
    assert_eq!(fetched["opencode_session_id"], "ses_dup");
}

#[sqlx::test]
async fn project_sessions_are_scoped_and_unknown_project_is_404(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeGateway::new(CreateOutcome::Sequential)));

    // Creating a session for a project that does not exist is rejected.
    let missing = Uuid::now_v7();
    let rejected = create_session(
        &app,
        &format!(r#"{{"title":"Orphan","project_id":"{missing}"}}"#),
    )
    .await;
    assert_eq!(rejected.status(), StatusCode::NOT_FOUND);

    let project = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/projects",
            Some(r#"{"name":"Atlas"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(project.status(), StatusCode::CREATED);
    let project_id = body_json(project).await["id"].as_str().unwrap().to_owned();

    let created = create_session(
        &app,
        &format!(r#"{{"title":"Scoped","project_id":"{project_id}"}}"#),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);

    let listed = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/projects/{project_id}/sessions"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(listed.status(), StatusCode::OK);
    let items = body_json(listed).await;
    assert_eq!(items["items"].as_array().unwrap().len(), 1);
    assert_eq!(items["items"][0]["title"], "Scoped");

    let missing_project = app
        .oneshot(request(
            "GET",
            &format!("/api/v1/projects/{missing}/sessions"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(missing_project.status(), StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn create_with_blank_or_missing_title(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeGateway::new(CreateOutcome::Sequential)));

    // An explicitly blank title is a validation error.
    let blank = create_session(&app, r#"{"title":"   "}"#).await;
    assert_eq!(blank.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // A missing title is generated.
    let generated = create_session(&app, r#"{}"#).await;
    assert_eq!(generated.status(), StatusCode::CREATED);
    let body = body_json(generated).await;
    assert_eq!(body["title"], "New session");
    assert_eq!(body["status"], "active");
}
