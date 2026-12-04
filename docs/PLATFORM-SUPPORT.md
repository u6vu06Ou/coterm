# Platform Support

Coterm is **Windows-first**, with a native Rust/Tauri backend on both Windows and Linux.
The original TypeScript/Electron main process is retained only as parity fixtures and narrow
plain-Node sidecar inputs; it is not a supported second application runtime.

## Support matrix

| Platform | Tier | Status |
|---|---|---|
| Windows 10/11 x64 | Tier 1 | ConPTY, pwsh/PowerShell, WebView2 and NSIS paths are retained. Native Windows CI builds/tests are required; this Linux VM does not claim Windows runtime acceptance. |
| Ubuntu 24.04 x86_64 | Tier 1 | Native portable-pty, login shell, HTTP/WS, `.deb` and AppImage are implemented and exercised by Rust tests, xvfb desktop e2e and packaged smoke. |
| macOS | Unsupported | Current `coterm-tauri` deliberately supports only Linux and Windows. Do not remove that guard without a real port and test plan. |

## Terminal and shell behavior

- **Windows:** pwsh 7 → Windows PowerShell 5.1 → cmd, using ConPTY. Windows executable lookup,
  PowerShell quoting, native paths, Win32 persistent launcher PATH and WebView2 handling stay in
  `cfg(windows)` modules.
- **Linux:** the user's login shell (`$SHELL` → passwd entry → `/bin/bash`) starts as a login +
  interactive shell. bash/zsh/pwsh integration uses OSC marks where available. `portable-pty`
  replaces the old Node PTY runtime; recovery scrollback is capped at 250K Unicode scalar values.
- **Provider CLIs:** Rust resolves and spawns `claude`/`codex` with sanitized environments and bounded
  subprocess ownership. Optional Agent SDK/Playwright/LiveKit Node sidecars are supervised by Rust;
  they are not Electron children running as Node.

## Desktop and packaging

- Windows uses WebView2 and Tauri NSIS artifacts. `npm run dist` selects stable/beta from the version;
  `npm run dist:beta` and `npm run dist:stable` are explicit alternatives. Channel userData and the
  default Agent API port remain isolated, and uninstall does not delete app data.
- Linux uses WebKitGTK 2.34+ (Ubuntu 24.04 satisfies this). `npm run tauri:build:linux` produces `.deb`
  and AppImage. `scripts/verify-linux-bundles.sh` and `scripts/smoke-linux-package.sh` inspect and run
  real packaged payloads.
- `src-tauri/src/desktop_window.rs` owns platform window behavior. `src-tauri/src/lib.rs` owns the one
  canonical `ai-terminal.sqlite` repository shared by desktop, Web and Agent transports.
- `scripts/generate-icon.ps1`, `scripts/generate-codex-protocol.ps1`, `scripts/coterm-host.ps1` and
  `scripts/coterm-host-hidden.vbs` are Windows-only utilities, not prerequisites for Linux development.

## CI and evidence limits

`.github/workflows/rust-port.yml` is the native Ubuntu + Windows test/build matrix. Until that matrix
and manual Windows acceptance have run, Windows-specific behavior is source-audited/configured rather
than claimed as locally verified. Existing MinGW cross-link limitations are tracked in
`docs/rust-port/BLOCKED.md`; they are not converted into skipped Linux failures or false passes.
