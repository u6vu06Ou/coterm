use std::{
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use coterm_contracts::dto::{
    Conversation, ConversationSummary, CreateConversationInput, CreateProjectInput, EventType,
    Project,
};
use coterm_core::{
    ClaudeHistory, ConversationSummarizer, ProviderAdapter, ProviderError, ProviderErrorCode,
    ProviderResult, ProviderRunContext, ProviderRunResult, SUMMARY_FRAGMENT_LIMIT,
    SUMMARY_MERGE_INPUT_LIMIT, group_summary_fragments,
};
use coterm_storage::{AppendEventInput, Repository, TurnCompletionStatus};
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use tokio::sync::Semaphore;

const MAIN: &str = "claude-local-main";
const LONG: &str = "claude-local-long";

fn final_json() -> String {
    json!({
        "name": "完成摘要功能",
        "brief": "完成對話摘要",
        "longTermGoal": "提供可持續追蹤的 Coterm 對話",
        "recentSummary": "摘要器已完成並驗證"
    })
    .to_string()
}

#[derive(Clone, Debug)]
struct RecordedCall {
    profile: String,
    prompt: String,
    advisory: bool,
    ephemeral: bool,
    native_session_id: Option<String>,
    attachments: Vec<String>,
}

type Answer = dyn Fn(&str, usize) -> Result<String, String> + Send + Sync;

struct AdapterFixture {
    calls: AtomicUsize,
    recorded: Mutex<Vec<RecordedCall>>,
    answer: Box<Answer>,
    stall_profiles: Mutex<Vec<String>>,
    failing_profiles: Mutex<Vec<String>>,
    gate: Option<Arc<Semaphore>>,
}

impl AdapterFixture {
    fn new(answer: impl Fn(&str, usize) -> Result<String, String> + Send + Sync + 'static) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            recorded: Mutex::new(Vec::new()),
            answer: Box::new(answer),
            stall_profiles: Mutex::new(Vec::new()),
            failing_profiles: Mutex::new(Vec::new()),
            gate: None,
        }
    }

    fn default_answers() -> Self {
        Self::new(|prompt, _| {
            Ok(if prompt.contains("FINAL_JSON") {
                final_json()
            } else {
                "fragment".to_owned()
            })
        })
    }

    fn stalling(self, profile: &str) -> Self {
        self.stall_profiles.lock().unwrap().push(profile.to_owned());
        self
    }

    fn failing(self, profile: &str) -> Self {
        self.failing_profiles
            .lock()
            .unwrap()
            .push(profile.to_owned());
        self
    }

    fn gated(self, gate: Arc<Semaphore>) -> Self {
        Self {
            gate: Some(gate),
            ..self
        }
    }

    fn unstall(&self, profile: &str) {
        self.stall_profiles
            .lock()
            .unwrap()
            .retain(|candidate| candidate != profile);
    }

    fn prompts(&self) -> String {
        self.recorded
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.prompt.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn profiles(&self) -> Vec<String> {
        self.recorded
            .lock()
            .unwrap()
            .iter()
            .map(|call| call.profile.clone())
            .collect()
    }

    fn len(&self) -> usize {
        self.recorded.lock().unwrap().len()
    }
}

#[async_trait]
impl ProviderAdapter for AdapterFixture {
    fn profiles(&self) -> Vec<String> {
        vec![MAIN.to_owned(), LONG.to_owned()]
    }

    async fn run(&self, context: ProviderRunContext) -> ProviderResult<ProviderRunResult> {
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let stalled = self
            .stall_profiles
            .lock()
            .unwrap()
            .contains(&context.profile_id);
        self.recorded.lock().unwrap().push(RecordedCall {
            profile: context.profile_id.clone(),
            prompt: context.prompt.clone(),
            advisory: matches!(context.mode, coterm_core::ProviderRunMode::Advisory),
            ephemeral: context.ephemeral,
            native_session_id: context.native_session_id.clone(),
            attachments: context.attachment_paths.clone(),
        });
        if let Some(gate) = &self.gate {
            let permit = gate
                .acquire()
                .await
                .map_err(|_| ProviderError::new(ProviderErrorCode::Cancelled, "gate closed"))?;
            permit.forget();
        }
        if stalled {
            context.cancellation.cancelled().await;
            return Err(ProviderError::new(
                ProviderErrorCode::Cancelled,
                "stalled provider aborted",
            ));
        }
        if self
            .failing_profiles
            .lock()
            .unwrap()
            .contains(&context.profile_id)
        {
            return Err(ProviderError::new(ProviderErrorCode::Network, "offline"));
        }
        (self.answer)(&context.prompt, call)
            .map(|final_text| ProviderRunResult {
                native_session_id: None,
                final_text,
                token_usage: None,
            })
            .map_err(|error| ProviderError::new(ProviderErrorCode::Network, error))
    }
}

struct Fixture {
    _directory: TempDir,
    repository: Arc<Mutex<Repository>>,
    project: Project,
    conversation: Conversation,
}

fn conversation_with(events: Vec<(EventType, Value)>) -> Fixture {
    let directory = TempDir::new().unwrap();
    let mut repository = Repository::open(directory.path().join("state.sqlite")).unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "summary".to_owned(),
            workspace_path: directory.path().to_string_lossy().into_owned(),
        })
        .unwrap();
    let conversation = repository
        .create_conversation(CreateConversationInput {
            project_id: project.id.clone(),
            name: "Original".to_owned(),
            provider: MAIN.to_owned(),
        })
        .unwrap();
    let turn_id = repository.start_turn(&conversation.id, None, None).unwrap();
    for (event_type, payload) in events {
        repository
            .append_event(AppendEventInput {
                conversation_id: conversation.id.clone(),
                turn_id: turn_id.clone(),
                provider_session_id: None,
                turn_group_id: None,
                event_type,
                summary: "event metadata must not leak".to_owned(),
                payload: payload.as_object().cloned().unwrap_or_default(),
            })
            .unwrap();
    }
    repository
        .complete_turn(&turn_id, TurnCompletionStatus::Completed)
        .unwrap();
    Fixture {
        _directory: directory,
        repository: Arc::new(Mutex::new(repository)),
        project,
        conversation,
    }
}

