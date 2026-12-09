import { apiFetch } from "@/lib/api";
import {
  scheduleDeletedSchema,
  scheduleListSchema,
  scheduleRunListSchema,
  scheduleRunSchema,
  scheduleSchema,
  type Schedule,
  type ScheduleDeleted,
  type ScheduleList,
  type ScheduleRun,
  type ScheduleRunList,
} from "@/features/schedules/types";

/**
 * API client for schedules (AUT-05) over the AUT-01 repository
 * routes. Server status is authoritative: mutations return the
 * server entity and callers invalidate queries.
 */
export interface ScheduleInput {
  name: string;
  project_id?: string | null;
  agent_id: string;
  objective: string;
  success_criteria?: unknown;
  budget?: unknown;
  cron: string;
  timezone: string;
  starts_at?: string | null;
  ends_at?: string | null;
  enabled: boolean;
  misfire_policy: string;
  retry_policy: { max_attempts: number; backoff_secs: number };
}

export interface SchedulePatchInput {
  project_id?: string | null;
  agent_id?: string;
  name?: string;
  objective?: string;
  success_criteria?: unknown;
  budget?: unknown;
  cron?: string;
  timezone?: string;
  starts_at?: string | null;
  ends_at?: string | null;
  enabled?: boolean;
  misfire_policy?: string;
  retry_policy?: { max_attempts: number; backoff_secs: number };
}

export interface ListSchedulesInput {
  cursor?: string;
  limit?: number;
  search?: string;
  enabled?: boolean;
}

/** `GET /schedules?cursor=&limit=&search=&enabled=` */
export function listSchedules(input: ListSchedulesInput = {}): Promise<ScheduleList> {
  const params = new URLSearchParams();
  if (input.cursor) params.set("cursor", input.cursor);
  params.set("limit", String(input.limit ?? 50));
  if (input.search?.trim()) params.set("search", input.search.trim());
  if (input.enabled != null) params.set("enabled", String(input.enabled));
  return apiFetch(`/schedules?${params.toString()}`, scheduleListSchema);
}

/** `GET /schedules/{id}` */
export function getSchedule(scheduleId: string): Promise<Schedule> {
  return apiFetch(`/schedules/${scheduleId}`, scheduleSchema);
}

/** `POST /schedules` — creates with computed `next_run_at` (201). */
export function createSchedule(input: ScheduleInput): Promise<Schedule> {
  return apiFetch("/schedules", scheduleSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

/** `PUT /schedules/{id}` — presence-aware patch; `{enabled}` toggles. */
export function updateSchedule(
  scheduleId: string,
  patch: SchedulePatchInput,
): Promise<Schedule> {
  return apiFetch(`/schedules/${scheduleId}`, scheduleSchema, {
    method: "PUT",
    body: JSON.stringify(patch),
  });
}

/** `DELETE /schedules/{id}` — hard delete (runs cascade). */
export function deleteSchedule(scheduleId: string): Promise<ScheduleDeleted> {
  return apiFetch(`/schedules/${scheduleId}`, scheduleDeletedSchema, {
    method: "DELETE",
  });
}

/**
 * `POST /schedules/{id}/run` (202) — manual run: creates the task +
 * pending run; the server leaves `next_run_at` unchanged.
 */
export function runScheduleNow(scheduleId: string): Promise<ScheduleRun> {
  return apiFetch(`/schedules/${scheduleId}/run`, scheduleRunSchema, {
    method: "POST",
    body: JSON.stringify({}),
  });
}

/** `GET /schedules/{id}/runs?cursor=&limit=` */
export function listScheduleRuns(
  scheduleId: string,
  input: { cursor?: string; limit?: number } = {},
): Promise<ScheduleRunList> {
  const params = new URLSearchParams();
  if (input.cursor) params.set("cursor", input.cursor);
  params.set("limit", String(input.limit ?? 50));
  return apiFetch(
    `/schedules/${scheduleId}/runs?${params.toString()}`,
    scheduleRunListSchema,
  );
}

/** `GET /schedules/{id}/runs/{runId}` */
export function getScheduleRun(
  scheduleId: string,
  runId: string,
): Promise<ScheduleRun> {
  return apiFetch(`/schedules/${scheduleId}/runs/${runId}`, scheduleRunSchema);
}
