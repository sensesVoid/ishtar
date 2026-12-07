import { expect, test } from "@playwright/test";

// COR-06 acceptance flow against the real Rust API + Postgres: create a
// project → upload a text file from its detail page → see it listed →
// preview it inline.
test("upload an artifact to a project and preview it", async ({ page }) => {
  test.setTimeout(120_000);

  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  await page.getByRole("link", { name: "Projects" }).click();
  await expect(page.getByRole("heading", { name: "Projects" })).toBeVisible();

  const name = `Artifacts ${Date.now()}`;
  await page.getByLabel("Name").fill(name);
  await page.getByRole("button", { name: "Create project" }).click();
  await page
    .getByTestId("project-row")
    .filter({ hasText: name })
    .getByRole("link", { name })
    .click();

  await expect(page.getByText("No artifacts yet.")).toBeVisible();
  await page.getByLabel("Upload artifact").setInputFiles({
    name: "notes.txt",
    mimeType: "text/plain",
    buffer: Buffer.from("hello from the artifact flow"),
  });

  await expect(page.getByText("notes.txt", { exact: true })).toBeVisible();
  await page.getByRole("button", { name: "Preview notes.txt" }).click();
  await expect(page.getByText("hello from the artifact flow")).toBeVisible();
});
