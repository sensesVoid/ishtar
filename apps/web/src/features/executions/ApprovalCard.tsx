import { useState } from "react";
import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router-dom";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { decideApproval, EXECUTION_QUERY_KEYS } from "@/features/executions/api";
import {
  errorMessage,
  formatTime,
  scrubUnknown,
  type Approval,
} from "@/features/executions/types";

export interface ApprovalCardProps {
  approval: Approval;
  /** Display name for the requesting agent; falls back to its id. */
  agentName?: string;
  /** Resolved tool-call drawer opener, when the caller owns the drawer. */
  onSelectToolCall?: (toolCallId: string) => void;
}

type ConfirmState = "idle" | "approve" | "reject";

/** Bounded human reason (server re-validates and sanitizes). */
const MAX_REASON = 2000;

/** Target label: the approval's target, else a payload path/target. */
function approvalTarget(approval: Approval): string | null {
  if (approval.target) return approval.target;
  const payload =
    approval.payload != null &&
    typeof approval.payload === "object" &&
    !Array.isArray(approval.payload)
      ? (approval.payload as Record<string, unknown>)
      : null;
  if (!payload) return null;
  for (const key of ["target", "path", "resource", "url"]) {
    const value = payload[key];
    if (typeof value === "string" && value !== "") return value;
  }
  return null;
}

/**
 * One exact-payload approval (AGT-05/AGT-06): action, agent, target,
 * risk, scrubbed args, expiry, and payload hash, with two-step
 * human-only approve/reject. The server status is authoritative —
 * a successful decision invalidates queries, never completes locally.
 */
