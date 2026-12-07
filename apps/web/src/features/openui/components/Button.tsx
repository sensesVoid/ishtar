import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Button as UiButton } from "@/components/ui/button";
import { useGenerativeActionOutcome } from "../action-result-context";
import { ExportTable, FilterTable, RefreshData, SubmitForm } from "../actions";
import { triggerComponentAction, useOptionalTriggerAction } from "../use-action";

const buttonActionSchema = z.union([
  FilterTable.ref,
  RefreshData.ref,
  ExportTable.ref,
  SubmitForm.ref,
]);

export const ButtonPropsSchema = z.object({
  label: z.string(),
  action: buttonActionSchema.optional(),
  variant: z.enum(["default", "secondary", "outline", "destructive", "ghost"]).optional(),
});

export type ButtonProps = z.infer<typeof ButtonPropsSchema>;

/**
 * Action button (GUI-04): clicking fires the prop's registered
 * backend action through the Renderer (`useTriggerAction`), which
 * delivers a structured event to `GenerativeMessage`'s dispatcher.
 * Without an action prop the click keeps the Renderer's default
 * label-to-assistant behaviour. Rendering outside a Renderer (unit
 * previews) stays presentational instead of throwing.
 */
export function ButtonView({ label, action, variant = "default" }: ButtonProps) {
  const triggerAction = useOptionalTriggerAction();
  const { pending } = useGenerativeActionOutcome();
  return (
    <UiButton
      type="button"
      variant={variant}
      size="sm"
      disabled={pending}
      aria-busy={pending || undefined}
      onClick={() => triggerComponentAction(triggerAction, label, undefined, action)}
    >
      {label}
    </UiButton>
  );
}

export const Button = defineComponent({
  name: "Button",
  description:
    "A button that may carry one registered backend action (@FilterTable, @RefreshData, @ExportTable, @SubmitForm). variant: default|secondary|outline|destructive|ghost.",
  props: ButtonPropsSchema,
  component: ({ props }) => <ButtonView {...props} />,
});
