import { z } from "zod";

/**
 * Schedule shapes (AUT-05) mirroring the AUT-01 `scheduled_jobs` /
 * `job_runs` rows as serialized by the API. Timestamps stay UTC
 * strings; the UI renders them local with a UTC tooltip.
 */
export const scheduleSchema = z.object({
  id: z.uuid(),
  project_id: z.uuid().nullable(),
  name: z.string(),
  cron: z.string(),
  timezone: z.string(),
  starts_at: z.string().nullable(),
  ends_at: z.string().nullable(),
  agent_id: z.uuid(),
  objective: z.string(),
  success_criteria: z.unknown(),
  budget: z.unknown(),
  enabled: z.boolean(),
  next_run_at: z.string().nullable(),
  last_run_at: z.string().nullable(),
  last_status: z.string().nullable().optional().default(null),
  misfire_policy: z.string(),
  retry_policy: z.object({
    max_attempts: z.number(),
    backoff_secs: z.number(),
  }),
  created_at: z.string(),
  updated_at: z.string(),
});
export type Schedule = z.infer<typeof scheduleSchema>;

export const scheduleListSchema = z.object({
  items: z.array(scheduleSchema),
  next_cursor: z.string().nullable().optional(),
});
export type ScheduleList = z.infer<typeof scheduleListSchema>;

export const scheduleRunSchema = z.object({
  id: z.uuid(),
  job_id: z.uuid(),
  task_id: z.uuid().nullable(),
  scheduled_for: z.string(),
  status: z.string(),
  attempt: z.number().int(),
  next_attempt_at: z.string().nullable(),
  started_at: z.string().nullable(),
  ended_at: z.string().nullable(),
  error: z.unknown().nullable(),
});
export type ScheduleRun = z.infer<typeof scheduleRunSchema>;

export const scheduleRunListSchema = z.object({
  items: z.array(scheduleRunSchema),
  next_cursor: z.string().nullable().optional(),
});
export type ScheduleRunList = z.infer<typeof scheduleRunListSchema>;

export const scheduleDeletedSchema = z.object({
  deleted: z.literal(true),
  id: z.uuid(),
});
export type ScheduleDeleted = z.infer<typeof scheduleDeletedSchema>;

/** Cron presets offered by the form/help (backend day-of-week: 1=Sunday … 7=Saturday, so Monday=2). */
export const CRON_PRESETS = [
  { label: "Every minute", value: "* * * * *" },
  { label: "Every 5 minutes", value: "*/5 * * * *" },
  { label: "Every 15 minutes", value: "*/15 * * * *" },
  { label: "Hourly at minute 0", value: "0 * * * *" },
  { label: "Daily at 09:00", value: "0 9 * * *" },
  { label: "Daily at 18:00", value: "0 18 * * *" },
  { label: "Weekly on Monday 09:00", value: "0 9 * * 2" },
  { label: "Weekly on Friday 17:00", value: "0 17 * * 6" },
  { label: "Monthly on 1st at 09:00", value: "0 9 1 * *" },
] as const;

/** Common IANA timezones offered by the form (the server validates any IANA name). */
export const TIMEZONES = [
  "UTC",
  "Europe/London",
  "Europe/Paris",
  "Europe/Berlin",
  "America/New_York",
  "America/Chicago",
  "America/Denver",
  "America/Los_Angeles",
  "America/Sao_Paulo",
  "Asia/Dubai",
  "Asia/Kolkata",
  "Asia/Shanghai",
  "Asia/Tokyo",
  "Australia/Sydney",
  "Pacific/Auckland",
] as const;

export const MISFIRE_POLICIES = [
  { value: "skip", label: "Skip missed occurrences" },
  { value: "run_once", label: "Run once for the latest missed occurrence" },
  { value: "catch_up", label: "Catch up missed occurrences (max 10)" },
] as const;
export type MisfirePolicy = (typeof MISFIRE_POLICIES)[number]["value"];

const DOW_NAMES: Record<string, string> = {
  "0": "Sunday",
  "1": "Sunday",
  "2": "Monday",
  "3": "Tuesday",
  "4": "Wednesday",
  "5": "Thursday",
  "6": "Friday",
  "7": "Saturday",
  sun: "Sunday",
  mon: "Monday",
  tue: "Tuesday",
  wed: "Wednesday",
  thu: "Thursday",
  fri: "Friday",
  sat: "Saturday",
};

const MONTH_NAMES: Record<string, number> = {
  jan: 1, feb: 2, mar: 3, apr: 4, may: 5, jun: 6,
  jul: 7, aug: 8, sep: 9, oct: 10, nov: 11, dec: 12,
};

function pad2(n: number): string {
  return String(n).padStart(2, "0");
}

