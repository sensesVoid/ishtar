//! Project repository tests against a real Postgres (isolated database each).

use ishtar_core::ports::ProjectRepository;
use ishtar_database::{MIGRATOR, PgProjectRepository};
use ishtar_domain::project::NewProject;
use sqlx::PgPool;

#[sqlx::test]
async fn create_and_fetch_project(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgProjectRepository::new(pool.clone());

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
    let repo = PgProjectRepository::new(pool);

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
