//! PostgreSQL approvals (AGT-05): exact-payload pending rows,
//! atomic under-row-lock decisions, replay safety, `audit_logs` +
//! `approval.requested` / `approval.decided` / `approval.expired`
//! in one transaction; publish on the [`EventBus`] only after commit.
//!
//! `_execution_token` is recursively scrubbed before anything is
//! recorded. Reasons are bounded + secret-safe. No payload logging.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::permission::scrub_execution_token;
use ishtar_core::ports::approvals::safe_reason;
use ishtar_core::ports::{
    Approval, ApprovalCreateResult, ApprovalDecision, ApprovalDecisionOutcome, ApprovalList,
    ApprovalRepository, ApprovalStatus, NewApproval, RepoError, Risk,
};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::tx::{AppendedEvent, NewEventRow, append_event};

/// Local single-user `decided_by` value (checkpoint; never
/// model-controlled).
pub const LOCAL_USER: &str = "user";

pub const APPROVAL_AGGREGATE: &str = "approval";
pub const APPROVAL_REQUESTED: &str = "approval.requested";
pub const APPROVAL_DECIDED: &str = "approval.decided";
pub const APPROVAL_EXPIRED: &str = "approval.expired";

const SELECT_COLUMNS: &str = "a.id, a.task_id, a.execution_id, a.tool_call_id, \
     COALESCE(a.agent_id, t.agent_id) AS agent_id, a.action, a.payload_hash, a.payload, \
     a.target, a.risk, a.status, a.requested_at, a.decided_at, a.decided_by, a.reason, \
     a.expires_at, a.id AS approval_id, a.native, a.mcp, a.channel, a.request_id, \
     a.opencode_session_id";

#[derive(sqlx::FromRow)]
struct ApprovalRow {
    id: Uuid,
    task_id: Uuid,
    execution_id: Option<Uuid>,
    tool_call_id: Option<Uuid>,
    agent_id: Uuid,
    action: String,
    payload_hash: String,
    payload: Value,
    target: Option<String>,
    risk: String,
    status: String,
    requested_at: DateTime<Utc>,
    decided_at: Option<DateTime<Utc>>,
    decided_by: Option<String>,
    reason: Option<String>,
    expires_at: DateTime<Utc>,
    approval_id: Uuid,
    native: bool,
    mcp: bool,
    channel: Option<String>,
    request_id: Option<String>,
    opencode_session_id: Option<String>,
}

