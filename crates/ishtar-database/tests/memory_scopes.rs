//! MEM-02 `memory_scopes` repository tests against a real Postgres
//! (isolated database each; migrations include 0006_memory.sql).

use std::path::Path;

use ishtar_core::ports::{MemoryScopeRepository, ProjectRepository, ScopeRef};
use ishtar_database::{MIGRATOR, PgMemoryScopeRepository, PgProjectRepository};
use ishtar_domain::project::NewProject;
use ishtar_events::EventBus;
use sqlx::PgPool;
use uuid::Uuid;

async fn create_project(pool: &PgPool) -> Uuid {
    let repo = PgProjectRepository::new(pool.clone(), EventBus::new());
    repo.create(NewProject {
        name: "Scoped".into(),
        description: None,
        instructions: "".into(),
    })
    .await
    .unwrap()
    .id
}

#[sqlx::test]
async fn ensure_global_and_project_scopes_are_idempotent_and_distinct(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let project_id = create_project(&pool).await;
    let scopes = PgMemoryScopeRepository::new(pool);

    let global_path = Path::new("root/global/memory.db");
    let first_global = scopes.ensure(ScopeRef::Global, global_path).await.unwrap();
    assert_eq!(first_global.scope, ScopeRef::Global);
    assert_eq!(first_global.db_path, "root/global/memory.db");

    // Racing/second ensures converge on the same single global row and
    // refresh its recorded path.
    let second_global = scopes
        .ensure(ScopeRef::Global, Path::new("other/global/memory.db"))
        .await
        .unwrap();
    assert_eq!(second_global.id, first_global.id);
    assert_eq!(second_global.db_path, "other/global/memory.db");

    let project_path = Path::new("root/projects/x/memory.db");
    let first_project = scopes
        .ensure(ScopeRef::Project(project_id), project_path)
        .await
        .unwrap();
    assert_eq!(first_project.scope, ScopeRef::Project(project_id));
    assert_ne!(first_project.id, first_global.id);

    let second_project = scopes
        .ensure(ScopeRef::Project(project_id), project_path)
        .await
        .unwrap();
    assert_eq!(second_project.id, first_project.id);

    assert_eq!(
        scopes
            .get(ScopeRef::Global)
            .await
            .unwrap()
            .expect("global row")
            .id,
        first_global.id
    );
    assert_eq!(
        scopes
            .get(ScopeRef::Project(project_id))
            .await
            .unwrap()
            .expect("project row")
            .id,
        first_project.id
    );
    assert_eq!(scopes.list().await.unwrap().len(), 2);
}

#[sqlx::test]
async fn scope_for_unknown_project_is_rejected_by_the_fk(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let scopes = PgMemoryScopeRepository::new(pool);

    let err = scopes
        .ensure(
            ScopeRef::Project(Uuid::now_v7()),
            Path::new("root/projects/ghost/memory.db"),
        )
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("database error"),
        "expected a database (FK) error, got {err:?}"
    );
    assert!(scopes.list().await.unwrap().is_empty());
}

#[sqlx::test]
async fn deleting_a_project_cascades_its_scope_row(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let project_id = create_project(&pool).await;
    let scopes = PgMemoryScopeRepository::new(pool.clone());

    scopes
        .ensure(
            ScopeRef::Project(project_id),
            Path::new("root/projects/x/memory.db"),
        )
        .await
        .unwrap();
    assert!(
        scopes
            .get(ScopeRef::Project(project_id))
            .await
            .unwrap()
            .is_some()
    );

    sqlx::query("DELETE FROM projects WHERE id = $1")
        .bind(project_id)
        .execute(&pool)
        .await
        .unwrap();

    assert!(
        scopes
            .get(ScopeRef::Project(project_id))
            .await
            .unwrap()
            .is_none(),
        "project scope row must cascade away with its project"
    );
}

#[sqlx::test]
async fn memory_retrievals_and_corrections_tables_accept_rows(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let project_id = create_project(&pool).await;

    // 0006's provenance tables exist with the planned columns
    // (including `degraded`); MEM-03 owns writing retrievals.
    sqlx::query(
        "INSERT INTO memory_retrievals (id, project_id, scope, query, items, tokens, degraded) \
         VALUES ($1, $2, 'global', 'deploys', '[{\"id\": 1}]'::jsonb, 42, true)",
    )
    .bind(Uuid::now_v7())
    .bind(project_id)
    .execute(&pool)
    .await
    .unwrap();

    sqlx::query(
        "INSERT INTO memory_corrections (id, scope, mem_table, mem_id, action, reason, before, after, actor) \
         VALUES ($1, 'global', 'fact', 7, 'correct', 'stale belief', '{}'::jsonb, '{}'::jsonb, 'tester')",
    )
    .bind(Uuid::now_v7())
    .execute(&pool)
    .await
    .unwrap();

    let degraded: bool = sqlx::query_scalar("SELECT degraded FROM memory_retrievals LIMIT 1")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert!(degraded);
}
