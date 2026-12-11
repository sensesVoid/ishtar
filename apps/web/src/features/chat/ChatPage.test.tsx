import { describe, expect, it, vi } from "vitest";
import { act, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { http, HttpResponse } from "msw";
import { Route, Routes } from "react-router-dom";

import { ChatPage } from "@/features/chat/ChatPage";
import { emitTestEvent } from "@/test/mock-event-source";
import { renderWithProviders } from "@/test/render";
import { server } from "@/test/server";
import type { ChatMessage, Session } from "@/features/chat/types";

const SESSION_ID = "0192f0c0-0000-7000-8000-0000000000aa";
const PART_ID = "0192f0c0-0000-7000-8000-0000000000c1";

const session: Session = {
  id: SESSION_ID,
  project_id: null,
  title: "Atlas chat",
  opencode_session_id: "ses_fake_1",
  model_provider: "opencode",
  model_id: "gpt-5",
  status: "active",
  metadata: {},
  last_error: null,
  last_message_at: null,
  created_at: "2026-12-07T09:00:00Z",
  updated_at: "2026-12-07T09:00:00Z",
  archived_at: null,
};

interface FakeChat {
  transcript: ChatMessage[];
  prompts: Array<Record<string, unknown>>;
  interrupts: string[];
  retries: string[];
  deleted: string[];
  failNextPrompt: boolean;
  /** One-shot structured COR-07 failure for the next prompt. */
  nextPromptError: { status: number; code: string; message: string; retryAfter?: string } | null;
  turn: number;
}

function userMessage(id: string, text: string): ChatMessage {
  return {
    id,
    session_id: SESSION_ID,
    opencode_message_id: null,
    role: "user",
    status: "completed",
    model_provider: null,
    model_id: null,
    attempt: 1,
    output_mode: "text",
    content: { text },
    created_at: "2026-12-07T10:00:00Z",
    parts: [
      {
        id: PART_ID,
        message_id: id,
        ordinal: 0,
        part_type: "text",
        content: { text, status: "completed" },
        created_at: "2026-12-07T10:00:00Z",
      },
    ],
  };
}

function assistantMessage(id: string, attempt: number): ChatMessage {
  return {
    id,
    session_id: SESSION_ID,
    opencode_message_id: null,
    role: "assistant",
    status: "streaming",
    model_provider: "opencode",
    model_id: "gpt-5",
    attempt,
    output_mode: "text",
    content: {},
    created_at: "2026-12-07T10:00:01Z",
    parts: [],
  };
}

/**
 * Install a stateful fake of the COR-02/COR-03 HTTP API. The store is
 * mutated the way the real backend would (prompt persists user +
 * streaming placeholder, retry appends attempt 2), and the SSE emit
 * helpers below mirror the persisted deltas so terminal refetches agree
 * with the optimistic delta appends.
 */
function installFake(): FakeChat {
  const fake: FakeChat = {
    transcript: [],
    prompts: [],
    interrupts: [],
    retries: [],
    deleted: [],
    failNextPrompt: false,
    nextPromptError: null,
    turn: 0,
  };

  server.use(
    http.get("/api/v1/sessions", () =>
      HttpResponse.json({ items: [session], next_cursor: null }),
    ),
    http.get(`/api/v1/sessions/${SESSION_ID}`, () => HttpResponse.json(session)),
    http.get("/api/v1/models", () =>
      HttpResponse.json({
        items: [
          {
            provider_id: "opencode",
            model_id: "gpt-5",
            name: "GPT-5",
            tools: true,
            context_limit: 400_000,
            output_limit: 128_000,
            enabled: true,
          },
        ],
        providers: [
          { id: "opencode", name: "OpenCode", activation: "enabled", model_count: 1 },
        ],
      }),
    ),
    http.get(`/api/v1/sessions/${SESSION_ID}/messages`, () =>
      HttpResponse.json({ items: fake.transcript, next_cursor: null }),
    ),
    http.post(`/api/v1/sessions/${SESSION_ID}/messages`, async ({ request }) => {
      const body = (await request.json()) as Record<string, unknown>;
      fake.prompts.push(body);
      if (fake.nextPromptError) {
        const failure = fake.nextPromptError;
        fake.nextPromptError = null;
        return HttpResponse.json(
          {
            error: {
              code: failure.code,
              message: failure.message,
              details: failure.retryAfter ? { retry_after: failure.retryAfter } : {},
              request_id: "req-cor07",
            },
          },
          {
            status: failure.status,
            headers: failure.retryAfter ? { "Retry-After": failure.retryAfter } : undefined,
          },
        );
      }
      if (fake.failNextPrompt) {
        fake.failNextPrompt = false;
        return HttpResponse.json(
          {
            error: {
              code: "bad_gateway",
              message: "model gateway upstream error 502: upstream unavailable",
              details: {},
              request_id: "req-502",
            },
          },
          { status: 502 },
        );
      }
      fake.turn += 1;
      const userId = `0192f0c0-0000-7000-8000-0000000000b${fake.turn * 2 - 1}`;
      const assistantId = `0192f0c0-0000-7000-8000-0000000000b${fake.turn * 2}`;
      fake.transcript.push(
        userMessage(userId, String(body.text ?? "")),
        assistantMessage(assistantId, 1),
      );
      return HttpResponse.json(
        {
          message_id: userId,
          turn_id: `msg_user_${fake.turn}`,
          assistant_message_id: assistantId,
          session_id: SESSION_ID,
        },
        { status: 202 },
      );
    }),
    http.post(`/api/v1/sessions/${SESSION_ID}/interrupt`, () => {
      fake.interrupts.push(SESSION_ID);
      for (const message of [...fake.transcript].reverse()) {
        if (message.role === "assistant" && message.status === "streaming") {
          message.status = "interrupted";
          break;
        }
      }
      return new HttpResponse(null, { status: 204 });
    }),
    http.delete(`/api/v1/sessions/${SESSION_ID}/messages/:messageId`, ({ params }) => {
      const messageId = String(params.messageId);
      fake.deleted.push(messageId);
      fake.transcript = fake.transcript.filter((message) => message.id !== messageId);
      return new HttpResponse(null, { status: 204 });
    }),
    http.post(`/api/v1/sessions/${SESSION_ID}/retry`, async ({ request }) => {
      const body = (await request.json()) as { message_id: string };
      fake.retries.push(body.message_id);
      fake.turn += 1;
      const userId = `0192f0c0-0000-7000-8000-0000000000b${fake.turn * 2 - 1}`;
      const assistantId = `0192f0c0-0000-7000-8000-0000000000b${fake.turn * 2}`;
      const failed = fake.transcript.find((m) => m.id === body.message_id);
      fake.transcript.push(
        userMessage(userId, "try again please"),
        assistantMessage(assistantId, (failed?.attempt ?? 1) + 1),
      );
      return HttpResponse.json(
        {
          message_id: userId,
          turn_id: `msg_user_${fake.turn}`,
          assistant_message_id: assistantId,
          session_id: SESSION_ID,
        },
        { status: 202 },
      );
    }),
  );
  return fake;
}

function renderChat() {
  return renderWithProviders(
    <Routes>
      <Route path="/chat/:sessionId" element={<ChatPage />} />
    </Routes>,
    { route: `/chat/${SESSION_ID}` },
  );
}

let seq = 0;

/** Zero-padded event id that stays a valid UUID as seq grows past 9. */
function eventId(value: number): string {
  return `0192f0c0-0000-7000-8000-${String(value).padStart(12, "0")}`;
}

async function emitChatEvent(type: string, data: Record<string, unknown>) {
  seq += 1;
  await act(async () => {
    emitTestEvent({
      id: eventId(seq),
      seq,
      type,
      occurred_at: new Date().toISOString(),
      aggregate: { type: "session", id: SESSION_ID },
      data,
    });
  });
}

/** Mirror a delta in the fake store, then broadcast it over SSE. */
async function emitDelta(fake: FakeChat, assistantId: string, delta: string) {
  const message = fake.transcript.find((m) => m.id === assistantId);
  expect(message).toBeDefined();
  const part = message?.parts.find((p) => p.id === PART_ID);
  if (part) {
    const content = part.content as Record<string, unknown>;
    content.text = `${String(content.text ?? "")}${delta}`;
  } else {
    message?.parts.push({
      id: PART_ID,
      message_id: assistantId,
      ordinal: 0,
      part_type: "text",
      content: { text: delta, status: "streaming" },
      created_at: "2026-12-07T10:00:01Z",
    });
  }
  await emitChatEvent("message.delta", {
    message_id: assistantId,
    session_id: SESSION_ID,
    part_id: PART_ID,
    part_type: "text",
    delta,
  });
}

async function emitStarted(assistantId: string, attempt = 1) {
  await emitChatEvent("message.started", {
    message_id: assistantId,
    session_id: SESSION_ID,
    role: "assistant",
    status: "streaming",
    attempt,
    model_provider: "opencode",
    model_id: "gpt-5",
  });
}

async function emitCompleted(fake: FakeChat, assistantId: string) {
  const message = fake.transcript.find((m) => m.id === assistantId);
  if (message) {
    message.status = "completed";
    for (const part of message.parts) {
      (part.content as Record<string, unknown>).status = "completed";
    }
  }
  await emitChatEvent("message.completed", {
    message_id: assistantId,
    session_id: SESSION_ID,
    role: "assistant",
    status: "completed",
    attempt: 1,
    model_provider: "opencode",
    model_id: "gpt-5",
  });
}

async function composer(): Promise<HTMLTextAreaElement> {
  const box = (await screen.findByLabelText("Message")) as HTMLTextAreaElement;
  return box;
}

describe("ChatPage", () => {
  it("sends a message and renders streamed deltas, then completes", async () => {
    const user = userEvent.setup();
    const fake = installFake();
    renderChat();

    // Session loads; empty and connecting states are explicit.
    expect(await screen.findByText("No messages yet")).toBeVisible();
    expect(screen.getByTestId("stream-disconnected")).toHaveTextContent(/connecting/i);

    const box = await composer();
    await user.click(box);
    await user.type(box, "hello");
    await user.keyboard("{Enter}");

    expect(await screen.findByText("hello")).toBeVisible();
    const assistantId = fake.transcript.find((m) => m.role === "assistant")!.id;
    expect(screen.getByTestId("streaming-caret")).toBeVisible();
    // Composer is disabled while streaming.
    expect(box).toBeDisabled();

    await emitStarted(assistantId);
    await emitDelta(fake, assistantId, "Hello ");
    await emitDelta(fake, assistantId, "from ISHTAR");

    expect(await screen.findByText("Hello from ISHTAR")).toBeVisible();
    expect(box).toBeDisabled();

    await emitCompleted(fake, assistantId);
    await waitFor(() =>
      expect(screen.queryByTestId("streaming-caret")).toBeNull(),
    );
    expect(box).toBeEnabled();
    expect(fake.prompts).toEqual([expect.objectContaining({ text: "hello" })]);
  });

  it("Stop interrupts the stream, shows interrupted, and calls the API", async () => {
    const user = userEvent.setup();
    const fake = installFake();
    renderChat();

    const box = await composer();
    await user.click(box);
    await user.type(box, "a long answer please");
    await user.click(screen.getByRole("button", { name: /send message/i }));

    const assistantId = fake.transcript.find((m) => m.role === "assistant")!.id;
    await emitStarted(assistantId);
    await emitDelta(fake, assistantId, "working");
    expect(await screen.findByText("working")).toBeVisible();
    expect(box).toBeDisabled();

    await user.click(screen.getByRole("button", { name: /stop generating/i }));

    expect(await screen.findByText("Interrupted")).toBeVisible();
    expect(screen.queryByTestId("streaming-caret")).toBeNull();
    await waitFor(() => expect(fake.interrupts).toHaveLength(1));
    // The turn is over, so the composer accepts a new message again.
    await waitFor(() => expect(box).toBeEnabled());
  });

  it("Retry creates a visible second attempt and keeps the first intact", async () => {
    const user = userEvent.setup();
    const fake = installFake();
    renderChat();

    const box = await composer();
    await user.click(box);
    await user.type(box, "try again please");
    await user.click(screen.getByRole("button", { name: /send message/i }));

    const firstAssistant = fake.transcript.find((m) => m.role === "assistant")!;
    await emitStarted(firstAssistant.id);
    await emitDelta(fake, firstAssistant.id, "partial");

    // The backend surfaces the failure as a failed message with an error part.
    firstAssistant.status = "failed";
    firstAssistant.parts.push({
      id: "0192f0c0-0000-7000-8000-0000000000c9",
      message_id: firstAssistant.id,
      ordinal: 1,
      part_type: "error",
      content: { error: "boom" },
      created_at: "2026-12-07T10:00:02Z",
    });
    await act(async () => {
      emitTestEvent({
        id: eventId(++seq),
        seq,
        type: "message.failed",
        occurred_at: new Date().toISOString(),
        aggregate: { type: "session", id: SESSION_ID },
        data: {
          message_id: firstAssistant.id,
          session_id: SESSION_ID,
          role: "assistant",
          status: "failed",
          reason: "failed",
        },
      });
    });

    expect(await screen.findByText("boom")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Retry" }));

    expect(await screen.findByText("Attempt 2")).toBeVisible();
    const secondAssistant = fake.transcript.filter((m) => m.role === "assistant")[1];
    expect(secondAssistant.attempt).toBe(2);
    // Attempt 1 remains visible and immutable.
    expect(screen.getByText("partial")).toBeVisible();
    expect(fake.retries).toEqual([firstAssistant.id]);

    await emitStarted(secondAssistant.id, 2);
    await emitDelta(fake, secondAssistant.id, "second try");
    expect(
      await screen.findByText("second try", undefined, { timeout: 3000 }),
    ).toBeVisible();
  });

  it("shows a gateway 502 inline with a retry action that recovers", async () => {
    const user = userEvent.setup();
    const fake = installFake();
    fake.failNextPrompt = true;
    renderChat();

    const box = await composer();
    await user.click(box);
    await user.type(box, "hello gateway");
    await user.click(screen.getByRole("button", { name: /send message/i }));

    const alert = await screen.findByTestId("prompt-error");
    expect(alert).toBeVisible();
    expect(alert).toHaveTextContent(/502/);

    await user.click(screen.getByRole("button", { name: /retry send/i }));

    expect(await screen.findByText("hello gateway")).toBeVisible();
    await waitFor(() => expect(screen.queryByTestId("prompt-error")).toBeNull());
    expect(fake.prompts).toHaveLength(2);
  });

  it("shows provider_unavailable with actionable copy and recovers on retry (COR-07)", async () => {
    const user = userEvent.setup();
    const fake = installFake();
    fake.nextPromptError = {
      status: 503,
      code: "provider_unavailable",
      message: "model gateway unavailable: connection refused",
    };
    renderChat();

    const box = await composer();
    await user.click(box);
    await user.type(box, "hello gateway");
    await user.click(screen.getByRole("button", { name: /send message/i }));

    const alert = await screen.findByTestId("prompt-error");
    expect(alert).toBeVisible();
    expect(alert).toHaveTextContent("provider_unavailable");
    expect(alert).toHaveTextContent(/OpenCode is running/);

    await user.click(screen.getByRole("button", { name: /retry send/i }));
    expect(await screen.findByText("hello gateway")).toBeVisible();
    await waitFor(() => expect(screen.queryByTestId("prompt-error")).toBeNull());
    expect(fake.prompts).toHaveLength(2);
  });

  it("shows rate_limited with the Retry-After hint (COR-07)", async () => {
    const user = userEvent.setup();
    const fake = installFake();
    fake.nextPromptError = {
      status: 429,
      code: "rate_limited",
      message: "model gateway rate limited: slow down",
      retryAfter: "7",
    };
    renderChat();

    const box = await composer();
    await user.click(box);
    await user.type(box, "hello again");
    await user.click(screen.getByRole("button", { name: /send message/i }));

    const alert = await screen.findByTestId("prompt-error");
    expect(alert).toBeVisible();
    expect(alert).toHaveTextContent("rate_limited");
    expect(alert).toHaveTextContent(/Try again in 7 seconds/);
  });

  it("surfaces project context not applied in the inspector (COR-05)", async () => {
    const projectId = "0192f0c0-0000-7000-8000-0000000000a1";
    const failedContextSession: Session = {
      ...session,
      project_id: projectId,
      metadata: {
        project_context: {
          status: "failed",
          project_id: projectId,
          project_name: "Q1 Research",
          error: "model gateway upstream error 502: instructions unavailable",
        },
      },
    };
    installFake();
    server.use(
      http.get("/api/v1/sessions", () =>
        HttpResponse.json({ items: [failedContextSession], next_cursor: null }),
      ),
      http.get(`/api/v1/sessions/${SESSION_ID}`, () =>
        HttpResponse.json(failedContextSession),
      ),
      // The project is absent from the active list (e.g. archived); the
      // inspector falls back to the name recorded in the session metadata.
      http.get("/api/v1/projects", () => HttpResponse.json({ items: [] })),
    );
    renderChat();

    const warning = await screen.findByTestId("project-context-warning");
    expect(warning).toBeVisible();
    expect(warning).toHaveTextContent("project context not applied");
    expect(screen.getByText("Q1 Research")).toBeVisible();
  });

  it("deletes an individual message after confirmation", async () => {
    const fake = installFake();
    const user = userEvent.setup();
    const message = userMessage("0192f0c0-0000-7000-8000-0000000000d1", "old test clutter");
    fake.transcript.push(message);
    const confirmDelete = vi.spyOn(window, "confirm").mockReturnValue(true);
    renderChat();

    expect(await screen.findByText("old test clutter")).toBeVisible();
    await user.click(screen.getByRole("button", { name: "Delete message" }));

    await waitFor(() => expect(screen.queryByText("old test clutter")).not.toBeInTheDocument());
    expect(fake.deleted).toEqual([message.id]);
    expect(confirmDelete).toHaveBeenCalledWith("Delete this message from this conversation?");
    confirmDelete.mockRestore();
  });
});
