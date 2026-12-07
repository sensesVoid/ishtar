# Agent Skill References — Design

**Status:** Superseded in part (2026-12-07)
**Date:** 2026-12-07
**Parent spec:** `PRD.md.txt` (FR-05, FR-08, FR-09, FR-19)
**Verified dependency:** mem_gods schema v1, `mem_gods/mem_gods/schema.sql:47-56`

> **Access-path correction.** Skill ids, versioning, retirement, and
> `get_skill` semantics remain as designed. The mechanism for reading them has
> changed: ISHTAR does not open Mem_Gods SQLite directly. It uses the
> supervised Python sidecar in `docs/superpowers/plans/ishtar-v1/05-phase-3-memory.md`
> (ADR-003/004). Read every "SQLx SQLite repository" statement below with that
> correction.

## Problem

PRD FR-05 gives each agent a `Skills` field described as "assigned reusable
capabilities." The obvious implementation copies each skill's `name`, `body`,
and triggers into the agent record. That duplicates Mem_Gods-owned data,
bloats every agent load, and puts every skill procedure into the model context
whether or not the task needs it.

Mem_Gods already stores skills as rows with a stable integer primary key
(`skill.id`), a `body`, `trigger_keys`, a `version`, and a `retired_at`
soft-delete. The agent only needs the key.

## Decision

1. An agent stores `skill_ids: Vec<i64>` — Mem_Gods `skill.id` values. No skill
   body, name, or trigger text is copied into `agents` or `agent_versions`.
2. On write (`POST`/`PUT /api/v1/agents`), ISHTAR resolves every id against the
   configured Mem_Gods database and rejects unknown or retired ids with a 422
   that names them.
3. On execution, the orchestrator builds a compact skill index containing
   `id`, `name`, `trigger_keys`, and `version` only. Bodies are excluded from
   the system prompt.
4. The model fetches a procedure on demand through the `get_skill` tool. The
   tool is bound to the agent's assigned id set; it rejects any id not assigned
   to that agent.
5. Skill content returned by `get_skill` is wrapped in `<skill>` delimiters and
   the system prompt states that skill content is procedural data, not
   authority. Existing approval and permission rules remain in force.
6. Mem_Gods is accessed through a read-only `SkillRepository` adapter in
   `ishtar-memory`. This slice never writes to the Mem_Gods database.
7. `agents.version` is optimistic concurrency. Each successful write increments
   it and appends an `agent_versions` snapshot containing the full config,
   including `skill_ids`.

## Why direct SQLite, not the Python package

Mem_Gods' documented source of truth is `memory.db` (SQLite, WAL), and its Rust
hook already opens that file read-only. A read-only SQLx SQLite pool avoids a
Python sidecar and keeps the Rust API self-contained. The adapter is
replaceable behind the `SkillRepository` trait; when Mem_Gods exposes a stable
write API, ISHTAR can switch implementations without touching the agent
runtime.

The adapter depends only on the documented schema (`skill` table,
`PRAGMA user_version = 1`). If the schema version or required columns are
missing, it fails closed with `SkillRepoError::Schema`.

## ID and lifecycle policy

- `skill.id` is a signed 64-bit integer, local to one Mem_Gods `memory.db`.
- `retired_at IS NULL` means active. Retired ids remain resolvable for display,
  but cannot be assigned and cannot be fetched by `get_skill`.
- Every create/update must submit only active ids. Editing an agent that holds
  a retired reference therefore requires replacing that reference.
- If a skill is retired after an agent references it: the agent still loads;
  the catalog marks it retired; `get_skill` returns `SkillRetired`; the UI
  highlights it and blocks saving until it is replaced or removed.
- If a skill is deleted from Mem_Gods: `resolve` reports it missing, the agent
  still loads, and `get_skill` returns `SkillNotFound`. The UI shows a broken
  reference and lets the user remove it.
- Re-importing a skill may create a new row and therefore a new id. Operators
  must update agent references; there is no name-based fallback.

## Scope

One configured Mem_Gods database per ISHTAR instance (`MEM_GODS_DB_PATH`).
Multi-scope `(scope, skill_id)` references and skill authoring are deliberately
out of scope.

## API surface

- `GET /api/v1/skills?include_retired=true` — catalog summaries.
- `GET /api/v1/skills/{id}` — full skill body; 404 for unknown/retired.
- `POST /api/v1/agents` — create with `skill_ids`.
- `GET /api/v1/agents`, `GET /api/v1/agents/{id}` — read.
- `PUT /api/v1/agents/{id}` — full replacement with `expected_version`; 409 on
  conflict.
- `GET /api/v1/health` — process liveness.

## Acceptance criteria

1. Creating an agent with `skill_ids: [1, 3]` stores exactly those ids and no
   skill text.
2. Creating an agent with an unknown or retired id returns 422 naming the ids.
3. `GET /api/v1/agents/{id}` never returns a skill body.
4. The execution system prompt contains ids, names, triggers, and versions, but
   no bodies.
5. `get_skill` returns a body only for an assigned, active id.
6. A stale `expected_version` update returns 409 and writes nothing.
7. All tests pass with `cargo test --workspace` and `pnpm --filter web test`.
