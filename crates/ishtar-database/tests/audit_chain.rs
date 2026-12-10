//! EXT-06: audit hash chain on real Postgres (isolated scratch DB
//! per test): append links, concurrent appends, tamper detection,
//! legacy NULL prefix, approval/mem-admin writers chained, secret
//! scrubbing in stored payloads, and the metrics snapshot aggregates.

use std::sync::Arc;

use chrono::{Duration, Utc};
use ishtar_core::ports::{
    ApprovalDecision, ApprovalRepository, AuditRepository, MemoryAdminRepository, NewApproval,
    NewAuditRecord, NewEvent, RecordMemoryWrite, Risk,
};
use ishtar_database::{
    MIGRATOR, PgApprovalRepository, PgAuditRepository, PgMemoryAdminRepository, PgMetricsRepository,
};
use ishtar_events::EventBus;
use ishtar_protocol::AggregateRef;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

fn audit_repo(pool: &PgPool) -> Arc<PgAuditRepository> {
    Arc::new(PgAuditRepository::new(pool.clone(), EventBus::new()))
}

fn record_for(target: &str, payload: Value) -> (NewAuditRecord, NewEvent) {
    let aggregate_id = Uuid::now_v7();
    (
        NewAuditRecord {
            actor_type: "user".to_owned(),
            actor_id: Some("local".to_owned()),
            action: "test.action".to_owned(),
            target_type: "session".to_owned(),
            target_id: Some(target.to_owned()),
            payload,
        },
        NewEvent::new(
            "test.action",
            AggregateRef {
                r#type: "session".to_owned(),
                id: aggregate_id,
            },
            json!({"target": target}),
        ),
    )
}

#[sqlx::test]
async fn append_links_chain_and_verifies(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = audit_repo(&pool);
    for i in 0..3 {
        let (record, event) = record_for(&format!("t-{i}"), json!({"i": i}));
        repo.record(record, event).await.unwrap();
    }
    let report = repo.verify().await.unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(report.total, 3);
    assert_eq!(report.chained_count, 3);
    assert_eq!(report.checked, 3);
    assert_eq!(report.legacy_prefix_count, 0);

    // prev_hash linkage is stored, first row anchors NULL.
    let rows: Vec<(Option<String>, Option<String>)> =
        sqlx::query_as("SELECT prev_hash, hash FROM audit_logs ORDER BY created_at ASC, id ASC")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(rows[0].0, None);
    assert!(rows[0].1.is_some());
    assert_eq!(rows[1].0, rows[0].1);
    assert_eq!(rows[2].0, rows[1].1);
}

