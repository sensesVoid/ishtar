import { useEffect, useRef } from "react";
import { useQueryClient } from "@tanstack/react-query";

import { useEventStreamContext } from "@/app/event-stream";
import { apiFetch } from "@/lib/api";
import {
  agentListSchema,
  approvalListSchema,
  approvalSchema,
  executionListSchema,
  taskEventsSchema,
  taskListSchema,
  taskSchema,
  toolCallListSchema,
  type AgentList,
  type Approval,
  type ApprovalList,
  type ExecutionList,
  type Task,
  type TaskEvents,
  type TaskList,
  type ToolCallList,
} from "@/features/executions/types";

/**
 * API client for the Execution Monitor (AGT-06). Shapes mirror the
 * AGT-04/AGT-05 routes; the server status is always authoritative —
 * mutations return the server entity and callers invalidate queries
 * instead of optimistically completing anything.
 */

export interface ListTasksInput {
  status?: string;
  agentId?: string;
  projectId?: string;
}

/** `GET /tasks?status=&agent_id=&project_id=` */
export function listTasks(input: ListTasksInput = {}): Promise<TaskList> {
  const params = new URLSearchParams();
  if (input.status) params.set("status", input.status);
  if (input.agentId) params.set("agent_id", input.agentId);
  if (input.projectId) params.set("project_id", input.projectId);
  const suffix = params.toString() ? `?${params.toString()}` : "";
  return apiFetch(`/tasks${suffix}`, taskListSchema);
}

export interface ListHistoryInput {
  status?: string;
  agentId?: string;
  projectId?: string;
  /** Inclusive RFC 3339 lower bound on creation time. */
  from?: string;
  /** Exclusive RFC 3339 upper bound on creation time. */
  to?: string;
  cursor?: string;
  limit?: number;
}

/** `GET /history?status=&agent_id=&project_id=&from=&to=&cursor=&limit=` (AUT-05) */
export function listHistory(input: ListHistoryInput = {}): Promise<TaskList> {
  const params = new URLSearchParams();
  if (input.status) params.set("status", input.status);
  if (input.agentId) params.set("agent_id", input.agentId);
  if (input.projectId) params.set("project_id", input.projectId);
  if (input.from) params.set("from", input.from);
  if (input.to) params.set("to", input.to);
  if (input.cursor) params.set("cursor", input.cursor);
  params.set("limit", String(input.limit ?? 50));
  return apiFetch(`/history?${params.toString()}`, taskListSchema);
}

/** `GET /tasks/{id}` */
export function getTask(taskId: string): Promise<Task> {
  return apiFetch(`/tasks/${taskId}`, taskSchema);
}

/** `POST /tasks/{id}/cancel` with `{}`; returns the server task. */
export function cancelTask(taskId: string): Promise<Task> {
  return apiFetch(`/tasks/${taskId}/cancel`, taskSchema, {
    method: "POST",
    body: JSON.stringify({}),
  });
}

/** `POST /tasks/{id}/retry` with `{}`; returns the server task. */
export function retryTask(taskId: string): Promise<Task> {
  return apiFetch(`/tasks/${taskId}/retry`, taskSchema, {
    method: "POST",
    body: JSON.stringify({}),
  });
}

/** `GET /tasks/{id}/events?after=0` */
export function listTaskEvents(taskId: string): Promise<TaskEvents> {
  return apiFetch(`/tasks/${taskId}/events?after=0`, taskEventsSchema);
}

/** `GET /tasks/{id}/executions` */
export function listExecutions(taskId: string): Promise<ExecutionList> {
  return apiFetch(`/tasks/${taskId}/executions`, executionListSchema);
}

/** `GET /executions/{executionId}/tool-calls` */
export function listToolCalls(executionId: string): Promise<ToolCallList> {
  return apiFetch(`/executions/${executionId}/tool-calls`, toolCallListSchema);
}

export interface ListApprovalsInput {
  status?: string;
  taskId?: string;
}

/**
 * `GET /approvals?status=` — the server filters by status only, so a
 * `taskId` filter is applied client-side over the returned page.
 */
