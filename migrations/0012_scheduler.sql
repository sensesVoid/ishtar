-- AUT-01: persistent scheduler schema + timezone-aware cron engine.
-- Additive only; does not touch applied 0001-0011. LF endings.
--
-- `scheduled_jobs`: one cron schedule bound to an agent (and optional
-- project). `cron` is a standard 5-field expression (6-field with
-- leading seconds also accepted) validated at write time by the
-- scheduler crate; `timezone` is an IANA name (default 'UTC').
-- `next_run_at` is maintained by the scheduler crate and cleared while
-- disabled or completed. `success_criteria` / `budget` / `retry_policy`
-- are JSONB; misfire execution itself arrives in AUT-02/AUT-06.
--
-- `job_runs`: one row per (scheduled occurrence, attempt), unique on
-- (job_id, scheduled_for, attempt) for exactly-once-ish claiming.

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
                   CHECK (misfire_policy IN ('skip', 'run_once', 'catch_up')),
  retry_policy     JSONB NOT NULL DEFAULT '{"max_attempts":3,"backoff_secs":60}',
  created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK (ends_at IS NULL OR starts_at IS NULL OR ends_at > starts_at)
);

CREATE INDEX scheduled_jobs_due_idx ON scheduled_jobs(next_run_at)
  WHERE enabled;

CREATE TABLE job_runs (
  id              UUID PRIMARY KEY,
  job_id          UUID NOT NULL REFERENCES scheduled_jobs(id) ON DELETE CASCADE,
  task_id         UUID REFERENCES tasks(id) ON DELETE SET NULL,
  scheduled_for   TIMESTAMPTZ NOT NULL,
  status          TEXT NOT NULL DEFAULT 'pending'
                  CHECK (status IN ('pending', 'running', 'succeeded', 'failed',
                    'skipped', 'cancelled')),
  attempt         INTEGER NOT NULL DEFAULT 1 CHECK (attempt >= 1),
  next_attempt_at TIMESTAMPTZ,
  started_at      TIMESTAMPTZ,
  ended_at        TIMESTAMPTZ,
  error           JSONB,
  UNIQUE (job_id, scheduled_for, attempt)
);

CREATE INDEX job_runs_due_idx ON job_runs(next_attempt_at)
  WHERE status IN ('pending', 'failed');
