//! MEM-06 API degradation tests against a real Postgres (one isolated
//! database per test): `/ready` degraded-vs-unavailable reporting, chat
//! proceeding with the unavailable badge while the sidecar is down,
//! API-restart (fresh `AppState` over the same Postgres) preserving
//! retrievals, disk-full writes leaving no partial audit, and agent
//! writes being rejected. The sidecar itself is faked at the
//! `MemoryPort`/`MemoryWritePort`/`Readiness` seams — process-level
//! scenarios live in `ishtar-memory/tests/resilience.rs`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, CompositeReadiness, MemoryReadiness, Readiness, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, MemoryError, MemoryItem, MemoryPort,
    MemoryRetrievalRepository, MemoryWritePort, ModelGateway, ModelSummary, PromptReceipt,
    ProviderSummary, RecallPacket, RecallRequest, ScopeRef, SkillDetail, SkillSummary,
};
use ishtar_core::services::MemoryAdminService;
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgMemoryAdminRepository, PgMemoryRetrievalRepository,
    PgMessageRepository, PgProjectRepository, PgReadiness, PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

// -- fake gateway ------------------------------------------------------------

struct FakeGateway {
    session_counter: AtomicUsize,
    prompt_counter: AtomicUsize,
    prompts: TokioMutex<Vec<(String, GatewayPrompt)>>,
    sender: broadcast::Sender<GatewayEvent>,
}

impl FakeGateway {
    fn new() -> Arc<Self> {
        let (sender, _) = broadcast::channel(64);
        Arc::new(Self {
            session_counter: AtomicUsize::new(0),
            prompt_counter: AtomicUsize::new(0),
            prompts: TokioMutex::new(Vec::new()),
            sender,
        })
    }

    async fn prompts(&self) -> Vec<(String, GatewayPrompt)> {
        self.prompts.lock().await.clone()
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
        Ok(vec![ModelSummary {
            provider_id: "opencode".to_owned(),
            model_id: "small".to_owned(),
            name: "Small".to_owned(),
            tools: true,
            context_limit: Some(200_000),
            output_limit: None,
            enabled: true,
        }])
    }

    async fn create_session(
        &self,
        request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        let n = self.session_counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(GatewaySession {
            id: format!("ses_fake_{n}"),
            title: request.title,
            model_provider: request
                .model
                .as_ref()
                .map(|model| model.provider_id.clone()),
            model_id: request.model.as_ref().map(|model| model.model_id.clone()),
            raw: json!({}),
        })
    }

    async fn archive_session(&self, _session_id: &str) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn prompt(
        &self,
        session_id: &str,
        request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        self.prompts
            .lock()
            .await
            .push((session_id.to_owned(), request));
        let n = self.prompt_counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(PromptReceipt {
            message_id: format!("msg_user_{n}"),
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

    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

// -- switchable fake memory port ----------------------------------------------

/// Recall outcome can be flipped mid-test (sidecar down/up) under one
/// wired `AppState`, mirroring supervisor recovery behind a stable port.
struct SwitchableMemory {
    outcome: TokioMutex<Result<RecallPacket, MemoryError>>,
    calls: AtomicUsize,
}

impl SwitchableMemory {
    fn new(outcome: Result<RecallPacket, MemoryError>) -> Arc<Self> {
        Arc::new(Self {
            outcome: TokioMutex::new(outcome),
            calls: AtomicUsize::new(0),
        })
    }

    async fn set(&self, outcome: Result<RecallPacket, MemoryError>) {
        *self.outcome.lock().await = outcome;
    }
}

#[async_trait]
impl MemoryPort for SwitchableMemory {
    async fn recall(&self, _request: RecallRequest) -> Result<RecallPacket, MemoryError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.outcome.lock().await.clone()
    }

    async fn search(
        &self,
        _scope: ScopeRef,
        _query: &str,
        _limit: u64,
    ) -> Result<Vec<MemoryItem>, MemoryError> {
        Ok(Vec::new())
    }

    async fn get_fact(
        &self,
        _scope: ScopeRef,
        _id: i64,
    ) -> Result<Option<MemoryItem>, MemoryError> {
        Ok(None)
    }

    async fn list_skills(&self) -> Result<Vec<SkillSummary>, MemoryError> {
        Ok(Vec::new())
    }

    async fn get_skill(&self, id: i64) -> Result<Option<SkillDetail>, MemoryError> {
        let _ = id;
        Ok(None)
    }
}

// -- scripted readiness ---------------------------------------------------------

struct ScriptedReadiness {
    check_ok: bool,
    memory: Option<MemoryReadiness>,
}

#[async_trait]
impl Readiness for ScriptedReadiness {
    async fn check(&self) -> Result<(), String> {
        if self.check_ok {
            Ok(())
        } else {
            Err("primary dependency unreachable".to_owned())
        }
    }

    async fn memory_status(&self) -> Option<MemoryReadiness> {
        self.memory.clone()
    }
}

fn composite(pool: &PgPool, memory: MemoryReadiness) -> Arc<dyn Readiness> {
    Arc::new(CompositeReadiness::with_memory(
        Arc::new(PgReadiness::new(pool.clone())),
        Arc::new(ScriptedReadiness {
            check_ok: true,
            memory: Some(memory),
        }),
    ))
}

// -- fake writes (disk-full toggle) ---------------------------------------------

#[derive(Default)]
struct FakeWrites {
    facts: TokioMutex<HashMap<i64, MemoryItem>>,
    next_id: TokioMutex<i64>,
    remember_calls: AtomicUsize,
    fail_storage: AtomicBool,
}

impl FakeWrites {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: TokioMutex::new(100),
            ..Self::default()
        })
    }
}

