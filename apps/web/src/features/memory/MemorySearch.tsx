import { useState } from "react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

export interface MemorySearchParams {
  query: string;
  kind: string;
  limit: number;
}

interface MemorySearchProps {
  /** Apply a search (empty query = browse with the kind/limit filters). */
  onSearch: (params: MemorySearchParams) => void;
  /** Clear the search back to plain browsing. */
  onClear: () => void;
}

const selectClass =
  "flex h-10 rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50";

/**
 * MEM-04 search form: query, kind filter, and result limit for the
 * currently selected scope. Submitting hands the params to the page,
 * which renders them through {@link MemoryList}.
 */
export function MemorySearch({ onSearch, onClear }: MemorySearchProps) {
  const [query, setQuery] = useState("");
  const [kind, setKind] = useState("");
  const [limit, setLimit] = useState(20);

  return (
    <form
      className="flex flex-wrap items-end gap-3"
      onSubmit={(event) => {
        event.preventDefault();
        onSearch({ query: query.trim(), kind, limit });
      }}
    >
      <div className="min-w-56 flex-1 space-y-1.5">
        <Label htmlFor="memory-search-query">Search memories</Label>
        <Input
          id="memory-search-query"
          value={query}
          onChange={(event) => setQuery(event.target.value)}
          placeholder="e.g. hamster cage"
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="memory-search-kind">Kind</Label>
        <select
          id="memory-search-kind"
          className={selectClass}
          value={kind}
          onChange={(event) => setKind(event.target.value)}
        >
          <option value="">All kinds</option>
          <option value="fact">fact</option>
          <option value="skill">skill</option>
          <option value="agent">agent</option>
          <option value="episode">episode</option>
        </select>
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="memory-search-limit">Limit</Label>
        <select
          id="memory-search-limit"
          className={selectClass}
          value={limit}
          onChange={(event) => setLimit(Number(event.target.value))}
        >
          <option value={10}>10</option>
          <option value={20}>20</option>
          <option value={50}>50</option>
        </select>
      </div>
      <Button type="submit">Search</Button>
      <Button
        type="button"
        variant="outline"
        onClick={() => {
          setQuery("");
          setKind("");
          setLimit(20);
          onClear();
        }}
      >
        Browse all
      </Button>
    </form>
  );
}
