//! Durable, fail-closed AgentApi implementation/review orchestration.
//!
//! The runtime boundary performs host PTY/provider work. This module owns the
//! persistent state machine, stable step idempotency keys, queueing and revision
//! checks; ambiguous dispatch states are never retried automatically.

use std::{
    collections::{HashMap, HashSet, VecDeque},
    fmt::{Display, Formatter},
    sync::{Arc, Mutex},
};

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    AgentApiReviewResult, AgentApiReviewSeverity, AgentApiReviewVerdict, AgentApiStepKind,
    AgentApiStepStatus, AgentApiWorkflow, AgentApiWorkflowCreate, AgentApiWorkflowOutcome,
    AgentApiWorkflowState, AgentApiWorkflowStep, PtyState,
};
use coterm_security::safe_error_message;
use coterm_storage::{CreateAgentApiStepInput, Repository, StorageError};
use serde_json::Value;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;
use tracing::error;
use uuid::{Uuid, Variant};

pub const AGENTAPI_MAX_ACTIVE: usize = 2;
pub const AGENTAPI_MAX_REVIEW_LOOPS: i64 = 3;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentApiWaitOutcome {
    Matched,
    Interrupted,
    Timeout,
    Closed,
    Shutdown,
}

impl AgentApiWaitOutcome {
    fn as_str(self) -> &'static str {
        match self {
            Self::Matched => "matched",
            Self::Interrupted => "interrupted",
            Self::Timeout => "timeout",
            Self::Closed => "closed",
            Self::Shutdown => "shutdown",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiRuntimeWaitResult {
    pub outcome: AgentApiWaitOutcome,
    pub state: Option<PtyState>,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiImplementationContext {
    pub worktree_id: String,
    pub worktree_path: String,
    pub terminal_id: String,
    pub session_id: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct AgentApiHandoffContext {
    pub handoff_id: String,
    /// Opaque here by design; P6.6 owns the versioned handoff packet schema.
    pub packet: Value,
    pub formatted_prompt: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiReviewRunResult {
    pub raw: String,
    pub session_id: String,
}

#[async_trait]
pub trait AgentApiRuntime: Send + Sync + 'static {
    async fn prepare_and_dispatch_implementation(
        &self,
        workflow: &AgentApiWorkflow,
        idempotency_key: &str,
        cancellation: CancellationToken,
    ) -> Result<AgentApiImplementationContext, String>;

    async fn wait_for_implementation(
        &self,
        workflow: &AgentApiWorkflow,
        cancellation: CancellationToken,
    ) -> Result<AgentApiRuntimeWaitResult, String>;

    async fn build_review_handoff(
        &self,
        workflow: &AgentApiWorkflow,
        idempotency_key: &str,
        cancellation: CancellationToken,
    ) -> Result<AgentApiHandoffContext, String>;

    async fn run_read_only_review(
        &self,
        workflow: &AgentApiWorkflow,
        handoff: &AgentApiHandoffContext,
        idempotency_key: &str,
        cancellation: CancellationToken,
    ) -> Result<AgentApiReviewRunResult, String>;

    async fn dispatch_correction(
        &self,
        workflow: &AgentApiWorkflow,
        review: &AgentApiReviewResult,
        idempotency_key: &str,
        cancellation: CancellationToken,
    ) -> Result<AgentApiRuntimeWaitResult, String>;

    fn get_agent_state(&self, terminal_id: &str) -> Option<PtyState>;

    async fn cancel(&self, workflow: &AgentApiWorkflow) -> Result<(), String>;
}

type AgentApiResult<T> = Result<T, AgentApiError>;
type AgentApiClock = Arc<dyn Fn() -> String + Send + Sync>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AgentApiError {
    NotFound,
    Conflict(String),
    InvalidInput,
    Failed(String),
}

impl Display for AgentApiError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("AgentApi workflow not found."),
            Self::Conflict(message) | Self::Failed(message) => formatter.write_str(message),
            Self::InvalidInput => formatter.write_str("Invalid workflow request."),
        }
    }
}

impl std::error::Error for AgentApiError {}

impl From<StorageError> for AgentApiError {
    fn from(error: StorageError) -> Self {
        let message = safe_message(error.to_string());
        if message.contains("idempotency") {
            Self::Conflict(message)
        } else {
            Self::Failed(message)
        }
    }
}

impl From<String> for AgentApiError {
    fn from(error: String) -> Self {
        Self::Failed(safe_message(error))
    }
}

#[derive(Default)]
struct SchedulerState {
    queue: VecDeque<String>,
    queued: HashSet<String>,
    active: HashMap<String, CancellationToken>,
    runs: HashMap<String, watch::Sender<bool>>,
    stopped: bool,
}

struct Inner {
    repository: Arc<Mutex<Repository>>,
    runtime: Arc<dyn AgentApiRuntime>,
    scheduler: Mutex<SchedulerState>,
    max_active: usize,
    now: AgentApiClock,
}

#[derive(Clone)]
pub struct AgentApiOrchestrator {
    inner: Arc<Inner>,
}

impl AgentApiOrchestrator {
    pub fn new(repository: Arc<Mutex<Repository>>, runtime: Arc<dyn AgentApiRuntime>) -> Self {
        Self::with_options(repository, runtime, AGENTAPI_MAX_ACTIVE, || {
            Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
        })
    }

