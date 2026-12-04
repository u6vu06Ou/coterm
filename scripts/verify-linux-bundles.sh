#!/usr/bin/env bash
# Inspect the actual Tauri outputs, not just the release executable.
set -euo pipefail

repo_root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd)
bundle_dir=${COTERM_BUNDLE_DIR:-"$repo_root/target/release/bundle"}
version=$(node -p 'JSON.parse(process.argv[1]).version' "$(cat "$repo_root/package.json")")
sdk_version=$(node -p 'JSON.parse(process.argv[1]).claudeCodeVersion' "$(cat "$repo_root/node_modules/@anthropic-ai/claude-agent-sdk/package.json")")
work=$(mktemp -d "$repo_root/target/linux-bundle-verify.XXXXXX")
trap 'rm -rf -- "$work"' EXIT

fail() {
  printf 'FAIL: %s\n' "$*" >&2
  exit 1
}

require_file() {
  [[ -f "$1" ]] || fail "missing file: $1"
}

require_dir() {
  [[ -d "$1" ]] || fail "missing directory: $1"
}

for tool in node dpkg-deb readelf ldd file diff cmp grep; do
  command -v "$tool" >/dev/null 2>&1 || fail "required inspection tool not found: $tool"
done
[[ $(node -p 'Number(process.versions.node.split(".")[0])') == 24 ]] || \
  fail "packaged Agent SDK smoke requires Node 24"

