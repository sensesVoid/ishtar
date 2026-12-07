# ISHTAR v1 — Architecture and Program Strategy

**Status:** Draft for approval
**Parent:** `README.md`
**Spec:** `PRD.md.txt`

---

## 1. What v1 must prove

ISHTAR v1 is successful when a single user can:

1. Open a workspace and chat with any model available through OpenCode.
2. Organise work into projects, sessions, and artifacts.
3. Ask for a generated interface and use it.
4. Give an agent an objective; the agent retrieves memory, plans, uses
   authorised tools, asks for approval when required, and produces an artifact.
5. Inspect everything that happened, restart the application, and still find
   the task, events, approval, and artifact.
6. Schedule a recurring task that runs without a browser.

The product principle is the acceptance test: ISHTAR must help get the work
done, not merely describe what could be done.

---

## 2. Build strategy

1. **Walking skeleton first.** Phase 0 ships browser → API → Postgres → SSE →
   browser. No feature is built on a layer that has never run.
2. **Vertical slices, not folder completion.** Every work package ends with a
   user-visible or operator-visible capability and a gate demo.
3. **Contract-first seams.** Domain ports and wire contracts are written before
   adapters. The expensive interfaces are `MemoryPort`, `ModelGateway`,
   `ToolExecutor`, `EventSink`, and `TaskStore`.
4. **One source of truth per concern.**
   - Postgres owns ISHTAR state.
   - Mem_Gods owns memory and skill definitions.
   - OpenCode owns provider credentials and the inner model/tool loop.
   - The filesystem owns artifact bytes.
5. **Deny by default.** No tool, plugin, MCP server, or model action is
   available until explicitly assigned and permitted.
6. **Persist before broadcast.** A critical state change is committed and its
   event is durable before any browser sees it.
7. **No premature distribution.** One API process, one worker process, one
   Postgres. No queue, no Kubernetes, no microservices in v1.
8. **Every phase leaves the system runnable.** Feature flags hide incomplete
   surfaces; `main` never depends on a half-migrated database.

---

## 3. System context

```text
┌─────────────────────────────────────────────────────────────────────┐
│ Browser                                                             │
│ React 19 + Vite + Tailwind + shadcn/ui + TanStack Query + Zustand   │
│ OpenUI renderer (approved component registry only)                  │
└───────────────┬─────────────────────────────────────────────────────┘
                │ HTTPS/JSON + SSE
┌───────────────▼─────────────────────────────────────────────────────┐
│ ISHTAR API (Axum)                                                   │
│ auth · validation · REST · SSE · OpenUI action gateway              │
└───┬───────────────┬──────────────────┬──────────────────┬───────────┘
    │               │                  │                  │
    │ SQLx          │ HTTP             │ JSON-RPC/stdio    │ filesystem
┌───▼──────────┐ ┌──▼──────────────┐ ┌─▼───────────────┐ ┌▼──────────┐
│ PostgreSQL 16│ │ OpenCode server │ │ Mem_Gods sidecar│ │ Artifacts │
│ system of    │ │ models, sessions│ │ SQLite + HDC    │ │ content-  │
│ record       │ │ inner tool loop │ │ vectors         │ │ addressed │
└───▲──────────┘ └─────────────────┘ └─────────────────┘ └───────────┘
    │
    │ claim jobs / write state / append events
┌───┴─────────────────────────────────────────────────────────────────┐
│ ISHTAR Worker                                                       │
│ scheduler · task orchestrator · tool executor · artifact capture    │
└─────────────────────────────────────────────────────────────────────┘
```

The API and worker are separate processes built from the same crates. Both use
the same Postgres, OpenCode, Mem_Gods, and artifact adapters. The API never
runs long tasks inline; it creates a task and returns. The worker claims it.

---

## 4. Components and crate ownership

The PRD crate list is the target. Crates are introduced when first used, not
all at once, so Phase 0 does not carry empty compile units.

