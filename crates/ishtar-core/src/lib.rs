//! ISHTAR use cases and ports (traits), validation, and policy interfaces.
//! This crate must not depend on any adapter.

pub mod config;
pub mod ports;
pub mod services;

pub use ports::{
    ActionError, ArtifactRepository, BlobError, BlobRef, BlobStore, CreateGatewaySession,
    EventError, EventStore, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, GatewaySkillRef, GenerativeUi, InstructionEntry,
    MAX_BLOB_BYTES, MessageRepository, MirroredMessage, MirroredPart, ModelGateway, ModelRef,
    ModelSummary, NewEvent, ProjectRepository, PromptReceipt, ProviderSummary, PutBlobRequest,
    Readiness, RepoError, ResponseValidationError, SessionRepository, UiContext, ValidatedAction,
    ValidatedResponse,
};
pub use services::{
    ChatService, ChatServiceError, CreateSession, InFlightRegistry, ProjectService,
    ProjectServiceError, PromptOutcome, PromptRequest, SessionService, SessionServiceError,
    UpdateProject, UpdateSession, cleared_project_context_entries, new_in_flight_registry,
    project_context_entries,
};
