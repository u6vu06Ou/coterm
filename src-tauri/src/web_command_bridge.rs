//! Web RPC -> desktop command bridge.
//!
//! In a browser (phone over Tailscale/Cloudflare) the renderer calls
//! `POST /api/rpc {method, args}` with the same `AiTerminalApi` method names
//! the desktop adapter (`src/renderer/src/api/tauri-api.ts`) maps onto fixed
//! Tauri commands. Electron served both transports from one operations object;
//! here a whitelisted RPC method without a dedicated web handler is forwarded
//! to the same `CommandRouter` handler the desktop window uses, so the phone
//! never gets a second, drifting implementation.
//!
//! The table mirrors tauri-api.ts for every method in `RPC_METHODS`; a test
//! re-derives it from the TypeScript sources and fails on drift.

use coterm_web::server::{WebOperationError, WebOperationOutcome};
use serde_json::{Map, Value};

use crate::CommandRouter;

/// (RPC method, desktop command, name of the single command argument).
pub(crate) const WEB_COMMAND_BRIDGE: &[(&str, &str, Option<&str>)] = &[
    ("abortWorktree", "worktree:abort", Some("input")),
    ("adoptClaudeHistory", "claude-history:adopt", Some("input")),
    ("agentapiVoiceTurn", "agentapi:voice-turn", Some("input")),
    (
        "archiveConversation",
        "conversations:archive",
        Some("input"),
    ),
    ("archiveProject", "projects:archive", Some("input")),
    (
        "bindWorktreeSession",
        "worktree:bind-session",
        Some("input"),
    ),
    ("bootstrap", "app:bootstrap", None),
    ("browserBack", "browser:back", Some("pageId")),
    ("browserForward", "browser:forward", Some("pageId")),
    ("browserReload", "browser:reload", Some("pageId")),
    ("browserStop", "browser:stop", Some("pageId")),
    ("cancelAgentApiWorkflow", "agentapi:cancel", Some("id")),
    ("cancelCouncil", "council:cancel", Some("turnGroupId")),
    ("cancelMessage", "message:cancel", Some("turnId")),
    ("checkpointDiff", "checkpoint:diff", Some("input")),
    (
        "checkpointRestorePreview",
        "checkpoint:restore-preview",
        Some("input"),
    ),
    ("cleanupWorktree", "worktree:cleanup", Some("input")),
    ("clickBrowser", "browser:click", Some("input")),
    (
        "clickBrowserCoordinates",
        "browser:click-coordinates",
        Some("input"),
    ),
    ("closeBrowserPage", "browser:page:close", Some("input")),
    (
        "closeBrowserSession",
        "browser:session:close",
        Some("sessionId"),
    ),
    ("closeTile", "dock:close-tile", Some("input")),
    (
        "continueConversationWithProvider",
        "conversations:continue",
        Some("input"),
    ),
    ("createAgentApiWorkflow", "agentapi:create", Some("input")),
    (
        "createBrowserSession",
        "browser:session:create",
        Some("input"),
    ),
    ("createConversation", "conversations:create", Some("input")),
    (
        "createExplicitCheckpoint",
        "checkpoint:create-explicit",
        Some("input"),
    ),
    ("createProject", "projects:create", Some("input")),
    ("createTerminal", "terminal:create", Some("input")),
    (
        "createWorkspaceDirectory",
        "workspace:create-directory",
        Some("input"),
    ),
    (
        "createWorkspaceFile",
        "workspace:create-file",
        Some("input"),
    ),
    ("createWorktree", "worktree:create", Some("input")),
    (
        "deleteAttachment",
        "attachment:delete",
        Some("attachmentId"),
    ),
    (
        "deleteConversation",
        "conversations:delete",
        Some("conversationId"),
    ),
    ("deleteWorkspaceEntry", "workspace:delete", Some("input")),
    (
        "duplicateWorkspaceEntry",
        "workspace:duplicate",
        Some("input"),
    ),
    ("extractBrowser", "browser:extract", Some("input")),
    ("fillBrowser", "browser:fill", Some("input")),
    (
        "getAgentApiSemanticState",
        "agentapi:semantic-state",
        Some("terminalId"),
    ),
    ("getAgentApiWorkflow", "agentapi:get", Some("id")),
    ("getAgentApiWorldSnapshot", "agentapi:world-snapshot", None),
    (
        "getAgentFileActivity",
        "agent-file-activity:get",
        Some("input"),
    ),
    ("getAgentLauncherDir", "agent:launcher-dir", None),
    ("getCheckpoint", "checkpoint:get", Some("input")),
    (
        "getConversationSession",
        "conversations:session",
        Some("conversationId"),
    ),
    ("getDiskOverview", "disk-overview:get", Some("input")),
    ("getDockLayout", "dock:get-layout", None),
    (
        "getLastCommand",
        "terminal:last-command",
        Some("terminalId"),
    ),
    ("getPtyState", "terminal:pty-state", Some("terminalId")),
    ("getSettings", "settings:get", None),
    ("getSystemActivity", "system-activity:get", None),
    ("getTerminalDashboard", "terminal:dashboard", None),
    (
        "getTerminalTranscript",
        "terminal:transcript:get",
        Some("terminalId"),
    ),
    (
        "getTerminalWorkspace",
        "terminal:workspace:get",
        Some("projectId"),
    ),
    ("getUsageSnapshot", "usage:get", None),
    ("getWorktree", "worktree:get", Some("input")),
    ("getWorktreeRegistry", "worktree-registry:get", None),
    ("interruptAgentApiVoice", "agentapi:voice-interrupt", None),
    ("killTerminal", "terminal:kill", Some("input")),
    (
        "listAttachments",
        "attachments:list",
        Some("conversationId"),
    ),
    ("listAttention", "attention:list", None),
    ("listBrowserPages", "browser:page:list", Some("sessionId")),
    ("listBrowserSessions", "browser:session:list", None),
    ("listCheckpoints", "checkpoint:list", Some("input")),
    ("listClaudeHistory", "claude-history:list", Some("input")),
    ("listEvents", "conversations:events", Some("conversationId")),
    (
        "listProjectSessions",
        "projects:sessions",
        Some("projectId"),
    ),
    ("listTerminalKeepalives", "terminal:keepalive:list", None),
    ("listTerminals", "terminal:list", Some("projectId")),
    ("listWorkspace", "workspace:list", Some("input")),
    ("listWorktrees", "worktree:list", Some("input")),
    ("liveVoiceSession", "voice:live-session", Some("input")),
    ("markTerminalAgent", "terminal:mark-agent", Some("input")),
    ("mergeWorktree", "worktree:merge", Some("input")),
    ("navigateBrowser", "browser:navigate", Some("input")),
    ("newBrowserPage", "browser:page:new", Some("input")),
    (
        "openBrowserArtifact",
        "browser-artifact:open",
        Some("input"),
    ),
    (
        "openInAgentBrowser",
        "browser:open-in-agent",
        Some("target"),
    ),
    ("openTile", "dock:open-tile", Some("input")),
    (
        "openWorkspaceEntryExternal",
        "workspace:open-external",
        Some("input"),
    ),
    ("pauseAgentApiWorkflow", "agentapi:pause", Some("id")),
    ("pickWorkspace", "workspace:pick", None),
    ("pinProject", "projects:pin", Some("input")),
    ("pressBrowser", "browser:press", Some("input")),
    ("readArtifact", "artifact:read", Some("input")),
    (
        "readArtifactPresentation",
        "artifact:presentation-read",
        Some("input"),
    ),
    (
        "readArtifactWorkbook",
        "artifact:workbook-read",
        Some("input"),
    ),
    ("readClaudeHistory", "claude-history:read", Some("input")),
    ("recordUiAction", "ui-action:record", Some("input")),
    ("redoCheckpoint", "checkpoint:redo", Some("input")),
    ("refreshProviders", "providers:refresh", Some("input")),
    ("renameConversation", "conversations:rename", Some("input")),
    ("renameProject", "projects:rename", Some("input")),
    ("remoteListMachines", "remote:machines:list", None),
    (
        "remoteListTerminals",
        "remote:terminals:list",
        Some("machineId"),
    ),
    ("remoteOpenTerminal", "remote:terminal:open", Some("input")),
    (
        "remoteAttachTerminal",
        "remote:terminal:attach",
        Some("input"),
    ),
    (
        "remoteDetachTerminal",
        "remote:terminal:detach",
        Some("input"),
    ),
    (
        "remoteWriteTerminal",
        "remote:terminal:write",
        Some("input"),
    ),
    (
        "remoteResizeTerminal",
        "remote:terminal:resize",
        Some("input"),
    ),
    (
        "remoteCloseTerminal",
        "remote:terminal:close",
        Some("input"),
    ),
    ("renameTerminal", "terminal:rename", Some("input")),
    ("renameWorkspaceEntry", "workspace:rename", Some("input")),
    (
        "reportRendererError",
        "app:report-renderer-error",
        Some("input"),
    ),
    (
        "requestReadAloud",
        "terminal:read-aloud",
        Some("terminalId"),
    ),
    (
        "requestTerminalGeometry",
        "terminal:request-geometry",
        Some("input"),
    ),
    ("resizeTerminal", "terminal:resize", Some("input")),
    ("resolveApproval", "approval:resolve", Some("input")),
    ("resolveAttention", "attention:resolve", Some("input")),
    ("resolveUserInput", "user-input:resolve", Some("input")),
    ("restoreCheckpoint", "checkpoint:restore", Some("input")),
    ("resumeAgentApiWorkflow", "agentapi:resume", Some("id")),
    ("resumeWorktree", "worktree:resume", Some("input")),
    ("revealWorkspaceEntry", "workspace:reveal", Some("input")),
    ("runTerminalCommand", "terminal:command", Some("input")),
    ("saveAttachment", "attachment:save", Some("input")),
    (
        "saveBrowserExtraction",
        "browser:save-extraction",
        Some("input"),
    ),
    (
        "saveTerminalWorkspace",
        "terminal:workspace:save",
        Some("input"),
    ),
    ("saveUpload", "upload:save", Some("input")),
    ("screenshotBrowser", "browser:screenshot", Some("input")),
    ("search", "search:global", Some("input")),
    ("searchBrowserIndex", "browser:search-index", Some("input")),
    ("searchWorkspaceEntries", "workspace:search", Some("input")),
    ("selectBrowserPage", "browser:page:select", Some("input")),
    ("selectTile", "dock:select-tile", Some("input")),
    ("sendMessage", "message:send", Some("input")),
    ("sessionIndexStatus", "session-index:status", None),
    (
        "setConversationClaudeModel",
        "conversations:model",
        Some("input"),
    ),
    ("setDockLayout", "dock:set-layout", Some("input")),
    ("setExclusive", "dock:set-exclusive", Some("input")),
    ("setSettings", "settings:set", Some("settings")),
    (
        "setTerminalKeepalive",
        "terminal:keepalive:set",
        Some("input"),
    ),
    ("setTerminalLabel", "terminal:set-label", Some("input")),
    (
        "setTerminalNativeSessionId",
        "terminal:set-native-session-id",
        Some("input"),
    ),
    ("snapshotBrowser", "browser:snapshot", Some("input")),
    ("startCouncil", "council:start", Some("input")),
    (
        "summarizeConversation",
        "conversations:summarize",
        Some("input"),
    ),
    (
        "transcribeVoiceAgent",
        "voice:agent-transcribe",
        Some("input"),
    ),
    ("typeBrowser", "browser:type", Some("input")),
    ("undoCheckpoint", "checkpoint:undo", Some("input")),
    (
        "worktreeDiffSummary",
        "worktree:diff-summary",
        Some("input"),
    ),
    ("writeArtifact", "artifact:write", Some("input")),
];

