import { z } from "zod";

/**
 * Wire types for the Memory Manager (MEM-04). Shapes mirror the Rust
 * `MemoryItem` / `SkillSummary` / `MemoryRetrieval` DTOs served by the
 * MEM-03 read endpoints (`crates/ishtar-api/src/routes/memories.rs`).
 *
 * List/search items may carry only the recall fields (kind/id/text/score/
 * why/tokens/scope); `GET /memories/{id}` (the sidecar `get_fact` record)
 * additionally populates the full fact fields below: statement, S/P/O,
 * episode id, salience, and the valid/transaction clocks (unix ms).
 */
export const memoryItemSchema = z.object({
  kind: z.string(),
  id: z.number().int(),
  text: z.string().default(""),
  statement: z.string().nullable().optional(),
  score: z.number().default(0),
  why: z.string().default(""),
  tokens: z.number().int().default(0),
  scope: z.string().default(""),
  episode_id: z.number().int().nullable().optional(),
  subject: z.string().nullable().optional(),
  predicate: z.string().nullable().optional(),
  object: z.string().nullable().optional(),
  salience: z.number().nullable().optional(),
  valid_from: z.number().int().nullable().optional(),
  valid_to: z.number().int().nullable().optional(),
  tx_from: z.number().int().nullable().optional(),
  tx_to: z.number().int().nullable().optional(),
  contradicts: z.number().int().nullable().optional(),
  superseded_by: z.number().int().nullable().optional(),
});

export type MemoryItem = z.infer<typeof memoryItemSchema>;

/** `GET /memories` envelope (search answers `{ items }` the same way). */
export const memoryListSchema = z.object({
  items: z.array(memoryItemSchema),
  next_cursor: z.string().nullable().optional(),
});

export type MemoryList = z.infer<typeof memoryListSchema>;

/** One global skill catalog entry (no body); mirrors `SkillSummary`. */
export const skillSummarySchema = z.object({
  id: z.number().int(),
  name: z.string(),
  trigger_keys: z.array(z.string()).default([]),
  version: z.number().int(),
  retired: z.boolean().default(false),
});

export type SkillSummary = z.infer<typeof skillSummarySchema>;

/** `GET /skills` response envelope. */
export const skillListSchema = z.object({
  items: z.array(skillSummarySchema),
});

export type SkillList = z.infer<typeof skillListSchema>;

/** One persisted retrieval packet; mirrors `MemoryRetrieval` in Rust. */
export const memoryRetrievalSchema = z.object({
  id: z.uuid(),
  session_id: z.uuid().nullable().optional(),
  task_id: z.uuid().nullable().optional(),
  project_id: z.uuid().nullable().optional(),
  scope: z.string(),
  query: z.string(),
  items: z.array(memoryItemSchema).default([]),
  tokens: z.number().int().default(0),
  degraded: z.boolean().default(false),
  created_at: z.string(),
});

export type MemoryRetrieval = z.infer<typeof memoryRetrievalSchema>;

/** `GET /memories/retrievals` response envelope. */
export const memoryRetrievalListSchema = z.object({
  items: z.array(memoryRetrievalSchema),
  next_cursor: z.string().nullable().optional(),
});

export type MemoryRetrievalList = z.infer<typeof memoryRetrievalListSchema>;

/** Scope label for a project: `project:<uuid>` (global is just `global`). */
export function projectScopeLabel(projectId: string): string {
  return `project:${projectId}`;
}

/** The full statement of an item: the fact detail field, else its text. */
export function memoryStatement(item: MemoryItem): string {
  return item.statement ?? item.text ?? "";
}

/** True when the item has been retired (archived/corrected): `tx_to` set. */
export function isMemoryRetired(item: MemoryItem): boolean {
  return item.tx_to != null;
}

/** Best available timestamp for a list row: validity start, else tx start. */
export function memoryTimestamp(item: MemoryItem): number | null {
  return item.valid_from ?? item.tx_from ?? null;
}

/** Format a unix-ms timestamp for display; null stays null. */
export function formatUnixMs(value: number | null | undefined): string | null {
  if (value == null) {
    return null;
  }
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? String(value) : date.toLocaleString();
}

/** Format an ISO timestamp for display; unparsable values pass through. */
export function formatIsoTime(value: string): string {
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString();
}
