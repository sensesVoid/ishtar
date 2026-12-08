//! AUT-03 executor tests on real Postgres: sequential topological
//! execution, checkpoint-after-every-step + restart/no-rerun,
//! failed-stop + retry-from-failed, agent child reconciliation,
//! tool policy (definition + execution re-check), condition false
//! semantics, approval pause/approve/reject/expire/cancel with the
//! real approvals repository, artifact linking, notify events,
//! concurrent-claim safety, and token scrubbing.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::permission::{InstancePolicy, payload_hash};
use ishtar_core::ports::{
    ApprovalRepository, NewApproval, RepoError, Risk, ToolContext, ToolDescriptor, ToolError,
    ToolExecutor, ToolOutput, ToolRepository,
};
use ishtar_database::{PgApprovalRepository, PgPermissionRepository, PgToolRepository};
use ishtar_events::EventBus;
use ishtar_scheduler::{NewWorkflow, PgWorkflowRepository, WorkflowRun, WorkflowServiceError};
use ishtar_tools::{ToolRegistry, sync_registry};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

// ---------------- fake tools ----------------

#[derive(Clone)]
struct FakeTool {
    descriptor: ToolDescriptor,
    calls: Arc<AtomicUsize>,
    fail: Arc<AtomicBool>,
    result: Value,
}

impl FakeTool {
    fn new(key: &str, risk: Risk, result: Value) -> Arc<Self> {
        Arc::new(Self {
            descriptor: ToolDescriptor {
                key: key.to_owned(),
                name: key.to_owned(),
                description: "fake".to_owned(),
                input_schema: json!({"type": "object"}),
                output_schema: json!({"type": "object"}),
                risk,
                timeout: Duration::from_secs(5),
            },
            calls: Arc::new(AtomicUsize::new(0)),
            fail: Arc::new(AtomicBool::new(false)),
            result,
        })
    }
}

#[async_trait]
impl ToolExecutor for FakeTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn execute(&self, _ctx: ToolContext, _args: Value) -> Result<ToolOutput, ToolError> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.fail.load(Ordering::SeqCst) {
            return Err(ToolError::coded("echo_failed", "fake tool failure"));
        }
        Ok(ToolOutput::new(self.result.clone()))
    }
}

// ---------------- helpers ----------------

async fn setup(pool: &PgPool) -> Uuid {
    MIGRATOR.run(pool).await.unwrap();
    insert_agent(pool).await
}

async fn insert_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'x')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

fn plain_repo(pool: &PgPool) -> PgWorkflowRepository {
    PgWorkflowRepository::new(pool.clone(), EventBus::new())
}

fn exec_repo(pool: &PgPool, registry: Arc<ToolRegistry>) -> PgWorkflowRepository {
    let bus = EventBus::new();
    PgWorkflowRepository::new(pool.clone(), bus.clone()).with_executor_deps(
        registry,
        Arc::new(PgToolRepository::new(pool.clone())) as Arc<dyn ToolRepository>,
        Arc::new(PgApprovalRepository::new(pool.clone(), bus)) as Arc<dyn ApprovalRepository>,
        Arc::new(PgPermissionRepository::new(pool.clone())),
        InstancePolicy::default(),
    )
}

fn registry_with(tools: &[Arc<FakeTool>]) -> Arc<ToolRegistry> {
    let mut registry = ToolRegistry::new();
    for tool in tools {
        registry
            .register(tool.clone() as Arc<dyn ToolExecutor>)
            .unwrap();
    }
    Arc::new(registry)
}

async fn sync_and_assign(pool: &PgPool, registry: &ToolRegistry, agent_id: Uuid, key: &str) {
    let repo = PgToolRepository::new(pool.clone());
    let records = sync_registry(&repo, registry).await.unwrap();
    let record = records
        .iter()
        .find(|r| r.key() == key)
        .expect("synced tool");
    repo.assign(agent_id, record.id, json!({}), true)
        .await
        .unwrap();
}

async fn create_workflow(
    repo: &PgWorkflowRepository,
    definition: Value,
) -> ishtar_scheduler::Workflow {
    repo.create(
        NewWorkflow {
            project_id: None,
            name: "W".to_owned(),
            description: None,
            definition,
        },
        Utc::now(),
    )
    .await
    .unwrap()
}

async fn drive(repo: &PgWorkflowRepository, run_id: Uuid) -> WorkflowRun {
    // Claim when pending, then a single executor pass.
    let _ = repo.claim_next_run(Utc::now()).await.unwrap();
    repo.execute_run(run_id, Utc::now()).await.unwrap()
}

async fn get_run(repo: &PgWorkflowRepository, run_id: Uuid) -> WorkflowRun {
    repo.get_run(run_id).await.unwrap().unwrap()
}

async fn task_status(pool: &PgPool, task_id: Uuid) -> String {
    sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
        .bind(task_id)
        .fetch_one(pool)
        .await
        .unwrap()
}

