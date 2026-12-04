# Contributing to Coterm

感謝你考慮貢獻 Coterm！本檔說明如何設定開發環境、提交 PR、回報 bug。

## 開發環境

### 前置需求

- Node.js 24.x（以 `.node-version` 為準）與 npm。
- Stable Rust toolchain（workspace lockfile 與 Cargo config 以 repo 為準）。
- Tauri 2 平台依賴：Ubuntu 24.04 需要 GTK/WebKitGTK development libraries；Windows 需要 WebView2
  與 Rust MSVC build tools。CI 安裝清單見 `.github/workflows/rust-port.yml`。
- Windows 預設 pwsh 7，回退 Windows PowerShell 5.1／cmd；Linux 使用使用者 login shell。
- 你要使用的 provider CLI（`claude`、`codex` 等）；正式帳號憑證不得放進 repo 或測試 fixtures。

### 安裝與啟動

1. Clone 本倉庫並安裝上述 Rust/Tauri prerequisites。
2. `npm ci`（不再執行 Electron Builder postinstall）。
3. `npm run dev` 啟動 Tauri/Rust backend 與 Vite renderer。
4. 若只改 UI，可由 Tauri dev 自動啟動 `npm run renderer:dev`；不要另開 Electron main/preload。

`src/main`、`src/preload` 主要是 parity fixtures；`browser/**` 與 `voice/live/**` 是 Rust 管理的
plain-Node sidecar inputs。邊界見 `docs/rust-port/CUTOVER.md`。

## 驗證

開發過程的驗證層詳見 `docs/DEVELOPMENT.md`、`docs/TESTING.md`。常用命令：

| 命令 | 用途 |
|------|------|
| `npm run verify` | ESLint、typecheck、unit/integration/contract、coverage 與 secret scan |
| `cargo test --workspace --all-features --locked` | 完整 Rust tests；opt-in ignored要另行揭露 |
| `bash scripts/check-rust-cutover.sh` | 防止 Electron runtime 回退與第二帳本 owner |
| `xvfb-run -a npm run test:tauri:e2e` | Linux 真實 Tauri desktop/SQLite/PTY acceptance |
| `npm run test:packaged` | Linux Tauri build + packaged desktop/Web/PTY smoke |
| `npm run security:scan` | Secret scan（release 前必跑） |

## Release 標準

完整定義見 `docs/RELEASE.md`：

1. `npm run release:check` 每一項皆為 PASS、exit 0（clean tree、verify、secret、renderer freshness、
   icons、dependency pins）。
2. Linux/Windows指定native gates全過；Windows行為不可由Linux VM source audit冒充。
3. `.deb`/AppImage或NSIS由目標平台建置，完成安裝後冒煙與對應人工證據；未跑live provider、
   microphone或Windows項目就如實標BLOCKED。

版號採 semver，唯一版本來源是 `package.json.version`，並同步Cargo/Tauri metadata。公開tag格式
`v<package-version>`；產物版本與通道（stable/beta）必須一致。

## PR 要求

提交 PR 前請確認：

- `npm run typecheck` 零錯，changed-files ESLint 0 error，完整指定tests全過。
- 修改Rust時執行rustfmt、相關crate tests與Clippy `-D warnings`。
- 修改Tauri commands/Web routes/window lifecycle時，補真實router/HTTP或Tauri acceptance。
- 不修改安全邊界來遷就測試；renderer沒有arbitrary invoke/process/filesystem能力，sidecar沒有
  general eval或正式SQLite owner。
- 不新增Electron dev/build/test入口，不恢復舊Playwright launcher，不建立第二個帳本寫入者。
- 未執行的Windows原生、live provider、音訊設備或opt-in gates在PR中明示。

### Commit 訊息風格

沿用現行風格：`fix(scope): 一句話` / `feat: ...`，中英文皆可。不得未經授权push、force或改寫歷史。

## Bug 回報

```
### 標題
一句話描述問題

### 重現步驟
1.
2.
3.

### 預期行為
（應該發生什麼）

### 實際行為
（實際發生了什麼，包含命令輸出或錯誤碼）

### 平台
- OS：（例如 Windows 11 23H2 / Ubuntu 24.04）
- Coterm 版本：（見 Settings 或 package.json）
- Shell：（pwsh 7 / PowerShell 5.1 / cmd / bash / zsh）
- 取得方式：（NSIS / deb / AppImage / dev / Web）

### 版本
- Node.js：
- Rust：
- WebView2 或 WebKitGTK：（適用時）

### 附件
- 截圖、log 路徑（<userData>/logs/coterm.log）或最小重現專案
```

回報前移除token、私人路徑、對話內容與其他secrets；不要把正式帳本或credentials放上Issue。
