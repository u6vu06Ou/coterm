//! Durable, privacy-safe PTY handoff packets. Raw terminal input and prompts are
//! deliberately absent from this ledger.

use chrono::{DateTime, SecondsFormat, Utc};
use coterm_contracts::dto::{
    TerminalHandoffPacket, TerminalHandoffSource, TerminalHandoffSummarizerProfile,
};
use coterm_security::redact_egress_value;
use rusqlite::{OptionalExtension, Row, params};
use uuid::Uuid;

use crate::{Repository, Result, StorageError};

#[derive(Clone, Debug)]
pub struct TerminalHandoffLedgerInput {
    pub source_session_hash: String,
    pub idempotency_hash: String,
    pub request_fingerprint: String,
    pub packet: TerminalHandoffPacket,
    pub summarizer_profile: TerminalHandoffSummarizerProfile,
    pub input_bytes: u64,
    pub packet_bytes: u64,
    pub token_estimate: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalHandoffLedgerProvenance {
    pub source: TerminalHandoffSource,
    pub summarizer_profile: TerminalHandoffSummarizerProfile,
    pub input_bytes: u64,
    pub packet_bytes: u64,
    pub token_estimate: u64,
    pub created_at: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TerminalHandoffLedgerEntry {
    pub ledger_id: String,
    pub request_fingerprint: String,
    pub packet: TerminalHandoffPacket,
    pub provenance: TerminalHandoffLedgerProvenance,
}

struct TerminalHandoffRow {
    ledger_id: String,
    request_fingerprint: String,
    packet_json: String,
    source: String,
    summarizer_profile: String,
    input_bytes: i64,
    packet_bytes: i64,
    token_estimate: i64,
    created_at: String,
}

impl Repository {
    pub fn get_terminal_handoff(
        &self,
        source_session_hash: &str,
        idempotency_hash: &str,
    ) -> Result<Option<TerminalHandoffLedgerEntry>> {
        let row = self
            .database()
            .connection()
            .query_row(
                "SELECT id, request_fingerprint, packet_json, source_kind, summarizer_profile,
                        input_bytes, packet_bytes, token_estimate, created_at
                 FROM terminal_handoffs
                 WHERE source_session_hash = ?1 AND idempotency_key = ?2",
                params![source_session_hash, idempotency_hash],
                row_from_sql,
            )
            .optional()?;
        row.map(entry_from_row).transpose()
    }

    pub fn add_terminal_handoff(
        &mut self,
        input: TerminalHandoffLedgerInput,
    ) -> Result<Option<TerminalHandoffLedgerEntry>> {
        if input.token_estimate > 2_000 {
            return Err(StorageError::InvalidInput(
                "Terminal handoff token estimate exceeds its hard budget.",
            ));
        }
        let redacted = redact_egress_value(&serde_json::to_value(&input.packet)?);
        let packet: TerminalHandoffPacket = serde_json::from_value(redacted)?;
        validate_terminal_handoff_packet(&packet)?;
        let packet_json = serde_json::to_string(&packet)?;
        let packet_bytes = u64::try_from(packet_json.len())
            .map_err(|_| StorageError::InvalidInput("Terminal handoff is too large."))?;
        let id = Uuid::new_v4().to_string();
        let created_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let input_bytes = sqlite_unsigned(input.input_bytes)?;
        let stored_packet_bytes = sqlite_unsigned(packet_bytes)?;
        let token_estimate = sqlite_unsigned(input.token_estimate)?;
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "INSERT OR IGNORE INTO terminal_handoffs(
                    id, source_session_hash, idempotency_key, request_fingerprint,
                    packet_json, source_kind, summarizer_profile, input_bytes,
                    packet_bytes, token_estimate, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                params![
                    id,
                    input.source_session_hash,
                    input.idempotency_hash,
                    input.request_fingerprint,
                    packet_json,
                    source_text(packet.source),
                    input.summarizer_profile.as_str(),
                    input_bytes,
                    stored_packet_bytes,
                    token_estimate,
                    created_at,
                ],
            )?;
            Ok(())
        })?;
        self.get_terminal_handoff(&input.source_session_hash, &input.idempotency_hash)
    }
}

fn sqlite_unsigned(value: u64) -> Result<i64> {
    i64::try_from(value).map_err(|_| {
        StorageError::InvalidInput("Terminal handoff byte count exceeds SQLite range.")
    })
}

fn row_from_sql(row: &Row<'_>) -> rusqlite::Result<TerminalHandoffRow> {
    Ok(TerminalHandoffRow {
        ledger_id: row.get(0)?,
        request_fingerprint: row.get(1)?,
        packet_json: row.get(2)?,
        source: row.get(3)?,
        summarizer_profile: row.get(4)?,
        input_bytes: row.get(5)?,
        packet_bytes: row.get(6)?,
        token_estimate: row.get(7)?,
        created_at: row.get(8)?,
    })
}

