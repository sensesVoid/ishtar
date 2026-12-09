//! External MCP server persistence port (EXT-03): the `mcp_servers`
//! table plus the generated-tool cleanup and external `tool_calls`
//! recording the MCP manager needs.
//!
//! `config` is validated by the manager before it reaches this port
//! and contains secret *references* (`secret_ref` names) only — never
//! secret values. `version` is the optimistic-concurrency token for
//! operator config updates; status/capability transitions never bump
//! it. Status transitions are single guarded `UPDATE`s so concurrent
//! connect/health writers cannot interleave halfway.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;

/// Transport of one external MCP server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpTransport {
    Stdio,
    Http,
}

impl McpTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdio => "stdio",
            Self::Http => "http",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "stdio" => Some(Self::Stdio),
            "http" => Some(Self::Http),
            _ => None,
        }
    }
}

/// Lifecycle status of one external MCP server.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpServerStatus {
    Disabled,
    Connecting,
    Connected,
    Failed,
    NeedsAuth,
}

impl McpServerStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Failed => "failed",
            Self::NeedsAuth => "needs_auth",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "disabled" => Some(Self::Disabled),
            "connecting" => Some(Self::Connecting),
            "connected" => Some(Self::Connected),
            "failed" => Some(Self::Failed),
            "needs_auth" => Some(Self::NeedsAuth),
            _ => None,
        }
    }

    /// Every status (for unconditional-transition guards).
    pub fn all() -> [Self; 5] {
        [
            Self::Disabled,
            Self::Connecting,
            Self::Connected,
            Self::Failed,
            Self::NeedsAuth,
        ]
    }
}

/// One `mcp_servers` row.
#[derive(Clone, Debug, PartialEq)]
pub struct McpServer {
    pub id: Uuid,
    pub name: String,
    pub transport: McpTransport,
    /// Validated canonical config; secret references only.
    pub config: Value,
    pub status: McpServerStatus,
    /// Last scrubbed discovery snapshot (`{}` until first discovery).
    pub capabilities: Value,
    /// Bounded, scrubbed last failure (never raw output/secrets).
    pub last_error: Option<String>,
    /// Optimistic-concurrency token, bumped by config updates only.
    pub version: i32,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input to create one `mcp_servers` row (already validated).
#[derive(Clone, Debug, PartialEq)]
pub struct NewMcpServer {
    pub name: String,
    pub transport: McpTransport,
    pub config: Value,
}

/// One external MCP `tool_calls` recording. `args`/`result`/`error`
/// arrive scrubbed (execution tokens and secret keys removed);
/// `risk` is always `medium` for external calls.
#[derive(Clone, Debug, PartialEq)]
pub struct NewMcpToolCall {
    pub execution_id: Uuid,
    pub tool_key: String,
    pub server_name: String,
    pub args: Value,
    pub result: Option<Value>,
    pub error: Option<String>,
}

/// Persistence port for external MCP servers.
#[async_trait]
pub trait McpServerRepository: Send + Sync {
    /// Insert one row (status `disabled`). Duplicate names are
    /// [`RepoError::Conflict`].
    async fn create(&self, new: NewMcpServer) -> Result<McpServer, RepoError>;

    /// Fetch one row by id.
    async fn get(&self, id: Uuid) -> Result<Option<McpServer>, RepoError>;

    /// Fetch one row by (unique) name.
    async fn get_by_name(&self, name: &str) -> Result<Option<McpServer>, RepoError>;

    /// Every row, name order.
    async fn list(&self) -> Result<Vec<McpServer>, RepoError>;

    /// Replace name/transport/config and bump `version` atomically.
    /// When `expected_version` is present and stale this is
    /// [`RepoError::VersionConflict`] and nothing changes. A colliding
    /// rename is [`RepoError::Conflict`].
    async fn update(
        &self,
        id: Uuid,
        name: &str,
        transport: McpTransport,
        config: &Value,
        expected_version: Option<i32>,
    ) -> Result<McpServer, RepoError>;

    /// Guarded status transition: applies only while the current
    /// status is in `from`. Returns the updated row, or `None` when
    /// the guard did not match (row present but in another status).
    /// `capabilities: Some(..)` replaces the stored snapshot;
    /// `last_error` always replaces (pass `None` to clear on success).
    async fn transition(
        &self,
        id: Uuid,
        from: &[McpServerStatus],
        to: McpServerStatus,
        last_error: Option<&str>,
        capabilities: Option<&Value>,
    ) -> Result<Option<McpServer>, RepoError>;

    /// Unconditional status write (single atomic UPDATE).
    async fn update_status(
        &self,
        id: Uuid,
        to: McpServerStatus,
        last_error: Option<&str>,
        capabilities: Option<&Value>,
    ) -> Result<McpServer, RepoError>;

    /// Delete one row (generated tools are removed separately by the
    /// manager before this call). Returns whether a row was removed.
    async fn delete(&self, id: Uuid) -> Result<bool, RepoError>;

    /// Delete generated `tools` projection rows by key. Their
    /// `agent_tools` assignments cascade away (schema FK).
    async fn delete_tools(&self, keys: &[String]) -> Result<(), RepoError>;

    /// Append one external `tool_calls` row (`server_name` set,
    /// `risk='medium'`, scrubbed args/result/error preserved).
    async fn record_tool_call(&self, call: NewMcpToolCall) -> Result<(), RepoError>;
}
