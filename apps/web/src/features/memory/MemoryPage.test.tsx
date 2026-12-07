import { describe, expect, it } from "vitest";
import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { delay, http, HttpResponse } from "msw";

import { MemoryPage } from "@/features/memory/MemoryPage";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const SESSION_ID = "0192f0c0-0000-7000-8000-0000000000aa";

const VALID_FROM = Date.parse("2026-01-15T00:00:00Z");
const TX_FROM = Date.parse("2026-01-16T00:00:00Z");

interface FactState {
  kind: string;
  id: number;
  text: string;
  statement: string;
  score: number;
  why: string;
  tokens: number;
  scope: string;
  subject: string | null;
  predicate: string | null;
  object: string | null;
  episode_id: number | null;
  salience: number | null;
  valid_from: number | null;
  valid_to: number | null;
  tx_from: number | null;
  tx_to: number | null;
  contradicts: number | null;
  superseded_by: number | null;
}

function fact7(): FactState {
  return {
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
    valid_from: VALID_FROM,
    valid_to: null,
    tx_from: TX_FROM,
    tx_to: null,
    contradicts: null,
    superseded_by: null,
  };
}

const skillItem = {
  kind: "skill",
  id: 12,
  text: "Care for hamsters",
  statement: "Care for hamsters",
  score: 0.5,
  why: "trigger:hamster",
  tokens: 4,
  scope: "global",
  subject: null,
  predicate: null,
  object: null,
  episode_id: null,
  salience: null,
  valid_from: null,
  valid_to: null,
  tx_from: null,
  tx_to: null,
  contradicts: null,
  superseded_by: null,
};

const projectFact = {
  ...fact7(),
  id: 21,
  text: "The project deploys on Fridays",
  statement: "The project deploys on Fridays",
  scope: `project:${PROJECT_ID}`,
  episode_id: null,
};

/**
 * Stateful MEM-03/assumed-MEM-05 fake. Correct returns the sidecar shape
 * `{ item, outcome }`; archive/reverse restore via `tx_to`.
 */
