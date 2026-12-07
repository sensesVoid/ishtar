import { defineAction } from "@openuidev/react-lang";
import { z } from "zod/v4";

/**
 * Backend actions a generated interface may request (GUI-01 registry,
 * GUI-04 dispatcher). Installed @openuidev/react-lang 1.2.1 spells the
 * params schema `params:` (the Phase 2 plan example said `schema:`);
 * `defineAction` itself is exported by both react-lang and lang-core.
 */

export const FilterTable = defineAction({
  name: "FilterTable",
  description: "Filter a table by column and value.",
  params: z.object({
    tableId: z.string().min(1),
    column: z.string().min(1),
    value: z.string(),
  }),
});

export const RefreshData = defineAction({
  name: "RefreshData",
  description: "Re-run a read-only data query.",
  params: z.object({
    queryId: z.string().min(1),
  }),
});

export const ExportTable = defineAction({
  name: "ExportTable",
  description: "Create a CSV artifact from a table.",
  params: z.object({
    tableId: z.string().min(1),
    filename: z.string().min(1),
  }),
});

export const SubmitForm = defineAction({
  name: "SubmitForm",
  description: "Submit an approved form to a backend action.",
  params: z.object({
    formId: z.string().min(1),
    // Form values are a bounded record of submitted field values, not a
    // top-level unknown prop (see registry-validation.ts).
    values: z.record(z.string(), z.unknown()),
  }),
});

export const actions = [FilterTable, RefreshData, ExportTable, SubmitForm] as const;

export type IshtarAction = (typeof actions)[number];
