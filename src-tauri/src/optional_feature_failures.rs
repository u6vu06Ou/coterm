//! Linux fault-containment acceptance for the two optional sidecars.
//!
//! Each case uses the production fixed command surface and a real bash PTY.
//! Only the executable/runtime dependency is replaced with a bounded fixture;
//! no renderer, process, or generic-invoke test API is exposed in production.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use coterm_browser::{
    BrowserApprovalService, BrowserArtifactStore, BrowserRuntime, BrowserSidecarConfig,
    BrowserSidecarResources,
};
use coterm_contracts::dto::{AgentApiVoiceTurnResult, AgentApiVoiceTurnSource, CreateProjectInput};
use coterm_core::{AppEventBus, ApprovalBroker, WorkspaceOperations};
use coterm_storage::Repository;
use coterm_terminal::PtyManager;
use coterm_voice::duplex_service::{
    LiveVoiceArtifactPort, LiveVoiceDuplexRuntime, LiveVoiceRuntimeFactory, LiveVoiceRuntimeRequest,
};
use coterm_voice::live_control::PersistentVoiceAgent;
use coterm_voice::worker_process::LiveVoiceRuntimeState;
use coterm_voice::worker_protocol::LiveVoiceWorkerCommand;
use serde_json::json;
use tempfile::TempDir;

use crate::CommandRouter;
use crate::browser_commands::{BrowserDesktopRuntime, register_browser_commands};
use crate::live_voice::{NativePersistentVoice, register_persistent_voice_command};
use crate::terminal_bridge::{TerminalBridge, register_terminal_commands};

struct DesktopFixture {
    router: CommandRouter,
    workspace: WorkspaceOperations,
    project_id: String,
    project_path: String,
    _terminal: TerminalBridge,
    _temp: TempDir,
}

impl DesktopFixture {
    fn new() -> Self {
        let temp = TempDir::new().expect("optional-feature fixture directory");
        let project_path = temp.path().join("workspace");
        let home = temp.path().join("home");
        std::fs::create_dir(&project_path).expect("project directory");
        std::fs::create_dir(&home).expect("isolated home");
        let mut repository =
            Repository::open(temp.path().join("ledger.sqlite")).expect("open repository");
        let project = repository
            .create_project(CreateProjectInput {
                name: "Optional feature containment".to_owned(),
                workspace_path: project_path.to_string_lossy().into_owned(),
            })
            .expect("create project");
        let events = AppEventBus::default();
        let workspace = WorkspaceOperations::new(
            repository,
            "1.5.80-optional-feature-test",
            temp.path().join("user-data"),
            events.clone(),
        );
        let manager =
            PtyManager::with_environment(crate::test_support::isolated_pty_environment(&home));
        let terminal = TerminalBridge::with_manager(&workspace, events, manager)
            .expect("real terminal bridge");
        let router = CommandRouter::default();
        register_terminal_commands(&router, &terminal).expect("register fixed terminal commands");
        Self {
            router,
            workspace,
            project_id: project.id,
            project_path: project_path.to_string_lossy().into_owned(),
            _terminal: terminal,
            _temp: temp,
        }
    }

    async fn assert_terminal_round_trip(&self, label: &str) {
        let terminal = self
            .router
            .invoke(
                "terminal:create",
                json!({"input":{
                    "projectId":self.project_id,
                    "profile":crate::test_support::SHELL_PROFILE,
                    "cwd":self.project_path,
                    "title":label,
                }}),
            )
            .await
            .expect("optional failure must not prevent PTY creation");
        let terminal_id = terminal["id"].as_str().expect("terminal id");
        let marker = format!("OPTIONAL_{label}_中文🦀");
        self.router
            .invoke(
                "terminal:write",
                json!({"input":{
                    "terminalId":terminal_id,
                    "data":crate::test_support::print_line(&marker),
                    "source":"human",
                    "waitForShellReady":true,
                }}),
            )
            .await
            .expect("optional failure must not prevent PTY input");
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                let snapshot = self
                    .router
                    .invoke(
                        "terminal:workspace:get",
                        json!({"projectId":self.project_id}),
                    )
                    .await
                    .expect("read real terminal snapshot");
                if snapshot["scrollback"][terminal_id]
                    .as_str()
                    .is_some_and(|output| output.contains(&marker))
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("real bash must still produce output after optional failure");
        self.router
            .invoke("terminal:kill", json!({"input":{"terminalId":terminal_id}}))
            .await
            .expect("terminal cleanup");
    }
}

#[derive(Clone, Copy)]
enum BrowserFailure {
    Missing,
    Crash,
    Timeout,
}

