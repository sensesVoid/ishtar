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
use ishtar_domain::artifact::{
    Artifact, ArtifactLink, ArtifactVersion, NewArtifact, NewArtifactVersion,
};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

const SELECT_COLUMNS: &str = "id, project_id, name, kind, mime, size, sha256, \
     current_version, description, tags, created_by, created_at, updated_at, deleted_at";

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
    description: Option<String>,
    tags: Vec<String>,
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
            description: self.description,
            tags: self.tags,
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
            "INSERT INTO artifacts (id, project_id, name, kind, mime, size, sha256, description, tags) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING {SELECT_COLUMNS}"
        ))
        .bind(new.id)
        .bind(new.project_id)
        .bind(&new.name)
        .bind(&new.kind)
        .bind(&new.mime)
        .bind(new.size)
        .bind(&new.sha256)
        .bind(&new.description)
        .bind(&new.tags)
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
                "description": new.description,
                "tags": new.tags,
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

    // AUT-04: full artifact manager methods

    #[allow(clippy::too_many_arguments)]
    async fn search(
        &self,
        query: &str,
        tags: &[String],
        mime: Option<&str>,
        project_id: Option<Uuid>,
        date_from: Option<DateTime<Utc>>,
        date_to: Option<DateTime<Utc>>,
        limit: usize,
        offset: usize,
    ) -> Result<Vec<Artifact>, RepoError> {
        let mut qb = sqlx::QueryBuilder::new(format!(
            "SELECT {SELECT_COLUMNS} FROM artifacts WHERE deleted_at IS NULL"
        ));

        if !query.trim().is_empty() {
            qb.push(" AND search_vector @@ plainto_tsquery('english', ");
            qb.push_bind(query);
            qb.push(")");
        }

        if !tags.is_empty() {
            qb.push(" AND tags @> ");
            qb.push_bind(tags);
        }

        if let Some(mime) = mime {
            qb.push(" AND mime = ");
            qb.push_bind(mime);
        }

        if let Some(project_id) = project_id {
            qb.push(" AND project_id = ");
            qb.push_bind(project_id);
        }

        if let Some(date_from) = date_from {
            qb.push(" AND created_at >= ");
            qb.push_bind(date_from);
        }

        if let Some(date_to) = date_to {
            qb.push(" AND created_at <= ");
            qb.push_bind(date_to);
        }

        qb.push(" ORDER BY created_at DESC, id DESC LIMIT ");
        qb.push_bind(limit as i64);
        qb.push(" OFFSET ");
        qb.push_bind(offset as i64);

        let rows = qb
            .build_query_as::<ArtifactRow>()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        Ok(rows.into_iter().map(ArtifactRow::into_domain).collect())
    }

    async fn search_count(
        &self,
        query: &str,
        tags: &[String],
        mime: Option<&str>,
        project_id: Option<Uuid>,
        date_from: Option<DateTime<Utc>>,
        date_to: Option<DateTime<Utc>>,
    ) -> Result<i64, RepoError> {
        let mut qb =
            sqlx::QueryBuilder::new("SELECT COUNT(*) FROM artifacts WHERE deleted_at IS NULL");

        if !query.trim().is_empty() {
            qb.push(" AND search_vector @@ plainto_tsquery('english', ");
            qb.push_bind(query);
            qb.push(")");
        }

        if !tags.is_empty() {
            qb.push(" AND tags @> ");
            qb.push_bind(tags);
        }

        if let Some(mime) = mime {
            qb.push(" AND mime = ");
            qb.push_bind(mime);
        }

        if let Some(project_id) = project_id {
            qb.push(" AND project_id = ");
            qb.push_bind(project_id);
        }

        if let Some(date_from) = date_from {
            qb.push(" AND created_at >= ");
            qb.push_bind(date_from);
        }

        if let Some(date_to) = date_to {
            qb.push(" AND created_at <= ");
            qb.push_bind(date_to);
        }

        let count: i64 = qb
            .build_query_as::<(i64,)>()
            .fetch_one(&self.pool)
            .await
            .map_err(db_err)?
            .0;

        Ok(count)
    }

    async fn update_metadata(
        &self,
        id: Uuid,
        description: Option<Option<String>>,
        tags: Option<Vec<String>>,
    ) -> Result<Option<Artifact>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let mut qb = sqlx::QueryBuilder::new("UPDATE artifacts SET updated_at = now()");
        let mut has_changes = false;

        if let Some(desc) = description {
            qb.push(", description = ");
            qb.push_bind(desc);
            has_changes = true;
        }
        if let Some(tags) = tags {
            if has_changes {
                qb.push(",");
            }
            qb.push(" tags = ");
            qb.push_bind(tags);
            has_changes = true;
        }

        if !has_changes {
            tx.rollback().await.map_err(db_err)?;
            return self.get(id).await;
        }

        qb.push(" WHERE id = ");
        qb.push_bind(id);
        qb.push(" AND deleted_at IS NULL RETURNING ");
        qb.push(SELECT_COLUMNS);

        let row = qb
            .build_query_as::<ArtifactRow>()
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;

        if let Some(row) = row {
            let artifact = row.into_domain();
            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: "artifact.updated".to_owned(),
                aggregate_type: "artifact".to_owned(),
                aggregate_id: id,
                payload: serde_json::json!({
                    "id": id,
                    "description": artifact.description,
                    "tags": artifact.tags,
                }),
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            self.publish(event, appended);
            Ok(Some(artifact))
        } else {
            tx.rollback().await.map_err(db_err)?;
            Ok(None)
        }
    }

    async fn add_tag(&self, id: Uuid, tag: &str) -> Result<Option<Artifact>, RepoError> {
        let normalized = tag.trim().to_lowercase();
        if normalized.is_empty() || normalized.len() > 64 {
            return Err(RepoError::Validation(
                "tag must be 1..64 characters".to_owned(),
            ));
        }

        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM artifacts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        let Some(mut artifact) = row.map(ArtifactRow::into_domain) else {
            tx.rollback().await.map_err(db_err)?;
            return Ok(None);
        };

        if artifact.tags.iter().any(|t| t == &normalized) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Some(artifact));
        }
        if artifact.tags.len() >= 20 {
            return Err(RepoError::Validation(
                "maximum 20 tags per artifact".to_owned(),
            ));
        }

        artifact.tags.push(normalized);

        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "UPDATE artifacts SET tags = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&artifact.tags)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        if let Some(row) = row {
            let artifact = row.into_domain();
            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: "artifact.updated".to_owned(),
                aggregate_type: "artifact".to_owned(),
                aggregate_id: id,
                payload: serde_json::json!({
                    "id": id,
                    "tags": artifact.tags,
                }),
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            self.publish(event, appended);
            Ok(Some(artifact))
        } else {
            tx.rollback().await.map_err(db_err)?;
            Ok(None)
        }
    }

    async fn remove_tag(&self, id: Uuid, tag: &str) -> Result<Option<Artifact>, RepoError> {
        let normalized = tag.trim().to_lowercase();
        if normalized.is_empty() {
            return Err(RepoError::Validation("tag must not be empty".to_owned()));
        }

        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM artifacts WHERE id = $1 AND deleted_at IS NULL FOR UPDATE"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        let Some(mut artifact) = row.map(ArtifactRow::into_domain) else {
            tx.rollback().await.map_err(db_err)?;
            return Ok(None);
        };

        if !artifact.tags.iter().any(|t| t == &normalized) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Some(artifact));
        }

        artifact.tags.retain(|t| t != &normalized);

        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "UPDATE artifacts SET tags = $2, updated_at = now() WHERE id = $1 AND deleted_at IS NULL RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .bind(&artifact.tags)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        if let Some(row) = row {
            let artifact = row.into_domain();
            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: "artifact.updated".to_owned(),
                aggregate_type: "artifact".to_owned(),
                aggregate_id: id,
                payload: serde_json::json!({
                    "id": id,
                    "tags": artifact.tags,
                }),
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            self.publish(event, appended);
            Ok(Some(artifact))
        } else {
            tx.rollback().await.map_err(db_err)?;
            Ok(None)
        }
    }

    async fn soft_delete(&self, id: Uuid) -> Result<bool, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let row = sqlx::query(
            "UPDATE artifacts SET deleted_at = now(), updated_at = now() WHERE id = $1 AND deleted_at IS NULL"
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        if row.rows_affected() == 0 {
            tx.rollback().await.map_err(db_err)?;
            return Ok(false);
        }

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "artifact.deleted".to_owned(),
            aggregate_type: "artifact".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({ "id": id.to_string() }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(true)
    }

    async fn restore(&self, id: Uuid) -> Result<Option<Artifact>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "UPDATE artifacts SET deleted_at = NULL, updated_at = now() WHERE id = $1 AND deleted_at IS NOT NULL RETURNING {SELECT_COLUMNS}"
        ))
        .bind(id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;

        if let Some(row) = row {
            let artifact = row.into_domain();
            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: "artifact.restored".to_owned(),
                aggregate_type: "artifact".to_owned(),
                aggregate_id: id,
                payload: serde_json::json!({ "id": id.to_string() }),
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            tx.commit().await.map_err(db_err)?;
            self.publish(event, appended);
            Ok(Some(artifact))
        } else {
            tx.rollback().await.map_err(db_err)?;
            Ok(None)
        }
    }

    async fn purge(&self, id: Uuid) -> Result<bool, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        // A live link references a real task, execution, or message; a row
        // whose FKs were all nulled by ON DELETE SET NULL is not live.
        let link_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM artifact_links WHERE artifact_id = $1 \
             AND (task_id IS NOT NULL OR execution_id IS NOT NULL OR message_id IS NOT NULL)",
        )
        .bind(id)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        if link_count > 0 {
            tx.rollback().await.map_err(db_err)?;
            return Err(RepoError::Conflict(
                "cannot purge artifact with live provenance links".to_owned(),
            ));
        }

        // Delete versions first (FK cascade), then artifact
        sqlx::query("DELETE FROM artifact_versions WHERE artifact_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

        let rows = sqlx::query("DELETE FROM artifacts WHERE id = $1 AND deleted_at IS NOT NULL")
            .bind(id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;

        if rows.rows_affected() == 0 {
            tx.rollback().await.map_err(db_err)?;
            return Ok(false);
        }

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "artifact.purged".to_owned(),
            aggregate_type: "artifact".to_owned(),
            aggregate_id: id,
            payload: serde_json::json!({ "id": id.to_string() }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(true)
    }

    async fn create_link(
        &self,
        artifact_id: Uuid,
        task_id: Option<Uuid>,
        execution_id: Option<Uuid>,
        message_id: Option<Uuid>,
        role: &str,
    ) -> Result<ArtifactLink, RepoError> {
        if task_id.is_none() && execution_id.is_none() && message_id.is_none() {
            return Err(RepoError::Validation(
                "a provenance link must reference a task, execution, or message".to_owned(),
            ));
        }

        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let artifact_exists: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM artifacts WHERE id = $1 AND deleted_at IS NULL")
                .bind(artifact_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        if artifact_exists.is_none() {
            tx.rollback().await.map_err(db_err)?;
            return Err(RepoError::NotFound);
        }
        if let Some(task_id) = task_id {
            let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM tasks WHERE id = $1")
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
            if exists.is_none() {
                tx.rollback().await.map_err(db_err)?;
                return Err(RepoError::Validation("task_id does not exist".to_owned()));
            }
        }
        if let Some(execution_id) = execution_id {
            let exists: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM executions WHERE id = $1")
                    .bind(execution_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;
            if exists.is_none() {
                tx.rollback().await.map_err(db_err)?;
                return Err(RepoError::Validation(
                    "execution_id does not exist".to_owned(),
                ));
            }
        }
        if let Some(message_id) = message_id {
            let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM messages WHERE id = $1")
                .bind(message_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
            if exists.is_none() {
                tx.rollback().await.map_err(db_err)?;
                return Err(RepoError::Validation(
                    "message_id does not exist".to_owned(),
                ));
            }
        }

        let created_at: DateTime<Utc> = sqlx::query_scalar(
            "INSERT INTO artifact_links (artifact_id, task_id, execution_id, message_id, role) \
             VALUES ($1, $2, $3, $4, $5) RETURNING created_at",
        )
        .bind(artifact_id)
        .bind(task_id)
        .bind(execution_id)
        .bind(message_id)
        .bind(role)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;

        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: "artifact.linked".to_owned(),
            aggregate_type: "artifact".to_owned(),
            aggregate_id: artifact_id,
            payload: serde_json::json!({
                "artifact_id": artifact_id,
                "task_id": task_id,
                "execution_id": execution_id,
                "message_id": message_id,
                "role": role,
            }),
        };
        let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;

        let enriched = sqlx::query_as::<_, ArtifactLinkRow>(&format!(
            "{LINK_COLUMNS} WHERE l.artifact_id = $1 \
             AND l.task_id IS NOT DISTINCT FROM $2 \
             AND l.execution_id IS NOT DISTINCT FROM $3 \
             AND l.message_id IS NOT DISTINCT FROM $4 \
             AND l.role = $5 AND l.created_at = $6"
        ))
        .bind(artifact_id)
        .bind(task_id)
        .bind(execution_id)
        .bind(message_id)
        .bind(role)
        .bind(created_at)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);

        Ok(enriched.map_or_else(
            || ArtifactLink {
                artifact_id,
                task_id,
                execution_id,
                message_id,
                role: role.to_owned(),
                created_at,
                agent_id: None,
                agent_name: None,
                task_status: None,
                execution_attempt: None,
                execution_status: None,
            },
            ArtifactLinkRow::into_domain,
        ))
    }

    async fn get_links(&self, artifact_id: Uuid) -> Result<Vec<ArtifactLink>, RepoError> {
        let rows = sqlx::query_as::<_, ArtifactLinkRow>(&format!(
            "{LINK_COLUMNS} WHERE l.artifact_id = $1 ORDER BY l.created_at DESC"
        ))
        .bind(artifact_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(rows.into_iter().map(ArtifactLinkRow::into_domain).collect())
    }

    async fn get_linked_artifacts(
        &self,
        task_id: Option<Uuid>,
        execution_id: Option<Uuid>,
        message_id: Option<Uuid>,
    ) -> Result<Vec<Artifact>, RepoError> {
        let mut qb = sqlx::QueryBuilder::new(format!(
            "SELECT DISTINCT a.{SELECT_COLUMNS} FROM artifacts a \
             JOIN artifact_links al ON al.artifact_id = a.id \
             WHERE a.deleted_at IS NULL"
        ));

        if let Some(task_id) = task_id {
            qb.push(" AND al.task_id = ");
            qb.push_bind(task_id);
        }
        if let Some(execution_id) = execution_id {
            qb.push(" AND al.execution_id = ");
            qb.push_bind(execution_id);
        }
        if let Some(message_id) = message_id {
            qb.push(" AND al.message_id = ");
            qb.push_bind(message_id);
        }

        qb.push(" ORDER BY a.created_at DESC");

        let rows = qb
            .build_query_as::<ArtifactRow>()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;

        Ok(rows.into_iter().map(ArtifactRow::into_domain).collect())
    }

    async fn get_project_size(&self, project_id: Uuid) -> Result<i64, RepoError> {
        // Stored bytes: every live version row in the project (not just the
        // current-version `size` mirror). The CAST keeps SUM(bigint)'s
        // numeric result decodable as i64.
        let size: i64 = sqlx::query_scalar(
            "SELECT COALESCE(SUM(v.size), 0)::bigint FROM artifact_versions v \
             JOIN artifacts a ON a.id = v.artifact_id \
             WHERE a.project_id = $1 AND a.deleted_at IS NULL",
        )
        .bind(project_id)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;

        Ok(size)
    }

    async fn get_including_deleted(&self, id: Uuid) -> Result<Option<Artifact>, RepoError> {
        let row = sqlx::query_as::<_, ArtifactRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM artifacts WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ArtifactRow::into_domain))
    }

    async fn list_all_version_paths(&self) -> Result<Vec<String>, RepoError> {
        let paths: Vec<String> =
            sqlx::query_scalar("SELECT storage_path FROM artifact_versions ORDER BY storage_path")
                .fetch_all(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(paths)
    }

    async fn purge_expired(
        &self,
        cutoff: DateTime<Utc>,
    ) -> Result<Vec<ishtar_domain::artifact::PurgedArtifact>, RepoError> {
        use ishtar_domain::artifact::PurgedArtifact;

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT a.id FROM artifacts a WHERE a.deleted_at IS NOT NULL AND a.deleted_at < $1 \
             AND NOT EXISTS (SELECT 1 FROM artifact_links l WHERE l.artifact_id = a.id \
               AND (l.task_id IS NOT NULL OR l.execution_id IS NOT NULL \
                    OR l.message_id IS NOT NULL)) \
             ORDER BY a.deleted_at, a.id FOR UPDATE OF a",
        )
        .bind(cutoff)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut purged = Vec::new();
        let mut published = Vec::new();
        for artifact_id in ids {
            let storage_paths: Vec<String> = sqlx::query_scalar(
                "SELECT storage_path FROM artifact_versions WHERE artifact_id = $1 ORDER BY version",
            )
            .bind(artifact_id)
            .fetch_all(&mut *tx)
            .await
            .map_err(db_err)?;

            sqlx::query("DELETE FROM artifact_versions WHERE artifact_id = $1")
                .bind(artifact_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;
            sqlx::query("DELETE FROM artifacts WHERE id = $1")
                .bind(artifact_id)
                .execute(&mut *tx)
                .await
                .map_err(db_err)?;

            let event = NewEventRow {
                id: Uuid::now_v7(),
                r#type: "artifact.purged".to_owned(),
                aggregate_type: "artifact".to_owned(),
                aggregate_id: artifact_id,
                payload: serde_json::json!({ "id": artifact_id.to_string() }),
            };
            let appended = append_event(&mut *tx, &event).await.map_err(db_err)?;
            published.push((event, appended));
            purged.push(PurgedArtifact {
                artifact_id,
                storage_paths,
            });
        }
        tx.commit().await.map_err(db_err)?;
        for (event, appended) in published {
            self.publish(event, appended);
        }
        Ok(purged)
    }
}

/// Enriched provenance-link projection: the link plus its task's agent
/// and its execution's run facts (execution linked without a task still
/// resolves agent/run through the execution's own task).
const LINK_COLUMNS: &str = "SELECT l.artifact_id, l.task_id, l.execution_id, l.message_id, \
     l.role, l.created_at, t.agent_id AS agent_id, a.name AS agent_name, \
     t.status AS task_status, e.attempt AS execution_attempt, \
     e.status AS execution_status \
     FROM artifact_links l \
     LEFT JOIN executions e ON e.id = l.execution_id \
     LEFT JOIN tasks t ON t.id = COALESCE(l.task_id, e.task_id) \
     LEFT JOIN agents a ON a.id = t.agent_id";

// SQLx row shape for `artifact_links`.
#[derive(sqlx::FromRow)]
struct ArtifactLinkRow {
    artifact_id: Uuid,
    task_id: Option<Uuid>,
    execution_id: Option<Uuid>,
    message_id: Option<Uuid>,
    role: String,
    created_at: DateTime<Utc>,
    agent_id: Option<Uuid>,
    agent_name: Option<String>,
    task_status: Option<String>,
    execution_attempt: Option<i32>,
    execution_status: Option<String>,
}

impl ArtifactLinkRow {
    fn into_domain(self) -> ArtifactLink {
        ArtifactLink {
            artifact_id: self.artifact_id,
            task_id: self.task_id,
            execution_id: self.execution_id,
            message_id: self.message_id,
            role: self.role,
            created_at: self.created_at,
            agent_id: self.agent_id,
            agent_name: self.agent_name,
            task_status: self.task_status,
            execution_attempt: self.execution_attempt,
            execution_status: self.execution_status,
        }
    }
}
