# Risks and Execution Protocol

**Parent:** `README.md`

---

## 1. Risk register

Likelihood and impact are H/M/L. "Phase" is where the mitigation lands.

| # | Risk | L | I | Mitigation | Phase |
|---|---|---|---|---|---|
| R1 | OpenCode API drifts from the verified 2.4.x surface | M | H | Pin OpenCode version; one adapter module (`ishtar-opencode`) owns every call; contract tests run against a recorded fixture and a live smoke test | 1 |
| R2 | ADR-002 is wrong: OpenCode's inner loop cannot enforce ISHTAR approvals | M | H | Approval gate is enforced by ISHTAR's MCP tool gateway, not by OpenCode; if OpenCode bypasses the gateway, tools are still deny-by-default. Re-check at Phase 4 gate | 4 |
| R3 | Postgres unavailable on the dev machine | H | M | Compose file + local install fallback documented in FND-03; CI uses a service container; no feature work depends on Postgres-specific extensions beyond `pgcrypto`/`tsvector` | 0 |
| R4 | Mem_Gods sidecar is fragile or slow | M | H | Supervised restart with backoff; recall deadline (default 2 s) below the 10 s sidecar request timeout; chat degrades to memory-free; circuit breaker; sidecar protocol versioned | 3 |
| R5 | Mem_Gods has no public write API and the schema is not ours | M | M | Narrow audited SQL write path in the sidecar; schema version check at startup; refuse to start on unknown schema version | 3 |
| R6 | Stored `skill_ids` dangle after re-import | M | M | Validate refs on write; show retired refs and block save until replaced; never auto-delete history | 4 |
| R7 | OpenUI streamed output is malformed or unsafe | M | H | Server-side schema validation before persistence; client tolerant renderer; unknown components render a fallback; actions validated against a registry | 2 |
| R8 | SSE replay duplicates or loses events | M | H | Durable `events` table with monotonic `seq` primary key and unique `id`; client dedupes by event id; replay tests cover reconnect mid-stream | 0 |
| R9 | Scheduler double-fires or misses runs | M | H | `FOR UPDATE SKIP LOCKED`; unique `(job_id, scheduled_for, attempt)`; task idempotency key; DST tests; misfire drill | 5 |
| R10 | Worker crash leaves tasks `RUNNING` forever | M | H | Heartbeats; startup sweep marks stale executions `INTERRUPTED`; graceful shutdown; recovery tests | 5 |
| R11 | Prompt injection via memory, skills, MCP output, or artifacts | H | H | Untrusted content is wrapped and labelled; tools deny-by-default; side effects need approval; security review checklist; injection fixtures in the eval harness | 3-6 |
| R12 | Secret leakage in logs, events, prompts, or generated UI | M | H | ChaCha20-Poly1305 at rest; secret refs only in config/snapshots/events; sentinel-secret redaction tests scan every sink | 6 |
| R13 | WASM plugin escapes the sandbox or exhausts resources | L | H | Wasmtime with fuel, memory cap, no ambient imports; no native plugins; explicit capability grants; runaway-module test | 6 |
| R14 | Scope creep into multi-user, teams, or a marketplace | H | M | Non-goals are listed in every phase file; P1/P2 seams are schema-only; no RBAC tables in v1 | all |
| R15 | Performance targets missed on the reference machine | M | M | Benchmarks in EXT-06 with a fixed dataset; p95 gates; investigate before optimizing; publish only measured numbers | 6 |
| R16 | Backup cannot be restored consistently | M | H | Single manifest with checksums; quiesce window; full wipe-and-restore drill; audit chain verified after restore | 6 |
| R17 | Plan drifts from the PRD | M | M | `09-acceptance-matrix.md` maps every PRD acceptance test; phase gates cite PRD sections; self-review before each phase starts | all |

### Risks deliberately accepted

- **Single-user security.** No RBAC, no per-user isolation. The bearer token and
  loopback bind are the boundary. This is a v1 product decision, not an oversight.
- **At-most-once task creation, at-least-once retries.** Perfect exactly-once
  across arbitrary side effects is not achievable. Side-effecting tools must be
  idempotent or approval-gated; EXT-06 adds reconciliation.
- **No distributed workers.** One worker process (plus a hot spare) is enough
  for a local single-user product.

---

## 2. Execution protocol

### 2.1 Repo and branch rules

- `git init` is FND-01. Default branch `main`, protected by convention.
- Each work package gets a branch `wp/<id>-<slug>` (for example
  `wp/fnd-03-postgres`), merged with `--no-ff` after its gate passes.
- Commits are small and follow Conventional Commits. Each WP ends with the
  commit named in its phase file.
- No direct commits to `main` after FND-01. No force-push.

### 2.2 Per-work-package loop

