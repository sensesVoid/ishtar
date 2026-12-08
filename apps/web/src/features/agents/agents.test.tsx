import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";
import { act, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { delay, http, HttpResponse } from "msw";
import { Route, Routes, useLocation } from "react-router-dom";

import { AgentDetailPage } from "@/features/agents/AgentDetailPage";
import { AgentListPage } from "@/features/agents/AgentListPage";
import { SkillPicker } from "@/features/agents/SkillPicker";
import { ToolPicker } from "@/features/agents/ToolPicker";
import type { SkillSummary } from "@/features/memory/types";
import { emitTestEvent, MockEventSource } from "@/test/mock-event-source";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const AGENT2_ID = "0192f0c0-0000-7000-8000-0000000000a2";
const NEW_AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a3";
const TASK_ID = "0192f0c0-0000-7000-8000-0000000000aa";
const EXECUTION_ID = "0192f0c0-0000-7000-8000-0000000000ab";
const TOOL_CALL_ID = "0192f0c0-0000-7000-8000-0000000000ac";
const APPROVAL_ID = "0192f0c0-0000-7000-8000-0000000000ad";
const ARTIFACT_ID = "0192f0c0-0000-7000-8000-0000000000ae";
const WEB_TOOL_ID = "0192f0c0-0000-7000-8000-0000000000c1";
const ARTIFACT_TOOL_ID = "0192f0c0-0000-7000-8000-0000000000c2";
const FS_READ_TOOL_ID = "0192f0c0-0000-7000-8000-0000000000c3";
const FS_WRITE_TOOL_ID = "0192f0c0-0000-7000-8000-0000000000c4";
const SHELL_TOOL_ID = "0192f0c0-0000-7000-8000-0000000000c5";

const SKILLS: SkillSummary[] = [
  { id: 7, name: "research-skill", trigger_keys: ["research-trigger"], version: 2, retired: false },
  { id: 3, name: "writing-skill", trigger_keys: ["writing-trigger"], version: 1, retired: false },
  { id: 8, name: "legacy-skill", trigger_keys: ["legacy-trigger"], version: 1, retired: true },
];

const TOOLS = [
  { id: WEB_TOOL_ID, key: "web.search", name: "Web search", description: "Search the web", risk: "low", timeout_ms: 30_000, enabled: true },
  { id: ARTIFACT_TOOL_ID, key: "artifact.create", name: "Create artifact", description: "Create an artifact", risk: "low", timeout_ms: 30_000, enabled: true },
  { id: FS_READ_TOOL_ID, key: "filesystem.read", name: "Read file", description: "Read a workspace file", risk: "medium", timeout_ms: 30_000, enabled: true },
  { id: FS_WRITE_TOOL_ID, key: "filesystem.write", name: "Write file", description: "Write a workspace file", risk: "high", timeout_ms: 30_000, enabled: true },
  { id: SHELL_TOOL_ID, key: "shell.exec", name: "Shell", description: "Run a shell command", risk: "critical", timeout_ms: 30_000, enabled: false },
];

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
    permissions: { allow: ["web.search"] },
    limits: { max_tokens: 1000 },
    status: "active",
    version: 2,
    created_at: "2026-12-08T09:00:00Z",
    updated_at: "2026-12-08T09:30:00Z",
    ...overrides,
  } as AgentFixture;
}

function makeSnapshot(version: number, name: string) {
  return {
    id: `0192f0c0-0000-7000-8000-${String(version).padStart(12, "0")}`,
    agent_id: AGENT_ID,
    version,
    snapshot: {
      name,
      description: "Finds opportunities",
      role: "researcher",
      instructions: version === 1 ? "First draft instructions." : "Research carefully and cite sources.",
      model_provider: "opencode",
      model_id: "small-model",
      skill_ids: [7],
      memory_scope: "project",
      permissions: {},
      limits: { max_tokens: 1000 },
      status: "active",
    },
    created_at: "2026-12-08T09:00:00Z",
  };
}

