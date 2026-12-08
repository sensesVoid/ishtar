//! AGT-05 approvals API tests.
//!
//! Coverage: list/get/decision; approve_once + reject; reason;
//! safe_reason; decided_by; 404; 422; invalid_transition; expired;
//! replay no duplicate event/reply; version unaffected; token
//! scrubbing; native OpenCode reply_permission(once|reject); matching
//! request_id; duplicate; session; task status; denied reply result;
//! missing request id; MCP no reply_permission; cancelled no-op.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::routes::approvals::{
    finalize_expired_approval, recover_waiting_approvals_on_restart, sweep_expired_approvals,
};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    ApprovalDecision, ApprovalRepository, CreateGatewaySession, GatewayError, GatewayEvent,
    GatewayHealth, GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway,
    ModelSummary, NewApproval, PromptReceipt, ProviderSummary, Risk, ToolRepository,
};
use ishtar_database::{
    MIGRATOR, PgAgentRepository, PgApprovalRepository, PgApprovalTaskPort, PgArtifactRepository,
    PgExecutionRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository, PgTaskRepository, PgToolCallRepository, PgToolRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_orchestrator::TaskService;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

// ---------- fake gateway with permission-reply capture ----------

#[derive(Default)]
struct FakeGateway {
    replies: Mutex<Vec<(String, String, String)>>,
    reply_fail: Mutex<bool>,
}

#[async_trait::async_trait]
impl ModelGateway for FakeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Ok(GatewayHealth {
            version: "f".into(),
            urls: vec![],
        })
    }
    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn create_session(
        &self,
        _r: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        Ok(GatewaySession {
            id: "s".into(),
            title: None,
            model_provider: None,
            model_id: None,
            raw: json!({}),
        })
    }
    async fn archive_session(&self, _s: &str) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn prompt(
        &self,
        session_id: &str,
        _r: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        Ok(PromptReceipt {
            message_id: "m".into(),
            session_id: session_id.into(),
            raw: json!({}),
        })
    }
    async fn interrupt(&self, _s: &str) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn messages(&self, _s: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        Ok(vec![])
    }
    async fn set_instructions(
        &self,
        _s: &str,
        _e: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<GatewayEvent> {
        tokio::sync::broadcast::channel(16).0.subscribe()
    }
    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<(), GatewayError> {
        if *self.reply_fail.lock().await {
            return Err(GatewayError::Conflict("no".into()));
        }
        self.replies.lock().await.push((
            session_id.to_owned(),
            request_id.to_owned(),
            decision.to_owned(),
        ));
        Ok(())
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

struct Harness {
    state: AppState,
    pool: PgPool,
    gateway: Arc<FakeGateway>,
    approvals: PgApprovalRepository,
}

async fn harness(pool: PgPool) -> Harness {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let tasks_repo = PgTaskRepository::new(pool.clone(), bus.clone());
    let task_service = Arc::new(TaskService::new(
        tasks_repo.clone(),
        PgExecutionRepository::new(pool.clone()),
        PgToolCallRepository::new(pool.clone()),
    ));
    let approvals = PgApprovalRepository::new(pool.clone(), bus.clone());
    let gateway = Arc::new(FakeGateway::default());
    let gateway_dyn: Arc<dyn ModelGateway> = gateway.clone();
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let state = AppState::new(
        settings(),
        readiness,
        projects,
        Arc::new(PgSessionRepository::new(pool.clone(), bus.clone())),
        Arc::new(PgMessageRepository::new(pool.clone(), bus.clone())),
        gateway_dyn,
        artifacts,
        events,
        bus.clone(),
    )
    .with_tasks(task_service)
    .with_approvals(Arc::new(approvals.clone()) as Arc<dyn ApprovalRepository>);
    Harness {
        state,
        pool,
        gateway,
        approvals,
    }
}

async fn insert_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'Do.')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn insert_task(pool: &PgPool, agent_id: Uuid, status: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tasks (id, agent_id, objective, status, version) VALUES ($1,$2,'obj',$3,1)",
    )
    .bind(id)
    .bind(agent_id)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn insert_execution(pool: &PgPool, task_id: Uuid) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO executions (id, task_id, attempt, status) VALUES ($1,$2,1,'RUNNING')")
        .bind(id)
        .bind(task_id)
        .execute(pool)
        .await
        .unwrap();
    id
}

fn hash() -> String {
    "b".repeat(64)
}

async fn create_pending(h: &Harness, task_id: Uuid, agent_id: Uuid, execution_id: Uuid) -> Uuid {
    let created = h
        .approvals
        .create(NewApproval {
            task_id,
            execution_id: Some(execution_id),
            tool_call_id: None,
            agent_id,
            action: "filesystem.write".into(),
            payload_hash: hash(),
            payload: json!({"path":"a","content":"x","_execution_token":"SECRET"}),
            target: Some("a".into()),
            risk: Risk::High,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(15),
            native: false,
            mcp: true,
            channel: Some("mcp".into()),
            request_id: None,
            opencode_session_id: None,
            request_metadata: None,
        })
        .await
        .unwrap();
    created.approval.id
}

