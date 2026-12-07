import { act, render, renderHook, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setAuthToken } from "@/lib/api";

import { GenerativeMessage } from "./GenerativeMessage";
import { REGISTRY_HASH } from "./library";
import {
  GenerativeActionError,
  createGenerativeActionHandler,
  dispatchGenerativeAction,
  useAction,
} from "./use-action";

const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000d1";

const buttonSource = [
  'root = Stack([btn], "md")',
  'btn = Button("Refresh", @RefreshData("projects.summary"))',
].join("\n");

const formSource = [
  'root = Stack([form], "md")',
  'form = Form("project-form", [{name: "title", label: "Title", kind: "text", required: true}, {name: "count", label: "Count", kind: "number"}], @SubmitForm("project-form", {}))',
].join("\n");

/** Mock global fetch with one queued JSON response; returns the spy. */
function mockFetchJson(status: number, body: unknown, headers: Record<string, string> = {}) {
  const fetchMock = vi.fn(async () => {
    return new Response(JSON.stringify(body), {
      status,
      headers: { "content-type": "application/json", ...headers },
    });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

function errorBody(code: string, message: string, details: unknown = {}) {
  return { error: { code, message, details, request_id: "req-test" } };
}

beforeEach(() => {
  setAuthToken("test-token");
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("GUI-04 dispatchGenerativeAction", () => {
  it("posts message id, registry hash, action and args, and returns the result", async () => {
    const fetchMock = mockFetchJson(200, {
      status: "ok",
      result: { rows: [{ name: "alpha" }], count: 1 },
    });

    const result = await dispatchGenerativeAction({
      messageId: MESSAGE_ID,
      action: "FilterTable",
      params: { tableId: "t1", column: "region", value: "EMEA" },
    });

    expect(result).toMatchObject({ count: 1 });
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [url, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(url).toBe("/api/v1/generative/actions");
    expect(init.method).toBe("POST");
    expect(JSON.parse(String(init.body))).toEqual({
      message_id: MESSAGE_ID,
      registry_hash: REGISTRY_HASH,
      action: "FilterTable",
      args: { tableId: "t1", column: "region", value: "EMEA" },
    });
    expect(new Headers(init.headers).get("authorization")).toBe("Bearer test-token");
  });

  it("refuses to dispatch without a message id", async () => {
    const fetchMock = mockFetchJson(200, { status: "ok", result: {} });

    await expect(
      dispatchGenerativeAction({ messageId: undefined, action: "RefreshData", params: { queryId: "projects.summary" } }),
    ).rejects.toMatchObject({ code: "missing_message_id" });
    expect(fetchMock).not.toHaveBeenCalled();
  });

  it("refuses actions outside the registry", async () => {
    const fetchMock = mockFetchJson(200, { status: "ok", result: {} });

    await expect(
      dispatchGenerativeAction({ messageId: MESSAGE_ID, action: "DropEverything", params: {} }),
    ).rejects.toMatchObject({ code: "unknown_action" });
    expect(fetchMock).not.toHaveBeenCalled();
  });
});

describe("GUI-04 useAction hook", () => {
  it("surfaces 422 invalid_action_args with its JSON path", async () => {
    mockFetchJson(
      422,
      errorBody("invalid_action_args", "invalid action arguments at $.queryId: unknown query", {
        path: "$.queryId",
        message: "unknown query 'users.list'",
      }),
    );
    const { result } = renderHook(() => useAction(MESSAGE_ID));

    let caught: unknown;
    await act(async () => {
      try {
        await result.current.dispatch("RefreshData", { queryId: "users.list" });
      } catch (error) {
        caught = error;
      }
    });
    expect(caught).toBeInstanceOf(GenerativeActionError);

    expect(result.current.error).toMatchObject({
      code: "invalid_action_args",
      status: 422,
      path: "$.queryId",
    });
    expect(result.current.pending).toBe(false);
  });

  it("surfaces 409 registry_version_mismatch", async () => {
    mockFetchJson(
      409,
      errorBody("registry_version_mismatch", "registry version mismatch", {
        expected: REGISTRY_HASH,
        actual: "sha256:stale",
      }),
    );
    const { result } = renderHook(() => useAction(MESSAGE_ID));

    let caught: unknown;
    await act(async () => {
      try {
        await result.current.dispatch("FilterTable", { tableId: "t1", column: "r", value: "x" });
      } catch (error) {
        caught = error;
      }
    });
    expect(caught).toMatchObject({ code: "registry_version_mismatch", status: 409 });
    expect(result.current.error?.code).toBe("registry_version_mismatch");
  });

  it("surfaces 429 rate limiting with retry-after", async () => {
    mockFetchJson(
      429,
      errorBody("rate_limited", "too many generative actions for this session", {
        retry_after: "60",
        limit: 30,
      }),
      { "retry-after": "60" },
    );
    const { result } = renderHook(() => useAction(MESSAGE_ID));

    let caught: unknown;
    await act(async () => {
      try {
        await result.current.dispatch("RefreshData", { queryId: "projects.summary" });
      } catch (error) {
        caught = error;
      }
    });
    expect(caught).toMatchObject({ code: "rate_limited", status: 429, retryAfter: "60" });
  });

  it("dispatchEvent ignores builtin (non-registry) events without fetching", async () => {
    const fetchMock = mockFetchJson(200, { status: "ok", result: {} });
    const { result } = renderHook(() => useAction(MESSAGE_ID));

    await act(async () => {
      await result.current.dispatchEvent({
        type: "continue_conversation",
        params: {},
        humanFriendlyMessage: "Tell me more",
      } as never);
    });

    expect(fetchMock).not.toHaveBeenCalled();
    expect(result.current.error).toBeNull();
  });

  it("stores the result of a successful dispatch", async () => {
    mockFetchJson(200, { status: "ok", result: { queryId: "projects.summary", count: 2 } });
    const { result } = renderHook(() => useAction(MESSAGE_ID));

    await act(async () => {
      await result.current.dispatch("RefreshData", { queryId: "projects.summary" });
    });

    expect(result.current.result).toMatchObject({ count: 2 });
    expect(result.current.error).toBeNull();
  });
});

describe("GUI-04 createGenerativeActionHandler", () => {
  it("dispatches renderer events with the threaded message id", async () => {
    const fetchMock = mockFetchJson(200, { status: "ok", result: { count: 0 } });
    const onResult = vi.fn();
    const handler = createGenerativeActionHandler(MESSAGE_ID, { onResult });

    handler(MESSAGE_ID, {
      type: "RefreshData",
      params: { queryId: "projects.summary" },
      humanFriendlyMessage: "Refresh",
    } as never);

    await waitFor(() => expect(onResult).toHaveBeenCalled());
    expect(fetchMock).toHaveBeenCalledTimes(1);
    const [, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    const body = JSON.parse(String(init.body)) as { message_id: string; action: string };
    expect(body.message_id).toBe(MESSAGE_ID);
    expect(body.action).toBe("RefreshData");
  });

  it("reports failures through onError instead of throwing", async () => {
    mockFetchJson(
      422,
      errorBody("unknown_action", "unknown action: Nope", { action: "Nope" }),
    );
    const onError = vi.fn();
    const handler = createGenerativeActionHandler(MESSAGE_ID, { onError });

    handler(undefined, {
      type: "RefreshData",
      params: { queryId: "projects.summary" },
      humanFriendlyMessage: "Refresh",
    } as never);

    await waitFor(() => expect(onError).toHaveBeenCalled());
    expect(onError.mock.calls[0][0]).toMatchObject({ code: "unknown_action" });
  });
});

describe("GUI-04 Button and Form wiring through GenerativeMessage", () => {
  it("clicking a Button with a RefreshData action fires onAction", async () => {
    const onAction = vi.fn();
    const user = userEvent.setup();
    render(
      <GenerativeMessage
        response={buttonSource}
        isStreaming={false}
        messageId={MESSAGE_ID}
        onAction={onAction}
        throttleMs={0}
      />,
    );

    await user.click(screen.getByRole("button", { name: "Refresh" }));

    expect(onAction).toHaveBeenCalledTimes(1);
    const [messageId, event] = onAction.mock.calls[0] as unknown as [string, { type: string; params: unknown }];
    expect(messageId).toBe(MESSAGE_ID);
    expect(event.type).toBe("RefreshData");
    expect(event.params).toMatchObject({ queryId: "projects.summary" });
  });

  it("submitting a Form fires SubmitForm with the collected values", async () => {
    const onAction = vi.fn();
    const user = userEvent.setup();
    render(
      <GenerativeMessage
        response={formSource}
        isStreaming={false}
        messageId={MESSAGE_ID}
        onAction={onAction}
        throttleMs={0}
      />,
    );

    await user.type(screen.getByLabelText(/Title/), "Plan");
    await user.click(screen.getByRole("button", { name: "Submit" }));

    await waitFor(() => expect(onAction).toHaveBeenCalled());
    const [, event] = onAction.mock.calls.at(-1) as unknown as [string, { type: string; params: { formId?: string; values?: Record<string, unknown> } }];
    expect(event.type).toBe("SubmitForm");
    expect(event.params.formId).toBe("project-form");
    expect(event.params.values).toMatchObject({ title: "Plan" });
  });

  it("without an onAction prop, the default dispatcher posts to the gateway", async () => {
    const fetchMock = mockFetchJson(200, { status: "ok", result: { queryId: "projects.summary", count: 1 } });
    const user = userEvent.setup();
    render(
      <GenerativeMessage
        response={buttonSource}
        isStreaming={false}
        messageId={MESSAGE_ID}
        throttleMs={0}
      />,
    );

    await user.click(screen.getByRole("button", { name: "Refresh" }));

    await waitFor(() => expect(fetchMock).toHaveBeenCalled());
    const [, init] = fetchMock.mock.calls[0] as unknown as [string, RequestInit];
    expect(JSON.parse(String(init.body))).toMatchObject({
      message_id: MESSAGE_ID,
      action: "RefreshData",
      args: { queryId: "projects.summary" },
    });
    expect(screen.queryByTestId("generative-action-error")).toBeNull();
  });

  it("surfaces a structured action error inline without crashing", async () => {
    mockFetchJson(
      422,
      errorBody("invalid_action_args", "invalid action arguments at $.queryId: unknown query 'users.list'", {
        path: "$.queryId",
      }),
    );
    const user = userEvent.setup();
    render(
      <GenerativeMessage
        response={buttonSource}
        isStreaming={false}
        messageId={MESSAGE_ID}
        throttleMs={0}
      />,
    );

    await user.click(screen.getByRole("button", { name: "Refresh" }));

    const alert = await screen.findByTestId("generative-action-error");
    expect(alert).toBeVisible();
    expect(alert.textContent).toContain("$.queryId");
    // The generated UI itself is still on screen.
    expect(screen.getByRole("button", { name: "Refresh" })).toBeVisible();
  });
});
