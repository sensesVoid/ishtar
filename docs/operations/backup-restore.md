# Backup & restore runbook (local v1)

EXT-07 provides a consistent local backup of the three ISHTAR state
stores plus a fail-closed restore:

| Store | Source env | In backup |
|---|---|---|
| PostgreSQL (`ishtar` DB) | `DATABASE_URL` | `database.dump` (`pg_dump --format=custom`) |
| Artifacts / workspaces / plugins | `ISHTAR_DATA_DIR` | `data-dir/` |
| Mem_Gods global + project DBs/vectors | `MEM_GODS_DB_ROOT` | `mem-gods-db-root/` |

Scripts: `scripts/backup.ps1`, `scripts/restore.ps1`,
`scripts/smoke-restore.ps1`, drill: `scripts/restore-drill.ps1`.

## Prerequisites

- PowerShell 5.1+.
- PostgreSQL tools: either local `pg_dump`/`psql`/`pg_restore` on
  PATH, **or** Docker with a running `postgres:16` container passed
  as `-Container <name>` (tools then run via `docker exec`/`docker cp`).
- The API and worker must be **stopped** for a consistent backup and
  restore (short local maintenance window; see RPO/RTO below).
- `cargo build -p ishtar-server` for the restore migration step.

## Backup

```powershell
# stop ishtar-server + ishtar-worker first (no processes, API port closed)
./scripts/backup.ps1 `
  -BackupDir C:\backups\ishtar\daily\2026-12-10 `
  -DatabaseUrl $env:DATABASE_URL `
  -DataDir $env:ISHTAR_DATA_DIR `
  -MemGodsRoot $env:MEM_GODS_DB_ROOT `
  -RequireStopped -Container infrastructure-postgres-1 `
  -ApplyRetention -RetentionDaily 7 -RetentionWeekly 4
```

Consistent order inside `backup.ps1`:

1. Validate required inputs; refuse `-BackupDir` inside the repo
   tree or overlapping the source trees; refuse a non-empty existing
   `-BackupDir` (never overwrite a previous backup).
2. Verify stopped (`-RequireStopped`: no `ishtar-server` /
   `ishtar-worker` processes and nothing accepting on `-ApiPort`,
   default 3001) — or take the documented risk path
   `-AllowRunning -MaintenanceConfirm` (snapshot may be torn).
3. `pg_dump --format=custom` → `database.dump`.
4. Copy `ISHTAR_DATA_DIR` → `data-dir/` and `MEM_GODS_DB_ROOT` →
   `mem-gods-db-root/`. Any symlinked path component fails closed.
5. Detect `schema_version` = actual `max(version)` from
   `_sqlx_migrations` (mismatch with `-SchemaVersion` throws) and
   `app_version` from `apps/api/Cargo.toml` (or `-AppVersion`).
6. Compute SHA-256 + size for every file and write `manifest.json`
   **last** (`version: 1`, `created_at`, `app_version`,
   `schema_version`, `database_dump`, `data_dir`, `mem_gods_root`,
   `checksums[]`). The manifest contains no URLs or secrets. A
   backup interrupted before this step has no manifest and
   `restore.ps1` refuses it — delete the partial dir and retry.
7. Retention (opt-in `-ApplyRetention`): when the backup dir's parent
   is named `daily` or `weekly`, sibling dirs containing a
   `manifest.json` are pruned to the newest 7 daily / 4 weekly by
   last-write time. Other layouts are left untouched (warning).

**Protect backup directories like production data.** The dump
contains the full database (including encrypted credential material —
ciphertext only) and the Mem_Gods tree contains memory contents.
Restrict ACLs accordingly, and back up `ISHTAR_MASTER_KEY` (or the OS
keyring entry) **separately**: without the master key, restored
encrypted credentials cannot be decrypted (by design — losing the
key is losing the credentials).

Scheduling example (Windows Task Scheduler, daily 03:00): run the
backup command above with `-BackupDir ...\daily\yyyy-MM-dd` after
stopping the services, then restart them. `scripts/restore-drill.ps1`
exercises the whole flow on scratch infrastructure.

## Restore

