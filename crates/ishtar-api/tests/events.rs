//! SSE event-log tests against a real Postgres (one isolated database per test).
//!
//! Covers the three FND-04 behaviours: replay after `Last-Event-ID`, live
//! delivery, and the heartbeat comment.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, EventStore, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage,
    GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway, ModelSummary, NewEvent,
    PromptReceipt, ProviderSummary,
};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_protocol::AggregateRef;
use serde_json::json;
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

/// Sessions/gateway are irrelevant to the SSE tests; this stub keeps
/// `AppState` constructible without a gateway.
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

/// Build the router plus a handle to the concrete store so a test can append
/// events after an SSE client has connected.
async fn setup(pool: PgPool, heartbeat: Duration) -> (AppState, Arc<PgEventStore>) {
    MIGRATOR.run(&pool).await.unwrap();

    let bus = EventBus::new();
    let store = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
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

    let state = AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        Arc::new(StubGateway::new()),
        artifacts,
        store.clone(),
        bus,
    )
    .with_sse_heartbeat(heartbeat);
    (state, store)
}

fn aggregate() -> AggregateRef {
    AggregateRef {
        r#type: "project".into(),
        id: Uuid::now_v7(),
    }
}

fn events_request(uri: &str, headers: &[(&str, &str)]) -> Request<Body> {
    let mut builder = Request::builder().uri(uri);
    for (key, value) in headers {
        builder = builder.header(*key, *value);
    }
    builder.body(Body::empty()).unwrap()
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

/// Read one complete SSE event block (terminated by a blank line) from the body.
async fn read_event(body: &mut Body) -> String {
    let mut buffer = String::new();
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .expect("timed out waiting for an SSE frame")
            .expect("SSE body error")
            .expect("SSE stream ended unexpectedly");
        if let Some(data) = frame.data_ref() {
            buffer.push_str(std::str::from_utf8(data).unwrap());
        }
        if let Some(index) = buffer.find("\n\n") {
            return buffer[..index].to_owned();
        }
    }
}

#[sqlx::test]
async fn sse_replays_events_after_last_id(pool: PgPool) {
    let (state, store) = setup(pool, Duration::from_secs(15)).await;

    // Seed three events: seq 1, 2, 3.
    for n in 0..3 {
        store
            .append(NewEvent::new(
                "project.created",
                aggregate(),
                json!({ "n": n }),
            ))
            .await
            .unwrap();
    }

    let app = router(state);

    // `Last-Event-ID: 1` replays from seq 2 onward.
    let response = app
        .clone()
        .oneshot(events_request(
            "/api/v1/events",
            &[
                ("authorization", "Bearer test-token"),
                ("last-event-id", "1"),
            ],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = read_event(&mut body).await;
    assert!(first.contains("id: 2"), "first frame was: {first}");
    assert!(
        first.contains("event: project.created"),
        "first frame was: {first}"
    );

    // The explicit `after` query is the equivalent form.
    let response = app
        .oneshot(events_request(
            "/api/v1/events?after=1",
            &[("authorization", "Bearer test-token")],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();
    let first = read_event(&mut body).await;
    assert!(first.contains("id: 2"), "first frame was: {first}");
}

#[sqlx::test]
async fn sse_delivers_live_events(pool: PgPool) {
    let (state, store) = setup(pool, Duration::from_secs(15)).await;
    let app = router(state);

    // Connect first, using the `?token=` fallback that `EventSource` needs.
    let response = app
        .clone()
        .oneshot(events_request(
            "/api/v1/events?after=0&token=test-token",
            &[],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();

    // Append after the subscriber is attached; the event must arrive live.
    let appended = store
        .append(NewEvent::new(
            "project.created",
            aggregate(),
            json!({ "name": "Atlas" }),
        ))
        .await
        .unwrap();

    let frame = read_event(&mut body).await;
    assert!(
        frame.contains(&format!("id: {}", appended.seq)),
        "frame was: {frame}"
    );
    assert!(
        frame.contains("event: project.created"),
        "frame was: {frame}"
    );
    assert!(frame.contains("Atlas"), "frame was: {frame}");
}

#[sqlx::test]
async fn project_created_via_api_is_delivered_live(pool: PgPool) {
    let (state, _store) = setup(pool, Duration::from_secs(15)).await;
    let app = router(state);

    // Connect the SSE client first so the repository's live publish is observed.
    let response = app
        .clone()
        .oneshot(events_request(
            "/api/v1/events?after=0&token=test-token",
            &[],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let mut body = response.into_body();

    // Create a project through the API. The repository writes the row and its
    // event atomically, then publishes the committed event on the bus.
    let created = app
        .clone()
        .oneshot(post_project(r#"{"name":"LiveApi"}"#))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);

    let frame = read_event(&mut body).await;
    assert!(
        frame.contains("event: project.created"),
        "frame was: {frame}"
    );
    assert!(frame.contains("LiveApi"), "frame was: {frame}");
}

#[sqlx::test]
async fn heartbeat_is_sent(pool: PgPool) {
    // A short interval keeps the test fast; production uses 15 s.
    let (state, _store) = setup(pool, Duration::from_millis(50)).await;
    let app = router(state);

    let response = app
        .oneshot(events_request(
            "/api/v1/events?after=0",
            &[("authorization", "Bearer test-token")],
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let mut body = response.into_body();
    let frame = read_event(&mut body).await;
    assert!(frame.starts_with(':'), "heartbeat frame was: {frame}");
    assert!(frame.contains("heartbeat"), "heartbeat frame was: {frame}");
}
