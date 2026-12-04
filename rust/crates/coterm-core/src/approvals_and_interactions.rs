//! Main-owned approval and structured user-input routing.
//!
//! Provider adapters wait on opaque request IDs. Every renderer and web client
//! resolves those same IDs through this broker; timed-out and duplicate
//! resolutions are safe and every pending signal has exactly one resolved peer.

use std::{
    collections::BTreeMap,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use coterm_contracts::dto::{NormalizedEvent, PtyState, PtyStateSource};
use serde::Deserialize;
use serde_json::{Map, Value};
use tokio::{sync::oneshot, task::JoinHandle};

use crate::{
    ProviderApprovalDecision, ProviderApprovalFuture, ProviderInputFuture,
    ProviderInteractionBroker, ProviderUserInputAnswers,
};

pub const DEFAULT_INTERACTION_TIMEOUT_MS: u64 = 300_000;

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalInteractionContext {
    pub terminal_id: String,
    pub project_id: String,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserInteractionContext {
    pub kind: BrowserInteractionKind,
    pub origin: String,
    pub session_id: String,
    pub page_id: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum BrowserInteractionKind {
    #[serde(rename = "browser")]
    Browser,
}

#[derive(Clone, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
pub enum ApprovalContext {
    Terminal(TerminalInteractionContext),
    Browser(BrowserInteractionContext),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalSignalKind {
    Approval,
    Input,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalSignalState {
    Pending,
    Resolved,
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ApprovalSignal {
    pub kind: ApprovalSignalKind,
    pub state: ApprovalSignalState,
    pub request_id: String,
    pub context: Option<ApprovalContext>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Map<String, Value>>,
}

type SignalListener = Arc<dyn Fn(ApprovalSignal) + Send + Sync>;

struct PendingApproval {
    order: u64,
    resolve: oneshot::Sender<ProviderApprovalDecision>,
    timer: Option<JoinHandle<()>>,
    context: Option<ApprovalContext>,
    payload: Option<Map<String, Value>>,
}

struct PendingInput {
    order: u64,
    resolve: oneshot::Sender<Option<ProviderUserInputAnswers>>,
    timer: Option<JoinHandle<()>>,
    context: Option<ApprovalContext>,
    payload: Option<Map<String, Value>>,
}

#[derive(Default)]
struct BrokerState {
    approvals: BTreeMap<String, PendingApproval>,
    inputs: BTreeMap<String, PendingInput>,
}

struct ApprovalBrokerInner {
    state: Mutex<BrokerState>,
    listeners: Mutex<BTreeMap<u64, SignalListener>>,
    next_listener: AtomicU64,
    next_request: AtomicU64,
}

/// One shared, memory-only interaction authority for providers, desktop IPC,
/// web RPC, and optional browser approval requesters.
#[derive(Clone)]
pub struct ApprovalBroker {
    inner: Arc<ApprovalBrokerInner>,
}

pub struct ApprovalRequest {
    pub request_id: String,
    pub decision: ProviderApprovalFuture,
}

pub struct UserInputRequest {
    pub request_id: String,
    pub answers: ProviderInputFuture,
}

impl Default for ApprovalBroker {
    fn default() -> Self {
        Self::new()
    }
}

impl ApprovalBroker {
    pub fn new() -> Self {
        Self {
            inner: Arc::new(ApprovalBrokerInner {
                state: Mutex::new(BrokerState::default()),
                listeners: Mutex::new(BTreeMap::new()),
                next_listener: AtomicU64::new(0),
                next_request: AtomicU64::new(0),
            }),
        }
    }

    /// Subscribe to pending/resolved signals. Listener failures are isolated,
    /// matching Node's try/catch boundary in the original broker.
    pub fn on_signal(
        &self,
        listener: impl Fn(ApprovalSignal) + Send + Sync + 'static,
    ) -> impl FnOnce() + Send + 'static {
        let id = self.inner.next_listener.fetch_add(1, Ordering::Relaxed);
        lock(&self.inner.listeners).insert(id, Arc::new(listener));
        let inner = Arc::downgrade(&self.inner);
        move || {
            if let Some(inner) = inner.upgrade() {
                lock(&inner.listeners).remove(&id);
            }
        }
    }

    pub fn request(&self) -> ApprovalRequest {
        self.request_with(DEFAULT_INTERACTION_TIMEOUT_MS, None, None)
    }

    pub fn request_with(
        &self,
        timeout_ms: u64,
        context: Option<ApprovalContext>,
        payload: Option<Map<String, Value>>,
    ) -> ApprovalRequest {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        lock(&self.inner.state).approvals.insert(
            request_id.clone(),
            PendingApproval {
                order: self.inner.next_request.fetch_add(1, Ordering::Relaxed),
                resolve: sender,
                timer: None,
                context: context.clone(),
                payload: payload.clone(),
            },
        );
        self.emit(
            ApprovalSignalKind::Approval,
            ApprovalSignalState::Pending,
            &request_id,
            context,
            payload,
        );
        // Install the timer only after the pending signal, so even a zero
        // timeout can never emit resolved before pending.
        let timer = spawn_approval_timeout(Arc::downgrade(&self.inner), &request_id, timeout_ms);
        let mut state = lock(&self.inner.state);
        if let Some(pending) = state.approvals.get_mut(&request_id) {
            pending.timer = Some(timer);
        } else {
            timer.abort();
        }
        drop(state);
        ApprovalRequest {
            request_id,
            decision: Box::pin(async move {
                receiver.await.unwrap_or(ProviderApprovalDecision::Cancel)
            }),
        }
    }

    pub fn request_input(&self) -> UserInputRequest {
        self.request_input_with(DEFAULT_INTERACTION_TIMEOUT_MS, None, None)
    }

    pub fn request_input_with(
        &self,
        timeout_ms: u64,
        context: Option<ApprovalContext>,
        payload: Option<Map<String, Value>>,
    ) -> UserInputRequest {
        let request_id = uuid::Uuid::new_v4().to_string();
        let (sender, receiver) = oneshot::channel();
        lock(&self.inner.state).inputs.insert(
            request_id.clone(),
            PendingInput {
                order: self.inner.next_request.fetch_add(1, Ordering::Relaxed),
                resolve: sender,
                timer: None,
                context: context.clone(),
                payload: payload.clone(),
            },
        );
        self.emit(
            ApprovalSignalKind::Input,
            ApprovalSignalState::Pending,
            &request_id,
            context,
            payload,
        );
        let timer = spawn_input_timeout(Arc::downgrade(&self.inner), &request_id, timeout_ms);
        let mut state = lock(&self.inner.state);
        if let Some(pending) = state.inputs.get_mut(&request_id) {
            pending.timer = Some(timer);
        } else {
            timer.abort();
        }
        drop(state);
        UserInputRequest {
            request_id,
            answers: Box::pin(async move { receiver.await.unwrap_or(None) }),
        }
    }

    /// Unknown, timed-out and already-resolved IDs are deliberate no-ops.
    pub fn resolve(&self, request_id: &str, decision: ProviderApprovalDecision) {
        resolve_approval_inner(&self.inner, request_id, decision);
    }

    pub fn resolve_input(&self, request_id: &str, answers: Option<ProviderUserInputAnswers>) {
        resolve_input_inner(&self.inner, request_id, answers);
    }

    pub fn cancel_all(&self) {
        let (approvals, inputs) = {
            let mut state = lock(&self.inner.state);
            (
                std::mem::take(&mut state.approvals),
                std::mem::take(&mut state.inputs),
            )
        };
        for (request_id, pending) in sorted_pending(approvals) {
            finish_approval(
                &self.inner,
                request_id,
                pending,
                ProviderApprovalDecision::Cancel,
            );
        }
        for (request_id, pending) in sorted_pending(inputs) {
            finish_input(&self.inner, request_id, pending, None);
        }
    }

    /// Desktop and web RPC both use these command parsers, preserving their
    /// distinct Zod strictness and JavaScript UTF-16 length limits.
    pub fn resolve_approval_command(&self, input: Value) -> Result<(), InteractionInputError> {
        let parsed: ApprovalResolveInput = parse(input)?;
        if parsed.request_id.is_empty() {
            return Err(InteractionInputError::invalid(
                "requestId must not be empty",
            ));
        }
        self.resolve(&parsed.request_id, parsed.decision);
        Ok(())
    }

    pub fn resolve_user_input_command(&self, input: Value) -> Result<(), InteractionInputError> {
        if !input
            .as_object()
            .is_some_and(|object| object.contains_key("answers"))
        {
            return Err(InteractionInputError::invalid("answers is required"));
        }
        let parsed: UserInputResolveInput = parse(input)?;
        if parsed.request_id.is_empty() {
            return Err(InteractionInputError::invalid(
                "requestId must not be empty",
            ));
        }
        if let Some(answers) = &parsed.answers {
            for (question, values) in answers {
                let question_len = question.encode_utf16().count();
                if !(1..=200).contains(&question_len) {
                    return Err(InteractionInputError::invalid(
                        "Question keys must contain 1–200 UTF-16 units",
                    ));
                }
                if values.is_empty() || values.len() > 20 {
                    return Err(InteractionInputError::invalid(
                        "Each answer must contain 1–20 values",
                    ));
                }
                if values
                    .iter()
                    .any(|value| !(1..=20_000).contains(&value.encode_utf16().count()))
                {
                    return Err(InteractionInputError::invalid(
                        "Answer values must contain 1–20,000 UTF-16 units",
                    ));
                }
            }
        }
        self.resolve_input(&parsed.request_id, parsed.answers);
        Ok(())
    }

    #[cfg(test)]
    fn pending_counts(&self) -> (usize, usize) {
        let state = lock(&self.inner.state);
        (state.approvals.len(), state.inputs.len())
    }

    fn emit(
        &self,
        kind: ApprovalSignalKind,
        state: ApprovalSignalState,
        request_id: &str,
        context: Option<ApprovalContext>,
        payload: Option<Map<String, Value>>,
    ) {
        emit_inner(&self.inner, kind, state, request_id, context, payload);
    }
}

impl ProviderInteractionBroker for ApprovalBroker {
    fn request_approval(&self) -> (String, ProviderApprovalFuture) {
        let request = self.request();
        (request.request_id, request.decision)
    }

    fn request_input(&self) -> (String, ProviderInputFuture) {
        let request = ApprovalBroker::request_input(self);
        (request.request_id, request.answers)
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TerminalStateUpdate<'a> {
    pub terminal_id: &'a str,
    pub state: PtyState,
    pub source: PtyStateSource,
}

/// Only explicit terminal context may affect a PTY. Browser signals belong to
/// P8.2's separate approval surface and absent context is never guessed.
pub fn broker_terminal_state(signal: &ApprovalSignal) -> Option<TerminalStateUpdate<'_>> {
    let ApprovalContext::Terminal(context) = signal.context.as_ref()? else {
        return None;
    };
    let state = match (signal.kind, signal.state) {
        (ApprovalSignalKind::Approval, ApprovalSignalState::Pending) => PtyState::ApprovalRequired,
        (ApprovalSignalKind::Input, ApprovalSignalState::Pending) => PtyState::WaitingInput,
        (_, ApprovalSignalState::Resolved) => PtyState::Running,
    };
    Some(TerminalStateUpdate {
        terminal_id: &context.terminal_id,
        state,
        source: PtyStateSource::Broker,
    })
}

/// Project provider ledger events only when the adapter explicitly identifies
/// the terminal. NormalizedEvent's wire discriminator is `type`, not `kind`.
pub fn provider_terminal_state(event: &NormalizedEvent) -> Option<TerminalStateUpdate<'_>> {
    let terminal_id = event.payload.get("terminalId")?.as_str()?;
    let state = match event.event_type {
        crate::EventType::ApprovalRequested => PtyState::ApprovalRequired,
        crate::EventType::UserInputRequested => PtyState::WaitingInput,
        crate::EventType::ApprovalResolved | crate::EventType::UserInputResolved => {
            PtyState::Running
        }
        _ => return None,
    };
    Some(TerminalStateUpdate {
        terminal_id,
        state,
        source: PtyStateSource::Provider,
    })
}

#[derive(Debug, Eq, PartialEq)]
pub struct InteractionInputError {
    message: String,
}

impl InteractionInputError {
    fn invalid(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for InteractionInputError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for InteractionInputError {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ApprovalResolveInput {
    request_id: String,
    decision: ProviderApprovalDecision,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct UserInputResolveInput {
    request_id: String,
    answers: Option<ProviderUserInputAnswers>,
}

fn parse<T: for<'de> Deserialize<'de>>(input: Value) -> Result<T, InteractionInputError> {
    serde_json::from_value(input).map_err(|error| InteractionInputError::invalid(error.to_string()))
}

fn spawn_approval_timeout(
    inner: std::sync::Weak<ApprovalBrokerInner>,
    request_id: &str,
    timeout_ms: u64,
) -> JoinHandle<()> {
    let request_id = request_id.to_owned();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        if let Some(inner) = inner.upgrade() {
            resolve_approval_inner(&inner, &request_id, ProviderApprovalDecision::Cancel);
        }
    })
}

fn spawn_input_timeout(
    inner: std::sync::Weak<ApprovalBrokerInner>,
    request_id: &str,
    timeout_ms: u64,
) -> JoinHandle<()> {
    let request_id = request_id.to_owned();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(timeout_ms)).await;
        if let Some(inner) = inner.upgrade() {
            resolve_input_inner(&inner, &request_id, None);
        }
    })
}

trait PendingOrder {
    fn order(&self) -> u64;
}

impl PendingOrder for PendingApproval {
    fn order(&self) -> u64 {
        self.order
    }
}

impl PendingOrder for PendingInput {
    fn order(&self) -> u64 {
        self.order
    }
}

fn sorted_pending<T: PendingOrder>(pending: BTreeMap<String, T>) -> Vec<(String, T)> {
    let mut pending = pending.into_iter().collect::<Vec<_>>();
    pending.sort_by_key(|(_, entry)| entry.order());
    pending
}

fn resolve_approval_inner(
    inner: &ApprovalBrokerInner,
    request_id: &str,
    decision: ProviderApprovalDecision,
) {
    let pending = lock(&inner.state).approvals.remove(request_id);
    if let Some(pending) = pending {
        finish_approval(inner, request_id.to_owned(), pending, decision);
    }
}

fn resolve_input_inner(
    inner: &ApprovalBrokerInner,
    request_id: &str,
    answers: Option<ProviderUserInputAnswers>,
) {
    let pending = lock(&inner.state).inputs.remove(request_id);
    if let Some(pending) = pending {
        finish_input(inner, request_id.to_owned(), pending, answers);
    }
}

fn finish_approval(
    inner: &ApprovalBrokerInner,
    request_id: String,
    pending: PendingApproval,
    decision: ProviderApprovalDecision,
) {
    if let Some(timer) = pending.timer {
        timer.abort();
    }
    emit_inner(
        inner,
        ApprovalSignalKind::Approval,
        ApprovalSignalState::Resolved,
        &request_id,
        pending.context,
        pending.payload,
    );
    let _ = pending.resolve.send(decision);
}

fn finish_input(
    inner: &ApprovalBrokerInner,
    request_id: String,
    pending: PendingInput,
    answers: Option<ProviderUserInputAnswers>,
) {
    if let Some(timer) = pending.timer {
        timer.abort();
    }
    emit_inner(
        inner,
        ApprovalSignalKind::Input,
        ApprovalSignalState::Resolved,
        &request_id,
        pending.context,
        pending.payload,
    );
    let _ = pending.resolve.send(answers);
}

fn emit_inner(
    inner: &ApprovalBrokerInner,
    kind: ApprovalSignalKind,
    state: ApprovalSignalState,
    request_id: &str,
    context: Option<ApprovalContext>,
    payload: Option<Map<String, Value>>,
) {
    let signal = ApprovalSignal {
        kind,
        state,
        request_id: request_id.to_owned(),
        context,
        payload,
    };
    let listeners = lock(&inner.listeners).values().cloned().collect::<Vec<_>>();
    for listener in listeners {
        let _ = catch_unwind(AssertUnwindSafe(|| listener(signal.clone())));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use serde_json::{Map, Value, json};
    use tokio::time::advance;

    use super::*;
    use crate::ProviderInteractionBroker;

    fn terminal_context() -> Option<ApprovalContext> {
        Some(ApprovalContext::Terminal(TerminalInteractionContext {
            terminal_id: "terminal-1".to_owned(),
            project_id: "project-1".to_owned(),
        }))
    }

    #[tokio::test]
    async fn approvals_and_interactions_resolve_exactly_once() {
        let broker = ApprovalBroker::new();
        let request = broker.request();
        broker.resolve(&request.request_id, ProviderApprovalDecision::Accept);
        broker.resolve(&request.request_id, ProviderApprovalDecision::Decline);
        assert_eq!(request.decision.await, ProviderApprovalDecision::Accept);

        let input = broker.request_input();
        let answers = BTreeMap::from([("architecture".to_owned(), vec!["Agent SDK".to_owned()])]);
        broker.resolve_input(&input.request_id, Some(answers.clone()));
        broker.resolve_input(&input.request_id, None);
        assert_eq!(input.answers.await, Some(answers));
        assert_eq!(broker.pending_counts(), (0, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn approvals_and_interactions_timeout_and_shutdown_emit_resolved_signals() {
        let broker = ApprovalBroker::new();
        let signals = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&signals);
        let unsubscribe = broker.on_signal(move |signal| {
            captured.lock().unwrap().push(format!(
                "{:?}:{:?}:{}",
                signal.kind, signal.state, signal.request_id
            ));
        });
        let approval = broker.request_with(100, terminal_context(), None);
        let approval_id = approval.request_id.clone();
        let input = broker.request_input_with(100, terminal_context(), None);
        let input_id = input.request_id.clone();
        advance(Duration::from_millis(100)).await;
        tokio::task::yield_now().await;
        assert_eq!(approval.decision.await, ProviderApprovalDecision::Cancel);
        assert_eq!(input.answers.await, None);

        let shutdown = broker.request();
        broker.cancel_all();
        assert_eq!(shutdown.decision.await, ProviderApprovalDecision::Cancel);
        unsubscribe();
        let signals = signals.lock().unwrap();
        assert_eq!(signals.len(), 6);
        assert_eq!(signals[0], format!("Approval:Pending:{approval_id}"));
        assert_eq!(signals[1], format!("Input:Pending:{input_id}"));
        assert!(signals.contains(&format!("Approval:Resolved:{approval_id}")));
        assert!(signals.contains(&format!("Input:Resolved:{input_id}")));
    }

    #[tokio::test(start_paused = true)]
    async fn approvals_and_interactions_zero_timeout_still_signals_pending_first() {
        let broker = ApprovalBroker::new();
        let states = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&states);
        let _unsubscribe = broker.on_signal(move |signal| {
            captured.lock().unwrap().push(signal.state);
        });
        let request = broker.request_with(0, None, None);
        assert_eq!(request.decision.await, ProviderApprovalDecision::Cancel);
        assert_eq!(
            *states.lock().unwrap(),
            vec![ApprovalSignalState::Pending, ApprovalSignalState::Resolved]
        );
    }

    #[tokio::test]
    async fn approvals_and_interactions_preserve_context_payload_and_isolate_listener_panics() {
        let broker = ApprovalBroker::new();
        let signals = Arc::new(Mutex::new(Vec::new()));
        let _panic = broker.on_signal(|_| panic!("listener must not break resolution"));
        let captured = Arc::clone(&signals);
        let _unsubscribe = broker.on_signal(move |signal| captured.lock().unwrap().push(signal));
        let payload = Map::from_iter([
            ("action".to_owned(), json!("upload")),
            ("level".to_owned(), json!(2)),
        ]);
        let context = Some(ApprovalContext::Browser(BrowserInteractionContext {
            kind: BrowserInteractionKind::Browser,
            origin: "https://example.com".to_owned(),
            session_id: "session-1".to_owned(),
            page_id: "page-1".to_owned(),
        }));
        let request = broker.request_with(10_000, context.clone(), Some(payload.clone()));
        broker.resolve(&request.request_id, ProviderApprovalDecision::Accept);
        assert_eq!(request.decision.await, ProviderApprovalDecision::Accept);
        let signals = signals.lock().unwrap();
        assert_eq!(signals.len(), 2);
        assert!(signals.iter().all(|signal| signal.context == context));
        assert!(
            signals
                .iter()
                .all(|signal| signal.payload.as_ref() == Some(&payload))
        );
        assert!(
            signals
                .iter()
                .all(|signal| signal.request_id == request.request_id)
        );
        assert_eq!(
            serde_json::to_value(&signals[0]).unwrap()["context"]["kind"],
            "browser"
        );
    }

    #[tokio::test]
    async fn approvals_and_interactions_provider_port_uses_the_same_requests() {
        let broker = ApprovalBroker::new();
        let port: Arc<dyn ProviderInteractionBroker> = Arc::new(broker.clone());
        let (request_id, decision) = port.request_approval();
        broker.resolve(&request_id, ProviderApprovalDecision::AcceptForSession);
        assert_eq!(decision.await, ProviderApprovalDecision::AcceptForSession);
        let (request_id, answers) = port.request_input();
        broker.resolve_input(&request_id, None);
        assert_eq!(answers.await, None);
    }

    #[tokio::test]
    async fn approvals_and_interactions_command_schemas_match_desktop_and_web_contract() {
        let broker = ApprovalBroker::new();
        let request = broker.request();
        broker
            .resolve_approval_command(json!({
                "requestId": request.request_id,
                "decision": "decline",
                "ignoredByNonStrictSchema": true
            }))
            .unwrap();
        assert_eq!(request.decision.await, ProviderApprovalDecision::Decline);

        let input = broker.request_input();
        broker
            .resolve_user_input_command(json!({
                "requestId": input.request_id,
                "answers": {"question 🦀": ["answer 繁體"]}
            }))
            .unwrap();
        assert!(input.answers.await.unwrap().contains_key("question 🦀"));
        assert!(
            broker
                .resolve_user_input_command(json!({"requestId":"missing-answers"}))
                .is_err()
        );
        assert!(
            broker
                .resolve_user_input_command(json!({"requestId":"strict","answers":null,"extra":1}))
                .is_err()
        );
        assert!(
            broker
                .resolve_user_input_command(json!({"requestId":"empty","answers":{"q":[]}}))
                .is_err()
        );
        assert!(
            broker
                .resolve_user_input_command(json!({"requestId":"empty-value","answers":{"q":[""]}}))
                .is_err()
        );
        assert!(
            broker
                .resolve_user_input_command(json!({"requestId":"bad-decision"}))
                .is_err()
        );
        assert!(
            broker
                .resolve_approval_command(json!({"requestId":"bad","decision":"maybe"}))
                .is_err()
        );
        assert_eq!(broker.pending_counts(), (0, 0));
    }

    #[tokio::test]
    async fn approvals_and_interactions_cancel_all_preserves_request_insertion_order() {
        let broker = ApprovalBroker::new();
        let resolved = Arc::new(Mutex::new(Vec::new()));
        let captured = Arc::clone(&resolved);
        let _unsubscribe = broker.on_signal(move |signal| {
            if signal.state == ApprovalSignalState::Resolved {
                captured.lock().unwrap().push(signal.request_id);
            }
        });
        // Use a pair whose UUID order is opposite insertion order. Draining a
        // UUID-keyed map directly is therefore guaranteed to fail this test.
        let (first, second) = loop {
            let first = broker.request();
            let second = broker.request();
            if first.request_id > second.request_id {
                break (first, second);
            }
        };
        let input = broker.request_input();
        let expected = [
            first.request_id.clone(),
            second.request_id.clone(),
            input.request_id.clone(),
        ];
        broker.cancel_all();
        assert_eq!(first.decision.await, ProviderApprovalDecision::Cancel);
        assert_eq!(second.decision.await, ProviderApprovalDecision::Cancel);
        assert_eq!(input.answers.await, None);
        let resolved = resolved.lock().unwrap();
        let positions = expected
            .iter()
            .map(|expected| {
                resolved
                    .iter()
                    .position(|actual| actual == expected)
                    .unwrap()
            })
            .collect::<Vec<_>>();
        assert!(positions.windows(2).all(|pair| pair[0] < pair[1]));
        let input_position = resolved
            .iter()
            .position(|id| id == &input.request_id)
            .unwrap();
        assert_eq!(
            input_position,
            resolved.len() - 1,
            "inputs resolve after approvals"
        );
    }

    #[test]
    fn approvals_and_interactions_terminal_updates_require_explicit_ownership() {
        let pending = ApprovalSignal {
            kind: ApprovalSignalKind::Approval,
            state: ApprovalSignalState::Pending,
            request_id: "request".to_owned(),
            context: terminal_context(),
            payload: None,
        };
        let update = broker_terminal_state(&pending).unwrap();
        assert_eq!(update.terminal_id, "terminal-1");
        assert_eq!(update.state, PtyState::ApprovalRequired);
        assert_eq!(update.source, PtyStateSource::Broker);

        let resolved = ApprovalSignal {
            kind: ApprovalSignalKind::Input,
            state: ApprovalSignalState::Resolved,
            ..pending.clone()
        };
        assert_eq!(
            broker_terminal_state(&resolved).unwrap().state,
            PtyState::Running
        );
        assert!(
            broker_terminal_state(&ApprovalSignal {
                context: None,
                ..pending
            })
            .is_none()
        );

        fn provider_event(kind: crate::EventType, terminal_id: Option<Value>) -> NormalizedEvent {
            NormalizedEvent {
                id: "event".to_owned(),
                conversation_id: "conversation".to_owned(),
                turn_id: "turn".to_owned(),
                provider_session_id: None,
                turn_group_id: None,
                event_type: kind,
                created_at: "2026-11-21T00:00:00.000Z".to_owned(),
                sequence: 1,
                summary: String::new(),
                payload: terminal_id
                    .map(|terminal_id| Map::from_iter([("terminalId".to_owned(), terminal_id)]))
                    .unwrap_or_default(),
            }
        }
        for (kind, state) in [
            (
                crate::EventType::ApprovalRequested,
                PtyState::ApprovalRequired,
            ),
            (crate::EventType::UserInputRequested, PtyState::WaitingInput),
            (crate::EventType::ApprovalResolved, PtyState::Running),
            (crate::EventType::UserInputResolved, PtyState::Running),
        ] {
            let event = provider_event(kind, Some(json!("pty")));
            let update = provider_terminal_state(&event).unwrap();
            assert_eq!(update.terminal_id, "pty");
            assert_eq!(update.state, state);
            assert_eq!(update.source, PtyStateSource::Provider);
        }
        assert!(
            provider_terminal_state(&provider_event(crate::EventType::ApprovalRequested, None,))
                .is_none()
        );
        assert!(
            provider_terminal_state(&provider_event(
                crate::EventType::AssistantProgress,
                Some(json!("pty")),
            ))
            .is_none()
        );
    }

    #[test]
    fn approvals_and_interactions_signal_json_omits_only_undefined_payload() {
        let signal = ApprovalSignal {
            kind: ApprovalSignalKind::Approval,
            state: ApprovalSignalState::Pending,
            request_id: "request-1".to_owned(),
            context: None,
            payload: None,
        };
        assert_eq!(
            serde_json::to_value(signal).unwrap(),
            json!({"kind":"approval","state":"pending","requestId":"request-1","context":null})
        );
        let empty = Value::Object(Map::new());
        assert!(empty.is_object());
    }
}
