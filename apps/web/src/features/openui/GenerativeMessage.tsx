import { useCallback, useEffect, useRef, useState } from "react";
import { Renderer, type LibraryActionEvent, type OpenUIError } from "@openuidev/react-lang";

import {
  GenerativeActionResultProvider,
  summarizeActionOutcome,
  type GenerativeActionOutcome,
} from "./action-result-context";
import { CalloutView } from "./components/Callout";
import { library, REGISTRY_HASH } from "./library";
import { OpenUiBoundary, OpenUiSourceDisclosure } from "./OpenUiBoundary";
import { useAction } from "./use-action";
import { useOpenUiStream } from "./use-openui-stream";

/** Action event delivered by the renderer for the ISHTAR library (GUI-04 seam). */
export type GenerativeActionEvent = LibraryActionEvent<typeof library>;

/**
 * Structured report for a final (non-streaming) parse/render failure.
 * Streaming errors are held inside the renderer and only reported here
 * once the stream has ended (GUI-03).
 */
export interface GenerativeMessageErrorReport {
  messageId?: string;
  errors: OpenUIError[];
  /** Exact OpenUI Lang source that failed. */
  source: string;
}

export type GenerativeMessageErrorHandler = (report: GenerativeMessageErrorReport) => void;

/**
 * GUI-04: a host may supply its own sink; without one, the built-in
 * dispatcher client (`use-action`) POSTs validated actions to the
 * gateway and surfaces failures inline (see the error callout below).
 */
export type GenerativeMessageActionHandler = (
  messageId: string | undefined,
  event: GenerativeActionEvent,
) => void;

export interface GenerativeMessageProps {
  /** Accumulated OpenUI Lang source (streaming deltas already folded in). */
  response: string;
  /** True while the model is still streaming this response. */
  isStreaming?: boolean;
  /** Owning chat message id; threaded into action/error reports. */
  messageId?: string;
  /**
   * Action sink. Defaults to the GUI-04 dispatcher client, which
   * validates and POSTs registered backend actions to the gateway
   * and renders failures inline; supply a handler to intercept
   * events instead (the default client then stays out of the way).
   */
  onAction?: GenerativeMessageActionHandler;
  /** Receives structured final parse/render error reports. */
  onError?: GenerativeMessageErrorHandler;
  /**
   * GUI-06: called once per final source when rendering succeeds with
   * no fatal errors, so the host can report `parse_status: "ok"`.
   * Best-effort only — reporting never blocks rendering.
   */
  onParsed?: () => void;
  /**
   * GUI-06: registry hash this persisted response was validated
   * against. A mismatch with the current {@link REGISTRY_HASH} shows
   * the non-fatal "older registry" banner and rendering still attempts
   * with the current library (falling back to source + error on
   * failure).
   */
  registryHash?: string;
  /** GUI-06: stored parse verdict (`ok`/`error`) from the part metadata. */
  parseStatus?: string;
  /** GUI-06: stored validation/render error detail, when any. */
  parseError?: string;
  /** Streaming throttle window in ms (default 50; 0 disables). */
  throttleMs?: number;
}

/** GUI-06: whether a stored registry hash differs from the current one. */
export function isRegistryMismatch(
  storedHash: string | undefined,
  currentHash: string = REGISTRY_HASH,
): boolean {
  return storedHash != null && storedHash !== "" && storedHash !== currentHash;
}

const SOURCE_CONTENT_KEYS = ["text", "response", "source", "raw", "openui"] as const;

/**
 * Extract the OpenUI Lang source from an `openui` message part's content.
 * Streaming parts accumulate into `content.text` (the same shape text
 * parts use); persisted parts (GUI-06) may carry the source under
 * `response`/`source`/`raw`. Unknown shapes yield "" rather than throwing.
 */
export function openUiResponseFromContent(content: unknown): string {
  if (typeof content === "string") {
    return content;
  }
  if (content == null || typeof content !== "object" || Array.isArray(content)) {
    return "";
  }
  const record = content as Record<string, unknown>;
  for (const key of SOURCE_CONTENT_KEYS) {
    const value = record[key];
    if (typeof value === "string") {
      return value;
    }
  }
  return "";
}

function errorsSignature(errors: OpenUIError[]): string {
  return errors
    .map(
      (error) =>
        `${error.source}:${error.code}:${error.component ?? ""}:${error.path ?? ""}:${error.message}`,
    )
    .join("\n");
}

/**
 * One generated-interface message (GUI-03 streaming renderer).
 *
 * Renders accumulated OpenUI Lang through the GUI-01 library. While
 * streaming, partial components render progressively (throttled via
 * `useOpenUiStream`) and parse errors are held; a final parse error
 * replaces the partial UI with a Callout plus the source disclosure.
 * Renderer exceptions are caught by `OpenUiBoundary` so a bad generated
 * interface never takes down the transcript. The raw source is always
 * available behind the disclosure, and no HTML is ever injected.
 */
