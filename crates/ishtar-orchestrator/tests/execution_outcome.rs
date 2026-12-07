//! Execution outcome test (AGT-04 checkpoint): `run_task` →
//! repository → query execution + tool-call events; artifacts
//! preserved on `ExecutionOutcome`, artifact ids in
//! `task.completed` / `execution.completed`; no fabricated calls.

use std::sync::Arc;

use async_trait::async_trait;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway, ModelSummary,
    NewToolRecord, PromptReceipt, ProviderSummary, Risk, ToolDescriptor, ToolRepository,
};
use ishtar_database::{
    MIGRATOR, PgExecutionRepository, PgTaskRepository, PgToolCallRepository, PgToolRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_orchestrator::{
    EventStoreEventSink, PgExecutionEventSink, PgTaskTransitionPort, PgToolCallSink,
    RunTaskRequest, RunnerDeps, ToolCallSink, run_task,
};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

const SESSION_ID: &str = "ses_outcome";

struct FakeGateway {
    sender: broadcast::Sender<GatewayEvent>,
    script: Vec<GatewayEvent>,
}

impl FakeGateway {
    fn new(script: Vec<GatewayEvent>) -> Arc<Self> {
        let (sender, _) = broadcast::channel(1024);
        Arc::new(Self { sender, script })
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
impl ishtar_core::ports::SkillRepository for NoopSkills {
    async fn list(
        &self,
        _i: bool,
    ) -> Result<Vec<ishtar_core::ports::SkillSummary>, ishtar_core::ports::SkillRepoError> {
        Ok(vec![])
    }
    async fn resolve(
        &self,
        _ids: &[i64],
    ) -> Result<ishtar_core::ports::ResolvedSkills, ishtar_core::ports::SkillRepoError> {
        Ok(Default::default())
    }
    async fn lookup(
        &self,
        _id: i64,
    ) -> Result<ishtar_core::ports::SkillLookup, ishtar_core::ports::SkillRepoError> {
        Ok(ishtar_core::ports::SkillLookup::Missing)
    }
}

#[sqlx::test]
async fn run_task_repository_query_execution_tool_events_artifacts(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let bus = EventBus::new();
    let agent_id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'Do.')")
        .bind(agent_id)
        .execute(&pool)
        .await
        .unwrap();

    let tasks = PgTaskRepository::new(pool.clone(), bus.clone());
    let executions = PgExecutionRepository::new(pool.clone());
    let tool_calls_repo = PgToolCallRepository::new(pool.clone());
    let tools = Arc::new(PgToolRepository::new(pool.clone()));
    tools
        .upsert(NewToolRecord {
            descriptor: ToolDescriptor {
                key: "artifact.create".into(),
                name: "Create artifact".into(),
                description: "x".into(),
                input_schema: json!({"type":"object"}),
                output_schema: json!({"type":"object"}),
                risk: Risk::Low,
                timeout: std::time::Duration::from_secs(5),
            },
            handler: "artifact.create".into(),
            enabled: true,
        })
        .await
        .unwrap();

    let task_id = Uuid::now_v7();
    sqlx::query("INSERT INTO tasks (id, agent_id, objective) VALUES ($1, $2, 'Produce report')")
        .bind(task_id)
        .bind(agent_id)
        .execute(&pool)
        .await
        .unwrap();
    let execution = executions.create_next(task_id).await.unwrap();
    let execution_id = execution.id;

    let artifact_id = Uuid::now_v7();
    let script = vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(GatewayEventKind::TextDelta, json!({"delta": "Done."})),
        ev(
            GatewayEventKind::ToolInputStarted,
            json!({"id":"call_1","name":"artifact.create","input":{"name":"report.md"}}),
        ),
        ev(
            GatewayEventKind::ToolCalled,
            json!({"id":"call_1","name":"artifact.create","input":{"name":"report.md","content":"# R"}}),
        ),
        ev(
            GatewayEventKind::ToolSucceeded,
            json!({"id":"call_1","name":"artifact.create","output":{"artifact_id": artifact_id, "version": 1, "kind": "report", "name": "report.md"}}),
        ),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let gateway = FakeGateway::new(script);

    let event_store = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let persist =
        PgExecutionEventSink::new(EventStoreEventSink::new(event_store), executions.clone());
    let tool_sink = PgToolCallSink::new(
        tool_calls_repo.clone(),
        tools.clone() as Arc<dyn ToolRepository>,
        execution_id,
    );

    let mut agent = ishtar_domain::agent::Agent {
        id: agent_id,
        name: "A".into(),
        description: None,
        role: None,
        instructions: "Do.".into(),
        model_provider: None,
        model_id: None,
        skill_ids: vec![],
        memory_scope: ishtar_domain::agent::MemoryScope::Project,
        permissions: json!({}),
        limits: json!({}),
        status: ishtar_domain::agent::AgentStatus::Active,
        version: 1,
        created_at: chrono::Utc::now(),
        updated_at: chrono::Utc::now(),
    };
    let _ = &mut agent;

    let deps = RunnerDeps {
        gateway: gateway.clone(),
        skills: Arc::new(NoopSkills),
        memory: None,
        retrievals: None,
        transitions: Arc::new(PgTaskTransitionPort::new(tasks.clone())),
        events: Arc::new(persist),
        tool_calls: Arc::new(tool_sink) as Arc<dyn ToolCallSink>,
        approvals: Arc::new(ishtar_orchestrator::NoopSinks),
        signer: None,
    };

    let outcome = run_task(
        &deps,
        RunTaskRequest {
            task_id,
            execution_id,
            agent,
            project_id: None,
            project_context: None,
            objective: "Produce the report".into(),
            success_criteria: json!({}),
            budget: json!({}),
            cancel: None,
        },
    )
    .await;

    assert_eq!(
        outcome.status,
        ishtar_orchestrator::OutcomeStatus::Completed,
        "{outcome:?}"
    );
    // artifacts preserved on ExecutionOutcome
    assert_eq!(outcome.artifacts.len(), 1);
    assert_eq!(outcome.artifacts[0].artifact_id, artifact_id);
    assert_eq!(outcome.opencode_session_id.as_deref(), Some(SESSION_ID));

    // execution row queryable
    let saved_execution = executions.get(execution_id).await.unwrap().unwrap();
    assert_eq!(
        saved_execution.opencode_session_id.as_deref(),
        Some(SESSION_ID)
    );
    // NB: execution.finish is called by the worker; here we check run_task wrote session id + events.
    let calls = tool_calls_repo.list(execution_id).await.unwrap();
    assert_eq!(calls.len(), 1, "merged tool call; no fabricated");
    assert_eq!(calls[0].tool_key, "artifact.create");
    assert_eq!(
        calls[0].status,
        ishtar_domain::task::ToolCallStatus::Succeeded
    );
    assert_eq!(calls[0].risk, "low");
    let result = calls[0].result.clone().unwrap();
    assert_eq!(result["artifact_id"], json!(artifact_id));

    let events = tasks.events_after(task_id, 0, 1000).await.unwrap();
    let types: Vec<&str> = events.iter().map(|e| e.r#type.as_str()).collect();
    for required in [
        "task.status_changed",
        "task.completed",
        "execution.started",
        "execution.completed",
        "tool_call.started",
        "tool_call.completed",
    ] {
        assert!(types.contains(&required), "missing {required}: {types:?}");
    }
    // order ascending
    let mut sorted = events.iter().map(|e| e.seq).collect::<Vec<_>>();
    let mut copy = sorted.clone();
    copy.sort();
    assert_eq!(sorted, copy);
    let _ = &mut sorted;

    let execution_completed = events
        .iter()
        .find(|e| e.r#type == "execution.completed")
        .unwrap();
    let artifact_ids = execution_completed.data["artifacts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let artifact_ids2 = execution_completed.data["artifact_ids"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let combined = [artifact_ids, artifact_ids2].concat();
    assert!(
        combined
            .iter()
            .any(|v| v.as_str() == Some(artifact_id.to_string().as_str())),
        "artifact ids in execution.completed: {execution_completed:?}"
    );
    let task_completed = events
        .iter()
        .find(|e| e.r#type == "task.completed")
        .unwrap();
    let task_artifacts = task_completed.data["detail"]["artifacts"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        task_artifacts
            .iter()
            .any(|v| v.as_str() == Some(artifact_id.to_string().as_str())),
        "artifact ids in task.completed: {task_completed:?}"
    );
    let _ = Mutex::new(());
}
