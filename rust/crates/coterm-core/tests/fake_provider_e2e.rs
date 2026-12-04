#![cfg(unix)]

use std::{
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex},
    time::Duration,
};

use coterm_contracts::dto::{
    CreateConversationInput, CreateProjectInput, EventType, MessageInput, ProviderSessionStatus,
};
use coterm_core::{
    AppEvent, AppEventBus, ApprovalBroker, ApprovalSignalKind, ApprovalSignalState, EventChannel,
    HandoffManager, ProviderAdapter, RunCoordinator,
};
use coterm_providers::{ClaudeAdapter, CodexAppServer};
use coterm_storage::Repository;
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::mpsc;

#[derive(Clone)]
struct Fixture {
    repository: Arc<Mutex<Repository>>,
    conversation_id: String,
}

impl Fixture {
    fn new(workspace: &Path) -> Self {
        let mut repository = Repository::open_in_memory().unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "fake provider e2e".to_owned(),
                workspace_path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        let conversation = repository
            .create_conversation(CreateConversationInput {
                project_id: project.id,
                name: "native subprocess lifecycle".to_owned(),
                provider: "claude-official".to_owned(),
            })
            .unwrap();
        Self {
            repository: Arc::new(Mutex::new(repository)),
            conversation_id: conversation.id,
        }
    }

    fn message(&self, profile_id: &str, text: &str) -> MessageInput {
        MessageInput {
            conversation_id: self.conversation_id.clone(),
            profile_id: profile_id.to_owned(),
            text: text.to_owned(),
            attachment_ids: Vec::new(),
            native_workflow: None,
        }
    }

    fn events(&self) -> Vec<coterm_contracts::dto::NormalizedEvent> {
        self.repository
            .lock()
            .unwrap()
            .list_events(&self.conversation_id, u32::MAX)
            .unwrap()
    }

    async fn wait_for_event(&self, expected: EventType, count: usize) {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let actual = self
                    .events()
                    .iter()
                    .filter(|event| event.event_type == expected)
                    .count();
                if actual == count {
                    break;
                }
                assert!(actual < count, "unexpected extra {expected:?} events");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {expected:?} x{count}"));
    }
}

