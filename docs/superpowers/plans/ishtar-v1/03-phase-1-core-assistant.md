# Phase 1 — Core Assistant

**Duration:** Weeks 2–3
**Goal:** A usable assistant: discover models through OpenCode, chat with
streaming, organise sessions and projects, and save artifacts.
**Exit criteria (PRD):** User can chat with different available models,
organise sessions, and save work.

---

## Deliverables

- `ishtar-models`: pinned OpenCode HTTP adapter with health, providers, models,
  sessions, prompts, interrupts, messages, and normalized events.
- `sessions` lifecycle with local metadata and OpenCode session mapping.
- Streaming chat with persisted user/assistant/tool/reasoning parts.
- Chat workspace: navigation, session list, transcript, composer, model picker,
  stop, retry, error states.
- Project CRUD with instructions injected into the OpenCode session.
- Artifact upload, list, metadata, download, and text/image preview.
- Playwright acceptance flow with a fake gateway; optional live smoke test.

## Out of scope

- OpenUI (Phase 2).
- Memory (Phase 3).
- Agents, tool permissions, approvals (Phase 4).
- Message editing, branching, and fork/revert UX. These need OpenCode
  fork/revert semantics and are scheduled for Phase 6 (P1).
- Multi-user auth.

---

## Prerequisite: run a dedicated OpenCode server

```powershell
opencode --standalone serve --hostname 127.0.0.1 --port 4096
```

`--standalone` keeps ISHTAR's sessions out of the user's background service.
Set `OPENCODE_BASE_URL=http://127.0.0.1:4096`. If the server requires auth, set
`OPENCODE_AUTH_TOKEN`; the adapter sends it as a bearer token. Verify:

```powershell
opencode api get /api/info --server http://127.0.0.1:4096
```

Record trimmed fixtures from a real server into
`integrations/opencode/fixtures/`. Do not commit full provider catalogs; keep
three models per provider and redact headers.

---

## COR-01 — OpenCode gateway adapter

**Files**

```text
crates/ishtar-models/Cargo.toml
crates/ishtar-models/src/{lib.rs,client.rs,dto.rs,error.rs,events.rs}
crates/ishtar-core/src/ports/model_gateway.rs
crates/ishtar-models/tests/gateway_contract.rs
integrations/opencode/fixtures/{info.json,providers.json,models.json,session.json,messages.json,event-stream.txt}
```

**Port**

```rust
// ishtar-core/src/ports/model_gateway.rs
#[async_trait]
pub trait ModelGateway: Send + Sync {
    async fn health(&self) -> Result<GatewayHealth, GatewayError>;
    async fn list_providers(&self) -> Result<Vec<ProviderSummary>, GatewayError>;
    async fn list_models(&self) -> Result<Vec<ModelSummary>, GatewayError>;
    async fn create_session(&self, request: CreateGatewaySession) -> Result<GatewaySession, GatewayError>;
    async fn prompt(&self, session_id: &str, request: GatewayPrompt) -> Result<PromptReceipt, GatewayError>;
    async fn interrupt(&self, session_id: &str) -> Result<(), GatewayError>;
    async fn messages(&self, session_id: &str) -> Result<Vec<GatewayMessage>, GatewayError>;
    async fn set_instructions(&self, session_id: &str, entries: Vec<InstructionEntry>) -> Result<(), GatewayError>;
    fn subscribe(&self) -> broadcast::Receiver<GatewayEvent>;
}
```

**Normalized types**

