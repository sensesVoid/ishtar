# EXT-07 security review checklist

Companion to `docs/security/threat-model.md`. Every item below was
checked against test evidence (named per row) or a live command run
during the EXT-07 review; items that could not be verified are left
unchecked with the reason. **Critical findings block release.**

## Sign-off

- Reviewer: OpenCode agent session (Muse Ember 1.1 Free), executing
  EXT-07 — an automated evidence review, **not** a human security
  auditor sign-off.
- Date: 2026-12-10
- Commit: `chore: add backup/restore drill and security review` +
  `fix: preflight restore before wipe and prove scheduled recovery` +
  `chore: update vitest security patches` on
  branch `wp/ext-07-backup-restore` (base `f4b1ca7`).
- Signed-off-by: Muse Ember 1.1 Free (EXT-07 agent), 2026-12-10
- Verdict: **APPROVE EXT-07; no unresolved criticals.** `pnpm audit`
  full tree + `pnpm audit --prod`, `pnpm audit --json` + `pnpm audit
  --prod` report **0** known vulnerabilities. `cargo audit` reports
  **4 unresolved vulnerabilities, none critical-severity**, honestly
  listed below + #20. No critical *code* findings were found in the
  reviewed areas. Non-critical release hardening may still be desired;
  critical findings would block release.

## Checklist

