-- EXT-04: plugin lifecycle and WASM sandbox registry.
-- Additive only; does not touch applied 0001-0018. LF endings.
-- Renumbered from the plan's 0018_plugins: actual applied tail was 0018_mcp.
--
-- One row per plugin (key, version). `manifest` is the validated,
-- secret-free plugin manifest; `config` holds only the operator's
-- scrubbed, schema-validated configuration (never secret values).
-- `checksum` is the SHA-256 hex digest of the installed
-- `plugin.wasm`, re-verified before enable and before every call;
-- `bundle_path` is the server-side install directory under
-- ISHTAR_DATA_DIR/plugins/<key>/<version>/ (never serialized by the
-- API). `row_version` is the optimistic-concurrency token bumped by
-- config writes only. Uninstall keeps the row (status 'uninstalled')
-- plus all `tool_calls` audit rows; it removes only the bundle and
-- the generated `tools` projection rows.

CREATE TABLE plugins (
  id                 UUID PRIMARY KEY,
  key                TEXT NOT NULL,
  version            TEXT NOT NULL,
  name               TEXT NOT NULL,
  manifest           JSONB NOT NULL,
  status             TEXT NOT NULL DEFAULT 'discovered'
                     CHECK (status IN ('discovered', 'installed', 'configured',
                       'enabled', 'disabled', 'uninstalled')),
  checksum           TEXT NOT NULL DEFAULT '',
  checksum_algorithm TEXT NOT NULL DEFAULT 'sha256',
  bundle_path        TEXT,
  config             JSONB NOT NULL DEFAULT '{}'::jsonb,
  last_error         TEXT,
  row_version        INTEGER NOT NULL DEFAULT 1 CHECK (row_version >= 1),
  installed_at       TIMESTAMPTZ,
  created_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at         TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (key, version)
);

CREATE INDEX plugins_key_idx ON plugins (key, version DESC);
CREATE INDEX plugins_status_idx ON plugins (status);