/** Split a cron expression into the five semantic fields (6-field drops leading seconds). */
function fieldsOf(expr: string): string[] | null {
  const parts = expr.trim().split(/\s+/).filter(Boolean);
  if (parts.length === 5) return parts;
  if (parts.length === 6) return parts.slice(1);
  return null;
}

/**
 * Human-readable rendering of common cron patterns; `null` when the
 * expression is not a valid 5/6-field cron (the server is the final
 * validator). Day-of-week follows the backend `cron` crate:
 * 1=Sunday … 7=Saturday (0 also Sunday).
 */
export function describeCron(expr: string): string | null {
  if (validateCron(expr) != null) return null;
  const f = fieldsOf(expr);
  if (!f) return null;
  const [minute, hour, dom, month, dow] = f;

  if (minute === "*" && hour === "*" && dom === "*" && month === "*" && dow === "*") {
    return "Every minute";
  }
  const step = minute.match(/^\*\/(\d+)$/);
  if (step && hour === "*" && dom === "*" && month === "*" && dow === "*") {
    return `Every ${step[1]} minutes`;
  }
  const minuteNum = /^\d+$/.test(minute) ? Number(minute) : null;
  const hourNum = /^\d+$/.test(hour) ? Number(hour) : null;
  if (minuteNum != null && hour === "*" && dom === "*" && month === "*" && dow === "*") {
    return `Hourly at minute ${minuteNum}`;
  }
  const clock = hourNum != null && minuteNum != null ? `${pad2(hourNum)}:${pad2(minuteNum)}` : null;
  if (clock && dom === "*" && month === "*" && dow === "*") return `Daily at ${clock}`;
  if (clock && dom === "*" && month === "*") {
    const day = DOW_NAMES[dow.toLowerCase()];
    if (day) return `Weekly on ${day} at ${clock}`;
  }
  if (clock && month === "*" && dow === "*" && /^\d+$/.test(dom)) {
    return `Monthly on day ${dom} at ${clock}`;
  }
  return `Cron ${expr.trim()}`;
}

interface FieldSpec {
  label: string;
  min: number;
  max: number;
  names?: Record<string, number>;
  allowQuestion?: boolean;
}

const FIELD_SPECS_5: FieldSpec[] = [
  { label: "minute", min: 0, max: 59 },
  { label: "hour", min: 0, max: 23 },
  { label: "day-of-month", min: 1, max: 31, allowQuestion: true },
  { label: "month", min: 1, max: 12, names: MONTH_NAMES },
  { label: "day-of-week", min: 0, max: 7, allowQuestion: true },
];

const SECOND_SPEC: FieldSpec = { label: "second", min: 0, max: 59 };

function validateFieldToken(token: string, spec: FieldSpec): string | null {
  const [base, step] = token.split("/");
  if (step !== undefined && !/^\d+$/.test(step)) {
    return `${spec.label} step '${step}' must be a positive number`;
  }
  if (base === "*" || (spec.allowQuestion && base === "?") || base === "") {
    return base === "" ? `${spec.label} value is missing` : null;
  }
  const resolve = (raw: string): number | null => {
    const named = spec.names?.[raw.toLowerCase()];
    if (named != null) return named;
    if (!/^\d+$/.test(raw)) return null;
    return Number(raw);
  };
  const range = base.split("-");
  if (range.length > 2) return `${spec.label} range '${base}' is invalid`;
  for (const part of range) {
    const value = resolve(part);
    if (value == null) return `${spec.label} value '${part}' is not a number`;
    if (value < spec.min || value > spec.max) {
      return `${spec.label} value ${value} is out of range ${spec.min}-${spec.max}`;
    }
  }
  return null;
}

/**
 * Client-side cron validation mirroring the server (5-field, or
 * 6-field with leading seconds): returns a field error message or
 * `null` when valid. The server remains authoritative.
 */
export function validateCron(expr: string): string | null {
  const parts = expr.trim().split(/\s+/).filter(Boolean);
  if (parts.length !== 5 && parts.length !== 6) {
    return "Cron must have 5 or 6 fields (minute hour day-of-month month day-of-week)";
  }
  const specs = parts.length === 6 ? [SECOND_SPEC, ...FIELD_SPECS_5] : FIELD_SPECS_5;
  for (let i = 0; i < parts.length; i++) {
    const spec = specs[i];
    for (const token of parts[i].split(",")) {
      const err = validateFieldToken(token, spec);
      if (err) return `Invalid cron: ${err}`;
    }
  }
  return null;
}

/** Error code/message text from a run's structured error value. */
export function runErrorText(error: unknown): string | null {
  if (error == null || typeof error !== "object" || Array.isArray(error)) return null;
  const record = error as Record<string, unknown>;
  const code = typeof record.code === "string" ? record.code : null;
  const message = typeof record.message === "string" ? record.message : null;
  if (code && message) return `${code}: ${message}`;
  return code ?? message;
}
