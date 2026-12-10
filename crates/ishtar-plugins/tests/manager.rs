//! EXT-04 plugin manager tests.
//!
//! - Real-Postgres lifecycle (discover/install/configure/enable/
//!   call/disable/uninstall, checksum re-verification, output
//!   scrubbing/truncation, events) via `#[sqlx::test]` scratch DBs.
//! - Gateway integration with in-memory fakes: plugin tools join
//!   the catalog, unassigned calls are denied, assigned+permitted
//!   calls run through the identical permission/approval/budget
//!   path as built-ins.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    AgentPage, AgentRepoError, AgentRepository, AgentToolAssignment, Approval,
    ApprovalCreateResult, ApprovalDecision, ApprovalDecisionOutcome, ApprovalList,
    ApprovalRepository, ApprovalStatus, ApprovalTaskPort, ApprovalTaskSnapshot, NewApproval,
    NewPlugin, NewPluginToolCall, NewToolRecord, Plugin, PluginRepository, PluginStatus, RepoError,
    Risk, ToolContext, ToolDescriptor, ToolRepository,
};
use ishtar_database::{MIGRATOR, PgPluginRepository, PgToolRepository};
use ishtar_domain::agent::{Agent, AgentConfig, AgentSnapshot, AgentStatus, MemoryScope};
use ishtar_domain::task::NewTask;
use ishtar_events::EventBus;
use ishtar_mcp::tools::EXECUTION_TOKEN_ARG;
use ishtar_mcp::{McpToolGateway, TokenSigner};
use ishtar_plugins::{PluginManager, WasmLimits};
use serde_json::{Value, json};
use sha2::Digest;
use sqlx::PgPool;
use tokio::sync::Mutex;
use uuid::Uuid;

fn guest_bytes(name: &str) -> Vec<u8> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name);
    wat::parse_file(&path).unwrap()
}

fn scratch_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ishtar-ext04-mgr-{tag}-{}", Uuid::now_v7()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

fn manifest_json(
    id: &str,
    version: &str,
    tool_key: &str,
    input_schema: Value,
    output_schema: Value,
    config_schema: Value,
) -> Value {
    json!({
        "id": id,
        "version": version,
        "name": "CSV Tools",
        "description": "Summarizes CSV text.",
        "runtime": "wasm",
        "entry": "plugin.wasm",
        "capabilities": ["tools"],
        "permissions": { "filesystem": "none", "network": "none" },
        "tools": [{
            "key": tool_key,
            "input_schema": input_schema,
            "output_schema": output_schema
        }],
        "config_schema": config_schema
    })
}

fn echo_manifest() -> Value {
    manifest_json(
        "com.example.csv-tools",
        "0.1.0",
        "csv.summarize",
        json!({ "type": "object", "properties": { "text": { "type": "string" } } }),
        json!({}),
        json!({ "type": "object", "properties": { "row_limit": { "type": "integer" } } }),
    )
}

