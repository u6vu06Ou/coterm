# Coterm Rust Port — Main Process Inventory

盤點基準：2026-11-19，`rust-port` branch 的 `5e250ad`（Coterm 1.5.80）。正確性以 source 為準；此檔記錄現況與移植落點，不代表 Rust 功能已實作。

共盤點 `src/main/` 133 個與 `src/preload/` 1 個 TypeScript 檔案。主要 UI contract 另定義於 `src/shared/ipc.ts` 與 renderer 的 `global.d.ts`。原始盤點時桌面為 Electron main + context-isolated preload；**P8.6 起正式桌面已切換為 Tauri 2/Rust main、既有 React renderer 與同型別 `window.aiTerminal` facade**。本檔的 Electron source/callers 是歷史對照，browser/live 子樹另作 Rust-managed plain-Node sidecar inputs；實際保留清單與 cutover 規則見 `docs/rust-port/CUTOVER.md`。

## Rust workspace target map

| Rust target | 接管的 TypeScript 邊界 |
|---|---|
| `rust/crates/coterm-contracts` | `src/shared/ipc.ts` 的 DTO、command/event names、JSON/error envelope；不複製業務邏輯。 |
| `rust/crates/coterm-security` | `main/security` redaction、child env、paths、git execution boundary。 |
| `rust/crates/coterm-storage` | `main/storage` SQLite/migrations/repository/search/housekeeping。 |
| `rust/crates/coterm-terminal` | `main/terminal` PTY、VT/detection、transcripts、metrics 與 terminal utilities。 |
| `rust/crates/coterm-providers` | `main/providers` profiles、Claude/Codex subprocesses、council、agent setup。 |
| `rust/crates/coterm-core` | `main/core` operations、runs、approvals、handoffs、workspaces、sessions、agent orchestration。 |
| `rust/crates/coterm-web` | `main/web` HTTP/RPC/REST/WS/auth，以及 `main/mcp`。 |
| `src-tauri`（package `coterm-tauri`） | `main/index.ts` bootstrap/lifecycle、`main/ipc`、`main/notify`、native dialogs/shell/reveal、desktop events。 |
| `rust/crates/coterm-browser` + optional Node sidecar | `main/browser` 控制面與資料；Playwright runtime 留在 feature-gated sidecar。 |
| `rust/crates/coterm-voice` + optional Node sidecar | `main/voice`、`main/voice-worker` 控制面與 HTTP/STT/TTS；LiveKit/audio engine 留在 feature-gated sidecar。 |

Sidecar 決策只適用真正依賴 Node native/SDK 的 browser automation 與 live voice。Claude/Codex 優先由 Rust 直接 spawn CLI/app-server；若 Agent SDK 證實不可取代，另行記錄最小 sidecar protocol。Optional sidecar 缺席時回傳明確 unavailable，不影響核心 desktop/terminal。

## Electron bootstrap and process boundary

- `src/main/index.ts` — `bootstrap()` 依序建立 logger → database → repository → approvals → provider adapters → handoffs → runs → council → terminals → summarizer → operations → IPC → AgentApi token → web server；也擁有 BrowserWindow、單一實例/protocol、quit/dispose、uncaught error logging 與環境啟動設定。Rust 對應 `src-tauri` composition root，接線順序與 shutdown flush 必須保留。
- `src/main/ipc/register-ipc.ts` — 153 個 request/response `ipcMain.handle`、1 個 restore/relaunch one-way listener、13 個 main→renderer广播 channels；所有桌面 operations delegation、native dialogs、diagnostics 以及 terminal output persistence batching。對應 Tauri allowlisted commands + global events + `coterm-core`/`coterm-storage`。
- `src/preload/index.ts` — 以 `contextBridge.exposeInMainWorld("aiTerminal", api)` 僅暴露 typed API，無 Node integration；替換為使用 Tauri `invoke`/`listen` 的同型別 TypeScript adapter。
- `src/shared/ipc.ts` — `IPC` channel constants、`AiTerminalApi`、payload/event DTO 與 voice error marker；它是 renderer contract 的 source of truth，不是可刪除的 Electron implementation detail。

## Desktop `AiTerminalApi` / IPC surface

除特別註明外，以下格式為 `preload method → wire channel`，transport 是 zero/one-argument `ipcRenderer.invoke` → `ipcMain.handle`。Wire names 可封裝在 adapter 內，但 public method、payload、return/error semantics 不可變。

### Application, settings, diagnostics, backup

來源：`src/preload/index.ts:106-123`、`src/shared/ipc.ts:168-175,326-328`、`src/main/ipc/register-ipc.ts:110-203`。

- `recordUiAction → ui-action:record`；`reportRendererError → app:report-renderer-error`
- `quitApp → app:quit`；`bootstrap → app:bootstrap`
- `getSettings → settings:get`；`setSettings → settings:set`
- `diagnostics → app:diagnostics`；`exportDiagnostics → app:diagnostics:export`
- `createBackup → backup:create`；`restoreBackup → backup:restore`
- Restore 成功另有 fire-and-forget `backup:restore:relaunch` send/listener。主程序直接處理 native save/open dialogs、provider diagnostics、dispose/relaunch；settings/bootstrap/UI audit/renderer errors 委派 `AppOperations`。

### Workspace and global search

來源：`src/preload/index.ts:124-135`、`src/main/ipc/register-ipc.ts:204-233`、`src/main/core/app-operations.ts:351-555`。

- `pickWorkspace → workspace:pick`
- `listWorkspace → workspace:list`；`searchWorkspaceEntries → workspace:search`
- `renameWorkspaceEntry → workspace:rename`
- `createWorkspaceFile → workspace:create-file`；`createWorkspaceDirectory → workspace:create-directory`
- `deleteWorkspaceEntry → workspace:delete`；`duplicateWorkspaceEntry → workspace:duplicate`
- `revealWorkspaceEntry → workspace:reveal`；`openWorkspaceEntryExternal → workspace:open-external`
- `search → search:global`；`sessionIndexStatus → session-index:status`

`pickWorkspace` 是 native directory picker + canonical path approval；project creation 會消費 one-time approval。其他操作走 workspace operations/search、session index 與 repository。

### Attachments and artifacts

- `saveAttachment → attachment:save`；`saveUpload → upload:save`
- `listAttachments → attachments:list`；`deleteAttachment → attachment:delete`
- `getPathForFile(file)` 是同步 Electron `webUtils.getPathForFile`，**不是 IPC**，Tauri 必須以 native drag/drop metadata 等同步機制保留 contract。
- `readArtifact → artifact:read`
- `readArtifactWorkbook → artifact:workbook-read`
- `readArtifactPresentation → artifact:presentation-read`
- `openBrowserArtifact → browser-artifact:open`
- `writeArtifact → artifact:write`；`revealArtifact → artifact:reveal`
- `openArtifactExternal → artifact:open-external`

Preload/main 會驗證 preview/workbook/presentation shape；reveal/open-external 受 path policy 限制，script/executable 只能 reveal、不可直接執行。

### Agent browser

以下都由 `AppOperations` 接到 browser action registry/runtime，唯 `issueBrowserSecret` 直接進 `BrowserSecretVault`，且刻意不進 web RPC whitelist：

- `createBrowserSession → browser:session:create`；`listBrowserSessions → browser:session:list`
- `closeBrowserSession → browser:session:close`
- `newBrowserPage → browser:page:new`；`listBrowserPages → browser:page:list`
- `closeBrowserPage → browser:page:close`；`selectBrowserPage → browser:page:select`
- `navigateBrowser → browser:navigate`；`browserBack → browser:back`
- `browserForward → browser:forward`；`browserReload → browser:reload`；`browserStop → browser:stop`
- `snapshotBrowser → browser:snapshot`
- `clickBrowser → browser:click`；`clickBrowserCoordinates → browser:click-coordinates`
- `fillBrowser → browser:fill`；`typeBrowser → browser:type`；`pressBrowser → browser:press`
- `extractBrowser → browser:extract`；`saveBrowserExtraction → browser:save-extraction`
- `searchBrowserIndex → browser:search-index`；`screenshotBrowser → browser:screenshot`
- `issueBrowserSecret → browser:secret:issue`（1–4096 chars、TTL 1–600 sec、default 60，raw secret 不回傳/不記錄）
- `openInAgentBrowser → browser:open-in-agent`（scalar input 包成 `{target}`）

`createBrowserSession(undefined)` normalized 為 `{}`；這些 scalar/optional adjustments 都要留在 TS adapter。

### Projects and conversations

