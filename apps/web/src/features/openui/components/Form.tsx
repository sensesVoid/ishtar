import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Button as UiButton } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import { Textarea } from "@/components/ui/textarea";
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
});

export const FormPropsSchema = z.object({
  id: z.string().min(1),
  fields: z.array(fieldSchema).min(1).max(50),
  submitAction: SubmitForm.ref.optional(),
});

export type FormProps = z.infer<typeof FormPropsSchema>;
export type FormField = z.infer<typeof fieldSchema>;

function FieldInput({ field }: { field: FormField }) {
  const id = `openui-field-${field.name}`;
  const required = field.required ?? false;
  switch (field.kind) {
    case "textarea":
      return (
        <Textarea
          id={id}
          name={field.name}
          required={required}
          placeholder={field.placeholder}
          defaultValue={field.defaultValue === undefined ? undefined : String(field.defaultValue)}
        />
      );
    case "number":
      return (
        <Input
          id={id}
          name={field.name}
          type="number"
          required={required}
          placeholder={field.placeholder}
          defaultValue={field.defaultValue === undefined ? undefined : Number(field.defaultValue)}
        />
      );
    case "date":
      return (
        <Input
          id={id}
          name={field.name}
          type="date"
          required={required}
          defaultValue={field.defaultValue === undefined ? undefined : String(field.defaultValue)}
        />
      );
    case "checkbox":
      return (
        <Input
          id={id}
          name={field.name}
          type="checkbox"
          required={required}
          defaultChecked={field.defaultValue === true}
          className="h-4 w-4"
        />
      );
    case "select":
    case "multiselect":
      return (
        <select
          id={id}
          name={field.name}
          required={required}
          multiple={field.kind === "multiselect"}
          defaultValue={field.defaultValue === undefined ? undefined : String(field.defaultValue)}
          className="flex h-10 w-full rounded-md border border-input bg-background px-3 py-2 text-sm"
        >
          {(field.options ?? []).map((option) => (
            <option key={option} value={option}>
              {option}
            </option>
          ))}
        </select>
      );
    case "text":
    default:
      return (
        <Input
          id={id}
          name={field.name}
          type="text"
          required={required}
          placeholder={field.placeholder}
          defaultValue={field.defaultValue === undefined ? undefined : String(field.defaultValue)}
        />
      );
  }
}

/**
 * Collect one form's DOM values into the `SubmitForm` values record,
 * coerced per field kind: numbers become numbers (empty stays
 * empty), checkboxes booleans, multiselects string arrays, and
 * everything else the raw string.
 */
function collectFormValues(
  formData: FormData,
  fields: readonly FormField[],
): Record<string, unknown> {
  const values: Record<string, unknown> = {};
  for (const field of fields) {
    switch (field.kind) {
      case "checkbox":
        values[field.name] = formData.get(field.name) !== null;
        break;
      case "multiselect":
        values[field.name] = formData.getAll(field.name).map((value) => String(value));
        break;
      case "number": {
        const raw = String(formData.get(field.name) ?? "");
        if (raw.trim() === "") {
          values[field.name] = "";
        } else {
          const parsed = Number(raw);
          values[field.name] = Number.isFinite(parsed) ? parsed : raw;
        }
        break;
      }
      default:
        values[field.name] = String(formData.get(field.name) ?? "");
        break;
    }
  }
  return values;
}

/**
 * Schema-driven form (GUI-04 wiring): fields are uncontrolled DOM
 * inputs named after their field; submit collects their values and
 * fires the `submitAction` (a `SubmitForm` step) through the
 * Renderer with `{formId, values}` — the server validates required
 * fields against the extracted form definition. No file uploads.
 * GUI-05 owns richer local validation/display states.
 */
export function FormView({ id, fields, submitAction }: FormProps) {
  const triggerAction = useOptionalTriggerAction();
  return (
    <form
      id={id}
      onSubmit={(event) => {
        event.preventDefault();
        if (submitAction === undefined) return;
        const values = collectFormValues(new FormData(event.currentTarget), fields);
        triggerComponentAction(triggerAction, "Submit form", id, submitAction, {
          formId: id,
          values,
        });
      }}
      className="space-y-4"
    >
      {fields.map((field) => (
        <div key={field.name} className="space-y-2">
          <Label htmlFor={`openui-field-${field.name}`}>
            {field.label}
            {field.required ? " *" : ""}
          </Label>
          <FieldInput field={field} />
        </div>
      ))}
      {submitAction !== undefined ? (
        <UiButton type="submit" size="sm">
          Submit
        </UiButton>
      ) : null}
    </form>
  );
}

export const Form = defineComponent({
  name: "Form",
  description:
    "A schema-driven form. fields items are {name, label, kind, required?, placeholder?, options?, defaultValue?} with kind text|textarea|number|select|multiselect|checkbox|date. No file uploads and no React children.",
  props: FormPropsSchema,
  component: ({ props }) => <FormView {...props} />,
});
