//! Model gateway port: the seam between ISHTAR and the pinned OpenCode server.
//!
//! `ishtar-models` implements this against OpenCode's HTTP API. The port is
//! free of any adapter types so the core crate never depends on reqwest; the
//! adapter maps transport and HTTP failures into [`GatewayError`].

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::metrics::RequestMetricsSnapshot;
use serde_json::{Value, json};
use tokio::sync::broadcast;
use uuid::Uuid;

/// Error returned by every gateway call. Callers never see raw reqwest or
/// hyper types; the adapter maps every failure into one of these variants.
#[derive(Clone, Debug, thiserror::Error)]
pub enum GatewayError {
    /// The server could not be reached or the connection failed.
    #[error("model gateway unavailable: {0}")]
    Unavailable(String),
    /// The gateway did not answer in time (transport timeout).
    #[error("model gateway timeout: {0}")]
    Timeout(String),
    /// The gateway rejected our credentials (HTTP 401/403).
    #[error("model gateway unauthorized")]
    Unauthorized,
    /// A requested model, provider, or session does not exist (HTTP 404).
    #[error("not found: {0}")]
    NotFound(String),
    /// The request conflicts with current server state (HTTP 409).
    #[error("conflict: {0}")]
    Conflict(String),
    /// The gateway asked us to slow down (HTTP 429). `retry_after` is the
    /// upstream `Retry-After` value verbatim (delay-seconds or HTTP-date)
    /// when the server supplied one.
    #[error("model gateway rate limited: {message}")]
    RateLimited {
        retry_after: Option<String>,
        message: String,
    },
    /// The server returned an unexpected status (typically 5xx). Carries the
    /// HTTP status and a short, redacted body snippet.
    #[error("model gateway upstream error {0}: {1}")]
    Upstream(u16, String),
}

impl GatewayError {
    /// The stable API code this error maps to (COR-07). The API layer uses
    /// the same mapping for its error envelope, so a code persisted on a
    /// failed message part matches the code the HTTP response carried.
    pub fn code(&self) -> &'static str {
        match self {
            GatewayError::Unavailable(_) => "provider_unavailable",
            GatewayError::Timeout(_) => "gateway_timeout",
            GatewayError::Unauthorized => "gateway_unauthorized",
            GatewayError::NotFound(_) => "model_not_found",
            GatewayError::Conflict(_) => "conflict",
            GatewayError::RateLimited { .. } => "rate_limited",
            GatewayError::Upstream(status, _) => match status {
                401 | 403 => "gateway_unauthorized",
                404 => "model_not_found",
                408 | 504 => "gateway_timeout",
                409 => "conflict",
                429 => "rate_limited",
                503 => "provider_unavailable",
                _ => "bad_gateway",
            },
        }
    }

    /// The upstream `Retry-After` value, when this is a rate-limit error and
    /// the server supplied one.
    pub fn retry_after(&self) -> Option<&str> {
        match self {
            GatewayError::RateLimited { retry_after, .. } => retry_after.as_deref(),
            _ => None,
        }
    }

    /// Structured, safe-to-persist details for a failed message's `error`
    /// part: the stable code, a display message, and `retry_after` when the
    /// gateway supplied one. Authorization failures never carry the upstream
    /// body, so a provider token echoed by an upstream error cannot leak
    /// into the stored part or the API response.
    pub fn stable_details(&self) -> Value {
        let mut object = serde_json::Map::new();
        object.insert("code".to_owned(), json!(self.code()));
        let message = match self {
            GatewayError::Unauthorized | GatewayError::Upstream(401 | 403, _) => {
                "model gateway unauthorized".to_owned()
            }
            GatewayError::Upstream(429, _) => "model gateway rate limited".to_owned(),
            other => other.to_string(),
        };
        object.insert("message".to_owned(), json!(message));
        if let Some(retry_after) = self.retry_after() {
            object.insert("retry_after".to_owned(), json!(retry_after));
        }
        Value::Object(object)
    }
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

