//! EXT-03 MCP manager tests.
//!
//! Two layers:
//! - Real-Postgres manager lifecycle (add/update/remove, validation,
//!   SSRF, stdio discovery through the fake binary, tool_calls rows,
//!   health transitions, events) via `#[sqlx::test]` scratch DBs.
//! - Gateway integration with in-memory fakes: external tools are
//!   catalogued, unassigned calls denied, assigned+permitted calls
//!   run through the same permission/approval path as built-ins.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    AgentPage, AgentRepoError, AgentRepository, AgentToolAssignment, Approval,
    ApprovalCreateResult, ApprovalDecision, ApprovalDecisionOutcome, ApprovalList,
    ApprovalRepository, ApprovalStatus, ApprovalTaskPort, ApprovalTaskSnapshot, McpServer,
    McpServerRepository, McpServerStatus, McpTransport, NewApproval, NewMcpServer, NewMcpToolCall,
    RepoError, Risk, ToolContext, ToolRepository,
};
use ishtar_database::{MIGRATOR, PgMcpServerRepository, PgToolCallRepository, PgToolRepository};
use ishtar_domain::agent::{Agent, AgentConfig, AgentSnapshot, AgentStatus, MemoryScope};
use ishtar_domain::task::NewTask;
use ishtar_events::EventBus;
use ishtar_mcp::tools::EXECUTION_TOKEN_ARG;
use ishtar_mcp::{McpManager, McpServerPatch, McpToolGateway, TokenSigner};
use ishtar_tools::ToolRegistry;
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

fn fake_bin() -> String {
    env!("CARGO_BIN_EXE_ishtar-fake-mcp-server").to_owned()
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ishtar-ext03-mgr-{tag}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn stdio_config() -> Value {
    json!({
        "command": fake_bin(),
        "args": [],
        "env": { "MY_SECRET": { "secret_ref": "FAKE_KEY" } }
    })
}

fn manager_with(
    repo: Arc<dyn McpServerRepository>,
    tools: Arc<dyn ToolRepository>,
    data: PathBuf,
) -> McpManager {
    McpManager::new(repo, tools, data).with_secret_resolver(|reference| {
        if reference == "FAKE_KEY" {
            Some("resolved-fake-secret".to_owned())
        } else {
            None
        }
    })
}

async fn pg_manager(pool: PgPool, tag: &str) -> (McpManager, Arc<PgToolRepository>) {
    MIGRATOR.run(&pool).await.unwrap();
    let tools = Arc::new(PgToolRepository::new(pool.clone()));
    let repo: Arc<dyn McpServerRepository> = Arc::new(PgMcpServerRepository::new(pool.clone()));
    let tools_dyn: Arc<dyn ToolRepository> = tools.clone();
    (manager_with(repo, tools_dyn, scratch_dir(tag)), tools)
}

async fn seed_execution(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
    let agent_id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'Ext03 Agent', 'Do it.')")
        .bind(agent_id)
        .execute(pool)
        .await
        .unwrap();
    let project_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO projects (id, name, instructions) VALUES ($1, 'Proj', 'Instructions.')",
    )
    .bind(project_id)
    .execute(pool)
    .await
    .unwrap();
    let task = ishtar_database::PgTaskRepository::new(pool.clone(), EventBus::new())
        .create(NewTask {
            project_id: Some(project_id),
            agent_id,
            parent_task_id: None,
            objective: "ext03".to_owned(),
            success_criteria: json!({}),
            budget: json!({}),
            priority: 0,
            idempotency_key: None,
        })
        .await
        .unwrap();
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO executions (id, task_id, attempt, status) VALUES ($1, $2, 1, 'RUNNING')",
    )
    .bind(execution_id)
    .bind(task.id)
    .execute(pool)
    .await
    .unwrap();
    (agent_id, task.id, execution_id)
}

fn tool_ctx(agent_id: Uuid, task_id: Uuid, execution_id: Uuid) -> ToolContext {
    ToolContext {
        agent_id: Some(agent_id),
        task_id: Some(task_id),
        execution_id: Some(execution_id),
        ..ToolContext::default()
    }
}

// ======================= real-Postgres lifecycle =======================

#[sqlx::test]
async fn migration_tail_is_22_and_mcp_schema_exists(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let max: i64 = sqlx::query_scalar("SELECT MAX(version) FROM _sqlx_migrations")
        .fetch_one(&pool)
        .await
        .unwrap();
    // Message deletion added 0022_message_deletion after EXT-06's tail.
    assert_eq!(max, 22);
    let table: Option<String> =
        sqlx::query_scalar("SELECT to_regclass('public.mcp_servers')::text")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(table.as_deref(), Some("mcp_servers"));
    let default: Option<String> = sqlx::query_scalar(
        "SELECT column_default FROM information_schema.columns \
         WHERE table_name = 'tool_calls' AND column_name = 'server_name'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        default.unwrap_or_default().contains("ishtar"),
        "server_name default must be 'ishtar'"
    );
    // Built-in tool-call recording keeps the default server_name.
    let (_agent, _task, execution_id) = seed_execution(&pool).await;
    let repo = PgToolCallRepository::new(pool.clone());
    let recorded = repo
        .record_completed(
            execution_id,
            "web.search",
            Some(json!({ "q": "x" })),
            Some(json!({ "ok": true })),
            None,
            Some("medium".to_owned()),
        )
        .await
        .unwrap();
    assert_eq!(recorded.server_name, "ishtar");
}

