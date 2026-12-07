//! Artifact HTTP tests against a real Postgres (one isolated database per
//! test) and a temporary filesystem data dir (COR-06).

use std::path::PathBuf;
use std::sync::Arc;

use axum::body::{Body, Bytes, to_bytes};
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
use uuid::Uuid;

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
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
        _session_id: &str,
        _entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

fn temp_data_dir() -> PathBuf {
    std::env::temp_dir().join(format!("ishtar-artifacts-test-{}", Uuid::now_v7()))
}

fn state(pool: PgPool, data_dir: PathBuf) -> AppState {
    state_with_max(pool, data_dir, None)
}

fn state_with_max(pool: PgPool, data_dir: PathBuf, max_bytes: Option<u64>) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let artifacts_repo = Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone()));
    let blobs = Arc::new(FsBlobStore::new(data_dir));
    let mut artifacts = ArtifactService::new(artifacts_repo, blobs, projects.clone());
    if let Some(max) = max_bytes {
        artifacts = artifacts.with_max_bytes(max);
    }
    let events = Arc::new(PgEventStore::new(pool, bus.clone()));
    AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        Arc::new(StubGateway::new()),
        Arc::new(artifacts),
        events,
        bus,
    )
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn authorized(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

/// Build a one-file multipart/form-data body with an optional project_id.
fn multipart(filename: &str, mime: &str, data: &[u8], project_id: Option<&str>) -> (Bytes, String) {
    let boundary = "ishtar-test-boundary-42";
    let mut body: Vec<u8> = Vec::new();
    if let Some(project_id) = project_id {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"project_id\"\r\n\r\n{project_id}\r\n"
            )
            .as_bytes(),
        );
    }
    body.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {mime}\r\n\r\n"
        )
        .as_bytes(),
    );
    body.extend_from_slice(data);
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    (
        Bytes::from(body),
        format!("multipart/form-data; boundary={boundary}"),
    )
}

fn upload_request(
    uri: &str,
    filename: &str,
    mime: &str,
    data: &[u8],
    project_id: Option<&str>,
) -> Request<Body> {
    let (body, content_type) = multipart(filename, mime, data, project_id);
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", "Bearer test-token")
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap()
}

