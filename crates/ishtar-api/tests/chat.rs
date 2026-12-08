//! Chat HTTP tests against a real Postgres (one isolated database per
//! test) with a fake [`ModelGateway`] (COR-03). The fake records prompts
//! and interrupts, lets each test push normalized gateway events through
//! its broadcast sender after the prompt returns, and serves a
//! configurable `messages()` projection for the completion mirror.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, InstructionEntry, MessageRepository,
    MirroredMessage, MirroredPart, ModelGateway, ModelSummary, PromptReceipt, ProviderSummary,
};
use ishtar_database::{
    MIGRATOR, PgArtifactRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository,
};
use ishtar_domain::message::{MessageRole, MessageStatus, OutputMode, PartType};
use ishtar_events::{EventBus, PgEventStore};
use serde_json::{Value, json};
use sqlx::PgPool;
use tokio::sync::Mutex as TokioMutex;
use tokio::sync::broadcast;
use tower::ServiceExt;
use uuid::Uuid;

struct FakeGateway {
    session_counter: AtomicUsize,
    prompt_counter: AtomicUsize,
    prompts: TokioMutex<Vec<(String, GatewayPrompt)>>,
    interrupts: TokioMutex<Vec<String>>,
    mirrored: TokioMutex<Vec<GatewayMessage>>,
    /// One-shot gateway failures for the COR-07 mapping tests: the next
    /// prompt (or interrupt) fails with this error instead of succeeding.
    prompt_error: TokioMutex<Option<GatewayError>>,
    interrupt_error: TokioMutex<Option<GatewayError>>,
    sender: broadcast::Sender<GatewayEvent>,
}

impl FakeGateway {
    fn new() -> Arc<Self> {
        let (sender, _) = broadcast::channel(64);
        Arc::new(Self {
            session_counter: AtomicUsize::new(0),
            prompt_counter: AtomicUsize::new(0),
            prompts: TokioMutex::new(Vec::new()),
            interrupts: TokioMutex::new(Vec::new()),
            mirrored: TokioMutex::new(Vec::new()),
            prompt_error: TokioMutex::new(None),
            interrupt_error: TokioMutex::new(None),
            sender,
        })
    }

    async fn set_prompt_error(&self, error: GatewayError) {
        *self.prompt_error.lock().await = Some(error);
    }

    async fn set_interrupt_error(&self, error: GatewayError) {
        *self.interrupt_error.lock().await = Some(error);
    }

    fn emit(&self, event: GatewayEvent) {
        // No subscribers is fine; tests emit after prompting subscribed.
        let _ = self.sender.send(event);
    }

    async fn prompts(&self) -> Vec<(String, GatewayPrompt)> {
        self.prompts.lock().await.clone()
    }

    async fn interrupts(&self) -> Vec<String> {
        self.interrupts.lock().await.clone()
    }

    async fn set_mirrored(&self, messages: Vec<GatewayMessage>) {
        *self.mirrored.lock().await = messages;
    }
}

#[async_trait]
impl ModelGateway for FakeGateway {
    async fn health(&self) -> Result<GatewayHealth, GatewayError> {
        Ok(GatewayHealth {
            version: "fake".to_owned(),
            urls: Vec::new(),
        })
    }

    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError> {
        Ok(Vec::new())
    }

    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        Ok(Vec::new())
    }

    async fn create_session(
        &self,
        request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        let n = self.session_counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(GatewaySession {
            id: format!("ses_fake_{n}"),
            title: request.title,
            model_provider: request
                .model
                .as_ref()
                .map(|model| model.provider_id.clone()),
            model_id: request.model.as_ref().map(|model| model.model_id.clone()),
            raw: json!({}),
        })
    }

    async fn archive_session(&self, _session_id: &str) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn prompt(
        &self,
        session_id: &str,
        request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        self.prompts
            .lock()
            .await
            .push((session_id.to_owned(), request));
        if let Some(error) = self.prompt_error.lock().await.take() {
            return Err(error);
        }
        let n = self.prompt_counter.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(PromptReceipt {
            message_id: format!("msg_user_{n}"),
            session_id: session_id.to_owned(),
            raw: json!({}),
        })
    }

    async fn interrupt(&self, session_id: &str) -> Result<(), GatewayError> {
        self.interrupts.lock().await.push(session_id.to_owned());
        if let Some(error) = self.interrupt_error.lock().await.take() {
            return Err(error);
        }
        Ok(())
    }

    async fn messages(&self, _session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        Ok(self.mirrored.lock().await.clone())
    }

    async fn set_instructions(
        &self,
        _session_id: &str,
        _entries: Vec<InstructionEntry>,
    ) -> Result<(), GatewayError> {
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent> {
        self.sender.subscribe()
    }
}

fn settings() -> Settings {
    Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "test-token".into()),
    ])
    .unwrap()
}

