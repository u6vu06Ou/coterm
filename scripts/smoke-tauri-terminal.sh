#!/usr/bin/env bash
set -Eeuo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"

# P4.4 verifies the real PTY/IPC/event/SQLite path with actual Linux shells.
# The desktop screenshot below verifies the production Tauri renderer loads;
# normal open-tile/session lifecycle remains a P4.5 integration boundary.
cargo test --manifest-path "$ROOT_DIR/Cargo.toml" -p coterm-terminal --test linux_pty
cargo test --manifest-path "$ROOT_DIR/Cargo.toml" -p coterm-tauri terminal_bridge
bash "$ROOT_DIR/scripts/smoke-tauri.sh" "${1:-docs/rust-port/shots/p4-terminal.png}"
