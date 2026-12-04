P5 已完成；目前進行 P6 providers。
P6.1 的 PowerShell/POSIX generic shims、active-profile command builder、正式 AgentApi shell launch、launcher-dir IPC 與 renderer shell dispatch 已接通；Rust workspace/Clippy、指定 renderer contracts、fake CLI/HTTP/PTY 驗證綠。
完整 `npm run verify` 仍有 7 個原 TS Windows 路徑 fixture 失敗，未記為通過；未執行 live models 或 Windows pwsh runtime。
下一步續做 P6.1：launcher PATH/native CLI installation composition、session/worktree launch consumers、雙層 env-wall 收斂，再進 P6.2/P6.3；尚不可取代 Electron。
Do（完成此切片時）：逐暫存檔案 `git diff --cached` 審查後 commit；PROGRESS 本輪 append 已完成，commit 後核對 log/status，下次接續上述 P6.1 邊界。
