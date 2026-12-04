//! LiveKit duplex lifecycle behind the persistent voice control plane.
//!
//! The worker owns realtime media. This module owns only credentials, bounded
//! metadata diagnostics, text turns, and the transition back to chunked voice.
//! Production composition supplies a runtime factory; tests can run entirely
//! with in-memory ports and never open a socket or spawn a process.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use async_trait::async_trait;
use coterm_contracts::dto::{
    LiveVoiceJoinInfo, VoicePipelineSnapshot, VoicePipelineStageRecord, VoiceSessionRecord,
};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

use crate::live_control::{PersistentVoiceLiveGateway, PersistentVoiceSessionController};
use crate::livekit_token::{
    IssueLiveVoiceTokenInput, LiveVoiceTokenError, issue_live_voice_token, live_voice_room_name,
    user_identity_for_session,
};
use crate::worker_process::{LiveVoiceRuntimeState, LiveVoiceRuntimeStateListener};
use crate::worker_protocol::{
    HealthState, LiveVoiceWorkerCommand, LiveVoiceWorkerEvent, StageKind, TransportState,
};

const MIN_CREDENTIAL_UTF16: usize = 32;
const MAX_FALLBACK_REASON_UTF16: usize = 240;
const DEFAULT_FALLBACK_REASON: &str = "Live Voice realtime transport unavailable.";

/// The voice settings needed by duplex attach. Application settings adapters
/// copy their settings into this narrow DTO so this crate does not own the
/// global settings schema.
#[derive(Clone, PartialEq, Eq)]
pub struct LiveVoiceDuplexSettings {
    pub stt_url: String,
    pub stt_model: String,
    pub stt_api_key: String,
    pub response_language: String,
    pub live: LiveVoiceSettings,
}

impl Default for LiveVoiceDuplexSettings {
    fn default() -> Self {
        Self {
            stt_url: String::new(),
            stt_model: "whisper-1".to_owned(),
            stt_api_key: String::new(),
            response_language: "zh-TW".to_owned(),
            live: LiveVoiceSettings::default(),
        }
    }
}

impl fmt::Debug for LiveVoiceDuplexSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LiveVoiceDuplexSettings")
            .field("stt_url", &self.stt_url)
            .field("stt_model", &self.stt_model)
            .field("stt_api_key", &"[redacted]")
            .field("response_language", &self.response_language)
            .field("live", &self.live)
            .finish()
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct LiveVoiceSettings {
    pub enabled: bool,
    pub provider: LiveVoiceProvider,
    pub server_url: String,
    pub api_key: String,
    pub api_secret: String,
    pub tts_voice: String,
    pub gemini_api_key: String,
    pub gemini_model: String,
}

impl Default for LiveVoiceSettings {
    fn default() -> Self {
        Self {
            enabled: true,
            provider: LiveVoiceProvider::Cascade,
            server_url: "ws://127.0.0.1:7880".to_owned(),
            api_key: String::new(),
            api_secret: String::new(),
            tts_voice: "zh-TW-HsiaoChenNeural".to_owned(),
            gemini_api_key: String::new(),
            gemini_model: "gemini-3.1-flash-live-preview".to_owned(),
        }
    }
}

impl fmt::Debug for LiveVoiceSettings {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LiveVoiceSettings")
            .field("enabled", &self.enabled)
            .field("provider", &self.provider)
            .field("server_url", &self.server_url)
            .field("api_key", &"[redacted]")
            .field("api_secret", &"[redacted]")
            .field("tts_voice", &self.tts_voice)
            .field("gemini_api_key", &"[redacted]")
            .field("gemini_model", &self.gemini_model)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LiveVoiceProvider {
    #[default]
    Cascade,
    Gemini,
}

impl LiveVoiceProvider {
    fn as_str(self) -> &'static str {
        match self {
            Self::Cascade => "cascade",
            Self::Gemini => "gemini",
        }
    }
}

/// Host diagnostics include stages that never appear on the worker protocol.
/// Keeping this mapping here leaves the validated worker union unchanged.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LiveVoiceDuplexStageKind {
    WorkerSubscribe,
    WorkerMic,
    Vad,
    Stt,
    Tts,
    Turn,
    Transport,
}

impl LiveVoiceDuplexStageKind {
    pub fn as_dto_key(self) -> &'static str {
        match self {
            Self::WorkerSubscribe => "worker-subscribe",
            Self::WorkerMic => "worker-mic",
            Self::Vad => "vad",
            Self::Stt => "stt",
            Self::Tts => "tts",
            Self::Turn => "turn",
            Self::Transport => "transport",
        }
    }
}

