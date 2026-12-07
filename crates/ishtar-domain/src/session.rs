//! Session entity: a chat or task session that maps 1:1 to an OpenCode session.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Lifecycle status of a session.
///
/// `Provisioning` is the local row written before the OpenCode session
/// exists; `Failed` records a provisioning attempt the gateway rejected
/// (see `last_error`). Only `Active` sessions have an
/// [`opencode_session_id`](Session::opencode_session_id) usable for prompts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Provisioning,
    #[default]
    Active,
    Archived,
    Failed,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Provisioning => "provisioning",
            SessionStatus::Active => "active",
            SessionStatus::Archived => "archived",
            SessionStatus::Failed => "failed",
        }
    }

    /// Parse the stored `TEXT` value, defaulting unknown values to `Active`.
    pub fn from_db(value: &str) -> Self {
        Self::parse(value).unwrap_or(SessionStatus::Active)
    }

    /// Parse a user-supplied status value strictly; unknown values are
    /// rejected rather than silently coerced.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "provisioning" => Some(SessionStatus::Provisioning),
            "active" => Some(SessionStatus::Active),
            "archived" => Some(SessionStatus::Archived),
            "failed" => Some(SessionStatus::Failed),
            _ => None,
        }
    }
}

/// A persisted session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Session {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub title: String,
    pub opencode_session_id: Option<String>,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub status: SessionStatus,
    pub metadata: Value,
    /// Why provisioning last failed (gateway error text), if it did.
    pub last_error: Option<String>,
    /// When the most recent message was appended (COR-03), if any.
    pub last_message_at: Option<DateTime<Utc>>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
}

/// Input to create a session. The id and timestamps are assigned by the store.
///
/// `status` lets the lifecycle service insert the `provisioning` row before
/// calling the gateway; the repository and direct callers may also insert a
/// fully mapped `active` row.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewSession {
    pub project_id: Option<Uuid>,
    pub title: String,
    pub opencode_session_id: Option<String>,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub status: SessionStatus,
    pub metadata: Value,
}
