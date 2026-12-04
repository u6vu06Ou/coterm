//! Event-driven, cancellable waits for terminal state and newly arriving output.
//!
//! The coordinator deliberately has no dependency on a desktop IPC or PTY manager. A host
//! forwards state/data/exit notifications to it and supplies a live-state reader. Registration
//! is synchronous (`start_wait`), and a second state read closes the read/register/recheck
//! boundary. No polling or per-wait terminal-event subscription is used.
//!
//! Output is scanned only after a wait begins. Each match buffer is bounded, and the service
//! never logs or persists terminal content. `WaitResult::matched` intentionally contains the
//! single buffered line required by the Agent API contract; an HTTP/IPC adapter remains
//! responsible for whatever egress redaction that surface requires.

use std::{
    collections::HashMap,
    fmt,
    future::{Future, pending},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    task::{Context, Poll},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use coterm_contracts::dto::{PtyState, PtyStateChangedPayload, TerminalDataPayload};
use regex::RegexBuilder;
use serde::Serialize;
use tokio::{
    sync::{Notify, oneshot, watch},
    task::JoinHandle,
    time::{Instant, Sleep},
};
use uuid::Uuid;

pub const DEFAULT_WAIT_LIMITS: WaitCoordinatorLimits = WaitCoordinatorLimits {
    per_session: 4,
    global: 32,
};

pub const WAIT_DEFAULT_TIMEOUT_SECONDS: u64 = 60;
pub const WAIT_MIN_TIMEOUT_SECONDS: u64 = 1;
pub const WAIT_MAX_TIMEOUT_SECONDS: u64 = 300;
pub const WAIT_MIN_STALE_SECONDS: u64 = 1;
pub const WAIT_MAX_STALE_SECONDS: u64 = 300;
pub const WAIT_MAX_MATCH_PATTERN_CHARS: usize = 512;

// These are UTF-16 code-unit bounds, matching the TypeScript string semantics and wire offsets.
const MATCH_TEXT_MAX_UTF16: usize = 512 * 1024;
const MATCH_SCAN_LOOKBACK_UTF16: usize = 8192;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitCoordinatorLimits {
    pub per_session: usize,
    pub global: usize,
}

impl Default for WaitCoordinatorLimits {
    fn default() -> Self {
        DEFAULT_WAIT_LIMITS
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitLimitSnapshot {
    pub per_session: usize,
    pub per_session_max: usize,
    pub global: usize,
    pub global_max: usize,
    #[serde(rename = "reason")]
    pub reason: WaitLimitReason,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case")]
pub enum WaitLimitReason {
    PerSession,
    Global,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WaitOutcome {
    Matched,
    Match,
    Stale,
    Interrupted,
    Timeout,
    Closed,
    Shutdown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitMatch {
    /// The bounded-buffer line containing the regex hit, without its line terminator.
    pub line: String,
    /// UTF-16 code-unit offset in output observed since the wait began (or was replaced).
    pub offset: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WaitResult {
    pub session_id: String,
    pub target_state: Option<PtyState>,
    pub state: Option<PtyState>,
    pub outcome: WaitOutcome,
    pub observed_at: String,
    /// Serialized as `match`; present only for `WaitOutcome::Match`.
    #[serde(rename = "match", skip_serializing_if = "Option::is_none")]
    pub matched: Option<WaitMatch>,
}

#[derive(Debug)]
pub enum SessionWaitError {
    MissingCondition,
    TimeoutMustBePositive,
    StaleAfterMustBePositive,
    EmptyMatchPattern,
    MatchPatternTooLong {
        max_chars: usize,
    },
    /// Regex diagnostics are deliberately not propagated: they may echo a private pattern.
    InvalidMatchPattern,
    LimitExceeded {
        limits: WaitLimitSnapshot,
    },
    RuntimeUnavailable,
    CompletionClosed,
}

impl SessionWaitError {
    pub const fn code(&self) -> &'static str {
        match self {
            Self::MissingCondition => "MISSING_STATE",
            Self::TimeoutMustBePositive => "INVALID_TIMEOUT",
            Self::StaleAfterMustBePositive => "INVALID_STALE_AFTER",
            Self::EmptyMatchPattern
            | Self::MatchPatternTooLong { .. }
            | Self::InvalidMatchPattern => "INVALID_MATCH",
            Self::LimitExceeded { .. } => "WAIT_LIMIT_EXCEEDED",
            Self::RuntimeUnavailable | Self::CompletionClosed => "WAIT_FAILED",
        }
    }

    pub const fn limits(&self) -> Option<WaitLimitSnapshot> {
        match self {
            Self::LimitExceeded { limits } => Some(*limits),
            _ => None,
        }
    }
}

impl fmt::Display for SessionWaitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingCondition => formatter.write_str(
                "at least one target state, match pattern, or stale duration is required",
            ),
            Self::TimeoutMustBePositive => formatter.write_str("wait timeout must be positive"),
            Self::StaleAfterMustBePositive => {
                formatter.write_str("wait stale duration must be positive")
            }
            Self::EmptyMatchPattern => formatter.write_str("match pattern must not be empty"),
            Self::MatchPatternTooLong { max_chars } => {
                write!(formatter, "match pattern exceeds {max_chars} characters")
            }
            Self::InvalidMatchPattern => formatter.write_str("match pattern is not a valid regex"),
            Self::LimitExceeded { limits } => match limits.reason {
                WaitLimitReason::PerSession => {
                    formatter.write_str("per-session concurrent wait limit exceeded")
                }
                WaitLimitReason::Global => {
                    formatter.write_str("global concurrent wait limit exceeded")
                }
            },
            Self::RuntimeUnavailable => {
                formatter.write_str("session waits require a Tokio runtime")
            }
            Self::CompletionClosed => formatter.write_str("session wait completion was lost"),
        }
    }
}

impl std::error::Error for SessionWaitError {}

/// Cloneable receiver half of an AbortSignal-like cancellation pair.
#[derive(Clone)]
pub struct SessionWaitSignal {
    receiver: watch::Receiver<bool>,
}

impl SessionWaitSignal {
    pub fn is_cancelled(&self) -> bool {
        *self.receiver.borrow()
    }
}

impl fmt::Debug for SessionWaitSignal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionWaitSignal")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

/// Owner half of an AbortSignal-like cancellation pair. Dropping it does not cancel waits.
#[derive(Clone)]
pub struct SessionWaitOwner {
    sender: watch::Sender<bool>,
}

impl SessionWaitOwner {
    pub fn new() -> (Self, SessionWaitSignal) {
        let (sender, receiver) = watch::channel(false);
        (Self { sender }, SessionWaitSignal { receiver })
    }

    pub fn cancel(&self) {
        self.sender.send_replace(true);
    }

    pub fn is_cancelled(&self) -> bool {
        *self.sender.borrow()
    }
}

impl fmt::Debug for SessionWaitOwner {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionWaitOwner")
            .field("cancelled", &self.is_cancelled())
            .finish_non_exhaustive()
    }
}

#[derive(Clone)]
pub struct WaitOptions {
    pub terminal_id: String,
    pub target_state: Option<PtyState>,
    pub stop_on: Vec<PtyState>,
    /// The internal deadline. HTTP adapters should enforce the 1..300 second wire contract.
    pub timeout: Duration,
    /// A positive, bounded regex over new output. Multiline `^`/`$` are enabled.
    pub match_pattern: Option<String>,
    /// Time without a data notification, counted from registration and re-armed by activity.
    pub stale_after: Option<Duration>,
    /// Only `cot --wait`: an already-idle pane must enter a new running turn
    /// before its next `done` state can match. Other state waits stay immediate.
    pub await_new_turn: bool,
    pub cancellation: Option<SessionWaitSignal>,
}

impl WaitOptions {
    pub fn new(terminal_id: impl Into<String>) -> Self {
        Self {
            terminal_id: terminal_id.into(),
            target_state: None,
            stop_on: vec![
                PtyState::Error,
                PtyState::Blocked,
                PtyState::ApprovalRequired,
                PtyState::WaitingInput,
            ],
            timeout: Duration::from_secs(WAIT_DEFAULT_TIMEOUT_SECONDS),
            match_pattern: None,
            stale_after: None,
            await_new_turn: false,
            cancellation: None,
        }
    }

    pub fn target_state(mut self, state: PtyState) -> Self {
        self.target_state = Some(state);
        self
    }

    pub fn stop_on(mut self, states: impl IntoIterator<Item = PtyState>) -> Self {
        self.stop_on = states.into_iter().collect();
        self
    }

    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn match_pattern(mut self, pattern: impl Into<String>) -> Self {
        self.match_pattern = Some(pattern.into());
        self
    }

    pub fn stale_after(mut self, stale_after: Duration) -> Self {
        self.stale_after = Some(stale_after);
        self
    }

    pub fn await_new_turn(mut self) -> Self {
        self.await_new_turn = true;
        self
    }

    pub fn cancellation(mut self, signal: SessionWaitSignal) -> Self {
        self.cancellation = Some(signal);
        self
    }
}

impl fmt::Debug for WaitOptions {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WaitOptions")
            .field("terminal_id", &self.terminal_id)
            .field("target_state", &self.target_state)
            .field("stop_on", &self.stop_on)
            .field("timeout", &self.timeout)
            .field(
                "match_pattern",
                &self.match_pattern.as_ref().map(|_| "<omitted>"),
            )
            .field("stale_after", &self.stale_after)
            .field("await_new_turn", &self.await_new_turn)
            .field("cancellation", &self.cancellation)
            .finish()
    }
}

#[derive(Clone)]
pub struct SessionWaitCoordinator {
    inner: Arc<Inner>,
}

type StateReader = dyn Fn(&str) -> Option<PtyState> + Send + Sync + 'static;

struct Inner {
    read_state: Arc<StateReader>,
    additional_readers: Mutex<Vec<Arc<StateReader>>>,
    limits: WaitCoordinatorLimits,
    state: Mutex<CoordinatorState>,
}

#[derive(Default)]
struct CoordinatorState {
    shutdown: bool,
    pending: HashMap<Uuid, PendingWait>,
    per_session: HashMap<String, usize>,
}

impl CoordinatorState {
    fn remove(&mut self, id: &Uuid) -> Option<PendingWait> {
        let pending = self.pending.remove(id)?;
        if let Some(count) = self.per_session.get_mut(&pending.terminal_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                self.per_session.remove(&pending.terminal_id);
            }
        }
        Some(pending)
    }

    fn drain(&mut self) -> Vec<PendingWait> {
        self.per_session.clear();
        self.pending.drain().map(|(_, pending)| pending).collect()
    }
}

