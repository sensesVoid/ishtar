//! AGT-05 `PgApprovalRepository` tests on real Postgres (isolated
//! scratch DB per test); migration `0011_approvals`; atomic decision
//! replay; concurrent duplicate; expiry; audit + event order;
//! `_execution_token` scrubbed.

use chrono::{Duration, Utc};
use ishtar_core::ports::{ApprovalDecision, ApprovalRepository, ApprovalStatus, NewApproval, Risk};
use ishtar_database::{MIGRATOR, PgApprovalRepository};
use ishtar_events::EventBus;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

async fn repo(pool: &PgPool) -> PgApprovalRepository {
    PgApprovalRepository::new(pool.clone(), EventBus::new())
}

async fn setup(pool: &PgPool) -> (Uuid, Uuid, Uuid) {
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
    let execution_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO executions (id, task_id, attempt, status) VALUES ($1, $2, 1, 'RUNNING')",
    )
    .bind(execution_id)
    .bind(task_id)
    .execute(pool)
    .await
    .unwrap();
    (agent_id, task_id, execution_id)
}

fn new_approval(
    agent_id: Uuid,
    task_id: Uuid,
    execution_id: Uuid,
    hash: &str,
    expires_at: chrono::DateTime<Utc>,
) -> NewApproval {
    NewApproval {
        task_id,
        execution_id: Some(execution_id),
        tool_call_id: None,
        agent_id,
        action: "filesystem.write".to_owned(),
        payload_hash: hash.to_owned(),
        payload: json!({"path": "a.txt", "content": "x"}),
        target: Some("a.txt".to_owned()),
        risk: Risk::High,
        expires_at,
        native: false,
        mcp: true,
        channel: Some("mcp".to_owned()),
        request_id: None,
        opencode_session_id: None,
        request_metadata: None,
    }
}

fn valid_hash() -> String {
    "a".repeat(64)
}

async fn event_types(pool: &PgPool, aggregate_id: Uuid) -> Vec<(String, Value)> {
    sqlx::query_as::<_, (String, Value)>(
        "SELECT type, payload FROM events WHERE aggregate_id = $1 ORDER BY seq ASC",
    )
    .bind(aggregate_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn audit_actions(pool: &PgPool, approval_id: Uuid) -> Vec<(String, Value)> {
    sqlx::query_as::<_, (String, Value)>(
        "SELECT action, payload FROM audit_logs WHERE target_type='approval' AND target_id=$1 ORDER BY created_at ASC, id ASC",
    )
    .bind(approval_id.to_string())
    .fetch_all(pool)
    .await
    .unwrap()
}

// ---------- migration constraints ----------

#[sqlx::test]
async fn constraints_statuses_risk_unique(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let created = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &valid_hash(),
            Utc::now() + Duration::minutes(15),
        ))
        .await
        .unwrap()
        .approval;

    // invalid risk
    let err = sqlx::query("UPDATE approvals SET risk='weird' WHERE id=$1")
        .bind(created.id)
        .execute(&pool)
        .await;
    assert!(err.is_err());
    // invalid status
    let err = sqlx::query("UPDATE approvals SET status='weird' WHERE id=$1")
        .bind(created.id)
        .execute(&pool)
        .await;
    assert!(err.is_err());
    // invalid effect on permissions
    let err = sqlx::query("INSERT INTO permissions (id, agent_id, resource_type, action, effect) VALUES ($1,$2,'tool','x','weird')")
        .bind(Uuid::now_v7()).bind(agent_id).execute(&pool).await;
    assert!(err.is_err());
    // unique permissions
    let err = sqlx::query("INSERT INTO permissions (id, agent_id, resource_type, action, effect) VALUES ($1,$2,'tool','x','allow'),($3,$4,'tool','x','deny')")
        .bind(Uuid::now_v7()).bind(agent_id).bind(Uuid::now_v7()).bind(agent_id).execute(&pool).await;
    assert!(err.is_err());
}

// ---------- repo basics ----------

