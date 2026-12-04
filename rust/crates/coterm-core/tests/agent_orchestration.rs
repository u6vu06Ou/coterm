//! Port of tests/unit/agentapi-state-service.test.ts and
//! agentapi-voice-orchestrator.test.ts.
//!
//! Deliberate timing deviation: the native event bus is async (broadcast),
//! so tests that relied on synchronous `emit` settle the worker with a short
//! poll. The observable contract (last state wins, coalescing, disposal) is
//! preserved.

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicI64, Ordering},
    },
    time::{Duration, Instant},
};

use async_trait::async_trait;
use coterm_contracts::dto::{
    AgentApiDisplayState, AgentApiLifecycleStatus, AgentApiPendingInteraction,
    AgentApiPendingInteractionType, AgentApiScrollbackMode, AgentApiSemanticSource,
    AgentApiSessionWorldState, AgentApiVoiceTurnSource, DockLayout, DockTile, PtyState,
    PtyStateSource,
};
use coterm_core::{
    AGENTAPI_VOICE_HISTORY_MAX_TURNS, AgentApiAttentionRow, AgentApiAttentionSource,
    AgentApiDockLayoutFuture, AgentApiDockSource, AgentApiFastIntentKind, AgentApiProjectRow,
    AgentApiProjectSource, AgentApiSendInput, AgentApiStateService, AgentApiStateServiceDeps,
    AgentApiSubscription, AgentApiTargetQuery, AgentApiTargetResolution, AgentApiTerminalSnapshot,
    AgentApiTerminalSource, AgentApiVoiceError, AgentApiVoiceOrchestrator,
    AgentApiVoiceOrchestratorDeps, AgentApiVoiceSend, AgentApiVoiceSettings, AgentApiVoiceSignal,
    AgentApiVoiceSupervisorSurface, AgentApiVoiceWorldState, AppEventBus, EventChannel,
    PendingInteractionStore, classify_agent_api_fast_intent, detect_summary_intent,
    is_contextual_pending_reply, parse_relay_intent, resolve_agent_api_target,
};
use serde_json::json;
use tokio::sync::Notify;

const PROJECT: &str = "69bf5cf4-f48a-46d8-8c65-a77f049e07e8";
const STARTED_AT: &str = "2026-08-04T00:00:00.000Z";

// --- state service fakes ----------------------------------------------------

#[derive(Clone)]
struct FakeTerminal {
    id: String,
    state: PtyState,
    title: String,
    mode: Option<AgentApiScrollbackMode>,
    source: PtyStateSource,
}

#[derive(Default)]
struct TerminalSource {
    terminals: Mutex<Vec<FakeTerminal>>,
}

impl TerminalSource {
    fn with(terminals: Vec<FakeTerminal>) -> Arc<Self> {
        Arc::new(Self {
            terminals: Mutex::new(terminals),
        })
    }
}

impl AgentApiTerminalSource for TerminalSource {
    fn dashboard_snapshot(&self) -> Vec<AgentApiTerminalSnapshot> {
        self.terminals
            .lock()
            .unwrap()
            .iter()
            .map(|terminal| AgentApiTerminalSnapshot {
                id: terminal.id.clone(),
                project_id: PROJECT.to_owned(),
                title: terminal.title.clone(),
                status: AgentApiLifecycleStatus::Running,
                agent_profile: Some("codex-local-big".to_owned()),
                started_at: STARTED_AT.to_owned(),
                pty_state: terminal.state,
            })
            .collect()
    }

    fn get_pty_state_source(&self, terminal_id: &str) -> Option<PtyStateSource> {
        self.terminals
            .lock()
            .unwrap()
            .iter()
            .find(|terminal| terminal.id == terminal_id)
            .map(|terminal| terminal.source)
    }

    fn get_scrollback_mode(&self, terminal_id: &str) -> Option<AgentApiScrollbackMode> {
        self.terminals
            .lock()
            .unwrap()
            .iter()
            .find(|terminal| terminal.id == terminal_id)
            .and_then(|terminal| terminal.mode)
    }
}

#[derive(Default)]
struct AttentionSource {
    rows: Mutex<Vec<AgentApiAttentionRow>>,
    listeners: Mutex<Vec<Arc<dyn Fn() + Send + Sync>>>,
}

impl AttentionSource {
    fn file(&self, terminal_id: &str, id: &str) {
        self.rows.lock().unwrap().push(AgentApiAttentionRow {
            id: id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        });
        self.emit();
    }

    fn resolve(&self, id: &str) {
        self.rows.lock().unwrap().retain(|row| row.id != id);
        self.emit();
    }

    fn emit(&self) {
        for listener in self.listeners.lock().unwrap().iter() {
            listener();
        }
    }
}

impl AgentApiAttentionSource for AttentionSource {
    fn list(&self) -> Vec<AgentApiAttentionRow> {
        self.rows.lock().unwrap().clone()
    }

    fn on_attention_changed(&self, callback: Arc<dyn Fn() + Send + Sync>) -> AgentApiSubscription {
        self.listeners.lock().unwrap().push(callback);
        // The fake owns the listener for the test's lifetime.
        Box::new(|| {})
    }
}

type LayoutListener = Arc<dyn Fn(DockLayout) + Send + Sync>;

struct DockSource {
    selected: Mutex<Option<String>>,
    tiles: Mutex<Vec<String>>,
    listeners: Mutex<Vec<LayoutListener>>,
}

