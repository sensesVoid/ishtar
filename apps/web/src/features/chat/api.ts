import { apiFetch, apiFetchEmpty } from "@/lib/api";

import {
  chatMessageSchema,
  messageListSchema,
  messagePartSchema,
  modelListSchema,
  promptReceiptSchema,
  providerListSchema,
  sessionListSchema,
  sessionSchema,
  type ChatMessage,
  type MessagePart,
  type ModelList,
  type ModelRef,
  type OutputMode,
  type PromptReceipt,
  type ProviderSummary,
  type Session,
} from "@/features/chat/types";

export interface CreateSessionInput {
  title?: string;
  project_id?: string;
  model?: ModelRef;
}

/** List sessions (active by default on the server). */
export function listSessions(): Promise<{ items: Session[] }> {
  return apiFetch("/sessions", sessionListSchema);
}

/** Fetch one session by id. */
export function getSession(sessionId: string): Promise<Session> {
  return apiFetch(`/sessions/${sessionId}`, sessionSchema);
}

/** Create a session mapped to a new OpenCode session. */
export function createSession(input: CreateSessionInput): Promise<Session> {
  return apiFetch("/sessions", sessionSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

/**
 * List providers and models for the model picker. The models payload
 * carries both (COR-04); falls back to the providers endpoint shape when
 * a deployment only serves one of them.
 */
export async function listModelCatalogue(): Promise<ModelList> {
  return apiFetch("/models", modelListSchema);
}

/** List providers only (`GET /api/v1/providers`). */
export async function listProviders(): Promise<ProviderSummary[]> {
  const data = await apiFetch("/providers", providerListSchema);
  return data.items;
}

/** Fetch a session's projected transcript (messages with parts). */
export async function listMessages(sessionId: string): Promise<ChatMessage[]> {
  const data = await apiFetch(
    `/sessions/${sessionId}/messages`,
    messageListSchema,
  );
  return data.items;
}

export interface PromptInput {
  text: string;
  model?: ModelRef;
  /** GUI-06: `"openui"` asks the model for a generated interface. */
  output?: OutputMode;
}

/** Send a chat prompt; streaming continues over the event stream. */
export function promptMessage(
  sessionId: string,
  input: PromptInput,
): Promise<PromptReceipt> {
  return apiFetch(`/sessions/${sessionId}/messages`, promptReceiptSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

/** Interrupt the in-flight turn (idempotent; 204). */
export function interruptSession(sessionId: string): Promise<void> {
  return apiFetchEmpty(`/sessions/${sessionId}/interrupt`, { method: "POST" });
}

/** Delete one terminal message from this app transcript (204). */
export function deleteMessage(
  sessionId: string,
  messageId: string,
): Promise<void> {
  return apiFetchEmpty(`/sessions/${sessionId}/messages/${messageId}`, {
    method: "DELETE",
  });
}

/** Re-send a turn as the next attempt (202). */
export function retryMessage(
  sessionId: string,
  messageId: string,
): Promise<PromptReceipt> {
  return apiFetch(`/sessions/${sessionId}/retry`, promptReceiptSchema, {
    method: "POST",
    body: JSON.stringify({ message_id: messageId }),
  });
}

/**
 * Report the client renderer's parse verdict for one `openui` part
 * (GUI-06 `PATCH /api/v1/messages/{id}/parts/{part_id}`). Best-effort:
 * callers must not block or fail rendering on the outcome.
 */
export function reportOpenUiParseStatus(
  messageId: string,
  partId: string,
  parseStatus: "ok" | "error",
  error?: string,
): Promise<MessagePart> {
  return apiFetch(`/messages/${messageId}/parts/${partId}`, messagePartSchema, {
    method: "PATCH",
    body: JSON.stringify(error != null ? { parse_status: parseStatus, error } : { parse_status: parseStatus }),
  });
}

/** Fetch one projected message with its parts. */
export function getMessage(
  sessionId: string,
  messageId: string,
): Promise<ChatMessage> {
  return apiFetch(
    `/sessions/${sessionId}/messages/${messageId}`,
    chatMessageSchema,
  );
}
