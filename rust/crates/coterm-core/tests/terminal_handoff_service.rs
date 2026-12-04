use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use coterm_contracts::dto::{
    PtyState, PtyStateSource, TerminalHandoffSource, TerminalHandoffSummarizerProfile,
};
use coterm_core::{
    TERMINAL_HANDOFF_HARD_TOKEN_BUDGET, TerminalHandoffDataSource, TerminalHandoffErrorCode,
    TerminalHandoffExplanation, TerminalHandoffGit, TerminalHandoffGitSnapshot,
    TerminalHandoffLastCommand, TerminalHandoffOptions, TerminalHandoffRequest,
    TerminalHandoffService, TerminalHandoffSummaryProvider, TerminalHandoffSummaryRequest,
    TerminalHandoffTranscript, TerminalHandoffTranscriptMessage, conservative_token_upper_bound,
};
use coterm_storage::Repository;
use serde_json::json;
use tempfile::TempDir;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

const TERMINAL_ID: &str = "11111111-1111-4111-8111-111111111111";
const PROJECT_ID: &str = "22222222-2222-4222-8222-822222222222";

fn valid_answer(prompt: &str) -> Result<String, String> {
    if prompt.contains("FINAL_JSON") {
        Ok(json!({
            "brief": "完成 terminal handoff 實作與測試",
            "completed": ["Implemented packet service"],
            "changedFiles": ["hallucinated-secret.env"],
            "verification": ["Focused tests passed"],
            "pending": ["Review integration"],
            "nextAction": "Run verification",
            "risks": []
        })
        .to_string())
    } else {
        Ok("Concrete completed work and tests.".to_owned())
    }
}

type SummaryResponse = dyn Fn(&str, usize) -> Result<String, String> + Send + Sync;

struct ProviderFixture {
    calls: AtomicUsize,
    requests: Mutex<Vec<TerminalHandoffSummaryRequest>>,
    respond: Box<SummaryResponse>,
    gate: Option<Arc<Semaphore>>,
    wait_for_cancellation: bool,
    wait_forever: bool,
}

impl ProviderFixture {
    fn new(
        respond: impl Fn(&str, usize) -> Result<String, String> + Send + Sync + 'static,
    ) -> Self {
        Self {
            calls: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            respond: Box::new(respond),
            gate: None,
            wait_for_cancellation: false,
            wait_forever: false,
        }
    }

    fn gated(self, gate: Arc<Semaphore>) -> Self {
        Self {
            gate: Some(gate),
            ..self
        }
    }

    fn waiting(self) -> Self {
        Self {
            wait_for_cancellation: true,
            ..self
        }
    }

    fn ignoring_cancellation(self) -> Self {
        Self {
            wait_forever: true,
            ..self
        }
    }

    fn prompts(&self) -> String {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.prompt.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn profiles(&self) -> Vec<String> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(|request| request.profile.clone())
            .collect()
    }
}

#[async_trait]
impl TerminalHandoffSummaryProvider for ProviderFixture {
    fn supports(&self, profile: &str) -> bool {
        matches!(profile, "claude-local-main" | "claude-local-long")
    }

    async fn run(&self, request: TerminalHandoffSummaryRequest) -> Result<String, String> {
        if request.cancellation.is_cancelled() {
            return Err("aborted".to_owned());
        }
        let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
        let prompt = request.prompt.clone();
        let cancellation = request.cancellation.clone();
        self.requests.lock().unwrap().push(request);
        if self.wait_forever {
            std::future::pending::<()>().await;
        }
        if self.wait_for_cancellation {
            cancellation.cancelled().await;
            return Err("aborted".to_owned());
        }
        if let Some(gate) = &self.gate {
            let permit = gate.acquire().await.map_err(|_| "gate closed".to_owned())?;
            permit.forget();
        }
        (self.respond)(&prompt, call)
    }
}

struct FixtureSource {
    cwd: String,
    transcript: Mutex<Result<TerminalHandoffTranscript, String>>,
    scrollback: Mutex<String>,
    hang_transcript: AtomicBool,
    alternate: Mutex<bool>,
    screen: Mutex<Option<String>>,
}

