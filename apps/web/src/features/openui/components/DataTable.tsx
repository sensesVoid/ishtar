import { useState } from "react";
import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Button as UiButton } from "@/components/ui/button";
import { Input } from "@/components/ui/input";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";
import {
  exportFilenameFor,
  rowsForFilterTable,
  useGenerativeActionOutcome,
  type PrimitiveRow,
} from "../action-result-context";
import { triggerComponentAction, useOptionalTriggerAction } from "../use-action";

const cellSchema = z.union([z.string(), z.number(), z.boolean(), z.null()]);

const columnSchema = z.object({
  key: z.string().min(1),
  label: z.string(),
  align: z.enum(["left", "center", "right"]).optional(),
  format: z.enum(["text", "number", "date", "currency"]).optional(),
});

export const DataTablePropsSchema = z.object({
  id: z.string().min(1),
  columns: z.array(columnSchema).min(1).max(20),
  // Primitive cells only; the 500-row cap keeps streamed renders bounded.
  rows: z.array(z.record(z.string(), cellSchema)).max(500),
  actions: z.array(z.enum(["FilterTable", "ExportTable"])).max(2).optional(),
});

export type DataTableProps = z.infer<typeof DataTablePropsSchema>;
export type DataTableCell = z.infer<typeof cellSchema>;
export type DataTableColumn = z.infer<typeof columnSchema>;

export type SortDirection = "asc" | "desc";

/** Deterministic en-US formatters (shared by rendering and tests). */
const numberFormatter = new Intl.NumberFormat("en-US", { maximumFractionDigits: 3 });
const currencyFormatter = new Intl.NumberFormat("en-US", {
  style: "currency",
  currency: "USD",
  minimumFractionDigits: 2,
  maximumFractionDigits: 2,
});
const dateFormatter = new Intl.DateTimeFormat("en-US", {
  year: "numeric",
  month: "short",
  day: "numeric",
  timeZone: "UTC",
});

function parseDate(cell: DataTableCell): Date | null {
  if (typeof cell !== "string" && typeof cell !== "number") return null;
  const date = new Date(cell);
  return Number.isNaN(date.getTime()) ? null : date;
}

/** Render one primitive cell per its column format (text-as-text only). */
export function formatCellValue(
  cell: DataTableCell | undefined,
  format: DataTableColumn["format"],
): string {
  if (cell === null || cell === undefined) return "";
  if (typeof cell === "number") {
    if (format === "number") return numberFormatter.format(cell);
    if (format === "currency") return currencyFormatter.format(cell);
    if (format === "date") {
      const date = parseDate(cell);
      return date ? dateFormatter.format(date) : String(cell);
    }
    return String(cell);
  }
  if (format === "date") {
    const date = parseDate(cell);
    return date ? dateFormatter.format(date) : String(cell);
  }
  return String(cell);
}

function numericValue(cell: DataTableCell | undefined): number | null {
  if (typeof cell === "number") return Number.isFinite(cell) ? cell : null;
  if (typeof cell === "string" && cell.trim() !== "") {
    const parsed = Number(cell.replace(/[$,]/g, ""));
    return Number.isFinite(parsed) ? parsed : null;
  }
  return null;
}

/** Compare two cells for one column; null/undefined always sort last. */
export function compareCells(
  a: DataTableCell | undefined,
  b: DataTableCell | undefined,
  format: DataTableColumn["format"],
): number {
  const aMissing = a === null || a === undefined;
  const bMissing = b === null || b === undefined;
  if (aMissing || bMissing) return aMissing === bMissing ? 0 : aMissing ? 1 : -1;

  if (format === "date") {
    const aDate = parseDate(a);
    const bDate = parseDate(b);
    if (aDate && bDate) return aDate.getTime() - bDate.getTime();
  }
  if (format === "number" || format === "currency") {
    const aNum = numericValue(a);
    const bNum = numericValue(b);
    if (aNum !== null && bNum !== null) return aNum - bNum;
  }
  if (typeof a === "number" && typeof b === "number") return a - b;
  if (typeof a === "boolean" && typeof b === "boolean") return Number(a) - Number(b);
  return String(a).localeCompare(String(b), "en-US", { numeric: true });
}

