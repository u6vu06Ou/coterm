//! One-shot read-aloud orchestration shared by desktop IPC and mobile Web RPC.
//!
//! The terminal ID is the only caller-owned value. Transcript/session lookup,
//! scrollback, summary credentials, and Edge synthesis all remain host-owned.
//! Audio failure deliberately leaves the readable script available for the
//! renderer's speechSynthesis fallback.

use std::{
    collections::HashSet,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};

use coterm_terminal::TranscriptRole;
use coterm_voice::{
    edge_tts::EdgeTts,
    read_aloud::{
        ReadAloudHttp, ReadAloudMessage, ReadAloudResult, ReadAloudRole, ReadAloudTts,
        ReqwestReadAloudHttp, SCROLLBACK_CAP_UTF16, prepare_read_aloud,
    },
};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{CommandRouter, terminal_bridge::TerminalBridge};

const READ_ALOUD_GLOBAL_LIMIT: usize = 2;
const READ_ALOUD_OVERALL: Duration = Duration::from_secs(120);

type SharedHttp = Arc<RwLock<Arc<dyn ReadAloudHttp>>>;
type SharedTts = Arc<RwLock<Arc<dyn ReadAloudTts>>>;
type InFlight = Arc<Mutex<HashSet<String>>>;

#[derive(Clone)]
pub(crate) struct TerminalReadAloud {
    http: SharedHttp,
    tts: SharedTts,
    in_flight: InFlight,
}