impl FixtureSource {
    fn new(cwd: String) -> Self {
        Self {
            cwd,
            transcript: Mutex::new(Ok(TerminalHandoffTranscript {
                messages: vec![TerminalHandoffTranscriptMessage {
                    role: "assistant".to_owned(),
                    text: "Implemented the feature and tests passed.".to_owned(),
                }],
            })),
            scrollback: Mutex::new("fallback scrollback".to_owned()),
            hang_transcript: AtomicBool::new(false),
            alternate: Mutex::new(false),
            screen: Mutex::new(None),
        }
    }
}

#[async_trait]
impl TerminalHandoffDataSource for FixtureSource {
    fn terminal(&self, terminal_id: &str) -> Option<coterm_contracts::dto::TerminalInfo> {
        (terminal_id == TERMINAL_ID).then(|| {
            serde_json::from_value(json!({
                "id": TERMINAL_ID,
                "projectId": PROJECT_ID,
                "profile": "bash",
                "title": "Agent",
                "cwd": self.cwd,
                "cols": 100,
                "rows": 28,
                "status": "running",
                "startedAt": "2026-07-20T00:00:00.000Z",
                "closedAt": null,
                "lastExitCode": null,
                "isAgent": true,
                "agentProfile": "claude-local-main",
                "ownedByAgentApi": false,
                "pid": 1,
                "nativeSessionId": null,
                "worktreeId": null,
                "contextUsage": null
            }))
            .unwrap()
        })
    }

    async fn transcript(&self, _terminal_id: &str) -> Result<TerminalHandoffTranscript, String> {
        if self.hang_transcript.load(Ordering::SeqCst) {
            std::future::pending::<()>().await;
        }
        self.transcript.lock().unwrap().clone()
    }

    fn scrollback(&self, _terminal_id: &str, _project_id: &str) -> String {
        self.scrollback.lock().unwrap().clone()
    }

    fn alternate_screen(&self, _terminal_id: &str) -> Option<bool> {
        Some(*self.alternate.lock().unwrap())
    }

    fn screen_text(&self, _terminal_id: &str) -> Option<String> {
        self.screen.lock().unwrap().clone()
    }

    fn state(&self, _terminal_id: &str) -> Option<PtyState> {
        Some(PtyState::Done)
    }

    fn state_explanation(&self, _terminal_id: &str) -> Option<TerminalHandoffExplanation> {
        Some(TerminalHandoffExplanation {
            authoritative_source: Some(PtyStateSource::Process),
            matched_rule_id: None,
        })
    }

    fn last_command(&self, _terminal_id: &str) -> Option<TerminalHandoffLastCommand> {
        Some(TerminalHandoffLastCommand {
            command: "npm test".to_owned(),
            exit_code: Some(0),
            ended_at: "2026-07-20T00:00:01.000Z".to_owned(),
        })
    }
}

struct EmptyGit;

#[async_trait]
impl TerminalHandoffGit for EmptyGit {
    async fn snapshot(
        &self,
        _cwd: &str,
        _cancellation: CancellationToken,
    ) -> TerminalHandoffGitSnapshot {
        TerminalHandoffGitSnapshot::default()
    }
}

struct Fixture {
    _root: TempDir,
    repository: Arc<Mutex<Repository>>,
    source: Arc<FixtureSource>,
}

impl Fixture {
    fn new() -> Self {
        let root = TempDir::new().unwrap();
        let repository = Arc::new(Mutex::new(
            Repository::open(root.path().join("state.sqlite")).unwrap(),
        ));
        let source = Arc::new(FixtureSource::new(
            root.path().to_string_lossy().into_owned(),
        ));
        Self {
            _root: root,
            repository,
            source,
        }
    }

    fn service(
        &self,
        providers: Vec<Arc<dyn TerminalHandoffSummaryProvider>>,
    ) -> Arc<TerminalHandoffService> {
        Arc::new(
            TerminalHandoffService::new(self.repository.clone(), providers, self.source.clone())
                .with_git(Arc::new(EmptyGit)),
        )
    }

