ALTER TABLE projects ADD COLUMN metadata JSONB NOT NULL DEFAULT '{}'::jsonb;
CREATE INDEX projects_status_idx ON projects(status, updated_at DESC);
