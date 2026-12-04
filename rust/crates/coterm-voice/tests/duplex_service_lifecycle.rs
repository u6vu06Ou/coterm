use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use coterm_contracts::dto::{
    AgentApiVoiceTurnResult, AgentApiVoiceTurnSource, VoiceSessionRecord, VoiceTurnRole,
};
use coterm_storage::Repository;
use coterm_voice::duplex_service::{
    LiveVoiceDuplexRuntime, LiveVoiceDuplexService, LiveVoiceDuplexServiceDeps,
    LiveVoiceDuplexSettings, LiveVoiceDuplexSettingsPort, LiveVoiceProvider,
    LiveVoiceRuntimeFactory, LiveVoiceRuntimeRequest, LiveVoiceSttPreflight, LiveVoiceTokenIssuer,
};
use coterm_voice::live_control::{
    PersistentVoiceAgent, PersistentVoiceSessionController, StartPersistentVoiceSessionInput,
};
use coterm_voice::livekit_token::{IssueLiveVoiceTokenInput, LiveVoiceTokenError};
use coterm_voice::worker_process::LiveVoiceRuntimeState;
use coterm_voice::worker_protocol::{LiveVoiceWorkerCommand, LiveVoiceWorkerEvent, StageKind};
use tokio::time::{Duration, timeout};

struct Agent {
    turns: AtomicUsize,
}

#[async_trait]
impl PersistentVoiceAgent for Agent {
    async fn turn(&self, _utterance: &str) -> Result<Option<AgentApiVoiceTurnResult>, String> {
        self.turns.fetch_add(1, Ordering::SeqCst);
        Ok(Some(AgentApiVoiceTurnResult {
            epoch: 1,
            text: "回覆：今天天氣".to_owned(),
            source: AgentApiVoiceTurnSource::Fast,
            spoken: true,
            target_terminal_id: None,
            target_title: None,
            clarification: None,
        }))
    }

    fn interrupt(&self) {}
}

#[derive(Default)]
struct Settings {
    value: Mutex<LiveVoiceDuplexSettings>,
    saves: AtomicUsize,
}

#[async_trait]
impl LiveVoiceDuplexSettingsPort for Settings {
    async fn load(&self) -> Result<LiveVoiceDuplexSettings, String> {
        Ok(self.value.lock().expect("settings").clone())
    }

    async fn save(
        &self,
        settings: LiveVoiceDuplexSettings,
    ) -> Result<LiveVoiceDuplexSettings, String> {
        self.saves.fetch_add(1, Ordering::SeqCst);
        *self.value.lock().expect("settings") = settings.clone();
        Ok(settings)
    }
}

struct Preflight {
    reachable: AtomicBool,
    calls: AtomicUsize,
}

#[async_trait]
impl LiveVoiceSttPreflight for Preflight {
    async fn reachable(&self, _stt_url: &str) -> Result<bool, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(self.reachable.load(Ordering::SeqCst))
    }
}

struct Runtime {
    outcome: LiveVoiceRuntimeState,
    request: LiveVoiceRuntimeRequest,
    sent: Mutex<Vec<LiveVoiceWorkerCommand>>,
    stops: AtomicUsize,
}

impl Runtime {
    fn emit(&self, event: LiveVoiceWorkerEvent) {
        (self.request.on_event)(event);
    }

    fn crash(&self) {
        (self.request.on_state_changed)(
            LiveVoiceRuntimeState::Degraded,
            Some("worker ended".to_owned()),
        );
    }
}

#[async_trait]
impl LiveVoiceDuplexRuntime for Runtime {
    async fn start(&self) -> LiveVoiceRuntimeState {
        self.outcome
    }

    async fn stop(&self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }

    async fn send(&self, command: LiveVoiceWorkerCommand) -> bool {
        self.sent.lock().expect("commands").push(command);
        true
    }
}

#[derive(Default)]
struct Factory {
    runtimes: Mutex<Vec<Arc<Runtime>>>,
    healthy: AtomicBool,
}

impl Factory {
    fn last(&self) -> Arc<Runtime> {
        self.runtimes
            .lock()
            .expect("runtimes")
            .last()
            .expect("runtime")
            .clone()
    }
}

#[async_trait]
impl LiveVoiceRuntimeFactory for Factory {
    async fn create(
        &self,
        request: LiveVoiceRuntimeRequest,
    ) -> Result<Arc<dyn LiveVoiceDuplexRuntime>, String> {
        let runtime = Arc::new(Runtime {
            outcome: if self.healthy.load(Ordering::SeqCst) {
                LiveVoiceRuntimeState::Ready
            } else {
                LiveVoiceRuntimeState::Degraded
            },
            request,
            sent: Mutex::new(Vec::new()),
            stops: AtomicUsize::new(0),
        });
        self.runtimes
            .lock()
            .expect("runtimes")
            .push(runtime.clone());
        Ok(runtime)
    }
}

struct FailingTokenIssuer;

