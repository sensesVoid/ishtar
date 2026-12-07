import { expect, test } from "@playwright/test";

// GUI-03 acceptance flow: a persisted `openui` message part (history
// replay, exactly as the transcript query returns it) renders through
// the streaming renderer in the real browser, the raw source stays
// available behind "Show source", and a malformed replay degrades to
// the error callout instead of breaking the transcript.
//
// The backend OpenUI generation mode lands in GUI-06, so this spec
// intercepts only the transcript read (`GET …/sessions/:id/messages`)
// and serves a stored openui part; session creation still runs against
// the real API + fake OpenCode gateway wired in playwright.config.ts.
const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000d1";
const PART_ID = "0192f0c0-0000-7000-8000-0000000000d2";

const dashboardSource = [
  'root = Stack([title, metrics, table], "md")',
  'title = Text("Generative overview", "h1", "default")',
  'metrics = Grid([m1, m2], 2, "md")',
  'm1 = Metric("Projects", "3", "+1", "up")',
  'm2 = Metric("Artifacts", "12")',
  'table = DataTable("artifacts", [{key: "name", label: "Name"}, {key: "size", label: "Size", format: "number"}], [{name: "plan.md", size: 120}, {name: "notes.md", size: 40}])',
].join("\n");

const unknownSource = ['root = Stack([x], "md")', 'x = Widget("hi")'].join("\n");

function transcriptPayload(sessionId: string, source: string) {
  return {
    items: [
      {
        id: MESSAGE_ID,
        session_id: sessionId,
        opencode_message_id: "msg_asst_openui",
        role: "assistant",
        status: "completed",
        model_provider: "fake",
        model_id: "fast",
        attempt: 1,
        content: {},
        created_at: "2026-12-07T10:00:00Z",
        parts: [
          {
            id: PART_ID,
            message_id: MESSAGE_ID,
            ordinal: 0,
            part_type: "openui",
            content: { text: source, status: "completed" },
            created_at: "2026-12-07T10:00:00Z",
          },
        ],
      },
    ],
    next_cursor: null,
  };
}

test("generative UI: persisted dashboard renders, source disclosure and malformed fallback work", async ({
  page,
}) => {
  test.setTimeout(120_000);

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

  // Serve a stored openui part for the transcript read from now on.
  let source = dashboardSource;
  await page.route("**/api/v1/sessions/*/messages", async (route) => {
    if (route.request().method() !== "GET") {
      await route.continue();
      return;
    }
    const sessionId = new URL(route.request().url()).pathname.split("/")[4] ?? "";
    await route.fulfill({
      status: 200,
      contentType: "application/json",
      body: JSON.stringify(transcriptPayload(sessionId, source)),
    });
  });

  // Replay from history: no model call, the stored source renders.
  await page.reload();
  await expect(page.getByRole("heading", { name: "E2E generative" })).toBeVisible({
    timeout: 15_000,
  });
  await expect(page.getByTestId("openui-part")).toBeVisible({ timeout: 15_000 });
  // Scoped + exact: the source disclosure and the sidebar nav also
  // contain these strings.
  const generated = page.getByTestId("generative-message");
  await expect(generated.getByText("Generative overview", { exact: true })).toBeVisible();
  await expect(generated.getByText("Projects", { exact: true })).toBeVisible();
  await expect(generated.getByText("plan.md", { exact: true })).toBeVisible();

  // The exact stored source is behind the disclosure.
  await page.getByText("Show source").click();
  const shown = page.getByTestId("openui-source-text");
  await expect(shown).toBeVisible();
  expect(await shown.textContent()).toBe(dashboardSource);

  // A malformed/unknown-component replay degrades to the callout, and
  // the transcript (heading above) stays up.
  source = unknownSource;
  await page.reload();
  await expect(page.getByRole("heading", { name: "E2E generative" })).toBeVisible({
    timeout: 15_000,
  });
  const fallback = page.getByTestId("openui-error-fallback");
  await expect(fallback).toBeVisible({ timeout: 15_000 });
  await expect(fallback).toContainText(/could not be displayed/i);
  await page.getByText("Show source").click();
  expect(await page.getByTestId("openui-source-text").textContent()).toBe(unknownSource);
});
