//! PostgreSQL-backed credential + connection persistence (EXT-05).
//!
//! Credential writes are single guarded `UPDATE`s (the
//! `WHERE key_version = $expected` guard makes re-encryption
//! atomic per row: a concurrent rotation loses with `Ok(None)` and
//! the service re-reads to report `version_conflict`). Connection
//! health writes are single `UPDATE`s. Config/health JSON is
//! scrubbed again here (defense in depth) — ciphertext belongs
//! only to the `credentials` table and never to `config`.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    Connection, ConnectionRepository, ConnectionStatus, Credential, CredentialRepository,
    NewConnection, NewCredential, RepoError,
};
use ishtar_core::services::is_secret_config_key;
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const CREDENTIAL_COLUMNS: &str = "id, name, ciphertext, nonce, key_version, created_at, rotated_at";
const CONNECTION_COLUMNS: &str =
    "id, provider, name, config, secret_ref, status, health, created_at, updated_at";

#[derive(sqlx::FromRow)]
struct CredentialRow {
    id: Uuid,
    name: String,
    ciphertext: Vec<u8>,
    nonce: Vec<u8>,
    key_version: i32,
    created_at: DateTime<Utc>,
    rotated_at: Option<DateTime<Utc>>,
}

impl CredentialRow {
    fn into_domain(self) -> Credential {
        Credential {
            id: self.id,
            name: self.name,
            ciphertext: self.ciphertext,
            nonce: self.nonce,
            key_version: self.key_version,
            created_at: self.created_at,
            rotated_at: self.rotated_at,
        }
    }
}

#[derive(sqlx::FromRow)]
struct ConnectionRow {
    id: Uuid,
    provider: String,
    name: String,
    config: Value,
    secret_ref: Option<Uuid>,
    status: String,
    health: Value,
    created_at: DateTime<Utc>,
    updated_at: DateTime<Utc>,
}

impl ConnectionRow {
    fn into_domain(self) -> Connection {
        Connection {
            id: self.id,
            provider: self.provider,
            name: self.name,
            config: redact(&self.config),
            secret_ref: self.secret_ref,
            // Unknown statuses fail closed to `disabled`.
            status: ConnectionStatus::parse(&self.status).unwrap_or(ConnectionStatus::Disabled),
            health: redact(&self.health),
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

/// Recursively drop secret-shaped keys — the same semantics as
/// `ishtar_security::redact::redact_value`, mirrored locally so
/// this adapter crate does not depend on the security service
/// crate (which sits above the core ports this crate
/// implements): secret-valued keys (incl. execution tokens) via
/// `is_secret_config_key`, plus `ciphertext`, `nonce`,
/// master-key keys, and every `secret_ref`/`*_secret_ref` key.
/// Defense in depth on top of the service-layer scrub: a
/// config-supplied `secret_ref` value is never persisted — the
/// only secret reference in a row is the generated FK column.
fn redact(value: &Value) -> Value {
    fn is_secret_ref_key(lower: &str) -> bool {
        lower == "secret_ref"
            || lower == "secret_refs"
            || lower.ends_with("_secret_ref")
            || lower.ends_with("_secret_refs")
    }
    fn is_redacted_key(key: &str) -> bool {
        let lower = key.trim().to_ascii_lowercase();
        is_secret_config_key(key)
            || matches!(
                lower.as_str(),
                "ciphertext" | "nonce" | "master_key" | "ishtar_master_key"
            )
            || is_secret_ref_key(&lower)
    }
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .filter(|(key, _)| !is_redacted_key(key))
                .map(|(key, entry)| (key.clone(), redact(entry)))
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(redact).collect()),
        other => other.clone(),
    }
}

fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        sqlx::Error::Database(ref db) if db.code().as_deref() == Some("23505") => {
            RepoError::Conflict("a row with this name already exists".to_owned())
        }
        other => RepoError::Database(other.to_string()),
    }
}

/// Credential repository backed by a Postgres pool.
#[derive(Clone)]
pub struct PgCredentialRepository {
    pool: PgPool,
}

impl PgCredentialRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn fetch(&self, id: Uuid) -> Result<Option<Credential>, RepoError> {
        let row = sqlx::query_as::<_, CredentialRow>(&format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM credentials WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(CredentialRow::into_domain))
    }
}

