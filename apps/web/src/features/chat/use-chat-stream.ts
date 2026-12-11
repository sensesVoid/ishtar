import { useCallback, useEffect, useRef } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { useEventStreamContext } from "@/app/event-stream";

import {
  deleteMessage as deleteMessageRequest,
  interruptSession,
  listMessages,
  promptMessage,
  retryMessage,
} from "@/features/chat/api";
import {
  chatEventDataSchema,
  isStreaming,
  messageText,
  partText,
  type ChatEventData,
  type ChatMessage,
  type MessagePart,
  type MessageRole,
  type MessageStatus,
  type ModelRef,
  type OutputMode,
} from "@/features/chat/types";

const CHAT_EVENT_TYPES = new Set([
  "message.started",
  "message.delta",
  "message.completed",
  "message.failed",
  "message.deleted",
  "tool_call.started",
  "tool_call.completed",
  "tool_call.failed",
  // GUI-06: a server/client parse verdict landed on an openui part;
  // refetch so the stored parse status (and any error fallback) shows.
  "openui.completed",
]);

export function chatMessagesKey(sessionId: string) {
  return ["chat-messages", sessionId] as const;
}

export interface UseChatStreamResult {
  /** Transcript messages in server order (oldest first). */
  messages: ChatMessage[];
  isLoading: boolean;
  isError: boolean;
  error: unknown;
  /** Whether any assistant message is still streaming. */
  streaming: boolean;
  /** Send a prompt as the user; resolves once the API accepts it (202). */
  send: (text: string, model?: ModelRef, output?: OutputMode) => Promise<void>;
  /** Interrupt the in-flight turn; marks it interrupted locally at once. */
  stop: () => Promise<void>;
  /** Re-send a failed/interrupted turn as the next attempt. */
  retry: (message: ChatMessage) => Promise<void>;
  /** Delete one terminal message from this app transcript. */
  deleteMessage: (messageId: string) => Promise<void>;
  isSending: boolean;
  isStopping: boolean;
  isRetrying: boolean;
}

function asRole(value: string | undefined): MessageRole {
  return value === "user" || value === "system" || value === "tool" || value === "assistant"
    ? value
    : "assistant";
}

function asStatus(value: string | undefined, fallback: MessageStatus): MessageStatus {
  return value === "pending" ||
    value === "streaming" ||
    value === "completed" ||
    value === "failed" ||
    value === "interrupted"
    ? value
    : fallback;
}

function nextOrdinal(parts: MessagePart[]): number {
  return parts.reduce((max, part) => Math.max(max, part.ordinal + 1), 0);
}

/**
 * Part type a `message.delta` accumulates into. `openui` deltas keep
 * their type (GUI-03) so the transcript renders them through the
 * streaming renderer instead of as markdown text.
 */
function deltaPartType(data: ChatEventData): MessagePart["part_type"] {
  return data.part_type === "reasoning" || data.part_type === "openui"
    ? data.part_type
    : "text";
}

function partContent(part: MessagePart): Record<string, unknown> {
  const content = part.content;
  return content != null && typeof content === "object" && !Array.isArray(content)
    ? (content as Record<string, unknown>)
    : {};
}

function mapMessage(
  messages: ChatMessage[],
  messageId: string,
  update: (message: ChatMessage) => ChatMessage,
): ChatMessage[] {
  return messages.map((message) => (message.id === messageId ? update(message) : message));
}

/** Apply a `message.delta`: append to the named part, creating it if needed. */
function applyDelta(
  messages: ChatMessage[],
  data: ChatEventData,
  occurredAt: string,
): ChatMessage[] {
  if (!data.message_id || data.delta == null) {
    return messages;
  }
  const messageId = data.message_id;
  const delta = data.delta;
  // A delta for a message the cache has not seen yet (its started event
  // raced a refetch) synthesises the assistant row instead of dropping
  // the text — the same reconciliation the backend mirror performs.
  if (!messages.some((message) => message.id === messageId)) {
    const part: MessagePart = {
      id: data.part_id ?? crypto.randomUUID(),
      message_id: messageId,
      ordinal: 0,
      part_type: deltaPartType(data),
      content: { text: delta, status: "streaming" },
      created_at: occurredAt,
    };
    const synthesized: ChatMessage = {
      id: messageId,
      session_id: data.session_id ?? "",
      opencode_message_id: data.opencode_message_id ?? null,
      role: "assistant",
      status: "streaming",
      model_provider: data.model_provider ?? null,
      model_id: data.model_id ?? null,
      attempt: data.attempt ?? 1,
      output_mode: data.output_mode ?? (deltaPartType(data) === "openui" ? "openui" : "text"),
      content: {},
      created_at: occurredAt,
      parts: [part],
    };
    return [...messages, synthesized];
  }
  return mapMessage(messages, messageId, (message) => {
    const type = deltaPartType(data);
    const existing = data.part_id
      ? message.parts.find((part) => part.id === data.part_id)
      : undefined;
    if (existing) {
      const parts = message.parts.map((part) =>
        part.id === existing.id
          ? {
              ...part,
              content: {
                ...partContent(part),
                text: `${String(partContent(part).text ?? "")}${delta}`,
                status: "streaming",
              },
            }
          : part,
      );
      return { ...message, status: "streaming", parts };
    }
    const part: MessagePart = {
      id: data.part_id ?? crypto.randomUUID(),
      message_id: messageId,
      ordinal: nextOrdinal(message.parts),
      part_type: type,
      content: { text: delta, status: "streaming" },
      created_at: occurredAt,
    };
    return { ...message, status: "streaming", parts: [...message.parts, part] };
  });
}

