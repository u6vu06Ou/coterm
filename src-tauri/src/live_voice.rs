//! Production persistent Live Voice composition shared by desktop and Web.
//!
//! Audio remains in the renderer and the optional Node worker. These adapters
//! expose only the bounded text/metadata surface and keep provider credentials
//! in the host-owned settings repository. Feature-off or failed realtime setup
//! degrades in place to the same chunked-dictation controller.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use coterm_contracts::ErrorEnvelope;
use coterm_contracts::dto::AgentApiVoiceTurnResult;
use coterm_core::{AgentApiVoiceOrchestrator, WorkspaceOperations};
use coterm_voice::duplex_service::{
    LiveVoiceArtifactPort, LiveVoiceDuplexService, LiveVoiceDuplexServiceDeps,
    LiveVoiceDuplexSettings, LiveVoiceDuplexSettingsPort, LiveVoiceProvider,
    LiveVoiceRuntimeFactory, LiveVoiceSettings, LiveVoiceSttPreflight,
};
use coterm_voice::live_control::{
    PersistentVoiceAgent, PersistentVoiceSessionController, PersistentVoiceSurface,
};
use coterm_voice::native_runtime::NativeLiveVoiceRuntimeFactory;
use coterm_voice::resolve_transcription_url;
use coterm_voice::server_artifact::LiveVoiceServerArtifact;
use coterm_web::server::{WebOperationError, WebOperationOutcome, WebOperations};
use serde_json::{Value, json};

use crate::CommandRouter;

const PREFLIGHT_STT_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone)]
pub(crate) struct NativePersistentVoice {
    surface: Arc<PersistentVoiceSurface>,
    duplex: Arc<LiveVoiceDuplexService>,
}

impl NativePersistentVoice {
    pub(crate) fn production(
        workspace: &WorkspaceOperations,
        agent: Arc<AgentApiVoiceOrchestrator>,
        worker_entry_path: PathBuf,
        runtime_enabled: bool,
    ) -> Self {
        let settings = Arc::new(WorkspaceLiveVoiceSettings {
            workspace: workspace.clone(),
        });
        let controller = Arc::new(PersistentVoiceSessionController::new(
            workspace.repository_handle(),
            Arc::new(NativePersistentVoiceAgent { agent }),
        ));
        let runtime_factory: Option<Arc<dyn LiveVoiceRuntimeFactory>> =
            runtime_enabled.then(|| {
                Arc::new(NativeLiveVoiceRuntimeFactory::new(worker_entry_path))
                    as Arc<dyn LiveVoiceRuntimeFactory>
            });
        let artifact: Option<Arc<dyn LiveVoiceArtifactPort>> = runtime_enabled.then(|| {
            Arc::new(LiveVoiceServerArtifact::new(
                workspace.user_data_path().join("live-voice"),
            )) as Arc<dyn LiveVoiceArtifactPort>
        });
        Self::with_ports(controller, settings, runtime_factory, artifact)
    }

    #[cfg(test)]
    pub(crate) fn for_test(
        workspace: &WorkspaceOperations,
        agent: Arc<dyn PersistentVoiceAgent>,
    ) -> Self {
        Self::for_test_with_runtime(workspace, agent, None, None)
    }

    #[cfg(test)]
    pub(crate) fn for_test_with_runtime(
        workspace: &WorkspaceOperations,
        agent: Arc<dyn PersistentVoiceAgent>,
        runtime_factory: Option<Arc<dyn LiveVoiceRuntimeFactory>>,
        artifact: Option<Arc<dyn LiveVoiceArtifactPort>>,
    ) -> Self {
        let controller = Arc::new(PersistentVoiceSessionController::new(
            workspace.repository_handle(),
            agent,
        ));
        let settings = Arc::new(WorkspaceLiveVoiceSettings {
            workspace: workspace.clone(),
        });
        Self::with_ports(controller, settings, runtime_factory, artifact)
    }

    fn with_ports(
        controller: Arc<PersistentVoiceSessionController>,
        settings: Arc<WorkspaceLiveVoiceSettings>,
        runtime_factory: Option<Arc<dyn LiveVoiceRuntimeFactory>>,
        artifact: Option<Arc<dyn LiveVoiceArtifactPort>>,
    ) -> Self {
        let surface_controller = Arc::clone(&controller);
        let duplex = Arc::new(LiveVoiceDuplexService::new(LiveVoiceDuplexServiceDeps {
            controller,
            settings,
            preflight_stt: Arc::new(NativeLiveVoiceSttPreflight),
            runtime_factory,
            artifact,
            token_issuer: None,
        }));
        let surface = Arc::new(
            PersistentVoiceSurface::new(surface_controller).with_live_gateway(duplex.clone()),
        );
        Self { surface, duplex }
    }

