import { useCallback, useEffect, useRef, useState } from "react";

/**
 * Streaming helpers for OpenUI Lang (GUI-03).
 *
 * The accumulated response arrives one delta at a time (SSE `openui.delta`
 * / `message.delta` for an `openui` part, or the transcript projection).
 * `useOpenUiDeltaAccumulator` folds raw deltas into that accumulated
 * source; `useOpenUiStream` then throttles how often a *streaming* source
 * is handed to the renderer so a fast token stream does not re-render on
 * every token (plan: animation-frame / 50 ms throttle). The first update
 * in a window renders immediately (leading edge) so partial components
 * appear progressively; the latest held update flushes on the trailing
 * edge, and definitively as soon as streaming ends.
 */
export const OPENUI_STREAM_THROTTLE_MS = 50;

/** Append one streamed delta to the accumulated OpenUI Lang source. */
export function appendOpenUiDelta(current: string, delta: string): string {
  return `${current}${delta}`;
}

export interface UseOpenUiDeltaAccumulatorResult {
  /** Accumulated OpenUI Lang source so far. */
  response: string;
  /** Append the next `openui.delta` chunk. */
  append: (delta: string) => void;
  /** Replace the accumulated source (new message / authoritative reload). */
  reset: (response?: string) => void;
}

/** Fold a delta stream (`openui.delta` chunks) into accumulated source. */
export function useOpenUiDeltaAccumulator(
  initialResponse = "",
): UseOpenUiDeltaAccumulatorResult {
  const [response, setResponse] = useState(initialResponse);

  const append = useCallback((delta: string) => {
    setResponse((current) => appendOpenUiDelta(current, delta));
  }, []);

  const reset = useCallback((next = "") => {
    setResponse(next);
  }, []);

  return { response, append, reset };
}

export interface UseOpenUiStreamOptions {
  /** While true, updates are throttled; when false the response passes through. */
  isStreaming?: boolean;
  /** Throttle window in ms (default {@link OPENUI_STREAM_THROTTLE_MS}). */
  throttleMs?: number;
}

/**
 * Throttle an accumulated streaming response before it reaches the
 * renderer. Non-streaming responses (final or persisted history) are
 * returned immediately, including flushing any held streaming update the
 * moment `isStreaming` flips to false.
 */
export function useOpenUiStream(
  response: string,
  { isStreaming = false, throttleMs = OPENUI_STREAM_THROTTLE_MS }: UseOpenUiStreamOptions = {},
): string {
  const [throttled, setThrottled] = useState(response);
  const lastFlushRef = useRef(0);
  const pendingRef = useRef<string | null>(null);
  const timerRef = useRef<ReturnType<typeof setTimeout> | null>(null);

  useEffect(() => {
    if (!isStreaming) {
      if (timerRef.current != null) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
      pendingRef.current = null;
      lastFlushRef.current = Date.now();
      setThrottled(response);
      return undefined;
    }

    if (throttleMs <= 0) {
      lastFlushRef.current = Date.now();
      setThrottled(response);
      return undefined;
    }

    const elapsed = Date.now() - lastFlushRef.current;
    if (elapsed >= throttleMs) {
      lastFlushRef.current = Date.now();
      setThrottled(response);
      return undefined;
    }

    pendingRef.current = response;
    if (timerRef.current == null) {
      timerRef.current = setTimeout(() => {
        timerRef.current = null;
        if (pendingRef.current != null) {
          lastFlushRef.current = Date.now();
          setThrottled(pendingRef.current);
          pendingRef.current = null;
        }
      }, throttleMs - elapsed);
    }
    return undefined;
  }, [response, isStreaming, throttleMs]);

  useEffect(
    () => () => {
      if (timerRef.current != null) {
        clearTimeout(timerRef.current);
        timerRef.current = null;
      }
    },
    [],
  );

  return throttled;
}
