import { z } from "zod";

import type { SkillSummary } from "@/features/memory/types";

/**
 * Wire types for the Agent Manager (AGT-07). Shapes mirror the Rust
 * `Agent` / `AgentSnapshot` DTOs (AGT-01, `crates/ishtar-domain/src/agent.rs`)
 * and the tool projection/assignment rows (AGT-02, served by the AGT-07
 * `GET /tools` + `/agents/{id}/tools` routes). Skill references are
 * Mem_Gods numeric ids only — this module never carries skill bodies,
 * names, or trigger caches.
 */

/** Every known agent status (`AgentStatus` snake_case wire values). */
export const AGENT_STATUSES = ["active", "paused", "disabled"] as const;
export type AgentStatus = (typeof AGENT_STATUSES)[number];

export const agentStatusSchema = z.enum(AGENT_STATUSES);

/** Memory scopes: the exact wire values `MemoryScope` serializes to. */
export const MEMORY_SCOPES = ["global", "project", "required"] as const;
export type MemoryScope = (typeof MEMORY_SCOPES)[number];

export const memoryScopeSchema = z.enum(MEMORY_SCOPES);

/** The full stored agent configuration (what a version snapshot holds). */
export const agentConfigSchema = z.object({
  name: z.string(),
  description: z.string().nullable().optional(),
  role: z.string().nullable().optional(),
  instructions: z.string(),
  model_provider: z.string().nullable().optional(),
  model_id: z.string().nullable().optional(),
  skill_ids: z.array(z.number().int()).default([]),
  memory_scope: memoryScopeSchema.default("project"),
  permissions: z.unknown().default({}),
  limits: z.unknown().default({}),
  status: agentStatusSchema.default("active"),
});
export type AgentConfig = z.infer<typeof agentConfigSchema>;

/** A persisted agent: config plus identity, version, timestamps. */
export const agentSchema = z.object({
  id: z.uuid(),
  name: z.string(),
  description: z.string().nullable().optional(),
  role: z.string().nullable().optional(),
  instructions: z.string(),
  model_provider: z.string().nullable().optional(),
  model_id: z.string().nullable().optional(),
  skill_ids: z.array(z.number().int()).default([]),
  memory_scope: memoryScopeSchema.default("project"),
  permissions: z.unknown().default({}),
  limits: z.unknown().default({}),
  status: agentStatusSchema.default("active"),
  version: z.number().int(),
  created_at: z.string(),
  updated_at: z.string(),
});
export type Agent = z.infer<typeof agentSchema>;

/** `GET /agents` envelope. */
export const agentListSchema = z.object({
  items: z.array(agentSchema),
  next_cursor: z.string().nullable().optional(),
});
export type AgentList = z.infer<typeof agentListSchema>;

/** One immutable version snapshot (`AgentSnapshot`). */
export const agentSnapshotSchema = z.object({
  id: z.uuid(),
  agent_id: z.uuid(),
  version: z.number().int(),
  snapshot: agentConfigSchema,
  created_at: z.string(),
});
export type AgentSnapshot = z.infer<typeof agentSnapshotSchema>;

/** `GET /agents/{id}/versions` envelope (ascending). */
export const agentVersionListSchema = z.object({
  items: z.array(agentSnapshotSchema),
  next_cursor: z.string().nullable().optional(),
});
export type AgentVersionList = z.infer<typeof agentVersionListSchema>;

/** Tool risk levels (`Risk` snake_case wire values). */
export const TOOL_RISKS = ["low", "medium", "high", "critical"] as const;
export type ToolRisk = (typeof TOOL_RISKS)[number];

export const toolRiskSchema = z.enum(TOOL_RISKS);

/** Whether a risk level always needs an explicit human enable in the UI. */
export function isHighRisk(risk: ToolRisk): boolean {
  return risk === "high" || risk === "critical";
}

/** One registry projection row from `GET /tools` (no schemas needed by UI). */
export const toolSummarySchema = z.object({
  id: z.uuid().optional(),
  key: z.string(),
  name: z.string(),
  description: z.string().default(""),
  risk: toolRiskSchema,
  timeout_ms: z.number().int().default(30_000),
  enabled: z.boolean().default(true),
});
export type ToolSummary = z.infer<typeof toolSummarySchema>;

/** `GET /tools` envelope. */
export const toolListSchema = z.object({
  items: z.array(toolSummarySchema),
});
export type ToolList = z.infer<typeof toolListSchema>;

/** One `agent_tools` assignment row. */
export const agentToolAssignmentSchema = z.object({
  agent_id: z.uuid().optional(),
  tool_id: z.uuid().optional(),
  tool_key: z.string(),
  enabled: z.boolean().default(true),
  config: z.unknown().optional(),
});
export type AgentToolAssignment = z.infer<typeof agentToolAssignmentSchema>;

/** `GET|PUT /agents/{id}/tools` envelope. */
export const agentToolsSchema = z.object({
  items: z.array(agentToolAssignmentSchema),
});
export type AgentTools = z.infer<typeof agentToolsSchema>;

/** The four supported limit fields (server validates the wire keys). */
export interface AgentLimits {
  maxDurationMs?: number;
  maxTokens?: number;
  maxToolCalls?: number;
  maxCostUsd?: number;
}

