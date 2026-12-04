#[cfg(unix)]
use std::time::Duration;
use std::{
    collections::VecDeque,
    path::Path,
    sync::atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use coterm_core::{
    ProviderApprovalDecision, ProviderApprovalFuture, ProviderEventSink, ProviderInputFuture,
    ProviderInteractionBroker, ProviderPermissionPreset, ProviderUserInputAnswers,
};
use tempfile::TempDir;

use super::*;
use crate::profiles_config::ClaudeProfile;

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
    fn new(
        decisions: impl IntoIterator<Item = ProviderApprovalDecision>,
        inputs: impl IntoIterator<Item = Option<ProviderUserInputAnswers>>,
    ) -> Self {
        Self {
            decisions: Mutex::new(decisions.into_iter().collect()),
            inputs: Mutex::new(inputs.into_iter().collect()),
            requests: AtomicUsize::new(0),
        }
    }

    fn next_request_id(&self) -> String {
        format!(
            "request-{}",
            self.requests.fetch_add(1, Ordering::SeqCst) + 1
        )
    }
}

impl ProviderInteractionBroker for ScriptedBroker {
    fn request_approval(&self) -> (String, ProviderApprovalFuture) {
        let request_id = self.next_request_id();
        let decision = lock(&self.decisions)
            .pop_front()
            .expect("scripted approval decision");
        (request_id, Box::pin(async move { decision }))
    }

    fn request_input(&self) -> (String, ProviderInputFuture) {
        let request_id = self.next_request_id();
        let answers = lock(&self.inputs)
            .pop_front()
            .expect("scripted input response");
        (request_id, Box::pin(async move { answers }))
    }
}

#[cfg(unix)]
struct PendingBroker;

#[cfg(unix)]
impl ProviderInteractionBroker for PendingBroker {
    fn request_approval(&self) -> (String, ProviderApprovalFuture) {
        (
            "pending-approval".to_owned(),
            Box::pin(std::future::pending()),
        )
    }

    fn request_input(&self) -> (String, ProviderInputFuture) {
        ("pending-input".to_owned(), Box::pin(std::future::pending()))
    }
}

fn context(root: &TempDir, profile_id: &str, events: Arc<RecordingEvents>) -> ProviderRunContext {
    ProviderRunContext {
        profile_id: profile_id.to_owned(),
        claude_model: Some(ClaudeModel::Default),
        workspace_path: root.path().to_path_buf(),
        prompt: "Solve this.".to_owned(),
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

fn record(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("record object")
}

fn payload(event: &ProviderEvent) -> &Map<String, Value> {
    event.payload.as_ref().expect("event payload")
}

fn event_types(events: &[ProviderEvent]) -> Vec<EventType> {
    events.iter().map(|event| event.event_type).collect()
}

#[test]
fn claude_adapter_arguments_preserve_order_lockdown_resume_and_workflow() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let mut input = context(&root, "claude-official", events);
    input.native_workflow = true;
    let args = build_claude_arguments(&input, Some("opus"), "fresh-id");
    assert_eq!(
        args,
        [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "default",
            "--allowedTools",
            "Workflow",
            "--session-id",
            "fresh-id",
            "--model",
            "opus",
        ]
    );

    input.permission_preset = ProviderPermissionPreset::Trusted;
    input.native_session_id = Some("resume-id".to_owned());
    let args = build_claude_arguments(&input, None, "unused");
    assert_eq!(&args[4..6], ["--permission-mode", "acceptEdits"]);
    assert_eq!(&args[args.len() - 2..], ["--resume", "resume-id"]);

    input.mode = ProviderRunMode::Advisory;
    let advisory = build_claude_arguments(&input, None, "unused");
    assert_eq!(
        advisory,
        [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "dontAsk",
            "--safe-mode",
            "--strict-mcp-config",
            "--mcp-config",
            ADVISORY_MCP_CONFIG,
            "--disable-slash-commands",
            "--tools",
            "",
            "--system-prompt",
            ADVISORY_SYSTEM_PROMPT,
            "--resume",
            "resume-id",
        ]
    );

    input.ephemeral = true;
    let ephemeral = build_claude_arguments(&input, None, "unused");
    assert!(ephemeral.contains(&"--no-session-persistence".to_owned()));
    assert!(!ephemeral.contains(&"--resume".to_owned()));
}

#[test]
fn claude_adapter_prompt_appends_exact_attachment_section_without_newline() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let mut input = context(&root, "claude-local-main", events);
    input.prompt = "Question".to_owned();
    input.attachment_paths = vec!["a file.md".to_owned(), "第二份.txt".to_owned()];
    assert_eq!(
        build_prompt(&input),
        "Question\n\nLocal attachments available to inspect:\n- a file.md\n- 第二份.txt"
    );
}

#[test]
fn claude_adapter_question_metadata_and_answers_match_sdk_callback_contract() {
    let input = record(json!({
        "questions": [{"question":"Which approach?","header":"Approach"}],
        "answers": {"old":"replace me"}
    }));
    assert_eq!(
        claude_questions(&input),
        vec![json!({
            "question":"Which approach?",
            "header":"Approach",
            "id":"Which approach?",
            "isOther":true,
            "isSecret":false
        })]
    );
    let answers = BTreeMap::from([
        (
            "Approach".to_owned(),
            vec!["A".to_owned(), "Custom".to_owned()],
        ),
        ("Region".to_owned(), vec!["Taipei".to_owned()]),
    ]);
    assert_eq!(
        claude_question_result(&input, &answers),
        record(json!({
            "questions": [{"question":"Which approach?","header":"Approach"}],
            "answers": {"Approach":"A, Custom","Region":"Taipei"}
        }))
    );
}

