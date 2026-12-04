//! Durable logical Live Voice sessions and final text turns.
//!
//! This reuses the v16 TS schema verbatim. Raw audio is not accepted here:
//! callers can persist only metadata and the same bounded text records exposed
//! by the shared voice contracts.

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    VoiceResponseLanguage, VoiceSessionRecord, VoiceSessionStatus, VoiceSttLanguageMode,
    VoiceTurnRecord, VoiceTurnRole, VoiceTurnSource,
};
use rusqlite::{Error as SqliteError, OptionalExtension, Row, params, types::Type};
use uuid::Uuid;

use crate::{Repository, Result, StorageError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateVoiceSessionInput {
    pub id: Option<String>,
    pub transport: String,
    pub stt_language_mode: VoiceSttLanguageMode,
    pub response_language: VoiceResponseLanguage,
    pub now: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UpdateVoiceSessionContextInput {
    pub id: String,
    pub rolling_summary: Option<String>,
    pub current_topic: Option<Option<String>>,
    pub active_terminal_id: Option<Option<String>>,
    pub transport: Option<String>,
    pub now: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendVoiceTurnInput {
    pub id: Option<String>,
    pub voice_session_id: String,
    pub role: VoiceTurnRole,
    pub text: String,
    pub source: VoiceTurnSource,
    pub terminal_id: Option<String>,
    pub created_at: Option<String>,
}

impl Repository {
    pub fn create_voice_session(
        &self,
        input: CreateVoiceSessionInput,
    ) -> Result<VoiceSessionRecord> {
        let id = input.id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let now = input.now.unwrap_or_else(now_iso);
        self.database().connection().execute(
            "INSERT INTO voice_sessions(
                id, status, started_at, ended_at, last_active_at, rolling_summary,
                current_topic, active_terminal_id, transport, stt_language_mode,
                response_language, revision
             ) VALUES (?1, 'starting', ?2, NULL, ?2, '', NULL, NULL, ?3, ?4, ?5, 0)",
            params![
                id,
                now,
                input.transport,
                input.stt_language_mode.as_str(),
                input.response_language.as_str(),
            ],
        )?;
        self.require_voice_session(&id)
    }

    pub fn get_voice_session(&self, id: &str) -> Result<Option<VoiceSessionRecord>> {
        self.database()
            .connection()
            .query_row(
                "SELECT * FROM voice_sessions WHERE id = ?1",
                [id],
                voice_session_from_row,
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn require_voice_session(&self, id: &str) -> Result<VoiceSessionRecord> {
        self.get_voice_session(id)?
            .ok_or(StorageError::NotFound("Voice session not found."))
    }

    pub fn set_voice_session_status(
        &self,
        id: &str,
        status: VoiceSessionStatus,
        now: Option<String>,
    ) -> Result<VoiceSessionRecord> {
        let now = now.unwrap_or_else(now_iso);
        self.database().connection().execute(
            "UPDATE voice_sessions
             SET status = ?2,
                 last_active_at = ?3,
                 ended_at = CASE WHEN ?2 = 'ended' THEN ?3 ELSE ended_at END,
                 revision = revision + 1
             WHERE id = ?1",
            params![id, status.as_str(), now],
        )?;
        self.require_voice_session(id)
    }

    pub fn update_voice_session_context(
        &self,
        input: UpdateVoiceSessionContextInput,
    ) -> Result<VoiceSessionRecord> {
        let current = self.require_voice_session(&input.id)?;
        let now = input.now.unwrap_or_else(now_iso);
        self.database().connection().execute(
            "UPDATE voice_sessions
             SET rolling_summary = ?2,
                 current_topic = ?3,
                 active_terminal_id = ?4,
                 transport = ?5,
                 last_active_at = ?6,
                 revision = revision + 1
             WHERE id = ?1",
            params![
                input.id,
                input.rolling_summary.unwrap_or(current.rolling_summary),
                input.current_topic.unwrap_or(current.current_topic),
                input
                    .active_terminal_id
                    .unwrap_or(current.active_terminal_id),
                input.transport.unwrap_or(current.transport),
                now,
            ],
        )?;
        self.require_voice_session(&current.id)
    }

    pub fn append_voice_turn(&mut self, input: AppendVoiceTurnInput) -> Result<VoiceTurnRecord> {
        let id = input.id.unwrap_or_else(|| Uuid::new_v4().to_string());
        let created_at = input.created_at.unwrap_or_else(now_iso);
        let text = js_trim(&input.text);
        if text.is_empty() {
            return Err(StorageError::InvalidInput(
                "Voice turn text must not be empty.",
            ));
        }
        self.database_mut().transaction(|transaction| {
            let exists = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM voice_sessions WHERE id = ?1)",
                [&input.voice_session_id],
                |row| row.get::<_, bool>(0),
            )?;
            if !exists {
                return Err(StorageError::NotFound("Voice session not found."));
            }
            transaction.execute(
                "INSERT INTO voice_turns(
                    id, voice_session_id, role, text, source, terminal_id, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    id,
                    input.voice_session_id,
                    input.role.as_str(),
                    text,
                    input.source.as_str(),
                    input.terminal_id,
                    created_at,
                ],
            )?;
            transaction.execute(
                "UPDATE voice_sessions
                 SET last_active_at = ?2, revision = revision + 1
                 WHERE id = ?1",
                params![input.voice_session_id, created_at],
            )?;
            Ok(())
        })?;
        self.require_voice_turn(&id)
    }

    pub fn list_recent_voice_turns(
        &self,
        voice_session_id: &str,
        limit: i64,
    ) -> Result<Vec<VoiceTurnRecord>> {
        let bounded_limit = limit.clamp(1, 50);
        let mut statement = self.database().connection().prepare(
            "SELECT * FROM voice_turns
             WHERE voice_session_id = ?1
             ORDER BY created_at DESC, id DESC
             LIMIT ?2",
        )?;
        let rows = statement.query_map(
            params![voice_session_id, bounded_limit],
            voice_turn_from_row,
        )?;
        let mut turns = rows.collect::<std::result::Result<Vec<_>, _>>()?;
        turns.reverse();
        Ok(turns)
    }

    pub fn count_voice_turns(&self, voice_session_id: &str) -> Result<u64> {
        let count = self.database().connection().query_row(
            "SELECT COUNT(*) FROM voice_turns WHERE voice_session_id = ?1",
            [voice_session_id],
            |row| row.get::<_, i64>(0),
        )?;
        u64::try_from(count)
            .map_err(|_| StorageError::InvalidInput("Voice turn count is negative."))
    }

    fn require_voice_turn(&self, id: &str) -> Result<VoiceTurnRecord> {
        self.database()
            .connection()
            .query_row(
                "SELECT * FROM voice_turns WHERE id = ?1",
                [id],
                voice_turn_from_row,
            )
            .optional()?
            .ok_or(StorageError::NotFound("Voice turn not found."))
    }
}

fn voice_session_from_row(row: &Row<'_>) -> std::result::Result<VoiceSessionRecord, SqliteError> {
    let status = row.get::<_, String>(1)?;
    let stt_language_mode = row.get::<_, String>(9)?;
    let response_language = row.get::<_, String>(10)?;
    let revision = row.get::<_, i64>(11)?;
    Ok(VoiceSessionRecord {
        id: row.get(0)?,
        status: parse_status(&status).ok_or_else(|| invalid_stored_enum(1, &status))?,
        started_at: row.get(2)?,
        ended_at: row.get(3)?,
        last_active_at: row.get(4)?,
        rolling_summary: row.get(5)?,
        current_topic: row.get(6)?,
        active_terminal_id: row.get(7)?,
        transport: row.get(8)?,
        stt_language_mode: parse_stt_mode(&stt_language_mode)
            .ok_or_else(|| invalid_stored_enum(9, &stt_language_mode))?,
        response_language: parse_response_language(&response_language)
            .ok_or_else(|| invalid_stored_enum(10, &response_language))?,
        revision: u64::try_from(revision)
            .map_err(|_| invalid_stored_enum(11, "negative revision"))?,
    })
}

fn voice_turn_from_row(row: &Row<'_>) -> std::result::Result<VoiceTurnRecord, SqliteError> {
    let role = row.get::<_, String>(2)?;
    let source = row.get::<_, String>(4)?;
    Ok(VoiceTurnRecord {
        id: row.get(0)?,
        voice_session_id: row.get(1)?,
        role: match role.as_str() {
            "user" => VoiceTurnRole::User,
            "agentapi" => VoiceTurnRole::Agentapi,
            "system" => VoiceTurnRole::System,
            _ => return Err(invalid_stored_enum(2, &role)),
        },
        text: row.get(3)?,
        source: match source.as_str() {
            "fast" => VoiceTurnSource::Fast,
            "relay" => VoiceTurnSource::Relay,
            "summary" => VoiceTurnSource::Summary,
            "supervisor" => VoiceTurnSource::Supervisor,
            "narration" => VoiceTurnSource::Narration,
            _ => return Err(invalid_stored_enum(4, &source)),
        },
        terminal_id: row.get(5)?,
        created_at: row.get(6)?,
    })
}

fn invalid_stored_enum(column: usize, value: &str) -> SqliteError {
    SqliteError::FromSqlConversionFailure(
        column,
        Type::Text,
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            format!("invalid stored voice enum: {value}"),
        )
        .into(),
    )
}

