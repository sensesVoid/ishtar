//! PostgreSQL-backed task lifecycle repository (AGT-04).
//!
//! Every valid transition increments `version`, appends
//! `task.status_changed` (+ terminal `task.completed` / `task.failed`)
//! in the **same transaction** as the `tasks` update, and publishes on
//! the [`EventBus`] only **after commit**. `task.created` commits in
//! the same transaction as the task insert. `FOR UPDATE` row locks
//! serialize concurrent transitions; claiming uses
//! `FOR UPDATE SKIP LOCKED`. No `UPDATE status` happens outside a
//! checked transition or a checked atomic claim.

use chrono::{DateTime, Utc};
use ishtar_domain::task::{
    InvalidTransition, NewTask, Task, TaskError, TaskFilter, TaskStateMachine, TaskStatus,
};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::{Value, json};
use sqlx::{PgPool, QueryBuilder};
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

const SELECT_COLUMNS: &str = "id, project_id, agent_id, parent_task_id, objective, \
     success_criteria, plan, status, priority, budget, usage, version, idempotency_key, \
     created_at, started_at, ended_at, error";

/// One page of execution history (AUT-05).
#[derive(Debug, Clone)]
pub struct TaskHistoryPage {
    pub items: Vec<Task>,
    pub next_cursor: Option<String>,
}

const TASK_AGGREGATE: &str = "task";
pub const TASK_CREATED: &str = "task.created";
pub const TASK_STATUS_CHANGED: &str = "task.status_changed";
pub const TASK_COMPLETED: &str = "task.completed";
pub const TASK_FAILED: &str = "task.failed";

pub const WORKER_RESTARTED_CODE: &str = "worker_restarted";

/// Error code for executions forcibly interrupted by graceful worker
/// shutdown (AUT-02: tasks `-> FAILED`, executions `-> INTERRUPTED`).
pub const WORKER_SHUTDOWN_CODE: &str = "worker_shutdown";

fn worker_shutdown_error() -> Value {
    json!({
        "code": WORKER_SHUTDOWN_CODE,
        "message": "worker shutdown interrupted execution; marking task failed for retry",
    })
}

/// Error code for tasks failed by api-restart approval recovery
/// (`WAITING_APPROVAL → FAILED`); matches the MCP tool-result code
/// for expired approvals. Retryable (`FAILED → READY`).
pub const APPROVAL_EXPIRED_CODE: &str = "approval_expired";

fn worker_restarted_error() -> Value {
    json!({
        "code": WORKER_RESTARTED_CODE,
        "message": "worker restarted before execution completed; marking stale running task failed",
    })
}

/// SQLx row shape; `status` decodes from TEXT.
#[derive(sqlx::FromRow)]
struct TaskRow {
    id: Uuid,
    project_id: Option<Uuid>,
    agent_id: Uuid,
    parent_task_id: Option<Uuid>,
    objective: String,
    success_criteria: Value,
    plan: Option<Value>,
    status: String,
    priority: i32,
    budget: Value,
    usage: Value,
    version: i32,
    idempotency_key: Option<String>,
    created_at: DateTime<Utc>,
    started_at: Option<DateTime<Utc>>,
    ended_at: Option<DateTime<Utc>>,
    error: Option<Value>,
}

impl TaskRow {
    fn into_domain(self) -> Result<Task, TaskError> {
        Ok(Task {
            id: self.id,
            project_id: self.project_id,
            agent_id: self.agent_id,
            parent_task_id: self.parent_task_id,
            objective: self.objective,
            success_criteria: self.success_criteria,
            plan: self.plan,
            status: TaskStatus::from_db(&self.status)?,
            priority: self.priority,
            budget: self.budget,
            usage: self.usage,
            version: self.version,
            idempotency_key: self.idempotency_key,
            created_at: self.created_at,
            started_at: self.started_at,
            ended_at: self.ended_at,
            error: self.error,
        })
    }
}

