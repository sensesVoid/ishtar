//! PostgreSQL-backed artifact repository (COR-06).
//!
//! `create` and `add_version` write the artifact rows and their domain event
//! (`artifact.created` / `artifact.versioned`) in one transaction, then
//! publish the committed envelope on the [`EventBus`] so live SSE
//! subscribers see it without waiting for a replay — the same pattern the
//! project repository follows.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{ArtifactRepository, RepoError};
use ishtar_domain::artifact::{Artifact, ArtifactVersion, NewArtifact, NewArtifactVersion};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

const SELECT_COLUMNS: &str = "id, project_id, name, kind, mime, size, sha256, \
     current_version, created_by, created_at, updated_at, deleted_at";

/// SQLx row shape for `artifacts`.
#[derive(sqlx::FromRow)]
struct ArtifactRow {
    id: Uuid,
    project_id: Option<Uuid>,
    name: String,
    kind: String,
    mime: String,
    size: i64,
    sha256: String,
    current_version: i32,
    created_by: String,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
    deleted_at: Option<DateTime<Utc>>,
}

impl ArtifactRow {
    fn into_domain(self) -> Artifact {
        Artifact {
            id: self.id,
            project_id: self.project_id,
            name: self.name,
            kind: self.kind,
            mime: self.mime,
            size: self.size,
            sha256: self.sha256,
            current_version: self.current_version,
            created_by: self.created_by,
            created_at: self.created_at,
            updated_at: self.updated_at,
            deleted_at: self.deleted_at,
        }
    }
}

const VERSION_COLUMNS: &str = "id, artifact_id, version, sha256, storage_path, size, \
     created_by, created_at";

#[derive(sqlx::FromRow)]
struct ArtifactVersionRow {
    id: Uuid,
    artifact_id: Uuid,
    version: i32,
    sha256: String,
    storage_path: String,
    size: i64,
    created_by: String,
    created_at: DateTime<Utc>,
}

impl ArtifactVersionRow {
    fn into_domain(self) -> ArtifactVersion {
        ArtifactVersion {
            id: self.id,
            artifact_id: self.artifact_id,
            version: self.version,
            sha256: self.sha256,
            storage_path: self.storage_path,
            size: self.size,
            created_by: self.created_by,
            created_at: self.created_at,
        }
    }
}

/// Artifact repository backed by a Postgres connection pool.
pub struct PgArtifactRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgArtifactRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    fn publish(&self, event: NewEventRow, appended: AppendedEvent) {
        // Persist before broadcast: only called after the transaction commits.
        self.bus.publish(&EventEnvelope {
            id: event.id,
            seq: appended.seq,
            r#type: event.r#type,
            occurred_at: appended.occurred_at,
            aggregate: AggregateRef {
                r#type: event.aggregate_type,
                id: event.aggregate_id,
            },
            data: event.payload,
        });
    }
}

/// Map a SQLx error, translating a missing row into [`RepoError::NotFound`].
fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        other => RepoError::Database(other.to_string()),
    }
}

#[async_trait]
impl ArtifactRepository for PgArtifactRepository {
    async fn create(
        &self,
        new: NewArtifact,
        version: NewArtifactVersion,
    ) -> Result<Artifact, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "INSERT INTO artifacts (id, project_id, name, kind, mime, size, sha256) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {SELECT_COLUMNS}"
        ))
        .bind(new.id)
        .bind(new.project_id)
        .bind(&new.name)
        .bind(&new.kind)
        .bind(&new.mime)
        .bind(new.size)
        .bind(&new.sha256)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        sqlx::query(
            "INSERT INTO artifact_versions (id, artifact_id, version, sha256, storage_path, size) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(version.id)
        .bind(version.artifact_id)
        .bind(version.version)
        .bind(&version.sha256)
        .bind(&version.storage_path)
        .bind(version.size)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "artifact.created".to_owned(),
            aggregate_type: "artifact".to_owned(),
            aggregate_id: new.id,
            payload: serde_json::json!({
                "id": new.id,
                "project_id": new.project_id,
                "name": new.name,
                "kind": new.kind,
                "mime": new.mime,
                "size": new.size,
                "sha256": new.sha256,
                "current_version": 1,
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn add_version(
        &self,
        artifact_id: Uuid,
        mime: &str,
        version: NewArtifactVersion,
    ) -> Result<Artifact, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        // Lock the artifact row so concurrent version appends serialize and
        // the version number the blob was stored under is re-checked here.
        let current_version: i32 = sqlx::query_scalar(
            "SELECT current_version FROM artifacts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE",
        )
        .bind(artifact_id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        if version.version != current_version + 1 {
            return Err(RepoError::Conflict(format!(
                "version {} is not the next version after {current_version}",
                version.version
            )));
        }

        sqlx::query(
            "INSERT INTO artifact_versions (id, artifact_id, version, sha256, storage_path, size) \
             VALUES ($1, $2, $3, $4, $5, $6)",
        )
        .bind(version.id)
        .bind(version.artifact_id)
        .bind(version.version)
        .bind(&version.sha256)
        .bind(&version.storage_path)
        .bind(version.size)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "UPDATE artifacts SET current_version = $2, mime = $3, size = $4, \
             sha256 = $5, updated_at = now() WHERE id = $1 RETURNING {SELECT_COLUMNS}"
        ))
        .bind(artifact_id)
        .bind(version.version)
        .bind(mime)
        .bind(version.size)
        .bind(&version.sha256)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "artifact.versioned".to_owned(),
            aggregate_type: "artifact".to_owned(),
            aggregate_id: artifact_id,
            payload: serde_json::json!({
                "id": artifact_id,
                "project_id": row.project_id,
                "version": version.version,
                "mime": mime,
                "size": version.size,
                "sha256": version.sha256,
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(row.into_domain())
    }

    async fn get(&self, id: Uuid) -> Result<Option<Artifact>, RepoError> {
        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM artifacts WHERE id = $1 AND deleted_at IS NULL"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ArtifactRow::into_domain))
    }

    async fn list(&self, project_id: Option<Uuid>) -> Result<Vec<Artifact>, RepoError> {
        let rows = match project_id {
            Some(project_id) => sqlx::query_as::<_, ArtifactRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM artifacts \
                     WHERE deleted_at IS NULL AND project_id = $1 \
                     ORDER BY created_at DESC, id DESC"
            ))
            .bind(project_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            None => sqlx::query_as::<_, ArtifactRow>(&format!(
                "SELECT {SELECT_COLUMNS} FROM artifacts WHERE deleted_at IS NULL \
                     ORDER BY created_at DESC, id DESC"
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };
        Ok(rows.into_iter().map(ArtifactRow::into_domain).collect())
    }

    async fn get_version(
        &self,
        artifact_id: Uuid,
        version: i32,
    ) -> Result<Option<ArtifactVersion>, RepoError> {
        let row = sqlx::query_as::<_, ArtifactVersionRow>(&format!(
            "SELECT {VERSION_COLUMNS} FROM artifact_versions \
             WHERE artifact_id = $1 AND version = $2"
        ))
        .bind(artifact_id)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ArtifactVersionRow::into_domain))
    }

    async fn list_versions(&self, artifact_id: Uuid) -> Result<Vec<ArtifactVersion>, RepoError> {
        let rows = sqlx::query_as::<_, ArtifactVersionRow>(&format!(
            "SELECT {VERSION_COLUMNS} FROM artifact_versions WHERE artifact_id = $1 \
             ORDER BY version ASC"
        ))
        .bind(artifact_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows
            .into_iter()
            .map(ArtifactVersionRow::into_domain)
            .collect())
    }
}
