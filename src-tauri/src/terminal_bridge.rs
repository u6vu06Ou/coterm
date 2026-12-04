//! Desktop terminal commands, renderer events, and the shared SQLite ledger.
//!
//! Output is sent to subscribed renderers immediately. A separate worker batches
//! ledger writes after 250ms idle, 1s of continuous output, or 256K UTF-16 units;
//! reconnect snapshots always come from the live PTY's bounded scrollback.

use std::{
    collections::btree_map::BTreeMap,
    collections::{HashMap, VecDeque, hash_map::Entry},
    sync::{
        Arc, Mutex, MutexGuard, Weak,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use coterm_contracts::{
    ErrorEnvelope,
    dto::{NormalizedEvent, PtyState, ShellProfile, TerminalCreateInput, TerminalStatus},
};
use coterm_core::{
    AgentApiTerminalHost, AgentMailbox, AppEventBus, ApprovalSignal, AttentionCenter,
    DockSessionManager, EventChannel, MailboxBindings, MailboxTerminalContext,
    ProjectLifecycleHost, RestoredPane, SessionWaitCoordinator, TerminalHandoffDataSource,
    TerminalHandoffExplanation, TerminalHandoffLastCommand, TerminalHandoffTranscript,
    TerminalHandoffTranscriptMessage, WorkspaceOperations, WorkspaceResult, WorktreeManager,
    WorktreeTerminalHost, broker_terminal_state, provider_terminal_state,
};
use coterm_providers::{
    agent_launch::LaunchDialect, agent_shims::prepend_agent_launcher_dir,
    cot_shims::ensure_cot_shims,
};
use coterm_security::{PathPolicyOptions, assert_allowed_path};

use crate::pty_geometry::{ClaimDecision, GeometryArbiter, Grid, clamp_claim};
use coterm_storage::{
    AppendTerminalEventInput, Repository, StorageError, TerminalEventType, TerminalPaneSnapshot,
    TerminalWorkspaceLayout, TerminalWorkspaceSplit,
};
use coterm_terminal::{
    PtyError, PtyEvent, PtyManager, SessionBinding, SessionStatus, TerminalCommandResult,
    TerminalTranscript, TerminalTranscriptQuery, TerminalTranscriptService, TranscriptRole,
    session_id_from_file,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::{
    CommandRouter, provider_commands::NativeAgentLaunchProvider,
    terminal_read_aloud::TerminalReadAloud,
};

const OUTPUT_FLUSH_IDLE: Duration = Duration::from_millis(250);
const OUTPUT_FLUSH_MAX_AGE: Duration = Duration::from_secs(1);
const OUTPUT_FLUSH_SIZE_UTF16: usize = 256 * 1024;
const OUTPUT_POLL: Duration = Duration::from_millis(32);
const OUTPUT_LEDGER_TEXT_UTF16: usize = 8_000;
const OUTPUT_LEDGER_SUMMARY_UTF16: usize = 200;
const MUTATION_TTL: Duration = Duration::from_secs(5 * 60);
const MUTATION_CAP: usize = 1_000;

type SharedRepository = Arc<Mutex<Repository>>;
type TerminalResult<T> = Result<T, ErrorEnvelope>;

#[derive(Debug)]
enum TerminalError {
    InvalidInput(&'static str),
    MutationConflict,
    Path(coterm_security::PathPolicyError),
    Storage(StorageError),
    Pty(PtyError),
    RepositoryUnavailable,
}

impl From<StorageError> for TerminalError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<PtyError> for TerminalError {
    fn from(error: PtyError) -> Self {
        Self::Pty(error)
    }
}

impl From<coterm_security::PathPolicyError> for TerminalError {
    fn from(error: coterm_security::PathPolicyError) -> Self {
        Self::Path(error)
    }
}

trait IntoTerminalResult<T> {
    fn terminal(self) -> TerminalResult<T>;
}

impl<T> IntoTerminalResult<T> for Result<T, StorageError> {
    fn terminal(self) -> TerminalResult<T> {
        self.map_err(|error| TerminalError::Storage(error).into())
    }
}

impl<T> IntoTerminalResult<T> for Result<T, PtyError> {
    fn terminal(self) -> TerminalResult<T> {
        self.map_err(|error| TerminalError::Pty(error).into())
    }
}

impl<T> IntoTerminalResult<T> for Result<T, coterm_security::PathPolicyError> {
    fn terminal(self) -> TerminalResult<T> {
        self.map_err(|error| TerminalError::Path(error).into())
    }
}

impl<T> IntoTerminalResult<T> for Result<T, TerminalError> {
    fn terminal(self) -> TerminalResult<T> {
        self.map_err(Into::into)
    }
}

impl From<TerminalError> for ErrorEnvelope {
    fn from(error: TerminalError) -> Self {
        let (code, message) = match error {
            TerminalError::InvalidInput(message) => ("INVALID_TERMINAL_INPUT", message.to_owned()),
            TerminalError::MutationConflict => (
                "TERMINAL_MUTATION_CONFLICT",
                "The terminal mutation ID was already used for different input.".to_owned(),
            ),
            TerminalError::Path(error) => ("TERMINAL_PATH_NOT_ALLOWED", error.to_string()),
            TerminalError::Storage(error) => ("TERMINAL_STORAGE_ERROR", error.to_string()),
            TerminalError::Pty(PtyError::TerminalNotFound) => {
                ("TERMINAL_NOT_FOUND", "Terminal not found.".to_owned())
            }
            TerminalError::Pty(PtyError::TerminalExited) => {
                ("TERMINAL_EXITED", "Terminal has exited.".to_owned())
            }
            TerminalError::Pty(PtyError::ShellUnavailable(message)) => {
                ("TERMINAL_SHELL_UNAVAILABLE", message)
            }
            TerminalError::Pty(PtyError::SpawnFailed(message)) => {
                ("TERMINAL_SPAWN_FAILED", message)
            }
            TerminalError::Pty(error) => ("TERMINAL_IO_ERROR", error.to_string()),
            TerminalError::RepositoryUnavailable => (
                "TERMINAL_STORAGE_ERROR",
                "The workspace repository is unavailable.".to_owned(),
            ),
        };
        Self::new(code, message)
    }
}

#[derive(Clone)]
struct TerminalEventWorker {
    shutdown: tokio::sync::watch::Sender<bool>,
    join: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
}

impl TerminalEventWorker {
    fn shutdown(&self) {
        let _ = self.shutdown.send(true);
        if let Ok(mut handle) = self.join.lock()
            && let Some(handle) = handle.take()
            && handle.join().is_err()
        {
            tracing::warn!(
                target = "coterm::terminal",
                "The terminal ledger worker exited unexpectedly"
            );
        }
    }
}

struct TerminalMailboxBindings {
    // The PTY screen hook owns the mailbox; a weak back-reference avoids a
    // manager -> mailbox -> manager lifetime cycle.
    terminals: Weak<PtyManager>,
}

impl MailboxBindings for TerminalMailboxBindings {
    fn get_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.terminals
            .upgrade()
            .and_then(|terminals| terminals.get_pty_state(terminal_id))
    }

    fn get_context(&self, terminal_id: &str) -> Option<MailboxTerminalContext> {
        self.terminals
            .upgrade()
            .and_then(|terminals| terminals.get(terminal_id))
            .map(|info| MailboxTerminalContext {
                agent_profile: info.agent_profile,
                cwd: info.cwd,
                project_id: info.project_id,
            })
    }

    fn get_screen_rule_id(&self, terminal_id: &str) -> Option<String> {
        self.terminals
            .upgrade()
            .and_then(|terminals| terminals.get_screen_rule_id(terminal_id))
    }

    fn screen_text(&self, terminal_id: &str) -> Option<String> {
        self.terminals
            .upgrade()
            .and_then(|terminals| terminals.get_screen_snapshot(terminal_id))
    }

    fn assign_agent(
        &self,
        terminal_id: &str,
        agent_profile: &str,
        handle: &str,
    ) -> Result<(), String> {
        let terminals = self
            .terminals
            .upgrade()
            .ok_or_else(|| "terminal manager unavailable".to_owned())?;
        terminals
            .mark_agent(terminal_id, agent_profile)
            .map_err(|error| error.to_string())?;
        terminals
            .set_agent_handle(terminal_id, handle)
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    fn deliver(&self, terminal_id: &str, data: &str) -> bool {
        self.terminals.upgrade().is_some_and(|terminals| {
            terminals
                .write_with_source(terminal_id, data, false)
                .is_ok()
        })
    }
}

fn file_agent_mail_pair_attention(
    terminals: &Weak<PtyManager>,
    attention: &AttentionCenter,
    a: &str,
    b: &str,
) {
    let Some(terminals) = terminals.upgrade() else {
        return;
    };
    for terminal_id in [a, b] {
        if let Some(info) = terminals.get(terminal_id)
            && let Err(error) = attention.file_external(terminal_id, &info.project_id)
        {
            tracing::warn!(
                target = "coterm::terminal",
                %error,
                "Failed to file agent-mail loop attention"
            );
        }
    }
}

#[derive(Clone)]
pub struct TerminalBridge {
    terminals: Arc<PtyManager>,
    repository: SharedRepository,
    user_data_path: Arc<std::path::Path>,
    events: AppEventBus,
    mutations: Arc<Mutex<MutationRecords>>,
    creation_order: Arc<Mutex<Vec<String>>>,
    dock: DockSessionManager,
    attention: AttentionCenter,
    session_wait: Arc<SessionWaitCoordinator>,
    transcripts: Arc<Mutex<TerminalTranscriptService>>,
    event_worker: TerminalEventWorker,
    workspace: WorkspaceOperations,
    workspace_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    agent_mailbox: Arc<AgentMailbox>,
    cot_launcher_dir: Option<std::path::PathBuf>,
    agent_launch_provider: Arc<Mutex<Option<Weak<NativeAgentLaunchProvider>>>>,
    inherited_path: Option<String>,
    shutdown_started: Arc<AtomicBool>,
    read_aloud: TerminalReadAloud,
    geometry: GeometryArbiter,
}

impl TerminalBridge {
    pub fn new(workspace: &WorkspaceOperations, events: AppEventBus) -> TerminalResult<Self> {
        Self::with_manager(workspace, events, PtyManager::new())
    }

    pub fn with_manager(
        workspace: &WorkspaceOperations,
        events: AppEventBus,
        terminals: PtyManager,
    ) -> TerminalResult<Self> {
        let inherited_path = terminals.inherited_path().map(ToOwned::to_owned);
        let terminals = Arc::new(terminals);
        let cot_launcher_dir = match ensure_cot_shims(workspace.user_data_path()) {
            Ok(dir) => Some(dir),
            Err(error) => {
                // Launcher generation is best-effort in Electron too; a read-only
                // or full user-data volume must not prevent terminal startup.
                tracing::warn!(
                    target = "coterm::providers",
                    %error,
                    "Agent mail CLI launchers could not be refreshed"
                );
                None
            }
        };
        let wait_terminals = Arc::clone(&terminals);
        let session_wait = Arc::new(SessionWaitCoordinator::new(move |terminal_id| {
            wait_terminals.pty_state(terminal_id)
        }));
        let repository = workspace.repository_handle();
        let receiver = terminals.subscribe();
        let dock = workspace.dock_session();
        let attention = AttentionCenter::new(workspace.user_data_path(), events.clone());
        let weak_terminals = Arc::downgrade(&terminals);
        let pair_attention = attention.clone();
        let pair_terminals = weak_terminals.clone();
        let agent_mailbox = Arc::new(AgentMailbox::with_pair_paused_callback(move |a, b| {
            file_agent_mail_pair_attention(&pair_terminals, &pair_attention, a, b);
        }));
        agent_mailbox.bind(Arc::new(TerminalMailboxBindings {
            terminals: weak_terminals.clone(),
        }));
        agent_mailbox.set_session_wait(session_wait.clone());
        let detected_mailbox = Arc::clone(&agent_mailbox);
        terminals.on_detected_agent(move |terminal_id, agent_profile| {
            let Some(terminals) = weak_terminals.upgrade() else {
                return;
            };
            if let Some(handle) = detected_mailbox.on_marked_agent(terminal_id, agent_profile) {
                let _ = terminals.set_agent_handle(terminal_id, &handle);
            }
        });
        let screen_mailbox = Arc::clone(&agent_mailbox);
        terminals.on_screen_candidate(move |terminal_id| {
            // A picker can open or close while the canonical state remains
            // waiting_input, so delivery reevaluation follows every candidate.
            screen_mailbox.refresh(terminal_id);
        });
        let event_worker = spawn_event_worker(
            receiver,
            Arc::clone(&repository),
            events.clone(),
            dock.clone(),
            attention.clone(),
            session_wait.clone(),
            Arc::clone(&agent_mailbox),
        )?;
        let transcripts = Arc::new(Mutex::new(TerminalTranscriptService::with_defaults()));
        spawn_session_snapshot_worker(
            &terminals,
            &transcripts,
            &dock,
            event_worker.shutdown.subscribe(),
        );
        Ok(Self {
            terminals,
            repository,
            user_data_path: Arc::from(workspace.user_data_path()),
            events,
            mutations: Arc::new(Mutex::new(MutationRecords::default())),
            creation_order: Arc::new(Mutex::new(Vec::new())),
            dock,
            attention,
            session_wait,
            transcripts,
            event_worker,
            workspace: workspace.clone(),
            workspace_locks: Arc::new(Mutex::new(HashMap::new())),
            agent_mailbox,
            cot_launcher_dir,
            agent_launch_provider: Arc::new(Mutex::new(None)),
            inherited_path,
            shutdown_started: Arc::new(AtomicBool::new(false)),
            read_aloud: TerminalReadAloud::new(),
            geometry: GeometryArbiter::default(),
        })
    }

    /// The provider stays owned by AgentApiDesktopHost. A weak reference keeps
    /// backup/restore shutdown acyclic while giving every new PTY the current
    /// generated launcher directory without modifying process-global PATH.
    /// Lets web geometry claims see whether the desktop window is in use
    /// (visible and focused) right now; see `pty_geometry`.
    pub fn set_desktop_active_probe(&self, probe: impl Fn() -> bool + Send + Sync + 'static) {
        self.geometry.set_desktop_active_probe(probe);
    }

    pub fn set_agent_launch_provider(&self, provider: Weak<NativeAgentLaunchProvider>) {
        *self
            .agent_launch_provider
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(provider);
    }

    pub(crate) fn subscribe_pty_events(&self) -> std::sync::mpsc::Receiver<PtyEvent> {
        self.terminals.subscribe()
    }

    pub(crate) fn terminal_info(
        &self,
        terminal_id: &str,
    ) -> Option<coterm_contracts::dto::TerminalInfo> {
        self.terminals.get(terminal_id)
    }

    pub(crate) fn read_aloud_scrollback_tail(
        &self,
        terminal_id: &str,
        max_chars: usize,
    ) -> Option<String> {
        self.terminals.get_scrollback_tail(terminal_id, max_chars)
    }

    pub(crate) async fn read_aloud(&self, input: Value) -> Value {
        self.read_aloud.request(self, input).await
    }

    #[cfg(test)]
    pub(crate) fn read_aloud_coordinator(&self) -> TerminalReadAloud {
        self.read_aloud.clone()
    }

    #[cfg(test)]
    pub(crate) fn replace_transcripts_for_read_aloud_test(&self, home: &std::path::Path) {
        *self.transcripts.lock().unwrap() = TerminalTranscriptService::new(
            home.join(".claude/projects"),
            home.join(".codex/sessions"),
        );
    }

    pub(crate) fn last_human_submit_at(&self, terminal_id: &str) -> Option<String> {
        self.terminals.get_last_human_submit_at(terminal_id)
    }

    pub(crate) fn selected_terminal_id(&self) -> Option<String> {
        self.dock
            .layout()
            .ok()
            .and_then(|layout| layout.selected_terminal_id)
    }

    async fn create_terminal(
        &self,
        mut input: TerminalCreateInput,
    ) -> TerminalResult<coterm_contracts::dto::TerminalInfo> {
        validate_create_input(&input)?;
        let project = {
            let repository = self.repository()?;
            repository
                .get_project(&input.project_id)
                .terminal()?
                .ok_or(StorageError::NotFound("Project not found."))
                .terminal()?
        };
        let cwd = assert_allowed_path(
            &input.cwd,
            &PathPolicyOptions::new([
                std::path::PathBuf::from(project.workspace_path),
                self.user_data_path.to_path_buf(),
                std::env::temp_dir(),
            ]),
        )
        .await
        .terminal()?;
        input.cwd = cwd.to_string_lossy().into_owned();
        let launch_profile = input
            .is_agent
            .then(|| input.agent_profile.clone())
            .flatten();
        let mut spawned_terminal_id = None;
        let created =
            self.terminals
                .create_with_spawn_identity(input, |terminal_id| {
                    spawned_terminal_id = Some(terminal_id.to_owned());
                    let identity = self
                        .agent_mailbox
                        .on_spawn(terminal_id, launch_profile.as_deref());
                    let mut environment = identity.env.into_iter().collect::<BTreeMap<_, _>>();
                    let agent_launcher_dir =
                        self.agent_launch_provider
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .as_ref()
                            .and_then(Weak::upgrade)
                            .and_then(|provider| {
                                self.workspace.get_settings().ok().and_then(|settings| {
                                    provider.launcher_dir_for_settings(&settings)
                                })
                            });
                    let launcher_dir = agent_launcher_dir
                        .as_ref()
                        .or(self.cot_launcher_dir.as_ref());
                    if let Some(dir) = launcher_dir {
                        match prepend_agent_launcher_dir(dir, self.inherited_path.as_deref()) {
                            Ok(path) => {
                                environment.insert("PATH".to_owned(), path);
                            }
                            Err(error) => {
                                tracing::warn!(
                                    target = "coterm::providers",
                                    %error,
                                    "Agent launcher directory could not join child PATH"
                                );
                            }
                        }
                    }
                    (environment, identity.handle)
                });
        let info = match created {
            Ok(info) => info,
            Err(error) => {
                if let Some(terminal_id) = spawned_terminal_id {
                    self.agent_mailbox.release(&terminal_id);
                }
                return Err(TerminalError::Pty(error).into());
            }
        };
        self.creation_order
            .lock()
            .map_err(|_| TerminalError::InvalidInput("The terminal registry is unavailable."))
            .terminal()?
            .push(info.id.clone());

        let project_ids = {
            let mut repository = self.repository()?;
            append_terminal_event(
                &mut repository,
                AppendTerminalEventInput {
                    project_id: info.project_id.clone(),
                    terminal_id: info.id.clone(),
                    event_type: TerminalEventType::SessionStarted,
                    summary: format!("{} started.", info.title),
                    payload: object(json!({
                        "profile": info.profile,
                        "cwd": info.cwd,
                        "isAgent": info.is_agent,
                        "agentProfile": info.agent_profile,
                    })),
                },
            )
            .terminal()?;
            repository
                .bump_project_to_top(&info.project_id)
                .terminal()?
        };
        let mut list_changed = json!({ "projectId": info.project_id });
        if let Some(project_ids) = project_ids {
            list_changed["projectIds"] = json!(project_ids);
        }
        self.events
            .emit(EventChannel::TerminalListChanged, list_changed);
        Ok(info)
    }

    pub async fn create(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalCreateInput = parse(input)?;
        value(self.create_terminal(input).await?)
    }

    pub fn write(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalWriteInput = parse(input)?;
        require_id(&input.terminal_id)?;
        if input.data.encode_utf16().count() > 1_000_000 {
            return Err(TerminalError::InvalidInput("Invalid terminal write input.").into());
        }
        if let Some(id) = &input.client_mutation_id {
            require_uuid(id)?;
        }
        let human = input.source != Some(TerminalWriteSource::Automation);
        // Per-key input has no retry identity to deduplicate. Keep the global
        // mutation lock, hash and expired-record sweep off that hot path; only
        // exactly-once automation/mobile retries pay for them.
        let mut mutations = if input.client_mutation_id.is_some() {
            Some(self.mutations.lock().map_err(|_| {
                ErrorEnvelope::new(
                    "TERMINAL_STATE_UNAVAILABLE",
                    "The terminal mutation registry is unavailable.",
                )
            })?)
        } else {
            None
        };
        let fingerprint = input
            .client_mutation_id
            .as_ref()
            .map(|_| write_fingerprint(&input, human));
        if let Some(mutations) = mutations.as_mut() {
            mutations.prune_expired();
            if let Some(id) = &input.client_mutation_id
                && let Some(previous) = mutations.fingerprint(id)
            {
                if Some(previous) == fingerprint {
                    return Ok(json!({ "status": "deduped" }));
                }
                return Err(TerminalError::MutationConflict.into());
            }
        }
        if !human && input.wait_for_shell_ready && input.data.ends_with('\r') {
            self.terminals
                .inject_command(&input.terminal_id, &self.user_data_path, &input.data, true)
                .terminal()?;
        } else if input.wait_for_shell_ready {
            self.terminals
                .write_when_shell_ready_with_source(&input.terminal_id, &input.data, human)
                .terminal()?;
        } else {
            self.terminals
                .write_with_source(&input.terminal_id, &input.data, human)
                .terminal()?;
        }
        if let (Some(id), Some(fingerprint)) = (input.client_mutation_id, fingerprint)
            && let Some(mutations) = mutations.as_mut()
        {
            mutations.record(id, fingerprint);
        }
        Ok(json!({ "status": "written" }))
    }

    /// Apply the launch-hook native session update, automatically persisting
    /// trusted worktree metadata only for a live, fully bound agent terminal.
    pub async fn set_native_session_id(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalSetNativeSessionIdInput = parse(input)?;
        require_id(&input.terminal_id)?;
        if input.native_session_id.is_empty()
            || input.native_session_id.encode_utf16().count() > 120
        {
            return Err(TerminalError::InvalidInput("Invalid native session ID.").into());
        }
        self.forget_transcript_binding(&input.terminal_id)?;
        if let Some(terminal) = self.terminals.get(&input.terminal_id)
            && let (Some(worktree_id), Some(agent_profile)) =
                (terminal.worktree_id.clone(), terminal.agent_profile.clone())
        {
            WorktreeManager::new(&self.workspace)
                .bind_session(json!({
                    "worktreeId": worktree_id,
                    "terminalId": terminal.id,
                    "nativeSessionId": input.native_session_id,
                    "agentProfile": agent_profile,
                }))
                .await
                .map_err(ErrorEnvelope::from)?;
            return Ok(Value::Null);
        }
        // Plain terminals retain the original plain metadata behavior. Unknown
        // terminal IDs remain a no-op inside PtyManager.
        self.terminals
            .set_native_session_id(&input.terminal_id, &input.native_session_id);
        Ok(Value::Null)
    }

    pub fn mark_agent(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalMarkAgentInput = parse(input)?;
        require_id(&input.terminal_id)?;
        if input.agent_profile.is_empty() || input.agent_profile.encode_utf16().count() > 80 {
            return Err(TerminalError::InvalidInput("Invalid agent profile.").into());
        }
        self.terminals
            .mark_agent(&input.terminal_id, &input.agent_profile)
            .terminal()?;
        if let Some(handle) = self
            .agent_mailbox
            .on_marked_agent(&input.terminal_id, &input.agent_profile)
        {
            self.terminals
                .set_agent_handle(&input.terminal_id, &handle)
                .terminal()?;
        }
        let info = self
            .terminals
            .get(&input.terminal_id)
            .ok_or(PtyError::TerminalNotFound)
            .terminal()?;
        self.events.emit(
            EventChannel::TerminalListChanged,
            json!({"projectId": info.project_id}),
        );
        value(info)
    }

    pub fn mark_agent_owned(&self, input: Value) -> TerminalResult<Value> {
        let input: DockSelectTileInput = parse(input)?;
        require_id(&input.terminal_id)?;
        let info = self
            .terminals
            .mark_agent_owned(&input.terminal_id)
            .terminal()?;
        self.events.emit(
            EventChannel::TerminalListChanged,
            json!({"projectId": info.project_id}),
        );
        value(info)
    }

    pub fn resize_terminal(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalResizeInput = parse(input)?;
        require_id(&input.terminal_id)?;
        if !(2..=1_000).contains(&input.cols) || !(1..=500).contains(&input.rows) {
            return Err(TerminalError::InvalidInput("Invalid terminal resize input.").into());
        }
        self.apply_resize(&input.terminal_id, input.cols, input.rows)?;
        // terminal:resize is the desktop tile's own fitted grid (web clients
        // no-op resizeTerminal and use terminal:request-geometry instead).
        self.geometry.note_desktop_assertion(
            &input.terminal_id,
            Grid {
                cols: input.cols,
                rows: input.rows,
            },
        );
        Ok(Value::Null)
    }

    fn apply_resize(&self, terminal_id: &str, cols: u16, rows: u16) -> TerminalResult<()> {
        self.terminals.resize(terminal_id, cols, rows).terminal()?;
        self.dock
            .set_pty_geometry(cols, rows)
            .map_err(ErrorEnvelope::from)?;
        Ok(())
    }

    /// A web (phone) viewer asks for the grid that fits its pane. Applied
    /// unless the desktop window is in use and owns a different grid for this
    /// terminal (`pty_geometry::decide_claim`); never recorded as a desktop
    /// assertion.
    pub fn request_geometry(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalResizeInput = parse(input)?;
        require_id(&input.terminal_id)?;
        let claim = clamp_claim(Grid {
            cols: input.cols,
            rows: input.rows,
        });
        let current = self.terminals.get(&input.terminal_id).map(|info| Grid {
            cols: info.cols,
            rows: info.rows,
        });
        if current.is_none() {
            return Ok(Value::Null);
        }
        let decision = self.geometry.decide(&input.terminal_id, claim, current);
        if decision == ClaimDecision::IgnoreDesktopActive {
            tracing::debug!(target: "coterm::terminal", ?claim, ?current, "Web geometry claim ignored while the desktop window owns the grid");
        }
        if let ClaimDecision::Apply(grid) = decision {
            self.apply_resize(&input.terminal_id, grid.cols, grid.rows)?;
        }
        Ok(Value::Null)
    }

    pub fn kill(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalIdInput = parse(input)?;
        require_id(&input.terminal_id)?;
        let project_id = self
            .terminals
            .get(&input.terminal_id)
            .map(|info| info.project_id);
        self.terminals.kill(&input.terminal_id).terminal()?;
        self.geometry.forget(&input.terminal_id);
        if let Some(project_id) = project_id {
            self.events.emit(
                EventChannel::TerminalListChanged,
                json!({ "projectId": project_id }),
            );
        }
        Ok(Value::Null)
    }

    pub fn list(&self, project_id: String) -> TerminalResult<Value> {
        require_id(&project_id)?;
        value(self.list_infos(&project_id)?)
    }

    pub fn live_cwds(&self) -> Vec<String> {
        self.terminals.live_cwds()
    }

    pub fn pty_state(&self, terminal_id: String) -> TerminalResult<Value> {
        require_id(&terminal_id)?;
        value(self.terminals.get_pty_state(&terminal_id))
    }

    pub fn apply_broker_signal(&self, signal: &ApprovalSignal) {
        if let Some(update) = broker_terminal_state(signal) {
            self.terminals
                .set_pty_state(update.terminal_id, update.state, update.source);
        }
    }

    pub fn apply_provider_event(&self, event: &NormalizedEvent) {
        if let Some(update) = provider_terminal_state(event) {
            self.terminals
                .set_pty_state(update.terminal_id, update.state, update.source);
        }
    }

    pub async fn workspace(&self, project_id: String) -> TerminalResult<Value> {
        require_id(&project_id)?;
        let project = self
            .repository()?
            .get_project(&project_id)
            .terminal()?
            .ok_or(StorageError::NotFound("Project not found."))
            .terminal()?;
        let lock = self.workspace_lock(&project_id)?;
        let _guard = lock.lock().await;
        let persisted = self
            .repository()?
            .load_terminal_workspace(&project_id)
            .terminal()?;
        let mut live = self.list_infos(&project_id)?;
        let mut restored = false;
        let mut restored_scrollback = HashMap::<String, String>::new();
        if live.is_empty()
            && let Some(stored) = &persisted
            && !stored.panes.is_empty()
        {
            for pane in &stored.panes {
                let cwd = assert_allowed_path(
                    &pane.cwd,
                    &PathPolicyOptions::new([
                        std::path::PathBuf::from(&project.workspace_path),
                        self.user_data_path.to_path_buf(),
                        std::env::temp_dir(),
                    ]),
                )
                .await;
                let Ok(cwd) = cwd else {
                    continue;
                };
                let input = TerminalCreateInput {
                    project_id: project_id.clone(),
                    profile: pane.profile,
                    cwd: cwd.to_string_lossy().into_owned(),
                    title: Some(pane.title.clone()),
                    is_agent: pane.is_agent,
                    agent_profile: pane.agent_profile.clone(),
                    agent_env: None,
                    worktree_id: None,
                    label: None,
                };
                match self.create_terminal(input).await {
                    Ok(info) => {
                        restored = true;
                        restored_scrollback.insert(
                            info.id.clone(),
                            format!(
                                "{}\r\n\x1b[33m[Coterm] Previous process ended; a new shell was restored.\x1b[0m\r\n",
                                pane.scrollback
                            ),
                        );
                    }
                    Err(error) => {
                        tracing::warn!(
                            target = "coterm::terminal",
                            code = %error.error.code,
                            "Skipped a persisted terminal pane that could not be restored"
                        );
                    }
                }
            }
            live = self.list_infos(&project_id)?;
        }
        let snapshots = self.terminals.snapshots(&project_id);
        let scrollback = snapshots
            .iter()
            .map(|snapshot| {
                let text = restored_scrollback
                    .get(&snapshot.info.id)
                    .cloned()
                    .unwrap_or_else(|| snapshot.scrollback.clone());
                (snapshot.info.id.clone(), json!(text))
            })
            .collect::<Map<_, _>>();
        let revisions = snapshots
            .iter()
            .map(|snapshot| {
                (
                    snapshot.info.id.clone(),
                    json!(if restored { 0 } else { snapshot.revision }),
                )
            })
            .collect::<Map<_, _>>();
        let stored_layout = persisted.map(|stored| stored.layout);
        let split = if live.len() < 2 {
            TerminalWorkspaceSplit::Single
        } else {
            stored_layout
                .as_ref()
                .map(|layout| layout.split)
                .unwrap_or(TerminalWorkspaceSplit::Vertical)
        };
        let selected = |index: Option<i64>| {
            index
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| live.get(index))
                .map(|terminal| terminal.id.clone())
        };
        Ok(json!({
            "terminals": live,
            "split": split,
            "activeId": selected(stored_layout.as_ref().and_then(|layout| layout.active_index))
                .or_else(|| live.first().map(|terminal| terminal.id.clone())),
            "secondaryId": selected(stored_layout.and_then(|layout| layout.secondary_index)),
            "scrollback": scrollback,
            "scrollbackRevision": revisions,
            "restored": restored,
        }))
    }

    pub async fn save_workspace(&self, input: Value) -> TerminalResult<Value> {
        let input: TerminalWorkspaceSaveInput = parse(input)?;
        require_id(&input.project_id)?;
        if input.terminal_ids.len() > 8
            || input
                .terminal_ids
                .iter()
                .any(|id| Uuid::parse_str(id).is_err())
        {
            return Err(TerminalError::InvalidInput("Invalid terminal workspace.").into());
        }
        let lock = self.workspace_lock(&input.project_id)?;
        let _guard = lock.lock().await;
        let snapshots = self.terminals.snapshots(&input.project_id);
        let panes = input
            .terminal_ids
            .iter()
            .filter_map(|id| snapshots.iter().find(|snapshot| &snapshot.info.id == id))
            .map(|snapshot| TerminalPaneSnapshot {
                id: snapshot.info.id.clone(),
                profile: snapshot.info.profile,
                title: snapshot.info.title.clone(),
                cwd: snapshot.info.cwd.clone(),
                cols: u32::from(snapshot.info.cols),
                rows: u32::from(snapshot.info.rows),
                scrollback: snapshot.scrollback.clone(),
                started_at: Some(snapshot.info.started_at.clone()),
                closed_at: snapshot.info.closed_at.clone(),
                last_exit_code: snapshot.info.last_exit_code.map(i64::from),
                is_agent: snapshot.info.is_agent,
                agent_profile: snapshot.info.agent_profile.clone(),
            })
            .collect::<Vec<_>>();
        let index = |selected: Option<&String>| {
            selected.map(|selected| {
                input
                    .terminal_ids
                    .iter()
                    .position(|id| id == selected)
                    .map_or(-1, |index| index as i64)
            })
        };
        self.repository()?
            .save_terminal_workspace(
                &input.project_id,
                &TerminalWorkspaceLayout {
                    split: input.split,
                    active_index: index(input.active_id.as_ref()),
                    secondary_index: index(input.secondary_id.as_ref()),
                },
                &panes,
            )
            .terminal()?;
        Ok(Value::Null)
    }

    fn workspace_lock(&self, project_id: &str) -> TerminalResult<Arc<tokio::sync::Mutex<()>>> {
        let mut locks = self.workspace_locks.lock().map_err(|_| {
            ErrorEnvelope::new(
                "TERMINAL_STATE_UNAVAILABLE",
                "Workspace restore is unavailable.",
            )
        })?;
        Ok(Arc::clone(locks.entry(project_id.to_owned()).or_default()))
    }

    pub async fn restore_global_session(&self) -> TerminalResult<Value> {
        if self.workspace.get_settings().map_err(ErrorEnvelope::from)?["restoreSessionOnLaunch"]
            .as_bool()
            != Some(true)
        {
            self.dock.discard_restore().map_err(ErrorEnvelope::from)?;
            return Ok(json!({ "requested": 0, "restored": 0, "relaunched": 0 }));
        }
        let Some(batch) = self.dock.claim_restore().map_err(ErrorEnvelope::from)? else {
            return Ok(json!({ "requested": 0, "restored": 0, "relaunched": 0 }));
        };
        let mut restored_panes = Vec::with_capacity(batch.panes.len());
        for pane in &batch.panes {
            restored_panes.push(self.restore_global_pane(pane).await);
        }
        let relaunched = restored_panes
            .iter()
            .flatten()
            .filter(|(_, relaunched)| *relaunched)
            .count();
        let replacements = restored_panes
            .iter()
            .map(|restored| restored.as_ref().map(|(info, _)| info.clone()))
            .collect::<Vec<_>>();
        let requested = batch.panes.len();
        let layout = self
            .dock
            .finish_restore(&batch, &replacements)
            .map_err(ErrorEnvelope::from)?;
        // A user can open a tile while restoration is in flight. Never clobber
        // it, and never leak spawned processes from the losing restore batch.
        for info in replacements.iter().flatten() {
            if layout.tiles.iter().any(|tile| tile.terminal_id == info.id) {
                self.reconcile_dock_terminal(&info.id)?;
            } else {
                let _ = self.terminals.kill(&info.id);
            }
        }
        Ok(json!({
            "requested": requested,
            "restored": self.dock.layout().map_err(ErrorEnvelope::from)?.tiles.len(),
            "relaunched": relaunched
        }))
    }

    fn reconcile_dock_terminal(&self, terminal_id: &str) -> TerminalResult<()> {
        if self.terminals.get(terminal_id).is_none() {
            self.dock
                .handle_terminal_exit(terminal_id)
                .map_err(ErrorEnvelope::from)?;
        }
        Ok(())
    }

    async fn restore_global_pane(
        &self,
        pane: &RestoredPane,
    ) -> Option<(coterm_contracts::dto::TerminalInfo, bool)> {
        let project = self
            .repository()
            .ok()?
            .get_project(&pane.project_id)
            .ok()??;
        let mut input = pane.create_input();
        // Rebind only a still-active sandbox belonging to the same project. If
        // it was closed, deleted, moved, or escaped its root, preserve the pane
        // as a plain shell at its recorded/project cwd instead of dropping it.
        if let Some(worktree_id) = input.worktree_id.clone() {
            match WorktreeManager::new(&self.workspace)
                .active_worktree_path(&input.project_id, &worktree_id)
                .await
            {
                Ok(cwd) => input.cwd = cwd,
                Err(_) => input.worktree_id = None,
            }
        }
        let first = self.create_terminal(input.clone()).await;
        let info = match first {
            Ok(info) => info,
            Err(error)
                if error.error.code == "TERMINAL_PATH_NOT_ALLOWED"
                    && input.cwd != project.workspace_path =>
            {
                input.cwd = project.workspace_path;
                self.create_terminal(input).await.ok()?
            }
            Err(_) => return None,
        };
        let Some(agent_profile) = pane
            .is_agent
            .then_some(pane.agent_profile.as_deref())
            .flatten()
        else {
            return Some((info, false));
        };

        // Bind identity before building/writing so transcript lookup sees the
        // resumed agent immediately, including unsupported no-command panes.
        if let Some(session_id) = pane.native_session_id.as_deref() {
            // Cold restore rehydrates trusted snapshot metadata directly. Do
            // not route it through interactive worktree binding or modify the
            // worktree ledger as a side effect of starting the application.
            if let Err(error) = self.forget_transcript_binding(&info.id) {
                tracing::warn!(
                    target = "coterm::session",
                    code = "sessionRestore.bind_failed",
                    reason = error.error.code,
                    "Could not reset the restored transcript binding"
                );
            }
            self.terminals.set_native_session_id(&info.id, session_id);
        }
        let info = self.terminals.get(&info.id).unwrap_or(info);
        let dialect = match pane.profile {
            ShellProfile::Powershell | ShellProfile::Cmd | ShellProfile::Pwsh => {
                LaunchDialect::PowerShell
            }
            ShellProfile::Wsl | ShellProfile::Zsh | ShellProfile::Bash => LaunchDialect::Posix,
        };
        let command = self
            .agent_launch_provider
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .and_then(Weak::upgrade)
            .and_then(|provider| {
                let settings = self.workspace.get_settings().ok()?;
                match provider.resume_command(
                    agent_profile,
                    &self
                        .terminals
                        .get_live_cwd(&info.id)
                        .unwrap_or(info.cwd.clone()),
                    pane.native_session_id.as_deref(),
                    &settings,
                    dialect,
                ) {
                    Ok(command) => command,
                    Err(_) => {
                        tracing::warn!(
                            target = "coterm::session",
                            code = "sessionRestore.relaunch.invalid_profile",
                            "Restored agent profile could not produce a trusted launch command"
                        );
                        None
                    }
                }
            });
        let Some(command) = command else {
            return Some((info, false));
        };
        if let Err(error) = self.terminals.inject_command(
            &info.id,
            &self.user_data_path,
            &format!("{command}\r"),
            true,
        ) {
            tracing::warn!(
                target = "coterm::session",
                code = "sessionRestore.relaunch.write_failed",
                %error,
                "Could not queue the restored agent launch"
            );
            return Some((info, false));
        }
        Some((info, true))
    }

    pub async fn open_tile(&self, input: Value) -> TerminalResult<Value> {
        let input: DockOpenTileInput = parse(input)?;
        require_id(&input.project_id)?;
        if input
            .agent_profile
            .as_ref()
            .is_some_and(|profile| profile.is_empty() || profile.encode_utf16().count() > 80)
        {
            return Err(TerminalError::InvalidInput("Invalid agent profile.").into());
        }
        if self.dock.layout().map_err(ErrorEnvelope::from)?.tiles.len()
            >= coterm_core::MAX_DOCK_TILES
        {
            return Err(TerminalError::InvalidInput("The dock is full (max 12 tiles).").into());
        }
        let project = self
            .repository()?
            .get_project(&input.project_id)
            .terminal()?
            .ok_or(StorageError::NotFound("Project not found."))
            .terminal()?;
        let (cwd, worktree_id) = if let Some(worktree_id) = input.worktree_id {
            let cwd = WorktreeManager::new(&self.workspace)
                .active_worktree_path(&input.project_id, &worktree_id)
                .await
                .map_err(ErrorEnvelope::from)?;
            (cwd, Some(worktree_id))
        } else {
            (project.workspace_path, None)
        };
        let settings = self.workspace.get_settings().map_err(ErrorEnvelope::from)?;
        let profile = serde_json::from_value(
            settings
                .get("defaultShell")
                .cloned()
                .unwrap_or(json!("bash")),
        )
        .map_err(|_| TerminalError::InvalidInput("Invalid default shell."))?;
        let info = self
            .create_terminal(TerminalCreateInput {
                project_id: input.project_id,
                profile,
                cwd,
                title: None,
                is_agent: input.agent_profile.is_some(),
                agent_profile: input.agent_profile,
                // Renderer-provided agentEnv is intentionally ignored. The
                // provider phase rebuilds secrets from trusted profiles.
                agent_env: None,
                worktree_id,
                label: input.label,
            })
            .await?;
        match self.dock.open_tile(&info) {
            Ok(_) => {
                self.reconcile_dock_terminal(&info.id)?;
                value(self.dock.layout().map_err(ErrorEnvelope::from)?)
            }
            Err(error) => {
                let _ = self.terminals.kill(&info.id);
                Err(ErrorEnvelope::from(error))
            }
        }
    }

    pub fn close_tile(&self, input: Value) -> TerminalResult<Value> {
        let input: DockSelectTileInput = parse(input)?;
        require_id(&input.terminal_id)?;
        let was_present = self
            .dock
            .layout()
            .map_err(ErrorEnvelope::from)?
            .tiles
            .iter()
            .any(|tile| tile.terminal_id == input.terminal_id);
        // Kill is best effort because an independently exited PTY is no longer
        // registered. The shared exit worker may reclaim this tile first.
        let _ = self.terminals.kill(&input.terminal_id);
        if was_present {
            self.dock
                .handle_terminal_exit(&input.terminal_id)
                .map_err(ErrorEnvelope::from)?;
            value(self.dock.layout().map_err(ErrorEnvelope::from)?)
        } else {
            value(
                self.dock
                    .close_tile(&input.terminal_id)
                    .map_err(ErrorEnvelope::from)?,
            )
        }
    }

    pub fn select_tile(&self, input: Value) -> TerminalResult<Value> {
        let input: DockSelectTileInput = parse(input)?;
        require_id(&input.terminal_id)?;
        value(
            self.dock
                .select_tile(&input.terminal_id)
                .map_err(ErrorEnvelope::from)?,
        )
    }

    pub fn set_exclusive(&self, input: Value) -> TerminalResult<Value> {
        let input: DockExclusiveInput = parse(input)?;
        if let Some(id) = &input.terminal_id {
            require_id(id)?;
        }
        value(
            self.dock
                .set_exclusive(input.terminal_id.as_deref())
                .map_err(ErrorEnvelope::from)?,
        )
    }

    pub fn reorder_tile(&self, input: Value) -> TerminalResult<Value> {
        let input: DockReorderTileInput = parse(input)?;
        require_id(&input.terminal_id)?;
        if input.to_index > 11 {
            return Err(TerminalError::InvalidInput("Invalid dock tile index.").into());
        }
        value(
            self.dock
                .reorder_tile(&input.terminal_id, input.to_index)
                .map_err(ErrorEnvelope::from)?,
        )
    }

    pub fn set_dock_layout(&self, input: Value) -> TerminalResult<Value> {
        let input: DockSetLayoutInput = parse(input)?;
        value(
            self.dock
                .set_split(input.rows, input.cols)
                .map_err(ErrorEnvelope::from)?,
        )
    }

    pub fn dock_layout(&self) -> TerminalResult<Value> {
        value(self.dock.layout().map_err(ErrorEnvelope::from)?)
    }

    pub fn live_terminal_count(&self) -> usize {
        self.terminals.list().len()
    }

    pub(crate) fn event_bus(&self) -> AppEventBus {
        self.events.clone()
    }

    pub fn agent_state_explanation(&self, terminal_id: &str) -> TerminalResult<Value> {
        match self.terminals.get_agent_state_explanation(terminal_id) {
            Some(explanation) => value(explanation),
            None => Ok(Value::Null),
        }
    }

    pub fn attention_list(&self) -> TerminalResult<Value> {
        value(self.attention.list().map_err(ErrorEnvelope::from)?)
    }

    pub fn attention_resolve(&self, input: Value) -> TerminalResult<Value> {
        let input: AttentionResolveInput = parse(input)?;
        require_uuid(&input.notification_id)?;
        self.attention
            .resolve(&input.notification_id)
            .map_err(ErrorEnvelope::from)?;
        Ok(Value::Null)
    }

    pub fn refresh(&self, terminal_id: String) -> TerminalResult<Value> {
        require_id(&terminal_id)?;
        let info = self
            .terminals
            .get(&terminal_id)
            .ok_or(PtyError::TerminalNotFound)
            .terminal()?;
        let snapshot = self
            .terminals
            .snapshots(&info.project_id)
            .into_iter()
            .find(|snapshot| snapshot.info.id == terminal_id)
            .ok_or(PtyError::TerminalNotFound)
            .terminal()?;
        self.events.emit(
            EventChannel::TerminalData,
            json!({
                "terminalId": terminal_id,
                "projectId": info.project_id,
                "data": snapshot.scrollback,
                "replace": true,
                "force": true,
                "revision": snapshot.revision,
            }),
        );
        Ok(Value::Null)
    }

    pub fn last_command(&self, terminal_id: String) -> TerminalResult<Value> {
        require_id(&terminal_id)?;
        value(
            self.terminals
                .get_last_command(&terminal_id)
                .as_ref()
                .map(command_result_json),
        )
    }

    pub fn shutdown(&self) {
        if self.shutdown_started.swap(true, Ordering::AcqRel) {
            return;
        }
        // Snapshot while PTYs and their live cwd metadata are still available.
        snapshot_dock_sessions(&self.terminals, &self.transcripts, &self.dock);
        self.session_wait.shutdown();
        let mailbox_terminal_ids = self
            .terminals
            .list()
            .into_iter()
            .map(|info| info.id)
            .collect::<Vec<_>>();
        self.terminals.dispose();
        for terminal_id in mailbox_terminal_ids {
            self.agent_mailbox.release(&terminal_id);
        }
        self.event_worker.shutdown();
        if let Err(error) = self.attention.flush() {
            tracing::warn!(
                target = "coterm::attention",
                %error,
                "Failed to flush the attention inbox during shutdown"
            );
        }
    }

    pub fn has_running_worktree_terminal(&self, project_id: &str, worktree_id: &str) -> bool {
        self.terminals.list().into_iter().any(|terminal| {
            terminal.project_id == project_id
                && terminal.worktree_id.as_deref() == Some(worktree_id)
        })
    }

    pub fn has_running_project_terminal(&self, project_id: &str) -> bool {
        self.terminals
            .list()
            .into_iter()
            .any(|terminal| terminal.project_id == project_id)
    }

    pub(crate) fn session_wait(&self) -> Arc<SessionWaitCoordinator> {
        Arc::clone(&self.session_wait)
    }

    pub(crate) fn agent_mailbox(&self) -> Arc<AgentMailbox> {
        Arc::clone(&self.agent_mailbox)
    }

    pub(crate) fn pty_manager(&self) -> Arc<PtyManager> {
        Arc::clone(&self.terminals)
    }

    pub(crate) fn agent_api_state_parts(
        &self,
    ) -> (Arc<PtyManager>, AttentionCenter, DockSessionManager) {
        (
            Arc::clone(&self.terminals),
            self.attention.clone(),
            self.dock.clone(),
        )
    }

    fn list_infos(
        &self,
        project_id: &str,
    ) -> TerminalResult<Vec<coterm_contracts::dto::TerminalInfo>> {
        let creation_order = self
            .creation_order
            .lock()
            .map_err(|_| TerminalError::InvalidInput("The terminal registry is unavailable."))
            .terminal()?;
        let positions = creation_order
            .iter()
            .enumerate()
            .map(|(position, id)| (id.as_str(), position))
            .collect::<HashMap<_, _>>();
        let mut terminals = self
            .terminals
            .list()
            .into_iter()
            .filter(|terminal| terminal.project_id == project_id)
            .collect::<Vec<_>>();
        terminals.sort_by_key(|terminal| {
            positions
                .get(terminal.id.as_str())
                .copied()
                .unwrap_or(usize::MAX)
        });
        Ok(terminals)
    }

    fn forget_transcript_binding(&self, terminal_id: &str) -> TerminalResult<()> {
        self.transcripts
            .lock()
            .map_err(|_| {
                TerminalError::InvalidInput("The terminal transcript reader is unavailable.")
            })?
            .forget_binding(terminal_id);
        Ok(())
    }

    fn repository(&self) -> TerminalResult<MutexGuard<'_, Repository>> {
        self.repository
            .lock()
            .map_err(|_| TerminalError::RepositoryUnavailable.into())
    }
}

impl ProjectLifecycleHost for TerminalBridge {
    fn close_project(&self, project_id: &str) -> WorkspaceResult<()> {
        // Close every dock-owned tile first, including stale tiles whose PTY is
        // already gone. Individual persistence/kill errors are best effort and
        // must not prevent the remaining tiles from being processed.
        let dock_terminal_ids = self
            .dock
            .layout()
            .map(|layout| {
                layout
                    .tiles
                    .into_iter()
                    .filter(|tile| tile.project_id == project_id)
                    .map(|tile| tile.terminal_id)
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        for terminal_id in dock_terminal_ids {
            let _ = self.terminals.kill(&terminal_id);
            let _ = self.dock.handle_terminal_exit(&terminal_id);
        }
        // A project terminal need not have a dock tile. Kill those remaining in
        // the live registry as well; exit-driven dock removal is idempotent.
        let terminal_ids = self
            .terminals
            .list()
            .into_iter()
            .filter(|terminal| terminal.project_id == project_id)
            .map(|terminal| terminal.id)
            .collect::<Vec<_>>();
        for terminal_id in terminal_ids {
            let _ = self.terminals.kill(&terminal_id);
            let _ = self.dock.handle_terminal_exit(&terminal_id);
        }
        Ok(())
    }
}

impl WorktreeTerminalHost for TerminalBridge {
    fn terminal(&self, terminal_id: &str) -> Option<coterm_contracts::dto::TerminalInfo> {
        self.terminals.get(terminal_id)
    }

    fn set_native_session_id(&self, terminal_id: &str, native_session_id: &str) {
        let _ = self.forget_transcript_binding(terminal_id);
        self.terminals
            .set_native_session_id(terminal_id, native_session_id);
    }
}

#[async_trait::async_trait]
impl TerminalHandoffDataSource for TerminalBridge {
    fn terminal(&self, terminal_id: &str) -> Option<coterm_contracts::dto::TerminalInfo> {
        self.terminals.get(terminal_id)
    }

    async fn transcript(&self, terminal_id: &str) -> Result<TerminalHandoffTranscript, String> {
        let transcript = self.native_transcript(terminal_id).await?;
        Ok(TerminalHandoffTranscript {
            messages: transcript
                .messages
                .into_iter()
                .map(|message| TerminalHandoffTranscriptMessage {
                    role: match message.role {
                        TranscriptRole::User => "user",
                        TranscriptRole::Assistant => "assistant",
                    }
                    .to_owned(),
                    text: message.text,
                })
                .collect(),
        })
    }

    fn scrollback(&self, terminal_id: &str, project_id: &str) -> String {
        self.terminals
            .snapshots(project_id)
            .into_iter()
            .find(|snapshot| snapshot.info.id == terminal_id)
            .map(|snapshot| snapshot.scrollback)
            .unwrap_or_default()
    }

    fn alternate_screen(&self, terminal_id: &str) -> Option<bool> {
        self.terminals
            .get_scrollback_mode(terminal_id)
            .map(|mode| mode == "alternate-screen")
    }

    fn screen_text(&self, terminal_id: &str) -> Option<String> {
        self.terminals.get_screen_snapshot(terminal_id)
    }

    fn state(&self, terminal_id: &str) -> Option<PtyState> {
        self.terminals.get_pty_state(terminal_id)
    }

    fn state_explanation(&self, terminal_id: &str) -> Option<TerminalHandoffExplanation> {
        self.terminals
            .get_agent_state_explanation(terminal_id)
            .map(|explanation| TerminalHandoffExplanation {
                authoritative_source: explanation.authoritative_source,
                matched_rule_id: explanation.matched_rule_id,
            })
    }

    fn last_command(&self, terminal_id: &str) -> Option<TerminalHandoffLastCommand> {
        self.terminals
            .get_last_command(terminal_id)
            .map(|command| TerminalHandoffLastCommand {
                command: command.command,
                exit_code: command.exit_code,
                ended_at: command.ended_at,
            })
    }
}

impl TerminalBridge {
    pub(crate) async fn native_transcript(
        &self,
        terminal_id: &str,
    ) -> Result<TerminalTranscript, String> {
        let terminal = self
            .terminals
            .get(terminal_id)
            .ok_or_else(|| "Terminal not found.".to_owned())?;
        let reserved_session_ids = self
            .terminals
            .list()
            .into_iter()
            .filter(|candidate| candidate.id != terminal_id)
            .filter_map(|candidate| candidate.native_session_id)
            .collect();
        let query = TerminalTranscriptQuery {
            terminal_id: terminal.id,
            cwd: terminal.cwd,
            started_at: terminal.started_at,
            native_session_id: terminal.native_session_id,
            agent_profile: terminal.agent_profile,
            reserved_session_ids,
        };
        let transcripts = self.transcripts.clone();
        let (rebound, transcript) = tokio::task::spawn_blocking(move || {
            let mut rebound = None;
            let transcript = transcripts
                .lock()
                .map_err(|_| "Terminal transcript reader is unavailable.".to_owned())?
                .get_with_rebind(&query, |native_session_id| {
                    rebound = Some(native_session_id.to_owned());
                });
            Ok::<_, String>((rebound, transcript))
        })
        .await
        .map_err(|error| format!("Terminal transcript reader failed: {error}"))??;
        if let Some(native_session_id) = rebound {
            self.set_native_session_id(json!({
                "terminalId": terminal_id,
                "nativeSessionId": native_session_id,
            }))
            .await
            .map_err(|error| error.error.message)?;
        }
        Ok(transcript)
    }
}

#[async_trait::async_trait]
impl AgentApiTerminalHost for TerminalBridge {
    async fn open_workflow_tile(
        &self,
        project_id: &str,
        worktree_id: &str,
        profile: &str,
    ) -> Result<String, String> {
        let layout = self
            .open_tile(json!({
                "projectId": project_id,
                "worktreeId": worktree_id,
                "agentProfile": profile,
            }))
            .await
            .map_err(|error| error.error.message)?;
        layout["selectedTerminalId"]
            .as_str()
            .filter(|terminal_id| !terminal_id.is_empty())
            .map(ToOwned::to_owned)
            .ok_or_else(|| "Implementer terminal was not created.".to_owned())
    }

    async fn set_workflow_native_session(
        &self,
        terminal_id: &str,
        native_session_id: &str,
    ) -> Result<(), String> {
        self.set_native_session_id(json!({
            "terminalId": terminal_id,
            "nativeSessionId": native_session_id,
        }))
        .await
        .map_err(|error| error.error.message)?;
        Ok(())
    }

    fn write_workflow_terminal(
        &self,
        terminal_id: &str,
        data: &str,
        wait_for_shell_ready: bool,
    ) -> Result<(), String> {
        self.terminals
            .inject_command(
                terminal_id,
                &self.user_data_path,
                data,
                wait_for_shell_ready,
            )
            .map_err(|error| error.to_string())
    }

    fn workflow_agent_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.terminals.get_pty_state(terminal_id)
    }
}

pub fn register_terminal_commands(
    router: &CommandRouter,
    bridge: &TerminalBridge,
) -> Result<(), ErrorEnvelope> {
    let create_bridge = bridge.clone();
    router.register("terminal:create", move |input| {
        let bridge = create_bridge.clone();
        async move { bridge.create(field(input, "input")).await }
    })?;
    register_sync(router, bridge, "terminal:write", |bridge, input| {
        bridge.write(field(input, "input"))
    })?;
    let native_session_bridge = bridge.clone();
    router.register("terminal:set-native-session-id", move |input| {
        let bridge = native_session_bridge.clone();
        async move { bridge.set_native_session_id(field(input, "input")).await }
    })?;
    register_sync(router, bridge, "terminal:resize", |bridge, input| {
        bridge.resize_terminal(field(input, "input"))
    })?;
    register_sync(router, bridge, "terminal:mark-agent", |bridge, input| {
        bridge.mark_agent(field(input, "input"))
    })?;
    register_sync(
        router,
        bridge,
        "terminal:request-geometry",
        |bridge, input| bridge.request_geometry(field(input, "input")),
    )?;
    register_sync(router, bridge, "terminal:kill", |bridge, input| {
        bridge.kill(field(input, "input"))
    })?;
    register_sync(router, bridge, "terminal:list", |bridge, input| {
        bridge.list(string_field(input, "projectId")?)
    })?;
    register_sync(router, bridge, "terminal:pty-state", |bridge, input| {
        bridge.pty_state(string_field(input, "terminalId")?)
    })?;
    let workspace_bridge = bridge.clone();
    router.register("terminal:workspace:get", move |input| {
        let bridge = workspace_bridge.clone();
        async move {
            let project_id = string_field(input, "projectId")?;
            bridge.workspace(project_id).await
        }
    })?;
    let save_workspace_bridge = bridge.clone();
    router.register("terminal:workspace:save", move |input| {
        let bridge = save_workspace_bridge.clone();
        async move { bridge.save_workspace(field(input, "input")).await }
    })?;
    let open_tile_bridge = bridge.clone();
    router.register("dock:open-tile", move |input| {
        let bridge = open_tile_bridge.clone();
        async move { bridge.open_tile(field(input, "input")).await }
    })?;
    register_sync(router, bridge, "dock:close-tile", |bridge, input| {
        bridge.close_tile(field(input, "input"))
    })?;
    register_sync(router, bridge, "dock:select-tile", |bridge, input| {
        bridge.select_tile(field(input, "input"))
    })?;
    register_sync(router, bridge, "dock:set-exclusive", |bridge, input| {
        bridge.set_exclusive(field(input, "input"))
    })?;
    register_sync(router, bridge, "dock:reorder-tile", |bridge, input| {
        bridge.reorder_tile(field(input, "input"))
    })?;
    register_sync(router, bridge, "dock:set-layout", |bridge, input| {
        bridge.set_dock_layout(field(input, "input"))
    })?;
    register_sync(router, bridge, "attention:list", |bridge, _| {
        bridge.attention_list()
    })?;
    register_sync(router, bridge, "attention:resolve", |bridge, input| {
        bridge.attention_resolve(field(input, "input"))
    })?;
    register_sync(router, bridge, "terminal:refresh", |bridge, input| {
        bridge.refresh(string_field(input, "terminalId")?)
    })?;
    register_sync(router, bridge, "terminal:last-command", |bridge, input| {
        bridge.last_command(string_field(input, "terminalId")?)
    })?;
    let transcript_bridge = bridge.clone();
    router.register("terminal:transcript:get", move |input| {
        let bridge = transcript_bridge.clone();
        async move {
            let terminal_id = string_field(input, "terminalId")?;
            let transcript = bridge
                .native_transcript(&terminal_id)
                .await
                .map_err(|error| ErrorEnvelope::new("TERMINAL_TRANSCRIPT_ERROR", error))?;
            value(transcript)
        }
    })?;
    crate::terminal_read_aloud::register_read_aloud_command(router, bridge)?;
    Ok(())
}

fn register_sync<F>(
    router: &CommandRouter,
    bridge: &TerminalBridge,
    command: &'static str,
    handler: F,
) -> Result<(), ErrorEnvelope>
where
    F: Fn(&TerminalBridge, Value) -> TerminalResult<Value> + Send + Sync + 'static,
{
    let bridge = bridge.clone();
    router.register(command, move |input| {
        let result = handler(&bridge, input);
        std::future::ready(result)
    })
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq)]
#[serde(rename_all = "kebab-case")]
enum TerminalWriteSource {
    Human,
    Automation,
    MobileComposer,
    Voice,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalWriteInput {
    terminal_id: String,
    data: String,
    source: Option<TerminalWriteSource>,
    client_mutation_id: Option<String>,
    #[serde(default)]
    wait_for_shell_ready: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TerminalMarkAgentInput {
    terminal_id: String,
    agent_profile: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalResizeInput {
    terminal_id: String,
    cols: u16,
    rows: u16,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalIdInput {
    terminal_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct TerminalSetNativeSessionIdInput {
    terminal_id: String,
    native_session_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TerminalWorkspaceSaveInput {
    project_id: String,
    split: TerminalWorkspaceSplit,
    terminal_ids: Vec<String>,
    active_id: Option<String>,
    secondary_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DockOpenTileInput {
    project_id: String,
    agent_profile: Option<String>,
    #[serde(rename = "agentEnv")]
    _agent_env: Option<BTreeMap<String, String>>,
    worktree_id: Option<String>,
    label: Option<coterm_contracts::dto::TerminalLabel>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DockSelectTileInput {
    terminal_id: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DockExclusiveInput {
    terminal_id: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DockReorderTileInput {
    terminal_id: String,
    to_index: usize,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct DockSetLayoutInput {
    rows: Vec<f64>,
    cols: Vec<Vec<f64>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AttentionResolveInput {
    notification_id: String,
}

fn parse<T: for<'de> Deserialize<'de>>(input: Value) -> TerminalResult<T> {
    serde_json::from_value(input).map_err(|error| {
        // Serde reports field names and expected types, never the supplied value.
        ErrorEnvelope::new(
            "INVALID_TERMINAL_INPUT",
            format!("Invalid terminal input: {error}"),
        )
    })
}

fn value<T: serde::Serialize>(input: T) -> TerminalResult<Value> {
    serde_json::to_value(input).map_err(|error| {
        ErrorEnvelope::new(
            "TERMINAL_SERIALIZATION_ERROR",
            format!("Failed to serialize terminal response: {error}"),
        )
    })
}

fn object(value: Value) -> Map<String, Value> {
    value.as_object().cloned().unwrap_or_default()
}

fn field(input: Value, name: &str) -> Value {
    input.get(name).cloned().unwrap_or(Value::Null)
}

fn string_field(input: Value, name: &str) -> TerminalResult<String> {
    input
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| TerminalError::InvalidInput("Invalid terminal ID.").into())
}

fn require_id(id: &str) -> TerminalResult<()> {
    require_uuid(id).map_err(|_| TerminalError::InvalidInput("Invalid terminal ID.").into())
}

fn require_uuid(id: &str) -> TerminalResult<()> {
    Uuid::parse_str(id)
        .map(|_| ())
        .map_err(|_| TerminalError::InvalidInput("Invalid terminal ID.").into())
}

fn validate_create_input(input: &TerminalCreateInput) -> TerminalResult<()> {
    require_uuid(&input.project_id)?;
    if input.cwd.is_empty()
        || input
            .title
            .as_ref()
            .is_some_and(|title| title.is_empty() || title.encode_utf16().count() > 80)
        || input
            .agent_profile
            .as_ref()
            .is_some_and(|profile| profile.is_empty() || profile.encode_utf16().count() > 80)
        || input
            .worktree_id
            .as_ref()
            .is_some_and(|id| Uuid::parse_str(id).is_err())
    {
        return Err(TerminalError::InvalidInput("Invalid terminal create input.").into());
    }
    Ok(())
}

fn write_fingerprint(input: &TerminalWriteInput, human: bool) -> [u8; 32] {
    let canonical = json!({
        "terminalId": input.terminal_id,
        "data": input.data,
        "human": human,
        "waitForShellReady": input.wait_for_shell_ready,
    });
    Sha256::digest(canonical.to_string().as_bytes()).into()
}

#[derive(Default)]
struct MutationRecords {
    records: HashMap<String, (Instant, [u8; 32])>,
    insertion_order: VecDeque<String>,
}

impl MutationRecords {
    fn prune_expired(&mut self) {
        let now = Instant::now();
        self.records.retain(|_, (expires, _)| *expires > now);
        self.insertion_order
            .retain(|id| self.records.contains_key(id));
    }

    fn fingerprint(&self, id: &str) -> Option<[u8; 32]> {
        self.records.get(id).map(|(_, fingerprint)| *fingerprint)
    }

    fn record(&mut self, id: String, fingerprint: [u8; 32]) {
        let expires = Instant::now() + MUTATION_TTL;
        match self.records.entry(id.clone()) {
            Entry::Occupied(mut entry) => {
                entry.insert((expires, fingerprint));
            }
            Entry::Vacant(entry) => {
                entry.insert((expires, fingerprint));
                self.insertion_order.push_back(id);
            }
        }
        while self.records.len() > MUTATION_CAP {
            if let Some(oldest) = self.insertion_order.pop_front() {
                self.records.remove(&oldest);
            } else {
                break;
            }
        }
    }
}

struct OutputBuffer {
    project_id: String,
    text: String,
    first_activity: Instant,
    last_activity: Instant,
}

fn output_buffer_should_flush(buffer: &OutputBuffer) -> bool {
    buffer.text.encode_utf16().count() >= OUTPUT_FLUSH_SIZE_UTF16
        || buffer.last_activity.elapsed() >= OUTPUT_FLUSH_IDLE
        || buffer.first_activity.elapsed() >= OUTPUT_FLUSH_MAX_AGE
}

fn spawn_event_worker(
    receiver: std::sync::mpsc::Receiver<PtyEvent>,
    repository: SharedRepository,
    events: AppEventBus,
    dock: DockSessionManager,
    attention: AttentionCenter,
    session_wait: Arc<SessionWaitCoordinator>,
    agent_mailbox: Arc<AgentMailbox>,
) -> TerminalResult<TerminalEventWorker> {
    let (shutdown, shutdown_requested) = tokio::sync::watch::channel(false);
    thread::Builder::new()
        .name("coterm-terminal-ledger".to_owned())
        .spawn(move || {
            let mut buffers = HashMap::<String, OutputBuffer>::new();
            let mut last_mail_sweep = Instant::now();
            let dispatch = |event, buffers: &mut HashMap<String, OutputBuffer>| {
                match &event {
                    PtyEvent::Output {
                        terminal_id, data, ..
                    } => {
                        session_wait.on_output(terminal_id, data);
                    }
                    PtyEvent::StateChanged(payload) => {
                        session_wait.on_state_changed(payload);
                        agent_mailbox.refresh(&payload.terminal_id);
                    }
                    PtyEvent::Exit { terminal_id, .. } => {
                        session_wait.on_exit(terminal_id);
                        agent_mailbox.release(terminal_id);
                    }
                    PtyEvent::GeometryChanged { .. }
                    | PtyEvent::ListChanged { .. }
                    | PtyEvent::CommandFinished { .. } => {}
                }
                handle_pty_event_with_services(
                    event,
                    &repository,
                    &events,
                    buffers,
                    Some(&dock),
                    Some(&attention),
                );
            };
            loop {
                // PtyManager.dispose() waits for the PTY-reader producer graph.
                // At this point no new process event can arrive, so drain the
                // queue rather than guessing quiescence from an idle delay.
                if *shutdown_requested.borrow() {
                    while let Ok(event) = receiver.try_recv() {
                        dispatch(event, &mut buffers);
                    }
                    flush_all(&repository, &mut buffers);
                    break;
                }
                match receiver.recv_timeout(OUTPUT_POLL) {
                    Ok(event) => dispatch(event, &mut buffers),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        flush_all(&repository, &mut buffers);
                        break;
                    }
                }
                let due = buffers
                    .iter()
                    .filter(|(_, buffer)| output_buffer_should_flush(buffer))
                    .map(|(terminal_id, _)| terminal_id.clone())
                    .collect::<Vec<_>>();
                for terminal_id in due {
                    flush_output(&repository, &mut buffers, &terminal_id);
                }
                if last_mail_sweep.elapsed() >= Duration::from_secs(60) {
                    agent_mailbox.sweep_expired();
                    last_mail_sweep = Instant::now();
                }
            }
        })
        .map(|join| TerminalEventWorker {
            shutdown,
            join: Arc::new(Mutex::new(Some(join))),
        })
        .map_err(|error| {
            ErrorEnvelope::new(
                "TERMINAL_WORKER_UNAVAILABLE",
                format!("Failed to start the terminal ledger worker: {error}"),
            )
        })
}

fn spawn_session_snapshot_worker(
    terminals: &Arc<PtyManager>,
    transcripts: &Arc<Mutex<TerminalTranscriptService>>,
    dock: &DockSessionManager,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let terminals = Arc::downgrade(terminals);
    let transcripts = Arc::clone(transcripts);
    let dock = dock.clone();
    tauri::async_runtime::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        interval.tick().await;
        loop {
            tokio::select! {
                _ = interval.tick() => {
                    let Some(terminals) = terminals.upgrade() else {
                        break;
                    };
                    snapshot_dock_sessions(&terminals, &transcripts, &dock);
                }
                changed = shutdown.changed() => {
                    if changed.is_err() || *shutdown.borrow() {
                        break;
                    }
                }
            }
            if *shutdown.borrow() {
                break;
            }
        }
    });
}

fn snapshot_dock_sessions(
    terminals: &Arc<PtyManager>,
    transcripts: &Arc<Mutex<TerminalTranscriptService>>,
    dock: &DockSessionManager,
) {
    let layout = match dock.layout() {
        Ok(layout) => layout,
        Err(error) => {
            tracing::warn!(target = "coterm::terminal", %error, "Failed to read the dock for a session snapshot");
            return;
        }
    };
    for tile in layout.tiles {
        let Some(mut info) = terminals.get(&tile.terminal_id) else {
            continue;
        };
        if let Some(cwd) = terminals.get_live_cwd(&info.id) {
            info.cwd = cwd;
        }
        if info.status == TerminalStatus::Running && info.is_agent && info.agent_profile.is_some() {
            let reserved_session_ids = terminals
                .list()
                .into_iter()
                .filter(|candidate| candidate.id != info.id)
                .filter_map(|candidate| candidate.native_session_id)
                .collect();
            let query = TerminalTranscriptQuery {
                terminal_id: info.id.clone(),
                cwd: info.cwd.clone(),
                started_at: info.started_at.clone(),
                native_session_id: info.native_session_id.clone(),
                agent_profile: info.agent_profile.clone(),
                reserved_session_ids,
            };
            let resolved = transcripts
                .lock()
                .ok()
                .map(|mut transcripts| transcripts.resolve_session_file(&query));
            if let Some(resolved) = resolved {
                // Only a ready, existing transcript is safe to resume. The
                // launch-time id is retained on resolver failure, but a stale id
                // whose file is gone must not send Claude back to its picker.
                let transcript_exists =
                    resolved.status == SessionStatus::Ready && resolved.file.is_some();
                let native_session_id = if transcript_exists {
                    resolved
                        .rebound_session_id
                        .clone()
                        .or_else(|| info.native_session_id.clone())
                        .or_else(|| {
                            (resolved.binding == SessionBinding::NativeId)
                                .then(|| {
                                    resolved.file.as_ref().and_then(|file| {
                                        session_id_from_file(file, resolved.provider)
                                    })
                                })
                                .flatten()
                        })
                } else {
                    None
                };
                if let Some(rebound) = resolved.rebound_session_id {
                    // Follow /resume and /clear through the live PTY too, exactly
                    // like reader-driven rebinding. Do not forget the resolver's
                    // newly-followed binding while applying its own result.
                    terminals.set_native_session_id(&info.id, &rebound);
                }
                info.native_session_id = native_session_id;
                tracing::info!(
                    target = "coterm::session",
                    code = "sessionRestore.pane",
                    terminal_id = info.id,
                    agent_profile = info.agent_profile.as_deref().unwrap_or(""),
                    has_session_id = info.native_session_id.is_some(),
                    transcript_exists,
                    "Snapshot candidate agent pane"
                );
            } else {
                tracing::warn!(
                    target = "coterm::session",
                    code = "sessionRestore.resolve_failed",
                    terminal_id = info.id,
                    "Transcript resolver unavailable; retaining the stored session identity"
                );
            }
        }
        if let Err(error) = dock.record_terminal(&info) {
            tracing::warn!(target = "coterm::terminal", %error, "Failed to refresh a terminal session snapshot");
        }
    }
}

#[cfg(test)]
fn handle_pty_event(
    event: PtyEvent,
    repository: &SharedRepository,
    events: &AppEventBus,
    buffers: &mut HashMap<String, OutputBuffer>,
) {
    handle_pty_event_with_services(event, repository, events, buffers, None, None);
}

#[allow(clippy::too_many_arguments)]
fn handle_pty_event_with_services(
    event: PtyEvent,
    repository: &SharedRepository,
    events: &AppEventBus,
    buffers: &mut HashMap<String, OutputBuffer>,
    dock: Option<&DockSessionManager>,
    attention: Option<&AttentionCenter>,
) {
    match event {
        PtyEvent::Output {
            terminal_id,
            project_id,
            data,
            revision,
        } => {
            // Match Electron's non-awaited ledger flush: renderer delivery must
            // never wait for buffering/accounting or a SQLite commit.
            events.emit(
                EventChannel::TerminalData,
                json!({
                    "terminalId": terminal_id,
                    "projectId": project_id,
                    "data": data.clone(),
                    "revision": revision,
                }),
            );
            match buffers.entry(terminal_id.clone()) {
                Entry::Occupied(mut entry) => {
                    let buffer = entry.get_mut();
                    buffer.project_id = project_id.clone();
                    buffer.text.push_str(&data);
                    buffer.last_activity = Instant::now();
                }
                Entry::Vacant(entry) => {
                    let now = Instant::now();
                    entry.insert(OutputBuffer {
                        project_id: project_id.clone(),
                        text: data.clone(),
                        first_activity: now,
                        last_activity: now,
                    });
                }
            }
            // TUI redraws can exceed the old 32K threshold on every key. Use a
            // bounded wall-clock window plus a larger memory cap for the ledger,
            // without delaying the renderer event above. The PTY's independent
            // scrollback remains available for recovery and process-exit flushes.
            if buffers
                .get(&terminal_id)
                .is_some_and(output_buffer_should_flush)
            {
                flush_output(repository, buffers, &terminal_id);
            }
        }
        PtyEvent::Exit {
            terminal_id,
            project_id,
            exit_code,
        } => {
            flush_output(repository, buffers, &terminal_id);
            append_shared_terminal_event(
                repository,
                AppendTerminalEventInput {
                    project_id: project_id.clone(),
                    terminal_id: terminal_id.clone(),
                    event_type: TerminalEventType::SessionClosed,
                    summary: format!("Terminal exited with code {exit_code}."),
                    payload: object(json!({ "exitCode": exit_code })),
                },
                "terminal.session.close.failed",
            );
            if let Some(dock) = dock
                && let Err(error) = dock.handle_terminal_exit(&terminal_id)
            {
                tracing::warn!(
                    target = "coterm::terminal",
                    %error,
                    "Failed to reclaim the dock tile for an exited terminal"
                );
            }
            events.emit(
                EventChannel::TerminalExit,
                json!({
                    "terminalId": terminal_id,
                    "projectId": project_id,
                    "exitCode": exit_code,
                }),
            );
        }
        PtyEvent::ListChanged { project_id } => {
            events.emit(
                EventChannel::TerminalListChanged,
                json!({ "projectId": project_id }),
            );
        }
        PtyEvent::StateChanged(payload) => {
            if let Some(attention) = attention {
                attention.on_state_changed(&payload);
            }
            if let Ok(payload) = serde_json::to_value(payload) {
                events.emit(EventChannel::PtyStateChanged, payload);
            }
        }
        PtyEvent::GeometryChanged {
            terminal_id,
            project_id,
            cols,
            rows,
        } => {
            events.emit(
                EventChannel::TerminalGeometryChanged,
                json!({
                    "terminalId": terminal_id,
                    "projectId": project_id,
                    "cols": cols,
                    "rows": rows,
                }),
            );
        }
        PtyEvent::CommandFinished {
            terminal_id,
            project_id,
            result,
        } => {
            let result = command_result_json(&result);
            append_shared_terminal_event(
                repository,
                AppendTerminalEventInput {
                    project_id: project_id.clone(),
                    terminal_id: terminal_id.clone(),
                    event_type: TerminalEventType::CommandFinished,
                    summary: format!(
                        "Command exited with code {} after {}ms.",
                        result["exitCode"]
                            .as_i64()
                            .map_or_else(|| "unknown".to_owned(), |code| code.to_string()),
                        result["durationMs"].as_u64().unwrap_or(0)
                    ),
                    payload: object(result.clone()),
                },
                "terminal.command.append.failed",
            );
            events.emit(
                EventChannel::TerminalCommand,
                json!({
                    "terminalId": terminal_id,
                    "projectId": project_id,
                    "result": result,
                }),
            );
        }
    }
}

fn command_result_json(result: &TerminalCommandResult) -> Value {
    json!({
        "id": result.id,
        "cwd": result.cwd,
        "command": result.command,
        "exitCode": result.exit_code,
        "startedAt": result.started_at,
        "endedAt": result.ended_at,
        "durationMs": result.duration_ms,
    })
}

fn flush_output(
    repository: &SharedRepository,
    buffers: &mut HashMap<String, OutputBuffer>,
    id: &str,
) {
    let Some(buffer) = buffers.remove(id) else {
        return;
    };
    if buffer.text.is_empty() {
        return;
    }
    let summary = buffer.text.split_whitespace().collect::<Vec<_>>().join(" ");
    let summary = if summary.is_empty() {
        "Terminal output.".to_owned()
    } else {
        utf16_prefix(&summary, OUTPUT_LEDGER_SUMMARY_UTF16)
    };
    append_shared_terminal_event(
        repository,
        AppendTerminalEventInput {
            project_id: buffer.project_id,
            terminal_id: id.to_owned(),
            event_type: TerminalEventType::Output,
            summary,
            payload: object(json!({
                "text": utf16_tail(&buffer.text, OUTPUT_LEDGER_TEXT_UTF16),
            })),
        },
        "terminal.output.flush.failed",
    );
}

fn flush_all(repository: &SharedRepository, buffers: &mut HashMap<String, OutputBuffer>) {
    let ids = buffers.keys().cloned().collect::<Vec<_>>();
    for id in ids {
        flush_output(repository, buffers, &id);
    }
}

fn append_shared_terminal_event(
    repository: &SharedRepository,
    input: AppendTerminalEventInput,
    diagnostic: &'static str,
) {
    let result = repository
        .lock()
        .map_err(|_| TerminalError::RepositoryUnavailable)
        .and_then(|mut repository| append_terminal_event(&mut repository, input));
    if result.is_err() {
        tracing::warn!(
            target = "coterm::terminal",
            diagnostic,
            "Failed to append a terminal ledger event"
        );
    }
}

fn append_terminal_event(
    repository: &mut Repository,
    input: AppendTerminalEventInput,
) -> Result<coterm_storage::TerminalLedgerEvent, TerminalError> {
    repository.append_terminal_event(input).map_err(Into::into)
}

fn utf16_prefix(value: &str, maximum: usize) -> String {
    let mut units = 0;
    value
        .chars()
        .take_while(|character| {
            units += character.len_utf16();
            units <= maximum
        })
        .collect()
}

fn utf16_tail(value: &str, maximum: usize) -> String {
    let mut units = 0;
    value
        .chars()
        .rev()
        .take_while(|character| {
            units += character.len_utf16();
            units <= maximum
        })
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect()
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::Arc,
        time::{Duration, Instant},
    };

    #[cfg(unix)]
    use coterm_contracts::dto::TerminalCreateInput;
    use coterm_contracts::dto::{
        CreateProjectInput, PtyState, PtyStateChangedPayload, PtyStateSource,
        WorktreePermissionsPreset, WorktreeStatus,
    };
    use coterm_core::AppEventBus;
    use coterm_security::canonical_path;
    use coterm_storage::{
        CreateWorktreeRecord, Repository, TerminalEventType, TerminalLedgerEvent,
    };
    use coterm_terminal::{
        PtyEvent, PtyManager, TerminalCommandResult, TerminalTranscriptService, munge_claude_cwd,
    };
    use serde_json::{Value, json};
    use tauri::Listener;
    use tempfile::TempDir;
    use tokio::sync::broadcast;

    #[cfg(unix)]
    use super::snapshot_dock_sessions;
    use super::{
        OUTPUT_FLUSH_IDLE, OUTPUT_FLUSH_MAX_AGE, OUTPUT_FLUSH_SIZE_UTF16, OUTPUT_LEDGER_TEXT_UTF16,
        OutputBuffer, TerminalBridge, file_agent_mail_pair_attention, handle_pty_event,
        handle_pty_event_with_services, output_buffer_should_flush, register_terminal_commands,
        utf16_prefix, utf16_tail,
    };
    use crate::{CommandRouter, command_surface::install_event_forwarding};

    struct Fixture {
        router: CommandRouter,
        bridge: TerminalBridge,
        events: AppEventBus,
        project_id: String,
        project_path: String,
        _workspace: coterm_core::WorkspaceOperations,
        _root: TempDir,
    }

    fn fixture() -> Fixture {
        let root = TempDir::new().expect("terminal bridge tempdir");
        let project_path = root.path().join("workspace");
        let home = root.path().join("home");
        std::fs::create_dir(&project_path).expect("project directory");
        std::fs::create_dir(&home).expect("isolated home");
        let mut repository =
            Repository::open(root.path().join("ledger.sqlite")).expect("open repository");
        let project = repository
            .create_project(CreateProjectInput {
                name: "Terminal bridge".to_owned(),
                workspace_path: project_path.to_string_lossy().into_owned(),
            })
            .expect("create project");
        let events = AppEventBus::default();
        let workspace = coterm_core::WorkspaceOperations::new(
            repository,
            "1.5.80-test",
            root.path().join("user-data"),
            events.clone(),
        );
        let manager =
            PtyManager::with_environment(crate::test_support::isolated_pty_environment(&home));
        let bridge = TerminalBridge::with_manager(&workspace, events.clone(), manager)
            .expect("terminal bridge");
        let query_bridge = bridge.clone();
        workspace
            .set_worktree_terminal_query(move |project_id, worktree_id| {
                if let Some(worktree_id) = worktree_id {
                    query_bridge.has_running_worktree_terminal(project_id, worktree_id)
                } else {
                    query_bridge.has_running_project_terminal(project_id)
                }
            })
            .expect("worktree terminal query");
        workspace
            .set_worktree_terminal_session_host(Arc::new(bridge.clone()))
            .expect("worktree terminal session host");
        workspace
            .set_project_lifecycle_host(Arc::new(bridge.clone()))
            .expect("project lifecycle host");
        let router = CommandRouter::default();
        register_terminal_commands(&router, &bridge).expect("register terminal commands");
        crate::workspace_commands::register_workspace_commands(&router, &workspace)
            .expect("register workspace commands");
        Fixture {
            router,
            bridge,
            events,
            project_id: project.id,
            project_path: project_path.to_string_lossy().into_owned(),
            _workspace: workspace,
            _root: root,
        }
    }

    async fn create_terminal(fixture: &Fixture, title: &str) -> Value {
        fixture
            .router
            .invoke(
                "terminal:create",
                json!({
                    "input": {
                        "projectId": fixture.project_id,
                        "profile": crate::test_support::SHELL_PROFILE,
                        "cwd": fixture.project_path,
                        "title": title,
                    }
                }),
            )
            .await
            .expect("create real bash PTY")
    }

    fn insert_worktree(fixture: &Fixture, worktree_id: &str, path: &std::path::Path) {
        std::fs::create_dir_all(path).expect("worktree directory");
        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .create_worktree(CreateWorktreeRecord {
                id: worktree_id.to_owned(),
                project_id: fixture.project_id.clone(),
                branch: format!("codex/{worktree_id}"),
                worktree_path: path.to_string_lossy().into_owned(),
                base_ref: "HEAD".to_owned(),
                permissions_preset: WorktreePermissionsPreset::Ask,
            })
            .expect("worktree row");
    }

    async fn create_agent_terminal(
        fixture: &Fixture,
        worktree_id: Option<&str>,
        cwd: &std::path::Path,
        agent_profile: &str,
    ) -> Value {
        let mut input = json!({
            "projectId": fixture.project_id,
            "profile": crate::test_support::SHELL_PROFILE,
            "cwd": cwd,
            "title": "Native session fixture",
            "isAgent": true,
            "agentProfile": agent_profile,
        });
        if let Some(worktree_id) = worktree_id {
            input["worktreeId"] = json!(worktree_id);
        }
        fixture
            .router
            .invoke("terminal:create", json!({"input": input}))
            .await
            .expect("create real agent-labelled bash PTY")
    }

    async fn receive_event(
        receiver: &mut broadcast::Receiver<coterm_core::AppEvent>,
        channel: coterm_core::EventChannel,
        predicate: impl Fn(&Value) -> bool,
    ) -> Value {
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let event = receiver.recv().await.expect("application event");
                if event.channel == channel && predicate(&event.payload) {
                    return event.payload;
                }
            }
        })
        .await
        .expect("timed out waiting for terminal event")
    }

    async fn wait_for_ledger(
        fixture: &Fixture,
        terminal_id: &str,
        event_type: TerminalEventType,
        predicate: impl Fn(&TerminalLedgerEvent) -> bool,
    ) -> TerminalLedgerEvent {
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                let events = {
                    let repository = fixture.bridge.repository.lock().expect("repository");
                    repository
                        .list_recent_terminal_events(&fixture.project_id, 500)
                        .expect("terminal ledger")
                        .into_iter()
                        .filter(|event| {
                            event.terminal_id == terminal_id && event.event_type == event_type
                        })
                        .collect::<Vec<_>>()
                };
                if let Some(event) = events.into_iter().find(&predicate) {
                    return event;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("timed out waiting for terminal ledger event")
    }

    fn event_repository() -> (Arc<std::sync::Mutex<Repository>>, String) {
        let mut repository = Repository::open_in_memory().expect("in-memory repository");
        let project = repository
            .create_project(CreateProjectInput {
                name: "Ledger fixture".to_owned(),
                workspace_path: "/workspace".to_owned(),
            })
            .expect("ledger project");
        (Arc::new(std::sync::Mutex::new(repository)), project.id)
    }

    #[tokio::test]
    async fn worktree_lifecycle_session_binding_persists_metadata_and_updates_live_pty() {
        let fixture = fixture();
        let worktree_id = uuid::Uuid::new_v4().to_string();
        let worktree_path = fixture._root.path().join(format!(
            "user-data/worktrees/{}/{worktree_id}",
            fixture.project_id
        ));
        insert_worktree(&fixture, &worktree_id, &worktree_path);
        let terminal = create_agent_terminal(
            &fixture,
            Some(&worktree_id),
            &worktree_path,
            "custom-unlisted-profile",
        )
        .await;
        let terminal_id = terminal["id"].as_str().unwrap();
        let native_session_id = "session-α/not shell text";
        let bound = fixture
            .router
            .invoke(
                "worktree:bind-session",
                json!({"input": {
                    "worktreeId": worktree_id,
                    "terminalId": terminal_id,
                    "nativeSessionId": native_session_id,
                    "agentProfile": "custom-unlisted-profile",
                }}),
            )
            .await
            .expect("explicit native session binding");
        assert_eq!(bound["nativeSessionId"], native_session_id);
        assert_eq!(bound["hasRunningTerminal"], true);
        assert_eq!(bound["status"], "active");
        assert_eq!(
            serde_json::from_str::<Value>(bound["resumeCommand"].as_str().unwrap()).unwrap(),
            json!({
                "profile": "custom-unlisted-profile",
                "sessionId": native_session_id,
            })
        );
        let terminals = fixture
            .router
            .invoke("terminal:list", json!({"projectId": fixture.project_id}))
            .await
            .unwrap();
        assert_eq!(terminals[0]["nativeSessionId"], native_session_id);

        let mut native_session_events = fixture.events.subscribe();
        fixture
            .router
            .invoke(
                "terminal:set-native-session-id",
                json!({"input": {
                    "terminalId": terminal_id,
                    "nativeSessionId": "session-auto-2",
                }}),
            )
            .await
            .expect("automatic binding derives profile and worktree from the live PTY");
        receive_event(
            &mut native_session_events,
            coterm_core::EventChannel::TerminalListChanged,
            |payload| payload["projectId"] == fixture.project_id,
        )
        .await;
        let automatically_bound = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        assert_eq!(automatically_bound["nativeSessionId"], "session-auto-2");
        assert_eq!(
            serde_json::from_str::<Value>(automatically_bound["resumeCommand"].as_str().unwrap())
                .unwrap(),
            json!({
                "profile": "custom-unlisted-profile",
                "sessionId": "session-auto-2",
            })
        );

        let plain = create_agent_terminal(
            &fixture,
            None,
            std::path::Path::new(&fixture.project_path),
            "custom-unlisted-profile",
        )
        .await;
        fixture
            .router
            .invoke(
                "terminal:set-native-session-id",
                json!({"input": {
                    "terminalId": plain["id"],
                    "nativeSessionId": "plain-terminal-only",
                }}),
            )
            .await
            .expect("plain terminals keep native session updates without worktree writes");
        fixture
            .router
            .invoke(
                "terminal:set-native-session-id",
                json!({"input": {
                    "terminalId": uuid::Uuid::new_v4(),
                    "nativeSessionId": "unknown-terminal-noop",
                }}),
            )
            .await
            .expect("unknown terminal remains a no-op");
        let unchanged = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        assert_eq!(unchanged["nativeSessionId"], "session-auto-2");
        let terminals = fixture
            .router
            .invoke("terminal:list", json!({"projectId": fixture.project_id}))
            .await
            .unwrap();
        let plain = terminals
            .as_array()
            .unwrap()
            .iter()
            .find(|info| info["id"] == plain["id"])
            .unwrap();
        assert_eq!(plain["nativeSessionId"], "plain-terminal-only");
    }

    #[tokio::test]
    async fn worktree_lifecycle_session_binding_rejects_mismatches_without_partial_updates() {
        let fixture = fixture();
        let worktree_id = uuid::Uuid::new_v4().to_string();
        let worktree_path = fixture._root.path().join(format!(
            "user-data/worktrees/{}/{worktree_id}",
            fixture.project_id
        ));
        insert_worktree(&fixture, &worktree_id, &worktree_path);
        let terminal = create_agent_terminal(
            &fixture,
            Some(&worktree_id),
            &worktree_path,
            "claude-local-main",
        )
        .await;
        let terminal_id = terminal["id"].as_str().unwrap();

        let wrong_profile = fixture
            .router
            .invoke(
                "worktree:bind-session",
                json!({"input": {
                    "worktreeId": worktree_id,
                    "terminalId": terminal_id,
                    "nativeSessionId": "must-not-persist",
                    "agentProfile": "codex-local-main",
                }}),
            )
            .await
            .unwrap_err();
        assert!(wrong_profile.error.message.contains("profile"));
        let invalid_id = fixture
            .router
            .invoke(
                "worktree:bind-session",
                json!({"input": {
                    "worktreeId": worktree_id,
                    "terminalId": terminal_id,
                    "nativeSessionId": "x".repeat(121),
                    "agentProfile": "claude-local-main",
                }}),
            )
            .await
            .unwrap_err();
        assert_eq!(invalid_id.error.code, "INVALID_WORKSPACE_INPUT");

        let plain = create_agent_terminal(
            &fixture,
            None,
            std::path::Path::new(&fixture.project_path),
            "claude-local-main",
        )
        .await;
        let wrong_worktree = fixture
            .router
            .invoke(
                "worktree:bind-session",
                json!({"input": {
                    "worktreeId": worktree_id,
                    "terminalId": plain["id"],
                    "nativeSessionId": "must-not-persist",
                    "agentProfile": "claude-local-main",
                }}),
            )
            .await
            .unwrap_err();
        assert!(wrong_worktree.error.message.contains("not bound"));
        let wrong_cwd_terminal = create_agent_terminal(
            &fixture,
            Some(&worktree_id),
            std::path::Path::new(&fixture.project_path),
            "claude-local-main",
        )
        .await;
        let wrong_cwd = fixture
            .router
            .invoke(
                "worktree:bind-session",
                json!({"input": {
                    "worktreeId": worktree_id,
                    "terminalId": wrong_cwd_terminal["id"],
                    "nativeSessionId": "must-not-persist",
                    "agentProfile": "claude-local-main",
                }}),
            )
            .await
            .unwrap_err();
        assert_eq!(wrong_cwd.error.code, "WORKSPACE_PATH_NOT_ALLOWED");

        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .update_worktree_status(&worktree_id, WorktreeStatus::Merged, None)
            .unwrap();
        let inactive = fixture
            .router
            .invoke(
                "terminal:set-native-session-id",
                json!({"input": {
                    "terminalId": terminal_id,
                    "nativeSessionId": "must-not-persist",
                }}),
            )
            .await
            .unwrap_err();
        assert!(inactive.error.message.contains("not active"));
        let unbound = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        assert_eq!(unbound["nativeSessionId"], Value::Null);
        assert_eq!(unbound["resumeCommand"], Value::Null);
        let terminal_after_failures = fixture
            .router
            .invoke("terminal:list", json!({"projectId": fixture.project_id}))
            .await
            .unwrap();
        assert!(
            terminal_after_failures
                .as_array()
                .unwrap()
                .iter()
                .all(|info| info["nativeSessionId"] == Value::Null)
        );

        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .update_worktree_status(&worktree_id, WorktreeStatus::Active, None)
            .unwrap();
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({"input": {"terminalId": terminal_id}}),
            )
            .await
            .unwrap();
        let stopped = fixture
            .router
            .invoke(
                "worktree:bind-session",
                json!({"input": {
                    "worktreeId": worktree_id,
                    "terminalId": terminal_id,
                    "nativeSessionId": "must-not-persist",
                    "agentProfile": "claude-local-main",
                }}),
            )
            .await
            .unwrap_err();
        assert!(!stopped.error.message.is_empty());
        let still_unbound = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        assert_eq!(still_unbound["nativeSessionId"], Value::Null);
    }

    #[tokio::test]
    async fn worktree_lifecycle_resume_rebuilds_trusted_commands_without_side_effects() {
        let fixture = fixture();
        let worktree_id = uuid::Uuid::new_v4().to_string();
        let worktree_path = fixture._root.path().join(format!(
            "user-data/worktrees/{}/{worktree_id}",
            fixture.project_id
        ));
        insert_worktree(&fixture, &worktree_id, &worktree_path);
        let terminal = create_agent_terminal(
            &fixture,
            Some(&worktree_id),
            &worktree_path,
            "claude-local-main",
        )
        .await;
        let terminal_id = terminal["id"].as_str().unwrap();
        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .bind_worktree_session(
                &worktree_id,
                "abc123-session-id",
                &serde_json::json!({
                    "profile": "claude-local-main",
                    "sessionId": "abc123-session-id",
                    "command": "printf 'persisted shell text must not run'",
                })
                .to_string(),
            )
            .unwrap();
        let before = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        let result = fixture
            .router
            .invoke(
                "worktree:resume",
                json!({"input": {
                    "worktreeId": worktree_id,
                    "terminalId": terminal_id,
                }}),
            )
            .await
            .expect("fixed resume command uses the trusted builder");
        let command = result["command"].as_str().unwrap();
        assert!(command.contains("agent-launchers"));
        assert!(command.contains("claude-local-main"));
        if cfg!(windows) {
            assert!(command.contains("-Resume 'abc123-session-id'"));
        } else {
            assert!(command.contains("--resume 'abc123-session-id'"));
        }
        assert!(!command.contains("--session-id"));
        assert!(!command.contains("ANTHROPIC_AUTH_TOKEN"));
        assert!(!command.contains("persisted shell text"));
        let command_worktree_path = canonical_path(&worktree_path).unwrap();
        assert!(command.contains(command_worktree_path.to_str().unwrap()));
        assert_eq!(result["worktree"]["hasRunningTerminal"], true);
        let after = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        assert_eq!(after["nativeSessionId"], "abc123-session-id");
        assert_eq!(after["updatedAt"], before["updatedAt"]);

        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .bind_worktree_session(
                &worktree_id,
                "real-session-id",
                &json!({"profile":"claude-local-main", "sessionId":"different-id"}).to_string(),
            )
            .unwrap();
        let mismatch = fixture
            .router
            .invoke(
                "worktree:resume",
                json!({"input": {"worktreeId": worktree_id, "terminalId": terminal_id}}),
            )
            .await
            .unwrap_err();
        assert!(mismatch.error.message.contains("does not match"));

        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .bind_worktree_session(
                &worktree_id,
                "unsafe;rm",
                &json!({"profile":"claude-local-main", "sessionId":"unsafe;rm"}).to_string(),
            )
            .unwrap();
        let invalid = fixture
            .router
            .invoke(
                "worktree:resume",
                json!({"input": {"worktreeId": worktree_id, "terminalId": terminal_id}}),
            )
            .await
            .unwrap_err();
        assert!(invalid.error.message.contains("schema validation"));
    }

    #[tokio::test]
    async fn worktree_lifecycle_resume_rejects_unbound_inactive_and_untrusted_profiles() {
        let fixture = fixture();
        let worktree_id = uuid::Uuid::new_v4().to_string();
        let worktree_path = fixture._root.path().join(format!(
            "user-data/worktrees/{}/{worktree_id}",
            fixture.project_id
        ));
        insert_worktree(&fixture, &worktree_id, &worktree_path);
        let terminal = create_agent_terminal(
            &fixture,
            Some(&worktree_id),
            &worktree_path,
            "claude-official",
        )
        .await;
        let terminal_id = terminal["id"].as_str().unwrap();
        let input = json!({"input": {"worktreeId": worktree_id, "terminalId": terminal_id}});
        let unbound = fixture
            .router
            .invoke("worktree:resume", input.clone())
            .await
            .unwrap_err();
        assert!(unbound.error.message.contains("no bound native session id"));
        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .bind_worktree_session(
                &worktree_id,
                "official-session",
                &json!({"profile":"claude-official", "sessionId":"official-session"}).to_string(),
            )
            .unwrap();
        let paid = fixture
            .router
            .invoke("worktree:resume", input.clone())
            .await
            .unwrap_err();
        assert!(paid.error.message.contains("not allowed"));
        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .bind_worktree_session(
                &worktree_id,
                "official-session",
                &json!({"profile":"claude-local-main", "sessionId":"official-session"}).to_string(),
            )
            .unwrap();
        let wrong_profile = fixture
            .router
            .invoke("worktree:resume", input.clone())
            .await
            .unwrap_err();
        assert!(
            wrong_profile
                .error
                .message
                .contains("profile does not match")
        );
        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .update_worktree_status(&worktree_id, WorktreeStatus::Merged, None)
            .unwrap();
        let inactive = fixture
            .router
            .invoke("worktree:resume", input)
            .await
            .unwrap_err();
        assert!(inactive.error.message.contains("not active"));
    }

    #[tokio::test]
    async fn worktree_lifecycle_dock_tiles_rebind_only_the_exact_active_sandbox() {
        let fixture = fixture();
        let active_id = uuid::Uuid::new_v4().to_string();
        let stale_id = uuid::Uuid::new_v4().to_string();
        let outside_id = uuid::Uuid::new_v4().to_string();
        let worktree_root = fixture._root.path().join("user-data/worktrees");
        let active_path = worktree_root.join(&fixture.project_id).join(&active_id);
        let stale_path = worktree_root.join(&fixture.project_id).join(&stale_id);
        std::fs::create_dir_all(&active_path).unwrap();
        std::fs::create_dir_all(&stale_path).unwrap();
        let insert = |id: String, path: std::path::PathBuf| {
            fixture
                .bridge
                .repository
                .lock()
                .unwrap()
                .create_worktree(CreateWorktreeRecord {
                    id: id.clone(),
                    project_id: fixture.project_id.clone(),
                    branch: format!("codex/{id}"),
                    worktree_path: path.to_string_lossy().into_owned(),
                    base_ref: "HEAD".to_owned(),
                    permissions_preset: WorktreePermissionsPreset::Ask,
                })
                .unwrap();
        };
        insert(active_id.clone(), active_path.clone());
        insert(stale_id.clone(), stale_path.clone());
        insert(
            outside_id.clone(),
            std::path::PathBuf::from(&fixture.project_path),
        );

        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({"input": {
                    "projectId": fixture.project_id,
                    "agentProfile": Value::Null,
                    "agentEnv": Value::Null,
                    "worktreeId": active_id,
                    "label": Value::Null,
                }}),
            )
            .await
            .expect("open a real shell in the selected active sandbox");
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap();
        let terminals = fixture
            .router
            .invoke("terminal:list", json!({"projectId": fixture.project_id}))
            .await
            .unwrap();
        let terminal = terminals
            .as_array()
            .unwrap()
            .iter()
            .find(|terminal| terminal["id"] == terminal_id)
            .unwrap();
        assert_eq!(terminal["worktreeId"], active_id);
        let registry_path = coterm_core::WorktreeManager::new(&fixture._workspace)
            .active_worktree_path(&fixture.project_id, &active_id)
            .await
            .unwrap();
        assert_eq!(terminal["cwd"].as_str().unwrap(), registry_path);
        assert_eq!(
            terminal["cwd"].as_str().unwrap(),
            canonical_path(&active_path).unwrap().to_string_lossy()
        );

        let other_project = fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .create_project(CreateProjectInput {
                name: "Other project".to_owned(),
                workspace_path: fixture.project_path.clone(),
            })
            .unwrap();
        let wrong_project = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({"input": {"projectId": other_project.id, "worktreeId": active_id}}),
            )
            .await
            .unwrap_err();
        assert!(wrong_project.error.message.contains("does not belong"));
        let outside = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({"input": {"projectId": fixture.project_id, "worktreeId": outside_id}}),
            )
            .await
            .unwrap_err();
        assert_eq!(outside.error.code, "WORKSPACE_PATH_NOT_ALLOWED");
        let diff_error = fixture
            .router
            .invoke(
                "worktree:diff-summary",
                json!({"input": {"worktreeId": outside_id}}),
            )
            .await
            .unwrap_err();
        assert_eq!(diff_error.error.code, "WORKSPACE_PATH_NOT_ALLOWED");

        let restored = fixture
            .bridge
            .restore_global_pane(&coterm_core::RestoredPane {
                project_id: fixture.project_id.clone(),
                cwd: fixture.project_path.clone(),
                profile: crate::test_support::shell_profile(),
                title: None,
                is_agent: true,
                agent_profile: Some("claude-official".to_owned()),
                native_session_id: Some("stale-native-session".to_owned()),
                worktree_id: Some(active_id.clone()),
                label: None,
            })
            .await
            .expect("restore the still-active sandbox");
        assert!(!restored.1, "no launch provider writes no agent command");
        let restored = restored.0;
        assert_eq!(restored.worktree_id.as_deref(), Some(active_id.as_str()));
        assert_eq!(
            restored.cwd,
            canonical_path(&active_path).unwrap().to_string_lossy()
        );
        assert!(restored.is_agent);
        assert_eq!(restored.agent_profile.as_deref(), Some("claude-official"));
        assert_eq!(
            restored.native_session_id.as_deref(),
            Some("stale-native-session")
        );

        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .update_worktree_status(&stale_id, WorktreeStatus::Merged, None)
            .unwrap();
        let closed = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({"input": {"projectId": fixture.project_id, "worktreeId": stale_id}}),
            )
            .await
            .unwrap_err();
        assert!(closed.error.message.contains("status: merged"));
        let stale = fixture
            .bridge
            .restore_global_pane(&coterm_core::RestoredPane {
                project_id: fixture.project_id.clone(),
                cwd: stale_path.to_string_lossy().into_owned(),
                profile: crate::test_support::shell_profile(),
                title: None,
                is_agent: false,
                agent_profile: None,
                native_session_id: None,
                worktree_id: Some(stale_id.clone()),
                label: None,
            })
            .await
            .expect("closed worktrees fall back to a plain restored shell")
            .0;
        assert_eq!(stale.worktree_id, None);
        assert_eq!(
            stale.cwd,
            canonical_path(&stale_path).unwrap().to_string_lossy()
        );
    }

    #[tokio::test]
    async fn worktree_lifecycle_real_terminal_occupancy_drives_read_models() {
        let fixture = fixture();
        let worktree_id = uuid::Uuid::new_v4().to_string();
        fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .create_worktree(CreateWorktreeRecord {
                id: worktree_id.clone(),
                project_id: fixture.project_id.clone(),
                branch: "codex/live-terminal".to_owned(),
                worktree_path: fixture
                    ._root
                    .path()
                    .join("user-data/worktrees/sandbox")
                    .to_string_lossy()
                    .into_owned(),
                base_ref: "HEAD".to_owned(),
                permissions_preset: WorktreePermissionsPreset::Ask,
            })
            .unwrap();
        let terminal = fixture
            .router
            .invoke(
                "terminal:create",
                json!({"input": {
                    "projectId": fixture.project_id,
                    "profile": crate::test_support::SHELL_PROFILE,
                    "cwd": fixture.project_path,
                    "title": "Worktree occupancy",
                    "worktreeId": worktree_id,
                }}),
            )
            .await
            .expect("real worktree-bound PTY");
        let terminal_id = terminal["id"].as_str().unwrap().to_owned();
        assert!(
            fixture
                .bridge
                .has_running_worktree_terminal(&fixture.project_id, &worktree_id)
        );
        assert!(!fixture.bridge.has_running_worktree_terminal(
            &fixture.project_id,
            "00000000-0000-0000-0000-000000000000"
        ));
        let listed = fixture
            .router
            .invoke(
                "worktree:list",
                json!({"input": {"projectId": fixture.project_id}}),
            )
            .await
            .unwrap();
        assert_eq!(listed[0]["hasRunningTerminal"], true);
        let fetched = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        assert_eq!(fetched["hasRunningTerminal"], true);
        assert!(
            fixture
                .bridge
                .has_running_project_terminal(&fixture.project_id)
        );
        let merge_error = fixture
            .router
            .invoke(
                "worktree:merge",
                json!({"input": {"worktreeId": worktree_id, "confirm": true}}),
            )
            .await
            .expect_err("any running project terminal must guard the real merge command");
        assert!(merge_error.error.message.contains("still running"));
        let abort_error = fixture
            .router
            .invoke(
                "worktree:abort",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .expect_err("a bound running terminal must guard the real abort command");
        assert!(abort_error.error.message.contains("still running"));

        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({"input": {"terminalId": terminal_id}}),
            )
            .await
            .unwrap();
        assert!(
            !fixture
                .bridge
                .has_running_worktree_terminal(&fixture.project_id, &worktree_id)
        );
        let fetched = fixture
            .router
            .invoke(
                "worktree:get",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .unwrap();
        assert_eq!(fetched["hasRunningTerminal"], false);
        let aborted = fixture
            .router
            .invoke(
                "worktree:abort",
                json!({"input": {"worktreeId": worktree_id}}),
            )
            .await
            .expect_err("the shared path policy still rejects an out-of-root sandbox");
        assert_eq!(aborted.error.code, "WORKSPACE_PATH_NOT_ALLOWED");
    }

    #[tokio::test]
    async fn terminal_bridge_real_bash_commands_events_replay_and_persistence() {
        let fixture = fixture();
        let mut events = fixture.events.subscribe();
        let terminal = create_terminal(&fixture, "P4.4 real terminal").await;
        let terminal_id = terminal["id"].as_str().unwrap();
        assert_eq!(terminal["status"], "running");
        assert!(terminal["pid"].as_u64().unwrap() > 0);
        let list_changed = receive_event(
            &mut events,
            coterm_core::EventChannel::TerminalListChanged,
            |payload| payload["projectId"] == fixture.project_id,
        )
        .await;
        assert!(list_changed["projectIds"].is_null() || list_changed["projectIds"].is_array());

        let listed = fixture
            .router
            .invoke("terminal:list", json!({ "projectId": fixture.project_id }))
            .await
            .unwrap();
        assert_eq!(listed.as_array().unwrap().len(), 1);
        assert!(
            fixture
                .router
                .invoke("terminal:pty-state", json!({ "terminalId": terminal_id }))
                .await
                .unwrap()
                .is_string()
        );

        let mutation_id = uuid::Uuid::new_v4().to_string();
        let write = fixture
            .router
            .invoke(
                "terminal:write",
                json!({
                    "input": {
                        "terminalId": terminal_id,
                        "data": crate::test_support::print_line("__P44_LIVE_中文🦀"),
                        "source": "mobile-composer",
                        "clientMutationId": mutation_id,
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(write, json!({ "status": "written" }));
        let output = receive_event(
            &mut events,
            coterm_core::EventChannel::TerminalData,
            |payload| {
                payload["terminalId"] == terminal_id
                    && payload["data"]
                        .as_str()
                        .is_some_and(|data| data.contains("__P44_LIVE_中文🦀"))
            },
        )
        .await;
        assert!(output["revision"].as_u64().unwrap() > 0);

        let workspace = fixture
            .router
            .invoke(
                "terminal:workspace:get",
                json!({ "projectId": fixture.project_id }),
            )
            .await
            .unwrap();
        assert_eq!(workspace["restored"], false);
        assert_eq!(workspace["activeId"], terminal_id);
        assert!(
            workspace["scrollback"][terminal_id]
                .as_str()
                .unwrap()
                .contains("__P44_LIVE_中文🦀")
        );
        assert!(
            workspace["scrollbackRevision"][terminal_id]
                .as_u64()
                .unwrap()
                >= output["revision"].as_u64().unwrap()
        );

        fixture
            .router
            .invoke("terminal:refresh", json!({ "terminalId": terminal_id }))
            .await
            .unwrap();
        let replacement = receive_event(
            &mut events,
            coterm_core::EventChannel::TerminalData,
            |payload| payload["replace"] == true && payload["force"] == true,
        )
        .await;
        assert!(
            replacement["data"]
                .as_str()
                .unwrap()
                .contains("__P44_LIVE_中文🦀")
        );

        fixture
            .router
            .invoke(
                "terminal:resize",
                json!({ "input": { "terminalId": terminal_id, "cols": 117, "rows": 37 } }),
            )
            .await
            .unwrap();
        receive_event(
            &mut events,
            coterm_core::EventChannel::TerminalGeometryChanged,
            |payload| {
                payload["terminalId"] == terminal_id
                    && payload["projectId"] == fixture.project_id
                    && payload["cols"] == 117
                    && payload["rows"] == 37
            },
        )
        .await;

        let output_event =
            wait_for_ledger(&fixture, terminal_id, TerminalEventType::Output, |event| {
                event.payload["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("__P44_LIVE_中文🦀"))
            })
            .await;
        assert!(output_event.sequence > 0);
        wait_for_ledger(
            &fixture,
            terminal_id,
            TerminalEventType::SessionStarted,
            |_| true,
        )
        .await;

        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({ "input": { "terminalId": terminal_id } }),
            )
            .await
            .unwrap();
        receive_event(
            &mut events,
            coterm_core::EventChannel::TerminalExit,
            |payload| payload["terminalId"] == terminal_id && payload["exitCode"] == 0,
        )
        .await;
        wait_for_ledger(
            &fixture,
            terminal_id,
            TerminalEventType::SessionClosed,
            |event| event.payload["exitCode"] == 0,
        )
        .await;
        let after_exit = fixture
            .router
            .invoke(
                "terminal:workspace:get",
                json!({ "projectId": fixture.project_id }),
            )
            .await
            .unwrap();
        assert_eq!(after_exit["terminals"], json!([]));
        assert_eq!(after_exit["scrollback"], json!({}));
    }

    #[tokio::test]
    async fn terminal_bridge_validates_paths_mutations_and_failed_write_retry() {
        let fixture = fixture();
        let outside = fixture
            .router
            .invoke(
                "terminal:create",
                json!({
                    "input": {
                        "projectId": fixture.project_id,
                        "profile": crate::test_support::SHELL_PROFILE,
                        "cwd": "/",
                    }
                }),
            )
            .await
            .expect_err("outside cwd must be rejected");
        assert_eq!(outside.error.code, "TERMINAL_PATH_NOT_ALLOWED");
        assert!(
            fixture
                .router
                .invoke("terminal:list", json!({ "projectId": fixture.project_id }))
                .await
                .unwrap()
                .as_array()
                .unwrap()
                .is_empty()
        );

        let terminal = create_terminal(&fixture, "Mutation checks").await;
        let terminal_id = terminal["id"].as_str().unwrap();
        let missing_id = uuid::Uuid::new_v4().to_string();
        let mutation_id = uuid::Uuid::new_v4().to_string();
        let failed = fixture
            .router
            .invoke(
                "terminal:write",
                json!({
                    "input": {
                        "terminalId": missing_id,
                        "data": crate::test_support::print_line("retry"),
                        "clientMutationId": mutation_id,
                    }
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(failed.error.code, "TERMINAL_NOT_FOUND");

        let retry = fixture
            .router
            .invoke(
                "terminal:write",
                json!({
                    "input": {
                        "terminalId": terminal_id,
                        "data": crate::test_support::print_line("retry"),
                        "clientMutationId": mutation_id,
                    }
                }),
            )
            .await
            .expect("failed writes must not be deduped");
        assert_eq!(retry["status"], "written");
        let duplicate = fixture
            .router
            .invoke(
                "terminal:write",
                json!({
                    "input": {
                        "terminalId": terminal_id,
                        "data": crate::test_support::print_line("retry"),
                        "clientMutationId": mutation_id,
                    }
                }),
            )
            .await
            .unwrap();
        assert_eq!(duplicate["status"], "deduped");
        let conflict = fixture
            .router
            .invoke(
                "terminal:write",
                json!({
                    "input": {
                        "terminalId": terminal_id,
                        "data": crate::test_support::print_line("changed"),
                        "clientMutationId": mutation_id,
                    }
                }),
            )
            .await
            .unwrap_err();
        assert_eq!(conflict.error.code, "TERMINAL_MUTATION_CONFLICT");

        let invalid = fixture
            .router
            .invoke(
                "terminal:resize",
                json!({ "input": { "terminalId": terminal_id, "cols": 1, "rows": 37 } }),
            )
            .await
            .unwrap_err();
        assert_eq!(invalid.error.code, "INVALID_TERMINAL_INPUT");
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({ "input": { "terminalId": terminal_id } }),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn ordinary_terminal_input_does_not_touch_the_mutation_registry() {
        let fixture = fixture();
        let terminal = create_terminal(&fixture, "Ordinary input fast path").await;
        let terminal_id = terminal["id"].as_str().unwrap().to_owned();
        let mutations = Arc::clone(&fixture.bridge.mutations);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = mutations.lock().unwrap();
            panic!("poison the mutation registry for this regression test");
        }));
        assert!(fixture.bridge.mutations.lock().is_err());

        let written = fixture
            .router
            .invoke(
                "terminal:write",
                json!({"input": {"terminalId": terminal_id, "data": "x"}}),
            )
            .await
            .expect("ordinary keys must not take the mutation lock");
        assert_eq!(written["status"], "written");

        let retry = fixture
            .router
            .invoke(
                "terminal:write",
                json!({"input": {
                    "terminalId": terminal_id,
                    "data": "x",
                    "clientMutationId": uuid::Uuid::new_v4().to_string(),
                }}),
            )
            .await
            .expect_err("exactly-once retries still require the registry");
        assert_eq!(retry.error.code, "TERMINAL_STATE_UNAVAILABLE");
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({"input": {"terminalId": terminal_id}}),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn par_many_terminal_bridge_writes_commit_one_mutation_exactly_once() {
        let fixture = fixture();
        let terminal = create_terminal(&fixture, "Parallel mutation check").await;
        let terminal_id = terminal["id"].as_str().unwrap().to_owned();
        let mutation_id = uuid::Uuid::new_v4().to_string();
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..32 {
            let router = fixture.router.clone();
            let terminal_id = terminal_id.clone();
            let mutation_id = mutation_id.clone();
            tasks.spawn(async move {
                router
                    .invoke(
                        "terminal:write",
                        json!({
                            "input": {
                                "terminalId": terminal_id,
                                "data": crate::test_support::print_line("__P44_PARALLEL_ONCE"),
                                "source": "automation",
                                "clientMutationId": mutation_id,
                            }
                        }),
                    )
                    .await
                    .expect("parallel identical terminal writes must succeed")["status"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            });
        }
        let mut written = 0;
        let mut deduped = 0;
        while let Some(result) = tasks.join_next().await {
            match result.unwrap().as_str() {
                "written" => written += 1,
                "deduped" => deduped += 1,
                status => panic!("unexpected terminal write status: {status}"),
            }
        }
        assert_eq!((written, deduped), (1, 31));
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({ "input": { "terminalId": terminal_id } }),
            )
            .await
            .unwrap();
    }

    #[test]
    fn output_ledger_flush_is_bounded_during_idle_and_continuous_output() {
        let now = Instant::now();
        let fresh = OutputBuffer {
            project_id: "project".to_owned(),
            text: "redraw".to_owned(),
            first_activity: now,
            last_activity: now,
        };
        assert!(!output_buffer_should_flush(&fresh));

        let quiet = OutputBuffer {
            last_activity: now - OUTPUT_FLUSH_IDLE,
            ..fresh
        };
        assert!(output_buffer_should_flush(&quiet));

        let continuous = OutputBuffer {
            first_activity: now - OUTPUT_FLUSH_MAX_AGE,
            last_activity: now,
            ..quiet
        };
        assert!(output_buffer_should_flush(&continuous));

        let capped = OutputBuffer {
            text: "x".repeat(OUTPUT_FLUSH_SIZE_UTF16),
            first_activity: now,
            last_activity: now,
            ..continuous
        };
        assert!(output_buffer_should_flush(&capped));
    }

    #[test]
    fn terminal_output_reaches_the_event_bus_before_a_ledger_commit() {
        let (repository, project_id) = event_repository();
        let events = AppEventBus::default();
        let mut receiver = events.subscribe();
        let terminal_id = uuid::Uuid::new_v4().to_string();
        let guard = repository.lock().unwrap();
        let worker = {
            let repository = Arc::clone(&repository);
            let events = events.clone();
            let project_id = project_id.clone();
            let terminal_id = terminal_id.clone();
            std::thread::spawn(move || {
                let mut buffers = HashMap::new();
                handle_pty_event(
                    PtyEvent::Output {
                        terminal_id,
                        project_id,
                        data: "x".repeat(OUTPUT_FLUSH_SIZE_UTF16),
                        revision: 1,
                    },
                    &repository,
                    &events,
                    &mut buffers,
                );
            })
        };

        let deadline = Instant::now() + Duration::from_secs(2);
        let forwarded = loop {
            match receiver.try_recv() {
                Ok(event) => break event,
                Err(broadcast::error::TryRecvError::Empty) if Instant::now() < deadline => {
                    std::thread::yield_now();
                }
                Err(error) => panic!("terminal output was blocked behind SQLite: {error}"),
            }
        };
        assert_eq!(forwarded.payload["terminalId"], json!(terminal_id));
        drop(guard);
        worker.join().unwrap();
    }

    #[test]
    fn one_minute_agent_redraw_replay_bounds_terminal_ledger_appends() {
        let (repository, project_id) = event_repository();
        let events = AppEventBus::default();
        let terminal_id = uuid::Uuid::new_v4().to_string();
        let mut buffers = HashMap::new();
        // Model 10 keys/sec for 60s, with each Claude-style TUI echo exceeding
        // the legacy 32K immediate-flush threshold. That policy appended 600
        // rows containing 4,800,000 payload chars; the bounded batch commits 75.
        let redraw = "\u{1b}[2J".to_owned() + &"x".repeat(32 * 1024);
        for revision in 0..600 {
            handle_pty_event(
                PtyEvent::Output {
                    terminal_id: terminal_id.clone(),
                    project_id: project_id.clone(),
                    data: redraw.clone(),
                    revision,
                },
                &repository,
                &events,
                &mut buffers,
            );
        }

        let stored = repository
            .lock()
            .unwrap()
            .list_recent_terminal_events(&project_id, 1_000)
            .unwrap()
            .into_iter()
            .filter(|event| {
                event.terminal_id == terminal_id && event.event_type == TerminalEventType::Output
            })
            .collect::<Vec<_>>();
        assert_eq!(stored.len(), 75);
        assert_eq!(
            stored
                .iter()
                .map(|event| event.payload["text"].as_str().unwrap().len())
                .sum::<usize>(),
            75 * OUTPUT_LEDGER_TEXT_UTF16,
        );
        assert!(buffers.is_empty());
    }

    #[test]
    fn terminal_bridge_event_worker_preserves_command_geometry_and_exit_ledger_order() {
        let (repository, project_id) = event_repository();
        let events = AppEventBus::default();
        let mut receiver = events.subscribe();
        let terminal_id = uuid::Uuid::new_v4().to_string();
        let mut buffers = HashMap::new();
        let command = TerminalCommandResult {
            id: "command-1".to_owned(),
            cwd: Some("/workspace".to_owned()),
            command: "printf clean".to_owned(),
            exit_code: Some(0),
            started_at: "2026-11-19T00:00:00.000Z".to_owned(),
            ended_at: "2026-11-19T00:00:00.025Z".to_owned(),
            duration_ms: 25,
        };
        handle_pty_event(
            PtyEvent::CommandFinished {
                terminal_id: terminal_id.clone(),
                project_id: project_id.clone(),
                result: command,
            },
            &repository,
            &events,
            &mut buffers,
        );
        handle_pty_event(
            PtyEvent::GeometryChanged {
                terminal_id: terminal_id.clone(),
                project_id: project_id.clone(),
                cols: 120,
                rows: 40,
            },
            &repository,
            &events,
            &mut buffers,
        );
        handle_pty_event(
            PtyEvent::StateChanged(PtyStateChangedPayload {
                terminal_id: terminal_id.clone(),
                project_id: project_id.clone(),
                state: PtyState::Running,
                previous_state: Some(PtyState::Starting),
                source: PtyStateSource::Process,
            }),
            &repository,
            &events,
            &mut buffers,
        );
        handle_pty_event(
            PtyEvent::Output {
                terminal_id: terminal_id.clone(),
                project_id: project_id.clone(),
                data: "final output".to_owned(),
                revision: 9,
            },
            &repository,
            &events,
            &mut buffers,
        );
        handle_pty_event(
            PtyEvent::Exit {
                terminal_id: terminal_id.clone(),
                project_id: project_id.clone(),
                exit_code: 7,
            },
            &repository,
            &events,
            &mut buffers,
        );
        assert!(buffers.is_empty(), "exit must synchronously flush output");

        let ledger = repository
            .lock()
            .unwrap()
            .list_recent_terminal_events(&project_id, 20)
            .unwrap();
        assert_eq!(
            ledger
                .iter()
                .map(|event| event.event_type)
                .collect::<Vec<_>>(),
            [
                TerminalEventType::CommandFinished,
                TerminalEventType::Output,
                TerminalEventType::SessionClosed,
            ]
        );
        assert_eq!(ledger[1].payload["text"], "final output");
        assert_eq!(ledger[2].payload["exitCode"], 7);

        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let observed = runtime.block_on(async {
            let mut observed = Vec::new();
            for _ in 0..5 {
                observed.push(receiver.recv().await.unwrap());
            }
            observed
        });
        assert_eq!(
            observed[0].channel,
            coterm_core::EventChannel::TerminalCommand
        );
        assert_eq!(observed[0].payload["result"]["durationMs"], 25);
        assert_eq!(
            observed[1].channel,
            coterm_core::EventChannel::TerminalGeometryChanged
        );
        assert_eq!(observed[1].payload["projectId"], project_id);
        assert_eq!(
            observed[2].channel,
            coterm_core::EventChannel::PtyStateChanged
        );
        assert_eq!(observed[2].payload["state"], "running");
        assert_eq!(observed[3].payload["revision"], 9);
        assert_eq!(observed[4].payload["exitCode"], 7);
    }

    #[test]
    fn terminal_bridge_flush_size_and_utf16_caps_preserve_unicode_scalars() {
        let (repository, project_id) = event_repository();
        let events = AppEventBus::default();
        let terminal_id = uuid::Uuid::new_v4().to_string();
        let mut buffers = HashMap::new();
        handle_pty_event(
            PtyEvent::Output {
                terminal_id: terminal_id.clone(),
                project_id: project_id.clone(),
                data: "界".repeat(OUTPUT_FLUSH_SIZE_UTF16),
                revision: 1,
            },
            &repository,
            &events,
            &mut buffers,
        );
        assert!(buffers.is_empty(), "256K UTF-16 units flush immediately");
        let events = repository
            .lock()
            .unwrap()
            .list_recent_terminal_events(&project_id, 10)
            .unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0].payload["text"].as_str().unwrap().chars().count(),
            8_000
        );
        assert_eq!(utf16_prefix("a🦀b", 2), "a");
        assert_eq!(utf16_tail("a🦀b", 3), "🦀b");
        assert_eq!(
            utf16_prefix("界".repeat(250).as_str(), 200).chars().count(),
            200
        );
    }

    #[tokio::test]
    async fn workspace_session_bridge_saves_and_cold_restores_exactly_once() {
        let fixture = fixture();
        let mut terminal_events = fixture.events.subscribe();
        let original = create_terminal(&fixture, "Saved 中文").await;
        let original_id = original["id"].as_str().unwrap().to_owned();
        fixture
            .router
            .invoke(
                "terminal:write",
                json!({ "input": { "terminalId": original_id, "data": crate::test_support::print_line("saved-✅") } }),
            )
            .await
            .unwrap();
        receive_event(
            &mut terminal_events,
            coterm_core::EventChannel::TerminalData,
            |payload| {
                payload["terminalId"] == original_id
                    && payload["data"]
                        .as_str()
                        .is_some_and(|data| data.contains("saved-✅"))
            },
        )
        .await;
        fixture
            .router
            .invoke(
                "terminal:workspace:save",
                json!({ "input": {
                    "projectId": fixture.project_id,
                    "split": "vertical",
                    "terminalIds": [original_id],
                    "activeId": original_id,
                    "secondaryId": null,
                }}),
            )
            .await
            .expect("persist snapshots");
        let stored = fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .load_terminal_workspace(&fixture.project_id)
            .unwrap()
            .unwrap();
        assert_eq!(stored.panes[0].title, "Saved 中文");
        assert!(stored.panes[0].scrollback.contains("saved-✅"));
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({ "input": { "terminalId": original_id } }),
            )
            .await
            .unwrap();

        let (first, second) = tokio::join!(
            fixture.router.invoke(
                "terminal:workspace:get",
                json!({ "projectId": fixture.project_id })
            ),
            fixture.router.invoke(
                "terminal:workspace:get",
                json!({ "projectId": fixture.project_id })
            ),
        );
        let first = first.expect("first cold hydration");
        let second = second.expect("second coalesced hydration");
        assert!(first["restored"].as_bool().unwrap() || second["restored"].as_bool().unwrap());
        assert_eq!(first["terminals"].as_array().unwrap().len(), 1);
        assert_eq!(second["terminals"].as_array().unwrap().len(), 1);
        let first_id = first["terminals"][0]["id"].as_str().unwrap();
        assert_eq!(second["terminals"][0]["id"], first_id);
        assert_ne!(first_id, original_id);
        let restored = if first["restored"] == true {
            &first
        } else {
            &second
        };
        assert_eq!(restored["terminals"][0]["title"], "Saved 中文");
        assert_ne!(
            restored["terminals"][0]["title"].as_str().unwrap(),
            coterm_terminal::shell_title(crate::test_support::shell_profile())
        );
        assert!(
            restored["scrollback"][first_id]
                .as_str()
                .unwrap()
                .contains("saved-✅")
        );
        assert!(
            restored["scrollback"][first_id]
                .as_str()
                .unwrap()
                .contains("[Coterm] Previous process ended; a new shell was restored.")
        );
        assert_eq!(restored["scrollbackRevision"][first_id], 0);
        assert_eq!(restored["split"], "single");
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({ "input": { "terminalId": first_id } }),
            )
            .await
            .unwrap();
        fixture
            .router
            .invoke(
                "terminal:workspace:save",
                json!({ "input": {
                    "projectId": fixture.project_id,
                    "split": "single",
                    "terminalIds": [first_id],
                    "activeId": first_id,
                    "secondaryId": null,
                }}),
            )
            .await
            .unwrap();
        assert!(
            fixture
                .bridge
                .repository
                .lock()
                .unwrap()
                .load_terminal_workspace(&fixture.project_id)
                .unwrap()
                .unwrap()
                .panes
                .is_empty()
        );
    }

    #[tokio::test]
    async fn workspace_session_bridge_defaults_and_saves_multi_terminal_split() {
        let fixture = fixture();
        let ids = [
            create_terminal(&fixture, "First").await["id"]
                .as_str()
                .unwrap()
                .to_owned(),
            create_terminal(&fixture, "Second").await["id"]
                .as_str()
                .unwrap()
                .to_owned(),
        ];
        let workspace = fixture
            .router
            .invoke(
                "terminal:workspace:get",
                json!({ "projectId": fixture.project_id }),
            )
            .await
            .unwrap();
        assert_eq!(workspace["split"], "vertical");
        assert_eq!(workspace["terminals"].as_array().unwrap().len(), 2);
        fixture
            .router
            .invoke(
                "terminal:workspace:save",
                json!({ "input": {
                    "projectId": fixture.project_id,
                    "split": "horizontal",
                    "terminalIds": ids,
                    "activeId": ids[1],
                    "secondaryId": ids[0],
                }}),
            )
            .await
            .unwrap();
        let saved = fixture
            .router
            .invoke(
                "terminal:workspace:get",
                json!({ "projectId": fixture.project_id }),
            )
            .await
            .unwrap();
        assert_eq!(saved["split"], "horizontal");
        assert_eq!(saved["activeId"], ids[1]);
        assert_eq!(saved["secondaryId"], ids[0]);
        for id in ids {
            fixture
                .router
                .invoke("terminal:kill", json!({ "input": { "terminalId": id } }))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn worktree_lifecycle_project_delete_closes_real_terminal_and_dock() {
        let fixture = fixture();
        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id } }),
            )
            .await
            .expect("open a real project shell");
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap().to_owned();
        assert!(fixture.bridge.terminals.get(&terminal_id).is_some());
        let mut stale_tile_terminal = fixture.bridge.terminals.get(&terminal_id).unwrap();
        stale_tile_terminal.id = uuid::Uuid::new_v4().to_string();
        fixture
            .bridge
            .dock
            .open_tile(&stale_tile_terminal)
            .expect("insert a stale project tile with no live PTY");
        assert_eq!(fixture.bridge.dock.layout().unwrap().tiles.len(), 2);

        fixture
            .router
            .invoke(
                "project:delete",
                json!({ "input": { "projectId": fixture.project_id } }),
            )
            .await
            .expect("project deletion closes host-owned resources");
        assert!(fixture.bridge.terminals.get(&terminal_id).is_none());
        let terminals = fixture
            .router
            .invoke("terminal:list", json!({ "projectId": fixture.project_id }))
            .await
            .unwrap();
        assert_eq!(terminals, json!([]));
        let layout = fixture
            .router
            .invoke("dock:get-layout", json!({}))
            .await
            .unwrap();
        assert_eq!(layout["tiles"], json!([]));
        assert_eq!(layout["selectedTerminalId"], Value::Null);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_session_bridge_immediate_exit_never_leaves_zombie_tile() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = fixture();
        let bin = fixture._root.path().join("shell-bin");
        let shell = bin.join("bash");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::write(&shell, "#!/bin/sh\nexit 0\n").unwrap();
        std::fs::set_permissions(&shell, std::fs::Permissions::from_mode(0o755)).unwrap();
        let home = fixture._root.path().join("home");
        let mut environment = crate::test_support::isolated_pty_environment(&home);
        crate::test_support::prepend_path(&mut environment, &bin);
        environment.insert("SHELL".to_owned(), shell.to_string_lossy().into_owned());
        let manager = PtyManager::with_environment(environment);
        let bridge =
            TerminalBridge::with_manager(&fixture._workspace, fixture.events.clone(), manager)
                .expect("instant-exit bridge");
        let router = CommandRouter::default();
        register_terminal_commands(&router, &bridge).unwrap();
        let _ = router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id } }),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(30), async {
            while !bridge.dock.layout().unwrap().tiles.is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("exited process must reclaim a concurrently inserted tile");
        assert!(bridge.dock.layout().unwrap().tiles.is_empty());
    }

    #[tokio::test]
    async fn workspace_session_shutdown_saves_live_cwd_and_drains_output() {
        let fixture = fixture();
        let mut terminal_events = fixture.events.subscribe();
        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id } }),
            )
            .await
            .unwrap();
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap().to_owned();
        let drain_cwd = fixture._root.path().join("home");
        let drain_cwd_text = drain_cwd.to_string_lossy().into_owned();
        fixture
            .router
            .invoke(
                "terminal:write",
                json!({ "input": {
                    "terminalId": terminal_id,
                    "data": crate::test_support::print_line_in_directory(&drain_cwd, "SHUTDOWN_DRAIN"),
                    "waitForShellReady": true,
                }}),
            )
            .await
            .unwrap();
        receive_event(
            &mut terminal_events,
            coterm_core::EventChannel::TerminalData,
            |payload| {
                payload["terminalId"] == terminal_id
                    && payload["data"]
                        .as_str()
                        .is_some_and(|text| text.contains("SHUTDOWN_DRAIN"))
            },
        )
        .await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while fixture
                .bridge
                .terminals
                .get_live_cwd(&terminal_id)
                .as_deref()
                != Some(drain_cwd_text.as_str())
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("live OSC cwd");
        fixture.bridge.shutdown();
        assert!(fixture.bridge.session_wait.is_shutdown());
        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture._root.path().join("user-data/session-restore.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(saved["panes"][0]["cwd"], drain_cwd_text);
        assert!(fixture.bridge.terminals.list().is_empty());
        let outputs = fixture
            .bridge
            .repository
            .lock()
            .unwrap()
            .list_recent_terminal_events(&fixture.project_id, 500)
            .unwrap();
        assert!(outputs.iter().any(|event| {
            event.terminal_id == terminal_id
                && event.event_type == TerminalEventType::Output
                && event.payload["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("SHUTDOWN_DRAIN"))
        }));
        // Backup restore and the subsequent relaunch share this disposal path.
        // A second close cannot snapshot again or join the event worker twice.
        fixture.bridge.shutdown();
        assert_eq!(
            outputs.len(),
            fixture
                .bridge
                .repository
                .lock()
                .unwrap()
                .list_recent_terminal_events(&fixture.project_id, 500)
                .unwrap()
                .len()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_session_bridge_early_exit_reconciles_late_insert() {
        let fixture = fixture();
        let info = fixture
            .bridge
            .create_terminal(TerminalCreateInput {
                project_id: fixture.project_id.clone(),
                profile: coterm_contracts::dto::ShellProfile::Bash,
                cwd: fixture.project_path.clone(),
                title: None,
                is_agent: false,
                agent_profile: None,
                agent_env: None,
                worktree_id: None,
                label: None,
            })
            .await
            .unwrap();
        // Force the exact independent-process removal before tile insertion.
        // The direct event invocation avoids relying on a shell-exit race.
        fixture.bridge.terminals.kill(&info.id).unwrap();
        handle_pty_event_with_services(
            PtyEvent::Exit {
                terminal_id: info.id.clone(),
                project_id: fixture.project_id.clone(),
                exit_code: 0,
            },
            &fixture.bridge.repository,
            &fixture.events,
            &mut HashMap::new(),
            Some(&fixture.bridge.dock),
            Some(&fixture.bridge.attention),
        );
        fixture.bridge.dock.open_tile(&info).unwrap();
        assert_eq!(fixture.bridge.dock.layout().unwrap().tiles.len(), 1);
        fixture.bridge.reconcile_dock_terminal(&info.id).unwrap();
        fixture.bridge.dock.handle_terminal_exit(&info.id).unwrap();
        assert!(fixture.bridge.dock.layout().unwrap().tiles.is_empty());
        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture._root.path().join("user-data/session-restore.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(saved["panes"], json!([]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_bridge_transcript_command_reads_native_messages() {
        let fixture = fixture();
        let native_session_id = "20482048-2048-4048-8048-204820482048";
        let claude = fixture._root.path().join("claude-projects");
        let codex = fixture._root.path().join("codex-sessions");
        *fixture.bridge.transcripts.lock().unwrap() =
            TerminalTranscriptService::new(claude.clone(), codex);
        let folder = claude.join(munge_claude_cwd(&fixture.project_path));
        std::fs::create_dir_all(&folder).unwrap();
        let record = json!({
            "type": "assistant",
            "sessionId": native_session_id,
            "cwd": fixture.project_path,
            "timestamp": "2048-01-01T00:00:00.000Z",
            "uuid": "20482048-2048-4048-8048-204820482049",
            "message": {
                "role": "assistant",
                "content": [{ "type": "text", "text": "Use `npm run verify`." }],
            },
        });
        std::fs::write(
            folder.join(format!("{native_session_id}.jsonl")),
            format!("{record}\n"),
        )
        .unwrap();
        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id, "agentProfile": "claude-official" } }),
            )
            .await
            .unwrap();
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap();
        fixture
            .bridge
            .set_native_session_id(json!({
                "terminalId": terminal_id,
                "nativeSessionId": native_session_id,
            }))
            .await
            .unwrap();

        let transcript = fixture
            .router
            .invoke(
                "terminal:transcript:get",
                json!({ "terminalId": terminal_id }),
            )
            .await
            .unwrap();
        assert_eq!(transcript["status"], "ready");
        assert_eq!(transcript["provider"], "claude");
        assert_eq!(transcript["messages"].as_array().unwrap().len(), 1);
        assert_eq!(transcript["messages"][0]["text"], "Use `npm run verify`.");
        fixture.bridge.terminals.kill(terminal_id).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_session_bridge_snapshot_follows_resume_and_clear_hops() {
        let fixture = fixture();
        let launch = "55555555-5555-4555-8555-555555555555";
        let current = "66666666-6666-4666-8666-666666666666";
        let claude = fixture._root.path().join("claude-projects");
        let codex = fixture._root.path().join("codex-sessions");
        *fixture.bridge.transcripts.lock().unwrap() =
            TerminalTranscriptService::new(claude.clone(), codex);
        let folder = claude.join(munge_claude_cwd(&fixture.project_path));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join(format!("{launch}.jsonl")), "{}\n").unwrap();
        std::fs::write(folder.join(format!("{current}.jsonl")), "{}\n").unwrap();
        let quiet = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(folder.join(format!("{launch}.jsonl")))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(quiet)
                    .set_modified(quiet),
            )
            .unwrap();

        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id, "agentProfile": "claude-local-main" } }),
            )
            .await
            .unwrap();
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap();
        fixture
            .bridge
            .set_native_session_id(json!({
                "terminalId": terminal_id,
                "nativeSessionId": launch,
            }))
            .await
            .unwrap();

        snapshot_dock_sessions(
            &fixture.bridge.terminals,
            &fixture.bridge.transcripts,
            &fixture.bridge.dock,
        );

        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture._root.path().join("user-data/session-restore.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(saved["panes"][0]["nativeSessionId"], current);
        assert_eq!(
            fixture
                .bridge
                .terminals
                .get(terminal_id)
                .unwrap()
                .native_session_id
                .as_deref(),
            Some(current)
        );
        fixture.bridge.terminals.kill(terminal_id).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_session_bridge_snapshot_drops_a_missing_transcript_id() {
        let fixture = fixture();
        *fixture.bridge.transcripts.lock().unwrap() = TerminalTranscriptService::new(
            fixture._root.path().join("claude-projects"),
            fixture._root.path().join("codex-sessions"),
        );
        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id, "agentProfile": "claude-local-main" } }),
            )
            .await
            .unwrap();
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap();
        fixture
            .bridge
            .set_native_session_id(json!({
                "terminalId": terminal_id,
                "nativeSessionId": "77777777-7777-4777-8777-777777777777",
            }))
            .await
            .unwrap();

        snapshot_dock_sessions(
            &fixture.bridge.terminals,
            &fixture.bridge.transcripts,
            &fixture.bridge.dock,
        );

        let saved: Value = serde_json::from_str(
            &std::fs::read_to_string(fixture._root.path().join("user-data/session-restore.json"))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(saved["panes"][0]["nativeSessionId"], Value::Null);
        fixture.bridge.terminals.kill(terminal_id).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn workspace_session_bridge_global_restore_relaunches_trusted_agent() {
        use std::os::unix::fs::PermissionsExt;

        let fixture = fixture();
        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id, "agentProfile": "claude-official" } }),
            )
            .await
            .unwrap();
        let original_id = layout["selectedTerminalId"].as_str().unwrap().to_owned();
        fixture
            .bridge
            .set_native_session_id(json!({
                "terminalId": original_id,
                "nativeSessionId": "11111111-1111-4111-8111-111111111111"
            }))
            .await
            .unwrap();
        // Model the periodic snapshot flush deterministically rather than
        // racing a cold process against the native-ID change event.
        fixture
            .bridge
            .dock
            .record_terminal(&fixture.bridge.terminals.get(&original_id).unwrap())
            .unwrap();

        let bin = fixture._root.path().join("restore-bin");
        std::fs::create_dir(&bin).unwrap();
        let log = fixture._root.path().join("restored-agent.log");
        let fake_claude = bin.join("claude");
        std::fs::write(
            &fake_claude,
            format!(
                "#!/bin/sh\nprintf 'url=<%s>\\ntoken=<%s>\\nargs=' \"$ANTHROPIC_BASE_URL\" \"$ANTHROPIC_AUTH_TOKEN\" > '{}'\nprintf '<%s>' \"$@\" >> '{}'\n",
                log.to_string_lossy(),
                log.to_string_lossy()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_claude, std::fs::Permissions::from_mode(0o755)).unwrap();

        let home = fixture._root.path().join("home");
        let mut environment = crate::test_support::isolated_pty_environment(&home);
        crate::test_support::prepend_path(&mut environment, &bin);
        let cold_manager = PtyManager::with_environment(environment);
        let cold_repository = Repository::open(fixture._root.path().join("ledger.sqlite")).unwrap();
        let cold_workspace = coterm_core::WorkspaceOperations::new(
            cold_repository,
            "1.5.80-test",
            fixture._root.path().join("user-data"),
            fixture.events.clone(),
        );
        let cold =
            TerminalBridge::with_manager(&cold_workspace, fixture.events.clone(), cold_manager)
                .expect("fresh terminal process registry");
        let provider = Arc::new(crate::provider_commands::NativeAgentLaunchProvider::new(
            &cold_workspace,
        ));
        cold.set_agent_launch_provider(Arc::downgrade(&provider));

        let restored = cold.restore_global_session().await.expect("cold restore");
        assert_eq!(
            restored,
            json!({ "requested": 1, "restored": 1, "relaunched": 1 })
        );
        let restored_layout = cold.dock.layout().unwrap();
        let restored_id = restored_layout.tiles[0].terminal_id.clone();
        let restored_info = cold.terminals.get(&restored_id).unwrap();
        assert!(restored_info.is_agent);
        assert_eq!(
            restored_info.agent_profile.as_deref(),
            Some("claude-official")
        );
        assert_eq!(
            restored_info.native_session_id.as_deref(),
            Some("11111111-1111-4111-8111-111111111111")
        );
        drop(restored_info);

        // Drive the first-prompt marker rather than waiting for the production
        // ten-second shell-ready timeout. The queued restore command must then
        // execute through the ordinary sanitized real-bash path.
        cold.terminals
            .write(&restored_id, "printf '\\033]133;A\\033\\'\r")
            .unwrap();
        for _ in 0..200 {
            if log.is_file() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let launch = std::fs::read_to_string(&log).expect("restored fake Claude argv");
        assert!(launch.contains("url=<>\ntoken=<>\nargs="), "{launch}");
        assert!(launch.contains(
            "<--dangerously-skip-permissions><--teammate-mode><in-process><--resume><11111111-1111-4111-8111-111111111111>"
        ), "{launch}");
        assert!(!launch.contains("Set-Location"));
        cold.terminals.kill(&restored_id).unwrap();
        fixture.bridge.terminals.kill(&original_id).unwrap();
    }

    #[tokio::test]
    async fn workspace_session_bridge_global_restore_reuses_fresh_identity() {
        let fixture = fixture();
        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id, "agentProfile": "claude-official" } }),
            )
            .await
            .unwrap();
        let original_id = layout["selectedTerminalId"].as_str().unwrap().to_owned();
        fixture
            .bridge
            .terminals
            .rename(&original_id, "Saved 中文")
            .expect("save a custom pane title");
        fixture
            .bridge
            .set_native_session_id(json!({
                "terminalId": original_id,
                "nativeSessionId": "saved-session"
            }))
            .await
            .unwrap();
        fixture
            .bridge
            .dock
            .record_terminal(&fixture.bridge.terminals.get(&original_id).unwrap())
            .unwrap();
        // A fresh manager models a cold application process registry while the
        // same persisted files remain available. Both managers still use real PTYs.
        let home = fixture._root.path().join("home");
        let cold_manager =
            PtyManager::with_environment(crate::test_support::isolated_pty_environment(&home));
        let cold_repository = Repository::open(fixture._root.path().join("ledger.sqlite")).unwrap();
        let cold_workspace = coterm_core::WorkspaceOperations::new(
            cold_repository,
            "1.5.80-test",
            fixture._root.path().join("user-data"),
            fixture.events.clone(),
        );
        let cold =
            TerminalBridge::with_manager(&cold_workspace, fixture.events.clone(), cold_manager)
                .expect("fresh terminal process registry");
        assert!(cold.terminals.get(&original_id).is_none());
        let restored = cold.restore_global_session().await.expect("cold restore");
        assert_eq!(
            restored,
            json!({ "requested": 1, "restored": 1, "relaunched": 0 })
        );
        let restored_layout = cold.dock.layout().unwrap();
        assert_eq!(restored_layout.tiles.len(), 1);
        assert_ne!(restored_layout.tiles[0].terminal_id, original_id.clone());
        assert_eq!(
            restored_layout.selected_terminal_id,
            Some(restored_layout.tiles[0].terminal_id.clone())
        );
        let restored_info = cold
            .terminals
            .get(&restored_layout.tiles[0].terminal_id)
            .expect("fresh shell is registered");
        // With no production launch provider installed, cold restore remains a
        // plain shell without a launch write but keeps the original agent identity.
        assert!(restored_info.is_agent);
        assert_eq!(restored_info.title, "Saved 中文");
        assert_ne!(
            restored_info.title,
            coterm_terminal::shell_title(restored_info.profile)
        );
        assert_eq!(
            restored_info.agent_profile.as_deref(),
            Some("claude-official")
        );
        assert_eq!(
            restored_info.native_session_id,
            Some("saved-session".to_owned())
        );
        assert_eq!(
            cold.restore_global_session().await.unwrap(),
            json!({ "requested": 0, "restored": 0, "relaunched": 0 })
        );
        let restored_id = restored_layout.tiles[0].terminal_id.clone();
        cold.terminals.kill(&restored_id).unwrap();
        fixture.bridge.terminals.kill(&original_id).unwrap();
    }

    #[tokio::test]
    async fn workspace_session_bridge_routes_dock_exit_and_attention() {
        let fixture = fixture();
        let layout = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id } }),
            )
            .await
            .expect("open real shell dock tile");
        assert_eq!(layout["tiles"].as_array().unwrap().len(), 1);
        let terminal_id = layout["selectedTerminalId"].as_str().unwrap().to_owned();
        let exclusive = fixture
            .router
            .invoke(
                "dock:set-exclusive",
                json!({ "input": { "terminalId": terminal_id } }),
            )
            .await
            .unwrap();
        assert_eq!(exclusive["exclusiveTerminalId"], terminal_id);

        let change = PtyStateChangedPayload {
            terminal_id: terminal_id.clone(),
            project_id: fixture.project_id.clone(),
            state: PtyState::WaitingInput,
            previous_state: Some(PtyState::Running),
            source: PtyStateSource::Screen,
        };
        let mut buffers = HashMap::new();
        handle_pty_event_with_services(
            PtyEvent::StateChanged(change.clone()),
            &fixture.bridge.repository,
            &fixture.events,
            &mut buffers,
            Some(&fixture.bridge.dock),
            Some(&fixture.bridge.attention),
        );
        let inbox = fixture
            .router
            .invoke("attention:list", json!({}))
            .await
            .unwrap();
        assert_eq!(inbox.as_array().unwrap().len(), 1);
        assert_eq!(inbox[0]["state"], "waiting_input");
        assert!(inbox[0].get("text").is_none());
        fixture
            .router
            .invoke(
                "attention:resolve",
                json!({ "input": { "notificationId": inbox[0]["id"] } }),
            )
            .await
            .unwrap();
        assert_eq!(
            fixture
                .router
                .invoke("attention:list", json!({}))
                .await
                .unwrap(),
            json!([])
        );

        let mut dock_events = fixture.events.subscribe();
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({ "input": { "terminalId": terminal_id } }),
            )
            .await
            .unwrap();
        receive_event(
            &mut dock_events,
            coterm_core::EventChannel::DockLayoutChanged,
            |payload| payload["tiles"].as_array().is_some_and(Vec::is_empty),
        )
        .await;
        assert_eq!(fixture.bridge.dock.layout().unwrap().tiles.len(), 0);

        let reopened = fixture
            .router
            .invoke(
                "dock:open-tile",
                json!({ "input": { "projectId": fixture.project_id } }),
            )
            .await
            .unwrap();
        let reopened_id = reopened["selectedTerminalId"].as_str().unwrap().to_owned();
        let closed = fixture
            .router
            .invoke(
                "dock:close-tile",
                json!({ "input": { "terminalId": reopened_id } }),
            )
            .await
            .unwrap();
        assert_eq!(closed["tiles"], json!([]));
    }

    #[tokio::test]
    async fn workspace_session_bridge_wait_matches_live_output() {
        let fixture = fixture();
        let terminal = create_terminal(&fixture, "Wait").await;
        let terminal_id = terminal["id"].as_str().unwrap().to_owned();
        let wait = fixture
            .bridge
            .session_wait()
            .start_wait(
                coterm_core::WaitOptions::new(terminal_id.clone())
                    .match_pattern("WAIT_READY")
                    .timeout(Duration::from_secs(30)),
            )
            .expect("register wait against live state");
        fixture
            .router
            .invoke(
                "terminal:write",
                json!({ "input": {
                    "terminalId": terminal_id,
                    "data": crate::test_support::print_line("WAIT_READY"),
                    "waitForShellReady": true,
                }}),
            )
            .await
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(45), wait)
            .await
            .expect("wait resolves from worker event")
            .expect("wait outcome");
        assert_eq!(result.outcome, coterm_core::WaitOutcome::Match);
        assert!(result.matched.unwrap().line.contains("WAIT_READY"));
        fixture
            .router
            .invoke(
                "terminal:kill",
                json!({ "input": { "terminalId": terminal_id } }),
            )
            .await
            .unwrap();
    }

    fn terminal_visible_text(raw: &str) -> String {
        coterm_terminal::strip_terminal_control(raw).text
    }

    async fn wait_for_terminal_text(fixture: &Fixture, terminal_id: &str, needle: &str) -> String {
        let mut terminal_events = fixture.events.subscribe();
        tokio::time::timeout(Duration::from_secs(45), async {
            loop {
                // PSReadLine syntax highlighting can split an injected command
                // with SGR controls even though ConPTY received every byte.
                if let Some(snapshot) = fixture
                    .bridge
                    .terminals
                    .snapshots(&fixture.project_id)
                    .into_iter()
                    .find(|snapshot| snapshot.info.id == terminal_id)
                {
                    let visible = terminal_visible_text(&snapshot.scrollback);
                    if visible.contains(needle) {
                        return visible;
                    }
                }
                match terminal_events.recv().await {
                    Ok(event)
                        if event.channel == coterm_core::EventChannel::TerminalData
                            && event.payload["terminalId"] == terminal_id => {}
                    Ok(_) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => {
                        panic!("terminal output events closed while waiting for {needle}")
                    }
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("terminal did not contain {needle}"))
    }

    #[test]
    fn terminal_visible_text_removes_psreadline_syntax_colors() {
        let raw = "[@claude-1] \u{1b}[92mqueued\u{1b}[0m hello\r\n";
        assert!(!raw.contains("[@claude-1] queued hello"));
        assert!(terminal_visible_text(raw).contains("[@claude-1] queued hello"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminal_bridge_generic_profile_launchers_use_hot_child_path() {
        let fixture = fixture();
        fixture
            ._workspace
            .set_settings(json!({"customProfiles": {
                "claude-hot": {"local": true, "model": "hot-model", "env": {}}
            }}))
            .unwrap();
        let provider = Arc::new(crate::provider_commands::NativeAgentLaunchProvider::new(
            &fixture._workspace,
        ));
        fixture
            .bridge
            .set_agent_launch_provider(Arc::downgrade(&provider));
        let terminal = create_terminal(&fixture, "profile launcher path").await;
        let terminal_id = terminal["id"].as_str().unwrap();
        let output = fixture._root.path().join("profile-launchers.log");
        let output_literal = output.to_string_lossy().replace('\'', "'\\''");
        fixture
            .router
            .invoke(
                "terminal:write",
                json!({"input": {
                    "terminalId": terminal_id,
                    "data": format!("command -v claude-local-main > '{output_literal}'; command -v claude-hot >> '{output_literal}'; command -v cot >> '{output_literal}'\r"),
                    "waitForShellReady": false
                }}),
            )
            .await
            .unwrap();
        let resolved = tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if std::fs::read_to_string(&output).is_ok_and(|paths| paths.lines().count() >= 3) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await;
        if resolved.is_err() {
            let workspace = fixture
                .router
                .invoke(
                    "terminal:workspace:get",
                    json!({ "projectId": fixture.project_id }),
                )
                .await
                .unwrap();
            panic!("generic launcher paths were not resolved: {workspace}");
        }
        let paths = std::fs::read_to_string(output).unwrap();
        let paths = paths.lines().collect::<Vec<_>>();
        let expected = provider.launcher_dir().unwrap();
        assert_eq!(paths[0], format!("{expected}/claude-local-main"));
        assert_eq!(paths[1], format!("{expected}/claude-hot"));

        fixture
            ._workspace
            .set_settings(json!({"customProfiles": {
                "claude-next": {"local": true, "model": "next-model", "env": {}}
            }}))
            .unwrap();
        let second = create_terminal(&fixture, "hot profile launcher path").await;
        let second_id = second["id"].as_str().unwrap();
        let second_output = fixture._root.path().join("next-profile-launcher.log");
        let second_literal = second_output.to_string_lossy().replace('\'', "'\\''");
        fixture
            .router
            .invoke(
                "terminal:write",
                json!({"input": {
                    "terminalId": second_id,
                    "data": format!("command -v claude-next > '{second_literal}'\r"),
                    "waitForShellReady": false
                }}),
            )
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if std::fs::read_to_string(&second_output).is_ok_and(|path| !path.trim().is_empty())
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("hot-registered launcher was not available to a new shell");
        assert_eq!(
            std::fs::read_to_string(second_output).unwrap().trim(),
            format!("{expected}/claude-next")
        );
    }

    #[tokio::test]
    async fn terminal_bridge_agent_mail_identity_delivery_and_exit_are_live() {
        let fixture = fixture();
        fixture
            .bridge
            .agent_mailbox
            .set_base_url("http://127.0.0.1:18123/");
        let agent = fixture
            .router
            .invoke(
                "terminal:create",
                json!({"input": {
                    "projectId": fixture.project_id,
                    "profile": crate::test_support::SHELL_PROFILE,
                    "cwd": fixture.project_path,
                    "title": "mail sender",
                    "isAgent": true,
                    "agentProfile": "claude-local-main",
                    "agentEnv": {
                        "COTERM_TERMINAL_ID": "spoofed-id",
                        "COTERM_MAIL_TOKEN": "spoofed-token",
                        "COTERM_MAIL_URL": "http://spoofed.invalid/api/v1/mail",
                        "COTERM_AGENT_HANDLE": "spoofed-handle",
                        "PATH": "/definitely/missing",
                        "COTERM_TEST_MAIL_LOG": fixture._root.path().join("mail-env.log")
                    }
                }}),
            )
            .await
            .expect("create mail sender");
        assert_eq!(agent["agentHandle"], "claude-1");
        let agent_id = agent["id"].as_str().unwrap().to_owned();
        #[cfg(unix)]
        let log_environment = "printf '%s\\n' \"$COTERM_TERMINAL_ID\" \"$COTERM_MAIL_TOKEN\" \"$COTERM_MAIL_URL\" \"$COTERM_AGENT_HANDLE\" \"$(command -v cot)\" > \"$COTERM_TEST_MAIL_LOG\"\r";
        #[cfg(windows)]
        let log_environment = "[IO.File]::WriteAllLines($env:COTERM_TEST_MAIL_LOG, @($env:COTERM_TERMINAL_ID, $env:COTERM_MAIL_TOKEN, $env:COTERM_MAIL_URL, $env:COTERM_AGENT_HANDLE, (Get-Command cot.cmd).Source), [Text.UTF8Encoding]::new($false))\r";
        fixture
            .router
            .invoke(
                "terminal:write",
                json!({"input": {
                    "terminalId": agent_id,
                    "data": log_environment,
                    "waitForShellReady": true
                }}),
            )
            .await
            .unwrap();
        let environment_log = fixture._root.path().join("mail-env.log");
        tokio::time::timeout(Duration::from_secs(8), async {
            while !environment_log.exists() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("mail environment was not written");
        let environment = std::fs::read_to_string(environment_log).unwrap();
        let environment = environment.lines().collect::<Vec<_>>();
        assert_eq!(environment[0], agent_id);
        assert_ne!(environment[1], "spoofed-token");
        assert_eq!(environment[1].len(), 48);
        assert_eq!(environment[2], "http://127.0.0.1:18123/api/v1/mail");
        assert_eq!(environment[3], "claude-1");
        let launcher_dir = fixture
            .bridge
            .cot_launcher_dir
            .as_ref()
            .expect("generated agent mail launchers");
        #[cfg(unix)]
        let cot_launcher = launcher_dir.join("cot");
        #[cfg(windows)]
        let cot_launcher = launcher_dir.join("cot.cmd");
        assert_eq!(environment[4], cot_launcher.to_string_lossy());
        assert!(launcher_dir.join("cot.ps1").is_file());
        assert!(launcher_dir.join("cot.cmd").is_file());

        let plain = create_terminal(&fixture, "mail target").await;
        let plain_id = plain["id"].as_str().unwrap().to_owned();
        assert_eq!(plain["agentHandle"], Value::Null);
        let marked = fixture
            .router
            .invoke(
                "terminal:mark-agent",
                json!({"input": {"terminalId": plain_id, "agentProfile": "codex-local-main"}}),
            )
            .await
            .expect("mark paste-launched agent");
        assert_eq!(marked["agentHandle"], "codex-1");
        assert_eq!(marked["isAgent"], true);
        let marked_again = fixture
            .router
            .invoke(
                "terminal:mark-agent",
                json!({"input": {"terminalId": plain_id, "agentProfile": "codex-local-main"}}),
            )
            .await
            .unwrap();
        assert_eq!(marked_again["agentHandle"], "codex-1");
        // The synthetic state transition below must not race the real shell's
        // startup: ConPTY can accept and then discard input before PSReadLine is
        // listening. A shell-ready write proves the target is accepting input.
        fixture
            .router
            .invoke(
                "terminal:write",
                json!({"input": {
                    "terminalId": plain_id,
                    "data": crate::test_support::print_line("MAIL_TARGET_READY"),
                    "waitForShellReady": true,
                }}),
            )
            .await
            .unwrap();
        wait_for_terminal_text(&fixture, &plain_id, "MAIL_TARGET_READY").await;

        fixture.bridge.terminals.set_pty_state(
            &plain_id,
            PtyState::ApprovalRequired,
            PtyStateSource::Process,
        );
        let queued = fixture
            .bridge
            .agent_mailbox
            .send(&agent_id, "@CODEX-1", "queued hello");
        assert_eq!(queued.status.as_deref(), Some("queued"));
        fixture
            .bridge
            .terminals
            .set_pty_state(&plain_id, PtyState::Done, PtyStateSource::Process);
        let output = wait_for_terminal_text(&fixture, &plain_id, "[@claude-1] queued hello").await;
        assert!(output.contains("[@claude-1] queued hello"), "{output}");

        fixture.bridge.terminals.set_pty_state(
            &plain_id,
            PtyState::ApprovalRequired,
            PtyStateSource::Process,
        );
        assert_eq!(
            fixture
                .bridge
                .agent_mailbox
                .send(&agent_id, "codex-1", "drop on exit")
                .status
                .as_deref(),
            Some("queued")
        );
        fixture
            .router
            .invoke("terminal:kill", json!({"input": {"terminalId": plain_id}}))
            .await
            .unwrap();
        let notices = tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let notices = fixture.bridge.agent_mailbox.take_notices(&agent_id);
                if !notices.is_empty() {
                    return notices;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("exit did not release queued mail");
        assert_eq!(notices, ["1 message to codex-1 dropped (target exited)."]);
        assert_eq!(
            fixture
                .bridge
                .agent_mailbox
                .send(&agent_id, "codex-1", "after exit")
                .code
                .as_deref(),
            Some("unknown_target")
        );
        fixture
            .router
            .invoke("terminal:kill", json!({"input": {"terminalId": agent_id}}))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn terminal_bridge_agent_mail_pair_guard_files_external_attention() {
        let fixture = fixture();
        let mut terminal_ids = Vec::new();
        for profile in ["claude-local-main", "codex-local-main"] {
            let terminal = fixture
                .router
                .invoke(
                    "terminal:create",
                    json!({"input": {
                        "projectId": fixture.project_id,
                        "profile": crate::test_support::SHELL_PROFILE,
                        "cwd": fixture.project_path,
                        "isAgent": true,
                        "agentProfile": profile
                    }}),
                )
                .await
                .unwrap();
            terminal_ids.push(terminal["id"].as_str().unwrap().to_owned());
        }
        // The threshold/rate-window sequencing itself is covered by the core
        // mailbox clock tests. Exercise the production desktop callback without
        // waiting a minute for the per-sender bucket to admit message 21.
        // Observe the filings through their AttentionChanged events: a shell
        // still printing its startup output may legitimately auto-resolve its
        // notification right after filing, so the live list is racy under load.
        let mut events = fixture.events.subscribe();
        file_agent_mail_pair_attention(
            &Arc::downgrade(&fixture.bridge.terminals),
            &fixture.bridge.attention,
            &terminal_ids[0],
            &terminal_ids[1],
        );
        let mut filed = std::collections::HashSet::new();
        while filed.len() < terminal_ids.len() {
            let notification = receive_event(
                &mut events,
                coterm_core::EventChannel::AttentionChanged,
                |payload| {
                    terminal_ids
                        .iter()
                        .any(|terminal_id| payload["terminalId"] == *terminal_id)
                        && payload["state"] == "blocked"
                        && payload["source"] == "heuristic"
                        && payload["resolvedAt"].is_null()
                },
            )
            .await;
            filed.insert(notification["terminalId"].as_str().unwrap().to_owned());
        }
        for terminal_id in &terminal_ids {
            assert_eq!(
                fixture.bridge.terminals.get(terminal_id).unwrap().status,
                coterm_contracts::dto::TerminalStatus::Running
            );
            fixture
                .router
                .invoke(
                    "terminal:kill",
                    json!({"input": {"terminalId": terminal_id}}),
                )
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn terminal_bridge_event_lag_requests_renderer_rehydration() {
        let app = tauri::test::mock_app();
        let webview = tauri::WebviewWindowBuilder::new(&app, "main", Default::default())
            .build()
            .unwrap();
        let bus = AppEventBus::new(1);
        install_event_forwarding(app.handle(), &bus);
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        app.listen_any("terminal:data", move |event| {
            let _ = sender.send(event.payload().to_owned());
        });
        let terminal_id = uuid::Uuid::new_v4().to_string();
        bus.emit(
            coterm_core::EventChannel::TerminalData,
            json!({"terminalId":terminal_id,"data":"older","revision":1}),
        );
        bus.emit(
            coterm_core::EventChannel::TerminalData,
            json!({"terminalId":terminal_id,"data":"latest","revision":2}),
        );
        let mut latest = String::new();
        for _ in 0..2 {
            latest = tokio::time::timeout(Duration::from_secs(2), receiver.recv())
                .await
                .expect("terminal event forwarding stalled")
                .expect("event listener dropped");
            if latest.contains("latest") {
                break;
            }
        }
        assert!(latest.contains("latest"));
        drop(webview);
    }

    #[tokio::test]
    async fn terminal_bridge_external_resume_forgets_cached_transcript_binding() {
        let fixture = fixture();
        let old = "33333333-3333-4333-8333-333333333333";
        let new = "44444444-4444-4444-8444-444444444444";
        let claude = fixture._root.path().join("claude-projects");
        let codex = fixture._root.path().join("codex-sessions");
        *fixture.bridge.transcripts.lock().unwrap() =
            TerminalTranscriptService::new(claude.clone(), codex);
        let folder = claude.join(munge_claude_cwd(&fixture.project_path));
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join(format!("{old}.jsonl")),
            "{\"message\":{\"role\":\"user\",\"content\":\"before\"}}\n",
        )
        .unwrap();
        // Make the resume target older than the successor slack. A cached new
        // binding cannot walk backward to it without forgetting the binding.
        std::thread::sleep(Duration::from_secs(6));
        std::fs::write(
            folder.join(format!("{new}.jsonl")),
            "{\"message\":{\"role\":\"user\",\"content\":\"after-clear\"}}\n",
        )
        .unwrap();
        let quiet = std::time::SystemTime::now() - Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(folder.join(format!("{old}.jsonl")))
            .unwrap()
            .set_times(
                std::fs::FileTimes::new()
                    .set_accessed(quiet)
                    .set_modified(quiet),
            )
            .unwrap();
        let terminal = fixture
            .router
            .invoke(
                "terminal:create",
                json!({"input": {
                    "projectId": fixture.project_id,
                    "profile": crate::test_support::SHELL_PROFILE,
                    "cwd": fixture.project_path,
                    "title": "resume transcript",
                    "agentProfile": "claude-local-main"
                }}),
            )
            .await
            .expect("create Claude terminal");
        let terminal_id = terminal["id"].as_str().unwrap();
        fixture
            .bridge
            .terminals
            .set_native_session_id(terminal_id, old);
        let initial =
            coterm_core::TerminalHandoffDataSource::transcript(&fixture.bridge, terminal_id)
                .await
                .expect("read successor transcript");
        assert_eq!(initial.messages.last().unwrap().text, "after-clear");

        fixture
            .bridge
            .set_native_session_id(json!({
                "terminalId": terminal_id,
                "nativeSessionId": old,
            }))
            .await
            .expect("external resume to old session");
        use std::io::Write as _;
        let mut resumed = std::fs::OpenOptions::new()
            .append(true)
            .open(folder.join(format!("{old}.jsonl")))
            .unwrap();
        writeln!(
            resumed,
            "{}",
            json!({"message": {"role": "user", "content": "resumed-original"}})
        )
        .unwrap();
        let transcript =
            coterm_core::TerminalHandoffDataSource::transcript(&fixture.bridge, terminal_id)
                .await
                .expect("read externally resumed transcript");
        assert_eq!(transcript.messages.last().unwrap().text, "resumed-original");
    }
}
