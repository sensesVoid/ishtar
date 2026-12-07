import { describe, expect, it } from "vitest";
import { act, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { Route, Routes } from "react-router-dom";

import { ProjectDetailPage } from "@/features/projects/ProjectDetailPage";
import type { Session } from "@/features/chat/types";
import type { Project } from "@/lib/schemas";
import { emitTestEvent } from "@/test/mock-event-source";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const PROJECT_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const SESSION_ID = "0192f0c0-0000-7000-8000-0000000000aa";

const project: Project = {
  id: PROJECT_ID,
  name: "Q1 Research",
  description: "Quarterly research",
  instructions: "Cite sources.",
  status: "active",
  metadata: {},
  created_at: "2026-12-07T09:00:00Z",
  updated_at: "2026-12-07T09:00:00Z",
  archived_at: null,
};

const artifact = {
  id: "0192f0c0-0000-7000-8000-0000000000b1",
  project_id: PROJECT_ID,
  name: "research-notes.txt",
  kind: "text",
  mime: "text/plain",
  size: 15,
  sha256: "fe6ad633adbe0867d26cd0620978e74f605dc53d853cee4ff111b11a54ee4954",
  current_version: 1,
  created_by: "user",
  created_at: "2026-12-07T09:00:00Z",
  updated_at: "2026-12-07T09:00:00Z",
  deleted_at: null,
};

const session: Session = {
  id: SESSION_ID,
  project_id: PROJECT_ID,
  title: "Research chat",
  opencode_session_id: "ses_fake_1",
  model_provider: "opencode",
  model_id: "gpt-5",
  status: "active",
  metadata: {},
  last_error: null,
  last_message_at: null,
  created_at: "2026-12-07T09:00:00Z",
  updated_at: "2026-12-07T09:00:00Z",
  archived_at: null,
};

/** Install a fake of the COR-05 project endpoints; returns the captured calls. */
function installFake() {
  const calls = {
    patches: [] as Array<Record<string, unknown>>,
    deletes: 0,
    current: { ...project },
  };

  server.use(
    http.get(`/api/v1/projects/${PROJECT_ID}`, () => HttpResponse.json(calls.current)),
    http.get(`/api/v1/projects/${PROJECT_ID}/sessions`, () =>
      HttpResponse.json({ items: [session], next_cursor: null }),
    ),
    http.get(`/api/v1/projects/${PROJECT_ID}/artifacts`, () =>
      HttpResponse.json({ items: [artifact], next_cursor: null }),
    ),
    http.patch(`/api/v1/projects/${PROJECT_ID}`, async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      calls.patches.push(body);
      calls.current = {
        ...calls.current,
        name: String(body.name ?? calls.current.name),
        description:
          body.description === null
            ? null
            : String(body.description ?? calls.current.description ?? ""),
        instructions: String(body.instructions ?? calls.current.instructions),
        updated_at: "2026-12-07T10:00:00Z",
      };
      return HttpResponse.json(calls.current);
    }),
    http.delete(`/api/v1/projects/${PROJECT_ID}`, () => {
      calls.deletes += 1;
      calls.current = {
        ...calls.current,
        status: "archived",
        archived_at: "2026-12-07T11:00:00Z",
        updated_at: "2026-12-07T11:00:00Z",
      };
      return HttpResponse.json(calls.current);
    }),
  );
  return calls;
}

function renderDetail() {
  return renderWithProviders(
    <Routes>
      <Route path="/projects/:projectId" element={<ProjectDetailPage />} />
    </Routes>,
    { route: `/projects/${PROJECT_ID}` },
  );
}

describe("ProjectDetailPage", () => {
  it("shows instructions and sessions, saves settings, and archives the project", async () => {
    const user = userEvent.setup();
    const calls = installFake();
    renderDetail();

    // Instructions from the project are presented in the settings form.
    const instructions = await screen.findByLabelText("Instructions");
    expect(instructions).toHaveValue("Cite sources.");
    expect(screen.getByLabelText("Name")).toHaveValue("Q1 Research");

    // Sessions and the project's artifacts render (COR-06).
    expect(screen.getByRole("link", { name: "Research chat" })).toHaveAttribute(
      "href",
      `/chat/${SESSION_ID}`,
    );
    expect(await screen.findByText("research-notes.txt")).toBeVisible();
    expect(screen.getByLabelText("Upload artifact")).toBeInTheDocument();

    // A live project event shows up in recent events.
    await act(async () => {
      emitTestEvent({
        id: "0192f0c0-0000-7000-8000-0000000000e1",
        seq: 1,
        type: "project.updated",
        occurred_at: new Date().toISOString(),
        aggregate: { type: "project", id: PROJECT_ID },
        data: { id: PROJECT_ID, name: "Q1 Research" },
      });
    });
    expect(await screen.findByText("project.updated")).toBeVisible();

    // Editing instructions PATCHes the new value.
    await user.clear(instructions);
    await user.type(instructions, "Be terse and cite sources.");
    await user.click(screen.getByRole("button", { name: "Save settings" }));

    await waitFor(() => expect(calls.patches).toHaveLength(1));
    expect(calls.patches[0]).toEqual(
      expect.objectContaining({
        name: "Q1 Research",
        instructions: "Be terse and cite sources.",
      }),
    );
    expect(await screen.findByLabelText("Instructions")).toHaveValue(
      "Be terse and cite sources.",
    );

    // Archiving asks for confirmation, then DELETEs and shows archived.
    await user.click(screen.getByRole("button", { name: "Archive project" }));
    await user.click(screen.getByRole("button", { name: "Confirm archive" }));

    await waitFor(() => expect(calls.deletes).toBe(1));
    expect(await screen.findByText("archived")).toBeVisible();
    // Sessions remain listed (readable) after the archive.
    expect(screen.getByRole("link", { name: "Research chat" })).toBeVisible();
  });
});