| Crate | Introduced | Responsibility | Depends on |
|---|---|---|---|
| `ishtar-domain` | 0 | Pure entities, value objects, status enums, domain errors | serde, uuid, chrono, thiserror |
| `ishtar-protocol` | 0 | Wire DTOs, event envelope, SSE payloads, OpenAPI types | serde, uuid, chrono |
| `ishtar-core` | 0 | Use cases and ports (traits); validation; policy interfaces | domain, protocol, async-trait |
| `ishtar-database` | 0 | SQLx repositories, migrations, outbox, idempotency | core, domain, sqlx |
| `ishtar-events` | 0 | Durable event append, fan-out, SSE replay | core, database |
| `ishtar-api` | 0 | Axum router, handlers, auth extractor, error mapping, SSE | core, protocol, events |
| `apps/api` | 0 | Composition root and HTTP binary (`ishtar-server`) | all adapters |
| `apps/worker` | 0 | Worker composition root (starts as health-only stub) | all adapters |
| `ishtar-models` | 1 | OpenCode HTTP adapter: providers, models, sessions, prompts, events | core, reqwest |
| `ishtar-artifacts` | 1 | Filesystem content store and metadata service | core, database |
| `ishtar-security` | 6 | Secret encryption, redaction, sandbox helpers; bearer auth stays in `ishtar-api` | core |
| `ishtar-openui` | 2 | Library spec loading, prompt generation, action validation | core, protocol |
| `ishtar-memory` | 3 | Mem_Gods sidecar supervisor and adapter | core, database |
| `ishtar-agents` | 4 | Agent configuration, versioning, skill-reference resolution | core, database |
| `ishtar-tools` | 4 | Tool registry, JSON Schema validation, built-in tools | core |
| `ishtar-approvals` | 4 | Approval policy, binding, decisions, audit | core, database |
| `ishtar-orchestrator` | 4 | Task state machine, OpenCode session mapping, execution loop | agents, tools, memory, approvals |
| `ishtar-scheduler` | 5 | Cron parsing, due-job claiming, misfire/retry policy | core, database |
| `ishtar-workflows` | 5 | Workflow DAG, checkpoints, step execution | orchestrator |
| `ishtar-mcp` | 4 | ISHTAR MCP tool gateway (server); external MCP client manager added in Phase 6 | tools |
| `ishtar-plugins` | 6 | Plugin manifest, lifecycle, WASM sandbox | security, tools |

`ishtar-core` must not depend on any adapter. `ishtar-api` wires concrete
adapters into services. `ishtar-domain` has no I/O and no SQLx.

Repository layout:

```text
apps/
  api/                     # ishtar-server binary
  worker/                  # ishtar-worker binary
crates/
  ishtar-domain/
  ishtar-protocol/
  ishtar-core/
  ishtar-database/
  ishtar-events/
  ishtar-api/
  ishtar-models/
  ishtar-artifacts/
  ishtar-security/
  ishtar-openui/
  ishtar-memory/
  ishtar-agents/
  ishtar-tools/
  ishtar-approvals/
  ishtar-orchestrator/
  ishtar-scheduler/
  ishtar-workflows/
  ishtar-mcp/
  ishtar-plugins/
apps/web/                  # React application
integrations/
  mem-gods/                # sidecar + pinned dependency notes
  opencode/                # contract fixtures and dev scripts
migrations/                # SQLx migrations
contracts/                 # OpenUI spec, event schemas, fixtures
infrastructure/
  docker-compose.yml
scripts/
docs/
tests/
  e2e/
  fixtures/
Cargo.toml
pnpm-workspace.yaml
package.json
rust-toolchain.toml
README.md
```

---

## 5. Architecture decisions

### ADR-001 — Modular monolith plus one worker

**Decision:** One Rust workspace, one API process, one worker process, one
Postgres. Modules are crates with explicit ports, not network services.

**Why:** The PRD forbids premature distribution. A second process is needed
only because scheduling and agent execution must survive the browser and must
not block HTTP.

**Consequences:** Both binaries share crates. A bug in a shared adapter affects
both; adapter tests are mandatory. Scaling later means adding worker replicas
with `FOR UPDATE SKIP LOCKED`, not redesigning the domain.

### ADR-002 — OpenCode runs the inner loop; ISHTAR is the control plane

**Decision:** ISHTAR does not call model providers directly and does not
reimplement the token/tool loop. `ishtar-models` talks to a pinned OpenCode
server over its HTTP API.

