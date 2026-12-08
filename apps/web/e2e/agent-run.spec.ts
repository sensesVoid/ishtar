import { expect, test, type Page } from "@playwright/test";

// AGT-07 Agent Manager against mocked API routes (Playwright route
// interception): list/filter, create with skill + tool assignment
// (ids only), test run with inline approve-once approval and linked
// artifact, and the stale-version 409 reload prompt. All state shown
// comes from the mocked server responses — never optimistic.

const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const AGENT2_ID = "0192f0c0-0000-7000-8000-0000000000a2";
const NEW_AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a3";
const TASK_ID = "0192f0c0-0000-7000-8000-0000000000aa";
const EXECUTION_ID = "0192f0c0-0000-7000-8000-0000000000ab";
const TOOL_CALL_ID = "0192f0c0-0000-7000-8000-0000000000ac";
const APPROVAL_ID = "0192f0c0-0000-7000-8000-0000000000ad";
const ARTIFACT_ID = "0192f0c0-0000-7000-8000-0000000000ae";

interface AgentFixture {
  id: string;
  name: string;
  description: string | null;
  role: string | null;
  instructions: string;
  model_provider: string | null;
  model_id: string | null;
  skill_ids: number[];
  memory_scope: string;
  permissions: unknown;
  limits: unknown;
  status: string;
  version: number;
  created_at: string;
  updated_at: string;
}

function makeAgent(overrides: Record<string, unknown> = {}): AgentFixture {
  return {
    id: AGENT_ID,
    name: "Research Analyst",
    description: "Finds opportunities",
    role: "researcher",
    instructions: "Research carefully and cite sources.",
    model_provider: "opencode",
    model_id: "small-model",
    skill_ids: [7],
    memory_scope: "project",
    permissions: {},
    limits: { max_tokens: 1000 },
    status: "active",
    version: 2,
    created_at: "2026-12-08T09:00:00Z",
    updated_at: "2026-12-08T09:30:00Z",
    ...overrides,
  } as AgentFixture;
}

