import { describe, expect, it } from "vitest";
import { fireEvent, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { ConnectionsPage } from "@/features/settings/ConnectionsPage";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";

const CONN_ID = "0192f0c0-0000-7000-8000-0000000000c2";
const SECRET_REF = "0192f0c0-0000-7000-8000-0000000000c3";

function connectionRow(overrides: Record<string, unknown> = {}) {
  return {
    id: CONN_ID,
    provider: "http",
    name: "hook",
    config: { url: "https://example.com/hook" },
    secret_configured: true,
    status: "disabled",
    health: {
      checked_at: "2026-12-10T10:00:00Z",
      ok: true,
      status_code: 200,
      error: null,
    },
    created_at: "2026-12-10T09:00:00Z",
    updated_at: "2026-12-10T09:30:00Z",
    // Hostile extras: neither secret references, ciphertext, nor
    // plaintext may ever be rendered.
    secret_ref: SECRET_REF,
    secret_ref_id: SECRET_REF,
    ciphertext: "CIPHERTEXT-SENTINEL",
    nonce: "NONCE-SENTINEL",
    secret: "PLAINTEXT-SENTINEL",
    ...overrides,
  };
}

interface Harness {
  created: Array<Record<string, unknown>>;
  updated: Array<{ id: string; body: Record<string, unknown> }>;
  tested: string[];
  removed: string[];
}

function installHandlers(): Harness {
  const state: Harness = { created: [], updated: [], tested: [], removed: [] };
  server.use(
    http.get("/api/v1/connections", () =>
      HttpResponse.json({ items: [connectionRow()] }),
    ),
    http.post("/api/v1/connections", async ({ request }) => {
      state.created.push((await request.json()) as Record<string, unknown>);
      return HttpResponse.json(connectionRow(), { status: 201 });
    }),
    http.put("/api/v1/connections/:id", async ({ params, request }) => {
      state.updated.push({
        id: String(params.id),
        body: (await request.json()) as Record<string, unknown>,
      });
      return HttpResponse.json(connectionRow({ status: "connected" }));
    }),
    http.post("/api/v1/connections/:id/test", ({ params }) => {
      state.tested.push(String(params.id));
      return HttpResponse.json(
        connectionRow({
          status: "connected",
          health: { checked_at: "2026-12-10T11:00:00Z", ok: true, status_code: 200, error: null },
        }),
      );
    }),
    http.delete("/api/v1/connections/:id", ({ params }) => {
      state.removed.push(String(params.id));
      return new HttpResponse(null, { status: 204 });
    }),
  );
  return state;
}

describe("ConnectionsPage", () => {
  it("lists connections with allowlisted fields only (no secret material)", async () => {
    installHandlers();
    renderWithProviders(<ConnectionsPage />);

    expect(await screen.findByText("hook")).toBeInTheDocument();
    expect(screen.getAllByText(/http/).length).toBeGreaterThan(0);
    expect(screen.getByText("disabled")).toBeInTheDocument();
    expect(screen.getByText(/secret configured/i)).toBeInTheDocument();
    expect(screen.getByText(/health: ok \(200\)/i)).toBeInTheDocument();
    const text = document.body.textContent ?? "";
    expect(text).not.toContain("CIPHERTEXT-SENTINEL");
    expect(text).not.toContain("NONCE-SENTINEL");
    expect(text).not.toContain("PLAINTEXT-SENTINEL");
    expect(text).not.toContain(SECRET_REF);
    expect(text).not.toContain("secret_ref");
    expect(text).not.toContain("ciphertext");
    // The secret input starts (and stays) empty — never prefilled.
    const secretInput = screen.getByLabelText(/secret \(optional\)/i);
    expect(secretInput).toHaveAttribute("type", "password");
    expect((secretInput as HTMLInputElement).value).toBe("");
  });

  it("creates a connection posting provider/name/config/secret once", async () => {
    const harness = installHandlers();
    renderWithProviders(<ConnectionsPage />);
    await screen.findByText("hook");

    await userEvent.type(screen.getByLabelText(/^provider$/i), "http");
    await userEvent.type(screen.getByLabelText(/^name$/i), "outgoing");
    fireEvent.change(screen.getByLabelText(/config \(json\)/i), {
      target: { value: '{"url":"https://example.com/x"}' },
    });
    await userEvent.type(
      screen.getByLabelText(/secret \(optional\)/i),
      "typed-secret-value",
    );
    await userEvent.click(screen.getByRole("button", { name: /add connection/i }));

    await waitFor(() => expect(harness.created).toHaveLength(1));
    expect(harness.created[0]).toEqual({
      provider: "http",
      name: "outgoing",
      config: { url: "https://example.com/x" },
      secret: "typed-secret-value",
    });
    // The typed secret is cleared from the form after submit.
    await waitFor(() =>
      expect(
        (screen.getByLabelText(/secret \(optional\)/i) as HTMLInputElement).value,
      ).toBe(""),
    );
  });

  it("tests a connection and shows the new health status", async () => {
    const harness = installHandlers();
    renderWithProviders(<ConnectionsPage />);
    await screen.findByText("hook");

    await userEvent.click(screen.getByRole("button", { name: /^test$/i }));
    await waitFor(() => expect(harness.tested).toEqual([CONN_ID]));
    expect(await screen.findByText("connected")).toBeInTheDocument();
  });

  it("rotates the secret from edit (PUT) and removes the connection", async () => {
    const harness = installHandlers();
    renderWithProviders(<ConnectionsPage />);
    await screen.findByText("hook");

    await userEvent.click(screen.getByRole("button", { name: /^edit$/i }));
    const rotateInput = await screen.findByLabelText(/new secret/i);
    expect((rotateInput as HTMLInputElement).value).toBe("");
    await userEvent.type(rotateInput, "rotated-secret-value");
    await userEvent.click(screen.getByRole("button", { name: /save connection/i }));

    await waitFor(() => expect(harness.updated).toHaveLength(1));
    expect(harness.updated[0].id).toBe(CONN_ID);
    expect(harness.updated[0].body.secret).toBe("rotated-secret-value");

    // Removing the connection deletes it server-side.
    await userEvent.click(screen.getByRole("button", { name: /remove/i }));
    await waitFor(() => expect(harness.removed).toEqual([CONN_ID]));
  });

  it("never renders secret-shaped config keys, even in the edit draft", async () => {
    // Important-1 regression: config keys secret_ref / ciphertext /
    // nonce / master_key (and nested variants) must be scrubbed
    // before rendering, including the edit-form JSON draft.
    server.use(
      http.get("/api/v1/connections", () =>
        HttpResponse.json({
          items: [
            connectionRow({
              config: {
                url: "https://example.com/hook",
                secret_ref: "SREF-SENTINEL",
                ciphertext: "CT-SENTINEL",
                nonce: "NONCE-SENTINEL",
                master_key: "MK-SENTINEL",
                nested: { ciphertext: "NESTED-CT-SENTINEL", keep: 1 },
              },
            }),
          ],
        }),
      ),
    );
    renderWithProviders(<ConnectionsPage />);
    await screen.findByText("hook");

    await userEvent.click(screen.getByRole("button", { name: /^edit$/i }));
    const draft = await screen.findByLabelText(/edit config/i);
    const draftText = (draft as HTMLTextAreaElement).value;
    expect(draftText).toContain("https://example.com/hook");
    expect(draftText).toContain('"keep": 1');
    for (const leaked of [
      "SREF-SENTINEL",
      "CT-SENTINEL",
      "NONCE-SENTINEL",
      "MK-SENTINEL",
      "NESTED-CT-SENTINEL",
      "secret_ref",
      "ciphertext",
      "nonce",
      "master_key",
    ]) {
      expect(draftText).not.toContain(leaked);
      expect(document.body.textContent ?? "").not.toContain(leaked);
    }
    // The configured-secret indicator is unaffected by scrubbing.
    expect(screen.getByText(/secret configured/i)).toBeInTheDocument();
  });
});
