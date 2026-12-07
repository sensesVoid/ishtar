import { ApiError } from "@/lib/api";

/**
 * Typed mapping from stable API error codes to actionable UI copy
 * (COR-07). The API maps every gateway failure onto a stable code
 * (`provider_unavailable`, `rate_limited`, …); this module turns a code —
 * carried by a live {@link ApiError} or persisted on a failed message's
 * error part — into a human message, a retry hint, and whether an
 * immediate retry makes sense.
 */
export interface ErrorPresentation {
  /** Stable machine code (`provider_unavailable`, …) or `"error"`. */
  code: string;
  /** Short headline for the banner. */
  title: string;
  /** Actionable explanation shown under the headline. */
  message: string;
  /** Upstream `Retry-After` value, when supplied. */
  retryAfter: string | null;
  /** Whether re-sending the same request could plausibly succeed. */
  retryable: boolean;
}

interface CodeCopy {
  title: string;
  message: string;
  retryable: boolean;
}

const CODE_COPY: Record<string, CodeCopy> = {
  provider_unavailable: {
    title: "Model provider unavailable",
    message:
      "The model provider could not be reached. Make sure OpenCode is running, then try again.",
    retryable: true,
  },
  gateway_timeout: {
    title: "Model gateway timed out",
    message:
      "The gateway did not answer in time. The request may still have been received — retry to send it again.",
    retryable: true,
  },
  gateway_unauthorized: {
    title: "Gateway authorization failed",
    message:
      "ISHTAR could not authenticate to the model gateway. Check the OpenCode server credentials, then retry.",
    retryable: false,
  },
  model_not_found: {
    title: "Model not found",
    message:
      "That model is not available from the gateway. Pick another model and send again.",
    retryable: false,
  },
  rate_limited: {
    title: "Rate limited",
    message: "The model provider is rate-limiting requests right now.",
    retryable: true,
  },
  session_busy: {
    title: "Session is busy",
    message:
      "This session already has a message in flight. Wait for it to finish, or stop it, before sending another.",
    retryable: false,
  },
  bad_gateway: {
    title: "Model gateway error (502)",
    message:
      "The gateway returned an upstream error. Wait a moment and retry; if it keeps happening, check that OpenCode is healthy.",
    retryable: true,
  },
  service_unavailable: {
    title: "Service unavailable",
    message: "The service is temporarily unavailable. Wait a moment and try again.",
    retryable: true,
  },
  conflict: {
    title: "Request conflict",
    message: "This request conflicts with the session's current state. Refresh and try again.",
    retryable: false,
  },
  unauthorized: {
    title: "Not authorized",
    message: "Your session token was rejected. Reload the page and sign in again.",
    retryable: false,
  },
  validation_error: {
    title: "Invalid request",
    message: "Check the message and model selection, then try again.",
    retryable: false,
  },
};

/**
 * Format a `Retry-After` value for display: delay-seconds become
 * "7 seconds", an HTTP-date is shown as-is.
 */
export function formatRetryAfter(retryAfter: string | null | undefined): string | null {
  const value = retryAfter?.trim();
  if (!value) {
    return null;
  }
  if (/^\d+$/.test(value)) {
    const seconds = Number(value);
    return seconds === 1 ? "1 second" : `${seconds} seconds`;
  }
  return value;
}

/** Presentation for one stable code, with an optional server message fallback. */
export function presentationForCode(
  code: string,
  options: { retryAfter?: string | null; serverMessage?: string } = {},
): ErrorPresentation {
  const copy = CODE_COPY[code];
  const retryAfter = options.retryAfter ?? null;
  if (!copy) {
    return {
      code,
      title: "Something went wrong",
      message: options.serverMessage?.trim() ? options.serverMessage : "The request failed.",
      retryAfter,
      retryable: true,
    };
  }
  const hint = formatRetryAfter(retryAfter);
  return {
    code,
    title: copy.title,
    message: hint ? `${copy.message} Try again in ${hint}.` : copy.message,
    retryAfter,
    retryable: copy.retryable,
  };
}

/** Extract `{code, retryAfter}` from an unknown error-part content value. */
export function errorInfoFromContent(content: unknown): {
  code: string | null;
  retryAfter: string | null;
  message: string | null;
} {
  if (content == null || typeof content !== "object" || Array.isArray(content)) {
    return { code: null, retryAfter: null, message: typeof content === "string" ? content : null };
  }
  const record = content as Record<string, unknown>;
  const code = typeof record.code === "string" && record.code !== "" ? record.code : null;
  const rawRetry = record.retry_after;
  const retryAfter =
    typeof rawRetry === "string" && rawRetry.trim() !== ""
      ? rawRetry
      : typeof rawRetry === "number" && Number.isFinite(rawRetry)
        ? String(rawRetry)
        : null;
  const message =
    typeof record.message === "string" && record.message !== ""
      ? record.message
      : typeof record.error === "string" && record.error !== ""
        ? record.error
        : null;
  return { code, retryAfter, message };
}

/**
 * Describe any thrown error for display: known stable codes get actionable
 * copy (plus the retry hint), everything else falls back to the server's
 * own message.
 */
export function describeApiError(error: unknown, fallback = "The request failed."): ErrorPresentation {
  if (error instanceof ApiError) {
    return presentationForCode(error.code, {
      retryAfter: error.retryAfter,
      serverMessage: error.message || undefined,
    });
  }
  if (error instanceof Error && error.message.trim() !== "") {
    return {
      code: "error",
      title: "Something went wrong",
      message: error.message,
      retryAfter: null,
      retryable: true,
    };
  }
  return {
    code: "error",
    title: "Something went wrong",
    message: fallback,
    retryAfter: null,
    retryable: true,
  };
}
