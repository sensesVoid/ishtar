//! The ISHTAR MCP tool gate (AGT-03 + AGT-05): execution-token
//! verification, agent-assignment enforcement, permission evaluation,
//! exact-payload approvals, dispatch into the AGT-02 registry.
//!
//! Order per checkpoint:
//! 1. `_execution_token` verified **first**, stripped before anything
//!    downstream (schema, executor, audit, payload hashing, events,
//!    persistence, logs). Bad/expired tokens are `unauthorized`.
//! 2. Assignment + active agent + registered + enabled + `shell.exec`
//!    disabled checks.
//! 3. [`PermissionEngine::evaluate`] (explicit deny/allow/ask,
//!    instance ceilings, risk, required approvals, budget).
//!    `Effect::Deny` → `permission_denied`, **no** approval.
//!    `Effect::Allow` → execute with `approval_granted=false`
//!    (nothing needed); `approval_granted=true` only when instance
//!    forces approval? No—required approvals evaluate to `Ask`.
//!    `Effect::Ask` → create exact-payload approval + wait.
//! 4. `Effect::Ask` approvals: `payload=args` (scrubbed), `action` =
//!    tool key, `target`, `risk`, `agent_id`, `task_id`,
//!    `execution_id`, `payload_hash`, `expires_at =
//!    min(task_deadline_if_available, now + 15m)`. Task
//!    `RUNNING→WAITING_APPROVAL`. Per-approval `watch` channel keyed
//!    by approval id; `tokio::time::timeout(remaining,…)`;
//!    `ToolDescriptor.timeout` applies **only after** approval.
//! 5. On `approved`, recheck + recompute + no-mutation + recheck-all + execute-once.
//! 6. `rejected→approval_denied`, `expired→approval_expired`,
//!    `cancelled→approval_cancelled`. Cancellation sources observed:
//!    caller cancellation (e.g. MCP client disconnect), `request.cancel`
//!    upstream interrupting the session, `TaskStatus::Cancelled`,
//!    timeout, rejection, expiry. Approval records always end;
//!    nothing is left `WAITING_APPROVAL` forever. `GateError` →
//!    structured `CallToolResult::error`, never transport `McpError`.
//!
//! No `approve_always`. No permission broadening. No agent self-grant.
//! No `_execution_token`, secrets, raw prompt dumps, or new logs of
//! payload. `shell.exec`, `approval.*`, permission changes, plugin /
//! tool installation, external messages, unrestricted autonomy remain
//! prohibited; only `memory.remember` can run after human-approved
//! exact `approve_once`.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};
use ishtar_core::permission::{
    Effect, InstancePolicy, PermissionEngine, PolicyInput, payload_hash, resource_from_args,
    scrub_execution_token,
};
use ishtar_core::ports::{
    AgentRepository, Approval, ApprovalRepository, ApprovalStatus, ApprovalTaskPort, NewApproval,
    PermissionRepository, Risk, ToolContext, ToolDescriptor, ToolError, ToolOutput, ToolRepository,
};
use ishtar_tools::ToolRegistry;
use serde_json::Value;
use tokio::sync::{Mutex, watch};
use uuid::Uuid;

use crate::token::{ExecutionClaims, TokenSigner};

/// Argument the model must include on every ISHTAR MCP tool call.
pub const EXECUTION_TOKEN_ARG: &str = "_execution_token";

/// Approval lifetime when no shorter task deadline applies.
pub const APPROVAL_TTL_MINUTES: i64 = 15;
/// Cancellation poll interval while waiting.
const CANCEL_POLL: Duration = Duration::from_millis(200);

/// A gate rejection with the stable code MCP callers see.
#[derive(Clone, Debug, PartialEq)]
pub struct GateError {
    pub code: String,
    pub message: String,
}

impl GateError {
    /// Build a gate error with a stable code (EXT-03 manager/client
    /// errors reuse this type across the crate).
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    /// Structured payload for the MCP error result (never contains
    /// the token or raw arguments).
    pub fn to_value(&self) -> Value {
        serde_json::json!({ "code": self.code, "message": self.message, "error": self.code })
    }
}

impl std::fmt::Display for GateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for GateError {}

/// Per-approval wake signal.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ApprovalWake {
    #[default]
    Pending,
    Approved,
    Rejected,
    Expired,
    Cancelled,
}

impl ApprovalWake {
    fn from_status(status: ApprovalStatus) -> Self {
        match status {
            ApprovalStatus::Pending => ApprovalWake::Pending,
            ApprovalStatus::Approved => ApprovalWake::Approved,
            ApprovalStatus::Rejected => ApprovalWake::Rejected,
            ApprovalStatus::Expired => ApprovalWake::Expired,
        }
    }

