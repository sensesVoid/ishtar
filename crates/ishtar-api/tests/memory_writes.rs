//! MEM-05 memory write API tests against a real Postgres (one
//! isolated database per test) with a fake `MemoryWritePort` that
//! mirrors the sidecar's write semantics (idempotent remember/
//! correct, reversible retirement) and records every call, so
//! "rejected before the sidecar" and replay-without-sidecar-call
//! are directly observable. Local bookkeeping uses the real
//! `PgMemoryAdminRepository`.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CorrectedFact, CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage,
    GatewayPrompt, GatewaySession, InstructionEntry, MemoryError, MemoryItem, MemoryWritePort,
    ModelGateway, ModelSummary, PromptReceipt, ProviderSummary, RememberedFact, ScopeRef,
};
use ishtar_core::services::MemoryAdminService;
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgMemoryAdminRepository, PgMessageRepository,
    PgProjectRepository, PgReadiness, PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

// -- fake gateway (only what AppState::new requires) -------------------

struct FakeGateway {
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
        Ok(GatewaySession {
            id: "ses_fake".to_owned(),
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
    ) -> Result<PromptReceipt, GatewayError> {
        Ok(PromptReceipt {
            message_id: "msg_1".to_owned(),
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

// -- fake sidecar write port ---------------------------------------------

fn fact_item(id: i64, statement: &str, scope: ScopeRef) -> MemoryItem {
    MemoryItem {
        kind: "fact".to_owned(),
        id,
        text: statement.to_owned(),
        statement: Some(statement.to_owned()),
        scope: scope.label(),
        tx_from: Some(1_000),
        tokens: 3,
        ..Default::default()
    }
}

#[derive(Default)]
struct FakeWrites {
    facts: TokioMutex<HashMap<i64, MemoryItem>>,
    idem: TokioMutex<HashMap<String, i64>>,
    next_id: TokioMutex<i64>,
    remember_calls: AtomicUsize,
    correct_calls: AtomicUsize,
    fail: AtomicBool,
}

impl FakeWrites {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            next_id: TokioMutex::new(100),
            ..Self::default()
        })
    }

    async fn seed(&self, item: MemoryItem) {
        self.facts.lock().await.insert(item.id, item);
    }

    async fn fact(&self, id: i64) -> Option<MemoryItem> {
        self.facts.lock().await.get(&id).cloned()
    }

    async fn insert(
        &self,
        statement: &str,
        scope: ScopeRef,
        contradicts: Option<i64>,
    ) -> MemoryItem {
        let mut next = self.next_id.lock().await;
        *next += 1;
        let mut item = fact_item(*next, statement, scope);
        item.contradicts = contradicts;
        self.facts.lock().await.insert(item.id, item.clone());
        item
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
        idempotency_key: &str,
    ) -> Result<RememberedFact, MemoryError> {
        self.remember_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(MemoryError::Unavailable("sidecar down".to_owned()));
        }
        if let Some(id) = self.idem.lock().await.get(idempotency_key) {
            let item = self.facts.lock().await[id].clone();
            return Ok(RememberedFact {
                item,
                created: false,
            });
        }
        let normalized = statement
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        let existing = self
            .facts
            .lock()
            .await
            .values()
            .find(|item| {
                item.tx_to.is_none()
                    && item
                        .statement
                        .as_deref()
                        .unwrap_or_default()
                        .split_whitespace()
                        .collect::<Vec<_>>()
                        .join(" ")
                        .to_lowercase()
                        == normalized
            })
            .cloned();
        if let Some(item) = existing {
            self.idem
                .lock()
                .await
                .insert(idempotency_key.to_owned(), item.id);
            return Ok(RememberedFact {
                item,
                created: false,
            });
        }
        let item = self.insert(statement, scope, None).await;
        self.idem
            .lock()
            .await
            .insert(idempotency_key.to_owned(), item.id);
        Ok(RememberedFact {
            item,
            created: true,
        })
    }

    async fn correct(
        &self,
        scope: ScopeRef,
        old_id: i64,
        statement: &str,
        _actor: &str,
        idempotency_key: &str,
    ) -> Result<CorrectedFact, MemoryError> {
        self.correct_calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(MemoryError::Unavailable("sidecar down".to_owned()));
        }
        if let Some(id) = self.idem.lock().await.get(idempotency_key) {
            let item = self.facts.lock().await[id].clone();
            return Ok(CorrectedFact {
                item,
                outcome: "replayed".to_owned(),
            });
        }
        if !self.facts.lock().await.contains_key(&old_id) {
            return Err(MemoryError::NotFound(format!("fact {old_id} not found")));
        }
        let item = self.insert(statement, scope, Some(old_id)).await;
        {
            let mut facts = self.facts.lock().await;
            let old = facts.get_mut(&old_id).expect("old exists");
            old.tx_to = Some(2_000);
            old.superseded_by = Some(item.id);
        }
        self.idem
            .lock()
            .await
            .insert(idempotency_key.to_owned(), item.id);
        Ok(CorrectedFact {
            item,
            outcome: "corrected".to_owned(),
        })
    }

