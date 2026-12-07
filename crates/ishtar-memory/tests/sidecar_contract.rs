//! MEM-01 sidecar contract tests.
//!
//! Runs against the fake sidecar fixture (`tests/fixtures/fake_sidecar.py`),
//! which speaks the real wire protocol with canned answers — no `mem_gods`
//! package required. One `--ignored` live test exercises the real sidecar
//! through the same supervisor.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ishtar_memory::{
    CorrectParams, GetFactParams, GetSkillParams, ListSkillsParams, MemoryError, RecallParams,
    RememberParams, ReverseParams, SearchParams, Sidecar, SidecarConfig, SidecarStatus,
};

fn fake_sidecar_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/fake_sidecar.py")
}

fn real_sidecar_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../integrations/mem-gods/sidecar.py")
}

fn python() -> String {
    std::env::var("MEM_GODS_PYTHON").unwrap_or_else(|_| "python".to_owned())
}

fn fake_config() -> SidecarConfig {
    SidecarConfig {
        python: python(),
        sidecar: fake_sidecar_path(),
        db_root: std::env::temp_dir(),
        request_timeout: Duration::from_secs(3),
        recall_timeout: Duration::from_millis(400),
        handshake_timeout: Duration::from_secs(5),
        handshake_attempts: 3,
        max_restart_attempts: 5,
        restart_backoff_base: Duration::from_millis(20),
        restart_backoff_max: Duration::from_millis(100),
        shutdown_grace: Duration::from_secs(2),
    }
}

fn db_path() -> PathBuf {
    std::env::temp_dir().join("ishtar-mem01-fake-memory.db")
}

async fn start_fake() -> Sidecar {
    let sidecar = Sidecar::start(fake_config()).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "fake sidecar should be healthy after start, got {:?}",
        sidecar.status().await
    );
    sidecar
}

#[tokio::test]
async fn fake_sidecar_handles_each_method() {
    let sidecar = start_fake().await;
    let db = db_path();

    let health = sidecar.health(&[]).await.expect("health");
    assert!(health.ok);
    assert_eq!(health.schema_version, 1);
    assert_eq!(health.protocol_version, Some(1));
    assert!(!health.degraded);
    assert!(health.dbs.is_empty());

    let recall = sidecar
        .recall(&RecallParams::new(&db, "global", "deploys"))
        .await
        .expect("recall");
    assert_eq!(recall.items.len(), 1);
    assert_eq!(recall.items[0].kind, "fact");
    assert_eq!(recall.items[0].id, 1);
    assert_eq!(recall.items[0].scope, "global");
    assert_eq!(recall.tokens, 5);
    assert!(!recall.degraded);

    let search = sidecar
        .search(&SearchParams::new(&db, "global", "deploys", 5))
        .await
        .expect("search");
    assert_eq!(search.items.len(), 1);
    assert_eq!(search.items[0].why, "search");

    let fact = sidecar
        .get_fact(&GetFactParams {
            db_path: db.to_string_lossy().into_owned(),
            scope: "global".to_owned(),
            id: 1,
        })
        .await
        .expect("get_fact");
    assert_eq!(fact.item.expect("fact present").id, 1);

    let missing = sidecar
        .get_fact(&GetFactParams {
            db_path: db.to_string_lossy().into_owned(),
            scope: "global".to_owned(),
            id: 999,
        })
        .await
        .expect("get_fact missing");
    assert!(missing.item.is_none());

    let skills = sidecar
        .list_skills(&ListSkillsParams {
            db_path: db.to_string_lossy().into_owned(),
        })
        .await
        .expect("list_skills");
    assert_eq!(skills.skills.len(), 2);
    assert_eq!(skills.skills[0].id, 7);
    assert_eq!(skills.skills[0].trigger_keys, vec!["deploy".to_owned()]);
    assert!(skills.skills[1].retired);

    let skill = sidecar
        .get_skill(&GetSkillParams {
            db_path: db.to_string_lossy().into_owned(),
            id: 7,
        })
        .await
        .expect("get_skill");
    let skill = skill.skill.expect("skill present");
    assert_eq!(skill.body, "Run the deploy checklist.");
    assert_eq!(skill.version, 3);
    assert!(!skill.retired);

    let remembered = sidecar
        .remember(&RememberParams::new(
            &db,
            "global",
            "Deploys happen on Fridays",
            "fact",
            "contract-remember-1",
        ))
        .await
        .expect("remember");
    assert!(remembered.created);
    assert_eq!(remembered.item.id, 42);

    let corrected = sidecar
        .correct(&CorrectParams::new(
            &db,
            "global",
            42,
            "Deploys happen on Mondays",
            "contract-correct-1",
        ))
        .await
        .expect("correct");
    assert_eq!(corrected.item.id, 43);
    assert_eq!(corrected.outcome, "corrected");

    let reverse_params = ReverseParams {
        db_path: db.to_string_lossy().into_owned(),
        scope: "global".to_owned(),
        fact_id: 42,
        actor: Some("tester".to_owned()),
    };
    assert!(sidecar.reverse(&reverse_params).await.expect("reverse").ok);
    assert!(sidecar.archive(&reverse_params).await.expect("archive").ok);

    sidecar.shutdown().await;
    assert_eq!(sidecar.status().await, SidecarStatus::Stopped);
}