fn make_summarizer(fixture: &Fixture, adapter: Arc<AdapterFixture>) -> ConversationSummarizer {
    ConversationSummarizer::new(fixture.repository.clone(), vec![adapter])
}

#[test]
fn summaries_and_history_fragment_pairs_fit_one_reduction() {
    let groups = group_summary_fragments(
        &[
            "s".repeat(SUMMARY_FRAGMENT_LIMIT),
            "s".repeat(SUMMARY_FRAGMENT_LIMIT),
        ],
        SUMMARY_MERGE_INPUT_LIMIT,
    );
    assert_eq!(groups.len(), 1);
}

#[tokio::test]
async fn summaries_and_history_summary_uses_only_redacted_canonical_message_text() {
    let uuid = "123e4567-e89b-12d3-a456-426614174000";
    let secret = "sk-abcdefghijklmnop";
    let fixture = conversation_with(vec![
        (
            EventType::UserMessage,
            json!({"text": format!("USER_ONLY {secret} D:\\private\\inside.txt {uuid}"), "attachments": ["PRIVATE_ATTACHMENT"], "env": "SECRET_ENV"}),
        ),
        (
            EventType::ToolCompleted,
            json!({"text": "PRIVATE_TOOL_OUTPUT", "sessionId": "secret-session"}),
        ),
        (
            EventType::AssistantFinal,
            json!({"text": "ASSISTANT_ONLY", "sessionId": "secret-session"}),
        ),
    ]);
    let adapter = Arc::new(AdapterFixture::default_answers());
    let result = make_summarizer(&fixture, adapter.clone())
        .with_clock(|| Utc.with_ymd_and_hms(2026, 6, 21, 8, 9, 10).unwrap())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();

    let prompts = adapter.prompts();
    assert!(prompts.contains("USER_ONLY"));
    assert!(prompts.contains("ASSISTANT_ONLY"));
    for forbidden in [
        "PRIVATE_ATTACHMENT",
        "PRIVATE_TOOL_OUTPUT",
        "SECRET_ENV",
        "secret-session",
        "D:\\private",
        secret,
        uuid,
    ] {
        assert!(!prompts.contains(forbidden), "leaked {forbidden}");
    }
    for call in adapter.recorded.lock().unwrap().iter() {
        assert!(call.advisory && call.ephemeral);
        assert_eq!(call.native_session_id, None);
        assert!(call.attachments.is_empty());
        assert!(call.prompt.encode_utf16().count() <= 8_000);
    }
    assert_eq!(result.name, "完成摘要功能");
    assert_eq!(
        result.summary.unwrap().updated_at,
        "2026-06-21T08:09:10.000Z"
    );
}

