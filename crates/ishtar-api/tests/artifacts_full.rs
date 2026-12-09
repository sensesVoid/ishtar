//! AUT-04 artifact manager tests against a real Postgres (one isolated
//! database per test) and a temporary filesystem data dir: versions +
//! restore, preview caps/escaping, search, tags, quota, soft delete /
//! restore / purge, provenance links, and GC.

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
        Ok(ishtar_core::ports::GatewaySession {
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
    std::env::temp_dir().join(format!("ishtar-artifacts-full-test-{}", Uuid::now_v7()))
}

struct TestOptions {
    quota_bytes: Option<u64>,
}

fn state(pool: PgPool, data_dir: PathBuf) -> AppState {
    state_opts(pool, data_dir, TestOptions { quota_bytes: None })
}

fn state_opts(pool: PgPool, data_dir: PathBuf, opts: TestOptions) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let artifacts_repo = Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone()));
    let blobs = Arc::new(FsBlobStore::new(data_dir));
    let mut artifacts = ArtifactService::new(artifacts_repo, blobs, projects.clone());
    if let Some(quota) = opts.quota_bytes {
        artifacts = artifacts.with_quota_bytes(quota);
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

async fn body_bytes(response: axum::response::Response) -> Bytes {
    to_bytes(response.into_body(), usize::MAX).await.unwrap()
}

fn authorized(method: &str, uri: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

fn json_request(method: &str, uri: &str, body: &str) -> Request<Body> {
    Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .body(Body::from(body.to_owned()))
        .unwrap()
}

struct UploadFields {
    project_id: Option<String>,
    description: Option<String>,
    tags: Option<String>,
}

impl UploadFields {
    fn bare() -> Self {
        Self {
            project_id: None,
            description: None,
            tags: None,
        }
    }
    fn project(project_id: &str) -> Self {
        Self {
            project_id: Some(project_id.to_owned()),
            description: None,
            tags: None,
        }
    }
}

fn multipart(filename: &str, mime: &str, data: &[u8], fields: &UploadFields) -> (Bytes, String) {
    let boundary = "ishtar-test-boundary-42";
    let mut body: Vec<u8> = Vec::new();
    let mut push_field = |name: &str, value: &str| {
        body.extend_from_slice(
            format!(
                "--{boundary}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n"
            )
            .as_bytes(),
        );
    };
    if let Some(project_id) = &fields.project_id {
        push_field("project_id", project_id);
    }
    if let Some(description) = &fields.description {
        push_field("description", description);
    }
    if let Some(tags) = &fields.tags {
        push_field("tags", tags);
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
    fields: &UploadFields,
) -> Request<Body> {
    let (body, content_type) = multipart(filename, mime, data, fields);
    Request::builder()
        .method("POST")
        .uri(uri)
        .header("authorization", "Bearer test-token")
        .header("content-type", content_type)
        .body(Body::from(body))
        .unwrap()
}

async fn upload(
    app: &axum::Router,
    filename: &str,
    mime: &str,
    data: &[u8],
    fields: &UploadFields,
) -> axum::response::Response {
    app.clone()
        .oneshot(upload_request(
            "/api/v1/artifacts",
            filename,
            mime,
            data,
            fields,
        ))
        .await
        .unwrap()
}

async fn create_project(app: &axum::Router) -> String {
    let response = app
        .clone()
        .oneshot(json_request(
            "POST",
            "/api/v1/projects",
            r#"{"name":"Atlas"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    body_json(response).await["id"].as_str().unwrap().to_owned()
}

async fn get_json(app: &axum::Router, uri: &str) -> axum::response::Response {
    app.clone().oneshot(authorized("GET", uri)).await.unwrap()
}

#[sqlx::test]
async fn restore_v1_creates_v3_and_keeps_history(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    let created = upload(
        &app,
        "doc.txt",
        "text/plain",
        b"version one",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let artifact_id = body_json(created).await["id"].as_str().unwrap().to_owned();

    let v2 = app
        .clone()
        .oneshot(upload_request(
            &format!("/api/v1/artifacts/{artifact_id}/versions"),
            "doc.txt",
            "text/plain",
            b"version two",
            &UploadFields::bare(),
        ))
        .await
        .unwrap();
    assert_eq!(v2.status(), StatusCode::CREATED);
    assert_eq!(body_json(v2).await["current_version"], 2);

    // Restore v1 as a brand-new v3; history is never mutated.
    let restored = app
        .clone()
        .oneshot(authorized(
            "POST",
            &format!("/api/v1/artifacts/{artifact_id}/versions/1/restore"),
        ))
        .await
        .unwrap();
    assert_eq!(restored.status(), StatusCode::CREATED);
    let restored_body = body_json(restored).await;
    assert_eq!(restored_body["current_version"], 3);

    let v1 = get_json(
        &app,
        &format!("/api/v1/artifacts/{artifact_id}/versions/1/download"),
    )
    .await;
    assert_eq!(v1.status(), StatusCode::OK);
    assert_eq!(&body_bytes(v1).await[..], b"version one");

    let v2dl = get_json(
        &app,
        &format!("/api/v1/artifacts/{artifact_id}/versions/2/download"),
    )
    .await;
    assert_eq!(&body_bytes(v2dl).await[..], b"version two");

    let v3 = get_json(
        &app,
        &format!("/api/v1/artifacts/{artifact_id}/versions/3/download"),
    )
    .await;
    assert_eq!(&body_bytes(v3).await[..], b"version one");

    let versions = get_json(&app, &format!("/api/v1/artifacts/{artifact_id}/versions")).await;
    assert_eq!(versions.status(), StatusCode::OK);
    let versions = body_json(versions).await;
    assert_eq!(versions["items"].as_array().unwrap().len(), 3);

    let missing = app
        .clone()
        .oneshot(authorized(
            "POST",
            &format!("/api/v1/artifacts/{artifact_id}/versions/99/restore"),
        ))
        .await
        .unwrap();
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn preview_data_caps_csv_json_and_escapes_markdown(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    // CSV: 25 columns, 150 data rows -> capped at 20 cols / 100 rows.
    let mut csv = String::new();
    csv.push_str(
        &(0..25)
            .map(|i| format!("col{i}"))
            .collect::<Vec<_>>()
            .join(","),
    );
    csv.push('\n');
    for row in 0..150 {
        csv.push_str(
            &(0..25)
                .map(|col| format!("r{row}c{col}"))
                .collect::<Vec<_>>()
                .join(","),
        );
        csv.push('\n');
    }
    let created = upload(
        &app,
        "data.csv",
        "text/csv",
        csv.as_bytes(),
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let csv_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let preview = get_json(&app, &format!("/api/v1/artifacts/{csv_id}/preview-data")).await;
    assert_eq!(preview.status(), StatusCode::OK);
    let preview = body_json(preview).await;
    assert_eq!(preview["kind"], "csv");
    assert_eq!(preview["truncated"], true);
    assert_eq!(preview["total_rows"], 150);
    assert_eq!(preview["headers"].as_array().unwrap().len(), 20);
    assert_eq!(preview["rows"].as_array().unwrap().len(), 100);
    assert_eq!(preview["rows"][99][0], "r99c0");
    assert_eq!(preview["rows"][0].as_array().unwrap().len(), 20);

    // TSV shares the capped tabular shape.
    let tsv = "a\tb\n1\t2\n";
    let created = upload(
        &app,
        "data.tsv",
        "text/tab-separated-values",
        tsv.as_bytes(),
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let tsv_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let preview = get_json(&app, &format!("/api/v1/artifacts/{tsv_id}/preview-data")).await;
    let preview = body_json(preview).await;
    assert_eq!(preview["kind"], "tsv");
    assert_eq!(preview["headers"], serde_json::json!(["a", "b"]));
    assert_eq!(preview["rows"], serde_json::json!([["1", "2"]]));

    // JSON under the cap parses into a tree value.
    let created = upload(
        &app,
        "small.json",
        "application/json",
        br#"{"name":"<b>x</b>","items":[1,2]}"#,
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let json_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let preview = get_json(&app, &format!("/api/v1/artifacts/{json_id}/preview-data")).await;
    let preview = body_json(preview).await;
    assert_eq!(preview["kind"], "json");
    assert_eq!(preview["truncated"], false);
    assert_eq!(preview["value"]["name"], "<b>x</b>");
    assert_eq!(preview["value"]["items"], serde_json::json!([1, 2]));

    // JSON over the 1 MB cap is truncated, never parsed wholesale.
    let big = format!(r#"{{"data":"{}"}}"#, "x".repeat(1024 * 1024 + 16));
    let created = upload(
        &app,
        "big.json",
        "application/json",
        big.as_bytes(),
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let big_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let preview = get_json(&app, &format!("/api/v1/artifacts/{big_id}/preview-data")).await;
    let preview = body_json(preview).await;
    assert_eq!(preview["kind"], "json");
    assert_eq!(preview["truncated"], true);
    assert!(preview["value"].is_null());

    // Markdown HTML is escaped in the rendered preview.
    let md = "# Title\n\n<script>alert(1)</script> and <b>bold</b>\n";
    let created = upload(
        &app,
        "doc.md",
        "text/markdown",
        md.as_bytes(),
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let md_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let preview = get_json(&app, &format!("/api/v1/artifacts/{md_id}/preview-data")).await;
    let preview = body_json(preview).await;
    assert_eq!(preview["kind"], "markdown");
    let html = preview["html"].as_str().unwrap();
    assert!(
        html.contains("&lt;script&gt;"),
        "script must be escaped: {html}"
    );
    assert!(!html.contains("<script>"), "raw script leaked: {html}");
    assert!(html.contains("<h1"), "heading should render: {html}");

    // Code previews as read-only text; other types degrade to metadata.
    let created = upload(
        &app,
        "main.rs",
        "text/plain",
        b"fn main() { println!(\"<hi>\"); }",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let code_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let preview = get_json(&app, &format!("/api/v1/artifacts/{code_id}/preview-data")).await;
    let preview = body_json(preview).await;
    assert_eq!(preview["kind"], "code");
    assert!(preview["text"].as_str().unwrap().contains("fn main"));

    let created = upload(
        &app,
        "archive.zip",
        "application/zip",
        b"PK\x03\x04",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let zip_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let preview = get_json(&app, &format!("/api/v1/artifacts/{zip_id}/preview-data")).await;
    let preview = body_json(preview).await;
    assert_eq!(preview["kind"], "metadata");
    assert_eq!(preview["mime"], "application/zip");
    assert!(preview["text"].is_null());

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn search_finds_by_name_description_tag_mime_project_and_date(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));
    let project_id = create_project(&app).await;

    let fields = UploadFields {
        project_id: Some(project_id.clone()),
        description: Some("quarterly zebra report notes".to_owned()),
        tags: Some("Alpha, SUMMARY ,alpha".to_owned()),
    };
    let created = upload(&app, "zebra-notes.md", "text/markdown", b"# zebra", &fields).await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    assert_eq!(created["description"], "quarterly zebra report notes");
    assert_eq!(created["tags"], serde_json::json!(["alpha", "summary"]));
    let zebra_id = created["id"].as_str().unwrap().to_owned();

    let other = upload(
        &app,
        "plain.txt",
        "text/plain",
        b"other",
        &UploadFields::project(&project_id),
    )
    .await;
    assert_eq!(other.status(), StatusCode::CREATED);

    async fn search_ids(app: &axum::Router, uri: &str) -> Vec<String> {
        let response = get_json(app, uri).await;
        assert_eq!(response.status(), StatusCode::OK, "uri {uri}");
        let body = body_json(response).await;
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["id"].as_str().unwrap().to_owned())
            .collect()
    }

    // Full-text over name and description (english tsvector).
    assert_eq!(
        search_ids(&app, "/api/v1/artifacts/search?q=zebra").await,
        vec![zebra_id.clone()]
    );
    assert_eq!(
        search_ids(&app, "/api/v1/artifacts/search?q=quarterly").await,
        vec![zebra_id.clone()]
    );
    // Tag filter (stored lowercased, query normalized too).
    assert_eq!(
        search_ids(&app, "/api/v1/artifacts/search?tag=ALPHA").await,
        vec![zebra_id.clone()]
    );
    assert_eq!(
        search_ids(&app, "/api/v1/artifacts/search?tag=missing").await,
        Vec::<String>::new()
    );
    // MIME filter.
    let mime_hits = search_ids(&app, "/api/v1/artifacts/search?mime=text/markdown").await;
    assert_eq!(mime_hits, vec![zebra_id.clone()]);
    // Project filter.
    let project_hits = search_ids(
        &app,
        &format!("/api/v1/artifacts/search?project_id={project_id}"),
    )
    .await;
    assert_eq!(project_hits.len(), 2);
    // Date window: past window includes, future window excludes.
    let past_hits = search_ids(
        &app,
        "/api/v1/artifacts/search?from=2000-01-01T00:00:00Z&to=2100-01-01T00:00:00Z",
    )
    .await;
    assert_eq!(past_hits.len(), 2);
    let future_hits = search_ids(&app, "/api/v1/artifacts/search?from=2100-01-01T00:00:00Z").await;
    assert!(future_hits.is_empty());

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn quota_rejects_before_writing(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state_opts(
        pool.clone(),
        data_dir.clone(),
        TestOptions {
            quota_bytes: Some(10),
        },
    ));
    let project_id = create_project(&app).await;

    let first = upload(
        &app,
        "a.txt",
        "text/plain",
        b"0123456789",
        &UploadFields::project(&project_id),
    )
    .await;
    assert_eq!(first.status(), StatusCode::CREATED);

    let second = upload(
        &app,
        "b.txt",
        "text/plain",
        b"x",
        &UploadFields::project(&project_id),
    )
    .await;
    assert_eq!(second.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body = body_json(second).await;
    assert_eq!(body["error"]["code"], "quota_exceeded");

    // Nothing was written: no second artifact row, no second blob file.
    let artifacts: i64 = sqlx::query_scalar("SELECT count(*) FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(artifacts, 1);
    let versions: i64 = sqlx::query_scalar("SELECT count(*) FROM artifact_versions")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(versions, 1);

    // Unfiled artifacts are not charged against a project quota.
    let unfiled = upload(
        &app,
        "c.txt",
        "text/plain",
        b"unfiled bytes here",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(unfiled.status(), StatusCode::CREATED);

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn tags_editable_validated_soft_delete_hides_restore_returns(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    let created = upload(
        &app,
        "doc.txt",
        "text/plain",
        b"data",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let artifact_id = body_json(created).await["id"].as_str().unwrap().to_owned();

    // Tags normalize (trim/lowercase/dedupe) on PATCH.
    let patched = app
        .clone()
        .oneshot(json_request(
            "PATCH",
            &format!("/api/v1/artifacts/{artifact_id}"),
            r#"{"tags":["  Foo ","BAR","foo"],"description":"hello desc"}"#,
        ))
        .await
        .unwrap();
    assert_eq!(patched.status(), StatusCode::OK);
    let patched = body_json(patched).await;
    assert_eq!(patched["tags"], serde_json::json!(["foo", "bar"]));
    assert_eq!(patched["description"], "hello desc");

    // Over 20 tags or a tag over 64 chars is rejected, leaving state intact.
    let too_many: Vec<String> = (0..21).map(|i| format!("\"t{i}\"")).collect();
    let rejected = app
        .clone()
        .oneshot(json_request(
            "PATCH",
            &format!("/api/v1/artifacts/{artifact_id}"),
            &format!(r#"{{"tags":[{}]}}"#, too_many.join(",")),
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let long_tag = "x".repeat(65);
    let rejected = app
        .clone()
        .oneshot(json_request(
            "PATCH",
            &format!("/api/v1/artifacts/{artifact_id}"),
            &format!(r#"{{"tags":["{long_tag}"]}}"#),
        ))
        .await
        .unwrap();
    assert_eq!(rejected.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let current = get_json(&app, &format!("/api/v1/artifacts/{artifact_id}")).await;
    assert_eq!(
        body_json(current).await["tags"],
        serde_json::json!(["foo", "bar"])
    );

    // Soft delete hides the artifact everywhere.
    let deleted = app
        .clone()
        .oneshot(authorized(
            "DELETE",
            &format!("/api/v1/artifacts/{artifact_id}"),
        ))
        .await
        .unwrap();
    assert_eq!(deleted.status(), StatusCode::OK);
    assert!(body_json(deleted).await["deleted_at"].is_string());

    let gone = get_json(&app, &format!("/api/v1/artifacts/{artifact_id}")).await;
    assert_eq!(gone.status(), StatusCode::NOT_FOUND);
    let list = get_json(&app, "/api/v1/artifacts").await;
    assert!(
        body_json(list).await["items"]
            .as_array()
            .unwrap()
            .iter()
            .all(|item| item["id"] != artifact_id)
    );

    // Restore clears deleted_at and the artifact is visible again.
    let restored = app
        .clone()
        .oneshot(authorized(
            "POST",
            &format!("/api/v1/artifacts/{artifact_id}/restore"),
        ))
        .await
        .unwrap();
    assert_eq!(restored.status(), StatusCode::OK);
    assert!(body_json(restored).await["deleted_at"].is_null());

    let back = get_json(&app, &format!("/api/v1/artifacts/{artifact_id}")).await;
    assert_eq!(back.status(), StatusCode::OK);

    let _ = std::fs::remove_dir_all(&data_dir);
}

async fn seed_agent_task_execution_message(pool: &PgPool) -> (Uuid, Uuid, Uuid, Uuid, String) {
    let agent_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO agents (id, name, instructions) VALUES ($1, 'Zebra Agent', 'do things')",
    )
    .bind(agent_id)
    .execute(pool)
    .await
    .unwrap();
    let task_id = Uuid::now_v7();
    sqlx::query("INSERT INTO tasks (id, agent_id, objective) VALUES ($1, $2, 'produce report')")
        .bind(task_id)
        .bind(agent_id)
        .execute(pool)
        .await
        .unwrap();
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO executions (id, task_id, attempt, status) VALUES ($1, $2, 2, 'SUCCEEDED')",
    )
    .bind(execution_id)
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap();
    let session_id = Uuid::now_v7();
    sqlx::query("INSERT INTO sessions (id, title) VALUES ($1, 'chat')")
        .bind(session_id)
        .execute(pool)
        .await
        .unwrap();
    let message_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO messages (id, session_id, role, content) VALUES ($1, $2, 'assistant', '{}'::jsonb)",
    )
    .bind(message_id)
    .bind(session_id)
    .execute(pool)
    .await
    .unwrap();
    (
        agent_id,
        task_id,
        execution_id,
        message_id,
        session_id.to_string(),
    )
}

#[sqlx::test]
async fn provenance_links_render_agent_task_execution_message(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));
    let (agent_id, task_id, execution_id, message_id, _session) =
        seed_agent_task_execution_message(&pool).await;

    let created = upload(
        &app,
        "report.md",
        "text/markdown",
        b"# report",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let artifact_id = body_json(created).await["id"].as_str().unwrap().to_owned();

    let link_body = format!(
        r#"{{"task_id":"{task_id}","execution_id":"{execution_id}","message_id":"{message_id}","role":"output"}}"#
    );
    let linked = app
        .clone()
        .oneshot(json_request(
            "POST",
            &format!("/api/v1/artifacts/{artifact_id}/links"),
            &link_body,
        ))
        .await
        .unwrap();
    assert_eq!(linked.status(), StatusCode::CREATED);
    let linked = body_json(linked).await;
    assert_eq!(linked["task_id"], task_id.to_string());
    assert_eq!(linked["agent_id"], agent_id.to_string());

    let links = get_json(&app, &format!("/api/v1/artifacts/{artifact_id}/links")).await;
    assert_eq!(links.status(), StatusCode::OK);
    let links = body_json(links).await;
    let items = links["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["agent_name"], "Zebra Agent");
    assert_eq!(items[0]["task_status"], "CREATED");
    assert_eq!(items[0]["execution_attempt"], 2);
    assert_eq!(items[0]["execution_status"], "SUCCEEDED");
    assert_eq!(items[0]["message_id"], message_id.to_string());
    assert_eq!(items[0]["role"], "output");

    // Unknown task reference is a validation error, not a 500.
    let bad = app
        .clone()
        .oneshot(json_request(
            "POST",
            &format!("/api/v1/artifacts/{artifact_id}/links"),
            &format!(r#"{{"task_id":"{}"}}"#, Uuid::now_v7()),
        ))
        .await
        .unwrap();
    assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn gc_reports_and_removes_orphans_but_never_referenced(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    let created = upload(
        &app,
        "keep.txt",
        "text/plain",
        b"keep me",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let keep_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let keep_path: String =
        sqlx::query_scalar("SELECT storage_path FROM artifact_versions WHERE artifact_id = $1")
            .bind(Uuid::parse_str(&keep_id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();

    // A second artifact whose file we delete underneath the DB.
    let created = upload(
        &app,
        "lost.txt",
        "text/plain",
        b"lost file",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let lost_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let lost_path: String =
        sqlx::query_scalar("SELECT storage_path FROM artifact_versions WHERE artifact_id = $1")
            .bind(Uuid::parse_str(&lost_id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    std::fs::remove_file(data_dir.join(&lost_path)).unwrap();

    // An orphan file with no DB row.
    let orphan_rel = format!("artifacts/unfiled/{}/v1/orphan.txt", Uuid::now_v7());
    let orphan_abs = data_dir.join(&orphan_rel);
    std::fs::create_dir_all(orphan_abs.parent().unwrap()).unwrap();
    std::fs::write(&orphan_abs, b"orphan").unwrap();

    // Dry-run report names both problem classes without deleting anything.
    let report = get_json(&app, "/api/v1/artifacts/gc/report").await;
    assert_eq!(report.status(), StatusCode::OK);
    let report = body_json(report).await;
    assert!(
        report["orphan_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == orphan_rel.as_str())
    );
    assert!(
        report["missing_files"]
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p == lost_path.as_str())
    );
    assert!(orphan_abs.exists());

    // The run removes only the orphan; referenced bytes survive.
    let run = app
        .clone()
        .oneshot(authorized("POST", "/api/v1/artifacts/gc"))
        .await
        .unwrap();
    assert_eq!(run.status(), StatusCode::OK);
    let run = body_json(run).await;
    assert_eq!(run["orphans_removed"], 1);
    assert!(!orphan_abs.exists());
    assert!(data_dir.join(&keep_path).exists());

    let download = get_json(&app, &format!("/api/v1/artifacts/{keep_id}/download")).await;
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(&body_bytes(download).await[..], b"keep me");

    let _ = std::fs::remove_dir_all(&data_dir);
}

/// AUT-06: two GC passes running concurrently are safe — neither
/// errors, the orphan is removed, referenced bytes survive, and a
/// further pass is a clean no-op.
#[sqlx::test]
async fn gc_concurrent_passes_are_safe_and_never_remove_referenced(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));

    let created = upload(
        &app,
        "keep.txt",
        "text/plain",
        b"keep me",
        &UploadFields::bare(),
    )
    .await;
    assert_eq!(created.status(), StatusCode::CREATED);
    let keep_id = body_json(created).await["id"].as_str().unwrap().to_owned();
    let keep_path: String =
        sqlx::query_scalar("SELECT storage_path FROM artifact_versions WHERE artifact_id = $1")
            .bind(Uuid::parse_str(&keep_id).unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();

    let orphan_rel = format!("artifacts/unfiled/{}/v1/orphan.txt", Uuid::now_v7());
    let orphan_abs = data_dir.join(&orphan_rel);
    std::fs::create_dir_all(orphan_abs.parent().unwrap()).unwrap();
    std::fs::write(&orphan_abs, b"orphan").unwrap();

    let app_a = app.clone();
    let app_b = app.clone();
    let (run_a, run_b) = tokio::join!(
        app_a.oneshot(authorized("POST", "/api/v1/artifacts/gc")),
        app_b.oneshot(authorized("POST", "/api/v1/artifacts/gc")),
    );
    let run_a = run_a.unwrap();
    let run_b = run_b.unwrap();
    assert_eq!(run_a.status(), StatusCode::OK);
    assert_eq!(run_b.status(), StatusCode::OK);
    let removed_a = body_json(run_a).await["orphans_removed"]
        .as_u64()
        .unwrap_or(99);
    let removed_b = body_json(run_b).await["orphans_removed"]
        .as_u64()
        .unwrap_or(99);
    assert!(
        removed_a <= 1 && removed_b <= 1,
        "each pass removes at most the one orphan"
    );
    assert!(
        !orphan_abs.exists(),
        "orphan removed by the concurrent passes"
    );
    assert!(
        data_dir.join(&keep_path).exists(),
        "referenced version survives concurrent GC"
    );

    // Steady state: another pass removes nothing and still succeeds.
    let again = app
        .clone()
        .oneshot(authorized("POST", "/api/v1/artifacts/gc"))
        .await
        .unwrap();
    assert_eq!(again.status(), StatusCode::OK);
    assert_eq!(body_json(again).await["orphans_removed"], 0);

    let download = get_json(&app, &format!("/api/v1/artifacts/{keep_id}/download")).await;
    assert_eq!(download.status(), StatusCode::OK);
    assert_eq!(&body_bytes(download).await[..], b"keep me");

    let _ = std::fs::remove_dir_all(&data_dir);
}

#[sqlx::test]
async fn purge_after_retention_only_without_live_link(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let data_dir = temp_data_dir();
    let app = router(state(pool.clone(), data_dir.clone()));
    let (_agent, task_id, _execution, _message, _session) =
        seed_agent_task_execution_message(&pool).await;

    async fn deleted_upload(app: &axum::Router, name: &str) -> (String, PathBuf) {
        let created = upload(
            app,
            name,
            "text/plain",
            b"purge candidate",
            &UploadFields::bare(),
        )
        .await;
        assert_eq!(created.status(), StatusCode::CREATED);
        let id = body_json(created).await["id"].as_str().unwrap().to_owned();
        (id, PathBuf::new())
    }

    // Unlinked soft-deleted artifact older than retention: purged by GC run.
    let (unlinked_id, _) = deleted_upload(&app, "unlinked.txt").await;
    app.clone()
        .oneshot(authorized(
            "DELETE",
            &format!("/api/v1/artifacts/{unlinked_id}"),
        ))
        .await
        .unwrap();
    sqlx::query("UPDATE artifacts SET deleted_at = now() - interval '31 days' WHERE id = $1")
        .bind(Uuid::parse_str(&unlinked_id).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    // Linked soft-deleted artifact older than retention: kept.
    let (linked_id, _) = deleted_upload(&app, "linked.txt").await;
    sqlx::query(
        "INSERT INTO artifact_links (artifact_id, task_id, role) VALUES ($1, $2, 'output')",
    )
    .bind(Uuid::parse_str(&linked_id).unwrap())
    .bind(task_id)
    .execute(&pool)
    .await
    .unwrap();
    app.clone()
        .oneshot(authorized(
            "DELETE",
            &format!("/api/v1/artifacts/{linked_id}"),
        ))
        .await
        .unwrap();
    sqlx::query("UPDATE artifacts SET deleted_at = now() - interval '31 days' WHERE id = $1")
        .bind(Uuid::parse_str(&linked_id).unwrap())
        .execute(&pool)
        .await
        .unwrap();

    let run = app
        .clone()
        .oneshot(authorized("POST", "/api/v1/artifacts/gc"))
        .await
        .unwrap();
    assert_eq!(run.status(), StatusCode::OK);
    let run = body_json(run).await;
    assert_eq!(run["purged_artifacts"], 1);

    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 1);
    let survivor: Uuid = sqlx::query_scalar("SELECT id FROM artifacts")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(survivor.to_string(), linked_id);

    let _ = std::fs::remove_dir_all(&data_dir);
}
