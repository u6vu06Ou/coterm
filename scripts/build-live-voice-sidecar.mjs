import { mkdir } from "node:fs/promises";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";

import { build } from "esbuild";

const root = fileURLToPath(new URL("../", import.meta.url));
const outfile = resolve(root, "out/live-voice-sidecar.mjs");

await mkdir(dirname(outfile), { recursive: true });
await build({
  entryPoints: [resolve(root, "tools/live-voice-sidecar.mjs")],
  outfile,
  bundle: true,
  format: "esm",
  platform: "node",
  target: "node24",
  resolveExtensions: [".ts", ".tsx", ".mjs", ".js", ".json"],
  alias: { "@shared": resolve(root, "src/shared") },
  // Bundle rtc-node and its ordinary JS dependencies into the reviewed sidecar.
  // Only the platform FFI loader/binary stays external; the package config keeps
  // that loader beside the sidecar and supplies exactly one native platform.
  external: ["@livekit/rtc-ffi-bindings*"],
  banner: {
    // Several engine dependencies are CommonJS and use dynamic built-in
    // requires (events/ws/stream). The real Node sidecar supplies only Node's
    // own createRequire; no renderer or host path is accepted here.
    js: 'import { createRequire as __cotermCreateRequire } from "node:module"; const require = __cotermCreateRequire(import.meta.url);',
  },
  sourcemap: false,
  minify: false,
  logLevel: "silent",
});
console.log("PASS: built standalone live voice sidecar at out/live-voice-sidecar.mjs");
