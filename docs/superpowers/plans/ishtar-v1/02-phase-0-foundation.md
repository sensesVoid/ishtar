# Phase 0 — Foundation

**Duration:** Week 1
**Goal:** A running walking skeleton: browser → Axum API → PostgreSQL → SSE →
browser, with persisted state and restart recovery.
**Exit criteria (PRD):** Frontend communicates with a running Rust backend and
persists basic records.

---

## Deliverables

- Rust workspace and React app that build from a clean checkout.
- Validated configuration, structured errors, tracing, health and readiness.
- PostgreSQL 16 schema with migrations and project/session repositories.
- Durable event log and SSE stream with replay.
- Web shell that lists projects, creates one, and shows live events.
- Docker Compose, `.env.example`, dev scripts, CI, README.
- A gate demo that survives an API restart.

## Out of scope

- OpenCode calls.
- Chat or messages beyond the schema.
- Mem_Gods.
- Authentication beyond a local bearer token placeholder.
- Any agent functionality.

---

## FND-01 — Workspace, toolchain, and CI

**Files**

```text
Cargo.toml
rust-toolchain.toml
.gitignore
.github/workflows/ci.yml
apps/api/Cargo.toml
apps/api/src/main.rs
apps/worker/Cargo.toml
apps/worker/src/main.rs
crates/ishtar-domain/{Cargo.toml,src/lib.rs}
crates/ishtar-protocol/{Cargo.toml,src/lib.rs}
crates/ishtar-core/{Cargo.toml,src/lib.rs}
crates/ishtar-database/{Cargo.toml,src/lib.rs}
crates/ishtar-events/{Cargo.toml,src/lib.rs}
crates/ishtar-api/{Cargo.toml,src/lib.rs}
package.json
pnpm-workspace.yaml
```

**Step 1: Create the workspace**

Root `Cargo.toml`:

```toml
[workspace]
resolver = "2"
members = ["apps/api", "apps/worker", "crates/*"]

[workspace.package]
edition = "2024"
rust-version = "1.97"
license = "MIT"

[workspace.dependencies]
anyhow = "1"
async-trait = "0.1"
axum = { version = "0.8", features = ["macros"] }
chrono = { version = "0.4", features = ["serde"] }
dotenvy = "0.15"
serde = { version = "1", features = ["derive"] }
serde_json = "1"
sqlx = { version = "0.8", features = [
  "runtime-tokio-rustls", "postgres", "uuid", "chrono", "json", "migrate", "macros"
] }
thiserror = "2"
tokio = { version = "1", features = ["full"] }
tower = "0.5"
tower-http = { version = "0.6", features = ["cors", "trace", "request-id", "limit"] }
tracing = "0.1"
tracing-subscriber = { version = "0.3", features = ["env-filter", "json"] }
uuid = { version = "1", features = ["v7", "serde"] }
```

`rust-toolchain.toml`:

```toml
[toolchain]
channel = "1.97.1"
components = ["rustfmt", "clippy"]
```

Each crate starts with a `lib.rs` doc comment and no code. `apps/api` has a
`main.rs` that prints a startup line; `apps/worker` does the same.

**Step 2: Add the frontend workspace**

`pnpm-workspace.yaml`:

```yaml
packages:
  - "apps/web"
```

Root `package.json`:

```json
{
  "name": "ishtar",
  "private": true,
  "packageManager": "pnpm@12.26.0",
  "scripts": {
    "dev:web": "pnpm --filter web dev",
    "test:web": "pnpm --filter web test",
    "build:web": "pnpm --filter web build"
  }
}
```

**Step 3: Add CI**

`.github/workflows/ci.yml` runs on push/PR:

```yaml
name: ci
on: [push, pull_request]
jobs:
  rust:
    runs-on: ubuntu-latest
    services:
      postgres:
        image: postgres:16
        env:
          POSTGRES_USER: ishtar
          POSTGRES_PASSWORD: ishtar
          POSTGRES_DB: ishtar
        ports: ["5432:5432"]
        options: >-
          --health-cmd "pg_isready -U ishtar"
          --health-interval 5s --health-timeout 5s --health-retries 10
    env:
      DATABASE_URL: postgres://ishtar:ishtar@localhost:5432/ishtar
      ISHTAR_AUTH_TOKEN: test-token
    steps:
      - uses: actions/checkout@v4
      - uses: dtolnay/rust-toolchain@stable
        with: { toolchain: "1.97.1", components: "rustfmt,clippy" }
      - run: cargo fmt --all --check
      - run: cargo clippy --workspace --all-targets -- -D warnings
      - run: cargo test --workspace
```

