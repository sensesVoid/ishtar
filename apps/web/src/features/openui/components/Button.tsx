import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Button as UiButton } from "@/components/ui/button";
import { ExportTable, FilterTable, RefreshData, SubmitForm } from "../actions";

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

export function ButtonView({ label, variant = "default" }: ButtonProps) {
  // GUI-01: presentational only. Action dispatch is wired in GUI-03/GUI-04;
  // the validated `action` prop is part of the exported contract already.
  return (
    <UiButton type="button" variant={variant} size="sm">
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