/** Stable local sort by one column (original order breaks ties). */
export function sortTableRows(
  rows: readonly PrimitiveRow[],
  columnKey: string,
  direction: SortDirection,
  format?: DataTableColumn["format"],
): PrimitiveRow[] {
  const sign = direction === "asc" ? 1 : -1;
  return rows
    .map((row, index) => ({ row, index }))
    .sort((left, right) => {
      const compared = compareCells(left.row[columnKey], right.row[columnKey], format);
      if (compared === 0) return left.index - right.index;
      // Missing values stay last in both directions (compareCells puts
      // them after present values before the direction is applied).
      const aMissing = left.row[columnKey] == null;
      const bMissing = right.row[columnKey] == null;
      if (aMissing !== bMissing) return aMissing ? 1 : -1;
      return compared * sign;
    })
    .map((entry) => entry.row);
}

/** Local substring filter on one column's plain-text cell value. */
export function filterTableRows(
  rows: readonly PrimitiveRow[],
  columnKey: string,
  value: string,
): PrimitiveRow[] {
  const needle = value.trim().toLowerCase();
  if (needle === "") return [...rows];
  return rows.filter((row) =>
    formatCellValue(row[columnKey], undefined).toLowerCase().includes(needle),
  );
}

const ALIGN_CLASS = {
  left: "text-left",
  center: "text-center",
  right: "text-right",
} as const;

/**
 * Sortable/filterable table (GUI-05). Sorting is always local.
 * Filtering follows the plan rule: when the table's `actions` include
 * `FilterTable`, Apply dispatches the registered action (with
 * `{tableId, column, value}`) and the returned rows — delivered via
 * the action-result context — replace the declared rows; otherwise
 * the filter is applied locally. `ExportTable` in `actions` adds an
 * Export button whose success filename is shown beside the table.
 */
