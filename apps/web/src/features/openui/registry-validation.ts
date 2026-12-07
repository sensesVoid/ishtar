/**
 * Pure validation helpers for the ISHTAR OpenUI registry (GUI-01).
 *
 * These rules come from the Phase 2 plan: no duplicate component/action
 * names, every entry has a description, no prop is `z.any()`/`z.unknown()`
 * at the top level, and nested schemas stay within 3 container levels
 * (arrays, records, objects). The export script and the unit tests share
 * this module so the committed contract cannot drift from the rules.
 */

export interface ComponentLike {
  name: string;
  description?: string;
  props: unknown;
}

export interface ActionLike {
  name: string;
  description?: string;
  params: unknown;
}

interface ZodDefLike {
  type?: string;
  innerType?: unknown;
  element?: unknown;
  valueType?: unknown;
  options?: readonly unknown[];
  items?: readonly unknown[];
  shape?: Record<string, unknown>;
  getter?: () => unknown;
  in?: unknown;
  out?: unknown;
}

interface ZodLike {
  _zod?: { def?: ZodDefLike };
  shape?: Record<string, unknown>;
}

const MAX_SCHEMA_DEPTH = 3;
const WRAPPER_TYPES = new Set(["optional", "default", "nullable", "readonly", "nonoptional"]);

function defOf(schema: unknown): ZodDefLike | undefined {
  if (typeof schema !== "object" || schema === null) return undefined;
  return (schema as ZodLike)._zod?.def;
}

function shapeOf(schema: unknown): Record<string, unknown> {
  const like = schema as ZodLike;
  return like.shape ?? defOf(schema)?.shape ?? {};
}

/** Unwrap optional/default/nullable/lazy wrappers to the core schema. */
function unwrap(schema: unknown, seen = new Set<unknown>()): unknown {
  let current = schema;
  while (current !== null && typeof current === "object" && !seen.has(current)) {
    seen.add(current);
    const def = defOf(current);
    if (!def) return current;
    if (def.type && WRAPPER_TYPES.has(def.type)) {
      current = def.innerType;
      continue;
    }
    if (def.type === "lazy" && def.getter) {
      current = def.getter();
      continue;
    }
    return current;
  }
  return current;
}

/** Return duplicate names, in the order their second occurrence appears. */
export function findDuplicateNames(names: readonly string[]): string[] {
  const seen = new Set<string>();
  const duplicates: string[] = [];
  for (const name of names) {
    if (seen.has(name) && !duplicates.includes(name)) duplicates.push(name);
    seen.add(name);
  }
  return duplicates;
}

/**
 * Names of top-level props whose (unwrapped) schema is `z.any()` or
 * `z.unknown()`. Nested uses such as `z.record(z.string(), z.unknown())`
 * for form values are data records, not top-level any/unknown props.
 */
export function topLevelAnyUnknownProps(schema: unknown): string[] {
  const flagged: string[] = [];
  for (const [prop, field] of Object.entries(shapeOf(schema))) {
    const core = unwrap(field);
    const type = defOf(core)?.type;
    if (type === "any" || type === "unknown") {
      flagged.push(prop);
    } else if (type === "union") {
      const options = defOf(core)?.options ?? [];
      const hasAnyUnknown = options.some((option) => {
        const optionType = defOf(unwrap(option))?.type;
        return optionType === "any" || optionType === "unknown";
      });
      if (hasAnyUnknown) flagged.push(prop);
    }
  }
  return flagged;
}

/**
 * Container nesting depth of a schema: arrays, records, objects and tuples
 * add one level; unions, wrappers and lazy schemas add none; primitives
 * are leaves; registered component schemas are treated as leaves so that
 * recursive layout children stay bounded at the reference site.
 */
export function schemaDepth(
  schema: unknown,
  refSchemas: ReadonlySet<unknown> = new Set(),
): number {
  return depthOf(schema, refSchemas, new Set());
}

