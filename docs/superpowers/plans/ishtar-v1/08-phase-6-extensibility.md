# Phase 6 — Evolution and Extensibility

**Duration:** Weeks 13–16
**Goal:** ISHTAR can improve agents under control, integrate external
capabilities safely, and survive operational failure.
**Exit criteria (PRD):** ISHTAR can safely extend its capabilities and propose
controlled improvements.

---

## Deliverables

- Controlled improvement loop: observe, evaluate, propose, test, approve,
  publish, monitor, roll back.
- Configuration versioning and rollback for agents, workflows, schedules, and
  settings.
- External MCP client management with discovery, permissions, health, and audit.
- Plugin lifecycle with a WASM sandbox; no native code in the API process.
- Connections and encrypted credentials with rotation and redaction tests.
- Monitoring, metrics, audit hash chain, performance benchmarks.
- Backup/restore drill and a security review with a signed checklist.

## Out of scope

- Multi-user/RBAC.
- Distributed workers, Kubernetes, or a message broker.
- An adaptive model router.
- A public plugin marketplace.
- A full visual workflow builder (P1 UI polish; the API and schema are ready).

---

## EXT-01 — Improvement proposals and evaluation harness

**Migration** `migrations/0015_improvements.sql`:

```sql
CREATE TABLE agent_improvements (
  id           UUID PRIMARY KEY,
  agent_id     UUID NOT NULL REFERENCES agents(id) ON DELETE CASCADE,
  base_version INTEGER NOT NULL,
  status       TEXT NOT NULL DEFAULT 'proposed'
               CHECK (status IN ('proposed','testing','approved','rejected','published')),
  proposal     JSONB NOT NULL,
  rationale    TEXT NOT NULL,
  eval         JSONB,
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  decided_at   TIMESTAMPTZ,
  decided_by   TEXT
);

CREATE TABLE eval_cases (
  id               UUID PRIMARY KEY,
  name             TEXT NOT NULL,
  agent_id         UUID REFERENCES agents(id) ON DELETE SET NULL,
  objective        TEXT NOT NULL,
  success_criteria JSONB NOT NULL,
  fixture          JSONB NOT NULL DEFAULT '{}'::jsonb,
  enabled          BOOLEAN NOT NULL DEFAULT true
);
```

**Files**

```text
crates/ishtar-agents/src/{improvement.rs,eval.rs}
crates/ishtar-api/src/routes/improvements.rs
crates/ishtar-api/tests/improvements.rs
apps/web/src/features/agents/{ImprovementPanel.tsx,EvalResults.tsx}
```

**Proposal shape**

```json
{
  "instructions": "revised text or null",
  "skill_ids": [1, 2],
  "tools": ["artifact.create", "web.search"],
  "limits": { "max_tool_calls": 40 },
  "notes": "why this should improve results"
}
```

- Only `instructions`, `skill_ids`, `tools`, and `limits` are proposable.
  Permissions, protected system instructions, and security policy are never
  proposable; a proposal containing them is rejected before evaluation.
- Generation:
  - A "Propose improvement" action on an agent selects recent failed/weak tasks
    and asks the configured model (via OpenCode `generate/text`) for a
    structured diff with a rationale.
  - The response is validated against a JSON schema; invalid output is rejected
    and shown to the user.
  - The proposal is stored as `proposed`; nothing is applied.
- Evaluation:
  - Run the proposed config against enabled `eval_cases` and optionally the
    last N tasks in dry-run mode.
  - Dry-run tools are read-only or mocked; no external side effects.
  - Metrics: pass rate, average tool calls, tokens, latency, cost.
  - Compare with the base version on the same cases.
  - Store `eval` with per-case results.
- Decision:
  - The user reviews the diff and evaluation.
  - Approve → `approved`; publish → creates a new agent version and sets
    `published`; monitor the next N tasks.
  - Reject → `rejected` with a reason.
- Rollback: publish a prior version as a new version (never delete history).

**API**

