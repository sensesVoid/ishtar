import { expect, test } from "@playwright/test";

// GUI-06 acceptance flow against the real API + Postgres with the fake
// OpenCode gateway (e2e/fake-opencode.mjs): request a dashboard in
// Generative UI mode → the server composes the registry prompt, streams
// OpenUI Lang back, validates it, and persists an `openui` part →
// filter/refresh/export actions run through the validated gateway →
// reload replays the stored interface with NO new model call → a
// malformed response is rejected server-side and replays as the error
// fallback with its source.

const INVALID_SOURCE = ['root = Stack([x], "md")', 'x = Widget("hi")'].join("\n");

async function promptCount(page: import("@playwright/test").Page): Promise<number> {
  const response = await page.request.get("http://127.0.0.1:4099/debug/prompt-count");
  const body = (await response.json()) as { total: number };
  return body.total;
}

test("generative UI: dashboard request, actions, replay without a model call, malformed rejection", async ({
  page,
}) => {
  test.setTimeout(180_000);

  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  await page.getByRole("link", { name: "Chat" }).click();
  await expect(page.getByText("No session selected")).toBeVisible();

  // Real session against the fake gateway (same flow as chat.spec.ts).
  await page.getByRole("button", { name: "New session" }).click();
  await expect(page.getByTestId("new-session-dialog")).toBeVisible();
  await page.getByLabel("Title").fill("E2E generative");
  await page.getByRole("button", { name: /Session model:/ }).click();
  await page.getByRole("button", { name: /Fake Fast/ }).click();
  await page.getByRole("button", { name: "Create session" }).click();
  await expect(page.getByRole("heading", { name: "E2E generative" })).toBeVisible({
    timeout: 15_000,
  });

  // Generative UI mode → real backend generation (no intercepted reads).
  await page.getByTestId("output-mode-openui").click();
  await page.getByRole("textbox", { name: "Message" }).fill(
    "Build a dashboard comparing my artifacts by type and size.",
  );
  await page.getByRole("button", { name: "Send message" }).click();

  const generated = page.getByTestId("generative-message").last();
  await expect(page.getByTestId("openui-part")).toBeVisible({ timeout: 20_000 });
  await expect(generated.getByText("Project overview", { exact: true })).toBeVisible();
  await expect(generated.getByText("Artifacts", { exact: true }).first()).toBeVisible();
  await expect(generated.getByText("plan.md", { exact: true })).toBeVisible();
  await expect(generated.getByText("count", { exact: true })).toBeVisible();

  // The exact stored source is behind the disclosure.
  await generated.getByText("Show source").click();
  await expect(generated.getByTestId("openui-source-text")).toContainText("DataTable");

  // Filter (remote FilterTable through the action gateway): EMEA only.
  await generated.getByLabel("Filter column").selectOption("region");
  await page.locator("#openui-filter-artifacts-value").fill("EMEA");
  await generated.getByRole("button", { name: "Apply filter" }).click();
  await expect(generated.getByText("notes.md", { exact: true })).toHaveCount(0, {
    timeout: 15_000,
  });
  await expect(generated.getByText("plan.md", { exact: true })).toBeVisible();

  // Refresh (RefreshData allowlisted query) completes via the gateway.
  await generated.getByRole("button", { name: "Refresh", exact: true }).click();
  await expect(page.getByTestId("generative-action-success").last()).toBeVisible({
    timeout: 15_000,
  });

  // Export creates a real CSV artifact in the project (unfiled here).
  await generated.getByRole("button", { name: "Export CSV" }).click();
  await expect(generated.getByText(/Exported artifacts\.csv/).first()).toBeVisible({
    timeout: 15_000,
  });
  const artifactsResponse = await page.request.get("/api/v1/artifacts", {
    headers: { Authorization: "Bearer test-token" },
  });
  expect(artifactsResponse.ok()).toBeTruthy();
  const artifactsBody = (await artifactsResponse.json()) as {
    items: Array<{ name: string }>;
  };
  expect(artifactsBody.items.some((item) => item.name === "artifacts.csv")).toBeTruthy();

  // Reload replays the persisted dashboard with no new model call.
  const promptsBeforeReload = await promptCount(page);
  await page.reload();
  await expect(page.getByRole("heading", { name: "E2E generative" })).toBeVisible({
    timeout: 15_000,
  });
  const replayed = page.getByTestId("generative-message").last();
  await expect(replayed.getByText("Project overview", { exact: true })).toBeVisible({
    timeout: 15_000,
  });
  await expect(replayed.getByText("plan.md", { exact: true })).toBeVisible();
  // Action-result state is ephemeral per mount: full rows are back.
  await expect(replayed.getByText("notes.md", { exact: true })).toBeVisible();
  expect(await promptCount(page)).toBe(promptsBeforeReload);

  // A malformed generation is rejected server-side: error fallback +
  // source, never rendered as a valid interface.
  await page.getByTestId("output-mode-openui").click();
  await page.getByRole("textbox", { name: "Message" }).fill("malformed-openui-trigger please");
  await page.getByRole("button", { name: "Send message" }).click();
  const fallback = page.getByTestId("openui-error-fallback").last();
  await expect(fallback).toBeVisible({ timeout: 20_000 });
  await expect(fallback).toContainText(/could not be displayed/i);
  await fallback.getByText("Show source").click();
  expect(
    (await fallback.getByTestId("openui-source-text").textContent())?.trim(),
  ).toBe(INVALID_SOURCE);
});
