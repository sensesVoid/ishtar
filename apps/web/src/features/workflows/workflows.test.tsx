import { describe, expect, it } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { WorkflowRunPage } from "@/features/workflows/WorkflowRunPage";
import { WorkflowsPage } from "@/features/workflows/WorkflowsPage";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const WORKFLOW_ID = "0192f0c0-0000-7000-8000-0000000000e1";
const RUN_ID = "0192f0c0-0000-7000-8000-0000000000e2";

function makeWorkflow() {
  return {
    id: WORKFLOW_ID,
    project_id: null,
    name: "Publish flow",
    description: "Research then notify",
    definition: {
      version: 1,
      steps: [
        { id: "research", type: "agent" },
        { id: "notify", type: "notify", depends_on: ["research"] },
      ],
    },
    version: 3,
    status: "active",
    created_at: "2026-12-01T08:00:00Z",
    updated_at: "2026-12-08T08:00:00Z",
  };
}

function makeRunDetail() {
  return {
    id: RUN_ID,
    workflow_id: WORKFLOW_ID,
    task_id: "0192f0c0-0000-7000-8000-0000000000e3",
    status: "running",
    checkpoint: {
      completed: ["research"],
      outputs: { research: { task_id: "t-1" } },
      waiting: {},
    },
    started_at: "2026-12-09T10:00:00Z",
    ended_at: null,
    error: null,
    steps: [
      { id: "research", type: "agent", status: "completed", depends_on: [], output: { task_id: "t-1" } },
      { id: "notify", type: "notify", status: "pending", depends_on: ["research"], output: null },
    ],
  };
}

describe("WorkflowsPage (AUT-05)", () => {
  it("lists workflows and the run button creates a run with a detail link", async () => {
    const user = userEvent.setup();
    let runPosts = 0;
    server.use(
      http.get("/api/v1/workflows", () =>
        HttpResponse.json({ items: [makeWorkflow()], next_cursor: null }),
      ),
      http.post(`/api/v1/workflows/${WORKFLOW_ID}/run`, () => {
        runPosts += 1;
        return HttpResponse.json(
          { ...makeRunDetail(), steps: undefined },
          { status: 202 },
        );
      }),
    );

    renderWithProviders(<WorkflowsPage />);

    expect(await screen.findByText("Publish flow")).toBeVisible();
    await user.click(screen.getByRole("button", { name: /run publish flow/i }));
    await waitFor(() => expect(runPosts).toBe(1));

    const link = await screen.findByRole("link", { name: /view run/i });
    expect(link).toHaveAttribute(
      "href",
      `/workflows/${WORKFLOW_ID}/runs/${RUN_ID}`,
    );
  });
});

describe("WorkflowRunPage (AUT-05)", () => {
  it("shows step statuses and the checkpoint", async () => {
    server.use(
      http.get(`/api/v1/workflows/${WORKFLOW_ID}/runs/${RUN_ID}`, () =>
        HttpResponse.json(makeRunDetail()),
      ),
    );

    renderWithProviders(
      <WorkflowRunPage workflowId={WORKFLOW_ID} runId={RUN_ID} />,
    );

    expect((await screen.findAllByText("research")).length).toBeGreaterThan(0);
    expect(screen.getAllByText("notify").length).toBeGreaterThan(0);
    expect(screen.getAllByText(/completed/i).length).toBeGreaterThan(0);
    expect(screen.getByText(/pending/i)).toBeVisible();
    // Checkpoint completed steps are rendered for inspection.
    expect(screen.getByText(/"completed"/)).toBeVisible();
  });
});
