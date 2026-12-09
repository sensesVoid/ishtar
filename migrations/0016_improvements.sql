-- EXT-01: controlled agent improvement proposals and evaluation
-- cases. A proposal row is a *proposed* patch to an agent's
-- proposable configuration only (instructions / skill_ids / tools /
-- limits.max_tool_calls), validated before storage; nothing is
-- applied until a human approves and publishes, which creates a new
-- immutable agent version. Published rows are immutable in the
-- service layer (no transition leaves `published`).
-- `decision_reason` records the scrubbed human approve/reject reason.

CREATE TABLE agent_improvements (
  id              UUID PRIMARY KEY,
  agent_id        UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  base_version    INTEGER NOT NULL CHECK (base_version >= 1),
  status          TEXT NOT NULL DEFAULT 'proposed'
                  CHECK (status IN ('proposed', 'testing', 'approved', 'rejected', 'published')),
  proposal        JSONB NOT NULL,
  rationale       TEXT NOT NULL,
  eval            JSONB,
  decision_reason TEXT,
  created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  decided_at      TIMESTAMPTZ,
  decided_by      TEXT
);

CREATE INDEX agent_improvements_by_agent_idx
  ON agent_improvements (agent_id, created_at DESC, id DESC);

CREATE TABLE eval_cases (
  id               UUID PRIMARY KEY,
  name             TEXT NOT NULL,
  agent_id         UUID REFERENCES agents(id) ON DELETE SET NULL,
  objective        TEXT NOT NULL,
  success_criteria JSONB NOT NULL,
  fixture          JSONB NOT NULL DEFAULT '{}'::jsonb,
  enabled          BOOLEAN NOT NULL DEFAULT true
);

CREATE INDEX eval_cases_by_agent_idx ON eval_cases (agent_id, enabled, name);
