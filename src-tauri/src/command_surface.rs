//! Fixed renderer command surface and public event forwarding.
//!
//! Every Tauri command is a static wrapper around [`CommandRouter`]. The
//! renderer cannot supply a command name or reach a generic Rust operation.
//! Business handlers are registered by later phases; missing handlers return a
//! typed unavailable response instead of a successful mock value.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use coterm_contracts::{ErrorEnvelope, EventName};
use coterm_core::{AppEvent, AppEventBus, EventChannel};
use serde_json::{Map, Value, json};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use tokio::sync::{Notify, broadcast};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ArgumentKind {
    Object,
    String,
}

impl ArgumentKind {
    const fn description(self) -> &'static str {
        match self {
            Self::Object => "object",
            Self::String => "non-empty string",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ArgumentSpec {
    pub name: &'static str,
    pub kind: ArgumentKind,
    pub required: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct CommandSpec {
    pub name: &'static str,
    pub arguments: &'static [ArgumentSpec],
}

pub const FORWARDED_EVENTS: [EventChannel; 13] = [
    EventChannel::Stream,
    EventChannel::TerminalData,
    EventChannel::TerminalExit,
    EventChannel::TerminalListChanged,
    EventChannel::TerminalGeometryChanged,
    EventChannel::TerminalCommand,
    EventChannel::PtyStateChanged,
    EventChannel::AttentionChanged,
    EventChannel::UsageChanged,
    EventChannel::BrowserArtifactSaved,
    EventChannel::ProfilesChanged,
    EventChannel::AgentApiWorldChanged,
    EventChannel::DockLayoutChanged,
];

type CommandFuture = Pin<Box<dyn Future<Output = Result<Value, ErrorEnvelope>> + Send + 'static>>;
type CommandHandler = Arc<dyn Fn(Value) -> CommandFuture + Send + Sync + 'static>;

/// Central command dispatch, envelope validation, and typed error mapping.
#[derive(Clone, Default)]
pub struct CommandRouter {
    handlers: Arc<RwLock<HashMap<&'static str, CommandHandler>>>,
    restore_state: Arc<Mutex<RestoreState>>,
    handlers_idle: Arc<Notify>,
}

#[derive(Default)]
struct RestoreState {
    active_handlers: usize,
    restoring: bool,
    shutting_down: bool,
}

struct ActiveHandlerGuard {
    state: Arc<Mutex<RestoreState>>,
    handlers_idle: Arc<Notify>,
}

impl Drop for ActiveHandlerGuard {
    fn drop(&mut self) {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.active_handlers = state.active_handlers.saturating_sub(1);
        drop(state);
        self.handlers_idle.notify_waiters();
    }
}

impl CommandRouter {
    pub fn register<F, Fut>(&self, command: &'static str, handler: F) -> Result<(), ErrorEnvelope>
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Value, ErrorEnvelope>> + Send + 'static,
    {
        if command_spec(command).is_none() {
            return Err(command_not_allowed());
        }
        let mut handlers = self.handlers.write().unwrap_or_else(|poisoned| {
            tracing::error!(
                target = "coterm::ipc",
                "Command handler registry lock was poisoned"
            );
            poisoned.into_inner()
        });
        if handlers.contains_key(command) {
            return Err(ErrorEnvelope::new(
                "COMMAND_ALREADY_REGISTERED",
                "The desktop command already has a handler.",
            ));
        }
        handlers.insert(command, Arc::new(move |input| Box::pin(handler(input))));
        Ok(())
    }

    pub async fn invoke(&self, command: &str, input: Value) -> Result<Value, ErrorEnvelope> {
        let spec = command_spec(command).ok_or_else(command_not_allowed)?;
        validate_arguments(spec, &input)?;
        let handler = self
            .handlers
            .read()
            .unwrap_or_else(|poisoned| {
                tracing::error!(
                    target = "coterm::ipc",
                    "Command handler registry lock was poisoned"
                );
                poisoned.into_inner()
            })
            .get(command)
            .cloned()
            .ok_or_else(|| {
                ErrorEnvelope::new(
                    "COMMAND_UNAVAILABLE",
                    "This desktop command is not available yet.",
                )
            })?;
        let _active = if command == "backup:restore:relaunch" {
            // This fire-and-forget acknowledgement bypasses both the restore
            // activity counters and the ordinary shutdown-work gate. Explicit
            // command teardown belongs to the P5/P6 cleanup lane, as in cleanupIpc.
            None
        } else {
            let mut state = self
                .restore_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.shutting_down {
                return Err(ErrorEnvelope::new(
                    "APP_SHUTTING_DOWN",
                    "Coterm is shutting down.",
                ));
            }
            if state.restoring {
                return Err(ErrorEnvelope::new(
                    "DATABASE_RESTORING",
                    "Coterm is restoring its database.",
                ));
            }
            state.active_handlers += 1;
            drop(state);
            Some(ActiveHandlerGuard {
                state: Arc::clone(&self.restore_state),
                handlers_idle: Arc::clone(&self.handlers_idle),
            })
        };
        handler(input).await
    }

    /// Claim the one restore lane and wait for every other in-flight command.
    /// The current `backup:restore` invocation is the one permitted active handler.
    pub async fn prepare_restore(&self) -> Result<(), ErrorEnvelope> {
        {
            let mut state = self
                .restore_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if state.shutting_down {
                return Err(ErrorEnvelope::new(
                    "APP_SHUTTING_DOWN",
                    "Coterm is shutting down.",
                ));
            }
            if state.restoring {
                return Err(ErrorEnvelope::new(
                    "DATABASE_RESTORE_IN_PROGRESS",
                    "A database restore is already in progress.",
                ));
            }
            state.restoring = true;
        }
        let wait = async {
            loop {
                let notified = self.handlers_idle.notified();
                if self.active_handler_count() <= 1 {
                    break;
                }
                notified.await;
            }
        };
        let result = if tokio::time::timeout(Duration::from_secs(10), wait)
            .await
            .is_err()
        {
            Err(ErrorEnvelope::new(
                "DATABASE_RESTORE_DRAIN_TIMEOUT",
                "Timed out waiting for active operations before restore.",
            ))
        } else {
            Ok(())
        };
        if result.is_err() {
            self.restore_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .restoring = false;
        }
        result
    }

    fn active_handler_count(&self) -> usize {
        self.restore_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .active_handlers
    }

    /// Reject ordinary new renderer work before final snapshot/disposal starts.
    /// The restore acknowledgement remains available until finish_shutdown.
    pub fn shutdown(&self) {
        self.restore_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .shutting_down = true;
    }

    /// Match cleanupIpc after terminal output disposal: remove every handler,
    /// including the backup restore acknowledgement and its relaunch timer path.
    pub fn finish_shutdown(&self) {
        self.handlers
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }

    #[cfg(test)]
    pub(crate) fn is_restoring(&self) -> bool {
        self.restore_state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .restoring
    }
}

fn command_not_allowed() -> ErrorEnvelope {
    ErrorEnvelope::new(
        "COMMAND_NOT_ALLOWED",
        "The requested desktop command is not allowed.",
    )
}

fn validation_error(field: &'static str, expected: &'static str) -> ErrorEnvelope {
    let mut envelope = ErrorEnvelope::new(
        "INVALID_COMMAND_ARGUMENTS",
        "Invalid desktop command arguments.",
    );
    envelope.error.details = Some(json!({"field": field, "expected": expected}));
    envelope
}

fn validate_arguments(spec: &CommandSpec, input: &Value) -> Result<(), ErrorEnvelope> {
    let Value::Object(envelope) = input else {
        return Err(validation_error("arguments", "object argument envelope"));
    };
    for name in envelope.keys() {
        if !spec.arguments.iter().any(|argument| argument.name == name) {
            return Err(validation_error("arguments", "known argument names only"));
        }
    }
    for argument in spec.arguments {
        let value = envelope.get(argument.name);
        if argument.required && matches!(value, None | Some(Value::Null)) {
            return Err(validation_error(argument.name, argument.kind.description()));
        }
        let Some(value) = value.filter(|value| !value.is_null()) else {
            continue;
        };
        let valid = match argument.kind {
            ArgumentKind::Object => value.is_object(),
            ArgumentKind::String => value.as_str().is_some_and(|value| !value.is_empty()),
        };
        if !valid {
            return Err(validation_error(argument.name, argument.kind.description()));
        }
    }
    Ok(())
}

pub fn command_spec(command: &str) -> Option<&'static CommandSpec> {
    COMMANDS.iter().find(|spec| spec.name == command)
}

/// Forms a public Tauri event without changing its payload. Internal-only bus
/// events are deliberately dropped before they reach `Emitter::emit`.
fn public_event(event: &AppEvent) -> Option<EventName> {
    event
        .channel
        .renderer_name()
        .filter(|_| FORWARDED_EVENTS.contains(&event.channel))
}

/// Detaches the bus-to-renderer forwarding task on Tauri's async runtime.
pub fn forward_events<R>(app: AppHandle<R>, mut events: broadcast::Receiver<AppEvent>)
where
    R: Runtime,
{
    let _task = tauri::async_runtime::spawn(async move {
        loop {
            match events.recv().await {
                Ok(event) => {
                    let Some(name) = public_event(&event) else {
                        continue;
                    };
                    if app.emit(name.as_str(), event.payload).is_err() {
                        tracing::warn!(
                            target = "coterm::ipc",
                            event = %name,
                            "Failed to forward an application event to the renderer"
                        );
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        target = "coterm::ipc",
                        skipped,
                        "Renderer event forwarding lagged; requesting authoritative terminal replay"
                    );
                    // Never continue as though skipped PTY bytes were delivered.
                    // TerminalDock listens for this existing recovery signal and
                    // reacquires live snapshots with revision de-duplication.
                    for webview in app.webview_windows().values() {
                        if let Err(error) =
                            webview.eval("window.dispatchEvent(new Event('coterm:rehydrate'));")
                        {
                            tracing::warn!(
                                target = "coterm::ipc",
                                %error,
                                "Failed to request terminal recovery after event lag"
                            );
                        }
                    }
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    });
}

/// Starts forwarding from the shared application event bus.
pub fn install_event_forwarding<R>(app: &AppHandle<R>, events: &AppEventBus)
where
    R: Runtime,
{
    forward_events(app.clone(), events.subscribe());
}

macro_rules! declare_command_surface {
    ($(($function:ident, $wire:literal, {$($arg:ident => $arg_wire:literal => $kind:ident => $required:expr),* $(,)?})),* $(,)?) => {
        pub const COMMANDS: &[CommandSpec] = &[
            $(CommandSpec {
                name: $wire,
                arguments: &[$(ArgumentSpec {
                    name: $arg_wire,
                    kind: ArgumentKind::$kind,
                    required: $required,
                }),*],
            }),*
        ];

        $(
            #[tauri::command(rename = $wire)]
            async fn $function(
                router: tauri::State<'_, CommandRouter>,
                $($arg: Option<Value>),*
            ) -> Result<Value, ErrorEnvelope> {
                #[allow(unused_mut)]
                let mut input = Map::new();
                $(
                    if let Some(value) = $arg {
                        input.insert($arg_wire.to_owned(), value);
                    }
                )*
                router.invoke($wire, Value::Object(input)).await
            }
        )*

        pub fn invoke_handler<R: Runtime>() -> impl Fn(tauri::ipc::Invoke<R>) -> bool + Send + Sync + 'static {
            tauri::generate_handler![$($function),*]
        }
    };
}

declare_command_surface! {
    (command_ui_action_record, "ui-action:record", {input => "input" => Object => true}),
    (command_report_renderer_error, "app:report-renderer-error", {input => "input" => Object => true}),
    (command_app_quit, "app:quit", {}),
    (command_bootstrap, "app:bootstrap", {}),
    (command_settings_get, "settings:get", {}),
    (command_settings_set, "settings:set", {settings => "settings" => Object => true}),
    (command_diagnostics, "app:diagnostics", {}),
    (command_diagnostics_export, "app:diagnostics:export", {}),
    (command_backup_create, "backup:create", {}),
    (command_backup_restore, "backup:restore", {}),
    (command_backup_restore_relaunch, "backup:restore:relaunch", {}),
    (command_workspace_pick, "workspace:pick", {}),
    (command_workspace_pick_files, "workspace:pick-files", {}),
    (command_workspace_list, "workspace:list", {input => "input" => Object => true}),
    (command_workspace_search, "workspace:search", {input => "input" => Object => true}),
    (command_workspace_rename, "workspace:rename", {input => "input" => Object => true}),
    (command_workspace_create_file, "workspace:create-file", {input => "input" => Object => true}),
    (command_workspace_create_directory, "workspace:create-directory", {input => "input" => Object => true}),
    (command_workspace_delete, "workspace:delete", {input => "input" => Object => true}),
    (command_workspace_duplicate, "workspace:duplicate", {input => "input" => Object => true}),
    (command_workspace_reveal, "workspace:reveal", {input => "input" => Object => true}),
    (command_workspace_open_external, "workspace:open-external", {input => "input" => Object => true}),
    (command_search, "search:global", {input => "input" => Object => true}),
    (command_session_index_status, "session-index:status", {}),
    (command_attachment_save, "attachment:save", {input => "input" => Object => true}),
    (command_upload_save, "upload:save", {input => "input" => Object => true}),
    (command_attachments_list, "attachments:list", {conversation_id => "conversationId" => String => true}),
    (command_attachment_delete, "attachment:delete", {attachment_id => "attachmentId" => String => true}),
    (command_artifact_read, "artifact:read", {input => "input" => Object => true}),
    (command_artifact_workbook_read, "artifact:workbook-read", {input => "input" => Object => true}),
    (command_artifact_presentation_read, "artifact:presentation-read", {input => "input" => Object => true}),
    (command_browser_artifact_open, "browser-artifact:open", {input => "input" => Object => true}),
    (command_browser_session_create, "browser:session:create", {input => "input" => Object => true}),
    (command_browser_session_list, "browser:session:list", {}),
    (command_browser_session_close, "browser:session:close", {session_id => "sessionId" => String => true}),
    (command_browser_page_new, "browser:page:new", {input => "input" => Object => true}),
    (command_browser_page_list, "browser:page:list", {session_id => "sessionId" => String => true}),
    (command_browser_page_close, "browser:page:close", {input => "input" => Object => true}),
    (command_browser_page_select, "browser:page:select", {input => "input" => Object => true}),
    (command_browser_navigate, "browser:navigate", {input => "input" => Object => true}),
    (command_browser_back, "browser:back", {page_id => "pageId" => String => true}),
    (command_browser_forward, "browser:forward", {page_id => "pageId" => String => true}),
    (command_browser_reload, "browser:reload", {page_id => "pageId" => String => true}),
    (command_browser_stop, "browser:stop", {page_id => "pageId" => String => true}),
    (command_browser_snapshot, "browser:snapshot", {input => "input" => Object => true}),
    (command_browser_click, "browser:click", {input => "input" => Object => true}),
    (command_browser_click_coordinates, "browser:click-coordinates", {input => "input" => Object => true}),
    (command_browser_fill, "browser:fill", {input => "input" => Object => true}),
    (command_browser_type, "browser:type", {input => "input" => Object => true}),
    (command_browser_press, "browser:press", {input => "input" => Object => true}),
    (command_browser_extract, "browser:extract", {input => "input" => Object => true}),
    (command_browser_save_extraction, "browser:save-extraction", {input => "input" => Object => true}),
    (command_browser_search_index, "browser:search-index", {input => "input" => Object => true}),
    (command_browser_screenshot, "browser:screenshot", {input => "input" => Object => true}),
    (command_browser_open_in_agent, "browser:open-in-agent", {target => "target" => String => true}),
    (command_browser_secret_issue, "browser:secret:issue", {input => "input" => Object => true}),
    (command_artifact_write, "artifact:write", {input => "input" => Object => true}),
    (command_artifact_reveal, "artifact:reveal", {input => "input" => Object => true}),
    (command_artifact_open_external, "artifact:open-external", {input => "input" => Object => true}),
    (command_projects_create, "projects:create", {input => "input" => Object => true}),
    (command_projects_rename, "projects:rename", {input => "input" => Object => true}),
    (command_projects_pin, "projects:pin", {input => "input" => Object => true}),
    (command_projects_reorder, "projects:reorder", {input => "input" => Object => true}),
    (command_projects_archive, "projects:archive", {input => "input" => Object => true}),
    (command_project_delete, "project:delete", {input => "input" => Object => true}),
    (command_conversations_create, "conversations:create", {input => "input" => Object => true}),
    (command_conversations_continue, "conversations:continue", {input => "input" => Object => true}),
    (command_conversations_rename, "conversations:rename", {input => "input" => Object => true}),
    (command_conversations_archive, "conversations:archive", {input => "input" => Object => true}),
    (command_conversations_delete, "conversations:delete", {conversation_id => "conversationId" => String => true}),
    (command_conversations_events, "conversations:events", {conversation_id => "conversationId" => String => true}),
    (command_project_sessions, "projects:sessions", {project_id => "projectId" => String => true}),
    (command_conversations_session, "conversations:session", {conversation_id => "conversationId" => String => true}),
    (command_conversations_summarize, "conversations:summarize", {input => "input" => Object => true}),
    (command_conversations_model, "conversations:model", {input => "input" => Object => true}),
    (command_claude_history_list, "claude-history:list", {input => "input" => Object => true}),
    (command_claude_history_read, "claude-history:read", {input => "input" => Object => true}),
    (command_claude_history_adopt, "claude-history:adopt", {input => "input" => Object => true}),
    (command_message_send, "message:send", {input => "input" => Object => true}),
    (command_message_cancel, "message:cancel", {turn_id => "turnId" => String => true}),
    (command_terminal_command, "terminal:command", {input => "input" => Object => true}),
    (command_approval_resolve, "approval:resolve", {input => "input" => Object => true}),
    (command_user_input_resolve, "user-input:resolve", {input => "input" => Object => true}),
    (command_council_start, "council:start", {input => "input" => Object => true}),
    (command_council_cancel, "council:cancel", {turn_group_id => "turnGroupId" => String => true}),
    (command_providers_refresh, "providers:refresh", {input => "input" => Object => false}),
    (command_terminal_create, "terminal:create", {input => "input" => Object => true}),
    (command_terminal_write, "terminal:write", {input => "input" => Object => true}),
    (command_voice_transcribe, "voice:transcribe", {
        audio_base64 => "audioBase64" => String => true,
        mime_type => "mimeType" => String => false,
        lang => "lang" => String => false
    }),
    (command_voice_warmup, "voice:warmup", {}),
    (command_voice_diag, "voice:diag", {input => "input" => Object => true}),
    (command_terminal_resize, "terminal:resize", {input => "input" => Object => true}),
    (command_terminal_request_geometry, "terminal:request-geometry", {input => "input" => Object => true}),
    (command_terminal_rename, "terminal:rename", {input => "input" => Object => true}),
    (command_terminal_set_label, "terminal:set-label", {input => "input" => Object => true}),
    (command_terminal_mark_agent, "terminal:mark-agent", {input => "input" => Object => true}),
    (command_terminal_set_native_session_id, "terminal:set-native-session-id", {input => "input" => Object => true}),
    (command_terminal_kill, "terminal:kill", {input => "input" => Object => true}),
    (command_terminal_list, "terminal:list", {project_id => "projectId" => String => true}),
    (command_terminal_pty_state, "terminal:pty-state", {terminal_id => "terminalId" => String => true}),
    (command_terminal_keepalive_set, "terminal:keepalive:set", {input => "input" => Object => true}),
    (command_terminal_export_handoff, "terminal:export-handoff", {terminal_id => "terminalId" => String => true}),
    (command_terminal_read_aloud, "terminal:read-aloud", {terminal_id => "terminalId" => String => true}),
    (command_terminal_keepalive_list, "terminal:keepalive:list", {}),
    (command_terminal_last_command, "terminal:last-command", {terminal_id => "terminalId" => String => true}),
    (command_agent_launcher_dir, "agent:launcher-dir", {}),
    (command_terminal_dashboard, "terminal:dashboard", {}),
    (command_terminal_workspace_get, "terminal:workspace:get", {project_id => "projectId" => String => true}),
    (command_terminal_transcript_get, "terminal:transcript:get", {terminal_id => "terminalId" => String => true}),
    (command_terminal_session_info_get, "terminal:session-info:get", {terminal_id => "terminalId" => String => true}),
    (command_terminal_refresh, "terminal:refresh", {terminal_id => "terminalId" => String => true}),
    (command_terminal_workspace_save, "terminal:workspace:save", {input => "input" => Object => true}),
    (command_attention_list, "attention:list", {}),
    (command_attention_resolve, "attention:resolve", {input => "input" => Object => true}),
    (command_usage_get, "usage:get", {}),
    (command_system_activity_get, "system-activity:get", {}),
    (command_agent_file_activity_get, "agent-file-activity:get", {input => "input" => Object => false}),
    (command_disk_overview_get, "disk-overview:get", {input => "input" => Object => true}),
    (command_worktree_registry_get, "worktree-registry:get", {}),
    (command_agentapi_create, "agentapi:create", {input => "input" => Object => true}),
    (command_agentapi_get, "agentapi:get", {id => "id" => String => true}),
    (command_agentapi_resume, "agentapi:resume", {id => "id" => String => true}),
    (command_agentapi_pause, "agentapi:pause", {id => "id" => String => true}),
    (command_agentapi_cancel, "agentapi:cancel", {id => "id" => String => true}),
    (command_agentapi_world_snapshot, "agentapi:world-snapshot", {}),
    (command_agentapi_semantic_state, "agentapi:semantic-state", {terminal_id => "terminalId" => String => true}),
    (command_agentapi_voice_turn, "agentapi:voice-turn", {input => "input" => Object => true}),
    (command_agentapi_voice_interrupt, "agentapi:voice-interrupt", {}),
    (command_live_voice_session, "voice:live-session", {input => "input" => Object => true}),
    (command_transcribe_voice_agent, "voice:agent-transcribe", {input => "input" => Object => true}),
    (command_dock_get_layout, "dock:get-layout", {}),
    (command_dock_open_tile, "dock:open-tile", {input => "input" => Object => true}),
    (command_dock_close_tile, "dock:close-tile", {input => "input" => Object => true}),
    (command_dock_select_tile, "dock:select-tile", {input => "input" => Object => true}),
    (command_dock_set_layout, "dock:set-layout", {input => "input" => Object => true}),
    (command_dock_set_exclusive, "dock:set-exclusive", {input => "input" => Object => true}),
    (command_dock_reorder_tile, "dock:reorder-tile", {input => "input" => Object => true}),
    (command_worktree_create, "worktree:create", {input => "input" => Object => true}),
    (command_worktree_list, "worktree:list", {input => "input" => Object => true}),
    (command_worktree_get, "worktree:get", {input => "input" => Object => true}),
    (command_worktree_diff_summary, "worktree:diff-summary", {input => "input" => Object => true}),
    (command_worktree_merge, "worktree:merge", {input => "input" => Object => true}),
    (command_worktree_abort, "worktree:abort", {input => "input" => Object => true}),
    (command_worktree_cleanup, "worktree:cleanup", {input => "input" => Object => true}),
    (command_worktree_bind_session, "worktree:bind-session", {input => "input" => Object => true}),
    (command_worktree_resume, "worktree:resume", {input => "input" => Object => true}),
    (command_checkpoint_list, "checkpoint:list", {input => "input" => Object => true}),
    (command_checkpoint_get, "checkpoint:get", {input => "input" => Object => true}),
    (command_checkpoint_diff, "checkpoint:diff", {input => "input" => Object => true}),
    (command_checkpoint_restore_preview, "checkpoint:restore-preview", {input => "input" => Object => true}),
    (command_checkpoint_restore, "checkpoint:restore", {input => "input" => Object => true}),
    (command_checkpoint_restore_hunk, "checkpoint:restore-hunk", {input => "input" => Object => true}),
    (command_checkpoint_undo, "checkpoint:undo", {input => "input" => Object => true}),
    (command_checkpoint_redo, "checkpoint:redo", {input => "input" => Object => true}),
    (command_checkpoint_create_explicit, "checkpoint:create-explicit", {input => "input" => Object => true}),
    (command_remote_machines_list, "remote:machines:list", {}),
    (command_remote_machine_add, "remote:machine:add", {input => "input" => Object => true}),
    (command_remote_machine_remove, "remote:machine:remove", {machine_id => "machineId" => String => true}),
    (command_remote_terminals_list, "remote:terminals:list", {machine_id => "machineId" => String => true}),
    (command_remote_terminal_open, "remote:terminal:open", {input => "input" => Object => true}),
    (command_remote_terminal_attach, "remote:terminal:attach", {input => "input" => Object => true}),
    (command_remote_terminal_write, "remote:terminal:write", {input => "input" => Object => true}),
    (command_remote_terminal_resize, "remote:terminal:resize", {input => "input" => Object => true}),
    (command_remote_terminal_detach, "remote:terminal:detach", {input => "input" => Object => true}),
    (command_remote_terminal_close, "remote:terminal:close", {input => "input" => Object => true}),
    (command_remote_host_status, "remote:host:status", {}),
    (command_remote_host_start, "remote:host:start", {input => "input" => Object => true}),
    (command_remote_host_stop, "remote:host:stop", {}),
    (command_remote_host_pair, "remote:host:pair", {})
}

#[cfg(test)]
mod tests {
    use std::{
        collections::{BTreeMap, BTreeSet},
        time::Duration,
    };

    use coterm_contracts::InvokeName;
    use coterm_core::{AppEvent, AppEventBus, EventChannel};
    use serde_json::{Value, json};
    use tauri::Listener;

    use super::{
        COMMANDS, CommandRouter, FORWARDED_EVENTS, command_spec, install_event_forwarding,
        invoke_handler, public_event,
    };

    const IPC_SOURCE: &str = include_str!("../../src/shared/ipc.ts");
    const ADAPTER_SOURCE: &str = include_str!("../../src/renderer/src/api/tauri-api.ts");
    const REGISTER_IPC_SOURCE: &str = include_str!("../../src/main/ipc/register-ipc.ts");

    fn ipc_map() -> BTreeMap<String, String> {
        IPC_SOURCE
            .split("export const IPC = {")
            .nth(1)
            .unwrap()
            .split("} as const;")
            .next()
            .unwrap()
            .lines()
            .filter_map(|line| {
                let (key, value) = line.trim().split_once(": \"")?;
                Some((
                    key.to_owned(),
                    value.strip_suffix("\",").unwrap().to_owned(),
                ))
            })
            .collect()
    }

    fn adapter_references(call: bool) -> BTreeSet<String> {
        ADAPTER_SOURCE
            .lines()
            .filter(|line| {
                if call {
                    line.contains("call(IPC.") || line.contains("call<unknown>(IPC.")
                } else {
                    line.contains("subscribe(IPC.")
                }
            })
            .flat_map(|line| {
                line.match_indices("IPC.")
                    .map(|(offset, _)| {
                        let key = &line[offset + 4..];
                        key.chars()
                            .take_while(char::is_ascii_alphanumeric)
                            .collect::<String>()
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    #[test]
    fn command_surface_matches_every_original_handler_and_adapter_call() {
        let ipc = ipc_map();
        let adapter = adapter_references(true)
            .into_iter()
            .map(|key| ipc[&key].clone())
            .collect::<BTreeSet<_>>();
        let original = REGISTER_IPC_SOURCE
            .match_indices("handle(IPC.")
            .map(|(offset, _)| {
                let source = &REGISTER_IPC_SOURCE[offset + 11..];
                let key = source
                    .chars()
                    .take_while(char::is_ascii_alphanumeric)
                    .collect::<String>();
                ipc[&key].clone()
            })
            .chain([
                ipc["backupRestoreRelaunch"].clone(),
                // Rust replaces Electron's synchronous webUtils path lookup with
                // an explicit native multi-file picker; no old IPC handler exists.
                ipc["workspacePickFiles"].clone(),
                // Remote-machine administration stays desktop-only; authenticated
                // Web RPC explicitly allowlists only the panes/list operations.
                ipc["remoteMachinesList"].clone(),
                ipc["remoteMachineAdd"].clone(),
                ipc["remoteMachineRemove"].clone(),
                ipc["remoteTerminalsList"].clone(),
                ipc["remoteTerminalOpen"].clone(),
                ipc["remoteTerminalAttach"].clone(),
                ipc["remoteTerminalWrite"].clone(),
                ipc["remoteTerminalResize"].clone(),
                ipc["remoteTerminalDetach"].clone(),
                ipc["remoteTerminalClose"].clone(),
                // Embedded company-PC hosting is likewise desktop-only.
                ipc["remoteHostStatus"].clone(),
                ipc["remoteHostStart"].clone(),
                ipc["remoteHostStop"].clone(),
                ipc["remoteHostPair"].clone(),
            ])
            .collect::<BTreeSet<_>>();
        let rust = COMMANDS
            .iter()
            .map(|command| command.name.to_owned())
            .collect::<BTreeSet<_>>();

        assert_eq!(COMMANDS.len(), 169);
        assert_eq!(rust, adapter, "Rust must match every Tauri adapter call");
        assert_eq!(rust, original, "Rust must match every Electron handler");
    }

    #[test]
    fn command_surface_matches_every_adapter_event_without_exposing_internal_events() {
        let ipc = ipc_map();
        let adapter = adapter_references(false)
            .into_iter()
            .map(|key| ipc[&key].clone())
            .collect::<BTreeSet<_>>();
        let rust = FORWARDED_EVENTS
            .iter()
            .map(|channel| channel.renderer_name().unwrap().as_str().to_owned())
            .collect::<BTreeSet<_>>();
        assert_eq!(FORWARDED_EVENTS.len(), 13);
        let expected = rust
            .into_iter()
            .chain([
                ipc["remoteMachineStatus"].clone(),
                ipc["remoteTerminalOutput"].clone(),
                ipc["remoteTerminalState"].clone(),
                ipc["remoteTerminalOpened"].clone(),
            ])
            .collect::<BTreeSet<_>>();
        assert_eq!(expected, adapter);

        let private = AppEvent {
            channel: EventChannel::ColdStartTiming,
            payload: json!({"spawnMs":12}),
        };
        assert_eq!(public_event(&private), None);
        let public = AppEvent {
            channel: EventChannel::TerminalData,
            payload: json!({"terminalId":"terminal-1","data":"hello"}),
        };
        assert_eq!(public_event(&public).unwrap().as_str(), "terminal:data");
    }

    #[test]
    fn main_renderer_can_only_register_and_remove_tauri_events() {
        let capability: Value = serde_json::from_str(include_str!("../capabilities/main.json"))
            .expect("main window capability must be valid JSON");
        let permissions = capability["permissions"]
            .as_array()
            .expect("capability permissions")
            .iter()
            .map(Value::as_str)
            .collect::<Option<BTreeSet<_>>>()
            .expect("string capability permissions");
        assert!(permissions.contains("core:event:allow-listen"));
        assert!(permissions.contains("core:event:allow-unlisten"));
        assert!(!permissions.contains("core:event:allow-emit"));
    }

    #[tokio::test]
    async fn command_surface_forwards_bus_payloads_through_the_tauri_runtime() {
        let app = tauri::test::mock_app();
        let bus = AppEventBus::default();
        install_event_forwarding(app.handle(), &bus);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        app.listen_any("terminal:data", move |event| {
            let _ = sender.send(event.payload().to_owned());
        });
        let payload = json!({"terminalId":"terminal-1","data":"繁體中文 🦀","revision":7});

        assert_eq!(bus.emit(EventChannel::TerminalData, payload.clone()), 1);
        let emitted = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
            .await
            .expect("Tauri event forwarding timed out")
            .expect("Tauri event listener dropped");
        assert_eq!(serde_json::from_str::<Value>(&emitted).unwrap(), payload);
    }

    #[test]
    fn command_surface_invokes_renamed_commands_through_the_tauri_ipc_runtime() {
        let router = CommandRouter::default();
        router
            .register("settings:get", |_input| async {
                Ok(json!({"locale":"zh-TW"}))
            })
            .unwrap();
        let app = tauri::test::mock_builder()
            .manage(router)
            .invoke_handler(invoke_handler())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let request = |command: &str, body: Value| tauri::webview::InvokeRequest {
            cmd: command.to_owned(),
            callback: tauri::ipc::CallbackFn(0),
            error: tauri::ipc::CallbackFn(1),
            url: if cfg!(windows) {
                "http://tauri.localhost"
            } else {
                "tauri://localhost"
            }
            .parse()
            .unwrap(),
            body: tauri::ipc::InvokeBody::Json(body),
            headers: Default::default(),
            invoke_key: tauri::test::INVOKE_KEY.to_owned(),
        };

        tauri::test::assert_ipc_response(
            &webview,
            request("settings:get", json!({})),
            Ok::<Value, Value>(json!({"locale":"zh-TW"})),
        );
        tauri::test::assert_ipc_response(
            &webview,
            request("conversations:events", json!({})),
            Err::<Value, Value>(json!({
                "error": {
                    "code": "INVALID_COMMAND_ARGUMENTS",
                    "message": "Invalid desktop command arguments.",
                    "details": {"field":"conversationId","expected":"non-empty string"}
                }
            })),
        );
    }

    #[test]
    fn command_surface_has_unique_valid_wire_names_and_argument_shapes() {
        let unique = COMMANDS
            .iter()
            .map(|command| command.name)
            .collect::<BTreeSet<_>>();
        assert_eq!(unique.len(), COMMANDS.len());
        for command in COMMANDS {
            assert_eq!(InvokeName::new(command.name).as_str(), command.name);
            let arguments = command
                .arguments
                .iter()
                .map(|argument| argument.name)
                .collect::<BTreeSet<_>>();
            assert_eq!(arguments.len(), command.arguments.len());
        }
        assert!(command_spec("not-a-command").is_none());
        let _ = invoke_handler::<tauri::Wry>();
    }

    #[tokio::test]
    async fn command_surface_rejects_unknown_commands_and_unregistered_handlers() {
        let router = CommandRouter::default();
        let unknown = router
            .invoke("arbitrary:command", json!({}))
            .await
            .unwrap_err();
        assert_eq!(unknown.error.code, "COMMAND_NOT_ALLOWED");
        assert!(!unknown.error.message.contains("arbitrary:command"));

        let unavailable = router.invoke("app:bootstrap", json!({})).await.unwrap_err();
        assert_eq!(unavailable.error.code, "COMMAND_UNAVAILABLE");
    }

    #[tokio::test]
    async fn command_surface_shutdown_rejects_then_unregisters_renderer_work() {
        let router = CommandRouter::default();
        router
            .register("settings:get", |_input| async { Ok(Value::Null) })
            .unwrap();
        router.shutdown();
        let error = router.invoke("settings:get", json!({})).await.unwrap_err();
        assert_eq!(error.error.code, "APP_SHUTTING_DOWN");
        let error = router.prepare_restore().await.unwrap_err();
        assert_eq!(error.error.code, "APP_SHUTTING_DOWN");
        router.finish_shutdown();
        let error = router.invoke("settings:get", json!({})).await.unwrap_err();
        assert_eq!(error.error.code, "COMMAND_UNAVAILABLE");
    }

    #[tokio::test]
    async fn command_surface_validates_required_optional_and_unknown_arguments() {
        let router = CommandRouter::default();
        for invalid in [
            json!(null),
            json!([]),
            json!({"conversationId":"conversation-1"}),
            json!({"input":null}),
            json!({"input":"not-an-object"}),
            json!({"input":{},"unexpected":"do-not-forward"}),
        ] {
            let error = router.invoke("search:global", invalid).await.unwrap_err();
            assert_eq!(error.error.code, "INVALID_COMMAND_ARGUMENTS");
            assert_eq!(error.error.message, "Invalid desktop command arguments.");
        }

        for invalid in [
            json!({}),
            json!({"conversationId":""}),
            json!({"conversationId":42}),
        ] {
            let error = router
                .invoke("conversations:events", invalid)
                .await
                .unwrap_err();
            assert_eq!(error.error.code, "INVALID_COMMAND_ARGUMENTS");
        }

        for valid in [
            json!({}),
            json!({"input":null}),
            json!({"input":{"force":true}}),
        ] {
            let error = router.invoke("providers:refresh", valid).await.unwrap_err();
            assert_eq!(error.error.code, "COMMAND_UNAVAILABLE");
        }
    }

    #[tokio::test]
    async fn command_surface_dispatches_valid_input_and_preserves_typed_results() {
        let router = CommandRouter::default();
        assert_eq!(
            router
                .register("settings:get", |_input| async {
                    Ok(json!({"locale":"zh-TW","terminal":{"fontSize":14}}))
                })
                .unwrap(),
            ()
        );
        let value = router.invoke("settings:get", json!({})).await.unwrap();
        assert_eq!(value["locale"], "zh-TW");
        assert_eq!(value["terminal"]["fontSize"], 14);

        let duplicate = router
            .register("settings:get", |_input| async { Ok(Value::Null) })
            .unwrap_err();
        assert_eq!(duplicate.error.code, "COMMAND_ALREADY_REGISTERED");
        let unlisted = router
            .register("arbitrary:command", |_input| async { Ok(Value::Null) })
            .unwrap_err();
        assert_eq!(unlisted.error.code, "COMMAND_NOT_ALLOWED");
    }
}
