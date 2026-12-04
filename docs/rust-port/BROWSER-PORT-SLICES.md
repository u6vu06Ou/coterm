# P8.2 分段執行範圍

本檔只記錄瀏覽器長項目的工作邊界，不把分段完成當作 P8.2 全部驗收。歷程與實際測試結果見 `PROGRESS.md`，真 Chromium 證據見 `BROWSER-EVIDENCE.md` 與 `shots/`。

## 2026-11-22 — 正式入口、動態政策與單一 owner 接線（本commit）

### 本切片完成

- `BrowserDesktopRuntime` 在 Tauri production setup 建立。本切片當時 release 預設 `browser-sidecar = off`；現行 release 已預設 `browser-sidecar = on`，仍維持 lazy：沒有第一個合規 action 就不驗證 Node 資源、不 spawn sidecar、不碰 Chromium。
- 25 個既有 browser IPC commands 全部註冊：22 個 registry actions 與 URL metadata、open-in-agent、desktop-only secret issue 三個特殊契約。`browser-artifact:saved` 使用既有 typed event channel，只包含 path/pageUrl/title/savedAt。
- 同一個 transport/runtime owner 進入一般 HTTP/WS RPC、Agent REST 與 MCP；不把 secret issue 加進 web allowlist。修正 Web `openInAgentBrowser` 使用 scalar `{target}` normalization，不保留原 Electron forwarding 的形狀歧異。
- open-in-agent 保留 direct createSession 的 explicit-mode probe 語意；本機 HTML 經現有 loopback preview token 開啟，不使用 `file:`。artifact URL 只產生預覽 metadata，不啟動瀏覽器。
- 單一 memory vault 共用 IPC issue、sidecar resolve/consume；TTL/大小限制、單次 consume 與 shutdown 清除沿原契約。
- Preview roots 與實際 bound port 每次讀取。每個 sidecar action 透過窄 `runtimePolicy` callback 更新網路模式、allowHosts 和 loopback port；不需要為設定變更重啟 process 或遺失 sessions。P0/P1 flags 與 approval mode 同樣 live。
- 本機 loopback origin 會自動加入政策，不受使用者 allowlist 影響。disabled open-in-agent 在建立 filesystem grant 前 fail closed。
- 正式的 Web-close 後 browser-shutdown 順序接入 desktop close；runtime owner 保持 lazy/reuse/drain/terminal shutdown。這是 default-off desktop path 的驗證，不是 Chromium-active close 驗收。

### 明確不屬於本切片／尚未完成

- `agentBrowserWindow` 與 `agentBrowserFullAccess` 的 window placement、mode probe、new-session auto-grant 尚未接到正式 production path；sidecar 仍禁止 action input 授權自己。
- 未執行新的真 Chromium tests：P0/P1 scripts、平行 sessions、popup/iframe/download、實際 data URL 與 indexed artifacts、Chromium-active page-close/idempotence/window close。既有 `BROWSER-EVIDENCE.md` 不能被重寫成涵蓋這些項目。
- 本切片沒有完成 backup/restore 後重建 browser owner 的生命週期，P8.2 不能因此在 restore 後保留或重建 live sessions。
- Linux GTK e2e 只走預設關閉的桌面入口，沒有宣稱 Windows、WebView2 或瀏覽器 UI 已實測。
- 真實網站、CAPTCHA、Crash/timeout、秘密不外流的主 program/browser/process 聯合證據仍待 P8.2 後續切片。

## 2026-11-22 — Popout／full-access 與 restore-safe owner（本輪）

### 本切片完成

- `agentBrowserWindow` 預設 popout 透過 live host policy 進入原 `BrowserRuntimeManager`；設定 embedded 時不把既有 headed/headless session 強制彈出。原生 Tauri 讀取可用螢幕 work area 與主視窗 bounds，純函式對齊原版另一螢幕優先、單螢幕約 55%×80% 的配置，sidecar 只接受 host 計算後的四個 bounded integers，沒有任意 Chromium argv。
- `agentBrowserFullAccess` 沿用原 createSession 成功後才 grant 的 hook。新增 `sessionAutoGrant` typed callback 只綁定當前 `session.create` 與 UUID；不存在通用 grant RPC，action input 也不能開啟授權。只在 host 接受後才寫入 Node grant map，action response 前排空 callback 並校正 create DTO；拒絕後 list/action 仍是未授權，close/revoke／secret 邊界不變。
- 每個 action 的 live gates 仍分別讀取 P0/P1，`runtimePolicy` 重新提供網路、popout/full-access；Rust／Node 兩端都對六欄位與 placement 做嚴格 shape validation，缺失／錯誤 policy 不讓 sidecar 自行決定權限。
- backup restore preparation 改為 async，先阻止新命令，再 await browser drain/close、清 secrets/grants/index，接著 terminal shutdown 與 SQLite restore。既有 fallback relaunch 維持；新 owner 由重啟建立，不把 pre-restore sessions 帶過帳本交換。原生測試實際關閉 owner、驗證 secret 失效與 execute fail closed。

