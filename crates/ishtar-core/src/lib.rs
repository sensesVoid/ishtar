//! ISHTAR use cases and ports (traits), validation, and policy interfaces.
//! This crate must not depend on any adapter.

pub mod config;
pub mod ports;
pub mod services;

pub use ports::{
    CreateGatewaySession, EventError, EventStore, GatewayError, GatewayEvent, GatewayEventKind,
    GatewayHealth, GatewayMessage, GatewayPrompt, GatewaySession, GatewaySkillRef,
    InstructionEntry, ModelGateway, ModelRef, ModelSummary, NewEvent, ProjectRepository,
    PromptReceipt, ProviderSummary, Readiness, RepoError, SessionRepository,
};
pub use services::{CreateSession, SessionService, SessionServiceError, UpdateSession};