export function GenerativeMessage({
  response,
  isStreaming = false,
  messageId,
  onAction,
  onError,
  onParsed,
  registryHash,
  parseStatus,
  parseError,
  throttleMs,
}: GenerativeMessageProps) {
  const [errors, setErrors] = useState<OpenUIError[]>([]);
  const throttledResponse = useOpenUiStream(response, { isStreaming, throttleMs });

  // Latest props for stable renderer callbacks (assigned during render so
  // they are current before the renderer's own effects fire).
  const actionHandlerRef = useRef(onAction);
  actionHandlerRef.current = onAction;
  const errorHandlerRef = useRef(onError);
  errorHandlerRef.current = onError;
  const messageIdRef = useRef(messageId);
  messageIdRef.current = messageId;
  const isStreamingRef = useRef(isStreaming);
  isStreamingRef.current = isStreaming;
  const responseRef = useRef(response);
  responseRef.current = response;

  // GUI-04: the default dispatcher POSTs registered backend actions
  // to the validated gateway and records failures for the inline
  // error callout below. A host-supplied onAction takes over fully.
  // GUI-05: successes are recorded too — components read the last
  // outcome from GenerativeActionResultContext (a FilterTable result
  // replaces its table's rows; a SubmitForm result confirms a form)
  // and this host renders the success summary below.
  const [lastOutcome, setLastOutcome] = useState<GenerativeActionOutcome | null>(null);
  const actionClient = useAction(messageId, {
    onResult: ({ action, result }) => setLastOutcome({ action, result }),
    onError: () => setLastOutcome(null),
  });
  const actionClientRef = useRef(actionClient);
  actionClientRef.current = actionClient;

  const dispatchAction = useCallback((event: GenerativeActionEvent) => {
    const handler = actionHandlerRef.current;
    if (handler) {
      handler(messageIdRef.current, event);
    } else {
      void actionClientRef.current.dispatchEvent(event);
    }
  }, []);

  const reportErrors = useCallback((nextErrors: OpenUIError[]) => {
    setErrors((prev) =>
      errorsSignature(prev) === errorsSignature(nextErrors) ? prev : nextErrors,
    );
    // Held until the stream ends: the renderer suppresses streaming
    // parse errors itself, and this guard keeps late callbacks honest.
    if (nextErrors.length > 0 && !isStreamingRef.current) {
      errorHandlerRef.current?.({
        messageId: messageIdRef.current,
        errors: nextErrors,
        source: responseRef.current,
      });
    }
  }, []);

  const reportBoundaryError = useCallback(
    (report: { message: string }) => {
      errorHandlerRef.current?.({
        messageId: messageIdRef.current,
        errors: [{ source: "runtime", code: "render-error", message: report.message }],
        source: responseRef.current,
      });
    },
    [],
  );

  // Warnings still render (e.g. the parser's no-root fallback); only real
  // errors replace the UI, and only once streaming has finished.
  const fatalErrors = errors.filter((error) => error.severity !== "warning");
  const showErrorFallback =
    !isStreaming && fatalErrors.length > 0 && response.trim() !== "";
  // GUI-06: a stored `error` verdict (server validation or a previous
  // client report) replays as the same fallback — the source was never
  // persisted as a valid interface.
  const showStoredError =
    !isStreaming && parseStatus === "error" && response.trim() !== "";
  const registryMismatch = isRegistryMismatch(registryHash);

  // GUI-06: report a successful final parse once per source. The host
  // dedupes and treats the PATCH as best-effort.
  const parsedReportKeyRef = useRef<string | null>(null);
  useEffect(() => {
    if (
      isStreaming ||
      response.trim() === "" ||
      fatalErrors.length > 0 ||
      parseStatus === "error"
    ) {
      return;
    }
    const key = `${messageId ?? ""}\n${response}`;
    if (parsedReportKeyRef.current === key) {
      return;
    }
    parsedReportKeyRef.current = key;
    onParsed?.();
    // fatalErrors is derived from renderer state; its length is the
    // meaningful input alongside the source/streaming inputs.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [isStreaming, response, parseStatus, messageId, onParsed, fatalErrors.length]);

  return (
    <div
      data-testid="generative-message"
      data-message-id={messageId}
      data-streaming={isStreaming}
    >
      {showErrorFallback || showStoredError ? (
        <div data-testid="openui-error-fallback">
          {registryMismatch ? (
            <div data-testid="openui-registry-mismatch" role="status" className="mb-2">
              <CalloutView
                tone="warning"
                title="Generated with an older registry"
                text="This interface was generated with an older registry. Showing the stored source; it may not render exactly as originally generated."
              />
            </div>
          ) : null}
          <CalloutView
            tone="error"
            title="This generated interface could not be displayed"
            text={
              parseError ??
              fatalErrors[0]?.message ??
              "The generated interface could not be parsed."
            }
          />
          <OpenUiSourceDisclosure source={response} />
        </div>
      ) : (
        <>
          {registryMismatch ? (
            <div data-testid="openui-registry-mismatch" role="status" className="mb-2">
              <CalloutView
                tone="warning"
                title="Generated with an older registry"
                text="This interface was generated with an older registry. It is rendered with the current registry and may differ from the original."
              />
            </div>
          ) : null}
          <OpenUiBoundary
            messageId={messageId}
            resetKey={throttledResponse}
            onError={reportBoundaryError}
          >
            <GenerativeActionResultProvider outcome={lastOutcome} pending={actionClient.pending}>
              <Renderer
                library={library}
                response={throttledResponse}
                isStreaming={isStreaming}
                onAction={dispatchAction}
                onError={reportErrors}
              />
            </GenerativeActionResultProvider>
          </OpenUiBoundary>
          {actionClient.error ? (
            <div data-testid="generative-action-error">
              <CalloutView
                tone="error"
                title="This action could not be completed"
                text={
                  actionClient.error.path
                    ? `${actionClient.error.message} (${actionClient.error.path})`
                    : actionClient.error.message
                }
              />
            </div>
          ) : lastOutcome ? (
            <div data-testid="generative-action-success">
              <CalloutView
                tone="success"
                title="Action completed"
                text={summarizeActionOutcome(lastOutcome)}
              />
            </div>
          ) : null}
          <OpenUiSourceDisclosure source={response} />
        </>
      )}
    </div>
  );
}
