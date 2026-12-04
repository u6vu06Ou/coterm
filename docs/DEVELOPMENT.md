# Coterm 開發方法論

> 衝突時以現行 Rust/Tauri 程式碼、固定 DTO 與測試為準。正式架構見 `docs/ARCHITECTURE.md`。

## 1. 變更的生命週期

規格 → 計畫 → 實作 → 驗證。

- **規格（spec）**：新功能先寫設計稿，鎖定的決策與未定選項分開寫清楚。
- **計畫**：拆成可執行 task，每個 task 附可重複的驗證命令。
- **實作**：bug 走 `docs/BUGFIX-PLAYBOOK.md`；功能依計畫逐項完成。修改函式、class、
  Tauri command 或 Web route 前，先以 code graph 或 grep 查 callers/callees 與 blast radius。
- **驗證**：見下節。非平凡新邏輯至少補一個會在回歸時失敗的測試；修改 desktop command 或
  Web route 時，除 Rust unit/integration tests 外，補對應 Tauri/xvfb 或 HTTP acceptance。
- **安全邊界**：redaction、child environment、path policy、IPC allowlist、approval/secret
  boundary 不可為了方便測試而放寬。

## 2. 開發與建置

常用命令：

| 命令 | 用途 |
|---|---|
| `npm run dev` | 啟動正式 Tauri/Rust backend 與 Vite renderer；不會啟動 Electron。 |
| `npm run renderer:dev` | 只啟動 renderer Vite server（`127.0.0.1:18000`），供 Tauri dev 使用。 |
| `npm run tauri:build:linux` | 建 Linux `.deb` 與 AppImage，並產生 renderer/sidecar bundles。 |
| `cargo test --workspace --all-features` | 執行完整 Rust 測試。 |
| `bash scripts/check-rust-cutover.sh` | 檢查 npm/Tauri 已切換、legacy fixtures 清單與單一 SQLite owner。 |
| `npm run typecheck` | 檢查現行 renderer/shared 與保留的 TypeScript parity fixtures。 |
| `npm run lint` | ESLint。 |
| `npm run security:scan` | Secret scan。 |

`src/main/`、`src/preload/` 不可新增 Electron 執行入口；除既有 plain-Node sidecar inputs 外僅作
parity fixtures。逐檔邊界見 `docs/rust-port/PARITY-FIXTURES.txt` 與
`docs/rust-port/CUTOVER.md`。測試需寫 SQLite 時務必使用
temporary database；不可開啟開發中的正式帳本或同時啟動舊 Electron backend。

## 3. 驗證論

| 層 | 命令 | 何時必跑 |
|---|---|---|
| L1 靜態與核心 | `npm run verify`、相關 `cargo test -p <crate>` | 每個 task 完成時；Rust 變更至少執行 owning crate tests 與 Clippy。 |
| L2 桌面功能 | `npm run dev` 手動重現；可自動化者用 `npm run test:tauri:e2e` | 每個 UI、window lifecycle、PTY 或 desktop command 行為變更。 |
| L3 跨端 | desktop + authenticated Web/WS（+mobile 若相關） | 動到 dock、RPC、Agent API、sync 或 event routing。 |
| L4 打包 | `npm run tauri:build:linux`、`bash scripts/verify-linux-bundles.sh`、`xvfb-run -a bash scripts/smoke-linux-package.sh` | Linux release 前。Windows release 需在原生 Windows runner 建置並冒煙。 |
| Cutover | `bash scripts/check-rust-cutover.sh` | 修改 package scripts、Tauri resources、composition root 或 parity fixtures 時。 |

驗證鐵律：完成前記錄實際命令與 pass/fail 結果，不用「應該會過」；ignored/opt-in、TS oracle、
Linux VM 未能執行的 Windows 行為必須分開列出。偶發失敗要記錄，不可只貼最後一次成功便宣稱
已修正。port/mining/private-data restrictions 與 no-push 紀律依當時 task brief 執行。

開發與 CI 使用 Node.js 24.x；`.node-version` 與 `package.json.engines.node` 是 runtime 契約。
Rust workspace 使用 `Cargo.lock`；sidecar bundle 由固定 build scripts 產生，不可手改 generated
bundle。App 內 agent 不重啟或重裝 Coterm；build/e2e 由外部工作者在隔離 userData 執行。

## 4. Commit / 分支紀律

- 不 commit/push，除非維護者或目前 task 明確要求；不得 force 或改寫歷史。
- commit 前執行相關測試、typecheck、changed-files lint、`git diff --check`；Rust 另跑 rustfmt
  與相關 Clippy。選用 gate 未跑要明示。
- 不改寫他人的工作樹，不以 `git clean`/`reset --hard`/`checkout --` 清除未追蹤交付物。
- 報表與 commit 只記載已驗證事實，不把 Windows source audit 當成原生實測。

## 5. 相關文件索引

- 正式架構：`docs/ARCHITECTURE.md`
- Cutover 與 parity fixtures：`docs/rust-port/CUTOVER.md`
- Bug 修復：`docs/BUGFIX-PLAYBOOK.md`
- UI total-test：`docs/TESTING.md`
- Agent API：`docs/AGENT-API.md`
- Release：`docs/RELEASE.md`
