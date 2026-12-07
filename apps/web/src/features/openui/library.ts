import { createLibrary, type PromptOptions } from "@openuidev/react-lang";

import { actions } from "./actions";
import { Badge } from "./components/Badge";
import { Button } from "./components/Button";
import { Callout } from "./components/Callout";
import { Chart } from "./components/Chart";
import { DataTable } from "./components/DataTable";
import { Form } from "./components/Form";
import { Card, Grid, Stack } from "./components/Layout";
import { Metric } from "./components/Metric";
import { Progress } from "./components/Progress";
import { Tabs } from "./components/Tabs";
import { Text } from "./components/Text";
import { assertValidRegistry } from "./registry-validation";

/**
 * ISHTAR's approved OpenUI registry (ADR-005, GUI-01). This module is the
 * single TypeScript-owned source of truth; `pnpm openui:export` derives
 * the committed contracts in contracts/openui/ from it. Bump
 * REGISTRY_VERSION whenever the registry hash changes (the export script
 * refuses to write a changed hash under the same version).
 */
export const REGISTRY_VERSION = "1.1.0";

export const LIBRARY_ID = "ishtar-v1";

/**
 * The registry hash the browser renders against (GUI-04): the
 * `hash` in `contracts/openui/version.json`, which `pnpm
 * openui:export` derives from this library and the server embeds.
 * Action calls carry it so a stale browser gets a 409
 * `registry_version_mismatch` instead of silent schema drift. The
 * drift test in `library.test.tsx` pins this constant to the
 * committed contract — bump it together with `REGISTRY_VERSION`
 * whenever `pnpm openui:export` reports a new hash.
 */
export const REGISTRY_HASH =
  "sha256:b2384298b7710a88faa22b5dafc480dad2c1079419697b0ef0e080cd5a9b44b8";

export const components = [
  Stack,
  Grid,
  Card,
  Text,
  Metric,
  DataTable,
  Chart,
  Form,
  Button,
  Badge,
  Progress,
  Tabs,
  Callout,
] as const;

export { actions };

assertValidRegistry(components, actions);

export const library = createLibrary({
  id: LIBRARY_ID,
  root: "Stack",
  components: [...components],
  actions: [...actions],
});

const dashboardExample = [
  'root = Stack([title, metrics, table], "md")',
  'title = Text("Project overview", "h1", "default")',
  'metrics = Grid([m1, m2], 2, "md")',
  'm1 = Metric("Projects", "3", "+1", "up")',
  'm2 = Metric("Artifacts", "12")',
  'table = DataTable("artifacts", [{key: "name", label: "Name"}, {key: "size", label: "Size", format: "number"}], [{name: "plan.md", size: 120}, {name: "notes.md", size: 40}])',
].join("\n");

const formExample = [
  'root = Stack([note, form], "md")',
  'note = Callout("info", "Review", "Confirm the details below.")',
  'form = Form("project-form", [{name: "title", label: "Title", kind: "text", required: true}])',
].join("\n");

export const libraryPromptOptions: PromptOptions = {
  preamble:
    "You are ISHTAR's generative UI composer. Output only OpenUI Lang for the requested interface, using only the registered components and actions listed in this prompt.",
  additionalRules: [
    "Output only OpenUI Lang. No markdown fences, prose, HTML, or JavaScript.",
    "Use only components and actions listed in this prompt; never invent component, action, table, query, or form IDs.",
    "root must be a Stack, and every statement except root must be reachable from root.",
    "Component arguments are positional; follow the order in each signature.",
    "Charts accept data arrays only. Tables accept columns and rows with primitive cells.",
    "If the request cannot be expressed with the registered components, output a Callout explaining why.",
  ],
  examples: [dashboardExample, formExample],
};
