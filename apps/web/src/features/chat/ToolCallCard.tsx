import { ChevronDown, Wrench } from "lucide-react";
import { useState } from "react";

import { Badge } from "@/components/ui/badge";
import { cn } from "@/lib/utils";

import { type MessagePart, partContentRecord } from "@/features/chat/types";

export interface ToolCallCardProps {
  part: MessagePart;
}

function prettyJson(value: unknown): string {
  if (value == null) {
    return "";
  }
  if (typeof value === "string") {
    return value;
  }
  try {
    return JSON.stringify(value, null, 2);
  } catch {
    return String(value);
  }
}

/**
 * Collapsible rendering of one streamed tool call (COR-04). Input and
 * output are shown as data, never executed or interpreted as markup.
 */
export function ToolCallCard({ part }: ToolCallCardProps) {
  const [open, setOpen] = useState(false);
  const content = partContentRecord(part) ?? {};
  const name = typeof content.name === "string" ? content.name : "tool";
  const status = typeof content.status === "string" ? content.status : "started";
  const input = prettyJson(content.input);
  const output = prettyJson(content.output);
  const error = typeof content.error === "string" ? content.error : null;

  const statusVariant =
    status === "failed" ? "destructive" : status === "completed" ? "secondary" : "outline";

  return (
    <div className="rounded-md border bg-muted/40" data-testid="tool-call-card">
      <button
        type="button"
        aria-expanded={open}
        onClick={() => setOpen((value) => !value)}
        className="flex w-full items-center gap-2 px-3 py-2 text-left text-sm"
      >
        <Wrench className="h-4 w-4 shrink-0 text-muted-foreground" />
        <span className="font-medium">{name}</span>
        <Badge variant={statusVariant}>{status}</Badge>
        <ChevronDown
          className={cn("ml-auto h-4 w-4 shrink-0 transition-transform", open && "rotate-180")}
        />
      </button>
      {open ? (
        <div className="space-y-3 border-t px-3 py-2 text-xs">
          {input ? (
            <div>
              <p className="pb-1 font-semibold text-muted-foreground">Input</p>
              <pre className="overflow-x-auto whitespace-pre-wrap rounded bg-background p-2 font-mono">
                {input}
              </pre>
            </div>
          ) : null}
          {output ? (
            <div>
              <p className="pb-1 font-semibold text-muted-foreground">Output</p>
              <pre className="overflow-x-auto whitespace-pre-wrap rounded bg-background p-2 font-mono">
                {output}
              </pre>
            </div>
          ) : null}
          {error ? (
            <p className="text-destructive" role="alert">
              {error}
            </p>
          ) : null}
          {!input && !output && !error ? (
            <p className="text-muted-foreground">Tool call {status}…</p>
          ) : null}
        </div>
      ) : null}
    </div>
  );
}