impl ApprovalRow {
    fn into_domain(self) -> Result<Approval, RepoError> {
        Ok(Approval {
            id: self.id,
            task_id: self.task_id,
            execution_id: self.execution_id,
            tool_call_id: self.tool_call_id,
            agent_id: self.agent_id,
            action: self.action,
            payload_hash: self.payload_hash,
            payload: scrub_execution_token(&self.payload),
            target: self.target,
            risk: Risk::from_db(&self.risk),
            status: ApprovalStatus::parse(&self.status).ok_or_else(|| {
                RepoError::Database(format!("unknown approval status {:?}", self.status))
            })?,
            requested_at: self.requested_at,
            decided_at: self.decided_at,
            decided_by: self.decided_by,
            reason: self.reason,
            expires_at: self.expires_at,
            approval_id: self.approval_id,
            native: self.native,
            mcp: self.mcp,
            channel: self.channel,
            request_id: self.request_id,
            opencode_session_id: self.opencode_session_id,
        })
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.map(|v| v.trim().to_owned()).filter(|v| !v.is_empty())
}

fn db_err(error: sqlx::Error) -> RepoError {
    match error {
        sqlx::Error::RowNotFound => RepoError::NotFound,
        sqlx::Error::Database(ref db) if db.is_check_violation() => {
            RepoError::Validation(db.message().to_owned())
        }
        sqlx::Error::Database(ref db) if db.is_unique_violation() => {
            RepoError::Conflict(db.message().to_owned())
        }
        other => RepoError::Database(other.to_string()),
    }
}

/// Postgres `approvals` + `permissions` repository.
#[derive(Clone)]
pub struct PgApprovalRepository {
    pool: PgPool,
    bus: EventBus,
}

impl PgApprovalRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self { pool, bus }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }

    fn publish(&self, event: NewEventRow, appended: AppendedEvent) {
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

    async fn append(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        event_type: &str,
        approval_id: Uuid,
        payload: Value,
    ) -> Result<(NewEventRow, AppendedEvent), RepoError> {
        let event = NewEventRow {
            id: Uuid::now_v7(),
            r#type: event_type.to_owned(),
            aggregate_type: APPROVAL_AGGREGATE.to_owned(),
            aggregate_id: approval_id,
            payload: scrub_execution_token(&payload),
        };
        let appended = append_event(&mut **tx, &event).await.map_err(db_err)?;
        Ok((event, appended))
    }

    async fn audit(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        action: &str,
        approval_id: Uuid,
        actor_type: &str,
        actor_id: Option<String>,
        payload: Value,
    ) -> Result<(), RepoError> {
        sqlx::query(
            "INSERT INTO audit_logs (id, actor_type, actor_id, action, target_type, target_id, payload) \
             VALUES ($1, $2, $3, $4, 'approval', $5, $6)",
        )
        .bind(Uuid::now_v7())
        .bind(actor_type)
        .bind(actor_id)
        .bind(action)
        .bind(approval_id.to_string())
        .bind(scrub_execution_token(&payload))
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
        Ok(())
    }
}

fn requested_payload(approval: &Approval, request_metadata: Option<&Value>) -> Value {
    let mut payload = json!({
        "approval_id": approval.id,
        "task_id": approval.task_id,
        "execution_id": approval.execution_id,
        "tool_call_id": approval.tool_call_id,
        "agent_id": approval.agent_id,
        "action": approval.action,
        "tool_key": approval.action,
        "payload_hash": approval.payload_hash,
        "payload": scrub_execution_token(&approval.payload),
        "risk": approval.risk.as_str(),
        "expires_at": approval.expires_at,
        "request_id": approval.request_id,
        "target": approval.target,
        "native": approval.native,
        "mcp": approval.mcp,
        "channel": approval.channel,
        "requested_at": approval.requested_at,
        "reason": approval.reason,
    });
    if let (Some(object), Some(extra)) = (
        payload.as_object_mut(),
        request_metadata.and_then(Value::as_object),
    ) {
        // safe request metadata only when needed; never overwrite
        // required fields; `_execution_token` scrubbed recursively.
        for (key, value) in extra {
            if key == "_execution_token" || key == "execution_token" {
                continue;
            }
            object
                .entry(key.clone())
                .or_insert_with(|| scrub_execution_token(value));
        }
    }
    scrub_execution_token(&payload)
}

fn decision_payload(approval: &Approval, decision: &str) -> Value {
    json!({
        "approval_id": approval.id,
        "task_id": approval.task_id,
        "execution_id": approval.execution_id,
        "tool_call_id": approval.tool_call_id,
        "agent_id": approval.agent_id,
        "action": approval.action,
        "tool_key": approval.action,
        "payload_hash": approval.payload_hash,
        "payload": scrub_execution_token(&approval.payload),
        "risk": approval.risk.as_str(),
        "status": approval.status.as_str(),
        "decision": decision,
        "reason": approval.reason,
        "decided_by": approval.decided_by,
        "decided_at": approval.decided_at,
        "target": approval.target,
        "native": approval.native,
        "mcp": approval.mcp,
        "channel": approval.channel,
        "request_id": approval.request_id,
        "opencode_session_id": approval.opencode_session_id,
    })
}

