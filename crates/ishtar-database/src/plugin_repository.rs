//! PostgreSQL-backed plugin persistence (EXT-04).
//!
//! Single-statement writes throughout: status transitions are
//! guarded `UPDATE`s (the `WHERE status = ANY($from)` guard makes
//! lifecycle writers atomic), config writes carry the optimistic
//! `row_version` check in the same statement, and plugin
//! `tool_calls` rows land with `server_name` + `risk='medium'` and
//! scrubbed args/result/error (defense-in-depth scrubbing here on
//! top of the manager's own scrub).

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    NewPlugin, NewPluginToolCall, Plugin, PluginRepository, PluginStatus, RepoError,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const PLUGIN_COLUMNS: &str = "id, key, version, name, manifest, status, checksum, \
     checksum_algorithm, bundle_path, config, last_error, row_version, installed_at, \
     created_at, updated_at";

#[derive(sqlx::FromRow)]
struct PluginRow {
    id: Uuid,
    key: String,
    version: String,
    name: String,
    manifest: Value,
    status: String,
    checksum: String,
    checksum_algorithm: String,
    bundle_path: Option<String>,
    config: Value,
    last_error: Option<String>,
    row_version: i32,
    installed_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl PluginRow {
    fn into_domain(self) -> Plugin {
        Plugin {
            id: self.id,
            key: self.key,
            version: self.version,
            name: self.name,
            manifest: self.manifest,
            // Unknown statuses fail closed to `uninstalled` (the
            // least callable state) rather than open.
            status: PluginStatus::parse(&self.status).unwrap_or(PluginStatus::Uninstalled),
            checksum: self.checksum,
            checksum_algorithm: self.checksum_algorithm,
            bundle_path: self.bundle_path,
            config: self.config,
            last_error: self.last_error,
            row_version: self.row_version,
            installed_at: self.installed_at,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        sqlx::Error::Database(ref db) if db.code().as_deref() == Some("23505") => {
            RepoError::Conflict("a plugin with this key and version already exists".to_owned())
        }
        other => RepoError::Database(other.to_string()),
    }
}

/// Recursively strip per-execution tokens and secret-config keys
/// (never persisted).
fn scrub(value: &Value) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| {
                    !ishtar_core::services::is_secret_config_key(key)
                        && !key.eq_ignore_ascii_case("_execution_token")
                        && !key.eq_ignore_ascii_case("execution_token")
                })
                .map(|(key, entry)| (key.clone(), scrub(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(scrub).collect()),
        other => other.clone(),
    }
}

/// Plugin repository backed by a Postgres pool.
#[derive(Clone)]
pub struct PgPluginRepository {
    pool: PgPool,
}

impl PgPluginRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn fetch(&self, id: Uuid) -> Result<Option<Plugin>, RepoError> {
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "SELECT {PLUGIN_COLUMNS} FROM plugins WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(PluginRow::into_domain))
    }
}

#[async_trait]
impl PluginRepository for PgPluginRepository {
    async fn create(&self, new: NewPlugin) -> Result<Plugin, RepoError> {
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "INSERT INTO plugins (id, key, version, name, manifest, checksum, bundle_path) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {PLUGIN_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&new.key)
        .bind(&new.version)
        .bind(&new.name)
        .bind(&new.manifest)
        .bind(&new.checksum)
        .bind(&new.bundle_path)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn upsert_discovered(&self, new: NewPlugin) -> Result<Plugin, RepoError> {
        // Refresh the scan facts; only `discovered`/`uninstalled`
        // rows (re)settle at `discovered` -- a scan never moves a
        // live plugin backwards, and a fresh reinstall of an
        // uninstalled plugin lands at `discovered` again.
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "INSERT INTO plugins (id, key, version, name, manifest, checksum, bundle_path) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) \
             ON CONFLICT (key, version) DO UPDATE SET \
               name = EXCLUDED.name, \
               manifest = EXCLUDED.manifest, \
               checksum = EXCLUDED.checksum, \
               bundle_path = COALESCE(EXCLUDED.bundle_path, plugins.bundle_path), \
               status = CASE WHEN plugins.status IN ('discovered', 'uninstalled') \
                             THEN 'discovered' ELSE plugins.status END, \
               updated_at = now() \
             RETURNING {PLUGIN_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&new.key)
        .bind(&new.version)
        .bind(&new.name)
        .bind(&new.manifest)
        .bind(&new.checksum)
        .bind(&new.bundle_path)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn get(&self, id: Uuid) -> Result<Option<Plugin>, RepoError> {
        self.fetch(id).await
    }

    async fn get_by_key_version(
        &self,
        key: &str,
        version: &str,
    ) -> Result<Option<Plugin>, RepoError> {
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "SELECT {PLUGIN_COLUMNS} FROM plugins WHERE key = $1 AND version = $2"
        ))
        .bind(key)
        .bind(version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(PluginRow::into_domain))
    }

