-- EXT-06: audit hash chain. Additive only; does not touch applied
-- 0001-0020. LF endings.
--
-- `prev_hash`/`hash` stay NULL on rows written before this migration;
-- verification treats that leading NULL run as an unchained legacy
-- prefix and starts the chain at the first row with a hash (whose
-- `prev_hash` is NULL, hashed against the empty string).
-- `hash_n = sha256(hash_{n-1} || canonical_json(row_n))`.
-- The unique index enforces one row per hash. The `prev_hash` index
-- backs the chain-tip lookup taken under the advisory lock on append.

ALTER TABLE audit_logs ADD COLUMN prev_hash TEXT;
ALTER TABLE audit_logs ADD COLUMN hash TEXT;
CREATE UNIQUE INDEX audit_logs_hash_idx ON audit_logs(hash)
  WHERE hash IS NOT NULL;
CREATE INDEX audit_logs_prev_hash_idx ON audit_logs(prev_hash)
  WHERE prev_hash IS NOT NULL;
