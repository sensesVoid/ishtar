//! Artifact entities (COR-06): files saved to a project (or unfiled), with
//! immutable versions whose bytes live in the filesystem blob store.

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