The web job is added in FND-05.

**Step 4: Verify and commit**

```powershell
cargo check --workspace
pnpm install
git add Cargo.toml rust-toolchain.toml apps crates package.json pnpm-workspace.yaml .github .gitignore
git commit -m "chore: scaffold rust workspace and web package"
```

Expected: `cargo check` succeeds; `pnpm install` creates a lockfile.

---

## FND-02 — Config, errors, telemetry, health

**Files**

```text
crates/ishtar-core/src/{lib.rs,config.rs,error.rs}
crates/ishtar-api/src/{lib.rs,state.rs,error.rs}
crates/ishtar-api/src/routes/{mod.rs,health.rs}
apps/api/src/main.rs
```

**Interfaces**

```rust
// ishtar-core/src/config.rs
#[derive(Clone, Debug)]
pub struct Settings {
    pub env: Environment,
    pub bind_addr: SocketAddr,
    pub public_url: String,
    pub allowed_origin: String,
    pub database_url: String,
    pub auth_token: String,
    pub data_dir: PathBuf,
}
impl Settings {
    pub fn from_env() -> Result<Self, ConfigError>;
    pub fn from_iter<I: IntoIterator<Item = (String, String)>>(iter: I) -> Result<Self, ConfigError>;
}
```

```rust
// ishtar-api/src/error.rs
#[derive(Debug, thiserror::Error)]
pub enum ApiError {
    #[error("validation failed: {0}")]
    Validation(String),
    #[error("unauthorized")]
    Unauthorized,
    #[error("not found")]
    NotFound,
    #[error("conflict: {0}")]
    Conflict(String),
    #[error("service unavailable: {0}")]
    Unavailable(String),
    #[error(transparent)]
    Internal(#[from] anyhow::Error),
}
impl IntoResponse for ApiError { /* status + JSON envelope */ }
```

**Step 1: Write failing tests**

```rust
// crates/ishtar-core/src/config.rs (test module)
#[test]
fn missing_database_url_is_rejected() {
    let err = Settings::from_iter([("ISHTAR_AUTH_TOKEN".into(), "t".into())]).unwrap_err();
    assert_eq!(err.field, "DATABASE_URL");
}

#[test]
fn defaults_are_local_safe() {
    let s = Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "t".into()),
    ]).unwrap();
    assert_eq!(s.bind_addr.to_string(), "127.0.0.1:3001");
    assert_eq!(s.allowed_origin, "http://localhost:5173");
}

#[test]
fn non_loopback_bind_requires_explicit_opt_in() {
    let err = Settings::from_iter([
        ("DATABASE_URL".into(), "postgres://x".into()),
        ("ISHTAR_AUTH_TOKEN".into(), "t".into()),
        ("ISHTAR_BIND_ADDR".into(), "0.0.0.0:3001".into()),
    ]).unwrap_err();
    assert_eq!(err.field, "ISHTAR_BIND_ADDR");
}
```

```rust
// crates/ishtar-api/tests/health.rs
#[tokio::test]
async fn health_returns_ok() { /* GET /api/v1/health -> 200 {"status":"ok"} */ }

#[tokio::test]
async fn ready_returns_503_when_readiness_fails() {
    // AppState with FailReadiness
    // GET /api/v1/ready -> 503 {"status":"unavailable"}
}

#[tokio::test]
async fn protected_route_requires_bearer_token() {
    // GET /api/v1/projects without token -> 401
}
```

**Step 2: Run the tests to verify they fail**

```powershell
cargo test -p ishtar-core -p ishtar-api
```

Expected: FAIL — modules and routes do not exist.

**Step 3: Implement**

- `Settings::from_iter` reads keys, applies defaults, parses `SocketAddr`,
  validates lengths, and rejects a non-loopback bind unless
  `ISHTAR_ALLOW_NON_LOOPBACK=true`. This is a safety default, not a substitute
  for real auth.
