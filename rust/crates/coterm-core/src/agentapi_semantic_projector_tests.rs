use std::{
    collections::VecDeque,
    future::Future,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
};

use coterm_contracts::dto::{
    AgentApiDisplayState, AgentApiLifecycleStatus, AgentApiScrollbackMode, AgentApiSemanticSource,
    AgentApiSemanticTurnStatus, AgentApiSessionWorldState, EventType, NormalizedEvent, PtyState,
    PtyStateChangedPayload, PtyStateSource,
};
use serde_json::{Map, Value, json};
use tokio::sync::oneshot;

use crate::{
    AppEventBus, PendingInteractionStore, SessionSemanticStore,
    agentapi_semantic_projector::{
        AgentSemanticProjector, AgentSemanticProjectorHost, AgentSemanticSubscription,
        AgentSemanticTranscript, AgentSemanticTranscriptMessage, AgentSemanticTranscriptProvider,
        SemanticTranscriptRole, SemanticTurnSummaryKind, identity_from_agent_profile,
        interaction_from_provider_event,
    },
};

const TERMINAL: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
const NOW_MS: f64 = 1_786_755_610_000.0;
const AT: &str = "2026-08-15T01:00:05.000Z";

fn world(display_state: AgentApiDisplayState) -> AgentApiSessionWorldState {
    AgentApiSessionWorldState {
        terminal_id: TERMINAL.to_owned(),
        project_id: "11111111-1111-4111-8111-111111111111".to_owned(),
        display_name: "Codex Kimi".to_owned(),
        project_label: "coterm".to_owned(),
        agent_profile: Some("codex-local-max".to_owned()),
        canonical_state: PtyState::Running,
        lifecycle_status: AgentApiLifecycleStatus::Running,
        display_state,
        source: PtyStateSource::Process,
        attention_notification_id: None,
        last_transition_at: "2026-08-15T01:00:00.000Z".to_owned(),
        age_ms: 0.0,
        selected: true,
        scrollback_mode: Some(AgentApiScrollbackMode::Normal),
    }
}

fn event(event_type: EventType, payload: Value) -> NormalizedEvent {
    NormalizedEvent {
        id: "33333333-3333-4333-8333-833333333333".to_owned(),
        conversation_id: "44444444-4444-4444-8444-444444444444".to_owned(),
        turn_id: "22222222-2222-4222-8222-822222222222".to_owned(),
        provider_session_id: Some("55555555-5555-4555-8555-555555555555".to_owned()),
        turn_group_id: None,
        event_type,
        created_at: AT.to_owned(),
        sequence: 1,
        summary: "provider summary".to_owned(),
        payload: payload.as_object().cloned().unwrap_or_else(Map::new),
    }
}

fn assistant(text: &str, kind: SemanticTurnSummaryKind) -> AgentSemanticTranscriptMessage {
    AgentSemanticTranscriptMessage {
        role: SemanticTranscriptRole::Assistant,
        kind,
        text: text.to_owned(),
        timestamp: Some("2026-08-15T01:00:08.000Z".to_owned()),
        model: Some("k3".to_owned()),
    }
}

#[derive(Default)]
struct FixtureHost {
    world: Mutex<Vec<AgentApiSessionWorldState>>,
    transcripts: Mutex<VecDeque<AgentSemanticTranscript>>,
    deferred: Mutex<Option<oneshot::Receiver<AgentSemanticTranscript>>>,
    screen: Mutex<String>,
    transcript_calls: AtomicUsize,
}

impl AgentSemanticProjectorHost for FixtureHost {
    fn get_world_state(&self) -> Vec<AgentApiSessionWorldState> {
        self.world.lock().unwrap().clone()
    }

    fn on_world_changed(
        &self,
        _listener: crate::agentapi_semantic_projector::AgentSemanticWorldListener,
    ) -> AgentSemanticSubscription {
        Box::new(|| {})
    }

