import { act, render, renderHook, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";

import {
  GenerativeMessage,
  openUiResponseFromContent,
} from "./GenerativeMessage";
import { OpenUiBoundary } from "./OpenUiBoundary";
import {
  useOpenUiDeltaAccumulator,
  useOpenUiStream,
} from "./use-openui-stream";

const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000d1";

const dashboard = [
  'root = Stack([title, metrics, table], "md")',
  'title = Text("Project overview", "h1", "default")',
  'metrics = Grid([m1, m2], 2, "md")',
  'm1 = Metric("Projects", "3", "+1", "up")',
  'm2 = Metric("Artifacts", "12")',
  'table = DataTable("artifacts", [{key: "name", label: "Name"}, {key: "size", label: "Size", format: "number"}], [{name: "plan.md", size: 120}, {name: "notes.md", size: 40}])',
].join("\n");

const formExample = [
  'root = Stack([note, form], "md")',
  'note = Callout("info", "Review", "Confirm the details below.")',
  'form = Form("project-form", [{name: "title", label: "Title", kind: "text", required: true}])',
].join("\n");

const unknownComponent = [
  'root = Stack([x], "md")',
  'x = Widget("hi")',
].join("\n");

const malformed = ['root = Stack([title], "md")', "title = Text("].join("\n");

describe("GUI-03 GenerativeMessage rendering", () => {
  it("renders a complete dashboard sample (title, metrics, table)", () => {
    render(
      <GenerativeMessage response={dashboard} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    expect(screen.getByText("Project overview")).toBeVisible();
    expect(screen.getByText("Projects")).toBeVisible();
    expect(screen.getByText("Artifacts")).toBeVisible();
    expect(screen.getByText("plan.md")).toBeVisible();
    expect(screen.getByText("notes.md")).toBeVisible();
    expect(screen.queryByTestId("openui-error-fallback")).toBeNull();
    expect(screen.queryByTestId("openui-render-error")).toBeNull();
  });

  it("renders the completed form example", () => {
    const { container } = render(
      <GenerativeMessage response={formExample} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    expect(screen.getByText("Confirm the details below.")).toBeVisible();
    expect(screen.getByText("Title *")).toBeVisible();
    expect(container.querySelector('input[name="title"]')).not.toBeNull();
  });

  it("feeding the same sample in three chunks produces the same final tree", () => {
    const single = render(
      <GenerativeMessage
        response={dashboard}
        isStreaming={false}
        messageId={MESSAGE_ID}
        throttleMs={0}
      />,
    );
    const singleHtml = single.container
      .querySelector('[data-testid="generative-message"]')
      ?.innerHTML;
    single.unmount();

    const lines = dashboard.split("\n");
    const chunk1 = lines.slice(0, 2).join("\n");
    const chunk2 = lines.slice(0, 4).join("\n");

    const chunked = render(
      <GenerativeMessage
        response={chunk1}
        isStreaming
        messageId={MESSAGE_ID}
        throttleMs={0}
      />,
    );
    // Progressive: the title already renders from the partial source.
    expect(screen.getByText("Project overview")).toBeVisible();

    chunked.rerender(
      <GenerativeMessage
        response={chunk2}
        isStreaming
        messageId={MESSAGE_ID}
        throttleMs={0}
      />,
    );
    expect(screen.getByText("Projects")).toBeVisible();

    chunked.rerender(
      <GenerativeMessage
        response={dashboard}
        isStreaming={false}
        messageId={MESSAGE_ID}
        throttleMs={0}
      />,
    );

    expect(
      chunked.container.querySelector('[data-testid="generative-message"]')?.innerHTML,
    ).toBe(singleHtml);
    expect(screen.getByText("plan.md")).toBeVisible();
  });

  it("a malformed chunk mid-stream does not crash; the final error callout appears at stream end", () => {
    const { rerender } = render(
      <GenerativeMessage response={malformed} isStreaming messageId={MESSAGE_ID} />,
    );

    // Held while streaming: no fatal fallback, transcript wrapper survives.
    expect(screen.getByTestId("generative-message")).toBeInTheDocument();
    expect(screen.queryByTestId("openui-error-fallback")).toBeNull();

    rerender(
      <GenerativeMessage response={malformed} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    const fallback = screen.getByTestId("openui-error-fallback");
    expect(fallback).toBeVisible();
    expect(fallback).toHaveTextContent(/could not be displayed/i);
  });

  it("an unknown component renders the error fallback instead of crashing", () => {
    render(
      <GenerativeMessage response={unknownComponent} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    const fallback = screen.getByTestId("openui-error-fallback");
    expect(fallback).toBeVisible();
    expect(fallback).toHaveTextContent(/could not be displayed/i);
    expect(fallback).toHaveTextContent(/Widget/);
  });

  it("reports final parse errors structurally with the message id and exact source", () => {
    const onError = vi.fn();
    render(
      <GenerativeMessage
        response={unknownComponent}
        isStreaming={false}
        messageId={MESSAGE_ID}
        onError={onError}
      />,
    );

    expect(onError).toHaveBeenCalled();
    const report = onError.mock.calls.at(-1)?.[0];
    expect(report).toMatchObject({ messageId: MESSAGE_ID, source: unknownComponent });
    expect(report.errors[0]).toMatchObject({
      code: "unknown-component",
      component: "Widget",
    });
  });

  it("shows the exact response behind the source disclosure", async () => {
    const user = userEvent.setup();
    render(
      <GenerativeMessage response={dashboard} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    await user.click(screen.getByText("Show source"));

    const source = screen.getByTestId("openui-source-text");
    expect(source.textContent).toBe(dashboard);
  });

  it("the error fallback also exposes the source behind Show source", async () => {
    const user = userEvent.setup();
    render(
      <GenerativeMessage response={unknownComponent} isStreaming={false} messageId={MESSAGE_ID} />,
    );

    await user.click(screen.getByText("Show source"));

    expect(screen.getByTestId("openui-source-text").textContent).toBe(unknownComponent);
  });
});

describe("GUI-03 OpenUiBoundary", () => {
  it("catches a throwing component, reports a structured error, and keeps siblings alive", () => {
    const consoleError = vi.spyOn(console, "error").mockImplementation(() => {});
    const onError = vi.fn();
    function Bomb(): never {
      throw new Error("boom from component");
    }

    try {
      render(
        <div>
          <p>before</p>
          <OpenUiBoundary messageId={MESSAGE_ID} source={dashboard} onError={onError}>
            <Bomb />
          </OpenUiBoundary>
          <p>after</p>
        </div>,
      );

      // The boundary never takes down the surrounding transcript.
      expect(screen.getByText("before")).toBeVisible();
      expect(screen.getByText("after")).toBeVisible();

      const fallback = screen.getByTestId("openui-render-error");
      expect(fallback).toBeVisible();
      expect(fallback).toHaveTextContent(/boom from component/);

      expect(onError).toHaveBeenCalledWith(
        expect.objectContaining({ messageId: MESSAGE_ID, message: "boom from component" }),
      );
    } finally {
      consoleError.mockRestore();
    }
  });
});

describe("GUI-03 useOpenUiStream throttling", () => {
  it("holds rapid streaming updates, flushes on the trailing edge, and flushes immediately at stream end", () => {
    vi.useFakeTimers();
    try {
      const { result, rerender } = renderHook(
        ({ response, isStreaming }: { response: string; isStreaming: boolean }) =>
          useOpenUiStream(response, { isStreaming, throttleMs: 50 }),
        { initialProps: { response: "a", isStreaming: true } },
      );
      expect(result.current).toBe("a");

      rerender({ response: "ab", isStreaming: true });
      expect(result.current).toBe("a");

      act(() => {
        vi.advanceTimersByTime(50);
      });
      expect(result.current).toBe("ab");

      // Final source flushes synchronously once streaming ends.
      rerender({ response: "abc", isStreaming: true });
      expect(result.current).toBe("ab");
      rerender({ response: "abc", isStreaming: false });
      expect(result.current).toBe("abc");
    } finally {
      vi.useRealTimers();
    }
  });

  it("accumulates openui deltas in order and resets", () => {
    const { result } = renderHook(() => useOpenUiDeltaAccumulator());
    expect(result.current.response).toBe("");

    act(() => result.current.append("root = Stack("));
    act(() => result.current.append("[title])"));

    expect(result.current.response).toBe("root = Stack([title])");

    act(() => result.current.reset("fresh"));
    expect(result.current.response).toBe("fresh");
  });
});

describe("GUI-03 openui part content extraction", () => {
  it("reads the OpenUI source from the content shapes parts carry", () => {
    expect(openUiResponseFromContent("root = Stack([])")).toBe("root = Stack([])");
    expect(openUiResponseFromContent({ text: "from-text" })).toBe("from-text");
    expect(openUiResponseFromContent({ response: "from-response" })).toBe("from-response");
    expect(openUiResponseFromContent({ source: "from-source" })).toBe("from-source");
    expect(openUiResponseFromContent({ raw: "from-raw" })).toBe("from-raw");
    expect(openUiResponseFromContent({ status: "streaming" })).toBe("");
    expect(openUiResponseFromContent(null)).toBe("");
    expect(openUiResponseFromContent(42)).toBe("");
  });
});
