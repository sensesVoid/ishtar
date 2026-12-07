//! Model discovery HTTP tests (COR-04) against a real Postgres (one
//! isolated database per test) with a fake [`ModelGateway`]. The fake
//! serves a fixed provider/model catalogue or fails upstream, mirroring
//! the sessions tests' harness.

use std::sync::Arc;

use async_trait::async_trait;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use ishtar_api::{AppState, router};
use ishtar_artifacts::{ArtifactService, FsBlobStore};
use ishtar_core::config::Settings;
use ishtar_core::ports::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayHealth, GatewayMessage, GatewayPrompt,
    GatewaySession, InstructionEntry, ModelGateway, ModelSummary, PromptReceipt, ProviderSummary,
};
use ishtar_database::{
    PgArtifactRepository, PgMessageRepository, PgProjectRepository, PgReadiness,
    PgSessionRepository,
};
use ishtar_events::{EventBus, PgEventStore};
use sqlx::PgPool;
use tokio::sync::broadcast;
use tower::ServiceExt;

struct FakeGateway {
    fail: bool,
    sender: broadcast::Sender<GatewayEvent>,
}

impl FakeGateway {
    fn new(fail: bool) -> Arc<Self> {
        let (sender, _) = broadcast::channel(16);
        Arc::new(Self { fail, sender })
    }

    fn catalogue(&self) -> Result<(Vec<ProviderSummary>, Vec<ModelSummary>), GatewayError> {
        if self.fail {
            return Err(GatewayError::Upstream(502, "bad gateway".to_owned()));
        }
        Ok((
            vec![
                ProviderSummary {
                    id: "opencode".to_owned(),
                    name: "OpenCode".to_owned(),
                    activation: "enabled".to_owned(),
                    model_count: 2,
                },
                ProviderSummary {
                    id: "anthropic".to_owned(),
                    name: "Anthropic".to_owned(),
                    activation: "disabled".to_owned(),
                    model_count: 1,
                },
            ],
            vec![
                ModelSummary {
                    provider_id: "opencode".to_owned(),
                    model_id: "gpt-5".to_owned(),
                    name: "GPT-5".to_owned(),
                    tools: true,
                    context_limit: Some(400_000),
                    output_limit: Some(128_000),
                    enabled: true,
                },
                ModelSummary {
                    provider_id: "anthropic".to_owned(),
                    model_id: "claude-x".to_owned(),
                    name: "Claude X".to_owned(),
                    tools: false,
                    context_limit: None,
                    output_limit: None,
                    enabled: false,
                },
            ],
        ))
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
        Ok(self.catalogue()?.0)
    }

    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError> {
        Ok(self.catalogue()?.1)
    }

    async fn create_session(
        &self,
        _request: CreateGatewaySession,
    ) -> Result<GatewaySession, GatewayError> {
        Err(GatewayError::Unavailable(
            "unused in models tests".to_owned(),
        ))
    }

    async fn archive_session(&self, _session_id: &str) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn prompt(
        &self,
        _session_id: &str,
        _request: GatewayPrompt,
    ) -> Result<PromptReceipt, GatewayError> {
        Err(GatewayError::Unavailable(
            "unused in models tests".to_owned(),
        ))
    }

    async fn interrupt(&self, _session_id: &str) -> Result<(), GatewayError> {
        Ok(())
    }

    async fn messages(&self, _session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError> {
        Ok(Vec::new())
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

async fn body_json(response: axum::response::Response) -> serde_json::Value {
    let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn authed_get(uri: &str) -> Request<Body> {
    Request::builder()
        .method("GET")
        .uri(uri)
        .header("authorization", "Bearer test-token")
        .body(Body::empty())
        .unwrap()
}

#[sqlx::test]
async fn lists_providers_and_models_from_gateway(pool: PgPool) {
    let app = router(state(pool, FakeGateway::new(false)));

    let providers = app
        .clone()
        .oneshot(authed_get("/api/v1/providers"))
        .await
        .unwrap();
    assert_eq!(providers.status(), StatusCode::OK);
    let body = body_json(providers).await;
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["id"], "opencode");
    assert_eq!(items[0]["activation"], "enabled");
    assert_eq!(items[1]["activation"], "disabled");

    let models = app
        .clone()
        .oneshot(authed_get("/api/v1/models"))
        .await
        .unwrap();
    assert_eq!(models.status(), StatusCode::OK);
    let body = body_json(models).await;
    // The models payload carries the provider list for grouping.
    assert_eq!(body["providers"].as_array().unwrap().len(), 2);
    let items = body["items"].as_array().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0]["model_id"], "gpt-5");
    assert_eq!(items[0]["tools"], true);
    assert_eq!(items[0]["context_limit"], 400_000);
    assert_eq!(items[1]["enabled"], false);
}

#[sqlx::test]
async fn gateway_failure_is_502_and_routes_require_auth(pool: PgPool) {
    let app = router(state(pool, FakeGateway::new(true)));

    let failed = app
        .clone()
        .oneshot(authed_get("/api/v1/models"))
        .await
        .unwrap();
    assert_eq!(failed.status(), StatusCode::BAD_GATEWAY);
    let body = body_json(failed).await;
    assert_eq!(body["error"]["code"], "bad_gateway");

    let unauthenticated = app
        .clone()
        .oneshot(
            Request::builder()
                .method("GET")
                .uri("/api/v1/models")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(unauthenticated.status(), StatusCode::UNAUTHORIZED);
}