fn db_err(error: sqlx::Error) -> TaskError {
    match error {
        sqlx::Error::RowNotFound => TaskError::NotFound,
        sqlx::Error::Database(ref db) if db.is_check_violation() => {
            TaskError::Validation(db.message().to_owned())
        }
        sqlx::Error::Database(ref db) if db.is_foreign_key_violation() => {
            TaskError::Validation(format!("foreign key violation: {}", db.message()))
        }
        sqlx::Error::Database(ref db) if db.is_unique_violation() => {
            TaskError::Validation(format!("unique violation: {}", db.message()))
        }
        other => TaskError::Database(other.to_string()),
    }
}

fn event_payload(
    task: &Task,
    from: Option<TaskStatus>,
    to: TaskStatus,
    version: i32,
    detail: Value,
) -> Value {
    json!({
        "id": task.id,
        "task_id": task.id,
        "from": from.map(TaskStatus::as_str),
        "to": to.as_str(),
        "version": version,
        "detail": detail,
        "agent_id": task.agent_id,
        "project_id": task.project_id,
    })
}

async fn append_task_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_type: &str,
    payload: Value,
    task_id: Uuid,
) -> Result<(NewEventRow, AppendedEvent), TaskError> {
    let event = NewEventRow {
        id: Uuid::now_v7(),
        r#type: event_type.to_owned(),
        aggregate_type: TASK_AGGREGATE.to_owned(),
        aggregate_id: task_id,
        payload,
    };
    let appended = append_event(&mut **tx, &event).await.map_err(db_err)?;
    Ok((event, appended))
}

/// Add one numeric/structured attempt usage object into accumulated
/// usage. Numeric keys are summed; non-numeric keys take the newest
/// value; keys only in `extra` are added.
fn accumulate_usage(existing: &Value, attempt: &Value) -> Value {
    let mut merged = existing.as_object().cloned().unwrap_or_default();
    if let Some(extra) = attempt.as_object() {
        for (key, value) in extra {
            match (merged.get(key).and_then(Value::as_f64), value.as_f64()) {
                (Some(current), Some(new)) => {
                    let sum = current + new;
                    merged.insert(key.clone(), json!(sum));
                }
                _ => {
                    merged.insert(key.clone(), value.clone());
                }
            }
        }
    }
    Value::Object(merged)
}

struct AppliedTransition {
    updated: Task,
    events: Vec<(NewEventRow, AppendedEvent)>,
}

/// Apply one checked transition on an already-locked current row.
async fn apply_transition(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    current: Task,
    to: TaskStatus,
    detail: Value,
) -> Result<AppliedTransition, TaskError> {
    let from = current.status;
    TaskStateMachine::checked_transition(from, to).map_err(TaskError::InvalidTransition)?;

    let id = current.id;
    let version = current.version + 1;
    let now = Utc::now();

    let mut started_at = current.started_at;
    let mut ended_at = current.ended_at;
    let mut error = current.error.clone();
    let mut usage = current.usage.clone();

    match to {
        TaskStatus::Running => {
            if started_at.is_none() {
                started_at = Some(now);
            }
            ended_at = None;
        }
        TaskStatus::Completed => {
            ended_at = Some(now);
            error = None;
        }
        TaskStatus::Failed => {
            ended_at = Some(now);
            error = Some(
                detail
                    .get("error")
                    .cloned()
                    .or(error.clone())
                    .unwrap_or_else(|| json!({"code":"task_failed","message":"task failed"})),
            );
        }
        TaskStatus::Cancelled | TaskStatus::Expired => {
            ended_at = Some(now);
        }
        TaskStatus::Ready if from == TaskStatus::Failed || from == TaskStatus::Expired => {
            // Retry: clear error/end; a new attempt starts fresh.
            error = None;
            ended_at = None;
        }
        _ => {}
    }

    if let Some(attempt_usage) = detail.get("usage") {
        usage = accumulate_usage(&usage, attempt_usage);
    }

    let row = sqlx::query_as::<_, TaskRow>(&format!(
        "UPDATE tasks SET status = $2, version = $3, started_at = $4, ended_at = $5, \
         error = $6, usage = $7 WHERE id = $1 RETURNING {SELECT_COLUMNS}"
    ))
    .bind(id)
    .bind(to.as_str())
    .bind(version)
    .bind(started_at)
    .bind(ended_at)
    .bind(&error)
    .bind(&usage)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    let updated = row.into_domain()?;

    let payload = event_payload(&updated, Some(from), to, version, detail.clone());
    let mut events = Vec::new();
    let (status_event, appended) =
        append_task_event(tx, TASK_STATUS_CHANGED, payload.clone(), id).await?;
    events.push((status_event, appended));

    match to {
        TaskStatus::Completed => {
            let mut terminal = payload.clone();
            // Artifact ids (and any other fields the runner attached)
            // travel in `detail`; terminal event mirrors `detail`.
            terminal["detail"] = detail.clone();
            let (event, appended) = append_task_event(tx, TASK_COMPLETED, terminal, id).await?;
            events.push((event, appended));
        }
        TaskStatus::Failed => {
            let (event, appended) = append_task_event(tx, TASK_FAILED, payload.clone(), id).await?;
            events.push((event, appended));
        }
        _ => {}
    }

    Ok(AppliedTransition { updated, events })
}

