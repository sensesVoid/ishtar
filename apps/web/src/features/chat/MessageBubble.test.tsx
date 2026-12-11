import { describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";

import { MessageBubble } from "@/features/chat/MessageBubble";
import type { ChatMessage } from "@/features/chat/types";
import { REGISTRY_HASH } from "@/features/openui/library";
import { server } from "@/test/server";

const SESSION_ID = "0192f0c0-0000-7000-8000-0000000000aa";
const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000b1";

function makeMessage(overrides: Partial<ChatMessage>): ChatMessage {
  return {
    id: MESSAGE_ID,
    session_id: SESSION_ID,
    opencode_message_id: "msg_asst_1",
    role: "assistant",
    status: "completed",
    model_provider: "opencode",
    model_id: "gpt-5",
    attempt: 1,
    output_mode: "text",
    content: {},
    created_at: "2026-12-07T10:00:00Z",
    parts: [],
    ...overrides,
  };
}

describe("MessageBubble markdown", () => {
  it("renders GFM tables and syntax-highlighted code blocks", () => {
    const text = [
      "| Model | Context |",
      "| --- | --- |",
      "| GPT-5 | 400k |",
      "",
      "```ts",
      "export const answer = 42;",
      "```",
    ].join("\n");

    const { container } = render(
      <MessageBubble
        message={makeMessage({
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c1",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "text",
              content: { text, status: "completed" },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
      />,
    );

    const table = screen.getByRole("table");
    expect(table).toBeVisible();
    expect(screen.getByRole("cell", { name: "GPT-5" })).toBeVisible();
    expect(screen.getByRole("cell", { name: "400k" })).toBeVisible();
    // rehype-highlight wraps tokens in spans (the hljs classes prove the
    // highlighting ran); the block's text content is the code.
    const code = container.querySelector("code.hljs");
    expect(code).not.toBeNull();
    expect(code?.textContent).toContain("export const answer = 42;");
  });

  it("renders reasoning and tool parts in collapsible cards", async () => {
    const user = userEvent.setup();
    render(
      <MessageBubble
        message={makeMessage({
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c2",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "reasoning",
              content: { text: "Checking the file first.", status: "completed" },
              created_at: "2026-12-07T10:00:00Z",
            },
            {
              id: "0192f0c0-0000-7000-8000-0000000000c3",
              message_id: MESSAGE_ID,
              ordinal: 1,
              part_type: "tool",
              content: {
                name: "read",
                input: { path: "README.md" },
                output: "file contents",
                status: "completed",
              },
              created_at: "2026-12-07T10:00:01Z",
            },
          ],
        })}
      />,
    );

    expect(screen.getByTestId("reasoning-card")).toBeInTheDocument();
    expect(screen.getByText(/Reasoning/)).toBeVisible();
    // Collapsed by default; expanding the card reveals the reasoning text.
    await user.click(screen.getByText(/Reasoning/));
    expect(screen.getByText("Checking the file first.")).toBeVisible();

    const toolCard = screen.getByTestId("tool-call-card");
    expect(toolCard).toBeVisible();
    expect(screen.getByText("read")).toBeVisible();
    // Collapsed by default: output hidden until expanded.
    expect(screen.queryByText("file contents")).toBeNull();
    await user.click(screen.getByRole("button", { name: /read/ }));
    expect(screen.getByText("file contents")).toBeVisible();
    expect(screen.getByText(/README\.md/)).toBeVisible();
  });

  it("renders a persisted openui part through the streaming renderer (GUI-03)", () => {
    const source = [
      'root = Stack([title, m], "md")',
      'title = Text("Generated dashboard", "h1", "default")',
      'm = Metric("Projects", "3")',
    ].join("\n");

    render(
      <MessageBubble
        message={makeMessage({
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c7",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "openui",
              content: { text: source, status: "completed" },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
      />,
    );

    expect(screen.getByTestId("openui-part")).toBeVisible();
    expect(screen.getByText("Generated dashboard")).toBeVisible();
    expect(screen.getByText("Projects")).toBeVisible();
    expect(
      screen.queryByText("Generated interface (OpenUI arrives in Phase 2)."),
    ).toBeNull();
  });

  it("shows the older-registry banner on hash mismatch but still renders (GUI-06)", () => {
    const source = [
      'root = Stack([title], "md")',
      'title = Text("Legacy dashboard", "h1", "default")',
    ].join("\n");

    render(
      <MessageBubble
        message={makeMessage({
          output_mode: "openui",
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c8",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "openui",
              content: { text: source, status: "completed" },
              metadata: {
                registry_hash:
                  "sha256:0000000000000000000000000000000000000000000000000000000000000000",
                parse_status: "ok",
              },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
      />,
    );

    const banner = screen.getByTestId("openui-registry-mismatch");
    expect(banner).toBeVisible();
    expect(banner).toHaveTextContent(/generated with an older registry/i);
    expect(screen.getByText("Legacy dashboard")).toBeVisible();
  });

  it("replays a stored parse error as the fallback with the source (GUI-06)", async () => {
    const user = userEvent.setup();
    const source = ['root = Stack([x], "md")', 'x = Widget("hi")'].join("\n");

    render(
      <MessageBubble
        message={makeMessage({
          output_mode: "openui",
          status: "failed",
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c9",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "openui",
              content: { text: source, status: "completed" },
              metadata: {
                registry_hash: REGISTRY_HASH,
                parse_status: "error",
                error: "unknown component Widget at $.root.children[0]",
              },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
      />,
    );

    const fallback = screen.getByTestId("openui-error-fallback");
    expect(fallback).toBeVisible();
    expect(fallback).toHaveTextContent(/unknown component Widget/);
    await user.click(screen.getByText("Show source"));
    expect(screen.getByTestId("openui-source-text").textContent).toBe(source);
  });

  it("reports a fresh client parse failure best-effort (GUI-06)", async () => {
    const bodies: unknown[] = [];
    server.use(
      http.patch("/api/v1/messages/:id/parts/:partId", async ({ request }) => {
        bodies.push(await request.json());
        return HttpResponse.json({
          id: "0192f0c0-0000-7000-8000-0000000000ca",
          message_id: MESSAGE_ID,
          ordinal: 0,
          part_type: "openui",
          content: {},
          metadata: {},
          created_at: "2026-12-07T10:00:00Z",
        });
      }),
    );
    const source = ['root = Stack([x], "md")', 'x = Widget("hi")'].join("\n");

    render(
      <MessageBubble
        message={makeMessage({
          output_mode: "openui",
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000ca",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "openui",
              content: { text: source, status: "completed" },
              metadata: { registry_hash: REGISTRY_HASH },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
      />,
    );

    expect(await screen.findByTestId("openui-error-fallback")).toBeVisible();
    await waitFor(() => expect(bodies.length).toBeGreaterThan(0));
    expect(bodies[0]).toMatchObject({ parse_status: "error" });
    expect(JSON.stringify(bodies[0])).toContain("Widget");
  });

  it("shows the streaming caret and an error part with retry", async () => {
    const user = userEvent.setup();
    const onRetry = vi.fn();
    const { rerender } = render(
      <MessageBubble
        message={makeMessage({
          status: "streaming",
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c4",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "text",
              content: { text: "working", status: "streaming" },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
        onRetry={onRetry}
      />,
    );
    expect(screen.getByTestId("streaming-caret")).toBeVisible();

    rerender(
      <MessageBubble
        message={makeMessage({
          status: "failed",
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c5",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "error",
              content: { error: "model exploded" },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
        onRetry={onRetry}
      />,
    );

    expect(screen.getByTestId("error-part")).toBeVisible();
    expect(screen.getByText("model exploded")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Retry" }));
    expect(onRetry).toHaveBeenCalledTimes(1);
    expect(onRetry.mock.calls[0][0].id).toBe(MESSAGE_ID);
  });

  it("renders a persisted structured error part with its stable code (COR-07)", () => {
    const onRetry = vi.fn();
    render(
      <MessageBubble
        message={makeMessage({
          status: "failed",
          parts: [
            {
              id: "0192f0c0-0000-7000-8000-0000000000c6",
              message_id: MESSAGE_ID,
              ordinal: 0,
              part_type: "error",
              content: {
                error: "model gateway rate limited: slow down",
                code: "rate_limited",
                message: "model gateway rate limited: slow down",
                retry_after: "7",
                reason: "failed",
                status: "failed",
              },
              created_at: "2026-12-07T10:00:00Z",
            },
          ],
        })}
        onRetry={onRetry}
      />,
    );

    const part = screen.getByTestId("error-part");
    expect(part).toBeVisible();
    expect(part).toHaveTextContent(/rate-limiting/);
    expect(part).toHaveTextContent(/Try again in 7 seconds/);
    expect(part).toHaveTextContent("rate_limited");
  });
});

describe("Message deletion", () => {
  it("offers per-message delete for completed messages", async () => {
    const user = userEvent.setup();
    const onDelete = vi.fn();
    const message = makeMessage({ id: MESSAGE_ID, status: "completed" });
    render(<MessageBubble message={message} onDelete={onDelete} />);

    await user.click(screen.getByRole("button", { name: "Delete message" }));

    expect(onDelete).toHaveBeenCalledWith(message);
  });

  it("does not offer delete while streaming", () => {
    render(<MessageBubble message={makeMessage({ status: "streaming" })} onDelete={vi.fn()} />);
    expect(screen.queryByRole("button", { name: "Delete message" })).not.toBeInTheDocument();
  });
});
