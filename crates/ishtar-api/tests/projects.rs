//! Project HTTP tests against a real Postgres (one isolated database per test).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_core::config::Settings;
use ishtar_database::{MIGRATOR, PgProjectRepository, PgReadiness};
use ishtar_events::{EventBus, PgEventStore};
use sqlx::PgPool;
use tower::ServiceExt;

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn state(pool: PgPool) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let events = Arc::new(PgEventStore::new(pool, bus.clone()));
    AppState::new(settings(), readiness, projects, events, bus)
}

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn post_project(body: &'static str) -> Request<Body> {
    Request::builder()
        .method("POST")
        .uri("/api/v1/projects")
        .header("authorization", "Bearer test-token")
        .header("content-type", "application/json")
        .body(Body::from(body))
        .unwrap()
}

#[sqlx::test]
async fn create_project_emits_event_and_persists(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone()));

    let response = app
        .oneshot(post_project(
            r#"{"name":"Atlas","description":"Q1 research"}"#,
        ))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::CREATED);
    let body = body_json(response).await;
    assert_eq!(body["name"], "Atlas");
    assert_eq!(body["description"], "Q1 research");
    assert_eq!(body["status"], "active");
    let id = body["id"].as_str().unwrap().to_owned();

    // The project and its event are written atomically.
    let event_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'project.created'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(event_count, 1);

    // And the project is actually persisted.
    let persisted: Option<String> = sqlx::query_scalar("SELECT name FROM projects WHERE id = $1")
        .bind(uuid::Uuid::parse_str(&id).unwrap())
        .fetch_optional(&pool)
        .await
        .unwrap();
    assert_eq!(persisted.as_deref(), Some("Atlas"));
}

#[sqlx::test]
async fn list_and_get_project(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool.clone()));

    let created = app
        .clone()
        .oneshot(post_project(r#"{"name":"Apollo"}"#))
        .await
        .unwrap();
    assert_eq!(created.status(), StatusCode::CREATED);
    let created = body_json(created).await;
    let id = created["id"].as_str().unwrap().to_owned();

    let list = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/api/v1/projects")
                .header("authorization", "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(list.status(), StatusCode::OK);
    let list = body_json(list).await;
    let items = list["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["name"], "Apollo");

    let get = app
        .oneshot(
            Request::builder()
                .uri(format!("/api/v1/projects/{id}"))
                .header("authorization", "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(get.status(), StatusCode::OK);
    let get = body_json(get).await;
    assert_eq!(get["id"], id);
}

#[sqlx::test]
async fn create_project_blank_name_is_rejected(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let app = router(state(pool));

    let response = app
        .oneshot(post_project(r#"{"name":"   "}"#))
        .await
        .unwrap();

    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "validation_error");
}
