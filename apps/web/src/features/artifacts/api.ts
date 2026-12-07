import { ApiError, apiFetch, getAuthToken } from "@/lib/api";

import {
  artifactListSchema,
  artifactSchema,
  type Artifact,
  type ArtifactList,
} from "@/features/artifacts/types";

/** List every artifact (including unfiled ones). */
export function listArtifacts(): Promise<ArtifactList> {
  return apiFetch("/artifacts", artifactListSchema);
}

/** List the artifacts filed under one project. */
export function listProjectArtifacts(projectId: string): Promise<ArtifactList> {
  return apiFetch(`/projects/${projectId}/artifacts`, artifactListSchema);
}

/** Upload a file as a new artifact (optionally filed under a project). */
export function uploadArtifact(
  file: File,
  projectId?: string | null,
): Promise<Artifact> {
  const form = new FormData();
  form.append("file", file);
  if (projectId) {
    form.append("project_id", projectId);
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