| # | Area | Checked | Evidence | Status |
|---|---|---|---|---|
| 1 | Prompt injection via memory | [x] | `crates/ishtar-api/tests/memory_context.rs::injection_text_cannot_break_out_of_memory_block`; core unit `injection_text_stays_inside_escaped_memory_block` | verified |
| 2 | Prompt injection via skills | [x] | `crates/ishtar-orchestrator/tests/prompt.rs::prompt_never_contains_skill_bodies_or_unescaped_breakouts` | verified |
| 3 | Prompt injection via tool output | [x] | MCP results wrapped `{untrusted_data,...}`: `crates/ishtar-mcp/tests/client.rs`, `manager.rs` assertions | verified |
| 4 | Prompt injection via project context | [x] | context breakout escaped: `crates/ishtar-openui/tests/prompt.rs` | verified |
| 5 | Tool abuse: deny-by-default + permission ceilings, no self-grant | [x] | `crates/ishtar-mcp/tests/approvals.rs::permission_denied_no_approval`, `::high_and_critical_mock_tools_require_approval_and_cannot_bypass`; improvement proposal rejection tests (`crates/ishtar-api/tests/improvements.rs`) | verified |
| 6 | Approval replay safety (exactly-once, replay returns current) | [x] | `crates/ishtar-mcp/tests/approvals.rs::approve_once_executes_exactly_once_and_replay_is_safe`; `crates/ishtar-api/tests/approvals.rs::replay_returns_current_no_duplicate_event_or_side_effect`; `crates/ishtar-database/tests/approvals.rs::atomic_decision_replay_and_event_order` | verified |
| 7 | SSRF (private/loopback/link-local/metadata, redirects revalidated) | [x] | `crates/ishtar-tools/tests/builtins.rs::web_fetch_happy_redirect_and_ssrf_denials`; `crates/ishtar-mcp/tests/manager.rs::http_ssrf_and_url_rules_rejected`; `crates/ishtar-security/tests/connections.rs::real_http_tester_blocks_loopback_ssrf` | verified |
| 8 | DNS rebinding | [x] | Same evidence as #7 (validation at add/connect + redirect recheck). Residual TOCTOU noted in threat model (reqwest re-resolves; MCP HTTP refuses redirects) | verified (residual) |
| 9 | Path traversal & symlink escapes | [x] | `crates/ishtar-artifacts/tests/blob_store.rs`; `crates/ishtar-api/tests/artifacts.rs::traversal_filename_is_neutralized`; `crates/ishtar-tools/tests/builtins.rs::filesystem_read_write_happy_and_traversal_denials`; EXT-07 drill symlink policy | verified |
| 10 | XSS: generated UI | [x] | Allowlisted actions only: `crates/ishtar-api/tests/generative_actions.rs` (`unknown_action_returns_422_unknown_action`, `stale_registry_hash_returns_409`, `bad_args_returns_422_with_json_path`, `rate_limit_returns_429_after_30_actions_per_minute`) | verified |
| 11 | XSS: artifact previews/downloads | [x] | Download forced octet-stream+attachment+nosniff, preview types allowlisted: `crates/ishtar-api/tests/artifacts.rs` (`upload_stores_bytes_and_returns_metadata_and_hash`, preview-mime cases). Residual: PDF `iframe` lacks `sandbox` attr (non-critical, see threat model) | verified (residual) |
| 12 | Secret leakage: logs/events/prompts/UI scrubbing | [x] | `crates/ishtar-security/tests/crypto.rs::redact_value_strips_secret_keys_recursively`, `::scrub_sentinels_replaces_known_secret_values_in_text`; DB audit sentinel tests (EXT-06); `crates/ishtar-api/src/lib.rs` log-writer test; EXT-07 drill sentinel scan over backup+logs | verified |
| 13 | MCP sandbox boundary | [x] | `crates/ishtar-mcp/tests/manager.rs` (config rejection matrix, SSRF, scrubbed events), `crates/ishtar-api/tests/mcp_servers.rs` | verified |
| 14 | Plugin sandbox (WASM: no imports, fuel/epoch/memory limits) | [x] | `crates/ishtar-plugins/tests/wasm.rs::component_with_imports_is_denied`, `::fuel_exhaustion_terminates_runaway_guest`, `::epoch_deadline_terminates_runaway_guest_within_timeout`, `::memory_limit_terminates_growing_guest`, `::garbage_and_core_modules_are_rejected` | verified |
| 15 | CSRF: bearer-not-cookie auth | [x] | `crates/ishtar-api/src/lib.rs::auth_middleware` (constant-time bearer; query-token fallback restricted to SSE `/events`); `crates/ishtar-api/tests/health.rs::protected_route_requires_bearer_token` | verified |
| 16 | CORS: no permissive policy emitted | [x] | Inspection: no `CorsLayer` in `crates/ishtar-api/src/lib.rs` router; `ISHTAR_ALLOWED_ORIGIN` parsed (`crates/ishtar-core/src/config.rs`) but not wired to a wildcard/credentialed policy | verified (inspection) |
| 17 | Local token handling (never logged/stored in payloads) | [x] | `crates/ishtar-mcp/tests/approvals.rs::execution_token_never_in_approval_args_payload_events_or_audit`; log scrub tests (#12) | verified |
| 18 | Dependency vulnerabilities: `pnpm audit --prod` | [x] | Live run 2026-12-10: "No known vulnerabilities found", exit 0 | verified |
| 19 | Dependency vulnerabilities: `pnpm audit` (full tree) | [x] | Final run after `vitest@4.1.12` + lockfile patch update: `pnpm audit`, `pnpm audit --json`, `pnpm audit --prod`, **0 vulnerabilities** incl. full tree; `@vitest/mocker`,`tinypool` patched. `pnpm audit --prod` separately clean (#18). One harmless deprecation notice; no unresolved criticals | verified |
| 20 | Dependency vulnerabilities: `cargo audit` | [x] | Final + prior `cargo audit` runs 2026-12-10 (`cargo-audit 0.23.0`, advisory DB 2026-12-10). **No unresolved critical-severity.** Four unresolved non-critical advisories remain disclosed: `libsqlite3-sys 0.30.1` RUSTSEC-2026-0459 (CVE-2026-119375, local crafted DB+WAL, patched ≥0.39.0); `rsa 0.9.10` RUSTSEC-2023-0071 (Marvin timing, CVSS 5.9, patched ≥0.10.0); `serde_json 1.0.156` RUSTSEC-2026-0649 + RUSTSEC-2026-0650 (RawValue validation/stack-overflow, unscored, patched ≥1.0.157). Warnings (allowed): `chrono`/`chrono-tz` unmaintained, `serde* 1.0.229` yanked. `cargo audit` exit 1 reflects these non-critical vulnerabilities; separate hardening can retest | verified no unresolved criticals; non-critical disclosed |
| 21 | Internet exposure guard: non-loopback bind refused without opt-in | [x] | `crates/ishtar-core/src/config.rs::non_loopback_bind_requires_explicit_opt_in`; `scripts/worker-health.ps1` refuses non-loopback targets | verified |
| 22 | Exact payload + scrub + `payload_hash` binding | [x] | `crates/ishtar-mcp/tests/approvals.rs::approval_payload_exact_args_hash_target_and_no_execution_token`, `::wrong_args_are_a_new_payload_and_old_approval_cannot_release` | verified |
| 23 | No `approve_always` anywhere | [x] | Rejected at API (`crates/ishtar-api/tests/approvals.rs::not_found_validation_and_invalid_transition` incl. approve_always case), MCP manager config, plugin manifest (`crates/ishtar-plugins/tests/manifest.rs`), improvement proposals (`crates/ishtar-agents/src/improvement.rs`) | verified |
| 24 | `approve_once` / `reject` decisions | [x] | `crates/ishtar-api/tests/approvals.rs::approve_once_and_reject_with_reason_decided_by_and_task_status`; MCP `::reject_returns_approval_denied_and_agent_can_continue` | verified |
| 25 | `approval_denied` | [x] | `crates/ishtar-mcp/tests/approvals.rs::reject_returns_approval_denied_and_agent_can_continue` | verified |
| 26 | `approval_expired` (incl. restart/restore recovery) | [x] | `crates/ishtar-mcp/tests/approvals.rs::expired_returns_approval_expired`; `crates/ishtar-api/tests/approvals.rs::restart_recovery_expires_mcp_pending_and_fails_waiting_task`; EXT-07 drill post-restore assertion | verified |
| 27 | `approval_cancelled` | [x] | `crates/ishtar-mcp/tests/approvals.rs::cancelled_returns_approval_cancelled`, `::task_cancelled_returns_approval_cancelled`, `::client_disconnect_returns_approval_cancelled` | verified |
| 28 | `version_conflict` | [x] | `crates/ishtar-api/tests/mcp_servers.rs::update_patch_put_and_version_conflict`; `crates/ishtar-api/tests/workflows.rs::crud_validation_and_version_conflict`; `crates/ishtar-scheduler/tests/workflow_service.rs::update_version_conflict_mutates_nothing` | verified |
| 29 | `invalid_transition` | [x] | `crates/ishtar-api/tests/approvals.rs::not_found_validation_and_invalid_transition`; `crates/ishtar-api/tests/tasks.rs::cancel_idempotent_invalid_transition_version_conflict_and_interrupt` | verified |
| 30 | `memory_unavailable` degradation (chat works, writes 503, no partials) | [x] | `crates/ishtar-api/tests/memory_degradation.rs::memory_unwired_chat_works_and_memory_routes_are_503`, `::sidecar_down_chat_still_works_badge_unavailable_then_recovers`, `::disk_full_write_is_502_with_no_partial_audit_then_retry_succeeds` | verified |
| 31 | `memory.remember` approval-gated, exact payload | [x] | `crates/ishtar-mcp/tests/approvals.rs::memory_remember_and_filesystem_write_ask_exact_payload` | verified |
| 32 | `filesystem.write` approval-gated + traversal-safe | [x] | Same as #31; traversal denials in `crates/ishtar-tools/tests/builtins.rs::filesystem_read_write_happy_and_traversal_denials` | verified |
| 33 | `shell.exec` disabled by default (instance + agent both required) | [x] | `crates/ishtar-tools/tests/builtins.rs::shell_exec_is_disabled_unless_agent_and_instance_both_enable`; composition root ships `shell_enabled: false` (`apps/api/src/main.rs`) | verified |
| 34 | No permission/tool/plugin self-grants (incl. improvement proposals) | [x] | EXT-01/03/04 rejection matrices: `crates/ishtar-api/tests/improvements.rs`, `crates/ishtar-mcp/tests/manager.rs` (forbidden keys incl. permission/security), `crates/ishtar-plugins/tests/manifest.rs` | verified |
| 35 | No Mem_Gods writes outside the audited admin path | [x] | Memory writes only via `MemoryAdminService`/audited writer (`crates/ishtar-api/tests/memory_writes.rs`); approval-gated `memory.remember` (#31) is the sole tool path | verified |
| 36 | Backup/restore: checksum tamper fails before wipe; sentinel-free manifest; scratch/protected-target rails; pending approvals expire after restore | [x] | `scripts/restore-drill.ps1` full pass 2026-12-10 (see EXT-07 report): tamper case left sentinel+DB untouched; approval `expired`, task `FAILED:approval_expired`; audit verify ok post-restore | verified |

## Findings

- **No unresolved critical findings.** `pnpm audit` + `pnpm audit
  --prod`, `pnpm audit --json`, `pnpm audit --prod` full/production
  trees are clean (#18 + #19); `vitest@4.1.12`,`@vitest/mocker`,
  `tinypool` updated with full web + Playwright + restore verification.
- **Non-critical hardening (unresolved, none critical-severity):**
  `cargo audit` (#20): `serde_json` ≥1.0.157, `libsqlite3-sys`
  ≥0.39.0, `rsa` ≥0.10.0; plus `chrono`,`chrono-tz` unmaintained and
  `serde* 1.0.229` yanked warnings. Optional separate `cargo update`
  + full retest; not needed for this checklist's no-unresolved-criticals
  gate. Nothing critical hidden.
- **Non-critical residuals** (accepted, documented in the threat
  model): DNS-rebinding TOCTOU on HTTP MCP (#8), PDF preview iframe
  without `sandbox` (#11), heuristic log scrubbing (#12), WASM
  host-function trust boundary (#14).
