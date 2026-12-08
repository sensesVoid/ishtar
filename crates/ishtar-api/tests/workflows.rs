//! AUT-03 API tests: workflow CRUD + definition validation +
//! version conflict, run creation (202, parent task, idempotency
//! replay), disabled rejection, no-agent honesty, runs listing /
//! detail, cancel idempotency, retry guards. Real Postgres.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{GatewayError, GatewayHealth, ModelGateway, PromptReceipt};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_scheduler::PgWorkflowRepository;
use serde_json::{Value, json};
use sqlx::PgPool;
use tower::ServiceExt;
use uuid::Uuid;

struct FakeGateway;

#[async_trait::async_trait]
impl ModelGateway for FakeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Ok(GatewayHealth {
            version: "fake".into(),
            urls: vec![],
        })
    }
    async fn list_providers(
        &self,
    ) -> Result<Vec<ishtar_core::ports::ProviderSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn list_models(&self) -> Result<Vec<ishtar_core::ports::ModelSummary>, GatewayError> {
        Ok(vec![])
    }
    async fn create_session(
        &self,
        _r: ishtar_core::ports::CreateGatewaySession,
    ) -> Result<ishtar_core::ports::GatewaySession, GatewayError> {
        Ok(ishtar_core::ports::GatewaySession {
            id: "s".into(),
            title: None,
            model_provider: None,
            model_id: None,
            raw: json!({}),
        })
    }
    async fn archive_session(&self, _s: &str) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn prompt(
        &self,
        session_id: &str,
        _r: ishtar_core::ports::GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        Ok(PromptReceipt {
            message_id: "m".into(),
            session_id: session_id.into(),
            raw: json!({}),
        })
    }
    async fn interrupt(&self, _s: &str) -> Result<(), GatewayError> {
        Ok(())
    }
    async fn messages(
        &self,
        _s: &str,
    ) -> Result<Vec<ishtar_core::ports::GatewayMessage>, GatewayError> {
        Ok(vec![])
    }
    async fn set_instructions(
        &self,
        _s: &str,
        _e: Vec<ishtar_core::ports::InstructionEntry>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }
    fn subscribe(&self) -> tokio::sync::broadcast::Receiver<ishtar_core::ports::GatewayEvent> {
        tokio::sync::broadcast::channel(16).0.subscribe()
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn state(pool: PgPool) -> AppState {
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-wf-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let gateway: Arc<dyn ModelGateway> = Arc::new(FakeGateway);
    let workflows = Arc::new(PgWorkflowRepository::new(pool.clone(), bus.clone()));
    AppState::new(
        settings(),
        Arc::new(PgReadiness::new(pool.clone())),
        projects,
        Arc::new(PgSessionRepository::new(pool.clone(), bus.clone())),
        Arc::new(PgMessageRepository::new(pool.clone(), bus.clone())),
        gateway,
        artifacts,
        events,
        bus,
    )
    .with_workflows(workflows)
}

async fn setup(pool: &PgPool) -> AppState {
    MIGRATOR.run(pool).await.unwrap();
    state(pool.clone())
}

async fn insert_agent(pool: &PgPool) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, 'A', 'Do.')")
        .bind(id)
        .execute(pool)
        .await
        .unwrap();
    id
}

fn notify_def(message: &str) -> Value {
    json!({"version": 1, "steps": [{"id": "n", "type": "notify", "message": message}]})
}

async fn body_json(response: axum::response::Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or(Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, value)
}

fn req(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
    req_with_headers(method, uri, body, &[])
}

fn req_with_headers(
    method: &str,
    uri: &str,
    body: Option<&str>,
    headers: &[(&str, &str)],
) -> Request<Body> {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer test-token");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(Body::from(body.unwrap_or_default().to_owned()))
        .unwrap()
}

async fn create_workflow(app: &AppState, definition: Value) -> (StatusCode, Value) {
    let body = json!({"name": "W", "definition": definition}).to_string();
    body_json(
        app.clone()
            .router_oneshot(req("POST", "/api/v1/workflows", Some(&body)))
            .await,
    )
    .await
}

// Small helper so tests can pass the state by value into oneshot.
trait RouterOneshot {
    async fn router_oneshot(self, req: Request<Body>) -> axum::response::Response;
}
impl RouterOneshot for AppState {
    async fn router_oneshot(self, req: Request<Body>) -> axum::response::Response {
        router(self).oneshot(req).await.unwrap()
    }
}

