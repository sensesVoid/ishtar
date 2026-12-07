# ISHTAR v1 — Master Build Plan

**Status:** Draft for approval
**Date:** 2026-12-07
**Spec:** `PRD.md.txt` (v1.0)
**Scope:** The complete v1 product, P0 first, with P1/P2 seams left open.

This package replaces the earlier single-slice plan. It covers the whole of
ISHTAR: the application shell, OpenCode model gateway, chat and sessions,
projects, generative UI, Mem_Gods memory, agents, tools, permissions,
approvals, execution, scheduling, artifacts, and extensibility.

The earlier document
`docs/superpowers/plans/2026-12-07-agent-skill-references.md` remains as a
Phase 4 design detail. Skills are owned by Mem_Gods; ISHTAR stores skill
references, not skill bodies.

---

## How to read this package

| File | Contents | Altitude |
|---|---|---|
| `01-architecture.md` | Strategy, ADRs, repo layout, data/API maps, cross-cutting rules | Program |
| `02-phase-0-foundation.md` | Walking skeleton: API + Postgres + SSE + web shell | Task-level TDD |
| `03-phase-1-core-assistant.md` | OpenCode gateway, chat, sessions, projects, artifacts | Task-level TDD |
| `04-phase-2-generative-ui.md` | OpenUI registry, streaming render, action validation | Work packages |
| `05-phase-3-memory.md` | Mem_Gods sidecar, recall, provenance, memory manager | Work packages |
| `06-phase-4-agent-runtime.md` | Agents, tools, task state machine, permissions, approvals | Work packages |
| `07-phase-5-automation.md` | Scheduler, worker, workflows, artifacts, recovery | Work packages |
| `08-phase-6-extensibility.md` | Improvement loop, MCP, plugins, security, performance | Work packages |
| `09-acceptance-matrix.md` | PRD acceptance tests mapped to phases and WPs | Program |
| `10-risks-execution.md` | Risk register, execution protocol, first 10 days | Program |

Files 02 and 03 are expanded to task altitude because they are next. Files
04–10 are complete at work-package or program altitude; each phase file is
expanded into a task-level plan immediately before that phase starts, using
the same WP IDs.

---

## Phase map

| Phase | Duration | Working capability | Exit gate |
|---|---|---|---|
| 0 — Foundation | Week 1 | Browser ↔ Rust API ↔ Postgres ↔ SSE; restart-safe | Live events persist and replay; CI green |
| 1 — Core Assistant | Weeks 2–3 | Model discovery, chat, streaming, sessions, projects, artifacts | Chat with any available model, organize work, save output |
| 2 — Generative UI | Weeks 4–5 | OpenUI registry, streamed dashboards/tables/forms, validated actions | Request a dashboard and use it without writing frontend code |
| 3 — Memory | Weeks 6–7 | Mem_Gods recall, prompt injection, provenance, corrections | Relevant memory reaches agents; provenance visible; degradation safe |
| 4 — Agent Runtime | Weeks 8–10 | Agent Manager, tools, task lifecycle, permissions, approvals, monitoring | Create agent → assign skill/tool → objective → execute → approve → artifact |
| 5 — Automation | Weeks 11–12 | Scheduler, worker, workflows, artifact versions, history, recovery | Scheduled task runs with the browser closed and survives restart |
| 6 — Extensibility | Weeks 13–16 | Improvement loop, MCP, plugins, security/perf/backup hardening | Safe extension, controlled improvement, restore drill passes |

**Critical path:** 0 → 1 → 3 → 4 → 5 → 6.
Phase 2 can run in parallel with Phase 3 after Phase 1; Phase 4 needs Phase 3,
and benefits from Phase 2 but does not block on it.

---

## Work-package index

