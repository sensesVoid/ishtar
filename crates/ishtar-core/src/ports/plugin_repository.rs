//! Plugin persistence port (EXT-04): the `plugins` table plus the
//! generated-tool cleanup and plugin `tool_calls` recording the
//! plugin manager needs.
//!
//! `manifest` is validated by the manager before it reaches this
//! port and contains no secret values. `config` is likewise
//! scrubbed and schema-validated. `checksum` is the SHA-256 hex
//! digest of the installed `plugin.wasm`; `bundle_path` stays
//! server-side (never serialized by the API). `row_version` is the
//! optimistic-concurrency token bumped by config writes only;
//! lifecycle transitions are guarded single `UPDATE`s on the
//! current status so concurrent writers cannot interleave halfway.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;

/// Lifecycle status of one plugin (`discovered -> installed ->
/// configured -> enabled -> disabled -> uninstalled`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginStatus {
    Discovered,
    Installed,
    Configured,
    Enabled,
    Disabled,
    Uninstalled,
}

impl PluginStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Discovered => "discovered",
            Self::Installed => "installed",
            Self::Configured => "configured",
            Self::Enabled => "enabled",
            Self::Disabled => "disabled",
            Self::Uninstalled => "uninstalled",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "discovered" => Some(Self::Discovered),
            "installed" => Some(Self::Installed),
            "configured" => Some(Self::Configured),
            "enabled" => Some(Self::Enabled),
            "disabled" => Some(Self::Disabled),
            "uninstalled" => Some(Self::Uninstalled),
            _ => None,
        }
    }

    /// Every status (for unconditional-transition guards).
    pub fn all() -> [Self; 6] {
        [
            Self::Discovered,
            Self::Installed,
            Self::Configured,
            Self::Enabled,
            Self::Disabled,
            Self::Uninstalled,
        ]
    }
}

/// One `plugins` row.
#[derive(Clone, Debug, PartialEq)]
pub struct Plugin {
    pub id: Uuid,
    /// Stable plugin key (`manifest.id`), e.g. `com.example.csv-tools`.
    pub key: String,
    /// Plugin semver (`manifest.version`).
    pub version: String,
    pub name: String,
    /// Validated, secret-free manifest.
    pub manifest: Value,
    pub status: PluginStatus,
    /// SHA-256 hex digest of the installed `plugin.wasm` (`''` until
    /// installed).
    pub checksum: String,
    pub checksum_algorithm: String,
    /// Server-side bundle directory (never serialized by the API).
    pub bundle_path: Option<String>,
    /// Scrubbed, schema-validated operator configuration.
    pub config: Value,
    /// Bounded, scrubbed last failure (never raw output/secrets).
    pub last_error: Option<String>,
    /// Optimistic-concurrency token, bumped by config writes only.
    pub row_version: i32,
    pub installed_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input to create/upsert one `plugins` row (already validated).
/// Created rows start `discovered` with empty config.
#[derive(Clone, Debug, PartialEq)]
pub struct NewPlugin {
    pub key: String,
    pub version: String,
    pub name: String,
    pub manifest: Value,
    pub checksum: String,
    pub bundle_path: Option<String>,
}

/// One plugin `tool_calls` recording. `args`/`result`/`error`
/// arrive scrubbed (execution tokens and secret keys removed);
/// `risk` is always `medium` and `server_name` is the plugin owner
/// (`plugin:<key>`).
#[derive(Clone, Debug, PartialEq)]
pub struct NewPluginToolCall {
    pub execution_id: Uuid,
    pub tool_key: String,
    pub server_name: String,
    pub args: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
}

/// Persistence port for plugins.
#[async_trait]
pub trait PluginRepository: Send + Sync {
    /// Insert one row (status `discovered`). Duplicate
    /// `(key, version)` is [`RepoError::Conflict`].
    async fn create(&self, new: NewPlugin) -> Result<Plugin, RepoError>;

    /// Insert or refresh the `(key, version)` row from a discovery
    /// scan. Refresh updates name/manifest/checksum (and
    /// `bundle_path` when supplied) and resets an `uninstalled`
    /// row back to `discovered`; rows in any other status keep
    /// their status (a scan never disables a live plugin).
    async fn upsert_discovered(&self, new: NewPlugin) -> Result<Plugin, RepoError>;

    /// Fetch one row by id.
    async fn get(&self, id: Uuid) -> Result<Option<Plugin>, RepoError>;

    /// Fetch one row by `(key, version)`.
    async fn get_by_key_version(
        &self,
        key: &str,
        version: &str,
    ) -> Result<Option<Plugin>, RepoError>;

    /// Every row, key/version order.
    async fn list(&self) -> Result<Vec<Plugin>, RepoError>;

    /// Every row for one key (all versions), version order.
    async fn list_by_key(&self, key: &str) -> Result<Vec<Plugin>, RepoError>;

    /// Guarded status transition: applies only while the current
    /// status is in `from` (and, when `expected_version` is
    /// present, the stored `row_version` matches). Returns the
    /// updated row, or `None` when a guard did not match.
    /// `last_error` always replaces (pass `None` to clear).
    async fn transition(
        &self,
        id: Uuid,
        from: &[PluginStatus],
        to: PluginStatus,
        last_error: Option<&str>,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError>;

    /// Guarded install write: `discovered|uninstalled -> installed`,
    /// recording bundle path + checksum and stamping
    /// `installed_at`. Returns `None` when a guard did not match.
    async fn mark_installed(
        &self,
        id: Uuid,
        from: &[PluginStatus],
        bundle_path: &str,
        checksum: &str,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError>;

    /// Guarded config write: `installed|configured -> configured`,
    /// storing the (already scrubbed/validated) config and bumping
    /// `row_version` by one. A stale `expected_version` is
    /// [`RepoError::VersionConflict`]; a wrong status is `Ok(None)`.
    async fn configure(
        &self,
        id: Uuid,
        config: &Value,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError>;

    /// Record a bounded failure message without changing status
    /// (e.g. a compile failure at enable time).
    async fn record_error(&self, id: Uuid, last_error: &str) -> Result<Plugin, RepoError>;

    /// Delete generated `tools` projection rows by key. Their
    /// `agent_tools` assignments cascade away (schema FK).
    async fn delete_tools(&self, keys: &[String]) -> Result<(), RepoError>;

    /// Append one plugin `tool_calls` row (`server_name` set,
    /// `risk='medium'`, scrubbed args/result/error preserved).
    async fn record_tool_call(&self, call: NewPluginToolCall) -> Result<(), RepoError>;
}

/// Owner label recorded as `tool_calls.server_name` for plugin
/// calls (`plugin:<key>`).
pub fn plugin_owner(key: &str) -> String {
    format!("plugin:{key}")
}
