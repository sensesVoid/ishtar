//! AUT-05 API tests: schedule CRUD + cron/timezone field errors,
//! enable toggle via PUT, run-now (creates a run + task, leaves
//! `next_run_at` unchanged), runs list/detail, delete, execution
//! history filters + cursor pagination, and the workflow run detail
//! with step statuses + checkpoint. Real Postgres (scratch DB).

use std::sync::Arc;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{GatewayError, GatewayHealth, ModelGateway, PromptReceipt};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgExecutionRepository, PgMessageRepository,
    PgProjectRepository, PgReadiness, PgSessionRepository, PgTaskRepository, PgToolCallRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use ishtar_orchestrator::TaskService;
use ishtar_scheduler::{PgScheduleRepository, PgWorkflowRepository};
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
            std::env::temp_dir().join(format!("ishtar-aut05-test-{}", Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool.clone(), bus.clone()));
    let gateway: Arc<dyn ModelGateway> = Arc::new(FakeGateway);
    let schedules = Arc::new(PgScheduleRepository::new(pool.clone(), bus.clone()));
    let workflows = Arc::new(PgWorkflowRepository::new(pool.clone(), bus.clone()));
    let tasks = Arc::new(TaskService::new(
        PgTaskRepository::new(pool.clone(), bus.clone()),
        PgExecutionRepository::new(pool.clone()),
        PgToolCallRepository::new(pool.clone()),
    ));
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
    .with_schedules(schedules)
    .with_workflows(workflows)
    .with_tasks(tasks)
}

async fn setup(pool: &PgPool) -> AppState {
    MIGRATOR.run(pool).await.unwrap();
    state(pool.clone())
}

async fn insert_agent(pool: &PgPool, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO agents (id, name, instructions) VALUES ($1, $2, 'Do.')")
        .bind(id)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn insert_project(pool: &PgPool, name: &str) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query("INSERT INTO projects (id, name) VALUES ($1, $2)")
        .bind(id)
        .bind(name)
        .execute(pool)
        .await
        .unwrap();
    id
}

async fn insert_task(
    pool: &PgPool,
    agent_id: Uuid,
    project_id: Option<Uuid>,
    objective: &str,
    status: &str,
) -> Uuid {
    let id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO tasks (id, project_id, agent_id, objective, status, version) \
         VALUES ($1, $2, $3, $4, $5, 1)",
    )
    .bind(id)
    .bind(project_id)
    .bind(agent_id)
    .bind(objective)
    .bind(status)
    .execute(pool)
    .await
    .unwrap();
    id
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
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", "Bearer test-token");
    if body.is_some() {
        builder = builder.header("content-type", "application/json");
    }
    builder
        .body(Body::from(body.unwrap_or_default().to_owned()))
        .unwrap()
}

trait RouterOneshot {
    async fn router_oneshot(self, req: Request<Body>) -> axum::response::Response;
}
impl RouterOneshot for AppState {
    async fn router_oneshot(self, req: Request<Body>) -> axum::response::Response {
        router(self).oneshot(req).await.unwrap()
    }
}

fn schedule_body(agent_id: Uuid) -> Value {
    json!({
        "name": "Daily report",
        "agent_id": agent_id,
        "objective": "Produce the daily report",
        "cron": "0 9 * * *",
        "timezone": "Europe/London",
        "misfire_policy": "run_once",
        "retry_policy": {"max_attempts": 2, "backoff_secs": 30},
        "enabled": true,
    })
}

