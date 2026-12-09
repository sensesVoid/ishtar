//! AUT-03 Postgres persistence for workflows + runs (migration
//! `0014_workflows`): definition CRUD with optimistic concurrency,
//! run creation with a non-claimable parent task and idempotency
//! replay, cancel/retry guards, and the sequential DAG executor
//! (in `workflow_executor`).
//!
//! Contracts:
//!
//! - Every mutation is one transaction: row change + its durable
//!   `events` rows commit or roll back together; events publish on
//!   the bus only after commit. All stored JSON (definitions,
//!   checkpoints, outputs, event payloads) is scrubbed of both
//!   `_execution_token` and `execution_token` keys.
//! - Invalid definitions/fields are rejected before any write, so
//!   nothing mutates and no event is appended.
//! - `create_run` inserts the parent task directly as
//!   `WAITING_DEPENDENCY` (never `CREATED`/`READY`, so the normal
//!   task worker can never claim it) plus the `pending` run and
//!   `task.created` / `workflow.run_created` events atomically. A
//!   replayed client idempotency key returns the existing run with
//!   no duplicate rows or events.
//! - Tool-step policy is enforced twice with the same checks:
//!   at definition time (when executor deps are wired) and again
//!   immediately before dispatch. Only registered, instance-enabled,
//!   agent-assigned, `Risk::Low`, non-approval-gated tools run;
//!   `approval_granted` is never asserted for workflow tool calls.
//! - `expected_version` on update is optional (tasks precedent): when
//!   present it must match or the update is a `version_conflict`
//!   with no mutation/event.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use ishtar_core::permission::InstancePolicy;
use ishtar_core::ports::{
    ApprovalRepository, ConfigRepoError, ConfigVersion, PermissionRepository, Risk, ToolRepository,
    WorkflowConfigRestore,
};
use ishtar_core::services::{CONFIG_ACTOR_LOCAL_USER, sanitize_config_value};
use ishtar_events::EventBus;
use ishtar_protocol::{AggregateRef, EventEnvelope};
use ishtar_tools::ToolRegistry;
use serde_json::{Value, json};
use sqlx::PgPool;
use uuid::Uuid;

use crate::workflow::{
    MAX_WORKFLOW_DESCRIPTION_CHARS, MAX_WORKFLOW_NAME_CHARS, NewWorkflow, ParsedWorkflowDefinition,
    Workflow, WorkflowPatch, WorkflowRun, WorkflowServiceError, WorkflowStep, banned_tool_key,
    initial_checkpoint, scrub_workflow_value, validate_workflow_definition, workflow_validation,
};

const WORKFLOW_COLUMNS: &str = "id, project_id, name, description, definition, version, \
    status, created_at, updated_at";
const RUN_COLUMNS: &str =
    "id, workflow_id, task_id, status, checkpoint, started_at, ended_at, error";

/// Page of workflows (`{items, next_cursor}` at the API layer).
#[derive(Debug, Clone)]
pub struct WorkflowPage {
    pub items: Vec<Workflow>,
    pub next_cursor: Option<String>,
}

/// Page of workflow runs.
#[derive(Debug, Clone)]
pub struct WorkflowRunPage {
    pub items: Vec<WorkflowRun>,
    pub next_cursor: Option<String>,
}

pub(crate) struct AppendedEvent {
    pub(crate) envelope: EventEnvelope,
}

fn db_err(error: sqlx::Error) -> WorkflowServiceError {
    WorkflowServiceError::Database(error.to_string())
}

/// EXT-02 scrubbed configuration snapshot of a workflow.
fn workflow_snapshot(workflow: &Workflow) -> Value {
    sanitize_config_value(&json!({
        "id": workflow.id,
        "project_id": workflow.project_id,
        "name": workflow.name,
        "description": workflow.description,
        "definition": workflow.definition,
        "status": workflow.status,
    }))
}

async fn insert_config_version_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    workflow_id: Uuid,
    version: i32,
    snapshot: &Value,
    actor: &str,
) -> Result<(Uuid, DateTime<Utc>), WorkflowServiceError> {
    let snapshot = sanitize_config_value(snapshot);
    sqlx::query_as::<_, (Uuid, DateTime<Utc>)>(
        "INSERT INTO config_versions (id, entity_type, entity_id, version, snapshot, actor) \
         VALUES ($1, 'workflow', $2, $3, $4, $5) RETURNING id, created_at",
    )
    .bind(Uuid::now_v7())
    .bind(workflow_id.to_string())
    .bind(version)
    .bind(&snapshot)
    .bind(actor)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)
}

fn versioned_payload(workflow_id: Uuid, version: i32, actor: &str) -> Value {
    json!({
        "entity_type": "workflow",
        "entity_id": workflow_id.to_string(),
        "version": version,
        "actor": actor,
    })
}

fn validation(field: &str, message: impl Into<String>) -> WorkflowServiceError {
    workflow_validation(field, message)
}

fn check_name(name: &str) -> Result<String, WorkflowServiceError> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err(validation("name", "must not be blank"));
    }
    if trimmed.chars().count() > MAX_WORKFLOW_NAME_CHARS {
        return Err(validation(
            "name",
            format!("must be at most {MAX_WORKFLOW_NAME_CHARS} characters"),
        ));
    }
    Ok(trimmed.to_owned())
}

fn normalize_description(
    description: Option<String>,
) -> Result<Option<String>, WorkflowServiceError> {
    match description {
        None => Ok(None),
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.chars().count() > MAX_WORKFLOW_DESCRIPTION_CHARS {
                return Err(validation(
                    "description",
                    format!("must be at most {MAX_WORKFLOW_DESCRIPTION_CHARS} characters"),
                ));
            }
            Ok(if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_owned())
            })
        }
    }
}

/// Postgres-backed workflow repository + executor. Construct with
/// [`PgWorkflowRepository::new`] for CRUD/run creation, then wire
/// executor dependencies with
/// [`PgWorkflowRepository::with_executor_deps`] (the worker always
/// does; the API wires them too so definition-time tool policy is
/// enforced on create/update).
#[derive(Clone)]
pub struct PgWorkflowRepository {
    pub(crate) pool: PgPool,
    pub(crate) bus: EventBus,
    pub(crate) registry: Option<Arc<ToolRegistry>>,
    pub(crate) tool_repo: Option<Arc<dyn ToolRepository>>,
    pub(crate) approvals: Option<Arc<dyn ApprovalRepository>>,
    pub(crate) permissions: Option<Arc<dyn PermissionRepository>>,
    pub(crate) instance_policy: InstancePolicy,
}

