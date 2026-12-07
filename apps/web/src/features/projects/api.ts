import { apiFetch } from "@/lib/api";
import {
  projectListSchema,
  projectSchema,
  type Project,
  type ProjectList,
} from "@/lib/schemas";

export interface CreateProjectInput {
  name: string;
  description?: string;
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