import { useState, type FormEvent, type KeyboardEvent } from "react";
import { Paperclip, Send, Square } from "lucide-react";

import { Button, buttonVariants } from "@/components/ui/button";
import { Textarea } from "@/components/ui/textarea";
import { cn } from "@/lib/utils";

import type { OutputMode } from "@/features/chat/types";

export interface ComposerProps {
  /** A turn is streaming: the textarea and Send are disabled, Stop is offered. */
  streaming: boolean;
  /** No usable session is selected (missing/failed/archived). */
  disabled?: boolean;
  sendPending?: boolean;
  stopPending?: boolean;
  onSend: (text: string, output: OutputMode) => void | Promise<void>;
  onStop: () => void | Promise<void>;
  /**
   * When wired (COR-06), the paperclip saves the picked file as an artifact
   * (in the session's project when there is one). Files are not attached to
   * the prompt itself in Phase 1.
   */
  onAttachFile?: (file: File) => void | Promise<void>;
  attachPending?: boolean;
}

/**
 * Chat composer (COR-04): Enter sends, Shift+Enter inserts a newline.
 * While the model streams the textarea is disabled and Stop replaces
 * Send; the paperclip uploads an artifact when `onAttachFile` is wired
 * (COR-06).
 */
export function Composer({
  streaming,
  disabled = false,
  sendPending = false,
  stopPending = false,
  onSend,
  onStop,
  onAttachFile,
  attachPending = false,
}: ComposerProps) {
  const [text, setText] = useState("");
  // GUI-06: output mode for the next message. Ephemeral per mount — the
  // persisted turn (not this toggle) is the replay authority.
  const [outputMode, setOutputMode] = useState<OutputMode>("text");
  // Disabled while streaming, and briefly while a Stop request is in
  // flight so a new prompt cannot race the interrupt.
  const inputDisabled = disabled || streaming || stopPending;

  async function submit() {
    const trimmed = text.trim();
    if (trimmed.length === 0 || inputDisabled || sendPending) {
      return;
    }
    await onSend(trimmed, outputMode);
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
      <div className="flex items-center gap-1" role="group" aria-label="Output mode">
        <Button
          type="button"
          size="sm"
          variant={outputMode === "text" ? "default" : "outline"}
          aria-pressed={outputMode === "text"}
          data-testid="output-mode-text"
          disabled={inputDisabled}
          onClick={() => setOutputMode("text")}
        >
          Text
        </Button>
        <Button
          type="button"
          size="sm"
          variant={outputMode === "openui" ? "default" : "outline"}
          aria-pressed={outputMode === "openui"}
          data-testid="output-mode-openui"
          disabled={inputDisabled}
          onClick={() => setOutputMode("openui")}
        >
          Generative UI
        </Button>
      </div>
      <div className="flex items-end gap-2">
        {onAttachFile ? (
          <label
            className={cn(
              buttonVariants({ variant: "ghost", size: "icon" }),
              "cursor-pointer text-muted-foreground",
              (disabled || attachPending) && "pointer-events-none opacity-50",
            )}
            title="Attach a file as an artifact"
          >
            <Paperclip className="h-4 w-4" />
            <input
              type="file"
              className="sr-only"
              aria-label="Attach file"
              disabled={disabled || attachPending}
              onChange={(event) => {
                const file = event.target.files?.[0];
                event.target.value = "";
                if (file) {
                  void onAttachFile(file);
                }
              }}
            />
          </label>
        ) : (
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
        )}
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