- `createProject → projects:create`；`renameProject → projects:rename`
- `pinProject → projects:pin`；`reorderProjects → projects:reorder`
- `archiveProject → projects:archive`；`deleteProject → project:delete`
- `createConversation → conversations:create`
- `continueConversationWithProvider → conversations:continue`
- `renameConversation → conversations:rename`；`archiveConversation → conversations:archive`
- `deleteConversation → conversations:delete`；`listEvents → conversations:events`
- `listProjectSessions → projects:sessions`；`getConversationSession → conversations:session`
- `summarizeConversation → conversations:summarize`
- `setConversationClaudeModel → conversations:model`
- `listClaudeHistory → claude-history:list`；`readClaudeHistory → claude-history:read`
- `adoptClaudeHistory → claude-history:adopt`

### Providers, messages, approvals, council

- `sendMessage → message:send`；`cancelMessage → message:cancel`
- `runTerminalCommand → terminal:command`
- `resolveApproval → approval:resolve`；`resolveUserInput → user-input:resolve`
- `startCouncil → council:start`；`cancelCouncil → council:cancel`
- `refreshProviders → providers:refresh`（default 使用 TTL cache，`{force:true}` 強制 probe）

Delegate 至 `RunCoordinator`、`ApprovalBroker`、`CouncilScheduler`、`ConversationSummarizer`、`ClaudeHistory`、profiles/capability detection 與 repository。

### Terminal lifecycle, transcripts, handoff

- `createTerminal → terminal:create`；`writeTerminal → terminal:write`
- `resizeTerminal → terminal:resize`；`requestTerminalGeometry → terminal:request-geometry`
- `renameTerminal → terminal:rename`；`setTerminalLabel → terminal:set-label`
- `markTerminalAgent → terminal:mark-agent`
- `setTerminalNativeSessionId → terminal:set-native-session-id`
- `killTerminal → terminal:kill`；`listTerminals → terminal:list`
- `getPtyState → terminal:pty-state`
- `setTerminalKeepalive → terminal:keepalive:set`；`listTerminalKeepalives → terminal:keepalive:list`
- `exportTerminalHandoff → terminal:export-handoff`；`requestReadAloud → terminal:read-aloud`
- `getLastCommand → terminal:last-command`；`getAgentLauncherDir → agent:launcher-dir`
- `getTerminalDashboard → terminal:dashboard`；`refreshTerminal → terminal:refresh`
- `getTerminalWorkspace → terminal:workspace:get`；`saveTerminalWorkspace → terminal:workspace:save`
- `getTerminalTranscript → terminal:transcript:get`；`getTerminalSessionInfo → terminal:session-info:get`

這組橫跨 `PtyManager`、transcript service、dock、keepalive/handoff/read-aloud、agent shims 與 terminal mutation idempotency。

### Monitoring, attention, disk, worktrees, checkpoints

- `listAttention → attention:list`；`resolveAttention → attention:resolve`
- `getUsageSnapshot → usage:get`；`getSystemActivity → system-activity:get`
- `getAgentFileActivity → agent-file-activity:get`
- `getDiskOverview → disk-overview:get`；`getWorktreeRegistry → worktree-registry:get`
- `createWorktree → worktree:create`；`listWorktrees → worktree:list`；`getWorktree → worktree:get`
- `worktreeDiffSummary → worktree:diff-summary`；`mergeWorktree → worktree:merge`
- `abortWorktree → worktree:abort`；`cleanupWorktree → worktree:cleanup`
- `bindWorktreeSession → worktree:bind-session`；`resumeWorktree → worktree:resume`
- `listCheckpoints → checkpoint:list`；`getCheckpoint → checkpoint:get`
- `checkpointDiff → checkpoint:diff`；`checkpointRestorePreview → checkpoint:restore-preview`
- `restoreCheckpoint → checkpoint:restore`；`restoreCheckpointHunk → checkpoint:restore-hunk`
- `undoCheckpoint → checkpoint:undo`；`redoCheckpoint → checkpoint:redo`
- `createExplicitCheckpoint → checkpoint:create-explicit`

### Voice, AgentApi workflows and semantic state

- `transcribeVoice → voice:transcribe`；`warmVoice → voice:warmup`；`voiceDiag → voice:diag`
- `transcribeVoiceAgent → voice:agent-transcribe`
- `createAgentApiWorkflow → agentapi:create`；`getAgentApiWorkflow → agentapi:get`
- `resumeAgentApiWorkflow → agentapi:resume`；`pauseAgentApiWorkflow → agentapi:pause`
- `cancelAgentApiWorkflow → agentapi:cancel`
- `getAgentApiWorldSnapshot → agentapi:world-snapshot`
- `getAgentApiSemanticState → agentapi:semantic-state`
- `agentapiVoiceTurn → agentapi:voice-turn`；`interruptAgentApiVoice → agentapi:voice-interrupt`
- `liveVoiceSession → voice:live-session`

STT URL/model/key/language 只在 main settings。Desktop voice binary input 是 `ArrayBuffer`/`Uint8Array`；Tauri adapter 必須明確轉成支援的 bytes/base64 並在 Rust decode，public signature 不改。`VOICE_NO_SERVER` 仍是 rejection text marker。Workflow IDs 驗證 UUID；production 提供所有 conditional AgentApi handlers。

### Dock layout

- `getDockLayout → dock:get-layout`
- `openTile → dock:open-tile`；`closeTile → dock:close-tile`；`selectTile → dock:select-tile`
- `setDockLayout → dock:set-layout`；`setExclusive → dock:set-exclusive`；`reorderTile → dock:reorder-tile`

全部由 main-owned `DockLayoutManager`/`AppOperations` 處理。

## Main→renderer push events

`src/preload/index.ts:268-385` subscriptions 去掉 Electron event wrapper、只傳 payload，回傳 exact-listener unsubscribe；`src/main/ipc/register-ipc.ts:469-595` 向所有未 destroyed windows 廣播。

| Preload subscription | Channel | Payload/producer |
|---|---|---|
| `onEvent` | `stream:event` | `NormalizedEvent` from `AppEventBus("event")` / runs/council |
| `onTerminalData` | `terminal:data` | `{terminalId,data,replace?,force?,revision}` |
| `onTerminalExit` | `terminal:exit` | `{terminalId,exitCode}`（runtime 另有 projectId） |
| `onTerminalListChanged` | `terminal:list-changed` | `{projectId,projectIds?}` |
| `onTerminalGeometryChanged` | `terminal:geometry-changed` | `{terminalId,projectId,cols,rows}` |
| `onTerminalCommand` | `terminal:command-finished` | `{terminalId,projectId,result}` from OSC 633 |
| `onPtyStateChanged` | `terminal:pty-state-changed` | state/previousState/source |
| `onAttentionChanged` | `attention:changed` | `AttentionNotification` |
| `onUsageChanged` | `usage:changed` | `UsageSnapshot` |
| `onBrowserArtifactSaved` | `browser-artifact:saved` | `BrowserArtifactSaved` |
| `onAgentApiWorldChanged` | `agentapi:world-changed` | burst-coalesced world state array |
| `onDockLayout` | `dock:layout-changed` | `DockLayout` |
| `onProfilesChanged` | `profiles:changed` | `AgentOption[]` after active profiles change |

Terminal output forwarding同時寫 ledger：250ms idle 或累積 32,000 chars flush；exit 時 flush + closure，command completion 寫 redacted result。Tauri broadcasts 必須保持 all-window semantics。

## Non-IPC preload and adapter constraints

- `voiceTestHarness` boolean 由 `COTERM_E2E_VOICE_HARNESS=1` 控制；此模式才暴露同步 `getVoiceTestWrites()`，回傳 voice writes 的 copy，真實 write 仍執行。
- Startup 會在 renderer 初始化前，依 `--coterm-glass=1` / `--coterm-titlebar=1` 設 `document.documentElement.dataset.glass/titlebar="1"`。
- Desktop `isBrowser` 維持 `undefined`；目前**沒有 updater API、events 或 handlers**，不可假造一組 updater contract。
- Tauri `listen()` 是 async，但現有 unsubscribe 是同步：wrapper 必須立即回傳 idempotent cleanup，處理 late registration 且不丟失 registration 期間事件。
- invoke errors 必須 reject Promise，不可改成 resolve `{error}`；zero/one scalar args 由 adapter 包裝，不對 renderer 暴露 raw command shapes。
- 保留 native dialogs、one-time picker approval、path/open restrictions、artifact shape validation、browser secret limits、AgentApi conditional handlers、voice harness 與 startup dataset。
- Renderer 繼續無 Node/arbitrary file/arbitrary process 能力；Tauri capabilities 只允許必要 commands/events。

## Web server and RPC surface

`src/main/web/` 八個檔案全部對應 `coterm-web`；核心業務仍在此 crate 背後的 `coterm-core` services：

