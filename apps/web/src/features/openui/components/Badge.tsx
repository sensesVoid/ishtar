import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Badge as UiBadge } from "@/components/ui/badge";

export const BadgePropsSchema = z.object({
  label: z.string(),
  tone: z.enum(["default", "secondary", "destructive", "outline"]).optional(),
});

export type BadgeProps = z.infer<typeof BadgePropsSchema>;

export function BadgeView({ label, tone = "default" }: BadgeProps) {
  return <UiBadge variant={tone}>{label}</UiBadge>;
}

export const Badge = defineComponent({
  name: "Badge",
  description: "A small status token. tone: default|secondary|destructive|outline.",
  props: BadgePropsSchema,
  component: ({ props }) => <BadgeView {...props} />,
});