- `ApiError` maps: `Validation` 422 `validation_error`, `Unauthorized` 401
  `unauthorized`, `NotFound` 404 `not_found`, `Conflict` 409 `conflict`,
  `Unavailable` 503 `service_unavailable`, `Internal` 500 `internal_error`.
  Internal details are logged, never returned.
- `AppState` is `Clone` and holds `Arc<dyn Readiness>`, `Settings`, and later
  the repositories.
- `readiness` calls `SELECT 1` with a 2 s timeout.
- Auth middleware constant-time compares the bearer token. Health and
  readiness are exempt.
- `tracing_subscriber` uses JSON in `prod`, pretty in `dev`; `RUST_LOG`
  overrides.

```rust
pub trait Readiness: Send + Sync {
    fn check(&self) -> impl Future<Output = Result<(), String>> + Send;
}
```

Use `async_trait` if the `impl Future` signature causes object-safety issues;
`Arc<dyn Readiness>` needs an object-safe method, so prefer:

```rust
#[async_trait::async_trait]
pub trait Readiness: Send + Sync {
    async fn check(&self) -> Result<(), String>;
}
```

**Step 4: Run the tests to verify they pass**

```powershell
cargo test -p ishtar-core -p ishtar-api
```

Expected: PASS — 3 config tests + 3 API tests.

**Step 5: Commit**

```powershell
git add crates/ishtar-core crates/ishtar-api apps/api
git commit -m "feat: add validated config, errors, telemetry, and health endpoints"
```

---

## FND-03 — PostgreSQL, migrations, and base repositories

**Prerequisite:** PostgreSQL 16 running. Preferred:

```powershell
docker compose up -d postgres
```

Fallback: install PostgreSQL 16, create role/database `ishtar`/`ishtar`/`ishtar`.

**Files**

```text
infrastructure/docker-compose.yml
migrations/0001_foundation.sql
crates/ishtar-domain/src/{lib.rs,project.rs,session.rs}
crates/ishtar-core/src/ports/{mod.rs,project_repository.rs,session_repository.rs}
crates/ishtar-database/src/{lib.rs,migrate.rs,project_repository.rs,session_repository.rs}
crates/ishtar-api/src/routes/{projects.rs,sessions.rs}
crates/ishtar-api/tests/projects.rs
```

**Schema**

`migrations/0001_foundation.sql`:

```sql
CREATE EXTENSION IF NOT EXISTS pgcrypto;

CREATE TABLE projects (
  id           UUID PRIMARY KEY,
  name         TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 120),
  description  TEXT,
  instructions TEXT NOT NULL DEFAULT '',
  status       TEXT NOT NULL DEFAULT 'active'
               CHECK (status IN ('active', 'archived')),
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  archived_at  TIMESTAMPTZ
);

CREATE TABLE sessions (
  id                  UUID PRIMARY KEY,
  project_id          UUID REFERENCES projects(id) ON DELETE SET NULL,
  title               TEXT NOT NULL CHECK (char_length(title) BETWEEN 1 AND 200),
  opencode_session_id TEXT UNIQUE,
  model_provider      TEXT,
  model_id            TEXT,
  status              TEXT NOT NULL DEFAULT 'active'
                      CHECK (status IN ('active', 'archived')),
  metadata            JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at          TIMESTAMPTZ NOT NULL DEFAULT now(),
  archived_at         TIMESTAMPTZ
);
CREATE INDEX sessions_project_idx ON sessions(project_id, updated_at DESC);

CREATE TABLE messages (
  id                  UUID PRIMARY KEY,
  session_id          UUID NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
  opencode_message_id TEXT,
  role                TEXT NOT NULL CHECK (role IN ('user', 'assistant', 'system', 'tool')),
  content             JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at          TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX messages_session_idx ON messages(session_id, created_at);

CREATE TABLE events (
  seq            BIGSERIAL PRIMARY KEY,
  id             UUID NOT NULL UNIQUE,
  type           TEXT NOT NULL,
  aggregate_type TEXT NOT NULL,
  aggregate_id   UUID NOT NULL,
  payload        JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at     TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX events_aggregate_idx ON events(aggregate_type, aggregate_id, seq);
CREATE INDEX events_created_idx ON events(created_at);

CREATE TABLE settings (
  key        TEXT PRIMARY KEY,
  value      JSONB NOT NULL,
  updated_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE TABLE audit_logs (
  id          UUID PRIMARY KEY,
  actor_type  TEXT NOT NULL,
  actor_id    TEXT,
  action      TEXT NOT NULL,
  target_type TEXT NOT NULL,
  target_id   TEXT,
  payload     JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX audit_logs_created_idx ON audit_logs(created_at);
CREATE INDEX audit_logs_target_idx ON audit_logs(target_type, target_id, created_at);

CREATE TABLE idempotency_keys (
  key          TEXT PRIMARY KEY,
  route        TEXT NOT NULL,
  request_hash TEXT NOT NULL,
  response     JSONB NOT NULL,
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now()
);
```

