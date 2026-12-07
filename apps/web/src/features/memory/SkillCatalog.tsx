import { useState } from "react";
import { useQuery } from "@tanstack/react-query";

import { Badge } from "@/components/ui/badge";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow,
} from "@/components/ui/table";
import { listSkills } from "@/features/memory/api";
import { MemoryErrorBanner } from "@/features/memory/MemoryList";
import { cn } from "@/lib/utils";

/**
 * MEM-04 skill catalog: the read-only global skill summaries from
 * Mem_Gods (`GET /skills`). Bodies are never fetched or rendered here —
 * ISHTAR references skills by id and Mem_Gods owns their definitions.
 * Retired skills are hidden by default and styled dimmed when shown.
 */
export function SkillCatalog() {
  const [search, setSearch] = useState("");
  const [showRetired, setShowRetired] = useState(false);

  const skills = useQuery({
    queryKey: ["skills"],
    queryFn: listSkills,
  });

  const all = skills.data?.items ?? [];
  const needle = search.trim().toLowerCase();
  const visible = all.filter((skill) => {
    if (skill.retired && !showRetired) {
      return false;
    }
    if (needle === "") {
      return true;
    }
    return (
      skill.name.toLowerCase().includes(needle) ||
      skill.trigger_keys.some((key) => key.toLowerCase().includes(needle))
    );
  });

  return (
    <Card>
      <CardHeader>
        <CardTitle>Skill catalog</CardTitle>
        <CardDescription>
          Global skills owned by Mem_Gods, read-only. Retired skills are
          hidden by default.
        </CardDescription>
      </CardHeader>
      <CardContent className="space-y-4">
        <div className="flex flex-wrap items-end gap-4">
          <div className="min-w-56 flex-1 space-y-1.5">
            <Label htmlFor="skill-search">Search skills</Label>
            <Input
              id="skill-search"
              value={search}
              onChange={(event) => setSearch(event.target.value)}
              placeholder="Name or trigger key"
            />
          </div>
          <label htmlFor="skill-show-retired" className="flex items-center gap-2 pb-2.5 text-sm">
            <input
              id="skill-show-retired"
              type="checkbox"
              checked={showRetired}
              onChange={(event) => setShowRetired(event.target.checked)}
              className="h-4 w-4"
            />
            Show retired skills
          </label>
        </div>

        {skills.isPending ? (
          <p className="text-sm text-muted-foreground">Loading skills…</p>
        ) : skills.isError ? (
          <MemoryErrorBanner error={skills.error} onRetry={() => void skills.refetch()} />
        ) : visible.length === 0 ? (
          <p className="text-sm text-muted-foreground">No skills found.</p>
        ) : (
          <Table>
            <TableHeader>
              <TableRow>
                <TableHead>ID</TableHead>
                <TableHead>Name</TableHead>
                <TableHead>Trigger keys</TableHead>
                <TableHead>Version</TableHead>
                <TableHead>Retired</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              {visible.map((skill) => (
                <TableRow
                  key={skill.id}
                  data-testid="skill-row"
                  data-retired={skill.retired || undefined}
                  className={cn(skill.retired && "opacity-60")}
                >
                  <TableCell>{skill.id}</TableCell>
                  <TableCell className="font-medium">{skill.name}</TableCell>
                  <TableCell>{skill.trigger_keys.join(", ")}</TableCell>
                  <TableCell>{skill.version}</TableCell>
                  <TableCell>
                    {skill.retired ? (
                      <Badge variant="outline">Retired skill</Badge>
                    ) : (
                      "No"
                    )}
                  </TableCell>
                </TableRow>
              ))}
            </TableBody>
          </Table>
        )}
      </CardContent>
    </Card>
  );
}
