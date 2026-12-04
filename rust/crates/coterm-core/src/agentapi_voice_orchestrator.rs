//! Main-side voice turn orchestrator: one tool/policy path for desktop + mobile.
//!
//! Routing order:
//!
//! 1. deterministic fast intent → world-state template, no LLM
//! 2. active pending-interaction short reply → exact originating session
//! 3. summary intent → bounded briefs + supervisor synthesis
//! 4. relay intent → unique-target atomic send+Enter, or spoken clarification
//! 5. everything else → supervisor bounded loop
//!
//! Safety contract:
//! - every outbound answer passes `redact_egress`
//! - one in-flight deep-path turn at a time; `interrupt()` aborts it and bumps
//!   the epoch so late output is unambiguously discardable
//! - memory turns are bounded and memory-only; nothing here writes SQLite
//! - deep paths (summary/relay/supervisor) require `agentapi.voiceAgent`; fast
//!   status intents stay available with the flag off

use std::{
    collections::VecDeque,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
};

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    AgentApiDisplayState, AgentApiLifecycleStatus, AgentApiSessionWorldState,
    AgentApiVoiceTurnClarification, AgentApiVoiceTurnClarificationCandidate,
    AgentApiVoiceTurnResult, AgentApiVoiceTurnSource,
};
use coterm_security::redact_egress;
use regex::Regex;
use serde::Deserialize;
use serde_json::Value;

use crate::{
    AgentApiFastIntentKind, AgentApiLocale, AgentApiStateService, PendingInteractionStore,
    classify_agent_api_fast_intent,
};

const MAX_UTTERANCE_CHARS: usize = 2_000;
const MAX_ANSWER_CHARS: usize = 2_000;
const MAX_CLARIFICATION_CANDIDATES: usize = 4;
const MAX_HISTORY_UTTERANCE_CHARS: usize = 200;
const MAX_TARGET_CHARS: usize = 160;
const MAX_SESSIONS_PER_LIST: usize = 8;

/// §11.1: bounded recent turns, memory-only. Never persisted to SQLite.
pub const AGENTAPI_VOICE_HISTORY_MAX_TURNS: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiTargetCandidate {
    pub terminal_id: String,
    pub title: String,
    pub project_label: String,
    pub display_state: AgentApiDisplayState,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AgentApiTargetResolution {
    Ok(AgentApiSessionWorldState),
    NotFound,
    Ambiguous(Vec<AgentApiTargetCandidate>),
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentApiTargetQuery {
    #[serde(default)]
    pub terminal_id: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default)]
    pub selected: Option<bool>,
}

impl AgentApiTargetQuery {
    pub fn terminal_id(terminal_id: impl Into<String>) -> Self {
        Self {
            terminal_id: Some(terminal_id.into()),
            ..Self::default()
        }
    }

    pub fn title(title: impl Into<String>) -> Self {
        Self {
            title: Some(title.into()),
            ..Self::default()
        }
    }

    pub fn label(label: impl Into<String>) -> Self {
        Self {
            label: Some(label.into()),
            ..Self::default()
        }
    }

    pub fn selected() -> Self {
        Self {
            selected: Some(true),
            ..Self::default()
        }
    }

    /// Mirrors the strict Zod `.refine` contract. Validation happens before any
    /// session lookup, exactly like `targetQuerySchema.parse`.
    pub fn validate(self) -> Result<Self, AgentApiVoiceError> {
        let mut query = self;
        if let Some(terminal_id) = &query.terminal_id
            && uuid::Uuid::parse_str(terminal_id).is_err()
        {
            return Err(AgentApiVoiceError("terminalId must be a UUID".to_owned()));
        }
        for field in [&mut query.title, &mut query.label].into_iter().flatten() {
            let trimmed = js_trim(field);
            if trimmed.is_empty() || utf16_len(trimmed) > MAX_TARGET_CHARS {
                return Err(AgentApiVoiceError("Invalid target text".to_owned()));
            }
            *field = trimmed.to_owned();
        }
        let provided = query.terminal_id.is_some()
            || query.title.is_some()
            || query.label.is_some()
            || query.selected == Some(true);
        if !provided {
            return Err(AgentApiVoiceError(
                "Provide a target: terminalId, title, label, or selected.".to_owned(),
            ));
        }
        Ok(query)
    }
}