- `src/main/web/web-server.ts` — loopback-only HTTP/static renderer、global gates、`/api/rpc`、route order、security headers、shutdown。
- `src/main/web/routes.ts` — `bindWebOperations`、`rpcMethods`/`isRpcMethod` exact whitelist 與 operation adapters。
- `src/main/web/live-socket.ts` — authenticated `/live` upgrades、RPC、replay/live queue、push/coalescing/liveness。
- `src/main/web/agent-api.ts` — localhost bearer-token agent REST、wait/handoff/workflows/worktrees/investigation/browser/MCP、rate limits。
- `src/main/web/agent-mail.ts` — per-pane bearer-token mail HTTP route。
- `src/main/web/access-auth.ts` — Cloudflare Access RS256/JWKS 與 Tailscale Serve identity verification。
- `src/main/web/web-config.ts` — env/stored remote config 與 startup conditions。
- `src/main/web/artifact-preview-tokens.ts` — in-memory directory preview grants、TTL/eviction。

### HTTP route order and envelopes

Server 只綁 `127.0.0.1`，body cap 1,000,000 bytes；routes 依序如下（`web-server.ts:113-194,305-347`）：

| Method/path | Contract |
|---|---|
| `GET /health` | 唯一在 Host/auth/Origin 前的 unauthenticated `{status:"ok"}`。 |
| `ANY /api/v1/agent/*` | 在 remote Access 前交 agent API；自身有 enabled/Host/bearer/quota gates。 |
| `ANY /api/v1/mail/*` | Loopback + Host + per-pane bearer；不依賴 agentApi.enabled 或 remote Access。 |
| `GET /artifact-preview/<token>/<relative-path...>` | Loopback + unexpired directory grant，無 Access/Origin/Host gate。 |
| `GET /*` | Host + Access 後 serve renderer；`/`→`index.html`，越界回 404，保留 MIME/cache policy。 |
| `POST /api/rpc` | Host + Access + required Origin + body cap + exact whitelist。 |
| Upgrade `GET /live` | Authenticated WS；所有 upgrade auth failure 都是 HTTP 401。 |
| 其他 | Authenticated-path fallback `404 {ok:false,error:"Not found."}`。 |

RPC request 是 `{method:string,args:unknown[]}`；success `{ok:true,result}`，unknown/bad shape 400、unwired 404 `"Method unavailable."`、內部錯誤統一 500 `{ok:false,error:"Coterm request failed."}`。Mutations 120/min、`recordUiAction` 600/min，read/exempt list 必須逐項對齊。Normal routes 有 restrictive CSP/no-referrer/nosniff/frame DENY；artifact preview 使用 sandbox CSP 且省略 X-Frame-Options。

### Exact `rpcMethods` whitelist（137）

來源：`src/main/web/routes.ts:12-195`。Web-only methods（desktop preload 沒有）包括 `markTerminalAgentOwned`、`getAgentStateExplanation` 等；`issueBrowserSecret`、project deletion、terminal kill 等刻意不在此 whitelist。

```text
bootstrap
recordUiAction
reportRendererError
getSettings
setSettings
pickWorkspace
createProject
listWorkspace
searchWorkspaceEntries
renameWorkspaceEntry
createWorkspaceFile
createWorkspaceDirectory
deleteWorkspaceEntry
duplicateWorkspaceEntry
revealWorkspaceEntry
openWorkspaceEntryExternal
search
sessionIndexStatus
saveAttachment
saveUpload
listAttachments
deleteAttachment
readArtifact
readArtifactWorkbook
readArtifactPresentation
openBrowserArtifact
createBrowserSession
openInAgentBrowser
listBrowserSessions
closeBrowserSession
newBrowserPage
listBrowserPages
closeBrowserPage
selectBrowserPage
navigateBrowser
browserBack
browserForward
browserReload
browserStop
snapshotBrowser
clickBrowser
clickBrowserCoordinates
fillBrowser
typeBrowser
pressBrowser
extractBrowser
saveBrowserExtraction
searchBrowserIndex
screenshotBrowser
writeArtifact
renameProject
pinProject
archiveProject
createConversation
renameConversation
archiveConversation
deleteConversation
listEvents
listProjectSessions
getConversationSession
continueConversationWithProvider
summarizeConversation
setConversationClaudeModel
listClaudeHistory
readClaudeHistory
adoptClaudeHistory
sendMessage
cancelMessage
runTerminalCommand
resolveApproval
resolveUserInput
startCouncil
cancelCouncil
refreshProviders
createTerminal
writeTerminal
resizeTerminal
requestTerminalGeometry
renameTerminal
setTerminalLabel
markTerminalAgent
markTerminalAgentOwned
setTerminalNativeSessionId
getPtyState
setTerminalKeepalive
listTerminalKeepalives
getAgentStateExplanation
getLastCommand
getTerminalDashboard
killTerminal
listTerminals
getTerminalWorkspace
saveTerminalWorkspace
getTerminalTranscript
requestReadAloud
getDockLayout
openTile
closeTile
selectTile
setDockLayout
setExclusive
listAttention
resolveAttention
getUsageSnapshot
getSystemActivity
getAgentFileActivity
getDiskOverview
getWorktreeRegistry
getAgentLauncherDir
createAgentApiWorkflow
getAgentApiWorkflow
resumeAgentApiWorkflow
pauseAgentApiWorkflow
cancelAgentApiWorkflow
createWorktree
listWorktrees
getWorktree
worktreeDiffSummary
mergeWorktree
abortWorktree
cleanupWorktree
bindWorktreeSession
resumeWorktree
listCheckpoints
getCheckpoint
checkpointDiff
checkpointRestorePreview
restoreCheckpoint
undoCheckpoint
redoCheckpoint
createExplicitCheckpoint
getAgentApiWorldSnapshot
getAgentApiSemanticState
agentapiVoiceTurn
interruptAgentApiVoice
liveVoiceSession
transcribeVoiceAgent
```

Conditional bindings：workflow methods 需 orchestrator，world/semantic/voice 需 voice surface；semantic read 前 refresh 精確 terminal，voice STT secrets 只讀 main settings。Terminal exact-once write 以 terminal/data/source/shell-ready hash 去重；成功 UUID mutation IDs 保留 5 分鐘、最多 1,000，changed payload conflict，失敗不記錄。

## `/live` WebSocket contract

Handshake 要求 exact `/live`、accepted Host、nonempty Origin（explicit/self/Tailscale matching）、successful Access verification；client HTTP header 是 `cf-access-jwt-assertion`，Tailscale 另驗 identity headers。

Client 只接受：`{type:"rpc",id,method,args:[]}`；回應 `{type:"rpc",id,ok:true,result}` 或 generic `ok:false,error:"Coterm request failed."`。`undefined` result omitted，bad JSON/shape/unavailable/failure 同 generic error；WS RPC 不套用 HTTP mutation quota。

Server push envelope `{type,payload}` 的完整 classes：

- `event`、`terminalData`、`terminalExit`、`terminalListChanged`、`terminalCommand`、`ptyStateChanged`
- `browserArtifactSaved`、`profilesChanged`
- `dockLayout`（accessor subscription）、`attentionChanged`、`usageChanged`、`agentapiWorldChanged`
- Bus apply 有 `terminalGeometryChanged`，但 `/live` **刻意不轉發**。

Connect 時以 bootstrap→listEvents replay persisted events，再 flush replay 期間 buffered live events；有 nonempty dock layout 時只 replay docked projects，否則 all conversations。只 replay docked terminal scrollback，以 `replace:true` + saved revision/0，並送現有 dock、unresolved attention、usage、AgentApi world snapshot。

`ptyStateChanged` 每 terminal、`terminalListChanged` 每 project 以 24ms latest-wins coalesce。Incoming max 1,000,000 bytes（close 1009）；ping 30 sec/missed cycle terminate；outgoing `bufferedAmount > 16,000,000` close 1013 `"Client is too slow."`。Browser reconnect 1 sec 後 dispatch `coterm:rehydrate`。

## Agent REST API

`src/main/web/agent-api.ts:298-571` dispatch。除 `GET /api/v1/agent/health`（回 `{ok,enabled}`）外，先要求 enabled，再 exact loopback Host allowlist、timing-safe Bearer token、route validation/quota；Agent routes 不經 Origin/remote Access，但 listener loopback-only。

### Sessions/resources/terminal

