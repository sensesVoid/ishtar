import { z } from "zod";

import { ApiError, apiFetch, apiFetchEmpty } from "@/lib/api";
import {
  memoryItemSchema,
  memoryListSchema,
  memoryRetrievalListSchema,
  skillListSchema,
  type MemoryItem,
  type MemoryList,
  type MemoryRetrievalList,
  type SkillList,
} from "@/features/memory/types";

/**
 * API client for the Memory Manager (MEM-04).
 *
 * Reads are the MEM-03 endpoints. Writes target the MEM-05 contract
 * described in the Phase 3 plan (§MEM-05): those routes do not exist yet,
 * so the shapes below are the minimal conventional ones MEM-05 is expected
 * to implement — `correct` mirrors the sidecar `correct` params/result
 * (`{old_id, statement, actor, idempotency_key}` + a required `reason`,
 * answered `{item, outcome}`), carrying the key both as the
 * `Idempotency-Key` header (MEM-05 policy) and a body field. `archive` /
 * `reverse` mirror the sidecar `{fact_id, actor}` params as
 * `POST /memories/{id}/archive|reverse` with `{scope, actor, reason?}`.
 * Until MEM-05 lands these calls fail with the stable error envelope and
 * the UI surfaces that error instead of crashing.
 */

/** A fresh idempotency key for one write attempt. */
export function newIdempotencyKey(): string {
  const cryptoObject = globalThis.crypto;
  if (cryptoObject && typeof cryptoObject.randomUUID === "function") {
    return cryptoObject.randomUUID();
  }
  return `idem-${Date.now()}-${Math.random().toString(36).slice(2, 12)}`;
}

/** True when an error means the memory sidecar could not be reached. */
export function isMemoryUnavailable(error: unknown): boolean {
  return (
    error instanceof ApiError &&
    (error.status === 503 || /unavailable/i.test(`${error.code} ${error.message}`))
  );
}

export interface ListMemoriesInput {
  scope: string;
  kind?: string;
  cursor?: string | null;
  limit?: number;
}

/** Browse one scope: `GET /memories?scope=…&kind=&cursor=&limit=`. */
export function listMemories(input: ListMemoriesInput): Promise<MemoryList> {
  const params = new URLSearchParams({ scope: input.scope });
  if (input.kind) {
    params.set("kind", input.kind);
  }
  if (input.cursor) {
    params.set("cursor", input.cursor);
  }
  if (input.limit != null) {
    params.set("limit", String(input.limit));
  }
  return apiFetch(`/memories?${params.toString()}`, memoryListSchema);
}

export interface SearchMemoriesInput {
  scope: string;
  query: string;
  limit?: number;
  kind?: string;
}

/**
 * Ranked search in one scope: `POST /memories/search`. The MEM-03 handler
 * reads `{scope, query, limit}` and ignores unknown fields, so `kind` is
 * forwarded for forward compatibility and also applied by the UI.
 */
export function searchMemories(input: SearchMemoriesInput): Promise<MemoryList> {
  return apiFetch("/memories/search", memoryListSchema, {
    method: "POST",
    body: JSON.stringify({
      scope: input.scope,
      query: input.query,
      limit: input.limit,
      ...(input.kind ? { kind: input.kind } : {}),
    }),
  });
}

/** Fetch the full fact record: `GET /memories/{id}?scope=…`. */
export function getMemory(scope: string, id: number): Promise<MemoryItem> {
  const params = new URLSearchParams({ scope });
  return apiFetch(`/memories/${id}?${params.toString()}`, memoryItemSchema);
}

export interface ListRetrievalsInput {
  sessionId?: string;
  taskId?: string;
  limit?: number;
}