/// Target resolution. Authority order: explicit terminal id, selected session,
/// unique title, unique project/session label. Zero or many matches are
/// returned to the caller — never a guess.
pub fn resolve_agent_api_target(
    query: &AgentApiTargetQuery,
    sessions: &[AgentApiSessionWorldState],
) -> AgentApiTargetResolution {
    let visible = sessions
        .iter()
        .filter(|session| session.lifecycle_status == AgentApiLifecycleStatus::Running)
        .collect::<Vec<_>>();
    let matches: Vec<&AgentApiSessionWorldState> = if let Some(terminal_id) = &query.terminal_id {
        visible
            .into_iter()
            .filter(|session| &session.terminal_id == terminal_id)
            .collect()
    } else if query.selected == Some(true) {
        visible
            .into_iter()
            .filter(|session| session.selected)
            .collect()
    } else if let Some(title) = &query.title {
        let wanted = js_trim(title).to_lowercase();
        visible
            .into_iter()
            .filter(|session| js_trim(&session.display_name).to_lowercase() == wanted)
            .collect()
    } else if let Some(label) = &query.label {
        let wanted = js_trim(label).to_lowercase();
        visible
            .into_iter()
            .filter(|session| {
                js_trim(&session.display_name).to_lowercase() == wanted
                    || js_trim(&session.project_label).to_lowercase() == wanted
            })
            .collect()
    } else {
        Vec::new()
    };
    match matches.len() {
        1 => AgentApiTargetResolution::Ok(matches[0].clone()),
        0 => AgentApiTargetResolution::NotFound,
        _ => AgentApiTargetResolution::Ambiguous(
            matches
                .into_iter()
                .take(MAX_SESSIONS_PER_LIST)
                .map(|session| AgentApiTargetCandidate {
                    terminal_id: session.terminal_id.clone(),
                    title: session.display_name.clone(),
                    project_label: session.project_label.clone(),
                    display_state: session.display_state,
                })
                .collect(),
        ),
    }
}

/// Supervisor surface used by the voice deep paths. The task-center supervisor
/// is optional; when absent those turns answer with the disabled text while
/// fast/relay paths stay fully available.
#[async_trait::async_trait]
pub trait AgentApiVoiceSupervisorSurface: Send + Sync + 'static {
    async fn ask(&self, question: &str, signal: AgentApiVoiceSignal) -> Result<String, String>;
    async fn summarize_all_sessions(&self, signal: AgentApiVoiceSignal) -> Result<String, String>;
}

/// Barge-in signal handed to supervisor calls. Cheap to clone and coherent
/// with the orchestrator epoch.
#[derive(Clone, Debug, Default)]
pub struct AgentApiVoiceSignal {
    aborted: Arc<AtomicBool>,
}

impl AgentApiVoiceSignal {
    pub fn is_aborted(&self) -> bool {
        self.aborted.load(Ordering::SeqCst)
    }
}

pub trait AgentApiVoiceWorldState: Send + Sync + 'static {
    fn get_world_state(&self) -> Vec<AgentApiSessionWorldState>;
    fn answer_fast_intent(&self, kind: AgentApiFastIntentKind, locale: AgentApiLocale) -> String;
}

impl AgentApiVoiceWorldState for AgentApiStateService {
    fn get_world_state(&self) -> Vec<AgentApiSessionWorldState> {
        AgentApiStateService::get_world_state(self)
    }

    fn answer_fast_intent(&self, kind: AgentApiFastIntentKind, locale: AgentApiLocale) -> String {
        AgentApiStateService::answer_fast_intent(self, kind, locale)
    }
}

/// Narrow slice of app settings the routing contract depends on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiVoiceSettings {
    pub voice_agent: bool,
    pub response_language: String,
}

impl AgentApiVoiceSettings {
    pub fn from_settings(value: &Value) -> Self {
        let voice_agent = value
            .pointer("/agentapi/voiceAgent")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let response_language = value
            .pointer("/voice/responseLanguage")
            .and_then(Value::as_str)
            .unwrap_or("zh-TW")
            .to_owned();
        Self {
            voice_agent,
            response_language,
        }
    }

    fn locale(&self) -> AgentApiLocale {
        match self.response_language.as_str() {
            "zh-CN" => "zh-CN",
            "en-US" => "en-US",
            _ => "zh-TW",
        }
    }
}

