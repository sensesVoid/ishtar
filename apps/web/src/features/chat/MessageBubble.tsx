import { useRef, type ComponentPropsWithoutRef } from "react";
import { Bot, Brain, RotateCcw, Trash2, TriangleAlert, User } from "lucide-react";
import ReactMarkdown from "react-markdown";
import remarkGfm from "remark-gfm";
import rehypeHighlight from "rehype-highlight";
// Token colours for fenced code blocks rendered by rehype-highlight.
import "highlight.js/styles/github.css";

import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { errorInfoFromContent, presentationForCode } from "@/lib/errors";
import { cn } from "@/lib/utils";

import { reportOpenUiParseStatus } from "@/features/chat/api";
import { MemoryBadge } from "@/features/chat/MemoryBadge";
import { ToolCallCard } from "@/features/chat/ToolCallCard";
import {
  GenerativeMessage,
  openUiResponseFromContent,
  type GenerativeMessageErrorReport,
} from "@/features/openui/GenerativeMessage";
import {
  isStreaming,
  messageText,
  openUiParseError,
  openUiParseStatus,
  openUiRegistryHash,
  partStatus,
  partText,
  type ChatMessage,
  type MessagePart,
} from "@/features/chat/types";

export interface MessageBubbleProps {
  message: ChatMessage;
  /** Retry this turn (failed/interrupted assistant messages, error parts). */
  onRetry?: (message: ChatMessage) => void;
  retryPending?: boolean;
  /** Delete this message from the app transcript. */
  onDelete?: (message: ChatMessage) => void;
}

/** Format an ISO timestamp as a short local date/time. */
function formatTime(value: string): string {
  const date = new Date(value);
  if (Number.isNaN(date.getTime())) {
    return value;
  }
  return date.toLocaleString();
}

const MARKDOWN_COMPONENTS: ComponentPropsWithoutRef<typeof ReactMarkdown>["components"] = {
  table: ({ children, ...props }) => (
    <div className="my-2 overflow-x-auto">
      <table className="w-full border-collapse text-sm" {...props}>
        {children}
      </table>
    </div>
  ),
  th: ({ children, ...props }) => (
    <th className="border px-2 py-1 text-left font-semibold" {...props}>
      {children}
    </th>
  ),
  td: ({ children, ...props }) => (
    <td className="border px-2 py-1 align-top" {...props}>
      {children}
    </td>
  ),
  pre: ({ children, ...props }) => (
    <pre
      className="my-2 overflow-x-auto rounded-md bg-muted p-3 font-mono text-xs"
      {...props}
    >
      {children}
    </pre>
  ),
  code: ({ className, children, ...props }) => (
    <code className={cn("font-mono text-[0.9em]", className)} {...props}>
      {children}
    </code>
  ),
  a: ({ children, ...props }) => (
    <a className="underline underline-offset-2" {...props}>
      {children}
    </a>
  ),
  p: ({ children, ...props }) => (
    <p className="my-1" {...props}>
      {children}
    </p>
  ),
};

/** Markdown with GFM tables and syntax-highlighted code (COR-04). */
export function MarkdownText({ text }: { text: string }) {
  return (
    <ReactMarkdown
      remarkPlugins={[remarkGfm]}
      rehypePlugins={[rehypeHighlight]}
      components={MARKDOWN_COMPONENTS}
    >
      {text}
    </ReactMarkdown>
  );
}

/**
 * One persisted/streamed `openui` part (GUI-06): threads the stored
 * registry hash + parse verdict into the renderer and reports fresh
 * client parse results back (`PATCH …/parts/{part_id}`) best-effort —
 * deduped per part and never blocking or failing the render.
 */