### 驗證與尚未完成

- 正式 sidecar **32 passed**；native sidecar-process 含正式 bundle **6 passed**；desktop restore **6 passed**、browser host policy **6 passed**；原 popout/open-in-agent/browser/secret/B4 oracles **65 passed**。完整 Rust workspace **947 passed／0 failed**；三個 opt-in ignored 中正式 bundle 已由上述六項涵蓋。
- 本輪未啟動 Chromium，沒有實際視窗位置、headed/headless 差異、多螢幕、popup/download、crash、secret-live 或 Chromium-active restore/close 證據。Windows 僅保留共用 cfg-compatible code path，未解決既有 MinGW blocker。
- P8.2 仍未勾選。下一步應優先準備可啟動的隔離 Chromium，實跑 create/list、popout/grant 狀態、P0/P1、artifacts、crash/secret-live 與 active close/restore；同時保留現有官方 P8.2 integration 驗證命令，不以離線測試取代。

## 2026-11-22 — 正式 sidecar 的隔離 Chromium 實機驗收（本輪）

### 本切片完成

- 以專案 `target/` 下的隔離 Playwright browsers 安裝啟動真正 Chromium；原 `browser-live` 與 `browser-b4-live` 加 `COTERM_BROWSER_LIVE_REQUIRED=1` 後為 **17 passed／0 skipped**，不再是過去假綠的 17 skipped。
- 新增獨立 opt-in `coterm-browser/tests/live_chromium.rs`，使用正式 `out/browser-sidecar.mjs`、單一 `BrowserRuntime` 和 live `BrowserDispatcher`，不是直接再測一次 TypeScript manager。
- runtime-off、P1-off 都在 dispatch 前拒絕；私網預設仍關閉，只以 trusted host policy 允許測試 fixture 的精確 `127.0.0.1:<port>`。建立/列出 session、navigate、P0 click、P1 assert 均對真頁面生效。
- 原生密鑰 vault 經 callback 填入密碼欄，實測 level-3 審批、結果不含明文、one-shot consume 重播失敗與 shutdown 清除。
- `saveExtraction` 寫出 bounded Markdown、native FTS 可搜回、普通截圖同時回 data URL 與恰好一筆 native artifactSaved；保存路徑都在隔離 userData。保留 Chromium active 執行 owner shutdown，結束後拒絕新工作，並檢查沒有本輪 Chromium process 殘留。
- 證據保存為 `shots/p8-native-chromium.png` 和 `shots/p8-native-chromium.md`，詳細指令及數量見 `BROWSER-EVIDENCE.md`。

### 驗證與尚未完成

- Native live **1 passed**，完整 browser crate 含所有 opt-in **73 passed**；原 browser unit **68 passed**、Node sidecar **32 passed**，首次完整 Rust workspace **947 passed／0 failed**。最後一次複跑碰到未修改的 terminal keepalive cadence flake，多送一次 Codex ping；完整名稱單獨重跑通過，仍如實保留全 workspace 最後一次非全綠紀錄。一般 workspace 的新 live ignore 已由指定命令另行實跑，不把 ignore 算通過。
- 初次 native test 錯把普通 inline screenshot 當成 artifactOnly 的 `{artifactPath}` 結果，按原契約改為從 artifactSaved 取 path 後通過；Clippy 另要求將同步 event guard 在 await 前明確離開 scope，已修正並重跑。
- 本輪沒有實測 Chromium crash、headed/popout 視窗、多螢幕、正式 Tauri active-close/backup-restore，或 Windows。原生 artifacts/secret/P0/P1 的單頁 production path 已驗證，不代表每個 sidecar action 都另跑過一次 production Chromium；原 17 項行為 oracles 與本項 production vertical slice同事實並列，不相互冒充。
- P8.2 維持未勾選。下一步補 production Chromium crash／崩毀後 typed state，再驗 active browser 的正式桌面 close/restore；完成後重跑本輪必要 live gate。

## 2026-11-22 — 真實 Chromium crash 與 session 恢復（本輪）

### 本切片完成

