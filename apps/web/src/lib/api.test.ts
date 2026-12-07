import { beforeEach, describe, expect, it } from "vitest";
import { http, HttpResponse } from "msw";

import { apiFetch, setAuthToken } from "@/lib/api";
import { projectSchema } from "@/lib/schemas";
import { listProjects } from "@/features/projects/api";
import { server } from "@/test/server";

beforeEach(() => {
  setAuthToken("test-token");
});

describe("apiFetch", () => {
  it("throws a typed ApiError with code and details", async () => {
    server.use(
      http.post("/api/v1/projects", () =>
        HttpResponse.json(
          {
            error: {
              code: "validation_error",
              message: "bad",
              details: { field: "name" },
            },
          },
          { status: 422 },
        ),
      ),
    );

    await expect(
      apiFetch("/projects", projectSchema, { method: "POST", body: "{}" }),
    ).rejects.toMatchObject({ status: 422, code: "validation_error" });
  });

  it("captures Retry-After (header first, then details) on ApiError", async () => {
    server.use(
      http.post("/api/v1/projects", () =>
        HttpResponse.json(
          {
            error: {
              code: "rate_limited",
              message: "slow down",
              details: { retry_after: "7" },
            },
          },
          { status: 429, headers: { "Retry-After": "7" } },
        ),
      ),
    );

    await expect(
      apiFetch("/projects", projectSchema, { method: "POST", body: "{}" }),
    ).rejects.toMatchObject({ status: 429, code: "rate_limited", retryAfter: "7" });
  });

  it("sends the bearer token", async () => {
    let auth = "";
    server.use(
      http.get("/api/v1/projects", ({ request }) => {
        auth = request.headers.get("authorization") ?? "";
        return HttpResponse.json({ items: [] });
      }),
    );

    await listProjects();

    expect(auth).toBe("Bearer test-token");
  });
});