- **Chat:** an ISHTAR session maps 1:1 to an OpenCode session. ISHTAR sends
  `POST /api/session/{id}/prompt`, consumes `GET /api/event`, and mirrors
  message projections.
- **Agent execution:** the orchestrator creates a dedicated OpenCode session
  per execution, sends a compiled prompt (agent instructions + memory packet +
  compact skill index + objective + success criteria), and lets OpenCode run
  the turn/tool loop. ISHTAR observes `session.execution.*`, `session.tool.*`,
  `session.text.*`, and `permission.*` events.
- **ISHTAR tools:** exposed to OpenCode through an ISHTAR MCP endpoint. This
  keeps execution, audit, and approval inside ISHTAR for tools ISHTAR owns.
- **Approvals:** ISHTAR answers OpenCode `permission.asked` requests only after
  its own policy engine and, when required, the user approves. The approval is
  bound to the exact tool input hash.

**Why:** OpenCode is the supported model gateway and already has provider
credentials, model discovery, streaming, tools, MCP, permissions, and
subagents. Reimplementing that in Rust would duplicate credentials and delay
the product. ISHTAR's value is the outer lifecycle, policy, memory, artifacts,
and observability.

**Consequences:**
- OpenCode is a critical dependency; pin `2.4.x` and wrap every endpoint in
  `ishtar-models`. Contract fixtures are recorded and tested.
- ISHTAR's task state is authoritative for the outer lifecycle. OpenCode's
  session state is authoritative for the inner turn.
- If OpenCode's inner loop becomes limiting, the `ModelGateway` port allows a
  future native loop without changing the task domain.

**Assumed for planning. Confirm before Phase 4.**

### ADR-003 — Mem_Gods is the memory owner; ISHTAR uses a sidecar

**Decision:** Mem_Gods owns facts, episodes, agent state, skills, and vectors.
ISHTAR never copies a skill body into Postgres. `ishtar-memory` supervises a
Python 3.12 sidecar that imports the installed `mem_gods` package and exposes
JSON-RPC over stdio:

```text
recall(scope, query, budget) -> { items, provenance, tokens }
remember(scope, text, kind, source) -> { id }
correct(scope, table, id, patch, actor) -> { id }
archive(scope, table, id, actor) -> { ok }
skills.list(scope) -> [{ id, name, trigger_keys, version, retired }]
skills.get(scope, id) -> { id, name, body, version, retired }
health() -> { ok, schema_version, degraded }
```

**Why:** The official retrieval, extraction, supersession, and HDC vector logic
is Python. Reimplementing it in Rust risks semantic drift. A sidecar keeps the
dependency isolated and restartable.

**Consequences:** Python is a runtime dependency from Phase 3. The sidecar is
health-checked; if it is down, memory-dependent features degrade explicitly
(503 or "memory unavailable"), never silently invent context. Tests use a fake
sidecar; one live smoke test runs against the real package.

### ADR-004 — One Mem_Gods database per scope; global skills DB

**Verified constraint:** `mem_gods` schema v1 has no `scope` column on `fact`;
the DB file is the fact scope. `skill`, `task`, and `agent_state` also live in
a DB, and `agent_state` additionally has a `scope` column.

**Decision:**
- `global` scope: `MEM_GODS_DB_ROOT/global/memory.db` — global agent state,
  global facts, and the skill catalog.
- `project` scope: `MEM_GODS_DB_ROOT/projects/<project_id>/memory.db` — facts,
  episodes, tasks, tensions for that project.
- Agent recall merges: global T0/skills + project T1 facts, deduped and
  budgeted, with provenance on every item.
- Skills are read from the global DB. Project DBs do not duplicate them.

**Why:** It matches Mem_Gods' actual scope semantics and gives project-specific
memory without inventing a scope column.

**Consequences:** Backup/export must include the whole `MEM_GODS_DB_ROOT`.
Deleting a project is a DB-file operation plus Postgres metadata. A future
move to per-project skills is a schema change in Mem_Gods, not ISHTAR.

### ADR-005 — OpenUI Lang is the wire format; TypeScript owns the registry

