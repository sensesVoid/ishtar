import { Link } from "react-router-dom";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  durationMs,
  formatDuration,
  formatTime,
  scrubbedJson,
  type Execution,
  type ToolCall,
} from "@/features/executions/types";

export interface ToolCallDetailProps {
  toolCall: ToolCall | null;
  /** Owning execution (attempt + timestamps); the task id comes from it. */
  execution?: Execution | null;
  onClose: () => void;
}

/**
 * Tool-call drawer (AGT-06): key, risk, exact scrubbed args, result,
 * error, duration, and approval link. Args/result pass through a
 * defensive client scrub on top of the server-scrubbed fields, so
 * execution-token keys never render at any depth.
 */
export function ToolCallDetail({ toolCall, execution, onClose }: ToolCallDetailProps) {
  if (!toolCall) return null;

  const duration = formatDuration(durationMs(toolCall.started_at, toolCall.ended_at));
  const taskId = execution?.task_id;

  return (
    <div
      role="dialog"
      aria-label={`Tool call details for ${toolCall.tool_key}`}
      className="fixed inset-y-0 right-0 z-40 flex w-full max-w-md flex-col border-l bg-background shadow-lg"
    >
      <div className="flex items-center justify-between border-b px-4 py-3">
        <h2 className="font-mono text-base font-semibold">{toolCall.tool_key}</h2>
        <Button type="button" variant="outline" size="sm" onClick={onClose}>
          Close
        </Button>
      </div>

      <div className="flex-1 space-y-4 overflow-auto px-4 py-3">
        <dl className="grid gap-1 text-sm">
          <div>
            <dt className="inline text-muted-foreground">Status: </dt>
            <dd className="inline">
              <Badge variant="secondary">{toolCall.status}</Badge>
            </dd>
          </div>
          <div>
            <dt className="inline text-muted-foreground">Risk: </dt>
            <dd className="inline">{toolCall.risk}</dd>
          </div>
          <div>
            <dt className="inline text-muted-foreground">Duration: </dt>
            <dd className="inline">{duration}</dd>
          </div>
          <div>
            <dt className="inline text-muted-foreground">Started: </dt>
            <dd className="inline">{formatTime(toolCall.started_at)}</dd>
          </div>
          <div>
            <dt className="inline text-muted-foreground">Ended: </dt>
            <dd className="inline">{formatTime(toolCall.ended_at)}</dd>
          </div>
          <div>
            <dt className="inline text-muted-foreground">Execution: </dt>
            <dd className="inline break-all font-mono text-xs">{toolCall.execution_id}</dd>
          </div>
          {execution ? (
            <div>
              <dt className="inline text-muted-foreground">Attempt: </dt>
              <dd className="inline">{execution.attempt}</dd>
            </div>
          ) : null}
          {toolCall.approval_id ? (
            <div>
              <dt className="inline text-muted-foreground">Approval: </dt>
              <dd className="inline">
                {taskId ? (
                  <Link
                    className="break-all font-mono text-xs text-primary underline-offset-4 hover:underline"
                    to={`/executions/${taskId}#approval-${toolCall.approval_id}`}
                  >
                    {toolCall.approval_id}
                  </Link>
                ) : (
                  <span className="break-all font-mono text-xs">{toolCall.approval_id}</span>
                )}
              </dd>
            </div>
          ) : null}
        </dl>

        <div className="space-y-1">
          <p className="text-sm font-medium">Arguments</p>
          <pre className="max-h-64 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-xs">
            {scrubbedJson(toolCall.args)}
          </pre>
        </div>

        {toolCall.result != null ? (
          <div className="space-y-1">
            <p className="text-sm font-medium">Result</p>
            <pre className="max-h-64 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-xs">
              {scrubbedJson(toolCall.result)}
            </pre>
          </div>
        ) : null}

        {toolCall.error != null ? (
          <div className="space-y-1">
            <p className="text-sm font-medium">Error</p>
            <pre className="max-h-64 overflow-auto whitespace-pre-wrap rounded-md border bg-destructive/10 p-3 font-mono text-xs">
              {scrubbedJson(toolCall.error)}
            </pre>
          </div>
        ) : null}
      </div>
    </div>
  );
}
