#!/bin/sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/../.." && pwd)
BIN=${COTERM_HEADLESS_BIN:-"$ROOT/target/release/coterm-headless"}
DATA_DIR=${COTERM_HEADLESS_DATA_DIR:-"${XDG_DATA_HOME:-"$HOME/.local/share"}/coterm-headless"}
PORT=${COTERM_HEADLESS_PORT:-18420}
PID_FILE="$DATA_DIR/coterm-headless.pid"
STDOUT_LOG="$DATA_DIR/daemon.stdout.log"

usage() {
    echo "Usage: $0 {start|stop|status|pair|logs}" >&2
    exit 2
}

prepare_data_dir() {
    umask 077
    mkdir -p "$DATA_DIR"
    chmod 700 "$DATA_DIR"
}

outdated() {
    [ ! -x "$BIN" ] && return 0
    find "$ROOT/rust/crates/coterm-remote" \
        "$ROOT/rust/crates/coterm-terminal" \
        "$ROOT/rust/crates/coterm-security" \
        "$ROOT/rust/crates/coterm-contracts" \
        -type f -newer "$BIN" -print -quit | grep -q .
}

ensure_binary() {
    if outdated; then
        cargo build --manifest-path "$ROOT/Cargo.toml" --release -p coterm-remote --bin coterm-headless
    fi
}

read_pid() {
    [ -r "$PID_FILE" ] || return 1
    PID=$(cat "$PID_FILE")
    case "$PID" in
        ''|*[!0-9]*) return 1 ;;
    esac
    return 0
}

is_running() {
    read_pid && kill -0 "$PID" 2>/dev/null
}

start() {
    prepare_data_dir
    if is_running; then
        echo "coterm-headless is running (pid $PID, port $PORT)."
        return 0
    fi
    rm -f "$PID_FILE"
    ensure_binary
    : >>"$STDOUT_LOG"
    chmod 600 "$STDOUT_LOG"
    nohup "$BIN" serve --port "$PORT" --data-dir "$DATA_DIR" \
        >>"$STDOUT_LOG" 2>&1 </dev/null &
    PID=$!
    printf '%s\n' "$PID" >"$PID_FILE"
    chmod 600 "$PID_FILE"
    ATTEMPTS=0
    while [ ! -s "$DATA_DIR/daemon.json" ] && [ "$ATTEMPTS" -lt 50 ]; do
        if ! kill -0 "$PID" 2>/dev/null; then
            echo "coterm-headless exited during startup; see $STDOUT_LOG" >&2
            return 1
        fi
        ATTEMPTS=$((ATTEMPTS + 1))
        sleep 0.1
    done
    echo "Started coterm-headless (pid $PID, 127.0.0.1:$PORT)."
}

stop() {
    if [ ! -x "$BIN" ]; then
        ensure_binary
    fi
    if "$BIN" stop --port "$PORT" --data-dir "$DATA_DIR"; then
        rm -f "$PID_FILE"
    elif is_running; then
        return 1
    else
        rm -f "$PID_FILE"
        echo "coterm-headless is not running."
    fi
}

status() {
    if is_running; then
        echo "coterm-headless is running (pid $PID, port $PORT)."
    else
        echo "coterm-headless is not running."
        return 1
    fi
}

pair() {
    ensure_binary
    "$BIN" pair --port "$PORT" --data-dir "$DATA_DIR"
}

logs() {
    if [ -f "$DATA_DIR/daemon.log" ]; then
        tail -n "${COTERM_HEADLESS_LOG_LINES:-100}" "$DATA_DIR/daemon.log"
    else
        echo "No daemon log at $DATA_DIR/daemon.log" >&2
        return 1
    fi
}

case "${1:-}" in
    start) start ;;
    stop) stop ;;
    status) status ;;
    pair) pair ;;
    logs) logs ;;
    *) usage ;;
esac