| Method/path | Behavior |
|---|---|
| `GET /api/v1/agent/sessions` | Dock/live/dead terminals、slots、ownership、scrollbackModes。 |
| `GET /api/v1/agent/resources` | CPU/RAM/agent capacity。 |
| `GET /api/v1/agent/files?limit=100` | Agent file activity。 |
| `GET /api/v1/agent/disk-overview?projectId=...` | Per-project disk report。 |
| `POST /api/v1/agent/terminals` | Create tile，可選 agent profile launch/task/resume/label。 |
| `GET /api/v1/agent/session/:terminalId` | Bounded detail/last command/scrollback；alternate screen 給 bounded screenText。 |
| `GET /api/v1/agent/session/:terminalId/last-command` | Structured command or null。 |
| `GET /api/v1/agent/session/:terminalId/state-explain` | Metadata-only state explanation。 |
| `GET /api/v1/agent/session/:terminalId/wait` | Event-driven state/match/stale wait + cancellation。 |
| `POST /api/v1/agent/session/:terminalId/handoff-packet` | Privacy-safe handoff。 |
| `POST /api/v1/agent/session/:terminalId/input` | `{data,enter?,clientMutationId?}` PTY input。 |
| `POST /api/v1/agent/session/:terminalId/close` | Owned tile default；user tile 需 `allowUserTerminal:true`。 |

Wait 支援 `state`、timeout 1–300 sec default 60、`stopOn`、multiline `match` regex、`staleAfterSec` 1–300；結果 `matched|match|stale|interrupted|timeout|closed|shutdown`，每 session 4/global 32。Session view cap 64,000 chars。

### Workflows and worktrees

- `POST /api/v1/agent/workflow`；`GET /api/v1/agent/workflow/:workflowId`
- `POST /api/v1/agent/workflow/:workflowId/resume|pause|cancel`
- `GET /api/v1/agent/worktrees?projectId=...`；`POST /api/v1/agent/worktrees`
- `GET /api/v1/agent/worktrees/:worktreeId`；`GET /api/v1/agent/worktrees/:worktreeId/diff`
- `POST /api/v1/agent/worktrees/:worktreeId/merge`（`{confirm:true}`）
- `POST /api/v1/agent/worktrees/:worktreeId/abort|cleanup`
- `POST /api/v1/agent/worktrees/:worktreeId/resume`（需 `terminalId`）

### Investigation, browser, MCP

Token-gated GET investigation paths：

```text
/api/v1/agent/logger-health
/api/v1/agent/incidents?window=5m&maxChars=...
/api/v1/agent/state
/api/v1/agent/logs?level=&category=&since=&q=&limit=&maxChars=
/api/v1/agent/logs/file?lines=&maxChars=
/api/v1/agent/diagnostics
/api/v1/agent/schema
/api/v1/agent/audit?since=&maxChars=
```

Logs 必須 redact；`maxChars` default 8,000/cap 64,000，`/logs` 掃最多 200 entries，file default 500/cap 2,000 lines，text/plain + `X-Truncated`。

Browser/MCP：

- `GET /api/v1/agent/browser/schema`；`GET /api/v1/agent/browser/sessions`
- `POST /api/v1/agent/browser/session|page|action`
- `POST /api/v1/agent/mcp` — stateless streamable HTTP JSON-RPC，單 object/no batches/no SSE；notification 202，non-POST 405 + Allow。
- Curated MCP terminal tools：`coterm_terminal_sessions`、`coterm_terminal_read`、`coterm_resources`；browser tool IDs/action registry 在 `src/main/mcp/mcp-server.ts` pin。

Terminal/workflow/worktree/handoff 與 browser/MCP mutations 分別使用 `terminal`/`browser` continuously-refilled buckets，default 30/min、settings 可調；成功回 RateLimit headers，429 回 `Retry-After` 與 structured `rate_limited` detail。

## Agent mail, auth, preview and web config

- `src/main/web/agent-mail.ts`：`POST /api/v1/mail/who` 與 `/send`（`{to,text}`）；per-pane `COTERM_MAIL_TOKEN` 不能呼叫 Agent API，Agent token 也不能送 mail。`Accept:text/plain` 回 CLI format；mail 在 Agent API disabled 時仍可運作。狀態碼 200/400/404/413/429、dedupe/queue/TTL/10min sender rate/pair loop guard 需與 `AgentMailbox` 對齊。
- `src/main/web/access-auth.ts`：Cloudflare RS256、issuer/audience、nonempty email、`/cdn-cgi/access/certs` JWKS cache 1h/cooldown 30s/fetch timeout 5s；Tailscale 要 loopback + `Tailscale-User-Login`，可 exact allowedLogin。
- `src/main/web/artifact-preview-tokens.ts`：UUID directory grant、non-sliding TTL 10min、32 grants oldest eviction；expired/unknown 404 `"Preview expired."`，path containment 與 double-decode 防護不因移植消失。
- `src/main/web/web-config.ts`：`COTERM_ACCESS_TEAM_DOMAIN`、`COTERM_ACCESS_AUD`、`COTERM_WEB_PORT`、`COTERM_ALLOWED_ORIGIN`、`COTERM_AUTH_MODE`、`COTERM_ALLOWED_LOGIN`、`COTERM_ALLOWED_HOSTS`；stored `remote-config.json` + env overlay。現行 default HTTP port 43127/range 20000–49151；Rust dev test servers 仍依 brief 只用 18000–18999。
- Startup 永遠啟動 HTTP server，即使沒有 remote config：此時 RPC/renderer/WS deny，但 loopback Agent API/mail 可用。Agent token from settings UUID，best-effort `<userData>/agent-api-token.txt`；shutdown 先終止 live sockets、workflows/wait coordination，再 HTTP close。

Web parity baselines：`tests/integration/web-server.test.ts`、`live-socket.test.ts`、`agent-api-{wait,scrollback-mode,handoff,workflow,resources}.test.ts`、`agentapi-exact-once.test.ts`，及 `tests/unit/{access-auth,web-config,agent-mail-route,agent-mailbox,artifact-preview-tokens,web-server-artifact-preview,mcp-http,web-routes-agentapi-semantic}.test.ts`。

## Core application services

所有 `src/main/core/` 檔案以 `coterm-core` 為主要目標；DB/search primitives 可分別重用 `coterm-storage`，native dialogs/shell/notifications 留在 `src-tauri`。Transport 邊界維持 `AppOperations` method names，但 Rust 內部應拆成小 services，而非複製一個巨型 struct。

### Facade, event spine, workspace and execution

| Source files | Responsibilities and Rust target |
|---|---|
| `src/main/core/app-operations.ts` | Desktop IPC、HTTP RPC、Agent API 共用 facade：bootstrap/settings/projects、attachments/artifacts、browser delegation、conversations/history、messages/approvals/council、PTY、handoff/read-aloud、dashboard/dock、worktrees/checkpoints、telemetry。Exact-once `writeTerminal` 是所有 web/voice relay 的前置契約。對應 operations services；parity tests `tests/integration/app-operations.test.ts`、`agentapi-exact-once.test.ts`。 |
| `src/main/core/event-bus.ts` | Typed in-memory event spine：ledger `event`、terminal data/exit/list/state、profiles、browser artifacts、cold start、monitors、layout。Rust typed enum + broadcast/watch channels；保留 replace/append、state source/provenance，IPC 與 WS fan-out 分開實作。 |
| `src/main/core/approval-broker.ts` | Approval/UserInput one-shot registry、timeouts、shutdown cancellation、terminal/browser/null context。Rust oneshot/state registry；缺 UI 不可 auto-approve，port `tests/unit/approval-broker.test.ts`。 |
| `src/main/core/dock-layout.ts` | 唯一 pane join/split、tiled/exclusive、desktop/remote geometry arbitration、layout persistence/subscriptions、exit reconciliation。Rust pure layout engine + persistence actor，所有 transports 共用同一 instance。 |
| `src/main/core/run-coordinator.ts` | Provider turns、native sessions/turn groups、checkpoint integration、terminal command runs、cancel/dispose；persist + emit normalized events。Rust orchestration over provider traits；對齊 `tests/integration/run-coordinator.test.ts`。 |
| `src/main/core/handoff-manager.ts` | 建立/格式化 redacted source summaries + live context 的 provider handoff packet。 |
| `src/main/core/terminal-handoff-service.ts` | Durable terminal handoff packet + local JSON artifact、target workspace mapping、bounded PTY export；保持 no-destination-write default、atomic write injection、stable IDs。 |
| `src/main/core/worktree-manager.ts` | Project/worktree Git single-writer queue、path allowlists、reconcile/cleanup/merge/abort、session binding/resume；same-project merges serialize 且有 job timeout。Rust native service + Git adapter，對齊 `tests/integration/worktree-manager.test.ts`。 |
| `src/main/core/checkpoint-manager.ts` | Content-addressed pre/working snapshots、file/hunk tracking、branched undo/redo、staged/index/untracked 與 destructive restore safeguards。Rust 實作須保 file modes/index/external-change conflict semantics；`tests/integration/checkpoint-manager.test.ts`。 |

### Identity, logging and workspace utilities

