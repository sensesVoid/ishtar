//! Credential + connection services (EXT-05).
//!
//! [`CredentialService`] owns encryption at rest: plaintext exists
//! only transiently inside a call, ciphertext/nonce/key_version are
//! what reach the repository, and decryption happens only inside
//! the adapter that needs the value (connection HTTP test, MCP
//! secret resolution). [`ConnectionService`] manages connection
//! rows + their optional credential, config scrubbing, and the
//! minimal authenticated HTTP health probe.
//!
//! Rotation: secret rotation re-encrypts one credential under the
//! current key; key rotation re-encrypts every credential under a
//! new key version (per-row atomic writes, `rotated_at` stamped,
//! stale writers get `version_conflict`). Old key versions keep
//! decrypting while retained in the [`KeyRing`] (the migration
//! window); [`CredentialService::retire_key_version`] reports when
//! nothing remains below a version so the old key may be removed
//! from configuration.
//!
//! Events (`connection.*`, `credential.*`) carry ids, provider/
//! name, status, and `secret_configured` only — never secrets,
//! ciphertext, nonces, or secret references. Audit rows (when an
//! audit repository is wired) carry the same safe payload.

use std::sync::{Arc, RwLock};

use async_trait::async_trait;
use chrono::Utc;
use ishtar_core::permission::scrub_execution_token;
use ishtar_core::ports::{
    AuditRepository, Connection, ConnectionRepository, ConnectionStatus, Credential,
    CredentialRepository, EventStore, NewAuditRecord, NewConnection, NewCredential, NewEvent,
    RepoError,
};
use ishtar_protocol::AggregateRef;
use serde_json::{Value, json};
use uuid::Uuid;

use crate::crypto::{CryptoError, KeyRing, encrypt_with_key};
use crate::redact::{bound_scrub, redact_value};
use crate::secrets::{MasterKey, SecretString};

const MAX_PROVIDER_CHARS: usize = 120;
const MAX_NAME_CHARS: usize = 120;
const MAX_SECRET_BYTES: usize = 16 * 1024;
const MAX_ERROR_CHARS: usize = 300;
const HTTP_TEST_TIMEOUT_SECS: u64 = 5;

/// A service failure with a stable machine code (`validation_error`,
/// `not_found`, `conflict`, `version_conflict`, `decrypt_failed`,
/// `provider_unavailable`, …). Messages never carry secrets.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
#[error("{code}: {message}")]
pub struct ConnectionError {
    pub code: String,
    pub message: String,
}

impl ConnectionError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }

    pub fn validation(message: impl Into<String>) -> Self {
        Self::new("validation_error", message)
    }

    pub fn code(&self) -> &str {
        &self.code
    }
}

impl From<RepoError> for ConnectionError {
    fn from(error: RepoError) -> Self {
        match error {
            RepoError::NotFound => ConnectionError::new("not_found", "not found"),
            RepoError::Conflict(message) => ConnectionError::new("conflict", bound(&message)),
            RepoError::VersionConflict { expected, current } => ConnectionError::new(
                "version_conflict",
                format!("version conflict: expected {expected}, current {current}"),
            ),
            RepoError::Validation(message) => ConnectionError::validation(bound(&message)),
            RepoError::Database(_) => ConnectionError::new("internal", "store failed"),
        }
    }
}

impl From<CryptoError> for ConnectionError {
    fn from(error: CryptoError) -> Self {
        ConnectionError::new(error.code(), error.to_string())
    }
}

/// Bound a diagnostic string (300 chars, char-boundary safe).
fn bound(text: &str) -> String {
    text.chars().take(MAX_ERROR_CHARS).collect()
}

fn validate_provider(raw: &str) -> Result<String, ConnectionError> {
    let provider = raw.trim();
    if provider.is_empty()
        || provider.chars().count() > MAX_PROVIDER_CHARS
        || !provider
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(ConnectionError::validation(
            "provider must be 1-120 safe characters (letters, digits, -, _, .)",
        ));
    }
    Ok(provider.to_owned())
}