- 在既有 `live_chromium.rs` 新增 Linux opt-in acceptance，沿用 generated production sidecar、`BrowserRuntime`、`BrowserDispatcher` 和真正 Chromium，沒有 fake runtime 或測試專用 host callback。
- 測試只追溯自己的 `/proc` descendant tree，且 root browser executable 必須位於絕對、隔離的 `PLAYWRIGHT_BROWSERS_PATH` 下；排除有 `--type=` 的 renderer/GPU/zygote subprocess 後，以固定 `/bin/kill -KILL <pid>` 終止 root Chromium，不開放 production process API。
- `listSessions` 在輪詢期限內回報原契約的 `crashed`；session-level `listPages` 回 typed `browser_crashed`＋固定安全文字。Crashed session 可 close、列表清除，新的 session ID 能在同一 owner 下啟動並回 ready，最終 Node exit 0／非 forced。
- 原 page close event 會先移除 page，因此 pageId action 的實際錯誤是 `not_found`；typed crash 驗證放在 `requireSession` 的 session boundary，不修改原 runtime 來迎合測試。此次沒有 production code 變更。

### 驗證與尚未完成

- Focused crash live **1 passed**；完整 Rust-owned Chromium 兩項 live 均通過。Browser crate 含全部 opt-in **74 passed**、Node sidecar **32 passed**、原 live oracle **17 passed**、完整 workspace **948 passed／0 failed**；一般 workspace 的三個 opt-in ignored 為兩個 SSF differential與已在完整 browser gate 通過的 generated bundle。
- 第一版測試的 root-process argument predicate 有誤，造成尚未 crash 就 panic；根據實際 `/proc` 資料改為 pathname＋subprocess marker 辨識。接著發現 page 已刪而不可用 pageId 驗 crash，改用 session-level public action，兩次紅燈均如實保留，沒有改寬安全政策。
- headed/popout、多螢幕、正式 Tauri Chromium-active close／restore 及 Windows 仍未實測；不宣稱 41 個 actions 都各自走過 production Chromium。P8.2 維持未勾選，下一步驗證正式桌面 active-browser 關閉與還原生命週期。

## 2026-11-22 — 正式桌面 Chromium-active 關閉／還原與 P8.2 收尾（本輪）

### 本切片完成

- 兩個 Linux opt-in tests 都由正式 `BrowserDesktopRuntime::production` 組 lazy owner，經固定 `browser:session:create` IPC 啟動真正 Chromium。回傳 session 為 `headed`／`ready` 且 full-access grant 已生效；process inspection 另確認隔離安裝下有 root `chrome`，不是只用 headless fixture 冒充 popout。
- `desktop_window::shutdown_services` 在 browser active 時執行正式 Web→browser→terminal→provider→SQLite 關閉協調中的實際 browser 段，回傳 0、後續 fixed command 回 typed closed error，approval grants 全部撤銷。
- `NativeDesktopDataHost::prepare_restore` 實際 await 同一 owner 的 drain/close，再進既有 terminal／SQLite restore lane；舊 opaque secret 已消失、舊 grant 已撤銷，未使用的 secret 不會跨過帳本還原。
- 兩條路徑都等到沒有測試自己的 Chromium descendants；檢查只讀 `/proc` 並限縮 executable 在隔離 `PLAYWRIGHT_BROWSERS_PATH`，沒有 kill/process renderer API 或新 production callback。

### 驗證與完成邊界

- `npm run build:browser-sidecar` 後以 xvfb 執行 desktop live：**2 passed／0 failed／0 ignored**。完整 browser crate 含 opt-in **74 passed**、原 live **17 passed／0 skipped**、sidecar **32 passed**。
- 獨立審查發現並促成修正：正式共用同一 ApprovalBroker／CommandRouter，restore 真正先進 restore gate 並驗 pending cancel 與 typed secret unavailable；shutdown 納入 router／workspace／terminal／browser participants，公開命令最後為 `COMMAND_UNAVAILABLE` 且 direct owner 為 `browser_crashed`。兩個 live tests 由 static async mutex 結構化串行，browser root canonicalize 且必須位於 repo `target/`；timeout 會 await shutdown 再查殘留，執行 runtime 也改用正式 Tauri runtime。
- 加強前完整 Rust workspace **948 passed／0 failed**；七個 ignored 為已由完整 browser gate 覆蓋的三個 browser live/bundle、本次已由桌面 gate 實跑的兩個 desktop live，以及兩個既有 SSF differential。加強後最後一次完整複跑碰到既有 terminal keepalive cadence flake，該 crate **204 passed／1 failed** 後停止；完整名稱單獨重跑 **1 passed**，不冒充最終全綠。
- Clippy `-D warnings`、rustfmt、TypeScript typecheck、lint、secret scan、diff whitespace 與完整 xvfb Tauri e2e 全過。本輪除 `cfg(test)` fixture／acceptance 外沒有 production code 修改。
- P8.2 依計畫驗證全過而勾選。Linux 單一 xvfb display 已實測 headed popout；多螢幕 placement 由純函式對照測試覆蓋但沒有實體多螢幕驗收，Windows 與 WebView2 也未原生實測，既有 MinGW blocker 不變。原 17 項行為 oracles 與 production vertical slices分開記錄，不宣稱 41 actions 各自都另跑過一次 production Chromium。下一個未勾選項目為 P8.3。
