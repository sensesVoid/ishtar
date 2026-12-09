//! Improvement-proposal persistence port (EXT-01).
//!
//! `agent_improvements` rows move `proposed → testing → proposed`
//! (evaluation stores its report and returns to `proposed`),
//! `proposed → approved`, `proposed|approved → rejected`, and
//! `approved → published`. Every transition is a guarded `UPDATE`
//! (status predicate in `WHERE`), so a stale or replayed transition
//! writes nothing and reports [`ImprovementRepoError::InvalidTransition`].
//! `published` rows are immutable: no transition leaves them.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_domain::improvement::{
    AgentImprovement, EvalCase, ImprovementTaskSummary, NewEvalCase, NewImprovement,
};
use serde_json::Value;
use uuid::Uuid;

/// Errors returned by the improvement repository port.
#[derive(Debug, thiserror::Error)]
pub enum ImprovementRepoError {
    #[error("database error: {0}")]
    Database(String),
    #[error("invalid input: {0}")]
    Validation(String),
    #[error("improvement not found")]
    NotFound,
    /// The row exists but its current status forbids the transition.
    #[error("invalid transition: {0}")]
    InvalidTransition(String),
}

/// Persistence port for improvement proposals, eval cases, and the
/// bounded task summaries generation/monitoring reads.
#[async_trait]
pub trait ImprovementRepository: Send + Sync {
    /// Insert a proposal at status `proposed`.
    async fn create_improvement(
        &self,
        new: NewImprovement,
    ) -> Result<AgentImprovement, ImprovementRepoError>;

    /// Fetch one improvement by id.
    async fn get_improvement(
        &self,
        id: Uuid,
    ) -> Result<Option<AgentImprovement>, ImprovementRepoError>;

    /// List one agent's improvements, newest first.
    async fn list_improvements_for_agent(
        &self,
        agent_id: Uuid,
    ) -> Result<Vec<AgentImprovement>, ImprovementRepoError>;

    /// `proposed|approved → testing` (evaluation start).
    async fn begin_testing(&self, id: Uuid) -> Result<AgentImprovement, ImprovementRepoError>;

    /// `testing → proposed`, storing the evaluation report.
    async fn complete_evaluation(
        &self,
        id: Uuid,
        eval: Value,
    ) -> Result<AgentImprovement, ImprovementRepoError>;

    /// `testing → proposed` without storing a report (aborted run).
    async fn abort_evaluation(&self, id: Uuid) -> Result<AgentImprovement, ImprovementRepoError>;

    /// Human decision: approve (`proposed → approved`) or reject
    /// (`proposed|approved → rejected`). Records the scrubbed reason.
    async fn decide(
        &self,
        id: Uuid,
        approve: bool,
        reason: Option<String>,
        decided_by: &str,
    ) -> Result<AgentImprovement, ImprovementRepoError>;

    /// `approved → published`. Terminal; the row becomes immutable.
    async fn mark_published(
        &self,
        id: Uuid,
        decided_by: &str,
    ) -> Result<AgentImprovement, ImprovementRepoError>;

    /// Insert one eval case.
    async fn create_eval_case(&self, new: NewEvalCase) -> Result<EvalCase, ImprovementRepoError>;

    /// List eval cases (enabled and disabled), optionally filtered to
    /// one agent. Cases with a null `agent_id` are global.
    async fn list_eval_cases(
        &self,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<EvalCase>, ImprovementRepoError>;

    /// Most recent tasks for an agent, newest first, bounded by `limit`.
    async fn recent_tasks_for_agent(
        &self,
        agent_id: Uuid,
        limit: i64,
    ) -> Result<Vec<ImprovementTaskSummary>, ImprovementRepoError>;

    /// Task summaries by id (any order; missing ids are absent).
    async fn task_summaries_by_ids(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<ImprovementTaskSummary>, ImprovementRepoError>;

    /// Tasks for an agent created at or after `after`, oldest first,
    /// bounded by `limit` (post-publish monitoring).
    async fn tasks_for_agent_after(
        &self,
        agent_id: Uuid,
        after: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<ImprovementTaskSummary>, ImprovementRepoError>;
}
