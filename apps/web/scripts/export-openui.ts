import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import type { LibraryJSONSchema } from "@openuidev/lang-core";

import { library, libraryPromptOptions, REGISTRY_VERSION } from "../src/features/openui/library";
import { canonicalJson } from "../src/features/openui/registry-validation";

/**
 * GUI-01 contract export (ADR-005).
 *
 * Writes contracts/openui/{library.json,prompt.md,version.json} from the
 * TypeScript-owned registry. Output is deterministic: JSON is emitted
 * with sorted keys and `generated_at` is preserved while the registry
 * hash is unchanged. A changed hash under the same REGISTRY_VERSION is
 * an error until the version is bumped in library.ts. `--check` mode
 * regenerates in memory and fails on any drift instead of writing.
 */

export interface RegistryVersionFile {
  package: string;
  version: string;
  registry_version?: string;
  hash: string;
  generated_at: string;
}

const PACKAGE_NAME = "@openuidev/react-lang";

export function computeRegistryHash(schema: LibraryJSONSchema): string {
  const digest = createHash("sha256").update(canonicalJson(schema)).digest("hex");
  return `sha256:${digest}`;
}

export function assertHashChangeAllowed(
  existing: RegistryVersionFile | null,
  hash: string,
  registryVersion: string,
): void {
  if (!existing || existing.hash === hash) return;
  if (existing.registry_version !== registryVersion) return;
  throw new Error(
    `OpenUI registry hash changed (${existing.hash} -> ${hash}) without a version bump. ` +
      `Bump REGISTRY_VERSION in apps/web/src/features/openui/library.ts ` +
      `(currently "${registryVersion}") and re-run pnpm openui:export.`,
  );
}

export function resolveGeneratedAt(
  existing: RegistryVersionFile | null,
  hash: string,
  now: string,
): string {
  if (existing && existing.hash === hash && typeof existing.generated_at === "string") {
    return existing.generated_at;
  }
  return now;
}

export interface ContractContents {
  libraryJson: string;
  promptMd: string;
  versionJson: string;
  version: RegistryVersionFile;
  hash: string;
}

export function buildContractContents(
  existing: RegistryVersionFile | null,
  now: string = new Date().toISOString(),
  packageVersion: string = installedReactLangVersion(),
): ContractContents {
  const schema = library.toJSONSchema();
  const hash = computeRegistryHash(schema);
  assertHashChangeAllowed(existing, hash, REGISTRY_VERSION);

  const version: RegistryVersionFile = {
    package: PACKAGE_NAME,
    version: packageVersion,
    registry_version: REGISTRY_VERSION,
    hash,
    generated_at: resolveGeneratedAt(existing, hash, now),
  };

  const prompt = library.prompt(libraryPromptOptions);
  return {
    libraryJson: `${canonicalJson({ ...schema, registry_hash: hash })}\n`,
    promptMd: prompt.endsWith("\n") ? prompt : `${prompt}\n`,
    versionJson: `${canonicalJson(version)}\n`,
    version,
    hash,
  };
}

function installedReactLangVersion(): string {
  const require = createRequire(import.meta.url);
  // react-lang's package "exports" only exposes ".", so resolve the entry
  // point and read the package.json sitting two directories above dist/.
  let entryPoint: string;
  try {
    entryPoint = require.resolve("@openuidev/react-lang/package.json");
  } catch {
    entryPoint = join(dirname(require.resolve("@openuidev/react-lang")), "..", "package.json");
  }
  const parsed = JSON.parse(readFileSync(entryPoint, "utf8")) as { version: string };
  return parsed.version;
}

function contractsDir(): string {
  // apps/web/scripts -> repo root is three levels up.
  const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "../../..");
  return join(repoRoot, "contracts", "openui");
}

function readExistingVersion(dir: string): RegistryVersionFile | null {
  const path = join(dir, "version.json");
  if (!existsSync(path)) return null;
  return JSON.parse(readFileSync(path, "utf8")) as RegistryVersionFile;
}

function main(): void {
  const checkOnly = process.argv.includes("--check");
  const dir = contractsDir();
  const existing = readExistingVersion(dir);
  const contents = buildContractContents(existing);

  const files: Record<string, string> = {
    "library.json": contents.libraryJson,
    "prompt.md": contents.promptMd,
    "version.json": contents.versionJson,
  };

  if (checkOnly) {
    const drifted: string[] = [];
    for (const [name, expected] of Object.entries(files)) {
      const path = join(dir, name);
      if (!existsSync(path) || readFileSync(path, "utf8") !== expected) drifted.push(name);
    }
    if (drifted.length > 0) {
      throw new Error(
        `OpenUI contract drift in ${drifted.join(", ")}. Run pnpm openui:export and commit the result.`,
      );
    }
    console.log(`OpenUI contracts are up to date (${contents.hash}).`);
    return;
  }

  mkdirSync(dir, { recursive: true });
  for (const [name, content] of Object.entries(files)) {
    writeFileSync(join(dir, name), content, "utf8");
  }
  console.log(`Exported OpenUI contracts to contracts/openui (${contents.hash}).`);
}

const entryPoint = process.argv[1] ? resolve(process.argv[1]) : "";
if (entryPoint !== "" && entryPoint === fileURLToPath(import.meta.url)) {
  try {
    main();
  } catch (error) {
    console.error(error instanceof Error ? error.message : error);
    process.exitCode = 1;
  }
}
