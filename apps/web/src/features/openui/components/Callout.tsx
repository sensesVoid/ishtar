import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { cn } from "@/lib/utils";

export const CalloutPropsSchema = z.object({
  tone: z.enum(["info", "warning", "error", "success"]).optional(),
  title: z.string().optional(),
  text: z.string(),
});

export type CalloutProps = z.infer<typeof CalloutPropsSchema>;

const TONE_CLASS: Record<NonNullable<CalloutProps["tone"]>, string> = {
  info: "border-primary bg-accent",
  warning: "border-yellow-600 bg-yellow-50 dark:bg-yellow-950/30",
  error: "border-destructive bg-destructive/10",
  success: "border-green-600 bg-green-50 dark:bg-green-950/30",
};

const TONE_MARK: Record<NonNullable<CalloutProps["tone"]>, string> = {
  info: "ℹ",
  warning: "⚠",
  error: "⛔",
  success: "✓",
};

export function CalloutView({ tone = "info", title, text }: CalloutProps) {
  return (
    <div
      role={tone === "error" || tone === "warning" ? "alert" : "note"}
      className={cn("flex gap-2 rounded-md border-l-4 border bg-card p-4 text-sm", TONE_CLASS[tone])}
    >
      <span aria-hidden="true">{TONE_MARK[tone]}</span>
      <div className="min-w-0">
        {title !== undefined ? <div className="font-semibold">{title}</div> : null}
        <div className={title !== undefined ? "mt-1" : undefined}>{text}</div>
      </div>
    </div>
  );
}

export const Callout = defineComponent({
  name: "Callout",
  description:
    "An info/warning/error/success message block with optional title and required text. Use it when a request cannot be expressed with other components.",
  props: CalloutPropsSchema,
  component: ({ props }) => <CalloutView {...props} />,
});