    pub fn with_options(
        repository: Arc<Mutex<Repository>>,
        runtime: Arc<dyn AgentApiRuntime>,
        max_active: usize,
        now: impl Fn() -> String + Send + Sync + 'static,
    ) -> Self {
        Self {
            inner: Arc::new(Inner {
                repository,
                runtime,
                scheduler: Mutex::new(SchedulerState::default()),
                max_active,
                now: Arc::new(now),
            }),
        }
    }

    pub fn repository(&self) -> Arc<Mutex<Repository>> {
        Arc::clone(&self.inner.repository)
    }

    pub async fn recover(&self) -> AgentApiResult<()> {
        let workflows =
            self.with_repository(|repository| repository.list_recoverable_agent_api_workflows())?;
        for workflow in workflows {
            if matches!(
                workflow.state,
                AgentApiWorkflowState::DispatchingImplementation
                    | AgentApiWorkflowState::DispatchingReview
                    | AgentApiWorkflowState::WaitingReview
            ) {
                move_to_human(
                    &self.inner,
                    &workflow,
                    "restart_ambiguous_dispatch",
                    "Coterm restarted during an ambiguous dispatch/review step; no prompt was resent.",
                    None,
                )?;
                continue;
            }
            if matches!(
                workflow.state,
                AgentApiWorkflowState::Queued
                    | AgentApiWorkflowState::WaitingImplementation
                    | AgentApiWorkflowState::BuildingReviewPacket
                    | AgentApiWorkflowState::ChangesRequested
            ) {
                self.inner.enqueue(workflow.id.clone());
            }
        }
        self.inner.pump();
        Ok(())
    }

    pub async fn create(
        &self,
        mut input: AgentApiWorkflowCreate,
    ) -> AgentApiResult<AgentApiWorkflow> {
        if self.lock_scheduler()?.stopped {
            return Err(AgentApiError::Conflict(
                "AgentApi orchestrator is shutting down.".into(),
            ));
        }
        input.idempotency_key = trim_js(&input.idempotency_key).to_owned();
        if !valid_create(&input) {
            return Err(AgentApiError::InvalidInput);
        }
        let workflow =
            self.with_repository(|repository| repository.create_agent_api_workflow(input))?;
        if !is_terminal(workflow.state)
            && !matches!(
                workflow.state,
                AgentApiWorkflowState::NeedsHuman
                    | AgentApiWorkflowState::Blocked
                    | AgentApiWorkflowState::Failed
            )
        {
            self.inner.enqueue(workflow.id.clone());
            self.inner.pump();
        }
        self.require_workflow(&workflow.id)
    }

    pub fn get(&self, id: &str) -> AgentApiResult<(AgentApiWorkflow, Vec<AgentApiWorkflowStep>)> {
        let workflow = self.require_workflow(id)?;
        let steps = self.with_repository(|repository| repository.list_agent_api_steps(id))?;
        Ok((workflow, steps))
    }

    pub async fn resume(&self, id: &str) -> AgentApiResult<AgentApiWorkflow> {
        let workflow = self.require_workflow(id)?;
        if !matches!(
            workflow.state,
            AgentApiWorkflowState::NeedsHuman
                | AgentApiWorkflowState::Blocked
                | AgentApiWorkflowState::Failed
        ) || workflow.resume_state.is_none()
        {
            return Err(AgentApiError::Conflict(
                "Workflow is not paused at a resumable state.".into(),
            ));
        }
        if let Some(terminal_id) = &workflow.terminal_id
            && let Some(state) = self.inner.runtime.get_agent_state(terminal_id)
            && matches!(
                state,
                PtyState::WaitingInput
                    | PtyState::ApprovalRequired
                    | PtyState::Blocked
                    | PtyState::Error
            )
        {
            return Err(AgentApiError::Conflict(format!(
                "Agent attention remains unresolved ({}).",
                enum_text(state)
            )));
        }
        let workflow = transition(&self.inner, &workflow, |next| {
            next.state = next.resume_state.take().expect("checked resume state");
            next.last_outcome = Some(outcome("resumed", "Workflow resumed by a human."));
            next.completed_at = None;
        })?;
        self.inner.enqueue(id.to_owned());
        self.inner.pump();
        Ok(workflow)
    }

    pub async fn pause(&self, id: &str) -> AgentApiResult<AgentApiWorkflow> {
        if let Some(cancellation) = self.lock_scheduler()?.active.get(id).cloned() {
            cancellation.cancel();
        }
        let workflow = self.require_workflow(id)?;
        if is_terminal(workflow.state)
            || matches!(
                workflow.state,
                AgentApiWorkflowState::NeedsHuman
                    | AgentApiWorkflowState::Blocked
                    | AgentApiWorkflowState::Failed
            )
        {
            return Ok(workflow);
        }
        let resume_state = safe_resume_state(workflow.state);
        let paused = move_to_human(
            &self.inner,
            &workflow,
            "paused_by_human",
            "Workflow paused by a human. No terminal input was sent.",
            resume_state,
        )?;
        self.remove_queued(id)?;
        Ok(paused)
    }