impl From<StageKind> for LiveVoiceDuplexStageKind {
    fn from(stage: StageKind) -> Self {
        match stage {
            StageKind::WorkerSubscribe => Self::WorkerSubscribe,
            StageKind::WorkerMic => Self::WorkerMic,
            StageKind::Vad => Self::Vad,
            StageKind::Stt => Self::Stt,
            StageKind::Tts => Self::Tts,
        }
    }
}

#[async_trait]
pub trait LiveVoiceDuplexSettingsPort: Send + Sync {
    async fn load(&self) -> Result<LiveVoiceDuplexSettings, String>;
    async fn save(
        &self,
        settings: LiveVoiceDuplexSettings,
    ) -> Result<LiveVoiceDuplexSettings, String>;
}

/// A bounded HEAD probe. The implementation receives the configured endpoint,
/// but errors are deliberately not surfaced or logged by the duplex service.
#[async_trait]
pub trait LiveVoiceSttPreflight: Send + Sync {
    async fn reachable(&self, stt_url: &str) -> Result<bool, String>;
}

#[async_trait]
pub trait LiveVoiceArtifactPort: Send + Sync {
    async fn ensure_livekit_server(&self) -> Result<PathBuf, String>;
}

pub trait LiveVoiceTokenIssuer: Send + Sync {
    fn issue(&self, input: IssueLiveVoiceTokenInput) -> Result<String, LiveVoiceTokenError>;
}

struct NativeLiveVoiceTokenIssuer;

impl LiveVoiceTokenIssuer for NativeLiveVoiceTokenIssuer {
    fn issue(&self, input: IssueLiveVoiceTokenInput) -> Result<String, LiveVoiceTokenError> {
        issue_live_voice_token(input)
    }
}

pub type LiveVoiceValidatedEventListener = Arc<dyn Fn(LiveVoiceWorkerEvent) + Send + Sync>;

/// Runtime construction input. Its custom Debug implementation redacts the
/// entire environment because it contains LiveKit and provider credentials.
#[derive(Clone)]
pub struct LiveVoiceRuntimeRequest {
    pub env: BTreeMap<String, String>,
    pub server_artifact_path: Option<PathBuf>,
    pub on_event: LiveVoiceValidatedEventListener,
    pub on_state_changed: LiveVoiceRuntimeStateListener,
}

impl fmt::Debug for LiveVoiceRuntimeRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LiveVoiceRuntimeRequest")
            .field("env", &"[redacted]")
            .field("server_artifact_path", &self.server_artifact_path)
            .field("on_event", &"validated-event-listener")
            .field("on_state_changed", &"runtime-state-listener")
            .finish()
    }
}

/// A runtime owns its server and worker. Implementations should invoke the
/// validated event listener for every worker event, including events before
/// readiness, and should use their own stop latch to suppress exit callbacks
/// during an intentional stop.
#[async_trait]
pub trait LiveVoiceDuplexRuntime: Send + Sync {
    async fn start(&self) -> LiveVoiceRuntimeState;
    async fn stop(&self);
    async fn send(&self, command: LiveVoiceWorkerCommand) -> bool;
}

#[async_trait]
pub trait LiveVoiceRuntimeFactory: Send + Sync {
    async fn create(
        &self,
        request: LiveVoiceRuntimeRequest,
    ) -> Result<Arc<dyn LiveVoiceDuplexRuntime>, String>;
}

pub struct LiveVoiceDuplexServiceDeps {
    pub controller: Arc<PersistentVoiceSessionController>,
    pub settings: Arc<dyn LiveVoiceDuplexSettingsPort>,
    pub preflight_stt: Arc<dyn LiveVoiceSttPreflight>,
    pub runtime_factory: Option<Arc<dyn LiveVoiceRuntimeFactory>>,
    pub artifact: Option<Arc<dyn LiveVoiceArtifactPort>>,
    /// Defaults to the native HS256 implementation in `livekit_token`.
    pub token_issuer: Option<Arc<dyn LiveVoiceTokenIssuer>>,
}

/// Cloneable handle suitable for `PersistentVoiceSurface::with_live_gateway`.
#[derive(Clone)]
pub struct LiveVoiceDuplexService {
    inner: Arc<Inner>,
}

struct Inner {
    deps: LiveVoiceDuplexServiceDeps,
    native_token_issuer: NativeLiveVoiceTokenIssuer,
    attach_lock: AsyncMutex<()>,
    state: Mutex<ServiceState>,
}

struct ServiceState {
    generation: u64,
    active: Option<ActiveSession>,
    runtime: Option<Arc<dyn LiveVoiceDuplexRuntime>>,
    fallback_reason: Option<String>,
    diagnostics: HashMap<String, VoicePipelineSnapshot>,
}

struct ActiveSession {
    voice_session_id: String,
    provider: LiveVoiceProvider,
    ready: bool,
    degraded: bool,
}