#[sqlx::test]
async fn add_rejects_raw_secrets_bad_shapes_and_bad_names(pool: PgPool) {
    let (manager, _tools) = pg_manager(pool, "validation").await;

    let bad_configs: Vec<Value> = vec![
        // raw token at top level
        json!({ "command": fake_bin(), "token": "plain-secret" }),
        json!({ "command": fake_bin(), "password": "plain-secret" }),
        json!({ "command": fake_bin(), "api_key": "k" }),
        json!({ "command": fake_bin(), "authorization": "Bearer x" }),
        json!({ "command": fake_bin(), "_execution_token": "x" }),
        json!({ "command": fake_bin(), "execution_token": "x" }),
        json!({ "command": fake_bin(), "approve_always": true }),
        json!({ "command": fake_bin(), "permissions": { "allow": ["*"] } }),
        json!({ "command": fake_bin(), "security": {} }),
        // plaintext env value (must be a secret_ref object)
        json!({ "command": fake_bin(), "env": { "MY_SECRET": "plain-value" } }),
        // env entry object without secret_ref
        json!({ "command": fake_bin(), "env": { "MY_SECRET": { "value": "x" } } }),
        // shell interpreters are never a server command
        json!({ "command": "cmd", "args": ["/c", "node server.js"] }),
        json!({ "command": "sh", "args": ["-c", "node server.js"] }),
        json!({ "command": "powershell", "args": ["-Command", "x"] }),
        // missing command / non-array args / arg too long / NUL
        json!({ "args": [] }),
        json!({ "command": fake_bin(), "args": "not-an-array" }),
        json!({ "command": fake_bin(), "args": ["x".repeat(4096)] }),
        // working_dir escapes the restricted workspace
        json!({ "command": fake_bin(), "working_dir": "C:\\Windows\\Temp\\evil" }),
        json!({ "command": fake_bin(), "working_dir": "../outside" }),
    ];
    for (index, config) in bad_configs.iter().enumerate() {
        let err = manager
            .create(
                &format!("Bad Config {index}"),
                McpTransport::Stdio,
                config.clone(),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err.code.as_str(), "invalid_config" | "validation_error"),
            "case {index} config {config} must be rejected, got {}: {}",
            err.code,
            err.message
        );
    }

    let err = manager
        .create("  ", McpTransport::Stdio, stdio_config())
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_config");
    let err = manager
        .create(&"n".repeat(121), McpTransport::Stdio, stdio_config())
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_config");

    // Nothing was persisted by the rejected creates.
    assert!(manager.list().await.unwrap().is_empty());
}

#[sqlx::test]
async fn http_ssrf_and_url_rules_rejected(pool: PgPool) {
    let (manager, _tools) = pg_manager(pool, "ssrf").await;
    let blocked = [
        "http://localhost:8080/mcp",
        "http://127.0.0.1:8080/mcp",
        "http://[::1]:8080/mcp",
        "http://10.0.0.5/mcp",
        "http://172.16.0.9/mcp",
        "http://192.168.1.10/mcp",
        "http://169.254.169.254/latest/meta-data",
        "http://[fd00::1]/mcp",
        "http://[fe80::1]/mcp",
        "http://0.0.0.0/mcp",
        "http://224.0.0.1/mcp",
        "ftp://example.com/mcp",
        "http://user:pass@93.184.216.34/mcp",
        "http://nonexistent.invalid/mcp",
    ];
    for (index, url) in blocked.iter().enumerate() {
        let err = manager
            .create(
                &format!("Ssrf Case {index}"),
                McpTransport::Http,
                json!({ "url": url }),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.code.as_str(),
                "ssrf_blocked" | "invalid_config" | "web_fetch_dns_failed" | "validation_error"
            ),
            "url {url} must be blocked, got {}: {}",
            err.code,
            err.message
        );
    }
    assert!(manager.list().await.unwrap().is_empty());

    // Raw header/auth values are rejected; only secret refs allowed.
    for config in [
        json!({ "url": "http://93.184.216.34/mcp", "headers": { "X-Key": "raw-value" } }),
        json!({ "url": "http://93.184.216.34/mcp", "secret": "raw" }),
        json!({ "url": "http://93.184.216.34/mcp", "auth_token": "raw" }),
    ] {
        let err = manager
            .create("Header Case", McpTransport::Http, config.clone())
            .await
            .unwrap_err();
        assert_eq!(err.code, "invalid_config", "config {config}");
    }

    // A public literal URL with a secret_ref is accepted (no network
    // happens at add time beyond the SSRF resolution check).
    let created = manager
        .create(
            "Public HTTP",
            McpTransport::Http,
            json!({
                "url": "http://93.184.216.34/mcp",
                "headers": { "X-Api-Key": { "secret_ref": "FAKE_KEY" } },
                "secret_ref": "FAKE_KEY"
            }),
        )
        .await
        .unwrap();
    assert_eq!(created.status, McpServerStatus::Disabled);
    assert_eq!(created.version, 1);
}

