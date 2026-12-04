#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

inventory=docs/rust-port/INVENTORY.md
plan=docs/rust-port/PLAN.md

for file in "$inventory" "$plan" docs/rust-port/PROGRESS.md docs/rust-port/BLOCKED.md; do
  test -s "$file" || { printf 'FAIL: missing or empty %s\n' "$file" >&2; exit 1; }
done

for phase in {0..8}; do
  grep -q "^## P${phase} " "$plan" || { printf 'FAIL: missing P%s section\n' "$phase" >&2; exit 1; }
done

items="$(grep -c '^- \[' "$plan")"
verifications="$(grep -c '^  - 驗證：' "$plan")"
test "$items" -eq "$verifications" || {
  printf 'FAIL: %s checklist items but %s verification commands\n' "$items" "$verifications" >&2
  exit 1
}

files=0
missing=0
while IFS= read -r file; do
  files=$((files + 1))
  if ! grep -Fq "$file" "$inventory"; then
    printf 'FAIL: %s is absent from %s\n' "$file" "$inventory" >&2
    missing=$((missing + 1))
  fi
done < <(find src/main src/preload -type f -name '*.ts' | sort)

test "$missing" -eq 0 || exit 1
for contract in 'AiTerminalApi' '/api/rpc' '/api/v1/agent/' '/live' 'rpcMethods'; do
  grep -Fq "$contract" "$inventory" || { printf 'FAIL: missing contract marker %s\n' "$contract" >&2; exit 1; }
done

printf 'PASS: P0 inventory covers %d main/preload TypeScript files; plan has %d verified items across P0-P8.\n' "$files" "$items"
