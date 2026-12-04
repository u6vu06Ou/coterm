# Rust/Tauri 行為差異與相容性邊界

本文件只列刻意、可長期維護的差異，以及必須與差異分開理解的限制；它不是測試通過紀錄。
實際 P8.7 驗證命令、結果與未驗證環境見 `PROGRESS.md`。Windows 工具鏈等阻塞仍見 `BLOCKED.md`。

## 刻意的使用者可見差異

### PTY recovery scrollback

- 舊 Electron/TS 保留 **2,000,000 個 UTF-16 code units**。
- Rust 保留 **250,000 個 Unicode scalar values**，截斷不可切開 UTF-8 字元。
- 這是 brief 指定的縮量，只限 raw PTY recovery ring；不是 SQLite event 上限，也不是 Agent API
  scrollback read budget。實作：`rust/crates/coterm-terminal/src/scrollback.rs`。

### Linux 預設 shell

- Linux 的預設 `bash` profile 依序解析 `$SHELL`、passwd login shell、PATH `bash`、`/bin/bash`。
  因此預設 pane 可以實際啟動 zsh、fish 或 pwsh，而不是永遠啟動 bash。
- bash/zsh/fish/一般 login shell 使用 `-l -i`；pwsh 使用 `-Login -Interactive`。這取代舊非 Windows
  TS 只傳 profile 名稱與 `-l` 的行為。
- Windows 的 pwsh 7 → Windows PowerShell 5.1 → cmd 與 ConPTY 政策不變。實作：
  `rust/crates/coterm-terminal/src/shell.rs`。

### Windows NSIS 檔名

- Stable：`Coterm_<version>_x64-setup.exe`；Beta：`Coterm Beta_<version>_x64-setup.exe`。
  採 Tauri 原生命名，不沿用 Electron Builder 的 `Coterm-<version>-Setup.exe`。
- Stable/Beta identifier、userData、帳本與預設 Web port 仍隔離；仍為 current-user 安裝。
- 不使用 uninstall hook 或資料刪除邏輯，保留 channel app data 的政策不變；這不是另一項差異。
  Native Windows 安裝／解除安裝仍須原生驗收。發行契約見 `docs/RELEASE.md`。

### Browser artifact path 與 MCP owner

- Rust 對明確指定的 Markdown/JSON 輸出增加 canonical、symlink 與 trusted-root containment；
  可用根為 userData 與 host runtime 明確批准的 temp/project workspace，不再接受任意輸出路徑。
- `browser-index.sqlite` v1 相容，但 owner 移到 Rust；sidecar 必須經 typed host callbacks 使用它。
- 會建立第二個 index owner 的 standalone `browser:mcp` launcher 不再提供。MCP 一律連到正在運行的
  Coterm authenticated `/api/v1/agent/mcp`。邊界見 `CUTOVER.md`。

### Native process diagnostics

- 診斷 JSON 仍為 `{ rss, heapUsed, heapTotal, external }`，但 `rss` 是原生 Rust process RSS。
- `heapUsed`、`heapTotal`、`external` 是 V8 專用數字，原生程序固定回 **0**；不得解讀成「Node
  heap 為空」或拿這三個數字比較 Electron 用量。實作：`rust/crates/coterm-core/src/logger.rs`。

### 支援平台範圍

- 正式目標是 Linux（Ubuntu 24.04 驗證主線）與 Windows；macOS 未列入支援，也不以 source compile
  暗示可用。平台矩陣見 `docs/PLATFORM-SUPPORT.md`。

### Interactive PTY 子程序環境與 Windows 環境快照

- **沿用 TS 原版的環境政策**：interactive PTY 先取得 Coterm 啟動時的 process environment，移除
  credential-shaped 名稱（例如 `GITHUB_TOKEN`、`GH_TOKEN`、`ANTHROPIC_AUTH_TOKEN`、
  `OPENAI_API_KEY`），其他變數全部保留，再加 `TERM`、`COLORTERM`、`PYTHONUTF8`、明確的
  agent/mail identity env。舊版依據是 `src/main/terminal/pty-manager.ts:426-447`（node-pty 只使用
  傳入的 env）與 `src/main/security/environment.ts:1-18`；Rust 使用相同 regex。