| Source files | Responsibilities and Rust target |
|---|---|
| `src/main/core/app-identity.ts` | Stable/Beta ID、userData/config path 與 ports；stable `io.coterm.app`/43127，Beta `.beta`/43128，prerelease→Beta，env override。必須在開 DB/listeners 前決定。 |
| `src/main/core/launch-mode.ts` | `--host`/`--summarize-all` 決定是否開 desktop。Pure Rust + `launch-mode.test.ts`。 |
| `src/main/core/ids.ts` | UUID/time helpers → Rust uuid/time facade。 |
| `src/main/core/logger.ts` | Synchronous JSON-lines file logger + console fallback、redaction、category thresholds、200-entry ring、rotation/degraded health、crash/process memory。Rust structured facade，logging failure 不阻止 boot。 |
| `src/main/core/workspace-defaults.ts` | Existing-directory default/fallback resolution。Pure Rust，對齊 `workspace-defaults.test.ts`。 |
| `src/main/core/workspace-operations.ts` | Lazy file list/create/rename/duplicate、Windows-safe names、path/collision safety；reveal/open/trash 為 OS adapter。 |
| `src/main/core/workspace-search.ts` | Cancellable、symlink-skipping、bounded filtered/scored filesystem search。Rust async worker + path containment。 |
| `src/main/core/office-preview.ts` | Bounded XLSX/CSV/TSV workbook 與 PPTX XML/text/image normalization，hard size/sheet/row/column/slide limits、不執行 macros。Rust parser 或明確 feature；`office-preview.test.ts`。 |

### History, summaries, search and restore

| Source files | Responsibilities and Rust target |
|---|---|
| `src/main/core/claude-history.ts` | 探索 `~/.claude/projects`、cache metadata、most-specific cwd match、過濾 pseudo-user、profile inference、history adopt。Direct Rust；保持 canonical paths、model/date/token extraction，對齊 `claude-history*.test.ts`。 |
| `src/main/core/conversation-summarizer.ts` | Manual/stale summarization、bounded head/tail transcript capture、map/reduce/final JSON validation；透過 provider adapter。 |
| `src/main/core/free-summary-pipeline.ts` | Free GLM→Qwen fallback、prompt/time/output limits 與 redaction。模型失敗不得破壞 canonical ledger。 |
| `src/main/core/session-index.ts` | Incremental disposable SQLite FTS5 trigram session index、file offsets/drift recovery、project reconcile、subagent usage rollup、retention/vacuum。Rust/rusqlite，與 `coterm-storage` 共用 DB helpers；port malformed multibyte/drift/FTS fallback tests。 |
| `src/main/core/session-restore.ts` | Atomic dock/session snapshot、schema validation、periodic/event save、restore-before-clients、native session binding reconstruction；不保存 plaintext tokens。Rust core + PTY adapter，對齊 `session-restore.test.ts`。 |
| `src/main/core/session-semantic-store.ts` | Cloned in-memory semantic reads/subscriptions、provenance arbitration、drop late generation after exit。Rust actor/store。 |

### AgentApi workflows, waits and semantic interaction

| Source files | Responsibilities and Rust target |
|---|---|
| `src/main/core/agentapi-orchestrator.ts` | Durable V2 workflow create/get/resume/cancel/recover/shutdown；isolated worktree、step idempotency、bounded Codex review/correction、optimistic revisions、needs-human outcomes；最多 3 review loops，timeout/block/mismatch 不可假裝完成。Native Rust。 |
| `src/main/core/agentapi-production-runtime.ts` | 將 workflow transitions 接 worktrees、terminal create/open/write、waits、atomic handoff ledger；read-only reviewer、subscribe-before-write running edge、Codex home migration、bounded git context。 |
| `src/main/core/session-wait-coordinator.ts` | Register-then-recheck waits for state/stop/timeout/stale/abort/exit/match，bounded cross-chunk regex、per-session/global limits。Rust event subscriptions + cancellation；對齊 `agent-api-wait.test.ts`、`session-wait-coordinator.test.ts`。 |
| `src/main/core/agentapi-state-service.ts` | Metadata-only world projection from PTY snapshots/attention/projects/dock、selection/running counts、FastIntent answers、coalesced subscriptions。不得暴露 raw PTY。Native `coterm-core/agentapi_state_service.rs`；Tauri/Web 共用 `AgentApiSessionWorldState`。 |
| `src/main/core/agentapi-semantic-projector.ts` | Provider events + transcript/screen fallback 產生 bounded task/turn/identity/pending summaries，generation guards 與 noise suppression。 |
| `src/main/core/agentapi-pending-interaction-store.ts` | Memory-only terminal-scoped pending prompts/options；choices 與 approvals 分離。Rust bounded registry。 |
| `src/main/core/agentapi-voice-orchestrator.ts` | Epoch/abandonment、fast metadata answers、pending contextual replies、exact-target relay/multi-target clarification、optional supervisor fallback。所有答案 redact/bound，ambiguous target 不 mutation；relay 走 exact-once write。Native `coterm-core/agentapi_voice_orchestrator.rs` 與既有 voice DTO 共用；現行 bootstrap **無 supervisor**，不可重新啟用隱性 paid/deep-model path。 |
| `src/main/core/agent-mailbox.ts` | Per-pane handles/plaintext random tokens、`COTERM_MAIL_*` spawn env、active registry、throttle/dedupe/queue 與 quiet Claude REPL delivery。Rust core registry + `coterm-web` HTTP。 |
| `src/main/core/attention-center.ts` | Canonical terminal signals journal 到 `attention-events.jsonl`、load compaction、deduped persistent attention。Rust journal/service；只根據 canonical event，不猜狀態。 |

## Bootstrap and shutdown details

`src/main/index.ts` 除前述順序外，還有以下不可漏掉的相容點：

- Channel identity 早於所有 services。Window creation 限制 media/clipboard permissions、navigation/external-open；GPU degraded logging、crash reload limits；close window 是 hide，PTY/remote runs 繼續。
- Worktrees/checkpoints/runs/operations 完成後，先 restore previous session，再開放 IPC/web clients。Restore 可能 spawn PTYs，因此 core/listeners 須已存在。
- Browser approval 使用 browser-context broker branch、synthetic conversation ID 與 metadata-only bus approval events，不寫 conversation ledger；與 terminal approval branch 不可混合。
- Provider/broker mappings、handoff/world/semantic/voice services都接同一 repository/terminal/dock authority，不能各 transport 自建狀態。
- Ordered shutdown 有 15 秒 deadline：先 session snapshot → 停 AgentApi waits/live voice → 關 IPC/WS → 停 PTYs/monitors/notifications/providers/browser/vault → DB idle close。Second-instance `--summarize-all` 也走 lifecycle queue。

## Browser modules and sidecar boundary

`src/main/browser/` 十個檔案的目標：

| Source files | Responsibilities and disposition |
|---|---|
| `src/main/browser/browser-action-registry.ts` | Transport-independent HTTP/MCP/IPC action definitions、schemas、IDs/risk/mutability、P0/P1 flags、timeouts、recursive batches/per-step budget、discovery schema。Rust validation/dispatch registry；HTTP/MCP IDs 不可 drift。 |
| `src/main/browser/browser-policy.ts` | URL schemes/credentials、DNS/private/CGNAT、host/port exceptions、profile IDs/risk classification。Pure Rust caller preflight；sidecar/browser-level request policy仍需存在，DNS preflight 不是完整防線。 |
| `src/main/browser/browser-approval-service.ts` | Fail-closed level 0/1/2/3 gate；level 3 initial human、per-session memory grant、session close revoke。Rust authority + ApprovalBroker browser context，sidecar只收到 decision。 |
| `src/main/browser/browser-secret-vault.ts` | `secret://` TTL handles、resolve/one-time consume；raw secret不走 HTTP/MCP/renderer。Rust process-memory vault + sidecar consumption capability，不序列化 plaintext。 |
| `src/main/browser/browser-runtime-manager.ts` | Playwright shared browsers/persistent contexts、leases、refs/snapshots、navigation/extraction/actions、dialogs/downloads/console/network、artifacts。保留 Node sidecar，以相同 action/result JSON + event callbacks；coterm-browser 管 transport/lifecycle/policy。 |
| `src/main/browser/browser-errors.ts` | Stable `BrowserServiceError` mapping，Rust typed errors/status mapping。 |
| `src/main/browser/browser-markdown.ts` | Bounded DOM→Markdown/HTML links extraction；Rust或 sidecar pure helper。 |
| `src/main/browser/window-placement.ts` | Multi-display popout geometry，pure Rust + Tauri placement adapter。 |
| `src/main/browser/browser-artifact-store.ts` | Contained browser-cache writes、SHA256 dedupe、screenshots、artifact reads。Native Rust path-safe store；screenshots 走 metadata event，不送巨大 data URLs。 |
| `src/main/browser/browser-index.ts` | Disposable SQLite FTS5 trigram page/link index、retention、corrupt recovery、related links。Native Rust/rusqlite；sidecar 經 RPC 使用。 |

