import { z } from "zod";

/** Workflow definition/run shapes (AUT-03 API, AUT-05 nested run detail). */
export const workflowSchema = z.object({
  id: z.uuid(),
  project_id: z.uuid().nullable(),
  name: z.string(),
  description: z.string().nullable(),
  definition: z.unknown(),
  version: z.number().int(),
  status: z.string(),
  created_at: z.string(),
  updated_at: z.string(),
});
export type Workflow = z.infer<typeof workflowSchema>;

export const workflowListSchema = z.object({
  items: z.array(workflowSchema),
  next_cursor: z.string().nullable().optional(),
});
export type WorkflowList = z.infer<typeof workflowListSchema>;

export const workflowRunSchema = z.object({
  id: z.uuid(),
  workflow_id: z.uuid(),
  task_id: z.uuid().nullable(),
  status: z.string(),
  checkpoint: z.unknown(),
  started_at: z.string().nullable(),
  ended_at: z.string().nullable(),
  error: z.unknown().nullable(),
});
export type WorkflowRun = z.infer<typeof workflowRunSchema>;

export const workflowRunListSchema = z.object({
  items: z.array(workflowRunSchema),
  next_cursor: z.string().nullable().optional(),
});
export type WorkflowRunList = z.infer<typeof workflowRunListSchema>;

export const workflowStepStatusSchema = z.object({
  id: z.string(),
  type: z.string(),
  status: z.string(),
  depends_on: z.unknown().optional(),
  output: z.unknown().optional(),
});
export type WorkflowStepStatus = z.infer<typeof workflowStepStatusSchema>;

/** `GET /workflows/{id}/runs/{run_id}`: run + derived step statuses. */
export const workflowRunDetailSchema = workflowRunSchema.extend({
  steps: z.array(workflowStepStatusSchema),
});
export type WorkflowRunDetail = z.infer<typeof workflowRunDetailSchema>;