fn state(pool: PgPool, gateway: Arc<FakeGateway>) -> AppState {
    let readiness = Arc::new(PgReadiness::new(pool.clone()));
    let bus = EventBus::new();
    let projects = Arc::new(PgProjectRepository::new(pool.clone(), bus.clone()));
    let sessions = Arc::new(PgSessionRepository::new(pool.clone(), bus.clone()));
    let messages = Arc::new(PgMessageRepository::new(pool.clone(), bus.clone()));
    let gateway_dyn: Arc<dyn ModelGateway> = gateway;
    let artifacts = Arc::new(ArtifactService::new(
        Arc::new(PgArtifactRepository::new(pool.clone(), bus.clone())),
        Arc::new(FsBlobStore::new(
            std::env::temp_dir().join(format!("ishtar-test-{}", uuid::Uuid::now_v7())),
        )),
        projects.clone(),
    ));
    let events = Arc::new(PgEventStore::new(pool, bus.clone()));
    AppState::new(
        settings(),
        readiness,
        projects,
        sessions,
        messages,
        gateway_dyn,
        artifacts,
        events,
        bus,
    )
}

async fn body_json(response: axum::response::Response) -> Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn request(method: &str, uri: &str, body: Option<&str>) -> Request<Body> {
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

/// Create a session through the API; returns (ishtar id, opencode id).
async fn create_session(app: &axum::Router, body: &str) -> (String, String) {
    let response = app
        .clone()
        .oneshot(request("POST", "/api/v1/sessions", Some(body)))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::CREATED);
    let value = body_json(response).await;
    (
        value["id"].as_str().unwrap().to_owned(),
        value["opencode_session_id"].as_str().unwrap().to_owned(),
    )
}

async fn post_message(
    app: &axum::Router,
    session_id: &str,
    body: &str,
) -> axum::response::Response {
    app.clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/messages"),
            Some(body),
        ))
        .await
        .unwrap()
}

async fn get_messages(app: &axum::Router, session_id: &str) -> Value {
    let response = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/sessions/{session_id}/messages"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    body_json(response).await["items"].clone()
}

/// Poll the transcript until `pred` holds for the items array.
async fn wait_for_messages(
    app: &axum::Router,
    session_id: &str,
    pred: impl Fn(&Value) -> bool,
) -> Value {
    let mut last = json!(null);
    for _ in 0..100 {
        last = get_messages(app, session_id).await;
        if pred(&last) {
            return last;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("transcript never reached the expected state; last: {last}");
}

fn assistants(items: &Value) -> Vec<Value> {
    items
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["role"] == "assistant")
        .cloned()
        .collect()
}

fn ev(opencode_session: &str, kind: GatewayEventKind, payload: Value) -> GatewayEvent {
    GatewayEvent {
        event_id: None,
        session_id: Some(opencode_session.to_owned()),
        kind,
        payload,
    }
}

#[sqlx::test]
async fn prompt_persists_user_message_and_returns_202(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Chat"}"#).await;

    let response = post_message(&app, &session_id, r#"{"text":"hello ISHTAR"}"#).await;
    assert_eq!(response.status(), StatusCode::ACCEPTED);
    let body = body_json(response).await;
    let user_id = body["message_id"].as_str().unwrap().to_owned();
    assert!(Uuid::parse_str(&user_id).is_ok(), "message_id is a UUID");
    assert_eq!(body["turn_id"], "msg_user_1");
    assert!(body["assistant_message_id"].as_str().is_some());

    let prompts = gateway.prompts().await;
    assert_eq!(prompts.len(), 1);
    assert_eq!(prompts[0].0, opencode_id);
    assert_eq!(prompts[0].1.text, "hello ISHTAR");
    assert_ne!(prompts[0].1.idempotency_key, Uuid::nil());

    let items = get_messages(&app, &session_id).await;
    let array = items.as_array().unwrap();
    assert_eq!(array.len(), 2);
    assert_eq!(array[0]["role"], "user");
    assert_eq!(array[0]["status"], "completed");
    assert_eq!(array[0]["parts"][0]["part_type"], "text");
    assert_eq!(array[0]["parts"][0]["content"]["text"], "hello ISHTAR");
    assert_eq!(array[1]["role"], "assistant");
    assert_eq!(array[1]["status"], "streaming");
    assert_eq!(array[1]["attempt"], 1);

    // The session's last_message_at advanced and both starts were logged.
    let session = app
        .clone()
        .oneshot(request(
            "GET",
            &format!("/api/v1/sessions/{session_id}"),
            None,
        ))
        .await
        .unwrap();
    let session = body_json(session).await;
    assert!(!session["last_message_at"].is_null());

    let started: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'message.started'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(started, 2);
}

#[sqlx::test]
async fn text_deltas_create_one_assistant_message_with_ordered_parts(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Stream"}"#).await;
    let prompted = post_message(&app, &session_id, r#"{"text":"hello"}"#).await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);

    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "delta": "Hello "}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "delta": "from ISHTAR"}),
    ));
    gateway
        .set_mirrored(vec![
            GatewayMessage {
                id: "msg_user_1".to_owned(),
                role: "user".to_owned(),
                raw: json!({"id": "msg_user_1", "type": "user", "payload": {"text": "hello"}}),
            },
            GatewayMessage {
                id: "msg_asst_1".to_owned(),
                role: "assistant".to_owned(),
                raw: json!({
                    "id": "msg_asst_1", "type": "assistant",
                    "model": {"id": "m1", "providerID": "opencode"},
                    "content": [{"type": "text", "text": "Hello from ISHTAR"}]
                }),
            },
        ])
        .await;
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextEnded,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "text": "Hello from ISHTAR"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ExecutionSucceeded,
        json!({}),
    ));

    // Wait for the completion mirror too (it fills the model on the
    // message TextEnded already completed).
    let items = wait_for_messages(&app, &session_id, |items| {
        assistants(items)
            .iter()
            .any(|a| a["status"] == "completed" && a["model_provider"] == "opencode")
    })
    .await;
    let found = assistants(&items);
    assert_eq!(found.len(), 1, "one assistant message: {items}");
    let assistant = &found[0];
    assert_eq!(assistant["opencode_message_id"], "msg_asst_1");
    assert_eq!(assistant["model_provider"], "opencode");
    assert_eq!(assistant["model_id"], "m1");
    let parts = assistant["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["part_type"], "text");
    assert_eq!(parts[0]["content"]["text"], "Hello from ISHTAR");
    assert_eq!(parts[0]["content"]["status"], "completed");

    // Exactly one completion event and one delta per streamed chunk.
    let assistant_id = assistant["id"].as_str().unwrap();
    let completed: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'message.completed' AND payload->>'message_id' = $1",
    )
    .bind(assistant_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(completed, 1);
    let deltas: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'message.delta' AND payload->>'message_id' = $1",
    )
    .bind(assistant_id)
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(deltas, 2);
}