impl LiveVoiceDuplexService {
    pub fn new(deps: LiveVoiceDuplexServiceDeps) -> Self {
        Self {
            inner: Arc::new(Inner {
                deps,
                native_token_issuer: NativeLiveVoiceTokenIssuer,
                attach_lock: AsyncMutex::new(()),
                state: Mutex::new(ServiceState {
                    generation: 0,
                    active: None,
                    runtime: None,
                    fallback_reason: None,
                    diagnostics: HashMap::new(),
                }),
            }),
        }
    }

    /// Serialized attach ensures two starts cannot create overlapping runtimes.
    /// Every outcome is represented as `Some(join)` or an in-place chunked
    /// fallback; dependency and signing errors never escape this boundary.
    pub async fn attach(&self, session: VoiceSessionRecord) -> Option<LiveVoiceJoinInfo> {
        let _attach = self.inner.attach_lock.lock().await;
        attach_inner(&self.inner, session).await
    }

    pub fn fallback_reason(&self) -> Option<String> {
        lock(&self.inner.state).fallback_reason.clone()
    }

    pub fn diagnostics(&self, voice_session_id: &str) -> Option<VoicePipelineSnapshot> {
        lock(&self.inner.state)
            .diagnostics
            .get(voice_session_id)
            .cloned()
    }

    /// Invalidates callbacks before stopping the runtime, so normal shutdown
    /// cannot be mistaken for a crash or rewrite the session to chunked.
    pub async fn stop(&self) {
        let runtime = {
            let mut state = lock(&self.inner.state);
            state.generation = state.generation.wrapping_add(1);
            state.active = None;
            state.runtime.take()
        };
        if let Some(runtime) = runtime {
            runtime.stop().await;
        }
    }

    /// Build the exact per-child environment contract. The returned map is
    /// secret-bearing and must only be passed to the runtime factory.
    pub fn build_worker_env(
        settings: &LiveVoiceDuplexSettings,
        voice_session_id: &str,
    ) -> BTreeMap<String, String> {
        let live = &settings.live;
        BTreeMap::from([
            ("COTERM_LIVEKIT_URL".to_owned(), live.server_url.clone()),
            ("COTERM_LIVEKIT_API_KEY".to_owned(), live.api_key.clone()),
            (
                "COTERM_LIVEKIT_API_SECRET".to_owned(),
                live.api_secret.clone(),
            ),
            (
                "COTERM_LIVEKIT_ROOM".to_owned(),
                live_voice_room_name(voice_session_id),
            ),
            (
                "COTERM_LIVEKIT_VOICE_SESSION_ID".to_owned(),
                voice_session_id.to_owned(),
            ),
            (
                "COTERM_LIVEKIT_STT_URL".to_owned(),
                settings.stt_url.clone(),
            ),
            (
                "COTERM_LIVEKIT_STT_MODEL".to_owned(),
                settings.stt_model.clone(),
            ),
            (
                "COTERM_LIVEKIT_STT_API_KEY".to_owned(),
                settings.stt_api_key.clone(),
            ),
            (
                "COTERM_LIVEKIT_TTS_VOICE".to_owned(),
                live.tts_voice.clone(),
            ),
            (
                "COTERM_LIVEKIT_PROVIDER".to_owned(),
                live.provider.as_str().to_owned(),
            ),
            (
                "COTERM_LIVEKIT_GEMINI_API_KEY".to_owned(),
                live.gemini_api_key.clone(),
            ),
            (
                "COTERM_LIVEKIT_GEMINI_MODEL".to_owned(),
                live.gemini_model.clone(),
            ),
            (
                "COTERM_LIVEKIT_GEMINI_LANGUAGE".to_owned(),
                settings.response_language.clone(),
            ),
        ])
    }
}

#[async_trait]
impl PersistentVoiceLiveGateway for LiveVoiceDuplexService {
    async fn attach(&self, session: VoiceSessionRecord) -> Option<LiveVoiceJoinInfo> {
        LiveVoiceDuplexService::attach(self, session).await
    }

    fn fallback_reason(&self) -> Option<String> {
        LiveVoiceDuplexService::fallback_reason(self)
    }

    fn diagnostics(&self, voice_session_id: &str) -> Option<VoicePipelineSnapshot> {
        LiveVoiceDuplexService::diagnostics(self, voice_session_id)
    }
}