**Decision:** The approved component registry is defined once in
`apps/web/src/features/openui/library.ts` using
`@openuidev/react-lang` + `@openuidev/react-ui`. A build script exports:

```text
contracts/openui/library.json    # component names, prop schemas, actions
contracts/openui/prompt.md       # generated system prompt
contracts/openui/version.json    # registry hash + package versions
```

Rust embeds `library.json` and `prompt.md`, composes the generation prompt, and
validates every backend action name and payload against the JSON schema before
executing it. React renders streamed OpenUI Lang with `<Renderer>`.

**Why:** One registry, no duplicated component definitions, and the backend can
prompt and validate without running Node in production.

**Consequences:** Registry changes require `pnpm openui:export` and a CI drift
check. Only registered components and actions are legal. Raw HTML, arbitrary
JavaScript, and unregistered backend calls are rejected.

### ADR-006 — Durable event log + SSE

**Decision:** Postgres `events` is the single append-only domain log
(`seq BIGSERIAL`, `id UUID`, `type`, `aggregate_type`, `aggregate_id`,
`payload JSONB`, `created_at`). State changes and their event are written in
one transaction where possible. SSE reads from the log, supports
`Last-Event-ID` replay and heartbeat. High-volume execution events use the same
table; `execution_events` is a query projection, not a second write.

**Why:** FR-20 requires critical events to be persisted before broadcast, and
clients must recover after disconnect.

**Consequences:** Retention/partitioning is a Phase 6 task. SSE is one-way;
PTY/terminal streaming, if ever added, uses WebSockets.

### ADR-007 — Database-backed scheduler, no external queue

**Decision:** `scheduled_jobs` stores cron, timezone, window, enabled,
`next_run_at`, misfire policy, and retry policy. The worker claims due jobs with
`FOR UPDATE SKIP LOCKED`, creates a task, and advances `next_run_at` in the same
transaction. Manual runs create a task without changing the schedule.

**Why:** Single-node v1; persistent, inspectable, and simple.

**Consequences:** Multi-worker correctness relies on row locks. A future
distributed scheduler needs leader election or a real queue; the `JobSource`
port isolates that change.

### ADR-008 — Local single-user security model

**Decision:** v1 binds `127.0.0.1` by default, requires
`Authorization: Bearer <ISHTAR_AUTH_TOKEN>` on every `/api/v1` route except
health, restricts CORS to `ISHTAR_ALLOWED_ORIGIN`, encrypts secrets at rest with
ChaCha20-Poly1305 under `ISHTAR_MASTER_KEY`, and never sends secret values to a
model. Tool execution is deny-by-default.

**Why:** The PRD targets a single user and does not require multi-tenancy.
Internet exposure is not a v1 goal.

**Consequences:** The token is a local secret, not an account system. Phase 6
adds rotation, audit hardening, and an explicit "do not expose" deployment
guard. Multi-user remains a P2 architecture change.

### ADR-009 — Filesystem artifacts with a storage port

**Decision:** Artifact bytes live under
`ISHTAR_DATA_DIR/artifacts/<project_id>/<artifact_id>/v<n>/<filename>`, with
SHA-256, MIME type, size, and provenance in Postgres. A `BlobStore` port allows
an S3-compatible adapter later. Paths are generated, never user-supplied.

**Why:** Large files do not belong in Postgres; S3 is unnecessary for v1.

**Consequences:** Backup must snapshot the data directory and Postgres
consistently. GC must not delete a version referenced by a task or message.

### ADR-010 — Agent configuration ownership

**Decision:** ISHTAR owns agent definitions in Postgres (`agents`,
`agent_versions`). Skills are Mem_Gods-owned and referenced by
`skill_ids BIGINT[]`; no names, bodies, or triggers are copied. Agent versions
are immutable snapshots; `agents.version` is optimistic concurrency.

**Why:** Agent configuration is an ISHTAR product surface with permissions,
budgets, and UI. Skills are content owned by Mem_Gods.

**Consequences:** A retired or deleted skill leaves a dangling id. Writes reject
new unknown/retired ids; existing agents can still display the ref and must
replace it before the next save. OpenCode's native skill catalog is not used
for ISHTAR agents; skill bodies load only through ISHTAR's `get_skill` tool.
This is the Phase 4 detail already designed in
`2026-12-07-agent-skill-references-design.md`.

