import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

export const ChartPropsSchema = z.object({
  kind: z.enum(["bar", "line", "area"]),
  x: z.array(z.string()).max(100),
  series: z
    .array(
      z.object({
        name: z.string(),
        values: z.array(z.number()).max(100),
      }),
    )
    .max(10),
  height: z.number().int().min(160).max(480).optional(),
});

export type ChartProps = z.infer<typeof ChartPropsSchema>;

/**
 * GUI-01 minimal chart: data-only rendering with no formatter functions.
 * The full ECharts rendering lands in GUI-05; the bounded data contract
 * (kind/x/series/height) is already fixed here.
 */
export function ChartView({ kind, x, series, height = 240 }: ChartProps) {
  if (x.length === 0 || series.length === 0) {
    return <div className="text-sm text-muted-foreground">No data</div>;
  }

  const first = series[0];
  const max = Math.max(0, ...first.values);

  return (
    <figure>
      <div
        className="flex items-end gap-1"
        style={{ height }}
        role="img"
        aria-label={`${kind} chart: ${series.map((s) => s.name).join(", ")}`}
      >
        {kind === "bar" ? (
          x.map((label, index) => {
            const value = first.values[index] ?? 0;
            const barHeight = max > 0 ? Math.max(2, (Math.abs(value) / max) * 100) : 2;
            return (
              <div key={`${label}-${index}`} className="flex min-w-0 flex-1 flex-col items-center">
                <div
                  className="w-full bg-primary"
                  style={{ height: `${barHeight}%` }}
                  title={`${label}: ${value}`}
                />
                <div className="mt-1 truncate text-xs text-muted-foreground">{label}</div>
              </div>
            );
          })
        ) : (
          <ul className="space-y-1 text-sm">
            {series.map((entry) => (
              <li key={entry.name}>
                <span className="font-medium">{entry.name}</span>
                {`: ${entry.values.join(", ")}`}
              </li>
            ))}
          </ul>
        )}
      </div>
      {kind === "bar" ? (
        <figcaption className="mt-1 text-xs text-muted-foreground">
          {series.map((entry) => entry.name).join(", ")}
        </figcaption>
      ) : null}
    </figure>
  );
}

export const Chart = defineComponent({
  name: "Chart",
  description:
    "A data-only chart. kind: bar|line|area. x is a string array of category labels; series items are {name, values: number[]}; height is 160-480px. No formatter functions or raw chart options.",
  props: ChartPropsSchema,
  component: ({ props }) => <ChartView {...props} />,
});