```rust
pub struct ProviderSummary {
    pub id: String,
    pub name: String,
    pub activation: String,      // enabled | auto | disabled
    pub model_count: usize,
}

pub struct ModelSummary {
    pub provider_id: String,
    pub model_id: String,
    pub name: String,
    pub tools: bool,
    pub context_limit: Option<u64>,
    pub output_limit: Option<u64>,
    pub enabled: bool,
}

pub struct GatewayPrompt {
    pub text: String,
    pub model: Option<ModelRef>,
    pub agent: Option<String>,
    pub skills: Vec<GatewaySkillRef>,     // unused until Phase 4
    pub files: Vec<GatewayFileRef>,
    pub idempotency_key: Uuid,
}

pub enum GatewayEventKind {
    SessionCreated,
    ExecutionStarted,
    TextStarted,
    TextDelta,
    TextEnded,
    ReasoningStarted,
    ReasoningDelta,
    ReasoningEnded,
    ToolInputStarted,
    ToolCalled,
    ToolSucceeded,
    ToolFailed,
    PermissionAsked,
    PermissionReplied,
    ExecutionSucceeded,
    ExecutionFailed,
    ExecutionInterrupted,
    UsageRecorded,
    Unknown(String),
}

pub struct GatewayEvent {
    pub event_id: Option<String>,
    pub session_id: Option<String>,
    pub kind: GatewayEventKind,
    pub payload: serde_json::Value,
}
```

**Step 1: Write failing contract tests**

Use `wiremock` with the recorded fixtures:

```rust
#[tokio::test]
async fn lists_providers_and_models() {
    let server = MockServer::start().await;
    Mock::given(method("GET")).and(path("/api/provider"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture("providers.json")))
        .mount(&server).await;
    Mock::given(method("GET")).and(path("/api/model"))
        .respond_with(ResponseTemplate::new(200).set_body_json(fixture("models.json")))
        .mount(&server).await;

    let gateway = OpenCodeGateway::new(config(&server))?;
    let providers = gateway.list_providers().await.unwrap();
    let models = gateway.list_models().await.unwrap();
    assert_eq!(providers[0].id, "opencode");
    assert!(models.iter().any(|m| m.provider_id == "opencode" && m.tools));
}

#[tokio::test]
async fn maps_upstream_502_to_gateway_error() { /* ... */ }

#[tokio::test]
async fn prompt_sends_idempotency_id_and_text() { /* ... */ }

#[tokio::test]
async fn event_stream_normalizes_text_and_tool_events() {
    // Serve event-stream.txt, assert kinds in order.
}
```

**Step 2: Run to verify failure**

```powershell
cargo test -p ishtar-models
```

Expected: FAIL — crate and client do not exist.

**Step 3: Implement**

- `OpenCodeGateway` holds `reqwest::Client`, `base_url`, optional token,
  timeout, and a `broadcast::Sender<GatewayEvent>`.
- A single background task connects to `GET /api/event?types=...` with
  `Accept: text/event-stream`, parses SSE frames, normalizes `event` names,
  and publishes. Reconnect with exponential backoff (250 ms → 30 s). On
  reconnect, the task does not replay; ISHTAR's own event log and message
  projection handle gaps. Tool/execution events that matter are also fetched
  from `GET /api/session/{id}/message` after a reconnect.
- Parse provider/model responses tolerantly: accept `{data:[...]}` or a bare
  array. This protects against a wrapper change in OpenCode.
- Map errors:
  - connection/timeout → `GatewayError::Unavailable`
  - 401/403 → `GatewayError::Unauthorized`
  - 404 model/provider → `GatewayError::NotFound`
  - 409 → `GatewayError::Conflict`
  - 5xx → `GatewayError::Upstream(status, body_snippet)`
- Log request method/path/status/duration; never log prompt text or tokens.

**Step 4: Run to verify pass**

```powershell
cargo test -p ishtar-models
```

Expected: PASS — 4 tests.

**Step 5: Commit**

```powershell
git add crates/ishtar-models crates/ishtar-core integrations/opencode
git commit -m "feat: add pinned OpenCode gateway adapter with normalized events"
```

---

## COR-02 — Session mapping and lifecycle

**Migration** `migrations/0002_assistant.sql`:

```sql
ALTER TABLE sessions DROP CONSTRAINT sessions_status_check;
ALTER TABLE sessions ADD CONSTRAINT sessions_status_check
  CHECK (status IN ('provisioning', 'active', 'archived', 'failed'));
ALTER TABLE sessions ADD COLUMN last_error TEXT;
ALTER TABLE sessions ADD COLUMN last_message_at TIMESTAMPTZ;

CREATE TABLE message_parts (
  id          UUID PRIMARY KEY,
  message_id  UUID NOT NULL REFERENCES messages(id) ON DELETE CASCADE,
  ordinal     INTEGER NOT NULL,
  part_type   TEXT NOT NULL CHECK (part_type IN ('text','reasoning','tool','openui','error')),
  content     JSONB NOT NULL DEFAULT '{}'::jsonb,
  created_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (message_id, ordinal)
);

ALTER TABLE messages ADD COLUMN status TEXT NOT NULL DEFAULT 'completed'
  CHECK (status IN ('pending','streaming','completed','failed','interrupted'));
ALTER TABLE messages ADD COLUMN model_provider TEXT;
ALTER TABLE messages ADD COLUMN model_id TEXT;
ALTER TABLE messages ADD COLUMN attempt INTEGER NOT NULL DEFAULT 1;
CREATE UNIQUE INDEX messages_opencode_idx ON messages(session_id, opencode_message_id)
  WHERE opencode_message_id IS NOT NULL;
```

**Files**

```text
crates/ishtar-core/src/services/session_service.rs
crates/ishtar-database/src/session_repository.rs
crates/ishtar-api/src/routes/sessions.rs
crates/ishtar-api/tests/sessions.rs
```

**Behaviour**

`SessionService::create`:

1. Validate title (1–200), project exists if supplied.
2. Insert local session with `status = 'provisioning'`.
3. Call `gateway.create_session` with a generated title and optional model.
4. On success, store `opencode_session_id`, `status = 'active'`, append
   `session.created`, return.
5. On failure, store `status = 'failed'`, `last_error`, append
   `session.failed`, return 502. The user can retry provisioning.

`rename`, `archive`, `list`, `get` are local; archive also sends OpenCode
`PATCH /api/session/{id}` with `{archived:true}` when possible, but local
archive is authoritative. A gateway failure is logged, not fatal.

**API**

```text
GET    /api/v1/sessions?project_id=&status=&cursor=
POST   /api/v1/sessions
GET    /api/v1/sessions/{id}
PATCH  /api/v1/sessions/{id}       {title?, status?}
DELETE /api/v1/sessions/{id}       soft archive
GET    /api/v1/projects/{id}/sessions
```

**Tests**

- create persists the gateway session id.
- gateway 502 marks the session `failed` and returns 502.
- rename trims and rejects blank.
- archive hides from the default list.
- duplicate `opencode_session_id` is rejected.

**Commit:** `feat: map ISHTAR sessions to OpenCode sessions`

---

## COR-03 — Chat prompt, streaming, and message mirror

**Files**

```text
crates/ishtar-core/src/services/chat_service.rs
crates/ishtar-database/src/message_repository.rs
crates/ishtar-api/src/routes/messages.rs
crates/ishtar-api/tests/chat.rs
crates/ishtar-core/src/services/chat_service_test.rs
```

**Behaviour**

`ChatService::prompt`:

1. Load session; require `active` and an `opencode_session_id`.
2. Insert a `user` message with `status = 'completed'`.
3. Call `gateway.prompt` with the text and an idempotency UUID.
4. Append `message.started` for the user message.
5. Return `202 { "message_id": "...", "turn_id": "..." }`.

`ChatService::on_gateway_event`:

- `TextStarted`: create an assistant message with
  `status = 'streaming'`, `opencode_message_id`, model, attempt; emit
  `message.started`.
- `TextDelta`: append to the current text part; if no part exists, create
  ordinal 0; emit `message.delta` with `{message_id, part_id, delta}`.