async fn transition_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: Uuid,
    to: TaskStatus,
    detail: Value,
    expected_version: Option<i32>,
    current_override: Option<TaskStatus>,
) -> Result<(Task, Vec<(NewEventRow, AppendedEvent)>), TaskError> {
    let current_row = sqlx::query_as::<_, TaskRow>(&format!(
        "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1 FOR UPDATE"
    ))
    .bind(task_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    let current = match current_row {
        Some(row) => row.into_domain()?,
        None => return Err(TaskError::NotFound),
    };
    if let Some(expected) = expected_version
        && expected != current.version
    {
        return Err(TaskError::VersionConflict {
            expected,
            current: current.version,
        });
    }
    if let Some(known) = current_override
        && current.status != known
    {
        return Err(TaskError::InvalidTransition(InvalidTransition {
            from: current.status,
            to,
        }));
    }
    let applied = apply_transition(tx, current, to, detail).await?;
    Ok((applied.updated, applied.events))
}

/// Task repository backed by Postgres.
#[derive(Clone)]
pub struct PgTaskRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgTaskRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    fn publish(&self, event: NewEventRow, appended: AppendedEvent) {
        // Persist before broadcast: only called after the transaction commits.
        let task_id = event.aggregate_id;
        let _ = task_id;
        self.bus.publish(&EventEnvelope {
            id: event.id,
            seq: appended.seq,
            r#type: event.r#type,
            occurred_at: appended.occurred_at,
            aggregate: AggregateRef {
                r#type: event.aggregate_type,
                id: event.aggregate_id,
            },
            data: event.payload,
        });
    }

    fn publish_all(&self, events: Vec<(NewEventRow, AppendedEvent)>) {
        for (event, appended) in events {
            self.publish(event, appended);
        }
    }

    async fn find_by_idempotency_key(&self, key: &str) -> Result<Option<Task>, TaskError> {
        let row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE idempotency_key = $1"
        ))
        .bind(key)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(TaskRow::into_domain).transpose()
    }

    /// Insert a task + `task.created` in one transaction. When an
    /// `idempotency_key` is present, replays return the original task
    /// with no duplicate creation or events; concurrent inserts are
    /// resolved by the unique index.
    pub async fn create(&self, new: NewTask) -> Result<Task, TaskError> {
        let objective = NewTask::validate_objective(&new.objective)?;
        let success_criteria = if new.success_criteria.is_null() {
            json!({})
        } else {
            new.success_criteria.clone()
        };
        let budget = if new.budget.is_null() {
            json!({})
        } else {
            new.budget.clone()
        };
        let idempotency_key = new
            .idempotency_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
            .map(str::to_owned);

        // Fast replay path (also handled concurrency-safely below).
        if let Some(key) = &idempotency_key
            && let Some(existing) = self.find_by_idempotency_key(key).await?
        {
            return Ok(existing);
        }

        let id = Uuid::now_v7();
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let agent_exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
            .bind(new.agent_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?;
        if agent_exists.is_none() {
            return Err(TaskError::Validation(format!(
                "agent {} does not exist",
                new.agent_id
            )));
        }
        if let Some(project_id) = new.project_id {
            let project_exists: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM projects WHERE id = $1")
                    .bind(project_id)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;
            if project_exists.is_none() {
                return Err(TaskError::Validation(format!(
                    "project {project_id} does not exist"
                )));
            }
        }

        let inserted: Option<TaskRow> = if let Some(key) = &idempotency_key {
            sqlx::query_as::<_, TaskRow>(&format!(
                "INSERT INTO tasks (id, project_id, agent_id, parent_task_id, objective, \
                 success_criteria, plan, status, priority, budget, usage, version, idempotency_key) \
                 VALUES ($1, $2, $3, $4, $5, $6, NULL, 'CREATED', $7, $8, '{{}}'::jsonb, 1, $9) \
                 ON CONFLICT (idempotency_key) DO NOTHING \
                 RETURNING {SELECT_COLUMNS}"
            ))
            .bind(id)
            .bind(new.project_id)
            .bind(new.agent_id)
            .bind(new.parent_task_id)
            .bind(&objective)
            .bind(&success_criteria)
            .bind(new.priority)
            .bind(&budget)
            .bind(key)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
        } else {
            sqlx::query_as::<_, TaskRow>(&format!(
                "INSERT INTO tasks (id, project_id, agent_id, parent_task_id, objective, \
                 success_criteria, plan, status, priority, budget, usage, version, idempotency_key) \
                 VALUES ($1, $2, $3, $4, $5, $6, NULL, 'CREATED', $7, $8, '{{}}'::jsonb, 1, NULL) \
                 RETURNING {SELECT_COLUMNS}"
            ))
            .bind(id)
            .bind(new.project_id)
            .bind(new.agent_id)
            .bind(new.parent_task_id)
            .bind(&objective)
            .bind(&success_criteria)
            .bind(new.priority)
            .bind(&budget)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_err)?
        };

        let Some(row) = inserted else {
            // Concurrent replay won the race; return the original.
            tx.rollback().await.map_err(db_err)?;
            let key = idempotency_key.as_deref().unwrap_or_default();
            return match self.find_by_idempotency_key(key).await? {
                Some(existing) => Ok(existing),
                None => Err(TaskError::Database(
                    "idempotency conflict but no existing task".to_owned(),
                )),
            };
        };
        let task = row.into_domain()?;

        let payload = event_payload(&task, None, TaskStatus::Created, 1, json!({}));
        let (event, appended) = append_task_event(&mut tx, TASK_CREATED, payload, id).await?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event, appended);
        Ok(task)
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Task>, TaskError> {
        let row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(TaskRow::into_domain).transpose()
    }

    pub async fn list(&self, filter: TaskFilter) -> Result<Vec<Task>, TaskError> {
        let mut query = QueryBuilder::new(format!("SELECT {SELECT_COLUMNS} FROM tasks WHERE 1=1"));
        if let Some(status) = filter.status {
            query.push(" AND status = ").push_bind(status.as_str());
        }
        if let Some(agent_id) = filter.agent_id {
            query.push(" AND agent_id = ").push_bind(agent_id);
        }
        if let Some(project_id) = filter.project_id {
            query.push(" AND project_id = ").push_bind(project_id);
        }
        query.push(" ORDER BY created_at DESC, id DESC");
        let rows: Vec<TaskRow> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter().map(TaskRow::into_domain).collect()
    }

    /// Execution history (AUT-05): tasks filtered by status/agent/
    /// project and a `[from, to)` creation window, newest first with
    /// cursor pagination. Cursor is `<created_at_rfc3339>|<id>` of the
    /// previous page's last item.
    pub async fn history(
        &self,
        filter: TaskFilter,
        from: Option<DateTime<Utc>>,
        to: Option<DateTime<Utc>>,
        cursor: Option<String>,
        limit: i64,
    ) -> Result<TaskHistoryPage, TaskError> {
        let limit = limit.clamp(1, 500);
        let mut query = QueryBuilder::new(format!("SELECT {SELECT_COLUMNS} FROM tasks WHERE 1=1"));
        if let Some(status) = filter.status {
            query.push(" AND status = ").push_bind(status.as_str());
        }
        if let Some(agent_id) = filter.agent_id {
            query.push(" AND agent_id = ").push_bind(agent_id);
        }
        if let Some(project_id) = filter.project_id {
            query.push(" AND project_id = ").push_bind(project_id);
        }
        if let Some(from) = from {
            query.push(" AND created_at >= ").push_bind(from);
        }
        if let Some(to) = to {
            query.push(" AND created_at < ").push_bind(to);
        }
        if let Some(cursor) = cursor
            && !cursor.trim().is_empty()
        {
            let (ts_raw, id_raw) = cursor.trim().split_once('|').ok_or_else(|| {
                TaskError::Validation("cursor must be '<created_at>|<id>'".to_owned())
            })?;
            let ts: DateTime<Utc> = ts_raw
                .parse()
                .map_err(|_| TaskError::Validation("cursor timestamp is invalid".to_owned()))?;
            let id = Uuid::parse_str(id_raw.trim())
                .map_err(|_| TaskError::Validation("cursor id must be a UUID".to_owned()))?;
            query
                .push(" AND (created_at, id) < (")
                .push_bind(ts)
                .push(", ")
                .push_bind(id)
                .push(")");
        }
        query
            .push(" ORDER BY created_at DESC, id DESC LIMIT ")
            .push_bind(limit + 1);
        let rows: Vec<TaskRow> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut items: Vec<Task> = rows
            .into_iter()
            .map(TaskRow::into_domain)
            .collect::<Result<Vec<_>, _>>()?;
        let next_cursor = if items.len() as i64 > limit {
            items.truncate(limit as usize);
            items
                .last()
                .map(|t| format!("{}|{}", t.created_at.to_rfc3339(), t.id))
        } else {
            None
        };
        Ok(TaskHistoryPage { items, next_cursor })
    }

    /// `RUNNING → WAITING_APPROVAL`, lenient (no-op when already
    /// `WAITING_APPROVAL`, cancelled, terminal, or otherwise not
    /// `RUNNING`); never fails runner on invalid transitions. AGT-05.
    pub async fn enter_waiting_approval(
        &self,
        task_id: Uuid,
        detail: Value,
    ) -> Result<bool, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current_row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1 FOR UPDATE"
        ))
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = current_row else {
            return Err(TaskError::NotFound);
        };
        let current = row.into_domain()?;
        match current.status {
            TaskStatus::Running => {
                let applied =
                    apply_transition(&mut tx, current, TaskStatus::WaitingApproval, detail).await?;
                tx.commit().await.map_err(db_err)?;
                self.publish_all(applied.events);
                Ok(true)
            }
            TaskStatus::WaitingApproval => {
                tx.rollback().await.map_err(db_err)?;
                Ok(false)
            }
            _ => {
                tx.rollback().await.map_err(db_err)?;
                Ok(false)
            }
        }
    }

    /// `WAITING_APPROVAL → RUNNING`, lenient (no-op when not waiting
    /// / cancelled / terminal); never fails runner on invalid
    /// transitions. AGT-05.
    pub async fn resume_waiting_approval(
        &self,
        task_id: Uuid,
        detail: Value,
    ) -> Result<bool, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current_row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1 FOR UPDATE"
        ))
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = current_row else {
            return Err(TaskError::NotFound);
        };
        let current = row.into_domain()?;
        if current.status == TaskStatus::WaitingApproval {
            let applied = apply_transition(&mut tx, current, TaskStatus::Running, detail).await?;
            tx.commit().await.map_err(db_err)?;
            self.publish_all(applied.events);
            Ok(true)
        } else {
            tx.rollback().await.map_err(db_err)?;
            Ok(false)
        }
    }

    /// `WAITING_APPROVAL → FAILED` for api-restart approval recovery
    /// (F1): lenient — applies only while the task is still
    /// `WAITING_APPROVAL` under the row lock, otherwise a no-op
    /// (`Ok(false)`); never touches cancelled/terminal/other states.
    /// Also marks the task's `RUNNING` executions `FAILED` with the
    /// same error in the same transaction (mirrors
    /// [`Self::recover_worker_restarted`]) so no execution is stranded.
    /// The caller supplies `detail.error` (code `approval_expired`).
    pub async fn fail_waiting_approval(
        &self,
        task_id: Uuid,
        detail: Value,
    ) -> Result<bool, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current_row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1 FOR UPDATE"
        ))
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = current_row else {
            return Err(TaskError::NotFound);
        };
        let current = row.into_domain()?;
        if current.status != TaskStatus::WaitingApproval {
            tx.rollback().await.map_err(db_err)?;
            return Ok(false);
        }
        let error = detail.get("error").cloned().unwrap_or_else(|| {
            json!({
                "code": APPROVAL_EXPIRED_CODE,
                "message": "waiting approval did not survive restart; task marked failed for retry",
            })
        });
        // Normalize: the transition's error fallback must agree with
        // the execution error written below.
        let mut detail = detail;
        if detail.get("error").is_none()
            && let Some(object) = detail.as_object_mut()
        {
            object.insert("error".to_owned(), error.clone());
        }
        let applied = apply_transition(&mut tx, current, TaskStatus::Failed, detail).await?;
        sqlx::query(
            "UPDATE executions SET status = 'FAILED', ended_at = now(), \
             error = $1 WHERE task_id = $2 AND status = 'RUNNING'",
        )
        .bind(&error)
        .bind(task_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish_all(applied.events);
        Ok(true)
    }

    /// Forced failure on graceful worker shutdown (AUT-02): while the
    /// task is in a state that may go `-> FAILED` under the row lock,
    /// mark it `FAILED` (`worker_shutdown`, events in the same
    /// transaction) and its `RUNNING` execution `INTERRUPTED` with the
    /// same error. Terminal (`COMPLETED`/`CANCELLED`) and otherwise
    /// non-failable states are a race-safe no-op (`Ok(false)`) and are
    /// never clobbered.
    pub async fn fail_worker_shutdown(
        &self,
        task_id: Uuid,
        execution_id: Uuid,
    ) -> Result<bool, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current_row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1 FOR UPDATE"
        ))
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(row) = current_row else {
            return Err(TaskError::NotFound);
        };
        let current = row.into_domain()?;
        if !TaskStateMachine::can_transition(current.status, TaskStatus::Failed) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(false);
        }
        let error = worker_shutdown_error();
        let applied = apply_transition(
            &mut tx,
            current,
            TaskStatus::Failed,
            json!({ "error": error.clone() }),
        )
        .await?;
        sqlx::query(
            "UPDATE executions SET status = 'INTERRUPTED', ended_at = now(), \
             error = $1 WHERE id = $2 AND task_id = $3 AND status = 'RUNNING'",
        )
        .bind(&error)
        .bind(execution_id)
        .bind(task_id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        self.publish_all(applied.events);
        Ok(true)
    }

    /// Checked transition (explicit table; no other `UPDATE status`).
    pub async fn transition(
        &self,
        task_id: Uuid,
        to: TaskStatus,
        detail: Value,
    ) -> Result<Task, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let (updated, events) = transition_in_tx(&mut tx, task_id, to, detail, None, None).await?;
        tx.commit().await.map_err(db_err)?;
        self.publish_all(events);
        Ok(updated)
    }

    /// `POST cancel`: idempotent cancel from any cancellable active
    /// state; `CANCELLED` returns current; `COMPLETED` / other invalid
    /// transitions are rejected. Optional `expected_version` checks
    /// current version. Appends the cancellation event at most once.
    pub async fn cancel(
        &self,
        task_id: Uuid,
        expected_version: Option<i32>,
    ) -> Result<Task, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current_row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1 FOR UPDATE"
        ))
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let current = match current_row {
            Some(row) => row.into_domain()?,
            None => return Err(TaskError::NotFound),
        };
        if let Some(expected) = expected_version
            && expected != current.version
        {
            return Err(TaskError::VersionConflict {
                expected,
                current: current.version,
            });
        }
        if current.status == TaskStatus::Cancelled {
            tx.rollback().await.map_err(db_err)?;
            return Ok(current);
        }
        let (updated, events) = transition_in_tx(
            &mut tx,
            task_id,
            TaskStatus::Cancelled,
            json!({}),
            None,
            None,
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        self.publish_all(events);
        Ok(updated)
    }

    /// `POST retry`: `FAILED|EXPIRED -> READY`, `version + 1`, clear
    /// error/end. Returns current task after retry; previous executions
    /// are preserved. Optional `expected_version` checks current.
    pub async fn retry(
        &self,
        task_id: Uuid,
        expected_version: Option<i32>,
    ) -> Result<Task, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current_row = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE id = $1 FOR UPDATE"
        ))
        .bind(task_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let current = match current_row {
            Some(row) => row.into_domain()?,
            None => return Err(TaskError::NotFound),
        };
        if let Some(expected) = expected_version
            && expected != current.version
        {
            return Err(TaskError::VersionConflict {
                expected,
                current: current.version,
            });
        }
        let from = current.status;
        if !matches!(from, TaskStatus::Failed | TaskStatus::Expired) {
            return Err(TaskError::InvalidTransition(InvalidTransition {
                from,
                to: TaskStatus::Ready,
            }));
        }
        let applied =
            apply_transition(&mut tx, current, TaskStatus::Ready, json!({"retry": true})).await?;
        tx.commit().await.map_err(db_err)?;
        self.publish_all(applied.events);
        Ok(applied.updated)
    }

    /// Worker claiming: atomically claim up to `limit` `CREATED`
    /// tasks, `CREATED -> PLANNING`, `FOR UPDATE SKIP LOCKED`, one
    /// execution per claim, event + version in the same transaction.
    pub async fn claim_created(&self, limit: i64) -> Result<Vec<Task>, TaskError> {
        self.claim(TaskStatus::Created, TaskStatus::Planning, limit)
            .await
    }

    /// Retry claiming: atomically claim up to `limit` `READY` tasks
    /// (manual retry / retry-ready), `READY -> RUNNING`,
    /// `FOR UPDATE SKIP LOCKED`, event + version in the same
    /// transaction.
    pub async fn claim_ready_retry(&self, limit: i64) -> Result<Vec<Task>, TaskError> {
        self.claim(TaskStatus::Ready, TaskStatus::Running, limit)
            .await
    }

    async fn claim(
        &self,
        from: TaskStatus,
        to: TaskStatus,
        limit: i64,
    ) -> Result<Vec<Task>, TaskError> {
        // Defensive: only checked arrows are ever executed.
        debug_assert!(TaskStateMachine::can_transition(from, to));
        let limit = limit.max(1);
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let rows = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE status = $1 \
             ORDER BY priority DESC, created_at ASC, id ASC \
             FOR UPDATE SKIP LOCKED LIMIT $2"
        ))
        .bind(from.as_str())
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let mut claimed = Vec::with_capacity(rows.len());
        let mut events = Vec::new();
        for row in rows {
            let current = row.into_domain()?;
            let applied = apply_transition(&mut tx, current, to, json!({})).await?;
            claimed.push(applied.updated);
            events.extend(applied.events);
        }
        tx.commit().await.map_err(db_err)?;
        self.publish_all(events);
        Ok(claimed)
    }

    /// Worker-restart recovery: stale `RUNNING` tasks are marked
    /// `FAILED` (`worker_restarted`, version + 1, `ended_at`, event
    /// log in the same transaction); orphan `RUNNING` executions are
    /// marked `FAILED`. Nothing is reset to `CREATED`; no processes
    /// are killed. Retry works `FAILED -> READY`.
    pub async fn recover_worker_restarted(&self) -> Result<usize, TaskError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        let rows = sqlx::query_as::<_, TaskRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM tasks WHERE status = 'RUNNING' FOR UPDATE"
        ))
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;

        let error = worker_restarted_error();
        let mut events = Vec::new();
        let mut recovered = 0usize;
        for row in rows {
            let current = row.into_domain()?;
            let applied = apply_transition(
                &mut tx,
                current,
                TaskStatus::Failed,
                json!({ "error": error.clone() }),
            )
            .await?;
            events.extend(applied.events);
            recovered += 1;
        }

        // Orphan RUNNING executions (including those under tasks just
        // failed above): mark FAILED; never re-run.
        sqlx::query(
            "UPDATE executions SET status = 'FAILED', ended_at = now(), \
             error = $1 WHERE status = 'RUNNING'",
        )
        .bind(&error)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        tx.commit().await.map_err(db_err)?;
        self.publish_all(events);
        Ok(recovered)
    }

    /// Events for one task: `task`, matching `execution`, and
    /// `tool_call` events, `seq > after`, ascending. Event types are
    /// whatever the durable log recorded (task + execution families).
    pub async fn events_after(
        &self,
        task_id: Uuid,
        after: i64,
        limit: i64,
    ) -> Result<Vec<EventEnvelope>, TaskError> {
        let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM tasks WHERE id = $1")
            .bind(task_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        if exists.is_none() {
            return Err(TaskError::NotFound);
        }
        let task_id_text = task_id.to_string();
        let rows = sqlx::query_as::<_, EventRowDb>(
            "SELECT seq, id, type, aggregate_type, aggregate_id, payload, created_at \
             FROM events \
             WHERE seq > $1 AND ( \
               (aggregate_type = 'task' AND aggregate_id = $2) \
               OR payload->>'task_id' = $3 \
               OR (aggregate_type = 'execution' AND aggregate_id IN \
                    (SELECT id FROM executions WHERE task_id = $2)) \
               OR (aggregate_type = 'tool_call' AND aggregate_id IN \
                    (SELECT id FROM executions WHERE task_id = $2)) \
             ) ORDER BY seq ASC LIMIT $4",
        )
        .bind(after)
        .bind(task_id)
        .bind(task_id_text)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(EventRowDb::into_envelope).collect())
    }
}

