import { expect, test } from "@playwright/test";

test("create a project and see it live in activity", async ({ page }) => {
  // Seed the local bearer token, then open the shell.
  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  // Go to Projects and create one.
  await page.getByRole("link", { name: "Projects" }).click();
  await expect(page.getByRole("heading", { name: "Projects" })).toBeVisible();

  const name = `Smoke ${Date.now()}`;
  await page.getByLabel("Name").fill(name);
  await page.getByRole("button", { name: "Create project" }).click();

  // It appears in the list.
  await expect(
    page.getByTestId("project-row").filter({ hasText: name }),
  ).toBeVisible();

  // And the live activity page shows the event without a refresh.
  await page.getByRole("link", { name: "Activity" }).click();
  await expect(page.getByText("project.created").first()).toBeVisible();
  await expect(
    page.getByTestId("activity-row").filter({ hasText: name }),
  ).toBeVisible();
});