impl DockSource {
    fn new(selected: Option<String>, tile_ids: Vec<String>) -> Arc<Self> {
        Arc::new(Self {
            selected: Mutex::new(selected),
            tiles: Mutex::new(if tile_ids.is_empty() {
                vec!["t1".to_owned()]
            } else {
                tile_ids
            }),
            listeners: Mutex::new(Vec::new()),
        })
    }

    fn layout(&self) -> DockLayout {
        DockLayout {
            tiles: self
                .tiles
                .lock()
                .unwrap()
                .iter()
                .map(|terminal_id| DockTile {
                    terminal_id: terminal_id.clone(),
                    project_id: PROJECT.to_owned(),
                    weight: 1.0,
                    agent_profile: None,
                    label: None,
                })
                .collect(),
            selected_terminal_id: self.selected.lock().unwrap().clone(),
            ..DockLayout::default()
        }
    }

    fn emit(&self, selected: Option<String>, tiles: Option<Vec<String>>) {
        *self.selected.lock().unwrap() = selected;
        if let Some(tiles) = tiles {
            *self.tiles.lock().unwrap() = tiles;
        }
        let layout = self.layout();
        for listener in self.listeners.lock().unwrap().iter() {
            listener(layout.clone());
        }
    }
}

impl AgentApiDockSource for DockSource {
    fn get_dock_layout(&self) -> AgentApiDockLayoutFuture<'_> {
        let layout = self.layout();
        Box::pin(async move { layout })
    }

    fn on_layout_changed(
        &self,
        callback: Arc<dyn Fn(DockLayout) + Send + Sync>,
    ) -> AgentApiSubscription {
        self.listeners.lock().unwrap().push(callback);
        Box::new(|| {})
    }
}

struct Projects;

impl AgentApiProjectSource for Projects {
    fn list_projects(&self) -> Vec<AgentApiProjectRow> {
        vec![AgentApiProjectRow {
            id: PROJECT.to_owned(),
            name: "coterm".to_owned(),
        }]
    }
}

struct Harness {
    service: Arc<AgentApiStateService>,
    attention: Arc<AttentionSource>,
    dock: Arc<DockSource>,
}

fn terminal(
    id: &str,
    state: PtyState,
    title: &str,
    mode: Option<AgentApiScrollbackMode>,
    source: PtyStateSource,
) -> FakeTerminal {
    FakeTerminal {
        id: id.to_owned(),
        state,
        title: title.to_owned(),
        mode,
        source,
    }
}

async fn boot(
    now: &Arc<AtomicI64>,
    terminals: Vec<FakeTerminal>,
    attention: Vec<AgentApiAttentionRow>,
    selected: Option<String>,
    tiles: Option<Vec<String>>,
    idle_ms: Option<i64>,
) -> Harness {
    let attention_source = Arc::new(AttentionSource::default());
    *attention_source.rows.lock().unwrap() = attention;
    let tile_ids = tiles.unwrap_or_else(|| terminals.iter().map(|t| t.id.clone()).collect());
    let dock = DockSource::new(selected, tile_ids);
    let clock = Arc::clone(now);
    let mut deps = AgentApiStateServiceDeps::new(
        AppEventBus::default(),
        TerminalSource::with(terminals),
        attention_source.clone(),
        dock.clone(),
        Arc::new(Projects),
    )
    .with_clock(move || clock.load(Ordering::SeqCst));
    if let Some(idle_ms) = idle_ms {
        deps = deps.with_idle_threshold_ms(idle_ms);
    }
    let service = AgentApiStateService::new(deps);
    service.start().await;
    Harness {
        service,
        attention: attention_source,
        dock,
    }
}

fn state_event(terminal_id: &str, state: PtyState, source: PtyStateSource) -> serde_json::Value {
    json!({
        "terminalId": terminal_id,
        "projectId": PROJECT,
        "state": state,
        "previousState": null,
        "source": source,
    })
}

async fn settle() {
    tokio::task::yield_now().await;
    tokio::time::sleep(Duration::from_millis(1)).await;
}