export async function listApprovals(
  input: ListApprovalsInput = {},
): Promise<ApprovalList> {
  const params = new URLSearchParams({ limit: "500" });
  if (input.status) params.set("status", input.status);
  const page = await apiFetch(`/approvals?${params.toString()}`, approvalListSchema);
  if (!input.taskId) return page;
  return {
    items: page.items.filter((approval) => approval.task_id === input.taskId),
    next_cursor: page.next_cursor,
  };
}

export interface DecideApprovalInput {
  /** `approve_once` | `reject` — there is intentionally no third option. */
  decision: "approve_once" | "reject";
  reason?: string;
}

/**
 * `POST /approvals/{id}/decision` — human-only; `decided_by` is set by
 * the server and is never sent by the client.
 */
export function decideApproval(
  approvalId: string,
  input: DecideApprovalInput,
): Promise<Approval> {
  const reason = input.reason?.trim();
  return apiFetch(`/approvals/${approvalId}/decision`, approvalSchema, {
    method: "POST",
    body: JSON.stringify({
      decision: input.decision,
      ...(reason ? { reason } : {}),
    }),
  });
}

/** `GET /agents` (names + model for list/detail headers). */
export function listAgents(): Promise<AgentList> {
  return apiFetch("/agents?limit=500", agentListSchema);
}

/** Query keys invalidated after approval/cancel/retry decisions. */
export const EXECUTION_QUERY_KEYS = [
  ["tasks"],
  ["task"],
  ["task-events"],
  ["task-executions"],
  ["tool-calls"],
  ["approvals"],
  ["pending-approvals"],
  ["artifacts"],
  ["memory-retrievals-task"],
] as const;

/** Polling fallback: 5s while the stream is not open, off while open. */
export function pollInterval(streamStatus: string): number | false {
  return streamStatus !== "open" ? 5000 : false;
}

/**
 * Invalidate execution queries when a relevant live event arrives, so
 * the header, timeline, inbox, and sidebar count track the server
 * without a refresh (SSE reconnect is handled by the shared stream).
 */
export function useExecutionLiveInvalidation(
  taskId?: string,
  opts: {
    executionIds?: ReadonlySet<string>;
    approvalIds?: ReadonlySet<string>;
  } = {},
): void {
  const { events } = useEventStreamContext();
  const queryClient = useQueryClient();
  const seenSeq = useRef(0);
  const executionKey = opts.executionIds ? [...opts.executionIds].sort().join(",") : "";
  const approvalKey = opts.approvalIds ? [...opts.approvalIds].sort().join(",") : "";

  useEffect(() => {
    const fresh = events.filter((event) => event.seq > seenSeq.current);
    if (fresh.length === 0) return;
    seenSeq.current = Math.max(...fresh.map((event) => event.seq));
    const relevant = fresh.some((event) => {
      if (event.type.startsWith("approval.")) return true;
      if (!taskId) {
        return (
          event.type.startsWith("task.") ||
          event.type.startsWith("execution.") ||
          event.type.startsWith("tool_call.") ||
          event.type === "artifact.created" ||
          event.type === "memory.retrieved"
        );
      }
      const executionIds = new Set(executionKey ? executionKey.split(",") : []);
      const approvalIds = new Set(approvalKey ? approvalKey.split(",") : []);
      const taskMatch =
        event.aggregate.id === taskId ||
        (event.data != null &&
          typeof event.data === "object" &&
          !Array.isArray(event.data) &&
          (event.data as Record<string, unknown>).task_id === taskId);
      if (taskMatch) return true;
      const data =
        event.data != null && typeof event.data === "object" && !Array.isArray(event.data)
          ? (event.data as Record<string, unknown>)
          : {};
      if (typeof data.execution_id === "string" && executionIds.has(data.execution_id)) {
        return true;
      }
      if (typeof data.approval_id === "string" && approvalIds.has(data.approval_id)) {
        return true;
      }
      return false;
    });
    if (!relevant) return;
    for (const key of EXECUTION_QUERY_KEYS) {
      void queryClient.invalidateQueries({ queryKey: [...key] });
    }
  }, [events, queryClient, taskId, executionKey, approvalKey]);
}