async fn assert_browser_failure_is_contained(failure: BrowserFailure, label: &str) {
    let fixture = DesktopFixture::new();
    let mut owner = None;
    let browser = if matches!(failure, BrowserFailure::Missing) {
        BrowserDesktopRuntime::production(
            &fixture.workspace,
            Arc::new(ApprovalBroker::new()),
            BrowserSidecarResources::new(fixture.workspace.user_data_path().join("missing")),
            Arc::new(std::sync::atomic::AtomicU16::new(0)),
            &AppEventBus::default(),
            true,
            Arc::new(|| None),
        )
    } else {
        let script = fixture.workspace.user_data_path().join("sidecar.mjs");
        std::fs::create_dir_all(script.parent().unwrap()).expect("sidecar fixture directory");
        let source = match failure {
            BrowserFailure::Crash => "process.stdin.once('data', () => process.exit(17));\n",
            BrowserFailure::Timeout => "setInterval(() => {}, 1000);\n",
            BrowserFailure::Missing => unreachable!(),
        };
        std::fs::write(&script, source).expect("write sidecar fixture");
        let config = BrowserSidecarConfig::new("node", &script)
            .with_working_directory(script.parent().unwrap())
            .with_shutdown_timeout(Duration::from_millis(100));
        let store = Arc::new(BrowserArtifactStore::new(
            fixture.workspace.user_data_path().join("browser"),
        ));
        let runtime = Arc::new(BrowserRuntime::new(
            config,
            store,
            BrowserApprovalService::new(),
        ));
        let desktop = BrowserDesktopRuntime::from_parts(
            fixture.workspace.clone(),
            runtime.clone(),
            runtime.secrets().clone(),
            Some(runtime.clone()),
            Arc::new(std::sync::atomic::AtomicU16::new(0)),
            true,
        );
        owner = Some(runtime);
        desktop
    };
    register_browser_commands(&fixture.router, &browser).expect("register browser commands");
    let error = fixture
        .router
        .invoke("browser:session:list", json!({}))
        .await
        .expect_err("fault fixture must report a typed browser failure");
    let expected = match failure {
        BrowserFailure::Missing => "not_enabled",
        BrowserFailure::Crash => "browser_crashed",
        BrowserFailure::Timeout => "timeout",
    };
    assert_eq!(error.error.code, expected);
    fixture.assert_terminal_round_trip(label).await;
    if let Some(owner) = owner {
        owner.shutdown().await;
    }
}

#[tokio::test]
async fn optional_feature_failures_browser_missing_does_not_block_real_terminal() {
    assert_browser_failure_is_contained(BrowserFailure::Missing, "browser-missing").await;
}

#[tokio::test]
async fn optional_feature_failures_browser_crash_does_not_block_real_terminal() {
    assert_browser_failure_is_contained(BrowserFailure::Crash, "browser-crash").await;
}

#[tokio::test]
async fn optional_feature_failures_browser_timeout_does_not_block_real_terminal() {
    assert_browser_failure_is_contained(BrowserFailure::Timeout, "browser-timeout").await;
}

#[derive(Clone, Copy)]
enum VoiceFailure {
    Missing,
    Crash,
    Timeout,
}

struct FixtureAgent;

#[async_trait]
impl PersistentVoiceAgent for FixtureAgent {
    async fn turn(&self, utterance: &str) -> Result<Option<AgentApiVoiceTurnResult>, String> {
        Ok(Some(AgentApiVoiceTurnResult {
            epoch: 1,
            text: format!("分段回覆：{utterance}"),
            source: AgentApiVoiceTurnSource::Fast,
            spoken: true,
            target_terminal_id: None,
            target_title: None,
            clarification: None,
        }))
    }

    fn interrupt(&self) {}
}

struct FixtureArtifact(PathBuf);

#[async_trait]
impl LiveVoiceArtifactPort for FixtureArtifact {
    async fn ensure_livekit_server(&self) -> Result<PathBuf, String> {
        Ok(self.0.clone())
    }
}

struct FaultVoiceFactory {
    failure: VoiceFailure,
    stops: Arc<AtomicUsize>,
}

#[async_trait]
impl LiveVoiceRuntimeFactory for FaultVoiceFactory {
    async fn create(
        &self,
        request: LiveVoiceRuntimeRequest,
    ) -> Result<Arc<dyn LiveVoiceDuplexRuntime>, String> {
        if matches!(self.failure, VoiceFailure::Missing) {
            return Err("missing fixture runtime".to_owned());
        }
        Ok(Arc::new(FaultVoiceRuntime {
            failure: self.failure,
            request,
            stopped: AtomicBool::new(false),
            stops: self.stops.clone(),
        }))
    }
}

struct FaultVoiceRuntime {
    failure: VoiceFailure,
    request: LiveVoiceRuntimeRequest,
    stopped: AtomicBool,
    stops: Arc<AtomicUsize>,
}

