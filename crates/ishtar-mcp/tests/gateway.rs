//! AGT-03 MCP gate tests: token-before-args authentication, stripping,
//! assignment enforcement, restricted-tool refusal, and the mounted
//! `/mcp` HTTP surface (bearer + initialize/tools/list/tools/call).

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    AgentPage, AgentRepoError, AgentRepository, AgentToolAssignment, NewToolRecord, RepoError,
    Risk, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput, ToolRecord,
    ToolRepository,
};
use ishtar_domain::agent::{Agent, AgentStatus, MemoryScope};
use ishtar_mcp::tools::EXECUTION_TOKEN_ARG;
use ishtar_mcp::{McpToolGateway, TokenSigner, mcp_router};
use ishtar_tools::ToolRegistry;
use serde_json::{Value, json};
use tokio::sync::Mutex;
use tower::ServiceExt;
use uuid::Uuid;

const NOW: i64 = 1_700_000_000;

// ---------- fake test tool ----------

struct RecordingTool {
    descriptor: ToolDescriptor,
    seen_args: Arc<Mutex<Vec<Value>>>,
}

#[async_trait]
impl ToolExecutor for RecordingTool {
    fn descriptor(&self) -> &ToolDescriptor {
        &self.descriptor
    }
    async fn execute(&self, _ctx: ToolContext, args: Value) -> Result<ToolOutput, ToolError> {
        self.seen_args.lock().await.push(args.clone());
        Ok(ToolOutput::new(json!({ "echo": args, "ok": true })))
    }
}

fn descriptor(key: &str, risk: Risk) -> ToolDescriptor {
    ToolDescriptor {
        key: key.to_owned(),
        name: key.to_owned(),
        description: format!("test tool {key}"),
        input_schema: json!({
            "type": "object",
            "properties": { "name": {"type": "string"} },
            "required": ["name"],
            "additionalProperties": false,
        }),
        output_schema: json!({
            "type": "object",
            "properties": { "echo": {"type": "object"}, "ok": {"type": "boolean"} },
            "required": ["echo", "ok"],
            "additionalProperties": false,
        }),
        risk,
        timeout: Duration::from_secs(5),
    }
}

// ---------- fake repository ----------

#[derive(Default)]
struct FakeToolRepo {
    assignments: Mutex<BTreeMap<(Uuid, String), bool>>,
}

