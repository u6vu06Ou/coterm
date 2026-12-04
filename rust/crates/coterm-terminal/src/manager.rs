use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{ErrorKind, Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, Weak};
use std::thread;
use std::time::{Duration, Instant};

use chrono::{DateTime, SecondsFormat, Utc};
use coterm_contracts::dto::{
    PtyState, PtyStateChangedPayload, PtyStateSource, TerminalContextUsage, TerminalCreateInput,
    TerminalInfo, TerminalSnapshot, TerminalStatus,
};
use coterm_security::{redact_secrets, sanitized_child_environment};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
use uuid::Uuid;

use crate::PtyError;
use crate::activity::{
    has_visible_activity, is_powershell_prompt, match_agent_fallback_attention,
    strip_terminal_control,
};
use crate::agent_detection::engine::{
    AgentCandidate, AgentDetectionEngine, AgentDetectionEngineOptions, AgentStateExplanation,
    DetectedAgent, TrackTerminalInput, profile_family,
};
use crate::command_injection::prepare_command_injection;
use crate::dec_modes::{DecModeTracker, SHELL_INPUT_MODES_RESET, chunk_enables_tui_modes};
use crate::jev_verifier::{JevQuietVerdict, JevQuietVerifier, JevVerdictResult};
use crate::osc::{NotificationKind, OscMarker, OscParser};
use crate::scrollback::ScrollbackBuffer;
use crate::session_summary::{clean_session_title, shell_executable_name};
use crate::shell::ShellKind;
use crate::shell::{resolve_shell, shell_profile_name, shell_title};
#[cfg(unix)]
use crate::shell_integration::ShellIntegration;
#[cfg(windows)]
use crate::startup_cursor_query::StartupCursorQuery;
use crate::state::{
    LegacyPtyState, can_transition_to, is_attention_state, pty_state_source_authority,
    to_legacy_pty_state,
};

const INITIAL_COLS: u16 = 100;
const INITIAL_ROWS: u16 = 28;
const OUTPUT_FLUSH_MS: Duration = Duration::from_millis(16);
const OUTPUT_PENDING_MAX_CHARS: usize = 65_536;
const OUTPUT_LEADING_MAX_CHARS: usize = 4_096;
const ECHO_WINDOW: Duration = Duration::from_millis(50);
const ECHO_MAX_IMMEDIATE_FLUSHES: u8 = 32;
const ECHO_MAX_IMMEDIATE_BYTES: usize = 16 * 1024;
const SHELL_READY_POLL: Duration = Duration::from_millis(100);
const SHELL_READY_TIMEOUT: Duration = Duration::from_secs(10);
const AGENT_QUIET_INTERVAL: Duration = Duration::from_millis(2_500);
const JEV_TIMEOUT: Duration = Duration::from_secs(8);
const JEV_MAX_DEFERRALS: u8 = 2;
const RESIZE_DEBOUNCE: Duration = Duration::from_millis(80);
const RUNNING: u8 = 0;
const KILLED: u8 = 1;
const DISPOSED: u8 = 2;

