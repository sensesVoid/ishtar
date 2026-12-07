import { describe, expect, it } from "vitest";
import { act, screen } from "@testing-library/react";

import { ActivityPage } from "@/features/activity/ActivityPage";
import { emitTestEvent } from "@/test/mock-event-source";
import { renderWithProviders } from "@/test/render";

describe("ActivityPage", () => {
  it("renders live events from the stream", async () => {
    renderWithProviders(<ActivityPage />);

    await act(async () => {
      emitTestEvent({
        id: "0192f0c0-0000-7000-8000-000000000001",
        seq: 1,
        type: "project.created",
        occurred_at: new Date().toISOString(),
        aggregate: {
          type: "project",
          id: "0192f0c0-0000-7000-8000-000000000002",
        },
        data: { name: "Atlas" },
      });
    });

    expect(await screen.findByText("project.created")).toBeVisible();
    // The data cell renders compact JSON, so match the name within it.
    expect(screen.getByText(/Atlas/)).toBeVisible();
  });
});