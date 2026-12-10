//! EXT-03 MCP manager: persistence-backed lifecycle for external
//! MCP servers (add/update/remove, connect/test/discover, health
//! status, and proxied tool calls).
//!
//! Policy invariants enforced here:
//!
//! - Config is validated into a canonical shape before storage:
//!   stdio `{command, args[], env:{KEY:{secret_ref}}, working_dir?}`
//!   or HTTP `{url, headers?{HEADER:{secret_ref}}, secret_ref?}`.
//!   Raw secret values (top-level or nested), `_execution_token` /
//!   `execution_token`, `approve_always`, and any permission /
//!   security keys are rejected. Secret *values* are never stored,
//!   logged, evented, or serialized to clients — only `secret_ref`
//!   names persist, and API output replaces them with
//!   `has_secret_ref` (see [`public_config`]).
//! - Stdio commands run directly (never through a shell; shell
//!   interpreters are rejected as commands), in a restricted
//!   working directory under `ISHTAR_DATA_DIR/mcp/<slug>` (or an
//!   explicitly pre-approved root), with a minimal environment.
//! - HTTP URLs are SSRF-validated at add/update time and again on
//!   every (re)connect (`validate_public_url`, shared with
//!   `web.fetch`): public http(s) only, no embedded credentials, no
//!   loopback/private/link-local/metadata/reserved targets, DNS
//!   failure fails closed.
//! - Discovery upserts generated tools (`mcp.<slug>.<tool>`,
//!   handler `mcp`, risk `medium`) and assigns **nothing**; calls
//!   still flow through the gateway's assignment + permission +
//!   approval + budget path first. This manager's [`call`] is only
//!   invoked by the gateway after that evaluation.
//! - Status transitions are single guarded repository updates;
//!   `last_error` is bounded and scrubbed; events carry no config,
//!   secrets, args, or results.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use chrono::Utc;

use ishtar_core::permission::scrub_execution_token;
use ishtar_core::ports::{
    AuditRepository, EventStore, McpServer, McpServerRepository, McpServerStatus, McpTransport,
    NewAuditRecord, NewMcpServer, NewMcpToolCall, RepoError, ToolContext, ToolDescriptor,
    ToolOutput, ToolRepository,
};
use ishtar_core::services::sanitize_config_value;
use ishtar_protocol::AggregateRef;
use serde_json::{Map, Value, json};
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::client::{McpClient, bound_text};
use crate::discovery;
use crate::tools::GateError;

/// Keys that may never appear in a stored MCP config (raw secret
/// values, execution tokens, permission/security manipulation).
/// `env`/`headers` *entry names* are exempt (validated separately);
/// their values must be secret-ref objects.
const FORBIDDEN_CONFIG_KEYS: &[&str] = &[
    "token",
    "password",
    "passwd",
    "api_key",
    "apikey",
    "secret",
    "authorization",
    "auth_token",
    "access_token",
    "refresh_token",
    "client_secret",
    "private_key",
    "credential",
    "credentials",
    "bearer",
    "bearer_token",
    "_execution_token",
    "execution_token",
    "approve_always",
    "permissions",
    "permission",
    "security",
    "policy",
];

/// Shell interpreters may never be the MCP server command: servers
/// are executed directly, and a shell would reintroduce injection.
const SHELL_COMMANDS: &[&str] = &[
    "sh",
    "bash",
    "zsh",
    "fish",
    "cmd",
    "powershell",
    "pwsh",
    "nu",
    "elvish",
    "xonsh",
];

const MAX_NAME_CHARS: usize = 120;
const MAX_CONFIG_ENTRIES: usize = 32;
const MAX_ARGS: usize = 64;
const MAX_ARG_CHARS: usize = 1024;
const MAX_LAST_ERROR_CHARS: usize = 300;

/// Operator config patch for [`McpManager::update`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct McpServerPatch {
    pub name: Option<String>,
    pub transport: Option<McpTransport>,
    pub config: Option<Value>,
    pub expected_version: Option<i32>,
}

/// Result of a `test` operation (saved or ephemeral config).
#[derive(Clone, Debug, PartialEq)]
pub struct McpTestResult {
    pub ok: bool,
    pub error_code: Option<String>,
    pub error: Option<String>,
    pub tool_count: usize,
    /// Bounded advertised tool names (never schemas or payloads).
    pub tools: Vec<String>,
}

/// Canonical, validated server config ready for storage/connect.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum ResolvedConfig {
    Stdio {
        command: String,
        args: Vec<String>,
        /// (env key, secret_ref)
        env: Vec<(String, String)>,
        working_dir: Option<String>,
        canonical: Value,
    },
    Http {
        url: String,
        /// (header name, secret_ref)
        headers: Vec<(String, String)>,
        auth_secret_ref: Option<String>,
        canonical: Value,
    },
}

/// Resolves a `secret_ref` name to its value (env or injected).
type SecretResolver = Arc<dyn Fn(&str) -> Option<String> + Send + Sync>;

/// Async `secret_ref` resolver (EXT-05): backed by the encrypted
/// credential store (`ishtar-security::CredentialService`), whose
/// lookup is a database read. Consulted before the synchronous
/// env resolver; a `None` falls through to it.
type AsyncSecretResolver = Arc<
    dyn Fn(String) -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
        + Send
        + Sync,
>;

#[derive(Clone)]
struct ExternalTool {
    descriptor: ToolDescriptor,
    server_id: Uuid,
    remote_name: String,
    validator: Arc<jsonschema::Validator>,
}

/// Persistence-backed manager for external MCP servers. Cheap to
/// clone shares (all state is behind `Arc`/locks).
#[derive(Clone)]
pub struct McpManager {
    repo: Arc<dyn McpServerRepository>,
    tools: Arc<dyn ToolRepository>,
    events: Option<Arc<dyn EventStore>>,
    audit: Option<Arc<dyn AuditRepository>>,
    data_dir: PathBuf,
    preapproved_dirs: Vec<PathBuf>,
    secret_resolver: SecretResolver,
    async_secret_resolver: Option<AsyncSecretResolver>,
    clients: Arc<RwLock<HashMap<Uuid, Arc<McpClient>>>>,
    externals: Arc<RwLock<HashMap<String, ExternalTool>>>,
}