#[sqlx::test]
async fn create_get_list_and_requested_audit_event(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let hash = valid_hash();
    let mut new = new_approval(
        agent_id,
        task_id,
        execution_id,
        &hash,
        Utc::now() + Duration::minutes(15),
    );
    new.payload = json!({
        "path": "a.txt",
        "content": "x",
        "_execution_token": "SECRET-TOKEN",
        "nested": {"_execution_token": "SECRET", "keep": 1},
    });
    let created = repo.create(new).await.unwrap();
    assert!(created.created);
    let approval = created.approval;
    assert_eq!(approval.status, ApprovalStatus::Pending);
    assert_eq!(approval.agent_id, agent_id);
    assert_eq!(approval.task_id, task_id);
    assert_eq!(approval.execution_id, Some(execution_id));
    assert_eq!(approval.risk, Risk::High);
    assert_eq!(approval.approval_id, approval.id);
    // `_execution_token` scrubbed recursively; other args intact
    assert!(approval.payload.get("_execution_token").is_none());
    assert!(approval.payload["nested"].get("_execution_token").is_none());
    assert_eq!(approval.payload["nested"]["keep"], 1);
    assert_eq!(approval.payload["path"], "a.txt");

    let fetched = repo.get(approval.id).await.unwrap().unwrap();
    assert_eq!(fetched.id, approval.id);

    let pending = repo
        .list(Some(ApprovalStatus::Pending), None, 50)
        .await
        .unwrap();
    assert!(pending.items.iter().any(|a| a.id == approval.id));
    let _all = repo.list(None, None, 50).await.unwrap();

    let events = event_types(&pool, approval.id).await;
    let names: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(names, vec!["approval.requested"]);
    let payload = &events[0].1;
    for key in [
        "approval_id",
        "task_id",
        "execution_id",
        "tool_call_id",
        "agent_id",
        "action",
        "tool_key",
        "payload_hash",
        "payload",
        "risk",
        "expires_at",
        "request_id",
        "target",
        "native",
        "mcp",
        "channel",
    ] {
        assert!(
            payload.get(key).is_some(),
            "missing {key} in approval.requested payload"
        );
    }
    assert_eq!(payload["approval_id"], approval.id.to_string());
    assert_eq!(payload["agent_id"], agent_id.to_string());
    assert_eq!(payload["tool_key"], "filesystem.write");
    assert_eq!(payload["payload_hash"], hash);
    // no _execution_token anywhere
    let rendered = serde_json::to_string(&events).unwrap()
        + &serde_json::to_string(&audit_actions(&pool, approval.id).await).unwrap();
    assert!(!rendered.contains("_execution_token"));
    assert!(!rendered.contains("SECRET-TOKEN"));
    let audit = audit_actions(&pool, approval.id).await;
    assert!(
        audit
            .iter()
            .any(|(action, _)| action == "approval.requested")
    );
}

// ---------- decisions ----------