async fn attach_inner(
    inner: &Arc<Inner>,
    session: VoiceSessionRecord,
) -> Option<LiveVoiceJoinInfo> {
    let next_generation;
    let generation = {
        let old_runtime = {
            let mut state = lock(&inner.state);
            state.generation = state.generation.wrapping_add(1);
            next_generation = state.generation;
            state.active = Some(ActiveSession {
                voice_session_id: session.id.clone(),
                provider: LiveVoiceProvider::Cascade,
                ready: false,
                degraded: false,
            });
            state.fallback_reason = None;
            state.diagnostics.clear();
            state.runtime.take()
        };
        update_stage(
            inner,
            &session.id,
            LiveVoiceDuplexStageKind::Transport,
            stage_record("starting", now_ms()),
        );
        // Stop any previous runtime before awaiting dependencies. A settings or
        // preflight failure therefore cannot leave an orphan live worker.
        if let Some(runtime) = old_runtime {
            runtime.stop().await;
        }
        next_generation
    };

    let mut settings = match inner.deps.settings.load().await {
        Ok(settings) => settings,
        Err(_) => {
            return degrade_attach(
                inner,
                generation,
                &session.id,
                "Live Voice settings could not be loaded; falling back to chunked dictation.",
                None,
            )
            .await;
        }
    };
    if !is_current(inner, generation, &session.id) {
        return None;
    }
    if !settings.live.enabled {
        return degrade_attach(
            inner,
            generation,
            &session.id,
            "LiveKit duplex is disabled in settings.",
            None,
        )
        .await;
    }

    let provider = settings.live.provider;
    set_provider(inner, generation, &session.id, provider);
    match provider {
        LiveVoiceProvider::Gemini if settings.live.gemini_api_key.is_empty() => {
            return degrade_attach(
                inner,
                generation,
                &session.id,
                "Gemini Live Voice API key is not configured; staying on chunked dictation.",
                None,
            )
            .await;
        }
        LiveVoiceProvider::Cascade if settings.stt_url.is_empty() => {
            return degrade_attach(
                inner,
                generation,
                &session.id,
                "Speech-to-text URL is not configured; staying on chunked dictation.",
                None,
            )
            .await;
        }
        LiveVoiceProvider::Cascade => {
            let reachable = inner.deps.preflight_stt.reachable(&settings.stt_url).await;
            if !is_current(inner, generation, &session.id) {
                return None;
            }
            if !matches!(reachable, Ok(true)) {
                return degrade_attach(
                    inner,
                    generation,
                    &session.id,
                    "Speech-to-text endpoint is unreachable; verify the STT URL under Voice settings. Live Voice and chunked dictation both use it.",
                    None,
                )
                .await;
            }
        }
        LiveVoiceProvider::Gemini => {}
    }

    if settings.live.api_key.encode_utf16().count() < MIN_CREDENTIAL_UTF16
        || settings.live.api_secret.encode_utf16().count() < MIN_CREDENTIAL_UTF16
    {
        let mut next = settings.clone();
        next.live.api_key = random_credential();
        next.live.api_secret = random_credential();
        settings = match inner.deps.settings.save(next).await {
            Ok(settings) => settings,
            Err(_) => {
                return degrade_attach(
                    inner,
                    generation,
                    &session.id,
                    "Live Voice credentials could not be persisted; falling back to chunked dictation.",
                    None,
                )
                .await;
            }
        };
        if !is_current(inner, generation, &session.id) {
            return None;
        }
        tracing::info!(
            voice_session_id = session.id.as_str(),
            "Live Voice API credentials generated"
        );
    }

    let artifact_path = if let Some(artifact) = &inner.deps.artifact {
        match artifact.ensure_livekit_server().await {
            Ok(path) => Some(path),
            Err(reason) => {
                return degrade_attach(inner, generation, &session.id, &reason, None).await;
            }
        }
    } else {
        None
    };
    if !is_current(inner, generation, &session.id) {
        return None;
    }
    let Some(factory) = &inner.deps.runtime_factory else {
        return degrade_attach(
            inner,
            generation,
            &session.id,
            "Live Voice runtime artifact is unavailable; falling back to chunked dictation.",
            None,
        )
        .await;
    };

    let weak = Arc::downgrade(inner);
    let callback_session_id = session.id.clone();
    let on_event: LiveVoiceValidatedEventListener = Arc::new(move |event| {
        if let Some(inner) = weak.upgrade() {
            spawn_event(inner, generation, callback_session_id.clone(), event);
        }
    });
    let weak: Weak<Inner> = Arc::downgrade(inner);
    let callback_session_id = session.id.clone();
    let on_state_changed: LiveVoiceRuntimeStateListener = Arc::new(move |state, _reason| {
        if state == LiveVoiceRuntimeState::Degraded
            && let Some(inner) = weak.upgrade()
        {
            note_runtime_degraded(
                &inner,
                generation,
                &callback_session_id,
                "Live Voice runtime stopped unexpectedly; falling back to chunked dictation.",
            );
        }
    });
    let request = LiveVoiceRuntimeRequest {
        env: LiveVoiceDuplexService::build_worker_env(&settings, &session.id),
        server_artifact_path: artifact_path,
        on_event,
        on_state_changed,
    };
    let runtime = match factory.create(request).await {
        Ok(runtime) => runtime,
        Err(_) => {
            return degrade_attach(
                inner,
                generation,
                &session.id,
                "Live Voice runtime dependency could not be created; falling back to chunked dictation.",
                None,
            )
            .await;
        }
    };
    if !is_current(inner, generation, &session.id) {
        runtime.stop().await;
        return None;
    }
    lock(&inner.state).runtime = Some(Arc::clone(&runtime));
    let runtime_state = runtime.start().await;
    if runtime_state != LiveVoiceRuntimeState::Ready
        || was_marked_degraded(inner, generation, &session.id)
    {
        return degrade_attach(
            inner,
            generation,
            &session.id,
            "Live Voice runtime failed to become ready; falling back to chunked dictation.",
            Some(runtime),
        )
        .await;
    }
    if !is_current(inner, generation, &session.id) {
        runtime.stop().await;
        return None;
    }
    if let Some(active) = lock(&inner.state).active.as_mut()
        && active.voice_session_id == session.id
    {
        active.ready = true;
    }

    let identity = user_identity_for_session(&session.id);
    let token = identity.and_then(|identity| {
        let issuer: &dyn LiveVoiceTokenIssuer = inner
            .deps
            .token_issuer
            .as_deref()
            .unwrap_or(&inner.native_token_issuer);
        issuer.issue(IssueLiveVoiceTokenInput {
            voice_session_id: session.id.clone(),
            api_key: settings.live.api_key.clone(),
            api_secret: settings.live.api_secret.clone(),
            identity,
            ttl_seconds: None,
        })
    });
    let Ok(token) = token else {
        tracing::warn!(
            voice_session_id = session.id.as_str(),
            "Live Voice token issuance failed; degrading"
        );
        return degrade_attach(
            inner,
            generation,
            &session.id,
            "Live Voice join token could not be issued; falling back to chunked dictation.",
            Some(runtime),
        )
        .await;
    };
    if !is_current(inner, generation, &session.id) {
        runtime.stop().await;
        return None;
    }
    set_transport(&inner.deps.controller, &session.id, "livekit");
    update_stage(
        inner,
        &session.id,
        LiveVoiceDuplexStageKind::Transport,
        stage_record("connected", now_ms()),
    );
    tracing::info!(
        voice_session_id = session.id.as_str(),
        "Live Voice duplex runtime is ready"
    );
    Some(LiveVoiceJoinInfo {
        url: settings.live.server_url,
        token,
    })
}

