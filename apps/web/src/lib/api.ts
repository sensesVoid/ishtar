import type { z } from "zod";

/** Session-storage key for the local bearer token. */
export const TOKEN_KEY = "ishtar.token";

/** Read the bearer token the shell stores for the current tab session. */
export function getAuthToken(): string {
  return sessionStorage.getItem(TOKEN_KEY) ?? "";
}

/** Persist the bearer token for the current tab session. */
export function setAuthToken(token: string): void {
  sessionStorage.setItem(TOKEN_KEY, token);
}

/** Error thrown for any non-2xx response or schema mismatch. */
export class ApiError extends Error {
  readonly status: number;
  readonly code: string;
  readonly details: unknown;
  /**
   * The upstream `Retry-After` value for rate-limited responses (COR-07),
   * taken from the response header or the error `details`, when supplied.
   */
  readonly retryAfter: string | null;

  constructor(
    status: number,
    code: string,
    message: string,
    details: unknown,
    retryAfter: string | null = null,
  ) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
    this.details = details;
    this.retryAfter = retryAfter ?? retryAfterFromDetails(details);
  }
}

/** Read a `retry_after` string/number out of an error `details` payload. */
function retryAfterFromDetails(details: unknown): string | null {
  if (details == null || typeof details !== "object" || Array.isArray(details)) {
    return null;
  }
  const value = (details as Record<string, unknown>).retry_after;
  if (typeof value === "string" && value.trim() !== "") {
    return value;
  }
  if (typeof value === "number" && Number.isFinite(value)) {
    return String(value);
  }
  return null;
}

/** The `Retry-After` header of a response, when present and non-empty. */
function retryAfterFromResponse(response: Response): string | null {
  const value = response.headers.get("retry-after")?.trim();
  return value ? value : null;
}

interface ErrorBody {
  error?: {
    code?: string;
    message?: string;
    details?: unknown;
  };
}

/**
 * Fetch `/api/v1<path>`, attach the bearer token, parse JSON, and validate the
 * success payload with `schema`. Non-2xx responses throw a typed {@link ApiError}.
 */
export async function apiFetch<T>(
  path: string,
  schema: z.ZodType<T>,
  init: RequestInit = {},
): Promise<T> {
  const headers = new Headers(init.headers);
  const token = getAuthToken();
  if (token) {
    headers.set("Authorization", `Bearer ${token}`);
  }
  // FormData bodies carry their own multipart Content-Type (with boundary);
  // only JSON payloads get the explicit header.
  if (
    init.body != null &&
    !(init.body instanceof FormData) &&
    !headers.has("Content-Type")
  ) {
    headers.set("Content-Type", "application/json");
  }

  const response = await fetch(`/api/v1${path}`, { ...init, headers });
  const text = await response.text();

  let json: unknown;
  if (text.length > 0) {
    try {
      json = JSON.parse(text);
    } catch {
      json = undefined;
    }
  }

  if (!response.ok) {
    const body = (json as ErrorBody | undefined)?.error;
    throw new ApiError(
      response.status,
      body?.code ?? "error",
      body?.message ?? `Request failed with status ${response.status}`,
      body?.details ?? {},
      retryAfterFromResponse(response),
    );
  }

  const parsed = schema.safeParse(json);
  if (!parsed.success) {
    throw new ApiError(
      response.status,
      "invalid_response",
      "Response did not match the expected schema",
      parsed.error.format(),
    );
  }
  return parsed.data;
}

/**
 * Fetch a `/api/v1<path>` endpoint that answers `204 No Content` (for
 * example the chat interrupt endpoint). Throws the same typed
 * {@link ApiError} as {@link apiFetch} on any non-2xx response.
 */
export async function apiFetchEmpty(
  path: string,
  init: RequestInit = {},
): Promise<void> {
  const headers = new Headers(init.headers);
  const token = getAuthToken();
  if (token) {
    headers.set("Authorization", `Bearer ${token}`);
  }
  if (
    init.body != null &&
    !(init.body instanceof FormData) &&
    !headers.has("Content-Type")
  ) {
    headers.set("Content-Type", "application/json");
  }

  const response = await fetch(`/api/v1${path}`, { ...init, headers });
  if (response.ok) {
    return;
  }

  const text = await response.text();
  let json: unknown;
  if (text.length > 0) {
    try {
      json = JSON.parse(text);
    } catch {
      json = undefined;
    }
  }
  const body = (json as ErrorBody | undefined)?.error;
  throw new ApiError(
    response.status,
    body?.code ?? "error",
    body?.message ?? `Request failed with status ${response.status}`,
    body?.details ?? {},
    retryAfterFromResponse(response),
  );
}