/** Apply a `message.started`: update the row, or synthesise it when absent. */
function applyStarted(
  messages: ChatMessage[],
  data: ChatEventData,
  occurredAt: string,
): ChatMessage[] {
  const messageId = data.message_id ?? data.id;
  if (!messageId) {
    return messages;
  }
  const patch = {
    role: asRole(data.role),
    status: asStatus(data.status, "streaming"),
    ...(data.attempt != null ? { attempt: data.attempt } : {}),
    ...(data.model_provider !== undefined
      ? { model_provider: data.model_provider }
      : {}),
    ...(data.model_id !== undefined ? { model_id: data.model_id } : {}),
    ...(data.opencode_message_id !== undefined
      ? { opencode_message_id: data.opencode_message_id }
      : {}),
    ...(data.output_mode !== undefined ? { output_mode: data.output_mode } : {}),
  };
  if (messages.some((message) => message.id === messageId)) {
    return mapMessage(messages, messageId, (message) => ({ ...message, ...patch }));
  }
  const synthesized: ChatMessage = {
    id: messageId,
    session_id: data.session_id ?? "",
    opencode_message_id: data.opencode_message_id ?? null,
    role: patch.role,
    status: patch.status,
    model_provider: data.model_provider ?? null,
    model_id: data.model_id ?? null,
    attempt: data.attempt ?? 1,
    output_mode: data.output_mode ?? "text",
    content: {},
    created_at: occurredAt,
    parts: [],
  };
  return [...messages, synthesized];
}

/**
 * Apply a tool-call lifecycle event to its part. Returns whether the
 * authoritative transcript should be refetched (the payload carries no
 * input/output, so terminal tool events reconcile from the server).
 */
function applyToolEvent(
  messages: ChatMessage[],
  data: ChatEventData,
  occurredAt: string,
  eventType: string,
): { messages: ChatMessage[]; refetch: boolean } {
  if (!data.message_id) {
    return { messages, refetch: false };
  }
  const messageId = data.message_id;
  const fallbackStatus =
    eventType === "tool_call.completed"
      ? "completed"
      : eventType === "tool_call.failed"
        ? "failed"
        : "started";
  let found = false;
  const next = mapMessage(messages, messageId, (message) => {
    const parts = message.parts.map((part) => {
      if (part.part_type !== "tool") {
        return part;
      }
      const matches =
        (data.part_id != null && part.id === data.part_id) ||
        (data.tool_call_id != null &&
          partContent(part).tool_call_id === data.tool_call_id);
      if (!matches) {
        return part;
      }
      found = true;
      return {
        ...part,
        content: {
          ...partContent(part),
          ...(data.name ? { name: data.name } : {}),
          ...(data.tool_call_id ? { tool_call_id: data.tool_call_id } : {}),
          status: data.status ?? fallbackStatus,
        },
      };
    });
    if (found) {
      return { ...message, parts };
    }
    if (eventType === "tool_call.started") {
      found = true;
      const part: MessagePart = {
        id: data.part_id ?? crypto.randomUUID(),
        message_id: messageId,
        ordinal: nextOrdinal(message.parts),
        part_type: "tool",
        content: {
          ...(data.name ? { name: data.name } : {}),
          ...(data.tool_call_id ? { tool_call_id: data.tool_call_id } : {}),
          status: data.status ?? fallbackStatus,
        },
        created_at: occurredAt,
      };
      return { ...message, parts: [...message.parts, part] };
    }
    return message;
  });
  return { messages: next, refetch: !found || eventType !== "tool_call.started" };
}

