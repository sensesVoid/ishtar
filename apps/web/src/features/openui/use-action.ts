import { useCallback, useRef, useState } from "react";
import {
  useTriggerAction,
  type ActionPlan,
  type LibraryActionEvent,
} from "@openuidev/react-lang";
import { z } from "zod/v4";

import { ApiError, apiFetch } from "@/lib/api";

import type { GenerativeMessageActionHandler } from "./GenerativeMessage";
import { REGISTRY_HASH, library } from "./library";

/**
 * Client dispatcher for validated generative-UI actions (GUI-04).
 *
 * The Renderer delivers structured action events (`{type, params}`)
 * to `GenerativeMessage`'s `onAction`. Custom ISHTAR actions
 * (FilterTable, RefreshData, ExportTable, SubmitForm) are POSTed to
 * `POST /api/v1/generative/actions` with the owning message id and
 * the registry hash the browser rendered against; the server
 * re-validates everything against the embedded contract before
 * dispatching. Builtin renderer events (continue-conversation,
 * open-url, …) are not backend actions and are ignored here.
 *
 * Failures never throw past the component boundary: they surface as
 * {@link GenerativeActionError} state (hook) or the `onError`
 * callback, carrying the server's stable code, HTTP status, JSON
 * path, and retry hint so the UI can display them.
 */

export const GENERATIVE_ACTION_NAMES = [
  "FilterTable",
  "RefreshData",
  "ExportTable",
  "SubmitForm",
] as const;

export type GenerativeActionName = (typeof GENERATIVE_ACTION_NAMES)[number];

export function isGenerativeActionName(value: string): value is GenerativeActionName {
  return (GENERATIVE_ACTION_NAMES as readonly string[]).includes(value);
}

/** A generative action that could not be dispatched or completed. */
export class GenerativeActionError extends Error {
  readonly status: number;
  readonly code: string;
  readonly details: unknown;
  /** JSON path from a 422 `invalid_action_args` body, when present. */
  readonly path: string | null;
  readonly retryAfter: string | null;

  constructor(
    status: number,
    code: string,
    message: string,
    details: unknown = {},
    retryAfter: string | null = null,
  ) {
    super(message);
    this.name = "GenerativeActionError";
    this.status = status;
    this.code = code;
    this.details = details;
    this.path =
      details != null &&
      typeof details === "object" &&
      !Array.isArray(details) &&
      typeof (details as Record<string, unknown>).path === "string"
        ? ((details as Record<string, unknown>).path as string)
        : null;
    this.retryAfter = retryAfter ?? retryAfterFromDetails(details);
  }

  static from(error: unknown): GenerativeActionError {
    if (error instanceof GenerativeActionError) return error;
    if (error instanceof ApiError) {
      return new GenerativeActionError(
        error.status,
        error.code,
        error.message,
        error.details,
        error.retryAfter,
      );
    }
    if (error instanceof Error && error.message.trim() !== "") {
      return new GenerativeActionError(0, "error", error.message, {});
    }
    return new GenerativeActionError(0, "error", "Generative action failed.", {});
  }
}

function retryAfterFromDetails(details: unknown): string | null {
  if (details == null || typeof details !== "object" || Array.isArray(details)) return null;
  const value = (details as Record<string, unknown>).retry_after;
  if (typeof value === "string" && value.trim() !== "") return value;
  if (typeof value === "number" && Number.isFinite(value)) return String(value);
  return null;
}

const actionResponseSchema = z.object({
  status: z.literal("ok"),
  result: z.unknown(),
});

export interface DispatchGenerativeActionInput {
  messageId?: string;
  action: string;
  params: Record<string, unknown>;
  /** Registry hash override (default: the embedded `REGISTRY_HASH`). */
  registryHash?: string;
}

/**
 * POST one validated action to the gateway and return its result.
 * Throws {@link GenerativeActionError} for missing message ids,
 * unregistered action names (before any fetch), and every non-2xx
 * gateway response.
 */
export async function dispatchGenerativeAction(
  input: DispatchGenerativeActionInput,
): Promise<unknown> {
  if (!input.messageId) {
    throw new GenerativeActionError(
      0,
      "missing_message_id",
      "Cannot dispatch a generative action without a message id.",
      {},
    );
  }
  if (!isGenerativeActionName(input.action)) {
    throw new GenerativeActionError(
      0,
      "unknown_action",
      `Unknown generative action '${input.action}'.`,
      { action: input.action },
    );
  }
  try {
    const body = await apiFetch("/generative/actions", actionResponseSchema, {
      method: "POST",
      body: JSON.stringify({
        message_id: input.messageId,
        registry_hash: input.registryHash ?? REGISTRY_HASH,
        action: input.action,
        args: input.params,
      }),
    });
    return body.result;
  } catch (error) {
    throw GenerativeActionError.from(error);
  }
}

export interface UseActionOptions {
  registryHash?: string;
  onResult?: (outcome: { action: string; result: unknown }) => void;
  onError?: (error: GenerativeActionError) => void;
}

export interface UseAction {
  /** Dispatch one named action; rejects with GenerativeActionError. */
  dispatch: (action: string, params: Record<string, unknown>) => Promise<unknown>;
  /**
   * Fire-and-forget entry point for Renderer action events: filters
   * to registered backend actions, never rejects (failures land in
   * `error` state and the `onError` callback).
   */
  dispatchEvent: (
    event: LibraryActionEvent<typeof library>,
  ) => Promise<unknown> | undefined;
  pending: boolean;
  error: GenerativeActionError | null;
  result: unknown;
  reset: () => void;
}