fn expired_payload(approval: &Approval) -> Value {
    json!({
        "approval_id": approval.id,
        "task_id": approval.task_id,
        "execution_id": approval.execution_id,
        "tool_call_id": approval.tool_call_id,
        "agent_id": approval.agent_id,
        "action": approval.action,
        "tool_key": approval.action,
        "payload_hash": approval.payload_hash,
        "risk": approval.risk.as_str(),
        "reason": approval.reason,
        "target": approval.target,
        "native": approval.native,
        "mcp": approval.mcp,
        "channel": approval.channel,
        "request_id": approval.request_id,
        "opencode_session_id": approval.opencode_session_id,
        "expired_at": Utc::now(),
        "expires_at": approval.expires_at,
    })
}

async fn load_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<Option<Approval>, RepoError> {
    let row = sqlx::query_as::<_, ApprovalRow>(&format!(
        "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id \
         WHERE a.id = $1 FOR UPDATE OF a"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    row.map(ApprovalRow::into_domain).transpose()
}

async fn find_duplicate(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    new: &NewApproval,
) -> Result<Option<Approval>, RepoError> {
    // Native OpenCode: match request_id (+ session) first.
    if new.native
        && let Some(request_id) = new.request_id.as_deref()
        && let Some(session) = new.opencode_session_id.as_deref()
    {
        let row = sqlx::query_as::<_, ApprovalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id \
             WHERE a.request_id = $1 AND a.opencode_session_id = $2 \
             ORDER BY a.requested_at ASC LIMIT 1 FOR UPDATE OF a"
        ))
        .bind(request_id)
        .bind(session)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
        if let Some(row) = row {
            return Ok(Some(row.into_domain()?));
        }
    }
    // Match payload_hash + execution + action.
    if let Some(execution_id) = new.execution_id {
        let row = sqlx::query_as::<_, ApprovalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id \
             WHERE a.execution_id = $1 AND a.action = $2 AND a.payload_hash = $3 \
               AND a.native = $4 AND a.mcp = $5 AND a.status = 'pending' \
             ORDER BY a.requested_at ASC LIMIT 1 FOR UPDATE OF a"
        ))
        .bind(execution_id)
        .bind(&new.action)
        .bind(&new.payload_hash)
        .bind(new.native)
        .bind(new.mcp)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
        if let Some(row) = row {
            return Ok(Some(row.into_domain()?));
        }
        // Cross-channel duplicate: native + MCP (or a replayed
        // event) matching request id / payload hash / execution +
        // action returns the existing pending approval.
        let row = sqlx::query_as::<_, ApprovalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id \
             WHERE a.execution_id = $1 AND a.action = $2 AND a.payload_hash = $3 \
               AND a.status = 'pending' \
             ORDER BY a.requested_at ASC LIMIT 1 FOR UPDATE OF a"
        ))
        .bind(execution_id)
        .bind(&new.action)
        .bind(&new.payload_hash)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_err)?;
        if let Some(row) = row {
            return Ok(Some(row.into_domain()?));
        }
    }
    Ok(None)
}

async fn expire_locked(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    approval: Approval,
) -> Result<(Approval, (NewEventRow, AppendedEvent)), RepoError> {
    let id = approval.id;
    let _ = approval;
    // `UPDATE … RETURNING` can't join `tasks`; re-read locked row.
    sqlx::query("UPDATE approvals SET status = 'expired', decided_at = now(), reason = COALESCE(reason, 'expired'), decided_by = COALESCE(decided_by, 'system') WHERE id = $1")
        .bind(id)
        .execute(&mut **tx)
        .await
        .map_err(db_err)?;
    let updated = load_locked(tx, id).await?.ok_or(RepoError::NotFound)?;
    let payload = expired_payload(&updated);
    let event = PgApprovalRepository::append(tx, APPROVAL_EXPIRED, id, payload.clone()).await?;
    PgApprovalRepository::audit(tx, "expired", id, "system", None, payload).await?;
    Ok((updated, event))
}

#[async_trait]
impl ApprovalRepository for PgApprovalRepository {
    async fn create(&self, new: NewApproval) -> Result<ApprovalCreateResult, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;