If you intend Mem_Gods `agent_state` to be the live source of agent
configuration, say so before AGT-01; the import path changes, but the task
domain does not.

---

## 6. Configuration

All configuration is environment-based and validated at startup. Missing
required values fail fast with a readable error.

| Variable | Required | Default | Purpose |
|---|---|---|---|
| `ISHTAR_ENV` | no | `dev` | `dev`, `test`, `prod` |
| `ISHTAR_BIND_ADDR` | no | `127.0.0.1:3001` | API listener |
| `ISHTAR_PUBLIC_URL` | no | `http://127.0.0.1:3001` | Links and CORS origin |
| `ISHTAR_ALLOWED_ORIGIN` | no | `http://localhost:5173` | Browser origin |
| `DATABASE_URL` | yes | — | Postgres connection |
| `ISHTAR_AUTH_TOKEN` | yes | — | Local bearer token |
| `ISHTAR_ALLOW_NON_LOOPBACK` | no | `false` | Must be `true` to bind a non-loopback address |
| `ISHTAR_RUN_MIGRATIONS` | no | `true` in dev, `false` in prod | Run SQLx migrations at startup |
| `ISHTAR_DATA_DIR` | no | `./.dev/data` | Artifacts and temp files |
| `ISHTAR_PROJECT_QUOTA_BYTES` | no | `5368709120` | Per-project artifact quota |
| `ISHTAR_ARTIFACT_RETENTION_DAYS` | no | `30` | Days before an unlinked soft-deleted artifact is purged |
| `ISHTAR_WORKER_CONCURRENCY` | no | `2` | Concurrent task executions per worker |
| `ISHTAR_MAX_CATCH_UP` | no | `10` | Maximum missed occurrences replayed by `catch_up` |
| `OPENCODE_BASE_URL` | yes | `http://127.0.0.1:4096` | OpenCode server |
| `OPENCODE_AUTH_TOKEN` | no | — | If the server requires auth |
| `OPENCODE_TIMEOUT_MS` | no | `30000` | Gateway request timeout |
| `MEM_GODS_DB_ROOT` | Phase 3 | `./.dev/memory` | Scope databases |
| `MEM_GODS_PYTHON` | Phase 3 | `python` | Sidecar interpreter |
| `MEM_GODS_SIDECAR` | Phase 3 | `integrations/mem-gods/sidecar.py` | Sidecar entrypoint |
| `MEM_GODS_TIMEOUT_MS` | Phase 3 | `10000` | Sidecar request timeout |
| `MEM_GODS_RECALL_TIMEOUT_MS` | Phase 3 | `2000` | Recall deadline; must be below the request timeout |
| `ISHTAR_MASTER_KEY` | Phase 6 | — | Secret encryption key |
| `RUST_LOG` | no | `info,ishtar=debug` | Tracing filter |

`ISHTAR_AUTH_TOKEN` and `ISHTAR_MASTER_KEY` are generated by
`scripts/init-dev.ps1` and written to `.env` (git-ignored). `.env.example`
contains placeholders only.

---

## 7. Data model map

The full DDL lives in phase plans and `migrations/`. This is the ownership map.
All tables use UUID primary keys unless noted, `created_at`/`updated_at` UTC,
and foreign keys with explicit delete behavior.

### Phase 0 — foundation

| Table | Key columns | Notes |
|---|---|---|
| `projects` | `id`, `name`, `description`, `instructions`, `status`, `archived_at` | Project is the workspace boundary |
| `sessions` | `id`, `project_id`, `title`, `opencode_session_id`, `model_provider`, `model_id`, `status`, `archived_at`, `metadata` | OpenCode id is unique |
| `messages` | `id`, `session_id`, `opencode_message_id`, `role`, `content JSONB`, `created_at` | Projection, not full transcript authority |
| `events` | `seq BIGSERIAL`, `id UUID`, `type`, `aggregate_type`, `aggregate_id`, `payload JSONB`, `created_at` | Append-only |
| `settings` | `key TEXT PK`, `value JSONB`, `updated_at` | Non-secret settings |
| `audit_logs` | `id`, `actor_type`, `actor_id`, `action`, `target_type`, `target_id`, `payload JSONB`, `created_at` | Append-only; hash chain from Phase 6 |
| `idempotency_keys` | `key TEXT PK`, `route`, `request_hash`, `response JSONB`, `created_at` | Retry safety |

