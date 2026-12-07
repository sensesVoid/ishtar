import { expect, test, type Route } from "@playwright/test";

// MEM-04 acceptance flow in the browser: Memory nav → scope/search →
// provenance detail → correction (preview → confirm → before/after) →
// archive + reverse → retrieval packet → skill catalog retired filter.
//
// The MEM-05 write routes exist now (covered by the Rust API tests
// against real Postgres), but this spec still serves the memory
// endpoints from deterministic route fixtures with the same shapes
// the UI calls (MEM-03 reads, MEM-05 writes) so the browser flow is
// hermetic. The shell and sidebar run for real; only the memory API
// surface is intercepted.
test("memory manager: search, detail, correct, archive/reverse, retrievals, skills", async ({
  page,
}) => {
  test.setTimeout(120_000);

  const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
  interface E2eFact {
    kind: string;
    id: number;
    text: string;
    statement: string;
    score: number;
    why: string;
    tokens: number;
    scope: string;
    subject: string;
    predicate: string;
    object: string;
    episode_id: number | null;
    salience: number;
    valid_from: number;
    valid_to: number | null;
    tx_from: number;
    tx_to: number | null;
    contradicts: number | null;
    superseded_by: number | null;
  }
  const fact: E2eFact = {
    kind: "fact",
    id: 7,
    text: "Hamlet the hamster lives in the blue cage",
    statement: "Hamlet the hamster lives in the blue cage",
    score: 0.91,
    why: "T1:ham=17",
    tokens: 9,
    scope: "global",
    subject: "Hamlet",
    predicate: "lives in",
    object: "the blue cage",
    episode_id: 42,
    salience: 0.7,
    valid_from: Date.parse("2026-01-15T00:00:00Z"),
    valid_to: null,
    tx_from: Date.parse("2026-01-16T00:00:00Z"),
    tx_to: null,
    contradicts: null,
    superseded_by: null,
  };
  const facts = new Map<number, E2eFact>();
  facts.set(7, fact);

  const captured = {
    correctBodies: [] as Array<Record<string, unknown>>,
    correctIdempotencyKeys: [] as Array<string | undefined>,
    archives: 0,
    reverses: 0,
  };

  const fulfill = (route: Route, body: unknown) =>
    route.fulfill({
      contentType: "application/json",
      body: JSON.stringify(body),
    });

  await page.route("**/api/v1/projects", (route) =>
    fulfill(route, {
      items: [
        {
          id: PROJECT_ID,
          name: "Alpha Project",
          description: null,
          instructions: "",
          status: "active",
          metadata: {},
          created_at: "2026-12-07T09:00:00Z",
          updated_at: "2026-12-07T09:00:00Z",
          archived_at: null,
        },
      ],
    }),
  );

  await page.route("**/api/v1/skills", (route) =>
    fulfill(route, {
      items: [
        {
          id: 1,
          name: "Hamster Care",
          trigger_keys: ["hamster", "cage"],
          version: 3,
          retired: false,
        },
        {
          id: 2,
          name: "Old Nursing",
          trigger_keys: ["nurse"],
          version: 1,
          retired: true,
        },
      ],
    }),
  );

  await page.route("**/api/v1/memories**", async (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const method = request.method();

    if (path.endsWith("/memories/retrievals")) {
      return fulfill(route, {
        items: [
          {
            id: "0192f0c0-0000-7000-8000-0000000000c1",
            session_id: "0192f0c0-0000-7000-8000-0000000000aa",
            task_id: null,
            project_id: PROJECT_ID,
            scope: "global",
            query: "Where does the hamster live?",
            items: [fact],
            tokens: 42,
            degraded: true,
            created_at: "2026-12-07T10:00:00Z",
          },
        ],
        next_cursor: null,
      });
    }

    if (method === "POST" && path.endsWith("/memories/search")) {
      const body = request.postDataJSON() as { query?: string };
      const items = (body.query ?? "").toLowerCase().includes("ham")
        ? [...facts.values()]
        : [];
      return fulfill(route, { items });
    }

    if (method === "POST" && path.endsWith("/memories/correct")) {
      const body = request.postDataJSON() as Record<string, unknown>;
      captured.correctBodies.push(body);
      captured.correctIdempotencyKeys.push(
        request.headers()["idempotency-key"],
      );
      const old = facts.get(Number(body.old_id));
      const created = {
        ...fact,
        id: 99,
        text: String(body.statement),
        statement: String(body.statement),
        score: 1,
        why: "correction",
        contradicts: Number(body.old_id),
        superseded_by: null,
        tx_to: null,
      };
      facts.set(99, created);
      if (old) {
        facts.set(old.id, {
          ...old,
          tx_to: Date.parse("2026-01-16T00:00:00Z") + 1000,
          superseded_by: 99,
        });
      }
      return fulfill(route, { item: created, outcome: "corrected" });
    }

    const archiveMatch = path.match(/\/memories\/(\d+)\/archive$/);
    if (method === "POST" && archiveMatch) {
      captured.archives += 1;
      const current = facts.get(Number(archiveMatch[1]));
      if (current) {
        facts.set(current.id, { ...current, tx_to: current.tx_from + 2000 });
      }
      return fulfill(route, { ok: true });
    }

    const reverseMatch = path.match(/\/memories\/(\d+)\/reverse$/);
    if (method === "POST" && reverseMatch) {
      captured.reverses += 1;
      const current = facts.get(Number(reverseMatch[1]));
      if (current) {
        facts.set(current.id, {
          ...current,
          tx_to: null,
          superseded_by: null,
        });
      }
      return fulfill(route, { ok: true });
    }

    const detailMatch = path.match(/\/memories\/(\d+)$/);
    if (method === "GET" && detailMatch) {
      const current = facts.get(Number(detailMatch[1]));
      return current
        ? fulfill(route, current)
        : route.fulfill({
            status: 404,
            contentType: "application/json",
            body: JSON.stringify({
              error: { code: "not_found", message: "not found", details: {} },
            }),
          });
    }

    if (method === "GET" && path.endsWith("/memories")) {
      return fulfill(route, { items: [...facts.values()], next_cursor: null });
    }

    return route.fulfill({
      status: 404,
      contentType: "application/json",
      body: JSON.stringify({
        error: { code: "not_found", message: "unhandled memory route", details: {} },
      }),
    });
  });

  await page.goto("/?token=test-token");
  await expect(page.getByRole("heading", { name: "Overview" })).toBeVisible();

  await page.getByRole("link", { name: "Memory" }).click();
  await expect(
    page.getByRole("heading", { name: "Memory Manager" }),
  ).toBeVisible();

  // Scope selector lists Global, then projects from the API.
  await expect(page.getByLabel("Scope")).toContainText("Alpha Project");

  // Search, then open the provenance detail drawer.
  await page.getByLabel("Search memories").fill("hamster");
  await page.getByRole("button", { name: "Search" }).click();
  await page
    .getByRole("button", { name: /Hamlet the hamster lives in the blue cage/ })
    .click();

  const detail = page.getByRole("complementary", { name: /Memory detail/ });
  await expect(detail.getByText("Subject")).toBeVisible();
  await expect(detail.getByText("the blue cage", { exact: true })).toBeVisible();
  await expect(detail.getByText("Episode #42")).toBeVisible();

  // Correction: edit → preview (warning + before/after) → confirm → result.
  await detail.getByRole("button", { name: "Correct" }).click();
  await detail.getByLabel("Corrected statement").fill("");
  await detail
    .getByLabel("Corrected statement")
    .fill("Hamlet the hamster lives in the green cage");
  await detail.getByLabel("Reason").fill("Owner moved the cage");
  await detail.getByRole("button", { name: "Preview correction" }).click();
  await expect(
    detail.getByText("This will retire the old belief and create a new one."),
  ).toBeVisible();
  await detail.getByRole("button", { name: "Confirm correction" }).click();

  const correction = page.getByTestId("correction-result");
  await expect(correction.getByText("Before")).toBeVisible();
  await expect(
    correction.getByText("Hamlet the hamster lives in the blue cage"),
  ).toBeVisible();
  await expect(
    correction.getByText("Hamlet the hamster lives in the green cage"),
  ).toBeVisible();
  expect(captured.correctBodies).toHaveLength(1);
  expect(captured.correctBodies[0]).toEqual(
    expect.objectContaining({
      scope: "global",
      old_id: 7,
      statement: "Hamlet the hamster lives in the green cage",
      reason: "Owner moved the cage",
    }),
  );
  expect(captured.correctIdempotencyKeys[0]).toBeTruthy();
  expect(captured.correctBodies[0].idempotency_key).toBe(
    captured.correctIdempotencyKeys[0],
  );

  // View the new belief, archive it, then reverse the archive.
  await correction.getByRole("button", { name: "View new belief" }).click();
  await expect(
    detail.getByText("Hamlet the hamster lives in the green cage"),
  ).toBeVisible();
  await detail.getByRole("button", { name: "Archive" }).click();
  await detail.getByRole("button", { name: "Confirm archive" }).click();
  await expect(
    detail.getByRole("button", { name: "Reverse archive" }),
  ).toBeVisible();
  expect(captured.archives).toBe(1);

  await detail.getByRole("button", { name: "Reverse archive" }).click();
  await expect(
    detail.getByRole("button", { name: "Reverse archive" }),
  ).toHaveCount(0);
  expect(captured.reverses).toBe(1);

  // Retrieval activity: degraded packet with tokens, expandable.
  await expect(page.getByText("Where does the hamster live?")).toBeVisible();
  await expect(page.getByText("Degraded")).toBeVisible();
  await page.getByRole("button", { name: "View packet" }).click();
  await expect(page.getByTestId("retrieval-packet")).toContainText(
    "Hamlet the hamster lives in the blue cage",
  );

  // Skill catalog: retired hidden by default, shown on request.
  await expect(page.getByText("Hamster Care")).toBeVisible();
  await expect(page.getByText("Old Nursing")).toHaveCount(0);
  await page.getByLabel("Show retired skills").check();
  await expect(page.getByText("Old Nursing")).toBeVisible();
  await expect(page.getByText("Retired skill", { exact: true })).toBeVisible();
});