#[sqlx::test]
async fn stdio_lifecycle_discover_call_and_tool_calls(pool: PgPool) {
    let (manager, tools) = pg_manager(pool.clone(), "lifecycle").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;

    let server = manager
        .create("Fake Server", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    assert_eq!(server.status, McpServerStatus::Disabled);

    // Duplicate name is a conflict.
    let err = manager
        .create("Fake Server", McpTransport::Stdio, stdio_config())
        .await
        .unwrap_err();
    assert_eq!(err.code, "conflict");

    let connected = manager.connect(server.id).await.unwrap();
    assert_eq!(connected.status, McpServerStatus::Connected);
    assert!(connected.last_error.is_none());

    let discovered = manager.discover(server.id).await.unwrap();
    let caps = &discovered.capabilities;
    let tool_keys: Vec<&str> = caps["tools"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|t| t["key"].as_str())
        .collect();
    assert!(
        tool_keys.contains(&"mcp.fake-server.echo"),
        "capabilities: {caps}"
    );
    assert_eq!(caps["resources"][0]["uri"], "fake://hello");
    assert_eq!(caps["prompts"][0]["name"], "greet");
    assert_eq!(caps["server"]["name"], "fake-external");

    // Generated tools are in the projection: handler mcp, medium risk,
    // enabled, and NOT auto-assigned to any agent.
    let echo = tools
        .find_by_key("mcp.fake-server.echo")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(echo.handler, "mcp");
    assert_eq!(echo.descriptor.risk, Risk::Medium);
    assert!(echo.enabled);
    assert!(
        tools.list_agent_tools(agent_id).await.unwrap().is_empty(),
        "discovery must not auto-assign"
    );

    // Descriptor cache + catalog see the external tool.
    let descriptor = manager
        .descriptor("mcp.fake-server.echo")
        .expect("descriptor");
    assert_eq!(descriptor.risk, Risk::Medium);
    assert!(
        manager
            .catalog()
            .iter()
            .any(|d| d.key == "mcp.fake-server.echo")
    );

    // Direct call: wrapped + scrubbed + env secret resolved into child.
    let ctx = tool_ctx(agent_id, task_id, execution_id);
    let output = manager
        .call(
            "mcp.fake-server.echo",
            json!({ "text": "hi", "_execution_token": "LEAK_ARG" }),
            &ctx,
        )
        .await
        .unwrap();
    assert_eq!(output.value["server"], "Fake Server");
    assert_eq!(output.value["tool"], "echo");
    let text = output.value.to_string();
    assert!(!text.contains("FAKE_SECRET_SENTINEL"), "{text}");
    assert!(!text.contains("resolved-fake-secret"), "{text}");

    let env_out = manager
        .call("mcp.fake-server.env-report", json!({}), &ctx)
        .await
        .unwrap();
    let keys: Vec<&str> = env_out.value["untrusted_data"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        keys.contains(&"MY_SECRET"),
        "resolved env present: {keys:?}"
    );

    // Input schema validation: echo declares text:string.
    let err = manager
        .call("mcp.fake-server.echo", json!({ "text": 42 }), &ctx)
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_args");

    // Truncation through the manager.
    let big = manager
        .call("mcp.fake-server.big", json!({}), &ctx)
        .await
        .unwrap();
    assert!(big.truncated);

    // tool_calls rows: server_name attributed, risk medium, args and
    // result scrubbed of the execution token sentinel.
    let rows: Vec<(String, String, Value, Value)> = sqlx::query_as(
        "SELECT tool_key, risk, args, result FROM tool_calls \
         WHERE execution_id = $1 ORDER BY started_at",
    )
    .bind(execution_id)
    .fetch_all(&pool)
    .await
    .unwrap();
    assert!(rows.len() >= 3, "rows: {rows:?}");
    for (tool_key, risk, args, result) in &rows {
        assert_eq!(risk, "medium");
        assert!(tool_key.starts_with("mcp.fake-server."), "{tool_key}");
        assert!(!args.to_string().contains("LEAK_ARG"), "args {args}");
        assert!(!result.to_string().contains("FAKE_SECRET_SENTINEL"));
    }
    let attributed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tool_calls WHERE server_name = 'Fake Server' AND risk = 'medium'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(attributed >= 3);

    let server_name_of_echo_call: String =
        sqlx::query_scalar("SELECT server_name FROM tool_calls ORDER BY started_at LIMIT 1")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(server_name_of_echo_call, "Fake Server");
}

#[sqlx::test]
async fn update_versioning_and_remove_cascades(pool: PgPool) {
    let (manager, tools) = pg_manager(pool.clone(), "update").await;
    let (agent_id, _task, _exec) = seed_execution(&pool).await;

    let server = manager
        .create("Upd Server", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    manager.connect(server.id).await.unwrap();
    manager.discover(server.id).await.unwrap();

    // Assign the echo tool explicitly.
    let echo = tools
        .find_by_key("mcp.upd-server.echo")
        .await
        .unwrap()
        .unwrap();
    tools
        .assign(agent_id, echo.id, json!({}), true)
        .await
        .unwrap();
    assert_eq!(tools.list_agent_tools(agent_id).await.unwrap().len(), 1);

    // Stale expected_version conflicts; correct one bumps to 2.
    let err = manager
        .update(
            server.id,
            McpServerPatch {
                config: Some(stdio_config()),
                expected_version: Some(99),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "version_conflict");

    // Raw-secret update is rejected and changes nothing.
    let err = manager
        .update(
            server.id,
            McpServerPatch {
                config: Some(json!({ "command": fake_bin(), "env": { "K": "raw-value" } })),
                expected_version: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_config");
    let current = manager.get(server.id).await.unwrap();
    assert_eq!(current.version, 1);

    let updated = manager
        .update(
            server.id,
            McpServerPatch {
                config: Some(stdio_config()),
                expected_version: Some(1),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.version, 2);
    // An identical-config update is a no-op for connectivity: the
    // live client and `connected` status are preserved (only an
    // identity-changing update disconnects, covered below by the
    // rename-rejection + remove flow).
    assert_eq!(updated.status, McpServerStatus::Connected);

    // Colliding rename is rejected.
    manager
        .create("Other Server", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    let err = manager
        .update(
            server.id,
            McpServerPatch {
                name: Some("Other Server".to_owned()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "conflict");

    // Remove: disconnects, deletes generated tools (assignments
    // cascade), deletes the server row.
    manager.connect(server.id).await.unwrap();
    manager.discover(server.id).await.unwrap();
    let echo = tools
        .find_by_key("mcp.upd-server.echo")
        .await
        .unwrap()
        .unwrap();
    tools
        .assign(agent_id, echo.id, json!({}), true)
        .await
        .unwrap();
    manager.remove(server.id).await.unwrap();
    assert!(manager.get(server.id).await.unwrap_err().code == "not_found");
    assert!(
        tools
            .find_by_key("mcp.upd-server.echo")
            .await
            .unwrap()
            .is_none()
    );
    assert!(tools.list_agent_tools(agent_id).await.unwrap().is_empty());
    let err = manager
        .call(
            "mcp.upd-server.echo",
            json!({}),
            &tool_ctx(agent_id, _task, _exec),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "tool_not_found");
}

#[sqlx::test]
async fn health_failure_reconnect_and_periodic_loop(pool: PgPool) {
    let (manager, _tools) = pg_manager(pool.clone(), "health").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let manager = Arc::new(manager);

    let server = manager
        .create("Health Server", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    manager.connect(server.id).await.unwrap();
    manager.discover(server.id).await.unwrap();

    // The `crash` tool kills the child mid-call: transport failure
    // marks the server failed with a scrubbed, bounded last_error.
    let ctx = tool_ctx(agent_id, task_id, execution_id);
    let _ = manager
        .call("mcp.health-server.crash", json!({}), &ctx)
        .await;
    // Give the health pass a moment if the failure was only observed
    // lazily; handle both eager (call) and lazy (health) marking.
    manager.health_check_once().await;
    let after = manager.get(server.id).await.unwrap();
    // Either the call marked it failed and health reconnected it, or
    // health found it failed; in both cases one more pass must heal.
    if after.status == McpServerStatus::Failed {
        manager.health_check_once().await;
    }
    let healed = manager.get(server.id).await.unwrap();
    assert_eq!(healed.status, McpServerStatus::Connected, "{healed:?}");
    assert!(
        healed
            .last_error
            .as_deref()
            .map(|e| e.len() <= 300)
            .unwrap_or(true)
    );
    assert!(
        !healed
            .last_error
            .unwrap_or_default()
            .contains("FAKE_SECRET")
    );

    // Periodic loop: crash again, then let the loop reconnect.
    let _ = manager
        .call("mcp.health-server.crash", json!({}), &ctx)
        .await;
    ishtar_mcp::health::spawn_health_loop_with_interval(
        manager.clone(),
        Duration::from_millis(100),
    );
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        let current = manager.get(server.id).await.unwrap();
        if current.status == McpServerStatus::Connected {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "health loop did not reconnect: {current:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    // Disabled servers are never health-checked or reconnected.
    manager.disable(server.id).await.unwrap();
    manager.health_check_once().await;
    let disabled = manager.get(server.id).await.unwrap();
    assert_eq!(disabled.status, McpServerStatus::Disabled);
    let err = manager.discover(server.id).await.unwrap_err();
    assert_eq!(err.code, "invalid_transition");
}

#[sqlx::test]
async fn connect_failure_marks_failed_and_needs_auth_mapping(pool: PgPool) {
    let (manager, _tools) = pg_manager(pool.clone(), "connfail").await;

    // Nonexistent executable: connect fails, status failed, bounded error.
    let server = manager
        .create(
            "Missing Bin",
            McpTransport::Stdio,
            json!({ "command": "ishtar-ext03-no-such-binary-xyz", "args": [] }),
        )
        .await
        .unwrap();
    let err = manager.connect(server.id).await.unwrap_err();
    assert_eq!(err.code, "tool_unavailable");
    let after = manager.get(server.id).await.unwrap();
    assert_eq!(after.status, McpServerStatus::Failed);
    let last = after.last_error.expect("last_error recorded");
    assert!(last.len() <= 300, "{last}");
    assert!(!last.contains("solution"));

    // HTTP with an unresolved auth secret_ref: needs_auth, no network.
    let http = manager
        .create(
            "Needs Auth",
            McpTransport::Http,
            json!({
                "url": "http://93.184.216.34/mcp",
                "secret_ref": "MISSING_REF"
            }),
        )
        .await
        .unwrap();
    let result = manager.connect(http.id).await;
    assert!(result.is_err());
    let after = manager.get(http.id).await.unwrap();
    assert_eq!(after.status, McpServerStatus::NeedsAuth, "{after:?}");

    // test() is ephemeral: it does not persist a status change.
    let stdio = manager
        .create("Testable", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    let tested = manager.test(stdio.id).await.unwrap();
    assert!(tested.ok, "{tested:?}");
    assert!(tested.tool_count >= 5);
    let after = manager.get(stdio.id).await.unwrap();
    assert_eq!(after.status, McpServerStatus::Disabled);
}

#[sqlx::test]
async fn events_are_emitted_scrubbed(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let tools = Arc::new(PgToolRepository::new(pool.clone()));
    let repo: Arc<dyn McpServerRepository> = Arc::new(PgMcpServerRepository::new(pool.clone()));
    let tools_dyn: Arc<dyn ToolRepository> = tools.clone();
    let bus = EventBus::new();
    let events = Arc::new(ishtar_events::PgEventStore::new(pool.clone(), bus));
    let manager = manager_with(repo, tools_dyn, scratch_dir("events")).with_events(events.clone());

    let server = manager
        .create("Event Server", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    manager.enable(server.id).await.unwrap();
    manager.discover(server.id).await.unwrap();
    manager.test(server.id).await.unwrap();
    manager.disable(server.id).await.unwrap();
    manager.remove(server.id).await.unwrap();

    let rows: Vec<(String, Value)> =
        sqlx::query_as("SELECT type, payload FROM events WHERE type LIKE 'mcp.%' ORDER BY seq")
            .fetch_all(&pool)
            .await
            .unwrap();
    let types: Vec<&str> = rows.iter().map(|(t, _)| t.as_str()).collect();
    for expected in [
        "mcp.server.created",
        "mcp.server.enabled",
        "mcp.server.connected",
        "mcp.server.discovered",
        "mcp.server.tested",
        "mcp.server.disabled",
        "mcp.server.removed",
    ] {
        assert!(types.contains(&expected), "missing {expected} in {types:?}");
    }
    for (_type, payload) in &rows {
        let text = payload.to_string();
        assert!(!text.contains("FAKE_KEY"), "event leaks secret ref: {text}");
        assert!(
            !text.contains("resolved-fake-secret"),
            "event leaks secret: {text}"
        );
        assert!(!text.contains("secret_ref"), "event payload: {text}");
    }
    let _ = events;
}

// ======================= in-memory gateway integration =======================

#[derive(Default)]
struct MemMcpRepo {
    servers: Mutex<BTreeMap<Uuid, McpServer>>,
    tool_calls: Mutex<Vec<NewMcpToolCall>>,
    deleted_tools: Mutex<Vec<String>>,
}

#[async_trait]
impl McpServerRepository for MemMcpRepo {
    async fn create(&self, new: NewMcpServer) -> Result<McpServer, RepoError> {
        let mut servers = self.servers.lock().await;
        if servers.values().any(|s| s.name == new.name) {
            return Err(RepoError::Conflict("duplicate name".into()));
        }
        let now = Utc::now();
        let server = McpServer {
            id: Uuid::now_v7(),
            name: new.name,
            transport: new.transport,
            config: new.config,
            status: McpServerStatus::Disabled,
            capabilities: json!({}),
            last_error: None,
            version: 1,
            created_at: now,
            updated_at: now,
        };
        servers.insert(server.id, server.clone());
        Ok(server)
    }
    async fn get(&self, id: Uuid) -> Result<Option<McpServer>, RepoError> {
        Ok(self.servers.lock().await.get(&id).cloned())
    }
    async fn get_by_name(&self, name: &str) -> Result<Option<McpServer>, RepoError> {
        Ok(self
            .servers
            .lock()
            .await
            .values()
            .find(|s| s.name == name)
            .cloned())
    }
    async fn list(&self) -> Result<Vec<McpServer>, RepoError> {
        Ok(self.servers.lock().await.values().cloned().collect())
    }
    async fn update(
        &self,
        id: Uuid,
        name: &str,
        transport: McpTransport,
        config: &Value,
        expected_version: Option<i32>,
    ) -> Result<McpServer, RepoError> {
        let mut servers = self.servers.lock().await;
        if servers.values().any(|s| s.id != id && s.name == name) {
            return Err(RepoError::Conflict("duplicate name".into()));
        }
        let server = servers.get_mut(&id).ok_or(RepoError::NotFound)?;
        if let Some(expected) = expected_version
            && expected != server.version
        {
            return Err(RepoError::VersionConflict {
                expected,
                current: server.version,
            });
        }
        server.name = name.to_owned();
        server.transport = transport;
        server.config = config.clone();
        server.version += 1;
        server.updated_at = Utc::now();
        Ok(server.clone())
    }
    async fn transition(
        &self,
        id: Uuid,
        from: &[McpServerStatus],
        to: McpServerStatus,
        last_error: Option<&str>,
        capabilities: Option<&Value>,
    ) -> Result<Option<McpServer>, RepoError> {
        let mut servers = self.servers.lock().await;
        let Some(server) = servers.get_mut(&id) else {
            return Ok(None);
        };
        if !from.contains(&server.status) {
            return Ok(None);
        }
        server.status = to;
        server.last_error = last_error.map(str::to_owned);
        if let Some(capabilities) = capabilities {
            server.capabilities = capabilities.clone();
        }
        server.updated_at = Utc::now();
        Ok(Some(server.clone()))
    }
    async fn update_status(
        &self,
        id: Uuid,
        to: McpServerStatus,
        last_error: Option<&str>,
        capabilities: Option<&Value>,
    ) -> Result<McpServer, RepoError> {
        let mut servers = self.servers.lock().await;
        let server = servers.get_mut(&id).ok_or(RepoError::NotFound)?;
        server.status = to;
        server.last_error = last_error.map(str::to_owned);
        if let Some(capabilities) = capabilities {
            server.capabilities = capabilities.clone();
        }
        server.updated_at = Utc::now();
        Ok(server.clone())
    }
    async fn delete(&self, id: Uuid) -> Result<bool, RepoError> {
        Ok(self.servers.lock().await.remove(&id).is_some())
    }
    async fn delete_tools(&self, keys: &[String]) -> Result<(), RepoError> {
        self.deleted_tools.lock().await.extend(keys.iter().cloned());
        Ok(())
    }
    async fn record_tool_call(&self, call: NewMcpToolCall) -> Result<(), RepoError> {
        self.tool_calls.lock().await.push(call);
        Ok(())
    }
}

#[derive(Default)]
struct FakeToolRepo {
    records: Mutex<BTreeMap<String, ishtar_core::ports::ToolRecord>>,
    assignments: Mutex<BTreeMap<(Uuid, String), bool>>,
}

#[async_trait]
impl ToolRepository for FakeToolRepo {
    async fn upsert(
        &self,
        new: ishtar_core::ports::NewToolRecord,
    ) -> Result<ishtar_core::ports::ToolRecord, RepoError> {
        let mut records = self.records.lock().await;
        let key = new.descriptor.key.clone();
        let existing = records.get(&key);
        let record = ishtar_core::ports::ToolRecord {
            id: existing.map(|r| r.id).unwrap_or_else(Uuid::now_v7),
            enabled: existing.map(|r| r.enabled).unwrap_or(new.enabled),
            descriptor: new.descriptor,
            handler: new.handler,
            created_at: existing.map(|r| r.created_at).unwrap_or_else(Utc::now),
        };
        records.insert(key, record.clone());
        Ok(record)
    }
    async fn list(
        &self,
        enabled_only: bool,
    ) -> Result<Vec<ishtar_core::ports::ToolRecord>, RepoError> {
        Ok(self
            .records
            .lock()
            .await
            .values()
            .filter(|r| !enabled_only || r.enabled)
            .cloned()
            .collect())
    }
    async fn find_by_key(
        &self,
        key: &str,
    ) -> Result<Option<ishtar_core::ports::ToolRecord>, RepoError> {
        Ok(self.records.lock().await.get(key).cloned())
    }
    async fn set_enabled(
        &self,
        key: &str,
        enabled: bool,
    ) -> Result<ishtar_core::ports::ToolRecord, RepoError> {
        let mut records = self.records.lock().await;
        let record = records.get_mut(key).ok_or(RepoError::NotFound)?;
        record.enabled = enabled;
        Ok(record.clone())
    }
    async fn assign(
        &self,
        agent_id: Uuid,
        tool_id: Uuid,
        config: Value,
        enabled: bool,
    ) -> Result<AgentToolAssignment, RepoError> {
        let records = self.records.lock().await;
        let record = records
            .values()
            .find(|r| r.id == tool_id)
            .ok_or(RepoError::NotFound)?;
        let key = record.descriptor.key.clone();
        drop(records);
        self.assignments
            .lock()
            .await
            .insert((agent_id, key.clone()), enabled);
        Ok(AgentToolAssignment {
            agent_id,
            tool_id,
            tool_key: key,
            config,
            enabled,
        })
    }
    async fn unassign(&self, agent_id: Uuid, tool_id: Uuid) -> Result<bool, RepoError> {
        let records = self.records.lock().await;
        let Some(record) = records.values().find(|r| r.id == tool_id).cloned() else {
            return Ok(false);
        };
        drop(records);
        Ok(self
            .assignments
            .lock()
            .await
            .remove(&(agent_id, record.descriptor.key))
            .is_some())
    }
    async fn list_agent_tools(
        &self,
        agent_id: Uuid,
    ) -> Result<Vec<AgentToolAssignment>, RepoError> {
        let records = self.records.lock().await;
        let mut out = Vec::new();
        for ((agent, key), enabled) in self.assignments.lock().await.iter() {
            if *agent == agent_id
                && let Some(record) = records.get(key)
            {
                out.push(AgentToolAssignment {
                    agent_id,
                    tool_id: record.id,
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
        let records = self.records.lock().await;
        Ok(match (enabled, records.get(tool_key)) {
            (Some(enabled), Some(record)) => Some(AgentToolAssignment {
                agent_id,
                tool_id: record.id,
                tool_key: tool_key.to_owned(),
                config: json!({}),
                enabled,
            }),
            _ => None,
        })
    }
}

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
    async fn list_versions(&self, _id: Uuid) -> Result<Vec<AgentSnapshot>, AgentRepoError> {
        Ok(vec![])
    }
}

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

struct FakeTasks {
    agent_id: Uuid,
    budget_exhausted: Mutex<bool>,
}

#[async_trait]
impl ApprovalTaskPort for FakeTasks {
    async fn snapshot(&self, task_id: Uuid) -> Result<Option<ApprovalTaskSnapshot>, String> {
        Ok(Some(ApprovalTaskSnapshot {
            task_id,
            agent_id: self.agent_id,
            status: "RUNNING".into(),
            budget_exhausted: *self.budget_exhausted.lock().await,
            ..Default::default()
        }))
    }
    async fn task_status(&self, _task_id: Uuid) -> Result<Option<String>, String> {
        Ok(Some("RUNNING".into()))
    }
    async fn enter_waiting_approval(&self, _task_id: Uuid, _detail: Value) -> Result<(), String> {
        Ok(())
    }
    async fn resume_waiting_approval(&self, _task_id: Uuid, _detail: Value) -> Result<(), String> {
        Ok(())
    }
    async fn is_cancelled(&self, _task_id: Uuid) -> bool {
        false
    }
}

struct GatewayHarness {
    gateway: Arc<McpToolGateway>,
    tool_repo: Arc<FakeToolRepo>,
    mcp_repo: Arc<MemMcpRepo>,
    approvals: Arc<MemApprovals>,
    tasks: Arc<FakeTasks>,
    signer: TokenSigner,
    agent_id: Uuid,
    task_id: Uuid,
    execution_id: Uuid,
}

async fn gateway_harness(instance: ishtar_core::permission::InstancePolicy) -> GatewayHarness {
    let agent_id = Uuid::now_v7();
    let task_id = Uuid::now_v7();
    let execution_id = Uuid::now_v7();
    let epoch = DateTime::<Utc>::from_timestamp(0, 0).unwrap();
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
        // Explicit agent allow for the external tool: sufficient for
        // the medium-risk default (Ask) to become Allow; approval
        // and budget tests then force Ask/Deny via instance/task.
        permissions: json!({ "allow": ["mcp.gateway-fake.echo"] }),
        limits: json!({}),
        status: AgentStatus::Active,
        version: 1,
        created_at: epoch,
        updated_at: epoch,
    };
    let tool_repo = Arc::new(FakeToolRepo::default());
    let mcp_repo = Arc::new(MemMcpRepo::default());
    let manager = Arc::new(manager_with(
        mcp_repo.clone(),
        tool_repo.clone(),
        scratch_dir("gateway"),
    ));
    let server = manager
        .create("Gateway Fake", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    manager.connect(server.id).await.unwrap();
    manager.discover(server.id).await.unwrap();

    let approvals = Arc::new(MemApprovals::default());
    let tasks = Arc::new(FakeTasks {
        agent_id,
        budget_exhausted: Mutex::new(false),
    });
    let agents = Arc::new(FakeAgents {
        agent: Mutex::new(agent),
    });
    let signer = TokenSigner::new(b"k");
    let gateway = Arc::new(
        McpToolGateway::new(
            Arc::new(ToolRegistry::new()),
            tool_repo.clone(),
            signer.clone(),
        )
        .with_agents(agents)
        .with_approvals(approvals.clone(), tasks.clone())
        .with_instance_policy(instance)
        .with_mcp(manager.clone()),
    );
    GatewayHarness {
        gateway,
        tool_repo,
        mcp_repo,
        approvals,
        tasks,
        signer,
        agent_id,
        task_id,
        execution_id,
    }
}

impl GatewayHarness {
    fn args(&self, tool_args: Value) -> Value {
        let token = self.signer.sign_for(
            self.execution_id,
            self.task_id,
            self.agent_id,
            None,
            Utc::now().timestamp(),
            900,
        );
        let mut object = tool_args.as_object().cloned().unwrap_or_default();
        object.insert(EXECUTION_TOKEN_ARG.to_owned(), json!(token));
        Value::Object(object)
    }

    async fn pending_approval(&self) -> Option<Approval> {
        let approvals = self.approvals.approvals.lock().await;
        approvals
            .values()
            .filter(|a| a.status == ApprovalStatus::Pending)
            .max_by_key(|a| a.requested_at)
            .cloned()
    }
}

#[tokio::test]
async fn gateway_catalog_includes_external_and_unassigned_denied() {
    let harness = gateway_harness(Default::default()).await;

    // Merged catalog carries the external descriptor; the presented
    // (registry) schema itself stays token-free (augmentation happens
    // at the MCP surface).
    let catalog = harness.gateway.catalog();
    let external = catalog
        .iter()
        .find(|d| d.key == "mcp.gateway-fake.echo")
        .expect("external tool in catalog");
    assert_eq!(external.risk, Risk::Medium);
    assert!(
        !external
            .input_schema
            .to_string()
            .contains("_execution_token")
    );

    // Unassigned: denied before any execution.
    let err = harness
        .gateway
        .call_tool(
            "mcp.gateway-fake.echo",
            harness.args(json!({ "text": "hi" })),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "tool_not_assigned");
    assert!(harness.mcp_repo.tool_calls.lock().await.is_empty());

    // Explicit assignment (and no permission grant beyond it) runs.
    let record = harness
        .tool_repo
        .find_by_key("mcp.gateway-fake.echo")
        .await
        .unwrap()
        .unwrap();
    harness
        .tool_repo
        .assign(harness.agent_id, record.id, json!({}), true)
        .await
        .unwrap();
    let output = harness
        .gateway
        .call_tool(
            "mcp.gateway-fake.echo",
            harness.args(
                json!({ "text": "hi", "meta": { "_execution_token": "nested-leak", "keep": 1 } }),
            ),
        )
        .await
        .unwrap();
    assert_eq!(output.value["server"], "Gateway Fake");
    assert_eq!(output.value["untrusted_data"]["echo"]["text"], "hi");
    assert!(!output.value.to_string().contains("FAKE_SECRET_SENTINEL"));
    assert!(!output.value.to_string().contains("nested-leak"));

    // The recorded external call is attributed and scrubbed.
    let calls = harness.mcp_repo.tool_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].server_name, "Gateway Fake");
    assert_eq!(calls[0].tool_key, "mcp.gateway-fake.echo");
    assert!(!calls[0].args.to_string().contains("_execution_token"));
}

#[tokio::test]
async fn gateway_external_approval_and_budget_gating() {
    // Instance policy forces the external key through exact-payload
    // approval: identical gating to built-in high-risk tools.
    let instance = ishtar_core::permission::InstancePolicy {
        approval_required: vec!["mcp.gateway-fake.echo".to_owned()],
        ..Default::default()
    };
    let harness = gateway_harness(instance).await;
    let record = harness
        .tool_repo
        .find_by_key("mcp.gateway-fake.echo")
        .await
        .unwrap()
        .unwrap();
    harness
        .tool_repo
        .assign(harness.agent_id, record.id, json!({}), true)
        .await
        .unwrap();

    // Reject path: approval_denied, external tool never ran.
    let args = harness.args(json!({ "text": "approve me not" }));
    let gateway = harness.gateway.clone();
    let pending =
        tokio::spawn(async move { gateway.call_tool("mcp.gateway-fake.echo", args).await });
    let approval = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(approval) = harness.pending_approval().await {
                break approval;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "approval was never created"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    assert_eq!(approval.risk, Risk::Medium);
    assert_eq!(approval.action, "mcp.gateway-fake.echo");
    assert!(approval.payload_hash.len() == 64);
    harness
        .approvals
        .decide(
            approval.id,
            ApprovalDecision::Reject,
            None,
            "local-user".into(),
        )
        .await
        .unwrap();
    harness
        .gateway
        .wake_approval_status(approval.id, ApprovalStatus::Rejected)
        .await;
    let err = pending.await.unwrap().unwrap_err();
    assert_eq!(err.code, "approval_denied");
    assert!(harness.mcp_repo.tool_calls.lock().await.is_empty());

    // Approve-once path: executes exactly the approved payload.
    let args = harness.args(json!({ "text": "yes once" }));
    let gateway = harness.gateway.clone();
    let pending =
        tokio::spawn(async move { gateway.call_tool("mcp.gateway-fake.echo", args).await });
    let approval = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(approval) = harness.pending_approval().await {
                break approval;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "approval was never created"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    harness
        .approvals
        .decide(
            approval.id,
            ApprovalDecision::ApproveOnce,
            None,
            "local-user".into(),
        )
        .await
        .unwrap();
    harness
        .gateway
        .wake_approval_status(approval.id, ApprovalStatus::Approved)
        .await;
    let output = pending.await.unwrap().unwrap();
    assert_eq!(output.value["untrusted_data"]["echo"]["text"], "yes once");

    // Budget exhausted (task snapshot) denies before execution even
    // when assigned.
    *harness.tasks.budget_exhausted.lock().await = true;
    let err = harness
        .gateway
        .call_tool(
            "mcp.gateway-fake.echo",
            harness.args(json!({ "text": "over budget" })),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "permission_denied");
    let _ = Risk::High; // external tools are never high by fiat
}

#[test]
fn public_config_hides_secret_refs() {
    use ishtar_mcp::manager::public_config;
    let config = json!({
        "command": "node",
        "env": { "KEY": { "secret_ref": "SOME_REF" }, "PLAIN": { "secret_ref": "OTHER" } },
        "secret_ref": "TOP_REF"
    });
    let public = public_config(&config);
    let text = public.to_string();
    assert!(!text.contains("SOME_REF"), "{text}");
    assert!(!text.contains("TOP_REF"), "{text}");
    assert!(text.contains("has_secret_ref"), "{text}");
    assert!(!text.contains("\"secret_ref\":"), "{text}");
    assert_eq!(public["command"], "node");
}

#[sqlx::test]
async fn async_secret_resolver_reads_encrypted_store_refs(pool: PgPool) {
    // EXT-05: the async resolver stands in for
    // `CredentialService::get_decrypted_by_name` (encrypted
    // credentials table). It resolves the stdio env ref into the
    // child process; the value and the ref name never appear in
    // calls, events, or tool-call rows.
    MIGRATOR.run(&pool).await.unwrap();
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let tools = Arc::new(PgToolRepository::new(pool.clone()));
    let repo: Arc<dyn McpServerRepository> = Arc::new(PgMcpServerRepository::new(pool.clone()));
    let manager = McpManager::new(
        repo,
        tools.clone() as Arc<dyn ToolRepository>,
        scratch_dir("async-secret"),
    )
    .with_async_secret_resolver(|reference: String| {
        Box::pin(async move {
            if reference == "FAKE_KEY" {
                Some("async-resolved-secret".to_owned())
            } else {
                None
            }
        })
    });
    let server = manager
        .create("Fake Server", McpTransport::Stdio, stdio_config())
        .await
        .unwrap();
    let connected = manager.connect(server.id).await.unwrap();
    assert_eq!(connected.status, McpServerStatus::Connected);
    manager.discover(server.id).await.unwrap();
    let ctx = tool_ctx(agent_id, task_id, execution_id);
    let env_out = manager
        .call("mcp.fake-server.env-report", json!({}), &ctx)
        .await
        .unwrap();
    let keys: Vec<&str> = env_out.value["untrusted_data"]["keys"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect();
    assert!(
        keys.contains(&"MY_SECRET"),
        "async-resolved env present: {keys:?}"
    );
    let text = env_out.value.to_string();
    assert!(!text.contains("async-resolved-secret"), "{text}");
    assert!(!text.contains("FAKE_KEY"), "{text}");
}