Flow 一律 registry validation/flags/timeout → policy → risk approval → sidecar action → normalized result/artifact/error。Local HTML preview 限 approved project/temp/userData roots + 10-min loopback grant，不開放任意 loopback。Parity baselines 包含 `browser-runtime.test.ts`、`browser-b4.test.ts`、`browser-secret-ipc.test.ts`、browser approval tests 與 `tests/integration/browser-{live,b4-live}.test.ts`。

## Voice, live voice and VAD modules

### Base voice and persistent control plane

| Source files | Responsibilities and disposition |
|---|---|
| `src/main/voice/transcribe.ts` | OpenAI-compatible multipart STT、single normalized endpoint、language/prompt、bounded response/retries。Pure Rust HTTP client；`tests/contract/voice-transcribe.test.ts`。 |
| `src/main/voice/agent-transcribe.ts` | Strict bounded base64 audio/RPC envelope，desktop/web共用；delegate STT。 |
| `src/main/voice/warmup.ts` | Local-only STT keepalive 100ms silence、private/loopback guard、disposable；不可 ping hosted/paid endpoints。Rust task。 |
| `src/main/voice/read-aloud.ts` | Transcript/scrollback→script、local free-model proxy、fallback cleanup；將歷史視為 untrusted data。Feature-gated summary/source pipeline。 |
| `src/main/voice/read-aloud-tts.ts` | Edge TTS mp3 adapter；優先 pure Rust protocol，否則 optional adapter，不讓 failure 傷及 terminal。 |
| `src/main/voice/live/voice-stt-provider.ts` | Provider registry/availability-only fallback；不得因 failure 將 audio 偷偷送到另一 provider。Direct Rust。 |
| `src/main/voice/live/voice-context-builder.ts` | Bounded logical session context，direct Rust。 |
| `src/main/voice/live/voice-vocabulary.ts` | Fixed+extra vocabulary caps，direct Rust。 |
| `src/main/voice/live/voice-session-repository.ts` | SQLite logical sessions 與 final text turns only，**無 audio columns**；create/status/context/turns/bounded reads。Rust/rusqlite。 |
| `src/main/voice/live/persistent-voice-surface.ts` | Validated start/get/resume/speech-started/utterance/reply-finished/mute/unmute/reconnecting/reconnected/end control protocol；拒絕 audio-shaped fields。Rust Serde API；attach失敗回 chunked fallback diagnostics。 |
| `src/main/voice/live/persistent-voice-session-controller.ts` | Durable state machine + AgentApi adapter；mute/reconnect非terminal、end terminal、barge-in、cascade/Gemini commits、reply→listening。Direct Rust。 |
| `src/main/voice-worker/vad-endpoint.ts` | VAD timestamp-only re-export shim；實際 state machine 在 `src/shared/voice-vad.ts`，有 silence/min speech/max utterance clamps。Rust pure state machine + shared contract tests。 |

### Live voice process management and Node realtime sidecar

| Source files | Responsibilities and disposition |
|---|---|
| `src/main/voice/live/live-voice-duplex-service.ts` | Serialized attach、config checks、local credentials、artifact/server/worker/token lifecycle、transport live或degraded chunked、barge-in/cascade/Gemini/reconnect/stage diagnostics。Rust coordinator + Node worker；runtime crash不可殺 app/PTY。 |
| `src/main/voice/live/live-voice-runtime-manager.ts` | Managed-process stopped/starting/ready/degraded、health/start/stop/crash listeners。Rust process supervisor。 |
| `src/main/voice/live/livekit-server-process.ts` | 現行 pinned Windows livekit server loopback spawn/TCP health/kill escalation；Rust `cfg(windows)` supervisor；Linux feature需另行可測產物或保持 disabled。 |
| `src/main/voice/live/livekit-worker-process.ts` | Electron-as-Node fork、validated IPC、first-ready 20s timeout、graceful stop。改 Rust subprocess + versioned JSON-lines sidecar protocol。 |
| `src/main/voice/live/live-voice-worker-bridge.ts` | Validated speech/final text/model text/transport/stage/health events；拒絕 raw-media fields。Serde contract。 |
| `src/main/voice/live/livekit-worker-commands.ts` | `speak`、`stop-speaking`、`shutdown` commands，拒絕 raw-media fields。Serde contract。 |
| `src/main/voice/live/livekit-worker-env.ts` | Worker env injection/secrets，使用 shared child-env policy，不進 log。 |
| `src/main/voice/live/server-artifact.ts` | Pinned Windows server zip/exe SHA256 download + atomic placement；feature-gated artifact adapter，下載資料永遠當 untrusted。 |
| `src/main/voice/live/livekit-token.ts` | 600-second room/publish/subscribe JWT grants；Rust JWT或短期sidecar helper。 |
| `src/main/voice/live/worker/entry.ts` | 選 cascade/Gemini engine、validate commands、signal/disconnect shutdown、degraded startup。保留 Node sidecar entry。 |
| `src/main/voice/live/worker/duplex-engine.ts` | `@livekit/rtc-node` room agent、mic/VAD/STT、4-item TTS queue、PCM playback、barge-in/health。因 native FFI 保留 Node sidecar。 |
| `src/main/voice/live/worker/gemini-live-engine.ts` | LiveKit + Gemini bidirectional speech WS、VAD brackets、100ms PCM、24kHz output、transcript commit。Node sidecar/separate flag；raw audio只在 worker↔LiveKit/Gemini。 |
| `src/main/voice/live/worker/utterance-pipeline.ts` | RMS+VAD、pre-roll、utterance cap、stereo downmix、WAV encode、serial STT queue。可逐步移 Rust pure pipeline。 |
| `src/main/voice/live/worker/pcm-wav.ts` | PCM16/RIFF/downmix helpers → pure Rust utilities。 |
| `src/main/voice/live/worker/edge-tts.ts` | Edge TTS SSML/binary framing/cancellation → pure Rust或optional remote adapter。 |

Chunked dictation 只回 final text，不保存 raw audio。Persistent start failure 回 `transport=chunked` + null join + bounded reason；cascade utterance 走 repository→voice orchestrator→exact-once terminal relay→TTS→listening；barge-in 以 epoch 丟 stale answer；Gemini transcript 不額外跑 supervisor turn。

## Desktop notification policy

- `src/main/notify/agent-done-toast.ts` — pure decision/reducer + timer/subscription notifier；native adapter 對應 Tauri/OS notifications。只對 **user-initiated working→done** 生效，attention 不產生 toast；12s settle、10s cooldown、至少20s meaningful working、per-terminal 60s gap。Fire 時重讀 settings/ownership/focus/selection/last human submit，exit/list/state changes 取消或 reconcile。Notification 只含 title + fixed body，不含 PTY內容。完整移植 `agent-done-toast.test.ts`，不可恢復舊式 attention/subagent/restored toasts。

## Storage and migrations

全部 `src/main/storage/` 對應 `coterm-storage`（rusqlite + bundled SQLite/FTS5）。Blocking DB/filesystem operations 應在 dedicated thread/`spawn_blocking`，不得阻塞 tokio runtime。SQLite ledger 是唯一 authority；search indexes 是可重建 sidecars，不可換成改變 MATCH/rank/rowid/JSON semantics 的搜尋引擎。

