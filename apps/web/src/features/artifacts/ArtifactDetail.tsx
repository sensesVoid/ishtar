import { useEffect, useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";

import { Preview } from "@/features/artifacts/Preview";
import { VersionList } from "@/features/artifacts/VersionList";
import {
  createArtifactLink,
  deleteArtifact,
  downloadArtifact,
  getArtifact,
  listArtifactLinks,
  restoreArtifact,
  updateArtifactMetadata,
} from "@/features/artifacts/api";
import {
  formatArtifactSize,
  type Artifact,
  type ArtifactLink,
} from "@/features/artifacts/types";

export interface ArtifactDetailProps {
  artifactId: string;
  /** Called after metadata saves, restore, or (with the artifact) restore-version. */
  onChanged?: (artifact: Artifact) => void;
  /** Called after a soft delete lands. */
  onDeleted?: (artifactId: string) => void;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Something went wrong.";
}

function shortId(id: string | null | undefined): string {
  if (!id) {
    return "—";
  }
  return `${id.slice(0, 8)}…`;
}

function LinkRow({ link }: { link: ArtifactLink }) {
  return (
    <li className="space-y-1 py-2">
      <div className="flex flex-wrap items-center gap-2">
        <Badge variant="secondary">{link.role}</Badge>
        <span className="text-sm font-medium">
          {link.agent_name ?? (link.agent_id ? `agent ${shortId(link.agent_id)}` : "no agent")}
        </span>
        {link.task_status ? (
          <span className="text-xs text-muted-foreground">task {link.task_status}</span>
        ) : null}
        {link.execution_attempt != null ? (
          <span className="text-xs text-muted-foreground">
            run attempt {link.execution_attempt}
            {link.execution_status ? ` · ${link.execution_status}` : ""}
          </span>
        ) : null}
      </div>
      <p className="text-xs text-muted-foreground">
        task <span title={link.task_id ?? undefined}>{shortId(link.task_id)}</span> ·
        execution <span title={link.execution_id ?? undefined}>{shortId(link.execution_id)}</span>{" "}
        · message <span title={link.message_id ?? undefined}>{shortId(link.message_id)}</span> ·{" "}
        {new Date(link.created_at).toLocaleString()}
      </p>
    </li>
  );
}

/**
 * Full artifact detail (AUT-04): metadata with editable description and
 * tags, provenance links (task/execution/message with agent + run),
 * version history with download/restore, preview, and soft
 * delete/restore.
 */
export function ArtifactDetail({ artifactId, onChanged, onDeleted }: ArtifactDetailProps) {
  const queryClient = useQueryClient();
  const [tagsText, setTagsText] = useState("");
  const [descriptionText, setDescriptionText] = useState("");
  const [previewVersion, setPreviewVersion] = useState<number | undefined>(undefined);
  const [linkTaskId, setLinkTaskId] = useState("");
  const [linkExecutionId, setLinkExecutionId] = useState("");
  const [linkMessageId, setLinkMessageId] = useState("");
  const [linkRole, setLinkRole] = useState("output");
  const [downloading, setDownloading] = useState(false);

  const artifact = useQuery({
    queryKey: ["artifact", artifactId],
    queryFn: () => getArtifact(artifactId),
  });
  const links = useQuery({
    queryKey: ["artifact-links", artifactId],
    queryFn: () => listArtifactLinks(artifactId),
  });

  useEffect(() => {
    if (artifact.data) {
      setTagsText(artifact.data.tags.join(", "));
      setDescriptionText(artifact.data.description ?? "");
    }
  }, [artifact.data]);

  function invalidateArtifact() {
    void queryClient.invalidateQueries({ queryKey: ["artifact", artifactId] });
    void queryClient.invalidateQueries({ queryKey: ["artifacts"] });
    void queryClient.invalidateQueries({ queryKey: ["artifacts-search"] });
  }

  const saveMetadata = useMutation({
    mutationFn: () =>
      updateArtifactMetadata(artifactId, {
        description: descriptionText.trim() === "" ? null : descriptionText,
        tags: tagsText
          .split(",")
          .map((tag) => tag.trim())
          .filter((tag) => tag !== ""),
      }),
    onSuccess: (updated) => {
      toast.success("Artifact updated");
      invalidateArtifact();
      onChanged?.(updated);
    },
    onError: (error: unknown) => toast.error(errorMessage(error)),
  });

  const softDelete = useMutation({
    mutationFn: () => deleteArtifact(artifactId),
    onSuccess: () => {
      toast.success("Artifact deleted (recoverable until purge)");
      invalidateArtifact();
      onDeleted?.(artifactId);
    },
    onError: (error: unknown) => toast.error(errorMessage(error)),
  });

  const restore = useMutation({
    mutationFn: () => restoreArtifact(artifactId),
    onSuccess: (restored) => {
      toast.success("Artifact restored");
      invalidateArtifact();
      onChanged?.(restored);
    },
    onError: (error: unknown) => toast.error(errorMessage(error)),
  });

  const createLink = useMutation({
    mutationFn: () =>
      createArtifactLink(artifactId, {
        task_id: linkTaskId.trim() || null,
        execution_id: linkExecutionId.trim() || null,
        message_id: linkMessageId.trim() || null,
        role: linkRole.trim() || "output",
      }),
    onSuccess: () => {
      toast.success("Provenance link added");
      void queryClient.invalidateQueries({ queryKey: ["artifact-links", artifactId] });
      setLinkTaskId("");
      setLinkExecutionId("");
      setLinkMessageId("");
    },
    onError: (error: unknown) => toast.error(errorMessage(error)),
  });

  if (artifact.isPending) {
    return <p className="text-sm text-muted-foreground">Loading artifact…</p>;
  }
  if (artifact.isError || !artifact.data) {
    return (
      <div className="space-y-2">
        <p className="text-sm text-destructive" role="alert">
          Could not load artifact. {errorMessage(artifact.error)}
        </p>
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={restore.isPending}
          onClick={() => restore.mutate()}
        >
          Restore artifact
        </Button>
      </div>
    );
  }

  const current = artifact.data;
  const isDeleted = current.deleted_at != null;

  async function handleDownload() {
    setDownloading(true);
    try {
      await downloadArtifact(current);
    } catch (downloadError) {
      toast.error(errorMessage(downloadError));
    } finally {
      setDownloading(false);
    }
  }

  return (
    <div className="space-y-5">
      <div className="flex flex-wrap items-start justify-between gap-2">
        <div className="min-w-0">
          <h2 className="truncate text-lg font-semibold">{current.name}</h2>
          <p className="text-xs text-muted-foreground">
            {current.mime} · {formatArtifactSize(current.size)} · created by{" "}
            {current.created_by}
            {current.project_id ? ` · project ${shortId(current.project_id)}` : " · unfiled"}
          </p>
        </div>
        <Badge variant="secondary">v{current.current_version}</Badge>
      </div>

      <div className="flex flex-wrap gap-2">
        <Button
          type="button"
          variant="outline"
          size="sm"
          disabled={downloading}
          onClick={() => void handleDownload()}
        >
          {downloading ? "Downloading…" : "Download current version"}
        </Button>
        {isDeleted ? (
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={restore.isPending}
            onClick={() => restore.mutate()}
          >
            Restore
          </Button>
        ) : (
          <Button
            type="button"
            variant="destructive"
            size="sm"
            disabled={softDelete.isPending}
            onClick={() => softDelete.mutate()}
          >
            Delete artifact
          </Button>
        )}
      </div>

      <form
        className="space-y-3"
        onSubmit={(event) => {
          event.preventDefault();
          saveMetadata.mutate();
        }}
      >
        <div className="space-y-1">
          <Label htmlFor={`artifact-description-${artifactId}`}>Description</Label>
          <Textarea
            id={`artifact-description-${artifactId}`}
            value={descriptionText}
            onChange={(event) => setDescriptionText(event.target.value)}
            rows={3}
          />
        </div>
        <div className="space-y-1">
          <Label htmlFor={`artifact-tags-${artifactId}`}>Tags (comma-separated, max 20)</Label>
          <Input
            id={`artifact-tags-${artifactId}`}
            value={tagsText}
            onChange={(event) => setTagsText(event.target.value)}
            placeholder="alpha, summary"
          />
          <div className="flex flex-wrap gap-1 pt-1">
            {current.tags.map((tag) => (
              <Badge key={tag} variant="outline">
                {tag}
              </Badge>
            ))}
          </div>
        </div>
        <Button type="submit" size="sm" disabled={saveMetadata.isPending}>
          {saveMetadata.isPending ? "Saving…" : "Save metadata"}
        </Button>
      </form>

      <section aria-label="Provenance" className="space-y-2">
        <h3 className="text-sm font-semibold">Provenance</h3>
        {links.isPending ? (
          <p className="text-sm text-muted-foreground">Loading provenance…</p>
        ) : links.isError ? (
          <p className="text-sm text-destructive" role="alert">
            Could not load provenance. {errorMessage(links.error)}
          </p>
        ) : links.data.items.length === 0 ? (
          <p className="text-sm text-muted-foreground">
            No task, execution, or message links yet.
          </p>
        ) : (
          <ul className="divide-y">
            {links.data.items.map((link, index) => (
              <LinkRow
                key={`${link.created_at}-${link.task_id ?? ""}-${link.execution_id ?? ""}-${index}`}
                link={link}
              />
            ))}
          </ul>
        )}
        <form
          className="grid grid-cols-2 gap-2"
          onSubmit={(event) => {
            event.preventDefault();
            createLink.mutate();
          }}
        >
          <div className="space-y-1">
            <Label htmlFor={`link-task-${artifactId}`}>Task ID</Label>
            <Input
              id={`link-task-${artifactId}`}
              value={linkTaskId}
              onChange={(event) => setLinkTaskId(event.target.value)}
              placeholder="task uuid"
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor={`link-execution-${artifactId}`}>Execution ID</Label>
            <Input
              id={`link-execution-${artifactId}`}
              value={linkExecutionId}
              onChange={(event) => setLinkExecutionId(event.target.value)}
              placeholder="execution uuid"
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor={`link-message-${artifactId}`}>Message ID</Label>
            <Input
              id={`link-message-${artifactId}`}
              value={linkMessageId}
              onChange={(event) => setLinkMessageId(event.target.value)}
              placeholder="message uuid"
            />
          </div>
          <div className="space-y-1">
            <Label htmlFor={`link-role-${artifactId}`}>Role</Label>
            <Input
              id={`link-role-${artifactId}`}
              value={linkRole}
              onChange={(event) => setLinkRole(event.target.value)}
            />
          </div>
          <div className="col-span-2">
            <Button type="submit" variant="outline" size="sm" disabled={createLink.isPending}>
              Add provenance link
            </Button>
          </div>
        </form>
      </section>

      <section aria-label="Versions" className="space-y-2">
        <h3 className="text-sm font-semibold">Versions</h3>
        <VersionList
          artifact={current}
          onVersionPreview={(version) => setPreviewVersion(version)}
          onRestored={(restored) => {
            setPreviewVersion(undefined);
            onChanged?.(restored);
          }}
        />
      </section>

      <Preview artifact={current} version={previewVersion} />
    </div>
  );
}