fn random_credential() -> String {
    Uuid::new_v4().simple().to_string()
}

fn spawn_event(
    inner: Arc<Inner>,
    generation: u64,
    callback_session_id: String,
    event: LiveVoiceWorkerEvent,
) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        tracing::warn!("Live Voice worker event dropped outside a Tokio runtime");
        return;
    };
    handle.spawn(async move {
        handle_worker_event(inner, generation, &callback_session_id, event).await;
    });
}

async fn handle_worker_event(
    inner: Arc<Inner>,
    generation: u64,
    callback_session_id: &str,
    event: LiveVoiceWorkerEvent,
) {
    match event {
        LiveVoiceWorkerEvent::UserSpeechStarted {
            voice_session_id, ..
        } => {
            if !event_is_current(&inner, generation, callback_session_id, &voice_session_id) {
                return;
            }
            let _ = inner.deps.controller.user_speech_started(&voice_session_id);
            let runtime = current_runtime(&inner, generation, &voice_session_id);
            if let Some(runtime) = runtime {
                let _ = runtime.send(LiveVoiceWorkerCommand::StopSpeaking).await;
            }
        }
        LiveVoiceWorkerEvent::FinalUtterance {
            voice_session_id,
            text,
            ..
        } => {
            if !event_is_current(&inner, generation, callback_session_id, &voice_session_id) {
                return;
            }
            if active_provider(&inner, generation, &voice_session_id)
                == Some(LiveVoiceProvider::Gemini)
            {
                handle_gemini_user(&inner, generation, &voice_session_id, &text);
            } else {
                handle_cascade_turn(&inner, generation, voice_session_id, text).await;
            }
        }
        LiveVoiceWorkerEvent::ModelUtterance {
            voice_session_id,
            text,
            ..
        } => {
            if !event_is_current(&inner, generation, callback_session_id, &voice_session_id) {
                return;
            }
            if inner
                .deps
                .controller
                .record_model_reply(&voice_session_id, &text)
                .is_ok()
            {
                let mut record = stage_record("committed", now_ms());
                record.text_length = Some(utf16_len(&text));
                update_stage(
                    &inner,
                    &voice_session_id,
                    LiveVoiceDuplexStageKind::Turn,
                    record,
                );
            } else {
                tracing::warn!(
                    voice_session_id = voice_session_id.as_str(),
                    "Gemini reply recording failed"
                );
            }
        }
        LiveVoiceWorkerEvent::Transport {
            voice_session_id,
            state,
            at_ms,
        } => {
            if !event_is_current(&inner, generation, callback_session_id, &voice_session_id) {
                return;
            }
            match state {
                TransportState::Reconnecting | TransportState::Disconnected => {
                    update_stage(
                        &inner,
                        &voice_session_id,
                        LiveVoiceDuplexStageKind::Transport,
                        stage_record(transport_state_name(state), at_ms as f64),
                    );
                    let _ = inner.deps.controller.mark_reconnecting(&voice_session_id);
                }
                TransportState::Connected => {
                    update_stage(
                        &inner,
                        &voice_session_id,
                        LiveVoiceDuplexStageKind::Transport,
                        stage_record("connected", at_ms as f64),
                    );
                    let _ = inner
                        .deps
                        .controller
                        .resume(&voice_session_id, Some("livekit"));
                    let _ = inner.deps.controller.mark_reconnected(&voice_session_id);
                }
            }
        }
        LiveVoiceWorkerEvent::Health {
            state: HealthState::Degraded,
            reason_code,
            ..
        } => {
            tracing::warn!(
                voice_session_id = callback_session_id,
                reason_code = reason_code.as_deref().unwrap_or("worker-degraded"),
                "Live Voice worker reported degraded health"
            );
            note_runtime_degraded(
                &inner,
                generation,
                callback_session_id,
                "Live Voice worker reported degraded health; falling back to chunked dictation.",
            );
        }
        LiveVoiceWorkerEvent::Health {
            state: HealthState::Ready,
            ..
        } => {}
        LiveVoiceWorkerEvent::Stage {
            voice_session_id,
            stage,
            state,
            at_ms,
            frame_count,
            frames_per_second,
            rms,
            duration_ms,
            text_length,
            reason_code,
        } => {
            if !event_is_current(&inner, generation, callback_session_id, &voice_session_id) {
                return;
            }
            let worker_stage = LiveVoiceDuplexStageKind::from(stage);
            let reply_finished = worker_stage == LiveVoiceDuplexStageKind::Tts && state == "ended";
            tracing::info!(
                voice_session_id = voice_session_id.as_str(),
                stage = worker_stage.as_dto_key(),
                state = state.as_str(),
                frame_count,
                frames_per_second,
                rms,
                duration_ms,
                text_length,
                reason_code = reason_code.as_deref(),
                "Live Voice pipeline stage changed"
            );
            update_stage(
                &inner,
                &voice_session_id,
                worker_stage,
                VoicePipelineStageRecord {
                    state,
                    at_ms: at_ms as f64,
                    frame_count: frame_count.map(metric_as_u64),
                    frames_per_second,
                    rms,
                    duration_ms,
                    text_length: text_length.map(metric_as_u64),
                    reason_code,
                },
            );
            if reply_finished {
                let _ = inner.deps.controller.reply_finished(&voice_session_id);
            }
        }
    }
}

