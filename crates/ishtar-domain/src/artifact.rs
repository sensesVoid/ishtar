//! Artifact entities (COR-06): files saved to a project (or unfiled), with
//! immutable versions whose bytes live in the filesystem blob store.
//!
//! AUT-04 adds: `description`, `tags`, full-text search via `search_vector`,
//! soft-delete via `deleted_at`, and provenance via `artifact_links`.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// A persisted artifact. `size`/`sha256`/`mime` describe the current version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Artifact {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub kind: String,
    pub mime: String,
    pub size: i64,
    pub sha256: String,
    pub current_version: i32,
    pub description: Option<String>,
    pub tags: Vec<String>,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    pub deleted_at: Option<DateTime<Utc>>,
}

/// One immutable version of an artifact; its bytes are addressed by
/// `storage_path` inside the data directory.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactVersion {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub version: i32,
    pub sha256: String,
    pub storage_path: String,
    pub size: i64,
    pub created_by: String,
    pub created_at: DateTime<Utc>,
}

/// Input to create an artifact together with its first version. Ids are
/// assigned by the caller (the service needs the artifact id to generate the
/// blob's storage path before the transaction runs).
#[derive(Clone, Debug, PartialEq)]
pub struct NewArtifact {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub kind: String,
    pub mime: String,
    pub size: i64,
    pub sha256: String,
    pub description: Option<String>,
    pub tags: Vec<String>,
}

/// Input to insert one version row.
#[derive(Clone, Debug, PartialEq)]
pub struct NewArtifactVersion {
    pub id: Uuid,
    pub artifact_id: Uuid,
    pub version: i32,
    pub sha256: String,
    pub storage_path: String,
    pub size: i64,
}

/// Provenance link between an artifact and a task/execution/message,
/// enriched with the linked task's agent and the execution's run facts
/// so the UI can render "agent X, run N" without extra round-trips.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ArtifactLink {
    pub artifact_id: Uuid,
    pub task_id: Option<Uuid>,
    pub execution_id: Option<Uuid>,
    pub message_id: Option<Uuid>,
    pub role: String,
    pub created_at: DateTime<Utc>,
    #[serde(default)]
    pub agent_id: Option<Uuid>,
    #[serde(default)]
    pub agent_name: Option<String>,
    #[serde(default)]
    pub task_status: Option<String>,
    #[serde(default)]
    pub execution_attempt: Option<i32>,
    #[serde(default)]
    pub execution_status: Option<String>,
}

/// One artifact removed by a retention purge, with the blob paths whose
/// files the caller must delete after the rows are gone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PurgedArtifact {
    pub artifact_id: Uuid,
    pub storage_paths: Vec<String>,
}