    fn from_approval(approval: &Approval) -> Self {
        ApprovalWake::from_status(approval.status)
    }
}

type WaiterMap = HashMap<Uuid, watch::Sender<ApprovalWake>>;

/// The execution gate behind the MCP server. Cheap to clone shares.
#[derive(Clone)]
pub struct McpToolGateway {
    registry: Arc<ToolRegistry>,
    repo: Arc<dyn ToolRepository>,
    agents: Option<Arc<dyn AgentRepository>>,
    approvals: Option<Arc<dyn ApprovalRepository>>,
    tasks: Option<Arc<dyn ApprovalTaskPort>>,
    permissions: Option<Arc<dyn PermissionRepository>>,
    instance: InstancePolicy,
    signer: TokenSigner,
    waiters: Arc<Mutex<WaiterMap>>,
    claimed: Arc<Mutex<HashSet<Uuid>>>,
    /// EXT-03: external MCP manager. When wired, tools absent from
    /// the built-in registry resolve through
    /// [`crate::manager::McpManager::descriptor`] and dispatch
    /// through the manager **after** the same assignment +
    /// permission + approval + budget evaluation below.
    mcp: Option<Arc<crate::manager::McpManager>>,
    /// EXT-04: plugin manager. When wired, plugin tools
    /// (`plugin.<slug>.<tool>`) resolve through the plugin
    /// runtime catalog and dispatch into the sandboxed WASM
    /// runtime **after** the identical gate evaluation.
    plugins: Option<Arc<ishtar_plugins::PluginManager>>,
}

impl McpToolGateway {
    pub fn new(
        registry: Arc<ToolRegistry>,
        repo: Arc<dyn ToolRepository>,
        signer: TokenSigner,
    ) -> Self {
        Self {
            registry,
            repo,
            agents: None,
            approvals: None,
            tasks: None,
            permissions: None,
            instance: InstancePolicy::default(),
            signer,
            waiters: Arc::new(Mutex::new(HashMap::new())),
            claimed: Arc::new(Mutex::new(HashSet::new())),
            mcp: None,
            plugins: None,
        }
    }

    /// Wire the EXT-03 external MCP manager: external tools join
    /// the catalog and dispatch after the identical gate checks.
    /// Registration/discovery grants nothing by itself.
    pub fn with_mcp(mut self, manager: Arc<crate::manager::McpManager>) -> Self {
        self.mcp = Some(manager);
        self
    }

    /// Wire the EXT-04 plugin manager: enabled plugin tools join
    /// the catalog and dispatch into the WASM sandbox after the
    /// identical gate checks. Registration grants nothing by
    /// itself (no auto-assignment, no permission).
    pub fn with_plugins(mut self, manager: Arc<ishtar_plugins::PluginManager>) -> Self {
        self.plugins = Some(manager);
        self
    }

    /// Wire the agent repository.
    pub fn with_agents(mut self, agents: Arc<dyn AgentRepository>) -> Self {
        self.agents = Some(agents);
        self
    }

    /// Wire exact-payload approvals (+ task transitions + cancellation
    /// + budget probe + explicit permissions).
    pub fn with_approvals(
        mut self,
        approvals: Arc<dyn ApprovalRepository>,
        tasks: Arc<dyn ApprovalTaskPort>,
    ) -> Self {
        self.approvals = Some(approvals);
        self.tasks = Some(tasks);
        self
    }

    pub fn with_permissions(mut self, permissions: Arc<dyn PermissionRepository>) -> Self {
        self.permissions = Some(permissions);
        self
    }

    pub fn with_instance_policy(mut self, instance: InstancePolicy) -> Self {
        self.instance = instance;
        self
    }

    /// Wake the per-approval channel (called by the decision API /
    /// sweeper after an atomic repo change; harmless when no waiter).
    pub async fn wake_approval(&self, approval_id: Uuid, wake: ApprovalWake) {
        let waiters = self.waiters.lock().await;
        if let Some(sender) = waiters.get(&approval_id) {
            let _ = sender.send_replace(wake);
        }
    }

    /// Wake by repo status.
    pub async fn wake_approval_status(&self, approval_id: Uuid, status: ApprovalStatus) {
        self.wake_approval(approval_id, ApprovalWake::from_status(status))
            .await;
    }