async fn child_tasks(pool: &PgPool, run_id: Uuid) -> Vec<(Uuid, String, String)> {
    sqlx::query_as::<_, (Uuid, String, String)>(
        "SELECT id, status, idempotency_key FROM tasks \
         WHERE idempotency_key LIKE $1 ORDER BY idempotency_key ASC",
    )
    .bind(format!("workflow:{run_id}:%"))
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn mark_child_completed(pool: &PgPool, child_id: Uuid) {
    sqlx::query("UPDATE tasks SET status = 'COMPLETED', ended_at = now() WHERE id = $1")
        .bind(child_id)
        .execute(pool)
        .await
        .unwrap();
}

async fn insert_artifact(pool: &PgPool, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO artifacts (id, name, kind, mime, size, sha256) \
         VALUES ($1, $2, 'report', 'text/plain', 3, 'abc')",
    )
    .bind(id)
    .bind(name)
    .execute(pool)
    .await
    .unwrap();
    id
}

async fn count_events(pool: &PgPool, event_type: &str) -> i64 {
    sqlx::query_scalar("SELECT count(*) FROM events WHERE type = $1")
        .bind(event_type)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn completed_ids(run: &WorkflowRun) -> Vec<String> {
    run.checkpoint["completed"]
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

// ---------------- sequential tool/condition/notify ----------------

#[sqlx::test]
async fn sequential_tool_condition_notify_succeeds_in_topological_order(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new(
        "test.echo",
        Risk::Low,
        json!({"status": "ok", "tags": ["x", "y"]}),
    );
    let registry = registry_with(std::slice::from_ref(&echo));
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry);

    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "n", "type": "notify", "message": "done", "depends_on": ["c"]},
            {"id": "c", "type": "condition", "depends_on": ["t"],
             "condition": {"operator": "equals", "left": {"step": "t", "path": "status"}, "right": "ok"}},
            {"id": "t", "type": "tool", "tool_key": "test.echo", "args": {"q": 1}},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let finished = drive(&repo, run.id).await;

    assert_eq!(finished.status, "succeeded", "{finished:?}");
    assert_eq!(completed_ids(&finished), vec!["t", "c", "n"]);
    assert_eq!(finished.checkpoint["outputs"]["t"]["status"], "ok");
    assert_eq!(finished.checkpoint["outputs"]["c"]["passed"], true);
    assert_eq!(finished.checkpoint["outputs"]["c"]["result"], true);
    assert!(
        !finished.checkpoint["outputs"]["c"]["reason"]
            .as_str()
            .unwrap()
            .is_empty()
    );
    assert_eq!(echo.calls.load(Ordering::SeqCst), 1);
    assert_eq!(count_events(&pool, "workflow.notified").await, 1);
    assert_eq!(count_events(&pool, "workflow.step_completed").await, 3);
    assert_eq!(
        task_status(&pool, finished.task_id.unwrap()).await,
        "COMPLETED"
    );
}

