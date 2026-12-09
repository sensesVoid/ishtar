import { describe, expect, it } from "vitest";
import { screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { McpPage } from "@/features/integrations/McpPage";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const SERVER_ID = "0192f0c0-0000-7000-8000-0000000000a1";
const AGENT_ID = "0192f0c0-0000-7000-8000-0000000000b1";

function serverRow() {
  return {
    id: SERVER_ID,
    name: "Fake Server",
    transport: "stdio",
    // Hostile: a leaked secret_ref *name* must never be rendered.
    config: {
      command: "node",
      args: ["server.js"],
      env: {
        MY_SECRET: { has_secret_ref: true },
        LEAKED: { secret_ref: "LEAKED-REF-SENTINEL" },
      },
    },
    status: "connected",
    capabilities: {
      server: { name: "fake-external", version: "1.0.0", configured_name: "Fake Server" },
      tools: [
        {
          key: "mcp.fake-server.echo",
          remote_name: "echo",
          title: "Echo",
          description: "Echoes back",
          input_schema: { type: "object", properties: { text: { type: "string" } } },
          output_schema: {},
        },
      ],
      resources: [{ uri: "fake://hello", name: "hello", description: "", mime_type: "text/plain" }],
      prompts: [{ name: "greet", title: "", description: "", arguments: [] }],
    },
    last_error: null,
    version: 2,
    created_at: "2026-12-09T10:00:00Z",
    updated_at: "2026-12-09T10:00:00Z",
  };
}

interface Harness {
  created: Array<Record<string, unknown>>;
  assigned: Array<Record<string, unknown>>;
  tested: number;
}

function installHandlers(): Harness {
  const state = {
    created: [] as Array<Record<string, unknown>>,
    assigned: [] as Array<Record<string, unknown>>,
    tested: 0,
  };
  server.use(
    http.get("/api/v1/mcp/servers", () => HttpResponse.json({ items: [serverRow()] })),
    http.post("/api/v1/mcp/servers", async ({ request }) => {
      state.created.push((await request.json()) as Record<string, unknown>);
      return HttpResponse.json(serverRow(), { status: 201 });
    }),
    http.post("/api/v1/mcp/servers/:id/test", () => {
      state.tested += 1;
      return HttpResponse.json({
        ok: true,
        error_code: null,
        error: null,
        tool_count: 3,
        tools: ["echo", "big", "pwd"],
      });
    }),
    http.post("/api/v1/mcp/servers/:id/assign", async ({ request }) => {
      state.assigned.push((await request.json()) as Record<string, unknown>);
      return HttpResponse.json({
        agent_id: AGENT_ID,
        tool_id: "0192f0c0-0000-7000-8000-0000000000c1",
        tool_key: "mcp.fake-server.echo",
        enabled: true,
      });
    }),
    http.get("/api/v1/agents", () =>
      HttpResponse.json({
        items: [
          {
            id: AGENT_ID,
            name: "Worker One",
            instructions: "Do the work.",
            memory_scope: "project",
            permissions: {},
            limits: {},
            status: "active",
            version: 1,
            skill_ids: [],
            created_at: "2026-12-09T10:00:00Z",
            updated_at: "2026-12-09T10:00:00Z",
          },
        ],
        next_cursor: null,
      }),
    ),
  );
  return state;
}

describe("McpPage", () => {
  it("lists servers and capabilities without rendering secret refs", async () => {
    installHandlers();
    renderWithProviders(<McpPage />);

    expect(await screen.findByText("Fake Server")).toBeInTheDocument();
    expect(screen.getByText("connected")).toBeInTheDocument();

    await userEvent.click(screen.getByRole("button", { name: /capabilities/i }));
    expect((await screen.findAllByText("mcp.fake-server.echo")).length).toBeGreaterThan(0);
    expect(screen.getByText("fake://hello")).toBeInTheDocument();
    expect(screen.getByText("greet")).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("LEAKED-REF-SENTINEL");
  });

  it("tests a server and reports the tool count", async () => {
    const harness = installHandlers();
    renderWithProviders(<McpPage />);
    await screen.findByText("Fake Server");

    await userEvent.click(screen.getByRole("button", { name: /^test$/i }));
    expect(await screen.findByText(/3 tools/i)).toBeInTheDocument();
    expect(harness.tested).toBe(1);
  });

  it("creates a stdio server with env secret_ref objects only", async () => {
    const harness = installHandlers();
    renderWithProviders(<McpPage />);
    await screen.findByText("Fake Server");

    await userEvent.click(screen.getByRole("button", { name: /add server/i }));
    await userEvent.type(screen.getByLabelText(/server name/i), "New Server");
    await userEvent.type(screen.getByLabelText(/command/i), "node");
    await userEvent.type(screen.getByLabelText(/arguments/i), "server.js\n--port 9");
    await userEvent.type(screen.getByLabelText(/environment key/i), "MY_SECRET");
    await userEvent.type(screen.getByLabelText(/secret reference/i), "MY_REF");
    await userEvent.click(screen.getByRole("button", { name: /^create server$/i }));

    await waitFor(() => expect(harness.created).toHaveLength(1));
    expect(harness.created[0]).toEqual({
      name: "New Server",
      transport: "stdio",
      config: {
        command: "node",
        args: ["server.js", "--port 9"],
        env: { MY_SECRET: { secret_ref: "MY_REF" } },
      },
    });
  });

  it("assigns a discovered tool to an agent explicitly", async () => {
    const harness = installHandlers();
    renderWithProviders(<McpPage />);
    await screen.findByText("Fake Server");
    await userEvent.click(screen.getByRole("button", { name: /capabilities/i }));
    await screen.findAllByText("mcp.fake-server.echo");

    // Agent + tool selects live in the assignment shortcut.
    const agentSelect = await screen.findByLabelText(/assign to agent/i);
    await userEvent.selectOptions(agentSelect, AGENT_ID);
    const toolSelect = screen.getByLabelText(/tool to assign/i);
    await userEvent.selectOptions(toolSelect, "mcp.fake-server.echo");
    await userEvent.click(screen.getByRole("button", { name: /assign tool/i }));

    await waitFor(() => expect(harness.assigned).toHaveLength(1));
    expect(harness.assigned[0]).toEqual({
      agent_id: AGENT_ID,
      tool_key: "mcp.fake-server.echo",
    });
  });
});
