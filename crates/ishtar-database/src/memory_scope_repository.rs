//! PostgreSQL-backed memory scope repository (MEM-02).
//!
//! `memory_scopes` is only a mirror: Mem_Gods owns the SQLite files
//! under `MEM_GODS_DB_ROOT`; this table records which project (if any)
//! each file serves so the router's bookkeeping is queryable and the
//! foreign key to `projects` keeps scope rows honest. There are no
//! facts/episodes/skills tables here — Mem_Gods owns those.
//!
//! `ensure` is an idempotent upsert:
//!
//! - project scopes conflict on the unique `project_id`, so racing
//!   callers converge on one row (and its `db_path` is refreshed).
//! - the single global row uses a fixed well-known id with the same
//!   upsert, since `project_id IS NULL` rows do not participate in the
//!   unique index and could otherwise be duplicated by a race.

use std::path::Path;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{MemoryScope, MemoryScopeRepository, RepoError, ScopeRef};
use sqlx::PgPool;
use uuid::Uuid;

/// Fixed id of the one global `memory_scopes` row.
const GLOBAL_SCOPE_ID: Uuid = Uuid::nil();

const SELECT_COLUMNS: &str = "id, kind, project_id, db_path, created_at";

#[derive(sqlx::FromRow)]
struct MemoryScopeRow {
    id: Uuid,
    kind: String,
    project_id: Option<Uuid>,
    db_path: String,
    created_at: DateTime<Utc>,
}

impl MemoryScopeRow {
    fn into_domain(self) -> MemoryScope {
        // The table's CHECK constraints guarantee kind/project_id agree;
        // an unknown stored kind degrades to Global rather than failing
        // a read, mirroring ProjectStatus::from_db's posture.
        let scope = match (self.kind.as_str(), self.project_id) {
            ("project", Some(project_id)) => ScopeRef::Project(project_id),
            _ => ScopeRef::Global,
        };
        MemoryScope {
            id: self.id,
            scope,
            db_path: self.db_path,
            created_at: self.created_at,
        }
    }
}

/// `memory_scopes` repository backed by a Postgres connection pool.
pub struct PgMemoryScopeRepository {
    pool: PgPool,
}

impl PgMemoryScopeRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        // A scope row for a project that does not exist surfaces as a
        // driver database error (FK violation) — the router maps it to
        // a storage failure, which degrades recall for that project.
        other => RepoError::Database(other.to_string()),
    }
}

#[async_trait]
impl MemoryScopeRepository for PgMemoryScopeRepository {
    async fn get(&self, scope: ScopeRef) -> Result<Option<MemoryScope>, RepoError> {
        let row = match scope {
            ScopeRef::Global => {
                sqlx::query_as::<_, MemoryScopeRow>(&format!(
                    "SELECT {SELECT_COLUMNS} FROM memory_scopes \
                     WHERE kind = 'global' ORDER BY created_at LIMIT 1"
                ))
                .fetch_optional(&self.pool)
                .await
            }
            ScopeRef::Project(project_id) => {
                sqlx::query_as::<_, MemoryScopeRow>(&format!(
                    "SELECT {SELECT_COLUMNS} FROM memory_scopes WHERE project_id = $1"
                ))
                .bind(project_id)
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(db_err)?;
        Ok(row.map(MemoryScopeRow::into_domain))
    }

    async fn ensure(&self, scope: ScopeRef, db_path: &Path) -> Result<MemoryScope, RepoError> {
        let db_path = db_path.to_string_lossy().into_owned();
        let row = match scope {
            ScopeRef::Global => {
                sqlx::query_as::<_, MemoryScopeRow>(&format!(
                    "INSERT INTO memory_scopes (id, kind, project_id, db_path) \
                     VALUES ($1, 'global', NULL, $2) \
                     ON CONFLICT (id) DO UPDATE SET db_path = EXCLUDED.db_path \
                     RETURNING {SELECT_COLUMNS}"
                ))
                .bind(GLOBAL_SCOPE_ID)
                .bind(&db_path)
                .fetch_one(&self.pool)
                .await
            }
            ScopeRef::Project(project_id) => {
                sqlx::query_as::<_, MemoryScopeRow>(&format!(
                    "INSERT INTO memory_scopes (id, kind, project_id, db_path) \
                     VALUES ($1, 'project', $2, $3) \
                     ON CONFLICT (project_id) DO UPDATE SET db_path = EXCLUDED.db_path \
                     RETURNING {SELECT_COLUMNS}"
                ))
                .bind(Uuid::now_v7())
                .bind(project_id)
                .bind(&db_path)
                .fetch_one(&self.pool)
                .await
            }
        }
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn list(&self) -> Result<Vec<MemoryScope>, RepoError> {
        let rows = sqlx::query_as::<_, MemoryScopeRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM memory_scopes ORDER BY created_at, kind"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(MemoryScopeRow::into_domain).collect())
    }
}
