ALTER TABLE sessions DROP CONSTRAINT sessions_status_check;
ALTER TABLE sessions ADD CONSTRAINT sessions_status_check
  CHECK (status IN ('provisioning', 'active', 'archived', 'failed'));
ALTER TABLE sessions ADD COLUMN last_error TEXT;
ALTER TABLE sessions ADD COLUMN last_message_at TIMESTAMPTZ;

CREATE TABLE message_parts (
  id          UUID PRIMARY KEY,
  message_id  UUID NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  ordinal     INTEGER NOT NULL,
  part_type   TEXT NOT NULL CHECK (part_type IN ('text','reasoning','tool','openui','error')),
  content     JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (message_id, ordinal)
);

ALTER TABLE messages ADD COLUMN status TEXT NOT NULL DEFAULT 'completed'
  CHECK (status IN ('pending','streaming','completed','failed','interrupted'));
ALTER TABLE messages ADD COLUMN model_provider TEXT;
ALTER TABLE messages ADD COLUMN model_id TEXT;
ALTER TABLE messages ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1;
CREATE UNIQUE INDEX messages_opencode_idx ON messages(session_id, opencode_message_id)
  WHERE opencode_message_id IS NOT NULL;
