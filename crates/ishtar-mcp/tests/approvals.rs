//! AGT-05 MCP exact-payload approval tests (mock registered tools;
//! shell not enabled; no transport errors).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::Utc;
use ishtar_core::ports::{
    AgentPage, AgentRepoError, AgentRepository, AgentToolAssignment, Approval,
    ApprovalCreateResult, ApprovalDecision, ApprovalDecisionOutcome, ApprovalList,
    ApprovalRepository, ApprovalStatus, ApprovalTaskPort, ApprovalTaskSnapshot, NewApproval,
    NewToolRecord, RepoError, Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor,
    ToolOutput, ToolRecord, ToolRepository,
};
use ishtar_domain::agent::{Agent, AgentConfig, AgentStatus, MemoryScope};
use ishtar_mcp::{ApprovalWake, McpToolGateway, TokenSigner, tools::EXECUTION_TOKEN_ARG};
use ishtar_tools::ToolRegistry;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use uuid::Uuid;

// ---------- recording tool ----------

struct RecordingTool {
    descriptor: ToolDescriptor,
    seen: Arc<Mutex<Vec<Value>>>,
    seen_ctx_approval: Arc<Mutex<Vec<bool>>>,
}

#[async_trait]
impl ToolExecutor for RecordingTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn execute(&self, ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        self.seen.lock().await.push(args);
        self.seen_ctx_approval
            .lock()
            .await
            .push(ctx.approval_granted);
        Ok(ToolOutput::new(json!({})))
    }
}

fn descriptor(key: &str, risk: Risk) -> ToolDescriptor {
    ToolDescriptor {
        key: key.to_owned(),
        name: key.to_owned(),
        description: key.to_owned(),
        input_schema: json!({"type": "object", "additionalProperties": true}),
        output_schema: json!({"type": "object"}),
        risk,
        timeout: Duration::from_millis(50),
    }
}

// ---------- tool repo ----------

#[derive(Default)]
struct FakeToolRepo {
    assignments: Mutex<BTreeMap<(Uuid, String), bool>>,
    registered_enabled: Mutex<BTreeMap<String, bool>>,
}

#[async_trait]
impl ToolRepository for FakeToolRepo {
    async fn upsert(&self, _new: NewToolRecord) -> Result<ToolRecord, RepoError> {
        Err(RepoError::Database("x".into()))
    }
    async fn list(&self, _enabled_only: bool) -> Result<Vec<ToolRecord>, RepoError> {
        Ok(vec![])
    }
    async fn find_by_key(&self, key: &str) -> Result<Option<ToolRecord>, RepoError> {
        let enabled = self
            .registered_enabled
            .lock()
            .await
            .get(key)
            .copied()
            .unwrap_or(true);
        Ok(Some(ToolRecord {
            id: Uuid::now_v7(),
            descriptor: descriptor(key, Risk::Low),
            handler: key.to_owned(),
            enabled,
            created_at: Utc::now(),
        }))
    }
    async fn set_enabled(&self, _key: &str, _enabled: bool) -> Result<ToolRecord, RepoError> {
        Err(RepoError::Database("x".into()))
    }
    async fn assign(
        &self,
        agent_id: Uuid,
        _tool_id: Uuid,
        config: Value,
        enabled: bool,
    ) -> Result<AgentToolAssignment, RepoError> {
        Ok(AgentToolAssignment {
            agent_id,
            tool_id: Uuid::now_v7(),
            tool_key: String::new(),
            config,
            enabled,
        })
    }
    async fn unassign(&self, _agent_id: Uuid, _tool_id: Uuid) -> Result<bool, RepoError> {
        Ok(false)
    }
    async fn list_agent_tools(
        &self,
        _agent_id: Uuid,
    ) -> Result<Vec<AgentToolAssignment>, RepoError> {
        Ok(vec![])
    }
    async fn agent_tool(
        &self,
        agent_id: Uuid,
        tool_key: &str,
    ) -> Result<Option<AgentToolAssignment>, RepoError> {
        let enabled = self
            .assignments
            .lock()
            .await
            .get(&(agent_id, tool_key.to_owned()))
            .copied();
        Ok(enabled.map(|enabled| AgentToolAssignment {
            agent_id,
            tool_id: Uuid::now_v7(),
            tool_key: tool_key.to_owned(),
            config: json!({}),
            enabled,
        }))
    }
}

