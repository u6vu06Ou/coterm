//! Main-owned, event-driven, metadata-only Agent API world state.
//!
//! The service subscribes to the existing process signals (`ptyStateChanged`,
//! `terminalListChanged`, `terminalExit`, attention inbox changes, dock layout
//! selection) and keeps one snapshot per visible session. Hard rules:
//!
//! - no polling timers; bursts are coalesced for consumers but the last state
//!   always wins (entries update synchronously on every event)
//! - fast intents never read PTY text or transcripts and never call an LLM
//! - the snapshot path is O(n) over at most 8 dock tiles

use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, LazyLock, Mutex, MutexGuard},
    time::Duration,
};

use chrono::{SecondsFormat, TimeZone, Utc};
use coterm_contracts::dto::{
    AgentApiDisplayState, AgentApiLifecycleStatus, AgentApiScrollbackMode,
    AgentApiSessionWorldState, DockLayout, PtyState, PtyStateChangedPayload, PtyStateSource,
};
use regex::Regex;
use serde_json::Value;

use crate::{AppEventBus, EventChannel};

pub type AgentApiLocale = &'static str;
pub const AGENTAPI_LOCALE_ZH_TW: &str = "zh-TW";
pub const AGENTAPI_LOCALE_ZH_CN: &str = "zh-CN";
pub const AGENTAPI_LOCALE_EN_US: &str = "en-US";

const DEFAULT_IDLE_THRESHOLD_MS: i64 = 60_000;
const EMIT_DELAY: Duration = Duration::from_millis(8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentApiFastIntentKind {
    NeedsAttention,
    StatusOverview,
    HasIssue,
    RunningCount,
}

impl AgentApiFastIntentKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NeedsAttention => "needs-attention",
            Self::StatusOverview => "status-overview",
            Self::HasIssue => "has-issue",
            Self::RunningCount => "running-count",
        }
    }
}

fn display_index(state: AgentApiDisplayState) -> usize {
    match state {
        AgentApiDisplayState::Starting => 0,
        AgentApiDisplayState::Running => 1,
        AgentApiDisplayState::WaitingInput => 2,
        AgentApiDisplayState::Approval => 3,
        AgentApiDisplayState::Blocked => 4,
        AgentApiDisplayState::Error => 5,
        AgentApiDisplayState::Done => 6,
        AgentApiDisplayState::Idle => 7,
        AgentApiDisplayState::Exited => 8,
    }
}

fn label(locale: AgentApiLocale, state: AgentApiDisplayState) -> &'static str {
    // Indexed by display_index().
    const ZH_TW: [&str; 9] = [
        "啟動中",
        "運行中",
        "等待輸入",
        "待批准",
        "阻塞",
        "錯誤",
        "完成",
        "閒置",
        "已停止",
    ];
    const ZH_CN: [&str; 9] = [
        "启动中",
        "运行中",
        "等待输入",
        "待批准",
        "阻塞",
        "错误",
        "完成",
        "空闲",
        "已停止",
    ];
    const EN_US: [&str; 9] = [
        "Starting",
        "Running",
        "Waiting for input",
        "Awaiting approval",
        "Blocked",
        "Error",
        "Done",
        "Idle",
        "Stopped",
    ];
    let labels = match locale {
        AGENTAPI_LOCALE_EN_US => EN_US,
        AGENTAPI_LOCALE_ZH_CN => ZH_CN,
        _ => ZH_TW,
    };
    labels[display_index(state)]
}

fn attention_priority(state: PtyState) -> i64 {
    match state {
        PtyState::ApprovalRequired => 0,
        PtyState::WaitingInput => 1,
        PtyState::Error => 2,
        PtyState::Blocked => 3,
        _ => 4,
    }
}

fn is_attention_display(state: AgentApiDisplayState) -> bool {
    matches!(
        state,
        AgentApiDisplayState::Approval
            | AgentApiDisplayState::WaitingInput
            | AgentApiDisplayState::Error
            | AgentApiDisplayState::Blocked
    )
}

