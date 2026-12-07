# Phase 2 — Generative UI

**Duration:** Weeks 4–5
**Goal:** ISHTAR can generate and render interactive, task-specific interfaces
from an approved component registry, with every backend action validated.
**Exit criteria (PRD):** User can request an interactive dashboard and use it
without manually writing frontend code.

---

## Deliverables

- One TypeScript-owned OpenUI component registry, exported to committed JSON and
  prompt contracts.
- Rust prompt composition and action validation from the exported contract.
- Streaming OpenUI Lang renderer with progressive rendering.
- Backend action dispatcher with an allowlist, JSON Schema validation, audit,
  and size/rate limits.
- Approved components for layout, text, metrics, tables, charts, forms,
  buttons, badges, progress, tabs, and callouts.
- Persisted/replayable generated interfaces and golden tests.
- No raw HTML, arbitrary JavaScript, or unregistered component execution.

## Out of scope

- A visual component builder.
- Model-driven correction loops (Phase 6).
- Mutating actions that need approval (Phase 4); Phase 2 actions are read-only
  or create draft artifacts only.
- Workflow graphs (Phase 5).

---

## GUI-01 — Registry and contract export

**Files**

```text
apps/web/src/features/openui/library.ts
apps/web/src/features/openui/components/{Layout.tsx,Text.tsx,Metric.tsx,DataTable.tsx,Chart.tsx,Form.tsx,Button.tsx,Badge.tsx,Progress.tsx,Tabs.tsx,Callout.tsx}
apps/web/src/features/openui/actions.ts
apps/web/scripts/export-openui.ts
contracts/openui/{library.json,prompt.md,version.json}
package.json  # "openui:export" script
```

**Registry shape**

```ts
import { createLibrary, defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

const Metric = defineComponent({
  name: "Metric",
  description: "A labelled KPI with an optional trend.",
  props: z.object({
    label: z.string(),
    value: z.string(),
    delta: z.string().optional(),
    trend: z.enum(["up", "down", "flat"]).optional(),
  }),
  component: ({ props }) => <MetricCard {...props} />,
});

export const library = createLibrary({
  id: "ishtar-v1",
  root: "Stack",
  components: [Stack, Grid, Card, Text, Metric, DataTable, Chart, Form, Button, Badge, Progress, Tabs, Callout],
  actions: [
    defineAction({ name: "FilterTable", description: "Filter a table by column and value.", schema: z.object({ tableId: z.string(), column: z.string(), value: z.string() }) }),
    defineAction({ name: "RefreshData", description: "Re-run a read-only data query.", schema: z.object({ queryId: z.string() }) }),
    defineAction({ name: "ExportTable", description: "Create a CSV artifact from a table.", schema: z.object({ tableId: z.string(), filename: z.string() }) }),
    defineAction({ name: "SubmitForm", description: "Submit an approved form to a backend action.", schema: z.object({ formId: z.string(), values: z.record(z.unknown()) }) }),
  ],
});
```

Exact `defineAction` import/name is pinned from the installed OpenUI version;
if the version exports actions differently, adapt the wrapper, not the rest of
the platform.

**Export script**

`export-openui.ts` writes:

- `library.json`: `library.toJSONSchema()` plus a registry hash.
- `prompt.md`: `library.prompt({ preamble, additionalRules, examples })`.
- `version.json`: `{ package: "@openuidev/react-lang", version, hash, generated_at }`.

The script fails if a component or action name is duplicated, if a prop schema
contains `z.any()`/`z.unknown()` at the top level, or if the registry hash
changes without a version bump.

**Rules for components**

- Every prop is a primitive, enum, array of primitives, or a nested object with
  bounded depth (max 3).
- No component accepts HTML, CSS, URLs that the browser fetches automatically,
  or a function.
- Charts accept data arrays only; no formatter functions.
- Tables accept `columns` and `rows` with primitive cells.
- Forms accept field descriptors, not React children.
- All text is rendered as text, never `dangerouslySetInnerHTML`.

**Tests**

- every registered component has a description and a bounded schema.
- the export is deterministic (same input → byte-identical output).
- CI drift check regenerates and fails on diff.
- the registry hash is embedded in `version.json`.