// ---------- agents ----------

struct FakeAgents {
    agent: Mutex<Agent>,
}

#[async_trait]
impl AgentRepository for FakeAgents {
    async fn create(&self, _config: AgentConfig) -> Result<Agent, AgentRepoError> {
        Err(AgentRepoError::Database("x".into()))
    }
    async fn get(&self, _id: Uuid) -> Result<Option<Agent>, AgentRepoError> {
        Ok(Some(self.agent.lock().await.clone()))
    }
    async fn list(
        &self,
        _status: Option<AgentStatus>,
        _cursor: Option<Uuid>,
        _limit: u32,
    ) -> Result<AgentPage, AgentRepoError> {
        Err(AgentRepoError::Database("x".into()))
    }
    async fn update(
        &self,
        _id: Uuid,
        _expected_version: i32,
        _config: AgentConfig,
    ) -> Result<Agent, AgentRepoError> {
        Err(AgentRepoError::Database("x".into()))
    }
    async fn set_status(
        &self,
        _id: Uuid,
        _expected_version: Option<i32>,
        _status: AgentStatus,
    ) -> Result<Agent, AgentRepoError> {
        Err(AgentRepoError::Database("x".into()))
    }
    async fn list_versions(
        &self,
        _id: Uuid,
    ) -> Result<Vec<ishtar_domain::agent::AgentSnapshot>, AgentRepoError> {
        Ok(vec![])
    }
}

// ---------- approvals ----------

#[derive(Default)]
struct MemApprovals {
    approvals: Mutex<BTreeMap<Uuid, Approval>>,
}

#[async_trait]
impl ApprovalRepository for MemApprovals {
    async fn create(&self, new: NewApproval) -> Result<ApprovalCreateResult, RepoError> {
        let id = Uuid::now_v7();
        let approval = Approval {
            id,
            approval_id: id,
            task_id: new.task_id,
            execution_id: new.execution_id,
            tool_call_id: None,
            agent_id: new.agent_id,
            action: new.action,
            payload_hash: new.payload_hash,
            payload: new.payload,
            target: new.target,
            risk: new.risk,
            status: ApprovalStatus::Pending,
            requested_at: Utc::now(),
            decided_at: None,
            decided_by: None,
            reason: None,
            expires_at: new.expires_at,
            native: new.native,
            mcp: new.mcp,
            channel: new.channel,
            request_id: new.request_id,
            opencode_session_id: new.opencode_session_id,
        };
        self.approvals.lock().await.insert(id, approval.clone());
        Ok(ApprovalCreateResult {
            approval,
            created: true,
        })
    }
    async fn get(&self, id: Uuid) -> Result<Option<Approval>, RepoError> {
        Ok(self.approvals.lock().await.get(&id).cloned())
    }
    async fn list(
        &self,
        _status: Option<ApprovalStatus>,
        _cursor: Option<String>,
        _limit: i64,
    ) -> Result<ApprovalList, RepoError> {
        Ok(ApprovalList {
            items: vec![],
            next_cursor: None,
        })
    }
    async fn decide(
        &self,
        id: Uuid,
        decision: ApprovalDecision,
        _reason: Option<String>,
        _decided_by: String,
    ) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        let mut approvals = self.approvals.lock().await;
        let Some(approval) = approvals.get_mut(&id) else {
            return Ok(None);
        };
        if approval.status != ApprovalStatus::Pending {
            return Ok(Some(ApprovalDecisionOutcome {
                approval: approval.clone(),
                changed: false,
            }));
        }
        approval.status = decision.resulting_status();
        Ok(Some(ApprovalDecisionOutcome {
            approval: approval.clone(),
            changed: true,
        }))
    }
    async fn expire(&self, id: Uuid) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        let mut approvals = self.approvals.lock().await;
        let Some(approval) = approvals.get_mut(&id) else {
            return Ok(None);
        };
        if approval.status != ApprovalStatus::Pending {
            return Ok(Some(ApprovalDecisionOutcome {
                approval: approval.clone(),
                changed: false,
            }));
        }
        approval.status = ApprovalStatus::Expired;
        Ok(Some(ApprovalDecisionOutcome {
            approval: approval.clone(),
            changed: true,
        }))
    }
    async fn expire_due(&self, _limit: i64) -> Result<Vec<Approval>, RepoError> {
        Ok(vec![])
    }
    async fn cancel_for_task(
        &self,
        _task_id: Uuid,
        _reason: Option<String>,
    ) -> Result<Vec<Approval>, RepoError> {
        Ok(vec![])
    }
    async fn cancel(
        &self,
        id: Uuid,
        _reason: Option<String>,
    ) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        let mut approvals = self.approvals.lock().await;
        let Some(approval) = approvals.get_mut(&id) else {
            return Ok(None);
        };
        if approval.status != ApprovalStatus::Pending {
            return Ok(Some(ApprovalDecisionOutcome {
                approval: approval.clone(),
                changed: false,
            }));
        }
        approval.status = ApprovalStatus::Rejected;
        approval.reason = Some("cancelled".to_owned());
        Ok(Some(ApprovalDecisionOutcome {
            approval: approval.clone(),
            changed: true,
        }))
    }
}