/**
 * Merge a freshly fetched transcript with the cached one. A refetch can
 * resolve with a snapshot taken before an optimistic append or the
 * latest deltas landed; replacing wholesale would lose that in-flight
 * state. Server rows win when they are ahead, cached rows/parts win
 * when they are ahead (longer streamed text, terminal optimistic
 * status), and cached-only messages (the optimistic attempt a snapshot
 * predates) are kept in chronological position.
 */
function mergeTranscript(
  fetched: ChatMessage[],
  cached: ChatMessage[] | undefined,
): ChatMessage[] {
  if (!cached || cached.length === 0) {
    return fetched;
  }
  const cachedById = new Map(cached.map((message) => [message.id, message]));
  const fetchedIds = new Set(fetched.map((message) => message.id));

  const merged = fetched.map((fresh) => {
    const current = cachedById.get(fresh.id);
    if (!current) {
      return fresh;
    }
    const currentPartById = new Map(current.parts.map((part) => [part.id, part]));
    const parts = fresh.parts.map((freshPart) => {
      const currentPart = currentPartById.get(freshPart.id);
      if (!currentPart) {
        return freshPart;
      }
      const freshText = partText(freshPart);
      const currentText = partText(currentPart);
      // The cache is ahead when its text extends the snapshot's.
      return currentText.length > freshText.length &&
        currentText.startsWith(freshText)
        ? currentPart
        : freshPart;
    });
    const seen = new Set(parts.map((part) => part.id));
    for (const currentPart of current.parts) {
      if (!seen.has(currentPart.id)) {
        parts.push(currentPart);
      }
    }
    parts.sort((a, b) => a.ordinal - b.ordinal);
    const status =
      (fresh.status === "streaming" || fresh.status === "pending") &&
      current.status !== "streaming" &&
      current.status !== "pending"
        ? current.status
        : fresh.status;
    return { ...fresh, status, parts };
  });

  for (const current of cached) {
    if (!fetchedIds.has(current.id)) {
      merged.push(current);
    }
  }
  // Stable chronological order (optimistic rows carry client timestamps).
  merged.sort(
    (a, b) => new Date(a.created_at).getTime() - new Date(b.created_at).getTime(),
  );
  return merged;
}

function optimisticUserMessage(
  sessionId: string,
  messageId: string,
  text: string,
  model: ModelRef | undefined,
  occurredAt: string,
  outputMode: OutputMode = "text",
): ChatMessage {
  return {
    id: messageId,
    session_id: sessionId,
    opencode_message_id: null,
    role: "user",
    status: "completed",
    model_provider: model?.provider_id ?? null,
    model_id: model?.model_id ?? null,
    attempt: 1,
    output_mode: outputMode,
    content: { text },
    created_at: occurredAt,
    parts: [
      {
        id: crypto.randomUUID(),
        message_id: messageId,
        ordinal: 0,
        part_type: "text",
        content: { text, status: "completed" },
        created_at: occurredAt,
      },
    ],
  };
}

function optimisticAssistantMessage(
  sessionId: string,
  messageId: string,
  attempt: number,
  model: ModelRef | undefined,
  occurredAt: string,
  outputMode: OutputMode = "text",
): ChatMessage {
  return {
    id: messageId,
    session_id: sessionId,
    opencode_message_id: null,
    role: "assistant",
    status: "streaming",
    model_provider: model?.provider_id ?? null,
    model_id: model?.model_id ?? null,
    attempt,
    output_mode: outputMode,
    content: {},
    created_at: occurredAt,
    parts: [],
  };
}

/**
 * Live chat state for one session: the persisted transcript plus the
 * mutations and SSE application that keep it current while streaming.
 *
 * Deltas are appended to the cached transcript by `part_id` (the events
 * are persisted before broadcast, ADR-006); terminal events reconcile
 * once from the server projection. A sequence watermark recorded when a
 * fetch resolves keeps backlog replay after a reconnect or session
 * switch from appending the same delta twice.
 */
