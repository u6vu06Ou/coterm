//! Agent-done desktop notifications.
//!
//! Canonical PTY state remains owned by `PtyManager`. This module only keeps
//! ephemeral notification timing state and delivers metadata-only native
//! toasts; terminal output and prompts never enter the notification payload.

use std::{
    collections::HashMap,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::Duration,
};

use chrono::{DateTime, Utc};
use coterm_contracts::dto::{PtyState, PtyStateChangedPayload, ShellProfile, TerminalInfo};
use coterm_core::WorkspaceOperations;
use coterm_terminal::{
    PtyEvent, clean_session_title, cwd_basename, is_agent_working, is_attention_state,
    shell_executable_name, shell_title,
};
use serde_json::{Value, json};
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_notification::{ActionPerformed, NotificationExt};
use uuid::Uuid;

use crate::terminal_bridge::TerminalBridge;

const TOAST_COOLDOWN_MS: i64 = 10_000;
const DONE_SETTLE_MS: i64 = 12_000;
const ATTENTION_SETTLE_MS: i64 = 2_000;
const MIN_WORKING_SPAN_MS: i64 = 20_000;
const DONE_MIN_GAP_MS: i64 = 60_000;
const WORKER_POLL: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AgentToastTimings {
    done_settle_ms: i64,
    attention_settle_ms: i64,
    min_working_span_ms: i64,
    done_min_gap_ms: i64,
}

