import { expect, test, type Page } from "@playwright/test";

// AGT-06 execution monitor against mocked API routes (Playwright route
// interception): task filters, artifact preview, live SSE timeline
// updates, approval approve/reject, and cancel — all server-authoritative.

const TASK_ID = "0192f0c0-0000-7000-8000-0000000000aa";
const EXECUTION_ID = "0192f0c0-0000-7000-8000-0000000000ab";
const TOOL_CALL_ID = "0192f0c0-0000-7000-8000-0000000000ac";
const APPROVAL_ID = "0192f0c0-0000-7000-8000-0000000000ad";
const ARTIFACT_ID = "0192f0c0-0000-7000-8000-0000000000ae";
const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000b1";
const RETRIEVAL_ID = "0192f0c0-0000-7000-8000-0000000000af";

function makeTask(status: string, overrides: Record<string, unknown> = {}) {
  return {
    id: TASK_ID,
    project_id: PROJECT_ID,
    agent_id: AGENT_ID,
    parent_task_id: null,
    objective: "Write the weekly report and file it as an artifact",
    success_criteria: { artifact: true },
    plan: null,
    status,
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

function ev(seq: number, type: string, data: Record<string, unknown>) {
  return {
    id: `0192f0c0-0000-7000-8000-${String(seq).padStart(12, "0")}`,
    seq,
    type,
    occurred_at: `2026-12-08T10:00:${String(seq).padStart(2, "0")}Z`,
    aggregate:
      type === "artifact.created"
        ? { type: "artifact", id: ARTIFACT_ID }
        : type.startsWith("execution.") || type.startsWith("tool_call.")
          ? { type: "execution", id: EXECUTION_ID }
          : { type: "task", id: TASK_ID },
    data,
  };
}

interface MockState {
  status: string;
  approvalStatus: string;
  decisions: Array<{ decision: string; reason?: string }>;
  cancels: number;
  sseFrame: string | null;
  sseSent: boolean;
}

async function mockApi(page: Page, initialStatus: string, sseFrame: string | null = null) {
  const state: MockState = {
    status: initialStatus,
    approvalStatus: "pending",
    decisions: [],
    cancels: 0,
    sseFrame,
    sseSent: false,
  };

  const events = () => [
    ev(1, "task.created", { task_id: TASK_ID, to: "CREATED" }),
    ev(2, "task.status_changed", { task_id: TASK_ID, from: "CREATED", to: "PLANNING" }),
    ev(3, "task.status_changed", { task_id: TASK_ID, from: "PLANNING", to: "READY" }),
    ev(4, "task.status_changed", { task_id: TASK_ID, from: "READY", to: "RUNNING" }),
    ev(6, "approval.requested", {
      task_id: TASK_ID,
      execution_id: EXECUTION_ID,
      approval_id: APPROVAL_ID,
      tool_call_id: TOOL_CALL_ID,
      action: "filesystem.write",
      tool_key: "filesystem.write",
      target: "notes/report.txt",
      risk: "high",
      payload_hash: "hash-abc-123",
      expires_at: "2026-12-08T10:15:00Z",
    }),
    ev(7, "tool_call.completed", {
      task_id: TASK_ID,
      execution_id: EXECUTION_ID,
      tool_call_id: TOOL_CALL_ID,
      tool_key: "filesystem.write",
      result: { artifact_id: ARTIFACT_ID },
    }),
    ev(8, "execution.completed", {
      task_id: TASK_ID,
      execution_id: EXECUTION_ID,
      artifacts: [ARTIFACT_ID],
      artifact_ids: [ARTIFACT_ID],
    }),
    ev(9, "artifact.created", { id: ARTIFACT_ID, name: "report.txt" }),
    ev(10, "memory.retrieved", {
      task_id: TASK_ID,
      retrieval_id: RETRIEVAL_ID,
      count: 1,
      tokens: 12,
      degraded: false,
    }),
  ];

  const approval = () => ({
    id: APPROVAL_ID,
    approval_id: APPROVAL_ID,
    task_id: TASK_ID,
    execution_id: EXECUTION_ID,
    tool_call_id: TOOL_CALL_ID,
    agent_id: AGENT_ID,
    action: "filesystem.write",
    payload_hash: "hash-abc-123",
    payload: { path: "notes/report.txt", content: "exact contents" },
    target: "notes/report.txt",
    risk: "high",
    status: state.approvalStatus,
    requested_at: "2026-12-08T10:00:20Z",
    decided_at: state.approvalStatus === "pending" ? null : "2026-12-08T10:05:00Z",
    decided_by: state.approvalStatus === "pending" ? null : "user",
    reason: null,
    expires_at: "2026-12-08T10:15:00Z",
    native: false,
    mcp: true,
    channel: "mcp",
    request_id: null,
    opencode_session_id: null,
  });

  await page.route("**/api/v1/**", async (route) => {
    const url = new URL(route.request().url());
    const path = url.pathname;
    const method = route.request().method();
    const json = (body: unknown, status = 200) =>
      route.fulfill({
        status,
        contentType: "application/json",
        body: JSON.stringify(body),
      });

    if (path === "/api/v1/health") return json({ status: "ok" });
    if (path === "/api/v1/events") {
      const body = state.sseFrame && !state.sseSent ? state.sseFrame : "";
      state.sseSent = true;
      return route.fulfill({ status: 200, contentType: "text/event-stream", body });
    }
    if (path === "/api/v1/agents") {
      return json({
        items: [
          { id: AGENT_ID, name: "Research Analyst", model_provider: "opencode", model_id: "small-model" },
        ],
        next_cursor: null,
      });
    }
    if (path === "/api/v1/projects") {
      return json({
        items: [
          {
            id: PROJECT_ID,
            name: "Atlas",
            description: null,
            instructions: "",
            status: "active",
            created_at: "2026-12-08T09:00:00Z",
            updated_at: "2026-12-08T09:00:00Z",
            archived_at: null,
          },
        ],
      });
    }
    if (path === "/api/v1/tasks" && method === "GET") {
      const status = url.searchParams.get("status");
      const all = [
        makeTask(state.status),
        makeTask("COMPLETED", {
          id: "0192f0c0-0000-7000-8000-0000000000bb",
          objective: "Finished yesterday mission",
        }),
      ];
      return json({
        items: status ? all.filter((t) => t.status === status) : all,
        next_cursor: null,
      });
    }
    if (path === `/api/v1/tasks/${TASK_ID}` && method === "GET") {
      return json(makeTask(state.status));
    }
    if (path === `/api/v1/tasks/${TASK_ID}/cancel` && method === "POST") {
      state.cancels += 1;
      state.status = "CANCELLED";
      return json(makeTask("CANCELLED"));
    }
    if (path === `/api/v1/tasks/${TASK_ID}/retry` && method === "POST") {
      state.status = "READY";
      return json(makeTask("READY"));
    }
    if (path === `/api/v1/tasks/${TASK_ID}/events`) {
      return json({ items: events(), next_cursor: null });
    }
    if (path === `/api/v1/tasks/${TASK_ID}/executions`) {
      return json({
        items: [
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
      });
    }
    if (path === `/api/v1/executions/${EXECUTION_ID}/tool-calls`) {
      return json({
        items: [
          {
            id: TOOL_CALL_ID,
            execution_id: EXECUTION_ID,
            tool_key: "filesystem.write",
            args: { path: "notes/report.txt", content: "exact contents" },
            result: { ok: true, artifact_id: ARTIFACT_ID },
            status: "succeeded",
            risk: "high",
            approval_id: APPROVAL_ID,
            started_at: "2026-12-08T10:00:10Z",
            ended_at: "2026-12-08T10:00:12Z",
            error: null,
            opencode_call_id: "oc-call-1",
          },
        ],
        next_cursor: null,
      });
    }
    if (path === "/api/v1/approvals" && method === "GET") {
      const status = url.searchParams.get("status");
      const items = status === "pending" && state.approvalStatus !== "pending" ? [] : [approval()];
      return json({ items, next_cursor: null });
    }
    if (path === `/api/v1/approvals/${APPROVAL_ID}/decision` && method === "POST") {
      const body = route.request().postDataJSON() as { decision: string; reason?: string };
      state.decisions.push(body);
      state.approvalStatus = body.decision === "approve_once" ? "approved" : "rejected";
      state.status = "RUNNING";
      return json(approval());
    }
    if (path === "/api/v1/artifacts") {
      return json({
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
      });
    }
    if (path === `/api/v1/artifacts/${ARTIFACT_ID}/preview`) {
      return route.fulfill({ status: 200, contentType: "text/plain", body: "hello from the artifact" });
    }
    if (path === `/api/v1/artifacts/${ARTIFACT_ID}/download`) {
      return route.fulfill({ status: 200, contentType: "text/plain", body: "hello from the artifact" });
    }
    if (path === "/api/v1/memories/retrievals") {
      return json({
        items: [
          {
            id: RETRIEVAL_ID,
            session_id: null,
            task_id: TASK_ID,
            project_id: PROJECT_ID,
            scope: `project:${PROJECT_ID}`,
            query: "weekly report preferences",
            items: [],
            tokens: 12,
            degraded: false,
            created_at: "2026-12-08T10:00:06Z",
          },
        ],
        next_cursor: null,
      });
    }
    return json({ error: { code: "not_found", message: `unmocked ${path}` } }, 404);
  });

  return state;
}

test.beforeEach(async ({ page }) => {
  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();
});

test("task list filters by status", async ({ page }) => {
  test.setTimeout(120_000);
  await mockApi(page, "RUNNING");
  await page.goto("/executions");
  await expect(page.getByText("Write the weekly report and file it as an artifact")).toBeVisible();
  await expect(page.getByText("Finished yesterday mission")).toBeVisible();

  await page.getByLabel("Status").selectOption("COMPLETED");
  await expect(page.getByText("Finished yesterday mission")).toBeVisible();
  await expect(
    page.getByText("Write the weekly report and file it as an artifact"),
  ).toBeHidden();
});

test("artifact link opens preview on the task detail", async ({ page }) => {
  test.setTimeout(120_000);
  await mockApi(page, "RUNNING");
  await page.goto(`/executions/${TASK_ID}`);
  await expect(page.getByTestId("task-status")).toHaveText("RUNNING");

  await page.getByRole("button", { name: "Preview report.txt" }).first().click();
  await expect(page.getByText("hello from the artifact")).toBeVisible();
});

test("SSE event updates the timeline without refresh", async ({ page }) => {
  test.setTimeout(120_000);
  const frameEvent = {
    id: "0192f0c0-0000-7000-8000-000000000099",
    seq: 50,
    type: "task.status_changed",
    occurred_at: "2026-12-08T10:02:00Z",
    aggregate: { type: "task", id: TASK_ID },
    data: { task_id: TASK_ID, from: "RUNNING", to: "VALIDATING" },
  };
  const frame = `event: task.status_changed\ndata: ${JSON.stringify(frameEvent)}\n\n`;
  await mockApi(page, "RUNNING", frame);
  await page.goto(`/executions/${TASK_ID}`);
  await expect(page.getByTestId("task-status")).toHaveText("RUNNING");
  await expect(page.getByText("VALIDATING").first()).toBeVisible();
});

test("approving once updates the task from the server", async ({ page }) => {
  test.setTimeout(120_000);
  const state = await mockApi(page, "WAITING_APPROVAL");
  await page.goto(`/executions/${TASK_ID}`);
  await expect(page.getByTestId("task-status")).toHaveText("WAITING_APPROVAL");

  const card = page.getByTestId("approval-card").first();
  await expect(card.getByText("filesystem.write").first()).toBeVisible();
  await expect(card.getByText(/exact contents/)).toBeVisible();
  await card.getByRole("button", { name: "Approve once" }).click();
  await card.getByRole("button", { name: "Confirm approve" }).click();

  await expect(page.getByTestId("task-status")).toHaveText("RUNNING");
  expect(state.decisions).toEqual([{ decision: "approve_once" }]);
});

test("rejecting sends the reason and updates the task", async ({ page }) => {
  test.setTimeout(120_000);
  const state = await mockApi(page, "WAITING_APPROVAL");
  await page.goto(`/executions/${TASK_ID}`);
  await expect(page.getByTestId("task-status")).toHaveText("WAITING_APPROVAL");

  const card = page.getByTestId("approval-card").first();
  await card.getByLabel(/Reason/).fill("Too risky");
  await card.getByRole("button", { name: "Reject" }).click();
  await card.getByRole("button", { name: "Confirm reject" }).click();

  await expect(page.getByTestId("task-status")).toHaveText("RUNNING");
  expect(state.decisions).toEqual([{ decision: "reject", reason: "Too risky" }]);
});

test("cancel updates the header from the server", async ({ page }) => {
  test.setTimeout(120_000);
  const state = await mockApi(page, "RUNNING");
  await page.goto(`/executions/${TASK_ID}`);
  await expect(page.getByTestId("task-status")).toHaveText("RUNNING");

  await page.getByRole("button", { name: "Cancel task" }).click();
  await expect(page.getByTestId("task-status")).toHaveText("CANCELLED");
  expect(state.cancels).toBe(1);
});
