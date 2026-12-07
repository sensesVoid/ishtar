CREATE EXTENSION IF NOT EXISTS pgcrypto;

CREATE TABLE projects (
  id           UUID PRIMARY KEY,
  name         TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
  description  TEXT,
  instructions TEXT NOT NULL DEFAULT '',
  status       TEXT NOT NULL DEFAULT 'active'
               CHECK (status IN ('active', 'archived')),
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  archived_at  TIMESTAMPTZ
);

CREATE TABLE sessions (
  id                  UUID PRIMARY KEY,
  project_id          UUID REFERENCES projects(id) ON DELETE SET NULL,
  title               TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 200),
  opencode_session_id TEXT UNIQUE,
  model_provider      TEXT,
  model_id            TEXT,
  status              TEXT NOT NULL DEFAULT 'active'
                      CHECK (status IN ('active', 'archived')),
  metadata            JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  archived_at         TIMESTAMPTZ
);
CREATE INDEX sessions_project_idx ON sessions(project_id, updated_at DESC);

CREATE TABLE messages (
  id                  UUID PRIMARY KEY,
  session_id          UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  opencode_message_id TEXT,
  role                TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system', 'tool')),
  content             JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX messages_session_idx ON messages(session_id, created_at);

CREATE TABLE events (
  seq            BIGSERIAL PRIMARY KEY,
  id             UUID NOT NULL UNIQUE,
  type           TEXT NOT NULL,
  aggregate_type TEXT NOT NULL,
  aggregate_id   UUID NOT NULL,
  payload        JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX events_aggregate_idx ON events(aggregate_type, aggregate_id, seq);
CREATE INDEX events_created_idx ON events(created_at);

CREATE TABLE settings (
  key        TEXT PRIMARY KEY,
  value      JSONB NOT NULL,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE audit_logs (
  id          UUID PRIMARY KEY,
  actor_type  TEXT NOT NULL,
  actor_id    TEXT,
  action      TEXT NOT NULL,
  target_type TEXT NOT NULL,
  target_id   TEXT,
  payload     JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX audit_logs_created_idx ON audit_logs(created_at);
CREATE INDEX audit_logs_target_idx ON audit_logs(target_type, target_id, created_at);

CREATE TABLE idempotency_keys (
  key          TEXT PRIMARY KEY,
  route        TEXT NOT NULL,
  request_hash TEXT NOT NULL,
  response     JSONB NOT NULL,
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);