/// Exact-once atomic send: payload + Enter is one PTY write, idempotent via
/// `client_mutation_id`.
pub trait AgentApiVoiceSend: Send + Sync + 'static {
    fn send_to_session(&self, input: AgentApiSendInput) -> Result<(), String>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiSendInput {
    pub terminal_id: String,
    pub message: String,
    pub client_mutation_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiVoiceRecentTurn {
    pub at: String,
    pub epoch: u64,
    pub utterance: String,
    pub source: AgentApiVoiceTurnSource,
}

#[derive(Clone)]
pub struct AgentApiVoiceOrchestratorDeps {
    pub world_state: Arc<dyn AgentApiVoiceWorldState>,
    pub supervisor: Option<Arc<dyn AgentApiVoiceSupervisorSurface>>,
    pub pending_store: Arc<PendingInteractionStore>,
    pub send_to_session: Arc<dyn AgentApiVoiceSend>,
    /// Settings are pulled per turn so a live toggle takes effect immediately.
    pub get_settings: Arc<dyn Fn() -> AgentApiVoiceSettings + Send + Sync>,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
}

impl AgentApiVoiceOrchestratorDeps {
    pub fn new(
        world_state: Arc<dyn AgentApiVoiceWorldState>,
        pending_store: Arc<PendingInteractionStore>,
        send_to_session: Arc<dyn AgentApiVoiceSend>,
        get_settings: Arc<dyn Fn() -> AgentApiVoiceSettings + Send + Sync>,
    ) -> Self {
        Self {
            world_state,
            supervisor: None,
            pending_store,
            send_to_session,
            get_settings,
            now: Arc::new(|| Utc::now().timestamp_millis()),
        }
    }

    pub fn with_supervisor(mut self, supervisor: Arc<dyn AgentApiVoiceSupervisorSurface>) -> Self {
        self.supervisor = Some(supervisor);
        self
    }

    pub fn with_clock(mut self, now: impl Fn() -> i64 + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentApiVoiceError(pub String);

impl std::fmt::Display for AgentApiVoiceError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for AgentApiVoiceError {}

struct VoiceState {
    epoch: u64,
    current: Option<AgentApiVoiceSignal>,
}

pub struct AgentApiVoiceOrchestrator {
    deps: AgentApiVoiceOrchestratorDeps,
    state: Mutex<VoiceState>,
    recent_turns: Mutex<VecDeque<AgentApiVoiceRecentTurn>>,
}

impl AgentApiVoiceOrchestrator {
    pub fn new(deps: AgentApiVoiceOrchestratorDeps) -> Self {
        Self {
            deps,
            state: Mutex::new(VoiceState {
                epoch: 0,
                current: None,
            }),
            recent_turns: Mutex::new(VecDeque::new()),
        }
    }

    pub fn get_epoch(&self) -> u64 {
        lock(&self.state).epoch
    }

    /// Bounded, memory-only diagnostics for the panel/dry-run view.
    pub fn recent_turn_history(&self) -> Vec<AgentApiVoiceRecentTurn> {
        lock(&self.recent_turns).iter().cloned().collect()
    }

    /// Barge-in: bump the epoch, then abort the in-flight deep-path turn.
    pub fn interrupt(&self) -> AgentApiVoiceInterrupt {
        let mut state = lock(&self.state);
        state.epoch += 1;
        let epoch = state.epoch;
        let controller = state.current.take();
        if let Some(signal) = controller
            && !signal.is_aborted()
        {
            signal.aborted.store(true, Ordering::SeqCst);
            return AgentApiVoiceInterrupt {
                epoch,
                aborted: true,
            };
        }
        AgentApiVoiceInterrupt {
            epoch,
            aborted: false,
        }
    }

    /// One voice turn. Returns `Ok(None)` when the turn was interrupted before
    /// it could produce an answer. Model-path failures degrade to a spoken
    /// answer instead of an error.
    pub async fn turn(
        &self,
        raw_utterance: &str,
    ) -> Result<Option<AgentApiVoiceTurnResult>, AgentApiVoiceError> {
        let utterance = parse_utterance(raw_utterance)?;
        // Supersede any previous turn before routing.
        self.interrupt();
        let (epoch, signal) = {
            let mut state = lock(&self.state);
            let signal = AgentApiVoiceSignal::default();
            state.current = Some(signal.clone());
            (state.epoch, signal)
        };
        let settings = (self.deps.get_settings)();
        let locale = settings.locale();

        let finish =
            |source: &str, text: &str, extra: FinishExtra| -> Option<AgentApiVoiceTurnResult> {
                let source = turn_source(source);
                if signal.is_aborted() || epoch != lock(&self.state).epoch {
                    return None;
                }
                {
                    let mut state = lock(&self.state);
                    if state
                        .current
                        .as_ref()
                        .is_some_and(|current| Arc::ptr_eq(&current.aborted, &signal.aborted))
                    {
                        state.current = None;
                    }
                }
                let truncated = take_utf16(text, MAX_ANSWER_CHARS);
                let spoken_text = redact_egress(&truncated);
                self.record_turn(epoch, &utterance, source);
                Some(AgentApiVoiceTurnResult {
                    epoch,
                    text: spoken_text,
                    source,
                    spoken: extra.spoken,
                    target_terminal_id: extra.target_terminal_id,
                    target_title: extra.target_title,
                    clarification: extra.clarification,
                })
            };

        // 1. Deterministic fast intents: metadata-only template, no supervisor.
        if let Some(kind) = classify_agent_api_fast_intent(&utterance) {
            let text = self.deps.world_state.answer_fast_intent(kind, locale);
            return Ok(finish("fast", &text, FinishExtra::default()));
        }

        let voice_agent_on = settings.voice_agent;
        let disabled_answer = || voice_agent_disabled_text(locale);

        // 2. Contextual reply to an active pending interaction. Runs before
        // summary/supervisor routing so a bare "2"/"好" cannot become a fresh
        // question. Multiple pending interactions always ask which window.
        if is_contextual_pending_reply(&utterance) {
            if !voice_agent_on {
                return Ok(finish("relay", &disabled_answer(), FinishExtra::default()));
            }
            let pending = self.deps.pending_store.get_active();
            if pending.len() == 1 {
                let target = &pending[0];
                let world = self.deps.world_state.get_world_state();
                if let Some(session) = world.iter().find(|entry| {
                    entry.terminal_id == target.terminal_id
                        && entry.lifecycle_status == AgentApiLifecycleStatus::Running
                }) {
                    let still_active = self
                        .deps
                        .pending_store
                        .get_by_terminal(&session.terminal_id)
                        .is_some_and(|current| current.id == target.id);
                    if still_active {
                        self.send(session.terminal_id.clone(), utterance.clone());
                        let title = first_non_empty(&session.display_name, &session.project_label);
                        let text = pending_reply_sent_text(locale, &title, &utterance);
                        return Ok(finish(
                            "relay",
                            &text,
                            FinishExtra {
                                target_terminal_id: Some(session.terminal_id.clone()),
                                target_title: Some(session.display_name.clone()),
                                ..FinishExtra::default()
                            },
                        ));
                    }
                }
            }
            if pending.len() > 1 {
                let sessions = self.deps.world_state.get_world_state();
                let candidates = pending
                    .iter()
                    .filter_map(|interaction| {
                        sessions.iter().find(|entry| {
                            entry.terminal_id == interaction.terminal_id
                                && entry.lifecycle_status == AgentApiLifecycleStatus::Running
                        })
                    })
                    .take(MAX_CLARIFICATION_CANDIDATES)
                    .map(clarification_candidate)
                    .collect::<Vec<_>>();
                if candidates.len() > 1 {
                    let text = ambiguous_pending_text(locale, &candidates);
                    return Ok(finish(
                        "relay",
                        &text,
                        FinishExtra {
                            clarification: Some(AgentApiVoiceTurnClarification {
                                candidates: candidates.clone(),
                            }),
                            ..FinishExtra::default()
                        },
                    ));
                }
            }
            // No active pending interaction: fall through to the supervisor so
            // the utterance is treated as fresh text.
        }

        // 3. Summary fan-in.
        if detect_summary_intent(&utterance) {
            let Some(supervisor) = self.deps.supervisor.as_ref() else {
                return Ok(finish(
                    "summary",
                    &disabled_answer(),
                    FinishExtra::default(),
                ));
            };
            if !voice_agent_on {
                return Ok(finish(
                    "summary",
                    &disabled_answer(),
                    FinishExtra::default(),
                ));
            }
            return match supervisor.summarize_all_sessions(signal.clone()).await {
                Ok(text) => Ok(finish("summary", &text, FinishExtra::default())),
                Err(error) => {
                    if signal.is_aborted() || epoch != lock(&self.state).epoch {
                        return Ok(None);
                    }
                    Ok(finish(
                        "summary",
                        &supervisor_error_text(locale, &error),
                        FinishExtra::default(),
                    ))
                }
            };
        }

        // 4. Deterministic relay intent: unique target → atomic send+Enter;
        // ambiguous/not-found → spoken clarification, never a guess.
        if let Some(relay) = parse_relay_intent(&utterance) {
            if !voice_agent_on {
                return Ok(finish("relay", &disabled_answer(), FinishExtra::default()));
            }
            return Ok(self.resolve_relay(relay, locale, &finish));
        }

        // 5. Deep path: hidden supervisor bounded tool loop.
        let Some(supervisor) = self.deps.supervisor.as_ref() else {
            return Ok(finish(
                "supervisor",
                &disabled_answer(),
                FinishExtra::default(),
            ));
        };
        if !voice_agent_on {
            return Ok(finish(
                "supervisor",
                &disabled_answer(),
                FinishExtra::default(),
            ));
        }
        match supervisor.ask(&utterance, signal.clone()).await {
            Ok(text) => Ok(finish("supervisor", &text, FinishExtra::default())),
            Err(error) => {
                if signal.is_aborted() || epoch != lock(&self.state).epoch {
                    return Ok(None);
                }
                Ok(finish(
                    "supervisor",
                    &supervisor_error_text(locale, &error),
                    FinishExtra::default(),
                ))
            }
        }
    }

    fn resolve_relay<F>(
        &self,
        relay: ParsedRelay,
        locale: AgentApiLocale,
        finish: &F,
    ) -> Option<AgentApiVoiceTurnResult>
    where
        F: Fn(&str, &str, FinishExtra) -> Option<AgentApiVoiceTurnResult>,
    {
        let sessions = self.deps.world_state.get_world_state();
        // Explicit-name resolution, title first then label (never a fuzzy guess).
        let selected = relay.target == "__selected__";
        let mut resolution = if selected {
            resolve_agent_api_target(&AgentApiTargetQuery::selected(), &sessions)
        } else {
            resolve_agent_api_target(&AgentApiTargetQuery::title(relay.target.clone()), &sessions)
        };
        if matches!(resolution, AgentApiTargetResolution::NotFound) && !selected {
            resolution = resolve_agent_api_target(
                &AgentApiTargetQuery::label(relay.target.clone()),
                &sessions,
            );
        }
        match resolution {
            AgentApiTargetResolution::Ambiguous(candidates) => {
                let text = ambiguous_target_text(locale, &candidates);
                let candidates = candidates
                    .into_iter()
                    .take(MAX_CLARIFICATION_CANDIDATES)
                    .map(|candidate| AgentApiVoiceTurnClarificationCandidate {
                        terminal_id: candidate.terminal_id,
                        title: candidate.title,
                        project_label: candidate.project_label,
                        display_state: candidate.display_state,
                    })
                    .collect::<Vec<_>>();
                finish(
                    "relay",
                    &text,
                    FinishExtra {
                        clarification: Some(AgentApiVoiceTurnClarification {
                            candidates: candidates.clone(),
                        }),
                        spoken: true,
                        ..FinishExtra::default()
                    },
                )
            }
            AgentApiTargetResolution::NotFound => {
                let text = target_not_found_text(locale, &relay.target);
                finish(
                    "relay",
                    &text,
                    FinishExtra {
                        target_title: if selected {
                            None
                        } else {
                            Some(relay.target.clone())
                        },
                        ..FinishExtra::default()
                    },
                )
            }
            AgentApiTargetResolution::Ok(session) => {
                self.send(session.terminal_id.clone(), relay.message.clone());
                let title = first_non_empty(&session.display_name, &session.project_label);
                let text = relay_sent_text(locale, &title, &relay.message);
                finish(
                    "relay",
                    &text,
                    FinishExtra {
                        target_terminal_id: Some(session.terminal_id.clone()),
                        target_title: Some(session.display_name.clone()),
                        ..FinishExtra::default()
                    },
                )
            }
        }
    }

    fn send(&self, terminal_id: String, message: String) {
        let input = AgentApiSendInput {
            terminal_id,
            message,
            client_mutation_id: uuid::Uuid::new_v4().to_string(),
        };
        // The original returns `unknown` and ignores a failing host response;
        // the atomic write contract lives at the send implementation.
        let _ = self.deps.send_to_session.send_to_session(input);
    }

    fn record_turn(&self, epoch: u64, utterance: &str, source: AgentApiVoiceTurnSource) {
        let at = iso((self.deps.now)());
        let redacted = redact_egress(&take_utf16(utterance, MAX_HISTORY_UTTERANCE_CHARS));
        let mut turns = lock(&self.recent_turns);
        turns.push_back(AgentApiVoiceRecentTurn {
            at,
            epoch,
            utterance: redacted,
            source,
        });
        while turns.len() > AGENTAPI_VOICE_HISTORY_MAX_TURNS {
            turns.pop_front();
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentApiVoiceInterrupt {
    pub epoch: u64,
    pub aborted: bool,
}

struct FinishExtra {
    target_terminal_id: Option<String>,
    target_title: Option<String>,
    clarification: Option<AgentApiVoiceTurnClarification>,
    spoken: bool,
}

impl FinishExtra {
    fn default() -> Self {
        Self {
            target_terminal_id: None,
            target_title: None,
            clarification: None,
            spoken: true,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedRelay {
    pub target: String,
    pub message: String,
}

use std::sync::LazyLock;

static ZH_RELAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:請)?幫我(?:跟|和|向|對)(?P<target>.+?)(?:視窗|窗|session)?(?:說|講|告訴(?:它|他|她)?)(?P<message>.+)$",
    )
    .expect("zh relay regex")
});

static EN_RELAY: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?i:tell)\s+(?:the\s+)?(?P<target>.+?)\s+(?:window|pane|session|terminal)\s+(?:to\s+say\s+|that\s+|I\s+want\s+)?(?P<message>.+)$",
    )
    .expect("en relay regex")
});

static TELL_PREFIX: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^tell\s").expect("tell prefix regex"));

static SEND_FILLER: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?iu)[，,、\s]*(?:並且?送出|幫我送出|and\s+send\s+it|then\s+press\s+enter)[。.\s]*$",
    )
    .expect("send filler regex")
});