const COMMAND_MAX_UTF16: usize = 4_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalCommandResult {
    pub id: String,
    pub cwd: Option<String>,
    pub command: String,
    pub exit_code: Option<i32>,
    pub started_at: String,
    pub ended_at: String,
    pub duration_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PtyEvent {
    Output {
        terminal_id: String,
        project_id: String,
        data: String,
        revision: u64,
    },
    GeometryChanged {
        terminal_id: String,
        project_id: String,
        cols: u16,
        rows: u16,
    },
    ListChanged {
        project_id: String,
    },
    StateChanged(PtyStateChangedPayload),
    CommandFinished {
        terminal_id: String,
        project_id: String,
        result: TerminalCommandResult,
    },
    Exit {
        terminal_id: String,
        project_id: String,
        exit_code: i32,
    },
}

#[derive(Clone, Copy, Debug)]
pub struct PtyOutputOptions {
    pub flush_interval: Duration,
    pub pending_max_chars: usize,
    pub agent_quiet_interval: Duration,
}

impl Default for PtyOutputOptions {
    fn default() -> Self {
        Self {
            flush_interval: OUTPUT_FLUSH_MS,
            pending_max_chars: OUTPUT_PENDING_MAX_CHARS,
            agent_quiet_interval: AGENT_QUIET_INTERVAL,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OutputDecision {
    Immediate,
    Schedule { newly_armed: bool },
}

#[derive(Clone, Copy, Debug)]
struct PendingOutput {
    chars: usize,
    bytes: usize,
    synchronized_active: bool,
    synchronized_completed: bool,
}

/// Time-based policy kept independent of PTY I/O so batching deadlines and
/// safety caps can be verified with a deterministic clock.
#[derive(Default)]
struct OutputPolicy {
    echo_until: Option<Instant>,
    echo_immediate_flushes: u8,
    echo_immediate_bytes: usize,
    last_flush_at: Option<Instant>,
    flush_deadline: Option<Instant>,
}

impl OutputPolicy {
    fn on_input(&mut self, now: Instant) {
        self.echo_until = Some(now + ECHO_WINDOW);
        self.echo_immediate_flushes = 0;
        self.echo_immediate_bytes = 0;
    }

    fn cancel_input(&mut self) {
        self.echo_until = None;
        self.echo_immediate_flushes = 0;
        self.echo_immediate_bytes = 0;
    }

    fn on_output(
        &mut self,
        now: Instant,
        pending: PendingOutput,
        flush_interval: Duration,
        pending_max_chars: usize,
    ) -> OutputDecision {
        if flush_interval.is_zero() || pending.chars >= pending_max_chars {
            return OutputDecision::Immediate;
        }
        if pending.synchronized_active {
            return self.hold_synchronized_frame(now, flush_interval);
        }

        let echo_open = self.echo_until.is_some_and(|deadline| now <= deadline);
        if pending.synchronized_completed {
            if echo_open {
                if self.echo_immediate_flushes >= ECHO_MAX_IMMEDIATE_FLUSHES
                    || self.echo_immediate_bytes.saturating_add(pending.bytes)
                        > ECHO_MAX_IMMEDIATE_BYTES
                {
                    return self.batch_at_window_deadline(now, flush_interval);
                }
                self.echo_immediate_flushes += 1;
                self.echo_immediate_bytes += pending.bytes;
            }
            return OutputDecision::Immediate;
        }

        if echo_open {
            if self.echo_immediate_flushes < ECHO_MAX_IMMEDIATE_FLUSHES
                && self.echo_immediate_bytes.saturating_add(pending.bytes)
                    <= ECHO_MAX_IMMEDIATE_BYTES
            {
                self.echo_immediate_flushes += 1;
                self.echo_immediate_bytes += pending.bytes;
                return OutputDecision::Immediate;
            }
            // Enter may start a command that floods immediately. Once the
            // bounded echo budget is spent, it must use ordinary batching.
            return self.batch_at_window_deadline(now, flush_interval);
        }

        let leading_edge = pending.chars <= OUTPUT_LEADING_MAX_CHARS
            && self
                .last_flush_at
                .is_none_or(|last_flush| now.duration_since(last_flush) >= flush_interval);
        if leading_edge {
            return OutputDecision::Immediate;
        }
        self.batch_at_window_deadline(now, flush_interval)
    }

    fn hold_synchronized_frame(
        &mut self,
        now: Instant,
        flush_interval: Duration,
    ) -> OutputDecision {
        if self.flush_deadline.is_some() {
            return OutputDecision::Schedule { newly_armed: false };
        }
        self.flush_deadline = Some(
            self.echo_until
                .filter(|deadline| *deadline > now)
                .unwrap_or(now + flush_interval),
        );
        OutputDecision::Schedule { newly_armed: true }
    }

    fn batch_at_window_deadline(
        &mut self,
        now: Instant,
        flush_interval: Duration,
    ) -> OutputDecision {
        if self.flush_deadline.is_some() {
            return OutputDecision::Schedule { newly_armed: false };
        }
        self.flush_deadline = Some(self.last_flush_at.unwrap_or(now) + flush_interval);
        OutputDecision::Schedule { newly_armed: true }
    }

    fn on_flush(&mut self, now: Instant) {
        self.last_flush_at = Some(now);
        self.flush_deadline = None;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct SynchronizedOutputUpdate {
    active: bool,
    completed: bool,
}

/// Minimal streaming recognizer for DEC private mode 2026. It retains only a
/// possible seven-byte CSI prefix, never terminal contents. Unterminated frames
/// still flush at a bounded deadline; completed frames bypass that deadline.
#[derive(Default)]
struct SynchronizedOutputTracker {
    carry: Vec<u8>,
    active: bool,
}

impl SynchronizedOutputTracker {
    fn ingest(&mut self, data: &str) -> SynchronizedOutputUpdate {
        const BEGIN: &[u8] = b"\x1b[?2026h";
        const END: &[u8] = b"\x1b[?2026l";

        let mut bytes = std::mem::take(&mut self.carry);
        bytes.extend_from_slice(data.as_bytes());
        let mut completed = false;
        for offset in 0..bytes.len() {
            if bytes[offset..].starts_with(BEGIN) {
                self.active = true;
            } else if bytes[offset..].starts_with(END) {
                self.active = false;
                completed = true;
            }
        }

        let carry_len = (1..BEGIN.len())
            .rev()
            .find(|length| {
                bytes.len() >= *length
                    && (BEGIN[..*length] == bytes[bytes.len() - *length..]
                        || END[..*length] == bytes[bytes.len() - *length..])
            })
            .unwrap_or(0);
        self.carry
            .extend_from_slice(&bytes[bytes.len() - carry_len..]);
        SynchronizedOutputUpdate {
            active: self.active,
            completed,
        }
    }
}

#[derive(Default)]
struct OutputState {
    pending: Vec<String>,
    pending_chars: usize,
    pending_bytes: usize,
    policy: OutputPolicy,
    synchronized_output: SynchronizedOutputTracker,
    flusher_shutdown: bool,
    scrollback: ScrollbackBuffer,
    revision: u64,
}

#[derive(Default)]
struct OutputBuffer {
    state: Mutex<OutputState>,
    wake: Condvar,
}

impl OutputBuffer {
    fn lock(&self) -> std::sync::MutexGuard<'_, OutputState> {
        self.state.lock().expect("PTY output mutex poisoned")
    }
}

struct PendingShellWrite {
    data: String,
    human: bool,
}

#[derive(Default)]
struct ShellReadyQueue {
    pending: VecDeque<PendingShellWrite>,
    worker_running: bool,
}

struct PendingCommand {
    command: String,
    cwd: Option<String>,
    started_at: Option<DateTime<Utc>>,
    has_pre_exec: bool,
}

struct TerminalState {
    pty_state: PtyState,
    pty_state_source: PtyStateSource,
    screen_rule_id: Option<String>,
    shell_cwd: String,
    osc: OscParser,
    dec_modes: DecModeTracker,
    lifecycle: Option<PendingCommand>,
    last_command: Option<TerminalCommandResult>,
    awaiting_reply: bool,
    last_human_submit_at: Option<String>,
}

struct ManagedTerminal {
    info: Mutex<TerminalInfo>,
    shell_kind: ShellKind,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn portable_pty::ChildKiller + Send + Sync>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    output: Arc<OutputBuffer>,
    output_options: PtyOutputOptions,
    output_flusher: Mutex<Option<thread::JoinHandle<()>>>,
    output_flusher_running: AtomicBool,
    state: Mutex<TerminalState>,
    quiet_generation: AtomicU64,
    jev_deferrals: AtomicU8,
    shell_ready: AtomicBool,
    shell_ready_queue: Mutex<ShellReadyQueue>,
    lifecycle: AtomicU8,
    resize_generation: AtomicU64,
    #[cfg(unix)]
    _shell_integration: Option<ShellIntegration>,
}

struct ReaderCompletion {
    readers: Arc<(Mutex<usize>, Condvar)>,
}

impl ReaderCompletion {
    fn new(runtime: &Runtime) -> Self {
        let readers = Arc::clone(&runtime.readers);
        *readers.0.lock().expect("PTY reader monitor poisoned") += 1;
        Self { readers }
    }
}

impl Drop for ReaderCompletion {
    fn drop(&mut self) {
        let mut pending = self.readers.0.lock().expect("PTY reader monitor poisoned");
        *pending = pending.saturating_sub(1);
        if *pending == 0 {
            self.readers.1.notify_all();
        }
    }
}

type ScreenCandidateListener = Arc<dyn Fn(&str) + Send + Sync>;
type DetectedAgentListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Clone)]
struct Runtime {
    terminals: Arc<Mutex<HashMap<String, Arc<ManagedTerminal>>>>,
    subscribers: Arc<Mutex<Vec<Sender<PtyEvent>>>>,
    readers: Arc<(Mutex<usize>, Condvar)>,
    detection: Arc<Mutex<Option<Weak<AgentDetectionEngine>>>>,
    jev_verifier: Arc<Mutex<Option<Arc<dyn JevQuietVerifier>>>>,
    screen_candidate_listeners: Arc<Mutex<Vec<ScreenCandidateListener>>>,
    detected_agent_listeners: Arc<Mutex<Vec<DetectedAgentListener>>>,
}

impl Runtime {
    fn detection(&self) -> Option<Arc<AgentDetectionEngine>> {
        self.detection
            .lock()
            .expect("agent detection registry mutex poisoned")
            .as_ref()
            .and_then(Weak::upgrade)
    }

    fn publish(&self, event: PtyEvent) {
        self.subscribers
            .lock()
            .expect("PTY subscriber mutex poisoned")
            .retain(|subscriber| subscriber.send(event.clone()).is_ok());
    }

    fn wait_for_readers(&self) {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut pending = self.readers.0.lock().expect("PTY reader monitor poisoned");
        while *pending > 0 {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                tracing::warn!(
                    target = "coterm::terminal",
                    pending = *pending,
                    "PTY readers did not finish within the shutdown deadline"
                );
                break;
            }
            pending = self
                .readers
                .1
                .wait_timeout(pending, remaining)
                .expect("PTY reader monitor poisoned")
                .0;
        }
    }
}

/// Owns running native PTYs. Exited terminals leave the registry, matching the
/// Electron manager; subscribers retain the terminal id and final exit code.
pub struct PtyManager {
    runtime: Runtime,
    environment: BTreeMap<String, String>,
    output_options: PtyOutputOptions,
    agent_detection: Arc<AgentDetectionEngine>,
}

impl Default for PtyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl PtyManager {
    pub fn new() -> Self {
        Self::with_environment(std::env::vars())
    }

    /// Construct with an explicit inherited environment. Credential-shaped
    /// values are removed before any child is spawned. This also keeps tests
    /// independent of process-global environment mutation.
    pub fn with_environment<I, K, V>(environment: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        Self::with_environment_and_output_options(environment, PtyOutputOptions::default())
    }

    pub fn with_environment_and_output_options<I, K, V>(
        environment: I,
        output_options: PtyOutputOptions,
    ) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        Self::with_detection_options(
            environment,
            output_options,
            AgentDetectionEngineOptions::default(),
        )
    }

    pub fn with_detection_options<I, K, V>(
        environment: I,
        output_options: PtyOutputOptions,
        detection_options: AgentDetectionEngineOptions,
    ) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: AsRef<str>,
        V: AsRef<str>,
    {
        let runtime = Runtime {
            terminals: Arc::new(Mutex::new(HashMap::new())),
            subscribers: Arc::new(Mutex::new(Vec::new())),
            readers: Arc::new((Mutex::new(0), Condvar::new())),
            detection: Arc::new(Mutex::new(None)),
            jev_verifier: Arc::new(Mutex::new(None)),
            screen_candidate_listeners: Arc::new(Mutex::new(Vec::new())),
            detected_agent_listeners: Arc::new(Mutex::new(Vec::new())),
        };
        let callback_runtime = runtime.clone();
        let agent_detection = Arc::new(AgentDetectionEngine::new(
            detection_options,
            move |candidate: AgentCandidate| {
                let terminal = callback_runtime
                    .terminals
                    .lock()
                    .expect("PTY registry mutex poisoned")
                    .get(&candidate.terminal_id)
                    .cloned();
                if let Some(terminal) = terminal {
                    set_screen_candidate(&callback_runtime, &terminal, &candidate);
                }
            },
        ));
        let detected_runtime = runtime.clone();
        agent_detection.on_detected_agent(move |detected: DetectedAgent| {
            let terminal = detected_runtime
                .terminals
                .lock()
                .expect("PTY registry mutex poisoned")
                .get(&detected.terminal_id)
                .cloned();
            let Some(terminal) = terminal else {
                return;
            };
            let project_id = {
                let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
                if info.is_agent {
                    return;
                }
                info.is_agent = true;
                info.agent_profile = Some(detected.agent_profile.clone());
                info.project_id.clone()
            };
            if let Some(detection) = detected_runtime.detection() {
                detection.update_profile(&detected.terminal_id, &detected.agent_profile);
            }
            detected_runtime.publish(PtyEvent::ListChanged { project_id });
            let listeners = detected_runtime
                .detected_agent_listeners
                .lock()
                .expect("detected-agent listener mutex poisoned")
                .clone();
            for listener in listeners {
                listener(&detected.terminal_id, &detected.agent_profile);
            }
        });
        *runtime
            .detection
            .lock()
            .expect("agent detection registry mutex poisoned") =
            Some(Arc::downgrade(&agent_detection));
        agent_detection.start();
        Self {
            runtime,
            environment: sanitized_child_environment(environment),
            output_options,
            agent_detection,
        }
    }

    /// Install/remove the optional quiet-screen second opinion. The default is
    /// `None`, preserving the heuristic path until settings provide both an
    /// opt-in flag and an API key.
    pub fn set_jev_verifier(&self, verifier: Option<Arc<dyn JevQuietVerifier>>) {
        *self
            .runtime
            .jev_verifier
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = verifier;
    }

    /// Return the sanitized inherited PATH used as the base for child-specific
    /// additions. Hosts must not substitute the process-global PATH when the
    /// manager was constructed with an explicit environment.
    pub fn inherited_path(&self) -> Option<&str> {
        if cfg!(windows) {
            self.environment
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value.as_str())
        } else {
            self.environment.get("PATH").map(String::as_str)
        }
    }

    pub fn subscribe(&self) -> Receiver<PtyEvent> {
        let (sender, receiver) = mpsc::channel();
        self.runtime
            .subscribers
            .lock()
            .expect("PTY subscriber mutex poisoned")
            .push(sender);
        receiver
    }

    /// Observe every accepted screen candidate, including a rule change that
    /// leaves the canonical PtyState unchanged. Consumers must not retain raw
    /// screen text; only the terminal id crosses this hook.
    pub fn on_screen_candidate<F>(&self, listener: F)
    where
        F: Fn(&str) + Send + Sync + 'static,
    {
        self.runtime
            .screen_candidate_listeners
            .lock()
            .expect("PTY screen listener mutex poisoned")
            .push(Arc::new(listener));
    }

    pub fn on_detected_agent<F>(&self, listener: F)
    where
        F: Fn(&str, &str) + Send + Sync + 'static,
    {
        self.runtime
            .detected_agent_listeners
            .lock()
            .expect("detected-agent listener mutex poisoned")
            .push(Arc::new(listener));
    }

    pub fn create(&self, input: TerminalCreateInput) -> Result<TerminalInfo, PtyError> {
        self.create_with_spawn_identity(input, |_| (BTreeMap::new(), None))
    }

    /// Allocate any per-pane launch identity before spawning the child. The
    /// returned environment is applied last so agentEnv cannot spoof mail
    /// credentials. This remains a native-only hook; renderer input has no way
    /// to supply the generated terminal id or handle.
    pub fn create_with_spawn_identity<F>(
        &self,
        input: TerminalCreateInput,
        prepare: F,
    ) -> Result<TerminalInfo, PtyError>
    where
        F: FnOnce(&str) -> (BTreeMap<String, String>, Option<String>),
    {
        let id = Uuid::new_v4().to_string();
        let resolution = resolve_shell(input.profile, &self.environment)?;
        let mut command = CommandBuilder::new(&resolution.executable);
        // portable-pty snapshots the real parent environment inside `new`.
        // Clear it before adding the explicitly sanitized map so removed keys
        // cannot survive on either Unix exec or Windows ConPTY environment blocks.
        command.env_clear();
        command.args(&resolution.args);
        command.cwd(&input.cwd);
        let (spawn_environment, agent_handle) = prepare(&id);

        let mut environment = self.environment.clone();
        environment.insert("TERM".to_owned(), "xterm-256color".to_owned());
        environment.insert("COLORTERM".to_owned(), "truecolor".to_owned());
        environment.insert("PYTHONUTF8".to_owned(), "1".to_owned());
        if cfg!(windows) {
            environment.insert(
                "CLAUDE_CODE_ALT_SCREEN_FULL_REPAINT".to_owned(),
                "1".to_owned(),
            );
        }
        // Explicit per-agent values are intentionally applied after inherited
        // sanitization. They are confined to this child and may include a token.
        if let Some(agent_environment) = input.agent_env {
            environment.extend(agent_environment);
        }
        environment.extend(spawn_environment);
        #[cfg(unix)]
        let shell_integration = ShellIntegration::prepare(resolution.kind, &environment)?;
        #[cfg(unix)]
        if let Some(integration) = &shell_integration {
            integration.apply(&mut environment);
        }
        for (key, value) in environment {
            command.env(key, value);
        }

        let size = PtySize {
            rows: INITIAL_ROWS,
            cols: INITIAL_COLS,
            pixel_width: 0,
            pixel_height: 0,
        };
        let pair = native_pty_system().openpty(size).map_err(|error| {
            PtyError::SpawnFailed(format!(
                "Failed to spawn {} ({}) for profile \"{}\": {error}",
                resolution.kind.as_str(),
                resolution.executable,
                shell_profile_name(input.profile),
            ))
        })?;
        let child = pair.slave.spawn_command(command).map_err(|error| {
            PtyError::SpawnFailed(format!(
                "Failed to spawn {} ({}) for profile \"{}\": {error}",
                resolution.kind.as_str(),
                resolution.executable,
                shell_profile_name(input.profile),
            ))
        })?;
        drop(pair.slave);

        let reader = pair.master.try_clone_reader().map_err(PtyError::from)?;
        let writer = pair.master.take_writer().map_err(PtyError::from)?;
        let killer = child.clone_killer();
        let info = TerminalInfo {
            id: id.clone(),
            project_id: input.project_id,
            profile: input.profile,
            title: input
                .title
                .unwrap_or_else(|| shell_title(input.profile).to_owned()),
            cwd: input.cwd,
            cols: INITIAL_COLS,
            rows: INITIAL_ROWS,
            status: TerminalStatus::Running,
            started_at: timestamp_now(),
            closed_at: None,
            last_exit_code: None,
            is_agent: input.is_agent,
            agent_profile: input.agent_profile,
            owned_by_agent_api: false,
            pid: child.process_id().unwrap_or(0),
            native_session_id: None,
            agent_summary_title: None,
            agent_recap: None,
            worktree_id: input.worktree_id,
            context_usage: None,
            label: input.label,
            agent_handle,
        };
        let terminal = Arc::new(ManagedTerminal {
            info: Mutex::new(info.clone()),
            shell_kind: resolution.kind,
            writer: Mutex::new(writer),
            killer: Mutex::new(killer),
            master: Mutex::new(Some(pair.master)),
            output: Arc::new(OutputBuffer::default()),
            output_options: self.output_options,
            output_flusher: Mutex::new(None),
            output_flusher_running: AtomicBool::new(false),
            state: Mutex::new(TerminalState {
                pty_state: PtyState::Starting,
                pty_state_source: PtyStateSource::Process,
                screen_rule_id: None,
                shell_cwd: info.cwd.clone(),
                osc: OscParser::default(),
                dec_modes: DecModeTracker::default(),
                lifecycle: None,
                last_command: None,
                awaiting_reply: false,
                last_human_submit_at: None,
            }),
            quiet_generation: AtomicU64::new(0),
            jev_deferrals: AtomicU8::new(0),
            shell_ready: AtomicBool::new(false),
            shell_ready_queue: Mutex::new(ShellReadyQueue::default()),
            lifecycle: AtomicU8::new(RUNNING),
            resize_generation: AtomicU64::new(0),
            #[cfg(unix)]
            _shell_integration: shell_integration,
        });
        start_output_flusher(&id, &terminal, self.runtime.clone());
        self.runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .insert(id.clone(), Arc::clone(&terminal));
        // Every pane gets a VT grid. Agent-only rules are gated by the profile,
        // but screen reads and remote-Claude detection also work for a shell
        // whose foreground process is ssh (or any other terminal multiplexer).
        self.agent_detection.track_terminal(TrackTerminalInput {
            terminal_id: id.clone(),
            agent_profile: info.agent_profile.clone().unwrap_or_default(),
            cols: info.cols,
            rows: info.rows,
        });
        spawn_reader(
            id,
            Arc::clone(&terminal),
            self.runtime.clone(),
            child,
            reader,
        );
        Ok(info)
    }

    pub fn get(&self, terminal_id: &str) -> Option<TerminalInfo> {
        self.runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .get(terminal_id)
            .map(|terminal| {
                terminal
                    .info
                    .lock()
                    .expect("PTY info mutex poisoned")
                    .clone()
            })
    }

    pub fn pty_state(&self, terminal_id: &str) -> Option<PtyState> {
        let runtime = self.runtime.terminals.lock().ok()?;
        let terminal = runtime.get(terminal_id)?;
        terminal.state.lock().ok().map(|state| state.pty_state)
    }

    pub fn list(&self) -> Vec<TerminalInfo> {
        self.runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .values()
            .map(|terminal| {
                terminal
                    .info
                    .lock()
                    .expect("PTY info mutex poisoned")
                    .clone()
            })
            .collect()
    }

    pub fn dashboard_snapshot(&self) -> Vec<TerminalInfo> {
        self.list()
    }

    /// Record the provider session and clear metadata belonging to any previous
    /// session. Native id changes still emit even when equal, matching the
    /// launch-hook contract used by existing clients.
    pub fn set_native_session_id(&self, terminal_id: &str, session_id: &str) {
        let Ok(terminal) = self.terminal(terminal_id) else {
            return;
        };
        let project_id = {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            let changed = info.native_session_id.as_deref() != Some(session_id);
            info.native_session_id = Some(session_id.to_owned());
            if changed {
                info.agent_summary_title = None;
                info.agent_recap = None;
            }
            info.project_id.clone()
        };
        self.runtime.publish(PtyEvent::ListChanged { project_id });
    }

    pub fn set_agent_summary_title(&self, terminal_id: &str, title: Option<&str>) {
        let Ok(terminal) = self.terminal(terminal_id) else {
            return;
        };
        let project_id = {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            if info.agent_summary_title.as_deref() == title {
                return;
            }
            info.agent_summary_title = title.map(str::to_owned);
            info.project_id.clone()
        };
        self.runtime.publish(PtyEvent::ListChanged { project_id });
    }

    pub fn set_agent_recap(&self, terminal_id: &str, recap: Option<&str>) {
        let Ok(terminal) = self.terminal(terminal_id) else {
            return;
        };
        let project_id = {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            if info.agent_recap.as_deref() == recap {
                return;
            }
            info.agent_recap = recap.map(str::to_owned);
            info.project_id.clone()
        };
        self.runtime.publish(PtyEvent::ListChanged { project_id });
    }

    pub fn set_context_usage(
        &self,
        terminal_id: &str,
        used_tokens: u64,
        window_tokens: Option<u64>,
        percent: Option<f64>,
        model: Option<&str>,
    ) {
        let Ok(terminal) = self.terminal(terminal_id) else {
            return;
        };
        let next = TerminalContextUsage {
            used_tokens,
            window_tokens,
            percent,
            model: model.map(str::to_owned),
        };
        let project_id = {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            if info.context_usage.as_ref() == Some(&next) {
                return;
            }
            info.context_usage = Some(next);
            info.project_id.clone()
        };
        self.runtime.publish(PtyEvent::ListChanged { project_id });
    }

    pub fn get_pty_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.terminal(terminal_id).ok().map(|terminal| {
            terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .pty_state
        })
    }

    pub fn get_pty_state_source(&self, terminal_id: &str) -> Option<PtyStateSource> {
        self.terminal(terminal_id).ok().map(|terminal| {
            terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .pty_state_source
        })
    }

    pub fn get_legacy_pty_state(&self, terminal_id: &str) -> LegacyPtyState {
        to_legacy_pty_state(self.get_pty_state(terminal_id))
    }

    pub fn get_screen_rule_id(&self, terminal_id: &str) -> Option<String> {
        self.terminal(terminal_id).ok().and_then(|terminal| {
            terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .screen_rule_id
                .clone()
        })
    }

    pub fn get_agent_state_explanation(&self, terminal_id: &str) -> Option<AgentStateExplanation> {
        let terminal = self.terminal(terminal_id).ok()?;
        let (state, source) = {
            let state = terminal.state.lock().expect("PTY state mutex poisoned");
            (state.pty_state, state.pty_state_source)
        };
        self.agent_detection
            .get_explanation(terminal_id, state, Some(source))
    }

    pub fn get_screen_snapshot(&self, terminal_id: &str) -> Option<String> {
        let terminal = self.terminal(terminal_id).ok()?;
        flush_output(terminal_id, &terminal, &self.runtime);
        self.agent_detection.get_screen_text(terminal_id)
    }

    pub fn mark_agent(&self, terminal_id: &str, agent_profile: &str) -> Result<(), PtyError> {
        let terminal = self.terminal(terminal_id)?;
        let (cols, rows) = {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            info.is_agent = true;
            info.agent_profile = Some(agent_profile.to_owned());
            (info.cols, info.rows)
        };
        self.agent_detection.track_terminal(TrackTerminalInput {
            terminal_id: terminal_id.to_owned(),
            agent_profile: agent_profile.to_owned(),
            cols,
            rows,
        });
        Ok(())
    }

    /// Mark terminal lifecycle ownership after AgentApi has created its tile.
    pub fn mark_agent_owned(&self, terminal_id: &str) -> Result<TerminalInfo, PtyError> {
        let terminal = self.terminal(terminal_id)?;
        let info = {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            info.owned_by_agent_api = true;
            info.clone()
        };
        Ok(info)
    }

    /// Store a handle allocated when a pasted agent is marked after spawn.
    /// Only actual changes publish list metadata; repeated detection is a no-op.
    pub fn set_agent_handle(
        &self,
        terminal_id: &str,
        handle: &str,
    ) -> Result<TerminalInfo, PtyError> {
        let terminal = self.terminal(terminal_id)?;
        let (info, project_id) = {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            if info.agent_handle.as_deref() == Some(handle) {
                return Ok(info.clone());
            }
            info.agent_handle = Some(handle.to_owned());
            (info.clone(), info.project_id.clone())
        };
        self.runtime.publish(PtyEvent::ListChanged { project_id });
        Ok(info)
    }

    pub fn get_live_cwd(&self, terminal_id: &str) -> Option<String> {
        self.terminal(terminal_id).ok().map(|terminal| {
            let state = terminal.state.lock().expect("PTY state mutex poisoned");
            if state.shell_cwd.is_empty() {
                terminal
                    .info
                    .lock()
                    .expect("PTY info mutex poisoned")
                    .cwd
                    .clone()
            } else {
                state.shell_cwd.clone()
            }
        })
    }

    pub fn live_cwds(&self) -> Vec<String> {
        // Filesystem ActivityMonitor parity intentionally uses the original
        // spawn cwd, not OSC-updated shell cwd.
        self.list().into_iter().map(|info| info.cwd).collect()
    }

    pub fn get_last_command(&self, terminal_id: &str) -> Option<TerminalCommandResult> {
        self.terminal(terminal_id).ok().and_then(|terminal| {
            terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .last_command
                .clone()
        })
    }

    pub fn get_last_human_submit_at(&self, terminal_id: &str) -> Option<String> {
        self.terminal(terminal_id).ok().and_then(|terminal| {
            terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .last_human_submit_at
                .clone()
        })
    }

    /// The canonical writer for process/provider/broker/screen/heuristic owners.
    /// Unknown terminals intentionally no-op; callers do not turn stale async
    /// state updates into terminal lifecycle failures.
    pub fn set_pty_state(
        &self,
        terminal_id: &str,
        state: PtyState,
        source: PtyStateSource,
    ) -> bool {
        let Ok(terminal) = self.terminal(terminal_id) else {
            return false;
        };
        set_state(terminal_id, &terminal, &self.runtime, state, source)
    }

    pub fn write(&self, terminal_id: &str, data: &str) -> Result<(), PtyError> {
        self.write_with_source(terminal_id, data, true)
    }

    /// Submit one backend-built command without exposing its payload to the
    /// interactive line editor. The private script self-deletes before running;
    /// only its random source/call line is written to the PTY.
    pub fn inject_command(
        &self,
        terminal_id: &str,
        user_data_path: &std::path::Path,
        command: &str,
        wait_for_shell_ready: bool,
    ) -> Result<(), PtyError> {
        let terminal = self.terminal(terminal_id)?;
        let prepared = prepare_command_injection(user_data_path, terminal.shell_kind, command)?;
        let script_name = prepared
            .script_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let result = if wait_for_shell_ready {
            self.write_when_shell_ready_with_source(terminal_id, &prepared.typed_line, false)
        } else {
            self.write_with_source(terminal_id, &prepared.typed_line, false)
        };
        if result.is_err() {
            let _ = std::fs::remove_file(&prepared.script_path);
        } else {
            tracing::debug!(
                target = "coterm::terminal",
                file = %script_name,
                "Queued a private command injection script"
            );
        }
        result
    }

    pub fn write_with_source(
        &self,
        terminal_id: &str,
        data: &str,
        human: bool,
    ) -> Result<(), PtyError> {
        let terminal = self.terminal(terminal_id)?;
        Self::write_to(&terminal, data, human, &self.runtime)
    }

    fn write_to(
        terminal: &ManagedTerminal,
        data: &str,
        human: bool,
        runtime: &Runtime,
    ) -> Result<(), PtyError> {
        if terminal
            .info
            .lock()
            .expect("PTY info mutex poisoned")
            .status
            == TerminalStatus::Exited
        {
            return Err(PtyError::TerminalExited);
        }
        let is_agent = terminal
            .info
            .lock()
            .expect("PTY info mutex poisoned")
            .is_agent;
        let single_enter = data.ends_with('\r') && !data[..data.len() - 1].contains(['\r', '\n']);
        if is_agent && single_enter {
            let acknowledge = {
                let mut state = terminal.state.lock().expect("PTY state mutex poisoned");
                if human {
                    state.last_human_submit_at = Some(timestamp_now());
                }
                if !data[..data.len() - 1].trim().is_empty() {
                    // Pane-mail is automation input, but it is still a real
                    // [user] turn for the receiving agent. Arm the same quiet
                    // detector used by human Enter submission so --wait cannot
                    // mistake the previously idle screen for the new reply.
                    state.awaiting_reply = true;
                }
                matches!(
                    state.pty_state,
                    PtyState::ApprovalRequired | PtyState::WaitingInput
                ) || (matches!(state.pty_state, PtyState::Blocked | PtyState::Error)
                    && matches!(
                        state.pty_state_source,
                        PtyStateSource::Screen | PtyStateSource::Heuristic
                    ))
            };
            if acknowledge {
                // Both human and acknowledged automation writes resolve eligible
                // attention through process ownership. No typed text is retained.
                terminal
                    .state
                    .lock()
                    .expect("PTY state mutex poisoned")
                    .awaiting_reply = false;
                let terminal_id = terminal
                    .info
                    .lock()
                    .expect("PTY info mutex poisoned")
                    .id
                    .clone();
                set_state(
                    &terminal_id,
                    terminal,
                    runtime,
                    PtyState::Running,
                    PtyStateSource::Process,
                );
            } else if !human && !data[..data.len() - 1].trim().is_empty() {
                let terminal_id = terminal
                    .info
                    .lock()
                    .expect("PTY info mutex poisoned")
                    .id
                    .clone();
                set_state(
                    &terminal_id,
                    terminal,
                    runtime,
                    PtyState::Running,
                    PtyStateSource::Process,
                );
            }
        }
        terminal.output.lock().policy.on_input(Instant::now());
        let result = {
            let mut writer = terminal.writer.lock().expect("PTY writer mutex poisoned");
            writer
                .write_all(data.as_bytes())
                .and_then(|_| writer.flush())
        };
        if result.is_err() {
            terminal.output.lock().policy.cancel_input();
        }
        Ok(result?)
    }

    /// Queue a launch write until the shell parser marks the first prompt ready.
    /// The timeout deliberately writes anyway so a launch command is never lost.
    pub fn write_when_shell_ready(&self, terminal_id: &str, data: &str) -> Result<(), PtyError> {
        self.write_when_shell_ready_timeout(terminal_id, data, SHELL_READY_TIMEOUT)
    }

    pub fn write_when_shell_ready_with_source(
        &self,
        terminal_id: &str,
        data: &str,
        human: bool,
    ) -> Result<(), PtyError> {
        self.write_when_shell_ready_timeout_with_source(
            terminal_id,
            data,
            human,
            SHELL_READY_TIMEOUT,
        )
    }

    pub fn write_when_shell_ready_timeout(
        &self,
        terminal_id: &str,
        data: &str,
        timeout: Duration,
    ) -> Result<(), PtyError> {
        self.write_when_shell_ready_timeout_with_source(terminal_id, data, false, timeout)
    }

    pub fn write_when_shell_ready_timeout_with_source(
        &self,
        terminal_id: &str,
        data: &str,
        human: bool,
        timeout: Duration,
    ) -> Result<(), PtyError> {
        let terminal = self.terminal(terminal_id)?;
        let spawn_worker = {
            let mut queue = terminal
                .shell_ready_queue
                .lock()
                .expect("shell-ready queue mutex poisoned");
            queue.pending.push_back(PendingShellWrite {
                data: data.to_owned(),
                human,
            });
            let spawn = !queue.worker_running;
            queue.worker_running = true;
            spawn
        };
        if !spawn_worker {
            return Ok(());
        }

        let worker_terminal = Arc::clone(&terminal);
        let worker_runtime = self.runtime.clone();
        thread::Builder::new()
            .name(format!("coterm-pty-shell-ready-{terminal_id}"))
            .spawn(move || Self::drain_shell_ready_queue(worker_terminal, worker_runtime, timeout))
            .map(|_| ())
            .map_err(|error| {
                let mut queue = terminal
                    .shell_ready_queue
                    .lock()
                    .expect("shell-ready queue mutex poisoned");
                queue.pending.clear();
                queue.worker_running = false;
                PtyError::from(error)
            })
    }

    /// Called by the OSC/state layer when a real prompt boundary is observed.
    pub fn mark_shell_ready(&self, terminal_id: &str) -> Result<(), PtyError> {
        self.terminal(terminal_id)?
            .shell_ready
            .store(true, Ordering::SeqCst);
        Ok(())
    }

    fn drain_shell_ready_queue(
        terminal: Arc<ManagedTerminal>,
        runtime: Runtime,
        timeout: Duration,
    ) {
        let started_at = Instant::now();
        let mut expired = false;
        loop {
            if !expired {
                let remaining = timeout.saturating_sub(started_at.elapsed());
                thread::sleep(SHELL_READY_POLL.min(remaining));
            }
            if terminal.lifecycle.load(Ordering::SeqCst) != RUNNING {
                let mut queue = terminal
                    .shell_ready_queue
                    .lock()
                    .expect("shell-ready queue mutex poisoned");
                queue.pending.clear();
                queue.worker_running = false;
                return;
            }
            expired = started_at.elapsed() >= timeout;
            if !terminal.shell_ready.load(Ordering::SeqCst) && !expired {
                continue;
            }

            // Keep the worker marked as running while writes drain. Writes that
            // arrive during the drain join this same FIFO instead of overtaking it.
            loop {
                let pending = {
                    let mut queue = terminal
                        .shell_ready_queue
                        .lock()
                        .expect("shell-ready queue mutex poisoned");
                    let Some(pending) = queue.pending.pop_front() else {
                        // Mark idle under the same lock as the empty check. A
                        // concurrent enqueue either joins this drain or starts
                        // the next worker; it can never be stranded in between.
                        queue.worker_running = false;
                        return;
                    };
                    pending
                };
                if terminal.lifecycle.load(Ordering::SeqCst) != RUNNING {
                    let mut queue = terminal
                        .shell_ready_queue
                        .lock()
                        .expect("shell-ready queue mutex poisoned");
                    queue.pending.clear();
                    queue.worker_running = false;
                    return;
                }
                let _ = Self::write_to(&terminal, &pending.data, pending.human, &runtime);
            }
        }
    }

    pub fn snapshots(&self, project_id: &str) -> Vec<TerminalSnapshot> {
        let terminals = self
            .runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .iter()
            .map(|(id, terminal)| (id.clone(), Arc::clone(terminal)))
            .collect::<Vec<_>>();
        let mut snapshots = Vec::new();
        for (id, terminal) in terminals {
            // Pre-read flush is part of the reconnect contract: no bytes may be
            // stranded in the coalescing window while a client hydrates.
            flush_output(&id, &terminal, &self.runtime);
            let info = terminal
                .info
                .lock()
                .expect("PTY info mutex poisoned")
                .clone();
            if info.project_id != project_id {
                continue;
            }
            let output = terminal.output.lock();
            let preamble = terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .dec_modes
                .preamble();
            snapshots.push(TerminalSnapshot {
                info,
                scrollback: format!("{preamble}{}", output.scrollback.snapshot()),
                revision: output.revision,
            });
        }
        snapshots
    }

    pub fn get_scrollback_tail(&self, terminal_id: &str, max_chars: usize) -> Option<String> {
        if max_chars == 0 {
            return None;
        }
        let terminal = self.terminal(terminal_id).ok()?;
        flush_output(terminal_id, &terminal, &self.runtime);
        Some(terminal.output.lock().scrollback.tail(max_chars))
    }

    pub fn get_scrollback_mode(&self, terminal_id: &str) -> Option<&'static str> {
        self.terminal(terminal_id).ok().map(|terminal| {
            if terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .dec_modes
                .is_enabled(1049)
            {
                "alternate-screen"
            } else {
                "normal"
            }
        })
    }

    pub fn resize(&self, terminal_id: &str, cols: u16, rows: u16) -> Result<(), PtyError> {
        let terminal = self.terminal(terminal_id)?;
        let generation = terminal.resize_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let runtime = self.runtime.clone();
        let terminal_id = terminal_id.to_owned();
        thread::Builder::new()
            .name(format!("coterm-pty-resize-{terminal_id}"))
            .spawn(move || {
                thread::sleep(RESIZE_DEBOUNCE);
                if terminal.lifecycle.load(Ordering::SeqCst) != RUNNING
                    || terminal.resize_generation.load(Ordering::SeqCst) != generation
                {
                    return;
                }
                let size = PtySize {
                    rows,
                    cols,
                    pixel_width: 0,
                    pixel_height: 0,
                };
                // Native resize can race process exit; this is deliberately
                // best-effort just like the Electron manager's debounced timer.
                let resized = terminal
                    .master
                    .lock()
                    .expect("PTY master mutex poisoned")
                    .as_mut()
                    .is_some_and(|master| master.resize(size).is_ok());
                if resized
                    && terminal.lifecycle.load(Ordering::SeqCst) == RUNNING
                    && terminal.resize_generation.load(Ordering::SeqCst) == generation
                {
                    let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
                    info.cols = cols;
                    info.rows = rows;
                    let project_id = info.project_id.clone();
                    drop(info);
                    if let Some(detection) = runtime.detection() {
                        detection.resize(&terminal_id, cols, rows);
                    }
                    runtime.publish(PtyEvent::GeometryChanged {
                        terminal_id,
                        project_id,
                        cols,
                        rows,
                    });
                }
            })
            .map_err(PtyError::from)?;
        Ok(())
    }

    pub fn rename(&self, terminal_id: &str, title: &str) -> Result<TerminalInfo, PtyError> {
        let terminal = self.terminal(terminal_id)?;
        let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
        info.title = title.to_owned();
        Ok(info.clone())
    }

    pub fn kill(&self, terminal_id: &str) -> Result<(), PtyError> {
        let terminal = self.terminal(terminal_id)?;
        flush_output(terminal_id, &terminal, &self.runtime);
        terminal.quiet_generation.fetch_add(1, Ordering::SeqCst);
        self.runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .remove(terminal_id);
        terminal.lifecycle.store(KILLED, Ordering::SeqCst);
        terminal.resize_generation.fetch_add(1, Ordering::SeqCst);
        set_state(
            terminal_id,
            &terminal,
            &self.runtime,
            PtyState::Done,
            PtyStateSource::Process,
        );
        self.agent_detection.untrack(terminal_id);
        // Delivering SIGHUP is best-effort. The reader/wait thread owns the
        // final drain and publishes the synthetic code-0 exit exactly once.
        let _ = terminal
            .killer
            .lock()
            .expect("PTY killer mutex poisoned")
            .kill();
        Ok(())
    }

    pub fn dispose(&self) {
        let terminals = self
            .runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .drain()
            .collect::<Vec<_>>();
        for (id, terminal) in terminals {
            terminal.resize_generation.fetch_add(1, Ordering::SeqCst);
            terminal.quiet_generation.fetch_add(1, Ordering::SeqCst);
            stop_output_flusher(&id, &terminal, &self.runtime);
            terminal.lifecycle.store(DISPOSED, Ordering::SeqCst);
            set_state(
                &id,
                &terminal,
                &self.runtime,
                PtyState::Done,
                PtyStateSource::Process,
            );
            let _ = terminal
                .killer
                .lock()
                .expect("PTY killer mutex poisoned")
                .kill();
        }
        self.agent_detection.dispose();
        self.runtime.wait_for_readers();
    }

    fn terminal(&self, terminal_id: &str) -> Result<Arc<ManagedTerminal>, PtyError> {
        self.runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .get(terminal_id)
            .cloned()
            .ok_or(PtyError::TerminalNotFound)
    }
}