fn target_matches(options: &WaitOptions, current: PtyState, observed_running: &mut bool) -> bool {
    if current == PtyState::Running {
        *observed_running = true;
    }
    Some(current) == options.target_state && (!options.await_new_turn || *observed_running)
}

struct PendingWait {
    terminal_id: String,
    target_state: Option<PtyState>,
    stop_on: Vec<PtyState>,
    await_new_turn: bool,
    completion: oneshot::Sender<WaitResult>,
    activity: Arc<Notify>,
    stale_after: Option<Duration>,
    observed_running: bool,
    matcher: Option<MatchState>,
}

struct RunningWait {
    id: Uuid,
    completion: oneshot::Receiver<WaitResult>,
    activity: Arc<Notify>,
    started_at: Instant,
    timeout: Duration,
    stale_after: Option<Duration>,
    cancellation: Option<SessionWaitSignal>,
}

struct MatchState {
    regex: WaitRegex,
    text: String,
    /// Absolute UTF-16 offset of `text[0]`, reset when output is replaced.
    base_offset: u64,
}

enum WaitRegex {
    Linear(regex::Regex),
    Compatible(fancy_regex::Regex),
}

impl WaitRegex {
    fn find_at(&self, text: &str, start: usize) -> Option<(usize, usize)> {
        match self {
            Self::Linear(regex) => regex
                .find_at(text, start)
                .map(|found| (found.start(), found.end())),
            Self::Compatible(regex) => regex
                .find_from_pos(text, start)
                .ok()
                .flatten()
                .map(|found| (found.start(), found.end())),
        }
    }
}

#[derive(Clone, Copy)]
enum ReportedState {
    Current,
    Exact(PtyState),
    Closed,
}

struct Completion {
    pending: PendingWait,
    outcome: WaitOutcome,
    state: ReportedState,
    matched: Option<WaitMatch>,
}

impl SessionWaitCoordinator {
    pub fn new(read_state: impl Fn(&str) -> Option<PtyState> + Send + Sync + 'static) -> Self {
        Self::with_limits(read_state, DEFAULT_WAIT_LIMITS)
    }

