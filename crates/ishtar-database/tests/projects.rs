//! Project repository tests against a real Postgres (isolated database each).

use ishtar_core::ports::ProjectRepository;
use ishtar_database::{MIGRATOR, PgProjectRepository};
use ishtar_domain::project::NewProject;
use ishtar_events::EventBus;
use sqlx::PgPool;
use tokio::sync::broadcast::error::TryRecvError;

#[sqlx::test]
async fn create_and_fetch_project(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgProjectRepository::new(pool.clone(), EventBus::new());

    let created = repo
        .create(NewProject {
            name: "Atlas".into(),
            description: None,
            instructions: "".into(),
        })
        .await
        .unwrap();

    let fetched = repo.get(created.id).await.unwrap().unwrap();
    assert_eq!(fetched.name, "Atlas");
    assert_eq!(fetched.id, created.id);
}

#[sqlx::test]
async fn duplicate_project_name_is_allowed_but_blank_is_not(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgProjectRepository::new(pool, EventBus::new());

    assert!(
        repo.create(NewProject {
            name: "  ".into(),
            ..Default::default()
        })
        .await
        .is_err()
    );

    // No unique constraint on name: duplicates are allowed.
    repo.create(NewProject {
        name: "Same".into(),
        ..Default::default()
    })
    .await
    .unwrap();
    repo.create(NewProject {
        name: "Same".into(),
        ..Default::default()
    })
    .await
    .unwrap();
}

#[sqlx::test]
async fn create_publishes_project_created_after_commit(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();

    // Subscribe before the write so a correct publish-after-commit is observed.
    let bus = EventBus::new();
    let mut live = bus.subscribe();
    let repo = PgProjectRepository::new(pool, bus);

    let created = repo
        .create(NewProject {
            name: "Live".into(),
            description: None,
            instructions: "".into(),
        })
        .await
        .unwrap();

    let event = live.recv().await.expect("project.created published");
    assert_eq!(event.r#type, "project.created");
    assert_eq!(event.aggregate.id, created.id);
    assert_eq!(event.data["name"], "Live");
    assert!(event.seq >= 1, "seq is assigned by the database");

    // Nothing else was published for this create.
    assert!(matches!(live.try_recv(), Err(TryRecvError::Empty)));
}
