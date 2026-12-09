//! PostgreSQL-backed improvement repository (EXT-01).
//!
//! Every status transition is a single guarded `UPDATE` (the allowed
//! from-statuses live in `WHERE`), so concurrent/replayed transitions
//! write nothing; the fallback fetch distinguishes `not_found` from
//! `invalid_transition`. Task summaries are bounded reads over the
//! existing `tasks` table for generation grounding and post-publish
//! monitoring.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::ports::{ImprovementRepoError, ImprovementRepository};
use ishtar_domain::improvement::{
    AgentImprovement, EvalCase, ImprovementStatus, ImprovementTaskSummary, NewEvalCase,
    NewImprovement,
};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

const IMPROVEMENT_COLUMNS: &str = "id, agent_id, base_version, status, proposal, rationale, \
     eval, decision_reason, created_at, decided_at, decided_by";
const EVAL_CASE_COLUMNS: &str = "id, name, agent_id, objective, success_criteria, fixture, enabled";
const TASK_SUMMARY_COLUMNS: &str =
    "id, agent_id, status, objective, success_criteria, error, created_at";

#[derive(sqlx::FromRow)]
struct ImprovementRow {
    id: Uuid,
    agent_id: Uuid,
    base_version: i32,
    status: String,
    proposal: Value,
    rationale: String,
    eval: Option<Value>,
    decision_reason: Option<String>,
    created_at: DateTime<Utc>,
    decided_at: Option<DateTime<Utc>>,
    decided_by: Option<String>,
}

impl ImprovementRow {
    fn into_domain(self) -> AgentImprovement {
        AgentImprovement {
            id: self.id,
            agent_id: self.agent_id,
            base_version: self.base_version,
            status: ImprovementStatus::from_db(&self.status),
            proposal: self.proposal,
            rationale: self.rationale,
            eval: self.eval,
            decision_reason: self.decision_reason,
            created_at: self.created_at,
            decided_at: self.decided_at,
            decided_by: self.decided_by,
        }
    }
}

#[derive(sqlx::FromRow)]
struct EvalCaseRow {
    id: Uuid,
    name: String,
    agent_id: Option<Uuid>,
    objective: String,
    success_criteria: Value,
    fixture: Value,
    enabled: bool,
}

impl EvalCaseRow {
    fn into_domain(self) -> EvalCase {
        EvalCase {
            id: self.id,
            name: self.name,
            agent_id: self.agent_id,
            objective: self.objective,
            success_criteria: self.success_criteria,
            fixture: self.fixture,
            enabled: self.enabled,
        }
    }
}

#[derive(sqlx::FromRow)]
struct TaskSummaryRow {
    id: Uuid,
    agent_id: Uuid,
    status: String,
    objective: String,
    success_criteria: Value,
    error: Option<Value>,
    created_at: DateTime<Utc>,
}

impl TaskSummaryRow {
    fn into_domain(self) -> ImprovementTaskSummary {
        ImprovementTaskSummary {
            id: self.id,
            agent_id: self.agent_id,
            status: self.status,
            objective: self.objective,
            success_criteria: self.success_criteria,
            error: self.error,
            created_at: self.created_at,
        }
    }
}

/// Improvement persistence backed by a Postgres connection pool.
pub struct PgImprovementRepository {
    pool: PgPool,
}

