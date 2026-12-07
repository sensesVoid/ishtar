import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

export const ProgressPropsSchema = z.object({
  value: z.number().min(0),
  max: z.number().positive().optional(),
  label: z.string().optional(),
});

export type ProgressProps = z.infer<typeof ProgressPropsSchema>;

export function ProgressView({ value, max = 100, label }: ProgressProps) {
  const percent = Math.min(100, Math.max(0, (value / max) * 100));
  return (
    <div>
      {label !== undefined ? (
        <div className="mb-1 flex items-center justify-between text-sm">
          <span>{label}</span>
          <span className="text-muted-foreground">{`${Math.round(percent)}%`}</span>
        </div>
      ) : null}
      <div
        role="progressbar"
        aria-valuemin={0}
        aria-valuemax={max}
        aria-valuenow={Math.min(Math.max(value, 0), max)}
        aria-valuetext={`${Math.round(percent)}%`}
        aria-label={label ?? "Progress"}
        className="h-2 w-full overflow-hidden rounded-full bg-secondary"
      >
        <div className="h-full bg-primary" style={{ width: `${percent}%` }} />
      </div>
    </div>
  );
}

export const Progress = defineComponent({
  name: "Progress",
  description: "A completion bar. value is a number, max defaults to 100, label is optional text.",
  props: ProgressPropsSchema,
  component: ({ props }) => <ProgressView {...props} />,
});
