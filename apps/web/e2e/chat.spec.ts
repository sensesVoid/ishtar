import { expect, test } from "@playwright/test";

// COR-04 acceptance flow against the deterministic fake OpenCode gateway
// (e2e/fake-opencode.mjs, wired in playwright.config.ts): create a
// session → send "hello" → see streamed "Hello from ISHTAR" → switch
// model → stop a long response → retry it to completion.
test("chat workspace: stream, switch model, stop, and retry", async ({ page }) => {
  test.setTimeout(120_000);

  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  await page.getByRole("link", { name: "Chat" }).click();
  await expect(page.getByText("No session selected")).toBeVisible();

  // New session via the dialog (title + model).
  await page.getByRole("button", { name: "New session" }).click();
  await expect(page.getByTestId("new-session-dialog")).toBeVisible();
  await page.getByLabel("Title").fill("E2E chat");
  await page.getByRole("button", { name: /Session model:/ }).click();
  await page.getByRole("button", { name: /Fake Fast/ }).click();
  await page.getByRole("button", { name: "Create session" }).click();
  await expect(page.getByRole("heading", { name: "E2E chat" })).toBeVisible({
    timeout: 15_000,
  });

  // Send "hello" and watch the streamed reply land.
  await page.getByRole("textbox", { name: "Message" }).fill("hello");
  await page.getByRole("button", { name: "Send message" }).click();
  await expect(page.getByText("Hello from ISHTAR").first()).toBeVisible({
    timeout: 15_000,
  });

  // Switch the model for the next message (inspector picker) and ask again.
  await page.getByRole("button", { name: /Next message model:/ }).click();
  await page.getByRole("button", { name: /Fake Smart/ }).click();
  await page.getByRole("textbox", { name: "Message" }).fill("hello again");
  await page.getByRole("button", { name: "Send message" }).click();
  await expect(page.getByText("Hello from ISHTAR").nth(1)).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByText("fake/smart").first()).toBeVisible();

  // Start a long response and stop it.
  await page.getByRole("textbox", { name: "Message" }).fill("a long answer please");
  await page.getByRole("button", { name: "Send message" }).click();
  await expect(page.getByText(/Working on it/)).toBeVisible({ timeout: 15_000 });
  await page.getByRole("button", { name: /Stop generating/i }).click();
  await expect(page.getByText("Interrupted").first()).toBeVisible({
    timeout: 15_000,
  });

  // Retry the interrupted turn: attempt 2 streams to completion.
  await page.getByRole("button", { name: "Retry", exact: true }).click();
  await expect(page.getByText("Attempt 2")).toBeVisible();
  await expect(page.getByText("Recovered after retry.")).toBeVisible({
    timeout: 15_000,
  });
});
