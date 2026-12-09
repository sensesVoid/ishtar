//! ISHTAR use cases and ports (traits), validation, and policy interfaces.
//! This crate must not depend on any adapter.

pub mod config;
pub mod permission;
pub mod ports;
pub mod services;

pub use ports::{
    ActionError, AgentPage, AgentRepoError, AgentRepository, AgentToolAssignment,
    ApprovedMemoryWriter, ArtifactCreator, ArtifactRepository, AuditRepository, BlobError, BlobRef,
    BlobStore, CorrectedFact, CreateGatewaySession, CreatedArtifact, DEFAULT_RECALL_BUDGET_TOKENS,
    EventError, EventStore, ExtractedColumn, ExtractedField, ExtractedForm, ExtractedTable,
    FetchResponse, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth, GatewayMessage,
    GatewayPrompt, GatewaySession, GatewaySkillRef, GenerateTextRequest, GenerativeUi,
    ImprovementRepoError, ImprovementRepository, InstructionEntry, MAX_BLOB_BYTES,
    MAX_RECALL_BUDGET_TOKENS, MemoryAdminRepository, MemoryCorrection, MemoryError, MemoryItem,
    MemoryPort, MemoryReadiness, MemoryRetrieval, MemoryRetrievalRepository, MemoryScope,
    MemoryScopeRepository, MemoryWritePort, MessageRepository, MirroredMessage, MirroredPart,
    ModelGateway, ModelRef, ModelSummary, NewAuditRecord, NewEvent, NewIdempotencyRecord,
    NewMemoryCorrection, NewMemoryRetrieval, NewToolRecord, OpenUiPartUpdate, ProjectRepository,
    PromptReceipt, ProviderSummary, PutBlobRequest, Readiness, RecallPacket, RecallRequest,
    RecordMemoryWrite, RememberedFact, RepoError, ResolvedSkills, ResponseValidationError, Risk,
    ScopeRef, SessionRepository, SkillDetail, SkillLookup, SkillRepoError, SkillRepository,
    SkillSummary, StoredIdempotencyRecord, TaskStatusPort, TaskStatusSnapshot, ToolContext,
    ToolDescriptor, ToolError, ToolExecutor, ToolOutput, ToolRecord, ToolRepository, UiContext,
    ValidatedAction, ValidatedResponse, WebFetcher, WebSearchProvider, WebSearchResult,
    openui_parse_status,
};
pub use services::{
    ACTION_RATE_WINDOW, ARCHIVE_DEFAULT_REASON, ActionContext, ActionRateRegistry,
    ArchiveMemoryRequest, ChatService, ChatServiceError, CorrectMemoryRequest, CorrectOutcome,
    CreateSession, EventOnlyAuditRepository, GenerativeActionRequest, GenerativeActionService,
    GenerativeActionServiceError, InFlightRegistry, LOCAL_USER_ACTOR, MAX_ACTIONS_PER_MINUTE,
    MAX_EXPORT_BYTES, MAX_IDEMPOTENCY_KEY_CHARS, MAX_KIND_CHARS, MAX_REASON_CHARS,
    MAX_STATEMENT_CHARS, MEMORY_UNAVAILABLE, MemoryAdminError, MemoryAdminService,
    MemoryContextService, PreparedMemory, ProjectService, ProjectServiceError, PromptOutcome,
    PromptRequest, REVERSE_DEFAULT_REASON, RememberMemoryRequest, RememberOutcome, RetireOutcome,
    ReverseMemoryRequest, SessionService, SessionServiceError, UpdateProject, UpdateSession,
    augment_prompt, build_augmented_prompt, cleared_project_context_entries, escape_memory_text,
    item_label, memory_budget_for_context, new_action_rate_registry, new_in_flight_registry,
    project_context_entries, render_memory_block, retrieval_scope_label, suspected_secret_class,
};
