# Coterm Architecture

Coterm 的正式桌面後端是 **Rust + Tauri 2**，renderer 維持 React + Vite + xterm.js。
Linux 與 Windows 共用 contracts、repository、providers、terminal、core 與 web crates；
平台差異集中在小型 `cfg(target_os = "linux")` / `cfg(windows)` modules。

舊 `src/main/`、`src/preload/` 不再是正式入口或第二套後端；大部分只保留為 parity fixtures。
例外是 `src/main/browser/**` 與 `src/main/voice/live/**`，它們是 Rust 管理的 plain-Node sidecar
build inputs，不在 Electron process 執行。逐檔清單、依賴邊界與防回退規則見
`docs/rust-port/CUTOVER.md`。

## 程序與 composition root

- 原生進入點：`src-tauri/src/main.rs` → `coterm_tauri_lib::run()`。
- Composition root：`src-tauri/src/lib.rs`。Tauri setup 建立 event bus、固定 command router、
  repository、workspace operations、PTY bridge、provider runs、Agent API/Web server、
  approvals、voice 與可選 browser/voice sidecar owners。
- Desktop IPC：`src-tauri/src/command_surface.rs` 只註冊固定命令；renderer 沒有 arbitrary
  invoke、Node.js、filesystem 或 process API。
- Renderer adapter：`src/renderer/src/api/tauri-api.ts` 以 Tauri `invoke`/events 實作既有
  `AiTerminalApi`。一般瀏覽器使用 `browser-api.ts` 的 authenticated `/api/rpc` + `/live`。
- Web server：`coterm-web` 的 axum/tokio server 提供 renderer static files、一般 RPC、
  `/live` WebSocket、localhost token-gated `/api/v1/agent/*` 與 Access authentication。

## Rust 模組地圖

| Crate / module | 職責 |
|---|---|
| `coterm-contracts` | Serde DTO、typed errors、IPC/RPC/event wire contracts；鎖定 JSON casing、optional/null 與 UTF-16 邊界。 |
| `coterm-security` | Secret/PII/egress redaction、child environment sanitizing、canonical path policy 與 Git helpers。 |
| `coterm-storage` | rusqlite connection、v1–v18 migrations、transactions、`Repository`、SQLite/FTS search、backup/restore 與 retention。沿用 TS database，不另造 schema。 |
| `coterm-terminal` | portable-pty lifecycle、Linux login shell/Windows ConPTY、250K Unicode-scalar recovery scrollback、OSC/DEC/state detection、transcript/session utilities、usage/context/JEV/worktree helpers。 |
| `coterm-providers` | Claude CLI/Codex app-server process adapter、profiles/capability detection、council、launch shims 與限縮 Agent SDK sidecar 介面。 |
| `coterm-core` | `WorkspaceOperations`/`DesktopOperations`、run/approval/handoff coordination、event bus、dock/session restore、worktree/checkpoint、Agent workflows、files/artifacts、logging 與 summarizer。 |
| `coterm-web` | axum HTTP、RPC whitelist、Agent REST、`/live` replay/subscription、Cloudflare Access/token auth、rate limits 與 artifact preview authorization。 |
| `coterm-browser` | 可選 Playwright/Node sidecar supervisor、browser policy、approval/secret boundary 與 native artifact callbacks。預設關閉，故障不可拖垮桌面或 PTY。 |
| `coterm-voice` | STT/read-aloud/Edge TTS、live voice session/token/context control plane、限縮 LiveKit worker protocol 與 chunked fallback。 |
| `coterm-ssf` | SheetJS SSF-compatible native number formatting，供 Office artifact previews 使用。 |
| `src-tauri` | Tauri composition、fixed desktop command implementations、window lifecycle、native dialogs/notifications、backup restore/relaunch 與 packaged resource wiring。 |

各 crate 的公開 surface 由其 `src/lib.rs` 或鄰近子模組定義。依賴方向以 contracts/security/storage
為基礎，terminal/providers/core 建立產品行為，web 與 `src-tauri` 負責 transport/composition；
renderer 不直接 import Rust main 或 TypeScript legacy main。

## Canonical ledger：單一寫入者

`src-tauri/src/lib.rs` 在 channel-owned userData 目錄開啟唯一的
`Repository::open(.../ai-terminal.sqlite)`，再注入同一個 `WorkspaceOperations`。Desktop、Web、
Agent API、provider runs、terminal event batches、voice sessions 與 workflows 都經這個 owner
存取 SQLite，不把 raw connection 暴露給 renderer 或 sidecar。

