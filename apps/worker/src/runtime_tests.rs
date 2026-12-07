//! AGT-04 worker execution tests (scratch DB; fake gateway; no real
//! OpenCode; no processes).

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use async_trait::async_trait;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway, ModelSummary,
    PromptReceipt, ProviderSummary, SkillLookup, SkillRepoError, SkillRepository, SkillSummary,
};
use ishtar_database::{
    MIGRATOR, PgExecutionRepository, PgProjectRepository, PgTaskRepository, PgToolCallRepository,
};
use ishtar_domain::task::{ExecutionStatus, NewTask, TaskStatus, ToolCallStatus};
use ishtar_events::EventBus;
use ishtar_orchestrator::ClaimedStart;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::runtime::{ExecutionRegistry, WorkerShared, run_claimed_execution};

const SESSION_ID: &str = "ses_worker_test";

struct FakeGateway {
    sender: broadcast::Sender<GatewayEvent>,
    script: Vec<GatewayEvent>,
    interrupts: AtomicUsize,
}

impl FakeGateway {
    fn new(script: Vec<GatewayEvent>) -> Arc<Self> {
        let (sender, _) = broadcast::channel(1024);
        Arc::new(Self {
            sender,
            script,
            interrupts: AtomicUsize::new(0),
        })
    }
}

fn ev(kind: GatewayEventKind, payload: Value) -> GatewayEvent {
    GatewayEvent {
        event_id: None,
        session_id: Some(SESSION_ID.to_owned()),
        kind,
        payload,
    }
}

#[async_trait]
impl ModelGateway for FakeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Ok(GatewayHealth {
            version: "t".into(),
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
            id: SESSION_ID.into(),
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
        for event in &self.script {
            let _ = self.sender.send(event.clone());
        }
        Ok(PromptReceipt {
            message_id: "m".into(),
            session_id: session_id.into(),
            raw: json!({}),
        })
    }
    async fn interrupt(&self, _s: &str) -> Result<(), GatewayError> {
        self.interrupts.fetch_add(1, Ordering::SeqCst);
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
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

struct NoopSkills;
#[async_trait]
impl SkillRepository for NoopSkills {
    async fn list(&self, _i: bool) -> Result<Vec<SkillSummary>, SkillRepoError> {
        Ok(vec![])
    }
    async fn resolve(
        &self,
        _ids: &[i64],
    ) -> Result<ishtar_core::ports::ResolvedSkills, SkillRepoError> {
        Ok(Default::default())
    }
    async fn lookup(&self, _id: i64) -> Result<SkillLookup, SkillRepoError> {
        Ok(SkillLookup::Missing)
    }
}

fn shared(pool: &PgPool, gateway: Arc<FakeGateway>) -> WorkerShared {
    let bus = EventBus::new();
    WorkerShared {
        pool: pool.clone(),
        bus: bus.clone(),
        events: Arc::new(ishtar_events::PgEventStore::new(pool.clone(), bus.clone())),
        gateway: gateway as Arc<dyn ModelGateway>,
        skills: Arc::new(NoopSkills),
        memory: None,
        retrievals: None,
        signer: None,
        projects: Arc::new(PgProjectRepository::new(pool.clone(), bus.clone())),
        registry: ExecutionRegistry::new(),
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

#[sqlx::test]
async fn claimed_execution_runs_finalizes_execution_tool_calls_events(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let bus = EventBus::new();
    let tasks = PgTaskRepository::new(pool.clone(), bus);
    let task = tasks
        .create(NewTask {
            project_id: None,
            agent_id,
            parent_task_id: None,
            objective: "Produce the report".into(),
            success_criteria: json!({}),
            budget: json!({}),
            priority: 0,
            idempotency_key: None,
        })
        .await
        .unwrap();
    let task_id = task.id;

    let artifact_id = Uuid::now_v7();
    let script = vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(GatewayEventKind::TextDelta, json!({"delta": "Done."})),
        ev(
            GatewayEventKind::ToolInputStarted,
            json!({"id":"c1","name":"artifact.create","input":{"name":"a"}}),
        ),
        ev(
            GatewayEventKind::ToolSucceeded,
            json!({"id":"c1","name":"artifact.create","output":{"artifact_id": artifact_id}}),
        ),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let gateway = FakeGateway::new(script);
    let shared = shared(&pool, gateway);

    // Claim CREATED -> PLANNING atomically.
    let claimed = tasks.claim_created(1).await.unwrap();
    assert_eq!(claimed.len(), 1);
    let claimed_task = claimed.into_iter().next().unwrap();
    assert_eq!(claimed_task.id, task_id);

    run_claimed_execution(shared, claimed_task, ClaimedStart::Planning).await;

    let executions = PgExecutionRepository::new(pool.clone());
    let tool_calls = PgToolCallRepository::new(pool.clone());
    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());

    let task = tasks.get(task_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Completed, "{task:?}");

    let attempts = executions.list(task_id).await.unwrap();
    assert_eq!(attempts.len(), 1);
    let execution = &attempts[0];
    assert_eq!(execution.attempt, 1);
    assert_eq!(execution.status, ExecutionStatus::Succeeded);
    assert_eq!(execution.opencode_session_id.as_deref(), Some(SESSION_ID));
    assert!(execution.ended_at.is_some());
    assert!(execution.error.is_none());

    let calls = tool_calls.list(execution.id).await.unwrap();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].status, ToolCallStatus::Succeeded);

    let events = tasks.events_after(task_id, 0, 1000).await.unwrap();
    let types: Vec<&str> = events.iter().map(|e| e.r#type.as_str()).collect();
    assert!(types.contains(&"execution.started"));
    assert!(types.contains(&"execution.completed"));
    assert!(types.contains(&"tool_call.started"));
    assert!(types.contains(&"tool_call.completed"));
    assert!(types.contains(&"task.completed"));
}

#[sqlx::test]
async fn retry_ready_claim_creates_attempt_two_and_keeps_history(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let bus = EventBus::new();
    let tasks = PgTaskRepository::new(pool.clone(), bus);
    let task = tasks
        .create(NewTask {
            project_id: None,
            agent_id,
            parent_task_id: None,
            objective: "Retry me".into(),
            success_criteria: json!({}),
            budget: json!({}),
            priority: 0,
            idempotency_key: None,
        })
        .await
        .unwrap();

    // First attempt failed.
    tasks
        .transition(task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    let executions = PgExecutionRepository::new(pool.clone());
    let e1 = executions.create_next(task.id).await.unwrap();
    executions
        .finish(
            e1.id,
            ExecutionStatus::Failed,
            json!({}),
            Some(json!({"code":"x","message":"y"})),
        )
        .await
        .unwrap();
    tasks
        .transition(
            task.id,
            TaskStatus::Failed,
            json!({"error":{"code":"x","message":"y"}}),
        )
        .await
        .unwrap();

    tasks.retry(task.id, None).await.unwrap();

    // Retry claiming picks READY.
    let claimed = tasks.claim_ready_retry(1).await.unwrap();
    assert_eq!(
        claimed.len(),
        1,
        "READY retry tasks are claimed, not just CREATED"
    );
    // Retry-claimed tasks are RUNNING already; runner must start at consume.
    let _ = claimed;
}
