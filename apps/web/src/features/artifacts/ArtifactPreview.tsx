import { useEffect, useState } from "react";

import { fetchArtifactBlob } from "@/features/artifacts/api";
import {
  isPreviewableMime,
  type Artifact,
} from "@/features/artifacts/types";

export interface ArtifactPreviewProps {
  artifact: Artifact;
  /** Specific version to preview; defaults to the artifact's current one. */
  version?: number;
}

type PreviewState =
  | { status: "loading" }
  | { status: "error"; message: string }
  | { status: "text"; text: string }
  | { status: "url"; url: string };

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Could not load preview";
}

/** Read a blob as text, with a FileReader fallback for older DOM Blobs. */
async function readBlobText(blob: Blob): Promise<string> {
  if (typeof blob.arrayBuffer === "function") {
    return new TextDecoder().decode(await blob.arrayBuffer());
  }
  return new Promise<string>((resolve, reject) => {
    const reader = new FileReader();
    reader.onload = () => resolve(String(reader.result ?? ""));
    reader.onerror = () => reject(reader.error ?? new Error("Could not read preview"));
    reader.readAsText(blob);
  });
}

/**
 * Inline artifact preview (COR-06): text/JSON renders as text, images and
 * PDFs use an authenticated object URL. Types outside the allowlist (HTML,
 * scripts, executables) never reach the network — they are download-only.
 */
export function ArtifactPreview({ artifact, version }: ArtifactPreviewProps) {
  const [state, setState] = useState<PreviewState>({ status: "loading" });

  const previewable = isPreviewableMime(artifact.mime);
  const mime = artifact.mime.split(";")[0].trim().toLowerCase();
  const isText =
    mime.startsWith("text/") || mime === "application/json";

  useEffect(() => {
    if (!previewable) {
      return;
    }
    let cancelled = false;
    let objectUrl: string | null = null;
    setState({ status: "loading" });

    fetchArtifactBlob(artifact.id, "preview", version)
      .then(async (blob) => {
        if (cancelled) {
          return;
        }
        if (isText) {
          const text = await readBlobText(blob);
          if (!cancelled) {
            setState({ status: "text", text });
          }
          return;
        }
        objectUrl = URL.createObjectURL(blob);
        if (!cancelled) {
          setState({ status: "url", url: objectUrl });
        }
      })
      .catch((error: unknown) => {
        if (!cancelled) {
          setState({ status: "error", message: errorMessage(error) });
        }
      });

    return () => {
      cancelled = true;
      if (objectUrl != null) {
        URL.revokeObjectURL(objectUrl);
      }
    };
    // Re-fetch when the artifact or requested version changes.
  }, [artifact.id, artifact.mime, isText, previewable, version]);

  if (!previewable) {
    return (
      <p className="text-sm text-muted-foreground">
        Preview is not available for this file type. Download it to view the
        contents.
      </p>
    );
  }

  if (state.status === "error") {
    return (
      <p className="text-sm text-destructive" role="alert">
        Could not load preview. {state.message}
      </p>
    );
  }

  if (state.status === "loading") {
    return <p className="text-sm text-muted-foreground">Loading preview…</p>;
  }

  if (state.status === "text") {
    return (
      <pre className="max-h-96 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 text-xs">
        {state.text}
      </pre>
    );
  }

  if (mime === "application/pdf") {
    return (
      <iframe
        title={`Preview of ${artifact.name}`}
        src={state.url}
        className="h-96 w-full rounded-md border"
      />
    );
  }

  return (
    <img
      src={state.url}
      alt={`Preview of ${artifact.name}`}
      className="max-h-96 rounded-md border object-contain"
    />
  );
}
