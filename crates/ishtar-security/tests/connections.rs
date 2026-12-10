//! EXT-05 connection/credential service tests (red first) over
//! in-memory fake repositories: scrubbed config, encrypted-at-rest
//! secrets, rotation (secret + key version + retire check), health
//! transitions via an injected HTTP tester, and event hygiene.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use chrono::Utc;
use ishtar_core::ports::{
    Connection, ConnectionRepository, ConnectionStatus, Credential, CredentialRepository,
    EventError, EventStore, NewConnection, NewCredential, RepoError,
};
use ishtar_protocol::{AggregateRef, EventEnvelope};
use ishtar_security::{
    ConnectionPatch, ConnectionService, ConnectionTester, CredentialService, KeyRing, MasterKey,
    NewConnectionInput, ReqwestConnectionTester, SecretString,
};
use serde_json::{Value, json};
use uuid::Uuid;

const SENTINEL: &str = "SENTINEL-SECRET-VALUE-1234";
const SENTINEL2: &str = "SENTINEL-ROTATED-VALUE-9876";

fn key(seed: u8) -> MasterKey {
    MasterKey::from_bytes([seed; 32])
}

#[derive(Default)]
struct FakeCredentials {
    rows: Mutex<HashMap<Uuid, Credential>>,
}

impl FakeCredentials {
    fn row(&self, id: Uuid) -> Credential {
        self.rows.lock().unwrap().get(&id).unwrap().clone()
    }
    fn by_name(&self, name: &str) -> Option<Credential> {
        self.rows
            .lock()
            .unwrap()
            .values()
            .find(|c| c.name == name)
            .cloned()
    }
    fn tamper(&self, id: Uuid) {
        let mut rows = self.rows.lock().unwrap();
        let row = rows.get_mut(&id).unwrap();
        row.ciphertext[0] ^= 0xff;
    }
}

#[async_trait]
impl CredentialRepository for FakeCredentials {
    async fn create(&self, new: NewCredential) -> Result<Credential, RepoError> {
        let mut rows = self.rows.lock().unwrap();
        if rows.values().any(|c| c.name == new.name) {
            return Err(RepoError::Conflict("credential name exists".into()));
        }
        let cred = Credential {
            id: Uuid::now_v7(),
            name: new.name,
            ciphertext: new.ciphertext,
            nonce: new.nonce,
            key_version: new.key_version,
            created_at: Utc::now(),
            rotated_at: None,
        };
        rows.insert(cred.id, cred.clone());
        Ok(cred)
    }
    async fn get(&self, id: Uuid) -> Result<Option<Credential>, RepoError> {
        Ok(self.rows.lock().unwrap().get(&id).cloned())
    }
    async fn get_by_name(&self, name: &str) -> Result<Option<Credential>, RepoError> {
        Ok(self.by_name(name))
    }
    async fn list(&self) -> Result<Vec<Credential>, RepoError> {
        Ok(self.rows.lock().unwrap().values().cloned().collect())
    }
    async fn delete(&self, id: Uuid) -> Result<bool, RepoError> {
        Ok(self.rows.lock().unwrap().remove(&id).is_some())
    }
    async fn update_encrypted(
        &self,
        id: Uuid,
        ciphertext: &[u8],
        nonce: &[u8],
        key_version: i32,
        expected_key_version: i32,
    ) -> Result<Option<Credential>, RepoError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(&id) else {
            return Ok(None);
        };
        if row.key_version != expected_key_version {
            return Ok(None);
        }
        row.ciphertext = ciphertext.to_vec();
        row.nonce = nonce.to_vec();
        row.key_version = key_version;
        row.rotated_at = Some(Utc::now());
        Ok(Some(row.clone()))
    }
    async fn count_below_version(&self, version: i32) -> Result<i64, RepoError> {
        Ok(self
            .rows
            .lock()
            .unwrap()
            .values()
            .filter(|c| c.key_version < version)
            .count() as i64)
    }
}