#[sqlx::test]
async fn tool_events_create_and_update_a_tool_part(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Tools"}"#).await;
    let prompted = post_message(&app, &session_id, r#"{"text":"read it"}"#).await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);

    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ToolInputStarted,
        json!({"assistantMessageID": "msg_asst_1", "id": "toolu_1", "name": "read"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ToolCalled,
        json!({"assistantMessageID": "msg_asst_1", "id": "toolu_1",
               "input": {"path": "README.md"}, "executed": true}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ToolSucceeded,
        json!({"assistantMessageID": "msg_asst_1", "id": "toolu_1",
               "content": [{"type": "text", "text": "file contents"}], "executed": true}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "delta": "done"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextEnded,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "text": "done"}),
    ));

    let items = wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| a["status"] == "completed")
    })
    .await;
    let found = assistants(&items);
    assert_eq!(found.len(), 1);
    let parts = found[0]["parts"].as_array().unwrap();
    let tool_parts: Vec<&Value> = parts
        .iter()
        .filter(|part| part["part_type"] == "tool")
        .collect();
    assert_eq!(tool_parts.len(), 1, "one tool part: {parts:?}");
    let tool = tool_parts[0]["content"].clone();
    assert_eq!(tool["name"], "read");
    assert_eq!(tool["status"], "completed");
    assert_eq!(tool["input"]["path"], "README.md");
    assert!(tool["output"].to_string().contains("file contents"));

    // Parts are ordinal-ordered: the tool part was created before the text.
    assert!(
        tool_parts[0]["ordinal"].as_i64().unwrap() < parts[1usize]["ordinal"].as_i64().unwrap()
    );

    for (event_type, expected) in [("tool_call.started", 1_i64), ("tool_call.completed", 1)] {
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM events WHERE type = $1")
            .bind(event_type)
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(count, expected, "{event_type}");
    }
}

#[sqlx::test]
async fn execution_failure_marks_assistant_failed(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Fails"}"#).await;
    let prompted = post_message(&app, &session_id, r#"{"text":"boom"}"#).await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);

    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "delta": "partial"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ExecutionFailed,
        json!({"error": "model exploded"}),
    ));

    let items = wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| a["status"] == "failed")
    })
    .await;
    let found = assistants(&items);
    assert_eq!(found.len(), 1);
    let parts = found[0]["parts"].as_array().unwrap();
    let error_part = parts
        .iter()
        .find(|part| part["part_type"] == "error")
        .expect("an error part is stored");
    assert!(
        error_part["content"]["error"]
            .as_str()
            .unwrap()
            .contains("model exploded")
    );

    let failed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'message.failed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!(failed, 1);
}

#[sqlx::test]
async fn duplicate_opencode_message_id_does_not_create_a_second_row(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Dupes"}"#).await;
    let prompted = post_message(&app, &session_id, r#"{"text":"hi"}"#).await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);

    for _ in 0..2 {
        gateway.emit(ev(
            &opencode_id,
            GatewayEventKind::TextStarted,
            json!({"assistantMessageID": "msg_asst_1", "ordinal": 0}),
        ));
        gateway.emit(ev(
            &opencode_id,
            GatewayEventKind::TextDelta,
            json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "delta": "abc"}),
        ));
        gateway.emit(ev(
            &opencode_id,
            GatewayEventKind::TextEnded,
            json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "text": "abc"}),
        ));
    }

    wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| a["status"] == "completed")
    })
    .await;
    // Give any replay processing a moment, then assert the invariant.
    tokio::time::sleep(Duration::from_millis(300)).await;
    let items = get_messages(&app, &session_id).await;
    let found = assistants(&items);
    assert_eq!(found.len(), 1, "no duplicate assistant row: {found:?}");
    let parts = found[0]["parts"].as_array().unwrap();
    assert_eq!(parts.len(), 1);
    assert_eq!(parts[0]["content"]["text"], "abc");
}

