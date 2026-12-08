import { useEffect, useMemo, useState } from "react";
import { useQuery } from "@tanstack/react-query";
import hljs from "highlight.js";
import "highlight.js/styles/github.css";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";

import { MarkdownText } from "@/features/chat/MessageBubble";
import {
  downloadArtifact,
  fetchArtifactBlob,
  fetchPreviewData,
} from "@/features/artifacts/api";
import {
  formatArtifactSize,
  type Artifact,
  type PreviewData,
} from "@/features/artifacts/types";

export interface PreviewProps {
  artifact: Artifact;
  /** Specific version to preview; defaults to the current version. */
  version?: number;
  onClose?: () => void;
}

function errorMessage(error: unknown): string {
  return error instanceof Error ? error.message : "Could not load preview.";
}

function escapeHtml(text: string): string {
  return text
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

/** Collapsible JSON tree (objects/arrays expand via <details>). */
export function JsonTree({ value, label }: { value: unknown; label?: string }) {
  if (Array.isArray(value)) {
    return (
      <details className="ml-3 font-mono text-xs">
        <summary className="cursor-pointer py-0.5">
          {label ? `${label}: ` : ""}array[{value.length}]
        </summary>
        {value.map((item, index) => (
          <JsonTree key={index} value={item} label={String(index)} />
        ))}
      </details>
    );
  }
  if (value !== null && typeof value === "object") {
    const entries = Object.entries(value as Record<string, unknown>);
    return (
      <details className="ml-3 font-mono text-xs">
        <summary className="cursor-pointer py-0.5">
          {label ? `${label}: ` : ""}object&#123;{entries.length}&#125;
        </summary>
        {entries.map(([key, entry]) => (
          <JsonTree key={key} value={entry} label={key} />
        ))}
      </details>
    );
  }
  const rendered =
    typeof value === "string" ? JSON.stringify(value) : String(value ?? "null");
  return (
    <div className="ml-3 font-mono text-xs">
      {label ? <span className="font-semibold">{label}: </span> : null}
      <span className="break-all">{rendered}</span>
    </div>
  );
}

/** Native image/PDF rendering from an authenticated blob URL. */
function NativePreview({ artifact, version }: { artifact: Artifact; version?: number }) {
  const [url, setUrl] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const isPdf = artifact.mime.split(";")[0].trim().toLowerCase() === "application/pdf";

  useEffect(() => {
    let cancelled = false;
    let objectUrl: string | null = null;
    fetchArtifactBlob(artifact.id, "preview", version)
      .then((blob) => {
        if (cancelled) {
          return;
        }
        objectUrl = URL.createObjectURL(blob);
        setUrl(objectUrl);
      })
      .catch((fetchError: unknown) => {
        if (!cancelled) {
          setError(errorMessage(fetchError));
        }
      });
    return () => {
      cancelled = true;
      if (objectUrl) {
        URL.revokeObjectURL(objectUrl);
      }
    };
  }, [artifact.id, version]);

  if (error) {
    return (
      <p className="text-sm text-destructive" role="alert">
        Could not load preview. {error}
      </p>
    );
  }
  if (!url) {
    return <p className="text-sm text-muted-foreground">Loading preview…</p>;
  }
  if (isPdf) {
    return (
      <iframe
        title={`Preview of ${artifact.name}`}
        src={url}
        className="h-96 w-full rounded-md border"
      />
    );
  }
  return (
    <img
      src={url}
      alt={`Preview of ${artifact.name}`}
      className="max-h-96 rounded-md border object-contain"
    />
  );
}

function TablePreview({ preview }: { preview: PreviewData }) {
  return (
    <div className="space-y-2">
      <div className="max-h-96 overflow-auto rounded-md border">
        <table className="w-full border-collapse text-xs">
          {preview.headers.length > 0 ? (
            <thead>
              <tr>
                {preview.headers.map((header, index) => (
                  <th
                    key={index}
                    className="border-b bg-muted px-2 py-1 text-left font-semibold"
                  >
                    {header}
                  </th>
                ))}
              </tr>
            </thead>
          ) : null}
          <tbody>
            {preview.rows.map((row, rowIndex) => (
              <tr key={rowIndex}>
                {row.map((cell, cellIndex) => (
                  <td key={cellIndex} className="border-b px-2 py-1 align-top">
                    {cell}
                  </td>
                ))}
              </tr>
            ))}
          </tbody>
        </table>
      </div>
      <p className="text-xs text-muted-foreground">
        Showing {preview.rows.length} of {preview.total_rows ?? preview.rows.length} rows
        (capped at 100 rows, 20 columns).
        {preview.truncated ? " Preview truncated by the cap." : ""}
      </p>
    </div>
  );
}

function CodePreview({ preview }: { preview: PreviewData }) {
  const text = preview.text ?? "";
  const html = useMemo(() => {
    const language = preview.language ?? "";
    if (language && hljs.getLanguage(language)) {
      try {
        return hljs.highlight(text, { language }).value;
      } catch {
        return escapeHtml(text);
      }
    }
    return escapeHtml(text);
  }, [preview.language, text]);
  return (
    <pre className="max-h-96 overflow-auto rounded-md border bg-muted/40 p-3 font-mono text-xs">
      <code dangerouslySetInnerHTML={{ __html: html }} />
    </pre>
  );
}

/**
 * Artifact preview drawer (AUT-04): format-specific renderers fed by the
 * server's capped `preview-data` payload — Markdown, highlighted code,
 * CSV/TSV tables, collapsible JSON, native image/PDF, and metadata +
 * download for everything else.
 */
export function Preview({ artifact, version, onClose }: PreviewProps) {
  const preview = useQuery({
    queryKey: ["artifact-preview-data", artifact.id, version ?? "current"],
    queryFn: () => fetchPreviewData(artifact.id, version),
  });
  const [downloading, setDownloading] = useState(false);

  async function handleDownload() {
    setDownloading(true);
    try {
      await downloadArtifact(artifact, version);
    } catch (downloadError) {
      toast.error(errorMessage(downloadError));
    } finally {
      setDownloading(false);
    }
  }

  const data = preview.data;

  return (
    <section aria-label="Artifact preview" className="space-y-3 rounded-md border p-3">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <div className="flex min-w-0 items-center gap-2">
          <h3 className="truncate text-sm font-semibold">{artifact.name}</h3>
          {data ? <Badge variant="secondary">{data.kind}</Badge> : null}
          {data?.truncated ? <Badge variant="outline">truncated</Badge> : null}
        </div>
        <div className="flex items-center gap-2">
          <Button
            type="button"
            variant="outline"
            size="sm"
            disabled={downloading}
            onClick={() => void handleDownload()}
          >
            {downloading ? "Downloading…" : "Download"}
          </Button>
          {onClose ? (
            <Button type="button" variant="ghost" size="sm" onClick={onClose}>
              Close preview
            </Button>
          ) : null}
        </div>
      </div>

      {preview.isPending ? (
        <p className="text-sm text-muted-foreground">Loading preview…</p>
      ) : preview.isError || !data ? (
        <p className="text-sm text-destructive" role="alert">
          Could not load preview. {errorMessage(preview.error)}
        </p>
      ) : data.kind === "markdown" ? (
        <div className="max-h-96 overflow-auto rounded-md border bg-muted/40 p-3 text-sm">
          <MarkdownText text={data.text ?? ""} />
          {data.truncated ? (
            <p className="pt-2 text-xs text-muted-foreground">Preview truncated at 1 MB.</p>
          ) : null}
        </div>
      ) : data.kind === "code" ? (
        <CodePreview preview={data} />
      ) : data.kind === "csv" || data.kind === "tsv" ? (
        <TablePreview preview={data} />
      ) : data.kind === "json" ? data.value !== undefined && data.value !== null ? (
        <div className="max-h-96 overflow-auto rounded-md border bg-muted/40 p-3">
          <JsonTree value={data.value} />
        </div>
      ) : (
        <p className="text-sm text-muted-foreground">
          Preview unavailable: the JSON payload exceeds the 1 MB cap. Download the file to
          inspect it.
        </p>
      ) : data.kind === "text" ? (
        <pre className="max-h-96 overflow-auto whitespace-pre-wrap rounded-md border bg-muted/40 p-3 font-mono text-xs">
          {data.text ?? ""}
        </pre>
      ) : data.kind === "image" || data.kind === "pdf" ? (
        <NativePreview artifact={artifact} version={version} />
      ) : (
        <dl className="grid grid-cols-[auto_1fr] gap-x-3 gap-y-1 text-sm">
          <dt className="text-muted-foreground">Name</dt>
          <dd className="break-all">{data.name}</dd>
          <dt className="text-muted-foreground">Type</dt>
          <dd>{data.mime}</dd>
          <dt className="text-muted-foreground">Size</dt>
          <dd>{formatArtifactSize(data.size)}</dd>
          <dt className="text-muted-foreground">Version</dt>
          <dd>v{data.version}</dd>
          <dt className="text-muted-foreground">SHA-256</dt>
          <dd className="break-all font-mono text-xs">{data.sha256}</dd>
        </dl>
      )}
    </section>
  );
}