#[tokio::test]
async fn summaries_and_history_summary_redacts_workspace_uuid_and_windows_paths() {
    let directory = TempDir::new().unwrap();
    let mut repository = Repository::open(directory.path().join("state.sqlite")).unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "private root".to_owned(),
            workspace_path: "D:\\Coterm".to_owned(),
        })
        .unwrap();
    let conversation = repository
        .create_conversation(CreateConversationInput {
            project_id: project.id.clone(),
            name: "Original".to_owned(),
            provider: MAIN.to_owned(),
        })
        .unwrap();
    let turn_id = repository.start_turn(&conversation.id, None, None).unwrap();
    repository
        .append_event(AppendEventInput {
            conversation_id: conversation.id.clone(),
            turn_id,
            provider_session_id: None,
            turn_group_id: None,
            event_type: EventType::UserMessage,
            summary: "message".to_owned(),
            payload: Map::from_iter([(
                "text".to_owned(),
                Value::String("workspace is d:\\Coterm; drive C:\\Private Folder; remote \\\\server name\\private folder; id 123e4567-e89b-f2d3-a456-426614174000; keep this".to_owned()),
            )]),
        })
        .unwrap();
    let fixture = Fixture {
        _directory: directory,
        repository: Arc::new(Mutex::new(repository)),
        project,
        conversation,
    };
    let adapter = Arc::new(AdapterFixture::default_answers());
    make_summarizer(&fixture, adapter.clone())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    let prompts = adapter.prompts();
    for forbidden in [
        "d:\\Coterm",
        "Private Folder",
        "server name\\private folder",
        "123e4567-e89b-f2d3-a456-426614174000",
    ] {
        assert!(!prompts.contains(forbidden));
    }
    assert!(prompts.contains("keep this"));
}

#[tokio::test]
async fn summaries_and_history_hierarchy_prompts_are_bounded_and_deterministic() {
    let messages = (0..4)
        .map(|group| {
            let text = (0..20)
                .map(|offset| {
                    let index = group * 20 + offset;
                    format!("{index:03}:{}", "x".repeat(500))
                })
                .collect::<Vec<_>>()
                .join("\n");
            (EventType::UserMessage, json!({"text": text}))
        })
        .collect();
    let fixture = conversation_with(messages);
    let adapter = Arc::new(AdapterFixture::new(|prompt, _| {
        Ok(if prompt.contains("FINAL_JSON") {
            final_json()
        } else {
            "s".repeat(2_500)
        })
    }));
    make_summarizer(&fixture, adapter.clone())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    assert!(adapter.len() > 10);
    assert!(adapter.prompts().contains("REDUCE_FRAGMENTS"));
    assert!(
        adapter
            .recorded
            .lock()
            .unwrap()
            .iter()
            .all(|call| call.prompt.encode_utf16().count() <= 8_000)
    );
}

