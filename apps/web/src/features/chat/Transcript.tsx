import { useEffect, useRef } from "react";
import { MessagesSquare } from "lucide-react";

import { Button } from "@/components/ui/button";

import { MessageBubble } from "@/features/chat/MessageBubble";
import type { ChatMessage } from "@/features/chat/types";

export interface TranscriptProps {
  messages: ChatMessage[];
  loading: boolean;
  error: boolean;
  /** No session is selected at all (distinct from an empty session). */
  hasSession: boolean;
  onRetry: (message: ChatMessage) => void;
  retryPending?: boolean;
  onDelete?: (message: ChatMessage) => void;
  onRefetch?: () => void;
}

/**
 * The centre transcript region (COR-04) with explicit empty, loading and
 * provider-error states. Follows new messages and streamed deltas by
 * scrolling to the bottom as the list grows.
 */
export function Transcript({
  messages,
  loading,
  error,
  hasSession,
  onRetry,
  retryPending = false,
  onDelete,
  onRefetch,
}: TranscriptProps) {
  const bottomRef = useRef<HTMLDivElement>(null);

  useEffect(() => {
    const element = bottomRef.current;
    if (element && typeof element.scrollIntoView === "function") {
      try {
        element.scrollIntoView({ block: "end" });
      } catch {
        // Scrolling is a nicety; jsdom reports it as not implemented.
      }
    }
  }, [messages]);

  if (!hasSession) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 p-6 text-center">
        <MessagesSquare className="h-10 w-10 text-muted-foreground" />
        <div>
          <h2 className="font-semibold">No session selected</h2>
          <p className="text-sm text-muted-foreground">
            Pick a session on the left, or start a new one, to begin chatting.
          </p>
        </div>
      </div>
    );
  }

  if (loading) {
    return (
      <div className="p-6" role="status">
        <p className="text-sm text-muted-foreground">Loading transcript…</p>
      </div>
    );
  }

  if (error) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 p-6 text-center">
        <div role="alert">
          <h2 className="font-semibold">Could not load this transcript</h2>
          <p className="text-sm text-muted-foreground">
            The chat service did not return the messages. Check the API and try
            again.
          </p>
        </div>
        {onRefetch ? (
          <Button type="button" variant="outline" onClick={onRefetch}>
            Retry loading
          </Button>
        ) : null}
      </div>
    );
  }

  if (messages.length === 0) {
    return (
      <div className="flex h-full flex-col items-center justify-center gap-3 p-6 text-center">
        <MessagesSquare className="h-10 w-10 text-muted-foreground" />
        <div>
          <h2 className="font-semibold">No messages yet</h2>
          <p className="text-sm text-muted-foreground">
            Send the first message below to start this conversation.
          </p>
        </div>
      </div>
    );
  }

  return (
    <div className="space-y-5 p-4" data-testid="transcript">
      {messages.map((message) => (
        <MessageBubble
          key={message.id}
          message={message}
          onRetry={onRetry}
          retryPending={retryPending}
          onDelete={onDelete}
        />
      ))}
      <div ref={bottomRef} />
    </div>
  );
}
