import { createContext, useContext, type ReactNode } from "react";

/**
 * The most recent successful generative action (GUI-05). GUI-04's
 * dispatcher stored success results in `useAction` but only errors
 * reached the UI; components now read the last outcome through this
 * context so a `FilterTable` result can replace a table's rows, a
 * `SubmitForm` result can confirm a form, and `GenerativeMessage` can
 * render a success summary. The default value keeps standalone
 * component previews (outside a `GenerativeMessage`) presentational.
 */
export interface GenerativeActionOutcome {
  action: string;
  result: unknown;
}

export interface GenerativeActionResultContextValue {
  outcome: GenerativeActionOutcome | null;
  pending: boolean;
}

const DEFAULT_VALUE: GenerativeActionResultContextValue = { outcome: null, pending: false };

export const GenerativeActionResultContext =
  createContext<GenerativeActionResultContextValue>(DEFAULT_VALUE);

export function GenerativeActionResultProvider({
  outcome,
  pending,
  children,
}: {
  outcome: GenerativeActionOutcome | null;
  pending: boolean;
  children: ReactNode;
}) {
  return (
    <GenerativeActionResultContext.Provider value={{ outcome, pending }}>
      {children}
    </GenerativeActionResultContext.Provider>
  );
}

export function useGenerativeActionOutcome(): GenerativeActionResultContextValue {
  return useContext(GenerativeActionResultContext);
}

export type PrimitiveCell = string | number | boolean | null;
export type PrimitiveRow = Record<string, PrimitiveCell>;

function isRecord(value: unknown): value is Record<string, unknown> {
  return value != null && typeof value === "object" && !Array.isArray(value);
}

function isPrimitiveCell(value: unknown): value is PrimitiveCell {
  return (
    value === null ||
    typeof value === "string" ||
    typeof value === "number" ||
    typeof value === "boolean"
  );
}

/** Row count carried by an action result (`count`, else the rows array). */
export function countFromResult(result: unknown): number | null {
  if (!isRecord(result)) return null;
  if (typeof result.count === "number" && Number.isFinite(result.count)) return result.count;
  for (const key of ["rows", "projects", "artifacts", "sessions"]) {
    const value = result[key];
    if (Array.isArray(value)) return value.length;
  }
  return null;
}

/**
 * Rows from a `FilterTable` outcome for one table: the result must be a
 * FilterTable success whose `tableId` matches (when it carries one),
 * with an array of primitive-cell row objects. Anything else is null so
 * the table keeps its declared rows.
 */
export function rowsForFilterTable(
  outcome: GenerativeActionOutcome | null,
  tableId: string,
): PrimitiveRow[] | null {
  if (outcome?.action !== "FilterTable" || !isRecord(outcome.result)) return null;
  const result = outcome.result;
  if (typeof result.tableId === "string" && result.tableId !== tableId) return null;
  if (!Array.isArray(result.rows)) return null;
  const rows: PrimitiveRow[] = [];
  for (const row of result.rows.slice(0, 500)) {
    if (!isRecord(row)) return null;
    const cleaned: PrimitiveRow = {};
    for (const [key, value] of Object.entries(row)) {
      cleaned[key] = isPrimitiveCell(value) ? value : null;
    }
    rows.push(cleaned);
  }
  return rows;
}

/** Exported filename from an `ExportTable` outcome for one table. */
export function exportFilenameFor(
  outcome: GenerativeActionOutcome | null,
  tableId: string,
): string | null {
  if (outcome?.action !== "ExportTable" || !isRecord(outcome.result)) return null;
  const result = outcome.result;
  if (typeof result.tableId === "string" && result.tableId !== tableId) return null;
  return typeof result.filename === "string" && result.filename !== "" ? result.filename : null;
}

/** True when a `SubmitForm` outcome confirms the given form. */
export function isSubmitFormOutcomeFor(
  outcome: GenerativeActionOutcome | null,
  formId: string,
): boolean {
  if (outcome?.action !== "SubmitForm" || !isRecord(outcome.result)) return false;
  const result = outcome.result;
  return typeof result.formId !== "string" || result.formId === formId;
}

/** One-line human summary of a successful action result (GUI-05). */
export function summarizeActionOutcome(outcome: GenerativeActionOutcome): string {
  const { action, result } = outcome;
  const record = isRecord(result) ? result : null;
  const count = countFromResult(result);
  switch (action) {
    case "FilterTable": {
      const rowsText = count === null ? "Rows" : `${count} ${count === 1 ? "row" : "rows"}`;
      const where =
        record && typeof record.column === "string" && typeof record.value === "string"
          ? ` for ${record.column} = ${record.value}`
          : "";
      return `${rowsText} match${where}.`;
    }
    case "RefreshData":
      return count === null ? "Data refreshed." : `${count} ${count === 1 ? "row" : "rows"} loaded.`;
    case "ExportTable": {
      const filename =
        record && typeof record.filename === "string" ? record.filename : "the table";
      return `Exported ${filename}.`;
    }
    case "SubmitForm": {
      const formId = record && typeof record.formId === "string" ? record.formId : null;
      return formId ? `Form ${formId} submitted.` : "Form submitted.";
    }
    default:
      return "Action completed.";
  }
}
