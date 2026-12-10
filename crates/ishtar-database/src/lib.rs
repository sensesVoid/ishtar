//! ISHTAR SQLx repositories, migrations, outbox, and idempotency.
//!
//! Phase 0 provides the foundation schema, the project and session
//! repositories, and a Postgres readiness probe. Runtime queries use
//! `query_as` (never the compile-time macros) so no `.sqlx` cache is checked in.

pub mod agent_repository;
pub mod approval_repository;
pub mod approval_task_port;
pub mod artifact_repository;
pub mod audit_repository;
pub mod config_version_repository;
pub mod connection_repository;
pub mod execution_repository;
pub mod improvement_repository;
pub mod mcp_repository;
pub mod memory_admin_repository;
pub mod memory_retrieval_repository;
pub mod memory_scope_repository;
pub mod message_repository;
pub mod metrics_repository;
pub mod migrate;
pub mod plugin_repository;
pub mod project_repository;
pub mod readiness;
pub mod session_repository;
pub mod task_repository;
pub mod tool_call_repository;
pub mod tool_repository;
pub mod tx;

pub use agent_repository::PgAgentRepository;
pub use approval_repository::{PgApprovalRepository, PgPermissionRepository};
pub use approval_task_port::PgApprovalTaskPort;
pub use artifact_repository::PgArtifactRepository;
pub use audit_repository::PgAuditRepository;
pub use config_version_repository::PgConfigVersionRepository;
pub use connection_repository::{PgConnectionRepository, PgCredentialRepository};
pub use execution_repository::PgExecutionRepository;
pub use improvement_repository::PgImprovementRepository;
pub use mcp_repository::PgMcpServerRepository;
pub use memory_admin_repository::PgMemoryAdminRepository;
pub use memory_retrieval_repository::PgMemoryRetrievalRepository;
pub use memory_scope_repository::PgMemoryScopeRepository;
pub use message_repository::PgMessageRepository;
pub use metrics_repository::PgMetricsRepository;
pub use migrate::{MIGRATOR, ensure_current, run};
pub use plugin_repository::PgPluginRepository;
pub use project_repository::PgProjectRepository;
pub use readiness::{PgReadiness, PgWorkerHeartbeatRepository};
pub use session_repository::PgSessionRepository;
pub use task_repository::{PgTaskRepository, PgTaskStatusPort, TaskHistoryPage};
pub use tool_call_repository::PgToolCallRepository;
pub use tool_repository::PgToolRepository;