static SELECTED_TARGET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?iu)^(?:這個|這|目前|current|selected|current one)$").expect("selected regex")
});

static LEADING_QUOTES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"^[「『"“']+"#).expect("leading quote regex"));
static TRAILING_QUOTES: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"[」』"”']+$"#).expect("trailing quote regex"));

static SUMMARY_ZH: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"摘要|總結|總覽|概覽").expect("summary zh regex"));
static SUMMARY_ZH_SCOPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"每|各|全部|所有|念給我").expect("summary scope regex"));
static SUMMARY_EN: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)summar").expect("summary en regex"));
static SUMMARY_EN_SCOPE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?-u:\b)(all|every|each)(?-u:\b)").expect("summary en scope"));
static SUMMARY_EN_TARGET: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)(?-u:\b)(windows?|panes?|sessions?|terminals?)(?-u:\b)")
        .expect("summary en target")
});

static CONTEXTUAL_NUMBER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)^(?:\d{1,2}|[a-z])(?:[.)、]?)$").expect("context number"));
static CONTEXTUAL_WORD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?iu)^(?:好|好的|可以|同意|批准|繼續|继续|下一步|照做|就這樣|就这样|ok|okay|yes|no|continue|approve|approved|go ahead)$",
    )
    .expect("context word")
});