Provider and model lists are fetched from OpenCode with a 60-second in-memory
cache; there is no cache table in v1.

### Phase 1 — assistant

| Table | Key columns | Notes |
|---|---|---|
| `message_parts` | `id`, `message_id`, `ordinal`, `part_type`, `content JSONB` | Text, reasoning, tool, OpenUI |
| `artifacts` | `id`, `project_id`, `name`, `kind`, `mime`, `size`, `sha256`, `current_version` | Metadata |
| `artifact_versions` | `id`, `artifact_id`, `version`, `sha256`, `storage_path`, `created_by` | Immutable |

### Phase 3 — memory

| Table | Key columns | Notes |
|---|---|---|
| `memory_scopes` | `id`, `kind`, `project_id`, `db_path`, `created_at` | Mirrors Mem_Gods DB files |
| `memory_retrievals` | `id`, `session_id`, `task_id`, `query`, `scope`, `items JSONB`, `tokens`, `created_at` | Provenance and debugging |
| `memory_corrections` | `id`, `scope`, `mem_table`, `mem_id`, `action`, `before JSONB`, `after JSONB`, `actor`, `created_at` | Audit of writes |

No facts, episodes, or skills tables. Mem_Gods owns them.

### Phase 4 — agent runtime

| Table | Key columns | Notes |
|---|---|---|
| `agents` | `id`, `name`, `description`, `role`, `instructions`, `model_provider`, `model_id`, `skill_ids BIGINT[]`, `memory_scope`, `permissions JSONB`, `limits JSONB`, `status`, `version` | `CHECK cardinality(skill_ids) <= 64` |
| `agent_versions` | `id`, `agent_id`, `version`, `snapshot JSONB`, `created_at` | Immutable |
| `tools` | `id`, `key TEXT UNIQUE`, `name`, `description`, `input_schema JSONB`, `output_schema JSONB`, `risk`, `handler`, `timeout_ms`, `enabled` | Registry |
| `agent_tools` | `agent_id`, `tool_id`, `config JSONB`, `enabled` | Assignment |
| `tasks` | `id`, `project_id`, `agent_id`, `parent_task_id`, `objective`, `success_criteria`, `plan JSONB`, `status`, `priority`, `budget JSONB`, `version`, `idempotency_key TEXT UNIQUE`, `started_at`, `ended_at`, `error JSONB` | Outer lifecycle |
| `executions` | `id`, `task_id`, `attempt`, `status`, `opencode_session_id`, `usage JSONB`, `started_at`, `ended_at` | One per attempt |
| `tool_calls` | `id`, `execution_id`, `tool_key`, `args JSONB`, `result JSONB`, `status`, `risk`, `approval_id`, `started_at`, `ended_at`, `error` | Audit |
| `approvals` | `id`, `task_id`, `execution_id`, `tool_call_id`, `action`, `payload_hash`, `payload JSONB`, `risk`, `status`, `requested_at`, `decided_at`, `decided_by`, `reason` | Bound to hash |
| `permissions` | `id`, `agent_id`, `resource_type`, `resource_id`, `action`, `effect` | Policy rows |

`execution_events` is a view:

```sql
CREATE VIEW execution_events AS
SELECT seq, id, type, aggregate_id AS execution_id, payload, created_at
FROM events
WHERE aggregate_type = 'execution';
```

### Phase 5 — automation

| Table | Key columns | Notes |
|---|---|---|
| `scheduled_jobs` | `id`, `project_id`, `name`, `cron`, `timezone`, `starts_at`, `ends_at`, `agent_id`, `objective`, `enabled`, `next_run_at`, `last_run_at`, `misfire_policy`, `retry_policy JSONB` | Cron is text; parsed and validated on write |
| `job_runs` | `id`, `job_id`, `task_id`, `scheduled_for`, `status`, `attempt`, `started_at`, `ended_at`, `error` | Unique `(job_id, scheduled_for, attempt)` |
| `workflows` | `id`, `project_id`, `name`, `definition JSONB`, `version`, `status` | DAG |
| `workflow_runs` | `id`, `workflow_id`, `task_id`, `status`, `checkpoint JSONB`, `started_at`, `ended_at` | Resumable |
| `artifact_links` | `artifact_id`, `task_id`, `execution_id`, `role` | Provenance |