#[derive(Default)]
struct FakeConnections {
    rows: Mutex<HashMap<Uuid, Connection>>,
}

#[async_trait]
impl ConnectionRepository for FakeConnections {
    async fn create(&self, new: NewConnection) -> Result<Connection, RepoError> {
        let mut rows = self.rows.lock().unwrap();
        if rows
            .values()
            .any(|c| c.provider == new.provider && c.name == new.name)
        {
            return Err(RepoError::Conflict("connection exists".into()));
        }
        let now = Utc::now();
        let conn = Connection {
            id: Uuid::now_v7(),
            provider: new.provider,
            name: new.name,
            config: new.config,
            secret_ref: new.secret_ref,
            status: new.status,
            health: new.health,
            created_at: now,
            updated_at: now,
        };
        rows.insert(conn.id, conn.clone());
        Ok(conn)
    }
    async fn get(&self, id: Uuid) -> Result<Option<Connection>, RepoError> {
        Ok(self.rows.lock().unwrap().get(&id).cloned())
    }
    async fn list(&self) -> Result<Vec<Connection>, RepoError> {
        Ok(self.rows.lock().unwrap().values().cloned().collect())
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
        let mut rows = self.rows.lock().unwrap();
        if rows
            .values()
            .any(|c| c.id != id && c.provider == provider && c.name == name)
        {
            return Err(RepoError::Conflict("connection exists".into()));
        }
        let Some(row) = rows.get_mut(&id) else {
            return Ok(None);
        };
        row.provider = provider.to_owned();
        row.name = name.to_owned();
        row.config = config.clone();
        row.secret_ref = secret_ref;
        row.status = status;
        row.updated_at = Utc::now();
        Ok(Some(row.clone()))
    }
    async fn delete(&self, id: Uuid) -> Result<bool, RepoError> {
        Ok(self.rows.lock().unwrap().remove(&id).is_some())
    }
    async fn update_health(
        &self,
        id: Uuid,
        status: ConnectionStatus,
        health: &Value,
    ) -> Result<Option<Connection>, RepoError> {
        let mut rows = self.rows.lock().unwrap();
        let Some(row) = rows.get_mut(&id) else {
            return Ok(None);
        };
        row.status = status;
        row.health = health.clone();
        row.updated_at = Utc::now();
        Ok(Some(row.clone()))
    }
}

#[derive(Default)]
struct FakeEvents {
    sent: Mutex<Vec<(String, String, Value)>>,
}

impl FakeEvents {
    fn text(&self) -> String {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|(t, agg, data)| format!("{t} {agg} {data}"))
            .collect::<Vec<_>>()
            .join("\n")
    }
    fn types(&self) -> Vec<String> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _, _)| t.clone())
            .collect()
    }
}

#[async_trait]
impl EventStore for FakeEvents {
    async fn append(
        &self,
        draft: ishtar_core::ports::NewEvent,
    ) -> Result<EventEnvelope, EventError> {
        self.sent.lock().unwrap().push((
            draft.r#type.clone(),
            draft.aggregate.id.to_string(),
            draft.data.clone(),
        ));
        Ok(EventEnvelope {
            id: Uuid::now_v7(),
            seq: 1,
            r#type: draft.r#type,
            aggregate: draft.aggregate,
            data: draft.data,
            occurred_at: Utc::now(),
        })
    }
    async fn after(&self, _seq: i64, _limit: usize) -> Result<Vec<EventEnvelope>, EventError> {
        Ok(Vec::new())
    }
}

type RecordedCall = (String, Vec<(String, String)>);

struct FakeTester {
    status: Mutex<u16>,
    calls: Mutex<Vec<RecordedCall>>,
}

impl FakeTester {
    fn new(status: u16) -> Arc<Self> {
        Arc::new(Self {
            status: Mutex::new(status),
            calls: Mutex::new(Vec::new()),
        })
    }
    fn set_status(&self, status: u16) {
        *self.status.lock().unwrap() = status;
    }
}