    fn get_transcript(
        &self,
        _terminal_id: &str,
    ) -> Pin<Box<dyn Future<Output = Result<AgentSemanticTranscript, ()>> + Send + '_>> {
        self.transcript_calls.fetch_add(1, Ordering::SeqCst);
        if let Some(receiver) = self.deferred.lock().unwrap().take() {
            return Box::pin(async move { receiver.await.map_err(|_| ()) });
        }
        let transcript = self
            .transcripts
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| AgentSemanticTranscript {
                provider: AgentSemanticTranscriptProvider::Codex,
                resolved: true,
                updated_at: Some("2026-08-15T01:00:06.000Z".to_owned()),
                messages: Vec::new(),
            });
        Box::pin(async move { Ok(transcript) })
    }

    fn get_screen_text(&self, _terminal_id: &str) -> Option<String> {
        Some(self.screen.lock().unwrap().clone())
    }
}

struct Fixture {
    host: Arc<FixtureHost>,
    events: AppEventBus,
    semantic: Arc<SessionSemanticStore>,
    pending: Arc<PendingInteractionStore>,
    projector: Arc<AgentSemanticProjector>,
}

fn fixture(display_state: AgentApiDisplayState) -> Fixture {
    let host = Arc::new(FixtureHost::default());
    *host.world.lock().unwrap() = vec![world(display_state)];
    let events = AppEventBus::default();
    let semantic = Arc::new(SessionSemanticStore::with_clock(|| NOW_MS));
    let pending = Arc::new(PendingInteractionStore::new());
    let projector = AgentSemanticProjector::new(
        host.clone(),
        events.clone(),
        semantic.clone(),
        pending.clone(),
        || NOW_MS,
    );
    projector.start();
    Fixture {
        host,
        events,
        semantic,
        pending,
        projector,
    }
}

#[test]
fn agentapi_semantic_projector_identity_keeps_harness_and_backend_separate() {
    let codex = identity_from_agent_profile(Some("codex-local-max"));
    assert_eq!(
        codex.harness,
        coterm_contracts::dto::AgentApiHarness::CodexCli
    );
    assert_eq!(codex.backend, coterm_contracts::dto::AgentApiBackend::Glm);
    assert_eq!(
        identity_from_agent_profile(Some("claude-local-long2")).backend,
        coterm_contracts::dto::AgentApiBackend::Qwen
    );
    assert_eq!(
        identity_from_agent_profile(Some("codex-official")).backend,
        coterm_contracts::dto::AgentApiBackend::Openai
    );
    assert_eq!(
        identity_from_agent_profile(Some("claude-official")).backend,
        coterm_contracts::dto::AgentApiBackend::Anthropic
    );
}

#[tokio::test]
async fn agentapi_semantic_projector_provider_events_project_final_and_pending() {
    let fixture = fixture(AgentApiDisplayState::Running);
    fixture.events.emit(
        crate::EventChannel::Stream,
        serde_json::to_value(event(
            EventType::AssistantFinal,
            json!({"terminalId":TERMINAL,"text":"Adapter 已建立。318 tests passed.","profileId":"codex-official","model":"k3"}),
        ))
        .unwrap(),
    );
    tokio::task::yield_now().await;
    let state = fixture.semantic.get(TERMINAL).unwrap();
    assert_eq!(
        state.last_turn.status,
        Some(AgentApiSemanticTurnStatus::Completed)
    );
    assert_eq!(state.last_turn.summary.as_deref(), Some("Adapter 已建立。"));
    assert_eq!(
        state.last_turn.final_text.as_deref(),
        Some("Adapter 已建立。318 tests passed.")
    );
    assert_eq!(
        state.last_turn.source,
        Some(AgentApiSemanticSource::ProviderEvent)
    );
    assert_eq!(
        state.identity.backend,
        coterm_contracts::dto::AgentApiBackend::Openai
    );

    fixture.projector.on_provider_event(&event(
        EventType::UserInputRequested,
        json!({
            "terminalId":TERMINAL,
            "requestId":"req-1",
            "questions":[{"question":"請選方案","options":[
                {"label":"方案一","description":"A"},{"label":"方案二","description":"B"}
            ]}]
        }),
    ));
    let interaction = fixture.pending.get_by_terminal(TERMINAL).unwrap();
    assert_eq!(interaction.id, "req-1");
    assert_eq!(interaction.prompt, "請選方案");
    assert_eq!(interaction.options.len(), 2);
    assert_eq!(interaction.options[0].description.as_deref(), Some("A"));
    fixture.projector.on_provider_event(&event(
        EventType::UserInputResolved,
        json!({"terminalId":TERMINAL,"requestId":"req-1"}),
    ));
    assert!(fixture.pending.get_by_terminal(TERMINAL).is_none());
    assert!(
        fixture
            .semantic
            .get(TERMINAL)
            .unwrap()
            .pending_interaction
            .is_none()
    );
    assert!(
        interaction.native_session_id
            == Some(Some("55555555-5555-4555-8555-555555555555".to_owned()))
    );
    fixture.projector.dispose();
}

