#!/usr/bin/env bash
set -Eeuo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT_PATH="${1:-docs/rust-port/shots/p1-skeleton.png}"
if [[ "$OUTPUT_PATH" != /* ]]; then
  OUTPUT_PATH="$ROOT_DIR/$OUTPUT_PATH"
fi

for command_name in cargo import identify npm python3 setsid; do
  if ! command -v "$command_name" >/dev/null 2>&1; then
    printf 'Missing required command: %s\n' "$command_name" >&2
    exit 1
  fi
done

mkdir -p -- "$(dirname -- "$OUTPUT_PATH")" "$ROOT_DIR/.tmp"
WORK_DIR="$(mktemp -d "$ROOT_DIR/.tmp/tauri-smoke.XXXXXX")"
APP_PID=""
APP_LOG="$WORK_DIR/coterm.log"
TEMP_SCREENSHOT="$WORK_DIR/screenshot.png"

cleanup() {
  local exit_code=$?
  if [[ -n "$APP_PID" ]] && kill -0 "$APP_PID" 2>/dev/null; then
    kill -TERM -- "-$APP_PID" 2>/dev/null || true
    for _ in {1..20}; do
      if ! kill -0 "$APP_PID" 2>/dev/null; then
        break
      fi
      sleep 0.25
    done
    if kill -0 "$APP_PID" 2>/dev/null; then
      kill -KILL -- "-$APP_PID" 2>/dev/null || true
    fi
  fi
  if [[ -n "$APP_PID" ]]; then
    wait "$APP_PID" 2>/dev/null || true
  fi
  if [[ $exit_code -ne 0 && -f "$APP_LOG" ]]; then
    printf '%s\n' '--- Coterm smoke log ---' >&2
    cat "$APP_LOG" >&2
  fi
  exit "$exit_code"
}
trap cleanup EXIT INT TERM

printf '%s\n' 'Building the Tauri shell and production renderer...'
npm --prefix "$ROOT_DIR" run renderer:build
TAURI_FEATURES="${COTERM_TAURI_FEATURES:-tauri/custom-protocol}"
cargo build --release --manifest-path "$ROOT_DIR/src-tauri/Cargo.toml" --bin coterm --features "$TAURI_FEATURES"

APP_BINARY="$ROOT_DIR/target/release/coterm"
if [[ ! -x "$APP_BINARY" ]]; then
  printf 'Tauri binary was not built: %s\n' "$APP_BINARY" >&2
  exit 1
fi

# WebKitGTK acceleration is unreliable on virtual displays.
setsid env \
  GDK_BACKEND=x11 \
  LIBGL_ALWAYS_SOFTWARE=1 \
  WEBKIT_DISABLE_COMPOSITING_MODE=1 \
  WEBKIT_DISABLE_DMABUF_RENDERER=1 \
  COTERM_USER_DATA_DIR="$WORK_DIR/user-data" \
  "$APP_BINARY" >"$APP_LOG" 2>&1 &
APP_PID=$!

READY=0
# Some headless hosts stall for 30 seconds while probing desktop D-Bus services.
for _ in {1..480}; do
  if ! kill -0 "$APP_PID" 2>/dev/null; then
    printf '%s\n' 'Coterm exited before the renderer became ready.' >&2
    exit 1
  fi
  if grep -q 'Coterm renderer page loaded' "$APP_LOG" \
    && grep -q 'tauri://localhost' "$APP_LOG"; then
    READY=1
    break
  fi
  sleep 0.25
done
if [[ $READY -ne 1 ]]; then
  printf '%s\n' 'Timed out waiting for the Coterm renderer page load.' >&2
  exit 1
fi

# The load event precedes React's first paint; allow layout and web fonts to settle.
sleep 2
python3 -I "$ROOT_DIR/scripts/smoke-desktop-shortcuts.py" "$WORK_DIR/user-data" "$APP_LOG"
import -window root "$TEMP_SCREENSHOT"
IDENTIFY_OUTPUT="$(identify -format '%wx%h' "$TEMP_SCREENSHOT")"
if [[ -z "$IDENTIFY_OUTPUT" || ! -s "$TEMP_SCREENSHOT" ]]; then
  printf '%s\n' 'Screenshot capture produced an empty image.' >&2
  exit 1
fi
mv -- "$TEMP_SCREENSHOT" "$OUTPUT_PATH"
printf 'PASS: Coterm renderer loaded; screenshot saved to %s (%s).\n' "$OUTPUT_PATH" "$IDENTIFY_OUTPUT"