impl McpManager {
    pub fn new(
        repo: Arc<dyn McpServerRepository>,
        tools: Arc<dyn ToolRepository>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            repo,
            tools,
            events: None,
            audit: None,
            data_dir,
            preapproved_dirs: Vec::new(),
            secret_resolver: Arc::new(env_secret_resolver),
            async_secret_resolver: None,
            clients: Arc::new(RwLock::new(HashMap::new())),
            externals: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    /// Wire durable events (used when no audit repository is wired).
    pub fn with_events(mut self, events: Arc<dyn EventStore>) -> Self {
        self.events = Some(events);
        self
    }

    /// Wire the audit repository: lifecycle/tool-call records write
    /// an `audit_logs` row plus the domain event in one transaction.
    pub fn with_audit(mut self, audit: Arc<dyn AuditRepository>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Replace secret resolution. Default: `ISHTAR_MCP_SECRET_<REF>`
    /// environment variables (no external vault is invented).
    pub fn with_secret_resolver<F>(mut self, resolver: F) -> Self
    where
        F: Fn(&str) -> Option<String> + Send + Sync + 'static,
    {
        self.secret_resolver = Arc::new(resolver);
        self
    }

    /// Wire an async secret resolver (EXT-05 encrypted
    /// credentials). It is consulted before the synchronous env
    /// resolver on every connect; unresolved references fall
    /// through to the sync resolver exactly as before. Resolved
    /// values are used only to build the child env / HTTP auth
    /// inside the connect call — never stored, logged, or
    /// serialized.
    pub fn with_async_secret_resolver<F>(mut self, resolver: F) -> Self
    where
        F: Fn(
                String,
            )
                -> std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>
            + Send
            + Sync
            + 'static,
    {
        self.async_secret_resolver = Some(Arc::new(resolver));
        self
    }

    /// Resolve one `secret_ref`: async (encrypted-store) resolver
    /// first, then the synchronous env resolver.
    async fn resolve_secret(&self, reference: &str) -> Option<String> {
        if let Some(resolver) = &self.async_secret_resolver
            && let Some(value) = resolver(reference.to_owned()).await
        {
            return Some(value);
        }
        (self.secret_resolver)(reference)
    }

    /// Additional explicitly pre-approved stdio working-directory
    /// roots (besides `ISHTAR_DATA_DIR/mcp/`).
    pub fn with_preapproved_dirs(mut self, dirs: Vec<PathBuf>) -> Self {
        self.preapproved_dirs = dirs;
        self
    }

    /// Load discovered-tool descriptors from the persisted
    /// capabilities + tool projection (restart path). Best-effort:
    /// servers without capabilities simply contribute nothing.
    pub async fn init(&self) -> Result<(), GateError> {
        let servers = self.repo.list().await.map_err(gate_from_repo)?;
        for server in &servers {
            let Some(entries) = server.capabilities["tools"].as_array() else {
                continue;
            };
            for entry in entries {
                let (Some(key), Some(remote_name)) =
                    (entry["key"].as_str(), entry["remote_name"].as_str())
                else {
                    continue;
                };
                let descriptor = match self.tools.find_by_key(key).await {
                    Ok(Some(record)) => record.descriptor,
                    _ => ToolDescriptor {
                        key: key.to_owned(),
                        name: remote_name.to_owned(),
                        description: String::new(),
                        input_schema: entry["input_schema"].clone(),
                        output_schema: json!({}),
                        risk: ishtar_core::ports::Risk::Medium,
                        timeout: discovery::EXTERNAL_TOOL_TIMEOUT,
                    },
                };
                let validator = compile_validator(&descriptor.input_schema);
                self.externals.write().await.insert(
                    key.to_owned(),
                    ExternalTool {
                        descriptor,
                        server_id: server.id,
                        remote_name: remote_name.to_owned(),
                        validator,
                    },
                );
            }
        }
        Ok(())
    }

    // ---------- CRUD ----------

    pub async fn create(
        &self,
        name: &str,
        transport: McpTransport,
        config: Value,
    ) -> Result<McpServer, GateError> {
        let name = validate_name(name)?;
        let resolved = parse_config(transport, &config, &self.data_dir, &self.preapproved_dirs)?;
        if let ResolvedConfig::Http { url, .. } = &resolved {
            validate_http_url(url).await?;
        }
        let server = self
            .repo
            .create(NewMcpServer {
                name: name.clone(),
                transport,
                config: resolved.canonical().clone(),
            })
            .await
            .map_err(gate_from_repo)?;
        self.emit(
            server.id,
            "mcp.server.created",
            json!({
                "server_id": server.id,
                "name": server.name,
                "transport": server.transport.as_str(),
                "status": server.status.as_str(),
            }),
        )
        .await;
        Ok(server)
    }

    pub async fn get(&self, id: Uuid) -> Result<McpServer, GateError> {
        self.repo
            .get(id)
            .await
            .map_err(gate_from_repo)?
            .ok_or_else(|| GateError::new("not_found", "MCP server not found"))
    }

    pub async fn list(&self) -> Result<Vec<McpServer>, GateError> {
        self.repo.list().await.map_err(gate_from_repo)
    }

    pub async fn update(&self, id: Uuid, patch: McpServerPatch) -> Result<McpServer, GateError> {
        let current = self.get(id).await?;
        let name = match &patch.name {
            Some(name) => validate_name(name)?,
            None => current.name.clone(),
        };
        let transport = patch.transport.unwrap_or(current.transport);
        let config_value = patch
            .config
            .clone()
            .unwrap_or_else(|| current.config.clone());
        let resolved = parse_config(
            transport,
            &config_value,
            &self.data_dir,
            &self.preapproved_dirs,
        )?;
        if let ResolvedConfig::Http { url, .. } = &resolved {
            validate_http_url(url).await?;
        }
        let canonical = resolved.canonical().clone();
        let identity_changed =
            name != current.name || transport != current.transport || canonical != current.config;

        let updated = self
            .repo
            .update(id, &name, transport, &canonical, patch.expected_version)
            .await
            .map_err(gate_from_repo)?;

        if identity_changed {
            self.disconnect_client(id).await;
            if name != current.name || transport != current.transport {
                // Generated tool keys embed the server slug: a rename
                // or transport switch orphans them, so drop the old
                // generated tools (assignments cascade in Postgres)
                // and require a fresh discovery.
                let keys = self.generated_keys_for(&current).await;
                if !keys.is_empty() {
                    let _ = self.repo.delete_tools(&keys).await;
                }
                self.externals
                    .write()
                    .await
                    .retain(|_, ext| ext.server_id != id);
            }
            let updated = self
                .repo
                .update_status(id, McpServerStatus::Disabled, None, None)
                .await
                .map_err(gate_from_repo)?;
            self.emit(
                id,
                "mcp.server.updated",
                json!({
                    "server_id": id,
                    "name": updated.name,
                    "transport": updated.transport.as_str(),
                    "status": updated.status.as_str(),
                    "version": updated.version,
                }),
            )
            .await;
            return Ok(updated);
        }

        self.emit(
            id,
            "mcp.server.updated",
            json!({
                "server_id": id,
                "name": updated.name,
                "transport": updated.transport.as_str(),
                "status": updated.status.as_str(),
                "version": updated.version,
            }),
        )
        .await;
        Ok(updated)
    }

    pub async fn remove(&self, id: Uuid) -> Result<(), GateError> {
        let current = self.get(id).await?;
        self.disconnect_client(id).await;
        let keys = self.generated_keys_for(&current).await;
        if !keys.is_empty() {
            self.repo
                .delete_tools(&keys)
                .await
                .map_err(gate_from_repo)?;
        }
        self.externals
            .write()
            .await
            .retain(|_, ext| ext.server_id != id);
        if !self.repo.delete(id).await.map_err(gate_from_repo)? {
            return Err(GateError::new("not_found", "MCP server not found"));
        }
        self.emit(
            id,
            "mcp.server.removed",
            json!({ "server_id": id, "name": current.name }),
        )
        .await;
        Ok(())
    }

    // ---------- connection lifecycle ----------

    pub async fn connect(&self, id: Uuid) -> Result<McpServer, GateError> {
        let server = self.get(id).await?;
        if server.status == McpServerStatus::Connected
            && self.clients.read().await.contains_key(&id)
        {
            return Ok(server);
        }
        let claimed = self
            .repo
            .transition(
                id,
                &[
                    McpServerStatus::Disabled,
                    McpServerStatus::Failed,
                    McpServerStatus::NeedsAuth,
                ],
                McpServerStatus::Connecting,
                None,
                None,
            )
            .await
            .map_err(gate_from_repo)?;
        if claimed.is_none() {
            let current = self.get(id).await?;
            if current.status == McpServerStatus::Connected {
                return Ok(current);
            }
            return Err(GateError::new(
                "invalid_transition",
                format!(
                    "cannot connect while server status is {}",
                    current.status.as_str()
                ),
            ));
        }
        self.connect_claimed(id).await
    }

    /// Connect after the row is already claimed as `connecting`
    /// (shared by `connect` and health-driven reconnects).
    pub(crate) async fn connect_claimed(&self, id: Uuid) -> Result<McpServer, GateError> {
        let server = self.get(id).await?;
        match self.connect_client_for(&server).await {
            Ok(client) => {
                self.clients.write().await.insert(id, client);
                let updated = self
                    .repo
                    .update_status(id, McpServerStatus::Connected, None, None)
                    .await
                    .map_err(gate_from_repo)?;
                self.emit(
                    id,
                    "mcp.server.connected",
                    json!({
                        "server_id": id,
                        "name": updated.name,
                        "transport": updated.transport.as_str(),
                    }),
                )
                .await;
                Ok(updated)
            }
            Err(error) => {
                let needs_auth = error.code == "needs_auth" || is_auth_error(&error);
                let status = if needs_auth {
                    McpServerStatus::NeedsAuth
                } else {
                    McpServerStatus::Failed
                };
                let last_error = bound_text(&error.message, MAX_LAST_ERROR_CHARS);
                let _ = self
                    .repo
                    .transition(
                        id,
                        &[McpServerStatus::Connecting],
                        status,
                        Some(&last_error),
                        None,
                    )
                    .await;
                self.emit(
                    id,
                    "mcp.server.failed",
                    json!({
                        "server_id": id,
                        "name": server.name,
                        "status": status.as_str(),
                        "error_code": error.code,
                    }),
                )
                .await;
                Err(error)
            }
        }
    }

    /// Enable = connect (there is no enabled-but-offline status).
    pub async fn enable(&self, id: Uuid) -> Result<McpServer, GateError> {
        let server = self.get(id).await?;
        let updated = if server.status == McpServerStatus::Connected {
            server
        } else {
            self.connect(id).await?
        };
        self.emit(
            id,
            "mcp.server.enabled",
            json!({ "server_id": id, "name": updated.name, "status": updated.status.as_str() }),
        )
        .await;
        Ok(updated)
    }

    pub async fn disable(&self, id: Uuid) -> Result<McpServer, GateError> {
        let _ = self.get(id).await?;
        self.disconnect_client(id).await;
        let updated = self
            .repo
            .update_status(id, McpServerStatus::Disabled, None, None)
            .await
            .map_err(gate_from_repo)?;
        self.emit(
            id,
            "mcp.server.disabled",
            json!({ "server_id": id, "name": updated.name }),
        )
        .await;
        Ok(updated)
    }

    /// Close the transport and park a connected/connecting server
    /// back at `disabled` (no `disabled` event; see `disable`).
    pub async fn disconnect(&self, id: Uuid) -> Result<McpServer, GateError> {
        let server = self.get(id).await?;
        self.disconnect_client(id).await;
        if matches!(
            server.status,
            McpServerStatus::Connected | McpServerStatus::Connecting
        ) {
            let updated = self
                .repo
                .update_status(id, McpServerStatus::Disabled, None, None)
                .await
                .map_err(gate_from_repo)?;
            return Ok(updated);
        }
        Ok(server)
    }

    /// Ephemeral probe of a saved server. Never changes its stored
    /// status; a live client is reused, otherwise a throwaway
    /// connection is made and closed.
    pub async fn test(&self, id: Uuid) -> Result<McpTestResult, GateError> {
        let server = self.get(id).await?;
        let live = self.clients.read().await.get(&id).cloned();
        let result = match live {
            Some(client) => probe_client(&client).await,
            None => match self.connect_client_for(&server).await {
                Ok(client) => {
                    let probed = probe_client(&client).await;
                    client.disconnect().await;
                    probed
                }
                Err(error) => McpTestResult {
                    ok: false,
                    error_code: Some(error.code.clone()),
                    error: Some(bound_text(&error.message, MAX_LAST_ERROR_CHARS)),
                    tool_count: 0,
                    tools: Vec::new(),
                },
            },
        };
        self.emit(
            id,
            "mcp.server.tested",
            json!({
                "server_id": id,
                "name": server.name,
                "ok": result.ok,
                "tool_count": result.tool_count,
            }),
        )
        .await;
        Ok(result)
    }

    /// Ephemeral probe of an unsaved config (the `POST .../test`
    /// route). Nothing is persisted.
    pub async fn test_config(
        &self,
        name: Option<&str>,
        transport: McpTransport,
        config: Value,
    ) -> Result<McpTestResult, GateError> {
        let name = name.unwrap_or("test").to_owned();
        let resolved = parse_config(transport, &config, &self.data_dir, &self.preapproved_dirs)?;
        let pseudo = McpServer {
            id: Uuid::now_v7(),
            name: name.clone(),
            transport,
            config: resolved.canonical().clone(),
            status: McpServerStatus::Disabled,
            capabilities: json!({}),
            last_error: None,
            version: 1,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        match self.connect_client_for(&pseudo).await {
            Ok(client) => {
                let probed = probe_client(&client).await;
                client.disconnect().await;
                Ok(probed)
            }
            Err(error) => Ok(McpTestResult {
                ok: false,
                error_code: Some(error.code.clone()),
                error: Some(bound_text(&error.message, MAX_LAST_ERROR_CHARS)),
                tool_count: 0,
                tools: Vec::new(),
            }),
        }
    }

    // ---------- discovery ----------

    pub async fn discover(&self, id: Uuid) -> Result<McpServer, GateError> {
        let server = self.get(id).await?;
        let client = match self.clients.read().await.get(&id).cloned() {
            Some(client) => client,
            None => {
                if server.status == McpServerStatus::Disabled {
                    return Err(GateError::new(
                        "invalid_transition",
                        "server is disabled; connect before discovery",
                    ));
                }
                self.connect(id).await?;
                self.clients
                    .read()
                    .await
                    .get(&id)
                    .cloned()
                    .ok_or_else(|| GateError::new("tool_unavailable", "server not connected"))?
            }
        };

        let tools = match client.list_tools().await {
            Ok(tools) => tools,
            Err(error) => {
                self.mark_failed(id, &error.message).await;
                return Err(error);
            }
        };
        // Resources/prompts are advisory: a tool-only server may not
        // implement them. Their absence degrades to empty lists; a
        // tools/list failure (above) is the hard failure.
        let resources = client.list_resources().await.unwrap_or_default();
        let prompts = client.list_prompts().await.unwrap_or_default();

        let slug = discovery::slugify(&server.name, 48);
        let mut entries: Vec<(String, crate::client::DiscoveredTool, Value, Value)> =
            Vec::with_capacity(tools.len());
        for remote in &tools {
            let key = self.resolve_tool_key(id, &slug, &server, remote).await;
            let input_schema = discovery::clean_input_schema(&remote.input_schema);
            let output_schema = discovery::clean_output_schema(remote.output_schema.as_ref());
            let descriptor = discovery::descriptor_for(&key, remote, &input_schema);
            self.tools
                .upsert(ishtar_core::ports::NewToolRecord {
                    handler: "mcp".to_owned(),
                    enabled: true,
                    descriptor: descriptor.clone(),
                })
                .await
                .map_err(gate_from_repo)?;
            let validator = compile_validator(&input_schema);
            self.externals.write().await.insert(
                key.clone(),
                ExternalTool {
                    descriptor,
                    server_id: id,
                    remote_name: remote.name.clone(),
                    validator,
                },
            );
            entries.push((key, remote.clone(), input_schema, output_schema));
        }

        let capabilities = discovery::capabilities_value(
            &server.name,
            client.peer_name(),
            client.peer_version(),
            &entries,
            &resources,
            &prompts,
        );
        let updated = self
            .repo
            .update_status(id, McpServerStatus::Connected, None, Some(&capabilities))
            .await
            .map_err(gate_from_repo)?;
        self.emit(
            id,
            "mcp.server.discovered",
            json!({
                "server_id": id,
                "name": server.name,
                "tool_count": entries.len(),
                "resource_count": resources.len(),
                "prompt_count": prompts.len(),
            }),
        )
        .await;
        Ok(updated)
    }

    /// Resolve the registry key for one remote tool, suffixing
    /// deterministically when another server (or a different remote
    /// tool) already owns the base key.
    async fn resolve_tool_key(
        &self,
        server_id: Uuid,
        slug: &str,
        server: &McpServer,
        remote: &crate::client::DiscoveredTool,
    ) -> String {
        let base = discovery::external_tool_key(slug, &remote.name);
        // Keys this server already owned (previous discovery).
        let owned: Vec<String> = server.capabilities["tools"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| {
                        (e["remote_name"].as_str() == Some(remote.name.as_str()))
                            .then(|| e["key"].as_str().map(str::to_owned))
                            .flatten()
                    })
                    .collect()
            })
            .unwrap_or_default();
        for suffix in 0..100usize {
            let candidate = if suffix == 0 {
                base.clone()
            } else {
                format!("{base}-{suffix}")
            };
            if owned.iter().any(|owned| owned == &candidate) {
                return candidate;
            }
            let cached_owner = {
                let cache = self.externals.read().await;
                cache
                    .get(&candidate)
                    .map(|ext| (ext.server_id, ext.remote_name.clone()))
            };
            if let Some((owner_id, owner_remote)) = cached_owner {
                if owner_id == server_id && owner_remote == remote.name {
                    return candidate;
                }
                continue;
            }
            match self.tools.find_by_key(&candidate).await {
                Ok(Some(record)) if record.handler == "mcp" => continue,
                Ok(Some(_)) => continue,
                _ => return candidate,
            }
        }
        // Exhaustion is practically unreachable (100 siblings); fall
        // back to the base key and let the upsert surface conflicts.
        base
    }

    // ---------- catalog + dispatch (gateway path) ----------

    /// Sync descriptor lookup for the gateway catalog merge.
    pub fn descriptor(&self, tool_key: &str) -> Option<ToolDescriptor> {
        self.externals
            .try_read()
            .ok()
            .and_then(|cache| cache.get(tool_key).map(|ext| ext.descriptor.clone()))
    }

    /// Every discovered external descriptor, key order.
    pub fn catalog(&self) -> Vec<ToolDescriptor> {
        let Ok(cache) = self.externals.try_read() else {
            return Vec::new();
        };
        let mut out: Vec<ToolDescriptor> =
            cache.values().map(|ext| ext.descriptor.clone()).collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out.dedup_by(|a, b| a.key == b.key);
        out
    }

    /// Dispatch one external call. The gateway calls this only
    /// after assignment + permission (+ approval/budget) evaluation;
    /// this method performs input validation, the transport call,
    /// output wrap/scrub (in the client), `tool_calls` recording,
    /// and health marking on transport failure.
    pub async fn call(
        &self,
        tool_key: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, GateError> {
        let (server_id, remote_name, validator) = {
            let cache = self.externals.read().await;
            match cache.get(tool_key) {
                Some(ext) => (
                    ext.server_id,
                    ext.remote_name.clone(),
                    ext.validator.clone(),
                ),
                None => {
                    return Err(GateError::new("tool_not_found", "external tool not found"));
                }
            }
        };
        let server = self.repo.get(server_id).await.map_err(gate_from_repo)?;
        let Some(server) = server else {
            return Err(GateError::new("tool_not_found", "external tool not found"));
        };
        if server.status == McpServerStatus::Disabled {
            return Err(GateError::new("tool_disabled", "MCP server is disabled"));
        }
        let client = self
            .clients
            .read()
            .await
            .get(&server_id)
            .cloned()
            .ok_or_else(|| GateError::new("tool_unavailable", "MCP server not connected"))?;

        // The gateway already stripped the execution token; scrub
        // again defensively before the args leave ISHTAR.
        let send_args = scrub_execution_token(&args);
        if let Some(problem) = first_validation_problem(&validator, &send_args) {
            return Err(GateError::new("invalid_args", problem));
        }
        // Stored copy gets the stricter secret-key scrub.
        let stored_args = sanitize_config_value(&send_args);

        match client.call_tool(&remote_name, send_args).await {
            Ok(output) => {
                self.record_call(
                    ctx,
                    tool_key,
                    &server.name,
                    stored_args,
                    Some(output.value.clone()),
                    None,
                )
                .await;
                self.emit(
                    server_id,
                    "mcp.tool_call",
                    json!({
                        "server_id": server_id,
                        "server_name": server.name,
                        "tool_key": tool_key,
                        "remote_tool": remote_name,
                        "risk": "medium",
                        "truncated": output.truncated,
                        "success": true,
                    }),
                )
                .await;
                Ok(output)
            }
            Err(error) => {
                self.record_call(
                    ctx,
                    tool_key,
                    &server.name,
                    stored_args,
                    None,
                    Some(error.message.clone()),
                )
                .await;
                self.emit(
                    server_id,
                    "mcp.tool_call",
                    json!({
                        "server_id": server_id,
                        "server_name": server.name,
                        "tool_key": tool_key,
                        "remote_tool": remote_name,
                        "risk": "medium",
                        "success": false,
                        "error_code": error.code,
                    }),
                )
                .await;
                if error.code == "tool_unavailable" {
                    self.mark_failed(server_id, &error.message).await;
                }
                Err(error)
            }
        }
    }

    async fn record_call(
        &self,
        ctx: &ToolContext,
        tool_key: &str,
        server_name: &str,
        args: Value,
        result: Option<Value>,
        error: Option<String>,
    ) {
        let Some(execution_id) = ctx.execution_id else {
            return;
        };
        let _ = self
            .repo
            .record_tool_call(NewMcpToolCall {
                execution_id,
                tool_key: tool_key.to_owned(),
                server_name: server_name.to_owned(),
                args,
                result: result.map(|v| sanitize_config_value(&v)),
                error: error.map(|e| bound_text(&e, MAX_LAST_ERROR_CHARS)),
            })
            .await;
    }

    /// Transport-level failure: drop the client and transition
    /// connected/connecting → failed (single guarded update).
    pub(crate) async fn mark_failed(&self, id: Uuid, message: &str) {
        self.disconnect_client(id).await;
        let last_error = bound_text(message, MAX_LAST_ERROR_CHARS);
        if let Ok(Some(_)) = self
            .repo
            .transition(
                id,
                &[McpServerStatus::Connected, McpServerStatus::Connecting],
                McpServerStatus::Failed,
                Some(&last_error),
                None,
            )
            .await
        {
            let name = self
                .repo
                .get(id)
                .await
                .ok()
                .flatten()
                .map(|s| s.name)
                .unwrap_or_default();
            self.emit(
                id,
                "mcp.server.failed",
                json!({ "server_id": id, "name": name, "status": "failed" }),
            )
            .await;
        }
    }

    pub(crate) async fn disconnect_client(&self, id: Uuid) {
        let client = self.clients.write().await.remove(&id);
        if let Some(client) = client {
            client.disconnect().await;
        }
    }

    pub(crate) async fn live_client(&self, id: Uuid) -> Option<Arc<McpClient>> {
        self.clients.read().await.get(&id).cloned()
    }

    /// Health-driven reconnect claim: `failed`/`needs_auth` →
    /// `connecting` in one guarded update.
    pub(crate) async fn claim_for_reconnect(&self, id: Uuid) -> bool {
        matches!(
            self.repo
                .transition(
                    id,
                    &[McpServerStatus::Failed, McpServerStatus::NeedsAuth],
                    McpServerStatus::Connecting,
                    None,
                    None,
                )
                .await,
            Ok(Some(_))
        )
    }

    async fn generated_keys_for(&self, server: &McpServer) -> Vec<String> {
        let mut keys: Vec<String> = server.capabilities["tools"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| e["key"].as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let cache = self.externals.read().await;
        for (key, ext) in cache.iter() {
            if ext.server_id == server.id && !keys.contains(key) {
                keys.push(key.clone());
            }
        }
        drop(cache);
        // Plus any projection rows under this server's slug prefix
        // (covers rows seeded before a discovery snapshot existed).
        let prefix = format!("mcp.{}.", discovery::slugify(&server.name, 48));
        if let Ok(records) = self.tools.list(false).await {
            for record in records {
                if record.handler == "mcp"
                    && record.descriptor.key.starts_with(&prefix)
                    && !keys.contains(&record.descriptor.key)
                {
                    keys.push(record.descriptor.key);
                }
            }
        }
        keys
    }

    /// Build a connected client for one server row (no status
    /// writes). HTTP URLs are SSRF-validated here — i.e. on every
    /// connect/reconnect/test — never only at add time.
    async fn connect_client_for(&self, server: &McpServer) -> Result<Arc<McpClient>, GateError> {
        let resolved = parse_config(
            server.transport,
            &server.config,
            &self.data_dir,
            &self.preapproved_dirs,
        )?;
        match resolved {
            ResolvedConfig::Stdio {
                command,
                args,
                env,
                working_dir,
                ..
            } => {
                let slug = discovery::slugify(&server.name, 48);
                let dir = self.resolve_working_dir(&slug, working_dir.as_deref())?;
                let mut pairs: Vec<(String, String)> = Vec::with_capacity(env.len());
                for (key, reference) in &env {
                    if let Some(value) = self.resolve_secret(reference).await {
                        pairs.push((key.clone(), value));
                    }
                }
                let client =
                    McpClient::connect_stdio(&server.name, &command, &args, &pairs, &dir).await?;
                Ok(Arc::new(client))
            }
            ResolvedConfig::Http {
                url,
                headers,
                auth_secret_ref,
                ..
            } => {
                validate_http_url(&url).await?;
                let auth = match &auth_secret_ref {
                    Some(reference) => match self.resolve_secret(reference).await {
                        Some(value) => Some(value),
                        None => {
                            return Err(GateError::new(
                                "needs_auth",
                                "auth secret reference could not be resolved",
                            ));
                        }
                    },
                    None => None,
                };
                let mut resolved_headers: Vec<(String, String)> = Vec::new();
                for (name, reference) in &headers {
                    if let Some(value) = self.resolve_secret(reference).await {
                        resolved_headers.push((name.clone(), value));
                    }
                }
                let client =
                    McpClient::connect_http(&server.name, &url, resolved_headers, auth).await?;
                Ok(Arc::new(client))
            }
        }
    }

    fn resolve_working_dir(
        &self,
        slug: &str,
        user_supplied: Option<&str>,
    ) -> Result<PathBuf, GateError> {
        let mcp_root = self.data_dir.join("mcp");
        let candidate = match user_supplied {
            None => mcp_root.join(slug),
            Some(raw) => lexical_absolute(raw)?,
        };
        let mut roots: Vec<PathBuf> = vec![mcp_root];
        roots.extend(self.preapproved_dirs.iter().cloned());
        if !roots.iter().any(|root| is_within(&candidate, root)) {
            return Err(GateError::new(
                "invalid_config",
                "working_dir is outside the allowed MCP workspaces",
            ));
        }
        std::fs::create_dir_all(&candidate).map_err(|_| {
            GateError::new("invalid_config", "could not create MCP working directory")
        })?;
        // Re-check after canonicalization (symlink escapes fail closed).
        let canonical = candidate.canonicalize().map_err(|_| {
            GateError::new("invalid_config", "MCP working directory is not accessible")
        })?;
        let mut canonical_roots = Vec::new();
        for root in &roots {
            if let Ok(canon) = root.canonicalize() {
                canonical_roots.push(canon);
            } else {
                canonical_roots.push(root.clone());
            }
        }
        if !canonical_roots
            .iter()
            .any(|root| is_within(&canonical, root))
        {
            return Err(GateError::new(
                "invalid_config",
                "working_dir resolves outside the allowed MCP workspaces",
            ));
        }
        Ok(canonical)
    }

    /// Emit one scrubbed domain event (audit row + event when an
    /// audit repository is wired, otherwise the bare event).
    pub(crate) async fn emit(&self, server_id: Uuid, r#type: &str, data: Value) {
        let data = sanitize_config_value(&data);
        let event = ishtar_core::ports::NewEvent::new(
            r#type.to_owned(),
            AggregateRef {
                r#type: "mcp_server".to_owned(),
                id: server_id,
            },
            data.clone(),
        );
        if let Some(audit) = &self.audit {
            let name = data["name"].as_str().unwrap_or_default().to_owned();
            let _ = audit
                .record(
                    NewAuditRecord {
                        actor_type: "system".to_owned(),
                        actor_id: None,
                        action: r#type.to_owned(),
                        target_type: "mcp_server".to_owned(),
                        target_id: Some(server_id.to_string()),
                        payload: json!({
                            "name": name,
                            "event": r#type,
                            "server_id": server_id,
                        }),
                    },
                    event,
                )
                .await;
            return;
        }
        if let Some(events) = &self.events {
            let _ = events.append(event).await;
        }
    }
}

impl ResolvedConfig {
    pub(crate) fn canonical(&self) -> &Value {
        match self {
            Self::Stdio { canonical, .. } => canonical,
            Self::Http { canonical, .. } => canonical,
        }
    }
}

async fn probe_client(client: &McpClient) -> McpTestResult {
    match client.list_tools().await {
        Ok(tools) => McpTestResult {
            ok: true,
            error_code: None,
            error: None,
            tool_count: tools.len(),
            tools: tools
                .iter()
                .map(|tool| bound_text(&tool.name, 200))
                .collect(),
        },
        Err(error) => McpTestResult {
            ok: false,
            error_code: Some(error.code.clone()),
            error: Some(bound_text(&error.message, MAX_LAST_ERROR_CHARS)),
            tool_count: 0,
            tools: Vec::new(),
        },
    }
}

fn compile_validator(schema: &Value) -> Arc<jsonschema::Validator> {
    let schema = if matches!(schema, Value::Object(_)) {
        schema.clone()
    } else {
        discovery::permissive_schema()
    };
    Arc::new(jsonschema::validator_for(&schema).unwrap_or_else(|_| {
        jsonschema::validator_for(&discovery::permissive_schema())
            .expect("permissive schema compiles")
    }))
}

fn first_validation_problem(validator: &jsonschema::Validator, instance: &Value) -> Option<String> {
    let mut errors = validator.iter_errors(instance);
    errors.next().map(|error| {
        let path = error.instance_path().to_string();
        let path = if path.is_empty() {
            "$".to_owned()
        } else {
            path
        };
        let message = format!("{path}: {:?}", error.kind());
        bound_text(&message, MAX_LAST_ERROR_CHARS)
    })
}

pub(crate) fn gate_from_repo(error: RepoError) -> GateError {
    match error {
        RepoError::NotFound => GateError::new("not_found", "MCP server not found"),
        RepoError::Conflict(message) => {
            GateError::new("conflict", bound_text(&message, MAX_LAST_ERROR_CHARS))
        }
        RepoError::VersionConflict { expected, current } => GateError::new(
            "version_conflict",
            format!("version conflict: expected {expected}, current version is {current}"),
        ),
        RepoError::Validation(message) => {
            GateError::new("invalid_config", bound_text(&message, MAX_LAST_ERROR_CHARS))
        }
        RepoError::Database(_) => GateError::new("internal", "MCP server store failed"),
    }
}

fn is_auth_error(error: &GateError) -> bool {
    let message = error.message.to_ascii_lowercase();
    message.contains("401")
        || message.contains("403")
        || message.contains("unauthorized")
        || message.contains("needs_auth")
}

/// Default secret resolution: `ISHTAR_MCP_SECRET_<REF>` env vars.
/// No external vault is invented; an unset reference simply does
/// not resolve (HTTP auth then reports `needs_auth`).
fn env_secret_resolver(reference: &str) -> Option<String> {
    let suffix: String = reference
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_uppercase()
            } else {
                '_'
            }
        })
        .collect();
    std::env::var(format!("ISHTAR_MCP_SECRET_{suffix}"))
        .ok()
        .filter(|value| !value.is_empty())
}