| Source files | Current contract and Rust target |
|---|---|
| `src/main/storage/database.ts` | `ai-terminal.sqlite` open/create、WAL/foreign_keys/5s busy timeout、named-param filtering/coercion、serialized nested work、`closeWhenIdle` drain。Backup 用 `VACUUM INTO` + busy retry；restore 先 `<db>.restore` validate latest schema → `.before-restore` archive → swap + WAL/SHM/journal cleanup，failure 還原 snapshot。 |
| `src/main/storage/migrations.ts` | Ordered transactional migrations **v1–v18**，不可只仿照最終 schema。v1 projects/conversations/sessions/turns/events/attachments/handoffs/layout/council/settings；v2–v5 unique sequences/pane position/summaries/model；v6 retired profile rewrite；v7 primary provider/continuation；v8 panes/native metadata/terminal events；v9 **一次性既有資料 redaction**；v10 worktrees；v11 checkpoints/restore audit；v12 privacy-safe idempotent terminal handoffs；v13 AgentApi workflows/steps/revisions；v14 screen-snapshot handoff；v15 pruning flag；v16 voice sessions/turns（無 audio）；v17 project ordering/backfill；v18 `storage_counters` + terminal event row/byte triggers。Rust migration fixtures 必須從 v1與現行TS DB驗證。 |
| `src/main/storage/repository.ts` | Projects/worktrees/checkpoints、conversations/turns/council、events/summaries、retention、settings、attachments/handoffs、AgentApi workflows、terminal layout/panes、search/events。`appendEvent` sequence + parent timestamp same transaction；settings atomic read-merge-validate-write。Terminal persistence redacted/capped約24K chars；50K rows/50MiB retention、200-event summary window/20K summary cap/每256 appends check。Default shell為Windows pwsh、macOS zsh、Linux `$SHELL`或bash。 |
| `src/main/storage/search-index.ts` | 分離 `${db}.search-index.sqlite`，FTS5 `docs` + `idx_state` + `idx_meta`，v1。Source含 projects/summaries/events/terminal_events/handoffs/attachments、body cap 8,192 codepoints；corrupt/schema mismatch刪 sidecar重建。rowid+entity ID雙檢查，≥3 Unicode codepoints用 quoted AND trigram MATCH/rank，短詞 escaped LIKE。 |
| `src/main/storage/search-index-sync.ts` | Read-only ledger、small source full rebuild、large append source `(max_rowid,count)` signatures + rowid cursor；1,000 rows/batch、3ms yield，sidecar >2GiB drop/rebuild，incremental ghosts靠rebuild收斂。 |
| `src/main/storage/search-index-worker.ts` | Synchronous Node worker sync entry。Rust dedicated blocking thread取代，不需仿造worker protocol。 |
| `src/main/storage/search-index-worker-client.ts` | Request correlation/lifecycle/packaged entry resolution。Rust thread lifecycle/cancellation replacement，公開 generation/progress contract維持。 |
| `src/main/storage/housekeeping.ts` | Startup-only best-effort independent sweeps、depth 8與active DB/session/search sidecar tripwires；留2個legacy backups、清 `.restore`、7-day uploads（不動live-voice）、Codex homes retired/size/age policies（保config/auth/recent）、browser profile 50MiB/age/oldest-first。每個失敗隔離，unsafe recursive deletion視為release blocker。 |

Storage parity baselines 包括 `tests/integration/{repository,repository-search,storage-wal,ledger-scale}.test.ts`、`tests/contract/{repository-release-contract,settings-migration}.test.ts`、`tests/unit/{search-index-sidecar,search-generation,storage-housekeeping,security-and-schema}.test.ts`。Rust tests 須另外覆蓋 copied TS DB、all migration steps、transaction rollback/nested queue、backup failure recovery、Unicode codepoint/UTF-16/byte caps差異。

## Terminal and PTY

除 Windows-specific resolver/bootstrap外，全部 `src/main/terminal/` 對應 `coterm-terminal`。使用 `portable-pty` + 真正 VT engine（例如 alacritty_terminal 或 wezterm-term + vte）；regex-only parsing不能取代normal/alternate buffer、redraw/resize grid。

### Lifecycle, parser and state

| Source files | Current contract and Rust target |
|---|---|
| `src/main/terminal/pty-manager.ts` | Create/write/resize/rename/mark/kill/list/snapshot/dispose、native transcript rebinding、persistence/events。Output flush default16ms/65,536 chars，現行recovery約2M chars（**本port依brief改250K chars並測試差異**）。Human Enter ack與shell-ready queue distinct；queue timeout flush不丟字。`setPtyState`唯一writer，authority process/broker/provider > OSC > screen > activity；background-work可veto quiet，Jev非authority。Ingest依序更新ring/DEC/keepalive/VT/state/OSC/revision/event；exit前flush/cancel timers。OSC 633 E+C+D才有rich command result，bounded/redacted；fullscreen TUI暴露screen text。 |
| `src/main/terminal/osc-parser.ts` | Stateful OSC133/633 A–E/P、9/99/777，任意chunk boundary、BEL/ST、8KiB carry；notifications只有coarse metadata。 |
| `src/main/terminal/dec-modes.ts` | Cursor/wrap/mouse/bracketed-paste/alternate-buffer47/1047/1048/1049 modes parse+replay，處理split CSI。 |
| `src/main/terminal/shell-resolver.ts` | Non-Windows回bare names由PTY PATH resolve；Windows pwsh MSI/Store/PATH、powershell 5.1 distinct、ComSpec/WSL。Unix login zsh/bash arguments與Linux `$SHELL`/bash由manager/default shell policy協作。PowerShell OSC integration、cmd UTF-8設定留在`cfg(windows)`。 |

### Agent detection subsystem

| Source files | Current contract and Rust target |
|---|---|
| `src/main/terminal/agent-detection/types.ts` | Zod-style regions/patterns/gates/candidates/manifests與metadata-only explanations；Serde validators必須保留closed/limits semantics。 |
| `src/main/terminal/agent-detection/engine.ts` | 50ms coalescing、bounded screen cache、candidate dedupe/fallback/acks、untrack後無callbacks、最多12 tracked terminals。 |
| `src/main/terminal/agent-detection/rule-engine.ts` | Pure AND/OR/NOT gates、deterministic priority DESC/id ASC arbitration。 |
| `src/main/terminal/agent-detection/regions.ts` | Bottom/recent/title/prompt-box/rule-delimited regions；cap 4,096 chars/80 lines/16,384 context。 |
| `src/main/terminal/agent-detection/vt-snapshot.ts` | 現行xterm headless grid 200 scrollback lines，write後只取active normal/alternate buffer。Rust VT snapshot維持observable text semantics。 |
| `src/main/terminal/agent-detection/manifest-loader.ts` | `<userData>/agent-detection` JSON hot overrides：128KiB、64 rules、256-char regex、flags i/m/s/u、200ms debounce；invalid batch fail closed到previous/bundled。Reject backrefs/nested quantifiers/quantified groups；Rust regex仍需此compat validation。 |
| `src/main/terminal/agent-detection/background-work.ts` | Shared background team/agent evidence供detection與quiet timer使用；raw screen text不離開subsystem。 |
| `src/main/terminal/agent-detection/manifests/claude-code.ts` | Bundled v1.1.0 Claude approval/waiting/blocked/interrupted/background/running/done rules。 |
| `src/main/terminal/agent-detection/manifests/codex.ts` | Bundled v1.1.0 Codex rules；screen不推論fatal error。 |
| `src/main/terminal/agent-detection/index.ts` | Cohesive public façade；Rust維持單一入口，避免各處新增ad-hoc screen heuristics。 |

### Transcripts and session binding

| Source files | Current contract and Rust target |
|---|---|
| `src/main/terminal/claude-transcript-parser.ts` | Main-thread human/assistant text only；drop sidechains/metadata/tool/CLI pseudo-user。 |
| `src/main/terminal/codex-transcript-parser.ts` | `response_item/message`與`event_msg` user/agent variants、text blocks、排除ambient/system。 |
| `src/main/terminal/transcript-parser-registry.ts` | Incremental JSONL byte offsets + partial carry，truncate/mtime rollback rebuild；留200 messages，bad lines不記內容。 |
| `src/main/terminal/transcript-service.ts` | `~/.claude/projects`、`~/.codex/sessions` defaults、conservative binding、adjacent Codex dedupe、forgetBinding。 |
| `src/main/terminal/session-file-resolver.ts` | Native ID或cwd/start association；排除別的panes、ambiguous=unresolved、5s successor slack/loop protection，Codex metadata cap1MiB。不可「pick newest」暴露別pane資料。 |
| `src/main/terminal/claude-live-session.ts` | `~/.claude/sessions/<pid>.json` ground truth，只走PTY shell descendant processes；Unix `ps -eo pid=,ppid=`、Windows CIM留cfg；filename/payload PID一致。 |
| `src/main/terminal/claude-session-summary.ts` | `ai-title`→`custom-title`→away summary→genuine user prompt；UTF-8-safe incremental scanner、1MiB partial cap、serialized updates。 |
| `src/main/terminal/claude-keepalive.ts` | Paid official/team targets、55/25min intervals、60/30min TTL、8h max；只有clean prompt/live cache才送固定`/btw`，保pending-edit/human activity rules與latest usage。 |

### Context, usage, activity and optional egress

