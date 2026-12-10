# Monitoring: metrics, readiness, audit verification (EXT-06)

## Endpoints

| Route | Auth | Purpose |
|---|---|---|
| `GET /api/v1/health` | none | Liveness only; never touches dependencies. |
| `GET /api/v1/ready` | none | Readiness: DB (hard gate), OpenCode, Mem_Gods memory, worker heartbeat, artifact store. |
| `GET /api/v1/metrics` | bearer | Prometheus text exposition (`text/plain; version=0.0.4; charset=utf-8`). |
| `GET /api/v1/audit/verify` | bearer | Recompute the audit hash chain; report the first mismatch. |

There is no `/system/*` namespace; these extend the FND-02 routes.

### Readiness semantics

- Primary (Postgres) failure/timeout → `503 unavailable`.
- Otherwise `200`: status is `degraded` when memory is
  degraded/unavailable, or the OpenCode / artifact-store components
  report degraded; `ok` otherwise. Worker degradation alone does
  **not** change the status (AUT-02) — it is reported in the
  `worker` field.
- Fields appear only when the component is wired:
  `memory` (+ `memory_detail`), `worker`, `opencode`,
  `artifact_store`, each `"ok"` or `"degraded"` (memory:
  `"healthy"`/`"degraded"`/`"unavailable"`).
- Every component probe is bounded by the same 2 s timeout as the
  primary check; a timeout reports that component degraded
  (OpenCode/artifact) or memory degraded, never a hang.

## Metrics series

All series carry the `ishtar_` prefix. Labels are bounded
cardinality — normalized route templates, numeric status + class,
DB enum values — and never contain raw ids, query strings,
prompts, payloads, or secrets.

| Family | Labels | Source |
|---|---|---|
| `ishtar_http_requests_total` | `route`, `status`, `status_class`, `method` | middleware over every request, auth rejections included |
| `ishtar_http_request_duration_seconds` (histogram: `_bucket{le}`, `_count`, `_sum`) | same | same; buckets 0.005s…10s + `+Inf` |
| `ishtar_tasks`, `ishtar_tasks_total` | `status` | `tasks` counts |
| `ishtar_scheduler_due`, `ishtar_scheduled_jobs_due` | — | enabled jobs with `next_run_at <= now()` |
| `ishtar_scheduler_claimed` | — | `job_runs` currently `running` |
| `ishtar_scheduler_failed` | — | `job_runs` in `failed` |
| `ishtar_job_runs` | `status` | `job_runs` counts |
| `ishtar_tool_calls_total` | `tool_key`, `status`, `risk` | `tool_calls` counts |
| `ishtar_memory_recall_total`, `ishtar_memory_recall_failures_total`, `ishtar_memory_recall_latency_seconds_{count,sum}`, `ishtar_memory_recall_duration_seconds_{count,sum}` | — | in-process recall counters (API chat path) |
| `ishtar_opencode_requests_total`, `ishtar_opencode_errors_total`, `ishtar_opencode_request_duration_seconds_{count,sum}` | — | in-process OpenCode gateway counters |
| `ishtar_artifact_bytes`, `ishtar_artifacts_bytes`, `ishtar_artifact_count`, `ishtar_artifacts` | — | live artifacts (`deleted_at IS NULL`) |
| `ishtar_worker_heartbeat_age_seconds` | — | seconds since newest heartbeat; omitted when none exists |

Route labels come from Axum's matched route template when present,
else the raw path normalized by `normalize_route` (UUID/numeric/
overlong segments → `{id}`, query stripped, ≤256 chars). The HTTP
registry caps distinct series at 1024 and collapses further routes
to `overflow`.

In-process series are always served. Database series come from the
wired metrics source (`PgMetricsRepository`); when it is unwired or
a query fails, the DB families are omitted and a scrubbed warning is
logged — they are never faked. Note the recall counters cover the
API chat path (the shared instance in `AppState`); other
`MemoryContextService` constructions without `with_metrics` record
nothing.

## Audit hash chain

Migration `0021_audit_chain` adds `prev_hash`/`hash` plus a unique
partial index on `hash`. Definition:

```text
hash_n = sha256(hash_{n-1} || canonical_json(row_n))   (lowercase hex)
```

- `row_n` is exactly the stored content: `id` (lowercase UUID),
  `actor_type`, `actor_id`, `action`, `target_type`, `target_id`,
  `payload`, `created_at` (RFC 3339, microsecond `Z`).
- `canonical_json`: object keys sorted recursively, no whitespace,
  `serde_json` string/number rendering, array order preserved.
- The first chained row has `prev_hash = NULL` and hashes against
  the empty string.
- Rows written before the chain keep `hash = prev_hash = NULL` and
  are a tolerated legacy prefix.
- Every append (`PgAuditRepository`, approvals, memory-admin — the
  only three `audit_logs` writers) runs through one helper: take
  `pg_advisory_xact_lock`, find the chain tip, scrub the payload
  (secret keys dropped recursively + secret-shaped text masked),
  stamp `created_at` *inside* the lock, insert — all in the caller's
  transaction. Concurrent writers therefore serialize onto one
  valid chain.
- Verification recomputes from the **stored** payload verbatim
  (scrubbing happens once, at append), in `(created_at, id)` order,
  and reports the first break: missing hash, `prev_hash` mismatch,
  or hash mismatch.

`GET /api/v1/audit/verify` returns
`{ok, checked, legacy_prefix_count, chained_count, total, first_mismatch?}`
where `first_mismatch` is `{id, expected_hash, actual_hash,
expected_prev_hash, actual_prev_hash, reason}` — never payloads.
Without a wired audit repository it returns 503.

## Logs

- Requests run inside an `http.request` span carrying
  `request_id`; handlers add `task_id`/`execution_id`/`agent_id`
  fields where applicable (existing call sites). Log statements
  carry ids/codes/counts — no prompt text, payloads, or secrets by
  convention.
- Defense in depth: the tracing writer scrubs every formatted chunk
  with the same free-text masking (`Bearer …`, `key=value`,
  `password: …`, execution tokens, master keys, URL passwords), so
  even an error string echoing a secret cannot reach stdout/logs.
  The audit payload scrubber applies the same masking plus
  recursive secret-key removal (`api_key`, `password`, `secret`,
  `authorization`, `_execution_token`, `ciphertext`, `nonce`,
  `master_key`, …).

## Performance scripts

Targets (Phase 6 NFRs): API list/create p95 < 100 ms,
scheduler claim < 50 ms, recall p95 < 100 ms for 10k facts, first
load < 3 s. The scripts measure what they can measure honestly:

- `scripts/bench.ps1` — seeds a deterministic dataset via the API
  (project + agent + N tasks), measures `GET /api/v1/tasks` and
  `POST /api/v1/tasks`, reports p50/p95, exits non-zero above
  `-ThresholdP95Ms` (default 100) or on any failure. Point it at a
  scratch instance; timings include PowerShell HTTP overhead.
- `scripts/load-test.js` — Node ≥18, no dependencies. Defaults:
  20 users × 5 min. Optional `--create-tasks` (unique
  `Idempotency-Key` per attempt; duplicate task ids fail) and
  `--sse` (one `/api/v1/events` stream held open; early close
  fails). Exits non-zero on any 5xx, > `--max-errors`, duplicates,
  dropped SSE, or RSS growth beyond `--max-memory-growth-mb`.

Run bench/load only against scratch instances with their own
database and data directory.
