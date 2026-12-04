use std::{
    collections::BTreeMap,
    future::Future,
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use coterm_contracts::dto::{
    CouncilChairman, CouncilInput, CreateConversationInput, CreateProjectInput, EventType,
    NormalizedEvent,
};
use coterm_core::{
    AppEvent, AppEventBus, EventChannel, ProviderAdapter, ProviderError, ProviderErrorCode,
    ProviderPermissionPreset, ProviderResult, ProviderRunContext, ProviderRunMode,
    ProviderRunResult,
};
use coterm_storage::Repository;
use rusqlite::Connection;
use serde_json::json;
use tempfile::TempDir;
use tokio::{
    sync::{Notify, broadcast},
    time::timeout,
};

use super::{CouncilScheduler, bounded_text, parse_rankings};

type RunFuture = Pin<Box<dyn Future<Output = ProviderResult<ProviderRunResult>> + Send>>;
type RunHook = dyn Fn(ProviderRunContext) -> RunFuture + Send + Sync;

#[derive(Clone, Debug)]
struct RecordedCall {
    profile_id: String,
    prompt: String,
    native_session_id: Option<String>,
    attachment_paths: Vec<String>,
    mode: ProviderRunMode,
    permission_preset: ProviderPermissionPreset,
    ephemeral: bool,
    native_workflow: bool,
}

struct FakeAdapter {
    hook: Box<RunHook>,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
}

impl FakeAdapter {
    fn new(hook: impl Fn(ProviderRunContext) -> RunFuture + Send + Sync + 'static) -> Self {
        Self {
            hook: Box::new(hook),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }

    fn standard(format: ReviewFormat) -> Arc<Self> {
        Arc::new(Self::new(move |context| {
            Box::pin(standard_run(context, [8.0, 7.0, 9.0], format))
        }))
    }

    fn calls(&self) -> Vec<RecordedCall> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl ProviderAdapter for FakeAdapter {
    fn profiles(&self) -> Vec<String> {
        vec![
            "claude-local-long".to_owned(),
            "claude-local-freeform".to_owned(),
            "claude-local-main".to_owned(),
        ]
    }

    async fn run(&self, context: ProviderRunContext) -> ProviderResult<ProviderRunResult> {
        self.calls.lock().unwrap().push(RecordedCall {
            profile_id: context.profile_id.clone(),
            prompt: context.prompt.clone(),
            native_session_id: context.native_session_id.clone(),
            attachment_paths: context.attachment_paths.clone(),
            mode: context.mode,
            permission_preset: context.permission_preset,
            ephemeral: context.ephemeral,
            native_workflow: context.native_workflow,
        });
        (self.hook)(context).await
    }
}

#[derive(Clone, Copy)]
enum ReviewFormat {
    Plain,
    Fenced,
    Incomplete,
}

struct Fixture {
    _tempdir: TempDir,
    repository: Arc<Mutex<Repository>>,
    events: AppEventBus,
    database_path: PathBuf,
    conversation_id: String,
    workspace_path: PathBuf,
}

impl Fixture {
    fn new(adapter: Arc<FakeAdapter>) -> (Self, CouncilScheduler) {
        let tempdir = tempfile::tempdir().unwrap();
        let database_path = tempdir.path().join("council.sqlite");
        let workspace_path = tempdir.path().join("workspace");
        std::fs::create_dir(&workspace_path).unwrap();
        let mut repository = Repository::open(&database_path).unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "council".to_owned(),
                workspace_path: workspace_path.to_string_lossy().into_owned(),
            })
            .unwrap();
        let conversation = repository
            .create_conversation(CreateConversationInput {
                project_id: project.id,
                name: "council".to_owned(),
                provider: "council".to_owned(),
            })
            .unwrap();
        let repository = Arc::new(Mutex::new(repository));
        let events = AppEventBus::default();
        let scheduler = CouncilScheduler::new(repository.clone(), events.clone(), adapter);
        (
            Self {
                _tempdir: tempdir,
                repository,
                events,
                database_path,
                conversation_id: conversation.id,
                workspace_path,
            },
            scheduler,
        )
    }

    fn connection(&self) -> Connection {
        Connection::open(&self.database_path).unwrap()
    }

    fn group_status(&self, group_id: &str) -> String {
        self.connection()
            .query_row(
                "SELECT status FROM turn_groups WHERE id = ?1",
                [group_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn turn_status(&self, turn_id: &str) -> String {
        self.connection()
            .query_row("SELECT status FROM turns WHERE id = ?1", [turn_id], |row| {
                row.get(0)
            })
            .unwrap()
    }

    fn member_scores(&self, group_id: &str) -> Vec<Option<f64>> {
        self.connection()
            .prepare(
                "SELECT score FROM turn_group_members
                 WHERE turn_group_id = ?1 ORDER BY anonymous_label",
            )
            .unwrap()
            .query_map([group_id], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    fn table_count(&self, table: &str, group_id: &str) -> i64 {
        assert!(matches!(table, "peer_reviews" | "chairman_syntheses"));
        self.connection()
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE turn_group_id = ?1"),
                [group_id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn input(&self, chairman: CouncilChairman) -> CouncilInput {
        CouncilInput {
            conversation_id: self.conversation_id.clone(),
            question: "比較方案並指出風險".to_owned(),
            chairman,
            execute_with: None,
        }
    }
}

fn member_label(profile_id: &str) -> &'static str {
    match profile_id {
        "claude-local-long" => "A",
        "claude-local-freeform" => "B",
        "claude-local-main" => "C",
        _ => panic!("unexpected profile {profile_id}"),
    }
}

fn rankings(reviewer: &str, scores: [f64; 3], format: ReviewFormat) -> String {
    let own = member_label(reviewer);
    let value = match format {
        ReviewFormat::Incomplete => {
            json!({"rankings": [{"label":"A","score":8,"reason":"only A"}]})
        }
        ReviewFormat::Plain | ReviewFormat::Fenced => {
            let entries = ["A", "B", "C"]
                .into_iter()
                .enumerate()
                .filter(|(_, label)| *label != own)
                .map(|(index, label)| json!({"label":label,"score":scores[index],"reason":"具體"}))
                .collect::<Vec<_>>();
            json!({"rankings": entries})
        }
    };
    let text = value.to_string();
    if matches!(format, ReviewFormat::Fenced) {
        format!("我整理了結果：\n```json\n{text}\n```\n以上是評分。")
    } else {
        text
    }
}

async fn standard_run(
    context: ProviderRunContext,
    scores: [f64; 3],
    format: ReviewFormat,
) -> ProviderResult<ProviderRunResult> {
    let text = if context.prompt.starts_with("You are one member") {
        format!("{} 的獨立答案", member_label(&context.profile_id))
    } else if context.prompt.starts_with("You are anonymously reviewing") {
        rankings(&context.profile_id, scores, format)
    } else {
        "主席結論：保留少數意見".to_owned()
    };
    Ok(ProviderRunResult {
        native_session_id: None,
        final_text: text,
        token_usage: None,
    })
}

async fn wait_for_terminal(receiver: &mut broadcast::Receiver<AppEvent>) -> Vec<NormalizedEvent> {
    timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        loop {
            let app_event = receiver.recv().await.unwrap();
            if app_event.channel != EventChannel::Stream {
                continue;
            }
            let event: NormalizedEvent = serde_json::from_value(app_event.payload).unwrap();
            let terminal = matches!(
                event.event_type,
                EventType::AssistantFinal | EventType::CouncilCancelled | EventType::Error
            );
            events.push(event);
            if terminal {
                return events;
            }
        }
    })
    .await
    .expect("council did not reach a terminal event")
}

async fn wait_for_count(counter: &AtomicUsize, expected: usize) {
    timeout(Duration::from_secs(2), async {
        while counter.load(Ordering::SeqCst) < expected {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("provider calls did not start");
}

fn count(events: &[NormalizedEvent], event_type: EventType) -> usize {
    events
        .iter()
        .filter(|event| event.event_type == event_type)
        .count()
}

#[tokio::test]
async fn council_scheduler_runs_three_opinions_anonymous_scoring_and_chairman_synthesis() {
    let adapter = FakeAdapter::standard(ReviewFormat::Plain);
    let (fixture, scheduler) = Fixture::new(adapter.clone());
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    let events = wait_for_terminal(&mut receiver).await;

    assert_eq!(count(&events, EventType::CouncilMemberCompleted), 3);
    assert_eq!(count(&events, EventType::CouncilReviewCompleted), 3);
    assert_eq!(events.last().unwrap().turn_id, started.turn_id);
    assert_eq!(
        events.last().unwrap().turn_group_id.as_deref(),
        Some(started.turn_group_id.as_str())
    );
    assert!(
        events.last().unwrap().payload["text"]
            .as_str()
            .unwrap()
            .contains("主席結論")
    );
    assert_eq!(fixture.group_status(&started.turn_group_id), "completed");
    assert_eq!(fixture.turn_status(&started.turn_id), "completed");
    assert_eq!(
        fixture.member_scores(&started.turn_group_id),
        vec![Some(8.0), Some(7.0), Some(9.0)]
    );
    assert_eq!(
        fixture.table_count("peer_reviews", &started.turn_group_id),
        3
    );
    assert_eq!(
        fixture.table_count("chairman_syntheses", &started.turn_group_id),
        1
    );

    let calls = adapter.calls();
    assert_eq!(calls.len(), 7);
    assert!(calls.windows(3).any(|window| {
        window
            .iter()
            .all(|call| call.prompt.starts_with("You are one member"))
    }));
    for call in &calls {
        assert_eq!(call.native_session_id, None);
        assert!(call.attachment_paths.is_empty());
        assert_eq!(call.mode, ProviderRunMode::Advisory);
        assert_eq!(call.permission_preset, ProviderPermissionPreset::Ask);
        assert!(!call.ephemeral);
        assert!(!call.native_workflow);
    }
    for call in calls
        .iter()
        .filter(|call| call.prompt.starts_with("You are anonymously reviewing"))
    {
        assert!(!call.prompt.contains(&format!(
            "<ANSWER label=\"{}\">",
            member_label(&call.profile_id)
        )));
    }
    assert_eq!(calls.last().unwrap().profile_id, "claude-local-main");
    assert!(
        fixture
            .repository
            .lock()
            .unwrap()
            .list_events(&fixture.conversation_id, 100)
            .unwrap()
            .windows(2)
            .all(|pair| pair[0].sequence < pair[1].sequence)
    );
}

#[tokio::test]
async fn council_scheduler_cancels_all_active_member_runs() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cancelled = Arc::new(AtomicUsize::new(0));
    let adapter = {
        let calls = calls.clone();
        let cancelled = cancelled.clone();
        Arc::new(FakeAdapter::new(move |context| {
            let calls = calls.clone();
            let cancelled = cancelled.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                context.cancellation.cancelled().await;
                cancelled.fetch_add(1, Ordering::SeqCst);
                Err(ProviderError::new(
                    ProviderErrorCode::Cancelled,
                    "cancelled",
                ))
            })
        }))
    };
    let (fixture, scheduler) = Fixture::new(adapter);
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    wait_for_count(&calls, 3).await;
    scheduler.cancel(&started.turn_group_id);
    let events = wait_for_terminal(&mut receiver).await;
    wait_for_count(&cancelled, 3).await;

    assert_eq!(
        events.last().unwrap().event_type,
        EventType::CouncilCancelled
    );
    assert_eq!(fixture.group_status(&started.turn_group_id), "cancelled");
    assert_eq!(fixture.turn_status(&started.turn_id), "cancelled");
    assert_eq!(
        fixture.table_count("peer_reviews", &started.turn_group_id),
        0
    );
    scheduler.cancel("unknown-group");
}

#[tokio::test]
async fn council_scheduler_completes_degraded_when_one_member_fails_and_redacts_warnings() {
    let adapter = Arc::new(FakeAdapter::new(|context| {
        Box::pin(async move {
            if context.profile_id == "claude-local-freeform"
                && context.prompt.starts_with("You are one member")
            {
                return Err(ProviderError::new(
                    ProviderErrorCode::AuthExpired,
                    "ANTHROPIC_AUTH_TOKEN=super-secret-value",
                ));
            }
            standard_run(context, [8.0, 7.0, 9.0], ReviewFormat::Plain).await
        })
    }));
    let (fixture, scheduler) = Fixture::new(adapter);
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    let events = wait_for_terminal(&mut receiver).await;

    assert_eq!(fixture.group_status(&started.turn_group_id), "degraded");
    assert!(count(&events, EventType::CouncilDegraded) >= 1);
    let warning = events
        .iter()
        .find(|event| event.event_type == EventType::Warning)
        .unwrap();
    let error = warning.payload["error"].as_str().unwrap();
    assert!(error.contains("[REDACTED]"));
    assert!(!error.contains("super-secret-value"));
    let member_statuses: Vec<String> = fixture.connection()
        .prepare("SELECT status FROM turn_group_members WHERE turn_group_id = ?1 ORDER BY anonymous_label")
        .unwrap()
        .query_map([&started.turn_group_id], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(member_statuses, ["completed", "failed", "completed"]);
}

#[tokio::test]
async fn council_scheduler_accepts_complete_rankings_inside_a_fenced_response() {
    let (fixture, scheduler) = Fixture::new(FakeAdapter::standard(ReviewFormat::Fenced));
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    let events = wait_for_terminal(&mut receiver).await;
    assert_eq!(events.last().unwrap().event_type, EventType::AssistantFinal);
    assert_eq!(
        fixture.member_scores(&started.turn_group_id),
        vec![Some(8.0), Some(7.0), Some(9.0)]
    );
}

#[tokio::test]
async fn council_scheduler_rejects_incomplete_rankings_without_turning_missing_scores_into_zeroes()
{
    let (fixture, scheduler) = Fixture::new(FakeAdapter::standard(ReviewFormat::Incomplete));
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    let events = wait_for_terminal(&mut receiver).await;
    assert_eq!(fixture.group_status(&started.turn_group_id), "degraded");
    assert_eq!(
        fixture.member_scores(&started.turn_group_id),
        vec![None, None, None]
    );
    assert_eq!(
        fixture.table_count("peer_reviews", &started.turn_group_id),
        0
    );
    assert_eq!(count(&events, EventType::CouncilReviewCompleted), 0);
    assert_eq!(events.last().unwrap().event_type, EventType::AssistantFinal);
}

#[tokio::test]
async fn council_scheduler_records_a_failed_turn_when_chairman_synthesis_fails() {
    let adapter = Arc::new(FakeAdapter::new(|context| {
        Box::pin(async move {
            if !context.prompt.starts_with("You are one member")
                && !context.prompt.starts_with("You are anonymously reviewing")
            {
                return Err(ProviderError::new(
                    ProviderErrorCode::Network,
                    "chairman unavailable",
                ));
            }
            standard_run(context, [8.0, 7.0, 9.0], ReviewFormat::Plain).await
        })
    }));
    let (fixture, scheduler) = Fixture::new(adapter);
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    let events = wait_for_terminal(&mut receiver).await;
    assert_eq!(events.last().unwrap().event_type, EventType::Error);
    assert_eq!(fixture.group_status(&started.turn_group_id), "failed");
    assert_eq!(fixture.turn_status(&started.turn_id), "failed");
    assert_eq!(
        fixture.table_count("chairman_syntheses", &started.turn_group_id),
        0
    );
    assert_eq!(count(&events, EventType::AssistantFinal), 0);
}

#[tokio::test]
async fn council_scheduler_auto_chairman_uses_highest_score() {
    let adapter = Arc::new(FakeAdapter::new(|context| {
        Box::pin(standard_run(context, [7.0, 9.0, 8.0], ReviewFormat::Plain))
    }));
    let (fixture, scheduler) = Fixture::new(adapter.clone());
    let mut receiver = fixture.events.subscribe();
    let _started = scheduler
        .start(
            fixture.input(CouncilChairman::Auto),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    let events = wait_for_terminal(&mut receiver).await;
    assert_eq!(
        events.last().unwrap().payload["chairman"],
        "claude-local-freeform"
    );
    assert_eq!(
        adapter.calls().last().unwrap().profile_id,
        "claude-local-freeform"
    );
}

#[tokio::test]
async fn council_scheduler_per_call_timeout_marks_members_failed_without_hanging() {
    let calls = Arc::new(AtomicUsize::new(0));
    let adapter = {
        let calls = calls.clone();
        Arc::new(FakeAdapter::new(move |context| {
            let calls = calls.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                context.cancellation.cancelled().await;
                Err(ProviderError::new(
                    ProviderErrorCode::Unknown,
                    "Council provider call timed out.",
                ))
            })
        }))
    };
    let (fixture, scheduler) = Fixture::new(adapter);
    let scheduler = scheduler.with_call_timeout(Duration::from_millis(20));
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    let events = wait_for_terminal(&mut receiver).await;
    assert_eq!(events.last().unwrap().event_type, EventType::Error);
    assert_eq!(fixture.group_status(&started.turn_group_id), "failed");
    assert_eq!(calls.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn council_scheduler_dispose_cancels_and_waits_for_active_runs() {
    let calls = Arc::new(AtomicUsize::new(0));
    let cancelled = Arc::new(AtomicUsize::new(0));
    let adapter = {
        let calls = calls.clone();
        let cancelled = cancelled.clone();
        Arc::new(FakeAdapter::new(move |context| {
            let calls = calls.clone();
            let cancelled = cancelled.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                context.cancellation.cancelled().await;
                cancelled.fetch_add(1, Ordering::SeqCst);
                Err(ProviderError::new(
                    ProviderErrorCode::Cancelled,
                    "cancelled",
                ))
            })
        }))
    };
    let (fixture, scheduler) = Fixture::new(adapter);
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    wait_for_count(&calls, 3).await;
    timeout(Duration::from_secs(2), scheduler.dispose())
        .await
        .unwrap();
    assert_eq!(cancelled.load(Ordering::SeqCst), 3);
    assert_eq!(fixture.group_status(&started.turn_group_id), "cancelled");
    assert_eq!(fixture.turn_status(&started.turn_id), "cancelled");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn council_scheduler_member_setup_failure_is_fail_fast_without_cancelling_other_lanes() {
    let calls = Arc::new(AtomicUsize::new(0));
    let completed = Arc::new(AtomicUsize::new(0));
    let release = Arc::new(Notify::new());
    let adapter = {
        let calls = calls.clone();
        let completed = completed.clone();
        let release = release.clone();
        Arc::new(FakeAdapter::new(move |_context| {
            let calls = calls.clone();
            let completed = completed.clone();
            let release = release.clone();
            Box::pin(async move {
                calls.fetch_add(1, Ordering::SeqCst);
                release.notified().await;
                completed.fetch_add(1, Ordering::SeqCst);
                Err(ProviderError::new(
                    ProviderErrorCode::Network,
                    "late lane stopped",
                ))
            })
        }))
    };
    let (fixture, scheduler) = Fixture::new(adapter);
    fixture
        .connection()
        .execute_batch(
            "CREATE TRIGGER reject_member_a BEFORE INSERT ON turn_group_members
             WHEN NEW.anonymous_label = 'A'
             BEGIN SELECT RAISE(FAIL, 'member setup failed'); END;",
        )
        .unwrap();
    let mut receiver = fixture.events.subscribe();
    let started = scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    wait_for_count(&calls, 2).await;
    let events = wait_for_terminal(&mut receiver).await;
    assert_eq!(events.last().unwrap().event_type, EventType::Error);
    assert_eq!(fixture.group_status(&started.turn_group_id), "failed");
    assert_eq!(fixture.turn_status(&started.turn_id), "failed");

    release.notify_waiters();
    wait_for_count(&completed, 2).await;
}

#[tokio::test]
async fn council_scheduler_review_event_preserves_js_json_number_and_key_order() {
    let adapter = Arc::new(FakeAdapter::new(|context| {
        Box::pin(async move {
            if context.prompt.starts_with("You are anonymously reviewing") {
                let own = member_label(&context.profile_id);
                let entries = ["A", "B", "C"]
                    .into_iter()
                    .filter(|label| *label != own)
                    .map(|label| json!({"label":label,"score":0.000001,"reason":"r"}))
                    .collect::<Vec<_>>();
                return Ok(ProviderRunResult {
                    native_session_id: None,
                    final_text: json!({"rankings":entries}).to_string(),
                    token_usage: None,
                });
            }
            standard_run(context, [8.0, 7.0, 9.0], ReviewFormat::Plain).await
        })
    }));
    let (fixture, scheduler) = Fixture::new(adapter);
    let mut receiver = fixture.events.subscribe();
    scheduler
        .start(
            fixture.input(CouncilChairman::Glm),
            fixture.workspace_path.clone(),
        )
        .await
        .unwrap();
    wait_for_terminal(&mut receiver).await;
    let payload: String = fixture
        .connection()
        .query_row(
            "SELECT payload_json FROM events
             WHERE type = 'council.review.completed' ORDER BY sequence LIMIT 1",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(
        payload.contains("{\"label\":\"B\",\"score\":0.000001,\"reason\":\"r\"}"),
        "unexpected canonical event JSON: {payload}"
    );
}

#[tokio::test]
async fn council_scheduler_rejects_invalid_input_before_writing_ledger() {
    let (fixture, scheduler) = Fixture::new(FakeAdapter::standard(ReviewFormat::Plain));
    let group_count = || {
        fixture
            .connection()
            .query_row("SELECT COUNT(*) FROM turn_groups", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    for input in [
        CouncilInput {
            question: String::new(),
            ..fixture.input(CouncilChairman::Glm)
        },
        CouncilInput {
            conversation_id: "not-a-uuid".to_owned(),
            ..fixture.input(CouncilChairman::Glm)
        },
        CouncilInput {
            question: "🦀".repeat(100_001),
            ..fixture.input(CouncilChairman::Glm)
        },
        CouncilInput {
            execute_with: Some("INVALID".to_owned()),
            ..fixture.input(CouncilChairman::Glm)
        },
    ] {
        assert!(
            scheduler
                .start(input, fixture.workspace_path.clone())
                .await
                .is_err()
        );
    }
    assert_eq!(group_count(), 0);
}

#[test]
fn council_scheduler_parser_preserves_js_coercion_order_and_utf16_limits() {
    let parsed = parse_rankings(
        "prefix {\"ignored\":\"}\"}\n{\"rankings\":[{\"label\":\"B\",\"score\":\" 7 \",\"reason\":false},{\"label\":\"C\",\"score\":true,\"reason\":{\"ignored\":true}},{\"label\":\"A\",\"score\":null,\"reason\":42}]}",
        &["A", "B", "C"],
    )
    .unwrap();
    assert_eq!(
        parsed
            .iter()
            .map(|ranking| ranking.label)
            .collect::<Vec<_>>(),
        ["A", "B", "C"]
    );
    assert_eq!(
        parsed
            .iter()
            .map(|ranking| ranking.score)
            .collect::<Vec<_>>(),
        [0.0, 7.0, 1.0]
    );
    assert_eq!(parsed[0].reason, "42");
    assert_eq!(parsed[1].reason, "false");
    assert_eq!(parsed[2].reason, "");
    assert!(
        parse_rankings(
            "{\"rankings\":[{\"label\":\"A\",\"score\":8},{\"label\":\"A\",\"score\":9}]}",
            &["A", "B"]
        )
        .is_err()
    );

    assert_eq!(
        parse_rankings(
            "{\"rankings\":[{\"label\":\"A\",\"score\":\"\\uFEFF7\\uFEFF\"}]}",
            &["A"]
        )
        .unwrap()[0]
            .score,
        7.0,
        "ECMAScript trims a byte-order mark but Rust does not"
    );
    assert!(
        parse_rankings(
            "{\"rankings\":[{\"label\":\"A\",\"score\":\"\\u00857\\u0085\"}]}",
            &["A"]
        )
        .is_err(),
        "ECMAScript does not treat NEL as whitespace"
    );

    let numeric = parse_rankings(
        "{\"rankings\":[{\"label\":\"A\",\"score\":0.000001,\"reason\":1e21}]}",
        &["A"],
    )
    .unwrap();
    assert_eq!(
        super::reviews_json(&[super::ReviewResult {
            reviewer: "claude-local-main",
            rankings: numeric,
        }]),
        "[{\"reviewer\":\"claude-local-main\",\"rankings\":[{\"label\":\"A\",\"score\":0.000001,\"reason\":\"1e+21\"}]}]",
        "chairman prompts must retain JSON.stringify number and key ordering"
    );

    let overflow = parse_rankings(
        "{\"rankings\":[{\"label\":\"A\",\"score\":8,\"reason\":1e400}]}",
        &["A"],
    )
    .unwrap();
    assert_eq!(overflow[0].reason, "Infinity");

    let bounded = bounded_text("A🦀B", 2);
    assert!(bounded.starts_with("A\n[Coterm truncated this section]"));
    assert!(!bounded.contains('🦀'));
}

#[test]
fn council_scheduler_explicit_qwen_chairman_and_execute_with_keep_the_original_policy() {
    let answers = vec![
        super::MemberAnswer {
            member_id: "member-a".to_owned(),
            profile_id: "claude-local-long",
            label: "A",
            name: "Qwen",
            answer: "A".to_owned(),
        },
        super::MemberAnswer {
            member_id: "member-b".to_owned(),
            profile_id: "claude-local-freeform",
            label: "B",
            name: "Qwen uncensored",
            answer: "B".to_owned(),
        },
    ];
    let scores = BTreeMap::from([("A", None), ("B", None)]);
    assert_eq!(
        super::choose_chairman(CouncilChairman::Qwen, &answers, &scores),
        "claude-local-long"
    );
    assert_eq!(
        super::choose_chairman(CouncilChairman::Glm, &answers, &scores),
        "claude-local-main"
    );
    assert_eq!(
        super::choose_chairman(CouncilChairman::Auto, &answers, &scores),
        "claude-local-long"
    );
    let signed_zero_scores = BTreeMap::from([("A", Some(-0.0)), ("B", Some(0.0))]);
    assert_eq!(
        super::choose_chairman(CouncilChairman::Auto, &answers, &signed_zero_scores),
        "claude-local-long",
        "JavaScript sorting treats -0 and +0 as a stable tie"
    );
}
