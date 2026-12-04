use std::{
    collections::{HashMap, VecDeque},
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use coterm_contracts::dto::{
    AgentApiReviewResult, AgentApiWorkflowCreate, CreateProjectInput, PtyState,
    WorktreePermissionsPreset,
};
use coterm_storage::{CreateWorktreeRecord, Repository};
use serde_json::json;
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{
    AgentApiHandoffContext, AgentApiImplementationContext, AgentApiOrchestrator,
    AgentApiReviewRunResult, AgentApiRuntime, AgentApiRuntimeWaitResult, AgentApiWaitOutcome,
    parse_strict_review_result,
};

fn approved() -> AgentApiReviewResult {
    serde_json::from_value(json!({
        "verdict":"approved",
        "summary":"Focused verification passed.",
        "findings":[],
        "verification":["unit tests passed"]
    }))
    .unwrap()
}

fn changes() -> AgentApiReviewResult {
    serde_json::from_value(json!({
        "verdict":"changes_requested",
        "summary":"Fix the major finding.",
        "findings":[{"severity":"major","file":"src/a.ts","line":2,"message":"Missing guard."}],
        "verification":[]
    }))
    .unwrap()
}

struct FakeRuntime {
    repository: Arc<Mutex<Repository>>,
    prepare_count: AtomicUsize,
    correction_count: AtomicUsize,
    review_count: AtomicUsize,
    cancel_count: AtomicUsize,
    active_waits: AtomicUsize,
    max_active_waits: AtomicUsize,
    handoff_keys: Mutex<Vec<String>>,
    dispatch_session_ids: Mutex<Vec<String>>,
    reviews: Mutex<VecDeque<String>>,
    waits: Mutex<VecDeque<AgentApiRuntimeWaitResult>>,
    states: Mutex<HashMap<String, PtyState>>,
    block_wait: bool,
    wait_started: Notify,
    two_waits: Notify,
}

impl FakeRuntime {
    fn new(repository: Arc<Mutex<Repository>>, reviews: Vec<AgentApiReviewResult>) -> Self {
        Self {
            repository,
            prepare_count: AtomicUsize::new(0),
            correction_count: AtomicUsize::new(0),
            review_count: AtomicUsize::new(0),
            cancel_count: AtomicUsize::new(0),
            active_waits: AtomicUsize::new(0),
            max_active_waits: AtomicUsize::new(0),
            handoff_keys: Mutex::new(Vec::new()),
            dispatch_session_ids: Mutex::new(Vec::new()),
            reviews: Mutex::new(
                reviews
                    .into_iter()
                    .map(|review| serde_json::to_string(&review).unwrap())
                    .collect(),
            ),
            waits: Mutex::new(VecDeque::new()),
            states: Mutex::new(HashMap::new()),
            block_wait: false,
            wait_started: Notify::new(),
            two_waits: Notify::new(),
        }
    }

    fn blocked(repository: Arc<Mutex<Repository>>) -> Self {
        Self {
            block_wait: true,
            ..Self::new(repository, vec![approved()])
        }
    }

    fn active_waits(&self) -> usize {
        self.active_waits.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl AgentApiRuntime for FakeRuntime {
    async fn prepare_and_dispatch_implementation(
        &self,
        workflow: &coterm_contracts::dto::AgentApiWorkflow,
        _idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiImplementationContext, String> {
        self.prepare_count.fetch_add(1, Ordering::SeqCst);
        let worktree_id = Uuid::new_v4().to_string();
        let terminal_id = Uuid::new_v4().to_string();
        let session_id = Uuid::new_v4().to_string();
        let worktree_path = format!("/tmp/coterm-orchestrator/{worktree_id}");
        self.repository
            .lock()
            .unwrap()
            .create_worktree(CreateWorktreeRecord {
                id: worktree_id.clone(),
                project_id: workflow.project_id.clone(),
                branch: format!("codex/test-{}", &worktree_id[..8]),
                worktree_path: worktree_path.clone(),
                base_ref: "main".into(),
                permissions_preset: WorktreePermissionsPreset::Ask,
            })
            .unwrap();
        self.states
            .lock()
            .unwrap()
            .insert(terminal_id.clone(), PtyState::Running);
        self.dispatch_session_ids
            .lock()
            .unwrap()
            .push(session_id.clone());
        Ok(AgentApiImplementationContext {
            worktree_id,
            worktree_path,
            terminal_id,
            session_id,
        })
    }

    async fn wait_for_implementation(
        &self,
        workflow: &coterm_contracts::dto::AgentApiWorkflow,
        cancellation: CancellationToken,
    ) -> Result<AgentApiRuntimeWaitResult, String> {
        self.wait_started.notify_one();
        if self.block_wait {
            let active = self.active_waits.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active_waits.fetch_max(active, Ordering::SeqCst);
            if active == 2 {
                self.two_waits.notify_one();
            }
            cancellation.cancelled().await;
            self.active_waits.fetch_sub(1, Ordering::SeqCst);
            return Ok(AgentApiRuntimeWaitResult {
                outcome: AgentApiWaitOutcome::Interrupted,
                state: workflow
                    .terminal_id
                    .as_ref()
                    .and_then(|id| self.states.lock().unwrap().get(id).copied()),
                reason: None,
            });
        }
        let result = self
            .waits
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or(AgentApiRuntimeWaitResult {
                outcome: AgentApiWaitOutcome::Matched,
                state: Some(PtyState::Done),
                reason: None,
            });
        if let (Some(id), Some(state)) = (&workflow.terminal_id, result.state) {
            self.states.lock().unwrap().insert(id.clone(), state);
        }
        Ok(result)
    }

    async fn build_review_handoff(
        &self,
        _workflow: &coterm_contracts::dto::AgentApiWorkflow,
        idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiHandoffContext, String> {
        self.handoff_keys
            .lock()
            .unwrap()
            .push(idempotency_key.to_owned());
        Ok(AgentApiHandoffContext {
            handoff_id: Uuid::new_v4().to_string(),
            packet: json!({"version":1,"brief":"safe"}),
            formatted_prompt: "<terminal_handoff>safe packet</terminal_handoff>".into(),
        })
    }

    async fn run_read_only_review(
        &self,
        _workflow: &coterm_contracts::dto::AgentApiWorkflow,
        _handoff: &AgentApiHandoffContext,
        _idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiReviewRunResult, String> {
        let count = self.review_count.fetch_add(1, Ordering::SeqCst) + 1;
        let raw = self
            .reviews
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| serde_json::to_string(&approved()).unwrap());
        Ok(AgentApiReviewRunResult {
            raw,
            session_id: format!("review-{count}"),
        })
    }

    async fn dispatch_correction(
        &self,
        workflow: &coterm_contracts::dto::AgentApiWorkflow,
        _review: &AgentApiReviewResult,
        _idempotency_key: &str,
        _cancellation: CancellationToken,
    ) -> Result<AgentApiRuntimeWaitResult, String> {
        self.correction_count.fetch_add(1, Ordering::SeqCst);
        self.dispatch_session_ids
            .lock()
            .unwrap()
            .push(workflow.session_id.clone().unwrap());
        if let Some(id) = &workflow.terminal_id {
            self.states
                .lock()
                .unwrap()
                .insert(id.clone(), PtyState::Running);
        }
        Ok(AgentApiRuntimeWaitResult {
            outcome: AgentApiWaitOutcome::Matched,
            state: Some(PtyState::Running),
            reason: None,
        })
    }

    fn get_agent_state(&self, terminal_id: &str) -> Option<PtyState> {
        self.states.lock().unwrap().get(terminal_id).copied()
    }

    async fn cancel(
        &self,
        _workflow: &coterm_contracts::dto::AgentApiWorkflow,
    ) -> Result<(), String> {
        self.cancel_count.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

fn fixture() -> (Arc<Mutex<Repository>>, String) {
    let mut repository = Repository::open_in_memory().unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "orchestrator".into(),
            workspace_path: "/tmp/orchestrator".into(),
        })
        .unwrap();
    (Arc::new(Mutex::new(repository)), project.id)
}

fn input(project_id: &str, key: &str) -> AgentApiWorkflowCreate {
    AgentApiWorkflowCreate {
        project_id: project_id.to_owned(),
        task: format!("Implement {key}"),
        idempotency_key: format!("workflow-{key}-{}", Uuid::new_v4()),
        branch: None,
        base_ref: None,
        implementer: "claude-local-main".into(),
        reviewer: "codex-local-main".into(),
    }
}

async fn idle(
    orchestrator: &AgentApiOrchestrator,
    id: &str,
) -> coterm_contracts::dto::AgentApiWorkflow {
    tokio::time::timeout(Duration::from_secs(2), orchestrator.wait_for_idle(id))
        .await
        .expect("workflow did not become idle")
        .unwrap()
}

#[tokio::test]
async fn agentapi_orchestrator_runs_implementation_handoff_and_strict_review() {
    let (repository, project_id) = fixture();
    let runtime = Arc::new(FakeRuntime::new(repository.clone(), vec![approved()]));
    let orchestrator = AgentApiOrchestrator::new(repository.clone(), runtime.clone());
    let created = orchestrator
        .create(input(&project_id, "happy"))
        .await
        .unwrap();
    let final_workflow = idle(&orchestrator, &created.id).await;
    assert_eq!(
        final_workflow.state,
        coterm_contracts::dto::AgentApiWorkflowState::ReadyForHumanReview
    );
    assert_eq!(final_workflow.review_loop, 1);
    assert!(final_workflow.worktree_id.is_some());
    assert_eq!(runtime.prepare_count.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.review_count.load(Ordering::SeqCst), 1);
    let steps = repository
        .lock()
        .unwrap()
        .list_agent_api_steps(&created.id)
        .unwrap();
    assert_eq!(steps.len(), 4);
    assert!(
        steps
            .iter()
            .all(|step| step.status == coterm_contracts::dto::AgentApiStepStatus::Completed)
    );
    orchestrator.shutdown().await;
}

#[tokio::test]
async fn agentapi_orchestrator_reuses_session_for_corrections_and_caps_review_loops() {
    let (repository, project_id) = fixture();
    let runtime = Arc::new(FakeRuntime::new(
        repository.clone(),
        vec![changes(), approved()],
    ));
    let orchestrator = AgentApiOrchestrator::new(repository.clone(), runtime.clone());
    let created = orchestrator
        .create(input(&project_id, "one-correction"))
        .await
        .unwrap();
    let final_workflow = idle(&orchestrator, &created.id).await;
    assert_eq!(final_workflow.review_loop, 2);
    assert_eq!(runtime.correction_count.load(Ordering::SeqCst), 1);
    {
        let sessions = runtime.dispatch_session_ids.lock().unwrap();
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0], sessions[1]);
    }
    {
        let steps = repository
            .lock()
            .unwrap()
            .list_agent_api_steps(&created.id)
            .unwrap();
        assert!(steps.iter().any(|step| {
            step.kind == coterm_contracts::dto::AgentApiStepKind::CorrectionRunningWait
                && step.status == coterm_contracts::dto::AgentApiStepStatus::Completed
        }));
    }
    orchestrator.shutdown().await;

    let runtime = Arc::new(FakeRuntime::new(
        repository.clone(),
        vec![changes(), changes(), changes()],
    ));
    let orchestrator = AgentApiOrchestrator::new(repository, runtime.clone());
    let created = orchestrator
        .create(input(&project_id, "loop-cap"))
        .await
        .unwrap();
    let final_workflow = idle(&orchestrator, &created.id).await;
    assert_eq!(
        final_workflow.state,
        coterm_contracts::dto::AgentApiWorkflowState::NeedsHuman
    );
    assert_eq!(final_workflow.review_loop, 3);
    assert_eq!(
        final_workflow.last_outcome.unwrap().code,
        "review_loop_limit"
    );
    assert_eq!(runtime.correction_count.load(Ordering::SeqCst), 2);
    orchestrator.shutdown().await;
}

#[tokio::test]
async fn agentapi_orchestrator_attention_and_invalid_review_fail_closed() {
    let (repository, project_id) = fixture();
    let runtime = Arc::new(FakeRuntime::new(repository.clone(), vec![approved()]));
    runtime
        .waits
        .lock()
        .unwrap()
        .push_back(AgentApiRuntimeWaitResult {
            outcome: AgentApiWaitOutcome::Interrupted,
            state: Some(PtyState::ApprovalRequired),
            reason: None,
        });
    let orchestrator = AgentApiOrchestrator::new(repository.clone(), runtime.clone());
    let created = orchestrator
        .create(input(&project_id, "attention"))
        .await
        .unwrap();
    let paused = idle(&orchestrator, &created.id).await;
    assert_eq!(
        paused.state,
        coterm_contracts::dto::AgentApiWorkflowState::NeedsHuman
    );
    assert_eq!(
        paused.resume_state,
        Some(coterm_contracts::dto::AgentApiWorkflowState::WaitingImplementation)
    );
    assert!(orchestrator.resume(&created.id).await.is_err());
    assert_eq!(runtime.review_count.load(Ordering::SeqCst), 0);
    orchestrator.shutdown().await;

    let runtime = Arc::new(FakeRuntime::new(repository.clone(), vec![]));
    runtime
        .reviews
        .lock()
        .unwrap()
        .push_back("```json\n{}\n```".into());
    let orchestrator = AgentApiOrchestrator::new(repository, runtime.clone());
    let created = orchestrator
        .create(input(&project_id, "invalid-review"))
        .await
        .unwrap();
    let invalid = idle(&orchestrator, &created.id).await;
    assert_eq!(
        invalid.state,
        coterm_contracts::dto::AgentApiWorkflowState::NeedsHuman
    );
    assert_eq!(
        invalid.last_outcome.unwrap().code,
        "review_failed_or_invalid"
    );
    orchestrator.shutdown().await;
}

#[tokio::test]
async fn agentapi_orchestrator_recovers_without_resending_ambiguous_dispatch() {
    let (repository, project_id) = fixture();
    let created = repository
        .lock()
        .unwrap()
        .create_agent_api_workflow(input(&project_id, "restart"))
        .unwrap();
    repository
        .lock()
        .unwrap()
        .save_agent_api_workflow(
            coterm_contracts::dto::AgentApiWorkflow {
                state: coterm_contracts::dto::AgentApiWorkflowState::DispatchingImplementation,
                ..created.clone()
            },
            created.revision,
        )
        .unwrap();
    let runtime = Arc::new(FakeRuntime::new(repository.clone(), vec![approved()]));
    let orchestrator = AgentApiOrchestrator::new(repository, runtime.clone());
    orchestrator.recover().await.unwrap();
    let (workflow, _) = orchestrator.get(&created.id).unwrap();
    assert_eq!(
        workflow.state,
        coterm_contracts::dto::AgentApiWorkflowState::NeedsHuman
    );
    assert_eq!(
        workflow.last_outcome.unwrap().code,
        "restart_ambiguous_dispatch"
    );
    assert_eq!(runtime.prepare_count.load(Ordering::SeqCst), 0);
    orchestrator.shutdown().await;
}

#[tokio::test]
async fn agentapi_orchestrator_reattaches_existing_wait_without_resending_implementation() {
    let (repository, project_id) = fixture();
    let created = repository
        .lock()
        .unwrap()
        .create_agent_api_workflow(input(&project_id, "restart-wait"))
        .unwrap();
    let worktree_id = Uuid::new_v4().to_string();
    let terminal_id = Uuid::new_v4().to_string();
    let session_id = Uuid::new_v4().to_string();
    let worktree_path = format!("/tmp/coterm-orchestrator/{worktree_id}");
    repository
        .lock()
        .unwrap()
        .create_worktree(CreateWorktreeRecord {
            id: worktree_id.clone(),
            project_id: project_id.to_owned(),
            branch: "codex/restart-wait".into(),
            worktree_path: worktree_path.clone(),
            base_ref: "main".into(),
            permissions_preset: WorktreePermissionsPreset::Ask,
        })
        .unwrap();
    repository
        .lock()
        .unwrap()
        .save_agent_api_workflow(
            coterm_contracts::dto::AgentApiWorkflow {
                state: coterm_contracts::dto::AgentApiWorkflowState::WaitingImplementation,
                worktree_id: Some(worktree_id),
                worktree_path: Some(worktree_path),
                terminal_id: Some(terminal_id.clone()),
                session_id: Some(session_id),
                ..created.clone()
            },
            created.revision,
        )
        .unwrap();
    let runtime = Arc::new(FakeRuntime::new(repository.clone(), vec![approved()]));
    runtime
        .states
        .lock()
        .unwrap()
        .insert(terminal_id, PtyState::Running);
    let orchestrator = AgentApiOrchestrator::new(repository, runtime.clone());
    orchestrator.recover().await.unwrap();
    let final_workflow = idle(&orchestrator, &created.id).await;
    assert_eq!(
        final_workflow.state,
        coterm_contracts::dto::AgentApiWorkflowState::ReadyForHumanReview
    );
    assert_eq!(runtime.prepare_count.load(Ordering::SeqCst), 0);
    assert_eq!(runtime.review_count.load(Ordering::SeqCst), 1);
    orchestrator.shutdown().await;
}

#[tokio::test]
async fn agentapi_orchestrator_cancel_aborts_wait_and_preserves_context() {
    let (repository, project_id) = fixture();
    let runtime = Arc::new(FakeRuntime::blocked(repository.clone()));
    let orchestrator = AgentApiOrchestrator::new(repository, runtime.clone());
    let created = orchestrator
        .create(input(&project_id, "cancel"))
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(2), runtime.wait_started.notified())
        .await
        .unwrap();
    let canceled = orchestrator.cancel(&created.id).await.unwrap();
    idle(&orchestrator, &created.id).await;
    assert_eq!(
        canceled.state,
        coterm_contracts::dto::AgentApiWorkflowState::Canceled
    );
    assert!(canceled.worktree_id.is_some());
    assert!(canceled.terminal_id.is_some());
    assert_eq!(runtime.cancel_count.load(Ordering::SeqCst), 1);
    assert_eq!(runtime.active_waits(), 0);
    orchestrator.shutdown().await;
}

#[tokio::test]
async fn agentapi_orchestrator_enforces_two_active_workflows() {
    let (repository, project_id) = fixture();
    let runtime = Arc::new(FakeRuntime::blocked(repository.clone()));
    let orchestrator = AgentApiOrchestrator::new(repository.clone(), runtime.clone());
    let mut workflows = Vec::new();
    for key in ["capacity-a", "capacity-b", "capacity-c"] {
        workflows.push(orchestrator.create(input(&project_id, key)).await.unwrap());
    }
    tokio::time::timeout(Duration::from_secs(2), runtime.two_waits.notified())
        .await
        .unwrap();
    assert_eq!(runtime.max_active_waits.load(Ordering::SeqCst), 2);
    let queued = workflows
        .iter()
        .filter(|workflow| {
            repository
                .lock()
                .unwrap()
                .get_agent_api_workflow(&workflow.id)
                .unwrap()
                .unwrap()
                .state
                == coterm_contracts::dto::AgentApiWorkflowState::Queued
        })
        .count();
    assert_eq!(queued, 1);
    for workflow in workflows {
        orchestrator.cancel(&workflow.id).await.unwrap();
    }
    orchestrator.shutdown().await;
}

#[test]
fn agentapi_strict_review_accepts_integral_numbers_and_rejects_null_optionals() {
    let raw = json!({
        "verdict":"changes_requested",
        "summary":"Fix the finding.",
        "findings":[{"severity":"major","line":1.0,"message":"Missing guard."}],
        "verification":[]
    });
    let review = parse_strict_review_result(&raw.to_string()).unwrap();
    assert_eq!(review.findings[0].line, Some(1));
    assert_eq!(review.findings[0].file, None);
    assert_eq!(review.findings[0].suggested_fix, None);

    for field in ["file", "line", "suggestedFix"] {
        let mut invalid = raw.clone();
        invalid["findings"][0][field] = serde_json::Value::Null;
        assert!(
            parse_strict_review_result(&invalid.to_string()).is_err(),
            "accepted null {field}"
        );
    }
    for line in [
        json!(0),
        json!(-1),
        json!(1.5),
        json!(9_007_199_254_740_992_f64),
    ] {
        let mut invalid = raw.clone();
        invalid["findings"][0]["line"] = line;
        assert!(parse_strict_review_result(&invalid.to_string()).is_err());
    }
}
