//! Provider transcript parsing, incremental JSONL caching, and session binding.
//!
//! Only human prompts and main-agent replies are exposed. Tool records,
//! sidechains, CLI-injected pseudo-user messages, and reasoning never enter the
//! returned transcript or its diagnostics.

use std::collections::HashMap;
use std::fs::{File, Metadata};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::session_files::{
    ResolvedSessionFile, SessionBinding, SessionProvider, SessionStatus, TerminalSessionDescriptor,
    TerminalSessionFileResolver,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TranscriptRole {
    User,
    Assistant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptMessageKind {
    Message,
    TurnSummary,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranscriptMessage {
    pub id: String,
    pub role: TranscriptRole,
    pub kind: TranscriptMessageKind,
    pub text: String,
    pub timestamp: Option<String>,
    pub provider: SessionProvider,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ends_turn: Option<bool>,
}

pub fn parse_claude_transcript_record(record: &Value, index: usize) -> Option<TranscriptMessage> {
    let value = record.as_object()?;
    if value.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || value.get("isMeta").and_then(Value::as_bool) == Some(true)
        || value
            .get("agentId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
        || value
            .get("toolUseResult")
            .is_some_and(|result| !result.is_null())
    {
        return None;
    }
    let body = value.get("message")?.as_object()?;
    let role = match body.get("role")?.as_str()? {
        "user" => TranscriptRole::User,
        "assistant" => TranscriptRole::Assistant,
        _ => return None,
    };
    let text = extract_text(body.get("content"), &["text"]);
    if text.is_empty()
        || (role == TranscriptRole::User && has_trimmed_prefix(&text, CLAUDE_INJECTED_PREFIXES))
    {
        return None;
    }
    Some(TranscriptMessage {
        id: format!("claude-{index}"),
        role,
        kind: TranscriptMessageKind::Message,
        text,
        timestamp: string_field(value.get("timestamp")),
        provider: SessionProvider::Claude,
        model: string_field(value.get("model")),
        ends_turn: (role == TranscriptRole::Assistant
            && body.get("stop_reason").and_then(Value::as_str) == Some("end_turn"))
        .then_some(true),
    })
}

const CLAUDE_INJECTED_PREFIXES: &[&str] = &[
    "<system-reminder>",
    "<local-command-stdout>",
    "<command-name>",
    "<command-message>",
    "<command-args>",
    "<bash-input>",
    "<bash-stdout>",
    "<task-notification",
    "<teammate-message",
    "<cross-session-message",
    "Another Claude session sent a message:",
    "Caveat:",
    "This session is being continued from a previous conversation",
];

pub fn parse_codex_transcript_record(record: &Value, index: usize) -> Option<TranscriptMessage> {
    let value = record.as_object()?;
    let payload = value.get("payload")?.as_object()?;
    let top_type = value.get("type").and_then(Value::as_str).unwrap_or("");
    let payload_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let (role, content, phase) = if top_type == "response_item" && payload_type == "message" {
        let role = match payload.get("role")?.as_str()? {
            "user" => TranscriptRole::User,
            "assistant" => TranscriptRole::Assistant,
            // Codex developer messages are system-prompt injection, not input.
            _ => return None,
        };
        (role, payload.get("content"), payload.get("phase"))
    } else if matches!(payload_type, "user_message" | "agent_message") {
        let role = if payload_type == "user_message" {
            TranscriptRole::User
        } else {
            TranscriptRole::Assistant
        };
        let content = payload.get("message").or_else(|| payload.get("text"));
        (role, content, payload.get("phase"))
    } else {
        return None;
    };
    let text = extract_text(content, &["output_text", "input_text", "text"]);
    if text.is_empty()
        || (role == TranscriptRole::User && has_trimmed_prefix(&text, CODEX_INJECTED_PREFIXES))
    {
        return None;
    }
    Some(TranscriptMessage {
        id: format!("codex-{index}"),
        role,
        kind: if phase.and_then(Value::as_str) == Some("final_answer") {
            TranscriptMessageKind::TurnSummary
        } else {
            TranscriptMessageKind::Message
        },
        text,
        timestamp: string_field(value.get("timestamp")),
        provider: SessionProvider::Codex,
        model: string_field(payload.get("model")),
        ends_turn: None,
    })
}

const CODEX_INJECTED_PREFIXES: &[&str] = &[
    "<system-reminder>",
    "# AGENTS.md instructions",
    "<environment_context>",
    "<turn_aborted>",
    "# In app browser:",
    "# Files mentioned by the user:",
    "<recommended_plugins>",
    "<goal_context>",
    "<codex_internal_context",
    "<in-app-browser-context",
    "<external_codex_apps_open_page>",
    "<subagent_notification>",
    "<task-notification",
    "<teammate-message",
    "<cross-session-message",
];

pub fn parse_agy_transcript_record(record: &Value, index: usize) -> Option<TranscriptMessage> {
    let value = record.as_object()?;
    let source = value.get("source")?.as_str()?;
    let record_type = value.get("type")?.as_str()?;
    let content = value.get("content")?.as_str()?;

    let (role, text, ends_turn) = match (source, record_type) {
        ("USER_EXPLICIT", "USER_INPUT") => {
            let text = agy_user_text(content);
            if text.is_empty() {
                return None;
            }
            (TranscriptRole::User, text, None)
        }
        ("MODEL", "PLANNER_RESPONSE") => {
            let text = content.trim().to_owned();
            if text.is_empty() {
                return None;
            }
            let has_tools = match value.get("tool_calls") {
                Some(Value::Array(calls)) => !calls.is_empty(),
                Some(Value::String(calls)) => !calls.is_empty(),
                _ => false,
            };
            (
                TranscriptRole::Assistant,
                text,
                (!has_tools).then_some(true),
            )
        }
        _ => return None,
    };

    Some(TranscriptMessage {
        id: format!("agy-{index}"),
        role,
        kind: TranscriptMessageKind::Message,
        text,
        timestamp: string_field(value.get("created_at")),
        provider: SessionProvider::Agy,
        model: string_field(value.get("model")),
        ends_turn,
    })
}

fn agy_user_text(content: &str) -> String {
    const REQUEST_OPEN: &str = "<USER_REQUEST>";
    const REQUEST_CLOSE: &str = "</USER_REQUEST>";
    if let Some(start) = content.find(REQUEST_OPEN) {
        let body = &content[start + REQUEST_OPEN.len()..];
        if let Some(end) = body.find(REQUEST_CLOSE) {
            return body[..end].trim().to_owned();
        }
    }

    let mut cleaned = content.to_owned();
    for tag in [
        "ADDITIONAL_METADATA",
        "USER_SETTINGS_CHANGE",
        "SYSTEM_MESSAGE",
    ] {
        let open = format!("<{tag}>");
        let close = format!("</{tag}>");
        while let Some(start) = cleaned.find(&open) {
            let body_start = start + open.len();
            let Some(relative_end) = cleaned[body_start..].find(&close) else {
                cleaned.truncate(start);
                break;
            };
            cleaned.replace_range(start..body_start + relative_end + close.len(), "");
        }
    }
    cleaned.trim().to_owned()
}

fn string_field(value: Option<&Value>) -> Option<String> {
    value.and_then(Value::as_str).map(ToOwned::to_owned)
}

fn has_trimmed_prefix(text: &str, prefixes: &[&str]) -> bool {
    let trimmed = text.trim_start();
    prefixes.iter().any(|prefix| trimmed.starts_with(prefix))
}

fn extract_text(content: Option<&Value>, accepted_block_types: &[&str]) -> String {
    match content {
        Some(Value::String(text)) => text.trim().to_owned(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                let block = block.as_object()?;
                let kind = block.get("type").and_then(Value::as_str)?;
                if !accepted_block_types.contains(&kind) {
                    return None;
                }
                block.get("text").and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n")
            .trim()
            .to_owned(),
        _ => String::new(),
    }
}

pub type TranscriptParser = fn(&Value, usize) -> Option<TranscriptMessage>;

#[derive(Debug, Default)]
pub struct TranscriptParserRegistry;

#[derive(Debug, Error)]
#[error("No transcript parser registered for {0}.")]
pub struct UnknownTranscriptParser(pub String);

impl TranscriptParserRegistry {
    pub fn get(
        &self,
        provider: SessionProvider,
    ) -> Result<TranscriptParser, UnknownTranscriptParser> {
        match provider {
            SessionProvider::Claude => Ok(parse_claude_transcript_record),
            SessionProvider::Codex => Ok(parse_codex_transcript_record),
            SessionProvider::Agy => Ok(parse_agy_transcript_record),
            SessionProvider::Unsupported => Err(UnknownTranscriptParser(provider.to_string())),
        }
    }
}

#[derive(Debug)]
struct CacheEntry {
    modified_ms: i128,
    offset: u64,
    partial: Vec<u8>,
    messages: Vec<TranscriptMessage>,
    /// Messages parsed from this file so far, including those the window cap
    /// has dropped. A message's id comes from this ordinal so it stays the
    /// same while the window slides, and matches a fresh read of the file.
    /// (Using the window length gave every message past the cap the same id;
    /// the reader keys rows by id, so stale rows piled up and the newest reply
    /// was hidden until a restart re-mounted the view, 2026-11-30.)
    parsed: usize,
}

#[derive(Debug, Default)]
pub struct IncrementalTranscriptCache {
    entries: HashMap<PathBuf, CacheEntry>,
}

impl IncrementalTranscriptCache {
    pub fn read(
        &mut self,
        file: impl AsRef<Path>,
        parser: TranscriptParser,
    ) -> std::io::Result<Vec<TranscriptMessage>> {
        self.read_with_limit(file, parser, 200)
    }

    pub fn read_with_limit(
        &mut self,
        file: impl AsRef<Path>,
        parser: TranscriptParser,
        max_messages: usize,
    ) -> std::io::Result<Vec<TranscriptMessage>> {
        let file = file.as_ref();
        let metadata = std::fs::metadata(file)?;
        let modified_ms = metadata_modified_ms(&metadata);
        let rebuild = self
            .entries
            .get(file)
            .is_none_or(|entry| metadata.len() < entry.offset || modified_ms < entry.modified_ms);
        if rebuild {
            self.entries.insert(
                file.to_owned(),
                CacheEntry {
                    modified_ms,
                    offset: 0,
                    partial: Vec::new(),
                    messages: Vec::new(),
                    parsed: 0,
                },
            );
        }
        let entry = self
            .entries
            .get_mut(file)
            .expect("cache entry inserted above");
        if metadata.len() == entry.offset && modified_ms == entry.modified_ms {
            return Ok(entry.messages.clone());
        }
        let mut handle = File::open(file)?;
        handle.seek(SeekFrom::Start(entry.offset))?;
        let mut appended = Vec::new();
        handle.read_to_end(&mut appended)?;
        entry.offset = entry.offset.saturating_add(appended.len() as u64);
        entry.modified_ms = modified_ms;
        entry.partial.extend_from_slice(&appended);

        let complete_len = entry
            .partial
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |position| position + 1);
        if complete_len > 0 {
            let tail = entry.partial.split_off(complete_len);
            let complete = std::mem::replace(&mut entry.partial, tail);
            for line in complete.split(|byte| *byte == b'\n') {
                if line.iter().all(u8::is_ascii_whitespace) {
                    continue;
                }
                let Ok(line) = std::str::from_utf8(line) else {
                    // A malformed UTF-8 record is ignored without logging it.
                    continue;
                };
                let Ok(record) = serde_json::from_str::<Value>(line) else {
                    // A malformed or still-partial JSONL record is not content.
                    continue;
                };
                if let Some(message) = parser(&record, entry.parsed) {
                    entry.parsed += 1;
                    entry.messages.push(message);
                    if max_messages == 0 {
                        entry.messages.clear();
                    } else if entry.messages.len() > max_messages {
                        let excess = entry.messages.len() - max_messages;
                        entry.messages.drain(..excess);
                    }
                }
            }
        }
        Ok(entry.messages.clone())
    }

    pub fn clear(&mut self, file: Option<&Path>) {
        if let Some(file) = file {
            self.entries.remove(file);
        } else {
            self.entries.clear();
        }
    }
}

fn metadata_modified_ms(metadata: &Metadata) -> i128 {
    match metadata.modified() {
        Ok(modified) => match modified.duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => duration.as_millis() as i128,
            Err(error) => -(error.duration().as_millis() as i128),
        },
        Err(_) => 0,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalTranscriptQuery {
    pub terminal_id: String,
    pub cwd: String,
    pub started_at: String,
    pub native_session_id: Option<String>,
    pub agent_profile: Option<String>,
    #[serde(default)]
    pub reserved_session_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalTranscript {
    pub terminal_id: String,
    pub provider: SessionProvider,
    pub status: SessionStatus,
    pub session_binding: SessionBinding,
    pub messages: Vec<TranscriptMessage>,
    pub updated_at: String,
    pub stale: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
}

impl TerminalTranscript {
    fn empty(query: &TerminalTranscriptQuery, provider: SessionProvider) -> Self {
        Self {
            terminal_id: query.terminal_id.clone(),
            provider,
            status: SessionStatus::Pending,
            session_binding: SessionBinding::None,
            messages: Vec::new(),
            updated_at: Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            stale: false,
            reason_code: None,
        }
    }
}

pub struct TerminalTranscriptService {
    resolver: TerminalSessionFileResolver,
    parsers: TranscriptParserRegistry,
    cache: IncrementalTranscriptCache,
}

impl TerminalTranscriptService {
    pub fn new(claude_projects_root: PathBuf, codex_sessions_root: PathBuf) -> Self {
        Self {
            resolver: TerminalSessionFileResolver::new(claude_projects_root, codex_sessions_root),
            parsers: TranscriptParserRegistry,
            cache: IncrementalTranscriptCache::default(),
        }
    }

    pub fn with_agy_root(mut self, agy_root: PathBuf) -> Self {
        self.resolver = self.resolver.with_agy_root(agy_root);
        self
    }

    pub fn with_defaults() -> Self {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .unwrap_or_default();
        Self::new(home.join(".claude/projects"), home.join(".codex/sessions"))
            .with_agy_root(home.join(".gemini/antigravity-cli"))
    }

    pub fn resolve_session_file(&mut self, query: &TerminalTranscriptQuery) -> ResolvedSessionFile {
        let provider = provider_for(query.agent_profile.as_deref());
        self.resolver.resolve(&TerminalSessionDescriptor {
            terminal_id: query.terminal_id.clone(),
            cwd: query.cwd.clone(),
            started_at: query.started_at.clone(),
            native_session_id: query.native_session_id.clone(),
            provider,
            reserved_session_ids: query.reserved_session_ids.clone(),
        })
    }

    pub fn forget_binding(&mut self, terminal_id: &str) {
        self.resolver.forget(terminal_id);
    }

    pub fn get(&mut self, query: &TerminalTranscriptQuery) -> TerminalTranscript {
        self.get_with_rebind(query, |_| {})
    }

    pub fn get_with_rebind(
        &mut self,
        query: &TerminalTranscriptQuery,
        mut on_rebind: impl FnMut(&str),
    ) -> TerminalTranscript {
        let provider = provider_for(query.agent_profile.as_deref());
        let mut transcript = TerminalTranscript::empty(query, provider);
        if provider == SessionProvider::Unsupported {
            transcript.status = SessionStatus::Unsupported;
            transcript.reason_code = Some("provider_not_supported".to_owned());
            return transcript;
        }
        let resolved = self.resolve_session_file(query);
        transcript.session_binding = resolved.binding;
        transcript.status = resolved.status;
        if let Some(session_id) = resolved.rebound_session_id.as_deref() {
            on_rebind(session_id);
        }
        if resolved.status != SessionStatus::Ready {
            transcript.reason_code = resolved.reason_code;
            return transcript;
        }
        let Some(file) = resolved.file else {
            transcript.reason_code = resolved.reason_code;
            return transcript;
        };
        let parser = match self.parsers.get(provider) {
            Ok(parser) => parser,
            Err(_) => {
                transcript.status = SessionStatus::Error;
                transcript.reason_code = Some("transcript_read_failed".to_owned());
                return transcript;
            }
        };
        match self.cache.read(&file, parser) {
            Ok(raw) => {
                transcript.messages = if provider == SessionProvider::Codex {
                    raw.into_iter().fold(
                        Vec::new(),
                        |mut messages: Vec<TranscriptMessage>, message| {
                            let duplicate = messages.last().is_some_and(|previous| {
                                previous.role == message.role && previous.text == message.text
                            });
                            if !duplicate {
                                messages.push(message);
                            }
                            messages
                        },
                    )
                } else {
                    raw
                };
                transcript.status = if transcript.messages.is_empty() {
                    SessionStatus::Empty
                } else {
                    SessionStatus::Ready
                };
            }
            Err(_) => {
                transcript.status = SessionStatus::Error;
                transcript.reason_code = Some("transcript_read_failed".to_owned());
            }
        }
        transcript
    }
}

pub fn provider_for(profile: Option<&str>) -> SessionProvider {
    match profile {
        Some("codex") => SessionProvider::Codex,
        Some(profile) if profile.starts_with("codex-") => SessionProvider::Codex,
        Some("claude") => SessionProvider::Claude,
        Some(profile) if profile.starts_with("claude-") => SessionProvider::Claude,
        Some("agy") => SessionProvider::Agy,
        Some(profile) if profile.starts_with("agy-") => SessionProvider::Agy,
        _ => SessionProvider::Unsupported,
    }
}

#[cfg(test)]
#[path = "transcripts/transcripts_and_sessions.rs"]
mod transcripts_and_sessions;
