import { useMemo } from "react";
import { useQuery } from "@tanstack/react-query";
import { useParams } from "react-router-dom";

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
import { TaskList } from "@/features/executions/TaskList";
import { TaskDetail } from "@/features/executions/TaskDetail";
import {
  listAgents,
  listApprovals,
  pollInterval,
  useExecutionLiveInvalidation,
} from "@/features/executions/api";
import { errorMessage } from "@/features/executions/types";

export interface ExecutionPageProps {
  /** Overrides the `:taskId` route param (used by tests). */
  taskId?: string;
}

/**
 * Execution monitor (AGT-06): with a task id, the task detail;
 * without one, the task list plus the pending approval inbox.
 */
export function ExecutionPage({ taskId: taskIdProp }: ExecutionPageProps = {}) {
  const params = useParams<{ taskId?: string }>();
  const taskId = taskIdProp ?? params.taskId;

  if (taskId) {
    return <TaskDetail taskId={taskId} />;
  }
  return <ExecutionIndex />;
}

function ExecutionIndex() {
  const { status: streamStatus } = useEventStreamContext();
  const refetchInterval = pollInterval(streamStatus);
  useExecutionLiveInvalidation();

  const pending = useQuery({
    queryKey: ["pending-approvals"],
    queryFn: () => listApprovals({ status: "pending" }),
    refetchInterval,
  });
  const agents = useQuery({
    queryKey: ["agents"],
    queryFn: listAgents,
    refetchInterval,
  });

  const agentNames = useMemo(
    () => new Map((agents.data?.items ?? []).map((a) => [a.id, a.name])),
    [agents.data],
  );
  const pendingItems = pending.data?.items ?? [];

  return (
    <div className="mx-auto max-w-6xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Executions</h1>
        <p className="text-sm text-muted-foreground">
          Agent tasks, tool calls, and approvals waiting for your decision.
        </p>
      </div>

      <TaskList />

      <Card>
        <CardHeader>
          <CardTitle className="flex items-center gap-2">
            Approval inbox
            <Badge
              variant={pendingItems.length > 0 ? "destructive" : "secondary"}
              data-testid="pending-approvals-count"
            >
              {pendingItems.length}
            </Badge>
          </CardTitle>
          <CardDescription>
            Pending exact-payload approvals. Approving runs the call once, exactly as shown.
          </CardDescription>
        </CardHeader>
        <CardContent>
          {pending.isPending ? (
            <p className="text-sm text-muted-foreground">Loading approvals…</p>
          ) : pending.isError ? (
            <div className="space-y-2">
              <p className="text-sm text-destructive" role="alert">
                {errorMessage(pending.error, "Could not load approvals.")}
              </p>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void pending.refetch()}
              >
                Retry
              </Button>
            </div>
          ) : pendingItems.length === 0 ? (
            <p className="text-sm text-muted-foreground">No pending approvals.</p>
          ) : (
            <div className="space-y-3">
              {pendingItems.map((approval) => (
                <ApprovalCard
                  key={approval.id}
                  approval={approval}
                  agentName={agentNames.get(approval.agent_id)}
                />
              ))}
            </div>
          )}
        </CardContent>
      </Card>
    </div>
  );
}
