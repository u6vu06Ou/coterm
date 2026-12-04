# P8.2 Chromium 實機證據

日期：2026-11-22。此檔只記錄實際執行過的證據，不把 opt-in ignored、離線 fake runtime 或原 TypeScript 測試冒充正式 Rust sidecar 的實機驗收。

## 隔離環境

- Node：`v24.22.3`。
- Playwright／core：專案鎖定的 `1.61.0`。
- Chromium：Playwright chromium v1228（Chrome for Testing 149.0.7827.55），安裝於 ignored 的 `target/p8-browser-live-20261122/browsers/`。
- 未使用 sudo 或系統套件安裝；測試 web fixture 使用 `127.0.0.1:18000`，資料庫、截圖、下載與 browser profile 都在每次 UUID 隔離的 `target/coterm-browser-live-tests/` 下。

準備命令：

```bash
PLAYWRIGHT_BROWSERS_PATH="$PWD/target/p8-browser-live-20261122/browsers" \
  npx --no-install playwright install chromium
```

## 原專案 live oracles：17 項全實跑

```bash
COTERM_BROWSER_LIVE_REQUIRED=1 \
PLAYWRIGHT_BROWSERS_PATH="$PWD/target/p8-browser-live-20261122/browsers" \
  npm run test:integration -- tests/integration/browser-live.test.ts tests/integration/browser-b4-live.test.ts
```

結果：`Test Files 2 passed (2)`、`Tests 17 passed (17)`，0 skipped，7.27s。這裡驗證原 runtime 的 P0、stale refs、snapshot diff、wait/network redaction、dialogs、downloads、Markdown/SSRF、console、assert、screenshots、shadow/iframe、CAPTCHA 與 batchFill/secret 行為；它不是單獨的 Rust production-path 證明。

## 正式 Rust-owned sidecar：production vertical slice

```bash
npm run build:browser-sidecar
PLAYWRIGHT_BROWSERS_PATH="$PWD/target/p8-browser-live-20261122/browsers" \
CARGO_INCREMENTAL=0 \
  cargo test -p coterm-browser --test live_chromium -- \
  --ignored --nocapture --test-threads=1
```

最終結果：`test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out`。

該測試實際經過 `BrowserDispatcher` → `BrowserRuntime` → supervised Node → generated production bundle → Playwright Chromium，並驗證：

- runtime/P1 feature-off 拒絕、精確 loopback allowHosts 與其他私網目標拒絕。
- create/list session、navigate、P0 click、P1 text assertion。
- Host callback 的 level-3 fill 審批；密鑰成功填入、結果不帶明文、one-shot consume 重播 `secret_unavailable`。
- Native Markdown extraction、FTS search、inline screenshot data URL、單一 artifactSaved event 與隔離保存路徑。
- Chromium active 時 owner shutdown 成功且非 forced，後續 execute 為 typed closed/crashed，secret 清除，二次 shutdown 為 no-op。
- 測試結束另有 process inspection，沒有留下此隔離安裝的 Chromium process。

## 正式 Rust-owned sidecar：真實 Chromium crash 與恢復

```bash
PLAYWRIGHT_BROWSERS_PATH="$PWD/target/p8-browser-live-20261122/browsers" \
CARGO_INCREMENTAL=0 \
  cargo test -p coterm-browser --test live_chromium \
  production_chromium_crash_is_typed_closable_and_replaceable -- \
  --ignored --nocapture --test-threads=1
```

結果：`test result: ok. 1 passed; 0 failed; 0 ignored`。上述整檔命令則同時通過本節與前一節共 **2 項** production live tests。

- 測試只從自己的 `/proc` descendants 找出隔離 browser root，依 executable path、root executable name 及沒有 `--type=` subprocess marker 精確選取；以固定 `/bin/kill -KILL <pid>` 終止，不新增 production 測試後門。
- `listSessions` 實際回報 `crashed`；session-level `listPages` 回 `browser_crashed` 與固定安全文字。Crashed session 可關閉且從列表移除。
- 同一 owner 可建立新的 ready session，ID 不同；關閉新 session 後 Node graceful exit 0、`forced == false`。
- page close 會先移除 page 的既有行為未被改寫；typed crash 在 session boundary 驗證，不包含已移除 pageId 應回 `browser_crashed` 的錯誤假設。

保存的產物：

- `shots/p8-native-chromium.png`：真實 Chromium 頁面截圖，密碼欄只有遮罩。
- `shots/p8-native-chromium.md`：由 production action 經 native artifact host 保存的 Markdown。

若要重存上述兩個證據檔，測試命令另加 `COTERM_BROWSER_LIVE_EVIDENCE_DIR="$PWD/docs/rust-port/shots"`；一般測試不會寫入 source tree。

## 正式 Tauri desktop：Chromium-active close／restore

```bash
npm run build:browser-sidecar
PLAYWRIGHT_BROWSERS_PATH="$PWD/target/p8-browser-live-20261122/browsers" \
  xvfb-run -a env CARGO_INCREMENTAL=0 \
  cargo test -p coterm-tauri live_browser -- \
  --include-ignored --nocapture
```

結果：`test result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 111 filtered out`。

- 兩項測試都透過固定公開 browser IPC 與 `BrowserDesktopRuntime::production` 啟動真正 headed popout，session `ready`、auto-grant 生效，並看到隔離安裝中的 root `chrome` process。
- `shutdown_services` 的正式有序關閉路徑回傳 0，關閉後拒絕新命令、撤銷 grants 且不留下 Chromium descendants。
- `NativeDesktopDataHost::prepare_restore` 在帳本替換前實際關閉同一 owner；pre-restore secret 無法再 resolve、grant 清除，後續工作回 typed closed error。
- fixture 只在 `cfg(test)` 編譯；xvfb 單一 display 的 placement 由 host 供應固定合法矩形，未新增 renderer test invoke 或 process API。

## 回歸與靜態檢查

- `PLAYWRIGHT_BROWSERS_PATH=... cargo test -p coterm-browser --quiet -- --test-threads=1 --include-ignored`：**74 passed／0 failed／0 ignored**，包含上述兩項 Rust-owned browser live 與正式 generated bundle。
- `npm run test:browser-sidecar`：**32 passed／0 failed**。
- 原指定 live oracle 再次 **2 files／17 passed／0 skipped**；本輪沒有修改原 TS runtime。
- 加強審查前完整 `cargo test --workspace --quiet -- --test-threads=1` 曾為 **948 passed／0 failed／7 ignored**；當時三個 browser live/bundle 與兩個 desktop live 已由上述 opt-in gates 實跑，其餘兩個為既有 SSF differential。加強測試後的最後一次完整複跑在未修改的 `coterm-terminal` keepalive cadence 多送一次 Codex ping，於該 crate **204 passed／1 failed** 停止，不能記成最終全 workspace 全綠；完整名稱單獨重跑 **1 passed**，此既有 flake 留 P8.7。
- `cargo clippy -p coterm-tauri --all-targets -- -D warnings`、rustfmt、`npm run typecheck`、`git diff --check` 均 exit 0。

## 尚未宣稱的邊界

- Linux xvfb 單一 display 已實測 headed popout；多螢幕 placement 有純函式對照測試，但沒有實體多螢幕驗收。
- 沒有 Windows 原生 browser/process-tree 測試，既有 MinGW blocker 不變。
- 本證據不等同 41 actions 全部各自走過一次 production Chromium；原 17 項行為 oracles 與 production vertical slices分開記錄。P8.2 的指定驗證已完成，後續語音與 cutover 工作仍依 PLAN 繼續。