impl Default for AgentToastTimings {
    fn default() -> Self {
        Self {
            done_settle_ms: DONE_SETTLE_MS,
            attention_settle_ms: ATTENTION_SETTLE_MS,
            min_working_span_ms: MIN_WORKING_SPAN_MS,
            done_min_gap_ms: DONE_MIN_GAP_MS,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentToastKind {
    Done,
    Attention,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AgentToastSkipReason {
    Disabled,
    AgentOwned,
    NotFromWorking,
    NoUserTurn,
    ShortWorking,
    AlreadyNotified,
    Cooldown,
    DoneGap,
    FocusedSelected,
    Notify,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AgentToastDecision {
    notify: bool,
    kind: Option<AgentToastKind>,
    reason: AgentToastSkipReason,
}

impl AgentToastDecision {
    fn skip(reason: AgentToastSkipReason) -> Self {
        Self {
            notify: false,
            kind: None,
            reason,
        }
    }
}

struct AgentToastDecisionInput {
    is_enabled: bool,
    window_focused: bool,
    is_selected: bool,
    owned_by_agent_api: bool,
    turn_notified: bool,
    last_notify_at: Option<i64>,
    last_done_toast_at: Option<i64>,
    working_span_ms: Option<i64>,
    done_toast_fired: bool,
    user_turn: bool,
    previous: Option<PtyState>,
    next: PtyState,
    now: i64,
    timings: AgentToastTimings,
}

fn is_toast_candidate(previous: Option<PtyState>, next: PtyState) -> bool {
    is_agent_working(previous) && (next == PtyState::Done || is_attention_state(next))
}

/// Preserve the original decision precedence. In particular, attention is a
/// candidate for the short settle reducer but the full decision deliberately
/// rejects it: the current product only notifies for finished main-agent turns.
fn decide_agent_toast(input: &AgentToastDecisionInput) -> AgentToastDecision {
    if !input.is_enabled {
        return AgentToastDecision::skip(AgentToastSkipReason::Disabled);
    }
    if input.owned_by_agent_api {
        return AgentToastDecision::skip(AgentToastSkipReason::AgentOwned);
    }
    if !is_toast_candidate(input.previous, input.next) || input.next != PtyState::Done {
        return AgentToastDecision::skip(AgentToastSkipReason::NotFromWorking);
    }
    if !input.user_turn {
        return AgentToastDecision::skip(AgentToastSkipReason::NoUserTurn);
    }
    if !is_attention_state(input.next)
        && input.done_toast_fired
        && input
            .working_span_ms
            .is_none_or(|span| span < input.timings.min_working_span_ms)
    {
        return AgentToastDecision::skip(AgentToastSkipReason::ShortWorking);
    }
    if input.turn_notified {
        return AgentToastDecision::skip(AgentToastSkipReason::AlreadyNotified);
    }
    if input
        .last_notify_at
        .is_some_and(|at| input.now - at < TOAST_COOLDOWN_MS)
    {
        return AgentToastDecision::skip(AgentToastSkipReason::Cooldown);
    }
    if input
        .last_done_toast_at
        .is_some_and(|at| input.now - at < input.timings.done_min_gap_ms)
    {
        return AgentToastDecision::skip(AgentToastSkipReason::DoneGap);
    }
    if input.window_focused && input.is_selected {
        return AgentToastDecision::skip(AgentToastSkipReason::FocusedSelected);
    }
    AgentToastDecision {
        notify: true,
        kind: Some(if is_attention_state(input.next) {
            AgentToastKind::Attention
        } else {
            AgentToastKind::Done
        }),
        reason: AgentToastSkipReason::Notify,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct ToastTitleInfo {
    is_agent: bool,
    profile: ShellProfile,
    cwd: String,
    title: String,
    agent_summary_title: Option<String>,
    owned_by_agent_api: bool,
    agent_handle: Option<String>,
}

impl From<TerminalInfo> for ToastTitleInfo {
    fn from(info: TerminalInfo) -> Self {
        Self {
            is_agent: info.is_agent,
            profile: info.profile,
            cwd: info.cwd,
            title: info.title,
            agent_summary_title: info.agent_summary_title,
            owned_by_agent_api: info.owned_by_agent_api,
            agent_handle: info.agent_handle,
        }
    }
}

fn agent_toast_title(info: Option<&ToastTitleInfo>) -> Option<String> {
    let info = info?;
    let base = cwd_basename(&info.cwd);
    let mut title = None;
    if info.is_agent {
        let shell_default = shell_title(info.profile);
        title = [
            info.agent_summary_title.as_deref(),
            Some(info.title.as_str()),
        ]
        .into_iter()
        .flatten()
        .filter_map(clean_session_title)
        .find(|candidate| {
            Some(candidate.as_str()) != Some(shell_default)
                && base != Some(candidate.as_str())
                && shell_executable_name(candidate).is_none()
        });
    }
    let title = title.as_deref().or(base).map(ToOwned::to_owned)?;
    Some(match info.agent_handle.as_deref() {
        Some(handle) if !handle.is_empty() => format!("{title} · {handle}"),
        _ => title,
    })
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct AgentToastShowInput {
    terminal_id: String,
    title: String,
    body: String,
}

trait AgentDoneToastHost: Send + Sync + 'static {
    fn terminal(&self, terminal_id: &str) -> Option<ToastTitleInfo>;
    fn is_enabled(&self) -> bool;
    fn window_focused(&self) -> bool;
    fn selected_terminal_id(&self) -> Option<String>;
    fn last_human_submit_at(&self, terminal_id: &str) -> Option<i64>;
    fn show_toast(&self, input: AgentToastShowInput);
    fn focus_terminal(&self, terminal_id: &str);
}

struct NativeAgentDoneToastHost<R: Runtime> {
    app: AppHandle<R>,
    workspace: WorkspaceOperations,
    terminals: TerminalBridge,
}

#[derive(Clone, Debug)]
struct ToastPending {
    kind: AgentToastKind,
    previous: PtyState,
    next: PtyState,
    working_span_ms: Option<i64>,
    due_at: i64,
    generation: u64,
}

#[derive(Clone, Debug)]
struct TurnEntry {
    state: PtyState,
    notified: bool,
    last_notify_at: Option<i64>,
    working_since: Option<i64>,
    done_toast_fired: bool,
    last_done_toast_at: Option<i64>,
    pending: Option<ToastPending>,
    ready_since: Option<i64>,
    consumed_submit_at: Option<i64>,
    next_generation: u64,
}

impl TurnEntry {
    fn new(state: PtyState) -> Self {
        Self {
            state,
            notified: false,
            last_notify_at: None,
            working_since: None,
            done_toast_fired: false,
            last_done_toast_at: None,
            pending: None,
            ready_since: None,
            consumed_submit_at: None,
            next_generation: 1,
        }
    }

    fn clear_pending(&mut self) {
        self.pending = None;
    }
}

struct AgentDoneToastNotifier<H: AgentDoneToastHost> {
    host: Arc<H>,
    timings: AgentToastTimings,
    turns: HashMap<String, TurnEntry>,
}

impl<H: AgentDoneToastHost> AgentDoneToastNotifier<H> {
    fn new(host: Arc<H>, timings: AgentToastTimings) -> Self {
        Self {
            host,
            timings,
            turns: HashMap::new(),
        }
    }

    fn on_state_change(&mut self, change: &PtyStateChangedPayload, now: i64) {
        let entry = self
            .turns
            .entry(change.terminal_id.clone())
            .or_insert_with(|| TurnEntry::new(change.state));
        entry.state = change.state;
        if !is_agent_working(Some(change.state)) && entry.ready_since.is_none() {
            entry.ready_since = Some(now);
        }
        if is_agent_working(Some(change.state)) {
            entry.clear_pending();
            if entry.working_since.is_none() {
                entry.working_since = Some(now);
            }
            entry.notified = false;
            return;
        }
        if !self.host.is_enabled() {
            return;
        }
        if entry
            .pending
            .as_ref()
            .is_some_and(|pending| pending.next != change.state)
        {
            entry.clear_pending();
        }
        // The current reducer arms only working→done, just like the original.
        if !is_agent_working(change.previous_state) || change.state != PtyState::Done {
            return;
        }
        if entry
            .pending
            .as_ref()
            .is_some_and(|pending| pending.next == change.state)
        {
            return;
        }
        let working_span_ms = entry.working_since.map(|since| now - since);
        entry.working_since = None;
        let previous = change.previous_state.expect("working previous was checked");
        let generation = entry.next_generation;
        entry.next_generation += 1;
        let kind = if is_attention_state(change.state) {
            AgentToastKind::Attention
        } else {
            AgentToastKind::Done
        };
        let settle_ms = if kind == AgentToastKind::Attention {
            self.timings.attention_settle_ms
        } else {
            self.timings.done_settle_ms
        };
        entry.pending = Some(ToastPending {
            kind,
            previous,
            next: change.state,
            working_span_ms,
            due_at: now + settle_ms,
            generation,
        });
    }

    fn settle(&mut self, terminal_id: &str, generation: u64, now: i64) {
        let pending = {
            let Some(entry) = self.turns.get_mut(terminal_id) else {
                return;
            };
            if entry.pending.as_ref().map(|pending| pending.generation) != Some(generation) {
                return;
            }
            let pending = entry.pending.take().expect("pending generation matched");
            if entry.state != pending.next {
                return;
            }
            pending
        };
        self.decide_and_toast(terminal_id, pending, now);
    }

    fn settle_due(&mut self, now: i64) {
        let mut due = self
            .turns
            .iter()
            .filter_map(|(terminal_id, entry)| {
                entry.pending.as_ref().and_then(|pending| {
                    (pending.due_at <= now)
                        .then(|| (pending.due_at, pending.generation, terminal_id.clone()))
                })
            })
            .collect::<Vec<_>>();
        due.sort();
        for (_, generation, terminal_id) in due {
            self.settle(&terminal_id, generation, now);
        }
    }

    fn next_deadline(&self) -> Option<i64> {
        self.turns
            .values()
            .filter_map(|entry| entry.pending.as_ref().map(|pending| pending.due_at))
            .min()
    }

    fn decide_and_toast(&mut self, terminal_id: &str, pending: ToastPending, now: i64) {
        if !self.host.is_enabled() {
            return;
        }
        let Some(entry) = self.turns.get_mut(terminal_id) else {
            return;
        };
        let turn_notified_before_claim = entry.notified;
        entry.notified = true;
        let submit_at = self.host.last_human_submit_at(terminal_id);
        let user_turn = submit_at.is_some_and(|submit| {
            entry.ready_since.is_some_and(|ready| submit > ready)
                && entry
                    .consumed_submit_at
                    .is_none_or(|consumed| submit > consumed)
        });
        // A settled done spends the current Enter whether it notifies or not.
        if let Some(submit) = submit_at {
            entry.consumed_submit_at = Some(submit);
        }
        let selected = self.host.selected_terminal_id();
        let info = self.host.terminal(terminal_id);
        let decision = decide_agent_toast(&AgentToastDecisionInput {
            is_enabled: true,
            window_focused: self.host.window_focused(),
            is_selected: selected.as_deref() == Some(terminal_id),
            owned_by_agent_api: info.as_ref().is_some_and(|info| info.owned_by_agent_api),
            turn_notified: turn_notified_before_claim,
            last_notify_at: entry.last_notify_at,
            last_done_toast_at: entry.last_done_toast_at,
            working_span_ms: pending.working_span_ms,
            done_toast_fired: entry.done_toast_fired,
            user_turn,
            previous: Some(pending.previous),
            next: pending.next,
            now,
            timings: self.timings,
        });
        if !decision.notify {
            return;
        }
        debug_assert_eq!(decision.kind, Some(pending.kind));
        let title = agent_toast_title(info.as_ref()).unwrap_or_else(|| "Coterm".to_owned());
        let body = if decision.kind == Some(AgentToastKind::Attention) {
            "需要你處理"
        } else {
            "完成了"
        };
        self.host.show_toast(AgentToastShowInput {
            terminal_id: terminal_id.to_owned(),
            title,
            body: body.to_owned(),
        });
        entry.last_notify_at = Some(now);
        if decision.kind == Some(AgentToastKind::Done) {
            entry.done_toast_fired = true;
            entry.last_done_toast_at = Some(now);
        }
    }

    fn reconcile_closed_terminals(&mut self) {
        let host = Arc::clone(&self.host);
        self.turns.retain(|terminal_id, entry| {
            let keep = host.terminal(terminal_id).is_some();
            if !keep {
                entry.clear_pending();
            }
            keep
        });
    }

    fn dispose(&mut self) {
        for entry in self.turns.values_mut() {
            entry.clear_pending();
        }
        self.turns.clear();
    }
}

pub(crate) struct AgentDoneToastService {
    stopped: Arc<AtomicBool>,
    worker: Mutex<Option<thread::JoinHandle<()>>>,
}

impl AgentDoneToastService {
    fn start<H: AgentDoneToastHost>(
        receiver: std::sync::mpsc::Receiver<PtyEvent>,
        host: Arc<H>,
    ) -> std::io::Result<Self> {
        Self::start_with_timings(receiver, host, AgentToastTimings::default())
    }

    fn start_with_timings<H: AgentDoneToastHost>(
        receiver: std::sync::mpsc::Receiver<PtyEvent>,
        host: Arc<H>,
        timings: AgentToastTimings,
    ) -> std::io::Result<Self> {
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = Arc::clone(&stopped);
        let worker = thread::Builder::new()
            .name("coterm-agent-done-toast".to_owned())
            .spawn(move || {
                let mut notifier = AgentDoneToastNotifier::new(host, timings);
                while !worker_stopped.load(Ordering::Acquire) {
                    let now = Utc::now().timestamp_millis();
                    let timeout = notifier
                        .next_deadline()
                        .map(|deadline| {
                            Duration::from_millis(deadline.saturating_sub(now).clamp(0, 250) as u64)
                        })
                        .unwrap_or(WORKER_POLL);
                    match receiver.recv_timeout(timeout) {
                        Ok(PtyEvent::StateChanged(change)) => {
                            notifier.on_state_change(&change, Utc::now().timestamp_millis());
                        }
                        Ok(PtyEvent::ListChanged { .. } | PtyEvent::Exit { .. }) => {
                            notifier.reconcile_closed_terminals();
                        }
                        Ok(_) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    notifier.settle_due(Utc::now().timestamp_millis());
                }
                notifier.dispose();
            })?;
        Ok(Self {
            stopped,
            worker: Mutex::new(Some(worker)),
        })
    }

    pub(crate) fn shutdown(&self) {
        if self.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        let worker = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(worker) = worker
            && worker.join().is_err()
        {
            tracing::warn!(
                target = "coterm::notify",
                "Agent-done notification worker terminated unexpectedly"
            );
        }
    }
}

impl<R: Runtime> AgentDoneToastHost for NativeAgentDoneToastHost<R> {
    fn terminal(&self, terminal_id: &str) -> Option<ToastTitleInfo> {
        self.terminals.terminal_info(terminal_id).map(Into::into)
    }

    fn is_enabled(&self) -> bool {
        self.workspace
            .get_settings()
            .ok()
            .and_then(|settings| settings.get("agentDoneToast").and_then(Value::as_bool))
            == Some(true)
    }

    fn window_focused(&self) -> bool {
        self.app
            .get_webview_window("main")
            .and_then(|window| window.is_focused().ok())
            == Some(true)
    }

    fn selected_terminal_id(&self) -> Option<String> {
        self.terminals.selected_terminal_id()
    }

    fn last_human_submit_at(&self, terminal_id: &str) -> Option<i64> {
        self.terminals
            .last_human_submit_at(terminal_id)
            .and_then(|timestamp| DateTime::parse_from_rfc3339(&timestamp).ok())
            .map(|timestamp| timestamp.timestamp_millis())
    }

    fn show_toast(&self, input: AgentToastShowInput) {
        if let Err(error) = self
            .app
            .notification()
            .builder()
            .title(input.title)
            .body(input.body)
            .silent()
            .extra("terminalId", input.terminal_id)
            .show()
        {
            tracing::warn!(
                target = "coterm::notify",
                %error,
                "Native agent-done notification could not be prepared"
            );
        }
    }

    fn focus_terminal(&self, terminal_id: &str) {
        let app = self.app.clone();
        if let Err(error) = app.clone().run_on_main_thread(move || {
            crate::desktop_window::focus_main_window(&app);
        }) {
            tracing::warn!(
                target = "coterm::notify",
                %error,
                "Agent-done toast could not reach the desktop main thread"
            );
        }
        if let Err(error) = self.terminals.select_tile(json!({
            "input": { "terminalId": terminal_id }
        })) {
            tracing::warn!(
                target = "coterm::notify",
                code = %error.error.code,
                "Agent-done toast could not select its terminal"
            );
        }
    }
}

/// Click data is fixed by the main process when the toast is created. Do not
/// accept renderer-supplied paths, commands or arbitrary notification actions.
fn notification_terminal_id(action: &ActionPerformed) -> Option<&str> {
    if action.action_id() != "tap" {
        return None;
    }
    action
        .notification()
        .and_then(|notification| notification.extra().get("terminalId"))
        .and_then(Value::as_str)
        .filter(|terminal_id| Uuid::parse_str(terminal_id).is_ok())
}

fn handle_notification_action(host: &dyn AgentDoneToastHost, action: &ActionPerformed) {
    if let Some(terminal_id) = notification_terminal_id(action) {
        host.focus_terminal(terminal_id);
    }
}

pub(crate) fn install<R: Runtime>(
    app: AppHandle<R>,
    workspace: &WorkspaceOperations,
    terminals: &TerminalBridge,
) -> Result<Arc<AgentDoneToastService>, String> {
    let host = Arc::new(NativeAgentDoneToastHost {
        app: app.clone(),
        workspace: workspace.clone(),
        terminals: terminals.clone(),
    });
    let action_host = Arc::clone(&host);
    app.notification()
        .on_action(move |action| handle_notification_action(action_host.as_ref(), action))
        .map_err(|error| error.to_string())?;
    AgentDoneToastService::start(terminals.subscribe_pty_events(), host)
        .map(Arc::new)
        .map_err(|error| error.to_string())
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use coterm_contracts::dto::PtyStateSource;
    use serde_json::json;

    use super::*;

    #[derive(Default)]
    struct FakeHost {
        terminals: Mutex<HashMap<String, ToastTitleInfo>>,
        enabled: AtomicBool,
        focused: AtomicBool,
        selected: Mutex<Option<String>>,
        submits: Mutex<HashMap<String, i64>>,
        toasts: Mutex<Vec<AgentToastShowInput>>,
        focus_calls: Mutex<Vec<String>>,
    }

    impl FakeHost {
        fn enabled() -> Self {
            Self {
                enabled: AtomicBool::new(true),
                ..Self::default()
            }
        }
    }

    impl AgentDoneToastHost for FakeHost {
        fn terminal(&self, terminal_id: &str) -> Option<ToastTitleInfo> {
            self.terminals.lock().unwrap().get(terminal_id).cloned()
        }

        fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::Relaxed)
        }

        fn window_focused(&self) -> bool {
            self.focused.load(Ordering::Relaxed)
        }

        fn selected_terminal_id(&self) -> Option<String> {
            self.selected.lock().unwrap().clone()
        }

        fn last_human_submit_at(&self, terminal_id: &str) -> Option<i64> {
            self.submits.lock().unwrap().get(terminal_id).copied()
        }

        fn show_toast(&self, input: AgentToastShowInput) {
            self.toasts.lock().unwrap().push(input);
        }

        fn focus_terminal(&self, terminal_id: &str) {
            self.focus_calls
                .lock()
                .unwrap()
                .push(terminal_id.to_owned());
        }
    }

    fn title_info(terminal_id: &str) -> ToastTitleInfo {
        let _ = terminal_id;
        ToastTitleInfo {
            is_agent: true,
            profile: ShellProfile::Bash,
            cwd: "/workspace/login".to_owned(),
            title: "Bash".to_owned(),
            agent_summary_title: None,
            owned_by_agent_api: false,
            agent_handle: None,
        }
    }

    fn harness() -> (Arc<FakeHost>, AgentDoneToastNotifier<FakeHost>) {
        let host = Arc::new(FakeHost::enabled());
        let mut terminals = HashMap::new();
        terminals.insert("t1".to_owned(), title_info("t1"));
        *host.terminals.lock().unwrap() = terminals;
        host.submits.lock().unwrap().insert("t1".to_owned(), 50);
        let timings = AgentToastTimings::default();
        let notifier = AgentDoneToastNotifier::new(Arc::clone(&host), timings);
        (host, notifier)
    }

    fn change(
        terminal_id: &str,
        previous: Option<PtyState>,
        state: PtyState,
    ) -> PtyStateChangedPayload {
        PtyStateChangedPayload {
            terminal_id: terminal_id.to_owned(),
            project_id: "p1".to_owned(),
            state,
            previous_state: previous,
            source: PtyStateSource::Process,
        }
    }

    fn emit(
        notifier: &mut AgentDoneToastNotifier<FakeHost>,
        previous: Option<PtyState>,
        state: PtyState,
        now: i64,
    ) {
        notifier.on_state_change(&change("t1", previous, state), now);
    }

    fn base_decision() -> AgentToastDecisionInput {
        AgentToastDecisionInput {
            is_enabled: true,
            window_focused: false,
            is_selected: false,
            owned_by_agent_api: false,
            turn_notified: false,
            last_notify_at: None,
            last_done_toast_at: None,
            working_span_ms: Some(30_000),
            done_toast_fired: false,
            user_turn: true,
            previous: Some(PtyState::Running),
            next: PtyState::Done,
            now: 100_000,
            timings: AgentToastTimings::default(),
        }
    }

    #[test]
    fn notifications_candidate_and_attention_contract_match_original() {
        for previous in [PtyState::Starting, PtyState::Running] {
            for next in [
                PtyState::Done,
                PtyState::WaitingInput,
                PtyState::ApprovalRequired,
                PtyState::Blocked,
                PtyState::Error,
            ] {
                assert!(is_toast_candidate(Some(previous), next));
            }
        }
        for previous in [
            None,
            Some(PtyState::Done),
            Some(PtyState::WaitingInput),
            Some(PtyState::ApprovalRequired),
        ] {
            assert!(!is_toast_candidate(previous, PtyState::Done));
        }
        let mut input = base_decision();
        input.next = PtyState::WaitingInput;
        assert_eq!(
            decide_agent_toast(&input),
            AgentToastDecision::skip(AgentToastSkipReason::NotFromWorking)
        );
    }

    #[test]
    fn notifications_decision_gates_keep_original_precedence() {
        let cases = [
            (AgentToastSkipReason::Disabled, 0),
            (AgentToastSkipReason::AgentOwned, 1),
            (AgentToastSkipReason::NotFromWorking, 2),
            (AgentToastSkipReason::NoUserTurn, 3),
            (AgentToastSkipReason::ShortWorking, 4),
            (AgentToastSkipReason::AlreadyNotified, 5),
            (AgentToastSkipReason::Cooldown, 6),
            (AgentToastSkipReason::DoneGap, 7),
            (AgentToastSkipReason::FocusedSelected, 8),
        ];
        for (expected, enabled_gates) in cases {
            let mut input = base_decision();
            input.is_enabled = false;
            input.owned_by_agent_api = true;
            input.previous = None;
            input.user_turn = false;
            input.done_toast_fired = true;
            input.working_span_ms = None;
            input.turn_notified = true;
            input.last_notify_at = Some(99_999);
            input.last_done_toast_at = Some(99_999);
            input.window_focused = true;
            input.is_selected = true;
            match enabled_gates {
                0 => {}
                1 => input.is_enabled = true,
                2 => {
                    input.is_enabled = true;
                    input.owned_by_agent_api = false;
                }
                3 => {
                    input.is_enabled = true;
                    input.owned_by_agent_api = false;
                    input.previous = Some(PtyState::Running);
                }
                4 => {
                    input.is_enabled = true;
                    input.owned_by_agent_api = false;
                    input.previous = Some(PtyState::Running);
                    input.user_turn = true;
                }
                5 => {
                    input.is_enabled = true;
                    input.owned_by_agent_api = false;
                    input.previous = Some(PtyState::Running);
                    input.user_turn = true;
                    input.working_span_ms = Some(30_000);
                }
                6 => {
                    input.is_enabled = true;
                    input.owned_by_agent_api = false;
                    input.previous = Some(PtyState::Running);
                    input.user_turn = true;
                    input.working_span_ms = Some(30_000);
                    input.turn_notified = false;
                }
                7 => {
                    input.is_enabled = true;
                    input.owned_by_agent_api = false;
                    input.previous = Some(PtyState::Running);
                    input.user_turn = true;
                    input.working_span_ms = Some(30_000);
                    input.turn_notified = false;
                    input.last_notify_at = None;
                }
                8 => {
                    input.is_enabled = true;
                    input.owned_by_agent_api = false;
                    input.previous = Some(PtyState::Running);
                    input.user_turn = true;
                    input.working_span_ms = Some(30_000);
                    input.turn_notified = false;
                    input.last_notify_at = None;
                    input.last_done_toast_at = None;
                }
                _ => unreachable!(),
            }
            assert_eq!(decide_agent_toast(&input).reason, expected);
        }
        assert!(decide_agent_toast(&base_decision()).notify);
    }

    #[test]
    fn notifications_done_span_cooldown_and_gap_boundaries_match() {
        let mut input = base_decision();
        input.working_span_ms = None;
        assert!(decide_agent_toast(&input).notify, "fresh pane may toast");
        input.done_toast_fired = true;
        assert_eq!(
            decide_agent_toast(&input).reason,
            AgentToastSkipReason::ShortWorking
        );
        input.working_span_ms = Some(MIN_WORKING_SPAN_MS);
        assert!(decide_agent_toast(&input).notify);
        input.last_notify_at = Some(91_000);
        assert_eq!(
            decide_agent_toast(&input).reason,
            AgentToastSkipReason::Cooldown
        );
        input.last_notify_at = Some(90_000);
        assert!(decide_agent_toast(&input).notify);
        input.last_done_toast_at = Some(40_001);
        assert_eq!(
            decide_agent_toast(&input).reason,
            AgentToastSkipReason::DoneGap
        );
        input.last_done_toast_at = Some(40_000);
        assert!(decide_agent_toast(&input).notify);
    }

    #[test]
    fn notifications_title_filters_placeholders_paths_and_adds_handle() {
        let mut info = title_info("t1");
        info.title = "修好登入流程".to_owned();
        info.agent_handle = Some("claude-t1".to_owned());
        assert_eq!(
            agent_toast_title(Some(&info)).as_deref(),
            Some("修好登入流程 · claude-t1")
        );
        info.agent_summary_title = Some("✳ 修正複製文字".to_owned());
        assert_eq!(
            agent_toast_title(Some(&info)).as_deref(),
            Some("修正複製文字 · claude-t1")
        );
        for placeholder in [
            "Bash",
            "login",
            "claude",
            "✳ Claude Code",
            "/bin/bash",
            "C:\\Program Files\\PowerShell\\7\\pwsh.exe",
            "● main",
        ] {
            info.agent_summary_title = None;
            info.title = placeholder.to_owned();
            info.agent_handle = None;
            assert_eq!(agent_toast_title(Some(&info)).as_deref(), Some("login"));
        }
        info.is_agent = false;
        info.title = " Arbitrary user text ".to_owned();
        assert_eq!(agent_toast_title(Some(&info)).as_deref(), Some("login"));
        info.cwd = "/".to_owned();
        assert_eq!(agent_toast_title(Some(&info)), None);
        assert_eq!(agent_toast_title(None), None);
    }

    #[test]
    fn notifications_reducer_waits_for_stable_done_and_delivers_metadata_only() {
        let (host, mut notifier) = harness();
        emit(&mut notifier, None, PtyState::Done, 0);
        emit(&mut notifier, Some(PtyState::Done), PtyState::Running, 100);
        emit(&mut notifier, Some(PtyState::Running), PtyState::Done, 200);
        assert!(host.toasts.lock().unwrap().is_empty());
        notifier.settle_due(12_199);
        assert!(host.toasts.lock().unwrap().is_empty());
        notifier.settle_due(12_200);
        assert_eq!(
            &*host.toasts.lock().unwrap(),
            &[AgentToastShowInput {
                terminal_id: "t1".to_owned(),
                title: "login".to_owned(),
                body: "完成了".to_owned(),
            }]
        );
        // Same-state bursts do not re-arm or toast a second time.
        emit(&mut notifier, Some(PtyState::Done), PtyState::Done, 13_000);
        notifier.settle_due(30_000);
        assert_eq!(host.toasts.lock().unwrap().len(), 1);
    }

    #[test]
    fn notifications_reducer_flip_back_agent_owned_and_close_cancel() {
        let (host, mut notifier) = harness();
        emit(&mut notifier, None, PtyState::Done, 0);
        emit(&mut notifier, Some(PtyState::Done), PtyState::Running, 100);
        emit(&mut notifier, Some(PtyState::Running), PtyState::Done, 200);
        emit(&mut notifier, Some(PtyState::Done), PtyState::Running, 300);
        notifier.settle_due(20_000);
        assert!(host.toasts.lock().unwrap().is_empty());

        host.terminals
            .lock()
            .unwrap()
            .get_mut("t1")
            .unwrap()
            .owned_by_agent_api = true;
        emit(
            &mut notifier,
            Some(PtyState::Running),
            PtyState::Done,
            30_000,
        );
        notifier.settle_due(42_000);
        assert!(host.toasts.lock().unwrap().is_empty());

        host.terminals
            .lock()
            .unwrap()
            .get_mut("t1")
            .unwrap()
            .owned_by_agent_api = false;
        emit(
            &mut notifier,
            Some(PtyState::Done),
            PtyState::Running,
            50_000,
        );
        emit(
            &mut notifier,
            Some(PtyState::Running),
            PtyState::Done,
            50_100,
        );
        host.terminals.lock().unwrap().clear();
        notifier.reconcile_closed_terminals();
        assert!(notifier.turns.is_empty());
        notifier.settle_due(100_000);
        assert!(host.toasts.lock().unwrap().is_empty());
    }

    #[test]
    fn notifications_reducer_requires_idle_user_enter_and_spends_it_once() {
        let (host, mut notifier) = harness();
        host.submits.lock().unwrap().insert("t1".to_owned(), 0);
        emit(&mut notifier, None, PtyState::Done, 100);
        emit(&mut notifier, Some(PtyState::Done), PtyState::Running, 200);
        emit(&mut notifier, Some(PtyState::Running), PtyState::Done, 300);
        notifier.settle_due(12_300);
        assert!(
            host.toasts.lock().unwrap().is_empty(),
            "launch/restored Enter before ready never toasts"
        );

        host.submits.lock().unwrap().insert("t1".to_owned(), 20_000);
        emit(
            &mut notifier,
            Some(PtyState::Done),
            PtyState::Running,
            20_100,
        );
        emit(
            &mut notifier,
            Some(PtyState::Running),
            PtyState::Done,
            20_200,
        );
        notifier.settle_due(32_200);
        assert_eq!(host.toasts.lock().unwrap().len(), 1);
        host.submits.lock().unwrap().remove("t1");
        emit(
            &mut notifier,
            Some(PtyState::Done),
            PtyState::Running,
            90_000,
        );
        emit(
            &mut notifier,
            Some(PtyState::Running),
            PtyState::Done,
            90_100,
        );
        notifier.settle_due(102_100);
        assert_eq!(
            host.toasts.lock().unwrap().len(),
            1,
            "background work without a fresh Enter stays silent"
        );
    }

    #[test]
    fn notifications_reducer_enforces_spam_gap_focus_and_disable() {
        let (host, mut notifier) = harness();
        emit(&mut notifier, None, PtyState::Done, 0);
        emit(&mut notifier, Some(PtyState::Done), PtyState::Running, 100);
        emit(&mut notifier, Some(PtyState::Running), PtyState::Done, 200);
        notifier.settle_due(12_200);
        assert_eq!(host.toasts.lock().unwrap().len(), 1);

        for (start, submit) in [(60_000, 59_950), (120_000, 119_950)] {
            host.submits.lock().unwrap().insert("t1".to_owned(), submit);
            emit(
                &mut notifier,
                Some(PtyState::Done),
                PtyState::Running,
                start,
            );
            emit(
                &mut notifier,
                Some(PtyState::Running),
                PtyState::Done,
                start + 3_000,
            );
            notifier.settle_due(start + 15_000);
        }
        assert_eq!(host.toasts.lock().unwrap().len(), 1);

        host.submits
            .lock()
            .unwrap()
            .insert("t1".to_owned(), 180_000);
        emit(
            &mut notifier,
            Some(PtyState::Done),
            PtyState::Running,
            180_100,
        );
        emit(
            &mut notifier,
            Some(PtyState::Running),
            PtyState::Done,
            200_100,
        );
        notifier.settle_due(212_100);
        assert_eq!(host.toasts.lock().unwrap().len(), 2);

        host.focused.store(true, Ordering::Relaxed);
        *host.selected.lock().unwrap() = Some("t1".to_owned());
        host.submits
            .lock()
            .unwrap()
            .insert("t1".to_owned(), 280_000);
        emit(
            &mut notifier,
            Some(PtyState::Done),
            PtyState::Running,
            280_100,
        );
        emit(
            &mut notifier,
            Some(PtyState::Running),
            PtyState::Done,
            300_100,
        );
        notifier.settle_due(312_100);
        assert_eq!(host.toasts.lock().unwrap().len(), 2);

        host.focused.store(false, Ordering::Relaxed);
        host.selected.lock().unwrap().take();
        host.enabled.store(false, Ordering::Relaxed);
        host.submits
            .lock()
            .unwrap()
            .insert("t1".to_owned(), 380_000);
        emit(
            &mut notifier,
            Some(PtyState::Done),
            PtyState::Running,
            380_100,
        );
        emit(
            &mut notifier,
            Some(PtyState::Running),
            PtyState::Done,
            400_100,
        );
        assert!(notifier.turns["t1"].pending.is_none());
        notifier.settle_due(500_000);
        assert_eq!(host.toasts.lock().unwrap().len(), 2);
    }

    #[test]
    fn notifications_dispose_clears_every_pending_settle() {
        let (host, mut notifier) = harness();
        emit(&mut notifier, None, PtyState::Done, 0);
        emit(&mut notifier, Some(PtyState::Done), PtyState::Running, 100);
        emit(&mut notifier, Some(PtyState::Running), PtyState::Done, 200);
        notifier.dispose();
        assert!(notifier.turns.is_empty());
        notifier.settle_due(100_000);
        assert!(host.toasts.lock().unwrap().is_empty());
    }

    #[test]
    fn notifications_service_consumes_pty_events_and_shutdown_joins_worker() {
        let host = Arc::new(FakeHost::enabled());
        host.terminals
            .lock()
            .unwrap()
            .insert("t1".to_owned(), title_info("t1"));
        host.submits
            .lock()
            .unwrap()
            .insert("t1".to_owned(), Utc::now().timestamp_millis() + 1_000);
        let (sender, receiver) = std::sync::mpsc::channel();
        let timings = AgentToastTimings {
            done_settle_ms: 0,
            ..AgentToastTimings::default()
        };
        let service =
            AgentDoneToastService::start_with_timings(receiver, Arc::clone(&host), timings)
                .unwrap();
        for (previous, state) in [
            (None, PtyState::Done),
            (Some(PtyState::Done), PtyState::Running),
            (Some(PtyState::Running), PtyState::Done),
        ] {
            sender
                .send(PtyEvent::StateChanged(change("t1", previous, state)))
                .unwrap();
        }
        for _ in 0..100 {
            if !host.toasts.lock().unwrap().is_empty() {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        service.shutdown();
        assert_eq!(host.toasts.lock().unwrap().len(), 1);
        assert_eq!(host.toasts.lock().unwrap()[0].body, "完成了");
        assert!(service.stopped.load(Ordering::Acquire));
        assert!(service.worker.lock().unwrap().is_none());
        assert!(
            sender
                .send(PtyEvent::StateChanged(change(
                    "t1",
                    Some(PtyState::Done),
                    PtyState::Running,
                )))
                .is_err(),
            "joining the service must close its receiver instead of leaking a timer worker"
        );
    }

    fn action(action_id: &str, terminal_id: Value) -> ActionPerformed {
        serde_json::from_value(json!({
            "actionId": action_id,
            "inputValue": null,
            "notification": {
                "id": 1,
                "extra": { "terminalId": terminal_id },
            }
        }))
        .unwrap()
    }

    #[test]
    fn notifications_native_click_delegates_only_main_owned_tap_identity() {
        let host = FakeHost::default();
        let terminal_id = Uuid::new_v4().to_string();
        handle_notification_action(&host, &action("tap", json!(terminal_id)));
        assert_eq!(&*host.focus_calls.lock().unwrap(), &[terminal_id]);

        for ignored in [
            action("dismiss", json!(Uuid::new_v4().to_string())),
            action("open", json!(Uuid::new_v4().to_string())),
            action("tap", Value::Null),
            action("tap", json!("not-a-terminal-uuid")),
        ] {
            handle_notification_action(&host, &ignored);
        }
        assert_eq!(host.focus_calls.lock().unwrap().len(), 1);
    }
}
