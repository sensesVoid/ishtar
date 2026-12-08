import { z } from "zod";

import { eventEnvelopeSchema } from "@/lib/schemas";

/** Every known task status (AGT-04 `TaskStatus::ALL`). */
export const TASK_STATUSES = [
  "CREATED",
  "PLANNING",
  "READY",
  "RUNNING",
  "WAITING_APPROVAL",
  "WAITING_DEPENDENCY",
  "VALIDATING",
  "COMPLETED",
  "FAILED",
  "CANCELLED",
  "EXPIRED",
] as const;

export type TaskStatus = (typeof TASK_STATUSES)[number];

/** Terminal: no outgoing transitions, no cancel/retry actions. */
export const TERMINAL_STATUSES: readonly TaskStatus[] = ["COMPLETED", "CANCELLED"];
/** Retry sources (`FAILED|EXPIRED -> READY`). */
export const RETRYABLE_STATUSES: readonly TaskStatus[] = ["FAILED", "EXPIRED"];
/** Active states with a `CANCELLED` arrow in `TaskStateMachine`. */
export const CANCELLABLE_STATUSES: readonly TaskStatus[] = [
  "CREATED",
  "PLANNING",
  "READY",
  "RUNNING",
  "WAITING_APPROVAL",
  "WAITING_DEPENDENCY",
  "VALIDATING",
];

export function isTerminalStatus(status: TaskStatus): boolean {
  return TERMINAL_STATUSES.includes(status);
}
export function canCancel(status: TaskStatus): boolean {
  return CANCELLABLE_STATUSES.includes(status);
}
export function canRetry(status: TaskStatus): boolean {
  return RETRYABLE_STATUSES.includes(status);
}

/** A persisted task; mirrors `Task` in `ishtar-domain` (AGT-04). */
export const taskSchema = z.object({
  id: z.uuid(),
  project_id: z.uuid().nullable(),
  agent_id: z.uuid(),
  parent_task_id: z.uuid().nullable(),
  objective: z.string(),
  success_criteria: z.unknown(),
  plan: z.unknown().nullable(),
  status: z.enum(TASK_STATUSES),
  priority: z.number().int(),
  budget: z.unknown(),
  usage: z.unknown(),
  version: z.number().int(),
  idempotency_key: z.string().nullable(),
  created_at: z.string(),
  started_at: z.string().nullable(),
  ended_at: z.string().nullable(),
  error: z.unknown().nullable(),
});
export type Task = z.infer<typeof taskSchema>;

export const taskListSchema = z.object({
  items: z.array(taskSchema),
  next_cursor: z.string().nullable().optional(),
});
export type TaskList = z.infer<typeof taskListSchema>;

/** One execution attempt; mirrors `Execution` (AGT-04). */
export const executionSchema = z.object({
  id: z.uuid(),
  task_id: z.uuid(),
  attempt: z.number().int(),
  status: z.enum(["RUNNING", "SUCCEEDED", "FAILED", "INTERRUPTED"]),
  opencode_session_id: z.string().nullable(),
  usage: z.unknown(),
  started_at: z.string(),
  ended_at: z.string().nullable(),
  error: z.unknown().nullable(),
});
export type Execution = z.infer<typeof executionSchema>;

export const executionListSchema = z.object({
  items: z.array(executionSchema),
  next_cursor: z.string().nullable().optional(),
});
export type ExecutionList = z.infer<typeof executionListSchema>;

/** One persisted tool call; mirrors `ToolCall` (AGT-04). */
export const toolCallSchema = z.object({
  id: z.uuid(),
  execution_id: z.uuid(),
  tool_key: z.string(),
  args: z.unknown(),
  result: z.unknown().nullable(),
  status: z.enum(["running", "succeeded", "failed", "denied"]),
  risk: z.string(),
  approval_id: z.uuid().nullable(),
  started_at: z.string(),
  ended_at: z.string().nullable(),
  error: z.unknown().nullable(),
  opencode_call_id: z.string().nullable(),
});
export type ToolCall = z.infer<typeof toolCallSchema>;

export const toolCallListSchema = z.object({
  items: z.array(toolCallSchema),
  next_cursor: z.string().nullable().optional(),
});
export type ToolCallList = z.infer<typeof toolCallListSchema>;

