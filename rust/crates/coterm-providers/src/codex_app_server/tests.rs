use std::{
    collections::{BTreeMap, VecDeque},
    fs,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

use async_trait::async_trait;
use coterm_core::{
    ProviderApprovalDecision, ProviderApprovalFuture, ProviderEventSink, ProviderInputFuture,
    ProviderInteractionBroker, ProviderPermissionPreset, ProviderRunMode,
};
use tempfile::TempDir;

use super::*;
use crate::profiles_config::{ClaudeProfile, ReasoningEffort};

mod fake_process;

const THREAD: &str = "11111111-1111-4111-8111-111111111111";
const TURN: &str = "turn-1";

#[derive(Default)]
struct RecordingEvents {
    events: Mutex<Vec<ProviderEvent>>,
}

#[async_trait]
impl ProviderEventSink for RecordingEvents {
    async fn emit(&self, event: ProviderEvent) -> ProviderResult<()> {
        lock(&self.events).push(event);
        Ok(())
    }
}

impl RecordingEvents {
    fn snapshot(&self) -> Vec<ProviderEvent> {
        lock(&self.events).clone()
    }
}

#[derive(Default)]
struct ScriptedBroker {
    decisions: Mutex<VecDeque<ProviderApprovalDecision>>,
    inputs: Mutex<VecDeque<Option<ProviderUserInputAnswers>>>,
    requests: AtomicUsize,
}

impl ScriptedBroker {
    fn interactive() -> Arc<Self> {
        Arc::new(Self {
            decisions: Mutex::new(VecDeque::from([ProviderApprovalDecision::AcceptForSession])),
            inputs: Mutex::new(VecDeque::from([Some(BTreeMap::from([(
                "approach".to_owned(),
                vec!["Native".to_owned(), "JSON-RPC".to_owned()],
            )]))])),
            requests: AtomicUsize::new(0),
        })
    }

    fn declining() -> Arc<Self> {
        Arc::new(Self::default())
    }

    fn request_id(&self) -> String {
        format!(
            "request-{}",
            self.requests.fetch_add(1, Ordering::SeqCst) + 1
        )
    }
}

impl ProviderInteractionBroker for ScriptedBroker {
    fn request_approval(&self) -> (String, ProviderApprovalFuture) {
        let decision = lock(&self.decisions)
            .pop_front()
            .unwrap_or_else(|| panic!("unexpected Codex approval request"));
        (self.request_id(), Box::pin(async move { decision }))
    }

    fn request_input(&self) -> (String, ProviderInputFuture) {
        let answers = lock(&self.inputs)
            .pop_front()
            .expect("unexpected Codex user-input request");
        (self.request_id(), Box::pin(async move { answers }))
    }
}

fn context(root: &TempDir, events: Arc<RecordingEvents>) -> ProviderRunContext {
    ProviderRunContext {
        profile_id: "codex-local-main".to_owned(),
        claude_model: None,
        workspace_path: root.path().to_path_buf(),
        prompt: "Implement it.".to_owned(),
        native_session_id: None,
        attachment_paths: Vec::new(),
        mode: ProviderRunMode::Agent,
        permission_preset: ProviderPermissionPreset::Ask,
        cancellation: tokio_util::sync::CancellationToken::new(),
        ephemeral: false,
        native_workflow: false,
        events,
    }
}

fn adapter(
    root: &TempDir,
    mode: &str,
    broker: Arc<dyn ProviderInteractionBroker>,
) -> CodexAppServer {
    let (executable, log) = fake_process::fake_codex(root.path(), mode);
    CodexAppServer::new("codex-local-main", broker)
        .with_executable(executable)
        .with_test_executable_launch(
            fake_process::libtest_prefix_args(),
            fake_process::launch_environment(root.path(), &log),
        )
        .with_profile_resolvers(|| "http://127.0.0.1:8787".to_owned(), ProfileTable::new)
}

fn parse_messages(observed: &str) -> Vec<Value> {
    observed
        .lines()
        .filter(|line| line.starts_with('{'))
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn message<'a>(messages: &'a [Value], method: &str) -> &'a Value {
    messages
        .iter()
        .find(|message| message.get("method").and_then(Value::as_str) == Some(method))
        .unwrap_or_else(|| panic!("missing {method}: {messages:?}"))
}