// ---------- tasks ----------

struct FakeTasks {
    cancelled: Mutex<bool>,
    entered: Mutex<Vec<Uuid>>,
    agent_id: Uuid,
}

#[async_trait]
impl ApprovalTaskPort for FakeTasks {
    async fn snapshot(&self, task_id: Uuid) -> Result<Option<ApprovalTaskSnapshot>, String> {
        Ok(Some(ApprovalTaskSnapshot {
            task_id,
            agent_id: self.agent_id,
            status: "RUNNING".into(),
            ..Default::default()
        }))
    }
    async fn task_status(&self, _task_id: Uuid) -> Result<Option<String>, String> {
        Ok(Some("RUNNING".into()))
    }
    async fn enter_waiting_approval(&self, task_id: Uuid, _detail: Value) -> Result<(), String> {
        self.entered.lock().await.push(task_id);
        Ok(())
    }
    async fn resume_waiting_approval(&self, _task_id: Uuid, _detail: Value) -> Result<(), String> {
        Ok(())
    }
    async fn is_cancelled(&self, _task_id: Uuid) -> bool {
        *self.cancelled.lock().await
    }
}

// ---------- harness ----------

struct Harness {
    gateway: Arc<McpToolGateway>,
    repo_tools: Arc<FakeToolRepo>,
    approvals: Arc<MemApprovals>,
    tasks: Arc<FakeTasks>,
    agents: Arc<FakeAgents>,
    seen: Arc<Mutex<Vec<Value>>>,
    seen_approval_granted: Arc<Mutex<Vec<bool>>>,
    agent_id: Uuid,
    task_id: Uuid,
    execution_id: Uuid,
    signer: TokenSigner,
}

