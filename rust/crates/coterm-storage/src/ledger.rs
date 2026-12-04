use std::collections::BTreeMap;

use chrono::{Duration, SecondsFormat, Utc};
use coterm_contracts::dto::EventType;
use coterm_security::{redact_egress, redact_egress_value};
use rusqlite::{Connection, Row, params};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::{Repository, Result, StorageError};

pub const CONVERSATION_SUMMARY_EVENT_WINDOW: u32 = 200;
pub const CONVERSATION_SUMMARY_TEXT_LIMIT: u32 = 20_000;
pub const TERMINAL_EVENTS_MAX_ROWS: u64 = 50_000;
pub const TERMINAL_EVENTS_MAX_PAYLOAD_BYTES: u64 = 50 * 1024 * 1024;
const OVERFLOW_CHECK_EVERY_APPENDS: u32 = 256;
const TERMINAL_SUMMARY_LIMIT: usize = 1_000;
const TERMINAL_PAYLOAD_JSON_LIMIT: usize = 24_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum TerminalEventType {
    #[serde(rename = "terminal.session.started")]
    SessionStarted,
    #[serde(rename = "terminal.output")]
    Output,
    #[serde(rename = "terminal.session.closed")]
    SessionClosed,
    #[serde(rename = "terminal.command.finished")]
    CommandFinished,
}