shopt -s nullglob
debs=("$bundle_dir/deb/Coterm_${version}_amd64.deb")
appimages=("$bundle_dir/appimage/Coterm_${version}_amd64.AppImage")
((${#debs[@]} == 1)) || fail "expected exactly one x86_64 .deb for version $version"
((${#appimages[@]} == 1)) || fail "expected exactly one x86_64 AppImage for version $version"
deb=${debs[0]}
appimage=${appimages[0]}
require_file "$deb"
require_file "$appimage"
printf 'PASS: discovered x86_64 deb and AppImage for %s\n' "$version"

mkdir "$work/deb" "$work/appimage-extract"
dpkg-deb -x "$deb" "$work/deb"
(
  cd "$work/appimage-extract"
  "$appimage" --appimage-extract >/dev/null
)
require_dir "$work/appimage-extract/squashfs-root"
mv "$work/appimage-extract/squashfs-root" "$work/appimage"

[[ $(dpkg-deb -f "$deb" Package) == coterm ]] || fail "unexpected Debian package name"
[[ $(dpkg-deb -f "$deb" Version) == "$version" ]] || fail "Debian version mismatch"
[[ $(dpkg-deb -f "$deb" Architecture) == amd64 ]] || fail "Debian architecture mismatch"
[[ -n $(dpkg-deb -f "$deb" Depends) ]] || fail "Debian shared-library dependencies were not detected"
printf 'PASS: Debian identity, architecture, and dependency metadata\n'

for package_root in "$work/deb" "$work/appimage"; do
  binary="$package_root/usr/bin/coterm"
  require_file "$binary"
  [[ -x "$binary" ]] || fail "bundle executable is not executable: $binary"
  file "$binary" | grep -q 'ELF 64-bit.*x86-64' || fail "not an x86_64 ELF executable: $binary"
  readelf -h "$binary" | grep -Eq 'Machine:.*Advanced Micro Devices X86-64' || \
    fail "ELF machine is not x86_64: $binary"

  ldd_output=$(LC_ALL=C ldd "$binary" 2>&1) || fail "ldd failed for $binary: $ldd_output"
  ! grep -q 'not found' <<<"$ldd_output" || fail "unresolved dynamic library: $ldd_output"
  if readelf -d "$binary" | grep -E '\((RPATH|RUNPATH)\)' | grep -Eq "$repo_root|/home/|/tmp/"; then
    fail "bundle contains a builder-local runtime library path"
  fi

done
deb_build_id=$(readelf -n "$work/deb/usr/bin/coterm" | grep 'Build ID' | cut -d: -f2-)
appimage_build_id=$(readelf -n "$work/appimage/usr/bin/coterm" | grep 'Build ID' | cut -d: -f2-)
[[ -n $deb_build_id && $deb_build_id == "$appimage_build_id" ]] || \
  fail "deb and AppImage were not produced from the same application build"
printf 'PASS: both native executables share one build ID and all dynamic libraries resolve\n'

resources=(
  'node_modules/smol-toml/dist/index.cjs:codex-team/smol-toml.cjs'
  'tools/codex-team/bridge.mjs:codex-team/bridge.mjs'
  'tools/codex-team/capabilities.mjs:codex-team/capabilities.mjs'
  'tools/codex-team/team_bus.mjs:codex-team/team_bus.mjs'
  'tools/codex-team/codex-team.config.toml.example:codex-team/codex-team.config.toml.example'
  'tools/coterm-at/SKILL.md:coterm-at/SKILL.md'
  'tools/coterm-at/agents-block.md:coterm-at/agents-block.md'
  'tools/claude-agent-sdk-sidecar.mjs:claude-agent-sdk/claude-agent-sdk-sidecar.mjs'
  'node_modules/@anthropic-ai/claude-agent-sdk:claude-agent-sdk/node_modules/@anthropic-ai/claude-agent-sdk'
  'node_modules/@anthropic-ai/claude-agent-sdk-linux-x64:claude-agent-sdk/node_modules/@anthropic-ai/claude-agent-sdk-linux-x64'
  'out/browser-sidecar.mjs:browser/browser-sidecar.mjs'
  'node_modules/playwright:browser/node_modules/playwright'
  'node_modules/playwright-core:browser/node_modules/playwright-core'
  'out/live-voice-sidecar.mjs:live-voice/live-voice-sidecar.mjs'
  'node_modules/@livekit/rtc-ffi-bindings:live-voice/node_modules/@livekit/rtc-ffi-bindings'
  'node_modules/@bufbuild/protobuf:live-voice/node_modules/@bufbuild/protobuf'
  'node_modules/@livekit/rtc-ffi-bindings-linux-x64-gnu:live-voice/node_modules/@livekit/rtc-ffi-bindings-linux-x64-gnu'
)
for package_root in "$work/deb" "$work/appimage"; do
  resource_root="$package_root/usr/lib/Coterm"
  require_dir "$resource_root"
  native_claude="$resource_root/claude-agent-sdk/node_modules/@anthropic-ai/claude-agent-sdk-linux-x64/claude"
  [[ -x "$native_claude" ]] || fail "native Linux Agent SDK CLI is missing or not executable"
  native_ldd=$(LC_ALL=C ldd "$native_claude" 2>&1) || fail "ldd failed for native Agent SDK CLI: $native_ldd"
  ! grep -q 'not found' <<<"$native_ldd" || fail "unresolved Agent SDK native library: $native_ldd"
  native_version_output=$("$native_claude" --version)
  grep -Fq "$sdk_version" <<<"$native_version_output" || \
    fail "native Agent SDK CLI version mismatch: $native_version_output"
  livekit_ffi="$resource_root/live-voice/node_modules/@livekit/rtc-ffi-bindings-linux-x64-gnu/rtc-node.linux-x64-gnu.node"
  require_file "$livekit_ffi"
  livekit_ldd=$(LC_ALL=C ldd "$livekit_ffi" 2>&1) || fail "ldd failed for LiveKit FFI: $livekit_ldd"
  ! grep -q 'not found' <<<"$livekit_ldd" || fail "unresolved LiveKit native library: $livekit_ldd"
  for mapping in "${resources[@]}"; do
    source=${mapping%%:*}
    destination=${mapping#*:}
    if [[ -d "$repo_root/$source" ]]; then
      require_dir "$resource_root/$destination"
      if [[ $source == *claude-agent-sdk-linux-x64 || $source == *rtc-ffi-bindings-linux-x64-gnu ]]; then
        # linuxdeploy appends AppImage annotations to ELF files. All other
        # bytes must match, and each native executable must retain its build ID.
        native_name=claude
        if [[ $source == *rtc-ffi-bindings-linux-x64-gnu ]]; then
          native_name=rtc-node.linux-x64-gnu.node
        fi
        diff -qr --no-dereference --exclude="$native_name" \
          "$repo_root/$source" "$resource_root/$destination" >/dev/null || \
          fail "packaged native dependency metadata differs from the reviewed source"
        source_build_id=$(readelf -n "$repo_root/$source/$native_name" | grep 'Build ID' | cut -d: -f2-)
        packaged_build_id=$(readelf -n "$resource_root/$destination/$native_name" | grep 'Build ID' | cut -d: -f2-)
        [[ -n $source_build_id && $source_build_id == "$packaged_build_id" ]] || \
          fail "packaged native dependency has a different build ID: $native_name"
      else
        diff -qr --no-dereference "$repo_root/$source" "$resource_root/$destination" >/dev/null || \
          fail "packaged SDK directory differs from the reviewed source"
      fi
    else
      require_file "$repo_root/$source"
      require_file "$resource_root/$destination"
      cmp "$repo_root/$source" "$resource_root/$destination" >/dev/null || \
        fail "packaged resource differs from source: $destination"
    fi
  done
  # Playwright Core ships its optional Electron adapter under this exact path;
  # it is not Electron main/preload and the browser sidecar never invokes it.
  if find "$resource_root" -type f -printf '%P\n' | \
      grep -Ei '(^|/)(out/(main|preload)|profiles\.json|remote-config\.json|\.env)|electron|voltdir|\.exe$|credentials|secret' | \
      grep -Evq '^browser/node_modules/playwright-core/lib/server/electron/'; then
    fail "legacy, private, or Windows-only payload found in bundle resources"
  fi
done
printf 'PASS: all %s reviewed resources match in both bundles; forbidden payloads absent\n' "${#resources[@]}"
printf 'PASS: both native Agent SDK CLIs execute locally with matching version and build ID\n'
printf 'PASS: LiveKit FFI build IDs match and all dynamic libraries resolve\n'

for package_root in "$work/deb" "$work/appimage"; do
  mapfile -t desktops < <(find "$package_root/usr/share/applications" -maxdepth 1 -type f -name '*.desktop' -print)
  ((${#desktops[@]} == 1)) || fail "expected one desktop entry in $package_root"
  desktop=${desktops[0]}
  grep -Fxq '[Desktop Entry]' "$desktop" || fail "invalid desktop entry header"
  grep -Fxq 'Type=Application' "$desktop" || fail "desktop entry is not an application"
  grep -Fxq 'Name=Coterm' "$desktop" || fail "desktop display name mismatch"
  grep -Eq '^Exec=(/usr/bin/)?coterm( |$)' "$desktop" || fail "desktop entry does not launch Coterm"
  grep -Fxq 'Icon=coterm' "$desktop" || fail "desktop icon name mismatch"
  grep -Fxq 'Terminal=false' "$desktop" || fail "desktop entry incorrectly requires a terminal"
  require_file "$package_root/usr/share/icons/hicolor/256x256/apps/coterm.png"
  cmp "$repo_root/resources/icon.png" \
    "$package_root/usr/share/icons/hicolor/256x256/apps/coterm.png" >/dev/null || \
    fail "packaged icon differs from reviewed icon"
done
printf 'PASS: desktop entries and hicolor icons are present in both bundles\n'

# With EOF, the sidecar imports its packaged SDK and exits with its documented
# protocol status 1 before constructing a model query or opening a connection.
set +e
sidecar_output=$(
  cd "$repo_root"
  node "$work/deb/usr/lib/Coterm/claude-agent-sdk/claude-agent-sdk-sidecar.mjs" </dev/null 2>&1
)
sidecar_status=$?
set -e
[[ $sidecar_status == 1 && -z $sidecar_output ]] || \
  fail "packaged sidecar/SDK import smoke failed (status $sidecar_status): $sidecar_output"
printf 'PASS: packaged Agent SDK sidecar loads its local dependency without a model connection\n'

set +e
browser_sidecar_output=$(
  cd "$work/deb/usr/lib/Coterm/browser"
  node ./browser-sidecar.mjs </dev/null 2>&1
)
browser_sidecar_status=$?
set -e
[[ $browser_sidecar_status == 0 && -z $browser_sidecar_output ]] || \
  fail "packaged browser sidecar EOF smoke failed (status $browser_sidecar_status): $browser_sidecar_output"
(
  cd "$work/deb/usr/lib/Coterm/browser"
  node --input-type=module --eval "const { chromium } = await import('playwright'); if (!chromium) process.exit(2);"
) || fail "packaged browser sidecar cannot load its local Playwright runtime"
printf 'PASS: packaged browser sidecar loads its pinned local Playwright dependency without launching Chromium\n'

set +e
live_voice_output=$(
  cd "$work/deb/usr/lib/Coterm/live-voice"
  COTERM_LIVEKIT_URL=ws://127.0.0.1:7880 \
  COTERM_LIVEKIT_API_KEY=package-smoke-key \
  COTERM_LIVEKIT_API_SECRET=package-smoke-secret \
  COTERM_LIVEKIT_ROOM=package-smoke-room \
  COTERM_LIVEKIT_VOICE_SESSION_ID=package-smoke-session \
  COTERM_LIVEKIT_STT_URL=http://127.0.0.1:1 \
  COTERM_LIVEKIT_STT_MODEL=whisper-1 \
  node --input-type=module --eval "const { createDefaultWorker } = await import('./live-voice-sidecar.mjs'); const { engine, shutdownSideEffects } = await createDefaultWorker(process.env, () => {}); if (!engine) process.exit(2); await engine.dispose(); await shutdownSideEffects();" 2>&1
)
live_voice_status=$?
set -e
[[ $live_voice_status == 0 && -z $live_voice_output ]] || \
  fail "packaged live voice sidecar/FFI import smoke failed (status $live_voice_status): $live_voice_output"
printf 'PASS: packaged live voice sidecar loads its pinned native FFI without opening a room\n'
printf 'PASS: Linux bundle verification\n'