**Commit:** `feat: add approved OpenUI component registry and contract export`

---

## GUI-02 — Prompt contract and server validation

**Files**

```text
crates/ishtar-openui/src/{lib.rs,prompt.rs,library.rs,action.rs,error.rs}
crates/ishtar-openui/tests/{prompt.rs,action.rs}
crates/ishtar-core/src/ports/generative_ui.rs
```

**Contract loading**

```rust
pub struct OpenUiContract {
    pub library: LibrarySpec,       // serde_json from library.json
    pub prompt: &'static str,       // include_str!("../../contracts/openui/prompt.md")
    pub version: RegistryVersion,   // hash + package version
}
```

`ishtar-openui` embeds the committed files at compile time. A missing or
invalid contract is a build failure, not a runtime surprise.

**Prompt composition**

```rust
pub fn compose_prompt(request: &str, context: &UiContext) -> String {
    format!(
        "{prompt}\n\n\
         <ishtar_rules>\n\
         - Output only OpenUI Lang. No markdown fences, prose, HTML, or JavaScript.\n\
         - Use only components and actions in the registry.\n\
         - Bind data to the provided context; never invent IDs.\n\
         - Backend actions are requests, not assumptions; show pending state.\n\
         - If the request cannot be expressed, output a Callout explaining why.\n\
         </ishtar_rules>\n\n\
         <context>{context}</context>\n\
         <request>{request}</request>"
    )
}
```

Context is escaped and capped (16 KiB). Request is capped (8 KiB).

**Action validation**

```rust
pub struct ValidatedAction {
    pub name: String,
    pub args: serde_json::Value,
    pub schema_hash: String,
}

impl OpenUiContract {
    pub fn validate_action(&self, name: &str, args: &serde_json::Value) -> Result<ValidatedAction, ActionError>;
}
```

- Unknown action → `ActionError::Unknown`.
- Args fail JSON Schema → `ActionError::Invalid { path, message }`.
- Args over 64 KiB → `ActionError::TooLarge`.
- The contract version in the request must match the embedded hash; a stale
  browser gets `409 registry_version_mismatch` and a reload prompt.

**Tests**

- prompt snapshot is stable and contains no unescaped context.
- a request with `</context>` injection is escaped.
- unknown action is rejected.
- missing/extra args are rejected.
- stale registry version is rejected.
- a valid action returns the canonical args.

**Commit:** `feat: add OpenUI prompt composition and server-side action validation`

---

## GUI-03 — Streaming renderer

**Files**

```text
apps/web/src/features/openui/GenerativeMessage.tsx
apps/web/src/features/openui/OpenUiBoundary.tsx
apps/web/src/features/openui/use-openui-stream.ts
apps/web/src/features/openui/GenerativeMessage.test.tsx
apps/web/e2e/generative-ui.spec.ts
```

**Behaviour**

- `GenerativeMessage` receives `{response, isStreaming, messageId}` and renders:

```tsx
<Renderer
  library={library}
  response={response}
  isStreaming={isStreaming}
  onAction={(event) => dispatchAction(messageId, event)}
  onError={(errors) => reportErrors(messageId, errors)}
/>
```

- While streaming, the accumulated OpenUI Lang is passed on every
  `openui.delta`; the renderer shows partial components progressively.
- A parse error during streaming is not fatal; it is held until the stream
  ends. A final parse error replaces the partial UI with a `Callout` and a
  "Show source" disclosure.
- The raw source is always available behind a disclosure for debugging.
- The boundary catches renderer exceptions and reports a structured error; it
  never takes down the transcript.
- Streaming is throttled to animation frames (or 50 ms) so a fast token stream
  does not re-render on every token.
- No `dangerouslySetInnerHTML`; component props are data.

**Tests**

- rendering a complete sample produces the expected dashboard.
- feeding the same sample in three chunks produces the same final tree.
- a malformed chunk mid-stream does not crash; the final error callout appears.
- a component throwing is caught by the boundary.
- source disclosure shows the exact response.

**Commit:** `feat: stream and progressively render OpenUI Lang`

---