/// Conservative short-reply detector for pending interactions: only compact
/// acknowledgements, numeric/letter choices, and common continuation words.
pub fn is_contextual_pending_reply(text: &str) -> bool {
    let normalized = js_trim(text).to_lowercase();
    if normalized.is_empty() || utf16_len(&normalized) > 40 {
        return false;
    }
    if CONTEXTUAL_NUMBER.is_match(&normalized) {
        return true;
    }
    CONTEXTUAL_WORD.is_match(&normalized)
}

/// Conservative summary intent (zh + en whitelist).
pub fn detect_summary_intent(text: &str) -> bool {
    let normalized = js_trim(text).to_lowercase();
    if normalized.is_empty() {
        return false;
    }
    if SUMMARY_ZH.is_match(&normalized) && SUMMARY_ZH_SCOPE.is_match(&normalized) {
        return true;
    }
    SUMMARY_EN.is_match(&normalized)
        && SUMMARY_EN_SCOPE.is_match(&normalized)
        && SUMMARY_EN_TARGET.is_match(&normalized)
}

/// Deterministic relay parse. Anything not matching exactly falls through to
/// the supervisor. The trailing "並送出" filler is stripped because send+Enter
/// is atomic.
pub fn parse_relay_intent(text: &str) -> Option<ParsedRelay> {
    let trimmed = js_trim(text);
    if trimmed.is_empty() {
        return None;
    }
    let captures = ZH_RELAY.captures(trimmed).or_else(|| {
        if TELL_PREFIX.is_match(trimmed) {
            EN_RELAY.captures(trimmed)
        } else {
            None
        }
    })?;
    let target = clean_relay_target(captures.name("target").map_or("", |value| value.as_str()));
    let message = SEND_FILLER
        .replace(
            captures.name("message").map_or("", |value| value.as_str()),
            "",
        )
        .into_owned();
    let message = js_trim(&message);
    if target.is_empty() || message.is_empty() || utf16_len(message) > MAX_UTTERANCE_CHARS {
        return None;
    }
    let target = if SELECTED_TARGET.is_match(&target) {
        "__selected__".to_owned()
    } else {
        target
    };
    Some(ParsedRelay {
        target,
        message: message.to_owned(),
    })
}

