# Coterm Rust Port — Blocked

若遇到需要人工安裝系統套件、提供授權或補充外部服務的問題，在此新增日期、影響項目、已嘗試方法與需要的具體協助；解除後保留紀錄並標記完成。

## 2026-11-19 — Windows 本機交叉編譯缺少 MinGW C 編譯器（待處理）

- 影響：無法在此 Ubuntu VM 完成 `cargo check --target x86_64-pc-windows-gnu -p coterm-storage --tests`；這不影響 Linux 實測或已完成項目的指定驗證。Windows 行為仍需在具備工具鏈的環境或日後 CI 驗證。
- 已嘗試：成功安裝 `x86_64-pc-windows-gnu` Rust target；cargo 在編譯 bundled SQLite 時停止，明確回報找不到 `x86_64-w64-mingw32-gcc`。依規定未使用 sudo、未安裝系統套件，也未重複嘗試相同失敗路徑。
- 需要協助：在允許安裝系統套件的環境提供 MinGW-w64 C 編譯器（Ubuntu 通常為 `gcc-mingw-w64-x86-64`），或稍後於 GitHub Actions Windows runner 執行完整測試與 Tauri build。
- P4.7 再確認（同日）：文件記載的 `~/.local/opt/mingw-bin` directory 不存在，PATH 補入後 `cargo check -p coterm-tauri --target x86_64-pc-windows-gnu` 仍在 ring cc 找不到同一 compiler，未能進入 Coterm Rust source。故此批新 WebView2 ProcessFailed adapter 只能經 API audit，不能宣稱 Windows compile/pass；需要恢復工具鏈或 native Windows gate 再驗。
- P6.10 再確認（2026-11-21）：`CARGO_INCREMENTAL=0 cargo check --workspace --target x86_64-pc-windows-gnu` 同樣在 `ring v0.17.14` build script 因找不到 `x86_64-w64-mingw32-gcc` 停止，尚未編譯本輪 host/provider source；native Windows／MinGW build 與 subprocess smoke 仍待工具鏈或 Windows runner。

## 2026-11-19 — P3.6 Windows TLS/SQLite 交叉編譯需要原生 C 工具鏈（待處理）

- 影響：新增 `reqwest`/`rustls` 的 `ring` 與 context title 使用的 bundled SQLite 都需要目標平台的 C/archiver 工具；因此本 VM 無法完成本項 `coterm-terminal` 的 Windows GNU/MSVC tests compile-check。Linux 指定測試、Clippy、完整 workspace 與原 TS 對照均通過，這不是將 Windows 實機行為標成已驗證。
- 已嘗試：`cargo check -p coterm-terminal --target x86_64-pc-windows-gnu --tests` 明確失敗於 `x86_64-w64-mingw32-gcc: No such file or directory`；`--target x86_64-pc-windows-msvc` 另行嘗試，明確失敗於 `lib.exe: No such file or directory`。未安裝系統套件、未用 sudo，也未把兩次失敗記成 pass。
- 需要協助：在原生 Windows / GitHub Actions Windows runner 執行上述 commands 和 P3.7+/release smoke，或同時提供 MinGW-w64 與 MSVC Build Tools；這也涵蓋上一節既有 storage 工具鏈限制。

## 2026-11-19 — P4.2 Windows Tauri resource compiler 尚未提供（待處理）

- 影響：`coterm-core` 新事件匯流排本身可完成 Windows GNU compile-check，但完整 `coterm-tauri` shell 尚不能在此 VM 交叉檢查；Linux 指定測試、真實 Tauri MockRuntime IPC/event 測試與完整 workspace 測試均已通過，這不代表 Windows 原生桌面行為已實測。
- 已嘗試：`cargo check -p coterm-core -p coterm-tauri --target x86_64-pc-windows-gnu` 在 `coterm-tauri` build script 停止，明確回報找不到 `x86_64-w64-mingw32-windres`。此次未使用 sudo、未安裝系統套件，也不重複嘗試相同失敗路徑。
- 需要協助：MinGW-w64 工具鏈除既有 C 編譯器外，還需提供 resource compiler（Ubuntu 通常由 `binutils-mingw-w64-x86-64` 提供 `windres`），或於原生 Windows / GitHub Actions Windows runner 驗證 Tauri build。

