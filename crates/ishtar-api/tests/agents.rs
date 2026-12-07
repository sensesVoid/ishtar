//! AGT-01 agent HTTP tests against a real Postgres (one isolated database
//! per test) with a fake model gateway and a fake `MemoryPort` skill
//! catalog (the sidecar seam). Postgres stores skill *ids* only: no skill
//! name, trigger, or body may appear in `agents`, `agent_versions`, or the
//! emitted events.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_agents::{AgentService, MemorySkillResolver};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, MemoryError, MemoryItem, MemoryPort,
    MemoryRetrievalRepository, ModelGateway, ModelSummary, PromptReceipt, ProviderSummary,
    RecallPacket, RecallRequest, ScopeRef, SkillDetail, SkillSummary,
};
use ishtar_database::{
    MIGRATOR, PgAgentRepository, PgArtifactRepository, PgMemoryRetrievalRepository,
    PgMessageRepository, PgProjectRepository, PgReadiness, PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Mutex as TokioMutex, broadcast};
use tower::ServiceExt;
use uuid::Uuid;

/// Minimal gateway stub: agents never call it in AGT-01.
struct FakeGateway {
    counter: AtomicUsize,
    sender: broadcast::Sender<GatewayEvent>,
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
    ) -> Result<PromptReceipt, GatewayError> {
        Ok(PromptReceipt {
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
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

/// Fake Mem_Gods sidecar seam: a mutable global skill catalog plus a
/// down-switch. Skill 7/3 are active, 8 is retired.
struct FakeMemory {
    catalog: TokioMutex<Vec<SkillSummary>>,
    details: HashMap<i64, SkillDetail>,
    down: AtomicBool,
}

fn summary(id: i64, name: &str, retired: bool) -> SkillSummary {
    SkillSummary {
        id,
        name: name.to_owned(),
        trigger_keys: vec![format!("{name}-trigger")],
        version: 2,
        retired,
    }
}

impl FakeMemory {
    fn new() -> Arc<Self> {
        let mut details = HashMap::new();
        details.insert(
            7,
            SkillDetail {
                id: 7,
                name: "deploy-skill".to_owned(),
                body: "SKILL-BODY-SENTINEL".to_owned(),
                pattern: Some("procedure".to_owned()),
                confidence_floor: Some(0.5),
                trigger_keys: vec!["deploy-trigger".to_owned()],
                version: 2,
                retired: false,
            },
        );
        Arc::new(Self {
            catalog: TokioMutex::new(vec![
                summary(7, "deploy-skill", false),
                summary(3, "research-skill", false),
                summary(8, "legacy-skill", true),
            ]),
            details,
            down: AtomicBool::new(false),
        })
    }

    fn set_down(&self, down: bool) {
        self.down.store(down, Ordering::SeqCst);
    }

    async fn retire(&self, id: i64) {
        let mut catalog = self.catalog.lock().await;
        for skill in catalog.iter_mut().filter(|skill| skill.id == id) {
            skill.retired = true;
        }
    }

    fn unavailable<T>() -> Result<T, MemoryError> {
        Err(MemoryError::Unavailable("sidecar down".to_owned()))
    }
}

#[async_trait::async_trait]
impl MemoryPort for FakeMemory {
    async fn recall(&self, _request: RecallRequest) -> Result<RecallPacket, MemoryError> {
        Ok(RecallPacket::default())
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
        if self.down.load(Ordering::SeqCst) {
            return Self::unavailable();
        }
        Ok(self.catalog.lock().await.clone())
    }
    async fn get_skill(&self, id: i64) -> Result<Option<SkillDetail>, MemoryError> {
        if self.down.load(Ordering::SeqCst) {
            return Self::unavailable();
        }
        Ok(self.details.get(&id).cloned())
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn state(pool: PgPool, memory: Arc<FakeMemory>) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let (sender, _) = broadcast::channel(16);
    let gateway: Arc<dyn ModelGateway> = Arc::new(FakeGateway {
        counter: AtomicUsize::new(0),
        sender,
    });
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let retrievals: Arc<dyn MemoryRetrievalRepository> =
        Arc::new(PgMemoryRetrievalRepository::new(pool.clone()));
    let memory_dyn: Arc<dyn MemoryPort> = memory;
    let resolver = Arc::new(MemorySkillResolver::new(memory_dyn.clone()));
    let agents = Arc::new(AgentService::new(
        Arc::new(PgAgentRepository::new(pool.clone(), bus.clone())),
        resolver,
    ));
    AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        gateway,
        artifacts,
        events,
        bus,
    )
    .with_memory_context(memory_dyn, retrievals)
    .with_agents(agents)
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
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

async fn send(
    app: &axum::Router,
    method: &str,
    uri: &str,
    body: Option<&str>,
) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(request(method, uri, body))
        .await
        .unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

async fn create_agent(app: &axum::Router, body: &str) -> Value {
    let (status, value) = send(app, "POST", "/api/v1/agents", Some(body)).await;
    assert_eq!(status, StatusCode::CREATED, "create body: {value}");
    value
}

fn agent_body(extra: &str) -> String {
    format!(r#"{{"name":"Researcher","instructions":"Research carefully.",{extra}}}"#)
}

#[sqlx::test]
async fn create_with_valid_skills_stores_ids_version_one_and_event(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), FakeMemory::new()));

    let created = create_agent(&app, &agent_body(r#""skill_ids":[7,3,7]"#)).await;
    assert_eq!(created["skill_ids"], json!([7, 3]), "deduped, order kept");
    assert_eq!(created["version"], 1);
    assert_eq!(created["status"], "active");
    assert_eq!(created["memory_scope"], "project");
    let id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // Version 1 snapshot stored in the same write.
    let snapshot: Value = sqlx::query_scalar(
        "SELECT snapshot FROM agent_versions WHERE agent_id = $1 AND version = 1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(snapshot["skill_ids"], json!([7, 3]));

    // agent.created emitted; payload carries ids only — never skill
    // names, triggers, or bodies.
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM events WHERE type = 'agent.created' AND aggregate_id = $1",
    )
    .bind(id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(payload["skill_ids"], json!([7, 3]));
    assert_eq!(payload["version"], 1);
    let payload_text = payload.to_string();
    for sentinel in ["deploy-skill", "deploy-trigger", "SKILL-BODY-SENTINEL"] {
        assert!(!payload_text.contains(sentinel), "event leaked {sentinel}");
    }

    // Nothing skill-shaped is cached in Postgres at all.
    let stored_ids: Vec<i64> = sqlx::query_scalar("SELECT skill_ids FROM agents WHERE id = $1")
        .bind(id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored_ids, vec![7, 3]);
    let stored_text = format!("{stored_ids:?} {snapshot}");
    for sentinel in ["deploy-skill", "deploy-trigger", "SKILL-BODY-SENTINEL"] {
        assert!(
            !stored_text.contains(sentinel),
            "postgres leaked {sentinel}"
        );
    }
}

#[sqlx::test]
async fn create_rejects_unknown_and_retired_skill_ids(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeMemory::new()));

    let (status, body) = send(
        &app,
        "POST",
        "/api/v1/agents",
        Some(&agent_body(r#""skill_ids":[7,99]"#)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_skill_refs");
    assert_eq!(body["error"]["details"]["missing"], json!([99]));
    assert_eq!(body["error"]["details"]["retired"], json!([]));

    let (status, body) = send(
        &app,
        "POST",
        "/api/v1/agents",
        Some(&agent_body(r#""skill_ids":[8]"#)),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_skill_refs");
    assert_eq!(body["error"]["details"]["missing"], json!([]));
    assert_eq!(body["error"]["details"]["retired"], json!([8]));
}

#[sqlx::test]
async fn sidecar_down_blocks_skill_refs_but_not_skill_free_writes(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let memory = FakeMemory::new();
    let app = router(state(pool.clone(), memory.clone()));
    memory.set_down(true);

    let (status, body) = send(
        &app,
        "POST",
        "/api/v1/agents",
        Some(&agent_body(r#""skill_ids":[7]"#)),
    )
    .await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body["error"]["code"], "memory_unavailable");

    let created = create_agent(&app, &agent_body(r#""skill_ids":[]"#)).await;
    assert_eq!(created["version"], 1);

    // The failed write stored nothing.
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM agents")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
}

#[sqlx::test]
async fn update_appends_full_snapshot_and_stale_update_conflicts(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), FakeMemory::new()));
    let created = create_agent(&app, &agent_body(r#""skill_ids":[7]"#)).await;
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, updated) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{id}"),
        Some(
            r#"{"expected_version":1,"name":"Senior Researcher","instructions":"Deeper research.","skill_ids":[3,7],"permissions":{"web":true}}"#,
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["version"], 2);
    assert_eq!(updated["name"], "Senior Researcher");
    assert_eq!(updated["skill_ids"], json!([3, 7]));
    assert_eq!(updated["permissions"]["web"], true);

    // Versions: v1 untouched, v2 is the full new config.
    let (_, versions) = send(&app, "GET", &format!("/api/v1/agents/{id}/versions"), None).await;
    let items = versions["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["version"], 1);
    assert_eq!(items[0]["snapshot"]["skill_ids"], json!([7]));
    assert_eq!(items[1]["version"], 2);
    assert_eq!(items[1]["snapshot"]["skill_ids"], json!([3, 7]));
    assert_eq!(items[1]["snapshot"]["name"], "Senior Researcher");
    assert_eq!(items[1]["snapshot"]["permissions"]["web"], true);

    // Missing expected_version is a 422, not a silent write.
    let (status, body) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{id}"),
        Some(r#"{"name":"NoGuard"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "validation_error");

    // Stale expected_version → 409 with current_version, no new snapshot.
    let (status, body) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{id}"),
        Some(r#"{"expected_version":1,"name":"Stale"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["details"]["current_version"], 2);

    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_versions WHERE agent_id = $1")
        .bind(id.parse::<Uuid>().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 2);

    let updated_events: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'agent.updated'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(updated_events, 1);
}

#[sqlx::test]
async fn retired_stored_skill_reads_but_blocks_resave_until_removed(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let memory = FakeMemory::new();
    let app = router(state(pool, memory.clone()));
    let created = create_agent(&app, &agent_body(r#""skill_ids":[7]"#)).await;
    let id = created["id"].as_str().unwrap().to_owned();

    // The skill retires after the agent was saved.
    memory.retire(7).await;

    // Reads still display the stored reference.
    let (status, fetched) = send(&app, "GET", &format!("/api/v1/agents/{id}"), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["skill_ids"], json!([7]));

    // Re-saving unchanged (even with a new name) is rejected.
    let (status, body) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{id}"),
        Some(r#"{"expected_version":1,"name":"Renamed","skill_ids":[7]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["error"]["code"], "invalid_skill_refs");
    assert_eq!(body["error"]["details"]["retired"], json!([7]));

    // Removing the ref unblocks the save.
    let (status, updated) = send(
        &app,
        "PUT",
        &format!("/api/v1/agents/{id}"),
        Some(r#"{"expected_version":1,"name":"Renamed","skill_ids":[]}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["skill_ids"], json!([]));
}

#[sqlx::test]
async fn create_validation_rejects_bad_fields(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeMemory::new()));

    let cases: Vec<String> = vec![
        // Blank / overlong name.
        r#"{"name":"   ","instructions":"x"}"#.to_owned(),
        format!(r#"{{"name":"{}","instructions":"x"}}"#, "n".repeat(121)),
        // Blank / overlong instructions.
        r#"{"name":"A","instructions":"   "}"#.to_owned(),
        format!(r#"{{"name":"A","instructions":"{}"}}"#, "x".repeat(20_001)),
        // Overlong description.
        format!(
            r#"{{"name":"A","instructions":"x","description":"{}"}}"#,
            "d".repeat(2_001)
        ),
        // Model pairing: provider without model id, and blank provider.
        r#"{"name":"A","instructions":"x","model_provider":"opencode"}"#.to_owned(),
        r#"{"name":"A","instructions":"x","model_provider":"  ","model_id":"small"}"#.to_owned(),
        // Unknown memory scope.
        r#"{"name":"A","instructions":"x","memory_scope":"tenant"}"#.to_owned(),
        // permissions / limits must be JSON objects.
        r#"{"name":"A","instructions":"x","permissions":[]}"#.to_owned(),
        r#"{"name":"A","instructions":"x","limits":"lots"}"#.to_owned(),
        r#"{"name":"A","instructions":"x","limits":{"max_tokens":-1}}"#.to_owned(),
        // Non-positive skill id.
        r#"{"name":"A","instructions":"x","skill_ids":[0]}"#.to_owned(),
        // >64 skill ids.
        format!(
            r#"{{"name":"A","instructions":"x","skill_ids":[{}]}}"#,
            (1..=65)
                .collect::<Vec<_>>()
                .iter()
                .map(i64::to_string)
                .collect::<Vec<_>>()
                .join(",")
        ),
    ];
    for body in cases {
        let (status, value) = send(&app, "POST", "/api/v1/agents", Some(&body)).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "body {body} -> {value}"
        );
    }

    // Missing required fields are 422s in the standard envelope.
    for body in [r#"{"instructions":"x"}"#, r#"{"name":"A"}"#] {
        let (status, value) = send(&app, "POST", "/api/v1/agents", Some(body)).await;
        assert_eq!(
            status,
            StatusCode::UNPROCESSABLE_ENTITY,
            "{body} -> {value}"
        );
        assert_eq!(value["error"]["code"], "validation_error");
    }

    // Trimming: surrounding whitespace is not stored.
    let created = create_agent(
        &app,
        r#"{"name":"  Trimmed  ","instructions":"  Do things.  ","description":"  note  "}"#,
    )
    .await;
    assert_eq!(created["name"], "Trimmed");
    assert_eq!(created["instructions"], "Do things.");
    assert_eq!(created["description"], "note");
}

#[sqlx::test]
async fn list_filters_by_status_and_pages_with_cursor(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeMemory::new()));
    let first = create_agent(
        &app,
        r#"{"name":"First","instructions":"Research carefully."}"#,
    )
    .await;
    let second = create_agent(
        &app,
        r#"{"name":"Second","instructions":"Research carefully."}"#,
    )
    .await;
    let second_id = second["id"].as_str().unwrap().to_owned();

    let (status, paused) = send(
        &app,
        "POST",
        &format!("/api/v1/agents/{second_id}/status"),
        Some(r#"{"status":"paused"}"#),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{paused}");
    assert_eq!(paused["status"], "paused");
    assert_eq!(paused["version"], 2, "status change appends a version");

    let (_, list) = send(&app, "GET", "/api/v1/agents?status=active", None).await;
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], first["id"]);

    let (_, list) = send(&app, "GET", "/api/v1/agents?status=disabled", None).await;
    assert_eq!(list["items"].as_array().unwrap().len(), 0);

    // Newest first + cursor paging at limit=1.
    let (_, page1) = send(&app, "GET", "/api/v1/agents?limit=1", None).await;
    assert_eq!(page1["items"].as_array().unwrap()[0]["id"], second["id"]);
    let cursor = page1["next_cursor"].as_str().unwrap().to_owned();
    let (_, page2) = send(
        &app,
        "GET",
        &format!("/api/v1/agents?limit=1&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(page2["items"].as_array().unwrap()[0]["id"], first["id"]);
    assert!(page2["next_cursor"].is_null());

    // Status endpoint with a stale expected_version conflicts.
    let (status, body) = send(
        &app,
        "POST",
        &format!("/api/v1/agents/{second_id}/status"),
        Some(r#"{"status":"active","expected_version":1}"#),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(body["error"]["details"]["current_version"], 2);

    // Bogus status filter is a validation error.
    let (status, _) = send(&app, "GET", "/api/v1/agents?status=bogus", None).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test]
async fn unknown_agent_is_404_everywhere(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeMemory::new()));
    let missing = Uuid::now_v7();

    for (method, uri, body) in [
        ("GET", format!("/api/v1/agents/{missing}"), None),
        (
            "PUT",
            format!("/api/v1/agents/{missing}"),
            Some(r#"{"expected_version":1,"name":"Ghost"}"#),
        ),
        (
            "POST",
            format!("/api/v1/agents/{missing}/status"),
            Some(r#"{"status":"paused"}"#),
        ),
        ("GET", format!("/api/v1/agents/{missing}/versions"), None),
    ] {
        let (status, _) = send(&app, method, &uri, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{method} {uri}");
    }
}

#[sqlx::test]
async fn agent_survives_restart_via_fresh_repository(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone(), FakeMemory::new()));
    let created = create_agent(&app, &agent_body(r#""skill_ids":[3]"#)).await;
    let id: Uuid = created["id"].as_str().unwrap().parse().unwrap();

    // A brand-new repository over the same pool (restart) reads it back.
    let repo = PgAgentRepository::new(pool, EventBus::new());
    let fetched = ishtar_core::ports::AgentRepository::get(&repo, id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.skill_ids, vec![3]);
    assert_eq!(fetched.version, 1);
}

#[sqlx::test]
async fn skills_routes_filter_retired_only_when_asked(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool, FakeMemory::new()));

    // Back-compat (MEM-03/04): the default catalog includes retired
    // skills and consumers filter.
    let (_, all) = send(&app, "GET", "/api/v1/skills", None).await;
    assert_eq!(all["items"].as_array().unwrap().len(), 3);

    let (_, active) = send(&app, "GET", "/api/v1/skills?include_retired=false", None).await;
    let ids: Vec<i64> = active["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![7, 3]);

    let (_, all) = send(&app, "GET", "/api/v1/skills?include_retired=true", None).await;
    assert_eq!(all["items"].as_array().unwrap().len(), 3);

    // Detail still comes from Mem_Gods with its body.
    let (_, detail) = send(&app, "GET", "/api/v1/skills/7", None).await;
    assert_eq!(detail["body"], "SKILL-BODY-SENTINEL");
}
