//! AGT-03 runner tests (plan): retired skill fails before OpenCode;
//! text/tool/permission sequence produces expected statuses; success
//! completes and captures the artifact; gateway failure, cancel, and
//! budget breach behave; unknown events are tolerated.
//!
//! The fake gateway emits its scripted events during `prompt()` —
//! the runner subscribes first, so the broadcast queues them exactly
//! as the live stream would deliver after subscription.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, MemoryError, MemoryItem,
    MemoryPort, MemoryRetrieval, MemoryRetrievalRepository, ModelGateway, ModelSummary,
    NewMemoryRetrieval, PromptReceipt, ProviderSummary, RecallPacket, RecallRequest, RepoError,
    ResolvedSkills, ScopeRef, SkillDetail, SkillLookup, SkillRepoError, SkillRepository,
    SkillSummary,
};
use ishtar_domain::agent::{Agent, AgentConfig, AgentStatus, MemoryScope};
use ishtar_mcp::TokenSigner;
use ishtar_orchestrator::runner::{
    ApprovalRequestRecord, ApprovalRequestSink, ExecutionEventSink, NoopSinks, RunTaskRequest,
    RunnerDeps, TaskPhase, TaskTransitionPort, ToolCallRecord, ToolCallSink, run_task,
};
use ishtar_orchestrator::{ExecutionOutcome, NewExecutionEvent};
use serde_json::{Value, json};
use tokio::sync::{Mutex, broadcast};
use uuid::Uuid;

const SESSION_ID: &str = "ses_exec_1";

// ---------- fakes ----------

struct FakeGateway {
    script: Vec<GatewayEvent>,
    sender: broadcast::Sender<GatewayEvent>,
    calls: Mutex<Vec<String>>,
    prompt_text: Mutex<Option<String>>,
    instructions: Mutex<Vec<InstructionEntry>>,
    interrupts: AtomicUsize,
    prompt_error: bool,
}

