//! Plugin lifecycle manager (EXT-04): discover → install →
//! configure → enable → disable → uninstalled, plus sandboxed
//! tool dispatch.
//!
//! Policy invariants enforced here:
//!
//! - Bundles come only from operator-approved local roots
//!   (`ISHTAR_DATA_DIR` plus any `ISHTAR_PLUGIN_INSTALL_ROOTS`, see
//!   the composition root): the source directory is
//!   canonicalized and must sit inside a root; symlink escapes
//!   fail closed. No network install, no shell, no native code.
//! - A bundle is exactly `manifest.json` + `plugin.wasm` +
//!   `checksum.sha256` (a `README*` file is tolerated and
//!   ignored). The SHA-256 of `plugin.wasm` must match the
//!   checksum file (or the explicit install checksum) before
//!   anything is persisted or copied; the component must compile
//!   and instantiate against an empty linker (no imports).
//! - Install copies the bundle to
//!   `ISHTAR_DATA_DIR/plugins/<key>/<version>/` (via a temp dir +
//!   rename) and never overwrites a live key+version.
//! - Configure validates against the manifest `config_schema`,
//!   rejects secret-valued keys outright, and bumps the
//!   optimistic `row_version` (stale writers get
//!   `version_conflict`).
//! - Enable first proves generated-key ownership: a key already
//!   claimed by another live plugin (any status except
//!   `uninstalled`, including other versions and slug-colliding
//!   ids) or by a pre-existing non-WASM tool is an explicit
//!   `conflict` with no side effects — enabling never hijacks
//!   another plugin's tools. Same-row re-enable stays legal.
//! - Enable re-verifies the installed checksum, compiles the
//!   component, registers tools (`handler="wasm"`,
//!   `risk="medium"`, owner `plugin:<key>`) and forces them
//!   enabled — and assigns **nothing** to any agent. Disable
//!   stops new calls (projection disabled, runtime evicted;
//!   in-flight calls finish on their `Arc`). Uninstall removes
//!   tools + bundle but keeps the `plugins` row and every
//!   `tool_calls` audit row.
//! - Every dispatch re-verifies the bundle checksum; a mutated
//!   bundle disables the plugin and records the failure.
//! - Events/audit carry ids, keys, and outcomes only — never
//!   config, arguments, results, or secrets.

use std::collections::HashMap;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use ishtar_core::ports::{
    AuditRepository, EventStore, NewAuditRecord, NewPlugin, NewPluginToolCall, Plugin,
    PluginRepository, PluginStatus, ToolContext, ToolDescriptor, ToolOutput, ToolRepository,
    plugin_owner,
};
use ishtar_core::services::{is_secret_config_key, sanitize_config_value};
use ishtar_protocol::AggregateRef;
use ishtar_tools::{MAX_TOOL_OUTPUT_BYTES, cap_output};
use serde_json::{Value, json};
use sha2::Digest;
use tokio::sync::RwLock;
use uuid::Uuid;

use crate::manifest::{
    MAX_MANIFEST_BYTES, PluginManifest, PluginToolDecl, first_validation_problem,
    generated_tool_key, jsonschema_validator, parse_manifest,
};
use crate::wasm::{CompiledPlugin, WasmLimits, compile_plugin};
use crate::{PluginError, bound};

/// Maximum `plugin.wasm` size accepted from a bundle.
pub const MAX_WASM_BYTES: usize = 64 * 1024 * 1024;

const BUNDLE_FILES: [&str; 3] = ["manifest.json", "plugin.wasm", "checksum.sha256"];

struct PluginToolRuntime {
    plugin_id: Uuid,
    /// Plugin key (owner label `plugin:<key>` for `tool_calls`).
    owner_key: String,
    bundle_path: Option<PathBuf>,
    checksum: String,
    remote_key: String,
    descriptor: ToolDescriptor,
    input_validator: Arc<jsonschema::Validator>,
    output_validator: Arc<jsonschema::Validator>,
    compiled: Arc<CompiledPlugin>,
}

#[derive(Default)]
struct RuntimeState {
    by_plugin: HashMap<Uuid, Arc<CompiledPlugin>>,
    tools: HashMap<String, Arc<PluginToolRuntime>>,
}

/// Persistence-backed manager for the plugin lifecycle and
/// sandboxed tool dispatch. Cheap to clone shares.
#[derive(Clone)]
pub struct PluginManager {
    repo: Arc<dyn PluginRepository>,
    tools: Arc<dyn ToolRepository>,
    events: Option<Arc<dyn EventStore>>,
    audit: Option<Arc<dyn AuditRepository>>,
    data_dir: PathBuf,
    install_roots: Vec<PathBuf>,
    limits: WasmLimits,
    runtimes: Arc<RwLock<RuntimeState>>,
}

struct ScannedBundle {
    manifest: PluginManifest,
    wasm_bytes: Vec<u8>,
    checksum: String,
}

impl PluginManager {
    pub fn new(
        repo: Arc<dyn PluginRepository>,
        tools: Arc<dyn ToolRepository>,
        data_dir: PathBuf,
    ) -> Self {
        Self {
            repo,
            tools,
            events: None,
            audit: None,
            data_dir: data_dir.clone(),
            install_roots: vec![data_dir],
            limits: WasmLimits::default(),
            runtimes: Arc::new(RwLock::new(RuntimeState::default())),
        }
    }

    /// Wire durable events (used when no audit repository is wired).
    pub fn with_events(mut self, events: Arc<dyn EventStore>) -> Self {
        self.events = Some(events);
        self
    }

