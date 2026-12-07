import { apiFetch, apiFetchEmpty } from "@/lib/api";

import {
  chatMessageSchema,
  messageListSchema,
  modelListSchema,
  promptReceiptSchema,
  providerListSchema,
  sessionListSchema,
  sessionSchema,
  type ChatMessage,
  type ModelList,
  type ModelRef,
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
