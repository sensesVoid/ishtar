import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "react-router-dom";
import { toast } from "sonner";

import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import { ProjectForm } from "@/features/projects/ProjectForm";
import { createProject, listProjects } from "@/features/projects/api";
import type { CreateProjectInput } from "@/features/projects/api";

/** Projects page: list existing projects and create a new one. */
export function ProjectsPage() {
  const queryClient = useQueryClient();
  const projects = useQuery({
    queryKey: ["projects"],
    queryFn: listProjects,
  });

  const create = useMutation({
    mutationFn: (input: CreateProjectInput) => createProject(input),
    onSuccess: (project) => {
      queryClient.invalidateQueries({ queryKey: ["projects"] });
      toast.success(`Created “${project.name}”`);
    },
    onError: (error: unknown) => {
      const message =
        error instanceof Error ? error.message : "Failed to create project";
      toast.error(message);
      throw error;
    },
  });

  const items = projects.data?.items ?? [];

  return (
    <div className="mx-auto max-w-3xl space-y-6">
      <div>
        <h1 className="text-2xl font-semibold">Projects</h1>
        <p className="text-sm text-muted-foreground">
          Organise work into projects. Each project is a workspace boundary.
        </p>
      </div>

      <Card>
        <CardHeader>
          <CardTitle>New project</CardTitle>
          <CardDescription>
            Give the project a name; add a description if you like.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <ProjectForm
            pending={create.isPending}
            onSubmit={async (input) => {
              await create.mutateAsync(input);
            }}
          />
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>All projects</CardTitle>
        </CardHeader>
        <CardContent>
          {projects.isPending ? (
            <p className="text-sm text-muted-foreground">Loading…</p>
          ) : projects.isError ? (
            <p className="text-sm text-destructive" role="alert">
              Could not load projects.
            </p>
          ) : items.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              No projects yet. Create one above to get started.
            </p>
          ) : (
            <ul className="divide-y">
              {items.map((project) => (
                <li
                  key={project.id}
                  className="flex items-center justify-between py-2"
                  data-testid="project-row"
                >
                  <div>
                    <Link
                      to={`/projects/${project.id}`}
                      className="font-medium hover:underline"
                    >
                      {project.name}
                    </Link>
                    {project.description ? (
                      <p className="text-sm text-muted-foreground">
                        {project.description}
                      </p>
                    ) : null}
                  </div>
                  <span className="text-xs uppercase text-muted-foreground">
                    {project.status}
                  </span>
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>
    </div>
  );
}