import { useMemo, useState, type FormEvent } from "react";
import { useMutation, useQueries, useQuery, useQueryClient } from "@tanstack/react-query";

import { useEventStreamContext } from "@/app/event-stream";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { listArtifacts } from "@/features/artifacts/api";
import { ApprovalCard } from "@/features/executions/ApprovalCard";
import { Timeline } from "@/features/executions/Timeline";
import {
  cancelTask,
  EXECUTION_QUERY_KEYS,
  getTask,
  listApprovals,
  listExecutions,
  listTaskEvents,
  listToolCalls,
  pollInterval,
  retryTask,
  useExecutionLiveInvalidation,
} from "@/features/executions/api";
import {
  canCancel,
  canRetry,
  collectArtifactIds,
  errorMessage,
  type Task,
} from "@/features/executions/types";
import { createTaskForAgent } from "@/features/agents/api";

export interface AgentTestRunProps {
  agentId: string;
  agentName?: string;
  /** Notified with the server-created task after a test run starts. */
  onTaskCreated?: (task: Task) => void;
}

/**
 * Agent test-run panel (AGT-07): objective + success criteria create
 * a real task (`POST /tasks`, 202). The run view shows the server
 * task status (never optimistic), streams the shared `Timeline`
 * (live SSE invalidation while connected, 5s polling fallback
 * otherwise — the AGT-06 contract), renders pending approvals
 * inline via `ApprovalCard` (approve-once / reject only), and links
 * produced artifacts. Cancel/retry post `{}` and re-read the server
 * state.
 */