impl PgWorkflowRepository {
    pub fn new(pool: PgPool, bus: EventBus) -> Self {
        Self {
            pool,
            bus,
            registry: None,
            tool_repo: None,
            approvals: None,
            permissions: None,
            instance_policy: InstancePolicy::default(),
        }
    }

    /// Wire the in-code registry (dispatch + risk checks), the
    /// Postgres tool projection/assignments, and the approvals
    /// repository (workflow approval steps + cancel hook).
    pub fn with_executor_deps(
        mut self,
        registry: Arc<ToolRegistry>,
        tool_repo: Arc<dyn ToolRepository>,
        approvals: Arc<dyn ApprovalRepository>,
        permissions: Arc<dyn PermissionRepository>,
        instance_policy: InstancePolicy,
    ) -> Self {
        self.registry = Some(registry);
        self.tool_repo = Some(tool_repo);
        self.approvals = Some(approvals);
        self.permissions = Some(permissions);
        self.instance_policy = instance_policy;
        self
    }

    pub fn with_approvals(mut self, approvals: Arc<dyn ApprovalRepository>) -> Self {
        self.approvals = Some(approvals);
        self
    }

    pub(crate) fn publish(&self, appended: Vec<AppendedEvent>) {
        for event in appended {
            self.bus.publish(&event.envelope);
        }
    }

    /// Definition-time tool policy (also re-checked before dispatch
    /// by the executor). Pure structural/banned-key validation runs
    /// always; registry/DB checks run when deps are wired.
    async fn validate_definition_db(
        &self,
        definition: &Value,
    ) -> Result<ParsedWorkflowDefinition, WorkflowServiceError> {
        let parsed = validate_workflow_definition(definition)?;
        if let (Some(registry), Some(tool_repo)) = (&self.registry, &self.tool_repo) {
            for step in &parsed.steps {
                if step.step_type != "tool" {
                    continue;
                }
                self.check_tool_step(step, &parsed, registry, tool_repo)
                    .await?;
            }
        }
        Ok(parsed)
    }

    /// Full permission-engine check for one tool call (instance +
    /// agent policy + explicit `permissions` rows + risk +
    /// prohibitions), requiring `Effect::Allow`. Assignment /
    /// instance `enabled` are checked separately by the caller;
    /// `approval_granted` is never consulted because no
    /// workflow-created pre-approval exists. Fails closed.
    pub(crate) async fn check_tool_permission(
        &self,
        agent_id: Uuid,
        key: &str,
        args: &Value,
    ) -> Result<(), String> {
        let Some(permissions_repo) = &self.permissions else {
            return Err("permission repository is not wired".to_owned());
        };
        // Caller passes a known registry key; find returns a
        // borrowed descriptor, cloned for the permission probe.
        let registry = self
            .registry
            .as_ref()
            .ok_or_else(|| "tool registry is not wired".to_owned())?;
        let tool = registry
            .find(key)
            .cloned()
            .ok_or_else(|| format!("unknown tool '{key}'"))?;
        let agent_status: Option<String> =
            sqlx::query_scalar("SELECT status FROM agents WHERE id = $1")
                .bind(agent_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|_| "agent lookup failed".to_owned())?;
        match agent_status.as_deref() {
            Some("active") => {}
            Some(_) => return Err("agent is not active".to_owned()),
            None => return Err("agent not found".to_owned()),
        }
        let agent_permissions: Value =
            sqlx::query_scalar("SELECT permissions FROM agents WHERE id = $1")
                .bind(agent_id)
                .fetch_optional(&self.pool)
                .await
                .map_err(|_| "agent lookup failed".to_owned())?
                .unwrap_or_else(|| json!({}));
        let agent = ishtar_domain::agent::AgentConfig {
            permissions: agent_permissions,
            ..Default::default()
        };
        let permissions = permissions_repo
            .list_for_agent(agent_id)
            .await
            .map_err(|_| "permission repository lookup failed".to_owned())?;
        let scrubbed_args = scrub_workflow_value(args);
        let resource = ishtar_core::permission::resource_from_args(&scrubbed_args);
        let evaluation = ishtar_core::permission::PermissionEngine::new(
            self.instance_policy.clone(),
            permissions,
        )
        .with_registered_enabled_assigned(true)
        .evaluate(ishtar_core::permission::PolicyInput {
            agent: &agent,
            tool: &tool,
            resource: resource.as_deref(),
            args: &scrubbed_args,
        });
        if evaluation != ishtar_core::permission::Effect::Allow {
            return Err(format!("permission denied ({})", evaluation.as_str()));
        }
        Ok(())
    }

