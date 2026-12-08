import { z } from "zod";

/** A persisted artifact; mirrors the Rust `Artifact` domain entity. */
export const artifactSchema = z.object({
  id: z.uuid(),
  project_id: z.uuid().nullable(),
  name: z.string(),
  kind: z.string(),
  mime: z.string(),
  size: z.number().int(),
  sha256: z.string(),
  current_version: z.number().int(),
  // AUT-04: optional in older payloads/fixtures; normalized to null/[].
  description: z
    .string()
    .nullable()
    .optional()
    .transform((value) => value ?? null),
  tags: z.array(z.string()).optional().default([]),
  created_by: z.string(),
  created_at: z.string(),
  updated_at: z.string(),
  deleted_at: z.string().nullable(),
});

export type Artifact = z.infer<typeof artifactSchema>;

/** `GET /api/v1/artifacts` (and per-project) response envelope. */
export const artifactListSchema = z.object({
  items: z.array(artifactSchema),
  next_cursor: z.string().nullable().optional(),
});

export type ArtifactList = z.infer<typeof artifactListSchema>;

/** Provenance link (AUT-04); mirrors `ArtifactLink` in Rust. */
export const artifactLinkSchema = z.object({
  artifact_id: z.uuid(),
  task_id: z.uuid().nullable(),
  execution_id: z.uuid().nullable(),
  message_id: z.uuid().nullable(),
  role: z.string(),
  created_at: z.string(),
  agent_id: z.uuid().nullable().optional().default(null),
  agent_name: z.string().nullable().optional().default(null),
  task_status: z.string().nullable().optional().default(null),
  execution_attempt: z.number().int().nullable().optional().default(null),
  execution_status: z.string().nullable().optional().default(null),
});

export type ArtifactLink = z.infer<typeof artifactLinkSchema>;

/** `GET /api/v1/artifacts/{id}/links` response envelope. */
export const artifactLinkListSchema = z.object({
  items: z.array(artifactLinkSchema),
  next_cursor: z.string().nullable().optional(),
});

export type ArtifactLinkList = z.infer<typeof artifactLinkListSchema>;

/** Structured preview kinds (AUT-04); mirrors Rust `PreviewKind`. */
export const previewKindSchema = z.enum([
  "markdown",
  "code",
  "csv",
  "tsv",
  "json",
  "text",
  "image",
  "pdf",
  "metadata",
]);

export type PreviewKind = z.infer<typeof previewKindSchema>;

/** `GET /api/v1/artifacts/{id}/preview-data` payload (AUT-04). */
export const previewDataSchema = z.object({
  name: z.string(),
  mime: z.string(),
  size: z.number().int(),
  sha256: z.string(),
  version: z.number().int(),
  kind: previewKindSchema,
  truncated: z.boolean(),
  text: z.string().nullable().optional(),
  html: z.string().nullable().optional(),
  language: z.string().nullable().optional(),
  headers: z.array(z.string()).optional().default([]),
  rows: z.array(z.array(z.string())).optional().default([]),
  total_rows: z.number().int().nullable().optional(),
  value: z.unknown().optional(),
});

export type PreviewData = z.infer<typeof previewDataSchema>;

/** GC reconciliation report (AUT-04). */
export const gcReportSchema = z.object({
  orphan_files: z.array(z.string()),
  missing_files: z.array(z.string()),
  orphans_removed: z.number().int(),
  purged_artifacts: z.number().int(),
});

export type GcReport = z.infer<typeof gcReportSchema>;

/** One immutable artifact version; mirrors `ArtifactVersion` in Rust. */
export const artifactVersionSchema = z.object({
  id: z.uuid(),
  artifact_id: z.uuid(),
  version: z.number().int(),
  sha256: z.string(),
  storage_path: z.string(),
  size: z.number().int(),
  created_by: z.string(),
  created_at: z.string(),
});

export type ArtifactVersion = z.infer<typeof artifactVersionSchema>;

/** `GET /api/v1/artifacts/{id}/versions` response envelope. */
export const artifactVersionListSchema = z.object({
  items: z.array(artifactVersionSchema),
  next_cursor: z.string().nullable().optional(),
});

export type ArtifactVersionList = z.infer<typeof artifactVersionListSchema>;

/**
 * Whether a MIME type may be previewed inline. Mirrors the server allowlist
 * (COR-06): `text/*` except HTML/JavaScript, JSON, PNG/JPEG/WebP, and PDF.
 * Everything else (HTML, SVG, executables) is download-only.
 */
export function isPreviewableMime(mime: string): boolean {
  const base = mime.split(";")[0].trim().toLowerCase();
  if (
    base === "application/json" ||
    base === "application/pdf" ||
    base === "image/png" ||
    base === "image/jpeg" ||
    base === "image/webp"
  ) {
    return true;
  }
  if (base.startsWith("text/")) {
    return ![
      "text/html",
      "text/javascript",
      "text/x-javascript",
      "text/ecmascript",
      "text/jscript",
    ].includes(base);
  }
  return false;
}

/** Human-readable byte size for artifact metadata rows. */
export function formatArtifactSize(bytes: number): string {
  if (bytes < 1024) {
    return `${bytes} B`;
  }
  const units = ["KB", "MB", "GB"] as const;
  let value = bytes / 1024;
  let unit: (typeof units)[number] = units[0];
  for (const next of units.slice(1)) {
    if (value < 1024) {
      break;
    }
    value /= 1024;
    unit = next;
  }
  return `${value.toFixed(1)} ${unit}`;
}
