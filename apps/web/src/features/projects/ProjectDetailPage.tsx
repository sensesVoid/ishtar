import { useState } from "react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useParams } from "react-router-dom";
import { toast } from "sonner";

import { useEventStreamContext } from "@/app/event-stream";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle,
} from "@/components/ui/card";
import type { EventEnvelope } from "@/lib/schemas";

import {
  archiveProject,
  getProject,
  listProjectSessions,
  updateProject,
  type UpdateProjectInput,
} from "@/features/projects/api";
import { ProjectSettings } from "@/features/projects/ProjectSettings";
import { listProjectArtifacts } from "@/features/artifacts/api";
import { ArtifactList } from "@/features/artifacts/ArtifactList";

function errorMessage(error: unknown, fallback: string): string {
  return error instanceof Error ? error.message : fallback;
}

/** Format an ISO timestamp compactly for the recent-events list. */
function formatTime(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) {
    return value;
  }
  return date.toLocaleString();
}

/** Whether an event belongs to this project (directly or via one of its sessions). */
function eventBelongsToProject(event: EventEnvelope, projectId: string): boolean {
  if (event.aggregate.type === "project" && event.aggregate.id === projectId) {
    return true;
  }
  const data = event.data;
  if (data != null && typeof data === "object" && !Array.isArray(data)) {
    return (data as Record<string, unknown>).project_id === projectId;
  }
  return false;
}

/**
 * Project detail (COR-05): settings (name/description/instructions), the
 * project's sessions, its artifacts (COR-06), and recent events for the
 * project from the live stream.
 */