fn clean_relay_target(raw: &str) -> String {
    let trimmed = js_trim(raw);
    let stripped = LEADING_QUOTES.replace(trimmed, "");
    let stripped = TRAILING_QUOTES.replace(&stripped, "");
    js_trim(&stripped).to_owned()
}

fn parse_utterance(raw: &str) -> Result<String, AgentApiVoiceError> {
    let trimmed = js_trim(raw);
    let length = utf16_len(trimmed);
    if length == 0 || length > MAX_UTTERANCE_CHARS {
        return Err(AgentApiVoiceError(
            "Utterance must be 1–2000 characters".to_owned(),
        ));
    }
    Ok(trimmed.to_owned())
}

fn clarification_candidate(
    session: &AgentApiSessionWorldState,
) -> AgentApiVoiceTurnClarificationCandidate {
    AgentApiVoiceTurnClarificationCandidate {
        terminal_id: session.terminal_id.clone(),
        title: session.display_name.clone(),
        project_label: session.project_label.clone(),
        display_state: session.display_state,
    }
}

fn turn_source(source: &str) -> AgentApiVoiceTurnSource {
    match source {
        "relay" => AgentApiVoiceTurnSource::Relay,
        "summary" => AgentApiVoiceTurnSource::Summary,
        "supervisor" => AgentApiVoiceTurnSource::Supervisor,
        _ => AgentApiVoiceTurnSource::Fast,
    }
}

