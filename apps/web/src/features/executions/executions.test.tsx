import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { Layout } from "@/app/layout";
import { ExecutionPage } from "@/features/executions/ExecutionPage";
import { emitTestEvent } from "@/test/mock-event-source";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const TASK_ID = "0192f0c0-0000-7000-8000-0000000000aa";
const EXECUTION_ID = "0192f0c0-0000-7000-8000-0000000000ab";
const TOOL_CALL_ID = "0192f0c0-0000-7000-8000-0000000000ac";
const APPROVAL_ID = "0192f0c0-0000-7000-8000-0000000000ad";
const ARTIFACT_ID = "0192f0c0-0000-7000-8000-0000000000ae";
const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const AGENT2_ID = "0192f0c0-0000-7000-8000-0000000000a2";
const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000b1";
const PROJECT2_ID = "0192f0c0-0000-7000-8000-0000000000b2";
const RETRIEVAL_ID = "0192f0c0-0000-7000-8000-0000000000af";

const STATUSES = [
  "CREATED",
  "PLANNING",
  "READY",
  "RUNNING",
  "WAITING_APPROVAL",
  "WAITING_DEPENDENCY",
  "VALIDATING",
  "COMPLETED",
  "FAILED",
  "CANCELLED",
  "EXPIRED",
] as const;

function makeTask(overrides: Record<string, unknown> = {}) {
  return {
    id: TASK_ID,
    project_id: PROJECT_ID,
    agent_id: AGENT_ID,
    parent_task_id: null,
    objective: "Write the weekly report and file it as an artifact",
    success_criteria: { artifact: true },
    plan: null,
    status: "RUNNING",
    priority: 0,
    budget: { max_tokens: 1000 },
    usage: { total_tokens: 42 },
    version: 3,
    idempotency_key: null,
    created_at: "2026-12-08T10:00:00Z",
    started_at: "2026-12-08T10:00:05Z",
    ended_at: "2026-12-08T10:01:05Z",
    error: null,
    ...overrides,
  };
}

const AGENTS = [
  {
    id: AGENT_ID,
    name: "Research Analyst",
    model_provider: "opencode",
    model_id: "small-model",
  },
  { id: AGENT2_ID, name: "Writer", model_provider: null, model_id: null },
];

const PROJECTS = [
  { id: PROJECT_ID, name: "Atlas", description: null, instructions: "", status: "active", created_at: "2026-12-08T09:00:00Z", updated_at: "2026-12-08T09:00:00Z", archived_at: null },
  { id: PROJECT2_ID, name: "Beacon", description: null, instructions: "", status: "active", created_at: "2026-12-08T09:00:00Z", updated_at: "2026-12-08T09:00:00Z", archived_at: null },
];

function makeApproval(overrides: Record<string, unknown> = {}) {
  return {
    id: APPROVAL_ID,
    task_id: TASK_ID,
    execution_id: EXECUTION_ID,
    tool_call_id: TOOL_CALL_ID,
    agent_id: AGENT_ID,
    action: "filesystem.write",
    payload_hash: "hash-abc-123",
    payload: {
      path: "notes/report.txt",
      content: "exact contents",
      _execution_token: "tok-secret-value",
      nested: { execution_token: "tok-other" },
    },
    target: "notes/report.txt",
    risk: "high",
    status: "pending",
    requested_at: "2026-12-08T10:00:20Z",
    decided_at: null,
    decided_by: null,
    reason: null,
    expires_at: "2026-12-08T10:15:00Z",
    approval_id: APPROVAL_ID,
    native: false,
    mcp: true,
    channel: "mcp",
    request_id: null,
    opencode_session_id: null,
    ...overrides,
  };
}

function makeToolCall(overrides: Record<string, unknown> = {}) {
  return [
    {
      id: TOOL_CALL_ID,
      execution_id: EXECUTION_ID,
      tool_key: "filesystem.write",
      args: {
        path: "notes/report.txt",
        content: "exact contents",
        _execution_token: "tok-secret-value",
        nested: { execution_token: "tok-other", keep: true },
      },
      result: { ok: true, artifact_id: ARTIFACT_ID, _execution_token: "tok-secret-value" },
      status: "succeeded",
      risk: "high",
      approval_id: APPROVAL_ID,
      started_at: "2026-12-08T10:00:10Z",
      ended_at: "2026-12-08T10:00:12Z",
      error: null,
      opencode_call_id: "oc-call-1",
      ...overrides,
    },
  ];
}

