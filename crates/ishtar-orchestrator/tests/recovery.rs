//! AUT-06 duplicate-event replay tests: after a gateway reconnect
//! the same OpenCode events may be redelivered. The runner must
//! ignore redeliveries — by gateway event id when present, else by
//! message/part key — so summaries, artifacts, tool calls, and
//! emitted events are not duplicated. Events carrying no ids at all
//! keep the legacy behaviour (never silently dropped).

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, ModelGateway, PromptReceipt,
    ProviderSummary, ResolvedSkills, SkillLookup, SkillRepoError, SkillRepository, SkillSummary,
};
use ishtar_domain::agent::{Agent, AgentStatus, MemoryScope};
use ishtar_mcp::TokenSigner;
use ishtar_orchestrator::NewExecutionEvent;
use ishtar_orchestrator::runner::{
    ApprovalRequestRecord, ApprovalRequestSink, ExecutionEventSink, RunTaskRequest, RunnerDeps,
    TaskPhase, TaskTransitionPort, ToolCallRecord, ToolCallSink, run_task,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

const SESSION_ID: &str = "ses_recovery_1";

struct FakeGateway {
    script: Vec<GatewayEvent>,
    sender: broadcast::Sender<GatewayEvent>,
    prompt_error: bool,
}

impl FakeGateway {
    fn new(script: Vec<GatewayEvent>) -> Arc<Self> {
        let (sender, _) = broadcast::channel(1024);
        Arc::new(Self {
            script,
            sender,
            prompt_error: false,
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

fn evd(event_id: &str, kind: GatewayEventKind, payload: Value) -> GatewayEvent {
    GatewayEvent {
        event_id: Some(event_id.to_owned()),
        session_id: Some(SESSION_ID.to_owned()),
        kind,
        payload,
    }
}

#[async_trait]
impl ModelGateway for FakeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Ok(GatewayHealth {
            version: "test".to_owned(),
            urls: vec![],
        })
    }
    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn list_models(&self) -> Result<Vec<ishtar_core::ports::ModelSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn create_session(
        &self,
        _request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        Ok(GatewaySession {
            id: SESSION_ID.to_owned(),
            title: None,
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
        if self.prompt_error {
            return Err(GatewayError::Unavailable("down".to_owned()));
        }
        for event in &self.script {
            let _ = self.sender.send(event.clone());
        }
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
        Ok(vec![])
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

#[derive(Default)]
struct FakeSkills {
    catalog: Vec<SkillSummary>,
}

#[async_trait]
impl SkillRepository for FakeSkills {
    async fn list(&self, include_retired: bool) -> Result<Vec<SkillSummary>, SkillRepoError> {
        Ok(self
            .catalog
            .iter()
            .filter(|s| include_retired || !s.retired)
            .cloned()
            .collect())
    }
    async fn resolve(&self, ids: &[i64]) -> Result<ResolvedSkills, SkillRepoError> {
        let mut resolved = ResolvedSkills::default();
        for id in ids {
            match self.catalog.iter().find(|s| s.id == *id) {
                None => resolved.missing.push(*id),
                Some(summary) if summary.retired => resolved.retired.push(*id),
                Some(summary) => resolved.found.push(summary.clone()),
            }
        }
        Ok(resolved)
    }
    async fn lookup(&self, _id: i64) -> Result<SkillLookup, SkillRepoError> {
        Ok(SkillLookup::Missing)
    }
}

#[derive(Default)]
struct Recorders {
    transitions: Mutex<Vec<TaskPhase>>,
    events: Mutex<Vec<NewExecutionEvent>>,
    tool_calls: Mutex<Vec<ToolCallRecord>>,
    approvals: Mutex<Vec<ApprovalRequestRecord>>,
}

#[async_trait]
impl TaskTransitionPort for Recorders {
    async fn transition(
        &self,
        _task_id: Uuid,
        to: TaskPhase,
        _detail: Value,
    ) -> Result<(), ishtar_domain::task::TaskError> {
        self.transitions.lock().await.push(to);
        Ok(())
    }
}

#[async_trait]
impl ExecutionEventSink for Recorders {
    async fn emit(&self, event: NewExecutionEvent) {
        self.events.lock().await.push(event);
    }
}

#[async_trait]
impl ToolCallSink for Recorders {
    async fn record(&self, call: ToolCallRecord) {
        self.tool_calls.lock().await.push(call);
    }
}

#[async_trait]
impl ApprovalRequestSink for Recorders {
    async fn permission_asked(&self, request: ApprovalRequestRecord) -> Option<Uuid> {
        let approval_id = Uuid::now_v7();
        self.approvals.lock().await.push(request);
        self.events.lock().await.push(NewExecutionEvent {
            r#type: "approval.requested".to_owned(),
            aggregate_type: "approval".to_owned(),
            aggregate_id: approval_id,
            data: json!({}),
        });
        Some(approval_id)
    }
}

struct Harness {
    deps: RunnerDeps,
    recorders: Arc<Recorders>,
}

fn harness(script: Vec<GatewayEvent>) -> Harness {
    let gateway = FakeGateway::new(script);
    let recorders = Arc::new(Recorders::default());
    let deps = RunnerDeps {
        gateway: gateway.clone(),
        skills: Arc::new(FakeSkills::default()),
        memory: None,
        retrievals: None,
        transitions: recorders.clone(),
        events: recorders.clone(),
        tool_calls: recorders.clone(),
        approvals: recorders.clone(),
        signer: Some(TokenSigner::new(b"test-key")),
    };
    Harness { deps, recorders }
}

fn agent() -> Agent {
    let epoch = DateTime::<Utc>::from_timestamp(0, 0).expect("epoch");
    Agent {
        id: Uuid::now_v7(),
        name: "Analyst".to_owned(),
        description: None,
        role: Some("analyst".to_owned()),
        instructions: "Research carefully.".to_owned(),
        model_provider: Some("opencode".to_owned()),
        model_id: Some("small".to_owned()),
        skill_ids: vec![],
        memory_scope: MemoryScope::Project,
        permissions: json!({}),
        limits: json!({}),
        status: AgentStatus::Active,
        version: 1,
        created_at: epoch,
        updated_at: epoch,
    }
}

fn request(criteria: Value) -> RunTaskRequest {
    RunTaskRequest {
        task_id: Uuid::now_v7(),
        execution_id: Uuid::now_v7(),
        agent: agent(),
        project_id: None,
        project_context: None,
        objective: "Produce the report".to_owned(),
        success_criteria: criteria,
        budget: json!({}),
        cancel: None,
    }
}

fn event_count(events: &[NewExecutionEvent], r#type: &str) -> usize {
    events.iter().filter(|e| e.r#type == r#type).count()
}

/// Full reconnect replay: every event redelivered with its original
/// gateway event id, plus a second replay whose events carry no id
/// at all but the same message/part keys. Nothing may duplicate.
/// (Events carrying a nonempty id are trusted by id alone — see
/// `distinct_event_ids_trust_repeated_identical_deltas`.)
#[tokio::test]
async fn reconnect_replay_by_event_id_and_id_less_message_part_keys_is_ignored() {
    let artifact_id = Uuid::now_v7();
    let started = json!({"messageID": "msg_1", "partID": "part_1"});
    let delta_hel = json!({"messageID": "msg_1", "partID": "part_1", "delta": "Hel"});
    let delta_lo = json!({"messageID": "msg_1", "partID": "part_1", "delta": "lo"});
    let ended = json!({"messageID": "msg_1", "partID": "part_1", "text": "Hello"});
    let tool_out = json!({
        "toolCallID": "call_1", "name": "artifact.create",
        "output": {"artifact_id": artifact_id, "version": 1, "kind": "report", "name": "report.md"},
    });
    let script = vec![
        evd("e1", GatewayEventKind::ExecutionStarted, json!({})),
        evd("e2", GatewayEventKind::TextStarted, started.clone()),
        evd("e3", GatewayEventKind::TextDelta, delta_hel.clone()),
        evd("e4", GatewayEventKind::TextDelta, delta_lo.clone()),
        // Reconnect replay #1: identical event ids.
        evd("e2", GatewayEventKind::TextStarted, started.clone()),
        evd("e3", GatewayEventKind::TextDelta, delta_hel.clone()),
        evd("e4", GatewayEventKind::TextDelta, delta_lo.clone()),
        evd("e5", GatewayEventKind::TextEnded, ended.clone()),
        evd("e5", GatewayEventKind::TextEnded, ended.clone()),
        // Reconnect replay #2: no event ids, same message/part keys.
        ev(GatewayEventKind::TextStarted, started.clone()),
        ev(GatewayEventKind::TextDelta, delta_hel),
        ev(GatewayEventKind::TextDelta, delta_lo),
        evd(
            "e6",
            GatewayEventKind::ToolInputStarted,
            json!({"toolCallID": "call_1", "name": "artifact.create", "input": {"name": "report.md"}}),
        ),
        evd(
            "e7",
            GatewayEventKind::ToolCalled,
            json!({"toolCallID": "call_1", "name": "artifact.create", "input": {"name": "report.md", "content": "# Report"}}),
        ),
        evd("e8", GatewayEventKind::ToolSucceeded, tool_out.clone()),
        evd("e8", GatewayEventKind::ToolSucceeded, tool_out),
        evd("e9", GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let harness = harness(script);
    let outcome = run_task(
        &harness.deps,
        request(json!({"required_artifact_kind": "report"})),
    )
    .await;

    assert_eq!(outcome.status.as_str(), "COMPLETED", "{outcome:?}");
    assert_eq!(
        outcome.final_summary, "Hello",
        "deltas applied exactly once"
    );
    assert_eq!(outcome.artifacts.len(), 1, "artifact captured exactly once");
    assert_eq!(outcome.artifacts[0].artifact_id, artifact_id);

    let events = harness.recorders.events.lock().await;
    assert_eq!(event_count(&events, "execution.started"), 1);
    assert_eq!(event_count(&events, "message.started"), 1);
    assert_eq!(event_count(&events, "message.delta"), 2);
    assert_eq!(event_count(&events, "message.completed"), 1);
    assert_eq!(event_count(&events, "tool_call.started"), 1);
    assert_eq!(event_count(&events, "tool_call.completed"), 1);
    assert_eq!(event_count(&events, "execution.completed"), 1);

    let tool_calls = harness.recorders.tool_calls.lock().await;
    let completed = tool_calls
        .iter()
        .filter(|c| c.status == "completed" && c.tool_call_id.as_deref() == Some("call_1"))
        .count();
    assert_eq!(completed, 1, "duplicate tool success not recorded twice");
}

/// I-2: a nonempty gateway event id is trusted. Repeated identical
/// deltas carrying a part id but *distinct* event ids are legitimate
/// repeated chunks, not replay — message/part dedupe must not drop
/// them (it applies only to id-less events).
#[tokio::test]
async fn distinct_event_ids_trust_repeated_identical_deltas() {
    let delta = json!({"messageID": "msg_1", "partID": "part_1", "delta": "ha"});
    let script = vec![
        evd("d0", GatewayEventKind::ExecutionStarted, json!({})),
        evd(
            "d1",
            GatewayEventKind::TextStarted,
            json!({"messageID": "msg_1", "partID": "part_1"}),
        ),
        evd("d2", GatewayEventKind::TextDelta, delta.clone()),
        evd("d3", GatewayEventKind::TextDelta, delta.clone()),
        evd("d4", GatewayEventKind::TextDelta, delta),
        evd("d5", GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let harness = harness(script);
    let outcome = run_task(&harness.deps, request(json!({}))).await;
    assert_eq!(outcome.status.as_str(), "COMPLETED", "{outcome:?}");
    assert_eq!(
        outcome.final_summary, "hahaha",
        "each distinctly-ided delta applied"
    );
    let events = harness.recorders.events.lock().await;
    assert_eq!(event_count(&events, "message.delta"), 3);
}

/// Replay dedupe by message/part keys alone (no gateway event ids).
#[tokio::test]
async fn replay_without_event_ids_dedupes_by_message_part_keys() {
    let script = vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(
            GatewayEventKind::TextStarted,
            json!({"messageID": "m1", "partID": "p1"}),
        ),
        ev(
            GatewayEventKind::TextDelta,
            json!({"messageID": "m1", "partID": "p1", "delta": "A"}),
        ),
        ev(
            GatewayEventKind::TextDelta,
            json!({"messageID": "m1", "partID": "p1", "delta": "B"}),
        ),
        // Redelivery with the same keys.
        ev(
            GatewayEventKind::TextStarted,
            json!({"messageID": "m1", "partID": "p1"}),
        ),
        ev(
            GatewayEventKind::TextDelta,
            json!({"messageID": "m1", "partID": "p1", "delta": "A"}),
        ),
        ev(
            GatewayEventKind::TextDelta,
            json!({"messageID": "m1", "partID": "p1", "delta": "B"}),
        ),
        ev(
            GatewayEventKind::TextEnded,
            json!({"messageID": "m1", "partID": "p1", "text": "AB"}),
        ),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let harness = harness(script);
    let outcome = run_task(&harness.deps, request(json!({}))).await;
    assert_eq!(outcome.status.as_str(), "COMPLETED", "{outcome:?}");
    assert_eq!(outcome.final_summary, "AB");
    let events = harness.recorders.events.lock().await;
    assert_eq!(event_count(&events, "message.delta"), 2);
    assert_eq!(event_count(&events, "message.started"), 1);
}

/// Events with no event id and no message/part keys are never
/// dropped: repeated identical deltas without identity keys still
/// accumulate (legacy behaviour preserved).
#[tokio::test]
async fn id_less_events_are_not_deduped() {
    let script = vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(GatewayEventKind::TextDelta, json!({"delta": "ha"})),
        ev(GatewayEventKind::TextDelta, json!({"delta": "ha"})),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let harness = harness(script);
    let outcome = run_task(&harness.deps, request(json!({}))).await;
    assert_eq!(outcome.status.as_str(), "COMPLETED", "{outcome:?}");
    assert_eq!(outcome.final_summary, "haha");
}