#[derive(sqlx::FromRow)]
struct EventRowDb {
    seq: i64,
    id: Uuid,
    #[sqlx(rename = "type")]
    r#type: String,
    aggregate_type: String,
    aggregate_id: Uuid,
    payload: Value,
    created_at: DateTime<Utc>,
}

impl EventRowDb {
    fn into_envelope(self) -> EventEnvelope {
        EventEnvelope {
            id: self.id,
            seq: self.seq,
            r#type: self.r#type,
            occurred_at: self.created_at,
            aggregate: AggregateRef {
                r#type: self.aggregate_type,
                id: self.aggregate_id,
            },
            data: self.payload,
        }
    }
}

/// `PgTaskStatusPort` (AGT-02 `task.status` tool): real store-backed
/// status, ownership from `tasks.agent_id`.
#[derive(Clone)]
pub struct PgTaskStatusPort {
    pool: PgPool,
}

impl PgTaskStatusPort {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl ishtar_core::ports::TaskStatusPort for PgTaskStatusPort {
    async fn task_status(
        &self,
        task_id: Uuid,
        _agent_id: Option<Uuid>,
    ) -> Result<Option<ishtar_core::ports::TaskStatusSnapshot>, String> {
        let row: Option<(String, Uuid, Option<Uuid>)> =
            sqlx::query_as("SELECT status, agent_id, project_id FROM tasks WHERE id = $1")
                .bind(task_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|error| error.to_string())?;
        Ok(row.map(
            |(status, agent_id, project_id)| ishtar_core::ports::TaskStatusSnapshot {
                task_id,
                status,
                agent_id: Some(agent_id),
                project_id,
            },
        ))
    }
}
