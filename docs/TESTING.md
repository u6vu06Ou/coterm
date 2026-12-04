# Coterm Testing

Coterm 的驗證分成 Rust 行為測試、TypeScript parity oracle、真實 Tauri desktop acceptance、
Linux packaged smoke 與需額外設備／服務的 live gates。不同層級的證據不可互相冒充。

## 常用入口

```sh
npm run test:unit
npm run test:integration
npm run test:contract
npm run test:coverage
cargo test --workspace --all-features --locked
bash scripts/check-rust-cutover.sh
xvfb-run -a npm run test:tauri:e2e
npm run test:packaged
```

- Unit/integration/contract 仍可由原 TypeScript fixture 建立行為 oracle；測試帳本必須位於 temporary
  path，不可與開發中的正式 Coterm 共用 userData。
- `test:coverage` 鎖定 committed global floor，不得為了讓 CI 變綠降低 coverage。
- Rust opt-in ignored tests要列出原因並另行執行；一般 workspace pass 不代表 live model、LiveKit、
  Edge TTS、Windows原生或 microphone 已驗收。
- `check-rust-cutover.sh` 保證正式 scripts、CI、Tauri resources 沒有回到 Electron，也沒有 standalone
  browser database owner。

## 真實桌面 acceptance

`scripts/test-tauri-e2e.sh` 建置正式 renderer 與 release native executable，在隔離的
`COTERM_USER_DATA_DIR` 啟動，透過固定公開 `AiTerminalApi` 驗證：

1. projects/conversations/settings 的 SQLite round trip。
2. Search index與workspace reconnect。
3. 兩個真實 bash PTY、實際 input/output events、split dock與重連。
4. PNG screenshot與structured JSON checks；不是只確認 process沒有立即結束。

這個 driver的opt-in hooks不新增公開 AiTerminalApi、generic invoke、renderer emit或 arbitrary
process能力。Linux VM以`xvfb-run -a`執行；Windows需在原生 runner提供對應桌面驗收，不能把
Linux screenshot當成 Windows WebView2/ConPTY證據。

## Packaged 與選用功能

- `npm run test:packaged` = Linux Tauri build + `scripts/smoke-linux-package.sh`。後者從實際 `.deb`
  payload啟動，不走build tree executable，並驗證 renderer、SQLite、PTY、HTTP、WebSocket、有序關閉
  與 ledger drain。
- `bash scripts/verify-linux-bundles.sh` 解開.deb/AppImage，逐項比對 reviewed resources、native ELF、
  sidecar與禁止帶入的舊Electron payload。
- `xvfb-run -a bash scripts/smoke-optional-features.sh` 注入 browser/live-voice missing/crash/timeout，
  驗證typed failure或chunked fallback後仍能使用真實bash terminal；它不開房間或使用音訊設備。
- 真實Chromium、正式sidecar bundle、LiveKit FFI等opt-in suites必須用其指定environment明確執行。

## UI action inventory 與測試契約

所有可點、可輸入、可拖曳或鍵盤操作的 renderer 元件都應有語意化且唯一的 `data-action-id`。
`npm run check:ui-actions` 與 `npm run build` 會阻止漏標或重複；`scripts/lib/ui-action-catalog.ts`
保留 SAFE／STATEFUL／DESTRUCTIVE／EXTERNAL 分級。穩定ID只是定位契約，不是通過證據。

新增UI行為時，應在正式Tauri acceptance或focused unit/component test加入可判定oracle，例如
UI state、SQLite state或privacy-safe `ui.action` log，不能只驗證「click沒丟exception」。
`ui.action`只允許action ID、surface、control type、interaction與identified，不寫label、input
value、clipboard、PTY output或對話內文。 destructive/external actions使用disposable fixtures，
live驗證必須由操作者明確opt in。

舊`tests/e2e/` Electron Playwright specs、`scripts/run-ui-total.ts`與
`tests/fixtures/ui-total-release-baseline.json` 僅留作歷史對照資料；Electron launchers不再是active
npm/CI/release gates，也不得為了沿用舊基線恢復舊backend。舊report中的BLOCKED／NOT_COVERED不得
改寫成PASS，歷史PASS也不能取代現行原生acceptance。

## 狀態與證據規則

| 狀態 | 唯一合法意義 |
|---|---|
| `PASS` | 指定命令實際執行且 exit 0；相對應產品平台與正式入口確實被覆蓋。 |
| `FAIL` | 測試或產品oracle失敗；保留失敗輸出，修正後重跑，不只引用最後一次成功。 |
| `BLOCKED` | 需要缺乏的live provider、OS/device或授權；明示需要的環境，不用mock冒充。 |
| `NOT_COVERED` / ignored | 尚未執行或尚無可信情境；不得算入pass數或宣稱功能可用。 |

開發與CI使用Node.js 24.x（`.node-version`、`package.json.engines.node`）。 CI matrix另有Linux與
Windows原生Rust/Tauri build；release責任與人工證據見`docs/RELEASE.md`。