    /// Wire the audit repository: lifecycle/tool-call records
    /// write an `audit_logs` row plus the domain event in one
    /// transaction.
    pub fn with_audit(mut self, audit: Arc<dyn AuditRepository>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Additional operator-approved bundle source roots (besides
    /// `ISHTAR_DATA_DIR`).
    pub fn with_install_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.install_roots.extend(roots);
        self
    }

    /// Override the per-call wasm resource limits (tests use
    /// small fuel/timeout/memory budgets).
    pub fn with_limits(mut self, limits: WasmLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Load enabled plugins (restart path): verify + compile each
    /// installed bundle and rebuild the runtime catalog.
    /// Best-effort per plugin — a broken bundle is logged and
    /// skipped (its calls fail closed) rather than blocking
    /// startup; an operator re-enable repairs it.
    pub async fn init(&self) -> Result<(), PluginError> {
        let plugins = self.repo.list().await.map_err(PluginError::from)?;
        for plugin in &plugins {
            if plugin.status != PluginStatus::Enabled {
                continue;
            }
            match self.load_runtime(plugin).await {
                Ok(()) => {}
                Err(error) => {
                    tracing::warn!(
                        plugin_id = %plugin.id,
                        key = %plugin.key,
                        error = %error,
                        "enabled plugin did not load at startup; calls fail closed until re-enabled"
                    );
                }
            }
        }
        Ok(())
    }

    // ---------- queries ----------

    pub async fn get(&self, id: Uuid) -> Result<Plugin, PluginError> {
        self.repo
            .get(id)
            .await
            .map_err(PluginError::from)?
            .ok_or_else(|| PluginError::new("not_found", "plugin not found"))
    }

    pub async fn list(&self) -> Result<Vec<Plugin>, PluginError> {
        self.repo.list().await.map_err(PluginError::from)
    }

    pub async fn versions(&self, key: &str) -> Result<Vec<Plugin>, PluginError> {
        self.repo.list_by_key(key).await.map_err(PluginError::from)
    }

    /// Allowlisted capabilities view: manifest facts + generated
    /// tools + scrubbed config. Never the bundle path or secrets.
    pub async fn capabilities(&self, id: Uuid) -> Result<Value, PluginError> {
        let plugin = self.get(id).await?;
        let manifest = parse_manifest(&plugin.manifest)?;
        let tools: Vec<Value> = manifest
            .tools
            .iter()
            .map(|decl| {
                json!({
                    "key": generated_tool_key(&manifest.id, &decl.key),
                    "remote_key": decl.key,
                    "name": decl.name,
                    "description": decl.description,
                    "input_schema": decl.input_schema,
                    "output_schema": decl.output_schema,
                })
            })
            .collect();
        Ok(json!({
            "id": plugin.id,
            "key": plugin.key,
            "version": plugin.version,
            "name": plugin.name,
            "description": manifest.description,
            "runtime": "wasm",
            "entry": "plugin.wasm",
            "capabilities": ["tools"],
            "permissions": { "filesystem": "none", "network": "none" },
            "tools": tools,
            "config_schema": manifest.config_schema,
            "config": sanitize_config_value(&plugin.config),
            "checksum": plugin.checksum,
            "checksum_algorithm": plugin.checksum_algorithm,
            "status": plugin.status.as_str(),
            "row_version": plugin.row_version,
            "installed_at": plugin.installed_at.map(|t| t.to_rfc3339()),
            "last_error": plugin.last_error,
        }))
    }

    // ---------- discover / install ----------

    /// Scan one bundle source directory, validate manifest +
    /// checksum + component, and upsert the row as `discovered`.
    /// Copies nothing and registers no tools.
    pub async fn discover(&self, source_dir: &Path) -> Result<Plugin, PluginError> {
        let scanned = self.scan_bundle(source_dir, None).await?;
        let plugin = self
            .repo
            .upsert_discovered(NewPlugin {
                key: scanned.manifest.id.clone(),
                version: scanned.manifest.version.clone(),
                name: scanned.manifest.name.clone(),
                manifest: scanned.manifest.raw.clone(),
                checksum: scanned.checksum.clone(),
                bundle_path: None,
            })
            .await
            .map_err(PluginError::from)?;
        self.emit(
            plugin.id,
            "plugin.discovered",
            json!({
                "plugin_id": plugin.id,
                "key": plugin.key,
                "version": plugin.version,
                "name": plugin.name,
            }),
        )
        .await;
        Ok(plugin)
    }

    /// Scan + verify one bundle, copy it into
    /// `ISHTAR_DATA_DIR/plugins/<key>/<version>/`, and transition
    /// `discovered|uninstalled -> installed`. Refuses to
    /// overwrite a live (installed/configured/enabled/disabled)
    /// key+version.
    pub async fn install(
        &self,
        source_dir: &Path,
        checksum: Option<&str>,
    ) -> Result<Plugin, PluginError> {
        let scanned = self.scan_bundle(source_dir, checksum).await?;
        let (key, version) = (
            scanned.manifest.id.clone(),
            scanned.manifest.version.clone(),
        );
        let existing = self
            .repo
            .get_by_key_version(&key, &version)
            .await
            .map_err(PluginError::from)?;
        if let Some(current) = &existing
            && matches!(
                current.status,
                PluginStatus::Installed
                    | PluginStatus::Configured
                    | PluginStatus::Enabled
                    | PluginStatus::Disabled
            )
        {
            return Err(PluginError::new(
                "conflict",
                format!(
                    "plugin {key}@{version} is already installed (status {})",
                    current.status.as_str()
                ),
            ));
        }

        let dest = self.data_dir.join("plugins").join(&key).join(&version);
        self.copy_bundle(&dest, &scanned)?;

        let plugin_id = match &existing {
            Some(current) => current.id,
            None => {
                let created = self
                    .repo
                    .upsert_discovered(NewPlugin {
                        key: key.clone(),
                        version: version.clone(),
                        name: scanned.manifest.name.clone(),
                        manifest: scanned.manifest.raw.clone(),
                        checksum: scanned.checksum.clone(),
                        bundle_path: Some(dest.to_string_lossy().into_owned()),
                    })
                    .await
                    .map_err(PluginError::from)?;
                created.id
            }
        };
        let installed = self
            .repo
            .mark_installed(
                plugin_id,
                &[PluginStatus::Discovered, PluginStatus::Uninstalled],
                &dest.to_string_lossy(),
                &scanned.checksum,
                None,
            )
            .await
            .map_err(PluginError::from)?;
        let plugin = match installed {
            Some(plugin) => plugin,
            None => {
                let current = self.get(plugin_id).await?;
                return Err(
                    if matches!(
                        current.status,
                        PluginStatus::Installed
                            | PluginStatus::Configured
                            | PluginStatus::Enabled
                            | PluginStatus::Disabled
                    ) {
                        PluginError::new("conflict", "plugin was installed concurrently")
                    } else {
                        PluginError::new(
                            "invalid_transition",
                            format!(
                                "cannot install while plugin status is {}",
                                current.status.as_str()
                            ),
                        )
                    },
                );
            }
        };
        self.emit(
            plugin.id,
            "plugin.installed",
            json!({
                "plugin_id": plugin.id,
                "key": plugin.key,
                "version": plugin.version,
                "name": plugin.name,
            }),
        )
        .await;
        Ok(plugin)
    }

    // ---------- configure ----------

    /// Validate operator config against the manifest
    /// `config_schema` (secret-valued keys rejected outright),
    /// store it scrubbed, and bump `row_version`.
    /// `installed|configured -> configured`.
    pub async fn configure(
        &self,
        id: Uuid,
        config: &Value,
        expected_version: Option<i32>,
    ) -> Result<Plugin, PluginError> {
        let plugin = self.get(id).await?;
        if !matches!(
            plugin.status,
            PluginStatus::Installed | PluginStatus::Configured
        ) {
            return Err(invalid_transition(
                "configure",
                plugin.status,
                "installed or configured",
            ));
        }
        let object = config
            .as_object()
            .ok_or_else(|| PluginError::validation("config must be a JSON object"))?;
        let _ = object;
        scan_config_secrets(config)?;
        let scrubbed = sanitize_config_value(config);
        let manifest = parse_manifest(&plugin.manifest)?;
        let validator = jsonschema_validator(&manifest.config_schema)?;
        if let Some(problem) = first_validation_problem(&validator, &scrubbed) {
            return Err(PluginError::validation(format!(
                "config does not match config_schema: {problem}"
            )));
        }
        let updated = self
            .repo
            .configure(id, &scrubbed, expected_version)
            .await
            .map_err(PluginError::from)?;
        let plugin = updated.ok_or_else(|| {
            invalid_transition("configure", plugin.status, "installed or configured")
        })?;
        self.emit(
            plugin.id,
            "plugin.configured",
            json!({
                "plugin_id": plugin.id,
                "key": plugin.key,
                "version": plugin.version,
                "row_version": plugin.row_version,
            }),
        )
        .await;
        Ok(plugin)
    }

    // ---------- enable / disable / uninstall ----------

    /// Verify the installed bundle, compile the component,
    /// transition to `enabled`, register tools (forced enabled;
    /// assigned to nobody), and cache the runtime.
    /// `installed|configured|disabled|enabled -> enabled`
    /// (enabled re-verifies as well).
    pub async fn enable(
        &self,
        id: Uuid,
        expected_version: Option<i32>,
    ) -> Result<Plugin, PluginError> {
        let plugin = self.get(id).await?;
        let from = [
            PluginStatus::Installed,
            PluginStatus::Configured,
            PluginStatus::Disabled,
            PluginStatus::Enabled,
        ];
        if !from.contains(&plugin.status) {
            return Err(invalid_transition(
                "enable",
                plugin.status,
                "installed, configured, disabled, or enabled",
            ));
        }
        // Generated-key ownership first: a colliding key is an
        // explicit conflict with zero side effects — enabling must
        // never hijack another plugin version's tools (I-1).
        let manifest = parse_manifest(&plugin.manifest)?;
        self.check_generated_key_collisions(&plugin, &manifest)
            .await?;
        // Checksum + compile next: failures change nothing
        // (except a checksum mismatch, which disables fail-closed).
        let wasm = self.read_installed_wasm(&plugin).await?;
        self.verify_checksum(&plugin, &wasm).await?;
        compile_plugin(&wasm, self.limits)?;

        let updated = self
            .repo
            .transition(id, &from, PluginStatus::Enabled, None, expected_version)
            .await
            .map_err(PluginError::from)?;
        let plugin = match updated {
            Some(plugin) => plugin,
            None => return Err(self.transition_failure(id, expected_version).await),
        };

        // Register + force-enable the tool projection, then cache
        // the runtime. Registration grants nothing by itself.
        // (`manifest` was parsed + collision-checked above.)
        for decl in &manifest.tools {
            let key = generated_tool_key(&manifest.id, &decl.key);
            let descriptor = descriptor_for(&manifest, decl, self.limits.timeout);
            self.tools
                .upsert(ishtar_core::ports::NewToolRecord {
                    handler: "wasm".to_owned(),
                    enabled: true,
                    descriptor,
                })
                .await
                .map_err(PluginError::from)?;
            self.tools
                .set_enabled(&key, true)
                .await
                .map_err(PluginError::from)?;
        }
        match self.load_runtime(&plugin).await {
            Ok(()) => {}
            Err(error) => {
                let _ = self.repo.record_error(id, &bound(&error.message)).await;
                return Err(error);
            }
        }
        self.emit(
            plugin.id,
            "plugin.enabled",
            json!({
                "plugin_id": plugin.id,
                "key": plugin.key,
                "version": plugin.version,
                "tool_count": manifest.tools.len(),
            }),
        )
        .await;
        Ok(plugin)
    }

    /// `enabled -> disabled`: evict the runtime (in-flight calls
    /// finish on their `Arc`), disable the tool projection, stop
    /// new calls. Assignments are preserved for re-enable.
    pub async fn disable(&self, id: Uuid) -> Result<Plugin, PluginError> {
        let plugin = self.get(id).await?;
        if plugin.status != PluginStatus::Enabled {
            return Err(invalid_transition("disable", plugin.status, "enabled"));
        }
        self.evict_runtime(id).await;
        for key in generated_keys_for(&plugin) {
            // Missing rows (registered before a crash) are fine —
            // the runtime eviction above already blocks calls.
            let _ = self.tools.set_enabled(&key, false).await;
        }
        let updated = self
            .repo
            .transition(
                id,
                &[PluginStatus::Enabled],
                PluginStatus::Disabled,
                None,
                None,
            )
            .await
            .map_err(PluginError::from)?;
        let plugin = match updated {
            Some(plugin) => plugin,
            None => return Err(self.transition_failure(id, None).await),
        };
        self.emit(
            plugin.id,
            "plugin.disabled",
            json!({
                "plugin_id": plugin.id,
                "key": plugin.key,
                "version": plugin.version,
            }),
        )
        .await;
        Ok(plugin)
    }

    /// Any status except `uninstalled` -> `uninstalled`: evict the
    /// runtime, delete generated tools (assignments cascade),
    /// remove the bundle — but keep the `plugins` row and all
    /// `tool_calls` audit rows.
    ///
    /// Tool deletion is ownership-filtered per key (I-1R): a key
    /// is deleted only when this plugin is its actual owner
    /// (currently `enabled`/`disabled`, i.e. it registered the
    /// row), no other actually-enabled plugin owns it, and the
    /// existing row is plugin-generated WASM. A never-enabled
    /// colliding plugin, a non-WASM row, or an orphan row is
    /// never deleted here — uninstalling a collider cannot
    /// remove the current owner's tool or assignments.
    pub async fn uninstall(&self, id: Uuid) -> Result<Plugin, PluginError> {
        let plugin = self.get(id).await?;
        if plugin.status == PluginStatus::Uninstalled {
            return Err(invalid_transition(
                "uninstall",
                plugin.status,
                "any status except uninstalled",
            ));
        }
        // Compute the deletable set fully before any mutation, so
        // a lookup failure aborts with no partial deletion.
        let deletable = self.deletable_tool_keys_for_uninstall(&plugin).await?;
        self.evict_runtime(id).await;
        if !deletable.is_empty() {
            self.repo
                .delete_tools(&deletable)
                .await
                .map_err(PluginError::from)?;
        }
        if let Some(bundle_path) = &plugin.bundle_path {
            self.remove_bundle_dir(Path::new(bundle_path));
        }
        let updated = self
            .repo
            .transition(
                id,
                &[
                    PluginStatus::Discovered,
                    PluginStatus::Installed,
                    PluginStatus::Configured,
                    PluginStatus::Enabled,
                    PluginStatus::Disabled,
                ],
                PluginStatus::Uninstalled,
                None,
                None,
            )
            .await
            .map_err(PluginError::from)?;
        let plugin = match updated {
            Some(plugin) => plugin,
            None => return Err(self.transition_failure(id, None).await),
        };
        self.emit(
            plugin.id,
            "plugin.uninstalled",
            json!({
                "plugin_id": plugin.id,
                "key": plugin.key,
                "version": plugin.version,
            }),
        )
        .await;
        Ok(plugin)
    }

    // ---------- catalog + dispatch (gateway path) ----------

    /// Sync descriptor lookup for the gateway catalog merge.
    pub fn descriptor(&self, tool_key: &str) -> Option<ToolDescriptor> {
        self.runtimes
            .try_read()
            .ok()
            .and_then(|state| state.tools.get(tool_key).map(|t| t.descriptor.clone()))
    }

    /// Every enabled plugin tool descriptor, key order.
    pub fn catalog(&self) -> Vec<ToolDescriptor> {
        let Ok(state) = self.runtimes.try_read() else {
            return Vec::new();
        };
        let mut out: Vec<ToolDescriptor> =
            state.tools.values().map(|t| t.descriptor.clone()).collect();
        out.sort_by(|a, b| a.key.cmp(&b.key));
        out.dedup_by(|a, b| a.key == b.key);
        out
    }

    /// Dispatch one plugin call. The gateway calls this only
    /// after assignment + permission (+ approval/budget)
    /// evaluation; this method re-verifies the bundle checksum,
    /// validates input, runs the component under its limits,
    /// scrubs/caps/validates output, and records the call.
    pub async fn call(
        &self,
        tool_key: &str,
        args: Value,
        ctx: &ToolContext,
    ) -> Result<ToolOutput, PluginError> {
        let runtime = {
            let state = self.runtimes.read().await;
            state.tools.get(tool_key).cloned()
        };
        let Some(runtime) = runtime else {
            return Err(if tool_key.starts_with("plugin.") {
                PluginError::new("tool_disabled", "plugin tool is not enabled")
            } else {
                PluginError::new("tool_not_found", "plugin tool not found")
            });
        };

        // Checksum re-verification before every execution: a
        // mutated bundle fails closed (disable + no execution).
        match &runtime.bundle_path {
            Some(bundle) => {
                let wasm_path = bundle.join("plugin.wasm");
                match std::fs::read(&wasm_path) {
                    Ok(bytes) if sha256_hex(&bytes) == runtime.checksum => {}
                    Ok(_) => {
                        let error = self
                            .handle_checksum_mismatch(runtime.plugin_id, &runtime.owner_key.clone())
                            .await;
                        self.record_call(
                            ctx,
                            tool_key,
                            &plugin_owner_for(&runtime),
                            scrub_tokens(&args),
                            None,
                            Some(error.message.clone()),
                        )
                        .await;
                        return Err(error);
                    }
                    Err(io) => {
                        let error = PluginError::new(
                            "checksum_mismatch",
                            bound(&format!("installed plugin.wasm is unreadable: {io}")),
                        );
                        let _ = self
                            .repo
                            .record_error(runtime.plugin_id, &bound(&error.message))
                            .await;
                        self.record_call(
                            ctx,
                            tool_key,
                            &plugin_owner_for(&runtime),
                            scrub_tokens(&args),
                            None,
                            Some(error.message.clone()),
                        )
                        .await;
                        return Err(error);
                    }
                }
            }
            None => {
                return Err(PluginError::new(
                    "tool_unavailable",
                    "plugin bundle path is not recorded",
                ));
            }
        }

        let send_args = scrub_tokens(&args);
        if let Some(problem) = first_validation_problem(&runtime.input_validator, &send_args) {
            return Err(PluginError::new("invalid_args", problem));
        }
        let args_json = serde_json::to_string(&send_args)
            .map_err(|_| PluginError::new("invalid_args", "arguments are not serializable"))?;
        let compiled = runtime.compiled.clone();
        let remote_key = runtime.remote_key.clone();
        let limits = self.limits;
        let invoke_timeout = limits.timeout + Duration::from_secs(2);
        let joined = tokio::time::timeout(
            invoke_timeout,
            tokio::task::spawn_blocking(move || compiled.invoke(&remote_key, &args_json)),
        )
        .await;
        let outcome = match joined {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                let error = PluginError::new("plugin_error", "plugin invocation panicked");
                self.fail_call(ctx, tool_key, &runtime, send_args, error)
                    .await;
                return Err(PluginError::new(
                    "plugin_error",
                    "plugin invocation panicked",
                ));
            }
            Err(_) => {
                let error = PluginError::new("plugin_timeout", "plugin exceeded its time budget");
                return Err(self
                    .fail_call(ctx, tool_key, &runtime, send_args, error)
                    .await);
            }
        };

        let owner = plugin_owner_for(&runtime);
        match outcome {
            Err(trap) => Err(self
                .fail_call(ctx, tool_key, &runtime, send_args, trap)
                .await),
            Ok(Err(guest_message)) => {
                let error = PluginError::new("plugin_error", bound(&guest_message));
                Err(self
                    .fail_call(ctx, tool_key, &runtime, send_args, error)
                    .await)
            }
            Ok(Ok(json_text)) => {
                let parsed: Value = match serde_json::from_str(&json_text) {
                    Ok(value) => value,
                    Err(_) => {
                        let error = PluginError::new(
                            "plugin_output_invalid",
                            "plugin returned non-JSON output",
                        );
                        return Err(self
                            .fail_call(ctx, tool_key, &runtime, send_args, error)
                            .await);
                    }
                };
                let scrubbed = sanitize_config_value(&parsed);
                let (value, capped) = match cap_output(scrubbed, MAX_TOOL_OUTPUT_BYTES) {
                    Some(pair) => pair,
                    None => {
                        let error = PluginError::new(
                            "plugin_output_invalid",
                            "plugin output exceeds the size cap and cannot be truncated safely",
                        );
                        return Err(self
                            .fail_call(ctx, tool_key, &runtime, send_args, error)
                            .await);
                    }
                };
                if let Some(problem) = first_validation_problem(&runtime.output_validator, &value) {
                    let error = PluginError::new(
                        "plugin_output_invalid",
                        format!("plugin output failed schema validation: {problem}"),
                    );
                    return Err(self
                        .fail_call(ctx, tool_key, &runtime, send_args, error)
                        .await);
                }
                let truncated = capped;
                self.record_call(ctx, tool_key, &owner, send_args, Some(value.clone()), None)
                    .await;
                self.emit_tool_call(&runtime, tool_key, true, truncated, None)
                    .await;
                Ok(ToolOutput { value, truncated })
            }
        }
    }

    // ---------- internal helpers ----------

    /// Reject enabling when any generated tool key of this plugin
    /// is already owned elsewhere (EXT-04 I-1):
    ///
    /// - another plugin row — different key, different version of
    ///   the same key, or a slug-colliding id (`a.b` vs `a-b`) —
    ///   in any live status (`discovered` through `disabled`;
    ///   `uninstalled` rows released their keys) declares the same
    ///   generated key; or
    /// - a `tools` projection row with the key exists and is not
    ///   this plugin's own row from an earlier enable (covers
    ///   pre-existing non-WASM tools and orphan WASM rows).
    ///
    /// Same-row re-enable / already-enabled recheck stays legal:
    /// the row's own earlier WASM projection is allowed once no
    /// other live plugin claims the key.
    async fn check_generated_key_collisions(
        &self,
        plugin: &Plugin,
        manifest: &PluginManifest,
    ) -> Result<(), PluginError> {
        let my_keys: Vec<String> = manifest
            .tools
            .iter()
            .map(|decl| generated_tool_key(&manifest.id, &decl.key))
            .collect();

        for other in self.repo.list().await.map_err(PluginError::from)? {
            if other.id == plugin.id || other.status == PluginStatus::Uninstalled {
                continue;
            }
            for key in generated_keys_for(&other) {
                if my_keys.contains(&key) {
                    return Err(PluginError::new(
                        "conflict",
                        format!(
                            "generated tool key {key:?} collides with plugin {}@{} (status {})",
                            other.key,
                            other.version,
                            other.status.as_str()
                        ),
                    ));
                }
            }
        }

        let own_existing = matches!(
            plugin.status,
            PluginStatus::Enabled | PluginStatus::Disabled
        );
        for key in &my_keys {
            if let Some(record) = self
                .tools
                .find_by_key(key)
                .await
                .map_err(PluginError::from)?
            {
                if record.handler != "wasm" {
                    return Err(PluginError::new(
                        "conflict",
                        format!(
                            "generated tool key {key:?} collides with existing non-plugin tool"
                        ),
                    ));
                }
                if !own_existing {
                    return Err(PluginError::new(
                        "conflict",
                        format!("generated tool key {key:?} collides with an existing plugin tool"),
                    ));
                }
                // Own WASM row from this plugin's earlier enable;
                // other-plugin ownership was excluded above.
            }
        }
        Ok(())
    }

    /// Generated keys of `plugin` that its uninstall may delete
    /// (I-1R): only keys this plugin actually owns — it is
    /// `enabled`/`disabled` (so it registered the row), no other
    /// plugin that actually enabled (hence registered a row)
    /// claims the key, and the existing row is plugin-generated
    /// WASM. Missing rows are a no-op; foreign (non-WASM),
    /// orphan, and other-owned rows are skipped. Never-enabled
    /// colliders (`discovered`/`installed`/`configured`) claim
    /// nothing here: they registered no row, so they neither
    /// delete on their own uninstall nor block the actual
    /// owner's release.
    async fn deletable_tool_keys_for_uninstall(
        &self,
        plugin: &Plugin,
    ) -> Result<Vec<String>, PluginError> {
        let keys = generated_keys_for(plugin);
        if keys.is_empty()
            || !matches!(
                plugin.status,
                PluginStatus::Enabled | PluginStatus::Disabled
            )
        {
            // Never-enabled plugins registered no tools; there is
            // nothing of theirs to delete (and nothing of anyone
            // else's may be touched).
            return Ok(Vec::new());
        }
        let others: Vec<Plugin> = self
            .repo
            .list()
            .await
            .map_err(PluginError::from)?
            .into_iter()
            .filter(|p| {
                p.id != plugin.id
                    && matches!(p.status, PluginStatus::Enabled | PluginStatus::Disabled)
            })
            .collect();
        let other_claims: Vec<Vec<String>> = others.iter().map(generated_keys_for).collect();

        let mut deletable = Vec::new();
        for key in &keys {
            let Some(record) = self
                .tools
                .find_by_key(key)
                .await
                .map_err(PluginError::from)?
            else {
                continue; // no tools row: no-op
            };
            if record.handler != "wasm" {
                continue; // never delete a non-plugin tool
            }
            if other_claims.iter().any(|claimed| claimed.contains(key)) {
                continue; // another enabled plugin owns this key
            }
            deletable.push(key.clone());
        }
        Ok(deletable)
    }

    async fn load_runtime(&self, plugin: &Plugin) -> Result<(), PluginError> {
        let wasm = self.read_installed_wasm(plugin).await?;
        self.verify_checksum(plugin, &wasm).await?;
        let compiled = compile_plugin(&wasm, self.limits)?;
        let manifest = parse_manifest(&plugin.manifest)?;
        let mut entries: Vec<(String, Arc<PluginToolRuntime>)> =
            Vec::with_capacity(manifest.tools.len());
        for decl in &manifest.tools {
            let key = generated_tool_key(&manifest.id, &decl.key);
            entries.push((
                key.clone(),
                Arc::new(PluginToolRuntime {
                    plugin_id: plugin.id,
                    owner_key: plugin.key.clone(),
                    bundle_path: plugin.bundle_path.as_deref().map(PathBuf::from),
                    checksum: plugin.checksum.clone(),
                    remote_key: decl.key.clone(),
                    descriptor: descriptor_for(&manifest, decl, self.limits.timeout),
                    input_validator: Arc::new(jsonschema_validator(&decl.input_schema)?),
                    output_validator: Arc::new(jsonschema_validator(&decl.output_schema)?),
                    compiled: compiled.clone(),
                }),
            ));
        }
        let mut state = self.runtimes.write().await;
        // Runtime-insert guard (defense in depth behind the
        // enable-time ownership check): never overwrite another
        // plugin's live runtime entry. Validated for all entries
        // before any insertion so a conflict leaves no partial
        // runtime behind.
        for (key, _) in &entries {
            if let Some(existing) = state.tools.get(key)
                && existing.plugin_id != plugin.id
            {
                return Err(PluginError::new(
                    "conflict",
                    format!("generated tool key {key:?} is owned by another plugin"),
                ));
            }
        }
        state.by_plugin.insert(plugin.id, compiled);
        for (key, entry) in entries {
            state.tools.insert(key, entry);
        }
        Ok(())
    }

    async fn evict_runtime(&self, plugin_id: Uuid) {
        let mut state = self.runtimes.write().await;
        state.by_plugin.remove(&plugin_id);
        state.tools.retain(|_, t| t.plugin_id != plugin_id);
    }

    async fn read_installed_wasm(&self, plugin: &Plugin) -> Result<Vec<u8>, PluginError> {
        let bundle = plugin.bundle_path.as_deref().ok_or_else(|| {
            PluginError::validation("plugin has no installed bundle (install it first)")
        })?;
        let path = Path::new(bundle).join("plugin.wasm");
        std::fs::read(&path).map_err(|io| {
            PluginError::new(
                "internal",
                bound(&format!("installed plugin.wasm is unreadable: {io}")),
            )
        })
    }

    async fn verify_checksum(&self, plugin: &Plugin, wasm: &[u8]) -> Result<(), PluginError> {
        if sha256_hex(wasm) == plugin.checksum {
            return Ok(());
        }
        Err(self.handle_checksum_mismatch(plugin.id, &plugin.key).await)
    }

    /// Fail-closed checksum handling: disable the plugin, evict
    /// the runtime, record the bounded error, emit events.
    /// Callers that have a live call context record the failed
    /// `tool_calls` row themselves (with the real arguments).
    async fn handle_checksum_mismatch(&self, plugin_id: Uuid, key_hint: &str) -> PluginError {
        let message = "installed plugin.wasm checksum mismatch; plugin disabled";
        self.evict_runtime(plugin_id).await;
        let _ = self
            .repo
            .transition(
                plugin_id,
                &[
                    PluginStatus::Installed,
                    PluginStatus::Configured,
                    PluginStatus::Enabled,
                    PluginStatus::Disabled,
                ],
                PluginStatus::Disabled,
                Some(message),
                None,
            )
            .await;
        let key = self
            .repo
            .get(plugin_id)
            .await
            .ok()
            .flatten()
            .map(|p| p.key)
            .unwrap_or_else(|| key_hint.to_owned());
        self.emit(
            plugin_id,
            "plugin.checksum_mismatch",
            json!({
                "plugin_id": plugin_id,
                "key": key,
            }),
        )
        .await;
        self.emit(
            plugin_id,
            "plugin.error",
            json!({
                "plugin_id": plugin_id,
                "key": key,
                "error_code": "checksum_mismatch",
            }),
        )
        .await;
        PluginError::new("checksum_mismatch", message)
    }

    async fn fail_call(
        &self,
        ctx: &ToolContext,
        tool_key: &str,
        runtime: &PluginToolRuntime,
        args: Value,
        error: PluginError,
    ) -> PluginError {
        self.record_call(
            ctx,
            tool_key,
            &plugin_owner_for(runtime),
            args,
            None,
            Some(bound(&error.message)),
        )
        .await;
        self.emit_tool_call(runtime, tool_key, false, false, Some(error.code.clone()))
            .await;
        error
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
            .record_tool_call(NewPluginToolCall {
                execution_id,
                tool_key: tool_key.to_owned(),
                server_name: server_name.to_owned(),
                args,
                result: result.map(|v| sanitize_config_value(&v)),
                error: error.map(|e| bound(&e)),
            })
            .await;
    }

    async fn emit_tool_call(
        &self,
        runtime: &PluginToolRuntime,
        tool_key: &str,
        success: bool,
        truncated: bool,
        error_code: Option<String>,
    ) {
        let mut data = json!({
            "plugin_id": runtime.plugin_id,
            "tool_key": tool_key,
            "remote_tool": runtime.remote_key,
            "risk": "medium",
            "truncated": truncated,
            "success": success,
        });
        if let Some(code) = error_code {
            data["error_code"] = json!(code);
        }
        self.emit(runtime.plugin_id, "plugin.tool_call", data).await;
    }

    async fn scan_bundle(
        &self,
        source_dir: &Path,
        explicit_checksum: Option<&str>,
    ) -> Result<ScannedBundle, PluginError> {
        let canonical_source = self.resolve_source_dir(source_dir)?;
        // Entry whitelist + symlink-escape check.
        let mut present: Vec<String> = Vec::new();
        let entries = std::fs::read_dir(&canonical_source)
            .map_err(|_| PluginError::new("invalid_bundle", "bundle source is not readable"))?;
        for entry in entries {
            let entry = entry
                .map_err(|_| PluginError::new("invalid_bundle", "bundle source is not readable"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let allowed = BUNDLE_FILES.contains(&name.as_str())
                || name.to_ascii_lowercase().starts_with("readme");
            if !allowed {
                return Err(PluginError::new(
                    "invalid_bundle",
                    bound(&format!("bundle contains unexpected entry {name:?}")),
                ));
            }
            let path = entry.path();
            let metadata = std::fs::metadata(&path).map_err(|_| {
                PluginError::new("invalid_bundle", "bundle entry is not accessible")
            })?;
            if metadata.is_dir() {
                return Err(PluginError::new(
                    "invalid_bundle",
                    bound(&format!("bundle entry {name:?} is a directory")),
                ));
            }
            // Symlink escapes: the canonical target must stay
            // inside the bundle directory.
            let canonical_entry = path.canonicalize().map_err(|_| {
                PluginError::new("invalid_bundle", "bundle entry is not accessible")
            })?;
            if !is_within(&canonical_entry, &canonical_source) {
                return Err(PluginError::new(
                    "invalid_bundle",
                    bound(&format!(
                        "bundle entry {name:?} escapes the bundle directory"
                    )),
                ));
            }
            present.push(name);
        }
        for required in ["manifest.json", "plugin.wasm"] {
            if !present.iter().any(|n| n == required) {
                return Err(PluginError::new(
                    "invalid_bundle",
                    format!("bundle is missing {required}"),
                ));
            }
        }

        let manifest_path = canonical_source.join("manifest.json");
        let manifest_len = std::fs::metadata(&manifest_path)
            .map_err(|_| PluginError::new("invalid_bundle", "manifest.json is not accessible"))?
            .len();
        if manifest_len > MAX_MANIFEST_BYTES as u64 {
            return Err(PluginError::validation(format!(
                "manifest.json exceeds the {MAX_MANIFEST_BYTES}-byte limit"
            )));
        }
        let manifest_text = std::fs::read_to_string(&manifest_path)
            .map_err(|_| PluginError::new("invalid_bundle", "manifest.json is not readable"))?;
        let manifest_value: Value = serde_json::from_str(&manifest_text).map_err(|error| {
            PluginError::validation(bound(&format!("manifest.json is not valid JSON: {error}")))
        })?;
        let manifest = parse_manifest(&manifest_value)?;

        let wasm_path = canonical_source.join("plugin.wasm");
        let wasm_len = std::fs::metadata(&wasm_path)
            .map_err(|_| PluginError::new("invalid_bundle", "plugin.wasm is not accessible"))?
            .len();
        if wasm_len > MAX_WASM_BYTES as u64 {
            return Err(PluginError::validation(format!(
                "plugin.wasm exceeds the {MAX_WASM_BYTES}-byte limit"
            )));
        }
        if wasm_len == 0 {
            return Err(PluginError::new("invalid_bundle", "plugin.wasm is empty"));
        }
        let wasm_bytes = std::fs::read(&wasm_path)
            .map_err(|_| PluginError::new("invalid_bundle", "plugin.wasm is not readable"))?;

        let expected = match explicit_checksum {
            Some(raw) => normalize_checksum(raw)?,
            None => {
                if !present.iter().any(|n| n == "checksum.sha256") {
                    return Err(PluginError::new(
                        "invalid_bundle",
                        "bundle is missing checksum.sha256 (or pass an explicit checksum)",
                    ));
                }
                let text = std::fs::read_to_string(canonical_source.join("checksum.sha256"))
                    .map_err(|_| {
                        PluginError::new("invalid_bundle", "checksum.sha256 is not readable")
                    })?;
                let first = text.split_whitespace().next().ok_or_else(|| {
                    PluginError::new("invalid_bundle", "checksum.sha256 is empty")
                })?;
                normalize_checksum(first)?
            }
        };
        let actual = sha256_hex(&wasm_bytes);
        if actual != expected {
            return Err(PluginError::new(
                "checksum_mismatch",
                "plugin.wasm checksum does not match the expected SHA-256",
            ));
        }

        // Component must compile and instantiate with an empty
        // linker (no filesystem/network/host imports).
        compile_plugin(&wasm_bytes, self.limits)?;

        Ok(ScannedBundle {
            manifest,
            wasm_bytes,
            checksum: actual,
        })
    }

    fn resolve_source_dir(&self, source_dir: &Path) -> Result<PathBuf, PluginError> {
        let canonical = source_dir.canonicalize().map_err(|_| {
            PluginError::validation("source_dir does not exist or is not accessible")
        })?;
        if !canonical.is_dir() {
            return Err(PluginError::validation("source_dir is not a directory"));
        }
        let mut roots: Vec<PathBuf> = Vec::new();
        for root in &self.install_roots {
            match root.canonicalize() {
                Ok(canon) => roots.push(canon),
                Err(_) => roots.push(root.clone()),
            }
        }
        if !roots.iter().any(|root| is_within(&canonical, root)) {
            return Err(PluginError::validation(
                "source_dir is outside the approved plugin install roots",
            ));
        }
        Ok(canonical)
    }

    fn copy_bundle(&self, dest: &Path, scanned: &ScannedBundle) -> Result<(), PluginError> {
        if dest.exists() {
            let existing = std::fs::read(dest.join("plugin.wasm")).unwrap_or_default();
            if sha256_hex(&existing) == scanned.checksum && !existing.is_empty() {
                return Ok(());
            }
            return Err(PluginError::new(
                "conflict",
                "destination bundle already exists with different contents",
            ));
        }
        let parent = dest
            .parent()
            .ok_or_else(|| PluginError::new("internal", "invalid plugin bundle destination"))?;
        std::fs::create_dir_all(parent).map_err(|_| {
            PluginError::new("internal", "could not create the plugin bundle directory")
        })?;
        let tmp = parent.join(format!(".tmp-{}", Uuid::now_v7()));
        let write_all = |dir: &Path| -> std::io::Result<()> {
            std::fs::create_dir_all(dir)?;
            std::fs::write(dir.join("plugin.wasm"), &scanned.wasm_bytes)?;
            std::fs::write(
                dir.join("manifest.json"),
                serde_json::to_string(&scanned.manifest.raw).map_err(std::io::Error::other)?,
            )?;
            std::fs::write(
                dir.join("checksum.sha256"),
                format!("{}\n", scanned.checksum),
            )?;
            Ok(())
        };
        write_all(&tmp)
            .map_err(|_| PluginError::new("internal", "could not copy the plugin bundle"))?;
        std::fs::rename(&tmp, dest).map_err(|_| {
            let _ = std::fs::remove_dir_all(&tmp);
            PluginError::new("internal", "could not install the plugin bundle")
        })?;
        Ok(())
    }

    fn remove_bundle_dir(&self, bundle_path: &Path) {
        // Only ever remove inside ISHTAR_DATA_DIR/plugins.
        let root = self.data_dir.join("plugins");
        let normalized = normalize_lexical(bundle_path);
        let root_normalized = normalize_lexical(&root);
        if !is_within(&normalized, &root_normalized) {
            tracing::warn!("refusing to remove plugin bundle outside the data dir");
            return;
        }
        if normalized.exists() {
            let _ = std::fs::remove_dir_all(&normalized);
        }
    }

    async fn transition_failure(&self, id: Uuid, expected_version: Option<i32>) -> PluginError {
        match self.repo.get(id).await {
            Ok(Some(current)) => {
                if let Some(expected) = expected_version
                    && expected != current.row_version
                {
                    PluginError::new(
                        "version_conflict",
                        format!(
                            "version conflict: expected {expected}, current version is {}",
                            current.row_version
                        ),
                    )
                } else {
                    PluginError::new(
                        "invalid_transition",
                        format!(
                            "plugin status {} does not allow this transition",
                            current.status.as_str()
                        ),
                    )
                }
            }
            Ok(None) => PluginError::new("not_found", "plugin not found"),
            Err(error) => PluginError::from(error),
        }
    }

    /// Emit one scrubbed domain event (audit row + event when an
    /// audit repository is wired, otherwise the bare event).
    async fn emit(&self, plugin_id: Uuid, r#type: &str, data: Value) {
        let data = sanitize_config_value(&data);
        let event = ishtar_core::ports::NewEvent::new(
            r#type.to_owned(),
            AggregateRef {
                r#type: "plugin".to_owned(),
                id: plugin_id,
            },
            data.clone(),
        );
        if let Some(audit) = &self.audit {
            let key = data["key"].as_str().unwrap_or_default().to_owned();
            let _ = audit
                .record(
                    NewAuditRecord {
                        actor_type: "system".to_owned(),
                        actor_id: None,
                        action: r#type.to_owned(),
                        target_type: "plugin".to_owned(),
                        target_id: Some(plugin_id.to_string()),
                        payload: json!({
                            "key": key,
                            "event": r#type,
                            "plugin_id": plugin_id,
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

fn invalid_transition(action: &str, status: PluginStatus, expected: &str) -> PluginError {
    PluginError::new(
        "invalid_transition",
        format!(
            "cannot {action} while plugin status is {} (requires {expected})",
            status.as_str()
        ),
    )
}

fn descriptor_for(
    manifest: &PluginManifest,
    decl: &PluginToolDecl,
    timeout: Duration,
) -> ToolDescriptor {
    ToolDescriptor {
        key: generated_tool_key(&manifest.id, &decl.key),
        name: decl.name.clone(),
        description: if decl.description.is_empty() {
            manifest.description.clone()
        } else {
            decl.description.clone()
        },
        input_schema: decl.input_schema.clone(),
        output_schema: decl.output_schema.clone(),
        risk: ishtar_core::ports::Risk::Medium,
        timeout,
    }
}

fn generated_keys_for(plugin: &Plugin) -> Vec<String> {
    match parse_manifest(&plugin.manifest) {
        Ok(manifest) => manifest
            .tools
            .iter()
            .map(|decl| generated_tool_key(&manifest.id, &decl.key))
            .collect(),
        Err(_) => plugin
            .manifest
            .get("tools")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(|item| item.get("key").and_then(Value::as_str))
                    .map(|key| generated_tool_key(&plugin.key, key))
                    .collect()
            })
            .unwrap_or_default(),
    }
}

fn plugin_owner_for(runtime: &PluginToolRuntime) -> String {
    plugin_owner(&runtime.owner_key)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = sha2::Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn normalize_checksum(raw: &str) -> Result<String, PluginError> {
    let lower = raw.trim().to_ascii_lowercase();
    if lower.len() == 64 && lower.bytes().all(|b| b.is_ascii_hexdigit()) {
        Ok(lower)
    } else {
        Err(PluginError::new(
            "invalid_bundle",
            "checksum must be a 64-character SHA-256 hex digest",
        ))
    }
}

fn is_within(path: &Path, root: &Path) -> bool {
    let mut path_components = path.components();
    root.components()
        .all(|expected| path_components.next() == Some(expected))
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::RootDir => out.push(Path::new("/")),
            Component::Prefix(prefix) => out.push(prefix.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(part) => out.push(part),
        }
    }
    out
}

/// Recursively strip per-execution token keys (both spellings,
/// case-insensitive) before anything downstream sees args.
fn scrub_tokens(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| {
                    !key.eq_ignore_ascii_case("_execution_token")
                        && !key.eq_ignore_ascii_case("execution_token")
                })
                .map(|(key, entry)| (key.clone(), scrub_tokens(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub_tokens).collect()),
        other => other.clone(),
    }
}

/// Reject secret-valued / approval-control keys in operator
/// config before schema validation (fail closed, never silently
/// store a scrubbed lie).
fn scan_config_secrets(value: &Value) -> Result<(), PluginError> {
    match value {
        Value::Object(map) => {
            for (key, entry) in map {
                let lower = key.trim().to_ascii_lowercase();
                if is_secret_config_key(key)
                    || lower == "approve_always"
                    || lower == "approve_once"
                    || lower == "permissions"
                    || lower == "permission"
                {
                    return Err(PluginError::validation(format!(
                        "config contains forbidden key {key:?}; secret values are never stored"
                    )));
                }
                scan_config_secrets(entry)?;
            }
            Ok(())
        }
        Value::Array(items) => {
            for item in items {
                scan_config_secrets(item)?;
            }
            Ok(())
        }
        _ => Ok(()),
    }
}
