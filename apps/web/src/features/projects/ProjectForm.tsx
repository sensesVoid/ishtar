import { useState, type FormEvent } from "react";

import { Button } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";

import type { CreateProjectInput } from "@/features/projects/api";

export interface ProjectFormProps {
  /** Whether a create request is in flight. */
  pending?: boolean;
  /** Create a project. Resolves when the request completes. */
  onSubmit: (input: CreateProjectInput) => Promise<void>;
}

/** Create-project form with a required name and optional description. */
export function ProjectForm({ pending = false, onSubmit }: ProjectFormProps) {
  const [name, setName] = useState("");
  const [description, setDescription] = useState("");
  const [error, setError] = useState<string | null>(null);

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
        description: description.trim() || undefined,
      });
      setName("");
      setDescription("");
    } catch {
      // The page surfaces the error toast; keep the input for a retry.
    }
  }

  return (
    <form onSubmit={handleSubmit} className="space-y-3" noValidate>
      <div className="space-y-1.5">
        <Label htmlFor="project-name">Name</Label>
        <Input
          id="project-name"
          value={name}
          onChange={(event) => setName(event.target.value)}
          placeholder="Q1 Research"
          aria-invalid={error ? true : undefined}
        />
        {error ? (
          <p className="text-sm text-destructive" role="alert">
            {error}
          </p>
        ) : null}
      </div>
      <div className="space-y-1.5">
        <Label htmlFor="project-description">Description</Label>
        <Textarea
          id="project-description"
          value={description}
          onChange={(event) => setDescription(event.target.value)}
          placeholder="What is this project for?"
        />
      </div>
      <Button type="submit" disabled={pending}>
        {pending ? "Creating…" : "Create project"}
      </Button>
    </form>
  );
}