// ---------- config validation ----------

pub(crate) fn validate_name(name: &str) -> Result<String, GateError> {
    let trimmed = name.trim();
    if trimmed.is_empty()
        || trimmed.chars().count() > MAX_NAME_CHARS
        || trimmed.chars().any(|c| c.is_control())
    {
        return Err(GateError::new(
            "invalid_config",
            "name must be 1-120 printable characters",
        ));
    }
    Ok(trimmed.to_owned())
}

fn invalid(message: impl Into<String>) -> GateError {
    GateError::new("invalid_config", message.into())
}

pub(crate) fn parse_config(
    transport: McpTransport,
    config: &Value,
    data_dir: &Path,
    preapproved_dirs: &[PathBuf],
) -> Result<ResolvedConfig, GateError> {
    let object = config
        .as_object()
        .ok_or_else(|| invalid("config must be a JSON object"))?;
    scan_forbidden(config, true)?;
    match transport {
        McpTransport::Stdio => {
            reject_unknown_keys(object, &["command", "args", "env", "working_dir"])?;
            let command = required_string(object, "command")?;
            validate_command(&command)?;
            let args = match object.get("args") {
                None => Vec::new(),
                Some(Value::Array(items)) => {
                    if items.len() > MAX_ARGS {
                        return Err(invalid("args has too many entries"));
                    }
                    let mut out = Vec::with_capacity(items.len());
                    for item in items {
                        let text = item
                            .as_str()
                            .ok_or_else(|| invalid("args entries must be strings"))?;
                        if text.chars().count() > MAX_ARG_CHARS
                            || text.chars().any(|c| c.is_control() && c != '\t')
                        {
                            return Err(invalid("args entry is invalid"));
                        }
                        out.push(text.to_owned());
                    }
                    out
                }
                Some(_) => return Err(invalid("args must be an array of strings")),
            };
            let env = match object.get("env") {
                None => Vec::new(),
                Some(value) => parse_secret_ref_map(value, "env", validate_env_key)?,
            };
            let working_dir = match object.get("working_dir") {
                None => None,
                Some(Value::String(text)) => {
                    // Syntactic restriction now; canonical re-check
                    // (and creation) happens at connect time.
                    let candidate = lexical_absolute(text)?;
                    let mcp_root = data_dir.join("mcp");
                    let mut roots = vec![mcp_root];
                    roots.extend(preapproved_dirs.iter().cloned());
                    if !roots.iter().any(|root| is_within(&candidate, root)) {
                        return Err(invalid("working_dir is outside the allowed MCP workspaces"));
                    }
                    Some(text.clone())
                }
                Some(_) => return Err(invalid("working_dir must be a string path")),
            };
            let mut canonical_env = Map::new();
            for (key, reference) in &env {
                canonical_env.insert(key.clone(), json!({ "secret_ref": reference }));
            }
            let mut canonical = Map::new();
            canonical.insert("command".to_owned(), json!(command));
            canonical.insert(
                "args".to_owned(),
                Value::Array(args.iter().map(|a| json!(a)).collect()),
            );
            if !env.is_empty() {
                canonical.insert("env".to_owned(), Value::Object(canonical_env));
            }
            if let Some(working) = &working_dir {
                canonical.insert("working_dir".to_owned(), json!(working));
            }
            Ok(ResolvedConfig::Stdio {
                command,
                args,
                env,
                working_dir,
                canonical: Value::Object(canonical),
            })
        }
        McpTransport::Http => {
            reject_unknown_keys(object, &["url", "headers", "secret_ref"])?;
            let url = required_string(object, "url")?;
            validate_url_shape(&url)?;
            let headers = match object.get("headers") {
                None => Vec::new(),
                Some(value) => parse_secret_ref_map(value, "headers", validate_header_name)?,
            };
            let auth_secret_ref = match object.get("secret_ref") {
                None => None,
                Some(Value::String(reference)) => {
                    validate_secret_ref(reference)?;
                    Some(reference.clone())
                }
                Some(_) => return Err(invalid("secret_ref must be a string")),
            };
            let mut canonical_headers = Map::new();
            for (name, reference) in &headers {
                canonical_headers.insert(name.clone(), json!({ "secret_ref": reference }));
            }
            let mut canonical = Map::new();
            canonical.insert("url".to_owned(), json!(url));
            if !headers.is_empty() {
                canonical.insert("headers".to_owned(), Value::Object(canonical_headers));
            }
            if let Some(reference) = &auth_secret_ref {
                canonical.insert("secret_ref".to_owned(), json!(reference));
            }
            Ok(ResolvedConfig::Http {
                url,
                headers,
                auth_secret_ref,
                canonical: Value::Object(canonical),
            })
        }
    }
}

