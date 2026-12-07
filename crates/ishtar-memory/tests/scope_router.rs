//! MEM-02 scope router + read adapter tests.
//!
//! Runs against the fake sidecar fixture (`tests/fixtures/fake_sidecar.py`)
//! extended with MEM-02 scripting (`__multi__` scope-aware recall and
//! `__fail_*__` recall failures) — no `mem_gods` package or Postgres
//! required; the `memory_scopes` repository is an in-memory fake here
//! (the Postgres implementation is covered in `ishtar-database` tests).
//! Two `--ignored` live tests exercise the real sidecar + installed
//! `mem_gods` through the adapter.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    MemoryPort, MemoryScope, MemoryScopeRepository, RecallRequest, RepoError, ScopeRef,
};
use ishtar_memory::{MemGodsMemoryAdapter, MemoryRouter, RememberParams, Sidecar, SidecarConfig};
use tokio::sync::Mutex;
use uuid::Uuid;

/// In-memory `memory_scopes` stand-in.
#[derive(Default)]
struct InMemoryScopes {
    rows: Mutex<HashMap<ScopeRef, MemoryScope>>,
}

#[async_trait]
impl MemoryScopeRepository for InMemoryScopes {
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

fn python() -> String {
    std::env::var("MEM_GODS_PYTHON").unwrap_or_else(|_| "python".to_owned())
}

fn fake_sidecar_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_sidecar.py")
}

fn real_sidecar_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../integrations/mem-gods/sidecar.py")
}

fn temp_root(tag: &str) -> PathBuf {
    let root = std::env::temp_dir().join(format!(
        "ishtar-mem02-{tag}-{}-{}",
        std::process::id(),
        Uuid::now_v7()
    ));
    let _ = std::fs::remove_dir_all(&root);
    root
}

fn fake_config(root: &Path) -> SidecarConfig {
    SidecarConfig {
        python: python(),
        sidecar: fake_sidecar_path(),
        db_root: root.to_path_buf(),
        request_timeout: Duration::from_secs(3),
        recall_timeout: Duration::from_secs(3),
        handshake_timeout: Duration::from_secs(5),
        handshake_attempts: 3,
        max_restart_attempts: 5,
        restart_backoff_base: Duration::from_millis(20),
        restart_backoff_max: Duration::from_millis(100),
        shutdown_grace: Duration::from_secs(2),
    }
}

fn live_config(root: &Path) -> SidecarConfig {
    let mut config = SidecarConfig::from_env().unwrap_or_default();
    config.python = python();
    config.sidecar = real_sidecar_path();
    config.db_root = root.to_path_buf();
    config.request_timeout = Duration::from_secs(10);
    config.recall_timeout = Duration::from_secs(5);
    config
}

fn make_router(root: &Path) -> (MemoryRouter, Arc<InMemoryScopes>) {
    let scopes = Arc::new(InMemoryScopes::default());
    let router = MemoryRouter::new(root, scopes.clone());
    (router, scopes)
}

async fn start_fake_adapter(tag: &str) -> (MemGodsMemoryAdapter, PathBuf, Uuid) {
    let root = temp_root(tag);
    let (router, _scopes) = make_router(&root);
    let sidecar = Sidecar::start(fake_config(&root)).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "fake sidecar should be healthy, got {:?}",
        sidecar.status().await
    );
    let project_id = Uuid::now_v7();
    (MemGodsMemoryAdapter::new(sidecar, router), root, project_id)
}

fn recall_request(
    project_id: Option<Uuid>,
    query: &str,
    budget_tokens: Option<u64>,
) -> RecallRequest {
    RecallRequest {
        project_id,
        query: query.to_owned(),
        budget_tokens,
        include_skills: true,
    }
}