#[test]
fn codex_app_server_arguments_and_environment_match_profile_goldens() {
    assert_eq!(
        build_codex_app_server_arguments("codex-official", DEFAULT_PROXY_URL, None).unwrap(),
        ["app-server", "--listen", "stdio://"]
    );
    let glm =
        build_codex_app_server_arguments("codex-local-main", "http://127.0.0.1:8787///", None)
            .unwrap();
    assert_eq!(
        glm,
        [
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            "model_provider=\"glm\"",
            "-c",
            "model=\"my-glm-flash\"",
            "-c",
            "model_context_window=170000",
            "-c",
            "model_max_output_tokens=32768",
            "-c",
            "model_auto_compact_token_limit=150000",
            "-c",
            "model_auto_compact_token_limit_scope=\"total\"",
            "-c",
            "model_reasoning_effort=\"high\"",
            "-c",
            "model_providers.glm.name=\"GLM Local Flash\"",
            "-c",
            "model_providers.glm.base_url=\"http://127.0.0.1:8787/v1\"",
            "-c",
            "model_providers.glm.env_key=\"GLM_API_KEY\"",
            "-c",
            "model_providers.glm.wire_api=\"responses\"",
        ]
    );
    let qwen =
        build_codex_app_server_arguments("codex-local-long", DEFAULT_PROXY_URL, None).unwrap();
    assert!(qwen.contains(&"model_provider=\"qwen\"".to_owned()));
    assert!(qwen.contains(&"model_context_window=262144".to_owned()));
    assert!(!qwen.iter().any(|value| value.contains("auto_compact")));

    let source = [
        ("PATH".to_owned(), "bin".to_owned()),
        ("OPENAI_API_KEY".to_owned(), "official-secret".to_owned()),
        ("OTHER_TOKEN".to_owned(), "drop-me".to_owned()),
    ];
    assert_eq!(
        codex_app_server_environment("codex-official", source.clone(), None).unwrap(),
        BTreeMap::from(source.clone())
    );
    let environment =
        codex_app_server_environment("codex-local-main", source.clone(), None).unwrap();
    assert_eq!(environment.get("PATH").map(String::as_str), Some("bin"));
    assert_eq!(
        environment.get("GLM_API_KEY").map(String::as_str),
        Some(DEFAULT_AUTH_TOKEN)
    );
    assert!(!environment.contains_key("OPENAI_API_KEY"));
    assert!(!environment.contains_key("OTHER_TOKEN"));
    let environment = codex_app_server_environment("codex-local-long", source, None).unwrap();
    assert!(environment.contains_key("CODEX_QWEN_API_KEY"));
}

#[test]
fn codex_app_server_config_profile_arguments_preserve_nesting_and_order() {
    let config: toml::Table = toml::from_str(
        r#"model_provider = "openai"
[agents]
enabled = true
names = ["one", "two"]
"#,
    )
    .unwrap();
    let args =
        build_codex_app_server_arguments_with("codex-team", DEFAULT_PROXY_URL, None, move |_| {
            Ok(config)
        })
        .unwrap();
    assert_eq!(
        args,
        [
            "app-server",
            "--listen",
            "stdio://",
            "-c",
            "\"model_provider\"=\"openai\"",
            "-c",
            "\"agents\".\"enabled\"=true",
            "-c",
            "\"agents\".\"names\"=[\"one\", \"two\"]",
        ]
    );
    assert_eq!(
        codex_config_arguments(
            &toml::Table::from_iter([(
                "inline".to_owned(),
                toml::Value::Table(toml::map::Map::from_iter([(
                    "flag".to_owned(),
                    toml::Value::Boolean(false),
                )])),
            )]),
            ""
        ),
        Ok(vec![
            "-c".to_owned(),
            "\"inline\".\"flag\"=false".to_owned(),
        ])
    );
    assert!(
        build_codex_app_server_arguments_with("codex-team", DEFAULT_PROXY_URL, None, |_| Err(
            "missing test config".to_owned()
        ),)
        .unwrap_err()
        .message
        .contains("missing test config")
    );
}