#[sqlx::test]
async fn crud_validation_and_version_conflict(pool: PgPool) {
    let app = setup(&pool).await;

    // Unauthenticated is rejected by the shared middleware.
    let unauth = app
        .clone()
        .router_oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/workflows")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Create missing definition -> 422 validation_error.
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req("POST", "/api/v1/workflows", Some(r#"{"name":"W"}"#)))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    assert_eq!(body["error"]["details"]["field"], "definition");

    // Cyclic definition -> 422, nothing created.
    let cyclic = json!({"version": 1, "steps": [
        {"id": "a", "type": "notify", "message": "x", "depends_on": ["b"]},
        {"id": "b", "type": "notify", "message": "y", "depends_on": ["a"]},
    ]});
    let (status, body) = create_workflow(&app, cyclic).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");

    let (status, created) = create_workflow(&app, notify_def("hi")).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["version"], 1);
    assert_eq!(created["status"], "active");
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, list) = body_json(
        app.clone()
            .router_oneshot(req("GET", "/api/v1/workflows", None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    assert!(list["next_cursor"].is_null());

    let (status, fetched) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/workflows/{id}"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(fetched["id"], id);

    let missing = Uuid::now_v7();
    let (status, _) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/workflows/{missing}"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Stale expected_version -> 409 version_conflict, no mutation.
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req(
                "PUT",
                &format!("/api/v1/workflows/{id}"),
                Some(r#"{"expected_version":99,"name":"New"}"#),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "version_conflict");

    // Correct guard -> update applies + version increments.
    let (status, updated) = body_json(
        app.clone()
            .router_oneshot(req(
                "PUT",
                &format!("/api/v1/workflows/{id}"),
                Some(r#"{"expected_version":1,"name":"Renamed","status":"disabled"}"#),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");
    assert_eq!(updated["name"], "Renamed");
    assert_eq!(updated["status"], "disabled");
    assert_eq!(updated["version"], 2);
}

#[sqlx::test]
async fn run_creation_idempotency_lists_and_detail(pool: PgPool) {
    let app = setup(&pool).await;
    let agent = insert_agent(&pool).await;
    let definition = json!({"version": 1, "steps": [
        {"id": "a", "type": "agent", "agent_id": agent, "objective": "work"},
    ]});
    let (status, created) = create_workflow(&app, definition).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();

    let (status, run) = body_json(
        app.clone()
            .router_oneshot(req_with_headers(
                "POST",
                &format!("/api/v1/workflows/{id}/run"),
                Some("{}"),
                &[("Idempotency-Key", "run-1")],
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["status"], "pending");
    assert!(run["task_id"].is_string());
    let run_id = run["id"].as_str().unwrap().to_owned();

    // Replay with the same key returns the same run, no duplicate.
    let (status, replay) = body_json(
        app.clone()
            .router_oneshot(req_with_headers(
                "POST",
                &format!("/api/v1/workflows/{id}/run"),
                Some("{}"),
                &[("Idempotency-Key", "run-1")],
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert_eq!(replay["id"], run_id);

    // Parent task exists and is not claimable.
    let parent: (String, Uuid) = sqlx::query_as("SELECT status, agent_id FROM tasks WHERE id = $1")
        .bind(run["task_id"].as_str().unwrap().parse::<Uuid>().unwrap())
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(parent.0, "WAITING_DEPENDENCY");
    assert_eq!(parent.1, agent);

    let (status, runs) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/workflows/{id}/runs"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(runs["items"].as_array().unwrap().len(), 1);
    assert!(runs["next_cursor"].is_null());

    let (status, detail) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/workflow-runs/{run_id}"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail["id"], run_id);

    let missing = Uuid::now_v7();
    let (status, _) = body_json(
        app.clone()
            .router_oneshot(req(
                "GET",
                &format!("/api/v1/workflow-runs/{missing}"),
                None,
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn disabled_workflow_run_rejected(pool: PgPool) {
    let app = setup(&pool).await;
    insert_agent(&pool).await;
    let (status, created) = create_workflow(&app, notify_def("hi")).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_owned();
    let (status, updated) = body_json(
        app.clone()
            .router_oneshot(req(
                "PUT",
                &format!("/api/v1/workflows/{id}"),
                Some(r#"{"status":"disabled"}"#),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{updated}");

    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                &format!("/api/v1/workflows/{id}/run"),
                Some("{}"),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "invalid_transition");

    let (status, runs) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/workflows/{id}/runs"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(runs["items"].as_array().unwrap().len(), 0);
}

#[sqlx::test]
async fn run_without_any_agent_is_validation_error(pool: PgPool) {
    let app = setup(&pool).await;
    let (status, created) = create_workflow(&app, notify_def("hi")).await;
    assert_eq!(status, StatusCode::CREATED);
    let id = created["id"].as_str().unwrap().to_owned();
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                &format!("/api/v1/workflows/{id}/run"),
                Some("{}"),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    assert_eq!(body["error"]["details"]["field"], "agent_id");
}

#[sqlx::test]
async fn cancel_idempotent_and_retry_guards(pool: PgPool) {
    let app = setup(&pool).await;
    insert_agent(&pool).await;
    let (status, created) = create_workflow(&app, notify_def("hi")).await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let (status, run) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                &format!("/api/v1/workflows/{id}/run"),
                Some("{}"),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run_id = run["id"].as_str().unwrap().to_owned();

    // Retry of a pending run is an invalid transition.
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                &format!("/api/v1/workflow-runs/{run_id}/retry"),
                Some("{}"),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "invalid_transition");

    // Cancel works and is idempotent.
    for _ in 0..2 {
        let (status, body) = body_json(
            app.clone()
                .router_oneshot(req(
                    "POST",
                    &format!("/api/v1/workflow-runs/{run_id}/cancel"),
                    Some("{}"),
                ))
                .await,
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        assert_eq!(body["status"], "cancelled");
    }

    // Cancelled runs are not retryable (retry is failed-only).
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                &format!("/api/v1/workflow-runs/{run_id}/retry"),
                Some("{}"),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["error"]["code"], "invalid_transition");
}
