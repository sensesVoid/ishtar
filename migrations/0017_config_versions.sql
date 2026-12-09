-- EXT-02: generic configuration versioning and rollback.
-- Additive only; does not touch applied 0001-0016. LF endings.
--
-- `config_versions` holds one immutable, secret-scrubbed snapshot per
-- configuration write for workflow / schedule / project / settings.
-- Agent snapshots stay in `agent_versions` (EXT-02 only exposes them
-- through the unified read model; the CHECK below keeps agent rows
-- out of this table so history is never duplicated).
-- `scheduled_jobs.version` and `projects.version` are the per-entity
-- optimistic-concurrency tokens (workflows/agents already had one);
-- every config write bumps the token and appends exactly one row.
-- Telemetry does not: `next_run_at`, `last_run_at`, run rows and
-- checkpoints never append a snapshot or bump the version.
--
-- Backfill: one snapshot per pre-existing entity at its current
-- version (workflows) or version 1 (schedules/projects/settings),
-- actor 'system', scrubbed by the recursive helper below (dropped
-- after use). The helper mirrors the Rust predicate in
-- `config_version_service::is_secret_config_key`; `secret_ref` /
-- `secret_refs` references are preserved.

CREATE TABLE config_versions (
  id          UUID PRIMARY KEY,
  entity_type TEXT NOT NULL CHECK (entity_type IN ('workflow', 'schedule', 'project', 'settings')),
  entity_id   TEXT NOT NULL,
  version     INTEGER NOT NULL CHECK (version >= 1),
  snapshot    JSONB NOT NULL,
  actor       TEXT NOT NULL CHECK (char_length(actor) BETWEEN 1 AND 120),
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (entity_type, entity_id, version)
);

CREATE INDEX config_versions_entity_idx
  ON config_versions (entity_type, entity_id, version DESC);

ALTER TABLE scheduled_jobs ADD COLUMN version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1);
ALTER TABLE projects ADD COLUMN version INTEGER NOT NULL DEFAULT 1 CHECK (version >= 1);

CREATE OR REPLACE FUNCTION scrub_config_jsonb(v JSONB) RETURNS JSONB
LANGUAGE plpgsql IMMUTABLE AS $$
DECLARE
  out JSONB;
  k TEXT;
  item JSONB;
  elem JSONB;
  ord INTEGER;
  lower_key TEXT;
  is_secret BOOLEAN;
  is_ref BOOLEAN;
BEGIN
  CASE jsonb_typeof(v)
    WHEN 'object' THEN
      out := '{}'::jsonb;
      FOR k, item IN SELECT * FROM jsonb_each(v)
      LOOP
        lower_key := lower(k);
        is_ref :=
          (lower_key = 'secret_ref' OR lower_key = 'secret_refs'
           OR right(lower_key, 11) = '_secret_ref'
           OR right(lower_key, 12) = '_secret_refs');
        is_secret := NOT is_ref AND (
            lower_key IN (
              '_execution_token', 'execution_token', 'password', 'passwd', 'pwd',
              'secret', 'api_key', 'apikey', 'authorization', 'auth_token',
              'access_token', 'refresh_token', 'id_token', 'client_secret',
              'private_key', 'connection_string', 'database_url', 'db_url',
              'credential', 'credentials', 'bearer', 'bearer_token', 'token')
            OR right(lower_key, 6) = '_token'
            OR lower_key LIKE '%password%'
            OR lower_key LIKE '%passwd%'
            OR lower_key LIKE '%api_key%'
            OR lower_key LIKE '%apikey%'
            OR lower_key LIKE '%secret%'
            OR lower_key LIKE '%credential%'
            OR lower_key LIKE '%authorization%'
            OR lower_key LIKE '%private_key%'
            OR lower_key LIKE '%access_token%'
            OR lower_key LIKE '%refresh_token%'
            OR lower_key LIKE '%client_secret%'
            OR lower_key LIKE '%connection_string%'
            OR lower_key LIKE '%database_url%'
            OR lower_key LIKE '%execution_token%'
            OR lower_key LIKE '%bearer_token%');
        IF is_secret THEN
          CONTINUE;
        END IF;
        out := out || jsonb_build_object(k, scrub_config_jsonb(item));
      END LOOP;
      RETURN out;
    WHEN 'array' THEN
      out := '[]'::jsonb;
      FOR elem, ord IN SELECT value, ordinality FROM jsonb_array_elements(v) WITH ORDINALITY AS t(value, ordinality)
      LOOP
        out := out || jsonb_build_array(scrub_config_jsonb(elem));
      END LOOP;
      RETURN out;
    ELSE
      RETURN v;
  END CASE;
END;
$$;

INSERT INTO config_versions (id, entity_type, entity_id, version, snapshot, actor, created_at)
SELECT gen_random_uuid(), 'workflow', w.id::text, w.version,
       scrub_config_jsonb(jsonb_build_object(
         'id', w.id,
         'project_id', w.project_id,
         'name', w.name,
         'description', w.description,
         'definition', w.definition,
         'status', w.status)),
       'system', w.created_at
FROM workflows w;

INSERT INTO config_versions (id, entity_type, entity_id, version, snapshot, actor, created_at)
SELECT gen_random_uuid(), 'schedule', j.id::text, 1,
       scrub_config_jsonb(jsonb_build_object(
         'id', j.id,
         'project_id', j.project_id,
         'name', j.name,
         'cron', j.cron,
         'timezone', j.timezone,
         'starts_at', CASE WHEN j.starts_at IS NULL THEN NULL
                           ELSE to_char(j.starts_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') END,
         'ends_at', CASE WHEN j.ends_at IS NULL THEN NULL
                         ELSE to_char(j.ends_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') END,
         'agent_id', j.agent_id,
         'objective', j.objective,
         'success_criteria', j.success_criteria,
         'budget', j.budget,
         'enabled', j.enabled,
         'misfire_policy', j.misfire_policy,
         'retry_policy', j.retry_policy)),
       'system', j.created_at
FROM scheduled_jobs j;

INSERT INTO config_versions (id, entity_type, entity_id, version, snapshot, actor, created_at)
SELECT gen_random_uuid(), 'project', p.id::text, 1,
       scrub_config_jsonb(jsonb_build_object(
         'id', p.id,
         'name', p.name,
         'description', p.description,
         'instructions', p.instructions,
         'status', p.status,
         'metadata', p.metadata)),
       'system', p.created_at
FROM projects p;

INSERT INTO config_versions (id, entity_type, entity_id, version, snapshot, actor, created_at)
SELECT gen_random_uuid(), 'settings', 'settings', 1,
       scrub_config_jsonb(
         (SELECT COALESCE(jsonb_object_agg(s.key, s.value), '{}'::jsonb) FROM settings s)),
       'system', now()
WHERE EXISTS (SELECT 1 FROM settings);

DROP FUNCTION scrub_config_jsonb(JSONB);
