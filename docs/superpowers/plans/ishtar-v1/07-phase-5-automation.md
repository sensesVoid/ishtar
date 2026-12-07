# Phase 5 — Automation and Deliverables

**Duration:** Weeks 11–12
**Goal:** Work runs on a schedule without a browser, survives restarts, produces
versioned artifacts, and leaves a complete execution history.
**Exit criteria (PRD):** User can schedule an agent task and retrieve its output
after execution.

---

## Deliverables

- Persistent scheduler with cron, timezone, windows, enable/disable, manual
  runs, misfire policy, retries, and run history.
- Worker process that claims due jobs and tasks, reports heartbeats, and shuts
  down gracefully.
- Workflow definition and sequential DAG executor with checkpoints.
- Full artifact manager: versions, previews, search, tags, provenance, quota,
  soft delete, restore, orphan cleanup.
- Schedule and execution-history UI.
- Recovery tests for missed jobs, worker crash, duplicate delivery, and
  OpenCode/Mem_Gods outages.

## Out of scope

- React Flow workflow builder (P1, Phase 6 UI polish).
- Distributed workers or a message broker.
- Cron with seconds precision? Support standard 5-field cron plus optional
  6-field seconds; document the parser.
- Cross-project schedules.

---

## AUT-01 — Scheduler schema and cron engine

**Migration** `migrations/0011_scheduler.sql`:

```sql
CREATE TABLE scheduled_jobs (
  id               UUID PRIMARY KEY,
  project_id       UUID REFERENCES projects(id) ON DELETE CASCADE,
  name             TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
  cron             TEXT NOT NULL,
  timezone         TEXT NOT NULL DEFAULT 'UTC',
  starts_at        TIMESTAMPTZ,
  ends_at          TIMESTAMPTZ,
  agent_id         UUID NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
  objective        TEXT NOT NULL CHECK (char_length(objective) BETWEEN 1 AND 8000),
  success_criteria JSONB NOT NULL DEFAULT '{}'::jsonb,
  budget           JSONB NOT NULL DEFAULT '{}'::jsonb,
  enabled          BOOLEAN NOT NULL DEFAULT true,
  next_run_at      TIMESTAMPTZ,
  last_run_at      TIMESTAMPTZ,
  misfire_policy   TEXT NOT NULL DEFAULT 'skip'
                   CHECK (misfire_policy IN ('skip','run_once','catch_up')),
  retry_policy     JSONB NOT NULL DEFAULT '{"max_attempts":3,"backoff_secs":60}',
  created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK (ends_at IS NULL OR starts_at IS NULL OR ends_at > starts_at)
);
CREATE INDEX scheduled_jobs_due_idx ON scheduled_jobs(next_run_at)
  WHERE enabled;

CREATE TABLE job_runs (
  id               UUID PRIMARY KEY,
  job_id           UUID NOT NULL REFERENCES scheduled_jobs(id) ON DELETE CASCADE,
  task_id          UUID REFERENCES tasks(id) ON DELETE SET NULL,
  scheduled_for    TIMESTAMPTZ NOT NULL,
  status           TEXT NOT NULL DEFAULT 'pending'
                   CHECK (status IN ('pending','running','succeeded','failed',
                     'skipped','cancelled')),
  attempt          INTEGER NOT NULL DEFAULT 1,
  next_attempt_at  TIMESTAMPTZ,
  started_at       TIMESTAMPTZ,
  ended_at         TIMESTAMPTZ,
  error            JSONB,
  UNIQUE (job_id, scheduled_for, attempt)
);
CREATE INDEX job_runs_due_idx ON job_runs(next_attempt_at)
  WHERE status IN ('pending','failed');
```

**Cron engine**

```rust
pub struct CronSchedule {
    schedule: cron::Schedule,
    timezone: chrono_tz::Tz,
}

impl CronSchedule {
    pub fn parse(expr: &str, tz: &str) -> Result<Self, ScheduleError>;
    pub fn next_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>>;
    pub fn occurrences_between(&self, from: DateTime<Utc>, to: DateTime<Utc>, limit: usize)
        -> Vec<DateTime<Utc>>;
}
```

- Use the `cron` crate with `chrono-tz`. Standard 5-field expressions are
  normalised to the crate's expected form; optional 6-field seconds are
  accepted.