#[tokio::test]
async fn summaries_and_history_reduction_terminates_at_fragment_boundary() {
    let fixture = conversation_with(vec![(
        EventType::UserMessage,
        json!({"text": "x".repeat(13_000)}),
    )]);
    let adapter = Arc::new(AdapterFixture::new(|prompt, _| {
        Ok(if prompt.contains("FINAL_JSON") {
            final_json()
        } else {
            "s".repeat(SUMMARY_FRAGMENT_LIMIT)
        })
    }));
    make_summarizer(&fixture, adapter.clone())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    assert!(adapter.prompts().contains("REDUCE_FRAGMENTS"));
    assert!(
        adapter
            .recorded
            .lock()
            .unwrap()
            .iter()
            .all(|call| call.prompt.encode_utf16().count() <= 8_000)
    );
}

#[tokio::test]
async fn summaries_and_history_large_transcript_keeps_earliest_latest_and_marks_partial() {
    let fixture = conversation_with(
        (0..30)
            .map(|index| {
                let marker = match index {
                    0 => "EARLIEST_CONTEXT".to_owned(),
                    29 => "LATEST_CONTEXT".to_owned(),
                    _ => format!("MIDDLE_{index}"),
                };
                (
                    EventType::UserMessage,
                    json!({"text": format!("{marker}:{}PER_TEXT_TAIL", "x".repeat(20_000))}),
                )
            })
            .collect(),
    );
    let adapter = Arc::new(AdapterFixture::default_answers());
    let result = make_summarizer(&fixture, adapter.clone())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    assert!(result.summary.unwrap().partial);
    let mapped = adapter
        .recorded
        .lock()
        .unwrap()
        .iter()
        .filter(|call| call.prompt.contains("MAP_TRANSCRIPT"))
        .map(|call| call.prompt.clone())
        .collect::<Vec<_>>()
        .join("");
    assert!(mapped.contains("EARLIEST_CONTEXT"));
    assert!(mapped.contains("LATEST_CONTEXT"));
    assert!(mapped.contains("omitted"));
    assert!(!mapped.contains("PER_TEXT_TAIL"));
}

#[tokio::test]
async fn summaries_and_history_failure_switches_permanently_and_preserves_old_summary() {
    let fixture = conversation_with(vec![(
        EventType::UserMessage,
        json!({"text": "A".repeat(20_000)}),
    )]);
    let old = ConversationSummary {
        brief: "old brief".to_owned(),
        long_term_goal: "old goal".to_owned(),
        recent_summary: "old recent".to_owned(),
        updated_at: "2026-06-21T01:00:00.000Z".to_owned(),
        partial: false,
    };
    fixture
        .repository
        .lock()
        .unwrap()
        .save_conversation_summary(&fixture.conversation.id, "Old name", &old)
        .unwrap();
    let adapter = Arc::new(AdapterFixture::new(|_prompt, _| Err("offline".to_owned())));
    let error = make_summarizer(&fixture, adapter.clone())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("offline"));
    let profiles = adapter.profiles();
    assert_eq!(profiles.first().map(String::as_str), Some(MAIN));
    assert!(profiles[1..].iter().all(|profile| profile == LONG));
    let stored = fixture
        .repository
        .lock()
        .unwrap()
        .get_conversation(&fixture.conversation.id)
        .unwrap()
        .unwrap();
    assert_eq!(stored.name, "Old name");
    assert_eq!(stored.summary, Some(old));
}

#[tokio::test]
async fn summaries_and_history_invalid_final_output_preserves_previous_summary() {
    let fixture = conversation_with(vec![(
        EventType::UserMessage,
        json!({"text": "summarize me"}),
    )]);
    let adapter = Arc::new(AdapterFixture::new(|prompt, _| {
        Ok(if prompt.contains("FINAL_JSON") {
            "not json".to_owned()
        } else {
            "fragment".to_owned()
        })
    }));
    let error = make_summarizer(&fixture, adapter.clone())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("valid summary JSON"));
    assert!(adapter.profiles().contains(&LONG.to_owned()));
}

