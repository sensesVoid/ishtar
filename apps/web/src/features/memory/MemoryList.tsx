import { useInfiniteQuery, useQuery } from "@tanstack/react-query";

import { Button } from "@/components/ui/button";
import { isMemoryUnavailable, listMemories, searchMemories } from "@/features/memory/api";
import type { MemorySearchParams } from "@/features/memory/MemorySearch";
import {
  formatUnixMs,
  memoryStatement,
  memoryTimestamp,
  type MemoryItem,
} from "@/features/memory/types";

/**
 * Unavailable/error banner shared by the Memory Manager sections. When the
 * sidecar is down (stable 503) this says so and offers a retry; the page
 * never crashes on a memory failure.
 */
export function MemoryErrorBanner({
  error,
  onRetry,
}: {
  error: unknown;
  onRetry: () => void;
}) {
  const unavailable = isMemoryUnavailable(error);
  const message =
    error instanceof Error && error.message ? error.message : "The request failed.";
  return (
    <div
      role="alert"
      className="flex flex-wrap items-center justify-between gap-3 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm"
    >
      <p>
        <span className="font-medium">
          {unavailable ? "Memory unavailable" : "Could not load memories"}
        </span>{" "}
        <span className="text-muted-foreground">
          {unavailable
            ? "The memory sidecar could not be reached. Chat keeps working without memory."
            : message}
        </span>
      </p>
      <Button type="button" size="sm" variant="outline" onClick={onRetry}>
        Retry
      </Button>
    </div>
  );
}

interface MemoryListProps {
  /** Scope label being browsed/searched (`global` or `project:<uuid>`). */
  scope: string;
  /** Submitted search params, or null for plain browsing. */
  search: MemorySearchParams | null;
  /** Scope+id of the currently open detail item, for row highlighting. */
  selectedScope: string | null;
  selectedId: number | null;
  onSelect: (item: MemoryItem) => void;
}

function MemoryRow({
  item,
  selected,
  onSelect,
}: {
  item: MemoryItem;
  selected: boolean;
  onSelect: (item: MemoryItem) => void;
}) {
  const timestamp = formatUnixMs(memoryTimestamp(item));
  const meta = [
    `#${item.id}`,
    item.kind,
    `Score ${item.score.toFixed(2)}`,
    item.scope || "global",
    item.why || null,
    timestamp,
    item.tokens ? `${item.tokens} tokens` : null,
  ]
    .filter(Boolean)
    .join(" · ");

  return (
    <li
      data-testid="memory-row"
      className="flex flex-col gap-1 rounded-md border px-3 py-2"
      data-selected={selected || undefined}
    >
      <button
        type="button"
        className="text-left font-medium hover:underline"
        aria-pressed={selected}
        onClick={() => onSelect(item)}
      >
        {memoryStatement(item)}
      </button>
      <p className="text-xs text-muted-foreground">{meta}</p>
    </li>
  );
}

/**
 * MEM-04 results list. With a submitted query it shows ranked search hits
 * (kind-filtered client-side, since the MEM-03 search handler ignores the
 * forwarded kind); otherwise it pages through the scope browse endpoint
 * with a Load more button driven by `next_cursor`.
 */
export function MemoryList({ scope, search, selectedScope, selectedId, onSelect }: MemoryListProps) {
  const query = search?.query.trim() ?? "";

  const searchQuery = useQuery({
    queryKey: ["memory-search", scope, search?.query ?? "", search?.kind ?? "", search?.limit ?? 20],
    queryFn: () =>
      searchMemories({
        scope,
        query,
        limit: search?.limit ?? 20,
        kind: search?.kind || undefined,
      }),
    enabled: query !== "",
  });

  const browseQuery = useInfiniteQuery({
    queryKey: ["memories", scope, search?.kind ?? "", search?.limit ?? 20],
    queryFn: ({ pageParam }) =>
      listMemories({
        scope,
        kind: search?.kind || undefined,
        cursor: pageParam ?? undefined,
        limit: search?.limit ?? 20,
      }),
    initialPageParam: null as string | null,
    getNextPageParam: (lastPage) => lastPage.next_cursor ?? undefined,
    enabled: query === "",
  });

  const isSearch = query !== "";
  const pending = isSearch ? searchQuery.isPending : browseQuery.isPending;
  const error = isSearch ? searchQuery.error : browseQuery.error;
  const refetch = isSearch ? () => void searchQuery.refetch() : () => void browseQuery.refetch();

  let items: MemoryItem[] = [];
  if (isSearch) {
    items = searchQuery.data?.items ?? [];
    if (search?.kind) {
      items = items.filter((item) => item.kind === search.kind);
    }
  } else {
    items = browseQuery.data?.pages.flatMap((page) => page.items) ?? [];
  }

  const isSelected = (item: MemoryItem) =>
    selectedId === item.id && (selectedScope == null || selectedScope === scope);

  return (
    <div className="space-y-3">
      {pending ? (
        <p className="text-sm text-muted-foreground">Loading memories…</p>
      ) : error ? (
        <MemoryErrorBanner error={error} onRetry={refetch} />
      ) : items.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          {isSearch ? "No memories matched your search." : "No memories found."}
        </p>
      ) : (
        <ul className="space-y-2">
          {items.map((item) => (
            <MemoryRow
              key={`${item.scope || scope}:${item.kind}:${item.id}`}
              item={item}
              selected={isSelected(item)}
              onSelect={onSelect}
            />
          ))}
        </ul>
      )}

      {!isSearch && browseQuery.hasNextPage ? (
        <Button
          type="button"
          variant="outline"
          disabled={browseQuery.isFetchingNextPage}
          onClick={() => void browseQuery.fetchNextPage()}
        >
          {browseQuery.isFetchingNextPage ? "Loading…" : "Load more"}
        </Button>
      ) : null}
    </div>
  );
}
