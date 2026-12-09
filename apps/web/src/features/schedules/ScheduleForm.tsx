import { useState } from "react";

import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { CronHelp } from "@/features/schedules/CronHelp";
import type { ScheduleInput } from "@/features/schedules/api";
import {
  CRON_PRESETS,
  MISFIRE_POLICIES,
  TIMEZONES,
  describeCron,
  validateCron,
  type Schedule,
} from "@/features/schedules/types";
import { ApiError } from "@/lib/api";

export interface ScheduleFormOption {
  id: string;
  name: string;
}

export interface ScheduleFormProps {
  /** Existing schedule when editing; omitted when creating. */
  initial?: Schedule | null;
  agents: ScheduleFormOption[];
  projects: ScheduleFormOption[];
  onSubmit: (input: ScheduleInput) => Promise<void>;
  onCancel: () => void;
  submitLabel?: string;
}

const selectClass =
  "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm";

/** ISO instant -> `datetime-local` value in the viewer's local timezone. */
function toLocalInput(iso: string | null | undefined): string {
  if (!iso) return "";
  const date = new Date(iso);
  if (Number.isNaN(date.getTime())) return "";
  const pad = (n: number) => String(n).padStart(2, "0");
  return `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}T${pad(date.getHours())}:${pad(date.getMinutes())}`;
}

function fromLocalInput(value: string): string | null {
  if (!value) return null;
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? null : date.toISOString();
}

/**
 * Create/edit schedule form (AUT-05): name, project, agent, objective,
 * success criteria (JSON), cron with presets + live human-readable
 * preview and field validation, timezone, start/end window, misfire
 * policy, retry policy, and the enabled flag. The server validates
 * again and its field errors are mapped back onto the fields.
 */