fn executable(root: &Path, name: &str, body: &str) -> PathBuf {
    let path = root.join(name);
    fs::write(&path, format!("#!/bin/bash\nset -eu\n{body}\n")).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

fn fake_sdk(root: &Path) -> PathBuf {
    executable(
        root,
        "fake-agent-sdk.sh",
        r##"
IFS= read -r start
printf '%s\n' "$start" > sdk-start.log
run_id=${start#*\"runId\":\"}
run_id=${run_id%%\"*}
printf '{"type":"approval.request","runId":"%s","requestId":"sidecar-approval","toolName":"Bash","input":{"command":"pwd"},"options":{"title":"Run command?","toolUseId":"tool-1","suggestions":[]}}\n' "$run_id"
IFS= read -r approval
printf '%s\n' "$approval" > sdk-approval.log
printf '{"type":"input.request","runId":"%s","requestId":"sidecar-input","toolName":"AskUserQuestion","input":{"questions":[{"question":"Which approach?","header":"Approach"}]},"options":{"toolUseId":"tool-2"}}\n' "$run_id"
IFS= read -r answer
printf '%s\n' "$answer" > sdk-input.log
printf '{"type":"record","runId":"%s","record":{"type":"system","subtype":"init","session_id":"actual-session"}}\n' "$run_id"
printf '{"type":"record","runId":"%s","record":{"type":"assistant","session_id":"actual-session","message":{"content":[{"type":"text","text":"working"}]}}}\n' "$run_id"
printf '{"type":"record","runId":"%s","record":{"type":"result","session_id":"actual-session","result":"done","usage":{"input_tokens":12,"output_tokens":7}}}\n' "$run_id"
printf '{"type":"result","runId":"%s","sessionId":"actual-session","finalText":"done","usage":{"input_tokens":12,"output_tokens":7}}\n' "$run_id"
"##,
    )
}

fn fake_codex(root: &Path) -> PathBuf {
    let script = r##"
printf '%s\n' "$$" > __CODEX_PID__
trap 'exit 0' TERM INT
while IFS= read -r line; do
  printf '%s\n' "$line" >> __CODEX_LOG__
  case "$line" in
    *'"method":"initialize"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"thread/start"'*|*'"method":"thread/resume"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{"thread":{"id":"thread-e2e"}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*)
      rest=${line#*\"id\":}; id=${rest%%,*}
      printf '{"id":%s,"result":{"turn":{"id":"turn-e2e"}}}\n' "$id"
      printf 'started\n' > __CODEX_READY__
      # Deliberately never complete this turn. Cancellation must not wait for an
      # interrupt acknowledgement from an unresponsive app-server.
      ;;
    *'"method":"turn/interrupt"'*)
      printf '%s\n' "$line" > __CODEX_INTERRUPT__
      ;;
  esac
done
"##
    .replace("__CODEX_PID__", &root.join("codex.pid").to_string_lossy())
    .replace("__CODEX_LOG__", &root.join("codex.log").to_string_lossy())
    .replace(
        "__CODEX_READY__",
        &root.join("codex-ready.log").to_string_lossy(),
    )
    .replace(
        "__CODEX_INTERRUPT__",
        &root.join("codex-interrupt.log").to_string_lossy(),
    );
    executable(root, "fake-codex.sh", &script)
}

async fn wait_for_file(path: &Path) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !path.exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {}", path.display()));
}

async fn wait_for_stream_events(events: &Arc<Mutex<Vec<AppEvent>>>, count: usize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if events.lock().unwrap().len() == count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {count} stream events"));
}

#[tokio::test]
async fn fake_provider_e2e_launch_events_ledger_approval_handoff_and_cancel() {
    let root = TempDir::new().unwrap();
    let fixture = Fixture::new(root.path());
    let bus = AppEventBus::default();
    let mut subscription = bus.subscribe();
    let streamed = Arc::new(Mutex::new(Vec::new()));
    let collector = tokio::spawn({
        let streamed = Arc::clone(&streamed);
        async move {
            while let Ok(event) = subscription.recv().await {
                if event.channel == EventChannel::Stream {
                    streamed.lock().unwrap().push(event);
                }
            }
        }
    });

    let approvals = Arc::new(ApprovalBroker::new());
    let (signals_tx, mut signals_rx) = mpsc::unbounded_channel();
    let _signal_subscription = approvals.on_signal(move |signal| {
        let _ = signals_tx.send(signal);
    });
    let claude = Arc::new(ClaudeAdapter::default().with_agent_sdk_runtime(
        approvals.clone(),
        "/bin/bash",
        fake_sdk(root.path()),
    ));
    let codex = Arc::new(
        CodexAppServer::new("codex-official", approvals.clone())
            .with_executable(fake_codex(root.path())),
    );
    let coordinator = RunCoordinator::new(
        Arc::clone(&fixture.repository),
        bus,
        vec![
            claude as Arc<dyn ProviderAdapter>,
            codex as Arc<dyn ProviderAdapter>,
        ],
        Arc::new(HandoffManager::new(Arc::clone(&fixture.repository))),
    );

    coordinator
        .send(fixture.message("claude-official", "launch the interactive agent"))
        .await
        .unwrap();

    let approval = tokio::time::timeout(Duration::from_secs(5), signals_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(approval.kind, ApprovalSignalKind::Approval);
    assert_eq!(approval.state, ApprovalSignalState::Pending);
    approvals
        .resolve_approval_command(json!({
            "requestId": approval.request_id,
            "decision": "accept"
        }))
        .unwrap();
    let resolved = signals_rx.recv().await.unwrap();
    assert_eq!(resolved.state, ApprovalSignalState::Resolved);
    assert_eq!(resolved.request_id, approval.request_id);

    let input = tokio::time::timeout(Duration::from_secs(5), signals_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(input.kind, ApprovalSignalKind::Input);
    assert_eq!(input.state, ApprovalSignalState::Pending);
    approvals
        .resolve_user_input_command(json!({
            "requestId": input.request_id,
            "answers": {"Approach": ["Native Agent SDK"]}
        }))
        .unwrap();
    let answered = signals_rx.recv().await.unwrap();
    assert_eq!(answered.state, ApprovalSignalState::Resolved);
    fixture.wait_for_event(EventType::AssistantFinal, 1).await;

    let sdk_approval: Value =
        serde_json::from_str(&fs::read_to_string(root.path().join("sdk-approval.log")).unwrap())
            .unwrap();
    assert_eq!(sdk_approval["type"], "interaction.resolve");
    assert_eq!(sdk_approval["requestId"], "sidecar-approval");
    assert_eq!(sdk_approval["resolution"]["behavior"], "allow");
    let sdk_input: Value =
        serde_json::from_str(&fs::read_to_string(root.path().join("sdk-input.log")).unwrap())
            .unwrap();
    assert_eq!(
        sdk_input["resolution"]["updatedInput"]["answers"]["Approach"],
        "Native Agent SDK"
    );
    let claude_session = fixture
        .repository
        .lock()
        .unwrap()
        .find_provider_session(&fixture.conversation_id, "claude-official")
        .unwrap()
        .unwrap();
    assert_eq!(claude_session.status, ProviderSessionStatus::Idle);
    assert_eq!(
        claude_session.native_session_id.as_deref(),
        Some("actual-session")
    );

    let codex_turn = coordinator
        .send(fixture.message("codex-official", "stall until cancellation"))
        .await
        .unwrap();
    if tokio::time::timeout(Duration::from_secs(5), async {
        while !root.path().join("codex-ready.log").exists() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .is_err()
    {
        panic!(
            "Codex turn did not start; log={:?}; events={:#?}",
            fs::read_to_string(root.path().join("codex.log")),
            fixture.events()
        );
    }
    coordinator.cancel(&codex_turn.turn_id);
    fixture.wait_for_event(EventType::Warning, 1).await;

    let ledger = fixture.events();
    let event_types = ledger
        .iter()
        .map(|event| event.event_type)
        .collect::<Vec<_>>();
    assert_eq!(
        event_types,
        [
            EventType::UserMessage,
            EventType::ApprovalRequested,
            EventType::ApprovalResolved,
            EventType::UserInputRequested,
            EventType::UserInputResolved,
            EventType::AssistantProgress,
            EventType::AssistantProgress,
            EventType::AssistantFinal,
            EventType::UserMessage,
            EventType::AssistantProgress,
            EventType::Warning,
        ]
    );
    assert!(ledger[1].payload["requestId"].as_str().is_some());
    assert_eq!(ledger[8].payload["text"], "stall until cancellation");
    assert!(ledger[9].summary.contains("Handoff prepared"));
    assert_eq!(
        ledger[9].payload["handoff"]["sourceProfile"],
        "claude-official"
    );
    assert_eq!(
        ledger[9].payload["handoff"]["targetProfile"],
        "codex-official"
    );
    assert_eq!(ledger[10].turn_id, codex_turn.turn_id);
    assert_eq!(ledger[10].payload["code"], "cancelled");
    assert_eq!(ledger[10].payload["terminal"], true);
    assert!(ledger[10].summary.contains("cancelled"));

    wait_for_stream_events(&streamed, ledger.len()).await;
    let streamed = {
        let events = streamed.lock().unwrap();
        events
            .iter()
            .map(|event| event.payload.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(streamed.len(), ledger.len());
    for (published, persisted) in streamed.iter().zip(&ledger) {
        assert_eq!(published["id"], persisted.id);
        assert_eq!(published["type"], json!(persisted.event_type));
    }

    let codex_log = fs::read_to_string(root.path().join("codex.log")).unwrap();
    assert!(codex_log.contains("<provider_handoff"));
    assert!(codex_log.contains("stall until cancellation"));
    let codex_session = fixture
        .repository
        .lock()
        .unwrap()
        .find_provider_session(&fixture.conversation_id, "codex-official")
        .unwrap()
        .unwrap();
    assert_eq!(codex_session.status, ProviderSessionStatus::Idle);
    assert_eq!(
        codex_session.native_session_id.as_deref(),
        Some("thread-e2e")
    );

    let (handoffs, source, target, turn_statuses) = fixture
        .repository
        .lock()
        .unwrap()
        .database()
        .connection()
        .query_row(
            "SELECT (SELECT COUNT(*) FROM handoffs),
                    (SELECT MIN(source_profile) FROM handoffs),
                    (SELECT MIN(target_profile) FROM handoffs),
                    (SELECT GROUP_CONCAT(DISTINCT status) FROM turns)",
            [],
            |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(handoffs, 1);
    assert_eq!(source, "claude-official");
    assert_eq!(target, "codex-official");
    let mut turn_statuses = turn_statuses.split(',').collect::<Vec<_>>();
    turn_statuses.sort_unstable();
    assert_eq!(turn_statuses, ["cancelled", "completed"]);

    coordinator.dispose().await;
    wait_for_file(&root.path().join("codex-interrupt.log")).await;
    let codex_pid = fs::read_to_string(root.path().join("codex.pid")).unwrap();
    tokio::time::timeout(Duration::from_secs(3), async {
        loop {
            let alive = Command::new("kill")
                .args(["-0", codex_pid.trim()])
                .stderr(Stdio::null())
                .status()
                .unwrap()
                .success();
            if !alive {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("Codex subprocess exited after cancellation and dispose");
    collector.abort();
    let _ = collector.await;
}