// Deterministic fast-intent classification. Conservative: anything ambiguous
// returns `None` so a later deep-path supervisor handles it.
static RUNNING_COUNT_ZH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"幾個|多少個").expect("regex"));
static RUNNING_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"運行|在跑|running").expect("regex"));
static RUNNING_COUNT_EN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"how many").expect("regex"));
static RUNNING_WORD_EN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"running|alive|active").expect("regex"));
static ISSUE_SWEEP: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"有沒有|是否有|任何").expect("regex"));
static ISSUE_WORD: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"錯誤|阻塞|待批准|批准").expect("regex"));
static ISSUE_EN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"any (errors?|blocked|approvals?)").expect("regex"));
static NEEDS_ZH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"需要我|要我|需要處理|需要注意").expect("regex"));
static NEEDS_EN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"needs? (me|my attention)|which (window|pane|terminal|session)s? needs?")
        .expect("regex")
});
static OVERVIEW_ZH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"在跑什麼|什麼狀態|狀態如何|目前狀態|各個視窗.*狀態").expect("regex")
});
static OVERVIEW_EN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"what('s| is).*(running|status)|status of").expect("regex"));

pub fn classify_agent_api_fast_intent(text: &str) -> Option<AgentApiFastIntentKind> {
    let normalized = text.trim().to_lowercase();
    if normalized.is_empty() {
        return None;
    }
    if RUNNING_COUNT_ZH.is_match(&normalized) && RUNNING_WORD.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::RunningCount);
    }
    if RUNNING_COUNT_EN.is_match(&normalized) && RUNNING_WORD_EN.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::RunningCount);
    }
    if ISSUE_SWEEP.is_match(&normalized) && ISSUE_WORD.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::HasIssue);
    }
    if ISSUE_EN.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::HasIssue);
    }
    if NEEDS_ZH.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::NeedsAttention);
    }
    if NEEDS_EN.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::NeedsAttention);
    }
    if OVERVIEW_ZH.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::StatusOverview);
    }
    if OVERVIEW_EN.is_match(&normalized) {
        return Some(AgentApiFastIntentKind::StatusOverview);
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiTerminalSnapshot {
    pub id: String,
    pub project_id: String,
    pub title: String,
    pub status: AgentApiLifecycleStatus,
    pub agent_profile: Option<String>,
    pub started_at: String,
    pub pty_state: PtyState,
}

pub trait AgentApiTerminalSource: Send + Sync + 'static {
    fn dashboard_snapshot(&self) -> Vec<AgentApiTerminalSnapshot>;
    fn get_pty_state_source(&self, terminal_id: &str) -> Option<PtyStateSource>;
    fn get_scrollback_mode(&self, terminal_id: &str) -> Option<AgentApiScrollbackMode>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiAttentionRow {
    pub id: String,
    pub terminal_id: String,
}

pub type AgentApiSubscription = Box<dyn FnOnce() + Send + 'static>;
pub type AgentApiDockLayoutFuture<'a> =
    std::pin::Pin<Box<dyn std::future::Future<Output = DockLayout> + Send + 'a>>;
pub type AgentApiWorldListener = Arc<dyn Fn(Vec<AgentApiSessionWorldState>) + Send + Sync>;

pub trait AgentApiAttentionSource: Send + Sync + 'static {
    fn list(&self) -> Vec<AgentApiAttentionRow>;
    /// Registers a change callback; returns a disposal closure.
    fn on_attention_changed(&self, callback: Arc<dyn Fn() + Send + Sync>) -> AgentApiSubscription;
}

pub trait AgentApiDockSource: Send + Sync + 'static {
    fn get_dock_layout(&self) -> AgentApiDockLayoutFuture<'_>;
    fn on_layout_changed(
        &self,
        callback: Arc<dyn Fn(DockLayout) + Send + Sync>,
    ) -> AgentApiSubscription;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiProjectRow {
    pub id: String,
    pub name: String,
}

