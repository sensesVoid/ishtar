import { useMemo, useState } from "react";
import { toast } from "sonner";

import { useEventStreamContext } from "@/app/event-stream";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { downloadArtifact } from "@/features/artifacts/api";
import { ArtifactPreview } from "@/features/artifacts/ArtifactPreview";
import type { Artifact } from "@/features/artifacts/types";
import { ToolCallDetail } from "@/features/executions/ToolCallDetail";
import {
  collectArtifactIds,
  dataField,
  dataString,
  durationMs,
  errorMessage,
  formatDuration,
  formatTime,
  isRelevantToTask,
  scrubbedJson,
  type Approval,
  type Execution,
  type TaskEvent,
  type ToolCall,
} from "@/features/executions/types";

export interface TimelineProps {
  taskId: string;
  /** Fetched task events (`GET /tasks/{id}/events?after=0`). */
  events: TaskEvent[];
  executions: Execution[];
  toolCalls: ToolCall[];
  approvals: Approval[];
  /** Known artifacts; only linked, known artifacts render previews. */
  artifacts: Artifact[];
  /** Task plan JSON to show as the opening entry, when present. */
  plan?: unknown;
  selectedToolCallId?: string | null;
  onSelectToolCall?: (toolCallId: string | null) => void;
}

interface Entry {
  key: string;
  time: string | null;
  seq: number;
  order: number;
  content: React.ReactNode;
}

function stringField(data: unknown, ...keys: string[]): string | null {
  for (const key of keys) {
    const value = dataString(data, key);
    if (value) return value;
  }
  return null;
}

function timeMs(value: string | null): number {
  if (!value) return 0;
  const ms = new Date(value).getTime();
  return Number.isNaN(ms) ? 0 : ms;
}

/**
 * The task timeline (AGT-06): state transitions, plan, text milestones,
 * tool calls, approvals, artifacts, errors, memory, and execution
 * events merged from the fetched log plus relevant live SSE events,
 * de-duplicated by id/seq and ordered by time then seq.
 */
