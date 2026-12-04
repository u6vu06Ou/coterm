# 從 Electron Coterm 換到 Rust Coterm

這是給正式版使用者的一次性搬入說明；Beta、測試資料夾不會自動搬入。

## 切換前
1. 先完全關閉舊的 Electron Coterm，再啟動 Rust Coterm。請不要同時開著兩個版本。
2. 舊資料仍在 `%APPDATA%\Coterm`。若提示連接埠 43127 被占用，請關閉舊程式後重開 Rust。

## 第一次啟動會做什麼
- Rust 會把「複本」放到 `%APPDATA%\Coterm`，不會修改、搬移或清理舊資料。
- 對話、專案、設定及尚未寫回主資料庫的內容都會複製；注意力收件匣、面板版面、工作階段快照、縮放與玻璃效果設定也會保留。
- 舊的 Agent API 金鑰不帶過來，Rust 會產生自己的金鑰。日誌、快取、鎖定檔、工作階段索引與啟動腳本也不複製（索引可重建、腳本會重產生）。
- 完成後會留下 `%APPDATA%\Coterm\imported-from-electron.json`，記錄來源、時間、檔案清單與資料筆數。
- Linux 舊位置是 `~/.config/Coterm`；macOS 是 `~/Library/Application Support/Coterm`，同樣只複製。

## 如何確認
- 啟動後看看原有專案、對話與設定是否還在，再打開上面的 marker 檔查看筆數。
- 若複製失敗，Rust 會顯示一行警告並以空資料啟動；不完整複本會清掉，舊資料不會受影響。
- 特例：若 `%APPDATA%\Coterm` 本來就有舊 Electron 資料庫，Rust 可直接讀取並升級它，不會再從 `Coterm` 搬入。

## 想回到 Electron
- 關閉 Rust，再啟動 Electron 即可；它仍使用原本未改動的資料。
- 切換後在 Rust 新增的內容只留在 Rust，不會自動寫回 Electron。兩邊之後會各自累積，請選一邊繼續使用。

## 想重新搬入
- 最安全做法：關閉 Rust，把 `%APPDATA%\Coterm` 整個資料夾改名為 `Coterm.before-retry`，再啟動 Rust。
- 程式會建立新的 `Coterm` 並重新複製。確認沒問題前保留備份；不要刪改 `Coterm`。
- 只刪 marker 不會覆蓋現有 Rust 資料庫。若堅持只重做一次初始搬入，請關閉 Rust，把 marker、`ai-terminal.sqlite`（含 `-wal`、`-shm`）及已複製的 JSON 檔一起改名，再啟動；有疑問就用整個資料夾改名的方法。

## 暫時不自動搬入
- 在啟動程式的同一個終端機設定 `COTERM_SKIP_LEGACY_IMPORT=1`，再啟動正式版，就會直接從空資料開始。
- Windows PowerShell 可用 `$env:COTERM_SKIP_LEGACY_IMPORT="1"`；這只影響目前這個終端機啟動的程式。
