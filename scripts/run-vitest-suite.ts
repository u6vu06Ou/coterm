import { spawnSync } from "node:child_process";
import { mkdirSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";

const [defaultSuite, ...forwarded] = process.argv.slice(2);
if (!defaultSuite) {
  throw new Error("Usage: node scripts/run-vitest-suite.ts <default-suite> [test-file filters...]");
}

const cli = fileURLToPath(new URL("../node_modules/vitest/vitest.mjs", import.meta.url));
const filters = forwarded.length > 0 ? forwarded : defaultSuite === "all" ? [] : [defaultSuite];
// The legacy Linux repository stores $SHELL verbatim, but its settings schema
// accepts profile ids ("bash"), not executable paths ("/bin/bash"). Keep that
// Windows-first implementation as a read-only parity reference and run its
// storage fixtures with a valid profile id. Rust owns Linux shell resolution.
let env = process.env;
if ((defaultSuite === "tests/integration" || defaultSuite === "all") && process.platform === "linux") {
  // These fixtures use tmpdir as a stand-in for userDataDir, whose real location
  // is under the user's profile. Keep that premise on Linux so the existing
  // home-path redaction assertions exercise the same contract as on Windows.
  const temporaryDirectory = join(process.cwd(), "target", "vitest-integration-tmp");
  mkdirSync(temporaryDirectory, { recursive: true });
  env = {
    ...process.env,
    SHELL: "bash",
    TMPDIR: temporaryDirectory,
    // These non-Git fixtures live below this checkout for redaction parity.
    // Do not let them discover Coterm's own parent .git directory.
    GIT_CEILING_DIRECTORIES: temporaryDirectory,
  };
}
const result = spawnSync(process.execPath, [cli, "run", ...filters], { env, stdio: "inherit" });
if (result.error) throw result.error;
if (result.signal) {
  console.error(`Vitest terminated by ${result.signal}.`);
  process.exitCode = 1;
} else {
  process.exitCode = result.status ?? 1;
}