pub trait AgentApiProjectSource: Send + Sync + 'static {
    fn list_projects(&self) -> Vec<AgentApiProjectRow>;
}

#[derive(Clone)]
pub struct AgentApiStateServiceDeps {
    pub events: AppEventBus,
    pub terminals: Arc<dyn AgentApiTerminalSource>,
    pub attention: Arc<dyn AgentApiAttentionSource>,
    pub dock: Arc<dyn AgentApiDockSource>,
    pub projects: Arc<dyn AgentApiProjectSource>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub idle_threshold_ms: i64,
}

impl AgentApiStateServiceDeps {
    pub fn new(
        events: AppEventBus,
        terminals: Arc<dyn AgentApiTerminalSource>,
        attention: Arc<dyn AgentApiAttentionSource>,
        dock: Arc<dyn AgentApiDockSource>,
        projects: Arc<dyn AgentApiProjectSource>,
    ) -> Self {
        Self {
            events,
            terminals,
            attention,
            dock,
            projects,
            now: Arc::new(|| Utc::now().timestamp_millis()),
            idle_threshold_ms: DEFAULT_IDLE_THRESHOLD_MS,
        }
    }

    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    pub fn with_idle_threshold_ms(mut self, idle_threshold_ms: i64) -> Self {
        self.idle_threshold_ms = idle_threshold_ms;
        self
    }
}

#[derive(Clone, Debug)]
struct SessionEntry {
    terminal_id: String,
    project_id: String,
    display_name: String,
    agent_profile: Option<String>,
    canonical_state: PtyState,
    source: PtyStateSource,
    lifecycle_status: AgentApiLifecycleStatus,
    last_transition_at_ms: i64,
    scrollback_mode: Option<AgentApiScrollbackMode>,
}

type ListenerEntry = (u64, AgentApiWorldListener);

struct StateInner {
    entries: HashMap<String, SessionEntry>,
    entry_order: Vec<String>,
    attention_by_terminal: HashMap<String, String>,
    project_names: HashMap<String, String>,
    selected_terminal_id: Option<String>,
    dock_terminal_ids: HashSet<String>,
    listeners: Vec<ListenerEntry>,
    next_listener_id: u64,
    emit_scheduled: bool,
    project_names_dirty: bool,
    disposers: Vec<AgentApiSubscription>,
}

impl StateInner {
    fn refresh_project_names(&mut self, deps: &AgentApiStateServiceDeps) {
        self.project_names.clear();
        for project in deps.projects.list_projects() {
            self.project_names.insert(project.id, project.name);
        }
        self.project_names_dirty = false;
    }

    /// Drops exited entries that are neither live nor pinned by a dock tile.
    fn prune(&mut self, live: &HashSet<String>) {
        self.entry_order.retain(|id| {
            if live.contains(id) || self.dock_terminal_ids.contains(id) {
                return true;
            }
            self.entries
                .get(id)
                .is_some_and(|entry| entry.lifecycle_status != AgentApiLifecycleStatus::Exited)
        });
        let keep = self.entry_order.iter().cloned().collect::<HashSet<_>>();
        self.entries.retain(|id, _| keep.contains(id));
    }
}

pub struct AgentApiStateService {
    deps: AgentApiStateServiceDeps,
    inner: Mutex<StateInner>,
    receiver: Mutex<Option<tokio::sync::broadcast::Receiver<crate::AppEvent>>>,
}

impl AgentApiStateService {
    pub fn new(deps: AgentApiStateServiceDeps) -> Arc<Self> {
        let service = Arc::new(Self {
            receiver: Mutex::new(Some(deps.events.subscribe())),
            deps,
            inner: Mutex::new(StateInner {
                entries: HashMap::new(),
                entry_order: Vec::new(),
                attention_by_terminal: HashMap::new(),
                project_names: HashMap::new(),
                selected_terminal_id: None,
                dock_terminal_ids: HashSet::new(),
                listeners: Vec::new(),
                next_listener_id: 1,
                emit_scheduled: false,
                project_names_dirty: true,
                disposers: Vec::new(),
            }),
        });
        service.refresh_attention_map();
        service.resync_from_source();
        service
    }