- DST: compute in the job's timezone, then convert to UTC. A nonexistent local
  time is skipped; an ambiguous time uses the earlier offset. Document this.
- `next_after` must be strictly after the input to avoid duplicate fires.
- Invalid cron/timezone is rejected at write time with a field error.

**Behaviour**

- `next_run_at` is computed on create/update and after every fire.
- Disabling clears `next_run_at`; enabling recomputes from now.
- `ends_at` in the past disables the job and emits `schedule.completed`.
- A manual run does not change `next_run_at`.
- Every change appends `schedule.created|updated|enabled|disabled`.

**Tests**

- valid/invalid cron and timezone.
- next run across DST spring-forward and fall-back.
- window start/end.
- disabling clears and enabling recomputes.
- manual run leaves `next_run_at` unchanged.
- update with a new cron recomputes.

**Commit:** `feat: add persistent cron schedules with timezone-aware next runs`

---

## AUT-02 — Worker process, claiming, retries, shutdown

**Files**

```text
apps/worker/src/main.rs
crates/ishtar-scheduler/src/{lib.rs,service.rs,claim.rs,retry.rs}
crates/ishtar-orchestrator/src/runner.rs
migrations/0012_worker.sql
scripts/worker-health.ps1
```

**Migration**

```sql
CREATE TABLE worker_heartbeats (
  worker_id  TEXT PRIMARY KEY,
  status     TEXT NOT NULL,
  started_at TIMESTAMPTZ NOT NULL,
  last_seen  TIMESTAMPTZ NOT NULL
);
```

**Claiming**

Scheduler loop (every 5 s):

```sql
BEGIN;
SELECT * FROM scheduled_jobs
WHERE enabled AND next_run_at <= now()
ORDER BY next_run_at
FOR UPDATE SKIP LOCKED
LIMIT 10;

-- for each job, compute the occurrence and insert job_runs/tasks with an
-- idempotency key; advance next_run_at; COMMIT.
```

- Job run idempotency: `UNIQUE (job_id, scheduled_for, attempt)` plus a task
  `idempotency_key = "schedule:<job_id>:<scheduled_for>"`. If a crash happens
  after task creation but before commit, the transaction rolls back; if after
  commit but before the loop continues, the next claim sees the advanced
  `next_run_at`, so no duplicate. If a duplicate task key is inserted, reuse
  the existing task.
- Task runner loop: claim `CREATED` tasks with `FOR UPDATE SKIP LOCKED` and
  spawn the orchestrator with a concurrency limit (`ISHTAR_WORKER_CONCURRENCY`,
  default 2). The orchestrator owns the `CREATED -> PLANNING -> READY ->
  RUNNING` transitions.
- Retry loop: claim `job_runs` with `next_attempt_at <= now()` and status
  `failed`, create a new attempt, or mark exhausted.
- Worker ID: hostname + PID + random suffix. Heartbeat every 10 s.
- `/api/v1/ready` on the API reports worker status: `ok` if a heartbeat is within 30 s,
  `degraded` otherwise.

**Graceful shutdown**

- SIGINT/SIGTERM: stop claiming, stop accepting new work.
- Wait up to 30 s for in-flight tasks.
- For remaining tasks: interrupt the OpenCode session, mark the execution
  `INTERRUPTED`, task `FAILED` with `worker_shutdown`.
- Flush events; update heartbeat `stopping`; exit 0.
- If the process is killed hard, the next worker marks stale `RUNNING`
  executions `INTERRUPTED` and their tasks `FAILED` with `worker_restarted`.

**Retries**

- `retry_policy {max_attempts, backoff_secs}` with exponential backoff
  (`backoff_secs * 2^(attempt-1)`, cap 1 hour).
- Retry only on:
  - gateway unavailable/timeout (transient),
  - worker shutdown,
  - database connection loss after the task was claimed.
- Do not retry deterministic failures: invalid skill refs, validation failure,
  permission denial, budget exceeded.
- Each attempt has its own execution and tool-call history.

**Tests**

- two workers claim different jobs (no duplicates).
- crash after task creation does not create a duplicate run.
- retry creates attempt 2 with backoff; exhaustion marks the run failed.
- graceful shutdown interrupts and marks tasks.
- stale `RUNNING` recovery.
- heartbeat updates and `/api/v1/ready` reflects a dead worker.

