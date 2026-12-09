import { expect, test, type Page } from "@playwright/test";

// AUT-05 schedules/history/workflows against the real Rust API +
// Postgres (started by the Playwright webServer config, pointed at a
// scratch database for verification runs): create a daily schedule
// and see its next run, invalid-cron field error, enable toggle,
// run-now (task created, next run unchanged), run history linking to
// the task, execution history, and a workflow run's step statuses.

const AUTH = { Authorization: "Bearer test-token" };

async function seedAgent(page: Page, name: string): Promise<string> {
  const response = await page.request.post("/api/v1/agents", {
    headers: AUTH,
    data: { name, instructions: "Produce the requested report.", skill_ids: [] },
  });
  expect(response.status(), await response.text()).toBe(201);
  const agent = (await response.json()) as { id: string };
  return agent.id;
}

test("schedule lifecycle: create daily, toggle, run now, runs link to task", async ({
  page,
}) => {
  test.setTimeout(120_000);
  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  const stamp = Date.now();
  const agentName = `Schedule Agent ${stamp}`;
  const agentId = await seedAgent(page, agentName);
  const scheduleName = `Daily digest ${stamp}`;

  await page.goto("/schedules");
  await expect(page.getByRole("heading", { name: "Schedules" })).toBeVisible();

  // Invalid cron shows a field error and creates nothing.
  await page.getByRole("button", { name: "Create schedule", exact: true }).click();
  await page.getByLabel("Name").fill(scheduleName);
  await page.getByLabel("Agent").selectOption(agentId);
  await page.getByLabel("Objective").fill("Summarize the inbox");
  const cronInput = page.getByLabel("Cron expression");
  await cronInput.fill("61 * * * *");
  await expect(page.getByText(/minute value 61/i)).toBeVisible();
  await page.getByRole("button", { name: "Create schedule" }).click();
  await expect(page.getByTestId("schedule-row").filter({ hasText: scheduleName })).toHaveCount(0);

  // Preset daily 09:00, then submit for real.
  await page.getByRole("button", { name: "Daily at 09:00", exact: true }).click();
  await expect(cronInput).toHaveValue("0 9 * * *");
  await page.getByRole("button", { name: "Create schedule" }).click();

  const row = page.getByTestId("schedule-row").filter({ hasText: scheduleName });
  await expect(row).toBeVisible();
  await expect(row.getByText("Daily at 09:00")).toBeVisible();
  await expect(row.getByText(agentName)).toBeVisible();
  // Next run carries the UTC tooltip.
  const nextRunTitle = await row.locator("time[title^='UTC']").first().getAttribute("title");
  expect(nextRunTitle).toMatch(/^UTC \d{4}-\d{2}-\d{2}T09:00:00/);

  // Toggle disable updates the row (and clears the next run server-side).
  await row.getByRole("button", { name: /disable schedule/i }).click();
  await expect(row.getByText("Disabled", { exact: true })).toBeVisible();
  await row.getByRole("button", { name: /enable schedule/i }).click();
  await expect(row.getByText("Enabled", { exact: true })).toBeVisible();
  const nextAfterToggle = await row.locator("time[title^='UTC']").first().getAttribute("title");
  expect(nextAfterToggle).toBe(nextRunTitle);

  // Run now: a pending run appears in the runs panel, linked to its task.
  await row.getByRole("button", { name: /run now/i }).click();
  await row.getByRole("button", { name: "Runs", exact: true }).click();
  const runsPanel = page.getByTestId("schedule-run-row");
  await expect(runsPanel.first()).toBeVisible();
  await expect(runsPanel.first().getByText("pending")).toBeVisible();
  const taskLink = runsPanel.first().getByRole("link", { name: /view task/i });
  await expect(taskLink).toHaveAttribute("href", /\/executions\/[0-9a-f-]+/);

  // next_run_at still unchanged after the manual run.
  const nextAfterRun = await row.locator("time[title^='UTC']").first().getAttribute("title");
  expect(nextAfterRun).toBe(nextRunTitle);

  // The created task shows up in execution history.
  await page.goto("/history");
  await expect(page.getByTestId("history-row").filter({ hasText: "Summarize the inbox" })).toBeVisible();
  await page.getByLabel("Status").selectOption("CREATED");
  await expect(
    page.getByTestId("history-row").filter({ hasText: "Summarize the inbox" }),
  ).toBeVisible();
});

test("workflow run shows step statuses", async ({ page }) => {
  test.setTimeout(120_000);
  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  await seedAgent(page, `Workflow Agent ${Date.now()}`);
  const created = await page.request.post("/api/v1/workflows", {
    headers: AUTH,
    data: {
      name: `Notify flow ${Date.now()}`,
      definition: {
        version: 1,
        steps: [{ id: "notice", type: "notify", message: "hello" }],
      },
    },
  });
  expect(created.status(), await created.text()).toBe(201);

  await page.goto("/workflows");
  const row = page.getByTestId("workflow-row").first();
  await expect(row).toBeVisible();
  await row.getByRole("button", { name: /^run /i }).click();
  await page.getByRole("link", { name: /view run/i }).first().click();

  await expect(page.getByTestId("workflow-step-row").filter({ hasText: "notice" })).toBeVisible();
  await expect(page.getByText(/"completed": \[/)).toBeVisible();
});