#[sqlx::test]
async fn false_condition_completes_without_failing_run(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({"status": "bad"}));
    let registry = registry_with(std::slice::from_ref(&echo));
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "t", "type": "tool", "tool_key": "test.echo", "args": {}},
            {"id": "c", "type": "condition", "depends_on": ["t"],
             "condition": {"operator": "equals", "left": {"step": "t", "path": "status"}, "right": "ok"}},
            {"id": "n", "type": "notify", "message": "still runs", "depends_on": ["c"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded");
    assert_eq!(finished.checkpoint["outputs"]["c"]["passed"], false);
    assert_eq!(count_events(&pool, "workflow.notified").await, 1);
}

#[sqlx::test]
async fn dag_topological_order_respected_at_runtime(pool: PgPool) {
    let agent = setup(&pool).await;
    let _ = agent;
    let repo = plain_repo(&pool);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "c", "type": "notify", "message": "c", "depends_on": ["b"]},
            {"id": "a", "type": "notify", "message": "a"},
            {"id": "d", "type": "notify", "message": "d"},
            {"id": "b", "type": "notify", "message": "b", "depends_on": ["a"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded");
    assert_eq!(completed_ids(&finished), vec!["a", "d", "b", "c"]);
}

// ---------------- agent steps / checkpoint / restart ----------------

#[sqlx::test]
async fn checkpoint_each_step_and_restart_does_not_rerun_completed(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({"v": 1}));
    let registry = registry_with(std::slice::from_ref(&echo));
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "t", "type": "tool", "tool_key": "test.echo", "args": {}},
            {"id": "a", "type": "agent", "agent_id": agent, "objective": "work", "depends_on": ["t"]},
            {"id": "n", "type": "notify", "message": "done", "depends_on": ["a"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();

    // Pass 1: tool completes + checkpointed, agent child created.
    let after1 = drive(&repo, run.id).await;
    assert_eq!(after1.status, "running");
    assert_eq!(completed_ids(&after1), vec!["t"]);
    let children = child_tasks(&pool, run.id).await;
    assert_eq!(children.len(), 1);
    assert_eq!(children[0].2, format!("workflow:{}:a", run.id));
    assert_eq!(children[0].1, "CREATED");
    let child_row: (Uuid, Option<Uuid>, String) =
        sqlx::query_as("SELECT agent_id, parent_task_id, objective FROM tasks WHERE id = $1")
            .bind(children[0].0)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(child_row.0, agent);
    assert_eq!(
        child_row.1, after1.task_id,
        "child parent is the workflow parent task"
    );
    assert!(child_row.2.contains("work"));

    // Simulate a worker restart: a fresh repository over the same DB.
    mark_child_completed(&pool, children[0].0).await;
    let repo2 = exec_repo(&pool, registry_with(std::slice::from_ref(&echo)));
    let finished = drive(&repo2, run.id).await;
    assert_eq!(finished.status, "succeeded", "{finished:?}");
    assert_eq!(
        echo.calls.load(Ordering::SeqCst),
        1,
        "completed tool step must not re-run"
    );
    assert_eq!(
        child_tasks(&pool, run.id).await.len(),
        1,
        "no duplicate child task"
    );
    assert_eq!(
        finished.checkpoint["outputs"]["a"]["task_id"],
        json!(children[0].0)
    );
    assert_eq!(
        finished.checkpoint["outputs"]["a"]["artifact_ids"],
        json!([])
    );
    assert!(finished.checkpoint["outputs"]["a"]["summary"].is_string());
}

#[sqlx::test]
async fn agent_completion_artifacts_flow_into_artifact_step(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = plain_repo(&pool);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "a", "type": "agent", "agent_id": agent, "objective": "make report"},
            {"id": "ar", "type": "artifact", "source_step": "a", "depends_on": ["a"]},
            {"id": "n", "type": "notify", "message": "done", "depends_on": ["ar"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let after1 = drive(&repo, run.id).await;
    assert_eq!(after1.status, "running");
    let child_id = child_tasks(&pool, run.id).await[0].0;

    // Child completes having created an artifact (tool-call record).
    let artifact_id = insert_artifact(&pool, "report.txt").await;
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO executions (id, task_id, attempt, status) VALUES ($1, $2, 1, 'SUCCEEDED')",
    )
    .bind(execution_id)
    .bind(child_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tool_calls (id, execution_id, tool_key, args, result, status, risk) \
         VALUES ($1, $2, 'artifact.create', '{}'::jsonb, $3, 'succeeded', 'low')",
    )
    .bind(Uuid::now_v7())
    .bind(execution_id)
    .bind(json!({"artifact_id": artifact_id}))
    .execute(&pool)
    .await
    .unwrap();
    mark_child_completed(&pool, child_id).await;

    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded", "{finished:?}");
    let agent_out = &finished.checkpoint["outputs"]["a"];
    assert_eq!(agent_out["artifact_id"], json!(artifact_id));
    assert_eq!(agent_out["artifact_ids"], json!([artifact_id]));
    let artifact_out = &finished.checkpoint["outputs"]["ar"];
    assert_eq!(artifact_out["artifact_id"], json!(artifact_id));
    assert_eq!(artifact_out["artifact_ids"], json!([artifact_id]));
    assert_eq!(artifact_out["source_step"], "a");
    assert_eq!(artifact_out["name"], "report.txt");
}

#[sqlx::test]
async fn agent_child_worker_restarted_reconciles_and_retry_resumes(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = plain_repo(&pool);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "n1", "type": "notify", "message": "already done"},
            {"id": "a", "type": "agent", "agent_id": agent, "objective": "work", "depends_on": ["n1"]},
            {"id": "n2", "type": "notify", "message": "done", "depends_on": ["a"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let after_first = drive(&repo, run.id).await;
    assert_eq!(after_first.status, "running");
    let child1 = child_tasks(&pool, run.id)
        .await
        .iter()
        .find(|(_, _, key)| key.ends_with(":a"))
        .unwrap()
        .0;
    sqlx::query("UPDATE tasks SET status = 'RUNNING' WHERE id = $1")
        .bind(child1)
        .execute(&pool)
        .await
        .unwrap();
    let tasks = ishtar_database::PgTaskRepository::new(pool.clone(), EventBus::new());
    let recovered = tasks.recover_worker_restarted().await.unwrap();
    assert!(recovered >= 1);

    let failed = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(failed.status, "failed", "{failed:?}");
    assert_eq!(failed.error.as_ref().unwrap()["code"], "worker_restarted");
    assert!(completed_ids(&failed).contains(&"n1".to_owned()));
    assert!(!completed_ids(&failed).contains(&"a".to_owned()));

    repo.retry_run(run.id, Utc::now()).await.unwrap();
    let after_retry = drive(&repo, run.id).await;
    assert_eq!(after_retry.status, "running");
    let child_keys: Vec<String> = child_tasks(&pool, run.id)
        .await
        .into_iter()
        .filter(|(_, _, key)| key.contains(":a"))
        .map(|(_, _, key)| key)
        .collect();
    assert!(
        child_keys
            .iter()
            .any(|k| k == &format!("workflow:{}:a", run.id))
    );
    assert!(
        child_keys
            .iter()
            .any(|k| k == &format!("workflow:{}:a:2", run.id))
    );
    // No duplicate `workflow.notified` for already-completed n1.
    let n1_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'workflow.notified' \
         AND payload->>'step_id' = 'n1'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(n1_events, 1);
}

#[sqlx::test]
async fn agent_child_failure_then_retry_creates_next_attempt(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = plain_repo(&pool);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "a", "type": "agent", "agent_id": agent, "objective": "work"},
            {"id": "n", "type": "notify", "message": "done", "depends_on": ["a"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let _ = drive(&repo, run.id).await;
    let child1 = child_tasks(&pool, run.id).await[0].0;
    sqlx::query("UPDATE tasks SET status = 'FAILED', ended_at = now() WHERE id = $1")
        .bind(child1)
        .execute(&pool)
        .await
        .unwrap();
    let failed = drive(&repo, run.id).await;
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.checkpoint["failed_step"], "a");
    assert_eq!(failed.error.as_ref().unwrap()["code"], "child_task_failed");
    assert_eq!(count_events(&pool, "workflow.notified").await, 0);

    let retried = repo.retry_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(retried.status, "pending");
    assert_eq!(
        task_status(&pool, run.task_id.unwrap()).await,
        "WAITING_DEPENDENCY"
    );
    let after_retry_drive = drive(&repo, run.id).await;
    assert_eq!(after_retry_drive.status, "running");
    let children = child_tasks(&pool, run.id).await;
    assert_eq!(children.len(), 2, "{children:?}");
    assert_eq!(children[1].2, format!("workflow:{}:a:2", run.id));
    assert_eq!(children[0].1, "FAILED", "first attempt history preserved");

    mark_child_completed(&pool, children[1].0).await;
    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded", "{finished:?}");
    assert_eq!(count_events(&pool, "workflow.notified").await, 1);
}

// ---------------- failure policy / retry ----------------

#[sqlx::test]
async fn failed_step_stops_run_and_retry_resumes_from_failed(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({"v": 1}));
    echo.fail.store(true, Ordering::SeqCst);
    let registry = registry_with(std::slice::from_ref(&echo));
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "n1", "type": "notify", "message": "first"},
            {"id": "t", "type": "tool", "tool_key": "test.echo", "args": {}, "depends_on": ["n1"]},
            {"id": "n2", "type": "notify", "message": "last", "depends_on": ["t"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let failed = drive(&repo, run.id).await;
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.checkpoint["failed_step"], "t");
    assert_eq!(failed.error.as_ref().unwrap()["code"], "echo_failed");
    assert!(failed.ended_at.is_some());
    assert_eq!(completed_ids(&failed), vec!["n1"], "checkpoint preserved");
    assert_eq!(count_events(&pool, "workflow.notified").await, 1);

    echo.fail.store(false, Ordering::SeqCst);
    repo.retry_run(run.id, Utc::now()).await.unwrap();
    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded", "{finished:?}");
    assert_eq!(
        echo.calls.load(Ordering::SeqCst),
        2,
        "failed step retried once"
    );
    assert_eq!(
        count_events(&pool, "workflow.notified").await,
        2,
        "n1 not re-run, n2 ran"
    );
    assert!(finished.checkpoint.get("failed_step").is_none());
}

// ---------------- tool policy ----------------

fn tool_def(key: &str, extra: Value) -> Value {
    let mut step = json!({"id": "t", "type": "tool", "tool_key": key, "args": {}});
    step.as_object_mut()
        .unwrap()
        .extend(extra.as_object().unwrap().clone());
    json!({"version": 1, "steps": [step]})
}

async fn expect_create_validation(repo: &PgWorkflowRepository, definition: Value) -> String {
    match repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "W".to_owned(),
                description: None,
                definition,
            },
            Utc::now(),
        )
        .await
    {
        Ok(workflow) => panic!("expected validation error, created {:?}", workflow.id),
        Err(WorkflowServiceError::Validation { message, .. }) => message,
        Err(other) => panic!("expected Validation, got {other:?}"),
    }
}

