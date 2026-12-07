# Operations Runbook — Local Development and the Phase 0 Gate

This runbook covers running ISHTAR locally and demonstrating the Phase 0
foundation gate. It is the operator companion to the root `README.md`.

---

## 1. Services

| Service | Default address | Started by |
|---|---|---|
| PostgreSQL 16 | `127.0.0.1:5432` (db `ishtar`, user/pass `ishtar`/`ishtar`) | `docker compose -f infrastructure/docker-compose.yml up -d postgres` |
| ISHTAR API (`ishtar-server`) | `http://127.0.0.1:3001` | `cargo run -p ishtar-server` or `scripts/dev.ps1` |
| Web shell (Vite) | `http://localhost:5173` | `pnpm --filter web dev` or `scripts/dev.ps1` |

The API and worker are separate processes; Phase 0 only runs the API (the worker
is a health-only stub). Both read the same `.env`.

## 2. First-time setup

```powershell
pnpm install
docker compose -f infrastructure/docker-compose.yml up -d postgres
./scripts/init-dev.ps1
```

`init-dev.ps1` creates `.env` from `.env.example`, generates
`ISHTAR_AUTH_TOKEN` and `ISHTAR_MASTER_KEY` when blank, and prints the bearer
token. Copy the token; you need it to open the shell.

## 3. Start the stack

```powershell
./scripts/dev.ps1
```

This checks/starts Postgres, then launches the API and web shell in separate
windows and prints `http://localhost:5173/?token=<token>`. Open that URL.

To run the halves manually, use `cargo run -p ishtar-server` and
`pnpm --filter web dev` in two terminals.

## 4. Phase 0 gate demo (about 5 minutes)

Narrate the exit criteria while you click through them.

1. **Open the app** at `http://localhost:5173/?token=<token>`. The header shows
   the API and event-stream status as `open`/healthy.
2. **Create a project** — go to *Projects*, enter e.g. `Q1 Research`, click
   *Create project*.
3. **See it live** — the project appears in the list, and *Activity* shows
   `project.created` for it without a refresh.
4. **Stop the API** — press Ctrl+C in the API window. Reload the page; the shell
   shows an honest error state (it does not silently pretend to be connected).
5. **Start the API again** — `cargo run -p ishtar-server`. Reload the page; the
   project is still listed and `project.created` is still in *Activity*. The
   browser reconnects and replays from `Last-Event-ID` with no duplicate rows.
6. **Run the checks** — the commands in section 6 are green.

### Automated equivalent

`scripts/gate-phase-0.ps1` performs the same assertions without a browser and
exits non-zero on any failure. Stop `dev.ps1` first (it holds port 3001):

```powershell
./scripts/gate-phase-0.ps1
```

It starts its own API, then asserts:

| Check | How it is verified |
|---|---|
| API builds and starts | server binary built; `/api/v1/health` returns `ok` |
| Health / readiness | `/api/v1/health` and `/api/v1/ready` return `{"status":"ok"}` |
| Auth enforced | no token → 401; wrong token → 401 |
| SSE live delivery | a `project.created` frame arrives over the stream |
| Project listed | `GET /api/v1/projects` includes the new project |
| Events replay | `GET /api/v1/events?after=0` returns the ordered `project.created` |
| Project persists | after an API restart the project is still listed |
| Events persist | after an API restart the event is still replayed |

Record the command output with the work package; the gate is the Phase 0 exit
evidence.

## 5. Verifying the event log by hand

`GET /api/v1/events` is a `text/event-stream`, so `curl`/`Invoke-WebRequest`
will not return — it streams forever. Read a bounded slice instead:

```powershell
# First few frames only (PowerShell): use the gate script, or:
curl.exe -N -H "Authorization: Bearer <token>" "http://127.0.0.1:3001/api/v1/events?after=0"
# Ctrl+C after the replay burst.
```

Each frame carries `id:` (the monotonic `seq`), `event:` (the type), and `data:`
(the full `EventEnvelope` JSON, including `data.id` and `data.name` for
`project.created`).

## 6. Test commands

```powershell
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
pnpm --filter web lint
pnpm --filter web typecheck
pnpm --filter web test
pnpm --filter web build
pnpm --filter web e2e
```

`cargo test` and `pnpm --filter web e2e` require the Docker Postgres to be up.
`sqlx` offline mode is not used in v1, so `DATABASE_URL` must be set (it is read
from `.env` by the app; export it in the shell for bare `cargo` commands).

## 7. Troubleshooting

- **Port `5432` in use / Postgres unreachable** — another Postgres may be
  running. Either use it (set `DATABASE_URL`) or stop it and let Compose bind
  5432. `docker compose ... up -d postgres` then `docker compose ... ps` to
  confirm health.
- **Port `3001` in use** — the gate refuses to run and `dev.ps1` will fail to
  bind. Stop the stray process, or set `ISHTAR_BIND_ADDR` to a free loopback
  port and update the Vite proxy target to match.
- **Port `5173` in use** — Vite picks the next free port; use the URL it prints,
  or free 5173.
- **`DATABASE_URL: is required` at startup** — `.env` is missing the value.
  Re-run `init-dev.ps1`, then set `DATABASE_URL` in `.env`.
- **`401 unauthorized` in the shell** — stale/missing token. Reopen with
  `?token=<token>` from `init-dev.ps1`.
- **Migrations did not run** — the API runs migrations by default outside prod.
  If the schema is behind in prod, set `ISHTAR_RUN_MIGRATIONS=true` deliberately.
- **`sqlx` "no cached data" / offline errors** — not supported in v1; ensure a
  live `DATABASE_URL` is reachable.

## 8. Data and reset

- Local state lives in Postgres (volume `ishtar_pg`) and `ISHTAR_DATA_DIR`
  (default `./.dev/data`). `.env` and `.dev/` are git-ignored.
- To reset the database: `docker compose -f infrastructure/docker-compose.yml
  down -v` (drops the `ishtar_pg` volume), then start Postgres again; the API
  re-applies migrations on next start.
- Regenerate secrets at any time by clearing `ISHTAR_AUTH_TOKEN` /
  `ISHTAR_MASTER_KEY` in `.env` and re-running `init-dev.ps1`.