#[tokio::test]
async fn summaries_and_history_timeouts_release_job_lock_and_stalled_long_fails() {
    let fixture = conversation_with(vec![(EventType::UserMessage, json!({"text": "timeout"}))]);
    let adapter = Arc::new(AdapterFixture::default_answers().stalling(MAIN));
    let summarizer =
        make_summarizer(&fixture, adapter.clone()).with_timeout(Duration::from_millis(20));
    summarizer
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    let second = summarizer
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    assert_eq!(second.name, "完成摘要功能");

    adapter.unstall(MAIN);
    let stalled_long = Arc::new(
        AdapterFixture::default_answers()
            .failing(MAIN)
            .stalling(LONG),
    );
    let failing =
        make_summarizer(&fixture, stalled_long.clone()).with_timeout(Duration::from_millis(20));
    assert!(failing.summarize(&fixture.conversation.id).await.is_err());
    stalled_long.unstall(LONG);
    assert!(failing.summarize(&fixture.conversation.id).await.is_ok());
}

#[tokio::test]
async fn summaries_and_history_duplicate_inflight_job_is_rejected() {
    let fixture = conversation_with(vec![(
        EventType::UserMessage,
        json!({"text": "summarize me"}),
    )]);
    let gate = Arc::new(Semaphore::new(0));
    let adapter = Arc::new(AdapterFixture::default_answers().gated(gate.clone()));
    let summarizer = Arc::new(make_summarizer(&fixture, adapter.clone()));
    let first = {
        let summarizer = summarizer.clone();
        let id = fixture.conversation.id.clone();
        tokio::spawn(async move { summarizer.summarize(&id).await })
    };
    while adapter.len() == 0 {
        tokio::task::yield_now().await;
    }
    let error = summarizer
        .summarize(&fixture.conversation.id)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("already in progress"));
    gate.add_permits(2);
    first.await.unwrap().unwrap();
}

#[tokio::test]
async fn summaries_and_history_batch_only_summarizes_changed_finished_sessions() {
    let fixture = conversation_with(vec![(
        EventType::UserMessage,
        json!({"text": "first activity"}),
    )]);
    let adapter = Arc::new(AdapterFixture::default_answers());
    let summarizer = make_summarizer(&fixture, adapter);
    assert_eq!(summarizer.summarize_stale().await.unwrap().summarized, 1);
    let second = summarizer.summarize_stale().await.unwrap();
    assert_eq!(
        (second.summarized, second.skipped, second.failed),
        (0, 1, 0)
    );

    let (turn_id, project_id) = {
        let mut repository = fixture.repository.lock().unwrap();
        let turn_id = repository
            .start_turn(&fixture.conversation.id, None, None)
            .unwrap();
        repository
            .append_event(AppendEventInput {
                conversation_id: fixture.conversation.id.clone(),
                turn_id: turn_id.clone(),
                provider_session_id: None,
                turn_group_id: None,
                event_type: EventType::UserMessage,
                summary: "new".to_owned(),
                payload: Map::from_iter([(
                    "text".to_owned(),
                    Value::String("new activity".to_owned()),
                )]),
            })
            .unwrap();
        (turn_id, fixture.project.id.clone())
    };
    assert!(project_id == fixture.project.id);
    assert_eq!(summarizer.summarize_stale().await.unwrap().skipped, 1);
    fixture
        .repository
        .lock()
        .unwrap()
        .complete_turn(&turn_id, TurnCompletionStatus::Completed)
        .unwrap();
    assert_eq!(summarizer.summarize_stale().await.unwrap().summarized, 1);
}

fn history_record(role: &str, cwd: &Path, content: Value) -> Value {
    json!({"type": role, "cwd": cwd.to_string_lossy(), "message": {"role": role, "content": content}})
}

fn write_history_session(root: &Path, name: &str, cwd: &Path, title: &str, timestamp: &str) {
    write_history_session_with_model(root, name, cwd, title, timestamp, None, &[])
}