#[sqlx::test]
async fn atomic_decision_replay_and_event_order(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let approval = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &valid_hash(),
            Utc::now() + Duration::minutes(15),
        ))
        .await
        .unwrap()
        .approval;

    let outcome = repo
        .decide(
            approval.id,
            ApprovalDecision::ApproveOnce,
            Some("ok".to_owned()),
            "user".to_owned(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(outcome.changed);
    assert_eq!(outcome.approval.status, ApprovalStatus::Approved);
    assert_eq!(outcome.approval.decided_by.as_deref(), Some("user"));
    assert!(outcome.approval.decided_at.is_some());
    assert_eq!(outcome.approval.reason.as_deref(), Some("ok"));

    // replay approve_once + reject on already-decided: current + no duplicate
    let replay1 = repo
        .decide(
            approval.id,
            ApprovalDecision::ApproveOnce,
            None,
            "user".to_owned(),
        )
        .await
        .unwrap()
        .unwrap();
    let replay2 = repo
        .decide(
            approval.id,
            ApprovalDecision::Reject,
            None,
            "user".to_owned(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!replay1.changed && !replay2.changed);
    assert_eq!(replay1.approval.status, ApprovalStatus::Approved);
    assert_eq!(replay2.approval.status, ApprovalStatus::Approved);

    let events = event_types(&pool, approval.id).await;
    let names: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(names, vec!["approval.requested", "approval.decided"]);
    let decision = &events[1].1;
    for key in [
        "approval_id",
        "task_id",
        "execution_id",
        "tool_key",
        "payload_hash",
        "decision",
        "reason",
        "decided_by",
        "action",
        "status",
    ] {
        assert!(decision.get(key).is_some(), "missing {key}");
    }
    assert_eq!(decision["decision"], "approve_once");
    assert_eq!(decision["decided_by"], "user");
    assert_eq!(decision["reason"], "ok");

    let audit = audit_actions(&pool, approval.id).await;
    let audit_names: Vec<&str> = audit.iter().map(|(a, _)| a.as_str()).collect();
    assert!(audit_names.contains(&"approval.requested"));
    assert!(audit_names.contains(&"approved"));
    assert_eq!(audit_names.iter().filter(|a| **a == "approved").count(), 1);
    assert!(!audit_names.contains(&"rejected"));
}

#[sqlx::test]
async fn reject_with_reason_and_secret_safe_reason(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let approval = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &valid_hash(),
            Utc::now() + Duration::minutes(15),
        ))
        .await
        .unwrap()
        .approval;
    let secret_reason = format!("password={}", "x".repeat(12));
    let outcome = repo
        .decide(
            approval.id,
            ApprovalDecision::Reject,
            Some(secret_reason.clone()),
            "user".to_owned(),
        )
        .await
        .unwrap()
        .unwrap();
    assert_eq!(outcome.approval.status, ApprovalStatus::Rejected);
    // secret-looking reason not stored
    let rendered = serde_json::to_string(&outcome.approval).unwrap();
    assert!(!rendered.contains(&secret_reason));
    let events = event_types(&pool, approval.id).await;
    let audit = audit_actions(&pool, approval.id).await;
    let rendered =
        serde_json::to_string(&events).unwrap() + &serde_json::to_string(&audit).unwrap();
    assert!(!rendered.contains(&secret_reason));
    let rejected_audit = audit.iter().find(|(a, _)| a == "rejected").unwrap();
    assert!(
        rejected_audit.1["reason"].is_null()
            || !rejected_audit.1.to_string().contains(&secret_reason)
    );
}

#[sqlx::test]
async fn concurrent_duplicate_decisions_serialized_single_event(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let hash = valid_hash();
    let repo = repo(&pool).await;
    let approval = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &hash,
            Utc::now() + Duration::minutes(15),
        ))
        .await
        .unwrap()
        .approval;

    let r1 = repo.clone();
    let r2 = repo.clone();
    let id = approval.id;
    let (a, b) = tokio::join!(
        r1.decide(id, ApprovalDecision::ApproveOnce, None, "user".to_owned()),
        r2.decide(id, ApprovalDecision::ApproveOnce, None, "user".to_owned()),
    );
    let a = a.unwrap().unwrap();
    let b = b.unwrap().unwrap();
    let changed = [a.changed, b.changed].iter().filter(|c| **c).count();
    assert_eq!(changed, 1, "exactly one concurrent decision wins");

    let events = event_types(&pool, id).await;
    let decided_count = events
        .iter()
        .filter(|(t, _)| t == "approval.decided")
        .count();
    assert_eq!(decided_count, 1);
    let audit = audit_actions(&pool, id).await;
    assert_eq!(audit.iter().filter(|(a, _)| a == "approved").count(), 1);
}

#[sqlx::test]
async fn reject_concurrent_with_approve_only_one_wins(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let approval = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &valid_hash(),
            Utc::now() + Duration::minutes(15),
        ))
        .await
        .unwrap()
        .approval;
    let id = approval.id;
    let r1 = repo.clone();
    let r2 = repo.clone();
    let (a, b) = tokio::join!(
        r1.decide(id, ApprovalDecision::ApproveOnce, None, "user".to_owned()),
        r2.decide(id, ApprovalDecision::Reject, None, "user".to_owned()),
    );
    let a = a.unwrap().unwrap();
    let b = b.unwrap().unwrap();
    assert_eq!([a.changed, b.changed].iter().filter(|c| **c).count(), 1);
    let events = event_types(&pool, id).await;
    assert_eq!(
        events
            .iter()
            .filter(|(t, _)| t == "approval.decided")
            .count(),
        1
    );
}

