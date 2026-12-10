import { describe, expect, it } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { PluginsPage } from "@/features/integrations/PluginsPage";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const PLUGIN_ID = "0192f0c0-0000-7000-8000-0000000000c1";

function pluginRow(overrides: Record<string, unknown> = {}) {
  return {
    id: PLUGIN_ID,
    key: "com.example.csv-tools",
    version: "0.1.0",
    name: "CSV Tools",
    description: "Summarizes CSV text.",
    status: "installed",
    checksum: "a".repeat(64),
    checksum_algorithm: "sha256",
    config: { row_limit: 5 },
    config_schema: { type: "object" },
    // Hostile extras: neither bundle paths nor secret-shaped
    // fields may ever be rendered.
    bundle_path: "C:\\secret\\BUNDLE-PATH-SENTINEL",
    tools: [
      {
        key: "plugin.com-example-csv-tools.csv-summarize",
        remote_key: "csv.summarize",
      },
    ],
    row_version: 1,
    last_error: null,
    installed_at: "2026-12-10T10:00:00Z",
    ...overrides,
  };
}

interface Harness {
  discovered: string[];
  installed: Array<Record<string, unknown>>;
  configured: Array<Record<string, unknown>>;
  enabled: number;
}

function installHandlers(): Harness {
  const state: Harness = { discovered: [], installed: [], configured: [], enabled: 0 };
  server.use(
    http.get("/api/v1/plugins", () =>
      HttpResponse.json({ items: [pluginRow()] }),
    ),
    http.post("/api/v1/plugins/discover", async ({ request }) => {
      const body = (await request.json()) as { source_dir: string };
      state.discovered.push(body.source_dir);
      return HttpResponse.json(pluginRow({ status: "discovered" }));
    }),
    http.post("/api/v1/plugins/install", async ({ request }) => {
      state.installed.push((await request.json()) as Record<string, unknown>);
      return HttpResponse.json(pluginRow(), { status: 201 });
    }),
    http.post("/api/v1/plugins/:id/configure", async ({ request }) => {
      state.configured.push((await request.json()) as Record<string, unknown>);
      return HttpResponse.json(pluginRow({ status: "configured", row_version: 2 }));
    }),
    http.post("/api/v1/plugins/:id/enable", () => {
      state.enabled += 1;
      return HttpResponse.json(pluginRow({ status: "enabled" }));
    }),
    http.get("/api/v1/plugins/:id/capabilities", () =>
      HttpResponse.json({
        tools: [
          {
            key: "plugin.com-example-csv-tools.csv-summarize",
            remote_key: "csv.summarize",
          },
        ],
        permissions: { filesystem: "none", network: "none" },
      }),
    ),
  );
  return state;
}

describe("PluginsPage", () => {
  it("lists plugins with allowlisted fields only (no bundle path)", async () => {
    installHandlers();
    renderWithProviders(<PluginsPage />);

    expect(await screen.findByText("CSV Tools")).toBeInTheDocument();
    expect(screen.getByText("installed")).toBeInTheDocument();
    expect(screen.getByText(/com\.example\.csv-tools@0\.1\.0/)).toBeInTheDocument();
    expect(
      screen.getAllByText("plugin.com-example-csv-tools.csv-summarize").length,
    ).toBeGreaterThan(0);
    expect(screen.getByText(/filesystem: none/)).toBeInTheDocument();
    expect(screen.getByText(/network: none/)).toBeInTheDocument();
    expect(document.body.textContent).not.toContain("BUNDLE-PATH-SENTINEL");
    expect(document.body.textContent).not.toContain("bundle_path");
    // Checksum is abbreviated, never the full digest in the card.
    expect(document.body.textContent).not.toContain("a".repeat(64));
  });

  it("discovers and installs from a local bundle path", async () => {
    const harness = installHandlers();
    renderWithProviders(<PluginsPage />);
    await screen.findByText("CSV Tools");

    await userEvent.type(
      screen.getByLabelText(/bundle directory/i),
      "C:\\bundles\\csv-tools",
    );
    await userEvent.click(screen.getByRole("button", { name: /^discover$/i }));
    await waitFor(() => expect(harness.discovered).toHaveLength(1));
    expect(harness.discovered[0]).toBe("C:\\bundles\\csv-tools");

    await userEvent.click(screen.getByRole("button", { name: /^install$/i }));
    await waitFor(() => expect(harness.installed).toHaveLength(1));
    expect(harness.installed[0]).toEqual({ source_dir: "C:\\bundles\\csv-tools" });
  });

  it("configures with the JSON draft and expected version", async () => {
    const harness = installHandlers();
    renderWithProviders(<PluginsPage />);
    await screen.findByText("CSV Tools");

    await userEvent.click(screen.getByRole("button", { name: /^configure$/i }));
    const draft = await screen.findByLabelText(/plugin config/i);
    fireEvent.change(draft, { target: { value: '{"row_limit": 9}' } });
    await userEvent.click(screen.getByRole("button", { name: /save config/i }));

    await waitFor(() => expect(harness.configured).toHaveLength(1));
    expect(harness.configured[0]).toEqual({
      config: { row_limit: 9 },
      expected_version: 1,
    });
  });

  it("enables a plugin (registration only — copy says no assignment)", async () => {
    const harness = installHandlers();
    renderWithProviders(<PluginsPage />);
    await screen.findByText("CSV Tools");

    expect(screen.getByText(/does not assign them to any agent/i)).toBeInTheDocument();
    await userEvent.click(screen.getByRole("button", { name: /^enable$/i }));
    await waitFor(() => expect(harness.enabled).toBe(1));
  });
});
