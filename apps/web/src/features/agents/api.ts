import { apiFetch } from "@/lib/api";
import { taskSchema, type Task } from "@/features/executions/types";
import { newIdempotencyKey } from "@/features/memory/api";
import {
  agentListSchema,
  agentSchema,
  agentToolsSchema,
  agentVersionListSchema,
  evalCaseListSchema,
  evalCaseSchema,
  improvementListSchema,
  improvementSchema,
  toolListSchema,
  type Agent,
  type AgentLimits,
  type AgentList,
  type AgentTools,
  type AgentVersionList,
  type EvalCase,
  type EvalCaseList,
  type Improvement,
  type ImprovementList,
  type MemoryScope,
  type AgentStatus,
  type ToolList,
} from "@/features/agents/types";

/**
 * API client for the Agent Manager (AGT-07). Shapes mirror the AGT-01
 * agent routes, the AGT-07 tool projection/assignment routes, and the
 * AGT-04 task creation route. Saves send only ids + config: skill
 * references are numeric Mem_Gods ids (`skill_ids`) and tool
 * references are registry keys (`tool_keys`) — never skill bodies,
 * names, or trigger caches. The server status/version is always
 * authoritative; nothing here completes optimistically.
 */

/** Values produced by the agent form, before wire conversion. */
export interface AgentFormValues {
  name: string;
  description: string;
  role: string;
  instructions: string;
  modelProvider: string | null;
  modelId: string | null;
  skillIds: number[];
  toolKeys: string[];
  memoryScope: MemoryScope;
  limits: AgentLimits;
  status: AgentStatus;
}

export interface CreateAgentInput {
  name: string;
  description?: string | null;
  role?: string | null;
  instructions: string;
  model_provider?: string | null;
  model_id?: string | null;
  skill_ids: number[];
  memory_scope: MemoryScope;
  permissions?: unknown;
  limits: Record<string, unknown>;
  status: AgentStatus;
}

export interface UpdateAgentInput extends CreateAgentInput {
  expected_version: number;
}

/** Convert UI limit fields to the validated wire object (omits unset). */
export function limitsToWire(limits: AgentLimits): Record<string, unknown> {
  const wire: Record<string, unknown> = {};
  if (limits.maxDurationMs != null) wire.max_duration_ms = limits.maxDurationMs;
  if (limits.maxTokens != null) wire.max_tokens = limits.maxTokens;
  if (limits.maxToolCalls != null) wire.max_tool_calls = limits.maxToolCalls;
  if (limits.maxCostUsd != null) wire.max_cost_usd = limits.maxCostUsd;
  return wire;
}

/**
 * Build a create payload from form values: ids + config only. Blank
 * optional text and an unselected model are omitted entirely; the
 * model provider/id pair is always sent together or not at all.
 */
export function toCreateAgentInput(values: AgentFormValues): CreateAgentInput {
  const description = values.description.trim();
  const role = values.role.trim();
  const hasModel = values.modelProvider != null && values.modelId != null;
  return {
    name: values.name.trim(),
    ...(description ? { description } : {}),
    ...(role ? { role } : {}),
    instructions: values.instructions.trim(),
    ...(hasModel
      ? { model_provider: values.modelProvider, model_id: values.modelId }
      : {}),
    skill_ids: [...values.skillIds],
    memory_scope: values.memoryScope,
    permissions: {},
    limits: limitsToWire(values.limits),
    status: values.status,
  };
}

/**
 * Build an update payload: same ids+config discipline as create, plus
 * the optimistic-concurrency `expected_version`. Blank optional text
 * is sent as explicit `null` (the server reads that as "clear"), and
 * the model pair is sent as `null`s to clear a previous selection.
 * `permissions` is the agent's existing stored value, preserved
 * verbatim — the UI never edits free-form permission JSON.
 */
export function toUpdateAgentInput(
  values: AgentFormValues,
  expectedVersion: number,
  permissions: unknown,
): UpdateAgentInput {
  const description = values.description.trim();
  const role = values.role.trim();
  return {
    expected_version: expectedVersion,
    name: values.name.trim(),
    description: description || null,
    role: role || null,
    instructions: values.instructions.trim(),
    model_provider: values.modelProvider,
    model_id: values.modelId,
    skill_ids: [...values.skillIds],
    memory_scope: values.memoryScope,
    permissions: permissions ?? {},
    limits: limitsToWire(values.limits),
    status: values.status,
  };
}

/** `GET /agents?status=&limit=500` — newest first. */
export function listAgents(status?: string): Promise<AgentList> {
  const params = new URLSearchParams({ limit: "500" });
  if (status) params.set("status", status);
  return apiFetch(`/agents?${params.toString()}`, agentListSchema);
}

/** `GET /agents/{id}` */
export function getAgent(agentId: string): Promise<Agent> {
  return apiFetch(`/agents/${agentId}`, agentSchema);
}