    async fn reverse(
        &self,
        _scope: ScopeRef,
        fact_id: i64,
        _actor: &str,
    ) -> Result<(), MemoryError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(MemoryError::Unavailable("sidecar down".to_owned()));
        }
        let mut facts = self.facts.lock().await;
        let Some(item) = facts.get_mut(&fact_id) else {
            return Err(MemoryError::NotFound(format!("fact {fact_id} not found")));
        };
        item.tx_to = None;
        item.superseded_by = None;
        Ok(())
    }

    async fn archive(
        &self,
        _scope: ScopeRef,
        fact_id: i64,
        _actor: &str,
    ) -> Result<(), MemoryError> {
        if self.fail.load(Ordering::SeqCst) {
            return Err(MemoryError::Unavailable("sidecar down".to_owned()));
        }
        let mut facts = self.facts.lock().await;
        let Some(item) = facts.get_mut(&fact_id) else {
            return Err(MemoryError::NotFound(format!("fact {fact_id} not found")));
        };
        if item.tx_to.is_none() {
            item.tx_to = Some(3_000);
        }
        Ok(())
    }

    async fn get_fact(&self, _scope: ScopeRef, id: i64) -> Result<Option<MemoryItem>, MemoryError> {
        Ok(self.facts.lock().await.get(&id).cloned())
    }
}

// -- app state / request helpers ------------------------------------------

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn state(pool: PgPool, writes: Arc<FakeWrites>) -> AppState {
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let (sender, _) = broadcast::channel(8);
    let gateway: Arc<dyn ModelGateway> = Arc::new(FakeGateway { sender });
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-mem05-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let admin_repo = Arc::new(PgMemoryAdminRepository::new(pool.clone(), bus.clone()));
    let writes_dyn: Arc<dyn MemoryWritePort> = writes;
    AppState::new(
        settings(),
        Arc::new(PgReadiness::new(pool)),
        projects,
        sessions,
        messages,
        gateway,
        artifacts,
        events,
        bus,
    )
    .with_memory_admin(Arc::new(MemoryAdminService::new(writes_dyn, admin_repo)))
}

fn request(
    method: &str,
    uri: &str,
    body: Option<&str>,
    idempotency_key: Option<&str>,
    auth: bool,
) -> Request<Body> {
    let mut builder = Request::builder().method(method).uri(uri);
    if auth {
        builder = builder.header("authorization", "Bearer test-token");
    }
    if let Some(key) = idempotency_key {
        builder = builder.header("idempotency-key", key);
    }
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(Body::from(body.unwrap_or_default().to_owned()))
        .unwrap()
}

fn authed(method: &str, uri: &str, body: Option<&str>, key: &str) -> Request<Body> {
    request(method, uri, body, Some(key), true)
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap_or(Value::Null)
}

