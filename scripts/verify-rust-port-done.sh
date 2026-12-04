#!/usr/bin/env bash
# Verify that the port plan and its final evidence are complete and internally consistent.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$repo_root"

plan=docs/rust-port/PLAN.md
done_file=docs/rust-port/DONE
for file in "$plan" "$done_file" docs/rust-port/PROGRESS.md docs/rust-port/BLOCKED.md \
  docs/rust-port/BEHAVIOR-DIFFERENCES.md docs/rust-port/CUTOVER.md \
  docs/rust-port/PARITY-FIXTURES.txt; do
  test -s "$file" || { printf 'FAIL: missing or empty %s\n' "$file" >&2; exit 1; }
done

if grep -n '^- \[ \]' "$plan"; then
  printf 'FAIL: the port plan still has unchecked items\n' >&2
  exit 1
fi

items="$(grep -c '^- \[x\]' "$plan")"
test "$items" -gt 0 || { printf 'FAIL: no completed plan items found\n' >&2; exit 1; }
for phase in {0..8}; do
  grep -q "^## P${phase} " "$plan" || { printf 'FAIL: missing P%s section\n' "$phase" >&2; exit 1; }
done
for item in {1..5}; do
  grep -q "^- \[x\] \*\*U${item} " "$plan" || { printf 'FAIL: U%s is not checked\n' "$item" >&2; exit 1; }
done
for section in '## 驗證摘要' '## 產物' '## Sidecar 決策' '## 已知限制'; do
  grep -Fq "$section" "$done_file" || { printf 'FAIL: DONE is missing %s\n' "$section" >&2; exit 1; }
done
for evidence in 'cargo test --workspace --all-features' 'xvfb-run' '.deb' 'AppImage' \
  'Playwright' 'LiveKit' 'Windows'; do
  grep -Fq "$evidence" "$done_file" || { printf 'FAIL: DONE is missing evidence marker %s\n' "$evidence" >&2; exit 1; }
done

bash scripts/check-rust-cutover.sh
bash scripts/verify-rust-port-inventory.sh
printf 'PASS: P0-P8 and U1-U5 are checked; DONE records tests, artifacts, sidecar decisions, and known limits.\n'