fn reject_unknown_keys(object: &Map<String, Value>, allowed: &[&str]) -> Result<(), GateError> {
    for key in object.keys() {
        if !allowed.iter().any(|a| *a == key) {
            return Err(invalid(format!("config key {key:?} is not allowed")));
        }
    }
    Ok(())
}

fn required_string(object: &Map<String, Value>, key: &str) -> Result<String, GateError> {
    match object.get(key) {
        Some(Value::String(text)) if !text.trim().is_empty() => Ok(text.clone()),
        _ => Err(invalid(format!("config.{key} must be a non-empty string"))),
    }
}

/// Recursive forbidden-key scan. `env`/`headers` entry *names* are
/// exempt (their shapes are validated separately); everything else
/// — including keys inside a secret-ref object — is scanned.
fn scan_forbidden(value: &Value, top_level: bool) -> Result<(), GateError> {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                let lower = key.to_ascii_lowercase();
                if !(top_level && (lower == "env" || lower == "headers"))
                    && FORBIDDEN_CONFIG_KEYS.contains(&lower.as_str())
                {
                    return Err(invalid(format!(
                        "config contains forbidden key {key:?}; use secret_ref instead"
                    )));
                }
                // Entry names under env/headers are not scanned, but
                // their values (secret-ref objects) still are.
                let child_top = top_level && (lower == "env" || lower == "headers");
                if child_top {
                    if let Value::Object(entries) = entry {
                        for sub in entries.values() {
                            scan_forbidden(sub, false)?;
                        }
                    }
                } else {
                    scan_forbidden(entry, false)?;
                }
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                scan_forbidden(item, false)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

fn validate_command(command: &str) -> Result<(), GateError> {
    if command.chars().count() > 512 || command.chars().any(|c| c.is_control()) {
        return Err(invalid("command is invalid"));
    }
    let basename = command
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(command)
        .to_ascii_lowercase();
    let stem = basename
        .strip_suffix(".exe")
        .or_else(|| basename.strip_suffix(".bat"))
        .or_else(|| basename.strip_suffix(".cmd"))
        .unwrap_or(&basename);
    if SHELL_COMMANDS.contains(&stem) {
        return Err(invalid(
            "shell interpreters cannot be MCP server commands; configure the server executable directly",
        ));
    }
    Ok(())
}

fn validate_env_key(key: &str) -> Result<(), GateError> {
    let valid = !key.is_empty()
        && key.len() <= 128
        && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
        && key
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphabetic() || c == '_');
    if valid {
        Ok(())
    } else {
        Err(invalid("env keys must be valid variable names"))
    }
}