#[async_trait]
impl ConnectionTester for FakeTester {
    async fn test_http(&self, url: &str, headers: Vec<(String, String)>) -> Result<u16, String> {
        self.calls.lock().unwrap().push((url.to_owned(), headers));
        Ok(*self.status.lock().unwrap())
    }
}

#[allow(dead_code)]
struct Harness {
    credentials: Arc<CredentialService>,
    connections: Arc<ConnectionService>,
    cred_repo: Arc<FakeCredentials>,
    conn_repo: Arc<FakeConnections>,
    events: Arc<FakeEvents>,
    tester: Arc<FakeTester>,
}

fn harness() -> Harness {
    let cred_repo = Arc::new(FakeCredentials::default());
    let conn_repo = Arc::new(FakeConnections::default());
    let events = Arc::new(FakeEvents::default());
    let credentials = Arc::new(
        CredentialService::new(
            cred_repo.clone() as Arc<dyn CredentialRepository>,
            KeyRing::single(key(1), 1).unwrap(),
        )
        .with_events(events.clone() as Arc<dyn EventStore>),
    );
    let tester = FakeTester::new(200);
    let connections = Arc::new(
        ConnectionService::new(
            conn_repo.clone() as Arc<dyn ConnectionRepository>,
            credentials.clone(),
        )
        .with_events(events.clone() as Arc<dyn EventStore>)
        .with_tester(tester.clone() as Arc<dyn ConnectionTester>),
    );
    Harness {
        credentials,
        connections,
        cred_repo,
        conn_repo,
        events,
        tester,
    }
}

fn assert_events_clean(h: &Harness) {
    let text = h.events.text();
    assert!(!text.contains(SENTINEL), "event leaked sentinel: {text}");
    assert!(!text.contains(SENTINEL2), "event leaked sentinel: {text}");
    assert!(
        !text.contains("ciphertext"),
        "event leaked ciphertext: {text}"
    );
    assert!(!text.contains("nonce"), "event leaked nonce: {text}");
    assert!(
        !text.contains("secret_ref"),
        "event leaked secret_ref: {text}"
    );
    assert!(
        !text.contains("_execution_token"),
        "event leaked token: {text}"
    );
    assert!(
        !text.contains("execution_token"),
        "event leaked token: {text}"
    );
}

#[tokio::test]
async fn create_connection_encrypts_secret_and_scrubs_config() {
    let h = harness();
    let conn = h
        .connections
        .create(NewConnectionInput {
            provider: "http".into(),
            name: "hook".into(),
            config: json!({
                "url": "https://example.com/hook",
                "api_key": SENTINEL,
                "password": SENTINEL,
                "_execution_token": SENTINEL,
                "execution_token": SENTINEL,
                "nested": { "authorization": SENTINEL, "keep": 1 }
            }),
            secret: Some(SecretString::from(SENTINEL)),
            status: None,
        })
        .await
        .unwrap();

    assert_eq!(conn.status, ConnectionStatus::Disabled);
    let secret_ref = conn.secret_ref.expect("secret_ref set internally");
    let stored = h.cred_repo.row(secret_ref);
    assert_ne!(stored.ciphertext, SENTINEL.as_bytes());
    assert_eq!(stored.nonce.len(), 12);
    assert_eq!(stored.key_version, 1);
    assert!(!format!("{stored:?}").contains(SENTINEL));

    let cfg_text = conn.config.to_string();
    assert!(!cfg_text.contains(SENTINEL), "config leaked: {cfg_text}");
    assert!(!cfg_text.contains("api_key"), "config leaked: {cfg_text}");
    assert_eq!(conn.config["nested"]["keep"], 1);
    assert!(h.types_contains("connection.created"));
    assert_events_clean(&h);
}

