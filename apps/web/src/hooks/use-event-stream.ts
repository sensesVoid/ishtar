import { useCallback, useEffect, useRef, useState } from "react";

import { getAuthToken } from "@/lib/api";
import { eventEnvelopeSchema, type EventEnvelope } from "@/lib/schemas";

/** Connection state of the live event stream. */
export type StreamStatus = "connecting" | "open" | "closed";

export interface UseEventStreamResult {
  /** Current connection state. */
  status: StreamStatus;
  /** Events received so far, in ascending `seq` order and de-duplicated. */
  events: EventEnvelope[];
}

/**
 * Event types the SSE server emits as the `event:` field.
 *
 * `EventSource` only exposes named events through `addEventListener`, so the
 * client registers a listener for each known type. Unknown future types still
 * arrive as data on the named channel but are ignored until added here.
 */
export const EVENT_TYPES = [
  "system.health",
  "project.created",
  "project.updated",
  "project.archived",
  "session.created",
  "session.updated",
  "session.archived",
  "message.started",
  "message.delta",
  "message.completed",
  "message.failed",
  "message.deleted",
  "generation.started",
  "generation.delta",
  "generation.completed",
  "generation.failed",
  "openui.delta",
  "openui.completed",
  "openui.action",
  "memory.retrieved",
  "memory.corrected",
  "task.created",
  "task.status_changed",
  "task.completed",
  "task.failed",
  "execution.started",
  "execution.event",
  "execution.completed",
  "execution.failed",
  "tool_call.started",
  "tool_call.completed",
  "tool_call.failed",
  "approval.requested",
  "approval.decided",
  "approval.expired",
  "artifact.created",
  "artifact.versioned",
  "agent.created",
  "agent.updated",
  "agent.version_published",
  "schedule.created",
  "schedule.updated",
  "schedule.enabled",
  "schedule.disabled",
  "schedule.triggered",
  "schedule.completed",
  "schedule.failed",
  "workflow.started",
  "workflow.step_changed",
  "workflow.completed",
  "workflow.failed",
  "config.updated",
  "config.rolled_back",
  "improvement.proposed",
  "improvement.evaluated",
  "improvement.published",
  "mcp.connected",
  "mcp.failed",
  "plugin.installed",
  "plugin.enabled",
  "plugin.disabled",
  "connection.created",
  "connection.updated",
  "connection.health_changed",
] as const;

/** Delay before reconnecting after the stream closes. */
const RECONNECT_DELAY_MS = 1_000;

/**
 * Open a live `EventSource` against `/api/v1/events`, de-duplicating events by
 * `seq` and reconnecting with `after=<last seq>` so no event is shown twice and
 * none is missed across a reconnect.
 */
export function useEventStream(): UseEventStreamResult {
  const [status, setStatus] = useState<StreamStatus>("connecting");
  const [events, setEvents] = useState<EventEnvelope[]>([]);

  const lastSeqRef = useRef(0);
  const sourceRef = useRef<EventSource | null>(null);
  const reconnectRef = useRef<number | null>(null);
  const mountedRef = useRef(true);

  const accept = useCallback((raw: unknown) => {
    let parsedJson: unknown = raw;
    if (typeof raw === "string") {
      try {
        parsedJson = JSON.parse(raw);
      } catch {
        return;
      }
    }
    const parsed = eventEnvelopeSchema.safeParse(parsedJson);
    if (!parsed.success) {
      return;
    }
    const event = parsed.data;
    // De-duplicate by `seq`: history replay and live delivery can overlap.
    if (event.seq <= lastSeqRef.current) {
      return;
    }
    lastSeqRef.current = event.seq;
    setEvents((prev) => [...prev, event]);
  }, []);

  useEffect(() => {
    mountedRef.current = true;

    const connect = () => {
      if (!mountedRef.current) {
        return;
      }
      setStatus("connecting");

      const params = new URLSearchParams();
      params.set("after", String(lastSeqRef.current));
      const token = getAuthToken();
      if (token) {
        params.set("token", token);
      }

      const source = new EventSource(`/api/v1/events?${params.toString()}`);
      sourceRef.current = source;

      source.onopen = () => {
        if (mountedRef.current) {
          setStatus("open");
        }
      };

      const handle = (message: MessageEvent) => accept(message.data);
      for (const type of EVENT_TYPES) {
        source.addEventListener(type, handle as EventListener);
      }
      // Unnamed events (if the server ever sends them) use `onmessage`.
      source.onmessage = handle;

      source.onerror = () => {
        if (!mountedRef.current) {
          return;
        }
        setStatus("closed");
        source.close();
        // Reconnect with the latest `seq` so we resume exactly after it.
        if (reconnectRef.current == null) {
          reconnectRef.current = window.setTimeout(() => {
            reconnectRef.current = null;
            connect();
          }, RECONNECT_DELAY_MS);
        }
      };
    };

    connect();

    return () => {
      mountedRef.current = false;
      if (reconnectRef.current != null) {
        window.clearTimeout(reconnectRef.current);
        reconnectRef.current = null;
      }
      sourceRef.current?.close();
      sourceRef.current = null;
    };
  }, [accept]);

  return { status, events };
}