```text
expand   -> write the task-level plan for one WP (files, interfaces, tests)
red      -> failing tests committed first
green    -> minimal implementation, tests pass
review   -> independent reviewer checks spec + code + tests
gate     -> run the WP gate; record evidence
merge    -> --no-ff merge, tag the phase when the last WP lands
```

- **Expand:** only the next WP is expanded in detail. Later WPs stay at the
  altitude written here. Expansion may not change interfaces owned by
  `01-architecture.md` without an ADR update.
- **Red:** tests must fail for the right reason. Trivial compile failures do not
  count as red.
- **Green:** no unrelated refactors inside a WP. Cleanup goes in its own commit.
- **Review:** a fresh reviewer with no memory of writing the code. It checks:
  tests actually assert behaviour, errors are typed, no secrets in logs,
  migrations are reversible-by-forward-only, and the WP gate is met.
- **Gate:** each phase file ends with a gate table. The orchestrator runs the
  demo manually; unit tests alone do not pass a gate.

### 2.3 Definition of done (every WP)

1. All listed tests pass locally and in CI.
2. `cargo fmt --check`, `cargo clippy -- -D warnings`, `pnpm lint`,
   `pnpm typecheck` are clean.
3. New public types/functions have doc comments where the contract matters.
4. New config keys are in `.env.example`, `01-architecture.md`, and validated at
   startup.
5. New events are in the event catalogue and replayable.
6. New endpoints appear in the API map.
7. The WP gate demo has been run and its evidence pasted into the PR/commit
   message.
8. Migrations are forward-only, numbered, and tested on an empty database.

### 2.4 Review gates that block a phase

- Any failing acceptance row in `09-acceptance-matrix.md`.
- Any `TODO` on a security boundary (auth, permissions, secrets, sandbox).
- A migration that cannot run on a fresh database.
- A phase demo that needs a manual step not written down.
- OpenCode or Mem_Gods contract tests failing against the pinned versions.

### 2.5 Environment checklist

| Tool | Required by | Check |
|---|---|---|
| Rust 1.97.1 | Phase 0 | `rustc --version` |
| Node 24 + pnpm 12 | Phase 0 | `node -v`, `pnpm -v` |
| PostgreSQL 16 | FND-03 | `psql --version` or `docker compose up -d db` |
| OpenCode 2.4.x | COR-01 | `opencode --version`; one provider authenticated |
| Python 3.12 + mem_gods | MEM-01 | `python -c "import mem_gods"` |
| Playwright browsers | COR-04 | `pnpm exec playwright install` |

Missing tooling blocks only the phase that needs it. Do not stub Postgres or
OpenCode with fakes in integration tests; use fakes only in unit tests.

---

## 3. First 10 days

Assumes one full-time engineer-orchestrator plus subagents. Days are working
days, not calendar promises.

| Day | Work | Output |
|---|---|---|
| 1 | FND-01: `git init`, workspace crates, toolchain pin, CI skeleton | `cargo test` and `pnpm test` run in CI |
| 2 | FND-02 + FND-03: config/errors/health; Compose; first migration | API starts, `/health` OK, DB reachable |
| 3 | FND-03 finish: base repositories, transaction helper, test DB harness | Repository tests green on a fresh DB |
| 4 | FND-04: `events` table, append service, SSE endpoint | Events persist; `curl` replays with `Last-Event-ID` |
| 5 | FND-05: web shell, Tailwind/shadcn, live activity feed | Browser shows events in real time |
| 6 | FND-06 + Phase 0 gate: dev scripts, docs, restart drill | Phase 0 demo recorded; tag `v0.1.0-foundation` |
| 7 | COR-01: OpenCode adapter, health, providers/models | Model list from a live OpenCode |
| 8 | COR-02: session mapping and lifecycle | Create/resume/delete sessions mirrored in Postgres |
| 9 | COR-03: prompt, SSE consumption, message mirror | Streamed reply persisted and replayed |
| 10 | COR-04 start: chat workspace UI | Send/receive in the browser; stop and retry wired |

### Day-1 bootstrap commands

```powershell
cd C:\Users\geral\ishtar
git init
cargo new apps/api --name ishtar-api
cargo new apps/worker --name ishtar-worker
cargo new crates/ishtar-core --lib
# ... remaining crates per 01-architecture.md
pnpm create vite apps/web --template react-ts
```

### What must be true at day 10

- A browser can create a project, send a chat message, and see a streamed reply.
- Every message, event, and session survives an API restart.
- CI is green on `main` and a WP branch.
- The Phase 0 gate evidence is committed.

If day 10 is not met, cut scope in this order: web polish, then artifact basics,
then provider switching. Do not cut FND-04 (durable events) or COR-03 (streaming
persistence); both are load-bearing for every later phase.