async fn wait_for(mut predicate: impl FnMut() -> bool) {
    for _ in 0..500 {
        if predicate() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    panic!("condition not met in time");
}

fn clock_at() -> Arc<AtomicI64> {
    Arc::new(AtomicI64::new(
        chrono::DateTime::parse_from_rfc3339("2026-08-04T01:00:00.000Z")
            .unwrap()
            .timestamp_millis(),
    ))
}

// --- state service tests ----------------------------------------------------

#[tokio::test]
async fn agent_orchestration_state_builds_metadata_only_rows_without_focused_alias() {
    let now = clock_at();
    let harness = boot(
        &now,
        vec![
            terminal(
                "t1",
                PtyState::Running,
                "codex-local-big",
                Some(AgentApiScrollbackMode::Normal),
                PtyStateSource::Osc,
            ),
            terminal(
                "t2",
                PtyState::ApprovalRequired,
                "claude-local-main",
                Some(AgentApiScrollbackMode::AlternateScreen),
                PtyStateSource::Broker,
            ),
        ],
        vec![],
        Some("t2".to_owned()),
        None,
        None,
    )
    .await;
    let world = harness.service.get_world_state();
    assert_eq!(world.len(), 2);
    let t2 = world.iter().find(|s| s.terminal_id == "t2").unwrap();
    assert_eq!(t2.project_id, PROJECT);
    assert_eq!(t2.project_label, "coterm");
    assert_eq!(t2.display_name, "claude-local-main");
    assert_eq!(t2.canonical_state, PtyState::ApprovalRequired);
    assert_eq!(t2.display_state, AgentApiDisplayState::Approval);
    assert_eq!(t2.lifecycle_status, AgentApiLifecycleStatus::Running);
    assert_eq!(t2.source, PtyStateSource::Broker);
    assert!(t2.selected);
    assert_eq!(
        t2.scrollback_mode,
        Some(AgentApiScrollbackMode::AlternateScreen)
    );
    let value = serde_json::to_value(t2).unwrap();
    assert!(value.get("focused").is_none());
    for key in value.as_object().unwrap().keys() {
        assert!(!key.ends_with("scrollback") || key == "scrollbackMode");
        assert!(!key.to_lowercase().contains("transcript"));
        assert!(!key.to_lowercase().contains("content"));
        assert!(!key.to_lowercase().contains("command"));
        assert!(!key.to_lowercase().contains("text"));
    }
}

#[tokio::test]
async fn agent_orchestration_state_follows_pty_events_and_tracks_age() {
    let now = clock_at();
    let harness = boot(
        &now,
        vec![terminal(
            "t1",
            PtyState::Starting,
            "s",
            None,
            PtyStateSource::Process,
        )],
        vec![],
        None,
        None,
        None,
    )
    .await;
    assert_eq!(
        harness.service.get_world_state()[0].display_state,
        AgentApiDisplayState::Starting
    );
    let _ = settle;
}

#[tokio::test]
async fn agent_orchestration_state_follows_pty_events_synchronously_in_snapshot() {
    let now = clock_at();
    let bus = AppEventBus::default();
    let deps = AgentApiStateServiceDeps::new(
        bus.clone(),
        TerminalSource::with(vec![terminal(
            "t1",
            PtyState::Starting,
            "s",
            None,
            PtyStateSource::Process,
        )]),
        Arc::new(AttentionSource::default()),
        DockSource::new(None, vec!["t1".to_owned()]),
        Arc::new(Projects),
    )
    .with_clock({
        let now = Arc::clone(&now);
        move || now.load(Ordering::SeqCst)
    });
    let service = AgentApiStateService::new(deps);
    service.start().await;
    assert_eq!(
        service.get_world_state()[0].display_state,
        AgentApiDisplayState::Starting
    );
    bus.emit(
        EventChannel::PtyStateChanged,
        state_event("t1", PtyState::Running, PtyStateSource::Osc),
    );
    wait_for(|| service.get_world_state()[0].display_state == AgentApiDisplayState::Running).await;
    bus.emit(
        EventChannel::PtyStateChanged,
        state_event("t1", PtyState::WaitingInput, PtyStateSource::Broker),
    );
    wait_for(|| {
        let row = &service.get_world_state()[0];
        row.display_state == AgentApiDisplayState::WaitingInput
            && row.source == PtyStateSource::Broker
    })
    .await;
    assert!(service.get_world_state()[0].age_ms.abs() < 1.0);
    now.fetch_add(5_000, Ordering::SeqCst);
    assert_eq!(service.get_world_state()[0].age_ms, 5_000.0);
}

#[tokio::test]
async fn agent_orchestration_state_done_goes_idle_past_threshold_and_exit_is_terminal() {
    let now = clock_at();
    let bus = AppEventBus::default();
    let deps = AgentApiStateServiceDeps::new(
        bus.clone(),
        TerminalSource::with(vec![terminal(
            "t1",
            PtyState::Running,
            "s",
            None,
            PtyStateSource::Osc,
        )]),
        Arc::new(AttentionSource::default()),
        DockSource::new(None, vec!["t1".to_owned()]),
        Arc::new(Projects),
    )
    .with_clock({
        let now = Arc::clone(&now);
        move || now.load(Ordering::SeqCst)
    })
    .with_idle_threshold_ms(60_000);
    let service = AgentApiStateService::new(deps);
    service.start().await;
    bus.emit(
        EventChannel::PtyStateChanged,
        state_event("t1", PtyState::Done, PtyStateSource::Osc),
    );
    wait_for(|| service.get_world_state()[0].display_state == AgentApiDisplayState::Done).await;
    now.fetch_add(61_000, Ordering::SeqCst);
    assert_eq!(
        service.get_world_state()[0].display_state,
        AgentApiDisplayState::Idle
    );
    bus.emit(
        EventChannel::TerminalExit,
        json!({"terminalId": "t1", "projectId": PROJECT, "exitCode": 0}),
    );
    wait_for(|| service.get_world_state()[0].display_state == AgentApiDisplayState::Exited).await;
    let row = &service.get_world_state()[0];
    assert_eq!(row.lifecycle_status, AgentApiLifecycleStatus::Exited);
}

#[tokio::test]
async fn agent_orchestration_state_attention_id_clears_when_resolved() {
    let now = clock_at();
    let harness = boot(
        &now,
        vec![terminal(
            "t1",
            PtyState::ApprovalRequired,
            "s",
            None,
            PtyStateSource::Osc,
        )],
        vec![],
        None,
        None,
        None,
    )
    .await;
    harness.attention.file("t1", "n1");
    wait_for(|| {
        harness.service.get_world_state()[0]
            .attention_notification_id
            .as_deref()
            == Some("n1")
    })
    .await;
    harness.attention.resolve("n1");
    wait_for(|| {
        harness.service.get_world_state()[0]
            .attention_notification_id
            .is_none()
    })
    .await;
}

#[tokio::test]
async fn agent_orchestration_state_selection_follows_dock_layout_events() {
    let now = clock_at();
    let harness = boot(
        &now,
        vec![
            terminal("t1", PtyState::Running, "a", None, PtyStateSource::Osc),
            terminal("t2", PtyState::Running, "b", None, PtyStateSource::Osc),
        ],
        vec![],
        Some("t1".to_owned()),
        None,
        None,
    )
    .await;
    assert!(
        harness
            .service
            .get_world_state()
            .iter()
            .find(|s| s.terminal_id == "t1")
            .unwrap()
            .selected
    );
    harness.dock.emit(Some("t2".to_owned()), None);
    assert!(
        harness
            .service
            .get_world_state()
            .iter()
            .find(|s| s.terminal_id == "t2")
            .unwrap()
            .selected
    );
    assert!(
        !harness
            .service
            .get_world_state()
            .iter()
            .find(|s| s.terminal_id == "t1")
            .unwrap()
            .selected
    );
}

#[tokio::test]
async fn agent_orchestration_state_attention_order_is_approval_waiting_error_blocked() {
    let now = clock_at();
    let harness = boot(
        &now,
        vec![
            terminal(
                "t-blocked",
                PtyState::Blocked,
                "B",
                None,
                PtyStateSource::Osc,
            ),
            terminal("t-error", PtyState::Error, "E", None, PtyStateSource::Osc),
            terminal(
                "t-waiting",
                PtyState::WaitingInput,
                "W",
                None,
                PtyStateSource::Osc,
            ),
            terminal(
                "t-approval",
                PtyState::ApprovalRequired,
                "A",
                None,
                PtyStateSource::Osc,
            ),
            terminal(
                "t-running",
                PtyState::Running,
                "R",
                None,
                PtyStateSource::Osc,
            ),
        ],
        vec![],
        None,
        None,
        None,
    )
    .await;
    let order = harness
        .service
        .attention_ordered()
        .iter()
        .map(|s| s.terminal_id.clone())
        .collect::<Vec<_>>();
    assert_eq!(order, ["t-approval", "t-waiting", "t-error", "t-blocked"]);
}

#[tokio::test]
async fn agent_orchestration_state_coalesces_bursts_but_keeps_final_state() {
    let now = clock_at();
    let bus = AppEventBus::default();
    let deps = AgentApiStateServiceDeps::new(
        bus.clone(),
        TerminalSource::with(vec![terminal(
            "t1",
            PtyState::Starting,
            "s",
            None,
            PtyStateSource::Process,
        )]),
        Arc::new(AttentionSource::default()),
        DockSource::new(None, vec!["t1".to_owned()]),
        Arc::new(Projects),
    )
    .with_clock({
        let now = Arc::clone(&now);
        move || now.load(Ordering::SeqCst)
    });
    let service = AgentApiStateService::new(deps);
    service.start().await;
    let snapshots = Arc::new(Mutex::new(Vec::<String>::new()));
    let sink = Arc::clone(&snapshots);
    let subscription = service.subscribe_world(Arc::new(move |world| {
        sink.lock().unwrap().push(
            world
                .iter()
                .map(|s| format!("{:?}", s.canonical_state))
                .collect::<Vec<_>>()
                .join(","),
        );
    }));
    for _ in 0..50 {
        bus.emit(
            EventChannel::PtyStateChanged,
            state_event("t1", PtyState::Running, PtyStateSource::Osc),
        );
    }
    bus.emit(
        EventChannel::PtyStateChanged,
        state_event("t1", PtyState::Done, PtyStateSource::Osc),
    );
    wait_for(|| service.get_world_state()[0].canonical_state == PtyState::Done).await;
    tokio::time::sleep(Duration::from_millis(40)).await;
    let snapshots = snapshots.lock().unwrap().clone();
    assert!(!snapshots.is_empty());
    assert!(snapshots.len() < 10);
    assert_eq!(snapshots.last().unwrap(), "Done");
    subscription();
    service.dispose();
}

#[tokio::test]
async fn agent_orchestration_state_fast_intents_answer_from_snapshot_only() {
    let now = clock_at();
    let harness = boot(
        &now,
        vec![
            terminal(
                "t1",
                PtyState::Running,
                "codex-local-big",
                None,
                PtyStateSource::Osc,
            ),
            terminal(
                "t2",
                PtyState::ApprovalRequired,
                "claude-local-main",
                None,
                PtyStateSource::Broker,
            ),
        ],
        vec![],
        None,
        None,
        None,
    )
    .await;
    assert_eq!(
        harness
            .service
            .answer_fast_intent(AgentApiFastIntentKind::RunningCount, "zh-TW"),
        "目前有 1 個視窗在運行。"
    );
    let attention = harness
        .service
        .answer_fast_intent(AgentApiFastIntentKind::NeedsAttention, "zh-TW");
    assert!(attention.contains("1 個視窗需要您處理"));
    assert!(attention.contains("claude-local-main"));
    assert!(attention.contains("待批准"));
    let overview = harness
        .service
        .answer_fast_intent(AgentApiFastIntentKind::StatusOverview, "zh-TW");
    assert!(overview.contains("codex-local-big"));
    assert!(overview.contains("運行中"));
    let clean = harness
        .service
        .answer_fast_intent(AgentApiFastIntentKind::HasIssue, "zh-TW");
    assert!(clean.contains("1 個視窗需要您處理"));
}

#[tokio::test]
async fn agent_orchestration_state_answers_in_en_us() {
    let now = clock_at();
    let harness = boot(
        &now,
        vec![terminal(
            "t1",
            PtyState::Running,
            "s",
            None,
            PtyStateSource::Osc,
        )],
        vec![],
        None,
        None,
        None,
    )
    .await;
    assert_eq!(
        harness
            .service
            .answer_fast_intent(AgentApiFastIntentKind::RunningCount, "en-US"),
        "1 window(s) running."
    );
    assert_eq!(
        harness
            .service
            .answer_fast_intent(AgentApiFastIntentKind::NeedsAttention, "en-US"),
        "Nothing needs your attention right now."
    );
}

#[tokio::test]
async fn agent_orchestration_state_eight_pane_rollup_stays_fast() {
    let now = clock_at();
    let states = [
        PtyState::Running,
        PtyState::WaitingInput,
        PtyState::ApprovalRequired,
        PtyState::Blocked,
        PtyState::Error,
        PtyState::Done,
        PtyState::Starting,
        PtyState::Running,
    ];
    let terminals = (0..8)
        .map(|index| {
            terminal(
                &format!("pane-{index}"),
                states[index],
                &format!("pane-title-{index}"),
                Some(if index % 2 == 0 {
                    AgentApiScrollbackMode::Normal
                } else {
                    AgentApiScrollbackMode::AlternateScreen
                }),
                PtyStateSource::Osc,
            )
        })
        .collect::<Vec<_>>();
    let harness = boot(
        &now,
        terminals,
        vec![
            AgentApiAttentionRow {
                id: "n1".to_owned(),
                terminal_id: "pane-1".to_owned(),
            },
            AgentApiAttentionRow {
                id: "n2".to_owned(),
                terminal_id: "pane-2".to_owned(),
            },
        ],
        Some("pane-3".to_owned()),
        None,
        None,
    )
    .await;
    let mut samples = Vec::new();
    for _ in 0..200 {
        let start = Instant::now();
        harness.service.get_world_state();
        harness.service.attention_ordered();
        harness
            .service
            .answer_fast_intent(AgentApiFastIntentKind::StatusOverview, "zh-TW");
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(|a, b| a.partial_cmp(b).unwrap());
    let p95 = samples[(samples.len() as f64 * 0.95) as usize];
    assert!(p95 < 100.0, "p95 was {p95}ms");
    assert_eq!(harness.service.get_world_state().len(), 8);
    assert_eq!(
        harness
            .service
            .get_world_state()
            .iter()
            .filter(|s| s.attention_notification_id.is_some())
            .count(),
        2
    );
}

#[tokio::test]
async fn agent_orchestration_state_prunes_exited_sessions_that_lost_their_tile() {
    let now = clock_at();
    let bus = AppEventBus::default();
    let terminals = TerminalSource::with(vec![terminal(
        "t1",
        PtyState::Running,
        "s",
        None,
        PtyStateSource::Osc,
    )]);
    let dock = DockSource::new(Some("t1".to_owned()), vec!["t1".to_owned()]);
    let deps = AgentApiStateServiceDeps::new(
        bus.clone(),
        terminals.clone(),
        Arc::new(AttentionSource::default()),
        dock.clone(),
        Arc::new(Projects),
    )
    .with_clock({
        let now = Arc::clone(&now);
        move || now.load(Ordering::SeqCst)
    });
    let service = AgentApiStateService::new(deps);
    service.start().await;
    bus.emit(
        EventChannel::TerminalExit,
        json!({"terminalId": "t1", "projectId": PROJECT, "exitCode": 1}),
    );
    wait_for(|| service.get_world_state()[0].display_state == AgentApiDisplayState::Exited).await;
    // PtyManager deletes exited terminals from its dashboard snapshot.
    terminals.terminals.lock().unwrap().clear();
    // Still has a tile → the exited marker stays visible.
    assert_eq!(
        service.get_world_state()[0].display_state,
        AgentApiDisplayState::Exited
    );
    // Tile closed: terminalListChanged resync drops the dead entry.
    dock.emit(None, Some(vec![]));
    bus.emit(
        EventChannel::TerminalListChanged,
        json!({"projectId": PROJECT}),
    );
    wait_for(|| service.get_world_state().is_empty()).await;
    service.dispose();
}

// --- voice orchestrator fakes ----------------------------------------------

struct FakeWorld {
    sessions: Mutex<Vec<AgentApiSessionWorldState>>,
}

impl AgentApiVoiceWorldState for FakeWorld {
    fn get_world_state(&self) -> Vec<AgentApiSessionWorldState> {
        self.sessions.lock().unwrap().clone()
    }

    fn answer_fast_intent(&self, kind: AgentApiFastIntentKind, _locale: &'static str) -> String {
        format!("FAST:{}", kind.as_str())
    }
}

#[derive(Default)]
struct Calls {
    ask: Mutex<usize>,
    summarize: Mutex<usize>,
    sent: Mutex<Vec<AgentApiSendInput>>,
}

type AskFn = Arc<
    dyn Fn(
            String,
        )
            -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<String, String>> + Send>>
        + Send
        + Sync,
>;

struct FakeSupervisor {
    calls: Arc<Calls>,
    ask_impl: AskFn,
}

#[async_trait]
impl AgentApiVoiceSupervisorSurface for FakeSupervisor {
    async fn ask(&self, question: &str, _signal: AgentApiVoiceSignal) -> Result<String, String> {
        *self.calls.ask.lock().unwrap() += 1;
        (self.ask_impl)(question.to_owned()).await
    }

    async fn summarize_all_sessions(&self, _signal: AgentApiVoiceSignal) -> Result<String, String> {
        *self.calls.summarize.lock().unwrap() += 1;
        Ok("SUMMARY".to_owned())
    }
}

struct FakeSend {
    calls: Arc<Calls>,
}

impl AgentApiVoiceSend for FakeSend {
    fn send_to_session(&self, input: AgentApiSendInput) -> Result<(), String> {
        self.calls.sent.lock().unwrap().push(input);
        Ok(())
    }
}

fn session(overrides: impl FnOnce(&mut AgentApiSessionWorldState)) -> AgentApiSessionWorldState {
    let mut session = AgentApiSessionWorldState {
        terminal_id: "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa".to_owned(),
        project_id: "11111111-1111-4111-8111-111111111111".to_owned(),
        display_name: "alpha".to_owned(),
        project_label: "proj".to_owned(),
        agent_profile: Some("claude-local-big".to_owned()),
        canonical_state: PtyState::Running,
        lifecycle_status: AgentApiLifecycleStatus::Running,
        display_state: AgentApiDisplayState::Running,
        source: PtyStateSource::Process,
        attention_notification_id: None,
        last_transition_at: "2026-08-04T00:00:00.000Z".to_owned(),
        age_ms: 1000.0,
        selected: false,
        scrollback_mode: Some(AgentApiScrollbackMode::Normal),
    };
    overrides(&mut session);
    session
}

fn orchestrator(
    voice_agent: bool,
    sessions: Vec<AgentApiSessionWorldState>,
    pending: Option<Arc<PendingInteractionStore>>,
    ask_impl: Option<AskFn>,
) -> (AgentApiVoiceOrchestrator, Arc<Calls>) {
    let calls = Arc::new(Calls::default());
    let settings = AgentApiVoiceSettings {
        voice_agent,
        response_language: "zh-TW".to_owned(),
    };
    let mut deps = AgentApiVoiceOrchestratorDeps::new(
        Arc::new(FakeWorld {
            sessions: Mutex::new(sessions),
        }),
        pending.unwrap_or_else(|| Arc::new(PendingInteractionStore::new())),
        Arc::new(FakeSend {
            calls: Arc::clone(&calls),
        }),
        Arc::new(move || settings.clone()),
    );
    deps = deps.with_supervisor(Arc::new(FakeSupervisor {
        calls: Arc::clone(&calls),
        ask_impl: ask_impl.unwrap_or_else(|| {
            Arc::new(|utterance: String| Box::pin(async move { Ok(format!("SUP:{utterance}")) }))
        }),
    }));
    (AgentApiVoiceOrchestrator::new(deps), calls)
}

fn pending(id: &str, terminal_id: &str) -> AgentApiPendingInteraction {
    AgentApiPendingInteraction {
        id: id.to_owned(),
        terminal_id: terminal_id.to_owned(),
        native_session_id: None,
        turn_id: None,
        interaction_type: AgentApiPendingInteractionType::Question,
        prompt: "Answer?".to_owned(),
        options: Vec::new(),
        source: AgentApiSemanticSource::ProviderEvent,
        created_at: "2026-08-15T00:00:00.000Z".to_owned(),
    }
}

// --- voice orchestrator tests ----------------------------------------------

#[tokio::test]
async fn agent_orchestration_voice_fast_never_touches_supervisor_on_or_off() {
    for voice_agent in [true, false] {
        let (orchestrator, calls) = orchestrator(voice_agent, vec![], None, None);
        let result = orchestrator
            .turn("現在有幾個視窗在運行？")
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result.source, AgentApiVoiceTurnSource::Fast);
        assert_eq!(result.text, "FAST:running-count");
        assert_eq!(*calls.ask.lock().unwrap(), 0);
        assert_eq!(*calls.summarize.lock().unwrap(), 0);
        assert!(calls.sent.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn agent_orchestration_voice_degrades_deep_paths_when_flag_off() {
    let (orchestrator, calls) = orchestrator(false, vec![session(|_| {})], None, None);
    let deep = orchestrator
        .turn("幫我分析為什麼 build 壞了")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(deep.source, AgentApiVoiceTurnSource::Supervisor);
    assert!(deep.text.contains("關閉"));
    let summary = orchestrator
        .turn("幫我摘要每個視窗")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(summary.source, AgentApiVoiceTurnSource::Summary);
    let relay = orchestrator
        .turn("幫我跟alpha視窗說 git status")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(relay.source, AgentApiVoiceTurnSource::Relay);
    assert!(relay.text.contains("關閉"));
    assert_eq!(*calls.ask.lock().unwrap(), 0);
    assert_eq!(*calls.summarize.lock().unwrap(), 0);
    assert!(calls.sent.lock().unwrap().is_empty());
}

#[tokio::test]
async fn agent_orchestration_voice_rejects_empty_and_oversized_utterances() {
    let (orchestrator, _) = orchestrator(true, vec![], None, None);
    assert!(matches!(
        orchestrator.turn("   ").await,
        Err(AgentApiVoiceError(_))
    ));
    assert!(matches!(
        orchestrator.turn(&"字".repeat(2_001)).await,
        Err(AgentApiVoiceError(_))
    ));
}

#[tokio::test]
async fn agent_orchestration_voice_summary_and_relay_parsers_are_conservative() {
    assert!(detect_summary_intent("幫我摘要每個視窗"));
    assert!(detect_summary_intent("summarize all windows"));
    assert!(!detect_summary_intent("摘要"));
    assert!(!detect_summary_intent("summarize this window"));

    let parsed = parse_relay_intent("幫我跟alpha視窗說 git status").unwrap();
    assert_eq!(parsed.target, "alpha");
    assert_eq!(parsed.message, "git status");
    let parsed = parse_relay_intent("幫我跟alpha說 跑測試，並送出").unwrap();
    assert_eq!(parsed.message, "跑測試");
    let parsed = parse_relay_intent("tell the build window to say deploy done").unwrap();
    assert_eq!(parsed.target, "build");
    assert_eq!(parsed.message, "deploy done");
    let parsed = parse_relay_intent("幫我跟這個視窗說 pwd").unwrap();
    assert_eq!(parsed.target, "__selected__");
    assert!(parse_relay_intent("今天天氣如何").is_none());
}

#[tokio::test]
async fn agent_orchestration_voice_summary_uses_supervisor_synthesis() {
    let (orchestrator, calls) = orchestrator(true, vec![], None, None);
    let result = orchestrator
        .turn("幫我摘要每個視窗")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.source, AgentApiVoiceTurnSource::Summary);
    assert_eq!(result.text, "SUMMARY");
    assert_eq!(*calls.summarize.lock().unwrap(), 1);
    assert_eq!(*calls.ask.lock().unwrap(), 0);
}

#[tokio::test]
async fn agent_orchestration_voice_unique_target_relays_atomically() {
    let (orchestrator, calls) = orchestrator(
        true,
        vec![session(|s| {
            s.terminal_id = "tid-1".to_owned();
            s.display_name = "alpha".to_owned();
        })],
        None,
        None,
    );
    let result = orchestrator
        .turn("幫我跟alpha視窗說 git status")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.source, AgentApiVoiceTurnSource::Relay);
    assert_eq!(result.target_terminal_id.as_deref(), Some("tid-1"));
    let sent = calls.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].terminal_id, "tid-1");
    assert_eq!(sent[0].message, "git status");
    assert_eq!(sent[0].client_mutation_id.len(), 36);
}