    /// Subscribe to the bus and pull selection once so focus is correct before
    /// any event. Callers own disposal.
    pub async fn start(self: &Arc<Self>) {
        if let Some(receiver) = lock(&self.receiver).take() {
            let weak = Arc::downgrade(self);
            let worker = tokio::spawn(async move {
                let mut receiver = receiver;
                loop {
                    let event = match receiver.recv().await {
                        Ok(event) => event,
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    };
                    let Some(service) = weak.upgrade() else {
                        break;
                    };
                    service.on_event(event.channel, &event.payload);
                }
            });
            lock(&self.inner)
                .disposers
                .push(Box::new(move || worker.abort()));
        }

        let attention_weak = Arc::downgrade(self);
        let attention = self.deps.attention.on_attention_changed(Arc::new(move || {
            if let Some(service) = attention_weak.upgrade() {
                service.refresh_attention_map();
                service.schedule_emit();
            }
        }));
        let dock_weak = Arc::downgrade(self);
        let dock = self.deps.dock.on_layout_changed(Arc::new(move |layout| {
            if let Some(service) = dock_weak.upgrade() {
                service.apply_dock_layout(&layout);
                service.schedule_emit();
            }
        }));
        {
            let mut inner = lock(&self.inner);
            inner.disposers.push(attention);
            inner.disposers.push(dock);
        }

        let layout = self.deps.dock.get_dock_layout().await;
        self.apply_dock_layout(&layout);
    }

    pub fn dispose(&self) {
        {
            let mut inner = lock(&self.inner);
            for dispose in inner.disposers.drain(..) {
                dispose();
            }
            inner.listeners.clear();
        }
    }

    fn on_event(self: &Arc<Self>, channel: EventChannel, payload: &Value) {
        match channel {
            EventChannel::PtyStateChanged => {
                if let Ok(change) =
                    serde_json::from_value::<PtyStateChangedPayload>(payload.clone())
                {
                    self.on_pty_state_changed(&change);
                }
            }
            EventChannel::TerminalListChanged => self.resync_from_source(),
            EventChannel::TerminalExit => {
                if let Some(terminal_id) = payload.get("terminalId").and_then(Value::as_str) {
                    self.on_terminal_exit(terminal_id);
                }
            }
            _ => {}
        }
    }

    /// Burst-coalesced snapshots for consumers (panel / voice coordinator).
    /// The returned closure removes the listener.
    pub fn subscribe_world(
        self: &Arc<Self>,
        callback: AgentApiWorldListener,
    ) -> AgentApiSubscription {
        let id = {
            let mut inner = lock(&self.inner);
            let id = inner.next_listener_id;
            inner.next_listener_id += 1;
            inner.listeners.push((id, callback));
            id
        };
        let weak = Arc::downgrade(self);
        Box::new(move || {
            if let Some(service) = weak.upgrade() {
                lock(&service.inner)
                    .listeners
                    .retain(|(slot, _)| *slot != id);
            }
        })
    }

    /// The full world snapshot. O(8) worst case — no PTY text, no LLM, no disk.
    pub fn get_world_state(&self) -> Vec<AgentApiSessionWorldState> {
        let mut inner = lock(&self.inner);
        if inner.project_names_dirty {
            inner.refresh_project_names(&self.deps);
        }
        let now_ms = (self.deps.now)();
        let order = inner.entry_order.clone();
        let mut out = Vec::with_capacity(order.len());
        for terminal_id in order {
            let Some(entry) = inner.entries.get(&terminal_id) else {
                continue;
            };
            let age_ms = (now_ms - entry.last_transition_at_ms).max(0) as f64;
            out.push(AgentApiSessionWorldState {
                terminal_id: entry.terminal_id.clone(),
                project_id: entry.project_id.clone(),
                display_name: entry.display_name.clone(),
                project_label: inner
                    .project_names
                    .get(&entry.project_id)
                    .cloned()
                    .unwrap_or_default(),
                agent_profile: entry.agent_profile.clone(),
                canonical_state: entry.canonical_state,
                lifecycle_status: entry.lifecycle_status,
                display_state: derive_display_state(
                    entry,
                    age_ms as i64,
                    self.deps.idle_threshold_ms,
                ),
                source: entry.source,
                attention_notification_id: inner
                    .attention_by_terminal
                    .get(&entry.terminal_id)
                    .cloned(),
                last_transition_at: iso(entry.last_transition_at_ms),
                age_ms,
                selected: inner.selected_terminal_id.as_deref() == Some(entry.terminal_id.as_str()),
                scrollback_mode: entry.scrollback_mode,
            });
        }
        out
    }