**Commit:** `feat: add worker with scheduler claiming, retries, and graceful shutdown`

---

## AUT-03 — Workflow definition and executor

**Migration** `migrations/0013_workflows.sql`:

```sql
CREATE TABLE workflows (
  id          UUID PRIMARY KEY,
  project_id  UUID REFERENCES projects(id) ON DELETE CASCADE,
  name        TEXT NOT NULL,
  description TEXT,
  definition  JSONB NOT NULL,
  version     INTEGER NOT NULL DEFAULT 1,
  status      TEXT NOT NULL DEFAULT 'active'
              CHECK (status IN ('active','disabled')),
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE workflow_runs (
  id          UUID PRIMARY KEY,
  workflow_id UUID NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
  task_id     UUID REFERENCES tasks(id) ON DELETE SET NULL,
  status      TEXT NOT NULL DEFAULT 'pending'
              CHECK (status IN ('pending','running','waiting_approval',
                'succeeded','failed','cancelled')),
  checkpoint  JSONB NOT NULL DEFAULT '{}'::jsonb,
  started_at  TIMESTAMPTZ,
  ended_at    TIMESTAMPTZ,
  error       JSONB
);
```

**Definition**

```json
{
  "version": 1,
  "steps": [
    { "id": "research", "type": "agent", "agent_id": "...", "objective": "...", "depends_on": [] },
    { "id": "review", "type": "agent", "agent_id": "...", "objective": "...", "depends_on": ["research"] },
    { "id": "approve", "type": "approval", "prompt": "Approve publishing", "depends_on": ["review"] },
    { "id": "publish", "type": "artifact", "source_step": "review", "depends_on": ["approve"] }
  ]
}
```

Step types in Phase 5:

| Type | Behaviour |
|---|---|
| `agent` | Create a child task for the agent/objective; wait for completion |
| `tool` | Execute an assigned tool directly (read-only or pre-approved) |
| `condition` | Evaluate a small expression over prior outputs (`equals`, `contains`, `exists`); no arbitrary code |
| `approval` | Create an approval; pause the run until decided |
| `artifact` | Link/publish an artifact from a prior step |
| `notify` | Emit a notification event (UI toast/email later) |

Validation: unique step ids, known dependencies, acyclic graph, at least one
step, max 50 steps, max depth 20. Conditions are a restricted JSON DSL, never
JavaScript.

**Executor**

- Topological order; Phase 5 executes ready steps sequentially (parallel
  branches are a Phase 6 optimisation, but the DAG validation is ready).
- Checkpoint after every step: `{completed: [ids], outputs: {id: value},
  waiting: {step, approval_id}}`.
- Resume from checkpoint after a worker restart; never re-run a completed step.
- Agent step output = task id + artifact ids + final summary.
- Approval step pauses `workflow_runs` in `waiting_approval`; decision resumes.
  The approval row uses the run's parent `task_id` and `execution_id = NULL`.
- Failure policy: stop the run, keep the checkpoint, mark `failed`; manual
  retry resumes from the failed step.
- `POST /workflows/{id}/run` creates a parent task and a run; idempotency key.

**API**

```text
GET/POST      /api/v1/workflows
GET/PUT       /api/v1/workflows/{id}
POST          /api/v1/workflows/{id}/run
GET           /api/v1/workflows/{id}/runs
GET           /api/v1/workflow-runs/{id}
POST          /api/v1/workflow-runs/{id}/cancel
POST          /api/v1/workflow-runs/{id}/retry
```

**Tests**

- cycle/unknown dependency/duplicate id rejected.
- sequential run completes and checkpoints each step.
- approval step pauses and resumes.
- failed step stops the run; retry resumes from the failed step.
- restart resumes from checkpoint without re-running completed steps.
- condition DSL evaluates only the supported operators.
- cancel stops the current step and marks the run.

**Commit:** `feat: add workflow DAG executor with checkpoints and approvals`

---

## AUT-04 — Artifact manager full

**Migration** `migrations/0014_artifacts_full.sql`:

