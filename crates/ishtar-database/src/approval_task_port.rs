//! [`ApprovalTaskPort`] over Postgres `tasks` (AGT-05), backed by
//! the AGT-04 lenient transitions + a conservative budget probe.

use async_trait::async_trait;
use chrono::{Duration as ChronoDuration, Utc};
use ishtar_core::ports::{ApprovalTaskPort, ApprovalTaskSnapshot};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

use crate::PgTaskRepository;

#[derive(Clone)]
pub struct PgApprovalTaskPort {
    pool: PgPool,
    tasks: PgTaskRepository,
}

impl PgApprovalTaskPort {
    pub fn new(pool: PgPool, tasks: PgTaskRepository) -> Self {
        Self { pool, tasks }
    }
}

fn get_u64(value: Option<&Value>, keys: &[&str]) -> Option<u64> {
    keys.iter()
        .find_map(|key| value.and_then(|v| v.get(*key)).and_then(Value::as_u64))
}

fn get_f64(value: Option<&Value>, keys: &[&str]) -> Option<f64> {
    keys.iter()
        .find_map(|key| value.and_then(|v| v.get(*key)).and_then(Value::as_f64))
}

fn numeric(usage: &Value, keys: &[&str]) -> f64 {
    keys.iter()
        .find_map(|key| usage.get(*key).and_then(Value::as_f64))
        .unwrap_or(0.0)
}

fn budget_exhausted(
    agent_limits: &Value,
    task_budget: &Value,
    usage: &Value,
    started_at: Option<chrono::DateTime<Utc>>,
    tool_calls_used: u64,
) -> bool {
    let pick_u64 = |keys: &[&str]| {
        get_u64(Some(task_budget), keys).or_else(|| get_u64(Some(agent_limits), keys))
    };
    let pick_f64 = |keys: &[&str]| {
        get_f64(Some(task_budget), keys).or_else(|| get_f64(Some(agent_limits), keys))
    };

    if let Some(max_tool_calls) = pick_u64(&["max_tool_calls", "tool_calls"])
        && tool_calls_used >= max_tool_calls
    {
        return true;
    }
    if let Some(max_duration_ms) = pick_u64(&[
        "max_duration_ms",
        "duration_ms",
        "timeout_ms",
        "max_runtime_ms",
    ]) && max_duration_ms > 0
    {
        let started = started_at.unwrap_or_else(Utc::now);
        let elapsed = (Utc::now() - started).num_milliseconds().max(0) as u64;
        if elapsed >= max_duration_ms {
            return true;
        }
    }
    if let Some(max_tokens) = pick_u64(&["max_tokens", "token_budget", "tokens"]) {
        let total = numeric(usage, &["total_tokens", "totalTokens", "total"]);
        let total = if total > 0.0 {
            total
        } else {
            numeric(usage, &["input_tokens", "inputTokens", "input"])
                + numeric(usage, &["output_tokens", "outputTokens", "output"])
        };
        if total > max_tokens as f64 {
            return true;
        }
    }
    if let Some(max_cost) = pick_f64(&["max_cost_usd", "max_cost", "cost_usd", "budget_usd"])
        && numeric(usage, &["cost_usd", "costUsd", "cost"]) > max_cost
    {
        return true;
    }
    false
}

fn task_deadline(
    agent_limits: &Value,
    task_budget: &Value,
    started_at: Option<chrono::DateTime<Utc>>,
) -> Option<chrono::DateTime<Utc>> {
    // Explicit deadline fields first.
    for source in [Some(task_budget), Some(agent_limits)]
        .into_iter()
        .flatten()
    {
        for key in ["deadline", "expires_at", "end_at", "ended_at", "max_end_at"] {
            if let Some(text) = source.get(key).and_then(Value::as_str)
                && let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(text)
            {
                return Some(parsed.with_timezone(&Utc));
            }
        }
    }
    let max_duration_ms = get_u64(
        Some(task_budget),
        &[
            "max_duration_ms",
            "duration_ms",
            "timeout_ms",
            "max_runtime_ms",
        ],
    )
    .or_else(|| {
        get_u64(
            Some(agent_limits),
            &[
                "max_duration_ms",
                "duration_ms",
                "timeout_ms",
                "max_runtime_ms",
            ],
        )
    });
    max_duration_ms
        .filter(|ms| *ms > 0)
        .map(|ms| started_at.unwrap_or_else(Utc::now) + ChronoDuration::milliseconds(ms as i64))
}

#[async_trait]
impl ApprovalTaskPort for PgApprovalTaskPort {
    async fn snapshot(&self, task_id: Uuid) -> Result<Option<ApprovalTaskSnapshot>, String> {
        let row = sqlx::query_as::<
            _,
            (
                Uuid,
                String,
                Value,
                Value,
                chrono::DateTime<Utc>,
                Option<chrono::DateTime<Utc>>,
                Uuid,
                Value,
            ),
        >(
            "SELECT t.id, t.status, t.budget, t.usage, t.created_at, t.started_at, t.agent_id, \
                    COALESCE(a.limits, '{}'::jsonb) \
             FROM tasks t LEFT JOIN agents a ON a.id = t.agent_id WHERE t.id = $1",
        )
        .bind(task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        let Some((id, status, budget, usage, _created_at, started_at, agent_id, agent_limits)) =
            row
        else {
            return Ok(None);
        };
        let tool_calls_used: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM tool_calls tc JOIN executions e ON e.id = tc.execution_id WHERE e.task_id = $1",
        )
        .bind(task_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(Some(ApprovalTaskSnapshot {
            task_id: id,
            agent_id,
            status,
            budget_exhausted: budget_exhausted(
                &agent_limits,
                &budget,
                &usage,
                started_at,
                tool_calls_used.max(0) as u64,
            ),
            task_deadline: task_deadline(&agent_limits, &budget, started_at),
            budget: budget.clone(),
            usage,
            started_at,
        }))
    }

    async fn task_status(&self, task_id: Uuid) -> Result<Option<String>, String> {
        let raw: Option<String> = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| e.to_string())?;
        Ok(raw)
    }

    async fn enter_waiting_approval(&self, task_id: Uuid, detail: Value) -> Result<(), String> {
        self.tasks
            .enter_waiting_approval(task_id, detail)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn resume_waiting_approval(&self, task_id: Uuid, detail: Value) -> Result<(), String> {
        self.tasks
            .resume_waiting_approval(task_id, detail)
            .await
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    async fn is_cancelled(&self, task_id: Uuid) -> bool {
        self.task_status(task_id).await.ok().flatten().as_deref() == Some("CANCELLED")
    }
}
