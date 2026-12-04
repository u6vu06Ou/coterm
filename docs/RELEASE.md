# Coterm Release 契約

本檔定義公開 release 的機器閘門與人工證據。版本唯一真相是
`package.json.version`；以下以 `<package-version>` 表示該值，不在文件寫死目前版號。

## Branch、tag 與產物

- 發布分支：`master`。
- tag：`v<package-version>`。
- Windows stable installer：`Coterm_<package-version>_x64-setup.exe`（Tauri NSIS 原生命名）。
- Linux：同版號的 `.deb` 與 AppImage。
- GitHub Release 必須附上與 `package.json.version` 相同版本的原生產物；不得上傳舊 Electron build。

## 機器閘門

以下命令全部 exit 0 才可發布，不得降低 coverage、skip job、把 opt-in ignored 當成已測，或用
`continue-on-error` 製造綠燈。Linux packaged/xvfb gates 在 Ubuntu 24.04 執行：

```sh
npm run ci:quality
cargo test --workspace --all-features --locked
bash scripts/check-rust-cutover.sh
npm run tauri:build:linux
xvfb-run -a npm run test:e2e
xvfb-run -a bash scripts/smoke-linux-package.sh
bash scripts/verify-linux-bundles.sh
npm run release:check
```

Windows 必須在原生 Windows runner 另跑 `cargo test --workspace --all-features --locked` 與
`npm run tauri:build`，再對產生的 NSIS installer 做人工 smoke。`.github/workflows/rust-port.yml`
以 Ubuntu + Windows matrix 執行 typecheck、cutover gate、完整 Rust tests 與 Tauri build。
`.github/workflows/ci.yml` 保留 TypeScript quality/parity oracle；不得恢復 Electron BDD、UI-total
或 packaged launcher。

## 人工 smoke

每次發布都建立一份含日期、commit SHA 與 tester 的證據，至少覆蓋：

1. Desktop：安裝／啟動／關閉、建立真實 PTY、輸入與輸出、重啟 reconnect、SQLite 持久化。
2. Web/mobile：layout、選取、scrollback、exactly-once input 與 `/live` 同步。
3. Windows IME：新注音 composition box 穩定，送字不重複；Windows通知、WebView2 crash recovery與NSIS
   side-by-side channel 必須在原生 Windows 實測。
4. Reader/artifacts：active 與 non-active pane 都可開啟；unsupported/not-found/ambiguous 正確 fallback。
5. Voice target lock：錄音期間鎖定原 terminal，只插入文字、不自動 Enter。即時雙向通話與麥克風／
   喇叭若沒有真人測試，不可由 offline protocol tests 取代。
6. Browser：真正的 Chromium navigation/action、approval/secret boundary、crash fallback 與 artifact
   寫入；missing/crash/timeout 不可拖垮一般 PTY。
7. Provider representative paths：依 release notes 列出新增或高風險 profile，實際模型未跑的項目明示。

For the my-kimi release, smoke both `claude-local-big` and `codex-local-big`: confirm the
400,000 context contract, `high` reasoning, one real tool result, correct session owner/Reader binding,
and restart/resume without cross-harness fallback.

真實硬體、網路、VPN、provider API 或 credential 不可用時，該項只能標 `BLOCKED`，不得用 mock、
單元測試、Linux source audit 或推測宣稱 `PASS`。

## 已知問題模板

發布當下填寫，並同步到 GitHub Release notes：

| ID | 狀態 | 重現方式／證據 | 影響 | 後續 issue |
|---|---|---|---|---|
| （無則填 None） | OPEN / BLOCKED / DEFERRED | 可重現命令或人工步驟 | 使用者可感知影響 | URL |

不得沿用無法由目前程式碼、測試或 live evidence 證實的舊版 blocked／lint debt。

## 發布流程

1. 確認在 `master`，working tree 只含本次授權的 release 變更。
2. 依序跑完機器閘門並保存摘要；Windows native gate 不可用時不得宣稱 Windows release ready。
3. 執行人工 smoke；未執行的真實環境項目標 `BLOCKED`。
4. 由目標平台執行 `npm run dist`，核對原生 installer 檔名與 `package.json.version`。
5. 建立 `v<package-version>` tag、推送 `master` 與 tag。
6. 建立或更新 GitHub Release，上傳產物，附 CI run URL、commit SHA 與已知問題。

## Beta side-by-side 安裝

目的：不改寫 stable 正式環境。`npm run dist` 由 `scripts/tauri-dist.ts` 依版號／
`COTERM_CHANNEL` 選 channel；`npm run dist:beta` 與 `npm run dist:stable` 可明確指定。
Beta 使用 `src-tauri/tauri.beta.conf.json` overlay，stable 與平台共用 resources 不複製成第二份清單。
原生 runtime 由 packaged identifier、版號與 explicit override 選擇同一 channel 的 userData/Web port。

| 資源 | stable（逐字保留） | beta |
|---|---|---|
| identifier | `io.coterm.app` | `io.coterm.app.beta` |
| productName / 顯示名稱 | Coterm | Coterm Beta |
| userData | channel-owned `Coterm` | channel-owned `Coterm Beta` |
| Agent API 預設 port | 43127 | 43128 |
| NSIS installer 檔名 | `Coterm_<v>_x64-setup.exe` | `Coterm Beta_<v>_x64-setup.exe` |

兩個 channel 的 SQLite、settings、session index、browser profiles、agent token、launchers 與 logs
全部隔離；`tauri.windows.conf.json` 鎖定 current-user NSIS，且不使用自訂 uninstall hooks或資料刪除邏輯，
沿用 Tauri 預設的 channel app-data 保留行為。
`tests/unit/app-identity.test.ts`、Rust `package_metadata` 與 channel unit tests 鎖定這個契約。
Rollback：停用／移除 Beta，不執行資料遷移，也不讓兩個 backend 同時開啟同一帳本。