impl FakeGateway {
    fn new(script: Vec<GatewayEvent>) -> Arc<Self> {
        let (sender, _) = broadcast::channel(1024);
        Arc::new(Self {
            script,
            sender,
            calls: Mutex::new(Vec::new()),
            prompt_text: Mutex::new(None),
            instructions: Mutex::new(Vec::new()),
            interrupts: AtomicUsize::new(0),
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
    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn create_session(
        &self,
        _request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        self.calls.lock().await.push("create_session".to_owned());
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
        request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        self.calls.lock().await.push("prompt".to_owned());
        *self.prompt_text.lock().await = Some(request.text.clone());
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
        self.interrupts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn messages(&self, _session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        Ok(vec![])
    }
    async fn set_instructions(
        &self,
        _session_id: &str,
        entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        *self.instructions.lock().await = entries;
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

struct FakeMemory {
    packet: Result<RecallPacket, MemoryError>,
    requests: Mutex<Vec<RecallRequest>>,
}

#[async_trait]
impl MemoryPort for FakeMemory {
    async fn recall(&self, request: RecallRequest) -> Result<RecallPacket, MemoryError> {
        self.requests.lock().await.push(request);
        self.packet.clone()
    }
    async fn search(
        &self,
        _scope: ScopeRef,
        _query: &str,
        _limit: u64,
    ) -> Result<Vec<MemoryItem>, MemoryError> {
        Ok(vec![])
    }
    async fn get_fact(
        &self,
        _scope: ScopeRef,
        _id: i64,
    ) -> Result<Option<MemoryItem>, MemoryError> {
        Ok(None)
    }
    async fn list_skills(&self) -> Result<Vec<SkillSummary>, MemoryError> {
        Ok(vec![])
    }
    async fn get_skill(&self, _id: i64) -> Result<Option<SkillDetail>, MemoryError> {
        Ok(None)
    }
}

#[derive(Default)]
struct FakeRetrievals {
    created: Mutex<Vec<NewMemoryRetrieval>>,
}

#[async_trait]
impl MemoryRetrievalRepository for FakeRetrievals {
    async fn create(&self, new: NewMemoryRetrieval) -> Result<MemoryRetrieval, RepoError> {
        self.created.lock().await.push(new.clone());
        Ok(MemoryRetrieval {
            id: Uuid::now_v7(),
            session_id: new.session_id,
            task_id: new.task_id,
            project_id: new.project_id,
            scope: new.scope,
            query: new.query,
            items: new.items,
            tokens: i64::try_from(new.tokens).unwrap_or(i64::MAX),
            degraded: new.degraded,
            created_at: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
        })
    }
    async fn get(&self, _id: Uuid) -> Result<Option<MemoryRetrieval>, RepoError> {
        Ok(None)
    }
    async fn list(
        &self,
        _session_id: Option<Uuid>,
        _task_id: Option<Uuid>,
        _limit: u64,
    ) -> Result<Vec<MemoryRetrieval>, RepoError> {
        Ok(vec![])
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
        // AGT-05: real sinks emit `approval.requested` in their own
        // transaction; runner filters its mapped duplicate.
        self.events.lock().await.push(NewExecutionEvent {
            r#type: "approval.requested".to_owned(),
            aggregate_type: "approval".to_owned(),
            aggregate_id: approval_id,
            data: json!({}),
        });
        Some(approval_id)
    }
}

// ---------- builders ----------

fn summary(id: i64, name: &str, retired: bool) -> SkillSummary {
    SkillSummary {
        id,
        name: name.to_owned(),
        trigger_keys: vec![name.to_owned()],
        version: 1,
        retired,
    }
}

fn agent(skill_ids: Vec<i64>, limits: Value) -> Agent {
    let epoch = DateTime::<Utc>::from_timestamp(0, 0).expect("epoch");
    Agent {
        id: Uuid::now_v7(),
        name: "Analyst".to_owned(),
        description: None,
        role: Some("analyst".to_owned()),
        instructions: "Research carefully.".to_owned(),
        model_provider: Some("opencode".to_owned()),
        model_id: Some("small".to_owned()),
        skill_ids,
        memory_scope: MemoryScope::Project,
        permissions: json!({}),
        limits,
        status: AgentStatus::Active,
        version: 1,
        created_at: epoch,
        updated_at: epoch,
    }
}

struct Harness {
    deps: RunnerDeps,
    gateway: Arc<FakeGateway>,
    recorders: Arc<Recorders>,
}

fn harness(script: Vec<GatewayEvent>) -> Harness {
    let gateway = FakeGateway::new(script);
    let recorders = Arc::new(Recorders::default());
    let deps = RunnerDeps {
        gateway: gateway.clone(),
        skills: Arc::new(FakeSkills {
            catalog: vec![summary(7, "research", false), summary(8, "legacy", true)],
        }),
        memory: None,
        retrievals: None,
        transitions: recorders.clone(),
        events: recorders.clone(),
        tool_calls: recorders.clone(),
        approvals: recorders.clone(),
        signer: Some(TokenSigner::new(b"test-key")),
    };
    Harness {
        deps,
        gateway,
        recorders,
    }
}

fn request(agent: Agent, criteria: Value) -> RunTaskRequest {
    RunTaskRequest {
        task_id: Uuid::now_v7(),
        execution_id: Uuid::now_v7(),
        agent,
        project_id: Some(Uuid::now_v7()),
        project_context: Some("Project context here.".to_owned()),
        objective: "Produce the report".to_owned(),
        success_criteria: criteria,
        budget: json!({}),
        cancel: None,
    }
}

fn type_names(events: &[NewExecutionEvent]) -> Vec<&str> {
    events.iter().map(|e| e.r#type.as_str()).collect()
}

// ---------- tests ----------

#[tokio::test]
async fn retired_skill_fails_before_any_opencode_call() {
    let harness = harness(vec![ev(GatewayEventKind::ExecutionSucceeded, json!({}))]);
    let outcome = run_task(&harness.deps, request(agent(vec![8], json!({})), json!({}))).await;
    assert_eq!(outcome.status.as_str(), "FAILED");
    assert_eq!(outcome.error.unwrap()["code"], "invalid_skill_refs");
    assert!(harness.gateway.calls.lock().await.is_empty());
    assert_eq!(
        *harness.recorders.transitions.lock().await,
        vec![TaskPhase::Planning, TaskPhase::Failed]
    );
}

#[tokio::test]
async fn text_tool_permission_sequence_produces_expected_statuses_and_completes() {
    let artifact_id = Uuid::now_v7();
    let script = vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(GatewayEventKind::TextStarted, json!({"messageID":"msg_a"})),
        ev(
            GatewayEventKind::TextDelta,
            json!({"messageID":"msg_a","delta":"Done: "}),
        ),
        ev(
            GatewayEventKind::ToolInputStarted,
            json!({"id":"call_1","name":"artifact.create","input":{"name":"report.md"}}),
        ),
        ev(
            GatewayEventKind::ToolCalled,
            json!({"id":"call_1","name":"artifact.create","input":{"name":"report.md","content":"# Report"}}),
        ),
        ev(
            GatewayEventKind::ToolSucceeded,
            json!({"id":"call_1","name":"artifact.create","output":{"artifact_id":artifact_id,"version":1,"kind":"report","name":"report.md"}}),
        ),
        ev(
            GatewayEventKind::PermissionAsked,
            json!({"requestID":"per_1","sessionID":SESSION_ID,"permission":"filesystem.write","pattern":"/ws/report.md"}),
        ),
        ev(
            GatewayEventKind::TextDelta,
            json!({"messageID":"msg_a","delta":"complete."}),
        ),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ];
    let harness = harness(script);
    let outcome = run_task(
        &harness.deps,
        request(
            agent(vec![7], json!({})),
            json!({ "required_artifact_kind": "report" }),
        ),
    )
    .await;

    assert_eq!(outcome.status.as_str(), "COMPLETED", "{outcome:?}");
    assert_eq!(outcome.final_summary, "Done: complete.");
    assert_eq!(outcome.artifacts.len(), 1);
    assert_eq!(outcome.artifacts[0].artifact_id, artifact_id);
    assert_eq!(
        *harness.recorders.transitions.lock().await,
        vec![
            TaskPhase::Planning,
            TaskPhase::Ready,
            TaskPhase::Running,
            TaskPhase::WaitingApproval,
            TaskPhase::Validating,
            TaskPhase::Completed,
        ]
    );
    let events = harness.recorders.events.lock().await;
    let names = type_names(&events);
    assert!(names.contains(&"execution.started"));
    assert!(names.contains(&"message.delta"));
    assert_eq!(
        names.iter().filter(|n| **n == "tool_call.started").count(),
        1,
        "started/called deduped: {names:?}"
    );
    assert!(names.contains(&"tool_call.completed"));
    assert!(names.contains(&"approval.requested"));
    assert!(names.contains(&"execution.completed"));

    let approvals = harness.recorders.approvals.lock().await;
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0].request_id.as_deref(), Some("per_1"));
    assert_eq!(approvals[0].action.as_deref(), Some("filesystem.write"));

    // Prompt went to the gateway with compact skills + token; the
    // outcome/events carry neither the token nor prompt text.
    let prompt = harness.gateway.prompt_text.lock().await.clone().unwrap();
    assert!(prompt.contains("SKILLS: 7 - research"));
    assert!(prompt.contains("_execution_token"));
    assert!(!prompt.contains("secret body"));
    let outcome_json = serde_json::to_string(&outcome.final_summary).unwrap()
        + &serde_json::to_string(&events.iter().map(|e| &e.data).collect::<Vec<_>>()).unwrap();
    let token = prompt
        .split("_execution_token with this exact value in the call arguments: ")
        .nth(1)
        .map(|rest| rest.split('.').next().unwrap_or_default().to_owned())
        .unwrap_or_default();
    assert!(!token.is_empty());
    assert!(!outcome_json.contains(&token));
}

#[tokio::test]
async fn gateway_execution_failure_marks_failed_with_error() {
    let harness = harness(vec![
        ev(GatewayEventKind::ExecutionStarted, json!({})),
        ev(
            GatewayEventKind::ExecutionFailed,
            json!({"error":{"message":"provider exploded"}}),
        ),
    ]);
    let outcome = run_task(&harness.deps, request(agent(vec![], json!({})), json!({}))).await;
    assert_eq!(outcome.status.as_str(), "FAILED");
    let error = outcome.error.unwrap();
    assert_eq!(error["code"], "gateway_execution_failed");
    assert!(
        error["message"]
            .as_str()
            .unwrap()
            .contains("provider exploded")
    );
    assert_eq!(
        harness.recorders.transitions.lock().await.last(),
        Some(&TaskPhase::Failed)
    );
}

#[tokio::test]
async fn prompt_gateway_error_marks_failed() {
    let harness = harness(vec![]);
    let (sender, _) = broadcast::channel(1024);
    let gateway = Arc::new(FakeGateway {
        script: vec![],
        sender,
        calls: Mutex::new(Vec::new()),
        prompt_text: Mutex::new(None),
        instructions: Mutex::new(Vec::new()),
        interrupts: AtomicUsize::new(0),
        prompt_error: true,
    });
    let deps = RunnerDeps {
        gateway,
        skills: harness.deps.skills.clone(),
        memory: None,
        retrievals: None,
        transitions: harness.deps.transitions.clone(),
        events: harness.deps.events.clone(),
        tool_calls: harness.deps.tool_calls.clone(),
        approvals: harness.deps.approvals.clone(),
        signer: None,
    };
    let outcome = run_task(&deps, request(agent(vec![], json!({})), json!({}))).await;
    assert_eq!(outcome.status.as_str(), "FAILED");
    assert_eq!(outcome.error.unwrap()["code"], "provider_unavailable");
}

#[tokio::test]
async fn cancel_flag_interrupts_and_marks_cancelled() {
    let harness = harness(vec![ev(GatewayEventKind::ExecutionStarted, json!({}))]);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut req = request(agent(vec![], json!({})), json!({}));
    req.cancel = Some(cancel.clone());
    let gateway = harness.gateway.clone();
    let Harness { deps, .. } = harness;
    let flag = cancel.clone();
    let task = tokio::spawn(async move { run_task(&deps, req).await });
    // Wait until the prompt was accepted, then cancel.
    for _ in 0..100 {
        if gateway.calls.lock().await.iter().any(|c| c == "prompt") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    flag.store(true, Ordering::SeqCst);
    let outcome: ExecutionOutcome = task.await.unwrap();
    assert_eq!(outcome.status.as_str(), "CANCELLED");
    assert!(gateway.interrupts.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn tool_call_budget_breach_interrupts_and_fails() {
    let harness = harness(vec![
        ev(
            GatewayEventKind::ToolInputStarted,
            json!({"id":"call_1","name":"web.search"}),
        ),
        ev(
            GatewayEventKind::ToolCalled,
            json!({"id":"call_1","name":"web.search"}),
        ),
        ev(
            GatewayEventKind::ToolInputStarted,
            json!({"id":"call_2","name":"web.search"}),
        ),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ]);
    let outcome = run_task(
        &harness.deps,
        request(agent(vec![], json!({ "max_tool_calls": 1 })), json!({})),
    )
    .await;
    assert_eq!(outcome.status.as_str(), "FAILED");
    assert_eq!(outcome.error.unwrap()["code"], "budget_exceeded");
    assert!(harness.gateway.interrupts.load(Ordering::SeqCst) >= 1);
}

#[tokio::test]
async fn unknown_events_are_tolerated() {
    let harness = harness(vec![
        ev(
            GatewayEventKind::Unknown("server.connected".to_owned()),
            json!({}),
        ),
        ev(GatewayEventKind::TextDelta, json!({"delta":"ok"})),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ]);
    let outcome = run_task(&harness.deps, request(agent(vec![], json!({})), json!({}))).await;
    assert_eq!(outcome.status.as_str(), "COMPLETED");
}

#[tokio::test]
async fn validation_failure_when_required_artifact_missing() {
    let harness = harness(vec![
        ev(
            GatewayEventKind::TextDelta,
            json!({"delta":"no artifact here"}),
        ),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ]);
    let outcome = run_task(
        &harness.deps,
        request(
            agent(vec![], json!({})),
            json!({ "required_artifact_kind": "report" }),
        ),
    )
    .await;
    assert_eq!(outcome.status.as_str(), "FAILED");
    assert_eq!(outcome.error.unwrap()["code"], "validation_failed");
    assert_eq!(
        *harness.recorders.transitions.lock().await,
        vec![
            TaskPhase::Planning,
            TaskPhase::Ready,
            TaskPhase::Running,
            TaskPhase::Validating,
            TaskPhase::Failed,
        ]
    );
}

#[tokio::test]
async fn memory_recall_is_recorded_and_injected_with_objective_query() {
    let harness = harness(vec![
        ev(GatewayEventKind::TextDelta, json!({"delta":"summary"})),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ]);
    let project = Uuid::now_v7();
    let memory = Arc::new(FakeMemory {
        packet: Ok(RecallPacket {
            items: vec![MemoryItem {
                kind: "fact".to_owned(),
                id: 17,
                text: "the ham is smoked".to_owned(),
                score: 0.9,
                why: "T1".to_owned(),
                tokens: 5,
                scope: format!("project:{project}"),
                ..MemoryItem::default()
            }],
            tokens: 5,
            degraded: false,
            scopes: vec![ScopeRef::Global, ScopeRef::Project(project)],
            warnings: vec![],
        }),
        requests: Mutex::new(Vec::new()),
    });
    let retrievals = Arc::new(FakeRetrievals::default());
    let mut deps = RunnerDeps {
        gateway: harness.deps.gateway.clone(),
        skills: harness.deps.skills.clone(),
        memory: Some(memory.clone()),
        retrievals: Some(retrievals.clone()),
        transitions: harness.deps.transitions.clone(),
        events: harness.deps.events.clone(),
        tool_calls: harness.deps.tool_calls.clone(),
        approvals: harness.deps.approvals.clone(),
        signer: None,
    };
    let _ = &mut deps;
    let mut req = request(agent(vec![], json!({})), json!({}));
    req.project_id = Some(project);
    let outcome = run_task(&deps, req).await;
    assert_eq!(outcome.status.as_str(), "COMPLETED");
    // Query = objective, skills excluded from recall.
    let requests = memory.requests.lock().await;
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].query, "Produce the report");
    assert!(!requests[0].include_skills);
    // Provenance row + memory.retrieved event (counts only).
    let created = retrievals.created.lock().await;
    assert_eq!(created.len(), 1);
    assert!(created[0].task_id.is_some());
    drop(created);
    let events = harness.recorders.events.lock().await;
    let memory_event = events
        .iter()
        .find(|e| e.r#type == "memory.retrieved")
        .unwrap();
    assert_eq!(memory_event.data["count"], 1);
    assert!(!memory_event.data.to_string().contains("smoked"));
    // Injected into the gateway prompt, escaped frame intact.
    let prompt = harness.gateway.prompt_text.lock().await.clone().unwrap();
    assert!(prompt.contains("the ham is smoked"));
    assert!(prompt.contains("<memory>"));
}

#[tokio::test]
async fn required_memory_scope_fails_when_recall_unavailable() {
    let harness = harness(vec![ev(GatewayEventKind::ExecutionSucceeded, json!({}))]);
    let memory = Arc::new(FakeMemory {
        packet: Err(MemoryError::Unavailable("sidecar down".to_owned())),
        requests: Mutex::new(Vec::new()),
    });
    let mut agent = agent(vec![], json!({}));
    agent.memory_scope = MemoryScope::Required;
    let mut config_only = agent.clone();
    config_only.skill_ids = vec![];
    let deps = RunnerDeps {
        gateway: harness.deps.gateway.clone(),
        skills: harness.deps.skills.clone(),
        memory: Some(memory),
        retrievals: None,
        transitions: harness.deps.transitions.clone(),
        events: harness.deps.events.clone(),
        tool_calls: harness.deps.tool_calls.clone(),
        approvals: harness.deps.approvals.clone(),
        signer: None,
    };
    let outcome = run_task(&deps, request(agent, json!({}))).await;
    assert_eq!(outcome.status.as_str(), "FAILED");
    assert_eq!(outcome.error.unwrap()["code"], "memory_unavailable");
    assert!(harness.gateway.calls.lock().await.is_empty());
}

// Compile-time guard: the noop bundle satisfies every sink port.
#[allow(dead_code)]
fn _noop_satisfies_ports() {
    let _: Arc<dyn TaskTransitionPort> = Arc::new(NoopSinks);
    let _: Arc<dyn ExecutionEventSink> = Arc::new(NoopSinks);
    let _: Arc<dyn ToolCallSink> = Arc::new(NoopSinks);
    let _: Arc<dyn ApprovalRequestSink> = Arc::new(NoopSinks);
    let _ = AgentConfig::default();
}
// ---------- AGT-04 fail() robustness ----------

struct FailingTransitions {
    error: ishtar_domain::task::TaskError,
}

#[async_trait]
impl TaskTransitionPort for FailingTransitions {
    async fn transition(
        &self,
        _task_id: Uuid,
        to: TaskPhase,
        _detail: Value,
    ) -> Result<(), ishtar_domain::task::TaskError> {
        if to == TaskPhase::Failed || to == TaskPhase::Cancelled {
            Err(self.error.clone())
        } else {
            Ok(())
        }
    }
}

fn disabled_agent() -> Agent {
    let mut agent = agent(vec![], json!({}));
    agent.status = AgentStatus::Disabled;
    agent
}

fn cancelled_invalid_transition(to: TaskPhase) -> ishtar_domain::task::TaskError {
    ishtar_domain::task::TaskError::InvalidTransition(ishtar_domain::task::InvalidTransition {
        from: ishtar_domain::task::TaskStatus::Cancelled,
        to: to.task_status(),
    })
}

#[tokio::test]
async fn fail_tolerates_already_cancelled_noop() {
    let harness = harness(vec![]);
    let deps = RunnerDeps {
        transitions: Arc::new(FailingTransitions {
            error: cancelled_invalid_transition(TaskPhase::Failed),
        }),
        ..harness.deps
    };
    let outcome = run_task(&deps, request(disabled_agent(), json!({}))).await;
    let err_text = format!("{:?}", outcome.error);
    assert!(!err_text.contains("persistence_error"), "{err_text}");
}

#[tokio::test]
async fn fail_does_not_hide_repository_errors() {
    let harness = harness(vec![]);
    let deps = RunnerDeps {
        transitions: Arc::new(FailingTransitions {
            error: ishtar_domain::task::TaskError::Database("boom repository".to_owned()),
        }),
        ..harness.deps
    };
    let outcome = run_task(&deps, request(disabled_agent(), json!({}))).await;
    let err_text = serde_json::to_string(&outcome.error).unwrap();
    assert!(err_text.contains("boom repository"), "{err_text}");
    assert!(err_text.contains("persistence_error"), "{err_text}");
    assert!(
        err_text.contains("agent_not_active"),
        "original error kept: {err_text}"
    );
}

#[tokio::test]
async fn cancelled_terminal_on_already_cancelled_is_noop() {
    let harness = harness(vec![ev(GatewayEventKind::ExecutionStarted, json!({}))]);
    let deps = RunnerDeps {
        transitions: Arc::new(FailingTransitions {
            error: cancelled_invalid_transition(TaskPhase::Cancelled),
        }),
        ..harness.deps
    };
    let mut req = request(agent(vec![], json!({})), json!({}));
    req.cancel = Some(Arc::new(AtomicBool::new(true)));
    let outcome = run_task(&deps, req).await;
    assert_eq!(
        outcome.status,
        ishtar_orchestrator::OutcomeStatus::Cancelled
    );
    let err_text = serde_json::to_string(&outcome.error).unwrap();
    assert!(!err_text.contains("persistence_error"), "{err_text}");
}

// ---------- AGT-04 claimed-start entry point ----------

#[tokio::test]
async fn claimed_planning_skips_planning_and_runs_ready_running() {
    let harness = harness(vec![
        ev(GatewayEventKind::TextDelta, json!({"delta": "ok"})),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ]);
    let recorder = harness.recorders.clone();
    let outcome = ishtar_orchestrator::run_claimed_task(
        &harness.deps,
        request(agent(vec![], json!({})), json!({})),
        ishtar_orchestrator::ClaimedStart::Planning,
    )
    .await;
    assert_eq!(
        outcome.status,
        ishtar_orchestrator::OutcomeStatus::Completed,
        "{outcome:?}"
    );
    let transitions = recorder.transitions.lock().await.clone();
    assert!(
        !transitions.contains(&TaskPhase::Planning),
        "claimed PLANNING must not re-transition PLANNING: {transitions:?}"
    );
    // no CREATED->...; first applied transitions are READY + RUNNING
    assert!(transitions.contains(&TaskPhase::Ready));
    assert!(transitions.contains(&TaskPhase::Running));
    assert!(!transitions.contains(&TaskPhase::Cancelled));
}

#[tokio::test]
async fn claimed_running_retry_skips_ready_running_and_not_ready_planning() {
    let harness = harness(vec![
        ev(GatewayEventKind::TextDelta, json!({"delta": "ok"})),
        ev(GatewayEventKind::ExecutionSucceeded, json!({})),
    ]);
    let recorder = harness.recorders.clone();
    let outcome = ishtar_orchestrator::run_claimed_task(
        &harness.deps,
        request(agent(vec![], json!({})), json!({})),
        ishtar_orchestrator::ClaimedStart::Running,
    )
    .await;
    assert_eq!(
        outcome.status,
        ishtar_orchestrator::OutcomeStatus::Completed,
        "{outcome:?}"
    );
    let transitions = recorder.transitions.lock().await.clone();
    assert!(
        !transitions.contains(&TaskPhase::Planning),
        "{transitions:?}"
    );
    assert!(!transitions.contains(&TaskPhase::Ready), "{transitions:?}");
    // `READY->READY` never; `READY->RUNNING` already applied by claim.
    // The runner's first applied transition is VALIDATING.
    assert_eq!(
        transitions.first(),
        Some(&TaskPhase::Validating),
        "{transitions:?}"
    );
    assert!(transitions.contains(&TaskPhase::Completed));
}

#[tokio::test]
async fn claimed_preflight_failure_from_planning_or_running_fails() {
    // claimed planning preflight
    let harness1 = harness(vec![]);
    let rec1 = harness1.recorders.clone();
    let outcome = ishtar_orchestrator::run_claimed_task(
        &harness1.deps,
        request(disabled_agent(), json!({})),
        ishtar_orchestrator::ClaimedStart::Planning,
    )
    .await;
    assert_eq!(outcome.status, ishtar_orchestrator::OutcomeStatus::Failed);
    assert!(rec1.transitions.lock().await.contains(&TaskPhase::Failed));
    assert!(
        !rec1
            .transitions
            .lock()
            .await
            .contains(&TaskPhase::Cancelled)
    );

    // claimed running preflight
    let harness2 = harness(vec![]);
    let rec2 = harness2.recorders.clone();
    let outcome = ishtar_orchestrator::run_claimed_task(
        &harness2.deps,
        request(disabled_agent(), json!({})),
        ishtar_orchestrator::ClaimedStart::Running,
    )
    .await;
    assert_eq!(outcome.status, ishtar_orchestrator::OutcomeStatus::Failed);
    assert!(rec2.transitions.lock().await.contains(&TaskPhase::Failed));
}

#[tokio::test]
async fn claimed_cancellation_short_circuits() {
    let harness = harness(vec![ev(GatewayEventKind::ExecutionSucceeded, json!({}))]);
    let rec = harness.recorders.clone();
    let mut req = request(agent(vec![], json!({})), json!({}));
    req.cancel = Some(Arc::new(AtomicBool::new(true)));
    let outcome = ishtar_orchestrator::run_claimed_task(
        &harness.deps,
        req,
        ishtar_orchestrator::ClaimedStart::Planning,
    )
    .await;
    assert_eq!(
        outcome.status,
        ishtar_orchestrator::OutcomeStatus::Cancelled
    );
    let transitions = rec.transitions.lock().await.clone();
    assert_eq!(transitions, vec![TaskPhase::Cancelled], "{transitions:?}");
}