## 2026-11-19 — P4.5 brief 指定的本機檢查工具不在目前分支（待提供）

- 影響：`node scripts/git-hooks.js`、`node scripts/check-drift.mjs`、`node scripts/commit-scope-guard.mjs scope=rust-port` 和 `node scripts/list-allowed-paths.mjs | node scripts/check-private-paths.mjs` 無法執行。實際逐一嘗試均以 `MODULE_NOT_FOUND` / exit 1 結束；allowed-path pipeline 的兩個 entry point 都缺少。這些命令不能記成 pass，也沒有新建替代腳本來冒充原 hook/scope/path gate。
- 已嘗試：逐一執行 brief 原命令，並以 `rg --files` 搜尋上述 scripts；本 `rust-port` 分支沒有這些檔案。正常 `cargo` 測試/Clippy/rustfmt、`npx --no-install tsc --noEmit`、lint/security、原 TS 指定對照與實際 Tauri launcher smoke 是獨立的本項驗證，不用來宣稱缺失工具已通過。
- 需要協助：確認這些工具是否由另一個 branch/template 提供，或提供正確的既有檢查入口；不要由本工作項自行猜造同名 gate。此紀錄不取代既有 Windows 工具鏈阻塞。

## 2026-11-21 — 本機 Node 依賴工具鏈異常，附加 JS gates 無法執行（已解除）

- 影響：`npm run lint` 在載入專案檔案前以 `TypeError: cli.execute is not a function` 停止；`npm run security:scan` 在 `tsx` 匯入 `esbuild.transformSync` 時停止；原 TS integration runner 只印命令、沒有測試摘要，因此未將其視為有效通過證據。這不影響 P5.4 指定 Rust 測試、完整 Rust workspace、Clippy 或 `npm run typecheck` 的通過結果。
- 已嘗試：先從 Git 復原本輪開始時被清空的 `package.json`／lockfiles／`tsconfig.json`，再執行一次 `npm install`；安裝於 `electron-builder install-app-deps` 以 `debug_1.default is not a function` 失敗。之後 lint 與 secret scan 仍是相同錯誤，未在第三方工具上繼續重試或修改其原始碼。
- 需要協助：提供乾淨且與專案相符的 Node／npm 依賴環境，或於可用 runner 重裝依賴並執行 JS gates。本輪不宣稱 lint、secret scan 或原 TS suite 已通過。
- P5.6 再確認（同日，artifact preview host 完成後）：本次指定 `npm run test:contract` 和三個 web integration tests 指令都是 exit 0，但仍只印 runner 啟動命令，沒有測試數量或 pass/fail summary。這維持同一阻塞的已知症狀，不能當成 suite 有效的通過證據；原生 Rust/server/desktop e2e 已獨立全過，P5.6 checkbox 等待有效 TS 驗證結果。
- 解除（同日）：確認 `node_modules/vitest/vitest.mjs`、`vite/dist/node/index.js`、`esbuild/lib/main.js` 等入口為 0 bytes；在 repo 內隔離目錄以 lockfile 執行 `npm ci --ignore-scripts`，再覆蓋還原 generated dependencies，未修改 dependency manifests。指定 contract 現實際通過 35 項，指定 integration 通過 45 項；完整 `npm run lint`、`npm run typecheck` 與 `npm run security:scan` 均 exit 0。首次有效 integration 的三個 `/tmp` redaction 失敗已保留於 PROGRESS，最終由 runner 將 Linux fixture 的 `TMPDIR` 放到 repo/home 下的 `target/vitest-integration-tmp` 解決，未改原測試、安全性程式或 assertions。新 npm install 回報 dependency audit 有 39 個既有依賴漏洞，本輪不擅自執行破壞性 `audit fix`，留後續依賴維護評估。
