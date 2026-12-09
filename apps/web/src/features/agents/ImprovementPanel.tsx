import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { ApiError } from "@/lib/api";
import {
  createImprovement,
  decideImprovement,
  evaluateImprovement,
  listEvalCases,
  listImprovements,
  publishImprovement,
  rollbackAgent,
} from "@/features/agents/api";
import { EvalResults } from "@/features/agents/EvalResults";
import type { Improvement } from "@/features/agents/types";
import type { Task } from "@/features/executions/types";

export interface ImprovementPanelProps {
  agentId: string;
  /** Current agent version — the optimistic base for new proposals. */
  currentVersion: number;
  /** Recent tasks of this agent; failed/weak ones are selectable. */
  recentTasks?: Task[];
  /** Existing agent version numbers offered for rollback. */
  versions?: number[];
}

function asRecord(value: unknown): Record<string, unknown> | null {
  if (value == null || typeof value !== "object" || Array.isArray(value)) {
    return null;
  }
  return value as Record<string, unknown>;
}

function errorMessage(error: unknown, fallback: string): string {
  if (error instanceof ApiError) {
    const details = asRecord(error.details);
    const output = details && typeof details.output === "string" ? details.output : "";
    return output ? `${error.message} Model output: ${output}` : error.message;
  }
  return error instanceof Error ? error.message : fallback;
}

function isFailedOrWeak(task: Task): boolean {
  if (task.status === "FAILED" || task.status === "EXPIRED") return true;
  return task.status === "COMPLETED" && task.error != null;
}

function diffSummaryLines(improvement: Improvement): string[] {
  const diff = asRecord(improvement.diff);
  const summary = diff?.summary;
  if (Array.isArray(summary)) {
    return summary.filter((line): line is string => typeof line === "string");
  }
  return [];
}

function monitoringLine(improvement: Improvement): string | null {
  const monitoring = asRecord(improvement.monitoring);
  if (!monitoring) return null;
  const nextN = typeof monitoring.next_n === "number" ? monitoring.next_n : 0;
  const byStatus = asRecord(monitoring.by_status);
  const parts = byStatus
    ? Object.entries(byStatus)
        .map(([status, count]) => `${status}: ${String(count)}`)
        .join(", ")
    : "";
  return `Monitoring: ${nextN} task(s) since publish${parts ? ` (${parts})` : ""}`;
}

/**
 * Render only the proposable patch fields of a proposal. Any other
 * keys a payload might carry (permissions, tokens, protected text)
 * are ignored by construction.
 */
function ProposalPatch({ improvement }: { improvement: Improvement }) {
  const proposal = improvement.proposal ?? {};
  const instructions = typeof proposal.instructions === "string" ? proposal.instructions : null;
  const skillIds = Array.isArray(proposal.skill_ids)
    ? proposal.skill_ids.filter((v): v is number => typeof v === "number")
    : null;
  const tools = Array.isArray(proposal.tools)
    ? proposal.tools.filter((v): v is string => typeof v === "string")
    : null;
  const limits = asRecord(proposal.limits);
  const maxToolCalls =
    limits && typeof limits.max_tool_calls === "number" ? limits.max_tool_calls : null;
  const notes = typeof proposal.notes === "string" ? proposal.notes : null;
  const lines = diffSummaryLines(improvement);

  return (
    <div className="space-y-1 text-sm">
      {lines.map((line, i) => (
        <p key={i} className="text-muted-foreground">
          {line}
        </p>
      ))}
      {instructions ? (
        <div>
          <p className="text-xs text-muted-foreground">Proposed instructions</p>
          <pre className="whitespace-pre-wrap break-words text-xs">{instructions}</pre>
        </div>
      ) : null}
      {skillIds ? (
        <p>
          <span className="text-muted-foreground">Skills:</span>{" "}
          {skillIds.length ? skillIds.join(", ") : "— (cleared)"}
        </p>
      ) : null}
      {tools ? (
        <p>
          <span className="text-muted-foreground">Tools:</span>{" "}
          {tools.length ? tools.join(", ") : "— (removed)"}
        </p>
      ) : null}
      {maxToolCalls != null ? (
        <p>
          <span className="text-muted-foreground">Max tool calls:</span> {maxToolCalls}
        </p>
      ) : null}
      {notes ? (
        <p>
          <span className="text-muted-foreground">Notes (not applied):</span> {notes}
        </p>
      ) : null}
    </div>
  );
}