function installFake() {
  const facts = new Map<number, FactState>();
  facts.set(7, fact7());
  const calls = {
    correctBodies: [] as Array<Record<string, unknown>>,
    correctHeaders: [] as Array<string | null>,
    archives: [] as Array<{ id: string; body: Record<string, unknown> }>,
    reverses: [] as Array<{ id: string; body: Record<string, unknown> }>,
    memoryScopes: [] as Array<string | null>,
    searches: [] as Array<Record<string, unknown>>,
  };

  server.use(
    http.get("/api/v1/projects", () =>
      HttpResponse.json({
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
    ),
    http.get("/api/v1/memories/retrievals", ({ request }) => {
      const url = new URL(request.url);
      const sessionId = url.searchParams.get("session_id");
      if (sessionId && sessionId !== SESSION_ID) {
        return HttpResponse.json({ items: [], next_cursor: null });
      }
      return HttpResponse.json({
        items: [
          {
            id: "0192f0c0-0000-7000-8000-0000000000c1",
            session_id: SESSION_ID,
            task_id: null,
            project_id: PROJECT_ID,
            scope: `global,project:${PROJECT_ID}`,
            query: "Where does the hamster live?",
            items: [facts.get(7)],
            tokens: 42,
            degraded: true,
            created_at: "2026-12-07T10:00:00Z",
          },
        ],
        next_cursor: null,
      });
    }),
    http.get("/api/v1/memories", ({ request }) => {
      const url = new URL(request.url);
      const scope = url.searchParams.get("scope");
      calls.memoryScopes.push(scope);
      const kind = url.searchParams.get("kind");
      let items: FactState[] = [];
      if (scope === "global") {
        items = [...facts.values(), skillItem as FactState];
      } else if (scope === `project:${PROJECT_ID}`) {
        items = [projectFact as FactState];
      }
      if (kind) {
        items = items.filter((item) => item.kind === kind);
      }
      return HttpResponse.json({ items, next_cursor: null });
    }),
    http.get("/api/v1/memories/:id", ({ request, params }) => {
      const url = new URL(request.url);
      const scope = url.searchParams.get("scope");
      const id = Number(params.id);
      if (scope === `project:${PROJECT_ID}` && id === 21) {
        return HttpResponse.json(projectFact);
      }
      const fact = facts.get(id);
      if (!fact) {
        return HttpResponse.json(
          { error: { code: "not_found", message: "not found", details: {} } },
          { status: 404 },
        );
      }
      return HttpResponse.json(fact);
    }),
    http.post("/api/v1/memories/search", async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      calls.searches.push(body);
      const query = String(body.query ?? "").toLowerCase();
      const items = query.includes("ham")
        ? [facts.get(7), skillItem].filter(Boolean)
        : [];
      return HttpResponse.json({ items });
    }),
    http.post("/api/v1/memories/correct", async ({ request }) => {
      await delay(200);
      const body = (await request.json()) as Record<string, unknown>;
      calls.correctBodies.push(body);
      calls.correctHeaders.push(request.headers.get("idempotency-key"));
      const oldId = Number(body.old_id);
      const old = facts.get(oldId);
      const created: FactState = {
        kind: "fact",
        id: 99,
        text: String(body.statement),
        statement: String(body.statement),
        score: 1,
        why: "correction",
        tokens: 8,
        scope: String(body.scope),
        subject: old?.subject ?? null,
        predicate: old?.predicate ?? null,
        object: null,
        episode_id: null,
        salience: null,
        valid_from: TX_FROM,
        valid_to: null,
        tx_from: TX_FROM,
        tx_to: null,
        contradicts: oldId,
        superseded_by: null,
      };
      facts.set(99, created);
      if (old) {
        facts.set(oldId, { ...old, tx_to: TX_FROM + 1000, superseded_by: 99 });
      }
      return HttpResponse.json({ item: created, outcome: "corrected" });
    }),
    http.post("/api/v1/memories/:id/archive", async ({ request, params }) => {
      await delay(200);
      const body = (await request.json().catch(() => ({}))) as Record<string, unknown>;
      calls.archives.push({ id: String(params.id), body });
      const fact = facts.get(Number(params.id));
      if (fact) {
        facts.set(fact.id, { ...fact, tx_to: TX_FROM + 2000 });
      }
      return HttpResponse.json({ ok: true });
    }),
    http.post("/api/v1/memories/:id/reverse", async ({ request, params }) => {
      const body = (await request.json().catch(() => ({}))) as Record<string, unknown>;
      calls.reverses.push({ id: String(params.id), body });
      const fact = facts.get(Number(params.id));
      if (fact) {
        facts.set(fact.id, { ...fact, tx_to: null, superseded_by: null });
      }
      return HttpResponse.json({ ok: true });
    }),
    http.get("/api/v1/skills", () =>
      HttpResponse.json({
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
    ),
  );
  return calls;
}

function unavailable(errorMessage = "memory is unavailable (not configured)") {
  return HttpResponse.json(
    {
      error: {
        code: "service_unavailable",
        message: errorMessage,
        details: {},
        request_id: "req-1",
      },
    },
    { status: 503 },
  );
}

describe("MemoryPage (MEM-04)", () => {
  it("searches, filters by kind, and opens provenance detail", async () => {
    const user = userEvent.setup();
    installFake();
    renderWithProviders(<MemoryPage />);

    await screen.findByRole("heading", { name: "Memory Manager" });
    await screen.findByRole("option", { name: "Alpha Project" });
    // Scope selector: Global first, then each project from the projects API.
    const scope = screen.getByLabelText("Scope");
    expect(within(scope as HTMLElement).getByRole("option", { name: "Global" })).toBeInTheDocument();
    expect(
      within(scope as HTMLElement).getByRole("option", { name: "Alpha Project" }),
    ).toBeInTheDocument();

    // Browse (list) shows score/scope/why/timestamp when available.
    const browseRow = await screen.findByRole("button", {
      name: /Hamlet the hamster lives in the blue cage/,
    });
    expect(browseRow).toBeVisible();
    expect(screen.getByText(/T1:ham=17/)).toBeVisible();
    expect(screen.getAllByText(/2026/).length).toBeGreaterThan(0);

    // Search with a kind filter (server kind support is forwarded; the UI
    // also filters returned items by kind).
    await user.type(screen.getByLabelText("Search memories"), "hamlet");
    await user.selectOptions(screen.getByLabelText("Kind"), "skill");
    await user.click(screen.getByRole("button", { name: "Search" }));

    expect(await screen.findByRole("button", { name: /Care for hamsters/ })).toBeVisible();
    await waitFor(() =>
      expect(
        screen.queryByRole("button", { name: /Hamlet the hamster lives in the blue cage/ }),
      ).not.toBeInTheDocument(),
    );

    // Back to browse and open the detail drawer for the fact.
    await user.click(screen.getByRole("button", { name: "Browse all" }));
    await user.click(
      await screen.findByRole("button", { name: /Hamlet the hamster lives in the blue cage/ }),
    );

    const detail = await screen.findByRole("complementary", { name: /Memory detail/ });
    expect(within(detail).getByText("Hamlet the hamster lives in the blue cage")).toBeVisible();
    expect(within(detail).getByText("Subject")).toBeVisible();
    expect(within(detail).getByText("Hamlet")).toBeVisible();
    expect(within(detail).getByText("Predicate")).toBeVisible();
    expect(within(detail).getByText("lives in")).toBeVisible();
    expect(within(detail).getByText("Object")).toBeVisible();
    expect(within(detail).getByText("the blue cage")).toBeVisible();
    expect(within(detail).getByText("Valid from")).toBeVisible();
    expect(within(detail).getByText("Transaction from")).toBeVisible();
    // Related episodes are IDs only: no episode body is rendered.
    expect(within(detail).getByText("Episode #42")).toBeVisible();
    expect(within(detail).queryByText(/episode body/i)).not.toBeInTheDocument();
  });

  it("corrects via preview with a required reason and shows before/after", async () => {
    const user = userEvent.setup();
    const calls = installFake();
    renderWithProviders(<MemoryPage />);

    await user.click(
      await screen.findByRole("button", { name: /Hamlet the hamster lives in the blue cage/ }),
    );
    const detail = await screen.findByRole("complementary", { name: /Memory detail/ });

    await user.click(within(detail).getByRole("button", { name: "Correct" }));
    const statement = within(detail).getByLabelText("Corrected statement");
    await user.clear(statement);
    await user.type(statement, "Hamlet the hamster lives in the green cage");

    // Reason is required before preview/confirm is enabled.
    const preview = within(detail).getByRole("button", { name: "Preview correction" });
    expect(preview).toBeDisabled();
    await user.type(within(detail).getByLabelText("Reason"), "Owner moved the cage");
    expect(preview).toBeEnabled();

    await user.click(preview);
    expect(
      within(detail).getByText("This will retire the old belief and create a new one."),
    ).toBeVisible();

    await user.click(within(detail).getByRole("button", { name: "Confirm correction" }));
    // Optimistic pending state is visible before the server result arrives.
    expect(await within(detail).findByTestId("correction-pending")).toBeVisible();

    const result = await within(detail).findByTestId("correction-result");
    expect(within(result).getByText("Before")).toBeVisible();
    expect(
      within(result).getByText("Hamlet the hamster lives in the blue cage"),
    ).toBeVisible();
    expect(within(result).getByText("After")).toBeVisible();
    expect(
      within(result).getByText("Hamlet the hamster lives in the green cage"),
    ).toBeVisible();

    expect(calls.correctBodies).toHaveLength(1);
    expect(calls.correctBodies[0]).toEqual(
      expect.objectContaining({
        scope: "global",
        old_id: 7,
        statement: "Hamlet the hamster lives in the green cage",
        reason: "Owner moved the cage",
        actor: "user",
      }),
    );
    expect(String(calls.correctBodies[0].idempotency_key)).not.toBe("");
    expect(calls.correctHeaders[0]).toBe(calls.correctBodies[0].idempotency_key);
  });

  it("archives from the detail view and reverses the archive", async () => {
    const user = userEvent.setup();
    const calls = installFake();
    renderWithProviders(<MemoryPage />);

    await user.click(
      await screen.findByRole("button", { name: /Hamlet the hamster lives in the blue cage/ }),
    );
    const detail = await screen.findByRole("complementary", { name: /Memory detail/ });

    await user.click(within(detail).getByRole("button", { name: "Archive" }));
    expect(within(detail).getByText(/hidden from current recall/i)).toBeVisible();
    await user.click(within(detail).getByRole("button", { name: "Confirm archive" }));

    expect(await within(detail).findByTestId("archive-pending")).toBeVisible();
    const reverse = await within(detail).findByRole("button", { name: "Reverse archive" });
    expect(reverse).toBeVisible();
    expect(calls.archives).toHaveLength(1);
    expect(calls.archives[0].id).toBe("7");
    expect(calls.archives[0].body).toEqual(expect.objectContaining({ scope: "global" }));

    await user.click(reverse);
    await waitFor(() =>
      expect(
        within(detail).queryByRole("button", { name: "Reverse archive" }),
      ).not.toBeInTheDocument(),
    );
    expect(calls.reverses).toHaveLength(1);
    expect(calls.reverses[0].id).toBe("7");
    expect(calls.reverses[0].body).toEqual(expect.objectContaining({ scope: "global" }));
  });

  it("shows retrieval activity with tokens/degraded and expands the packet", async () => {
    const user = userEvent.setup();
    installFake();
    renderWithProviders(<MemoryPage />);

    expect(
      await screen.findByText("Where does the hamster live?"),
    ).toBeVisible();
    expect(screen.getByText(/42/)).toBeVisible();
    expect(screen.getByText("Degraded")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "View packet" }));
    const packet = await screen.findByTestId("retrieval-packet");
    expect(within(packet).getByText(/Hamlet the hamster lives in the blue cage/)).toBeVisible();
    expect(within(packet).getByText(/T1:ham=17/)).toBeVisible();

    // A non-matching session filter empties the list instead of crashing.
    await user.type(screen.getByLabelText("Session ID"), "0192f0c0-0000-7000-8000-000000000099");
    await user.click(screen.getByRole("button", { name: "Apply filters" }));
    expect(await screen.findByText("No retrievals yet.")).toBeVisible();
  });

  it("filters retired skills by default and searches the catalog", async () => {
    const user = userEvent.setup();
    installFake();
    renderWithProviders(<MemoryPage />);

    expect(await screen.findByText("Hamster Care")).toBeVisible();
    expect(screen.getByText("hamster, cage")).toBeVisible();
    expect(screen.queryByText("Old Nursing")).not.toBeInTheDocument();

    await user.click(screen.getByLabelText("Show retired skills"));
    expect(await screen.findByText("Old Nursing")).toBeVisible();
    expect(screen.getByText("Retired skill")).toBeVisible();

    await user.type(screen.getByLabelText("Search skills"), "hamster");
    await waitFor(() =>
      expect(screen.queryByText("Old Nursing")).not.toBeInTheDocument(),
    );
    expect(screen.getByText("Hamster Care")).toBeVisible();
  });

  it("shows a retry banner when the sidecar is unavailable, not a crash", async () => {
    installFake();
    server.use(
      http.get("/api/v1/memories", () => unavailable()),
      http.post("/api/v1/memories/search", () => unavailable()),
      http.get("/api/v1/skills", () => unavailable()),
    );
    renderWithProviders(<MemoryPage />);

    expect(await screen.findByRole("heading", { name: "Memory Manager" })).toBeVisible();
    const banners = await screen.findAllByRole("alert");
    expect(banners.length).toBeGreaterThan(0);
    expect(screen.getAllByText(/Memory unavailable/).length).toBeGreaterThan(0);
    expect(screen.getAllByRole("button", { name: "Retry" }).length).toBeGreaterThan(0);
  });

  it("scopes browsing to the selected project", async () => {
    const user = userEvent.setup();
    const calls = installFake();
    renderWithProviders(<MemoryPage />);

    await screen.findByRole("option", { name: "Alpha Project" });
    await user.selectOptions(screen.getByLabelText("Scope"), `project:${PROJECT_ID}`);

    expect(
      await screen.findByRole("button", { name: /The project deploys on Fridays/ }),
    ).toBeVisible();
    expect(calls.memoryScopes).toContain(`project:${PROJECT_ID}`);
  });
});