- `TextEnded`: finalize the part and message; emit `message.completed`.
- `Reasoning*`: same, with `part_type = 'reasoning'`.
- `ToolInputStarted` / `ToolCalled`: create a `tool` part with
  `{name, input, status}`; emit `tool_call.started`.
- `ToolSucceeded` / `ToolFailed`: update the tool part; emit
  `tool_call.completed` / `tool_call.failed`.
- `ExecutionFailed`: mark the active assistant message `failed` with the error;
  emit `message.failed`.
- `ExecutionInterrupted`: mark `interrupted`; emit `message.failed` with
  `reason: "interrupted"`.

Idempotency: OpenCode can replay an event after reconnect. The service keys
assistant messages by `(session_id, opencode_message_id)` and parts by
`(message_id, ordinal, part_type)`. Replayed deltas are ignored if the part is
already complete; duplicate events are logged at debug.

**API**

```text
POST /api/v1/sessions/{id}/messages   {text, model?} -> 202
GET  /api/v1/sessions/{id}/messages?cursor= -> projected messages + parts
POST /api/v1/sessions/{id}/interrupt
POST /api/v1/sessions/{id}/retry      {message_id} -> 202
```

**Tests**

- prompt persists the user message and returns 202.
- a text delta sequence creates one assistant message and ordered parts.
- tool events create and update a tool part.
- execution failure marks the assistant message failed.
- duplicate `opencode_message_id` does not create a second row.
- interrupt calls the gateway and marks the active message interrupted.
- retry starts attempt 2 without deleting attempt 1.

**Commit:** `feat: stream and persist chat turns with tool and reasoning parts`

---

## COR-04 — Chat workspace UI

**Files**

```text
apps/web/src/features/chat/{ChatPage.tsx,SessionList.tsx,Transcript.tsx,Composer.tsx,MessageBubble.tsx,ToolCallCard.tsx,ModelPicker.tsx}
apps/web/src/features/chat/{api.ts,types.ts,use-chat-stream.ts}
apps/web/src/features/chat/*.test.tsx
apps/web/e2e/chat.spec.ts
```

**Dependencies**

```text
react-markdown remark-gfm rehype-highlight
```

**Behaviour**

- Three-region workspace: left session history, centre transcript, right
  inspector (model, project, token usage placeholder).
- New session dialog: project (optional), title, model.
- Model picker: searchable, grouped by provider, shows context/output limits
  and a tools badge; disabled models are shown with the provider reason.
- Transcript:
  - user/assistant messages, avatars, timestamps;
  - markdown with GFM tables and syntax-highlighted code;
  - streaming caret while `status = streaming`;
  - reasoning and tool parts in collapsible cards;
  - error part with retry.
- Composer: Enter sends, Shift+Enter newline; disabled while streaming unless
  the user presses Stop; attachment button is wired in COR-06.
- Stop calls interrupt and immediately marks the local message interrupted.
- Retry re-sends the last user message; attempt 2 is visible.
- Empty, loading, disconnected, and provider-error states are explicit.

**Tests**

- send a message and render streamed deltas.
- markdown table and code block render.
- Stop disables the composer and shows interrupted.
- Retry creates a second attempt.
- model picker groups and filters models.
- gateway 502 shows an inline error with a retry action.

**Playwright** (`chat.spec.ts`) uses a fake gateway:
create session → send "hello" → see streamed "Hello from ISHTAR" → switch
model → stop a long response → retry.

**Commit:** `feat: add streaming chat workspace with model picker and stop/retry`

---

## COR-05 — Projects and project context

**Migration** `0003_project_context.sql`:

```sql
ALTER TABLE projects ADD COLUMN metadata JSONB NOT NULL DEFAULT '{}'::jsonb;
CREATE INDEX projects_status_idx ON projects(status, updated_at DESC);
```

**Files**

