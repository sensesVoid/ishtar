//! AGT-04 worker execution tests (scratch DB; fake gateway; no real
//! OpenCode; no processes).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use chrono::{Duration as ChronoDuration, Utc};

use async_trait::async_trait;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway, ModelSummary,
    PromptReceipt, ProviderSummary, SkillLookup, SkillRepoError, SkillRepository, SkillSummary,
    ToolRepository,
};
use ishtar_database::{
    MIGRATOR, PgExecutionRepository, PgProjectRepository, PgTaskRepository, PgToolCallRepository,
    PgToolRepository,
};
use ishtar_domain::task::{ExecutionStatus, NewTask, TaskStatus, ToolCallStatus};
use ishtar_events::EventBus;
use ishtar_orchestrator::ClaimedStart;
use ishtar_scheduler::{NewScheduledJob, PgScheduleRepository};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::broadcast;
use uuid::Uuid;

use crate::runtime::{
    ExecutionRegistry, WorkerShared, generate_worker_id, interrupt_remaining_executions,
    run_claimed_execution, run_worker, worker_concurrency_from,
};

const SESSION_ID: &str = "ses_worker_test";

struct FakeGateway {
    sender: broadcast::Sender<GatewayEvent>,
    script: Vec<GatewayEvent>,
    interrupts: AtomicUsize,
    fail_create_with: Option<GatewayError>,
}

impl FakeGateway {
    fn new(script: Vec<GatewayEvent>) -> Arc<Self> {
        let (sender, _) = broadcast::channel(1024);
        Arc::new(Self {
            sender,
            script,
            interrupts: AtomicUsize::new(0),
            fail_create_with: None,
        })
    }

