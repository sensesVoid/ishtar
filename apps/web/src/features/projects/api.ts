import { apiFetch } from "@/lib/api";
import {
  projectListSchema,
  projectSchema,
  type Project,
  type ProjectList,
} from "@/lib/schemas";
import { sessionListSchema, type SessionList } from "@/features/chat/types";

export interface CreateProjectInput {
  name: string;
  description?: string;
  instructions?: string;
}

export interface UpdateProjectInput {
  name?: string;
  /** `null` clears the description. */
  description?: string | null;
  instructions?: string;
}

/** List active projects. */
export function listProjects(): Promise<ProjectList> {
  return apiFetch("/projects", projectListSchema);
}

/** Create a project and return the persisted entity. */
export function createProject(input: CreateProjectInput): Promise<Project> {
  return apiFetch("/projects", projectSchema, {
    method: "POST",
    body: JSON.stringify(input),
  });
}

/** Fetch one project by id (archived projects stay readable). */
export function getProject(projectId: string): Promise<Project> {
  return apiFetch(`/projects/${projectId}`, projectSchema);
}

/** Update a project's name, description, and/or instructions. */
export function updateProject(
  projectId: string,
  input: UpdateProjectInput,
): Promise<Project> {
  return apiFetch(`/projects/${projectId}`, projectSchema, {
    method: "PATCH",
    body: JSON.stringify(input),
  });
}

/** Soft-archive a project; its sessions remain readable. */
export function archiveProject(projectId: string): Promise<Project> {
  return apiFetch(`/projects/${projectId}`, projectSchema, {
    method: "DELETE",
  });
}

/** List the sessions belonging to one project. */
export function listProjectSessions(projectId: string): Promise<SessionList> {
  return apiFetch(`/projects/${projectId}/sessions`, sessionListSchema);
}
