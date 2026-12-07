import { http, HttpResponse } from "msw";
import { setupServer } from "msw/node";

/** MSW server with default handlers; individual tests override with `server.use`. */
export const server = setupServer(
  http.get("/api/v1/projects", () => HttpResponse.json({ items: [] })),
  http.get("/api/v1/health", () => HttpResponse.json({ status: "ok" })),
);