impl Drop for PtyManager {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn start_output_flusher(terminal_id: &str, terminal: &Arc<ManagedTerminal>, runtime: Runtime) {
    let id = terminal_id.to_owned();
    let worker_terminal = Arc::downgrade(terminal);
    let buffer = Arc::clone(&terminal.output);
    let worker_buffer = Arc::clone(&buffer);
    let worker = thread::Builder::new()
        .name(format!("coterm-pty-output-flush-{id}"))
        .spawn(move || {
            let mut output = worker_buffer.lock();
            loop {
                if output.flusher_shutdown {
                    return;
                }
                let Some(deadline) = output.policy.flush_deadline else {
                    output = worker_buffer
                        .wake
                        .wait(output)
                        .expect("PTY output mutex poisoned");
                    continue;
                };
                let now = Instant::now();
                if now < deadline {
                    output = worker_buffer
                        .wake
                        .wait_timeout(output, deadline - now)
                        .expect("PTY output mutex poisoned")
                        .0;
                    continue;
                }
                let Some(terminal) = worker_terminal.upgrade() else {
                    return;
                };
                drop(output);
                flush_output(&id, &terminal, &runtime);
                output = worker_buffer.lock();
            }
        });
    match worker {
        Ok(handle) => {
            *terminal
                .output_flusher
                .lock()
                .expect("PTY output flusher mutex poisoned") = Some(handle);
            terminal
                .output_flusher_running
                .store(true, Ordering::SeqCst);
        }
        Err(error) => {
            // Creation remains usable under thread exhaustion; ingest falls
            // back to synchronous flushing instead of stranding output.
            eprintln!("failed to spawn PTY output flusher thread: {error}");
        }
    }
}

fn shutdown_output_flusher(terminal: &ManagedTerminal) {
    {
        let mut output = terminal.output.lock();
        output.flusher_shutdown = true;
        output.policy.flush_deadline = None;
    }
    terminal.output.wake.notify_all();
    terminal
        .output_flusher_running
        .store(false, Ordering::SeqCst);
    let handle = terminal
        .output_flusher
        .lock()
        .expect("PTY output flusher mutex poisoned")
        .take();
    if let Some(handle) = handle
        && handle.thread().id() != thread::current().id()
        && handle.join().is_err()
    {
        eprintln!("PTY output flusher thread panicked during shutdown");
    }
}

fn stop_output_flusher(terminal_id: &str, terminal: &Arc<ManagedTerminal>, runtime: &Runtime) {
    // Flush before waking the worker for shutdown so final bytes and all state
    // events retain their existing happens-before-Exit ordering.
    flush_output(terminal_id, terminal, runtime);
    shutdown_output_flusher(terminal);
}

impl Drop for ManagedTerminal {
    fn drop(&mut self) {
        shutdown_output_flusher(self);
    }
}

fn ingest_output(
    terminal_id: &str,
    terminal: &Arc<ManagedTerminal>,
    runtime: &Runtime,
    data: String,
) {
    if data.is_empty() {
        return;
    }

    let decision = {
        let mut output = terminal.output.lock();
        let synchronized = output.synchronized_output.ingest(&data);
        output.pending_chars += data.chars().count();
        output.pending_bytes += data.len();
        output.pending.push(data);
        let pending = PendingOutput {
            chars: output.pending_chars,
            bytes: output.pending_bytes,
            synchronized_active: synchronized.active,
            synchronized_completed: synchronized.completed,
        };
        output.policy.on_output(
            Instant::now(),
            pending,
            terminal.output_options.flush_interval,
            terminal.output_options.pending_max_chars,
        )
    };

    match decision {
        OutputDecision::Immediate => flush_output(terminal_id, terminal, runtime),
        OutputDecision::Schedule { newly_armed } => {
            if !terminal.output_flusher_running.load(Ordering::SeqCst) {
                // A failed worker spawn is a synchronous-flush fallback, not a
                // lost-output condition.
                flush_output(terminal_id, terminal, runtime);
            } else if newly_armed {
                terminal.output.wake.notify_one();
            }
        }
    }
}

fn flush_output(terminal_id: &str, terminal: &Arc<ManagedTerminal>, runtime: &Runtime) {
    let project_id = terminal
        .info
        .lock()
        .expect("PTY info mutex poisoned")
        .project_id
        .clone();
    let mut output = terminal.output.lock();
    // Any explicit flush supersedes the scheduled deadline, including an empty
    // snapshot read that races a flusher which already took the pending bytes.
    output.policy.flush_deadline = None;
    if output.pending.is_empty() {
        return;
    }
    let mut data = std::mem::take(&mut output.pending).concat();
    output.pending_chars = 0;
    output.pending_bytes = 0;
    output.policy.on_flush(Instant::now());
    // Parsing runs once per coalesced burst, before terminalData, so state and
    // command events always precede the raw output revision that triggered them.
    // An incomplete mode-2026 burst may wait for its terminator; once closed,
    // the whole synchronized frame is published without a batching delay.
    if process_terminal_output(terminal_id, terminal, runtime, &data) {
        // A prompt after an unclean TUI exit is authoritative: disarm xterm's
        // mouse/focus/paste input before the user can type into the shell. The
        // reset is terminal display data only and is never sent to the PTY.
        data.push_str(SHELL_INPUT_MODES_RESET);
    }
    output.scrollback.push(data.clone());
    output.revision += 1;
    let event = PtyEvent::Output {
        terminal_id: terminal_id.to_owned(),
        project_id,
        data,
        revision: output.revision,
    };
    // Publish under the same lock that assigns revisions. Concurrent flusher,
    // snapshot and exit flushes therefore cannot reorder two terminal events.
    // Subscriber channels are unbounded, so a slow receiver cannot stall PTY ingest.
    runtime.publish(event);
}

fn process_terminal_output(
    terminal_id: &str,
    terminal: &Arc<ManagedTerminal>,
    runtime: &Runtime,
    data: &str,
) -> bool {
    if let Some(detection) = runtime.detection() {
        detection.ingest(terminal_id, data);
    }
    let stripped = strip_terminal_control(data);
    if let Some(title) = &stripped.title {
        let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
        let title = clean_session_title(title).filter(|title| {
            title != shell_title(info.profile) && shell_executable_name(title).is_none()
        });
        if let Some(title) = title {
            info.title = title;
        }
    }
    let (is_agent, agent_profile) = {
        let info = terminal.info.lock().expect("PTY info mutex poisoned");
        (info.is_agent, info.agent_profile.clone())
    };
    if is_agent {
        if has_visible_activity(&stripped) {
            terminal.jev_deferrals.store(0, Ordering::SeqCst);
            set_state(
                terminal_id,
                terminal,
                runtime,
                PtyState::Running,
                PtyStateSource::Heuristic,
            );
            arm_agent_quiet(terminal_id, terminal, runtime);
        }
        let fallback_eligible = {
            let state = terminal.state.lock().expect("PTY state mutex poisoned");
            state.awaiting_reply && !is_attention_state(state.pty_state)
        };
        // Manifest-owned families use the VT screen rules; unknown/custom agents
        // retain the conservative plain-text fallback.
        let has_rule_family = agent_profile.as_deref().and_then(profile_family).is_some();
        if fallback_eligible
            && !has_rule_family
            && let Some(attention) = match_agent_fallback_attention(&stripped.text)
        {
            set_state(
                terminal_id,
                terminal,
                runtime,
                attention,
                PtyStateSource::Heuristic,
            );
        }
    } else if is_powershell_prompt(&stripped) {
        set_state(
            terminal_id,
            terminal,
            runtime,
            PtyState::Done,
            PtyStateSource::Heuristic,
        );
    }

    // Unlike the state heuristic above, input-mode safety also applies to
    // agent-tagged panes: the pane remains tagged after Claude exits back into
    // its parent pwsh, and that shell still must not inherit mouse reporting.
    // Only disarm when the burst genuinely ends at a shell prompt — never while
    // an alternate-screen TUI is still active or when a TUI enables its modes
    // after the prompt inside the same coalesced burst.
    let (markers, in_alt_screen) = {
        let mut state = terminal.state.lock().expect("PTY state mutex poisoned");
        state.dec_modes.ingest(data);
        let markers = state.osc.parse(data);
        let in_alt_screen = state.dec_modes.is_alt_screen();
        (markers, in_alt_screen)
    };
    let shell_prompt = shell_prompt_at_burst_end(data, &markers, &stripped, in_alt_screen);
    for marker in markers {
        apply_osc_marker(terminal_id, terminal, runtime, marker);
    }
    if shell_prompt {
        terminal
            .state
            .lock()
            .expect("PTY state mutex poisoned")
            .dec_modes
            .reset_shell_input_modes();
    }
    shell_prompt
}

fn shell_prompt_at_burst_end(
    data: &str,
    markers: &[OscMarker],
    stripped: &crate::activity::StrippedTerminalOutput,
    in_alt_screen: bool,
) -> bool {
    if let Some(last_prompt) = markers
        .iter()
        .rposition(|marker| matches!(marker, OscMarker::PromptStart))
    {
        let pre_exec_after = markers[last_prompt + 1..]
            .iter()
            .any(|marker| matches!(marker, OscMarker::PreExec));
        if !pre_exec_after {
            let tail = data
                .rfind("\u{1b}]133;A")
                .into_iter()
                .chain(data.rfind("\u{1b}]633;A"))
                .max()
                .map_or(data, |index| &data[index..]);
            if !chunk_enables_tui_modes(tail) {
                return true;
            }
        }
    }
    if !in_alt_screen && is_powershell_prompt(stripped) {
        let tail = data
            .rfind("PS D:")
            .into_iter()
            .chain(data.rfind("PS d:"))
            .max()
            .map_or(data, |index| &data[index..]);
        if !chunk_enables_tui_modes(tail) {
            return true;
        }
    }
    false
}

fn apply_osc_marker(
    terminal_id: &str,
    terminal: &Arc<ManagedTerminal>,
    runtime: &Runtime,
    marker: OscMarker,
) {
    match marker {
        OscMarker::PromptStart => {
            terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .lifecycle = None;
            set_state(
                terminal_id,
                terminal,
                runtime,
                PtyState::Done,
                PtyStateSource::Osc,
            );
        }
        OscMarker::PromptEnd => {}
        OscMarker::Command(command) => {
            let command = sanitize_command(&command);
            let mut state = terminal.state.lock().expect("PTY state mutex poisoned");
            state.lifecycle = if command.trim().is_empty() {
                None
            } else {
                Some(PendingCommand {
                    command,
                    cwd: Some(state.shell_cwd.clone()),
                    started_at: None,
                    has_pre_exec: false,
                })
            };
        }
        OscMarker::PreExec => {
            let has_lifecycle = {
                let mut state = terminal.state.lock().expect("PTY state mutex poisoned");
                if let Some(command) = state.lifecycle.as_mut() {
                    command.started_at = Some(Utc::now());
                    command.has_pre_exec = true;
                    true
                } else {
                    false
                }
            };
            if has_lifecycle {
                set_state(
                    terminal_id,
                    terminal,
                    runtime,
                    PtyState::Running,
                    PtyStateSource::Osc,
                );
            }
        }
        OscMarker::CommandFinished(exit_code) => {
            let completed = {
                let mut state = terminal.state.lock().expect("PTY state mutex poisoned");
                let lifecycle = state.lifecycle.take();
                lifecycle.and_then(|lifecycle| {
                    if !lifecycle.has_pre_exec {
                        return None;
                    }
                    let ended_at = Utc::now();
                    let started_at = lifecycle.started_at?;
                    let duration_ms = (ended_at - started_at).num_milliseconds().max(0) as u64;
                    let result = TerminalCommandResult {
                        id: Uuid::new_v4().to_string(),
                        cwd: lifecycle.cwd,
                        command: lifecycle.command,
                        exit_code,
                        started_at: format_timestamp(started_at),
                        ended_at: format_timestamp(ended_at),
                        duration_ms,
                    };
                    state.last_command = Some(result.clone());
                    Some(result)
                })
            };
            let Some(result) = completed else {
                return;
            };
            set_state(
                terminal_id,
                terminal,
                runtime,
                if exit_code == Some(0) {
                    PtyState::Done
                } else {
                    PtyState::Error
                },
                PtyStateSource::Osc,
            );
            let project_id = terminal
                .info
                .lock()
                .expect("PTY info mutex poisoned")
                .project_id
                .clone();
            runtime.publish(PtyEvent::CommandFinished {
                terminal_id: terminal_id.to_owned(),
                project_id,
                result,
            });
        }
        OscMarker::Cwd(cwd) => {
            terminal
                .state
                .lock()
                .expect("PTY state mutex poisoned")
                .shell_cwd = cwd;
        }
        OscMarker::Notification(kind) => {
            let state = match kind {
                NotificationKind::Approval => Some(PtyState::ApprovalRequired),
                NotificationKind::Input => Some(PtyState::WaitingInput),
                NotificationKind::Blocked => Some(PtyState::Blocked),
                NotificationKind::Error => Some(PtyState::Error),
                NotificationKind::Done => Some(PtyState::Done),
                NotificationKind::Info => None,
            };
            if let Some(next) = state {
                set_state(terminal_id, terminal, runtime, next, PtyStateSource::Osc);
            }
        }
    }
}

impl crate::context_meter::ContextTerminalStore for PtyManager {
    fn dashboard_snapshot(&self) -> Vec<TerminalInfo> {
        PtyManager::dashboard_snapshot(self)
    }