fn first_non_empty(primary: &str, fallback: &str) -> String {
    if !primary.is_empty() {
        primary.to_owned()
    } else {
        fallback.to_owned()
    }
}

fn voice_agent_disabled_text(locale: AgentApiLocale) -> String {
    match locale {
        "zh-TW" => "任務中心目前關閉；只能回答狀態類查詢。可在設定開啟語音助理。",
        "zh-CN" => "任务中心目前关闭；只能回答状态类查询。可在设置中开启语音助理。",
        _ => "Mission Control is turned off; only status questions are available. Enable the voice agent in Settings.",
    }
    .to_owned()
}

pub fn ambiguous_target_text(
    locale: AgentApiLocale,
    candidates: &[AgentApiTargetCandidate],
) -> String {
    let names = candidates
        .iter()
        .map(|candidate| first_non_empty(&candidate.title, &candidate.project_label))
        .take(MAX_CLARIFICATION_CANDIDATES)
        .collect::<Vec<_>>();
    match locale {
        "zh-TW" => format!(
            "有 {} 個視窗符合，請指定其中一個：{}。",
            candidates.len(),
            names.join("、")
        ),
        "zh-CN" => format!(
            "有 {} 个窗口符合，请指定其中一个：{}。",
            candidates.len(),
            names.join("、")
        ),
        _ => format!(
            "{} windows match; please name one of: {}.",
            candidates.len(),
            names.join(", ")
        ),
    }
}