impl Harness {
    fn types_contains(&self, ty: &str) -> bool {
        self.events.types().iter().any(|t| t == ty)
    }
}

#[tokio::test]
async fn standalone_credential_by_name_decrypts_for_secret_resolvers() {
    let h = harness();
    let meta = h
        .credentials
        .create_credential("mcp-token", &SecretString::from(SENTINEL))
        .await
        .unwrap();
    assert_eq!(meta.name, "mcp-token");
    assert_eq!(meta.key_version, 1);
    let opened = h
        .credentials
        .get_decrypted_by_name("mcp-token")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened.expose(), SENTINEL);
    assert!(
        h.credentials
            .get_decrypted_by_name("missing")
            .await
            .unwrap()
            .is_none()
    );

    // Duplicate name is a conflict, never an overwrite.
    let err = h
        .credentials
        .create_credential("mcp-token", &SecretString::from(SENTINEL2))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "conflict");
    assert_events_clean(&h);
}

#[tokio::test]
async fn update_rotates_secret_and_clear_removes_credential() {
    let h = harness();
    let conn = h
        .connections
        .create(NewConnectionInput {
            provider: "http".into(),
            name: "hook".into(),
            config: json!({ "url": "https://example.com/hook" }),
            secret: Some(SecretString::from(SENTINEL)),
            status: None,
        })
        .await
        .unwrap();
    let cred_id = conn.secret_ref.unwrap();

    let updated = h
        .connections
        .update(
            conn.id,
            ConnectionPatch {
                secret: Some(SecretString::from(SENTINEL2)),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(
        updated.secret_ref,
        Some(cred_id),
        "same credential row rotates"
    );
    let opened = h
        .credentials
        .get_decrypted_by_id(cred_id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(opened.expose(), SENTINEL2);
    assert!(h.cred_repo.row(cred_id).rotated_at.is_some());

    let cleared = h
        .connections
        .update(
            conn.id,
            ConnectionPatch {
                clear_secret: true,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(cleared.secret_ref, None);
    assert!(
        h.cred_repo
            .by_name(&format!("connection-{}", conn.id))
            .is_none()
    );
    assert!(
        h.credentials
            .get_decrypted_by_id(cred_id)
            .await
            .unwrap()
            .is_none()
    );
    assert_events_clean(&h);
}

#[tokio::test]
async fn secret_and_key_rotation_with_version_conflict_and_retire_check() {
    let h = harness();
    let a = h
        .credentials
        .create_credential("cred-a", &SecretString::from(SENTINEL))
        .await
        .unwrap();
    let _b = h
        .credentials
        .create_credential("cred-b", &SecretString::from(SENTINEL2))
        .await
        .unwrap();

    // Stale expected version -> version_conflict, nothing written.
    let before = h.cred_repo.row(a.id).ciphertext.clone();
    let err = h
        .credentials
        .rotate_secret(a.id, &SecretString::from("x"), Some(99))
        .await
        .unwrap_err();
    assert_eq!(err.code(), "version_conflict");
    assert_eq!(h.cred_repo.row(a.id).ciphertext, before);

    // Successful secret rotation at the expected version.
    let rotated_meta = h
        .credentials
        .rotate_secret(a.id, &SecretString::from(SENTINEL), Some(1))
        .await
        .unwrap();
    assert!(rotated_meta.rotated_at.is_some());
    assert!(h.types_contains("credential.secret_rotated"));
    assert_eq!(
        h.credentials
            .get_decrypted_by_name("cred-a")
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL
    );

    // Retire before migration: rows still below v2.
    let retire = h.credentials.retire_key_version(2).await.unwrap();
    assert!(!retire.retired);
    assert_eq!(retire.remaining_below, 2);

    // Key rotation re-encrypts every row atomically per row.
    let rotated = h.credentials.rotate_key_version(&key(2), 2).await.unwrap();
    assert_eq!(rotated, 2);
    for meta in h.credentials.list_credentials().await.unwrap() {
        assert_eq!(meta.key_version, 2);
        assert!(meta.rotated_at.is_some());
    }
    assert_ne!(h.cred_repo.row(a.id).ciphertext, before);
    // Old plaintext still readable through the migrated service (new
    // key added to the ring) — and with an explicit {v1, v2} ring.
    assert_eq!(
        h.credentials
            .get_decrypted_by_name("cred-a")
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL
    );
    let window = KeyRing::new(2, [(1, key(1)), (2, key(2))].into_iter().collect()).unwrap();
    let row = h.cred_repo.row(a.id);
    assert_eq!(
        window
            .decrypt_parts(&row.ciphertext, &row.nonce, row.key_version)
            .unwrap()
            .expose(),
        SENTINEL
    );

    // Re-rotating to the same/lower version conflicts and writes nothing.
    let v2_ct = h.cred_repo.row(a.id).ciphertext.clone();
    let err = h
        .credentials
        .rotate_key_version(&key(2), 2)
        .await
        .unwrap_err();
    assert_eq!(err.code(), "version_conflict");
    assert_eq!(h.cred_repo.row(a.id).ciphertext, v2_ct);

    // Retire now succeeds: nothing remains below v2.
    let retire = h.credentials.retire_key_version(2).await.unwrap();
    assert!(retire.retired);
    assert_eq!(retire.remaining_below, 0);
    assert_events_clean(&h);
    assert!(h.types_contains("credential.key_rotated"));
    assert!(
        h.types_contains("credential.rotated") || h.types_contains("credential.secret_rotated")
    );
}

#[tokio::test]
async fn http_test_transitions_health_and_injects_auth_without_leaking() {
    let h = harness();
    let conn = h
        .connections
        .create(NewConnectionInput {
            provider: "http".into(),
            name: "hook".into(),
            config: json!({ "url": "https://example.com/hook" }),
            secret: Some(SecretString::from(SENTINEL)),
            status: None,
        })
        .await
        .unwrap();

    let checked = h.connections.test(conn.id).await.unwrap();
    assert_eq!(checked.status, ConnectionStatus::Connected);
    assert_eq!(checked.health["ok"], json!(true));
    assert_eq!(checked.health["status_code"], json!(200));
    assert!(checked.health["checked_at"].as_str().unwrap().len() > 4);
    {
        let calls = h.tester.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "https://example.com/hook");
        assert_eq!(
            calls[0].1,
            vec![("Authorization".to_owned(), format!("Bearer {SENTINEL}"))]
        );
    }

    h.tester.set_status(401);
    let checked = h.connections.test(conn.id).await.unwrap();
    assert_eq!(checked.status, ConnectionStatus::NeedsAuth);
    assert_eq!(checked.health["ok"], json!(false));
    assert!(!checked.health.to_string().contains(SENTINEL));

    h.tester.set_status(500);
    let checked = h.connections.test(conn.id).await.unwrap();
    assert_eq!(checked.status, ConnectionStatus::Failed);
    assert!(h.types_contains("connection.tested"));
    assert_events_clean(&h);
}

#[tokio::test]
async fn http_test_custom_header_and_tampered_secret_fail_closed() {
    let h = harness();
    let conn = h
        .connections
        .create(NewConnectionInput {
            provider: "http".into(),
            name: "keyhook".into(),
            config: json!({
                "url": "https://example.com/hook",
                "header_name": "X-Api-Key"
            }),
            secret: Some(SecretString::from(SENTINEL)),
            status: None,
        })
        .await
        .unwrap();
    let _ = h.connections.test(conn.id).await.unwrap();
    {
        let calls = h.tester.calls.lock().unwrap();
        assert_eq!(
            calls[0].1,
            vec![("X-Api-Key".to_owned(), SENTINEL.to_owned())],
        );
    }

    // Tampered ciphertext: test fails closed, tester never called again.
    h.cred_repo.tamper(conn.secret_ref.unwrap());
    let checked = h.connections.test(conn.id).await.unwrap();
    assert_eq!(checked.status, ConnectionStatus::Failed);
    assert!(
        checked.health["error"]
            .as_str()
            .unwrap_or_default()
            .contains("secret_unavailable"),
        "{}",
        checked.health
    );
    assert_eq!(h.tester.calls.lock().unwrap().len(), 1);
    assert_events_clean(&h);
}

#[tokio::test]
async fn non_http_provider_test_is_honestly_unavailable() {
    let h = harness();
    let conn = h
        .connections
        .create(NewConnectionInput {
            provider: "opencode".into(),
            name: "local".into(),
            config: json!({}),
            secret: None,
            status: None,
        })
        .await
        .unwrap();
    let checked = h.connections.test(conn.id).await.unwrap();
    assert_eq!(checked.status, ConnectionStatus::Failed);
    assert!(
        checked.health["error"]
            .as_str()
            .unwrap_or_default()
            .contains("provider_unavailable"),
        "{}",
        checked.health
    );
    assert!(h.tester.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn real_http_tester_blocks_loopback_ssrf() {
    let cred_repo = Arc::new(FakeCredentials::default());
    let conn_repo = Arc::new(FakeConnections::default());
    let credentials = Arc::new(CredentialService::new(
        cred_repo as Arc<dyn CredentialRepository>,
        KeyRing::single(key(1), 1).unwrap(),
    ));
    let connections =
        ConnectionService::new(conn_repo as Arc<dyn ConnectionRepository>, credentials)
            .with_tester(Arc::new(ReqwestConnectionTester::new()) as Arc<dyn ConnectionTester>);
    let conn = connections
        .create(NewConnectionInput {
            provider: "http".into(),
            name: "loop".into(),
            config: json!({ "url": "http://127.0.0.1:9/hook" }),
            secret: None,
            status: None,
        })
        .await
        .unwrap();
    let checked = connections.test(conn.id).await.unwrap();
    assert_eq!(checked.status, ConnectionStatus::Failed);
    let error = checked.health["error"].as_str().unwrap_or_default();
    assert!(
        error.contains("ssrf_blocked") || error.to_ascii_lowercase().contains("non-public"),
        "expected SSRF failure, got {error}"
    );
}

#[tokio::test]
async fn validation_and_conflicts_are_stable() {
    let h = harness();
    for bad in [
        NewConnectionInput {
            provider: " ".into(),
            name: "x".into(),
            config: json!({}),
            secret: None,
            status: None,
        },
        NewConnectionInput {
            provider: "http; rm -rf".into(),
            name: "x".into(),
            config: json!({}),
            secret: None,
            status: None,
        },
        NewConnectionInput {
            provider: "http".into(),
            name: " ".into(),
            config: json!({}),
            secret: None,
            status: None,
        },
        NewConnectionInput {
            provider: "http".into(),
            name: "x".into(),
            config: json!(["not", "an", "object"]),
            secret: None,
            status: None,
        },
    ] {
        let err = h.connections.create(bad).await.unwrap_err();
        assert_eq!(err.code(), "validation_error", "{err:?}");
    }

    let input = || NewConnectionInput {
        provider: "http".into(),
        name: "dup".into(),
        config: json!({}),
        secret: None,
        status: None,
    };
    h.connections.create(input()).await.unwrap();
    let err = h.connections.create(input()).await.unwrap_err();
    assert_eq!(err.code(), "conflict");

    let missing = Uuid::now_v7();
    let err = h.connections.test(missing).await.unwrap_err();
    assert_eq!(err.code(), "not_found");
}

#[tokio::test]
async fn remove_connection_deletes_its_credential() {
    let h = harness();
    let conn = h
        .connections
        .create(NewConnectionInput {
            provider: "http".into(),
            name: "gone".into(),
            config: json!({}),
            secret: Some(SecretString::from(SENTINEL)),
            status: None,
        })
        .await
        .unwrap();
    let cred_id = conn.secret_ref.unwrap();
    h.connections.remove(conn.id).await.unwrap();
    assert!(h.cred_repo.rows.lock().unwrap().is_empty());
    assert!(
        h.credentials
            .get_decrypted_by_id(cred_id)
            .await
            .unwrap()
            .is_none()
    );
    let err = h.connections.remove(conn.id).await.unwrap_err();
    assert_eq!(err.code(), "not_found");
    assert_events_clean(&h);
}

#[tokio::test]
async fn secret_shaped_config_keys_are_scrubbed_on_create_and_update() {
    // Important-1 regression: `secret_ref`, `ciphertext`, `nonce`,
    // and `master_key` keys in connection config must never be
    // persisted or rendered — only the generated credential's FK
    // (`connections.secret_ref`, populated from the `secret` field)
    // may reference a secret, never raw config values.
    let h = harness();
    let dirty = json!({
        "url": "https://example.com/hook",
        "secret_ref": "SREF-SENTINEL",
        "ciphertext": "CT-SENTINEL",
        "nonce": "NONCE-SENTINEL",
        "master_key": "MK-SENTINEL",
        "ishtar_master_key": "IMK-SENTINEL",
        "nested": {
            "db_secret_ref": "DB-SREF-SENTINEL",
            "ciphertext": "NESTED-CT-SENTINEL",
            "keep": 1
        }
    });
    let conn = h
        .connections
        .create(NewConnectionInput {
            provider: "http".into(),
            name: "hook".into(),
            config: dirty.clone(),
            secret: Some(SecretString::from(SENTINEL)),
            status: None,
        })
        .await
        .unwrap();

    // The real FK is populated from the generated secret field…
    let cred_id = conn.secret_ref.expect("generated credential ref");
    assert_eq!(
        h.credentials
            .get_decrypted_by_id(cred_id)
            .await
            .unwrap()
            .unwrap()
            .expose(),
        SENTINEL
    );
    // …while every secret-shaped config key/value is gone.
    for text in [
        conn.config.to_string(),
        h.conn_repo
            .rows
            .lock()
            .unwrap()
            .get(&conn.id)
            .unwrap()
            .config
            .to_string(),
    ] {
        for leaked in [
            "SREF-SENTINEL",
            "CT-SENTINEL",
            "NONCE-SENTINEL",
            "MK-SENTINEL",
            "IMK-SENTINEL",
            "DB-SREF-SENTINEL",
            "NESTED-CT-SENTINEL",
            "secret_ref",
            "ciphertext",
            "nonce",
            "master_key",
        ] {
            assert!(!text.contains(leaked), "config leaked {leaked}: {text}");
        }
        assert!(
            text.contains("https://example.com/hook"),
            "keep url: {text}"
        );
    }

    // Update path scrubs the same way.
    let updated = h
        .connections
        .update(
            conn.id,
            ConnectionPatch {
                config: Some(dirty),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let text = updated.config.to_string();
    for leaked in [
        "SREF-SENTINEL",
        "CT-SENTINEL",
        "NONCE-SENTINEL",
        "MK-SENTINEL",
        "secret_ref",
        "ciphertext",
        "nonce",
        "master_key",
    ] {
        assert!(
            !text.contains(leaked),
            "updated config leaked {leaked}: {text}"
        );
    }
    assert_eq!(
        updated.secret_ref,
        Some(cred_id),
        "FK preserved across update"
    );
    assert_events_clean(&h);
    assert!(!h.events.text().contains("SREF-SENTINEL"));
    assert!(!h.events.text().contains("MK-SENTINEL"));
}

// Keep AggregateRef referenced (fake events mirror production shape).
#[allow(dead_code)]
fn _agg(id: Uuid) -> AggregateRef {
    AggregateRef {
        r#type: "connection".to_owned(),
        id,
    }
}