impl LiveVoiceTokenIssuer for FailingTokenIssuer {
    fn issue(&self, _input: IssueLiveVoiceTokenInput) -> Result<String, LiveVoiceTokenError> {
        Err(LiveVoiceTokenError::InvalidLifetime)
    }
}

struct Harness {
    service: LiveVoiceDuplexService,
    controller: Arc<PersistentVoiceSessionController>,
    settings: Arc<Settings>,
    preflight: Arc<Preflight>,
    factory: Arc<Factory>,
    agent: Arc<Agent>,
}

fn base_settings() -> LiveVoiceDuplexSettings {
    LiveVoiceDuplexSettings {
        stt_url: "http://10.0.0.1:8765".to_owned(),
        ..LiveVoiceDuplexSettings::default()
    }
}

fn harness(settings: LiveVoiceDuplexSettings) -> Harness {
    let repository = Arc::new(Mutex::new(
        Repository::open_in_memory().expect("repository"),
    ));
    let agent = Arc::new(Agent {
        turns: AtomicUsize::new(0),
    });
    let controller = Arc::new(PersistentVoiceSessionController::new(
        repository,
        agent.clone(),
    ));
    let settings = Arc::new(Settings {
        value: Mutex::new(settings),
        saves: AtomicUsize::new(0),
    });
    let preflight = Arc::new(Preflight {
        reachable: AtomicBool::new(true),
        calls: AtomicUsize::new(0),
    });
    let factory = Arc::new(Factory::default());
    factory.healthy.store(true, Ordering::SeqCst);
    let service = LiveVoiceDuplexService::new(LiveVoiceDuplexServiceDeps {
        controller: controller.clone(),
        settings: settings.clone(),
        preflight_stt: preflight.clone(),
        runtime_factory: Some(factory.clone()),
        artifact: None,
        token_issuer: None,
    });
    Harness {
        service,
        controller,
        settings,
        preflight,
        factory,
        agent,
    }
}

fn start_session(harness: &Harness) -> VoiceSessionRecord {
    harness
        .controller
        .start(StartPersistentVoiceSessionInput::default())
        .expect("session")
}