```powershell
# stop ishtar-server + ishtar-worker first
./scripts/restore.ps1 `
  -BackupDir C:\backups\ishtar\daily\2026-12-10 `
  -DatabaseUrl $env:DATABASE_URL `
  -DataDir <new-data-dir> -MemGodsRoot <new-mem-root> `
  -RequireStopped -RunMigrations -Wipe `
  -Container infrastructure-postgres-1
```

Fail-closed order inside `restore.ps1`:

1. **Verify first, touch nothing:** parse `manifest.json`
   (version/timestamp/versions), scan it for secret sentinels
   (`_execution_token`, `postgres://`, `DATABASE_URL`, bearer /
   password / api-key markers), reject symlink escapes inside the
   backup, and recompute every checksum. Any mismatch, missing, or
   extra file throws **before** any deletion or DB change
   (proven by the drill's tamper case).
2. Verify API+worker stopped (`-RequireStopped`).
3. **Preflight, still before any wipe:** validate the PostgreSQL
   tool path (explicit `-Container` wins and is checked incl.
   in-container `pg_restore`/`psql`; otherwise local `psql` +
   `pg_restore` must exist) and, when the API will start, the server
   binary, Mem_Gods sidecar, and smoke script. Failures leave
   targets and database untouched (drill cases I-1A/B/C).
4. Wipe/create targets (`-Wipe` required to replace non-empty
   targets), `DROP DATABASE … WITH (FORCE)` + `CREATE DATABASE`,
   `pg_restore`, copy both trees from the same manifest.
5. `-RunMigrations`: start the API once with migrations enabled.
   SQLx migrates to the binary's latest schema; restore then verifies
   `_sqlx_migrations` max equals the **recorded** `schema_version`.
   Restoring an older backup with a newer binary therefore fails the
   equality check by design — restore with the matching app version
   (git checkout the recorded `app_version`), or restore the dump
   only and accept the forward migration explicitly.
   Starting the API also runs restart recovery: tasks in
   `WAITING_APPROVAL` have their pending approvals force-expired and
   fail `approval_expired` (retryable) — a pending approval never
   survives a restore as actionable.
6. Smoke (default; `-SkipSmoke` to skip) runs
   `scripts/smoke-restore.ps1`: health, ready, audit-chain verify,
   projects, SSE event replay (`/api/v1/events?after=0`), memory
   recall, schedule run-now, artifact download.

### Safety rails

- `-ScratchOnly` is the default: targets must live under
  `-ScratchRoot` (default `%TEMP%\opencode`) and the database name
  must look scratch-scoped (`scratch|verify|smoke|drill|ext07|restore`;
  never `ishtar`/`postgres`).
- Even with `-AllowNonScratch`, targets overlapping the shared
  Mem_Gods root (`C:\Users\geral\mem_gods`), the repo tree, or repo
  `.dev` are refused, as is the `postgres` maintenance database.
- Restore never kills processes it did not start; directory wipes
  re-run the protection checks immediately before deletion.

## RPO / RTO (local v1)

- **RPO** = time since the last successful backup. With the daily
  schedule above, up to ~24 h of changes can be lost (tasks, events,
  artifacts, memory facts written after the dump are not recoverable).
  There is no WAL archiving/PITR in v1; run backups more often if
  that RPO is unacceptable.
- **RTO** = stop services + verify checksums + drop/restore + copy +
  migrate + smoke. At the drill's scale (small scratch DB ≈ 96 KB
  dump, 1 artifact, 1 memory DB) the restore+smoke phase completed
  in well under a minute once the API binary existed; production RTO
  scales with dump/tree size and disk speed. Measure yours with
  `Measure-Command { ./scripts/restore.ps1 ... }` during a drill.
- Maintenance window: backups/restores require the API+worker
  stopped (seconds-to-minutes of downtime depending on size).

## Drill

`scripts/restore-drill.ps1` proves the whole loop on disposable
infrastructure (`ishtar_ext07_verify` container/DB under
`%TEMP%\opencode\ishtar_ext07_verify`): seed project/artifact/
memory/schedule/pending-approval → stop → backup (+retention,
sentinel scan) → tampered-copy restore must fail before any wipe →
wipe DB+dirs → restore + migrations + smoke → pending approval
expired (`approval_expired`) → worker fires the restored schedule.
It never touches the shared `ishtar` DB or Mem_Gods root.