async fn count(pool: &PgPool, table: &str) -> i64 {
    // Table names are fixed literals in these tests.
    sqlx::query_scalar(&format!("SELECT count(*) FROM {table}"))
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn assert_no_local_rows(pool: &PgPool) {
    assert_eq!(count(pool, "memory_corrections").await, 0);
    assert_eq!(count(pool, "audit_logs").await, 0);
    assert_eq!(count(pool, "events").await, 0);
    assert_eq!(count(pool, "idempotency_keys").await, 0);
}

// -- tests -----------------------------------------------------------------

#[sqlx::test]
async fn remember_creates_correction_event_audit_and_replays(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    let app = router(state(pool.clone(), writes.clone()));
    let body = r#"{"scope":"global","statement":"The ham is smoked","reason":"user told me","actor":"user"}"#;

    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(body),
            "key-1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let created = body_json(response).await;
    let item_id = created["item"]["id"].as_i64().expect("item id");
    assert_eq!(created["created"], true);

    // Correction + audit + event + idempotency, exactly once each.
    let correction: (
        String,
        String,
        i64,
        String,
        String,
        Option<Value>,
        Option<Value>,
    ) = sqlx::query_as(
        "SELECT scope, mem_table, mem_id, action, reason, before, after FROM memory_corrections",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(correction.0, "global");
    assert_eq!(correction.1, "fact");
    assert_eq!(correction.2, item_id);
    assert_eq!(correction.3, "remember");
    assert_eq!(correction.4, "user told me");
    assert!(correction.5.is_none());
    assert_eq!(correction.6.unwrap()["id"], item_id);

    let audit: (String, String, Option<String>, Value) =
        sqlx::query_as("SELECT actor_type, action, actor_id, payload FROM audit_logs")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(audit.0, "user");
    assert_eq!(audit.1, "memory.remember");
    assert_eq!(audit.2.as_deref(), Some("user"));
    assert!(!audit.3.to_string().contains("ham is smoked"));

    let event: (String, String, Value) =
        sqlx::query_as("SELECT type, aggregate_type, payload FROM events")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(event.0, "memory.corrected");
    assert_eq!(event.1, "memory_correction");
    assert_eq!(event.2["scope"], "global");
    assert_eq!(event.2["mem_id"], item_id);
    assert_eq!(event.2["action"], "remember");
    assert!(!event.2.to_string().contains("ham is smoked"));

    let idem_key: String = sqlx::query_scalar("SELECT key FROM idempotency_keys")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(idem_key.starts_with("memory.remember:"), "{idem_key}");

    // Replay: same key + same body returns the stored response
    // without another sidecar call or new local rows.
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(body),
            "key-1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    assert_eq!(body_json(response).await["item"]["id"], item_id);
    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 1);
    assert_eq!(count(&pool, "memory_corrections").await, 1);
    assert_eq!(count(&pool, "audit_logs").await, 1);
    assert_eq!(count(&pool, "events").await, 1);

    // Same key, different payload: 409 conflict, still no new write.
    let other = r#"{"scope":"global","statement":"Completely different","reason":"user told me","actor":"user"}"#;
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(other),
            "key-1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CONFLICT);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "idempotency_conflict"
    );
    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 1);
    assert_eq!(count(&pool, "memory_corrections").await, 1);
}

#[sqlx::test]
async fn missing_idempotency_key_and_missing_auth_are_rejected(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    let app = router(state(pool.clone(), writes.clone()));
    let body = r#"{"scope":"global","statement":"The ham is smoked","reason":"user told me"}"#;

    // No Idempotency-Key header (even with a body key): 422.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/memories/remember",
            Some(body),
            None,
            true,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "validation_error"
    );

    // No bearer token: 401 from the auth middleware.
    let response = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/memories/remember",
            Some(body),
            Some("key-1"),
            false,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 0);
    assert_no_local_rows(&pool).await;
}

#[sqlx::test]
async fn secret_like_statement_rejected_before_sidecar(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    let app = router(state(pool.clone(), writes.clone()));
    let body = r#"{"scope":"global","statement":"rotate AKIAIOSFODNN7EXAMPLE weekly","reason":"housekeeping"}"#;

    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(body),
            "key-secret",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let error = body_json(response).await;
    assert_eq!(error["error"]["code"], "secret_detected");
    assert_eq!(error["error"]["details"]["pattern_class"], "aws_access_key");
    assert!(
        !error.to_string().contains("AKIAIOSFODNN7EXAMPLE"),
        "response must name the pattern class only: {error}"
    );

    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 0);
    assert_no_local_rows(&pool).await;
}

