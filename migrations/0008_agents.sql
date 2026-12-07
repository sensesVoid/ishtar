-- AGT-01: ISHTAR-owned agent definitions with immutable versions and
-- Mem_Gods skill references. `skill_ids` holds database-local Mem_Gods
-- skill ids ONLY (ADR-010): no skill names, bodies, or trigger keys are
-- ever copied into Postgres. `agents.version` is the optimistic
-- concurrency token; every successful write appends a full snapshot to
-- `agent_versions`.

CREATE TABLE agents (
  id              UUID PRIMARY KEY,
  name            TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
  description     TEXT CHECK (description IS NULL OR char_length(description) <= 2000),
  role            TEXT CHECK (role IS NULL OR char_length(role) BETWEEN 1 AND 120),
  instructions    TEXT NOT NULL CHECK (char_length(instructions) BETWEEN 1 AND 20000),
  model_provider  TEXT CHECK (model_provider IS NULL OR char_length(model_provider) BETWEEN 1 AND 255),
  model_id        TEXT CHECK (model_id IS NULL OR char_length(model_id) BETWEEN 1 AND 255),
  skill_ids       BIGINT[] NOT NULL DEFAULT '{}'
                  CHECK (cardinality(skill_ids) <= 64),
  memory_scope    TEXT NOT NULL DEFAULT 'project'
                  CHECK (memory_scope IN ('global', 'project', 'required')),
  permissions     JSONB NOT NULL DEFAULT '{}'::jsonb
                  CHECK (jsonb_typeof(permissions) = 'object'),
  limits          JSONB NOT NULL DEFAULT '{}'::jsonb
                  CHECK (jsonb_typeof(limits) = 'object'),
  status          TEXT NOT NULL DEFAULT 'active'
                  CHECK (status IN ('active', 'paused', 'disabled')),
  version         INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
  created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  -- A model is a pair: the gateway is never asked for half an address.
  CHECK ((model_provider IS NULL) = (model_id IS NULL))
);

CREATE INDEX agents_status_created_idx ON agents (status, created_at DESC, id DESC);

CREATE TABLE agent_versions (
  id          UUID PRIMARY KEY,
  agent_id    UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  version     INTEGER NOT NULL CHECK (version >= 1),
  snapshot    JSONB NOT NULL,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (agent_id, version)
);

CREATE INDEX agent_versions_by_agent_idx ON agent_versions (agent_id, version DESC);