/** Read the supported limit fields out of an unknown stored `limits` value. */
export function limitsFromUnknown(value: unknown): AgentLimits {
  if (value == null || typeof value !== "object" || Array.isArray(value)) {
    return {};
  }
  const record = value as Record<string, unknown>;
  const int = (key: string): number | undefined => {
    const entry = record[key];
    return typeof entry === "number" && Number.isFinite(entry) && entry >= 0
      ? entry
      : undefined;
  };
  const cost = record.max_cost_usd;
  return {
    maxDurationMs: int("max_duration_ms"),
    maxTokens: int("max_tokens"),
    maxToolCalls: int("max_tool_calls"),
    maxCostUsd:
      typeof cost === "number" && Number.isFinite(cost) && cost >= 0 ? cost : undefined,
  };
}

/**
 * Partition selected skill ids against the catalog: ids with no catalog
 * entry are `missing`, catalogued-but-retired ids are `retired`. Both
 * block saving until removed (the server re-validates with 422 anyway).
 */
export function skillRefProblems(
  selectedIds: readonly number[],
  catalog: readonly SkillSummary[],
): { missing: number[]; retired: number[] } {
  const byId = new Map(catalog.map((skill) => [skill.id, skill]));
  const missing: number[] = [];
  const retired: number[] = [];
  for (const id of selectedIds) {
    const skill = byId.get(id);
    if (!skill) {
      missing.push(id);
    } else if (skill.retired) {
      retired.push(id);
    }
  }
  return { missing, retired };
}

/** Selected tool keys with no registry entry are `unknown` and block saving. */
export function toolRefProblems(
  selectedKeys: readonly string[],
  catalog: readonly ToolSummary[],
): { unknown: string[] } {
  const known = new Set(catalog.map((tool) => tool.key));
  return { unknown: selectedKeys.filter((key) => !known.has(key)) };
}

/** Improvement lifecycle statuses (`ImprovementStatus` EXT-01 wire values). */
export const IMPROVEMENT_STATUSES = [
  "proposed",
  "testing",
  "approved",
  "rejected",
  "published",
] as const;
export type ImprovementStatus = (typeof IMPROVEMENT_STATUSES)[number];

export const improvementStatusSchema = z.enum(IMPROVEMENT_STATUSES);

/**
 * One improvement proposal (EXT-01). `proposal` is the validated
 * proposable patch only; `eval`, `diff`, and `monitoring` are
 * server-computed read-model extras parsed defensively by the
 * improvement components (only allowlisted fields are rendered).
 */
export const improvementSchema = z.object({
  id: z.uuid(),
  agent_id: z.uuid(),
  base_version: z.number().int(),
  status: improvementStatusSchema,
  proposal: z.record(z.string(), z.unknown()).default({}),
  rationale: z.string().default(""),
  eval: z.unknown().nullable().optional(),
  decision_reason: z.string().nullable().optional(),
  created_at: z.string(),
  decided_at: z.string().nullable().optional(),
  decided_by: z.string().nullable().optional(),
  diff: z.unknown().optional(),
  monitoring: z.unknown().optional(),
});
export type Improvement = z.infer<typeof improvementSchema>;

/** `GET /agents/{id}/improvements` envelope. */
export const improvementListSchema = z.object({
  items: z.array(improvementSchema),
  next_cursor: z.string().nullable().optional(),
});
export type ImprovementList = z.infer<typeof improvementListSchema>;

/** One dry-run eval case (fixtures are scrubbed server-side). */
export const evalCaseSchema = z.object({
  id: z.uuid(),
  name: z.string(),
  agent_id: z.uuid().nullable().optional(),
  objective: z.string(),
  success_criteria: z.unknown(),
  fixture: z.unknown().optional(),
  enabled: z.boolean().default(true),
});
export type EvalCase = z.infer<typeof evalCaseSchema>;

/** `GET /eval-cases` envelope. */
export const evalCaseListSchema = z.object({
  items: z.array(evalCaseSchema),
  next_cursor: z.string().nullable().optional(),
});
export type EvalCaseList = z.infer<typeof evalCaseListSchema>;

/**
 * Human labels of fields that differ between the version a form was
 * editing (`base`) and the server's current agent — shown in the 409
 * reload prompt so the human sees what changed underneath them.
 */
export function diffAgentFields(base: Agent, current: Agent): string[] {
  const labels: string[] = [];
  if (base.name !== current.name) labels.push("Name");
  if ((base.role ?? null) !== (current.role ?? null)) labels.push("Role");
  if ((base.description ?? null) !== (current.description ?? null)) {
    labels.push("Description");
  }
  if (base.instructions !== current.instructions) labels.push("Instructions");
  if (
    (base.model_provider ?? null) !== (current.model_provider ?? null) ||
    (base.model_id ?? null) !== (current.model_id ?? null)
  ) {
    labels.push("Model");
  }
  if (base.skill_ids.join(",") !== current.skill_ids.join(",")) labels.push("Skills");
  if (base.memory_scope !== current.memory_scope) labels.push("Memory scope");
  if (base.status !== current.status) labels.push("Status");
  if (JSON.stringify(base.limits ?? {}) !== JSON.stringify(current.limits ?? {})) {
    labels.push("Limits");
  }
  return labels;
}
