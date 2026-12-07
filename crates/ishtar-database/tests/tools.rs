//! Tool registry projection + assignment tests (AGT-02) against a
//! real Postgres (isolated database each).

use std::time::Duration;

use ishtar_core::ports::{NewToolRecord, Risk, ToolDescriptor, ToolRepository};
use ishtar_database::{MIGRATOR, PgToolRepository};
use serde_json::json;
use sqlx::PgPool;
use uuid::Uuid;

fn descriptor(key: &str, name: &str) -> ToolDescriptor {
    ToolDescriptor {
        key: key.to_owned(),
        name: name.to_owned(),
        description: format!("{name} description"),
        input_schema: json!({"type": "object", "additionalProperties": false}),
        output_schema: json!({"type": "object"}),
        risk: Risk::Low,
        timeout: Duration::from_secs(30),
    }
}

fn record(key: &str, enabled: bool) -> NewToolRecord {
    NewToolRecord {
        descriptor: descriptor(key, key),
        handler: key.to_owned(),
        enabled,
    }
}

async fn insert_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO agents (id, name, instructions) VALUES ($1, 'Tool Tester', 'Use tools.')",
    )
    .bind(id)
    .execute(pool)
    .await
    .unwrap();
    id
}

#[sqlx::test]
async fn upsert_inserts_then_refresh_preserves_id_and_enabled(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgToolRepository::new(pool.clone());

    let first = repo.upsert(record("artifact.create", true)).await.unwrap();
    assert_eq!(first.key(), "artifact.create");
    assert!(first.enabled);
    assert_eq!(first.descriptor.timeout, Duration::from_secs(30));
    assert_eq!(first.handler, "artifact.create");

    // Operator disables it; a startup re-registration must not
    // re-enable it, change its id, or lose the refreshed contract.
    repo.set_enabled("artifact.create", false).await.unwrap();
    let mut refreshed = record("artifact.create", true);
    refreshed.descriptor.name = "Create artifact (v2)".to_owned();
    refreshed.descriptor.risk = Risk::Medium;
    refreshed.descriptor.timeout = Duration::from_secs(45);
    let second = repo.upsert(refreshed).await.unwrap();
    assert_eq!(second.id, first.id);
    assert!(
        !second.enabled,
        "enabled is preserved across re-registration"
    );
    assert_eq!(second.descriptor.name, "Create artifact (v2)");
    assert_eq!(second.descriptor.risk, Risk::Medium);
    assert_eq!(second.descriptor.timeout, Duration::from_secs(45));

    // Re-enabling explicitly works and find/list see it.
    let enabled = repo.set_enabled("artifact.create", true).await.unwrap();
    assert!(enabled.enabled);
    assert_eq!(
        repo.find_by_key("artifact.create")
            .await
            .unwrap()
            .unwrap()
            .id,
        first.id
    );
    assert!(repo.find_by_key("nope.nope").await.unwrap().is_none());
    assert_eq!(repo.list(false).await.unwrap().len(), 1);
    assert_eq!(repo.list(true).await.unwrap().len(), 1);
}

#[sqlx::test]
async fn shell_row_can_be_inserted_disabled(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgToolRepository::new(pool);
    let shell = repo.upsert(record("shell.exec", false)).await.unwrap();
    assert!(!shell.enabled);
    assert!(repo.list(true).await.unwrap().is_empty());
    assert_eq!(repo.list(false).await.unwrap().len(), 1);
}

#[sqlx::test]
async fn assign_list_unassign_and_agent_tool(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgToolRepository::new(pool.clone());
    let agent_id = insert_agent(&pool).await;
    let tool = repo.upsert(record("web.search", true)).await.unwrap();

    let assignment = repo
        .assign(agent_id, tool.id, json!({"limit": 3}), true)
        .await
        .unwrap();
    assert_eq!(assignment.tool_key, "web.search");
    assert_eq!(assignment.config, json!({"limit": 3}));
    assert!(assignment.enabled);

    // Re-assign updates config/enabled in place.
    let updated = repo
        .assign(agent_id, tool.id, json!({"limit": 5}), false)
        .await
        .unwrap();
    assert_eq!(updated.config, json!({"limit": 5}));
    assert!(!updated.enabled);

    let listed = repo.list_agent_tools(agent_id).await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].tool_key, "web.search");
    let fetched = repo
        .agent_tool(agent_id, "web.search")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched.tool_id, tool.id);
    assert!(
        repo.agent_tool(agent_id, "web.fetch")
            .await
            .unwrap()
            .is_none()
    );

    // Registry refresh must not delete assignments.
    repo.upsert(record("web.search", true)).await.unwrap();
    assert_eq!(repo.list_agent_tools(agent_id).await.unwrap().len(), 1);

    assert!(repo.unassign(agent_id, tool.id).await.unwrap());
    assert!(!repo.unassign(agent_id, tool.id).await.unwrap());
    assert!(repo.list_agent_tools(agent_id).await.unwrap().is_empty());
}

#[sqlx::test]
async fn assign_rejects_unknown_agent_and_tool(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgToolRepository::new(pool.clone());
    let agent_id = insert_agent(&pool).await;
    let tool = repo.upsert(record("web.search", true)).await.unwrap();

    assert!(
        repo.assign(Uuid::now_v7(), tool.id, json!({}), true)
            .await
            .is_err()
    );
    assert!(
        repo.assign(agent_id, Uuid::now_v7(), json!({}), true)
            .await
            .is_err()
    );
    // set_enabled on an unknown key is a not-found, not a silent no-op.
    assert!(repo.set_enabled("nope.nope", true).await.is_err());
}

#[sqlx::test]
async fn assignments_cascade_on_agent_and_tool_delete(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgToolRepository::new(pool.clone());
    let agent_id = insert_agent(&pool).await;
    let tool = repo.upsert(record("web.search", true)).await.unwrap();
    repo.assign(agent_id, tool.id, json!({}), true)
        .await
        .unwrap();

    sqlx::query("DELETE FROM tools WHERE id = $1")
        .bind(tool.id)
        .execute(&pool)
        .await
        .unwrap();
    assert!(repo.list_agent_tools(agent_id).await.unwrap().is_empty());

    let tool2 = repo.upsert(record("web.fetch", true)).await.unwrap();
    repo.assign(agent_id, tool2.id, json!({}), true)
        .await
        .unwrap();
    sqlx::query("DELETE FROM agents WHERE id = $1")
        .bind(agent_id)
        .execute(&pool)
        .await
        .unwrap();
    let remaining: i64 = sqlx::query_scalar("SELECT count(*) FROM agent_tools")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(remaining, 0);
}
