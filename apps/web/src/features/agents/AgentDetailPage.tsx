import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useParams } from "react-router-dom";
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
import { ApiError } from "@/lib/api";
import {
  getAgent,
  listAgentTools,
  listAgentVersions,
  replaceAgentTools,
  updateAgent,
  toUpdateAgentInput,
  type AgentFormValues,
} from "@/features/agents/api";
import { AgentForm } from "@/features/agents/AgentForm";
import { AgentTestRun } from "@/features/agents/AgentTestRun";
import { ImprovementPanel } from "@/features/agents/ImprovementPanel";
import type { Agent } from "@/features/agents/types";
import { listTasks } from "@/features/executions/api";
import { formatTime, objectiveExcerpt } from "@/features/executions/types";

export interface AgentDetailPageProps {
  /** Overrides the `:agentId` route param (used by tests). */
  agentId?: string;
}

interface ConflictState {
  /** The agent version the form was editing when the 409 landed. */
  base: Agent;
  baseToolKeys: string[];
  serverAgent: Agent;
  serverToolKeys: string[];
}

function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

function enabledToolKeys(items: { tool_key: string; enabled: boolean }[]): string[] {
  return items.filter((assignment) => assignment.enabled).map((a) => a.tool_key);
}

/**
 * Agent detail (AGT-07): edit form with optimistic concurrency
 * (`expected_version`; a stale save lands in the 409 diff/reload
 * prompt and never overwrites), immutable version snapshots, last
 * runs, and the test-run panel. The server agent/version is
 * authoritative everywhere — successful saves adopt the returned
 * entity, conflicts freeze the form's base until the human reloads.
 */
