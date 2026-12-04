# Coterm — LLM Coding Agent Guide

## 專案定位

Coterm is a Windows-first workspace for coding agents, conversations, and terminal panes.
目前正式 desktop backend 已完成 Rust/Tauri cutover，Linux 與 Windows 都是支援目標。

- **Tauri 2 + Rust** 負責 PTY、SQLite、LLM providers、Agent/Web API、approvals、voice 與桌面整合。
- **React + Vite + xterm.js** renderer 保留；桌面由 `src/renderer/src/api/tauri-api.ts` 實作既有
  `AiTerminalApi`，瀏覽器使用 authenticated `/api/rpc` 與 `/live` WebSocket。
- SQLite 是對話與 terminal events 唯一帳本；只有 Rust composition root 建立正式 `Repository`。
- `src/main/` 與 `src/preload/` 不是 application entry；除 `browser/**`、`voice/live/**` 作為
  Rust-supervised plain-Node sidecar inputs 外，其餘僅為 parity fixtures。邊界見
  `docs/rust-port/CUTOVER.md`、`docs/rust-port/PARITY-FIXTURES.txt`。

## Rust 模組地圖

正式進入點是 `src-tauri/src/main.rs` → `src-tauri/src/lib.rs` 的 `run()`。Tauri setup 建立單一
repository/operations，再將 terminal、provider、voice、browser、desktop commands 與 Web host 接線。

| 模組 | 職責 |
|------|------|
| `rust/crates/coterm-contracts` | 共用 Serde DTO、typed error、IPC/RPC/event wire contracts。 |
| `rust/crates/coterm-core` | `WorkspaceOperations`/`DesktopOperations`、run coordination、event bus、approvals、handoffs、dock/session、worktree/checkpoint、files/artifacts、Agent workflows 與 logger。 |
| `rust/crates/coterm-providers` | Claude CLI / Codex app-server adapters、profiles、capability/executable detection、council、launch shims 與限縮 Agent SDK sidecar。 |
| `rust/crates/coterm-terminal` | portable-pty、Linux login shell/Windows ConPTY、250K recovery scrollback、OSC/DEC/`PtyState`、transcripts、sessions、usage/context/JEV。 |
| `rust/crates/coterm-storage` | rusqlite、v1–v18 migrations、`Repository`、FTS、backup/restore、retention。沿用 TS DB，不另造 schema。 |
| `rust/crates/coterm-web` | axum HTTP/WebSocket、RPC whitelist、localhost agent REST、Access/token auth、rate limiting 與 artifact preview。 |
| `rust/crates/coterm-security` | Redaction、child environment sanitization、canonical path policy。屬安全邊界，不可未審查放寬。 |
| `rust/crates/coterm-browser`、`coterm-voice` | Feature-gated browser/live-voice sidecar owners、native control plane 與 typed degraded fallback。 |
| `src-tauri` | Tauri composition、固定 command surface、window lifecycle、native integration、package resources、desktop acceptance。 |

完整邊界、資料流與單一 ledger 規則見 `docs/ARCHITECTURE.md`。

## 常用命令

| 命令 | 用途 |
|------|------|
| `npm run dev` | Tauri/Rust + Vite 開發模式（不啟動 Electron）。 |
| `npm run build` | TypeScript/UI checks、Vitest，再建 Tauri bundles。 |
| `npm run typecheck` | `tsc --noEmit`（含 renderer 與保留的 parity fixtures）。 |
| `npm run lint` | `eslint .`。 |
| `npm run test` | `vitest run`。 |
| `cargo test --workspace --all-features` | 完整 Rust tests；opt-in ignored tests另行揭露。 |
| `cargo test -p <crate>` | 執行修改所屬 crate 的 tests。 |
| `npm run test:tauri:e2e` | 真實 Linux Tauri desktop/SQLite/PTY 驗收；CI/VM 用 `xvfb-run -a`。 |
| `npm run verify` | 現行 JS quality/contract gates。完成 task 時搭配相關 Rust tests。 |
| `npm run security:scan` | Secret scan。 |
| `npm run tauri:build:linux` | 建 Linux `.deb` 與 AppImage。 |
| `bash scripts/check-rust-cutover.sh` | 防止 Electron runtime 回退、fixture 漂移或第二帳本 owner。 |

## 改碼規範

- **型別沿用不新造**：優先沿用既有 contracts、`ProviderAdapter`、`PtyState`、`Repository` 等介面；
  不為單一呼叫點新造重複型別。
- **測試先行**：新 Rust 邏輯補 unit/integration tests；動 desktop commands 或 Web routes 補真實
  router/HTTP/Tauri acceptance。非平凡邏輯至少留一個回歸時會失敗的檢查。
- **不改變安全邊界以遷就測試**：redaction、child env、path policy、IPC allowlist、approval、
  sidecar protocol 與 secret ownership 未經審查不可放寬。
- **動 symbol 前查影響面**：先用知識圖譜或 grep 查 callers，評估 blast radius。
- **不雙寫帳本**：不可從 sidecar、renderer、舊 Electron main 或獨立 script 開啟正式 SQLite 寫入。
  Tests 使用 isolated `COTERM_USER_DATA_DIR`/temporary DB。
- **commit 前驗證**：相關 Rust/JS tests、typecheck、changed-files lint、rustfmt/Clippy 與
  `git diff --check` 全過；未執行的 Windows 或 opt-in gate 明示。
- **不 commit/push 除非明確指示**。

## 關鍵檔案指路

| 職責 | 檔案 |
|------|------|
| 正式 composition、單一 SQLite owner、userData 路徑 | `src-tauri/src/lib.rs` |
| 固定 Tauri command surface 與事件 forwarding | `src-tauri/src/command_surface.rs` |
| Renderer 的 Tauri `AiTerminalApi` adapter | `src/renderer/src/api/tauri-api.ts` |
| LLM profile / provider / executable detection | `rust/crates/coterm-providers/src/` |
| PTY spawn / scrollback / resize / agent state | `rust/crates/coterm-terminal/src/` |
| Repository / migrations / SQLite ledger | `rust/crates/coterm-storage/src/` |
| Agent REST 與 HTTP/WebSocket | `rust/crates/coterm-web/src/` |
| cutover 驗證與 parity fixtures 清單 | `scripts/check-rust-cutover.sh`、`docs/rust-port/CUTOVER.md` |

## 相關文件

- `docs/ARCHITECTURE.md` — 正式 Rust/Tauri 模組邊界與資料流。
- `docs/DEVELOPMENT.md` — 開發方法論與驗證論。
- `docs/RELEASE.md` — release 門檻與冒煙測試。
- `docs/AGENT-API.md` — Agent REST API 端點。
- `docs/CUSTOMIZING.md` — 使用者自訂口。
- `docs/PLATFORM-SUPPORT.md` — 平台支援矩陣。
