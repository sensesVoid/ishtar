import { beforeEach, describe, expect, it, vi } from "vitest";

// jsdom's FormData is a different realm from Node's fetch FormData (it
// serializes as "[object FormData]"), so the upload wiring is asserted at
// the api-module boundary here; the real multipart round-trip is covered
// by the Rust API tests and the Playwright artifact flow.
const uploadMock = vi.hoisted(() => ({ fn: vi.fn() }));

vi.mock("@/features/artifacts/api", async (importOriginal) => {
  const actual =
    await importOriginal<typeof import("@/features/artifacts/api")>();
  return { ...actual, uploadArtifact: uploadMock.fn };
});
import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { ArtifactDetail } from "@/features/artifacts/ArtifactDetail";
import { ArtifactList } from "@/features/artifacts/ArtifactList";
import { ArtifactPreview } from "@/features/artifacts/ArtifactPreview";
import { ArtifactsPage } from "@/features/artifacts/ArtifactsPage";
import { Preview } from "@/features/artifacts/Preview";
import { UploadButton } from "@/features/artifacts/UploadButton";
import type { Artifact } from "@/features/artifacts/types";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const ARTIFACT_ID = "0192f0c0-0000-7000-8000-0000000000b1";
const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000a1";

function makeArtifact(overrides: Partial<Artifact> = {}): Artifact {
  return {
    id: ARTIFACT_ID,
    project_id: PROJECT_ID,
    name: "notes.txt",
    kind: "text",
    mime: "text/plain",
    size: 15,
    sha256: "fe6ad633adbe0867d26cd0620978e74f605dc53d853cee4ff111b11a54ee4954",
    current_version: 1,
    description: null,
    tags: [],
    created_by: "user",
    created_at: "2026-12-07T09:00:00Z",
    updated_at: "2026-12-07T09:00:00Z",
    deleted_at: null,
    ...overrides,
  };
}

beforeEach(() => {
  // jsdom has no object URLs; preview/download only need a stable stub.
  if (typeof URL.createObjectURL !== "function") {
    URL.createObjectURL = vi.fn(() => "blob:preview");
  }
  if (typeof URL.revokeObjectURL !== "function") {
    URL.revokeObjectURL = vi.fn();
  }
});

