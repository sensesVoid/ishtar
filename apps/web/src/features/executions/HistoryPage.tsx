import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router-dom";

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
import { listAgents, listHistory } from "@/features/executions/api";
import {
  TASK_STATUSES,
  durationMs,
  errorMessage,
  formatDuration,
  formatTokens,
  objectiveExcerpt,
} from "@/features/executions/types";
import { listProjects } from "@/features/projects/api";

const selectClass =
  "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm";

/**
 * Execution history (AUT-05): every task with status/agent/project/
 * date filters and cursor pagination, linking to the task detail.
 * Timestamps render local with a UTC tooltip.
 */
export function HistoryPage() {
  const [statusFilter, setStatusFilter] = useState("");
  const [agentFilter, setAgentFilter] = useState("");
  const [projectFilter, setProjectFilter] = useState("");
  const [fromDate, setFromDate] = useState("");
  const [toDate, setToDate] = useState("");
  const [cursor, setCursor] = useState<string | undefined>(undefined);
  const [cursorStack, setCursorStack] = useState<(string | undefined)[]>([]);

  const agents = useQuery({ queryKey: ["agents"], queryFn: listAgents });
  const projects = useQuery({ queryKey: ["projects"], queryFn: listProjects });
  const history = useQuery({
    queryKey: [
      "history",
      statusFilter,
      agentFilter,
      projectFilter,
      fromDate,
      toDate,
      cursor ?? "",
    ],
    queryFn: () =>
      listHistory({
        status: statusFilter || undefined,
        agentId: agentFilter || undefined,
        projectId: projectFilter || undefined,
        from: fromDate ? `${fromDate}T00:00:00.000Z` : undefined,
        to: toDate ? `${toDate}T23:59:59.999Z` : undefined,
        cursor,
        limit: 20,
      }),
  });

  const agentNames = new Map((agents.data?.items ?? []).map((a) => [a.id, a.name]));
  const projectNames = new Map((projects.data?.items ?? []).map((p) => [p.id, p.name]));
  const items = history.data?.items ?? [];
  const nextCursor = history.data?.next_cursor ?? null;

  const resetPage = () => {
    setCursor(undefined);
    setCursorStack([]);
  };

  return (
    <div className="mx-auto max-w-6xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Execution history</h1>
        <p className="text-sm text-muted-foreground">
          Every task ever created, newest first. Select a row to open its detail.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>History</CardTitle>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="grid gap-3 sm:grid-cols-3 lg:grid-cols-5">
            <div className="space-y-1.5">
              <Label htmlFor="history-status">Status</Label>
              <select
                id="history-status"
                className={selectClass}
                value={statusFilter}
                onChange={(e) => {
                  setStatusFilter(e.target.value);
                  resetPage();
                }}
              >
                <option value="">All statuses</option>
                {TASK_STATUSES.map((status) => (
                  <option key={status} value={status}>
                    {status}
                  </option>
                ))}
              </select>
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="history-agent">Agent</Label>
              <select
                id="history-agent"
                className={selectClass}
                value={agentFilter}
                onChange={(e) => {
                  setAgentFilter(e.target.value);
                  resetPage();
                }}
              >
                <option value="">All agents</option>
                {(agents.data?.items ?? []).map((agent) => (
                  <option key={agent.id} value={agent.id}>
                    {agent.name}
                  </option>
                ))}
              </select>
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="history-project">Project</Label>
              <select
                id="history-project"
                className={selectClass}
                value={projectFilter}
                onChange={(e) => {
                  setProjectFilter(e.target.value);
                  resetPage();
                }}
              >
                <option value="">All projects</option>
                {(projects.data?.items ?? []).map((project) => (
                  <option key={project.id} value={project.id}>
                    {project.name}
                  </option>
                ))}
              </select>
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="history-from">From</Label>
              <Input
                id="history-from"
                type="date"
                value={fromDate}
                onChange={(e) => {
                  setFromDate(e.target.value);
                  resetPage();
                }}
              />
            </div>
            <div className="space-y-1.5">
              <Label htmlFor="history-to">To</Label>
              <Input
                id="history-to"
                type="date"
                value={toDate}
                onChange={(e) => {
                  setToDate(e.target.value);
                  resetPage();
                }}
              />
            </div>
          </div>

          {history.isPending ? (
            <p className="text-sm text-muted-foreground">Loading history…</p>
          ) : history.isError ? (
            <div className="space-y-2">
              <p className="text-sm text-destructive" role="alert">
                {errorMessage(history.error, "Could not load history.")}
              </p>
              <Button type="button" variant="outline" onClick={() => void history.refetch()}>
                Retry
              </Button>
            </div>
          ) : items.length === 0 ? (
            <p className="text-sm text-muted-foreground">No executions match these filters.</p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Status</TableHead>
                  <TableHead>Objective</TableHead>
                  <TableHead>Agent</TableHead>
                  <TableHead>Project</TableHead>
                  <TableHead>Duration</TableHead>
                  <TableHead>Tokens</TableHead>
                  <TableHead>Created</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {items.map((task) => (
                  <TableRow key={task.id} data-testid="history-row">
                    <TableCell>
                      <Badge variant="secondary">{task.status}</Badge>
                    </TableCell>
                    <TableCell>
                      <Link className="font-medium hover:underline" to={`/executions/${task.id}`}>
                        {objectiveExcerpt(task.objective)}
                      </Link>
                    </TableCell>
                    <TableCell>{agentNames.get(task.agent_id) ?? task.agent_id}</TableCell>
                    <TableCell>
                      {task.project_id
                        ? (projectNames.get(task.project_id) ?? task.project_id)
                        : "—"}
                    </TableCell>
                    <TableCell>
                      {formatDuration(durationMs(task.started_at ?? task.created_at, task.ended_at))}
                    </TableCell>
                    <TableCell>{formatTokens(task.usage)}</TableCell>
                    <TableCell>
                      <Timestamp value={task.created_at} />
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
        </CardContent>
      </Card>
    </div>
  );
}
