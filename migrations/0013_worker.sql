-- AUT-02: worker heartbeats for readiness reporting.
-- Additive only; does not touch applied 0001-0012. LF endings.
--
-- One row per live worker process, refreshed every 10 s while the
-- worker runs (`status = 'ok'`), flipped to `'stopping'` on graceful
-- shutdown. `GET /api/v1/ready` reports the worker healthy when any
-- row has `last_seen` within 30 s and `status <> 'stopping'`.

CREATE TABLE worker_heartbeats (
  worker_id  TEXT PRIMARY KEY,
  status     TEXT NOT NULL,
  started_at TIMESTAMPTZ NOT NULL,
  last_seen  TIMESTAMPTZ NOT NULL
);