#[sqlx::test]
async fn schedule_crud_cron_validation_toggle_and_run_now(pool: PgPool) {
    let app = setup(&pool).await;
    let agent = insert_agent(&pool, "Reporter").await;

    // Unauthenticated rejected.
    let unauth = app
        .clone()
        .router_oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/schedules")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(unauth.status(), StatusCode::UNAUTHORIZED);

    // Invalid cron -> 422 field error on `cron`, nothing stored.
    let mut bad = schedule_body(agent);
    bad["cron"] = json!("not a cron");
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req("POST", "/api/v1/schedules", Some(&bad.to_string())))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["code"], "validation_error");
    assert_eq!(body["error"]["details"]["field"], "cron");

    // Invalid timezone -> 422 field error on `timezone`.
    let mut bad_tz = schedule_body(agent);
    bad_tz["timezone"] = json!("Bogus/Zone");
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req("POST", "/api/v1/schedules", Some(&bad_tz.to_string())))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["details"]["field"], "timezone");

    // Create a daily schedule; next_run_at is computed.
    let (status, created) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                "/api/v1/schedules",
                Some(&schedule_body(agent).to_string()),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    assert_eq!(created["name"], "Daily report");
    assert_eq!(created["cron"], "0 9 * * *");
    assert_eq!(created["timezone"], "Europe/London");
    assert_eq!(created["misfire_policy"], "run_once");
    assert_eq!(created["retry_policy"]["max_attempts"], 2);
    assert!(created["next_run_at"].is_string(), "{created}");
    let id = created["id"].as_str().unwrap().to_owned();
    let next_before = created["next_run_at"].clone();

    // List + get.
    let (status, list) = body_json(
        app.clone()
            .router_oneshot(req("GET", "/api/v1/schedules", None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list["items"].as_array().unwrap().len(), 1);
    let (status, fetched) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/schedules/{id}"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{fetched}");
    assert_eq!(fetched["id"], id);

    // Run now: 202, creates a run pointing at a new task, and does NOT
    // change next_run_at.
    let (status, run) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                &format!("/api/v1/schedules/{id}/run"),
                Some("{}"),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    assert_eq!(run["status"], "pending");
    assert_eq!(run["job_id"], id);
    assert!(run["task_id"].is_string(), "{run}");
    let run_id = run["id"].as_str().unwrap().to_owned();
    let task_id = run["task_id"].as_str().unwrap().to_owned();

    let (status, after) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/schedules/{id}"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        after["next_run_at"], next_before,
        "run now must not move next_run_at"
    );
    assert!(after["last_run_at"].is_string());

    // Runs list + detail link to the created task.
    let (status, runs) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/schedules/{id}/runs"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{runs}");
    assert_eq!(runs["items"].as_array().unwrap().len(), 1);
    assert_eq!(runs["items"][0]["task_id"], task_id);

    let (status, detail) = body_json(
        app.clone()
            .router_oneshot(req(
                "GET",
                &format!("/api/v1/schedules/{id}/runs/{run_id}"),
                None,
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["id"], run_id);

    // Cross-schedule run detail is 404.
    let (status, other) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                "/api/v1/schedules",
                Some(&schedule_body(agent).to_string()),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{other}");
    let other_id = other["id"].as_str().unwrap().to_owned();
    let (status, _) = body_json(
        app.clone()
            .router_oneshot(req(
                "GET",
                &format!("/api/v1/schedules/{other_id}/runs/{run_id}"),
                None,
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Toggle disable via PUT clears next_run_at; re-enable recomputes.
    let (status, disabled) = body_json(
        app.clone()
            .router_oneshot(req(
                "PUT",
                &format!("/api/v1/schedules/{id}"),
                Some(r#"{"enabled":false}"#),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{disabled}");
    assert_eq!(disabled["enabled"], false);
    assert!(disabled["next_run_at"].is_null());

    let (status, enabled) = body_json(
        app.clone()
            .router_oneshot(req(
                "PUT",
                &format!("/api/v1/schedules/{id}"),
                Some(r#"{"enabled":true}"#),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{enabled}");
    assert_eq!(enabled["enabled"], true);
    assert!(enabled["next_run_at"].is_string());

    // Delete removes the schedule (and its runs via cascade).
    let (status, deleted) = body_json(
        app.clone()
            .router_oneshot(req("DELETE", &format!("/api/v1/schedules/{id}"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["deleted"], true);
    let (status, _) = body_json(
        app.clone()
            .router_oneshot(req("GET", &format!("/api/v1/schedules/{id}"), None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[sqlx::test]
async fn history_filters_and_cursor_pagination(pool: PgPool) {
    let app = setup(&pool).await;
    let agent_a = insert_agent(&pool, "A").await;
    let agent_b = insert_agent(&pool, "B").await;
    let project = insert_project(&pool, "Atlas").await;

    let t1 = insert_task(&pool, agent_a, Some(project), "first", "COMPLETED").await;
    let _t2 = insert_task(&pool, agent_a, None, "second", "FAILED").await;
    let t3 = insert_task(&pool, agent_b, Some(project), "third", "COMPLETED").await;
    let _t4 = insert_task(&pool, agent_b, None, "fourth", "RUNNING").await;

    // Filter by status + agent.
    let uri = format!("/api/v1/history?status=COMPLETED&agent_id={agent_a}");
    let (status, body) = body_json(app.clone().router_oneshot(req("GET", &uri, None)).await).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["id"], t1.to_string());

    // Filter by project.
    let uri = format!("/api/v1/history?project_id={project}&limit=50");
    let (status, body) = body_json(app.clone().router_oneshot(req("GET", &uri, None)).await).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), 2);

    // Cursor pagination over all four (newest first, limit=2).
    let (status, page1) = body_json(
        app.clone()
            .router_oneshot(req("GET", "/api/v1/history?limit=2", None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{page1}");
    assert_eq!(page1["items"].as_array().unwrap().len(), 2);
    let cursor = page1["next_cursor"]
        .as_str()
        .expect("first page must have a next cursor")
        .to_owned();

    let cursor_enc = cursor.replace('+', "%2B").replace('|', "%7C");
    let uri = format!("/api/v1/history?limit=2&cursor={cursor_enc}");
    let (status, page2) = body_json(app.clone().router_oneshot(req("GET", &uri, None)).await).await;
    assert_eq!(status, StatusCode::OK, "{page2}");
    assert_eq!(page2["items"].as_array().unwrap().len(), 2);
    assert!(page2["next_cursor"].is_null());

    // No overlap between pages; t3 appears on one of them.
    let ids1: Vec<&str> = page1["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    let ids2: Vec<&str> = page2["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["id"].as_str().unwrap())
        .collect();
    assert!(
        ids1.iter()
            .chain(ids2.iter())
            .any(|id| *id == t3.to_string())
    );
    assert!(ids1.iter().all(|id| !ids2.contains(id)));

    // Date window far in the future matches nothing; invalid status 422.
    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req(
                "GET",
                "/api/v1/history?from=2999-01-01T00:00:00Z",
                None,
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["items"].as_array().unwrap().len(), 0);

    let (status, body) = body_json(
        app.clone()
            .router_oneshot(req("GET", "/api/v1/history?status=BOGUS", None))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["error"]["details"]["field"], "status");
}

#[sqlx::test]
async fn workflow_run_detail_shows_step_statuses_and_checkpoint(pool: PgPool) {
    let app = setup(&pool).await;
    let agent = insert_agent(&pool, "Worker").await;
    let definition = json!({"version": 1, "steps": [
        {"id": "a", "type": "agent", "agent_id": agent, "objective": "work"},
        {"id": "b", "type": "notify", "message": "done", "depends_on": ["a"]},
    ]});
    let (status, created) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                "/api/v1/workflows",
                Some(&json!({"name": "W", "definition": definition}).to_string()),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{created}");
    let workflow_id = created["id"].as_str().unwrap().to_owned();

    let (status, run) = body_json(
        app.clone()
            .router_oneshot(req(
                "POST",
                &format!("/api/v1/workflows/{workflow_id}/run"),
                Some("{}"),
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{run}");
    let run_id = run["id"].as_str().unwrap().to_owned();

    // Simulate step `a` completed via the checkpoint the executor writes.
    sqlx::query(
        "UPDATE workflow_runs SET checkpoint = $2::jsonb, status = 'running' WHERE id = $1",
    )
    .bind(run_id.parse::<Uuid>().unwrap())
    .bind(
        json!({"completed": ["a"], "outputs": {"a": {"task_id": "x"}}, "waiting": {}}).to_string(),
    )
    .execute(&pool)
    .await
    .unwrap();

    let (status, detail) = body_json(
        app.clone()
            .router_oneshot(req(
                "GET",
                &format!("/api/v1/workflows/{workflow_id}/runs/{run_id}"),
                None,
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{detail}");
    assert_eq!(detail["id"], run_id);
    assert_eq!(detail["workflow_id"], workflow_id);
    assert_eq!(detail["checkpoint"]["completed"][0], "a");
    let steps = detail["steps"].as_array().expect("steps array");
    assert_eq!(steps.len(), 2);
    let step_a = steps.iter().find(|s| s["id"] == "a").expect("step a");
    assert_eq!(step_a["type"], "agent");
    assert_eq!(step_a["status"], "completed");
    let step_b = steps.iter().find(|s| s["id"] == "b").expect("step b");
    assert_eq!(step_b["status"], "pending");

    // Wrong workflow id for the run is 404.
    let (status, _) = body_json(
        app.clone()
            .router_oneshot(req(
                "GET",
                &format!("/api/v1/workflows/{}/{run_id}", Uuid::now_v7()),
                None,
            ))
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}