fn validate_name(raw: &str, field: &str) -> Result<String, ConnectionError> {
    let name = raw.trim();
    if name.is_empty()
        || name.chars().count() > MAX_NAME_CHARS
        || name.chars().any(|c| c.is_control())
    {
        return Err(ConnectionError::validation(format!(
            "{field} must be 1-{MAX_NAME_CHARS} non-control characters"
        )));
    }
    Ok(name.to_owned())
}

fn validate_secret(secret: &SecretString) -> Result<(), ConnectionError> {
    if secret.is_empty() {
        return Err(ConnectionError::validation("secret must not be empty"));
    }
    if secret.len() > MAX_SECRET_BYTES {
        return Err(ConnectionError::validation("secret is too large"));
    }
    Ok(())
}

fn validate_config(config: &Value) -> Result<Value, ConnectionError> {
    if !config.is_object() {
        return Err(ConnectionError::validation("config must be a JSON object"));
    }
    Ok(scrub_config(config))
}

/// Scrub a connection config for storage/rendering: execution
/// tokens and *all* secret-shaped keys removed recursively —
/// `redact_value` (not just `sanitize_config_value`, which
/// preserves `secret_ref` references) drops secret-valued keys
/// plus `ciphertext`, `nonce`, master-key keys, and
/// `secret_ref`/`*_secret_ref` keys. There is no user-supplied
/// `secret_ref` config field: the only secret reference is the
/// generated credential FK populated from the transient
/// `secret` field, never from config.
fn scrub_config(config: &Value) -> Value {
    redact_value(&scrub_execution_token(config))
}

/// Safe credential metadata (never ciphertext/nonce/plaintext).
#[derive(Clone, Debug, PartialEq)]
pub struct CredentialMeta {
    pub id: Uuid,
    pub name: String,
    pub key_version: i32,
    pub created_at: chrono::DateTime<Utc>,
    pub rotated_at: Option<chrono::DateTime<Utc>>,
}

impl From<&Credential> for CredentialMeta {
    fn from(cred: &Credential) -> Self {
        Self {
            id: cred.id,
            name: cred.name.clone(),
            key_version: cred.key_version,
            created_at: cred.created_at,
            rotated_at: cred.rotated_at,
        }
    }
}

/// Outcome of a key-retire check: when `retired` is true nothing
/// remains below `version`, so that old key may be removed from
/// configuration (env/keyring mutation stays an operator action).
#[derive(Clone, Debug, PartialEq)]
pub struct RetireOutcome {
    pub version: i32,
    pub retired: bool,
    pub remaining_below: i64,
}

/// Encrypted credential use cases over [`CredentialRepository`].
pub struct CredentialService {
    repo: Arc<dyn CredentialRepository>,
    keys: RwLock<KeyRing>,
    events: Option<Arc<dyn EventStore>>,
    audit: Option<Arc<dyn AuditRepository>>,
}

impl CredentialService {
    pub fn new(repo: Arc<dyn CredentialRepository>, keys: KeyRing) -> Self {
        Self {
            repo,
            keys: RwLock::new(keys),
            events: None,
            audit: None,
        }
    }

    /// Wire durable events (used when no audit repository is wired).
    pub fn with_events(mut self, events: Arc<dyn EventStore>) -> Self {
        self.events = Some(events);
        self
    }

    /// Wire the audit repository: lifecycle records write an
    /// `audit_logs` row plus the domain event in one transaction.
    pub fn with_audit(mut self, audit: Arc<dyn AuditRepository>) -> Self {
        self.audit = Some(audit);
        self
    }