/**
 * Controlled improvement loop (EXT-01) on the agent page: propose
 * from recent failed/weak tasks, review the validated diff and
 * dry-run evaluation, approve/reject, publish as a new version, and
 * roll back to a prior version. Published proposals are immutable.
 */
export function ImprovementPanel({
  agentId,
  currentVersion,
  recentTasks = [],
  versions = [],
}: ImprovementPanelProps) {
  const queryClient = useQueryClient();
  const [selectedTaskIds, setSelectedTaskIds] = useState<string[]>([]);
  const [rollbackVersion, setRollbackVersion] = useState<string>(
    versions.length ? String(versions[0]) : "",
  );
  const [reasons, setReasons] = useState<Record<string, string>>({});

  const improvements = useQuery({
    queryKey: ["improvements", agentId],
    queryFn: () => listImprovements(agentId),
  });
  const evalCases = useQuery({
    queryKey: ["eval-cases", agentId],
    queryFn: () => listEvalCases(agentId),
  });

  const enabledCases = (evalCases.data?.items ?? []).filter((c) => c.enabled).length;
  const failedTasks = recentTasks.filter(isFailedOrWeak);

  function invalidate() {
    void queryClient.invalidateQueries({ queryKey: ["improvements", agentId] });
    void queryClient.invalidateQueries({ queryKey: ["agent", agentId] });
    void queryClient.invalidateQueries({ queryKey: ["agent-versions", agentId] });
  }

  const propose = useMutation({
    mutationFn: () =>
      createImprovement(agentId, {
        base_version: currentVersion,
        ...(selectedTaskIds.length ? { task_ids: selectedTaskIds } : {}),
      }),
    onSuccess: () => {
      toast.success("Improvement proposed — nothing applied yet");
      invalidate();
    },
  });
  const evaluate = useMutation({
    mutationFn: (id: string) => evaluateImprovement(id),
    onSuccess: invalidate,
  });
  const decide = useMutation({
    mutationFn: (input: { id: string; decision: "approve" | "reject"; reason?: string }) =>
      decideImprovement(input.id, input.decision, input.reason),
    onSuccess: invalidate,
  });
  const publish = useMutation({
    mutationFn: (id: string) => publishImprovement(id),
    onSuccess: () => {
      toast.success("Improvement published as a new agent version");
      invalidate();
    },
  });
  const rollback = useMutation({
    mutationFn: (version: number) => rollbackAgent(agentId, version, currentVersion),
    onSuccess: () => {
      toast.success("Rolled back as a new agent version");
      invalidate();
    },
  });

  const actionError = firstMutationError(propose, evaluate, decide, publish, rollback);
  const busy = propose.isPending || evaluate.isPending || decide.isPending || publish.isPending;

  function toggleTask(taskId: string, checked: boolean) {
    setSelectedTaskIds((current) =>
      checked ? [...current, taskId] : current.filter((id) => id !== taskId),
    );
  }

  return (
    <div data-testid="improvement-panel" className="space-y-4">
      <div className="space-y-1">
        <p className="text-sm font-medium">
          Current version v{currentVersion}
        </p>
        <p className="text-sm text-muted-foreground">
          Proposals apply only after evaluation, approval, and publish. Permissions and
          protected instructions can never be proposed.
          {evalCases.data ? ` ${enabledCases} enabled eval case(s).` : ""}
        </p>
      </div>

      {failedTasks.length > 0 ? (
        <fieldset className="space-y-1">
          <legend className="text-sm font-medium">Recent failed or weak tasks</legend>
          {failedTasks.map((task) => (
            <label key={task.id} className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={selectedTaskIds.includes(task.id)}
                onChange={(event) => toggleTask(task.id, event.target.checked)}
              />
              <span className="truncate">{task.objective}</span>
              <Badge variant="outline">{task.status}</Badge>
            </label>
          ))}
        </fieldset>
      ) : null}

      <div className="flex flex-wrap items-center gap-2">
        <Button
          type="button"
          disabled={propose.isPending}
          onClick={() => propose.mutate()}
        >
          {propose.isPending ? "Proposing…" : "Propose improvement"}
        </Button>
        {versions.length > 0 ? (
          <>
            <label className="text-sm text-muted-foreground" htmlFor="rollback-version">
              Rollback to
            </label>
            <select
              id="rollback-version"
              aria-label="Rollback version"
              className="h-9 rounded-md border bg-background px-2 text-sm"
              value={rollbackVersion}
              onChange={(event) => setRollbackVersion(event.target.value)}
            >
              {versions.map((version) => (
                <option key={version} value={version}>
                  v{version}
                </option>
              ))}
            </select>
            <Button
              type="button"
              variant="outline"
              disabled={rollback.isPending || rollbackVersion === ""}
              onClick={() => {
                const version = Number.parseInt(rollbackVersion, 10);
                if (Number.isFinite(version)) rollback.mutate(version);
              }}
            >
              {rollback.isPending ? "Rolling back…" : "Roll back"}
            </Button>
          </>
        ) : null}
      </div>

      {actionError ? (
        <p className="text-sm text-destructive" role="alert">
          {errorMessage(actionError, "Improvement action failed")}
        </p>
      ) : null}

      {improvements.isPending ? (
        <p className="text-sm text-muted-foreground">Loading improvements…</p>
      ) : improvements.isError ? (
        <div className="space-y-2">
          <p className="text-sm text-destructive" role="alert">
            {errorMessage(improvements.error, "Could not load improvements.")}
          </p>
          <Button
            type="button"
            variant="outline"
            onClick={() => void improvements.refetch()}
          >
            Retry
          </Button>
        </div>
      ) : (improvements.data?.items ?? []).length === 0 ? (
        <p className="text-sm text-muted-foreground">No improvements yet.</p>
      ) : (
        <ul className="space-y-3">
          {(improvements.data?.items ?? []).map((item) => {
            const monitoring = monitoringLine(item);
            const hasEval = item.eval != null;
            return (
              <li
                key={item.id}
                data-testid="improvement-item"
                className="space-y-2 rounded-md border p-3"
              >
                <div className="flex flex-wrap items-center gap-2">
                  <span className="text-sm font-medium">Base v{item.base_version}</span>
                  <Badge variant={item.status === "published" ? "secondary" : "outline"}>
                    {item.status}
                  </Badge>
                </div>
                {item.rationale ? <p className="text-sm">{item.rationale}</p> : null}
                <ProposalPatch improvement={item} />
                {item.decision_reason ? (
                  <p className="text-sm text-muted-foreground">
                    Decision reason: {item.decision_reason}
                  </p>
                ) : null}
                {monitoring ? (
                  <p className="text-sm text-muted-foreground">{monitoring}</p>
                ) : null}
                {hasEval ? <EvalResults report={item.eval} /> : null}

                {item.status === "testing" ? (
                  <p className="text-sm text-muted-foreground">Evaluating…</p>
                ) : item.status === "published" ? (
                  <p className="text-sm text-muted-foreground">Published — immutable</p>
                ) : item.status === "rejected" ? (
                  <p className="text-sm text-muted-foreground">Rejected</p>
                ) : (
                  <div className="flex flex-wrap items-center gap-2">
                    <Button
                      type="button"
                      variant="outline"
                      disabled={busy}
                      onClick={() => evaluate.mutate(item.id)}
                    >
                      Evaluate
                    </Button>
                    {item.status === "proposed" ? (
                      <Button
                        type="button"
                        disabled={busy || !hasEval}
                        title={hasEval ? undefined : "Evaluate before approving"}
                        onClick={() =>
                          decide.mutate({ id: item.id, decision: "approve" })
                        }
                      >
                        Approve
                      </Button>
                    ) : null}
                    {item.status === "approved" ? (
                      <Button
                        type="button"
                        disabled={busy}
                        onClick={() => publish.mutate(item.id)}
                      >
                        Publish
                      </Button>
                    ) : null}
                    <Input
                      aria-label="Decision reason"
                      className="w-48"
                      placeholder="Reason (for reject)"
                      value={reasons[item.id] ?? ""}
                      onChange={(event) =>
                        setReasons((current) => ({
                          ...current,
                          [item.id]: event.target.value,
                        }))
                      }
                    />
                    <Button
                      type="button"
                      variant="outline"
                      disabled={busy}
                      onClick={() =>
                        decide.mutate({
                          id: item.id,
                          decision: "reject",
                          reason: reasons[item.id],
                        })
                      }
                    >
                      Reject
                    </Button>
                  </div>
                )}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}

/** First error across the panel mutations, if any. */
function firstMutationError(
  ...mutations: Array<{ error: unknown; isError: boolean }>
): unknown {
  for (const mutation of mutations) {
    if (mutation.isError) return mutation.error;
  }
  return null;
}
