#!/usr/bin/env bash
# Real Rust backend + real Chromium iPhone emulation + a local coterm-headless daemon.
# Requires Linux, SSH to localhost, xvfb-run when DISPLAY is unset, coterm-headless
# on PATH (or COTERM_HEADLESS_BIN), and Playwright Chromium (npx playwright install chromium).
set -Eeuo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
DAEMON_PORT="${COTERM_HEADLESS_PORT:-18420}"
DAEMON_URL="http://127.0.0.1:${DAEMON_PORT}/health"
if ! curl --silent --fail --max-time 3 "$DAEMON_URL" >/dev/null 2>&1; then
  printf 'SKIP: coterm-headless is not reachable at %s\n' "$DAEMON_URL"
  exit 0
fi
if ! ssh -o BatchMode=yes -o ConnectTimeout=5 localhost true >/dev/null 2>&1; then
  printf 'The headless daemon is healthy, but SSH to localhost (needed for the temporary reverse tunnel) failed.\n' >&2
  exit 1
fi
if [[ -z "${DISPLAY:-}" && -z "${COTERM_PHONE_REMOTE_XVFB:-}" ]]; then
  if [[ "$(uname -s)" != Linux ]] || ! command -v xvfb-run >/dev/null 2>&1; then
    printf 'The real desktop test requires DISPLAY, or Linux with xvfb-run.\n' >&2
    exit 1
  fi
  export COTERM_PHONE_REMOTE_XVFB=1
  exec xvfb-run -a "${BASH_SOURCE[0]}" "$@"
fi

cd "$ROOT"
WORK_DIR="$(mktemp -d "$ROOT/.tmp/phone-remote-e2e.XXXXXX")"
ARTIFACT_DIR="${COTERM_PHONE_REMOTE_ARTIFACT_DIR:-$ROOT/test-results/phone-remote}"
SETUP_FILE="$WORK_DIR/setup.json"
APP_PID=""
cleanup() {
  status=$?
  trap - EXIT INT TERM
  if [[ -s "$SETUP_FILE" ]]; then
    node "$ROOT/scripts/phone-remote-e2e-setup.mjs" cleanup "$SETUP_FILE" || true
  fi
  if [[ -n "$APP_PID" ]]; then
    kill -TERM -- "-$APP_PID" >/dev/null 2>&1 || true
    for _ in {1..20}; do
      kill -0 "$APP_PID" >/dev/null 2>&1 || break
      sleep 0.25
    done
    kill -KILL -- "-$APP_PID" >/dev/null 2>&1 || true
    wait "$APP_PID" >/dev/null 2>&1 || true
  fi
  if [[ $status -ne 0 ]]; then
    printf '\n--- isolated Coterm backend log ---\n' >&2
    cat "$WORK_DIR/app.log" >&2 || true
  fi
  rm -rf "$WORK_DIR"
  if [[ $status -eq 0 ]]; then
    printf 'Screenshots: %s\n' "$ARTIFACT_DIR"
  fi
  exit "$status"
}
trap cleanup EXIT INT TERM

mkdir -p "$WORK_DIR/home" "$WORK_DIR/user-data" "$ARTIFACT_DIR"
if [[ "${COTERM_PHONE_REMOTE_SKIP_BUILD:-0}" != 1 ]]; then
  npm run renderer:build
  cargo build --manifest-path "$ROOT/src-tauri/Cargo.toml" --bin coterm
fi
# The web bind validator permits only this loopback/port range; choose an unused
# ephemeral port within it for the isolated app, not one of the real services.
WEB_PORT="$(node -e 'const s=require("node:net").createServer();s.listen(0,"127.0.0.1",()=>{const p=s.address().port;if(p<18000||p>65534){console.error("Unexpected ephemeral port");process.exitCode=1}else console.log(p);s.close()})')"
export COTERM_PHONE_REMOTE_LOGIN="phone-e2e@example.invalid"
setsid env \
  GDK_BACKEND=x11 \
  LIBGL_ALWAYS_SOFTWARE=1 \
  WEBKIT_DISABLE_COMPOSITING_MODE=1 \
  WEBKIT_DISABLE_DMABUF_RENDERER=1 \
  SHELL=/bin/bash \
  HOME="$WORK_DIR/home" \
  XDG_CONFIG_HOME="$WORK_DIR/home/.config" \
  XDG_DATA_HOME="$WORK_DIR/home/.local/share" \
  COTERM_USER_DATA_DIR="$WORK_DIR/user-data" \
  COTERM_AUTH_MODE=tailscale \
  COTERM_ALLOWED_LOGIN="$COTERM_PHONE_REMOTE_LOGIN" \
  COTERM_WEB_PORT="$WEB_PORT" \
  "$ROOT/target/debug/coterm" >"$WORK_DIR/app.log" 2>&1 &
APP_PID=$!
BASE_URL="http://127.0.0.1:$WEB_PORT"
ready=0
for _ in {1..300}; do
  if curl --silent --fail "$BASE_URL/health" >/dev/null 2>&1; then
    ready=1
    break
  fi
  if ! kill -0 "$APP_PID" >/dev/null 2>&1; then break; fi
  sleep 0.2
done
if [[ $ready -ne 1 ]]; then
  printf 'The isolated Tauri web host did not become healthy at %s\n' "$BASE_URL" >&2
  exit 1
fi
node "$ROOT/scripts/phone-remote-e2e-setup.mjs" setup "$BASE_URL" "$WORK_DIR/user-data" "$SETUP_FILE"
printf 'Paired one temporary headless device; the desktop backend, renderer, RPC and live socket are real.\n'
COTERM_PHONE_REMOTE_SETUP_FILE="$SETUP_FILE" \
COTERM_PHONE_REMOTE_ARTIFACT_DIR="$ARTIFACT_DIR" \
npx playwright test ${COTERM_PHONE_E2E_SPECS:-tests/e2e/phone-top-info.spec.ts tests/e2e/phone-remote-input.spec.ts tests/e2e/phone-local-tui.spec.ts} --workers=1