async fn create_project(app: &axum::Router) -> String {
    let response = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/v1/projects")
                .header("authorization", "Bearer test-token")
                .header("content-type", "application/json")
                .body(Body::from(r#"{"name":"Atlas"}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    body_json(response).await["id"].as_str().unwrap().to_owned()
}

async fn upload(
    app: &axum::Router,
    filename: &str,
    mime: &str,
    data: &[u8],
    project_id: Option<&str>,
) -> axum::response::Response {
    app.clone()
        .oneshot(upload_request(
            "/api/v1/artifacts",
            filename,
            mime,
            data,
            project_id,
        ))
        .await
        .unwrap()
}

#[sqlx::test]
async fn upload_stores_bytes_and_returns_metadata_and_hash(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));
    let project_id = create_project(&app).await;

    let response = upload(
        &app,
        "notes.txt",
        "text/plain",
        b"hello artifacts",
        Some(&project_id),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    let artifact_id = body["id"].as_str().unwrap().to_owned();
    assert_eq!(body["name"], "notes.txt");
    assert_eq!(body["mime"], "text/plain");
    assert_eq!(body["size"], 15);
    assert_eq!(
        body["sha256"],
        "fe6ad633adbe0867d26cd0620978e74f605dc53d853cee4ff111b11a54ee4954"
    );
    assert_eq!(body["current_version"], 1);
    assert_eq!(body["project_id"], project_id);

    // Metadata and the `artifact.created` event are persisted together.
    let storage_path: String =
        sqlx::query_scalar("SELECT storage_path FROM artifact_versions WHERE artifact_id = $1")
            .bind(Uuid::parse_str(&artifact_id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        storage_path,
        format!("artifacts/{project_id}/{artifact_id}/v1/notes.txt")
    );
    let created_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'artifact.created'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(created_events, 1);

    // Download streams the bytes back as an attachment with nosniff.
    let download = app
        .oneshot(authorized(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/download"),
        ))
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(
        download.headers()["content-disposition"],
        "attachment; filename=\"notes.txt\""
    );
    assert_eq!(
        download.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(download.headers()["x-content-type-options"], "nosniff");
    let bytes = to_bytes(download.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&bytes[..], b"hello artifacts");

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn duplicate_upload_creates_a_new_artifact(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));
    let project_id = create_project(&app).await;

    let first = upload(
        &app,
        "notes.txt",
        "text/plain",
        b"same bytes",
        Some(&project_id),
    )
    .await;
    assert_eq!(first.status(), StatusCode::CREATED);
    let first = body_json(first).await;
    let second = upload(
        &app,
        "notes.txt",
        "text/plain",
        b"same bytes",
        Some(&project_id),
    )
    .await;
    assert_eq!(second.status(), StatusCode::CREATED);
    let second = body_json(second).await;

    // No auto-dedupe in Phase 1: identical bytes, two artifacts.
    assert_ne!(first["id"], second["id"]);
    assert_eq!(first["sha256"], second["sha256"]);

    let list = app
        .oneshot(authorized(
            "GET",
            &format!("/api/v1/projects/{project_id}/artifacts"),
        ))
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list = body_json(list).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn new_version_keeps_version_1_readable(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    let created = upload(&app, "doc.txt", "text/plain", b"version one", None).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let artifact_id = body_json(created).await["id"].as_str().unwrap().to_owned();

    let versioned = app
        .clone()
        .oneshot(upload_request(
            &format!("/api/v1/artifacts/{artifact_id}/versions"),
            "doc.txt",
            "text/plain",
            b"version two",
            None,
        ))
        .await
        .unwrap();
    assert_eq!(versioned.status(), StatusCode::CREATED);
    let body = body_json(versioned).await;
    assert_eq!(body["current_version"], 2);
    assert_eq!(body["size"], 11);

    let versioned_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'artifact.versioned'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(versioned_events, 1);

    // Version 1 remains readable after version 2 lands.
    let v1 = app
        .clone()
        .oneshot(authorized(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/versions/1/download"),
        ))
        .await
        .unwrap();
    assert_eq!(v1.status(), StatusCode::OK);
    let bytes = to_bytes(v1.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&bytes[..], b"version one");

    let v2 = app
        .clone()
        .oneshot(authorized(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/download"),
        ))
        .await
        .unwrap();
    assert_eq!(v2.status(), StatusCode::OK);
    let bytes = to_bytes(v2.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&bytes[..], b"version two");

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn traversal_filename_is_neutralized(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    let response = upload(&app, "../../etc/passwd", "text/plain", b"payload", None).await;
    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    let artifact_id = body["id"].as_str().unwrap().to_owned();
    assert_eq!(body["name"], "passwd");
    assert!(body["project_id"].is_null());

    let storage_path: String =
        sqlx::query_scalar("SELECT storage_path FROM artifact_versions WHERE artifact_id = $1")
            .bind(Uuid::parse_str(&artifact_id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        storage_path,
        format!("artifacts/unfiled/{artifact_id}/v1/passwd")
    );
    assert!(!storage_path.contains(".."));
    assert!(!data_dir.join("passwd").exists());
    assert!(!data_dir.join("etc").exists());

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn oversize_upload_returns_413(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    // Eight-byte ceiling injected for the test (production default is 100 MB).
    let app = router(state_with_max(pool.clone(), data_dir.clone(), Some(8)));

    let response = upload(
        &app,
        "big.bin",
        "application/octet-stream",
        b"123456789",
        None,
    )
    .await;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "payload_too_large");

    let artifacts: i64 = sqlx::query_scalar("SELECT count(*) FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(artifacts, 0);

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn preview_rejects_text_html_but_download_allows_it(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    let created = upload(
        &app,
        "page.html",
        "text/html",
        b"<script>alert(1)</script>",
        None,
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let artifact_id = body_json(created).await["id"].as_str().unwrap().to_owned();

    let preview = app
        .clone()
        .oneshot(authorized(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/preview"),
        ))
        .await
        .unwrap();
    assert_eq!(preview.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let body = body_json(preview).await;
    assert_eq!(body["error"]["code"], "preview_not_allowed");

    // Download still works, forced to octet-stream with nosniff.
    let download = app
        .clone()
        .oneshot(authorized(
            "GET",
            &format!("/api/v1/artifacts/{artifact_id}/download"),
        ))
        .await
        .unwrap();
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(
        download.headers()["content-type"],
        "application/octet-stream"
    );
    assert_eq!(download.headers()["x-content-type-options"], "nosniff");
    let bytes = to_bytes(download.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&bytes[..], b"<script>alert(1)</script>");

    // A plain-text artifact previews inline with its real content type.
    let text = upload(&app, "note.txt", "text/plain", b"preview me", None).await;
    assert_eq!(text.status(), StatusCode::CREATED);
    let text_id = body_json(text).await["id"].as_str().unwrap().to_owned();
    let preview = app
        .oneshot(authorized(
            "GET",
            &format!("/api/v1/artifacts/{text_id}/preview"),
        ))
        .await
        .unwrap();
    assert_eq!(preview.status(), StatusCode::OK);
    assert_eq!(preview.headers()["content-type"], "text/plain");
    let bytes = to_bytes(preview.into_body(), usize::MAX).await.unwrap();
    assert_eq!(&bytes[..], b"preview me");

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn upload_to_unknown_project_is_not_found(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool, data_dir.clone()));
    let missing = Uuid::now_v7();
    let response = upload(
        &app,
        "notes.txt",
        "text/plain",
        b"data",
        Some(missing.to_string().as_str()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    let _ = std::fs::remove_dir_all(&data_dir);
}