#[sqlx::test]
async fn concurrent_appends_keep_a_single_valid_chain(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = audit_repo(&pool);
    let mut handles = Vec::new();
    for i in 0..20 {
        let repo = repo.clone();
        handles.push(tokio::spawn(async move {
            let (record, event) = record_for(&format!("t-{i}"), json!({"i": i}));
            repo.record(record, event).await.unwrap()
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    let report = repo.verify().await.unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(report.chained_count, 20);
}

#[sqlx::test]
async fn tampered_payload_and_hash_are_detected(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = audit_repo(&pool);
    for i in 0..3 {
        let (record, event) = record_for(&format!("t-{i}"), json!({"i": i}));
        repo.record(record, event).await.unwrap();
    }
    // Tamper the middle row's payload.
    sqlx::query("UPDATE audit_logs SET payload = '{\"i\": 999}'::jsonb WHERE id = (SELECT id FROM audit_logs ORDER BY created_at ASC, id ASC LIMIT 1 OFFSET 1)")
        .execute(&pool)
        .await
        .unwrap();
    let report = repo.verify().await.unwrap();
    assert!(!report.ok, "{report:?}");
    let mismatch = report.first_mismatch.as_ref().expect("mismatch");
    assert!(mismatch.reason.contains("hash"), "{mismatch:?}");
    let encoded = serde_json::to_string(&report).unwrap();
    assert!(
        !encoded.contains("999"),
        "report must not carry payloads: {encoded}"
    );

    // Restore payload cannot restore trust after hash tampering:
    // tamper a stored hash instead and expect detection too.
    sqlx::query("UPDATE audit_logs SET hash = repeat('0', 64) WHERE id = (SELECT id FROM audit_logs ORDER BY created_at ASC, id ASC LIMIT 1)")
        .execute(&pool)
        .await
        .unwrap();
    let report = repo.verify().await.unwrap();
    assert!(!report.ok, "{report:?}");
}

#[sqlx::test]
async fn legacy_null_prefix_then_chain_verifies(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    // A pre-EXT-06 row: NULL hashes, earlier created_at.
    sqlx::query(
        "INSERT INTO audit_logs (id, actor_type, actor_id, action, target_type, target_id, payload, created_at) \
         VALUES ($1, 'user', NULL, 'legacy.action', 'session', 'old', '{}'::jsonb, now() - interval '1 day')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    let repo = audit_repo(&pool);
    let (record, event) = record_for("new", json!({"x": 1}));
    repo.record(record, event).await.unwrap();
    let report = repo.verify().await.unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(report.legacy_prefix_count, 1);
    assert_eq!(report.chained_count, 1);
    assert_eq!(report.total, 2);
}

#[sqlx::test]
async fn stored_payloads_are_secret_scrubbed(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = audit_repo(&pool);
    let (record, event) = record_for(
        "t",
        json!({
            "api_key": "SENTINEL-APIKEY",
            "note": "Bearer SENTINEL-BEARER",
            "nested": {"password": "SENTINEL-PW", "ok": "keep"},
            "_execution_token": "SENTINEL-TOK"
        }),
    );
    repo.record(record, event).await.unwrap();
    let payload: Value = sqlx::query_scalar("SELECT payload FROM audit_logs LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    let encoded = payload.to_string();
    for sentinel in [
        "SENTINEL-APIKEY",
        "SENTINEL-BEARER",
        "SENTINEL-PW",
        "SENTINEL-TOK",
    ] {
        assert!(!encoded.contains(sentinel), "{sentinel} leaked: {encoded}");
    }
    assert_eq!(payload["nested"]["ok"], "keep");
    let report = repo.verify().await.unwrap();
    assert!(report.ok, "{report:?}");
}

#[sqlx::test]
async fn stored_payloads_scrub_variant_keys_before_hashing(pool: PgPool) {
    // EXT-06 re-review finding 1: hyphenated/camelCase/spaced secret
    // keys must never persist (append_audit_log scrubs before hash),
    // while refs and lookalike limits survive, and the chain verifies.
    MIGRATOR.run(&pool).await.unwrap();
    let repo = audit_repo(&pool);
    let (record, event) = record_for(
        "t",
        json!({
            "x-api-key": "DBVAR-XAPIKEY",
            "accessToken": "DBVAR-ACCESS",
            "masterKey": "DBVAR-MASTER",
            "passphrase": "DBVAR-PASS",
            "api key": "DBVAR-SPACE",
            "nested": {"privateKey": "DBVAR-PRIVATE", "ok": "keep"},
            "secret_ref": "ref-1",
            "max_tokens": 40,
            "token_count": 3,
            "theme": "dark"
        }),
    );
    repo.record(record, event).await.unwrap();
    let payload: Value = sqlx::query_scalar("SELECT payload FROM audit_logs LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    let encoded = payload.to_string();
    for leaked in [
        "DBVAR-XAPIKEY",
        "DBVAR-ACCESS",
        "DBVAR-MASTER",
        "DBVAR-PASS",
        "DBVAR-SPACE",
        "DBVAR-PRIVATE",
        "x-api-key",
        "accessToken",
        "masterKey",
        "passphrase",
        "privateKey",
    ] {
        assert!(!encoded.contains(leaked), "{leaked} persisted: {encoded}");
    }
    assert_eq!(payload["secret_ref"], "ref-1");
    assert_eq!(payload["max_tokens"], 40);
    assert_eq!(payload["token_count"], 3);
    assert_eq!(payload["theme"], "dark");
    assert_eq!(payload["nested"]["ok"], "keep");
    let report = repo.verify().await.unwrap();
    assert!(report.ok, "{report:?}");
}

async fn setup_approval(pool: &PgPool) -> (Uuid, Uuid) {
    MIGRATOR.run(pool).await.unwrap();
    let agent_id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'x')")
        .bind(agent_id)
        .execute(pool)
        .await
        .unwrap();
    let task_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tasks (id, agent_id, objective, status, version) VALUES ($1, $2, 'obj', 'RUNNING', 1)",
    )
    .bind(task_id)
    .bind(agent_id)
    .execute(pool)
    .await
    .unwrap();
    (agent_id, task_id)
}

#[sqlx::test]
async fn approval_audit_writes_are_chained(pool: PgPool) {
    let (agent_id, task_id) = setup_approval(&pool).await;
    let approvals = PgApprovalRepository::new(pool.clone(), EventBus::new());
    let created = approvals
        .create(NewApproval {
            task_id,
            execution_id: None,
            tool_call_id: None,
            agent_id,
            action: "filesystem.write".to_owned(),
            payload_hash: "a".repeat(64),
            payload: json!({"path": "a.txt"}),
            target: Some("a.txt".to_owned()),
            risk: Risk::High,
            expires_at: Utc::now() + Duration::minutes(15),
            native: false,
            mcp: true,
            channel: Some("mcp".to_owned()),
            request_id: None,
            opencode_session_id: None,
            request_metadata: None,
        })
        .await
        .unwrap()
        .approval;
    approvals
        .decide(
            created.id,
            ApprovalDecision::Reject,
            None,
            "user".to_owned(),
        )
        .await
        .unwrap();

    let report = audit_repo(&pool).verify().await.unwrap();
    assert!(report.ok, "{report:?}");
    assert_eq!(
        report.chained_count, 2,
        "requested + decided chained: {report:?}"
    );
}

#[sqlx::test]
async fn memory_admin_audit_write_is_chained(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    // Minimal project/agent-independent memory correction row set:
    // record_write needs only correction/audit/event/idempotency rows.
    let repo = PgMemoryAdminRepository::new(pool.clone(), EventBus::new());
    use ishtar_core::ports::{NewIdempotencyRecord, NewMemoryCorrection};
    let correction_id = Uuid::now_v7();
    let write = RecordMemoryWrite {
        correction: NewMemoryCorrection {
            id: correction_id,
            scope: "global".to_owned(),
            mem_table: "fact".to_owned(),
            mem_id: 7,
            action: "archive".to_owned(),
            reason: "test".to_owned(),
            before: None,
            after: None,
            actor: "user".to_owned(),
        },
        audit: NewAuditRecord {
            actor_type: "user".to_owned(),
            actor_id: None,
            action: "memory.corrected".to_owned(),
            target_type: "memory".to_owned(),
            target_id: Some("global/fact/7".to_owned()),
            payload: json!({"mem_id": 7}),
        },
        event: NewEvent::new(
            "memory.corrected",
            AggregateRef {
                r#type: "memory".to_owned(),
                id: correction_id,
            },
            json!({"mem_id": 7}),
        ),
        idempotency: NewIdempotencyRecord {
            key: format!("ext06-{}", Uuid::now_v7()),
            route: "memory.correct".to_owned(),
            request_hash: "h".to_owned(),
            response: json!({}),
        },
    };
    repo.record_write(write).await.unwrap();
    let report = audit_repo(&pool).verify().await.unwrap();
    assert!(report.ok, "{report:?}");
    // The trait import keeps `record_write` honest about the port type.
    let _: &dyn ishtar_core::ports::MemoryAdminRepository = &repo;
}

#[sqlx::test]
async fn metrics_snapshot_aggregates_operational_tables(pool: PgPool) {
    let (agent_id, task_id) = setup_approval(&pool).await;
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO executions (id, task_id, attempt, status) VALUES ($1, $2, 1, 'RUNNING')",
    )
    .bind(execution_id)
    .bind(task_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO tool_calls (id, execution_id, tool_key, args, status, risk) \
         VALUES ($1, $2, 'web.search', '{}'::jsonb, 'succeeded', 'low'), \
                ($3, $2, 'web.search', '{}'::jsonb, 'failed', 'low')",
    )
    .bind(Uuid::now_v7())
    .bind(execution_id)
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO artifacts (id, project_id, name, kind, mime, size, sha256) \
         VALUES ($1, NULL, 'a.txt', 'text', 'text/plain', 100, 'h')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO scheduled_jobs (id, agent_id, name, cron, objective, next_run_at) \
         VALUES ($1, $2, 'due', '* * * * *', 'obj', now() - interval '1 minute')",
    )
    .bind(Uuid::now_v7())
    .bind(agent_id)
    .execute(&pool)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO worker_heartbeats (worker_id, status, started_at, last_seen) \
         VALUES ('w1', 'ok', now() - interval '1 hour', now() - interval '5 seconds')",
    )
    .execute(&pool)
    .await
    .unwrap();

    let repo = PgMetricsRepository::new(pool.clone());
    let snap: ishtar_core::ports::DbMetrics =
        <PgMetricsRepository as ishtar_core::ports::MetricsSource>::snapshot(&repo)
            .await
            .unwrap();
    assert_eq!(snap.tasks, vec![("RUNNING".to_owned(), 1)]);
    assert!(
        snap.tool_calls
            .iter()
            .any(|(k, s, r, c)| k == "web.search" && s == "succeeded" && r == "low" && *c == 1)
    );
    assert_eq!(snap.scheduler_due, 1);
    assert_eq!(snap.artifact_bytes, 100);
    assert_eq!(snap.artifact_count, 1);
    let age = snap.worker_heartbeat_age_seconds.expect("heartbeat age");
    assert!((0.0..60.0).contains(&age), "age={age}");
}
