import { expect, test } from "@playwright/test";

// COR-07 acceptance flow against the deterministic fake OpenCode gateway
// (e2e/fake-opencode.mjs): upstream 429/503 failures surface as stable
// actionable banners (with the Retry-After hint), the failed turns are
// persisted with a structured error part, and the session stays usable.
test("failure UX: rate-limited and provider-unavailable banners with persisted error parts", async ({
  page,
}) => {
  test.setTimeout(120_000);

  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  await page.getByRole("link", { name: "Chat" }).click();
  await page.getByRole("button", { name: "New session" }).click();
  await expect(page.getByTestId("new-session-dialog")).toBeVisible();
  await page.getByLabel("Title").fill("Failure UX chat");
  await page.getByRole("button", { name: "Create session" }).click();
  await expect(page.getByRole("heading", { name: "Failure UX chat" })).toBeVisible({
    timeout: 15_000,
  });

  // 429 from OpenCode -> rate_limited banner with the Retry-After hint.
  await page.getByRole("textbox", { name: "Message" }).fill("rate-limit-trigger please");
  await page.getByRole("button", { name: "Send message" }).click();
  const rateLimited = page.getByTestId("prompt-error");
  await expect(rateLimited).toBeVisible({ timeout: 15_000 });
  await expect(rateLimited).toContainText("rate_limited");
  await expect(rateLimited).toContainText("Try again in 7 seconds");

  // The failed turn persists on reload with its structured error part.
  await page.reload();
  await expect(page.getByTestId("error-part").first()).toBeVisible({ timeout: 15_000 });
  await expect(page.getByTestId("error-part").first()).toContainText("rate_limited");

  // 503 from OpenCode -> provider_unavailable, not a blank page.
  await page.getByRole("textbox", { name: "Message" }).fill("provider-unavailable-trigger please");
  await page.getByRole("button", { name: "Send message" }).click();
  const unavailable = page.getByTestId("prompt-error");
  await expect(unavailable).toBeVisible({ timeout: 15_000 });
  await expect(unavailable).toContainText("provider_unavailable");
  await expect(unavailable).toContainText(/OpenCode is running/);

  // Both failed attempts remain visible; the session is still usable.
  await expect(page.getByTestId("error-part")).toHaveCount(2);
});