function makeTask(overrides: Record<string, unknown> = {}) {
  return {
    id: TASK_ID,
    project_id: null,
    agent_id: AGENT_ID,
    parent_task_id: null,
    objective: "Compare three opportunities",
    success_criteria: "A markdown report artifact exists",
    plan: null,
    status: "WAITING_APPROVAL",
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

function makeApproval(overrides: Record<string, unknown> = {}) {
  return {
    id: APPROVAL_ID,
    task_id: TASK_ID,
    execution_id: EXECUTION_ID,
    tool_call_id: TOOL_CALL_ID,
    agent_id: AGENT_ID,
    action: "filesystem.write",
    payload_hash: "hash-abc-123",
    payload: { path: "notes/report.txt", content: "exact contents" },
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

interface AgentHarness {
  creates: Array<Record<string, unknown>>;
  updates: Array<Record<string, unknown>>;
  toolPuts: Array<{ agentId: string; toolKeys: string[] }>;
  tasks: Array<Record<string, unknown>>;
  decisions: unknown[];
  cancels: unknown[];
  retries: unknown[];
  bumpServerAgent: (overrides: Record<string, unknown>) => void;
  setToolPutFailure: (failed: boolean) => void;
  setApprovalOmitted: (omitted: boolean) => void;
}

function installHandlers(
  opts: {
    agents?: ReturnType<typeof makeAgent>[];
    initialTools?: Record<string, string[]>;
    failToolPuts?: boolean;
    approvalOmitted?: boolean;
  } = {},
): AgentHarness {
  const state = {
    agents: opts.agents ?? [
      makeAgent(),
      makeAgent({ id: AGENT2_ID, name: "Paused Writer", role: "writer", skill_ids: [], status: "paused", version: 1, model_provider: null, model_id: null }),
    ],
    toolMap: new Map<string, string[]>([
      [AGENT_ID, ["web.search"]],
      ...(opts.initialTools ? Object.entries(opts.initialTools) : []),
    ]),
    creates: [] as Array<Record<string, unknown>>,
    updates: [] as Array<Record<string, unknown>>,
    toolPuts: [] as Array<{ agentId: string; toolKeys: string[] }>,
    tasks: [] as Array<Record<string, unknown>>,
    task: makeTask(),
    failToolPuts: opts.failToolPuts ?? false,
    approvalOmitted: opts.approvalOmitted ?? false,
    approval: makeApproval(),
    approvalStatus: "pending" as string,
    decisions: [] as unknown[],
    cancels: [] as unknown[],
    retries: [] as unknown[],
    events: [
      ev(1, "task.created", { task_id: TASK_ID, to: "CREATED" }),
      ev(2, "task.status_changed", { task_id: TASK_ID, from: "PLANNING", to: "RUNNING" }),
      ev(3, "approval.requested", { task_id: TASK_ID, execution_id: EXECUTION_ID, approval_id: APPROVAL_ID, action: "filesystem.write", target: "notes/report.txt", risk: "high", payload_hash: "hash-abc-123", expires_at: "2026-12-08T10:15:00Z" }),
      ev(4, "tool_call.completed", { task_id: TASK_ID, execution_id: EXECUTION_ID, tool_call_id: TOOL_CALL_ID, tool_key: "filesystem.write", result: { artifact_id: ARTIFACT_ID } }),
      ev(5, "artifact.created", { id: ARTIFACT_ID, name: "report.txt" }),
    ],
  };

  const findAgent = (id: string) => state.agents.find((a) => a.id === id);
  const assignments = (agentId: string) => ({
    items: (state.toolMap.get(agentId) ?? []).map((toolKey) => ({
      agent_id: agentId,
      tool_id: TOOLS.find((t) => t.key === toolKey)?.id ?? WEB_TOOL_ID,
      tool_key: toolKey,
      enabled: true,
      config: {},
    })),
    next_cursor: null,
  });

  server.use(
    http.get("/api/v1/agents", ({ request }) => {
      const url = new URL(request.url);
      const status = url.searchParams.get("status");
      const items = status ? state.agents.filter((a) => a.status === status) : state.agents;
      return HttpResponse.json({ items, next_cursor: null });
    }),
    http.post("/api/v1/agents", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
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
      state.agents = [created, ...state.agents];
      return HttpResponse.json(created, { status: 201 });
    }),
    http.get("/api/v1/agents/:id", ({ params }) => {
      const agent = findAgent(params.id as string);
      if (!agent) {
        return HttpResponse.json({ error: { code: "not_found", message: "agent not found" } }, { status: 404 });
      }
      return HttpResponse.json(agent);
    }),
    http.put("/api/v1/agents/:id", async ({ params, request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      state.updates.push(body);
      const current = findAgent(params.id as string);
      if (!current) {
        return HttpResponse.json({ error: { code: "not_found", message: "agent not found" } }, { status: 404 });
      }
      if (body.expected_version !== current.version) {
        return HttpResponse.json(
          {
            error: {
              code: "version_conflict",
              message: `version conflict: expected ${body.expected_version}, current version is ${current.version}`,
              details: { expected_version: body.expected_version, current_version: current.version },
            },
          },
          { status: 409 },
        );
      }
      const updated = {
        ...current,
        name: (body.name as string | undefined) ?? current.name,
        description: "description" in body ? (body.description as string | null) : current.description,
        role: "role" in body ? (body.role as string | null) : current.role,
        instructions: (body.instructions as string | undefined) ?? current.instructions,
        model_provider: "model_provider" in body ? (body.model_provider as string | null) : current.model_provider,
        model_id: "model_id" in body ? (body.model_id as string | null) : current.model_id,
        skill_ids: (body.skill_ids as number[]) ?? current.skill_ids,
        memory_scope: (body.memory_scope as string) ?? current.memory_scope,
        permissions: "permissions" in body ? body.permissions : current.permissions,
        limits: body.limits ?? current.limits,
        status: (body.status as string) ?? current.status,
        version: current.version + 1,
        updated_at: "2026-12-08T11:00:00Z",
      };
      state.agents = state.agents.map((a) => (a.id === current.id ? updated : a));
      return HttpResponse.json(updated);
    }),
    http.get("/api/v1/agents/:id/versions", () =>
      HttpResponse.json({
        items: [makeSnapshot(1, "Draft Analyst"), makeSnapshot(2, "Research Analyst")],
        next_cursor: null,
      }),
    ),
    http.get("/api/v1/agents/:id/tools", ({ params }) =>
      HttpResponse.json(assignments(params.id as string)),
    ),
    http.put("/api/v1/agents/:id/tools", async ({ params, request }) => {
      const body = (await request.json()) as { tool_keys?: string[] };
      const toolKeys = body.tool_keys ?? [];
      state.toolPuts.push({ agentId: params.id as string, toolKeys });
      if (state.failToolPuts) {
        return HttpResponse.json(
          { error: { code: "boom", message: "tools exploded" } },
          { status: 500 },
        );
      }
      state.toolMap.set(params.id as string, toolKeys);
      return HttpResponse.json(assignments(params.id as string));
    }),
    http.get("/api/v1/skills", () => HttpResponse.json({ items: SKILLS })),
    http.get("/api/v1/tools", () => HttpResponse.json({ items: TOOLS })),
    http.get("/api/v1/models", () =>
      HttpResponse.json({
        items: [
          { provider_id: "opencode", model_id: "small-model", name: "Small Model", tools: true, context_limit: 128_000, output_limit: 4096, enabled: true },
        ],
        providers: [
          { id: "opencode", name: "OpenCode", activation: "enabled", model_count: 1 },
        ],
      }),
    ),
    http.get("/api/v1/tasks", ({ request }) => {
      const url = new URL(request.url);
      const agentId = url.searchParams.get("agent_id");
      const status = url.searchParams.get("status");
      let items = [state.task];
      if (agentId) items = items.filter((t) => t.agent_id === agentId);
      if (status) items = items.filter((t) => t.status === status);
      return HttpResponse.json({ items, next_cursor: null });
    }),
    http.post("/api/v1/tasks", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      state.tasks.push(body);
      state.task = makeTask({
        agent_id: body.agent_id,
        objective: body.objective,
        success_criteria: body.success_criteria ?? {},
        status: "WAITING_APPROVAL",
      });
      state.approval = makeApproval({ task_id: TASK_ID, agent_id: body.agent_id as string });
      state.approvalStatus = "pending";
      return HttpResponse.json(state.task, { status: 202 });
    }),
    http.get(`/api/v1/tasks/${TASK_ID}`, () => HttpResponse.json(state.task)),
    http.post(`/api/v1/tasks/${TASK_ID}/cancel`, async ({ request }) => {
      state.cancels.push(await request.json().catch(() => null));
      state.task = makeTask({ ...state.task, status: "CANCELLED", version: 3 });
      return HttpResponse.json(state.task);
    }),
    http.post(`/api/v1/tasks/${TASK_ID}/retry`, async ({ request }) => {
      state.retries.push(await request.json().catch(() => null));
      state.task = makeTask({ ...state.task, status: "READY", version: 3, ended_at: null });
      return HttpResponse.json(state.task);
    }),
    http.get(`/api/v1/tasks/${TASK_ID}/events`, () =>
      HttpResponse.json({ items: state.events, next_cursor: null }),
    ),
    http.get(`/api/v1/tasks/${TASK_ID}/executions`, () =>
      HttpResponse.json({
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
      }),
    ),
    http.get(`/api/v1/executions/${EXECUTION_ID}/tool-calls`, () =>
      HttpResponse.json({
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
      }),
    ),
    http.get("/api/v1/approvals", ({ request }) => {
      if (state.approvalOmitted) {
        return HttpResponse.json({ items: [], next_cursor: null });
      }
      const url = new URL(request.url);
      const status = url.searchParams.get("status");
      const approval = { ...state.approval, status: state.approvalStatus };
      const items = status && status !== "all" && approval.status !== status ? [] : [approval];
      return HttpResponse.json({ items, next_cursor: null });
    }),
    http.post(`/api/v1/approvals/${APPROVAL_ID}/decision`, async ({ request }) => {
      const body = (await request.json()) as { decision: string; reason?: string };
      state.decisions.push(body);
      state.approvalStatus = body.decision === "approve_once" ? "approved" : "rejected";
      state.task = makeTask({ ...state.task, status: "RUNNING" });
      return HttpResponse.json({ ...state.approval, status: state.approvalStatus });
    }),
    http.get("/api/v1/artifacts", () =>
      HttpResponse.json({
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
      }),
    ),
    http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview`, () =>
      HttpResponse.text("hello from the artifact", { headers: { "content-type": "text/plain" } }),
    ),
  );

  return {
    creates: state.creates,
    updates: state.updates,
    toolPuts: state.toolPuts,
    tasks: state.tasks,
    decisions: state.decisions,
    cancels: state.cancels,
    retries: state.retries,
    bumpServerAgent: (overrides) => {
      state.agents = state.agents.map((a) =>
        a.id === AGENT_ID ? { ...a, ...overrides } : a,
      );
    },
    setToolPutFailure: (failed) => {
      state.failToolPuts = failed;
    },
    setApprovalOmitted: (omitted) => {
      state.approvalOmitted = omitted;
    },
  };
}

afterEach(() => {
  vi.restoreAllMocks();
});

describe("AgentListPage", () => {
  it("renders list fields with skill/tool counts and filters by status", async () => {
    const user = userEvent.setup();
    installHandlers();
    renderWithProviders(<AgentListPage />);

    const row = await screen.findByText("Research Analyst");
    expect(row).toBeVisible();
    // Role, model, status, version on the row.
    const rowEl = row.closest("tr") ?? row.parentElement;
    expect(rowEl?.textContent).toContain("researcher");
    expect(rowEl?.textContent).toContain("opencode/small-model");
    expect(rowEl?.textContent).toContain("active");
    expect(rowEl?.textContent).toContain("v2");
    // Skill count 1 (#7), tool count 1 (web.search assigned).
    expect(await screen.findByText("Paused Writer")).toBeVisible();
    await waitFor(() => {
      expect(rowEl?.textContent).toContain("1");
    });

    await user.selectOptions(screen.getByLabelText(/filter by status/i), "paused");
    expect(await screen.findByText("Paused Writer")).toBeVisible();
    await waitFor(() => {
      expect(screen.queryByText("Research Analyst")).toBeNull();
    });

    await user.selectOptions(screen.getByLabelText(/filter by status/i), "active");
    expect(await screen.findByText("Research Analyst")).toBeVisible();
    expect(screen.queryByText("Paused Writer")).toBeNull();
  });

  it("shows a loading state", async () => {
    installHandlers();
    server.use(
      http.get("/api/v1/agents", async () => {
        await delay(300);
        return HttpResponse.json({ items: [makeAgent()], next_cursor: null });
      }),
    );
    renderWithProviders(<AgentListPage />);
    expect(await screen.findByText(/loading agents/i)).toBeVisible();
    expect(await screen.findByText("Research Analyst")).toBeVisible();
  });

  it("shows an empty state", async () => {
    installHandlers({ agents: [] });
    renderWithProviders(<AgentListPage />);
    expect(await screen.findByText(/no agents yet/i)).toBeVisible();
  });

  it("shows an error with retry that recovers", async () => {
    const user = userEvent.setup();
    installHandlers();
    server.use(
      http.get("/api/v1/agents", () =>
        HttpResponse.json({ error: { code: "boom", message: "agents exploded" } }, { status: 500 }),
      ),
    );
    renderWithProviders(<AgentListPage />);
    expect(await screen.findByRole("alert")).toHaveTextContent(/agents exploded/i);
    server.use(
      http.get("/api/v1/agents", () =>
        HttpResponse.json({ items: [makeAgent()], next_cursor: null }),
      ),
    );
    await user.click(screen.getByRole("button", { name: /retry/i }));
    expect(await screen.findByText("Research Analyst")).toBeVisible();
  });
});

describe("SkillPicker", () => {
  it("disables retired skills and searches by id, name, trigger, and version", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    renderWithProviders(<SkillPicker skills={SKILLS} selectedIds={[]} onChange={onChange} />);

    const retired = screen.getByLabelText(/legacy-skill/);
    expect(retired).toBeDisabled();
    expect(screen.getByText(/retired/i)).toBeVisible();

    await user.type(screen.getByLabelText(/search skills/i), "writing-trigger");
    expect(screen.getByLabelText(/writing-skill/)).toBeVisible();
    expect(screen.queryByLabelText(/research-skill/)).toBeNull();

    await user.clear(screen.getByLabelText(/search skills/i));
    await user.type(screen.getByLabelText(/search skills/i), "#7");
    expect(screen.getByLabelText(/research-skill/)).toBeVisible();
    expect(screen.queryByLabelText(/writing-skill/)).toBeNull();

    await user.clear(screen.getByLabelText(/search skills/i));
    await user.click(screen.getByLabelText(/research-skill/));
    expect(onChange).toHaveBeenCalledWith([7]);
  });

  it("shows missing and retired selected refs as removable warnings", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    renderWithProviders(
      <SkillPicker skills={SKILLS} selectedIds={[999, 8]} onChange={onChange} />,
    );

    expect(screen.getByText(/skill #999 is missing/i)).toBeVisible();
    expect(screen.getByText(/skill #8 .*retired/i)).toBeVisible();

    await user.click(screen.getByRole("button", { name: /remove skill 999/i }));
    expect(onChange).toHaveBeenCalledWith([8]);
    await user.click(screen.getByRole("button", { name: /remove skill 8/i }));
    expect(onChange).toHaveBeenCalledWith([999]);
  });
});

describe("ToolPicker", () => {
  const catalog = TOOLS as never[];

  /** Controlled harness mirroring how AgentForm owns the toggle. */
  function ControlledToolPicker({
    selectedKeys,
    onChange,
    initialEnabled = false,
  }: {
    selectedKeys: string[];
    onChange: (keys: string[]) => void;
    initialEnabled?: boolean;
  }) {
    const [enabled, setEnabled] = useState(initialEnabled);
    return (
      <ToolPicker
        tools={catalog}
        selectedKeys={selectedKeys}
        onChange={onChange}
        highRiskEnabled={enabled}
        onHighRiskEnabledChange={setEnabled}
      />
    );
  }

  it("requires explicit enable for high/critical and never enables disabled tools", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    renderWithProviders(<ControlledToolPicker selectedKeys={[]} onChange={onChange} />);

    const write = screen.getByLabelText(/filesystem\.write/);
    expect(write).toBeDisabled();
    const shell = screen.getByLabelText(/shell\.exec/);
    expect(shell).toBeDisabled();

    await user.click(screen.getByLabelText(/explicitly enable high-risk/i));
    expect(screen.getByLabelText(/filesystem\.write/)).toBeEnabled();
    // Instance-disabled critical stays disabled even after explicit enable.
    expect(screen.getByLabelText(/shell\.exec/)).toBeDisabled();

    await user.click(screen.getByLabelText(/web\.search/));
    expect(onChange).toHaveBeenCalledWith(["web.search"]);
  });

  it("drops high-risk selection when explicit enable is turned off", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    renderWithProviders(
      <ControlledToolPicker
        selectedKeys={["filesystem.write"]}
        onChange={onChange}
        initialEnabled
      />,
    );
    expect(screen.getByLabelText(/filesystem\.write/)).toBeChecked();
    await user.click(screen.getByLabelText(/explicitly enable high-risk/i));
    expect(onChange).toHaveBeenCalledWith([]);
  });

  it("shows unknown selected tools as removable warnings", async () => {
    const user = userEvent.setup();
    const onChange = vi.fn();
    renderWithProviders(
      <ControlledToolPicker selectedKeys={["bogus.tool"]} onChange={onChange} />,
    );
    expect(screen.getByText(/unknown tool/i)).toBeVisible();
    expect(screen.getByText(/bogus\.tool/)).toBeVisible();
    await user.click(screen.getByRole("button", { name: /remove tool bogus\.tool/i }));
    expect(onChange).toHaveBeenCalledWith([]);
  });
});

describe("Agent create form", () => {
  it("sends skill_ids only (no skill text), tool keys, limits, and memory scope", async () => {
    const user = userEvent.setup();
    const h = installHandlers();
    function LocationProbe() {
      const location = useLocation();
      return <p>Path: {location.pathname}</p>;
    }
    renderWithProviders(
      <Routes>
        <Route path="/agents" element={<AgentListPage />} />
        <Route path="/agents/:agentId" element={<LocationProbe />} />
      </Routes>,
      { route: "/agents" },
    );

    await user.type(screen.getByLabelText(/^name$/i), "New Analyst");
    await user.type(screen.getByLabelText(/instructions/i), "Analyse things carefully.");
    expect(screen.getByTestId("instructions-counter")).toHaveTextContent(
      `${"Analyse things carefully.".length} characters`,
    );
    await user.click(await screen.findByLabelText(/research-skill/));
    await user.click(screen.getByLabelText(/web\.search/));
    await user.click(screen.getByLabelText(/artifact\.create/));
    await user.selectOptions(screen.getByLabelText(/memory scope/i), "required");
    await user.type(screen.getByLabelText(/max tokens/i), "5000");

    await user.click(screen.getByRole("button", { name: /create agent/i }));

    await waitFor(() => expect(h.creates).toHaveLength(1));
    const body = h.creates[0];
    expect(body.skill_ids).toEqual([7]);
    expect(body.memory_scope).toBe("required");
    expect(body.limits).toEqual({ max_tokens: 5000 });
    const serialized = JSON.stringify(body);
    expect(serialized).not.toContain("research-skill");
    expect(serialized).not.toContain("research-trigger");
    expect(serialized).not.toContain("SKILL-BODY");
    expect(body).not.toHaveProperty("skills");
    expect(body).not.toHaveProperty("skill");
    expect(body).not.toHaveProperty("skill_bodies");

    await waitFor(() =>
      expect(h.toolPuts).toEqual([
        { agentId: NEW_AGENT_ID, toolKeys: ["web.search", "artifact.create"] },
      ]),
    );
    // Lands on the created agent's detail route (server entity first).
    expect(await screen.findByText(`Path: /agents/${NEW_AGENT_ID}`)).toBeVisible();
  });

  it("surfaces the created agent when tool assignment fails (no duplicate on retry)", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ failToolPuts: true });
    renderWithProviders(
      <Routes>
        <Route path="/agents" element={<AgentListPage />} />
        <Route path="/agents/:agentId" element={<AgentDetailPage />} />
      </Routes>,
      { route: "/agents" },
    );

    await user.type(await screen.findByLabelText(/^name$/i), "Partial Analyst");
    await user.type(screen.getByLabelText(/instructions/i), "Analyse things.");
    await user.click(await screen.findByLabelText(/web\.search/));
    await user.click(screen.getByRole("button", { name: /create agent/i }));

    // The agent exists server-side: the detail page is reachable
    // (assignments fixable there) and no second create is possible
    // from a retained form.
    expect(
      await screen.findByRole("heading", { name: /partial analyst/i }),
    ).toBeVisible();
    expect(h.creates).toHaveLength(1);
    expect(h.toolPuts).toEqual([{ agentId: NEW_AGENT_ID, toolKeys: ["web.search"] }]);
  });

  it("shows model capabilities and context limit for the picked model", async () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    const user = userEvent.setup();
    installHandlers();
    renderWithProviders(<AgentListPage />);

    await user.click(await screen.findByRole("button", { name: /model: select model/i }));
    await user.click(screen.getByRole("button", { name: /small model/i }));
    const contextEl = await screen.findByText(/128k context/i);
    expect(contextEl).toBeVisible();

    // Regression: the capabilities line must not be a <p> wrapping the
    // Badge (<div>) — invalid nesting React warns about.
    const lineEl = contextEl.closest("div, p");
    expect(lineEl?.tagName).toBe("DIV");
    expect(lineEl?.closest("p")).toBeNull();
    const nestingWarnings = consoleError.mock.calls.filter((args) =>
      args.some(
        (arg) => typeof arg === "string" && arg.includes("cannot be a descendant of <p>"),
      ),
    );
    expect(nestingWarnings).toHaveLength(0);
  });
});

describe("AgentDetailPage", () => {
  it("shows version snapshots v1 and v2", async () => {
    installHandlers();
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    expect(await screen.findByText("Draft Analyst")).toBeVisible();
    const versions = await screen.findAllByTestId("agent-version");
    expect(versions).toHaveLength(2);
    expect(versions[0]).toHaveTextContent(/v1/);
    expect(versions[1]).toHaveTextContent(/v2/);
    expect(versions[0]).toHaveTextContent(/First draft instructions\./);
  });

  it("renders version rows without invalid p>div nesting (Badge renders a div)", async () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    installHandlers();
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    const versions = await screen.findAllByTestId("agent-version");
    expect(versions.length).toBeGreaterThan(0);
    for (const row of versions) {
      // No <p> may contain a <div> descendant (invalid HTML nesting;
      // React warns "<div> cannot be a descendant of <p>").
      expect(row.querySelectorAll("p div")).toHaveLength(0);
    }
    const nestingWarnings = consoleError.mock.calls.filter((args) =>
      args.some(
        (arg) => typeof arg === "string" && arg.includes("cannot be a descendant of <p>"),
      ),
    );
    expect(nestingWarnings).toHaveLength(0);
  });

  it("blocks save while a stored retired skill ref is present until removed", async () => {
    const user = userEvent.setup();
    installHandlers({
      agents: [makeAgent({ skill_ids: [8] })],
    });
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    expect(await screen.findByText(/skill #8 .*retired/i)).toBeVisible();
    expect(screen.getByRole("button", { name: /save changes/i })).toBeDisabled();

    await user.click(screen.getByRole("button", { name: /remove skill 8/i }));
    expect(screen.getByRole("button", { name: /save changes/i })).toBeEnabled();
  });

  it("blocks save while a stored missing skill ref is present until removed", async () => {
    const user = userEvent.setup();
    installHandlers({
      agents: [makeAgent({ skill_ids: [999, 7] })],
    });
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    expect(await screen.findByText(/skill #999 is missing/i)).toBeVisible();
    expect(screen.getByRole("button", { name: /save changes/i })).toBeDisabled();

    await user.click(screen.getByRole("button", { name: /remove skill 999/i }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: /save changes/i })).toBeEnabled(),
    );
  });

  it("blocks save while an unknown stored tool ref is present until removed", async () => {
    const user = userEvent.setup();
    installHandlers({ initialTools: { [AGENT_ID]: ["bogus.tool", "web.search"] } });
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    expect(await screen.findByText(/unknown tool.*bogus\.tool.*not in the registry/i)).toBeVisible();
    expect(screen.getByRole("button", { name: /save changes/i })).toBeDisabled();

    await user.click(screen.getByRole("button", { name: /remove tool bogus\.tool/i }));
    await waitFor(() =>
      expect(screen.getByRole("button", { name: /save changes/i })).toBeEnabled(),
    );
  });

  it("sends expected_version on edit and shows a 409 diff/reload prompt on stale save", async () => {
    const user = userEvent.setup();
    const h = installHandlers();
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    const nameInput = await screen.findByDisplayValue("Research Analyst");
    await user.clear(nameInput);
    await user.type(nameInput, "Renamed Analyst");
    await user.click(screen.getByRole("button", { name: /save changes/i }));

    await waitFor(() => expect(h.updates).toHaveLength(1));
    expect(h.updates[0].expected_version).toBe(2);
    expect(h.updates[0].name).toBe("Renamed Analyst");
    // Skill selection travels as ids only.
    expect(h.updates[0].skill_ids).toEqual([7]);
    expect(JSON.stringify(h.updates[0])).not.toContain("research-skill");

    // Another editor saves first: server is now v4 with a new name.
    h.bumpServerAgent({ version: 4, name: "Server Renamed", updated_at: "2026-12-08T12:00:00Z" });
    const nameInput2 = await screen.findByDisplayValue("Renamed Analyst");
    await user.clear(nameInput2);
    await user.type(nameInput2, "My Conflicting Name");
    await user.click(screen.getByRole("button", { name: /save changes/i }));

    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(/version conflict/i);
    expect(alert).toHaveTextContent(/name/i);

    await user.click(within(alert).getByRole("button", { name: /reload/i }));
    expect(await screen.findByDisplayValue("Server Renamed")).toBeVisible();
  });

  it("adopts the saved agent when tool assignment fails so retry uses the fresh version", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ failToolPuts: true });
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    const nameInput = await screen.findByDisplayValue("Research Analyst");
    await user.clear(nameInput);
    await user.type(nameInput, "Saved Once");
    await user.click(screen.getByRole("button", { name: /save changes/i }));

    // Config saved + version bumped server-side despite the tools
    // failure: the form adopts v3 instead of staying on the stale base.
    expect(await screen.findByDisplayValue("Saved Once")).toBeVisible();
    await waitFor(() => expect(h.updates).toHaveLength(1));
    expect(h.updates[0].expected_version).toBe(2);

    h.setToolPutFailure(false);
    const nameInput2 = await screen.findByDisplayValue("Saved Once");
    await user.clear(nameInput2);
    await user.type(nameInput2, "Saved Twice");
    await user.click(screen.getByRole("button", { name: /save changes/i }));

    expect(await screen.findByDisplayValue("Saved Twice")).toBeVisible();
    await waitFor(() => expect(h.updates).toHaveLength(2));
    expect(h.updates[1].expected_version).toBe(3);
    expect(screen.queryByText(/version conflict/i)).toBeNull();
  });

  it("renders permissions as a read-only summary without free-form JSON input", async () => {
    installHandlers();
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    const legend = await screen.findByText(/^permissions$/i);
    const fieldset = legend.closest("fieldset");
    expect(fieldset).not.toBeNull();
    expect(within(fieldset as HTMLElement).queryByRole("textbox")).toBeNull();
    expect(within(fieldset as HTMLElement).queryByRole("spinbutton")).toBeNull();
    expect(fieldset?.textContent).toMatch(/deny-by-default/i);
    expect(fieldset?.textContent).toMatch(/never.*always|approve.once/i);
    expect(screen.queryByText(/approve always/i)).toBeNull();
    expect(document.body.textContent).not.toContain("approve_always");
  });
});

describe("AgentTestRun", () => {
  it("creates a task, streams the timeline, shows inline approvals, and links artifacts", async () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    const user = userEvent.setup();
    const h = installHandlers();
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    await user.type(
      await screen.findByLabelText(/test run objective/i),
      "Compare three opportunities and file the report",
    );
    await user.type(
      screen.getByLabelText(/success criteria/i),
      "A markdown report artifact exists",
    );
    await user.click(screen.getByRole("button", { name: /start test run/i }));

    await waitFor(() => expect(h.tasks).toHaveLength(1));
    expect(h.tasks[0].agent_id).toBe(AGENT_ID);
    expect(h.tasks[0].objective).toBe("Compare three opportunities and file the report");
    expect(h.tasks[0].success_criteria).toContain("markdown report");

    // Server task status is authoritative.
    const statusBadge = await screen.findByTestId("test-run-status");
    expect(statusBadge).toHaveTextContent("WAITING_APPROVAL");
    // Regression: the status Badge (<div>) must not sit inside a <p>.
    expect(statusBadge.closest("p")).toBeNull();

    // Timeline streamed from the fetched log + live mapping.
    const entries = await screen.findAllByTestId("timeline-entry");
    const texts = entries.map((e) => e.textContent ?? "");
    expect(texts.some((t) => t.includes("filesystem.write"))).toBe(true);

    // Inline approval: approve once behind confirmation, no approve-always.
    const card = await screen.findByTestId("approval-card");
    expect(within(card).getByText(/filesystem\.write/)).toBeVisible();
    expect(screen.queryByText(/approve always/i)).toBeNull();
    await user.click(within(card).getByRole("button", { name: /approve once/i }));
    expect(h.decisions).toHaveLength(0);
    await user.click(within(card).getByRole("button", { name: /confirm approve/i }));
    await waitFor(() => expect(h.decisions).toEqual([{ decision: "approve_once" }]));
    await waitFor(() =>
      expect(screen.getByTestId("test-run-status")).toHaveTextContent("RUNNING"),
    );

    // Artifact linked from the run.
    expect(await screen.findByTestId("test-run-artifact")).toHaveTextContent("report.txt");

    const nestingWarnings = consoleError.mock.calls.filter((args) =>
      args.some(
        (arg) => typeof arg === "string" && arg.includes("cannot be a descendant of <p>"),
      ),
    );
    expect(nestingWarnings).toHaveLength(0);
  });

  it("streams a newly pending approval over SSE while the stream is open (polling disabled)", async () => {
    const user = userEvent.setup();
    const h = installHandlers({ approvalOmitted: true });
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    await user.type(await screen.findByLabelText(/test run objective/i), "Do a thing");
    await user.click(screen.getByRole("button", { name: /start test run/i }));
    expect(await screen.findByTestId("test-run-status")).toHaveTextContent("WAITING_APPROVAL");
    expect(screen.queryByTestId("approval-card")).toBeNull();

    // Open the stream: polling turns off (pollInterval=false), so only
    // live invalidation can surface the next state change.
    await act(async () => {
      MockEventSource.instances.at(-1)?.open();
    });

    // The approval appears server-side mid-run; the SSE event must
    // invalidate the queries and render the card inline.
    h.setApprovalOmitted(false);
    await act(async () => {
      emitTestEvent({
        id: "0192f0c0-0000-7000-8000-000000000090",
        seq: 90,
        type: "approval.requested",
        occurred_at: "2026-12-08T10:01:00Z",
        aggregate: { type: "task", id: TASK_ID },
        data: {
          task_id: TASK_ID,
          execution_id: EXECUTION_ID,
          approval_id: APPROVAL_ID,
          action: "filesystem.write",
          target: "notes/report.txt",
          risk: "high",
          payload_hash: "hash-abc-123",
          expires_at: "2026-12-08T10:15:00Z",
        },
      });
    });

    const card = await screen.findByTestId("approval-card");
    expect(within(card).getByText(/filesystem\.write/)).toBeVisible();
  });

  it("rejects an inline approval with a reason (approve_once is the only approval)", async () => {
    const user = userEvent.setup();
    const h = installHandlers();
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    await user.type(await screen.findByLabelText(/test run objective/i), "Do a thing");
    await user.click(screen.getByRole("button", { name: /start test run/i }));
    expect(await screen.findByTestId("test-run-status")).toHaveTextContent("WAITING_APPROVAL");

    const card = await screen.findByTestId("approval-card");
    await user.type(within(card).getByLabelText(/reason/i), "Too risky");
    await user.click(within(card).getByRole("button", { name: /^reject$/i }));
    expect(h.decisions).toHaveLength(0);
    await user.click(within(card).getByRole("button", { name: /confirm reject/i }));
    await waitFor(() =>
      expect(h.decisions).toEqual([{ decision: "reject", reason: "Too risky" }]),
    );
    await waitFor(() =>
      expect(screen.getByTestId("test-run-status")).toHaveTextContent("RUNNING"),
    );
    // After the server records the rejection, the pending card leaves
    // the inline list (server status authoritative, not optimistic).
    await waitFor(() => expect(screen.queryByTestId("approval-card")).toBeNull());
  });

  it("cancels the test-run task and reflects the server status", async () => {
    const user = userEvent.setup();
    const h = installHandlers();
    renderWithProviders(<AgentDetailPage agentId={AGENT_ID} />);

    await user.type(await screen.findByLabelText(/test run objective/i), "Do a thing");
    await user.click(screen.getByRole("button", { name: /start test run/i }));
    expect(await screen.findByTestId("test-run-status")).toHaveTextContent("WAITING_APPROVAL");

    await user.click(screen.getByRole("button", { name: /cancel test run/i }));
    await waitFor(() => expect(h.cancels).toEqual([{}]));
    await waitFor(() =>
      expect(screen.getByTestId("test-run-status")).toHaveTextContent("CANCELLED"),
    );
    expect(screen.queryByRole("button", { name: /cancel test run/i })).toBeNull();
  });
});
