import { useState } from "react";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";

import { downloadArtifact } from "@/features/artifacts/api";
import { ArtifactPreview } from "@/features/artifacts/ArtifactPreview";
import { UploadButton } from "@/features/artifacts/UploadButton";
import {
  formatArtifactSize,
  isPreviewableMime,
  type Artifact,
} from "@/features/artifacts/types";

export interface ArtifactListProps {
  artifacts: Artifact[];
  /** Project whose artifacts these are; enables the upload control. */
  projectId?: string | null;
  /** Show the upload control (hidden for archived projects). */
  showUpload?: boolean;
  loading?: boolean;
  error?: unknown;
  onRetry?: () => void;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Could not load artifacts.";
}

/**
 * Artifact list (COR-06): metadata rows with preview (allowlisted types
 * only) and authenticated download actions, plus upload when requested.
 */
export function ArtifactList({
  artifacts,
  projectId,
  showUpload = false,
  loading = false,
  error,
  onRetry,
}: ArtifactListProps) {
  const [previewId, setPreviewId] = useState<string | null>(null);
  const [downloadingId, setDownloadingId] = useState<string | null>(null);

  async function handleDownload(artifact: Artifact) {
    setDownloadingId(artifact.id);
    try {
      await downloadArtifact(artifact);
    } catch (downloadError) {
      toast.error(errorMessage(downloadError));
    } finally {
      setDownloadingId(null);
    }
  }

  return (
    <div className="space-y-3">
      {showUpload ? (
        <div className="flex justify-end">
          <UploadButton projectId={projectId} />
        </div>
      ) : null}

      {loading ? (
        <p className="text-sm text-muted-foreground">Loading artifacts…</p>
      ) : error ? (
        <div className="space-y-2">
          <p className="text-sm text-destructive" role="alert">
            {errorMessage(error)}
          </p>
          {onRetry ? (
            <Button type="button" variant="outline" size="sm" onClick={onRetry}>
              Retry
            </Button>
          ) : null}
        </div>
      ) : artifacts.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          No artifacts yet. Uploaded files will appear here.
        </p>
      ) : (
        <ul className="divide-y">
          {artifacts.map((artifact) => {
            const previewable = isPreviewableMime(artifact.mime);
            const isPreviewOpen = previewId === artifact.id;
            return (
              <li key={artifact.id} className="space-y-2 py-3">
                <div className="flex flex-wrap items-center justify-between gap-2">
                  <div className="min-w-0">
                    <p className="truncate font-medium">{artifact.name}</p>
                    <p className="text-xs text-muted-foreground">
                      {artifact.mime} · {formatArtifactSize(artifact.size)} ·{" "}
                      <span title={artifact.sha256}>
                        sha256 {artifact.sha256.slice(0, 8)}…
                      </span>
                    </p>
                  </div>
                  <div className="flex items-center gap-2">
                    <Badge variant="secondary">v{artifact.current_version}</Badge>
                    {previewable ? (
                      <Button
                        type="button"
                        variant="outline"
                        size="sm"
                        aria-label={`Preview ${artifact.name}`}
                        aria-expanded={isPreviewOpen}
                        onClick={() =>
                          setPreviewId(isPreviewOpen ? null : artifact.id)
                        }
                      >
                        {isPreviewOpen ? "Hide preview" : "Preview"}
                      </Button>
                    ) : (
                      <span className="text-xs text-muted-foreground">
                        No preview
                      </span>
                    )}
                    <Button
                      type="button"
                      variant="outline"
                      size="sm"
                      disabled={downloadingId === artifact.id}
                      onClick={() => void handleDownload(artifact)}
                    >
                      {downloadingId === artifact.id
                        ? "Downloading…"
                        : "Download"}
                    </Button>
                  </div>
                </div>
                {isPreviewOpen ? <ArtifactPreview artifact={artifact} /> : null}
              </li>
            );
          })}
        </ul>
      )}
    </div>
  );
}
