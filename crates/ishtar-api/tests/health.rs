//! Health, readiness, and auth-enforcement tests for the API router.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, Readiness, StaticReadiness, router};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, EventError, EventStore, GatewayError, GatewayEvent, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway, ModelSummary,
    NewEvent, ProjectRepository, PromptReceipt, ProviderSummary, RepoError, SessionRepository,
};
use ishtar_domain::project::{NewProject, Project};
use ishtar_domain::session::{NewSession, Session, SessionStatus};
use ishtar_events::EventBus;
use ishtar_protocol::EventEnvelope;
use tower::ServiceExt;
use uuid::Uuid;

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

/// Projects are irrelevant to health/readiness; this stub keeps `AppState`
/// constructible without a database.
struct NoProjects;

#[async_trait::async_trait]
impl ProjectRepository for NoProjects {
    async fn create(&self, _new: NewProject) -> Result<Project, RepoError> {
        Err(RepoError::Database("no projects in health tests".into()))
    }

    async fn get(&self, _id: Uuid) -> Result<Option<Project>, RepoError> {
        Ok(None)
    }

    async fn list(&self, _include_archived: bool) -> Result<Vec<Project>, RepoError> {
        Ok(Vec::new())
    }
}

/// Events are irrelevant to health/readiness; this stub keeps `AppState`
/// constructible without a database.
struct NoEvents;

#[async_trait::async_trait]
impl EventStore for NoEvents {
    async fn append(&self, _draft: NewEvent) -> Result<EventEnvelope, EventError> {
        Err(EventError::Database("no events in health tests".into()))
    }

    async fn after(&self, _seq: i64, _limit: usize) -> Result<Vec<EventEnvelope>, EventError> {
        Ok(Vec::new())
    }
}

/// Sessions are irrelevant to health/readiness; this stub keeps `AppState`
/// constructible without a database.
struct NoSessions;

#[async_trait::async_trait]
impl SessionRepository for NoSessions {
    async fn create(&self, _new: NewSession) -> Result<Session, RepoError> {
        Err(RepoError::Database("no sessions in health tests".into()))
    }

    async fn get(&self, _id: Uuid) -> Result<Option<Session>, RepoError> {
        Ok(None)
    }

    async fn list(
        &self,
        _project_id: Option<Uuid>,
        _status: Option<SessionStatus>,
    ) -> Result<Vec<Session>, RepoError> {
        Ok(Vec::new())
    }

    async fn mark_active(
        &self,
        _id: Uuid,
        _opencode_session_id: &str,
        _model_provider: Option<String>,
        _model_id: Option<String>,
    ) -> Result<Session, RepoError> {
        Err(RepoError::Database("no sessions in health tests".into()))
    }

    async fn mark_failed(&self, _id: Uuid, _last_error: &str) -> Result<Session, RepoError> {
        Err(RepoError::Database("no sessions in health tests".into()))
    }

    async fn rename(&self, _id: Uuid, _title: &str) -> Result<Session, RepoError> {
        Err(RepoError::Database("no sessions in health tests".into()))
    }

    async fn archive(&self, _id: Uuid) -> Result<Session, RepoError> {
        Err(RepoError::Database("no sessions in health tests".into()))
    }

    async fn restore(&self, _id: Uuid) -> Result<Session, RepoError> {
        Err(RepoError::Database("no sessions in health tests".into()))
    }
}

/// The gateway is irrelevant to health/readiness; this stub keeps
/// `AppState` constructible without OpenCode.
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
        _request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        Self::unavailable()
    }
    async fn archive_session(&self, _session_id: &str) -> Result<(), GatewayError> {
        Self::unavailable()
    }
    async fn prompt(
        &self,
        _session_id: &str,
        _request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        Self::unavailable()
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
        Self::unavailable()
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

fn state(readiness: Arc<dyn Readiness>) -> AppState {
    AppState::new(
        settings(),
        readiness,
        Arc::new(NoProjects),
        Arc::new(NoSessions),
        Arc::new(StubGateway::new()),
        Arc::new(NoEvents),
        EventBus::new(),
    )
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

#[tokio::test]
async fn health_returns_ok() {
    let app = router(state(Arc::new(StaticReadiness)));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/health")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["status"], "ok");
}

struct FailReadiness;

#[async_trait::async_trait]
impl Readiness for FailReadiness {
    async fn check(&self) -> Result<(), String> {
        Err("database unreachable".into())
    }
}

#[tokio::test]
async fn ready_returns_503_when_readiness_fails() {
    let app = router(state(Arc::new(FailReadiness)));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body_json(response).await["status"], "unavailable");
}

#[tokio::test]
async fn protected_route_requires_bearer_token() {
    let app = router(state(Arc::new(StaticReadiness)));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/projects")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "unauthorized");
}