#[tokio::test]
async fn agentapi_semantic_projector_transcript_turn_summary_and_message_both_work() {
    let fixture = fixture(AgentApiDisplayState::Done);
    fixture
        .host
        .transcripts
        .lock()
        .unwrap()
        .push_back(AgentSemanticTranscript {
            provider: AgentSemanticTranscriptProvider::Codex,
            resolved: true,
            updated_at: None,
            messages: vec![assistant(
                "Voice routing 完成。",
                SemanticTurnSummaryKind::TurnSummary,
            )],
        });
    fixture.projector.refresh_transcript(TERMINAL).await;
    let first = fixture.semantic.get(TERMINAL).unwrap();
    assert_eq!(
        first.last_turn.summary.as_deref(),
        Some("Voice routing 完成。")
    );
    assert_eq!(
        first.last_turn.source,
        Some(AgentApiSemanticSource::NativeTranscript)
    );
    assert_eq!(first.identity.model.as_deref(), Some("k3"));

    fixture
        .host
        .transcripts
        .lock()
        .unwrap()
        .push_back(AgentSemanticTranscript {
            provider: AgentSemanticTranscriptProvider::Codex,
            resolved: true,
            updated_at: None,
            messages: vec![assistant(
                "No recap; final answer still available",
                SemanticTurnSummaryKind::Message,
            )],
        });
    fixture.projector.refresh_transcript(TERMINAL).await;
    assert_eq!(
        fixture
            .semantic
            .get(TERMINAL)
            .unwrap()
            .last_turn
            .final_text
            .as_deref(),
        Some("No recap; final answer still available")
    );
    fixture.projector.dispose();
}

#[tokio::test]
async fn agentapi_semantic_projector_screen_fallback_obeys_transcript_resolution() {
    let resolved = fixture(AgentApiDisplayState::Running);
    resolved.host.world.lock().unwrap()[0].agent_profile = Some("claude-team".to_owned());
    *resolved.host.screen.lock().unwrap() =
        "Opus 5.5 | .../workspace | 69k/1000k (7%) | proxy ▸▸ bypass permissions on\n● main"
            .to_owned();
    resolved
        .host
        .transcripts
        .lock()
        .unwrap()
        .push_back(AgentSemanticTranscript {
            provider: AgentSemanticTranscriptProvider::Claude,
            resolved: true,
            updated_at: None,
            messages: Vec::new(),
        });
    resolved.projector.refresh_transcript(TERMINAL).await;
    let state = resolved.semantic.get(TERMINAL).unwrap();
    assert!(state.task.summary.is_none());
    assert!(state.last_turn.summary.is_none());
    resolved.projector.dispose();

    let pending = fixture(AgentApiDisplayState::Running);
    *pending.host.screen.lock().unwrap() =
        "Refactoring the pane header summary pipeline".to_owned();
    pending
        .host
        .transcripts
        .lock()
        .unwrap()
        .push_back(AgentSemanticTranscript {
            provider: AgentSemanticTranscriptProvider::Claude,
            resolved: false,
            updated_at: None,
            messages: Vec::new(),
        });
    pending.projector.refresh_transcript(TERMINAL).await;
    let state = pending.semantic.get(TERMINAL).unwrap();
    assert_eq!(
        state.task.summary.as_deref(),
        Some("Refactoring the pane header summary pipeline")
    );
    assert_eq!(state.task.confidence, 0.45);
    pending.projector.dispose();
}