**Step 1: Write failing repository tests**

```rust
// crates/ishtar-database/tests/projects.rs
#[sqlx::test]
async fn create_and_fetch_project(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgProjectRepository::new(pool.clone());
    let created = repo.create(NewProject { name: "Atlas".into(), description: None, instructions: "".into() }).await.unwrap();
    let fetched = repo.get(created.id).await.unwrap().unwrap();
    assert_eq!(fetched.name, "Atlas");
}

#[sqlx::test]
async fn duplicate_project_name_is_allowed_but_blank_is_not(pool: PgPool) {
    MIGRATOR.run(&pool).await.unwrap();
    let repo = PgProjectRepository::new(pool);
    assert!(repo.create(NewProject { name: "  ".into(), ..Default::default() }).await.is_err());
}
```

```rust
// crates/ishtar-api/tests/projects.rs
#[tokio::test]
async fn create_project_emits_event_and_persists() {
    // POST /api/v1/projects {"name":"Atlas"}
    // 201 -> project body
    // GET /api/v1/events?after=0 -> project.created event
}
```

**Step 2: Run the tests to verify they fail**

```powershell
$env:DATABASE_URL = "postgres://ishtar:ishtar@localhost:5432/ishtar"
cargo test -p ishtar-database -p ishtar-api
```

Expected: FAIL — migrations and repositories do not exist.

**Step 3: Implement**

- `MIGRATOR` in `ishtar-database/src/migrate.rs`:

```rust
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("../../migrations");
pub async fn run(pool: &PgPool) -> Result<(), sqlx::migrate::MigrateError> {
    MIGRATOR.run(pool).await
}
```

- `Project` and `Session` in `ishtar-domain` with `FromRow`.
- Ports in `ishtar-core`:

```rust
#[async_trait]
pub trait ProjectRepository: Send + Sync {
    async fn create(&self, new: NewProject) -> Result<Project, RepoError>;
    async fn get(&self, id: Uuid) -> Result<Option<Project>, RepoError>;
    async fn list(&self, include_archived: bool) -> Result<Vec<Project>, RepoError>;
}
```

- `PgProjectRepository::create` opens a transaction, inserts, appends the
  `project.created` event, and commits. This guarantees the event exists for
  every project. The same pattern is used for all state-changing repositories
  until a general outbox is introduced in Phase 4.
- API routes: `POST /api/v1/projects`, `GET /api/v1/projects`,
  `GET /api/v1/projects/{id}`. JSON field names match the domain.
- Validation: name trim 1–120 chars; description up to 2,000; instructions up
  to 50,000.
- API runs migrations at startup in `dev`; in `prod` it refuses to start if the
  schema is behind unless `ISHTAR_RUN_MIGRATIONS=true`.

**Step 4: Run the tests to verify they pass**

```powershell
cargo test -p ishtar-database -p ishtar-api
```

Expected: PASS — 2 repository tests + 3 API tests.

**Step 5: Commit**

```powershell
git add infrastructure migrations crates/ishtar-domain crates/ishtar-core crates/ishtar-database crates/ishtar-api
git commit -m "feat: add postgres schema and project repository with event append"
```

---

## FND-04 — Durable event log and SSE

**Files**

```text
crates/ishtar-protocol/src/event.rs
crates/ishtar-events/src/{lib.rs,store.rs,bus.rs}
crates/ishtar-api/src/routes/events.rs
crates/ishtar-api/tests/events.rs
```