    pub fn with_limits(
        read_state: impl Fn(&str) -> Option<PtyState> + Send + Sync + 'static,
        limits: WaitCoordinatorLimits,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                read_state: Arc::new(read_state),
                additional_readers: Mutex::new(Vec::new()),
                limits,
                state: Mutex::new(CoordinatorState::default()),
            }),
        }
    }

    /// Register a non-overlapping terminal source while retaining the local reader.
    /// The first reader that recognizes a terminal supplies its state.
    pub fn add_state_reader(
        &self,
        reader: impl Fn(&str) -> Option<PtyState> + Send + Sync + 'static,
    ) {
        self.inner
            .additional_readers
            .lock()
            .expect("session wait readers")
            .push(Arc::new(reader));
    }

    fn read_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.inner
            .additional_readers
            .lock()
            .expect("session wait readers")
            .iter()
            .find_map(|reader| reader(terminal_id))
            .or_else(|| (self.inner.read_state)(terminal_id))
    }

    pub fn is_shutdown(&self) -> bool {
        self.lock().shutdown
    }

    pub fn has_session(&self, terminal_id: &str) -> bool {
        self.read_state(terminal_id).is_some()
    }

    pub fn pending_for(&self, terminal_id: &str) -> usize {
        self.lock()
            .per_session
            .get(terminal_id)
            .copied()
            .unwrap_or(0)
    }

    pub fn pending_total(&self) -> usize {
        self.lock().pending.len()
    }

    /// Advisory only; `start_wait` performs the authoritative atomic limit check.
    pub fn would_exceed_limits(&self, terminal_id: &str) -> bool {
        let state = self.lock();
        state.per_session.get(terminal_id).copied().unwrap_or(0) >= self.inner.limits.per_session
            || state.pending.len() >= self.inner.limits.global
    }

    /// Registers before returning, so callers may publish events before awaiting the handle.
    /// Dropping the returned handle cancels its wait; use `wait_for` for the simple async form.
    pub fn start_wait(
        &self,
        mut options: WaitOptions,
    ) -> Result<SessionWaitHandle, SessionWaitError> {
        validate_options(&options)?;
        let matcher = options
            .match_pattern
            .as_deref()
            .map(compile_matcher)
            .transpose()?;
        tokio::runtime::Handle::try_current().map_err(|_| SessionWaitError::RuntimeUnavailable)?;

        // The target always wins over a duplicate stop-state entry, as in the public contract.
        if let Some(target) = options.target_state {
            options.stop_on.retain(|state| *state != target);
        }
        options.stop_on.dedup();

        let started_at = Instant::now();
        let id = Uuid::new_v4();
        let (completion_tx, completion_rx) = oneshot::channel();
        let activity = Arc::new(Notify::new());
        let mut immediate = None;
        let mut observed_running = false;

        {
            // State reads and both checks happen under the notification lock. A concurrently
            // forwarded event either sees this registration or is reflected in the recheck.
            let mut state = self.lock();
            if state.shutdown {
                let current = self.read_state(&options.terminal_id);
                immediate = Some((WaitOutcome::Shutdown, ReportedState::from(current)));
            } else {
                match self.read_state(&options.terminal_id) {
                    None => immediate = Some((WaitOutcome::Closed, ReportedState::Closed)),
                    Some(current) if target_matches(&options, current, &mut observed_running) => {
                        immediate = Some((WaitOutcome::Matched, ReportedState::Exact(current)));
                    }
                    Some(current) if options.stop_on.contains(&current) => {
                        immediate = Some((WaitOutcome::Interrupted, ReportedState::Exact(current)));
                    }
                    Some(_) => {
                        let per_session = state
                            .per_session
                            .get(&options.terminal_id)
                            .copied()
                            .unwrap_or(0);
                        if per_session >= self.inner.limits.per_session
                            || state.pending.len() >= self.inner.limits.global
                        {
                            let reason = if per_session >= self.inner.limits.per_session {
                                WaitLimitReason::PerSession
                            } else {
                                WaitLimitReason::Global
                            };
                            return Err(SessionWaitError::LimitExceeded {
                                limits: WaitLimitSnapshot {
                                    per_session,
                                    per_session_max: self.inner.limits.per_session,
                                    global: state.pending.len(),
                                    global_max: self.inner.limits.global,
                                    reason,
                                },
                            });
                        }

                        state.pending.insert(
                            id,
                            PendingWait {
                                terminal_id: options.terminal_id.clone(),
                                target_state: options.target_state,
                                stop_on: options.stop_on.clone(),
                                await_new_turn: options.await_new_turn,
                                completion: completion_tx,
                                activity: Arc::clone(&activity),
                                stale_after: options.stale_after,
                                observed_running,
                                matcher,
                            },
                        );
                        *state
                            .per_session
                            .entry(options.terminal_id.clone())
                            .or_insert(0) += 1;

                        // Lost-wakeup guard: this also observes a transition made without an
                        // event, or one that occurred between an unlocked reader and registration.
                        match self.read_state(&options.terminal_id) {
                            None => immediate = Some((WaitOutcome::Closed, ReportedState::Closed)),
                            Some(current)
                                if target_matches(&options, current, &mut observed_running) =>
                            {
                                immediate =
                                    Some((WaitOutcome::Matched, ReportedState::Exact(current)));
                            }
                            Some(current) if options.stop_on.contains(&current) => {
                                immediate =
                                    Some((WaitOutcome::Interrupted, ReportedState::Exact(current)));
                            }
                            Some(_) => {}
                        }
                        if immediate.is_some() {
                            state.remove(&id);
                        }
                    }
                }
            }
        }

        if let Some((outcome, state)) = immediate {
            return Ok(SessionWaitHandle::immediate(self.inner.result(
                &options.terminal_id,
                options.target_state,
                outcome,
                match state {
                    ReportedState::Current | ReportedState::Closed => None,
                    ReportedState::Exact(state) => Some(state),
                },
                None,
            )));
        }

        if options
            .cancellation
            .as_ref()
            .is_some_and(SessionWaitSignal::is_cancelled)
        {
            Inner::complete(
                &self.inner,
                &id,
                WaitOutcome::Interrupted,
                ReportedState::Current,
                None,
            );
        }

        let task_inner = Arc::clone(&self.inner);
        let task = tokio::spawn(run_wait(
            task_inner,
            RunningWait {
                id,
                completion: completion_rx,
                activity,
                started_at,
                timeout: options.timeout,
                stale_after: options.stale_after,
                cancellation: options.cancellation,
            },
        ));
        Ok(SessionWaitHandle {
            id,
            inner: Some(Arc::clone(&self.inner)),
            task: Some(task),
            immediate: None,
        })
    }

    pub async fn wait_for(&self, options: WaitOptions) -> Result<WaitResult, SessionWaitError> {
        self.start_wait(options)?.await
    }

    /// Forwards a canonical `PtyStateChangedPayload` notification.
    pub fn on_state_changed(&self, change: &PtyStateChangedPayload) {
        self.on_state(&change.terminal_id, change.state);
    }

    /// String/state adapter for hosts that do not retain the complete payload.
    pub fn on_state(&self, terminal_id: &str, changed_to: PtyState) {
        let mut completions = Vec::new();
        {
            let mut state = self.lock();
            let transitions = state
                .pending
                .iter_mut()
                .filter_map(|(id, wait)| {
                    if wait.terminal_id != terminal_id {
                        return None;
                    }
                    if changed_to == PtyState::Running {
                        wait.observed_running = true;
                    }
                    let target = wait.target_state == Some(changed_to)
                        && (!wait.await_new_turn || wait.observed_running);
                    if target {
                        Some((*id, WaitOutcome::Matched))
                    } else if wait.stop_on.contains(&changed_to) {
                        Some((*id, WaitOutcome::Interrupted))
                    } else {
                        None
                    }
                })
                .collect::<Vec<_>>();
            for (id, outcome) in transitions {
                let Some(pending) = state.remove(&id) else {
                    continue;
                };
                completions.push(Completion {
                    pending,
                    outcome,
                    state: ReportedState::Exact(changed_to),
                    matched: None,
                });
            }
        }
        self.inner.send_all(completions);
    }

    /// Forwards terminal data, including the optional scrollback-replacement semantic.
    pub fn on_terminal_data(&self, payload: &TerminalDataPayload) {
        self.on_output_with_replace(
            &payload.terminal_id,
            &payload.data,
            payload.replace.unwrap_or(false),
        );
    }

    /// Forwards incremental PTY output (never replacement).
    pub fn on_output(&self, terminal_id: &str, data: &str) {
        self.on_output_with_replace(terminal_id, data, false);
    }

    /// Re-arms stale detection and scans only this wait's bounded new-output buffer.
    pub fn on_output_with_replace(&self, terminal_id: &str, data: &str, replace: bool) {
        let mut activities = Vec::new();
        let mut completions = Vec::new();
        {
            let mut state = self.lock();
            let ids = state
                .pending
                .iter()
                .filter(|(_, wait)| wait.terminal_id == terminal_id)
                .map(|(id, _)| *id)
                .collect::<Vec<_>>();
            for id in ids {
                let mut matched = None;
                if let Some(wait) = state.pending.get_mut(&id) {
                    if wait.stale_after.is_some() {
                        activities.push(Arc::clone(&wait.activity));
                    }
                    if let Some(matcher) = wait.matcher.as_mut() {
                        matched = matcher.scan(data, replace);
                    }
                }
                if let Some(matched) = matched
                    && let Some(pending) = state.remove(&id)
                {
                    completions.push(Completion {
                        pending,
                        outcome: WaitOutcome::Match,
                        state: ReportedState::Current,
                        matched: Some(matched),
                    });
                }
            }
        }
        for activity in activities {
            activity.notify_one();
        }
        self.inner.send_all(completions);
    }

    /// Resolves every wait for the terminal as closed, regardless of its other conditions.
    pub fn on_exit(&self, terminal_id: &str) {
        let mut completions = Vec::new();
        {
            let mut state = self.lock();
            let ids = state
                .pending
                .iter()
                .filter(|(_, wait)| wait.terminal_id == terminal_id)
                .map(|(id, _)| *id)
                .collect::<Vec<_>>();
            for id in ids {
                if let Some(pending) = state.remove(&id) {
                    completions.push(Completion {
                        pending,
                        outcome: WaitOutcome::Closed,
                        state: ReportedState::Closed,
                        matched: None,
                    });
                }
            }
        }
        self.inner.send_all(completions);
    }

    /// Idempotently rejects notifications and resolves all pending waits as shutdown.
    pub fn shutdown(&self) {
        let pending = {
            let mut state = self.lock();
            if state.shutdown {
                return;
            }
            state.shutdown = true;
            state.drain()
        };
        self.inner.send_all(
            pending
                .into_iter()
                .map(|pending| Completion {
                    pending,
                    outcome: WaitOutcome::Shutdown,
                    state: ReportedState::Current,
                    matched: None,
                })
                .collect(),
        );
    }

    fn lock(&self) -> MutexGuard<'_, CoordinatorState> {
        self.inner.lock()
    }
}