| Source files | Current contract and Rust target |
|---|---|
| `src/main/terminal/context-meter.ts` | 10s polling、64KiB tails、exact native binding；Claude token categories、Codex cache no-double-count、learned context tiers、per-profile Codex homes/title SQLite read-only、prompt echo rejection。 |
| `src/main/terminal/usage-monitor.ts` | 10s local polling Claude cache/credentials/Codex rollouts；stale Claude可OAuth usage refresh但不寫CLI cache，Codex weekly=10080、tail256KiB。 |
| `src/main/terminal/activity-monitor.ts` | 最多16 roots recursive watch，忽略`.git`/`node_modules`、保home/drive root；2s batch、20K pending、512 stats、5K tracked/500 results。Rust notify watcher。 |
| `src/main/terminal/worktree-registry.ts` | Read-only `git worktree list --porcelain` + throttled status；baseline/new/removed/dirty，只有physical absence算removed，永不delete/prune。 |
| `src/main/terminal/disk-overview.ts` | On-demand voltdir scanner、60s cache/16 roots；`voltdir overview ... --top 20 --timeout-sec25`、30s proc timeout、exit2=partial valid JSON。 |
| `src/main/terminal/handoff-exporter.ts` | Official profiles only；binding known用exact transcript，newest-file fallback需標approximate，否則sanitized scrollback。User click明確同意local proxy cloud relay、model fallback/120s timeout/caps/output20 files/clipboard success only，移植不可隱性擴大egress。 |
| `src/main/terminal/jev-verifier.ts` | Optional AI Gateway second opinion：4s timeout、0.8 confidence、15 lines/1200 chars、cache/breaker；先redact再truncate，failure落回heuristics，非canonical authority。 |

Terminal parity baselines 來自 `pty-manager*.test.ts`、`osc-parser`、`dec-modes`、`shell-resolver`、`default-shell`、`agent-detection`、`pty-manager-agent-detection`、Claude/Codex transcript/live/summary、context/usage/activity/worktree/disk/keepalive/JEV/handoff tests與`tests/integration/pty-manager.test.ts`。每個text cap需確認TS UTF-16 code units、search codepoints或filesystem bytes，不可一律當Rust bytes。

## Providers and agent launchers

全部 `src/main/providers/` 對應 `coterm-providers`，以 `ProviderAdapter` trait + stable serde contracts接到core；subprocess用argv/tokio Command，非shell interpolation。

| Source files | Current contract and Rust target |
|---|---|
| `src/main/providers/types.ts` | `ProviderRunContext`/`ProviderRunResult`、event sink/dispose；stable error codes `auth_expired`、`rate_limited`、`quota_exceeded`、`network`、`not_installed`、`protocol`、`cancelled`、`unknown` + retryable。 |
| `src/main/providers/profiles-config.ts` | Built-in official/local/team profiles、custom merge/hot overlays、userData `profiles.json` secrets。Env precedence：explicit profile env（含undefined removal）> profile baseUrl/token > global proxy/token。 |
| `src/main/providers/executables.ts` | Non-Windows bare `claude`/`codex`/`gemini`；Windows npm Claude與arch-specific Codex vendored binary → `.exe` fallback。 |
| `src/main/providers/capability-detector.ts` | CLI versions/auth + `/v1/models` catalog/one-token pings、45/90/120/20s timeouts、concurrency3/max6 focus-first pings、distinct offline/quota/retired/unconfirmed；cache只用noncrypto token digest。 |
| `src/main/providers/claude-adapter.ts` | Nonofficial直接spawn CLI：stream-json/verbose/session/model flags、stdin prompt、sanitized env + explicit overrides、no shell、normalized tools/subagent/file/final/usage/session、bounded stderr + safe errors。Official + ApprovalBroker目前用Claude Agent SDK `canUseTool`；Rust需證明CLI equivalence，否則以最小Node sidecar單獨驗收此流程。 |
| `src/main/providers/codex-app-server.ts` | `codex app-server --listen stdio://` newline JSON-RPC、official `-c` config、loopback/read-only/never-approval/noninteractive denial、60s requests、crash reject pending。Thread/turn/resume/interrupt、usage/plans/tools/files/images/compaction/approval/input、attachments roots、50-line stderr ring。 |
| `src/main/providers/council-scheduler.ts` | 3 concurrent local Claude advisories，至少2成功才anonymous peer review；180s calls、exclude self、validate labels/scores、average/chair/synthesis；每步persist，completed/degraded/cancelled/failed。Rust JoinSet/FuturesUnordered + cancellation + same repository。Embedded answers是untrusted data。 |
| `src/main/providers/agent-launch.ts` | Allowlisted launch/resume command construction，不重放persisted arbitrary shell；PowerShell env walls/literal Set-Location/Get-Command/quote escapes、local proxy watchdog、interactive harness safety flags。Linux需獨立測試bash argv/quoting，不可把PowerShell字串送bash。 |
| `src/main/providers/agent-shims.ts` | API launch allowlist、generated BOM PS1 launchers/private Codex config/Codex Team defaults、cot/cot.cmd/cot.ps1 authenticated mail CLI。Windows HKCU PATH query/add/prune僅cfg(windows)；POSIX早退PATH mutation。保留user file merge與byte-pinned scripts。 |
| `src/main/providers/codex-team-setup.ts` | Managed `~/.codex/codex-team.config.toml` substitutions/validation/backup；不動main Codex config/auth。Native `coterm-providers/codex_team_setup.rs`；template-render 後驗證 TOML，unmanaged file 先 backup。 |
| `src/main/providers/coterm-at-setup.ts` | Native `coterm-providers/coterm_at_setup.rs` 只更新stamped managed Coterm AT skill；保user copies，paired Codex AGENTS markers不匹配則拒絕。 |

Provider parity baselines 包含 profiles/config wiring、agent/cot shims、Codex Team/Coterm AT setup、Claude args/events/errors、capability、Codex app-server 與 `tests/integration/council-scheduler.test.ts`。官方Claude SDK approvals與Windows launchers/registry需個別實機或明確platform測試，不可只做mock後標全平台通過。

## Security boundaries

- `src/main/security/environment.ts` — 過濾inherited credential-shaped vars，保`*_COUNT/PATH/DIR/SALT/ALIAS/URL`等references；sanitization後才加allowlisted profile env。對應`coterm-security`，被PTY/providers/worker sidecars共用。
- `src/main/security/redaction.ts` — Bearer/API/provider tokens、generic/camelCase auth assignment、PowerShell/uppercase env assignments、home/user paths、recursive JSON strings、URL query/fragment、`safeErrorMessage`與fail-closed `[REDACT-FAILED]`。Logs/DB/JEV/exporter/API egress前都要用，不把raw malformed transcripts寫log。
- `src/main/security/path-policy.ts` — 只expand `~`與`~[/\]`（不expand`~user`）；existing paths canonicalize component containment，nonexisting lexical + nearest-existing ancestor realpath。`assertExistingPath`無containment，只供local reveal/open，永不供web file reads。測junction/symlink/drive/case/separators/link roots與Unix non-UTF8 paths。
- `src/main/security/git-helper.ts` — Git argv only、explicit cwd、shell=false、bounded stdin/timeout；default30s、1MiB stdout tail、64KiB stderr、256KiB stdin，structured exit/status/truncated/errors；保`git diff --no-index` exit1 stdout。Rust safe subprocess wrapper。

安全移植不改TS security行為，優先移植`security-and-schema.test.ts`、`path-policy-home.test.ts`並新增Linux/Windows differential fixtures。

## MCP server surface

- `src/main/mcp/mcp-server.ts` — MCP protocol **2025-06-18**，stateless initialize/ping/notifications/tools list/call。HTTP只給curated browser subset + terminal sessions/read/resources，不是REST全鏡像；terminal read default2K/clamp8K，alternate screen讀visible text；screenshots `artifactOnly:true`不inline base64。ID-less tool calls不執行，unknown `-32601`、domain tool failure `-32000` structured code、bad JSON `-32700`。
- 同檔另有 browser-only stdio server：one JSON object/line、full browser registry + `coterm-browser://sessions`，auth依賴stdio process ownership。可評估`rmcp`，但不可因此升級protocol version、改notification semantics或擴大tools；必要時留小型custom handler。

## Cross-module portability and acceptance rules

- Linux command execution一律argv/bare executable names；Windows ConPTY、PowerShell/Appx/CIM/registry、Codex arch lookup和launcher/PATH mutations放`cfg(windows)`，macOS default shell不改。
- Pure Rust適合policy/reducers/parsers/redaction/rate limits/SQLite/metadata state。Playwright Chromium與LiveKit RTC保留sidecar是以外部runtime邊界分工，不把Chromium/RTC重寫成Rust。
- Transport contracts需assert exact method/path sets、field omission/null、status/error strings、security/rate-limit headers、WS close codes/replay ordering與broadcast semantics。Shared generated manifests/differential tests避免TS/Rust drift。
- 所有session/transcript association採conservative unique evidence；raw PTY、audio、secrets、prompts不進metadata/log/world state。Remote HTTP/cloud/browser實現不得繞過shared path/redaction/approval/egress policies。
- 每個large item可再切直式slice，但checkbox只有在指定verification通過後才能勾選。本輪只完成inventory/plan，任何Rust/Tauri/linux可用性都要等後續實作與tests證明。