    /// The full catalog: built-in registry first (key order), then
    /// discovered external tools, then enabled plugin tools — each
    /// not shadowed by an earlier key.
    pub fn catalog(&self) -> Vec<ToolDescriptor> {
        let mut out: Vec<ToolDescriptor> =
            self.registry.list().iter().map(|d| (*d).clone()).collect();
        if let Some(manager) = &self.mcp {
            for descriptor in manager.catalog() {
                if !out.iter().any(|d| d.key == descriptor.key) {
                    out.push(descriptor);
                }
            }
        }
        if let Some(manager) = &self.plugins {
            for descriptor in manager.catalog() {
                if !out.iter().any(|d| d.key == descriptor.key) {
                    out.push(descriptor);
                }
            }
        }
        out
    }

    /// Resolve a callable descriptor: built-in registry first,
    /// then external MCP, then plugins.
    fn resolve_descriptor(&self, name: &str) -> Option<ToolDescriptor> {
        if let Some(descriptor) = self.registry.find(name) {
            return Some(descriptor.clone());
        }
        if let Some(descriptor) = self
            .mcp
            .as_ref()
            .and_then(|manager| manager.descriptor(name))
        {
            return Some(descriptor);
        }
        self.plugins
            .as_ref()
            .and_then(|manager| manager.descriptor(name))
    }

    pub fn verify_token(&self, token: &str) -> Result<ExecutionClaims, GateError> {
        self.signer
            .verify(token, Utc::now().timestamp())
            .map_err(|error| GateError::new(error.code(), error.to_string()))
    }

    pub fn verify_token_at(
        &self,
        token: &str,
        now_unix: i64,
    ) -> Result<ExecutionClaims, GateError> {
        self.signer
            .verify(token, now_unix)
            .map_err(|error| GateError::new(error.code(), error.to_string()))
    }

    pub async fn call_tool(&self, name: &str, args: Value) -> Result<ToolOutput, GateError> {
        let now_unix = Utc::now().timestamp();
        self.call_tool_inner(name, args, now_unix, std::future::pending())
            .await
    }

    pub async fn call_tool_at(
        &self,
        name: &str,
        args: Value,
        now_unix: i64,
    ) -> Result<ToolOutput, GateError> {
        self.call_tool_inner(name, args, now_unix, std::future::pending())
            .await
    }

    /// Dispatch one MCP `tools/call`, observing `cancel` (e.g. MCP
    /// client disconnect / request cancellation) while an approval is
    /// pending. Cancellation marks pending approvals cancelled +
    /// wakes; returns `approval_cancelled`.
    pub async fn call_tool_with_cancel<C>(
        &self,
        name: &str,
        args: Value,
        cancel: C,
    ) -> Result<ToolOutput, GateError>
    where
        C: std::future::Future<Output = ()>,
    {
        let now_unix = Utc::now().timestamp();
        self.call_tool_inner(name, args, now_unix, cancel).await
    }