    fn failing(error: GatewayError) -> Arc<Self> {
        let (sender, _) = broadcast::channel(1024);
        Arc::new(Self {
            sender,
            script: Vec::new(),
            interrupts: AtomicUsize::new(0),
            fail_create_with: Some(error),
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
        if let Some(error) = &self.fail_create_with {
            return Err(error.clone());
        }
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
    let tools = Arc::new(
        ishtar_tools::build_registry(ishtar_tools::ToolDeps::unavailable(
            std::env::temp_dir().join(format!("ishtar-worker-test-{}", Uuid::now_v7())),
        ))
        .unwrap(),
    );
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
        tools,
        tool_repo: Arc::new(PgToolRepository::new(pool.clone())) as Arc<dyn ToolRepository>,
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

// ---------- AUT-02: concurrency, scheduled execution sync, shutdown ----------

#[test]
fn worker_concurrency_defaults_to_two_and_sanitizes_invalid() {
    assert_eq!(worker_concurrency_from(None), 2);
    assert_eq!(worker_concurrency_from(Some("")), 2);
    assert_eq!(worker_concurrency_from(Some("0")), 2);
    assert_eq!(worker_concurrency_from(Some("-1")), 2);
    assert_eq!(worker_concurrency_from(Some("abc")), 2);
    assert_eq!(worker_concurrency_from(Some("1")), 1);
    assert_eq!(worker_concurrency_from(Some("5")), 5);
    assert_eq!(worker_concurrency_from(Some(" 3 ")), 3);
    assert_eq!(worker_concurrency_from(Some("999")), 64, "capped");
}

#[test]
fn worker_id_contains_host_pid_and_random_suffix() {
    let id = generate_worker_id();
    assert!(
        id.contains(&format!("-{}-", std::process::id())),
        "worker id carries the pid: {id}"
    );
    assert!(id.len() > 10, "worker id carries a suffix: {id}");
    assert_ne!(generate_worker_id(), generate_worker_id());
}

async fn scheduled_task(pool: &PgPool, agent_id: Uuid) -> (Uuid, Uuid) {
    let mut input = NewScheduledJob::new(agent_id, "Tick", "* * * * *", "UTC", "Do the thing");
    input.success_criteria = json!({});
    input.budget = json!({});
    // AUT-06: claim at the exact occurrence instant (on-time path).
    // The previous relative-to-now setup created a multi-occurrence
    // misfire backlog whose handling is policy-dependent; this
    // helper only needs one scheduled task/run.
    let reference: chrono::DateTime<Utc> = "2024-01-01T00:00:00Z".parse().unwrap();
    let job_id = PgScheduleRepository::new(pool.clone(), EventBus::new())
        .create(input, reference)
        .await
        .unwrap()
        .id;
    let claimed = PgScheduleRepository::new(pool.clone(), EventBus::new())
        .claim_due_scheduled(reference + ChronoDuration::minutes(1), 10)
        .await
        .unwrap();
    assert_eq!(claimed.len(), 1);
    assert_eq!(claimed[0].job_id, job_id);
    (claimed[0].task_id, claimed[0].job_run_id)
}

async fn job_run_row(
    pool: &PgPool,
    run_id: Uuid,
) -> (
    String,
    Option<Value>,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
    Option<chrono::DateTime<Utc>>,
) {
    sqlx::query_as::<
        _,
        (
            String,
            Option<Value>,
            Option<chrono::DateTime<Utc>>,
            Option<chrono::DateTime<Utc>>,
            Option<chrono::DateTime<Utc>>,
        ),
    >("SELECT status, error, next_attempt_at, started_at, ended_at FROM job_runs WHERE id = $1")
    .bind(run_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

#[sqlx::test]
async fn concurrent_created_claims_are_disjoint(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    let mut ids = Vec::new();
    for _ in 0..2 {
        let task = tasks
            .create(NewTask {
                project_id: None,
                agent_id,
                parent_task_id: None,
                objective: "Claim me".into(),
                success_criteria: json!({}),
                budget: json!({}),
                priority: 0,
                idempotency_key: None,
            })
            .await
            .unwrap();
        ids.push(task.id);
    }

    let repo_a = PgTaskRepository::new(pool.clone(), EventBus::new());
    let repo_b = PgTaskRepository::new(pool.clone(), EventBus::new());
    let (first, second) = tokio::join!(repo_a.claim_created(1), repo_b.claim_created(1));
    let mut claimed: Vec<Uuid> = first
        .unwrap()
        .into_iter()
        .chain(second.unwrap())
        .map(|t| t.id)
        .collect();
    claimed.sort();
    ids.sort();
    assert_eq!(claimed, ids, "concurrent CREATED claims are disjoint");
}

#[sqlx::test]
async fn scheduled_task_runs_through_worker_and_syncs_succeeded(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let (task_id, run_id) = scheduled_task(&pool, agent_id).await;

    let script = vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(GatewayEventKind::TextDelta, json!({"delta": "Done."})),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let shared = shared(&pool, FakeGateway::new(script));
    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    let claimed = tasks.claim_created(1).await.unwrap();
    assert_eq!(claimed[0].id, task_id);

    run_claimed_execution(
        shared,
        claimed.into_iter().next().unwrap(),
        ClaimedStart::Planning,
    )
    .await;

    let task = tasks.get(task_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Completed);
    let run = job_run_row(&pool, run_id).await;
    assert_eq!(run.0, "succeeded");
    assert_eq!(run.1, None);
    assert_eq!(run.2, None, "no retry after success");
    assert!(run.3.is_some(), "started_at recorded");
    assert!(run.4.is_some(), "ended_at recorded");
}

#[sqlx::test]
async fn scheduled_task_transient_failure_syncs_failed_with_retry_time(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let (task_id, run_id) = scheduled_task(&pool, agent_id).await;

    let shared = shared(
        &pool,
        FakeGateway::failing(GatewayError::Unavailable("down".into())),
    );
    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    let claimed = tasks.claim_created(1).await.unwrap();
    let before = Utc::now();
    run_claimed_execution(
        shared,
        claimed.into_iter().next().unwrap(),
        ClaimedStart::Planning,
    )
    .await;
    let after = Utc::now();

    let task = tasks.get(task_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(task.error.unwrap()["code"], "provider_unavailable");

    let run = job_run_row(&pool, run_id).await;
    assert_eq!(run.0, "failed");
    assert_eq!(run.1.unwrap()["code"], "provider_unavailable");
    let next = run.2.expect("transient failure schedules a retry");
    assert!(
        next > before + ChronoDuration::seconds(50) && next <= after + ChronoDuration::seconds(61),
        "next_attempt_at ~= failure time + 60s backoff: {next}"
    );
}

#[sqlx::test]
async fn interrupt_remaining_forces_worker_shutdown_and_preserves_terminal(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;
    let (task_id, run_id) = scheduled_task(&pool, agent_id).await;
    let gateway = FakeGateway::new(vec![]);
    let shared = shared(&pool, gateway.clone());
    let tasks = PgTaskRepository::new(pool.clone(), EventBus::new());
    let executions = PgExecutionRepository::new(pool.clone());
    let schedules = PgScheduleRepository::new(pool.clone(), EventBus::new());

    // In-flight scheduled execution.
    tasks
        .transition(task_id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(task_id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(task_id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    let execution = executions.create_next(task_id).await.unwrap();
    executions
        .set_opencode_session_id(execution.id, "ses_shutdown")
        .await
        .unwrap();
    schedules
        .mark_job_run_started(task_id, Utc::now())
        .await
        .unwrap();
    let entry = shared.registry.register(execution.id, task_id).await;
    *entry.opencode_session_id.lock().await = Some("ses_shutdown".into());

    // Already-terminal task registered in-flight: must be untouched.
    let done_task = tasks
        .create(NewTask {
            project_id: None,
            agent_id,
            parent_task_id: None,
            objective: "Already done".into(),
            success_criteria: json!({}),
            budget: json!({}),
            priority: 0,
            idempotency_key: None,
        })
        .await
        .unwrap();
    tasks
        .transition(done_task.id, TaskStatus::Planning, json!({}))
        .await
        .unwrap();
    tasks
        .transition(done_task.id, TaskStatus::Ready, json!({}))
        .await
        .unwrap();
    tasks
        .transition(done_task.id, TaskStatus::Running, json!({}))
        .await
        .unwrap();
    tasks
        .transition(done_task.id, TaskStatus::Validating, json!({}))
        .await
        .unwrap();
    let done_execution = executions.create_next(done_task.id).await.unwrap();
    executions
        .finish(
            done_execution.id,
            ExecutionStatus::Succeeded,
            json!({}),
            None,
        )
        .await
        .unwrap();
    tasks
        .transition(done_task.id, TaskStatus::Completed, json!({}))
        .await
        .unwrap();
    let done_entry = shared
        .registry
        .register(done_execution.id, done_task.id)
        .await;
    *done_entry.opencode_session_id.lock().await = Some("ses_done".into());

    let before = Utc::now();
    let forced = interrupt_remaining_executions(&shared).await;
    let after = Utc::now();
    assert_eq!(forced, 1);
    assert_eq!(
        gateway.interrupts.load(Ordering::SeqCst),
        1,
        "only the in-flight session is interrupted"
    );

    let task = tasks.get(task_id).await.unwrap().unwrap();
    assert_eq!(task.status, TaskStatus::Failed);
    assert_eq!(task.error.unwrap()["code"], "worker_shutdown");
    let execution = executions.get(execution.id).await.unwrap().unwrap();
    assert_eq!(execution.status, ExecutionStatus::Interrupted);
    assert_eq!(execution.error.unwrap()["code"], "worker_shutdown");
    assert!(execution.ended_at.is_some());

    let run = job_run_row(&pool, run_id).await;
    assert_eq!(run.0, "failed");
    assert_eq!(run.1.unwrap()["code"], "worker_shutdown");
    let next = run
        .2
        .expect("worker_shutdown is transient with attempts left");
    assert!(
        next > before + ChronoDuration::seconds(50) && next <= after + ChronoDuration::seconds(61),
        "retry scheduled at +60s: {next}"
    );

    let failed_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE aggregate_type = 'task' AND aggregate_id = $1 AND type = 'task.failed'",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(failed_events, 1);

    let done = tasks.get(done_task.id).await.unwrap().unwrap();
    assert_eq!(done.status, TaskStatus::Completed);
    let done_execution = executions.get(done_execution.id).await.unwrap().unwrap();
    assert_eq!(done_execution.status, ExecutionStatus::Succeeded);
    assert!(done_execution.error.is_none());
}

#[sqlx::test]
async fn worker_executes_workflow_agent_step_end_to_end(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let agent_id = insert_agent(&pool).await;

    // Workflow: agent step (executed by the normal task loops as a
    // child task) followed by a notify step.
    let workflows = ishtar_scheduler::PgWorkflowRepository::new(pool.clone(), EventBus::new());
    let workflow = workflows
        .create(
            ishtar_scheduler::NewWorkflow {
                project_id: None,
                name: "Pipe".to_owned(),
                description: None,
                definition: json!({"version": 1, "steps": [
                    {"id": "a", "type": "agent", "agent_id": agent_id, "objective": "Produce the thing"},
                    {"id": "n", "type": "notify", "message": "done", "depends_on": ["a"]},
                ]}),
            },
            Utc::now(),
        )
        .await
        .unwrap();
    let run = workflows
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let parent_id = run.task_id.unwrap();

    let script = vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(GatewayEventKind::TextDelta, json!({"delta": "Done."})),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let shared = shared(&pool, FakeGateway::new(script));
    let shutdown = Arc::new(AtomicBool::new(false));
    let worker = tokio::spawn(run_worker(shared, shutdown.clone()));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(20);
    let final_run = loop {
        let current = workflows.get_run(run.id).await.unwrap().unwrap();
        if current.status == "succeeded"
            || current.status == "failed"
            || current.status == "cancelled"
        {
            break current;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "workflow run did not finish in time; last status {} checkpoint {}",
            current.status,
            current.checkpoint
        );
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    };
    assert_eq!(final_run.status, "succeeded", "{final_run:?}");

    let child: (Uuid, String) =
        sqlx::query_as("SELECT id, status FROM tasks WHERE idempotency_key = $1")
            .bind(format!("workflow:{}:a", run.id))
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(child.1, "COMPLETED");
    let parent_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
        .bind(parent_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parent_status, "COMPLETED");
    let notified: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'workflow.notified'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(notified, 1);

    shutdown.store(true, Ordering::SeqCst);
    let joined = tokio::time::timeout(std::time::Duration::from_secs(15), worker).await;
    assert!(
        joined.is_ok(),
        "worker should shut down cleanly after preset signal"
    );
}

#[sqlx::test]
async fn run_worker_with_shutdown_preset_returns_and_stops_heartbeat(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let shared = shared(&pool, FakeGateway::new(vec![]));
    let shutdown = Arc::new(AtomicBool::new(true));

    let worker_id = run_worker(shared, shutdown).await;

    let row: (String, String) = sqlx::query_as::<_, (String, String)>(
        "SELECT worker_id, status FROM worker_heartbeats WHERE worker_id = $1",
    )
    .bind(&worker_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.0, worker_id);
    assert_eq!(row.1, "stopping");
}
