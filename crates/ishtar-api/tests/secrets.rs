//! EXT-05 encrypted connections HTTP tests against real Postgres:
//! secret never serialized/stored plaintext, rotation endpoints,
//! health transitions, event/audit hygiene, and the unwired 503.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    ConnectionRepository, CreateGatewaySession, CredentialRepository, GatewayError, GatewayEvent,
    GatewayHealth, GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway,
    ModelSummary, ProjectRepository, ProviderSummary,
};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgAuditRepository, PgConnectionRepository,
    PgCredentialRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_security::{ConnectionService, ConnectionTester, CredentialService, KeyRing, MasterKey};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

const SENTINEL: &str = "SENTINEL-SECRET-VALUE-1234";
const SENTINEL2: &str = "SENTINEL-ROTATED-VALUE-9876";
const SENTINEL3: &str = "SENTINEL-THIRD-VALUE-5555";

struct FakeGateway {
    counter: AtomicUsize,
    sender: broadcast::Sender<GatewayEvent>,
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
            "no model in secret tests".to_owned(),
        ))
    }
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

type RecordedCall = (String, Vec<(String, String)>);

struct FakeTester {
    status: Mutex<u16>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl FakeTester {
    fn new(status: u16) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(status),
            calls: Mutex::new(Vec::new()),
        })
    }
    fn set_status(&self, status: u16) {
        *self.status.lock().unwrap() = status;
    }
    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ConnectionTester for FakeTester {
    async fn test_http(&self, url: &str, headers: Vec<(String, String)>) -> Result<u16, String> {
        self.calls.lock().unwrap().push((url.to_owned(), headers));
        Ok(*self.status.lock().unwrap())
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn scratch(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ishtar-ext05-api-{tag}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

struct Boot {
    app: axum::Router,
    credentials: Option<Arc<CredentialService>>,
    tester: Arc<FakeTester>,
}

fn boot(pool: PgPool, with_connections: bool) -> Boot {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let (sender, _) = broadcast::channel(16);
    let gateway_dyn: Arc<dyn ModelGateway> = Arc::new(FakeGateway {
        counter: AtomicUsize::new(0),
        sender,
    });
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(scratch("blobs"))),
        projects.clone() as Arc<dyn ProjectRepository>,
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let mut state = AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        gateway_dyn,
        artifacts,
        events.clone(),
        bus.clone(),
    );
    let tester = FakeTester::new(200);
    let mut credentials: Option<Arc<CredentialService>> = None;
    if with_connections {
        let audit = Arc::new(PgAuditRepository::new(pool.clone(), bus.clone()));
        let cred_service = Arc::new(
            CredentialService::new(
                Arc::new(PgCredentialRepository::new(pool.clone()))
                    as Arc<dyn CredentialRepository>,
                KeyRing::single(MasterKey::from_bytes([1u8; 32]), 1).unwrap(),
            )
            .with_events(events.clone())
            .with_audit(audit.clone()),
        );
        let conn_service = Arc::new(
            ConnectionService::new(
                Arc::new(PgConnectionRepository::new(pool.clone()))
                    as Arc<dyn ConnectionRepository>,
                cred_service.clone(),
            )
            .with_events(events)
            .with_audit(audit)
            .with_tester(tester.clone() as Arc<dyn ConnectionTester>),
        );
        credentials = Some(cred_service.clone());
        state = state.with_connections(cred_service, conn_service);
    }
    Boot {
        app: router(state),
        credentials,
        tester,
    }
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

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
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

fn assert_no_secret_leaks(body: &Value) {
    let text = body.to_string();
    for leaked in [SENTINEL, SENTINEL2, SENTINEL3, "execution_token"] {
        assert!(!text.contains(leaked), "response leaked {leaked}: {text}");
    }
    assert!(
        !text.contains("ciphertext"),
        "response leaked ciphertext: {text}"
    );
    assert!(!text.contains("\"nonce\""), "response leaked nonce: {text}");
    assert!(
        !text.contains("secret_ref"),
        "response leaked secret_ref: {text}"
    );
}

#[sqlx::test]
async fn migration_tail_is_22_and_connections_tables_exist(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let max: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    // Message deletion added 0022_message_deletion after EXT-06's tail.
    assert_eq!(max, 22);
    for table in ["credentials", "connections"] {
        let exists: Option<String> = sqlx::query_scalar("SELECT to_regclass($1)::text")
            .bind(format!("public.{table}"))
            .fetch_one(&pool)
            .await
            .unwrap();
        assert!(exists.is_some(), "{table} table missing");
    }
}

#[sqlx::test]
async fn connections_unavailable_when_unwired(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let boot = boot(pool, false);
    let (status, body) = send_empty(&boot.app, "GET", "/api/v1/connections").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "connections_unavailable");
    let (status, body) = send_empty(&boot.app, "POST", "/api/v1/credentials/rotate-key").await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE, "{body}");
    assert_eq!(body["error"]["code"], "connections_unavailable");
}

