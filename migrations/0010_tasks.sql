-- AGT-04: persistent task state machine + execution records.
-- Tasks are the outer lifecycle; executions are per-attempt records;
-- tool_calls are per-execution audit. Events reuse the durable `events`
-- log in one transaction with each state change.

CREATE TABLE tasks (
  id               UUID PRIMARY KEY,
  project_id       UUID REFERENCES projects(id) ON DELETE SET NULL,
  agent_id         UUID NOT NULL REFERENCES agents(id) ON DELETE RESTRICT,
  parent_task_id   UUID REFERENCES tasks(id) ON DELETE SET NULL,
  objective        TEXT NOT NULL CHECK (char_length(objective) BETWEEN 1 AND 8000),
  success_criteria JSONB NOT NULL DEFAULT '{}'::jsonb,
  plan             JSONB,
  status           TEXT NOT NULL DEFAULT 'CREATED'
                   CHECK (status IN ('CREATED','PLANNING','READY','RUNNING',
                     'WAITING_APPROVAL','WAITING_DEPENDENCY','VALIDATING',
                     'COMPLETED','FAILED','CANCELLED','EXPIRED')),
  priority         INTEGER NOT NULL DEFAULT 0,
  budget           JSONB NOT NULL DEFAULT '{}'::jsonb,
  usage            JSONB NOT NULL DEFAULT '{}'::jsonb,
  version          INTEGER NOT NULL DEFAULT 1,
  idempotency_key  TEXT UNIQUE,
  created_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
  started_at       TIMESTAMPTZ,
  ended_at         TIMESTAMPTZ,
  error            JSONB
);

CREATE TABLE executions (
  id                  UUID PRIMARY KEY,
  task_id             UUID NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  attempt             INTEGER NOT NULL,
  status              TEXT NOT NULL DEFAULT 'RUNNING'
                      CHECK (status IN ('RUNNING','SUCCEEDED','FAILED','INTERRUPTED')),
  opencode_session_id TEXT,
  usage               JSONB NOT NULL DEFAULT '{}'::jsonb,
  started_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  ended_at            TIMESTAMPTZ,
  error               JSONB,
  UNIQUE (task_id, attempt)
);

CREATE TABLE tool_calls (
  id                UUID PRIMARY KEY,
  execution_id      UUID NOT NULL REFERENCES executions(id) ON DELETE CASCADE,
  tool_key          TEXT NOT NULL,
  args              JSONB NOT NULL,
  result            JSONB,
  status            TEXT NOT NULL DEFAULT 'running'
                    CHECK (status IN ('running','succeeded','failed','denied')),
  risk              TEXT NOT NULL,
  approval_id       UUID,
  started_at        TIMESTAMPTZ NOT NULL DEFAULT now(),
  ended_at          TIMESTAMPTZ,
  error             JSONB,
  opencode_call_id  TEXT
);

CREATE INDEX tasks_status_idx ON tasks(status, priority DESC, created_at);
CREATE INDEX tool_calls_execution_idx ON tool_calls(execution_id, started_at);
CREATE UNIQUE INDEX tool_calls_execution_opencode_idx
  ON tool_calls(execution_id, opencode_call_id)
  WHERE opencode_call_id IS NOT NULL;

ALTER TABLE memory_retrievals
  ADD CONSTRAINT memory_retrievals_task_fk
  FOREIGN KEY (task_id) REFERENCES tasks(id) ON DELETE SET NULL;

CREATE VIEW execution_events AS
SELECT seq, id, type, aggregate_id AS execution_id, payload, created_at
FROM events
WHERE aggregate_type = 'execution';