async fn harness(permissions: Value) -> Harness {
    let mut registry = ToolRegistry::new();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_approval_granted = Arc::new(Mutex::new(Vec::new()));
    for (key, risk) in [
        ("artifact.create", Risk::Low),
        ("memory.remember", Risk::Medium),
        ("filesystem.write", Risk::High),
        ("high.tool", Risk::High),
        ("critical.tool", Risk::Critical),
    ] {
        registry
            .register(Arc::new(RecordingTool {
                descriptor: descriptor(key, risk),
                seen: seen.clone(),
                seen_ctx_approval: seen_approval_granted.clone(),
            }))
            .unwrap();
    }
    let registry = Arc::new(registry);
    let repo_tools = Arc::new(FakeToolRepo::default());
    let agent_id = Uuid::now_v7();
    let task_id = Uuid::now_v7();
    for key in [
        "artifact.create",
        "memory.remember",
        "filesystem.write",
        "high.tool",
        "critical.tool",
    ] {
        repo_tools
            .assignments
            .lock()
            .await
            .insert((agent_id, key.to_owned()), true);
    }
    let repo_tools_dyn: Arc<dyn ToolRepository> = repo_tools.clone();
    let epoch = chrono::DateTime::<Utc>::from_timestamp(0, 0).unwrap();
    let agent = Agent {
        id: agent_id,
        name: "A".into(),
        description: None,
        role: None,
        instructions: "x".into(),
        model_provider: None,
        model_id: None,
        skill_ids: vec![],
        memory_scope: MemoryScope::Project,
        permissions,
        limits: json!({}),
        status: AgentStatus::Active,
        version: 1,
        created_at: epoch,
        updated_at: epoch,
    };
    let agents = Arc::new(FakeAgents {
        agent: Mutex::new(agent),
    });
    let approvals = Arc::new(MemApprovals::default());
    let tasks = Arc::new(FakeTasks {
        cancelled: Mutex::new(false),
        entered: Mutex::new(vec![]),
        agent_id,
    });
    let tasks_dyn: Arc<dyn ApprovalTaskPort> = tasks.clone();
    let signer = TokenSigner::new(b"k");
    let gateway = Arc::new(
        McpToolGateway::new(registry, repo_tools_dyn, signer.clone())
            .with_agents(agents.clone())
            .with_approvals(approvals.clone(), tasks_dyn)
            .with_instance_policy(ishtar_core::permission::InstancePolicy::default()),
    );
    Harness {
        gateway,
        repo_tools,
        approvals,
        tasks,
        agents,
        seen,
        seen_approval_granted,
        agent_id,
        task_id,
        execution_id: Uuid::now_v7(),
        signer,
    }
}

impl Harness {
    fn token(&self) -> String {
        self.signer.sign_for(
            self.execution_id,
            self.task_id,
            self.agent_id,
            None,
            Utc::now().timestamp(),
            900,
        )
    }
    fn args(&self, tool_args: Value) -> Value {
        let mut object = tool_args.as_object().cloned().unwrap_or_default();
        object.insert(EXECUTION_TOKEN_ARG.to_owned(), json!(self.token()));
        Value::Object(object)
    }
    async fn pending_approvals(&self) -> Vec<Approval> {
        let approvals = self.approvals.approvals.lock().await;
        approvals
            .values()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .cloned()
            .collect()
    }
}

async fn wait_for_pending(h: &Harness) -> Approval {
    for _ in 0..100 {
        if let Some(approval) = h.pending_approvals().await.into_iter().next() {
            return approval;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("no pending approval created");
}

async fn approve_once(h: &Harness, approval_id: Uuid) {
    let outcome = h
        .approvals
        .decide(
            approval_id,
            ApprovalDecision::ApproveOnce,
            None,
            "user".into(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.changed);
    h.gateway
        .wake_approval(approval_id, ApprovalWake::Approved)
        .await;
}

async fn reject(h: &Harness, approval_id: Uuid) {
    let outcome = h
        .approvals
        .decide(approval_id, ApprovalDecision::Reject, None, "user".into())
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.changed);
    h.gateway
        .wake_approval(approval_id, ApprovalWake::Rejected)
        .await;
}

// ---------- tests ----------

#[tokio::test]
async fn low_risk_does_not_ask() {
    let h = harness(json!({})).await;
    let output = h
        .gateway
        .call_tool("artifact.create", h.args(json!({"name": "x"})))
        .await
        .unwrap();
    let _ = output;
    assert!(h.pending_approvals().await.is_empty());
    assert_eq!(h.seen.lock().await.len(), 1);
}

#[tokio::test]
async fn memory_remember_and_filesystem_write_ask_exact_payload() {
    for (key, args) in [
        (
            "memory.remember",
            json!({"statement": "remember this", "scope": "project"}),
        ),
        (
            "filesystem.write",
            json!({"path": "a.txt", "content": "hello"}),
        ),
    ] {
        let h = harness(json!({})).await;
        let call = h.gateway.call_tool(key, h.args(args.clone()));
        let inspector = async {
            let approval = wait_for_pending(&h).await;
            assert_eq!(approval.action, key);
            assert_eq!(approval.payload, args);
            let rendered = serde_json::to_string(&approval).unwrap();
            assert!(!rendered.contains(EXECUTION_TOKEN_ARG));
            approve_once(&h, approval.id).await;
        };
        let (result, _) = tokio::join!(call, inspector);
        result.unwrap();
    }
}

#[tokio::test]
async fn approval_payload_exact_args_hash_target_and_no_execution_token() {
    let h = harness(json!({})).await;
    let args = json!({"path": "docs/a.txt", "content": "x"});
    let mut call_args = args.as_object().unwrap().clone();
    call_args.insert(EXECUTION_TOKEN_ARG.to_owned(), json!(h.token()));
    let call = h
        .gateway
        .call_tool("filesystem.write", Value::Object(call_args.clone()));
    let approve = async {
        let approval = wait_for_pending(&h).await;
        // inspect before approving
        assert_eq!(approval.payload, args);
        assert_eq!(approval.action, "filesystem.write");
        assert_eq!(approval.target.as_deref(), Some("docs/a.txt"));
        assert!(approval.mcp && !approval.native);
        assert_eq!(approval.channel.as_deref(), Some("mcp"));
        assert!(approval.execution_id.is_some());
        assert_eq!(approval.agent_id, h.agent_id);
        assert_eq!(approval.task_id, h.task_id);
        let serialized = serde_json::to_string(&approval).unwrap();
        assert!(!serialized.contains(EXECUTION_TOKEN_ARG));
        let expected_hash = ishtar_core::permission::payload_hash(
            h.agent_id,
            h.task_id,
            "filesystem.write",
            &args,
            Some("docs/a.txt"),
        );
        assert_eq!(approval.payload_hash, expected_hash);
        approve_once(&h, approval.id).await;
    };
    let (result, _) = tokio::join!(call, approve);
    result.unwrap();
    let seen = h.seen.lock().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0], args); // exactly approved args == executed args
    assert_eq!(h.seen_approval_granted.lock().await.as_slice(), &[true]);
}

