CREATE TABLE memory_scopes (
  id         UUID PRIMARY KEY,
  kind       TEXT NOT NULL CHECK (kind IN ('global','project')),
  project_id UUID UNIQUE REFERENCES projects(id) ON DELETE CASCADE,
  db_path    TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  CHECK ((kind = 'global' AND project_id IS NULL)
      OR (kind = 'project' AND project_id IS NOT NULL))
);

CREATE TABLE memory_retrievals (
  id          UUID PRIMARY KEY,
  session_id  UUID REFERENCES sessions(id) ON DELETE CASCADE,
  task_id     UUID,
  project_id  UUID REFERENCES projects(id) ON DELETE SET NULL,
  scope       TEXT NOT NULL,
  query       TEXT NOT NULL,
  items       JSONB NOT NULL DEFAULT '[]'::jsonb,
  tokens      INTEGER NOT NULL DEFAULT 0,
  degraded    BOOLEAN NOT NULL DEFAULT false,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX memory_retrievals_session_idx ON memory_retrievals(session_id, created_at DESC);

CREATE TABLE memory_corrections (
  id         UUID PRIMARY KEY,
  scope      TEXT NOT NULL,
  mem_table  TEXT NOT NULL,
  mem_id     BIGINT NOT NULL,
  action     TEXT NOT NULL CHECK (action IN ('remember','correct','reverse','archive')),
  reason     TEXT NOT NULL CHECK (char_length(reason) BETWEEN 1 AND 500),
  before     JSONB,
  after      JSONB,
  actor      TEXT NOT NULL,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX memory_corrections_target_idx ON memory_corrections(mem_table, mem_id, created_at);