// ---------- expiry ----------

#[sqlx::test]
async fn expiry_pending_and_decide_on_expired(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let approval = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &valid_hash(),
            Utc::now() - Duration::seconds(1),
        ))
        .await
        .unwrap()
        .approval;
    // `get` lazily expires
    let fetched = repo.get(approval.id).await.unwrap().unwrap();
    assert_eq!(fetched.status, ApprovalStatus::Expired);

    let events = event_types(&pool, approval.id).await;
    let names: Vec<&str> = events.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(names, vec!["approval.requested", "approval.expired"]);
    let audit = audit_actions(&pool, approval.id).await;
    assert!(audit.iter().any(|(a, _)| a == "expired"));
    // replay
    let replay = repo
        .decide(
            approval.id,
            ApprovalDecision::ApproveOnce,
            None,
            "user".to_owned(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!replay.changed);
    assert_eq!(replay.approval.status, ApprovalStatus::Expired);
    let events = event_types(&pool, approval.id).await;
    assert_eq!(
        events
            .iter()
            .filter(|(t, _)| t == "approval.expired")
            .count(),
        1
    );
}

#[sqlx::test]
async fn expire_due_sweeps(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let approval = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &valid_hash(),
            Utc::now() - Duration::milliseconds(1),
        ))
        .await
        .unwrap()
        .approval;
    let expired = repo.expire_due(10).await.unwrap();
    assert!(expired.iter().any(|a| a.id == approval.id));
    // no duplicate
    let again = repo.expire_due(10).await.unwrap();
    assert!(again.iter().all(|a| a.id != approval.id));
}

#[sqlx::test]
async fn cancelled_pending_approvals_end(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let approval = repo
        .create(new_approval(
            agent_id,
            task_id,
            execution_id,
            &valid_hash(),
            Utc::now() + Duration::minutes(15),
        ))
        .await
        .unwrap()
        .approval;
    let cancelled = repo
        .cancel(approval.id, Some("cancelled".to_owned()))
        .await
        .unwrap()
        .unwrap();
    assert!(cancelled.changed);
    assert_eq!(cancelled.approval.status, ApprovalStatus::Rejected);
    // not pending
    let pending = repo
        .list(Some(ApprovalStatus::Pending), None, 50)
        .await
        .unwrap();
    assert!(pending.items.iter().all(|a| a.id != approval.id));
}

// ---------- native duplicate + request id ----------

#[sqlx::test]
async fn native_duplicate_request_id_and_hash_returns_existing_no_duplicate_event(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let mut new = new_approval(
        agent_id,
        task_id,
        execution_id,
        &valid_hash(),
        Utc::now() + Duration::minutes(15),
    );
    new.native = true;
    new.mcp = false;
    new.channel = Some("native_opencode".to_owned());
    new.request_id = Some("per_1".to_owned());
    new.opencode_session_id = Some("ses_1".to_owned());
    let first = repo.create(new.clone()).await.unwrap();
    assert!(first.created);
    let second = repo.create(new).await.unwrap();
    assert!(!second.created);
    assert_eq!(first.approval.id, second.approval.id);
    let events = event_types(&pool, first.approval.id).await;
    assert_eq!(
        events
            .iter()
            .filter(|(t, _)| t == "approval.requested")
            .count(),
        1
    );
}

#[sqlx::test]
async fn mcp_duplicate_execution_action_hash_returns_existing(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let new = new_approval(
        agent_id,
        task_id,
        execution_id,
        &valid_hash(),
        Utc::now() + Duration::minutes(15),
    );
    let first = repo.create(new.clone()).await.unwrap();
    let second = repo.create(new).await.unwrap();
    assert!(!second.created);
    assert_eq!(first.approval.id, second.approval.id);
}

