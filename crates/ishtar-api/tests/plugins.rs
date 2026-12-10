//! EXT-04 plugin HTTP tests against real Postgres: lifecycle
//! endpoints, checksum/validation/conflict mapping, allowlisted
//! responses (no bundle paths, no secrets), and the
//! not-configured 503.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, ModelGateway, ModelSummary, PluginRepository,
    ProjectRepository, ProviderSummary, ToolRepository,
};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgMessageRepository, PgPluginRepository, PgProjectRepository,
    PgReadiness, PgSessionRepository, PgToolRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_plugins::PluginManager;
use serde_json::{Value, json};
use sha2::Digest;
use sqlx::PgPool;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

struct FakeGateway {
    counter: AtomicUsize,
    sender: broadcast::Sender<GatewayEvent>,
}

impl FakeGateway {
    fn new() -> Arc<Self> {
        let (sender, _) = broadcast::channel(16);
        Arc::new(Self {
            counter: AtomicUsize::new(0),
            sender,
        })
    }
}

#[async_trait::async_trait]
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
        let n = self.counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(GatewaySession {
            id: format!("ses_fake_{n}"),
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
    ) -> Result<ishtar_core::ports::PromptReceipt, GatewayError> {
        Ok(ishtar_core::ports::PromptReceipt {
            message_id: "msg_fake_1".to_owned(),
            session_id: session_id.to_owned(),
            raw: json!({}),
        })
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
    async fn generate_text(
        &self,
        _request: ishtar_core::ports::GenerateTextRequest,
    ) -> Result<String, GatewayError> {
        Err(GatewayError::Unavailable(
            "no model in plugin tests".to_owned(),
        ))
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

struct Boot {
    app: axum::Router,
    data_dir: PathBuf,
    incoming: PathBuf,
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ishtar-ext04-api-{tag}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn echo_wasm() -> Vec<u8> {
    let path =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../ishtar-plugins/tests/fixtures/echo.wat");
    wat::parse_file(&path).unwrap()
}

fn boot(pool: PgPool, with_plugins: bool) -> Boot {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let gateway_dyn: Arc<dyn ModelGateway> = FakeGateway::new();
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(scratch("blobs"))),
        projects.clone() as Arc<dyn ProjectRepository>,
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let tool_repo: Arc<dyn ToolRepository> = Arc::new(PgToolRepository::new(pool.clone()));
    let data_dir = scratch("data");
    let incoming = scratch("incoming");
    let mut state = AppState::new(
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
    .with_tool_repository(tool_repo.clone());
    if with_plugins {
        let plugin_repo: Arc<dyn PluginRepository> =
            Arc::new(PgPluginRepository::new(pool.clone()));
        let manager = Arc::new(
            PluginManager::new(plugin_repo, tool_repo, data_dir.clone())
                .with_install_roots(vec![incoming.clone()]),
        );
        state = state.with_plugins(manager);
    }
    Boot {
        app: router(state),
        data_dir,
        incoming,
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn write_bundle(incoming: &Path, manifest: &Value, wasm: &[u8], bad_checksum: bool) -> PathBuf {
    let dir = incoming.join("csv");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("plugin.wasm"), wasm).unwrap();
    let checksum = if bad_checksum {
        "0".repeat(64)
    } else {
        sha256_hex(wasm)
    };
    std::fs::write(dir.join("checksum.sha256"), format!("{checksum}\n")).unwrap();
    dir
}

fn manifest() -> Value {
    json!({
        "id": "com.example.csv-tools",
        "version": "0.1.0",
        "name": "CSV Tools",
        "description": "Summarizes CSV text.",
        "runtime": "wasm",
        "entry": "plugin.wasm",
        "capabilities": ["tools"],
        "permissions": { "filesystem": "none", "network": "none" },
        "tools": [{
            "key": "csv.summarize",
            "input_schema": { "type": "object", "properties": { "text": { "type": "string" } } },
            "output_schema": {}
        }],
        "config_schema": { "type": "object", "properties": { "row_limit": { "type": "integer" } } }
    })
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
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

async fn send_json(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: &Value,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(method, uri, Some(&body.to_string())))
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn send_empty(app: &axum::Router, method: &str, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(method, uri, None))
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

fn assert_no_leaks(body: &Value, data_dir: &Path) {
    let text = body.to_string();
    assert!(
        !text.contains("bundle_path"),
        "response leaks bundle path: {text}"
    );
    let dir_text = data_dir.to_string_lossy();
    assert!(
        !text.contains(&dir_text.replace('\\', "\\\\")) && !text.contains(&*dir_text),
        "response leaks data dir: {text}"
    );
    assert!(!text.contains("SENTINEL"), "response leaks secret: {text}");
}

#[sqlx::test]
async fn lifecycle_happy_path_and_views(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let boot = boot(pool.clone(), true);
    let source = write_bundle(&boot.incoming, &manifest(), &echo_wasm(), false);
    let source_text = source.to_string_lossy().into_owned();

    // discover
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/plugins/discover",
        &json!({ "source_dir": source_text }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "discovered");
    assert_eq!(body["key"], "com.example.csv-tools");
    assert_eq!(body["row_version"], 1);
    assert_ne!(body["checksum"], "");
    assert_no_leaks(&body, &boot.data_dir);
    let id = body["id"].as_str().unwrap().to_owned();

    // enable from discovered -> 409 invalid_transition
    let (status, body) =
        send_empty(&boot.app, "POST", &format!("/api/v1/plugins/{id}/enable")).await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "invalid_transition");

    // install
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/plugins/install",
        &json!({ "source_dir": source_text }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_eq!(body["status"], "installed");
    assert_no_leaks(&body, &boot.data_dir);

    // configure secret -> 422; stale version -> 409; good -> bump.
    let (status, body) = send_json(
        &boot.app,
        "POST",
        &format!("/api/v1/plugins/{id}/configure"),
        &json!({ "config": { "api_key": "SENTINEL-KEY" } }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    assert_no_leaks(&body, &boot.data_dir);

    let (status, body) = send_json(
        &boot.app,
        "POST",
        &format!("/api/v1/plugins/{id}/configure"),
        &json!({ "config": { "row_limit": 7 }, "expected_version": 9 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");

    let (status, body) = send_json(
        &boot.app,
        "POST",
        &format!("/api/v1/plugins/{id}/configure"),
        &json!({ "config": { "row_limit": 7 }, "expected_version": 1 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "configured");
    assert_eq!(body["row_version"], 2);
    assert_eq!(body["config"]["row_limit"], 7);

    // enable -> tools registered (via /tools list through DB check
    // would need the tools route; assert through capabilities).
    let (status, body) =
        send_empty(&boot.app, "POST", &format!("/api/v1/plugins/{id}/enable")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "enabled");
    assert_no_leaks(&body, &boot.data_dir);

    let (status, caps) = send_empty(
        &boot.app,
        "GET",
        &format!("/api/v1/plugins/{id}/capabilities"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{caps}");
    assert_eq!(caps["permissions"]["filesystem"], "none");
    assert_eq!(caps["permissions"]["network"], "none");
    assert_eq!(
        caps["tools"][0]["key"],
        "plugin.com-example-csv-tools.csv-summarize"
    );
    assert_no_leaks(&caps, &boot.data_dir);

    // list + versions + get
    let (status, body) = send_empty(&boot.app, "GET", "/api/v1/plugins").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    let (status, body) =
        send_empty(&boot.app, "GET", &format!("/api/v1/plugins/{id}/versions")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), 1);

    // disable stops calls (status flips; DB projection checked here).
    let (status, body) =
        send_empty(&boot.app, "POST", &format!("/api/v1/plugins/{id}/disable")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "disabled");
    let enabled_flag: bool = sqlx::query_scalar(
        "SELECT enabled FROM tools WHERE key = 'plugin.com-example-csv-tools.csv-summarize'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!enabled_flag);

    // uninstall -> row kept, bundle gone.
    let (status, body) = send_empty(
        &boot.app,
        "POST",
        &format!("/api/v1/plugins/{id}/uninstall"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "uninstalled");
    assert_no_leaks(&body, &boot.data_dir);
    let bundle = boot
        .data_dir
        .join("plugins")
        .join("com.example.csv-tools")
        .join("0.1.0");
    assert!(!bundle.exists(), "uninstall removes the bundle");
    let (status, body) = send_empty(&boot.app, "GET", &format!("/api/v1/plugins/{id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "uninstalled");

    // unknown plugin -> 404
    let (status, body) = send_empty(
        &boot.app,
        "GET",
        &format!("/api/v1/plugins/{}", Uuid::now_v7()),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    assert_eq!(body["error"]["code"], "not_found");
}

#[sqlx::test]
async fn checksum_and_validation_errors(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let boot = boot(pool.clone(), true);
    let bad = write_bundle(&boot.incoming, &manifest(), &echo_wasm(), true);

    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/plugins/discover",
        &json!({ "source_dir": bad.to_string_lossy() }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "checksum_mismatch");

    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/plugins/install",
        &json!({ "source_dir": bad.to_string_lossy() }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "checksum_mismatch");

    // widened permissions manifest -> validation_error
    let mut wide = manifest();
    wide["permissions"]["network"] = json!("http");
    let wide_source = write_bundle(&boot.incoming, &wide, &echo_wasm(), false);
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/plugins/discover",
        &json!({ "source_dir": wide_source.to_string_lossy() }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");

    // nothing persisted
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM plugins")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0);
}

#[sqlx::test]
async fn plugins_unavailable_without_manager(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let boot = boot(pool, false);
    let (status, body) = send_empty(&boot.app, "GET", "/api/v1/plugins").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "plugins_unavailable");
}
