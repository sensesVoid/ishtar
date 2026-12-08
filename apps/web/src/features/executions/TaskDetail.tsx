import { useMemo, useState } from "react";
import { useMutation, useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router-dom";

import { useEventStreamContext } from "@/app/event-stream";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { ApprovalCard } from "@/features/executions/ApprovalCard";
import { Timeline } from "@/features/executions/Timeline";
import {
  cancelTask,
  EXECUTION_QUERY_KEYS,
  getTask,
  listAgents,
  listApprovals,
  listExecutions,
  listTaskEvents,
  listToolCalls,
  pollInterval,
  retryTask,
  useExecutionLiveInvalidation,
} from "@/features/executions/api";
import { listArtifacts } from "@/features/artifacts/api";
import { listRetrievals } from "@/features/memory/api";
import { memoryStatement } from "@/features/memory/types";
import { listProjects } from "@/features/projects/api";
import {
  canCancel,
  canRetry,
  collectArtifactIds,
  durationMs,
  errorMessage,
  formatDuration,
  formatTime,
  formatTokens,
  scrubbedJson,
  type Task,
} from "@/features/executions/types";

export interface TaskDetailProps {
  taskId: string;
}

/**
 * Task detail (AGT-06): authoritative server header, cancel/retry
 * actions (no optimistic status), inline pending approvals, timeline,
 * tool-call drawer, memory panel, and artifact panel. Every query
 * polls every 5s while the SSE stream is not open.
 */
export function TaskDetail({ taskId }: TaskDetailProps) {
  const { status: streamStatus } = useEventStreamContext();
  const queryClient = useQueryClient();
  const [selectedToolCallId, setSelectedToolCallId] = useState<string | null>(null);
  const refetchInterval = pollInterval(streamStatus);

  const task = useQuery({
    queryKey: ["task", taskId],
    queryFn: () => getTask(taskId),
    refetchInterval,
  });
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
  const events = useQuery({
    queryKey: ["task-events", taskId],
    queryFn: () => listTaskEvents(taskId),
    refetchInterval,
  });
  const executions = useQuery({
    queryKey: ["task-executions", taskId],
    queryFn: () => listExecutions(taskId),
    refetchInterval,
  });
  const approvals = useQuery({
    queryKey: ["approvals", taskId],
    queryFn: () => listApprovals({ taskId }),
    refetchInterval,
  });
  const artifacts = useQuery({
    queryKey: ["artifacts"],
    queryFn: listArtifacts,
    refetchInterval: false,
  });
  const retrievals = useQuery({
    queryKey: ["memory-retrievals-task", taskId],
    queryFn: () => listRetrievals({ taskId }),
    refetchInterval,
  });

  const executionItems = useMemo(() => executions.data?.items ?? [], [executions.data]);
  const executionIds = useMemo(
    () => new Set(executionItems.map((e) => e.id)),
    [executionItems],
  );
  const approvalItems = useMemo(() => approvals.data?.items ?? [], [approvals.data]);
  const approvalIds = useMemo(
    () => new Set(approvalItems.map((a) => a.id)),
    [approvalItems],
  );
  useExecutionLiveInvalidation(taskId, { executionIds, approvalIds });

  // Tool calls per execution; each execution is its own query so the
  // drawer and timeline share the cache.
  const toolCallResults = useQueries({
    queries: executionItems.map((execution) => ({
      queryKey: ["tool-calls", execution.id],
      queryFn: () => listToolCalls(execution.id),
      refetchInterval,
    })),
  });
  const toolCalls = useMemo(
    () => toolCallResults.flatMap((result) => result.data?.items ?? []),
    [toolCallResults],
  );

  const invalidateExecution = () => {
    for (const key of EXECUTION_QUERY_KEYS) {
      void queryClient.invalidateQueries({ queryKey: [...key] });
    }
    void queryClient.invalidateQueries({ queryKey: ["task", taskId] });
    void queryClient.invalidateQueries({ queryKey: ["approvals", taskId] });
  };

  const cancel = useMutation({
    mutationFn: () => cancelTask(taskId),
    onSuccess: invalidateExecution,
  });
  const retry = useMutation({
    mutationFn: () => retryTask(taskId),
    onSuccess: invalidateExecution,
  });

  const current: Task | undefined = task.data;
  const agent = (agents.data?.items ?? []).find((a) => a.id === current?.agent_id);
  const project = (projects.data?.items ?? []).find((p) => p.id === current?.project_id);
  const modelLabel = agent
    ? [agent.model_provider, agent.model_id].filter(Boolean).join(" / ")
    : "";

  const fetchedEvents = useMemo(() => events.data?.items ?? [], [events.data]);
  const linkedArtifactIds = useMemo(
    () => new Set(collectArtifactIds(fetchedEvents, toolCalls)),
    [fetchedEvents, toolCalls],
  );
  const linkedArtifacts = (artifacts.data?.items ?? []).filter((a) =>
    linkedArtifactIds.has(a.id),
  );
  const pendingApprovals = approvalItems.filter((a) => a.status === "pending");
  const retrievalItems = retrievals.data?.items ?? [];

  if (task.isPending) {
    return <p className="text-sm text-muted-foreground">Loading execution…</p>;
  }
  if (task.isError || !current) {
    return (
      <div className="space-y-2">
        <p className="text-sm text-destructive" role="alert">
          {errorMessage(task.error, "Could not load this execution.")}
        </p>
        <Button type="button" variant="outline" size="sm" onClick={() => void task.refetch()}>
          Retry
        </Button>
      </div>
    );
  }

  const actionError = cancel.error ?? retry.error;

  return (
    <div className="mx-auto max-w-5xl space-y-6">
      <div>
        <Link className="text-sm text-primary hover:underline" to="/executions">
          ← All executions
        </Link>
      </div>

      <Card>
        <CardHeader>
          <div className="flex flex-wrap items-center justify-between gap-2">
            <CardTitle className="flex items-center gap-2">
              <span>Execution</span>
              <Badge variant="secondary" data-testid="task-status">
                {current.status}
              </Badge>
            </CardTitle>
            <div className="flex gap-2">
              {canCancel(current.status) ? (
                <Button
                  type="button"
                  variant="destructive"
                  size="sm"
                  disabled={cancel.isPending}
                  onClick={() => cancel.mutate()}
                >
                  {cancel.isPending ? "Cancelling…" : "Cancel task"}
                </Button>
              ) : null}
              {canRetry(current.status) ? (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  disabled={retry.isPending}
                  onClick={() => retry.mutate()}
                >
                  {retry.isPending ? "Retrying…" : "Retry"}
                </Button>
              ) : null}
            </div>
          </div>
          <CardDescription>
            {agent?.name ?? current.agent_id}
            {modelLabel ? ` · ${modelLabel}` : ""}
            {current.project_id
              ? ` · ${project?.name ?? current.project_id}`
              : ""}
          </CardDescription>
        </CardHeader>
        <CardContent className="space-y-4">
          <div>
            <p className="text-sm font-medium">Objective</p>
            <p className="whitespace-pre-wrap text-sm">{current.objective}</p>
          </div>
          <dl className="grid gap-1 text-sm sm:grid-cols-2">
            <div>
              <dt className="inline text-muted-foreground">Created: </dt>
              <dd className="inline">{formatTime(current.created_at)}</dd>
            </div>
            <div>
              <dt className="inline text-muted-foreground">Duration: </dt>
              <dd className="inline">
                {formatDuration(
                  durationMs(current.started_at ?? current.created_at, current.ended_at),
                )}
              </dd>
            </div>
            <div>
              <dt className="inline text-muted-foreground">Tokens used: </dt>
              <dd className="inline">{formatTokens(current.usage)}</dd>
            </div>
            <div>
              <dt className="inline text-muted-foreground">Version: </dt>
              <dd className="inline">{current.version}</dd>
            </div>
          </dl>
          <div className="grid gap-3 sm:grid-cols-2">
            <div className="space-y-1">
              <p className="text-sm font-medium">Success criteria</p>
              <pre className="max-h-40 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-2 font-mono text-xs">
                {scrubbedJson(current.success_criteria)}
              </pre>
            </div>
            <div className="space-y-1">
              <p className="text-sm font-medium">Budget / usage</p>
              <pre className="max-h-40 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-2 font-mono text-xs">
                {scrubbedJson({ budget: current.budget, usage: current.usage })}
              </pre>
            </div>
          </div>
          {current.error != null ? (
            <div className="space-y-1">
              <p className="text-sm font-medium">Error</p>
              <pre className="max-h-40 overflow-auto whitespace-pre-wrap rounded-md border bg-destructive/10 p-2 font-mono text-xs">
                {scrubbedJson(current.error)}
              </pre>
            </div>
          ) : null}
          {actionError ? (
            <p className="text-sm text-destructive" role="alert">
              {errorMessage(actionError, "The action was not recorded.")}
            </p>
          ) : null}
        </CardContent>
      </Card>

      {current.status === "WAITING_APPROVAL" && pendingApprovals.length > 0 ? (
        <Card>
          <CardHeader>
            <CardTitle>Pending approval</CardTitle>
            <CardDescription>
              This task is waiting for your decision on the exact payload below.
            </CardDescription>
          </CardHeader>
          <CardContent className="space-y-3">
            {pendingApprovals.map((approval) => (
              <ApprovalCard
                key={approval.id}
                approval={approval}
                agentName={agent?.name}
                onSelectToolCall={setSelectedToolCallId}
              />
            ))}
          </CardContent>
        </Card>
      ) : null}

      <Card>
        <CardHeader>
          <CardTitle>Timeline</CardTitle>
        </CardHeader>
        <CardContent>
          {events.isPending ? (
            <p className="text-sm text-muted-foreground">Loading timeline…</p>
          ) : events.isError ? (
            <div className="space-y-2">
              <p className="text-sm text-destructive" role="alert">
                {errorMessage(events.error, "Could not load the timeline.")}
              </p>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void events.refetch()}
              >
                Retry
              </Button>
            </div>
          ) : (
            <Timeline
              taskId={taskId}
              events={fetchedEvents}
              executions={executionItems}
              toolCalls={toolCalls}
              approvals={approvalItems}
              artifacts={artifacts.data?.items ?? []}
              plan={current.plan ?? undefined}
              selectedToolCallId={selectedToolCallId}
              onSelectToolCall={setSelectedToolCallId}
            />
          )}
        </CardContent>
      </Card>

      <div className="grid gap-6 lg:grid-cols-2">
        <Card>
          <CardHeader>
            <CardTitle>Memory</CardTitle>
            <CardDescription>
              Retrieval provenance for this task, supplied by Mem_Gods via the API.
            </CardDescription>
          </CardHeader>
          <CardContent>
            {retrievals.isPending ? (
              <p className="text-sm text-muted-foreground">Loading memory…</p>
            ) : retrievals.isError ? (
              <div className="space-y-2">
                <p className="text-sm text-destructive" role="alert">
                  {errorMessage(retrievals.error, "Could not load memory provenance.")}
                </p>
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  onClick={() => void retrievals.refetch()}
                >
                  Retry
                </Button>
              </div>
            ) : retrievalItems.length === 0 ? (
              <p className="text-sm text-muted-foreground">No memory retrievals for this task.</p>
            ) : (
              <ul className="space-y-3">
                {retrievalItems.map((retrieval) => (
                  <li key={retrieval.id} data-testid="memory-retrieval" className="space-y-1 text-sm">
                    <p className="font-medium">{retrieval.query}</p>
                    <p className="text-xs text-muted-foreground">
                      {retrieval.degraded ? "Degraded" : "OK"} · {retrieval.tokens} tokens ·{" "}
                      {formatTime(retrieval.created_at)} · scope {retrieval.scope}
                    </p>
                    <p className="break-all font-mono text-xs text-muted-foreground">
                      Retrieval {retrieval.id}
                    </p>
                    {retrieval.items.length > 0 ? (
                      <ul className="space-y-1">
                        {retrieval.items.map((item) => (
                          <li key={`${item.scope}:${item.kind}:${item.id}`}>
                            <span className="font-medium">{memoryStatement(item)}</span>{" "}
                            <span className="text-xs text-muted-foreground">
                              ({item.kind} #{item.id} · {item.scope} · {item.why} ·{" "}
                              {item.tokens} tokens)
                            </span>
                          </li>
                        ))}
                      </ul>
                    ) : null}
                  </li>
                ))}
              </ul>
            )}
          </CardContent>
        </Card>

        <Card>
          <CardHeader>
            <CardTitle>Artifacts</CardTitle>
            <CardDescription>Artifacts linked to this execution.</CardDescription>
          </CardHeader>
          <CardContent>
            {linkedArtifacts.length === 0 ? (
              <p className="text-sm text-muted-foreground">No artifacts linked yet.</p>
            ) : (
              <ul className="space-y-2">
                {linkedArtifacts.map((artifact) => (
                  <li
                    key={artifact.id}
                    data-testid="linked-artifact"
                    className="flex items-center justify-between gap-2 text-sm"
                  >
                    <span className="font-medium">{artifact.name}</span>
                    <span className="text-xs text-muted-foreground">
                      {artifact.mime} · v{artifact.current_version}
                    </span>
                  </li>
                ))}
              </ul>
            )}
            <p className="mt-2 text-xs text-muted-foreground">
              Preview and download linked artifacts from their timeline entries.
            </p>
          </CardContent>
        </Card>
      </div>
    </div>
  );
}
