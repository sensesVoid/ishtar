//! Project entity: the workspace boundary that owns sessions and artifacts.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

/// Lifecycle status of a project.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    Active,
    Archived,
}

impl ProjectStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            ProjectStatus::Active => "active",
            ProjectStatus::Archived => "archived",
        }
    }

    /// Parse the stored `TEXT` value. Unknown values fall back to `Active` so a
    /// future status never breaks reads; writes are constrained by the DB check.
    pub fn from_db(value: &str) -> Self {
        match value {
            "archived" => ProjectStatus::Archived,
            _ => ProjectStatus::Active,
        }
    }
}

/// A persisted project.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Project {
    pub id: Uuid,
    pub name: String,
    pub description: Option<String>,
    pub instructions: String,
    pub status: ProjectStatus,
    /// Free-form project metadata (COR-05); defaults to `{}`.
    #[serde(default)]
    pub metadata: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub archived_at: Option<DateTime<Utc>>,
    /// Optimistic-concurrency token (EXT-02): bumped by every
    /// configuration write, which also appends a `config_versions`
    /// snapshot. Defaults to 1 when deserializing older payloads.
    #[serde(default = "default_version")]
    pub version: i32,
}

fn default_version() -> i32 {
    1
}

/// Input to create a project. The id and timestamps are assigned by the store.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NewProject {
    pub name: String,
    pub description: Option<String>,
    pub instructions: String,
}

/// PATCH input for a project: `None` leaves a field unchanged, while
/// `Some(None)` for `description` clears it. `expected_version`, when
/// present, guards the write (EXT-02): a mismatch is a version
/// conflict and nothing is written.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ProjectPatch {
    pub name: Option<String>,
    pub description: Option<Option<String>>,
    pub instructions: Option<String>,
    pub expected_version: Option<i32>,
}