function makeTask(status: string, overrides: Record<string, unknown> = {}) {
  return {
    id: TASK_ID,
    project_id: null,
    agent_id: AGENT_ID,
    parent_task_id: null,
    objective: "Compare three opportunities",
    success_criteria: "A markdown report artifact exists",
    plan: null,
    status,
    priority: 0,
    budget: {},
    usage: { total_tokens: 42 },
    version: 2,
    idempotency_key: null,
    created_at: "2026-12-08T10:00:00Z",
    started_at: "2026-12-08T10:00:05Z",
    ended_at: null,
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
  creates: Array<Record<string, unknown>>;
  toolPuts: Array<{ agentId: string; toolKeys: string[] }>;
  tasks: Array<Record<string, unknown>>;
  decisions: Array<{ decision: string; reason?: string }>;
  bumpAgent: (overrides: Record<string, unknown>) => void;
}

async function mockApi(page: Page): Promise<MockState> {
  const state: MockState = {
    creates: [],
    toolPuts: [],
    tasks: [],
    decisions: [],
    bumpAgent: () => {},
  };

  const agents = new Map<string, ReturnType<typeof makeAgent>>([
    [AGENT_ID, makeAgent()],
    [
      AGENT2_ID,
      makeAgent({
        id: AGENT2_ID,
        name: "Paused Writer",
        role: "writer",
        skill_ids: [],
        status: "paused",
        version: 1,
        model_provider: null,
        model_id: null,
      }),
    ],
  ]);
  const toolMap = new Map<string, string[]>([[AGENT_ID, ["web.search"]]]);
  let task = makeTask("WAITING_APPROVAL");
  let approvalStatus = "pending";

  state.bumpAgent = (overrides: Record<string, unknown>) => {
    const current = agents.get(AGENT_ID);
    if (current) agents.set(AGENT_ID, { ...current, ...overrides } as typeof current);
  };

  const events = () => [
    ev(1, "task.created", { task_id: TASK_ID, to: "CREATED" }),
    ev(2, "task.status_changed", { task_id: TASK_ID, from: "PLANNING", to: "RUNNING" }),
    ev(3, "approval.requested", {
      task_id: TASK_ID,
      execution_id: EXECUTION_ID,
      approval_id: APPROVAL_ID,
      action: "filesystem.write",
      target: "notes/report.txt",
      risk: "high",
      payload_hash: "hash-abc-123",
      expires_at: "2026-12-08T10:15:00Z",
    }),
    ev(4, "tool_call.completed", {
      task_id: TASK_ID,
      execution_id: EXECUTION_ID,
      tool_call_id: TOOL_CALL_ID,
      tool_key: "filesystem.write",
      result: { artifact_id: ARTIFACT_ID },
    }),
    ev(5, "artifact.created", { id: ARTIFACT_ID, name: "report.txt" }),
  ];

  const approval = () => ({
    id: APPROVAL_ID,
    approval_id: APPROVAL_ID,
    task_id: TASK_ID,
    execution_id: EXECUTION_ID,
    tool_call_id: TOOL_CALL_ID,
    agent_id: task.agent_id,
    action: "filesystem.write",
    payload_hash: "hash-abc-123",
    payload: { path: "notes/report.txt", content: "exact contents" },
    target: "notes/report.txt",
    risk: "high",
    status: approvalStatus,
    requested_at: "2026-12-08T10:00:20Z",
    decided_at: approvalStatus === "pending" ? null : "2026-12-08T10:05:00Z",
    decided_by: approvalStatus === "pending" ? null : "user",
    reason: null,
    expires_at: "2026-12-08T10:15:00Z",
    native: false,
    mcp: true,
    channel: "mcp",
    request_id: null,
    opencode_session_id: null,
  });

  const assignmentItems = (agentId: string) =>
    (toolMap.get(agentId) ?? []).map((toolKey) => ({
      agent_id: agentId,
      tool_key: toolKey,
      enabled: true,
      config: {},
    }));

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
      return route.fulfill({ status: 200, contentType: "text/event-stream", body: "" });
    }
    if (path === "/api/v1/projects") return json({ items: [] });
    if (path === "/api/v1/agents" && method === "GET") {
      const status = url.searchParams.get("status");
      const items = [...agents.values()].filter(
        (agent) => !status || agent.status === status,
      );
      return json({ items, next_cursor: null });
    }
    if (path === "/api/v1/agents" && method === "POST") {
      const body = route.request().postDataJSON() as Record<string, unknown>;
      state.creates.push(body);
      const created = makeAgent({
        id: NEW_AGENT_ID,
        name: body.name as string,
        description: (body.description as string | undefined) ?? null,
        role: (body.role as string | undefined) ?? null,
        instructions: body.instructions as string,
        model_provider: (body.model_provider as string | undefined) ?? null,
        model_id: (body.model_id as string | undefined) ?? null,
        skill_ids: (body.skill_ids as number[] | undefined) ?? [],
        memory_scope: (body.memory_scope as string | undefined) ?? "project",
        permissions: body.permissions ?? {},
        limits: body.limits ?? {},
        status: (body.status as string | undefined) ?? "active",
        version: 1,
      });
      agents.set(NEW_AGENT_ID, created);
      return json(created, 201);
    }
    if (path === "/api/v1/skills") {
      return json({
        items: [
          { id: 7, name: "research-skill", trigger_keys: ["research-trigger"], version: 2, retired: false },
          { id: 8, name: "legacy-skill", trigger_keys: ["legacy-trigger"], version: 1, retired: true },
        ],
      });
    }
    if (path === "/api/v1/tools") {
      return json({
        items: [
          { id: "0192f0c0-0000-7000-8000-0000000000c1", key: "web.search", name: "Web search", description: "Search the web", risk: "low", timeout_ms: 30_000, enabled: true },
          { id: "0192f0c0-0000-7000-8000-0000000000c2", key: "artifact.create", name: "Create artifact", description: "Create an artifact", risk: "low", timeout_ms: 30_000, enabled: true },
          { id: "0192f0c0-0000-7000-8000-0000000000c4", key: "filesystem.write", name: "Write file", description: "Write a workspace file", risk: "high", timeout_ms: 30_000, enabled: true },
          { id: "0192f0c0-0000-7000-8000-0000000000c5", key: "shell.exec", name: "Shell", description: "Run a shell command", risk: "critical", timeout_ms: 30_000, enabled: false },
        ],
      });
    }
    if (path === "/api/v1/models") {
      return json({
        items: [
          { provider_id: "opencode", model_id: "small-model", name: "Small Model", tools: true, context_limit: 128_000, output_limit: 4096, enabled: true },
        ],
        providers: [{ id: "opencode", name: "OpenCode", activation: "enabled", model_count: 1 }],
      });
    }
    if (path === "/api/v1/tasks" && method === "GET") {
      const agentId = url.searchParams.get("agent_id");
      const status = url.searchParams.get("status");
      let items = [task];
      if (agentId) items = items.filter((t) => t.agent_id === agentId);
      if (status) items = items.filter((t) => t.status === status);
      return json({ items, next_cursor: null });
    }
    if (path === "/api/v1/tasks" && method === "POST") {
      const body = route.request().postDataJSON() as Record<string, unknown>;
      state.tasks.push(body);
      task = makeTask("WAITING_APPROVAL", {
        agent_id: body.agent_id,
        objective: body.objective,
        success_criteria: body.success_criteria ?? {},
      });
      approvalStatus = "pending";
      return json(task, 202);
    }
    if (path === "/api/v1/approvals" && method === "GET") {
      const status = url.searchParams.get("status");
      const current = approval();
      const items = status && status !== "all" && current.status !== status ? [] : [current];
      return json({ items, next_cursor: null });
    }
    if (path === "/api/v1/artifacts") {
      return json({
        items: [
          {
            id: ARTIFACT_ID,
            project_id: null,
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
    if (path === `/api/v1/tasks/${TASK_ID}`) return json(task);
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
            status: "RUNNING",
            opencode_session_id: "sess-1",
            usage: { total_tokens: 42 },
            started_at: "2026-12-08T10:00:05Z",
            ended_at: null,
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
    if (path === `/api/v1/approvals/${APPROVAL_ID}/decision` && method === "POST") {
      const body = route.request().postDataJSON() as { decision: string; reason?: string };
      state.decisions.push(body);
      approvalStatus = body.decision === "approve_once" ? "approved" : "rejected";
      task = { ...task, status: "RUNNING", version: 3 };
      return json(approval());
    }

    const agentMatch = path.match(/^\/api\/v1\/agents\/([^/]+)$/);
    if (agentMatch) {
      const id = agentMatch[1];
      const agent = agents.get(id);
      if (!agent) return json({ error: { code: "not_found", message: "agent not found" } }, 404);
      if (method === "GET") return json(agent);
      if (method === "PUT") {
        const body = route.request().postDataJSON() as Record<string, unknown>;
        if (body.expected_version !== agent.version) {
          return json(
            {
              error: {
                code: "version_conflict",
                message: `version conflict: expected ${body.expected_version}, current version is ${agent.version}`,
                details: { expected_version: body.expected_version, current_version: agent.version },
              },
            },
            409,
          );
        }
        const updated = {
          ...agent,
          name: (body.name as string | undefined) ?? agent.name,
          instructions: (body.instructions as string | undefined) ?? agent.instructions,
          skill_ids: (body.skill_ids as number[]) ?? agent.skill_ids,
          version: agent.version + 1,
          updated_at: "2026-12-08T11:00:00Z",
        };
        agents.set(id, updated);
        return json(updated);
      }
    }
    const versionsMatch = path.match(/^\/api\/v1\/agents\/([^/]+)\/versions$/);
    if (versionsMatch) {
      const agentId = versionsMatch[1];
      const current = agents.get(agentId);
      const snapshot = (version: number, name: string) => ({
        id: `0192f0c0-0000-7000-8000-${String(version).padStart(12, "0")}`,
        agent_id: agentId,
        version,
        snapshot: {
          name,
          description: current?.description ?? null,
          role: current?.role ?? null,
          instructions: version === 1 ? "First draft instructions." : (current?.instructions ?? ""),
          model_provider: current?.model_provider ?? null,
          model_id: current?.model_id ?? null,
          skill_ids: current?.skill_ids ?? [],
          memory_scope: current?.memory_scope ?? "project",
          permissions: {},
          limits: {},
          status: current?.status ?? "active",
        },
        created_at: "2026-12-08T09:00:00Z",
      });
      return json({
        items: [snapshot(1, "Draft Analyst"), snapshot(2, current?.name ?? "Agent")],
        next_cursor: null,
      });
    }
    const toolsMatch = path.match(/^\/api\/v1\/agents\/([^/]+)\/tools$/);
    if (toolsMatch) {
      const id = toolsMatch[1];
      if (method === "PUT") {
        const body = route.request().postDataJSON() as { tool_keys?: string[] };
        const toolKeys = body.tool_keys ?? [];
        state.toolPuts.push({ agentId: id, toolKeys });
        toolMap.set(id, toolKeys);
      }
      return json({ items: assignmentItems(id), next_cursor: null });
    }

    return json({ error: { code: "not_found", message: `unmocked ${path}` } }, 404);
  });

  return state;
}

test.beforeEach(async ({ page }) => {
  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();
});

test("lists agents and filters by status", async ({ page }) => {
  test.setTimeout(120_000);
  await mockApi(page);
  await page.goto("/agents");
  await expect(page.getByRole("link", { name: "Research Analyst" })).toBeVisible();
  await expect(page.getByRole("link", { name: "Paused Writer" })).toBeVisible();

  await page.getByLabel(/filter by status/i).selectOption("paused");
  await expect(page.getByRole("link", { name: "Paused Writer" })).toBeVisible();
  await expect(page.getByRole("link", { name: "Research Analyst" })).toBeHidden();
});

test("creates an agent with skill and tools, then test-runs it with approval and artifact", async ({ page }) => {
  test.setTimeout(120_000);
  const state = await mockApi(page);
  await page.goto("/agents");

  await page.getByLabel("Name", { exact: true }).fill("E2E Analyst");
  await page.getByLabel(/instructions/i).fill("Research things carefully.");
  await page.getByLabel(/research-skill/).check();
  await page.getByLabel(/web\.search/).check();
  await page.getByLabel(/artifact\.create/).check();
  // High-risk tools need the explicit enable first.
  await expect(page.getByLabel(/filesystem\.write/)).toBeDisabled();
  await page.getByLabel(/explicitly enable high-risk/i).check();
  await page.getByLabel(/filesystem\.write/).check();

  await page.getByRole("button", { name: /create agent/i }).click();
  await expect(page).toHaveURL(new RegExp(`/agents/${NEW_AGENT_ID}$`));
  await expect(page.getByRole("heading", { name: "E2E Analyst" })).toBeVisible();

  expect(state.creates).toHaveLength(1);
  expect(state.creates[0].skill_ids).toEqual([7]);
  expect(JSON.stringify(state.creates[0])).not.toContain("research-skill");
  expect(JSON.stringify(state.creates[0])).not.toContain("research-trigger");
  expect(state.toolPuts).toEqual([
    { agentId: NEW_AGENT_ID, toolKeys: ["web.search", "artifact.create", "filesystem.write"] },
  ]);

  await page.getByLabel(/test run objective/i).fill("Compare three opportunities and file the report");
  await page.getByLabel(/success criteria/i).fill("A markdown report artifact exists");
  await page.getByRole("button", { name: /start test run/i }).click();

  await expect(page.getByTestId("test-run-status")).toHaveText("WAITING_APPROVAL");
  expect(state.tasks).toHaveLength(1);
  expect(state.tasks[0].agent_id).toBe(NEW_AGENT_ID);
  await expect(page.getByTestId("timeline-entry").filter({ hasText: "filesystem.write" }).first()).toBeVisible();
  await expect(page.getByTestId("test-run-artifact")).toContainText("report.txt");

  const card = page.getByTestId("approval-card").first();
  await expect(card.getByText("filesystem.write").first()).toBeVisible();
  await expect(page.getByText(/approve always/i)).toHaveCount(0);
  await card.getByRole("button", { name: "Approve once" }).click();
  await card.getByRole("button", { name: "Confirm approve" }).click();

  await expect(page.getByTestId("test-run-status")).toHaveText("RUNNING");
  expect(state.decisions).toEqual([{ decision: "approve_once" }]);
});

test("stale edit shows the 409 reload prompt and reloads server values", async ({ page }) => {
  test.setTimeout(120_000);
  const state = await mockApi(page);
  await page.goto(`/agents/${AGENT_ID}`);
  await expect(page.getByRole("heading", { name: "Research Analyst" })).toBeVisible();

  // Another editor saved first: server is at v3 under a new name.
  state.bumpAgent({ version: 3, name: "Server Renamed", updated_at: "2026-12-08T12:00:00Z" });

  await page.getByLabel("Name", { exact: true }).fill("My Conflicting Edit");
  await page.getByRole("button", { name: /save changes/i }).click();

  const alert = page.getByRole("alert").filter({ hasText: /version conflict/i });
  await expect(alert).toBeVisible();
  await expect(alert).toContainText(/name/i);

  await alert.getByRole("button", { name: /reload/i }).click();
  await expect(page.getByLabel("Name", { exact: true })).toHaveValue("Server Renamed");
});