```sql
ALTER TABLE artifacts ADD COLUMN description TEXT;
ALTER TABLE artifacts ADD COLUMN tags TEXT[] NOT NULL DEFAULT '{}';
ALTER TABLE artifacts ADD COLUMN search_vector tsvector
  GENERATED ALWAYS AS (to_tsvector('english', coalesce(name,'') || ' ' || coalesce(description,''))) STORED;
CREATE INDEX artifacts_search_idx ON artifacts USING GIN(search_vector);
CREATE INDEX artifacts_project_idx ON artifacts(project_id, updated_at DESC);

CREATE TABLE artifact_links (
  artifact_id  UUID NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
  task_id      UUID REFERENCES tasks(id) ON DELETE SET NULL,
  execution_id UUID REFERENCES executions(id) ON DELETE SET NULL,
  message_id   UUID REFERENCES messages(id) ON DELETE SET NULL,
  role         TEXT NOT NULL DEFAULT 'output',
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

**Files**

```text
crates/ishtar-artifacts/src/{service.rs,preview.rs,gc.rs,quota.rs}
crates/ishtar-api/src/routes/artifacts.rs
apps/web/src/features/artifacts/{ArtifactsPage.tsx,ArtifactDetail.tsx,VersionList.tsx,Preview.tsx}
```

**Behaviour**

- Versions: upload new version, list versions, download a specific version,
  restore an old version as a new version (never mutate history).
- Preview:
  - Markdown → rendered;
  - code → highlighted read-only;
  - CSV/TSV → first 100 rows, 20 columns;
  - JSON → collapsible tree, 1 MB cap;
  - images/PDF → native;
  - everything else → metadata + download.
- Search: full-text name/description + tag filter + MIME + project + date.
- Provenance: linked task/execution/message; show the agent and run.
- Tags: editable, max 20, lowercase, 64 chars.
- Quota: per-project `ISHTAR_PROJECT_QUOTA_BYTES` (default 5 GB); reject with 413
  `quota_exceeded` before writing.
- Delete: soft delete; purge after `ISHTAR_ARTIFACT_RETENTION_DAYS` (default 30)
  only if no live link references it. Restore clears `deleted_at`.
- GC: on startup and daily, find files with no DB row and rows with no file;
  report both; never delete a referenced version.
- Content-addressed dedupe is optional; Phase 5 keeps per-artifact paths for
  simple provenance.

**Tests**

- new version keeps v1 readable.
- restore v1 creates v3, not a mutation.
- CSV/JSON/Markdown previews are capped and escaped.
- search finds by name/description/tag.
- quota rejects before writing.
- soft delete hides; restore returns.
- GC removes an orphan file but not a referenced one.
- provenance links render.
- path traversal and symlink escapes rejected.

**Commit:** `feat: complete artifact versions, previews, search, provenance, and quota`

---

## AUT-05 — Schedule and execution-history UI

**Files**

```text
apps/web/src/features/schedules/{SchedulesPage.tsx,ScheduleForm.tsx,ScheduleRuns.tsx,CronHelp.tsx}
apps/web/src/features/executions/HistoryPage.tsx
apps/web/src/features/workflows/{WorkflowsPage.tsx,WorkflowRunPage.tsx}
apps/web/src/features/artifacts/ArtifactsPage.tsx
apps/web/e2e/schedule.spec.ts
```

**Behaviour**

- Schedules list: name, agent, cron (human-readable), timezone, next/last run,
  enabled toggle, last status.
- Create/edit form: name, project, agent, objective, success criteria, cron
  with a helper (presets: hourly, daily 09:00, weekly Monday), timezone,
  start/end, misfire policy, retry policy, enabled.
- Run now; view runs with status, scheduled time, task link, duration, error.
- Execution history: filters (status, agent, project, date), cursor pagination,
  links to task detail.
- Workflows: list, run, run detail with step statuses and checkpoint; no visual
  builder in Phase 5.
- Artifacts: grid/list, filters, preview drawer, versions, provenance, tags,
  download, delete/restore.
- All timestamps in local time with a UTC tooltip; server remains UTC.

**Tests**

- create a daily schedule and show the next run.
- invalid cron shows a field error.
- toggle enable/disable updates the row.
- run now creates a run without changing the next run.
- run history links to the task.
- history filters and pagination.
- artifact preview/version/restore.
- workflow run shows step statuses.

**Commit:** `feat: add schedule, history, workflow, and artifact management UI`

---

## AUT-06 — Recovery, idempotency, and missed jobs

**Files**

```text
crates/ishtar-scheduler/src/{misfire.rs,recovery.rs}
crates/ishtar-scheduler/tests/{misfire.rs,recovery.rs}
crates/ishtar-orchestrator/tests/recovery.rs
scripts/recovery-drill.ps1
```

**Misfire policy**

Given a due occurrence `scheduled_for` and now:

- `skip`: insert a `job_runs` row with status `skipped`, advance to the next
  occurrence after now, do not create a task.
- `run_once`: create one task for the most recent missed occurrence, mark older
  missed occurrences `skipped`, advance.
- `catch_up`: create tasks for up to `ISHTAR_MAX_CATCH_UP` (default 10) missed
  occurrences, oldest first; mark the rest `skipped`; advance.
- A job outside its start/end window is skipped and disabled at the end.

**Recovery**

- Worker startup:
  - mark its own stale heartbeat;
  - find executions `RUNNING` with no live worker heartbeat and mark
    `INTERRUPTED`; tasks `FAILED` with `worker_restarted`;
  - resume `workflow_runs` from checkpoint;
  - re-arm `job_runs` with `next_attempt_at <= now`;
  - do not auto-retry agent tasks unless the job retry policy allows it.
- Exactly-once-ish scheduling:
  - unique `(job_id, scheduled_for, attempt)`;
  - task idempotency key derived from the job run;
  - a duplicate insert returns the existing task.
- Duplicate OpenCode events after reconnect are ignored by message/part keys.
- A stale approval is expired on startup; the task fails cleanly.
- Orphan artifact cleanup is safe to run concurrently.

**Tests**

- each misfire policy with 1, 3, and 20 missed occurrences.
- job outside window.
- crash after task creation, before and after commit.
- two workers, same due job, one task.
- workflow resume from checkpoint.
- stale approval expiry.
- worker restart with in-flight task.
- duplicate event replay.

**Smoke drill**

```powershell
# 1. schedule a job every minute
# 2. stop the worker for 3 minutes
# 3. restart; assert the configured misfire policy
# 4. kill the worker mid-task; restart; assert task failed cleanly and retry works
# 5. assert no duplicate tasks/artifacts
```

**Commit:** `test: prove scheduler idempotency, misfire handling, and recovery`

---

## Phase 5 gate

| Check | Evidence |
|---|---|
| Schedule | Create a recurring job with a cron and timezone |
| Browser closed | Job fires and completes with no browser |
| Restart | Stop/restart API and worker; schedule persists and continues |
| Misfire | Skip/run_once/catch_up behave as configured |
| Retry | Transient failure retries with backoff; deterministic failure does not |
| Workflow | Multi-step run completes; approval pauses/resumes |
| Artifact | Version, preview, search, provenance, restore |
| History | Execution history filters and links |
| Exactly-once | No duplicate tasks after a crash/restart |
| Graceful shutdown | In-flight task marked cleanly; no orphan `RUNNING` |
| Tests | Rust + web + Playwright green |

**Demo script (10 minutes):**

1. Create a schedule: every minute, "Check project status and produce a short
   report artifact."
2. Close the browser; wait for two runs.
3. Reopen; show two successful runs and artifacts.
4. Stop the worker for three minutes; restart; show the misfire policy result.
5. Run a two-step workflow with an approval; approve and show the final artifact.
6. Restore an old artifact version; show the new version history.
7. Show execution history filtered by the agent.

---

## Risks and notes

- **Cron/DST correctness.** Timezone math is a common source of double or missed
  runs. The cron engine has dedicated DST tests; do not replace it with naive
  UTC arithmetic.
- **Exactly-once is impossible across arbitrary side effects.** The design
  guarantees at-most-once task creation via unique keys and idempotency, and
  at-least-once retries for transient failures. Tools must be idempotent or
  approval-gated.
- **Worker crash mid-tool.** The tool may have executed but the result was not
  recorded. Audit logs and idempotency keys are mandatory for side-effecting
  tools; Phase 6 adds reconciliation.
- **Workflow scope.** Phase 5 executes sequential DAGs. Parallel branches and a
  visual builder are P1; the definition schema already allows branches, so the
  executor can add them without a migration.
- **Artifact quota.** A quota check is not a hard guarantee under concurrent
  uploads; use a transaction/ advisory lock per project if strict enforcement is
  needed.
- **Retention.** Soft delete plus GC must never remove bytes referenced by a
  live version; the GC test is the guard.