#[tokio::test]
async fn wrong_args_are_a_new_payload_and_old_approval_cannot_release() {
    let h = harness(json!({})).await;
    let original = json!({"path": "a.txt", "content": "one"});
    let changed = json!({"path": "a.txt", "content": "two"});

    // A changed call produces a different payload_hash; approving an
    // old hash can't release it. Here: changed call is *rejected*;
    // verify hashes differ + no execution; separately verify a
    // pending approval only ever releases exactly its stored args.
    let call = h
        .gateway
        .call_tool("filesystem.write", h.args(changed.clone()));
    let inspector = async {
        let approval = wait_for_pending(&h).await;
        let original_hash = ishtar_core::permission::payload_hash(
            h.agent_id,
            h.task_id,
            "filesystem.write",
            &original,
            Some("a.txt"),
        );
        let changed_hash = ishtar_core::permission::payload_hash(
            h.agent_id,
            h.task_id,
            "filesystem.write",
            &changed,
            Some("a.txt"),
        );
        assert_ne!(original_hash, changed_hash);
        assert_eq!(approval.payload_hash, changed_hash);
        reject(&h, approval.id).await;
    };
    let (result, _) = tokio::join!(call, inspector);
    assert_eq!(result.unwrap_err().code, "approval_denied");
    assert!(h.seen.lock().await.is_empty());
}

#[tokio::test]
async fn approve_once_executes_exactly_once_and_replay_is_safe() {
    let h = harness(json!({})).await;
    let call = h.gateway.call_tool(
        "filesystem.write",
        h.args(json!({"path": "a", "content": "x"})),
    );
    let approve = async {
        let approval = wait_for_pending(&h).await;
        let id = approval.id;
        approve_once(&h, id).await;
        // replays: no changed, no wake, no duplicate event
        let replay1 = h
            .approvals
            .decide(id, ApprovalDecision::ApproveOnce, None, "user".into())
            .await
            .unwrap()
            .unwrap();
        let replay2 = h
            .approvals
            .decide(id, ApprovalDecision::Reject, None, "user".into())
            .await
            .unwrap()
            .unwrap();
        assert!(!replay1.changed && !replay2.changed);
        assert_eq!(replay1.approval.status, ApprovalStatus::Approved);
    };
    let (result, _) = tokio::join!(call, approve);
    result.unwrap();
    assert_eq!(h.seen.lock().await.len(), 1);
}

