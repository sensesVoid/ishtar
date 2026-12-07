-- AGT-05: permission engine + exact-payload approvals.
-- Additive only; does not touch applied 0001-0010. LF endings.
--
-- `approvals`: one exact-payload human approval. `payload` stores the
-- full exact call payload (MCP `args`, plus safe `target`/request
-- metadata only when needed); `_execution_token` is recursively
-- scrubbed before anything is recorded. `payload_hash` binds canonical
-- `{agent_id, task_id, tool, args, target}` SHA-256 hex. No
-- `approve_always`. Status: pending / approved / rejected / expired.
-- Risk: low / medium / high / critical.
--
-- `permissions`: explicit policy rows. Effects allow / deny / ask.
-- Agents can narrow, never broaden instance policy. No permission
-- changes, plugin/tool installation, external messages, agent
-- self-grant. `shell.exec` stays disabled.

CREATE TABLE approvals (
  id                UUID PRIMARY KEY,
  task_id           UUID NOT NULL REFERENCES tasks(id) ON DELETE CASCADE,
  execution_id      UUID REFERENCES executions(id) ON DELETE CASCADE,
  tool_call_id      UUID REFERENCES tool_calls(id) ON DELETE SET NULL,
  action            TEXT NOT NULL CHECK (char_length(action) BETWEEN 1 AND 200),
  payload_hash      TEXT NOT NULL CHECK (payload_hash ~ '^[0-9a-f]{64}$'),
  payload           JSONB NOT NULL,
  target            TEXT CHECK (target IS NULL OR char_length(target) BETWEEN 1 AND 4096),
  risk              TEXT NOT NULL CHECK (risk IN ('low','medium','high','critical')),
  status            TEXT NOT NULL DEFAULT 'pending'
                    CHECK (status IN ('pending','approved','rejected','expired')),
  requested_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  decided_at        TIMESTAMPTZ,
  decided_by        TEXT CHECK (decided_by IS NULL OR char_length(decided_by) BETWEEN 1 AND 200),
  reason            TEXT CHECK (reason IS NULL OR char_length(reason) BETWEEN 1 AND 2000),
  expires_at        TIMESTAMPTZ NOT NULL,
  -- request metadata (only when needed)
  native            BOOLEAN NOT NULL DEFAULT false,
  mcp               BOOLEAN NOT NULL DEFAULT false,
  channel           TEXT CHECK (channel IS NULL OR char_length(channel) BETWEEN 1 AND 64),
  request_id        TEXT CHECK (request_id IS NULL OR char_length(request_id) BETWEEN 1 AND 200),
  opencode_session_id TEXT CHECK (opencode_session_id IS NULL OR char_length(opencode_session_id) BETWEEN 1 AND 512),
  -- for payload_hash recomputation + event payloads
  agent_id          UUID,   -- set at creation; falls back to tasks.agent_id
  tool_key          TEXT CHECK (tool_key IS NULL OR char_length(tool_key) BETWEEN 1 AND 200),
  request_metadata  JSONB NOT NULL DEFAULT '{}'::jsonb
);

CREATE INDEX approvals_task_idx ON approvals(task_id, requested_at DESC);
CREATE INDEX approvals_status_requested_idx ON approvals(status, requested_at DESC, id DESC);
CREATE INDEX approvals_status_expires_idx ON approvals(status, expires_at) WHERE status = 'pending';
CREATE INDEX approvals_execution_idx ON approvals(execution_id, requested_at);
CREATE INDEX approvals_payload_hash_idx ON approvals(payload_hash);
CREATE UNIQUE INDEX approvals_native_request_unique
  ON approvals(opencode_session_id, request_id)
  WHERE native AND request_id IS NOT NULL AND opencode_session_id IS NOT NULL;

CREATE TABLE permissions (
  id            UUID PRIMARY KEY,
  agent_id      UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  resource_type TEXT NOT NULL CHECK (char_length(resource_type) BETWEEN 1 AND 200),
  resource_id   TEXT CHECK (resource_id IS NULL OR char_length(resource_id) BETWEEN 1 AND 4096),
  action        TEXT NOT NULL CHECK (char_length(action) BETWEEN 1 AND 200),
  effect        TEXT NOT NULL CHECK (effect IN ('allow','deny','ask')),
  created_at    TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX permissions_agent_idx ON permissions(agent_id, resource_type, action);
CREATE UNIQUE INDEX permissions_unique
  ON permissions(agent_id, resource_type, COALESCE(resource_id, ''), action);
