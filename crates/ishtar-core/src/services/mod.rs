//! Use-case services: orchestrate ports (repositories, the model gateway)
//! into ISHTAR behaviours. No adapter types appear here.

pub mod chat_service;
pub mod project_service;
pub mod session_service;

pub use chat_service::{
    ChatService, ChatServiceError, InFlightRegistry, PromptOutcome, PromptRequest,
    new_in_flight_registry,
};
pub use project_service::{
    ProjectService, ProjectServiceError, UpdateProject, cleared_project_context_entries,
    project_context_entries,
};
pub use session_service::{CreateSession, SessionService, SessionServiceError, UpdateSession};

#[cfg(test)]
#[path = "chat_service_test.rs"]
mod chat_service_test;