/** Recent retrieval packets: `GET /memories/retrievals?session_id=&task_id=`. */
export function listRetrievals(
  input: ListRetrievalsInput = {},
): Promise<MemoryRetrievalList> {
  const params = new URLSearchParams();
  if (input.sessionId) {
    params.set("session_id", input.sessionId);
  }
  if (input.taskId) {
    params.set("task_id", input.taskId);
  }
  if (input.limit != null) {
    params.set("limit", String(input.limit));
  }
  const suffix = params.toString() ? `?${params.toString()}` : "";
  return apiFetch(`/memories/retrievals${suffix}`, memoryRetrievalListSchema);
}

/** The global skill catalog (summaries only, never bodies): `GET /skills`. */
export function listSkills(): Promise<SkillList> {
  return apiFetch("/skills", skillListSchema);
}

export interface CorrectMemoryInput {
  scope: string;
  oldId: number;
  statement: string;
  reason: string;
  actor?: string;
  idempotencyKey: string;
}

export interface CorrectMemoryResult {
  item: MemoryItem;
  /** Supersession outcome (`corrected`/`superseded`/`tension`/…), when sent. */
  outcome: string | null;
}

/**
 * Raw MEM-05 `correct` answer: the sidecar shape `{item, outcome}`. A bare
 * item is also accepted so a MEM-05 handler returning the created fact
 * directly still works.
 */
const correctResponseSchema = z
  .object({
    item: memoryItemSchema.optional(),
    outcome: z.string().nullable().optional(),
  })
  .passthrough();

/**
 * Correct a belief (MEM-05, assumed contract):
 * `POST /memories/correct` with `{scope, old_id, statement, reason, actor?,
 * idempotency_key}` and an `Idempotency-Key` header carrying the same key.
 * Retires the old fact reversibly and creates the new one.
 */
export async function correctMemory(input: CorrectMemoryInput): Promise<CorrectMemoryResult> {
  const raw = await apiFetch("/memories/correct", correctResponseSchema, {
    method: "POST",
    headers: { "Idempotency-Key": input.idempotencyKey },
    body: JSON.stringify({
      scope: input.scope,
      old_id: input.oldId,
      statement: input.statement,
      reason: input.reason,
      actor: input.actor ?? "user",
      idempotency_key: input.idempotencyKey,
    }),
  });
  if (raw.item) {
    return { item: raw.item, outcome: raw.outcome ?? null };
  }
  const bare = memoryItemSchema.safeParse(raw);
  if (bare.success) {
    return { item: bare.data, outcome: raw.outcome ?? null };
  }
  throw new ApiError(
    200,
    "invalid_response",
    "Correction response did not include the new memory",
    {},
  );
}

export interface ArchiveMemoryInput {
  reason?: string;
  actor?: string;
}

/**
 * Archive one fact (MEM-05, assumed contract):
 * `POST /memories/{id}/archive?scope=…` with `{scope, actor, reason?}`.
 * Sets the fact's `tx_to`; reversible via {@link reverseMemory}.
 */
export function archiveMemory(
  scope: string,
  id: number,
  input: ArchiveMemoryInput,
): Promise<void> {
  const params = new URLSearchParams({ scope });
  const reason = input.reason?.trim();
  return apiFetchEmpty(`/memories/${id}/archive?${params.toString()}`, {
    method: "POST",
    headers: { "Idempotency-Key": newIdempotencyKey() },
    body: JSON.stringify({
      scope,
      actor: input.actor ?? "user",
      ...(reason ? { reason } : {}),
    }),
  });
}

export interface ReverseMemoryInput {
  actor?: string;
}

/**
 * Reverse a retirement (MEM-05, assumed contract):
 * `POST /memories/{id}/reverse?scope=…` with `{scope, actor}`. Restores a
 * fact retired by an archive or a correction (clears `tx_to`).
 */
export function reverseMemory(
  scope: string,
  id: number,
  input: ReverseMemoryInput,
): Promise<void> {
  const params = new URLSearchParams({ scope });
  return apiFetchEmpty(`/memories/${id}/reverse?${params.toString()}`, {
    method: "POST",
    headers: { "Idempotency-Key": newIdempotencyKey() },
    body: JSON.stringify({
      scope,
      actor: input.actor ?? "user",
    }),
  });
}
