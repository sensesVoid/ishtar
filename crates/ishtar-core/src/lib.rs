//! ISHTAR use cases and ports (traits), validation, and policy interfaces.
//! This crate must not depend on any adapter.

pub mod config;
pub mod ports;

pub use ports::{
    EventError, EventStore, NewEvent, ProjectRepository, Readiness, RepoError, SessionRepository,
};