    fn ring(&self) -> KeyRing {
        self.keys
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn current_key_version(&self) -> i32 {
        self.ring().current_version()
    }

    /// Encrypt and store a new named credential.
    pub async fn create_credential(
        &self,
        name: &str,
        secret: &SecretString,
    ) -> Result<CredentialMeta, ConnectionError> {
        let name = validate_name(name, "name")?;
        validate_secret(secret)?;
        let encrypted = self.ring().encrypt(secret)?;
        let cred = self
            .repo
            .create(NewCredential {
                name,
                ciphertext: encrypted.ciphertext,
                nonce: encrypted.nonce,
                key_version: encrypted.key_version,
            })
            .await?;
        self.emit(
            cred.id,
            "credential.created",
            json!({
                "id": cred.id,
                "name": cred.name,
                "key_version": cred.key_version,
                "secret_configured": true,
            }),
        )
        .await;
        Ok(CredentialMeta::from(&cred))
    }

    /// Metadata for every credential (no ciphertext ever).
    pub async fn list_credentials(&self) -> Result<Vec<CredentialMeta>, ConnectionError> {
        Ok(self
            .repo
            .list()
            .await?
            .iter()
            .map(CredentialMeta::from)
            .collect())
    }

    /// Delete one credential (connections referencing it lose
    /// their secret via the FK `ON DELETE SET NULL`).
    pub async fn delete_credential(&self, id: Uuid) -> Result<(), ConnectionError> {
        let Some(cred) = self.repo.get(id).await? else {
            return Err(ConnectionError::new("not_found", "credential not found"));
        };
        if !self.repo.delete(id).await? {
            return Err(ConnectionError::new("not_found", "credential not found"));
        }
        self.emit(
            id,
            "credential.removed",
            json!({ "id": id, "name": cred.name, "secret_configured": false }),
        )
        .await;
        Ok(())
    }

    /// Decrypt one credential row inside this service only.
    fn decrypt_credential(&self, cred: &Credential) -> Result<SecretString, ConnectionError> {
        Ok(self
            .ring()
            .decrypt_parts(&cred.ciphertext, &cred.nonce, cred.key_version)?)
    }

    /// Resolve a credential by name to its plaintext (adapter use
    /// only — e.g. the MCP secret resolver). `Ok(None)` when no
    /// credential carries that name.
    pub async fn get_decrypted_by_name(
        &self,
        name: &str,
    ) -> Result<Option<SecretString>, ConnectionError> {
        match self.repo.get_by_name(name).await? {
            Some(cred) => Ok(Some(self.decrypt_credential(&cred)?)),
            None => Ok(None),
        }
    }

    /// Resolve a credential by id to its plaintext (adapter use only).
    pub async fn get_decrypted_by_id(
        &self,
        id: Uuid,
    ) -> Result<Option<SecretString>, ConnectionError> {
        match self.repo.get(id).await? {
            Some(cred) => Ok(Some(self.decrypt_credential(&cred)?)),
            None => Ok(None),
        }
    }

    /// Replace a credential's secret (transient plaintext in,
    /// re-encrypted under the current key). When
    /// `expected_key_version` is present and stale, fails with
    /// `version_conflict` and writes nothing.
    pub async fn rotate_secret(
        &self,
        id: Uuid,
        secret: &SecretString,
        expected_key_version: Option<i32>,
    ) -> Result<CredentialMeta, ConnectionError> {
        validate_secret(secret)?;
        let Some(current) = self.repo.get(id).await? else {
            return Err(ConnectionError::new("not_found", "credential not found"));
        };
        if let Some(expected) = expected_key_version
            && expected != current.key_version
        {
            return Err(ConnectionError::new(
                "version_conflict",
                format!(
                    "version conflict: expected {expected}, current {}",
                    current.key_version
                ),
            ));
        }
        let encrypted = self.ring().encrypt(secret)?;
        let updated = self
            .repo
            .update_encrypted(
                id,
                &encrypted.ciphertext,
                &encrypted.nonce,
                encrypted.key_version,
                current.key_version,
            )
            .await?;
        let Some(updated) = updated else {
            return Err(self.stale_or_missing(id).await);
        };
        self.emit(
            id,
            "credential.secret_rotated",
            json!({
                "id": id,
                "name": updated.name,
                "key_version": updated.key_version,
                "secret_configured": true,
            }),
        )
        .await;
        Ok(CredentialMeta::from(&updated))
    }

    /// Re-encrypt every credential under `new_key`/`new_version`.
    /// Rejects when `new_version` is not ahead of every stored
    /// version (`version_conflict`, nothing written). Each row is
    /// one guarded atomic write; on success the in-process ring
    /// gains the new key as current (operators still update
    /// `ISHTAR_MASTER_KEY*`/keyring to match). Returns the count.
    pub async fn rotate_key_version(
        &self,
        new_key: &MasterKey,
        new_version: i32,
    ) -> Result<u64, ConnectionError> {
        if new_version < 1 {
            return Err(ConnectionError::validation(
                "new key version must be at least 1",
            ));
        }
        let rows = self.repo.list().await?;
        if let Some(current) = rows.iter().map(|r| r.key_version).max()
            && new_version <= current
        {
            return Err(ConnectionError::new(
                "version_conflict",
                format!(
                    "version conflict: new key version {new_version} must exceed current {current}"
                ),
            ));
        }
        let mut rotated: Vec<Credential> = Vec::with_capacity(rows.len());
        for row in &rows {
            let plaintext = self.decrypt_credential(row)?;
            let encrypted = encrypt_with_key(new_key, new_version, &plaintext)?;
            let updated = self
                .repo
                .update_encrypted(
                    row.id,
                    &encrypted.ciphertext,
                    &encrypted.nonce,
                    new_version,
                    row.key_version,
                )
                .await?;
            let Some(updated) = updated else {
                return Err(self.stale_or_missing(row.id).await);
            };
            rotated.push(updated);
        }
        {
            let mut guard = self
                .keys
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.add_key(new_version, new_key.clone());
            guard.activate(new_version);
        }
        for cred in &rotated {
            self.emit(
                cred.id,
                "credential.key_rotated",
                json!({
                    "id": cred.id,
                    "name": cred.name,
                    "key_version": cred.key_version,
                    "secret_configured": true,
                }),
            )
            .await;
        }
        Ok(rotated.len() as u64)
    }

    /// Check whether key `version` may be retired: true only when
    /// no credential remains below it.
    pub async fn retire_key_version(&self, version: i32) -> Result<RetireOutcome, ConnectionError> {
        if version < 1 {
            return Err(ConnectionError::validation("version must be at least 1"));
        }
        let remaining_below = self.repo.count_below_version(version).await?;
        Ok(RetireOutcome {
            version,
            retired: remaining_below == 0,
            remaining_below,
        })
    }

    async fn stale_or_missing(&self, id: Uuid) -> ConnectionError {
        match self.repo.get(id).await {
            Ok(Some(current)) => ConnectionError::new(
                "version_conflict",
                format!(
                    "version conflict: credential is now at key version {}",
                    current.key_version
                ),
            ),
            _ => ConnectionError::new("not_found", "credential not found"),
        }
    }

    async fn emit(&self, credential_id: Uuid, r#type: &str, data: Value) {
        let data = redact_value(&scrub_execution_token(&data));
        let event = NewEvent::new(
            r#type.to_owned(),
            AggregateRef {
                r#type: "credential".to_owned(),
                id: credential_id,
            },
            data.clone(),
        );
        if let Some(audit) = &self.audit {
            let _ = audit
                .record(
                    NewAuditRecord {
                        actor_type: "system".to_owned(),
                        actor_id: None,
                        action: r#type.to_owned(),
                        target_type: "credential".to_owned(),
                        target_id: Some(credential_id.to_string()),
                        payload: data,
                    },
                    event,
                )
                .await;
            return;
        }
        if let Some(events) = &self.events {
            let _ = events.append(event).await;
        }
    }
}

/// Input to create a connection. `secret` (when present) is
/// encrypted into a generated credential and referenced by id —
/// it is never stored in `config`.
#[derive(Clone, Debug, Default)]
pub struct NewConnectionInput {
    pub provider: String,
    pub name: String,
    pub config: Value,
    pub secret: Option<SecretString>,
    pub status: Option<ConnectionStatus>,
}

/// Patch for updating a connection. `secret: Some(..)` rotates or
/// installs the credential; `clear_secret: true` (with no secret)
/// removes it.
#[derive(Clone, Debug, Default)]
pub struct ConnectionPatch {
    pub provider: Option<String>,
    pub name: Option<String>,
    pub config: Option<Value>,
    pub secret: Option<SecretString>,
    pub clear_secret: bool,
    pub status: Option<ConnectionStatus>,
}

/// Performs the minimal authenticated HTTP probe for a connection
/// test. Production implementation: [`ReqwestConnectionTester`]
/// (SSRF-validated URL, redirects never followed, 5 s timeout,
/// response body never read/returned). Tests inject fakes.
#[async_trait]
pub trait ConnectionTester: Send + Sync {
    /// Returns the HTTP status code, or a bounded coded error
    /// string (e.g. `ssrf_blocked`) — never a response body.
    async fn test_http(&self, url: &str, headers: Vec<(String, String)>) -> Result<u16, String>;
}

/// Production HTTP tester: validates the URL with the shared SSRF
/// guard (`ishtar_tools::validate_public_url`) before issuing one
/// GET; redirects are never followed by the client, so a 3xx is
/// reported as its status code rather than silently chased.
pub struct ReqwestConnectionTester {
    client: reqwest::Client,
}

impl ReqwestConnectionTester {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(std::time::Duration::from_secs(HTTP_TEST_TIMEOUT_SECS))
            .user_agent("ISHTAR connection test")
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self { client }
    }
}