    /// Sessions needing a human, in attention-priority order then newest first.
    pub fn attention_ordered(&self) -> Vec<AgentApiSessionWorldState> {
        let mut sessions = self
            .get_world_state()
            .into_iter()
            .filter(|session| is_attention_display(session.display_state))
            .collect::<Vec<_>>();
        sessions.sort_by(|left, right| {
            let priority = attention_priority(left.canonical_state)
                .cmp(&attention_priority(right.canonical_state));
            if priority != std::cmp::Ordering::Equal {
                return priority;
            }
            right.last_transition_at.cmp(&left.last_transition_at)
        });
        sessions
    }

    pub fn answer_fast_intent(
        &self,
        kind: AgentApiFastIntentKind,
        locale: AgentApiLocale,
    ) -> String {
        let zh = locale != AGENTAPI_LOCALE_EN_US;
        let simplified = locale == AGENTAPI_LOCALE_ZH_CN;
        let state = self.get_world_state();
        let name = |session: &AgentApiSessionWorldState| -> String {
            if !session.display_name.is_empty() {
                session.display_name.clone()
            } else if !session.project_label.is_empty() {
                session.project_label.clone()
            } else {
                session.terminal_id.chars().take(8).collect()
            }
        };

        if kind == AgentApiFastIntentKind::RunningCount {
            let running = state
                .iter()
                .filter(|session| session.display_state == AgentApiDisplayState::Running)
                .count();
            let starting = state
                .iter()
                .filter(|session| session.display_state == AgentApiDisplayState::Starting)
                .count();
            let starting_suffix = if starting > 0 {
                if zh {
                    if simplified {
                        format!("，{starting} 个启动中")
                    } else {
                        format!("，{starting} 個啟動中")
                    }
                } else {
                    format!(", {starting} starting")
                }
            } else {
                String::new()
            };
            return if zh {
                if simplified {
                    format!("目前有 {running} 个窗口在运行{starting_suffix}。")
                } else {
                    format!("目前有 {running} 個視窗在運行{starting_suffix}。")
                }
            } else {
                format!("{running} window(s) running{starting_suffix}.")
            };
        }

        if kind == AgentApiFastIntentKind::NeedsAttention
            || kind == AgentApiFastIntentKind::HasIssue
        {
            let attention = self.attention_ordered();
            if attention.is_empty() {
                return if zh {
                    if simplified {
                        "目前没有窗口需要您处理。".to_owned()
                    } else {
                        "目前沒有視窗需要您處理。".to_owned()
                    }
                } else {
                    "Nothing needs your attention right now.".to_owned()
                };
            }
            let list = render_list(&attention, locale, &name);
            return if zh {
                if simplified {
                    format!("有 {} 个窗口需要您处理：{list}。", attention.len())
                } else {
                    format!("有 {} 個視窗需要您處理：{list}。", attention.len())
                }
            } else {
                format!("{} window(s) need you: {list}.", attention.len())
            };
        }

        if state.is_empty() {
            return if zh {
                if simplified {
                    "目前没有任何窗口。".to_owned()
                } else {
                    "目前沒有任何視窗。".to_owned()
                }
            } else {
                "No windows right now.".to_owned()
            };
        }
        let list = render_list(&state, locale, &name);
        if zh {
            if simplified {
                format!("各窗口状态：{list}。")
            } else {
                format!("各視窗狀態：{list}。")
            }
        } else {
            format!("Window states: {list}.")
        }
    }

