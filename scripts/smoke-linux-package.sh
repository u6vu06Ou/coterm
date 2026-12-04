#!/usr/bin/env bash
# Launch the actual Debian payload, not target/release/coterm from the build tree.
set -Eeuo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT_PATH="${1:-docs/rust-port/shots/p7-package.png}"
if [[ "$OUTPUT_PATH" != /* ]]; then
  OUTPUT_PATH="$ROOT_DIR/$OUTPUT_PATH"
fi
for command_name in curl dpkg-deb identify import jq node python3 setsid; do
  if ! command -v "$command_name" >/dev/null 2>&1; then
    printf 'Missing required command: %s\n' "$command_name" >&2
    exit 1
  fi
done

VERSION="$(node -p 'JSON.parse(process.argv[1]).version' "$(cat "$ROOT_DIR/package.json")")"
PACKAGE="$ROOT_DIR/target/release/bundle/deb/Coterm_${VERSION}_amd64.deb"
if [[ ! -s "$PACKAGE" ]]; then
  printf 'Build the x86_64 Debian bundle first: %s\n' "$PACKAGE" >&2
  exit 1
fi
mkdir -p -- "$(dirname -- "$OUTPUT_PATH")" "$ROOT_DIR/target"
WORK_DIR="$(mktemp -d "$ROOT_DIR/target/linux-package-smoke.XXXXXX")"
PACKAGE_ROOT="$WORK_DIR/package"
APP_LOG="$WORK_DIR/coterm.log"
WEB_LOG="$WORK_DIR/web.log"
REPORT="$WORK_DIR/desktop-e2e.json"
WEB_REPORT="$WORK_DIR/web-e2e.json"
TEMP_SCREENSHOT="$WORK_DIR/screenshot.png"
APP_PID=""
mkdir -p -- "$PACKAGE_ROOT" "$WORK_DIR/workspace" "$WORK_DIR/user-data" "$WORK_DIR/home"
dpkg-deb -x "$PACKAGE" "$PACKAGE_ROOT"
APP_BINARY="$PACKAGE_ROOT/usr/bin/coterm"
if [[ ! -x "$APP_BINARY" ]]; then
  printf 'Packaged Coterm executable is missing: %s\n' "$APP_BINARY" >&2
  exit 1
fi

cleanup() {
  local exit_code=$?
  if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
    kill -TERM -- "-$APP_PID" 2>/dev/null || true
    for _ in {1..40}; do
      if ! kill -0 "$APP_PID" 2>/dev/null; then break; fi
      sleep 0.25
    done
    if kill -0 "$APP_PID" 2>/dev/null; then kill -KILL -- "-$APP_PID" 2>/dev/null || true; fi
  fi
  if [[ -n "$APP_PID" ]]; then wait "$APP_PID" 2>/dev/null || true; fi
  if [[ $exit_code -ne 0 ]]; then
    if [[ -f "$WEB_REPORT" ]]; then cat "$WEB_REPORT" >&2; fi
    if [[ -f "$WEB_LOG" ]]; then
      printf '%s\n' '--- Packaged web smoke log ---' >&2
      cat "$WEB_LOG" >&2
    fi
    if [[ -f "$APP_LOG" ]]; then
      printf '%s\n' '--- Packaged desktop smoke log ---' >&2
      cat "$APP_LOG" >&2
    fi
    if [[ -f "$TEMP_SCREENSHOT" ]]; then
      cp -- "$TEMP_SCREENSHOT" "$ROOT_DIR/.tmp/linux-package-smoke-failure.png"
    fi
  fi
  exit "$exit_code"
}
trap cleanup EXIT INT TERM

# The production config accepts 20,000–49,151. This is the packaged server's
# real listener, not a development server; the kernel supplies a free port.
WEB_PORT="$(node --input-type=module -e 'import net from "node:net"; const server = net.createServer(); server.listen(0, "127.0.0.1", () => { const { port } = server.address(); server.close(() => console.log(port)); });')"
if ((WEB_PORT < 20000 || WEB_PORT > 49151)); then
  printf 'Kernel selected a port outside the production range: %s\n' "$WEB_PORT" >&2
  exit 1
fi

setsid env \
  GDK_BACKEND=x11 \
  LIBGL_ALWAYS_SOFTWARE=1 \
  WEBKIT_DISABLE_COMPOSITING_MODE=1 \
  WEBKIT_DISABLE_DMABUF_RENDERER=1 \
  SHELL=/bin/bash \
  HOME="$WORK_DIR/home" \
  XDG_CACHE_HOME="$WORK_DIR/home/.cache" \
  XDG_CONFIG_HOME="$WORK_DIR/home/.config" \
  XDG_DATA_HOME="$WORK_DIR/home/.local/share" \
  COTERM_USER_DATA_DIR="$WORK_DIR/user-data" \
  COTERM_TAURI_E2E_WORKSPACE="$WORK_DIR/workspace" \
  COTERM_TAURI_E2E_RESULT="$REPORT" \
  COTERM_AUTH_MODE=tailscale \
  COTERM_ALLOWED_LOGIN=package-smoke@example.invalid \
  COTERM_WEB_PORT="$WEB_PORT" \
  "$APP_BINARY" >"$APP_LOG" 2>&1 &
APP_PID=$!
BASE_URL="http://127.0.0.1:$WEB_PORT"

HTTPS_READY=0
for _ in {1..480}; do
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    printf '%s\n' 'The packaged executable exited before its HTTP server became ready.' >&2
    exit 1
  fi
  if curl --silent --fail --max-time 1 "$BASE_URL/health" >/dev/null 2>&1; then
    HTTPS_READY=1
    break
  fi
  sleep 0.25
done
if [[ $HTTPS_READY -ne 1 ]]; then
  printf '%s\n' 'Timed out waiting for the packaged loopback HTTP server.' >&2
  exit 1
fi

# This runs while the fixed public-AiTerminalApi desktop scenario creates real
# projects and bash panes. It proves the packaged web host shares that runtime.
node "$ROOT_DIR/scripts/package-web-smoke.js" "$BASE_URL" "$WEB_REPORT" >"$WEB_LOG" 2>&1
jq -e '.ok == true and (.checks | length == 6)' "$WEB_REPORT" >/dev/null

READY=0
for _ in {1..960}; do
  if grep -q 'COTERM_TAURI_E2E_SCREENSHOT_READY' "$APP_LOG"; then
    READY=1
    break
  fi
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    printf '%s\n' 'The packaged executable exited before the desktop scenario completed.' >&2
    exit 1
  fi
  sleep 0.25
done
if [[ $READY -ne 1 ]]; then
  printf '%s\n' 'Timed out during the packaged desktop acceptance scenario.' >&2
  exit 1
fi
import -window root "$TEMP_SCREENSHOT"
IDENTIFY_OUTPUT="$(identify -format '%wx%h' "$TEMP_SCREENSHOT")"
test -s "$TEMP_SCREENSHOT"
jq -e '.ok == true and .error == null and (.checks | length >= 7 and all(.[]; type == "string" and length > 0))' "$REPORT" >/dev/null
mv -- "$TEMP_SCREENSHOT" "$OUTPUT_PATH"

# The opt-in scenario now exits through the normal ordered shutdown. Waiting for
# it ensures terminal ledger batches drain before the independent SQLite audit.
EXITED=0
for _ in {1..80}; do
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    EXITED=1
    break
  fi
  sleep 0.25
done
if [[ $EXITED -ne 1 ]]; then
  printf '%s\n' 'The packaged executable did not finish ordered shutdown.' >&2
  exit 1
fi
if wait "$APP_PID"; then APP_STATUS=0; else APP_STATUS=$?; fi
APP_PID=""
if [[ $APP_STATUS -ne 0 ]]; then
  printf 'The packaged executable exited with status %s.\n' "$APP_STATUS" >&2
  exit 1
fi

python3 -I - "$WORK_DIR/user-data/ai-terminal.sqlite" <<'PY'
import sqlite3
import sys

connection = sqlite3.connect(f"file:{sys.argv[1]}?mode=ro", uri=True)
try:
    project_id = connection.execute(
        "SELECT id FROM projects WHERE name = ?", ("Tauri Acceptance 2048",)
    ).fetchone()
    conversation = connection.execute(
        "SELECT id FROM conversations WHERE project_id = ? AND name = ?",
        (project_id[0] if project_id else None, "Renamed Conversation 2048"),
    ).fetchone()
    terminal_events = connection.execute(
        "SELECT COUNT(*) FROM terminal_events WHERE project_id = ? AND payload_json LIKE ?",
        (project_id[0] if project_id else None, "%COTERM_E2E_PTY_READY_2048%"),
    ).fetchone()[0]
    if not project_id or not conversation or terminal_events < 1:
        raise SystemExit("Packaged SQLite audit missed the project, conversation, or PTY ledger")
finally:
    connection.close()
print("PASS: packaged shutdown persisted SQLite project, conversation, and real PTY ledger")
PY

printf 'PASS: packaged Linux renderer/SQLite/PTY/HTTP/WebSocket smoke passed; screenshot saved to %s (%s).\n' \
  "$OUTPUT_PATH" "$IDENTIFY_OUTPUT"