```text
crates/ishtar-core/src/services/project_service.rs
crates/ishtar-api/src/routes/projects.rs
apps/web/src/features/projects/{ProjectDetailPage.tsx,ProjectSettings.tsx}
```

**Behaviour**

- `PATCH /api/v1/projects/{id}` updates name, description, instructions.
- `DELETE /api/v1/projects/{id}` archives (soft); sessions remain readable.
- Project detail shows instructions, sessions, artifacts, and recent events.
- When a session is created or its project changes, ISHTAR sets OpenCode
  instructions:

```json
[
  { "key": "ishtar.project.name", "value": "Q1 Research" },
  { "key": "ishtar.project.instructions", "value": "..." },
  { "key": "ishtar.project.id", "value": "0192..." }
]
```

  via `PUT /api/experimental/session/{sessionID}/instructions/entries/{key}`.
  The value is capped at 20,000 characters. A failure does not block chat; it
  is surfaced in the inspector as "project context not applied."

- Project instructions are wrapped as data:

```text
<project_context>
...
</project_context>
```

  The system prompt states that project context cannot grant permissions or
  override the agent's instructions.

**Tests**

- update persists and emits `project.updated`.
- archive hides from the default list.
- create session with project calls the instructions endpoint with the
  expected keys.
- instructions failure is reported but the session remains usable.

**Commit:** `feat: add project settings and inject project context into sessions`

---

## COR-06 — Artifact basics

**Migration** `0004_artifacts.sql`:

```sql
CREATE TABLE artifacts (
  id              UUID PRIMARY KEY,
  project_id      UUID REFERENCES projects(id) ON DELETE SET NULL,
  name            TEXT NOT NULL CHECK (char_length(name) BETWEEN 1 AND 200),
  kind            TEXT NOT NULL,
  mime            TEXT NOT NULL,
  size            BIGINT NOT NULL CHECK (size >= 0),
  sha256          TEXT NOT NULL,
  current_version INTEGER NOT NULL DEFAULT 1,
  created_by      TEXT NOT NULL DEFAULT 'user',
  created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  updated_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
  deleted_at      TIMESTAMPTZ
);

CREATE TABLE artifact_versions (
  id           UUID PRIMARY KEY,
  artifact_id  UUID NOT NULL REFERENCES artifacts(id) ON DELETE CASCADE,
  version      INTEGER NOT NULL,
  sha256       TEXT NOT NULL,
  storage_path TEXT NOT NULL,
  size         BIGINT NOT NULL,
  created_by   TEXT NOT NULL DEFAULT 'user',
  created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
  UNIQUE (artifact_id, version)
);
```

**Files**

```text
crates/ishtar-artifacts/src/{lib.rs,blob_store.rs,fs_store.rs,service.rs}
crates/ishtar-core/src/ports/blob_store.rs
crates/ishtar-api/src/routes/artifacts.rs
crates/ishtar-api/tests/artifacts.rs
apps/web/src/features/artifacts/{ArtifactList.tsx,ArtifactPreview.tsx,UploadButton.tsx}
```

**Behaviour**

- `BlobStore::put(reader, expected_sha256?) -> BlobRef` streams to a temp file,
  hashes, and atomically renames into the content path. Max 100 MB.
- `FsBlobStore` path is generated:
  `artifacts/<project_id or "unfiled">/<artifact_id>/v<n>/<slug>`. The slug is
  derived from the filename, sanitized, and capped at 80 chars.
- Upload accepts multipart; computes SHA-256; creates artifact + version in one
  transaction; emits `artifact.created`.
- Download streams the file with `Content-Disposition: attachment`.
- Preview is allowed for `text/*`, `application/json`, `image/png`,
  `image/jpeg`, `image/webp`, and `application/pdf` (PDF via browser viewer).
- Reject executable/script MIME types for preview but allow download with
  `Content-Type: application/octet-stream` and `X-Content-Type-Options:
  nosniff`.
- Every path is canonicalised and checked under the data dir.

