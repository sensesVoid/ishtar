import { describe, expect, it } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { HistoryPage } from "@/features/executions/HistoryPage";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000b1";
const TASK_1 = "0192f0c0-0000-7000-8000-0000000000c1";
const TASK_2 = "0192f0c0-0000-7000-8000-0000000000c2";

function makeTask(id: string, objective: string, status = "COMPLETED") {
  return {
    id,
    project_id: PROJECT_ID,
    agent_id: AGENT_ID,
    parent_task_id: null,
    objective,
    success_criteria: {},
    plan: null,
    status,
    priority: 0,
    budget: {},
    usage: {},
    version: 2,
    idempotency_key: null,
    created_at: "2026-12-09T10:00:00Z",
    started_at: "2026-12-09T10:00:05Z",
    ended_at: "2026-12-09T10:01:05Z",
    error: null,
  };
}

describe("HistoryPage (AUT-05)", () => {
  it("filters by status and paginates with the cursor, linking to task detail", async () => {
    const user = userEvent.setup();
    const seen: string[] = [];
    server.use(
      http.get("/api/v1/agents", () =>
        HttpResponse.json({
          items: [{ id: AGENT_ID, name: "Reporter", model_provider: null, model_id: null }],
          next_cursor: null,
        }),
      ),
      http.get("/api/v1/projects", () =>
        HttpResponse.json({
          items: [
            {
              id: PROJECT_ID,
              name: "Atlas",
              description: null,
              instructions: "",
              status: "active",
              created_at: "2026-12-01T08:00:00Z",
              updated_at: "2026-12-01T08:00:00Z",
              archived_at: null,
            },
          ],
        }),
      ),
      http.get("/api/v1/history", ({ request }) => {
        const url = new URL(request.url);
        seen.push(url.search);
        if (url.searchParams.get("status") === "FAILED") {
          return HttpResponse.json({ items: [], next_cursor: null });
        }
        if (url.searchParams.get("cursor")) {
          return HttpResponse.json({
            items: [makeTask(TASK_2, "Second mission", "FAILED")],
            next_cursor: null,
          });
        }
        return HttpResponse.json({
          items: [makeTask(TASK_1, "First mission")],
          next_cursor: "2026-12-09T10:00:00Z|0192f0c0-0000-7000-8000-0000000000c1",
        });
      }),
    );

    renderWithProviders(<HistoryPage />);

    const link = await screen.findByRole("link", { name: /first mission/i });
    expect(link).toHaveAttribute("href", `/executions/${TASK_1}`);
    expect(screen.getAllByText("Reporter").length).toBeGreaterThan(0);
    expect(screen.getAllByText("Atlas").length).toBeGreaterThan(0);

    await user.click(screen.getByRole("button", { name: /next page/i }));
    expect(await screen.findByText("Second mission")).toBeVisible();
    await waitFor(() =>
      expect(seen.some((s) => s.includes("cursor="))).toBe(true),
    );

    await user.click(screen.getByRole("button", { name: /previous page/i }));
    expect(await screen.findByText("First mission")).toBeVisible();

    await user.selectOptions(screen.getByLabelText(/^Status$/), "FAILED");
    await waitFor(() =>
      expect(seen.some((s) => s.includes("status=FAILED"))).toBe(true),
    );
    expect(await screen.findByText(/no executions/i)).toBeVisible();
  });
});