#[sqlx::test]
async fn interrupt_calls_gateway_and_marks_active_message_interrupted(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Stop"}"#).await;
    let prompted = post_message(&app, &session_id, r#"{"text":"long answer"}"#).await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);

    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "delta": "working"}),
    ));
    wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| {
            a["status"] == "streaming"
                && a["parts"].as_array().is_some_and(|parts| !parts.is_empty())
        })
    })
    .await;

    let stopped = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/interrupt"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
    assert_eq!(gateway.interrupts().await, vec![opencode_id.clone()]);

    let items = get_messages(&app, &session_id).await;
    let found = assistants(&items);
    assert_eq!(found[0]["status"], "interrupted");

    // A late execution-interrupted event from the gateway must not
    // double-emit the failure event.
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ExecutionInterrupted,
        json!({}),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    let interrupted_events: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM events WHERE type = 'message.failed' AND payload->>'reason' = 'interrupted'",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(interrupted_events, 1);
}

#[sqlx::test]
async fn retry_starts_attempt_2_without_deleting_attempt_1(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Retry"}"#).await;
    let prompted = post_message(&app, &session_id, r#"{"text":"try again please"}"#).await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);

    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_1", "ordinal": 0, "delta": "partial"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ExecutionFailed,
        json!({"error": "boom"}),
    ));
    let items = wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| a["status"] == "failed")
    })
    .await;
    let first_id = assistants(&items)[0]["id"].as_str().unwrap().to_owned();

    let retried = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/retry"),
            Some(&format!(r#"{{"message_id":"{first_id}"}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(retried.status(), StatusCode::ACCEPTED);
    let body = body_json(retried).await;
    assert_eq!(body["turn_id"], "msg_user_2");
    let second_prompts = gateway.prompts().await;
    assert_eq!(second_prompts.len(), 2);
    assert_eq!(second_prompts[1].1.text, "try again please");

    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_2", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_2", "ordinal": 0, "delta": "second try"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextEnded,
        json!({"assistantMessageID": "msg_asst_2", "ordinal": 0, "text": "second try"}),
    ));

    let items = wait_for_messages(&app, &session_id, |items| {
        assistants(items)
            .iter()
            .any(|a| a["attempt"] == 2 && a["status"] == "completed")
    })
    .await;
    let found = assistants(&items);
    assert_eq!(found.len(), 2, "both attempts remain: {found:?}");
    let attempt1 = found.iter().find(|a| a["attempt"] == 1).unwrap();
    let attempt2 = found.iter().find(|a| a["attempt"] == 2).unwrap();
    assert_eq!(attempt1["status"], "failed");
    assert_eq!(attempt1["parts"][0]["content"]["text"], "partial");
    assert_eq!(attempt2["status"], "completed");
    assert_eq!(attempt2["parts"][0]["content"]["text"], "second try");
}