export function AgentTestRun({ agentId, agentName, onTaskCreated }: AgentTestRunProps) {
  const { status: streamStatus } = useEventStreamContext();
  const queryClient = useQueryClient();
  const [objective, setObjective] = useState("");
  const [criteria, setCriteria] = useState("");
  const [taskId, setTaskId] = useState<string | null>(null);
  const refetchInterval = pollInterval(streamStatus);

  const task = useQuery({
    queryKey: ["task", taskId ?? ""],
    queryFn: () => getTask(taskId as string),
    enabled: taskId != null,
    refetchInterval,
  });
  const events = useQuery({
    queryKey: ["task-events", taskId ?? ""],
    queryFn: () => listTaskEvents(taskId as string),
    enabled: taskId != null,
    refetchInterval,
  });
  const executions = useQuery({
    queryKey: ["task-executions", taskId ?? ""],
    queryFn: () => listExecutions(taskId as string),
    enabled: taskId != null,
    refetchInterval,
  });
  const approvals = useQuery({
    queryKey: ["approvals", taskId ?? ""],
    queryFn: () => listApprovals({ taskId: taskId as string }),
    enabled: taskId != null,
    refetchInterval,
  });
  const artifacts = useQuery({
    queryKey: ["artifacts"],
    queryFn: listArtifacts,
    enabled: taskId != null,
    refetchInterval: false,
  });

  const executionItems = useMemo(
    () => executions.data?.items ?? [],
    [executions.data],
  );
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

  // Live streaming (AGT-06 contract, as in TaskDetail): `pollInterval`
  // is `false` while the SSE stream is open, so relevant live events
  // must invalidate these queries — otherwise the status, timeline,
  // tool calls, inline approvals, and artifacts would go stale in
  // the default connected app.
  const executionIds = useMemo(
    () => new Set(executionItems.map((execution) => execution.id)),
    [executionItems],
  );
  const approvalIds = useMemo(
    () => new Set((approvals.data?.items ?? []).map((approval) => approval.id)),
    [approvals.data],
  );
  useExecutionLiveInvalidation(taskId ?? undefined, { executionIds, approvalIds });

  const invalidateRun = () => {
    for (const key of EXECUTION_QUERY_KEYS) {
      void queryClient.invalidateQueries({ queryKey: [...key] });
    }
    if (taskId) {
      void queryClient.invalidateQueries({ queryKey: ["task", taskId] });
      void queryClient.invalidateQueries({ queryKey: ["approvals", taskId] });
    }
    void queryClient.invalidateQueries({ queryKey: ["agent-tasks", agentId] });
  };

  const create = useMutation({
    mutationFn: () =>
      createTaskForAgent({
        agentId,
        objective,
        successCriteria: criteria || undefined,
      }),
    onSuccess: (created) => {
      setTaskId(created.id);
      onTaskCreated?.(created);
      void queryClient.invalidateQueries({ queryKey: ["agent-tasks", agentId] });
    },
  });
  const cancel = useMutation({
    mutationFn: () => cancelTask(taskId as string),
    onSuccess: invalidateRun,
  });
  const retry = useMutation({
    mutationFn: () => retryTask(taskId as string),
    onSuccess: invalidateRun,
  });

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    if (objective.trim() === "") return;
    try {
      await create.mutateAsync();
    } catch {
      // Rendered below from the mutation error; the form keeps input.
    }
  }

  const current = task.data;
  const fetchedEvents = useMemo(() => events.data?.items ?? [], [events.data]);
  const approvalItems = approvals.data?.items ?? [];
  const pendingApprovals = approvalItems.filter((a) => a.status === "pending");
  const linkedArtifactIds = useMemo(
    () => new Set(collectArtifactIds(fetchedEvents, toolCalls)),
    [fetchedEvents, toolCalls],
  );
  const linkedArtifacts = (artifacts.data?.items ?? []).filter((a) =>
    linkedArtifactIds.has(a.id),
  );
  const actionError = cancel.error ?? retry.error;

  return (
    <div className="space-y-4">
      <form onSubmit={handleSubmit} className="space-y-3" noValidate>
        <div className="space-y-1.5">
          <Label htmlFor="test-run-objective">Test run objective</Label>
          <Textarea
            id="test-run-objective"
            value={objective}
            onChange={(event) => setObjective(event.target.value)}
            rows={3}
            placeholder="Compare three opportunities and file the report"
          />
        </div>
        <div className="space-y-1.5">
          <Label htmlFor="test-run-criteria">Success criteria</Label>
          <Textarea
            id="test-run-criteria"
            value={criteria}
            onChange={(event) => setCriteria(event.target.value)}
            rows={2}
            placeholder="A markdown report artifact exists"
          />
        </div>
        {create.isError ? (
          <p className="text-sm text-destructive" role="alert">
            {errorMessage(create.error, "The test run could not be started.")}
          </p>
        ) : null}
        <Button
          type="submit"
          disabled={create.isPending || objective.trim() === ""}
        >
          {create.isPending ? "Starting…" : "Start test run"}
        </Button>
      </form>

      {taskId ? (
        <div className="space-y-4 border-t pt-4">
          {task.isPending ? (
            <p className="text-sm text-muted-foreground">Loading test run…</p>
          ) : task.isError || !current ? (
            <div className="space-y-2">
              <p className="text-sm text-destructive" role="alert">
                {errorMessage(task.error, "Could not load this test run.")}
              </p>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void task.refetch()}
              >
                Retry
              </Button>
            </div>
          ) : (
            <>
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="flex items-center gap-2 text-sm">
                  <Badge variant="secondary" data-testid="test-run-status">
                    {current.status}
                  </Badge>
                  <span className="text-muted-foreground">{current.objective}</span>
                </div>
                <div className="flex gap-2">
                  {canCancel(current.status) ? (
                    <Button
                      type="button"
                      variant="destructive"
                      size="sm"
                      disabled={cancel.isPending}
                      onClick={() => cancel.mutate()}
                    >
                      {cancel.isPending ? "Cancelling…" : "Cancel test run"}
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
                      {retry.isPending ? "Retrying…" : "Retry test run"}
                    </Button>
                  ) : null}
                </div>
              </div>

              {actionError ? (
                <p className="text-sm text-destructive" role="alert">
                  {errorMessage(actionError, "The action was not recorded.")}
                </p>
              ) : null}

              {pendingApprovals.length > 0 ? (
                <div className="space-y-3">
                  {pendingApprovals.map((approval) => (
                    <ApprovalCard
                      key={approval.id}
                      approval={approval}
                      agentName={agentName}
                    />
                  ))}
                </div>
              ) : null}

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
                />
              )}

              <div className="space-y-1">
                <p className="text-sm font-medium">Artifacts</p>
                {linkedArtifacts.length === 0 ? (
                  <p className="text-sm text-muted-foreground">
                    No artifacts linked yet.
                  </p>
                ) : (
                  <ul className="space-y-1">
                    {linkedArtifacts.map((artifact) => (
                      <li
                        key={artifact.id}
                        data-testid="test-run-artifact"
                        className="text-sm"
                      >
                        <span className="font-medium">{artifact.name}</span>{" "}
                        <span className="text-muted-foreground">
                          {artifact.mime} · v{artifact.current_version}
                        </span>
                      </li>
                    ))}
                  </ul>
                )}
              </div>
            </>
          )}
        </div>
      ) : null}
    </div>
  );
}