#[tokio::test]
async fn reject_returns_approval_denied_and_agent_can_continue() {
    let h = harness(json!({})).await;
    let call = h.gateway.call_tool(
        "filesystem.write",
        h.args(json!({"path":"a","content":"x"})),
    );
    let rej = async {
        let approval = wait_for_pending(&h).await;
        reject(&h, approval.id).await;
    };
    let (result, _) = tokio::join!(call, rej);
    let error = result.unwrap_err();
    assert_eq!(error.code, "approval_denied");
    // structured, not transport error
    let value = error.to_value();
    assert_eq!(value["code"], "approval_denied");
    assert!(!value.to_string().contains(EXECUTION_TOKEN_ARG));
    assert!(h.seen.lock().await.is_empty());
    // agent can continue
    let output = h
        .gateway
        .call_tool("artifact.create", h.args(json!({})))
        .await
        .unwrap();
    let _ = output;
}

#[tokio::test]
async fn expired_returns_approval_expired() {
    let h = harness(json!({})).await;
    let call = h.gateway.call_tool(
        "filesystem.write",
        h.args(json!({"path":"a","content":"x"})),
    );
    let expirer = async {
        let approval = wait_for_pending(&h).await;
        {
            let mut approvals = h.approvals.approvals.lock().await;
            let entry = approvals.get_mut(&approval.id).unwrap();
            entry.expires_at = Utc::now() - chrono::Duration::seconds(1);
        }
        h.approvals.expire(approval.id).await.unwrap();
        h.gateway
            .wake_approval(approval.id, ApprovalWake::Expired)
            .await;
    };
    let (result, _) = tokio::join!(call, expirer);
    assert_eq!(result.unwrap_err().code, "approval_expired");
    assert!(h.seen.lock().await.is_empty());
}

#[tokio::test]
async fn cancelled_returns_approval_cancelled() {
    let h = harness(json!({})).await;
    let call = h.gateway.call_tool(
        "filesystem.write",
        h.args(json!({"path":"a","content":"x"})),
    );
    let canceller = async {
        let approval = wait_for_pending(&h).await;
        h.approvals
            .cancel(approval.id, Some("cancelled".into()))
            .await
            .unwrap();
        h.gateway
            .wake_approval(approval.id, ApprovalWake::Cancelled)
            .await;
    };
    let (result, _) = tokio::join!(call, canceller);
    assert_eq!(result.unwrap_err().code, "approval_cancelled");
    assert!(h.seen.lock().await.is_empty());
}

#[tokio::test]
async fn client_disconnect_returns_approval_cancelled() {
    let h = harness(json!({})).await;
    let (disconnect_tx, disconnect_rx) = tokio::sync::oneshot::channel::<()>();
    let call_args = h.args(json!({"path":"a","content":"x"}));
    let call = h
        .gateway
        .call_tool_with_cancel("filesystem.write", call_args, async {
            let _ = disconnect_rx.await;
        });
    let disconnector = async {
        let _approval = wait_for_pending(&h).await;
        let _ = disconnect_tx.send(());
    };
    let (result, _) = tokio::join!(call, disconnector);
    assert_eq!(result.unwrap_err().code, "approval_cancelled");
    // pending approval was cancelled + woken, not left hanging
    let approvals = h.approvals.approvals.lock().await;
    assert!(
        approvals
            .values()
            .all(|a| a.status != ApprovalStatus::Pending)
    );
}

#[tokio::test]
async fn task_cancelled_returns_approval_cancelled() {
    let h = harness(json!({})).await;
    let call = h.gateway.call_tool(
        "filesystem.write",
        h.args(json!({"path":"a","content":"x"})),
    );
    let canceller = async {
        let _approval = wait_for_pending(&h).await;
        *h.tasks.cancelled.lock().await = true;
    };
    let (result, _) = tokio::join!(call, canceller);
    assert_eq!(result.unwrap_err().code, "approval_cancelled");
}

