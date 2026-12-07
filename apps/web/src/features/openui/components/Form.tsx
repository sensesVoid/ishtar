import { useMemo, useState, type ReactNode } from "react";
import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Button as UiButton } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
import { cn } from "@/lib/utils";
import {
  isSubmitFormOutcomeFor,
  useGenerativeActionOutcome,
} from "../action-result-context";
import { SubmitForm } from "../actions";
import { triggerComponentAction, useOptionalTriggerAction } from "../use-action";

const fieldSchema = z.object({
  name: z.string().min(1),
  label: z.string(),
  kind: z.enum(["text", "textarea", "number", "select", "multiselect", "checkbox", "date"]),
  required: z.boolean().optional(),
  placeholder: z.string().optional(),
  options: z.array(z.string()).max(50).optional(),
  defaultValue: z.union([z.string(), z.number(), z.boolean()]).optional(),
  // GUI-05 declarative validation (additive; registry 1.1.0).
  minLength: z.number().int().min(0).max(10000).optional(),
  maxLength: z.number().int().min(0).max(10000).optional(),
  min: z.number().optional(),
  max: z.number().optional(),
  pattern: z.string().max(500).optional(),
});

export const FormPropsSchema = z.object({
  id: z.string().min(1),
  fields: z.array(fieldSchema).min(1).max(50),
  submitAction: SubmitForm.ref.optional(),
});

export type FormProps = z.infer<typeof FormPropsSchema>;
export type FormField = z.infer<typeof fieldSchema>;
export type FormValues = Record<string, unknown>;

function sanitizeIdPart(value: string): string {
  const cleaned = value.replace(/[^A-Za-z0-9_-]+/g, "-").replace(/^-+|-+$/g, "");
  return cleaned === "" ? "field" : cleaned;
}

/** Initial controlled value for one field from its declared default. */
export function initialFieldValue(field: FormField): unknown {
  const fallback =
    field.kind === "checkbox" ? false : field.kind === "multiselect" ? [] : "";
  if (field.defaultValue === undefined) return fallback;
  if (field.kind === "checkbox") return field.defaultValue === true || field.defaultValue === "true";
  if (field.kind === "multiselect") return [String(field.defaultValue)];
  if (field.kind === "number") return field.defaultValue;
  return String(field.defaultValue);
}

function isEmptyValue(field: FormField, value: unknown): boolean {
  if (field.kind === "checkbox") return value !== true;
  if (field.kind === "multiselect") return !Array.isArray(value) || value.length === 0;
  if (typeof value === "string") return value.trim() === "";
  return value === undefined || value === null;
}

/**
 * Validate one field value against its declarative rules. Returns the
 * deterministic error message, or null when valid. Server-side
 * validation (GUI-04 `SubmitForm`) remains authoritative; this is the
 * local, user-facing layer the plan requires.
 */
export function validateFieldValue(field: FormField, value: unknown): string | null {
  const label = field.label;
  if (field.required && isEmptyValue(field, value)) {
    return `${label} is required`;
  }
  if (isEmptyValue(field, value) && field.kind !== "checkbox") return null;

  if (field.kind === "number") {
    const raw = typeof value === "string" ? value.trim() : value;
    const num = typeof raw === "number" ? raw : Number(raw);
    if (!Number.isFinite(num)) return `${label} must be a number`;
    if (field.min !== undefined && num < field.min) return `${label} must be at least ${field.min}`;
    if (field.max !== undefined && num > field.max) return `${label} must be at most ${field.max}`;
    return null;
  }

  if (field.kind === "multiselect") {
    const selected = Array.isArray(value) ? value.map(String) : [];
    if (field.options && field.options.length > 0) {
      const invalid = selected.find((entry) => !field.options?.includes(entry));
      if (invalid !== undefined) return `${label} has an invalid option`;
    }
    if (field.minLength !== undefined && selected.length < field.minLength) {
      return `${label} requires at least ${field.minLength} selection${field.minLength === 1 ? "" : "s"}`;
    }
    if (field.maxLength !== undefined && selected.length > field.maxLength) {
      return `${label} allows at most ${field.maxLength} selections`;
    }
    return null;
  }

  if (field.kind === "select") {
    if (field.options && field.options.length > 0 && !field.options.includes(String(value))) {
      return `${label} has an invalid option`;
    }
    return null;
  }

  const text = String(value ?? "");
  if (field.minLength !== undefined && text.length < field.minLength) {
    return `${label} must be at least ${field.minLength} characters`;
  }
  if (field.maxLength !== undefined && text.length > field.maxLength) {
    return `${label} must be at most ${field.maxLength} characters`;
  }
  if (field.pattern !== undefined) {
    let regex: RegExp | null = null;
    try {
      regex = new RegExp(field.pattern);
    } catch {
      regex = null;
    }
    if (regex !== null && !regex.test(text)) return `${label} has an invalid format`;
    if (regex === null) return `${label} has an invalid format`;
  }
  return null;
}

