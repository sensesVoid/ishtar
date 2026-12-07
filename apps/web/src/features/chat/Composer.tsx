import { useState, type FormEvent, type KeyboardEvent } from "react";
import { Paperclip, Send, Square } from "lucide-react";

import { Button } from "@/components/ui/button";
import { Textarea } from "@/components/ui/textarea";

export interface ComposerProps {
  /** A turn is streaming: the textarea and Send are disabled, Stop is offered. */
  streaming: boolean;
  /** No usable session is selected (missing/failed/archived). */
  disabled?: boolean;
  sendPending?: boolean;
  stopPending?: boolean;
  onSend: (text: string) => void | Promise<void>;
  onStop: () => void | Promise<void>;
}

/**
 * Chat composer (COR-04): Enter sends, Shift+Enter inserts a newline.
 * While the model streams the textarea is disabled and Stop replaces
 * Send; the attachment button is wired up with artifacts in COR-06.
 */
export function Composer({
  streaming,
  disabled = false,
  sendPending = false,
  stopPending = false,
  onSend,
  onStop,
}: ComposerProps) {
  const [text, setText] = useState("");
  // Disabled while streaming, and briefly while a Stop request is in
  // flight so a new prompt cannot race the interrupt.
  const inputDisabled = disabled || streaming || stopPending;

  async function submit() {
    const trimmed = text.trim();
    if (trimmed.length === 0 || inputDisabled || sendPending) {
      return;
    }
    await onSend(trimmed);
    setText("");
  }

  async function handleSubmit(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    await submit();
  }

  function handleKeyDown(event: KeyboardEvent<HTMLTextAreaElement>) {
    if (event.key === "Enter" && !event.shiftKey) {
      event.preventDefault();
      void submit();
    }
  }

  return (
    <form onSubmit={handleSubmit} className="space-y-2" noValidate>
      <div className="flex items-end gap-2">
        <Button
          type="button"
          variant="ghost"
          size="icon"
          disabled
          aria-label="Attach file"
          title="Attachments arrive with artifacts (COR-06)"
        >
          <Paperclip className="h-4 w-4" />
        </Button>
        <Textarea
          value={text}
          onChange={(event) => setText(event.target.value)}
          onKeyDown={handleKeyDown}
          disabled={inputDisabled}
          placeholder={
            disabled
              ? "Select an active session to chat"
              : streaming
                ? "Waiting for the model… press Stop to interrupt"
                : "Message ISHTAR… (Enter sends, Shift+Enter for a new line)"
          }
          aria-label="Message"
          rows={3}
          className="min-h-16 flex-1 resize-y"
        />
        {streaming ? (
          <Button
            type="button"
            variant="destructive"
            disabled={stopPending}
            onClick={() => void onStop()}
            aria-label="Stop generating"
          >
            <Square className="h-4 w-4" />
            {stopPending ? "Stopping…" : "Stop"}
          </Button>
        ) : (
          <Button
            type="submit"
            disabled={disabled || sendPending || stopPending || text.trim().length === 0}
            aria-label="Send message"
          >
            <Send className="h-4 w-4" />
            {sendPending ? "Sending…" : "Send"}
          </Button>
        )}
      </div>
      <p className="text-xs text-muted-foreground">
        Enter sends · Shift+Enter adds a new line
      </p>
    </form>
  );
}
