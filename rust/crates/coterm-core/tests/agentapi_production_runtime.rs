use std::{
    collections::VecDeque,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use coterm_contracts::dto::{
    AgentApiWorkflow, AgentApiWorkflowState, PtyState, Worktree, WorktreePermissionsPreset,
    WorktreeStatus,
};
use coterm_core::{
    AgentApiGitDiff, AgentApiHandoffBuilder, AgentApiHandoffContext, AgentApiImplementationContext,
    AgentApiImplementerCommandInput, AgentApiImplementerCommands, AgentApiProductionDependencies,
    AgentApiProductionRuntime, AgentApiReviewRunResult, AgentApiReviewer, AgentApiRuntime,
    AgentApiRuntimeWaitResult, AgentApiSettingsProvider, AgentApiTerminalHost, AgentApiWaitFuture,
    AgentApiWaitOutcome, AgentApiWorkflowWaiter, AgentApiWorktreeHost, BoundedAgentApiGitDiff,
};
use serde_json::{Value, json};
use tempfile::TempDir;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const WORKTREE_ID: &str = "33333333-3333-4333-8333-333333333333";
const TERMINAL_ID: &str = "44444444-4444-4444-8444-444444444444";
const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

#[derive(Default)]
struct Fake {
    events: Mutex<Vec<String>>,
    opens: Mutex<Vec<(String, String, String)>>,
    commands: Mutex<Vec<AgentApiImplementerCommandInput>>,
    writes: Mutex<Vec<(String, String, bool)>>,
    native_ids: Mutex<Vec<(String, String)>>,
    gate_open: AtomicBool,
    open_started: Notify,
    open_release: Notify,
    reviewer_stuck: AtomicBool,
    worktree: Mutex<Option<Worktree>>,
    waits: Mutex<VecDeque<AgentApiRuntimeWaitResult>>,
}

impl Fake {
    fn event(&self, event: impl Into<String>) {
        self.events.lock().unwrap().push(event.into());
    }

    fn bind_worktree(&self) {
        *self.worktree.lock().unwrap() = Some(worktree());
    }
}

#[async_trait]
impl AgentApiSettingsProvider for Fake {
    fn settings(&self) -> Result<Value, String> {
        self.event("settings");
        Ok(json!({
            "proxyUrl": "http://127.0.0.1:8787",
            "customProfiles": {"claude-local-main": {"authToken": "profile-token"}}
        }))
    }
}

#[async_trait]
impl AgentApiWorktreeHost for Fake {
    async fn create_for_workflow(
        &self,
        project_id: &str,
        branch: Option<&str>,
        base_ref: Option<&str>,
    ) -> Result<Worktree, String> {
        self.event(format!("create:{project_id}:{branch:?}:{base_ref:?}"));
        *self.worktree.lock().unwrap() = Some(worktree());
        Ok(worktree())
    }

    fn workflow_worktree(&self, _worktree_id: &str) -> Result<Option<Worktree>, String> {
        Ok(self.worktree.lock().unwrap().clone())
    }
}

#[async_trait]
impl AgentApiTerminalHost for Fake {
    async fn open_workflow_tile(
        &self,
        project_id: &str,
        worktree_id: &str,
        profile: &str,
    ) -> Result<String, String> {
        self.opens.lock().unwrap().push((
            project_id.to_owned(),
            worktree_id.to_owned(),
            profile.to_owned(),
        ));
        self.event("open");
        self.open_started.notify_waiters();
        if self.gate_open.load(Ordering::SeqCst) {
            self.open_release.notified().await;
        }
        Ok(TERMINAL_ID.to_owned())
    }

    async fn set_workflow_native_session(
        &self,
        terminal_id: &str,
        native_session_id: &str,
    ) -> Result<(), String> {
        self.event("native");
        self.native_ids
            .lock()
            .unwrap()
            .push((terminal_id.to_owned(), native_session_id.to_owned()));
        Ok(())
    }

    fn write_workflow_terminal(
        &self,
        terminal_id: &str,
        data: &str,
        wait_for_shell_ready: bool,
    ) -> Result<(), String> {
        self.event("write");
        self.writes.lock().unwrap().push((
            terminal_id.to_owned(),
            data.to_owned(),
            wait_for_shell_ready,
        ));
        Ok(())
    }

    fn workflow_agent_state(&self, _terminal_id: &str) -> Option<PtyState> {
        Some(PtyState::Done)
    }
}

#[async_trait]
impl AgentApiImplementerCommands for Fake {
    async fn implementer_command(
        &self,
        input: AgentApiImplementerCommandInput,
    ) -> Result<String, String> {
        self.event("command");
        let marker = if input.resume { "RESUME" } else { "INITIAL" };
        self.commands.lock().unwrap().push(input);
        Ok(format!("{marker}_COMMAND"))
    }
}

impl AgentApiWorkflowWaiter for Fake {
    fn start_workflow_wait(
        &self,
        _terminal_id: String,
        target_state: PtyState,
        _timeout: Duration,
        _cancellation: CancellationToken,
    ) -> AgentApiWaitFuture {
        self.event(format!("wait:{target_state:?}"));
        let result = self
            .waits
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(AgentApiRuntimeWaitResult {
                outcome: AgentApiWaitOutcome::Matched,
                state: Some(target_state),
                reason: None,
            });
        Box::pin(async move { Ok(result) })
    }
}

#[async_trait]
impl AgentApiHandoffBuilder for Fake {
    async fn build_workflow_handoff(
        &self,
        terminal_id: &str,
        target_profile: &str,
        objective: &str,
        idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiHandoffContext, String> {
        self.event(format!(
            "handoff:{terminal_id}:{target_profile}:{objective}:{idempotency_key}"
        ));
        Ok(AgentApiHandoffContext {
            handoff_id: "77777777-7777-4777-8777-777777777777".to_owned(),
            packet: json!({"version": 1}),
            formatted_prompt: "bounded handoff".to_owned(),
        })
    }
}

#[async_trait]
impl AgentApiReviewer for Fake {
    async fn run_workflow_review(
        &self,
        workspace_path: &str,
        prompt: &str,
        cancellation: CancellationToken,
    ) -> Result<AgentApiReviewRunResult, String> {
        self.event(format!("review:{workspace_path}"));
        assert!(prompt.contains("bounded handoff"));
        assert!(prompt.contains("(no diff)"));
        if self.reviewer_stuck.load(Ordering::SeqCst) {
            cancellation.cancelled().await;
            return Err("review canceled".to_owned());
        }
        Ok(AgentApiReviewRunResult {
            raw: r#"{"verdict":"approved","summary":"ok","findings":[],"verification":[]}"#
                .to_owned(),
            session_id: "88888888-8888-4888-8888-888888888888".to_owned(),
        })
    }
}

#[allow(dead_code)]
struct NoDiff;

#[async_trait]
impl AgentApiGitDiff for NoDiff {
    async fn collect(
        &self,
        _cwd: &Path,
        _base_ref: &str,
        _cancellation: CancellationToken,
    ) -> Result<String, String> {
        Ok("(no diff)".to_owned())
    }
}

fn runtime(fake: &Arc<Fake>) -> AgentApiProductionRuntime {
    AgentApiProductionRuntime::new(AgentApiProductionDependencies {
        settings: fake.clone(),
        terminals: fake.clone(),
        worktrees: fake.clone(),
        waits: fake.clone(),
        handoffs: fake.clone(),
        reviewer: fake.clone(),
        commands: fake.clone(),
    })
    .with_git_diff(Arc::new(NoDiff))
}

#[tokio::test]
async fn production_dispatch_binds_uuid_before_initial_automation_write() {
    let fake = Arc::new(Fake::default());
    let result = runtime(&fake)
        .prepare_and_dispatch_implementation(&workflow(), "step-key", CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(
        result,
        AgentApiImplementationContext {
            worktree_id: WORKTREE_ID.to_owned(),
            worktree_path: "/tmp/agentapi-worktree".to_owned(),
            terminal_id: TERMINAL_ID.to_owned(),
            session_id: result.session_id.clone(),
        }
    );
    uuid::Uuid::parse_str(&result.session_id).unwrap();
    let commands = fake.commands.lock().unwrap();
    assert_eq!(commands.len(), 1);
    assert!(!commands[0].resume);
    assert_eq!(commands[0].session_id, result.session_id);
    assert_eq!(commands[0].auth_token, "profile-token");
    assert!(
        commands[0]
            .prompt
            .contains("<HUMAN_TASK>\ntask\n</HUMAN_TASK>")
    );
    assert_eq!(fake.native_ids.lock().unwrap()[0].1, result.session_id);
    assert_eq!(
        fake.writes.lock().unwrap().as_slice(),
        &[(TERMINAL_ID.to_owned(), "INITIAL_COMMAND\r".to_owned(), true)]
    );
    assert_eq!(
        fake.events.lock().unwrap().as_slice(),
        &[
            "settings",
            "create:66666666-6666-4666-8666-666666666666:None:None",
            "open",
            "settings",
            "command",
            "native",
            "write"
        ]
    );
}

#[tokio::test]
async fn production_cancel_after_open_does_not_bind_or_send_a_prompt() {
    let fake = Arc::new(Fake::default());
    fake.gate_open.store(true, Ordering::SeqCst);
    let runtime = Arc::new(runtime(&fake));
    let cancellation = CancellationToken::new();
    let task = tokio::spawn({
        let runtime = runtime.clone();
        let cancellation = cancellation.clone();
        async move {
            runtime
                .prepare_and_dispatch_implementation(&workflow(), "step-key", cancellation)
                .await
        }
    });
    fake.open_started.notified().await;
    cancellation.cancel();
    fake.open_release.notify_waiters();
    let error = task.await.unwrap().unwrap_err();
    assert!(error.contains("after terminal creation"), "{error}");
    assert!(fake.commands.lock().unwrap().is_empty());
    assert!(fake.native_ids.lock().unwrap().is_empty());
    assert!(fake.writes.lock().unwrap().is_empty());
}

#[tokio::test]
async fn production_correction_registers_running_wait_before_resume_write() {
    let fake = Arc::new(Fake::default());
    fake.bind_worktree();
    let result = runtime(&fake)
        .dispatch_correction(
            &workflow(),
            &coterm_contracts::dto::AgentApiReviewResult {
                verdict: coterm_contracts::dto::AgentApiReviewVerdict::ChangesRequested,
                summary: "fix".to_owned(),
                findings: vec![],
                verification: vec![],
            },
            "correction-key",
            CancellationToken::new(),
        )
        .await
        .unwrap();
    assert_eq!(result.outcome, AgentApiWaitOutcome::Matched);
    assert!(fake.commands.lock().unwrap()[0].resume);
    assert_eq!(fake.commands.lock().unwrap()[0].session_id, SESSION_ID);
    assert_eq!(
        fake.events.lock().unwrap().as_slice(),
        &["settings", "settings", "command", "wait:Running", "write"]
    );
    assert_eq!(fake.writes.lock().unwrap()[0].1, "RESUME_COMMAND\r");
    assert!(!fake.writes.lock().unwrap()[0].2);
}

#[tokio::test]
async fn production_rejects_unknown_reviewers_and_paid_proxy_fallback() {
    let fake = Arc::new(Fake::default());
    let result = runtime(&fake)
        .prepare_and_dispatch_implementation(
            &AgentApiWorkflow {
                reviewer: "codex-official".to_owned(),
                ..workflow()
            },
            "step-key",
            CancellationToken::new(),
        )
        .await;
    assert!(result.unwrap_err().contains("MVP roles"));
    assert!(fake.opens.lock().unwrap().is_empty());

    let non_loopback = Arc::new(NonLoopbackSettings);
    let dependencies = AgentApiProductionDependencies {
        settings: non_loopback,
        terminals: fake.clone(),
        worktrees: fake.clone(),
        waits: fake.clone(),
        handoffs: fake.clone(),
        reviewer: fake.clone(),
        commands: fake.clone(),
    };
    let result = AgentApiProductionRuntime::new(dependencies)
        .prepare_and_dispatch_implementation(&workflow(), "step-key", CancellationToken::new())
        .await;
    assert!(result.unwrap_err().contains("loopback"));
    assert!(fake.opens.lock().unwrap().is_empty());
}

struct NonLoopbackSettings;
#[async_trait]
impl AgentApiSettingsProvider for NonLoopbackSettings {
    fn settings(&self) -> Result<Value, String> {
        Ok(json!({"proxyUrl": "https://api.example.com"}))
    }
}

#[tokio::test]
async fn production_review_deadline_covers_diff_and_reviewer_as_one_job() {
    let fake = Arc::new(Fake::default());
    fake.bind_worktree();
    fake.reviewer_stuck.store(true, Ordering::SeqCst);
    let result = runtime(&fake)
        .with_review_timeout(Duration::from_millis(20))
        .run_read_only_review(
            &workflow(),
            &AgentApiHandoffContext {
                handoff_id: "77777777-7777-4777-8777-777777777777".to_owned(),
                packet: Value::Null,
                formatted_prompt: "bounded handoff".to_owned(),
            },
            "review-key",
            CancellationToken::new(),
        )
        .await;
    assert_eq!(result.unwrap_err(), "Read-only reviewer timed out.");
}

#[tokio::test]
async fn production_bounded_git_diff_includes_all_sections_without_ansi() {
    let directory = TempDir::new().unwrap();
    git(directory.path(), &["init", "-b", "main"]).await;
    git(
        directory.path(),
        &["config", "user.email", "test@example.com"],
    )
    .await;
    git(directory.path(), &["config", "user.name", "Test"]).await;
    tokio::fs::write(directory.path().join("tracked.txt"), "base\n")
        .await
        .unwrap();
    git(directory.path(), &["add", "tracked.txt"]).await;
    git(directory.path(), &["commit", "-m", "base"]).await;
    tokio::fs::write(directory.path().join("tracked.txt"), "base\nunstaged\n")
        .await
        .unwrap();
    tokio::fs::write(directory.path().join("staged.txt"), "staged\n")
        .await
        .unwrap();
    git(directory.path(), &["add", "staged.txt"]).await;
    tokio::fs::write(directory.path().join("untracked.txt"), "untracked\n")
        .await
        .unwrap();

    let diff = BoundedAgentApiGitDiff
        .collect(directory.path(), "HEAD", CancellationToken::new())
        .await
        .unwrap();
    assert!(!diff.contains("## committed"));
    assert!(diff.contains("## unstaged"));
    assert!(diff.contains("+unstaged"));
    assert!(diff.contains("## staged"));
    assert!(diff.contains("?? untracked.txt"));
    assert!(!diff.contains('\u{1b}'));
    assert!(diff.encode_utf16().count() <= 40_100);
}

async fn git(cwd: &Path, args: &[&str]) {
    let output = tokio::process::Command::new("git")
        .args(args)
        .current_dir(cwd)
        .output()
        .await
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn workflow() -> AgentApiWorkflow {
    AgentApiWorkflow {
        id: "55555555-5555-4555-8555-555555555555".to_owned(),
        project_id: "66666666-6666-4666-8666-666666666666".to_owned(),
        task: "task".to_owned(),
        idempotency_key: "key".to_owned(),
        branch: None,
        base_ref: None,
        implementer: "claude-local-main".to_owned(),
        reviewer: "codex-local-main".to_owned(),
        state: AgentApiWorkflowState::ChangesRequested,
        resume_state: None,
        review_loop: 1,
        worktree_id: Some(WORKTREE_ID.to_owned()),
        worktree_path: Some("/tmp/agentapi-worktree".to_owned()),
        terminal_id: Some(TERMINAL_ID.to_owned()),
        session_id: Some(SESSION_ID.to_owned()),
        handoff_id: Some("77777777-7777-4777-8777-777777777777".to_owned()),
        last_outcome: None,
        revision: 1,
        created_at: "2026-07-20T00:00:00.000Z".to_owned(),
        updated_at: "2026-07-20T00:00:00.000Z".to_owned(),
        started_at: Some("2026-07-20T00:00:00.000Z".to_owned()),
        completed_at: None,
    }
}

fn worktree() -> Worktree {
    Worktree {
        id: WORKTREE_ID.to_owned(),
        project_id: "66666666-6666-4666-8666-666666666666".to_owned(),
        branch: "codex/test".to_owned(),
        worktree_path: "/tmp/agentapi-worktree".to_owned(),
        base_ref: "main".to_owned(),
        status: WorktreeStatus::Active,
        native_session_id: None,
        resume_command: None,
        pr_url: None,
        permissions_preset: WorktreePermissionsPreset::Ask,
        has_running_terminal: false,
        created_at: "2026-07-20T00:00:00.000Z".to_owned(),
        updated_at: "2026-07-20T00:00:00.000Z".to_owned(),
        closed_at: None,
    }
}
