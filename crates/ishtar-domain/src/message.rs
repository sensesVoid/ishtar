//! Message and message-part entities: the persisted projection of a chat
//! turn (COR-03). A user prompt becomes a `user` message; streamed text,
//! reasoning, and tool activity append `message_parts` to the matching
//! `assistant` message. OpenCode remains the authority for the inner loop
//! (ADR-002); these rows are ISHTAR's durable mirror of it.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Who produced a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageRole {
    User,
    Assistant,
    System,
    Tool,
}

impl MessageRole {
    pub fn as_str(self) -> &'static str {
        match self {
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::System => "system",
            MessageRole::Tool => "tool",
        }
    }

    /// Parse the stored `TEXT` value, defaulting unknown values to
    /// `Assistant` so a future role never breaks reads.
    pub fn from_db(value: &str) -> Self {
        match value {
            "user" => MessageRole::User,
            "system" => MessageRole::System,
            "tool" => MessageRole::Tool,
            _ => MessageRole::Assistant,
        }
    }

    /// Parse a user-supplied role strictly.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "user" => Some(MessageRole::User),
            "assistant" => Some(MessageRole::Assistant),
            "system" => Some(MessageRole::System),
            "tool" => Some(MessageRole::Tool),
            _ => None,
        }
    }
}

/// Lifecycle of one message. `Pending` is for rows created before the
/// gateway acknowledges a turn; `Streaming` is the in-flight state the
/// transcript renders with a caret.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MessageStatus {
    Pending,
    Streaming,
    #[default]
    Completed,
    Failed,
    Interrupted,
}

impl MessageStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            MessageStatus::Pending => "pending",
            MessageStatus::Streaming => "streaming",
            MessageStatus::Completed => "completed",
            MessageStatus::Failed => "failed",
            MessageStatus::Interrupted => "interrupted",
        }
    }

    /// Parse the stored `TEXT` value, defaulting unknown values to
    /// `Completed` (the column default) so reads never break.
    pub fn from_db(value: &str) -> Self {
        match value {
            "pending" => MessageStatus::Pending,
            "streaming" => MessageStatus::Streaming,
            "failed" => MessageStatus::Failed,
            "interrupted" => MessageStatus::Interrupted,
            _ => MessageStatus::Completed,
        }
    }

    /// Parse strictly; unknown values are rejected.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "pending" => Some(MessageStatus::Pending),
            "streaming" => Some(MessageStatus::Streaming),
            "completed" => Some(MessageStatus::Completed),
            "failed" => Some(MessageStatus::Failed),
            "interrupted" => Some(MessageStatus::Interrupted),
            _ => None,
        }
    }

    /// Whether the message will still change.
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            MessageStatus::Completed | MessageStatus::Failed | MessageStatus::Interrupted
        )
    }
}

/// The kind of one ordered slice of a message.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartType {
    #[default]
    Text,
    Reasoning,
    Tool,
    Openui,
    Error,
}

impl PartType {
    pub fn as_str(self) -> &'static str {
        match self {
            PartType::Text => "text",
            PartType::Reasoning => "reasoning",
            PartType::Tool => "tool",
            PartType::Openui => "openui",
            PartType::Error => "error",
        }
    }

    /// Parse the stored `TEXT` value, defaulting unknown values to `Text`.
    pub fn from_db(value: &str) -> Self {
        match value {
            "reasoning" => PartType::Reasoning,
            "tool" => PartType::Tool,
            "openui" => PartType::Openui,
            "error" => PartType::Error,
            _ => PartType::Text,
        }
    }

    /// Parse strictly; unknown values are rejected.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "text" => Some(PartType::Text),
            "reasoning" => Some(PartType::Reasoning),
            "tool" => Some(PartType::Tool),
            "openui" => Some(PartType::Openui),
            "error" => Some(PartType::Error),
            _ => None,
        }
    }
}

/// How an assistant turn's response was requested (GUI-06): plain text, or
/// OpenUI Lang rendered from the approved registry. Stored on both the
/// user turn and the assistant reply so replay and retry keep the mode.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutputMode {
    #[default]
    Text,
    Openui,
}

impl OutputMode {
    pub fn as_str(self) -> &'static str {
        match self {
            OutputMode::Text => "text",
            OutputMode::Openui => "openui",
        }
    }

    /// Parse the stored `TEXT` value, defaulting unknown values to `Text`
    /// so reads never break on a future mode.
    pub fn from_db(value: &str) -> Self {
        match value {
            "openui" => OutputMode::Openui,
            _ => OutputMode::Text,
        }
    }

    /// Parse a user-supplied output mode strictly.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "text" => Some(OutputMode::Text),
            "openui" => Some(OutputMode::Openui),
            _ => None,
        }
    }
}

/// A persisted message. `content` is the compact projection
/// (`{"text": …}` for user messages); the ordered [`MessagePart`] rows carry
/// the full streamed detail.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub id: Uuid,
    pub session_id: Uuid,
    pub opencode_message_id: Option<String>,
    pub role: MessageRole,
    pub status: MessageStatus,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    /// 1 for the first try at a turn; retry increments (COR-03).
    pub attempt: i32,
    /// Whether this turn was requested as text or generated UI (GUI-06).
    pub output_mode: OutputMode,
    pub content: Value,
    /// Free-form message metadata (MEM-03, migration 0007): for user turns
    /// the memory provenance (`memory_retrieval_id`, `memory_count`,
    /// `memory_tokens`, `memory_degraded`, or `memory: "unavailable"`).
    /// Defaults to `{}` for rows created before MEM-03.
    #[serde(default)]
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
}

/// One ordered part of a message. `content` shape by [`PartType`]:
/// text/reasoning `{"text": …, "status": "streaming"|"completed"}`,
/// tool `{"name": …, "input": …, "output": …, "status": …}`,
/// openui `{"text": <raw OpenUI Lang>, "status": …}` plus the
/// validation/render outcome mirrored into `content` and carried
/// canonically in `metadata` (GUI-06: `registry_hash`, `parse_status`
/// (`ok`/`error`), optional `error` and `rendered_summary`),
/// error `{"error": …, "reason": …}`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessagePart {
    pub id: Uuid,
    pub message_id: Uuid,
    pub ordinal: i32,
    pub part_type: PartType,
    pub content: Value,
    /// Free-form part metadata (GUI-06, migration 0005): for `openui`
    /// parts the registry hash the source was validated against, the
    /// parse status (`ok`/`error`) reported by server validation and/or
    /// the client renderer, and the validation/render error when any.
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
}

/// A message together with its parts, ordinal order.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MessageWithParts {
    pub message: Message,
    pub parts: Vec<MessagePart>,
}

/// Input to create a part alongside its message.
#[derive(Clone, Debug, PartialEq)]
pub struct NewMessagePart {
    pub ordinal: i32,
    pub part_type: PartType,
    pub content: Value,
    /// Part metadata (GUI-06); `{}` for ordinary text/tool/error parts.
    pub metadata: Value,
}

/// Input to create a message. The id and timestamps are assigned by the
/// store; `parts` are inserted in the same transaction.
#[derive(Clone, Debug, PartialEq)]
pub struct NewMessage {
    pub session_id: Uuid,
    pub opencode_message_id: Option<String>,
    pub role: MessageRole,
    pub status: MessageStatus,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub attempt: i32,
    pub output_mode: OutputMode,
    pub content: Value,
    pub parts: Vec<NewMessagePart>,
}