impl Default for ReqwestConnectionTester {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl ConnectionTester for ReqwestConnectionTester {
    async fn test_http(&self, url: &str, headers: Vec<(String, String)>) -> Result<u16, String> {
        let validated = ishtar_tools::validate_public_url(url)
            .await
            .map_err(|error| error.code().to_owned())?;
        let mut request = self.client.get(validated.as_str());
        for (name, value) in &headers {
            request = request.header(name.as_str(), value.as_str());
        }
        let response = request
            .send()
            .await
            .map_err(|_| "request_failed".to_owned())?;
        Ok(response.status().as_u16())
    }
}

/// Connection use cases over [`ConnectionRepository`] +
/// [`CredentialService`].
pub struct ConnectionService {
    repo: Arc<dyn ConnectionRepository>,
    credentials: Arc<CredentialService>,
    events: Option<Arc<dyn EventStore>>,
    audit: Option<Arc<dyn AuditRepository>>,
    tester: Arc<dyn ConnectionTester>,
}

impl ConnectionService {
    pub fn new(repo: Arc<dyn ConnectionRepository>, credentials: Arc<CredentialService>) -> Self {
        Self {
            repo,
            credentials,
            events: None,
            audit: None,
            tester: Arc::new(ReqwestConnectionTester::new()),
        }
    }