    fn on_pty_state_changed(self: &Arc<Self>, change: &PtyStateChangedPayload) {
        let now_ms = (self.deps.now)();
        let scrollback = self.deps.terminals.get_scrollback_mode(&change.terminal_id);
        {
            let mut inner = lock(&self.inner);
            if let Some(existing) = inner.entries.get_mut(&change.terminal_id) {
                existing.canonical_state = change.state;
                existing.source = change.source;
                existing.last_transition_at_ms = now_ms;
                existing.scrollback_mode = scrollback;
            } else {
                inner.entry_order.push(change.terminal_id.clone());
                inner.entries.insert(
                    change.terminal_id.clone(),
                    SessionEntry {
                        terminal_id: change.terminal_id.clone(),
                        project_id: change.project_id.clone(),
                        display_name: String::new(),
                        agent_profile: None,
                        canonical_state: change.state,
                        source: change.source,
                        lifecycle_status: AgentApiLifecycleStatus::Running,
                        last_transition_at_ms: now_ms,
                        scrollback_mode: scrollback,
                    },
                );
                inner.project_names_dirty = true;
            }
        }
        self.schedule_emit();
    }

    fn on_terminal_exit(self: &Arc<Self>, terminal_id: &str) {
        let now_ms = (self.deps.now)();
        {
            let mut inner = lock(&self.inner);
            let Some(entry) = inner.entries.get_mut(terminal_id) else {
                return;
            };
            entry.lifecycle_status = AgentApiLifecycleStatus::Exited;
            entry.last_transition_at_ms = now_ms;
        }
        self.schedule_emit();
    }

    fn resync_from_source(self: &Arc<Self>) {
        {
            let mut inner = lock(&self.inner);
            if inner.project_names_dirty {
                inner.refresh_project_names(&self.deps);
            }
            let snapshots = self.deps.terminals.dashboard_snapshot();
            let live = snapshots
                .iter()
                .map(|snapshot| snapshot.id.clone())
                .collect::<HashSet<_>>();
            for snapshot in &snapshots {
                let source = self
                    .deps
                    .terminals
                    .get_pty_state_source(&snapshot.id)
                    .unwrap_or(PtyStateSource::Process);
                let scrollback = self.deps.terminals.get_scrollback_mode(&snapshot.id);
                if let Some(existing) = inner.entries.get_mut(&snapshot.id) {
                    existing.display_name = snapshot.title.clone();
                    existing.agent_profile = snapshot.agent_profile.clone();
                    existing.scrollback_mode = scrollback;
                } else {
                    inner.entry_order.push(snapshot.id.clone());
                    inner.entries.insert(
                        snapshot.id.clone(),
                        SessionEntry {
                            terminal_id: snapshot.id.clone(),
                            project_id: snapshot.project_id.clone(),
                            display_name: snapshot.title.clone(),
                            agent_profile: snapshot.agent_profile.clone(),
                            canonical_state: snapshot.pty_state,
                            source,
                            lifecycle_status: snapshot.status,
                            last_transition_at_ms: parse_started_at(&snapshot.started_at)
                                .unwrap_or_else(|| (self.deps.now)()),
                            scrollback_mode: scrollback,
                        },
                    );
                }
            }
            inner.prune(&live);
        }
        self.schedule_emit();
    }

    fn apply_dock_layout(&self, layout: &DockLayout) {
        let mut inner = lock(&self.inner);
        inner.selected_terminal_id = layout.selected_terminal_id.clone();
        inner.dock_terminal_ids = layout
            .tiles
            .iter()
            .map(|tile| tile.terminal_id.clone())
            .collect();
        inner.project_names_dirty = true;
        inner.prune(&HashSet::new());
    }