#[sqlx::test]
async fn tool_definition_policy_unknown_risk_disabled_unassigned(pool: PgPool) {
    let agent = setup(&pool).await;
    let other_agent = insert_agent(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({}));
    let high = FakeTool::new("test.high", Risk::High, json!({}));
    let medium = FakeTool::new("test.med", Risk::Medium, json!({}));
    let registry = registry_with(&[echo.clone(), high, medium]);
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry.clone());

    let before: i64 = sqlx::query_scalar("SELECT count(*) FROM workflows")
        .fetch_one(&pool)
        .await
        .unwrap();

    // Unknown tool.
    expect_create_validation(&repo, tool_def("test.missing", json!({}))).await;
    // High and medium risk are not Low.
    expect_create_validation(&repo, tool_def("test.high", json!({}))).await;
    expect_create_validation(&repo, tool_def("test.med", json!({}))).await;
    // Explicit agent without an assignment.
    expect_create_validation(
        &repo,
        tool_def("test.echo", json!({"agent_id": other_agent})),
    )
    .await;
    // Instance-disabled.
    PgToolRepository::new(pool.clone())
        .set_enabled("test.echo", false)
        .await
        .unwrap();
    expect_create_validation(&repo, tool_def("test.echo", json!({}))).await;
    PgToolRepository::new(pool.clone())
        .set_enabled("test.echo", true)
        .await
        .unwrap();

    let after: i64 = sqlx::query_scalar("SELECT count(*) FROM workflows")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, after, "rejected definitions write nothing");

    // Assigned + enabled + low is accepted.
    create_workflow(&repo, tool_def("test.echo", json!({}))).await;
}

