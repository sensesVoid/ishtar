import { defineComponent } from "@openuidev/react-lang";
import { z } from "zod/v4";

import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { cn } from "@/lib/utils";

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

function cellText(cell: DataTableCell | undefined): string {
  if (cell === null || cell === undefined) return "";
  return String(cell);
}

const ALIGN_CLASS = {
  left: "text-left",
  center: "text-center",
  right: "text-right",
} as const;

export function DataTableView({ id, columns, rows }: DataTableProps) {
  return (
    <div id={id}>
      <Table>
        <TableHeader>
          <TableRow>
            {columns.map((column) => (
              <TableHead
                key={column.key}
                className={cn(ALIGN_CLASS[column.align ?? "left"])}
              >
                {column.label}
              </TableHead>
            ))}
          </TableRow>
        </TableHeader>
        <TableBody>
          {rows.length === 0 ? (
            <TableRow>
              <TableCell colSpan={columns.length} className="text-muted-foreground">
                No data
              </TableCell>
            </TableRow>
          ) : (
            rows.map((row, rowIndex) => (
              <TableRow key={rowIndex}>
                {columns.map((column) => (
                  <TableCell key={column.key} className={cn(ALIGN_CLASS[column.align ?? "left"])}>
                    {cellText(row[column.key])}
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
    "A table with bounded columns and primitive-cell rows (max 500). columns items are {key, label, align?, format?}; rows are objects keyed by column key with string|number|boolean|null cells.",
  props: DataTablePropsSchema,
  component: ({ props }) => <DataTableView {...props} />,
});