#[sqlx::test]
async fn prompt_validates_session_state_and_text(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool, gateway));
    let (session_id, _opencode_id) = create_session(&app, r#"{"title":"Guarded"}"#).await;

    // Unknown session -> 404.
    let missing = Uuid::now_v7();
    let unknown = post_message(&app, &missing.to_string(), r#"{"text":"hi"}"#).await;
    assert_eq!(unknown.status(), StatusCode::NOT_FOUND);

    // Blank text -> 422.
    let blank = post_message(&app, &session_id, r#"{"text":"   "}"#).await;
    assert_eq!(blank.status(), StatusCode::UNPROCESSABLE_ENTITY);

    // Archived session -> 409.
    let archived = app
        .clone()
        .oneshot(request(
            "DELETE",
            &format!("/api/v1/sessions/{session_id}"),
            None,
        ))
        .await
        .unwrap();
    assert_eq!(archived.status(), StatusCode::OK);
    let after_archive = post_message(&app, &session_id, r#"{"text":"hi"}"#).await;
    assert_eq!(after_archive.status(), StatusCode::CONFLICT);
}

fn error_part(assistant: &Value) -> Value {
    assistant["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["part_type"] == "error")
        .expect("failed assistant carries an error part")["content"]
        .clone()
}

#[sqlx::test]
async fn rate_limited_prompt_returns_429_retry_after_and_persists_error_part(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, _opencode_id) = create_session(&app, r#"{"title":"Limited"}"#).await;

    gateway
        .set_prompt_error(GatewayError::RateLimited {
            retry_after: Some("7".to_owned()),
            message: "slow down".to_owned(),
        })
        .await;
    let response = post_message(&app, &session_id, r#"{"text":"hello?"}"#).await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(
        response
            .headers()
            .get("retry-after")
            .and_then(|value| value.to_str().ok()),
        Some("7")
    );
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "rate_limited");
    assert_eq!(body["error"]["details"]["retry_after"], "7");

    // Reloading the transcript shows the persisted structured error part.
    let items = get_messages(&app, &session_id).await;
    let found = assistants(&items);
    assert_eq!(found.len(), 1);
    assert_eq!(found[0]["status"], "failed");
    let part = error_part(&found[0]);
    assert_eq!(part["code"], "rate_limited");
    assert_eq!(part["retry_after"], "7");
    assert!(
        part["error"].as_str().unwrap().contains("rate limited"),
        "error part was: {part}"
    );
}

#[sqlx::test]
async fn timeout_prompt_returns_504_marks_failed_and_retry_creates_attempt_2(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Slow"}"#).await;

    gateway
        .set_prompt_error(GatewayError::Timeout("timed out after 30s".to_owned()))
        .await;
    let response = post_message(&app, &session_id, r#"{"text":"are you there"}"#).await;
    assert_eq!(response.status(), StatusCode::GATEWAY_TIMEOUT);
    let body = body_json(response).await;
    assert_eq!(body["error"]["code"], "gateway_timeout");

    let items = get_messages(&app, &session_id).await;
    let found = assistants(&items);
    assert_eq!(found[0]["status"], "failed");
    let first_id = found[0]["id"].as_str().unwrap().to_owned();
    assert_eq!(error_part(&found[0])["code"], "gateway_timeout");

    // The one-shot failure is spent: retry re-sends the original text as
    // attempt 2 while attempt 1 (with its error part) stays intact.
    let retried = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/retry"),
            Some(&format!(r#"{{"message_id":"{first_id}"}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(retried.status(), StatusCode::ACCEPTED);

    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_retry", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_retry", "ordinal": 0, "delta": "here now"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextEnded,
        json!({"assistantMessageID": "msg_asst_retry", "ordinal": 0, "text": "here now"}),
    ));

    let items = wait_for_messages(&app, &session_id, |items| {
        assistants(items)
            .iter()
            .any(|a| a["attempt"] == 2 && a["status"] == "completed")
    })
    .await;
    let found = assistants(&items);
    let attempt1 = found.iter().find(|a| a["attempt"] == 1).unwrap();
    let attempt2 = found.iter().find(|a| a["attempt"] == 2).unwrap();
    assert_eq!(attempt1["status"], "failed");
    assert_eq!(error_part(attempt1)["code"], "gateway_timeout");
    assert_eq!(attempt2["status"], "completed");
    assert_eq!(attempt2["parts"][0]["content"]["text"], "here now");
    assert_eq!(gateway.prompts().await.len(), 2);
}

#[sqlx::test]
async fn second_prompt_while_streaming_returns_409_session_busy(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Busy"}"#).await;

    let first = post_message(&app, &session_id, r#"{"text":"first"}"#).await;
    assert_eq!(first.status(), StatusCode::ACCEPTED);
    let first_body = body_json(first).await;
    let assistant_id = first_body["assistant_message_id"]
        .as_str()
        .unwrap()
        .to_owned();

    // One in-flight prompt per session: a second prompt — and a retry —
    // are both refused before anything is persisted or sent upstream.
    let second = post_message(&app, &session_id, r#"{"text":"second"}"#).await;
    assert_eq!(second.status(), StatusCode::CONFLICT);
    let body = body_json(second).await;
    assert_eq!(body["error"]["code"], "session_busy");

    let retry = app
        .clone()
        .oneshot(request(
            "POST",
            &format!("/api/v1/sessions/{session_id}/retry"),
            Some(&format!(r#"{{"message_id":"{assistant_id}"}}"#)),
        ))
        .await
        .unwrap();
    assert_eq!(retry.status(), StatusCode::CONFLICT);
    assert_eq!(body_json(retry).await["error"]["code"], "session_busy");

    assert_eq!(gateway.prompts().await.len(), 1);
    let items = get_messages(&app, &session_id).await;
    assert_eq!(items.as_array().unwrap().len(), 2, "no stray rows: {items}");

    // Once the turn completes, the slot frees and prompting works again.
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_busy", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_busy", "ordinal": 0, "delta": "done"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextEnded,
        json!({"assistantMessageID": "msg_asst_busy", "ordinal": 0, "text": "done"}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::ExecutionSucceeded,
        json!({}),
    ));
    wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| a["status"] == "completed")
    })
    .await;
    // The consumer releases the slot as it exits after the terminal
    // event; poll briefly through real prompts until one is accepted.
    let mut accepted = false;
    for _ in 0..40 {
        let third = post_message(&app, &session_id, r#"{"text":"third"}"#).await;
        if third.status() == StatusCode::ACCEPTED {
            accepted = true;
            break;
        }
        assert_eq!(third.status(), StatusCode::CONFLICT);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(accepted, "prompt after completion must be accepted");
}

#[sqlx::test]
async fn interrupt_is_idempotent_for_idle_and_streaming_sessions(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Idle stop"}"#).await;

    // Idle session: interrupting twice is 204 both times — even when the
    // gateway reports the session already gone (404).
    gateway
        .set_interrupt_error(GatewayError::NotFound("session gone".to_owned()))
        .await;
    for _ in 0..2 {
        let stopped = app
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/sessions/{session_id}/interrupt"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
    }
    assert_eq!(gateway.interrupts().await.len(), 2);

    // Streaming session: first interrupt marks it, second is a no-op 204.
    let prompted = post_message(&app, &session_id, r#"{"text":"long answer"}"#).await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_stop", "ordinal": 0}),
    ));
    gateway.emit(ev(
        &opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_stop", "ordinal": 0, "delta": "working"}),
    ));
    wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| {
            a["status"] == "streaming"
                && a["parts"].as_array().is_some_and(|parts| !parts.is_empty())
        })
    })
    .await;
    for _ in 0..2 {
        let stopped = app
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/sessions/{session_id}/interrupt"),
                None,
            ))
            .await
            .unwrap();
        assert_eq!(stopped.status(), StatusCode::NO_CONTENT);
    }
    let items = get_messages(&app, &session_id).await;
    assert_eq!(assistants(&items)[0]["status"], "interrupted");
}