    async fn check_tool_step(
        &self,
        step: &WorkflowStep,
        parsed: &ParsedWorkflowDefinition,
        registry: &ToolRegistry,
        tool_repo: &Arc<dyn ToolRepository>,
    ) -> Result<(), WorkflowServiceError> {
        let field = format!("steps.{}", step.id);
        let key = step
            .tool_key()
            .ok_or_else(|| validation(&field, "tool or tool_key is required"))?;
        if banned_tool_key(&key) {
            return Err(validation(
                &field,
                format!("tool '{key}' is not allowed in workflows"),
            ));
        }
        let descriptor = registry
            .find(&key)
            .ok_or_else(|| validation(&field, format!("unknown tool '{key}'")))?;
        if descriptor.risk != Risk::Low || ishtar_core::permission::required_approval(descriptor) {
            return Err(validation(
                &field,
                format!("tool '{key}' must be low-risk and not approval-gated for workflow use"),
            ));
        }
        let record = tool_repo
            .find_by_key(&key)
            .await
            .map_err(|e| WorkflowServiceError::Database(e.to_string()))?
            .ok_or_else(|| validation(&field, format!("unknown tool '{key}'")))?;
        if !record.enabled {
            return Err(validation(
                &field,
                format!("tool '{key}' is disabled at the instance level"),
            ));
        }
        // Assignment is checkable at definition time when an
        // effective agent is already known (the step's own agent, or
        // the workflow's first agent step — the parent-task agent).
        // Otherwise it is enforced at execution time against the
        // parent task's agent.
        let mut effective = step.agent_id().or_else(|| parsed.first_agent_id());
        if effective.is_none() {
            effective = parsed
                .steps
                .iter()
                .filter(|step| step.step_type == "tool")
                .find_map(WorkflowStep::agent_id);
        }
        if effective.is_none() {
            effective = parsed
                .steps
                .iter()
                .filter(|step| step.step_type == "approval")
                .find_map(WorkflowStep::agent_id);
        }
        if effective.is_none() {
            effective = sqlx::query_scalar::<_, Uuid>(
                "SELECT id FROM agents ORDER BY created_at ASC, id ASC LIMIT 1",
            )
            .fetch_optional(&self.pool)
            .await
            .map_err(|e| WorkflowServiceError::Database(e.to_string()))?;
        }
        if let Some(agent_id) = effective {
            let assignment = tool_repo
                .agent_tool(agent_id, &key)
                .await
                .map_err(|e| WorkflowServiceError::Database(e.to_string()))?;
            match assignment {
                Some(assignment) if assignment.enabled => {}
                _ => {
                    return Err(validation(
                        &field,
                        format!("tool '{key}' is not assigned to the effective agent"),
                    ));
                }
            }
            self.check_tool_permission(agent_id, &key, &step.tool_args())
                .await
                .map_err(|message| validation(&field, message))?;
        }
        Ok(())
    }

    /// Create a workflow at version 1; emits `workflow.created`.
    pub async fn create(
        &self,
        new: NewWorkflow,
        now: DateTime<Utc>,
    ) -> Result<Workflow, WorkflowServiceError> {
        let name = check_name(&new.name)?;
        let description = normalize_description(new.description)?;
        let definition = scrub_workflow_value(&new.definition);
        self.validate_definition_db(&definition).await?;

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let workflow: WorkflowRow = sqlx::query_as(&format!(
            "INSERT INTO workflows (id, project_id, name, description, definition, version, status, updated_at) \
             VALUES ($1, $2, $3, $4, $5, 1, 'active', $6) RETURNING {WORKFLOW_COLUMNS}"
        ))
        .bind(Uuid::now_v7())
        .bind(new.project_id)
        .bind(&name)
        .bind(description.as_deref())
        .bind(&definition)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let workflow = workflow.into_domain();
        insert_config_version_row(
            &mut tx,
            workflow.id,
            workflow.version,
            &workflow_snapshot(&workflow),
            CONFIG_ACTOR_LOCAL_USER,
        )
        .await?;
        let appended = vec![
            append_raw_event(
                &mut tx,
                "workflow.created",
                "workflow",
                workflow.id,
                workflow_payload(&workflow),
            )
            .await?,
            append_raw_event(
                &mut tx,
                "config.versioned",
                "workflow",
                workflow.id,
                versioned_payload(workflow.id, workflow.version, CONFIG_ACTOR_LOCAL_USER),
            )
            .await?,
        ];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(workflow)
    }

