//! Session entity: a chat or task session that maps 1:1 to an OpenCode session.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Lifecycle status of a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Active,
    Archived,
}

impl SessionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            SessionStatus::Active => "active",
            SessionStatus::Archived => "archived",
        }
    }

    /// Parse the stored `TEXT` value, defaulting unknown values to `Active`.
    pub fn from_db(value: &str) -> Self {
        match value {
            "archived" => SessionStatus::Archived,
            _ => SessionStatus::Active,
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
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
}

/// Input to create a session. The id and timestamps are assigned by the store.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewSession {
    pub project_id: Option<Uuid>,
    pub title: String,
    pub opencode_session_id: Option<String>,
    pub model_provider: Option<String>,
    pub model_id: Option<String>,
    pub metadata: Value,
}
