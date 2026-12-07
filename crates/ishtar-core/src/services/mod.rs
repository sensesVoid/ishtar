//! Use-case services: orchestrate ports (repositories, the model gateway)
//! into ISHTAR behaviours. No adapter types appear here.

pub mod chat_service;
pub mod session_service;

pub use chat_service::{ChatService, ChatServiceError, PromptOutcome, PromptRequest};
pub use session_service::{CreateSession, SessionService, SessionServiceError, UpdateSession};

#[cfg(test)]
#[path = "chat_service_test.rs"]
mod chat_service_test;
