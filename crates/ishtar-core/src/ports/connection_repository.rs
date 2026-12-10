//! Connection + credential persistence port (EXT-05): encrypted
//! credential rows referenced by connections.
//!
//! `Credential` carries ciphertext/nonce server-side only — the API
//! never serializes it (public views expose `secret_configured` and
//! key metadata only). Its `Debug` is redacted so no ciphertext can
//! leak through a stray log line. Plaintext never reaches this port:
//! encryption/decryption happen in `ishtar-security` before/after
//! these calls. `config` on a connection is scrubbed before storage
//! and never holds raw secret values.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde_json::Value;
use uuid::Uuid;

use super::RepoError;

/// Lifecycle status of one connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Disabled,
    Connected,
    Failed,
    NeedsAuth,
}

impl ConnectionStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::Connected => "connected",
            Self::Failed => "failed",
            Self::NeedsAuth => "needs_auth",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "disabled" => Some(Self::Disabled),
            "connected" => Some(Self::Connected),
            "failed" => Some(Self::Failed),
            "needs_auth" => Some(Self::NeedsAuth),
            _ => None,
        }
    }
}

/// One encrypted credential row (server-side only; never serialized).
#[derive(Clone, PartialEq)]
pub struct Credential {
    pub id: Uuid,
    pub name: String,
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
    pub key_version: i32,
    pub created_at: DateTime<Utc>,
    pub rotated_at: Option<DateTime<Utc>>,
}

impl std::fmt::Debug for Credential {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Credential")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("ciphertext", &"<redacted>")
            .field("nonce", &"<redacted>")
            .field("key_version", &self.key_version)
            .field("created_at", &self.created_at)
            .field("rotated_at", &self.rotated_at)
            .finish()
    }
}

/// Input to create one credential row (already encrypted).
#[derive(Clone, Debug, PartialEq)]
pub struct NewCredential {
    pub name: String,
    pub ciphertext: Vec<u8>,
    pub nonce: Vec<u8>,
    pub key_version: i32,
}

/// One `connections` row. `secret_ref` is the credential UUID (or
/// `None`); it stays server-side and is never serialized by the API.
#[derive(Clone, Debug, PartialEq)]
pub struct Connection {
    pub id: Uuid,
    pub provider: String,
    pub name: String,
    /// Scrubbed (secret-free) provider configuration.
    pub config: Value,
    pub secret_ref: Option<Uuid>,
    pub status: ConnectionStatus,
    /// Bounded, scrubbed last health probe result.
    pub health: Value,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Input to create one connection row (config already scrubbed).
#[derive(Clone, Debug, PartialEq)]
pub struct NewConnection {
    pub provider: String,
    pub name: String,
    pub config: Value,
    pub secret_ref: Option<Uuid>,
    pub status: ConnectionStatus,
    pub health: Value,
}

/// Persistence port for encrypted credentials.
#[async_trait]
pub trait CredentialRepository: Send + Sync {
    /// Insert one encrypted credential. Duplicate `name` is
    /// [`RepoError::Conflict`].
    async fn create(&self, new: NewCredential) -> Result<Credential, RepoError>;

    /// Fetch one row by id.
    async fn get(&self, id: Uuid) -> Result<Option<Credential>, RepoError>;

    /// Fetch one row by (unique) name.
    async fn get_by_name(&self, name: &str) -> Result<Option<Credential>, RepoError>;

    /// Every row, name order.
    async fn list(&self) -> Result<Vec<Credential>, RepoError>;

    /// Delete one row. Returns `false` when it did not exist.
    /// Connections referencing it get `secret_ref = NULL` (FK).
    async fn delete(&self, id: Uuid) -> Result<bool, RepoError>;

    /// Atomic re-encryption write: replaces ciphertext/nonce/
    /// key_version and stamps `rotated_at` only while the stored
    /// `key_version` still equals `expected_key_version`. Returns
    /// `None` when the row is missing or the version guard failed.
    async fn update_encrypted(
        &self,
        id: Uuid,
        ciphertext: &[u8],
        nonce: &[u8],
        key_version: i32,
        expected_key_version: i32,
    ) -> Result<Option<Credential>, RepoError>;

    /// How many credentials sit below `version` (key-retire check).
    async fn count_below_version(&self, version: i32) -> Result<i64, RepoError>;
}

/// Persistence port for connections.
#[async_trait]
pub trait ConnectionRepository: Send + Sync {
    /// Insert one row. Duplicate `(provider, name)` is
    /// [`RepoError::Conflict`].
    async fn create(&self, new: NewConnection) -> Result<Connection, RepoError>;

    /// Fetch one row by id.
    async fn get(&self, id: Uuid) -> Result<Option<Connection>, RepoError>;

    /// Every row, provider/name order.
    async fn list(&self) -> Result<Vec<Connection>, RepoError>;

    /// Full replace of the editable fields. Returns `None` when the
    /// row does not exist.
    async fn update(
        &self,
        id: Uuid,
        provider: &str,
        name: &str,
        config: &Value,
        secret_ref: Option<Uuid>,
        status: ConnectionStatus,
    ) -> Result<Option<Connection>, RepoError>;

    /// Delete one row. Returns `false` when it did not exist.
    async fn delete(&self, id: Uuid) -> Result<bool, RepoError>;

    /// Record a health probe outcome (status + bounded health JSON).
    async fn update_health(
        &self,
        id: Uuid,
        status: ConnectionStatus,
        health: &Value,
    ) -> Result<Option<Connection>, RepoError>;
}