export function ProjectDetailPage() {
  const { projectId } = useParams<{ projectId: string }>();
  const queryClient = useQueryClient();
  const { events } = useEventStreamContext();
  const [confirmingArchive, setConfirmingArchive] = useState(false);

  const project = useQuery({
    queryKey: ["project", projectId ?? ""],
    queryFn: () => getProject(projectId as string),
    enabled: projectId != null,
  });
  const sessions = useQuery({
    queryKey: ["project-sessions", projectId ?? ""],
    queryFn: () => listProjectSessions(projectId as string),
    enabled: projectId != null,
  });
  const artifacts = useQuery({
    queryKey: ["project-artifacts", projectId ?? ""],
    queryFn: () => listProjectArtifacts(projectId as string),
    enabled: projectId != null,
  });

  const update = useMutation({
    mutationFn: (input: UpdateProjectInput) =>
      updateProject(projectId as string, input),
    onSuccess: (updated) => {
      queryClient.setQueryData(["project", projectId ?? ""], updated);
      queryClient.invalidateQueries({ queryKey: ["projects"] });
      toast.success(`Saved “${updated.name}”`);
    },
    onError: (error: unknown) => {
      toast.error(errorMessage(error, "Failed to save project settings"));
      throw error;
    },
  });

  const archive = useMutation({
    mutationFn: () => archiveProject(projectId as string),
    onSuccess: (archived) => {
      queryClient.setQueryData(["project", projectId ?? ""], archived);
      queryClient.invalidateQueries({ queryKey: ["projects"] });
      toast.success(`Archived “${archived.name}”`);
    },
    onError: (error: unknown) => {
      toast.error(errorMessage(error, "Failed to archive project"));
    },
  });

  if (projectId == null) {
    return null;
  }

  if (project.isPending) {
    return <p className="text-sm text-muted-foreground">Loading project…</p>;
  }

  if (project.isError || !project.data) {
    return (
      <div className="space-y-2">
        <p className="text-sm text-destructive" role="alert">
          Could not load this project.
        </p>
        <Button type="button" variant="outline" onClick={() => void project.refetch()}>
          Retry
        </Button>
      </div>
    );
  }

  const current = project.data;
  const sessionItems = sessions.data?.items ?? [];
  const recentEvents = events
    .filter((event) => eventBelongsToProject(event, current.id))
    .slice(-20)
    .reverse();

  return (
    <div className="mx-auto max-w-3xl space-y-6">
      <div className="flex flex-wrap items-start justify-between gap-3">
        <div>
          <h1 className="flex items-center gap-2 text-2xl font-semibold">
            {current.name}
            <Badge variant={current.status === "archived" ? "outline" : "secondary"}>
              {current.status}
            </Badge>
          </h1>
          {current.description ? (
            <p className="text-sm text-muted-foreground">{current.description}</p>
          ) : null}
        </div>
        {current.status !== "archived" ? (
          confirmingArchive ? (
            <div className="flex items-center gap-2">
              <span className="text-sm text-muted-foreground">
                Archive this project? Its sessions stay readable.
              </span>
              <Button
                type="button"
                variant="destructive"
                disabled={archive.isPending}
                onClick={() => archive.mutate()}
              >
                {archive.isPending ? "Archiving…" : "Confirm archive"}
              </Button>
              <Button
                type="button"
                variant="outline"
                onClick={() => setConfirmingArchive(false)}
              >
                Cancel
              </Button>
            </div>
          ) : (
            <Button
              type="button"
              variant="outline"
              onClick={() => setConfirmingArchive(true)}
            >
              Archive project
            </Button>
          )
        ) : null}
      </div>

      <Card>
        <CardHeader>
          <CardTitle>Settings</CardTitle>
          <CardDescription>
            Instructions are injected into this project's sessions as project
            context.
          </CardDescription>
        </CardHeader>
        <CardContent>
          <ProjectSettings
            key={`${current.id}:${current.updated_at}`}
            project={current}
            pending={update.isPending}
            onSubmit={async (input) => {
              await update.mutateAsync(input);
            }}
          />
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Sessions</CardTitle>
          <CardDescription>Sessions filed under this project.</CardDescription>
        </CardHeader>
        <CardContent>
          {sessions.isPending ? (
            <p className="text-sm text-muted-foreground">Loading sessions…</p>
          ) : sessions.isError ? (
            <p className="text-sm text-destructive" role="alert">
              Could not load sessions.
            </p>
          ) : sessionItems.length === 0 ? (
            <p className="text-sm text-muted-foreground">
              No sessions yet. Create one from Chat and choose this project.
            </p>
          ) : (
            <ul className="divide-y">
              {sessionItems.map((session) => (
                <li key={session.id} className="flex items-center justify-between py-2">
                  <Link
                    to={`/chat/${session.id}`}
                    className="font-medium hover:underline"
                  >
                    {session.title}
                  </Link>
                  <Badge variant={session.status === "failed" ? "destructive" : "secondary"}>
                    {session.status}
                  </Badge>
                </li>
              ))}
            </ul>
          )}
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Artifacts</CardTitle>
          <CardDescription>Files saved to this project.</CardDescription>
        </CardHeader>
        <CardContent>
          <ArtifactList
            artifacts={artifacts.data?.items ?? []}
            projectId={current.id}
            showUpload={current.status !== "archived"}
            loading={artifacts.isPending}
            error={artifacts.isError ? artifacts.error : undefined}
            onRetry={() => void artifacts.refetch()}
          />
        </CardContent>
      </Card>

      <Card>
        <CardHeader>
          <CardTitle>Recent events</CardTitle>
          <CardDescription>Live events for this project and its sessions.</CardDescription>
        </CardHeader>
        <CardContent>
          {recentEvents.length === 0 ? (
            <p className="text-sm text-muted-foreground">No recent events.</p>
          ) : (
            <ul className="divide-y">
              {recentEvents.map((event) => (
                <li
                  key={event.seq}
                  className="flex items-center justify-between py-2 text-sm"
                >
                  <span className="font-medium">{event.type}</span>
                  <span className="text-xs text-muted-foreground">
                    {formatTime(event.occurred_at)}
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