```text
POST /api/v1/agents/{id}/improvements        {base_version, task_ids?}
GET  /api/v1/agents/{id}/improvements
GET  /api/v1/improvements/{id}
POST /api/v1/improvements/{id}/evaluate
POST /api/v1/improvements/{id}/decision      {decision: "approve"|"reject", reason?}
POST /api/v1/improvements/{id}/publish
GET/POST /api/v1/eval-cases
```

**Tests**

- proposal with permissions/protected text is rejected.
- invalid model output is rejected.
- eval runs dry-run and stores per-case results.
- approve does not apply; publish creates a new version.
- rollback publishes an old snapshot as a new version.
- published proposal is immutable.
- evaluation cannot call side-effecting tools.

**Commit:** `feat: add controlled agent improvement proposals and evaluation`

---

## EXT-02 — Configuration versioning and rollback

**Migration** `migrations/0016_config_versions.sql`:

```sql
CREATE TABLE config_versions (
  id          UUID PRIMARY KEY,
  entity_type TEXT NOT NULL,
  entity_id   TEXT NOT NULL,
  version     INTEGER NOT NULL,
  snapshot    JSONB NOT NULL,
  actor       TEXT NOT NULL,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (entity_type, entity_id, version)
);
```

**Files**

```text
crates/ishtar-core/src/services/config_version_service.rs
crates/ishtar-database/src/config_version_repository.rs
crates/ishtar-api/src/routes/config_versions.rs
apps/web/src/features/settings/VersionHistory.tsx
```

**Behaviour**

- Entities: `workflow`, `schedule`, `project`, `settings`. Agents already have
  `agent_versions`; the API exposes both through one read model and does not
  duplicate agent snapshots.
- Every write appends a snapshot and increments the entity version.
- Rollback creates a new version with the old snapshot; it does not rewrite
  history.
- Diff endpoint returns a structured JSON patch plus a human-readable summary.
- Optimistic concurrency on every write (`expected_version`).
- Settings changes are audited separately; secrets are never included in a
  snapshot (only secret refs).

**API**

```text
GET  /api/v1/config/{entity_type}/{id}/versions
GET  /api/v1/config/{entity_type}/{id}/versions/{version}
POST /api/v1/config/{entity_type}/{id}/rollback   {version, expected_version}
```

**Tests**

- every entity write appends exactly one version.
- rollback creates a new version and restores the snapshot.
- secrets are absent from snapshots.
- stale rollback → 409.
- diff is stable and does not leak secret values.

**Commit:** `feat: add generic configuration versioning and rollback`

---

## EXT-03 — MCP client and server management

**Files**

```text
crates/ishtar-mcp/src/{client.rs,manager.rs,discovery.rs,health.rs}
crates/ishtar-mcp/tests/{client.rs,manager.rs}
crates/ishtar-api/src/routes/mcp.rs
apps/web/src/features/integrations/McpPage.tsx
```

**Migration** `migrations/0017_mcp.sql`:

```sql
CREATE TABLE mcp_servers (
  id           UUID PRIMARY KEY,
  name         TEXT NOT NULL UNIQUE,
  transport    TEXT NOT NULL CHECK (transport IN ('stdio','http')),
  config       JSONB NOT NULL,
  status       TEXT NOT NULL DEFAULT 'disabled'
               CHECK (status IN ('disabled','connecting','connected','failed','needs_auth')),
  capabilities JSONB NOT NULL DEFAULT '{}'::jsonb,
  last_error   TEXT,
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

**Behaviour**

- ISHTAR is the MCP client. External servers are never configured inside
  OpenCode directly; their tools are proxied through ISHTAR's MCP gateway so
  every call passes the same permission, approval, budget, and audit path.
  Use `rmcp`'s client transports (`TokioChildProcess` for stdio,
  `StreamableHttpClientTransport` for HTTP).
- Add/update/remove MCP servers; stdio command + args + env, or HTTP URL +
  headers (secret refs only).
- Connect/test; discover tools/resources/prompts; store capabilities.
- Health check every 60 s; status transitions.
- Treat external MCP as untrusted:
  - tool outputs are wrapped as data in prompts;
  - no automatic assignment to agents;
  - each tool must be explicitly assigned and permitted;
  - SSRF rules apply to HTTP transports;
  - stdio servers run in a restricted working directory with a minimal env.
- Execution logging: every MCP tool call becomes a `tool_calls` row with the
  server name and risk `medium` by default.
- Auth: reuse OpenCode's MCP OAuth where possible; otherwise a secret ref.
  Never store a plaintext token in `config`.
- UI: server list, add/edit, test, tool catalog, health, enable/disable,
  assignment shortcut to an agent.

**Tests**

- stdio and HTTP connect with a fake MCP server.
- discovery stores tools with schemas.
- unassigned MCP tool is denied.
- output is wrapped/truncated.
- health failure marks `failed`; reconnect works.
- HTTP SSRF is blocked.
- secret refs are not serialized to the client.

**Commit:** `feat: add external MCP server management with discovery and policy`

---

## EXT-04 — Plugin lifecycle and WASM sandbox

**Migration** `migrations/0018_plugins.sql`:

```sql
CREATE TABLE plugins (
  id           UUID PRIMARY KEY,
  key          TEXT NOT NULL,
  version      TEXT NOT NULL,
  name         TEXT NOT NULL,
  manifest     JSONB NOT NULL,
  status       TEXT NOT NULL DEFAULT 'discovered'
               CHECK (status IN ('discovered','installed','configured','enabled',
                 'disabled','uninstalled')),
  installed_at TIMESTAMPTZ,
  updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (key, version)
);
```

**Files**

```text
crates/ishtar-plugins/src/{manifest.rs,lifecycle.rs,wasm.rs}
crates/ishtar-api/src/routes/plugins.rs
crates/ishtar-api/tests/plugins.rs
apps/web/src/features/integrations/PluginsPage.tsx
```

**Manifest**

```json
{
  "id": "com.example.csv-tools",
  "version": "0.1.0",
  "name": "CSV Tools",
  "description": "...",
  "runtime": "wasm",
  "entry": "plugin.wasm",
  "capabilities": ["tools"],
  "permissions": { "filesystem": "none", "network": "none" },
  "tools": [{ "key": "csv.summarize", "input_schema": {}, "output_schema": {} }],
  "config_schema": {}
}
```

**Lifecycle**

`discovered → installed → configured → enabled → disabled → uninstalled`.

- Install copies the bundle into `ISHTAR_DATA_DIR/plugins/<key>/<version>/`
  and verifies the manifest and checksum.
- Enable compiles/validates the WASM module; disable stops new calls; uninstall
  removes the bundle but keeps audit rows.
- WASM via `wasmtime` component model:
  - fuel/time limit per call (default 5 s, 10M fuel);
  - memory limit (default 64 MB);
  - no filesystem/network imports unless a capability is explicitly granted;
  - host functions are narrow and audited;
  - no native dynamic libraries, no `dlopen`, no shell.
- Plugin tools register in the tool registry with the plugin as owner; they go
  through the same permission and approval path.
- A plugin cannot grant itself permissions; enabling is a user action.

**Tests**

- manifest validation and lifecycle transitions.
- checksum mismatch rejects install.
- a WASM tool runs and returns a schema-valid result.
- fuel/memory limits terminate a runaway module.
- filesystem/network imports are denied by default.
- disabling blocks calls; uninstall keeps audit.
- plugin tool assignment honors permissions.

**Commit:** `feat: add plugin lifecycle and sandboxed WASM tool runtime`

---

## EXT-05 — Connections, secrets, and rotation

**Migration** `migrations/0019_connections.sql`:

```sql
CREATE TABLE credentials (
  id          UUID PRIMARY KEY,
  name        TEXT NOT NULL,
  ciphertext  BYTEA NOT NULL,
  nonce       BYTEA NOT NULL,
  key_version INTEGER NOT NULL DEFAULT 1,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  rotated_at  TIMESTAMPTZ
);