    fn set_context_usage(
        &self,
        terminal_id: &str,
        used_tokens: u64,
        window_tokens: Option<u64>,
        percent: Option<f64>,
        model: Option<&str>,
    ) {
        PtyManager::set_context_usage(
            self,
            terminal_id,
            used_tokens,
            window_tokens,
            percent,
            model,
        );
    }

    fn set_agent_summary_title(&self, terminal_id: &str, title: Option<&str>) {
        PtyManager::set_agent_summary_title(self, terminal_id, title);
    }

    fn set_agent_recap(&self, terminal_id: &str, recap: Option<&str>) {
        PtyManager::set_agent_recap(self, terminal_id, recap);
    }

    fn set_native_session_id(&self, terminal_id: &str, session_id: &str) {
        PtyManager::set_native_session_id(self, terminal_id, session_id);
    }
}

pub fn sanitize_command(raw: &str) -> String {
    let redacted = redact_secrets(raw);
    let mut result = String::new();
    let mut utf16_len = 0;
    let mut truncated = false;
    for character in redacted.chars() {
        if utf16_len + character.len_utf16() > COMMAND_MAX_UTF16 {
            truncated = true;
            break;
        }
        result.push(character);
        utf16_len += character.len_utf16();
    }
    if truncated {
        result.push('…');
    }
    result
}

fn set_screen_candidate(
    runtime: &Runtime,
    terminal: &Arc<ManagedTerminal>,
    candidate: &AgentCandidate,
) {
    set_state_with_rule(
        &candidate.terminal_id,
        terminal,
        runtime,
        candidate.state,
        PtyStateSource::Screen,
        Some(&candidate.matched_rule_id),
    );
    let listeners = runtime
        .screen_candidate_listeners
        .lock()
        .expect("PTY screen listener mutex poisoned")
        .clone();
    for listener in listeners {
        listener(&candidate.terminal_id);
    }
}

fn set_state(
    terminal_id: &str,
    terminal: &ManagedTerminal,
    runtime: &Runtime,
    candidate: PtyState,
    source: PtyStateSource,
) -> bool {
    set_state_with_rule(terminal_id, terminal, runtime, candidate, source, None)
}

fn set_state_with_rule(
    terminal_id: &str,
    terminal: &ManagedTerminal,
    runtime: &Runtime,
    candidate: PtyState,
    source: PtyStateSource,
    screen_rule_id: Option<&str>,
) -> bool {
    let payload = {
        let mut state = terminal.state.lock().expect("PTY state mutex poisoned");
        let previous = state.pty_state;
        let previous_source = state.pty_state_source;
        let changed = if previous == candidate {
            pty_state_source_authority(source) > pty_state_source_authority(previous_source)
        } else {
            can_transition_to(Some(previous), candidate, source, Some(previous_source))
        };
        if !changed {
            if source == PtyStateSource::Screen {
                // Detection owns the matched rule even when the canonical state
                // stays put; mail delivery uses this to open/close picker gates.
                state.screen_rule_id = screen_rule_id.map(str::to_owned);
            }
            return false;
        }
        state.pty_state = candidate;
        state.pty_state_source = source;
        state.screen_rule_id = if source == PtyStateSource::Screen {
            screen_rule_id.map(str::to_owned)
        } else {
            None
        };
        if previous != candidate && candidate == PtyState::Done {
            state.awaiting_reply = false;
        }
        PtyStateChangedPayload {
            terminal_id: terminal_id.to_owned(),
            project_id: terminal
                .info
                .lock()
                .expect("PTY info mutex poisoned")
                .project_id
                .clone(),
            state: candidate,
            previous_state: Some(previous),
            source,
        }
    };
    if source != PtyStateSource::Screen
        && let Some(detection) = runtime.detection()
    {
        detection.record_fallback(
            terminal_id,
            format!("{}:{}", source_reason(source), state_reason(candidate)),
        );
    }
    if candidate != PtyState::Starting {
        terminal.shell_ready.store(true, Ordering::SeqCst);
    }
    runtime.publish(PtyEvent::StateChanged(payload));
    true
}

fn source_reason(source: PtyStateSource) -> &'static str {
    match source {
        PtyStateSource::Process => "process",
        PtyStateSource::Broker => "broker",
        PtyStateSource::Provider => "provider",
        PtyStateSource::Osc => "osc",
        PtyStateSource::Screen => "screen",
        PtyStateSource::Jev => "jev",
        PtyStateSource::Heuristic => "heuristic",
    }
}

