#!/usr/bin/env bash
# Keep the production runtime on Rust/Tauri while retaining explicit TS oracles.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

for file in docs/rust-port/CUTOVER.md docs/rust-port/PARITY-FIXTURES.txt src-tauri/src/lib.rs src-tauri/tauri.conf.json; do
  test -s "$file" || { printf 'FAIL: missing cutover input %s\n' "$file" >&2; exit 1; }
done

for retired in electron.vite.config.ts electron-builder.beta.json scripts/browser-mcp.ts; do
  test ! -e "$retired" || { printf 'FAIL: retired Electron/standalone entry remains: %s\n' "$retired" >&2; exit 1; }
done

# Normalize both sides so CRLF checkouts and a locale-dependent sort cannot
# produce a spurious mismatch.
normalize_list() {
  tr -d '\r' | sed -e 's/[[:space:]]*$//' -e '/^$/d' | LC_ALL=C sort
}

if ! diff -u \
  <(normalize_list < docs/rust-port/PARITY-FIXTURES.txt) \
  <(find src/main src/preload -type f -name '*.ts' -printf '%p\n' | normalize_list); then
  printf 'FAIL: update and review the explicit parity fixture manifest\n' >&2
  exit 1
fi

# The production composition root has one repository construction and one ledger
# filename. Test constructors elsewhere are intentionally isolated by their own
# temporary user-data paths; this check is specifically about the desktop host.
repository_constructors="$(grep -c 'Repository::open(' src-tauri/src/lib.rs)"
test "$repository_constructors" -eq 1 || {
  printf 'FAIL: expected one desktop Repository::open, found %s\n' "$repository_constructors" >&2
  exit 1
}
rg -q -U 'Repository::open\(\s*user_data_path\.join\("ai-terminal\.sqlite"\)\s*\)' src-tauri/src/lib.rs || {
  printf 'FAIL: desktop composition root no longer opens the canonical SQLite ledger\n' >&2
  exit 1
}
grep -Fq 'tauri_plugin_single_instance::init' src-tauri/src/lib.rs || {
  printf 'FAIL: native single-instance guard is missing\n' >&2
  exit 1
}
grep -Fq 'manager.artifacts.close();' tools/browser-sidecar.mjs || {
  printf 'FAIL: browser sidecar no longer closes its TypeScript artifact-store owner\n' >&2
  exit 1
}
if grep -R -n -E 'bdd-electron|electron-vite|electron-builder|out/main|out/preload|npm run (ci:bdd|test:ui:total|test:bdd)' .github/workflows; then
  printf 'FAIL: a CI workflow still invokes the retired Electron path\n' >&2
  exit 1
fi

node --input-type=module <<'NODE'
import fs from "node:fs";

const readJson = (path) => JSON.parse(fs.readFileSync(path, "utf8"));
const pkg = readJson("package.json");
const tauri = readJson("src-tauri/tauri.conf.json");
const fail = (message) => {
  console.error(`FAIL: ${message}`);
  process.exitCode = 1;
};

if (Object.hasOwn(pkg, "main")) fail("package.json still has an Electron/main entry");
if (Object.hasOwn(pkg, "build")) fail("electron-builder metadata is still present");
if (Object.hasOwn(pkg.scripts ?? {}, "postinstall")) fail("native Electron install hook is still present");

