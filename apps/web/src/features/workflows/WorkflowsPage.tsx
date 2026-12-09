import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router-dom";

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
import { listWorkflowRuns, listWorkflows, runWorkflow } from "@/features/workflows/api";

/**
 * Workflows list (AUT-05): run button per workflow (202; execution
 * happens in the worker), a link to the created run, and an inline
 * runs list linking to each run's detail. No visual builder.
 */
export function WorkflowsPage() {
  const queryClient = useQueryClient();
  const [expanded, setExpanded] = useState<string | null>(null);
  const [createdRuns, setCreatedRuns] = useState<Record<string, string>>({});

  const workflows = useQuery({
    queryKey: ["workflows"],
    queryFn: () => listWorkflows({ limit: 50 }),
  });

  const run = useMutation({
    mutationFn: (workflowId: string) => runWorkflow(workflowId),
    onSuccess: (created, workflowId) => {
      setCreatedRuns((current) => ({ ...current, [workflowId]: created.id }));
      void queryClient.invalidateQueries({ queryKey: ["workflow-runs", workflowId] });
    },
  });

  const items = workflows.data?.items ?? [];

  return (
    <div className="mx-auto max-w-6xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Workflows</h1>
        <p className="text-sm text-muted-foreground">
          Multi-step agent workflows. Running a workflow starts it in the worker; follow
          its detail page for step progress.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Workflows</CardTitle>
        </CardHeader>
        <CardContent className="space-y-4">
          {run.isError ? (
            <p className="text-sm text-destructive" role="alert">
              {errorMessage(run.error, "Could not start the workflow run.")}
            </p>
          ) : null}

          {workflows.isPending ? (
            <p className="text-sm text-muted-foreground">Loading workflows…</p>
          ) : workflows.isError ? (
            <div className="space-y-2">
              <p className="text-sm text-destructive" role="alert">
                {errorMessage(workflows.error, "Could not load workflows.")}
              </p>
              <Button type="button" variant="outline" onClick={() => void workflows.refetch()}>
                Retry
              </Button>
            </div>
          ) : items.length === 0 ? (
            <p className="text-sm text-muted-foreground">No workflows yet.</p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Version</TableHead>
                  <TableHead>Updated</TableHead>
                  <TableHead>Actions</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {items.map((workflow) => (
                  <TableRow key={workflow.id} data-testid="workflow-row">
                    <TableCell>
                      <span className="font-medium">{workflow.name}</span>
                      {workflow.description ? (
                        <div className="text-xs text-muted-foreground">{workflow.description}</div>
                      ) : null}
                    </TableCell>
                    <TableCell>
                      <Badge variant="secondary">{workflow.status}</Badge>
                    </TableCell>
                    <TableCell>{workflow.version}</TableCell>
                    <TableCell>
                      <Timestamp value={workflow.updated_at} />
                    </TableCell>
                    <TableCell>
                      <div className="flex flex-wrap items-center gap-2">
                        <Button
                          type="button"
                          size="sm"
                          aria-label={`Run ${workflow.name}`}
                          disabled={run.isPending || workflow.status !== "active"}
                          onClick={() => run.mutate(workflow.id)}
                        >
                          Run
                        </Button>
                        <Button
                          type="button"
                          variant="outline"
                          size="sm"
                          onClick={() =>
                            setExpanded((current) =>
                              current === workflow.id ? null : workflow.id,
                            )
                          }
                        >
                          Runs
                        </Button>
                        {createdRuns[workflow.id] ? (
                          <Link
                            className="text-sm font-medium hover:underline"
                            to={`/workflows/${workflow.id}/runs/${createdRuns[workflow.id]}`}
                          >
                            View run
                          </Link>
                        ) : null}
                      </div>
                      {expanded === workflow.id ? (
                        <WorkflowRunsList workflowId={workflow.id} />
                      ) : null}
                    </TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
    </div>
  );
}

function WorkflowRunsList({ workflowId }: { workflowId: string }) {
  const runs = useQuery({
    queryKey: ["workflow-runs", workflowId],
    queryFn: () => listWorkflowRuns(workflowId, { limit: 20 }),
  });

  if (runs.isPending) {
    return <p className="mt-2 text-sm text-muted-foreground">Loading runs…</p>;
  }
  if (runs.isError) {
    return (
      <p className="mt-2 text-sm text-destructive" role="alert">
        {errorMessage(runs.error, "Could not load runs.")}
      </p>
    );
  }
  const items = runs.data?.items ?? [];
  if (items.length === 0) {
    return <p className="mt-2 text-sm text-muted-foreground">No runs yet.</p>;
  }
  return (
    <ul className="mt-2 space-y-1 text-sm">
      {items.map((workflowRun) => (
        <li key={workflowRun.id} className="flex items-center gap-2">
          <Badge variant="secondary">{workflowRun.status}</Badge>
          <Link
            className="font-medium hover:underline"
            to={`/workflows/${workflowId}/runs/${workflowRun.id}`}
          >
            View run
          </Link>
          <Timestamp value={workflowRun.started_at} fallback="—" />
        </li>
      ))}
    </ul>
  );
}
