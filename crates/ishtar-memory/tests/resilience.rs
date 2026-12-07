//! MEM-06 degradation and restart tests.
//!
//! Scenario matrix (Phase 3 plan, MEM-06) mapped to tests here and in
//! `crates/ishtar-api/tests/memory_degradation.rs`:
//!
//! | Scenario | Where |
//! |---|---|
//! | Sidecar missing at startup | `missing_sidecar_at_startup_*` (here) + API chat tests |
//! | Sidecar crashes mid-recall | `crash_mid_recall_*` (fake `__crash__`) |
//! | Sidecar hangs | `hang_times_out_*` (fake `__hang__`) |
//! | Global DB locked / project DB corrupted | `corrupted_*` (fake, always run) + live lock/corrupt tests |
//! | Disk full on write | live unwritable-scope test (here) + API 502/no-audit test |
//! | Restart API / machine | `sidecar_restart_*` (fake) + API restart test + live restart test |
//! | Concurrent recall + write | `concurrent_*` (fake) + live WAL test |
//! | Bounded restart, no unbounded retry, no panic | `exhausted_restarts_*` (die-flag script) |
//! | `ready` degraded (not unavailable) on project-only failure | live corrupt test (adapter probe) + API route tests |
//!
//! Always-run tests use the fake sidecar fixture (extended in MEM-06 with
//! corrupted-DB scripting). Live tests use the real `mem_gods` sidecar
//! and are `#[ignore]`d like the MEM-01/02/05 live smokes; run them with
//! `cargo test -p ishtar-memory --test resilience -- --ignored`.
//!
//! Tests in this binary serialise on one lock: they spawn Python child
//! processes and exercise kill/lock/corruption paths, and serial
//! execution keeps Windows process startup from starving deadlines.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{
    MemoryPort, MemoryReadiness, MemoryScope, MemoryScopeRepository, MemoryWritePort,
    RecallRequest, RepoError, ScopeRef,
};
use ishtar_memory::{
    MemGodsMemoryAdapter, MemGodsMemoryAdmin, MemoryRouter, Sidecar, SidecarConfig, SidecarStatus,
};
use tokio::sync::Mutex;
use uuid::Uuid;

/// One test at a time (see module docs).
static SERIAL: std::sync::OnceLock<Mutex<()>> = std::sync::OnceLock::new();

async fn serial_guard() -> tokio::sync::MutexGuard<'static, ()> {
    SERIAL.get_or_init(|| Mutex::new(())).lock().await
}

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
        "ishtar-mem06-{tag}-{}-{}",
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