        if let Some(existing) = find_duplicate(&mut tx, &new).await? {
            tx.rollback().await.map_err(db_err)?;
            return Ok(ApprovalCreateResult {
                approval: existing,
                created: false,
            });
        }

        // Payload safety: scrub `_execution_token` recursively; keep
        // every other approval-bound argument verbatim. The same
        // applies to `request_metadata` before anything is recorded.
        let payload = scrub_execution_token(&new.payload);
        let request_metadata = new
            .request_metadata
            .clone()
            .map(|metadata| scrub_execution_token(&metadata));
        let payload_hash = new.payload_hash.clone();
        let id = Uuid::now_v7();
        let now = Utc::now();

        // Verify task exists + capture agent id.
        let task_agent: Option<Uuid> =
            sqlx::query_scalar("SELECT agent_id FROM tasks WHERE id = $1")
                .bind(new.task_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
        let Some(task_agent) = task_agent else {
            return Err(RepoError::NotFound);
        };
        let agent_id = if new.agent_id == Uuid::nil() {
            task_agent
        } else {
            new.agent_id
        };

        sqlx::query(
            "INSERT INTO approvals \
             (id, task_id, execution_id, tool_call_id, action, payload_hash, payload, target, risk, \
              status, requested_at, expires_at, native, mcp, channel, request_id, opencode_session_id, \
              agent_id, tool_key, request_metadata) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, 'pending', $10, $11, $12, $13, $14, $15, $16, $17, $18, $19)",
        )
        .bind(id)
        .bind(new.task_id)
        .bind(new.execution_id)
        .bind(new.tool_call_id)
        .bind(&new.action)
        .bind(&payload_hash)
        .bind(&payload)
        .bind(non_empty(new.target.clone()).as_deref())
        .bind(new.risk.as_str())
        .bind(now)
        .bind(new.expires_at)
        .bind(new.native)
        .bind(new.mcp)
        .bind(new.channel.as_deref())
        .bind(non_empty(new.request_id.clone()).as_deref())
        .bind(non_empty(new.opencode_session_id.clone()).as_deref())
        .bind(agent_id)
        .bind(Some(new.action.clone()))
        .bind(request_metadata.clone().unwrap_or_else(|| json!({})))
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        // Link tool call when known.
        if let Some(tool_call_id) = new.tool_call_id {
            sqlx::query(
                "UPDATE tool_calls SET approval_id = $1 WHERE id = $2 AND approval_id IS NULL",
            )
            .bind(id)
            .bind(tool_call_id)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        }

        let approval = load_locked(&mut tx, id).await?.ok_or(RepoError::NotFound)?;
        let event_payload = requested_payload(&approval, request_metadata.as_ref());
        let event = Self::append(&mut tx, APPROVAL_REQUESTED, id, event_payload.clone()).await?;
        Self::audit(
            &mut tx,
            APPROVAL_REQUESTED,
            id,
            "system",
            None,
            event_payload,
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event.0, event.1);
        Ok(ApprovalCreateResult {
            approval,
            created: true,
        })
    }

    async fn get(&self, id: Uuid) -> Result<Option<Approval>, RepoError> {
        let row = sqlx::query_as::<_, ApprovalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id WHERE a.id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        let Some(approval) = row.map(ApprovalRow::into_domain).transpose()? else {
            return Ok(None);
        };
        // Lazily expire due pendings.
        if approval.status == ApprovalStatus::Pending && approval.expires_at <= Utc::now() {
            let _ = self.expire(id).await?;
            return self.get_unexpired(id).await;
        }
        Ok(Some(approval))
    }

