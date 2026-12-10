# ISHTAR threat model

Scope: the local single-user ISHTAR deployment (API, worker,
Postgres, Mem_Gods sidecar, web UI) as reviewed for EXT-07, including
the backup/restore scripts. Evidence links point at the tests that
pin each mitigation; `docs/security/review-checklist.md` is the
signed review record for these items.

## Assets

- Local bearer token (`ISHTAR_AUTH_TOKEN`) and per-execution MCP
  tokens (`_execution_token`) — must never appear in logs, events,
  prompts, audit payloads, API responses, or backups.
- Encrypted credentials at rest (ChaCha20-Poly1305 via
  `ISHTAR_MASTER_KEY`/keyring) and the master key itself.
- Approval integrity: an approval releases exactly one exact payload,
  once; pending approvals must not survive restarts/restores as
  actionable.
- Task/event/memory integrity (audit hash chain verify, idempotency).
- Host filesystem outside the data dir / Mem_Gods root (traversal,
  symlink escapes, destructive restore).

## Actors & boundaries

- **Local user** (trusted operator, holds the bearer token).
- **Model/agent content** (untrusted data: memory, skills, tool and
  MCP output, project context, web content) crosses into prompts.
- **External MCP servers & WASM plugins** (untrusted code/output at a
  hard boundary; dispatch only through assignment + permission +
  approval gates).
- **Web attacker** (browser-origin requests; no cookie auth exists).
- **Backup thief / tamperer** (backup dirs are portable copies of all
  state; restore is a destructive operation).

## Threats, mitigations, evidence

### Prompt injection — memory, skills, tool output, project context

Memory is wrapped in an escaped, labelled `<memory>` block; skill
bodies never reach prompts unescaped; MCP/tool results are wrapped
as `{untrusted_data, server, tool, truncated}`; project/UI context
is escaped before interpolation. Injection text stays inert data.
Evidence: `crates/ishtar-api/tests/memory_context.rs::injection_text_cannot_break_out_of_memory_block`,
`crates/ishtar-orchestrator/tests/prompt.rs::prompt_never_contains_skill_bodies_or_unescaped_breakouts`,
`crates/ishtar-mcp/tests/client.rs` + `manager.rs` (`untrusted_data`
assertions), `crates/ishtar-openui/tests/prompt.rs` (context breakout escaped).
Residual: wrapping is a prompt-hygiene boundary, not a proof against
a sufficiently adversarial model — tool deny-by-default and approvals
remain the enforcement layer.

### Tool abuse & approval replay

Deny-by-default permission engine with instance ceilings agents can
only narrow; exact-payload approvals bind
`{agent_id, task_id, tool, args, target}` via `payload_hash` with
scrubbed payloads (no `_execution_token` recorded); `approve_once` /
`reject` only — `approve_always` is rejected at every surface
(API decision, MCP manager config, plugin manifest, improvement
proposals). Decisions are atomic and replay-safe (replay returns the
current record, no duplicate events/side effects); rejections fail
`approval_denied`, expiries `approval_expired`, cancellations
`approval_cancelled`; stale writes fail `version_conflict` /
`invalid_transition`. Evidence:
`crates/ishtar-mcp/tests/approvals.rs::approval_payload_exact_args_hash_target_and_no_execution_token`,
`::approve_once_executes_exactly_once_and_replay_is_safe`,
`::wrong_args_are_a_new_payload_and_old_approval_cannot_release`,
`::execution_token_never_in_approval_args_payload_events_or_audit`,
`crates/ishtar-api/tests/approvals.rs::replay_returns_current_no_duplicate_event_or_side_effect`,
`::restart_recovery_expires_mcp_pending_and_fails_waiting_task`
(also the restore path, see Backup threats).

### SSRF & DNS rebinding

