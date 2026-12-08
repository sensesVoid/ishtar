//! AUT-03 sequential DAG executor over [`PgWorkflowRepository`].
//!
//! Semantics (deterministic, single local worker):
//!
//! - Steps run one at a time in stable topological order; there is
//!   no parallelism. After every completed step the checkpoint
//!   (`{completed, outputs, waiting, failed_step?}`) and the
//!   `workflow.step_completed` event commit in one transaction, so
//!   a restarted worker resumes from the checkpoint and never
//!   re-runs a completed step. Per-run execution is serialized by a
//!   Postgres session advisory lock (`pg_try_advisory_lock` on a
//!   dedicated pooled connection), so concurrent claimants /
//!   reconcilers can never execute the same run twice.
//! - `agent` steps create (or reconcile) a child task with stable
//!   idempotency key `workflow:<run_id>:<step_id>` (`:N` for retry
//!   attempt N) and `parent_task_id` = the run's parent task. The
//!   executor pass returns `running` while the child is
//!   non-terminal; the worker's reconcile loop re-enters cheaply.
//!   Completed children contribute `{task_id, artifact_id?,
//!   artifact_ids, summary}` gathered from their `artifact.create`
//!   tool calls / completion event. A failed child fails the run
//!   (checkpoint `failed_step`); an explicit retry creates the next
//!   attempt key and clears `failed_step` — completed steps and
//!   earlier attempts are never re-run or duplicated.
//! - `tool` steps dispatch only registered, instance-enabled,
//!   agent-assigned, `Risk::Low`, non-approval-gated tools with
//!   canonical scrubbed args and `approval_granted = false` always.
//!   No pre-approval is consumed or fabricated; higher-risk or
//!   banned tools (`memory.remember`, `filesystem.write`,
//!   `shell.exec`, external/permission/install keys) are rejected.
//! - `condition` steps evaluate the restricted DSL (`equals` exact
//!   JSON equality, `contains` string/array membership, `exists`
//!   present-and-non-null) over prior outputs. A false condition
//!   completes with `{passed: false, result: false, reason}` and
//!   does not fail or skip anything else (the DAG has no branch
//!   edges); this is the documented false-condition semantics.
//! - `approval` steps create an exact-payload approvals row
//!   (`workflow.approval`, scrubbed payload + `payload_hash`,
//!   `execution_id = NULL`, `target = None`, channel `workflow`,
//!   expires `min(parent deadline, now + 15m)`), park the run in
//!   `waiting_approval` with checkpoint `waiting = {step,
//!   approval_id}` and the parent task `WAITING_APPROVAL`.
//!   Reconciliation reads the approval's DB status: approved
//!   completes the step (`approve_once` only — there is no
//!   auto-approve and no `approve_always`), rejected fails
//!   `approval_denied`, expired fails `approval_expired` (including
//!   the API-restart F1 case where the parent task was failed
//!   `approval_expired` underneath a still-waiting run), and a
//!   cancelled parent cancels the run `approval_cancelled`.
//! - `artifact` steps link already-created artifacts from their
//!   source step's output; they never invent bytes and never write
//!   an `artifact_links` row (there is none).
//! - `notify` steps append one durable event (default
//!   `workflow.notified`) in the same transaction as their
//!   checkpoint — no external messages.
//! - Any step failure stops the run: status `failed`, safe
//!   `{code, message}` error, `failed_step` checkpointed, parent
//!   task `FAILED` with the same error. Retry (`failed` only)
//!   resumes at the failed step.

use chrono::{DateTime, Duration as ChronoDuration, Utc};
use ishtar_core::permission::{payload_hash, required_approval};
use ishtar_core::ports::{ApprovalStatus, NewApproval, Risk, ToolContext};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::workflow::{
    ParsedWorkflowDefinition, Workflow, WorkflowRun, WorkflowServiceError, WorkflowStep,
    banned_tool_key, checkpoint_completed, checkpoint_failed_step, checkpoint_outputs,
    checkpoint_waiting, evaluate_condition, parse_condition, scrub_workflow_value,
    topological_indices,
};
use crate::workflow_service::{
    PgWorkflowRepository, append_raw_event, fetch_run, lock_run, run_payload, transition_task_in_tx,
};

const NONTERMINAL_TASK_STATUSES: [&str; 7] = [
    "CREATED",
    "PLANNING",
    "READY",
    "RUNNING",
    "WAITING_APPROVAL",
    "WAITING_DEPENDENCY",
    "VALIDATING",
];

enum StepOutcome {
    Completed(Value, Option<(String, Value)>),
    WaitingAgent,
    WaitingApproval(Uuid),
    Failed(String, String),
}

fn failed(code: &str, message: impl Into<String>) -> StepOutcome {
    StepOutcome::Failed(code.to_owned(), message.into())
}

fn db_err(error: sqlx::Error) -> WorkflowServiceError {
    WorkflowServiceError::Database(error.to_string())
}

fn advisory_key(run_id: Uuid) -> i64 {
    let bytes = run_id.as_bytes();
    let mut raw = [0u8; 8];
    raw.copy_from_slice(&bytes[..8]);
    i64::from_be_bytes(raw)
}

fn bound_message(message: &str) -> String {
    let scrubbed = scrub_workflow_value(&json!({"m": message}));
    let text = scrubbed
        .get("m")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .to_owned();
    text.chars().take(500).collect()
}

