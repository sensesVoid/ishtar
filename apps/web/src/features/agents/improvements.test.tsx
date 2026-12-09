import { describe, expect, it } from "vitest";
import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { EvalResults } from "@/features/agents/EvalResults";
import { ImprovementPanel } from "@/features/agents/ImprovementPanel";
import type { Task } from "@/features/executions/types";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const IMP_ID = "0192f0c0-0000-7000-8000-0000000000d1";
const TASK_ID = "0192f0c0-0000-7000-8000-0000000000aa";

const FAILED_TASK: Task = {
  id: TASK_ID,
  project_id: null,
  agent_id: AGENT_ID,
  parent_task_id: null,
  objective: "Write the report with citations",
  success_criteria: {},
  plan: null,
  status: "FAILED",
  priority: 0,
  budget: {},
  usage: {},
  version: 2,
  idempotency_key: null,
  created_at: "2026-12-08T10:00:00Z",
  started_at: null,
  ended_at: null,
  error: { message: "boom" },
};

const CLEAN_TASK: Task = {
  ...FAILED_TASK,
  id: "0192f0c0-0000-7000-8000-0000000000ab",
  objective: "Clean successful objective",
  status: "COMPLETED",
  error: null,
};

const EVAL_REPORT = {
  summary: {
    cases: 2,
    pass_rate: 0.5,
    base_pass_rate: 0,
    average_tool_calls: 0,
    tokens: null,
    latency_ms: 12.5,
    cost: null,
  },
  per_case: [
    {
      id: "0192f0c0-0000-7000-8000-0000000000e1",
      name: "Cite sources",
      passed: true,
      base_passed: false,
      proposed_passed: true,
      output: "PROPOSED-OK report",
      base_output: "plain base output",
      proposed_output: "PROPOSED-OK report",
      tool_calls: 0,
      tokens: null,
      latency_ms: 10,
      cost: null,
      error: null,
      base_error: null,
      proposed_error: null,
      reason: "ok",
    },
  ],
  dry_run: true,
  side_effects: false,
  permissions: { sentinel: "evil-permissions-sentinel" },
};

function makeImprovement(
  overrides: Record<string, unknown> = {},
): Record<string, unknown> {
  return {
    id: IMP_ID,
    agent_id: AGENT_ID,
    base_version: 2,
    status: "proposed",
    proposal: {
      instructions: "Second version instructions.",
      skill_ids: [3],
      tools: ["web.search"],
      limits: { max_tool_calls: 10 },
      notes: "Tighten citations.",
      // Hostile extras the panel must never render.
      permissions: { allow: ["shell.exec"] },
      _execution_token: "tok-secret-999",
    },
    rationale: "Recent failures lacked citations.",
    eval: null,
    created_at: "2026-12-08T10:00:00Z",
    decided_at: null,
    decided_by: null,
    diff: {
      patch: {
        instructions: "Second version instructions.",
        skill_ids: [3],
        tools: ["web.search"],
        limits: { max_tool_calls: 10 },
      },
      summary: ["instructions: changed", "skill_ids: [7] -> [3]"],
      changed_fields: ["instructions", "skill_ids"],
    },
    ...overrides,
  };
}

interface Harness {
  proposes: Array<Record<string, unknown>>;
  decisions: unknown[];
  rollbacks: unknown[];
  publishes: () => number;
  evaluates: () => number;
  setProposeFailure: (failed: boolean) => void;
  setItems: (items: Array<Record<string, unknown>>) => void;
}