| ID | Work package | Phase |
|---|---|---|
| FND-01 | Workspace, toolchain, CI | 0 |
| FND-02 | Config, errors, telemetry, health | 0 |
| FND-03 | Postgres, migrations, base repositories | 0 |
| FND-04 | Durable event log and SSE | 0 |
| FND-05 | Web shell and live activity | 0 |
| FND-06 | Dev environment and documentation | 0 |
| COR-01 | OpenCode gateway adapter | 1 |
| COR-02 | Session mapping and lifecycle | 1 |
| COR-03 | Chat prompt, streaming, message mirror | 1 |
| COR-04 | Chat workspace UI | 1 |
| COR-05 | Projects and project context | 1 |
| COR-06 | Artifact basics | 1 |
| COR-07 | Chat control and failure UX | 1 |
| GUI-01 | OpenUI registry and contract export | 2 |
| GUI-02 | Prompt contract and server validation | 2 |
| GUI-03 | Streaming renderer | 2 |
| GUI-04 | Action dispatcher and backend actions | 2 |
| GUI-05 | Approved component set | 2 |
| GUI-06 | Replay, persistence, golden tests | 2 |
| MEM-01 | Mem_Gods sidecar protocol | 3 |
| MEM-02 | Scope router and read adapter | 3 |
| MEM-03 | Context injection and provenance | 3 |
| MEM-04 | Memory Manager UI | 3 |
| MEM-05 | Memory write/correction policy | 3 |
| MEM-06 | Degradation and restart tests | 3 |
| AGT-01 | Agent CRUD, versions, skill refs | 4 |
| AGT-02 | Tool registry and built-ins | 4 |
| AGT-03 | Execution orchestrator and OpenCode mapping | 4 |
| AGT-04 | Task state machine and execution events | 4 |
| AGT-05 | Permission engine and approvals | 4 |
| AGT-06 | Execution monitor and tool timeline | 4 |
| AGT-07 | Agent Manager UI and test run | 4 |
| AUT-01 | Scheduler schema and cron engine | 5 |
| AUT-02 | Worker process, claiming, retries, shutdown | 5 |
| AUT-03 | Workflow definition and executor | 5 |
| AUT-04 | Artifact manager full | 5 |
| AUT-05 | Schedule and execution-history UI | 5 |
| AUT-06 | Recovery, idempotency, missed jobs | 5 |
| EXT-01 | Improvement proposals and eval harness | 6 |
| EXT-02 | Configuration versioning and rollback | 6 |
| EXT-03 | MCP client and server management | 6 |
| EXT-04 | Plugin lifecycle and WASM sandbox | 6 |
| EXT-05 | Connections, secrets, rotation | 6 |
| EXT-06 | Monitoring, audit, performance | 6 |
| EXT-07 | Backup, restore, security review | 6 |

---

## Execution recommendation

Use **subagent-driven development** per work package:

1. The orchestrator expands the WP into exact files, interfaces, tests, and
   commits (Phase 0 and 1 are already expanded).
2. A fresh implementer executes one task at a time with TDD.
3. A fresh reviewer checks the task against the spec and the WP gate.
4. The orchestrator runs the gate demo and commits the WP.

This is preferred because the phases share typed contracts (`EventEnvelope`,
`MemoryPort`, `ToolDescriptor`, `TaskStatus`, `AgentConfig`) and an adapter
mismatch is expensive to unwind. Native execution is acceptable for Phase 0
once the scaffolding is stable.

---

## Decisions to confirm before implementation

These are documented as ADRs in `01-architecture.md`. They are the only places
where the plan makes a judgement the PRD does not settle. Confirm all four
before starting Phase 0; each is load-bearing for a later phase, noted in
parentheses.

1. **OpenCode runs the inner agent loop; ISHTAR owns the task lifecycle,
   policy, approvals, and system of record.** (ADR-002)
2. **Mem_Gods runs as a Python sidecar; one SQLite DB per scope.** (ADR-003/004)
3. **OpenUI Lang is the generated-UI wire format; the component registry is
   TypeScript-owned and exported to Rust as JSON.** (ADR-005)
4. **v1 is local single-user with a bearer token.** (ADR-008)

If any of these is wrong, the affected phase changes shape. Everything else is
implementation detail.

---

## Prerequisites

- Rust 1.97.1 (pinned by `rust-toolchain.toml`)
- Node 24 and pnpm 12
- PostgreSQL 16 (Docker Compose or local install)
- Python 3.12 for the Mem_Gods sidecar (Phase 3 onward)
- OpenCode 2.4.x with at least one authenticated provider
- Git 2.55
- Playwright browsers (Phase 1 onward)

No Docker or `psql` is installed on the current machine. Phase 0 includes a
Compose file and a local-Postgres fallback; install one before FND-03.