impl TerminalReadAloud {
    pub(crate) fn new() -> Self {
        Self {
            http: Arc::new(RwLock::new(Arc::new(ReqwestReadAloudHttp::new()))),
            tts: Arc::new(RwLock::new(Arc::new(EdgeTts::new()))),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub(crate) async fn request(&self, terminals: &TerminalBridge, input: Value) -> Value {
        self.request_with_deadline(terminals, input, READ_ALOUD_OVERALL)
            .await
    }

    async fn request_with_deadline(
        &self,
        terminals: &TerminalBridge,
        input: Value,
        overall: Duration,
    ) -> Value {
        let Some(terminal_id) = input
            .as_str()
            .filter(|id| id.len() == 36 && Uuid::parse_str(id).is_ok())
            .map(ToOwned::to_owned)
        else {
            return failure("invalid_input");
        };
        let Some(terminal) = terminals.terminal_info(&terminal_id) else {
            return failure("terminal_not_found");
        };
        if terminal.agent_profile.is_none() {
            return failure("not_agent_pane");
        }
        let permit = {
            let Ok(mut active) = self.in_flight.lock() else {
                return failure("read_aloud_failed");
            };
            if active.contains(&terminal_id) || active.len() >= READ_ALOUD_GLOBAL_LIMIT {
                return failure("busy");
            }
            active.insert(terminal_id.clone());
            ReadAloudPermit {
                terminal_id,
                active: self.in_flight.clone(),
            }
        };
        let http = self
            .http
            .read()
            .map(|http| http.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        let tts = self
            .tts
            .read()
            .map(|tts| tts.clone())
            .unwrap_or_else(|poisoned| poisoned.into_inner().clone());
        let pipeline = async {
            // Transcript discovery/read failures intentionally fall back to the
            // bounded live scrollback, exactly like the Electron host.
            let messages = terminals
                .native_transcript(&permit.terminal_id)
                .await
                .map(|transcript| {
                    transcript
                        .messages
                        .into_iter()
                        .map(|message| ReadAloudMessage {
                            role: match message.role {
                                TranscriptRole::User => ReadAloudRole::User,
                                TranscriptRole::Assistant => ReadAloudRole::Assistant,
                            },
                            text: message.text,
                        })
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let scrollback = terminals
                .read_aloud_scrollback_tail(&permit.terminal_id, SCROLLBACK_CAP_UTF16)
                .unwrap_or_default();
            prepare_read_aloud(
                &messages,
                Some(&scrollback),
                http.as_ref(),
                Some(tts.as_ref()),
            )
            .await
        };
        let result = match tokio::time::timeout(overall, pipeline).await {
            Ok(result) => result,
            Err(_) => {
                // Never log the underlying error: request/SSML bodies may be
                // echoed by network libraries or upstream errors.
                tracing::warn!(
                    target = "coterm::app",
                    code = "read-aloud.failed",
                    error_name = "Error",
                    "Read-aloud failed before the pipeline could answer"
                );
                return failure("read_aloud_failed");
            }
        };
        serde_json::to_value(result).unwrap_or_else(|_| failure("read_aloud_failed"))
    }

    #[cfg(test)]
    fn replace_ports(&self, http: Arc<dyn ReadAloudHttp>, tts: Arc<dyn ReadAloudTts>) {
        *self
            .http
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = http;
        *self
            .tts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = tts;
    }
}

struct ReadAloudPermit {
    terminal_id: String,
    active: InFlight,
}

impl Drop for ReadAloudPermit {
    fn drop(&mut self) {
        if let Ok(mut active) = self.active.lock() {
            active.remove(&self.terminal_id);
        }
    }
}

fn failure(error: &str) -> Value {
    serde_json::to_value(ReadAloudResult {
        ok: false,
        script: None,
        model: None,
        source: None,
        audio: None,
        error: Some(error.to_owned()),
    })
    .unwrap_or_else(|_| json!({"ok":false,"error":"read_aloud_failed"}))
}

pub(crate) fn register_read_aloud_command(
    router: &CommandRouter,
    terminals: &TerminalBridge,
) -> Result<(), coterm_contracts::ErrorEnvelope> {
    let terminals = terminals.clone();
    router.register("terminal:read-aloud", move |input| {
        let terminals = terminals.clone();
        async move {
            let input = input.get("terminalId").cloned().unwrap_or(Value::Null);
            Ok(terminals.read_aloud(input).await)
        }
    })
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, time::Duration};

    use async_trait::async_trait;
    use coterm_contracts::dto::{CreateProjectInput, TerminalCreateInput};
    use coterm_core::{AppEventBus, WorkspaceOperations};
    use coterm_storage::Repository;
    use coterm_terminal::PtyManager;
    use coterm_voice::read_aloud::{
        ReadAloudHttp, ReadAloudHttpRequest, ReadAloudHttpResponse, ReadAloudTts,
    };
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use tokio::sync::{Notify, mpsc};

    use super::TerminalReadAloud;
    use crate::{CommandRouter, terminal_bridge::TerminalBridge};

    struct StubHttp;

    #[async_trait]
    impl ReadAloudHttp for StubHttp {
        async fn post(
            &self,
            _request: ReadAloudHttpRequest,
        ) -> Result<ReadAloudHttpResponse, String> {
            Ok(ReadAloudHttpResponse {
                status: 200,
                body: json!({"content":[{"type":"text","text":"三項修改都完成了。"}]}).to_string(),
            })
        }
    }

    struct HangingHttp;

    #[async_trait]
    impl ReadAloudHttp for HangingHttp {
        async fn post(
            &self,
            _request: ReadAloudHttpRequest,
        ) -> Result<ReadAloudHttpResponse, String> {
            std::future::pending().await
        }
    }

    struct StubTts;

    #[async_trait]
    impl ReadAloudTts for StubTts {
        async fn synthesize_mp3(&self, _text: &str, _voice: &str) -> Result<Vec<u8>, String> {
            Ok(vec![0xff, 0xfb, 0x90, 0x00])
        }
    }

    struct FailingTts;

    #[async_trait]
    impl ReadAloudTts for FailingTts {
        async fn synthesize_mp3(&self, _text: &str, _voice: &str) -> Result<Vec<u8>, String> {
            Err("upstream failed".to_owned())
        }
    }

    struct BlockingTts {
        started: mpsc::UnboundedSender<()>,
        release: Arc<Notify>,
    }

    #[async_trait]
    impl ReadAloudTts for BlockingTts {
        async fn synthesize_mp3(&self, _text: &str, _voice: &str) -> Result<Vec<u8>, String> {
            self.started
                .send(())
                .map_err(|_| "test closed".to_owned())?;
            self.release.notified().await;
            Ok(vec![0xff, 0xfb])
        }
    }

    struct Fixture {
        _root: TempDir,
        router: CommandRouter,
        bridge: TerminalBridge,
        project_id: String,
        project_path: String,
        read_aloud: TerminalReadAloud,
    }

    impl Fixture {
        fn new(http: Arc<dyn ReadAloudHttp>, tts: Arc<dyn ReadAloudTts>) -> Self {
            let root = TempDir::new().unwrap();
            let project_path = root.path().join("workspace");
            let home = root.path().join("home");
            std::fs::create_dir(&project_path).unwrap();
            std::fs::create_dir(&home).unwrap();
            let mut repository = Repository::open(root.path().join("ledger.sqlite")).unwrap();
            let project = repository
                .create_project(CreateProjectInput {
                    name: "Read aloud".to_owned(),
                    workspace_path: project_path.to_string_lossy().into_owned(),
                })
                .unwrap();
            let events = AppEventBus::default();
            let operations = WorkspaceOperations::new(
                repository,
                "1.5.80-test",
                root.path().join("user-data"),
                events.clone(),
            );
            let manager =
                PtyManager::with_environment(crate::test_support::isolated_pty_environment(&home));
            let bridge = TerminalBridge::with_manager(&operations, events, manager).unwrap();
            bridge.replace_transcripts_for_read_aloud_test(&home);
            let read_aloud = bridge.read_aloud_coordinator();
            read_aloud.replace_ports(http, tts);
            let router = CommandRouter::default();
            crate::terminal_bridge::register_terminal_commands(&router, &bridge).unwrap();
            Self {
                _root: root,
                router,
                bridge,
                project_id: project.id,
                project_path: project_path.to_string_lossy().into_owned(),
                read_aloud,
            }
        }

        async fn create(&self, agent: bool) -> String {
            let input = TerminalCreateInput {
                project_id: self.project_id.clone(),
                profile: crate::test_support::shell_profile(),
                cwd: self.project_path.clone(),
                title: Some("Read-aloud fixture".to_owned()),
                is_agent: agent,
                agent_profile: agent.then_some("claude-local".to_owned()),
                ..Default::default()
            };
            self.bridge
                .create(serde_json::to_value(input).unwrap())
                .await
                .unwrap()["id"]
                .as_str()
                .unwrap()
                .to_owned()
        }

        async fn put_scrollback(&self, terminal_id: &str, text: &str) {
            self.bridge
                .write(json!({
                    "terminalId":terminal_id,
                    "data":crate::test_support::print_line(&format!("{text} ")),
                    "source":"human",
                    "waitForShellReady":true
                }))
                .unwrap();
            tokio::time::timeout(Duration::from_secs(8), async {
                loop {
                    if self
                        .bridge
                        .read_aloud_scrollback_tail(terminal_id, 30_000)
                        .is_some_and(|tail| tail.contains(text))
                    {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            })
            .await
            .unwrap();
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            self.bridge.shutdown();
        }
    }

    fn invalid_input() -> Value {
        json!({"ok":false,"error":"invalid_input"})
    }

    #[tokio::test]
    async fn terminal_read_aloud_desktop_guards_fallback_audio_and_script_contract() {
        let fixture = Fixture::new(Arc::new(StubHttp), Arc::new(StubTts));
        assert_eq!(
            fixture.read_aloud.request(&fixture.bridge, json!(7)).await,
            invalid_input()
        );
        assert_eq!(
            fixture
                .read_aloud
                .request(
                    &fixture.bridge,
                    json!(uuid::Uuid::new_v4().simple().to_string()),
                )
                .await,
            invalid_input()
        );
        let missing = uuid::Uuid::new_v4().to_string();
        assert_eq!(
            fixture
                .read_aloud
                .request(&fixture.bridge, json!(missing))
                .await,
            json!({"ok":false,"error":"terminal_not_found"})
        );
        let plain = fixture.create(false).await;
        assert_eq!(
            fixture
                .read_aloud
                .request(&fixture.bridge, json!(plain))
                .await,
            json!({"ok":false,"error":"not_agent_pane"})
        );
        let terminal_id = fixture.create(true).await;
        fixture.put_scrollback(&terminal_id, "完成三項修改").await;
        let response = fixture
            .router
            .invoke("terminal:read-aloud", json!({"terminalId":terminal_id}))
            .await
            .unwrap();
        assert_eq!(response["ok"], true);
        assert_eq!(response["script"], "三項修改都完成了。");
        assert_eq!(response["source"], "scrollback");
        assert_eq!(response["audio"]["mime"], "audio/mpeg");
        assert_eq!(response["audio"]["bytes"], 4);
        assert_eq!(response["audio"]["voice"], "zh-TW-HsiaoChenNeural");
        assert!(response["audio"]["base64"].as_str().unwrap().len() > 4);
    }

    #[tokio::test]
    async fn terminal_read_aloud_tts_failure_retains_script_without_audio() {
        let fixture = Fixture::new(Arc::new(StubHttp), Arc::new(FailingTts));
        let terminal_id = fixture.create(true).await;
        fixture.put_scrollback(&terminal_id, "已完成").await;
        let response = fixture
            .read_aloud
            .request(&fixture.bridge, json!(terminal_id))
            .await;
        assert_eq!(response["ok"], true);
        assert_eq!(response["script"], "三項修改都完成了。");
        assert!(response.get("audio").is_none());
    }

    #[tokio::test]
    async fn terminal_read_aloud_overall_timeout_releases_the_pane_lock() {
        let fixture = Fixture::new(Arc::new(HangingHttp), Arc::new(StubTts));
        let terminal_id = fixture.create(true).await;
        fixture.put_scrollback(&terminal_id, "可朗讀內容").await;
        // Only the deadline is virtual; PTY setup above still uses wall time.
        // This verifies expiry and lock release without racing a loaded host.
        tokio::time::pause();
        let response = fixture
            .read_aloud
            .request_with_deadline(
                &fixture.bridge,
                json!(terminal_id.clone()),
                Duration::from_millis(20),
            )
            .await;
        tokio::time::resume();
        assert_eq!(response, json!({"ok":false,"error":"read_aloud_failed"}));
        fixture
            .read_aloud
            .replace_ports(Arc::new(StubHttp), Arc::new(StubTts));
        assert_eq!(
            fixture
                .read_aloud
                .request(&fixture.bridge, json!(terminal_id))
                .await["ok"],
            true
        );
    }

    #[tokio::test]
    async fn terminal_read_aloud_enforces_pane_and_global_busy_locks_and_releases_them() {
        let (started, mut started_rx) = mpsc::unbounded_channel();
        let release = Arc::new(Notify::new());
        let fixture = Fixture::new(
            Arc::new(StubHttp),
            Arc::new(BlockingTts {
                started,
                release: release.clone(),
            }),
        );
        let first = fixture.create(true).await;
        let second = fixture.create(true).await;
        let third = fixture.create(true).await;
        for id in [&first, &second, &third] {
            fixture.put_scrollback(id, "可朗讀內容").await;
        }
        let call = |id: String| {
            let router = fixture.router.clone();
            tokio::spawn(async move {
                router
                    .invoke("terminal:read-aloud", json!({"terminalId":id}))
                    .await
                    .unwrap()
            })
        };
        let first_call = call(first.clone());
        started_rx.recv().await.unwrap();
        assert_eq!(
            fixture
                .read_aloud
                .request(&fixture.bridge, json!(first))
                .await,
            json!({"ok":false,"error":"busy"})
        );
        let second_call = call(second);
        started_rx.recv().await.unwrap();
        assert_eq!(
            fixture
                .read_aloud
                .request(&fixture.bridge, json!(third.clone()))
                .await,
            json!({"ok":false,"error":"busy"})
        );
        release.notify_waiters();
        assert_eq!(first_call.await.unwrap()["ok"], true);
        assert_eq!(second_call.await.unwrap()["ok"], true);
        fixture
            .read_aloud
            .replace_ports(Arc::new(StubHttp), Arc::new(StubTts));
        assert_eq!(
            fixture
                .read_aloud
                .request(&fixture.bridge, json!(third))
                .await["ok"],
            true
        );
    }
}