function installHandlers(initial: Array<Record<string, unknown>>): Harness {
  const state = {
    items: [...initial],
    proposes: [] as Array<Record<string, unknown>>,
    decisions: [] as unknown[],
    rollbacks: [] as unknown[],
    publishCount: 0,
    evaluateCount: 0,
    proposeFailure: false,
  };

  server.use(
    http.get("/api/v1/agents/:id/improvements", () =>
      HttpResponse.json({ items: state.items, next_cursor: null }),
    ),
    http.get("/api/v1/eval-cases", () =>
      HttpResponse.json({
        items: [
          {
            id: "0192f0c0-0000-7000-8000-0000000000e1",
            name: "Cite sources",
            agent_id: AGENT_ID,
            objective: "Cite sources",
            success_criteria: { contains: "PROPOSED-OK" },
            fixture: {},
            enabled: true,
          },
        ],
        next_cursor: null,
      }),
    ),
    http.post("/api/v1/agents/:id/improvements", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      state.proposes.push(body);
      if (state.proposeFailure) {
        return HttpResponse.json(
          {
            error: {
              code: "validation_error",
              message: "invalid model output: bad json",
              details: { field: "model_output", output: "got {oops" },
            },
          },
          { status: 422 },
        );
      }
      const created = makeImprovement({
        status: "proposed",
        eval: null,
      });
      state.items = [created, ...state.items];
      return HttpResponse.json(created, { status: 201 });
    }),
    http.post("/api/v1/improvements/:id/evaluate", ({ params }) => {
      state.evaluateCount += 1;
      state.items = state.items.map((item) =>
        item.id === params.id
          ? { ...item, status: "proposed", eval: EVAL_REPORT }
          : item,
      );
      return HttpResponse.json(
        state.items.find((item) => item.id === params.id) ?? makeImprovement(),
      );
    }),
    http.post("/api/v1/improvements/:id/decision", async ({ params, request }) => {
      const body = (await request.json()) as { decision: string; reason?: string };
      state.decisions.push(body);
      const status = body.decision === "approve" ? "approved" : "rejected";
      state.items = state.items.map((item) =>
        item.id === params.id ? { ...item, status } : item,
      );
      return HttpResponse.json(
        state.items.find((item) => item.id === params.id) ?? makeImprovement(),
      );
    }),
    http.post("/api/v1/improvements/:id/publish", ({ params }) => {
      state.publishCount += 1;
      state.items = state.items.map((item) =>
        item.id === params.id ? { ...item, status: "published" } : item,
      );
      return HttpResponse.json(
        state.items.find((item) => item.id === params.id) ?? makeImprovement(),
      );
    }),
    http.post(
      "/api/v1/agents/:id/improvements/rollback",
      async ({ request }) => {
        state.rollbacks.push(await request.json());
        return HttpResponse.json({
          id: AGENT_ID,
          name: "Research Analyst",
          description: null,
          role: null,
          instructions: "Second version instructions.",
          model_provider: null,
          model_id: null,
          skill_ids: [3],
          memory_scope: "project",
          permissions: {},
          limits: {},
          status: "active",
          version: 3,
          created_at: "2026-12-08T09:00:00Z",
          updated_at: "2026-12-08T11:00:00Z",
        });
      },
    ),
  );

  return {
    proposes: state.proposes,
    decisions: state.decisions,
    rollbacks: state.rollbacks,
    publishes: () => state.publishCount,
    evaluates: () => state.evaluateCount,
    setProposeFailure: (failed) => {
      state.proposeFailure = failed;
    },
    setItems: (items) => {
      state.items = items;
    },
  };
}