    pub async fn cancel(&self, id: &str) -> AgentApiResult<AgentApiWorkflow> {
        if let Some(cancellation) = self.lock_scheduler()?.active.get(id).cloned() {
            cancellation.cancel();
        }
        let mut workflow = self.require_workflow(id)?;
        if workflow.state == AgentApiWorkflowState::Canceled {
            return Ok(workflow);
        }
        if workflow.state == AgentApiWorkflowState::ReadyForHumanReview {
            return Err(AgentApiError::Conflict(
                "A completed workflow cannot be canceled.".into(),
            ));
        }
        let completed_at = (self.inner.now)();
        workflow = transition(&self.inner, &workflow, |next| {
            next.state = AgentApiWorkflowState::Canceled;
            next.resume_state = None;
            next.last_outcome = Some(outcome("canceled", "Workflow canceled by a human."));
            next.completed_at = Some(completed_at);
        })?;
        self.remove_queued(id)?;
        self.inner
            .runtime
            .cancel(&workflow)
            .await
            .map_err(AgentApiError::from)?;
        Ok(workflow)
    }

    pub async fn wait_for_idle(&self, id: &str) -> AgentApiResult<AgentApiWorkflow> {
        loop {
            let mut completion = {
                let scheduler = self.lock_scheduler()?;
                scheduler.runs.get(id).map(watch::Sender::subscribe)
            };
            if let Some(completion) = &mut completion {
                let _ = completion.wait_for(|done| *done).await;
            }
            tokio::task::yield_now().await;
            let done = {
                let scheduler = self.lock_scheduler()?;
                !scheduler.runs.contains_key(id)
                    && !scheduler.active.contains_key(id)
                    && !scheduler.queued.contains(id)
            };
            if done {
                return self.require_workflow(id);
            }
        }
    }

    pub async fn shutdown(&self) {
        let (cancellations, completions) = {
            let Ok(mut scheduler) = self.inner.scheduler.lock() else {
                return;
            };
            if scheduler.stopped {
                return;
            }
            scheduler.stopped = true;
            scheduler.queue.clear();
            scheduler.queued.clear();
            (
                scheduler.active.values().cloned().collect::<Vec<_>>(),
                scheduler
                    .runs
                    .values()
                    .map(watch::Sender::subscribe)
                    .collect::<Vec<_>>(),
            )
        };
        for cancellation in cancellations {
            cancellation.cancel();
        }
        for mut completion in completions {
            let _ = completion.wait_for(|done| *done).await;
        }
    }

    fn require_workflow(&self, id: &str) -> AgentApiResult<AgentApiWorkflow> {
        self.with_repository(|repository| repository.get_agent_api_workflow(id))?
            .ok_or(AgentApiError::NotFound)
    }

    fn with_repository<T>(
        &self,
        operation: impl FnOnce(&mut Repository) -> coterm_storage::Result<T>,
    ) -> AgentApiResult<T> {
        let mut repository = self
            .inner
            .repository
            .lock()
            .map_err(|_| AgentApiError::Failed("Workflow repository is unavailable.".into()))?;
        operation(&mut repository).map_err(AgentApiError::from)
    }

    fn lock_scheduler(&self) -> AgentApiResult<std::sync::MutexGuard<'_, SchedulerState>> {
        self.inner
            .scheduler
            .lock()
            .map_err(|_| AgentApiError::Failed("Workflow scheduler is unavailable.".into()))
    }

    fn remove_queued(&self, id: &str) -> AgentApiResult<()> {
        let mut scheduler = self.lock_scheduler()?;
        scheduler.queued.remove(id);
        scheduler.queue.retain(|queued| queued != id);
        Ok(())
    }
}

impl Inner {
    fn enqueue(self: &Arc<Self>, id: String) {
        let Ok(mut scheduler) = self.scheduler.lock() else {
            return;
        };
        if scheduler.stopped || scheduler.queued.contains(&id) || scheduler.active.contains_key(&id)
        {
            return;
        }
        scheduler.queued.insert(id.clone());
        scheduler.queue.push_back(id);
    }

    fn pump(self: &Arc<Self>) {
        loop {
            let Some((id, cancellation, completion)) = (|| {
                let mut scheduler = self.scheduler.lock().ok()?;
                if scheduler.stopped
                    || scheduler.active.len() >= self.max_active
                    || scheduler.queue.is_empty()
                {
                    return None;
                }
                let id = scheduler.queue.pop_front()?;
                scheduler.queued.remove(&id);
                let cancellation = CancellationToken::new();
                scheduler.active.insert(id.clone(), cancellation.clone());
                let (completion, _) = watch::channel(false);
                scheduler.runs.insert(id.clone(), completion.clone());
                Some((id, cancellation, completion))
            })() else {
                return;
            };
            let this = Arc::clone(self);
            tokio::spawn(async move {
                let result = drive(this.clone(), id.clone(), cancellation.clone()).await;
                if let Err(failure) = result
                    && !cancellation.is_cancelled()
                {
                    handle_drive_failure(this.clone(), &id, failure);
                }
                if let Ok(mut scheduler) = this.scheduler.lock() {
                    scheduler.active.remove(&id);
                    scheduler.runs.remove(&id);
                }
                let _ = completion.send(true);
                this.pump();
            });
        }
    }
}