#[test]
fn claude_adapter_run_contract_uses_shared_camel_case_and_usage_rules() {
    let result = ProviderRunResult {
        native_session_id: Some("session".to_owned()),
        final_text: "done".to_owned(),
        token_usage: Some(ProviderTokenUsage {
            input: 1.0,
            output: 2.0,
            context_window: None,
        }),
    };
    assert_eq!(
        serde_json::to_value(result).unwrap(),
        json!({
            "nativeSessionId":"session",
            "finalText":"done",
            "tokenUsage":{"input":1.0,"output":2.0}
        })
    );
    assert_eq!(
        serde_json::to_value(EventType::AssistantFinal).unwrap(),
        "assistant.final"
    );
}

#[test]
fn claude_adapter_profiles_refresh_on_every_access() {
    let root = TempDir::new().unwrap();
    let profiles = Arc::new(Mutex::new(default_profiles()));
    let source = Arc::clone(&profiles);
    let adapter = ClaudeAdapter::new(
        || DEFAULT_PROXY_URL.to_owned(),
        move || lock(&source).clone(),
    )
    .with_executable(root.path().join("not-needed"));
    let initial = adapter.profiles();
    assert!(initial.contains(&"claude-official".to_owned()));
    lock(&profiles).insert("claude-hot".to_owned(), ClaudeProfile::new(true));
    assert!(adapter.profiles().contains(&"claude-hot".to_owned()));
}

#[tokio::test]
async fn claude_adapter_precancelled_and_unknown_runs_do_not_spawn() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let adapter = ClaudeAdapter::default().with_executable(root.path().join("missing"));
    let input = context(&root, "claude-official", Arc::clone(&events));
    input.cancellation.cancel();
    let error = adapter.run(input).await.unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Cancelled);
    assert_eq!(error.message, CANCELLED);

    let input = context(&root, "claude-unknown", events);
    let error = adapter.run(input).await.unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Protocol);
    assert_eq!(error.message, "Unsupported Claude profile: claude-unknown");
}

#[test]
fn claude_adapter_environment_preserves_explicit_strip_and_local_precedence() {
    let mut profile = ClaudeProfile::new(true);
    profile.base_url = Some("http://127.0.0.1:9999".to_owned());
    profile.auth_token = Some("profile-credential".to_owned());
    profile.env.insert("REMOVE_ME".to_owned(), None);
    profile
        .env
        .insert("PYTHONIOENCODING".to_owned(), Some("ascii".to_owned()));
    profile.env.insert(
        "INHERITED_API_KEY".to_owned(),
        Some("explicit-key".to_owned()),
    );
    let inherited = [
        ("REMOVE_ME", "value"),
        ("INHERITED_AUTH_TOKEN", "must-not-survive"),
        ("ORDINARY_VALUE", "visible"),
    ];
    let env = build_cli_environment(&profile, "http://proxy".to_owned(), inherited);
    assert!(!env.contains_key("REMOVE_ME"));
    assert!(!env.contains_key("INHERITED_AUTH_TOKEN"));
    assert_eq!(env.get("ORDINARY_VALUE").unwrap(), "visible");
    assert_eq!(env.get("INHERITED_API_KEY").unwrap(), "explicit-key");
    assert_eq!(
        env.get("ANTHROPIC_BASE_URL").unwrap(),
        "http://127.0.0.1:9999"
    );
    assert_eq!(
        env.get("ANTHROPIC_AUTH_TOKEN").unwrap(),
        "profile-credential"
    );
    assert_eq!(env.get("PYTHONIOENCODING").unwrap(), "utf-8");

    profile.env.insert("ANTHROPIC_BASE_URL".to_owned(), None);
    profile.env.insert("ANTHROPIC_AUTH_TOKEN".to_owned(), None);
    let env = build_cli_environment(&profile, "http://proxy".to_owned(), [] as [(&str, &str); 0]);
    assert!(!env.contains_key("ANTHROPIC_BASE_URL"));
    assert!(!env.contains_key("ANTHROPIC_AUTH_TOKEN"));
}