**Interfaces**

```rust
// ishtar-protocol/src/event.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventEnvelope {
    pub id: Uuid,
    pub seq: i64,
    pub r#type: String,
    pub occurred_at: DateTime<Utc>,
    pub aggregate: AggregateRef,
    pub data: serde_json::Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AggregateRef {
    pub r#type: String,
    pub id: Uuid,
}
```

```rust
// ishtar-core/src/ports/event_store.rs
#[async_trait]
pub trait EventStore: Send + Sync {
    async fn append(&self, draft: NewEvent) -> Result<EventEnvelope, EventError>;
    async fn after(&self, seq: i64, limit: usize) -> Result<Vec<EventEnvelope>, EventError>;
}
```

**Step 1: Write failing tests**

```rust
// crates/ishtar-api/tests/events.rs
#[sqlx::test]
async fn sse_replays_events_after_last_id(pool: PgPool) {
    // seed 3 events; GET /api/v1/events?after=1
    // assert the first frame has id 2 and type project.created
}

#[sqlx::test]
async fn sse_delivers_live_events(pool: PgPool) {
    // connect SSE, append project.created, assert frame arrives within 2s
}

#[sqlx::test]
async fn heartbeat_is_sent(pool: PgPool) {
    // connect, wait for ": heartbeat" comment
}
```

**Step 2: Run the tests to verify they fail**

```powershell
cargo test -p ishtar-api --test events
```

Expected: FAIL — no SSE route.

**Step 3: Implement**

- `PgEventStore::append` inserts and returns the row with `seq`.
- `EventBus` is a `tokio::sync::broadcast::Sender<EventEnvelope>` with capacity
  1,024.
- The SSE handler:
  1. Parses `after` or `Last-Event-ID`.
  2. Subscribes to the bus **before** reading history to avoid a race.
  3. Streams historical events with `seq > after`.
  4. Streams live events, skipping any `seq` already sent.
  5. Sends `KeepAlive::new().interval(15s).text("heartbeat")`.
- On `Lagged`, the server ends the stream; the client reconnects with
  `Last-Event-ID` and replays from the log. This is the recovery path.
- CORS and auth middleware apply; `EventSource` cannot set headers, so the
  route accepts `?token=` **only** for SSE. The token is redacted in logs.

**Step 4: Run the tests to verify they pass**

```powershell
cargo test -p ishtar-api --test events
```

Expected: PASS — 3 SSE tests.

**Step 5: Commit**

```powershell
git add crates/ishtar-protocol crates/ishtar-events crates/ishtar-api
git commit -m "feat: add durable event log and replayable SSE stream"
```

---

## FND-05 — Web shell and live activity

**Files**

```text
apps/web/package.json
apps/web/vite.config.ts
apps/web/tsconfig.json
apps/web/index.html
apps/web/src/main.tsx
apps/web/src/App.tsx
apps/web/src/app/{providers.tsx,router.tsx,layout.tsx}
apps/web/src/lib/{api.ts,schemas.ts}
apps/web/src/hooks/use-event-stream.ts
apps/web/src/features/projects/{api.ts,ProjectsPage.tsx,ProjectForm.tsx}
apps/web/src/features/activity/ActivityPage.tsx
apps/web/src/components/ui/*        # shadcn-generated
apps/web/src/test/{setup.ts,server.ts,render.tsx}
apps/web/src/lib/api.test.ts
apps/web/src/features/activity/ActivityPage.test.tsx
apps/web/playwright.config.ts
apps/web/e2e/smoke.spec.ts
```

**Dependencies**

```json
{
  "dependencies": {
    "@tanstack/react-query": "^5",
    "class-variance-authority": "^0.7",
    "clsx": "^2",
    "lucide-react": "^0.468",
    "react": "^19",
    "react-dom": "^19",
    "react-router-dom": "^7",
    "sonner": "^2",
    "tailwind-merge": "^3",
    "zod": "^4",
    "zustand": "^5"
  },
  "devDependencies": {
    "@playwright/test": "^1.50",
    "@testing-library/jest-dom": "^6",
    "@testing-library/react": "^16",
    "@testing-library/user-event": "^14",
    "@types/react": "^19",
    "@types/react-dom": "^19",
    "@vitejs/plugin-react": "^5",
    "jsdom": "^26",
    "msw": "^2",
    "tailwindcss": "^4",
    "typescript": "^5.9",
    "vite": "^7",
    "vitest": "^3"
  }
}
```

