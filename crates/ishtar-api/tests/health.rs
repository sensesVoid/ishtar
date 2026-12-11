//! Health, readiness, and auth-enforcement tests for the API router.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, Readiness, StaticReadiness, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    ArtifactRepository, CreateGatewaySession, EventError, EventStore, GatewayError, GatewayEvent,
    GatewayHealth, GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry,
    MessageRepository, MirroredMessage, ModelGateway, ModelSummary, NewEvent, OpenUiPartUpdate,
    ProjectRepository, PromptReceipt, ProviderSummary, RepoError, SessionRepository,
};
use ishtar_domain::artifact::{
    Artifact, ArtifactLink, ArtifactVersion, NewArtifact, NewArtifactVersion, PurgedArtifact,
};
use ishtar_domain::message::{Message, MessagePart, MessageWithParts, NewMessage, PartType};
use ishtar_domain::project::{NewProject, Project, ProjectPatch};
use ishtar_domain::session::{NewSession, Session, SessionStatus};
use ishtar_events::EventBus;
use ishtar_protocol::EventEnvelope;
use serde_json::Value;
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

    async fn update(&self, _id: Uuid, _patch: ProjectPatch) -> Result<Project, RepoError> {
        Err(RepoError::Database("no projects in health tests".into()))
    }

    async fn archive(&self, _id: Uuid) -> Result<Project, RepoError> {
        Err(RepoError::Database("no projects in health tests".into()))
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

/// Messages are irrelevant to health/readiness; this stub keeps `AppState`
/// constructible without a database.
struct NoMessages;

#[async_trait::async_trait]
impl MessageRepository for NoMessages {
    async fn create_message(&self, _new: NewMessage) -> Result<Message, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn get_message(&self, _id: Uuid) -> Result<Option<Message>, RepoError> {
        Ok(None)
    }

    async fn get_message_with_parts(
        &self,
        _id: Uuid,
    ) -> Result<Option<MessageWithParts>, RepoError> {
        Ok(None)
    }

    async fn list_messages(&self, _session_id: Uuid) -> Result<Vec<MessageWithParts>, RepoError> {
        Ok(Vec::new())
    }

    async fn get_by_opencode_message_id(
        &self,
        _session_id: Uuid,
        _opencode_message_id: &str,
    ) -> Result<Option<Message>, RepoError> {
        Ok(None)
    }

    async fn bind_opencode_message_id(
        &self,
        _message_id: Uuid,
        _opencode_message_id: &str,
        _model_provider: Option<String>,
        _model_id: Option<String>,
    ) -> Result<Message, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn latest_streaming_assistant(
        &self,
        _session_id: Uuid,
    ) -> Result<Option<Message>, RepoError> {
        Ok(None)
    }

    async fn append_delta(
        &self,
        _message_id: Uuid,
        _part_type: PartType,
        _source_ordinal: Option<i64>,
        _delta: &str,
    ) -> Result<MessagePart, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn finalize_part(
        &self,
        _message_id: Uuid,
        _part_type: PartType,
        _source_ordinal: Option<i64>,
        _final_text: Option<&str>,
    ) -> Result<MessagePart, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn complete_message(&self, _message_id: Uuid) -> Result<bool, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn upsert_tool_part(
        &self,
        _message_id: Uuid,
        _tool_call_id: Option<&str>,
        _name: Option<&str>,
        _input: Option<Value>,
        _status: &str,
        _output: Option<Value>,
        _error: Option<String>,
    ) -> Result<MessagePart, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn mark_failed(
        &self,
        _message_id: Uuid,
        _error: Option<String>,
    ) -> Result<bool, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn mark_interrupted(&self, _message_id: Uuid) -> Result<bool, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn update_openui_part(
        &self,
        _message_id: Uuid,
        _part_id: Uuid,
        _update: OpenUiPartUpdate,
    ) -> Result<MessagePart, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
    }

    async fn delete_message(
        &self,
        _session_id: Uuid,
        _message_id: Uuid,
    ) -> Result<bool, RepoError> {
        Ok(false)
    }

    async fn mirror_message(
        &self,
        _session_id: Uuid,
        _mirrored: MirroredMessage,
    ) -> Result<Message, RepoError> {
        Err(RepoError::Database("no messages in health tests".into()))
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

    fn opencode_metrics(&self) -> Option<RequestMetricsSnapshot> {
        Some(RequestMetricsSnapshot {
            total: 3,
            failures: 1,
            sum_seconds: 0.3,
        })
    }
}

/// Artifacts are irrelevant to health/readiness; this stub keeps
/// `AppState` constructible without a database.
struct NoArtifacts;

#[async_trait::async_trait]
impl ArtifactRepository for NoArtifacts {
    async fn create(
        &self,
        _new: NewArtifact,
        _version: NewArtifactVersion,
    ) -> Result<Artifact, RepoError> {
        Err(RepoError::Database("no artifacts in health tests".into()))
    }

    async fn add_version(
        &self,
        _artifact_id: Uuid,
        _mime: &str,
        _version: NewArtifactVersion,
    ) -> Result<Artifact, RepoError> {
        Err(RepoError::Database("no artifacts in health tests".into()))
    }

    async fn get(&self, _id: Uuid) -> Result<Option<Artifact>, RepoError> {
        Ok(None)
    }

    async fn list(&self, _project_id: Option<Uuid>) -> Result<Vec<Artifact>, RepoError> {
        Ok(Vec::new())
    }

    async fn get_version(
        &self,
        _artifact_id: Uuid,
        _version: i32,
    ) -> Result<Option<ArtifactVersion>, RepoError> {
        Ok(None)
    }

    async fn list_versions(&self, _artifact_id: Uuid) -> Result<Vec<ArtifactVersion>, RepoError> {
        Ok(Vec::new())
    }

    // AUT-04 stub implementations
    async fn search(
        &self,
        _query: &str,
        _tags: &[String],
        _mime: Option<&str>,
        _project_id: Option<Uuid>,
        _date_from: Option<chrono::DateTime<chrono::Utc>>,
        _date_to: Option<chrono::DateTime<chrono::Utc>>,
        _limit: usize,
        _offset: usize,
    ) -> Result<Vec<Artifact>, RepoError> {
        Ok(Vec::new())
    }

    async fn update_metadata(
        &self,
        _id: Uuid,
        _description: Option<Option<String>>,
        _tags: Option<Vec<String>>,
    ) -> Result<Option<Artifact>, RepoError> {
        Ok(None)
    }

    async fn add_tag(&self, _id: Uuid, _tag: &str) -> Result<Option<Artifact>, RepoError> {
        Ok(None)
    }

    async fn remove_tag(&self, _id: Uuid, _tag: &str) -> Result<Option<Artifact>, RepoError> {
        Ok(None)
    }

    async fn soft_delete(&self, _id: Uuid) -> Result<bool, RepoError> {
        Ok(false)
    }

    async fn restore(&self, _id: Uuid) -> Result<Option<Artifact>, RepoError> {
        Ok(None)
    }

    async fn purge(&self, _id: Uuid) -> Result<bool, RepoError> {
        Ok(false)
    }

    async fn create_link(
        &self,
        _artifact_id: Uuid,
        _task_id: Option<Uuid>,
        _execution_id: Option<Uuid>,
        _message_id: Option<Uuid>,
        _role: &str,
    ) -> Result<ArtifactLink, RepoError> {
        Err(RepoError::Database("no artifacts in health tests".into()))
    }

    async fn get_links(&self, _artifact_id: Uuid) -> Result<Vec<ArtifactLink>, RepoError> {
        Ok(Vec::new())
    }

    async fn get_linked_artifacts(
        &self,
        _task_id: Option<Uuid>,
        _execution_id: Option<Uuid>,
        _message_id: Option<Uuid>,
    ) -> Result<Vec<Artifact>, RepoError> {
        Ok(Vec::new())
    }

    async fn get_project_size(&self, _project_id: Uuid) -> Result<i64, RepoError> {
        Ok(0)
    }

    async fn search_count(
        &self,
        _query: &str,
        _tags: &[String],
        _mime: Option<&str>,
        _project_id: Option<Uuid>,
        _date_from: Option<chrono::DateTime<chrono::Utc>>,
        _date_to: Option<chrono::DateTime<chrono::Utc>>,
    ) -> Result<i64, RepoError> {
        Ok(0)
    }

    async fn get_including_deleted(&self, _id: Uuid) -> Result<Option<Artifact>, RepoError> {
        Ok(None)
    }

    async fn list_all_version_paths(&self) -> Result<Vec<String>, RepoError> {
        Ok(Vec::new())
    }

    async fn purge_expired(
        &self,
        _cutoff: chrono::DateTime<chrono::Utc>,
    ) -> Result<Vec<PurgedArtifact>, RepoError> {
        Ok(Vec::new())
    }
}

fn state(readiness: Arc<dyn Readiness>) -> AppState {
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(NoArtifacts),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-test-{}", Uuid::now_v7())),
        )),
        Arc::new(NoProjects),
    ));
    AppState::new(
        settings(),
        readiness,
        Arc::new(NoProjects),
        Arc::new(NoSessions),
        Arc::new(NoMessages),
        Arc::new(StubGateway::new()),
        artifacts,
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

// ---------- EXT-06: metrics, audit verify, readiness components ----------

use ishtar_core::metrics::RequestMetricsSnapshot;
use ishtar_core::ports::{
    ArtifactReadiness, AuditMismatch, AuditVerifyReport, DbMetrics, MetricsSource,
    OpenCodeReadiness,
};

struct SystemReadiness {
    artifact: ArtifactReadiness,
    opencode: OpenCodeReadiness,
}

#[async_trait::async_trait]
impl Readiness for SystemReadiness {
    async fn check(&self) -> Result<(), String> {
        Ok(())
    }
    async fn artifact_status(&self) -> Option<ArtifactReadiness> {
        Some(self.artifact)
    }
    async fn opencode_status(&self) -> Option<OpenCodeReadiness> {
        Some(self.opencode)
    }
}

#[tokio::test]
async fn ready_reports_artifact_store_and_opencode() {
    let app = router(state(Arc::new(SystemReadiness {
        artifact: ArtifactReadiness::Ok,
        opencode: OpenCodeReadiness::Ok,
    })));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], "ok");
    assert_eq!(body["artifact_store"], "ok");
    assert_eq!(body["opencode"], "ok");

    let app = router(state(Arc::new(SystemReadiness {
        artifact: ArtifactReadiness::Degraded,
        opencode: OpenCodeReadiness::Degraded,
    })));
    let response = app
        .oneshot(
            Request::builder()
                .uri("/api/v1/ready")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["artifact_store"], "degraded");
    assert_eq!(body["opencode"], "degraded");
}