fn validate_header_name(name: &str) -> Result<(), GateError> {
    const TOKEN_CHARS: &str = "!#$%&'*+-.^_`|~";
    let valid = !name.is_empty()
        && name.len() <= 128
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || TOKEN_CHARS.contains(c));
    if valid {
        Ok(())
    } else {
        Err(invalid("header names must be valid HTTP tokens"))
    }
}

fn validate_secret_ref(reference: &str) -> Result<(), GateError> {
    let valid = !reference.is_empty()
        && reference.len() <= 128
        && reference
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
        && reference
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_alphanumeric());
    if valid {
        Ok(())
    } else {
        Err(invalid("secret_ref must be a bounded reference name"))
    }
}

/// Parse `{NAME: {secret_ref}}` maps (env / headers). Plain string
/// values are rejected: only references may be stored.
fn parse_secret_ref_map(
    value: &Value,
    field: &str,
    validate_key: fn(&str) -> Result<(), GateError>,
) -> Result<Vec<(String, String)>, GateError> {
    let object = value
        .as_object()
        .ok_or_else(|| invalid(format!("config.{field} must be an object")))?;
    if object.len() > MAX_CONFIG_ENTRIES {
        return Err(invalid(format!("config.{field} has too many entries")));
    }
    let mut out = Vec::with_capacity(object.len());
    for (key, entry) in object {
        validate_key(key)?;
        let entry_object = entry
            .as_object()
            .ok_or_else(|| invalid(format!("config.{field}.{key} must be a secret_ref object")))?;
        if entry_object.len() != 1 || !entry_object.contains_key("secret_ref") {
            return Err(invalid(format!(
                "config.{field}.{key} must be exactly {{secret_ref}}"
            )));
        }
        let reference = entry_object["secret_ref"]
            .as_str()
            .ok_or_else(|| invalid(format!("config.{field}.{key}.secret_ref must be a string")))?;
        validate_secret_ref(reference)?;
        out.push((key.clone(), reference.to_owned()));
    }
    Ok(out)
}

