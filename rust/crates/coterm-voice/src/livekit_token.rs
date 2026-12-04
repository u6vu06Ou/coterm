//! Short-lived LiveKit join tokens signed natively in the host process.
//!
//! Join material and API credentials never appear in errors or log fields.

use std::fmt;

use chrono::Utc;
use jsonwebtoken::{Algorithm, EncodingKey, Header, encode};
use serde::Serialize;

pub const LIVE_VOICE_ROOM_PREFIX: &str = "voice-";
pub const LIVE_VOICE_USER_IDENTITY_PREFIX: &str = "user-";
pub const LIVE_VOICE_AGENT_IDENTITY_PREFIX: &str = "agent-";
pub const LIVE_VOICE_TOKEN_TTL_SECONDS: u64 = 600;

#[derive(Clone, PartialEq, Eq)]
pub struct IssueLiveVoiceTokenInput {
    pub voice_session_id: String,
    pub api_key: String,
    pub api_secret: String,
    pub identity: String,
    pub ttl_seconds: Option<u64>,
}

impl fmt::Debug for IssueLiveVoiceTokenInput {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("IssueLiveVoiceTokenInput")
            .field("voice_session_id", &self.voice_session_id)
            .field("identity", &self.identity)
            .field("ttl_seconds", &self.ttl_seconds)
            .field("api_key", &"[redacted]")
            .field("api_secret", &"[redacted]")
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveVoiceTokenError {
    InvalidIdentity,
    InvalidLifetime,
    IssuanceFailed,
}

impl fmt::Display for LiveVoiceTokenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::InvalidIdentity => "Live Voice identity/session id is invalid.",
            Self::InvalidLifetime => "Live Voice token lifetime is invalid.",
            Self::IssuanceFailed => "Live Voice join token could not be issued.",
        })
    }
}

impl std::error::Error for LiveVoiceTokenError {}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct LiveVoiceVideoGrant {
    room: String,
    room_join: bool,
    can_publish: bool,
    can_subscribe: bool,
}

#[derive(Serialize)]
struct LiveVoiceClaims<'a> {
    iss: &'a str,
    sub: String,
    iat: i64,
    nbf: i64,
    exp: i64,
    video: LiveVoiceVideoGrant,
}

pub fn live_voice_room_name(voice_session_id: &str) -> String {
    format!("{LIVE_VOICE_ROOM_PREFIX}{voice_session_id}")
}

pub fn user_identity_for_session(voice_session_id: &str) -> Result<String, LiveVoiceTokenError> {
    Ok(format!(
        "{LIVE_VOICE_USER_IDENTITY_PREFIX}{}",
        bounded_id(voice_session_id)?
    ))
}

pub fn agent_identity_for_session(voice_session_id: &str) -> Result<String, LiveVoiceTokenError> {
    Ok(format!(
        "{LIVE_VOICE_AGENT_IDENTITY_PREFIX}{}",
        bounded_id(voice_session_id)?
    ))
}

pub fn issue_live_voice_token(
    input: IssueLiveVoiceTokenInput,
) -> Result<String, LiveVoiceTokenError> {
    issue_live_voice_token_at(input, Utc::now().timestamp())
}

pub fn issue_live_voice_token_at(
    input: IssueLiveVoiceTokenInput,
    now_unix_seconds: i64,
) -> Result<String, LiveVoiceTokenError> {
    let voice_session_id = bounded_id(&input.voice_session_id)?;
    let identity = bounded_id(&input.identity)?;
    let ttl = input.ttl_seconds.unwrap_or(LIVE_VOICE_TOKEN_TTL_SECONDS);
    let ttl = i64::try_from(ttl).map_err(|_| LiveVoiceTokenError::InvalidLifetime)?;
    let exp = now_unix_seconds
        .checked_add(ttl)
        .ok_or(LiveVoiceTokenError::InvalidLifetime)?;
    let claims = LiveVoiceClaims {
        iss: &input.api_key,
        sub: identity.to_owned(),
        iat: now_unix_seconds,
        nbf: now_unix_seconds,
        exp,
        video: LiveVoiceVideoGrant {
            room: live_voice_room_name(voice_session_id),
            room_join: true,
            can_publish: true,
            can_subscribe: true,
        },
    };
    encode(
        &Header::new(Algorithm::HS256),
        &claims,
        &EncodingKey::from_secret(input.api_secret.as_bytes()),
    )
    .map_err(|_| LiveVoiceTokenError::IssuanceFailed)
}

fn bounded_id(value: &str) -> Result<&str, LiveVoiceTokenError> {
    let id = js_trim(value);
    if id.is_empty() || id.encode_utf16().count() > 160 {
        return Err(LiveVoiceTokenError::InvalidIdentity);
    }
    Ok(id)
}

fn js_trim(value: &str) -> &str {
    value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}')
}