impl PgWorkflowRepository {
    /// Claim the oldest `pending` run (`FOR UPDATE SKIP LOCKED`,
    /// `pending -> running` in the claim transaction). Returns
    /// `None` when nothing is pending. `running`/`waiting_approval`
    /// runs are driven by [`Self::reconcile_runs`].
    pub async fn claim_next_run(
        &self,
        now: DateTime<Utc>,
    ) -> Result<Option<WorkflowRun>, WorkflowServiceError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let run_id: Option<Uuid> = sqlx::query_scalar(
            "SELECT id FROM workflow_runs WHERE status = 'pending' \
             ORDER BY id ASC FOR UPDATE SKIP LOCKED LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_err)?;
        let Some(run_id) = run_id else {
            tx.rollback().await.map_err(db_err)?;
            return Ok(None);
        };
        sqlx::query(
            "UPDATE workflow_runs SET status = 'running', started_at = COALESCE(started_at, $2) \
             WHERE id = $1 AND status = 'pending'",
        )
        .bind(run_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let run = fetch_run(&mut tx, run_id).await?;
        let appended = vec![
            append_raw_event(
                &mut tx,
                "workflow.run_started",
                "workflow_run",
                run.id,
                run_payload(&run, &json!({})),
            )
            .await?,
        ];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(Some(run))
    }

    /// One executor pass over a run. Serialized per run by an
    /// advisory lock: a concurrent caller that loses the lock
    /// returns the current run unchanged. Returns when the run
    /// reaches a terminal state, parks on an approval, or waits
    /// for a non-terminal agent child.
    pub async fn execute_run(
        &self,
        run_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let Some(current) = self.get_run(run_id).await? else {
            return Err(WorkflowServiceError::RunNotFound(run_id));
        };
        if matches!(
            current.status.as_str(),
            "succeeded" | "failed" | "cancelled"
        ) {
            return Ok(current);
        }
        let mut conn = self.pool.acquire().await.map_err(db_err)?;
        let key = advisory_key(run_id);
        let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
            .bind(key)
            .fetch_one(&mut *conn)
            .await
            .map_err(db_err)?;
        if !acquired {
            return Ok(current);
        }
        let result = self.execute_run_locked(run_id, now).await;
        let unlock: Result<bool, sqlx::Error> = sqlx::query_scalar("SELECT pg_advisory_unlock($1)")
            .bind(key)
            .fetch_one(&mut *conn)
            .await;
        if let Err(error) = unlock {
            tracing::warn!(run_id = %run_id, error = %error, "workflow advisory unlock failed");
        }
        result
    }

    /// Drive every `running`/`waiting_approval` run one pass
    /// (approval reconciliation + agent-wait re-checks + restart
    /// recovery). Returns how many runs changed state/checkpoint.
    pub async fn reconcile_runs(
        &self,
        now: DateTime<Utc>,
        limit: i64,
    ) -> Result<usize, WorkflowServiceError> {
        let limit = limit.clamp(1, 100);
        let ids: Vec<Uuid> = sqlx::query_scalar(
            "SELECT id FROM workflow_runs \
             WHERE status IN ('running', 'waiting_approval') \
             ORDER BY id ASC LIMIT $1",
        )
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        let mut changed = 0usize;
        for run_id in ids {
            let before = self.get_run(run_id).await?;
            let Some(before) = before else { continue };
            let after = self.execute_run(run_id, now).await?;
            if after.status != before.status || after.checkpoint != before.checkpoint {
                changed += 1;
            }
        }
        Ok(changed)
    }

    async fn execute_run_locked(
        &self,
        run_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let mut run = self
            .get_run(run_id)
            .await?
            .ok_or(WorkflowServiceError::RunNotFound(run_id))?;
        if matches!(run.status.as_str(), "succeeded" | "failed" | "cancelled") {
            return Ok(run);
        }
        let workflow = self
            .get(run.workflow_id)
            .await?
            .ok_or_else(|| WorkflowServiceError::Database("workflow missing for run".into()))?;

        let parsed = match crate::workflow::validate_workflow_definition(&workflow.definition) {
            Ok(parsed) => parsed,
            Err(error) => {
                let message = bound_message(&error.to_string());
                return self
                    .fail_run(run_id, "", "invalid_definition", &message, now)
                    .await;
            }
        };

        // Pending -> running (also covers execute-without-claim).
        if run.status == "pending" {
            run = self.start_run(run_id, now).await?;
        }
        // Parent WAITING_DEPENDENCY -> RUNNING (lenient).
        self.ensure_parent_running(&run, now).await?;

        let mut completed = checkpoint_completed(&run.checkpoint);
        let mut outputs = checkpoint_outputs(&run.checkpoint);
        let mut failed_step = checkpoint_failed_step(&run.checkpoint);

        // Waiting-approval reconciliation runs before the step loop.
        if let Some((waiting_step, approval_id)) = checkpoint_waiting(&run.checkpoint) {
            match self
                .reconcile_waiting_approval(&run, &workflow, &waiting_step, approval_id, now)
                .await?
            {
                WaitingResolution::StillWaiting => {
                    return self
                        .get_run(run_id)
                        .await?
                        .ok_or(WorkflowServiceError::RunNotFound(run_id));
                }
                WaitingResolution::StepCompleted(output) => {
                    run = self
                        .complete_step(
                            run_id,
                            &waiting_step,
                            output,
                            now,
                            CompleteOpts {
                                clear_waiting: true,
                                resume_parent: true,
                                ..CompleteOpts::default()
                            },
                        )
                        .await?;
                    completed = checkpoint_completed(&run.checkpoint);
                    outputs = checkpoint_outputs(&run.checkpoint);
                    failed_step = checkpoint_failed_step(&run.checkpoint);
                }
                WaitingResolution::RunFinished(finished) => return Ok(finished),
            }
        }

        // Parent cancelled/failed underneath a running run (e.g.
        // the parent task was cancelled through /tasks).
        if let Some(parent_status) = self.parent_status(&run).await? {
            match parent_status.as_str() {
                "CANCELLED" => return self.cancel_run(run_id, now).await,
                "FAILED" | "EXPIRED" => {
                    let parent_error: Option<Value> = match run.task_id {
                        Some(parent) => sqlx::query_scalar::<_, Option<Value>>(
                            "SELECT error FROM tasks WHERE id = $1",
                        )
                        .bind(parent)
                        .fetch_optional(&self.pool)
                        .await
                        .map_err(db_err)?
                        .flatten(),
                        None => None,
                    };
                    let parent_code = parent_error
                        .as_ref()
                        .and_then(|error| error.get("code"))
                        .and_then(Value::as_str);
                    let (failed_step, error_code, message) =
                        if parent_code == Some("worker_restarted") {
                            let inferred = checkpoint_failed_step(&run.checkpoint).or_else(|| {
                                topological_indices(&parsed.steps)
                                    .into_iter()
                                    .find(|index| !completed.contains(&parsed.steps[*index].id))
                                    .map(|index| parsed.steps[index].id.clone())
                            });
                            (
                                inferred.unwrap_or_default(),
                                "worker_restarted",
                                "worker restarted before step completed",
                            )
                        } else {
                            (
                                String::new(),
                                "parent_task_failed",
                                "parent workflow task is no longer running",
                            )
                        };
                    return self
                        .fail_run(run_id, &failed_step, error_code, message, now)
                        .await;
                }
                _ => {}
            }
        }

        for index in topological_indices(&parsed.steps) {
            let step = &parsed.steps[index];
            if completed.contains(&step.id) {
                continue;
            }
            // External cancellation (API cancel) wins between steps.
            let fresh = self.get_run(run_id).await?.unwrap_or(run.clone());
            if matches!(fresh.status.as_str(), "succeeded" | "failed" | "cancelled") {
                return Ok(fresh);
            }
            run = fresh;

            let outcome = self
                .dispatch_step(
                    step,
                    &parsed,
                    &workflow,
                    &run,
                    &outputs,
                    failed_step.as_deref(),
                    now,
                )
                .await?;
            match outcome {
                StepOutcome::Completed(output, extra_event) => {
                    run = self
                        .complete_step(
                            run_id,
                            &step.id,
                            output,
                            now,
                            CompleteOpts {
                                extra_event,
                                ..CompleteOpts::default()
                            },
                        )
                        .await?;
                    completed = checkpoint_completed(&run.checkpoint);
                    outputs = checkpoint_outputs(&run.checkpoint);
                    failed_step = checkpoint_failed_step(&run.checkpoint);
                }
                StepOutcome::WaitingAgent => {
                    return self
                        .get_run(run_id)
                        .await?
                        .ok_or(WorkflowServiceError::RunNotFound(run_id));
                }
                StepOutcome::WaitingApproval(approval_id) => {
                    return self.begin_waiting(run_id, &step.id, approval_id, now).await;
                }
                StepOutcome::Failed(code, message) => {
                    return self.fail_run(run_id, &step.id, &code, &message, now).await;
                }
            }
        }

        self.succeed_run(run_id, &outputs, now).await
    }

    async fn start_run(
        &self,
        run_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_run(&mut tx, run_id).await?;
        if current.status != "pending" {
            tx.rollback().await.map_err(db_err)?;
            return Ok(current);
        }
        sqlx::query(
            "UPDATE workflow_runs SET status = 'running', started_at = COALESCE(started_at, $2) \
             WHERE id = $1",
        )
        .bind(run_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let run = fetch_run(&mut tx, run_id).await?;
        let appended = vec![
            append_raw_event(
                &mut tx,
                "workflow.run_started",
                "workflow_run",
                run.id,
                run_payload(&run, &json!({})),
            )
            .await?,
        ];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
    }

    async fn ensure_parent_running(
        &self,
        run: &WorkflowRun,
        now: DateTime<Utc>,
    ) -> Result<(), WorkflowServiceError> {
        let Some(parent) = run.task_id else {
            return Ok(());
        };
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let events = transition_task_in_tx(
            &mut tx,
            parent,
            "RUNNING",
            &json!({"workflow_run_id": run.id}),
            now,
            &["WAITING_DEPENDENCY"],
        )
        .await?;
        tx.commit().await.map_err(db_err)?;
        self.publish(events);
        Ok(())
    }

    async fn parent_status(
        &self,
        run: &WorkflowRun,
    ) -> Result<Option<String>, WorkflowServiceError> {
        let Some(parent) = run.task_id else {
            return Ok(None);
        };
        let status: Option<String> = sqlx::query_scalar("SELECT status FROM tasks WHERE id = $1")
            .bind(parent)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(status)
    }

    async fn parent_agent(&self, run: &WorkflowRun) -> Result<Option<Uuid>, WorkflowServiceError> {
        let Some(parent) = run.task_id else {
            return Ok(None);
        };
        let agent: Option<Uuid> = sqlx::query_scalar("SELECT agent_id FROM tasks WHERE id = $1")
            .bind(parent)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(agent)
    }

    // ---------------- step dispatch ----------------

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_step(
        &self,
        step: &WorkflowStep,
        parsed: &ParsedWorkflowDefinition,
        workflow: &Workflow,
        run: &WorkflowRun,
        outputs: &Map<String, Value>,
        failed_step: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, WorkflowServiceError> {
        match step.step_type.as_str() {
            "agent" => {
                self.dispatch_agent(step, workflow, run, outputs, failed_step)
                    .await
            }
            "tool" => self.dispatch_tool(step, parsed, workflow, run).await,
            "condition" => Ok(self.dispatch_condition(step, outputs)),
            "approval" => {
                self.dispatch_approval(step, workflow, run, failed_step, now)
                    .await
            }
            "artifact" => self.dispatch_artifact(step, outputs).await,
            "notify" => Ok(self.dispatch_notify(step, workflow, run)),
            _ => Ok(failed(
                "unknown_step_type",
                format!("unknown step type '{}'", step.step_type),
            )),
        }
    }

    async fn dispatch_agent(
        &self,
        step: &WorkflowStep,
        workflow: &Workflow,
        run: &WorkflowRun,
        outputs: &Map<String, Value>,
        failed_step: Option<&str>,
    ) -> Result<StepOutcome, WorkflowServiceError> {
        let Some(agent_id) = step.agent_id() else {
            return Ok(failed("invalid_step", "agent step requires agent_id"));
        };
        let Some(objective) = step.objective() else {
            return Ok(failed("invalid_step", "agent step requires objective"));
        };
        let base_key = format!("workflow:{}:{}", run.id, step.id);

        // Existing attempts, oldest first.
        let mut attempts: Vec<(i32, Uuid, String, Option<Value>)> = Vec::new();
        let mut attempt: i32 = 1;
        loop {
            let key = if attempt == 1 {
                base_key.clone()
            } else {
                format!("{base_key}:{attempt}")
            };
            let found: Option<(Uuid, String, Option<Value>)> =
                sqlx::query_as("SELECT id, status, error FROM tasks WHERE idempotency_key = $1")
                    .bind(&key)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(db_err)?;
            match found {
                Some((id, status, error)) => {
                    attempts.push((attempt, id, status, error));
                    attempt += 1;
                    if attempt > 100 {
                        break;
                    }
                }
                None => break,
            }
        }

        if let Some((_, child_id, status, child_error)) = attempts.last().cloned() {
            match status.as_str() {
                "COMPLETED" => {
                    let output = self.agent_completion_output(child_id).await?;
                    return Ok(StepOutcome::Completed(output, None));
                }
                s if NONTERMINAL_TASK_STATUSES.contains(&s) => {
                    return Ok(StepOutcome::WaitingAgent);
                }
                "FAILED" | "EXPIRED" | "CANCELLED" => {
                    let retrying = failed_step == Some(step.id.as_str());
                    if !retrying {
                        let child_code = child_error
                            .as_ref()
                            .and_then(|error| error.get("code"))
                            .and_then(Value::as_str);
                        let code = if status == "FAILED" && child_code == Some("worker_restarted") {
                            "worker_restarted"
                        } else {
                            match status.as_str() {
                                "FAILED" => "child_task_failed",
                                "EXPIRED" => "child_task_expired",
                                _ => "child_task_cancelled",
                            }
                        };
                        return Ok(failed(code, "agent child task did not complete"));
                    }
                    // Explicit retry: create the next attempt and
                    // clear failed_step in the checkpoint.
                    if !self.agent_exists(agent_id).await? {
                        return Ok(failed("agent_not_found", "agent does not exist"));
                    }
                    let next_attempt = attempts.len() as i32 + 1;
                    self.create_agent_child(
                        step,
                        workflow,
                        run,
                        outputs,
                        agent_id,
                        &objective,
                        next_attempt,
                    )
                    .await?;
                    self.clear_failed_step(run.id, &step.id).await?;
                    return Ok(StepOutcome::WaitingAgent);
                }
                other => {
                    return Ok(failed(
                        "child_task_unknown_status",
                        format!("agent child task has unknown status '{other}'"),
                    ));
                }
            }
        }

        if !self.agent_exists(agent_id).await? {
            return Ok(failed("agent_not_found", "agent does not exist"));
        }
        self.create_agent_child(step, workflow, run, outputs, agent_id, &objective, 1)
            .await?;
        Ok(StepOutcome::WaitingAgent)
    }

    async fn agent_exists(&self, agent_id: Uuid) -> Result<bool, WorkflowServiceError> {
        let found: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        Ok(found.is_some())
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_agent_child(
        &self,
        step: &WorkflowStep,
        workflow: &Workflow,
        run: &WorkflowRun,
        outputs: &Map<String, Value>,
        agent_id: Uuid,
        objective: &str,
        attempt: i32,
    ) -> Result<Uuid, WorkflowServiceError> {
        let agent_exists: Option<Uuid> = sqlx::query_scalar("SELECT id FROM agents WHERE id = $1")
            .bind(agent_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
        if agent_exists.is_none() {
            return Err(WorkflowServiceError::Database(
                "agent not found for workflow step".to_owned(),
            ));
        }
        let full_objective = if outputs.is_empty() {
            objective.to_owned()
        } else {
            let context = scrub_workflow_value(&Value::Object(outputs.clone()));
            format!("{objective}\n\nPrior workflow step outputs:\n{context}")
        };
        let full_objective: String = full_objective.chars().take(8000).collect();
        let success_criteria = step
            .raw
            .get("success_criteria")
            .map(scrub_workflow_value)
            .unwrap_or_else(|| json!({}));
        let budget = step
            .raw
            .get("budget")
            .map(scrub_workflow_value)
            .unwrap_or_else(|| json!({}));
        let key = if attempt == 1 {
            format!("workflow:{}:{}", run.id, step.id)
        } else {
            format!("workflow:{}:{}:{}", run.id, step.id, attempt)
        };
        let child_id = Uuid::now_v7();
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let inserted = sqlx::query(
            "INSERT INTO tasks (id, project_id, agent_id, parent_task_id, objective, \
             success_criteria, plan, status, priority, budget, usage, version, idempotency_key) \
             VALUES ($1, $2, $3, $4, $5, $6, NULL, 'CREATED', 0, $7, '{}'::jsonb, 1, $8) \
             ON CONFLICT (idempotency_key) DO NOTHING",
        )
        .bind(child_id)
        .bind(workflow.project_id)
        .bind(agent_id)
        .bind(run.task_id)
        .bind(&full_objective)
        .bind(&success_criteria)
        .bind(&budget)
        .bind(&key)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        if inserted.rows_affected() == 0 {
            // Lost a create race: the existing child wins.
            tx.rollback().await.map_err(db_err)?;
            let existing: Option<Uuid> =
                sqlx::query_scalar("SELECT id FROM tasks WHERE idempotency_key = $1")
                    .bind(&key)
                    .fetch_optional(&self.pool)
                    .await
                    .map_err(db_err)?;
            return existing.ok_or_else(|| {
                WorkflowServiceError::Database("agent child creation conflict".to_owned())
            });
        }
        let appended = vec![
            append_raw_event(
                &mut tx,
                "task.created",
                "task",
                child_id,
                json!({
                    "id": child_id,
                    "task_id": child_id,
                    "from": Value::Null,
                    "to": "CREATED",
                    "version": 1,
                    "detail": {
                        "workflow_run_id": run.id,
                        "workflow_id": workflow.id,
                        "step_id": step.id,
                    },
                    "agent_id": agent_id,
                    "project_id": workflow.project_id,
                }),
            )
            .await?,
        ];
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(child_id)
    }

    async fn clear_failed_step(
        &self,
        run_id: Uuid,
        step_id: &str,
    ) -> Result<(), WorkflowServiceError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_run(&mut tx, run_id).await?;
        let mut checkpoint = current.checkpoint.clone();
        if let Some(object) = checkpoint.as_object_mut()
            && object.get("failed_step").and_then(Value::as_str) == Some(step_id)
        {
            object.remove("failed_step");
        }
        sqlx::query("UPDATE workflow_runs SET checkpoint = $2 WHERE id = $1")
            .bind(run_id)
            .bind(&checkpoint)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        tx.commit().await.map_err(db_err)?;
        Ok(())
    }

    async fn agent_completion_output(&self, child_id: Uuid) -> Result<Value, WorkflowServiceError> {
        let mut artifact_ids: Vec<Uuid> = Vec::new();
        fn push_id(ids: &mut Vec<Uuid>, raw: Option<String>) {
            if let Some(raw) = raw
                && let Ok(id) = Uuid::parse_str(raw.trim())
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
        let results: Vec<Option<Value>> = sqlx::query_scalar(
            "SELECT tc.result FROM tool_calls tc \
             JOIN executions e ON e.id = tc.execution_id \
             WHERE e.task_id = $1 AND tc.tool_key = 'artifact.create' \
               AND tc.status = 'succeeded' \
             ORDER BY tc.started_at ASC, tc.id ASC",
        )
        .bind(child_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_err)?;
        for result in results {
            let Some(result) = result else { continue };
            push_id(
                &mut artifact_ids,
                result
                    .get("artifact_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
            );
            if let Some(inner) = result.as_str()
                && let Ok(parsed) = serde_json::from_str::<Value>(inner)
            {
                push_id(
                    &mut artifact_ids,
                    parsed
                        .get("artifact_id")
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                );
            }
        }
        if artifact_ids.is_empty() {
            let payload: Option<Value> = sqlx::query_scalar(
                "SELECT payload FROM events WHERE aggregate_type = 'task' \
                 AND aggregate_id = $1 AND type = 'task.completed' \
                 ORDER BY seq DESC LIMIT 1",
            )
            .bind(child_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
            if let Some(ids) = payload
                .as_ref()
                .and_then(|p| p.get("detail"))
                .and_then(|d| d.get("artifact_ids"))
                .and_then(Value::as_array)
            {
                for item in ids {
                    push_id(&mut artifact_ids, item.as_str().map(str::to_owned));
                }
            }
        }
        let summary: String = sqlx::query_scalar::<_, Value>(
            "SELECT payload FROM events WHERE type = 'execution.completed' \
             AND aggregate_id IN (SELECT id FROM executions WHERE task_id = $1) \
             ORDER BY seq DESC LIMIT 1",
        )
        .bind(child_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?
        .and_then(|payload| {
            ["summary", "final_summary", "text"]
                .iter()
                .find_map(|key| payload.get(*key).and_then(Value::as_str))
                .map(|text| text.trim().to_owned())
        })
        .unwrap_or_default()
        .chars()
        .take(2000)
        .collect();
        let mut output = json!({
            "task_id": child_id,
            "artifact_ids": artifact_ids,
            "summary": scrub_workflow_value(&json!({"s": summary}))["s"].clone(),
        });
        if let Some(first) = artifact_ids.first()
            && let Some(object) = output.as_object_mut()
        {
            object.insert("artifact_id".to_owned(), json!(first));
        }
        Ok(scrub_workflow_value(&output))
    }

    async fn dispatch_tool(
        &self,
        step: &WorkflowStep,
        parsed: &ParsedWorkflowDefinition,
        workflow: &Workflow,
        run: &WorkflowRun,
    ) -> Result<StepOutcome, WorkflowServiceError> {
        let Some(key) = step.tool_key() else {
            return Ok(failed("invalid_step", "tool step requires tool/tool_key"));
        };
        if banned_tool_key(&key) {
            return Ok(failed(
                "tool_not_allowed",
                format!("tool '{key}' is not allowed in workflows"),
            ));
        }
        let Some(registry) = &self.registry else {
            return Ok(failed("tool_unavailable", "tool registry is not wired"));
        };
        let Some(descriptor) = registry.find(&key) else {
            return Ok(failed("tool_not_found", format!("unknown tool '{key}'")));
        };
        if descriptor.risk != Risk::Low || required_approval(descriptor) {
            return Ok(failed(
                "tool_not_allowed",
                format!("tool '{key}' must be low-risk and not approval-gated for workflow use"),
            ));
        }
        let Some(tool_repo) = &self.tool_repo else {
            return Ok(failed("tool_unavailable", "tool repository is not wired"));
        };
        let record = tool_repo
            .find_by_key(&key)
            .await
            .map_err(|e| WorkflowServiceError::Database(e.to_string()))?;
        let Some(record) = record else {
            return Ok(failed("tool_not_found", format!("unknown tool '{key}'")));
        };
        if !record.enabled {
            return Ok(failed("tool_disabled", format!("tool '{key}' is disabled")));
        }
        let effective_agent = step
            .agent_id()
            .or_else(|| parsed.first_agent_id())
            .or(self.parent_agent(run).await?);
        let Some(agent_id) = effective_agent else {
            return Ok(failed(
                "tool_not_assigned",
                "no agent available for tool step",
            ));
        };
        let assignment = tool_repo
            .agent_tool(agent_id, &key)
            .await
            .map_err(|e| WorkflowServiceError::Database(e.to_string()))?;
        match assignment {
            Some(assignment) if assignment.enabled => {}
            _ => {
                return Ok(failed(
                    "tool_not_assigned",
                    format!("tool '{key}' is not assigned to the effective agent"),
                ));
            }
        }
        let args = step.tool_args();
        if let Err(message) = self.check_tool_permission(agent_id, &key, &args).await {
            return Ok(failed("permission_denied", message));
        }
        let mut ctx = ToolContext::new(agent_id);
        ctx.task_id = run.task_id;
        ctx.project_id = workflow.project_id;
        // approval_granted stays false: workflows never consume or
        // fabricate a pre-approval.
        match registry.execute(&key, ctx, args).await {
            Ok(output) => Ok(StepOutcome::Completed(
                scrub_workflow_value(&output.value),
                None,
            )),
            Err(error) => Ok(failed(error.code(), bound_message(&error.to_string()))),
        }
    }

    fn dispatch_condition(&self, step: &WorkflowStep, outputs: &Map<String, Value>) -> StepOutcome {
        let spec = match parse_condition(step) {
            Ok(spec) => spec,
            Err(error) => return failed("invalid_condition", bound_message(&error.to_string())),
        };
        let outcome = evaluate_condition(&spec, outputs);
        StepOutcome::Completed(
            json!({
                "passed": outcome.passed,
                "result": outcome.passed,
                "operator": spec.operator,
                "reason": outcome.reason,
            }),
            None,
        )
    }

    async fn dispatch_approval(
        &self,
        step: &WorkflowStep,
        workflow: &Workflow,
        run: &WorkflowRun,
        failed_step: Option<&str>,
        now: DateTime<Utc>,
    ) -> Result<StepOutcome, WorkflowServiceError> {
        let Some(approvals) = &self.approvals else {
            return Ok(failed(
                "approvals_unavailable",
                "approvals repository is not wired",
            ));
        };
        let Some(parent_task_id) = run.task_id else {
            return Ok(failed(
                "parent_task_missing",
                "workflow run has no parent task",
            ));
        };
        let agent_id = step.agent_id().or(self.parent_agent(run).await?).ok_or(
            WorkflowServiceError::Database("parent task agent missing".into()),
        )?;
        let prompt = step.prompt().unwrap_or_default();
        let payload = scrub_workflow_value(&json!({
            "prompt": prompt,
            "workflow_id": workflow.id,
            "workflow_run_id": run.id,
            "step_id": step.id,
        }));

        // Restart/retry safety: reuse a live (or already-decided)
        // approval for this run+step instead of duplicating it.
        // On an explicit retry of a failed approval step, a fresh
        // approval is created instead.
        let existing: Option<(Uuid, String, Option<String>)> = sqlx::query_as(
            "SELECT id, status, reason FROM approvals \
             WHERE task_id = $1 AND action = 'workflow.approval' \
               AND payload->>'workflow_run_id' = $2 \
               AND payload->>'step_id' = $3 \
             ORDER BY requested_at DESC, id DESC LIMIT 1",
        )
        .bind(parent_task_id)
        .bind(run.id.to_string())
        .bind(&step.id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        if let Some((existing_id, status, reason)) = existing {
            let retrying = failed_step == Some(step.id.as_str());
            match status.as_str() {
                "pending" | "approved" => return Ok(StepOutcome::WaitingApproval(existing_id)),
                "rejected" if !retrying => {
                    let code = if reason.as_deref() == Some("cancelled") {
                        "approval_cancelled"
                    } else {
                        "approval_denied"
                    };
                    return Ok(failed(code, "workflow approval was rejected"));
                }
                "expired" if !retrying => {
                    return Ok(failed("approval_expired", "workflow approval expired"));
                }
                _ => {}
            }
        }

        let expires_at = {
            let fifteen = now + ChronoDuration::minutes(15);
            match self.parent_task_deadline(parent_task_id).await? {
                Some(deadline) => deadline.min(fifteen),
                None => fifteen,
            }
        };
        let risk = match step.risk().as_deref() {
            Some("medium") => Risk::Medium,
            _ => Risk::Low,
        };
        let hash = payload_hash(
            agent_id,
            parent_task_id,
            "workflow.approval",
            &payload,
            None,
        );
        let created = approvals
            .create(NewApproval {
                task_id: parent_task_id,
                execution_id: None,
                tool_call_id: None,
                agent_id,
                action: "workflow.approval".to_owned(),
                payload_hash: hash,
                payload,
                target: None,
                risk,
                expires_at,
                native: false,
                mcp: false,
                channel: Some("workflow".to_owned()),
                request_id: None,
                opencode_session_id: None,
                request_metadata: Some(scrub_workflow_value(&json!({
                    "workflow_run_id": run.id,
                    "workflow_id": workflow.id,
                    "step_id": step.id,
                }))),
            })
            .await
            .map_err(|e| WorkflowServiceError::Database(e.to_string()))?;
        Ok(StepOutcome::WaitingApproval(created.approval.id))
    }

    /// Parent-task deadline mirroring `PgApprovalTaskPort`: explicit
    /// RFC3339 deadline fields in task budget / agent limits first,
    /// then `max_duration_ms` (and aliases) from `started_at`.
    async fn parent_task_deadline(
        &self,
        parent_task_id: Uuid,
    ) -> Result<Option<DateTime<Utc>>, WorkflowServiceError> {
        let row: Option<(Value, Option<DateTime<Utc>>, Value)> = sqlx::query_as(
            "SELECT t.budget, t.started_at, COALESCE(a.limits, '{}'::jsonb) \
             FROM tasks t LEFT JOIN agents a ON a.id = t.agent_id WHERE t.id = $1",
        )
        .bind(parent_task_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_err)?;
        let Some((budget, started_at, limits)) = row else {
            return Ok(None);
        };
        for source in [&budget, &limits] {
            for key in ["deadline", "expires_at", "end_at", "ended_at", "max_end_at"] {
                if let Some(text) = source.get(key).and_then(Value::as_str)
                    && let Ok(parsed) = DateTime::parse_from_rfc3339(text)
                {
                    return Ok(Some(parsed.with_timezone(&Utc)));
                }
            }
        }
        let ms = |source: &Value| -> Option<i64> {
            [
                "max_duration_ms",
                "duration_ms",
                "timeout_ms",
                "max_runtime_ms",
            ]
            .iter()
            .find_map(|key| {
                source
                    .get(*key)
                    .and_then(Value::as_u64)
                    .and_then(|n| i64::try_from(n).ok())
                    .filter(|n| *n > 0)
            })
        };
        let started = started_at.unwrap_or_else(Utc::now);
        Ok(ms(&budget)
            .or_else(|| ms(&limits))
            .map(|ms| started + ChronoDuration::milliseconds(ms)))
    }

    async fn dispatch_artifact(
        &self,
        step: &WorkflowStep,
        outputs: &Map<String, Value>,
    ) -> Result<StepOutcome, WorkflowServiceError> {
        let Some(source_step) = step.source_step() else {
            return Ok(failed("invalid_step", "artifact step requires source_step"));
        };
        let Some(source_output) = outputs.get(&source_step) else {
            return Ok(failed(
                "artifact_missing",
                format!("source step '{source_step}' produced no output"),
            ));
        };
        let mut ids: Vec<Uuid> = Vec::new();
        let mut push = |raw: Option<&str>| {
            if let Some(raw) = raw
                && let Ok(id) = Uuid::parse_str(raw.trim())
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        };
        push(source_output.get("artifact_id").and_then(Value::as_str));
        if let Some(list) = source_output.get("artifact_ids").and_then(Value::as_array) {
            for item in list {
                push(item.as_str());
            }
        }
        if let Some(single) = source_output.as_str() {
            push(Some(single));
        }
        if ids.is_empty() {
            return Ok(failed(
                "artifact_missing",
                format!("source step '{source_step}' produced no artifact"),
            ));
        }
        let mut name: Option<String> = None;
        for id in &ids {
            let found: Option<String> = sqlx::query_scalar(
                "SELECT name FROM artifacts WHERE id = $1 AND deleted_at IS NULL",
            )
            .bind(id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_err)?;
            let Some(found_name) = found else {
                return Ok(failed(
                    "artifact_missing",
                    format!("artifact {id} does not exist"),
                ));
            };
            if name.is_none() {
                name = Some(found_name);
            }
        }
        let mut output = json!({
            "artifact_ids": ids,
            "artifact_id": ids.first(),
            "source_step": source_step,
        });
        if let (Some(object), Some(name)) = (output.as_object_mut(), name) {
            object.insert("name".to_owned(), json!(name));
        }
        Ok(StepOutcome::Completed(scrub_workflow_value(&output), None))
    }

    fn dispatch_notify(
        &self,
        step: &WorkflowStep,
        workflow: &Workflow,
        run: &WorkflowRun,
    ) -> StepOutcome {
        let message = step.message().unwrap_or_default();
        let event_type = step.notify_event_type();
        let mut payload = json!({
            "workflow_run_id": run.id,
            "workflow_id": workflow.id,
            "step_id": step.id,
            "message": message,
            "event": event_type,
        });
        if let Some(extra) = step.raw.get("payload").and_then(Value::as_object)
            && let Some(object) = payload.as_object_mut()
        {
            for (key, value) in extra {
                object.entry(key.clone()).or_insert_with(|| value.clone());
            }
        }
        StepOutcome::Completed(
            json!({
                "notified": true,
                "message": message,
                "event": event_type,
            }),
            Some((event_type, scrub_workflow_value(&payload))),
        )
    }

    // ---------------- waiting-approval reconciliation ----------------

    async fn reconcile_waiting_approval(
        &self,
        run: &WorkflowRun,
        _workflow: &Workflow,
        waiting_step: &str,
        approval_id: Uuid,
        _now: DateTime<Utc>,
    ) -> Result<WaitingResolution, WorkflowServiceError> {
        // Parent task terminal states first: F1 restart recovery
        // fails WAITING_APPROVAL parents (approval_expired) and a
        // task-API cancel cancels them — both must move the run
        // out of waiting_approval instead of leaving it parked.
        if let Some(parent_status) = self.parent_status(run).await? {
            match parent_status.as_str() {
                "CANCELLED" => {
                    let finished = self.cancel_run(run.id, _now).await?;
                    return Ok(WaitingResolution::RunFinished(finished));
                }
                "FAILED" | "EXPIRED" | "COMPLETED" => {
                    let finished = self
                        .fail_run(
                            run.id,
                            waiting_step,
                            "approval_expired",
                            "waiting approval expired with the parent task",
                            _now,
                        )
                        .await?;
                    return Ok(WaitingResolution::RunFinished(finished));
                }
                _ => {}
            }
        }
        let Some(approvals) = &self.approvals else {
            let finished = self
                .fail_run(
                    run.id,
                    waiting_step,
                    "approvals_unavailable",
                    "approvals repository is not wired",
                    _now,
                )
                .await?;
            return Ok(WaitingResolution::RunFinished(finished));
        };
        // `get` lazily expires due pendings (emitting the real
        // approval.expired event), which is exactly the sweep the
        // worker needs when the API is down.
        let approval = approvals
            .get(approval_id)
            .await
            .map_err(|e| WorkflowServiceError::Database(e.to_string()))?;
        let Some(approval) = approval else {
            let finished = self
                .fail_run(
                    run.id,
                    waiting_step,
                    "approval_not_found",
                    "waiting approval no longer exists",
                    _now,
                )
                .await?;
            return Ok(WaitingResolution::RunFinished(finished));
        };
        match approval.status {
            ApprovalStatus::Pending => Ok(WaitingResolution::StillWaiting),
            ApprovalStatus::Approved => Ok(WaitingResolution::StepCompleted(json!({
                "approval_id": approval_id,
                "decision": "approve_once",
            }))),
            ApprovalStatus::Rejected => {
                let code = if approval.reason.as_deref() == Some("cancelled") {
                    "approval_cancelled"
                } else {
                    "approval_denied"
                };
                let finished = self
                    .fail_run(
                        run.id,
                        waiting_step,
                        code,
                        "workflow approval was rejected",
                        _now,
                    )
                    .await?;
                Ok(WaitingResolution::RunFinished(finished))
            }
            ApprovalStatus::Expired => {
                let finished = self
                    .fail_run(
                        run.id,
                        waiting_step,
                        "approval_expired",
                        "workflow approval expired",
                        _now,
                    )
                    .await?;
                Ok(WaitingResolution::RunFinished(finished))
            }
        }
    }

    // ---------------- checkpoint transitions ----------------

    async fn complete_step(
        &self,
        run_id: Uuid,
        step_id: &str,
        output: Value,
        now: DateTime<Utc>,
        opts: CompleteOpts,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let output = scrub_workflow_value(&output);
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_run(&mut tx, run_id).await?;
        if matches!(
            current.status.as_str(),
            "succeeded" | "failed" | "cancelled"
        ) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(current);
        }
        let mut checkpoint = current.checkpoint.clone();
        let mut completed = checkpoint_completed(&checkpoint);
        if !completed.iter().any(|id| id == step_id) {
            completed.push(step_id.to_owned());
        }
        let mut outputs = checkpoint_outputs(&checkpoint);
        outputs.insert(step_id.to_owned(), output.clone());
        if let Some(object) = checkpoint.as_object_mut() {
            object.insert("completed".to_owned(), json!(completed));
            object.insert("outputs".to_owned(), Value::Object(outputs));
            if opts.clear_waiting {
                object.insert("waiting".to_owned(), json!({}));
            }
            if object.get("failed_step").and_then(Value::as_str) == Some(step_id) {
                object.remove("failed_step");
            }
        }
        sqlx::query("UPDATE workflow_runs SET status = 'running', checkpoint = $2 WHERE id = $1")
            .bind(run_id)
            .bind(&checkpoint)
            .execute(&mut *tx)
            .await
            .map_err(db_err)?;
        let run = fetch_run(&mut tx, run_id).await?;
        let mut appended = Vec::new();
        if let Some((event_type, payload)) = opts.extra_event {
            appended.push(
                append_raw_event(&mut tx, &event_type, "workflow_run", run.id, payload).await?,
            );
        }
        appended.push(
            append_raw_event(
                &mut tx,
                "workflow.step_completed",
                "workflow_run",
                run.id,
                run_payload(&run, &json!({"step_id": step_id, "output": output})),
            )
            .await?,
        );
        if opts.resume_parent
            && let Some(parent) = run.task_id
        {
            appended.extend(
                transition_task_in_tx(
                    &mut tx,
                    parent,
                    "RUNNING",
                    &json!({
                        "workflow_run_id": run.id,
                        "step_id": step_id,
                        "decision": "approve_once",
                    }),
                    now,
                    &["WAITING_APPROVAL"],
                )
                .await?,
            );
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
    }

    async fn begin_waiting(
        &self,
        run_id: Uuid,
        step_id: &str,
        approval_id: Uuid,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_run(&mut tx, run_id).await?;
        if matches!(
            current.status.as_str(),
            "succeeded" | "failed" | "cancelled"
        ) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(current);
        }
        let mut checkpoint = current.checkpoint.clone();
        if let Some(object) = checkpoint.as_object_mut() {
            object.insert(
                "waiting".to_owned(),
                json!({"step": step_id, "approval_id": approval_id}),
            );
        }
        sqlx::query(
            "UPDATE workflow_runs SET status = 'waiting_approval', checkpoint = $2 WHERE id = $1",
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
                "workflow.waiting_approval",
                "workflow_run",
                run.id,
                run_payload(
                    &run,
                    &json!({"step_id": step_id, "approval_id": approval_id}),
                ),
            )
            .await?,
        ];
        if let Some(parent) = run.task_id {
            appended.extend(
                transition_task_in_tx(
                    &mut tx,
                    parent,
                    "WAITING_APPROVAL",
                    &json!({
                        "workflow_run_id": run.id,
                        "step_id": step_id,
                        "approval_id": approval_id,
                    }),
                    now,
                    &["RUNNING"],
                )
                .await?,
            );
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
    }

    async fn fail_run(
        &self,
        run_id: Uuid,
        step_id: &str,
        code: &str,
        message: &str,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let error = json!({
            "code": code,
            "message": bound_message(message),
        });
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_run(&mut tx, run_id).await?;
        if matches!(
            current.status.as_str(),
            "succeeded" | "failed" | "cancelled"
        ) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(current);
        }
        let mut checkpoint = current.checkpoint.clone();
        if let Some(object) = checkpoint.as_object_mut() {
            object.insert("waiting".to_owned(), json!({}));
            if step_id.is_empty() {
                object.remove("failed_step");
            } else {
                object.insert("failed_step".to_owned(), json!(step_id));
            }
        }
        sqlx::query(
            "UPDATE workflow_runs SET status = 'failed', checkpoint = $2, \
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
                "workflow.run_failed",
                "workflow_run",
                run.id,
                run_payload(&run, &json!({"step_id": step_id, "error": error.clone()})),
            )
            .await?,
        ];
        if let Some(parent) = run.task_id {
            appended.extend(
                transition_task_in_tx(
                    &mut tx,
                    parent,
                    "FAILED",
                    &json!({
                        "error": error,
                        "workflow_run_id": run.id,
                        "step_id": step_id,
                    }),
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
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
    }

    async fn succeed_run(
        &self,
        run_id: Uuid,
        outputs: &Map<String, Value>,
        now: DateTime<Utc>,
    ) -> Result<WorkflowRun, WorkflowServiceError> {
        let mut artifact_ids: Vec<Value> = Vec::new();
        for output in outputs.values() {
            if let Some(list) = output.get("artifact_ids").and_then(Value::as_array) {
                for item in list {
                    if !artifact_ids.contains(item) {
                        artifact_ids.push(item.clone());
                    }
                }
            }
        }
        let mut tx = self.pool.begin().await.map_err(db_err)?;
        let current = lock_run(&mut tx, run_id).await?;
        if matches!(
            current.status.as_str(),
            "succeeded" | "failed" | "cancelled"
        ) {
            tx.rollback().await.map_err(db_err)?;
            return Ok(current);
        }
        sqlx::query(
            "UPDATE workflow_runs SET status = 'succeeded', ended_at = $2, error = NULL WHERE id = $1",
        )
        .bind(run_id)
        .bind(now)
        .execute(&mut *tx)
        .await
        .map_err(db_err)?;
        let run = fetch_run(&mut tx, run_id).await?;
        let mut appended = vec![
            append_raw_event(
                &mut tx,
                "workflow.run_completed",
                "workflow_run",
                run.id,
                run_payload(&run, &json!({"artifact_ids": artifact_ids})),
            )
            .await?,
        ];
        if let Some(parent) = run.task_id {
            let validating = transition_task_in_tx(
                &mut tx,
                parent,
                "VALIDATING",
                &json!({"workflow_run_id": run.id}),
                now,
                &["RUNNING", "WAITING_DEPENDENCY"],
            )
            .await?;
            appended.extend(validating);
            appended.extend(
                transition_task_in_tx(
                    &mut tx,
                    parent,
                    "COMPLETED",
                    &json!({
                        "workflow_run_id": run.id,
                        "artifact_ids": artifact_ids,
                    }),
                    now,
                    &["VALIDATING"],
                )
                .await?,
            );
        }
        tx.commit().await.map_err(db_err)?;
        self.publish(appended);
        Ok(run)
    }
}

#[derive(Default)]
struct CompleteOpts {
    extra_event: Option<(String, Value)>,
    clear_waiting: bool,
    resume_parent: bool,
}

enum WaitingResolution {
    StillWaiting,
    StepCompleted(Value),
    RunFinished(WorkflowRun),
}