#[tokio::test]
async fn malformed_response_is_protocol_error() {
    let sidecar = start_fake().await;
    let db = db_path();

    let err = sidecar
        .recall(&RecallParams::new(&db, "global", "__malformed__"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, MemoryError::Protocol(_)),
        "expected Protocol, got {err:?}"
    );

    // The garbage line fails only the in-flight call; the child keeps
    // serving and the supervisor stays healthy.
    assert!(sidecar.status().await.is_healthy());
    let recall = sidecar
        .recall(&RecallParams::new(&db, "global", "deploys"))
        .await
        .expect("recall after malformed");
    assert_eq!(recall.items.len(), 1);

    sidecar.shutdown().await;
}

#[tokio::test]
async fn timeout_keeps_supervisor_healthy() {
    let sidecar = start_fake().await;
    let db = db_path();

    let err = sidecar
        .recall(&RecallParams::new(&db, "global", "__hang__"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, MemoryError::Timeout { .. }),
        "expected Timeout, got {err:?}"
    );
    assert!(sidecar.status().await.is_healthy());

    // The fake handles the hung request on its own thread, so the next call
    // is answered immediately on the same child.
    let recall = sidecar
        .recall(&RecallParams::new(&db, "global", "deploys"))
        .await
        .expect("recall after timeout");
    assert_eq!(recall.items.len(), 1);

    sidecar.shutdown().await;
}

