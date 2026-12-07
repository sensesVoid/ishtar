//! ISHTAR use cases and ports (traits), validation, and policy interfaces.
//! This crate must not depend on any adapter.

pub mod config;
pub mod ports;
pub mod services;

pub use ports::{
    ActionError, ArtifactCreator, ArtifactRepository, AuditRepository, BlobError, BlobRef,
    BlobStore, CreateGatewaySession, CreatedArtifact, DEFAULT_RECALL_BUDGET_TOKENS, EventError,
    EventStore, ExtractedColumn, ExtractedField, ExtractedForm, ExtractedTable, GatewayError,
    GatewayEvent, GatewayEventKind, GatewayHealth, GatewayMessage, GatewayPrompt, GatewaySession,
    GatewaySkillRef, GenerativeUi, InstructionEntry, MAX_BLOB_BYTES, MAX_RECALL_BUDGET_TOKENS,
    MemoryError, MemoryItem, MemoryPort, MemoryScope, MemoryScopeRepository, MessageRepository,
    MirroredMessage, MirroredPart, ModelGateway, ModelRef, ModelSummary, NewAuditRecord, NewEvent,
    OpenUiPartUpdate, ProjectRepository, PromptReceipt, ProviderSummary, PutBlobRequest, Readiness,
    RecallPacket, RecallRequest, RepoError, ResponseValidationError, ScopeRef, SessionRepository,
    SkillDetail, SkillSummary, UiContext, ValidatedAction, ValidatedResponse, openui_parse_status,
};
pub use services::{
    ACTION_RATE_WINDOW, ActionContext, ActionRateRegistry, ChatService, ChatServiceError,
    CreateSession, EventOnlyAuditRepository, GenerativeActionRequest, GenerativeActionService,
    GenerativeActionServiceError, InFlightRegistry, MAX_ACTIONS_PER_MINUTE, MAX_EXPORT_BYTES,
    ProjectService, ProjectServiceError, PromptOutcome, PromptRequest, SessionService,
    SessionServiceError, UpdateProject, UpdateSession, cleared_project_context_entries,
    new_action_rate_registry, new_in_flight_registry, project_context_entries,
};
