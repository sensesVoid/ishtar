import { ApiError, apiFetch, getAuthToken } from "@/lib/api";

import {
  artifactLinkListSchema,
  artifactLinkSchema,
  artifactListSchema,
  artifactSchema,
  artifactVersionListSchema,
  gcReportSchema,
  previewDataSchema,
  type Artifact,
  type ArtifactLink,
  type ArtifactLinkList,
  type ArtifactList,
  type ArtifactVersionList,
  type GcReport,
  type PreviewData,
} from "@/features/artifacts/types";

/** List every artifact (including unfiled ones). */
export function listArtifacts(): Promise<ArtifactList> {
  return apiFetch("/artifacts", artifactListSchema);
}

/** List the artifacts filed under one project. */
export function listProjectArtifacts(projectId: string): Promise<ArtifactList> {
  return apiFetch(`/projects/${projectId}/artifacts`, artifactListSchema);
}

/** Search filters for `GET /artifacts/search` (AUT-04). */
export interface ArtifactSearchParams {
  q?: string;
  tag?: string;
  mime?: string;
  project_id?: string;
  from?: string;
  to?: string;
}

/** Full-text + faceted artifact search (AUT-04). */
export function searchArtifacts(
  params: ArtifactSearchParams = {},
): Promise<ArtifactList> {
  const query = new URLSearchParams();
  for (const [key, value] of Object.entries(params)) {
    if (value) {
      query.set(key, value);
    }
  }
  const suffix = query.toString();
  return apiFetch(`/artifacts/search${suffix ? `?${suffix}` : ""}`, artifactListSchema);
}

/** Fetch one artifact's metadata. */
export function getArtifact(artifactId: string): Promise<Artifact> {
  return apiFetch(`/artifacts/${artifactId}`, artifactSchema);
}

/** List one artifact's versions, ascending. */
export function listArtifactVersions(
  artifactId: string,
): Promise<ArtifactVersionList> {
  return apiFetch(`/artifacts/${artifactId}/versions`, artifactVersionListSchema);
}

/** Update description and/or tags (tags are normalized server-side). */
export function updateArtifactMetadata(
  artifactId: string,
  patch: { description?: string | null; tags?: string[] },
): Promise<Artifact> {
  return apiFetch(`/artifacts/${artifactId}`, artifactSchema, {
    method: "PATCH",
    body: JSON.stringify(patch),
  });
}

/** Soft-delete an artifact (restorable until retention purge). */
export function deleteArtifact(artifactId: string): Promise<Artifact> {
  return apiFetch(`/artifacts/${artifactId}`, artifactSchema, { method: "DELETE" });
}

/** Restore a soft-deleted artifact. */
export function restoreArtifact(artifactId: string): Promise<Artifact> {
  return apiFetch(`/artifacts/${artifactId}/restore`, artifactSchema, {
    method: "POST",
  });
}

/** Restore an old version as a new version (never mutates history). */
export function restoreArtifactVersion(
  artifactId: string,
  version: number,
): Promise<Artifact> {
  return apiFetch(`/artifacts/${artifactId}/versions/${version}/restore`, artifactSchema, {
    method: "POST",
  });
}

/** Add one tag. */
export function addArtifactTag(artifactId: string, tag: string): Promise<Artifact> {
  return apiFetch(`/artifacts/${artifactId}/tags`, artifactSchema, {
    method: "POST",
    body: JSON.stringify({ tag }),
  });
}

/** Remove one tag. */
export function removeArtifactTag(artifactId: string, tag: string): Promise<Artifact> {
  return apiFetch(`/artifacts/${artifactId}/tags/${encodeURIComponent(tag)}`, artifactSchema, {
    method: "DELETE",
  });
}

/** Provenance links for one artifact (agent/run enriched). */
export function listArtifactLinks(artifactId: string): Promise<ArtifactLinkList> {
  return apiFetch(`/artifacts/${artifactId}/links`, artifactLinkListSchema);
}