#[tokio::test]
async fn claude_adapter_normalizes_workflow_delta_and_initialization_records() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let input = context(&root, "claude-official", Arc::clone(&events));
    let mut tools = ClaudeToolCorrelator::default();

    normalize_claude_record(
        &record(json!({"type":"system","subtype":"init","session_id":"session-1"})),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    normalize_claude_record(
        &record(json!({
            "type":"stream_event",
            "event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"你"}}
        })),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    normalize_claude_record(
        &record(json!({"type":"system","subtype":"task_started","task_id":"task-1","description":"Research"})),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    normalize_claude_record(
        &record(json!({
            "type":"system","subtype":"task_progress",
            "workflow_progress":[
                {"type":"other","agentId":"ignored"},
                {"type":"workflow_agent","agentId":"agent-1","state":"done","phaseTitle":"Review","label":"Reviewer","tokens":42,"toolCalls":3,"durationMs":900}
            ]
        })),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    normalize_claude_record(
        &record(json!({"type":"system","subtype":"task_updated","task_id":"task-1","status":"queued","patch":{"status":"","end_time":123}})),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    normalize_claude_record(
        &record(json!({"type":"system","subtype":"task_notification","task_id":"task-1","summary":"Done","usage":{"total_tokens":20,"tool_uses":2,"duration_ms":10}})),
        &input,
        &mut tools,
    )
    .await
    .unwrap();

    let events = events.snapshot();
    assert_eq!(
        event_types(&events),
        [
            EventType::AssistantProgress,
            EventType::AssistantProgress,
            EventType::AgentStarted,
            EventType::AgentCompleted,
            EventType::AgentUpdated,
            EventType::AgentCompleted,
        ]
    );
    assert_eq!(payload(&events[1]).get("delta").unwrap(), "你");
    assert_eq!(payload(&events[3]).get("status").unwrap(), "completed");
    assert_eq!(payload(&events[3]).get("totalTokens").unwrap(), 42.0);
    assert_eq!(events[4].summary, "Claude subagent .");
    assert_eq!(payload(&events[4]).get("endTime").unwrap(), 123);
}

#[tokio::test]
async fn claude_adapter_normalizes_assistant_file_result_and_keeps_failure_file_event() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let input = context(&root, "claude-official", Arc::clone(&events));
    let mut tools = ClaudeToolCorrelator::default();
    normalize_claude_record(
        &record(json!({
            "type":"assistant","message":{"content":[
                {"type":"text","text":"first"},
                {"type":"tool_use","id":"write-1","name":"Write","input":{"file_path":"wrong.txt"}},
                {"type":"text","text":"second"}
            ]}
        })),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    normalize_claude_record(
        &record(json!({
            "type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"write-1","is_error":true,"content":"denied"}]},
            "tool_use_result":{"filePath":"right.txt"}
        })),
        &input,
        &mut tools,
    )
    .await
    .unwrap();

    let events = events.snapshot();
    assert_eq!(
        event_types(&events),
        [
            EventType::AssistantProgress,
            EventType::ToolStarted,
            EventType::FileChanged,
            EventType::ToolCompleted
        ]
    );
    assert_eq!(payload(&events[0]).get("text").unwrap(), "first\nsecond");
    assert_eq!(payload(&events[2]).get("path").unwrap(), "right.txt");
    assert_eq!(payload(&events[3]).get("result").unwrap(), "denied");
    assert_eq!(payload(&events[3]).get("isError").unwrap(), true);
    assert!(tools.tools.is_empty());
}

#[tokio::test]
async fn claude_adapter_correlates_bash_output_and_unknown_tool_results() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let input = context(&root, "claude-official", Arc::clone(&events));
    let mut tools = ClaudeToolCorrelator::default();
    normalize_claude_record(
        &record(json!({"type":"assistant","message":{"content":[{"type":"tool_use","id":"bash-1","name":"Bash","input":{"command":"pwd"}}]}})),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    normalize_claude_record(
        &record(json!({
            "type":"user","message":{"content":[
                {"type":"tool_result","tool_use_id":"bash-1","content":"ignored"},
                {"type":"tool_result","tool_use_id":"missing","content":"fallback"}
            ]},"tool_use_result":{"stdout":"out","stderr":"err"}
        })),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    let events = events.snapshot();
    assert_eq!(
        event_types(&events),
        [
            EventType::CommandStarted,
            EventType::CommandOutput,
            EventType::CommandCompleted,
            EventType::ToolCompleted,
        ]
    );
    assert_eq!(payload(&events[1]).get("output").unwrap(), "out\nerr");
    assert_eq!(events[2].summary, "pwd");
    assert_eq!(payload(&events[3]).get("name").unwrap(), "Claude tool");
    assert_eq!(payload(&events[3]).get("result").unwrap(), "fallback");
}

#[tokio::test]
async fn claude_adapter_successful_result_event_and_error_result_match_original_order() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let input = context(&root, "claude-official", Arc::clone(&events));
    let mut tools = ClaudeToolCorrelator::default();
    normalize_claude_record(
        &record(json!({"type":"result","result":"done","usage":{"input_tokens":3},"total_cost_usd":0.25})),
        &input,
        &mut tools,
    )
    .await
    .unwrap();
    assert_eq!(events.snapshot()[0].event_type, EventType::AssistantFinal);

    let error = normalize_claude_record(
        &record(json!({"type":"result","is_error":true,"result":"429 rate limit"})),
        &input,
        &mut tools,
    )
    .await
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::RateLimited);
    assert!(error.retryable);
    assert_eq!(
        events.snapshot().len(),
        1,
        "error result must not emit a duplicate final/error event"
    );
}

#[test]
fn claude_adapter_error_classification_and_utf16_buffers_match_contract() {
    assert_eq!(
        classify_claude_error("HTTP 401 unauthorized").code,
        ProviderErrorCode::AuthExpired
    );
    assert_eq!(
        classify_claude_error("provider code 1401").code,
        ProviderErrorCode::Unknown
    );
    assert_eq!(
        classify_claude_error("command not found").code,
        ProviderErrorCode::NotInstalled
    );
    assert_eq!(
        classify_claude_error("login required").code,
        ProviderErrorCode::AuthExpired
    );
    assert_eq!(
        classify_claude_error("quota exhausted").code,
        ProviderErrorCode::QuotaExceeded
    );
    assert_eq!(
        classify_claude_error("503 unavailable").code,
        ProviderErrorCode::Network
    );
    assert_eq!(
        combine_captured_output("auth failed", "auth failed", 11),
        "auth failed"
    );

    let long = "😀".repeat(10_001);
    let truncated = truncate_output(&long, OUTPUT_UNITS);
    assert!(truncated.ends_with("\n[output truncated]"));
    assert!(!truncated.starts_with(char::REPLACEMENT_CHARACTER));
    let non_json = "界".repeat(2_001);
    assert_eq!(truncate_utf16(&non_json, 2_000).chars().count(), 2_000);
}

#[cfg(unix)]
fn fake_cli(root: &Path, body: &str) -> PathBuf {
    use std::{fs, os::unix::fs::PermissionsExt};

    let path = root.join("fake-claude");
    fs::write(&path, format!("#!/bin/bash\nset -u\n{body}\n")).unwrap();
    let mut permissions = fs::metadata(&path).unwrap().permissions();
    permissions.set_mode(0o700);
    fs::set_permissions(&path, permissions).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn claude_adapter_real_cli_streams_prompt_environment_session_and_usage() {
    let root = TempDir::new().unwrap();
    let executable = fake_cli(
        root.path(),
        r##"
printf '%s\n' "$@" > cli-argv.log
cat > cli-prompt.log
printf '%s' "${ANTHROPIC_BASE_URL-}" > cli-base-url.log
printf '%s' "${ANTHROPIC_AUTH_TOKEN-}" > cli-token.log
printf '%s' "$PYTHONIOENCODING" > cli-encoding.log
printf 'diagnostic' >&2
printf '%s\n' '' 'not-json'
printf '%s\n' '{"type":"system","subtype":"init","session_id":"actual-session"}'
printf '%s\n' '{"type":"assistant","message":{"content":[{"type":"text","text":"working"}]}}'
printf '%s\n' '{"type":"result","result":"done","usage":{"input_tokens":12,"output_tokens":7}}'
"##,
    );
    let mut profiles = ProfileTable::new();
    let mut profile = ClaudeProfile::new(true);
    profile.model = Some("hot-model".to_owned());
    profiles.insert("claude-hot".to_owned(), profile);
    let adapter = ClaudeAdapter::new(
        || "http://127.0.0.1:18081".to_owned(),
        move || profiles.clone(),
    )
    .with_executable(executable);
    let events = Arc::new(RecordingEvents::default());
    let mut input = context(&root, "claude-hot", Arc::clone(&events));
    input.attachment_paths = vec!["notes.md".to_owned()];
    let result = tokio::time::timeout(Duration::from_secs(5), adapter.run(input))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.native_session_id.as_deref(), Some("actual-session"));
    assert_eq!(result.final_text, "done");
    assert_eq!(
        result.token_usage.unwrap(),
        ProviderTokenUsage {
            input: 12.0,
            output: 7.0,
            context_window: None
        }
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("cli-prompt.log")).unwrap(),
        "Solve this.\n\nLocal attachments available to inspect:\n- notes.md"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("cli-base-url.log")).unwrap(),
        "http://127.0.0.1:18081"
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("cli-token.log")).unwrap(),
        DEFAULT_AUTH_TOKEN
    );
    assert_eq!(
        std::fs::read_to_string(root.path().join("cli-encoding.log")).unwrap(),
        "utf-8"
    );
    let args = std::fs::read_to_string(root.path().join("cli-argv.log")).unwrap();
    let args = args.lines().collect::<Vec<_>>();
    assert_eq!(
        &args[..6],
        [
            "-p",
            "--output-format",
            "stream-json",
            "--verbose",
            "--permission-mode",
            "default"
        ]
    );
    let session = args
        .windows(2)
        .find(|pair| pair[0] == "--session-id")
        .unwrap();
    assert!(Uuid::parse_str(session[1]).is_ok());
    assert_eq!(&args[args.len() - 2..], ["--model", "hot-model"]);
    let events = events.snapshot();
    assert_eq!(
        event_types(&events),
        [
            EventType::AssistantProgress,
            EventType::AssistantProgress,
            EventType::AssistantProgress,
            EventType::AssistantFinal
        ]
    );
    assert_eq!(payload(&events[0]).get("text").unwrap(), "not-json");
}