SQLite 是對話與 terminal events 的唯一帳本；provider 原生 transcript/session files 是 discovery
來源，不會寫成第二套 app ledger。備份還原走同一 restore gate：停止新工作、drain active
handlers、關閉 terminal/browser/voice workers、替換 ledger 後 relaunch。舊 Electron main 不可
與正式 Rust 程序同時啟動。測試一律以 `COTERM_USER_DATA_DIR` 或 temporary path 隔離寫入。

## 主要資料流

### 鍵入 → Rust PTY → renderer/Web

```text
React/xterm.js
  → AiTerminalApi.terminalWrite
  → desktop fixed Tauri command（或 authenticated Web/Agent route）
  → TerminalBridge / PtyManager
  → portable-pty → Linux login shell（Windows：pwsh/PowerShell + ConPTY）

PTY bytes
  → bounded UTF-8 decode + output coalescing + 250K recovery ring
  → OSC/DEC/VT detection → canonical PtyState metadata
  → SQLite terminal event batch + AppEventBus
  → fixed Tauri event（桌面）與 /live WebSocket（瀏覽器）
```

Raw PTY output 不進一般日誌、state notification 或偵測解釋。Recovery scrollback 的 250K
Unicode-scalar cap 是 Rust port 的刻意行為差異，不是原 TS 的 2M-char 設定。差異與相容性邊界彙整見
`docs/rust-port/BEHAVIOR-DIFFERENCES.md`。

### 對話 turn → provider → SQLite/events

```text
renderer / Agent API
  → fixed send/run command or authenticated RPC
  → RunCoordinator/provider host + ApprovalBroker
  → profile/config resolution + sanitized child environment
  → Claude CLI / Codex app-server（或限縮 Agent SDK sidecar）
  → typed provider events + checkpoint/handoff/council coordination
  → same Repository transaction/event ledger
  → desktop events + /live
```

CLI credentials 與 provider upstream 設定只留在 host-side settings/profile boundary。Renderer
不能提供 arbitrary executable、shell command 或 environment。只有確實需要 Node Agent SDK、
Playwright 或 LiveKit RTC 的能力使用最小 sidecar；sidecar transport 是 typed/bounded protocol，
不是 general JavaScript evaluator。

### Browser/mobile Web

```text
browser renderer
  → browser-api.ts
  → POST /api/rpc（Origin/Access/rate-limit/whitelist）
  → same WorkspaceOperations / TerminalBridge
  → JSON response

live updates
  → WebSocket /live
  → replay persisted conversation/dock/terminal snapshots
  → subscribe same AppEventBus
```

瀏覽器不能 resize desktop-owned PTY。Cloudflare Access、Tailscale identity 與 localhost agent
bearer token 各自沿用原驗證順序；token 或 provider secret 不進 URL、renderer event 或日誌。

## Shell 與平台邊界

- Linux：預設使用者 login shell（`$SHELL` → passwd → `/bin/bash`），以 login + interactive
  模式啟動；bash/zsh 與 OSC 133/633 integration 使用平台專用 bootstrap。
- Windows：保留 pwsh 7 → Windows PowerShell 5.1 → cmd、ConPTY、PowerShell quoting、
  Win32 paths 與 WebView2 integration。
- 只有 Rust services 擁有子程序。Node sidecar 由 host 以 sanitized environment、固定 argv、
  bounded I/O 與 timeout/kill/reap 管理。

## Build 與驗證入口

- `npm run dev` / `npm run tauri:dev`：Tauri dev shell + standalone Vite renderer。
- `npm run build`：TypeScript/UI checks、Vitest，再建立 Tauri 原生 bundles；renderer 與兩個
  generated sidecar 由 Tauri `beforeBuildCommand` 統一產生。
- `cargo test --workspace --all-features`：完整 Rust suites；需要額外外部環境的 opt-in tests
  必須另行列出，不能把 ignored 當作已驗證。
- `npm run test:tauri:e2e`、`bash scripts/smoke-linux-package.sh`：真實 Linux desktop/package
  acceptance。
- `bash scripts/check-rust-cutover.sh`：確認正式 build/dev/package surface 沒有接回 Electron，
  fixtures 清單一致，且 composition root 維持單一 SQLite owner。

開發與驗證命令的執行時機見 `docs/DEVELOPMENT.md`；release/package 資源另見 `docs/RELEASE.md`。
