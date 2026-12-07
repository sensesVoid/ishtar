import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it } from "vitest";

import { TabsPropsSchema, TabsView } from "./Tabs";

const tabs = [
  { id: "overview", label: "Overview", text: "Overview panel" },
  { id: "detail", label: "Detail", text: "Detail panel" },
  { id: "raw", label: "Raw", text: "Raw panel" },
];

describe("GUI-05 Tabs", () => {
  it("renders the first tab and switches panels on click", async () => {
    const user = userEvent.setup();
    render(<TabsView tabs={tabs} />);

    expect(screen.getByText("Overview panel")).toBeVisible();
    expect(screen.getByRole("tab", { name: "Overview" })).toHaveAttribute("aria-selected", "true");
    expect(screen.getByRole("tab", { name: "Detail" })).toHaveAttribute("aria-selected", "false");

    await user.click(screen.getByRole("tab", { name: "Detail" }));

    expect(screen.getByText("Detail panel")).toBeVisible();
    expect(screen.queryByText("Overview panel")).toBeNull();
    expect(screen.getByRole("tabpanel")).toHaveAttribute(
      "aria-labelledby",
      expect.stringContaining("detail"),
    );
  });

  it("preserves the selected tab across re-renders with fresh props", async () => {
    const user = userEvent.setup();
    const { rerender } = render(<TabsView tabs={tabs} />);
    await user.click(screen.getByRole("tab", { name: "Raw" }));
    expect(screen.getByText("Raw panel")).toBeVisible();

    rerender(
      <TabsView
        tabs={tabs.map((tab) => ({ ...tab, text: `${tab.label} refreshed` }))}
      />,
    );

    expect(screen.getByText("Raw refreshed")).toBeVisible();
    expect(screen.queryByText("Overview refreshed")).toBeNull();
    expect(screen.getByRole("tab", { name: "Raw" })).toHaveAttribute("aria-selected", "true");
  });

  it("supports arrow-key navigation with wrapping", async () => {
    const user = userEvent.setup();
    render(<TabsView tabs={tabs} />);

    await user.click(screen.getByRole("tab", { name: "Overview" }));
    await user.keyboard("{ArrowRight}");
    expect(screen.getByText("Detail panel")).toBeVisible();

    await user.keyboard("{ArrowLeft}{ArrowLeft}");
    expect(screen.getByText("Raw panel")).toBeVisible();
  });

  it("rejects an empty tab list at the schema", () => {
    expect(() => TabsPropsSchema.parse({ tabs: [] })).toThrow();
    expect(() => TabsPropsSchema.parse({ tabs: [{ id: "a", label: "A" }] })).toThrow();
  });
});