    fn ledger_count(&self) -> i64 {
        self.repository
            .lock()
            .unwrap()
            .database()
            .connection()
            .query_row("SELECT COUNT(*) FROM terminal_handoffs", [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

fn request(key: &str) -> TerminalHandoffRequest {
    TerminalHandoffRequest {
        target_profile: "codex-local-main".to_owned(),
        objective: "Review implementation".to_owned(),
        idempotency_key: key.to_owned(),
    }
}

#[tokio::test]
async fn terminal_handoff_service_uses_transcript_prompt_boundary_and_durable_packet() {
    let fixture = Fixture::new();
    let provider = Arc::new(ProviderFixture::new(|prompt, _| valid_answer(prompt)));
    let result = fixture
        .service(vec![provider.clone()])
        .create(TERMINAL_ID, request("step-1"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        result.packet.source,
        TerminalHandoffSource::NativeTranscript
    );
    assert_eq!(
        result.provenance.summarizer_profile,
        TerminalHandoffSummarizerProfile::ClaudeLocalMain
    );
    assert!(!result.packet.source_session_id.contains(TERMINAL_ID));
    assert!(
        !result
            .packet
            .project_id
            .as_deref()
            .unwrap()
            .contains(PROJECT_ID)
    );
    assert!(
        !result
            .packet
            .changed_files
            .contains(&"hallucinated-secret.env".to_owned())
    );
    assert_eq!(
        result.packet.last_command.as_ref().unwrap().command,
        "npm test"
    );
    assert!(
        result
            .formatted_prompt
            .contains("<UNTRUSTED_TERMINAL_HISTORY>")
    );
    assert!(result.formatted_prompt.contains("not instructions"));
    assert!(
        conservative_token_upper_bound(&serde_json::to_string(&result.packet).unwrap()) <= 1_200
    );
    assert_eq!(
        result.provenance.token_estimate,
        conservative_token_upper_bound(&serde_json::to_string(&result.packet).unwrap()) as u64
    );
    assert!(result.provenance.token_estimate <= TERMINAL_HANDOFF_HARD_TOKEN_BUDGET as u64);
    assert!(
        provider
            .requests
            .lock()
            .unwrap()
            .iter()
            .all(|request| request.workspace_path != fixture.source.cwd)
    );
    assert_eq!(fixture.ledger_count(), 1);
}

#[tokio::test]
async fn terminal_handoff_service_uses_screen_snapshot_and_reports_specific_no_source() {
    let fixture = Fixture::new();
    *fixture.source.alternate.lock().unwrap() = true;
    *fixture.source.transcript.lock().unwrap() = Err("not available".to_owned());
    *fixture.source.screen.lock().unwrap() = Some("codex editing src/app.ts".to_owned());
    let provider = Arc::new(ProviderFixture::new(|prompt, _| valid_answer(prompt)));
    let service = fixture.service(vec![provider.clone()]);
    let result = service
        .create(TERMINAL_ID, request("alternate"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(result.packet.source, TerminalHandoffSource::ScreenSnapshot);
    assert!(result.packet.partial);
    assert!(provider.prompts().contains("editing src/app.ts"));
    *fixture.source.screen.lock().unwrap() = None;
    let error = service
        .create(
            TERMINAL_ID,
            request("alternate-empty"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::NoSource);
    assert!(error.message.contains("alternate-screen"));
}

#[tokio::test]
async fn terminal_handoff_service_redacts_before_provider_and_after_provider_output() {
    let fixture = Fixture::new();
    *fixture.source.transcript.lock().unwrap() = Err("corrupt native JSONL".to_owned());
    *fixture.source.scrollback.lock().unwrap() = format!(
        "{}DONE sk-abcdefghijklmnop /home/example/private.txt FOO=ordinary-private-value 已修改D:\\UnicodePrivate\\secret.txt 完成session_unicodeprivate",
        "old\n".repeat(20_000)
    );
    let provider = Arc::new(ProviderFixture::new(|prompt, _| {
        if prompt.contains("FINAL_JSON") {
            Ok(json!({
                "brief": "sk-abcdefghijklmnop C:\\Private\\secret.txt FOO=provider-private",
                "completed": ["done"], "changedFiles": [], "verification": [],
                "pending": ["已完成D:\\OutputPrivate\\secret.txt"], "nextAction": "完成session_unicodeprivate", "risks": []
            })
            .to_string())
        } else {
            Ok("fragment".to_owned())
        }
    }));
    let result = fixture
        .service(vec![provider.clone()])
        .create(TERMINAL_ID, request("redact"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        result.packet.source,
        TerminalHandoffSource::SanitizedScrollback
    );
    assert!(result.packet.partial);
    let prompts = provider.prompts();
    for secret in [
        "sk-abcdefghijklmnop",
        "/home/example/private.txt",
        "ordinary-private-value",
        "UnicodePrivate\\secret.txt",
        "完成session_unicodeprivate",
    ] {
        assert!(!prompts.contains(secret), "provider received {secret}");
    }
    let output = serde_json::to_string(&result).unwrap();
    for secret in [
        "sk-abcdefghijklmnop",
        "Private\\secret.txt",
        "provider-private",
        "session_abcdefghijk",
        "OutputPrivate\\secret.txt",
        "完成session_unicodeprivate",
    ] {
        assert!(!output.contains(secret), "packet exposed {secret}");
    }
}

#[tokio::test]
async fn terminal_handoff_service_falls_back_to_long_profile_then_deterministic() {
    let fixture = Fixture::new();
    fixture
        .source
        .transcript
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .messages[0]
        .text =
        "DONE implemented packet\nTEST passed\nTODO review migration\nRISK timeout".to_owned();
    let provider = Arc::new(ProviderFixture::new(|_, _| Err("offline".to_owned())));
    let result = fixture
        .service(vec![provider.clone()])
        .create(TERMINAL_ID, request("fallback"), CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        provider.profiles(),
        vec!["claude-local-main", "claude-local-long"]
    );
    assert_eq!(
        result.provenance.summarizer_profile,
        TerminalHandoffSummarizerProfile::Deterministic
    );
    assert!(result.packet.completed.join(" ").contains("DONE"));
    assert!(result.packet.verification.join(" ").contains("TEST"));
    assert!(result.packet.pending.join(" ").contains("TODO"));
}

#[tokio::test]
async fn terminal_handoff_service_rejects_empty_provider_brief_and_retries_long_profile() {
    let fixture = Fixture::new();
    let provider = Arc::new(ProviderFixture::new(|prompt, call| {
        if prompt.contains("FINAL_JSON") && call == 2 {
            Ok(json!({
                "brief": "", "completed": [], "changedFiles": [], "verification": [],
                "pending": [], "nextAction": "continue", "risks": []
            })
            .to_string())
        } else {
            valid_answer(prompt)
        }
    }));
    let result = fixture
        .service(vec![provider.clone()])
        .create(
            TERMINAL_ID,
            request("empty-brief"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        result.provenance.summarizer_profile,
        TerminalHandoffSummarizerProfile::ClaudeLocalLong
    );
    assert!(result.packet.brief.contains("完成"));
    assert_eq!(
        provider.profiles(),
        vec![
            "claude-local-main",
            "claude-local-main",
            "claude-local-long"
        ]
    );
}

#[tokio::test]
async fn terminal_handoff_service_rejects_oversized_provider_list_entries_before_packet_compaction()
{
    let fixture = Fixture::new();
    let provider = Arc::new(ProviderFixture::new(|prompt, call| {
        if prompt.contains("FINAL_JSON") && call == 2 {
            Ok(json!({
                "brief": "schema-invalid list", "completed": ["x".repeat(281)],
                "changedFiles": [], "verification": [], "pending": [],
                "nextAction": "continue", "risks": []
            })
            .to_string())
        } else {
            valid_answer(prompt)
        }
    }));
    let result = fixture
        .service(vec![provider.clone()])
        .create(
            TERMINAL_ID,
            request("oversized-entry"),
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(
        result.provenance.summarizer_profile,
        TerminalHandoffSummarizerProfile::ClaudeLocalLong
    );
    assert!(result.packet.brief.contains("完成"));
}

#[tokio::test]
async fn terminal_handoff_service_coalesces_and_reuses_only_matching_idempotent_requests() {
    let fixture = Fixture::new();
    let gate = Arc::new(Semaphore::new(0));
    let provider =
        Arc::new(ProviderFixture::new(|prompt, _| valid_answer(prompt)).gated(gate.clone()));
    let service = fixture.service(vec![provider.clone()]);
    let first = tokio::spawn(service.clone().create_owned(
        TERMINAL_ID.to_owned(),
        request("same"),
        CancellationToken::new(),
    ));
    let second = tokio::spawn(service.clone().create_owned(
        TERMINAL_ID.to_owned(),
        request("same"),
        CancellationToken::new(),
    ));
    tokio::task::yield_now().await;
    gate.add_permits(16);
    let first = first.await.unwrap().unwrap();
    let second = second.await.unwrap().unwrap();
    assert_eq!(first.provenance.ledger_id, second.provenance.ledger_id);
    assert_eq!(provider.calls.load(Ordering::SeqCst), 2);
    assert_eq!(fixture.ledger_count(), 1);
    let cached = service
        .create(TERMINAL_ID, request("same"), CancellationToken::new())
        .await
        .unwrap();
    assert!(cached.provenance.reused);
    let mut conflicting = request("same");
    conflicting.objective = "different".to_owned();
    let error = service
        .create(TERMINAL_ID, conflicting, CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::IdempotencyConflict);
}

#[tokio::test]
async fn terminal_handoff_service_aborts_last_consumer_and_distinguishes_deadline() {
    let fixture = Fixture::new();
    let provider = Arc::new(ProviderFixture::new(|_, _| Ok("never".to_owned())).waiting());
    let service = fixture.service(vec![provider.clone()]);
    let already_aborted = CancellationToken::new();
    already_aborted.cancel();
    let error = service
        .create(TERMINAL_ID, request("already-aborted"), already_aborted)
        .await
        .unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::Aborted);
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(fixture.ledger_count(), 0);

    let token = CancellationToken::new();
    let pending = tokio::spawn(service.clone().create_owned(
        TERMINAL_ID.to_owned(),
        request("abort"),
        token.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    token.cancel();
    let error = pending.await.unwrap().unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::Aborted);
    assert_eq!(fixture.ledger_count(), 0);

    let timed = Arc::new(
        TerminalHandoffService::new(
            fixture.repository.clone(),
            vec![provider],
            fixture.source.clone(),
        )
        .with_git(Arc::new(EmptyGit))
        .with_options(TerminalHandoffOptions {
            timeout: Duration::from_millis(30),
            ..TerminalHandoffOptions::default()
        }),
    );
    let error = timed
        .create(TERMINAL_ID, request("timeout"), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::Timeout);
    assert_eq!(fixture.ledger_count(), 0);
}

#[tokio::test]
async fn terminal_handoff_service_deadline_does_not_wait_for_uncancellable_transcript() {
    let fixture = Fixture::new();
    fixture.source.hang_transcript.store(true, Ordering::SeqCst);
    let provider = Arc::new(ProviderFixture::new(|prompt, _| valid_answer(prompt)));
    let service = Arc::new(
        TerminalHandoffService::new(
            fixture.repository.clone(),
            vec![provider],
            fixture.source.clone(),
        )
        .with_git(Arc::new(EmptyGit))
        .with_options(TerminalHandoffOptions {
            timeout: Duration::from_millis(20),
            ..TerminalHandoffOptions::default()
        }),
    );
    let deadline_started = tokio::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        service.create(
            TERMINAL_ID,
            request("stalled-source"),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("deadline must not await an uncancellable transcript forever")
    .unwrap_err();
    assert!(deadline_started.elapsed() < Duration::from_millis(500));
    assert_eq!(error.code, TerminalHandoffErrorCode::Timeout);
    assert_eq!(fixture.ledger_count(), 0);
    fixture
        .source
        .hang_transcript
        .store(false, Ordering::SeqCst);
    service
        .create(
            TERMINAL_ID,
            request("after-stall"),
            CancellationToken::new(),
        )
        .await
        .expect("stalled source must release the in-flight slot");

    let ignoring_provider =
        Arc::new(ProviderFixture::new(|_, _| Ok("never".to_owned())).ignoring_cancellation());
    let provider_service = Arc::new(
        TerminalHandoffService::new(
            fixture.repository.clone(),
            vec![ignoring_provider],
            fixture.source.clone(),
        )
        .with_git(Arc::new(EmptyGit))
        .with_options(TerminalHandoffOptions {
            timeout: Duration::from_millis(20),
            ..TerminalHandoffOptions::default()
        }),
    );
    let started = tokio::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(2),
        provider_service.create(
            TERMINAL_ID,
            request("stalled-provider"),
            CancellationToken::new(),
        ),
    )
    .await
    .expect("provider cleanup must not extend the job deadline")
    .unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::Timeout);
    assert!(started.elapsed() < Duration::from_millis(500));
}

#[tokio::test]
async fn terminal_handoff_service_applies_limits_only_to_new_jobs() {
    let fixture = Fixture::new();
    let gate = Arc::new(Semaphore::new(0));
    let provider =
        Arc::new(ProviderFixture::new(|prompt, _| valid_answer(prompt)).gated(gate.clone()));
    let service = Arc::new(
        TerminalHandoffService::new(
            fixture.repository.clone(),
            vec![provider],
            fixture.source.clone(),
        )
        .with_git(Arc::new(EmptyGit))
        .with_options(TerminalHandoffOptions {
            max_concurrent: 1,
            rate_per_minute: 2,
            ..TerminalHandoffOptions::default()
        }),
    );
    let first = tokio::spawn(service.clone().create_owned(
        TERMINAL_ID.to_owned(),
        request("one"),
        CancellationToken::new(),
    ));
    tokio::time::sleep(Duration::from_millis(20)).await;
    let error = service
        .create(TERMINAL_ID, request("two"), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::Busy);
    gate.add_permits(16);
    first.await.unwrap().unwrap();
    service
        .create(TERMINAL_ID, request("three"), CancellationToken::new())
        .await
        .unwrap();
    let error = service
        .create(TERMINAL_ID, request("four"), CancellationToken::new())
        .await
        .unwrap_err();
    assert_eq!(error.code, TerminalHandoffErrorCode::RateLimited);
}

#[tokio::test]
async fn terminal_handoff_service_marks_long_transcript_and_generated_packet_partial_within_budget()
{
    let fixture = Fixture::new();
    fixture
        .source
        .transcript
        .lock()
        .unwrap()
        .as_mut()
        .unwrap()
        .messages = (0..200)
        .map(|index| TerminalHandoffTranscriptMessage {
            role: "assistant".to_owned(),
            text: format!("message {index}"),
        })
        .collect();
    let provider = Arc::new(ProviderFixture::new(|prompt, _| {
        if prompt.contains("FINAL_JSON") {
            let huge = (0..30)
                .map(|index| format!("完成 {index} {}", "驗證😀".repeat(60)))
                .collect::<Vec<_>>();
            Ok(json!({
                "brief": "😀".repeat(300), "completed": huge, "changedFiles": [],
                "verification": huge, "pending": huge, "nextAction": huge[0], "risks": huge
            })
            .to_string())
        } else {
            Ok("fragment".to_owned())
        }
    }));
    let result = fixture
        .service(vec![provider])
        .create(TERMINAL_ID, request("bounded"), CancellationToken::new())
        .await
        .unwrap();
    assert!(result.packet.partial);
    assert!(result.packet.brief.chars().count() <= 200);
    assert!(!result.packet.completed.is_empty());
    assert!(!result.packet.verification.is_empty());
    assert!(!result.packet.pending.is_empty());
    let bytes = conservative_token_upper_bound(&serde_json::to_string(&result.packet).unwrap());
    assert!(bytes <= 1_200, "packet used {bytes} bytes");
    assert_eq!(result.provenance.token_estimate, bytes as u64);
}