#[async_trait]
impl CredentialRepository for PgCredentialRepository {
    async fn create(&self, new: NewCredential) -> Result<Credential, RepoError> {
        let row = sqlx::query_as::<_, CredentialRow>(&format!(
            "INSERT INTO credentials (id, name, ciphertext, nonce, key_version) \
             VALUES ($1, $2, $3, $4, $5) RETURNING {CREDENTIAL_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&new.name)
        .bind(&new.ciphertext)
        .bind(&new.nonce)
        .bind(new.key_version)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn get(&self, id: Uuid) -> Result<Option<Credential>, RepoError> {
        self.fetch(id).await
    }

    async fn get_by_name(&self, name: &str) -> Result<Option<Credential>, RepoError> {
        let row = sqlx::query_as::<_, CredentialRow>(&format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM credentials WHERE name = $1"
        ))
        .bind(name)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(CredentialRow::into_domain))
    }

    async fn list(&self) -> Result<Vec<Credential>, RepoError> {
        let rows = sqlx::query_as::<_, CredentialRow>(&format!(
            "SELECT {CREDENTIAL_COLUMNS} FROM credentials ORDER BY name, id"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(CredentialRow::into_domain).collect())
    }

    async fn delete(&self, id: Uuid) -> Result<bool, RepoError> {
        let deleted = sqlx::query("DELETE FROM credentials WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(deleted.rows_affected() > 0)
    }

    async fn update_encrypted(
        &self,
        id: Uuid,
        ciphertext: &[u8],
        nonce: &[u8],
        key_version: i32,
        expected_key_version: i32,
    ) -> Result<Option<Credential>, RepoError> {
        let row = sqlx::query_as::<_, CredentialRow>(&format!(
            "UPDATE credentials SET ciphertext = $2, nonce = $3, key_version = $4, \
                rotated_at = now() \
             WHERE id = $1 AND key_version = $5 RETURNING {CREDENTIAL_COLUMNS}"
        ))
        .bind(id)
        .bind(ciphertext)
        .bind(nonce)
        .bind(key_version)
        .bind(expected_key_version)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(CredentialRow::into_domain))
    }

    async fn count_below_version(&self, version: i32) -> Result<i64, RepoError> {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*)::bigint FROM credentials WHERE key_version < $1")
                .bind(version)
                .fetch_one(&self.pool)
                .await
                .map_err(db_err)?;
        Ok(count)
    }
}

/// Connection repository backed by a Postgres pool.
#[derive(Clone)]
pub struct PgConnectionRepository {
    pool: PgPool,
}

impl PgConnectionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn fetch(&self, id: Uuid) -> Result<Option<Connection>, RepoError> {
        let row = sqlx::query_as::<_, ConnectionRow>(&format!(
            "SELECT {CONNECTION_COLUMNS} FROM connections WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ConnectionRow::into_domain))
    }
}

#[async_trait]
impl ConnectionRepository for PgConnectionRepository {
    async fn create(&self, new: NewConnection) -> Result<Connection, RepoError> {
        let row = sqlx::query_as::<_, ConnectionRow>(&format!(
            "INSERT INTO connections (id, provider, name, config, secret_ref, status, health) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {CONNECTION_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&new.provider)
        .bind(&new.name)
        .bind(redact(&new.config))
        .bind(new.secret_ref)
        .bind(new.status.as_str())
        .bind(redact(&new.health))
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn get(&self, id: Uuid) -> Result<Option<Connection>, RepoError> {
        self.fetch(id).await
    }

    async fn list(&self) -> Result<Vec<Connection>, RepoError> {
        let rows = sqlx::query_as::<_, ConnectionRow>(&format!(
            "SELECT {CONNECTION_COLUMNS} FROM connections ORDER BY provider, name, id"
        ))
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(ConnectionRow::into_domain).collect())
    }

    async fn update(
        &self,
        id: Uuid,
        provider: &str,
        name: &str,
        config: &Value,
        secret_ref: Option<Uuid>,
        status: ConnectionStatus,
    ) -> Result<Option<Connection>, RepoError> {
        // Existence first so a missing id is None (not_found at the
        // service), while a unique violation stays a Conflict.
        if self.fetch(id).await?.is_none() {
            return Ok(None);
        }
        let row = sqlx::query_as::<_, ConnectionRow>(&format!(
            "UPDATE connections SET provider = $2, name = $3, config = $4, \
                secret_ref = $5, status = $6, updated_at = now() \
             WHERE id = $1 RETURNING {CONNECTION_COLUMNS}"
        ))
        .bind(id)
        .bind(provider)
        .bind(name)
        .bind(redact(config))
        .bind(secret_ref)
        .bind(status.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ConnectionRow::into_domain))
    }

    async fn delete(&self, id: Uuid) -> Result<bool, RepoError> {
        let deleted = sqlx::query("DELETE FROM connections WHERE id = $1")
            .bind(id)
            .execute(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(deleted.rows_affected() > 0)
    }

    async fn update_health(
        &self,
        id: Uuid,
        status: ConnectionStatus,
        health: &Value,
    ) -> Result<Option<Connection>, RepoError> {
        let row = sqlx::query_as::<_, ConnectionRow>(&format!(
            "UPDATE connections SET status = $2, health = $3, updated_at = now() \
             WHERE id = $1 RETURNING {CONNECTION_COLUMNS}"
        ))
        .bind(id)
        .bind(status.as_str())
        .bind(redact(health))
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ConnectionRow::into_domain))
    }
}
