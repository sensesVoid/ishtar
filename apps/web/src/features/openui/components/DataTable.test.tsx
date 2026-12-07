import { render, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { setAuthToken } from "@/lib/api";
import { GenerativeMessage } from "../GenerativeMessage";
import {
  DataTablePropsSchema,
  DataTableView,
  filterTableRows,
  formatCellValue,
  sortTableRows,
  type DataTableProps,
} from "./DataTable";

const MESSAGE_ID = "0192f0c0-0000-7000-8000-0000000000d1";

const columns = [
  { key: "name", label: "Name" },
  { key: "size", label: "Size", align: "right" as const, format: "number" as const },
  { key: "region", label: "Region" },
];

const rows = [
  { name: "beta.md", size: 40, region: "APAC" },
  { name: "alpha.md", size: 120, region: "EMEA" },
  { name: "gamma.md", size: 75, region: "EMEA" },
];

function mockFetchJson(status: number, body: unknown) {
  const fetchMock = vi.fn(async () => {
    return new Response(JSON.stringify(body), {
      status,
      headers: { "content-type": "application/json" },
    });
  });
  vi.stubGlobal("fetch", fetchMock);
  return fetchMock;
}

beforeEach(() => {
  setAuthToken("test-token");
});

afterEach(() => {
  vi.unstubAllGlobals();
});

describe("GUI-05 DataTable cell formatting", () => {
  it("formats numbers, currency, dates, booleans, and nulls deterministically", () => {
    expect(formatCellValue(12345, "number")).toBe("12,345");
    expect(formatCellValue(12.5, "currency")).toBe("$12.50");
    expect(formatCellValue("2026-12-07", "date")).toBe("Dec 7, 2026");
    expect(formatCellValue(true, undefined)).toBe("true");
    expect(formatCellValue(null, "number")).toBe("");
    expect(formatCellValue(undefined, "text")).toBe("");
    expect(formatCellValue("plain", "text")).toBe("plain");
  });
});

describe("GUI-05 DataTable local sort/filter helpers", () => {
  it("sorts numerically ascending/descending with nulls last and stable ties", () => {
    const data = [
      { name: "b", size: 10 },
      { name: "a", size: 10 },
      { name: "c", size: null },
      { name: "d", size: 2 },
    ];
    expect(sortTableRows(data, "size", "asc", "number").map((r) => r.name)).toEqual([
      "d",
      "b",
      "a",
      "c",
    ]);
    expect(sortTableRows(data, "size", "desc", "number").map((r) => r.name)).toEqual([
      "b",
      "a",
      "d",
      "c",
    ]);
    expect(sortTableRows(data, "name", "asc").map((r) => r.name)).toEqual(["a", "b", "c", "d"]);
  });

  it("filters locally by case-insensitive substring on one column", () => {
    expect(filterTableRows(rows, "region", "emea")).toHaveLength(2);
    expect(filterTableRows(rows, "name", "ALPHA")).toEqual([rows[1]]);
    expect(filterTableRows(rows, "name", "")).toHaveLength(3);
  });
});

describe("GUI-05 DataTableView interaction", () => {
  it("renders formatted rows and sorts by header click (asc then desc)", async () => {
    const user = userEvent.setup();
    render(<DataTableView id="t1" columns={columns} rows={rows} />);

    const table = screen.getByTestId("data-table");
    expect(within(table).getByText("120")).toBeVisible();
    expect(screen.getByText("3 of 3 rows")).toBeVisible();

    await user.click(screen.getByRole("button", { name: "Size" }));
    let bodyRows = within(table).getAllByRole("row").slice(1);
    expect(bodyRows.map((r) => r.textContent)).toEqual([
      "beta.md40APAC",
      "gamma.md75EMEA",
      "alpha.md120EMEA",
    ]);

    await user.click(screen.getByRole("button", { name: "Size" }));
    bodyRows = within(table).getAllByRole("row").slice(1);
    expect(bodyRows.map((r) => r.textContent)).toEqual([
      "alpha.md120EMEA",
      "gamma.md75EMEA",
      "beta.md40APAC",
    ]);
  });

  it("applies a local filter when FilterTable is not an enabled action", async () => {
    const user = userEvent.setup();
    render(<DataTableView id="t1" columns={columns} rows={rows} />);

    await user.selectOptions(screen.getByLabelText("Filter column"), "region");
    await user.type(screen.getByLabelText("Filter value"), "EMEA");
    await user.click(screen.getByRole("button", { name: "Apply filter" }));

    const table = screen.getByTestId("data-table");
    expect(screen.getByText("2 of 3 rows")).toBeVisible();
    expect(within(table).getByText("alpha.md")).toBeVisible();
    expect(within(table).queryByText("beta.md")).toBeNull();

    await user.click(screen.getByRole("button", { name: "Clear filter" }));
    expect(screen.getByText("3 of 3 rows")).toBeVisible();
    expect(within(table).getByText("beta.md")).toBeVisible();
  });

  it("renders the empty state for no rows and for a filter with no matches", async () => {
    const user = userEvent.setup();
    const { rerender } = render(<DataTableView id="empty" columns={columns} rows={[]} />);
    expect(screen.getByText("No data")).toBeVisible();

    rerender(<DataTableView id="t1" columns={columns} rows={rows} />);
    await user.type(screen.getByLabelText("Filter value"), "zzz");
    await user.click(screen.getByRole("button", { name: "Apply filter" }));
    expect(screen.getByText("No rows match the filter")).toBeVisible();
    expect(screen.getByText("0 of 3 rows")).toBeVisible();
  });

  it("rejects invalid props at the schema before render", () => {
    expect(() =>
      DataTablePropsSchema.parse({ id: "t", rows: [], columns: [{ key: "n", label: "N", format: "bogus" }] }),
    ).toThrow();
    expect(() =>
      DataTablePropsSchema.parse({ id: "t", columns: [{ key: "n", label: "N" }], rows: [{ n: { nested: 1 } }] }),
    ).toThrow();
    expect(() => DataTablePropsSchema.parse({ id: "t", columns: [], rows: [] })).toThrow();
  });
});

const tableSource = [
  'root = Stack([table], "md")',
  'table = DataTable("artifacts", [{key: "name", label: "Name"}, {key: "region", label: "Region"}], [{name: "alpha.md", region: "EMEA"}, {name: "beta.md", region: "APAC"}], ["FilterTable", "ExportTable"])',
].join("\n");

describe("GUI-05 DataTable FilterTable dispatch and result application", () => {
  it("dispatches FilterTable with tableId/column/value through the Renderer", async () => {
    const onAction = vi.fn();
    const user = userEvent.setup();
    render(
      <GenerativeMessage
        response={tableSource}
        isStreaming={false}
        messageId={MESSAGE_ID}
        onAction={onAction}
        throttleMs={0}
      />,
    );

    await user.selectOptions(screen.getByLabelText("Filter column"), "region");
    await user.type(screen.getByLabelText("Filter value"), "EMEA");
    await user.click(screen.getByRole("button", { name: "Apply filter" }));

    expect(onAction).toHaveBeenCalledTimes(1);
    const [messageId, event] = onAction.mock.calls[0] as unknown as [
      string,
      { type: string; params: Record<string, unknown> },
    ];
    expect(messageId).toBe(MESSAGE_ID);
    expect(event.type).toBe("FilterTable");
    expect(event.params).toEqual({ tableId: "artifacts", column: "region", value: "EMEA" });
  });

  it("applies returned FilterTable rows and renders the success summary", async () => {
    const fetchMock = mockFetchJson(200, {
      status: "ok",
      result: {
        tableId: "artifacts",
        column: "region",
        value: "EMEA",
        columns: [
          { key: "name", label: "Name" },
          { key: "region", label: "Region" },
        ],
        rows: [{ name: "alpha.md", region: "EMEA" }],
        count: 1,
      },
    });
    const user = userEvent.setup();
    render(
      <GenerativeMessage response={tableSource} isStreaming={false} messageId={MESSAGE_ID} throttleMs={0} />,
    );

    await user.type(screen.getByLabelText("Filter value"), "EMEA");
    await user.click(screen.getByRole("button", { name: "Apply filter" }));

    const success = await screen.findByTestId("generative-action-success");
    expect(success).toHaveTextContent(/1 row match for region = EMEA/);
    expect(fetchMock).toHaveBeenCalledTimes(1);

    const table = screen.getByTestId("data-table");
    expect(within(table).getByText("alpha.md")).toBeVisible();
    expect(within(table).queryByText("beta.md")).toBeNull();

    await waitFor(() => expect(screen.getByText("1 of 1 rows")).toBeVisible());
  });

  it("dispatches ExportTable and shows the exported filename", async () => {
    mockFetchJson(200, {
      status: "ok",
      result: { tableId: "artifacts", filename: "artifacts.csv", artifact_id: "a1" },
    });
    const user = userEvent.setup();
    render(
      <GenerativeMessage response={tableSource} isStreaming={false} messageId={MESSAGE_ID} throttleMs={0} />,
    );

    await user.click(screen.getByRole("button", { name: "Export CSV" }));

    expect(await screen.findByText("Exported artifacts.csv")).toBeVisible();
    expect(await screen.findByTestId("generative-action-success")).toHaveTextContent(
      "Exported artifacts.csv",
    );
  });
});

describe("GUI-05 DataTableView typed props", () => {
  it("accepts representative typed props", () => {
    const props: DataTableProps = { id: "t9", columns, rows, actions: ["FilterTable"] };
    render(<DataTableView {...props} />);
    expect(screen.getByTestId("data-table")).toBeVisible();
  });
});