### Phase 6 — extensibility

| Table | Key columns | Notes |
|---|---|---|
| `connections` | `id`, `provider`, `name`, `config JSONB`, `secret_ref`, `status`, `health JSONB` | No plaintext secrets |
| `credentials` | `id`, `name`, `ciphertext BYTEA`, `nonce BYTEA`, `key_version`, `created_at`, `rotated_at` | Encrypted |
| `mcp_servers` | `id`, `name`, `transport`, `config JSONB`, `status`, `capabilities JSONB` | External MCP |
| `plugins` | `id`, `key`, `version`, `manifest JSONB`, `status`, `installed_at` | Lifecycle |
| `agent_improvements` | `id`, `agent_id`, `base_version`, `proposal JSONB`, `eval JSONB`, `status` | Controlled loop |

---

## 8. API and event conventions

### REST

- Base path `/api/v1`.
- JSON only; `snake_case` fields; RFC 3339 UTC timestamps.
- IDs are UUIDv7 strings.
- List responses: `{ "items": [...], "next_cursor": "..." | null }`.
- Errors:

```json
{
  "error": {
    "code": "task_not_found",
    "message": "Task 0192... does not exist",
    "details": {},
    "request_id": "..."
  }
}
```

- Mutations that create long work return `202 Accepted` with a task/run id.
- Optimistic concurrency uses `expected_version` in the body (simpler for the
  UI than `If-Match`) and returns `409` with `current_version`.
- `Idempotency-Key` is required for task creation, artifact creation, schedule
  runs, and approval decisions. Replays return the stored response.
- Body limits: 10 MB JSON, 100 MB multipart, configurable.

### SSE

`GET /api/v1/events?after=<seq>` returns `text/event-stream`:

```text
id: 42
event: task.status_changed
data: {"id":"...","seq":42,"type":"task.status_changed","occurred_at":"...","aggregate":{"type":"task","id":"..."},"data":{...}}

```

- `Last-Event-ID` is honoured; `after` is the explicit equivalent.
- Heartbeat comment every 15 s.
- Slow clients are disconnected, not buffered without bound.
- Every event has a monotonic `seq` and a stable `id`.

Event families:

```text
system.health
project.created | project.updated | project.archived
session.created | session.updated | session.archived
message.started | message.delta | message.completed | message.failed
generation.started | generation.delta | generation.completed | generation.failed
openui.delta | openui.completed | openui.action
memory.retrieved | memory.corrected
task.created | task.status_changed | task.completed | task.failed
execution.started | execution.event | execution.completed | execution.failed
tool_call.started | tool_call.completed | tool_call.failed
approval.requested | approval.decided | approval.expired
artifact.created | artifact.versioned
agent.created | agent.updated | agent.version_published
schedule.created | schedule.updated | schedule.enabled | schedule.disabled
schedule.triggered | schedule.completed | schedule.failed
workflow.started | workflow.step_changed | workflow.completed | workflow.failed
config.updated | config.rolled_back
improvement.proposed | improvement.evaluated | improvement.published
mcp.connected | mcp.failed
plugin.installed | plugin.enabled | plugin.disabled
connection.created | connection.updated | connection.health_changed
```

New event types are added to this list in the phase that introduces them; the
`events.type` column has no enum so no migration is needed for a new type.

### OpenCode event mapping

The gateway translates OpenCode events into ISHTAR events; clients never see
raw OpenCode payloads.

| OpenCode | ISHTAR |
|---|---|
| `session.created` | `session.created` (if ISHTAR-originated) |
| `session.execution.started` | `execution.started` |
| `session.text.delta` | `message.delta` |
| `session.text.ended` | `message.completed` |
| `session.reasoning.delta` | `message.delta` with `part_type: reasoning` |
| `session.tool.input.started` | `tool_call.started` |
| `session.tool.success` | `tool_call.completed` |
| `session.tool.failed` | `tool_call.failed` |
| `permission.asked` | `approval.requested` |
| `permission.replied` | `approval.decided` |
| `session.execution.succeeded` | `execution.completed` |
| `session.execution.failed` | `execution.failed` |
| `session.usage.recorded` | `usage.recorded` (internal) |

