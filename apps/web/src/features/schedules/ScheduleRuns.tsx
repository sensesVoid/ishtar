import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router-dom";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Timestamp } from "@/components/ui/timestamp";
import { listScheduleRuns, runScheduleNow } from "@/features/schedules/api";
import { runErrorText } from "@/features/schedules/types";
import {
  durationMs,
  errorMessage,
  formatDuration,
} from "@/features/executions/types";

function statusVariant(status: string): "default" | "secondary" | "destructive" | "outline" {
  switch (status) {
    case "failed":
      return "destructive";
    case "succeeded":
      return "default";
    case "running":
      return "default";
    case "cancelled":
      return "outline";
    default:
      return "secondary";
  }
}

/**
 * Runs of one schedule (AUT-05): scheduled time, status, attempt,
 * duration, error, and a link to the created task's detail page.
 * "Run now" posts a manual run (202) and refreshes the list; the
 * server leaves `next_run_at` unchanged.
 */
export function ScheduleRuns({ scheduleId }: { scheduleId: string }) {
  const queryClient = useQueryClient();
  const [cursor, setCursor] = useState<string | undefined>(undefined);
  const [cursorStack, setCursorStack] = useState<(string | undefined)[]>([]);

  const runs = useQuery({
    queryKey: ["schedule-runs", scheduleId, cursor ?? ""],
    queryFn: () => listScheduleRuns(scheduleId, { cursor, limit: 20 }),
  });

  const runNow = useMutation({
    mutationFn: () => runScheduleNow(scheduleId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["schedule-runs", scheduleId] });
      void queryClient.invalidateQueries({ queryKey: ["schedules"] });
    },
  });

  const items = runs.data?.items ?? [];
  const nextCursor = runs.data?.next_cursor ?? null;

  return (
    <div className="space-y-4">
      <div className="flex items-center justify-between">
        <h3 className="text-lg font-medium">Schedule runs</h3>
        <Button
          type="button"
          size="sm"
          disabled={runNow.isPending}
          onClick={() => runNow.mutate()}
        >
          Run now
        </Button>
      </div>

      {runNow.isError ? (
        <p className="text-sm text-destructive" role="alert">
          {errorMessage(runNow.error, "Could not start the run.")}
        </p>
      ) : null}

      {runs.isPending ? (
        <p className="text-sm text-muted-foreground">Loading runs…</p>
      ) : runs.isError ? (
        <div className="space-y-2">
          <p className="text-sm text-destructive" role="alert">
            {errorMessage(runs.error, "Could not load runs.")}
          </p>
          <Button type="button" variant="outline" size="sm" onClick={() => void runs.refetch()}>
            Retry
          </Button>
        </div>
      ) : items.length === 0 ? (
        <p className="text-sm text-muted-foreground">No runs yet for this schedule.</p>
      ) : (
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Scheduled</TableHead>
              <TableHead>Status</TableHead>
              <TableHead>Attempt</TableHead>
              <TableHead>Duration</TableHead>
              <TableHead>Error</TableHead>
              <TableHead>Task</TableHead>
            </TableRow>
          </TableHeader>
          <TableBody>
            {items.map((run) => {
              const err =
                run.error != null && typeof run.error === "object" && !Array.isArray(run.error)
                  ? (run.error as Record<string, unknown>)
                  : null;
              const errCode = typeof err?.code === "string" ? err.code : null;
              const errMessage = typeof err?.message === "string" ? err.message : (errCode ? null : runErrorText(run.error));
              return (
                <TableRow key={run.id} data-testid="schedule-run-row">
                  <TableCell>
                    <Timestamp value={run.scheduled_for} />
                  </TableCell>
                  <TableCell>
                    <Badge variant={statusVariant(run.status)}>{run.status}</Badge>
                  </TableCell>
                  <TableCell>{run.attempt}</TableCell>
                  <TableCell>{formatDuration(durationMs(run.started_at, run.ended_at))}</TableCell>
                  <TableCell>
                    {errCode || errMessage ? (
                      <>
                        {errCode ? <span className="font-medium">{errCode}</span> : null}
                        {errCode && errMessage ? " " : null}
                        {errMessage ? <span className="text-muted-foreground">{errMessage}</span> : null}
                      </>
                    ) : (
                      "—"
                    )}
                  </TableCell>
                  <TableCell>
                    {run.task_id ? (
                      <Link
                        className="font-medium hover:underline"
                        to={`/executions/${run.task_id}`}
                      >
                        View task
                      </Link>
                    ) : (
                      "—"
                    )}
                  </TableCell>
                </TableRow>
              );
            })}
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
              const previous = stack[stack.length - 1];
              setCursor(previous);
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
    </div>
  );
}
