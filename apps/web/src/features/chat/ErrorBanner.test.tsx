import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { ErrorBanner } from "@/features/chat/ErrorBanner";
import { ApiError } from "@/lib/api";

describe("ErrorBanner", () => {
  it("shows provider_unavailable (not a blank page) with a retry action", async () => {
    const user = userEvent.setup();
    const onRetry = vi.fn();
    render(
      <ErrorBanner
        error={new ApiError(503, "provider_unavailable", "model gateway unavailable: down", {})}
        onRetry={onRetry}
      />,
    );

    const banner = screen.getByTestId("error-banner");
    expect(banner).toBeVisible();
    expect(banner).toHaveTextContent("provider_unavailable");
    expect(banner).toHaveTextContent(/OpenCode is running/);

    await user.click(screen.getByRole("button", { name: /retry send/i }));
    expect(onRetry).toHaveBeenCalledTimes(1);
  });

  it("shows the retry-after hint for rate_limited", () => {
    render(
      <ErrorBanner
        error={
          new ApiError(429, "rate_limited", "slow down", { retry_after: "7" }, "7")
        }
      />,
    );
    const banner = screen.getByTestId("error-banner");
    expect(banner).toHaveTextContent("rate_limited");
    expect(banner).toHaveTextContent(/Try again in 7 seconds/);
  });

  it("hides retry when retrying the same request cannot help", () => {
    render(
      <ErrorBanner
        error={new ApiError(404, "model_not_found", "not found: model xyz", {})}
        onRetry={vi.fn()}
      />,
    );
    expect(screen.getByTestId("error-banner")).toHaveTextContent(/not available/i);
    expect(screen.queryByRole("button", { name: /retry send/i })).toBeNull();
  });

  it("disables retry while a retry is pending", () => {
    render(
      <ErrorBanner
        error={new ApiError(503, "provider_unavailable", "down", {})}
        onRetry={vi.fn()}
        retryPending
      />,
    );
    expect(screen.getByRole("button", { name: /retry send/i })).toBeDisabled();
  });
});