    async fn list(&self) -> Result<Vec<Plugin>, RepoError> {
        let rows = sqlx::query_as::<_, PluginRow>(&format!(
            "SELECT {PLUGIN_COLUMNS} FROM plugins ORDER BY key, version, id"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(PluginRow::into_domain).collect())
    }

    async fn list_by_key(&self, key: &str) -> Result<Vec<Plugin>, RepoError> {
        let rows = sqlx::query_as::<_, PluginRow>(&format!(
            "SELECT {PLUGIN_COLUMNS} FROM plugins WHERE key = $1 ORDER BY version, id"
        ))
        .bind(key)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(PluginRow::into_domain).collect())
    }

    async fn transition(
        &self,
        id: Uuid,
        from: &[PluginStatus],
        to: PluginStatus,
        last_error: Option<&str>,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError> {
        let from_strs: Vec<&str> = from.iter().map(|s| s.as_str()).collect();
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "UPDATE plugins SET status = $2, last_error = $3, updated_at = now() \
             WHERE id = $1 AND status = ANY($4::text[]) \
               AND ($5::bigint IS NULL OR row_version = $5) \
             RETURNING {PLUGIN_COLUMNS}"
        ))
        .bind(id)
        .bind(to.as_str())
        .bind(last_error)
        .bind(&from_strs)
        .bind(expected_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(PluginRow::into_domain))
    }

    async fn mark_installed(
        &self,
        id: Uuid,
        from: &[PluginStatus],
        bundle_path: &str,
        checksum: &str,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError> {
        let from_strs: Vec<&str> = from.iter().map(|s| s.as_str()).collect();
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "UPDATE plugins SET status = 'installed', bundle_path = $2, checksum = $3, \
               checksum_algorithm = 'sha256', installed_at = now(), last_error = NULL, \
               updated_at = now() \
             WHERE id = $1 AND status = ANY($4::text[]) \
               AND ($5::bigint IS NULL OR row_version = $5) \
             RETURNING {PLUGIN_COLUMNS}"
        ))
        .bind(id)
        .bind(bundle_path)
        .bind(checksum)
        .bind(&from_strs)
        .bind(expected_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(PluginRow::into_domain))
    }

    async fn configure(
        &self,
        id: Uuid,
        config: &Value,
        expected_version: Option<i32>,
    ) -> Result<Option<Plugin>, RepoError> {
        // Existence first so a missing id is NotFound, not a
        // spurious version conflict.
        let current = self.fetch(id).await?;
        let Some(current) = current else {
            return Err(RepoError::NotFound);
        };
        if let Some(expected) = expected_version
            && expected != current.row_version
        {
            return Err(RepoError::VersionConflict {
                expected,
                current: current.row_version,
            });
        }
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "UPDATE plugins SET status = 'configured', config = $2, \
               row_version = row_version + 1, last_error = NULL, updated_at = now() \
             WHERE id = $1 AND status IN ('installed', 'configured') \
               AND ($3::bigint IS NULL OR row_version = $3) \
             RETURNING {PLUGIN_COLUMNS}"
        ))
        .bind(id)
        .bind(config)
        .bind(expected_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(PluginRow::into_domain))
    }

    async fn record_error(&self, id: Uuid, last_error: &str) -> Result<Plugin, RepoError> {
        let row = sqlx::query_as::<_, PluginRow>(&format!(
            "UPDATE plugins SET last_error = $2, updated_at = now() \
             WHERE id = $1 RETURNING {PLUGIN_COLUMNS}"
        ))
        .bind(id)
        .bind(last_error)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn delete_tools(&self, keys: &[String]) -> Result<(), RepoError> {
        if keys.is_empty() {
            return Ok(());
        }
        // agent_tools rows cascade via the tools FK (schema 0009).
        sqlx::query("DELETE FROM tools WHERE key = ANY($1::text[])")
            .bind(keys)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(())
    }

    async fn record_tool_call(&self, call: NewPluginToolCall) -> Result<(), RepoError> {
        let args = scrub(&call.args);
        let (status, result, error) = match (&call.result, &call.error) {
            (Some(result), _) => ("succeeded", Some(scrub(result)), None),
            (None, Some(error)) => ("failed", None, Some(scrub(&serde_json::json!(error)))),
            (None, None) => ("succeeded", None, None),
        };
        sqlx::query(
            "INSERT INTO tool_calls \
             (id, execution_id, tool_key, args, result, status, risk, ended_at, error, server_name) \
             VALUES ($1, $2, $3, $4, $5, $6, 'medium', now(), $7, $8)",
        )
        .bind(Uuid::now_v7())
        .bind(call.execution_id)
        .bind(&call.tool_key)
        .bind(&args)
        .bind(&result)
        .bind(status)
        .bind(&error)
        .bind(&call.server_name)
        .execute(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}