    pub(crate) async fn handle(&self, input: Value) -> Result<Value, ErrorEnvelope> {
        let result = self
            .surface
            .handle(&input)
            .await
            .map_err(|error| ErrorEnvelope::new("VOICE_COMMAND_FAILED", error.to_string()))?;
        serde_json::to_value(result).map_err(|_| {
            ErrorEnvelope::new(
                "VOICE_SERIALIZATION_FAILED",
                "Live Voice response serialization failed.",
            )
        })
    }

    pub(crate) async fn shutdown(&self) {
        self.duplex.stop().await;
    }
}

struct NativePersistentVoiceAgent {
    agent: Arc<AgentApiVoiceOrchestrator>,
}

#[async_trait]
impl PersistentVoiceAgent for NativePersistentVoiceAgent {
    async fn turn(&self, utterance: &str) -> Result<Option<AgentApiVoiceTurnResult>, String> {
        self.agent
            .turn(utterance)
            .await
            .map_err(|error| error.to_string())
    }

    fn interrupt(&self) {
        self.agent.interrupt();
    }
}

#[derive(Clone)]
struct WorkspaceLiveVoiceSettings {
    workspace: WorkspaceOperations,
}

impl WorkspaceLiveVoiceSettings {
    fn load_now(&self) -> Result<LiveVoiceDuplexSettings, String> {
        let settings = self
            .workspace
            .get_settings()
            .map_err(|error| error.to_string())?;
        let voice = settings.get("voice").cloned().unwrap_or(Value::Null);
        let live = voice.get("live").cloned().unwrap_or(Value::Null);
        let string = |object: &Value, key: &str, fallback: &str| {
            object
                .get(key)
                .and_then(Value::as_str)
                .unwrap_or(fallback)
                .to_owned()
        };
        let defaults = LiveVoiceDuplexSettings::default();
        Ok(LiveVoiceDuplexSettings {
            stt_url: string(&voice, "sttUrl", &defaults.stt_url),
            stt_model: string(&voice, "sttModel", &defaults.stt_model),
            stt_api_key: string(&voice, "sttApiKey", &defaults.stt_api_key),
            response_language: string(&voice, "responseLanguage", &defaults.response_language),
            live: LiveVoiceSettings {
                enabled: live
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(defaults.live.enabled),
                provider: match live.get("provider").and_then(Value::as_str) {
                    Some("gemini") => LiveVoiceProvider::Gemini,
                    _ => LiveVoiceProvider::Cascade,
                },
                server_url: string(&live, "serverUrl", &defaults.live.server_url),
                api_key: string(&live, "apiKey", &defaults.live.api_key),
                api_secret: string(&live, "apiSecret", &defaults.live.api_secret),
                tts_voice: string(&live, "ttsVoice", &defaults.live.tts_voice),
                gemini_api_key: string(&live, "geminiApiKey", &defaults.live.gemini_api_key),
                gemini_model: string(&live, "geminiModel", &defaults.live.gemini_model),
            },
        })
    }
}

#[async_trait]
impl LiveVoiceDuplexSettingsPort for WorkspaceLiveVoiceSettings {
    async fn load(&self) -> Result<LiveVoiceDuplexSettings, String> {
        self.load_now()
    }

    async fn save(
        &self,
        settings: LiveVoiceDuplexSettings,
    ) -> Result<LiveVoiceDuplexSettings, String> {
        // The duplex service changes only generated local credentials. Patch
        // those two fields so concurrent unrelated settings edits are not
        // overwritten by an older whole-settings snapshot.
        self.workspace
            .set_settings(json!({"voice":{"live":{
                "apiKey":settings.live.api_key,
                "apiSecret":settings.live.api_secret,
            }}}))
            .map_err(|error| error.to_string())?;
        self.load_now()
    }
}

struct NativeLiveVoiceSttPreflight;

#[async_trait]
impl LiveVoiceSttPreflight for NativeLiveVoiceSttPreflight {
    async fn reachable(&self, stt_url: &str) -> Result<bool, String> {
        let Ok(url) = resolve_transcription_url(stt_url) else {
            return Ok(false);
        };
        let Ok(client) = reqwest::Client::builder()
            .timeout(PREFLIGHT_STT_TIMEOUT)
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
        else {
            return Ok(false);
        };
        Ok(client
            .head(url)
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .is_ok())
    }
}

