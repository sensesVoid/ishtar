import { useEffect, useRef, useState } from "react";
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

export const CHART_MIN_HEIGHT = 160;
export const CHART_MAX_HEIGHT = 480;
export const CHART_DEFAULT_HEIGHT = 240;

/** Clamp a requested height into the plan's 160–480px bounds. */
export function clampChartHeight(height: number | undefined): number {
  if (height === undefined || !Number.isFinite(height)) return CHART_DEFAULT_HEIGHT;
  return Math.min(CHART_MAX_HEIGHT, Math.max(CHART_MIN_HEIGHT, Math.round(height)));
}

/** A chart has something to draw only with categories and data points. */
export function chartHasData({ x, series }: ChartProps): boolean {
  return x.length > 0 && series.some((entry) => entry.values.length > 0);
}

export interface ChartOptionSeries {
  name: string;
  type: "bar" | "line";
  data: number[];
  areaStyle?: Record<string, never>;
}

/**
 * Build the ECharts option from the bounded data contract (GUI-05).
 * Pure and deterministic: no formatter functions and no raw caller
 * options — kind/x/series/height in, option out.
 */
export function buildChartOption({ kind, x, series }: ChartProps): {
  tooltip: { trigger: "axis" };
  legend: { data: string[]; show: boolean };
  xAxis: { type: "category"; data: string[] };
  yAxis: { type: "value" };
  series: ChartOptionSeries[];
} {
  const type = kind === "bar" ? "bar" : "line";
  return {
    tooltip: { trigger: "axis" },
    legend: { data: series.map((entry) => entry.name), show: series.length > 1 },
    xAxis: { type: "category", data: [...x] },
    yAxis: { type: "value" },
    series: series.map((entry) => ({
      name: entry.name,
      type,
      data: [...entry.values],
      ...(kind === "area" ? { areaStyle: {} as Record<string, never> } : {}),
    })),
  };
}

interface EChartsInstanceLike {
  setOption: (option: ReturnType<typeof buildChartOption>) => void;
  resize: () => void;
  dispose: () => void;
}

/**
 * Data-only chart (GUI-05): bar/line/area rendered with ECharts,
 * imported lazily inside the effect so the initial chat bundle never
 * includes the chart engine (the dynamic import becomes its own
 * chunk). Empty data renders a readable empty state rather than a
 * broken canvas; if the engine cannot initialise (e.g. no canvas in
 * a test DOM), the data is listed as text instead of crashing.
 */
export function ChartView(props: ChartProps) {
  const { kind, x, series } = props;
  const height = clampChartHeight(props.height);
  const containerRef = useRef<HTMLDivElement | null>(null);
  const [engineFailed, setEngineFailed] = useState(false);
  const hasData = chartHasData(props);
  const option = buildChartOption(props);
  // Re-run the effect when the derived option changes materially.
  const optionKey = JSON.stringify(option);

  useEffect(() => {
    if (!chartHasData(props) || containerRef.current === null) return;
    let cancelled = false;
    let chart: EChartsInstanceLike | null = null;
    let resizeObserver: ResizeObserver | null = null;

    void (async () => {
      try {
        const echarts = await import("echarts");
        if (cancelled || containerRef.current === null) return;
        chart = echarts.init(containerRef.current, null, { renderer: "canvas" }) as unknown as EChartsInstanceLike;
        chart.setOption(JSON.parse(optionKey) as ReturnType<typeof buildChartOption>);
        if (typeof ResizeObserver !== "undefined") {
          resizeObserver = new ResizeObserver(() => chart?.resize());
          resizeObserver.observe(containerRef.current);
        }
      } catch {
        if (!cancelled) setEngineFailed(true);
      }
    })();

    return () => {
      cancelled = true;
      resizeObserver?.disconnect();
      chart?.dispose();
    };
    // props identity changes every render; optionKey is the value key.
  }, [optionKey, hasData]);

  if (!hasData) {
    return (
      <div role="status" className="text-sm text-muted-foreground" style={{ minHeight: height }}>
        No data
      </div>
    );
  }

  return (
    <figure>
      <div
        ref={containerRef}
        data-testid="openui-chart"
        role="img"
        aria-label={`${kind} chart: ${series.map((entry) => entry.name).join(", ")}`}
        style={{ height, width: "100%" }}
      />
      {engineFailed ? (
        <ul className="mt-2 space-y-1 text-sm" aria-label="Chart data">
          {series.map((entry) => (
            <li key={entry.name}>
              <span className="font-medium">{entry.name}</span>
              {`: ${x.map((label, index) => `${label}: ${entry.values[index] ?? 0}`).join(", ")}`}
            </li>
          ))}
        </ul>
      ) : null}
      <figcaption className="mt-1 text-xs text-muted-foreground">
        {series.map((entry) => entry.name).join(", ")}
      </figcaption>
    </figure>
  );
}

export const Chart = defineComponent({
  name: "Chart",
  description:
    "A data-only ECharts chart. kind: bar|line|area. x is a string array of category labels; series items are {name, values: number[]}; height is 160-480px. No formatter functions or raw chart options.",
  props: ChartPropsSchema,
  component: ({ props }) => <ChartView {...props} />,
});