impl TerminalEventType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionStarted => "terminal.session.started",
            Self::Output => "terminal.output",
            Self::SessionClosed => "terminal.session.closed",
            Self::CommandFinished => "terminal.command.finished",
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AppendTerminalEventInput {
    pub project_id: String,
    pub terminal_id: String,
    pub event_type: TerminalEventType,
    pub summary: String,
    pub payload: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct TerminalLedgerEvent {
    pub id: String,
    pub project_id: String,
    pub terminal_id: String,
    pub event_type: TerminalEventType,
    pub created_at: String,
    pub sequence: u64,
    pub summary: String,
    pub payload: Map<String, Value>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConversationSummaryEvent {
    pub sequence: u64,
    pub event_type: EventType,
    pub text: String,
    pub original_length: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ConversationSummaryEvents {
    pub events: Vec<ConversationSummaryEvent>,
    pub omitted: bool,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneOldDataResult {
    pub deleted_events: u64,
    pub deleted_terminal_events: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TerminalEventCaps {
    pub max_rows: u64,
    pub max_payload_bytes: u64,
}

impl Default for TerminalEventCaps {
    fn default() -> Self {
        Self {
            max_rows: TERMINAL_EVENTS_MAX_ROWS,
            max_payload_bytes: TERMINAL_EVENTS_MAX_PAYLOAD_BYTES,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PruneOverflowResult {
    pub deleted: u64,
    pub remaining_rows: u64,
    pub remaining_payload_bytes: u64,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TerminalEventCounters {
    rows: i64,
    payload_bytes: i64,
}

impl Repository {
    pub fn append_terminal_event(
        &mut self,
        input: AppendTerminalEventInput,
    ) -> Result<TerminalLedgerEvent> {
        let event = self.database_mut().transaction(|transaction| {
            let next_sequence = transaction.query_row(
                "SELECT COALESCE(MAX(sequence), -1) + 1 FROM terminal_events
                 WHERE terminal_id = ?1",
                [&input.terminal_id],
                |row| row.get::<_, i64>(0),
            )?;
            let event = TerminalLedgerEvent {
                id: Uuid::new_v4().to_string(),
                project_id: input.project_id,
                terminal_id: input.terminal_id,
                event_type: input.event_type,
                created_at: now(),
                sequence: u64::try_from(next_sequence).map_err(|_| {
                    StorageError::InvalidInput("Terminal event sequence is invalid.")
                })?,
                summary: utf16_prefix(&redact_egress(&input.summary), TERMINAL_SUMMARY_LIMIT),
                payload: sanitize_terminal_payload(&input.payload),
            };
            transaction.execute(
                "INSERT INTO terminal_events(
                    id, project_id, terminal_id, type, created_at, sequence, summary, payload_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params![
                    event.id,
                    event.project_id,
                    event.terminal_id,
                    event.event_type.as_str(),
                    event.created_at,
                    event.sequence,
                    event.summary,
                    Value::Object(event.payload.clone()).to_string(),
                ],
            )?;
            Ok(event)
        })?;

        self.appends_since_overflow_check += 1;
        if self.appends_since_overflow_check >= OVERFLOW_CHECK_EVERY_APPENDS {
            self.appends_since_overflow_check = 0;
            // Like the TypeScript repository, this is post-commit maintenance:
            // an error here does not roll back the event returned by the insert.
            self.prune_terminal_events_overflow("append", TerminalEventCaps::default())?;
        }
        self.mark_search_index_dirty();
        Ok(event)
    }

    pub fn list_recent_terminal_events(
        &self,
        project_id: &str,
        limit: u32,
    ) -> Result<Vec<TerminalLedgerEvent>> {
        let connection = self.database().connection();
        let mut statement = connection.prepare(
            "SELECT * FROM terminal_events WHERE project_id = ?1
             ORDER BY created_at DESC LIMIT ?2",
        )?;
        let mut events = statement
            .query_map(params![project_id, limit], terminal_event_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        events.reverse();
        Ok(events)
    }

    pub fn list_running_conversation_ids(&self) -> Result<Vec<String>> {
        let connection = self.database().connection();
        let mut statement = connection.prepare(
            "SELECT DISTINCT conversation_id FROM turns
             WHERE status = 'running' ORDER BY started_at DESC",
        )?;
        Ok(statement
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Return the latest 20 error summaries with exported secrets/PII removed.
    pub fn list_recent_errors(&self) -> Result<Vec<String>> {
        let rows = self
            .database()
            .connection()
            .prepare(
                "SELECT summary, payload_json FROM events
                 WHERE type = 'error' ORDER BY created_at DESC LIMIT 20",
            )?
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows
            .into_iter()
            .map(|(summary, payload_json)| {
                let payload =
                    serde_json::from_str::<Map<String, Value>>(&payload_json).unwrap_or_default();
                let message = payload
                    .get("message")
                    .and_then(Value::as_str)
                    .map_or_else(String::new, |message| format!(": {message}"));
                utf16_prefix(&redact_egress(&format!("{summary}{message}")), 500)
            })
            .collect())
    }

    pub fn recover_interrupted_runs(&mut self) -> Result<()> {
        self.database_mut().transaction(|transaction| {
            let timestamp = now();
            transaction.execute(
                "UPDATE turns SET status = 'failed', completed_at = ?1
                 WHERE status = 'running'",
                [&timestamp],
            )?;
            transaction.execute(
                "UPDATE provider_sessions SET status = 'failed', updated_at = ?1
                 WHERE status = 'running'",
                [&timestamp],
            )?;
            transaction.execute(
                "UPDATE turn_groups SET status = 'failed', completed_at = ?1
                 WHERE status IN ('queued', 'querying', 'reviewing', 'synthesizing')",
                [&timestamp],
            )?;
            Ok(())
        })
    }

    pub fn prune_old_data(&mut self, days: u32) -> Result<PruneOldDataResult> {
        let cutoff = (Utc::now() - Duration::days(i64::from(days)))
            .to_rfc3339_opts(SecondsFormat::Millis, true);
        let result = self.database_mut().transaction(|transaction| {
            let deleted_events = count_old_events(transaction, "events", &cutoff)?;
            let deleted_terminal_events =
                count_old_events(transaction, "terminal_events", &cutoff)?;
            transaction.execute("DELETE FROM events WHERE created_at < ?1", [&cutoff])?;
            transaction.execute(
                "DELETE FROM terminal_events WHERE created_at < ?1",
                [&cutoff],
            )?;
            Ok(PruneOldDataResult {
                deleted_events,
                deleted_terminal_events,
            })
        });
        if result.is_ok() {
            self.mark_search_index_dirty();
        }
        result
    }

    pub fn prune_terminal_events_overflow(
        &mut self,
        _trigger: &str,
        caps: TerminalEventCaps,
    ) -> Result<PruneOverflowResult> {
        let max_rows = i64::try_from(caps.max_rows)
            .map_err(|_| StorageError::InvalidInput("Terminal event row cap is invalid."))?;
        let max_payload_bytes = i64::try_from(caps.max_payload_bytes)
            .map_err(|_| StorageError::InvalidInput("Terminal event payload cap is invalid."))?;
        let current = terminal_event_counters(self.database().connection())?;
        if current.rows <= max_rows && current.payload_bytes <= max_payload_bytes {
            return Ok(overflow_result(0, current));
        }

        let result = self.database_mut().transaction(|transaction| {
            let before = terminal_event_counters(transaction)?;
            if before.rows > max_rows {
                transaction.execute(
                    "DELETE FROM terminal_events WHERE rowid IN (
                       SELECT rowid FROM terminal_events
                       ORDER BY created_at ASC, rowid ASC LIMIT ?1
                     )",
                    [before.rows - max_rows],
                )?;
            }
            if before.payload_bytes > max_payload_bytes {
                transaction.execute(
                    "DELETE FROM terminal_events WHERE rowid IN (
                       SELECT rowid FROM (
                         SELECT rowid, COALESCE(SUM(LENGTH(payload_json)) OVER (
                           ORDER BY created_at DESC, rowid DESC
                           ROWS BETWEEN UNBOUNDED PRECEDING AND 1 PRECEDING
                         ), 0) AS prior_bytes
                         FROM terminal_events
                       ) WHERE prior_bytes >= ?1
                     )",
                    [max_payload_bytes],
                )?;
            }
            let after = terminal_event_counters(transaction)?;
            let deleted = u64::try_from(before.rows - after.rows)
                .map_err(|_| StorageError::InvalidInput("Terminal prune count is invalid."))?;
            Ok(overflow_result(deleted, after))
        });
        if result.is_ok() {
            self.mark_search_index_dirty();
        }
        result
    }

    /// Startup-only reclamation after a large prune. Never call from an active transaction.
    pub fn vacuum_after_prune(&self) -> Result<()> {
        let connection = self.database().connection();
        connection.execute_batch("VACUUM;")?;
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    pub fn list_conversation_summary_events(
        &self,
        conversation_id: &str,
    ) -> Result<ConversationSummaryEvents> {
        let connection = self.database().connection();
        let mut selected = BTreeMap::new();
        for ascending in [true, false] {
            for event in query_summary_events(connection, conversation_id, ascending)? {
                selected.insert(event.sequence, event);
            }
        }
        let total = connection.query_row(
            "SELECT COUNT(*) FROM events
             WHERE conversation_id = ?1
               AND type IN ('user.message', 'assistant.final')
               AND typeof(json_extract(payload_json, '$.text')) = 'text'",
            [conversation_id],
            |row| row.get::<_, i64>(0),
        )?;
        let omitted = u64::try_from(total).unwrap_or(u64::MAX) > selected.len() as u64
            || selected
                .values()
                .any(|event| event.original_length > u64::from(CONVERSATION_SUMMARY_TEXT_LIMIT));
        Ok(ConversationSummaryEvents {
            events: selected.into_values().collect(),
            omitted,
        })
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn sanitize_terminal_payload(payload: &Map<String, Value>) -> Map<String, Value> {
    let redacted = redact_egress_value(&Value::Object(payload.clone()));
    let serialized = redacted.to_string();
    if serialized.encode_utf16().count() <= TERMINAL_PAYLOAD_JSON_LIMIT {
        return redacted.as_object().cloned().unwrap_or_default();
    }
    Map::from_iter([
        (
            "text".to_owned(),
            Value::String(utf16_prefix(&serialized, TERMINAL_PAYLOAD_JSON_LIMIT)),
        ),
        ("truncated".to_owned(), Value::Bool(true)),
    ])
}

/// Keep complete Unicode scalar values while respecting JavaScript's UTF-16 cap.
/// Rust strings cannot represent the lone surrogate produced by a JS slice that
/// splits a surrogate pair, so that boundary case keeps the preceding character.
fn utf16_prefix(text: &str, limit: usize) -> String {
    if text.encode_utf16().count() <= limit {
        return text.to_owned();
    }
    let mut units = 0;
    let mut end = 0;
    for (index, character) in text.char_indices() {
        let next = units + character.len_utf16();
        if next > limit {
            break;
        }
        units = next;
        end = index + character.len_utf8();
    }
    text[..end].to_owned()
}

fn terminal_event_from_row(row: &Row<'_>) -> rusqlite::Result<TerminalLedgerEvent> {
    let payload_text = row.get::<_, String>("payload_json")?;
    let payload = serde_json::from_str::<Value>(&payload_text)
        .ok()
        .and_then(|value| value.as_object().cloned())
        .unwrap_or_default();
    let sequence = row.get::<_, i64>("sequence")?;
    Ok(TerminalLedgerEvent {
        id: row.get("id")?,
        project_id: row.get("project_id")?,
        terminal_id: row.get("terminal_id")?,
        event_type: serde_json::from_value(Value::String(row.get("type")?))
            .map_err(|_| invalid_column("type"))?,
        created_at: row.get("created_at")?,
        sequence: u64::try_from(sequence).map_err(|_| invalid_column("sequence"))?,
        summary: row.get("summary")?,
        payload,
    })
}

fn count_old_events(connection: &Connection, table: &str, cutoff: &str) -> Result<u64> {
    // The two table names are fixed callers above, never renderer-supplied SQL.
    let count = connection.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE created_at < ?1"),
        [cutoff],
        |row| row.get::<_, i64>(0),
    )?;
    u64::try_from(count).map_err(|_| StorageError::InvalidInput("Prune count is invalid."))
}

fn terminal_event_counters(connection: &Connection) -> Result<TerminalEventCounters> {
    let mut statement = connection.prepare(
        "SELECT key, value FROM storage_counters
         WHERE key IN ('terminal_events.rows', 'terminal_events.payload_bytes')",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut counters = TerminalEventCounters::default();
    for (key, value) in rows {
        match key.as_str() {
            "terminal_events.rows" => counters.rows = value,
            "terminal_events.payload_bytes" => counters.payload_bytes = value,
            _ => {}
        }
    }
    Ok(counters)
}

fn overflow_result(deleted: u64, counters: TerminalEventCounters) -> PruneOverflowResult {
    PruneOverflowResult {
        deleted,
        remaining_rows: u64::try_from(counters.rows).unwrap_or(0),
        remaining_payload_bytes: u64::try_from(counters.payload_bytes).unwrap_or(0),
    }
}

fn query_summary_events(
    connection: &Connection,
    conversation_id: &str,
    ascending: bool,
) -> Result<Vec<ConversationSummaryEvent>> {
    let sql = if ascending {
        "SELECT sequence, type,
                substr(json_extract(payload_json, '$.text'), 1, ?2) AS text,
                length(json_extract(payload_json, '$.text')) AS original_length
         FROM events WHERE conversation_id = ?1
           AND type IN ('user.message', 'assistant.final')
           AND typeof(json_extract(payload_json, '$.text')) = 'text'
         ORDER BY sequence ASC LIMIT ?3"
    } else {
        "SELECT sequence, type,
                substr(json_extract(payload_json, '$.text'), 1, ?2) AS text,
                length(json_extract(payload_json, '$.text')) AS original_length
         FROM events WHERE conversation_id = ?1
           AND type IN ('user.message', 'assistant.final')
           AND typeof(json_extract(payload_json, '$.text')) = 'text'
         ORDER BY sequence DESC LIMIT ?3"
    };
    let mut statement = connection.prepare(sql)?;
    Ok(statement
        .query_map(
            params![
                conversation_id,
                CONVERSATION_SUMMARY_TEXT_LIMIT,
                CONVERSATION_SUMMARY_EVENT_WINDOW
            ],
            |row| {
                let sequence = row.get::<_, i64>(0)?;
                let original_length = row.get::<_, i64>(3)?;
                Ok(ConversationSummaryEvent {
                    sequence: u64::try_from(sequence).map_err(|_| invalid_column("sequence"))?,
                    event_type: serde_json::from_value(Value::String(row.get(1)?))
                        .map_err(|_| invalid_column("type"))?,
                    text: row.get(2)?,
                    original_length: u64::try_from(original_length)
                        .map_err(|_| invalid_column("original_length"))?,
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn invalid_column(column: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(0, column.to_owned(), rusqlite::types::Type::Text)
}
