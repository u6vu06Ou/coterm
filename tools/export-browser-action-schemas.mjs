import { readFileSync, writeFileSync } from "node:fs";
import { browserActionRegistry, browserActionSchema } from "../src/main/browser/browser-action-registry";
import { browserLocatorSchema } from "../src/shared/browser-schema";
import { z } from "zod";

/**
 * Regenerate the checked-in Rust action contract. This is a development-only
 * oracle: the native desktop never loads the TypeScript registry at runtime.
 */
const output = {
  version: 1,
  locatorStrategies: browserLocatorSchema.options.map((option) => option.shape.strategy.value),
  actions: browserActionRegistry.map((action) => ({
    id: action.id,
    httpName: action.httpName,
    mcpName: action.mcpName,
    description: action.description,
    mutability: action.mutability,
    risk: action.risk,
    approval: action.approval,
    timeoutMs: action.timeoutMs,
    tier: action.tier ?? "core",
    composite: action.composite ?? null,
    // Public discovery keeps the original output schema. Dispatch needs the
    // input view so optional defaults and Zod's key-stripping remain faithful.
    schema: browserActionSchema(action),
    inputSchema: z.toJSONSchema(action.schema, { io: "input" }),
  })),
};
const serialized = `${JSON.stringify(output, null, 2)}\n`;
const destination = new URL("../rust/crates/coterm-browser/src/action-schemas.json", import.meta.url);
if (process.argv.includes("--check")) {
  if (readFileSync(destination, "utf8") !== serialized) {
    console.error("Browser action schemas differ from the TypeScript oracle.");
    process.exitCode = 1;
  } else {
    console.log("PASS: Rust browser action schemas match the TypeScript oracle.");
  }
} else {
  writeFileSync(destination, serialized, { encoding: "utf8", mode: 0o644 });
  console.log(`Wrote ${browserActionRegistry.length} native browser action schemas.`);
}