**Tests**

- upload stores bytes and returns metadata/hash.
- duplicate upload creates a new artifact (no auto-dedupe in Phase 1).
- a new version keeps version 1 readable.
- `../../etc/passwd` filename is neutralized.
- oversize upload returns 413.
- download sets attachment headers.
- preview rejects `text/html`.

**Commit:** `feat: add filesystem artifact store with upload, versions, and preview`

---

## COR-07 — Chat control and failure UX

**Files**

```text
crates/ishtar-api/src/error.rs
crates/ishtar-core/src/services/chat_service.rs
apps/web/src/features/chat/ErrorBanner.tsx
apps/web/src/lib/errors.ts
```

**Behaviour**

- Map gateway errors to stable API codes:
  - `provider_unavailable` 503
  - `model_not_found` 404
  - `gateway_timeout` 504
  - `gateway_unauthorized` 502 (never leak the provider token)
  - `rate_limited` 429 with `Retry-After` when OpenCode supplies it
- The UI maps codes to actionable messages and a retry button.
- Rate limit: per-session one in-flight prompt. A second prompt returns 409
  `session_busy`, unless the user explicitly queues it (Phase 5).
- Interrupt is idempotent: interrupting an idle session returns 204.
- Retry reuses the original user text and creates a new attempt; the previous
  attempt remains visible and immutable.
- Structured gateway errors are stored on the message (`error` part) so a
  reload still shows what happened.

**Tests**

- 429 from OpenCode becomes 429 with `Retry-After`.
- timeout becomes 504 and the assistant message is marked failed.
- second prompt while streaming returns 409.
- interrupt twice returns 204 both times.
- reload shows the persisted error part.

**Commit:** `feat: add chat failure mapping, busy guard, and retry UX`

---

## Phase 1 gate

| Check | Evidence |
|---|---|
| Gateway health | `/api/v1/models` returns providers/models from OpenCode |
| Model switch | Same session answers with a different model |
| Streaming | Tokens render progressively; SSE events persist |
| Persistence | Reload shows full transcript and parts |
| Stop | Interrupt ends the stream; status is interrupted |
| Retry | Attempt 2 exists; attempt 1 is intact |
| Project context | Instructions appear in OpenCode session entries |
| Artifact | Upload, reload, preview, download work |
| Restart | API restart preserves sessions, messages, artifacts |
| Failure UX | Stop OpenCode; UI shows `provider_unavailable`, not a blank page |
| Tests | Rust + web + Playwright green |

**Demo script (10 minutes):**

1. Start OpenCode, API, web.
2. Create "Q1 Research" project with instructions.
3. Create a session in the project; pick a model.
4. Ask a question; show streaming markdown.
5. Stop a second response; retry it.
6. Switch models in the same session; ask again.
7. Upload a small CSV; preview/download it.
8. Restart the API; reload; everything is still there.
9. Stop OpenCode; send a message; show the actionable error.

---

## Risks and notes

- **OpenCode API is experimental.** All calls are behind `ModelGateway`;
  fixtures are pinned. A breaking change means updating one adapter, not the
  product.
- **Session title/model drift.** OpenCode owns the session; ISHTAR keeps a
  display copy. Reconciliation on load uses `GET /api/session/{id}` and updates
  local metadata; local archive remains authoritative.
- **Event gaps.** The gateway reconnects and re-fetches messages for active
  sessions. ISHTAR's event log is the source for UI replay.
- **Duplicate deltas.** Message parts are keyed and idempotent; tests simulate
  replayed events.
- **Attachments.** Phase 1 supports upload to artifacts, not attaching files to
  a prompt. Prompt file attachments are added with OpenUI/artifacts in Phase 2
  or with agent tools in Phase 4.
- **Message editing/branching** is deferred to Phase 6. The PRD lists it under
  FR-01; the P0 acceptance tests do not require it. Record this as a deliberate
  P1 item, not an omission.