#[async_trait]
impl ToolRepository for FakeToolRepo {
    async fn upsert(&self, _new: NewToolRecord) -> Result<ToolRecord, RepoError> {
        Err(RepoError::Database("unused".to_owned()))
    }
    async fn list(&self, _enabled_only: bool) -> Result<Vec<ToolRecord>, RepoError> {
        Ok(vec![])
    }
    async fn find_by_key(&self, key: &str) -> Result<Option<ToolRecord>, RepoError> {
        Ok(Some(ToolRecord {
            id: Uuid::now_v7(),
            descriptor: descriptor(key, Risk::Low),
            handler: key.to_owned(),
            enabled: true,
            created_at: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
        }))
    }
    async fn set_enabled(&self, _key: &str, _enabled: bool) -> Result<ToolRecord, RepoError> {
        Err(RepoError::Database("unused".to_owned()))
    }
    async fn assign(
        &self,
        agent_id: Uuid,
        tool_id: Uuid,
        config: Value,
        enabled: bool,
    ) -> Result<AgentToolAssignment, RepoError> {
        Ok(AgentToolAssignment {
            agent_id,
            tool_id,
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
        agent_id: Uuid,
    ) -> Result<Vec<AgentToolAssignment>, RepoError> {
        let mut out = Vec::new();
        for ((agent, key), enabled) in self.assignments.lock().await.iter() {
            if *agent == agent_id {
                out.push(AgentToolAssignment {
                    agent_id,
                    tool_id: Uuid::now_v7(),
                    tool_key: key.clone(),
                    config: json!({}),
                    enabled: *enabled,
                });
            }
        }
        Ok(out)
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

// ---------- fake agent repository ----------

struct FakeAgents {
    agent: Agent,
}

#[async_trait]
impl AgentRepository for FakeAgents {
    async fn create(
        &self,
        _config: ishtar_domain::agent::AgentConfig,
    ) -> Result<Agent, AgentRepoError> {
        Err(AgentRepoError::Database("unused".to_owned()))
    }
    async fn get(&self, _id: Uuid) -> Result<Option<Agent>, AgentRepoError> {
        Ok(Some(self.agent.clone()))
    }
    async fn list(
        &self,
        _status: Option<AgentStatus>,
        _cursor: Option<Uuid>,
        _limit: u32,
    ) -> Result<AgentPage, AgentRepoError> {
        Err(AgentRepoError::Database("unused".to_owned()))
    }
    async fn update(
        &self,
        _id: Uuid,
        _expected_version: i32,
        _config: ishtar_domain::agent::AgentConfig,
    ) -> Result<Agent, AgentRepoError> {
        Err(AgentRepoError::Database("unused".to_owned()))
    }
    async fn set_status(
        &self,
        _id: Uuid,
        _expected_version: Option<i32>,
        _status: AgentStatus,
    ) -> Result<Agent, AgentRepoError> {
        Err(AgentRepoError::Database("unused".to_owned()))
    }
    async fn list_versions(
        &self,
        _id: Uuid,
    ) -> Result<Vec<ishtar_domain::agent::AgentSnapshot>, AgentRepoError> {
        Ok(vec![])
    }
}

fn agent_with(status: AgentStatus, id: Uuid) -> Agent {
    let epoch = DateTime::<Utc>::from_timestamp(0, 0).expect("epoch");
    Agent {
        id,
        name: "Gate Agent".to_owned(),
        description: None,
        role: None,
        instructions: "Do gated things.".to_owned(),
        model_provider: None,
        model_id: None,
        skill_ids: vec![7],
        memory_scope: MemoryScope::Project,
        permissions: json!({}),
        limits: json!({}),
        status,
        version: 1,
        created_at: epoch,
        updated_at: epoch,
    }
}

// ---------- harness ----------

struct Harness {
    gateway: Arc<McpToolGateway>,
    registry: Arc<ToolRegistry>,
    repo: Arc<dyn ToolRepository>,
    signer: TokenSigner,
    agent_id: Uuid,
    task_id: Uuid,
    execution_id: Uuid,
    seen_args: Arc<Mutex<Vec<Value>>>,
}

async fn harness(assigned: &[(&str, bool)]) -> Harness {
    let seen_args = Arc::new(Mutex::new(Vec::new()));
    let mut registry = ToolRegistry::new();
    registry
        .register(Arc::new(RecordingTool {
            descriptor: descriptor("artifact.create", Risk::Low),
            seen_args: seen_args.clone(),
        }))
        .unwrap();
    registry
        .register(Arc::new(RecordingTool {
            descriptor: descriptor("filesystem.write", Risk::High),
            seen_args: seen_args.clone(),
        }))
        .unwrap();
    let signer = TokenSigner::new(b"gate-key");
    let agent_id = Uuid::now_v7();
    let repo = Arc::new(FakeToolRepo::default());
    for (key, enabled) in assigned {
        repo.assignments
            .lock()
            .await
            .insert((agent_id, (*key).to_owned()), *enabled);
    }
    let registry = Arc::new(registry);
    let repo: Arc<dyn ToolRepository> = repo;
    let gateway = Arc::new(
        McpToolGateway::new(registry.clone(), repo.clone(), signer.clone()).with_agents(Arc::new(
            FakeAgents {
                agent: agent_with(AgentStatus::Active, agent_id),
            },
        )),
    );
    Harness {
        gateway,
        registry,
        repo,
        signer,
        agent_id,
        task_id: Uuid::now_v7(),
        execution_id: Uuid::now_v7(),
        seen_args,
    }
}

impl Harness {
    fn token(&self, now: i64, ttl: i64) -> String {
        self.signer.sign_for(
            self.execution_id,
            self.task_id,
            self.agent_id,
            Some(Uuid::now_v7()),
            now,
            ttl,
        )
    }
    fn args(&self, token: &str, name: &str) -> Value {
        json!({ EXECUTION_TOKEN_ARG: token, "name": name })
    }
}

// ---------- gate tests ----------

#[tokio::test]
async fn unassigned_tool_call_is_rejected() {
    let harness = harness(&[]).await;
    let token = harness.token(NOW, 900);
    let error = harness
        .gateway
        .call_tool_at("artifact.create", harness.args(&token, "r.md"), NOW + 1)
        .await
        .unwrap_err();
    assert_eq!(error.code, "tool_not_assigned");
    assert!(harness.seen_args.lock().await.is_empty());
}

#[tokio::test]
async fn disabled_assignment_is_rejected() {
    let harness = harness(&[("artifact.create", false)]).await;
    let token = harness.token(NOW, 900);
    let error = harness
        .gateway
        .call_tool_at("artifact.create", harness.args(&token, "r.md"), NOW + 1)
        .await
        .unwrap_err();
    assert_eq!(error.code, "tool_not_assigned");
}

#[tokio::test]
async fn assigned_call_executes_and_token_never_reaches_executor() {
    let harness = harness(&[("artifact.create", true)]).await;
    let token = harness.token(NOW, 900);
    let output = harness
        .gateway
        .call_tool_at("artifact.create", harness.args(&token, "r.md"), NOW + 1)
        .await
        .unwrap();
    assert_eq!(output.value["ok"], true);
    let seen = harness.seen_args.lock().await;
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0], json!({ "name": "r.md" }));
    assert!(!seen[0].to_string().contains(EXECUTION_TOKEN_ARG));
    assert!(!seen[0].to_string().contains(&token));
}

#[tokio::test]
async fn bad_token_is_rejected_before_args_validation_and_assignment() {
    let harness = harness(&[]).await;
    // Bad token + invalid args (missing required "name") + unassigned:
    // the answer must be unauthorized, proving token validation ran
    // before schema validation and before the assignment lookup.
    let error = harness
        .gateway
        .call_tool_at(
            "artifact.create",
            json!({ EXECUTION_TOKEN_ARG: "forged" }),
            NOW,
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, "unauthorized");
    assert!(harness.seen_args.lock().await.is_empty());
}

#[tokio::test]
async fn expired_token_is_rejected() {
    let harness = harness(&[("artifact.create", true)]).await;
    let token = harness.token(NOW, 60);
    let error = harness
        .gateway
        .call_tool_at("artifact.create", harness.args(&token, "r.md"), NOW + 60)
        .await
        .unwrap_err();
    assert_eq!(error.code, "unauthorized");
    let error = harness
        .gateway
        .call_tool_at("artifact.create", harness.args(&token, "r.md"), NOW + 600)
        .await
        .unwrap_err();
    assert_eq!(error.code, "unauthorized");
    assert!(harness.seen_args.lock().await.is_empty());
}

#[tokio::test]
async fn high_risk_tool_without_approvals_is_denied() {
    let harness = harness(&[("filesystem.write", true)]).await;
    let token = harness.token(NOW, 900);
    let error = harness
        .gateway
        .call_tool_at("filesystem.write", harness.args(&token, "r.md"), NOW + 1)
        .await
        .unwrap_err();
    assert_eq!(error.code, "approval_denied");
    assert!(harness.seen_args.lock().await.is_empty());
}

#[tokio::test]
async fn paused_agent_is_rejected_at_the_gate() {
    let harness = harness(&[("artifact.create", true)]).await;
    let gateway = McpToolGateway::new(
        harness.registry.clone(),
        harness.repo.clone(),
        harness.signer.clone(),
    )
    .with_agents(Arc::new(FakeAgents {
        agent: agent_with(AgentStatus::Paused, harness.agent_id),
    }));
    let token = harness.token(NOW, 900);
    let error = gateway
        .call_tool_at("artifact.create", harness.args(&token, "r.md"), NOW + 1)
        .await
        .unwrap_err();
    assert_eq!(error.code, "agent_not_active");
}

#[test]
fn presented_schema_augments_token_but_registry_schema_stays_clean() {
    let presented = ishtar_mcp::augment_schema(&descriptor("x", Risk::Low).input_schema);
    let required = presented["required"].as_array().unwrap();
    assert!(
        required
            .iter()
            .any(|v| v.as_str() == Some(EXECUTION_TOKEN_ARG))
    );
    assert!(presented["properties"][EXECUTION_TOKEN_ARG].is_object());
    let registry_schema = descriptor("x", Risk::Low).input_schema;
    assert!(!registry_schema.to_string().contains(EXECUTION_TOKEN_ARG));
}

// ---------- HTTP surface ----------

fn rpc(method: &str, params: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params })
}