/** One persisted approval; mirrors `Approval` (AGT-05). */
export const approvalSchema = z.object({
  id: z.uuid(),
  task_id: z.uuid(),
  execution_id: z.uuid().nullable(),
  tool_call_id: z.uuid().nullable(),
  agent_id: z.uuid(),
  action: z.string(),
  payload_hash: z.string(),
  payload: z.unknown(),
  target: z.string().nullable(),
  risk: z.string(),
  status: z.enum(["pending", "approved", "rejected", "expired"]),
  requested_at: z.string(),
  decided_at: z.string().nullable(),
  decided_by: z.string().nullable(),
  reason: z.string().nullable(),
  expires_at: z.string(),
  approval_id: z.uuid(),
  native: z.boolean(),
  mcp: z.boolean(),
  channel: z.string().nullable(),
  request_id: z.string().nullable(),
  opencode_session_id: z.string().nullable(),
});
export type Approval = z.infer<typeof approvalSchema>;

export const approvalListSchema = z.object({
  items: z.array(approvalSchema),
  next_cursor: z.string().nullable().optional(),
});
export type ApprovalList = z.infer<typeof approvalListSchema>;

/** `GET /tasks/{id}/events` envelope: the shared event-envelope shape. */
export const taskEventsSchema = z.object({
  items: z.array(eventEnvelopeSchema),
  next_cursor: z.string().nullable().optional(),
});
export type TaskEvents = z.infer<typeof taskEventsSchema>;
export type TaskEvent = z.infer<typeof eventEnvelopeSchema>;

/** Minimal agent shape for names/models (AGT-01 `Agent` projection). */
export const agentSummarySchema = z.object({
  id: z.uuid(),
  name: z.string(),
  model_provider: z.string().nullable().optional(),
  model_id: z.string().nullable().optional(),
});
export type AgentSummary = z.infer<typeof agentSummarySchema>;

export const agentListSchema = z.object({
  items: z.array(agentSummarySchema),
  next_cursor: z.string().nullable().optional(),
});
export type AgentList = z.infer<typeof agentListSchema>;

/** Keys that must never be rendered, at any depth. */
const SECRET_KEYS = new Set(["_execution_token", "execution_token"]);

/**
 * Recursively remove execution-token keys from unknown JSON so neither the
 * key nor its value can render (defense in depth over server scrubbing).
 */
export function scrubUnknown(value: unknown): unknown {
  if (Array.isArray(value)) {
    return value.map((item) => scrubUnknown(item));
  }
  if (value != null && typeof value === "object") {
    const out: Record<string, unknown> = {};
    for (const [key, entry] of Object.entries(value as Record<string, unknown>)) {
      if (SECRET_KEYS.has(key)) continue;
      out[key] = scrubUnknown(entry);
    }
    return out;
  }
  return value;
}

/** Pretty JSON of a scrubbed value, safe to render in a `<pre>`. */
export function scrubbedJson(value: unknown): string {
  return JSON.stringify(scrubUnknown(value), null, 2);
}

/** Read a string field out of unknown JSON data. */
export function dataString(data: unknown, key: string): string | null {
  if (data != null && typeof data === "object" && !Array.isArray(data)) {
    const value = (data as Record<string, unknown>)[key];
    return typeof value === "string" && value !== "" ? value : null;
  }
  return null;
}

/** Read an unknown field out of unknown JSON data. */
export function dataField(data: unknown, key: string): unknown {
  if (data != null && typeof data === "object" && !Array.isArray(data)) {
    return (data as Record<string, unknown>)[key];
  }
  return undefined;
}

/** Format an ISO timestamp; unparsable values pass through. */
export function formatTime(value: string | null | undefined): string {
  if (!value) return "—";
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? value : date.toLocaleString();
}

/** Milliseconds between two ISO timestamps, or null when unusable. */
export function durationMs(
  start: string | null | undefined,
  end: string | null | undefined,
): number | null {
  if (!start) return null;
  const startMs = new Date(start).getTime();
  const endMs = end ? new Date(end).getTime() : Date.now();
  if (Number.isNaN(startMs) || Number.isNaN(endMs) || endMs < startMs) return null;
  return endMs - startMs;
}