export function ScheduleForm({
  initial,
  agents,
  projects,
  onSubmit,
  onCancel,
  submitLabel,
}: ScheduleFormProps) {
  const [name, setName] = useState(initial?.name ?? "");
  const [projectId, setProjectId] = useState(initial?.project_id ?? "");
  const [agentId, setAgentId] = useState(initial?.agent_id ?? "");
  const [objective, setObjective] = useState(initial?.objective ?? "");
  const [successCriteria, setSuccessCriteria] = useState(() =>
    initial ? JSON.stringify(initial.success_criteria ?? {}, null, 2) : "{}",
  );
  const [cron, setCron] = useState(initial?.cron ?? "0 9 * * *");
  const [timezone, setTimezone] = useState(initial?.timezone ?? "UTC");
  const [startsAt, setStartsAt] = useState(toLocalInput(initial?.starts_at));
  const [endsAt, setEndsAt] = useState(toLocalInput(initial?.ends_at));
  const [enabled, setEnabled] = useState(initial?.enabled ?? true);
  const [misfirePolicy, setMisfirePolicy] = useState(initial?.misfire_policy ?? "skip");
  const [maxAttempts, setMaxAttempts] = useState(
    String(initial?.retry_policy.max_attempts ?? 3),
  );
  const [backoffSecs, setBackoffSecs] = useState(
    String(initial?.retry_policy.backoff_secs ?? 60),
  );
  const [errors, setErrors] = useState<Record<string, string>>({});
  const [formError, setFormError] = useState<string | null>(null);
  const [submitting, setSubmitting] = useState(false);

  const cronError = cron ? validateCron(cron) : "Cron expression is required";
  const cronHuman = !cronError ? describeCron(cron) : null;

  const fieldError = (field: string) =>
    errors[field] || (field === "cron" ? cronError : null);

  async function handleSubmit(event: React.FormEvent) {
    event.preventDefault();
    const next: Record<string, string> = {};
    if (!name.trim()) next.name = "Name is required";
    if (!agentId) next.agent_id = "Agent is required";
    if (!objective.trim()) next.objective = "Objective is required";
    if (cronError) next.cron = cronError;
    if (!timezone) next.timezone = "Timezone is required";

    let criteria: unknown = {};
    try {
      criteria = JSON.parse(successCriteria || "{}");
    } catch {
      next.success_criteria = "Success criteria must be valid JSON";
    }

    const startsIso = fromLocalInput(startsAt);
    const endsIso = fromLocalInput(endsAt);
    if (startsIso && endsIso && endsIso <= startsIso) {
      next.ends_at = "End must be after start";
    }
    const attempts = Number.parseInt(maxAttempts, 10);
    if (!Number.isInteger(attempts) || attempts < 1) {
      next.retry_policy = "Max attempts must be a positive integer";
    }
    const backoff = Number.parseInt(backoffSecs, 10);
    if (!Number.isInteger(backoff) || backoff < 1) {
      next.retry_policy = "Backoff seconds must be a positive integer";
    }

    setErrors(next);
    setFormError(null);
    if (Object.keys(next).length > 0) return;

    setSubmitting(true);
    try {
      await onSubmit({
        name: name.trim(),
        project_id: projectId || null,
        agent_id: agentId,
        objective: objective.trim(),
        success_criteria: criteria,
        cron: cron.trim(),
        timezone,
        starts_at: startsIso,
        ends_at: endsIso,
        enabled,
        misfire_policy: misfirePolicy,
        retry_policy: { max_attempts: attempts, backoff_secs: backoff },
      });
    } catch (error) {
      if (error instanceof ApiError) {
        const details = error.details;
        const field =
          details != null && typeof details === "object" && !Array.isArray(details)
            ? (details as Record<string, unknown>).field
            : null;
        if (typeof field === "string") {
          setErrors({ [field]: error.message });
        } else {
          setFormError(error.message);
        }
      } else {
        setFormError(error instanceof Error ? error.message : "Could not save the schedule.");
      }
    } finally {
      setSubmitting(false);
    }
  }

  const errorText = (field: string) => {
    const message = fieldError(field);
    return message ? (
      <p className="text-sm text-destructive" role="alert">
        {message}
      </p>
    ) : null;
  };

  return (
    <Card>
      <CardHeader>
        <CardTitle>{initial ? "Edit schedule" : "Create schedule"}</CardTitle>
        <CardDescription>
          Configure a recurring agent run. Times are stored in UTC; the schedule fires in
          its configured timezone.
        </CardDescription>
      </CardHeader>
      <CardContent>
        <form onSubmit={(e) => void handleSubmit(e)} className="space-y-4" noValidate>
          <div className="space-y-1.5">
            <Label htmlFor="schedule-name">Name</Label>
            <Input
              id="schedule-name"
              value={name}
              onChange={(e) => setName(e.target.value)}
              placeholder="Daily status report"
            />
            {errorText("name")}
          </div>

          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="schedule-agent">Agent</Label>
              <select
                id="schedule-agent"
                className={selectClass}
                value={agentId}
                onChange={(e) => setAgentId(e.target.value)}
              >
                <option value="">Select an agent</option>
                {agents.map((agent) => (
                  <option key={agent.id} value={agent.id}>
                    {agent.name}
                  </option>
                ))}
              </select>
              {errorText("agent_id")}
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="schedule-project">Project (optional)</Label>
              <select
                id="schedule-project"
                className={selectClass}
                value={projectId}
                onChange={(e) => setProjectId(e.target.value)}
              >
                <option value="">Unfiled</option>
                {projects.map((project) => (
                  <option key={project.id} value={project.id}>
                    {project.name}
                  </option>
                ))}
              </select>
            </div>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="schedule-objective">Objective</Label>
            <Textarea
              id="schedule-objective"
              rows={4}
              value={objective}
              onChange={(e) => setObjective(e.target.value)}
              placeholder="What should the agent accomplish on each run?"
            />
            {errorText("objective")}
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="schedule-criteria">Success criteria (JSON, optional)</Label>
            <Textarea
              id="schedule-criteria"
              rows={3}
              className="font-mono text-xs"
              value={successCriteria}
              onChange={(e) => setSuccessCriteria(e.target.value)}
            />
            {errorText("success_criteria")}
          </div>

          <div className="space-y-2">
            <div className="flex items-center justify-between">
              <Label htmlFor="schedule-cron">Cron expression</Label>
              <CronHelp onPreset={(value) => setCron(value)} />
            </div>
            <div className="flex flex-wrap gap-2">
              {CRON_PRESETS.map((preset) => (
                <Button
                  key={preset.value}
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => setCron(preset.value)}
                >
                  {preset.label}
                </Button>
              ))}
            </div>
            <Input
              id="schedule-cron"
              className="font-mono"
              value={cron}
              onChange={(e) => setCron(e.target.value)}
              placeholder="0 9 * * *"
              aria-describedby="schedule-cron-help schedule-cron-human"
            />
            {errorText("cron")}
            {cronHuman ? (
              <p id="schedule-cron-human" className="text-sm text-muted-foreground">
                {cronHuman}
              </p>
            ) : null}
            <p id="schedule-cron-help" className="text-xs text-muted-foreground">
              Five fields: minute hour day-of-month month day-of-week (1 = Sunday).
            </p>
          </div>

          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="schedule-timezone">Timezone</Label>
              <select
                id="schedule-timezone"
                className={selectClass}
                value={timezone}
                onChange={(e) => setTimezone(e.target.value)}
              >
                {TIMEZONES.map((tz) => (
                  <option key={tz} value={tz}>
                    {tz}
                  </option>
                ))}
              </select>
              {errorText("timezone")}
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="schedule-enabled">Enabled</Label>
              <div className="flex h-10 items-center gap-2">
                <input
                  id="schedule-enabled"
                  type="checkbox"
                  className="h-4 w-4"
                  checked={enabled}
                  onChange={(e) => setEnabled(e.target.checked)}
                />
                <span className="text-sm text-muted-foreground">Schedule is active</span>
              </div>
            </div>
          </div>

          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="schedule-starts">Start (optional)</Label>
              <Input
                id="schedule-starts"
                type="datetime-local"
                value={startsAt}
                onChange={(e) => setStartsAt(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="schedule-ends">End (optional)</Label>
              <Input
                id="schedule-ends"
                type="datetime-local"
                value={endsAt}
                onChange={(e) => setEndsAt(e.target.value)}
              />
              {errorText("ends_at")}
            </div>
          </div>

          <div className="space-y-1.5">
            <Label htmlFor="schedule-misfire">Misfire policy</Label>
            <select
              id="schedule-misfire"
              className={selectClass}
              value={misfirePolicy}
              onChange={(e) => setMisfirePolicy(e.target.value)}
            >
              {MISFIRE_POLICIES.map((policy) => (
                <option key={policy.value} value={policy.value}>
                  {policy.label}
                </option>
              ))}
            </select>
          </div>

          <div className="grid gap-4 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="schedule-max-attempts">Max retry attempts</Label>
              <Input
                id="schedule-max-attempts"
                type="number"
                min="1"
                value={maxAttempts}
                onChange={(e) => setMaxAttempts(e.target.value)}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="schedule-backoff">Backoff seconds</Label>
              <Input
                id="schedule-backoff"
                type="number"
                min="1"
                value={backoffSecs}
                onChange={(e) => setBackoffSecs(e.target.value)}
              />
            </div>
          </div>
          {errorText("retry_policy")}
          <p className="text-xs text-muted-foreground">
            Retries use exponential backoff (backoff × 2^(attempt−1), capped at 1 hour) and
            only apply to transient failures.
          </p>

          {formError ? (
            <p className="text-sm text-destructive" role="alert">
              {formError}
            </p>
          ) : null}

          <div className="flex items-center justify-end gap-2">
            <Button type="button" variant="outline" onClick={onCancel} disabled={submitting}>
              Cancel
            </Button>
            <Button type="submit" disabled={submitting}>
              {submitting ? "Saving…" : (submitLabel ?? "Create schedule")}
            </Button>
          </div>
        </form>
      </CardContent>
    </Card>
  );
}