    pub async fn get(&self, id: Uuid) -> Result<Option<Workflow>, WorkflowServiceError> {
        let row: Option<WorkflowRow> = sqlx::query_as(&format!(
            "SELECT {WORKFLOW_COLUMNS} FROM workflows WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(WorkflowRow::into_domain))
    }

    /// Newest first; cursor is `<created_at_rfc3339>|<id>` of the
    /// previous page's last item.
    pub async fn list(
        &self,
        limit: i64,
        cursor: Option<String>,
    ) -> Result<WorkflowPage, WorkflowServiceError> {
        let limit = limit.clamp(1, 500);
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT {WORKFLOW_COLUMNS} FROM workflows WHERE 1=1"
        ));
        if let Some(cursor) = cursor
            && !cursor.trim().is_empty()
        {
            let (ts_raw, id_raw) = cursor
                .trim()
                .split_once('|')
                .ok_or_else(|| validation("cursor", "cursor must be '<created_at>|<id>'"))?;
            let ts: DateTime<Utc> = ts_raw
                .parse()
                .map_err(|_| validation("cursor", "cursor timestamp is invalid"))?;
            let id = Uuid::parse_str(id_raw.trim())
                .map_err(|_| validation("cursor", "cursor id must be a UUID"))?;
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
        let rows: Vec<WorkflowRow> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut items: Vec<Workflow> = rows.into_iter().map(WorkflowRow::into_domain).collect();
        let next_cursor = if items.len() as i64 > limit {
            items.truncate(limit as usize);
            items
                .last()
                .map(|w| format!("{}|{}", w.created_at.to_rfc3339(), w.id))
        } else {
            None
        };
        Ok(WorkflowPage { items, next_cursor })
    }

    /// Apply a patch under an optional version guard; version + 1
    /// and `workflow.updated` on success. Invalid merged state or a
    /// stale `expected_version` rejects with no mutation/event.
    pub async fn update(
        &self,
        id: Uuid,
        expected_version: Option<i32>,
        patch: WorkflowPatch,
        now: DateTime<Utc>,
    ) -> Result<Workflow, WorkflowServiceError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_workflow(&mut tx, id).await?;

        if let Some(expected) = expected_version
            && expected != current.version
        {
            return Err(WorkflowServiceError::VersionConflict {
                expected,
                current: current.version,
            });
        }

        let name = match &patch.name {
            Some(raw) => check_name(raw)?,
            None => current.name.clone(),
        };
        let description = match &patch.description {
            Some(value) => normalize_description(value.clone())?,
            None => current.description.clone(),
        };
        let definition = match &patch.definition {
            Some(raw) => scrub_workflow_value(raw),
            None => current.definition.clone(),
        };
        if patch.definition.is_some() {
            self.validate_definition_db(&definition).await?;
        }
        let status = match &patch.status {
            Some(raw) => {
                let status = raw.trim().to_ascii_lowercase();
                if status != "active" && status != "disabled" {
                    return Err(validation(
                        "status",
                        format!("unknown workflow status '{raw}' (active|disabled)"),
                    ));
                }
                status
            }
            None => current.status.clone(),
        };

        let row: WorkflowRow = sqlx::query_as(&format!(
            "UPDATE workflows SET name = $2, description = $3, definition = $4, \
             status = $5, version = version + 1, updated_at = $6 WHERE id = $1 \
             RETURNING {WORKFLOW_COLUMNS}"
        ))
        .bind(id)
        .bind(&name)
        .bind(description.as_deref())
        .bind(&definition)
        .bind(&status)
        .bind(now)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_err)?;
        let workflow = row.into_domain();
        insert_config_version_row(
            &mut tx,
            workflow.id,
            workflow.version,
            &workflow_snapshot(&workflow),
            CONFIG_ACTOR_LOCAL_USER,
        )
        .await?;
        let appended = vec![
            append_raw_event(
                &mut tx,
                "workflow.updated",
                "workflow",
                workflow.id,
                workflow_payload(&workflow),
            )
            .await?,
            append_raw_event(
                &mut tx,
                "config.versioned",
                "workflow",
                workflow.id,
                versioned_payload(workflow.id, workflow.version, CONFIG_ACTOR_LOCAL_USER),
            )
            .await?,
        ];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(workflow)
    }

    /// Create a run: parent task (`WAITING_DEPENDENCY`, never
    /// claimable as a normal agent task) + `pending` run +
    /// `task.created`/`workflow.run_created` events in one
    /// transaction. `idempotency_key` (client-supplied) replays
    /// return the existing run with no duplicate rows/events.
    /// Disabled workflows are rejected; a workflow with no agent
    /// step/tool/approval agent and no existing agent in the
    /// database is an honest validation error, never a fabricated
    /// agent.
    pub async fn create_run(
        &self,
        workflow_id: Uuid,
        idempotency_key: Option<String>,
        _now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let client_key = match idempotency_key {
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.chars().count() > 255 {
                    return Err(validation(
                        "idempotency_key",
                        "must be at most 255 characters",
                    ));
                }
                if trimmed.is_empty() {
                    None
                } else {
                    Some(trimmed.to_owned())
                }
            }
            None => None,
        };

        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let workflow = lock_workflow(&mut tx, workflow_id).await?;

        // Idempotent replay (checked before the disabled guard so a
        // replay still returns the original run).
        if let Some(key) = &client_key {
            let task_key = format!("workflow-run:{workflow_id}:{key}");
            let existing_task: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM tasks WHERE idempotency_key = $1")
                    .bind(&task_key)
                    .fetch_optional(&mut *tx)
                    .await
                    .map_err(db_err)?;
            if let Some(task_id) = existing_task {
                let existing_run: Option<WorkflowRunRow> = sqlx::query_as(&format!(
                    "SELECT {RUN_COLUMNS} FROM workflow_runs WHERE task_id = $1 ORDER BY id ASC LIMIT 1"
                ))
                .bind(task_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_err)?;
                if let Some(run_row) = existing_run
                    && run_row.workflow_id == workflow_id
                {
                    let run = run_row.into_domain();
                    tx.commit().await.map_err(db_err)?;
                    return Ok(run);
                }
                // Task exists without its run (crash-repair path is
                // unreachable with the atomic insert below, but stay
                // idempotent if it ever happens): link a fresh run.
                let run_id = Uuid::now_v7();
                insert_run_row(&mut tx, run_id, workflow_id, Some(task_id)).await?;
                let run = fetch_run(&mut tx, run_id).await?;
                let appended = vec![
                    append_raw_event(
                        &mut tx,
                        "workflow.run_created",
                        "workflow_run",
                        run.id,
                        run_payload(&run, &json!({})),
                    )
                    .await?,
                ];
                tx.commit().await.map_err(db_err)?;
                self.publish(appended);
                return Ok(run);
            }
        }

        if workflow.status != "active" {
            return Err(WorkflowServiceError::InvalidTransition {
                from: workflow.status.clone(),
                to: "run".to_owned(),
            });
        }

        let parsed = validate_workflow_definition(&workflow.definition).map_err(|_| {
            WorkflowServiceError::Database("stored workflow definition is invalid".to_owned())
        })?;
        let agent_id = self.resolve_parent_agent(&mut tx, &parsed).await?;

        let run_id = Uuid::now_v7();
        let task_id = Uuid::now_v7();
        let task_key = match &client_key {
            Some(key) => format!("workflow-run:{workflow_id}:{key}"),
            None => format!("workflow-run:{run_id}"),
        };
        let objective = {
            let text = format!("Workflow run {run_id}: {}", workflow.name);
            text.chars().take(500).collect::<String>()
        };
        sqlx::query(
            "INSERT INTO tasks (id, project_id, agent_id, parent_task_id, objective, \
             success_criteria, plan, status, priority, budget, usage, version, idempotency_key) \
             VALUES ($1, $2, $3, NULL, $4, $5, NULL, 'WAITING_DEPENDENCY', 0, '{}'::jsonb, '{}'::jsonb, 1, $6)",
        )
        .bind(task_id)
        .bind(workflow.project_id)
        .bind(agent_id)
        .bind(&objective)
        .bind(json!({
            "workflow_id": workflow_id,
            "workflow_run_id": run_id,
        }))
        .bind(&task_key)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;

        insert_run_row(&mut tx, run_id, workflow_id, Some(task_id)).await?;
        let run = fetch_run(&mut tx, run_id).await?;

        let mut appended = Vec::new();
        appended.push(
            append_raw_event(
                &mut tx,
                "task.created",
                "task",
                task_id,
                json!({
                    "id": task_id,
                    "task_id": task_id,
                    "from": Value::Null,
                    "to": "WAITING_DEPENDENCY",
                    "version": 1,
                    "detail": {"workflow_run_id": run_id, "workflow_id": workflow_id},
                    "agent_id": agent_id,
                    "project_id": workflow.project_id,
                }),
            )
            .await?,
        );
        appended.push(
            append_raw_event(
                &mut tx,
                "workflow.run_created",
                "workflow_run",
                run.id,
                run_payload(&run, &json!({})),
            )
            .await?,
        );
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
    }

    async fn resolve_parent_agent(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        parsed: &ParsedWorkflowDefinition,
    ) -> Result<Uuid, WorkflowServiceError> {
        let step_agent = parsed
            .first_agent_id()
            .or_else(|| {
                parsed
                    .steps
                    .iter()
                    .filter(|s| s.step_type == "tool")
                    .find_map(|s| s.agent_id())
            })
            .or_else(|| {
                parsed
                    .steps
                    .iter()
                    .filter(|s| s.step_type == "approval")
                    .find_map(|s| s.agent_id())
            });
        if let Some(agent_id) = step_agent {
            let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
                .bind(agent_id)
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?;
            if exists.is_none() {
                return Err(validation(
                    "agent_id",
                    format!("agent {agent_id} does not exist"),
                ));
            }
            return Ok(agent_id);
        }
        // No agent-bearing step: fall back to the oldest existing
        // agent (deterministic). The parent task is never claimed
        // as a normal task; its agent is attribution (approvals).
        let existing: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM agents ORDER BY created_at ASC, id ASC LIMIT 1")
                .fetch_optional(&mut **tx)
                .await
                .map_err(db_err)?;
        existing.ok_or_else(|| {
            validation(
                "agent_id",
                "no agent available for the workflow parent task and the definition has no agent step",
            )
        })
    }

    pub async fn get_run(&self, id: Uuid) -> Result<Option<WorkflowRun>, WorkflowServiceError> {
        let row: Option<WorkflowRunRow> = sqlx::query_as(&format!(
            "SELECT {RUN_COLUMNS} FROM workflow_runs WHERE id = $1"
        ))
        .bind(id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        Ok(row.map(WorkflowRunRow::into_domain))
    }

    /// Runs of one workflow, newest (id) first; cursor is a run id.
    pub async fn list_runs(
        &self,
        workflow_id: Uuid,
        limit: i64,
        cursor: Option<String>,
    ) -> Result<WorkflowRunPage, WorkflowServiceError> {
        let limit = limit.clamp(1, 500);
        let exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM workflows WHERE id = $1")
            .bind(workflow_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        if exists.is_none() {
            return Err(WorkflowServiceError::NotFound(workflow_id));
        }
        let mut query = sqlx::QueryBuilder::new(format!(
            "SELECT {RUN_COLUMNS} FROM workflow_runs WHERE workflow_id = "
        ));
        query.push_bind(workflow_id);
        if let Some(cursor) = cursor
            && !cursor.trim().is_empty()
        {
            let cursor_id = Uuid::parse_str(cursor.trim())
                .map_err(|_| validation("cursor", "cursor must be a run UUID"))?;
            query.push(" AND id < ").push_bind(cursor_id);
        }
        query.push(" ORDER BY id DESC LIMIT ").push_bind(limit + 1);
        let rows: Vec<WorkflowRunRow> = query
            .build_query_as()
            .fetch_all(&self.pool)
            .await
            .map_err(db_err)?;
        let mut items: Vec<WorkflowRun> =
            rows.into_iter().map(WorkflowRunRow::into_domain).collect();
        let next_cursor = if items.len() as i64 > limit {
            items.truncate(limit as usize);
            items.last().map(|r| r.id.to_string())
        } else {
            None
        };
        Ok(WorkflowRunPage { items, next_cursor })
    }

    /// Cancel a non-terminal run (idempotent for already-cancelled):
    /// run -> `cancelled`, parent + in-flight child tasks ->
    /// `CANCELLED`, pending approvals for the parent + in-flight
    /// children are cancelled through the approvals repo. A waiting
    /// approval makes the error code `approval_cancelled`.
    pub async fn cancel_run(
        &self,
        run_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let (run, cancelled_task_ids) = {
            let mut tx = self.pool.begin().await.map_err(db_err)?;
            let current = lock_run(&mut tx, run_id).await?;
            if current.status == "cancelled" {
                tx.rollback().await.map_err(db_err)?;
                return Ok(current);
            }
            if current.status == "succeeded" || current.status == "failed" {
                return Err(WorkflowServiceError::InvalidTransition {
                    from: current.status.clone(),
                    to: "cancelled".to_owned(),
                });
            }
            let waiting = current
                .checkpoint
                .get("waiting")
                .and_then(Value::as_object)
                .is_some_and(|w| !w.is_empty());
            let code = if waiting {
                "approval_cancelled"
            } else {
                "cancelled"
            };
            let error = json!({
                "code": code,
                "message": "workflow run cancelled",
            });
            let mut checkpoint = current.checkpoint.clone();
            if let Some(object) = checkpoint.as_object_mut() {
                object.insert("waiting".to_owned(), json!({}));
            }
            sqlx::query(
                "UPDATE workflow_runs SET status = 'cancelled', checkpoint = $2, \
                 ended_at = $3, error = $4 WHERE id = $1",
            )
            .bind(run_id)
            .bind(&checkpoint)
            .bind(now)
            .bind(&error)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
            let run = fetch_run(&mut tx, run_id).await?;
            let mut appended = vec![
                append_raw_event(
                    &mut tx,
                    "workflow.run_cancelled",
                    "workflow_run",
                    run.id,
                    run_payload(&run, &json!({"error": error})),
                )
                .await?,
            ];

            let mut cancelled_task_ids = Vec::new();
            if let Some(parent) = run.task_id {
                cancelled_task_ids.push(parent);
                appended.extend(
                    transition_task_in_tx(
                        &mut tx,
                        parent,
                        "CANCELLED",
                        &json!({"workflow_run_id": run_id, "cancelled": true}),
                        now,
                        &[
                            "CREATED",
                            "PLANNING",
                            "READY",
                            "RUNNING",
                            "WAITING_APPROVAL",
                            "WAITING_DEPENDENCY",
                            "VALIDATING",
                        ],
                    )
                    .await?,
                );
                // In-flight child agent tasks for this run.
                let child_ids: Vec<Uuid> = sqlx::query_scalar(
                    "SELECT id FROM tasks WHERE idempotency_key LIKE $1 \
                     AND status IN ('CREATED','PLANNING','READY','RUNNING', \
                       'WAITING_APPROVAL','WAITING_DEPENDENCY','VALIDATING') \
                     ORDER BY created_at ASC, id ASC",
                )
                .bind(format!("workflow:{run_id}:%"))
                .fetch_all(&mut *tx)
                .await
                .map_err(db_err)?;
                for child_id in child_ids {
                    cancelled_task_ids.push(child_id);
                    appended.extend(
                        transition_task_in_tx(
                            &mut tx,
                            child_id,
                            "CANCELLED",
                            &json!({"workflow_run_id": run_id, "cancelled": true}),
                            now,
                            &[
                                "CREATED",
                                "PLANNING",
                                "READY",
                                "RUNNING",
                                "WAITING_APPROVAL",
                                "WAITING_DEPENDENCY",
                                "VALIDATING",
                            ],
                        )
                        .await?,
                    );
                }
            }
            tx.commit().await.map_err(db_err)?;
            self.publish(appended);
            (run, cancelled_task_ids)
        };

        if let Some(approvals) = &self.approvals {
            for task_id in cancelled_task_ids {
                if let Err(error) = approvals
                    .cancel_for_task(task_id, Some("cancelled".to_owned()))
                    .await
                {
                    tracing::warn!(run_id = %run_id, task_id = %task_id, error = %error, "workflow cancel: approval cancellation failed");
                }
            }
        }
        Ok(run)
    }

    /// Retry a `failed` run only: back to `pending` with the
    /// checkpoint preserved (`completed` steps are never re-run;
    /// `failed_step` is retained until that step completes). The
    /// parent task is reset `FAILED -> WAITING_DEPENDENCY` (never
    /// `READY`, so it stays unclaimable) with a status-changed
    /// event.
    pub async fn retry_run(
        &self,
        run_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_run(&mut tx, run_id).await?;
        if current.status != "failed" {
            return Err(WorkflowServiceError::InvalidTransition {
                from: current.status.clone(),
                to: "pending".to_owned(),
            });
        }
        let mut checkpoint = current.checkpoint.clone();
        if let Some(object) = checkpoint.as_object_mut() {
            object.insert("waiting".to_owned(), json!({}));
        }
        sqlx::query(
            "UPDATE workflow_runs SET status = 'pending', checkpoint = $2, \
             ended_at = NULL, error = NULL WHERE id = $1",
        )
        .bind(run_id)
        .bind(&checkpoint)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let run = fetch_run(&mut tx, run_id).await?;
        let mut appended = vec![
            append_raw_event(
                &mut tx,
                "workflow.run_retried",
                "workflow_run",
                run.id,
                run_payload(&run, &json!({})),
            )
            .await?,
        ];
        if let Some(parent) = run.task_id
            && let Some(event) = reset_task_to_waiting_dependency(
                &mut tx,
                parent,
                &json!({"workflow_run_id": run_id, "retry": true}),
                now,
            )
            .await?
        {
            appended.push(event);
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
    }
}

// ------------------------- row helpers -------------------------

#[derive(sqlx::FromRow)]
pub(crate) struct WorkflowRow {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub name: String,
    pub description: Option<String>,
    pub definition: Value,
    pub version: i32,
    pub status: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

impl WorkflowRow {
    pub(crate) fn into_domain(self) -> Workflow {
        Workflow {
            id: self.id,
            project_id: self.project_id,
            name: self.name,
            description: self.description,
            definition: scrub_workflow_value(&self.definition),
            version: self.version,
            status: self.status,
            created_at: self.created_at,
            updated_at: self.updated_at,
        }
    }
}

#[derive(sqlx::FromRow)]
pub(crate) struct WorkflowRunRow {
    pub id: Uuid,
    pub workflow_id: Uuid,
    pub task_id: Option<Uuid>,
    pub status: String,
    pub checkpoint: Value,
    pub started_at: Option<DateTime<Utc>>,
    pub ended_at: Option<DateTime<Utc>>,
    pub error: Option<Value>,
}

impl WorkflowRunRow {
    pub(crate) fn into_domain(self) -> WorkflowRun {
        WorkflowRun {
            id: self.id,
            workflow_id: self.workflow_id,
            task_id: self.task_id,
            status: self.status,
            checkpoint: scrub_workflow_value(&self.checkpoint),
            started_at: self.started_at,
            ended_at: self.ended_at,
            error: self.error.map(|e| scrub_workflow_value(&e)),
        }
    }
}

pub(crate) fn workflow_payload(workflow: &Workflow) -> Value {
    // EXT-02: workflow events are secret-scrubbed like snapshots
    // (the definition may carry secret-looking tool args).
    sanitize_config_value(&scrub_workflow_value(&json!({
        "id": workflow.id,
        "workflow_id": workflow.id,
        "project_id": workflow.project_id,
        "name": workflow.name,
        "description": workflow.description,
        "definition": workflow.definition,
        "version": workflow.version,
        "status": workflow.status,
    })))
}

pub(crate) fn run_payload(run: &WorkflowRun, extra: &Value) -> Value {
    let mut payload = json!({
        "id": run.id,
        "workflow_run_id": run.id,
        "workflow_id": run.workflow_id,
        "task_id": run.task_id,
        "status": run.status,
        "checkpoint": run.checkpoint,
        "error": run.error,
    });
    if let (Some(object), Some(extra_object)) = (payload.as_object_mut(), extra.as_object()) {
        for (key, value) in extra_object {
            object.insert(key.clone(), scrub_workflow_value(value));
        }
    }
    scrub_workflow_value(&payload)
}

pub(crate) async fn lock_workflow(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<Workflow, WorkflowServiceError> {
    let row: Option<WorkflowRow> = sqlx::query_as(&format!(
        "SELECT {WORKFLOW_COLUMNS} FROM workflows WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    row.map(WorkflowRow::into_domain)
        .ok_or(WorkflowServiceError::NotFound(id))
}

pub(crate) async fn lock_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<WorkflowRun, WorkflowServiceError> {
    let row: Option<WorkflowRunRow> = sqlx::query_as(&format!(
        "SELECT {RUN_COLUMNS} FROM workflow_runs WHERE id = $1 FOR UPDATE"
    ))
    .bind(id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    row.map(WorkflowRunRow::into_domain)
        .ok_or(WorkflowServiceError::RunNotFound(id))
}

pub(crate) async fn fetch_run(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    id: Uuid,
) -> Result<WorkflowRun, WorkflowServiceError> {
    let row: WorkflowRunRow = sqlx::query_as(&format!(
        "SELECT {RUN_COLUMNS} FROM workflow_runs WHERE id = $1"
    ))
    .bind(id)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(row.into_domain())
}

async fn insert_run_row(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    run_id: Uuid,
    workflow_id: Uuid,
    task_id: Option<Uuid>,
) -> Result<(), WorkflowServiceError> {
    sqlx::query(
        "INSERT INTO workflow_runs (id, workflow_id, task_id, status, checkpoint) \
         VALUES ($1, $2, $3, 'pending', $4)",
    )
    .bind(run_id)
    .bind(workflow_id)
    .bind(task_id)
    .bind(initial_checkpoint())
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(())
}

/// Append one event inside the caller's transaction; the caller
/// publishes the returned envelope only after commit.
pub(crate) async fn append_raw_event(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    event_type: &str,
    aggregate_type: &str,
    aggregate_id: Uuid,
    payload: Value,
) -> Result<AppendedEvent, WorkflowServiceError> {
    let payload = scrub_workflow_value(&payload);
    let event_id = Uuid::now_v7();
    let row = sqlx::query_as::<_, (i64, DateTime<Utc>)>(
        "INSERT INTO events (id, type, aggregate_type, aggregate_id, payload) \
         VALUES ($1, $2, $3, $4, $5) RETURNING seq, created_at",
    )
    .bind(event_id)
    .bind(event_type)
    .bind(aggregate_type)
    .bind(aggregate_id)
    .bind(&payload)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_err)?;
    Ok(AppendedEvent {
        envelope: EventEnvelope {
            id: event_id,
            seq: row.0,
            r#type: event_type.to_owned(),
            occurred_at: row.1,
            aggregate: AggregateRef {
                r#type: aggregate_type.to_owned(),
                id: aggregate_id,
            },
            data: payload,
        },
    })
}

/// Parent/child task transition inside the caller's transaction,
/// mirroring `PgTaskRepository` event payloads and version/started/
/// ended semantics. Lenient: returns no events (no write) when the
/// task is missing or not in `allowed_from`. Returns every appended
/// envelope (`task.status_changed` plus the terminal event when
/// applicable) for the caller to publish after commit.
pub(crate) async fn transition_task_in_tx(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: Uuid,
    to: &str,
    detail: &Value,
    now: DateTime<Utc>,
    allowed_from: &[&str],
) -> Result<Vec<AppendedEvent>, WorkflowServiceError> {
    #[derive(sqlx::FromRow)]
    struct TaskRowLite {
        status: String,
        version: i32,
        agent_id: Uuid,
        project_id: Option<Uuid>,
        started_at: Option<DateTime<Utc>>,
        ended_at: Option<DateTime<Utc>>,
        error: Option<Value>,
    }
    let row: Option<TaskRowLite> = sqlx::query_as(
        "SELECT status, version, agent_id, project_id, started_at, ended_at, error \
             FROM tasks WHERE id = $1 FOR UPDATE",
    )
    .bind(task_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    let Some(TaskRowLite {
        status: from,
        version,
        agent_id,
        project_id,
        started_at,
        ended_at: _ended_at,
        error,
    }) = row
    else {
        return Ok(Vec::new());
    };
    if !allowed_from.contains(&from.as_str()) {
        return Ok(Vec::new());
    }
    let new_version = version + 1;
    let mut started = started_at;
    let mut ended: Option<DateTime<Utc>> = None;
    let mut new_error = error;
    match to {
        "RUNNING" => {
            if started.is_none() {
                started = Some(now);
            }
        }
        "COMPLETED" => {
            ended = Some(now);
            new_error = None;
        }
        "FAILED" => {
            ended = Some(now);
            new_error = Some(
                detail
                    .get("error")
                    .cloned()
                    .unwrap_or_else(|| json!({"code": "task_failed", "message": "task failed"})),
            );
        }
        "CANCELLED" | "EXPIRED" => {
            ended = Some(now);
        }
        _ => {}
    }
    sqlx::query(
        "UPDATE tasks SET status = $2, version = $3, started_at = $4, ended_at = $5, error = $6 \
         WHERE id = $1",
    )
    .bind(task_id)
    .bind(to)
    .bind(new_version)
    .bind(started)
    .bind(ended)
    .bind(&new_error)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;

    let payload = json!({
        "id": task_id,
        "task_id": task_id,
        "from": from,
        "to": to,
        "version": new_version,
        "detail": scrub_workflow_value(detail),
        "agent_id": agent_id,
        "project_id": project_id,
    });
    let mut events =
        vec![append_raw_event(tx, "task.status_changed", "task", task_id, payload.clone()).await?];
    match to {
        "COMPLETED" => {
            events.push(append_raw_event(tx, "task.completed", "task", task_id, payload).await?);
        }
        "FAILED" => {
            events.push(append_raw_event(tx, "task.failed", "task", task_id, payload).await?);
        }
        _ => {}
    }
    Ok(events)
}

/// Reset a `FAILED` parent task to `WAITING_DEPENDENCY` for a
/// workflow retry. This intentionally bypasses the task state
/// machine's `FAILED -> READY` arrow: `READY` would make the parent
/// claimable by the normal worker, which must never happen. The
/// transition is still version-incrementing and event-logged.
pub(crate) async fn reset_task_to_waiting_dependency(
    tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    task_id: Uuid,
    detail: &Value,
    _now: DateTime<Utc>,
) -> Result<Option<AppendedEvent>, WorkflowServiceError> {
    let row: Option<(String, i32, Uuid, Option<Uuid>)> = sqlx::query_as(
        "SELECT status, version, agent_id, project_id FROM tasks WHERE id = $1 FOR UPDATE",
    )
    .bind(task_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_err)?;
    let Some((from, version, agent_id, project_id)) = row else {
        return Ok(None);
    };
    if from != "FAILED" {
        return Ok(None);
    }
    let new_version = version + 1;
    sqlx::query(
        "UPDATE tasks SET status = 'WAITING_DEPENDENCY', version = $2, \
         ended_at = NULL, error = NULL WHERE id = $1",
    )
    .bind(task_id)
    .bind(new_version)
    .execute(&mut **tx)
    .await
    .map_err(db_err)?;
    let payload = json!({
        "id": task_id,
        "task_id": task_id,
        "from": from,
        "to": "WAITING_DEPENDENCY",
        "version": new_version,
        "detail": scrub_workflow_value(detail),
        "agent_id": agent_id,
        "project_id": project_id,
    });
    Ok(Some(
        append_raw_event(tx, "task.status_changed", "task", task_id, payload).await?,
    ))
}

fn map_restore_error(error: WorkflowServiceError) -> ConfigRepoError {
    match error {
        WorkflowServiceError::Validation { field, message } => {
            ConfigRepoError::Validation { field, message }
        }
        WorkflowServiceError::NotFound(_) | WorkflowServiceError::RunNotFound(_) => {
            ConfigRepoError::NotFound
        }
        WorkflowServiceError::VersionConflict { expected, current } => {
            ConfigRepoError::VersionConflict { expected, current }
        }
        WorkflowServiceError::InvalidTransition { from, to } => ConfigRepoError::Validation {
            field: "status".to_owned(),
            message: format!("invalid transition: {from} -> {to}"),
        },
        WorkflowServiceError::Database(message) => ConfigRepoError::Database(message),
    }
}

fn restore_validation(field: &str, message: impl Into<String>) -> WorkflowServiceError {
    validation(field, message)
}

/// EXT-02 workflow rollback: apply a stored snapshot atomically
/// (row lock + expected-version check + definition validation with
/// the same DB tool policy as create/update + version bump +
/// config append).
#[async_trait]
impl WorkflowConfigRestore for PgWorkflowRepository {
    async fn restore_workflow(
        &self,
        id: Uuid,
        target_version: i32,
        snapshot: &Value,
        expected_version: i32,
        actor: &str,
    ) -> Result<ConfigVersion, ConfigRepoError> {
        let run = async {
            let snapshot = sanitize_config_value(snapshot);
            let mut tx = self.pool.begin().await.map_err(db_err)?;
            let current = lock_workflow(&mut tx, id).await?;
            if current.version != expected_version {
                return Err(WorkflowServiceError::VersionConflict {
                    expected: expected_version,
                    current: current.version,
                });
            }
            let name_raw = snapshot
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    restore_validation("snapshot", "snapshot is missing a string 'name'")
                })?;
            let name = check_name(name_raw)?;
            let description = match snapshot.get("description") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => normalize_description(Some(text.clone()))?,
                Some(_) => {
                    return Err(restore_validation(
                        "snapshot",
                        "snapshot 'description' must be a string or null",
                    ));
                }
            };
            let definition = match snapshot.get("definition") {
                Some(value) if !value.is_null() => scrub_workflow_value(value),
                _ => {
                    return Err(restore_validation(
                        "snapshot",
                        "snapshot is missing 'definition'",
                    ));
                }
            };
            self.validate_definition_db(&definition).await?;
            let status = match snapshot.get("status").and_then(Value::as_str) {
                Some(raw) => {
                    let status = raw.trim().to_ascii_lowercase();
                    if status != "active" && status != "disabled" {
                        return Err(restore_validation(
                            "status",
                            format!("unknown workflow status '{raw}' (active|disabled)"),
                        ));
                    }
                    status
                }
                None => {
                    return Err(restore_validation(
                        "snapshot",
                        "snapshot is missing a string 'status'",
                    ));
                }
            };
            let project_id = match snapshot.get("project_id") {
                None | Some(Value::Null) => None,
                Some(Value::String(text)) => {
                    let project_id = Uuid::parse_str(text.trim()).map_err(|_| {
                        restore_validation("project_id", format!("invalid project_id '{text}'"))
                    })?;
                    let exists: Option<Uuid> =
                        sqlx::query_scalar("SELECT id FROM projects WHERE id = $1")
                            .bind(project_id)
                            .fetch_optional(&mut *tx)
                            .await
                            .map_err(db_err)?;
                    if exists.is_none() {
                        return Err(restore_validation(
                            "project_id",
                            format!("project {project_id} does not exist"),
                        ));
                    }
                    Some(project_id)
                }
                Some(_) => {
                    return Err(restore_validation(
                        "snapshot",
                        "snapshot 'project_id' must be a string or null",
                    ));
                }
            };

            let now = Utc::now();
            let row: WorkflowRow = sqlx::query_as(&format!(
                "UPDATE workflows SET project_id = $2, name = $3, description = $4, \
                 definition = $5, status = $6, version = version + 1, updated_at = $7 \
                 WHERE id = $1 RETURNING {WORKFLOW_COLUMNS}"
            ))
            .bind(id)
            .bind(project_id)
            .bind(&name)
            .bind(description.as_deref())
            .bind(&definition)
            .bind(&status)
            .bind(now)
            .fetch_one(&mut *tx)
            .await
            .map_err(db_err)?;
            let workflow = row.into_domain();
            let applied = workflow_snapshot(&workflow);
            let (row_id, created_at) =
                insert_config_version_row(&mut tx, id, workflow.version, &applied, actor).await?;

            let appended = vec![
                append_raw_event(
                    &mut tx,
                    "workflow.updated",
                    "workflow",
                    id,
                    workflow_payload(&workflow),
                )
                .await?,
                append_raw_event(
                    &mut tx,
                    "config.rollback",
                    "workflow",
                    id,
                    json!({
                        "entity_type": "workflow",
                        "entity_id": id.to_string(),
                        "version": workflow.version,
                        "restored_from": target_version,
                        "actor": actor,
                    }),
                )
                .await?,
                append_raw_event(
                    &mut tx,
                    "config.versioned",
                    "workflow",
                    id,
                    versioned_payload(id, workflow.version, actor),
                )
                .await?,
            ];
            tx.commit().await.map_err(db_err)?;
            self.publish(appended);
            Ok(ConfigVersion {
                id: row_id,
                entity_type: "workflow".to_owned(),
                entity_id: id.to_string(),
                version: workflow.version,
                snapshot: applied,
                actor: actor.to_owned(),
                created_at,
            })
        };
        run.await.map_err(map_restore_error)
    }
}