## GUI-04 — Action dispatcher and backend actions

**Files**

```text
crates/ishtar-core/src/services/generative_action_service.rs
crates/ishtar-api/src/routes/generative.rs
crates/ishtar-api/tests/generative_actions.rs
apps/web/src/features/openui/actions.ts
apps/web/src/features/openui/use-action.ts
```

**API**

```text
POST /api/v1/generative/actions
{
  "message_id": "uuid",
  "registry_hash": "sha256:...",
  "action": "FilterTable",
  "args": { "tableId": "t1", "column": "region", "value": "EMEA" }
}
```

Response:

```json
{ "status": "ok", "result": { "rows": [] } }
```

- The server loads the message, confirms it contains an OpenUI part, validates
  the action against the embedded contract, and dispatches to a registered
  handler.
- Handlers are `async fn(ActionContext, serde_json::Value) -> Result<ActionOutput, ActionError>`.
- Phase 2 handlers:
  - `FilterTable`: operates on table data included in the message part; pure,
    no I/O.
  - `RefreshData`: re-runs a read-only query referenced by the part; allowed
    queries are `projects.summary`, `artifacts.list`, `sessions.recent`.
  - `ExportTable`: creates a draft CSV artifact in the project; size-capped at
    10 MB; emits `artifact.created`.
  - `SubmitForm`: validates the form schema and returns the values to the UI;
    no side effect until Phase 4 wires approvals.
- Every call writes an `audit_logs` row and emits `openui.action`.
- Rate limit: 30 actions/minute per session; 409/429 on excess.
- A failed action returns a structured error the component can display; it does
  not crash the UI.

**Tests**

- unknown action → 422 `unknown_action`.
- stale registry hash → 409 `registry_version_mismatch`.
- bad args → 422 with a JSON path.
- `FilterTable` returns filtered rows.
- `ExportTable` creates an artifact and emits the event.
- `SubmitForm` has no side effect.
- action on a non-OpenUI message → 404/422.
- rate limit returns 429.

**Commit:** `feat: add validated generative-UI action gateway`

---

## GUI-05 — Approved component set

**Files**

```text
apps/web/src/features/openui/components/*
apps/web/src/features/openui/components/*.test.tsx
```

**Components**

| Component | Purpose | Key props |
|---|---|---|
| `Stack` | Vertical layout | `gap`, `children` |
| `Grid` | Responsive grid | `columns`, `children` |
| `Card` | Grouped surface | `title`, `description`, `children` |
| `Text` | Paragraph/heading | `as`, `text`, `tone` |
| `Metric` | KPI | `label`, `value`, `delta`, `trend` |
| `DataTable` | Sortable/filterable table | `id`, `columns`, `rows`, `actions` |
| `Chart` | Bar/line/area via ECharts | `kind`, `x`, `series`, `height` |
| `Form` | Schema-driven form | `id`, `fields`, `submitAction` |
| `Button` | Action trigger | `label`, `action`, `variant` |
| `Badge` | Status token | `label`, `tone` |
| `Progress` | Completion | `value`, `max`, `label` |
| `Tabs` | Section switcher | `tabs` |
| `Callout` | Info/warning/error | `tone`, `title`, `text` |

**Chart rules**

- `Chart` accepts `kind` (`bar|line|area`), `x` (string[]), and `series`
  (`{ name, values: number[] }[]`).
- ECharts is imported lazily; the chart is client-only.
- No formatter functions, no raw ECharts option objects.
- Empty data renders an empty state, not a broken canvas.
- Height is bounded 160–480 px.

**Table rules**

- Columns: `{ key, label, align?, format?: "text"|"number"|"date"|"currency" }`.
- Rows: objects with primitive values only.
- Sorting is local; filtering is local unless the component dispatches
  `FilterTable`.
- Max 500 rows per render; larger data is paginated by the backend.

**Form rules**

- Fields: text, textarea, number, select, multiselect, checkbox, date.
- Validation is declarative (required, min/max, pattern, options).
- Submit dispatches `SubmitForm`; success/error states are local.
- No file uploads in generated forms (use the artifact UI).

**Tests**