impl Inner {
    fn lock(&self) -> MutexGuard<'_, CoordinatorState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn read_current(&self, terminal_id: &str) -> Option<PtyState> {
        (self.read_state)(terminal_id)
    }

    fn complete(
        inner: &Arc<Self>,
        id: &Uuid,
        outcome: WaitOutcome,
        state: ReportedState,
        matched: Option<WaitMatch>,
    ) -> bool {
        let pending = inner.lock().remove(id);
        let Some(pending) = pending else {
            return false;
        };
        inner.send_all(vec![Completion {
            pending,
            outcome,
            state,
            matched,
        }]);
        true
    }

    fn send_all(&self, completions: Vec<Completion>) {
        for completion in completions {
            let Completion {
                pending,
                outcome,
                state,
                matched,
            } = completion;
            let state = match state {
                ReportedState::Current => self.read_current(&pending.terminal_id),
                ReportedState::Exact(state) => Some(state),
                ReportedState::Closed => None,
            };
            let result = self.result(
                &pending.terminal_id,
                pending.target_state,
                outcome,
                state,
                matched,
            );
            // A dropped runtime/task may already have gone away. The registration is still fully
            // removed, and no terminal text is logged on this best-effort completion path.
            let _ = pending.completion.send(result);
        }
    }

    fn result(
        &self,
        terminal_id: &str,
        target_state: Option<PtyState>,
        outcome: WaitOutcome,
        state: Option<PtyState>,
        matched: Option<WaitMatch>,
    ) -> WaitResult {
        WaitResult {
            session_id: terminal_id.to_owned(),
            target_state,
            state,
            outcome,
            observed_at: timestamp_now(),
            matched,
        }
    }
}

impl From<Option<PtyState>> for ReportedState {
    fn from(state: Option<PtyState>) -> Self {
        match state {
            Some(state) => Self::Exact(state),
            None => Self::Closed,
        }
    }
}

/// Awaitable wait registration. Cancellation and timeout are normal `WaitResult` outcomes.
pub struct SessionWaitHandle {
    id: Uuid,
    inner: Option<Arc<Inner>>,
    task: Option<JoinHandle<Result<WaitResult, SessionWaitError>>>,
    immediate: Option<WaitResult>,
}

impl SessionWaitHandle {
    fn immediate(result: WaitResult) -> Self {
        Self {
            id: Uuid::nil(),
            inner: None,
            task: None,
            immediate: Some(result),
        }
    }

    pub const fn id(&self) -> Uuid {
        self.id
    }

    pub fn is_immediate(&self) -> bool {
        self.immediate.is_some()
    }

    /// Cancels only this registration. Returns false if another condition already resolved it.
    pub fn cancel(&self) -> bool {
        let Some(inner) = self.inner.as_ref() else {
            return false;
        };
        Inner::complete(
            inner,
            &self.id,
            WaitOutcome::Interrupted,
            ReportedState::Current,
            None,
        )
    }
}

impl fmt::Debug for SessionWaitHandle {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SessionWaitHandle")
            .field("id", &self.id)
            .field("immediate", &self.is_immediate())
            .finish_non_exhaustive()
    }
}

impl Future for SessionWaitHandle {
    type Output = Result<WaitResult, SessionWaitError>;

    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        if let Some(result) = self.immediate.take() {
            return Poll::Ready(Ok(result));
        }
        let task = self
            .task
            .as_mut()
            .expect("SessionWaitHandle polled after completion");
        Pin::new(task)
            .poll(context)
            .map(|joined| joined.unwrap_or(Err(SessionWaitError::CompletionClosed)))
    }
}

impl Drop for SessionWaitHandle {
    fn drop(&mut self) {
        if self.task.as_ref().is_some_and(|task| !task.is_finished()) {
            let _ = self.cancel();
        }
    }
}