#[cfg(unix)]
#[tokio::test]
async fn claude_adapter_real_cli_ephemeral_last_result_and_empty_fallback() {
    let root = TempDir::new().unwrap();
    let executable = fake_cli(
        root.path(),
        r##"
printf '%s\n' "$@" > cli-argv.log
cat >/dev/null
printf '%s\n' '{"type":"result","result":"first","usage":{"input_tokens":5,"output_tokens":2}}'
printf '%s\n' '{"type":"result","result":"","usage":{"input_tokens":"bad","output_tokens":null}}'
"##,
    );
    let adapter = ClaudeAdapter::default().with_executable(executable);
    let events = Arc::new(RecordingEvents::default());
    let mut input = context(&root, "claude-official", events);
    input.native_session_id = Some("previous".to_owned());
    input.ephemeral = true;
    let result = adapter.run(input).await.unwrap();
    assert_eq!(result.native_session_id, None);
    assert_eq!(result.final_text, EMPTY_FINAL_TEXT);
    assert_eq!(result.token_usage.unwrap().input, 0.0);
    let args = std::fs::read_to_string(root.path().join("cli-argv.log")).unwrap();
    assert!(args.contains("--no-session-persistence"));
    assert!(!args.contains("--resume\n"));
    assert!(!args.contains("--model"));
}

#[cfg(unix)]
#[tokio::test]
async fn claude_adapter_real_cli_classifies_stderr_and_missing_executable() {
    let root = TempDir::new().unwrap();
    let executable = fake_cli(
        root.path(),
        "cat >/dev/null\nprintf 'HTTP 401 login required' >&2\nexit 2",
    );
    let adapter = ClaudeAdapter::default().with_executable(executable);
    let events = Arc::new(RecordingEvents::default());
    let error = adapter
        .run(context(&root, "claude-official", Arc::clone(&events)))
        .await
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::AuthExpired);
    assert!(events.snapshot().is_empty());

    let adapter = ClaudeAdapter::default().with_executable(root.path().join("missing"));
    let error = adapter
        .run(context(&root, "claude-official", events))
        .await
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::NotInstalled);
}