    async fn list(
        &self,
        status: Option<ApprovalStatus>,
        cursor: Option<String>,
        limit: i64,
    ) -> Result<ApprovalList, RepoError> {
        let limit = limit.clamp(1, 500);
        // Expire due pendings before listing.
        let _ = self.expire_due(50).await;
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id WHERE 1=1"
        ));
        if let Some(status) = status {
            query.push(" AND a.status = ").push_bind(status.as_str());
        }
        if let Some(cursor) = cursor
            && !cursor.trim().is_empty()
        {
            query.push(" AND a.requested_at < ").push_bind(cursor);
        }
        query
            .push(" ORDER BY a.requested_at DESC, a.id DESC LIMIT ")
            .push_bind(limit + 1);
        let rows: Vec<ApprovalRow> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut items: Vec<Approval> = Vec::new();
        for row in rows {
            items.push(row.into_domain()?);
        }
        let next_cursor = if items.len() as i64 > limit {
            items.truncate(limit as usize);
            items.last().map(|a| a.requested_at.to_rfc3339())
        } else {
            None
        };
        Ok(ApprovalList { items, next_cursor })
    }

    async fn decide(
        &self,
        id: Uuid,
        decision: ApprovalDecision,
        reason: Option<String>,
        decided_by: String,
    ) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = load_locked(&mut tx, id).await?;
        let Some(current) = current else {
            return Ok(None);
        };
        if current.status != ApprovalStatus::Pending {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Some(ApprovalDecisionOutcome {
                approval: current,
                changed: false,
            }));
        }

        // Expired pending: mark expired (no `approval.decided`).
        if current.expires_at <= Utc::now() {
            let (updated, event) = expire_locked(&mut tx, current).await?;
            tx.commit().await.map_err(db_err)?;
            self.publish(event.0, event.1);
            return Ok(Some(ApprovalDecisionOutcome {
                approval: updated,
                changed: true,
            }));
        }

        let new_status = decision.resulting_status();
        let decided_by = if decided_by.trim().is_empty() {
            LOCAL_USER.to_owned()
        } else {
            decided_by
        };
        let safe_reason = safe_reason(reason);
        let decision_str = decision.as_str();

        sqlx::query("UPDATE approvals SET status = $2, decided_at = now(), decided_by = $3, reason = $4 WHERE id = $1")
            .bind(id)
            .bind(new_status.as_str())
            .bind(&decided_by)
            .bind(safe_reason.as_deref())
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let updated = load_locked(&mut tx, id).await?.ok_or(RepoError::NotFound)?;

        let event_payload = decision_payload(&updated, decision_str);
        let audit_action = match decision {
            ApprovalDecision::ApproveOnce => "approved",
            ApprovalDecision::Reject => "rejected",
        };
        let event = Self::append(&mut tx, APPROVAL_DECIDED, id, event_payload.clone()).await?;
        Self::audit(
            &mut tx,
            audit_action,
            id,
            "user",
            Some(decided_by.clone()),
            event_payload,
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event.0, event.1);
        Ok(Some(ApprovalDecisionOutcome {
            approval: updated,
            changed: true,
        }))
    }

    async fn expire(&self, id: Uuid) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        self.expire_inner(id, false).await
    }

    async fn expire_restart(&self, id: Uuid) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        // Restart recovery: force-expire regardless of `expires_at`;
        // the waiter being recovered does not exist anymore.
        self.expire_inner(id, true).await
    }

    async fn list_for_task(
        &self,
        task_id: Uuid,
        status: Option<ApprovalStatus>,
        limit: i64,
    ) -> Result<Vec<Approval>, RepoError> {
        let limit = limit.clamp(1, 500);
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id WHERE a.task_id = "
        ));
        query.push_bind(task_id);
        if let Some(status) = status {
            query.push(" AND a.status = ").push_bind(status.as_str());
        }
        query
            .push(" ORDER BY a.requested_at ASC, a.id ASC LIMIT ")
            .push_bind(limit);
        let rows: Vec<ApprovalRow> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        rows.into_iter().map(ApprovalRow::into_domain).collect()
    }

    async fn expire_due(&self, limit: i64) -> Result<Vec<Approval>, RepoError> {
        let limit = limit.clamp(1, 500);
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE status = 'pending' AND expires_at <= now() \
             ORDER BY expires_at ASC LIMIT $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(limit)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        if ids.is_empty() {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        let mut events = Vec::new();
        for id in ids {
            if let Some(current) = load_locked(&mut tx, id).await?
                && current.status == ApprovalStatus::Pending
                && current.expires_at <= Utc::now()
            {
                let (updated, event) = expire_locked(&mut tx, current).await?;
                events.push(event);
                out.push(updated);
            }
        }
        tx.commit().await.map_err(db_err)?;
        for (event, appended) in events {
            self.publish(event, appended);
        }
        Ok(out)
    }

    async fn claim_expired_finalization(&self, id: Uuid) -> Result<Option<Approval>, RepoError> {
        // Atomic claim under the row lock: a single UPDATE flips the
        // `request_metadata.expired_finalized` marker absent →
        // present only for `expired` rows; concurrent claimants
        // re-evaluate the WHERE clause after the winner commits and
        // affect 0 rows. Cancelled/rejected rows never match.
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let claimed = sqlx::query(
            "UPDATE approvals SET request_metadata = \
             CASE WHEN jsonb_typeof(request_metadata) = 'object' \
             THEN jsonb_set(request_metadata, '{expired_finalized}', 'true'::jsonb, true) \
             ELSE jsonb_build_object('expired_finalized', true) END \
             WHERE id = $1 AND status = 'expired' \
             AND (request_metadata -> 'expired_finalized') IS NULL",
        )
        .bind(id)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if claimed.rows_affected() == 0 {
            tx.rollback().await.map_err(db_err)?;
            return Ok(None);
        }
        let approval = load_locked(&mut tx, id).await?.ok_or(RepoError::NotFound)?;
        tx.commit().await.map_err(db_err)?;
        Ok(Some(approval))
    }

    async fn list_expired_unfinalized(&self, limit: i64) -> Result<Vec<Approval>, RepoError> {
        let limit = limit.clamp(1, 500);
        let rows = sqlx::query_as::<_, ApprovalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id \
             WHERE a.status = 'expired' AND (a.request_metadata -> 'expired_finalized') IS NULL \
             ORDER BY a.decided_at ASC NULLS FIRST, a.requested_at ASC, a.id ASC LIMIT $1"
        ))
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            out.push(row.into_domain()?);
        }
        Ok(out)
    }

    async fn cancel_for_task(
        &self,
        task_id: Uuid,
        reason: Option<String>,
    ) -> Result<Vec<Approval>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM approvals WHERE task_id = $1 AND status = 'pending' FOR UPDATE SKIP LOCKED",
        )
        .bind(task_id)
        .fetch_all(&mut *tx)
        .await
        .map_err(db_err)?;
        let mut out = Vec::new();
        let mut events = Vec::new();
        let safe_reason = safe_reason(reason).unwrap_or_else(|| "cancelled".to_owned());
        for id in ids {
            let Some(current) = load_locked(&mut tx, id).await? else {
                continue;
            };
            if current.status != ApprovalStatus::Pending {
                continue;
            }
            sqlx::query(
                "UPDATE approvals SET status = 'rejected', decided_at = now(), decided_by = 'system', reason = $2 WHERE id = $1",
            )
            .bind(id)
            .bind(&safe_reason)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let updated = load_locked(&mut tx, id).await?.ok_or(RepoError::NotFound)?;
            let event_payload = decision_payload(&updated, ApprovalDecision::Reject.as_str());
            let event = Self::append(&mut tx, APPROVAL_DECIDED, id, event_payload.clone()).await?;
            Self::audit(&mut tx, "rejected", id, "system", None, event_payload).await?;
            events.push(event);
            out.push(updated);
        }
        tx.commit().await.map_err(db_err)?;
        for (event, appended) in events {
            self.publish(event, appended);
        }
        Ok(out)
    }

    async fn cancel(
        &self,
        id: Uuid,
        reason: Option<String>,
    ) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = load_locked(&mut tx, id).await?;
        let Some(current) = current else {
            return Ok(None);
        };
        if current.status != ApprovalStatus::Pending {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Some(ApprovalDecisionOutcome {
                approval: current,
                changed: false,
            }));
        }
        let safe_reason = safe_reason(reason).unwrap_or_else(|| "cancelled".to_owned());
        sqlx::query(
            "UPDATE approvals SET status = 'rejected', decided_at = now(), decided_by = 'system', reason = $2 WHERE id = $1",
        )
        .bind(id)
        .bind(&safe_reason)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let updated = load_locked(&mut tx, id).await?.ok_or(RepoError::NotFound)?;
        let event_payload = decision_payload(&updated, ApprovalDecision::Reject.as_str());
        let event = Self::append(&mut tx, APPROVAL_DECIDED, id, event_payload.clone()).await?;
        Self::audit(&mut tx, "rejected", id, "system", None, event_payload).await?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event.0, event.1);
        Ok(Some(ApprovalDecisionOutcome {
            approval: updated,
            changed: true,
        }))
    }
}