#[sqlx::test]
async fn tool_permission_engine_deny_and_approval_required_reject(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({}));
    let registry = registry_with(std::slice::from_ref(&echo));
    sync_and_assign(&pool, &registry, agent, "test.echo").await;

    // Find the synced tool id for the assigned row.
    let _ = agent;
    // Explicit `deny` permission row wins even for low-risk tools.
    sqlx::query(
        "INSERT INTO permissions (id, agent_id, resource_type, resource_id, action, effect) \
         VALUES ($1, $2, 'tool', NULL, '*', 'deny')",
    )
    .bind(Uuid::now_v7())
    .bind(agent)
    .execute(&pool)
    .await
    .unwrap();
    let repo = exec_repo(&pool, registry.clone());
    expect_create_validation(&repo, tool_def("test.echo", json!({}))).await;

    // Clear the deny; instance-level approval_required downgrades
    // `allow` to `ask`, which workflows reject (no pre-approved
    // honest check).
    sqlx::query("DELETE FROM permissions WHERE agent_id = $1")
        .bind(agent)
        .execute(&pool)
        .await
        .unwrap();
    let bus = EventBus::new();
    let repo = PgWorkflowRepository::new(pool.clone(), bus.clone()).with_executor_deps(
        registry.clone(),
        Arc::new(PgToolRepository::new(pool.clone())) as Arc<dyn ToolRepository>,
        Arc::new(PgApprovalRepository::new(pool.clone(), bus)) as Arc<dyn ApprovalRepository>,
        Arc::new(PgPermissionRepository::new(pool.clone())),
        InstancePolicy {
            approval_required: vec!["test.echo".to_owned()],
            ..InstancePolicy::default()
        },
    );
    expect_create_validation(&repo, tool_def("test.echo", json!({}))).await;
}

#[sqlx::test]
async fn tool_execution_rechecks_disabled_and_unassigned(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({}));
    let registry = registry_with(std::slice::from_ref(&echo));
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry);
    let workflow = create_workflow(&repo, tool_def("test.echo", json!({}))).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();

    PgToolRepository::new(pool.clone())
        .set_enabled("test.echo", false)
        .await
        .unwrap();
    let failed = drive(&repo, run.id).await;
    assert_eq!(failed.status, "failed");
    assert_eq!(failed.checkpoint["failed_step"], "t");
    assert_eq!(failed.error.as_ref().unwrap()["code"], "tool_disabled");
    assert_eq!(
        echo.calls.load(Ordering::SeqCst),
        0,
        "disabled tool never dispatched"
    );

    // Unassigned path (plain-repo creation bypasses definition-time
    // assignment; the executor must still refuse dispatch).
    let other_agent = insert_agent(&pool).await;
    let plain = plain_repo(&pool);
    let wf2 = create_workflow(
        &plain,
        tool_def("test.echo", json!({"agent_id": other_agent})),
    )
    .await;
    PgToolRepository::new(pool.clone())
        .set_enabled("test.echo", true)
        .await
        .unwrap();
    let run2 = repo.create_run(wf2.id, None, Utc::now()).await.unwrap();
    let failed2 = drive(&repo, run2.id).await;
    assert_eq!(failed2.status, "failed");
    assert_eq!(failed2.error.as_ref().unwrap()["code"], "tool_not_assigned");
}