/** Validate every field; returns `{fieldName: message}` for failures. */
export function validateFormValues(
  fields: readonly FormField[],
  values: FormValues,
): Record<string, string> {
  const errors: Record<string, string> = {};
  for (const field of fields) {
    const message = validateFieldValue(field, values[field.name]);
    if (message !== null) errors[field.name] = message;
  }
  return errors;
}

/**
 * Coerce controlled values into the `SubmitForm` record: numbers
 * become numbers (empty stays "" for GUI-04 parity), checkboxes
 * booleans, multiselects string arrays, everything else the string.
 */
export function coerceFormValues(
  fields: readonly FormField[],
  values: FormValues,
): Record<string, unknown> {
  const coerced: Record<string, unknown> = {};
  for (const field of fields) {
    const value = values[field.name];
    switch (field.kind) {
      case "checkbox":
        coerced[field.name] = value === true;
        break;
      case "multiselect":
        coerced[field.name] = Array.isArray(value) ? value.map(String) : [];
        break;
      case "number": {
        if (typeof value === "number") {
          coerced[field.name] = Number.isFinite(value) ? value : String(value);
        } else {
          const raw = String(value ?? "");
          if (raw.trim() === "") {
            coerced[field.name] = "";
          } else {
            const parsed = Number(raw);
            coerced[field.name] = Number.isFinite(parsed) ? parsed : raw;
          }
        }
        break;
      }
      default:
        coerced[field.name] = String(value ?? "");
    }
  }
  return coerced;
}

/**
 * Schema-driven form (GUI-05): controlled fields with declarative
 * local validation. Submitting an invalid form shows per-field errors
 * (linked with `aria-describedby`, `aria-invalid`) and never fires
 * the `SubmitForm` action; a valid submit dispatches it through the
 * Renderer with `{formId, values}` and confirms via the action-result
 * context. No file uploads.
 */
