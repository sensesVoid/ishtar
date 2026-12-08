import { useState } from "react";
import { useMutation, useQueries, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "react-router-dom";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import {
  createAgent,
  listAgentTools,
  listAgents,
  replaceAgentTools,
  toCreateAgentInput,
  type AgentFormValues,
} from "@/features/agents/api";
import { AgentForm } from "@/features/agents/AgentForm";
import { AGENT_STATUSES, type AgentStatus } from "@/features/agents/types";

const selectClass =
  "flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm";

function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

/**
 * Agent Manager list + create (AGT-07): name, role, model, skill
 * count, tool count, status, and version per agent, with a status
 * filter. Counts come from the agent's `skill_ids` and its live
 * assignment rows. Creating sends ids + config, then syncs tool
 * assignments, and only then navigates to the server-created agent.
 */
export function AgentListPage() {
  const queryClient = useQueryClient();
  const navigate = useNavigate();
  const [statusFilter, setStatusFilter] = useState<"" | AgentStatus>("");

  const agents = useQuery({
    queryKey: ["agent-list", statusFilter || "all"],
    queryFn: () => listAgents(statusFilter || undefined),
  });
  const items = agents.data?.items ?? [];

  const toolQueries = useQueries({
    queries: items.map((agent) => ({
      queryKey: ["agent-tools", agent.id],
      queryFn: () => listAgentTools(agent.id),
    })),
  });
  const toolCountByAgent = new Map<string, number | null>(
    items.map((agent, index) => {
      const result = toolQueries[index];
      const count =
        result?.data?.items.filter((assignment) => assignment.enabled).length ??
        null;
      return [agent.id, count];
    }),
  );

  const create = useMutation({
    mutationFn: async (values: AgentFormValues) => {
      const created = await createAgent(toCreateAgentInput(values));
      // The agent now exists server-side. A tools-sync failure must
      // not strand the form (a retry would create a duplicate):
      // surface the created entity and let the detail page fix its
      // assignments, where they are editable.
      let toolsError: string | null = null;
      try {
        await replaceAgentTools(created.id, values.toolKeys);
      } catch (error) {
        toolsError = errorMessage(error, "tool assignments failed");
      }
      return { created, toolsError };
    },
    onSuccess: ({ created, toolsError }) => {
      queryClient.setQueryData(["agent", created.id], created);
      void queryClient.invalidateQueries({ queryKey: ["agent-list"] });
      if (toolsError) {
        toast.error(
          `Agent “${created.name}” was created, but tool assignments failed (${toolsError}). Open the agent to fix its tools.`,
        );
      } else {
        toast.success(`Created “${created.name}”`);
      }
      navigate(`/agents/${created.id}`);
    },
    onError: (error: unknown) => {
      toast.error(errorMessage(error, "Failed to create agent"));
    },
  });

  return (
    <div className="mx-auto max-w-5xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Agents</h1>
        <p className="text-sm text-muted-foreground">
          Configure agents, assign Mem_Gods skills and registered tools, and
          run test executions.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>New agent</CardTitle>
          <CardDescription>
            Skills are referenced by Mem_Gods id; tools by registry key.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <AgentForm
            pending={create.isPending}
            onSubmit={async (values) => {
              await create.mutateAsync(values);
            }}
          />
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>All agents</CardTitle>
        </CardHeader>
        <CardContent className="space-y-4">
          <div className="max-w-56 space-y-1.5">
            <Label htmlFor="agent-status-filter">Filter by status</Label>
            <select
              id="agent-status-filter"
              className={selectClass}
              value={statusFilter}
              onChange={(event) =>
                setStatusFilter(event.target.value as "" | AgentStatus)
              }
            >
              <option value="">All statuses</option>
              {AGENT_STATUSES.map((status) => (
                <option key={status} value={status}>
                  {status[0].toUpperCase() + status.slice(1)}
                </option>
              ))}
            </select>
          </div>

          {agents.isPending ? (
            <p className="text-sm text-muted-foreground">Loading agents…</p>
          ) : agents.isError ? (
            <div className="space-y-2">
              <p className="text-sm text-destructive" role="alert">
                {errorMessage(agents.error, "Could not load agents.")}
              </p>
              <Button
                type="button"
                variant="outline"
                size="sm"
                onClick={() => void agents.refetch()}
              >
                Retry
              </Button>
            </div>
          ) : items.length === 0 ? (
            <p className="text-sm text-muted-foreground">No agents yet.</p>
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Role</TableHead>
                  <TableHead>Model</TableHead>
                  <TableHead>Skills</TableHead>
                  <TableHead>Tools</TableHead>
                  <TableHead>Status</TableHead>
                  <TableHead>Version</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {items.map((agent) => {
                  const toolCount = toolCountByAgent.get(agent.id) ?? null;
                  return (
                    <TableRow key={agent.id} data-testid="agent-row">
                      <TableCell>
                        <Link
                          className="font-medium hover:underline"
                          to={`/agents/${agent.id}`}
                        >
                          {agent.name}
                        </Link>
                      </TableCell>
                      <TableCell>{agent.role || "—"}</TableCell>
                      <TableCell>
                        {agent.model_provider && agent.model_id
                          ? `${agent.model_provider}/${agent.model_id}`
                          : "—"}
                      </TableCell>
                      <TableCell>{agent.skill_ids.length}</TableCell>
                      <TableCell>{toolCount ?? "—"}</TableCell>
                      <TableCell>
                        <Badge
                          variant={agent.status === "active" ? "secondary" : "outline"}
                        >
                          {agent.status}
                        </Badge>
                      </TableCell>
                      <TableCell>v{agent.version}</TableCell>
                    </TableRow>
                  );
                })}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>
    </div>
  );
}