/// Forward one whitelisted RPC call to its desktop command.  means the
/// method has no desktop counterpart (the caller answers "unavailable").
pub(crate) async fn call_desktop_command(
    router: &CommandRouter,
    method: &str,
    args: Vec<Value>,
) -> Option<Result<WebOperationOutcome, WebOperationError>> {
    let (_, command, argument) = WEB_COMMAND_BRIDGE
        .iter()
        .find(|(rpc_method, _, _)| *rpc_method == method)?;
    let mut input = Map::new();
    if let Some(argument) = argument {
        let value = match args.into_iter().next() {
            // tauri-api.ts: `createBrowserSession: (input) => call(..., { input: input ?? {} })`.
            None | Some(Value::Null) if method == "createBrowserSession" => {
                Value::Object(Map::new())
            }
            value => value.unwrap_or(Value::Null),
        };
        input.insert((*argument).to_owned(), value);
    }
    Some(match router.invoke(command, Value::Object(input)).await {
        Ok(Value::Null) => Ok(WebOperationOutcome::Undefined),
        Ok(value) => Ok(WebOperationOutcome::Value(value)),
        // No desktop handler (or shutting down): same answer as no route.
        Err(error) if error.error.code == "COMMAND_UNAVAILABLE" => {
            Ok(WebOperationOutcome::Unavailable)
        }
        Err(error) => Err(WebOperationError::with_code(
            error.error.code,
            error.error.message,
        )),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, HashMap};

    use coterm_web::rpc::RPC_METHODS;

    use super::WEB_COMMAND_BRIDGE;

    fn repository_file(relative: &str) -> String {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(relative);
        std::fs::read_to_string(&path).unwrap_or_else(|error| panic!("{}: {error}", path.display()))
    }

    /// `IPC.<key>` -> wire channel from src/shared/ipc.ts.
    fn ipc_channels() -> HashMap<String, String> {
        repository_file("src/shared/ipc.ts")
            .lines()
            .filter_map(|line| {
                let (key, rest) = line.trim().split_once(": \"")?;
                let channel = rest.strip_suffix("\",")?;
                key.chars()
                    .all(|c| c.is_ascii_alphanumeric())
                    .then(|| (key.to_owned(), channel.to_owned()))
            })
            .collect()
    }

    /// Re-derive (method -> (command, argument)) from tauri-api.ts lines such
    /// as `listEvents: (conversationId) => call(IPC.conversationsEvents, { conversationId }),`.
    fn desktop_adapter_mapping() -> BTreeMap<String, (String, Option<String>)> {
        let channels = ipc_channels();
        let mut mapping = BTreeMap::new();
        // Join entries the formatter wrapped after `=>` onto one logical line.
        let source = repository_file("src/renderer/src/api/tauri-api.ts");
        let mut logical = Vec::<String>::new();
        for line in source.lines() {
            match logical.last_mut() {
                Some(previous) if previous.ends_with("=>") => {
                    previous.push(' ');
                    previous.push_str(line.trim());
                }
                _ => logical.push(line.trim().to_owned()),
            }
        }
        for line in &logical {
            let line = line.as_str();
            let Some((method, body)) = line.split_once(": ") else {
                continue;
            };
            if !method.chars().all(|c| c.is_ascii_alphanumeric()) || !body.contains("=>") {
                continue;
            }
            let Some(call) = body.find("(IPC.").filter(|_| body.contains("call")) else {
                continue;
            };
            let rest = &body[call + "(IPC.".len()..];
            let key_end = rest.find([',', ')']).unwrap_or(rest.len());
            let Some(channel) = channels.get(&rest[..key_end]) else {
                continue;
            };
            let argument = rest[key_end..].strip_prefix(", { ").map(|object| {
                object
                    .split(|c: char| !c.is_ascii_alphanumeric())
                    .next()
                    .unwrap_or_default()
                    .to_owned()
            });
            mapping.insert(method.to_owned(), (channel.clone(), argument));
        }
        mapping
    }

    #[test]
    fn bridge_table_matches_the_desktop_adapter_for_every_whitelisted_method() {
        let adapter = desktop_adapter_mapping();
        assert!(
            adapter.len() > 100,
            "parser found only {} methods",
            adapter.len()
        );
        let expected: BTreeMap<_, _> = adapter
            .into_iter()
            .map(|(method, command)| {
                // The desktop RemoteApi is nested under api.remote; browser RPC
                // prefixes those member names to keep its flat method contract.
                let method = match method.as_str() {
                    "listMachines" => "remoteListMachines".to_owned(),
                    "listTerminals" if command.0 == "remote:terminals:list" => {
                        "remoteListTerminals".to_owned()
                    }
                    "openTerminal" => "remoteOpenTerminal".to_owned(),
                    "attachTerminal" => "remoteAttachTerminal".to_owned(),
                    "detachTerminal" => "remoteDetachTerminal".to_owned(),
                    "write" => "remoteWriteTerminal".to_owned(),
                    "resize" => "remoteResizeTerminal".to_owned(),
                    "closeTerminal" => "remoteCloseTerminal".to_owned(),
                    other => other.to_owned(),
                };
                (method, command)
            })
            .filter(|(method, _)| RPC_METHODS.contains(&method.as_str()))
            .chain([(
                // The lightweight desktop-adapter parser sees the local
                // listTerminals after the nested remote one, so assert this
                // single name collision explicitly instead of weakening it.
                "remoteListTerminals".to_owned(),
                (
                    "remote:terminals:list".to_owned(),
                    Some("machineId".to_owned()),
                ),
            )])
            .collect();
        let actual: BTreeMap<_, _> = WEB_COMMAND_BRIDGE
            .iter()
            .map(|(method, command, argument)| {
                (
                    (*method).to_owned(),
                    ((*command).to_owned(), argument.map(str::to_owned)),
                )
            })
            .collect();
        assert_eq!(
            actual, expected,
            "regenerate WEB_COMMAND_BRIDGE from tauri-api.ts"
        );
    }

    #[test]
    fn bridge_only_forwards_whitelisted_methods_to_declared_commands() {
        let mut seen = BTreeSet::new();
        for (method, command, _) in WEB_COMMAND_BRIDGE {
            assert!(
                RPC_METHODS.contains(method),
                "{method} is not web-whitelisted"
            );
            assert!(seen.insert(*method), "{method} is listed twice");
            assert!(
                crate::command_surface::command_spec(command).is_some(),
                "{command} is not on the fixed command surface"
            );
            assert_ne!(
                *command, "app:quit",
                "a remote browser must never quit the desktop"
            );
        }
    }
}