function ev(seq: number, type: string, data: Record<string, unknown>, opts: Record<string, unknown> = {}) {
  return {
    id: `0192f0c0-0000-7000-8000-${String(seq).padStart(12, "0")}`,
    seq,
    type,
    occurred_at: `2026-12-08T10:00:${String(seq).padStart(2, "0")}Z`,
    aggregate: (opts.aggregate as object) ?? { type: "task", id: TASK_ID },
    data,
  };
}

function baseEvents() {
  return [
    ev(1, "task.created", { task_id: TASK_ID, to: "CREATED" }),
    ev(2, "task.status_changed", { task_id: TASK_ID, from: "CREATED", to: "PLANNING" }),
    ev(3, "task.status_changed", { task_id: TASK_ID, from: "PLANNING", to: "READY" }),
    ev(4, "task.status_changed", { task_id: TASK_ID, from: "READY", to: "RUNNING" }),
    ev(5, "tool_call.started", { task_id: TASK_ID, execution_id: EXECUTION_ID, tool_call_id: TOOL_CALL_ID, tool_key: "filesystem.write" }, { aggregate: { type: "execution", id: EXECUTION_ID } }),
    ev(6, "approval.requested", { task_id: TASK_ID, execution_id: EXECUTION_ID, approval_id: APPROVAL_ID, tool_call_id: TOOL_CALL_ID, action: "filesystem.write", tool_key: "filesystem.write", target: "notes/report.txt", risk: "high", payload_hash: "hash-abc-123", expires_at: "2026-12-08T10:15:00Z" }),
    ev(7, "tool_call.completed", { task_id: TASK_ID, execution_id: EXECUTION_ID, tool_call_id: TOOL_CALL_ID, tool_key: "filesystem.write", result: { artifact_id: ARTIFACT_ID } }, { aggregate: { type: "execution", id: EXECUTION_ID } }),
    ev(8, "execution.completed", { task_id: TASK_ID, execution_id: EXECUTION_ID, artifacts: [ARTIFACT_ID], artifact_ids: [ARTIFACT_ID] }, { aggregate: { type: "execution", id: EXECUTION_ID } }),
    ev(9, "artifact.created", { id: ARTIFACT_ID, name: "report.txt" }, { aggregate: { type: "artifact", id: ARTIFACT_ID } }),
    ev(10, "memory.retrieved", { task_id: TASK_ID, retrieval_id: RETRIEVAL_ID, count: 1, tokens: 12, degraded: true }),
  ];
}

interface Harness {
  task: ReturnType<typeof makeTask>;
  approval: ReturnType<typeof makeApproval>;
  decisions: unknown[];
  cancels: unknown[];
  retries: unknown[];
  downloadRequested: () => boolean;
  taskListRequests: () => number;
}