#[test]
fn codex_app_server_custom_profile_overlay_uses_json_escaping_and_explicit_credentials() {
    let mut profile = ClaudeProfile::new(true);
    profile.model = Some("model\"quoted".to_owned());
    profile.label = Some("Custom label".to_owned());
    profile.base_url = Some("http://localhost:9999/root/".to_owned());
    profile.auth_token = Some("field-token".to_owned());
    profile.reasoning_effort = Some(ReasoningEffort::Low);
    profile.env.insert(
        "CUSTOM_API_KEY".to_owned(),
        Some("explicit-token".to_owned()),
    );
    let profiles = ProfileTable::from([("codex-custom".to_owned(), profile)]);
    let args = build_codex_app_server_arguments("codex-custom", DEFAULT_PROXY_URL, Some(&profiles))
        .unwrap();
    assert!(args.contains(&"model=\"model\\\"quoted\"".to_owned()));
    assert!(args.contains(&"model_providers.custom.name=\"Custom label\"".to_owned()));
    assert!(args.contains(&"model_reasoning_effort=\"low\"".to_owned()));
    assert!(
        args.contains(
            &"model_providers.custom.base_url=\"http://localhost:9999/root/v1\"".to_owned()
        )
    );
    let environment = codex_app_server_environment(
        "codex-custom",
        [("OTHER_TOKEN".to_owned(), "secret".to_owned())],
        Some(&profiles),
    )
    .unwrap();
    assert_eq!(
        environment.get("CUSTOM_API_KEY").map(String::as_str),
        Some("explicit-token")
    );
    assert!(!environment.contains_key("OTHER_TOKEN"));
}

#[test]
fn codex_app_server_helpers_normalize_policy_compaction_items_and_errors() {
    assert_eq!(
        codex_runtime_policy(
            ProviderPermissionPreset::Ask,
            CodexAppServerSecurityOptions {
                force_read_only: true,
                ..CodexAppServerSecurityOptions::default()
            },
        ),
        CodexRuntimePolicy {
            approval_policy: "never",
            sandbox: "read-only",
        }
    );
    assert_eq!(
        codex_runtime_policy(
            ProviderPermissionPreset::Ask,
            CodexAppServerSecurityOptions::default(),
        )
        .approval_policy,
        "on-request"
    );
    for valid in [
        "http://127.0.0.1:8787",
        "http://localhost:8787",
        "http://[::1]:8787",
    ] {
        assert!(is_loopback_proxy_url(valid));
    }
    for invalid in [
        "https://paid.example.com",
        "http://example.com",
        "not a url",
    ] {
        assert!(!is_loopback_proxy_url(invalid));
    }
    assert_eq!(
        codex_user_input_response(&BTreeMap::from([(
            "approach".to_owned(),
            vec!["Native".to_owned()],
        )])),
        json!({"answers": {"approach": {"answers": ["Native"]}}})
    );
    let compaction = codex_compaction_event(
        "codex-local-main",
        THREAD,
        &record(json!({
            "reason": "context_limit",
            "compactedAt": null,
            "tokenUsageBefore": {"input": 10},
            "tokenUsageAfter": {"input": 2},
        })),
        Some("2026-06-23T05:00:00.000Z"),
    );
    assert_eq!(compaction.event_type, EventType::Warning);
    assert_eq!(
        compaction.payload.unwrap().get("compactedAt"),
        Some(&json!("2026-06-23T05:00:00.000Z"))
    );
    assert_eq!(
        normalize_codex_item(
            &record(json!({"type":"agentMessage","text":"partial"})),
            false
        ),
        None
    );
    for (item, event_type) in [
        (
            json!({"type":"agentMessage","phase":"final_answer","text":"done"}),
            EventType::AssistantFinal,
        ),
        (
            json!({"type":"reasoning","summary":["why"]}),
            EventType::ReasoningSummary,
        ),
        (
            json!({"type":"plan","text":"steps"}),
            EventType::PlanUpdated,
        ),
        (
            json!({"type":"commandExecution","command":"pwd"}),
            EventType::CommandCompleted,
        ),
        (
            json!({"type":"fileChange","changes":[]}),
            EventType::FileChanged,
        ),
        (
            json!({"type":"mcpToolCall","tool":"search"}),
            EventType::ToolCompleted,
        ),
        (
            json!({"type":"imageView","path":"image.png"}),
            EventType::ArtifactCreated,
        ),
    ] {
        assert_eq!(
            normalize_codex_item(&record(item), true)
                .unwrap()
                .event_type,
            event_type
        );
    }
    for (message, code, retryable) in [
        (
            "usage limit reached",
            ProviderErrorCode::QuotaExceeded,
            false,
        ),
        (
            "429 too many requests",
            ProviderErrorCode::RateLimited,
            true,
        ),
        ("503 network timeout", ProviderErrorCode::Network, true),
        ("unauthorized login", ProviderErrorCode::AuthExpired, false),
        ("bad protocol", ProviderErrorCode::Protocol, false),
    ] {
        let error = classify_codex_error(message);
        assert_eq!((error.code, error.retryable), (code, retryable));
    }
}