#[tokio::test]
async fn agentapi_semantic_projector_stale_refresh_and_pty_fallback_are_safe() {
    let stale = fixture(AgentApiDisplayState::Running);
    let (sender, receiver) = oneshot::channel();
    *stale.host.deferred.lock().unwrap() = Some(receiver);
    let projector = stale.projector.clone();
    let refresh = tokio::spawn(async move { projector.refresh_transcript(TERMINAL).await });
    tokio::task::yield_now().await;
    stale.events.emit(
        crate::EventChannel::TerminalExit,
        json!({"terminalId":TERMINAL,"projectId":"p","exitCode":0}),
    );
    tokio::task::yield_now().await;
    sender
        .send(AgentSemanticTranscript {
            provider: AgentSemanticTranscriptProvider::Codex,
            resolved: true,
            updated_at: None,
            messages: vec![assistant("stale", SemanticTurnSummaryKind::Message)],
        })
        .unwrap();
    refresh.await.unwrap();
    assert!(stale.semantic.get(TERMINAL).is_none());
    assert_eq!(stale.host.transcript_calls.load(Ordering::SeqCst), 1);

    let waiting = fixture(AgentApiDisplayState::WaitingInput);
    waiting
        .host
        .transcripts
        .lock()
        .unwrap()
        .push_back(AgentSemanticTranscript {
            provider: AgentSemanticTranscriptProvider::Unknown,
            resolved: false,
            updated_at: None,
            messages: Vec::new(),
        });
    waiting
        .projector
        .on_pty_state_changed(&PtyStateChangedPayload {
            terminal_id: TERMINAL.to_owned(),
            project_id: "p".to_owned(),
            state: PtyState::WaitingInput,
            previous_state: Some(PtyState::Running),
            source: PtyStateSource::Screen,
        })
        .await;
    let interaction = waiting.pending.get_by_terminal(TERMINAL).unwrap();
    assert_eq!(interaction.source, AgentApiSemanticSource::AgentDetector);
    assert_eq!(
        interaction.prompt,
        "This session is waiting for your input."
    );
    stale.projector.dispose();
    waiting.projector.dispose();
}

#[tokio::test]
async fn agentapi_semantic_projector_agy_is_a_resolved_native_transcript_provider() {
    let fixture = fixture(AgentApiDisplayState::Running);
    fixture.host.world.lock().unwrap()[0].agent_profile = Some("agy-gemini".to_owned());
    *fixture.host.screen.lock().unwrap() = "screen fallback must stay suppressed".to_owned();
    fixture
        .host
        .transcripts
        .lock()
        .unwrap()
        .push_back(AgentSemanticTranscript {
            provider: AgentSemanticTranscriptProvider::Agy,
            resolved: true,
            updated_at: None,
            messages: Vec::new(),
        });

    fixture.projector.refresh_transcript(TERMINAL).await;

    let state = fixture.semantic.get(TERMINAL).unwrap();
    assert!(state.task.summary.is_none());
    assert!(state.last_turn.summary.is_none());
    fixture.projector.dispose();
}

#[test]
fn agentapi_semantic_projector_provider_approval_never_invents_choices() {
    let interaction = interaction_from_provider_event(
        &event(
            EventType::ApprovalRequested,
            json!({"terminalId":TERMINAL,"requestId":"a1","reason":"Run tests?"}),
        ),
        true,
    );
    assert_eq!(interaction.id, "a1");
    assert_eq!(interaction.prompt, "Run tests?");
    assert!(interaction.options.is_empty());
}