fn die_config(root: &Path, script: &Path) -> SidecarConfig {
    SidecarConfig {
        python: python(),
        sidecar: script.to_path_buf(),
        db_root: root.to_path_buf(),
        request_timeout: Duration::from_secs(3),
        recall_timeout: Duration::from_secs(2),
        handshake_timeout: Duration::from_secs(5),
        handshake_attempts: 2,
        // MEM-06 point: restart attempts are bounded (2), then the
        // supervisor stays Unavailable until manual_retry.
        max_restart_attempts: 2,
        restart_backoff_base: Duration::from_millis(10),
        restart_backoff_max: Duration::from_millis(20),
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

fn make_router(root: &Path) -> MemoryRouter {
    MemoryRouter::new(root, Arc::new(InMemoryScopes::default()))
}

async fn start_fake_adapter(tag: &str) -> (MemGodsMemoryAdapter, PathBuf, Uuid) {
    let root = temp_root(tag);
    let router = make_router(&root);
    let sidecar = Sidecar::start(fake_config(&root)).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "fake sidecar should be healthy, got {:?}",
        sidecar.status().await
    );
    let project_id = Uuid::now_v7();
    (MemGodsMemoryAdapter::new(sidecar, router), root, project_id)
}

fn recall_request(project_id: Option<Uuid>, query: &str) -> RecallRequest {
    RecallRequest {
        project_id,
        query: query.to_owned(),
        budget_tokens: None,
        include_skills: true,
    }
}

/// Poll `sidecar` with normal recalls until one succeeds or the bounded
/// deadline passes. Returns the successful packet.
async fn recall_until_ok(
    adapter: &MemGodsMemoryAdapter,
    request: &RecallRequest,
    budget: Duration,
) -> ishtar_core::ports::RecallPacket {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        match adapter.recall(request.clone()).await {
            Ok(packet) => return packet,
            Err(err) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "recall did not recover within {budget:?}: {err}"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

const CORRUPT: &[u8] = b"GARBAGE!not-a-database";

// ---------------------------------------------------------------------------
// Sidecar missing at startup
// ---------------------------------------------------------------------------

#[tokio::test]
async fn missing_sidecar_at_startup_fails_fast_and_stays_unavailable() {
    let _serial = serial_guard().await;
    let root = temp_root("missing");
    let router = make_router(&root);
    let mut config = fake_config(&root);
    config.python = "definitely-not-a-python-interpreter-mem06".to_owned();
    config.handshake_attempts = 2;
    config.handshake_timeout = Duration::from_secs(2);
    config.request_timeout = Duration::from_millis(500);
    config.recall_timeout = Duration::from_millis(500);

    // Non-fatal: start() returns a supervisor, never an error/panic.
    let sidecar = Sidecar::start(config).await;
    assert!(matches!(
        sidecar.status().await,
        SidecarStatus::Unavailable(_)
    ));
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);

    let started = tokio::time::Instant::now();
    let err = adapter
        .recall(recall_request(None, "anything"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ishtar_core::MemoryError::Unavailable(_)),
        "{err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "unavailable recall must fail fast, took {:?}",
        started.elapsed()
    );

    assert!(matches!(
        adapter.memory_readiness().await,
        MemoryReadiness::Unavailable(_)
    ));

    // Manual retry against the same broken config is bounded and stays down.
    let started = tokio::time::Instant::now();
    assert!(sidecar.manual_retry().await.is_err());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(matches!(
        sidecar.status().await,
        SidecarStatus::Unavailable(_)
    ));

    sidecar.shutdown().await;
    assert_eq!(sidecar.status().await, SidecarStatus::Stopped);
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Crash mid-recall / hang
// ---------------------------------------------------------------------------

#[tokio::test]
async fn crash_mid_recall_fails_fast_then_supervisor_recovers() {
    let _serial = serial_guard().await;
    let (adapter, root, project_id) = start_fake_adapter("crash").await;

    let started = tokio::time::Instant::now();
    let err = adapter
        .recall(recall_request(Some(project_id), "__crash__"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ishtar_core::MemoryError::Unavailable(_)),
        "in-flight crash must fail Unavailable, got {err:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "crash recall must fail fast, took {:?}",
        started.elapsed()
    );

    // Background restart: the next calls recover on a fresh child within a
    // bounded window — no manual intervention, no panic.
    let packet = recall_until_ok(
        &adapter,
        &recall_request(Some(project_id), "deploys"),
        Duration::from_secs(15),
    )
    .await;
    assert!(!packet.items.is_empty());
    assert!(adapter.sidecar().status().await.is_healthy());

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn hang_times_out_bounded_and_supervisor_stays_usable() {
    let _serial = serial_guard().await;
    let root = temp_root("hang");
    let router = make_router(&root);
    let mut config = fake_config(&root);
    config.recall_timeout = Duration::from_millis(400);
    let sidecar = Sidecar::start(config).await;
    assert!(sidecar.status().await.is_healthy());
    let adapter = MemGodsMemoryAdapter::new(sidecar, router);

    let started = tokio::time::Instant::now();
    let err = adapter
        .recall(recall_request(None, "__hang__"))
        .await
        .unwrap_err();
    // The 400 ms deadline fires; the fake would sleep 30 s. Bounded << 30 s.
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "hung recall must time out bounded, took {:?}",
        started.elapsed()
    );
    assert!(
        matches!(err, ishtar_core::MemoryError::Unavailable(_)),
        "all-scopes timeout surfaces as Unavailable, got {err:?}"
    );
    assert!(adapter.sidecar().status().await.is_healthy());

    let packet = adapter
        .recall(recall_request(None, "deploys"))
        .await
        .expect("recall after timeout");
    assert_eq!(packet.items.len(), 1);

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Bounded restart attempts (no unbounded retry loop)
// ---------------------------------------------------------------------------

/// Script written by the test: serves health/recall normally, but a
/// `__die__` query touches `die.flag` next to the script and exits;
/// every later process sees the flag and exits immediately, so restart
/// handshakes keep failing until the flag is removed.
const DIE_SIDECAR: &str = r#"
import json
import os
import sys
import threading
from pathlib import Path

FLAG = Path(__file__).with_name("die.flag")
_lock = threading.Lock()
ITEM = {
    "kind": "fact", "id": 1, "text": "die-fixture fact", "statement": "die-fixture fact",
    "score": 0.9, "why": "T1", "tokens": 5, "scope": "global", "episode_id": None,
    "subject": None, "predicate": None, "object": None, "salience": None,
    "valid_from": 1000, "valid_to": None, "tx_from": 1000, "tx_to": None,
    "contradicts": None, "superseded_by": None,
}

def send(req_id, result=None, error=None):
    response = {"jsonrpc": "2.0", "id": req_id}
    if error is not None:
        response["error"] = error
    else:
        response["result"] = result
    with _lock:
        sys.stdout.write(json.dumps(response) + "\n")
        sys.stdout.flush()

def handle(request):
    req_id = request.get("id")
    method = request.get("method")
    params = request.get("params") or {}
    if method == "shutdown":
        send(req_id, {"ok": True})
        os._exit(0)
    if params.get("query") == "__die__":
        FLAG.touch()
        os._exit(3)
    if method == "health":
        send(req_id, {"ok": True, "schema_version": 1, "protocol_version": 1,
                      "degraded": False, "dbs": []})
    elif method == "ensure_db":
        path = Path(str(params.get("db_path", "")))
        path.parent.mkdir(parents=True, exist_ok=True)
        created = not path.exists()
        path.touch(exist_ok=True)
        send(req_id, {"ok": True, "created": created, "schema_version": 1})
    elif method == "recall":
        item = dict(ITEM, scope=params.get("scope", "global"))
        send(req_id, {"items": [item], "tokens": item["tokens"], "degraded": False})
    else:
        send(req_id, error={"code": -32601, "message": f"unknown method {method!r}"})

def main():
    if FLAG.exists():
        return 1
    for line in sys.stdin:
        line = line.strip()
        if not line:
            continue
        try:
            request = json.loads(line)
        except ValueError:
            continue
        threading.Thread(target=handle, args=(request,), daemon=True).start()
    return 0

if __name__ == "__main__":
    raise SystemExit(main())
"#;

#[tokio::test]
async fn exhausted_restarts_stay_unavailable_until_manual_retry() {
    let _serial = serial_guard().await;
    let root = temp_root("die");
    std::fs::create_dir_all(&root).expect("create script dir");
    let script = root.join("die_sidecar.py");
    std::fs::write(&script, DIE_SIDECAR).expect("write die sidecar");
    let flag = root.join("die.flag");
    let router = make_router(&root);

    let sidecar = Sidecar::start(die_config(&root, &script)).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "die fixture starts healthy"
    );
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);

    let packet = adapter
        .recall(recall_request(None, "hello"))
        .await
        .expect("recall before death");
    assert_eq!(packet.items.len(), 1);

    // Kill the child mid-recall; every restart attempt now fails handshake
    // (flag present). Exhaustion must be reached in bounded time.
    let err = adapter
        .recall(recall_request(None, "__die__"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ishtar_core::MemoryError::Unavailable(_)),
        "{err:?}"
    );

    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
    loop {
        if matches!(sidecar.status().await, SidecarStatus::Unavailable(_)) {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "restart attempts did not exhaust within 15 s (status {:?})",
            sidecar.status().await
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }

    // Fail-fast while exhausted, and it stays exhausted (no retry loop
    // silently reviving a permanently broken sidecar).
    let started = tokio::time::Instant::now();
    let err = adapter
        .recall(recall_request(None, "hello"))
        .await
        .unwrap_err();
    assert!(matches!(err, ishtar_core::MemoryError::Unavailable(_)));
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "{:?}",
        started.elapsed()
    );
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(matches!(
        sidecar.status().await,
        SidecarStatus::Unavailable(_)
    ));

    // Removing the failure cause + manual retry revives the supervisor.
    assert!(flag.exists(), "die fixture touched its flag");
    std::fs::remove_file(&flag).expect("remove die flag");
    sidecar.manual_retry().await.expect("manual retry recovers");
    assert!(sidecar.status().await.is_healthy());
    let packet = adapter
        .recall(recall_request(None, "hello"))
        .await
        .expect("recall after manual retry");
    assert_eq!(packet.items.len(), 1);

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Corrupted scope databases (fake scripting, always run)
// ---------------------------------------------------------------------------

async fn ensure_both_scope_files(adapter: &MemGodsMemoryAdapter, project_id: Uuid) {
    adapter
        .ensure_project(project_id)
        .await
        .expect("ensure project db");
    adapter.list_skills().await.expect("ensure global db");
    assert!(adapter.router().global_path().exists());
    assert!(adapter.router().project_path(project_id).exists());
}

#[tokio::test]
async fn corrupted_project_db_degrades_recall_and_readiness_then_restores() {
    let _serial = serial_guard().await;
    let (adapter, root, project_id) = start_fake_adapter("corrupt-project").await;
    ensure_both_scope_files(&adapter, project_id).await;
    assert!(matches!(
        adapter.memory_readiness().await,
        MemoryReadiness::Healthy
    ));

    let project_db = adapter.router().project_path(project_id);
    let original = std::fs::read(&project_db).expect("read project db");
    std::fs::write(&project_db, CORRUPT).expect("corrupt project db");

    let packet = adapter
        .recall(recall_request(Some(project_id), "deploys"))
        .await
        .expect("global recall still returns");
    assert!(packet.degraded);
    assert!(
        packet
            .warnings
            .iter()
            .any(|w| w.contains("project recall failed")),
        "warnings: {:?}",
        packet.warnings
    );
    assert!(!packet.items.is_empty());
    assert!(packet.items.iter().all(|item| item.scope == "global"));

    // Readiness: degraded (not unavailable) while global still answers.
    let readiness = adapter.memory_readiness().await;
    assert_eq!(readiness.label(), "degraded", "{readiness:?}");
    assert!(
        readiness
            .detail()
            .contains(&format!("project:{project_id}")),
        "detail should name the project scope: {readiness:?}"
    );
    assert!(
        readiness.detail().contains("file is not a database"),
        "{readiness:?}"
    );

    std::fs::write(&project_db, &original).expect("restore project db");
    let packet = adapter
        .recall(recall_request(Some(project_id), "deploys"))
        .await
        .expect("recall after restore");
    assert!(!packet.degraded);
    assert!(matches!(
        adapter.memory_readiness().await,
        MemoryReadiness::Healthy
    ));

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn corrupted_global_db_degrades_recall_and_readiness() {
    let _serial = serial_guard().await;
    let (adapter, root, project_id) = start_fake_adapter("corrupt-global").await;
    ensure_both_scope_files(&adapter, project_id).await;

    let global_db = adapter.router().global_path();
    let original = std::fs::read(&global_db).expect("read global db");
    std::fs::write(&global_db, CORRUPT).expect("corrupt global db");

    let packet = adapter
        .recall(recall_request(Some(project_id), "deploys"))
        .await
        .expect("project recall still returns");
    assert!(packet.degraded);
    assert!(
        packet
            .warnings
            .iter()
            .any(|w| w.contains("global recall failed")),
        "warnings: {:?}",
        packet.warnings
    );
    let project_label = ScopeRef::Project(project_id).label();
    assert!(!packet.items.is_empty());
    assert!(packet.items.iter().all(|item| item.scope == project_label));

    let readiness = adapter.memory_readiness().await;
    assert_eq!(readiness.label(), "degraded", "{readiness:?}");
    assert!(readiness.detail().contains("global"), "{readiness:?}");

    std::fs::write(&global_db, &original).expect("restore global db");
    assert!(matches!(
        adapter.memory_readiness().await,
        MemoryReadiness::Healthy
    ));

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn all_scopes_corrupt_is_unavailable() {
    let _serial = serial_guard().await;
    let (adapter, root, project_id) = start_fake_adapter("corrupt-both").await;
    ensure_both_scope_files(&adapter, project_id).await;

    std::fs::write(adapter.router().global_path(), CORRUPT).expect("corrupt global");
    std::fs::write(adapter.router().project_path(project_id), CORRUPT).expect("corrupt project");

    let err = adapter
        .recall(recall_request(Some(project_id), "deploys"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, ishtar_core::MemoryError::Unavailable(_)),
        "{err:?}"
    );
    assert!(matches!(
        adapter.memory_readiness().await,
        MemoryReadiness::Unavailable(_)
    ));

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Restart: scopes reopen, recall works (fake; live test proves persistence)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sidecar_restart_reopens_scopes_and_recall_works() {
    let _serial = serial_guard().await;
    let root = temp_root("restart-fake");
    let router = make_router(&root);
    let project_id = Uuid::now_v7();

    let sidecar = Sidecar::start(fake_config(&root)).await;
    assert!(sidecar.status().await.is_healthy());
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router.clone());
    let before = adapter
        .recall(recall_request(Some(project_id), "deploys"))
        .await
        .expect("recall before restart");
    sidecar.shutdown().await;
    assert_eq!(sidecar.status().await, SidecarStatus::Stopped);

    // A fresh supervisor + adapter over the same root (API restart shape).
    let sidecar2 = Sidecar::start(fake_config(&root)).await;
    assert!(sidecar2.status().await.is_healthy());
    let adapter2 = MemGodsMemoryAdapter::new(sidecar2.clone(), router);
    let after = adapter2
        .recall(recall_request(Some(project_id), "deploys"))
        .await
        .expect("recall after restart");
    assert_eq!(before.items.len(), after.items.len());
    assert!(!after.degraded);
    assert!(matches!(
        adapter2.memory_readiness().await,
        MemoryReadiness::Healthy
    ));

    sidecar2.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Concurrent recall + write (fake)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn concurrent_recall_and_writes_complete_without_deadlock() {
    let _serial = serial_guard().await;
    let (adapter, root, project_id) = start_fake_adapter("concurrent-fake").await;
    let _ = adapter.ensure_project(project_id).await;
    let admin = MemGodsMemoryAdmin::new(adapter.clone());

    let mut handles = Vec::new();
    for i in 0..4 {
        let adapter = adapter.clone();
        handles.push(tokio::spawn(async move {
            let _packet = adapter
                .recall(recall_request(Some(project_id), "deploys"))
                .await
                .unwrap_or_else(|err| panic!("concurrent recall {i} failed: {err}"));
        }));
    }
    for i in 0..3 {
        let admin = admin.clone();
        handles.push(tokio::spawn(async move {
            let _written = admin
                .remember(
                    ScopeRef::Global,
                    &format!("concurrent write {i}"),
                    "fact",
                    Some("user"),
                    &format!("mem06-concurrent-{i}"),
                )
                .await
                .unwrap_or_else(|err| panic!("concurrent write {i} failed: {err}"));
        }));
    }
    for handle in handles {
        tokio::time::timeout(Duration::from_secs(15), handle)
            .await
            .expect("concurrent task timed out (possible deadlock)")
            .expect("concurrent task panicked");
    }
    assert!(adapter.sidecar().status().await.is_healthy());

    adapter.sidecar().shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

// ---------------------------------------------------------------------------
// Live tests (real mem_gods sidecar; --ignored by default)
// ---------------------------------------------------------------------------

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_smoke_sequence_correct_archive_and_reverses() {
    let _serial = serial_guard().await;
    let root = temp_root("live-smoke");
    let router = make_router(&root);
    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "{:?}",
        sidecar.status().await
    );
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);
    let admin = MemGodsMemoryAdmin::new(adapter.clone());
    let project_id = Uuid::now_v7();
    let scope = ScopeRef::Project(project_id);

    // Create.
    let remembered = admin
        .remember(
            scope,
            "The smoke hamster cage is blue",
            "fact",
            Some("user"),
            "mem06-smoke-a",
        )
        .await
        .expect("remember A");
    assert!(remembered.created);
    let a_id = remembered.item.id;
    let ids = current_ids(&adapter, scope, "smoke hamster cage").await;
    assert!(ids.contains(&a_id), "A current after create: {ids:?}");

    // Correct: A retired, B current, A gone from current search.
    let corrected = admin
        .correct(
            scope,
            a_id,
            "The smoke hamster cage is green",
            "user",
            "mem06-smoke-b",
        )
        .await
        .expect("correct A->B");
    let b_id = corrected.item.id;
    assert_ne!(b_id, a_id);
    let ids = current_ids(&adapter, scope, "smoke hamster cage").await;
    assert!(
        ids.contains(&b_id) && !ids.contains(&a_id),
        "after correct: {ids:?}"
    );
    let a_after = adapter
        .get_fact(scope, a_id)
        .await
        .expect("get A")
        .expect("A exists");
    assert!(a_after.tx_to.is_some(), "correction retires A reversibly");

    // Reverse the correction separately: A is current again.
    admin
        .reverse(scope, a_id, "user")
        .await
        .expect("reverse correction");
    let a_restored = adapter
        .get_fact(scope, a_id)
        .await
        .expect("get A")
        .expect("A exists");
    assert!(
        a_restored.tx_to.is_none(),
        "reverse correction clears tx_to"
    );

    // Archive B: B gone from current search.
    admin.archive(scope, b_id, "user").await.expect("archive B");
    let ids = current_ids(&adapter, scope, "smoke hamster cage").await;
    assert!(
        !ids.contains(&b_id),
        "B archived gone from current: {ids:?}"
    );

    // Reverse the archive separately: B current again.
    admin
        .reverse(scope, b_id, "user")
        .await
        .expect("reverse archive");
    let ids = current_ids(&adapter, scope, "smoke hamster cage").await;
    assert!(ids.contains(&b_id), "reverse archive restores B: {ids:?}");

    // Final archive mirrors the smoke script's cleaned end state.
    admin
        .archive(scope, b_id, "user")
        .await
        .expect("re-archive B");
    let ids = current_ids(&adapter, scope, "smoke hamster cage").await;
    assert!(!ids.contains(&b_id), "B gone after final archive: {ids:?}");

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

async fn current_ids(adapter: &MemGodsMemoryAdapter, scope: ScopeRef, query: &str) -> Vec<i64> {
    adapter
        .search(scope, query, 10)
        .await
        .expect("search")
        .iter()
        .map(|item| item.id)
        .collect()
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_corrupted_project_db_degrades_then_restores() {
    let _serial = serial_guard().await;
    let root = temp_root("live-corrupt");
    let router = make_router(&root);
    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "{:?}",
        sidecar.status().await
    );
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);
    let admin = MemGodsMemoryAdmin::new(adapter.clone());
    let project_id = Uuid::now_v7();
    let scope = ScopeRef::Project(project_id);

    let global = admin
        .remember(
            ScopeRef::Global,
            "The violet harbor beacon flashes twice nightly",
            "fact",
            Some("user"),
            "mem06-live-corrupt-g",
        )
        .await
        .expect("seed global");
    let project = admin
        .remember(
            scope,
            "The violet harbor keeper winds the beacon clock",
            "fact",
            Some("user"),
            "mem06-live-corrupt-p",
        )
        .await
        .expect("seed project");

    let project_db = adapter.router().project_path(project_id);
    let backup = backup_db_files(&project_db);
    corrupt_db_file(&project_db);

    let packet = adapter
        .recall(recall_request(Some(project_id), "violet harbor beacon"))
        .await
        .expect("global recall still returns");
    assert!(
        packet.degraded,
        "project corruption must degrade: {packet:?}"
    );
    assert!(
        packet
            .items
            .iter()
            .any(|item| item.id == global.item.id && item.scope == "global"),
        "global fact present: {:?}",
        packet.items
    );
    assert!(
        !packet
            .items
            .iter()
            .any(|item| item.id == project.item.id && item.scope == scope.label()),
        "corrupt project fact absent: {:?}",
        packet.items
    );
    let readiness = adapter.memory_readiness().await;
    assert_eq!(readiness.label(), "degraded", "{readiness:?}");
    assert!(
        readiness
            .detail()
            .contains(&format!("project:{project_id}")),
        "{readiness:?}"
    );

    restore_db_files(&project_db, &backup);
    let packet = adapter
        .recall(recall_request(
            Some(project_id),
            "violet harbor beacon keeper",
        ))
        .await
        .expect("recall after restore");
    assert!(!packet.degraded, "recovered packet: {packet:?}");
    assert!(
        packet
            .items
            .iter()
            .any(|item| item.id == project.item.id && item.scope == scope.label()),
        "project fact back after restore: {:?}",
        packet.items
    );
    assert!(matches!(
        adapter.memory_readiness().await,
        MemoryReadiness::Healthy
    ));

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

fn backup_db_files(db_path: &Path) -> Vec<(String, Vec<u8>)> {
    let mut out = Vec::new();
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", db_path.display()));
        if let Ok(bytes) = std::fs::read(&path) {
            out.push((suffix.to_owned(), bytes));
        }
    }
    out
}

fn restore_db_files(db_path: &Path, backup: &[(String, Vec<u8>)]) {
    for suffix in ["", "-wal", "-shm"] {
        let path = PathBuf::from(format!("{}{suffix}", db_path.display()));
        match backup.iter().find(|(held, _)| held == suffix) {
            Some((_, bytes)) => std::fs::write(&path, bytes).expect("restore db file"),
            None => {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
}

fn corrupt_db_file(db_path: &Path) {
    let mut bytes = std::fs::read(db_path).expect("read db to corrupt");
    assert!(bytes.len() >= 8, "db file unexpectedly small");
    bytes[..8].copy_from_slice(b"GARBAGE!");
    std::fs::write(db_path, &bytes).expect("corrupt db header");
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(PathBuf::from(format!("{}{suffix}", db_path.display())));
    }
}

#[cfg(windows)]
#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_locked_global_db_degrades_then_recovers() {
    let _serial = serial_guard().await;
    let root = temp_root("live-lock");
    std::fs::create_dir_all(&root).expect("create lock dir");
    let router = make_router(&root);
    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "{:?}",
        sidecar.status().await
    );
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);
    let admin = MemGodsMemoryAdmin::new(adapter.clone());
    let project_id = Uuid::now_v7();
    let scope = ScopeRef::Project(project_id);

    let global = admin
        .remember(
            ScopeRef::Global,
            "The amber lighthouse keeper oils the lamp",
            "fact",
            Some("user"),
            "mem06-live-lock-g",
        )
        .await
        .expect("seed global");
    let _project = admin
        .remember(
            scope,
            "The amber lighthouse keeper charts the reef",
            "fact",
            Some("user"),
            "mem06-live-lock-p",
        )
        .await
        .expect("seed project");

    // Hold a share-deny lock on the global DB file (Windows): SQLite in
    // the sidecar then cannot open it, exactly like an OS-level lock.
    let lock_script = root.join("lock_db.py");
    std::fs::write(
        &lock_script,
        "import ctypes, sys, time\n\
         from pathlib import Path\n\
         db, ready, release = sys.argv[1], Path(sys.argv[2]), Path(sys.argv[3])\n\
         k = ctypes.windll.kernel32\n\
         k.CreateFileW.argtypes = [ctypes.c_wchar_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p, ctypes.c_uint32, ctypes.c_uint32, ctypes.c_void_p]\n\
         k.CreateFileW.restype = ctypes.c_void_p\n\
         h = k.CreateFileW(db, 0x80000000, 0, None, 3, 0, None)\n\
         if h is None or h == ctypes.c_void_p(-1).value:\n\
         \x20   sys.exit(2)\n\
         ready.write_text('locked')\n\
         deadline = time.time() + 120\n\
         while time.time() < deadline and not release.exists():\n\
         \x20   time.sleep(0.05)\n\
         k.CloseHandle(ctypes.c_void_p(h))\n",
    )
    .expect("write lock helper");
    let ready_file = root.join("locked.ready");
    let release_file = root.join("locked.release");
    let global_db = adapter.router().global_path();
    let mut helper = std::process::Command::new(python())
        .arg(&lock_script)
        .arg(&global_db)
        .arg(&ready_file)
        .arg(&release_file)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("spawn lock helper");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while !ready_file.exists() {
        assert!(
            helper.try_wait().expect("poll lock helper").is_none(),
            "lock helper exited before locking"
        );
        assert!(
            tokio::time::Instant::now() < deadline,
            "lock helper did not lock the global DB within 10 s"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let packet = adapter
        .recall(recall_request(Some(project_id), "amber lighthouse keeper"))
        .await
        .expect("project recall still returns while global is locked");
    assert!(packet.degraded, "locked global must degrade: {packet:?}");
    assert!(
        packet
            .warnings
            .iter()
            .any(|w| w.contains("global recall failed")),
        "warnings: {:?}",
        packet.warnings
    );
    assert!(
        packet.items.iter().any(|item| item.scope == scope.label()),
        "project item present: {:?}",
        packet.items
    );
    assert_eq!(adapter.memory_readiness().await.label(), "degraded");

    std::fs::write(&release_file, "go").expect("release lock helper");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        if let Some(status) = helper.try_wait().expect("poll lock helper") {
            assert!(status.success(), "lock helper failed: {status}");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "lock helper did not exit"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let packet = adapter
        .recall(recall_request(
            Some(project_id),
            "amber lighthouse keeper lamp",
        ))
        .await
        .expect("recall after lock release");
    assert!(!packet.degraded, "recovered packet: {packet:?}");
    assert!(
        packet
            .items
            .iter()
            .any(|item| item.id == global.item.id && item.scope == "global"),
        "global fact back after release: {:?}",
        packet.items
    );
    assert!(matches!(
        adapter.memory_readiness().await,
        MemoryReadiness::Healthy
    ));

    let _ = helper.kill();
    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_unwritable_scope_write_fails_and_other_scope_works() {
    let _serial = serial_guard().await;
    let root = temp_root("live-diskfull");
    std::fs::create_dir_all(&root).expect("create root");
    // Disk-full proxy: a regular file where the global scope *directory*
    // belongs makes the global scope unwritable without filling a disk.
    std::fs::write(root.join("global"), b"blocker").expect("write blocking file");
    let router = make_router(&root);
    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "{:?}",
        sidecar.status().await
    );
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);
    let admin = MemGodsMemoryAdmin::new(adapter.clone());
    let project_id = Uuid::now_v7();
    let scope = ScopeRef::Project(project_id);

    let err = admin
        .remember(
            ScopeRef::Global,
            "The copper ferry schedule changes in spring",
            "fact",
            Some("user"),
            "mem06-live-full-g",
        )
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            ishtar_core::MemoryError::Unavailable(_) | ishtar_core::MemoryError::Storage(_)
        ),
        "unwritable write must fail cleanly, got {err:?}"
    );
    // No partial state: no global DB file materialised under the blocker,
    // and the supervisor is still healthy for other scopes.
    assert!(!root.join("global").join("memory.db").exists());
    assert!(sidecar.status().await.is_healthy());

    let project = admin
        .remember(
            scope,
            "The copper ferry schedule changes in spring",
            "fact",
            Some("user"),
            "mem06-live-full-p",
        )
        .await
        .expect("project write still works");
    assert!(project.created);
    let ids = current_ids(&adapter, scope, "copper ferry schedule").await;
    assert!(
        ids.contains(&project.item.id),
        "project fact current: {ids:?}"
    );

    // Recovery: remove the blocker, the global write lands.
    std::fs::remove_file(root.join("global")).expect("remove blocker");
    let global = admin
        .remember(
            ScopeRef::Global,
            "The copper ferry schedule changes in spring",
            "fact",
            Some("user"),
            "mem06-live-full-g2",
        )
        .await
        .expect("global write after recovery");
    assert!(global.created);

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_restart_preserves_facts_vectors_and_recall() {
    let _serial = serial_guard().await;
    let root = temp_root("live-restart");
    let router = make_router(&root);
    let project_id = Uuid::now_v7();
    let scope = ScopeRef::Project(project_id);

    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(sidecar.status().await.is_healthy());
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router.clone());
    let admin = MemGodsMemoryAdmin::new(adapter);
    let global = admin
        .remember(
            ScopeRef::Global,
            "The silver archive vault opens on Mondays",
            "fact",
            Some("user"),
            "mem06-live-restart-g",
        )
        .await
        .expect("seed global");
    let project = admin
        .remember(
            scope,
            "The silver archive vault stores the copper seals",
            "fact",
            Some("user"),
            "mem06-live-restart-p",
        )
        .await
        .expect("seed project");
    // Full process exit: this + fresh reopen below is the "restart machine"
    // semantics unit (DB files + vectors persist on disk).
    sidecar.shutdown().await;
    assert_eq!(sidecar.status().await, SidecarStatus::Stopped);

    let sidecar2 = Sidecar::start(live_config(&root)).await;
    assert!(sidecar2.status().await.is_healthy());
    let adapter2 = MemGodsMemoryAdapter::new(sidecar2.clone(), router);

    let packet = adapter2
        .recall(recall_request(Some(project_id), "silver archive vault"))
        .await
        .expect("recall after restart");
    assert!(!packet.degraded, "{packet:?}");
    assert!(
        packet
            .items
            .iter()
            .any(|item| item.id == global.item.id && item.scope == "global"),
        "global fact persisted: {:?}",
        packet.items
    );
    assert!(
        packet
            .items
            .iter()
            .any(|item| item.id == project.item.id && item.scope == scope.label()),
        "project fact persisted: {:?}",
        packet.items
    );

    let fact = adapter2
        .get_fact(scope, project.item.id)
        .await
        .expect("get_fact after restart")
        .expect("project fact present");
    assert_eq!(
        fact.statement.as_deref(),
        Some("The silver archive vault stores the copper seals")
    );
    assert!(
        fact.tx_from.is_some(),
        "provenance tx_from persisted: {fact:?}"
    );
    assert!(fact.tx_to.is_none());

    assert!(matches!(
        adapter2.memory_readiness().await,
        MemoryReadiness::Healthy
    ));

    sidecar2.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods 1.0.2 installed"]
async fn live_concurrent_recall_and_write_under_wal() {
    let _serial = serial_guard().await;
    let root = temp_root("live-concurrent");
    let router = make_router(&root);
    let sidecar = Sidecar::start(live_config(&root)).await;
    assert!(sidecar.status().await.is_healthy());
    let adapter = MemGodsMemoryAdapter::new(sidecar.clone(), router);
    let admin = MemGodsMemoryAdmin::new(adapter.clone());
    let project_id = Uuid::now_v7();
    let scope = ScopeRef::Project(project_id);
    admin
        .remember(
            scope,
            "The marble observatory dome rotates nightly",
            "fact",
            Some("user"),
            "mem06-live-conc-seed",
        )
        .await
        .expect("seed project fact");

    let mut handles = Vec::new();
    for i in 0..4 {
        let adapter = adapter.clone();
        handles.push(tokio::spawn(async move {
            for _ in 0..3 {
                let _packet = adapter
                    .recall(recall_request(Some(project_id), "marble observatory dome"))
                    .await
                    .unwrap_or_else(|err| panic!("recall task {i} failed: {err}"));
            }
        }));
    }
    for i in 0..3 {
        let admin = admin.clone();
        handles.push(tokio::spawn(async move {
            let _written = admin
                .remember(
                    scope,
                    &format!("The marble observatory shutter config{i} was tuned at dawn"),
                    "fact",
                    Some("user"),
                    &format!("mem06-live-conc-{i}"),
                )
                .await
                .unwrap_or_else(|err| panic!("write task {i} failed: {err}"));
        }));
    }
    for handle in handles {
        tokio::time::timeout(Duration::from_secs(60), handle)
            .await
            .expect("concurrent task timed out (possible WAL deadlock)")
            .expect("concurrent task panicked");
    }

    // Writes are visible after commit; recall is not degraded.
    for i in 0..3 {
        let ids = current_ids(
            &adapter,
            scope,
            &format!("marble observatory shutter config{i}"),
        )
        .await;
        assert!(!ids.is_empty(), "write {i} visible after commit");
    }
    let packet = adapter
        .recall(recall_request(Some(project_id), "marble observatory dome"))
        .await
        .expect("recall after concurrent writes");
    assert!(!packet.degraded, "{packet:?}");
    assert!(sidecar.status().await.is_healthy());

    sidecar.shutdown().await;
    let _ = std::fs::remove_dir_all(&root);
}
