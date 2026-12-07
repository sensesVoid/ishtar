import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { cn } from "@/lib/utils";

export const TextPropsSchema = z.object({
  text: z.string(),
  as: z.enum(["p", "h1", "h2", "h3", "span"]).optional(),
  tone: z.enum(["default", "muted", "destructive"]).optional(),
});

export type TextProps = z.infer<typeof TextPropsSchema>;

const AS_CLASS: Record<NonNullable<TextProps["as"]>, string> = {
  p: "text-sm leading-relaxed",
  h1: "text-2xl font-semibold leading-tight",
  h2: "text-xl font-semibold leading-tight",
  h3: "text-lg font-semibold leading-tight",
  span: "text-sm",
};

const TONE_CLASS: Record<NonNullable<TextProps["tone"]>, string> = {
  default: "",
  muted: "text-muted-foreground",
  destructive: "text-destructive",
};

export function TextView({ text, as = "p", tone = "default" }: TextProps) {
  const Tag = as;
  return <Tag className={cn("break-words", AS_CLASS[as], TONE_CLASS[tone])}>{text}</Tag>;
}

export const Text = defineComponent({
  name: "Text",
  description:
    "Plain text rendered as text (never HTML). as: p|h1|h2|h3|span (default p). tone: default|muted|destructive.",
  props: TextPropsSchema,
  component: ({ props }) => <TextView {...props} />,
});