/// Cheap synchronous URL shape check (scheme/credentials/host);
/// the full SSRF resolution check is [`validate_http_url`].
fn validate_url_shape(raw: &str) -> Result<(), GateError> {
    if raw.chars().count() > 2048 || raw.chars().any(|c| c.is_control()) {
        return Err(invalid("url is invalid"));
    }
    match url::Url::parse(raw.trim()) {
        Ok(url) => {
            if url.scheme() != "http" && url.scheme() != "https" {
                return Err(invalid("url must use http or https"));
            }
            if !url.username().is_empty() || url.password().is_some() {
                return Err(invalid("url must not contain embedded credentials"));
            }
            if url.host_str().filter(|h| !h.is_empty()).is_none() {
                return Err(invalid("url must include a host"));
            }
            Ok(())
        }
        Err(_) => Err(invalid("url is not a valid URL")),
    }
}

/// Full SSRF validation (shared with `web.fetch`): scheme,
/// credentials, and every resolved address must be public. DNS
/// failure fails closed. Runs at add/update and on every connect.
async fn validate_http_url(raw: &str) -> Result<(), GateError> {
    ishtar_tools::validate_public_url(raw)
        .await
        .map(|_| ())
        .map_err(|error| match error.code() {
            "invalid_args" => invalid("url is invalid"),
            other => GateError::new(other, bound_text(&error.to_string(), MAX_LAST_ERROR_CHARS)),
        })
}

