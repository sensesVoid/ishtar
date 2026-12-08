import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";

import {
  downloadArtifact,
  listArtifactVersions,
  restoreArtifactVersion,
} from "@/features/artifacts/api";
import {
  formatArtifactSize,
  type Artifact,
} from "@/features/artifacts/types";

export interface VersionListProps {
  artifact: Artifact;
  /** Preview the chosen version in the surrounding preview drawer. */
  onVersionPreview?: (version: number) => void;
  /** Called with the artifact after a restore creates a new version. */
  onRestored?: (artifact: Artifact) => void;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Could not load versions.";
}

/**
 * Immutable version history (AUT-04): download any specific version, or
 * restore an old one — restore appends a new version, never mutates
 * history.
 */
export function VersionList({ artifact, onVersionPreview, onRestored }: VersionListProps) {
  const queryClient = useQueryClient();
  const [busyVersion, setBusyVersion] = useState<number | null>(null);

  const versions = useQuery({
    queryKey: ["artifact-versions", artifact.id],
    queryFn: () => listArtifactVersions(artifact.id),
  });

  const restore = useMutation({
    mutationFn: (version: number) => restoreArtifactVersion(artifact.id, version),
    onSuccess: (restored) => {
      toast.success(
        `Restored v${restored.current_version} as the new current version`,
      );
      void queryClient.invalidateQueries({ queryKey: ["artifact-versions", artifact.id] });
      void queryClient.invalidateQueries({ queryKey: ["artifact", artifact.id] });
      void queryClient.invalidateQueries({ queryKey: ["artifacts"] });
      onRestored?.(restored);
    },
    onError: (error: unknown) => {
      toast.error(errorMessage(error));
    },
  });

  async function handleDownload(version: number) {
    setBusyVersion(version);
    try {
      await downloadArtifact(artifact, version);
    } catch (downloadError) {
      toast.error(errorMessage(downloadError));
    } finally {
      setBusyVersion(null);
    }
  }

  if (versions.isPending) {
    return <p className="text-sm text-muted-foreground">Loading versions…</p>;
  }
  if (versions.isError) {
    return (
      <p className="text-sm text-destructive" role="alert">
        Could not load versions. {errorMessage(versions.error)}
      </p>
    );
  }

  return (
    <ul className="divide-y">
      {versions.data.items.map((version) => {
        const isCurrent = version.version === artifact.current_version;
        return (
          <li
            key={version.id}
            className="flex flex-wrap items-center justify-between gap-2 py-2"
          >
            <div className="flex items-center gap-2">
              <span className="font-medium">v{version.version}</span>
              {isCurrent ? <Badge variant="secondary">current</Badge> : null}
              <span className="text-xs text-muted-foreground">
                {formatArtifactSize(version.size)} ·{" "}
                <span title={version.sha256}>sha256 {version.sha256.slice(0, 8)}…</span> ·{" "}
                {new Date(version.created_at).toLocaleString()}
              </span>
            </div>
            <div className="flex items-center gap-2">
              {onVersionPreview ? (
                <Button
                  type="button"
                  variant="outline"
                  size="sm"
                  aria-label={`Preview version ${version.version}`}
                  onClick={() => onVersionPreview(version.version)}
                >
                  Preview
                </Button>
              ) : null}
              <Button
                type="button"
                variant="outline"
                size="sm"
                disabled={busyVersion === version.version}
                onClick={() => void handleDownload(version.version)}
              >
                {busyVersion === version.version ? "Downloading…" : "Download"}
              </Button>
              <Button
                type="button"
                variant="outline"
                size="sm"
                aria-label={`Restore version ${version.version}`}
                disabled={isCurrent || restore.isPending}
                title={
                  isCurrent
                    ? "This is already the current version"
                    : "Restore as a new version"
                }
                onClick={() => restore.mutate(version.version)}
              >
                Restore
              </Button>
            </div>
          </li>
        );
      })}
    </ul>
  );
}