async fn post_mcp(
    router: axum::Router,
    body: Value,
    bearer: Option<&str>,
    session_id: Option<&str>,
) -> (u16, Vec<(String, String)>, String) {
    let mut builder = axum::http::Request::builder()
        .method("POST")
        .uri("/mcp")
        .header("host", "127.0.0.1:3001")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(bearer) = bearer {
        builder = builder.header("authorization", format!("Bearer {bearer}"));
    }
    if let Some(session_id) = session_id {
        builder = builder.header("mcp-session-id", session_id);
    }
    let request = builder
        .body(axum::body::Body::from(body.to_string()))
        .unwrap();
    let response = router.oneshot(request).await.unwrap();
    let status = response.status().as_u16();
    let headers = response
        .headers()
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or_default().to_owned()))
        .collect();
    let bytes = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (
        status,
        headers,
        String::from_utf8_lossy(&bytes).into_owned(),
    )
}

#[tokio::test]
async fn http_mcp_requires_bearer_and_gates_calls() {
    let harness = harness(&[("artifact.create", true)]).await;
    let router = mcp_router(harness.gateway.clone(), "instance-secret".to_owned());

    // No bearer -> 401 before any MCP handling.
    let (status, _, _) = post_mcp(router.clone(), rpc("tools/list", json!({})), None, None).await;
    assert_eq!(status, 401);

    // Wrong bearer -> 401.
    let (status, _, _) = post_mcp(
        router.clone(),
        rpc("tools/list", json!({})),
        Some("wrong"),
        None,
    )
    .await;
    assert_eq!(status, 401);

    // Initialize with the instance bearer.
    let (status, headers, body) = post_mcp(
        router.clone(),
        rpc(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "test-client", "version": "0" }
            }),
        ),
        Some("instance-secret"),
        None,
    )
    .await;
    assert_eq!(status, 200, "initialize body: {body}");
    let session_id = headers
        .iter()
        .find(|(k, _)| k == "mcp-session-id")
        .map(|(_, v)| v.clone());
    assert!(session_id.is_some(), "session header missing: {headers:?}");

    // tools/list shows the catalog with the token-augmented schema.
    let (status, _, body) = post_mcp(
        router.clone(),
        rpc("tools/list", json!({})),
        Some("instance-secret"),
        session_id.as_deref(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("artifact.create"), "{body}");
    assert!(body.contains(EXECUTION_TOKEN_ARG), "{body}");

    // tools/call without the execution token -> unauthorized.
    let (status, _, body) = post_mcp(
        router.clone(),
        rpc(
            "tools/call",
            json!({ "name": "artifact.create", "arguments": { "name": "r.md" } }),
        ),
        Some("instance-secret"),
        session_id.as_deref(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("unauthorized"), "{body}");

    // tools/call with an unassigned tool -> tool_not_assigned (the
    // catalog lists it; the gate refuses).
    let now = chrono::Utc::now().timestamp();
    let token = harness.token(now, 900);
    let (status, _, body) = post_mcp(
        router.clone(),
        rpc(
            "tools/call",
            json!({
                "name": "web.search",
                "arguments": { EXECUTION_TOKEN_ARG: token, "name": "x" }
            }),
        ),
        Some("instance-secret"),
        session_id.as_deref(),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("tool_not_assigned"), "{body}");
}
