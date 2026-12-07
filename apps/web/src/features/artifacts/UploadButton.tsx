import { useMutation, useQueryClient } from "@tanstack/react-query";
import { Upload } from "lucide-react";
import { toast } from "sonner";

import { buttonVariants } from "@/components/ui/button";
import { cn } from "@/lib/utils";

import { uploadArtifact } from "@/features/artifacts/api";
import type { Artifact } from "@/features/artifacts/types";

export interface UploadButtonProps {
  /** File the artifact under this project (omit for unfiled). */
  projectId?: string | null;
  onUploaded?: (artifact: Artifact) => void;
}

/**
 * Artifact upload control (COR-06): picks a file and POSTs it multipart to
 * `POST /api/v1/artifacts`, then refreshes artifact lists.
 */
export function UploadButton({ projectId, onUploaded }: UploadButtonProps) {
  const queryClient = useQueryClient();

  const upload = useMutation({
    mutationFn: (file: File) => uploadArtifact(file, projectId),
    onSuccess: (artifact) => {
      toast.success(`Saved “${artifact.name}”`);
      void queryClient.invalidateQueries({
        queryKey: ["project-artifacts", projectId ?? ""],
      });
      void queryClient.invalidateQueries({ queryKey: ["artifacts"] });
      onUploaded?.(artifact);
    },
    onError: (error: unknown) => {
      toast.error(
        error instanceof Error ? error.message : "Failed to upload the file",
      );
    },
  });

  return (
    <>
      <label
        className={cn(buttonVariants({ variant: "outline", size: "sm" }), "cursor-pointer")}
      >
        <Upload className="h-4 w-4" />
        {upload.isPending ? "Uploading…" : "Upload artifact"}
        <input
          type="file"
          className="sr-only"
          aria-label="Upload artifact"
          disabled={upload.isPending}
          onChange={(event) => {
            const file = event.target.files?.[0];
            event.target.value = "";
            if (file) {
              upload.mutate(file);
            }
          }}
        />
      </label>
    </>
  );
}