function installHandlers(opts: {
  status?: string;
  events?: ReturnType<typeof ev>[];
  tasks?: ReturnType<typeof makeTask>[];
  approvals?: ReturnType<typeof makeApproval>[];
  noExecutions?: boolean;
} = {}): Harness {
  const state = {
    task: makeTask({ status: opts.status ?? "RUNNING" }),
    approval: makeApproval(),
    decisions: [] as unknown[],
    cancels: [] as unknown[],
    retries: [] as unknown[],
    downloaded: false,
    listRequests: 0,
    events: opts.events ?? baseEvents(),
  };
  const approvals = opts.approvals ?? [state.approval];
  server.use(
    http.get("/api/v1/agents", () => HttpResponse.json({ items: AGENTS, next_cursor: null })),
    http.get("/api/v1/projects", () => HttpResponse.json({ items: PROJECTS })),
    http.get("/api/v1/tasks", ({ request }) => {
      state.listRequests += 1;
      const url = new URL(request.url);
      const status = url.searchParams.get("status");
      const agentId = url.searchParams.get("agent_id");
      const projectId = url.searchParams.get("project_id");
      let items = opts.tasks ?? [state.task];
      if (status) items = items.filter((t) => t.status === status);
      if (agentId) items = items.filter((t) => t.agent_id === agentId);
      if (projectId) items = items.filter((t) => t.project_id === projectId);
      return HttpResponse.json({ items, next_cursor: null });
    }),
    http.get(`/api/v1/tasks/${TASK_ID}`, () => HttpResponse.json(state.task)),
    http.post(`/api/v1/tasks/${TASK_ID}/cancel`, async ({ request }) => {
      state.cancels.push(await request.json().catch(() => null));
      state.task = makeTask({ status: "CANCELLED", version: 4 });
      state.events = [
        ...state.events,
        ev(99, "task.status_changed", { task_id: TASK_ID, from: "RUNNING", to: "CANCELLED" }),
      ];
      return HttpResponse.json(state.task);
    }),
    http.post(`/api/v1/tasks/${TASK_ID}/retry`, async ({ request }) => {
      state.retries.push(await request.json().catch(() => null));
      state.task = makeTask({ status: "READY", version: 4, ended_at: null, error: null });
      return HttpResponse.json(state.task);
    }),
    http.get(`/api/v1/tasks/${TASK_ID}/events`, () =>
      HttpResponse.json({ items: state.events, next_cursor: null }),
    ),
    http.get(`/api/v1/tasks/${TASK_ID}/executions`, () =>
      HttpResponse.json({
        items: opts.noExecutions ? [] : [
          {
            id: EXECUTION_ID,
            task_id: TASK_ID,
            attempt: 1,
            status: "SUCCEEDED",
            opencode_session_id: "sess-1",
            usage: { total_tokens: 42 },
            started_at: "2026-12-08T10:00:05Z",
            ended_at: "2026-12-08T10:01:05Z",
            error: null,
          },
        ],
        next_cursor: null,
      }),
    ),
    http.get(`/api/v1/executions/${EXECUTION_ID}/tool-calls`, () =>
      HttpResponse.json({ items: makeToolCall(), next_cursor: null }),
    ),
    http.get("/api/v1/approvals", ({ request }) => {
      const url = new URL(request.url);
      const status = url.searchParams.get("status");
      let items = approvals.map((a) => (a.id === APPROVAL_ID ? state.approval : a));
      if (status && status !== "all") items = items.filter((a) => a.status === status);
      return HttpResponse.json({ items, next_cursor: null });
    }),
    http.post(`/api/v1/approvals/${APPROVAL_ID}/decision`, async ({ request }) => {
      const body = (await request.json()) as { decision: string; reason?: string };
      state.decisions.push(body);
      state.approval = makeApproval({
        status: body.decision === "approve_once" ? "approved" : "rejected",
        decided_at: "2026-12-08T10:05:00Z",
        decided_by: "user",
        reason: body.reason ?? null,
      });
      state.task = makeTask({ status: "RUNNING" });
      return HttpResponse.json(state.approval);
    }),
    http.get("/api/v1/artifacts", () =>
      HttpResponse.json({
        items: [
          {
            id: ARTIFACT_ID,
            project_id: PROJECT_ID,
            name: "report.txt",
            kind: "text",
            mime: "text/plain",
            size: 14,
            sha256: "abc123",
            current_version: 1,
            created_by: "agent",
            created_at: "2026-12-08T10:00:30Z",
            updated_at: "2026-12-08T10:00:30Z",
            deleted_at: null,
          },
        ],
        next_cursor: null,
      }),
    ),
    http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview`, () =>
      HttpResponse.text("hello from the artifact", { headers: { "content-type": "text/plain" } }),
    ),
    http.get(`/api/v1/artifacts/${ARTIFACT_ID}/download`, () => {
      state.downloaded = true;
      return HttpResponse.text("hello from the artifact");
    }),
    http.get("/api/v1/memories/retrievals", () =>
      HttpResponse.json({
        items: [
          {
            id: RETRIEVAL_ID,
            session_id: null,
            task_id: TASK_ID,
            project_id: PROJECT_ID,
            scope: `project:${PROJECT_ID}`,
            query: "weekly report preferences",
            items: [
              {
                kind: "fact",
                id: 7,
                text: "Prefers concise weekly reports",
                statement: "Prefers concise weekly reports",
                score: 0.9,
                why: "objective match",
                tokens: 12,
                scope: `project:${PROJECT_ID}`,
              },
            ],
            tokens: 12,
            degraded: true,
            created_at: "2026-12-08T10:00:06Z",
          },
        ],
        next_cursor: null,
      }),
    ),
  );
  return {
    task: state.task,
    approval: state.approval,
    decisions: state.decisions,
    cancels: state.cancels,
    retries: state.retries,
    downloadRequested: () => state.downloaded,
    taskListRequests: () => state.listRequests,
  };
}

beforeEach(() => {
  URL.createObjectURL = vi.fn(() => "blob:preview");
  URL.revokeObjectURL = vi.fn();
  vi.spyOn(HTMLAnchorElement.prototype, "click").mockImplementation(() => {});
});

afterEach(() => {
  vi.restoreAllMocks();
  vi.useRealTimers();
});

describe("ExecutionPage task list", () => {
  it("renders every known status and filters by status, agent, and project", async () => {
    const user = userEvent.setup();
    const tasks = STATUSES.map((status, i) =>
      makeTask({
        id: `0192f0c0-0000-7000-8000-${String(i + 10).padStart(12, "0")}`,
        status,
        objective: `Objective for ${status}`,
        agent_id: i % 2 === 0 ? AGENT_ID : AGENT2_ID,
        project_id: i % 2 === 0 ? PROJECT_ID : PROJECT2_ID,
      }),
    );
    installHandlers({ tasks });

    renderWithProviders(<ExecutionPage />);

    for (const status of STATUSES) {
      const row = (await screen.findAllByTestId("task-row")).find((r) =>
        r.textContent?.includes(`Objective for ${status}`),
      );
      expect(row, status).toBeTruthy();
      expect(within(row!).getByText(status)).toBeVisible();
    }
    expect(screen.getAllByText("Research Analyst").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Writer").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Atlas").length).toBeGreaterThan(0);

    await user.selectOptions(screen.getByLabelText("Status"), "COMPLETED");
    await waitFor(() => {
      expect(screen.queryByText("Objective for RUNNING")).toBeNull();
    });
    expect(screen.getByText("Objective for COMPLETED")).toBeVisible();

    await user.selectOptions(screen.getByLabelText("Agent"), AGENT2_ID);
    // COMPLETED belongs to the second agent, so it stays; CREATED (first
    // agent) is filtered out by the combined status+agent filters.
    expect(screen.getByText("Objective for COMPLETED")).toBeVisible();

    await user.selectOptions(screen.getByLabelText("Status"), "");
    expect(await screen.findByText("Objective for PLANNING")).toBeVisible();
    expect(screen.queryByText("Objective for CREATED")).toBeNull();

    // First agent's project contradicts the second agent: no rows.
    await user.selectOptions(screen.getByLabelText("Project"), PROJECT_ID);
    expect(await screen.findByText(/no executions yet/i)).toBeVisible();
  });

  it("links each task row to its detail page", async () => {
    installHandlers({});
    renderWithProviders(<ExecutionPage />);
    const link = await screen.findByRole("link", { name: /weekly report/i });
    expect(link).toHaveAttribute("href", `/executions/${TASK_ID}`);
  });

  it("shows an empty state", async () => {
    installHandlers({ tasks: [] });
    renderWithProviders(<ExecutionPage />);
    expect(await screen.findByText(/no executions yet/i)).toBeVisible();
  });

  it("shows an error with retry", async () => {
    const user = userEvent.setup();
    server.use(
      http.get("/api/v1/tasks", () =>
        HttpResponse.json({ error: { code: "boom", message: "tasks exploded" } }, { status: 500 }),
      ),
      http.get("/api/v1/agents", () => HttpResponse.json({ items: AGENTS, next_cursor: null })),
      http.get("/api/v1/projects", () => HttpResponse.json({ items: PROJECTS })),
      http.get("/api/v1/approvals", () => HttpResponse.json({ items: [], next_cursor: null })),
    );
    renderWithProviders(<ExecutionPage />);
    expect(await screen.findByRole("alert")).toHaveTextContent(/tasks exploded/i);
    const retry = screen.getByRole("button", { name: /retry/i });
    server.use(
      http.get("/api/v1/tasks", () => HttpResponse.json({ items: [makeTask()], next_cursor: null })),
    );
    await user.click(retry);
    expect(await screen.findByText(/weekly report/i)).toBeVisible();
  });
});

describe("TaskDetail + Timeline", () => {
  it("renders header, ordered timeline, tool drawer with scrubbed args, artifact preview/download, and memory provenance", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ status: "WAITING_APPROVAL" });
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);

    expect(await screen.findByTestId("task-status")).toHaveTextContent("WAITING_APPROVAL");
    expect(screen.getAllByText(/Research Analyst/).length).toBeGreaterThan(0);
    expect(screen.getByText(/small-model/)).toBeVisible();
    expect(screen.getByText(/Write the weekly report/)).toBeVisible();

    const entries = await screen.findAllByTestId("timeline-entry");
    const texts = entries.map((e) => e.textContent ?? "");
    const idx = (needle: string) =>
      texts.findIndex((t) => t.toLowerCase().includes(needle.toLowerCase()));
    expect(idx("CREATED")).toBeGreaterThanOrEqual(0);
    expect(idx("PLANNING")).toBeGreaterThan(idx("CREATED"));
    expect(idx("RUNNING")).toBeGreaterThan(idx("PLANNING"));
    expect(idx("filesystem.write")).toBeGreaterThan(idx("RUNNING"));
    expect(idx("Approval requested")).toBeGreaterThan(idx("RUNNING"));
    expect(idx("relative")).toBe(-1);

    // Approval details resolvable in timeline
    expect(screen.getAllByText(/hash-abc-123/).length).toBeGreaterThan(0);

    // Memory panel provenance
    expect(await screen.findByText(/weekly report preferences/)).toBeVisible();
    expect(screen.getByText(/Prefers concise weekly reports/)).toBeVisible();
    expect(screen.getByText(/Degraded/)).toBeVisible();
    expect(screen.getAllByText(new RegExp(RETRIEVAL_ID)).length).toBeGreaterThan(0);

    // Tool call drawer with scrubbing
    await user.click(screen.getByRole("button", { name: /filesystem\.write/i }));
    const drawer = await screen.findByRole("dialog", { name: /tool call/i });
    expect(within(drawer).getByText(/notes\/report\.txt/)).toBeVisible();
    expect(within(drawer).getByText(/"ok": true/)).toBeVisible();
    expect(within(drawer).getByText(/2s/)).toBeVisible();
    const approvalLink = within(drawer).getByRole("link", { name: new RegExp(APPROVAL_ID) });
    expect(approvalLink).toHaveAttribute("href", expect.stringContaining(APPROVAL_ID));
    expect(document.body.textContent).not.toContain("tok-secret-value");
    expect(document.body.textContent).not.toContain("tok-other");
    expect(document.body.textContent).not.toContain("_execution_token");
    expect(document.body.textContent).not.toContain("execution_token");

    // Artifact preview + download from timeline/panel
    const previewButtons = await screen.findAllByRole("button", { name: /preview report\.txt/i });
    await user.click(previewButtons[0]);
    expect(await screen.findByText("hello from the artifact")).toBeVisible();
    const downloadButtons = screen.getAllByRole("button", { name: /download/i });
    await user.click(downloadButtons[0]);
    await waitFor(() => expect(h.downloadRequested()).toBe(true));
  });

  it("approves once behind confirmation and updates the task from the server", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ status: "WAITING_APPROVAL" });
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);

    const card = await screen.findByTestId("approval-card");
    expect(within(card).getByText(/filesystem\.write/)).toBeVisible();
    expect(within(card).getAllByText(/notes\/report\.txt/).length).toBeGreaterThan(0);
    expect(within(card).getByText(/hash-abc-123/)).toBeVisible();
    expect(within(card).getByText(/exact contents/)).toBeVisible();
    expect(card.textContent).not.toContain("_execution_token");
    expect(screen.queryByText(/approve always/i)).toBeNull();

    await user.click(within(card).getByRole("button", { name: /approve once/i }));
    expect(h.decisions).toHaveLength(0);
    await user.click(within(card).getByRole("button", { name: /confirm approve/i }));

    await waitFor(() => expect(h.decisions).toEqual([{ decision: "approve_once" }]));
    await waitFor(() =>
      expect(screen.getByTestId("task-status")).toHaveTextContent("RUNNING"),
    );
    await waitFor(() => expect(screen.queryByTestId("approval-card")).toBeNull());
  });

  it("rejects with an optional reason behind confirmation", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ status: "WAITING_APPROVAL" });
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);

    const card = await screen.findByTestId("approval-card");
    await user.type(within(card).getByLabelText(/reason/i), "Too risky");
    await user.click(within(card).getByRole("button", { name: /^reject$/i }));
    expect(h.decisions).toHaveLength(0);
    await user.click(within(card).getByRole("button", { name: /confirm reject/i }));

    await waitFor(() =>
      expect(h.decisions).toEqual([{ decision: "reject", reason: "Too risky" }]),
    );
    await waitFor(() =>
      expect(screen.getByTestId("task-status")).toHaveTextContent("RUNNING"),
    );
  });

  it("surfaces approval API errors", async () => {
    const user = userEvent.setup();
    installHandlers({ status: "WAITING_APPROVAL" });
    server.use(
      http.post(`/api/v1/approvals/${APPROVAL_ID}/decision`, () =>
        HttpResponse.json(
          { error: { code: "invalid_transition", message: "approval expired server-side" } },
          { status: 409 },
        ),
      ),
    );
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);
    const card = await screen.findByTestId("approval-card");
    await user.click(within(card).getByRole("button", { name: /approve once/i }));
    await user.click(within(card).getByRole("button", { name: /confirm approve/i }));
    expect(await within(card).findByRole("alert")).toHaveTextContent(/expired server-side/i);
  });

  it("cancel posts {} and updates header and timeline from the server", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ status: "RUNNING" });
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);
    expect(await screen.findByTestId("task-status")).toHaveTextContent("RUNNING");

    await user.click(screen.getByRole("button", { name: /cancel task/i }));
    await waitFor(() => expect(h.cancels).toEqual([{}]));
    await waitFor(() =>
      expect(screen.getByTestId("task-status")).toHaveTextContent("CANCELLED"),
    );
    const entries = await screen.findAllByTestId("timeline-entry");
    expect(entries.some((e) => e.textContent?.includes("CANCELLED"))).toBe(true);
    expect(screen.queryByRole("button", { name: /cancel task/i })).toBeNull();
  });

  it("retry posts {} for FAILED tasks and updates the header", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ status: "FAILED" });
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);
    expect(await screen.findByTestId("task-status")).toHaveTextContent("FAILED");
    await user.click(screen.getByRole("button", { name: /^retry$/i }));
    await waitFor(() => expect(h.retries).toEqual([{}]));
    await waitFor(() =>
      expect(screen.getByTestId("task-status")).toHaveTextContent("READY"),
    );
  });

  it("SSE event updates the timeline without refresh", async () => {
    installHandlers({ status: "RUNNING" });
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);
    await screen.findAllByTestId("timeline-entry");

    await act(async () => {
      emitTestEvent({
        id: "0192f0c0-0000-7000-8000-000000000099",
        seq: 50,
        type: "task.status_changed",
        occurred_at: "2026-12-08T10:02:00Z",
        aggregate: { type: "task", id: TASK_ID },
        data: { task_id: TASK_ID, from: "RUNNING", to: "VALIDATING" },
      });
    });

    const entries = await screen.findAllByTestId("timeline-entry");
    expect(entries.some((e) => e.textContent?.includes("VALIDATING"))).toBe(true);
    // deduped: exactly one VALIDATING entry from the live event (fetched list has none yet, refetch may add same id)
    expect(entries.filter((e) => e.textContent?.includes("VALIDATING"))).toHaveLength(1);
  });

  it("shows empty and loading states on detail", async () => {
    installHandlers({ status: "CREATED", events: [], approvals: [], noExecutions: true });
    renderWithProviders(<ExecutionPage taskId={TASK_ID} />);
    expect(await screen.findByText(/no timeline events yet/i)).toBeVisible();
  });
});

describe("Approval inbox + sidebar pending count", () => {
  it("shows pending approvals in the inbox with live count", async () => {
    installHandlers({ status: "WAITING_APPROVAL" });
    renderWithProviders(<ExecutionPage />);
    expect(await screen.findByText(/approval inbox/i)).toBeVisible();
    const card = await screen.findByTestId("approval-card");
    expect(within(card).getByText(/filesystem\.write/)).toBeVisible();
    expect(screen.getByTestId("pending-approvals-count")).toHaveTextContent("1");
  });

  it("shows the pending count badge in the sidebar", async () => {
    installHandlers({ status: "WAITING_APPROVAL" });
    renderWithProviders(<Layout />);
    expect(await screen.findByRole("link", { name: /executions/i })).toBeVisible();
    expect(await screen.findByTestId("pending-approvals-count")).toHaveTextContent("1");
  });

  it("falls back to 5s polling while the stream is not open", async () => {
    vi.useFakeTimers();
    const h = installHandlers({});
    renderWithProviders(<ExecutionPage />);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(100);
    });
    const before = h.taskListRequests();
    expect(before).toBeGreaterThan(0);
    await act(async () => {
      await vi.advanceTimersByTimeAsync(5_100);
    });
    expect(h.taskListRequests()).toBeGreaterThan(before);
  });
});
