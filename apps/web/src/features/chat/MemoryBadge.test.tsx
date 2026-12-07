import { describe, expect, it } from "vitest";
import { render, screen } from "@testing-library/react";

import { MemoryBadge, memoryBadgeState } from "@/features/chat/MemoryBadge";
import { MessageBubble } from "@/features/chat/MessageBubble";
import type { ChatMessage } from "@/features/chat/types";

const SESSION_ID = "0192f0c0-0000-7000-8000-0000000000aa";
const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000b1";
const RETRIEVAL_ID = "0192f0c0-0000-7000-8000-0000000000d1";

function makeUserMessage(metadata: unknown): ChatMessage {
  return {
    id: MESSAGE_ID,
    session_id: SESSION_ID,
    opencode_message_id: "msg_user_1",
    role: "user",
    status: "completed",
    model_provider: "opencode",
    model_id: "gpt-5",
    attempt: 1,
    output_mode: "text",
    content: { text: "what time is lunch?" },
    metadata,
    created_at: "2026-12-07T10:00:00Z",
    parts: [
      {
        id: "0192f0c0-0000-7000-8000-0000000000c1",
        message_id: MESSAGE_ID,
        ordinal: 0,
        part_type: "text",
        content: { text: "what time is lunch?", status: "completed" },
        created_at: "2026-12-07T10:00:00Z",
      },
    ],
  };
}

describe("memoryBadgeState", () => {
  it("is null for absent or malformed metadata", () => {
    expect(memoryBadgeState(undefined)).toBeNull();
    expect(memoryBadgeState(null)).toBeNull();
    expect(memoryBadgeState("unavailable")).toBeNull();
    expect(memoryBadgeState({})).toBeNull();
    // An empty recall still links a retrieval id but shows no badge.
    expect(
      memoryBadgeState({ memory_retrieval_id: RETRIEVAL_ID, memory_count: 0 }),
    ).toBeNull();
  });

  it("reads unavailable, retrieved, and degraded outcomes", () => {
    expect(memoryBadgeState({ memory: "unavailable" })).toEqual({ kind: "unavailable" });
    expect(
      memoryBadgeState({
        memory_retrieval_id: RETRIEVAL_ID,
        memory_count: 3,
        memory_tokens: 42,
      }),
    ).toEqual({ kind: "retrieved", retrievalId: RETRIEVAL_ID, count: 3 });
    expect(
      memoryBadgeState({
        memory_retrieval_id: RETRIEVAL_ID,
        memory_count: 1,
        memory_degraded: true,
      }),
    ).toEqual({ kind: "degraded", retrievalId: RETRIEVAL_ID, count: 1 });
  });
});

describe("MemoryBadge", () => {
  it("renders nothing without provenance metadata", () => {
    const { container } = render(<MemoryBadge metadata={{}} />);
    expect(container).toBeEmptyDOMElement();
  });

  it("shows Memory unavailable for the unavailable marker", () => {
    render(<MemoryBadge metadata={{ memory: "unavailable" }} />);
    const badge = screen.getByTestId("memory-unavailable-badge");
    expect(badge).toBeVisible();
    expect(badge).toHaveTextContent(/memory unavailable/i);
  });

  it("shows the item count and retrieval id for a successful recall", () => {
    render(
      <MemoryBadge
        metadata={{ memory_retrieval_id: RETRIEVAL_ID, memory_count: 3, memory_tokens: 42 }}
      />,
    );
    const badge = screen.getByTestId("memory-retrieved-badge");
    expect(badge).toHaveTextContent("Memory · 3");
    expect(badge).toHaveAttribute("title", `Retrieval ${RETRIEVAL_ID}`);
  });

  it("shows Memory degraded when a scope degraded", () => {
    render(
      <MemoryBadge
        metadata={{
          memory_retrieval_id: RETRIEVAL_ID,
          memory_count: 1,
          memory_degraded: true,
        }}
      />,
    );
    expect(screen.getByTestId("memory-degraded-badge")).toHaveTextContent(/memory degraded/i);
  });
});

describe("MessageBubble memory provenance", () => {
  it("renders the unavailable badge on the user turn", () => {
    render(<MessageBubble message={makeUserMessage({ memory: "unavailable" })} />);
    expect(screen.getByTestId("memory-unavailable-badge")).toBeVisible();
    // The stored user text is the original — no memory block leaks in.
    expect(screen.getByTestId("message-text")).toHaveTextContent("what time is lunch?");
  });

  it("renders the retrieved badge on the user turn", () => {
    render(
      <MessageBubble
        message={makeUserMessage({
          memory_retrieval_id: RETRIEVAL_ID,
          memory_count: 2,
          memory_tokens: 17,
        })}
      />,
    );
    expect(screen.getByTestId("memory-retrieved-badge")).toHaveTextContent("Memory · 2");
  });
});
