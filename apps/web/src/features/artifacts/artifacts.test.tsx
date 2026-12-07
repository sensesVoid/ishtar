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

import { ArtifactList } from "@/features/artifacts/ArtifactList";
import { ArtifactPreview } from "@/features/artifacts/ArtifactPreview";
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