/// One stateless text generation (EXT-01): a single prompt in, the
/// assistant text out. No session, no tools — the caller supplies the
/// full bounded prompt and receives only the generated text.
#[derive(Clone, Debug, PartialEq)]
pub struct GenerateTextRequest {
    pub prompt: String,
    pub model: Option<ModelRef>,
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
    /// AGT-05: reply to an OpenCode `permission.asked` request.
    /// `decision` is `once` | `always` | `reject`; AGT-05 uses only
    /// `once` (approve_once) and `reject`. `session_id` is the
    /// OpenCode session id; `request_id` the permission `requestID`
    /// (possibly nested in the original event's `payload`).
    /// Default: explicitly unavailable (no invented routes); the
    /// pinned OpenCode adapter implements the verified
    /// `POST /api/session/{id}/permission/{requestID}/reply` route.
    async fn reply_permission(
        &self,
        session_id: &str,
        request_id: &str,
        decision: &str,
    ) -> Result<(), GatewayError> {
        let _ = (session_id, request_id, decision);
        Err(GatewayError::Unavailable(
            "permission replies are not supported by this gateway".to_owned(),
        ))
    }
    /// Stateless one-shot generation (EXT-01). The pinned OpenCode
    /// adapter implements the verified
    /// `POST /api/experimental/generate/text` route
    /// (`{prompt, model?} → {data:{text}}`, Context7
    /// `/anomalyco/opencode` protocol `generate.text`). No tools are
    /// invoked and no `approve_once` approval is needed. Default:
    /// explicitly unavailable (no invented routes) so gateways/fakes
    /// without the verified route fail honestly as provider
    /// unavailable instead of half-working.
    async fn generate_text(&self, request: GenerateTextRequest) -> Result<String, GatewayError> {
        let _ = request;
        Err(GatewayError::Unavailable(
            "stateless text generation is not supported by this gateway".to_owned(),
        ))
    }
    async fn messages(&self, session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError>;
    async fn set_instructions(
        &self,
        session_id: &str,
        entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError>;
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent>;

    /// EXT-06: cumulative request counters for `GET /api/v1/metrics`,
    /// when the adapter records them (the pinned OpenCode adapter
    /// does). `None` for adapters/fakes that do not; the metrics
    /// endpoint then omits the OpenCode series instead of faking them.
    fn opencode_metrics(&self) -> Option<RequestMetricsSnapshot> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_stable_per_variant_and_upstream_status() {
        assert_eq!(
            GatewayError::Unavailable("down".to_owned()).code(),
            "provider_unavailable"
        );
        assert_eq!(
            GatewayError::Timeout("slow".to_owned()).code(),
            "gateway_timeout"
        );
        assert_eq!(GatewayError::Unauthorized.code(), "gateway_unauthorized");
        assert_eq!(
            GatewayError::NotFound("m".to_owned()).code(),
            "model_not_found"
        );
        assert_eq!(
            GatewayError::RateLimited {
                retry_after: Some("7".to_owned()),
                message: "slow down".to_owned(),
            }
            .code(),
            "rate_limited"
        );
        assert_eq!(
            GatewayError::Upstream(503, "x".to_owned()).code(),
            "provider_unavailable"
        );
        assert_eq!(
            GatewayError::Upstream(504, "x".to_owned()).code(),
            "gateway_timeout"
        );
        assert_eq!(
            GatewayError::Upstream(429, "x".to_owned()).code(),
            "rate_limited"
        );
        assert_eq!(
            GatewayError::Upstream(502, "x".to_owned()).code(),
            "bad_gateway"
        );
    }

    #[test]
    fn stable_details_carry_retry_after_and_never_leak_upstream_bodies_on_auth() {
        let rate_limited = GatewayError::RateLimited {
            retry_after: Some("7".to_owned()),
            message: "slow down".to_owned(),
        };
        let details = rate_limited.stable_details();
        assert_eq!(details["code"], "rate_limited");
        assert_eq!(details["retry_after"], "7");
        assert_eq!(rate_limited.retry_after(), Some("7"));

        let leaked = GatewayError::Upstream(401, "token=secret-pw".to_owned()).stable_details();
        assert_eq!(leaked["code"], "gateway_unauthorized");
        assert_eq!(leaked["message"], "model gateway unauthorized");
        assert!(!leaked.to_string().contains("secret-pw"));
    }
}