#[tokio::test]
async fn codex_app_server_notification_contract_preserves_nullish_and_strict_identity_rules() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let context = context(&root, Arc::clone(&events));
    let mut outcome = TurnOutcome::default();

    let numeric_identity = json!({
        "method": "item/completed",
        "params": {
            "threadId": 1,
            "item": {"type": "agentMessage", "phase": "final_answer", "text": "wrong"}
        }
    });
    assert!(
        !handle_run_notification(
            "codex-local-main",
            &context,
            "1",
            TURN,
            &numeric_identity,
            &mut outcome,
        )
        .await
        .unwrap()
    );
    assert!(events.snapshot().is_empty());

    let usage = json!({
        "method": "thread/tokenUsage/updated",
        "params": {"threadId": THREAD, "turnId": TURN, "tokenUsage": {"total": {}}}
    });
    assert!(
        !handle_run_notification(
            "codex-local-main",
            &context,
            THREAD,
            TURN,
            &usage,
            &mut outcome,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        outcome.token_usage,
        Some(ProviderTokenUsage {
            input: 0.0,
            output: 0.0,
            context_window: Some(0.0),
        })
    );

    let null_turn = json!({
        "method": "item/completed",
        "params": {
            "threadId": THREAD,
            "turnId": null,
            "item": {"type": "agentMessage", "phase": "final_answer", "text": null}
        }
    });
    assert!(
        !handle_run_notification(
            "codex-local-main",
            &context,
            THREAD,
            TURN,
            &null_turn,
            &mut outcome,
        )
        .await
        .unwrap()
    );
    assert_eq!(
        events
            .snapshot()
            .last()
            .unwrap()
            .payload
            .as_ref()
            .unwrap()
            .get("text"),
        Some(&json!(""))
    );

    let reasoning = normalize_codex_item(
        &record(json!({"type":"reasoning","summary":null,"content":null})),
        true,
    )
    .unwrap();
    assert_eq!(reasoning.payload.unwrap().get("summary"), Some(&json!([])));
    let plan = normalize_codex_item(&record(json!({"type":"plan","text":null})), true).unwrap();
    assert_eq!(plan.payload.unwrap().get("text"), Some(&json!("")));
}