async fn drive(
    inner: Arc<Inner>,
    id: String,
    cancellation: CancellationToken,
) -> AgentApiResult<()> {
    for _ in 0..40 {
        if cancellation.is_cancelled() {
            return Ok(());
        }
        let workflow = require_workflow(&inner, &id)?;
        match workflow.state {
            AgentApiWorkflowState::Queued => {
                dispatch_initial(&inner, &workflow, cancellation.clone()).await?;
            }
            AgentApiWorkflowState::WaitingImplementation => {
                wait_for_implementation(
                    &inner,
                    &workflow,
                    cancellation.clone(),
                    workflow.review_loop > 0,
                )
                .await?;
            }
            AgentApiWorkflowState::BuildingReviewPacket => {
                build_and_review(&inner, &workflow, cancellation.clone()).await?;
            }
            AgentApiWorkflowState::ChangesRequested => {
                dispatch_correction(&inner, &workflow, cancellation.clone()).await?;
            }
            AgentApiWorkflowState::DispatchingImplementation
            | AgentApiWorkflowState::DispatchingReview
            | AgentApiWorkflowState::WaitingReview => {
                move_to_human(
                    &inner,
                    &workflow,
                    "ambiguous_dispatch",
                    "An ambiguous dispatch state was encountered; Coterm refused to resend automatically.",
                    None,
                )?;
                return Ok(());
            }
            _ => return Ok(()),
        }
    }
    Ok(())
}

async fn dispatch_initial(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
    cancellation: CancellationToken,
) -> AgentApiResult<()> {
    let key = format!("{}:implementation:1:dispatch", workflow.id);
    let mut step = begin_step(
        inner,
        workflow,
        AgentApiStepKind::ImplementationDispatch,
        1,
        &key,
        AgentApiStepStatus::Dispatching,
    )?;
    let mut current = transition(inner, workflow, |next| {
        next.state = AgentApiWorkflowState::DispatchingImplementation;
        if next.started_at.is_none() {
            next.started_at = Some((inner.now)());
        }
        next.last_outcome = Some(outcome(
            "dispatching_implementation",
            "Creating isolated worktree and implementer session.",
        ));
    })?;
    let result = inner
        .runtime
        .prepare_and_dispatch_implementation(&current, &key, cancellation.clone())
        .await;
    let context = match result {
        Ok(context) => context,
        Err(_) if cancellation.is_cancelled() => return Ok(()),
        Err(error) => {
            fail_step(inner, &step, error.clone())?;
            move_to_human(
                inner,
                &current,
                "implementation_dispatch_failed",
                &safe_message(error),
                None,
            )?;
            return Ok(());
        }
    };
    if let Err(error) = assert_implementation_context(&context) {
        fail_step(inner, &step, error.to_owned())?;
        move_to_human(
            inner,
            &current,
            "implementation_dispatch_failed",
            &safe_message(error),
            None,
        )?;
        return Ok(());
    }
    step = finish_step(
        inner,
        &step,
        AgentApiStepStatus::Completed,
        outcome(
            "implementation_dispatched",
            "Implementer dispatched in an isolated worktree.",
        ),
        StepIds {
            terminal_id: Some(context.terminal_id.clone()),
            session_id: Some(context.session_id.clone()),
            handoff_id: None,
        },
    )?;
    current = transition(inner, &current, |next| {
        next.state = AgentApiWorkflowState::WaitingImplementation;
        next.worktree_id = Some(context.worktree_id.clone());
        next.worktree_path = Some(context.worktree_path.clone());
        next.terminal_id = Some(context.terminal_id.clone());
        next.session_id = Some(context.session_id.clone());
        next.last_outcome = Some(outcome(
            "waiting_implementation",
            "Waiting for implementer completion.",
        ));
    })?;
    let _ = step;
    let _ = current;
    Ok(())
}