impl PgApprovalRepository {
    /// Shared expire core: `force` skips the `expires_at` due check
    /// (restart recovery); otherwise only due pendings expire.
    /// Exactly-once via the `FOR UPDATE` load + status re-check.
    async fn expire_inner(
        &self,
        id: Uuid,
        force: bool,
    ) -> Result<Option<ApprovalDecisionOutcome>, RepoError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = load_locked(&mut tx, id).await?;
        let Some(current) = current else {
            return Ok(None);
        };
        if current.status != ApprovalStatus::Pending {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Some(ApprovalDecisionOutcome {
                approval: current,
                changed: false,
            }));
        }
        if !force && current.expires_at > Utc::now() {
            tx.rollback().await.map_err(db_err)?;
            return Ok(Some(ApprovalDecisionOutcome {
                approval: current,
                changed: false,
            }));
        }
        let (updated, event) = expire_locked(&mut tx, current).await?;
        tx.commit().await.map_err(db_err)?;
        self.publish(event.0, event.1);
        Ok(Some(ApprovalDecisionOutcome {
            approval: updated,
            changed: true,
        }))
    }

    async fn get_unexpired(&self, id: Uuid) -> Result<Option<Approval>, RepoError> {
        let row = sqlx::query_as::<_, ApprovalRow>(&format!(
            "SELECT {SELECT_COLUMNS} FROM approvals a JOIN tasks t ON t.id = a.task_id WHERE a.id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        row.map(ApprovalRow::into_domain).transpose()
    }
}

/// Explicit permissions (`permissions` table).
#[derive(Clone)]
pub struct PgPermissionRepository {
    pool: PgPool,
}

impl PgPermissionRepository {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait]
impl ishtar_core::ports::PermissionRepository for PgPermissionRepository {
    async fn list_for_agent(
        &self,
        agent_id: Uuid,
    ) -> Result<Vec<ishtar_core::permission::Permission>, RepoError> {
        let rows = sqlx::query_as::<_, PermissionRow>(
            "SELECT id, agent_id, resource_type, resource_id, action, effect FROM permissions WHERE agent_id = $1",
        )
        .bind(agent_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(rows.into_iter().map(PermissionRow::into_domain).collect())
    }
}

#[derive(sqlx::FromRow)]
struct PermissionRow {
    id: Uuid,
    agent_id: Uuid,
    resource_type: String,
    resource_id: Option<String>,
    action: String,
    effect: String,
}

impl PermissionRow {
    fn into_domain(self) -> ishtar_core::permission::Permission {
        let effect = ishtar_core::permission::Effect::parse(&self.effect)
            .unwrap_or(ishtar_core::permission::Effect::Deny); // fail closed
        ishtar_core::permission::Permission {
            id: self.id,
            agent_id: self.agent_id,
            resource_type: self.resource_type,
            resource_id: self.resource_id,
            action: self.action,
            effect,
        }
    }
}
