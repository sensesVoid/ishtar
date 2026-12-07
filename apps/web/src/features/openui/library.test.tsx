import { readFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

import { render, screen } from "@testing-library/react";
import { createParser, Renderer } from "@openuidev/react-lang";
import { z } from "zod/v4";
import { describe, expect, it } from "vitest";

import {
  assertHashChangeAllowed,
  buildContractContents,
  computeRegistryHash,
  type RegistryVersionFile,
} from "../../../scripts/export-openui";
import { actions } from "./actions";
import {
  components,
  library,
  libraryPromptOptions,
  REGISTRY_HASH,
  REGISTRY_VERSION,
} from "./library";
import {
  findDuplicateNames,
  schemaDepth,
  topLevelAnyUnknownProps,
  validateRegistry,
} from "./registry-validation";

const EXPECTED_COMPONENTS = [
  "Stack",
  "Grid",
  "Card",
  "Text",
  "Metric",
  "DataTable",
  "Chart",
  "Form",
  "Button",
  "Badge",
  "Progress",
  "Tabs",
  "Callout",
];

const EXPECTED_ACTIONS = ["FilterTable", "RefreshData", "ExportTable", "SubmitForm"];

const contractsDir = join(
  dirname(fileURLToPath(import.meta.url)),
  "../../../../../contracts/openui",
);

function contractsFile(name: string): string {
  return readFileSync(join(contractsDir, name), "utf8");
}

describe("GUI-01 registry shape", () => {
  it("registers exactly the approved components, in plan order, under Stack", () => {
    expect(components.map((c) => c.name)).toEqual(EXPECTED_COMPONENTS);
    expect(Object.keys(library.components)).toEqual(EXPECTED_COMPONENTS);
    expect(library.root).toBe("Stack");
    expect(library.id).toBe("ishtar-v1");
  });

  it("registers exactly the approved actions with parseable params schemas", () => {
    expect(actions.map((a) => a.name)).toEqual(EXPECTED_ACTIONS);

    const filter = actions[0];
    expect(filter.params.parse({ tableId: "t1", column: "region", value: "EMEA" })).toEqual({
      tableId: "t1",
      column: "region",
      value: "EMEA",
    });
    expect(() => filter.params.parse({ tableId: "t1" })).toThrow();

    const submit = actions[3];
    expect(
      submit.params.parse({ formId: "f1", values: { title: "Plan", count: 2, ok: true } }),
    ).toEqual({ formId: "f1", values: { title: "Plan", count: 2, ok: true } });
  });

  it("gives every component and action a non-empty description", () => {
    for (const component of components) {
      expect(component.description.trim().length, component.name).toBeGreaterThan(0);
    }
    for (const action of actions) {
      expect(action.description.trim().length, action.name).toBeGreaterThan(0);
    }
  });

  it("passes registry validation with no issues", () => {
    expect(validateRegistry(components, actions)).toEqual([]);
  });
});

describe("GUI-01 registry validation rules", () => {
  it("detects duplicate component and action names", () => {
    expect(findDuplicateNames(["Text", "Metric", "Text"])).toEqual(["Text"]);

    const issues = validateRegistry(
      [
        { name: "Text", description: "One.", props: z.object({ text: z.string() }) },
        { name: "Text", description: "Two.", props: z.object({ text: z.string() }) },
      ],
      [
        { name: "RefreshData", description: "One.", params: z.object({ queryId: z.string() }) },
        { name: "RefreshData", description: "Two.", params: z.object({ queryId: z.string() }) },
      ],
    );
    expect(issues.some((issue) => issue.includes('Duplicate component name "Text"'))).toBe(true);
    expect(issues.some((issue) => issue.includes('Duplicate action name "RefreshData"'))).toBe(
      true,
    );
  });

  it("rejects top-level z.any()/z.unknown() props, including optional ones", () => {
    expect(topLevelAnyUnknownProps(z.object({ ok: z.string() }))).toEqual([]);
    expect(topLevelAnyUnknownProps(z.object({ bad: z.any() }))).toEqual(["bad"]);
    expect(topLevelAnyUnknownProps(z.object({ bad: z.unknown().optional() }))).toEqual(["bad"]);
    expect(topLevelAnyUnknownProps(z.object({ bad: z.union([z.string(), z.any()]) }))).toEqual([
      "bad",
    ]);

    // A record of form values is not a top-level any/unknown prop (plan example).
    expect(
      topLevelAnyUnknownProps(
        z.object({ values: z.record(z.string(), z.unknown()) }),
      ),
    ).toEqual([]);
  });

  it("bounds nested schema depth at 3 container levels", () => {
    const shallow = z.array(z.object({ name: z.string(), values: z.array(z.number()) }));
    expect(schemaDepth(shallow)).toBe(3);

    const deep = z.array(
      z.object({ a: z.array(z.object({ b: z.array(z.string()) })) }),
    );
    expect(schemaDepth(deep)).toBeGreaterThan(3);

    const issues = validateRegistry(
      [{ name: "Deep", description: "Too deep.", props: z.object({ field: deep }) }],
      [],
    );
    expect(issues.some((issue) => issue.includes('"Deep.field"'))).toBe(true);
  });
});

describe("GUI-01 prompt and rendering smoke checks", () => {
  const dashboardExample = libraryPromptOptions.examples?.[0] ?? "";

  it("parses every prompt example without errors", () => {
    const parser = createParser(library.toJSONSchema(), library.root);
    for (const example of libraryPromptOptions.examples ?? []) {
      const result = parser.parse(example);
      expect(result.meta.errors).toEqual([]);
      expect(result.root?.typeName).toBe("Stack");
    }
    expect(dashboardExample).toContain("root = Stack");
  });

  it("generates a prompt naming the component signatures and rules", () => {
    const prompt = library.prompt(libraryPromptOptions);
    expect(prompt).toContain("Metric(label: string");
    expect(prompt).toContain("Output only OpenUI Lang");
    expect(prompt).toContain("@FilterTable");
  });

  it("renders the dashboard example through Renderer", () => {
    render(<Renderer response={dashboardExample} library={library} isStreaming={false} />);
    expect(screen.getByText("Project overview")).toBeInTheDocument();
    expect(screen.getByText("Projects")).toBeInTheDocument();
    expect(screen.getByText("plan.md")).toBeInTheDocument();
  });
});

describe("GUI-01 contract export", () => {
  it("is deterministic: same library produces byte-identical contents and hash", () => {
    const existing: RegistryVersionFile = {
      package: "@openuidev/react-lang",
      version: "1.2.1",
      registry_version: REGISTRY_VERSION,
      hash: computeRegistryHash(library.toJSONSchema()),
      generated_at: "2026-12-07T00:00:00.000Z",
    };
    const first = buildContractContents(existing);
    const second = buildContractContents(existing);
    expect(second.libraryJson).toBe(first.libraryJson);
    expect(second.promptMd).toBe(first.promptMd);
    expect(second.versionJson).toBe(first.versionJson);
    expect(first.hash).toBe(existing.hash);
  });

  it("embeds the registry hash in both library.json and version.json", () => {
    const existing: RegistryVersionFile = {
      package: "@openuidev/react-lang",
      version: "1.2.1",
      registry_version: REGISTRY_VERSION,
      hash: computeRegistryHash(library.toJSONSchema()),
      generated_at: "2026-12-07T00:00:00.000Z",
    };
    const contents = buildContractContents(existing);
    const parsedLibrary = JSON.parse(contents.libraryJson) as { registry_hash?: string };
    expect(parsedLibrary.registry_hash).toBe(contents.hash);
    expect(contents.version.hash).toBe(contents.hash);
    expect(contents.hash).toMatch(/^sha256:[0-9a-f]{64}$/);
    // GUI-04: the browser-side hash constant rides in every action
    // call; it must pin to the same committed contract hash.
    expect(REGISTRY_HASH).toBe(contents.hash);
  });

  it("fails when the hash changes without a registry version bump", () => {
    const existing: RegistryVersionFile = {
      package: "@openuidev/react-lang",
      version: "1.2.1",
      registry_version: "1.0.0",
      hash: "sha256:old",
      generated_at: "2026-12-07T00:00:00.000Z",
    };
    expect(() => assertHashChangeAllowed(existing, "sha256:new", "1.0.0")).toThrow(
      /version bump/i,
    );
    expect(() => assertHashChangeAllowed(existing, "sha256:new", "1.1.0")).not.toThrow();
    expect(() => assertHashChangeAllowed(existing, "sha256:old", "1.0.0")).not.toThrow();
    expect(() => assertHashChangeAllowed(null, "sha256:new", "1.0.0")).not.toThrow();
  });

  it("matches the committed contracts (drift check)", () => {
    const existing = JSON.parse(contractsFile("version.json")) as RegistryVersionFile;
    const contents = buildContractContents(existing);
    expect(contractsFile("library.json")).toBe(contents.libraryJson);
    expect(contractsFile("prompt.md")).toBe(contents.promptMd);
    expect(contractsFile("version.json")).toBe(contents.versionJson);
  });
});
