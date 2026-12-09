//! AUT-03 persistence tests on real Postgres (isolated scratch DB per
//! test via sqlx::test): workflow CRUD + version conflict, scrubbed
//! definitions/events, run creation (parent task, idempotency replay,
//! disabled rejection, no-agent honesty), run listing, cancel/retry
//! guards.

use chrono::{DateTime, Utc};
use ishtar_events::EventBus;
use ishtar_scheduler::{NewWorkflow, PgWorkflowRepository, WorkflowPatch, WorkflowServiceError};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");

fn utc(s: &str) -> DateTime<Utc> {
    s.parse::<DateTime<Utc>>().unwrap()
}

async fn setup(pool: &PgPool) -> Uuid {
    MIGRATOR.run(pool).await.unwrap();
    insert_agent(pool).await
}

async fn insert_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'x')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn insert_project(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO projects (id, name) VALUES ($1, 'P')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

fn repo(pool: &PgPool) -> PgWorkflowRepository {
    PgWorkflowRepository::new(pool.clone(), EventBus::new())
}

fn notify_def(message: &str) -> Value {
    json!({"version": 1, "steps": [
        {"id": "n", "type": "notify", "message": message},
    ]})
}

fn agent_def(agent_id: Uuid, second_agent: Option<Uuid>) -> Value {
    let mut steps = json!([
        {"id": "a1", "type": "agent", "agent_id": agent_id, "objective": "first"},
    ]);
    if let Some(second) = second_agent {
        steps.as_array_mut().unwrap().push(json!({
            "id": "a2", "type": "agent", "agent_id": second,
            "objective": "second", "depends_on": ["a1"],
        }));
    }
    json!({"version": 1, "steps": steps})
}

async fn event_types(pool: &PgPool, aggregate_type: &str, aggregate_id: Uuid) -> Vec<String> {
    sqlx::query_scalar::<_, String>(
        "SELECT type FROM events WHERE aggregate_type = $1 AND aggregate_id = $2 ORDER BY seq ASC",
    )
    .bind(aggregate_type)
    .bind(aggregate_id)
    .fetch_all(pool)
    .await
    .unwrap()
}

async fn count(pool: &PgPool, sql: &str) -> i64 {
    sqlx::query_scalar::<_, i64>(sql)
        .fetch_one(pool)
        .await
        .unwrap()
}

fn contains_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => map.contains_key(key) || map.values().any(|v| contains_key(v, key)),
        Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
        _ => false,
    }
}

#[sqlx::test]
async fn create_defaults_event_and_both_token_keys_scrubbed(pool: PgPool) {
    let project_id = setup(&pool).await;
    let project = insert_project(&pool).await;
    let _ = project_id;
    let repo = repo(&pool);
    let mut new = NewWorkflow {
        project_id: Some(project),
        name: "Nightly".to_owned(),
        description: Some("d".to_owned()),
        definition: json!({"version": 1, "steps": [
            {"id": "a", "type": "agent", "agent_id": project_id, "objective": "x",
             "budget": {"_execution_token": "secret-a", "execution_token": "secret-b", "keep": 1}},
            {"id": "n", "type": "notify", "depends_on": ["a"], "message": "done"},
        ]}),
    };
    let workflow = repo
        .create(new.clone(), utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap();
    new.definition = Value::Null;
    assert_eq!(workflow.version, 1);
    assert_eq!(workflow.status, "active");
    assert_eq!(workflow.project_id, Some(project));
    assert!(!contains_key(&workflow.definition, "_execution_token"));
    assert!(!contains_key(&workflow.definition, "execution_token"));
    let stored = workflow.definition.to_string();
    assert!(
        !stored.contains("secret-a") && !stored.contains("secret-b"),
        "{stored}"
    );
    assert_eq!(workflow.definition["steps"][0]["budget"]["keep"], 1);

    assert_eq!(
        event_types(&pool, "workflow", workflow.id).await,
        vec!["workflow.created", "config.versioned"]
    );
    let payload: Value = sqlx::query_scalar(
        "SELECT payload FROM events WHERE aggregate_type = 'workflow' AND aggregate_id = $1",
    )
    .bind(workflow.id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert!(!contains_key(&payload, "_execution_token"));
    assert!(!contains_key(&payload, "execution_token"));
}

#[sqlx::test]
async fn create_invalid_definition_writes_nothing(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    let err = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Bad".to_owned(),
                description: None,
                definition: json!({"version": 1, "steps": [
                    {"id": "a", "type": "notify", "message": "x", "depends_on": ["b"]},
                    {"id": "b", "type": "notify", "message": "y", "depends_on": ["a"]},
                ]}),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, WorkflowServiceError::Validation { .. }),
        "{err:?}"
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM workflows").await, 0);
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE aggregate_type = 'workflow'"
        )
        .await,
        0
    );
}

