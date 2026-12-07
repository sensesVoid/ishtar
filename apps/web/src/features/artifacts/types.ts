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