fn state_reason(state: PtyState) -> &'static str {
    match state {
        PtyState::Starting => "starting",
        PtyState::Running => "running",
        PtyState::WaitingInput => "waiting_input",
        PtyState::ApprovalRequired => "approval_required",
        PtyState::Blocked => "blocked",
        PtyState::Error => "error",
        PtyState::Done => "done",
    }
}

fn arm_agent_quiet(terminal_id: &str, terminal: &Arc<ManagedTerminal>, runtime: &Runtime) {
    let generation = terminal.quiet_generation.fetch_add(1, Ordering::SeqCst) + 1;
    let id = terminal_id.to_owned();
    let quiet_terminal = Arc::clone(terminal);
    let quiet_runtime = runtime.clone();
    let interval = terminal.output_options.agent_quiet_interval;
    if let Err(error) = thread::Builder::new()
        .name(format!("coterm-pty-quiet-{id}"))
        .spawn(move || {
            thread::sleep(interval);
            if generation != quiet_terminal.quiet_generation.load(Ordering::SeqCst)
                || quiet_terminal.lifecycle.load(Ordering::SeqCst) != RUNNING
            {
                return;
            }
            let working = {
                let state = quiet_terminal
                    .state
                    .lock()
                    .expect("PTY state mutex poisoned");
                matches!(state.pty_state, PtyState::Starting | PtyState::Running)
            };
            if working
                && quiet_runtime
                    .detection()
                    .is_some_and(|detection| detection.has_running_work_signal(&id))
            {
                arm_agent_quiet(&id, &quiet_terminal, &quiet_runtime);
                return;
            }
            if working {
                resolve_quiet(&id, &quiet_terminal, &quiet_runtime, generation);
            }
        })
    {
        eprintln!("failed to spawn PTY quiet timer: {error}");
    }
}

