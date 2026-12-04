# Rust/Tauri Runtime Cutover

## 生效邊界

自 P8.6 起，桌面應用程式的唯一正式入口是 `src-tauri/src/main.rs`，由
`src-tauri/src/lib.rs` 建立 Tauri shell、唯一的 `coterm_storage::Repository`、固定 IPC
command surface、事件匯流排與 Web/Agent API。React renderer 仍使用同一份
`AiTerminalApi` 型別，但桌面 desktop adapter 位於 `src/renderer/src/api/tauri-api.ts`。

`npm run dev`、`npm run build`、`npm run dist` 與 `npm run test:e2e` 都只走 Tauri/Rust。
Tauri 的 `beforeBuildCommand` 只產生 renderer 與明示的 Node sidecar bundles；套件資源清單位於
`src-tauri/tauri*.conf.json`，不包含 Electron main、preload、`out/main` 或 `out/preload`。

正式桌面只有在 `src-tauri/src/lib.rs` 的 composition root 開啟一次
`ai-terminal.sqlite`。所有桌面、HTTP、WebSocket、provider、voice 與 terminal 服務共用同一個
`WorkspaceOperations`/`Repository`，不得另建第二個帳本寫入者。舊 Electron main 不可與正式
Rust 程序同時啟動；parity tests 只能使用自己的 temporary database。

## 保留的 TypeScript parity fixtures

除了下方明示的 plain-Node sidecar 輸入外，`src/main/` 與 `src/preload/` 的 TypeScript 不再是
application source 或 Electron build entry。逐檔保留清單是
`docs/rust-port/PARITY-FIXTURES.txt`；parity 的用途僅為：

1. 對照 Rust port 的 unit/integration/contract oracle 與 schema/migration fixtures。
2. 讓 `npm run typecheck` 繼續檢查尚未移除的原介面，避免對照資料悄然漂移。
3. 讓 Rust tests 能讀取原規則、manifest、schema 與 IPC declarations 作相容性檢查。

清單由下列指令產生，增刪 fixture 時必須一起更新並說明原因：

```sh
find src/main src/preload -type f -name '*.ts' -printf '%p\n' | sort > docs/rust-port/PARITY-FIXTURES.txt
```

`src/shared/` 與 `src/renderer/` 是現行 renderer 的正式原始碼，**不是** legacy fixtures。
`src/main/browser/**` 與 `src/main/voice/live/**` 是例外：它們同時是
`tools/browser-sidecar.mjs`、`tools/live-voice-sidecar.mjs` 的 plain-Node build inputs，在 Rust
supervisor 下執行，**不在 Electron main process 執行**，也沒有 Electron runtime dependency。
`tools/claude-agent-sdk-sidecar.mjs` 同樣是經過限縮介面的正式 sidecar。這些來源不因此恢復
Electron application entry，sidecar 只能透過 typed host callbacks 使用原生 artifacts/ledger。

舊 `tests/e2e` Electron Playwright specs 只留作後續對照資料，不再由任何 npm script、CI job 或
active Playwright command 執行。正式桌面驗收使用 `scripts/test-tauri-e2e.sh` 與 packaged native
smoke。原 standalone `browser:mcp` 已移除：它會建立第二個 browser-index owner；browser MCP
只能連到正在運行的 Coterm authenticated Agent MCP route，不能另開正式帳本。

## 開發依賴與執行依賴的分別

`electron` 及其 TypeScript 型別、`@lydell/node-pty` 只供上述 fixtures/oracles 編譯或測試時使用；
它們不是 Tauri 套件的 runtime resource。`electron-log`、`electron-store` 在既存 fixtures 已無引用，直接移除。
`electron-vite`、`electron-builder`、Electron `main` metadata 與 `install-app-deps` postinstall
不再屬於開發、建置或安裝流程。Node dependencies 是否實際隨產品交付，只由 Tauri resource
allowlist 決定，不由 npm `dependencies` 目錄自動整包複製。

## 防止回退

每次 P8.6 驗證都執行：

```sh
bash scripts/check-rust-cutover.sh
```

此 gate 檢查：

- npm 的正式 dev/build/dist/e2e entry 沒有 Electron runner，且不存在 Electron package metadata。
- Tauri 只指向 standalone Vite renderer 與固定 sidecar/resource allowlist。
- fixture manifest 與實際保留的 main/preload 檔案完全一致。
- Rust composition root 保留單一 `Repository::open(.../ai-terminal.sqlite)`。
- package metadata tests 不會再把 Electron manifest 當成正式建置來源。

新功能不得把 `src/main` 或 `src/preload` 接回 production import graph，也不得為了讓舊 e2e
通過而恢復 Electron builder。需要新增 parity fixture 時，應優先讀取現有檔案；只有未被覆蓋的
原始契約才加入清單。
