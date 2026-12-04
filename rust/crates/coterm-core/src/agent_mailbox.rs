//! Cross-pane agent mail with per-pane capabilities and conservative delivery.
//!
//! Message text is only passed to the selected PTY. Audit records contain
//! handles and lengths, never the payload or bearer token.

use std::{
    collections::HashMap,
    path::Path,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use coterm_contracts::dto::PtyState;
use rand::RngCore;
use regex::Regex;
use serde::Serialize;
use serde_json::{Map, Value, json};
use subtle::ConstantTimeEq;

use crate::{
    GlobalLogger, LogCategory, LogSink, SessionWaitCoordinator, SessionWaitHandle, WaitOptions,
};

pub const MAIL_MESSAGE_MAX_CHARS: usize = 500;
pub const MAIL_TTL_MS: i64 = 30 * 60_000;
pub const MAIL_RATE_LIMIT_PER_MINUTE: usize = 10;
pub const MAIL_PAIR_PAUSE_THRESHOLD: usize = 20;
pub const MAIL_PAIR_WINDOW_MS: i64 = 10 * 60_000;
pub const MAIL_WAIT_DEFAULT_TIMEOUT_SECONDS: u64 = 120;
const MAX_NOTICES_PER_PANE: usize = 10;

type Clock = Arc<dyn Fn() -> i64 + Send + Sync>;
type PairPausedCallback = Arc<dyn Fn(&str, &str) + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxTerminalContext {
    pub agent_profile: Option<String>,
    pub cwd: String,
    pub project_id: String,
}

pub trait MailboxBindings: Send + Sync + 'static {
    fn get_state(&self, terminal_id: &str) -> Option<PtyState>;
    fn get_context(&self, terminal_id: &str) -> Option<MailboxTerminalContext>;
    /// Human-readable source machine for a paired remote pane. Local panes and
    /// ordinary ssh panes return `None`; only Coterm's remote provider sets it.
    fn remote_machine_name(&self, _terminal_id: &str) -> Option<String> {
        None
    }
    fn get_screen_rule_id(&self, _terminal_id: &str) -> Option<String> {
        None
    }
    fn screen_text(&self, _terminal_id: &str) -> Option<String> {
        None
    }
    /// Mark an existing pane as an agent and store its user-visible handle.
    fn assign_agent(
        &self,
        _terminal_id: &str,
        _agent_profile: &str,
        _handle: &str,
    ) -> Result<(), String> {
        Err("handle assignment unavailable".to_owned())
    }
    /// Write one complete delivery line, including the trailing carriage return.
    fn deliver(&self, terminal_id: &str, data: &str) -> bool;
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailboxWhoRow {
    pub handle: String,
    pub profile: String,
    /// The HTTP adapter maps `None` to the original `"unknown"` state.
    #[serde(skip)]
    pub state: Option<PtyState>,
    pub cwd: String,
    pub remote_machine: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxWho {
    pub rows: Vec<MailboxWhoRow>,
    pub self_handle: Option<String>,
    pub notices: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxName {
    pub terminal_id: String,
    pub handle: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxScreen {
    pub terminal_id: String,
    pub handle: String,
    pub screen_text: String,
    pub remote_machine: Option<String>,
}

#[derive(Debug)]
pub struct MailboxWait {
    pub terminal_id: String,
    pub handle: String,
    pub wait: SessionWaitHandle,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxControlError {
    code: &'static str,
}

impl MailboxControlError {
    fn new(code: &'static str) -> Self {
        Self { code }
    }

    pub const fn code(&self) -> &'static str {
        self.code
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MailSendOutcome {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub to: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

impl MailSendOutcome {
    fn success(status: &str, to: String) -> Self {
        Self {
            ok: true,
            status: Some(status.to_owned()),
            to: Some(to),
            ..Self::default()
        }
    }

    fn failure(code: &str) -> Self {
        Self {
            ok: false,
            code: Some(code.to_owned()),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MailboxSpawnIdentity {
    pub env: HashMap<String, String>,
    pub handle: Option<String>,
}

#[derive(Clone)]
struct PaneRecord {
    token: String,
    handle: Option<String>,
    family: Option<String>,
}

#[derive(Clone)]
struct QueuedMessage {
    from_terminal_id: String,
    from_handle: String,
    text: String,
    enqueued_at: i64,
}

#[derive(Default)]
struct MailboxState {
    // Maps retain terminal identity separately from insertion-ordered handles.
    panes: HashMap<String, PaneRecord>,
    pane_order: Vec<String>,
    tokens: HashMap<String, String>,
    handles: HashMap<String, String>,
    next_numbers: HashMap<String, usize>,
    queues: HashMap<String, Vec<QueuedMessage>>,
    notices: HashMap<String, Vec<String>>,
    sent_at: HashMap<String, Vec<i64>>,
    pair_sent_at: HashMap<String, Vec<i64>>,
    paused_pairs: std::collections::HashSet<String>,
}

pub struct AgentMailbox {
    bindings: Mutex<Option<Arc<dyn MailboxBindings>>>,
    additional_bindings: Mutex<Vec<Arc<dyn MailboxBindings>>>,
    session_wait: Mutex<Option<Arc<SessionWaitCoordinator>>>,
    base_url: Mutex<Option<String>>,
    now: Clock,
    on_pair_paused: Option<PairPausedCallback>,
    state: Mutex<MailboxState>,
}

impl Default for AgentMailbox {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentMailbox {
    pub fn new() -> Self {
        Self::with_clock(Arc::new(now_ms), None)
    }

    pub fn with_pair_paused_callback<F>(on_pair_paused: F) -> Self
    where
        F: Fn(&str, &str) + Send + Sync + 'static,
    {
        Self::with_clock(Arc::new(now_ms), Some(Arc::new(on_pair_paused)))
    }

    pub fn with_clock(now: Clock, on_pair_paused: Option<PairPausedCallback>) -> Self {
        Self {
            bindings: Mutex::new(None),
            additional_bindings: Mutex::new(Vec::new()),
            session_wait: Mutex::new(None),
            base_url: Mutex::new(None),
            now,
            on_pair_paused,
            state: Mutex::new(MailboxState::default()),
        }
    }

    pub fn bind(&self, bindings: Arc<dyn MailboxBindings>) {
        *self.bindings.lock().expect("agent mail bindings") = Some(bindings);
    }

    /// Add a non-overlapping terminal provider, such as paired remote panes.
    /// Providers are tried before the local fallback only when they own the id.
    pub fn add_bindings(&self, bindings: Arc<dyn MailboxBindings>) {
        self.additional_bindings
            .lock()
            .expect("additional agent mail bindings")
            .push(bindings);
    }

    pub fn set_session_wait(&self, coordinator: Arc<SessionWaitCoordinator>) {
        *self
            .session_wait
            .lock()
            .expect("agent mail wait coordinator") = Some(coordinator);
    }

    pub fn set_base_url(&self, base_url: &str) {
        *self.base_url.lock().expect("agent mail base URL") =
            Some(base_url.trim_end_matches('/').to_owned());
    }

    /// Allocate identity before spawning the PTY so paste-launched agents inherit it.
    pub fn on_spawn(&self, terminal_id: &str, agent_profile: Option<&str>) -> MailboxSpawnIdentity {
        let mut random = [0_u8; 24];
        rand::rngs::OsRng.fill_bytes(&mut random);
        let token = random
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect::<String>();
        let mut state = self.state.lock().expect("agent mailbox");
        // Replacing an explicitly reused id must not leave the previous token live.
        if let Some(previous) = state.panes.remove(terminal_id) {
            state.tokens.remove(&previous.token);
            if let Some(handle) = previous.handle {
                state.handles.remove(&handle);
            }
        } else {
            state.pane_order.push(terminal_id.to_owned());
        }
        let family = agent_profile.map(|profile| profile_prefix(Some(profile)));
        let handle = family
            .as_deref()
            .map(|prefix| allocate_handle(&mut state, terminal_id, prefix));
        state.panes.insert(
            terminal_id.to_owned(),
            PaneRecord {
                token: token.clone(),
                handle: handle.clone(),
                family,
            },
        );
        state.tokens.insert(token.clone(), terminal_id.to_owned());
        drop(state);

        let mut env = HashMap::from_iter([
            ("COTERM_TERMINAL_ID".to_owned(), terminal_id.to_owned()),
            ("COTERM_MAIL_TOKEN".to_owned(), token),
        ]);
        if let Some(base_url) = self
            .base_url
            .lock()
            .expect("agent mail base URL")
            .as_deref()
        {
            env.insert(
                "COTERM_MAIL_URL".to_owned(),
                format!("{base_url}/api/v1/mail"),
            );
        }
        if let Some(handle) = &handle {
            env.insert("COTERM_AGENT_HANDLE".to_owned(), handle.clone());
        }
        MailboxSpawnIdentity { env, handle }
    }

    pub fn on_marked_agent(&self, terminal_id: &str, agent_profile: &str) -> Option<String> {
        let mut state = self.state.lock().expect("agent mailbox");
        let pane = state.panes.get(terminal_id)?;
        if pane.handle.is_some() {
            return pane.handle.clone();
        }
        let family = profile_prefix(Some(agent_profile));
        let handle = allocate_handle(&mut state, terminal_id, &family);
        let pane = state.panes.get_mut(terminal_id).expect("inserted pane");
        pane.family = Some(family);
        pane.handle = Some(handle.clone());
        Some(handle)
    }

    pub fn assign_handle(
        &self,
        requester_terminal_id: &str,
        target: &str,
        raw_handle: &str,
    ) -> Result<MailboxName, MailboxControlError> {
        let handle = raw_handle.trim().trim_start_matches('@').to_lowercase();
        if !valid_custom_handle(&handle) {
            return Err(MailboxControlError::new("invalid_handle"));
        }
        let mut state = self.state.lock().expect("agent mailbox");
        let target_id = resolve_pane_target(&state, requester_terminal_id, target)
            .ok_or_else(|| MailboxControlError::new("unknown_target"))?;
        if state
            .handles
            .get(&handle)
            .is_some_and(|owner| owner != &target_id)
        {
            return Err(MailboxControlError::new("handle_in_use"));
        }
        let bindings = self
            .bindings_for(&target_id)
            .ok_or_else(|| MailboxControlError::new("assignment_unavailable"))?;
        let profile = bindings
            .get_context(&target_id)
            .and_then(|context| context.agent_profile)
            .unwrap_or_else(|| "manual-agent".to_owned());
        bindings
            .assign_agent(&target_id, &profile, &handle)
            .map_err(|_| MailboxControlError::new("assignment_unavailable"))?;
        let previous_handle = state
            .panes
            .get(&target_id)
            .and_then(|pane| pane.handle.clone());
        if previous_handle.as_deref() != Some(handle.as_str())
            && let Some(previous_handle) = previous_handle
        {
            state.handles.remove(&previous_handle);
        }
        state.handles.insert(handle.clone(), target_id.clone());
        let pane = state
            .panes
            .get_mut(&target_id)
            .ok_or_else(|| MailboxControlError::new("unknown_target"))?;
        pane.handle = Some(handle.clone());
        pane.family = Some(profile_prefix(Some(&profile)));
        Ok(MailboxName {
            terminal_id: target_id,
            handle,
        })
    }

    pub fn remote_machine_name(&self, terminal_id: &str) -> Option<String> {
        self.bindings_for(terminal_id)
            .and_then(|bindings| bindings.remote_machine_name(terminal_id))
    }

    pub fn read_screen(&self, target: &str) -> Result<MailboxScreen, MailboxControlError> {
        let state = self.state.lock().expect("agent mailbox");
        let target_id = resolve_pane_target(&state, "", target)
            .ok_or_else(|| MailboxControlError::new("unknown_target"))?;
        let handle = state
            .panes
            .get(&target_id)
            .and_then(|pane| pane.handle.clone())
            .ok_or_else(|| MailboxControlError::new("unknown_target"))?;
        drop(state);
        let screen_text = self
            .bindings_for(&target_id)
            .and_then(|bindings| bindings.screen_text(&target_id))
            .ok_or_else(|| MailboxControlError::new("screen_unavailable"))?;
        let remote_machine = self.remote_machine_name(&target_id);
        Ok(MailboxScreen {
            terminal_id: target_id,
            handle,
            screen_text,
            remote_machine,
        })
    }

    pub fn start_wait(
        &self,
        target: &str,
        timeout_seconds: u64,
    ) -> Result<MailboxWait, MailboxControlError> {
        let state = self.state.lock().expect("agent mailbox");
        let target_id = resolve_pane_target(&state, "", target)
            .ok_or_else(|| MailboxControlError::new("unknown_target"))?;
        let handle = state
            .panes
            .get(&target_id)
            .and_then(|pane| pane.handle.clone())
            .ok_or_else(|| MailboxControlError::new("unknown_target"))?;
        drop(state);
        let coordinator = self
            .session_wait
            .lock()
            .expect("agent mail wait coordinator")
            .clone()
            .ok_or_else(|| MailboxControlError::new("wait_unavailable"))?;
        let wait = coordinator
            .start_wait(WaitOptions {
                terminal_id: target_id.clone(),
                target_state: Some(PtyState::Done),
                timeout: Duration::from_secs(timeout_seconds),
                await_new_turn: true,
                ..WaitOptions::new(target_id.clone())
            })
            .map_err(|_| MailboxControlError::new("wait_unavailable"))?;
        Ok(MailboxWait {
            terminal_id: target_id,
            handle,
            wait,
        })
    }

    pub fn authenticate(&self, token: &str) -> Option<String> {
        if token.is_empty() {
            return None;
        }
        let state = self.state.lock().expect("agent mailbox");
        state.tokens.iter().find_map(|(stored, terminal_id)| {
            (stored.as_bytes().ct_eq(token.as_bytes()).unwrap_u8() == 1)
                .then(|| terminal_id.clone())
        })
    }

    pub fn send(
        &self,
        sender_terminal_id: &str,
        target_handle: &str,
        raw_text: &str,
    ) -> MailSendOutcome {
        let mut state = self.state.lock().expect("agent mailbox");
        if !state.panes.contains_key(sender_terminal_id) {
            return MailSendOutcome::failure("unknown_target");
        }
        let text = sanitize_mail_text(raw_text);
        if text.is_empty() {
            return MailSendOutcome::failure("empty_message");
        }
        let normalized = target_handle.trim();
        let normalized = normalized.strip_prefix('@').unwrap_or(normalized);
        let handle = normalized.trim().to_lowercase();
        let Some(target_id) = state.handles.get(&handle).cloned() else {
            return MailSendOutcome::failure("unknown_target");
        };
        if !state.panes.contains_key(&target_id) {
            return MailSendOutcome::failure("unknown_target");
        }
        if target_id == sender_terminal_id {
            return MailSendOutcome::failure("self_send");
        }
        let now = (self.now)();
        if !take_rate(&mut state, sender_terminal_id, now) {
            return MailSendOutcome::failure("rate_limited");
        }
        if pair_is_paused(&mut state, sender_terminal_id, &target_id, now) {
            audit(
                "agentMail.paused",
                "Agent mail rejected: pane pair paused by loop guard.",
                json!({"from": display_handle(&state, sender_terminal_id), "to": handle}),
            );
            return MailSendOutcome::failure("pair_paused");
        }
        let pause_callback = record_pair_message(&mut state, sender_terminal_id, &target_id, now)
            .then(|| {
                (
                    sender_terminal_id.to_owned(),
                    target_id.clone(),
                    display_handle(&state, sender_terminal_id),
                    handle.clone(),
                )
            });

        if !state
            .panes
            .get(sender_terminal_id)
            .and_then(|pane| pane.handle.as_ref())
            .is_some()
        {
            let from_handle = allocate_handle(&mut state, sender_terminal_id, "pane");
            let sender = state
                .panes
                .get_mut(sender_terminal_id)
                .expect("sender exists");
            sender.handle = Some(from_handle);
            sender.family = Some("pane".to_owned());
        }
        let from_handle = state
            .panes
            .get(sender_terminal_id)
            .and_then(|pane| pane.handle.clone())
            .expect("sender handle allocated");
        let deliver_now = self.is_deliverable_now(&target_id);
        if !deliver_now {
            state
                .queues
                .entry(target_id.clone())
                .or_default()
                .push(QueuedMessage {
                    from_terminal_id: sender_terminal_id.to_owned(),
                    from_handle: from_handle.clone(),
                    text: text.clone(),
                    enqueued_at: now,
                });
        }
        drop(state);
        if let Some((a, b, from, to)) = pause_callback {
            if let Some(callback) = &self.on_pair_paused {
                callback(&a, &b);
            }
            audit(
                "agentMail.pairPaused",
                "Agent mail pane pair paused by loop guard.",
                json!({
                    "a": from,
                    "b": to,
                    "count": MAIL_PAIR_PAUSE_THRESHOLD + 1,
                }),
            );
        }

        if deliver_now {
            self.write_line(&target_id, sender_terminal_id, &from_handle, &text);
            audit(
                "agentMail.delivered",
                "Agent mail delivered.",
                json!({"from":from_handle,"to":handle,"length":text.encode_utf16().count()}),
            );
            MailSendOutcome::success("delivered", handle)
        } else {
            audit(
                "agentMail.queued",
                "Agent mail queued: target is awaiting approval, has a menu open, or is starting/blocked/errored.",
                json!({"from":from_handle,"to":handle,"length":text.encode_utf16().count()}),
            );
            MailSendOutcome::success("queued", handle)
        }
    }

    pub fn who(&self, requester_terminal_id: &str) -> MailboxWho {
        let (panes, self_handle, notices) = {
            let mut state = self.state.lock().expect("agent mailbox");
            let panes = state
                .pane_order
                .iter()
                .filter_map(|terminal_id| {
                    let pane = state.panes.get(terminal_id)?;
                    pane.handle
                        .as_ref()
                        .map(|handle| (terminal_id.clone(), handle.clone(), pane.family.clone()))
                })
                .collect::<Vec<_>>();
            let self_handle = state
                .panes
                .get(requester_terminal_id)
                .and_then(|pane| pane.handle.clone());
            let notices = state
                .notices
                .remove(requester_terminal_id)
                .unwrap_or_default();
            (panes, self_handle, notices)
        };
        let mut rows = panes
            .into_iter()
            .map(|(terminal_id, handle, family)| {
                let context = self
                    .bindings_for(&terminal_id)
                    .and_then(|bindings| bindings.get_context(&terminal_id));
                MailboxWhoRow {
                    handle,
                    profile: context
                        .as_ref()
                        .and_then(|context| context.agent_profile.clone())
                        .or(family)
                        .unwrap_or_else(|| "unknown".to_owned()),
                    state: self
                        .bindings_for(&terminal_id)
                        .and_then(|bindings| bindings.get_state(&terminal_id)),
                    cwd: context
                        .as_ref()
                        .map(|context| basename(&context.cwd))
                        .unwrap_or_default(),
                    remote_machine: self.remote_machine_name(&terminal_id),
                }
            })
            .collect::<Vec<_>>();
        rows.sort_by(|a, b| a.handle.cmp(&b.handle));
        MailboxWho {
            rows,
            self_handle,
            notices,
        }
    }

    pub fn take_notices(&self, terminal_id: &str) -> Vec<String> {
        self.state
            .lock()
            .expect("agent mailbox")
            .notices
            .remove(terminal_id)
            .unwrap_or_default()
    }

    pub fn refresh(&self, terminal_id: &str) {
        if self.is_deliverable_now(terminal_id) {
            self.flush(terminal_id);
        }
    }

    pub fn release(&self, terminal_id: &str) {
        let mut state = self.state.lock().expect("agent mailbox");
        let Some(pane) = state.panes.get(terminal_id).cloned() else {
            return;
        };
        if let Some(handle) = &pane.handle {
            state.handles.remove(handle);
        }
        state.tokens.remove(&pane.token);
        state.sent_at.remove(terminal_id);
        state.notices.remove(terminal_id);
        let queued = state.queues.remove(terminal_id).unwrap_or_default();
        if !queued.is_empty() {
            drop_queued(&mut state, terminal_id, queued, "target exited");
        }
        state.panes.remove(terminal_id);
        state.pane_order.retain(|id| id != terminal_id);
        for queue in state.queues.values_mut() {
            queue.retain(|message| message.from_terminal_id != terminal_id);
        }
    }

    pub fn sweep_expired(&self) {
        let now = (self.now)();
        let mut state = self.state.lock().expect("agent mailbox");
        let targets = state.queues.keys().cloned().collect::<Vec<_>>();
        for target in targets {
            let Some(messages) = state.queues.get_mut(&target) else {
                continue;
            };
            let mut fresh = Vec::new();
            let mut expired = Vec::new();
            for message in messages.drain(..) {
                if now - message.enqueued_at >= MAIL_TTL_MS {
                    expired.push(message);
                } else {
                    fresh.push(message);
                }
            }
            *messages = fresh;
            if !expired.is_empty() {
                drop_queued(&mut state, &target, expired, "ttl");
            }
        }
    }

    fn bindings_for(&self, terminal_id: &str) -> Option<Arc<dyn MailboxBindings>> {
        self.additional_bindings
            .lock()
            .expect("additional agent mail bindings")
            .iter()
            .find(|bindings| bindings.get_state(terminal_id).is_some())
            .cloned()
            .or_else(|| self.bindings.lock().expect("agent mail bindings").clone())
    }

    fn is_deliverable_now(&self, terminal_id: &str) -> bool {
        let Some(bindings) = self.bindings_for(terminal_id) else {
            return false;
        };
        match bindings.get_state(terminal_id) {
            Some(PtyState::Done | PtyState::Running) => true,
            Some(PtyState::WaitingInput) => !matches!(
                bindings.get_screen_rule_id(terminal_id).as_deref(),
                Some("claude_waiting_input" | "codex_waiting_input")
            ),
            _ => false,
        }
    }

    fn flush(&self, target_terminal_id: &str) {
        let deliveries = {
            let mut state = self.state.lock().expect("agent mailbox");
            let Some(messages) = state.queues.remove(target_terminal_id) else {
                return;
            };
            let now = (self.now)();
            let mut fresh = Vec::new();
            let mut expired = Vec::new();
            for message in messages {
                if now - message.enqueued_at >= MAIL_TTL_MS {
                    expired.push(message);
                } else {
                    fresh.push(message);
                }
            }
            if !expired.is_empty() {
                drop_queued(&mut state, target_terminal_id, expired, "ttl");
            }
            let mut grouped: Vec<(String, String, Vec<String>)> = Vec::new();
            for message in fresh {
                if let Some((_, _, texts)) = grouped
                    .iter_mut()
                    .find(|(sender, _, _)| sender == &message.from_terminal_id)
                {
                    texts.push(message.text);
                } else {
                    grouped.push((
                        message.from_terminal_id,
                        message.from_handle,
                        vec![message.text],
                    ));
                }
            }
            grouped
        };
        for (sender, handle, texts) in deliveries {
            let text = texts.join(" | ");
            self.write_line(target_terminal_id, &sender, &handle, &text);
            let to = self
                .state
                .lock()
                .expect("agent mailbox")
                .panes
                .get(target_terminal_id)
                .and_then(|pane| pane.handle.clone())
                .unwrap_or_else(|| "pane".to_owned());
            audit(
                "agentMail.delivered",
                "Agent mail delivered.",
                json!({"from":handle,"to":to,"length":text.encode_utf16().count(),"coalesced":texts.len()}),
            );
        }
    }

    fn write_line(
        &self,
        target_terminal_id: &str,
        sender_terminal_id: &str,
        from_handle: &str,
        text: &str,
    ) -> bool {
        let remote_machine = self
            .bindings_for(sender_terminal_id)
            .and_then(|bindings| bindings.remote_machine_name(sender_terminal_id));
        let source = remote_machine.map_or_else(
            || format!("@{from_handle}"),
            |machine| format!("@{from_handle} remote: {machine}"),
        );
        let delivered = self
            .bindings_for(target_terminal_id)
            .is_some_and(|bindings| {
                bindings.deliver(target_terminal_id, &format!("[{source}] {text}\r"))
            });
        if !delivered {
            let to = self
                .state
                .lock()
                .expect("agent mailbox")
                .panes
                .get(target_terminal_id)
                .and_then(|pane| pane.handle.clone())
                .unwrap_or_else(|| "pane".to_owned());
            GlobalLogger.warn(
                LogCategory::Audit,
                "agentMail.writeFailed",
                "Agent mail write failed; message lost.",
                Some(Map::from_iter([
                    ("from".to_owned(), Value::String(from_handle.to_owned())),
                    ("to".to_owned(), Value::String(to)),
                    ("length".to_owned(), json!(text.encode_utf16().count())),
                ])),
            );
        }
        delivered
    }
}

pub fn profile_prefix(agent_profile: Option<&str>) -> String {
    let first = agent_profile
        .unwrap_or_default()
        .split(['-', ':', '.'])
        .next()
        .unwrap_or_default()
        .to_lowercase();
    let cleaned = first
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .collect::<String>();
    if cleaned.is_empty() {
        "pane".to_owned()
    } else {
        cleaned
    }
}

/// Remove terminal control sequences, flatten controls to spaces, and cap by
/// Unicode code point rather than splitting a multi-byte character.
pub fn sanitize_mail_text(raw: &str) -> String {
    static OSC: OnceLock<Regex> = OnceLock::new();
    static CSI: OnceLock<Regex> = OnceLock::new();
    static ESC_SEQUENCE: OnceLock<Regex> = OnceLock::new();
    static C1_SEQUENCE: OnceLock<Regex> = OnceLock::new();
    let no_ansi = OSC
        .get_or_init(|| Regex::new("\x1b\\][^\x07\x1b]*(?:\x07|\x1b\\\\)").unwrap())
        .replace_all(raw, "");
    let no_ansi = CSI
        .get_or_init(|| Regex::new("\x1b\\[[0-9;?]*[ -/]*[@-~]").unwrap())
        .replace_all(&no_ansi, "");
    let no_ansi = ESC_SEQUENCE
        .get_or_init(|| Regex::new("\x1b[@-_]").unwrap())
        .replace_all(&no_ansi, "");
    let no_ansi = C1_SEQUENCE
        .get_or_init(|| Regex::new("[\\u{90}\\u{9d}][^\\u{9c}]*\\u{9c}?").unwrap())
        .replace_all(&no_ansi, "");
    let no_ansi = no_ansi.replace('\u{1b}', "");
    let mut flattened = String::new();
    let mut previous_space = false;
    for character in no_ansi.chars() {
        let code = character as u32;
        let space = code < 0x20 || (0x7f..=0x9f).contains(&code) || character == ' ';
        if space {
            if !previous_space {
                flattened.push(' ');
            }
        } else {
            flattened.push(character);
        }
        previous_space = space;
    }
    flattened
        .trim()
        .chars()
        .take(MAIL_MESSAGE_MAX_CHARS)
        .collect()
}

fn allocate_handle(state: &mut MailboxState, terminal_id: &str, family: &str) -> String {
    let mut index = state.next_numbers.get(family).copied().unwrap_or(1);
    while state.handles.contains_key(&format!("{family}-{index}")) {
        index += 1;
    }
    state.next_numbers.insert(family.to_owned(), index + 1);
    let handle = format!("{family}-{index}");
    state.handles.insert(handle.clone(), terminal_id.to_owned());
    handle
}

fn take_rate(state: &mut MailboxState, sender: &str, now: i64) -> bool {
    let cutoff = now - 60_000;
    let list = state.sent_at.entry(sender.to_owned()).or_default();
    list.retain(|at| *at >= cutoff);
    if list.len() >= MAIL_RATE_LIMIT_PER_MINUTE {
        return false;
    }
    list.push(now);
    true
}

fn pair_key(a: &str, b: &str) -> String {
    if a <= b {
        format!("{a}|{b}")
    } else {
        format!("{b}|{a}")
    }
}

fn pair_is_paused(state: &mut MailboxState, a: &str, b: &str, now: i64) -> bool {
    let key = pair_key(a, b);
    if !state.paused_pairs.contains(&key) {
        return false;
    }
    let cutoff = now - MAIL_PAIR_WINDOW_MS;
    if state
        .pair_sent_at
        .get(&key)
        .is_none_or(|timestamps| !timestamps.iter().any(|at| *at >= cutoff))
    {
        state.paused_pairs.remove(&key);
        return false;
    }
    true
}

fn record_pair_message(state: &mut MailboxState, a: &str, b: &str, now: i64) -> bool {
    let key = pair_key(a, b);
    let cutoff = now - MAIL_PAIR_WINDOW_MS;
    let list = state.pair_sent_at.entry(key.clone()).or_default();
    list.retain(|at| *at >= cutoff);
    list.push(now);
    if list.len() > MAIL_PAIR_PAUSE_THRESHOLD {
        state.paused_pairs.insert(key);
        return true;
    }
    false
}

fn resolve_pane_target(state: &MailboxState, requester: &str, target: &str) -> Option<String> {
    let target = target.trim();
    if target.eq_ignore_ascii_case("self") && !requester.is_empty() {
        return state
            .panes
            .contains_key(requester)
            .then(|| requester.to_owned());
    }
    if state.panes.contains_key(target) {
        return Some(target.to_owned());
    }
    let handle = target.trim_start_matches('@').trim().to_lowercase();
    state.handles.get(&handle).cloned()
}

fn valid_custom_handle(handle: &str) -> bool {
    let mut characters = handle.chars();
    let Some(first) = characters.next() else {
        return false;
    };
    handle.len() <= 64
        && first.is_ascii_alphanumeric()
        && characters
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn display_handle(state: &MailboxState, terminal_id: &str) -> String {
    state
        .panes
        .get(terminal_id)
        .and_then(|pane| pane.handle.clone())
        .unwrap_or_else(|| "pane".to_owned())
}

fn drop_queued(state: &mut MailboxState, target: &str, dropped: Vec<QueuedMessage>, reason: &str) {
    let target_handle = display_handle(state, target);
    let mut per_sender: Vec<(String, String, usize)> = Vec::new();
    for message in dropped {
        if let Some((_, _, count)) = per_sender
            .iter_mut()
            .find(|(sender, _, _)| sender == &message.from_terminal_id)
        {
            *count += 1;
        } else {
            per_sender.push((message.from_terminal_id, message.from_handle, 1));
        }
    }
    for (sender, from_handle, count) in per_sender {
        let notice = format!(
            "{count} message{} to {} dropped ({}).",
            if count > 1 { "s" } else { "" },
            target_handle,
            reason
        );
        let notices = state.notices.entry(sender).or_default();
        if notices.len() < MAX_NOTICES_PER_PANE {
            notices.push(notice);
        }
        audit(
            "agentMail.dropped",
            "Agent mail dropped.",
            json!({"from":from_handle,"to":target_handle,"count":count,"reason":reason}),
        );
    }
}

fn basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

fn audit(code: &str, message: &str, metadata: Value) {
    let context = metadata.as_object().cloned();
    GlobalLogger.audit(LogCategory::Audit, code, message, context);
}
