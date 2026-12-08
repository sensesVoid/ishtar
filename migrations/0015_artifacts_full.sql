-- AUT-04: artifact manager full.
-- Additive only; does not touch applied 0001-0014. LF endings.
--
-- `artifacts`: add description, tags, full-text search vector, project index.
-- `artifact_links`: provenance links to tasks, executions, messages.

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