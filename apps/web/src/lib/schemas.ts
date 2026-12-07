import { z } from "zod";

/** The aggregate an event belongs to; mirrors `AggregateRef` in Rust. */
export const aggregateRefSchema = z.object({
  type: z.string(),
  id: z.uuid(),
});

/** One durable domain event; mirrors `EventEnvelope` in Rust. */
export const eventEnvelopeSchema = z.object({
  id: z.uuid(),
  seq: z.number().int(),
  type: z.string(),
  occurred_at: z.string(),
  aggregate: aggregateRefSchema,
  data: z.unknown(),
});

export type EventEnvelope = z.infer<typeof eventEnvelopeSchema>;

/** A persisted project; mirrors the `Project` domain entity. */
export const projectSchema = z.object({
  id: z.uuid(),
  name: z.string(),
  description: z.string().nullable(),
  instructions: z.string(),
  status: z.enum(["active", "archived"]),
  metadata: z.unknown().optional(),
  created_at: z.string(),
  updated_at: z.string(),
  archived_at: z.string().nullable(),
});

export type Project = z.infer<typeof projectSchema>;

/** `GET /api/v1/projects` response envelope. */
export const projectListSchema = z.object({
  items: z.array(projectSchema),
});

export type ProjectList = z.infer<typeof projectListSchema>;

/** `GET /api/v1/health` response. */
export const healthSchema = z.object({
  status: z.string(),
});

export type Health = z.infer<typeof healthSchema>;