    pub fn with_events(mut self, events: Arc<dyn EventStore>) -> Self {
        self.events = Some(events);
        self
    }

    pub fn with_audit(mut self, audit: Arc<dyn AuditRepository>) -> Self {
        self.audit = Some(audit);
        self
    }

    /// Inject the HTTP tester (tests; production uses the default
    /// SSRF-validated reqwest tester).
    pub fn with_tester(mut self, tester: Arc<dyn ConnectionTester>) -> Self {
        self.tester = tester;
        self
    }

    /// Create a connection, encrypting `secret` (when given) into
    /// a generated credential first.
    pub async fn create(&self, input: NewConnectionInput) -> Result<Connection, ConnectionError> {
        let provider = validate_provider(&input.provider)?;
        let name = validate_name(&input.name, "name")?;
        let config = match &input.config {
            Value::Null => json!({}),
            other => validate_config(other)?,
        };
        let status = input.status.unwrap_or(ConnectionStatus::Disabled);
        if let Some(secret) = &input.secret {
            validate_secret(secret)?;
        }
        let mut created_credential: Option<Uuid> = None;
        let mut secret_ref: Option<Uuid> = None;
        if let Some(secret) = &input.secret {
            let meta = self
                .credentials
                .create_credential(&format!("connection-{}", Uuid::now_v7()), secret)
                .await?;
            created_credential = Some(meta.id);
            secret_ref = Some(meta.id);
        }
        let created = self
            .repo
            .create(NewConnection {
                provider: provider.clone(),
                name: name.clone(),
                config,
                secret_ref,
                status,
                health: json!({}),
            })
            .await;
        let conn = match created {
            Ok(conn) => conn,
            Err(error) => {
                if let Some(cred_id) = created_credential {
                    let _ = self.credentials.delete_credential(cred_id).await;
                }
                return Err(ConnectionError::from(error));
            }
        };
        self.emit_connection(&conn, "connection.created").await;
        Ok(conn)
    }

    pub async fn get(&self, id: Uuid) -> Result<Connection, ConnectionError> {
        match self.repo.get(id).await? {
            Some(conn) => Ok(conn),
            None => Err(ConnectionError::new("not_found", "connection not found")),
        }
    }

