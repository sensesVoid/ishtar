//! ISHTAR agent configurations (AGT-01): validation, Mem_Gods
//! skill-reference resolution, and the agent use cases over the core
//! `AgentRepository` / `SkillRepository` ports.
//!
//! ISHTAR owns agent definitions; Mem_Gods owns skills. Agent writes
//! reference skills by id only — skill bodies are fetched through the
//! sidecar-backed resolver and never stored in Postgres.

pub mod eval;
pub mod improvement;
pub mod service;
pub mod skill_resolver;
pub mod validation;

pub use eval::{NewEvalCaseInput, check_success_criteria, validate_new_eval_case};
pub use improvement::{
    ImprovementService, ImprovementServiceError, ImprovementServiceResult, ImprovementView,
    ProposalContext, ValidatedGeneration, parse_generation_output, scrub_value,
    validate_proposal_value,
};
pub use service::{
    AgentService, AgentServiceError, AgentServiceResult, DEFAULT_LIST_LIMIT, MAX_LIST_LIMIT,
};
pub use skill_resolver::MemorySkillResolver;
pub use validation::{ValidationError, normalize_skill_ids, validate_config};