function depthOf(schema: unknown, refs: ReadonlySet<unknown>, seen: Set<unknown>): number {
  if (typeof schema !== "object" || schema === null) return 0;
  if (refs.has(schema) || seen.has(schema)) return 0;
  seen.add(schema);
  try {
    const def = defOf(schema);
    if (!def?.type) return 0;
    if (WRAPPER_TYPES.has(def.type)) return depthOf(def.innerType, refs, seen);
    switch (def.type) {
      case "array":
        return 1 + depthOf(def.element, refs, seen);
      case "record":
        return 1 + depthOf(def.valueType, refs, seen);
      case "object": {
        const fields = Object.values(shapeOf(schema));
        return 1 + Math.max(0, ...fields.map((field) => depthOf(field, refs, seen)));
      }
      case "tuple": {
        const items = def.items ?? [];
        return 1 + Math.max(0, ...items.map((item) => depthOf(item, refs, seen)));
      }
      case "union":
        return Math.max(0, ...(def.options ?? []).map((option) => depthOf(option, refs, seen)));
      case "lazy":
        return def.getter ? depthOf(def.getter(), refs, seen) : 0;
      case "pipe":
        return depthOf(def.out ?? def.in, refs, seen);
      default:
        return 0;
    }
  } finally {
    seen.delete(schema);
  }
}

function validateEntries(
  kind: "component" | "action",
  entries: readonly (ComponentLike | ActionLike)[],
  schemaKey: "props" | "params",
  refSchemas: ReadonlySet<unknown>,
  issues: string[],
): void {
  for (const entry of entries) {
    const label = entry.name.trim() === "" ? "(unnamed)" : entry.name;
    if (entry.name.trim() === "") issues.push(`${kind} has an empty name`);
    if (!entry.description || entry.description.trim() === "") {
      issues.push(`${capitalize(kind)} "${label}" has no description`);
    }
    const schema = (entry as unknown as Record<string, unknown>)[schemaKey];
    for (const prop of topLevelAnyUnknownProps(schema)) {
      issues.push(
        `${capitalize(kind)} "${label}.${prop}" uses z.any() or z.unknown() at the top level`,
      );
    }
    for (const [prop, field] of Object.entries(shapeOf(schema))) {
      const depth = schemaDepth(field, refSchemas);
      if (depth > MAX_SCHEMA_DEPTH) {
        issues.push(
          `${capitalize(kind)} "${label}.${prop}" exceeds maximum schema depth ${MAX_SCHEMA_DEPTH} (got ${depth})`,
        );
      }
    }
  }
}

function capitalize(value: string): string {
  return value.charAt(0).toUpperCase() + value.slice(1);
}

/** Collect every registry rule violation; an empty array means valid. */
export function validateRegistry(
  components: readonly ComponentLike[],
  actions: readonly ActionLike[],
): string[] {
  const issues: string[] = [];

  for (const name of findDuplicateNames(components.map((c) => c.name))) {
    issues.push(`Duplicate component name "${name}"`);
  }
  for (const name of findDuplicateNames(actions.map((a) => a.name))) {
    issues.push(`Duplicate action name "${name}"`);
  }
  const componentNames = new Set(components.map((c) => c.name));
  for (const action of actions) {
    if (componentNames.has(action.name)) {
      issues.push(`Component and action name collision "${action.name}"`);
    }
  }

  const refSchemas = new Set<unknown>(components.map((c) => c.props));
  validateEntries("component", components, "props", refSchemas, issues);
  validateEntries("action", actions, "params", refSchemas, issues);
  return issues;
}

export function assertValidRegistry(
  components: readonly ComponentLike[],
  actions: readonly ActionLike[],
): void {
  const issues = validateRegistry(components, actions);
  if (issues.length > 0) {
    throw new Error(`Invalid OpenUI registry:\n${issues.map((issue) => `- ${issue}`).join("\n")}`);
  }
}

/** JSON.stringify with object keys sorted recursively, for stable hashing. */
export function canonicalJson(value: unknown): string {
  return JSON.stringify(sortKeys(value), null, 2);
}

function sortKeys(value: unknown): unknown {
  if (Array.isArray(value)) return value.map(sortKeys);
  if (typeof value === "object" && value !== null) {
    return Object.fromEntries(
      Object.entries(value as Record<string, unknown>)
        .sort(([a], [b]) => (a < b ? -1 : a > b ? 1 : 0))
        .map(([key, entry]) => [key, sortKeys(entry)]),
    );
  }
  return value;
}