#[tokio::test]
async fn crash_restarts_and_next_call_succeeds() {
    let mut config = fake_config();
    // Give the restart (spawn + handshake) room inside the recall deadline.
    config.recall_timeout = Duration::from_secs(3);
    let sidecar = Sidecar::start(config).await;
    assert!(sidecar.status().await.is_healthy());
    let db = db_path();

    let err = sidecar
        .recall(&RecallParams::new(&db, "global", "__crash__"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, MemoryError::Unavailable(_)),
        "in-flight crash call should fail Unavailable, got {err:?}"
    );

    // The supervisor restarts in the background; polling calls eventually
    // succeed on the fresh child without any manual intervention.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        match sidecar
            .recall(&RecallParams::new(&db, "global", "deploys"))
            .await
        {
            Ok(recall) => {
                assert_eq!(recall.items.len(), 1);
                break;
            }
            Err(err) => {
                assert!(
                    matches!(err, MemoryError::Unavailable(_)),
                    "transient restart errors should be Unavailable, got {err:?}"
                );
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "sidecar did not restart within 10 s"
                );
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
    assert!(sidecar.status().await.is_healthy());

    sidecar.shutdown().await;
}

#[tokio::test]
async fn health_reports_degraded_when_db_missing() {
    let sidecar = start_fake().await;
    let missing =
        std::env::temp_dir().join(format!("ishtar-mem01-missing-{}.db", std::process::id()));
    let _ = std::fs::remove_file(&missing);

    let report = sidecar
        .health(std::slice::from_ref(&missing))
        .await
        .expect("health");
    assert!(!report.ok);
    assert!(report.degraded);
    assert_eq!(report.dbs.len(), 1);
    assert!(!report.dbs[0].ok);
    assert_eq!(report.dbs[0].error.as_deref(), Some("missing"));

    // An existing file flips the same path back to healthy.
    std::fs::write(&missing, b"").expect("create placeholder");
    let report = sidecar
        .health(std::slice::from_ref(&missing))
        .await
        .expect("health");
    assert!(report.ok);
    assert!(!report.degraded);
    assert!(report.dbs[0].ok);
    let _ = std::fs::remove_file(&missing);

    sidecar.shutdown().await;
}

#[tokio::test]
async fn missing_python_is_unavailable_not_fatal() {
    let mut config = fake_config();
    config.python = "definitely-not-a-python-interpreter-mem01".to_owned();
    config.handshake_attempts = 2;

    // start() must return a supervisor (API keeps running), not an error.
    let sidecar = Sidecar::start(config).await;
    match sidecar.status().await {
        SidecarStatus::Unavailable(_) => {}
        other => panic!("expected Unavailable, got {other:?}"),
    }

    let err = sidecar
        .recall(&RecallParams::new(&db_path(), "global", "deploys"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, MemoryError::Unavailable(_)),
        "expected Unavailable, got {err:?}"
    );

    // Manual retry against the same broken config stays Unavailable.
    let err = sidecar.manual_retry().await.unwrap_err();
    assert!(matches!(err, MemoryError::Unavailable(_)));
    assert!(matches!(
        sidecar.status().await,
        SidecarStatus::Unavailable(_)
    ));

    sidecar.shutdown().await;
    assert_eq!(sidecar.status().await, SidecarStatus::Stopped);
    // Shutdown is idempotent and a later manual retry cannot resurrect it.
    sidecar.shutdown().await;
    assert!(sidecar.manual_retry().await.is_err());
}

#[tokio::test]
#[ignore = "live smoke: requires Python 3.12 with mem_gods installed"]
async fn live_sidecar_smoke() {
    let smoke_root = std::env::temp_dir().join(format!("ishtar-mem01-live-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&smoke_root);
    let db = smoke_root.join("global").join("memory.db");

    let mut config = SidecarConfig::from_env().unwrap_or_default();
    config.python = python();
    config.sidecar = real_sidecar_path();
    config.request_timeout = Duration::from_secs(10);
    config.recall_timeout = Duration::from_secs(5);
    let sidecar = Sidecar::start(config).await;
    assert!(
        sidecar.status().await.is_healthy(),
        "live sidecar should start healthy, got {:?}",
        sidecar.status().await
    );

    // Missing DB path degrades health; the first write creates schema v1.
    let missing_report = sidecar
        .health(std::slice::from_ref(&db))
        .await
        .expect("health missing");
    assert!(missing_report.degraded);
    assert_eq!(missing_report.schema_version, 1);

    let remembered = sidecar
        .remember(&RememberParams::new(
            &db,
            "global",
            "The deploy key rotation happens weekly",
            "fact",
            "live-smoke-remember-1",
        ))
        .await
        .expect("live remember");
    assert!(remembered.created);
    let fact_id = remembered.item.id;
    assert_eq!(
        remembered.item.statement.as_deref(),
        Some("The deploy key rotation happens weekly")
    );

    // Idempotent replay returns the same row.
    let replay = sidecar
        .remember(&RememberParams::new(
            &db,
            "global",
            "The deploy key rotation happens weekly",
            "fact",
            "live-smoke-remember-1",
        ))
        .await
        .expect("live remember replay");
    assert!(!replay.created);
    assert_eq!(replay.item.id, fact_id);

    // Secret-shaped statements are rejected before any write.
    let secret = sidecar
        .remember(&RememberParams::new(
            &db,
            "global",
            "api_key = abcdefgh12345678",
            "fact",
            "live-smoke-secret-1",
        ))
        .await
        .unwrap_err();
    assert!(
        matches!(secret, MemoryError::SecretDetected(_)),
        "expected SecretDetected, got {secret:?}"
    );

    let recalled = sidecar
        .recall(&RecallParams::new(&db, "global", "deploy key rotation"))
        .await
        .expect("live recall");
    assert!(recalled.items.iter().any(|item| item.id == fact_id));

    let corrected = sidecar
        .correct(&CorrectParams::new(
            &db,
            "global",
            fact_id,
            "The deploy key rotation happens daily",
            "live-smoke-correct-1",
        ))
        .await
        .expect("live correct");
    let new_id = corrected.item.id;
    assert_ne!(new_id, fact_id);
    assert!(matches!(
        corrected.outcome.as_str(),
        "corrected" | "superseded"
    ));

    let old = sidecar
        .get_fact(&GetFactParams {
            db_path: db.to_string_lossy().into_owned(),
            scope: "global".to_owned(),
            id: fact_id,
        })
        .await
        .expect("live get_fact old");
    assert!(old.item.expect("old fact").tx_to.is_some());

    let recalled = sidecar
        .recall(&RecallParams::new(
            &db,
            "global",
            "deploy key rotation happens",
        ))
        .await
        .expect("live recall after correct");
    let ids: Vec<i64> = recalled.items.iter().map(|item| item.id).collect();
    assert!(ids.contains(&new_id));
    assert!(!ids.contains(&fact_id));

    let archive = sidecar
        .archive(&ReverseParams {
            db_path: db.to_string_lossy().into_owned(),
            scope: "global".to_owned(),
            fact_id: new_id,
            actor: Some("live-smoke".to_owned()),
        })
        .await
        .expect("live archive");
    assert!(archive.ok);

    sidecar.shutdown().await;
    assert_eq!(sidecar.status().await, SidecarStatus::Stopped);
    let _ = std::fs::remove_dir_all(&smoke_root);
}