describe("ImprovementPanel", () => {
  it("renders the proposed diff without permissions or tokens and gates approve on eval", async () => {
    installHandlers([makeImprovement()]);
    renderWithProviders(
      <ImprovementPanel agentId={AGENT_ID} currentVersion={2} recentTasks={[FAILED_TASK]} />,
    );

    const item = await screen.findByTestId("improvement-item");
    expect(within(item).getByText("Recent failures lacked citations.")).toBeVisible();
    expect(within(item).getByText(/instructions: changed/i)).toBeVisible();
    expect(within(item).getByText(/Second version instructions\./)).toBeVisible();
    expect(within(item).getByText(/Tighten citations\./)).toBeVisible();
    // Hostile extras are never rendered.
    expect(item.textContent).not.toContain("shell.exec");
    expect(item.textContent).not.toContain("tok-secret-999");
    expect(document.body.textContent).not.toContain("approve_always");

    expect(screen.getByText(/current version v2/i)).toBeVisible();
    expect(screen.getByText(/1 enabled eval case/i)).toBeVisible();
    // Approve stays disabled until an evaluation exists.
    expect(within(item).getByRole("button", { name: /^approve$/i })).toBeDisabled();
    expect(within(item).queryByRole("button", { name: /^publish$/i })).toBeNull();
  });

  it("proposes with the selected failed task ids and the current base version", async () => {
    const user = userEvent.setup();
    const h = installHandlers([]);
    renderWithProviders(
      <ImprovementPanel
        agentId={AGENT_ID}
        currentVersion={2}
        recentTasks={[FAILED_TASK, CLEAN_TASK]}
      />,
    );

    // Only failed/weak tasks are selectable.
    const checkbox = await screen.findByLabelText(/Write the report with citations/);
    expect(screen.queryByLabelText(/Clean successful objective/)).toBeNull();
    await user.click(checkbox);
    await user.click(screen.getByRole("button", { name: /propose improvement/i }));

    await waitFor(() => expect(h.proposes).toHaveLength(1));
    expect(h.proposes[0]).toEqual({ base_version: 2, task_ids: [TASK_ID] });
    expect(await screen.findByTestId("improvement-item")).toBeVisible();
  });

  it("shows invalid model output errors from generation", async () => {
    const user = userEvent.setup();
    const h = installHandlers([]);
    h.setProposeFailure(true);
    renderWithProviders(
      <ImprovementPanel agentId={AGENT_ID} currentVersion={2} recentTasks={[FAILED_TASK]} />,
    );

    await user.click(await screen.findByRole("button", { name: /propose improvement/i }));
    const alert = await screen.findByRole("alert");
    expect(alert).toHaveTextContent(/invalid model output/i);
    expect(alert).toHaveTextContent(/got \{oops/);
    expect(screen.queryByTestId("improvement-item")).toBeNull();
  });

  it("evaluates, approves, publishes, and then locks the proposal immutable", async () => {
    const user = userEvent.setup();
    const h = installHandlers([makeImprovement()]);
    renderWithProviders(
      <ImprovementPanel agentId={AGENT_ID} currentVersion={2} recentTasks={[]} />,
    );

    const item = await screen.findByTestId("improvement-item");
    await user.click(within(item).getByRole("button", { name: /^evaluate$/i }));
    await waitFor(() => expect(h.evaluates()).toBe(1));

    // EvalResults renders base vs proposed per case.
    expect(await within(item).findByTestId("eval-pass-rate")).toHaveTextContent("50%");
    expect(within(item).getByTestId("eval-base-pass-rate")).toHaveTextContent("0%");
    const caseRow = within(item).getByTestId("eval-case");
    expect(caseRow).toHaveTextContent(/Base: failed/);
    expect(caseRow).toHaveTextContent(/Proposed: passed/);
    expect(caseRow).toHaveTextContent(/PROPOSED-OK report/);
    expect(item.textContent).not.toContain("evil-permissions-sentinel");

    await user.click(within(item).getByRole("button", { name: /^approve$/i }));
    await waitFor(() => expect(h.decisions).toEqual([{ decision: "approve" }]));

    const publishButton = await within(item).findByRole("button", { name: /^publish$/i });
    await user.click(publishButton);
    await waitFor(() => expect(h.publishes()).toBe(1));
    expect(await within(item).findByText(/Published — immutable/)).toBeVisible();
    expect(within(item).queryByRole("button", { name: /^publish$/i })).toBeNull();
    expect(within(item).queryByRole("button", { name: /^evaluate$/i })).toBeNull();
  });

  it("rejects with a reason", async () => {
    const user = userEvent.setup();
    const h = installHandlers([makeImprovement({ eval: EVAL_REPORT })]);
    renderWithProviders(
      <ImprovementPanel agentId={AGENT_ID} currentVersion={2} recentTasks={[]} />,
    );

    const item = await screen.findByTestId("improvement-item");
    await user.type(within(item).getByLabelText(/decision reason/i), "Too risky");
    await user.click(within(item).getByRole("button", { name: /^reject$/i }));
    await waitFor(() =>
      expect(h.decisions).toEqual([{ decision: "reject", reason: "Too risky" }]),
    );
    expect(await within(item).findByText(/^Rejected$/)).toBeVisible();
  });

  it("rolls back to a prior version with the current version as expected_version", async () => {
    const user = userEvent.setup();
    const h = installHandlers([]);
    renderWithProviders(
      <ImprovementPanel
        agentId={AGENT_ID}
        currentVersion={2}
        recentTasks={[]}
        versions={[1, 2]}
      />,
    );

    await user.selectOptions(screen.getByLabelText(/rollback version/i), "1");
    await user.click(screen.getByRole("button", { name: /^roll back$/i }));
    await waitFor(() => expect(h.rollbacks).toEqual([{ version: 1, expected_version: 2 }]));
  });
});

describe("EvalResults", () => {
  it("renders summary metrics with null tokens/cost as dashes", async () => {
    renderWithProviders(<EvalResults report={EVAL_REPORT} />);
    expect(await screen.findByTestId("eval-pass-rate")).toHaveTextContent("50%");
    expect(screen.getByTestId("eval-base-pass-rate")).toHaveTextContent("0%");
    const results = screen.getByTestId("eval-results");
    expect(results).toHaveTextContent(/Dry-run only/);
    expect(results).toHaveTextContent(/Tokens\s*—/);
    expect(results).toHaveTextContent(/Cost\s*—/);
    expect(results).toHaveTextContent(/13 ms/);
    expect(results.textContent).not.toContain("evil-permissions-sentinel");
    expect(screen.queryByText(/approve always/i)).toBeNull();
  });

  it("renders an empty state for a missing report", async () => {
    renderWithProviders(<EvalResults report={null} />);
    expect(await screen.findByText(/no evaluation results yet/i)).toBeVisible();
  });
});