fn write_history_session_with_model(
    root: &Path,
    name: &str,
    cwd: &Path,
    title: &str,
    timestamp: &str,
    model: Option<&str>,
    extra: &[Value],
) {
    let directory = root.join("project-key");
    std::fs::create_dir_all(&directory).unwrap();
    let mut first = history_record("user", cwd, Value::String(title.to_owned()));
    first["timestamp"] = Value::String(timestamp.to_owned());
    if let Some(model) = model {
        first["message"]["model"] = Value::String(model.to_owned());
    }
    let contents = std::iter::once(first)
        .chain(extra.iter().cloned())
        .map(|record| record.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    std::fs::write(directory.join(name), contents).unwrap();
}

fn history_project(root: &Path) -> Project {
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    Project {
        id: "11111111-1111-4111-8111-111111111111".to_owned(),
        name: "Workspace".to_owned(),
        workspace_path: workspace.to_string_lossy().into_owned(),
        pinned: false,
        order: 0,
        archived: false,
        created_at: "2026-06-21T00:00:00.000Z".to_owned(),
        updated_at: "2026-06-21T00:00:00.000Z".to_owned(),
    }
}

#[tokio::test]
async fn summaries_and_history_more_than_two_thousand_events_keep_the_latest_message() {
    let fixture = conversation_with(Vec::new());
    let turn_id = fixture
        .repository
        .lock()
        .unwrap()
        .start_turn(&fixture.conversation.id, None, None)
        .unwrap();
    {
        let mut repository = fixture.repository.lock().unwrap();
        for index in 0..2_001 {
            repository
                .append_event(AppendEventInput {
                    conversation_id: fixture.conversation.id.clone(),
                    turn_id: turn_id.clone(),
                    provider_session_id: None,
                    turn_group_id: None,
                    event_type: EventType::AssistantFinal,
                    summary: "final".to_owned(),
                    payload: Map::from_iter([(
                        "text".to_owned(),
                        Value::String(if index == 2_000 {
                            "LATEST_MESSAGE".to_owned()
                        } else {
                            format!("message-{index}")
                        }),
                    )]),
                })
                .unwrap();
        }
        repository
            .complete_turn(&turn_id, TurnCompletionStatus::Completed)
            .unwrap();
    }
    let adapter = Arc::new(AdapterFixture::default_answers());
    let result = make_summarizer(&fixture, adapter.clone())
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    let prompts = adapter.prompts();
    assert!(prompts.contains("LATEST_MESSAGE"));
    assert!(prompts.contains("message-0\n"));
    assert!(result.summary.unwrap().partial);
}

#[tokio::test]
async fn summaries_and_history_stalled_main_falls_back_within_the_per_call_timeout() {
    let fixture = conversation_with(vec![(
        EventType::UserMessage,
        json!({"text":"timeout fallback"}),
    )]);
    let adapter = Arc::new(AdapterFixture::default_answers().stalling(MAIN));
    let summarizer =
        make_summarizer(&fixture, adapter.clone()).with_timeout(Duration::from_millis(20));
    summarizer
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    summarizer
        .summarize(&fixture.conversation.id)
        .await
        .unwrap();
    assert_eq!(adapter.profiles()[0], MAIN);
    assert!(adapter.profiles().contains(&LONG.to_owned()));
}

#[tokio::test]
async fn summaries_and_history_claude_history_lists_reads_resolves_and_redacts() {
    let root = TempDir::new().unwrap();
    let project = history_project(root.path());
    let workspace = Path::new(&project.workspace_path);
    write_history_session(
        root.path(),
        "older.jsonl",
        workspace,
        "Older task",
        "2026-06-20T00:00:00.000Z",
    );
    write_history_session_with_model(
        root.path(),
        "native-secret-session.jsonl",
        workspace,
        "Build it",
        "2026-06-21T00:00:00.000Z",
        Some("my-glm-legacy"),
        &[
            history_record(
                "assistant",
                workspace,
                json!([{"type":"text","text":"Done safely"},{"type":"tool_use","input":{"password":"MUST_NOT_LEAK"}}]),
            ),
            history_record(
                "user",
                workspace,
                Value::String("api_key=sk-ant-abcdefghijklmnopqrstuvwxyz".to_owned()),
            ),
        ],
    );
    write_history_session(
        root.path(),
        "other.jsonl",
        &root.path().join("other"),
        "Other task",
        "2026-06-22T00:00:00.000Z",
    );

    let history = ClaudeHistory::new(root.path());
    let listed = history
        .list(&project, std::slice::from_ref(&project))
        .await
        .unwrap();
    assert_eq!(
        listed
            .iter()
            .map(|item| item.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Build it", "Older task"]
    );
    assert_eq!(listed[0].native_session_id, "native-secret-session");
    assert_eq!(listed[0].profile_id, MAIN);
    assert_eq!(listed[0].key.len(), 64);

    let transcript = history
        .read(&project, std::slice::from_ref(&project), &listed[0].key)
        .await
        .unwrap();
    assert_eq!(transcript.messages.len(), 3);
    assert_eq!(transcript.messages[0].text, "Build it");
    assert_eq!(transcript.messages[1].text, "Done safely");
    assert!(transcript.messages[2].text.contains("[REDACTED]"));
    assert!(
        !serde_json::to_string(&transcript)
            .unwrap()
            .contains("MUST_NOT_LEAK")
    );
    let resolved = history
        .resolve(&project, std::slice::from_ref(&project), &listed[0].key)
        .await
        .unwrap();
    assert_eq!(resolved.native_session_id, "native-secret-session");
    assert!(resolved.file.ends_with("native-secret-session.jsonl"));
    assert!(
        history
            .read(
                &project,
                std::slice::from_ref(&project),
                "../native-secret-session.jsonl"
            )
            .await
            .unwrap_err()
            .to_string()
            .contains("Invalid Claude history key")
    );
}

#[tokio::test]
async fn summaries_and_history_claude_history_cache_warm_stamp_and_tail_limits() {
    let root = TempDir::new().unwrap();
    let project = history_project(root.path());
    let workspace = Path::new(&project.workspace_path);
    write_history_session(
        root.path(),
        "cached.jsonl",
        workspace,
        "Original warm title",
        "2026-06-21T00:00:00.000Z",
    );
    let file = root.path().join("project-key/cached.jsonl");
    let stamp = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_750_000_000);
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_accessed(stamp)
                .set_modified(stamp),
        )
        .unwrap();
    let history = ClaudeHistory::new(root.path());
    history.warm().await.unwrap();

    let mut rewritten = history_record(
        "user",
        workspace,
        Value::String("Rewritten warm head".to_owned()),
    );
    rewritten["timestamp"] = Value::String("2026-06-21T00:00:00.000Z".to_owned());
    std::fs::write(&file, rewritten.to_string()).unwrap();
    std::fs::File::options()
        .write(true)
        .open(&file)
        .unwrap()
        .set_times(
            std::fs::FileTimes::new()
                .set_accessed(stamp)
                .set_modified(stamp),
        )
        .unwrap();
    let cached = history
        .list(&project, std::slice::from_ref(&project))
        .await
        .unwrap();
    assert_eq!(cached[0].title, "Original warm title");

    std::fs::write(
        &file,
        history_record(
            "user",
            workspace,
            Value::String("Third title phrase!".to_owned()),
        )
        .to_string(),
    )
    .unwrap();
    let fresh = history
        .list(&project, std::slice::from_ref(&project))
        .await
        .unwrap();
    assert_eq!(fresh[0].title, "Third title phrase!");

    let mut lines = vec!["not-json".to_owned()];
    lines.extend((0..205).map(|index| {
        json!({
            "cwd": workspace.to_string_lossy(),
            "timestamp": format!("2026-06-21T00:00:{index:02}.000Z"),
            "message": {"role": if index % 2 == 0 { "user" } else { "assistant" }, "content": format!("message-{index}")}
        })
        .to_string()
    }));
    std::fs::write(&file, lines.join("\n")).unwrap();
    let listed = history
        .list(&project, std::slice::from_ref(&project))
        .await
        .unwrap();
    let transcript = history
        .read(&project, std::slice::from_ref(&project), &listed[0].key)
        .await
        .unwrap();
    assert_eq!(transcript.messages.len(), 200);
    assert!(transcript.truncated);
    assert_eq!(transcript.messages.last().unwrap().text, "message-204");
}