async fn create_native(
    h: &Harness,
    task_id: Uuid,
    agent_id: Uuid,
    execution_id: Uuid,
    request_id: Option<&str>,
    session: Option<&str>,
) -> Uuid {
    let created = h
        .approvals
        .create(NewApproval {
            task_id,
            execution_id: Some(execution_id),
            tool_call_id: None,
            agent_id,
            action: "filesystem.write".into(),
            payload_hash: hash(),
            payload: json!({}),
            target: None,
            risk: Risk::High,
            expires_at: chrono::Utc::now() + chrono::Duration::minutes(15),
            native: true,
            mcp: false,
            channel: Some("native_opencode".into()),
            request_id: request_id.map(str::to_owned),
            opencode_session_id: session.map(str::to_owned),
            request_metadata: None,
        })
        .await
        .unwrap();
    created.approval.id
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    if bytes.is_empty() {
        return Value::Null;
    }
    serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
}

fn req(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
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

async fn call(state: AppState, request: Request<Body>) -> (StatusCode, Value) {
    let response = router(state).oneshot(request).await.unwrap();
    let status = response.status();
    (status, body_json(response).await)
}

// ---------- API ----------

#[sqlx::test]
async fn list_get_and_pending_filter(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;

    let (status, body) = call(h.state.clone(), req("GET", "/api/v1/approvals", None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert!(
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|a| a["id"] == id.to_string())
    );
    assert!(body["next_cursor"].is_null() || body["next_cursor"].is_string());

    let (status, body) = call(
        h.state.clone(),
        req("GET", "/api/v1/approvals?status=pending", None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let items = body["items"].as_array().unwrap();
    assert!(!items.is_empty());
    assert!(items.iter().all(|a| a["status"] == "pending"));

    let (status, body) = call(
        h.state.clone(),
        req("GET", &format!("/api/v1/approvals/{id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["id"], id.to_string());
    // `_execution_token` scrubbed from payload
    let rendered = body.to_string();
    assert!(!rendered.contains("_execution_token"));
    assert!(!rendered.contains("SECRET"));

    let (status, _) = call(
        h.state.clone(),
        req("GET", "/api/v1/approvals?status=bogus", None),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test]
async fn not_found_validation_and_invalid_transition(pool: PgPool) {
    let h = harness(pool).await;
    // 404
    let id = Uuid::now_v7();
    let (status, body) = call(
        h.state.clone(),
        req("GET", &format!("/api/v1/approvals/{id}"), None),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"]["code"], "not_found");
    let (status, _) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"reject"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"reject"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // need real pending approval for 422 vs 409
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    let uri = format!("/api/v1/approvals/{id}/decision");
    // invalid id
    let (status, _) = call(
        h.state.clone(),
        req("GET", "/api/v1/approvals/not-a-uuid", None),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    // unknown decision / approve_always
    for body in [
        r#"{"decision":"approve_always"}"#,
        r#"{"decision":"yes"}"#,
        r#"{"decision":""}"#,
        r#"{"decision":"approve_once","extra":1}"#,
    ] {
        let (status, body) = call(h.state.clone(), req("POST", &uri, Some(body))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    // malformed JSON
    let (status, _) = call(h.state.clone(), req("POST", &uri, Some("{"))).await;
    assert!(status == StatusCode::UNPROCESSABLE_ENTITY || status == StatusCode::BAD_REQUEST);
    // `invalid_transition` shape check on native missing request id
    let native_task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let native_execution_id = insert_execution(&h.pool, native_task_id).await;
    let native_id = create_native(
        &h,
        native_task_id,
        agent_id,
        native_execution_id,
        None,
        Some("ses"),
    )
    .await;
    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{native_id}/decision"),
            Some(r#"{"decision":"approve_once"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "invalid_transition");
}

#[sqlx::test]
async fn approve_once_and_reject_with_reason_decided_by_and_task_status(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    let uri = format!("/api/v1/approvals/{id}/decision");

    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &uri,
            Some(r#"{"decision":"approve_once","reason":"looks good"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "approved");
    assert_eq!(body["decision"], serde_json::Value::Null); // not on record
    assert_eq!(body["decided_by"], "user"); // local user; never model-controlled
    assert_eq!(body["reason"], "looks good");
    assert!(body["decided_at"].is_string());
    // `version` unaffected on approval record
    assert!(body.get("version").is_none() || body["version"].is_null());

    let task_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id=$1")
        .bind(task_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(task_status, "RUNNING");

    // event + audit
    let events = sqlx::query_as::<_, (String, Value)>(
        "SELECT type,payload FROM events WHERE aggregate_id=$1 ORDER BY seq",
    )
    .bind(id)
    .fetch_all(&h.pool)
    .await
    .unwrap();
    let event = events
        .iter()
        .find(|(t, _)| t == "approval.decided")
        .unwrap();
    assert_eq!(event.1["decision"], "approve_once");
    assert_eq!(event.1["reason"], "looks good");
    assert_eq!(event.1["decided_by"], "user");
    assert_eq!(event.1["task_id"], task_id.to_string());
    assert_eq!(event.1["execution_id"], execution_id.to_string());
    assert_eq!(event.1["tool_key"], "filesystem.write");
    assert_eq!(event.1["payload_hash"], hash());
    let audit_count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE target_type='approval' AND target_id=$1 AND action='approved'").bind(id.to_string()).fetch_one(&h.pool).await.unwrap();
    assert_eq!(audit_count, 1);
}

#[sqlx::test]
async fn replay_returns_current_no_duplicate_event_or_side_effect(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    let uri = format!("/api/v1/approvals/{id}/decision");

    let (status, _) = call(
        h.state.clone(),
        req("POST", &uri, Some(r#"{"decision":"approve_once"}"#)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &uri,
            Some(r#"{"decision":"approve_once","reason":"x"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "approved");
    let (status, body2) = call(
        h.state.clone(),
        req("POST", &uri, Some(r#"{"decision":"reject"}"#)),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body2["status"], "approved"); // can't flip
    let _ = body;

    let decided_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_id=$1 AND type='approval.decided'",
    )
    .bind(id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(decided_count, 1);
    let audit_count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE target_type='approval' AND target_id=$1 AND action IN ('approved','rejected')").bind(id.to_string()).fetch_one(&h.pool).await.unwrap();
    assert_eq!(audit_count, 1);
}

#[sqlx::test]
async fn reject_returns_approval_record_and_does_not_fail_task(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"reject","reason":"no"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "rejected");
    assert_eq!(body["reason"], "no");
    let task_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id=$1")
        .bind(task_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(task_status, "RUNNING"); // agent can continue; not FAILED
    let audit_count: i64 = sqlx::query_scalar("SELECT count(*) FROM audit_logs WHERE target_type='approval' AND target_id=$1 AND action='rejected'").bind(id.to_string()).fetch_one(&h.pool).await.unwrap();
    assert_eq!(audit_count, 1);
}

#[sqlx::test]
async fn expired_pending_marks_expired_and_approved_but_unexecuted_expired(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    sqlx::query("UPDATE approvals SET expires_at = now() - interval '1 second' WHERE id=$1")
        .bind(id)
        .execute(&h.pool)
        .await
        .unwrap();
    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"approve_once"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["status"], "expired");
    let task_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id=$1")
        .bind(task_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(task_status, "RUNNING");
    let expired_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_id=$1 AND type='approval.expired'",
    )
    .bind(id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(expired_count, 1);
    // replay no duplicate
    let _ = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"approve_once"}"#),
        ),
    )
    .await;
    let expired_count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_id=$1 AND type='approval.expired'",
    )
    .bind(id)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(expired_count, 1);
}

#[sqlx::test]
async fn cancelled_task_noop_no_invalid_transition(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "CANCELLED").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"approve_once"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}"); // approval itself decided; task no-op
    let task_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id=$1")
        .bind(task_id)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(task_status, "CANCELLED");
}

// ---------- native OpenCode ----------

#[sqlx::test]
async fn native_approve_once_calls_reply_permission_once(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_native(
        &h,
        task_id,
        agent_id,
        execution_id,
        Some("per_1"),
        Some("ses_1"),
    )
    .await;
    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"approve_once"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let replies = h.gateway.replies.lock().await;
    assert_eq!(
        replies.as_slice(),
        &[("ses_1".to_owned(), "per_1".to_owned(), "once".to_owned())]
    );
}

#[sqlx::test]
async fn native_reject_calls_reply_permission_reject(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_native(
        &h,
        task_id,
        agent_id,
        execution_id,
        Some("per_2"),
        Some("ses_2"),
    )
    .await;
    let (status, _) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"reject","reason":"no"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let replies = h.gateway.replies.lock().await;
    assert_eq!(
        replies.as_slice(),
        &[("ses_2".to_owned(), "per_2".to_owned(), "reject".to_owned())]
    );
}

#[sqlx::test]
async fn native_replay_does_not_call_reply_again(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_native(
        &h,
        task_id,
        agent_id,
        execution_id,
        Some("per_1"),
        Some("ses"),
    )
    .await;
    let uri = format!("/api/v1/approvals/{id}/decision");
    let _ = call(
        h.state.clone(),
        req("POST", &uri, Some(r#"{"decision":"approve_once"}"#)),
    )
    .await;
    let _ = call(
        h.state.clone(),
        req("POST", &uri, Some(r#"{"decision":"approve_once"}"#)),
    )
    .await;
    let _ = call(
        h.state.clone(),
        req("POST", &uri, Some(r#"{"decision":"reject"}"#)),
    )
    .await;
    assert_eq!(h.gateway.replies.lock().await.len(), 1);
}

#[sqlx::test]
async fn native_missing_request_id_or_session_invalid_transition(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    for (request_id, session) in [
        (None, Some("ses")),
        (Some("per"), None),
        (None, None),
        (Some(""), Some("ses")),
    ] {
        let id = create_native(&h, task_id, agent_id, execution_id, request_id, session).await;
        let (status, body) = call(
            h.state.clone(),
            req(
                "POST",
                &format!("/api/v1/approvals/{id}/decision"),
                Some(r#"{"decision":"approve_once"}"#),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert_eq!(body["error"]["code"], "invalid_transition");
        assert!(h.gateway.replies.lock().await.is_empty());
    }
}

#[sqlx::test]
async fn native_denied_reply_result_returned(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_native(
        &h,
        task_id,
        agent_id,
        execution_id,
        Some("per_1"),
        Some("ses"),
    )
    .await;
    *h.gateway.reply_fail.lock().await = true;
    let (status, body) = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"approve_once"}"#),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "invalid_transition");
    assert!(h.gateway.replies.lock().await.is_empty());
}

#[sqlx::test]
async fn mcp_created_approvals_do_not_call_reply_permission(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    let _ = call(
        h.state.clone(),
        req(
            "POST",
            &format!("/api/v1/approvals/{id}/decision"),
            Some(r#"{"decision":"approve_once"}"#),
        ),
    )
    .await;
    assert!(h.gateway.replies.lock().await.is_empty());
}

// ---------- native sink ----------

#[sqlx::test]
async fn native_sink_creates_exact_payload_approval_and_dedupes(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "RUNNING").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let sink = ishtar_orchestrator::PgApprovalSink::new(h.approvals.clone());
    use ishtar_orchestrator::runner::{ApprovalRequestRecord, ApprovalRequestSink};

    let args = json!({"path": "a", "content": "x", "_execution_token": "SECRET", "nested": {"_execution_token": "S"}});
    let request = ApprovalRequestRecord {
        request_id: Some("per_1".into()),
        action: Some("filesystem.write".into()),
        tool_key: Some("filesystem.write".into()),
        target: Some("a".into()),
        args: args.clone(),
        payload: args.clone(),
        opencode_session_id: "ses".into(),
        execution_id,
        task_id,
        agent_id,
        opencode_call_id: None,
        native: true,
        mcp: false,
        channel: Some("native_opencode".into()),
    };
    let id1 = sink.permission_asked(request.clone()).await.unwrap();
    let id2 = sink.permission_asked(request.clone()).await.unwrap(); // duplicate forwarded
    assert_eq!(id1, id2);
    let approval = h.approvals.get(id1).await.unwrap().unwrap();
    assert!(approval.native && !approval.mcp);
    assert_eq!(approval.request_id.as_deref(), Some("per_1"));
    assert_eq!(approval.opencode_session_id.as_deref(), Some("ses"));
    assert_eq!(approval.channel.as_deref(), Some("native_opencode"));
    assert_eq!(approval.action, "filesystem.write");
    assert_eq!(approval.target.as_deref(), Some("a"));
    // `_execution_token` scrubbed; nothing else invented
    let rendered = serde_json::to_string(&approval).unwrap();
    assert!(!rendered.contains("_execution_token"));
    assert!(!rendered.contains("SECRET"));
    // `payload_hash` canonical over extracted args + target
    let scrubbed = ishtar_core::permission::scrub_execution_token(&args);
    let expected = ishtar_core::permission::payload_hash(
        agent_id,
        task_id,
        "filesystem.write",
        &scrubbed,
        Some("a"),
    );
    assert_eq!(approval.payload_hash, expected);
    // `approval.requested` emitted once
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_id=$1 AND type='approval.requested'",
    )
    .bind(id1)
    .fetch_one(&h.pool)
    .await
    .unwrap();
    assert_eq!(count, 1);
    let payload = sqlx::query_as::<_, (Value,)>(
        "SELECT payload FROM events WHERE aggregate_id=$1 AND type='approval.requested'",
    )
    .bind(id1)
    .fetch_one(&h.pool)
    .await
    .unwrap()
    .0;
    assert_eq!(payload["request_id"], "per_1");
    assert_eq!(payload["target"], "a");
}

#[sqlx::test]
async fn runner_extracts_nested_request_id_and_scrubs_token(pool: PgPool) {
    let _ = harness(pool).await; // migration
    use ishtar_orchestrator::events::{
        permission_args, permission_opencode_session_id, permission_request_id,
    };
    let event = json!({
        "payload": {"requestID": "per_nested", "sessionID": "ses", "input": {"_execution_token": "x", "path": "a"}}
    });
    assert_eq!(permission_request_id(&event).as_deref(), Some("per_nested"));
    assert_eq!(
        permission_opencode_session_id(&event).as_deref(),
        Some("ses")
    );
    let args = permission_args(&event);
    assert_eq!(args, json!({"path": "a"}));
    let rendered = args.to_string();
    assert!(!rendered.contains("_execution_token"));
}

// ---------- expired finalization (AGT-05 re-inspection defect 2) ----------
//
// `repo.get` / `repo.list` / `repo.decide` can expire a pending
// approval *before* the periodic sweeper runs. The sweeper must
// still finalize exactly once: one `approval.expired`, one
// `expired` audit, one native `reject` (native && !mcp only), task
// `WAITING_APPROVAL → RUNNING`, MCP `Expired` wake; replays and
// concurrent sweepers must not duplicate any side effect.

async fn expire_now(pool: &PgPool, approval_id: Uuid) {
    sqlx::query("UPDATE approvals SET expires_at = now() - interval '1 second' WHERE id = $1")
        .bind(approval_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn task_status_of(pool: &PgPool, task_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn expired_event_count(pool: &PgPool, approval_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_id = $1 AND type = 'approval.expired'",
    )
    .bind(approval_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn expired_audit_count(pool: &PgPool, approval_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM audit_logs WHERE target_type = 'approval' AND target_id = $1 AND action = 'expired'",
    )
    .bind(approval_id.to_string())
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn native_expired_via_get_finalized_once_by_sweep(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_native(
        &h,
        task_id,
        agent_id,
        execution_id,
        Some("per_get"),
        Some("ses_get"),
    )
    .await;
    expire_now(&h.pool, id).await;

    // Preemption: `repo.get` expires first; `expire_due` then
    // no longer returns the id.
    let fetched = h.approvals.get(id).await.unwrap().unwrap();
    assert_eq!(fetched.status.as_str(), "expired");
    assert_eq!(expired_event_count(&h.pool, id).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id).await, 1);
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(task_status_of(&h.pool, task_id).await, "WAITING_APPROVAL");
    let due = h.approvals.expire_due(10).await.unwrap();
    assert!(due.iter().all(|a| a.id != id), "preempted: {due:?}");

    // Sweeper/finalization equivalent must still finalize once.
    let claimed = sweep_expired_approvals(&h.state, 50).await;
    assert!(claimed >= 1, "sweep should finalize the preempted expiry");
    assert_eq!(
        h.gateway.replies.lock().await.as_slice(),
        &[(
            "ses_get".to_owned(),
            "per_get".to_owned(),
            "reject".to_owned()
        )]
    );
    assert_eq!(task_status_of(&h.pool, task_id).await, "RUNNING");
    assert_eq!(expired_event_count(&h.pool, id).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id).await, 1);

    // Replay: sweep + direct finalize are no-ops.
    assert_eq!(sweep_expired_approvals(&h.state, 50).await, 0);
    assert!(!finalize_expired_approval(&h.state, &fetched).await);
    assert_eq!(h.gateway.replies.lock().await.len(), 1);
    assert_eq!(expired_event_count(&h.pool, id).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id).await, 1);
    assert_eq!(task_status_of(&h.pool, task_id).await, "RUNNING");
}

#[sqlx::test]
async fn native_expired_via_decide_and_concurrent_sweeps_once(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;

    // Preemption via `repo.decide` on an expired pending.
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_native(
        &h,
        task_id,
        agent_id,
        execution_id,
        Some("per_decide"),
        Some("ses_decide"),
    )
    .await;
    expire_now(&h.pool, id).await;
    let outcome = h
        .approvals
        .decide(id, ApprovalDecision::ApproveOnce, None, "user".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(outcome.approval.status.as_str(), "expired");
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(task_status_of(&h.pool, task_id).await, "WAITING_APPROVAL");

    // Two concurrent sweepers: exactly one claim/native reject.
    let (a, b) = tokio::join!(
        sweep_expired_approvals(&h.state, 50),
        sweep_expired_approvals(&h.state, 50)
    );
    assert_eq!(a + b, 1, "exactly one sweeper finalizes: {a} + {b}");
    assert_eq!(h.gateway.replies.lock().await.len(), 1);
    assert_eq!(expired_event_count(&h.pool, id).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id).await, 1);
    assert_eq!(task_status_of(&h.pool, task_id).await, "RUNNING");

    // Concurrent `get` + `expire_due` on a second native expiry.
    let task2 = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec2 = insert_execution(&h.pool, task2).await;
    let id2 = create_native(
        &h,
        task2,
        agent_id,
        exec2,
        Some("per_race"),
        Some("ses_race"),
    )
    .await;
    expire_now(&h.pool, id2).await;
    let (got, dues) = tokio::join!(h.approvals.get(id2), h.approvals.expire_due(10));
    let got = got.unwrap().unwrap();
    assert_eq!(got.status.as_str(), "expired");
    let _ = dues.unwrap();
    let claimed = sweep_expired_approvals(&h.state, 50).await;
    assert_eq!(claimed, 1);
    // one reject per approval (per_decide + per_race), never two for one id
    let replies = h.gateway.replies.lock().await;
    assert_eq!(replies.len(), 2, "{replies:?}");
    assert!(replies.iter().any(|r| r.1 == "per_race" && r.2 == "reject"));
    drop(replies);
    assert_eq!(expired_event_count(&h.pool, id2).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id2).await, 1);
    assert_eq!(task_status_of(&h.pool, task2).await, "RUNNING");
    assert_eq!(sweep_expired_approvals(&h.state, 50).await, 0);
    assert_eq!(h.gateway.replies.lock().await.len(), 2);
}

#[sqlx::test]
async fn expired_finalization_gates_and_cancelled_not_expired(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;

    // MCP approval expired via get: no native reply, task resumes.
    let task_mcp = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_mcp = insert_execution(&h.pool, task_mcp).await;
    let mcp_id = create_pending(&h, task_mcp, agent_id, exec_mcp).await;
    expire_now(&h.pool, mcp_id).await;
    let fetched = h.approvals.get(mcp_id).await.unwrap().unwrap();
    assert_eq!(fetched.status.as_str(), "expired");
    assert!(finalize_expired_approval(&h.state, &fetched).await);
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(task_status_of(&h.pool, task_mcp).await, "RUNNING");
    assert!(!finalize_expired_approval(&h.state, &fetched).await);

    // Native missing request_id: no panic, no fake reply, still resumes.
    let task_nr = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_nr = insert_execution(&h.pool, task_nr).await;
    let nr_id = create_native(&h, task_nr, agent_id, exec_nr, None, Some("ses_nr")).await;
    expire_now(&h.pool, nr_id).await;
    let fetched = h.approvals.get(nr_id).await.unwrap().unwrap();
    assert!(finalize_expired_approval(&h.state, &fetched).await);
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(task_status_of(&h.pool, task_nr).await, "RUNNING");

    // Native missing session: same.
    let task_ns = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_ns = insert_execution(&h.pool, task_ns).await;
    let ns_id = create_native(&h, task_ns, agent_id, exec_ns, Some("per_ns"), None).await;
    expire_now(&h.pool, ns_id).await;
    let fetched = h.approvals.get(ns_id).await.unwrap().unwrap();
    assert!(finalize_expired_approval(&h.state, &fetched).await);
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(task_status_of(&h.pool, task_ns).await, "RUNNING");

    // Cancelled (rejected/cancelled) is never finalized as expired.
    let task_cx = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_cx = insert_execution(&h.pool, task_cx).await;
    let cx_id = create_native(
        &h,
        task_cx,
        agent_id,
        exec_cx,
        Some("per_cx"),
        Some("ses_cx"),
    )
    .await;
    let cancelled = h
        .approvals
        .cancel(cx_id, Some("cancelled".to_owned()))
        .await
        .unwrap()
        .unwrap();
    assert!(cancelled.changed);
    assert_eq!(cancelled.approval.status.as_str(), "rejected");
    assert!(!finalize_expired_approval(&h.state, &cancelled.approval).await);
    assert_eq!(sweep_expired_approvals(&h.state, 50).await, 0);
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(expired_event_count(&h.pool, cx_id).await, 0);
    assert_eq!(expired_audit_count(&h.pool, cx_id).await, 0);
    let stored = h.approvals.get(cx_id).await.unwrap().unwrap();
    assert_eq!(stored.status.as_str(), "rejected");
    assert_eq!(stored.reason.as_deref(), Some("cancelled"));
}

#[sqlx::test]
async fn mcp_waiter_wakes_expired_after_get_preemption(pool: PgPool) {
    let h = harness(pool.clone()).await;
    let agent_id = insert_agent(&pool).await;
    let task_id = insert_task(&pool, agent_id, "RUNNING").await;
    let execution_id = insert_execution(&pool, task_id).await;

    // Seed enabled `filesystem.write` assignment for the MCP gate.
    let tool_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tools (id, key, name, description, input_schema, output_schema, risk, handler, timeout_ms, enabled) \
         VALUES ($1, 'filesystem.write', 'Write', 'Write', '{}'::jsonb, '{}'::jsonb, 'high', 'filesystem.write', 30000, true)",
    )
    .bind(tool_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query("INSERT INTO agent_tools (agent_id, tool_id, config, enabled) VALUES ($1, $2, '{}'::jsonb, true)")
        .bind(agent_id)
        .bind(tool_id)
        .execute(&pool)
        .await
        .unwrap();

    let bus2 = EventBus::new();
    let registry = Arc::new(
        ishtar_tools::build_registry(ishtar_tools::ToolDeps::unavailable(
            std::path::PathBuf::from("ishtar-agt05-test-data"),
        ))
        .unwrap(),
    );
    let signer = ishtar_mcp::TokenSigner::new(b"agt05-test-key");
    let gateway = Arc::new(
        ishtar_mcp::McpToolGateway::new(
            registry,
            Arc::new(PgToolRepository::new(pool.clone())) as Arc<dyn ToolRepository>,
            signer.clone(),
        )
        .with_agents(Arc::new(PgAgentRepository::new(pool.clone(), bus2.clone())))
        .with_approvals(
            Arc::new(PgApprovalRepository::new(pool.clone(), bus2.clone()))
                as Arc<dyn ApprovalRepository>,
            Arc::new(PgApprovalTaskPort::new(
                pool.clone(),
                PgTaskRepository::new(pool.clone(), bus2.clone()),
            )),
        ),
    );
    let state = h.state.clone().with_mcp_gateway(gateway.clone());

    let project_id = Uuid::now_v7();
    let token = signer.sign_for(
        execution_id,
        task_id,
        agent_id,
        Some(project_id),
        chrono::Utc::now().timestamp(),
        900,
    );
    let mcp = gateway.clone();
    let handle = tokio::spawn(async move {
        mcp.call_tool(
            "filesystem.write",
            json!({"_execution_token": token, "path": "a.txt", "content": "x"}),
        )
        .await
    });

    // Wait for the MCP-created pending approval.
    let mut approval_id = None;
    for _ in 0..200 {
        let found: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE task_id = $1 AND status = 'pending' ORDER BY requested_at DESC LIMIT 1",
        )
        .bind(task_id)
        .fetch_optional(&pool)
        .await
        .unwrap();
        if found.is_some() {
            approval_id = found;
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let approval_id = approval_id.expect("MCP pending approval created");
    // MCP moved the task RUNNING -> WAITING_APPROVAL (transition
    // lands just after the pending row becomes visible; poll).
    for _ in 0..200 {
        if task_status_of(&pool, task_id).await == "WAITING_APPROVAL" {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(task_status_of(&pool, task_id).await, "WAITING_APPROVAL");

    expire_now(&pool, approval_id).await;
    // Preemption via repo.get (same Pg repo family, shared pool).
    let fetched = h.approvals.get(approval_id).await.unwrap().unwrap();
    assert_eq!(fetched.status.as_str(), "expired");
    assert_eq!(expired_event_count(&pool, approval_id).await, 1);

    // Sweeper/finalization: claims once, resumes task, wakes waiter.
    let claimed = sweep_expired_approvals(&state, 50).await;
    assert!(claimed >= 1, "sweep finalizes preempted expiry");

    let result = tokio::time::timeout(std::time::Duration::from_secs(5), handle)
        .await
        .expect("MCP waiter must not hang")
        .unwrap();
    let error = result.unwrap_err();
    assert_eq!(error.code, "approval_expired");
    assert_eq!(task_status_of(&pool, task_id).await, "RUNNING");
    assert_eq!(expired_event_count(&pool, approval_id).await, 1);
    assert_eq!(expired_audit_count(&pool, approval_id).await, 1);
    // MCP approval: native gate blocks any reply_permission.
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(sweep_expired_approvals(&state, 50).await, 0);
    assert_eq!(expired_event_count(&pool, approval_id).await, 1);
}

// ---------- restart recovery (F1) ----------

async fn task_failed_event_count(pool: &PgPool, task_id: Uuid) -> i64 {
    sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 AND type = 'task.failed'",
    )
    .bind(task_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

async fn task_row(pool: &PgPool, task_id: Uuid) -> (String, Value, bool) {
    sqlx::query_as("SELECT status, error, ended_at IS NOT NULL FROM tasks WHERE id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn execution_status(pool: &PgPool, execution_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM executions WHERE id = $1")
        .bind(execution_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

#[sqlx::test]
async fn restart_recovery_expires_mcp_pending_and_fails_waiting_task(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;
    let task_id = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let execution_id = insert_execution(&h.pool, task_id).await;
    let id = create_pending(&h, task_id, agent_id, execution_id).await;
    assert_eq!(task_status_of(&h.pool, task_id).await, "WAITING_APPROVAL");

    // Simulate API restart recovery: the MCP waiter died with the old
    // process, so the pending approval must expire and the task fail
    // cleanly (retryable) instead of staying decidable/listening.
    assert_eq!(recover_waiting_approvals_on_restart(&h.state, 50).await, 1);

    let approval = h.approvals.get(id).await.unwrap().unwrap();
    assert_eq!(approval.status.as_str(), "expired");
    assert_eq!(expired_event_count(&h.pool, id).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id).await, 1);

    let (status, error, ended) = task_row(&h.pool, task_id).await;
    assert_eq!(status, "FAILED");
    assert_eq!(error["code"], "approval_expired");
    assert!(ended, "ended_at set");
    assert_eq!(task_failed_event_count(&h.pool, task_id).await, 1);
    assert_eq!(execution_status(&h.pool, execution_id).await, "FAILED");
    assert!(h.gateway.replies.lock().await.is_empty());

    // Decisions after recovery are replay-safe: current (expired)
    // status, no execution, no reply_permission, task untouched.
    for decision in ["approve_once", "reject"] {
        let (status, body) = call(
            h.state.clone(),
            req(
                "POST",
                &format!("/api/v1/approvals/{id}/decision"),
                Some(&format!(r#"{{"decision":"{decision}"}}"#)),
            ),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "expired");
    }
    assert!(h.gateway.replies.lock().await.is_empty());
    assert_eq!(task_row(&h.pool, task_id).await.0, "FAILED");
    assert_eq!(task_failed_event_count(&h.pool, task_id).await, 1);

    // Retry from FAILED works.
    let retried = h.state.tasks().unwrap().retry(task_id, None).await.unwrap();
    assert_eq!(retried.status.as_str(), "READY");

    // Replay of recovery is a no-op: no duplicate events.
    assert_eq!(recover_waiting_approvals_on_restart(&h.state, 50).await, 0);
    assert_eq!(expired_event_count(&h.pool, id).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id).await, 1);
    assert_eq!(task_failed_event_count(&h.pool, task_id).await, 1);
}

#[sqlx::test]
async fn restart_recovery_concurrent_native_orphans_and_unaffected(pool: PgPool) {
    let h = harness(pool).await;
    let agent_id = insert_agent(&h.pool).await;

    // Concurrent duplicate recovery: exactly one winner per task.
    let task_c = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_c = insert_execution(&h.pool, task_c).await;
    let id_c = create_pending(&h, task_c, agent_id, exec_c).await;
    let (a, b) = tokio::join!(
        recover_waiting_approvals_on_restart(&h.state, 50),
        recover_waiting_approvals_on_restart(&h.state, 50),
    );
    assert_eq!(a + b, 1, "exactly one recovery fails the task: {a} + {b}");
    assert_eq!(expired_event_count(&h.pool, id_c).await, 1);
    assert_eq!(task_failed_event_count(&h.pool, task_c).await, 1);
    assert_eq!(task_row(&h.pool, task_c).await.0, "FAILED");

    // Native pending: expired + failed, but NEVER reply_permission on
    // the dead waiter.
    let task_n = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_n = insert_execution(&h.pool, task_n).await;
    let id_n = create_native(
        &h,
        task_n,
        agent_id,
        exec_n,
        Some("per_restart"),
        Some("ses_restart"),
    )
    .await;
    assert_eq!(recover_waiting_approvals_on_restart(&h.state, 50).await, 1);
    assert_eq!(
        h.approvals
            .get(id_n)
            .await
            .unwrap()
            .unwrap()
            .status
            .as_str(),
        "expired"
    );
    assert_eq!(task_row(&h.pool, task_n).await.0, "FAILED");
    assert_eq!(
        task_row(&h.pool, task_n).await.1["code"],
        "approval_expired"
    );
    assert!(
        h.gateway.replies.lock().await.is_empty(),
        "no dead-waiter reply"
    );

    // Approved-but-unexecuted orphan: approval stays approved (never
    // re-executed/replied), task still fails cleanly for retry.
    let task_o = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_o = insert_execution(&h.pool, task_o).await;
    let id_o = create_native(
        &h,
        task_o,
        agent_id,
        exec_o,
        Some("per_orphan"),
        Some("ses_orphan"),
    )
    .await;
    let decided = h
        .approvals
        .decide(id_o, ApprovalDecision::ApproveOnce, None, "user".to_owned())
        .await
        .unwrap()
        .unwrap();
    assert!(decided.changed);
    assert_eq!(task_status_of(&h.pool, task_o).await, "WAITING_APPROVAL");
    assert_eq!(recover_waiting_approvals_on_restart(&h.state, 50).await, 1);
    assert_eq!(
        h.approvals
            .get(id_o)
            .await
            .unwrap()
            .unwrap()
            .status
            .as_str(),
        "approved"
    );
    assert_eq!(task_row(&h.pool, task_o).await.0, "FAILED");
    assert!(h.gateway.replies.lock().await.is_empty());

    // Already-expired orphan (expired pre-restart, never finalized):
    // no second approval.expired, task fails.
    let task_e = insert_task(&h.pool, agent_id, "WAITING_APPROVAL").await;
    let exec_e = insert_execution(&h.pool, task_e).await;
    let id_e = create_pending(&h, task_e, agent_id, exec_e).await;
    expire_now(&h.pool, id_e).await;
    let fetched = h.approvals.get(id_e).await.unwrap().unwrap();
    assert_eq!(fetched.status.as_str(), "expired");
    assert_eq!(expired_event_count(&h.pool, id_e).await, 1);
    assert_eq!(recover_waiting_approvals_on_restart(&h.state, 50).await, 1);
    assert_eq!(expired_event_count(&h.pool, id_e).await, 1);
    assert_eq!(expired_audit_count(&h.pool, id_e).await, 1);
    assert_eq!(task_row(&h.pool, task_e).await.0, "FAILED");

    // Unaffected: non-WAITING tasks and their pending approvals.
    let task_x = insert_task(&h.pool, agent_id, "CANCELLED").await;
    let exec_x = insert_execution(&h.pool, task_x).await;
    let id_x = create_pending(&h, task_x, agent_id, exec_x).await;
    let task_r = insert_task(&h.pool, agent_id, "RUNNING").await;
    let exec_r = insert_execution(&h.pool, task_r).await;
    let id_r = create_pending(&h, task_r, agent_id, exec_r).await;
    let task_done = insert_task(&h.pool, agent_id, "COMPLETED").await;
    let exec_done = insert_execution(&h.pool, task_done).await;
    let id_done = create_pending(&h, task_done, agent_id, exec_done).await;

    assert_eq!(recover_waiting_approvals_on_restart(&h.state, 50).await, 0);
    for (task, approval, want_task) in [
        (task_x, id_x, "CANCELLED"),
        (task_r, id_r, "RUNNING"),
        (task_done, id_done, "COMPLETED"),
    ] {
        assert_eq!(task_status_of(&h.pool, task).await, want_task);
        let raw: String = sqlx::query_scalar("SELECT status FROM approvals WHERE id = $1")
            .bind(approval)
            .fetch_one(&h.pool)
            .await
            .unwrap();
        assert_eq!(raw, "pending", "non-WAITING approval untouched");
    }

    // Claim-gated: recovery claimed the expiries, so the periodic
    // sweep afterwards finalizes nothing and still never replies.
    assert_eq!(sweep_expired_approvals(&h.state, 50).await, 0);
    assert!(h.gateway.replies.lock().await.is_empty());
}
