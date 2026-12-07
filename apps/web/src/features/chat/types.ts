import { z } from "zod";

/**
 * Wire types for the chat workspace (COR-04). The shapes mirror the Rust
 * DTOs: sessions and messages from COR-02/COR-03 and the provider/model
 * summaries served by `GET /api/v1/models` and `GET /api/v1/providers`.
 */

export const modelRefSchema = z.object({
  provider_id: z.string(),
  model_id: z.string(),
  variant: z.string().optional(),
});

export type ModelRef = z.infer<typeof modelRefSchema>;

/** One provider; mirrors `ProviderSummary` in Rust. */
export const providerSummarySchema = z.object({
  id: z.string(),
  name: z.string(),
  activation: z.string(),
  model_count: z.number().int(),
});

export type ProviderSummary = z.infer<typeof providerSummarySchema>;

/** One model; mirrors `ModelSummary` in Rust. */
export const modelSummarySchema = z.object({
  provider_id: z.string(),
  model_id: z.string(),
  name: z.string(),
  tools: z.boolean(),
  context_limit: z.number().int().nullable(),
  output_limit: z.number().int().nullable(),
  enabled: z.boolean(),
});

export type ModelSummary = z.infer<typeof modelSummarySchema>;

/** `GET /api/v1/models` response: models plus providers for grouping. */
export const modelListSchema = z.object({
  items: z.array(modelSummarySchema),
  providers: z.array(providerSummarySchema),
});

export type ModelList = z.infer<typeof modelListSchema>;

/** `GET /api/v1/providers` response. */
export const providerListSchema = z.object({
  items: z.array(providerSummarySchema),
});

export const sessionStatusSchema = z.enum([
  "provisioning",
  "active",
  "archived",
  "failed",
]);

/** A persisted session; mirrors the `Session` domain entity. */
export const sessionSchema = z.object({
  id: z.uuid(),
  project_id: z.uuid().nullable(),
  title: z.string(),
  opencode_session_id: z.string().nullable(),
  model_provider: z.string().nullable(),
  model_id: z.string().nullable(),
  status: sessionStatusSchema,
  metadata: z.unknown(),
  last_error: z.string().nullable(),
  last_message_at: z.string().nullable(),
  created_at: z.string(),
  updated_at: z.string(),
  archived_at: z.string().nullable(),
});

export type Session = z.infer<typeof sessionSchema>;

export type SessionStatus = z.infer<typeof sessionStatusSchema>;

/** `GET /api/v1/sessions` response envelope. */
export const sessionListSchema = z.object({
  items: z.array(sessionSchema),
  next_cursor: z.string().nullable(),
});

export type SessionList = z.infer<typeof sessionListSchema>;

export const messageRoleSchema = z.enum(["user", "assistant", "system", "tool"]);

export const messageStatusSchema = z.enum([
  "pending",
  "streaming",
  "completed",
  "failed",
  "interrupted",
]);

export const partTypeSchema = z.enum([
  "text",
  "reasoning",
  "tool",
  "openui",
  "error",
]);

/** GUI-06: whether a turn was requested as plain text or generated UI. */
export const outputModeSchema = z.enum(["text", "openui"]);

export type OutputMode = z.infer<typeof outputModeSchema>;

/** One ordered message part; `content` shape depends on `part_type`. */
export const messagePartSchema = z.object({
  id: z.uuid(),
  message_id: z.uuid(),
  ordinal: z.number().int(),
  part_type: partTypeSchema,
  content: z.unknown(),
  /** GUI-06 part metadata (registry hash / parse status for openui parts). */
  metadata: z.unknown().optional(),
  created_at: z.string(),
});

export type MessagePart = z.infer<typeof messagePartSchema>;
export type PartType = z.infer<typeof partTypeSchema>;

/** One projected message with its parts; mirrors `MessageView` in Rust. */
export const chatMessageSchema = z.object({
  id: z.uuid(),
  session_id: z.uuid(),
  opencode_message_id: z.string().nullable(),
  role: messageRoleSchema,
  status: messageStatusSchema,
  model_provider: z.string().nullable(),
  model_id: z.string().nullable(),
  attempt: z.number().int(),
  output_mode: outputModeSchema.default("text"),
  content: z.unknown(),
  /** MEM-03 memory provenance (`memory_retrieval_id`, `memory_count`, … or `memory: "unavailable"`). */
  metadata: z.unknown().optional(),
  created_at: z.string(),
  parts: z.array(messagePartSchema),
});

export type ChatMessage = z.infer<typeof chatMessageSchema>;
export type MessageRole = z.infer<typeof messageRoleSchema>;
export type MessageStatus = z.infer<typeof messageStatusSchema>;

/** `GET /api/v1/sessions/{id}/messages` response envelope. */
export const messageListSchema = z.object({
  items: z.array(chatMessageSchema),
  next_cursor: z.string().nullable(),
});

