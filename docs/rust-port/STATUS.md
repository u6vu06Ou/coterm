# Current Status

## 已完成
- U1：terminal 與 reading view 複製文字已清除多餘空白與換行。
- U2：一般 PTY 畫面有右緣對話捲軸、逐回合圓點、預覽與點擊跳轉。
- U3：閱讀檢視的 inline code 與 code block 都有一鍵複製按鈕，成功後短暫顯示已複製。
- 複製內容不含 Markdown 標記，保留程式碼縮排，並清掉行尾空白與多餘外層換行。
- 補上正式 `terminal:transcript:get` 接線；閱讀器現在能取得既有原生對話紀錄，不再回指令尚未提供。
- 沒有新增 API、第二套資料帳本，或恢復 Electron 主程式。

## 驗證結果
- U3 單元測試：3 項通過、0 失敗；閱讀器相關測試共 10 檔、95 項全過。
- 原生 transcript command 測試 1/1；terminal bridge 回歸 29/29 全過。
- 真實 Linux Tauri 驗收通過：實際點擊兩種複製按鈕，檢查文字、成功狀態與狀態復原。
- 完整 unit 最後重跑：2114 通過、2 個既有略過。
- TypeScript、ESLint、Clippy、rustfmt、UI action、script syntax 與 diff check 全過。

## 驗證過程提醒
- 前兩次桌面驗收失敗，明確找出 transcript command 尚未接線；修正後才通過。
- 額外完整 unit 曾重現一次既有 handoff `diffStat` 間歇失敗；隔離與後續完整重跑全過，未宣稱已修復該 flake。
- 這是 Linux 自動化驗證；Windows 共用相同 UI，但沒有 Windows 原生剪貼簿實機驗收。

## 其他已完成項目
- P0–P8.7 已完成；P8.8/DONE 等待 U4、U5 與最終總驗收。
- Windows MinGW 仍是原外部限制，沒有新增阻塞。

## 建議下一輪
- 做 **U4 PTY 每個 message/turn block 整段複製**。
- 先在 PLAN 寫清 turn 邊界、alternate-screen、soft-wrap 與按鈕定位的取捨，再實作。
