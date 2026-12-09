-- EXT-03: external MCP server management (ISHTAR as MCP client).
-- Additive only; does not touch applied 0001-0017. LF endings.
-- Renumbered from the plan's 0017_mcp: actual applied tail was 0017.
--
-- `mcp_servers.config` holds transport configuration with secret
-- *references* only (`secret_ref` names) — never secret values; raw
-- tokens/passwords are rejected by the Rust config validation before
-- insert. `version` is the optimistic-concurrency token bumped only
-- by operator config updates (PUT/PATCH); status/capability telemetry
-- (connect/discover/health) never bumps it.
-- `capabilities` is the last scrubbed discovery snapshot (tools with
-- schemas, resources, prompts); generated `tools` rows for a server
-- use handler 'mcp' and keys `mcp.<server_slug>.<tool_slug>`.
-- `tool_calls.server_name` attributes every recorded call: built-in
-- gateway calls keep the default 'ishtar'; external MCP calls store
-- the configured server name. Existing scrubbed args/result/error,
-- approval linkage and risk columns are untouched.

CREATE TABLE mcp_servers (
  id           UUID PRIMARY KEY,
  name         TEXT NOT NULL UNIQUE,
  transport    TEXT NOT NULL CHECK (transport IN ('stdio', 'http')),
  config       JSONB NOT NULL,
  status       TEXT NOT NULL DEFAULT 'disabled'
               CHECK (status IN ('disabled', 'connecting', 'connected', 'failed', 'needs_auth')),
  capabilities JSONB NOT NULL DEFAULT '{}'::jsonb,
  last_error   TEXT,
  version      INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1),
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);

ALTER TABLE tool_calls ADD COLUMN server_name TEXT NOT NULL DEFAULT 'ishtar';

CREATE INDEX tool_calls_server_name_idx
  ON tool_calls (server_name, started_at DESC);