function OpenUiPartView({
  part,
  messageId,
  streaming,
}: {
  part: MessagePart;
  messageId: string;
  streaming: boolean;
}) {
  const reportedRef = useRef<Set<string>>(new Set());
  const registryHash = openUiRegistryHash(part);
  const parseStatus = openUiParseStatus(part);
  const parseError = openUiParseError(part);

  const report = (status: "ok" | "error", error?: string) => {
    const key = `${part.id}:${status}`;
    if (reportedRef.current.has(key)) {
      return;
    }
    reportedRef.current.add(key);
    void reportOpenUiParseStatus(messageId, part.id, status, error).catch(() => {
      // Best-effort by design (GUI-06): a failed report never affects
      // rendering; the next mount may retry.
      reportedRef.current.delete(key);
    });
  };

  const handleError = (reportData: GenerativeMessageErrorReport) => {
    if (parseStatus === "error") {
      return;
    }
    report("error", reportData.errors[0]?.message ?? "generated interface could not be parsed");
  };

  const handleParsed = () => {
    // Only report `ok` when no verdict is stored yet (the server stamps
    // its own validation verdict at finalization).
    if (parseStatus != null) {
      return;
    }
    report("ok");
  };

  return (
    <GenerativeMessage
      messageId={messageId}
      response={openUiResponseFromContent(part.content)}
      isStreaming={streaming}
      registryHash={registryHash}
      parseStatus={parseStatus}
      parseError={parseError}
      onError={handleError}
      onParsed={handleParsed}
    />
  );
}

function ReasoningCard({ part }: { part: MessagePart }) {
  const text = partText(part);
  return (
    <details className="rounded-md border bg-muted/40" data-testid="reasoning-card">
      <summary className="flex cursor-pointer items-center gap-2 px-3 py-2 text-sm font-medium">
        <Brain className="h-4 w-4 text-muted-foreground" />
        Reasoning
        {partStatus(part) === "streaming" ? (
          <Badge variant="outline">thinking…</Badge>
        ) : null}
      </summary>
      <div className="border-t px-3 py-2 text-sm text-muted-foreground">
        <MarkdownText text={text} />
      </div>
    </details>
  );
}

function ErrorPart({
  part,
  message,
  onRetry,
  retryPending,
}: {
  part: MessagePart;
  message: ChatMessage;
  onRetry?: (message: ChatMessage) => void;
  retryPending?: boolean;
}) {
  const content =
    part.content != null && typeof part.content === "object" && !Array.isArray(part.content)
      ? (part.content as Record<string, unknown>)
      : {};
  const rawError =
    typeof content.error === "string"
      ? content.error
      : typeof content.reason === "string"
        ? content.reason
        : "This turn failed.";
  // COR-07: structured gateway errors persisted on the part carry a
  // stable code (+ retry-after); show the actionable mapping for it,
  // falling back to the raw error text for unstructured failures.
  const info = errorInfoFromContent(part.content);
  const coded =
    info.code != null
      ? presentationForCode(info.code, {
          retryAfter: info.retryAfter,
          serverMessage: info.message ?? rawError,
        })
      : null;
  const error = coded ? coded.message : rawError;
  return (
    <div
      className="flex items-start gap-2 rounded-md border border-destructive/40 bg-destructive/10 px-3 py-2 text-sm"
      data-testid="error-part"
      data-code={info.code ?? undefined}
    >
      <TriangleAlert className="mt-0.5 h-4 w-4 shrink-0 text-destructive" />
      <div className="min-w-0 flex-1">
        <p className="text-destructive">{error}</p>
        {coded ? (
          <p className="pt-0.5 font-mono text-xs text-muted-foreground">{coded.code}</p>
        ) : null}
      </div>
      {onRetry ? (
        <Button
          type="button"
          size="sm"
          variant="outline"
          disabled={retryPending}
          onClick={() => onRetry(message)}
        >
          <RotateCcw className="h-3.5 w-3.5" />
          Retry
        </Button>
      ) : null}
    </div>
  );
}

const STATUS_LABEL: Record<ChatMessage["status"], string> = {
  pending: "Pending",
  streaming: "Streaming",
  completed: "Completed",
  failed: "Failed",
  interrupted: "Interrupted",
};

/**
 * One transcript message: avatar, author, timestamp, attempt/status
 * badges, and its ordered parts (markdown text/reasoning, collapsible
 * tool calls, and error cards with retry).
 */