#[sqlx::test]
async fn create_rejects_blank_and_overlong_name(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    for name in ["", "   ", &"x".repeat(121)] {
        let err = repo
            .create(
                NewWorkflow {
                    project_id: None,
                    name: name.to_owned(),
                    description: None,
                    definition: notify_def("hi"),
                },
                utc("2024-01-01T00:00:00Z"),
            )
            .await
            .unwrap_err();
        assert!(
            matches!(err, WorkflowServiceError::Validation { ref field, .. } if field == "name"),
            "{err:?} for name len {}",
            name.len()
        );
    }
    assert_eq!(count(&pool, "SELECT count(*) FROM workflows").await, 0);
}

#[sqlx::test]
async fn update_version_conflict_mutates_nothing(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Orig".to_owned(),
                description: None,
                definition: notify_def("hi"),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let err = repo
        .update(
            workflow.id,
            Some(99),
            WorkflowPatch {
                name: Some("New".to_owned()),
                ..Default::default()
            },
            utc("2024-01-01T01:00:00Z"),
        )
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        WorkflowServiceError::VersionConflict {
            expected: 99,
            current: 1
        }
    ));
    let after = repo.get(workflow.id).await.unwrap().unwrap();
    assert_eq!(after.name, "Orig");
    assert_eq!(after.version, 1);
    assert_eq!(
        event_types(&pool, "workflow", workflow.id).await,
        vec!["workflow.created", "config.versioned"]
    );
}