async fn handle_cascade_turn(
    inner: &Arc<Inner>,
    generation: u64,
    voice_session_id: String,
    text: String,
) {
    let started_at = now_ms();
    let mut submitted = stage_record("submitted", started_at);
    submitted.text_length = Some(utf16_len(&text));
    update_stage(
        inner,
        &voice_session_id,
        LiveVoiceDuplexStageKind::Turn,
        submitted,
    );
    tracing::info!(
        voice_session_id = voice_session_id.as_str(),
        text_length = utf16_len(&text),
        "Live Voice turn submitted"
    );
    match inner
        .deps
        .controller
        .submit_utterance(&voice_session_id, &text)
        .await
    {
        Ok(turn) => {
            if !is_current(inner, generation, &voice_session_id) {
                return;
            }
            let finished_at = now_ms();
            let mut committed = stage_record("committed", finished_at);
            committed.duration_ms = Some((finished_at - started_at).max(0.0));
            update_stage(
                inner,
                &voice_session_id,
                LiveVoiceDuplexStageKind::Turn,
                committed,
            );
            tracing::info!(
                voice_session_id = voice_session_id.as_str(),
                has_reply = turn.is_some(),
                "Live Voice turn committed"
            );
            if let Some(turn) = turn {
                let runtime = current_runtime(inner, generation, &voice_session_id);
                if let Some(runtime) = runtime {
                    let _ = runtime
                        .send(LiveVoiceWorkerCommand::Speak {
                            voice_session_id,
                            text: turn.text,
                        })
                        .await;
                }
            }
        }
        Err(_) => {
            if !is_current(inner, generation, &voice_session_id) {
                return;
            }
            let finished_at = now_ms();
            let mut failed = stage_record("failed", finished_at);
            failed.duration_ms = Some((finished_at - started_at).max(0.0));
            failed.reason_code = Some("turn-failed".to_owned());
            update_stage(
                inner,
                &voice_session_id,
                LiveVoiceDuplexStageKind::Turn,
                failed,
            );
            tracing::warn!(
                voice_session_id = voice_session_id.as_str(),
                reason_code = "turn-failed",
                "Live Voice turn failed"
            );
        }
    }
}

