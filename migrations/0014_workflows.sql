-- AUT-03: workflow definitions, runs, checkpoints, and approvals.
-- Additive only; does not touch applied 0001-0013. LF endings.
--
-- `workflows.definition` is the JSONB DAG (`{"version":1,"steps":[...]}`,
-- at most 50 steps, depth at most 20), scrubbed of execution-token keys
-- before storage. `workflow_runs.checkpoint` advances after every
-- completed step (`{completed, outputs, waiting, failed_step?}`) so a
-- restarted worker resumes without re-running completed steps. A run
-- owns one parent `tasks` row (never claimed as a normal agent task);
-- agent steps create child tasks with stable idempotency keys
-- `workflow:<run_id>:<step_id>`. Run/step events reuse the durable
-- `events` log in the same transaction as each state change.

CREATE TABLE workflows (
  id          UUID PRIMARY KEY,
  project_id  UUID REFERENCES projects(id) ON DELETE CASCADE,
  name        TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
  description TEXT CHECK (description IS NULL OR char_length(description) <= 2000),
  definition  JSONB NOT NULL,
  version     INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
  status      TEXT NOT NULL DEFAULT 'active' CHECK (status IN ('active', 'disabled')),
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX workflows_project_idx ON workflows(project_id, created_at DESC, id DESC);
CREATE INDEX workflows_status_created_idx ON workflows(status, created_at DESC, id DESC);

CREATE TABLE workflow_runs (
  id          UUID PRIMARY KEY,
  workflow_id UUID NOT NULL REFERENCES workflows(id) ON DELETE CASCADE,
  task_id     UUID REFERENCES tasks(id) ON DELETE SET NULL,
  status      TEXT NOT NULL DEFAULT 'pending'
              CHECK (status IN ('pending', 'running', 'waiting_approval',
                                'succeeded', 'failed', 'cancelled')),
  checkpoint  JSONB NOT NULL DEFAULT '{}'::jsonb,
  started_at  TIMESTAMPTZ,
  ended_at    TIMESTAMPTZ,
  error       JSONB
);

CREATE INDEX workflow_runs_workflow_idx ON workflow_runs(workflow_id, started_at DESC NULLS LAST, id DESC);
CREATE INDEX workflow_runs_status_idx ON workflow_runs(status, id ASC);
CREATE INDEX workflow_runs_task_idx ON workflow_runs(task_id);