#[tokio::test]
async fn agent_orchestration_voice_ambiguous_target_becomes_clarification() {
    let (orchestrator, calls) = orchestrator(
        true,
        vec![
            session(|s| {
                s.terminal_id = "tid-1".to_owned();
                s.display_name = "alpha".to_owned();
            }),
            session(|s| {
                s.terminal_id = "tid-2".to_owned();
                s.display_name = "alpha".to_owned();
            }),
        ],
        None,
        None,
    );
    let result = orchestrator
        .turn("幫我跟alpha視窗說 hi")
        .await
        .unwrap()
        .unwrap();
    assert!(calls.sent.lock().unwrap().is_empty());
    assert_eq!(result.clarification.unwrap().candidates.len(), 2);
    assert!(result.text.contains("2 個視窗"));
}

#[tokio::test]
async fn agent_orchestration_voice_missing_and_selected_targets() {
    let (orchestrator, calls) = orchestrator(
        true,
        vec![session(|s| {
            s.terminal_id = "tid-9".to_owned();
            s.display_name = "beta".to_owned();
            s.selected = true;
        })],
        None,
        None,
    );
    let missing = orchestrator
        .turn("幫我跟ghost視窗說 hi")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(missing.target_title.as_deref(), Some("ghost"));
    assert!(calls.sent.lock().unwrap().is_empty());
    let selected = orchestrator
        .turn("幫我跟這個視窗說 hi")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(calls.sent.lock().unwrap().len(), 1);
    assert_eq!(calls.sent.lock().unwrap()[0].terminal_id, "tid-9");
    assert_eq!(selected.target_terminal_id.as_deref(), Some("tid-9"));
}