#[sqlx::test]
async fn connections_lifecycle_rotation_and_hygiene(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    // rotate-key reads the NEXT key from env at request time.
    // SAFETY: only this test uses ISHTAR_MASTER_KEY_NEXT* in this
    // binary, and it sets/removes them around its own calls.
    unsafe {
        std::env::remove_var("ISHTAR_MASTER_KEY_NEXT");
    }
    // SAFETY: see above — single-test env use.
    unsafe {
        std::env::remove_var("ISHTAR_MASTER_KEY_NEXT_VERSION");
    }
    let boot = boot(pool.clone(), true);
    let credentials = boot.credentials.clone().unwrap();

    // --- create with sentinel secret + dirty config ---
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/connections",
        &json!({
            "provider": "http",
            "name": "hook",
            "config": {
                "url": "https://example.com/hook",
                "api_key": SENTINEL,
                "password": SENTINEL,
                "_execution_token": SENTINEL,
                "execution_token": SENTINEL
            },
            "secret": SENTINEL
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_no_secret_leaks(&body);
    assert_eq!(body["secret_configured"], json!(true));
    assert_eq!(body["status"], "disabled");
    assert_eq!(body["config"]["url"], "https://example.com/hook");
    let conn_id = body["id"].as_str().unwrap().to_owned();

    // DB: encrypted at rest, config clean.
    let (ciphertext, nonce, key_version, cred_id): (Vec<u8>, Vec<u8>, i32, Uuid) = sqlx::query_as(
        "SELECT c.ciphertext, c.nonce, c.key_version, c.id \
             FROM credentials c \
             JOIN connections k ON k.secret_ref = c.id WHERE k.id = $1",
    )
    .bind(conn_id.parse::<Uuid>().unwrap())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_ne!(ciphertext, SENTINEL.as_bytes());
    assert_eq!(nonce.len(), 12);
    assert_eq!(key_version, 1);
    assert!(!format!("{body}").contains(&STANDARD.encode(&ciphertext)));
    let config_text: String =
        sqlx::query_scalar("SELECT config::text FROM connections WHERE id = $1")
            .bind(conn_id.parse::<Uuid>().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(
        !config_text.contains(SENTINEL),
        "stored config leaked: {config_text}"
    );
    assert!(
        !config_text.contains("api_key"),
        "stored config leaked: {config_text}"
    );

    // --- validation + conflict ---
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/connections",
        &json!({ "provider": "", "name": "x", "config": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/connections",
        &json!({ "provider": "http", "name": "hook", "config": {} }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "conflict");

    // --- reads ---
    let (status, body) = send_empty(&boot.app, "GET", "/api/v1/connections").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_secret_leaks(&body);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
    let (status, body) =
        send_empty(&boot.app, "GET", &format!("/api/v1/connections/{conn_id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_secret_leaks(&body);

    // --- health test: connected, auth header injected, no leak ---
    let (status, body) = send_empty(
        &boot.app,
        "POST",
        &format!("/api/v1/connections/{conn_id}/test"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_secret_leaks(&body);
    assert_eq!(body["status"], "connected");
    assert_eq!(body["health"]["ok"], json!(true));
    assert_eq!(body["health"]["status_code"], json!(200));
    {
        let calls = boot.tester.calls();
        assert_eq!(calls.len(), 1);
        assert_eq!(
            calls[0].1,
            vec![("Authorization".to_owned(), format!("Bearer {SENTINEL}"))]
        );
    }
    boot.tester.set_status(401);
    let (status, body) = send_empty(
        &boot.app,
        "POST",
        &format!("/api/v1/connections/{conn_id}/test"),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "needs_auth");
    assert_no_secret_leaks(&body);

    // --- secret rotation via connection update ---
    let (status, body) = send_json(
        &boot.app,
        "PUT",
        &format!("/api/v1/connections/{conn_id}"),
        &json!({ "secret": SENTINEL2 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_secret_leaks(&body);
    let opened = credentials
        .get_decrypted_by_id(cred_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened.expose(), SENTINEL2);

    // --- standalone named credential (MCP resolver basis) ---
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/credentials",
        &json!({ "name": "mcp-token", "secret": SENTINEL }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_no_secret_leaks(&body);
    assert_eq!(body["name"], "mcp-token");
    let mcp_cred_id = body["id"].as_str().unwrap().to_owned();
    assert_eq!(
        credentials
            .get_decrypted_by_name("mcp-token")
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL
    );
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/credentials",
        &json!({ "name": "mcp-token", "secret": SENTINEL2 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "conflict");

    // Credentials list: metadata only.
    let (status, body) = send_empty(&boot.app, "GET", "/api/v1/credentials").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_secret_leaks(&body);
    assert_eq!(body["items"].as_array().unwrap().len(), 2);

    // --- retire check before migration: still in use ---
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/credentials/retire-key-version",
        &json!({ "version": 2 }),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "key_version_in_use");

    // --- key rotation via env NEXT key ---
    // SAFETY: see above — single-test env use.
    unsafe {
        std::env::set_var("ISHTAR_MASTER_KEY_NEXT", STANDARD.encode([2u8; 32]));
        std::env::set_var("ISHTAR_MASTER_KEY_NEXT_VERSION", "2");
    }
    let (status, body) = send_empty(&boot.app, "POST", "/api/v1/credentials/rotate-key").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["rotated_count"], json!(2));
    assert_no_secret_leaks(&body);
    let versions: Vec<i32> =
        sqlx::query_scalar("SELECT key_version FROM credentials ORDER BY name")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(versions, vec![2, 2]);
    // Still decryptable (service ring gained the new key).
    assert_eq!(
        credentials
            .get_decrypted_by_name("mcp-token")
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL
    );
    assert_eq!(
        credentials
            .get_decrypted_by_id(cred_id)
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL2
    );
    // Re-rotating to the same version conflicts.
    let (status, body) = send_empty(&boot.app, "POST", "/api/v1/credentials/rotate-key").await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");
    // SAFETY: only this test uses ISHTAR_MASTER_KEY_NEXT* in this
    // binary, and it sets/removes them around its own calls.
    unsafe {
        std::env::remove_var("ISHTAR_MASTER_KEY_NEXT");
    }
    // SAFETY: see above — single-test env use.
    unsafe {
        std::env::remove_var("ISHTAR_MASTER_KEY_NEXT_VERSION");
    }

    // --- retire now succeeds ---
    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/credentials/retire-key-version",
        &json!({ "version": 2 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["retired"], json!(true));
    assert_eq!(body["remaining_below"], json!(0));

    // --- per-credential secret rotation ---
    let (status, body) = send_json(
        &boot.app,
        "POST",
        &format!("/api/v1/credentials/{mcp_cred_id}/rotate-secret"),
        &json!({ "secret": SENTINEL3 }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_no_secret_leaks(&body);
    assert!(body["rotated_at"].is_string(), "{body}");
    assert_eq!(
        credentials
            .get_decrypted_by_name("mcp-token")
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL3
    );

    // --- events + audit hygiene scan ---
    let event_text: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(payload::text, ' '), '') FROM events \
         WHERE aggregate_type IN ('connection', 'credential')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for leaked in [SENTINEL, "ciphertext", "secret_ref", "execution_token"] {
        assert!(
            !event_text.contains(leaked),
            "events leaked {leaked}: {event_text}"
        );
    }
    let audit_text: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(payload::text, ' '), '') FROM audit_logs \
         WHERE target_type IN ('connection', 'credential')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    for leaked in [SENTINEL, "ciphertext", "secret_ref", "execution_token"] {
        assert!(
            !audit_text.contains(leaked),
            "audit leaked {leaked}: {audit_text}"
        );
    }

    // --- delete removes connection + credential ---
    let (status, _) = send_empty(
        &boot.app,
        "DELETE",
        &format!("/api/v1/connections/{conn_id}"),
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, body) =
        send_empty(&boot.app, "GET", &format!("/api/v1/connections/{conn_id}")).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "{body}");
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM credentials WHERE id = $1")
        .bind(cred_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}

#[sqlx::test]
async fn secret_shaped_config_keys_scrubbed_from_persisted_public_and_events(pool: PgPool) {
    // Important-1 regression (dedicated): `secret_ref`,
    // `ciphertext`, `nonce`, and `master_key` sentinels supplied
    // inside connection config must be absent from the persisted
    // config, every public API response, events, and audit rows —
    // on create and on update. The real FK stays populated only
    // from the generated `secret` credential.
    MIGRATOR.run(&pool).await.unwrap();
    let boot = boot(pool.clone(), true);
    let credentials = boot.credentials.clone().unwrap();
    const LEAKED: &[&str] = &[
        "SREF-SENTINEL",
        "CT-SENTINEL",
        "NONCE-SENTINEL",
        "MK-SENTINEL",
        "IMK-SENTINEL",
        "secret_ref",
        "ciphertext",
        "\"nonce\"",
        "master_key",
    ];
    let dirty = || {
        json!({
            "url": "https://example.com/hook",
            "secret_ref": "SREF-SENTINEL",
            "ciphertext": "CT-SENTINEL",
            "nonce": "NONCE-SENTINEL",
            "master_key": "MK-SENTINEL",
            "ishtar_master_key": "IMK-SENTINEL",
            "nested": { "keep": 1, "nonce": "NESTED-NONCE-SENTINEL" }
        })
    };
    let assert_clean = |text: &str, where_: &str| {
        for leaked in LEAKED {
            assert!(!text.contains(leaked), "{where_} leaked {leaked}: {text}");
        }
        assert!(!text.contains("NESTED-NONCE-SENTINEL"), "{where_}: {text}");
    };

    let (status, body) = send_json(
        &boot.app,
        "POST",
        "/api/v1/connections",
        &json!({
            "provider": "http",
            "name": "scrubhook",
            "config": dirty(),
            "secret": SENTINEL
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{body}");
    assert_clean(&body.to_string(), "create response");
    assert_eq!(body["secret_configured"], json!(true));
    assert_eq!(body["config"]["url"], "https://example.com/hook");
    assert_eq!(body["config"]["nested"]["keep"], json!(1));
    let conn_id = body["id"].as_str().unwrap().to_owned();

    // Persisted config clean; FK populated from generated secret.
    let (config_text, secret_ref): (String, Option<Uuid>) =
        sqlx::query_as("SELECT config::text, secret_ref FROM connections WHERE id = $1")
            .bind(conn_id.parse::<Uuid>().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_clean(&config_text, "persisted config");
    let cred_id = secret_ref.expect("FK populated from generated secret");
    assert_eq!(
        credentials
            .get_decrypted_by_id(cred_id)
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL
    );

    // Update with dirty config: still scrubbed everywhere.
    let (status, body) = send_json(
        &boot.app,
        "PUT",
        &format!("/api/v1/connections/{conn_id}"),
        &json!({ "config": dirty() }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_clean(&body.to_string(), "update response");
    assert_eq!(body["secret_configured"], json!(true));
    let config_text: String =
        sqlx::query_scalar("SELECT config::text FROM connections WHERE id = $1")
            .bind(conn_id.parse::<Uuid>().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_clean(&config_text, "persisted config after update");
    let secret_ref_after: Option<Uuid> =
        sqlx::query_scalar("SELECT secret_ref FROM connections WHERE id = $1")
            .bind(conn_id.parse::<Uuid>().unwrap())
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(
        secret_ref_after,
        Some(cred_id),
        "FK unchanged by config update"
    );

    // GET one + list clean.
    let (status, body) =
        send_empty(&boot.app, "GET", &format!("/api/v1/connections/{conn_id}")).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_clean(&body.to_string(), "get response");
    let (status, body) = send_empty(&boot.app, "GET", "/api/v1/connections").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_clean(&body.to_string(), "list response");

    // Events + audit clean.
    let event_text: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(payload::text, ' '), '') FROM events \
         WHERE aggregate_type IN ('connection', 'credential')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_clean(&event_text, "events");
    let audit_text: String = sqlx::query_scalar(
        "SELECT COALESCE(string_agg(payload::text, ' '), '') FROM audit_logs \
         WHERE target_type IN ('connection', 'credential')",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_clean(&audit_text, "audit");
}