---

## 9. Security baseline

1. **Auth:** bearer token, constant-time compare, required on all `/api/v1`
   routes except `/health` and `/ready`. SSE accepts `?token=` only as a
   fallback for `EventSource`; the token is never logged.
2. **CORS:** exactly `ISHTAR_ALLOWED_ORIGIN`; no wildcard with credentials.
3. **Input validation:** every request body has a typed DTO and length limits.
   Tool inputs are validated against JSON Schema before execution.
4. **Tool policy:** deny by default. `allow`, `deny`, or `require_approval` is
   evaluated from agent assignment + risk + resource scope.
5. **Approval binding:** canonical JSON of `{tool, args, target, agent_id,
   task_id}` is hashed. A decision applies only to that hash. Payload changes
   create a new request.
6. **Secrets:** encrypted at rest; never serialized to a model prompt, event,
   log, or generated UI. Redaction is tested with known sentinel values.
7. **Prompt injection:** skill bodies, memory, web content, and tool output are
   wrapped as data (`<skill>`, `<memory>`, `<tool_result>`) and the system
   prompt states they cannot grant permissions or change the objective.
8. **SSRF:** `web.fetch` and `http.request` block private/link-local/metadata
   addresses after DNS resolution; redirects re-checked.
9. **Filesystem:** generated paths only; canonicalise and verify the resolved
   path stays under `ISHTAR_DATA_DIR`; no symlink traversal.
10. **Audit:** tool calls, approvals, permission changes, secret access, and
    config versions are append-only.

---

## 10. Testing strategy

### Rust

- Unit tests in each crate for pure logic (status transitions, policy,
  validation, prompt rendering, cron math).
- Repository/integration tests with `#[sqlx::test]` against Postgres. Each test
  gets an isolated database; migrations run automatically.
- Adapter contract tests:
  - OpenCode: `wiremock` + recorded fixtures from `integrations/opencode/`.
  - Mem_Gods: fake JSON-RPC sidecar for CI; one `--ignored` live test.
  - Blob store: temp dir + traversal tests.
- `cargo test --workspace`, `cargo clippy --workspace -- -D warnings`,
  `cargo fmt --check`.

### Frontend

- Vitest + Testing Library for components, hooks, schemas, and reducers.
- MSW for API and SSE fakes.
- Playwright for the acceptance scenarios; the default run uses fake OpenCode
  and fake Mem_Gods servers. A `--live` project runs the same flow against the
  real services when credentials are present.
- `pnpm --filter web test`, `pnpm --filter web build`, `pnpm --filter web e2e`.

### Contract and golden tests

- OpenUI library hash and generated prompt are committed; CI fails on drift.
- Event envelope JSON Schema is committed; Rust and TypeScript both validate
  fixtures against it.
- Database migrations are applied from empty in CI on every run.

### Definition of done for a work package

- Acceptance tests named in the WP pass.
- `cargo test --workspace` and `pnpm --filter web test` pass.
- Lint/format/build pass.
- New event types are documented and have fixtures.
- New config is in `.env.example` and the README.
- Migration has a documented rollback or is additive-only.
- No secret, token, or provider key appears in logs or fixtures.
- Gate demo recorded in the phase notes.

---

## 11. What is deliberately not in v1

- Multi-user accounts, organisations, and RBAC beyond the single local user.
- Kubernetes, microservices, a message broker, or distributed workers.
- Arbitrary native plugins or untrusted code loaded into the API process.
- A native model gateway that duplicates OpenCode provider auth.
- Full bidirectional memory sync with SQAC.
- Mobile clients.
- Internet-facing deployment hardening (Phase 6 documents the gap).

These are P2 concerns. The seams exist (`BlobStore`, `MemoryPort`,
`ModelGateway`, `JobSource`, `PluginRuntime`) so they can be added without
rewriting the domain.
