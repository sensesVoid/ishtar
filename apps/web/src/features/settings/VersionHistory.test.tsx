import { describe, expect, it } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { VersionHistory } from "@/features/settings/VersionHistory";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const ENTITY_ID = "0192f0c0-0000-7000-8000-0000000000c1";

function versionRow(version: number, name: string) {
  return {
    id: `0192f0c0-0000-7000-8000-0000000000d${version}`,
    entity_type: "workflow",
    entity_id: ENTITY_ID,
    version,
    // Hostile payload: the panel must never render snapshot values.
    snapshot: { name, api_key: "SNAPSHOT-SECRET-SENTINEL" },
    actor: version === 2 ? "local-user" : "system",
    created_at: "2026-12-08T10:00:00Z",
  };
}

interface Harness {
  rollbacks: Array<Record<string, unknown>>;
  diffs: Array<{ from: string | null; to: string | null }>;
  setFailure: (failed: boolean) => void;
}

function installHandlers(): Harness {
  const state = {
    rollbacks: [] as Array<Record<string, unknown>>,
    diffs: [] as Array<{ from: string | null; to: string | null }>,
    failure: false,
  };

  server.use(
    http.get("/api/v1/config/:entityType/:entityId/versions", () => {
      if (state.failure) {
        return HttpResponse.json(
          { error: { code: "not_found", message: "config version not found", details: {} } },
          { status: 404 },
        );
      }
      return HttpResponse.json({
        items: [versionRow(2, "W-Two"), versionRow(1, "W-One")],
        next_cursor: null,
      });
    }),
    http.get("/api/v1/config/:entityType/:entityId/diff", ({ request }) => {
      const url = new URL(request.url);
      state.diffs.push({ from: url.searchParams.get("from"), to: url.searchParams.get("to") });
      return HttpResponse.json({
        patch: [
          { op: "replace", path: "/name", value: "DIFF-VALUE-SENTINEL" },
          { op: "remove", path: "/gone" },
        ],
        summary: ["changed /name", "removed /gone"],
        from_version: 1,
        to_version: 2,
        from: { name: "W-One" },
        to: { name: "DIFF-VALUE-SENTINEL" },
      });
    }),
    http.post(
      "/api/v1/config/:entityType/:entityId/rollback",
      async ({ request }) => {
        state.rollbacks.push((await request.json()) as Record<string, unknown>);
        return HttpResponse.json(versionRow(3, "W-One"));
      },
    ),
  );

  return {
    rollbacks: state.rollbacks,
    diffs: state.diffs,
    setFailure: (failed) => {
      state.failure = failed;
    },
  };
}

describe("VersionHistory", () => {
  it("lists versions newest first without rendering snapshot values", async () => {
    installHandlers();
    renderWithProviders(<VersionHistory entityType="workflow" entityId={ENTITY_ID} />);

    expect((await screen.findAllByText("v2")).length).toBeGreaterThan(0);
    expect(screen.getAllByText("v1").length).toBeGreaterThan(0);
    expect(screen.getByText(/local-user/)).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("SNAPSHOT-SECRET-SENTINEL");
    expect(document.body.textContent).not.toContain("W-Two");
  });

  it("compares two versions via summary paths only", async () => {
    const harness = installHandlers();
    renderWithProviders(<VersionHistory entityType="workflow" entityId={ENTITY_ID} />);
    await screen.findAllByText("v2");

    await userEvent.click(screen.getByRole("button", { name: /compare/i }));

    expect(await screen.findByText("changed /name")).toBeInTheDocument();
    expect(screen.getByText("removed /gone")).toBeInTheDocument();
    expect(harness.diffs).toEqual([{ from: "1", to: "2" }]);
    // Patch values are never rendered.
    expect(document.body.textContent).not.toContain("DIFF-VALUE-SENTINEL");
  });

  it("rolls back with expected_version = current version", async () => {
    const harness = installHandlers();
    renderWithProviders(<VersionHistory entityType="workflow" entityId={ENTITY_ID} />);
    await screen.findAllByText("v2");

    await userEvent.click(screen.getByRole("button", { name: /roll back to v1/i }));

    await waitFor(() => expect(harness.rollbacks).toHaveLength(1));
    expect(harness.rollbacks[0]).toEqual({ version: 1, expected_version: 2 });
  });

  it("shows an error when the history cannot be loaded", async () => {
    const harness = installHandlers();
    harness.setFailure(true);
    renderWithProviders(<VersionHistory entityType="workflow" entityId={ENTITY_ID} />);

    expect(await screen.findByText(/config version not found/i)).toBeInTheDocument();
  });
});
