import { useState } from "react";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import type { SkillSummary } from "@/features/memory/types";
import { skillRefProblems } from "@/features/agents/types";
import { cn } from "@/lib/utils";

export interface SkillPickerProps {
  /** Mem_Gods catalog summaries (incl. retired flags); never bodies. */
  skills: SkillSummary[];
  selectedIds: number[];
  onChange: (ids: number[]) => void;
  loading?: boolean;
  error?: string | null;
}

/**
 * Searchable Mem_Gods skill picker (AGT-07): filters by `#id`, name,
 * trigger keys, and version. Retired skills are disabled + dimmed and
 * cannot be selected. Selected ids that are retired or no longer in
 * the catalog render as removable warnings — the form blocks saving
 * while any remain (the server independently re-validates with 422).
 * Only numeric ids are ever reported upward.
 */
export function SkillPicker({
  skills,
  selectedIds,
  onChange,
  loading = false,
  error = null,
}: SkillPickerProps) {
  const [search, setSearch] = useState("");
  const needle = search.trim().toLowerCase();
  const visible = skills.filter((skill) => {
    if (needle === "") return true;
    return (
      `#${skill.id}`.includes(needle) ||
      String(skill.id).includes(needle) ||
      skill.name.toLowerCase().includes(needle) ||
      skill.trigger_keys.some((key) => key.toLowerCase().includes(needle)) ||
      `v${skill.version}`.includes(needle) ||
      String(skill.version).includes(needle)
    );
  });

  // While the catalog is loading (or failed), nothing is known to be
  // missing/retired yet — warnings only apply to a settled catalog.
  const problems =
    loading || error
      ? { missing: [] as number[], retired: [] as number[] }
      : skillRefProblems(selectedIds, skills);
  const byId = new Map(skills.map((skill) => [skill.id, skill]));

  function toggle(id: number, checked: boolean) {
    onChange(
      checked
        ? [...selectedIds, id]
        : selectedIds.filter((selected) => selected !== id),
    );
  }

  function remove(id: number) {
    onChange(selectedIds.filter((selected) => selected !== id));
  }

  return (
    <div className="space-y-3">
      <div className="space-y-1.5">
        <Label htmlFor="agent-skill-search">Search skills</Label>
        <Input
          id="agent-skill-search"
          value={search}
          onChange={(event) => setSearch(event.target.value)}
          placeholder="#id, name, trigger, or version"
        />
      </div>

      {loading ? (
        <p className="text-sm text-muted-foreground">Loading skills…</p>
      ) : error ? (
        <p className="text-sm text-destructive">{error}</p>
      ) : (
        <div className="max-h-56 space-y-1 overflow-y-auto rounded-md border p-2">
          {visible.length === 0 ? (
            <p className="text-sm text-muted-foreground">No skills match.</p>
          ) : (
            visible.map((skill) => (
              <label
                key={skill.id}
                className={cn(
                  "flex items-center gap-2 rounded px-1 py-1 text-sm",
                  skill.retired && "opacity-60",
                )}
              >
                <input
                  type="checkbox"
                  className="h-4 w-4"
                  checked={selectedIds.includes(skill.id)}
                  disabled={skill.retired}
                  onChange={(event) => toggle(skill.id, event.target.checked)}
                />
                <span className="font-mono">#{skill.id}</span>
                <span className="font-medium">{skill.name}</span>
                <span className="text-muted-foreground">
                  triggers: {skill.trigger_keys.join(", ") || "—"}
                </span>
                <span className="text-muted-foreground">v{skill.version}</span>
                {skill.retired ? <Badge variant="outline">Retired</Badge> : null}
              </label>
            ))
          )}
        </div>
      )}

      {problems.missing.map((id) => (
        <div key={`missing-${id}`} className="flex flex-wrap items-center gap-2 text-sm">
          <p className="text-destructive">
            Skill #{id} is missing from the catalog — remove it to save.
          </p>
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-label={`Remove skill ${id}`}
            onClick={() => remove(id)}
          >
            Remove
          </Button>
        </div>
      ))}
      {problems.retired.map((id) => (
        <div key={`retired-${id}`} className="flex flex-wrap items-center gap-2 text-sm">
          <p className="text-destructive">
            Skill #{id} ({byId.get(id)?.name ?? "unknown"}) is retired — remove it to save.
          </p>
          <Button
            type="button"
            size="sm"
            variant="outline"
            aria-label={`Remove skill ${id}`}
            onClick={() => remove(id)}
          >
            Remove
          </Button>
        </div>
      ))}
    </div>
  );
}
