#!/usr/bin/env bash
set -Eeuo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT_PATH="${1:-docs/rust-port/shots/p4-desktop-e2e.png}"
if [[ "$OUTPUT_PATH" != /* ]]; then
  OUTPUT_PATH="$ROOT_DIR/$OUTPUT_PATH"
fi
for command_name in cargo identify import jq npm setsid; do
  if ! command -v "$command_name" >/dev/null 2>&1; then
    printf 'Missing required command: %s\n' "$command_name" >&2
    exit 1
  fi
done
mkdir -p -- "$(dirname -- "$OUTPUT_PATH")" "$ROOT_DIR/.tmp"
WORK_DIR="$(mktemp -d "$ROOT_DIR/.tmp/tauri-desktop-e2e.XXXXXX")"
mkdir -p -- "$WORK_DIR/workspace" "$WORK_DIR/user-data" "$WORK_DIR/logs" "$WORK_DIR/home"
node --input-type=module - "$WORK_DIR" <<'NODE'
import { mkdir, writeFile } from "node:fs/promises";
import path from "node:path";
const workDir = process.argv[2];
const workspace = path.join(workDir, "workspace");
const sessionId = "20482048-2048-4048-8048-204820482048";
const folder = workspace.replaceAll(/[^A-Za-z0-9]/g, "-");
const transcriptDir = path.join(workDir, "home", ".claude", "projects", folder);
await mkdir(transcriptDir, { recursive: true });
const text = "Run `npm run verify   ` now.\n\n```ts\nconst answer = 42;   \n  console.log(answer);  \n```";
const record = {
  type: "assistant",
  sessionId,
  cwd: workspace,
  timestamp: "2048-01-01T00:00:00.000Z",
  uuid: "20482048-2048-4048-8048-204820482049",
  message: { role: "assistant", content: [{ type: "text", text }] },
};
await writeFile(path.join(transcriptDir, `${sessionId}.jsonl`), `${JSON.stringify(record)}\n`, "utf8");
NODE
APP_PID=""
APP_LOG="$WORK_DIR/logs/coterm.log"
REPORT="$WORK_DIR/desktop-e2e.json"
TEMP_SCREENSHOT="$WORK_DIR/screenshot.png"
cleanup() {
  local exit_code=$?
  if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
    kill -TERM -- "-$APP_PID" 2>/dev/null || true
    for _ in {1..20}; do
      if ! kill -0 "$APP_PID" 2>/dev/null; then break; fi
      sleep 0.25
    done
    if kill -0 "$APP_PID" 2>/dev/null; then kill -KILL -- "-$APP_PID" 2>/dev/null || true; fi
  fi
  if [[ -n "$APP_PID" ]]; then wait "$APP_PID" 2>/dev/null || true; fi
  if [[ $exit_code -ne 0 && -f "$APP_LOG" ]]; then
    printf '%s\n' '--- Coterm desktop acceptance log ---' >&2
    cat "$APP_LOG" >&2
  fi
  exit "$exit_code"
}
trap cleanup EXIT INT TERM

node --check "$ROOT_DIR/scripts/tauri-desktop-e2e.js"
npm --prefix "$ROOT_DIR" run renderer:build
cargo build --release --manifest-path "$ROOT_DIR/src-tauri/Cargo.toml" --bin coterm --features tauri/custom-protocol
APP_BINARY="$ROOT_DIR/target/release/coterm"
setsid env \
  GDK_BACKEND=x11 \
  LIBGL_ALWAYS_SOFTWARE=1 \
  WEBKIT_DISABLE_COMPOSITING_MODE=1 \
  WEBKIT_DISABLE_DMABUF_RENDERER=1 \
  SHELL=/bin/bash \
  HOME="$WORK_DIR/home" \
  COTERM_USER_DATA_DIR="$WORK_DIR/user-data" \
  COTERM_TAURI_E2E_WORKSPACE="$WORK_DIR/workspace" \
  COTERM_TAURI_E2E_RESULT="$REPORT" \
  "$APP_BINARY" >"$APP_LOG" 2>&1 &
APP_PID=$!

READY=0
for _ in {1..960}; do
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    failure_screenshot="$ROOT_DIR/.tmp/tauri-desktop-e2e-failure.png"
    import -window root "$failure_screenshot" 2>/dev/null || true
    printf 'Coterm exited before the desktop acceptance scenario completed. Failure screenshot: %s\n' "$failure_screenshot" >&2
    exit 1
  fi
  if grep -q 'COTERM_TAURI_E2E_SCREENSHOT_READY' "$APP_LOG"; then
    READY=1
    break
  fi
  sleep 0.25
done
if [[ $READY -ne 1 ]]; then
  printf '%s\n' 'Timed out during the Tauri desktop acceptance scenario.' >&2
  exit 1
fi
import -window root "$TEMP_SCREENSHOT"
IDENTIFY_OUTPUT="$(identify -format '%wx%h' "$TEMP_SCREENSHOT")"
test -s "$TEMP_SCREENSHOT"
if ! jq -e '.ok == true and (.checks | length >= 7 and all(.[]; type == "string" and length > 0))' "$REPORT"; then
  mv -- "$TEMP_SCREENSHOT" "$ROOT_DIR/.tmp/tauri-desktop-e2e-failure.png"
  exit 1
fi
mv -- "$TEMP_SCREENSHOT" "$OUTPUT_PATH"
printf 'PASS: Tauri desktop projects/conversations/settings/dock/search/real PTY e2e passed; screenshot saved to %s (%s).\n' "$OUTPUT_PATH" "$IDENTIFY_OUTPUT"
