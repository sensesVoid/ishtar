import { useState, type FormEvent } from "react";
import { MessageSquarePlus, X } from "lucide-react";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { toast } from "sonner";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { cn } from "@/lib/utils";

import { listProjects } from "@/features/projects/api";
import { createSession } from "@/features/chat/api";
import { ModelPicker } from "@/features/chat/ModelPicker";
import type { ModelRef, ModelSummary, ProviderSummary, Session } from "@/features/chat/types";

export interface SessionListProps {
  sessions: Session[];
  loading: boolean;
  error: boolean;
  selectedId: string | null;
  onSelect: (sessionId: string) => void;
  providers: ProviderSummary[];
  models: ModelSummary[];
  catalogueError: boolean;
  onCreated: (sessionId: string) => void;
}

function formatWhen(value: string | null): string {
  if (!value) {
    return "";
  }
  const date = new Date(value);
  return Number.isNaN(date.getTime()) ? "" : date.toLocaleDateString();
}

const STATUS_VARIANT: Record<
  Session["status"],
  "secondary" | "outline" | "destructive"
> = {
  provisioning: "outline",
  active: "secondary",
  archived: "outline",
  failed: "destructive",
};

/**
 * Left region of the chat workspace (COR-04): session history plus the
 * new-session dialog (optional project, title, model).
 */
export function SessionList({
  sessions,
  loading,
  error,
  selectedId,
  onSelect,
  providers,
  models,
  catalogueError,
  onCreated,
}: SessionListProps) {
  const queryClient = useQueryClient();
  const [dialogOpen, setDialogOpen] = useState(false);
  const [title, setTitle] = useState("");
  const [projectId, setProjectId] = useState("");
  const [model, setModel] = useState<ModelRef | null>(null);

  const projects = useQuery({
    queryKey: ["projects-for-session"],
    queryFn: listProjects,
    enabled: dialogOpen,
  });

  const create = useMutation({
    mutationFn: () =>
      createSession({
        title: title.trim() || undefined,
        project_id: projectId || undefined,
        model: model ?? undefined,
      }),
    onSuccess: (session) => {
      queryClient.invalidateQueries({ queryKey: ["sessions"] });
      setDialogOpen(false);
      setTitle("");
      setProjectId("");
      setModel(null);
      onCreated(session.id);
    },
    onError: (mutationError: unknown) => {
      const message =
        mutationError instanceof Error ? mutationError.message : "Failed to create session";
      toast.error(message);
    },
  });

  function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    create.mutate();
  }

  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div className="flex items-center justify-between border-b px-3 py-2">
        <h2 className="text-sm font-semibold">Sessions</h2>
        <Button
          type="button"
          size="sm"
          onClick={() => setDialogOpen(true)}
          aria-label="New session"
        >
          <MessageSquarePlus className="h-4 w-4" />
          New
        </Button>
      </div>

      <div className="min-h-0 flex-1 overflow-y-auto p-2">
        {loading ? (
          <p className="px-2 py-3 text-sm text-muted-foreground" role="status">
            Loading sessions…
          </p>
        ) : error ? (
          <p className="px-2 py-3 text-sm text-destructive" role="alert">
            Could not load sessions.
          </p>
        ) : sessions.length === 0 ? (
          <p className="px-2 py-3 text-sm text-muted-foreground">
            No sessions yet. Start a new one to begin chatting.
          </p>
        ) : (
          <ul className="space-y-1">
            {sessions.map((session) => (
              <li key={session.id}>
                <button
                  type="button"
                  onClick={() => onSelect(session.id)}
                  aria-current={session.id === selectedId ? "true" : undefined}
                  className={cn(
                    "w-full rounded-md px-2 py-2 text-left transition-colors hover:bg-accent",
                    session.id === selectedId && "bg-accent text-accent-foreground",
                  )}
                  data-testid="session-row"
                >
                  <span className="flex items-center justify-between gap-2">
                    <span className="truncate text-sm font-medium">{session.title}</span>
                    <Badge variant={STATUS_VARIANT[session.status]}>{session.status}</Badge>
                  </span>
                  <span className="mt-0.5 block truncate text-xs text-muted-foreground">
                    {session.model_id ?? "default model"}
                    {formatWhen(session.last_message_at ?? session.updated_at)
                      ? ` · ${formatWhen(session.last_message_at ?? session.updated_at)}`
                      : ""}
                  </span>
                  {session.status === "failed" && session.last_error ? (
                    <span className="mt-0.5 block truncate text-xs text-destructive">
                      {session.last_error}
                    </span>
                  ) : null}
                </button>
              </li>
            ))}
          </ul>
        )}
      </div>

      {dialogOpen ? (
        <div
          className="fixed inset-0 z-40 flex items-start justify-center bg-background/80 p-4 pt-[10vh]"
          role="dialog"
          aria-modal="true"
          aria-label="New session"
          data-testid="new-session-dialog"
        >
          <form
            onSubmit={handleSubmit}
            className="w-full max-w-md space-y-4 rounded-lg border bg-card p-5 shadow-lg"
            noValidate
          >
            <div className="flex items-center justify-between">
              <h3 className="text-base font-semibold">New session</h3>
              <Button
                type="button"
                variant="ghost"
                size="icon"
                aria-label="Close new session dialog"
                onClick={() => setDialogOpen(false)}
              >
                <X className="h-4 w-4" />
              </Button>
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="new-session-title">Title</Label>
              <Input
                id="new-session-title"
                value={title}
                onChange={(event) => setTitle(event.target.value)}
                placeholder="New conversation"
              />
            </div>

            <div className="space-y-1.5">
              <Label htmlFor="new-session-project">Project (optional)</Label>
              <select
                id="new-session-project"
                value={projectId}
                onChange={(event) => setProjectId(event.target.value)}
                className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
              >
                <option value="">No project</option>
                {(projects.data?.items ?? []).map((project) => (
                  <option key={project.id} value={project.id}>
                    {project.name}
                  </option>
                ))}
              </select>
              {projects.isError ? (
                <p className="text-xs text-destructive" role="alert">
                  Could not load projects; the session will be unfiled.
                </p>
              ) : null}
            </div>

            <div className="space-y-1.5">
              <Label>Model</Label>
              {catalogueError ? (
                <p className="text-sm text-destructive" role="alert">
                  Model catalogue unavailable; the gateway default will be used.
                </p>
              ) : (
                <ModelPicker
                  providers={providers}
                  models={models}
                  value={model}
                  onChange={setModel}
                  label="Session model"
                />
              )}
            </div>

            <div className="flex justify-end gap-2">
              <Button type="button" variant="outline" onClick={() => setDialogOpen(false)}>
                Cancel
              </Button>
              <Button type="submit" disabled={create.isPending}>
                {create.isPending ? "Creating…" : "Create session"}
              </Button>
            </div>
          </form>
        </div>
      ) : null}
    </div>
  );
}
