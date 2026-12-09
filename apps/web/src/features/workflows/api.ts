import { apiFetch } from "@/lib/api";
import {
  workflowListSchema,
  workflowRunDetailSchema,
  workflowRunListSchema,
  workflowRunSchema,
  type WorkflowList,
  type WorkflowRun,
  type WorkflowRunDetail,
  type WorkflowRunList,
} from "@/features/workflows/types";

/** `GET /workflows?cursor=&limit=` */
export function listWorkflows(
  input: { cursor?: string; limit?: number } = {},
): Promise<WorkflowList> {
  const params = new URLSearchParams();
  if (input.cursor) params.set("cursor", input.cursor);
  params.set("limit", String(input.limit ?? 50));
  return apiFetch(`/workflows?${params.toString()}`, workflowListSchema);
}

/** `POST /workflows/{id}/run` (202) — creates the parent task + pending run. */
export function runWorkflow(workflowId: string): Promise<WorkflowRun> {
  return apiFetch(`/workflows/${workflowId}/run`, workflowRunSchema, {
    method: "POST",
    body: JSON.stringify({}),
  });
}

/** `GET /workflows/{id}/runs?cursor=&limit=` */
export function listWorkflowRuns(
  workflowId: string,
  input: { cursor?: string; limit?: number } = {},
): Promise<WorkflowRunList> {
  const params = new URLSearchParams();
  if (input.cursor) params.set("cursor", input.cursor);
  params.set("limit", String(input.limit ?? 50));
  return apiFetch(
    `/workflows/${workflowId}/runs?${params.toString()}`,
    workflowRunListSchema,
  );
}

/** `GET /workflows/{id}/runs/{runId}` — run detail with step statuses + checkpoint. */
export function getWorkflowRunDetail(
  workflowId: string,
  runId: string,
): Promise<WorkflowRunDetail> {
  return apiFetch(
    `/workflows/${workflowId}/runs/${runId}`,
    workflowRunDetailSchema,
  );
}
