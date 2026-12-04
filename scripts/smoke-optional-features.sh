#!/usr/bin/env bash
set -Eeuo pipefail

ROOT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)"
OUTPUT_PATH="${1:-docs/rust-port/shots/p8-optional-features.png}"
if [[ "$OUTPUT_PATH" != /* ]]; then
  OUTPUT_PATH="$ROOT_DIR/$OUTPUT_PATH"
fi

for command_name in cargo node npm; do
  if ! command -v "$command_name" >/dev/null 2>&1; then
    printf 'Missing required command: %s\n' "$command_name" >&2
    exit 1
  fi
done

# The command-level acceptance proves that every typed missing/crash/timeout
# outcome leaves a real bash terminal usable through the same desktop router.
CARGO_INCREMENTAL=0 cargo test --manifest-path "$ROOT_DIR/Cargo.toml" \
  -p coterm-tauri optional_feature_failures -- --test-threads=1

# Exercise the actual child owners as well as the command fixtures: Node crash,
# absent resources, forced reaping after shutdown, and Live Voice startup timeout.
CARGO_INCREMENTAL=0 cargo test --manifest-path "$ROOT_DIR/Cargo.toml" \
  -p coterm-browser --test sidecar_process -- --test-threads=1
CARGO_INCREMENTAL=0 cargo test --manifest-path "$ROOT_DIR/Cargo.toml" \
  -p coterm-voice --test worker_process_lifecycle --test native_runtime -- --test-threads=1

# Startup remains lazy with both optional feature flags compiled in. The shell
# script uses the isolated COTERM_USER_DATA_DIR and captures a non-empty screen.
COTERM_TAURI_FEATURES='tauri/custom-protocol,browser-sidecar,live-voice-sidecar' \
  bash "$ROOT_DIR/scripts/smoke-tauri.sh" "$OUTPUT_PATH"

test -s "$OUTPUT_PATH"
printf 'PASS: optional browser/voice missing, crash, and timeout containment; feature-enabled desktop smoke passed.\n'
