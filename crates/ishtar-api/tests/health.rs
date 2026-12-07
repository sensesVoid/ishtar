//! Health, readiness, and auth-enforcement tests for the API router.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, Readiness, StaticReadiness, router};
use ishtar_core::config::Settings;
use ishtar_core::ports::{EventError, EventStore, NewEvent, ProjectRepository, RepoError};
use ishtar_domain::project::{NewProject, Project};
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

fn state(readiness: Arc<dyn Readiness>) -> AppState {
    AppState::new(
        settings(),
        readiness,
        Arc::new(NoProjects),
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