/** Create a provenance link to a task, execution, and/or message. */
export function createArtifactLink(
  artifactId: string,
  body: {
    task_id?: string | null;
    execution_id?: string | null;
    message_id?: string | null;
    role?: string;
  },
): Promise<ArtifactLink> {
  return apiFetch(`/artifacts/${artifactId}/links`, artifactLinkSchema, {
    method: "POST",
    body: JSON.stringify(body),
  });
}

/** Structured capped preview payload for one version (AUT-04). */
export function fetchPreviewData(
  artifactId: string,
  version?: number,
): Promise<PreviewData> {
  const path =
    version == null
      ? `/artifacts/${artifactId}/preview-data`
      : `/artifacts/${artifactId}/versions/${version}/preview-data`;
  return apiFetch(path, previewDataSchema);
}

/** Dry-run GC reconciliation report. */
export function getGcReport(): Promise<GcReport> {
  return apiFetch("/artifacts/gc/report", gcReportSchema);
}

/** Run one GC pass: retention purge + orphan removal. */
export function runGc(): Promise<GcReport> {
  return apiFetch("/artifacts/gc", gcReportSchema, { method: "POST" });
}

/** Upload a file as a new artifact (optionally filed under a project). */
export function uploadArtifact(
  file: File,
  projectId?: string | null,
  options?: { description?: string; tags?: string[] },
): Promise<Artifact> {
  const form = new FormData();
  form.append("file", file);
  if (projectId) {
    form.append("project_id", projectId);
  }
  if (options?.description) {
    form.append("description", options.description);
  }
  if (options?.tags && options.tags.length > 0) {
    form.append("tags", options.tags.join(","));
  }
  return apiFetch("/artifacts", artifactSchema, { method: "POST", body: form });
}

/** Append a new version to an existing artifact. */
export function addArtifactVersion(
  artifactId: string,
  file: File,
): Promise<Artifact> {
  const form = new FormData();
  form.append("file", file);
  return apiFetch(`/artifacts/${artifactId}/versions`, artifactSchema, {
    method: "POST",
    body: form,
  });
}

interface ErrorBody {
  error?: { code?: string; message?: string; details?: unknown };
}

/**
 * Fetch an artifact's bytes (preview or download) with the bearer token
 * attached. Plain `<a href>` navigations cannot send the header, so the UI
 * always goes through here and hands the blob to an object URL.
 */
export async function fetchArtifactBlob(
  artifactId: string,
  mode: "preview" | "download",
  version?: number,
): Promise<Blob> {
  const path =
    version == null
      ? `/artifacts/${artifactId}/${mode}`
      : `/artifacts/${artifactId}/versions/${version}/${mode}`;
  const headers = new Headers();
  const token = getAuthToken();
  if (token) {
    headers.set("Authorization", `Bearer ${token}`);
  }
  const response = await fetch(`/api/v1${path}`, { headers });
  if (!response.ok) {
    const text = await response.text();
    let body: ErrorBody | undefined;
    if (text.length > 0) {
      try {
        body = JSON.parse(text) as ErrorBody;
      } catch {
        body = undefined;
      }
    }
    throw new ApiError(
      response.status,
      body?.error?.code ?? "error",
      body?.error?.message ?? `Request failed with status ${response.status}`,
      body?.error?.details ?? {},
    );
  }
  return response.blob();
}

/** Download an artifact version to the user's disk via an object URL. */
export async function downloadArtifact(
  artifact: Artifact,
  version?: number,
): Promise<void> {
  const blob = await fetchArtifactBlob(artifact.id, "download", version);
  const url = URL.createObjectURL(blob);
  try {
    const anchor = document.createElement("a");
    anchor.href = url;
    anchor.download = artifact.name;
    document.body.appendChild(anchor);
    anchor.click();
    anchor.remove();
  } finally {
    URL.revokeObjectURL(url);
  }
}