- 因此 `HTTP_PROXY`、`HTTPS_PROXY`、`NO_PROXY`、`ALL_PROXY` 及對應小寫變數都會進入一般 shell；
  proxy URL 即使含 `scheme://user:pass@` userinfo，也和舊版一樣原樣傳給 child。日誌、錯誤與
  trace sink 仍須 redaction，包含整段 URL userinfo，不得把「傳給本機 child」誤當成可寫入日誌。
  Provider/agent 子程序與 browser/voice sidecar 的 inherited base 也使用同一 sanitizer；明確指定給
  某個 agent 的 `agentEnv` 則和 TS 一樣是最後層，不是把 parent token 轉交給所有 shell。
- **Windows 不重建 registry-fresh 環境**：portable-pty 的 `CommandBuilder` 原本會從 registry 建立
  base env；Coterm 先 `env_clear()`，再套用上述 process snapshot。因此在 Coterm 啟動後才改到 registry
  的 proxy、PATH 或其他變數，要重新啟動 Coterm 才會成為新 PTY 的 inherited env。這與舊 node-pty
  使用既有 `process.env` 相同。
- `persist_agent_launcher_dir` 在**寫入固定 agent launcher 時**會重讀 `HKCU\Environment` 的使用者
  `Path`（`agent_shims.rs` 的 `parse_windows_user_path`），只為合併並保存給未來外部 Windows shell；
  它不是一般環境 refresh。目前 PTY 仍以啟動時 inherited PATH 加 launcher dir，沒有重讀 user/system
  PATH、proxy 或其他 registry 值。
- 要在 Coterm terminal 使用 `gh`，可直接在該 shell 執行 `gh auth login`，由 gh 自己保存到
  keyring/config；也可把 token 設定放進 shell profile，讓 shell 自行載入。不需要、也不應為了 gh
  而取消整個 Coterm process 的 credential-shaped env 過濾。

## 保留的契約與部署必要條件

- SQLite 沿用 TS v1–v18 migrations、同一份資料與單一 canonical writer；React/Vite/xterm renderer、
  typed error、固定 RPC/REST/event envelopes 仍是相容性目標。
- 原生附件選擇保留「插入真實路徑、不讀取、不複製檔案」行為。Tauri 沒有 Electron 的同步
  `webUtils.getPathForFile`，所以固定 `workspace:pick-files` 由原生子對話框回傳使用者剛選取的多個
  路徑；取消回空陣列。它不開放 renderer 自訂搜尋路徑、不進 Web RPC，瀏覽器仍只可上傳支援的圖片。
- Playwright、官方 Claude Agent SDK、LiveKit/audio 使用 Rust 監督的限縮 Node sidecar。NDJSON 有
  version/bounds/typed callbacks；不可把 SDK 雙向審批靜默降成單向 CLI，也不讓 raw audio 或 secret
  進 transport。Browser/voice 缺件、crash、timeout 必須 typed failure 或 live→chunked，不得拖垮 PTY。
- **Node 24 仍是系統必要條件**，不是隨套件附上的 runtime。選用功能未啟用或不可用時，核心桌面、
  SQLite、一般 Claude/Codex subprocess 與 PTY 不得依賴 sidecar 才能啟動。
- 沒有新增自訂 URL scheme/deep-link API。Tauri renderer asset protocol、single-instance 與
  `--summarize-all` 不等同新的公開 deep-link surface。

## 驗證限制不是刻意差異

- Windows WebView2、ConPTY、pwsh、IME、通知、NSIS 與 Stable/Beta side-by-side 安裝，需要原生
  Windows runner 或實機證據；此 Linux VM 的 MinGW 限制見 `BLOCKED.md`。
- 未連線的 live model、外部 STT/TTS、LiveKit room、VPN 或服務，以及未使用的麥克風、喇叭與
  Chromium，只能記為未驗收環境，不可包裝成通過或行為改變。
- Opt-in/ignored tests 必須連同理由揭露。一般 unit/integration/contract、coverage、Rust workspace
  或 xvfb smoke 的結果，不能替代上述平台、外部服務與硬體驗收。
