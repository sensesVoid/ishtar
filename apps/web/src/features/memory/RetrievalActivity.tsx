import { useState } from "react";
import { useQuery } from "@tanstack/react-query";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { listRetrievals } from "@/features/memory/api";
import { MemoryErrorBanner } from "@/features/memory/MemoryList";
import {
  formatIsoTime,
  memoryStatement,
  type MemoryRetrieval,
} from "@/features/memory/types";

interface RetrievalFilters {
  sessionId: string;
  taskId: string;
}

/**
 * MEM-04 retrieval activity: the persisted recall packets (MEM-03
 * `memory_retrievals`), newest first, filterable by session/task. Each
 * row shows the query, item count, token cost, and degraded flag; opening
 * a packet lists the exact items it supplied, with provenance.
 */
export function RetrievalActivity() {
  const [sessionInput, setSessionInput] = useState("");
  const [taskInput, setTaskInput] = useState("");
  const [applied, setApplied] = useState<RetrievalFilters>({ sessionId: "", taskId: "" });
  const [openPacketId, setOpenPacketId] = useState<string | null>(null);

  const retrievals = useQuery({
    queryKey: ["memory-retrievals", applied.sessionId, applied.taskId],
    queryFn: () =>
      listRetrievals({
        sessionId: applied.sessionId.trim() || undefined,
        taskId: applied.taskId.trim() || undefined,
      }),
  });

  const items: MemoryRetrieval[] = retrievals.data?.items ?? [];

  return (
    <Card>
      <CardHeader>
        <CardTitle>Retrieval activity</CardTitle>
        <CardDescription>
          Recent memory recall packets, newest first — what was supplied to
          each chat turn, and what it cost.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        <form
          className="flex flex-wrap items-end gap-3"
          onSubmit={(event) => {
            event.preventDefault();
            setApplied({ sessionId: sessionInput, taskId: taskInput });
            setOpenPacketId(null);
          }}
        >
          <div className="min-w-56 flex-1 space-y-1.5">
            <Label htmlFor="retrieval-session-id">Session ID</Label>
            <Input
              id="retrieval-session-id"
              value={sessionInput}
              onChange={(event) => setSessionInput(event.target.value)}
              placeholder="Filter by session"
            />
          </div>
          <div className="min-w-56 flex-1 space-y-1.5">
            <Label htmlFor="retrieval-task-id">Task ID</Label>
            <Input
              id="retrieval-task-id"
              value={taskInput}
              onChange={(event) => setTaskInput(event.target.value)}
              placeholder="Filter by task"
            />
          </div>
          <Button type="submit">Apply filters</Button>
        </form>

        {retrievals.isPending ? (
          <p className="text-sm text-muted-foreground">Loading retrievals…</p>
        ) : retrievals.isError ? (
          <MemoryErrorBanner
            error={retrievals.error}
            onRetry={() => void retrievals.refetch()}
          />
        ) : items.length === 0 ? (
          <p className="text-sm text-muted-foreground">No retrievals yet.</p>
        ) : (
          <ul className="space-y-3">
            {items.map((retrieval) => {
              const open = openPacketId === retrieval.id;
              return (
                <li
                  key={retrieval.id}
                  data-testid="retrieval-row"
                  className="space-y-2 rounded-md border px-3 py-2"
                >
                  <div className="flex flex-wrap items-center justify-between gap-2">
                    <p className="font-medium">{retrieval.query}</p>
                    {retrieval.degraded ? (
                      <Badge variant="outline">Degraded</Badge>
                    ) : (
                      <Badge variant="secondary">OK</Badge>
                    )}
                  </div>
                  <p className="text-xs text-muted-foreground">
                    {retrieval.items.length} items · {retrieval.tokens} tokens ·{" "}
                    {formatIsoTime(retrieval.created_at)} · scope {retrieval.scope}
                  </p>
                  <p className="break-all font-mono text-xs text-muted-foreground">
                    session {retrieval.session_id ?? "—"} · task{" "}
                    {retrieval.task_id ?? "—"}
                  </p>
                  <Button
                    type="button"
                    size="sm"
                    variant="outline"
                    aria-expanded={open}
                    onClick={() => setOpenPacketId(open ? null : retrieval.id)}
                  >
                    View packet
                  </Button>
                  {open ? (
                    <div data-testid="retrieval-packet" className="space-y-2 border-t pt-2">
                      <p className="text-sm font-medium">Packet</p>
                      {retrieval.items.length === 0 ? (
                        <p className="text-sm text-muted-foreground">
                          This packet contained no items.
                        </p>
                      ) : (
                        <ul className="space-y-1.5">
                          {retrieval.items.map((packetItem) => (
                            <li key={`${packetItem.scope}:${packetItem.kind}:${packetItem.id}`} className="text-sm">
                              <span className="font-medium">
                                {memoryStatement(packetItem)}
                              </span>{" "}
                              <span className="text-xs text-muted-foreground">
                                ({packetItem.kind} #{packetItem.id} · score{" "}
                                {packetItem.score.toFixed(2)} · {packetItem.scope} ·{" "}
                                {packetItem.why} · {packetItem.tokens} tokens)
                              </span>
                            </li>
                          ))}
                        </ul>
                      )}
                    </div>
                  ) : null}
                </li>
              );
            })}
          </ul>
        )}
      </CardContent>
    </Card>
  );
}