async fn run_wait(
    inner: Arc<Inner>,
    registration: RunningWait,
) -> Result<WaitResult, SessionWaitError> {
    let RunningWait {
        id,
        mut completion,
        activity,
        started_at,
        timeout,
        stale_after,
        mut cancellation,
    } = registration;
    let mut deadline = Box::pin(tokio::time::sleep_until(started_at + timeout));
    let mut stale = stale_after.map(|duration| {
        Box::pin(tokio::time::sleep_until(started_at + duration)) as Pin<Box<Sleep>>
    });

    loop {
        tokio::select! {
            biased;
            result = &mut completion => {
                return result.map_err(|_| SessionWaitError::CompletionClosed);
            }
            () = wait_for_cancellation(&mut cancellation) => {
                if cancellation.as_ref().is_some_and(SessionWaitSignal::is_cancelled) {
                    Inner::complete(
                        &inner,
                        &id,
                        WaitOutcome::Interrupted,
                        ReportedState::Current,
                        None,
                    );
                    break;
                } else {
                    // The owner was dropped without cancellation; disable this branch.
                    cancellation = None;
                }
            }
            () = &mut deadline => {
                Inner::complete(
                    &inner,
                    &id,
                    WaitOutcome::Timeout,
                    ReportedState::Current,
                    None,
                );
                break;
            }
            () = activity.notified(), if stale_after.is_some() => {
                // Prefer already-queued activity over a simultaneously-ready stale timer. This
                // preserves the TypeScript coordinator's synchronous timer re-arm semantics.
                if let (Some(timer), Some(duration)) = (stale.as_mut(), stale_after) {
                    timer.as_mut().reset(Instant::now() + duration);
                }
            }
            () = wait_for_stale(&mut stale) => {
                Inner::complete(
                    &inner,
                    &id,
                    WaitOutcome::Stale,
                    ReportedState::Current,
                    None,
                );
                break;
            }
        }
    }
    completion
        .await
        .map_err(|_| SessionWaitError::CompletionClosed)
}

async fn wait_for_stale(stale: &mut Option<Pin<Box<Sleep>>>) {
    match stale {
        Some(timer) => timer.as_mut().await,
        None => pending().await,
    }
}

async fn wait_for_cancellation(cancellation: &mut Option<SessionWaitSignal>) {
    match cancellation {
        Some(signal) if !signal.is_cancelled() => {
            let _ = signal.receiver.changed().await;
        }
        Some(_) => {}
        None => pending().await,
    }
}

fn validate_options(options: &WaitOptions) -> Result<(), SessionWaitError> {
    if options.target_state.is_none()
        && options.match_pattern.is_none()
        && options.stale_after.is_none()
    {
        return Err(SessionWaitError::MissingCondition);
    }
    if options.timeout.is_zero() {
        return Err(SessionWaitError::TimeoutMustBePositive);
    }
    if options
        .stale_after
        .is_some_and(|duration| duration.is_zero())
    {
        return Err(SessionWaitError::StaleAfterMustBePositive);
    }
    if let Some(pattern) = options.match_pattern.as_deref() {
        if pattern.is_empty() {
            return Err(SessionWaitError::EmptyMatchPattern);
        }
        let chars = pattern.encode_utf16().count();
        if chars > WAIT_MAX_MATCH_PATTERN_CHARS {
            return Err(SessionWaitError::MatchPatternTooLong {
                max_chars: WAIT_MAX_MATCH_PATTERN_CHARS,
            });
        }
    }
    Ok(())
}

/// Validate the public HTTP/IPC regex without registering a wait or reading terminal state.
/// The coordinator repeats this check at registration so non-HTTP callers remain protected.
pub fn validate_match_pattern(pattern: &str) -> Result<(), SessionWaitError> {
    let options = WaitOptions::new("").match_pattern(pattern);
    validate_options(&options)?;
    compile_matcher(pattern).map(drop)
}

fn compile_matcher(pattern: &str) -> Result<MatchState, SessionWaitError> {
    let regex = match RegexBuilder::new(pattern).multi_line(true).build() {
        Ok(regex) => WaitRegex::Linear(regex),
        Err(_) => WaitRegex::Compatible(
            fancy_regex::RegexBuilder::new(&format!("(?m){pattern}"))
                // Match JavaScript RegExp rather than silently turning a
                // backtrack-limit error into an ordinary no-match result.
                .backtrack_limit(usize::MAX)
                .build()
                .map_err(|_| SessionWaitError::InvalidMatchPattern)?,
        ),
    };
    Ok(MatchState {
        regex,
        text: String::new(),
        base_offset: 0,
    })
}

impl MatchState {
    fn scan(&mut self, data: &str, replace: bool) -> Option<WaitMatch> {
        if replace {
            self.text.clear();
            self.base_offset = 0;
        }
        self.text.push_str(data);
        self.trim_to_bound();

        // Start slightly before the newly appended region so a marker split across chunks hits.
        let text_units = utf16_len(&self.text);
        let scan_units = text_units
            .saturating_sub(utf16_len(data))
            .saturating_sub(MATCH_SCAN_LOOKBACK_UTF16);
        let scan_from = byte_at_utf16(&self.text, scan_units);
        let (hit_start, _) = self.regex.find_at(&self.text, scan_from)?;
        let line_start = self.text[..hit_start]
            .rfind('\n')
            .map_or(0, |index| index + 1);
        let line_end = self.text[hit_start..]
            .find('\n')
            .map_or(self.text.len(), |index| hit_start + index);
        let line = self.text[line_start..line_end]
            .strip_suffix('\r')
            .unwrap_or(&self.text[line_start..line_end])
            .to_owned();
        let offset = self.base_offset + utf16_len(&self.text[..hit_start]) as u64;
        Some(WaitMatch { line, offset })
    }

    fn trim_to_bound(&mut self) {
        let total = utf16_len(&self.text);
        if total <= MATCH_TEXT_MAX_UTF16 {
            return;
        }
        let excess = total - MATCH_TEXT_MAX_UTF16;
        let mut units = 0;
        let mut byte_end = 0;
        for (index, character) in self.text.char_indices() {
            if units >= excess {
                byte_end = index;
                break;
            }
            units += character.len_utf16();
            byte_end = index + character.len_utf8();
        }
        self.text.drain(..byte_end);
        self.base_offset += units as u64;
    }
}

fn utf16_len(text: &str) -> usize {
    text.encode_utf16().count()
}

fn byte_at_utf16(text: &str, offset: usize) -> usize {
    if offset == 0 {
        return 0;
    }
    let mut units = 0;
    for (index, character) in text.char_indices() {
        if units >= offset {
            return index;
        }
        units += character.len_utf16();
        if units >= offset {
            return index + character.len_utf8();
        }
    }
    text.len()
}

fn timestamp_now() -> String {
    let elapsed = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or(Duration::ZERO);
    timestamp(elapsed)
}

fn timestamp(elapsed: Duration) -> String {
    let seconds = elapsed.as_secs() as i64;
    let days = seconds.div_euclid(86_400);
    let day_seconds = seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = day_seconds / 3_600;
    let minute = (day_seconds % 3_600) / 60;
    let second = day_seconds % 60;
    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{:03}Z",
        elapsed.subsec_millis()
    )
}