async fn wait_for_implementation(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
    cancellation: CancellationToken,
    correction: bool,
) -> AgentApiResult<()> {
    if workflow.terminal_id.is_none()
        || workflow.session_id.is_none()
        || workflow.worktree_id.is_none()
    {
        move_to_human(
            inner,
            workflow,
            "missing_implementation_context",
            "Workflow is missing its stable implementation context.",
            None,
        )?;
        return Ok(());
    }
    let attempt = if correction {
        (workflow.review_loop + 1).max(1)
    } else {
        1
    };
    let kind = if correction {
        AgentApiStepKind::CorrectionDoneWait
    } else {
        AgentApiStepKind::ImplementationWait
    };
    let key = format!("{}:{}:{attempt}", workflow.id, enum_text(kind));
    let step = begin_step(
        inner,
        workflow,
        kind,
        attempt,
        &key,
        AgentApiStepStatus::Waiting,
    )?;
    let result = inner
        .runtime
        .wait_for_implementation(workflow, cancellation.clone())
        .await
        .map_err(AgentApiError::from)?;
    if cancellation.is_cancelled() {
        return Ok(());
    }
    if result.outcome == AgentApiWaitOutcome::Matched && result.state == Some(PtyState::Done) {
        finish_step(
            inner,
            &step,
            AgentApiStepStatus::Completed,
            outcome("implementation_done", "Implementer reached done."),
            StepIds::default(),
        )?;
        let current = require_workflow(inner, &workflow.id)?;
        transition(inner, &current, |next| {
            next.state = AgentApiWorkflowState::BuildingReviewPacket;
            next.last_outcome = Some(outcome(
                "implementation_done",
                "Building a redacted review packet.",
            ));
        })?;
        return Ok(());
    }
    let reason = result.reason.unwrap_or_else(|| {
        format!(
            "Implementation wait ended: {}{}.",
            result.outcome.as_str(),
            result
                .state
                .map(|state| format!(" ({})", state_text(state)))
                .unwrap_or_default()
        )
    });
    finish_step(
        inner,
        &step,
        AgentApiStepStatus::NeedsHuman,
        AgentApiWorkflowOutcome {
            code: format!("implementation_{}", result.outcome.as_str()),
            reason: reason.clone(),
            review: None,
        },
        StepIds::default(),
    )?;
    let current = require_workflow(inner, &workflow.id)?;
    if result.state == Some(PtyState::Blocked) {
        transition(inner, &current, |next| {
            next.state = AgentApiWorkflowState::Blocked;
            next.resume_state = Some(AgentApiWorkflowState::WaitingImplementation);
            next.last_outcome = Some(outcome("agent_blocked", &reason));
        })?;
    } else if result.outcome == AgentApiWaitOutcome::Shutdown {
        transition(inner, &current, |next| {
            next.state = AgentApiWorkflowState::Failed;
            next.resume_state = Some(AgentApiWorkflowState::WaitingImplementation);
            next.last_outcome = Some(outcome("wait_shutdown", &reason));
        })?;
    } else {
        move_to_human(
            inner,
            &current,
            &format!("implementation_{}", result.outcome.as_str()),
            &reason,
            Some(AgentApiWorkflowState::WaitingImplementation),
        )?;
    }
    Ok(())
}