/** Hook form of the dispatcher, bound to one message's lifetime. */
export function useAction(messageId: string | undefined, options: UseActionOptions = {}): UseAction {
  const [pending, setPending] = useState(false);
  const [error, setError] = useState<GenerativeActionError | null>(null);
  const [result, setResult] = useState<unknown>(null);
  const optionsRef = useRef(options);
  optionsRef.current = options;

  const dispatch = useCallback(
    async (action: string, params: Record<string, unknown>): Promise<unknown> => {
      setPending(true);
      setError(null);
      try {
        const value = await dispatchGenerativeAction({
          messageId,
          action,
          params,
          registryHash: optionsRef.current.registryHash,
        });
        setResult(value);
        optionsRef.current.onResult?.({ action, result: value });
        return value;
      } catch (cause) {
        const wrapped = GenerativeActionError.from(cause);
        setError(wrapped);
        optionsRef.current.onError?.(wrapped);
        throw wrapped;
      } finally {
        setPending(false);
      }
    },
    [messageId],
  );

  const dispatchEvent = useCallback(
    (event: LibraryActionEvent<typeof library>): Promise<unknown> | undefined => {
      const type = (event as { type?: unknown }).type;
      if (typeof type !== "string" || !isGenerativeActionName(type)) {
        return undefined;
      }
      const params = ((event as { params?: unknown }).params ?? {}) as Record<string, unknown>;
      return dispatch(type, params).catch(() => undefined);
    },
    [dispatch],
  );

  const reset = useCallback(() => {
    setPending(false);
    setError(null);
    setResult(null);
  }, []);

  return { dispatch, dispatchEvent, pending, error, result, reset };
}

/** The Renderer's `triggerAction` function type. */
export type TriggerActionFn = ReturnType<typeof useTriggerAction>;

/**
 * `useTriggerAction` that tolerates rendering outside a `<Renderer>`
 * (standalone component previews/tests): returns `null` instead of
 * throwing, and callers simply do not fire. Inside the Renderer —
 * the only place generated interfaces render — this is the real
 * trigger. The context hook inside `useTriggerAction` still runs on
 * every render, so hook order is stable.
 */
export function useOptionalTriggerAction(): TriggerActionFn | null {
  try {
    return useTriggerAction();
  } catch {
    return null;
  }
}

/**
 * Fire one component action prop (Button `action`, Form
 * `submitAction`) through the Renderer.
 *
 * Lang `@Action(...)` props arrive either as an `ActionPlan`
 * (`{steps:[…]}`) or in the legacy `{type, params}` shape. The
 * Renderer's legacy path drops custom actions (they must travel as
 * `custom_action` steps), so the legacy shape is normalized here;
 * `paramsOverride` (e.g. collected form values) merges over the
 * step's declared params. A missing prop fires the label-only
 * trigger (the Renderer's assistant-message default).
 */
export function triggerComponentAction(
  trigger: TriggerActionFn | null,
  label: string,
  formName: string | undefined,
  actionProp: unknown,
  paramsOverride?: Record<string, unknown>,
): void {
  if (!trigger) return;
  if (actionProp != null && typeof actionProp === "object" && "steps" in actionProp) {
    const plan = actionProp as ActionPlan;
    if (!paramsOverride) {
      void trigger(label, formName, plan);
      return;
    }
    const steps = plan.steps.map((step) =>
      step.type === "custom_action"
        ? { ...step, params: { ...step.params, ...paramsOverride } }
        : step,
    );
    void trigger(label, formName, { steps });
    return;
  }
  const legacy = actionProp as { type?: unknown; params?: unknown } | null;
  const name = legacy?.type;
  if (typeof name === "string" && name !== "") {
    const declared =
      legacy?.params != null &&
      typeof legacy.params === "object" &&
      !Array.isArray(legacy.params)
        ? (legacy.params as Record<string, unknown>)
        : {};
    void trigger(label, formName, {
      steps: [
        {
          type: "custom_action",
          name,
          params: { ...declared, ...(paramsOverride ?? {}) },
        },
      ],
    });
    return;
  }
  void trigger(label, formName, actionProp as { type?: string; params?: Record<string, unknown> });
}

/**
 * Build a `GenerativeMessage` `onAction` handler backed by the
 * dispatcher client: explicit wiring for hosts that manage their own
 * message context instead of using the built-in default dispatcher.
 * Failures are reported through `onError` (or logged) — the handler
 * itself never throws into the Renderer.
 */
export function createGenerativeActionHandler(
  fallbackMessageId: string | undefined,
  options: UseActionOptions = {},
): GenerativeMessageActionHandler {
  return (eventMessageId, event) => {
    const type = (event as { type?: unknown }).type;
    if (typeof type !== "string" || !isGenerativeActionName(type)) {
      return;
    }
    const params = ((event as { params?: unknown }).params ?? {}) as Record<string, unknown>;
    dispatchGenerativeAction({
      messageId: eventMessageId ?? fallbackMessageId,
      action: type,
      params,
      registryHash: options.registryHash,
    })
      .then((result) => options.onResult?.({ action: type, result }))
      .catch((cause: unknown) => {
        const wrapped = GenerativeActionError.from(cause);
        if (options.onError) {
          options.onError(wrapped);
        } else {
          console.debug("[ishtar-openui] generative action failed", wrapped);
        }
      });
  };
}