fn parse_status(value: &str) -> Option<VoiceSessionStatus> {
    Some(match value {
        "starting" => VoiceSessionStatus::Starting,
        "listening" => VoiceSessionStatus::Listening,
        "user-speaking" => VoiceSessionStatus::UserSpeaking,
        "thinking" => VoiceSessionStatus::Thinking,
        "speaking" => VoiceSessionStatus::Speaking,
        "muted" => VoiceSessionStatus::Muted,
        "reconnecting" => VoiceSessionStatus::Reconnecting,
        "ended" => VoiceSessionStatus::Ended,
        "error" => VoiceSessionStatus::Error,
        _ => return None,
    })
}

pub fn parse_stt_mode(value: &str) -> Option<VoiceSttLanguageMode> {
    Some(match value {
        "auto" => VoiceSttLanguageMode::Auto,
        "zh-TW" => VoiceSttLanguageMode::ZhTw,
        "zh-CN" => VoiceSttLanguageMode::ZhCn,
        "en-US" => VoiceSttLanguageMode::EnUs,
        _ => return None,
    })
}

pub fn parse_response_language(value: &str) -> Option<VoiceResponseLanguage> {
    Some(match value {
        "zh-TW" => VoiceResponseLanguage::ZhTw,
        "zh-CN" => VoiceResponseLanguage::ZhCn,
        "en-US" => VoiceResponseLanguage::EnUs,
        _ => return None,
    })
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create(repository: &Repository, id: &str) -> VoiceSessionRecord {
        repository
            .create_voice_session(CreateVoiceSessionInput {
                id: Some(id.to_owned()),
                transport: "pending-livekit".to_owned(),
                stt_language_mode: VoiceSttLanguageMode::Auto,
                response_language: VoiceResponseLanguage::ZhTw,
                now: Some("2026-08-15T12:00:00.000Z".to_owned()),
            })
            .expect("create voice session")
    }

    #[test]
    fn voice_session_repository_persists_metadata_and_bounded_text_only() {
        let mut repository = Repository::open_in_memory().expect("repository");
        let session = create(&repository, "vs-1");
        assert_eq!(session.status, VoiceSessionStatus::Starting);
        assert_eq!(session.revision, 0);
        let listening = repository
            .set_voice_session_status(
                &session.id,
                VoiceSessionStatus::Listening,
                Some("2026-08-15T12:00:01.000Z".to_owned()),
            )
            .expect("listening");
        assert_eq!(listening.revision, 1);
        assert_eq!(listening.ended_at, None);
        let turn = repository
            .append_voice_turn(AppendVoiceTurnInput {
                id: Some("turn-1".to_owned()),
                voice_session_id: session.id.clone(),
                role: VoiceTurnRole::User,
                text: "  幫我 check Codex  ".to_owned(),
                source: VoiceTurnSource::Supervisor,
                terminal_id: None,
                created_at: Some("2026-08-15T12:00:02.000Z".to_owned()),
            })
            .expect("append turn");
        assert_eq!(turn.text, "幫我 check Codex");
        let active = repository
            .require_voice_session(&session.id)
            .expect("active session");
        assert_eq!(active.last_active_at, "2026-08-15T12:00:02.000Z");
        assert_eq!(active.revision, 2);
        let ended = repository
            .set_voice_session_status(
                &session.id,
                VoiceSessionStatus::Ended,
                Some("2026-08-15T12:00:03.000Z".to_owned()),
            )
            .expect("ended");
        assert_eq!(ended.ended_at.as_deref(), Some("2026-08-15T12:00:03.000Z"));
        let names = repository
            .database()
            .connection()
            .prepare("PRAGMA table_info(voice_sessions)")
            .expect("table info")
            .query_map([], |row| row.get::<_, String>(1))
            .expect("column names")
            .collect::<std::result::Result<Vec<_>, _>>()
            .expect("columns");
        assert!(
            !names
                .iter()
                .any(|name| matches!(name.as_str(), "audio" | "raw_pcm" | "webm"))
        );
    }

    #[test]
    fn voice_session_repository_caps_recent_turns_and_is_atomic_on_missing_session() {
        let mut repository = Repository::open_in_memory().expect("repository");
        create(&repository, "vs-many");
        for index in 0..105 {
            repository
                .append_voice_turn(AppendVoiceTurnInput {
                    id: Some(format!("turn-{index:03}")),
                    voice_session_id: "vs-many".to_owned(),
                    role: if index % 2 == 0 {
                        VoiceTurnRole::User
                    } else {
                        VoiceTurnRole::Agentapi
                    },
                    text: format!("turn {index}"),
                    source: VoiceTurnSource::Fast,
                    terminal_id: None,
                    created_at: Some(format!("2026-08-15T12:00:{index:03}Z")),
                })
                .expect("append turn");
        }
        assert_eq!(repository.count_voice_turns("vs-many").expect("count"), 105);
        assert_eq!(
            repository
                .list_recent_voice_turns("vs-many", 20)
                .expect("recent")
                .len(),
            20
        );
        assert_eq!(
            repository
                .list_recent_voice_turns("vs-many", 999)
                .expect("capped")
                .len(),
            50
        );
        assert_eq!(
            repository
                .list_recent_voice_turns("vs-many", -9)
                .expect("minimum")
                .len(),
            1
        );
        let before = repository.require_voice_session("vs-many").expect("before");
        let error = repository
            .append_voice_turn(AppendVoiceTurnInput {
                id: Some("orphan".to_owned()),
                voice_session_id: "missing".to_owned(),
                role: VoiceTurnRole::User,
                text: "not stored".to_owned(),
                source: VoiceTurnSource::Fast,
                terminal_id: None,
                created_at: None,
            })
            .expect_err("missing session rejected");
        assert!(matches!(error, StorageError::NotFound(_)));
        assert_eq!(
            repository
                .count_voice_turns("missing")
                .expect("orphan count"),
            0
        );
        assert_eq!(
            repository.require_voice_session("vs-many").expect("after"),
            before
        );
    }

    #[test]
    fn voice_session_context_distinguishes_missing_patch_from_explicit_null() {
        let repository = Repository::open_in_memory().expect("repository");
        create(&repository, "vs-context");
        repository
            .update_voice_session_context(UpdateVoiceSessionContextInput {
                id: "vs-context".to_owned(),
                rolling_summary: Some("summary".to_owned()),
                current_topic: Some(Some("topic".to_owned())),
                active_terminal_id: Some(Some("terminal".to_owned())),
                transport: Some("chunked".to_owned()),
                now: Some("2026-08-15T12:00:01.000Z".to_owned()),
            })
            .expect("set context");
        let cleared = repository
            .update_voice_session_context(UpdateVoiceSessionContextInput {
                id: "vs-context".to_owned(),
                current_topic: Some(None),
                active_terminal_id: Some(None),
                ..UpdateVoiceSessionContextInput::default()
            })
            .expect("clear nullable context");
        assert_eq!(cleared.rolling_summary, "summary");
        assert_eq!(cleared.current_topic, None);
        assert_eq!(cleared.active_terminal_id, None);
        assert_eq!(cleared.transport, "chunked");
        assert_eq!(cleared.revision, 2);
    }
}
