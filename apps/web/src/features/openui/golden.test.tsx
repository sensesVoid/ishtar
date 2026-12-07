import { existsSync, readFileSync } from "node:fs";
import { join } from "node:path";

import { render, screen } from "@testing-library/react";
import { describe, expect, it } from "vitest";

import { GenerativeMessage } from "./GenerativeMessage";
import { REGISTRY_HASH } from "./library";

/**
 * GUI-06 golden tests: the committed fixtures in
 * `contracts/openui/fixtures/` (validated server-side by
 * `crates/ishtar-openui/tests/golden_fixtures.rs`) render to pinned DOM
 * snapshots in `__snapshots__/`. Update with
 * `pnpm --filter web test golden -u` and review the diff like code —
 * see `contracts/openui/fixtures/README.md`.
 *
 * Chart snapshots target the chart container/`figcaption`, never canvas
 * pixels: ECharts internals are stripped before snapshotting.
 */
function readFixture(name: string): string {
  // Vitest runs with the web package as cwd; tolerate a repo-root cwd too.
  const candidates = [
    join(process.cwd(), "..", "..", "contracts", "openui", "fixtures", name),
    join(process.cwd(), "contracts", "openui", "fixtures", name),
  ];
  const path = candidates.find((candidate) => existsSync(candidate));
  if (!path) {
    throw new Error(`golden fixture ${name} not found (tried ${candidates.join(", ")})`);
  }
  return readFileSync(path, "utf8").trim();
}

const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000d1";

function snapshotDom(container: HTMLElement): string {
  const root = container.querySelector('[data-testid="generative-message"]');
  if (!root) {
    throw new Error("generative-message root not rendered");
  }
  // Determinism: drop canvas/ECharts internals (volatile attributes and
  // sizes); the container + figcaption are the chart's stable contract.
  root.querySelectorAll("canvas").forEach((node) => node.remove());
  const chart = root.querySelector('[data-testid="openui-chart"]');
  if (chart) {
    for (const attr of [...chart.attributes]) {
      if (!["data-testid", "role", "aria-label", "style"].includes(attr.name)) {
        chart.removeAttribute(attr.name);
      }
    }
    chart.replaceChildren();
  }
  return root.outerHTML;
}

describe("GUI-06 golden fixtures", () => {
  it("dashboard fixture renders the pinned interactive DOM", () => {
    const source = readFixture("dashboard.openui");
    const { container } = render(
      <GenerativeMessage
        response={source}
        isStreaming={false}
        messageId={MESSAGE_ID}
        registryHash={REGISTRY_HASH}
      />,
    );

    expect(screen.getByText("Project overview")).toBeVisible();
    expect(screen.getByText("Projects")).toBeVisible();
    expect(screen.getByText("plan.md")).toBeVisible();
    expect(screen.getByTestId("openui-chart")).toBeInTheDocument();
    expect(container.querySelector("figcaption")).toHaveTextContent("count");
    expect(screen.queryByTestId("openui-registry-mismatch")).toBeNull();
    expect(snapshotDom(container)).toMatchSnapshot("dashboard.openui");
  });

  it("table fixture renders the pinned interactive DOM", () => {
    const source = readFixture("table.openui");
    const { container } = render(
      <GenerativeMessage response={source} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    expect(screen.getByText("Regions")).toBeVisible();
    expect(screen.getByText("alpha")).toBeVisible();
    expect(screen.getByLabelText("Filter value")).toBeVisible();
    expect(snapshotDom(container)).toMatchSnapshot("table.openui");
  });

  it("form fixture renders the pinned interactive DOM", () => {
    const source = readFixture("form.openui");
    const { container } = render(
      <GenerativeMessage response={source} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    expect(screen.getByText("Confirm the details below.")).toBeVisible();
    expect(screen.getByLabelText("Title *")).toBeVisible();
    expect(container.querySelector('input[name="title"]')).not.toBeNull();
    expect(snapshotDom(container)).toMatchSnapshot("form.openui");
  });

  it("a malformed fixture shows the error callout and the exact source", async () => {
    const malformed = ['root = Stack([title], "md")', "title = Text("].join("\n");
    render(
      <GenerativeMessage response={malformed} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    const fallback = await screen.findByTestId("openui-error-fallback");
    expect(fallback).toBeVisible();
    expect(fallback).toHaveTextContent(/could not be displayed/i);
  });
});