#[tokio::test]
async fn codex_app_server_runs_fresh_turn_with_attachments_events_and_usage() {
    if fake_process::run_if_configured() {
        return;
    }
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let adapter = adapter(&root, "success", ScriptedBroker::declining());
    assert_eq!(adapter.profiles(), ["codex-local-main"]);
    let mut context = context(&root, Arc::clone(&events));
    let image = root.path().join("image one.PNG");
    let document = root.path().join("notes.txt");
    context.attachment_paths = vec![
        image.to_string_lossy().into_owned(),
        document.to_string_lossy().into_owned(),
        document.to_string_lossy().into_owned(),
    ];
    let result = tokio::time::timeout(Duration::from_secs(5), adapter.run(context))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.native_session_id.as_deref(), Some(THREAD));
    assert_eq!(result.final_text, "finished 完成 ✅");
    assert_eq!(
        result.token_usage,
        Some(ProviderTokenUsage {
            input: 12.0,
            output: 7.0,
            context_window: Some(170_000.0),
        })
    );
    let observed = fs::read_to_string(root.path().join("observed.log")).unwrap();
    assert!(observed.contains("args=app-server --listen stdio://"));
    assert!(observed.contains("token=coterm-local-dev\nleaked=unset\n"));
    let messages = parse_messages(&observed);
    assert_eq!(
        message(&messages, "initialize").pointer("/params/clientInfo/name"),
        Some(&json!("ai-terminal"))
    );
    assert_eq!(
        message(&messages, "initialize").pointer("/params/capabilities/optOutNotificationMethods"),
        Some(&json!(["item/agentMessage/delta"]))
    );
    assert!(
        messages
            .iter()
            .any(|message| message.get("method").and_then(Value::as_str) == Some("initialized"))
    );
    let thread = message(&messages, "thread/start");
    assert_eq!(
        thread.pointer("/params/approvalPolicy"),
        Some(&json!("on-request"))
    );
    assert_eq!(
        thread.pointer("/params/sandbox"),
        Some(&json!("workspace-write"))
    );
    let turn = message(&messages, "turn/start");
    assert_eq!(
        turn.pointer("/params/input/0/text"),
        Some(&json!(format!(
            "Implement it.\n\nLocal attachments available to inspect:\n- {}\n- {}",
            document.to_string_lossy(),
            document.to_string_lossy()
        )))
    );
    assert_eq!(
        turn.pointer("/params/input/1"),
        Some(&json!({"type":"localImage","path":image.to_string_lossy()}))
    );
    assert_eq!(
        turn.pointer("/params/runtimeWorkspaceRoots"),
        Some(&json!([root.path().to_string_lossy()]))
    );
    let event_types = events
        .snapshot()
        .into_iter()
        .map(|event| event.event_type)
        .collect::<Vec<_>>();
    for expected in [
        EventType::AssistantProgress,
        EventType::PlanUpdated,
        EventType::ReasoningSummary,
        EventType::CommandStarted,
        EventType::CommandCompleted,
        EventType::FileChanged,
        EventType::ToolStarted,
        EventType::ToolCompleted,
        EventType::ArtifactCreated,
        EventType::Warning,
        EventType::AssistantFinal,
    ] {
        assert!(
            event_types.contains(&expected),
            "missing {expected:?}: {event_types:?}"
        );
    }
    assert!(
        !events
            .snapshot()
            .iter()
            .any(|event| event.summary == "wrong thread")
    );
    adapter.dispose().await;
}

#[tokio::test]
async fn codex_app_server_resumes_and_routes_interactive_approvals_and_input() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let broker = ScriptedBroker::interactive();
    let adapter = adapter(&root, "interactions", broker);
    let mut context = context(&root, Arc::clone(&events));
    context.native_session_id = Some(THREAD.to_owned());
    let result = adapter.run(context).await.unwrap();
    assert_eq!(result.native_session_id.as_deref(), Some(THREAD));
    let messages = parse_messages(&fs::read_to_string(root.path().join("observed.log")).unwrap());
    let resume = message(&messages, "thread/resume");
    assert_eq!(resume.pointer("/params/threadId"), Some(&json!(THREAD)));
    assert_eq!(resume.pointer("/params/excludeTurns"), Some(&json!(true)));
    assert!(
        messages
            .iter()
            .any(|message| message.pointer("/result/decision") == Some(&json!("acceptForSession")))
    );
    assert!(messages.iter().any(
        |message| message.pointer("/result/answers/approach/answers")
            == Some(&json!(["Native", "JSON-RPC"]))
    ));
    let snapshot = events.snapshot();
    for expected in [
        EventType::ApprovalRequested,
        EventType::ApprovalResolved,
        EventType::UserInputRequested,
        EventType::UserInputResolved,
    ] {
        assert!(snapshot.iter().any(|event| event.event_type == expected));
    }
    let requested = snapshot
        .iter()
        .find(|event| event.event_type == EventType::ApprovalRequested)
        .unwrap();
    assert_eq!(requested.summary, "git status");
    adapter.dispose().await;
}