/** `POST …/messages` and `POST …/retry` acceptance receipt (202). */
export const promptReceiptSchema = z.object({
  message_id: z.uuid(),
  turn_id: z.string(),
  assistant_message_id: z.uuid(),
  session_id: z.uuid(),
  output_mode: outputModeSchema.optional(),
  registry_hash: z.string().nullable().optional(),
});

export type PromptReceipt = z.infer<typeof promptReceiptSchema>;

/**
 * Loose shape of a chat SSE event payload (`data` of an `EventEnvelope`).
 * Every field is optional because each event type carries a subset; the
 * stream hook reads only the fields its event type defines. Mirrors the
 * payloads written by the message repository (COR-03).
 */
export const chatEventDataSchema = z
  .object({
    id: z.uuid().optional(),
    message_id: z.uuid().optional(),
    session_id: z.uuid().optional(),
    part_id: z.uuid().optional(),
    part_type: z.string().optional(),
    delta: z.string().optional(),
    role: z.string().optional(),
    status: z.string().optional(),
    reason: z.string().optional(),
    error: z.unknown().optional(),
    attempt: z.number().int().optional(),
    model_provider: z.string().nullable().optional(),
    model_id: z.string().nullable().optional(),
    opencode_message_id: z.string().nullable().optional(),
    tool_call_id: z.string().nullable().optional(),
    name: z.string().nullable().optional(),
    output_mode: outputModeSchema.optional(),
    parse_status: z.string().optional(),
    registry_hash: z.string().nullable().optional(),
  })
  .passthrough();

export type ChatEventData = z.infer<typeof chatEventDataSchema>;

/** Read one part's JSON content as a record, or null when it is not one. */
export function partContentRecord(part: MessagePart): Record<string, unknown> | null {
  const content = part.content;
  if (content != null && typeof content === "object" && !Array.isArray(content)) {
    return content as Record<string, unknown>;
  }
  return null;
}

/** Text carried by a text/reasoning part ("" when absent). */
export function partText(part: MessagePart): string {
  const text = partContentRecord(part)?.text;
  return typeof text === "string" ? text : "";
}

/** Streaming/completed status carried inside a part's content. */
export function partStatus(part: MessagePart): string {
  const status = partContentRecord(part)?.status;
  return typeof status === "string" ? status : "";
}

/** A part's GUI-06 metadata as a record (metadata column first, then content). */
export function partMetadataRecord(part: MessagePart): Record<string, unknown> {
  const metadata = part.metadata;
  if (metadata != null && typeof metadata === "object" && !Array.isArray(metadata)) {
    return metadata as Record<string, unknown>;
  }
  return partContentRecord(part) ?? {};
}

function metadataString(part: MessagePart, key: string): string | undefined {
  const fromMetadata = partMetadataRecord(part)[key];
  if (typeof fromMetadata === "string" && fromMetadata !== "") {
    return fromMetadata;
  }
  const fromContent = partContentRecord(part)?.[key];
  return typeof fromContent === "string" && fromContent !== "" ? fromContent : undefined;
}

/** Registry hash an `openui` part was validated/rendered against (GUI-06). */
export function openUiRegistryHash(part: MessagePart): string | undefined {
  return metadataString(part, "registry_hash");
}

/** Stored parse verdict (`ok`/`error`) for an `openui` part, when known. */
export function openUiParseStatus(part: MessagePart): string | undefined {
  return metadataString(part, "parse_status");
}

/** Stored validation/render error for an `openui` part, when known. */
export function openUiParseError(part: MessagePart): string | undefined {
  return metadataString(part, "error");
}

/** Compact projection text of a message (`content.text` or its text parts). */
export function messageText(message: ChatMessage): string {
  const content = message.content;
  if (
    content != null &&
    typeof content === "object" &&
    !Array.isArray(content) &&
    typeof (content as Record<string, unknown>).text === "string"
  ) {
    return (content as Record<string, string>).text;
  }
  return message.parts
    .filter((part) => part.part_type === "text")
    .map(partText)
    .join("");
}

/** Whether a message is still receiving streamed deltas. */
export function isStreaming(message: ChatMessage): boolean {
  return message.status === "streaming" || message.status === "pending";
}

/** Format a token limit compactly: 8192 → "8k", 1_000_000 → "1M". */
export function formatTokenLimit(limit: number): string {
  if (limit >= 1_000_000) {
    const value = limit / 1_000_000;
    return `${Number.isInteger(value) ? value : value.toFixed(1)}M`;
  }
  if (limit >= 1_000) {
    const value = Math.round(limit / 100) / 10;
    return `${Number.isInteger(value) ? value : value.toFixed(1)}k`;
  }
  return String(limit);
}