export function ApprovalCard({ approval, agentName, onSelectToolCall }: ApprovalCardProps) {
  const queryClient = useQueryClient();
  const [confirming, setConfirming] = useState<ConfirmState>("idle");
  const [reason, setReason] = useState("");

  const decide = useMutation({
    mutationFn: (decision: "approve_once" | "reject") =>
      decideApproval(approval.id, {
        decision,
        ...(decision === "reject" && reason.trim() ? { reason: reason.trim() } : {}),
      }),
    onSuccess: () => {
      setConfirming("idle");
      for (const key of EXECUTION_QUERY_KEYS) {
        void queryClient.invalidateQueries({ queryKey: [...key] });
      }
    },
    onError: () => {
      // Server status stays authoritative; the error renders below and
      // the pending card remains so the human can retry with fresh state.
      setConfirming("idle");
    },
  });

  const target = approvalTarget(approval);

  return (
    <article
      data-testid="approval-card"
      id={`approval-${approval.id}`}
      className="space-y-3 rounded-md border px-4 py-3"
    >
      <div className="flex flex-wrap items-center justify-between gap-2">
        <p className="font-medium">
          Approval requested: <span className="font-mono">{approval.action}</span>
        </p>
        <Badge variant={approval.status === "pending" ? "destructive" : "secondary"}>
          {approval.status}
        </Badge>
      </div>

      <dl className="grid gap-1 text-sm">
        <div>
          <dt className="inline text-muted-foreground">Agent: </dt>
          <dd className="inline">{agentName ?? approval.agent_id}</dd>
        </div>
        {target ? (
          <div>
            <dt className="inline text-muted-foreground">Target: </dt>
            <dd className="inline font-mono">{target}</dd>
          </div>
        ) : null}
        <div>
          <dt className="inline text-muted-foreground">Risk: </dt>
          <dd className="inline">{approval.risk}</dd>
        </div>
        <div>
          <dt className="inline text-muted-foreground">Requested: </dt>
          <dd className="inline">{formatTime(approval.requested_at)}</dd>
        </div>
        <div>
          <dt className="inline text-muted-foreground">Expires: </dt>
          <dd className="inline">{formatTime(approval.expires_at)}</dd>
        </div>
        {approval.reason ? (
          <div>
            <dt className="inline text-muted-foreground">Reason: </dt>
            <dd className="inline">{approval.reason}</dd>
          </div>
        ) : null}
        <div>
          <dt className="inline text-muted-foreground">Payload hash: </dt>
          <dd className="inline font-mono">{approval.payload_hash}</dd>
        </div>
        <div>
          <dt className="inline text-muted-foreground">Approval ID: </dt>
          <dd className="inline break-all font-mono text-xs">{approval.id}</dd>
        </div>
        <div>
          <dt className="inline text-muted-foreground">Task: </dt>
          <dd className="inline">
            <Link
              className="text-primary underline-offset-4 hover:underline"
              to={`/executions/${approval.task_id}`}
            >
              {approval.task_id}
            </Link>
          </dd>
        </div>
        {approval.execution_id ? (
          <div>
            <dt className="inline text-muted-foreground">Execution: </dt>
            <dd className="inline break-all font-mono text-xs">{approval.execution_id}</dd>
          </div>
        ) : null}
        {approval.tool_call_id ? (
          <div>
            <dt className="inline text-muted-foreground">Tool call: </dt>
            <dd className="inline">
              {onSelectToolCall ? (
                <Button
                  type="button"
                  variant="link"
                  className="h-auto p-0 font-mono text-xs"
                  onClick={() => onSelectToolCall(approval.tool_call_id as string)}
                >
                  {approval.tool_call_id}
                </Button>
              ) : (
                <Link
                  className="break-all font-mono text-xs text-primary underline-offset-4 hover:underline"
                  to={`/executions/${approval.task_id}#tool-${approval.tool_call_id}`}
                >
                  {approval.tool_call_id}
                </Link>
              )}
            </dd>
          </div>
        ) : null}
      </dl>

      <div className="space-y-1">
        <p className="text-sm font-medium">Exact arguments</p>
        <pre className="max-h-64 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-xs">
          {JSON.stringify(scrubUnknown(approval.payload), null, 2)}
        </pre>
      </div>

      {decide.isError ? (
        <p className="text-sm text-destructive" role="alert">
          {errorMessage(decide.error, "The decision was not recorded.")}
        </p>
      ) : null}

      {approval.status === "pending" ? (
        <div className="space-y-2">
          <div className="space-y-1.5">
            <Label htmlFor={`approval-reason-${approval.id}`}>Reason (optional)</Label>
            <Textarea
              id={`approval-reason-${approval.id}`}
              value={reason}
              maxLength={MAX_REASON}
              rows={2}
              placeholder="Why are you approving or rejecting this?"
              onChange={(event) => setReason(event.target.value)}
            />
          </div>
          {confirming === "idle" ? (
            <div className="flex gap-2">
              <Button
                type="button"
                disabled={decide.isPending}
                onClick={() => setConfirming("approve")}
              >
                Approve once
              </Button>
              <Button
                type="button"
                variant="outline"
                disabled={decide.isPending}
                onClick={() => setConfirming("reject")}
              >
                Reject
              </Button>
            </div>
          ) : (
            <div className="flex flex-wrap items-center gap-2" role="group" aria-label="Confirm decision">
              <p className="w-full text-sm">
                {confirming === "approve"
                  ? `Approve ${approval.action} exactly as shown, this once only?`
                  : `Reject ${approval.action}? The agent will be told the call was denied.`}
              </p>
              <Button
                type="button"
                variant={confirming === "reject" ? "destructive" : "default"}
                disabled={decide.isPending}
                onClick={() =>
                  decide.mutate(confirming === "approve" ? "approve_once" : "reject")
                }
              >
                {confirming === "approve" ? "Confirm approve" : "Confirm reject"}
              </Button>
              <Button
                type="button"
                variant="ghost"
                disabled={decide.isPending}
                onClick={() => setConfirming("idle")}
              >
                Back
              </Button>
            </div>
          )}
        </div>
      ) : (
        <p className="text-sm text-muted-foreground">
          Decided{approval.decided_at ? ` ${formatTime(approval.decided_at)}` : ""}
          {approval.decided_by ? ` by ${approval.decided_by}` : ""}
          {approval.reason ? `: ${approval.reason}` : ""}
        </p>
      )}
    </article>
  );
}