export function FormView({ id, fields, submitAction }: FormProps) {
  const triggerAction = useOptionalTriggerAction();
  const { outcome, pending } = useGenerativeActionOutcome();
  const initialValues = useMemo(() => {
    const values: FormValues = {};
    for (const field of fields) values[field.name] = initialFieldValue(field);
    return values;
    // Forms are generated once per message; defaults are initial only.
  }, []);
  const [values, setValues] = useState<FormValues>(initialValues);
  const [errors, setErrors] = useState<Record<string, string>>({});

  const setValue = (field: FormField, value: unknown) => {
    setValues((prev) => ({ ...prev, [field.name]: value }));
    setErrors((prev) => {
      if (!(field.name in prev)) return prev;
      const message = validateFieldValue(field, value);
      const next = { ...prev };
      if (message === null) delete next[field.name];
      else next[field.name] = message;
      return next;
    });
  };

  const submitted = isSubmitFormOutcomeFor(outcome, id);
  const formIdPart = sanitizeIdPart(id);

  return (
    <form
      id={id}
      noValidate
      onSubmit={(event) => {
        event.preventDefault();
        if (submitAction === undefined) return;
        const nextErrors = validateFormValues(fields, values);
        setErrors(nextErrors);
        if (Object.keys(nextErrors).length > 0) return;
        triggerComponentAction(triggerAction, "Submit form", id, submitAction, {
          formId: id,
          values: coerceFormValues(fields, values),
        });
      }}
      className="space-y-4"
    >
      {fields.map((field) => {
        const fieldId = `openui-field-${formIdPart}-${sanitizeIdPart(field.name)}`;
        const errorId = `${fieldId}-error`;
        const error = errors[field.name];
        const describedBy = error ? errorId : undefined;
        const common = {
          id: fieldId,
          name: field.name,
          required: field.required ?? false,
          "aria-invalid": error ? true : undefined,
          "aria-describedby": describedBy,
        } as const;
        let control: ReactNode;
        switch (field.kind) {
          case "textarea":
            control = (
              <Textarea
                {...common}
                placeholder={field.placeholder}
                value={String(values[field.name] ?? "")}
                onChange={(event) => setValue(field, event.target.value)}
              />
            );
            break;
          case "number":
            control = (
              <Input
                {...common}
                type="number"
                placeholder={field.placeholder}
                value={values[field.name] === undefined ? "" : String(values[field.name])}
                onChange={(event) => setValue(field, event.target.value)}
              />
            );
            break;
          case "date":
            control = (
              <Input
                {...common}
                type="date"
                value={String(values[field.name] ?? "")}
                onChange={(event) => setValue(field, event.target.value)}
              />
            );
            break;
          case "checkbox":
            control = (
              <Input
                {...common}
                type="checkbox"
                checked={values[field.name] === true}
                onChange={(event) => setValue(field, event.target.checked)}
                className="h-4 w-4"
              />
            );
            break;
          case "select":
            control = (
              <select
                {...common}
                value={String(values[field.name] ?? "")}
                onChange={(event) => setValue(field, event.target.value)}
                className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
              >
                <option value="">{field.required ? "Select…" : "None"}</option>
                {(field.options ?? []).map((option) => (
                  <option key={option} value={option}>
                    {option}
                  </option>
                ))}
              </select>
            );
            break;
          case "multiselect":
            control = (
              <select
                {...common}
                multiple
                value={Array.isArray(values[field.name]) ? (values[field.name] as string[]) : []}
                onChange={(event) =>
                  setValue(
                    field,
                    Array.from(event.target.selectedOptions).map((option) => option.value),
                  )
                }
                className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
              >
                {(field.options ?? []).map((option) => (
                  <option key={option} value={option}>
                    {option}
                  </option>
                ))}
              </select>
            );
            break;
          case "text":
          default:
            control = (
              <Input
                {...common}
                type="text"
                placeholder={field.placeholder}
                value={String(values[field.name] ?? "")}
                onChange={(event) => setValue(field, event.target.value)}
              />
            );
        }
        return (
          <div key={field.name} className="space-y-2">
            <Label htmlFor={fieldId}>
              {field.label}
              {field.required ? " *" : ""}
            </Label>
            {control}
            {error ? (
              <p id={errorId} role="alert" className={cn("text-sm text-destructive")}>
                {error}
              </p>
            ) : null}
          </div>
        );
      })}
      {submitAction !== undefined ? (
        <>
          <UiButton type="submit" size="sm" disabled={pending}>
            {pending ? "Submitting…" : "Submit"}
          </UiButton>
          {submitted ? (
            <p role="status" className="text-sm text-green-700 dark:text-green-400">
              Submitted
            </p>
          ) : null}
        </>
      ) : null}
    </form>
  );
}

export const Form = defineComponent({
  name: "Form",
  description:
    "A schema-driven form. fields items are {name, label, kind, required?, placeholder?, options?, defaultValue?, minLength?, maxLength?, min?, max?, pattern?} with kind text|textarea|number|select|multiselect|checkbox|date; validation is declarative (required, min/max, minLength/maxLength, pattern, options). No file uploads and no React children.",
  props: FormPropsSchema,
  component: ({ props }) => <FormView {...props} />,
});