#[tokio::test]
async fn agent_orchestration_voice_contextual_reply_detection() {
    assert!(is_contextual_pending_reply("2"));
    assert!(is_contextual_pending_reply("好"));
    assert!(is_contextual_pending_reply("繼續"));
    assert!(!is_contextual_pending_reply("幫我分析第二個方案的風險"));
}

#[tokio::test]
async fn agent_orchestration_voice_unique_pending_reply_routes_to_origin() {
    let pending_store = Arc::new(PendingInteractionStore::new());
    pending_store.set(pending("p-1", "tid-1"));
    let (orchestrator, calls) = orchestrator(
        true,
        vec![session(|s| {
            s.terminal_id = "tid-1".to_owned();
            s.display_name = "alpha".to_owned();
            s.display_state = AgentApiDisplayState::WaitingInput;
        })],
        Some(pending_store),
        None,
    );
    let result = orchestrator.turn("2").await.unwrap().unwrap();
    assert_eq!(result.source, AgentApiVoiceTurnSource::Relay);
    assert_eq!(result.target_terminal_id.as_deref(), Some("tid-1"));
    let sent = calls.sent.lock().unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].terminal_id, "tid-1");
    assert_eq!(sent[0].message, "2");
}

#[tokio::test]
async fn agent_orchestration_voice_two_pending_ask_which_window() {
    let pending_store = Arc::new(PendingInteractionStore::new());
    pending_store.set(pending("p-1", "tid-1"));
    pending_store.set(pending("p-2", "tid-2"));
    let (orchestrator, calls) = orchestrator(
        true,
        vec![
            session(|s| {
                s.terminal_id = "tid-1".to_owned();
                s.display_name = "alpha".to_owned();
            }),
            session(|s| {
                s.terminal_id = "tid-2".to_owned();
                s.display_name = "beta".to_owned();
            }),
        ],
        Some(pending_store),
        None,
    );
    let result = orchestrator.turn("好").await.unwrap().unwrap();
    assert!(calls.sent.lock().unwrap().is_empty());
    assert_eq!(result.clarification.unwrap().candidates.len(), 2);
    assert!(result.text.contains("2 個視窗"));
}

