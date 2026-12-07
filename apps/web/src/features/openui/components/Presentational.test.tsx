import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { GenerativeMessage } from "../GenerativeMessage";
import { BadgeView } from "./Badge";
import { CalloutView } from "./Callout";
import { ChartPropsSchema } from "./Chart";
import { MetricCard } from "./Metric";
import { ProgressView } from "./Progress";
import { TextPropsSchema, TextView } from "./Text";

const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000d1";

describe("GUI-05 presentational components render representative props", () => {
  it("Text renders headings/paragraphs with tone as text", () => {
    const { rerender } = render(<TextView text="Heading" as="h1" tone="muted" />);
    expect(screen.getByRole("heading", { name: "Heading" })).toBeVisible();
    rerender(<TextView text="Body copy" as="p" tone="destructive" />);
    expect(screen.getByText("Body copy")).toBeVisible();
    // Markup-looking text stays text.
    rerender(<TextView text="<script>alert(1)</script>" />);
    expect(screen.getByText("<script>alert(1)</script>")).toBeVisible();
    expect(document.querySelector("script")).toBeNull();
  });

  it("Metric shows value, delta, and an accessible trend", () => {
    render(<MetricCard label="Artifacts" value="12" delta="-1" trend="down" />);
    expect(screen.getByText("Artifacts")).toBeVisible();
    expect(screen.getByText("12")).toBeVisible();
    expect(screen.getByText(/trend down/)).toBeInTheDocument();
  });

  it("Badge, Progress (clamped), and Callout tones render with roles", () => {
    const { rerender } = render(<BadgeView label="Live" tone="outline" />);
    expect(screen.getByText("Live")).toBeVisible();

    rerender(<ProgressView value={150} max={100} label="Loading" />);
    const bar = screen.getByRole("progressbar", { name: "Loading" });
    expect(bar).toHaveAttribute("aria-valuenow", "100");
    expect(bar).toHaveAttribute("aria-valuetext", "100%");

    rerender(<CalloutView tone="error" title="Failed" text="Something broke" />);
    expect(screen.getByRole("alert")).toHaveTextContent("Something broke");
  });

  it("layout components compose through the Renderer (Stack/Grid/Card)", () => {
    const source = [
      'root = Stack([card], "md")',
      'card = Card([body, badge, progress], "Summary", "All systems")',
      'body = Metric("Users", "42", "+2", "up")',
      'badge = Badge("Live", "default")',
      'progress = Progress(75, 100, "Loading")',
    ].join("\n");
    render(<GenerativeMessage response={source} isStreaming={false} messageId={MESSAGE_ID} throttleMs={0} />);

    expect(screen.getByText("Summary")).toBeVisible();
    expect(screen.getByText("All systems")).toBeVisible();
    expect(screen.getByText("42")).toBeVisible();
    expect(screen.getByText("Live")).toBeVisible();
    expect(screen.getByRole("progressbar", { name: "Loading" })).toBeVisible();
  });
});

describe("GUI-05 invalid props are rejected by the schema before render", () => {
  it("rejects invalid prop values across the component schemas", () => {
    expect(() => TextPropsSchema.parse({ text: "x", as: "div" })).toThrow();
    expect(() => TextPropsSchema.parse({ text: "x", tone: "loud" })).toThrow();
    expect(() => ChartPropsSchema.parse({ kind: "bar", x: [], series: [], height: 481 })).toThrow();
  });

  it("an invalid Chart kind in Lang degrades to the error fallback", () => {
    const source = [
      'root = Stack([chart], "md")',
      'chart = Chart("pie", ["A"], [{name: "S", values: [1]}], 240)',
    ].join("\n");
    render(<GenerativeMessage response={source} isStreaming={false} messageId={MESSAGE_ID} throttleMs={0} />);
    expect(screen.getByTestId("openui-error-fallback")).toBeVisible();
  });
});
