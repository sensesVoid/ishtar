-- AGT-02: tool registry projection and agent tool assignments.
-- The `tools` table is a projection of the in-code built-in registry
-- (`ishtar-tools` registers built-ins at startup; registration never
-- grants permission). `agent_tools` is the deny-by-default assignment
-- seam AGT-01 reserved: a tool must be assigned (and enabled) before
-- the AGT-03 execution gate can dispatch it.

CREATE TABLE tools (
  id            UUID PRIMARY KEY,
  key           TEXT NOT NULL UNIQUE,
  name          TEXT NOT NULL,
  description   TEXT NOT NULL,
  input_schema  JSONB NOT NULL,
  output_schema JSONB NOT NULL,
  risk          TEXT NOT NULL CHECK (risk IN ('low','medium','high','critical')),
  handler       TEXT NOT NULL,
  timeout_ms    INTEGER NOT NULL DEFAULT 30000 CHECK (timeout_ms >= 0),
  enabled       BOOLEAN NOT NULL DEFAULT true,
  created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX tools_enabled_key_idx ON tools (enabled, key);

CREATE TABLE agent_tools (
  agent_id UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  tool_id  UUID NOT NULL REFERENCES tools(id) ON DELETE CASCADE,
  config   JSONB NOT NULL DEFAULT '{}'::jsonb
           CHECK (jsonb_typeof(config) = 'object'),
  enabled  BOOLEAN NOT NULL DEFAULT true,
  PRIMARY KEY (agent_id, tool_id)
);

CREATE INDEX agent_tools_tool_idx ON agent_tools (tool_id);
