import { Badge } from "@/components/ui/badge";

/**
 * MEM-03 memory provenance badge for one chat message.
 *
 * The backend stamps the user turn's `metadata` with the recall outcome:
 * `memory: "unavailable"` when recall could not run (chat proceeded
 * without memory), or `memory_retrieval_id` (+ `memory_count` /
 * `memory_tokens`, and `memory_degraded: true` when a scope degraded)
 * linking to the persisted `memory_retrievals` row. This badge renders
 * that outcome honestly: nothing for ordinary messages or empty recalls,
 * "Memory unavailable" when memory could not run, "Memory degraded"
 * when some scopes failed, otherwise "Memory · N" with the retrieval id
 * as the title (the Memory Manager deep-links from there in MEM-04).
 */

export type MemoryBadgeState =
  | { kind: "unavailable" }
  | { kind: "degraded"; retrievalId?: string; count?: number }
  | { kind: "retrieved"; retrievalId: string; count?: number };

/** Interpret a message `metadata` value as a memory badge state, if any. */
export function memoryBadgeState(metadata: unknown): MemoryBadgeState | null {
  if (metadata == null || typeof metadata !== "object" || Array.isArray(metadata)) {
    return null;
  }
  const record = metadata as Record<string, unknown>;
  if (record.memory === "unavailable") {
    return { kind: "unavailable" };
  }
  const retrievalId =
    typeof record.memory_retrieval_id === "string" && record.memory_retrieval_id !== ""
      ? record.memory_retrieval_id
      : undefined;
  const count = typeof record.memory_count === "number" ? record.memory_count : undefined;
  if (record.memory_degraded === true) {
    return { kind: "degraded", retrievalId, count };
  }
  if (retrievalId !== undefined && (count === undefined || count > 0)) {
    return { kind: "retrieved", retrievalId, count };
  }
  return null;
}

export function MemoryBadge({ metadata }: { metadata: unknown }) {
  const state = memoryBadgeState(metadata);
  if (state === null) {
    return null;
  }
  if (state.kind === "unavailable") {
    return (
      <Badge
        variant="destructive"
        data-testid="memory-unavailable-badge"
        title="Memory recall was unavailable for this turn; the prompt was sent without memory"
      >
        Memory unavailable
      </Badge>
    );
  }
  const title = state.retrievalId ? `Retrieval ${state.retrievalId}` : undefined;
  if (state.kind === "degraded") {
    return (
      <Badge variant="outline" data-testid="memory-degraded-badge" title={title}>
        Memory degraded
      </Badge>
    );
  }
  return (
    <Badge variant="secondary" data-testid="memory-retrieved-badge" title={title}>
      Memory{state.count !== undefined ? ` · ${state.count}` : ""}
    </Badge>
  );
}