`web.fetch`, the connection tester, and external MCP HTTP URLs share
one guard: http/https only, no embedded credentials, and
private/loopback/link-local/ULA/metadata/reserved addresses blocked
— including IPv6 literals and IPv4-mapped forms — revalidated on
every redirect hop and every (re)connect. Evidence:
`crates/ishtar-tools/tests/builtins.rs::web_fetch_happy_redirect_and_ssrf_denials`,
`crates/ishtar-mcp/tests/manager.rs::http_ssrf_and_url_rules_rejected`,
`crates/ishtar-security/tests/connections.rs::real_http_tester_blocks_loopback_ssrf`.
Residual (accepted, non-critical): validation happens at
add/connect time; reqwest re-resolves DNS at connect, so a
time-of-check/time-of-use DNS-rebinding gap remains for HTTP MCP
transports (redirects are refused there, which narrows it).
Pinning resolved IPs needs transport support rmcp does not expose.

### Path traversal & symlink escapes

Artifact blob store canonicalises and confines to the store root
rejecting `..`, absolute paths, and symlinked final components;
filesystem tools reject lexical traversal and symlinked components;
MCP stdio working dirs and plugin install roots are
canonicalisation-checked; backup/restore refuse symlinked source
components and restore rejects symlink escapes inside a backup.
Evidence: `crates/ishtar-artifacts/tests/blob_store.rs`,
`crates/ishtar-tools/tests/builtins.rs::filesystem_read_write_happy_and_traversal_denials`,
`crates/ishtar-api/tests/artifacts.rs::traversal_filename_is_neutralized`,
`scripts/restore-drill.ps1` (backup symlink policy is fail-closed;
restore symlink-escape scan).

### XSS — generated UI & artifact previews

Generated UI renders through an allowlisted component registry
(actions validated server-side: unknown action/args 422, stale
registry 409, rate-limited) — model output is never raw HTML.
Artifact downloads are forced `application/octet-stream` +
attachment + `nosniff`; previews are inline only for safe types and
code previews are escaped/highlighted (`escapeHtml` fallback).
Evidence: `crates/ishtar-api/tests/generative_actions.rs`,
`crates/ishtar-api/tests/artifacts.rs` (download headers, preview
types). Residual (non-critical): PDF previews use an `<iframe>`
without a `sandbox` attribute over a blob URL; modern browser PDF
viewers isolate PDF script from the embedding origin, but adding
`sandbox` is a cheap hardening follow-up.

### Secret leakage — logs, events, prompts, UI

Central scrubbing strips secret-shaped keys/values (including
hyphenated/camelCase variants) from persisted audit payloads, event
payloads, tracing output (redacting writer), MCP/plugin configs and
tool results; approval payloads are scrubbed before recording and
`payload_hash` binds the scrubbed form. Public API views expose
`secret_configured`/`has_secret_ref` only. Evidence:
`crates/ishtar-security/tests/crypto.rs::redact_value_strips_secret_keys_recursively`,
`::scrub_sentinels_replaces_known_secret_values_in_text`,
`crates/ishtar-database` audit-chain sentinel tests (EXT-06),
`crates/ishtar-api/src/lib.rs::redacting_writer_scrubs_sentinel_secrets`,
plus the EXT-07 drill sentinel scan (scratch auth token absent from
every backup file and API log). Residual: scrubbing is heuristic —
bare keyword masking can over-redact innocent words (EXT-06 note);
defense-in-depth, not the only barrier (tokens are also never
stored in DB rows by design).

### MCP & plugin sandbox boundaries

External MCP: stdio servers run directly (no shell) with inherited
env cleared, restricted working dirs, `secret_ref`-only config, and
results wrapped/scrubbed/capped; assignment is explicit and never
auto-granted; dispatch passes the same permission/approval/budget
gate as built-ins. Plugins: WASM components run with an empty
linker (no WASI/filesystem/network imports — import-bearing
components are denied), under fuel/epoch/memory limits; bundle
install is root-confined and symlink-checked. Evidence:
`crates/ishtar-mcp/tests/manager.rs`, `crates/ishtar-api/tests/mcp_servers.rs`,
`crates/ishtar-plugins/tests/wasm.rs::component_with_imports_is_denied`,
`::fuel_exhaustion_terminates_runaway_guest`,
`::epoch_deadline_terminates_runaway_guest_within_timeout`,
`::memory_limit_terminates_growing_guest`.
Residual: WASM is a strong sandbox for untrusted computation, not a
complete boundary — host functions and limits are the real policy;
no native in-process plugins exist.