async fn build_and_review(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
    cancellation: CancellationToken,
) -> AgentApiResult<()> {
    let attempt = workflow.review_loop + 1;
    if attempt > AGENTAPI_MAX_REVIEW_LOOPS {
        move_to_human(
            inner,
            workflow,
            "review_loop_limit",
            "Review requested more than 3 correction loops.",
            None,
        )?;
        return Ok(());
    }
    let handoff_key = format!("{}:review:{attempt}:handoff", workflow.id);
    let mut handoff_step = begin_step(
        inner,
        workflow,
        AgentApiStepKind::Handoff,
        attempt,
        &handoff_key,
        AgentApiStepStatus::Dispatching,
    )?;
    let handoff = match inner
        .runtime
        .build_review_handoff(workflow, &handoff_key, cancellation.clone())
        .await
    {
        Ok(handoff) if !handoff.handoff_id.is_empty() => handoff,
        Ok(_) => {
            let message = "Terminal handoff ledger did not return a stable ID.".to_owned();
            fail_step(inner, &handoff_step, message.clone())?;
            move_to_human(
                inner,
                workflow,
                "handoff_failed",
                &safe_message(message),
                Some(AgentApiWorkflowState::BuildingReviewPacket),
            )?;
            return Ok(());
        }
        Err(_) if cancellation.is_cancelled() => return Ok(()),
        Err(error) => {
            fail_step(inner, &handoff_step, error.clone())?;
            move_to_human(
                inner,
                workflow,
                "handoff_failed",
                &safe_message(error),
                Some(AgentApiWorkflowState::BuildingReviewPacket),
            )?;
            return Ok(());
        }
    };
    handoff_step = finish_step(
        inner,
        &handoff_step,
        AgentApiStepStatus::Completed,
        outcome(
            "handoff_built",
            "Redacted terminal handoff packet is ready.",
        ),
        StepIds {
            handoff_id: Some(handoff.handoff_id.clone()),
            ..StepIds::default()
        },
    )?;
    let mut current = transition(inner, &require_workflow(inner, &workflow.id)?, |next| {
        next.state = AgentApiWorkflowState::DispatchingReview;
        next.handoff_id = Some(handoff.handoff_id.clone());
        next.last_outcome = Some(outcome(
            "dispatching_review",
            "Dispatching forced read-only codex-local-main review.",
        ));
    })?;
    let review_key = format!("{}:review:{attempt}:dispatch", workflow.id);
    let mut review_step = begin_step(
        inner,
        &current,
        AgentApiStepKind::ReviewDispatch,
        attempt,
        &review_key,
        AgentApiStepStatus::Dispatching,
    )?;
    current = transition(inner, &current, |next| {
        next.state = AgentApiWorkflowState::WaitingReview;
        next.last_outcome = Some(outcome(
            "waiting_review",
            "Waiting for strict reviewer JSON.",
        ));
    })?;
    let review_run = inner
        .runtime
        .run_read_only_review(&current, &handoff, &review_key, cancellation.clone())
        .await;
    let review = match review_run {
        Ok(_) if cancellation.is_cancelled() => return Ok(()),
        Ok(review_run) if review_run.session_id.is_empty() => {
            Err("Reviewer did not return a stable session ID.".to_owned())
        }
        Ok(review_run) => match parse_strict_review_result(&review_run.raw) {
            Ok(review) => Ok((review_run, review)),
            Err(error) => Err(error.to_string()),
        },
        Err(_) if cancellation.is_cancelled() => return Ok(()),
        Err(error) => Err(error),
    };
    let (review_run, review) = match review {
        Ok((run, review)) => (run, review),
        Err(message) => {
            fail_step(inner, &review_step, message.clone())?;
            let current = require_workflow(inner, &workflow.id)?;
            move_to_human(
                inner,
                &current,
                "review_failed_or_invalid",
                &safe_message(message),
                Some(AgentApiWorkflowState::BuildingReviewPacket),
            )?;
            return Ok(());
        }
    };
    review_step = finish_step(
        inner,
        &review_step,
        AgentApiStepStatus::Completed,
        AgentApiWorkflowOutcome {
            code: "review_completed".into(),
            reason: "Reviewer returned a schema-valid verdict.".into(),
            review: Some(review.clone()),
        },
        StepIds {
            session_id: Some(review_run.session_id),
            ..StepIds::default()
        },
    )?;
    let needs_changes = review.verdict == AgentApiReviewVerdict::ChangesRequested
        || review.findings.iter().any(|finding| {
            matches!(
                finding.severity,
                AgentApiReviewSeverity::Critical | AgentApiReviewSeverity::Major
            )
        });
    let current = require_workflow(inner, &workflow.id)?;
    if review.verdict == AgentApiReviewVerdict::Blocked {
        transition(inner, &current, |next| {
            next.state = AgentApiWorkflowState::NeedsHuman;
            next.resume_state = Some(AgentApiWorkflowState::BuildingReviewPacket);
            next.review_loop = attempt;
            next.last_outcome = Some(AgentApiWorkflowOutcome {
                code: "review_blocked".into(),
                reason: review.summary.clone(),
                review: Some(review.clone()),
            });
        })?;
    } else if needs_changes && attempt >= AGENTAPI_MAX_REVIEW_LOOPS {
        transition(inner, &current, |next| {
            next.state = AgentApiWorkflowState::NeedsHuman;
            next.resume_state = None;
            next.review_loop = attempt;
            next.last_outcome = Some(AgentApiWorkflowOutcome {
                code: "review_loop_limit".into(),
                reason: "Three review loops completed without approval.".into(),
                review: Some(review.clone()),
            });
        })?;
    } else if needs_changes {
        transition(inner, &current, |next| {
            next.state = AgentApiWorkflowState::ChangesRequested;
            next.review_loop = attempt;
            next.last_outcome = Some(AgentApiWorkflowOutcome {
                code: "changes_requested".into(),
                reason: review.summary.clone(),
                review: Some(review.clone()),
            });
        })?;
    } else {
        let completed_at = (inner.now)();
        transition(inner, &current, |next| {
            next.state = AgentApiWorkflowState::ReadyForHumanReview;
            next.resume_state = None;
            next.review_loop = attempt;
            next.last_outcome = Some(AgentApiWorkflowOutcome {
                code: "approved".into(),
                reason: review.summary.clone(),
                review: Some(review.clone()),
            });
            next.completed_at = Some(completed_at);
        })?;
    }
    let _ = handoff_step;
    let _ = review_step;
    Ok(())
}

async fn dispatch_correction(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
    cancellation: CancellationToken,
) -> AgentApiResult<()> {
    let Some(review) = workflow
        .last_outcome
        .as_ref()
        .and_then(|outcome| outcome.review.clone())
    else {
        return missing_correction_context(inner, workflow);
    };
    if workflow.terminal_id.is_none()
        || workflow.session_id.is_none()
        || workflow.worktree_id.is_none()
    {
        return missing_correction_context(inner, workflow);
    }
    let attempt = workflow.review_loop;
    let key = format!("{}:correction:{attempt}:dispatch", workflow.id);
    let mut step = begin_step(
        inner,
        workflow,
        AgentApiStepKind::CorrectionDispatch,
        attempt,
        &key,
        AgentApiStepStatus::Dispatching,
    )?;
    let running_key = format!("{}:correction:{attempt}:running", workflow.id);
    let mut current = transition(inner, workflow, |next| {
        next.state = AgentApiWorkflowState::DispatchingImplementation;
        next.last_outcome = Some(AgentApiWorkflowOutcome {
            code: "dispatching_correction".into(),
            reason: "Sending structured reviewer findings to the original implementer.".into(),
            review: Some(review.clone()),
        });
    })?;
    let mut running_step = Some(begin_step(
        inner,
        &current,
        AgentApiStepKind::CorrectionRunningWait,
        attempt,
        &running_key,
        AgentApiStepStatus::Waiting,
    )?);
    let running = inner
        .runtime
        .dispatch_correction(&current, &review, &key, cancellation.clone())
        .await;
    let running = match running {
        Ok(running) => running,
        Err(_) if cancellation.is_cancelled() => return Ok(()),
        Err(error) => {
            fail_step(inner, &step, error.clone())?;
            if let Some(running) = &running_step {
                fail_step(inner, running, error.clone())?;
            }
            move_to_human(
                inner,
                &current,
                "correction_dispatch_failed",
                &safe_message(error),
                Some(AgentApiWorkflowState::ChangesRequested),
            )?;
            return Ok(());
        }
    };
    step = finish_step(
        inner,
        &step,
        AgentApiStepStatus::Completed,
        AgentApiWorkflowOutcome {
            code: "correction_dispatched".into(),
            reason: "Correction sent to the original stable Claude session.".into(),
            review: Some(review),
        },
        StepIds::default(),
    )?;
    if cancellation.is_cancelled() {
        return Ok(());
    }
    let running_step_value = running_step.take().expect("running step");
    if running.outcome != AgentApiWaitOutcome::Matched || running.state != Some(PtyState::Running) {
        let reason = running.reason.unwrap_or_else(|| {
            format!(
                "Correction did not leave the previous done state ({}).",
                running.outcome.as_str()
            )
        });
        finish_step(
            inner,
            &running_step_value,
            AgentApiStepStatus::NeedsHuman,
            outcome("correction_not_running", &reason),
            StepIds::default(),
        )?;
        let current = require_workflow(inner, &workflow.id)?;
        move_to_human(
            inner,
            &current,
            "correction_not_running",
            &reason,
            Some(AgentApiWorkflowState::ChangesRequested),
        )?;
        return Ok(());
    }
    finish_step(
        inner,
        &running_step_value,
        AgentApiStepStatus::Completed,
        outcome(
            "correction_running",
            "Observed running after correction dispatch; stale done cannot satisfy the next wait.",
        ),
        StepIds::default(),
    )?;
    current = transition(inner, &require_workflow(inner, &workflow.id)?, |next| {
        next.state = AgentApiWorkflowState::WaitingImplementation;
        next.last_outcome = Some(outcome(
            "waiting_correction",
            "Waiting for correction completion after observing running.",
        ));
    })?;
    let _ = step;
    let _ = current;
    Ok(())
}

