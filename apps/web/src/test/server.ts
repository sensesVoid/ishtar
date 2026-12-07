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
  http.get("/api/v1/models", () => HttpResponse.json({ items: [], providers: [] })),
  http.get("/api/v1/providers", () => HttpResponse.json({ items: [] })),
  http.get("/api/v1/sessions/:id/messages", () =>
    HttpResponse.json({ items: [], next_cursor: null }),
  ),
);