/// Write one bundle directory under `incoming/` and return
/// (source_dir, sha256 of plugin.wasm). `checksum_override`
/// replaces the checksum file contents when `Some`.
fn write_bundle(
    incoming: &Path,
    subdir: &str,
    manifest: &Value,
    wasm: &[u8],
    checksum_override: Option<&str>,
) -> (PathBuf, String) {
    let dir = incoming.join(subdir);
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(
        dir.join("manifest.json"),
        serde_json::to_string(manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(dir.join("plugin.wasm"), wasm).unwrap();
    let sha = sha256_hex(wasm);
    let written = checksum_override.unwrap_or(&sha);
    std::fs::write(dir.join("checksum.sha256"), format!("{written}\n")).unwrap();
    (dir, sha)
}

fn small_limits() -> WasmLimits {
    WasmLimits {
        fuel: 10_000_000,
        timeout: Duration::from_secs(5),
        memory_bytes: 64 << 20,
    }
}

async fn pg_manager(
    pool: PgPool,
    tag: &str,
) -> (PluginManager, Arc<PgToolRepository>, PathBuf, PathBuf) {
    MIGRATOR.run(&pool).await.unwrap();
    let tools = Arc::new(PgToolRepository::new(pool.clone()));
    let repo: Arc<dyn PluginRepository> = Arc::new(PgPluginRepository::new(pool.clone()));
    let tools_dyn: Arc<dyn ToolRepository> = tools.clone();
    let data_dir = scratch_dir(&format!("{tag}-data"));
    let incoming = scratch_dir(&format!("{tag}-incoming"));
    let events = Arc::new(ishtar_events::PgEventStore::new(
        pool.clone(),
        EventBus::new(),
    ));
    let manager = PluginManager::new(repo, tools_dyn, data_dir.clone())
        .with_events(events)
        .with_install_roots(vec![incoming.clone()])
        .with_limits(small_limits());
    (manager, tools, data_dir, incoming)
}

async fn seed_execution(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
    let agent_id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'Ext04 Agent', 'Do it.')")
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
            objective: "ext04".to_owned(),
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

const GENERATED_KEY: &str = "plugin.com-example-csv-tools.csv-summarize";

// ======================= real-Postgres lifecycle =======================

#[sqlx::test]
async fn full_lifecycle_with_audit_and_tools(pool: PgPool) {
    let (manager, tools, data_dir, incoming) = pg_manager(pool.clone(), "life").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let _ = agent_id;
    let (source, sha) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );

    // discover: row only, no copy, no tools.
    let discovered = manager.discover(&source).await.unwrap();
    assert_eq!(discovered.status, PluginStatus::Discovered);
    assert_eq!(discovered.checksum, sha);
    assert!(discovered.bundle_path.is_none());
    assert!(tools.find_by_key(GENERATED_KEY).await.unwrap().is_none());
    assert!(!data_dir.join("plugins").exists());

    // install: copy + installed.
    let installed = manager.install(&source, None).await.unwrap();
    assert_eq!(installed.id, discovered.id);
    assert_eq!(installed.status, PluginStatus::Installed);
    assert!(installed.installed_at.is_some());
    let bundle = data_dir
        .join("plugins")
        .join("com.example.csv-tools")
        .join("0.1.0");
    assert_eq!(
        installed.bundle_path,
        Some(bundle.to_string_lossy().into_owned())
    );
    assert!(bundle.join("plugin.wasm").is_file());
    assert!(bundle.join("manifest.json").is_file());

    // configure: validated + row_version bump.
    let configured = manager
        .configure(installed.id, &json!({ "row_limit": 5 }), Some(1))
        .await
        .unwrap();
    assert_eq!(configured.status, PluginStatus::Configured);
    assert_eq!(configured.row_version, 2);
    assert_eq!(configured.config, json!({ "row_limit": 5 }));

    // enable: tools registered, nothing assigned.
    let enabled = manager.enable(configured.id, None).await.unwrap();
    assert_eq!(enabled.status, PluginStatus::Enabled);
    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    assert_eq!(record.handler, "wasm");
    assert_eq!(record.descriptor.risk, Risk::Medium);
    assert!(record.enabled);
    let assignments: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM agent_tools")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(assignments, 0, "enable must not auto-assign");

    // call: echo runs, tool_calls attributed + scrubbed.
    let ctx = tool_ctx(agent_id, task_id, execution_id);
    let output = manager
        .call(
            GENERATED_KEY,
            json!({ "text": "a,b", "_execution_token": "SENTINEL-TOK", "nested": { "execution_token": "SENTINEL-TOK2" } }),
            &ctx,
        )
        .await
        .unwrap();
    // echo returns its args minus execution tokens (gateway strips
    // the top token; the manager scrubs defensively).
    assert_eq!(output.value["text"], "a,b");
    let stored_text: String = sqlx::query_scalar(
        "SELECT args::text || COALESCE(result::text, '') FROM tool_calls WHERE execution_id = $1",
    )
    .bind(execution_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(
        !stored_text.contains("SENTINEL"),
        "tool_calls leaks token: {stored_text}"
    );
    let (server_name, risk): (String, String) =
        sqlx::query_as("SELECT server_name, risk FROM tool_calls WHERE execution_id = $1")
            .bind(execution_id)
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(server_name, "plugin:com.example.csv-tools");
    assert_eq!(risk, "medium");

    // disable: tools off, calls blocked, audit kept.
    let disabled = manager.disable(enabled.id).await.unwrap();
    assert_eq!(disabled.status, PluginStatus::Disabled);
    assert!(
        !tools
            .find_by_key(GENERATED_KEY)
            .await
            .unwrap()
            .unwrap()
            .enabled
    );
    let err = manager
        .call(GENERATED_KEY, json!({ "text": "x" }), &ctx)
        .await
        .unwrap_err();
    assert_eq!(err.code, "tool_disabled");

    // re-enable from disabled works; uninstall removes bundle +
    // tools but keeps rows.
    let reenabled = manager.enable(disabled.id, None).await.unwrap();
    assert_eq!(reenabled.status, PluginStatus::Enabled);
    let uninstalled = manager.uninstall(reenabled.id).await.unwrap();
    assert_eq!(uninstalled.status, PluginStatus::Uninstalled);
    assert!(!bundle.exists(), "uninstall removes the bundle");
    assert!(tools.find_by_key(GENERATED_KEY).await.unwrap().is_none());
    let plugin_row: Option<String> = sqlx::query_scalar("SELECT status FROM plugins WHERE id = $1")
        .bind(reenabled.id)
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(plugin_row.as_deref(), Some("uninstalled"));
    let calls: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tool_calls WHERE execution_id = $1")
        .bind(execution_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(calls >= 1, "tool_calls audit survives uninstall");

    // events were emitted scrubbed.
    let rows: Vec<(String, Value)> =
        sqlx::query_as("SELECT type, payload FROM events WHERE type LIKE 'plugin.%' ORDER BY seq")
            .fetch_all(&pool)
            .await
            .unwrap();
    let types: Vec<&str> = rows.iter().map(|(t, _)| t.as_str()).collect();
    for expected in [
        "plugin.discovered",
        "plugin.installed",
        "plugin.configured",
        "plugin.enabled",
        "plugin.disabled",
        "plugin.uninstalled",
        "plugin.tool_call",
    ] {
        assert!(types.contains(&expected), "missing {expected} in {types:?}");
    }
    for (_t, payload) in &rows {
        let text = payload.to_string();
        assert!(!text.contains("SENTINEL"), "event leaks secret: {text}");
        assert!(!text.contains("a,b"), "event leaks raw args: {text}");
    }
}

#[sqlx::test]
async fn checksum_mismatch_rejects_discover_and_install(pool: PgPool) {
    let (manager, _tools, data_dir, incoming) = pg_manager(pool.clone(), "cksum").await;
    let wasm = guest_bytes("echo.wat");

    // Bad checksum file: discover rejects, nothing persisted.
    let (bad_source, _sha) = write_bundle(
        &incoming,
        "bad",
        &echo_manifest(),
        &wasm,
        Some(&"0".repeat(64)),
    );
    let err = manager.discover(&bad_source).await.unwrap_err();
    assert_eq!(err.code, "checksum_mismatch", "{err}");
    assert!(manager.list().await.unwrap().is_empty());

    // Good discover, then install with wrong explicit checksum.
    let (source, _sha) = write_bundle(&incoming, "good", &echo_manifest(), &wasm, None);
    let discovered = manager.discover(&source).await.unwrap();
    let err = manager
        .install(&source, Some(&"f".repeat(64)))
        .await
        .unwrap_err();
    assert_eq!(err.code, "checksum_mismatch", "{err}");
    let after = manager.get(discovered.id).await.unwrap();
    assert_eq!(after.status, PluginStatus::Discovered);
    assert!(
        !data_dir.join("plugins").exists(),
        "nothing copied on mismatch"
    );
}

#[sqlx::test]
async fn invalid_bundles_and_roots_rejected(pool: PgPool) {
    let (manager, _tools, _data, incoming) = pg_manager(pool.clone(), "bundles").await;
    let wasm = guest_bytes("echo.wat");

    // Extra native file in the bundle.
    let (source, _sha) = write_bundle(&incoming, "native", &echo_manifest(), &wasm, None);
    std::fs::write(source.join("evil.dll"), b"MZ").unwrap();
    let err = manager.discover(&source).await.unwrap_err();
    assert_eq!(err.code, "invalid_bundle", "{err}");

    // Missing plugin.wasm.
    let (source2, _sha) = write_bundle(&incoming, "nowasm", &echo_manifest(), &wasm, None);
    std::fs::remove_file(source2.join("plugin.wasm")).unwrap();
    let err = manager.discover(&source2).await.unwrap_err();
    assert_eq!(err.code, "invalid_bundle", "{err}");

    // Widened permissions in manifest.
    let mut wide = echo_manifest();
    wide["permissions"]["filesystem"] = json!("read");
    let (source3, _sha) = write_bundle(&incoming, "wide", &wide, &wasm, None);
    let err = manager.discover(&source3).await.unwrap_err();
    assert_eq!(err.code, "validation_error", "{err}");

    // Source outside the approved roots.
    let outside = scratch_dir("outside-roots");
    let (outside_source, _sha) = write_bundle(&outside, "csv", &echo_manifest(), &wasm, None);
    let err = manager.discover(&outside_source).await.unwrap_err();
    assert_eq!(err.code, "validation_error", "{err}");
    assert!(err.message.contains("approved"), "{err}");

    assert!(manager.list().await.unwrap().is_empty());
}

#[sqlx::test]
async fn configure_validation_and_conflicts(pool: PgPool) {
    let (manager, _tools, _data, incoming) = pg_manager(pool.clone(), "config").await;
    let (source, _sha) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();

    // Secret keys rejected.
    let err = manager
        .configure(installed.id, &json!({ "api_key": "SENTINEL" }), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "validation_error", "{err}");
    // Schema-invalid rejected.
    let err = manager
        .configure(installed.id, &json!({ "row_limit": "five" }), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "validation_error", "{err}");
    // Non-object rejected.
    let err = manager
        .configure(installed.id, &json!([1, 2]), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "validation_error", "{err}");

    // Stale expected_version -> version_conflict, nothing written.
    let first = manager
        .configure(installed.id, &json!({ "row_limit": 1 }), Some(1))
        .await
        .unwrap();
    assert_eq!(first.row_version, 2);
    let err = manager
        .configure(installed.id, &json!({ "row_limit": 2 }), Some(1))
        .await
        .unwrap_err();
    assert_eq!(err.code, "version_conflict", "{err}");
    let current = manager.get(installed.id).await.unwrap();
    assert_eq!(current.config, json!({ "row_limit": 1 }));

    // configured -> configured is allowed with the fresh version.
    let second = manager
        .configure(installed.id, &json!({ "row_limit": 2 }), Some(2))
        .await
        .unwrap();
    assert_eq!(second.row_version, 3);
}

#[sqlx::test]
async fn invalid_transitions_are_rejected(pool: PgPool) {
    let (manager, _tools, _data, incoming) = pg_manager(pool.clone(), "transitions").await;
    let (source, _sha) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let discovered = manager.discover(&source).await.unwrap();

    let err = manager.enable(discovered.id, None).await.unwrap_err();
    assert_eq!(err.code, "invalid_transition", "{err}");
    let err = manager
        .configure(discovered.id, &json!({}), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_transition", "{err}");
    let err = manager.disable(discovered.id).await.unwrap_err();
    assert_eq!(err.code, "invalid_transition", "{err}");

    let installed = manager.install(&source, None).await.unwrap();
    let err = manager.disable(installed.id).await.unwrap_err();
    assert_eq!(err.code, "invalid_transition", "{err}");

    let enabled = manager.enable(installed.id, None).await.unwrap();
    let err = manager
        .configure(enabled.id, &json!({}), None)
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_transition", "{err}");

    // enabled -> enabled rechecks (allowed).
    let again = manager.enable(enabled.id, None).await.unwrap();
    assert_eq!(again.status, PluginStatus::Enabled);

    // install while enabled conflicts.
    let err = manager.install(&source, None).await.unwrap_err();
    assert_eq!(err.code, "conflict", "{err}");

    let uninstalled = manager.uninstall(enabled.id).await.unwrap();
    let err = manager.uninstall(uninstalled.id).await.unwrap_err();
    assert_eq!(err.code, "invalid_transition", "{err}");
    let err = manager.enable(uninstalled.id, None).await.unwrap_err();
    assert_eq!(err.code, "invalid_transition", "{err}");
}

#[sqlx::test]
async fn bundle_mutation_blocks_enable_and_calls(pool: PgPool) {
    let (manager, _tools, data_dir, incoming) = pg_manager(pool.clone(), "mutate").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let (source, _sha) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    let enabled = manager.enable(installed.id, None).await.unwrap();
    let ctx = tool_ctx(agent_id, task_id, execution_id);
    manager
        .call(GENERATED_KEY, json!({ "text": "ok" }), &ctx)
        .await
        .unwrap();

    // Tamper with the installed bundle.
    let bundle_wasm = data_dir
        .join("plugins")
        .join("com.example.csv-tools")
        .join("0.1.0")
        .join("plugin.wasm");
    std::fs::write(&bundle_wasm, b"tampered").unwrap();

    let err = manager
        .call(GENERATED_KEY, json!({ "text": "ok" }), &ctx)
        .await
        .unwrap_err();
    assert_eq!(err.code, "checksum_mismatch", "{err}");
    let after = manager.get(enabled.id).await.unwrap();
    assert_eq!(
        after.status,
        PluginStatus::Disabled,
        "mutation disables: {after:?}"
    );
    assert!(
        after
            .last_error
            .as_deref()
            .unwrap_or_default()
            .contains("checksum"),
        "{after:?}"
    );

    // Enable refuses while mutated.
    let err = manager.enable(enabled.id, None).await.unwrap_err();
    assert_eq!(err.code, "checksum_mismatch", "{err}");
    assert_eq!(
        manager.get(enabled.id).await.unwrap().status,
        PluginStatus::Disabled
    );
}

#[sqlx::test]
async fn call_output_rules(pool: PgPool) {
    let (manager, _tools, _data, incoming) = pg_manager(pool.clone(), "output").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let ctx = tool_ctx(agent_id, task_id, execution_id);

    // Secret-laden output is scrubbed before validation/storage.
    let secret_manifest = manifest_json(
        "com.example.secret-tools",
        "0.1.0",
        "secret.emit",
        json!({ "type": "object" }),
        json!({}),
        json!({ "type": "object" }),
    );
    let (source, _s) = write_bundle(
        &incoming,
        "secret",
        &secret_manifest,
        &guest_bytes("secret.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    let enabled = manager.enable(installed.id, None).await.unwrap();
    let out = manager
        .call(
            "plugin.com-example-secret-tools.secret-emit",
            json!({}),
            &ctx,
        )
        .await
        .unwrap();
    let text = out.value.to_string();
    assert!(!text.contains("SENTINEL"), "secret output leaked: {text}");
    assert_eq!(out.value["summary"], "hi");
    assert!(out.value.get("api_key").is_none());
    assert!(out.value.get("_execution_token").is_none());

    // Schema-invalid output rejected + recorded failed.
    let strict_manifest = manifest_json(
        "com.example.strict-tools",
        "0.1.0",
        "strict.check",
        json!({ "type": "object" }),
        json!({
            "type": "object",
            "properties": { "summary": { "type": "string" } },
            "required": ["summary"]
        }),
        json!({ "type": "object" }),
    );
    let (source, _s) = write_bundle(
        &incoming,
        "strict",
        &strict_manifest,
        &guest_bytes("bad.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    manager.enable(installed.id, None).await.unwrap();
    let err = manager
        .call(
            "plugin.com-example-strict-tools.strict-check",
            json!({}),
            &ctx,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "plugin_output_invalid", "{err}");
    let failed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tool_calls WHERE execution_id = $1 AND status = 'failed'",
    )
    .bind(execution_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(failed >= 1);

    // Guest error string -> plugin_error (bounded, scrubbed).
    let err_manifest = manifest_json(
        "com.example.err-tools",
        "0.1.0",
        "err.fail",
        json!({ "type": "object" }),
        json!({}),
        json!({ "type": "object" }),
    );
    let (source, _s) = write_bundle(
        &incoming,
        "errp",
        &err_manifest,
        &guest_bytes("err.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    manager.enable(installed.id, None).await.unwrap();
    let err = manager
        .call("plugin.com-example-err-tools.err-fail", json!({}), &ctx)
        .await
        .unwrap_err();
    assert_eq!(err.code, "plugin_error", "{err}");
    assert!(err.message.contains("guest refused"), "{err}");

    // Invalid args rejected before execution (no tool_call row).
    let before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tool_calls WHERE execution_id = $1")
        .bind(execution_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    let args_manifest = manifest_json(
        "com.example.args-tools",
        "0.1.0",
        "args.check",
        json!({
            "type": "object",
            "properties": { "text": { "type": "string" } },
            "required": ["text"]
        }),
        json!({}),
        json!({ "type": "object" }),
    );
    let (source, _s) = write_bundle(
        &incoming,
        "argsp",
        &args_manifest,
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    manager.enable(installed.id, None).await.unwrap();
    let err = manager
        .call(
            "plugin.com-example-args-tools.args-check",
            json!({ "nope": 1 }),
            &ctx,
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "invalid_args", "{err}");
    let after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM tool_calls WHERE execution_id = $1")
        .bind(execution_id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(before, after, "invalid args must not record a call");

    let _ = enabled;
}

#[sqlx::test]
async fn truncation_and_fuel_rules(pool: PgPool) {
    let (manager, _tools, _data, incoming) = pg_manager(pool.clone(), "trunc").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let ctx = tool_ctx(agent_id, task_id, execution_id);

    // Oversized output truncated at the registry cap.
    let (source, _s) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    manager.enable(installed.id, None).await.unwrap();
    let big = "x".repeat(300 * 1024);
    let out = manager
        .call(GENERATED_KEY, json!({ "text": big }), &ctx)
        .await
        .unwrap();
    assert!(out.truncated, "oversized output must be marked truncated");
    assert!(serde_json::to_vec(&out.value).unwrap().len() <= 256 * 1024);

    // Fuel trap recorded as failed plugin_resource_exhausted.
    let loop_manifest = manifest_json(
        "com.example.loop-tools",
        "0.1.0",
        "loop.spin",
        json!({ "type": "object" }),
        json!({}),
        json!({ "type": "object" }),
    );
    let (source, _s) = write_bundle(
        &incoming,
        "loop",
        &loop_manifest,
        &guest_bytes("loop.wat"),
        None,
    );
    let tight = PluginManager::new(
        Arc::new(PgPluginRepository::new(pool.clone())) as Arc<dyn PluginRepository>,
        Arc::new(PgToolRepository::new(pool.clone())) as Arc<dyn ToolRepository>,
        scratch_dir("trunc-tight"),
    )
    .with_install_roots(vec![incoming.clone()])
    .with_limits(WasmLimits {
        fuel: 100_000,
        timeout: Duration::from_secs(30),
        memory_bytes: 64 << 20,
    });
    let installed = tight.install(&source, None).await.unwrap();
    tight.enable(installed.id, None).await.unwrap();
    let err = tight
        .call("plugin.com-example-loop-tools.loop-spin", json!({}), &ctx)
        .await
        .unwrap_err();
    assert_eq!(err.code, "plugin_resource_exhausted", "{err}");
    let failed: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM tool_calls WHERE execution_id = $1 AND status = 'failed' AND server_name = 'plugin:com.example.loop-tools'",
    )
    .bind(execution_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(failed, 1);
}

#[sqlx::test]
async fn enable_second_version_conflicts_and_first_stays_intact(pool: PgPool) {
    let (manager, tools, _data, incoming) = pg_manager(pool.clone(), "collision-ver").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let wasm = guest_bytes("echo.wat");

    let (s1, _s) = write_bundle(&incoming, "v1", &echo_manifest(), &wasm, None);
    let v1 = manager.install(&s1, None).await.unwrap();
    manager.enable(v1.id, None).await.unwrap();

    // Same plugin key, newer version, identical generated keys:
    // enabling v0.2.0 must conflict, never hijack v0.1.0's tools.
    let mut v2_manifest = echo_manifest();
    v2_manifest["version"] = json!("0.2.0");
    let (s2, _s) = write_bundle(&incoming, "v2", &v2_manifest, &wasm, None);
    let v2 = manager.install(&s2, None).await.unwrap();
    let err = manager.enable(v2.id, None).await.unwrap_err();
    assert_eq!(err.code, "conflict", "{err}");
    assert_eq!(
        manager.get(v1.id).await.unwrap().status,
        PluginStatus::Enabled
    );
    assert_eq!(
        manager.get(v2.id).await.unwrap().status,
        PluginStatus::Installed
    );

    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    assert!(record.enabled && record.handler == "wasm");
    let ctx = tool_ctx(agent_id, task_id, execution_id);
    let out = manager
        .call(GENERATED_KEY, json!({ "text": "still mine" }), &ctx)
        .await
        .unwrap();
    assert_eq!(out.value["text"], "still mine");

    // Disabling v1 does not enable or disturb v2 (still never
    // enabled), and v1 (disabled) still owns the key.
    manager.disable(v1.id).await.unwrap();
    assert_eq!(
        manager.get(v2.id).await.unwrap().status,
        PluginStatus::Installed
    );
    let err = manager.enable(v2.id, None).await.unwrap_err();
    assert_eq!(err.code, "conflict", "{err}");

    // Uninstalling v1 releases the key; v2 now enables cleanly.
    manager.uninstall(v1.id).await.unwrap();
    let enabled2 = manager.enable(v2.id, None).await.unwrap();
    assert_eq!(enabled2.status, PluginStatus::Enabled);
}

#[sqlx::test]
async fn enable_slug_colliding_plugins_conflict(pool: PgPool) {
    let (manager, tools, _data, incoming) = pg_manager(pool.clone(), "collision-slug").await;
    let wasm = guest_bytes("echo.wat");
    // `a.b` and `a-b` slugify to the same segment: identical
    // generated keys for the same tool key.
    let mut a_manifest = manifest_json(
        "a.b",
        "0.1.0",
        "csv.summarize",
        json!({ "type": "object" }),
        json!({}),
        json!({ "type": "object" }),
    );
    a_manifest["tools"][0]["name"] = json!("A Summarize");
    let mut b_manifest = manifest_json(
        "a-b",
        "0.1.0",
        "csv.summarize",
        json!({ "type": "object" }),
        json!({}),
        json!({ "type": "object" }),
    );
    b_manifest["tools"][0]["name"] = json!("B Summarize");

    let (sa, _s) = write_bundle(&incoming, "pa", &a_manifest, &wasm, None);
    let pa = manager.install(&sa, None).await.unwrap();
    manager.enable(pa.id, None).await.unwrap();

    let (sb, _s) = write_bundle(&incoming, "pb", &b_manifest, &wasm, None);
    let pb = manager.install(&sb, None).await.unwrap();
    let err = manager.enable(pb.id, None).await.unwrap_err();
    assert_eq!(err.code, "conflict", "{err}");

    let record = tools
        .find_by_key("plugin.a-b.csv-summarize")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.handler, "wasm");
    assert_eq!(
        record.descriptor.name, "A Summarize",
        "B must not hijack A's tool"
    );
    assert_eq!(
        manager.get(pa.id).await.unwrap().status,
        PluginStatus::Enabled
    );
    assert_eq!(
        manager.get(pb.id).await.unwrap().status,
        PluginStatus::Installed
    );
}

#[sqlx::test]
async fn enable_conflicts_with_existing_non_wasm_tool(pool: PgPool) {
    let (manager, tools, _data, incoming) = pg_manager(pool.clone(), "collision-nonwasm").await;
    // A pre-existing non-WASM tool already owns the generated key.
    tools
        .upsert(NewToolRecord {
            handler: "custom-handler".to_owned(),
            enabled: true,
            descriptor: ToolDescriptor {
                key: GENERATED_KEY.to_owned(),
                name: "Pre-existing".to_owned(),
                description: "seeded".to_owned(),
                input_schema: json!({ "type": "object" }),
                output_schema: json!({}),
                risk: Risk::Medium,
                timeout: Duration::from_secs(5),
            },
        })
        .await
        .unwrap();

    let (source, _s) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    let err = manager.enable(installed.id, None).await.unwrap_err();
    assert_eq!(err.code, "conflict", "{err}");
    assert_eq!(
        manager.get(installed.id).await.unwrap().status,
        PluginStatus::Installed
    );
    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    assert_eq!(record.handler, "custom-handler");
    assert_eq!(record.descriptor.name, "Pre-existing");
}

#[sqlx::test]
async fn enable_checked_against_plugins_in_every_live_status(pool: PgPool) {
    let (manager, _tools, _data, incoming) = pg_manager(pool.clone(), "collision-statuses").await;
    let wasm = guest_bytes("echo.wat");
    for (idx, target) in [
        PluginStatus::Discovered,
        PluginStatus::Installed,
        PluginStatus::Configured,
        PluginStatus::Enabled,
        PluginStatus::Disabled,
    ]
    .iter()
    .enumerate()
    {
        // Slug-colliding pair: dotted vs dashed id, same tool key.
        let other_manifest = manifest_json(
            &format!("com-example-case{idx}"),
            "0.1.0",
            "csv.summarize",
            json!({ "type": "object" }),
            json!({}),
            json!({ "type": "object" }),
        );
        let main_manifest = manifest_json(
            &format!("com.example.case{idx}"),
            "0.1.0",
            "csv.summarize",
            json!({ "type": "object" }),
            json!({}),
            json!({ "type": "object" }),
        );
        let (so, _s) = write_bundle(
            &incoming,
            &format!("other{idx}"),
            &other_manifest,
            &wasm,
            None,
        );
        let other = match target {
            PluginStatus::Discovered => manager.discover(&so).await.unwrap(),
            PluginStatus::Installed => manager.install(&so, None).await.unwrap(),
            PluginStatus::Configured => {
                let p = manager.install(&so, None).await.unwrap();
                manager.configure(p.id, &json!({}), None).await.unwrap()
            }
            PluginStatus::Enabled => {
                let p = manager.install(&so, None).await.unwrap();
                manager.enable(p.id, None).await.unwrap()
            }
            PluginStatus::Disabled => {
                let p = manager.install(&so, None).await.unwrap();
                manager.enable(p.id, None).await.unwrap();
                manager.disable(p.id).await.unwrap()
            }
            _ => unreachable!("statuses under test are live only"),
        };
        assert_eq!(other.status, *target, "case {idx} setup");

        let (sm, _s) = write_bundle(
            &incoming,
            &format!("main{idx}"),
            &main_manifest,
            &wasm,
            None,
        );
        let main = manager.install(&sm, None).await.unwrap();
        let err = manager.enable(main.id, None).await.unwrap_err();
        assert_eq!(err.code, "conflict", "case {idx} target {target:?}: {err}");
        assert_eq!(
            manager.get(main.id).await.unwrap().status,
            PluginStatus::Installed
        );
        assert_eq!(manager.get(other.id).await.unwrap().status, *target);
    }
}

#[sqlx::test]
async fn uninstall_never_enabled_version_preserves_owner_tool_and_assignment(pool: PgPool) {
    let (manager, tools, data_dir, incoming) = pg_manager(pool.clone(), "uninstall-ver").await;
    let (agent_id, task_id, execution_id) = seed_execution(&pool).await;
    let wasm = guest_bytes("echo.wat");

    let (s1, _s) = write_bundle(&incoming, "v1", &echo_manifest(), &wasm, None);
    let v1 = manager.install(&s1, None).await.unwrap();
    manager.enable(v1.id, None).await.unwrap();
    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    tools
        .assign(agent_id, record.id, json!({}), true)
        .await
        .unwrap();

    // v0.2.0 collides on every generated key and can never enable.
    let mut v2_manifest = echo_manifest();
    v2_manifest["version"] = json!("0.2.0");
    let (s2, _s) = write_bundle(&incoming, "v2", &v2_manifest, &wasm, None);
    let v2 = manager.install(&s2, None).await.unwrap();
    let err = manager.enable(v2.id, None).await.unwrap_err();
    assert_eq!(err.code, "conflict", "{err}");

    // Uninstalling the never-enabled collider must not remove the
    // owner's tool, its assignment, or its runtime.
    let uninstalled2 = manager.uninstall(v2.id).await.unwrap();
    assert_eq!(uninstalled2.status, PluginStatus::Uninstalled);
    assert!(
        !data_dir
            .join("plugins")
            .join("com.example.csv-tools")
            .join("0.2.0")
            .exists(),
        "own bundle still removed"
    );
    assert_eq!(
        manager.get(v1.id).await.unwrap().status,
        PluginStatus::Enabled
    );
    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    assert!(record.enabled && record.handler == "wasm");
    let assignment = tools
        .agent_tool(agent_id, GENERATED_KEY)
        .await
        .unwrap()
        .expect("assignment intact");
    assert!(assignment.enabled);

    let ctx = tool_ctx(agent_id, task_id, execution_id);
    let out = manager
        .call(GENERATED_KEY, json!({ "text": "alive" }), &ctx)
        .await
        .unwrap();
    assert_eq!(out.value["text"], "alive");
}

#[sqlx::test]
async fn uninstall_slug_colliding_plugin_preserves_owner(pool: PgPool) {
    let (manager, tools, _data, incoming) = pg_manager(pool.clone(), "uninstall-slug").await;
    let wasm = guest_bytes("echo.wat");
    let mut a_manifest = manifest_json(
        "a.b",
        "0.1.0",
        "csv.summarize",
        json!({ "type": "object" }),
        json!({}),
        json!({ "type": "object" }),
    );
    a_manifest["tools"][0]["name"] = json!("A Summarize");
    let b_manifest = manifest_json(
        "a-b",
        "0.1.0",
        "csv.summarize",
        json!({ "type": "object" }),
        json!({}),
        json!({ "type": "object" }),
    );

    let (sa, _s) = write_bundle(&incoming, "pa", &a_manifest, &wasm, None);
    let pa = manager.install(&sa, None).await.unwrap();
    manager.enable(pa.id, None).await.unwrap();

    let (sb, _s) = write_bundle(&incoming, "pb", &b_manifest, &wasm, None);
    let pb = manager.install(&sb, None).await.unwrap();
    manager.uninstall(pb.id).await.unwrap();

    let record = tools
        .find_by_key("plugin.a-b.csv-summarize")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(record.handler, "wasm");
    assert_eq!(record.descriptor.name, "A Summarize");
    assert!(record.enabled);
    assert_eq!(
        manager.get(pa.id).await.unwrap().status,
        PluginStatus::Enabled
    );
}

#[sqlx::test]
async fn uninstall_never_enabled_preserves_non_wasm_and_orphan_tools(pool: PgPool) {
    let (manager, tools, _data, incoming) = pg_manager(pool.clone(), "uninstall-foreign").await;
    let wasm = guest_bytes("echo.wat");
    // Non-WASM row at the generated key.
    tools
        .upsert(NewToolRecord {
            handler: "custom-handler".to_owned(),
            enabled: true,
            descriptor: ToolDescriptor {
                key: GENERATED_KEY.to_owned(),
                name: "Pre-existing".to_owned(),
                description: "seeded".to_owned(),
                input_schema: json!({ "type": "object" }),
                output_schema: json!({}),
                risk: Risk::Medium,
                timeout: Duration::from_secs(5),
            },
        })
        .await
        .unwrap();

    let (source, _s) = write_bundle(&incoming, "csv", &echo_manifest(), &wasm, None);
    let installed = manager.install(&source, None).await.unwrap();
    manager.uninstall(installed.id).await.unwrap();

    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    assert_eq!(record.handler, "custom-handler");
    assert_eq!(record.descriptor.name, "Pre-existing");

    // Orphan WASM row (no live owner — `upsert` refreshes the
    // handler on conflict): reinstalling the same plugin (the row
    // is `uninstalled` now) and uninstalling it while never
    // enabled must still not delete the orphan row.
    tools
        .upsert(NewToolRecord {
            handler: "wasm".to_owned(),
            enabled: true,
            descriptor: ToolDescriptor {
                key: GENERATED_KEY.to_owned(),
                name: "Orphan".to_owned(),
                description: "seeded".to_owned(),
                input_schema: json!({ "type": "object" }),
                output_schema: json!({}),
                risk: Risk::Medium,
                timeout: Duration::from_secs(5),
            },
        })
        .await
        .unwrap();
    let reinstalled = manager.install(&source, None).await.unwrap();
    manager.uninstall(reinstalled.id).await.unwrap();
    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    assert_eq!(record.handler, "wasm");
    assert_eq!(record.descriptor.name, "Orphan");
}

#[sqlx::test]
async fn uninstall_actual_owner_releases_tool_and_assignments(pool: PgPool) {
    let (manager, tools, _data, incoming) = pg_manager(pool.clone(), "uninstall-owner").await;
    let (agent_id, _task_id, _execution_id) = seed_execution(&pool).await;
    let (source, _s) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    manager.enable(installed.id, None).await.unwrap();
    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    tools
        .assign(agent_id, record.id, json!({}), true)
        .await
        .unwrap();

    manager.uninstall(installed.id).await.unwrap();
    assert!(tools.find_by_key(GENERATED_KEY).await.unwrap().is_none());
    assert!(
        tools
            .agent_tool(agent_id, GENERATED_KEY)
            .await
            .unwrap()
            .is_none(),
        "assignments cascade away with the owner's tool"
    );
    assert_eq!(
        manager.get(installed.id).await.unwrap().status,
        PluginStatus::Uninstalled
    );
}

#[sqlx::test]
async fn uninstall_disabled_owner_releases_tool_and_assignments(pool: PgPool) {
    let (manager, tools, _data, incoming) = pg_manager(pool.clone(), "uninstall-disabled").await;
    let (agent_id, _task_id, _execution_id) = seed_execution(&pool).await;
    let (source, _s) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    manager.enable(installed.id, None).await.unwrap();
    let record = tools.find_by_key(GENERATED_KEY).await.unwrap().unwrap();
    tools
        .assign(agent_id, record.id, json!({}), true)
        .await
        .unwrap();
    manager.disable(installed.id).await.unwrap();

    manager.uninstall(installed.id).await.unwrap();
    assert!(tools.find_by_key(GENERATED_KEY).await.unwrap().is_none());
    assert!(
        tools
            .agent_tool(agent_id, GENERATED_KEY)
            .await
            .unwrap()
            .is_none()
    );
}

#[sqlx::test]
async fn discover_idempotent_versions_and_reinstall(pool: PgPool) {
    let (manager, _tools, _data, incoming) = pg_manager(pool.clone(), "versions").await;
    let wasm = guest_bytes("echo.wat");
    let (s1, _s) = write_bundle(&incoming, "v1", &echo_manifest(), &wasm, None);
    let first = manager.discover(&s1).await.unwrap();
    let second = manager.discover(&s1).await.unwrap();
    assert_eq!(first.id, second.id, "re-discover upserts one row");

    let mut v2_manifest = echo_manifest();
    v2_manifest["version"] = json!("0.2.0");
    let (s2, _s) = write_bundle(&incoming, "v2", &v2_manifest, &wasm, None);
    manager.discover(&s2).await.unwrap();
    let versions = manager.versions("com.example.csv-tools").await.unwrap();
    assert_eq!(versions.len(), 2);
    assert_eq!(versions[0].version, "0.1.0");

    // Capabilities render allowlisted fields only.
    let caps = manager.capabilities(first.id).await.unwrap();
    assert_eq!(caps["key"], "com.example.csv-tools");
    assert_eq!(caps["permissions"]["filesystem"], "none");
    assert_eq!(caps["permissions"]["network"], "none");
    assert_eq!(caps["tools"][0]["key"], GENERATED_KEY);
    let caps_text = caps.to_string();
    assert!(!caps_text.contains("bundle_path"), "{caps_text}");

    // Uninstall then re-discover lands back at discovered.
    let installed = manager.install(&s1, None).await.unwrap();
    manager.uninstall(installed.id).await.unwrap();
    let rediscovered = manager.discover(&s1).await.unwrap();
    assert_eq!(rediscovered.status, PluginStatus::Discovered);
}

// ======================= in-memory gateway integration =======================

#[derive(Default)]
struct MemPluginRepo {
    plugins: Mutex<BTreeMap<Uuid, Plugin>>,
    tool_calls: Mutex<Vec<NewPluginToolCall>>,
    deleted_tools: Mutex<Vec<String>>,
}

impl MemPluginRepo {
    fn now() -> DateTime<Utc> {
        Utc::now()
    }
}

#[async_trait]
impl PluginRepository for MemPluginRepo {
    async fn create(&self, new: NewPlugin) -> Result<Plugin, RepoError> {
        let mut plugins = self.plugins.lock().await;
        if plugins
            .values()
            .any(|p| p.key == new.key && p.version == new.version)
        {
            return Err(RepoError::Conflict("duplicate".into()));
        }
        let plugin = Plugin {
            id: Uuid::now_v7(),
            key: new.key,
            version: new.version,
            name: new.name,
            manifest: new.manifest,
            status: PluginStatus::Discovered,
            checksum: new.checksum,
            checksum_algorithm: "sha256".into(),
            bundle_path: new.bundle_path,
            config: json!({}),
            last_error: None,
            row_version: 1,
            installed_at: None,
            created_at: Self::now(),
            updated_at: Self::now(),
        };
        plugins.insert(plugin.id, plugin.clone());
        Ok(plugin)
    }

    async fn upsert_discovered(&self, new: NewPlugin) -> Result<Plugin, RepoError> {
        let mut plugins = self.plugins.lock().await;
        if let Some(existing) = plugins
            .values_mut()
            .find(|p| p.key == new.key && p.version == new.version)
        {
            existing.name = new.name;
            existing.manifest = new.manifest;
            existing.checksum = new.checksum;
            if new.bundle_path.is_some() {
                existing.bundle_path = new.bundle_path;
            }
            if matches!(
                existing.status,
                PluginStatus::Discovered | PluginStatus::Uninstalled
            ) {
                existing.status = PluginStatus::Discovered;
            }
            existing.updated_at = Self::now();
            return Ok(existing.clone());
        }
        drop(plugins);
        self.create(new).await
    }

    async fn get(&self, id: Uuid) -> Result<Option<Plugin>, RepoError> {
        Ok(self.plugins.lock().await.get(&id).cloned())
    }

    async fn get_by_key_version(
        &self,
        key: &str,
        version: &str,
    ) -> Result<Option<Plugin>, RepoError> {
        Ok(self
            .plugins
            .lock()
            .await
            .values()
            .find(|p| p.key == key && p.version == version)
            .cloned())
    }

    async fn list(&self) -> Result<Vec<Plugin>, RepoError> {
        let mut out: Vec<Plugin> = self.plugins.lock().await.values().cloned().collect();
        out.sort_by(|a, b| a.key.cmp(&b.key).then(a.version.cmp(&b.version)));
        Ok(out)
    }

    async fn list_by_key(&self, key: &str) -> Result<Vec<Plugin>, RepoError> {
        Ok(self
            .list()
            .await?
            .into_iter()
            .filter(|p| p.key == key)
            .collect())
    }

    async fn transition(
        &self,
        id: Uuid,
        from: &[PluginStatus],
        to: PluginStatus,
        last_error: Option<&str>,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError> {
        let mut plugins = self.plugins.lock().await;
        let Some(plugin) = plugins.get_mut(&id) else {
            return Ok(None);
        };
        if !from.contains(&plugin.status) {
            return Ok(None);
        }
        if let Some(expected) = expected_version
            && expected != plugin.row_version
        {
            return Ok(None);
        }
        plugin.status = to;
        plugin.last_error = last_error.map(str::to_owned);
        plugin.updated_at = Self::now();
        Ok(Some(plugin.clone()))
    }

    async fn mark_installed(
        &self,
        id: Uuid,
        from: &[PluginStatus],
        bundle_path: &str,
        checksum: &str,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError> {
        let mut plugins = self.plugins.lock().await;
        let Some(plugin) = plugins.get_mut(&id) else {
            return Ok(None);
        };
        if !from.contains(&plugin.status) {
            return Ok(None);
        }
        if let Some(expected) = expected_version
            && expected != plugin.row_version
        {
            return Ok(None);
        }
        plugin.status = PluginStatus::Installed;
        plugin.bundle_path = Some(bundle_path.to_owned());
        plugin.checksum = checksum.to_owned();
        plugin.installed_at = Some(Self::now());
        plugin.last_error = None;
        plugin.updated_at = Self::now();
        Ok(Some(plugin.clone()))
    }

    async fn configure(
        &self,
        id: Uuid,
        config: &Value,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError> {
        let mut plugins = self.plugins.lock().await;
        let Some(plugin) = plugins.get_mut(&id) else {
            return Err(RepoError::NotFound);
        };
        if let Some(expected) = expected_version
            && expected != plugin.row_version
        {
            return Err(RepoError::VersionConflict {
                expected,
                current: plugin.row_version,
            });
        }
        if !matches!(
            plugin.status,
            PluginStatus::Installed | PluginStatus::Configured
        ) {
            return Ok(None);
        }
        plugin.status = PluginStatus::Configured;
        plugin.config = config.clone();
        plugin.row_version += 1;
        plugin.last_error = None;
        plugin.updated_at = Self::now();
        Ok(Some(plugin.clone()))
    }

    async fn record_error(&self, id: Uuid, last_error: &str) -> Result<Plugin, RepoError> {
        let mut plugins = self.plugins.lock().await;
        let plugin = plugins.get_mut(&id).ok_or(RepoError::NotFound)?;
        plugin.last_error = Some(last_error.to_owned());
        Ok(plugin.clone())
    }

    async fn delete_tools(&self, keys: &[String]) -> Result<(), RepoError> {
        self.deleted_tools.lock().await.extend(keys.iter().cloned());
        Ok(())
    }

    async fn record_tool_call(&self, call: NewPluginToolCall) -> Result<(), RepoError> {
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

struct PluginGatewayHarness {
    gateway: Arc<McpToolGateway>,
    tool_repo: Arc<FakeToolRepo>,
    plugin_repo: Arc<MemPluginRepo>,
    approvals: Arc<MemApprovals>,
    tasks: Arc<FakeTasks>,
    signer: TokenSigner,
    agent_id: Uuid,
    task_id: Uuid,
    execution_id: Uuid,
}

async fn plugin_gateway_harness(
    instance: ishtar_core::permission::InstancePolicy,
) -> PluginGatewayHarness {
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
        permissions: json!({ "allow": [GENERATED_KEY] }),
        limits: json!({}),
        status: AgentStatus::Active,
        version: 1,
        created_at: epoch,
        updated_at: epoch,
    };
    let tool_repo = Arc::new(FakeToolRepo::default());
    let plugin_repo = Arc::new(MemPluginRepo::default());
    let incoming = scratch_dir("gateway-incoming");
    let manager = Arc::new(
        PluginManager::new(
            plugin_repo.clone(),
            tool_repo.clone(),
            scratch_dir("gateway-data"),
        )
        .with_install_roots(vec![incoming.clone()])
        .with_limits(small_limits()),
    );
    let (source, _sha) = write_bundle(
        &incoming,
        "csv",
        &echo_manifest(),
        &guest_bytes("echo.wat"),
        None,
    );
    let installed = manager.install(&source, None).await.unwrap();
    manager.enable(installed.id, None).await.unwrap();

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
            Arc::new(ishtar_tools::ToolRegistry::new()),
            tool_repo.clone(),
            signer.clone(),
        )
        .with_agents(agents)
        .with_approvals(approvals.clone(), tasks.clone())
        .with_instance_policy(instance)
        .with_plugins(manager.clone()),
    );
    PluginGatewayHarness {
        gateway,
        tool_repo,
        plugin_repo,
        approvals,
        tasks,
        signer,
        agent_id,
        task_id,
        execution_id,
    }
}

impl PluginGatewayHarness {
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

    async fn assign(&self) {
        let record = self
            .tool_repo
            .find_by_key(GENERATED_KEY)
            .await
            .unwrap()
            .unwrap();
        self.tool_repo
            .assign(self.agent_id, record.id, json!({}), true)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn gateway_catalog_and_unassigned_denied() {
    let harness = plugin_gateway_harness(Default::default()).await;

    let catalog = harness.gateway.catalog();
    let descriptor = catalog
        .iter()
        .find(|d| d.key == GENERATED_KEY)
        .expect("plugin tool in catalog");
    assert_eq!(descriptor.risk, Risk::Medium);

    // Unassigned: denied before any plugin execution.
    let err = harness
        .gateway
        .call_tool(GENERATED_KEY, harness.args(json!({ "text": "hi" })))
        .await
        .unwrap_err();
    assert_eq!(err.code, "tool_not_assigned");
    assert!(harness.plugin_repo.tool_calls.lock().await.is_empty());

    // Assigned + explicitly allowed: runs through the gate.
    harness.assign().await;
    let output = harness
        .gateway
        .call_tool(GENERATED_KEY, harness.args(json!({ "text": "hi" })))
        .await
        .unwrap();
    assert_eq!(output.value["text"], "hi");
    let calls = harness.plugin_repo.tool_calls.lock().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].server_name, "plugin:com.example.csv-tools");
    assert_eq!(calls[0].tool_key, GENERATED_KEY);
}

#[tokio::test]
async fn gateway_plugin_approval_and_budget_gating() {
    let instance = ishtar_core::permission::InstancePolicy {
        approval_required: vec![GENERATED_KEY.to_owned()],
        ..Default::default()
    };
    let harness = plugin_gateway_harness(instance).await;
    harness.assign().await;

    // Reject path.
    let args = harness.args(json!({ "text": "approve me not" }));
    let gateway = harness.gateway.clone();
    let pending = tokio::spawn(async move { gateway.call_tool(GENERATED_KEY, args).await });
    let approval = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(approval) = harness.pending_approval().await {
                break approval;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "approval never created"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    assert_eq!(approval.action, GENERATED_KEY);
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
    assert!(harness.plugin_repo.tool_calls.lock().await.is_empty());

    // Approve-once path executes.
    let args = harness.args(json!({ "text": "yes once" }));
    let gateway = harness.gateway.clone();
    let pending = tokio::spawn(async move { gateway.call_tool(GENERATED_KEY, args).await });
    let approval = {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(approval) = harness.pending_approval().await {
                break approval;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "approval never created"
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
    assert_eq!(output.value["text"], "yes once");

    // Budget exhausted denies before execution.
    *harness.tasks.budget_exhausted.lock().await = true;
    let err = harness
        .gateway
        .call_tool(
            GENERATED_KEY,
            harness.args(json!({ "text": "over budget" })),
        )
        .await
        .unwrap_err();
    assert_eq!(err.code, "permission_denied");
}
