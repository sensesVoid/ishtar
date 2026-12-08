import { useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { Link } from "react-router-dom";

import { useEventStreamContext } from "@/app/event-stream";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { listAgents, listTasks, pollInterval } from "@/features/executions/api";
import { listProjects } from "@/features/projects/api";
import {
  durationMs,
  errorMessage,
  formatDuration,
  formatTime,
  formatTokens,
  objectiveExcerpt,
  TASK_STATUSES,
} from "@/features/executions/types";

/**
 * Task list (AGT-06): status, agent, project, objective excerpt,
 * duration, tokens, and created time, with status/agent/project
 * filters. Names come from the agents/projects lists and fall back
 * to ids. Polls every 5s while the SSE stream is not open.
 */
export function TaskList() {
  const { status: streamStatus } = useEventStreamContext();
  const [statusFilter, setStatusFilter] = useState("");
  const [agentFilter, setAgentFilter] = useState("");
  const [projectFilter, setProjectFilter] = useState("");
  const refetchInterval = pollInterval(streamStatus);

  const agents = useQuery({
    queryKey: ["agents"],
    queryFn: listAgents,
    refetchInterval,
  });
  const projects = useQuery({
    queryKey: ["projects"],
    queryFn: listProjects,
    refetchInterval,
  });
  const tasks = useQuery({
    queryKey: ["tasks", statusFilter, agentFilter, projectFilter],
    queryFn: () =>
      listTasks({
        status: statusFilter || undefined,
        agentId: agentFilter || undefined,
        projectId: projectFilter || undefined,
      }),
    refetchInterval,
  });

  const agentNames = new Map((agents.data?.items ?? []).map((a) => [a.id, a.name]));
  const projectNames = new Map((projects.data?.items ?? []).map((p) => [p.id, p.name]));
  const items = tasks.data?.items ?? [];

  const selectClass =
    "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm";

  return (
    <Card>
      <CardHeader>
        <CardTitle>Tasks</CardTitle>
      </CardHeader>
      <CardContent className="space-y-4">
        <div className="grid gap-3 sm:grid-cols-3">
          <div className="space-y-1.5">
            <Label htmlFor="task-status-filter">Status</Label>
            <select
              id="task-status-filter"
              className={selectClass}
              value={statusFilter}
              onChange={(event) => setStatusFilter(event.target.value)}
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
            <Label htmlFor="task-agent-filter">Agent</Label>
            <select
              id="task-agent-filter"
              className={selectClass}
              value={agentFilter}
              onChange={(event) => setAgentFilter(event.target.value)}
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
            <Label htmlFor="task-project-filter">Project</Label>
            <select
              id="task-project-filter"
              className={selectClass}
              value={projectFilter}
              onChange={(event) => setProjectFilter(event.target.value)}
            >
              <option value="">All projects</option>
              {(projects.data?.items ?? []).map((project) => (
                <option key={project.id} value={project.id}>
                  {project.name}
                </option>
              ))}
            </select>
          </div>
        </div>

        {tasks.isPending ? (
          <p className="text-sm text-muted-foreground">Loading executions…</p>
        ) : tasks.isError ? (
          <div className="space-y-2">
            <p className="text-sm text-destructive" role="alert">
              {errorMessage(tasks.error, "Could not load executions.")}
            </p>
            <Button
              type="button"
              variant="outline"
              size="sm"
              onClick={() => void tasks.refetch()}
            >
              Retry
            </Button>
          </div>
        ) : items.length === 0 ? (
          <p className="text-sm text-muted-foreground">No executions yet.</p>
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
                <TableRow key={task.id} data-testid="task-row">
                  <TableCell>
                    <Badge variant="secondary">{task.status}</Badge>
                  </TableCell>
                  <TableCell>
                    <Link
                      className="font-medium hover:underline"
                      to={`/executions/${task.id}`}
                    >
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
                    {formatDuration(
                      durationMs(task.started_at ?? task.created_at, task.ended_at),
                    )}
                  </TableCell>
                  <TableCell>{formatTokens(task.usage)}</TableCell>
                  <TableCell>{formatTime(task.created_at)}</TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
    </Card>
  );
}
