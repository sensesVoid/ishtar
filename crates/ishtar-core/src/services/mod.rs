//! Use-case services: orchestrate ports (repositories, the model gateway)
//! into ISHTAR behaviours. No adapter types appear here.

pub mod audit_chain;
pub mod chat_service;
pub mod config_version_service;
pub mod generative_action_service;
pub mod memory_admin_service;
pub mod memory_context;
pub mod project_service;
pub mod session_service;

pub use audit_chain::{
    canonical_json, canonical_row_json, compute_hash, scrub_audit_payload, scrub_sensitive_text,
    verify_chain,
};
pub use chat_service::{
    ChatService, ChatServiceError, InFlightRegistry, PromptOutcome, PromptRequest,
    new_in_flight_registry,
};
pub use config_version_service::{
    CONFIG_ACTOR_LOCAL_USER, CONFIG_ACTOR_SYSTEM, CONFIG_ACTOR_UNKNOWN, ConfigDiff,
    ConfigEntityType, ConfigVersionService, ConfigVersionServiceError, ConfigVersionServiceResult,
    SETTINGS_ENTITY_ID, build_config_diff, is_secret_config_key, normalize_actor,
    normalize_secret_key, sanitize_config_value,
};
pub use generative_action_service::{
    ACTION_RATE_WINDOW, ActionContext, ActionRateRegistry, EventOnlyAuditRepository,
    GenerativeActionRequest, GenerativeActionService, GenerativeActionServiceError,
    MAX_ACTIONS_PER_MINUTE, MAX_EXPORT_BYTES, new_action_rate_registry,
};
pub use memory_admin_service::{
    ARCHIVE_DEFAULT_REASON, ArchiveMemoryRequest, CorrectMemoryRequest, CorrectOutcome,
    LOCAL_USER_ACTOR, MAX_IDEMPOTENCY_KEY_CHARS, MAX_KIND_CHARS, MAX_REASON_CHARS,
    MAX_STATEMENT_CHARS, MemoryAdminError, MemoryAdminService, REVERSE_DEFAULT_REASON,
    RememberMemoryRequest, RememberOutcome, RetireOutcome, ReverseMemoryRequest,
    suspected_secret_class,
};
pub use memory_context::{
    MEMORY_UNAVAILABLE, MemoryContextService, PreparedMemory, augment_prompt,
    build_augmented_prompt, escape_memory_text, item_label, memory_budget_for_context,
    render_memory_block, retrieval_scope_label,
};
pub use project_service::{
    ProjectService, ProjectServiceError, UpdateProject, cleared_project_context_entries,
    project_context_entries,
};
pub use session_service::{CreateSession, SessionService, SessionServiceError, UpdateSession};

#[cfg(test)]
#[path = "chat_service_test.rs"]
mod chat_service_test;