#[tokio::test]
async fn codex_app_server_reviewer_denies_approval_and_fails_user_input_closed() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let security = CodexAppServerSecurityOptions {
        force_read_only: true,
        deny_approval_requests: true,
        require_loopback_proxy: true,
    };
    let codex =
        adapter(&root, "deny-approval", ScriptedBroker::declining()).with_security(security);
    let mut review_context = context(&root, Arc::clone(&events));
    review_context.permission_preset = ProviderPermissionPreset::Ask;
    assert!(codex.run(review_context).await.is_ok());
    let messages = parse_messages(&fs::read_to_string(root.path().join("observed.log")).unwrap());
    assert_eq!(
        message(&messages, "thread/start").pointer("/params/sandbox"),
        Some(&json!("read-only"))
    );
    assert_eq!(
        message(&messages, "thread/start").pointer("/params/approvalPolicy"),
        Some(&json!("never"))
    );
    assert!(
        messages
            .iter()
            .any(|message| message.pointer("/result/decision") == Some(&json!("decline")))
    );
    assert_eq!(
        events
            .snapshot()
            .iter()
            .filter(|event| event.event_type == EventType::ApprovalRequested)
            .count(),
        0
    );
    assert!(
        events
            .snapshot()
            .iter()
            .any(|event| event.event_type == EventType::ApprovalResolved)
    );
    codex.dispose().await;

    let input_root = TempDir::new().unwrap();
    let codex =
        adapter(&input_root, "deny-input", ScriptedBroker::declining()).with_security(security);
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        codex.run(context(&input_root, Arc::new(RecordingEvents::default()))),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Protocol);
    assert_eq!(error.message, "Codex reviewer requested user input.");
    for _ in 0..100 {
        if fs::read_to_string(input_root.path().join("observed.log"))
            .unwrap_or_default()
            .contains(r#""result":{"answers":{}}"#)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let messages =
        parse_messages(&fs::read_to_string(input_root.path().join("observed.log")).unwrap());
    assert!(
        messages
            .iter()
            .any(|message| message.pointer("/result/answers") == Some(&json!({})))
    );
    codex.dispose().await;
}

#[tokio::test]
async fn codex_app_server_loopback_guard_runs_before_process_launch() {
    let root = TempDir::new().unwrap();
    let adapter = adapter(&root, "success", ScriptedBroker::declining())
        .with_profile_resolvers(|| "https://paid.example.com".to_owned(), ProfileTable::new)
        .with_security(CodexAppServerSecurityOptions {
            require_loopback_proxy: true,
            ..CodexAppServerSecurityOptions::default()
        });
    let error = adapter
        .run(context(&root, Arc::new(RecordingEvents::default())))
        .await
        .unwrap_err();
    assert!(error.message.contains("loopback proxy"));
    assert!(!root.path().join("observed.log").exists());
}

/// Poll `observed.log` until it contains `needle`, failing on a generous bound.
/// Event-driven, so the (native, slower) Windows host cannot outrun a fixed
/// budget before the fake has flushed the request it recorded.
async fn wait_for_observed(root: &Path, needle: &str) {
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            let observed = fs::read_to_string(root.join("observed.log")).unwrap_or_default();
            if observed.contains(needle) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("timed out waiting for {needle} in observed.log"));
}

#[tokio::test]
async fn codex_app_server_cancellation_interrupts_and_dispose_reaps_child() {
    let root = TempDir::new().unwrap();
    let adapter = Arc::new(adapter(&root, "stall", ScriptedBroker::declining()));
    let events = Arc::new(RecordingEvents::default());
    let context = context(&root, Arc::clone(&events));
    let cancellation = context.cancellation.clone();
    let task = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        async move { adapter.run(context).await }
    });
    // Waiting for the turn's first notification proves the turn/start response
    // was read and `wait_for_turn` is live; cancelling before that would race
    // `race_abort(turn/start)` and legitimately skip the interrupt.
    tokio::time::timeout(Duration::from_secs(20), async {
        loop {
            if events
                .snapshot()
                .iter()
                .any(|event| event.event_type == EventType::PlanUpdated)
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for the turn to start");
    cancellation.cancel();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err()
            .code,
        ProviderErrorCode::Cancelled
    );
    // The fake records (and flushes) each line before replying, so this proves
    // the child actually received the interrupt before dispose can reap it.
    wait_for_observed(root.path(), "turn/interrupt").await;
    adapter.dispose().await;
    let observed = fs::read_to_string(root.path().join("observed.log")).unwrap();
    assert!(observed.contains("turn/interrupt"));
    let pid = observed
        .lines()
        .next()
        .unwrap()
        .strip_prefix("pid=")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(20), async {
        while process_is_running(pid) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("timed out waiting for the child to be reaped");
    assert!(
        !process_is_running(pid),
        "Codex child {pid} survived dispose"
    );
}

#[tokio::test]
async fn codex_app_server_crash_and_turn_failure_use_typed_errors_without_hanging() {
    let root = TempDir::new().unwrap();
    let crash_adapter = adapter(&root, "crash", ScriptedBroker::declining());
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        crash_adapter.run(context(&root, Arc::new(RecordingEvents::default()))),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Protocol);
    assert_eq!(error.message, "Codex app-server exited.");
    crash_adapter.dispose().await;

    let root = TempDir::new().unwrap();
    let quota_adapter = adapter(&root, "quota", ScriptedBroker::declining());
    let error = quota_adapter
        .run(context(&root, Arc::new(RecordingEvents::default())))
        .await
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::QuotaExceeded);
    quota_adapter.dispose().await;
}