export function AgentDetailPage({ agentId: agentIdProp }: AgentDetailPageProps = {}) {
  const params = useParams<{ agentId?: string }>();
  const agentId = agentIdProp ?? params.agentId;
  const queryClient = useQueryClient();
  const [conflict, setConflict] = useState<ConflictState | null>(null);

  const agent = useQuery({
    queryKey: ["agent", agentId ?? ""],
    queryFn: () => getAgent(agentId as string),
    enabled: agentId != null,
  });
  const versions = useQuery({
    queryKey: ["agent-versions", agentId ?? ""],
    queryFn: () => listAgentVersions(agentId as string),
    enabled: agentId != null,
  });
  const agentTools = useQuery({
    queryKey: ["agent-tools", agentId ?? ""],
    queryFn: () => listAgentTools(agentId as string),
    enabled: agentId != null,
  });
  const lastRuns = useQuery({
    queryKey: ["agent-tasks", agentId ?? ""],
    queryFn: () => listTasks({ agentId: agentId as string }),
    enabled: agentId != null,
  });

  const update = useMutation({
    mutationFn: async (values: AgentFormValues) => {
      const base = conflict?.base ?? agent.data;
      if (!base) throw new Error("Agent is not loaded");
      const updated = await updateAgent(
        agentId as string,
        toUpdateAgentInput(values, base.version, base.permissions),
      );
      // The config is saved and the version bumped server-side. If
      // the tools sync then fails, the returned entity is still
      // adopted below (fresh expected_version for any retry — never
      // a spurious self-409) and only the assignments need fixing.
      let toolsError: string | null = null;
      try {
        await replaceAgentTools(agentId as string, values.toolKeys);
      } catch (error) {
        toolsError = errorMessage(error, "tool assignments failed");
      }
      return { updated, toolsError };
    },
    onSuccess: ({ updated, toolsError }) => {
      queryClient.setQueryData(["agent", agentId ?? ""], updated);
      void queryClient.invalidateQueries({ queryKey: ["agent-tools", agentId ?? ""] });
      void queryClient.invalidateQueries({ queryKey: ["agent-versions", agentId ?? ""] });
      void queryClient.invalidateQueries({ queryKey: ["agent-list"] });
      setConflict(null);
      if (toolsError) {
        toast.error(
          `Agent saved as v${updated.version}, but tool assignments failed (${toolsError}). Re-open Tools and save to retry.`,
        );
      } else {
        toast.success(`Saved “${updated.name}”`);
      }
    },
    onError: (error: unknown) => {
      if (error instanceof ApiError && error.status === 409) {
        const base = conflict?.base ?? agent.data;
        const baseToolKeys = enabledToolKeys(agentTools.data?.items ?? []);
        void (async () => {
          try {
            const [serverAgent, serverTools] = await Promise.all([
              getAgent(agentId as string),
              listAgentTools(agentId as string).catch(() => null),
            ]);
            queryClient.setQueryData(["agent", agentId ?? ""], serverAgent);
            if (serverTools) {
              queryClient.setQueryData(["agent-tools", agentId ?? ""], serverTools);
            }
            if (base) {
              setConflict({
                base,
                baseToolKeys,
                serverAgent,
                serverToolKeys: serverTools
                  ? enabledToolKeys(serverTools.items)
                  : [],
              });
            }
          } catch {
            toast.error("Version conflict — reload the page to see the latest agent.");
          }
        })();
        return;
      }
      toast.error(errorMessage(error, "Failed to save agent"));
    },
  });

  if (agentId == null) {
    return null;
  }

  if (agent.isPending || agentTools.isPending) {
    return <p className="text-sm text-muted-foreground">Loading agent…</p>;
  }

  if (agent.isError || !agent.data) {
    return (
      <div className="space-y-2">
        <p className="text-sm text-destructive" role="alert">
          {errorMessage(agent.error, "Could not load this agent.")}
        </p>
        <Button type="button" variant="outline" onClick={() => void agent.refetch()}>
          Retry
        </Button>
      </div>
    );
  }

  if (agentTools.isError) {
    return (
      <div className="space-y-2">
        <p className="text-sm text-destructive" role="alert">
          {errorMessage(agentTools.error, "Could not load tool assignments.")}
        </p>
        <Button
          type="button"
          variant="outline"
          onClick={() => void agentTools.refetch()}
        >
          Retry
        </Button>
      </div>
    );
  }

  const current = agent.data;
  const currentToolKeys = enabledToolKeys(agentTools.data?.items ?? []);
  // While a conflict is pending the form stays mounted on its frozen
  // base (key + initial unchanged); reload swaps both to the server
  // state in the cache and remounts with those values.
  const formBase = conflict?.base ?? current;
  const formToolKeys = conflict ? conflict.baseToolKeys : currentToolKeys;
  const snapshots = versions.data?.items ?? [];
  const runs = lastRuns.data?.items ?? [];

  return (
    <div className="mx-auto max-w-5xl space-y-6">
      <div>
        <Link className="text-sm text-primary hover:underline" to="/agents">
          ← All agents
        </Link>
      </div>

      <div>
        <h1 className="flex items-center gap-2 text-2xl font-semibold">
          {current.name}
          <Badge variant={current.status === "active" ? "secondary" : "outline"}>
            {current.status}
          </Badge>
          <span className="text-sm font-normal text-muted-foreground">
            v{current.version}
          </span>
        </h1>
        {current.description ? (
          <p className="text-sm text-muted-foreground">{current.description}</p>
        ) : null}
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Edit agent</CardTitle>
          <CardDescription>
            Skills are Mem_Gods ids; tools are registry keys. Saves send
            expected_version {formBase.version}.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <AgentForm
            key={`${formBase.id}:${formBase.updated_at}:${formBase.version}`}
            initial={formBase}
            initialToolKeys={formToolKeys}
            pending={update.isPending}
            conflict={
              conflict
                ? {
                    serverAgent: conflict.serverAgent,
                    serverToolKeys: conflict.serverToolKeys,
                  }
                : null
            }
            onReload={() => setConflict(null)}
            onSubmit={async (values) => {
              await update.mutateAsync(values);
            }}
          />
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Versions</CardTitle>
          <CardDescription>Immutable config snapshots, oldest first.</CardDescription>
        </CardHeader>
        <CardContent>
          {versions.isPending ? (
            <p className="text-sm text-muted-foreground">Loading versions…</p>
          ) : versions.isError ? (
            <p className="text-sm text-destructive" role="alert">
              {errorMessage(versions.error, "Could not load versions.")}
            </p>
          ) : snapshots.length === 0 ? (
            <p className="text-sm text-muted-foreground">No versions yet.</p>
          ) : (
            <ul className="divide-y">
              {snapshots.map((snapshot) => (
                <li
                  key={snapshot.id}
                  data-testid="agent-version"
                  className="space-y-1 py-2 text-sm"
                >
                  <div className="flex flex-wrap items-center gap-2">
                    <span className="font-mono font-medium">v{snapshot.version}</span>
                    <span className="font-medium">{snapshot.snapshot.name}</span>
                    <Badge variant="outline">{snapshot.snapshot.status}</Badge>
                    <span className="text-muted-foreground">
                      {formatTime(snapshot.created_at)}
                    </span>
                  </div>
                  <p className="text-muted-foreground">
                    {snapshot.snapshot.instructions}
                  </p>
                  <p className="text-xs text-muted-foreground">
                    {snapshot.snapshot.model_provider && snapshot.snapshot.model_id
                      ? `${snapshot.snapshot.model_provider}/${snapshot.snapshot.model_id} · `
                      : ""}
                    {snapshot.snapshot.skill_ids.length} skill(s):{" "}
                    {snapshot.snapshot.skill_ids.join(", ") || "—"} · memory{" "}
                    {snapshot.snapshot.memory_scope}
                  </p>
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Improvements</CardTitle>
          <CardDescription>
            Controlled proposals: evaluate dry-run, approve, then publish as a new
            version. Permissions and protected instructions can never be proposed.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <ImprovementPanel
            agentId={current.id}
            currentVersion={current.version}
            recentTasks={runs}
            versions={snapshots.map((snapshot) => snapshot.version)}
          />
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Last runs</CardTitle>
          <CardDescription>Test and scheduled runs of this agent.</CardDescription>
        </CardHeader>
        <CardContent>
          {lastRuns.isPending ? (
            <p className="text-sm text-muted-foreground">Loading runs…</p>
          ) : lastRuns.isError ? (
            <p className="text-sm text-destructive" role="alert">
              {errorMessage(lastRuns.error, "Could not load runs.")}
            </p>
          ) : runs.length === 0 ? (
            <p className="text-sm text-muted-foreground">No runs yet.</p>
          ) : (
            <ul className="divide-y">
              {runs.map((task) => (
                <li
                  key={task.id}
                  className="flex items-center justify-between gap-2 py-2 text-sm"
                >
                  <Link
                    className="font-medium hover:underline"
                    to={`/executions/${task.id}`}
                  >
                    {objectiveExcerpt(task.objective)}
                  </Link>
                  <span className="flex items-center gap-2">
                    <Badge variant="secondary">{task.status}</Badge>
                    <span className="text-xs text-muted-foreground">
                      {formatTime(task.created_at)}
                    </span>
                  </span>
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Test run</CardTitle>
          <CardDescription>
            Start a real task for this agent and watch it execute.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <AgentTestRun
            agentId={current.id}
            agentName={current.name}
            onTaskCreated={() =>
              void queryClient.invalidateQueries({
                queryKey: ["agent-tasks", current.id],
              })
            }
          />
        </CardContent>
      </Card>
    </div>
  );
}
