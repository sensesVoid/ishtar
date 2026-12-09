import { useQuery } from "@tanstack/react-query";
import { Link, useParams } from "react-router-dom";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { Timestamp } from "@/components/ui/timestamp";
import { errorMessage } from "@/features/executions/types";
import { getWorkflowRunDetail } from "@/features/workflows/api";

export interface WorkflowRunPageProps {
  /** Overrides the route params (used by tests). */
  workflowId?: string;
  runId?: string;
}

function stepVariant(status: string): "default" | "secondary" | "destructive" | "outline" {
  switch (status) {
    case "completed":
      return "default";
    case "failed":
      return "destructive";
    case "waiting":
      return "outline";
    default:
      return "secondary";
  }
}

/**
 * Workflow run detail (AUT-05): step statuses derived from the
 * checkpoint, the raw checkpoint for inspection, and timing/error.
 * No visual builder — a plain step table.
 */
export function WorkflowRunPage({ workflowId: workflowIdProp, runId: runIdProp }: WorkflowRunPageProps = {}) {
  const params = useParams<{ workflowId?: string; runId?: string }>();
  const workflowId = workflowIdProp ?? params.workflowId;
  const runId = runIdProp ?? params.runId;

  const detail = useQuery({
    queryKey: ["workflow-run-detail", workflowId ?? "", runId ?? ""],
    queryFn: () => getWorkflowRunDetail(workflowId ?? "", runId ?? ""),
    enabled: Boolean(workflowId && runId),
  });

  if (!workflowId || !runId) {
    return <p className="text-sm text-muted-foreground">No workflow run selected.</p>;
  }

  const run = detail.data;

  return (
    <div className="mx-auto max-w-6xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Workflow run</h1>
        <p className="text-sm text-muted-foreground">
          <Link className="hover:underline" to="/workflows">
            Workflows
          </Link>{" "}
          / {runId}
        </p>
      </div>

      {detail.isPending ? (
        <p className="text-sm text-muted-foreground">Loading run…</p>
      ) : detail.isError ? (
        <div className="space-y-2">
          <p className="text-sm text-destructive" role="alert">
            {errorMessage(detail.error, "Could not load the workflow run.")}
          </p>
          <Button type="button" variant="outline" onClick={() => void detail.refetch()}>
            Retry
          </Button>
        </div>
      ) : run ? (
        <>
          <Card>
            <CardHeader>
              <CardTitle className="flex items-center gap-2">
                Run <Badge variant="secondary">{run.status}</Badge>
              </CardTitle>
            </CardHeader>
            <CardContent className="space-y-2 text-sm">
              <div>
                Started: <Timestamp value={run.started_at} />
              </div>
              <div>
                Ended: <Timestamp value={run.ended_at} />
              </div>
              {run.task_id ? (
                <div>
                  Parent task:{" "}
                  <Link className="font-medium hover:underline" to={`/executions/${run.task_id}`}>
                    View task
                  </Link>
                </div>
              ) : null}
              {run.error != null ? (
                <div>
                  Error:{" "}
                  <span className="font-mono text-destructive">
                    {typeof run.error === "object" && run.error !== null && "code" in run.error
                      ? String((run.error as Record<string, unknown>).code)
                      : JSON.stringify(run.error)}
                  </span>
                </div>
              ) : null}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Steps</CardTitle>
            </CardHeader>
            <CardContent>
              {run.steps.length === 0 ? (
                <p className="text-sm text-muted-foreground">This run has no recorded steps.</p>
              ) : (
                <Table>
                  <TableHeader>
                    <TableRow>
                      <TableHead>Step</TableHead>
                      <TableHead>Type</TableHead>
                      <TableHead>Status</TableHead>
                      <TableHead>Depends on</TableHead>
                    </TableRow>
                  </TableHeader>
                  <TableBody>
                    {run.steps.map((step) => (
                      <TableRow key={step.id} data-testid="workflow-step-row">
                        <TableCell className="font-mono font-medium">{step.id}</TableCell>
                        <TableCell>{step.type}</TableCell>
                        <TableCell>
                          <Badge variant={stepVariant(step.status)}>{step.status}</Badge>
                        </TableCell>
                        <TableCell>
                          {Array.isArray(step.depends_on) && step.depends_on.length > 0
                            ? step.depends_on.join(", ")
                            : "—"}
                        </TableCell>
                      </TableRow>
                    ))}
                  </TableBody>
                </Table>
              )}
            </CardContent>
          </Card>

          <Card>
            <CardHeader>
              <CardTitle>Checkpoint</CardTitle>
            </CardHeader>
            <CardContent>
              <pre className="overflow-x-auto rounded-md bg-muted p-4 text-xs">
                {JSON.stringify(
                  { completed: checkpointCompleted(run.checkpoint), raw: run.checkpoint },
                  null,
                  2,
                )}
              </pre>
            </CardContent>
          </Card>
        </>
      ) : null}
    </div>
  );
}

function checkpointCompleted(checkpoint: unknown): string[] {
  if (checkpoint == null || typeof checkpoint !== "object" || Array.isArray(checkpoint)) {
    return [];
  }
  const completed = (checkpoint as Record<string, unknown>).completed;
  return Array.isArray(completed)
    ? completed.filter((item): item is string => typeof item === "string")
    : [];
}
