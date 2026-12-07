CREATE TABLE artifacts (
  id              UUID PRIMARY KEY,
  project_id      UUID REFERENCES projects(id) ON DELETE SET NULL,
  name            TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 200),
  kind            TEXT NOT NULL,
  mime            TEXT NOT NULL,
  size            BIGINT NOT NULL CHECK (size >= 0),
  sha256          TEXT NOT NULL,
  current_version INTEGER NOT NULL DEFAULT 1,
  created_by      TEXT NOT NULL DEFAULT 'user',
  created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at      TIMESTAMPTZ
);

CREATE TABLE artifact_versions (
  id           UUID PRIMARY KEY,
  artifact_id  UUID NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
  version      INTEGER NOT NULL,
  sha256       TEXT NOT NULL,
  storage_path TEXT NOT NULL,
  size         BIGINT NOT NULL,
  created_by   TEXT NOT NULL DEFAULT 'user',
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (artifact_id, version)
);