#[cfg(unix)]
#[tokio::test]
async fn claude_adapter_cancel_kills_and_reaps_real_cli() {
    let root = TempDir::new().unwrap();
    let executable = fake_cli(root.path(), "cat >/dev/null\nexec /bin/sleep 30");
    let adapter = Arc::new(ClaudeAdapter::default().with_executable(executable));
    let events = Arc::new(RecordingEvents::default());
    let input = context(&root, "claude-official", events);
    let cancellation = input.cancellation.clone();
    let running = tokio::spawn({
        let adapter = Arc::clone(&adapter);
        async move { adapter.run(input).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(lock(&adapter.running).len(), 1);
    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(3), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Cancelled);
    assert!(lock(&adapter.running).is_empty());
}

#[cfg(unix)]
#[tokio::test]
async fn claude_adapter_dispose_kills_all_real_cli_children() {
    let root = TempDir::new().unwrap();
    let executable = fake_cli(root.path(), "cat >/dev/null\nexec /bin/sleep 30");
    let adapter = Arc::new(ClaudeAdapter::default().with_executable(executable));
    let events = Arc::new(RecordingEvents::default());
    let mut runs = Vec::new();
    for _ in 0..2 {
        let input = context(&root, "claude-official", Arc::clone(&events));
        runs.push(tokio::spawn({
            let adapter = Arc::clone(&adapter);
            async move { adapter.run(input).await }
        }));
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(lock(&adapter.running).len(), 2);
    adapter.dispose().await;
    assert!(lock(&adapter.running).is_empty());
    for run in runs {
        let error = tokio::time::timeout(Duration::from_secs(3), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_ne!(
            error.code,
            ProviderErrorCode::Cancelled,
            "dispose does not cancel the caller signal"
        );
    }
}

#[test]
fn claude_sdk_adapter_options_do_not_import_direct_cli_ephemeral_behavior() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let mut input = context(&root, "claude-official", events);
    input.claude_model = Some(ClaudeModel::Opus);
    input.permission_preset = ProviderPermissionPreset::Trusted;
    input.native_workflow = true;
    input.ephemeral = true;
    let options = sdk::sdk_options(&input, Path::new("/opt/claude"), "fresh-session");
    assert_eq!(
        options,
        json!({
            "cwd": root.path().to_string_lossy(),
            "includePartialMessages": true,
            "model": "opus",
            "pathToClaudeCodeExecutable": "/opt/claude",
            "permissionMode": "acceptEdits",
            "sessionId": "fresh-session",
            "allowedTools": ["Workflow"],
        })
    );
    assert!(options.get("persistSession").is_none());
    assert!(options.get("resume").is_none());

    input.claude_model = Some(ClaudeModel::Default);
    input.native_session_id = Some("previous-session".to_owned());
    input.native_workflow = false;
    let options = sdk::sdk_options(&input, Path::new("/opt/claude"), "unused");
    assert_eq!(options.get("resume").unwrap(), "previous-session");
    assert!(options.get("sessionId").is_none());
    assert!(options.get("model").is_none());
    assert!(options.get("allowedTools").is_none());
    assert!(options.get("persistSession").is_none());
}

#[tokio::test]
async fn claude_sdk_adapter_permission_result_matrix_preserves_suggestions_and_messages() {
    let root = TempDir::new().unwrap();
    let cases = [
        (
            ProviderApprovalDecision::Accept,
            json!({"behavior":"allow","updatedInput":{"command":"pwd"}}),
            "accept",
        ),
        (
            ProviderApprovalDecision::AcceptForSession,
            json!({
                "behavior":"allow",
                "updatedInput":{"command":"pwd"},
                "updatedPermissions":[{"type":"addRules","rules":[{"toolName":"Bash"}]}]
            }),
            "acceptForSession",
        ),
        (
            ProviderApprovalDecision::Decline,
            json!({"behavior":"deny","message":"The user declined this tool request."}),
            "decline",
        ),
        (
            ProviderApprovalDecision::Cancel,
            json!({"behavior":"deny","message":"The user declined this tool request."}),
            "cancel",
        ),
    ];
    for (decision, expected, expected_event) in cases {
        let events = Arc::new(RecordingEvents::default());
        let input = context(&root, "claude-official", Arc::clone(&events));
        let broker = Arc::new(ScriptedBroker::new([decision], []));
        let port: Arc<dyn ProviderInteractionBroker> = broker;
        let message = record(json!({
            "type":"approval.request",
            "requestId":"sidecar-request",
            "toolName":"Bash",
            "input":{"command":"pwd"},
            "options":{
                "title":"Run this command?",
                "toolUseId":"tool-1",
                "suggestions":[{"type":"addRules","rules":[{"toolName":"Bash"}]}]
            }
        }));
        let resolution = sdk::resolve_approval(&port, &input, &message)
            .await
            .unwrap();
        assert_eq!(resolution, expected);
        let events = events.snapshot();
        assert_eq!(
            event_types(&events),
            [EventType::ApprovalRequested, EventType::ApprovalResolved]
        );
        assert_eq!(events[0].summary, "Run this command?");
        assert_eq!(payload(&events[0]).get("name").unwrap(), "Bash");
        assert_eq!(payload(&events[0]).get("toolUseId").unwrap(), "tool-1");
        assert_eq!(payload(&events[1]).get("decision").unwrap(), expected_event);
        assert_eq!(
            events[1].summary,
            if matches!(
                decision,
                ProviderApprovalDecision::Accept | ProviderApprovalDecision::AcceptForSession
            ) {
                "Claude approval granted."
            } else {
                "Claude approval declined."
            }
        );
    }
}

#[tokio::test]
async fn claude_sdk_adapter_allows_empty_suggestion_list_only_for_accept_for_session() {
    let root = TempDir::new().unwrap();
    for (decision, permissions_present) in [
        (ProviderApprovalDecision::Accept, false),
        (ProviderApprovalDecision::AcceptForSession, true),
    ] {
        let events = Arc::new(RecordingEvents::default());
        let input = context(&root, "claude-official", events);
        let broker = Arc::new(ScriptedBroker::new([decision], []));
        let port: Arc<dyn ProviderInteractionBroker> = broker;
        let message = record(json!({
            "requestId":"sidecar-request",
            "toolName":"Bash",
            "input":{},
            "options":{"suggestions":[]}
        }));
        let resolution = sdk::resolve_approval(&port, &input, &message)
            .await
            .unwrap();
        assert_eq!(
            resolution.get("updatedPermissions").is_some(),
            permissions_present
        );
        if permissions_present {
            assert_eq!(resolution.get("updatedPermissions").unwrap(), &json!([]));
        }
    }
}

#[tokio::test]
async fn claude_sdk_adapter_input_result_and_precancelled_denials_match_original() {
    let root = TempDir::new().unwrap();
    let events = Arc::new(RecordingEvents::default());
    let input = context(&root, "claude-official", Arc::clone(&events));
    let answers = BTreeMap::from([(
        "Approach".to_owned(),
        vec!["A".to_owned(), "Custom".to_owned()],
    )]);
    let broker = Arc::new(ScriptedBroker::new([], [Some(answers)]));
    let port: Arc<dyn ProviderInteractionBroker> = broker;
    let message = record(json!({
        "requestId":"sidecar-request",
        "toolName":"AskUserQuestion",
        "input":{"questions":[{"question":"Which approach?","header":"Approach"}]},
        "options":{}
    }));
    let resolution = sdk::resolve_input(&port, &input, &message).await.unwrap();
    assert_eq!(
        resolution,
        json!({
            "behavior":"allow",
            "updatedInput":{
                "questions":[{"question":"Which approach?","header":"Approach"}],
                "answers":{"Approach":"A, Custom"}
            }
        })
    );
    let events = events.snapshot();
    assert_eq!(
        event_types(&events),
        [EventType::UserInputRequested, EventType::UserInputResolved]
    );
    assert_eq!(events[0].summary, "Claude needs your input.");
    assert_eq!(events[1].summary, "Claude received your input.");
    assert_eq!(
        payload(&events[0]).get("questions").unwrap(),
        &json!([{
            "question":"Which approach?","header":"Approach",
            "id":"Which approach?","isOther":true,"isSecret":false
        }])
    );

    let cancelled_events = Arc::new(RecordingEvents::default());
    let cancelled_input = context(&root, "claude-official", Arc::clone(&cancelled_events));
    let broker = Arc::new(ScriptedBroker::new([], [None]));
    let port: Arc<dyn ProviderInteractionBroker> = broker;
    let resolution = sdk::resolve_input(&port, &cancelled_input, &message)
        .await
        .unwrap();
    assert_eq!(resolution, deny_for_test("cancelled"));
    assert_eq!(
        cancelled_events.snapshot()[1].summary,
        "Claude input request was cancelled."
    );

    let pre_events = Arc::new(RecordingEvents::default());
    let pre_input = context(&root, "claude-official", Arc::clone(&pre_events));
    pre_input.cancellation.cancel();
    let broker = Arc::new(ScriptedBroker::default());
    let port: Arc<dyn ProviderInteractionBroker> = broker.clone();
    let approval = record(json!({
        "requestId":"sidecar-request","toolName":"Bash","input":{},"options":{}
    }));
    assert_eq!(
        sdk::resolve_approval(&port, &pre_input, &approval)
            .await
            .unwrap(),
        deny_for_test("cancelled")
    );
    assert_eq!(
        sdk::resolve_input(&port, &pre_input, &message)
            .await
            .unwrap(),
        deny_for_test("cancelled")
    );
    assert!(pre_events.snapshot().is_empty());
    assert_eq!(broker.requests.load(Ordering::SeqCst), 0);
}

fn deny_for_test(message: &str) -> Value {
    json!({"behavior":"deny","message":message})
}

#[cfg(unix)]
#[tokio::test]
async fn claude_sdk_adapter_real_sidecar_round_trips_options_events_answers_and_usage() {
    let root = TempDir::new().unwrap();
    let script = fake_cli(
        root.path(),
        r##"
IFS= read -r start
printf '%s\n' "$start" > sdk-start.log
run_id=${start#*\"runId\":\"}
run_id=${run_id%%\"*}
printf '{"type":"approval.request","runId":"%s","requestId":"approval-1","toolName":"Bash","input":{"command":"pwd"},"options":{"title":"Run command?","toolUseId":"tool-1","suggestions":[{"type":"addRules","rules":[{"toolName":"Bash"}]}]}}\n' "$run_id"
IFS= read -r approval
printf '%s\n' "$approval" > sdk-approval.log
printf '{"type":"input.request","runId":"%s","requestId":"input-1","toolName":"AskUserQuestion","input":{"questions":[{"question":"Which approach?","header":"Approach"}]},"options":{"toolUseId":"tool-2"}}\n' "$run_id"
IFS= read -r answer
printf '%s\n' "$answer" > sdk-answer.log
printf '{"type":"record","runId":"%s","record":{"type":"assistant","session_id":"actual-session","message":{"content":[{"type":"text","text":"working"}]}}}\n' "$run_id"
printf '{"type":"record","runId":"%s","record":{"type":"result","session_id":"actual-session","result":"done","usage":{"input_tokens":12,"output_tokens":7}}}\n' "$run_id"
printf '{"type":"result","runId":"%s","sessionId":"actual-session","finalText":"done","usage":{"input_tokens":12,"output_tokens":7}}\n' "$run_id"
"##,
    );
    let answers = BTreeMap::from([(
        "Approach".to_owned(),
        vec!["A".to_owned(), "Custom".to_owned()],
    )]);
    let broker = Arc::new(ScriptedBroker::new(
        [ProviderApprovalDecision::AcceptForSession],
        [Some(answers)],
    ));
    let adapter = ClaudeAdapter::default()
        .with_executable(root.path().join("resolved-claude"))
        .with_agent_sdk_runtime(broker, "/bin/bash", script);
    let events = Arc::new(RecordingEvents::default());
    let mut input = context(&root, "claude-official", Arc::clone(&events));
    input.claude_model = Some(ClaudeModel::Opus);
    input.permission_preset = ProviderPermissionPreset::Trusted;
    input.native_workflow = true;
    input.ephemeral = true;
    input.attachment_paths = vec!["notes.md".to_owned()];
    let result = tokio::time::timeout(Duration::from_secs(5), adapter.run(input))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(result.native_session_id, None);
    assert_eq!(result.final_text, "done");
    let usage = result.token_usage.unwrap();
    assert_eq!(usage.input, 12.0);
    assert_eq!(usage.output, 7.0);

    let start: Value =
        serde_json::from_str(&std::fs::read_to_string(root.path().join("sdk-start.log")).unwrap())
            .unwrap();
    assert_eq!(
        start.get("prompt").unwrap(),
        "Solve this.\n\nLocal attachments available to inspect:\n- notes.md"
    );
    let options = start.get("options").unwrap();
    assert_eq!(options.get("model").unwrap(), "opus");
    assert_eq!(options.get("includePartialMessages").unwrap(), true);
    assert_eq!(options.get("permissionMode").unwrap(), "acceptEdits");
    assert_eq!(options.get("allowedTools").unwrap(), &json!(["Workflow"]));
    assert_eq!(
        options.get("pathToClaudeCodeExecutable").unwrap(),
        &json!(root.path().join("resolved-claude").to_string_lossy())
    );
    assert!(options.get("persistSession").is_none());
    assert!(options.get("env").is_none());

    let approval: Value = serde_json::from_str(
        &std::fs::read_to_string(root.path().join("sdk-approval.log")).unwrap(),
    )
    .unwrap();
    assert_eq!(approval.get("type").unwrap(), "interaction.resolve");
    assert_eq!(approval.get("requestId").unwrap(), "approval-1");
    assert_eq!(
        approval.pointer("/resolution/updatedPermissions").unwrap(),
        &json!([{"type":"addRules","rules":[{"toolName":"Bash"}]}])
    );
    assert_eq!(
        approval.pointer("/resolution/updatedInput").unwrap(),
        &json!({"command":"pwd"})
    );
    let answer: Value =
        serde_json::from_str(&std::fs::read_to_string(root.path().join("sdk-answer.log")).unwrap())
            .unwrap();
    assert_eq!(
        answer.pointer("/resolution/updatedInput/answers").unwrap(),
        &json!({"Approach":"A, Custom"})
    );
    let events = events.snapshot();
    assert_eq!(
        event_types(&events),
        [
            EventType::ApprovalRequested,
            EventType::ApprovalResolved,
            EventType::UserInputRequested,
            EventType::UserInputResolved,
            EventType::AssistantProgress,
            EventType::AssistantFinal,
        ]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_sdk_adapter_real_sidecar_cancel_sends_protocol_cancel_and_reaps() {
    let root = TempDir::new().unwrap();
    let script = fake_cli(
        root.path(),
        r##"
IFS= read -r start
run_id=${start#*\"runId\":\"}
run_id=${run_id%%\"*}
printf '{"type":"record","runId":"%s","record":{"type":"system","subtype":"init","session_id":"session-cancel"}}\n' "$run_id"
printf 'ready\n' > sdk-ready.log
IFS= read -r command
printf '%s\n' "$command" > sdk-cancel.log
printf '{"type":"error","runId":"%s","cancelled":true,"message":"aborted"}\n' "$run_id"
"##,
    );
    let adapter = ClaudeAdapter::default().with_agent_sdk_runtime(
        Arc::new(ScriptedBroker::default()),
        "/bin/bash",
        script,
    );
    let events = Arc::new(RecordingEvents::default());
    let input = context(&root, "claude-official", events);
    let cancellation = input.cancellation.clone();
    let running = tokio::spawn(async move { adapter.run(input).await });
    for _ in 0..200 {
        if root.path().join("sdk-ready.log").exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(root.path().join("sdk-ready.log").exists());
    cancellation.cancel();
    let error = tokio::time::timeout(Duration::from_secs(3), running)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Cancelled);
    assert_eq!(error.message, CANCELLED);
    let command: Value =
        serde_json::from_str(&std::fs::read_to_string(root.path().join("sdk-cancel.log")).unwrap())
            .unwrap();
    assert_eq!(command.get("type").unwrap(), "cancel");
    assert!(command.get("runId").unwrap().as_str().is_some());
}

#[cfg(unix)]
#[tokio::test]
async fn claude_sdk_adapter_real_sidecar_error_and_missing_session_fallback() {
    let root = TempDir::new().unwrap();
    let error_script = fake_cli(
        root.path(),
        r##"
IFS= read -r start
run_id=${start#*\"runId\":\"}
run_id=${run_id%%\"*}
printf '{"type":"error","runId":"%s","cancelled":false,"message":"HTTP 401 login required"}\n' "$run_id"
exit 1
"##,
    );
    let adapter = ClaudeAdapter::default().with_agent_sdk_runtime(
        Arc::new(ScriptedBroker::default()),
        "/bin/bash",
        error_script,
    );
    let events = Arc::new(RecordingEvents::default());
    let error = adapter
        .run(context(&root, "claude-official", events))
        .await
        .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::AuthExpired);

    let empty_script = fake_cli(
        root.path(),
        r##"
IFS= read -r start
run_id=${start#*\"runId\":\"}
run_id=${run_id%%\"*}
printf '{"type":"result","runId":"%s","sessionId":null,"finalText":"","usage":null}\n' "$run_id"
"##,
    );
    let adapter = ClaudeAdapter::default().with_agent_sdk_runtime(
        Arc::new(ScriptedBroker::default()),
        "/bin/bash",
        empty_script,
    );
    let events = Arc::new(RecordingEvents::default());
    let result = adapter
        .run(context(&root, "claude-official", events))
        .await
        .unwrap();
    assert_eq!(result.native_session_id, None);
    assert_eq!(result.final_text, EMPTY_FINAL_TEXT);
    assert_eq!(result.token_usage, None);
}

#[cfg(unix)]
#[tokio::test]
async fn claude_sdk_adapter_sidecar_crash_does_not_wait_for_pending_approval() {
    let root = TempDir::new().unwrap();
    let script = fake_cli(
        root.path(),
        r##"
IFS= read -r start
run_id=${start#*\"runId\":\"}
run_id=${run_id%%\"*}
printf '{"type":"approval.request","runId":"%s","requestId":"approval-crash","toolName":"Bash","input":{"command":"pwd"},"options":{}}\n' "$run_id"
printf 'simulated provider crash\n' >&2
exit 1
"##,
    );
    let adapter = ClaudeAdapter::default().with_agent_sdk_runtime(
        Arc::new(PendingBroker),
        "/bin/bash",
        script,
    );
    let events = Arc::new(RecordingEvents::default());
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        adapter.run(context(&root, "claude-official", Arc::clone(&events))),
    )
    .await
    .expect("a dead sidecar must release its pending interaction")
    .unwrap_err();
    assert_eq!(error.code, ProviderErrorCode::Unknown);
    assert_eq!(error.message, "simulated provider crash\n");
    assert_eq!(
        event_types(&events.snapshot()),
        [EventType::ApprovalRequested]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn claude_sdk_adapter_dispose_kills_all_real_sidecars() {
    let root = TempDir::new().unwrap();
    let script = fake_cli(
        root.path(),
        r##"
IFS= read -r start
run_id=${start#*\"runId\":\"}
run_id=${run_id%%\"*}
printf '{"type":"record","runId":"%s","record":{"type":"system","subtype":"init","session_id":"session-dispose"}}\n' "$run_id"
printf 'ready\n' >> sdk-ready.log
exec /bin/sleep 30
"##,
    );
    let adapter = Arc::new(ClaudeAdapter::default().with_agent_sdk_runtime(
        Arc::new(ScriptedBroker::default()),
        "/bin/bash",
        script,
    ));
    let events = Arc::new(RecordingEvents::default());
    let mut runs = Vec::new();
    for _ in 0..2 {
        let input = context(&root, "claude-official", Arc::clone(&events));
        runs.push(tokio::spawn({
            let adapter = Arc::clone(&adapter);
            async move { adapter.run(input).await }
        }));
    }
    for _ in 0..200 {
        if lock(&adapter.running).len() == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(lock(&adapter.running).len(), 2);
    adapter.dispose().await;
    assert!(lock(&adapter.running).is_empty());
    for run in runs {
        let error = tokio::time::timeout(Duration::from_secs(3), run)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        assert_ne!(error.code, ProviderErrorCode::Cancelled);
    }
}

#[cfg(unix)]
#[tokio::test]
async fn claude_sdk_adapter_gate_keeps_custom_and_advisory_runs_on_direct_cli() {
    let root = TempDir::new().unwrap();
    let script = fake_cli(
        root.path(),
        r##"
cat >/dev/null
printf '%s\n' '{"type":"result","result":"direct","usage":{"input_tokens":1,"output_tokens":2}}'
"##,
    );
    let mut profiles = default_profiles();
    profiles.insert("claude-hot".to_owned(), ClaudeProfile::new(true));
    let adapter = ClaudeAdapter::new(|| DEFAULT_PROXY_URL.to_owned(), move || profiles.clone())
        .with_executable(script)
        .with_agent_sdk_runtime(
            Arc::new(ScriptedBroker::default()),
            "/bin/bash",
            root.path().join("must-not-run-sdk-sidecar"),
        );
    let events = Arc::new(RecordingEvents::default());
    let custom = adapter
        .run(context(&root, "claude-hot", Arc::clone(&events)))
        .await
        .unwrap();
    assert_eq!(custom.final_text, "direct");
    let mut advisory = context(&root, "claude-official", events);
    advisory.mode = ProviderRunMode::Advisory;
    assert_eq!(adapter.run(advisory).await.unwrap().final_text, "direct");
}
