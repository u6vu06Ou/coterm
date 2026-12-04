# 遠端工作機 M1：把遠端主機的終端機開進 Coterm

名詞先懂：這個功能讓你在本機 Coterm 裡開「遠端主機（例如 Linux 伺服器）上的終端機」。遠端主機上要跑一個叫 `coterm-headless` 的小程式，Coterm 會自己透過你本機的 SSH 設定連過去，全程使用你的 SSH 金鑰，不儲存任何密碼。

## 1. 在遠端主機上啟動
1. 連進遠端主機，到專案資料夾，執行：

```sh
scripts/remote/coterm-headless.sh start
```

第一次會先編譯、稍等一下；之後它會留在背景，登出遠端主機也不會停（用 nohup 啟動，不需要 sudo 或 systemd；想更保險可以放進 tmux）。

2. 啟動訊息會印出 **8 字元配對碼**：只能用一次、2 分鐘內有效。錯過或過期，就在遠端主機上再要一組：

```sh
scripts/remote/coterm-headless.sh pair     # 再拿一組新的配對碼
scripts/remote/coterm-headless.sh status   # 查在不在跑
scripts/remote/coterm-headless.sh stop     # 停止（會關掉所有遠端終端機）
scripts/remote/coterm-headless.sh logs     # 看日誌（第 3 節會用到）
```

3. 程式只聽遠端主機本機的 127.0.0.1，預設埠 18420；從外面一定走 SSH 通道，這是安全設計。

## 2. 在 Coterm 加入遠端主機
1. 開 Coterm，點左側「工作機」→ 標題旁的「＋」（新增工作機）。
2. 填入：名稱（例如「My Server」）、SSH 主機別名（填你 `~/.ssh/config` 裡的 Host 名，例如 `my-server`）、8 字元配對碼（大寫字母與數字，不含 0、O、1、I；去遠端主機跑 `pair` 拿最新那組），再按「配對並新增」。
3. 看到「已連線」就成功了。點該機器列上的終端機按鈕（開啟遠端終端機）即可開遠端終端機；要開多個就多按幾次。遠端主機重開機後 `start` 要再跑一次，已配對過的機器不用重新加入。

## 3. 顯示「離線」時怎麼辦（照順序檢查）
1. 遠端主機上的程式還在嗎？進遠端主機跑 `status`；沒在跑就 `start`（配對會記住，不用重新加入）。
2. 本機能不輸密碼就 SSH 到遠端主機嗎？在終端機跑 `ssh my-server true`：若它會停下來要密碼或 passphrase（金鑰有 passphrase 時，要先用 `ssh-agent` 記住），Coterm 的通道會失敗，先修好 `~/.ssh/config` 的金鑰登入。
3. 連接埠改過嗎？預設 18420；若遠端主機用 `COTERM_HEADLESS_PORT` 換過埠，加入工作機時要在「連接埠」填一樣的值。
4. 配對碼過期（2 分鐘）或打錯？錯 5 次會鎖 5 分鐘：等一下再去遠端主機跑 `pair` 拿新碼。
5. 滑鼠移到狀態燈上，看到 `pairing revoked — re-add the machine`（配對已被撤銷）：這台已失效，按它的「移除工作機」，再照第 1、2 節重新配對一次。
6. 都不行，就看遠端主機上的日誌：`scripts/remote/coterm-headless.sh logs`，檢查錯誤訊息。

## 4. 移除／撤銷
點機器列右邊的「移除工作機」→ 確認視窗按「撤銷配對並移除」：Coterm 會撤銷配對並忘掉這台；遠端主機上已開的終端機仍會留著，需要時自己在遠端主機上 `stop`。
