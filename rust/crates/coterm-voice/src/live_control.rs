//! Persistent Live Voice's host-owned text/metadata control plane.
//!
//! Session records survive room reconnects. The boundary never accepts audio;
//! realtime media belongs to the optional worker added behind `live-voice-sidecar`.

use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    AgentApiVoiceTurnResult, LiveVoiceJoinInfo, VoiceContextSnapshot, VoicePipelineSnapshot,
    VoiceResponseLanguage, VoiceSessionCommandResult, VoiceSessionRecord, VoiceSessionStatus,
    VoiceSttLanguageMode, VoiceTurnRole, VoiceTurnSource,
};
use coterm_storage::{
    AppendVoiceTurnInput, CreateVoiceSessionInput, Repository, StorageError,
    UpdateVoiceSessionContextInput, parse_response_language, parse_stt_mode,
};
use serde_json::{Map, Value};

const DEFAULT_RECENT_TURNS: i64 = 16;
const MAX_SUMMARY_UTF16: usize = 8_000;
const MAX_TURN_UTF16: usize = 2_000;
const MAX_ID_UTF16: usize = 160;
const MAX_UTTERANCE_UTF16: usize = 12_000;
const MAX_TRANSPORT_UTF16: usize = 80;
const AUDIO_FIELD_MARKERS: [&str; 7] =
    ["audio", "pcm", "webm", "opus", "buffer", "bytes", "base64"];

pub type SharedVoiceRepository = Arc<Mutex<Repository>>;

#[derive(Debug)]
pub enum VoiceControlError {
    Storage(StorageError),
    Message(String),
}

impl VoiceControlError {
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

impl fmt::Display for VoiceControlError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Storage(error) => error.fmt(formatter),
            Self::Message(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for VoiceControlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::Message(_) => None,
        }
    }
}

impl From<StorageError> for VoiceControlError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

pub type VoiceControlResult<T> = Result<T, VoiceControlError>;

/// The narrow part of AgentApi voice orchestration used by a persistent call.
/// Implementations must return final, already-redacted text, never audio.
#[async_trait]
pub trait PersistentVoiceAgent: Send + Sync {
    async fn turn(&self, utterance: &str) -> Result<Option<AgentApiVoiceTurnResult>, String>;
    fn interrupt(&self);
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct StartPersistentVoiceSessionInput {
    pub transport: Option<String>,
    pub stt_language_mode: Option<VoiceSttLanguageMode>,
    pub response_language: Option<VoiceResponseLanguage>,
}

pub struct PersistentVoiceSessionController {
    repository: SharedVoiceRepository,
    agent: Arc<dyn PersistentVoiceAgent>,
    now: Arc<dyn Fn() -> String + Send + Sync>,
}

impl PersistentVoiceSessionController {
    pub fn new(repository: SharedVoiceRepository, agent: Arc<dyn PersistentVoiceAgent>) -> Self {
        Self {
            repository,
            agent,
            now: Arc::new(|| Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)),
        }
    }

    pub fn with_clock(mut self, now: impl Fn() -> String + Send + Sync + 'static) -> Self {
        self.now = Arc::new(now);
        self
    }

    pub fn repository(&self) -> SharedVoiceRepository {
        Arc::clone(&self.repository)
    }

    pub fn start(
        &self,
        input: StartPersistentVoiceSessionInput,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        let repository = self.lock_repository()?;
        let created = repository.create_voice_session(CreateVoiceSessionInput {
            id: None,
            transport: input.transport.unwrap_or_else(|| "starting".to_owned()),
            stt_language_mode: input.stt_language_mode.unwrap_or_default(),
            response_language: input.response_language.unwrap_or_default(),
            now: Some((self.now)()),
        })?;
        Ok(repository.set_voice_session_status(
            &created.id,
            VoiceSessionStatus::Listening,
            Some((self.now)()),
        )?)
    }

    pub fn get(&self, voice_session_id: &str) -> VoiceControlResult<VoiceSessionRecord> {
        Ok(self
            .lock_repository()?
            .require_voice_session(voice_session_id)?)
    }

