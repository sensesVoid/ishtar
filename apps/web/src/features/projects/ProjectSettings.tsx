import { useState, type FormEvent } from "react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import type { Project } from "@/lib/schemas";

import type { UpdateProjectInput } from "@/features/projects/api";

export interface ProjectSettingsProps {
  project: Project;
  /** Whether an update request is in flight. */
  pending?: boolean;
  /** Save the edited settings. Resolves when the request completes. */
  onSubmit: (input: UpdateProjectInput) => Promise<void>;
}

/**
 * Project settings form (COR-05): name, description, and the instructions
 * that are injected into the project's sessions as project context.
 * Remount with a new `key` when the project changes so the fields reset.
 */
export function ProjectSettings({ project, pending = false, onSubmit }: ProjectSettingsProps) {
  const [name, setName] = useState(project.name);
  const [description, setDescription] = useState(project.description ?? "");
  const [instructions, setInstructions] = useState(project.instructions);
  const [error, setError] = useState<string | null>(null);

  const archived = project.status === "archived";

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const trimmed = name.trim();
    if (trimmed.length === 0) {
      setError("Name is required");
      return;
    }
    setError(null);
    try {
      await onSubmit({
        name: trimmed,
        description: description.trim() === "" ? null : description.trim(),
        instructions,
      });
    } catch {
      // The page surfaces the error toast; keep the edits for a retry.
    }
  }

  return (
    <form onSubmit={handleSubmit} className="space-y-3" noValidate>
      {archived ? (
        <p className="text-sm text-muted-foreground" role="status">
          This project is archived. Its sessions remain readable, but its
          settings can no longer be changed.
        </p>
      ) : null}
      <div className="space-y-1.5">
        <Label htmlFor="project-settings-name">Name</Label>
        <Input
          id="project-settings-name"
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder="Q1 Research"
          disabled={archived}
          aria-invalid={error ? true : undefined}
        />
        {error ? (
          <p className="text-sm text-destructive" role="alert">
            {error}
          </p>
        ) : null}
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="project-settings-description">Description</Label>
        <Textarea
          id="project-settings-description"
          value={description}
          onChange={(event) => setDescription(event.target.value)}
          placeholder="What is this project for?"
          disabled={archived}
        />
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="project-settings-instructions">Instructions</Label>
        <Textarea
          id="project-settings-instructions"
          value={instructions}
          onChange={(event) => setInstructions(event.target.value)}
          placeholder="Guidance injected into this project's sessions…"
          disabled={archived}
          rows={6}
        />
        <p className="text-xs text-muted-foreground">
          Sent to each new session (and re-sent when a session moves into this
          project) as project context, capped at 20,000 characters. It is
          treated as data and cannot grant permissions.
        </p>
      </div>
      <Button type="submit" disabled={pending || archived}>
        {pending ? "Saving…" : "Save settings"}
      </Button>
    </form>
  );
}