    async fn call_tool_inner<C>(
        &self,
        name: &str,
        args: Value,
        now_unix: i64,
        cancel: C,
    ) -> Result<ToolOutput, GateError>
    where
        C: std::future::Future<Output = ()>,
    {
        // 1+2. Token first, stripped before anything downstream sees args.
        let (claims, args) = authenticate(name, args, &self.signer, now_unix)?;
        let args = scrub_execution_token(&args);

        // 3. Assignment + agent state + registration + enabled.
        let tool_repo = &self.repo;
        let assignment = tool_repo
            .agent_tool(claims.agent_id, name)
            .await
            .map_err(|_| GateError::new("tool_unavailable", "assignment lookup failed"))?
            .filter(|a| a.enabled);
        if assignment.is_none() {
            return Err(GateError::new(
                "tool_not_assigned",
                "tool is not assigned to this agent",
            ));
        }

        let descriptor = self
            .resolve_descriptor(name)
            .ok_or_else(|| GateError::new("tool_not_found", "tool is not registered"))?;

        let mut assigned_skill_ids: Vec<i64> = Vec::new();
        let agent_config = if let Some(agents) = &self.agents {
            let agent = agents
                .get(claims.agent_id)
                .await
                .map_err(|_| GateError::new("tool_unavailable", "agent lookup failed"))?
                .ok_or_else(|| GateError::new("tool_not_assigned", "agent not found"))?;
            if agent.status != ishtar_domain::agent::AgentStatus::Active {
                return Err(GateError::new("agent_not_active", "agent is not active"));
            }
            assigned_skill_ids = agent.skill_ids.clone();
            agent.config()
        } else {
            ishtar_domain::agent::AgentConfig {
                name: String::new(),
                instructions: String::new(),
                ..Default::default()
            }
        };

        let registered_enabled = match tool_repo.find_by_key(name).await {
            Ok(Some(record)) => record.enabled,
            Ok(None) => false,
            Err(_) => return Err(GateError::new("tool_unavailable", "registry lookup failed")),
        };
        if !registered_enabled {
            return Err(GateError::new("tool_disabled", "tool is disabled"));
        }
        // `shell.exec`, when present, stays disabled in shipped v1;
        // instance policy can only narrow.
        if name == "shell.exec" && !self.instance.shell_enabled {
            return Err(GateError::new("tool_disabled", "shell.exec is disabled"));
        }

        // Task snapshot: cancellation + budget + deadline + agent.
        let task_snapshot = match &self.tasks {
            Some(tasks) => tasks.snapshot(claims.task_id).await.ok().flatten(),
            None => None,
        };
        if let Some(tasks) = &self.tasks {
            if tasks.is_cancelled(claims.task_id).await {
                return Err(GateError::new("approval_cancelled", "task was cancelled"));
            }
            if let Some(snapshot) = &task_snapshot
                && snapshot.agent_id != claims.agent_id
            {
                return Err(GateError::new("permission_denied", "task agent mismatch"));
            }
        }

        // Permission engine evaluation.
        let resource = resource_from_args(&args);
        let mut permissions: Vec<ishtar_core::permission::Permission> = Vec::new();
        if let Some(repo) = &self.permissions
            && let Ok(mut rows) = repo.list_for_agent(claims.agent_id).await
        {
            permissions.append(&mut rows);
        }
        let task_budget_exhausted = task_snapshot
            .as_ref()
            .is_some_and(|snapshot| snapshot.budget_exhausted);
        let instance_tool_disabled = self.instance.denied_tools.iter().any(|k| k == name)
            || (name == "shell.exec" && !self.instance.shell_enabled);
        let evaluation = PermissionEngine::new(self.instance.clone(), permissions.clone())
            .with_registered_enabled_assigned(true)
            .with_instance_tool_disabled(instance_tool_disabled)
            .with_task_budget_exhausted(task_budget_exhausted)
            .evaluate(PolicyInput {
                agent: &agent_config,
                tool: &descriptor,
                resource: resource.as_deref(),
                args: &args,
            });

        if evaluation == Effect::Deny {
            return Err(GateError::new("permission_denied", "permission denied"));
        }

        let base_ctx = ToolContext {
            agent_id: Some(claims.agent_id),
            task_id: Some(claims.task_id),
            execution_id: Some(claims.execution_id),
            project_id: claims.project_id,
            assigned_skill_ids: assigned_skill_ids.clone(),
            approval_granted: false,
            agent_tool_enabled: true,
            ..ToolContext::default()
        };

        if evaluation == Effect::Allow {
            return self.execute_inner(name, base_ctx, args).await;
        }

        // Effect::Ask → exact-payload approval.
        let Some(approvals) = self.approvals.clone() else {
            return Err(GateError::new(
                "approval_denied",
                "approvals are unavailable",
            ));
        };

        let args_for_approval = scrub_execution_token(&args); // immutable
        let target = resource_from_args(&args_for_approval);
        let hash = payload_hash(
            claims.agent_id,
            claims.task_id,
            name,
            &args_for_approval,
            target.as_deref(),
        );

        let now = Utc::now();
        let mut expires_at = now + chrono::Duration::minutes(APPROVAL_TTL_MINUTES);
        if let Some(snapshot) = &task_snapshot
            && let Some(deadline) = snapshot.task_deadline
            && deadline < expires_at
        {
            expires_at = deadline;
        }
        if expires_at <= now {
            return Err(GateError::new(
                "approval_expired",
                "approval already expired",
            ));
        }

        let created = approvals
            .create(NewApproval {
                task_id: claims.task_id,
                execution_id: Some(claims.execution_id),
                tool_call_id: None,
                agent_id: claims.agent_id,
                action: name.to_owned(),
                payload_hash: hash.clone(),
                payload: args_for_approval.clone(),
                target: target.clone(),
                risk: descriptor.risk,
                expires_at,
                native: false,
                mcp: true,
                channel: Some("mcp".to_owned()),
                request_id: None,
                opencode_session_id: None,
                request_metadata: None,
            })
            .await
            .map_err(|_| GateError::new("approval_denied", "could not create approval"))?;

        let approval = created.approval.clone();
        let approval_id = approval.id;

        // Register waiter before waking listeners.
        let mut receiver = {
            let mut waiters = self.waiters.lock().await;
            let sender = waiters
                .entry(approval_id)
                .or_insert_with(|| watch::channel(ApprovalWake::Pending).0);
            sender.subscribe()
        };
        let mut initial_wake = if created.created {
            ApprovalWake::Pending
        } else {
            ApprovalWake::from_approval(&approval)
        };

        if created.created
            && let Some(tasks) = &self.tasks
        {
            let _ = tasks
                .enter_waiting_approval(
                    claims.task_id,
                    serde_json::json!({
                        "approval_id": approval_id,
                        "tool_key": name,
                        "action": name,
                        "payload_hash": hash,
                        "target": target,
                        "mcp": true,
                    }),
                )
                .await;
        }

        // Race safety: a decision can land between `create` + waiter
        // registration; `watch::Sender::send_replace` wakes, and we
        // re-check current `watch` + repo status before waiting.
        let watched = *receiver.borrow();
        if watched != ApprovalWake::Pending {
            initial_wake = watched;
        } else if initial_wake == ApprovalWake::Pending
            && let Ok(Some(current)) = approvals.get(approval_id).await
        {
            let current_wake = ApprovalWake::from_approval(&current);
            if current_wake != ApprovalWake::Pending {
                initial_wake = current_wake;
            }
        }

        // Cancellation + expiry + disconnect + timeout.
        let cancel_future = cancel;
        tokio::pin!(cancel_future);

        let remaining = (approval.expires_at - Utc::now())
            .to_std()
            .unwrap_or(Duration::ZERO);
        let sleep = tokio::time::sleep(remaining);
        tokio::pin!(sleep);
        let mut tick = tokio::time::interval(CANCEL_POLL);

        let wake = if matches!(initial_wake, ApprovalWake::Pending) {
            loop {
                tokio::select! {
                    changed = receiver.changed() => {
                        if changed.is_err() {
                            break ApprovalWake::Cancelled;
                        }
                        let current = *receiver.borrow_and_update();
                        if current != ApprovalWake::Pending {
                            break current;
                        }
                    }
                    _ = &mut sleep => {
                        // Re-read current state; a human decision
                        // racing expiry wins if already recorded.
                        let watched = *receiver.borrow();
                        if watched != ApprovalWake::Pending { break watched; }
                        if let Some(repo) = &self.approvals
                            && let Ok(Some(current)) = repo.get(approval_id).await
                        {
                            let current_wake = ApprovalWake::from_approval(&current);
                            if current_wake != ApprovalWake::Pending {
                                break current_wake;
                            }
                            let _ = repo.expire(approval_id).await;
                        }
                        self.wake_approval(approval_id, ApprovalWake::Expired).await;
                        break ApprovalWake::Expired;
                    }
                    _ = &mut cancel_future => {
                        if let Some(repo) = &self.approvals { let _ = repo.cancel(approval_id, Some("cancelled".to_owned())).await; }
                        self.wake_approval(approval_id, ApprovalWake::Cancelled).await;
                        break ApprovalWake::Cancelled;
                    }
                    _ = tick.tick() => {
                        if let Some(tasks) = &self.tasks
                            && tasks.is_cancelled(claims.task_id).await
                        {
                            if let Some(repo) = &self.approvals { let _ = repo.cancel(approval_id, Some("cancelled".to_owned())).await; }
                            self.wake_approval(approval_id, ApprovalWake::Cancelled).await;
                            break ApprovalWake::Cancelled;
                        }
                        if approval.expires_at <= Utc::now() {
                            if let Some(repo) = &self.approvals {
                                if let Ok(Some(current)) = repo.get(approval_id).await {
                                    let current_wake = ApprovalWake::from_approval(&current);
                                    if current_wake != ApprovalWake::Pending { break current_wake; }
                                }
                                let _ = repo.expire(approval_id).await;
                            }
                            self.wake_approval(approval_id, ApprovalWake::Expired).await;
                            break ApprovalWake::Expired;
                        }
                        // Cancellation watchers may have woken us; check
                        // explicit wake first (preserves
                        // rejected-vs-cancelled + cancelled vs
                        // rejected `reason`), then repo.
                        let watched = *receiver.borrow();
                        if watched != ApprovalWake::Pending { break watched; }
                        if let Some(repo) = &self.approvals
                            && let Ok(Some(current)) = repo.get(approval_id).await
                        {
                            let current_wake = ApprovalWake::from_approval(&current);
                            if current_wake != ApprovalWake::Pending {
                                break current_wake;
                            }
                        }
                    }
                }
            }
        } else {
            initial_wake
        };

        // Cleanup waiter map.
        {
            let mut waiters = self.waiters.lock().await;
            waiters.remove(&approval_id);
        }
        match wake {
            ApprovalWake::Approved => {
                // Claim exactly-once in-memory; repo atomicity +
                // single `changed` wake protects across concurrent
                // duplicate decisions.
                let first = self.claimed.lock().await.insert(approval_id);
                if !first {
                    return Err(GateError::new(
                        "approval_denied",
                        "approval already executed",
                    ));
                }
                let ctx = ToolContext {
                    approval_granted: true,
                    ..base_ctx
                };
                resume_task_after_approval(
                    self.tasks.as_ref(),
                    claims.task_id,
                    approval_id,
                    "approved",
                )
                .await;
                self.execute_approved(approval_id, claims, name, args_for_approval, hash, ctx)
                    .await
            }
            ApprovalWake::Rejected => {
                resume_task_after_approval(
                    self.tasks.as_ref(),
                    claims.task_id,
                    approval_id,
                    "reject",
                )
                .await;
                Err(GateError::new("approval_denied", "approval rejected"))
            }
            ApprovalWake::Expired => {
                resume_task_after_approval(
                    self.tasks.as_ref(),
                    claims.task_id,
                    approval_id,
                    "expired",
                )
                .await;
                Err(GateError::new("approval_expired", "approval expired"))
            }
            ApprovalWake::Cancelled => {
                resume_task_after_approval(
                    self.tasks.as_ref(),
                    claims.task_id,
                    approval_id,
                    "cancelled",
                )
                .await;
                Err(GateError::new("approval_cancelled", "approval cancelled"))
            }
            ApprovalWake::Pending => {
                resume_task_after_approval(
                    self.tasks.as_ref(),
                    claims.task_id,
                    approval_id,
                    "cancelled",
                )
                .await;
                Err(GateError::new("approval_cancelled", "approval cancelled"))
            }
        }
    }