#[sqlx::test]
async fn update_success_increments_version_and_validates_definition(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Orig".to_owned(),
                description: Some("d".to_owned()),
                definition: notify_def("hi"),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();

    // Invalid replacement definition: no mutation, no event.
    let err = repo
        .update(
            workflow.id,
            None,
            WorkflowPatch {
                definition: Some(json!({"version": 1, "steps": []})),
                ..Default::default()
            },
            utc("2024-01-01T01:00:00Z"),
        )
        .await
        .unwrap_err();
    assert!(matches!(err, WorkflowServiceError::Validation { .. }));
    assert_eq!(repo.get(workflow.id).await.unwrap().unwrap().version, 1);

    let updated = repo
        .update(
            workflow.id,
            Some(1),
            WorkflowPatch {
                name: Some("Renamed".to_owned()),
                description: Some(None),
                definition: Some(notify_def("bye")),
                status: Some("disabled".to_owned()),
            },
            utc("2024-01-01T02:00:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(updated.name, "Renamed");
    assert_eq!(updated.description, None);
    assert_eq!(updated.status, "disabled");
    assert_eq!(updated.version, 2);
    assert_eq!(updated.definition["steps"][0]["message"], "bye");
    assert_eq!(
        event_types(&pool, "workflow", workflow.id).await,
        vec![
            "workflow.created",
            "config.versioned",
            "workflow.updated",
            "config.versioned"
        ]
    );
}

#[sqlx::test]
async fn list_paginates_with_next_cursor(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    let mut ids = Vec::new();
    for name in ["W1", "W2", "W3"] {
        let workflow = repo
            .create(
                NewWorkflow {
                    project_id: None,
                    name: name.to_owned(),
                    description: None,
                    definition: notify_def("hi"),
                },
                utc("2024-01-01T00:00:00Z"),
            )
            .await
            .unwrap();
        ids.push(workflow.id);
    }
    let page = repo.list(2, None).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert!(page.next_cursor.is_some());
    let page2 = repo.list(2, page.next_cursor.clone()).await.unwrap();
    assert_eq!(page2.items.len(), 1);
    assert_eq!(page2.next_cursor, None);
    let mut seen: Vec<Uuid> = page
        .items
        .iter()
        .chain(page2.items.iter())
        .map(|w| w.id)
        .collect();
    seen.sort();
    let mut expected = ids.clone();
    expected.sort();
    assert_eq!(seen, expected);
}

#[sqlx::test]
async fn create_run_makes_pending_run_and_waiting_dependency_parent(pool: PgPool) {
    let agent = setup(&pool).await;
    let second = insert_agent(&pool).await;
    let project = insert_project(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: Some(project),
                name: "Pipe".to_owned(),
                description: None,
                definition: agent_def(agent, Some(second)),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let run = repo
        .create_run(workflow.id, None, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap();
    assert_eq!(run.status, "pending");
    assert_eq!(run.workflow_id, workflow.id);
    assert_eq!(run.checkpoint["completed"], json!([]));
    assert_eq!(run.checkpoint["outputs"], json!({}));
    let task_id = run.task_id.expect("parent task");
    let task: (String, Uuid, Option<Uuid>, Option<String>) = sqlx::query_as(
        "SELECT status, agent_id, project_id, idempotency_key FROM tasks WHERE id = $1",
    )
    .bind(task_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        task.0, "WAITING_DEPENDENCY",
        "parent must not be claimable CREATED/READY"
    );
    assert_eq!(task.1, agent, "parent agent is the first agent-step agent");
    assert_eq!(task.2, Some(project));
    assert!(task.3.unwrap().starts_with("workflow-run:"));
    assert!(
        event_types(&pool, "task", task_id)
            .await
            .contains(&"task.created".to_string())
    );
    assert_eq!(
        event_types(&pool, "workflow_run", run.id).await,
        vec!["workflow.run_created"]
    );
}

#[sqlx::test]
async fn create_run_replay_with_same_key_returns_existing(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Pipe".to_owned(),
                description: None,
                definition: agent_def(agent, None),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let first = repo
        .create_run(
            workflow.id,
            Some("key-1".to_owned()),
            utc("2024-01-01T01:00:00Z"),
        )
        .await
        .unwrap();
    let second = repo
        .create_run(
            workflow.id,
            Some("key-1".to_owned()),
            utc("2024-01-01T02:00:00Z"),
        )
        .await
        .unwrap();
    assert_eq!(first.id, second.id);
    assert_eq!(first.task_id, second.task_id);
    assert_eq!(count(&pool, "SELECT count(*) FROM workflow_runs").await, 1);
    let task_key: String = sqlx::query_scalar("SELECT idempotency_key FROM tasks WHERE id = $1")
        .bind(first.task_id.unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(task_key, format!("workflow-run:{}:key-1", workflow.id));
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE type = 'workflow.run_created'"
        )
        .await,
        1
    );
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE type = 'task.created'"
        )
        .await,
        1
    );
}

#[sqlx::test]
async fn create_run_disabled_workflow_rejected_without_rows(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Pipe".to_owned(),
                description: None,
                definition: agent_def(agent, None),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    repo.update(
        workflow.id,
        None,
        WorkflowPatch {
            status: Some("disabled".to_owned()),
            ..Default::default()
        },
        utc("2024-01-01T01:00:00Z"),
    )
    .await
    .unwrap();
    let err = repo
        .create_run(workflow.id, None, utc("2024-01-01T02:00:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        WorkflowServiceError::InvalidTransition { ref from, .. } if from == "disabled"
    ));
    assert_eq!(count(&pool, "SELECT count(*) FROM workflow_runs").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 0);
}

#[sqlx::test]
async fn create_run_without_any_agent_is_honest_validation(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "NotifyOnly".to_owned(),
                description: None,
                definition: notify_def("hi"),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let err = repo
        .create_run(workflow.id, None, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, WorkflowServiceError::Validation { ref field, .. } if field == "agent_id"),
        "{err:?}"
    );
    assert_eq!(count(&pool, "SELECT count(*) FROM workflow_runs").await, 0);
    assert_eq!(count(&pool, "SELECT count(*) FROM tasks").await, 0);
}