export function DataTableView({ id, columns, rows, actions }: DataTableProps) {
  const triggerAction = useOptionalTriggerAction();
  const { outcome, pending } = useGenerativeActionOutcome();
  const [sort, setSort] = useState<{ key: string; direction: SortDirection } | null>(null);
  const [filterColumn, setFilterColumn] = useState(columns[0]?.key ?? "");
  const [filterValue, setFilterValue] = useState("");
  const [localFilter, setLocalFilter] = useState<{ column: string; value: string } | null>(null);
  const [dismissedOutcome, setDismissedOutcome] = useState<typeof outcome>(null);

  const canFilterRemote = actions?.includes("FilterTable") ?? false;
  const canExport = actions?.includes("ExportTable") ?? false;

  const remoteRows =
    outcome !== null && outcome !== dismissedOutcome ? rowsForFilterTable(outcome, id) : null;
  const sourceRows: readonly PrimitiveRow[] = remoteRows ?? rows;

  let effectiveRows: PrimitiveRow[] = [...sourceRows];
  if (remoteRows === null && localFilter !== null) {
    effectiveRows = filterTableRows(effectiveRows, localFilter.column, localFilter.value);
  }
  const sortColumn = sort ? columns.find((column) => column.key === sort.key) : undefined;
  if (sort) {
    effectiveRows = sortTableRows(effectiveRows, sort.key, sort.direction, sortColumn?.format);
  }

  const filterActive = remoteRows !== null || localFilter !== null;
  const exportFilename = exportFilenameFor(outcome, id);
  const columnSelectId = `openui-filter-${id}-column`;
  const valueInputId = `openui-filter-${id}-value`;

  const applyFilter = () => {
    if (canFilterRemote) {
      setLocalFilter(null);
      triggerComponentAction(triggerAction, "Filter table", undefined, {
        type: "FilterTable",
        params: { tableId: id, column: filterColumn, value: filterValue },
      });
      return;
    }
    setLocalFilter(filterValue.trim() === "" ? null : { column: filterColumn, value: filterValue });
  };

  const clearFilter = () => {
    setLocalFilter(null);
    setFilterValue("");
    if (outcome !== null) setDismissedOutcome(outcome);
  };

  const toggleSort = (key: string) => {
    setSort((prev) =>
      prev?.key === key
        ? { key, direction: prev.direction === "asc" ? "desc" : "asc" }
        : { key, direction: "asc" },
    );
  };

  return (
    <div id={id} data-testid="data-table">
      <div className="mb-2 flex flex-wrap items-center gap-2">
        <label htmlFor={valueInputId} className="text-sm font-medium">
          Filter
        </label>
        <select
          id={columnSelectId}
          aria-label="Filter column"
          value={filterColumn}
          onChange={(event) => setFilterColumn(event.target.value)}
          className="flex h-9 rounded-md border border-input bg-background px-2 text-sm"
        >
          {columns.map((column) => (
            <option key={column.key} value={column.key}>
              {column.label}
            </option>
          ))}
        </select>
        <Input
          id={valueInputId}
          aria-label="Filter value"
          value={filterValue}
          onChange={(event) => setFilterValue(event.target.value)}
          className="h-9 w-40"
        />
        <UiButton type="button" size="sm" variant="secondary" disabled={pending} onClick={applyFilter}>
          Apply filter
        </UiButton>
        {filterActive ? (
          <UiButton type="button" size="sm" variant="ghost" disabled={pending} onClick={clearFilter}>
            Clear filter
          </UiButton>
        ) : null}
        {canExport ? (
          <UiButton
            type="button"
            size="sm"
            variant="outline"
            disabled={pending}
            onClick={() =>
              triggerComponentAction(triggerAction, "Export table", undefined, {
                type: "ExportTable",
                params: { tableId: id, filename: `${id}.csv` },
              })
            }
          >
            Export CSV
          </UiButton>
        ) : null}
        <span aria-live="polite" className="text-xs text-muted-foreground">
          {`${effectiveRows.length} of ${sourceRows.length} rows`}
        </span>
      </div>
      {exportFilename ? (
        <p role="status" className="mb-2 text-sm text-green-700 dark:text-green-400">
          {`Exported ${exportFilename}`}
        </p>
      ) : null}
      <Table>
        <TableHeader>
          <TableRow>
            {columns.map((column) => {
              const isSorted = sort?.key === column.key;
              return (
                <TableHead
                  key={column.key}
                  className={cn(ALIGN_CLASS[column.align ?? "left"])}
                  aria-sort={isSorted ? (sort.direction === "asc" ? "ascending" : "descending") : undefined}
                >
                  <button
                    type="button"
                    aria-label={column.label}
                    onClick={() => toggleSort(column.key)}
                    className={cn(
                      "inline-flex w-full items-center gap-1 hover:text-foreground",
                      ALIGN_CLASS[column.align ?? "left"] === "text-right" && "justify-end",
                      ALIGN_CLASS[column.align ?? "left"] === "text-center" && "justify-center",
                    )}
                  >
                    {column.label}
                    <span aria-hidden="true">{isSorted ? (sort.direction === "asc" ? "▲" : "▼") : ""}</span>
                  </button>
                </TableHead>
              );
            })}
          </TableRow>
        </TableHeader>
        <TableBody>
          {effectiveRows.length === 0 ? (
            <TableRow>
              <TableCell colSpan={columns.length} className="text-muted-foreground">
                {filterActive ? "No rows match the filter" : "No data"}
              </TableCell>
            </TableRow>
          ) : (
            effectiveRows.map((row, rowIndex) => (
              <TableRow key={rowIndex}>
                {columns.map((column) => (
                  <TableCell key={column.key} className={cn(ALIGN_CLASS[column.align ?? "left"])}>
                    {formatCellValue(row[column.key], column.format)}
                  </TableCell>
                ))}
              </TableRow>
            ))
          )}
        </TableBody>
      </Table>
    </div>
  );
}

export const DataTable = defineComponent({
  name: "DataTable",
  description:
    "A sortable/filterable table with bounded columns and primitive-cell rows (max 500). columns items are {key, label, align?, format?}; rows are objects keyed by column key with string|number|boolean|null cells. Sorting is local; filtering dispatches FilterTable when listed in actions, otherwise filters locally. actions may include FilterTable and ExportTable.",
  props: DataTablePropsSchema,
  component: ({ props }) => <DataTableView {...props} />,
});