    async fn execute_inner(
        &self,
        name: &str,
        ctx: ToolContext,
        args: Value,
    ) -> Result<ToolOutput, GateError> {
        // External/plugin tools dispatch through their managers
        // only after the full gate above (assignment, permission
        // evaluation, approval when required) has allowed this
        // exact call.
        if self.registry.find(name).is_none() {
            let is_external = self
                .mcp
                .as_ref()
                .is_some_and(|manager| manager.descriptor(name).is_some());
            if is_external
                && let Some(manager) = &self.mcp
            {
                return manager.call(name, args, &ctx).await;
            }
            if let Some(manager) = &self.plugins
                && manager.descriptor(name).is_some()
            {
                return manager
                    .call(name, args, &ctx)
                    .await
                    .map_err(|error| GateError::new(&error.code, error.message));
            }
            if let Some(manager) = &self.mcp {
                return manager.call(name, args, &ctx).await;
            }
        }
        self.registry
            .execute(name, ctx, args)
            .await
            .map_err(|error| gate_error_from_tool(name, error))
    }

    async fn execute_approved(
        &self,
        approval_id: Uuid,
        claims: ExecutionClaims,
        name: &str,
        args: Value,
        expected_hash: String,
        ctx: ToolContext,
    ) -> Result<ToolOutput, GateError> {
        // Re-verify execution token hasn't expired during slow human
        // approval (fail closed).
        if claims.exp <= Utc::now().timestamp() {
            return Err(GateError::new("unauthorized", "execution token expired"));
        }
        let target = resource_from_args(&args);
        self.recheck_for_execution(
            approval_id,
            &claims,
            name,
            &args,
            target.as_deref(),
            &expected_hash,
        )
        .await?;
        // No payload mutation between approval + execution.
        let executed_args = args.clone();
        let approvals = self.approvals.clone();
        let result = self.execute_inner(name, ctx, executed_args.clone()).await;
        let _ = approvals;
        result
    }