pub fn target_not_found_text(locale: AgentApiLocale, target: &str) -> String {
    match locale {
        "zh-TW" => format!("找不到名為「{target}」的視窗。"),
        "zh-CN" => format!("找不到名为「{target}」的窗口。"),
        _ => format!("No window named \"{target}\" was found."),
    }
}

pub fn relay_sent_text(locale: AgentApiLocale, title: &str, message: &str) -> String {
    match locale {
        "zh-TW" => format!("已送出到「{title}」，內容：{message}"),
        "zh-CN" => format!("已发送到「{title}」，内容：{message}"),
        _ => format!("Sent to \"{title}\": {message}"),
    }
}

pub fn pending_reply_sent_text(locale: AgentApiLocale, title: &str, message: &str) -> String {
    match locale {
        "zh-TW" => format!("已回覆「{title}」：{message}"),
        "zh-CN" => format!("已回复「{title}」：{message}"),
        _ => format!("Replied to \"{title}\": {message}"),
    }
}

pub fn ambiguous_pending_text(
    locale: AgentApiLocale,
    candidates: &[AgentApiVoiceTurnClarificationCandidate],
) -> String {
    let names = candidates
        .iter()
        .map(|candidate| first_non_empty(&candidate.title, &candidate.project_label))
        .collect::<Vec<_>>();
    match locale {
        "zh-TW" => format!(
            "有 {} 個視窗正在等你的回答：{}。你要回哪一個？",
            candidates.len(),
            names.join("、")
        ),
        "zh-CN" => format!(
            "有 {} 个窗口正在等你的回答：{}。你要回哪一个？",
            candidates.len(),
            names.join("、")
        ),
        _ => format!(
            "{} windows are waiting for your reply: {}. Which one should I answer?",
            candidates.len(),
            names.join(", ")
        ),
    }
}

fn supervisor_error_text(locale: AgentApiLocale, error: &str) -> String {
    let safe = take_utf16(&redact_egress(error), 120);
    match locale {
        "zh-TW" => format!("任務中心暫時無法回應（{safe}）。狀態查詢仍可正常運作。"),
        "zh-CN" => format!("任务中心暂时无法回应（{safe}）。状态查询仍可正常运行。"),
        _ => format!("Mission Control could not answer ({safe}). Status queries still work."),
    }
}

fn iso(millis: i64) -> String {
    use chrono::TimeZone;
    Utc.timestamp_millis_opt(millis)
        .single()
        .unwrap_or_else(Utc::now)
        .to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("agent API voice state is available")
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn take_utf16(value: &str, limit: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for character in value.chars() {
        let next = units + character.len_utf16();
        if next > limit {
            break;
        }
        out.push(character);
        units = next;
    }
    out
}

/// JavaScript `String.prototype.trim` whitespace set.
fn is_js_whitespace(character: char) -> bool {
    matches!(
        character,
        '\u{0009}'..='\u{000D}'
            | '\u{0020}'
            | '\u{00A0}'
            | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}'
            | '\u{2029}'
            | '\u{202F}'
            | '\u{205F}'
            | '\u{3000}'
            | '\u{FEFF}'
    )
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(is_js_whitespace)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relay_and_summary_parsers_are_conservative() {
        assert_eq!(
            parse_relay_intent("幫我跟alpha視窗說 git status"),
            Some(ParsedRelay {
                target: "alpha".to_owned(),
                message: "git status".to_owned()
            })
        );
        assert_eq!(
            parse_relay_intent("幫我跟這個視窗說 pwd"),
            Some(ParsedRelay {
                target: "__selected__".to_owned(),
                message: "pwd".to_owned()
            })
        );
        assert!(parse_relay_intent("今天天氣如何").is_none());
        assert!(detect_summary_intent("幫我摘要每個視窗"));
        assert!(!detect_summary_intent("摘要"));
        assert!(is_contextual_pending_reply("2"));
        assert!(!is_contextual_pending_reply("幫我分析第二個方案的風險"));
    }

    #[test]
    fn utf16_truncation_respects_surrogate_pairs() {
        assert_eq!(take_utf16("a🦀b", 1), "a");
        assert_eq!(take_utf16("a🦀b", 2), "a");
        assert_eq!(take_utf16("a🦀b", 3), "a🦀");
    }
}