    pub async fn list(&self) -> Result<Vec<Connection>, ConnectionError> {
        Ok(self.repo.list().await?)
    }

    /// Apply a patch. A supplied `secret` rotates the existing
    /// credential in place (or creates one); `clear_secret`
    /// without a secret deletes the credential after the update.
    pub async fn update(
        &self,
        id: Uuid,
        patch: ConnectionPatch,
    ) -> Result<Connection, ConnectionError> {
        let current = self.get(id).await?;
        let provider = match &patch.provider {
            Some(raw) => validate_provider(raw)?,
            None => current.provider.clone(),
        };
        let name = match &patch.name {
            Some(raw) => validate_name(raw, "name")?,
            None => current.name.clone(),
        };
        let config = match &patch.config {
            Some(value) => validate_config(value)?,
            None => current.config.clone(),
        };
        let status = patch.status.unwrap_or(current.status);

        let mut secret_ref = current.secret_ref;
        let mut credential_to_delete: Option<Uuid> = None;
        if let Some(secret) = &patch.secret {
            validate_secret(secret)?;
            match current.secret_ref {
                Some(cred_id) => {
                    self.credentials
                        .rotate_secret(cred_id, secret, None)
                        .await?;
                    secret_ref = Some(cred_id);
                }
                None => {
                    let meta = self
                        .credentials
                        .create_credential(&format!("connection-{id}"), secret)
                        .await?;
                    secret_ref = Some(meta.id);
                }
            }
        } else if patch.clear_secret {
            credential_to_delete = current.secret_ref;
            secret_ref = None;
        }

        let updated = self
            .repo
            .update(id, &provider, &name, &config, secret_ref, status)
            .await?;
        let Some(updated) = updated else {
            return Err(ConnectionError::new("not_found", "connection not found"));
        };
        if let Some(cred_id) = credential_to_delete
            && secret_ref != Some(cred_id)
        {
            let _ = self.credentials.delete_credential(cred_id).await;
        }
        self.emit_connection(&updated, "connection.updated").await;
        Ok(updated)
    }

    /// Remove a connection and its credential (when present).
    pub async fn remove(&self, id: Uuid) -> Result<(), ConnectionError> {
        let current = self.get(id).await?;
        if !self.repo.delete(id).await? {
            return Err(ConnectionError::new("not_found", "connection not found"));
        }
        if let Some(cred_id) = current.secret_ref {
            let _ = self.credentials.delete_credential(cred_id).await;
        }
        self.emit_connection(&current, "connection.removed").await;
        Ok(())
    }