    pub fn resume(
        &self,
        voice_session_id: &str,
        transport: Option<&str>,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        let repository = self.lock_repository()?;
        let current = repository.require_voice_session(voice_session_id)?;
        require_active(&current)?;
        if let Some(transport) = transport
            && transport != current.transport
        {
            repository.update_voice_session_context(UpdateVoiceSessionContextInput {
                id: voice_session_id.to_owned(),
                transport: Some(transport.to_owned()),
                now: Some((self.now)()),
                ..UpdateVoiceSessionContextInput::default()
            })?;
        }
        Ok(repository.set_voice_session_status(
            voice_session_id,
            if current.status == VoiceSessionStatus::Muted {
                VoiceSessionStatus::Muted
            } else {
                VoiceSessionStatus::Listening
            },
            Some((self.now)()),
        )?)
    }

    pub fn mute(&self, voice_session_id: &str) -> VoiceControlResult<VoiceSessionRecord> {
        self.set_active_status(voice_session_id, VoiceSessionStatus::Muted)
    }

    pub fn unmute(&self, voice_session_id: &str) -> VoiceControlResult<VoiceSessionRecord> {
        self.set_active_status(voice_session_id, VoiceSessionStatus::Listening)
    }

    pub fn mark_reconnecting(
        &self,
        voice_session_id: &str,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        self.set_active_status(voice_session_id, VoiceSessionStatus::Reconnecting)
    }

    pub fn mark_reconnected(
        &self,
        voice_session_id: &str,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        self.set_active_status(voice_session_id, VoiceSessionStatus::Listening)
    }

    pub fn user_speech_started(
        &self,
        voice_session_id: &str,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        let current = self.get(voice_session_id)?;
        require_active(&current)?;
        if current.status == VoiceSessionStatus::Muted {
            return Ok(current);
        }
        self.agent.interrupt();
        Ok(self.lock_repository()?.set_voice_session_status(
            voice_session_id,
            VoiceSessionStatus::UserSpeaking,
            Some((self.now)()),
        )?)
    }

    pub async fn submit_utterance(
        &self,
        voice_session_id: &str,
        utterance: &str,
    ) -> VoiceControlResult<Option<AgentApiVoiceTurnResult>> {
        let text = js_trim(utterance);
        if text.is_empty() {
            return Err(VoiceControlError::message(
                "Voice utterance must not be empty.",
            ));
        }
        {
            let mut repository = self.lock_repository()?;
            let current = repository.require_voice_session(voice_session_id)?;
            require_active(&current)?;
            if current.status == VoiceSessionStatus::Muted {
                return Err(VoiceControlError::message("Voice session is muted."));
            }
            repository.append_voice_turn(AppendVoiceTurnInput {
                id: None,
                voice_session_id: voice_session_id.to_owned(),
                role: VoiceTurnRole::User,
                text: text.to_owned(),
                source: VoiceTurnSource::Supervisor,
                terminal_id: None,
                created_at: Some((self.now)()),
            })?;
            repository.set_voice_session_status(
                voice_session_id,
                VoiceSessionStatus::Thinking,
                Some((self.now)()),
            )?;
        }
        let result = self
            .agent
            .turn(text)
            .await
            .map_err(VoiceControlError::message)?;
        let mut repository = self.lock_repository()?;
        if let Some(result) = result {
            repository.append_voice_turn(AppendVoiceTurnInput {
                id: None,
                voice_session_id: voice_session_id.to_owned(),
                role: VoiceTurnRole::Agentapi,
                text: result.text.clone(),
                source: result.source.into(),
                terminal_id: result.target_terminal_id.clone(),
                created_at: Some((self.now)()),
            })?;
            repository.set_voice_session_status(
                voice_session_id,
                VoiceSessionStatus::Speaking,
                Some((self.now)()),
            )?;
            Ok(Some(result))
        } else {
            let latest = repository.require_voice_session(voice_session_id)?;
            if !matches!(
                latest.status,
                VoiceSessionStatus::UserSpeaking
                    | VoiceSessionStatus::Ended
                    | VoiceSessionStatus::Muted
            ) {
                repository.set_voice_session_status(
                    voice_session_id,
                    VoiceSessionStatus::Listening,
                    Some((self.now)()),
                )?;
            }
            Ok(None)
        }
    }