#[sqlx::test]
async fn gateway_failures_map_to_stable_codes_without_leaking_bodies(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));

    // Unavailable -> 503 provider_unavailable.
    let (down_id, _) = create_session(&app, r#"{"title":"Down"}"#).await;
    gateway
        .set_prompt_error(GatewayError::Unavailable("connection refused".to_owned()))
        .await;
    let down = post_message(&app, &down_id, r#"{"text":"hi"}"#).await;
    assert_eq!(down.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(
        body_json(down).await["error"]["code"],
        "provider_unavailable"
    );
    let items = get_messages(&app, &down_id).await;
    let found = assistants(&items);
    assert_eq!(found[0]["status"], "failed");
    assert_eq!(error_part(&found[0])["code"], "provider_unavailable");

    // Unauthorized -> 502 gateway_unauthorized, and the upstream body
    // (which here carries a sentinel token) never reaches the client or
    // the persisted error part.
    let (auth_id, _) = create_session(&app, r#"{"title":"Auth"}"#).await;
    gateway
        .set_prompt_error(GatewayError::Upstream(401, "token=secret-pw".to_owned()))
        .await;
    let auth = post_message(&app, &auth_id, r#"{"text":"hi"}"#).await;
    assert_eq!(auth.status(), StatusCode::BAD_GATEWAY);
    let body = body_json(auth).await;
    assert_eq!(body["error"]["code"], "gateway_unauthorized");
    assert!(!body.to_string().contains("secret-pw"), "leaked: {body}");
    let items = get_messages(&app, &auth_id).await;
    let found = assistants(&items);
    assert_eq!(error_part(&found[0])["code"], "gateway_unauthorized");
    assert!(
        !error_part(&found[0]).to_string().contains("secret-pw"),
        "persisted part leaked: {}",
        error_part(&found[0])
    );

    // Not found -> 404 model_not_found.
    let (model_id_session, _) = create_session(&app, r#"{"title":"No model"}"#).await;
    gateway
        .set_prompt_error(GatewayError::NotFound("model xyz missing".to_owned()))
        .await;
    let missing = post_message(&app, &model_id_session, r#"{"text":"hi"}"#).await;
    assert_eq!(missing.status(), StatusCode::NOT_FOUND);
    assert_eq!(body_json(missing).await["error"]["code"], "model_not_found");
}

// ---------------------------------------------------------------------
// GUI-06: persistence, replay, and registry versioning
// ---------------------------------------------------------------------

const PINNED_REGISTRY_HASH: &str =
    "sha256:b2384298b7710a88faa22b5dafc480dad2c1079419697b0ef0e080cd5a9b44b8";

const OPENUI_DASHBOARD: &str = r#"root = Stack([title, metrics, table], "md")
title = Text("Project overview", "h1", "default")
metrics = Grid([m1, m2], 2, "md")
m1 = Metric("Projects", "3", "+1", "up")
m2 = Metric("Artifacts", "12")
table = DataTable("artifacts", [{key: "name", label: "Name"}, {key: "size", label: "Size", format: "number"}], [{name: "plan.md", size: 120}, {name: "notes.md", size: 40}])"#;

fn openui_part(assistant: &Value) -> Option<Value> {
    assistant["parts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|part| part["part_type"] == "openui")
        .cloned()
}

/// Stream `source` as text deltas for the current turn and end it.
async fn stream_openui_turn(gateway: &FakeGateway, opencode_id: &str, source: &str) {
    gateway.emit(ev(
        opencode_id,
        GatewayEventKind::TextStarted,
        json!({"assistantMessageID": "msg_asst_ui", "ordinal": 0}),
    ));
    let split = source.len() / 2;
    gateway.emit(ev(
        opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_ui", "ordinal": 0, "delta": &source[..split]}),
    ));
    gateway.emit(ev(
        opencode_id,
        GatewayEventKind::TextDelta,
        json!({"assistantMessageID": "msg_asst_ui", "ordinal": 0, "delta": &source[split..]}),
    ));
    gateway
        .set_mirrored(vec![
            GatewayMessage {
                id: "msg_user_1".to_owned(),
                role: "user".to_owned(),
                raw: json!({"id": "msg_user_1", "type": "user", "payload": {"text": "Build a dashboard"}}),
            },
            GatewayMessage {
                id: "msg_asst_ui".to_owned(),
                role: "assistant".to_owned(),
                raw: json!({
                    "id": "msg_asst_ui", "type": "assistant",
                    "model": {"id": "m1", "providerID": "opencode"},
                    "content": [{"type": "text", "text": source}]
                }),
            },
        ])
        .await;
    gateway.emit(ev(
        opencode_id,
        GatewayEventKind::TextEnded,
        json!({"assistantMessageID": "msg_asst_ui", "ordinal": 0, "text": source}),
    ));
    gateway.emit(ev(
        opencode_id,
        GatewayEventKind::ExecutionSucceeded,
        json!({}),
    ));
}

#[sqlx::test]
async fn openui_prompt_composes_registry_prompt_and_stores_validated_part(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"UI"}"#).await;

    let prompted = post_message(
        &app,
        &session_id,
        r#"{"text":"Build a dashboard","output":"openui"}"#,
    )
    .await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);
    let body = body_json(prompted).await;
    assert_eq!(body["output_mode"], "openui");
    assert_eq!(body["registry_hash"], PINNED_REGISTRY_HASH);

    // The gateway received the composed registry prompt, not the raw text.
    let prompts = gateway.prompts().await;
    assert_eq!(prompts.len(), 1);
    let sent = &prompts[0].1.text;
    assert!(sent.contains("<ishtar_rules>"), "rules missing: {sent}");
    assert!(
        sent.contains("Output only OpenUI Lang"),
        "rule missing: {sent}"
    );
    assert!(
        sent.contains("Build a dashboard"),
        "request missing: {sent}"
    );
    assert_ne!(sent, "Build a dashboard");

    stream_openui_turn(&gateway, &opencode_id, OPENUI_DASHBOARD).await;

    wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| {
            a["status"] == "completed"
                && openui_part(a).is_some_and(|part| part["metadata"]["parse_status"] == "ok")
        })
    })
    .await;

    // The `ExecutionSucceeded` mirror races the read below: replay the
    // gateway projection deterministically after finalization (the same
    // mirror the consumer performs) so the assertions cannot pass
    // merely by winning that race.
    let mirror_repo = PgMessageRepository::new(pool.clone(), EventBus::new());
    mirror_repo
        .mirror_message(
            session_id.parse::<Uuid>().unwrap(),
            MirroredMessage {
                opencode_message_id: "msg_asst_ui".to_owned(),
                role: MessageRole::Assistant,
                status: MessageStatus::Completed,
                model_provider: Some("opencode".to_owned()),
                model_id: Some("m1".to_owned()),
                attempt: 1,
                content: json!({ "text": OPENUI_DASHBOARD }),
                output_mode: OutputMode::Openui,
                parts: vec![MirroredPart {
                    part_type: PartType::Openui,
                    content: json!({
                        "text": OPENUI_DASHBOARD,
                        "status": "completed",
                        "source_ordinal": 0,
                    }),
                    metadata: json!({}),
                }],
            },
        )
        .await
        .unwrap();
    let items = get_messages(&app, &session_id).await;

    let found = assistants(&items);
    assert_eq!(found.len(), 1, "one assistant message: {items}");
    let assistant = &found[0];
    assert_eq!(assistant["output_mode"], "openui");
    let part = openui_part(assistant).expect("an openui part is stored");
    assert_eq!(part["content"]["text"], OPENUI_DASHBOARD);
    assert_eq!(part["content"]["status"], "completed");
    assert_eq!(part["metadata"]["registry_hash"], PINNED_REGISTRY_HASH);
    assert_eq!(part["metadata"]["parse_status"], "ok");
    assert_eq!(part["content"]["registry_hash"], PINNED_REGISTRY_HASH);

    // The persisted user turn keeps the original request text.
    let array = items.as_array().unwrap();
    assert_eq!(array[0]["output_mode"], "openui");
    assert_eq!(array[0]["parts"][0]["content"]["text"], "Build a dashboard");

    // Replay is a transcript read: no further model call happens.
    let prompt_count = gateway.prompts().await.len();
    let replayed = get_messages(&app, &session_id).await;
    assert_eq!(
        openui_part(&assistants(&replayed)[0]).expect("replayed openui part")["content"]["text"],
        OPENUI_DASHBOARD
    );
    assert_eq!(gateway.prompts().await.len(), prompt_count);

    // The completion was logged as an openui.completed event.
    let completed: i64 =
        sqlx::query_scalar("SELECT count(*) FROM events WHERE type = 'openui.completed'")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert!(completed >= 1, "openui.completed events: {completed}");

    // Actions validate against the persisted part's hash and data.
    let message_id = assistant["id"].to_string();
    let action = app
        .clone()
        .oneshot(request(
            "POST",
            "/api/v1/generative/actions",
            Some(&format!(
                r#"{{"message_id":{message_id},"registry_hash":"{PINNED_REGISTRY_HASH}","action":"FilterTable","args":{{"tableId":"artifacts","column":"name","value":"plan.md"}}}}"#
            )),
        ))
        .await
        .unwrap();
    assert_eq!(action.status(), StatusCode::OK);
    let action_body = body_json(action).await;
    assert_eq!(action_body["result"]["count"], 1);
}

#[sqlx::test]
async fn openui_invalid_response_is_not_valid_and_fails_with_error_part(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, opencode_id) = create_session(&app, r#"{"title":"Bad UI"}"#).await;

    let prompted = post_message(
        &app,
        &session_id,
        r#"{"text":"Build a dashboard","output":"openui"}"#,
    )
    .await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);

    let invalid = "root = Stack([x], \"md\")\nx = Widget(\"hi\")";
    stream_openui_turn(&gateway, &opencode_id, invalid).await;

    let items = wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| a["status"] == "failed")
    })
    .await;
    let found = assistants(&items);
    assert_eq!(found.len(), 1);
    let assistant = &found[0];
    // The raw source is retained for the error fallback + disclosure...
    let part = openui_part(assistant).expect("the invalid openui part is retained");
    assert_eq!(part["content"]["text"], invalid);
    // ...but never as a valid interface.
    assert_eq!(part["metadata"]["parse_status"], "error");
    assert_eq!(part["metadata"]["registry_hash"], PINNED_REGISTRY_HASH);
    assert!(
        part["metadata"]["error"]
            .as_str()
            .unwrap()
            .contains("Widget"),
        "validation error recorded: {part}"
    );
    let error = error_part(assistant);
    assert_eq!(error["code"], "invalid_openui_response");
    assert_eq!(error["validation_code"], "unknown_component");
}

