-- EXT-05: encrypted credentials and connections.
-- Additive only; does not touch applied 0001-0019. LF endings.
-- Renumbered from the plan's 0019_connections: actual applied tail was 0019_plugins.
--
-- `credentials` holds only ChaCha20-Poly1305 ciphertext + random
-- 12-byte nonce + key version (never plaintext). `connections.config`
-- is scrubbed before storage and never holds raw secret values;
-- `secret_ref` points at the credential row (or NULL) and is
-- server-side only (the API exposes `secret_configured`, never the
-- reference, ciphertext, or plaintext). Deleting a credential
-- nulls referencing connections (FK ON DELETE SET NULL).

CREATE TABLE credentials (
  id           UUID PRIMARY KEY,
  name         TEXT NOT NULL UNIQUE,
  ciphertext   BYTEA NOT NULL,
  nonce        BYTEA NOT NULL,
  key_version  INTEGER NOT NULL DEFAULT 1 CHECK (key_version >= 1),
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  rotated_at   TIMESTAMPTZ
);

CREATE TABLE connections (
  id         UUID PRIMARY KEY,
  provider   TEXT NOT NULL,
  name       TEXT NOT NULL,
  config     JSONB NOT NULL DEFAULT '{}'::jsonb,
  secret_ref UUID REFERENCES credentials(id) ON DELETE SET NULL,
  status     TEXT NOT NULL DEFAULT 'disabled'
             CHECK (status IN ('disabled', 'connected', 'failed', 'needs_auth')),
  health     JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (provider, name)
);

CREATE INDEX connections_provider_name_idx ON connections (provider, name);
CREATE INDEX credentials_key_version_idx ON credentials (key_version);