    /// Minimal authenticated probe. Only the `http` provider is
    /// implemented; others fail honestly with
    /// `provider_unavailable` (never an invented backend). The
    /// decrypted secret is used only to build the probe header
    /// inside this call. Health is bounded/scrubbed and stored;
    /// the response body is never read or returned.
    pub async fn test(&self, id: Uuid) -> Result<Connection, ConnectionError> {
        let conn = self.get(id).await?;
        let checked_at = Utc::now().to_rfc3339();
        if conn.provider != "http" {
            return self
                .record_health(
                    &conn,
                    ConnectionStatus::Failed,
                    json!({
                        "checked_at": checked_at,
                        "ok": false,
                        "status_code": null,
                        "error": "provider_unavailable",
                    }),
                )
                .await;
        }
        let Some(url) = conn.config["url"].as_str().filter(|u| !u.trim().is_empty()) else {
            return self
                .record_health(
                    &conn,
                    ConnectionStatus::Failed,
                    json!({
                        "checked_at": checked_at,
                        "ok": false,
                        "status_code": null,
                        "error": "missing_url",
                    }),
                )
                .await;
        };
        let url = url.to_owned();

        let mut headers: Vec<(String, String)> = Vec::new();
        let mut sentinels: Vec<String> = Vec::new();
        if let Some(cred_id) = conn.secret_ref {
            let decrypted = self.credentials.get_decrypted_by_id(cred_id).await;
            match decrypted {
                Ok(Some(secret)) => {
                    let header_name = conn.config["header_name"]
                        .as_str()
                        .filter(|name| is_valid_header_name(name))
                        .unwrap_or("Authorization")
                        .to_owned();
                    let value = if header_name.eq_ignore_ascii_case("Authorization") {
                        let raw = secret.expose();
                        if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("Bearer ") {
                            raw.to_owned()
                        } else {
                            format!("Bearer {raw}")
                        }
                    } else {
                        secret.expose().to_owned()
                    };
                    sentinels.push(secret.expose().to_owned());
                    headers.push((header_name, value));
                }
                _ => {
                    return self
                        .record_health(
                            &conn,
                            ConnectionStatus::Failed,
                            json!({
                                "checked_at": checked_at,
                                "ok": false,
                                "status_code": null,
                                "error": "secret_unavailable",
                            }),
                        )
                        .await;
                }
            }
        }

        let sentinel_refs: Vec<&str> = sentinels.iter().map(String::as_str).collect();
        let (status, health) = match self.tester.test_http(&url, headers).await {
            Ok(code) if (200..300).contains(&code) => (
                ConnectionStatus::Connected,
                json!({
                    "checked_at": checked_at,
                    "ok": true,
                    "status_code": code,
                    "error": null,
                }),
            ),
            Ok(code @ (401 | 403)) => (
                ConnectionStatus::NeedsAuth,
                json!({
                    "checked_at": checked_at,
                    "ok": false,
                    "status_code": code,
                    "error": "needs_auth",
                }),
            ),
            Ok(code) => (
                ConnectionStatus::Failed,
                json!({
                    "checked_at": checked_at,
                    "ok": false,
                    "status_code": code,
                    "error": bound_scrub(&format!("http_{code}"), &sentinel_refs, MAX_ERROR_CHARS),
                }),
            ),
            Err(error) => (
                ConnectionStatus::Failed,
                json!({
                    "checked_at": checked_at,
                    "ok": false,
                    "status_code": null,
                    "error": bound_scrub(&error, &sentinel_refs, MAX_ERROR_CHARS),
                }),
            ),
        };
        self.record_health(&conn, status, health).await
    }

    async fn record_health(
        &self,
        conn: &Connection,
        status: ConnectionStatus,
        health: Value,
    ) -> Result<Connection, ConnectionError> {
        let health = redact_value(&scrub_execution_token(&health));
        let updated = self.repo.update_health(conn.id, status, &health).await?;
        let Some(updated) = updated else {
            return Err(ConnectionError::new("not_found", "connection not found"));
        };
        let ok = health["ok"].as_bool().unwrap_or(false);
        let mut tested = connection_event_data(&updated);
        if let Some(object) = tested.as_object_mut() {
            object.insert("ok".to_owned(), json!(ok));
        }
        self.emit(conn.id, "connection.tested", tested).await;
        if status != ConnectionStatus::Connected {
            self.emit_connection(&updated, "connection.failed").await;
        }
        Ok(updated)
    }

    async fn emit_connection(&self, conn: &Connection, r#type: &str) {
        self.emit(conn.id, r#type, connection_event_data(conn))
            .await;
    }

    async fn emit(&self, connection_id: Uuid, r#type: &str, data: Value) {
        let data = redact_value(&scrub_execution_token(&data));
        let event = NewEvent::new(
            r#type.to_owned(),
            AggregateRef {
                r#type: "connection".to_owned(),
                id: connection_id,
            },
            data.clone(),
        );
        if let Some(audit) = &self.audit {
            let _ = audit
                .record(
                    NewAuditRecord {
                        actor_type: "system".to_owned(),
                        actor_id: None,
                        action: r#type.to_owned(),
                        target_type: "connection".to_owned(),
                        target_id: Some(connection_id.to_string()),
                        payload: data,
                    },
                    event,
                )
                .await;
            return;
        }
        if let Some(events) = &self.events {
            let _ = events.append(event).await;
        }
    }
}

/// Allowlisted event payload for a connection: ids/provider/name/
/// status + `secret_configured` only. No config, no secret
/// reference, no ciphertext.
fn connection_event_data(conn: &Connection) -> Value {
    json!({
        "id": conn.id,
        "provider": conn.provider,
        "name": conn.name,
        "status": conn.status.as_str(),
        "secret_configured": conn.secret_ref.is_some(),
    })
}

fn is_valid_header_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}