fn resolve_quiet(
    terminal_id: &str,
    terminal: &Arc<ManagedTerminal>,
    runtime: &Runtime,
    generation: u64,
) {
    let verifier = runtime
        .jev_verifier
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone()
        .filter(|verifier| {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| verifier.is_enabled()))
                .unwrap_or(false)
        });
    let Some(verifier) = verifier else {
        set_state(
            terminal_id,
            terminal,
            runtime,
            PtyState::Done,
            PtyStateSource::Heuristic,
        );
        return;
    };
    let screen = runtime
        .detection()
        .and_then(|detection| detection.get_screen_text(terminal_id));
    let (sender, receiver) = mpsc::channel();
    let worker = thread::Builder::new()
        .name(format!("coterm-pty-jev-{terminal_id}"))
        .spawn(move || {
            let verdict = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                verifier.classify_quiet_screen(screen.as_deref())
            }))
            .unwrap_or(None);
            let _ = sender.send(verdict);
        });
    let verdict: Option<JevVerdictResult> = match worker {
        Ok(_) => receiver.recv_timeout(JEV_TIMEOUT).unwrap_or(None),
        Err(_) => None,
    };
    // Any newer output, terminal removal, or state transition invalidates this
    // answer even when the remote verdict arrives after the local fallback.
    if generation != terminal.quiet_generation.load(Ordering::SeqCst)
        || terminal.lifecycle.load(Ordering::SeqCst) != RUNNING
    {
        return;
    }
    let (working, awaiting_reply) = {
        let state = terminal.state.lock().expect("PTY state mutex poisoned");
        (
            matches!(state.pty_state, PtyState::Starting | PtyState::Running),
            state.awaiting_reply,
        )
    };
    if !working {
        return;
    }
    match verdict.map(|result| result.verdict) {
        Some(JevQuietVerdict::WaitingInput) if awaiting_reply => {
            set_state(
                terminal_id,
                terminal,
                runtime,
                PtyState::WaitingInput,
                PtyStateSource::Jev,
            );
        }
        Some(JevQuietVerdict::StillWorking)
            if terminal.jev_deferrals.load(Ordering::SeqCst) < JEV_MAX_DEFERRALS =>
        {
            terminal.jev_deferrals.fetch_add(1, Ordering::SeqCst);
            arm_agent_quiet(terminal_id, terminal, runtime);
        }
        _ => {
            set_state(
                terminal_id,
                terminal,
                runtime,
                PtyState::Done,
                PtyStateSource::Heuristic,
            );
        }
    }
}

