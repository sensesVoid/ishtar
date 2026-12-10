//! Ports (traits) that adapters implement. The core crate defines the
//! contracts; concrete adapters live in `ishtar-database`, `ishtar-events`, etc.

pub mod agent_repository;
pub mod approvals;
pub mod artifact_creator;
pub mod artifact_repository;
pub mod audit_repository;
pub mod blob_store;
pub mod config_version_repository;
pub mod connection_repository;
pub mod event_store;
pub mod generative_ui;
pub mod improvement_repository;
pub mod mcp_server_repository;
pub mod memory;
pub mod message_repository;
pub mod metrics;
pub mod model_gateway;
pub mod plugin_repository;
pub mod project_repository;
pub mod readiness;
pub mod session_repository;
pub mod skill_repository;
pub mod tool;

pub use agent_repository::{AgentPage, AgentRepoError, AgentRepository};
pub use approvals::{
    Approval, ApprovalCreateResult, ApprovalDecision, ApprovalDecisionOutcome, ApprovalList,
    ApprovalRepository, ApprovalStatus, ApprovalTaskPort, ApprovalTaskSnapshot,
    MAX_APPROVAL_REASON_CHARS, NewApproval, PermissionRepository, safe_reason,
};
pub use artifact_creator::{ArtifactCreator, CreatedArtifact};
pub use artifact_repository::ArtifactRepository;
pub use audit_repository::{
    AuditLogRow, AuditMismatch, AuditRepository, AuditVerifyReport, NewAuditRecord,
};
pub use blob_store::{BlobError, BlobRef, BlobStore, MAX_BLOB_BYTES, PutBlobRequest};
pub use config_version_repository::{
    ConfigRepoError, ConfigVersion, ConfigVersionRepository, ScheduleConfigRestore,
    WorkflowConfigRestore,
};
pub use connection_repository::{
    Connection, ConnectionRepository, ConnectionStatus, Credential, CredentialRepository,
    NewConnection, NewCredential,
};
pub use event_store::{EventError, EventStore, NewEvent};
pub use generative_ui::{
    ActionError, ExtractedColumn, ExtractedField, ExtractedForm, ExtractedTable, GenerativeUi,
    ResponseValidationError, UiContext, ValidatedAction, ValidatedResponse,
};
pub use improvement_repository::{ImprovementRepoError, ImprovementRepository};
pub use mcp_server_repository::{
    McpServer, McpServerRepository, McpServerStatus, McpTransport, NewMcpServer, NewMcpToolCall,
};
pub use memory::{
    CorrectedFact, DEFAULT_RECALL_BUDGET_TOKENS, MAX_RECALL_BUDGET_TOKENS, MemoryAdminRepository,
    MemoryCorrection, MemoryError, MemoryItem, MemoryPort, MemoryRetrieval,
    MemoryRetrievalRepository, MemoryScope, MemoryScopeRepository, MemoryWritePort,
    NewIdempotencyRecord, NewMemoryCorrection, NewMemoryRetrieval, RecallPacket, RecallRequest,
    RecordMemoryWrite, RememberedFact, ScopeRef, SkillDetail, SkillSummary,
    StoredIdempotencyRecord,
};
pub use message_repository::{
    MessageRepository, MirroredMessage, MirroredPart, OpenUiPartUpdate, openui_parse_status,
};
pub use metrics::{DbMetrics, MetricsSource};
pub use model_gateway::{
    CreateGatewaySession, GatewayError, GatewayEvent, GatewayEventKind, GatewayHealth,
    GatewayMessage, GatewayPrompt, GatewaySession, GatewaySkillRef, GenerateTextRequest,
    InstructionEntry, ModelGateway, ModelRef, ModelSummary, PromptReceipt, ProviderSummary,
};
pub use plugin_repository::{
    NewPlugin, NewPluginToolCall, Plugin, PluginRepository, PluginStatus, plugin_owner,
};
pub use project_repository::ProjectRepository;
pub use readiness::{
    ArtifactReadiness, MemoryReadiness, OpenCodeReadiness, Readiness, WorkerReadiness,
};
pub use session_repository::SessionRepository;
pub use skill_repository::{ResolvedSkills, SkillLookup, SkillRepoError, SkillRepository};
pub use tool::{
    AgentToolAssignment, ApprovedMemoryWriter, FetchResponse, NewToolRecord, Risk, TaskStatusPort,
    TaskStatusSnapshot, ToolContext, ToolDescriptor, ToolError, ToolExecutor, ToolOutput,
    ToolRecord, ToolRepository, WebFetcher, WebSearchProvider, WebSearchResult,
};

/// Error returned by every repository. Kept free of any adapter types so the
/// core crate never depends on SQLx; adapters map their native errors in.
#[derive(Debug, thiserror::Error)]
pub enum RepoError {
    #[error("database error: {0}")]
    Database(String),
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    /// Optimistic-concurrency mismatch (EXT-02): the caller's
    /// `expected` version is stale; nothing was written.
    #[error("version conflict: expected {expected}, current {current}")]
    VersionConflict { expected: i32, current: i32 },
}