#[sqlx::test]
async fn correct_retires_old_creates_new_and_reverse_restores(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    writes
        .seed(fact_item(
            7,
            "Hamlet lives in the blue cage",
            ScopeRef::Global,
        ))
        .await;
    let app = router(state(pool.clone(), writes.clone()));

    // MEM-04 shape: `statement` (not `new_statement`), the key both
    // as header (authoritative) and body field, `actor: "user"`.
    let body = r#"{"scope":"global","old_id":7,"statement":"Hamlet lives in the green cage","reason":"owner moved the cage","actor":"user","idempotency_key":"correct-1"}"#;
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/correct",
            Some(body),
            "correct-1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let corrected = body_json(response).await;
    let new_id = corrected["item"]["id"].as_i64().expect("new id");
    assert_ne!(new_id, 7);
    assert_eq!(corrected["outcome"], "corrected");

    let old = writes.fact(7).await.expect("old fact still exists");
    assert!(old.tx_to.is_some(), "old belief retired, not deleted");
    assert_eq!(old.superseded_by, Some(new_id));

    let correction: (i64, String, Option<Value>, Option<Value>) = sqlx::query_as(
        "SELECT mem_id, reason, before, after FROM memory_corrections WHERE action = 'correct'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(correction.0, 7);
    assert_eq!(correction.1, "owner moved the cage");
    assert_eq!(correction.2.unwrap()["id"], 7);
    assert_eq!(correction.3.unwrap()["id"], new_id);

    // Reverse the correction: MEM-04 calls reverse on the old id.
    let reverse_body = r#"{"scope":"global","actor":"user"}"#;
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/7/reverse?scope=global",
            Some(reverse_body),
            "reverse-1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["ok"], true);

    let restored = writes.fact(7).await.expect("old fact");
    assert!(restored.tx_to.is_none(), "reverse clears tx_to");

    let actions: Vec<String> =
        sqlx::query_scalar("SELECT action FROM memory_corrections ORDER BY created_at, action")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(actions, vec!["correct".to_owned(), "reverse".to_owned()]);
}

#[sqlx::test]
async fn archive_hides_fact_and_second_archive_is_rejected(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    writes
        .seed(fact_item(9, "Deploy on Fridays", ScopeRef::Global))
        .await;
    let app = router(state(pool.clone(), writes.clone()));
    let body = r#"{"scope":"global","actor":"user"}"#;

    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/9/archive?scope=global",
            Some(body),
            "archive-1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(body_json(response).await["ok"], true);
    assert!(writes.fact(9).await.unwrap().tx_to.is_some());

    // No reason supplied by the client: the generated reason is stored.
    let reason: String =
        sqlx::query_scalar("SELECT reason FROM memory_corrections WHERE action = 'archive'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(reason, "archived by the local user");

    // Archiving an already-retired fact: 422, no new correction row.
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/9/archive?scope=global",
            Some(body),
            "archive-2",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "memory_fact_retired"
    );
    assert_eq!(count(&pool, "memory_corrections").await, 1);

    // Reverse restores it; a second reverse is rejected.
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/9/reverse?scope=global",
            Some(body),
            "reverse-9",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(writes.fact(9).await.unwrap().tx_to.is_none());

    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/9/reverse?scope=global",
            Some(body),
            "reverse-9b",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "memory_fact_not_retired"
    );
}

#[sqlx::test]
async fn sidecar_failure_is_502_with_no_local_rows(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    writes.fail.store(true, Ordering::SeqCst);
    let app = router(state(pool.clone(), writes.clone()));
    let body = r#"{"scope":"global","statement":"The ham is smoked","reason":"user told me"}"#;

    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(body),
            "key-fail",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "memory_write_failed"
    );
    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 1);
    assert_no_local_rows(&pool).await;
}

#[sqlx::test]
async fn unknown_or_archived_project_scope_is_not_writable(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    let app = router(state(pool.clone(), writes.clone()));

    // Unknown project.
    let unknown = Uuid::now_v7();
    let body =
        format!(r#"{{"scope":"project:{unknown}","statement":"A fact","reason":"because"}}"#);
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(&body),
            "key-unknown",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "scope_not_writable"
    );

    // Archived project.
    let archived = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO projects (id, name, status, archived_at) VALUES ($1, 'Old', 'archived', now())",
    )
    .bind(archived)
    .execute(&pool)
    .await
    .unwrap();
    let body =
        format!(r#"{{"scope":"project:{archived}","statement":"A fact","reason":"because"}}"#);
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(&body),
            "key-archived",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "scope_not_writable"
    );

    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 0);
    assert_eq!(count(&pool, "memory_corrections").await, 0);
}

#[sqlx::test]
async fn invalid_fields_and_missing_fact_are_rejected(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let writes = FakeWrites::new();
    let app = router(state(pool.clone(), writes.clone()));

    // Blank statement.
    let body = r#"{"scope":"global","statement":"  ","reason":"because"}"#;
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(body),
            "k1",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "validation_error"
    );

    // Reason over 500 chars.
    let long_reason = "r".repeat(501);
    let body = format!(r#"{{"scope":"global","statement":"A fact","reason":"{long_reason}"}}"#);
    let response = app
        .clone()
        .oneshot(authed(
            "POST",
            "/api/v1/memories/remember",
            Some(&body),
            "k2",
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Correct a fact that does not exist: 404 memory_not_found, and
    // the sidecar correct is never called (pre-check get_fact).
    let body = r#"{"scope":"global","old_id":404,"statement":"New belief","reason":"changed"}"#;
    let response = app
        .clone()
        .oneshot(authed("POST", "/api/v1/memories/correct", Some(body), "k3"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "memory_not_found"
    );
    assert_eq!(writes.correct_calls.load(Ordering::SeqCst), 0);

    assert_eq!(writes.remember_calls.load(Ordering::SeqCst), 0);
    assert_no_local_rows(&pool).await;
}