/** Human duration: `500ms`, `5s`, `1m 5s`, `1h 2m`. */
export function formatDuration(ms: number | null): string {
  if (ms == null) return "—";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const totalSeconds = Math.round(ms / 1000);
  if (totalSeconds < 60) return `${totalSeconds}s`;
  const minutes = Math.floor(totalSeconds / 60);
  const seconds = totalSeconds % 60;
  if (minutes < 60) return seconds ? `${minutes}m ${seconds}s` : `${minutes}m`;
  const hours = Math.floor(minutes / 60);
  const restMinutes = minutes % 60;
  return restMinutes ? `${hours}h ${restMinutes}m` : `${hours}h`;
}

function numberAt(value: unknown, keys: string[]): number | null {
  if (value == null || typeof value !== "object" || Array.isArray(value)) return null;
  const record = value as Record<string, unknown>;
  for (const key of keys) {
    const entry = record[key];
    if (typeof entry === "number" && Number.isFinite(entry)) return entry;
  }
  return null;
}

/** Best-effort token total from a task/execution `usage` object. */
export function tokenTotal(usage: unknown): number | null {
  const direct = numberAt(usage, ["total_tokens", "tokens", "totalTokens"]);
  if (direct != null) return direct;
  const input = numberAt(usage, ["input_tokens", "prompt_tokens"]);
  const output = numberAt(usage, ["output_tokens", "completion_tokens"]);
  if (input != null || output != null) return (input ?? 0) + (output ?? 0);
  return null;
}

/** Token count for display: the number, or an em dash when unknown. */
export function formatTokens(usage: unknown): string {
  const total = tokenTotal(usage);
  return total == null ? "—" : String(total);
}

/** Truncated objective excerpt for list rows. */
export function objectiveExcerpt(objective: string, max = 120): string {
  const flat = objective.replace(/\s+/g, " ").trim();
  return flat.length > max ? `${flat.slice(0, max - 1)}…` : flat;
}

/**
 * Artifact ids linked to a task execution, from every trusted source:
 * `execution.completed` `artifacts`/`artifact_ids`, `artifact.create`
 * tool-call results (`artifact_id`), and `artifact.created` events.
 * Callers intersect with the known artifact list — unknown ids render
 * nothing.
 */
export function collectArtifactIds(
  events: TaskEvent[],
  toolCalls: ToolCall[],
): string[] {
  const ids = new Set<string>();
  const add = (value: unknown) => {
    if (typeof value === "string" && value !== "") ids.add(value);
  };
  const addAll = (value: unknown) => {
    if (Array.isArray(value)) value.forEach(add);
  };
  for (const event of events) {
    if (event.type === "execution.completed") {
      addAll(dataField(event.data, "artifacts"));
      addAll(dataField(event.data, "artifact_ids"));
      const detail = dataField(event.data, "detail");
      addAll(dataField(detail, "artifacts"));
      addAll(dataField(detail, "artifact_ids"));
    }
    if (event.type === "artifact.created") {
      add(dataField(event.data, "id") ?? event.aggregate.id);
    }
    if (event.type === "tool_call.completed") {
      add(dataField(dataField(event.data, "result"), "artifact_id"));
    }
  }
  for (const call of toolCalls) {
    add(dataField(call.result, "artifact_id"));
  }
  return [...ids];
}

/**
 * Whether a live SSE event belongs to a task: aggregate matches the task,
 * `data.task_id` matches, the execution is one of the task's executions,
 * or the approval is resolvable to one of the task's approvals.
 */
export function isRelevantToTask(
  event: TaskEvent,
  taskId: string,
  opts: { executionIds?: ReadonlySet<string>; approvalIds?: ReadonlySet<string> } = {},
): boolean {
  if (event.aggregate.id === taskId) return true;
  if (dataString(event.data, "task_id") === taskId) return true;
  const executionId = dataString(event.data, "execution_id");
  if (executionId && opts.executionIds?.has(executionId)) return true;
  if (
    event.aggregate.type === "execution" &&
    opts.executionIds?.has(event.aggregate.id)
  ) {
    return true;
  }
  const approvalId = dataString(event.data, "approval_id");
  if (approvalId && opts.approvalIds?.has(approvalId)) return true;
  return false;
}

/** Error message for display from an unknown thrown value. */
export function errorMessage(error: unknown, fallback = "Something went wrong"): string {
  return error instanceof Error ? error.message : fallback;
}
