import { useEffect, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";
import { z } from "zod";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { ApiError, apiFetch } from "@/lib/api";

/**
 * Version history for one configuration entity (EXT-02): lists
 * snapshots newest-first, compares two versions (summary paths and
 * patch operations only — patch *values* and snapshot bodies are
 * never rendered), and rolls back by appending a new version.
 *
 * There is no standalone settings page yet, so this component is
 * not mounted anywhere; it is ready to drop into a settings or
 * detail view for agents/workflows/schedules/projects/settings.
 */

const configVersionSchema = z.object({
  id: z.string(),
  entity_type: z.string(),
  entity_id: z.string(),
  version: z.number().int(),
  snapshot: z.unknown(),
  actor: z.string(),
  created_at: z.string(),
});
type ConfigVersion = z.infer<typeof configVersionSchema>;

const configVersionListSchema = z.object({
  items: z.array(configVersionSchema),
  next_cursor: z.string().nullable().optional(),
});

// Patch entries keep only `op`/`path`: values are stripped by the
// schema and never reach the render tree.
const configDiffSchema = z.object({
  patch: z.array(z.object({ op: z.string(), path: z.string() })),
  summary: z.array(z.string()).default([]),
  from_version: z.number().int(),
  to_version: z.number().int(),
});
type ConfigDiff = z.infer<typeof configDiffSchema>;

const rollbackResultSchema = z.object({ version: z.number().int() }).passthrough();

export interface VersionHistoryProps {
  entityType: string;
  entityId: string;
}

function errorMessage(error: unknown, fallback: string): string {
  if (error instanceof ApiError) return error.message;
  return error instanceof Error ? error.message : fallback;
}

/** `GET /config/{entity_type}/{id}/versions` — newest first. */
function listVersions(entityType: string, entityId: string) {
  return apiFetch(
    `/config/${entityType}/${entityId}/versions`,
    configVersionListSchema,
  );
}

/** `GET /config/{entity_type}/{id}/diff?from=&to=` */
function diffVersions(entityType: string, entityId: string, from: number, to: number) {
  return apiFetch(
    `/config/${entityType}/${entityId}/diff?from=${from}&to=${to}`,
    configDiffSchema,
  );
}

/** `POST /config/{entity_type}/{id}/rollback` — appends a new version. */
function rollback(entityType: string, entityId: string, version: number, expectedVersion: number) {
  return apiFetch(`/config/${entityType}/${entityId}/rollback`, rollbackResultSchema, {
    method: "POST",
    body: JSON.stringify({ version, expected_version: expectedVersion }),
  });
}

export function VersionHistory({ entityType, entityId }: VersionHistoryProps) {
  const queryClient = useQueryClient();
  const queryKey = ["config-versions", entityType, entityId] as const;
  const versionsQuery = useQuery({
    queryKey,
    queryFn: () => listVersions(entityType, entityId),
  });
  const items: ConfigVersion[] = versionsQuery.data?.items ?? [];
  const latest = items[0];

  const [fromVersion, setFromVersion] = useState<number | null>(null);
  const [toVersion, setToVersion] = useState<number | null>(null);
  const [diff, setDiff] = useState<ConfigDiff | null>(null);

  // Default the comparison to oldest -> newest once history loads.
  useEffect(() => {
    if (items.length === 0) return;
    setFromVersion((prev) => prev ?? items[items.length - 1].version);
    setToVersion((prev) => prev ?? items[0].version);
  }, [items]);

  const diffMutation = useMutation({
    mutationFn: () => {
      if (fromVersion == null || toVersion == null) {
        throw new Error("Select two versions to compare.");
      }
      return diffVersions(entityType, entityId, fromVersion, toVersion);
    },
    onSuccess: (result) => setDiff(result),
    onError: (error) => toast.error(errorMessage(error, "Failed to compare versions.")),
  });

  const rollbackMutation = useMutation({
    mutationFn: (target: number) => {
      if (latest == null) throw new Error("No versions to roll back from.");
      return rollback(entityType, entityId, target, latest.version);
    },
    onSuccess: (result) => {
      toast.success(`Rolled back — new version v${result.version}.`);
      setDiff(null);
      void queryClient.invalidateQueries({ queryKey });
    },
    onError: (error) => toast.error(errorMessage(error, "Rollback failed.")),
  });

  return (
    <section className="space-y-3" aria-label="Version history">
      <div className="flex items-center gap-2">
        <h3 className="text-sm font-medium">Version history</h3>
        {latest ? <Badge variant="outline">current v{latest.version}</Badge> : null}
      </div>

      {versionsQuery.isPending ? (
        <p className="text-sm text-muted-foreground">Loading versions…</p>
      ) : versionsQuery.isError ? (
        <p className="text-sm text-destructive" role="alert">
          {errorMessage(versionsQuery.error, "Failed to load version history.")}
        </p>
      ) : items.length === 0 ? (
        <p className="text-sm text-muted-foreground">No versions recorded yet.</p>
      ) : (
        <>
          <ul className="space-y-1 text-sm">
            {items.map((item) => (
              <li key={item.id} className="flex flex-wrap items-center gap-2">
                <span className="font-medium">v{item.version}</span>
                <span className="text-muted-foreground">
                  {item.actor} · {item.created_at}
                </span>
                {latest && item.version !== latest.version ? (
                  <Button
                    type="button"
                    variant="outline"
                    size="sm"
                    disabled={rollbackMutation.isPending}
                    onClick={() => rollbackMutation.mutate(item.version)}
                  >
                    Roll back to v{item.version}
                  </Button>
                ) : null}
              </li>
            ))}
          </ul>

          <div className="flex flex-wrap items-end gap-2">
            <label className="space-y-1 text-xs text-muted-foreground" htmlFor="vh-from">
              From version
              <select
                id="vh-from"
                className="block rounded border bg-background px-2 py-1 text-sm"
                value={fromVersion ?? ""}
                onChange={(event) => setFromVersion(Number(event.target.value))}
              >
                {items.map((item) => (
                  <option key={item.id} value={item.version}>
                    v{item.version}
                  </option>
                ))}
              </select>
            </label>
            <label className="space-y-1 text-xs text-muted-foreground" htmlFor="vh-to">
              To version
              <select
                id="vh-to"
                className="block rounded border bg-background px-2 py-1 text-sm"
                value={toVersion ?? ""}
                onChange={(event) => setToVersion(Number(event.target.value))}
              >
                {items.map((item) => (
                  <option key={item.id} value={item.version}>
                    v{item.version}
                  </option>
                ))}
              </select>
            </label>
            <Button
              type="button"
              size="sm"
              disabled={diffMutation.isPending || fromVersion == null || toVersion == null}
              onClick={() => diffMutation.mutate()}
            >
              Compare versions
            </Button>
          </div>

          {diff ? (
            <div className="space-y-1 text-sm">
              <p className="text-muted-foreground">
                v{diff.from_version} → v{diff.to_version}: {diff.patch.length} change(s)
              </p>
              <ul className="list-inside list-disc">
                {diff.summary.map((line, index) => (
                  <li key={index}>{line}</li>
                ))}
              </ul>
              <ul className="space-y-0.5 text-xs text-muted-foreground">
                {diff.patch.map((op, index) => (
                  <li key={index}>
                    {op.op} {op.path}
                  </li>
                ))}
              </ul>
            </div>
          ) : null}
        </>
      )}
    </section>
  );
}