    fn refresh_attention_map(&self) {
        let rows = self.deps.attention.list();
        let mut inner = lock(&self.inner);
        inner.attention_by_terminal.clear();
        for row in rows {
            inner.attention_by_terminal.insert(row.terminal_id, row.id);
        }
    }

    fn schedule_emit(self: &Arc<Self>) {
        {
            let mut inner = lock(&self.inner);
            if inner.emit_scheduled || inner.listeners.is_empty() {
                return;
            }
            inner.emit_scheduled = true;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            tokio::time::sleep(EMIT_DELAY).await;
            let Some(service) = weak.upgrade() else {
                return;
            };
            let listeners = {
                let mut inner = lock(&service.inner);
                inner.emit_scheduled = false;
                inner
                    .listeners
                    .iter()
                    .map(|(_, listener)| listener.clone())
                    .collect::<Vec<_>>()
            };
            if listeners.is_empty() {
                return;
            }
            let state = service.get_world_state();
            for listener in listeners {
                listener(state.clone());
            }
        });
    }
}

fn render_list(
    sessions: &[AgentApiSessionWorldState],
    locale: AgentApiLocale,
    name: &impl Fn(&AgentApiSessionWorldState) -> String,
) -> String {
    let separator = if locale == AGENTAPI_LOCALE_EN_US {
        ", "
    } else {
        "、"
    };
    sessions
        .iter()
        .map(|session| {
            format!(
                "{}（{}）",
                name(session),
                label(locale, session.display_state)
            )
        })
        .collect::<Vec<_>>()
        .join(separator)
}

fn derive_display_state(
    entry: &SessionEntry,
    age_ms: i64,
    idle_threshold_ms: i64,
) -> AgentApiDisplayState {
    if entry.lifecycle_status == AgentApiLifecycleStatus::Exited {
        return AgentApiDisplayState::Exited;
    }
    match entry.canonical_state {
        PtyState::Starting => AgentApiDisplayState::Starting,
        PtyState::Running => AgentApiDisplayState::Running,
        PtyState::WaitingInput => AgentApiDisplayState::WaitingInput,
        PtyState::ApprovalRequired => AgentApiDisplayState::Approval,
        PtyState::Blocked => AgentApiDisplayState::Blocked,
        PtyState::Error => AgentApiDisplayState::Error,
        PtyState::Done => {
            if age_ms >= idle_threshold_ms {
                AgentApiDisplayState::Idle
            } else {
                AgentApiDisplayState::Done
            }
        }
    }
}

fn iso(millis: i64) -> String {
    Utc.timestamp_millis_opt(millis)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_started_at(value: &str) -> Option<i64> {
    chrono::DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|parsed| parsed.timestamp_millis())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("agent API state is available")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifier_distinguishes_all_four_intents_and_rejects_prose() {
        assert_eq!(
            classify_agent_api_fast_intent("現在哪個視窗需要我"),
            Some(AgentApiFastIntentKind::NeedsAttention)
        );
        assert_eq!(
            classify_agent_api_fast_intent("Which window needs me?"),
            Some(AgentApiFastIntentKind::NeedsAttention)
        );
        assert_eq!(
            classify_agent_api_fast_intent("哪個視窗在跑什麼狀態"),
            Some(AgentApiFastIntentKind::StatusOverview)
        );
        assert_eq!(
            classify_agent_api_fast_intent("有沒有錯誤或阻塞的視窗"),
            Some(AgentApiFastIntentKind::HasIssue)
        );
        assert_eq!(
            classify_agent_api_fast_intent("有沒有待批准的視窗"),
            Some(AgentApiFastIntentKind::HasIssue)
        );
        assert_eq!(
            classify_agent_api_fast_intent("現在有幾個在運行"),
            Some(AgentApiFastIntentKind::RunningCount)
        );
        assert_eq!(
            classify_agent_api_fast_intent("幫我把這段話翻譯成英文"),
            None
        );
        assert_eq!(classify_agent_api_fast_intent(""), None);
    }
}