#[sqlx::test]
async fn create_run_falls_back_to_existing_agent(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "NotifyOnly".to_owned(),
                description: None,
                definition: notify_def("hi"),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let run = repo
        .create_run(workflow.id, None, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap();
    let parent_agent: Uuid = sqlx::query_scalar("SELECT agent_id FROM tasks WHERE id = $1")
        .bind(run.task_id.unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parent_agent, agent);
}

#[sqlx::test]
async fn create_run_unknown_workflow_not_found(pool: PgPool) {
    setup(&pool).await;
    let repo = repo(&pool);
    let err = repo
        .create_run(Uuid::now_v7(), None, utc("2024-01-01T00:00:00Z"))
        .await
        .unwrap_err();
    assert!(matches!(err, WorkflowServiceError::NotFound(_)));
}

#[sqlx::test]
async fn list_runs_and_get_run(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Pipe".to_owned(),
                description: None,
                definition: agent_def(agent, None),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let r1 = repo
        .create_run(workflow.id, Some("k1".into()), utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap();
    let r2 = repo
        .create_run(workflow.id, Some("k2".into()), utc("2024-01-01T02:00:00Z"))
        .await
        .unwrap();
    let page = repo.list_runs(workflow.id, 10, None).await.unwrap();
    assert_eq!(page.items.len(), 2);
    assert_eq!(page.next_cursor, None);
    let mut ids: Vec<Uuid> = page.items.iter().map(|r| r.id).collect();
    ids.sort();
    assert_eq!(ids, vec![r1.id, r2.id]);
    assert_eq!(repo.get_run(r1.id).await.unwrap().unwrap().id, r1.id);
    assert!(repo.get_run(Uuid::now_v7()).await.unwrap().is_none());
    let err = repo.list_runs(Uuid::now_v7(), 10, None).await.unwrap_err();
    assert!(matches!(err, WorkflowServiceError::NotFound(_)));
}

#[sqlx::test]
async fn cancel_pending_run_is_idempotent_and_cancels_parent(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Pipe".to_owned(),
                description: None,
                definition: agent_def(agent, None),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let run = repo
        .create_run(workflow.id, None, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap();
    let cancelled = repo
        .cancel_run(run.id, utc("2024-01-01T02:00:00Z"))
        .await
        .unwrap();
    assert_eq!(cancelled.status, "cancelled");
    assert!(cancelled.ended_at.is_some());
    assert_eq!(cancelled.error.as_ref().unwrap()["code"], "cancelled");
    let parent_status: String = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
        .bind(run.task_id.unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parent_status, "CANCELLED");
    let again = repo
        .cancel_run(run.id, utc("2024-01-01T03:00:00Z"))
        .await
        .unwrap();
    assert_eq!(again.status, "cancelled");
    assert_eq!(
        count(
            &pool,
            "SELECT count(*) FROM events WHERE type = 'workflow.run_cancelled'"
        )
        .await,
        1
    );
}

#[sqlx::test]
async fn retry_rejects_non_failed_runs(pool: PgPool) {
    let agent = setup(&pool).await;
    let repo = repo(&pool);
    let workflow = repo
        .create(
            NewWorkflow {
                project_id: None,
                name: "Pipe".to_owned(),
                description: None,
                definition: agent_def(agent, None),
            },
            utc("2024-01-01T00:00:00Z"),
        )
        .await
        .unwrap();
    let run = repo
        .create_run(workflow.id, None, utc("2024-01-01T01:00:00Z"))
        .await
        .unwrap();
    let err = repo
        .retry_run(run.id, utc("2024-01-01T02:00:00Z"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, WorkflowServiceError::InvalidTransition { .. }),
        "{err:?}"
    );
    repo.cancel_run(run.id, utc("2024-01-01T03:00:00Z"))
        .await
        .unwrap();
    let err = repo
        .retry_run(run.id, utc("2024-01-01T04:00:00Z"))
        .await
        .unwrap_err();
    assert!(
        matches!(err, WorkflowServiceError::InvalidTransition { .. }),
        "{err:?}"
    );
}