    pub fn record_user_utterance(
        &self,
        voice_session_id: &str,
        utterance: &str,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        let text = js_trim(utterance);
        if text.is_empty() {
            return Err(VoiceControlError::message(
                "Voice utterance must not be empty.",
            ));
        }
        let mut repository = self.lock_repository()?;
        let current = repository.require_voice_session(voice_session_id)?;
        require_active(&current)?;
        repository.append_voice_turn(AppendVoiceTurnInput {
            id: None,
            voice_session_id: voice_session_id.to_owned(),
            role: VoiceTurnRole::User,
            text: text.to_owned(),
            source: VoiceTurnSource::Supervisor,
            terminal_id: None,
            created_at: Some((self.now)()),
        })?;
        if matches!(
            current.status,
            VoiceSessionStatus::Listening | VoiceSessionStatus::UserSpeaking
        ) {
            Ok(repository.set_voice_session_status(
                voice_session_id,
                VoiceSessionStatus::Thinking,
                Some((self.now)()),
            )?)
        } else {
            Ok(current)
        }
    }

    pub fn record_model_reply(
        &self,
        voice_session_id: &str,
        text: &str,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        let text = js_trim(text);
        if text.is_empty() {
            return Err(VoiceControlError::message("Model reply must not be empty."));
        }
        let mut repository = self.lock_repository()?;
        require_active(&repository.require_voice_session(voice_session_id)?)?;
        repository.append_voice_turn(AppendVoiceTurnInput {
            id: None,
            voice_session_id: voice_session_id.to_owned(),
            role: VoiceTurnRole::Agentapi,
            text: text.to_owned(),
            source: VoiceTurnSource::Supervisor,
            terminal_id: None,
            created_at: Some((self.now)()),
        })?;
        Ok(repository.set_voice_session_status(
            voice_session_id,
            VoiceSessionStatus::Speaking,
            Some((self.now)()),
        )?)
    }

    pub fn reply_finished(&self, voice_session_id: &str) -> VoiceControlResult<VoiceSessionRecord> {
        let repository = self.lock_repository()?;
        let current = repository.require_voice_session(voice_session_id)?;
        require_active(&current)?;
        if current.status != VoiceSessionStatus::Speaking {
            return Ok(current);
        }
        Ok(repository.set_voice_session_status(
            voice_session_id,
            VoiceSessionStatus::Listening,
            Some((self.now)()),
        )?)
    }

    pub fn end(&self, voice_session_id: &str) -> VoiceControlResult<VoiceSessionRecord> {
        let current = self.get(voice_session_id)?;
        if current.status == VoiceSessionStatus::Ended {
            return Ok(current);
        }
        self.agent.interrupt();
        Ok(self.lock_repository()?.set_voice_session_status(
            voice_session_id,
            VoiceSessionStatus::Ended,
            Some((self.now)()),
        )?)
    }

    fn set_active_status(
        &self,
        voice_session_id: &str,
        status: VoiceSessionStatus,
    ) -> VoiceControlResult<VoiceSessionRecord> {
        let repository = self.lock_repository()?;
        require_active(&repository.require_voice_session(voice_session_id)?)?;
        Ok(repository.set_voice_session_status(voice_session_id, status, Some((self.now)()))?)
    }

    fn lock_repository(&self) -> VoiceControlResult<MutexGuard<'_, Repository>> {
        self.repository
            .lock()
            .map_err(|_| VoiceControlError::message("Live Voice repository is unavailable."))
    }
}

fn require_active(session: &VoiceSessionRecord) -> VoiceControlResult<()> {
    if session.status == VoiceSessionStatus::Ended {
        return Err(VoiceControlError::message("Voice session has ended."));
    }
    Ok(())
}

pub struct VoiceContextBuilder {
    repository: SharedVoiceRepository,
    recent_turn_limit: i64,
}

impl VoiceContextBuilder {
    pub fn new(repository: SharedVoiceRepository) -> Self {
        Self {
            repository,
            recent_turn_limit: DEFAULT_RECENT_TURNS,
        }
    }

    pub fn with_turn_limit(mut self, recent_turn_limit: i64) -> Self {
        self.recent_turn_limit = recent_turn_limit;
        self
    }