#[tokio::test]
async fn global_and_project_paths_are_distinct_and_created_on_demand() {
    let root = temp_root("paths");
    let (router, scopes) = make_router(&root);
    let project_id = Uuid::now_v7();

    let global = router.path_for(ScopeRef::Global).await.expect("global");
    let project = router.ensure_project(project_id).await.expect("project");
    assert_eq!(global, root.join("global").join("memory.db"));
    assert_eq!(
        project,
        root.join("projects")
            .join(project_id.to_string())
            .join("memory.db")
    );
    assert_ne!(global, project);
    assert!(global.parent().expect("parent").is_dir());
    assert!(project.parent().expect("parent").is_dir());

    // Both scopes were mirrored into the repository.
    let listed = scopes.list().await.expect("list scopes");
    assert_eq!(listed.len(), 2);
    assert!(
        scopes
            .get(ScopeRef::Project(project_id))
            .await
            .expect("get project scope")
            .is_some()
    );

    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn recall_merges_global_and_project_deduped_in_order() {
    let (adapter, root, project_id) = start_fake_adapter("merge").await;

    let packet = adapter
        .recall(recall_request(Some(project_id), "__multi__", None))
        .await
        .expect("merged recall");
    assert!(!packet.degraded);
    assert!(packet.warnings.is_empty());
    assert_eq!(
        packet.scopes,
        vec![ScopeRef::Global, ScopeRef::Project(project_id)]
    );
    // T0 agent first, then the explicit skill, then facts by score;
    // the duplicated project fact (id 10) appears once.
    let order: Vec<(&str, i64, &str)> = packet
        .items
        .iter()
        .map(|item| (item.kind.as_str(), item.id, item.scope.as_str()))
        .collect();
    let project_label = ScopeRef::Project(project_id).label();
    assert_eq!(
        order,
        vec![
            ("agent", 1, "global"),
            ("skill", 7, "global"),
            ("fact", 2, "global"),
            ("fact", 11, project_label.as_str()),
            ("fact", 10, project_label.as_str()),
        ]
    );
    assert_eq!(packet.tokens, 50);

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn recall_respects_the_token_budget() {
    let (adapter, root, project_id) = start_fake_adapter("budget").await;

    let packet = adapter
        .recall(recall_request(Some(project_id), "__multi__", Some(25)))
        .await
        .expect("budgeted recall");
    // Greedy fill in merge order: agent(10) + skill(10); the next items
    // (10 tokens each) would overflow 25.
    let ids: Vec<i64> = packet.items.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![1, 7]);
    assert_eq!(packet.tokens, 20);

    let packet = adapter
        .recall(recall_request(Some(project_id), "__multi__", Some(35)))
        .await
        .expect("budgeted recall 35");
    let ids: Vec<i64> = packet.items.iter().map(|item| item.id).collect();
    assert_eq!(ids, vec![1, 7, 2]);
    assert_eq!(packet.tokens, 30);

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn project_failure_degrades_but_keeps_global_results() {
    let (adapter, root, project_id) = start_fake_adapter("project-fail").await;

    let packet = adapter
        .recall(recall_request(Some(project_id), "__fail_project__", None))
        .await
        .expect("degraded recall keeps global");
    assert!(packet.degraded);
    assert_eq!(packet.warnings.len(), 1);
    assert!(
        packet.warnings[0].contains("project recall failed"),
        "warning should name the project failure: {:?}",
        packet.warnings
    );
    assert_eq!(packet.items.len(), 1);
    assert_eq!(packet.items[0].scope, "global");
    assert_eq!(
        packet.scopes,
        vec![ScopeRef::Global, ScopeRef::Project(project_id)]
    );

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn global_failure_degrades_but_keeps_project_results() {
    let (adapter, root, project_id) = start_fake_adapter("global-fail").await;

    let packet = adapter
        .recall(recall_request(Some(project_id), "__fail_global__", None))
        .await
        .expect("degraded recall keeps project");
    assert!(packet.degraded);
    assert_eq!(packet.items.len(), 1);
    assert_eq!(packet.items[0].scope, ScopeRef::Project(project_id).label());

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn all_scopes_failing_is_unavailable() {
    let (adapter, root, project_id) = start_fake_adapter("both-fail").await;

    let err = adapter
        .recall(recall_request(Some(project_id), "__fail_both__", None))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ishtar_core::MemoryError::Unavailable(_)),
        "expected Unavailable, got {err:?}"
    );

    let err = adapter
        .recall(recall_request(None, "__fail_global__", None))
        .await
        .unwrap_err();
    assert!(matches!(err, ishtar_core::MemoryError::Unavailable(_)));

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn skill_list_comes_only_from_the_global_db() {
    let (adapter, root, project_id) = start_fake_adapter("skills").await;

    let skills = adapter.list_skills().await.expect("list skills");
    assert_eq!(skills.len(), 2);
    assert_eq!(skills[0].id, 7);
    assert_eq!(skills[0].trigger_keys, vec!["deploy".to_owned()]);
    assert!(skills[1].retired);

    let skill = adapter
        .get_skill(7)
        .await
        .expect("get skill")
        .expect("skill 7 present");
    assert_eq!(skill.body, "Run the deploy checklist.");
    assert!(!skill.retired);
    assert!(adapter.get_skill(999).await.expect("get missing").is_none());

    // Routing proof: the global DB file was created/consulted; the
    // project DB for this test's project was never touched.
    assert!(adapter.router().global_path().exists());
    assert!(!adapter.router().project_path(project_id).exists());

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn missing_project_db_is_created_empty_and_search_routes_to_project() {
    let (adapter, root, project_id) = start_fake_adapter("missing-db").await;
    let project_db = adapter.router().project_path(project_id);
    assert!(!project_db.exists());

    let items = adapter
        .search(ScopeRef::Project(project_id), "deploys", 5)
        .await
        .expect("search creates the missing DB and answers");
    assert_eq!(items.len(), 1);
    assert_eq!(items[0].scope, ScopeRef::Project(project_id).label());
    assert!(project_db.exists(), "ensure_db created the project DB file");
    assert!(!adapter.router().global_path().exists());

    let fact = adapter
        .get_fact(ScopeRef::Project(project_id), 1)
        .await
        .expect("get fact")
        .expect("fact 1 present");
    assert_eq!(fact.scope, ScopeRef::Project(project_id).label());
    assert!(
        adapter
            .get_fact(ScopeRef::Project(project_id), 999)
            .await
            .expect("get missing fact")
            .is_none()
    );

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn concurrent_recalls_do_not_deadlock() {
    let (adapter, root, project_id) = start_fake_adapter("concurrent").await;

    let mut handles = Vec::new();
    for _ in 0..8 {
        let adapter = adapter.clone();
        handles.push(tokio::spawn(async move {
            adapter
                .recall(recall_request(Some(project_id), "deploys", None))
                .await
        }));
    }
    for handle in handles {
        let packet = handle.await.expect("recall task").expect("recall ok");
        assert_eq!(packet.items.len(), 2); // one global + one project (fake)
        assert!(!packet.degraded);
    }

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_missing_db_is_created_with_schema_v1() {
    let root = temp_root("live-missing");
    let (router, _scopes) = make_router(&root);
    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(sidecar.status().await.is_healthy());
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);
    let project_id = Uuid::now_v7();
    let project_db = adapter.router().project_path(project_id);
    assert!(!project_db.exists());

    let packet = adapter
        .recall(recall_request(Some(project_id), "anything", None))
        .await
        .expect("recall on a fresh project");
    assert!(packet.items.is_empty());
    assert!(!packet.degraded);
    assert!(project_db.exists(), "missing DB created via ensure_db");

    let health = sidecar
        .health(std::slice::from_ref(&project_db))
        .await
        .expect("health");
    assert!(health.ok);
    assert_eq!(health.schema_version, 1);

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_global_recall_includes_t0_agent_state() {
    let root = temp_root("live-t0");
    let (router, _scopes) = make_router(&root);
    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(sidecar.status().await.is_healthy());
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);

    // Creates the global DB (schema v1) via ensure_db.
    let _ = adapter.list_skills().await.expect("ensure global db");
    let global_db = adapter.router().global_path();

    // Seed one agent_state T0 row directly (no sidecar write method
    // exists for agent_state; this mirrors how Mem_Gods itself seeds it).
    let seed_script = root.join("seed_agent_state.py");
    std::fs::write(
        &seed_script,
        "import sqlite3, sys, time\n\
         conn = sqlite3.connect(sys.argv[1])\n\
         conn.execute(\n\
             \"INSERT INTO agent_state (scope, section, key, body, priority, updated_at) \
              VALUES ('global', 'identity', 'self', 'ISHTAR test identity', 1, ?)\",\n\
             (int(time.time() * 1000),),\n\
         )\n\
         conn.commit()\n\
         conn.close()\n",
    )
    .expect("write seed script");
    let seeded = std::process::Command::new(python())
        .arg(&seed_script)
        .arg(&global_db)
        .output()
        .expect("run seed script");
    assert!(
        seeded.status.success(),
        "seed script failed: {}",
        String::from_utf8_lossy(&seeded.stderr)
    );

    let packet = adapter
        .recall(recall_request(None, "identity", None))
        .await
        .expect("global recall");
    let t0 = packet
        .items
        .iter()
        .find(|item| item.kind == "agent")
        .expect("T0 agent item surfaced in global recall");
    assert_eq!(t0.text, "ISHTAR test identity");
    assert!(t0.why.starts_with("T0"), "why should be T0:*, got {t0:?}");
    assert_eq!(packet.items.first().expect("first item").kind, "agent");

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_recall_search_get_fact_and_restart_persistence() {
    let root = temp_root("live-restart");
    let (router, _scopes) = make_router(&root);
    let project_id = Uuid::now_v7();

    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(sidecar.status().await.is_healthy());
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router.clone());
    let db_path = adapter
        .ensure_project(project_id)
        .await
        .expect("ensure project db");

    // Seed through the sidecar write path (writes are MEM-05's port
    // surface; the adapter under test is the read side).
    let remembered = sidecar
        .remember(&RememberParams::new(
            &db_path,
            ScopeRef::Project(project_id).label(),
            "The deploy key rotation happens weekly",
            "fact",
            "mem02-live-seed-1",
        ))
        .await
        .expect("seed fact");
    assert!(remembered.created);
    let fact_id = remembered.item.id;
    sidecar.shutdown().await;

    // Restart: a fresh supervisor + adapter over the same root must
    // still find the fact (DB file + vectors persist on disk).
    let sidecar2 = Sidecar::start(live_config(&root)).await;
    assert!(sidecar2.status().await.is_healthy());
    let adapter2 = MemGodsMemoryAdapter::new(sidecar2.clone(), router);

    let packet = adapter2
        .recall(recall_request(
            Some(project_id),
            "deploy key rotation",
            None,
        ))
        .await
        .expect("live recall after restart");
    assert!(
        packet.items.iter().any(|item| item.id == fact_id),
        "seeded fact should recall after restart, got {:?}",
        packet.items
    );
    assert!(
        packet
            .items
            .iter()
            .all(|item| item.scope == ScopeRef::Project(project_id).label()
                || item.scope == "global")
    );

    let found = adapter2
        .search(ScopeRef::Project(project_id), "deploy key rotation", 5)
        .await
        .expect("live search");
    assert!(found.iter().any(|item| item.id == fact_id));

    let fact = adapter2
        .get_fact(ScopeRef::Project(project_id), fact_id)
        .await
        .expect("live get_fact")
        .expect("seeded fact present");
    assert_eq!(
        fact.statement.as_deref(),
        Some("The deploy key rotation happens weekly")
    );

    let skills = adapter2.list_skills().await.expect("live list skills");
    assert!(skills.iter().all(|skill| skill.id > 0));

    sidecar2.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
