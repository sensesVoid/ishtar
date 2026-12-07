import { describe, expect, it } from "vitest";

import { ApiError } from "@/lib/api";
import {
  describeApiError,
  errorInfoFromContent,
  formatRetryAfter,
  presentationForCode,
} from "@/lib/errors";

describe("presentationForCode", () => {
  it("maps provider_unavailable to actionable, retryable copy", () => {
    const presentation = presentationForCode("provider_unavailable");
    expect(presentation.title).toMatch(/unavailable/i);
    expect(presentation.message).toMatch(/OpenCode is running/);
    expect(presentation.retryable).toBe(true);
  });

  it("maps gateway_timeout and model_not_found", () => {
    expect(presentationForCode("gateway_timeout").retryable).toBe(true);
    const missing = presentationForCode("model_not_found");
    expect(missing.title).toMatch(/model not found/i);
    expect(missing.retryable).toBe(false);
  });

  it("appends a formatted retry-after hint for rate_limited", () => {
    const presentation = presentationForCode("rate_limited", { retryAfter: "7" });
    expect(presentation.message).toContain("Try again in 7 seconds.");
    expect(presentation.retryAfter).toBe("7");
    expect(presentation.retryable).toBe(true);
  });

  it("falls back to the server message for unknown codes", () => {
    const presentation = presentationForCode("weird_code", { serverMessage: "server said no" });
    expect(presentation.code).toBe("weird_code");
    expect(presentation.message).toBe("server said no");
  });
});

describe("formatRetryAfter", () => {
  it("formats delay-seconds and passes HTTP-dates through", () => {
    expect(formatRetryAfter("1")).toBe("1 second");
    expect(formatRetryAfter(" 7 ")).toBe("7 seconds");
    expect(formatRetryAfter("Wed, 21 Oct 2015 07:28:00 GMT")).toBe(
      "Wed, 21 Oct 2015 07:28:00 GMT",
    );
    expect(formatRetryAfter(null)).toBeNull();
    expect(formatRetryAfter("")).toBeNull();
  });
});

describe("describeApiError", () => {
  it("uses the stable code and retryAfter carried by ApiError", () => {
    const error = new ApiError(429, "rate_limited", "slow down", { retry_after: "7" });
    expect(error.retryAfter).toBe("7");
    const presentation = describeApiError(error);
    expect(presentation.code).toBe("rate_limited");
    expect(presentation.message).toContain("7 seconds");
  });

  it("keeps the 502 marker for bad_gateway", () => {
    const error = new ApiError(502, "bad_gateway", "upstream exploded", {});
    const presentation = describeApiError(error);
    expect(presentation.title).toContain("502");
    expect(presentation.retryable).toBe(true);
  });

  it("falls back to an Error's message and to the supplied fallback", () => {
    expect(describeApiError(new Error("boom")).message).toBe("boom");
    expect(describeApiError(undefined, "nope").message).toBe("nope");
    expect(describeApiError("nope").message).toBe("The request failed.");
  });
});

describe("errorInfoFromContent", () => {
  it("reads code, retry_after and message from a persisted error part", () => {
    expect(
      errorInfoFromContent({ code: "rate_limited", retry_after: "7", message: "slow down" }),
    ).toEqual({ code: "rate_limited", retryAfter: "7", message: "slow down" });
    expect(errorInfoFromContent({ error: "boom" })).toEqual({
      code: null,
      retryAfter: null,
      message: "boom",
    });
    expect(errorInfoFromContent(null).code).toBeNull();
  });
});