// Howard Hinnant's civil-from-days conversion; days are relative to 1970-01-01.
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = shifted - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let mut year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_prime + 2) / 5 + 1;
    let month = month_prime + if month_prime < 10 { 3 } else { -9 };
    if month <= 2 {
        year += 1;
    }
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::{
        DEFAULT_WAIT_LIMITS, MATCH_TEXT_MAX_UTF16, MatchState, PtyState, PtyStateChangedPayload,
        SessionWaitCoordinator, SessionWaitError, SessionWaitOwner, TerminalDataPayload,
        WaitCoordinatorLimits, WaitLimitReason, WaitOptions, WaitOutcome, compile_matcher,
        timestamp, utf16_len,
    };
    use coterm_contracts::dto::PtyStateSource;
    use serde_json::json;
    use std::collections::HashMap;
    use std::time::Duration;

    const TERMINAL: &str = "11111111-1111-4111-8111-111111111111";
    const PROJECT: &str = "22222222-2222-4222-8222-222222222222";

    #[derive(Clone, Default)]
    struct States {
        values: Arc<Mutex<HashMap<String, Option<PtyState>>>>,
    }

    impl States {
        fn with_running(id: &str) -> Self {
            let states = Self::default();
            states.set(id, Some(PtyState::Running));
            states
        }

        fn set(&self, id: &str, state: Option<PtyState>) {
            self.values.lock().unwrap().insert(id.to_owned(), state);
        }

        fn get(&self, id: &str) -> Option<PtyState> {
            self.values.lock().unwrap().get(id).copied().flatten()
        }
    }

    fn coordinator() -> (SessionWaitCoordinator, States) {
        let states = States::with_running(TERMINAL);
        let reader = states.clone();
        (
            SessionWaitCoordinator::new(move |id| reader.get(id)),
            states,
        )
    }

    fn state_options() -> WaitOptions {
        WaitOptions::new(TERMINAL)
            .target_state(PtyState::ApprovalRequired)
            .stop_on([PtyState::Done, PtyState::Error])
            .timeout(Duration::from_secs(2))
    }

    fn state_change(terminal_id: &str, state: PtyState) -> PtyStateChangedPayload {
        PtyStateChangedPayload {
            terminal_id: terminal_id.to_owned(),
            project_id: PROJECT.to_owned(),
            state,
            previous_state: Some(PtyState::Running),
            source: PtyStateSource::Osc,
        }
    }

    #[tokio::test]
    async fn additional_remote_state_reader_resolves_its_own_terminal() {
        let (coordinator, _) = coordinator();
        coordinator.add_state_reader(|id| {
            (id == "remote:company:pane").then_some(PtyState::ApprovalRequired)
        });
        let result = coordinator
            .wait_for(
                WaitOptions::new("remote:company:pane")
                    .target_state(PtyState::ApprovalRequired)
                    .timeout(Duration::from_millis(10)),
            )
            .await
            .expect("remote immediate state");
        assert_eq!(result.outcome, WaitOutcome::Matched);
    }

    #[tokio::test]
    async fn workspace_session_wait_fast_paths_and_state_notifications() {
        let (coordinator, states) = coordinator();
        states.set(TERMINAL, Some(PtyState::ApprovalRequired));
        let fast = coordinator.wait_for(state_options()).await.unwrap();
        assert_eq!(fast.outcome, WaitOutcome::Matched);
        assert!(fast.observed_at.ends_with('Z'));
        assert_eq!(coordinator.pending_total(), 0);

        states.set(TERMINAL, Some(PtyState::Error));
        let interrupted = coordinator.wait_for(state_options()).await.unwrap();
        assert_eq!(interrupted.outcome, WaitOutcome::Interrupted);
        assert_eq!(interrupted.state, Some(PtyState::Error));

        states.set(TERMINAL, Some(PtyState::Running));
        let handle = coordinator.start_wait(state_options()).unwrap();
        assert_eq!(coordinator.pending_for(TERMINAL), 1);
        states.set(TERMINAL, Some(PtyState::ApprovalRequired));
        coordinator.on_state_changed(&state_change(TERMINAL, PtyState::ApprovalRequired));
        let event = handle.await.unwrap();
        assert_eq!(event.outcome, WaitOutcome::Matched);
        assert_eq!(event.state, Some(PtyState::ApprovalRequired));
        assert_eq!(coordinator.pending_for(TERMINAL), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_normal_regex_match_has_bounded_line_and_offset() {
        let (coordinator, _states) = coordinator();
        let handle = coordinator
            .start_wait(
                WaitOptions::new(TERMINAL)
                    .match_pattern(r"^DONE\b")
                    .stop_on([PtyState::Error]),
            )
            .unwrap();
        coordinator.on_output(TERMINAL, "working...\r\n");
        coordinator.on_terminal_data(&TerminalDataPayload {
            terminal_id: TERMINAL.to_owned(),
            project_id: PROJECT.to_owned(),
            data: "DONE ok.md written\r\n".to_owned(),
            replace: None,
            force: None,
            revision: 1,
        });
        let result = handle.await.unwrap();
        assert_eq!(result.outcome, WaitOutcome::Match);
        assert_eq!(result.target_state, None);
        assert_eq!(result.state, Some(PtyState::Running));
        let matched = result.matched.as_ref().unwrap();
        assert_eq!(matched.line, "DONE ok.md written");
        assert_eq!(matched.offset, 12);
        assert_eq!(
            serde_json::to_value(result).unwrap()["match"],
            json!({
                "line": "DONE ok.md written",
                "offset": 12,
            })
        );
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_matches_across_chunks_and_ignores_old_scrollback() {
        let (coordinator, _states) = coordinator();
        let handle = coordinator
            .start_wait(
                WaitOptions::new(TERMINAL)
                    .match_pattern("MARKER")
                    .timeout(Duration::from_millis(40)),
            )
            .unwrap();
        // No existing-scrollback reader exists: only notifications after registration are seen.
        coordinator.on_output(TERMINAL, "MAR");
        tokio::time::sleep(Duration::from_millis(10)).await;
        assert_eq!(coordinator.pending_for(TERMINAL), 1);
        coordinator.on_output(TERMINAL, "KER");
        let result = handle.await.unwrap();
        assert_eq!(result.outcome, WaitOutcome::Match);
        assert_eq!(result.matched.unwrap().offset, 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_replacement_discards_old_match_text_and_resets_offset() {
        let (coordinator, _states) = coordinator();
        let handle = coordinator
            .start_wait(WaitOptions::new(TERMINAL).match_pattern("AB"))
            .unwrap();
        coordinator.on_output(TERMINAL, "A");
        coordinator.on_output_with_replace(TERMINAL, "B", true);
        coordinator.on_output(TERMINAL, "AB");
        let result = handle.await.unwrap();
        assert_eq!(result.matched.as_ref().unwrap().line, "BAB");
        assert_eq!(result.matched.unwrap().offset, 1);
    }

    #[tokio::test]
    async fn workspace_session_wait_timeout_is_a_normal_result_and_cleans_up() {
        let (coordinator, _states) = coordinator();
        let handle = coordinator
            .start_wait(state_options().timeout(Duration::from_millis(20)))
            .unwrap();
        let result = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, WaitOutcome::Timeout);
        assert_eq!(result.state, Some(PtyState::Running));
        assert_eq!(coordinator.pending_total(), 0);
        coordinator.on_state(TERMINAL, PtyState::ApprovalRequired);
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_owner_and_handle_cancellation_interrupt() {
        let (coordinator, _states) = coordinator();
        let (owner, signal) = SessionWaitOwner::new();
        let owner_wait = coordinator
            .start_wait(state_options().cancellation(signal))
            .unwrap();
        owner.cancel();
        assert_eq!(owner_wait.await.unwrap().outcome, WaitOutcome::Interrupted);

        let handle_wait = coordinator.start_wait(state_options()).unwrap();
        assert!(!handle_wait.id().is_nil());
        assert!(handle_wait.cancel());
        assert!(!handle_wait.cancel());
        assert_eq!(handle_wait.await.unwrap().outcome, WaitOutcome::Interrupted);
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_pre_cancelled_owner_still_cleans_registration() {
        let (coordinator, _states) = coordinator();
        let (owner, signal) = SessionWaitOwner::new();
        owner.cancel();
        let result = coordinator
            .wait_for(state_options().cancellation(signal))
            .await
            .unwrap();
        assert_eq!(result.outcome, WaitOutcome::Interrupted);
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_dropping_handle_cancels_and_releases_limit() {
        let (coordinator, _states) = coordinator();
        let handle = coordinator.start_wait(state_options()).unwrap();
        assert_eq!(coordinator.pending_for(TERMINAL), 1);
        drop(handle);
        assert_eq!(coordinator.pending_for(TERMINAL), 0);
        let next = coordinator.start_wait(state_options()).unwrap();
        next.cancel();
    }

    #[tokio::test]
    async fn workspace_session_wait_shutdown_resolves_pending_and_future_waits() {
        let (coordinator, _states) = coordinator();
        let pending = coordinator.start_wait(state_options()).unwrap();
        coordinator.shutdown();
        coordinator.shutdown();
        assert_eq!(pending.await.unwrap().outcome, WaitOutcome::Shutdown);
        assert_eq!(coordinator.pending_total(), 0);
        assert!(coordinator.is_shutdown());
        let after = coordinator.wait_for(state_options()).await.unwrap();
        assert_eq!(after.outcome, WaitOutcome::Shutdown);
        assert!(!after.session_id.is_empty());
    }

    #[tokio::test]
    async fn workspace_session_wait_per_session_limit_is_four_and_is_atomic_on_registration() {
        let (coordinator, _states) = coordinator();
        let mut waits = Vec::new();
        for _ in 0..DEFAULT_WAIT_LIMITS.per_session {
            waits.push(coordinator.start_wait(state_options()).unwrap());
        }
        assert!(coordinator.would_exceed_limits(TERMINAL));
        let error = coordinator.start_wait(state_options()).unwrap_err();
        let SessionWaitError::LimitExceeded { limits } = error else {
            panic!("expected per-session limit");
        };
        assert_eq!(limits.reason, WaitLimitReason::PerSession);
        assert_eq!(limits.per_session, 4);
        waits.remove(0).cancel();
        assert_eq!(coordinator.pending_for(TERMINAL), 3);
        waits.push(coordinator.start_wait(state_options()).unwrap());
        for wait in waits {
            wait.cancel();
        }
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_global_limit_is_thirty_two_across_sessions() {
        let states = States::default();
        let reader = states.clone();
        let coordinator = SessionWaitCoordinator::new(move |id| reader.get(id));
        let mut waits = Vec::new();
        for index in 0..32 {
            let id = format!("00000000-0000-4000-8000-{index:012}");
            states.set(&id, Some(PtyState::Running));
            waits.push(
                coordinator
                    .start_wait(WaitOptions::new(&id).target_state(PtyState::Done))
                    .unwrap(),
            );
        }
        assert_eq!(coordinator.pending_total(), 32);
        let extra = "00000000-0000-4000-8000-000000000032";
        states.set(extra, Some(PtyState::Running));
        let error = coordinator
            .start_wait(WaitOptions::new(extra).target_state(PtyState::Done))
            .unwrap_err();
        assert_eq!(error.limits().unwrap().reason, WaitLimitReason::Global);
        assert!(coordinator.would_exceed_limits(extra));
        coordinator.shutdown();
        for wait in waits {
            assert_eq!(wait.await.unwrap().outcome, WaitOutcome::Shutdown);
        }
    }

    #[tokio::test]
    async fn workspace_session_wait_custom_limits_are_enforced() {
        let states = States::with_running(TERMINAL);
        let reader = states.clone();
        let coordinator = SessionWaitCoordinator::with_limits(
            move |id| reader.get(id),
            WaitCoordinatorLimits {
                per_session: 1,
                global: 2,
            },
        );
        let first = coordinator.start_wait(state_options()).unwrap();
        assert!(matches!(
            coordinator.start_wait(state_options()),
            Err(SessionWaitError::LimitExceeded { .. })
        ));
        first.cancel();
    }

    #[tokio::test]
    async fn workspace_session_wait_idle_new_turn_ignores_old_done_until_running_finishes() {
        let (coordinator, states) = coordinator();
        states.set(TERMINAL, Some(PtyState::Done));
        let wait = coordinator
            .start_wait(
                WaitOptions::new(TERMINAL)
                    .target_state(PtyState::Done)
                    .await_new_turn()
                    .timeout(Duration::from_secs(2)),
            )
            .unwrap();
        assert_eq!(coordinator.pending_for(TERMINAL), 1);
        coordinator.on_state(TERMINAL, PtyState::Done);
        assert_eq!(
            coordinator.pending_for(TERMINAL),
            1,
            "the idle screen before send must not complete a new-turn wait"
        );

        states.set(TERMINAL, Some(PtyState::Running));
        coordinator.on_state(TERMINAL, PtyState::Running);
        states.set(TERMINAL, Some(PtyState::Done));
        coordinator.on_state(TERMINAL, PtyState::Done);
        let result = wait.await.unwrap();
        assert_eq!(result.outcome, WaitOutcome::Matched);
        assert_eq!(result.state, Some(PtyState::Done));

        // The longstanding Agent API wait remains immediate when it did not
        // explicitly request the mail-only new-turn gate.
        let ordinary = coordinator
            .start_wait(WaitOptions::new(TERMINAL).target_state(PtyState::Done))
            .unwrap()
            .await
            .unwrap();
        assert_eq!(ordinary.outcome, WaitOutcome::Matched);
    }

    #[tokio::test]
    async fn workspace_session_wait_recheck_closes_lost_wakeup_window() {
        let calls = Arc::new(Mutex::new(0));
        let reader_calls = Arc::clone(&calls);
        let coordinator = SessionWaitCoordinator::new(move |_| {
            let mut calls = reader_calls.lock().unwrap();
            *calls += 1;
            if *calls == 1 {
                Some(PtyState::Running)
            } else {
                Some(PtyState::ApprovalRequired)
            }
        });
        let result = coordinator.wait_for(state_options()).await.unwrap();
        assert_eq!(result.outcome, WaitOutcome::Matched);
        assert_eq!(result.state, Some(PtyState::ApprovalRequired));
        assert_eq!(*calls.lock().unwrap(), 2);
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_exit_closes_only_that_terminal_and_ignores_late_events() {
        let other = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        let (coordinator, states) = coordinator();
        states.set(other, Some(PtyState::Running));
        let closed = coordinator.start_wait(state_options()).unwrap();
        let remaining = coordinator
            .start_wait(WaitOptions::new(other).target_state(PtyState::Done))
            .unwrap();
        states.set(TERMINAL, None);
        coordinator.on_exit(TERMINAL);
        let result = closed.await.unwrap();
        assert_eq!(result.outcome, WaitOutcome::Closed);
        assert_eq!(result.state, None);
        assert_eq!(coordinator.pending_for(other), 1);
        coordinator.on_output(TERMINAL, "late output");
        coordinator.on_state(TERMINAL, PtyState::ApprovalRequired);
        remaining.cancel();
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_stale_counts_from_start_and_output_rearms_it() {
        let (coordinator, _states) = coordinator();
        let handle = coordinator
            .start_wait(
                WaitOptions::new(TERMINAL)
                    .stale_after(Duration::from_millis(60))
                    .timeout(Duration::from_secs(2)),
            )
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        coordinator.on_output(TERMINAL, "growth");
        tokio::time::sleep(Duration::from_millis(40)).await;
        assert_eq!(coordinator.pending_for(TERMINAL), 1);
        let result = tokio::time::timeout(Duration::from_secs(1), handle)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.outcome, WaitOutcome::Stale);
        assert_eq!(result.state, Some(PtyState::Running));
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[tokio::test]
    async fn workspace_session_wait_state_can_win_before_stale_or_match() {
        let (coordinator, states) = coordinator();
        let state_first = coordinator
            .start_wait(
                state_options()
                    .target_state(PtyState::Done)
                    .stale_after(Duration::from_millis(20))
                    .match_pattern("DONE"),
            )
            .unwrap();
        states.set(TERMINAL, Some(PtyState::Done));
        coordinator.on_state(TERMINAL, PtyState::Done);
        assert_eq!(state_first.await.unwrap().outcome, WaitOutcome::Matched);

        states.set(TERMINAL, Some(PtyState::Running));
        let match_first = coordinator
            .start_wait(
                state_options()
                    .target_state(PtyState::Done)
                    .match_pattern("DONE"),
            )
            .unwrap();
        coordinator.on_output(TERMINAL, "DONE\n");
        assert_eq!(match_first.await.unwrap().outcome, WaitOutcome::Match);
    }

    #[tokio::test]
    async fn workspace_session_wait_input_validation_has_stable_non_private_errors() {
        let (coordinator, _states) = coordinator();
        assert!(matches!(
            coordinator.start_wait(WaitOptions::new(TERMINAL)),
            Err(SessionWaitError::MissingCondition)
        ));
        assert!(matches!(
            coordinator.start_wait(state_options().timeout(Duration::ZERO)),
            Err(SessionWaitError::TimeoutMustBePositive)
        ));
        assert!(matches!(
            coordinator.start_wait(WaitOptions::new(TERMINAL).stale_after(Duration::ZERO)),
            Err(SessionWaitError::StaleAfterMustBePositive)
        ));
        assert!(matches!(
            coordinator.start_wait(WaitOptions::new(TERMINAL).match_pattern("")),
            Err(SessionWaitError::EmptyMatchPattern)
        ));
        assert!(matches!(
            coordinator.start_wait(WaitOptions::new(TERMINAL).match_pattern("x".repeat(513))),
            Err(SessionWaitError::MatchPatternTooLong { .. })
        ));
        let error = coordinator
            .start_wait(WaitOptions::new(TERMINAL).match_pattern("secret("))
            .unwrap_err();
        assert_eq!(error.code(), "INVALID_MATCH");
        assert!(!error.to_string().contains("secret"));
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[test]
    fn workspace_session_wait_match_buffer_and_result_line_preserve_privacy_bound() {
        let mut matcher = compile_matcher("END$").unwrap();
        let prefix = "x".repeat(MATCH_TEXT_MAX_UTF16 + 100);
        let matched = matcher.scan(&(prefix + "END"), false).unwrap();
        assert!(utf16_len(&matcher.text) <= MATCH_TEXT_MAX_UTF16);
        assert_eq!(matched.offset, (MATCH_TEXT_MAX_UTF16 + 100) as u64);
        assert!(matched.line.ends_with("END"));
        assert!(utf16_len(&matched.line) <= MATCH_TEXT_MAX_UTF16);
        assert!(matcher.base_offset >= 100);
    }

    #[tokio::test]
    async fn workspace_session_wait_chunk_scan_preserves_full_buffer_anchors() {
        let coordinator = SessionWaitCoordinator::new(|_| Some(PtyState::Running));
        let wait = coordinator
            .start_wait(
                WaitOptions::new("terminal")
                    .match_pattern(r"^DONE(?=\n)")
                    .timeout(Duration::from_secs(1)),
            )
            .unwrap();
        coordinator.on_output("terminal", &format!("{}DONE\n", "X".repeat(9_994)));
        assert_eq!(coordinator.pending_for("terminal"), 1);
        coordinator.on_output("terminal", "x");
        tokio::task::yield_now().await;
        assert_eq!(
            coordinator.pending_for("terminal"),
            1,
            "scan position 1808 is not a real line boundary"
        );
        drop(wait);
    }

    #[tokio::test]
    async fn workspace_session_wait_supports_javascript_lookaround_and_backreferences() {
        let regex = fancy_regex::RegexBuilder::new(r"(?m)(?<=READY)(\d+)\1")
            .backtrack_limit(usize::MAX)
            .build()
            .unwrap();
        assert!(regex.find("READY1212").unwrap().is_some());
        let coordinator = SessionWaitCoordinator::new(|_| Some(PtyState::Running));
        let wait = coordinator
            .start_wait(
                WaitOptions::new("terminal")
                    .match_pattern(r"(?<=READY)(\d+)\1")
                    .timeout(Duration::from_secs(1)),
            )
            .unwrap();
        coordinator.on_output("terminal", "READY1212\n");
        let result = wait.await.unwrap();
        assert_eq!(result.outcome, WaitOutcome::Match);
        let matched = result.matched.unwrap();
        assert_eq!(matched.line, "READY1212");
        assert_eq!(matched.offset, 5);
    }

    #[test]
    fn workspace_session_wait_unicode_offsets_match_typescript_utf16_semantics() {
        let mut matcher = compile_matcher("DONE").unwrap();
        let matched = matcher.scan("🦀 DONE\r\n", false).unwrap();
        assert_eq!(matched.offset, 3);
        assert_eq!(matched.line, "🦀 DONE");
    }

    #[test]
    fn workspace_session_wait_timestamp_is_rfc3339_utc() {
        assert_eq!(timestamp(Duration::ZERO), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            timestamp(Duration::from_millis(951_782_400_123)),
            "2000-02-29T00:00:00.123Z"
        );
    }

    #[test]
    fn workspace_session_wait_start_outside_runtime_is_an_error_not_a_panic() {
        let (coordinator, _states) = coordinator();
        assert!(matches!(
            coordinator.start_wait(state_options()),
            Err(SessionWaitError::RuntimeUnavailable)
        ));
        assert_eq!(coordinator.pending_total(), 0);
    }

    #[test]
    fn workspace_session_wait_debug_options_omit_regex_contents() {
        let options = WaitOptions::new(TERMINAL).match_pattern("private-token-pattern");
        let debug = format!("{options:?}");
        assert!(!debug.contains("private-token-pattern"));
        let _: MatchState = compile_matcher("unused").unwrap();
    }
}