describe("ArtifactList + ArtifactPreview", () => {
  it("lists artifacts, previews text inline, and offers no preview for HTML", async () => {
    const user = userEvent.setup();
    server.use(
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview`, () =>
        HttpResponse.text("hello artifacts", {
          headers: { "content-type": "text/plain" },
        }),
      ),
    );

    renderWithProviders(
      <ArtifactList
        artifacts={[
          makeArtifact(),
          makeArtifact({
            id: "0192f0c0-0000-7000-8000-0000000000b2",
            name: "page.html",
            kind: "text",
            mime: "text/html",
            size: 25,
          }),
        ]}
        projectId={PROJECT_ID}
      />,
    );

    expect(screen.getByText("notes.txt")).toBeVisible();
    expect(screen.getByText(/text\/plain/)).toBeVisible();
    expect(screen.getByText("page.html")).toBeVisible();
    // HTML is download-only: no preview affordance for it.
    expect(screen.queryByRole("button", { name: /preview page\.html/i })).toBeNull();
    expect(screen.getAllByRole("button", { name: /download/i })).toHaveLength(2);

    await user.click(screen.getByRole("button", { name: /preview notes\.txt/i }));
    expect(await screen.findByText("hello artifacts")).toBeVisible();
  });

  it("shows an error when the server refuses a preview", async () => {
    const refusedId = "0192f0c0-0000-7000-8000-0000000000b3";
    server.use(
      http.get(`/api/v1/artifacts/${refusedId}/preview`, () =>
        HttpResponse.json(
          { error: { code: "preview_not_allowed", message: "preview refused" } },
          { status: 415 },
        ),
      ),
    );

    renderWithProviders(
      <ArtifactPreview artifact={makeArtifact({ id: refusedId })} />,
    );

    expect(await screen.findByRole("alert")).toHaveTextContent(/could not load preview/i);
  });

  it("does not preview HTML locally", () => {
    renderWithProviders(
      <ArtifactPreview
        artifact={makeArtifact({ name: "page.html", mime: "text/html" })}
      />,
    );
    expect(screen.getByText(/preview is not available/i)).toBeVisible();
  });
});

describe("UploadButton", () => {
  it("uploads the selected file with the project id", async () => {
    const user = userEvent.setup();
    const captured: { fileName: string | null; projectId: string | null } = {
      fileName: null,
      projectId: null,
    };
    uploadMock.fn.mockImplementation(async (file: File, projectId?: string | null) => {
      captured.fileName = file.name;
      captured.projectId = projectId ?? null;
      return makeArtifact();
    });
    const onUploaded = vi.fn();

    renderWithProviders(
      <UploadButton projectId={PROJECT_ID} onUploaded={onUploaded} />,
    );

    const input = screen.getByLabelText("Upload artifact");
    const file = new File(["hello artifacts"], "notes.txt", { type: "text/plain" });
    await user.upload(input, file);

    await waitFor(() => expect(onUploaded).toHaveBeenCalled());
    expect(captured.fileName).toBe("notes.txt");
    expect(captured.projectId).toBe(PROJECT_ID);
    expect(onUploaded).toHaveBeenCalledWith(expect.objectContaining({ name: "notes.txt" }));
  });
});

describe("AUT-04 Preview renderers", () => {
  it("renders a capped CSV table", async () => {
    server.use(
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview-data`, () =>
        HttpResponse.json({
          name: "data.csv",
          mime: "text/csv",
          size: 999,
          sha256: "abc",
          version: 1,
          kind: "csv",
          truncated: true,
          headers: ["a", "b"],
          rows: [
            ["1", "2"],
            ["3", "4"],
          ],
          total_rows: 150,
        }),
      ),
    );

    renderWithProviders(
      <Preview artifact={makeArtifact({ name: "data.csv", mime: "text/csv" })} />,
    );

    expect(await screen.findByText("1")).toBeVisible();
    expect(screen.getByText("4")).toBeVisible();
    expect(screen.getByText(/Showing 2 of 150 rows/)).toBeVisible();
  });

  it("renders a collapsible JSON tree", async () => {
    server.use(
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview-data`, () =>
        HttpResponse.json({
          name: "data.json",
          mime: "application/json",
          size: 42,
          sha256: "abc",
          version: 1,
          kind: "json",
          truncated: false,
          value: { zebra: { count: 3 } },
        }),
      ),
    );

    const { container } = renderWithProviders(
      <Preview artifact={makeArtifact({ name: "data.json", mime: "application/json" })} />,
    );

    await waitFor(() => expect(container.textContent).toContain("object{1}"));
    expect(container.textContent).toContain("zebra:");
    expect(container.querySelectorAll("details").length).toBeGreaterThan(0);
  });

  it("renders Markdown without executing raw HTML", async () => {
    server.use(
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview-data`, () =>
        HttpResponse.json({
          name: "doc.md",
          mime: "text/markdown",
          size: 42,
          sha256: "abc",
          version: 1,
          kind: "markdown",
          truncated: false,
          text: "# Quarterly Zebra\n\n<script>alert(1)</script>",
        }),
      ),
    );

    const { container } = renderWithProviders(
      <Preview artifact={makeArtifact({ name: "doc.md", mime: "text/markdown" })} />,
    );

    expect(
      await screen.findByRole("heading", { name: "Quarterly Zebra" }),
    ).toBeVisible();
    expect(container.querySelector("script")).toBeNull();
  });
});