impl PgImprovementRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    async fn fetch(&self, id: Uuid) -> Result<Option<AgentImprovement>, ImprovementRepoError> {
        let row = sqlx::query_as::<_, ImprovementRow>(&format!(
            "SELECT {IMPROVEMENT_COLUMNS} FROM agent_improvements WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(ImprovementRow::into_domain))
    }

    /// Run a guarded transition; when it matches nothing, either the
    /// row is missing (`NotFound`) or its status forbids the move
    /// (`InvalidTransition` naming the current status).
    async fn transition_or_err(
        &self,
        id: Uuid,
        query: sqlx::query::QueryAs<
            '_,
            sqlx::Postgres,
            ImprovementRow,
            sqlx::postgres::PgArguments,
        >,
    ) -> Result<AgentImprovement, ImprovementRepoError> {
        let row = query.fetch_optional(&self.pool).await.map_err(db_err)?;
        match row {
            Some(row) => Ok(row.into_domain()),
            None => match self.fetch(id).await? {
                None => Err(ImprovementRepoError::NotFound),
                Some(current) => Err(ImprovementRepoError::InvalidTransition(format!(
                    "improvement {id} is '{}'",
                    current.status.as_str()
                ))),
            },
        }
    }
}

fn db_err(error: sqlx::Error) -> ImprovementRepoError {
    match error {
        sqlx::Error::RowNotFound => ImprovementRepoError::NotFound,
        sqlx::Error::Database(ref db) if db.is_foreign_key_violation() => {
            ImprovementRepoError::Validation(format!("foreign key violation: {}", db.message()))
        }
        sqlx::Error::Database(ref db) if db.is_check_violation() => {
            ImprovementRepoError::Validation(db.message().to_owned())
        }
        other => ImprovementRepoError::Database(other.to_string()),
    }
}

#[async_trait]
impl ImprovementRepository for PgImprovementRepository {
    async fn create_improvement(
        &self,
        new: NewImprovement,
    ) -> Result<AgentImprovement, ImprovementRepoError> {
        let row = sqlx::query_as::<_, ImprovementRow>(&format!(
            "INSERT INTO agent_improvements (id, agent_id, base_version, proposal, rationale) \
             VALUES ($1, $2, $3, $4, $5) RETURNING {IMPROVEMENT_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(new.agent_id)
        .bind(new.base_version)
        .bind(&new.proposal)
        .bind(&new.rationale)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn get_improvement(
        &self,
        id: Uuid,
    ) -> Result<Option<AgentImprovement>, ImprovementRepoError> {
        self.fetch(id).await
    }

    async fn list_improvements_for_agent(
        &self,
        agent_id: Uuid,
    ) -> Result<Vec<AgentImprovement>, ImprovementRepoError> {
        let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        if exists.is_none() {
            return Err(ImprovementRepoError::NotFound);
        }
        let rows = sqlx::query_as::<_, ImprovementRow>(&format!(
            "SELECT {IMPROVEMENT_COLUMNS} FROM agent_improvements \
             WHERE agent_id = $1 ORDER BY created_at DESC, id DESC"
        ))
        .bind(agent_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(ImprovementRow::into_domain).collect())
    }

    async fn begin_testing(&self, id: Uuid) -> Result<AgentImprovement, ImprovementRepoError> {
        let sql = format!(
            "UPDATE agent_improvements SET status = 'testing' \
             WHERE id = $1 AND status IN ('proposed', 'approved') \
             RETURNING {IMPROVEMENT_COLUMNS}"
        );
        let query = sqlx::query_as::<_, ImprovementRow>(&sql).bind(id);
        self.transition_or_err(id, query).await
    }

    async fn complete_evaluation(
        &self,
        id: Uuid,
        eval: Value,
    ) -> Result<AgentImprovement, ImprovementRepoError> {
        let sql = format!(
            "UPDATE agent_improvements SET status = 'proposed', eval = $2 \
             WHERE id = $1 AND status = 'testing' \
             RETURNING {IMPROVEMENT_COLUMNS}"
        );
        let query = sqlx::query_as::<_, ImprovementRow>(&sql)
            .bind(id)
            .bind(eval);
        self.transition_or_err(id, query).await
    }

    async fn abort_evaluation(&self, id: Uuid) -> Result<AgentImprovement, ImprovementRepoError> {
        let sql = format!(
            "UPDATE agent_improvements SET status = 'proposed' \
             WHERE id = $1 AND status = 'testing' \
             RETURNING {IMPROVEMENT_COLUMNS}"
        );
        let query = sqlx::query_as::<_, ImprovementRow>(&sql).bind(id);
        self.transition_or_err(id, query).await
    }

    async fn decide(
        &self,
        id: Uuid,
        approve: bool,
        reason: Option<String>,
        decided_by: &str,
    ) -> Result<AgentImprovement, ImprovementRepoError> {
        let (status, predicate) = if approve {
            ("approved", "status = 'proposed'")
        } else {
            ("rejected", "status IN ('proposed', 'approved')")
        };
        let sql = format!(
            "UPDATE agent_improvements \
             SET status = '{status}', decided_at = now(), decided_by = $2, decision_reason = $3 \
             WHERE id = $1 AND {predicate} \
             RETURNING {IMPROVEMENT_COLUMNS}"
        );
        let transition = sqlx::query_as::<_, ImprovementRow>(&sql)
            .bind(id)
            .bind(decided_by)
            .bind(reason);
        self.transition_or_err(id, transition).await
    }

    async fn mark_published(
        &self,
        id: Uuid,
        decided_by: &str,
    ) -> Result<AgentImprovement, ImprovementRepoError> {
        let sql = format!(
            "UPDATE agent_improvements \
             SET status = 'published', decided_at = now(), decided_by = $2 \
             WHERE id = $1 AND status = 'approved' \
             RETURNING {IMPROVEMENT_COLUMNS}"
        );
        let query = sqlx::query_as::<_, ImprovementRow>(&sql)
            .bind(id)
            .bind(decided_by);
        self.transition_or_err(id, query).await
    }

    async fn create_eval_case(&self, new: NewEvalCase) -> Result<EvalCase, ImprovementRepoError> {
        let row = sqlx::query_as::<_, EvalCaseRow>(&format!(
            "INSERT INTO eval_cases (id, name, agent_id, objective, success_criteria, fixture, enabled) \
             VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING {EVAL_CASE_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(&new.name)
        .bind(new.agent_id)
        .bind(&new.objective)
        .bind(&new.success_criteria)
        .bind(&new.fixture)
        .bind(new.enabled)
        .fetch_one(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.into_domain())
    }

    async fn list_eval_cases(
        &self,
        agent_id: Option<Uuid>,
    ) -> Result<Vec<EvalCase>, ImprovementRepoError> {
        let rows = match agent_id {
            // Agent-scoped listing includes global (null-agent) cases.
            Some(agent_id) => sqlx::query_as::<_, EvalCaseRow>(&format!(
                "SELECT {EVAL_CASE_COLUMNS} FROM eval_cases \
                     WHERE agent_id IS NULL OR agent_id = $1 ORDER BY name, id"
            ))
            .bind(agent_id)
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
            None => sqlx::query_as::<_, EvalCaseRow>(&format!(
                "SELECT {EVAL_CASE_COLUMNS} FROM eval_cases ORDER BY name, id"
            ))
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?,
        };
        Ok(rows.into_iter().map(EvalCaseRow::into_domain).collect())
    }

    async fn recent_tasks_for_agent(
        &self,
        agent_id: Uuid,
        limit: i64,
    ) -> Result<Vec<ImprovementTaskSummary>, ImprovementRepoError> {
        let limit = limit.clamp(1, 200);
        let rows = sqlx::query_as::<_, TaskSummaryRow>(&format!(
            "SELECT {TASK_SUMMARY_COLUMNS} FROM tasks \
             WHERE agent_id = $1 ORDER BY created_at DESC, id DESC LIMIT $2"
        ))
        .bind(agent_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(TaskSummaryRow::into_domain).collect())
    }

    async fn task_summaries_by_ids(
        &self,
        ids: &[Uuid],
    ) -> Result<Vec<ImprovementTaskSummary>, ImprovementRepoError> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let rows = sqlx::query_as::<_, TaskSummaryRow>(&format!(
            "SELECT {TASK_SUMMARY_COLUMNS} FROM tasks WHERE id = ANY($1)"
        ))
        .bind(ids)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(TaskSummaryRow::into_domain).collect())
    }

    async fn tasks_for_agent_after(
        &self,
        agent_id: Uuid,
        after: DateTime<Utc>,
        limit: i64,
    ) -> Result<Vec<ImprovementTaskSummary>, ImprovementRepoError> {
        let limit = limit.clamp(1, 200);
        let rows = sqlx::query_as::<_, TaskSummaryRow>(&format!(
            "SELECT {TASK_SUMMARY_COLUMNS} FROM tasks \
             WHERE agent_id = $1 AND created_at >= $2 \
             ORDER BY created_at ASC, id ASC LIMIT $3"
        ))
        .bind(agent_id)
        .bind(after)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(TaskSummaryRow::into_domain).collect())
    }
}