Exact minor versions are pinned by `pnpm-lock.yaml` at implementation time.

**Step 1: Write failing tests**

```tsx
// apps/web/src/lib/api.test.ts
it("throws a typed ApiError with code and details", async () => {
  server.use(http.post("/api/v1/projects", () =>
    HttpResponse.json({ error: { code: "validation_error", message: "bad", details: { field: "name" } } }, { status: 422 })
  ));
  await expect(apiFetch("/projects", projectSchema, { method: "POST", body: "{}" }))
    .rejects.toMatchObject({ status: 422, code: "validation_error" });
});

it("sends the bearer token", async () => {
  let auth = "";
  server.use(http.get("/api/v1/projects", ({ request }) => {
    auth = request.headers.get("authorization") ?? "";
    return HttpResponse.json({ items: [] });
  }));
  await listProjects();
  expect(auth).toBe("Bearer test-token");
});
```

```tsx
// apps/web/src/features/activity/ActivityPage.test.tsx
it("renders live events from the stream", async () => {
  renderWithProviders(<ActivityPage />);
  emitTestEvent({ type: "project.created", seq: 1, data: { name: "Atlas" } });
  expect(await screen.findByText("project.created")).toBeVisible();
  expect(screen.getByText("Atlas")).toBeVisible();
});
```

**Step 2: Run the tests to verify they fail**

```powershell
pnpm install
pnpm --filter web test
```

Expected: FAIL — the app and modules do not exist.

**Step 3: Implement**

- Vite dev server proxies `/api` to `http://127.0.0.1:3001`.
- `apiFetch<T>(path, schema, init)`:
  - prefixes `/api/v1`;
  - attaches `Authorization: Bearer ${token}` from `sessionStorage`;
  - parses JSON;
  - on non-2xx, throws `ApiError { status, code, message, details }`;
  - validates success with Zod.
- `useEventStream`:
  - opens `EventSource` with `?token=`;
  - tracks the last `seq` in a ref;
  - reconnects with `after=<seq>`;
  - exposes `status` (`connecting`, `open`, `closed`);
  - dedupes by `seq`.
- Layout: sidebar with Overview, Activity, Projects; header shows API status
  and event-stream status.
- Projects page: list, create form, empty state, error toast.
- Activity page: live table of type, aggregate, time, compact JSON.
- MSW handlers for `/projects` and a controllable SSE fake. `EventSource` is
  mocked in tests with a small `MockEventSource` that exposes `emit`.
- Playwright smoke uses the real API + Postgres: load, create project, see it
  in the list, see the event.

**Step 4: Run the tests to verify they pass**

```powershell
pnpm --filter web test
pnpm --filter web build
pnpm --filter web e2e
```

Expected: PASS — 2 client tests + 1 activity test + 1 Playwright smoke.

**Step 5: Extend CI and commit**

Add a `web` job to `.github/workflows/ci.yml`:

```yaml
  web:
    runs-on: ubuntu-latest
    steps:
      - uses: actions/checkout@v4
      - uses: pnpm/action-setup@v4
        with: { version: 12.26.0 }
      - uses: actions/setup-node@v4
        with: { node-version: 24, cache: pnpm }
      - run: pnpm install --frozen-lockfile
      - run: pnpm --filter web test
      - run: pnpm --filter web build
```

```powershell
git add apps/web .github package.json pnpm-lock.yaml
git commit -m "feat: add web shell with projects and live event activity"
```

---

## FND-06 — Dev environment, scripts, and documentation

**Files**

```text
infrastructure/docker-compose.yml
.env.example
scripts/init-dev.ps1
scripts/dev.ps1
scripts/gate-phase-0.ps1
README.md
```

**Compose**