export function MessageBubble({
  message,
  onRetry,
  retryPending = false,
  onDelete,
}: MessageBubbleProps) {
  const isUser = message.role === "user";
  const streaming = isStreaming(message);
  const showRetry =
    onRetry != null &&
    message.role === "assistant" &&
    (message.status === "failed" || message.status === "interrupted");
  const hasParts = message.parts.length > 0;
  const plainText = messageText(message);

  return (
    <article
      className={cn("flex gap-3", isUser && "flex-row-reverse")}
      data-testid="message-bubble"
      data-role={message.role}
      data-status={message.status}
    >
      <div
        aria-hidden
        className={cn(
          "flex h-8 w-8 shrink-0 items-center justify-center rounded-full",
          isUser ? "bg-primary text-primary-foreground" : "bg-secondary text-secondary-foreground",
        )}
      >
        {isUser ? <User className="h-4 w-4" /> : <Bot className="h-4 w-4" />}
      </div>
      <div className={cn("min-w-0 flex-1", isUser && "text-right")}>
        <div
          className={cn(
            "flex flex-wrap items-center gap-2",
            isUser && "flex-row-reverse",
          )}
        >
          <span className="text-sm font-semibold">{isUser ? "You" : "Assistant"}</span>
          <time className="text-xs text-muted-foreground" dateTime={message.created_at}>
            {formatTime(message.created_at)}
          </time>
          {message.attempt > 1 ? (
            <Badge variant="secondary">Attempt {message.attempt}</Badge>
          ) : null}
          <Badge
            variant={message.status === "failed" ? "destructive" : "outline"}
            data-testid="message-status"
          >
            {STATUS_LABEL[message.status]}
          </Badge>
          {/* MEM-03: memory provenance for user turns (renders nothing when absent). */}
          <MemoryBadge metadata={message.metadata} />
          {message.role === "assistant" && message.model_id ? (
            <span className="text-xs text-muted-foreground">
              {message.model_provider ? `${message.model_provider}/` : ""}
              {message.model_id}
            </span>
          ) : null}
        </div>

        <div className={cn("mt-1 space-y-2", !isUser && "max-w-3xl")}>
          {hasParts ? (
            message.parts.map((part) => {
              switch (part.part_type) {
                case "text":
                  return (
                    <div
                      key={part.id}
                      className={cn(
                        "rounded-lg px-3 py-2 text-sm",
                        isUser ? "inline-block bg-primary text-primary-foreground" : "bg-muted/60",
                      )}
                      data-testid="message-text"
                    >
                      <MarkdownText text={partText(part)} />
                      {streaming ? (
                        <span
                          aria-hidden
                          data-testid="streaming-caret"
                          className="animate-pulse font-mono"
                        >
                          {" "}
                          ▍
                        </span>
                      ) : null}
                    </div>
                  );
                case "reasoning":
                  return <ReasoningCard key={part.id} part={part} />;
                case "tool":
                  return <ToolCallCard key={part.id} part={part} />;
                case "error":
                  return (
                    <ErrorPart
                      key={part.id}
                      part={part}
                      message={message}
                      onRetry={showRetry ? onRetry : undefined}
                      retryPending={retryPending}
                    />
                  );
                case "openui":
                  // GUI-03/GUI-06: streamed and persisted OpenUI parts
                  // render through the streaming renderer (history
                  // included), with stored registry/parse metadata.
                  return (
                    <div key={part.id} data-testid="openui-part">
                      <OpenUiPartView
                        part={part}
                        messageId={message.id}
                        streaming={streaming || partStatus(part) === "streaming"}
                      />
                    </div>
                  );
                default:
                  return null;
              }
            })
          ) : plainText ? (
            <div
              className={cn(
                "rounded-lg px-3 py-2 text-sm",
                isUser ? "inline-block bg-primary text-primary-foreground" : "bg-muted/60",
              )}
              data-testid="message-text"
            >
              <MarkdownText text={plainText} />
            </div>
          ) : streaming ? (
            <p className="text-sm text-muted-foreground">
              Waiting for the model…
              <span
                aria-hidden
                data-testid="streaming-caret"
                className="animate-pulse font-mono"
              >
                {" "}
                ▍
              </span>
            </p>
          ) : null}

          {showRetry && !message.parts.some((part) => part.part_type === "error") ? (
            <div>
              <Button
                type="button"
                size="sm"
                variant="outline"
                disabled={retryPending}
                onClick={() => onRetry(message)}
              >
                <RotateCcw className="h-3.5 w-3.5" />
                Retry
              </Button>
            </div>
          ) : null}

          {onDelete && !streaming ? (
            <div className={cn("mt-1", isUser && "text-right")}>
              <Button
                type="button"
                size="sm"
                variant="ghost"
                className="h-7 px-2 text-muted-foreground hover:text-destructive"
                aria-label="Delete message"
                title="Delete message"
                onClick={() => onDelete(message)}
              >
                <Trash2 className="h-3.5 w-3.5" />
                Delete
              </Button>
            </div>
          ) : null}
        </div>
      </div>
    </article>
  );
}