fn handle_gemini_user(inner: &Arc<Inner>, generation: u64, voice_session_id: &str, text: &str) {
    if !is_current(inner, generation, voice_session_id) {
        return;
    }
    let mut submitted = stage_record("submitted", now_ms());
    submitted.text_length = Some(utf16_len(text));
    update_stage(
        inner,
        voice_session_id,
        LiveVoiceDuplexStageKind::Turn,
        submitted,
    );
    if inner
        .deps
        .controller
        .record_user_utterance(voice_session_id, text)
        .is_err()
    {
        tracing::warn!(voice_session_id, "Gemini user turn recording failed");
    }
}

fn note_runtime_degraded(
    inner: &Arc<Inner>,
    generation: u64,
    voice_session_id: &str,
    reason: &'static str,
) {
    let runtime = {
        let mut state = lock(&inner.state);
        let valid = state.generation == generation
            && state
                .active
                .as_ref()
                .is_some_and(|active| active.voice_session_id == voice_session_id);
        if !valid {
            return;
        }
        let active = state.active.as_mut().expect("checked active session");
        active.degraded = true;
        if !active.ready {
            None
        } else {
            state.active = None;
            let runtime = state.runtime.take();
            write_degrade(&mut state, voice_session_id, reason);
            runtime
        }
    };
    set_transport(&inner.deps.controller, voice_session_id, "chunked");
    tracing::warn!(
        voice_session_id,
        "Live Voice runtime degraded; using safe chunked fallback when active"
    );
    if let Some(runtime) = runtime {
        // The session transition above is synchronous and therefore safe even
        // if a process implementation calls us from outside Tokio. Runtime
        // cleanup uses the host executor when one is available.
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move { runtime.stop().await });
        }
    }
}

async fn degrade_attach(
    inner: &Arc<Inner>,
    generation: u64,
    voice_session_id: &str,
    reason: &str,
    runtime: Option<Arc<dyn LiveVoiceDuplexRuntime>>,
) -> Option<LiveVoiceJoinInfo> {
    let owned_runtime = {
        let mut state = lock(&inner.state);
        let current = state.generation == generation
            && state
                .active
                .as_ref()
                .is_some_and(|active| active.voice_session_id == voice_session_id);
        if current {
            state.active = None;
            let owned_runtime = state.runtime.take();
            write_degrade(&mut state, voice_session_id, reason);
            set_transport(&inner.deps.controller, voice_session_id, "chunked");
            owned_runtime
        } else {
            None
        }
    };
    if let Some(runtime) = owned_runtime.or(runtime) {
        runtime.stop().await;
    }
    None
}

fn write_degrade(state: &mut ServiceState, voice_session_id: &str, reason: &str) {
    state.fallback_reason = Some(safe_fallback_reason(reason));
    let mut record = stage_record("chunked", now_ms());
    record.reason_code = Some(fallback_reason_code(reason).to_owned());
    write_stage(
        state,
        voice_session_id,
        LiveVoiceDuplexStageKind::Transport,
        record,
    );
    tracing::warn!(
        voice_session_id,
        reason_code = fallback_reason_code(reason),
        "Live Voice duplex unavailable; chunked fallback active"
    );
}

fn set_transport(
    controller: &PersistentVoiceSessionController,
    voice_session_id: &str,
    transport: &str,
) {
    let _ = controller.resume(voice_session_id, Some(transport));
}

fn set_provider(
    inner: &Arc<Inner>,
    generation: u64,
    voice_session_id: &str,
    provider: LiveVoiceProvider,
) {
    let mut state = lock(&inner.state);
    if state.generation == generation
        && let Some(active) = state.active.as_mut()
        && active.voice_session_id == voice_session_id
    {
        active.provider = provider;
    }
}

fn active_provider(
    inner: &Arc<Inner>,
    generation: u64,
    voice_session_id: &str,
) -> Option<LiveVoiceProvider> {
    let state = lock(&inner.state);
    (state.generation == generation)
        .then(|| state.active.as_ref())
        .flatten()
        .filter(|active| active.voice_session_id == voice_session_id)
        .map(|active| active.provider)
}

