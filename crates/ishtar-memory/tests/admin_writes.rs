//! MEM-05 live smoke for [`MemGodsMemoryAdmin`] against the real
//! Mem_Gods sidecar (temp DB root, cleaned up afterwards).
//!
//! Ignored by default: requires Python 3.12 with `mem_gods`
//! installed. Run with
//! `cargo test -p ishtar-memory --test admin_writes -- --ignored`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    MemoryScope, MemoryScopeRepository, MemoryWritePort, RepoError, ScopeRef,
};
use ishtar_memory::{
    MemGodsMemoryAdapter, MemGodsMemoryAdmin, MemoryRouter, Sidecar, SidecarConfig,
};
use tokio::sync::Mutex;
use uuid::Uuid;

#[derive(Default)]
struct FakeScopes {
    rows: Mutex<HashMap<ScopeRef, MemoryScope>>,
}

#[async_trait]
impl MemoryScopeRepository for FakeScopes {
    async fn get(&self, scope: ScopeRef) -> Result<Option<MemoryScope>, RepoError> {
        Ok(self.rows.lock().await.get(&scope).cloned())
    }

    async fn ensure(&self, scope: ScopeRef, db_path: &Path) -> Result<MemoryScope, RepoError> {
        let mut rows = self.rows.lock().await;
        let entry = rows.entry(scope).or_insert_with(|| MemoryScope {
            id: Uuid::now_v7(),
            scope,
            db_path: db_path.to_string_lossy().into_owned(),
            created_at: DateTime::<Utc>::from_timestamp(0, 0).expect("epoch"),
        });
        entry.db_path = db_path.to_string_lossy().into_owned();
        Ok(entry.clone())
    }

    async fn list(&self) -> Result<Vec<MemoryScope>, RepoError> {
        Ok(self.rows.lock().await.values().cloned().collect())
    }
}

fn real_sidecar_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../integrations/mem-gods/sidecar.py")
}

fn python() -> String {
    std::env::var("MEM_GODS_PYTHON").unwrap_or_else(|_| "python".to_owned())
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods installed"]
async fn live_admin_writes_round_trip() {
    let root = std::env::temp_dir().join(format!(
        "ishtar-mem05-live-{}-{}",
        std::process::id(),
        Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&root);

    let mut config = SidecarConfig::from_env().unwrap_or_default();
    config.python = python();
    config.sidecar = real_sidecar_path();
    config.db_root = root.clone();
    config.request_timeout = Duration::from_secs(10);
    config.recall_timeout = Duration::from_secs(5);

    let sidecar = Sidecar::start(config).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "live sidecar should start healthy, got {:?}",
        sidecar.status().await
    );

    let scopes: Arc<dyn MemoryScopeRepository> = Arc::new(FakeScopes::default());
    let router = MemoryRouter::new(&root, scopes);
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);
    let admin = MemGodsMemoryAdmin::new(adapter);

    // remember + sidecar idempotent replay.
    let remembered = admin
        .remember(
            ScopeRef::Global,
            "The deploy reviews happen on Tuesdays",
            "fact",
            Some("user"),
            "live-admin-remember-1",
        )
        .await
        .expect("live remember");
    assert!(remembered.created);
    let fact_id = remembered.item.id;
    assert_eq!(
        remembered.item.statement.as_deref(),
        Some("The deploy reviews happen on Tuesdays")
    );

    let replay = admin
        .remember(
            ScopeRef::Global,
            "The deploy reviews happen on Tuesdays",
            "fact",
            Some("user"),
            "live-admin-remember-1",
        )
        .await
        .expect("live remember replay");
    assert!(!replay.created);
    assert_eq!(replay.item.id, fact_id);

    // correct retires the old fact reversibly.
    let corrected = admin
        .correct(
            ScopeRef::Global,
            fact_id,
            "The deploy reviews happen on Thursdays",
            "user",
            "live-admin-correct-1",
        )
        .await
        .expect("live correct");
    let new_id = corrected.item.id;
    assert_ne!(new_id, fact_id);
    assert!(matches!(
        corrected.outcome.as_str(),
        "corrected" | "superseded"
    ));

    let old = admin
        .get_fact(ScopeRef::Global, fact_id)
        .await
        .expect("live get old")
        .expect("old fact exists");
    assert!(old.tx_to.is_some(), "old belief retired by correction");

    // reverse restores the old belief.
    admin
        .reverse(ScopeRef::Global, fact_id, "user")
        .await
        .expect("live reverse");
    let restored = admin
        .get_fact(ScopeRef::Global, fact_id)
        .await
        .expect("live get restored")
        .expect("old fact exists");
    assert!(restored.tx_to.is_none(), "reverse clears tx_to");

    // archive hides the challenger; reverse brings it back.
    admin
        .archive(ScopeRef::Global, new_id, "user")
        .await
        .expect("live archive");
    let archived = admin
        .get_fact(ScopeRef::Global, new_id)
        .await
        .expect("live get archived")
        .expect("new fact exists");
    assert!(archived.tx_to.is_some(), "archive sets tx_to");

    admin
        .reverse(ScopeRef::Global, new_id, "user")
        .await
        .expect("live reverse archive");
    let back = admin
        .get_fact(ScopeRef::Global, new_id)
        .await
        .expect("live get back")
        .expect("new fact exists");
    assert!(back.tx_to.is_none());

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
