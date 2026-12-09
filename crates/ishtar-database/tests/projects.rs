//! Project repository tests against a real Postgres (isolated database each).

use ishtar_core::ports::ProjectRepository;
use ishtar_database::{MIGRATOR, PgProjectRepository};
use ishtar_domain::project::{NewProject, ProjectPatch};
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

    // Exactly one more event: the EXT-02 `config.versioned` append.
    let versioned = live.recv().await.expect("config.versioned published");
    assert_eq!(versioned.r#type, "config.versioned");
    assert_eq!(versioned.data["version"], 1);
    assert!(matches!(live.try_recv(), Err(TryRecvError::Empty)));
}

#[sqlx::test]
async fn update_and_archive_publish_after_commit(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();

    let bus = EventBus::new();
    let mut live = bus.subscribe();
    let repo = PgProjectRepository::new(pool.clone(), bus);

    let created = repo
        .create(NewProject {
            name: "Live".into(),
            description: Some("before".into()),
            instructions: "old".into(),
        })
        .await
        .unwrap();
    assert_eq!(live.recv().await.unwrap().r#type, "project.created");
    assert_eq!(created.metadata, serde_json::json!({}));
    assert_eq!(created.version, 1);
    let versioned = live.recv().await.unwrap();
    assert_eq!(versioned.r#type, "config.versioned");
    assert_eq!(versioned.data["version"], 1);

    let updated = repo
        .update(
            created.id,
            ProjectPatch {
                name: Some("Live II".into()),
                description: Some(None),
                instructions: Some("new".into()),
                expected_version: None,
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.name, "Live II");
    assert_eq!(updated.description, None);
    assert_eq!(updated.instructions, "new");
    assert_eq!(updated.version, 2);

    let event = live.recv().await.expect("project.updated published");
    assert_eq!(event.r#type, "project.updated");
    assert_eq!(event.aggregate.id, created.id);
    assert_eq!(event.data["name"], "Live II");
    let versioned = live.recv().await.expect("config.versioned published");
    assert_eq!(versioned.r#type, "config.versioned");
    assert_eq!(versioned.data["version"], 2);

    let archived = repo.archive(created.id).await.unwrap();
    assert_eq!(archived.status.as_str(), "archived");
    assert!(archived.archived_at.is_some());
    assert_eq!(archived.version, 3);

    let event = live.recv().await.expect("project.archived published");
    assert_eq!(event.r#type, "project.archived");
    assert_eq!(event.aggregate.id, created.id);
    let versioned = live.recv().await.expect("config.versioned published");
    assert_eq!(versioned.r#type, "config.versioned");
    assert_eq!(versioned.data["version"], 3);

    // The default list hides it; include_archived shows it.
    assert!(repo.list(false).await.unwrap().is_empty());
    assert_eq!(repo.list(true).await.unwrap().len(), 1);
}