```yaml
services:
  postgres:
    image: postgres:16
    environment:
      POSTGRES_USER: ishtar
      POSTGRES_PASSWORD: ishtar
      POSTGRES_DB: ishtar
    ports: ["5432:5432"]
    volumes: ["ishtar_pg:/var/lib/postgresql/data"]
    healthcheck:
      test: ["CMD-SHELL", "pg_isready -U ishtar -d ishtar"]
      interval: 5s
      timeout: 5s
      retries: 10
volumes:
  ishtar_pg:
```

**Scripts**

- `init-dev.ps1`: copies `.env.example` to `.env` if absent; generates a random
  `ISHTAR_AUTH_TOKEN` and `ISHTAR_MASTER_KEY`; prints the token.
- `dev.ps1`: checks Postgres, starts `cargo run -p ishtar-server` and
  `pnpm --filter web dev` in separate windows, tails both.
- `gate-phase-0.ps1`: runs the gate checks below and exits non-zero on failure.

**README additions**

- Prerequisites and install commands.
- `docker compose up -d postgres`
- `./scripts/init-dev.ps1`
- `cargo run -p ishtar-server`
- `pnpm --filter web dev`
- `cargo test --workspace`, `pnpm --filter web test`
- Troubleshooting: port conflicts, `DATABASE_URL`, Postgres not running,
  `sqlx` offline mode is not used in v1.

**Step 1: Write the gate script**

The script asserts:

```powershell
# 1. health
Invoke-RestMethod http://127.0.0.1:3001/api/v1/health
# 2. create project
$project = Invoke-RestMethod -Method Post -Uri http://127.0.0.1:3001/api/v1/projects `
  -Headers @{ Authorization = "Bearer $env:ISHTAR_AUTH_TOKEN" } `
  -ContentType "application/json" -Body '{"name":"Gate Project"}'
# 3. list it
# 4. read events after 0 and assert project.created
# 5. restart the API, list again, assert the project still exists
```

**Step 2: Run the full gate**

```powershell
docker compose up -d postgres
./scripts/init-dev.ps1
cargo test --workspace
pnpm --filter web test
pnpm --filter web build
./scripts/gate-phase-0.ps1
```

Expected:

- All Rust tests pass.
- All web tests pass.
- Production build succeeds.
- Health is `ok`, readiness is `ok`.
- A project created through the API appears in the web list.
- The activity page shows `project.created` live.
- Restarting the API preserves the project and the event log; the browser
  reconnects and replays without duplicates.

**Step 3: Commit**

```powershell
git add infrastructure .env.example scripts README.md
git commit -m "chore: add dev environment, gate script, and runbook"
```

---

## Phase 0 gate

| Check | Evidence |
|---|---|
| API builds and starts | `cargo run -p ishtar-server` logs bind address |
| Config fails fast | Missing `DATABASE_URL` exits non-zero with field name |
| Migrations apply from empty | `cargo test -p ishtar-database` on a fresh DB |
| Project persists | Create via UI; restart API; still listed |
| Events persist and replay | `GET /api/v1/events?after=0` returns ordered events |
| SSE live delivery | Activity page updates without refresh |
| SSE reconnect | Kill/restart API; browser reconnects; no duplicate rows |
| Auth enforced | No token → 401; wrong token → 401 |
| CI | Rust and web jobs green |

**Demo script (5 minutes):**

1. Open the app; show health and stream status.
2. Create "Q1 Research" project.
3. Show it in the list and `project.created` in Activity.
4. Stop the API; reload the page (error state is visible and honest).
5. Start the API; reload; project and event are still there.
6. Run the test commands; show green.

---

## Risks and notes

- **Postgres is not installed on this machine.** FND-03 is blocked until Docker
  Desktop or PostgreSQL 16 is available. The Compose file is the preferred
  path; the plan supports a local install.
- **`sqlx` compile-time macros** require a live `DATABASE_URL` or offline
  metadata. Phase 0 uses runtime `query_as` to avoid checking in `.sqlx`
  before the schema stabilises. Revisit in Phase 1.
- **SSE and auth:** `EventSource` cannot send headers. The query-token fallback
  is local-only and must be removed or upgraded when real auth arrives.
- **Event append atomicity:** Phase 0 uses repository-level transactions for
  create-with-event. A general outbox is introduced when task execution adds
  multi-aggregate writes.
- **Non-loopback bind:** rejected by default. This is intentional; do not
  weaken it to make a container work without also adding real auth.