#[async_trait]
impl MemoryWritePort for FakeWrites {
    async fn remember(
        &self,
        scope: ScopeRef,
        statement: &str,
        _kind: &str,
        _source: Option<&str>,
        _idempotency_key: &str,
    ) -> Result<ishtar_core::ports::RememberedFact, MemoryError> {
        self.remember_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail_storage.load(Ordering::SeqCst) {
            return Err(MemoryError::Storage(
                "disk full: no space left on device".to_owned(),
            ));
        }
        let mut next = self.next_id.lock().await;
        *next += 1;
        let item = MemoryItem {
            kind: "fact".to_owned(),
            id: *next,
            text: statement.to_owned(),
            statement: Some(statement.to_owned()),
            scope: scope.label(),
            tx_from: Some(1_000),
            tokens: 3,
            ..Default::default()
        };
        self.facts.lock().await.insert(item.id, item.clone());
        Ok(ishtar_core::ports::RememberedFact {
            item,
            created: true,
        })
    }

    async fn correct(
        &self,
        _scope: ScopeRef,
        old_id: i64,
        _statement: &str,
        _actor: &str,
        _idempotency_key: &str,
    ) -> Result<ishtar_core::ports::CorrectedFact, MemoryError> {
        Err(MemoryError::NotFound(format!("fact {old_id} not found")))
    }

    async fn reverse(
        &self,
        _scope: ScopeRef,
        fact_id: i64,
        _actor: &str,
    ) -> Result<(), MemoryError> {
        Err(MemoryError::NotFound(format!("fact {fact_id} not found")))
    }

    async fn archive(
        &self,
        _scope: ScopeRef,
        fact_id: i64,
        _actor: &str,
    ) -> Result<(), MemoryError> {
        Err(MemoryError::NotFound(format!("fact {fact_id} not found")))
    }

    async fn get_fact(&self, _scope: ScopeRef, id: i64) -> Result<Option<MemoryItem>, MemoryError> {
        Ok(self.facts.lock().await.get(&id).cloned())
    }
}

