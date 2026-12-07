import { render, screen, waitFor } from "@testing-library/react";
import { beforeEach, describe, expect, it, vi } from "vitest";

import {
  buildChartOption,
  ChartPropsSchema,
  ChartView,
  chartHasData,
  clampChartHeight,
  type ChartProps,
} from "./Chart";

const chartMocks = vi.hoisted(() => ({
  init: vi.fn(),
  setOption: vi.fn(),
  resize: vi.fn(),
  dispose: vi.fn(),
}));

vi.mock("echarts", () => ({
  init: (...args: unknown[]) => {
    chartMocks.init(...args);
    return {
      setOption: chartMocks.setOption,
      resize: chartMocks.resize,
      dispose: chartMocks.dispose,
    };
  },
}));

beforeEach(() => {
  chartMocks.init.mockClear();
  chartMocks.setOption.mockClear();
  chartMocks.resize.mockClear();
  chartMocks.dispose.mockClear();
});

const barProps: ChartProps = {
  kind: "bar",
  x: ["Jan", "Feb"],
  series: [{ name: "Sales", values: [10, 20] }],
};

describe("GUI-05 Chart option building", () => {
  it("maps bar data to a category-axis bar option with no formatter functions", () => {
    const option = buildChartOption(barProps);
    expect(option.xAxis).toEqual({ type: "category", data: ["Jan", "Feb"] });
    expect(option.yAxis).toEqual({ type: "value" });
    expect(option.series).toEqual([{ name: "Sales", type: "bar", data: [10, 20] }]);
    expect(option.legend.data).toEqual(["Sales"]);
    expect(option.legend.show).toBe(false);
    expect(option.tooltip).toEqual({ trigger: "axis" });
    expect(JSON.stringify(option)).not.toContain("function");
  });

  it("maps line and area kinds onto line series, with areaStyle only for area", () => {
    const multi: ChartProps = {
      kind: "line",
      x: ["Q1", "Q2"],
      series: [
        { name: "A", values: [1, 2] },
        { name: "B", values: [3, 4] },
      ],
    };
    const line = buildChartOption(multi);
    expect(line.series.map((s) => s.type)).toEqual(["line", "line"]);
    expect(line.legend.show).toBe(true);

    const area = buildChartOption({ ...multi, kind: "area" });
    expect(area.series[0]).toMatchObject({ name: "A", type: "line", data: [1, 2], areaStyle: {} });
  });

  it("clamps height into the 160-480 bounds and defaults to 240", () => {
    expect(clampChartHeight(undefined)).toBe(240);
    expect(clampChartHeight(100)).toBe(160);
    expect(clampChartHeight(320)).toBe(320);
    expect(clampChartHeight(999)).toBe(480);
  });

  it("detects empty data (no categories or no points)", () => {
    expect(chartHasData(barProps)).toBe(true);
    expect(chartHasData({ kind: "bar", x: [], series: [] })).toBe(false);
    expect(chartHasData({ kind: "bar", x: ["A"], series: [{ name: "S", values: [] }] })).toBe(false);
  });

  it("rejects out-of-bounds heights and unknown kinds at the schema", () => {
    expect(() => ChartPropsSchema.parse({ kind: "bar", x: ["A"], series: [], height: 100 })).toThrow();
    expect(() => ChartPropsSchema.parse({ kind: "pie", x: ["A"], series: [] })).toThrow();
    expect(() => ChartPropsSchema.parse({ kind: "bar", x: ["A"], series: [{ name: "S", values: ["x"] }] })).toThrow();
  });
});

describe("GUI-05 ChartView rendering (lazy ECharts)", () => {
  it("lazily initialises ECharts for a single-series bar chart and applies the option", async () => {
    const { unmount } = render(<ChartView {...barProps} />);

    await waitFor(() => expect(chartMocks.init).toHaveBeenCalledTimes(1));
    expect(chartMocks.setOption).toHaveBeenCalledWith(
      expect.objectContaining({
        series: [{ name: "Sales", type: "bar", data: [10, 20] }],
      }),
    );

    const chart = screen.getByTestId("openui-chart");
    expect(chart).toHaveAttribute("role", "img");
    expect(chart.style.height).toBe("240px");

    unmount();
    expect(chartMocks.dispose).toHaveBeenCalled();
  });

  it("renders a clamped height on the container", async () => {
    render(<ChartView {...barProps} height={999} />);
    expect(screen.getByTestId("openui-chart").style.height).toBe("480px");
    await waitFor(() => expect(chartMocks.init).toHaveBeenCalled());
  });

  it("renders the empty state instead of a canvas for empty data", async () => {
    render(<ChartView kind="line" x={[]} series={[]} />);
    expect(screen.getByText("No data")).toBeVisible();
    expect(screen.queryByTestId("openui-chart")).toBeNull();
    // Give any (incorrect) lazy load a chance to run before asserting.
    await Promise.resolve();
    expect(chartMocks.init).not.toHaveBeenCalled();
  });
});