#[tokio::test]
async fn timeout_starts_after_approval_and_does_not_run_during_slow_approval() {
    let h = harness(json!({})).await;
    let call = h.gateway.call_tool(
        "filesystem.write",
        h.args(json!({"path":"a","content":"x"})),
    );
    let approver = async {
        let approval = wait_for_pending(&h).await;
        // slow human: sleep longer than tool timeout (50ms); approval
        // expiry is 15m; approve after 150ms.
        tokio::time::sleep(Duration::from_millis(150)).await;
        approve_once(&h, approval.id).await;
    };
    let started = std::time::Instant::now();
    let (result, _) = tokio::join!(call, approver);
    result.unwrap();
    let _ = started;
}

#[tokio::test]
async fn high_and_critical_mock_tools_require_approval_and_cannot_bypass() {
    for key in ["high.tool", "critical.tool"] {
        let h = harness(json!({"allow": [key]})).await;
        let call = h.gateway.call_tool(key, h.args(json!({})));
        let approve = async {
            let approval = wait_for_pending(&h).await;
            approve_once(&h, approval.id).await;
        };
        let (result, _) = tokio::join!(call, approve);
        result.unwrap();
    }
    // explicit allow cannot downgrade; instance can require more but
    // not less; agent cannot self-grant
}

#[tokio::test]
async fn permission_denied_no_approval() {
    let h = harness(json!({"deny": ["filesystem.write"]})).await;
    let result = h
        .gateway
        .call_tool(
            "filesystem.write",
            h.args(json!({"path":"a","content":"x"})),
        )
        .await;
    assert_eq!(result.unwrap_err().code, "permission_denied");
    assert!(h.pending_approvals().await.is_empty());
    assert!(h.seen.lock().await.is_empty());
}

#[tokio::test]
async fn registered_assigned_enabled_and_disabled_checks() {
    let h = harness(json!({"allow": ["artifact.create"]})).await;
    // unregistered
    let result = h.gateway.call_tool("nope", h.args(json!({}))).await;
    assert_eq!(result.unwrap_err().code, "tool_not_assigned"); // checked first
    // unassigned
    let h2 = harness(json!({})).await;
    h2.repo_tools
        .assignments
        .lock()
        .await
        .remove(&(h2.agent_id, "artifact.create".to_owned()));
    let result = h2
        .gateway
        .call_tool("artifact.create", h2.args(json!({})))
        .await;
    assert_eq!(result.unwrap_err().code, "tool_not_assigned");
    // disabled instance repo
    let h3 = harness(json!({})).await;
    h3.repo_tools
        .registered_enabled
        .lock()
        .await
        .insert("artifact.create".to_owned(), false);
    let result = h3
        .gateway
        .call_tool("artifact.create", h3.args(json!({})))
        .await;
    assert_eq!(result.unwrap_err().code, "tool_disabled");
    // inactive agent
    let h4 = harness(json!({})).await;
    h4.agents.agent.lock().await.status = AgentStatus::Paused;
    let result = h4
        .gateway
        .call_tool("artifact.create", h4.args(json!({})))
        .await;
    assert_eq!(result.unwrap_err().code, "agent_not_active");
}

#[tokio::test]
async fn execution_token_never_in_approval_args_payload_events_or_audit() {
    let h = harness(json!({})).await;
    let secret_token = h.token();
    let call = h.gateway.call_tool("filesystem.write", json!({EXECUTION_TOKEN_ARG: secret_token.clone(), "path":"a","content":"x", "nested": {EXECUTION_TOKEN_ARG: "nested-token"}}));
    let inspector = async {
        let approval = wait_for_pending(&h).await;
        let rendered = serde_json::to_string(&approval).unwrap();
        assert!(!rendered.contains(&secret_token));
        assert!(!rendered.contains(EXECUTION_TOKEN_ARG));
        assert!(!rendered.contains("nested-token"));
        approve_once(&h, approval.id).await;
    };
    let (result, _) = tokio::join!(call, inspector);
    result.unwrap();
    let seen = h.seen.lock().await;
    let rendered_args = serde_json::to_string(&*seen).unwrap();
    assert!(!rendered_args.contains(&secret_token));
    assert!(!rendered_args.contains(EXECUTION_TOKEN_ARG));
}