fn is_current(inner: &Arc<Inner>, generation: u64, voice_session_id: &str) -> bool {
    let state = lock(&inner.state);
    state.generation == generation
        && state
            .active
            .as_ref()
            .is_some_and(|active| active.voice_session_id == voice_session_id)
}

fn event_is_current(
    inner: &Arc<Inner>,
    generation: u64,
    callback_session_id: &str,
    event_session_id: &str,
) -> bool {
    callback_session_id == event_session_id && is_current(inner, generation, event_session_id)
}

fn was_marked_degraded(inner: &Arc<Inner>, generation: u64, voice_session_id: &str) -> bool {
    let state = lock(&inner.state);
    state.generation == generation
        && state
            .active
            .as_ref()
            .is_some_and(|active| active.voice_session_id == voice_session_id && active.degraded)
}

fn current_runtime(
    inner: &Arc<Inner>,
    generation: u64,
    voice_session_id: &str,
) -> Option<Arc<dyn LiveVoiceDuplexRuntime>> {
    if !is_current(inner, generation, voice_session_id) {
        return None;
    }
    lock(&inner.state).runtime.clone()
}

fn write_stage(
    state: &mut ServiceState,
    voice_session_id: &str,
    stage: LiveVoiceDuplexStageKind,
    record: VoicePipelineStageRecord,
) {
    let snapshot = state
        .diagnostics
        .entry(voice_session_id.to_owned())
        .or_insert_with(|| VoicePipelineSnapshot {
            voice_session_id: voice_session_id.to_owned(),
            updated_at_ms: record.at_ms,
            stages: BTreeMap::new(),
        });
    snapshot.updated_at_ms = snapshot.updated_at_ms.max(record.at_ms);
    snapshot
        .stages
        .insert(stage.as_dto_key().to_owned(), record);
}

fn update_stage(
    inner: &Arc<Inner>,
    voice_session_id: &str,
    stage: LiveVoiceDuplexStageKind,
    record: VoicePipelineStageRecord,
) {
    let mut state = lock(&inner.state);
    let snapshot = state
        .diagnostics
        .entry(voice_session_id.to_owned())
        .or_insert_with(|| VoicePipelineSnapshot {
            voice_session_id: voice_session_id.to_owned(),
            updated_at_ms: record.at_ms,
            stages: BTreeMap::new(),
        });
    snapshot.updated_at_ms = snapshot.updated_at_ms.max(record.at_ms);
    snapshot
        .stages
        .insert(stage.as_dto_key().to_owned(), record);
}

fn stage_record(state: &str, at_ms: f64) -> VoicePipelineStageRecord {
    VoicePipelineStageRecord {
        state: state.to_owned(),
        at_ms,
        frame_count: None,
        frames_per_second: None,
        rms: None,
        duration_ms: None,
        text_length: None,
        reason_code: None,
    }
}

fn transport_state_name(state: TransportState) -> &'static str {
    match state {
        TransportState::Connected => "connected",
        TransportState::Reconnecting => "reconnecting",
        TransportState::Disconnected => "disconnected",
    }
}

fn metric_as_u64(value: f64) -> u64 {
    value.trunc().clamp(0.0, u64::MAX as f64) as u64
}

fn utf16_len(text: &str) -> u64 {
    u64::try_from(text.encode_utf16().count()).unwrap_or(u64::MAX)
}

fn now_ms() -> f64 {
    chrono::Utc::now().timestamp_millis().max(0) as f64
}

fn safe_fallback_reason(reason: &str) -> String {
    let compact = reason
        .split(|character: char| character.is_whitespace() || character == '\u{feff}')
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let compact = utf16_prefix(&compact, MAX_FALLBACK_REASON_UTF16);
    if compact.is_empty() {
        DEFAULT_FALLBACK_REASON.to_owned()
    } else {
        compact
    }
}

fn fallback_reason_code(reason: &str) -> &'static str {
    let lower = reason.to_lowercase();
    if lower.contains("gemini") {
        "gemini-unconfigured"
    } else if lower.contains("unreachable") || lower.contains("endpoint") {
        "stt-unreachable"
    } else if lower.contains("not configured") || lower.contains("is not configured") {
        "stt-unconfigured"
    } else if lower.contains("disabled") {
        "live-disabled"
    } else if lower.contains("artifact") || lower.contains("download") || lower.contains("network")
    {
        "runtime-artifact-unavailable"
    } else if lower.contains("ready") {
        "runtime-not-ready"
    } else {
        "live-unavailable"
    }
}

fn utf16_prefix(value: &str, maximum: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        if units + character.len_utf16() > maximum {
            break;
        }
        units += character.len_utf16();
        end = index + character.len_utf8();
    }
    value[..end].to_owned()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