#[tokio::test]
async fn agent_orchestration_voice_resolved_pending_cannot_get_stale_reply() {
    let pending_store = Arc::new(PendingInteractionStore::new());
    pending_store.set(pending("p-1", "tid-1"));
    pending_store.resolve("p-1");
    let (orchestrator, calls) = orchestrator(
        true,
        vec![session(|s| {
            s.terminal_id = "tid-1".to_owned();
            s.display_name = "alpha".to_owned();
        })],
        Some(pending_store),
        None,
    );
    let result = orchestrator.turn("2").await.unwrap().unwrap();
    assert!(calls.sent.lock().unwrap().is_empty());
    assert_eq!(result.source, AgentApiVoiceTurnSource::Supervisor);
}

#[tokio::test]
async fn agent_orchestration_voice_interrupt_discards_late_output() {
    let notify = Arc::new(Notify::new());
    let answer = Arc::new(Mutex::new(None::<String>));
    let (orchestrator, _) = {
        let notify = Arc::clone(&notify);
        let answer = Arc::clone(&answer);
        let ask: AskFn = Arc::new(move |_utterance| {
            let notify = Arc::clone(&notify);
            let answer = Arc::clone(&answer);
            Box::pin(async move {
                notify.notified().await;
                Ok(answer.lock().unwrap().clone().unwrap_or_default())
            })
        });
        orchestrator(true, vec![], None, Some(ask))
    };
    let orchestrator = Arc::new(orchestrator);
    let pending = {
        let orchestrator = Arc::clone(&orchestrator);
        tokio::spawn(async move { orchestrator.turn("分析這段 log").await.unwrap() })
    };
    // Let the turn reach the supervisor await.
    tokio::time::sleep(Duration::from_millis(20)).await;
    let interrupted = orchestrator.interrupt();
    assert!(interrupted.aborted);
    *answer.lock().unwrap() = Some("遲到的答案".to_owned());
    notify.notify_waiters();
    assert!(pending.await.unwrap().is_none());
}