pub(crate) fn register_persistent_voice_command(
    router: &CommandRouter,
    voice: NativePersistentVoice,
) -> Result<(), ErrorEnvelope> {
    router.register("voice:live-session", move |input| {
        let voice = voice.clone();
        async move {
            voice
                .handle(input.get("input").cloned().unwrap_or(Value::Null))
                .await
        }
    })
}

pub(crate) struct PersistentVoiceWebOperations {
    operations: Arc<dyn WebOperations>,
    voice: NativePersistentVoice,
}

impl PersistentVoiceWebOperations {
    pub(crate) fn new(operations: Arc<dyn WebOperations>, voice: NativePersistentVoice) -> Self {
        Self { operations, voice }
    }
}

#[async_trait]
impl WebOperations for PersistentVoiceWebOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        if method != "liveVoiceSession" {
            return self.operations.call(method, args).await;
        }
        self.voice
            .handle(args.into_iter().next().unwrap_or(Value::Null))
            .await
            .map(WebOperationOutcome::Value)
            .map_err(|error| WebOperationError::with_code(error.error.code, error.error.message))
    }
}

pub(crate) fn live_voice_worker_path(
    packaged: bool,
    resource_dir: &Path,
    application_root: &Path,
) -> PathBuf {
    if packaged {
        resource_dir.join("live-voice/live-voice-sidecar.mjs")
    } else {
        application_root.join("out/live-voice-sidecar.mjs")
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::sync::Arc;

    use crate::CommandRouter;
    use async_trait::async_trait;
    use axum::{Router, http::HeaderMap, routing::head};
    use coterm_contracts::dto::{
        AgentApiVoiceTurnResult, AgentApiVoiceTurnSource, VoiceSessionStatus,
    };
    use coterm_core::{AppEventBus, WorkspaceOperations};
    use coterm_storage::Repository;
    use coterm_voice::live_control::{PersistentVoiceAgent, PersistentVoiceSessionController};
    use coterm_web::server::{WebOperationError, WebOperationOutcome, WebOperations};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::{net::TcpListener, sync::mpsc};

    use super::{
        NativeLiveVoiceSttPreflight, NativePersistentVoice, PersistentVoiceWebOperations,
        WorkspaceLiveVoiceSettings, live_voice_worker_path,
    };
    use coterm_voice::duplex_service::{LiveVoiceDuplexSettingsPort, LiveVoiceSttPreflight};

    struct FixtureAgent;

    #[async_trait]
    impl PersistentVoiceAgent for FixtureAgent {
        async fn turn(&self, utterance: &str) -> Result<Option<AgentApiVoiceTurnResult>, String> {
            Ok(Some(AgentApiVoiceTurnResult {
                epoch: 1,
                text: format!("回答：{utterance}"),
                source: AgentApiVoiceTurnSource::Fast,
                spoken: true,
                target_terminal_id: None,
                target_title: None,
                clarification: None,
            }))
        }

        fn interrupt(&self) {}
    }

    struct Harness {
        _temp: TempDir,
        workspace: WorkspaceOperations,
        voice: NativePersistentVoice,
    }

    impl Harness {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let workspace = WorkspaceOperations::new(
                Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
                "1.5.80-test",
                temp.path(),
                AppEventBus::default(),
            );
            let controller = Arc::new(PersistentVoiceSessionController::new(
                workspace.repository_handle(),
                Arc::new(FixtureAgent),
            ));
            let settings = Arc::new(WorkspaceLiveVoiceSettings {
                workspace: workspace.clone(),
            });
            let voice = NativePersistentVoice::with_ports(controller, settings, None, None);
            Self {
                _temp: temp,
                workspace,
                voice,
            }
        }
    }

    struct UnavailableOperations;

    #[async_trait]
    impl WebOperations for UnavailableOperations {
        async fn call(
            &self,
            _method: &str,
            _args: Vec<Value>,
        ) -> Result<WebOperationOutcome, WebOperationError> {
            Ok(WebOperationOutcome::Unavailable)
        }
    }

    #[tokio::test]
    async fn persistent_voice_desktop_and_web_share_one_durable_fallback_controller() {
        let harness = Harness::new();
        let router = CommandRouter::default();
        super::register_persistent_voice_command(&router, harness.voice.clone()).unwrap();
        let web = PersistentVoiceWebOperations::new(
            Arc::new(UnavailableOperations),
            harness.voice.clone(),
        );

        let started = router
            .invoke("voice:live-session", json!({"input":{"action":"start"}}))
            .await
            .unwrap();
        let id = started["session"]["id"].as_str().unwrap();
        assert_eq!(started["session"]["transport"], "chunked");
        assert_eq!(started["session"]["status"], "listening");
        assert!(started["live"].is_null());
        assert_eq!(
            started["liveFallbackReason"],
            "Speech-to-text URL is not configured; staying on chunked dictation."
        );

        let WebOperationOutcome::Value(turn) = web
            .call(
                "liveVoiceSession",
                vec![json!({"action":"utterance","voiceSessionId":id,"text":"你好"})],
            )
            .await
            .unwrap()
        else {
            panic!("live voice Web RPC must return a value")
        };
        assert_eq!(turn["turn"]["text"], "回答：你好");
        assert_eq!(turn["session"]["status"], "speaking");

        let ended = router
            .invoke(
                "voice:live-session",
                json!({"input":{"action":"end","voiceSessionId":id}}),
            )
            .await
            .unwrap();
        assert_eq!(ended["session"]["status"], "ended");
        let WebOperationOutcome::Value(get) = web
            .call(
                "liveVoiceSession",
                vec![json!({"action":"get","voiceSessionId":id})],
            )
            .await
            .unwrap()
        else {
            panic!("live voice Web RPC must return a value")
        };
        assert_eq!(get["session"]["status"], "ended");
        let stored = harness
            .workspace
            .repository_handle()
            .lock()
            .unwrap()
            .require_voice_session(id)
            .unwrap();
        assert_eq!(stored.status, VoiceSessionStatus::Ended);
        let turns = harness
            .workspace
            .repository_handle()
            .lock()
            .unwrap()
            .list_recent_voice_turns(id, 10)
            .unwrap();
        assert_eq!(turns.len(), 2);
    }

    #[tokio::test]
    async fn live_voice_settings_patch_only_generated_credentials() {
        let harness = Harness::new();
        harness
            .workspace
            .set_settings(json!({
                "voice":{"responseLanguage":"en-US","sttModel":"host-model"}
            }))
            .unwrap();
        let settings = WorkspaceLiveVoiceSettings {
            workspace: harness.workspace.clone(),
        };
        let mut loaded = settings.load().await.unwrap();
        loaded.response_language = "en-US".to_owned();
        loaded.live.api_key = "a".repeat(32);
        loaded.live.api_secret = "s".repeat(32);
        let saved = settings.save(loaded.clone()).await.unwrap();
        assert_eq!(saved.live, loaded.live);
        let raw = harness.workspace.get_settings().unwrap();
        assert_eq!(raw["voice"]["sttModel"], "host-model");
        assert_eq!(raw["voice"]["responseLanguage"], "en-US");
        assert_eq!(raw["voice"]["live"]["apiKey"], "a".repeat(32));
        assert_eq!(raw["voice"]["live"]["apiSecret"], "s".repeat(32));
    }

    #[tokio::test]
    async fn preflight_head_accepts_any_http_status_without_credentials_or_body() {
        let (sender, mut requests) = mpsc::unbounded_channel();
        let app = Router::new().route(
            "/v1/audio/transcriptions",
            head(|headers: HeaderMap| async move {
                sender.send(headers).unwrap();
                axum::http::StatusCode::METHOD_NOT_ALLOWED
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let reachable = NativeLiveVoiceSttPreflight;
        assert!(
            reachable
                .reachable(&format!("http://{address}"))
                .await
                .unwrap()
        );
        let headers = requests.recv().await.unwrap();
        assert_eq!(headers.get("accept").unwrap(), "application/json");
        assert!(headers.get("authorization").is_none());
        assert!(!reachable.reachable("not a URL").await.unwrap());
        server.abort();
    }

    #[test]
    fn live_voice_worker_uses_reviewed_development_and_package_resources() {
        assert_eq!(
            live_voice_worker_path(false, Path::new("/unused"), Path::new("/repo")),
            Path::new("/repo/out/live-voice-sidecar.mjs")
        );
        assert_eq!(
            live_voice_worker_path(true, Path::new("/opt/Coterm"), Path::new("/unused")),
            Path::new("/opt/Coterm/live-voice/live-voice-sidecar.mjs")
        );
    }
}