### CSRF / CORS & local token handling

Authentication is a bearer token in the `Authorization` header
(constant-time compared) — there is no cookie/session auth, so
classic CSRF has no ambient credential to ride. The API router
registers **no CORS layer** (no `Access-Control-Allow-Origin` is
emitted; the parsed `ISHTAR_ALLOWED_ORIGIN` setting is not wired
into a permissive policy) — cross-origin browser reads are denied
by default. The single query-token fallback is restricted to the
SSE `/events` route (EventSource cannot set headers) and is never
logged. Evidence: `crates/ishtar-api/src/lib.rs::auth_middleware`,
`crates/ishtar-api/tests/health.rs::protected_route_requires_bearer_token`
(plus EXT-06 metrics-auth test). Residual: any future cookie auth
must revisit CSRF explicitly.

### Internet exposure guard

Non-loopback bind addresses are refused at config load unless
`ISHTAR_ALLOW_NON_LOOPBACK=true` is set deliberately. Evidence:
`crates/ishtar-core/src/config.rs::non_loopback_bind_requires_explicit_opt_in`.
Note: setting the opt-in is an operator decision to accept LAN (not
internet) exposure of a bearer-token API; there is no TLS in local
v1, so non-loopback use should sit behind a trusted network/proxy.

### Backup & restore specific threats

- **Tampered backup → destructive restore:** restore recomputes all
  SHA-256 checksums, requires exact file-set equality, scans the
  manifest for secret sentinels, and rejects symlink escapes —
  all **before** any wipe/DB change. Drill-proven
  (`scripts/restore-drill.ps1` tamper case: sentinel file + DB row
  untouched).
- **Wrong-target wipe:** scratch-only defaults, protected-path
  refusals (shared Mem_Gods root, repo tree, `.dev`), database-name
  guards (`postgres` refused always; `ishtar` refused in scratch
  mode), and pre-delete rechecks.
- **Pending approval resurrection:** restoring a dump containing a
  `WAITING_APPROVAL` task does not revive it — the API start during
  `-RunMigrations`/smoke expires its pending approvals and fails the
  task `approval_expired` (drill-proven). Restoring with
  `-SkipSmoke` and no `-RunMigrations` skips that start; the expiry
  then happens on the next real API start (still fail-safe: the
  waiter is dead, so nothing can approve against it meanwhile —
  waiters are in-process).
- **Secrets in backup at rest:** dumps contain encrypted credential
  ciphertext and full memory/event history. Mitigation is
  operational: ACL-protect backup dirs, never commit them, keep
  `ISHTAR_MASTER_KEY` separate (see `docs/operations/backup-restore.md`).
- **Tool/permission surface in restored state:** restore is a byte
  copy — it cannot grant permissions the backed-up DB did not
  already have, and approval flows after restore keep the exact
  gates above (`memory.remember`, `filesystem.write` ask;
  `shell.exec` ships disabled:
  `crates/ishtar-tools/tests/builtins.rs::shell_exec_is_disabled_unless_agent_and_instance_both_enable`).

## Dependency vulnerabilities

`pnpm audit --prod` is clean. The full `pnpm audit` reports two
**critical** advisories in the dev-only tree (`tinypool` ≤2.1.0 /
<2.1.2 via vitest) and three moderates (`vitest`/`@vitest/mocker`
<4.1.11/4.1.12) — see the review checklist; these block a release
verdict until the dev toolchain is updated (tracked there, out of
EXT-07's file scope). `cargo audit` (0.23.0, 2026-12-10) reports 4
unresolved vulnerabilities — `serde_json` 1.0.156 ×2 (patched
≥1.0.157), `libsqlite3-sys` 0.30.1 (local DB+WAL file issue, patched
≥0.39.0), `rsa` 0.9.10 (Marvin timing, CVSS 5.9, patched ≥0.10.0) —
none critical-severity, plus unmaintained/yanked warnings; tracked
in the checklist as release-blocking until a dedicated dependency
update lands.