describe("AUT-04 ArtifactsPage + ArtifactDetail", () => {
  it("searches, shows provenance, and restores an old version as new", async () => {
    const user = userEvent.setup();
    const artifact = makeArtifact({
      name: "report.md",
      mime: "text/markdown",
      description: "quarterly zebra report",
      tags: ["alpha"],
      current_version: 2,
    });
    let restoreCalls = 0;
    server.use(
      http.get("/api/v1/artifacts/search", () =>
        HttpResponse.json({ items: [artifact], next_cursor: null }),
      ),
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}`, () => HttpResponse.json(artifact)),
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/links`, () =>
        HttpResponse.json({
          items: [
            {
              artifact_id: ARTIFACT_ID,
              task_id: "0192f0c0-0000-7000-8000-0000000000c1",
              execution_id: "0192f0c0-0000-7000-8000-0000000000c2",
              message_id: "0192f0c0-0000-7000-8000-0000000000c3",
              role: "output",
              created_at: "2026-12-07T09:00:00Z",
              agent_id: "0192f0c0-0000-7000-8000-0000000000c4",
              agent_name: "Zebra Agent",
              task_status: "COMPLETED",
              execution_attempt: 2,
              execution_status: "SUCCEEDED",
            },
          ],
          next_cursor: null,
        }),
      ),
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/versions`, () =>
        HttpResponse.json({
          items: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000d1",
              artifact_id: ARTIFACT_ID,
              version: 1,
              sha256: "aaa",
              storage_path: "artifacts/unfiled/x/v1/report.md",
              size: 5,
              created_by: "user",
              created_at: "2026-12-07T09:00:00Z",
            },
            {
              id: "0192f0c0-0000-7000-8000-0000000000d2",
              artifact_id: ARTIFACT_ID,
              version: 2,
              sha256: "bbb",
              storage_path: "artifacts/unfiled/x/v2/report.md",
              size: 7,
              created_by: "user",
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
          next_cursor: null,
        }),
      ),
      http.post(`/api/v1/artifacts/${ARTIFACT_ID}/versions/1/restore`, () => {
        restoreCalls += 1;
        return HttpResponse.json({ ...artifact, current_version: 3 }, { status: 201 });
      }),
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview-data`, () =>
        HttpResponse.json({
          name: "report.md",
          mime: "text/markdown",
          size: 7,
          sha256: "bbb",
          version: 2,
          kind: "markdown",
          truncated: false,
          text: "# Report",
        }),
      ),
    );

    renderWithProviders(<ArtifactsPage />);

    expect(await screen.findByText("report.md")).toBeVisible();
    expect(screen.getByText("alpha")).toBeVisible();

    await user.click(screen.getByRole("button", { name: /details report\.md/i }));
    expect(await screen.findByText("Zebra Agent")).toBeVisible();
    expect(screen.getByText(/run attempt 2/)).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Restore version 1" }));
    await waitFor(() => expect(restoreCalls).toBe(1));
  });

  it("detail page saves normalized tags via PATCH", async () => {
    const user = userEvent.setup();
    const artifact = makeArtifact({ tags: ["old"] });
    let patchedBody: unknown = null;
    server.use(
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}`, () => HttpResponse.json(artifact)),
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/links`, () =>
        HttpResponse.json({ items: [], next_cursor: null }),
      ),
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/versions`, () =>
        HttpResponse.json({ items: [], next_cursor: null }),
      ),
      http.get(`/api/v1/artifacts/${ARTIFACT_ID}/preview-data`, () =>
        HttpResponse.json({
          name: "notes.txt",
          mime: "text/plain",
          size: 15,
          sha256: "abc",
          version: 1,
          kind: "text",
          truncated: false,
          text: "hello",
        }),
      ),
      http.patch(`/api/v1/artifacts/${ARTIFACT_ID}`, async ({ request }) => {
        patchedBody = await request.json();
        return HttpResponse.json({
          ...artifact,
          tags: ["new"],
          description: "fresh desc",
        });
      }),
    );

    renderWithProviders(<ArtifactDetail artifactId={ARTIFACT_ID} />);

    const tagsInput = await screen.findByLabelText(/Tags \(comma-separated/);
    await user.clear(tagsInput);
    await user.type(tagsInput, "New, fresh");
    await user.click(screen.getByRole("button", { name: "Save metadata" }));

    await waitFor(() => expect(patchedBody).not.toBeNull());
    expect(patchedBody).toEqual({ description: null, tags: ["New", "fresh"] });
  });
});