#[tokio::test]
async fn codex_app_server_initialize_timeout_kills_child_and_allows_restart() {
    let root = TempDir::new().unwrap();
    let adapter = adapter(&root, "initialize-timeout", ScriptedBroker::declining())
        .with_request_timeout(Duration::from_millis(500));
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        adapter.run(context(&root, Arc::new(RecordingEvents::default()))),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Protocol);
    assert!(!error.retryable);
    assert!(
        error
            .message
            .contains("timed out while handling initialize")
    );
    assert!(error.message.contains("Codex stderr (last 50 lines)"));
    assert!(!error.message.contains("line-0\n"));
    let observed = fs::read_to_string(root.path().join("observed.log")).unwrap();
    let pid = observed
        .lines()
        .next()
        .unwrap()
        .strip_prefix("pid=")
        .unwrap();
    assert!(!process_is_running(pid), "timed-out child {pid} survived");

    fake_process::fake_codex(root.path(), "success");
    let result = adapter
        .run(context(&root, Arc::new(RecordingEvents::default())))
        .await
        .unwrap();
    assert_eq!(result.final_text, "finished 完成 ✅");
    adapter.dispose().await;
}

#[tokio::test]
async fn codex_app_server_concurrent_lanes_share_one_child_and_do_not_cross_events() {
    let root = TempDir::new().unwrap();
    let adapter = Arc::new(adapter(&root, "concurrent", ScriptedBroker::declining()));
    let mut first = context(&root, Arc::new(RecordingEvents::default()));
    first.prompt = "first".to_owned();
    first.native_session_id = Some("thread-A".to_owned());
    let mut second = context(&root, Arc::new(RecordingEvents::default()));
    second.prompt = "second".to_owned();
    second.native_session_id = Some("thread-B".to_owned());
    let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(adapter.run(first), adapter.run(second))
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "concurrent Codex runs timed out: {}",
            fs::read_to_string(root.path().join("observed.log")).unwrap_or_default()
        )
    });
    let first_result = first_result.unwrap();
    let second_result = second_result.unwrap();
    assert_eq!(
        (
            first_result.native_session_id.as_deref(),
            first_result.final_text.as_str()
        ),
        (Some("thread-A"), "first done")
    );
    assert_eq!(
        (
            second_result.native_session_id.as_deref(),
            second_result.final_text.as_str()
        ),
        (Some("thread-B"), "second done")
    );
    let observed = fs::read_to_string(root.path().join("observed.log")).unwrap();
    assert_eq!(
        observed
            .lines()
            .filter(|line| line.starts_with("pid="))
            .count(),
        1
    );
    assert_eq!(
        parse_messages(&observed)
            .iter()
            .filter(|message| message.get("method").and_then(Value::as_str) == Some("initialize"))
            .count(),
        1
    );
    adapter.dispose().await;
}

fn process_is_running(pid: &str) -> bool {
    #[cfg(unix)]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(windows)]
    {
        let filter = format!("PID eq {pid}");
        let output = std::process::Command::new("tasklist")
            .args(["/FI", &filter, "/FO", "CSV", "/NH"])
            .output()
            .unwrap();
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .any(|line| line.split("\",\"").nth(1) == Some(pid))
    }
}
