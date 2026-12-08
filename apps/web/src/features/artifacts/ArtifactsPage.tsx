import { useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";

import { ArtifactDetail } from "@/features/artifacts/ArtifactDetail";
import { Preview } from "@/features/artifacts/Preview";
import { UploadButton } from "@/features/artifacts/UploadButton";
import { downloadArtifact, searchArtifacts } from "@/features/artifacts/api";
import {
  formatArtifactSize,
  isPreviewableMime,
  type Artifact,
} from "@/features/artifacts/types";

const MIME_FILTERS = [
  "",
  "text/markdown",
  "text/plain",
  "text/csv",
  "application/json",
  "image/png",
  "image/jpeg",
  "application/pdf",
] as const;

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Could not load artifacts.";
}

/**
 * Artifact manager page (AUT-04): searchable/filterable grid or list,
 * a preview drawer, and a detail pane with versions, provenance, tags,
 * download, and delete/restore.
 */
export function ArtifactsPage() {
  const [query, setQuery] = useState("");
  const [tag, setTag] = useState("");
  const [mime, setMime] = useState("");
  const [projectId, setProjectId] = useState("");
  const [from, setFrom] = useState("");
  const [to, setTo] = useState("");
  const [view, setView] = useState<"grid" | "list">("grid");
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [previewArtifact, setPreviewArtifact] = useState<Artifact | null>(null);
  const [downloadingId, setDownloadingId] = useState<string | null>(null);

  const params = useMemo(
    () => ({
      q: query.trim() || undefined,
      tag: tag.trim() || undefined,
      mime: mime || undefined,
      project_id: projectId.trim() || undefined,
      from: from ? new Date(from).toISOString() : undefined,
      to: to ? new Date(to).toISOString() : undefined,
    }),
    [from, mime, projectId, query, tag, to],
  );

  const artifacts = useQuery({
    queryKey: ["artifacts-search", params],
    queryFn: () => searchArtifacts(params),
  });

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

  const items = artifacts.data?.items ?? [];

  function renderActions(artifact: Artifact) {
    return (
      <div className="flex flex-wrap items-center gap-2">
        <Button
          type="button"
          variant="outline"
          size="sm"
          aria-label={`Preview ${artifact.name}`}
          onClick={() => setPreviewArtifact(artifact)}
        >
          Preview
        </Button>
        <Button
          type="button"
          variant="ghost"
          size="sm"
          aria-label={`Details ${artifact.name}`}
          aria-expanded={selectedId === artifact.id}
          onClick={() => setSelectedId(selectedId === artifact.id ? null : artifact.id)}
        >
          Details
        </Button>
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={downloadingId === artifact.id}
          onClick={() => void handleDownload(artifact)}
        >
          {downloadingId === artifact.id ? "Downloading…" : "Download"}
        </Button>
      </div>
    );
  }

  function renderTags(artifact: Artifact) {
    if (artifact.tags.length === 0) {
      return null;
    }
    return (
      <div className="flex flex-wrap gap-1">
        {artifact.tags.map((artifactTag) => (
          <Badge key={artifactTag} variant="outline">
            {artifactTag}
          </Badge>
        ))}
      </div>
    );
  }

  return (
    <div className="mx-auto max-w-6xl space-y-4">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h1 className="text-2xl font-semibold">Artifacts</h1>
        <UploadButton />
      </div>

      <form
        className="grid grid-cols-2 gap-3 md:grid-cols-4"
        onSubmit={(event) => event.preventDefault()}
      >
        <div className="space-y-1">
          <Label htmlFor="artifact-search-q">Search</Label>
          <Input
            id="artifact-search-q"
            value={query}
            onChange={(event) => setQuery(event.target.value)}
            placeholder="name or description…"
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor="artifact-search-tag">Tag</Label>
          <Input
            id="artifact-search-tag"
            value={tag}
            onChange={(event) => setTag(event.target.value)}
            placeholder="alpha"
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor="artifact-search-mime">MIME type</Label>
          <select
            id="artifact-search-mime"
            value={mime}
            onChange={(event) => setMime(event.target.value)}
            className="h-9 w-full rounded-md border bg-background px-2 text-sm"
          >
            {MIME_FILTERS.map((value) => (
              <option key={value} value={value}>
                {value === "" ? "Any type" : value}
              </option>
            ))}
          </select>
        </div>
        <div className="space-y-1">
          <Label htmlFor="artifact-search-project">Project ID</Label>
          <Input
            id="artifact-search-project"
            value={projectId}
            onChange={(event) => setProjectId(event.target.value)}
            placeholder="optional project uuid"
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor="artifact-search-from">Created from</Label>
          <Input
            id="artifact-search-from"
            type="datetime-local"
            value={from}
            onChange={(event) => setFrom(event.target.value)}
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor="artifact-search-to">Created to</Label>
          <Input
            id="artifact-search-to"
            type="datetime-local"
            value={to}
            onChange={(event) => setTo(event.target.value)}
          />
        </div>
        <div className="flex items-end gap-2">
          <Button
            type="button"
            variant={view === "grid" ? "default" : "outline"}
            size="sm"
            aria-pressed={view === "grid"}
            onClick={() => setView("grid")}
          >
            Grid
          </Button>
          <Button
            type="button"
            variant={view === "list" ? "default" : "outline"}
            size="sm"
            aria-pressed={view === "list"}
            onClick={() => setView("list")}
          >
            List
          </Button>
        </div>
      </form>

      {artifacts.isPending ? (
        <p className="text-sm text-muted-foreground">Loading artifacts…</p>
      ) : artifacts.isError ? (
        <div className="space-y-2">
          <p className="text-sm text-destructive" role="alert">
            {errorMessage(artifacts.error)}
          </p>
          <Button
            type="button"
            variant="outline"
            size="sm"
            onClick={() => void artifacts.refetch()}
          >
            Retry
          </Button>
        </div>
      ) : items.length === 0 ? (
        <p className="text-sm text-muted-foreground">
          No artifacts match. Uploaded files will appear here.
        </p>
      ) : view === "grid" ? (
        <div className="grid gap-3 sm:grid-cols-2 lg:grid-cols-3">
          {items.map((artifact) => (
            <article key={artifact.id} className="space-y-2 rounded-md border p-3">
              <div className="flex items-start justify-between gap-2">
                <p className="min-w-0 truncate font-medium">{artifact.name}</p>
                <Badge variant="secondary">v{artifact.current_version}</Badge>
              </div>
              <p className="text-xs text-muted-foreground">
                {artifact.mime} · {formatArtifactSize(artifact.size)}
                {isPreviewableMime(artifact.mime) ? "" : " · download only"}
              </p>
              {artifact.description ? (
                <p className="line-clamp-2 text-sm text-muted-foreground">
                  {artifact.description}
                </p>
              ) : null}
              {renderTags(artifact)}
              {renderActions(artifact)}
            </article>
          ))}
        </div>
      ) : (
        <ul className="divide-y rounded-md border px-3">
          {items.map((artifact) => (
            <li key={artifact.id} className="space-y-2 py-3">
              <div className="flex flex-wrap items-center justify-between gap-2">
                <div className="min-w-0">
                  <p className="truncate font-medium">{artifact.name}</p>
                  <p className="text-xs text-muted-foreground">
                    {artifact.mime} · {formatArtifactSize(artifact.size)} · v
                    {artifact.current_version}
                  </p>
                </div>
                {renderActions(artifact)}
              </div>
              {renderTags(artifact)}
            </li>
          ))}
        </ul>
      )}

      {previewArtifact ? (
        <Preview
          artifact={previewArtifact}
          onClose={() => setPreviewArtifact(null)}
        />
      ) : null}

      {selectedId ? (
        <section aria-label="Artifact detail" className="rounded-md border p-4">
          <ArtifactDetail
            artifactId={selectedId}
            onChanged={(updated) => {
              if (previewArtifact?.id === updated.id) {
                setPreviewArtifact(updated);
              }
            }}
            onDeleted={(deletedId) => {
              setSelectedId(null);
              if (previewArtifact?.id === deletedId) {
                setPreviewArtifact(null);
              }
            }}
          />
        </section>
      ) : null}
    </div>
  );
}