fn entry_from_row(row: TerminalHandoffRow) -> Result<TerminalHandoffLedgerEntry> {
    let packet: TerminalHandoffPacket = serde_json::from_str(&row.packet_json)?;
    validate_terminal_handoff_packet(&packet)?;
    let source = source_from_text(&row.source)?;
    if packet.source != source {
        return Err(StorageError::InvalidInput(
            "Terminal handoff source column does not match its packet.",
        ));
    }
    let summarizer_profile = match row.summarizer_profile.as_str() {
        "claude-local-main" => TerminalHandoffSummarizerProfile::ClaudeLocalMain,
        "claude-local-long" => TerminalHandoffSummarizerProfile::ClaudeLocalLong,
        "deterministic" => TerminalHandoffSummarizerProfile::Deterministic,
        _ => {
            return Err(StorageError::InvalidInput(
                "Terminal handoff summarizer profile is invalid.",
            ));
        }
    };
    let nonnegative = |value: i64| {
        u64::try_from(value)
            .map_err(|_| StorageError::InvalidInput("Terminal handoff byte count is negative."))
    };
    let token_estimate = nonnegative(row.token_estimate)?;
    if token_estimate > 2_000 {
        return Err(StorageError::InvalidInput(
            "Terminal handoff token estimate exceeds its hard budget.",
        ));
    }
    Ok(TerminalHandoffLedgerEntry {
        ledger_id: row.ledger_id,
        request_fingerprint: row.request_fingerprint,
        packet,
        provenance: TerminalHandoffLedgerProvenance {
            source,
            summarizer_profile,
            input_bytes: nonnegative(row.input_bytes)?,
            packet_bytes: nonnegative(row.packet_bytes)?,
            token_estimate,
            created_at: row.created_at,
        },
    })
}

fn source_text(source: TerminalHandoffSource) -> &'static str {
    match source {
        TerminalHandoffSource::NativeTranscript => "native-transcript",
        TerminalHandoffSource::SanitizedScrollback => "sanitized-scrollback",
        TerminalHandoffSource::ScreenSnapshot => "screen-snapshot",
        TerminalHandoffSource::Mixed => "mixed",
    }
}

fn source_from_text(value: &str) -> Result<TerminalHandoffSource> {
    match value {
        "native-transcript" => Ok(TerminalHandoffSource::NativeTranscript),
        "sanitized-scrollback" => Ok(TerminalHandoffSource::SanitizedScrollback),
        "screen-snapshot" => Ok(TerminalHandoffSource::ScreenSnapshot),
        "mixed" => Ok(TerminalHandoffSource::Mixed),
        _ => Err(StorageError::InvalidInput(
            "Terminal handoff source is invalid.",
        )),
    }
}

pub fn validate_terminal_handoff_packet(packet: &TerminalHandoffPacket) -> Result<()> {
    let invalid = |message: &'static str| StorageError::InvalidInput(message);
    if packet.version != 1 {
        return Err(invalid("Terminal handoff version must be 1."));
    }
    if !(1..=80).contains(&packet.source_session_id.encode_utf16().count()) {
        return Err(invalid("Terminal handoff source reference is invalid."));
    }
    if !optional_utf16_len_between(packet.source_profile.as_deref(), 1, 80)
        || !optional_utf16_len_between(packet.project_id.as_deref(), 1, 80)
        || !valid_profile(&packet.target_profile)
    {
        return Err(invalid(
            "Terminal handoff profile or project reference is invalid.",
        ));
    }
    if packet
        .worktree
        .branch
        .as_deref()
        .is_some_and(|value| value.chars().count() > 200)
        || packet
            .worktree
            .head
            .as_deref()
            .is_some_and(|value| value.encode_utf16().count() > 80)
        || packet
            .worktree
            .diff_stat
            .as_deref()
            .is_some_and(|value| value.chars().count() > 600)
    {
        return Err(invalid(
            "Terminal handoff worktree metadata exceeds its limit.",
        ));
    }
    if packet.brief.chars().count() > 200 || packet.brief.trim().is_empty() {
        return Err(invalid("Terminal handoff brief is empty or too long."));
    }
    for values in [
        &packet.completed,
        &packet.changed_files,
        &packet.verification,
        &packet.pending,
        &packet.risks,
    ] {
        if values.len() > 12 || values.iter().any(|value| value.chars().count() > 280) {
            return Err(invalid("Terminal handoff list exceeds its schema limit."));
        }
    }
    if packet.next_action.chars().count() > 400
        || packet
            .state
            .matched_rule_id
            .as_deref()
            .is_some_and(|value| value.encode_utf16().count() > 64)
    {
        return Err(invalid(
            "Terminal handoff action or state exceeds its limit.",
        ));
    }
    if let Some(command) = &packet.last_command
        && (command.command.chars().count() > 500 || !valid_datetime(&command.ended_at))
    {
        return Err(invalid("Terminal handoff last command is invalid."));
    }
    if !valid_datetime(&packet.created_at) {
        return Err(invalid("Terminal handoff creation timestamp is invalid."));
    }
    Ok(())
}

fn optional_utf16_len_between(value: Option<&str>, minimum: usize, maximum: usize) -> bool {
    value.is_none_or(|value| {
        let length = value.encode_utf16().count();
        (minimum..=maximum).contains(&length)
    })
}

fn valid_profile(profile: &str) -> bool {
    let bytes = profile.as_bytes();
    (2..=41).contains(&bytes.len())
        && bytes[0].is_ascii_lowercase()
        && bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        })
}

fn valid_datetime(value: &str) -> bool {
    DateTime::parse_from_rfc3339(value).is_ok()
}