#[sqlx::test]
async fn tool_output_and_events_are_scrubbed(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new(
        "test.echo",
        Risk::Low,
        json!({"_execution_token": "s1", "execution_token": "s2", "ok": 1}),
    );
    let registry = registry_with(&[echo]);
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry);
    let workflow = create_workflow(&repo, tool_def("test.echo", json!({}))).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded");
    let checkpoint_text = finished.checkpoint.to_string();
    assert!(
        !checkpoint_text.contains("s1") && !checkpoint_text.contains("s2"),
        "{checkpoint_text}"
    );
    assert!(!checkpoint_text.contains("_execution_token"));
    assert!(!checkpoint_text.contains("\"execution_token\""));
    assert_eq!(finished.checkpoint["outputs"]["t"]["ok"], 1);
    let payloads: Vec<Value> = sqlx::query_scalar(
        "SELECT payload FROM events WHERE aggregate_type = 'workflow_run' AND aggregate_id = $1",
    )
    .bind(run.id)
    .fetch_all(&pool)
    .await
    .unwrap();
    for payload in &payloads {
        let text = payload.to_string();
        assert!(
            !text.contains("s1") && !text.contains("_execution_token"),
            "{text}"
        );
    }
}

// ---------------- approvals ----------------

fn approval_def() -> Value {
    json!({"version": 1, "steps": [
        {"id": "ap", "type": "approval", "prompt": "Proceed?", "risk": "medium"},
        {"id": "n", "type": "notify", "message": "after", "depends_on": ["ap"]},
    ]})
}