    async fn recheck_for_execution(
        &self,
        approval_id: Uuid,
        claims: &ExecutionClaims,
        name: &str,
        args: &Value,
        target: Option<&str>,
        expected_hash: &str,
    ) -> Result<(), GateError> {
        let Some(approvals_repo) = &self.approvals else {
            return Err(GateError::new(
                "approval_denied",
                "approvals are unavailable",
            ));
        };
        let approval = approvals_repo
            .get(approval_id)
            .await
            .map_err(|_| GateError::new("approval_denied", "approval lookup failed"))?
            .ok_or_else(|| GateError::new("approval_denied", "approval not found"))?;

        check_approval_matches(&approval, claims, name, args, target, expected_hash)?;

        // Re-validate repo expiry + status (get() lazily expires).
        let approval = approvals_repo
            .get(approval_id)
            .await
            .map_err(|_| GateError::new("approval_denied", "approval lookup failed"))?
            .ok_or_else(|| GateError::new("approval_denied", "approval not found"))?;
        check_approval_matches(&approval, claims, name, args, target, expected_hash)?;

        // Current agent + task + assignment + instance + permission
        // rechecks against immutable args; no payload mutation.
        let assignment = self
            .repo
            .agent_tool(claims.agent_id, name)
            .await
            .map_err(|_| GateError::new("tool_unavailable", "assignment lookup failed"))?
            .filter(|a| a.enabled);
        if assignment.is_none() {
            return Err(GateError::new(
                "tool_not_assigned",
                "tool is not assigned to this agent",
            ));
        }
        let registered_enabled = self
            .repo
            .find_by_key(name)
            .await
            .map_err(|_| GateError::new("tool_unavailable", "registry lookup failed"))?
            .is_some_and(|record| record.enabled);
        if !registered_enabled {
            return Err(GateError::new("tool_disabled", "tool is disabled"));
        }
        if name == "shell.exec" && !self.instance.shell_enabled {
            return Err(GateError::new("tool_disabled", "shell.exec is disabled"));
        }
        let descriptor = self
            .resolve_descriptor(name)
            .ok_or_else(|| GateError::new("tool_not_found", "tool is not registered"))?;

        let agent_config = if let Some(agents) = &self.agents {
            let agent = agents
                .get(claims.agent_id)
                .await
                .map_err(|_| GateError::new("tool_unavailable", "agent lookup failed"))?
                .ok_or_else(|| GateError::new("tool_not_assigned", "agent not found"))?;
            if agent.status != ishtar_domain::agent::AgentStatus::Active {
                return Err(GateError::new("agent_not_active", "agent is not active"));
            }
            agent.config()
        } else {
            ishtar_domain::agent::AgentConfig::default()
        };

        if let Some(tasks) = &self.tasks {
            if tasks.is_cancelled(claims.task_id).await {
                return Err(GateError::new("approval_cancelled", "task was cancelled"));
            }
            if let Ok(Some(snapshot)) = tasks.snapshot(claims.task_id).await {
                if snapshot.agent_id != claims.agent_id {
                    return Err(GateError::new("permission_denied", "task agent mismatch"));
                }
                if snapshot.budget_exhausted {
                    return Err(GateError::new("permission_denied", "task budget exhausted"));
                }
            } else if tasks
                .task_status(claims.task_id)
                .await
                .ok()
                .flatten()
                .is_none()
            {
                return Err(GateError::new("approval_denied", "task no longer exists"));
            }
        }

        let mut permissions: Vec<ishtar_core::permission::Permission> = Vec::new();
        if let Some(repo) = &self.permissions
            && let Ok(mut rows) = repo.list_for_agent(claims.agent_id).await
        {
            permissions.append(&mut rows);
        }
        let instance_tool_disabled = self.instance.denied_tools.iter().any(|k| k == name)
            || (name == "shell.exec" && !self.instance.shell_enabled);
        let evaluation = PermissionEngine::new(self.instance.clone(), permissions)
            .with_registered_enabled_assigned(true)
            .with_instance_tool_disabled(instance_tool_disabled)
            .evaluate(PolicyInput {
                agent: &agent_config,
                tool: &descriptor,
                resource: target,
                args,
            });
        if evaluation == Effect::Deny {
            return Err(GateError::new("permission_denied", "permission denied"));
        }
        Ok(())
    }
}