#[async_trait]
impl LiveVoiceDuplexRuntime for FaultVoiceRuntime {
    async fn start(&self) -> LiveVoiceRuntimeState {
        match self.failure {
            VoiceFailure::Crash => {
                let listener = self.request.on_state_changed.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(25)).await;
                    listener(
                        LiveVoiceRuntimeState::Degraded,
                        Some("fixture worker crashed".to_owned()),
                    );
                });
                LiveVoiceRuntimeState::Ready
            }
            VoiceFailure::Timeout => {
                tokio::time::sleep(Duration::from_millis(75)).await;
                LiveVoiceRuntimeState::Degraded
            }
            VoiceFailure::Missing => unreachable!(),
        }
    }

    async fn stop(&self) {
        if !self.stopped.swap(true, Ordering::AcqRel) {
            self.stops.fetch_add(1, Ordering::AcqRel);
        }
    }

    async fn send(&self, _command: LiveVoiceWorkerCommand) -> bool {
        !self.stopped.load(Ordering::Acquire)
    }
}

async fn wait_for_chunked(router: &CommandRouter, voice_session_id: &str) {
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let result = router
                .invoke(
                    "voice:live-session",
                    json!({"input":{"action":"get","voiceSessionId":voice_session_id}}),
                )
                .await
                .expect("read voice session after runtime failure");
            if result["session"]["transport"] == "chunked" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("voice crash must degrade to chunked dictation");
}

async fn assert_voice_failure_is_contained(failure: VoiceFailure, label: &str) {
    let fixture = DesktopFixture::new();
    let preflight = axum::Router::new().route(
        "/v1/audio/transcriptions",
        axum::routing::head(|| async { axum::http::StatusCode::NO_CONTENT }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind loopback STT fixture");
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        axum::serve(listener, preflight).await.unwrap();
    });
    fixture
        .workspace
        .set_settings(json!({"voice":{
            "sttUrl":format!("http://{address}"),
            "live":{"enabled":true},
        }}))
        .expect("enable live voice against isolated preflight");
    let stops = Arc::new(AtomicUsize::new(0));
    let voice = NativePersistentVoice::for_test_with_runtime(
        &fixture.workspace,
        Arc::new(FixtureAgent),
        Some(Arc::new(FaultVoiceFactory {
            failure,
            stops: stops.clone(),
        })),
        Some(Arc::new(FixtureArtifact(
            fixture.workspace.user_data_path().join("livekit-server"),
        ))),
    );
    register_persistent_voice_command(&fixture.router, voice.clone())
        .expect("register persistent voice command");
    let started = tokio::time::timeout(
        Duration::from_secs(3),
        fixture
            .router
            .invoke("voice:live-session", json!({"input":{"action":"start"}})),
    )
    .await
    .expect("voice startup failure must have a bounded result")
    .expect("startup failures degrade instead of rejecting the command");
    let voice_session_id = started["session"]["id"].as_str().unwrap();
    if matches!(failure, VoiceFailure::Crash) {
        assert_eq!(started["session"]["transport"], "livekit");
        wait_for_chunked(&fixture.router, voice_session_id).await;
    } else {
        assert_eq!(started["session"]["transport"], "chunked");
        assert!(started["liveFallbackReason"].as_str().is_some());
    }
    assert_eq!(
        fixture
            .workspace
            .repository_handle()
            .lock()
            .unwrap()
            .require_voice_session(voice_session_id)
            .unwrap()
            .transport,
        "chunked"
    );
    let turn = fixture
        .router
        .invoke(
            "voice:live-session",
            json!({"input":{
                "action":"utterance",
                "voiceSessionId":voice_session_id,
                "text":"故障後仍可使用",
            }}),
        )
        .await
        .expect("chunked fallback must remain functional");
    assert_eq!(turn["turn"]["text"], "分段回覆：故障後仍可使用");
    fixture.assert_terminal_round_trip(label).await;
    voice.shutdown().await;
    if !matches!(failure, VoiceFailure::Missing) {
        assert!(
            stops.load(Ordering::Acquire) >= 1,
            "failed runtime must stop"
        );
    }
    server.abort();
}

#[tokio::test]
async fn optional_feature_failures_voice_missing_degrades_and_preserves_real_terminal() {
    assert_voice_failure_is_contained(VoiceFailure::Missing, "voice-missing").await;
}

#[tokio::test]
async fn optional_feature_failures_voice_crash_degrades_and_preserves_real_terminal() {
    assert_voice_failure_is_contained(VoiceFailure::Crash, "voice-crash").await;
}

#[tokio::test]
async fn optional_feature_failures_voice_timeout_degrades_and_preserves_real_terminal() {
    assert_voice_failure_is_contained(VoiceFailure::Timeout, "voice-timeout").await;
}

#[test]
fn optional_feature_failures_fixture_does_not_add_a_public_test_command() {
    let source = include_str!("command_surface.rs");
    for forbidden in [
        "optional-feature",
        "browser-fault",
        "voice-fault",
        "debug:sidecar",
    ] {
        assert!(!source.contains(forbidden));
    }
}
