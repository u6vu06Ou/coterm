//! Bounded provider/transcript/detector projections into memory-only session meaning.
//!
//! The host supplies metadata-only world state and transient transcript/screen reads. Raw
//! terminal content is never stored here; only redacted, bounded meanings enter the stores.

use std::{
    collections::HashMap,
    future::Future,
    pin::Pin,
    sync::{Arc, LazyLock, Mutex, MutexGuard},
};

use chrono::{SecondsFormat, TimeZone, Utc};
use coterm_contracts::dto::{
    AgentApiAgentIdentity, AgentApiBackend, AgentApiDisplayState, AgentApiHarness,
    AgentApiLifecycleStatus, AgentApiPendingInteraction, AgentApiPendingInteractionOption,
    AgentApiPendingInteractionType, AgentApiSemanticSource, AgentApiSessionWorldState, EventType,
    NormalizedEvent, PtyState, PtyStateChangedPayload, PtyStateSource,
};
use coterm_security::redact_egress;
use regex::Regex;
use serde_json::Value;

use crate::{
    AppEventBus, EventChannel, PendingInteractionStore, SemanticObservedAt, SemanticProjectionMeta,
    SemanticTaskPatch, SemanticTurnPatch, SessionSemanticStore,
};

const MAX_SEMANTIC_TEXT: usize = 2_000;
const MAX_SUMMARY_TEXT: usize = 320;
const MAX_PENDING_PROMPT: usize = 1_500;
const MAX_PENDING_OPTIONS: usize = 12;
const JS_WHITESPACE_CLASS: &str = r"[\x09-\x0D\x20\u{00a0}\u{1680}\u{2000}-\u{200a}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}]";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentSemanticTranscriptProvider {
    Claude,
    Codex,
    Agy,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticTranscriptRole {
    User,
    Assistant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SemanticTurnSummaryKind {
    Message,
    TurnSummary,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSemanticTranscriptMessage {
    pub role: SemanticTranscriptRole,
    pub kind: SemanticTurnSummaryKind,
    pub text: String,
    pub timestamp: Option<String>,
    pub model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSemanticTranscript {
    pub provider: AgentSemanticTranscriptProvider,
    /// True only for native `ready` / `empty` resolutions. Pending, missing and errors are false.
    pub resolved: bool,
    pub updated_at: Option<String>,
    pub messages: Vec<AgentSemanticTranscriptMessage>,
}

pub type AgentSemanticWorldListener = Arc<dyn Fn(Vec<AgentApiSessionWorldState>) + Send + Sync>;
pub type AgentSemanticSubscription = Box<dyn FnOnce() + Send + 'static>;
pub type AgentSemanticTranscriptFuture<'a> =
    Pin<Box<dyn Future<Output = Result<AgentSemanticTranscript, ()>> + Send + 'a>>;

/// Host adapter for the existing world/transcript/detector services. No provider process or
/// renderer capability is exposed through this boundary.
pub trait AgentSemanticProjectorHost: Send + Sync + 'static {
    fn get_world_state(&self) -> Vec<AgentApiSessionWorldState>;
    fn on_world_changed(&self, listener: AgentSemanticWorldListener) -> AgentSemanticSubscription;
    fn get_transcript(&self, terminal_id: &str) -> AgentSemanticTranscriptFuture<'_>;
    fn get_screen_text(&self, terminal_id: &str) -> Option<String>;
}

pub struct AgentSemanticProjector {
    host: Arc<dyn AgentSemanticProjectorHost>,
    events: AppEventBus,
    semantic_store: Arc<SessionSemanticStore>,
    pending_store: Arc<PendingInteractionStore>,
    disposers: Mutex<Vec<AgentSemanticSubscription>>,
    refresh_generation: Mutex<HashMap<String, u64>>,
    now: Arc<dyn Fn() -> f64 + Send + Sync>,
}

impl AgentSemanticProjector {
    pub fn new(
        host: Arc<dyn AgentSemanticProjectorHost>,
        events: AppEventBus,
        semantic_store: Arc<SessionSemanticStore>,
        pending_store: Arc<PendingInteractionStore>,
        now: impl Fn() -> f64 + Send + Sync + 'static,
    ) -> Arc<Self> {
        Arc::new(Self {
            host,
            events,
            semantic_store,
            pending_store,
            disposers: Mutex::new(Vec::new()),
            refresh_generation: Mutex::new(HashMap::new()),
            now: Arc::new(now),
        })
    }

    /// Start world/event subscriptions. The desktop host supplies its existing application bus;
    /// callers own disposal, matching the original main-process lifecycle.
    pub fn start(self: &Arc<Self>) {
        self.sync_world(self.host.get_world_state());
        let weak = Arc::downgrade(self);
        let unsubscribe = self.host.on_world_changed(Arc::new(move |sessions| {
            if let Some(projector) = weak.upgrade() {
                projector.sync_world(sessions);
            }
        }));
        lock(&self.disposers).push(unsubscribe);

        let mut receiver = self.events.subscribe();
        let weak = Arc::downgrade(self);
        let worker = tokio::spawn(async move {
            loop {
                let event = match receiver.recv().await {
                    Ok(event) => event,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                };
                let Some(projector) = weak.upgrade() else {
                    break;
                };
                match event.channel {
                    EventChannel::Stream => {
                        if let Ok(event) = serde_json::from_value::<NormalizedEvent>(event.payload)
                        {
                            projector.on_provider_event(&event);
                        }
                    }
                    EventChannel::PtyStateChanged => {
                        if let Ok(change) =
                            serde_json::from_value::<PtyStateChangedPayload>(event.payload)
                        {
                            // The original EventEmitter handler starts transcript work without
                            // blocking subsequent provider/exit events.
                            tokio::spawn(async move {
                                projector.on_pty_state_changed(&change).await;
                            });
                        }
                    }
                    EventChannel::TerminalExit => {
                        if let Some(terminal_id) =
                            event.payload.get("terminalId").and_then(Value::as_str)
                        {
                            projector.clear_terminal(terminal_id);
                        }
                    }
                    _ => {}
                }
            }
        });
        lock(&self.disposers).push(Box::new(move || worker.abort()));
    }

    pub fn dispose(&self) {
        for disposer in lock(&self.disposers).drain(..) {
            disposer();
        }
        let terminal_ids = lock(&self.refresh_generation)
            .keys()
            .cloned()
            .collect::<Vec<_>>();
        for terminal_id in terminal_ids {
            self.bump_generation(&terminal_id);
        }
    }

    pub fn semantic_state(
        &self,
        terminal_id: &str,
    ) -> Option<coterm_contracts::dto::AgentApiSessionSemanticState> {
        self.semantic_store.get(terminal_id)
    }

    /// One-shot native transcript hydration. Only the newest generation may apply its result.
    pub async fn refresh_transcript(&self, terminal_id: &str) {
        let generation = self.bump_generation(terminal_id);
        let transcript = self
            .host
            .get_transcript(terminal_id)
            .await
            .unwrap_or_else(|_| AgentSemanticTranscript {
                provider: AgentSemanticTranscriptProvider::Unknown,
                resolved: false,
                updated_at: None,
                messages: Vec::new(),
            });
        if lock(&self.refresh_generation).get(terminal_id) != Some(&generation) {
            return;
        }
        let Some(world) = self
            .host
            .get_world_state()
            .into_iter()
            .find(|session| session.terminal_id == terminal_id)
        else {
            return;
        };
        if world.lifecycle_status != AgentApiLifecycleStatus::Running {
            return;
        }

        if let Some(latest) = latest_semantic_message(&transcript.messages) {
            self.project_transcript_identity(&world, &transcript, latest);
            self.project_transcript_message(&world, latest, transcript.updated_at.as_deref());
            if matches!(
                world.display_state,
                AgentApiDisplayState::WaitingInput | AgentApiDisplayState::Approval
            ) && self.pending_store.get_by_terminal(terminal_id).is_none()
            {
                let kind = if world.display_state == AgentApiDisplayState::Approval {
                    AgentApiPendingInteractionType::Approval
                } else {
                    AgentApiPendingInteractionType::Question
                };
                self.set_pending(fallback_interaction_from_text(
                    &world,
                    &latest.text,
                    kind,
                    AgentApiSemanticSource::NativeTranscript,
                    latest
                        .timestamp
                        .clone()
                        .or_else(|| transcript.updated_at.clone())
                        .unwrap_or_else(|| self.now_iso()),
                ));
            }
            return;
        }

        let cli_transcript_resolved = transcript.resolved
            && matches!(
                transcript.provider,
                AgentSemanticTranscriptProvider::Claude
                    | AgentSemanticTranscriptProvider::Codex
                    | AgentSemanticTranscriptProvider::Agy
            );
        if cli_transcript_resolved {
            return;
        }

        let screen_summary = summarize_screen_text(
            self.host
                .get_screen_text(terminal_id)
                .as_deref()
                .unwrap_or(""),
        );
        if screen_summary.is_empty() {
            return;
        }
        let observed_at = self.now_iso();
        match world.display_state {
            AgentApiDisplayState::Done | AgentApiDisplayState::Idle => {
                self.semantic_store.update_last_turn(
                    terminal_id,
                    SemanticTurnPatch {
                        status: Some(Some(crate::AgentApiSemanticTurnStatus::Completed)),
                        summary: Some(Some(screen_summary.clone())),
                        final_text: Some(None),
                        completed_at: Some(Some(observed_at.clone())),
                    },
                    meta(AgentApiSemanticSource::ScreenFallback, 0.5, &observed_at),
                );
            }
            AgentApiDisplayState::WaitingInput | AgentApiDisplayState::Approval => {
                if self.pending_store.get_by_terminal(terminal_id).is_none() {
                    self.set_pending(fallback_interaction_from_text(
                        &world,
                        &screen_summary,
                        if world.display_state == AgentApiDisplayState::Approval {
                            AgentApiPendingInteractionType::Approval
                        } else {
                            AgentApiPendingInteractionType::Question
                        },
                        AgentApiSemanticSource::ScreenFallback,
                        observed_at,
                    ));
                }
            }
            _ => {
                self.semantic_store.update_task(
                    terminal_id,
                    SemanticTaskPatch {
                        summary: Some(Some(screen_summary)),
                        phase: Some(Some(display_phase(&world).to_owned())),
                    },
                    meta(AgentApiSemanticSource::ScreenFallback, 0.45, &observed_at),
                );
            }
        }
    }

    pub fn on_provider_event(&self, event: &NormalizedEvent) {
        let Some(terminal_id) = string_value(event.payload.get("terminalId")) else {
            return;
        };
        let observed_at = event.created_at.clone();
        let profile = string_value(event.payload.get("profileId"))
            .or_else(|| string_value(event.payload.get("profile")));
        if let Some(profile) = profile {
            let mut identity = identity_from_agent_profile(Some(&profile));
            if let Some(model) = string_value(event.payload.get("model")) {
                identity.model = Some(model);
            }
            self.semantic_store.update_identity(
                &terminal_id,
                identity,
                Some(observed_at.clone().into()),
            );
        }

        match event.event_type {
            EventType::PlanUpdated | EventType::AgentStarted | EventType::AgentUpdated => {
                self.semantic_store.update_task(
                    &terminal_id,
                    SemanticTaskPatch {
                        summary: Some(Some(semantic_event_summary(event))),
                        phase: Some(Some(
                            if event.event_type == EventType::PlanUpdated {
                                "planning"
                            } else {
                                "running"
                            }
                            .to_owned(),
                        )),
                    },
                    meta(AgentApiSemanticSource::ProviderEvent, 0.98, &observed_at),
                );
            }
            EventType::AssistantFinal => {
                let final_text = bounded_text(
                    string_value(event.payload.get("text"))
                        .as_deref()
                        .unwrap_or(&event.summary),
                    MAX_SEMANTIC_TEXT,
                );
                self.semantic_store.update_last_turn(
                    &terminal_id,
                    SemanticTurnPatch {
                        status: Some(Some(crate::AgentApiSemanticTurnStatus::Completed)),
                        summary: Some(Some(summarize_text(&final_text))),
                        final_text: Some(Some(final_text)),
                        completed_at: Some(Some(observed_at.clone())),
                    },
                    meta(AgentApiSemanticSource::ProviderEvent, 1.0, &observed_at),
                );
            }
            EventType::AgentCompleted => {
                self.semantic_store.update_last_turn(
                    &terminal_id,
                    SemanticTurnPatch {
                        status: Some(Some(crate::AgentApiSemanticTurnStatus::Completed)),
                        summary: Some(Some(semantic_event_summary(event))),
                        final_text: Some(None),
                        completed_at: Some(Some(observed_at.clone())),
                    },
                    meta(AgentApiSemanticSource::ProviderEvent, 0.97, &observed_at),
                );
            }
            EventType::UserInputRequested | EventType::ApprovalRequested => {
                self.set_pending(interaction_from_provider_event(
                    event,
                    event.event_type == EventType::ApprovalRequested,
                ));
            }
            EventType::UserInputResolved | EventType::ApprovalResolved => {
                self.clear_pending(&terminal_id, &observed_at);
            }
            EventType::Error => {
                self.semantic_store.update_last_turn(
                    &terminal_id,
                    SemanticTurnPatch {
                        status: Some(Some(crate::AgentApiSemanticTurnStatus::Failed)),
                        summary: Some(Some(semantic_event_summary(event))),
                        final_text: Some(None),
                        completed_at: Some(Some(observed_at.clone())),
                    },
                    meta(AgentApiSemanticSource::ProviderEvent, 1.0, &observed_at),
                );
            }
            _ => {}
        }
    }

    pub async fn on_pty_state_changed(&self, change: &PtyStateChangedPayload) {
        let observed_at = self.now_iso();
        let source = if change.source == PtyStateSource::Provider {
            AgentApiSemanticSource::ProviderEvent
        } else {
            AgentApiSemanticSource::AgentDetector
        };
        let confidence = if source == AgentApiSemanticSource::ProviderEvent {
            0.97
        } else {
            0.75
        };
        match change.state {
            PtyState::Running | PtyState::Starting => {
                if matches!(
                    change.previous_state,
                    Some(PtyState::WaitingInput | PtyState::ApprovalRequired)
                ) {
                    self.clear_pending(&change.terminal_id, &observed_at);
                }
                self.semantic_store.update_task(
                    &change.terminal_id,
                    SemanticTaskPatch {
                        phase: Some(Some(
                            if change.state == PtyState::Starting {
                                "starting"
                            } else {
                                "running"
                            }
                            .to_owned(),
                        )),
                        ..SemanticTaskPatch::default()
                    },
                    meta(source, confidence, &observed_at),
                );
                if matches!(
                    change.previous_state,
                    Some(PtyState::Done | PtyState::WaitingInput | PtyState::ApprovalRequired)
                ) {
                    self.semantic_store.update_last_turn(
                        &change.terminal_id,
                        SemanticTurnPatch {
                            status: Some(Some(crate::AgentApiSemanticTurnStatus::Running)),
                            summary: Some(None),
                            final_text: Some(None),
                            completed_at: Some(None),
                        },
                        meta(source, confidence, &observed_at),
                    );
                }
            }
            PtyState::Done => {
                self.semantic_store.update_last_turn(
                    &change.terminal_id,
                    SemanticTurnPatch {
                        status: Some(Some(crate::AgentApiSemanticTurnStatus::Completed)),
                        completed_at: Some(Some(observed_at.clone())),
                        ..SemanticTurnPatch::default()
                    },
                    meta(source, confidence, &observed_at),
                );
                self.refresh_transcript(&change.terminal_id).await;
            }
            PtyState::Error => {
                self.semantic_store.update_last_turn(
                    &change.terminal_id,
                    SemanticTurnPatch {
                        status: Some(Some(crate::AgentApiSemanticTurnStatus::Failed)),
                        summary: Some(Some("Session reported an error.".to_owned())),
                        completed_at: Some(Some(observed_at.clone())),
                        ..SemanticTurnPatch::default()
                    },
                    meta(source, confidence, &observed_at),
                );
                self.refresh_transcript(&change.terminal_id).await;
            }
            PtyState::WaitingInput | PtyState::ApprovalRequired => {
                self.refresh_transcript(&change.terminal_id).await;
                if self
                    .pending_store
                    .get_by_terminal(&change.terminal_id)
                    .is_some()
                {
                    return;
                }
                let Some(world) = self
                    .host
                    .get_world_state()
                    .into_iter()
                    .find(|entry| entry.terminal_id == change.terminal_id)
                else {
                    return;
                };
                let approval = change.state == PtyState::ApprovalRequired;
                self.set_pending(fallback_interaction_from_text(
                    &world,
                    if approval {
                        "Approval is required."
                    } else {
                        "This session is waiting for your input."
                    },
                    if approval {
                        AgentApiPendingInteractionType::Approval
                    } else {
                        AgentApiPendingInteractionType::Question
                    },
                    AgentApiSemanticSource::AgentDetector,
                    observed_at,
                ));
            }
            PtyState::Blocked => {
                self.semantic_store.update_task(
                    &change.terminal_id,
                    SemanticTaskPatch {
                        phase: Some(Some("blocked".to_owned())),
                        ..SemanticTaskPatch::default()
                    },
                    meta(source, confidence, &observed_at),
                );
            }
        }
    }

    pub fn clear_terminal(&self, terminal_id: &str) {
        self.bump_generation(terminal_id);
        self.pending_store.clear_for_terminal(terminal_id);
        self.semantic_store.clear(terminal_id);
    }

    fn sync_world(&self, sessions: Vec<AgentApiSessionWorldState>) {
        let mut visible = std::collections::HashSet::new();
        for session in sessions {
            visible.insert(session.terminal_id.clone());
            self.semantic_store.update_identity(
                &session.terminal_id,
                identity_from_agent_profile(session.agent_profile.as_deref()),
                Some(session.last_transition_at.into()),
            );
            if session.lifecycle_status == AgentApiLifecycleStatus::Exited {
                self.clear_terminal(&session.terminal_id);
            }
        }
        for state in self.semantic_store.list() {
            if !visible.contains(&state.terminal_id) {
                self.clear_terminal(&state.terminal_id);
            }
        }
    }

    fn project_transcript_identity(
        &self,
        world: &AgentApiSessionWorldState,
        transcript: &AgentSemanticTranscript,
        latest: &AgentSemanticTranscriptMessage,
    ) {
        let mut identity = identity_from_agent_profile(world.agent_profile.as_deref());
        if let Some(model) = &latest.model {
            identity.model = Some(model.clone());
        }
        if identity.backend == AgentApiBackend::Unknown {
            identity.backend = match transcript.provider {
                AgentSemanticTranscriptProvider::Claude => AgentApiBackend::Anthropic,
                AgentSemanticTranscriptProvider::Codex => AgentApiBackend::Openai,
                AgentSemanticTranscriptProvider::Agy | AgentSemanticTranscriptProvider::Unknown => {
                    AgentApiBackend::Unknown
                }
            };
        }
        let observed_at = latest
            .timestamp
            .clone()
            .or_else(|| transcript.updated_at.clone())
            .map(SemanticObservedAt::from)
            .unwrap_or_else(|| SemanticObservedAt::from((self.now)()));
        self.semantic_store
            .update_identity(&world.terminal_id, identity, Some(observed_at));
    }

    fn project_transcript_message(
        &self,
        world: &AgentApiSessionWorldState,
        message: &AgentSemanticTranscriptMessage,
        transcript_updated_at: Option<&str>,
    ) {
        let text = bounded_text(&message.text, MAX_SEMANTIC_TEXT);
        if text.is_empty() {
            return;
        }
        let observed_at = message
            .timestamp
            .clone()
            .or_else(|| transcript_updated_at.map(str::to_owned))
            .unwrap_or_else(|| self.now_iso());
        let confidence = if message.kind == SemanticTurnSummaryKind::TurnSummary {
            0.95
        } else {
            0.9
        };
        if message.kind == SemanticTurnSummaryKind::TurnSummary
            || matches!(
                world.display_state,
                AgentApiDisplayState::Done | AgentApiDisplayState::Idle
            )
        {
            self.semantic_store.update_last_turn(
                &world.terminal_id,
                SemanticTurnPatch {
                    status: Some(Some(crate::AgentApiSemanticTurnStatus::Completed)),
                    summary: Some(Some(summarize_text(&text))),
                    final_text: Some(
                        (message.kind != SemanticTurnSummaryKind::TurnSummary).then_some(text),
                    ),
                    completed_at: Some(Some(observed_at.clone())),
                },
                meta(
                    AgentApiSemanticSource::NativeTranscript,
                    confidence,
                    &observed_at,
                ),
            );
            return;
        }
        if message.role == SemanticTranscriptRole::Assistant
            && world.display_state == AgentApiDisplayState::Running
        {
            self.semantic_store.update_task(
                &world.terminal_id,
                SemanticTaskPatch {
                    summary: Some(Some(summarize_text(&text))),
                    phase: Some(Some("running".to_owned())),
                },
                meta(AgentApiSemanticSource::NativeTranscript, 0.88, &observed_at),
            );
        }
    }

    fn set_pending(&self, interaction: AgentApiPendingInteraction) {
        let safe = AgentApiPendingInteraction {
            id: interaction.id,
            terminal_id: interaction.terminal_id,
            native_session_id: interaction.native_session_id,
            turn_id: interaction.turn_id,
            interaction_type: interaction.interaction_type,
            prompt: bounded_text(&interaction.prompt, MAX_PENDING_PROMPT),
            options: interaction
                .options
                .iter()
                .take(MAX_PENDING_OPTIONS)
                .map(|option| AgentApiPendingInteractionOption {
                    id: option.id.clone(),
                    label: bounded_text(&option.label, 240),
                    description: option
                        .description
                        .as_deref()
                        .filter(|description| !description.is_empty())
                        .map(|description| bounded_text(description, 400)),
                })
                .collect(),
            source: interaction.source,
            created_at: interaction.created_at,
        };
        self.pending_store.set(safe.clone());
        self.semantic_store.set_pending_interaction(
            &safe.terminal_id,
            Some(safe.clone()),
            Some(safe.created_at.into()),
        );
    }

    fn clear_pending(&self, terminal_id: &str, observed_at: &str) {
        self.pending_store.resolve_by_terminal(terminal_id);
        self.semantic_store.set_pending_interaction(
            terminal_id,
            None,
            Some(observed_at.to_owned().into()),
        );
    }

    fn bump_generation(&self, terminal_id: &str) -> u64 {
        let mut generations = lock(&self.refresh_generation);
        let next = generations.get(terminal_id).copied().unwrap_or(0) + 1;
        generations.insert(terminal_id.to_owned(), next);
        next
    }

    fn now_iso(&self) -> String {
        iso((self.now)())
    }
}

pub fn identity_from_agent_profile(profile: Option<&str>) -> AgentApiAgentIdentity {
    let normalized = profile.map(trim_js).unwrap_or("").to_lowercase();
    let local_backend = if normalized.contains("local-long") || normalized.contains("qwen") {
        Some(AgentApiBackend::Qwen)
    } else if normalized.contains("local-main")
        || normalized.contains("local-max")
        || normalized.contains("glm")
    {
        Some(AgentApiBackend::Glm)
    } else {
        None
    };
    let (harness, backend) = if normalized == "claude" || normalized.starts_with("claude-") {
        (
            AgentApiHarness::ClaudeCode,
            local_backend.unwrap_or(AgentApiBackend::Anthropic),
        )
    } else if normalized == "codex" || normalized.starts_with("codex-") {
        (
            AgentApiHarness::CodexCli,
            local_backend.unwrap_or(AgentApiBackend::Openai),
        )
    } else if normalized == "powershell" || normalized == "pwsh" {
        (AgentApiHarness::Powershell, AgentApiBackend::Unknown)
    } else if normalized == "shell" || normalized == "bash" || normalized == "zsh" {
        (AgentApiHarness::Shell, AgentApiBackend::Unknown)
    } else {
        (AgentApiHarness::Unknown, AgentApiBackend::Unknown)
    };
    AgentApiAgentIdentity {
        harness,
        backend,
        model: None,
        profile: profile.map(str::to_owned),
    }
}

pub fn interaction_from_provider_event(
    event: &NormalizedEvent,
    approval: bool,
) -> AgentApiPendingInteraction {
    let terminal_id = string_value(event.payload.get("terminalId")).unwrap_or_default();
    let questions = event
        .payload
        .get("questions")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let question_texts = questions
        .iter()
        .filter_map(|question| {
            string_value(question.get("question")).or_else(|| string_value(question.get("prompt")))
        })
        .collect::<Vec<_>>();
    let question_options = questions
        .iter()
        .flat_map(|question| options_from_unknown(question.get("options")))
        .collect::<Vec<_>>();
    let direct_options = options_from_unknown(event.payload.get("options"));
    let all_options = if question_options.is_empty() {
        direct_options
    } else {
        question_options
    }
    .into_iter()
    .take(MAX_PENDING_OPTIONS)
    .collect::<Vec<_>>();
    let prompt = if question_texts.is_empty() {
        string_value(event.payload.get("prompt"))
            .or_else(|| string_value(event.payload.get("reason")))
            .unwrap_or_else(|| event.summary.clone())
    } else {
        question_texts.join(" / ")
    };
    AgentApiPendingInteraction {
        id: string_value(event.payload.get("requestId")).unwrap_or_else(|| event.id.clone()),
        terminal_id,
        native_session_id: Some(event.provider_session_id.clone()),
        turn_id: Some(Some(event.turn_id.clone())),
        interaction_type: if approval {
            AgentApiPendingInteractionType::Approval
        } else if all_options.is_empty() {
            AgentApiPendingInteractionType::Question
        } else {
            AgentApiPendingInteractionType::Choice
        },
        prompt: bounded_text(&prompt, MAX_PENDING_PROMPT),
        options: all_options,
        source: AgentApiSemanticSource::ProviderEvent,
        created_at: event.created_at.clone(),
    }
}

fn fallback_interaction_from_text(
    world: &AgentApiSessionWorldState,
    text: &str,
    interaction_type: AgentApiPendingInteractionType,
    source: AgentApiSemanticSource,
    created_at: String,
) -> AgentApiPendingInteraction {
    AgentApiPendingInteraction {
        id: format!("fallback:{}:{created_at}", world.terminal_id),
        terminal_id: world.terminal_id.clone(),
        native_session_id: None,
        turn_id: None,
        interaction_type,
        prompt: bounded_text(text, MAX_PENDING_PROMPT),
        options: infer_numbered_options(text),
        source,
        created_at,
    }
}

fn options_from_unknown(value: Option<&Value>) -> Vec<AgentApiPendingInteractionOption> {
    let Some(values) = value.and_then(Value::as_array) else {
        return Vec::new();
    };
    values
        .iter()
        .enumerate()
        .map(|(index, raw)| {
            let fallback = (index + 1).to_string();
            if let Some(label) = raw.as_str() {
                return AgentApiPendingInteractionOption {
                    id: fallback,
                    label: label.to_owned(),
                    description: None,
                };
            }
            let record = raw.as_object();
            let label = record
                .and_then(|record| string_value(record.get("label")))
                .or_else(|| record.and_then(|record| string_value(record.get("name"))))
                .or_else(|| record.and_then(|record| string_value(record.get("value"))))
                .unwrap_or_else(|| fallback.clone());
            AgentApiPendingInteractionOption {
                id: record
                    .and_then(|record| string_value(record.get("id")))
                    .or_else(|| record.and_then(|record| string_value(record.get("value"))))
                    .unwrap_or(fallback),
                label,
                description: record.and_then(|record| string_value(record.get("description"))),
            }
        })
        .collect()
}

fn infer_numbered_options(text: &str) -> Vec<AgentApiPendingInteractionOption> {
    let safe = redact_egress(text);
    OPTION_LINE
        .captures_iter(&safe)
        .take(MAX_PENDING_OPTIONS)
        .map(|captures| AgentApiPendingInteractionOption {
            id: captures[1].to_owned(),
            label: bounded_text(&captures[2], 180),
            description: None,
        })
        .collect()
}

fn semantic_event_summary(event: &NormalizedEvent) -> String {
    for key in ["task", "description", "explanation", "text", "message"] {
        if let Some(text) = string_value(event.payload.get(key)) {
            return summarize_text(&text);
        }
    }
    summarize_text(&event.summary)
}

fn latest_semantic_message(
    messages: &[AgentSemanticTranscriptMessage],
) -> Option<&AgentSemanticTranscriptMessage> {
    messages.iter().rev().find(|message| {
        message.role == SemanticTranscriptRole::Assistant && !trim_js(&message.text).is_empty()
    })
}

fn summarize_screen_text(text: &str) -> String {
    let safe = redact_egress(text);
    let without_ansi = ANSI_CSI.replace_all(&safe, "");
    let lines = LINE_SPLIT
        .split(&without_ansi)
        .map(trim_js)
        .filter(|line| !is_junk_session_title(line))
        .collect::<Vec<_>>();
    if lines.is_empty() {
        return String::new();
    }
    let summary = summarize_text(&lines[lines.len().saturating_sub(3)..].join(" "));
    if is_junk_session_title(&summary) {
        String::new()
    } else {
        summary
    }
}

fn summarize_text(text: &str) -> String {
    let bounded = bounded_text(text, MAX_SEMANTIC_TEXT);
    let safe = WHITESPACE_RUN.replace_all(&bounded, " ");
    let safe = trim_js(&safe);
    if safe.is_empty() {
        return String::new();
    }
    let matched = SUMMARY_PREFIX
        .find(safe)
        .map(|matched| matched.as_str())
        .unwrap_or(safe);
    bounded_text(matched, MAX_SUMMARY_TEXT)
}

fn bounded_text(text: &str, max: usize) -> String {
    let safe = redact_egress(text)
        .chars()
        .filter(|character| {
            !matches!(*character, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}')
        })
        .collect::<String>();
    let safe = trim_js(&safe);
    if safe.encode_utf16().count() <= max {
        return safe.to_owned();
    }
    let mut units = 0usize;
    let mut end = 0usize;
    for (index, character) in safe.char_indices() {
        if units + character.len_utf16() > max {
            break;
        }
        units += character.len_utf16();
        end = index + character.len_utf8();
    }
    safe[..end].to_owned()
}

fn display_phase(world: &AgentApiSessionWorldState) -> &'static str {
    match world.display_state {
        AgentApiDisplayState::Starting => "starting",
        AgentApiDisplayState::Running => "running",
        AgentApiDisplayState::WaitingInput => "waiting-input",
        AgentApiDisplayState::Approval => "approval",
        AgentApiDisplayState::Blocked => "blocked",
        AgentApiDisplayState::Error => "error",
        AgentApiDisplayState::Done => "done",
        AgentApiDisplayState::Idle => "idle",
        AgentApiDisplayState::Exited => "exited",
    }
}

fn meta(
    source: AgentApiSemanticSource,
    confidence: f64,
    observed_at: &str,
) -> SemanticProjectionMeta {
    SemanticProjectionMeta {
        source,
        confidence,
        observed_at: Some(observed_at.to_owned().into()),
    }
}

fn string_value(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(trim_js)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn trim_js(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{9}'..='\u{d}'
            | '\u{20}'
            | '\u{a0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200a}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202f}'
            | '\u{205f}'
            | '\u{3000}'
            | '\u{feff}'
    )
}

fn is_junk_session_title(title: &str) -> bool {
    let trimmed = trim_js(title);
    if trimmed.is_empty() || is_placeholder_session_title(trimmed) {
        return true;
    }
    if trimmed.starts_with('⚠') || GUARD_PREFIX.is_match(trimmed) {
        return true;
    }
    let lowered = trimmed.to_lowercase();
    if [
        "bypass permissions",
        "shift+tab to cycle",
        "esc to interrupt",
        "? for shortcuts",
    ]
    .into_iter()
    .any(|needle| lowered.contains(needle))
    {
        return true;
    }
    let characters = trimmed.chars().collect::<Vec<_>>();
    if characters
        .windows(2)
        .any(|pair| pair.iter().all(|character| matches!(character, '▸' | '⏵')))
        || CLI_TOKEN_USAGE.is_match(trimmed)
        || CLI_ROSTER_LINE.is_match(trimmed)
        || SPACED_PIPE.find_iter(trimmed).count() >= 2
        || !LETTER_OR_NUMBER.is_match(trimmed)
    {
        return true;
    }
    characters.len() >= 6
        && characters
            .iter()
            .filter(|character| is_separator_char(**character))
            .count()
            * 2
            >= characters.len()
}

fn is_placeholder_session_title(title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    let filtered = NON_PLACEHOLDER_CHARACTER.replace_all(title, "");
    let bare = filtered
        .strip_suffix('.')
        .unwrap_or(&filtered)
        .to_lowercase();
    matches!(
        bare.as_str(),
        "" | "claudecode" | "claude" | "claude.cmd" | "claude.exe"
    )
}

fn is_separator_char(character: char) -> bool {
    matches!(
        character,
        '─' | '━'
            | '┄'
            | '┅'
            | '┈'
            | '┉'
            | '╌'
            | '╍'
            | '═'
            | '║'
            | '│'
            | '┃'
            | '|'
            | '—'
            | '–'
            | '-'
            | '‐'
            | '='
            | '*'
            | '~'
            | '·'
            | '•'
            | '∙'
            | ' '
            | '\u{3000}'
    )
}

fn iso(value: f64) -> String {
    Utc.timestamp_millis_opt(value.trunc() as i64)
        .single()
        .map_or_else(
            || "1970-01-01T00:00:00.000Z".to_owned(),
            |date| date.to_rfc3339_opts(SecondsFormat::Millis, true),
        )
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

static WHITESPACE_RUN: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!("{JS_WHITESPACE_CLASS}+")).expect("valid ECMAScript whitespace regex")
});
static SUMMARY_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"^(.{{1,300}}?[。！？!?]|.{{1,300}}\.{JS_WHITESPACE_CLASS})"
    ))
    .expect("valid summary-prefix regex")
});
static LINE_SPLIT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\r?\n").expect("valid transcript-line regex"));
static ANSI_CSI: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1b\[[0-9;?]*[ -/]*[@-~]").expect("valid ANSI CSI regex"));
static OPTION_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?:^|{JS_WHITESPACE_CLASS})([1-9])(?:[.)、：:]|{JS_WHITESPACE_CLASS}+-){JS_WHITESPACE_CLASS}*([^\n]{{1,180}})"
    ))
    .expect("valid numbered-option regex")
});
static GUARD_PREFIX: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?iu)^⚠?{JS_WHITESPACE_CLASS}*(?:parallel|team)-guard:"
    ))
    .expect("valid guard-prefix regex")
});
static CLI_TOKEN_USAGE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?iu)[0-9]+(?:\.[0-9]+)?[km]{JS_WHITESPACE_CLASS}*/{JS_WHITESPACE_CLASS}*[0-9]+(?:\.[0-9]+)?[km]{JS_WHITESPACE_CLASS}*\({JS_WHITESPACE_CLASS}*[0-9]+%{JS_WHITESPACE_CLASS}*\)"
    ))
    .expect("valid token-usage regex")
});
static CLI_ROSTER_LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(
        r"(?iu)^[●○]{JS_WHITESPACE_CLASS}*(?:main|[\p{{L}}\p{{N}}][\p{{L}}\p{{N}}._-]*-mate)(?-u:\b)"
    ))
    .expect("valid roster-line regex")
});
static SPACED_PIPE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(&format!(r"{JS_WHITESPACE_CLASS}\|{JS_WHITESPACE_CLASS}"))
        .expect("valid status-pipe regex")
});
static NON_PLACEHOLDER_CHARACTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\p{L}\p{N}.]").expect("valid placeholder-character regex"));
static LETTER_OR_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[\p{L}\p{N}]").expect("valid letter-or-number regex"));