async fn resume_task_after_approval(
    tasks: Option<&Arc<dyn ApprovalTaskPort>>,
    task_id: Uuid,
    approval_id: Uuid,
    decision: &str,
) {
    let Some(tasks) = tasks else { return };
    let _ = tasks
        .resume_waiting_approval(
            task_id,
            serde_json::json!({
                "approval_id": approval_id,
                "decision": decision,
            }),
        )
        .await;
}

fn check_approval_matches(
    approval: &Approval,
    claims: &ExecutionClaims,
    name: &str,
    args: &Value,
    target: Option<&str>,
    expected_hash: &str,
) -> Result<(), GateError> {
    if approval.status == ApprovalStatus::Rejected {
        return Err(GateError::new("approval_denied", "approval rejected"));
    }
    if approval.status == ApprovalStatus::Expired {
        return Err(GateError::new("approval_expired", "approval expired"));
    }
    if approval.status != ApprovalStatus::Approved {
        // Rejected handled; cancelled recorded as rejected reason.
        if approval
            .reason
            .as_deref()
            .is_some_and(|reason| reason == "cancelled")
        {
            return Err(GateError::new("approval_cancelled", "approval cancelled"));
        }
        return Err(GateError::new("approval_denied", "approval not approved"));
    }
    if approval.expires_at <= Utc::now() {
        return Err(GateError::new("approval_expired", "approval expired"));
    }
    // Bind exactly: agent / task / tool / args / target.
    if approval.agent_id != claims.agent_id
        || approval.task_id != claims.task_id
        || approval.action != name
    {
        return Err(GateError::new(
            "approval_denied",
            "approval binding mismatch",
        ));
    }
    // No payload mutation; args equal stored payload; `_execution_token`
    // was stripped before approval; nothing was injected.
    if scrub_execution_token(&approval.payload) != scrub_execution_token(args) {
        return Err(GateError::new("approval_denied", "payload changed"));
    }
    let stored_target = approval.target.as_deref();
    if stored_target != target {
        return Err(GateError::new("approval_denied", "target changed"));
    }
    // Recompute payload hash from immutable args + current ids + tool
    // + target + exactly stored payload.
    let recomputed = payload_hash(claims.agent_id, claims.task_id, name, args, target);
    if approval.payload_hash != recomputed || approval.payload_hash != expected_hash {
        return Err(GateError::new("approval_denied", "payload hash mismatch"));
    }
    // Verify hash against *stored* payload + stored target as well.
    let recomputed_stored = payload_hash(
        claims.agent_id,
        claims.task_id,
        name,
        &scrub_execution_token(&approval.payload),
        approval.target.as_deref(),
    );
    if approval.payload_hash != recomputed_stored {
        return Err(GateError::new(
            "approval_denied",
            "stored payload hash mismatch",
        ));
    }
    Ok(())
}