/// Lexically absolutize + normalize a user working_dir (rejecting
/// relative paths and any `..` segment outright).
fn lexical_absolute(raw: &str) -> Result<PathBuf, GateError> {
    let path = Path::new(raw.trim());
    if !path.is_absolute() {
        return Err(invalid("working_dir must be an absolute path"));
    }
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(Path::new("/")),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                return Err(invalid("working_dir must not contain '..'"));
            }
            Component::Normal(part) => out.push(part),
        }
    }
    Ok(out)
}

fn is_within(path: &Path, root: &Path) -> bool {
    let mut path_components = path.components();
    root.components()
        .all(|expected| path_components.next() == Some(expected))
}

/// Client-visible view of a stored config: every `secret_ref` is
/// replaced by `has_secret_ref: true` (the reference *name* is not
/// serialized either). Stored configs are canonicalized by
/// validation (secret values can never be present), so no further
/// key scrubbing is applied — a blanket secret-key scrub would
/// wrongly drop legitimate env/header *names* such as `MY_SECRET`.
pub fn public_config(config: &Value) -> Value {
    fn transform(value: &Value) -> Value {
        match value {
            Value::Object(map) => {
                let mut out = Map::new();
                for (key, entry) in map {
                    if key == "secret_ref" {
                        out.insert("has_secret_ref".to_owned(), json!(true));
                    } else {
                        out.insert(key.clone(), transform(entry));
                    }
                }
                Value::Object(out)
            }
            Value::Array(items) => Value::Array(items.iter().map(transform).collect()),
            other => other.clone(),
        }
    }
    transform(config)
}
