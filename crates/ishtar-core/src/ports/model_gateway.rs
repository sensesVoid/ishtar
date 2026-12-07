//! Model gateway port: the seam between ISHTAR and the pinned OpenCode server.
//!
//! `ishtar-models` implements this against OpenCode's HTTP API. The port is
//! free of any adapter types so the core crate never depends on reqwest; the
//! adapter maps transport and HTTP failures into [`GatewayError`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;
use uuid::Uuid;

/// Error returned by every gateway call. Callers never see raw reqwest or
/// hyper types; the adapter maps every failure into one of these variants.
#[derive(Debug, thiserror::Error)]
pub enum GatewayError {
    /// The server could not be reached, timed out, or the connection failed.
    #[error("model gateway unavailable: {0}")]
    Unavailable(String),
    /// The gateway rejected our credentials (HTTP 401/403).
    #[error("model gateway unauthorized")]
    Unauthorized,
    /// A requested model, provider, or session does not exist (HTTP 404).
    #[error("not found: {0}")]
    NotFound(String),
    /// The request conflicts with current server state (HTTP 409).
    #[error("conflict: {0}")]
    Conflict(String),
    /// The server returned an unexpected status (typically 5xx). Carries the
    /// HTTP status and a short, redacted body snippet.
    #[error("model gateway upstream error {0}: {1}")]
    Upstream(u16, String),
}

/// Health of the OpenCode server, from `GET /api/info`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayHealth {
    pub version: String,
    pub urls: Vec<String>,
}

/// A provider as exposed by `GET /api/provider`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderSummary {
    pub id: String,
    pub name: String,
    /// `enabled` | `auto` | `disabled`.
    pub activation: String,
    pub model_count: usize,
}

/// A model as exposed by `GET /api/model`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelSummary {
    pub provider_id: String,
    pub model_id: String,
    pub name: String,
    pub tools: bool,
    pub context_limit: Option<u64>,
    pub output_limit: Option<u64>,
    pub enabled: bool,
}

/// A model reference: provider + model id, optionally a variant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRef {
    pub provider_id: String,
    pub model_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<String>,
}

/// Request to create an OpenCode session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CreateGatewaySession {
    pub title: Option<String>,
    pub model: Option<ModelRef>,
    pub agent: Option<String>,
    pub metadata: Value,
}

/// A created OpenCode session.
#[derive(Clone, Debug, PartialEq)]
pub struct GatewaySession {
    pub id: String,
    pub title: Option<String>,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    /// The raw OpenCode `Session.Info` object.
    pub raw: Value,
}

/// A skill reference. Unused until Phase 4; carried so the port is stable.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewaySkillRef {
    pub id: String,
}

/// A file attachment for a prompt.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayFileRef {
    pub uri: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// A prompt to send to a session.
#[derive(Clone, Debug, PartialEq)]
pub struct GatewayPrompt {
    pub text: String,
    pub model: Option<ModelRef>,
    pub agent: Option<String>,
    /// Unused until Phase 4.
    pub skills: Vec<GatewaySkillRef>,
    pub files: Vec<GatewayFileRef>,
    /// Client-generated key; OpenCode dedupes prompts by this id.
    pub idempotency_key: Uuid,
}

/// Receipt returned after a prompt is accepted.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptReceipt {
    /// The OpenCode user message id (the prompt `id`).
    pub message_id: String,
    pub session_id: String,
    /// The raw OpenCode `Session.Inbox.User` object.
    pub raw: Value,
}

/// One instruction entry set on a session (project context, Phase 1 COR-05).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstructionEntry {
    pub key: String,
    pub value: String,
}

/// A projected message returned by `GET /api/session/{id}/message`.
#[derive(Clone, Debug, PartialEq)]
pub struct GatewayMessage {
    pub id: String,
    pub role: String,
    /// The raw OpenCode message object.
    pub raw: Value,
}

/// Normalized event kinds. Unknown OpenCode event types map to [`Unknown`].
///
/// [`Unknown`]: GatewayEventKind::Unknown
#[derive(Clone, Debug, PartialEq)]
pub enum GatewayEventKind {
    SessionCreated,
    ExecutionStarted,
    TextStarted,
    TextDelta,
    TextEnded,
    ReasoningStarted,
    ReasoningDelta,
    ReasoningEnded,
    ToolInputStarted,
    ToolCalled,
    ToolSucceeded,
    ToolFailed,
    PermissionAsked,
    PermissionReplied,
    ExecutionSucceeded,
    ExecutionFailed,
    ExecutionInterrupted,
    UsageRecorded,
    Unknown(String),
}

/// A normalized gateway event. `payload` is the raw OpenCode `data` object;
/// clients never see raw OpenCode payloads because the API re-wraps them.
#[derive(Clone, Debug, PartialEq)]
pub struct GatewayEvent {
    pub event_id: Option<String>,
    pub session_id: Option<String>,
    pub kind: GatewayEventKind,
    pub payload: Value,
}

/// The model gateway port. ISHTAR talks to OpenCode only through this trait.
#[async_trait]
pub trait ModelGateway: Send + Sync {
    async fn health(&self) -> Result<GatewayHealth, GatewayError>;
    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError>;
    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError>;
    async fn create_session(
        &self,
        request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError>;
    /// Archive the OpenCode session (best-effort from callers: ISHTAR's local
    /// archive is authoritative, so failures here are logged, not fatal).
    async fn archive_session(&self, session_id: &str) -> Result<(), GatewayError>;
    async fn prompt(
        &self,
        session_id: &str,
        request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError>;
    async fn interrupt(&self, session_id: &str) -> Result<(), GatewayError>;
    async fn messages(&self, session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError>;
    async fn set_instructions(
        &self,
        session_id: &str,
        entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError>;
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent>;
}