CREATE TABLE connections (
  id         UUID PRIMARY KEY,
  provider   TEXT NOT NULL,
  name       TEXT NOT NULL,
  config     JSONB NOT NULL DEFAULT '{}'::jsonb,
  secret_ref UUID REFERENCES credentials(id) ON DELETE SET NULL,
  status     TEXT NOT NULL DEFAULT 'disabled'
             CHECK (status IN ('disabled','connected','failed','needs_auth')),
  health     JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

**Files**

```text
crates/ishtar-security/src/{crypto.rs,secrets.rs,redact.rs}
crates/ishtar-api/src/routes/connections.rs
crates/ishtar-api/tests/secrets.rs
apps/web/src/features/settings/ConnectionsPage.tsx
```

**Behaviour**

- `ISHTAR_MASTER_KEY` is a 32-byte key from env or the OS keyring; never logged.
- Encrypt with ChaCha20-Poly1305; store nonce + ciphertext + key version.
- Decrypt only inside the adapter that needs it; never return plaintext to the
  client, event, log, prompt, or generated UI.
- Connection test performs a minimal authenticated call; stores health.
- Rotation: re-encrypt with a new key version; old versions decrypt during a
  migration window; then retire.
- Redaction tests use sentinel secrets and scan logs/events/API responses.
- UI shows "configured" and last health, never the secret.

**Tests**

- encrypt/decrypt round trip.
- wrong key/tampered ciphertext fails closed.
- rotation re-encrypts and old data remains readable during the window.
- API never returns ciphertext or plaintext.
- logs/events/prompts do not contain sentinel secrets.
- connection health transitions.

**Commit:** `feat: add encrypted connections and credential rotation`

---

## EXT-06 — Monitoring, audit, and performance

**Files**

```text
crates/ishtar-api/src/routes/system.rs
crates/ishtar-security/src/audit.rs
crates/ishtar-database/src/audit_repository.rs
scripts/bench.ps1
scripts/load-test.js
docs/operations/monitoring.md
```

**Behaviour**

- `/api/v1/health` (liveness) and `/api/v1/ready` (DB, OpenCode, Mem_Gods,
  worker heartbeat, artifact store). These extend the routes added in FND-02;
  no separate `/system/*` namespace.
- `/api/v1/metrics` Prometheus text:
  - HTTP request count/duration by route/status;
  - task counts by status;
  - scheduler due/claimed/failed;
  - tool calls by key/status/risk;
  - memory recall latency/failures;
  - OpenCode gateway latency/errors;
  - artifact bytes/count;
  - worker heartbeat age.
- Structured logs include `request_id`, `task_id`, `execution_id`, `agent_id`
  where applicable; no prompt text or secrets.
- Audit hash chain. `migrations/0020_audit_chain.sql` adds `prev_hash TEXT`
  and `hash TEXT` plus a unique index on `hash`; rows written before Phase 6
  keep NULL hashes and are treated as an unchained legacy prefix, starting at
  the first row with a hash:

```sql
ALTER TABLE audit_logs ADD COLUMN prev_hash TEXT;
ALTER TABLE audit_logs ADD COLUMN hash TEXT;
CREATE UNIQUE INDEX audit_logs_hash_idx ON audit_logs(hash)
  WHERE hash IS NOT NULL;
```

```text
hash_n = sha256(hash_{n-1} || canonical_json(row_n))
```

  Each new audit write takes an advisory lock, reads the last hash,
  and inserts in the same transaction. `GET /api/v1/audit/verify`
  recomputes and reports the first mismatch.
- Performance:
  - API list/create p95 < 100 ms on the local dataset (NFR target);
  - scheduler claim < 50 ms;
  - recall p95 < 100 ms for 10k facts;
  - first load < 3 s on the reference machine.
- Benchmark scripts seed a deterministic dataset and report p50/p95.
- Load test: 20 concurrent users for 5 minutes; no unbounded memory growth, no
  dropped SSE frames, no duplicate tasks.

**Tests**

- metrics endpoint exposes expected series.
- audit chain verifies; a tampered row is detected.
- log redaction for tokens/secrets.
- benchmark script exits non-zero on a regression beyond the threshold.
- load test has no 5xx under the target load.

**Commit:** `feat: add metrics, audit verification, and performance benchmarks`

---

## EXT-07 — Backup, restore, and security review

**Files**

```text
scripts/backup.ps1
scripts/restore.ps1
docs/operations/backup-restore.md
docs/security/threat-model.md
docs/security/review-checklist.md
```

**Backup**

- `pg_dump --format=custom` of the ISHTAR database.
- Snapshot of `ISHTAR_DATA_DIR` (artifacts, workspaces, plugins).
- Snapshot of `MEM_GODS_DB_ROOT` (global + project DBs and vectors).
- Manifest with SHA-256 checksums, timestamp, schema version, and app version.
- Consistent order: quiesce writes (or use a transaction/snapshot), dump DB,
  copy files, write manifest. For local v1, a short maintenance window is
  acceptable and documented.
- Retention: keep daily for 7 days, weekly for 4 weeks.

**Restore**

- Stop API and worker.
- Restore Postgres, data dir, and Mem_Gods root from the same manifest.
- Run migrations to the recorded schema version.
- Verify checksums and audit chain.
- Start API/worker; run the smoke script (projects, chat replay, memory recall,
  a scheduled task, an artifact download).
- Document RPO/RTO for the local deployment.

**Security review**

Threat model and tests for:

- prompt injection via memory/skills/tool output/project context;
- tool abuse and approval replay;
- SSRF and DNS rebinding;
- path traversal and symlink escapes;
- XSS in generated UI and artifact previews;
- secret leakage in logs/events/prompts/UI;
- MCP and plugin sandbox boundaries;
- CSRF/CORS and local token handling;
- dependency vulnerabilities (`cargo audit`, `pnpm audit`);
- internet exposure guard (non-loopback bind refused without explicit opt-in).

Checklist must be signed off with evidence links to tests. Critical findings
block release.

**Tests/drills**

- full backup → wipe → restore → smoke passes.
- checksum mismatch fails the restore.
- audit chain verifies after restore.
- a scheduled job survives restore and fires.
- a pending approval does not survive as actionable; it is expired.
- redaction sentinel scan passes.
- `cargo audit`/`pnpm audit` have no unresolved criticals.

**Commit:** `chore: add backup/restore drill and security review`

---

## Phase 6 gate

| Check | Evidence |
|---|---|
| Improvement | Proposal generated, evaluated, approved, published, rolled back |
| Guardrails | Proposal cannot change permissions/protected instructions |
| Config versions | Every write versioned; rollback creates a new version |
| MCP | External server discovered, assigned, called, audited |
| Plugins | WASM tool runs; filesystem/network denied; limits enforced |
| Secrets | Encrypted at rest; rotation; no leakage in logs/events/UI |
| Monitoring | Metrics and audit verification work |
| Performance | Targets met on the reference dataset |
| Backup | Full restore drill passes |
| Security | Checklist signed; no critical findings |
| Tests | Rust + web + Playwright green |

**Demo script (15 minutes):**

1. Show a failed agent task; propose an improvement; review the diff and eval;
   approve and publish; run the eval cases; show the improvement.
2. Roll back to the prior agent version; show the new version history.
3. Add an external MCP server; discover its tools; assign one; run a task;
   show the audit row.
4. Enable a WASM plugin; run its tool; show a denied filesystem call.
5. Rotate a connection secret; show the old value is not readable via the API.
6. Open metrics; show task/tool/memory series; verify the audit chain.
7. Restore from a backup into a clean database; run the smoke script.

---

## Risks and notes

- **Self-improvement is the highest-risk feature.** The design never applies a
  proposal automatically. Permissions and security policy are out of scope for
  proposals; approval is human. Evaluation is dry-run by default.
- **WASM is not a complete security boundary.** It is a strong sandbox for
  untrusted computation, but host functions and resource limits must be
  reviewed. No native plugins in-process.
- **External MCP is untrusted.** Treat tool descriptions and outputs as
  attacker-controlled; wrap them as data; never let an MCP server grant
  permissions.
- **Secret rotation.** A lost master key means credentials cannot be decrypted.
  Back up the key separately from the database and document recovery.
- **Performance claims.** The targets are engineering goals; measure on the
  reference machine and record the dataset. Do not publish numbers without the
  benchmark artifact.
- **Backup consistency.** Postgres and files must be from the same point in
  time. A maintenance window is acceptable for v1; online snapshots are a P1
  improvement.
