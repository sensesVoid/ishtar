import { useState } from "react";
import { useQuery } from "@tanstack/react-query";

import { listProjects } from "@/features/projects/api";
import { MemoryDetail } from "@/features/memory/MemoryDetail";
import { MemoryList } from "@/features/memory/MemoryList";
import { MemorySearch, type MemorySearchParams } from "@/features/memory/MemorySearch";
import { RetrievalActivity } from "@/features/memory/RetrievalActivity";
import { SkillCatalog } from "@/features/memory/SkillCatalog";
import { projectScopeLabel, type MemoryItem } from "@/features/memory/types";

const selectClass =
  "flex h-10 rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2 disabled:cursor-not-allowed disabled:opacity-50";

interface Selection {
  item: MemoryItem;
  scope: string;
}

/**
 * MEM-04 Memory Manager page: scope-scoped browse/search of long-term
 * memory with a provenance detail drawer (correct/archive/reverse),
 * the retrieval-activity provenance log, and the read-only skill catalog.
 * Memory is reference data only — nothing here grants permissions.
 */
export function MemoryPage() {
  const [scope, setScope] = useState("global");
  const [search, setSearch] = useState<MemorySearchParams | null>(null);
  const [selected, setSelected] = useState<Selection | null>(null);

  const projects = useQuery({
    queryKey: ["projects"],
    queryFn: listProjects,
  });

  const handleScopeChange = (nextScope: string) => {
    setScope(nextScope);
    setSearch(null);
    setSelected(null);
  };

  const handleSelect = (item: MemoryItem) => {
    setSelected({ item, scope: item.scope && item.scope !== "" ? item.scope : scope });
  };

  return (
    <div className="mx-auto max-w-6xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Memory Manager</h1>
        <p className="text-sm text-muted-foreground">
          Browse, search, inspect, and correct long-term memory. Every item
          shows where it came from; corrections retire the old belief and
          create a new one. Memory is reference data only — it cannot grant
          permissions.
        </p>
      </div>

      <div className="space-y-1.5">
        <label htmlFor="memory-scope" className="text-sm font-medium">
          Scope
        </label>
        <select
          id="memory-scope"
          className={selectClass}
          value={scope}
          onChange={(event) => handleScopeChange(event.target.value)}
        >
          <option value="global">Global</option>
          {(projects.data?.items ?? []).map((project) => (
            <option key={project.id} value={projectScopeLabel(project.id)}>
              {project.name}
            </option>
          ))}
        </select>
        {projects.isError ? (
          <p className="text-xs text-muted-foreground">
            Project scopes could not be loaded; Global is still available.
          </p>
        ) : null}
      </div>

      <div className="flex flex-col gap-6 lg:flex-row">
        <section className="min-w-0 flex-1 space-y-4">
          <MemorySearch
            onSearch={(params) => setSearch(params)}
            onClear={() => setSearch(null)}
          />
          <MemoryList
            scope={scope}
            search={search}
            selectedScope={selected?.scope ?? null}
            selectedId={selected?.item.id ?? null}
            onSelect={handleSelect}
          />
        </section>

        {selected ? (
          <MemoryDetail
            key={`${selected.scope}:${selected.item.id}`}
            item={selected.item}
            scope={selected.scope}
            onClose={() => setSelected(null)}
            onSelect={handleSelect}
          />
        ) : null}
      </div>

      <RetrievalActivity />
      <SkillCatalog />
    </div>
  );
}
