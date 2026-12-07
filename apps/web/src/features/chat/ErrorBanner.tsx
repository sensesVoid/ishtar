import { RotateCcw, TriangleAlert } from "lucide-react";

import { Button } from "@/components/ui/button";
import { describeApiError } from "@/lib/errors";

export interface ErrorBannerProps {
  /** Any thrown error; stable API codes get actionable copy (COR-07). */
  error: unknown;
  /** Re-run the failed action (retry-send, refetch, …). */
  onRetry?: () => void;
  retryPending?: boolean;
  /** Test id; the chat prompt banner keeps its COR-04 id by default. */
  testId?: string;
}

/**
 * Inline failure banner (COR-07): the actionable message for the stable
 * error code, the code itself (so `provider_unavailable` is visible, not
 * a blank page), any retry-after hint, and a retry button when retrying
 * the same request could plausibly succeed.
 */
export function ErrorBanner({
  error,
  onRetry,
  retryPending = false,
  testId = "error-banner",
}: ErrorBannerProps) {
  const presentation = describeApiError(error);
  const showRetry = onRetry != null && presentation.retryable;

  return (
    <div
      className="flex items-start gap-3 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm"
      role="alert"
      data-testid={testId}
      data-code={presentation.code}
    >
      <TriangleAlert className="mt-0.5 h-4 w-4 shrink-0 text-destructive" />
      <div className="min-w-0 flex-1">
        <p className="font-medium text-destructive">{presentation.title}</p>
        <p className="text-destructive/90">{presentation.message}</p>
        <p className="pt-0.5 font-mono text-xs text-muted-foreground">{presentation.code}</p>
      </div>
      {showRetry ? (
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={retryPending}
          onClick={onRetry}
          aria-label="Retry send"
        >
          <RotateCcw className="h-3.5 w-3.5" />
          Retry
        </Button>
      ) : null}
    </div>
  );
}