    pub fn build(&self, voice_session_id: &str) -> VoiceControlResult<VoiceContextSnapshot> {
        let repository = self
            .repository
            .lock()
            .map_err(|_| VoiceControlError::message("Live Voice repository is unavailable."))?;
        let session = repository.require_voice_session(voice_session_id)?;
        let mut recent_turns =
            repository.list_recent_voice_turns(voice_session_id, self.recent_turn_limit)?;
        for turn in &mut recent_turns {
            turn.text = utf16_prefix(&turn.text, MAX_TURN_UTF16);
        }
        Ok(VoiceContextSnapshot {
            voice_session_id: voice_session_id.to_owned(),
            rolling_summary: utf16_prefix(&session.rolling_summary, MAX_SUMMARY_UTF16),
            recent_turns,
            current_topic: session.current_topic,
            active_terminal_id: session.active_terminal_id,
        })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VoiceSessionCommand {
    Start(StartPersistentVoiceSessionInput),
    Get {
        voice_session_id: String,
    },
    Resume {
        voice_session_id: String,
        transport: Option<String>,
    },
    SpeechStarted {
        voice_session_id: String,
    },
    Utterance {
        voice_session_id: String,
        text: String,
    },
    ReplyFinished {
        voice_session_id: String,
    },
    Mute {
        voice_session_id: String,
    },
    Unmute {
        voice_session_id: String,
    },
    Reconnecting {
        voice_session_id: String,
    },
    Reconnected {
        voice_session_id: String,
        transport: Option<String>,
    },
    End {
        voice_session_id: String,
    },
}

#[async_trait]
pub trait PersistentVoiceLiveGateway: Send + Sync {
    async fn attach(&self, session: VoiceSessionRecord) -> Option<LiveVoiceJoinInfo>;
    fn fallback_reason(&self) -> Option<String> {
        None
    }
    fn diagnostics(&self, _voice_session_id: &str) -> Option<VoicePipelineSnapshot> {
        None
    }
}

pub struct PersistentVoiceSurface {
    controller: Arc<PersistentVoiceSessionController>,
    live: Option<Arc<dyn PersistentVoiceLiveGateway>>,
}

impl PersistentVoiceSurface {
    pub fn new(controller: Arc<PersistentVoiceSessionController>) -> Self {
        Self {
            controller,
            live: None,
        }
    }

    pub fn with_live_gateway(mut self, live: Arc<dyn PersistentVoiceLiveGateway>) -> Self {
        self.live = Some(live);
        self
    }

    pub async fn handle(&self, raw: &Value) -> VoiceControlResult<VoiceSessionCommandResult> {
        match parse_voice_session_command(raw)? {
            VoiceSessionCommand::Start(input) => {
                let started = self.controller.start(input)?;
                let Some(live) = &self.live else {
                    return Ok(VoiceSessionCommandResult {
                        session: started,
                        ..VoiceSessionCommandResult::default()
                    });
                };
                let join = live.attach(started.clone()).await;
                Ok(VoiceSessionCommandResult {
                    session: self.controller.get(&started.id)?,
                    live: Some(join.clone()),
                    live_fallback_reason: if join.is_none() {
                        Some(live.fallback_reason())
                    } else {
                        None
                    },
                    diagnostics: Some(live.diagnostics(&started.id)),
                    ..VoiceSessionCommandResult::default()
                })
            }
            VoiceSessionCommand::Get { voice_session_id } => Ok(VoiceSessionCommandResult {
                session: self.controller.get(&voice_session_id)?,
                diagnostics: Some(
                    self.live
                        .as_ref()
                        .and_then(|live| live.diagnostics(&voice_session_id)),
                ),
                ..VoiceSessionCommandResult::default()
            }),
            VoiceSessionCommand::Resume {
                voice_session_id,
                transport,
            } => Ok(result(
                self.controller
                    .resume(&voice_session_id, transport.as_deref())?,
            )),
            VoiceSessionCommand::SpeechStarted { voice_session_id } => Ok(result(
                self.controller.user_speech_started(&voice_session_id)?,
            )),
            VoiceSessionCommand::Utterance {
                voice_session_id,
                text,
            } => {
                let turn = self
                    .controller
                    .submit_utterance(&voice_session_id, &text)
                    .await?;
                Ok(VoiceSessionCommandResult {
                    session: self.controller.get(&voice_session_id)?,
                    turn: Some(turn),
                    ..VoiceSessionCommandResult::default()
                })
            }
            VoiceSessionCommand::ReplyFinished { voice_session_id } => {
                Ok(result(self.controller.reply_finished(&voice_session_id)?))
            }
            VoiceSessionCommand::Mute { voice_session_id } => {
                Ok(result(self.controller.mute(&voice_session_id)?))
            }
            VoiceSessionCommand::Unmute { voice_session_id } => {
                Ok(result(self.controller.unmute(&voice_session_id)?))
            }
            VoiceSessionCommand::Reconnecting { voice_session_id } => Ok(result(
                self.controller.mark_reconnecting(&voice_session_id)?,
            )),
            VoiceSessionCommand::Reconnected {
                voice_session_id,
                transport,
            } => {
                if let Some(transport) = transport {
                    self.controller
                        .resume(&voice_session_id, Some(&transport))?;
                }
                Ok(result(self.controller.mark_reconnected(&voice_session_id)?))
            }
            VoiceSessionCommand::End { voice_session_id } => {
                Ok(result(self.controller.end(&voice_session_id)?))
            }
        }
    }
}

fn result(session: VoiceSessionRecord) -> VoiceSessionCommandResult {
    VoiceSessionCommandResult {
        session,
        ..VoiceSessionCommandResult::default()
    }
}

pub fn parse_voice_session_command(raw: &Value) -> VoiceControlResult<VoiceSessionCommand> {
    let input = raw
        .as_object()
        .ok_or_else(|| VoiceControlError::message("Invalid Live Voice command."))?;
    reject_audio_fields(input)?;
    let action = input.get("action").and_then(Value::as_str).unwrap_or("");
    if action == "start" {
        return Ok(VoiceSessionCommand::Start(
            StartPersistentVoiceSessionInput {
                transport: parse_transport(input.get("transport"))?,
                stt_language_mode: input
                    .get("sttLanguageMode")
                    .and_then(Value::as_str)
                    .and_then(parse_stt_mode),
                response_language: input
                    .get("responseLanguage")
                    .and_then(Value::as_str)
                    .and_then(parse_response_language),
            },
        ));
    }
    const SESSION_ACTIONS: [&str; 10] = [
        "get",
        "resume",
        "speech-started",
        "utterance",
        "reply-finished",
        "mute",
        "unmute",
        "reconnecting",
        "reconnected",
        "end",
    ];
    if !SESSION_ACTIONS.contains(&action) {
        return Err(VoiceControlError::message("Unknown Live Voice command."));
    }
    let voice_session_id = bounded_string(
        input.get("voiceSessionId"),
        MAX_ID_UTF16,
        "Live Voice session id",
    )?;
    let transport = if matches!(action, "resume" | "reconnected") {
        parse_transport(input.get("transport"))?
    } else {
        None
    };
    Ok(match action {
        "get" => VoiceSessionCommand::Get { voice_session_id },
        "resume" => VoiceSessionCommand::Resume {
            voice_session_id,
            transport,
        },
        "speech-started" => VoiceSessionCommand::SpeechStarted { voice_session_id },
        "utterance" => VoiceSessionCommand::Utterance {
            voice_session_id,
            text: bounded_string(
                input.get("text"),
                MAX_UTTERANCE_UTF16,
                "Live Voice utterance",
            )?,
        },
        "reply-finished" => VoiceSessionCommand::ReplyFinished { voice_session_id },
        "mute" => VoiceSessionCommand::Mute { voice_session_id },
        "unmute" => VoiceSessionCommand::Unmute { voice_session_id },
        "reconnecting" => VoiceSessionCommand::Reconnecting { voice_session_id },
        "reconnected" => VoiceSessionCommand::Reconnected {
            voice_session_id,
            transport,
        },
        "end" => VoiceSessionCommand::End { voice_session_id },
        _ => unreachable!("action allowlist checked above"),
    })
}

fn reject_audio_fields(input: &Map<String, Value>) -> VoiceControlResult<()> {
    if input.keys().any(|key| {
        let lowercase = key.to_lowercase();
        AUDIO_FIELD_MARKERS
            .iter()
            .any(|marker| lowercase.contains(marker))
    }) {
        return Err(VoiceControlError::message(
            "Raw audio is forbidden on the Live Voice control surface.",
        ));
    }
    Ok(())
}

fn parse_transport(value: Option<&Value>) -> VoiceControlResult<Option<String>> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.is_empty() => Ok(None),
        value => bounded_string(value, MAX_TRANSPORT_UTF16, "Live Voice transport").map(Some),
    }
}

fn bounded_string(
    value: Option<&Value>,
    maximum: usize,
    label: &str,
) -> VoiceControlResult<String> {
    let text = value.and_then(Value::as_str).map(js_trim).unwrap_or("");
    if text.is_empty() || text.encode_utf16().count() > maximum {
        return Err(VoiceControlError::message(format!("{label} is invalid.")));
    }
    Ok(text.to_owned())
}

fn utf16_prefix(value: &str, maximum: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        let width = character.len_utf16();
        if units + width > maximum {
            break;
        }
        units += width;
        end = index + character.len_utf8();
        if units == maximum {
            break;
        }
    }
    value[..end].to_owned()
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}