struct FakeMetricsSource;

#[async_trait::async_trait]
impl MetricsSource for FakeMetricsSource {
    async fn snapshot(&self) -> Result<DbMetrics, String> {
        Ok(DbMetrics {
            tasks: vec![("RUNNING".to_owned(), 2)],
            tool_calls: vec![(
                "web.search".to_owned(),
                "succeeded".to_owned(),
                "low".to_owned(),
                5,
            )],
            job_runs: vec![("failed".to_owned(), 1)],
            scheduler_due: 4,
            scheduler_claimed: 2,
            scheduler_failed: 1,
            artifact_bytes: 123,
            artifact_count: 2,
            worker_heartbeat_age_seconds: Some(7.5),
        })
    }
}

async fn body_text(response: axum::response::Response) -> String {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    String::from_utf8(bytes.to_vec()).unwrap()
}

fn authed(uri: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header("Authorization", "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

#[tokio::test]
async fn metrics_endpoint_requires_auth_and_exposes_expected_series() {
    let state = state(Arc::new(StaticReadiness)).with_metrics_source(Arc::new(FakeMetricsSource));
    let app = router(state);

    // Unauthenticated: metrics never bypasses the bearer check.
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/metrics")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // Record an HTTP series through a normalized route (uuid path id).
    let probe_id = Uuid::now_v7();
    let response = app
        .clone()
        .oneshot(authed(&format!("/api/v1/projects/{probe_id}")))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);

    let response = app
        .clone()
        .oneshot(authed("/api/v1/metrics"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let content_type = response
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert!(
        content_type.starts_with("text/plain; version=0.0.4"),
        "content-type: {content_type}"
    );
    let text = body_text(response).await;

    // HTTP series by normalized route/status (no raw ids, no query).
    assert!(
        text.contains("route=\"/api/v1/projects/{id}\""),
        "normalized route missing:\n{text}"
    );
    assert!(text.contains("ishtar_http_requests_total"), "{text}");
    assert!(
        text.contains("ishtar_http_request_duration_seconds_bucket"),
        "{text}"
    );
    assert!(
        !text.contains(&probe_id.to_string()),
        "raw id leaked:\n{text}"
    );

    // DB snapshot series.
    assert!(
        text.contains("ishtar_tasks{status=\"RUNNING\"} 2"),
        "{text}"
    );
    assert!(
        text.contains(
            "ishtar_tool_calls_total{tool_key=\"web.search\",status=\"succeeded\",risk=\"low\"} 5"
        ),
        "{text}"
    );
    assert!(text.contains("ishtar_scheduler_due 4"), "{text}");
    assert!(text.contains("ishtar_scheduler_claimed 2"), "{text}");
    assert!(text.contains("ishtar_scheduler_failed 1"), "{text}");
    assert!(text.contains("ishtar_artifact_bytes 123"), "{text}");
    assert!(text.contains("ishtar_artifact_count 2"), "{text}");
    assert!(
        text.contains("ishtar_worker_heartbeat_age_seconds 7.5"),
        "{text}"
    );

    // In-process series (memory recall zero-state, stubbed gateway).
    assert!(text.contains("ishtar_memory_recall_total 0"), "{text}");
    assert!(
        text.contains("ishtar_memory_recall_failures_total 0"),
        "{text}"
    );
    assert!(text.contains("ishtar_opencode_requests_total 3"), "{text}");
    assert!(text.contains("ishtar_opencode_errors_total 1"), "{text}");

    // No secrets or prompt/payload material anywhere.
    for forbidden in ["test-token", "_execution_token", "Bearer"] {
        assert!(!text.contains(forbidden), "{forbidden} leaked:\n{text}");
    }
}

struct FakeAuditRepository {
    report: AuditVerifyReport,
}

#[async_trait::async_trait]
impl ishtar_core::ports::AuditRepository for FakeAuditRepository {
    async fn record(
        &self,
        _record: ishtar_core::ports::NewAuditRecord,
        _event: ishtar_core::ports::NewEvent,
    ) -> Result<ishtar_protocol::EventEnvelope, RepoError> {
        Err(RepoError::Database("unused in verify tests".to_owned()))
    }

    async fn verify(&self) -> Result<AuditVerifyReport, RepoError> {
        Ok(self.report.clone())
    }
}

#[tokio::test]
async fn audit_verify_endpoint_returns_report_without_payload() {
    let report = AuditVerifyReport {
        ok: false,
        checked: 2,
        legacy_prefix_count: 1,
        chained_count: 3,
        total: 4,
        first_mismatch: Some(AuditMismatch {
            id: "row-abc".to_owned(),
            expected_hash: Some("e".repeat(64)),
            actual_hash: Some("a".repeat(64)),
            expected_prev_hash: Some("p".repeat(64)),
            actual_prev_hash: Some("p".repeat(64)),
            reason: "hash mismatch".to_owned(),
        }),
    };
    let state = state(Arc::new(StaticReadiness))
        .with_audit_repository(Arc::new(FakeAuditRepository { report }));
    let app = router(state);

    let unauth = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/audit/verify")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    let response = app.oneshot(authed("/api/v1/audit/verify")).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["ok"], false);
    assert_eq!(body["checked"], 2);
    assert_eq!(body["legacy_prefix_count"], 1);
    assert_eq!(body["chained_count"], 3);
    assert_eq!(body["total"], 4);
    assert_eq!(body["first_mismatch"]["id"], "row-abc");
    assert_eq!(body["first_mismatch"]["reason"], "hash mismatch");
    let encoded = body.to_string();
    assert!(
        !encoded.contains("\"payload\""),
        "report leaks payload key: {encoded}"
    );
}

#[tokio::test]
async fn audit_verify_without_repository_is_503() {
    let app = router(state(Arc::new(StaticReadiness)));
    let response = app.oneshot(authed("/api/v1/audit/verify")).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}
