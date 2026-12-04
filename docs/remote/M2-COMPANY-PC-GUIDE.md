# 遠端 Windows 工作電腦（M2）：透過反向 SSH 通道連線

> 推薦直接使用正式版 Coterm 內建的「分享這台電腦」：兩邊同一份安裝、不用另行部署 headless。見 [遠端 Windows 工作電腦快速設定](COMPANY-PC-SETUP.md)。以下保留獨立 headless 進階流程。

## 0. 先知道
- 這份設定**完全不需要管理員**：不裝 OpenSSH Server、不動服務、不改防火牆，全程用自己的 Windows 帳戶完成。
- 架構一句話：遠端工作電腦「往外連」到中繼主機（反向通道）→ 中繼主機 ← 另一台 Coterm，遠端工作電腦不需要被人從外面連進來。
- 底下指令都在 PowerShell 執行；先到專案資料夾設好捷徑變數：

```powershell
cd C:\path\to\coterm            # 換成你放專案的資料夾
$w = ".\scripts\remote\coterm-headless.ps1"
```

## 1. 遠端工作電腦：一次性設定
1. 確認連到你的中繼主機（SSH 別名例如 `my-server`）不用輸密碼：`ssh my-server true`。會停下來要密碼就先修好金鑰設定，否則反向通道不會通。
2. 取得程式（擇一）：跑 `powershell -NoProfile -ExecutionPolicy Bypass -File $w build`（需要 Rust 開發工具）；或將預先編譯好的 `coterm-headless.exe` 與 `coterm-headlessw.exe` 複製到專案的 `target\release\`。
3. 啟動並打開反向通道（它在背景待命、沒有視窗），完成訊息會寫 `Reverse tunnel target: 127.0.0.1:18421 on my-server`，並印出 **8 字配對碼**：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File $w start -ReverseSsh my-server -ReversePort 18421
```

4. 讓它登入就自動啟動（一樣不用管理員）：`powershell -NoProfile -ExecutionPolicy Bypass -File $w install-autostart`。
5. 配對碼只能用一次、2 分鐘內有效；過期就在遠端工作電腦再跑 `pair`（`powershell -NoProfile -ExecutionPolicy Bypass -File $w pair`）。

## 2. 主控端 Coterm：加入遠端工作電腦
1. 開 Coterm → 左側「工作機」→ 標題旁的「＋」。
2. 填：名稱（例如「工作電腦」）；SSH 主機別名 = 主控端連到同一台中繼主機的別名（例如 `my-server`）；連接埠 = `18421`（與 `-ReversePort` 一致）；配對碼 = 第 1 節要來的那組 → 按「配對並新增」。
3. 看到「已連線」就成功；點機器列上的終端機按鈕（開啟遠端終端機）即可開遠端工作電腦的終端機。
4. 連接埠需在 `18000–18999` 之間（預設 `18421`）；`18420` 保留給預設 headless daemon，8787、4003、7681、8799、8800 不可用。

## 3. 顯示「離線」時怎麼辦（照順序檢查）
1. 遠端工作電腦在睡眠或已登出？反向通道只在你登入時存在，先確認該電腦開機且已登入。
2. 在遠端工作電腦跑 `powershell -NoProfile -ExecutionPolicy Bypass -File $w status`：看反向通道（SSH）有沒有在跑、最後錯誤寫什麼；顯示沒在跑就先 `start`。
3. 在遠端工作電腦再跑一次 `ssh my-server true`：會要密碼就是金鑰問題，先修好。
4. 兩邊埠一致嗎？遠端工作電腦的 `-ReversePort` 與主控端「連接埠」要相同（例如 `18421`）。
5. 配對碼過期或打錯？回遠端工作電腦 `pair` 要新碼再填（錯太多次會鎖 5 分鐘，等一下再試）。
6. 都不行就看遠端工作電腦日誌：`powershell -NoProfile -ExecutionPolicy Bypass -File $w logs`。

## 4. 停用
1. 遠端工作電腦取消自動啟動：`powershell -NoProfile -ExecutionPolicy Bypass -File $w uninstall-autostart`。
2. 停止程式與通道：`powershell -NoProfile -ExecutionPolicy Bypass -File $w stop`。
3. 主控端 Coterm：點該工作機列右邊的「移除工作機」→ 確認。