// -- app state / request helpers ------------------------------------------------

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn build(pool: PgPool, readiness: Arc<dyn Readiness>, gateway: Arc<FakeGateway>) -> AppState {
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let gateway_dyn: Arc<dyn ModelGateway> = gateway;
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-mem06-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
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

fn with_memory(state: AppState, pool: &PgPool, memory: Arc<SwitchableMemory>) -> AppState {
    let retrievals: Arc<dyn MemoryRetrievalRepository> =
        Arc::new(PgMemoryRetrievalRepository::new(pool.clone()));
    let memory_dyn: Arc<dyn MemoryPort> = memory;
    state.with_memory_context(memory_dyn, retrievals)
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

fn unauthed_get(uri: &str) -> Request<Body> {
    Request::builder().uri(uri).body(Body::empty()).unwrap()
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn create_session(app: &axum::Router) -> String {
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/sessions",
            Some(r#"{"title":"T"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    body_json(response).await["id"].as_str().unwrap().to_owned()
}

async fn post_message(
    app: &axum::Router,
    session_id: &str,
    text: &str,
) -> axum::response::Response {
    let body = json!({ "text": text }).to_string();
    app.clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/messages"),
            Some(&body),
        ))
        .await
        .unwrap()
}

async fn get_messages(app: &axum::Router, session_id: &str) -> Value {
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/sessions/{session_id}/messages"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await["items"].clone()
}

async fn get_ready(app: &axum::Router) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(unauthed_get("/api/v1/ready"))
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    // Table names are fixed literals in these tests.
    sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

fn sample_packet() -> RecallPacket {
    RecallPacket {
        items: vec![MemoryItem {
            kind: "fact".to_owned(),
            id: 17,
            text: "the ham is smoked".to_owned(),
            score: 0.9,
            why: "T1:ham=17".to_owned(),
            tokens: 5,
            scope: "global".to_owned(),
            ..Default::default()
        }],
        tokens: 5,
        degraded: false,
        scopes: vec![ScopeRef::Global],
        warnings: Vec::new(),
    }
}

// -- /ready reporting -----------------------------------------------------------

#[sqlx::test]
async fn ready_reports_degraded_not_unavailable_when_only_project_memory_fails(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let project = Uuid::now_v7();
    let detail = format!("project:{project} (file is not a database)");
    let app = router(build(
        pool.clone(),
        composite(&pool, MemoryReadiness::Degraded(detail.clone())),
        FakeGateway::new(),
    ));

    let (status, body) = get_ready(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"], "degraded", "body: {body}");
    assert_ne!(body["status"], "unavailable");
    assert_eq!(body["memory"], "degraded");
    assert_eq!(body["memory_detail"], detail);

    let response = app
        .clone()
        .oneshot(unauthed_get("/api/v1/health"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["status"], "ok");
}

#[sqlx::test]
async fn ready_ok_when_memory_healthy(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(build(
        pool.clone(),
        composite(&pool, MemoryReadiness::Healthy),
        FakeGateway::new(),
    ));

    let (status, body) = get_ready(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert_eq!(body["memory"], "healthy");
    assert!(body.get("memory_detail").is_none(), "body: {body}");
}

#[sqlx::test]
async fn ready_unavailable_only_when_primary_fails(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let readiness: Arc<dyn Readiness> = Arc::new(CompositeReadiness::with_memory(
        Arc::new(ScriptedReadiness {
            check_ok: false,
            memory: None,
        }),
        Arc::new(ScriptedReadiness {
            check_ok: true,
            memory: Some(MemoryReadiness::Degraded(
                "project scope failing".to_owned(),
            )),
        }),
    ));
    let app = router(build(pool, readiness, FakeGateway::new()));

    let (status, body) = get_ready(&app).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["status"], "unavailable");
    assert_eq!(body["memory"], "degraded");
}

#[sqlx::test]
async fn ready_omits_memory_when_none_wired(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    // Pre-MEM-06 shape: Postgres-only readiness, exact {"status":"ok"}.
    let app = router(build(
        pool.clone(),
        Arc::new(PgReadiness::new(pool)),
        FakeGateway::new(),
    ));

    let (status, body) = get_ready(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "ok");
    assert!(body.get("memory").is_none(), "body: {body}");
    assert_eq!(body["worker"], "degraded", "no heartbeat rows: {body}");
}

#[sqlx::test]
async fn ready_reports_worker_ok_when_heartbeat_fresh_degraded_when_stale_or_stopping(
    pool: PgPool,
) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(build(
        pool.clone(),
        composite(&pool, MemoryReadiness::Healthy),
        FakeGateway::new(),
    ));

    // No heartbeats yet: worker degraded, existing status/memory intact.
    let (status, body) = get_ready(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["status"], "ok");
    assert_eq!(body["memory"], "healthy");
    assert_eq!(body["worker"], "degraded");

    sqlx::query(
        "INSERT INTO worker_heartbeats (worker_id, status, started_at, last_seen) \
         VALUES ('w1', 'ok', now(), now())",
    )
    .execute(&pool)
    .await
    .unwrap();
    let (status, body) = get_ready(&app).await;
    assert_eq!(status, StatusCode::OK, "body: {body}");
    assert_eq!(body["worker"], "ok", "fresh heartbeat: {body}");
    assert_eq!(body["status"], "ok");

    sqlx::query("UPDATE worker_heartbeats SET last_seen = now() - interval '31 seconds'")
        .execute(&pool)
        .await
        .unwrap();
    let (_status, body) = get_ready(&app).await;
    assert_eq!(body["worker"], "degraded", "stale heartbeat: {body}");

    sqlx::query("UPDATE worker_heartbeats SET last_seen = now(), status = 'stopping'")
        .execute(&pool)
        .await
        .unwrap();
    let (_status, body) = get_ready(&app).await;
    assert_eq!(body["worker"], "degraded", "stopping heartbeat: {body}");
}

// -- chat degradation + recovery ------------------------------------------------

#[sqlx::test]
async fn sidecar_down_chat_still_works_badge_unavailable_then_recovers(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let memory = SwitchableMemory::new(Err(MemoryError::Unavailable("sidecar down".to_owned())));
    let app = router(with_memory(
        build(
            pool.clone(),
            composite(
                &pool,
                MemoryReadiness::Unavailable("sidecar down".to_owned()),
            ),
            gateway.clone(),
        ),
        &pool,
        memory.clone(),
    ));
    let session_id = create_session(&app).await;

    // Chat works without memory: prompt goes out plain, badge metadata set,
    // no retrieval row.
    let response = post_message(&app, &session_id, "hello there").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(gateway.prompts().await[0].1.text, "hello there");
    let items = get_messages(&app, &session_id).await;
    assert_eq!(items[0]["metadata"]["memory"], "unavailable");
    assert!(items[0]["metadata"].get("memory_retrieval_id").is_none());
    assert_eq!(count(&pool, "memory_retrievals").await, 0);

    let (status, body) = get_ready(&app).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "degraded");
    assert_eq!(body["memory"], "unavailable");

    // Sidecar recovers behind the same port: next turn injects memory and
    // records provenance again. (Fresh session: the silent fake gateway
    // never completes turn 1's stream, and COR-07 allows one in-flight
    // prompt per session.)
    memory.set(Ok(sample_packet())).await;
    let session2 = create_session(&app).await;
    let response = post_message(&app, &session2, "what time is lunch?").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let prompts = gateway.prompts().await;
    assert_eq!(prompts.len(), 2);
    assert!(
        prompts[1].1.text.starts_with("<memory>\n"),
        "{}",
        prompts[1].1.text
    );
    assert!(prompts[1].1.text.contains("the ham is smoked"));

    let items = get_messages(&app, &session2).await;
    assert_eq!(items[0]["metadata"]["memory"], Value::Null);
    assert!(items[0]["metadata"]["memory_retrieval_id"].is_string());
    assert_eq!(count(&pool, "memory_retrievals").await, 1);
}

#[sqlx::test]
async fn restart_api_state_over_same_postgres_preserves_retrievals(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();

    // "Process 1": healthy memory, one chat turn -> one retrieval row.
    let memory1 = SwitchableMemory::new(Ok(sample_packet()));
    let app1 = router(with_memory(
        build(
            pool.clone(),
            Arc::new(PgReadiness::new(pool.clone())),
            gateway.clone(),
        ),
        &pool,
        memory1,
    ));
    let session_id = create_session(&app1).await;
    let response = post_message(&app1, &session_id, "first turn").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(count(&pool, "memory_retrievals").await, 1);

    // "Restarted API": brand-new AppState/repos over the same Postgres,
    // sidecar currently down. Chat still works; no new retrieval row.
    // (Fresh sessions per process: the silent fake gateway never
    // completes a turn's stream, and COR-07 allows one in-flight prompt
    // per session.)
    let memory2 = SwitchableMemory::new(Err(MemoryError::Unavailable(
        "sidecar down after restart".to_owned(),
    )));
    let app2 = router(with_memory(
        build(
            pool.clone(),
            Arc::new(PgReadiness::new(pool.clone())),
            gateway.clone(),
        ),
        &pool,
        memory2,
    ));
    let session2 = create_session(&app2).await;
    let response = post_message(&app2, &session2, "second turn").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(count(&pool, "memory_retrievals").await, 1);

    // Sidecar back (new supervisor behind the port) + another fresh state:
    // recall works and provenance accumulates; old rows still readable.
    let memory3 = SwitchableMemory::new(Ok(sample_packet()));
    let app3 = router(with_memory(
        build(
            pool.clone(),
            Arc::new(PgReadiness::new(pool.clone())),
            gateway.clone(),
        ),
        &pool,
        memory3,
    ));
    let session3 = create_session(&app3).await;
    let response = post_message(&app3, &session3, "third turn").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(count(&pool, "memory_retrievals").await, 2);

    let response = app3
        .clone()
        .oneshot(request("GET", "/api/v1/memories/retrievals", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = body_json(response).await;
    assert_eq!(body["items"].as_array().unwrap().len(), 2);

    // Per-turn badge outcomes across the three processes.
    let first = get_messages(&app3, &session_id).await;
    assert!(first[0]["metadata"]["memory_retrieval_id"].is_string());
    let second = get_messages(&app3, &session2).await;
    assert_eq!(second[0]["metadata"]["memory"], "unavailable");
    let third = get_messages(&app3, &session3).await;
    assert!(third[0]["metadata"]["memory_retrieval_id"].is_string());
}

#[sqlx::test]
async fn memory_unwired_chat_works_and_memory_routes_are_503(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    // No with_memory_context / with_memory_admin: the MEM-01 invalid-config
    // and sidecar-unwired shapes in apps/api composition.
    let app = router(build(
        pool.clone(),
        Arc::new(PgReadiness::new(pool.clone())),
        gateway.clone(),
    ));
    let session_id = create_session(&app).await;

    let response = post_message(&app, &session_id, "still works").await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    assert_eq!(gateway.prompts().await[0].1.text, "still works");

    let response = app
        .clone()
        .oneshot(request("GET", "/api/v1/memories?scope=global", None))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);

    let mut remember = request(
        "POST",
        "/api/v1/memories/remember",
        Some(r#"{"scope":"global","statement":"A fact","reason":"because"}"#),
    );
    remember
        .headers_mut()
        .insert("idempotency-key", "unwired-1".parse().unwrap());
    let response = app.clone().oneshot(remember).await.unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
}

// -- write degradation ----------------------------------------------------------

fn build_with_writes(pool: PgPool, writes: Arc<FakeWrites>) -> AppState {
    let bus = EventBus::new();
    let admin_repo = Arc::new(PgMemoryAdminRepository::new(pool.clone(), bus));
    let writes_dyn: Arc<dyn MemoryWritePort> = writes;
    let readiness: Arc<dyn Readiness> = Arc::new(PgReadiness::new(pool.clone()));
    build(pool, readiness, FakeGateway::new())
        .with_memory_admin(Arc::new(MemoryAdminService::new(writes_dyn, admin_repo)))
}

async fn assert_no_local_write_rows(pool: &PgPool) {
    assert_eq!(count(pool, "memory_corrections").await, 0);
    assert_eq!(count(pool, "audit_logs").await, 0);
    assert_eq!(count(pool, "events").await, 0);
    assert_eq!(count(pool, "idempotency_keys").await, 0);
}

#[sqlx::test]
async fn disk_full_write_is_502_with_no_partial_audit_then_retry_succeeds(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    writes.fail_storage.store(true, Ordering::SeqCst);
    let app = router(build_with_writes(pool.clone(), writes.clone()));
    let body = r#"{"scope":"global","statement":"The ham is smoked","reason":"user told me"}"#;

    let mut req = request("POST", "/api/v1/memories/remember", Some(body));
    req.headers_mut()
        .insert("idempotency-key", "disk-full-1".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    let error = body_json(response).await;
    assert_eq!(
        error["error"]["code"], "memory_write_failed",
        "body: {error}"
    );
    let cause = error["error"]["details"]["cause"]
        .as_str()
        .unwrap_or_default();
    assert!(cause.contains("disk full"), "cause should explain: {error}");
    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 1);
    assert_no_local_write_rows(&pool).await;

    // Disk freed: retrying under the same Idempotency-Key succeeds (the
    // failed attempt recorded nothing, so no replay conflict).
    writes.fail_storage.store(false, Ordering::SeqCst);
    let mut req = request("POST", "/api/v1/memories/remember", Some(body));
    req.headers_mut()
        .insert("idempotency-key", "disk-full-1".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(count(&pool, "memory_corrections").await, 1);
    assert_eq!(count(&pool, "audit_logs").await, 1);
}

#[sqlx::test]
async fn agent_actor_write_is_rejected_without_sidecar_call(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    let app = router(build_with_writes(pool.clone(), writes.clone()));

    let mut req = request(
        "POST",
        "/api/v1/memories/remember",
        Some(
            r#"{"scope":"global","statement":"Agents must not write","reason":"policy","actor":"agent:worker-1"}"#,
        ),
    );
    req.headers_mut()
        .insert("idempotency-key", "agent-1".parse().unwrap());
    let response = app.clone().oneshot(req).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    let error = body_json(response).await;
    assert_eq!(
        error["error"]["code"], "agent_write_not_allowed",
        "body: {error}"
    );
    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 0);
    assert_no_local_write_rows(&pool).await;
}
