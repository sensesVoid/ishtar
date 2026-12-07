//! Use-case services: orchestrate ports (repositories, the model gateway)
//! into ISHTAR behaviours. No adapter types appear here.

pub mod session_service;

pub use session_service::{CreateSession, SessionService, SessionServiceError, UpdateSession};