- each component renders with representative props.
- invalid props are rejected by the schema before render.
- table sorting/filtering works and dispatches the action.
- chart handles empty data and a single series.
- form validation blocks submit and shows field errors.
- tabs preserve state across re-renders.

**Commit:** `feat: add the approved OpenUI component set`

---

## GUI-06 — Persistence, replay, and golden tests

**Files**

```text
crates/ishtar-core/src/services/chat_service.rs
crates/ishtar-database/src/message_repository.rs
migrations/0005_openui.sql
contracts/openui/fixtures/{dashboard.openui,table.openui,form.openui}
apps/web/src/features/openui/__snapshots__/*
```

**Migration** `0005_openui.sql`:

```sql
ALTER TABLE messages ADD COLUMN output_mode TEXT NOT NULL DEFAULT 'text'
  CHECK (output_mode IN ('text', 'openui'));
ALTER TABLE message_parts ADD COLUMN metadata JSONB NOT NULL DEFAULT '{}'::jsonb;
CREATE INDEX message_parts_type_idx ON message_parts(part_type);
```

**Behaviour**

- `POST /api/v1/sessions/{id}/messages` accepts `output: "text" | "openui"`.
- For `openui`, the prompt is composed with the OpenUI contract and the
  assistant text is stored as an `openui` part with:
  - raw response,
  - registry hash,
  - parse status (`ok`/`error`) reported by the client,
  - optional rendered summary.
- Replaying a message uses the stored raw response; no model call. The
  registry hash is checked; if the current registry differs, the UI renders a
  "generated with an older registry" banner and attempts the old contract if
  available, otherwise shows source + error.
- The client reports parse results with
  `PATCH /api/v1/messages/{id}/parts/{part_id}` `{parse_status, error}`; this is
  best-effort and never blocks rendering.
- Golden tests parse each fixture and compare the React tree snapshot.
- A generated dashboard can be exported as an HTML snapshot? No — Phase 2
  stores the source and renders live. A static export is Phase 5.

**Tests**

- an openui prompt stores an `openui` part with the registry hash.
- replay does not call the gateway.
- a registry mismatch shows the banner and source.
- parse status persists.
- a malformed fixture shows the error callout.
- golden snapshots for dashboard/table/form.

**Commit:** `feat: persist and replay generated interfaces with registry versioning`

---

## Phase 2 gate

| Check | Evidence |
|---|---|
| Registry | `contracts/openui/*` generated and committed; CI drift check passes |
| Prompt | Server sends the OpenUI prompt in `openui` mode |
| Streaming | Dashboard renders progressively from a chunked response |
| Components | Metric, table, chart, form, tabs all render |
| Actions | Filter and refresh work; unknown/bad actions rejected |
| Security | HTML/JS/unknown component/unknown action all rejected |
| Persistence | Reload replays the dashboard without a model call |
| Versioning | Registry mismatch is visible and non-fatal |
| Tests | Rust + web + Playwright green |

**Demo script (10 minutes):**

1. Create a project with a few artifacts.
2. New session → "Generative UI" mode.
3. Ask: "Build a dashboard comparing my artifacts by type and size."
4. Watch the dashboard stream in: metrics, table, chart.
5. Filter the table; click refresh; export the table as CSV.
6. Show the created artifact.
7. Reload; the dashboard replays; no model call.
8. Show a malformed/unknown action rejected with a clear error.

---

## Risks and notes

- **OpenUI API drift.** The registry wrapper is the only place that imports
  OpenUI internals. Contract export is pinned and CI-checked.
- **Prompt size.** The generated prompt can be large. It is included only in
  `openui` mode, not in every chat turn. Measure and cap; Phase 6 can add
  component grouping to shrink it.
- **Streaming parser errors.** Partial OpenUI Lang is expected; the renderer is
  designed for it. Errors are deferred to stream end.
- **Action abuse.** The action gateway is the security boundary. It validates
  the registry hash, the action name, and the args; it never executes free-form
  input.
- **Generated UI is not a security boundary.** Even a valid table/form cannot
  grant permissions; backend handlers enforce their own policy.
- **Charts.** ECharts is loaded lazily; the initial chat bundle must not include
  it.
