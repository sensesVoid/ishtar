-- GUI-06: persisted generated interfaces. output_mode records whether an
-- assistant turn was requested as plain text or OpenUI Lang; message_parts
-- metadata carries the registry hash / parse status an `openui` part was
-- validated and rendered against (pinned registry 1.1.0,
-- sha256:b2384298b7710a88faa22b5dafc480dad2c1079419697b0ef0e080cd5a9b44b8).
ALTER TABLE messages ADD COLUMN output_mode TEXT NOT NULL DEFAULT 'text'
  CHECK (output_mode IN ('text', 'openui'));
ALTER TABLE message_parts ADD COLUMN metadata JSONB NOT NULL DEFAULT '{}'::jsonb;
CREATE INDEX message_parts_type_idx ON message_parts(part_type);