const scripts = pkg.scripts ?? {};
const expandedScript = (name, stack = []) => {
  if (stack.includes(name)) {
    fail(`cyclic npm script graph: ${[...stack, name].join(" -> ")}`);
    return "";
  }
  const command = scripts[name];
  if (typeof command !== "string") return "";
  return command.replace(/npm run ([A-Za-z0-9:_-]+)/g, (_match, child) => {
    if (!Object.hasOwn(scripts, child)) {
      fail(`script ${name} calls missing script ${child}`);
      return "";
    }
    return expandedScript(child, [...stack, name]);
  });
};
const expected = {
  dev: "tauri dev",
  "renderer:dev": "vite --config vite.config.ts",
  "renderer:build": "vite build --config vite.config.ts",
  "tauri:dev": "tauri dev",
  "tauri:build": "tsx scripts/tauri-dist.ts",
  "tauri:build:linux": "tsx scripts/tauri-dist.ts",
  "build:unpack": "tsx scripts/tauri-dist.ts --no-bundle",
  dist: "npm run build",
  "test:e2e": "npm run test:tauri:e2e",
};
for (const [name, command] of Object.entries(expected)) {
  if (scripts[name] !== command) fail(`script ${name} is not the reviewed Tauri/Vite entry`);
}
if (!scripts.build?.includes("tsx scripts/tauri-dist.ts")) fail("build does not select a native Tauri channel");
if (!scripts["dist:stable"]?.includes("tsx scripts/tauri-dist.ts stable")) fail("stable dist does not use Tauri");
if (!scripts["dist:beta"]?.includes("tsx scripts/tauri-dist.ts beta")) fail("beta dist does not use the Tauri overlay");
for (const [name, command] of Object.entries(scripts)) {
  const expanded = expandedScript(name);
  if (/(?:^|\s)(?:electron|electron-vite|electron-builder)(?:\s|$)/.test(expanded)
    || /playwright\s+test|run-ui-total|tests\/e2e|out\/(?:main|preload)|browser-mcp|tauri\s+build/.test(expanded)) {
    fail(`script ${name} still invokes an Electron runtime/build/test path: ${command}`);
  }
}
for (const retired of ["browser:mcp", "ci:bdd", "test:bdd", "test:bdd:voice", "test:ui:audit", "test:ui:total", "test:ui:total:strict", "test:ui:total:complete"]) {
  if (Object.hasOwn(scripts, retired)) fail(`retired standalone/Electron test script is active: ${retired}`);
}
const windows = readJson("src-tauri/tauri.windows.conf.json");
const beta = readJson("src-tauri/tauri.beta.conf.json");
if (beta.identifier !== "io.coterm.app.beta" || beta.productName !== "Coterm Beta") fail("beta package identity drifted");
if (windows.bundle?.windows?.nsis?.installMode !== "currentUser") fail("NSIS must install per user");
if (windows.bundle?.windows?.nsis?.installerHooks != null) fail("custom uninstall hooks require a new userData-preservation review");
for (const path of ["scripts/coterm-host.ps1", "scripts/release-checklist.ts", "scripts/tauri-dist.ts"]) {
  const source = fs.readFileSync(path, "utf8");
  if (/win-unpacked|out[\\/](?:main|preload)|electron-vite|electron-builder|browser-mcp/.test(source)) {
    fail(`native helper ${path} still references a retired runtime path`);
  }
}
if (!fs.readFileSync("scripts/coterm-host.ps1", "utf8").includes("target\\release\\coterm.exe")) {
  fail("Windows host no longer has a native Tauri executable fallback");
}
if (!fs.readFileSync("scripts/coterm-host.ps1", "utf8").includes("Join-Path $env:LOCALAPPDATA 'Coterm\\coterm.exe'")) {
  fail("Windows host no longer checks the current-user Tauri install location");
}

for (const name of ["electron", "@lydell/node-pty"]) {
  if (pkg.dependencies?.[name]) fail(`${name} is fixture-only and must not be a production dependency`);
  if (!pkg.devDependencies?.[name]) fail(`${name} types/oracles are missing from devDependencies`);
}
for (const name of ["electron-vite", "electron-builder", "electron-log", "electron-store"]) {
  if (pkg.devDependencies?.[name] || pkg.dependencies?.[name]) fail(`${name} is still an npm dependency`);
}

const beforeDev = tauri.build?.beforeDevCommand;
const beforeBuild = tauri.build?.beforeBuildCommand;
if (beforeDev !== "npm run renderer:dev") fail("Tauri development does not use the standalone renderer");
if (beforeBuild !== "npm run renderer:build && npm run build:browser-sidecar && npm run build:live-voice-sidecar") {
  fail("Tauri build inputs changed without cutover review");
}
if (tauri.build?.frontendDist !== "../out/renderer") fail("Tauri no longer consumes only the Vite renderer output");

const resources = tauri.bundle?.resources;
if (!resources || Array.isArray(resources) || typeof resources !== "object") fail("Tauri resources are not an explicit allowlist");
for (const resource of Object.keys(resources ?? {})) {
  const normalized = resource.toLowerCase();
  if (["electron", "src/main", "src/preload", "out/main", "out/preload"].some((part) => normalized.includes(part))) {
    fail(`legacy runtime resource is packaged: ${resource}`);
  }
}
NODE

fixture_count="$(wc -l < docs/rust-port/PARITY-FIXTURES.txt)"
printf 'PASS: Rust/Tauri cutover verified; %s retained TypeScript files match the manifest; one canonical SQLite owner.\n' "$fixture_count"