export function useChatStream(sessionId: string | undefined): UseChatStreamResult {
  const queryClient = useQueryClient();
  const { events } = useEventStreamContext();

  const latestSeqRef = useRef(0);
  const processedSeqRef = useRef(0);
  const coveredSeqRef = useRef(0);

  // Switching sessions: skip the backlog already received for other
  // sessions (the fresh transcript fetch is authoritative for history).
  useEffect(() => {
    processedSeqRef.current = latestSeqRef.current;
    coveredSeqRef.current = latestSeqRef.current;
  }, [sessionId]);

  const query = useQuery({
    queryKey: chatMessagesKey(sessionId ?? ""),
    enabled: sessionId != null,
    queryFn: async () => {
      const items = await listMessages(sessionId as string);
      coveredSeqRef.current = latestSeqRef.current;
      return mergeTranscript(
        items,
        queryClient.getQueryData<ChatMessage[]>(chatMessagesKey(sessionId as string)),
      );
    },
  });

  useEffect(() => {
    if (!sessionId) {
      return;
    }
    const key = chatMessagesKey(sessionId);
    for (const event of events) {
      if (event.seq <= processedSeqRef.current) {
        continue;
      }
      processedSeqRef.current = event.seq;
      latestSeqRef.current = event.seq;

      if (event.type.startsWith("session.")) {
        void queryClient.invalidateQueries({ queryKey: ["sessions"] });
        if (event.aggregate.id === sessionId) {
          void queryClient.invalidateQueries({ queryKey: ["session", sessionId] });
        }
        continue;
      }
      if (!CHAT_EVENT_TYPES.has(event.type)) {
        continue;
      }
      const parsed = chatEventDataSchema.safeParse(event.data);
      if (!parsed.success) {
        continue;
      }
      const data = parsed.data;
      const eventSessionId =
        data.session_id ??
        (event.aggregate.type === "session" ? event.aggregate.id : undefined);
      if (eventSessionId !== sessionId) {
        continue;
      }

      if (event.type === "openui.completed") {
        // GUI-06 parse verdict landed server-side; refetch the part.
        void queryClient.invalidateQueries({ queryKey: key });
        continue;
      }

      if (event.type === "message.delta") {
        if (event.seq <= coveredSeqRef.current) {
          continue;
        }
        queryClient.setQueryData<ChatMessage[]>(key, (prev) =>
          prev ? applyDelta(prev, data, event.occurred_at) : prev,
        );
        continue;
      }

      if (event.type === "message.deleted") {
        const messageId = data.message_id ?? data.id;
        if (messageId) {
          queryClient.setQueryData<ChatMessage[]>(key, (prev) =>
            prev ? prev.filter((message) => message.id !== messageId) : prev,
          );
          void queryClient.invalidateQueries({ queryKey: key });
        }
        continue;
      }

      if (event.type === "message.started") {
        queryClient.setQueryData<ChatMessage[]>(key, (prev) =>
          prev ? applyStarted(prev, data, event.occurred_at) : prev,
        );
        continue;
      }

      if (event.type === "message.completed" || event.type === "message.failed") {
        const messageId = data.message_id ?? data.id;
        const nextStatus: MessageStatus =
          event.type === "message.completed"
            ? "completed"
            : data.reason === "interrupted"
              ? "interrupted"
              : "failed";
        if (messageId) {
          queryClient.setQueryData<ChatMessage[]>(key, (prev) =>
            prev
              ? mapMessage(prev, messageId, (message) => ({
                  ...message,
                  status: nextStatus,
                  ...(data.model_provider !== undefined
                    ? { model_provider: data.model_provider }
                    : {}),
                  ...(data.model_id !== undefined ? { model_id: data.model_id } : {}),
                }))
              : prev,
          );
        }
        // Reconcile the authoritative final parts (incl. tool output).
        void queryClient.invalidateQueries({ queryKey: key });
        continue;
      }

      // tool_call.* events
      let refetch = false;
      queryClient.setQueryData<ChatMessage[]>(key, (prev) => {
        if (!prev) {
          return prev;
        }
        const applied = applyToolEvent(prev, data, event.occurred_at, event.type);
        refetch = applied.refetch;
        return applied.messages;
      });
      if (refetch) {
        void queryClient.invalidateQueries({ queryKey: key });
      }
    }
  }, [events, sessionId, queryClient]);

  const appendTurn = useCallback(
    (
      user: ChatMessage,
      assistant: ChatMessage,
    ) => {
      if (!sessionId) {
        return;
      }
      queryClient.setQueryData<ChatMessage[]>(chatMessagesKey(sessionId), (prev) => {
        const current = prev ?? [];
        const additions = [user, assistant].filter(
          (addition) => !current.some((message) => message.id === addition.id),
        );
        return [...current, ...additions];
      });
    },
    [queryClient, sessionId],
  );

  const promptMutation = useMutation({
    mutationFn: (input: { text: string; model?: ModelRef; output?: OutputMode }) =>
      promptMessage(sessionId as string, input),
    onSuccess: (receipt, variables) => {
      if (!sessionId) {
        return;
      }
      const now = new Date().toISOString();
      appendTurn(
        optimisticUserMessage(
          sessionId,
          receipt.message_id,
          variables.text,
          variables.model,
          now,
          variables.output ?? "text",
        ),
        optimisticAssistantMessage(
          sessionId,
          receipt.assistant_message_id,
          1,
          variables.model,
          now,
          variables.output ?? "text",
        ),
      );
    },
    onError: () => {
      // The server persists the user turn and a failed placeholder before
      // reporting a gateway failure; refetch to show that projection.
      if (sessionId) {
        void queryClient.invalidateQueries({ queryKey: chatMessagesKey(sessionId) });
      }
    },
  });

  const interruptMutation = useMutation({
    mutationFn: () => interruptSession(sessionId as string),
    onMutate: () => {
      // Stop is immediate: mark the streaming assistant interrupted in the
      // local transcript before the request resolves (COR-04).
      if (!sessionId) {
        return;
      }
      queryClient.setQueryData<ChatMessage[]>(chatMessagesKey(sessionId), (prev) => {
        if (!prev) {
          return prev;
        }
        const activeIndex = prev
          .map((message, index) => ({ message, index }))
          .reverse()
          .find(({ message }) => message.role === "assistant" && isStreaming(message))?.index;
        if (activeIndex == null) {
          return prev;
        }
        return prev.map((message, index) =>
          index === activeIndex ? { ...message, status: "interrupted" as const } : message,
        );
      });
    },
    onSettled: () => {
      if (sessionId) {
        void queryClient.invalidateQueries({ queryKey: chatMessagesKey(sessionId) });
      }
    },
  });

  const retryMutation = useMutation({
    mutationFn: (input: { message: ChatMessage; text: string; attempt: number }) =>
      retryMessage(sessionId as string, input.message.id),
    onSuccess: (receipt, variables) => {
      if (!sessionId) {
        return;
      }
      const now = new Date().toISOString();
      const model =
        variables.message.model_provider && variables.message.model_id
          ? {
              provider_id: variables.message.model_provider,
              model_id: variables.message.model_id,
            }
          : undefined;
      appendTurn(
        optimisticUserMessage(
          sessionId,
          receipt.message_id,
          variables.text,
          model,
          now,
          variables.message.output_mode,
        ),
        optimisticAssistantMessage(
          sessionId,
          receipt.assistant_message_id,
          variables.attempt,
          model,
          now,
          variables.message.output_mode,
        ),
      );
    },
    onError: () => {
      if (sessionId) {
        void queryClient.invalidateQueries({ queryKey: chatMessagesKey(sessionId) });
      }
    },
  });

  const send = useCallback(
    async (text: string, model?: ModelRef, output?: OutputMode) => {
      if (!sessionId) {
        return;
      }
      await promptMutation.mutateAsync({ text, model, output });
    },
    [promptMutation, sessionId],
  );

  const stop = useCallback(async () => {
    if (!sessionId) {
      return;
    }
    await interruptMutation.mutateAsync();
  }, [interruptMutation, sessionId]);

  const deleteMessage = useCallback(
    async (messageId: string) => {
      if (!sessionId) {
        return;
      }
      await deleteMessageRequest(sessionId, messageId);
      const key = chatMessagesKey(sessionId);
      queryClient.setQueryData<ChatMessage[]>(key, (prev) =>
        prev ? prev.filter((message) => message.id !== messageId) : prev,
      );
      await queryClient.invalidateQueries({ queryKey: key });
    },
    [queryClient, sessionId],
  );

  const retry = useCallback(
    async (message: ChatMessage) => {
      if (!sessionId) {
        return;
      }
      const current =
        queryClient.getQueryData<ChatMessage[]>(chatMessagesKey(sessionId)) ?? [];
      const index = current.findIndex((item) => item.id === message.id);
      const precedingUser =
        index >= 0
          ? [...current.slice(0, index)].reverse().find((item) => item.role === "user")
          : undefined;
      const text = precedingUser ? messageText(precedingUser) : messageText(message);
      const attempt =
        message.role === "assistant"
          ? message.attempt + 1
          : Math.max(0, ...current.map((item) => item.attempt)) + 1;
      await retryMutation.mutateAsync({ message, text, attempt: Math.max(1, attempt) });
    },
    [queryClient, retryMutation, sessionId],
  );

  const messages = query.data ?? [];

  return {
    messages,
    isLoading: query.isPending,
    isError: query.isError,
    error: query.error,
    streaming: messages.some((message) => isStreaming(message)),
    send,
    stop,
    retry,
    deleteMessage,
    isSending: promptMutation.isPending,
    isStopping: interruptMutation.isPending,
    isRetrying: retryMutation.isPending,
  };
}