async fn settle() {
    timeout(Duration::from_secs(2), async {
        for _ in 0..20 {
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("event settle");
}

#[tokio::test]
async fn disabled_live_degrades_to_chunked_without_a_runtime() {
    let mut settings = base_settings();
    settings.live.enabled = false;
    let harness = harness(settings);
    let session = start_session(&harness);
    assert_eq!(harness.service.attach(session.clone()).await, None);
    assert_eq!(
        harness
            .controller
            .get(&session.id)
            .expect("session")
            .transport,
        "chunked"
    );
    assert!(
        harness
            .factory
            .runtimes
            .lock()
            .expect("runtimes")
            .is_empty()
    );
    let diagnostics = harness
        .service
        .diagnostics(&session.id)
        .expect("diagnostics");
    assert_eq!(diagnostics.stages["transport"].state, "chunked");
    assert_eq!(
        diagnostics.stages["transport"].reason_code.as_deref(),
        Some("live-disabled")
    );
}

#[tokio::test]
async fn ready_attach_persists_credentials_and_returns_native_join_token() {
    let harness = harness(base_settings());
    let session = start_session(&harness);
    let join = harness.service.attach(session.clone()).await.expect("join");
    assert_eq!(join.url, "ws://127.0.0.1:7880");
    assert_eq!(join.token.split('.').count(), 3);
    assert_eq!(harness.settings.saves.load(Ordering::SeqCst), 1);
    let saved = harness.settings.value.lock().expect("settings").clone();
    assert!(saved.live.api_key.len() >= 32 && saved.live.api_secret.len() >= 32);
    assert_eq!(
        harness
            .controller
            .get(&session.id)
            .expect("session")
            .transport,
        "livekit"
    );
    let env = &harness.factory.last().request.env;
    assert_eq!(env["COTERM_LIVEKIT_API_KEY"], saved.live.api_key);
    assert_eq!(env["COTERM_LIVEKIT_ROOM"], format!("voice-{}", session.id));
    assert!(!format!("{saved:?}").contains(&saved.live.api_secret));
}

#[tokio::test]
async fn unreachable_stt_is_actionable_and_never_constructs_a_runtime() {
    let harness = harness(base_settings());
    harness.preflight.reachable.store(false, Ordering::SeqCst);
    let session = start_session(&harness);
    assert_eq!(harness.service.attach(session.clone()).await, None);
    assert!(
        harness
            .service
            .fallback_reason()
            .expect("reason")
            .contains("endpoint is unreachable")
    );
    assert!(
        harness
            .factory
            .runtimes
            .lock()
            .expect("runtimes")
            .is_empty()
    );
    assert_eq!(
        harness
            .controller
            .get(&session.id)
            .expect("session")
            .transport,
        "chunked"
    );
}

#[tokio::test]
async fn cascade_worker_events_drive_turn_speech_and_bounded_diagnostics() {
    let harness = harness(base_settings());
    let session = start_session(&harness);
    harness.service.attach(session.clone()).await.expect("join");
    let runtime = harness.factory.last();
    runtime.emit(LiveVoiceWorkerEvent::FinalUtterance {
        voice_session_id: session.id.clone(),
        text: "今天天氣".to_owned(),
        detected_language: Some("zh".to_owned()),
        at_ms: 10,
    });
    settle().await;
    assert!(
        runtime
            .sent
            .lock()
            .expect("commands")
            .iter()
            .any(|command| matches!(
                command,
                LiveVoiceWorkerCommand::Speak { text, .. } if text == "回覆：今天天氣"
            ))
    );
    runtime.emit(LiveVoiceWorkerEvent::Stage {
        voice_session_id: session.id.clone(),
        stage: StageKind::Tts,
        state: "ended".to_owned(),
        at_ms: 20,
        frame_count: None,
        frames_per_second: None,
        rms: None,
        duration_ms: Some(5.0),
        text_length: Some(4.0),
        reason_code: None,
    });
    settle().await;
    assert_eq!(
        harness
            .controller
            .get(&session.id)
            .expect("session")
            .status
            .as_str(),
        "listening"
    );
    let diagnostics = harness
        .service
        .diagnostics(&session.id)
        .expect("diagnostics");
    assert_eq!(diagnostics.stages["tts"].text_length, Some(4));
    assert!(!format!("{diagnostics:?}").contains("今天天氣"));
}

#[tokio::test]
async fn post_ready_crash_degrades_and_cleans_up_but_intentional_stop_does_not() {
    let harness = harness(base_settings());
    let session = start_session(&harness);
    harness.service.attach(session.clone()).await.expect("join");
    let runtime = harness.factory.last();
    runtime.crash();
    settle().await;
    assert_eq!(
        harness
            .controller
            .get(&session.id)
            .expect("session")
            .transport,
        "chunked"
    );
    assert_eq!(runtime.stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        harness
            .service
            .diagnostics(&session.id)
            .expect("diagnostics")
            .stages["transport"]
            .state,
        "chunked"
    );
    runtime.emit(LiveVoiceWorkerEvent::FinalUtterance {
        voice_session_id: session.id,
        text: "late".to_owned(),
        detected_language: None,
        at_ms: 30,
    });
    settle().await;
    assert_eq!(harness.agent.turns.load(Ordering::SeqCst), 0);

    let second = start_session(&harness);
    harness.service.attach(second).await.expect("second join");
    let second_runtime = harness.factory.last();
    harness.service.stop().await;
    let stops = second_runtime.stops.load(Ordering::SeqCst);
    second_runtime.crash();
    settle().await;
    assert_eq!(second_runtime.stops.load(Ordering::SeqCst), stops);
}

#[tokio::test]
async fn gemini_skips_stt_and_records_direct_model_turns_without_supervisor() {
    let mut settings = base_settings();
    settings.stt_url.clear();
    settings.live.provider = LiveVoiceProvider::Gemini;
    settings.live.gemini_api_key = "test-gemini-key".to_owned();
    let harness = harness(settings);
    let session = start_session(&harness);
    harness.service.attach(session.clone()).await.expect("join");
    assert_eq!(harness.preflight.calls.load(Ordering::SeqCst), 0);
    let runtime = harness.factory.last();
    assert_eq!(runtime.request.env["COTERM_LIVEKIT_PROVIDER"], "gemini");
    runtime.emit(LiveVoiceWorkerEvent::FinalUtterance {
        voice_session_id: session.id.clone(),
        text: "台灣最高的山".to_owned(),
        detected_language: None,
        at_ms: 10,
    });
    runtime.emit(LiveVoiceWorkerEvent::ModelUtterance {
        voice_session_id: session.id.clone(),
        text: "玉山".to_owned(),
        at_ms: 11,
    });
    settle().await;
    assert_eq!(harness.agent.turns.load(Ordering::SeqCst), 0);
    assert!(runtime.sent.lock().expect("commands").is_empty());
    let turns = harness
        .controller
        .repository()
        .lock()
        .expect("repository")
        .list_recent_voice_turns(&session.id, 10)
        .expect("turns");
    assert_eq!(turns.len(), 2);
    assert!(
        turns
            .iter()
            .any(|turn| turn.role == VoiceTurnRole::Agentapi && turn.text == "玉山")
    );
}

#[tokio::test]
async fn token_failure_stops_runtime_and_uses_chunked_fallback() {
    let mut harness = harness(base_settings());
    harness.service = LiveVoiceDuplexService::new(LiveVoiceDuplexServiceDeps {
        controller: harness.controller.clone(),
        settings: harness.settings.clone(),
        preflight_stt: harness.preflight.clone(),
        runtime_factory: Some(harness.factory.clone()),
        artifact: None,
        token_issuer: Some(Arc::new(FailingTokenIssuer)),
    });
    let session = start_session(&harness);
    assert_eq!(harness.service.attach(session.clone()).await, None);
    assert_eq!(harness.factory.last().stops.load(Ordering::SeqCst), 1);
    assert_eq!(
        harness
            .controller
            .get(&session.id)
            .expect("session")
            .transport,
        "chunked"
    );
}