// ---------- permissions repo ----------

#[sqlx::test]
async fn permissions_rows_list_for_agent(pool: PgPool) {
    use ishtar_core::permission::Effect;
    use ishtar_core::ports::PermissionRepository;
    let (agent_id, _, _) = setup(&pool).await;
    sqlx::query("INSERT INTO permissions (id, agent_id, resource_type, resource_id, action, effect) VALUES ($1,$2,'tool','web.fetch','web.fetch','deny')")
        .bind(Uuid::now_v7()).bind(agent_id).execute(&pool).await.unwrap();
    let repo = ishtar_database::PgPermissionRepository::new(pool.clone());
    let rows = repo.list_for_agent(agent_id).await.unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].effect, Effect::Deny);
    assert_eq!(rows[0].resource_id.as_deref(), Some("web.fetch"));
}

// Regression (AGT-05 re-inspection defect 1): `request_metadata`
// was inserted raw, so a nested `_execution_token` reached the DB
// column even though payload/audit/event were scrubbed.
#[sqlx::test]
async fn request_metadata_execution_token_scrubbed_everywhere(pool: PgPool) {
    let (agent_id, task_id, execution_id) = setup(&pool).await;
    let repo = repo(&pool).await;
    let mut new = new_approval(
        agent_id,
        task_id,
        execution_id,
        &valid_hash(),
        Utc::now() + Duration::minutes(15),
    );
    new.request_metadata = Some(json!({
        "keep": 1,
        "nested": {
            "_execution_token": "INJECTED-TOKEN-1",
            "arr": [{"_execution_token": "INJECTED-TOKEN-2", "v": 2}, 3],
            "keep2": "yes"
        },
        "list": ["a", "b"],
        "_execution_token": "INJECTED-TOKEN-0"
    }));
    new.payload = json!({"path": "a.txt", "content": "x", "_execution_token": "INJECTED-PAYLOAD"});
    let approval = repo.create(new).await.unwrap().approval;

    // DB column: recursively scrubbed, everything else preserved.
    let stored: Value = sqlx::query_scalar("SELECT request_metadata FROM approvals WHERE id = $1")
        .bind(approval.id)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(stored["keep"], 1);
    assert_eq!(stored["nested"]["keep2"], "yes");
    assert_eq!(stored["nested"]["arr"][0]["v"], 2);
    assert_eq!(stored["nested"]["arr"][1], 3);
    assert_eq!(stored["list"], json!(["a", "b"]));
    let stored_rendered = stored.to_string();
    assert!(
        !stored_rendered.contains("_execution_token"),
        "{stored_rendered}"
    );
    for injected in ["INJECTED-TOKEN-0", "INJECTED-TOKEN-1", "INJECTED-TOKEN-2"] {
        assert!(!stored_rendered.contains(injected), "{stored_rendered}");
    }

    // approval.requested event + audit_logs: same guarantee.
    let events = event_types(&pool, approval.id).await;
    let rendered = serde_json::to_string(&events).unwrap()
        + &serde_json::to_string(&audit_actions(&pool, approval.id).await).unwrap();
    assert!(!rendered.contains("_execution_token"), "{rendered}");
    for injected in [
        "INJECTED-TOKEN-0",
        "INJECTED-TOKEN-1",
        "INJECTED-TOKEN-2",
        "INJECTED-PAYLOAD",
    ] {
        assert!(!rendered.contains(injected), "{rendered}");
    }

    // Serialized Approval: no token key/value anywhere.
    let serialized = serde_json::to_string(&approval).unwrap();
    assert!(!serialized.contains("_execution_token"), "{serialized}");
    for injected in [
        "INJECTED-TOKEN-0",
        "INJECTED-TOKEN-1",
        "INJECTED-TOKEN-2",
        "INJECTED-PAYLOAD",
    ] {
        assert!(!serialized.contains(injected), "{serialized}");
    }
}

// `MIGRATOR` applies migration `0011_approvals.sql` (fresh +
// additive from `0010_tasks.sql`); see `setup`.
