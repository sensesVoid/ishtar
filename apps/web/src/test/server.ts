import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

/** MSW server with default handlers; individual tests override with `server.use`. */
export const server = setupServer(
  http.get("/api/v1/projects", () => HttpResponse.json({ items: [] })),
  http.get("/api/v1/health", () => HttpResponse.json({ status: "ok" })),
  // Chat workspace defaults (COR-04); chat tests override with stateful handlers.
  http.get("/api/v1/sessions", () =>
    HttpResponse.json({ items: [], next_cursor: null }),
  ),
  // EXT-01 defaults: improvement history + eval cases (tests override).
  http.get("/api/v1/agents/:id/improvements", () =>
    HttpResponse.json({ items: [], next_cursor: null }),
  ),
  http.get("/api/v1/eval-cases", () =>
    HttpResponse.json({ items: [], next_cursor: null }),
  ),
  http.get("/api/v1/models", () => HttpResponse.json({ items: [], providers: [] })),
  http.get("/api/v1/providers", () => HttpResponse.json({ items: [] })),
  http.get("/api/v1/sessions/:id/messages", () =>
    HttpResponse.json({ items: [], next_cursor: null }),
  ),
  // GUI-06 parse-status report; tests override to capture bodies.
  http.patch("/api/v1/messages/:id/parts/:partId", async ({ request, params }) => {
    const body = (await request.json().catch(() => ({}))) as { parse_status?: string };
    return HttpResponse.json({
      id: params.partId,
      message_id: params.id,
      ordinal: 0,
      part_type: "openui",
      content: {},
      metadata: { parse_status: body.parse_status ?? "ok" },
      created_at: "2026-12-07T10:00:00Z",
    });
  }),
);