/** `POST /agents` — creates at version 1. */
export function createAgent(input: CreateAgentInput): Promise<Agent> {
  return apiFetch("/agents", agentSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

/** `PUT /agents/{id}` — `{expected_version, ...}`; stale versions 409. */
export function updateAgent(
  agentId: string,
  input: UpdateAgentInput,
): Promise<Agent> {
  return apiFetch(`/agents/${agentId}`, agentSchema, {
    method: "PUT",
    body: JSON.stringify(input),
  });
}

/** `GET /agents/{id}/versions` — immutable snapshots, ascending. */
export function listAgentVersions(agentId: string): Promise<AgentVersionList> {
  return apiFetch(`/agents/${agentId}/versions`, agentVersionListSchema);
}

/** `GET /tools` — the registry projection (key/name/risk/enabled). */
export function listTools(): Promise<ToolList> {
  return apiFetch("/tools", toolListSchema);
}

/** `GET /agents/{id}/tools` — one agent's assignments. */
export function listAgentTools(agentId: string): Promise<AgentTools> {
  return apiFetch(`/agents/${agentId}/tools`, agentToolsSchema);
}

/** `PUT /agents/{id}/tools` — full-replace assignment sync by key. */
export function replaceAgentTools(
  agentId: string,
  toolKeys: string[],
): Promise<AgentTools> {
  return apiFetch(`/agents/${agentId}/tools`, agentToolsSchema, {
    method: "PUT",
    body: JSON.stringify({ tool_keys: toolKeys }),
  });
}

/**
 * Improvement client (EXT-01): generation stores a `proposed` patch
 * only; evaluation is dry-run; approval marks `approved`; publish
 * creates one new agent version. Payloads carry ids/keys only.
 */

/** `GET /agents/{id}/improvements` — history, newest first. */
export function listImprovements(agentId: string): Promise<ImprovementList> {
  return apiFetch(`/agents/${agentId}/improvements`, improvementListSchema);
}

export interface CreateImprovementInput {
  base_version: number;
  /** Absent = server selects recent failed/weak tasks; `[]` = none. */
  task_ids?: string[];
}

/** `POST /agents/{id}/improvements` — generate + validate (201). */
export function createImprovement(
  agentId: string,
  input: CreateImprovementInput,
): Promise<Improvement> {
  return apiFetch(`/agents/${agentId}/improvements`, improvementSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

/** `GET /improvements/{id}` — proposal + eval + diff (+ monitoring). */
export function getImprovement(id: string): Promise<Improvement> {
  return apiFetch(`/improvements/${id}`, improvementSchema);
}

/** `POST /improvements/{id}/evaluate` — dry-run; stores the report. */
export function evaluateImprovement(id: string): Promise<Improvement> {
  return apiFetch(`/improvements/${id}/evaluate`, improvementSchema, {
    method: "POST",
  });
}

/** `POST /improvements/{id}/decision` — approve/reject (never applies). */
export function decideImprovement(
  id: string,
  decision: "approve" | "reject",
  reason?: string,
): Promise<Improvement> {
  return apiFetch(`/improvements/${id}/decision`, improvementSchema, {
    method: "POST",
    body: JSON.stringify({
      decision,
      ...(reason?.trim() ? { reason: reason.trim() } : {}),
    }),
  });
}

/** `POST /improvements/{id}/publish` — creates one new agent version. */
export function publishImprovement(id: string): Promise<Improvement> {
  return apiFetch(`/improvements/${id}/publish`, improvementSchema, {
    method: "POST",
  });
}

/** `POST /agents/{id}/improvements/rollback` — old snapshot as a new version. */
export function rollbackAgent(
  agentId: string,
  version: number,
  expectedVersion: number,
): Promise<Agent> {
  return apiFetch(`/agents/${agentId}/improvements/rollback`, agentSchema, {
    method: "POST",
    body: JSON.stringify({ version, expected_version: expectedVersion }),
  });
}

/** `GET /eval-cases?agent_id=` — enabled + disabled cases. */
export function listEvalCases(agentId?: string): Promise<EvalCaseList> {
  const path = agentId ? `/eval-cases?agent_id=${agentId}` : "/eval-cases";
  return apiFetch(path, evalCaseListSchema);
}

export interface CreateEvalCaseInput {
  name: string;
  agent_id?: string | null;
  objective: string;
  success_criteria: unknown;
  fixture?: Record<string, unknown>;
  enabled?: boolean;
}

/** `POST /eval-cases` (201). */
export function createEvalCase(input: CreateEvalCaseInput): Promise<EvalCase> {
  return apiFetch("/eval-cases", evalCaseSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

export interface CreateTaskForAgentInput {
  agentId: string;
  objective: string;
  /** Free-form success criteria text, sent as the task's criteria value. */
  successCriteria?: string;
}

/**
 * `POST /tasks` (202) with an `Idempotency-Key` header so a retry of
 * the same submit replays the original task instead of duplicating it.
 * Returns the server task; callers render its authoritative status.
 */
export function createTaskForAgent(input: CreateTaskForAgentInput): Promise<Task> {
  const criteria = input.successCriteria?.trim();
  return apiFetch("/tasks", taskSchema, {
    method: "POST",
    headers: { "Idempotency-Key": newIdempotencyKey() },
    body: JSON.stringify({
      agent_id: input.agentId,
      objective: input.objective.trim(),
      ...(criteria ? { success_criteria: criteria } : {}),
    }),
  });
}