#[tokio::test]
async fn agent_orchestration_voice_each_turn_supersedes_the_previous_epoch() {
    let (orchestrator, _) = orchestrator(true, vec![], None, None);
    let first = orchestrator.turn("幾個在運行？").await.unwrap().unwrap();
    let second = orchestrator.turn("幾個在運行？").await.unwrap().unwrap();
    assert!(first.epoch < second.epoch);
    assert_eq!(orchestrator.get_epoch(), second.epoch);
}

#[tokio::test]
async fn agent_orchestration_voice_answers_are_egress_redacted() {
    let secret = "gsk_ABCDEFGHIJKL123456";
    let ask: AskFn =
        Arc::new(move |_| Box::pin(async move { Ok(format!("金鑰是 {secret}，別外洩")) }));
    let (orchestrator, _) = orchestrator(true, vec![], None, Some(ask));
    let result = orchestrator.turn("分析一下這個").await.unwrap().unwrap();
    assert!(!result.text.contains(secret));
    assert!(result.text.contains("別外洩"));
}

#[tokio::test]
async fn agent_orchestration_voice_supervisor_failure_becomes_redacted_answer() {
    let ask: AskFn = Arc::new(|_| {
        Box::pin(async move { Err("proxy exploded gsk_ABCDEFGHIJKL123456".to_owned()) })
    });
    let (orchestrator, _) = orchestrator(true, vec![], None, Some(ask));
    let result = orchestrator.turn("隨便問點什麼").await.unwrap().unwrap();
    assert_eq!(result.source, AgentApiVoiceTurnSource::Supervisor);
    assert!(result.text.contains("暫時無法回應"));
    assert!(!result.text.contains("gsk_ABCDEFGHIJKL123456"));
}