export function Timeline({
  taskId,
  events,
  executions,
  toolCalls,
  approvals,
  artifacts,
  plan,
  selectedToolCallId,
  onSelectToolCall,
}: TimelineProps) {
  const { events: liveEvents } = useEventStreamContext();
  const [internalSelectedId, setInternalSelectedId] = useState<string | null>(null);
  const [openArtifacts, setOpenArtifacts] = useState<Set<string>>(new Set());
  const [downloadingId, setDownloadingId] = useState<string | null>(null);

  const selectedId = selectedToolCallId !== undefined ? selectedToolCallId : internalSelectedId;
  const selectToolCall = (id: string | null) => {
    if (onSelectToolCall) onSelectToolCall(id);
    if (selectedToolCallId === undefined) setInternalSelectedId(id);
  };

  const executionById = useMemo(
    () => new Map(executions.map((e) => [e.id, e])),
    [executions],
  );
  const toolCallById = useMemo(() => {
    const map = new Map<string, ToolCall>();
    for (const call of toolCalls) {
      map.set(call.id, call);
      if (call.opencode_call_id) map.set(call.opencode_call_id, call);
    }
    return map;
  }, [toolCalls]);
  const approvalById = useMemo(
    () => new Map(approvals.map((a) => [a.id, a])),
    [approvals],
  );
  const artifactById = useMemo(() => new Map(artifacts.map((a) => [a.id, a])), [artifacts]);

  const linkedArtifactIds = useMemo(
    () => new Set(collectArtifactIds(events, toolCalls)),
    [events, toolCalls],
  );

  const merged = useMemo(() => {
    const executionIds = new Set(executions.map((e) => e.id));
    const approvalIds = new Set(approvals.map((a) => a.id));
    const relevantLive = liveEvents.filter((event) => {
      if (isRelevantToTask(event, taskId, { executionIds, approvalIds })) return true;
      // A live artifact creation counts once its id is linked to the task.
      return (
        event.type === "artifact.created" &&
        (linkedArtifactIds.has(event.aggregate.id) ||
          linkedArtifactIds.has(dataString(event.data, "id") ?? ""))
      );
    });
    const byId = new Map<string, TaskEvent>();
    const bySeq = new Map<number, TaskEvent>();
    for (const event of [...events, ...relevantLive]) {
      if (byId.has(event.id) || bySeq.has(event.seq)) continue;
      byId.set(event.id, event);
      bySeq.set(event.seq, event);
    }
    return [...byId.values()].sort(
      (a, b) => timeMs(a.occurred_at) - timeMs(b.occurred_at) || a.seq - b.seq,
    );
  }, [events, liveEvents, taskId, executions, approvals, linkedArtifactIds]);

  const selectedToolCall = selectedId
    ? (toolCalls.find((c) => c.id === selectedId) ?? null)
    : null;

  function toggleArtifact(id: string) {
    setOpenArtifacts((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  async function handleDownload(artifact: Artifact) {
    setDownloadingId(artifact.id);
    try {
      await downloadArtifact(artifact);
    } catch (error) {
      toast.error(errorMessage(error, "Download failed"));
    } finally {
      setDownloadingId(null);
    }
  }

  function artifactContent(artifact: Artifact) {
    const open = openArtifacts.has(artifact.id);
    return (
      <div className="space-y-2">
        <div className="flex flex-wrap items-center gap-2">
          <span className="font-medium">{artifact.name}</span>
          <Badge variant="secondary">{artifact.mime}</Badge>
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-label={`Preview ${artifact.name}`}
            aria-expanded={open}
            onClick={() => toggleArtifact(artifact.id)}
          >
            {open ? "Hide preview" : "Preview"}
          </Button>
          <Button
            type="button"
            size="sm"
            variant="ghost"
            disabled={downloadingId === artifact.id}
            onClick={() => void handleDownload(artifact)}
          >
            {downloadingId === artifact.id ? "Downloading…" : "Download"}
          </Button>
        </div>
        {open ? <ArtifactPreview artifact={artifact} /> : null}
      </div>
    );
  }

  const entries = useMemo<Entry[]>(() => {
    const list: Entry[] = [];
    let order = 0;
    const push = (time: string | null, seq: number, content: React.ReactNode) => {
      order += 1;
      list.push({ key: `e${order}`, time, seq, order, content });
    };

    if (plan != null) {
      push(null, -1, (
        <div className="space-y-1">
          <p className="font-medium">Plan</p>
          <pre className="max-h-48 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-2 font-mono text-xs">
            {scrubbedJson(plan)}
          </pre>
        </div>
      ));
    }

    const matchedToolCalls = new Set<string>();
    const matchedApprovals = new Set<string>();
    const matchedArtifacts = new Set<string>();
    // One entry per tool call: a finished call absorbs its `started` event.
    const finishedToolCalls = new Set<string>();
    for (const event of merged) {
      if (event.type !== "tool_call.completed" && event.type !== "tool_call.failed") continue;
      const rawId = stringField(event.data, "tool_call_id");
      const record = rawId ? toolCallById.get(rawId) : undefined;
      if (record) finishedToolCalls.add(record.id);
      if (rawId) finishedToolCalls.add(rawId);
    }

    for (const event of merged) {
      const data = event.data;
      const time = event.occurred_at;
      switch (event.type) {
        case "task.created":
          push(time, event.seq, (
            <p>
              <span className="font-medium">Task created</span>{" "}
              <span className="text-muted-foreground">
                {stringField(data, "to") ?? "CREATED"}
              </span>
            </p>
          ));
          break;
        case "task.status_changed":
        case "task.completed":
        case "task.failed": {
          const from = stringField(data, "from");
          const to = stringField(data, "to");
          const label =
            event.type === "task.completed"
              ? "Task completed"
              : event.type === "task.failed"
                ? "Task failed"
                : "Status changed";
          push(time, event.seq, (
            <p>
              <span className="font-medium">{label}</span>{" "}
              {from ? <span className="font-mono">{from}</span> : null}
              {from && to ? <span> → </span> : null}
              {to ? <span className="font-mono font-medium">{to}</span> : null}
            </p>
          ));
          break;
        }
        case "message.started":
        case "message.delta":
          // Streamed deltas are milestones only once completed.
          break;
        case "message.completed": {
          const text = stringField(data, "text");
          if (text) {
            push(time, event.seq, (
              <div className="space-y-1">
                <p className="font-medium">Text milestone</p>
                <p className="whitespace-pre-wrap text-sm">{text}</p>
              </div>
            ));
          }
          break;
        }
        case "tool_call.started":
        case "tool_call.completed":
        case "tool_call.failed": {
          const recordId = stringField(data, "tool_call_id");
          const record = recordId ? toolCallById.get(recordId) : undefined;
          if (record) matchedToolCalls.add(record.id);
          if (
            event.type === "tool_call.started" &&
            ((record && finishedToolCalls.has(record.id)) ||
              (recordId != null && record == null && finishedToolCalls.has(recordId)))
          ) {
            break;
          }
          const toolKey =
            stringField(data, "tool_key") ?? record?.tool_key ?? "tool call";
          const phase =
            event.type === "tool_call.started"
              ? "started"
              : event.type === "tool_call.completed"
                ? "completed"
                : "failed";
          push(time, event.seq, (
            <div className="flex flex-wrap items-center gap-2">
              <Button
                type="button"
                variant="link"
                className="h-auto p-0 font-mono text-sm"
                onClick={() => record && selectToolCall(record.id)}
              >
                {toolKey}
              </Button>
              <span className="text-muted-foreground">tool call {phase}</span>
              {record ? <span className="text-xs text-muted-foreground">{record.risk}</span> : null}
              {record ? (
                <span className="text-xs text-muted-foreground">
                  {formatDuration(durationMs(record.started_at, record.ended_at))}
                </span>
              ) : null}
            </div>
          ));
          break;
        }
        case "approval.requested":
        case "approval.decided":
        case "approval.expired": {
          const approvalId = stringField(data, "approval_id");
          const record = approvalId ? approvalById.get(approvalId) : undefined;
          if (record) matchedApprovals.add(record.id);
          const action =
            stringField(data, "action", "tool_key") ?? record?.action ?? "approval";
          const target = stringField(data, "target") ?? record?.target ?? undefined;
          const hash = stringField(data, "payload_hash") ?? record?.payload_hash;
          const risk = stringField(data, "risk") ?? record?.risk;
          const reason = stringField(data, "reason") ?? record?.reason ?? undefined;
          const status = stringField(data, "status", "decision") ?? record?.status;
          const expiresAt = stringField(data, "expires_at") ?? record?.expires_at;
          const label =
            event.type === "approval.requested"
              ? "Approval requested"
              : event.type === "approval.decided"
                ? "Approval decided"
                : "Approval expired";
          push(time, event.seq, (
            <div className="space-y-1">
              <p>
                <span className="font-medium">{label}</span>{" "}
                <span className="font-mono">{action}</span>
              </p>
              <p className="text-xs text-muted-foreground">
                {target ? <>Target <span className="font-mono">{target}</span> · </> : null}
                {risk ? <>Risk {risk} · </> : null}
                {status ? <>Status {status} · </> : null}
                {reason ? <>Reason {reason} · </> : null}
                {hash ? <>Payload hash <span className="font-mono">{hash}</span> · </> : null}
                {expiresAt ? <>Expires {formatTime(expiresAt)} · </> : null}
                {approvalId ?? record?.id ? (
                  <>Approval <span className="font-mono">{approvalId ?? record?.id}</span></>
                ) : null}
              </p>
            </div>
          ));
          break;
        }
        case "artifact.created": {
          const artifactId = stringField(data, "id") ?? event.aggregate.id;
          const artifact = artifactById.get(artifactId);
          if (!artifact || !linkedArtifactIds.has(artifactId)) break;
          matchedArtifacts.add(artifactId);
          push(time, event.seq, (
            <div className="space-y-1">
              <p className="font-medium">Artifact created</p>
              {artifactContent(artifact)}
            </div>
          ));
          break;
        }
        case "memory.retrieved": {
          const retrievalId = stringField(data, "retrieval_id");
          const count = dataField(data, "count");
          const tokens = dataField(data, "tokens");
          const degraded = dataField(data, "degraded") === true;
          push(time, event.seq, (
            <p>
              <span className="font-medium">Memory retrieved</span>{" "}
              <span className="text-muted-foreground">
                {typeof count === "number" ? `${count} items · ` : ""}
                {typeof tokens === "number" ? `${tokens} tokens · ` : ""}
                {degraded ? "degraded · " : ""}
                {retrievalId ?? ""}
              </span>
            </p>
          ));
          break;
        }
        case "execution.started":
          push(time, event.seq, <p><span className="font-medium">Execution started</span></p>);
          break;
        case "execution.completed":
          push(time, event.seq, (
            <p>
              <span className="font-medium">Execution completed</span>
            </p>
          ));
          break;
        case "execution.failed":
        case "execution.event": {
          const errorText = stringField(data, "error", "kind");
          push(time, event.seq, (
            <p>
              <span className="font-medium">
                {event.type === "execution.failed" ? "Execution failed" : "Execution event"}
              </span>{" "}
              {errorText ? <span className="text-destructive">{errorText}</span> : null}
            </p>
          ));
          break;
        }
        default: {
          const errorText = stringField(data, "error");
          push(time, event.seq, (
            <div className="space-y-1">
              <p className="font-mono text-sm font-medium">{event.type}</p>
              {errorText ? (
                <p className="text-sm text-destructive">{errorText}</p>
              ) : (
                <pre className="max-h-40 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-2 font-mono text-xs">
                  {scrubbedJson(data)}
                </pre>
              )}
            </div>
          ));
          break;
        }
      }
    }

    // Tool calls with no matching event still appear, at their start time.
    for (const call of toolCalls) {
      if (matchedToolCalls.has(call.id)) continue;
      push(call.started_at, 0, (
        <div className="flex flex-wrap items-center gap-2">
          <Button
            type="button"
            variant="link"
            className="h-auto p-0 font-mono text-sm"
            onClick={() => selectToolCall(call.id)}
          >
            {call.tool_key}
          </Button>
          <span className="text-muted-foreground">tool call {call.status}</span>
          <span className="text-xs text-muted-foreground">{call.risk}</span>
          <span className="text-xs text-muted-foreground">
            {formatDuration(durationMs(call.started_at, call.ended_at))}
          </span>
        </div>
      ));
    }

    // Approvals with no matching event still appear, at request time.
    for (const approval of approvals) {
      if (matchedApprovals.has(approval.id)) continue;
      push(approval.requested_at, 0, (
        <div className="space-y-1">
          <p>
            <span className="font-medium">Approval requested</span>{" "}
            <span className="font-mono">{approval.action}</span>
          </p>
          <p className="text-xs text-muted-foreground">
            {approval.target ? <>Target <span className="font-mono">{approval.target}</span> · </> : null}
            Risk {approval.risk} · Status {approval.status} · Payload hash{" "}
            <span className="font-mono">{approval.payload_hash}</span> · Expires{" "}
            {formatTime(approval.expires_at)} · Approval{" "}
            <span className="font-mono">{approval.id}</span>
          </p>
        </div>
      ));
    }

    // Linked artifacts with no `artifact.created` event appear once.
    for (const artifactId of linkedArtifactIds) {
      if (matchedArtifacts.has(artifactId)) continue;
      const artifact = artifactById.get(artifactId);
      if (!artifact) continue;
      const call = toolCalls.find((c) => dataString(c.result, "artifact_id") === artifactId);
      push(call?.ended_at ?? artifact.created_at, 0, (
        <div className="space-y-1">
          <p className="font-medium">Artifact linked</p>
          {artifactContent(artifact)}
        </div>
      ));
    }

    return list.sort(
      (a, b) => timeMs(a.time) - timeMs(b.time) || a.seq - b.seq || a.order - b.order,
    );
    // artifactContent/selectToolCall are stable enough for this memo; the
    // entry list re-derives whenever any fetched input changes.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [
    merged,
    plan,
    toolCalls,
    approvals,
    linkedArtifactIds,
    artifactById,
    toolCallById,
    approvalById,
    openArtifacts,
    downloadingId,
  ]);

  if (entries.length === 0) {
    return (
      <div>
        <p className="text-sm text-muted-foreground">No timeline events yet.</p>
        {selectedToolCall ? (
          <ToolCallDetail
            toolCall={selectedToolCall}
            execution={executionById.get(selectedToolCall.execution_id) ?? null}
            onClose={() => selectToolCall(null)}
          />
        ) : null}
      </div>
    );
  }

  return (
    <div>
      <ol className="space-y-3">
        {entries.map((entry) => (
          <li key={entry.key} data-testid="timeline-entry" className="border-l-2 pl-3">
            {entry.content}
            <p className="text-xs text-muted-foreground">
              {entry.time ? formatTime(entry.time) : ""}
            </p>
          </li>
        ))}
      </ol>
      {selectedToolCall ? (
        <ToolCallDetail
          toolCall={selectedToolCall}
          execution={executionById.get(selectedToolCall.execution_id) ?? null}
          onClose={() => selectToolCall(null)}
        />
      ) : null}
    </div>
  );
}
