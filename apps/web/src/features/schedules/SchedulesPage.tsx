import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Timestamp } from "@/components/ui/timestamp";
import { listAgents } from "@/features/executions/api";
import { errorMessage } from "@/features/executions/types";
import { listProjects } from "@/features/projects/api";
import { ScheduleForm } from "@/features/schedules/ScheduleForm";
import { ScheduleRuns } from "@/features/schedules/ScheduleRuns";
import {
  createSchedule,
  deleteSchedule,
  listSchedules,
  runScheduleNow,
  updateSchedule,
  type ScheduleInput,
} from "@/features/schedules/api";
import { describeCron, type Schedule } from "@/features/schedules/types";

const selectClass =
  "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm";

/**
 * Schedules page (AUT-05): list with agent names, human-readable cron,
 * timezone, next/last run (local + UTC tooltip), last run status, and
 * an enabled toggle; create/edit forms; per-schedule runs panel.
 * Cursor pagination; filters reset to the first page.
 */
export function SchedulesPage() {
  const queryClient = useQueryClient();
  const [search, setSearch] = useState("");
  const [enabledFilter, setEnabledFilter] = useState("");
  const [cursor, setCursor] = useState<string | undefined>(undefined);
  const [cursorStack, setCursorStack] = useState<(string | undefined)[]>([]);
  const [creating, setCreating] = useState(false);
  const [editing, setEditing] = useState<Schedule | null>(null);
  const [viewingRuns, setViewingRuns] = useState<string | null>(null);

  const agents = useQuery({ queryKey: ["agents"], queryFn: () => listAgents() });
  const projects = useQuery({ queryKey: ["projects"], queryFn: listProjects });
  const schedules = useQuery({
    queryKey: ["schedules", search, enabledFilter, cursor ?? ""],
    queryFn: () =>
      listSchedules({
        cursor,
        limit: 20,
        search: search || undefined,
        enabled:
          enabledFilter === "" ? undefined : enabledFilter === "enabled",
      }),
  });

  const invalidate = () => {
    void queryClient.invalidateQueries({ queryKey: ["schedules"] });
  };

  const create = useMutation({
    mutationFn: (input: ScheduleInput) => createSchedule(input),
    onSuccess: () => {
      invalidate();
      setCreating(false);
    },
  });
  const update = useMutation({
    mutationFn: ({ id, patch }: { id: string; patch: Parameters<typeof updateSchedule>[1] }) =>
      updateSchedule(id, patch),
    onSuccess: () => {
      invalidate();
      setEditing(null);
    },
  });
  const remove = useMutation({
    mutationFn: (id: string) => deleteSchedule(id),
    onSuccess: invalidate,
  });
  const toggle = useMutation({
    mutationFn: ({ id, enabled }: { id: string; enabled: boolean }) =>
      updateSchedule(id, { enabled }),
    onSuccess: invalidate,
  });
  const runNow = useMutation({
    mutationFn: (id: string) => runScheduleNow(id),
    onSuccess: () => {
      invalidate();
      void queryClient.invalidateQueries({ queryKey: ["schedule-runs"] });
    },
  });

  const agentNames = new Map((agents.data?.items ?? []).map((a) => [a.id, a.name]));
  const items = schedules.data?.items ?? [];
  const nextCursor = schedules.data?.next_cursor ?? null;

  const resetPage = () => {
    setCursor(undefined);
    setCursorStack([]);
  };

  return (
    <div className="mx-auto max-w-6xl space-y-6">
      <div className="flex items-center justify-between gap-4">
        <div>
          <h1 className="text-2xl font-semibold">Schedules</h1>
          <p className="text-sm text-muted-foreground">
            Recurring agent runs with cron, timezone, misfire and retry policies.
          </p>
        </div>
        <Button type="button" onClick={() => setCreating((v) => !v)}>
          {creating ? "Close" : "Create schedule"}
        </Button>
      </div>

      {creating ? (
        <ScheduleForm
          agents={agents.data?.items ?? []}
          projects={projects.data?.items ?? []}
          submitLabel="Create schedule"
          onCancel={() => setCreating(false)}
          onSubmit={async (input) => {
            await create.mutateAsync(input);
          }}
        />
      ) : null}

      {editing ? (
        <ScheduleForm
          initial={editing}
          agents={agents.data?.items ?? []}
          projects={projects.data?.items ?? []}
          submitLabel="Save changes"
          onCancel={() => setEditing(null)}
          onSubmit={async (input) => {
            await update.mutateAsync({ id: editing.id, patch: input });
          }}
        />
      ) : null}

      <Card>
        <CardHeader>
          <CardTitle>Schedules</CardTitle>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1.5">
              <Label htmlFor="schedule-search">Search</Label>
              <Input
                id="schedule-search"
                placeholder="Search by name…"
                value={search}
                onChange={(e) => {
                  setSearch(e.target.value);
                  resetPage();
                }}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="schedule-enabled-filter">Enabled</Label>
              <select
                id="schedule-enabled-filter"
                className={selectClass}
                value={enabledFilter}
                onChange={(e) => {
                  setEnabledFilter(e.target.value);
                  resetPage();
                }}
              >
                <option value="">All schedules</option>
                <option value="enabled">Enabled only</option>
                <option value="disabled">Disabled only</option>
              </select>
            </div>
          </div>

          {schedules.isPending ? (
            <p className="text-sm text-muted-foreground">Loading schedules…</p>
          ) : schedules.isError ? (
            <div className="space-y-2">
              <p className="text-sm text-destructive" role="alert">
                {errorMessage(schedules.error, "Could not load schedules.")}
              </p>
              <Button type="button" variant="outline" onClick={() => void schedules.refetch()}>
                Retry
              </Button>
            </div>
          ) : items.length === 0 ? (
            <p className="text-sm text-muted-foreground">No schedules yet.</p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Agent</TableHead>
                  <TableHead>Cron</TableHead>
                  <TableHead>Timezone</TableHead>
                  <TableHead>Next run</TableHead>
                  <TableHead>Last run</TableHead>
                  <TableHead>Last status</TableHead>
                  <TableHead>Enabled</TableHead>
                  <TableHead>Actions</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {items.map((schedule) => (
                  <TableRow key={schedule.id} data-testid="schedule-row">
                    <TableCell className="font-medium">{schedule.name}</TableCell>
                    <TableCell>{agentNames.get(schedule.agent_id) ?? schedule.agent_id}</TableCell>
                    <TableCell>
                      <div>{describeCron(schedule.cron) ?? schedule.cron}</div>
                      <div className="font-mono text-xs text-muted-foreground">{schedule.cron}</div>
                    </TableCell>
                    <TableCell>{schedule.timezone}</TableCell>
                    <TableCell>
                      <Timestamp value={schedule.next_run_at} />
                    </TableCell>
                    <TableCell>
                      <Timestamp value={schedule.last_run_at} />
                    </TableCell>
                    <TableCell>
                      {schedule.last_status ? (
                        <Badge variant="secondary">{schedule.last_status}</Badge>
                      ) : (
                        "—"
                      )}
                    </TableCell>
                    <TableCell>
                      <div className="flex items-center gap-2">
                        <Badge variant={schedule.enabled ? "default" : "secondary"}>
                          {schedule.enabled ? "Enabled" : "Disabled"}
                        </Badge>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          aria-label={
                            schedule.enabled
                              ? `Disable schedule ${schedule.name}`
                              : `Enable schedule ${schedule.name}`
                          }
                          disabled={toggle.isPending}
                          onClick={() =>
                            toggle.mutate({ id: schedule.id, enabled: !schedule.enabled })
                          }
                        >
                          {schedule.enabled ? "Disable" : "Enable"}
                        </Button>
                      </div>
                    </TableCell>
                    <TableCell>
                      <div className="flex flex-wrap gap-1">
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          aria-label={`Run now ${schedule.name}`}
                          disabled={runNow.isPending}
                          onClick={() => runNow.mutate(schedule.id)}
                        >
                          Run now
                        </Button>
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          onClick={() =>
                            setViewingRuns((current) =>
                              current === schedule.id ? null : schedule.id,
                            )
                          }
                        >
                          Runs
                        </Button>
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          onClick={() => setEditing(schedule)}
                        >
                          Edit
                        </Button>
                        <Button
                          type="button"
                          variant="ghost"
                          size="sm"
                          aria-label={`Delete schedule ${schedule.name}`}
                          disabled={remove.isPending}
                          onClick={() => {
                            if (window.confirm(`Delete schedule ${schedule.name}?`)) {
                              remove.mutate(schedule.id);
                            }
                          }}
                        >
                          Delete
                        </Button>
                      </div>
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}

          <div className="flex items-center justify-between">
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={cursorStack.length === 0}
              onClick={() => {
                setCursorStack((stack) => {
                  setCursor(stack[stack.length - 1]);
                  return stack.slice(0, -1);
                });
              }}
            >
              Previous page
            </Button>
            <Button
              type="button"
              variant="outline"
              size="sm"
              disabled={!nextCursor}
              onClick={() => {
                if (!nextCursor) return;
                setCursorStack((stack) => [...stack, cursor]);
                setCursor(nextCursor);
              }}
            >
              Next page
            </Button>
          </div>

          {viewingRuns ? <ScheduleRuns scheduleId={viewingRuns} /> : null}
        </CardContent>
      </Card>
    </div>
  );
}
