import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { cn } from "@/lib/utils";

export const MetricPropsSchema = z.object({
  label: z.string(),
  value: z.string(),
  delta: z.string().optional(),
  trend: z.enum(["up", "down", "flat"]).optional(),
});

export type MetricProps = z.infer<typeof MetricPropsSchema>;

const TREND_MARK = { up: "↑", down: "↓", flat: "→" } as const;

export function MetricCard({ label, value, delta, trend }: MetricProps) {
  return (
    <div className="rounded-lg border bg-card p-4 text-card-foreground">
      <div className="text-xs font-medium uppercase tracking-wide text-muted-foreground">
        {label}
      </div>
      <div className="mt-1 text-2xl font-semibold">{value}</div>
      {delta !== undefined || trend !== undefined ? (
        <div
          className={cn(
            "mt-1 text-xs",
            trend === "down" ? "text-destructive" : "text-muted-foreground",
          )}
        >
          {trend !== undefined ? (
            <>
              <span aria-hidden="true">{TREND_MARK[trend]} </span>
              <span className="sr-only">{`trend ${trend}: `}</span>
            </>
          ) : null}
          {delta ?? ""}
        </div>
      ) : null}
    </div>
  );
}

export const Metric = defineComponent({
  name: "Metric",
  description: "A labelled KPI with an optional trend.",
  props: MetricPropsSchema,
  component: ({ props }) => <MetricCard {...props} />,
});