fn missing_correction_context(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
) -> AgentApiResult<()> {
    move_to_human(
        inner,
        workflow,
        "missing_correction_context",
        "Correction dispatch is missing review/session/worktree context.",
        None,
    )?;
    Ok(())
}

fn begin_step(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
    kind: AgentApiStepKind,
    attempt: i64,
    idempotency_key: &str,
    status: AgentApiStepStatus,
) -> AgentApiResult<AgentApiWorkflowStep> {
    let mut repository = lock_repository(inner)?;
    repository
        .create_agent_api_step(CreateAgentApiStepInput {
            workflow_id: workflow.id.clone(),
            kind,
            attempt,
            idempotency_key: idempotency_key.to_owned(),
            status,
            terminal_id: workflow.terminal_id.clone(),
            session_id: workflow.session_id.clone(),
        })
        .map_err(AgentApiError::from)
}

#[derive(Default)]
struct StepIds {
    terminal_id: Option<String>,
    session_id: Option<String>,
    handoff_id: Option<String>,
}

fn finish_step(
    inner: &Arc<Inner>,
    step: &AgentApiWorkflowStep,
    status: AgentApiStepStatus,
    outcome: AgentApiWorkflowOutcome,
    ids: StepIds,
) -> AgentApiResult<AgentApiWorkflowStep> {
    if step.status == AgentApiStepStatus::Completed && status == AgentApiStepStatus::Completed {
        return Ok(step.clone());
    }
    let mut next = step.clone();
    next.status = status;
    next.outcome = Some(outcome);
    next.completed_at = Some((inner.now)());
    if ids.terminal_id.is_some() {
        next.terminal_id = ids.terminal_id;
    }
    if ids.session_id.is_some() {
        next.session_id = ids.session_id;
    }
    if ids.handoff_id.is_some() {
        next.handoff_id = ids.handoff_id;
    }
    let mut repository = lock_repository(inner)?;
    repository
        .save_agent_api_step(next, step.revision)
        .map_err(AgentApiError::from)
}

fn fail_step(
    inner: &Arc<Inner>,
    step: &AgentApiWorkflowStep,
    error: String,
) -> AgentApiResult<AgentApiWorkflowStep> {
    finish_step(
        inner,
        step,
        AgentApiStepStatus::Failed,
        outcome("step_failed", &safe_message(error)),
        StepIds::default(),
    )
}

fn transition(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
    patch: impl FnOnce(&mut AgentApiWorkflow),
) -> AgentApiResult<AgentApiWorkflow> {
    let mut next = workflow.clone();
    patch(&mut next);
    let mut repository = lock_repository(inner)?;
    repository
        .save_agent_api_workflow(next, workflow.revision)
        .map_err(AgentApiError::from)
}

fn move_to_human(
    inner: &Arc<Inner>,
    workflow: &AgentApiWorkflow,
    code: &str,
    reason: &str,
    resume_state: Option<AgentApiWorkflowState>,
) -> AgentApiResult<AgentApiWorkflow> {
    transition(inner, workflow, |next| {
        next.state = AgentApiWorkflowState::NeedsHuman;
        next.resume_state = resume_state;
        next.last_outcome = Some(outcome(code, reason));
    })
}