impl std::fmt::Debug for McpToolGateway {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpToolGateway").finish_non_exhaustive()
    }
}

/// Step 1+2 of the gate: authenticate + strip `_execution_token`.
pub fn authenticate(
    _tool_name: &str,
    args: Value,
    signer: &TokenSigner,
    now_unix: i64,
) -> Result<(ExecutionClaims, Value), GateError> {
    let unauthorized = |message: &str| GateError::new("unauthorized", message.to_owned());
    let mut object = match args {
        Value::Object(object) => object,
        _ => return Err(unauthorized("missing execution token")),
    };
    let Some(Value::String(token)) = object.remove(EXECUTION_TOKEN_ARG) else {
        return Err(unauthorized("missing execution token"));
    };
    let claims = signer
        .verify(&token, now_unix)
        .map_err(|error| unauthorized(&error.to_string()))?;
    Ok((claims, Value::Object(object)))
}

fn gate_error_from_tool(key: &str, error: ToolError) -> GateError {
    let _ = key;
    GateError::new(error.code(), error.to_string())
}

/// `Risk` re-export convenience for approval creation.
pub fn risk_str(risk: Risk) -> &'static str {
    risk.as_str()
}

/// `DateTime` convenience.
pub fn expires_at_default() -> DateTime<Utc> {
    Utc::now() + chrono::Duration::minutes(APPROVAL_TTL_MINUTES)
}

#[cfg(test)]
mod tests {
    use uuid::Uuid;

    use super::*;

    #[test]
    fn authenticate_strips_token_before_anything_else() {
        let signer = TokenSigner::new(b"k");
        let claims = ExecutionClaims {
            execution_id: Uuid::now_v7(),
            task_id: Uuid::now_v7(),
            agent_id: Uuid::now_v7(),
            project_id: None,
            exp: 2_000,
        };
        let token = signer.sign(&claims);
        let args = serde_json::json!({ EXECUTION_TOKEN_ARG: token, "skill_id": 7 });
        let (verified, stripped) = authenticate("get_skill", args, &signer, 1_000).unwrap();
        assert_eq!(verified, claims);
        assert_eq!(stripped, serde_json::json!({ "skill_id": 7 }));
        assert!(!stripped.to_string().contains(EXECUTION_TOKEN_ARG));
    }

    #[test]
    fn authenticate_rejects_missing_bad_and_expired_tokens_as_unauthorized() {
        let signer = TokenSigner::new(b"k");
        for args in [
            serde_json::json!({}),
            serde_json::json!({ EXECUTION_TOKEN_ARG: "junk" }),
            serde_json::json!({ EXECUTION_TOKEN_ARG: 42 }),
            serde_json::json!([]),
        ] {
            let error = authenticate("x", args, &signer, 0).unwrap_err();
            assert_eq!(error.code, "unauthorized");
        }
        let expired = signer.sign(&ExecutionClaims {
            execution_id: Uuid::now_v7(),
            task_id: Uuid::now_v7(),
            agent_id: Uuid::now_v7(),
            project_id: None,
            exp: 10,
        });
        let error = authenticate(
            "x",
            serde_json::json!({ EXECUTION_TOKEN_ARG: expired }),
            &signer,
            10,
        )
        .unwrap_err();
        assert_eq!(error.code, "unauthorized");
    }
}