#[tokio::test]
async fn agent_orchestration_voice_history_is_bounded_memory_only_and_redacted() {
    let secret = "gsk_ZZZZZZZZZZZZ999999";
    let (orchestrator, _) = orchestrator(true, vec![], None, None);
    let utterance = format!("第 X 輪，key {secret}");
    for index in 0..AGENTAPI_VOICE_HISTORY_MAX_TURNS + 4 {
        let text = utterance.replace('X', &index.to_string());
        orchestrator.turn(&text).await.unwrap();
    }
    let history = orchestrator.recent_turn_history();
    assert_eq!(history.len(), AGENTAPI_VOICE_HISTORY_MAX_TURNS);
    const _: () = assert!(AGENTAPI_VOICE_HISTORY_MAX_TURNS <= 8);
    for entry in history {
        assert!(!entry.utterance.contains(secret));
    }
}

#[test]
fn agent_orchestration_target_query_validation_matches_schema() {
    assert!(AgentApiTargetQuery::default().validate().is_err());
    assert!(
        AgentApiTargetQuery::terminal_id("not-a-uuid")
            .validate()
            .is_err()
    );
    assert!(AgentApiTargetQuery::title("  ").validate().is_err());
    let query = AgentApiTargetQuery::title("  alpha  ").validate().unwrap();
    assert_eq!(query.title.as_deref(), Some("alpha"));
    let resolution = resolve_agent_api_target(&query, &[session(|_| {})]);
    assert!(matches!(resolution, AgentApiTargetResolution::Ok(_)));
    assert!(matches!(
        resolve_agent_api_target(&query, &[]),
        AgentApiTargetResolution::NotFound
    ));
}

#[test]
fn agent_orchestration_classifier_covers_the_four_fast_intents() {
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