#[sqlx::test]
async fn openui_parse_status_patch_persists_and_validates(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, _opencode_id) = create_session(&app, r#"{"title":"Patch"}"#).await;

    let prompted = post_message(
        &app,
        &session_id,
        r#"{"text":"Build a dashboard","output":"openui"}"#,
    )
    .await;
    assert_eq!(prompted.status(), StatusCode::ACCEPTED);
    let body = body_json(prompted).await;
    let assistant_id = body["assistant_message_id"].as_str().unwrap().to_owned();
    let opencode_id = gateway.prompts().await[0].0.clone();
    stream_openui_turn(&gateway, &opencode_id, OPENUI_DASHBOARD).await;
    wait_for_messages(&app, &session_id, |items| {
        assistants(items).iter().any(|a| a["status"] == "completed")
    })
    .await;
    let items = get_messages(&app, &session_id).await;
    let part = openui_part(&assistants(&items)[0]).expect("openui part");
    let part_id = part["id"].as_str().unwrap().to_owned();

    let patch = |payload: String| {
        let app = app.clone();
        let assistant_id = assistant_id.clone();
        let part_id = part_id.clone();
        async move {
            app.oneshot(request(
                "PATCH",
                &format!("/api/v1/messages/{assistant_id}/parts/{part_id}"),
                Some(&payload),
            ))
            .await
            .unwrap()
        }
    };

    // Client reports a render failure: persisted, source untouched.
    let response = patch(r#"{"parse_status":"error","error":"renderer boom"}"#.to_owned()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = body_json(response).await;
    assert_eq!(updated["metadata"]["parse_status"], "error");
    assert_eq!(updated["metadata"]["error"], "renderer boom");
    assert_eq!(updated["metadata"]["registry_hash"], PINNED_REGISTRY_HASH);
    assert_eq!(updated["content"]["text"], OPENUI_DASHBOARD);

    let items = get_messages(&app, &session_id).await;
    let reloaded = openui_part(&assistants(&items)[0]).expect("reloaded part");
    assert_eq!(reloaded["metadata"]["parse_status"], "error");
    assert_eq!(reloaded["metadata"]["error"], "renderer boom");

    // A later ok report clears the error.
    let response = patch(r#"{"parse_status":"ok"}"#.to_owned()).await;
    assert_eq!(response.status(), StatusCode::OK);
    let updated = body_json(response).await;
    assert_eq!(updated["metadata"]["parse_status"], "ok");
    assert!(updated["metadata"].get("error").is_none());

    // Unknown status -> 422; unknown part -> 404.
    let bad = patch(r#"{"parse_status":"maybe"}"#.to_owned()).await;
    assert_eq!(bad.status(), StatusCode::UNPROCESSABLE_ENTITY);
    let missing_part = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/messages/{assistant_id}/parts/{}", Uuid::now_v7()),
            Some(r#"{"parse_status":"ok"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(missing_part.status(), StatusCode::NOT_FOUND);

    // Patching a text part (the user turn) is a validation error.
    let user_id = body["message_id"].as_str().unwrap().to_owned();
    let items = get_messages(&app, &session_id).await;
    let user_text_part = items.as_array().unwrap()[0]["parts"][0]["id"]
        .as_str()
        .unwrap()
        .to_owned();
    let text_patch = app
        .clone()
        .oneshot(request(
            "PATCH",
            &format!("/api/v1/messages/{user_id}/parts/{user_text_part}"),
            Some(r#"{"parse_status":"ok"}"#),
        ))
        .await
        .unwrap();
    assert_eq!(text_patch.status(), StatusCode::UNPROCESSABLE_ENTITY);
}

#[sqlx::test]
async fn unknown_output_mode_is_rejected_before_prompting(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let gateway = FakeGateway::new();
    let app = router(state(pool.clone(), gateway.clone()));
    let (session_id, _opencode_id) = create_session(&app, r#"{"title":"Modes"}"#).await;

    let response = post_message(&app, &session_id, r#"{"text":"hi","output":"html"}"#).await;
    assert_eq!(response.status(), StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(
        body_json(response).await["error"]["code"],
        "validation_error"
    );
    assert_eq!(gateway.prompts().await.len(), 0);
    let items = get_messages(&app, &session_id).await;
    assert_eq!(items.as_array().unwrap().len(), 0);
}