fn handle_drive_failure(inner: Arc<Inner>, id: &str, failure: AgentApiError) {
    let workflow = inner
        .repository
        .lock()
        .ok()
        .and_then(|repository| repository.get_agent_api_workflow(id).ok().flatten());
    let Some(workflow) = workflow else {
        return;
    };
    if is_terminal(workflow.state) || workflow.state == AgentApiWorkflowState::NeedsHuman {
        return;
    }
    let message = failure.to_string();
    error!(
        workflow_id = id,
        state = enum_text(workflow.state),
        error = message,
        "AgentApi workflow stopped safely"
    );
    let _ = move_to_human(
        &inner,
        &workflow,
        "orchestrator_error",
        &message,
        safe_resume_state(workflow.state),
    );
}

fn require_workflow(inner: &Arc<Inner>, id: &str) -> AgentApiResult<AgentApiWorkflow> {
    let repository = lock_repository(inner)?;
    repository
        .get_agent_api_workflow(id)
        .map_err(AgentApiError::from)?
        .ok_or(AgentApiError::NotFound)
}

fn lock_repository(inner: &Arc<Inner>) -> AgentApiResult<std::sync::MutexGuard<'_, Repository>> {
    inner
        .repository
        .lock()
        .map_err(|_| AgentApiError::Failed("Workflow repository is unavailable.".into()))
}

fn outcome(code: &str, reason: &str) -> AgentApiWorkflowOutcome {
    AgentApiWorkflowOutcome {
        code: code.to_owned(),
        reason: reason.to_owned(),
        review: None,
    }
}

pub fn parse_strict_review_result(raw: &str) -> AgentApiResult<AgentApiReviewResult> {
    let review: AgentApiReviewResult =
        serde_json::from_str(raw).map_err(|error| AgentApiError::Failed(error.to_string()))?;
    let valid = review.summary.chars().count() <= 2_000
        && review.findings.len() <= 100
        && review.verification.len() <= 50
        && review
            .verification
            .iter()
            .all(|text| text.chars().count() <= 1_000)
        && review.findings.iter().all(|finding| {
            finding
                .file
                .as_ref()
                .is_none_or(|text| text.chars().count() <= 500)
                && finding.line.is_none_or(|line| line > 0)
                && finding.message.chars().count() <= 2_000
                && finding
                    .suggested_fix
                    .as_ref()
                    .is_none_or(|text| text.chars().count() <= 2_000)
        });
    if valid {
        Ok(review)
    } else {
        Err(AgentApiError::Failed(
            "Reviewer JSON exceeds its strict schema.".into(),
        ))
    }
}

fn assert_implementation_context(context: &AgentApiImplementationContext) -> Result<(), String> {
    if context.worktree_id.is_empty()
        || context.worktree_path.is_empty()
        || context.terminal_id.is_empty()
        || context.session_id.is_empty()
    {
        return Err(
            "Implementer runtime failed to return stable worktree/terminal/session IDs.".into(),
        );
    }
    let session = Uuid::parse_str(&context.session_id).ok().filter(|session| {
        (1..=5).contains(&session.get_version_num()) && session.get_variant() == Variant::RFC4122
    });
    if session.is_none() {
        return Err("Implementer session ID is missing or is not a stable UUID.".into());
    }
    Ok(())
}

fn safe_resume_state(state: AgentApiWorkflowState) -> Option<AgentApiWorkflowState> {
    match state {
        AgentApiWorkflowState::WaitingImplementation
        | AgentApiWorkflowState::BuildingReviewPacket
        | AgentApiWorkflowState::ChangesRequested => Some(state),
        _ => None,
    }
}

fn is_terminal(state: AgentApiWorkflowState) -> bool {
    matches!(
        state,
        AgentApiWorkflowState::ReadyForHumanReview | AgentApiWorkflowState::Canceled
    )
}

fn enum_text<T: serde::Serialize>(value: T) -> String {
    serde_json::to_value(value)
        .ok()
        .and_then(|value| value.as_str().map(str::to_owned))
        .unwrap_or_default()
}

fn state_text(state: PtyState) -> String {
    enum_text(state)
}

fn valid_create(input: &AgentApiWorkflowCreate) -> bool {
    let bounded = |value: &Option<String>| {
        value
            .as_ref()
            .is_none_or(|value| (1..=200).contains(&value.encode_utf16().count()))
    };
    input.project_id.len() == 36
        && Uuid::parse_str(&input.project_id).is_ok()
        && !trim_js(&input.task).is_empty()
        && input.task.chars().count() <= 200_000
        && (1..=200).contains(&input.idempotency_key.encode_utf16().count())
        && bounded(&input.branch)
        && bounded(&input.base_ref)
        && input.implementer == "claude-local-main"
        && input.reviewer == "codex-local-main"
}

fn trim_js(value: &str) -> &str {
    value.trim_matches(|character: char| {
        (character.is_whitespace() && character != '\u{0085}') || character == '\u{feff}'
    })
}

fn safe_message(error: impl Display) -> String {
    truncate_utf16(&safe_error_message(error), 2_000)
}

fn truncate_utf16(value: &str, maximum: usize) -> String {
    let mut units = 0;
    let mut result = String::new();
    for character in value.chars() {
        let width = character.len_utf16();
        if units + width > maximum {
            break;
        }
        units += width;
        result.push(character);
    }
    result
}