fn decode_utf8_chunk(carry: &mut Vec<u8>, chunk: &[u8], final_chunk: bool) -> String {
    let mut bytes = std::mem::take(carry);
    bytes.extend_from_slice(chunk);
    let mut decoded = String::new();
    let mut offset = 0;
    while offset < bytes.len() {
        match std::str::from_utf8(&bytes[offset..]) {
            Ok(valid) => {
                decoded.push_str(valid);
                offset = bytes.len();
            }
            Err(error) => {
                let valid = error.valid_up_to();
                // SAFETY-free: Utf8Error guarantees this prefix is valid UTF-8.
                decoded.push_str(std::str::from_utf8(&bytes[offset..offset + valid]).unwrap_or(""));
                offset += valid;
                if let Some(invalid_length) = error.error_len() {
                    decoded.push(char::REPLACEMENT_CHARACTER);
                    offset += invalid_length;
                } else if final_chunk {
                    decoded.push(char::REPLACEMENT_CHARACTER);
                    offset = bytes.len();
                } else {
                    break;
                }
            }
        }
    }
    carry.extend_from_slice(&bytes[offset..]);
    decoded
}

fn spawn_reader(
    terminal_id: String,
    terminal: Arc<ManagedTerminal>,
    runtime: Runtime,
    mut child: Box<dyn Child + Send + Sync>,
    mut reader: Box<dyn Read + Send>,
) {
    let (exit_sender, exit_receiver) = mpsc::sync_channel(1);
    let waiter_terminal = Arc::clone(&terminal);
    let waiter_failure_terminal = Arc::clone(&terminal);
    // Waiting for reader EOF before waiting for the child deadlocks ConPTY:
    // its output pipe stays open until the master (and therefore the
    // pseudoconsole) is closed. Wait independently, then release the master so
    // the reader can drain the final output and finish before publishing Exit.
    let child_waiter = thread::Builder::new()
        .name(format!("coterm-pty-wait-{terminal_id}"))
        .spawn(move || {
            let actual_exit_code = child
                .wait()
                .map(|status| i32::try_from(status.exit_code()).unwrap_or(1))
                .unwrap_or(1);
            waiter_terminal
                .master
                .lock()
                .expect("PTY master mutex poisoned")
                .take();
            let _ = exit_sender.send(actual_exit_code);
        });
    if let Err(error) = child_waiter {
        // Dropping the failed closure disconnects exit_receiver. Kill through
        // the retained handle so the reader cannot strand a live child.
        let _ = waiter_failure_terminal
            .killer
            .lock()
            .expect("PTY killer mutex poisoned")
            .kill();
        eprintln!("failed to spawn PTY child waiter thread: {error}");
    }

    let builder = thread::Builder::new().name(format!("coterm-pty-read-{terminal_id}"));
    let completion = ReaderCompletion::new(&runtime);
    let fallback_id = terminal_id.clone();
    let fallback_terminal = Arc::clone(&terminal);
    let fallback_runtime = runtime.clone();
    // Spawn threads during PTY creation. Failure here still leaves a native
    // child killer in dispose/drop; defer the thread error into a synthetic
    // non-zero exit so creation cannot leak a silently unmanaged terminal.
    if let Err(error) = builder.spawn(move || {
        let _completion = completion;
        let mut bytes = [0_u8; 16 * 1024];
        let mut utf8_carry = Vec::new();
        #[cfg(windows)]
        let mut startup_cursor_query = StartupCursorQuery::default();
        loop {
            match reader.read(&mut bytes) {
                Ok(0) => break,
                Ok(count) => {
                    if terminal.lifecycle.load(Ordering::SeqCst) == DISPOSED {
                        continue;
                    }
                    #[cfg(not(windows))]
                    let output = bytes[..count].to_vec();
                    #[cfg(windows)]
                    let output = {
                        let output = startup_cursor_query.ingest(&bytes[..count]);
                        if output.reply {
                            let result = {
                                let mut writer =
                                    terminal.writer.lock().expect("PTY writer mutex poisoned");
                                writer
                                    .write_all(StartupCursorQuery::REPLY)
                                    .and_then(|_| writer.flush())
                            };
                            if let Err(error) = result {
                                tracing::warn!(
                                    target = "coterm::terminal",
                                    %error,
                                    "failed to answer ConPTY startup cursor query"
                                );
                            }
                        }
                        output.bytes
                    };
                    let data = decode_utf8_chunk(&mut utf8_carry, &output, false);
                    ingest_output(&terminal_id, &terminal, &runtime, data);
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        #[cfg(not(windows))]
        let startup_remainder = Vec::new();
        #[cfg(windows)]
        let startup_remainder = startup_cursor_query.finish();
        if !startup_remainder.is_empty() {
            let data = decode_utf8_chunk(&mut utf8_carry, &startup_remainder, false);
            ingest_output(&terminal_id, &terminal, &runtime, data);
        }
        let trailing = decode_utf8_chunk(&mut utf8_carry, &[], true);
        ingest_output(&terminal_id, &terminal, &runtime, trailing);
        // Flush-first and join the lone flusher: both live subscribers and
        // recovery snapshots observe final bytes before the terminal exit event.
        stop_output_flusher(&terminal_id, &terminal, &runtime);
        terminal.quiet_generation.fetch_add(1, Ordering::SeqCst);
        let actual_exit_code = exit_receiver.recv().unwrap_or(1);
        let lifecycle = terminal.lifecycle.load(Ordering::SeqCst);
        if lifecycle == RUNNING {
            let mut info = terminal.info.lock().expect("PTY info mutex poisoned");
            info.status = TerminalStatus::Exited;
            info.closed_at = Some(timestamp_now());
            info.last_exit_code = Some(actual_exit_code);
        }
        if lifecycle != DISPOSED {
            set_state(
                &terminal_id,
                &terminal,
                &runtime,
                if lifecycle == KILLED || actual_exit_code == 0 {
                    PtyState::Done
                } else {
                    PtyState::Error
                },
                PtyStateSource::Process,
            );
        }
        runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .remove(&terminal_id);
        if let Some(detection) = runtime.detection() {
            detection.untrack(&terminal_id);
        }
        if lifecycle != DISPOSED {
            let project_id = terminal
                .info
                .lock()
                .expect("PTY info mutex poisoned")
                .project_id
                .clone();
            runtime.publish(PtyEvent::Exit {
                terminal_id,
                project_id,
                exit_code: if lifecycle == KILLED {
                    0
                } else {
                    actual_exit_code
                },
            });
        }
    }) {
        let _ = fallback_terminal
            .killer
            .lock()
            .expect("PTY killer mutex poisoned")
            .kill();
        fallback_runtime
            .terminals
            .lock()
            .expect("PTY registry mutex poisoned")
            .remove(&fallback_id);
        stop_output_flusher(&fallback_id, &fallback_terminal, &fallback_runtime);
        if let Some(detection) = fallback_runtime.detection() {
            detection.untrack(&fallback_id);
        }
        fallback_runtime.publish(PtyEvent::Exit {
            terminal_id: fallback_id.clone(),
            project_id: fallback_terminal
                .info
                .lock()
                .expect("PTY info mutex poisoned")
                .project_id
                .clone(),
            exit_code: 1,
        });
        // A thread-spawn failure is rare and cannot be returned after the
        // closure captures the child. Keep an explicit diagnostic on stderr;
        // raw terminal output is never included.
        eprintln!("failed to spawn PTY reader thread: {error}");
    }
}

fn timestamp_now() -> String {
    format_timestamp(Utc::now())
}

fn format_timestamp(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

#[cfg(all(test, unix))]
mod pty_lifecycle {
    use std::time::{Duration, Instant};

    use coterm_contracts::dto::ShellProfile;
    use tempfile::TempDir;

    use super::*;

    fn manager() -> (PtyManager, Receiver<PtyEvent>, TempDir) {
        let manager = PtyManager::with_environment([
            ("PATH", "/usr/bin:/bin"),
            ("SHELL", "/bin/bash"),
            ("HOME", "/tmp"),
            ("COTERM_TEST_DISABLE_SHELL_INTEGRATION", "1"),
            ("INHERITED_AUTH_TOKEN", "inherited-must-not-leak"),
            ("COTERM_TEST_BASE", "base-value"),
        ]);
        let receiver = manager.subscribe();
        let directory = TempDir::new().expect("temporary cwd");
        (manager, receiver, directory)
    }

    fn input(directory: &TempDir) -> TerminalCreateInput {
        TerminalCreateInput {
            project_id: "project-lifecycle".to_owned(),
            profile: ShellProfile::Bash,
            cwd: directory.path().to_string_lossy().into_owned(),
            agent_env: Some(BTreeMap::from([(
                "AGENT_AUTH_TOKEN".to_owned(),
                "explicit-agent-value".to_owned(),
            )])),
            ..TerminalCreateInput::default()
        }
    }

    fn receive_until(
        receiver: &Receiver<PtyEvent>,
        predicate: impl Fn(&PtyEvent) -> bool,
    ) -> Vec<PtyEvent> {
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut events = Vec::new();
        loop {
            let now = Instant::now();
            assert!(
                now < deadline,
                "timed out waiting for PTY event: {events:?}"
            );
            let event = receiver
                .recv_timeout(deadline.saturating_duration_since(now))
                .expect("PTY event channel closed");
            let done = predicate(&event);
            events.push(event);
            if done {
                return events;
            }
        }
    }

    #[test]
    fn pty_lifecycle_create_write_rename_resize_and_natural_exit() {
        let (manager, receiver, directory) = manager();
        let info = manager.create(input(&directory)).expect("spawn bash PTY");
        assert_eq!((info.cols, info.rows), (100, 28));
        assert_eq!(info.title, "Bash");
        assert_eq!(info.status, TerminalStatus::Running);
        assert_eq!(info.last_exit_code, None);
        assert!(info.pid > 0);

        manager
            .write(
                &info.id,
                "printf '__COTERM_P31__:%s:%s:%s\\n' \"${COTERM_TEST_BASE:-missing}\" \"${AGENT_AUTH_TOKEN:-missing}\" \"${INHERITED_AUTH_TOKEN:-missing}\"\r",
            )
            .expect("write shell command");
        let events = receive_until(
            &receiver,
            |event| matches!(event, PtyEvent::Output { data, .. } if data.contains("base-value:explicit-agent-value:missing")),
        );
        let output = events
            .iter()
            .filter_map(|event| match event {
                PtyEvent::Output { data, .. } => Some(data.as_str()),
                _ => None,
            })
            .collect::<String>();
        assert!(
            output.contains("base-value:explicit-agent-value:missing"),
            "{output:?}"
        );
        assert!(!output.contains("inherited-must-not-leak"));

        let renamed = manager.rename(&info.id, "Lifecycle").expect("rename");
        assert_eq!(renamed.title, "Lifecycle");
        manager.resize(&info.id, 132, 40).expect("schedule resize");
        let deadline = Instant::now() + Duration::from_secs(2);
        while manager
            .get(&info.id)
            .is_some_and(|current| current.cols != 132)
        {
            assert!(Instant::now() < deadline, "resize did not commit");
            thread::sleep(Duration::from_millis(10));
        }
        let resized = manager.get(&info.id).expect("running info");
        assert_eq!((resized.cols, resized.rows), (132, 40));

        manager
            .write(&info.id, "printf '__COTERM_FINAL__\\n'; exit 7\r")
            .expect("write exit command");
        let events = receive_until(
            &receiver,
            |event| matches!(event, PtyEvent::Exit { terminal_id, exit_code: 7, .. } if terminal_id == &info.id),
        );
        assert!(events.iter().any(|event| {
            matches!(event, PtyEvent::Output { data, .. } if data.contains("__COTERM_FINAL__"))
        }));
        assert!(matches!(events.last(), Some(PtyEvent::Exit { .. })));
        assert!(manager.get(&info.id).is_none());
        assert_eq!(
            manager.write(&info.id, "true\r").unwrap_err().to_string(),
            "Terminal not found."
        );
    }

    #[test]
    fn pty_lifecycle_kill_is_once_and_dispose_is_silent() {
        let (manager, receiver, directory) = manager();
        let first = manager.create(input(&directory)).expect("first PTY");
        manager.kill(&first.id).expect("kill PTY");
        assert_eq!(
            manager.kill(&first.id).unwrap_err().to_string(),
            "Terminal not found."
        );
        receive_until(
            &receiver,
            |event| matches!(event, PtyEvent::Exit { terminal_id, exit_code: 0, .. } if terminal_id == &first.id),
        );

        let second = manager.create(input(&directory)).expect("second PTY");
        let third = manager.create(input(&directory)).expect("third PTY");
        manager.dispose();
        assert!(manager.list().is_empty());
        assert!(manager.get(&second.id).is_none());
        assert!(manager.get(&third.id).is_none());
        while receiver.try_recv().is_ok() {}
        // Output already queued is harmless, but dispose must not publish an
        // Exit event for either terminal.
        while let Ok(event) = receiver.recv_timeout(Duration::from_millis(250)) {
            assert!(!matches!(
                event,
                PtyEvent::Exit { ref terminal_id, .. }
                    if terminal_id == &second.id || terminal_id == &third.id
            ));
        }
    }

    #[test]
    fn pty_lifecycle_spawn_failure_leaves_no_registry_entry() {
        let manager = PtyManager::with_environment([
            ("PATH", "/definitely/missing"),
            ("SHELL", "/definitely/missing-shell"),
        ]);
        let directory = TempDir::new().expect("temporary cwd");
        let mut create = input(&directory);
        create.profile = ShellProfile::Powershell;
        let error = manager.create(create).expect_err("missing shell must fail");
        assert!(error.to_string().contains("Failed to spawn powershell5"));
        assert!(manager.list().is_empty());
    }

    #[test]
    fn agent_detection_same_state_rule_change_notifies_mail_refresh_hook() {
        let (manager, _receiver, directory) = manager();
        let info = manager.create(input(&directory)).expect("spawn bash PTY");
        let terminal = manager.terminal(&info.id).expect("managed terminal");
        let observed = Arc::new(Mutex::new(Vec::<String>::new()));
        let listener_observed = Arc::clone(&observed);
        manager.on_screen_candidate(move |terminal_id| {
            listener_observed
                .lock()
                .unwrap()
                .push(terminal_id.to_owned());
        });
        for rule in ["claude_waiting_input", "claude_working"] {
            set_screen_candidate(
                &manager.runtime,
                &terminal,
                &AgentCandidate {
                    terminal_id: info.id.clone(),
                    state: PtyState::WaitingInput,
                    matched_rule_id: rule.to_owned(),
                    manifest_version: "test".to_owned(),
                    evaluated_at: "2026-11-21T00:00:00Z".to_owned(),
                },
            );
        }
        assert_eq!(
            manager.get_screen_rule_id(&info.id).as_deref(),
            Some("claude_working")
        );
        assert_eq!(
            observed.lock().unwrap().as_slice(),
            [info.id.clone(), info.id.clone()]
        );
        manager.kill(&info.id).unwrap();
    }

    struct FakeJev {
        verdict: JevQuietVerdict,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl FakeJev {
        fn new(verdict: JevQuietVerdict) -> Self {
            Self {
                verdict,
                calls: std::sync::atomic::AtomicUsize::new(0),
            }
        }
    }

    impl JevQuietVerifier for FakeJev {
        fn is_enabled(&self) -> bool {
            true
        }

        fn classify_quiet_screen(&self, _screen: Option<&str>) -> Option<JevVerdictResult> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            Some(JevVerdictResult {
                verdict: self.verdict,
                confidence: 0.95,
            })
        }
    }

    fn agent_manager_with_jev(
        directory: &TempDir,
        verdict: JevQuietVerdict,
    ) -> (PtyManager, TerminalInfo, Arc<FakeJev>) {
        let manager = PtyManager::with_environment_and_output_options(
            [
                ("PATH", "/usr/bin:/bin"),
                ("SHELL", "/bin/bash"),
                ("HOME", "/tmp"),
                ("COTERM_TEST_DISABLE_SHELL_INTEGRATION", "1"),
            ],
            PtyOutputOptions {
                flush_interval: Duration::from_millis(1),
                pending_max_chars: 1024,
                agent_quiet_interval: Duration::from_millis(50),
            },
        );
        let mut create = input(directory);
        create.is_agent = true;
        create.agent_profile = Some("claude-official".to_owned());
        let info = manager.create(create).expect("agent PTY");
        manager
            .write(&info.id, "Allow this edit? (y/n)\r")
            .expect("human input");
        let fake = Arc::new(FakeJev::new(verdict));
        manager.set_jev_verifier(Some(fake.clone()));
        (manager, info, fake)
    }

    fn await_state(manager: &PtyManager, terminal_id: &str, expected: PtyState) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while manager.get_pty_state(terminal_id) != Some(expected) {
            assert!(Instant::now() < deadline, "expected {expected:?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Wait until the shell has both echoed the injected line and printed a
    /// fresh prompt. Startup output arrives in bursts more than one quiet
    /// window apart, so the verifier must only be installed once that burst
    /// has settled or stale windows consume extra verdicts.
    fn await_shell_echoed_line(manager: &PtyManager, terminal_id: &str) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !manager
            .get_screen_snapshot(terminal_id)
            .is_some_and(|screen| {
                screen
                    .split("syntax error near unexpected token")
                    .nth(1)
                    .is_some_and(|tail| tail.contains('$'))
            })
        {
            assert!(
                Instant::now() < deadline,
                "shell never echoed the injected line"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn pty_lifecycle_jev_waiting_input_respects_pending_human_turn() {
        let directory = TempDir::new().expect("temporary cwd");
        let (manager, info, fake) =
            agent_manager_with_jev(&directory, JevQuietVerdict::WaitingInput);
        await_state(&manager, &info.id, PtyState::WaitingInput);
        assert_eq!(
            manager.get_pty_state_source(&info.id),
            Some(PtyStateSource::Jev)
        );
        assert!(fake.calls.load(Ordering::SeqCst) >= 1);
        manager.dispose();
    }

    #[test]
    fn pty_lifecycle_jev_still_working_defers_done_only_twice() {
        let directory = TempDir::new().expect("temporary cwd");
        let (manager, info, fake) =
            agent_manager_with_jev(&directory, JevQuietVerdict::StillWorking);
        // Let the startup output settle, then start one clean quiet window
        // with the verifier already installed.
        await_shell_echoed_line(&manager, &info.id);
        let terminal = manager.terminal(&info.id).expect("managed terminal");
        let settled_calls = fake.calls.load(Ordering::SeqCst);
        await_state(&manager, &info.id, PtyState::Done);
        assert_eq!(
            manager.get_pty_state_source(&info.id),
            Some(PtyStateSource::Heuristic)
        );
        assert_eq!(
            terminal.jev_deferrals.load(Ordering::SeqCst),
            2,
            "Done must be deferred exactly twice"
        );
        // Every quiet window after the settle asks the verifier once: two
        // deferrals then the Done fallback. Startup burst windows consumed
        // before the settle are excluded by the baseline snapshot.
        let calls = fake.calls.load(Ordering::SeqCst) - settled_calls;
        assert!(calls >= 3, "expected at least 3 verdicts, got {calls}");
        manager.dispose();
    }
}

#[cfg(all(test, unix))]
mod output_policy;

#[cfg(all(test, unix))]
mod scrollback_and_output;

#[cfg(all(test, unix))]
mod osc_state_activity;

#[cfg(all(test, unix))]
mod agent_detection;
