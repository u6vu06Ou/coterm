import { mkdir } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";

const root = fileURLToPath(new URL("../", import.meta.url));
const outfile = resolve(root, "out/browser-sidecar.mjs");

await mkdir(dirname(outfile), { recursive: true });
await build({
  entryPoints: [resolve(root, "tools/browser-sidecar.mjs")],
  outfile,
  bundle: true,
  format: "esm",
  platform: "node",
  target: "node24",
  resolveExtensions: [".ts", ".tsx", ".mjs", ".js", ".json"],
  alias: { "@shared": resolve(root, "src/shared") },
  // Chromium stays entirely in this optional Node sidecar. It is resolved from
  // the sidecar's approved runtime dependencies only when a session launches.
  external: ["playwright"],
  sourcemap: false,
  minify: false,
  logLevel: "silent",
});
console.log("PASS: built standalone browser sidecar at out/browser-sidecar.mjs");