#[sqlx::test]
async fn approval_pauses_then_approve_once_resumes(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = exec_repo(&pool, registry_with(&[]));
    let workflow = create_workflow(&repo, approval_def()).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let parent_id = run.task_id.unwrap();

    let before = Utc::now();
    let waiting = drive(&repo, run.id).await;
    let after = Utc::now();
    assert_eq!(waiting.status, "waiting_approval", "{waiting:?}");
    let approval_id: Uuid = waiting.checkpoint["waiting"]["approval_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert_eq!(waiting.checkpoint["waiting"]["step"], "ap");
    assert_eq!(task_status(&pool, parent_id).await, "WAITING_APPROVAL");
    assert_eq!(count_events(&pool, "workflow.notified").await, 0);

    // Exact-payload contract on the approvals row.
    #[derive(sqlx::FromRow)]
    struct ApprovalRowLite {
        task_id: Uuid,
        execution_id: Option<Uuid>,
        agent_id: Uuid,
        action: String,
        payload_hash: String,
        payload: Value,
        risk: String,
        expires_at: DateTime<Utc>,
        native: bool,
        mcp: bool,
        channel: Option<String>,
    }
    let row: ApprovalRowLite = sqlx::query_as(
        "SELECT task_id, execution_id, agent_id, action, payload_hash, payload, risk, \
             expires_at, native, mcp, channel FROM approvals WHERE id = $1",
    )
    .bind(approval_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(row.task_id, parent_id);
    assert_eq!(row.execution_id, None);
    assert_eq!(row.agent_id, agent);
    assert_eq!(row.action, "workflow.approval");
    assert_eq!(row.risk, "medium");
    assert!(!row.native);
    assert!(!row.mcp);
    assert_eq!(row.channel.as_deref(), Some("workflow"));
    assert_eq!(row.payload["prompt"], "Proceed?");
    assert_eq!(row.payload["workflow_run_id"], json!(run.id));
    assert_eq!(row.payload["step_id"], "ap");
    let expected_hash = payload_hash(agent, parent_id, "workflow.approval", &row.payload, None);
    assert_eq!(
        row.payload_hash, expected_hash,
        "payload_hash binds the exact scrubbed payload"
    );
    assert!(
        row.expires_at >= before + chrono::Duration::minutes(14)
            && row.expires_at <= after + chrono::Duration::minutes(16),
        "expires ~15m out: {}",
        row.expires_at
    );

    // Still pending: another pass changes nothing.
    let still = drive(&repo, run.id).await;
    assert_eq!(still.status, "waiting_approval");

    let approvals = PgApprovalRepository::new(pool.clone(), EventBus::new());
    let decided = approvals
        .decide(
            approval_id,
            ishtar_core::ports::ApprovalDecision::ApproveOnce,
            None,
            "user".into(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(decided.changed);
    // Replay is a no-op at the repository level.
    let replay = approvals
        .decide(
            approval_id,
            ishtar_core::ports::ApprovalDecision::ApproveOnce,
            None,
            "user".into(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!replay.changed);

    let finished = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(finished.status, "succeeded", "{finished:?}");
    assert_eq!(
        finished.checkpoint["outputs"]["ap"]["approval_id"],
        json!(approval_id)
    );
    assert_eq!(
        finished.checkpoint["outputs"]["ap"]["decision"],
        "approve_once"
    );
    assert_eq!(count_events(&pool, "workflow.notified").await, 1);
    assert_eq!(task_status(&pool, parent_id).await, "COMPLETED");
}

#[sqlx::test]
async fn approval_reject_fails_run_approval_denied(pool: PgPool) {
    setup(&pool).await;
    let repo = exec_repo(&pool, registry_with(&[]));
    let workflow = create_workflow(&repo, approval_def()).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let waiting = drive(&repo, run.id).await;
    let approval_id: Uuid = waiting.checkpoint["waiting"]["approval_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let approvals = PgApprovalRepository::new(pool.clone(), EventBus::new());
    approvals
        .decide(
            approval_id,
            ishtar_core::ports::ApprovalDecision::Reject,
            None,
            "user".into(),
        )
        .await
        .unwrap()
        .unwrap();
    let finished = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(finished.status, "failed");
    assert_eq!(finished.error.as_ref().unwrap()["code"], "approval_denied");
    assert_eq!(finished.checkpoint["failed_step"], "ap");
    assert_eq!(count_events(&pool, "workflow.notified").await, 0);
    assert_eq!(task_status(&pool, run.task_id.unwrap()).await, "FAILED");
}

#[sqlx::test]
async fn approval_expiry_fails_run_approval_expired(pool: PgPool) {
    setup(&pool).await;
    let repo = exec_repo(&pool, registry_with(&[]));
    let workflow = create_workflow(&repo, approval_def()).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let waiting = drive(&repo, run.id).await;
    let approval_id: Uuid = waiting.checkpoint["waiting"]["approval_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Actual expiry through the real approvals repository sweep.
    sqlx::query("UPDATE approvals SET expires_at = now() - interval '1 minute' WHERE id = $1")
        .bind(approval_id)
        .execute(&pool)
        .await
        .unwrap();
    let approvals = PgApprovalRepository::new(pool.clone(), EventBus::new());
    let expired = approvals.expire_due(10).await.unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(count_events(&pool, "approval.expired").await, 1);

    let finished = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(finished.status, "failed", "{finished:?}");
    assert_eq!(finished.error.as_ref().unwrap()["code"], "approval_expired");
    assert_eq!(finished.checkpoint["failed_step"], "ap");
    assert_eq!(task_status(&pool, run.task_id.unwrap()).await, "FAILED");
}

#[sqlx::test]
async fn cancel_waiting_approval_run_cancels_approval_and_parent(pool: PgPool) {
    setup(&pool).await;
    let repo = exec_repo(&pool, registry_with(&[]));
    let workflow = create_workflow(&repo, approval_def()).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let waiting = drive(&repo, run.id).await;
    let approval_id: Uuid = waiting.checkpoint["waiting"]["approval_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    let cancelled = repo.cancel_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(cancelled.status, "cancelled");
    assert_eq!(
        cancelled.error.as_ref().unwrap()["code"],
        "approval_cancelled"
    );
    assert_eq!(task_status(&pool, run.task_id.unwrap()).await, "CANCELLED");
    let approval_status: String = sqlx::query_scalar("SELECT status FROM approvals WHERE id = $1")
        .bind(approval_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(approval_status, "rejected");

    let after = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(after.status, "cancelled");
    assert_eq!(count_events(&pool, "workflow.notified").await, 0);
}

// ---------------- artifact failure / concurrency ----------------

#[sqlx::test]
async fn artifact_step_without_source_artifact_fails(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({"no_artifact": true}));
    let registry = registry_with(&[echo]);
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry);
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "t", "type": "tool", "tool_key": "test.echo", "args": {}},
            {"id": "ar", "type": "artifact", "source_step": "t", "depends_on": ["t"]},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let finished = drive(&repo, run.id).await;
    assert_eq!(finished.status, "failed");
    assert_eq!(finished.checkpoint["failed_step"], "ar");
    assert!(
        finished.error.as_ref().unwrap()["code"]
            .as_str()
            .unwrap()
            .contains("artifact")
    );
}

#[sqlx::test]
async fn concurrent_claim_and_execute_never_duplicate(pool: PgPool) {
    let agent = setup(&pool).await;
    let echo = FakeTool::new("test.echo", Risk::Low, json!({"v": 1}));
    let registry = registry_with(std::slice::from_ref(&echo));
    sync_and_assign(&pool, &registry, agent, "test.echo").await;
    let repo = exec_repo(&pool, registry.clone());
    let workflow = create_workflow(&repo, tool_def("test.echo", json!({}))).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();

    let repo_a = exec_repo(&pool, registry.clone());
    let repo_b = exec_repo(&pool, registry);
    let (claim_a, claim_b) = tokio::join!(
        repo_a.claim_next_run(Utc::now()),
        repo_b.claim_next_run(Utc::now())
    );
    let claims = [claim_a.unwrap(), claim_b.unwrap()];
    assert_eq!(
        claims.iter().filter(|c| c.is_some()).count(),
        1,
        "disjoint claims"
    );

    let (exec_a, exec_b) = tokio::join!(
        repo_a.execute_run(run.id, Utc::now()),
        repo_b.execute_run(run.id, Utc::now())
    );
    let _ = exec_a.unwrap();
    let _ = exec_b.unwrap();
    let final_run = get_run(&repo, run.id).await;
    assert_eq!(final_run.status, "succeeded", "{final_run:?}");
    assert_eq!(
        echo.calls.load(Ordering::SeqCst),
        1,
        "tool dispatched exactly once"
    );
}

#[sqlx::test]
async fn cancel_clears_pending_approvals_on_in_flight_children(pool: PgPool) {
    let agent = setup(&pool).await;
    let bus = EventBus::new();
    let repo = PgWorkflowRepository::new(pool.clone(), bus.clone()).with_executor_deps(
        registry_with(&[]),
        Arc::new(PgToolRepository::new(pool.clone())) as Arc<dyn ToolRepository>,
        Arc::new(PgApprovalRepository::new(pool.clone(), bus.clone()))
            as Arc<dyn ApprovalRepository>,
        Arc::new(PgPermissionRepository::new(pool.clone())),
        InstancePolicy::default(),
    );
    let workflow = create_workflow(
        &repo,
        json!({"version": 1, "steps": [
            {"id": "a", "type": "agent", "agent_id": agent, "objective": "work"},
        ]}),
    )
    .await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let after = drive(&repo, run.id).await;
    assert_eq!(after.status, "running");
    let child_id = child_tasks(&pool, run.id).await[0].0;
    let approvals = PgApprovalRepository::new(pool.clone(), bus);
    let payload = json!({});
    let approval = approvals
        .create(NewApproval {
            task_id: child_id,
            execution_id: None,
            tool_call_id: None,
            agent_id: agent,
            action: "child.tool".to_owned(),
            payload_hash: payload_hash(agent, child_id, "child.tool", &payload, None),
            payload,
            target: None,
            risk: Risk::Low,
            expires_at: Utc::now() + chrono::Duration::minutes(15),
            native: false,
            mcp: false,
            channel: Some("workflow".to_owned()),
            request_id: None,
            opencode_session_id: None,
            request_metadata: None,
        })
        .await
        .unwrap()
        .approval;

    repo.cancel_run(run.id, Utc::now()).await.unwrap();
    let status: String = sqlx::query_scalar("SELECT status FROM approvals WHERE id = $1")
        .bind(approval.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(status, "rejected");
    let reason: Option<String> = sqlx::query_scalar("SELECT reason FROM approvals WHERE id = $1")
        .bind(approval.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(reason.as_deref(), Some("cancelled"));
}

#[sqlx::test]
async fn reconcile_drives_waiting_approval_after_decision(pool: PgPool) {
    setup(&pool).await;
    let repo = exec_repo(&pool, registry_with(&[]));
    let workflow = create_workflow(&repo, approval_def()).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let waiting = drive(&repo, run.id).await;
    assert_eq!(waiting.status, "waiting_approval");
    let approval_id: Uuid = waiting.checkpoint["waiting"]["approval_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    let approvals = PgApprovalRepository::new(pool.clone(), EventBus::new());
    approvals
        .decide(
            approval_id,
            ishtar_core::ports::ApprovalDecision::ApproveOnce,
            None,
            "user".into(),
        )
        .await
        .unwrap()
        .unwrap();
    let reconciled = repo.reconcile_runs(Utc::now(), 10).await.unwrap();
    assert!(reconciled >= 1);
    let finished = get_run(&repo, run.id).await;
    assert_eq!(finished.status, "succeeded", "{finished:?}");
}

#[allow(dead_code)]
fn _unused(_: NewApproval, _: RepoError, _: DateTime<Utc>) {}

#[sqlx::test]
async fn f1_parent_failed_under_waiting_run_reconciles_approval_expired(pool: PgPool) {
    setup(&pool).await;
    let repo = exec_repo(&pool, registry_with(&[]));
    let workflow = create_workflow(&repo, approval_def()).await;
    let run = repo
        .create_run(workflow.id, None, Utc::now())
        .await
        .unwrap();
    let parent_id = run.task_id.unwrap();
    let waiting = drive(&repo, run.id).await;
    assert_eq!(waiting.status, "waiting_approval");
    let approval_id: Uuid = waiting.checkpoint["waiting"]["approval_id"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();

    // Simulate the API's F1 restart recovery underneath the run:
    // force-expire the pending approval, claim its finalization
    // (discarding side effects), and fail the WAITING_APPROVAL
    // parent task with approval_expired.
    let approvals = PgApprovalRepository::new(pool.clone(), EventBus::new());
    approvals
        .expire_restart(approval_id)
        .await
        .unwrap()
        .unwrap();
    let _ = approvals
        .claim_expired_finalization(approval_id)
        .await
        .unwrap();
    let tasks = ishtar_database::PgTaskRepository::new(pool.clone(), EventBus::new());
    let failed_parent = tasks
        .fail_waiting_approval(
            parent_id,
            json!({"error": {"code": "approval_expired", "message": "restart recovery"}}),
        )
        .await
        .unwrap();
    assert!(failed_parent);

    // The worker-side workflow reconciliation must not leave the
    // run parked in waiting_approval.
    let finished = repo.execute_run(run.id, Utc::now()).await.unwrap();
    assert_eq!(finished.status, "failed", "{finished:?}");
    assert_eq!(finished.error.as_ref().unwrap()["code"], "approval_expired");
    assert_eq!(finished.checkpoint["failed_step"], "ap");
}
