use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use coterm_contracts::dto::{GlobalSearchKind, GlobalSearchResult};
use coterm_security::redact_egress;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row, params, params_from_iter};
use serde_json::Value;

use crate::{Repository, Result, StorageError};

const SCHEMA_VERSION: i64 = 1;
const SEARCH_CANDIDATE_LIMIT: u32 = 200;
const INTER_BATCH_YIELD: Duration = Duration::from_millis(3);
const MUTATION_DEBOUNCE: Duration = Duration::from_millis(500);
const RETRY_DEBOUNCE: Duration = Duration::from_millis(250);
const SYNC_BATCH_SIZE: i64 = 1_000;

/// Terminal payloads can be megabytes of PTY output; indexed bodies stay bounded.
pub const MAX_SEARCH_BODY_CHARS: usize = 8_192;
/// A larger sidecar is runaway accumulation rather than a useful disposable cache.
pub const MAX_SEARCH_INDEX_BYTES: u64 = 2 * 1024 * 1024 * 1024;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SearchIndexStatus {
    pub syncing: bool,
    pub dirty: bool,
}

#[derive(Clone, Debug)]
struct LedgerSearchDoc {
    kind: GlobalSearchKind,
    id: String,
    project_id: Option<String>,
    conversation_id: Option<String>,
    terminal_id: Option<String>,
    title: String,
    body: String,
}

#[derive(Clone, Debug)]
struct LedgerSearchHit {
    doc: LedgerSearchDoc,
}

/// Disposable FTS5 sidecar. The canonical ledger remains the source of truth.
struct LedgerSearchIndex {
    connection: Connection,
}

impl LedgerSearchIndex {
    fn open(path: &Path) -> Result<Self> {
        match Self::connect(path) {
            Ok(connection) => Ok(Self { connection }),
            Err(error) if is_malformed_database(&error) => {
                delete_db_files(path)?;
                Self::connect(path).map(|connection| Self { connection })
            }
            Err(error) => Err(error),
        }
    }

    fn connect(path: &Path) -> Result<Connection> {
        let connection = Connection::open(path)?;
        configure_index_connection(&connection)?;
        let version =
            connection.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
        if version < SCHEMA_VERSION {
            drop(connection);
            delete_db_files(path)?;
            let fresh = Connection::open(path)?;
            configure_index_connection(&fresh)?;
            create_schema(&fresh)?;
            fresh.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            return Ok(fresh);
        }
        create_schema(&connection)?;
        Ok(connection)
    }

    fn close(self) -> Result<()> {
        self.connection
            .close()
            .map_err(|(_connection, error)| StorageError::Sqlite(error))
    }

    fn begin_batch(&self) -> Result<()> {
        self.connection.execute_batch("BEGIN")?;
        Ok(())
    }

    fn end_batch(&self, commit: bool) -> Result<()> {
        self.connection
            .execute_batch(if commit { "COMMIT" } else { "ROLLBACK" })?;
        Ok(())
    }

    fn signature(&self, source: &str) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT signature FROM idx_meta WHERE source = ?1",
                [source],
                |row| row.get(0),
            )
            .optional()
            .map_err(Into::into)
    }

    fn set_signature(&self, source: &str, signature: &str) -> Result<()> {
        self.connection.execute(
            "INSERT OR REPLACE INTO idx_meta(source, signature) VALUES (?1, ?2)",
            params![source, signature],
        )?;
        Ok(())
    }

    fn is_indexed(&self, source: &str, source_rowid: i64, entity_id: &str) -> Result<bool> {
        let indexed = self
            .connection
            .query_row(
                "SELECT entity_id FROM idx_state WHERE source = ?1 AND source_rowid = ?2",
                params![source, source_rowid],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        Ok(indexed.as_deref() == Some(entity_id))
    }

    fn upsert(&self, source: &str, source_rowid: i64, doc: &LedgerSearchDoc) -> Result<()> {
        let kind = doc.kind.as_str();
        let existing = self
            .connection
            .query_row(
                "SELECT entity_id FROM idx_state WHERE source = ?1 AND source_rowid = ?2",
                params![source, source_rowid],
                |row| row.get::<_, String>(0),
            )
            .optional()?;
        if let Some(existing) = existing.filter(|existing| existing != &doc.id) {
            self.connection.execute(
                "DELETE FROM docs WHERE kind = ?1 AND entity_id = ?2",
                params![kind, existing],
            )?;
        }
        let body = utf16_prefix(&doc.body, MAX_SEARCH_BODY_CHARS);
        self.connection.execute(
            "INSERT INTO docs(kind, entity_id, project_id, conversation_id, terminal_id, title, body)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                kind,
                doc.id,
                doc.project_id,
                doc.conversation_id,
                doc.terminal_id,
                doc.title,
                body,
            ],
        )?;
        self.connection.execute(
            "INSERT OR REPLACE INTO idx_state(source, source_rowid, entity_id) VALUES (?1, ?2, ?3)",
            params![source, source_rowid, doc.id],
        )?;
        Ok(())
    }

    fn reset_source(&self, source: &str) -> Result<()> {
        self.connection
            .execute("DELETE FROM docs WHERE kind = ?1", [source])?;
        self.connection
            .execute("DELETE FROM idx_state WHERE source = ?1", [source])?;
        Ok(())
    }

    fn search(&self, terms: &[String], max_rows: u32) -> Result<Vec<LedgerSearchHit>> {
        let sql;
        let rows = if terms.iter().all(|term| term.chars().count() >= 3) {
            let query = terms
                .iter()
                .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" ");
            let mut statement = self.connection.prepare(
                "SELECT kind, entity_id, project_id, conversation_id, terminal_id, title, body
                 FROM docs WHERE docs MATCH ?1 ORDER BY rank LIMIT ?2",
            )?;
            let rows = statement.query_map(params![query, max_rows], search_hit_from_row)?;
            collect_search_hits(rows)?
        } else {
            let where_clause = (1..=terms.len())
                .map(|index| format!("body LIKE ?{index} ESCAPE '\\'"))
                .collect::<Vec<_>>()
                .join(" AND ");
            sql = format!(
                "SELECT kind, entity_id, project_id, conversation_id, terminal_id, title, body
                 FROM docs WHERE {where_clause} LIMIT ?{}",
                terms.len() + 1
            );
            let mut statement = self.connection.prepare(&sql)?;
            let mut values = terms
                .iter()
                .map(|term| format!("%{}%", escape_like(term)))
                .map(rusqlite::types::Value::Text)
                .collect::<Vec<_>>();
            values.push(rusqlite::types::Value::Integer(i64::from(max_rows)));
            let rows = statement.query_map(params_from_iter(values), search_hit_from_row)?;
            collect_search_hits(rows)?
        };
        Ok(rows)
    }
}

fn collect_search_hits(
    rows: rusqlite::MappedRows<'_, impl FnMut(&Row<'_>) -> rusqlite::Result<LedgerSearchHit>>,
) -> rusqlite::Result<Vec<LedgerSearchHit>> {
    rows.collect()
}

fn search_hit_from_row(row: &Row<'_>) -> rusqlite::Result<LedgerSearchHit> {
    let kind = row.get::<_, String>(0)?;
    Ok(LedgerSearchHit {
        doc: LedgerSearchDoc {
            kind: GlobalSearchKind::from_storage(&kind).ok_or_else(|| {
                rusqlite::Error::FromSqlConversionFailure(
                    0,
                    rusqlite::types::Type::Text,
                    format!("unknown ledger search kind: {kind}").into(),
                )
            })?,
            id: row.get(1)?,
            project_id: row.get(2)?,
            conversation_id: row.get(3)?,
            terminal_id: row.get(4)?,
            title: row.get(5)?,
            body: row.get(6)?,
        },
    })
}

fn configure_index_connection(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA busy_timeout = 5000;
         PRAGMA synchronous = NORMAL;",
    )?;
    Ok(())
}

fn create_schema(connection: &Connection) -> Result<()> {
    connection.execute_batch(
        "CREATE VIRTUAL TABLE IF NOT EXISTS docs USING fts5(
           kind UNINDEXED, entity_id UNINDEXED, project_id UNINDEXED,
           conversation_id UNINDEXED, terminal_id UNINDEXED, title, body,
           tokenize='trigram'
         );
         CREATE TABLE IF NOT EXISTS idx_state(
           source TEXT NOT NULL, source_rowid INTEGER NOT NULL, entity_id TEXT NOT NULL,
           PRIMARY KEY(source, source_rowid)
         );
         CREATE TABLE IF NOT EXISTS idx_meta(
           source TEXT PRIMARY KEY, signature TEXT NOT NULL
         );",
    )?;
    Ok(())
}

fn is_malformed_database(error: &StorageError) -> bool {
    let message = error.to_string().to_lowercase();
    message.contains("malformed")
        || message.contains("not a database")
        || message.contains("database disk image")
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn delete_db_files(path: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        let path = path_with_suffix(path, suffix);
        match fs::remove_file(path) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(())
}

fn drop_search_index_if_oversized(path: &Path) -> Result<()> {
    drop_search_index_if_oversized_with_budget(path, MAX_SEARCH_INDEX_BYTES)
}

fn drop_search_index_if_oversized_with_budget(path: &Path, maximum: u64) -> Result<()> {
    let Ok(metadata) = fs::metadata(path) else {
        return Ok(());
    };
    if metadata.len() > maximum {
        delete_db_files(path)?;
    }
    Ok(())
}

fn sync_ledger_search_index(database_path: &Path, index_path: &Path) -> Result<Duration> {
    drop_search_index_if_oversized(index_path)?;
    let started_at = Instant::now();
    let database = Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    database.pragma_update(None, "busy_timeout", 5_000)?;
    let index = LedgerSearchIndex::open(index_path)?;
    let result = sync_search_index(&database, &index);
    let close_result = index.close();
    result?;
    close_result?;
    Ok(started_at.elapsed())
}

fn sync_search_index(database: &Connection, index: &LedgerSearchIndex) -> Result<()> {
    index.begin_batch()?;
    let result = sync_search_index_batch(database, index);
    index.end_batch(result.is_ok())?;
    result
}

fn sync_search_index_batch(database: &Connection, index: &LedgerSearchIndex) -> Result<()> {
    index.reset_source("project")?;
    let mut statement = database
        .prepare("SELECT rowid, id, name, workspace_path FROM projects WHERE archived = 0")?;
    let rows = statement.query_map([], |row| {
        let id = row.get::<_, String>(1)?;
        let name = row.get::<_, String>(2)?;
        let workspace_path = row.get::<_, String>(3)?;
        Ok((
            row.get::<_, i64>(0)?,
            LedgerSearchDoc {
                kind: GlobalSearchKind::Project,
                id: id.clone(),
                project_id: Some(id),
                conversation_id: None,
                terminal_id: None,
                title: name.clone(),
                body: format!("{name} {workspace_path}"),
            },
        ))
    })?;
    for row in rows {
        let (rowid, doc) = row?;
        index.upsert("project", rowid, &doc)?;
    }

    index.reset_source("conversation")?;
    let mut statement = database.prepare(
        "SELECT c.rowid, c.id, c.project_id, c.name, c.summary_json
         FROM conversations c JOIN projects p ON p.id = c.project_id
         WHERE c.archived = 0 AND p.archived = 0",
    )?;
    let rows = statement.query_map([], |row| {
        let id = row.get::<_, String>(1)?;
        let project_id = row.get::<_, String>(2)?;
        let name = row.get::<_, String>(3)?;
        let summary = row
            .get::<_, Option<String>>(4)?
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .filter(Value::is_object);
        let summary_text = |field| {
            summary
                .as_ref()
                .and_then(|value| value.get(field))
                .and_then(Value::as_str)
                .unwrap_or("")
        };
        Ok((
            row.get::<_, i64>(0)?,
            LedgerSearchDoc {
                kind: GlobalSearchKind::Conversation,
                id: id.clone(),
                project_id: Some(project_id),
                conversation_id: Some(id),
                terminal_id: None,
                title: name.clone(),
                body: format!(
                    "{name} {} {}",
                    summary_text("brief"),
                    summary_text("recentSummary")
                ),
            },
        ))
    })?;
    for row in rows {
        let (rowid, doc) = row?;
        index.upsert("conversation", rowid, &doc)?;
    }

    sync_rows(
        database,
        index,
        "event",
        "SELECT MAX(rowid), COUNT(*) FROM events",
        "SELECT e.rowid, e.id, c.project_id, e.conversation_id, e.type, e.summary, e.payload_json
         FROM events e JOIN conversations c ON c.id = e.conversation_id
         WHERE e.rowid > ?1 ORDER BY e.rowid LIMIT ?2",
        |row| {
            let project_id = row.get(2)?;
            let conversation_id = row.get(3)?;
            let title = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let summary = row.get::<_, Option<String>>(5)?.unwrap_or_default();
            let payload = row.get::<_, Option<String>>(6)?.unwrap_or_default();
            Ok(LedgerSearchDoc {
                kind: GlobalSearchKind::Event,
                id: row.get(1)?,
                project_id: Some(project_id),
                conversation_id: Some(conversation_id),
                terminal_id: None,
                title,
                body: format!("{summary} {payload}"),
            })
        },
    )?;
    sync_rows(
        database,
        index,
        "terminal",
        "SELECT MAX(rowid), COUNT(*) FROM terminal_events",
        "SELECT rowid, id, project_id, terminal_id, type, summary, payload_json
         FROM terminal_events WHERE rowid > ?1 ORDER BY rowid LIMIT ?2",
        |row| {
            let title = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let summary = row.get::<_, Option<String>>(5)?.unwrap_or_default();
            let payload = row.get::<_, Option<String>>(6)?.unwrap_or_default();
            Ok(LedgerSearchDoc {
                kind: GlobalSearchKind::Terminal,
                id: row.get(1)?,
                project_id: row.get(2)?,
                conversation_id: None,
                terminal_id: row.get(3)?,
                title,
                body: format!("{summary} {payload}"),
            })
        },
    )?;
    sync_rows(
        database,
        index,
        "handoff",
        "SELECT MAX(rowid), COUNT(*) FROM handoffs",
        "SELECT h.rowid, h.id, c.project_id, h.conversation_id,
                h.source_profile, h.target_profile, h.packet_json
         FROM handoffs h JOIN conversations c ON c.id = h.conversation_id
         WHERE h.rowid > ?1 ORDER BY h.rowid LIMIT ?2",
        |row| {
            let source = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let target = row.get::<_, Option<String>>(5)?.unwrap_or_default();
            let packet = row.get::<_, Option<String>>(6)?.unwrap_or_default();
            Ok(LedgerSearchDoc {
                kind: GlobalSearchKind::Handoff,
                id: row.get(1)?,
                project_id: row.get(2)?,
                conversation_id: row.get(3)?,
                terminal_id: None,
                title: format!("{source} -> {target}"),
                body: packet,
            })
        },
    )?;
    sync_rows(
        database,
        index,
        "artifact",
        "SELECT MAX(rowid), COUNT(*) FROM attachments",
        "SELECT a.rowid, a.id, c.project_id, a.conversation_id,
                a.name, a.local_path, a.mime_type
         FROM attachments a JOIN conversations c ON c.id = a.conversation_id
         WHERE a.rowid > ?1 ORDER BY a.rowid LIMIT ?2",
        |row| {
            let name = row.get::<_, Option<String>>(4)?.unwrap_or_default();
            let path = row.get::<_, Option<String>>(5)?.unwrap_or_default();
            let mime = row.get::<_, Option<String>>(6)?.unwrap_or_default();
            Ok(LedgerSearchDoc {
                kind: GlobalSearchKind::Artifact,
                id: row.get(1)?,
                project_id: row.get(2)?,
                conversation_id: row.get(3)?,
                terminal_id: None,
                title: name.clone(),
                body: format!("{name} {path} {mime}"),
            })
        },
    )?;
    Ok(())
}

fn sync_rows(
    database: &Connection,
    index: &LedgerSearchIndex,
    source: &str,
    count_sql: &str,
    fetch_sql: &str,
    to_doc: impl Fn(&Row<'_>) -> rusqlite::Result<LedgerSearchDoc>,
) -> Result<()> {
    let (max_rowid, count) = database.query_row(count_sql, [], |row| {
        Ok((
            row.get::<_, Option<i64>>(0)?.unwrap_or(0),
            row.get::<_, i64>(1)?,
        ))
    })?;
    let signature = format!("{max_rowid}:{count}");
    if index.signature(source)?.as_deref() == Some(&signature) {
        return Ok(());
    }
    let mut cursor = 0;
    loop {
        let mut statement = database.prepare(fetch_sql)?;
        let rows = statement.query_map(params![cursor, SYNC_BATCH_SIZE], |row| {
            Ok((row.get::<_, i64>(0)?, to_doc(row)?))
        })?;
        let mut row_count = 0;
        for row in rows {
            let (rowid, doc) = row?;
            if !index.is_indexed(source, rowid, &doc.id)? {
                index.upsert(source, rowid, &doc)?;
            }
            cursor = rowid;
            row_count += 1;
        }
        if row_count < SYNC_BATCH_SIZE {
            break;
        }
        thread::sleep(INTER_BATCH_YIELD);
    }
    index.set_signature(source, &signature)?;
    Ok(())
}

fn escape_like(term: &str) -> String {
    term.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn utf16_prefix(value: &str, maximum: usize) -> String {
    let mut units = 0;
    value
        .chars()
        .take_while(|character| {
            units += character.len_utf16();
            units <= maximum
        })
        .collect()
}

fn snippet(text: &str, term: &str) -> String {
    let compact = redact_egress(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let lowercase = compact.to_lowercase();
    let index = lowercase.find(&term.to_lowercase());
    let start = index.map_or(0, |index| {
        compact[..index].encode_utf16().count().saturating_sub(80)
    });
    utf16_slice(&compact, start, 220)
}

fn utf16_slice(value: &str, start: usize, length: usize) -> String {
    let mut position = 0;
    value
        .chars()
        .skip_while(|character| {
            if position >= start {
                return false;
            }
            position += character.len_utf16();
            true
        })
        .scan(0, |units, character| {
            *units += character.len_utf16();
            (*units <= length).then_some(character)
        })
        .collect()
}

#[derive(Debug)]
struct SearchState {
    closed: bool,
    build_enabled: Option<bool>,
    sync_enabled: bool,
    dirty: bool,
    generation: u64,
    scheduled: Option<Instant>,
    running_generation: Option<u64>,
}

impl Default for SearchState {
    fn default() -> Self {
        Self {
            closed: false,
            build_enabled: None,
            sync_enabled: false,
            dirty: true,
            generation: 0,
            scheduled: None,
            running_generation: None,
        }
    }
}

impl SearchState {
    fn status(&self) -> SearchIndexStatus {
        SearchIndexStatus {
            syncing: self.scheduled.is_some() || self.running_generation.is_some(),
            dirty: self.dirty,
        }
    }

    fn retry_deadline(&mut self, started_generation: u64, sync_succeeded: bool) -> Option<Instant> {
        debug_assert_eq!(self.running_generation, Some(started_generation));
        self.running_generation = None;
        if self.generation != started_generation {
            self.dirty = true;
        }
        if !sync_succeeded && !self.closed && self.build_enabled.unwrap_or(true) {
            self.dirty = true;
            self.generation = self.generation.wrapping_add(1);
        }
        (self.dirty && !self.closed && self.sync_enabled && self.build_enabled.unwrap_or(true))
            .then(|| {
                let deadline = Instant::now() + RETRY_DEBOUNCE;
                self.scheduled = Some(deadline);
                deadline
            })
    }
}

struct Worker {
    sender: Sender<WorkerCommand>,
    join: JoinHandle<()>,
}

enum WorkerCommand {
    Schedule(Instant),
    Stop,
}

/// Owns one native worker thread, created only when search is first activated.
/// No Node process or JavaScript worker is required by the Rust build.
pub(crate) struct SearchIndexCoordinator {
    database_path: PathBuf,
    index_path: PathBuf,
    state: Arc<Mutex<SearchState>>,
    worker: Mutex<Option<Worker>>,
}

impl SearchIndexCoordinator {
    pub(crate) fn new(database_path: &Path) -> Self {
        Self {
            database_path: database_path.to_path_buf(),
            index_path: path_with_suffix(database_path, ".search-index.sqlite"),
            state: Arc::new(Mutex::new(SearchState::default())),
            worker: Mutex::new(None),
        }
    }

    pub(crate) fn cached_build_enabled(&self) -> Option<bool> {
        self.state
            .lock()
            .expect("search state poisoned")
            .build_enabled
    }

    pub(crate) fn apply_build_enabled(&self, enabled: bool) {
        let mut state = self.state.lock().expect("search state poisoned");
        state.build_enabled = Some(enabled);
        if !enabled {
            state.sync_enabled = false;
            state.dirty = false;
            state.scheduled = None;
        } else if !state.closed {
            state.dirty = true;
            state.generation = state.generation.wrapping_add(1);
        }
    }

    pub(crate) fn status(&self) -> SearchIndexStatus {
        self.state.lock().expect("search state poisoned").status()
    }

    pub(crate) fn mark_dirty(&self) {
        let action = {
            let mut state = self.state.lock().expect("search state poisoned");
            if state.closed || !state.build_enabled.unwrap_or(true) {
                return;
            }
            state.dirty = true;
            state.generation = state.generation.wrapping_add(1);
            schedule_locked(&mut state, MUTATION_DEBOUNCE)
        };
        self.dispatch(action);
    }

    pub(crate) fn request_sync(&self) {
        let action = {
            let mut state = self.state.lock().expect("search state poisoned");
            if state.closed || !state.build_enabled.unwrap_or(true) {
                return;
            }
            state.sync_enabled = true;
            schedule_locked(&mut state, Duration::ZERO)
        };
        self.dispatch(action);
    }

    pub(crate) fn close(&self) {
        let worker = {
            let mut state = self.state.lock().expect("search state poisoned");
            state.closed = true;
            state.sync_enabled = false;
            state.dirty = false;
            state.scheduled = None;
            self.worker.lock().expect("search worker poisoned").take()
        };
        if let Some(worker) = worker {
            let _ = worker.sender.send(WorkerCommand::Stop);
            let _ = worker.join.join();
        }
    }

    fn dispatch(&self, action: Option<Instant>) {
        let Some(deadline) = action else {
            return;
        };
        self.ensure_worker();
        let send_result = self
            .worker
            .lock()
            .expect("search worker poisoned")
            .as_ref()
            .expect("worker created")
            .sender
            .send(WorkerCommand::Schedule(deadline));
        if send_result.is_err() {
            let mut state = self.state.lock().expect("search state poisoned");
            state.scheduled = None;
            state.dirty = true;
        }
    }

    fn ensure_worker(&self) {
        let mut slot = self.worker.lock().expect("search worker poisoned");
        if slot.is_some() {
            return;
        }
        let (sender, receiver) = mpsc::channel();
        let database_path = self.database_path.clone();
        let index_path = self.index_path.clone();
        let state = Arc::clone(&self.state);
        let join = thread::Builder::new()
            .name("coterm-search-index".to_owned())
            .spawn(move || search_worker(database_path, index_path, state, receiver))
            .expect("spawn search index worker");
        *slot = Some(Worker { sender, join });
    }
}

impl Drop for SearchIndexCoordinator {
    fn drop(&mut self) {
        self.close();
    }
}

fn schedule_locked(state: &mut SearchState, delay: Duration) -> Option<Instant> {
    if state.closed || !state.dirty || state.running_generation.is_some() || !state.sync_enabled {
        return None;
    }
    let deadline = Instant::now() + delay;
    state.scheduled = Some(deadline);
    Some(deadline)
}

fn search_worker(
    database_path: PathBuf,
    index_path: PathBuf,
    shared: Arc<Mutex<SearchState>>,
    receiver: mpsc::Receiver<WorkerCommand>,
) {
    let mut deadline: Option<Instant> = None;
    loop {
        let command = if let Some(at) = deadline {
            match receiver.recv_timeout(at.saturating_duration_since(Instant::now())) {
                Ok(command) => command,
                Err(RecvTimeoutError::Timeout) => {
                    deadline = None;
                    let generation = {
                        let mut state = shared.lock().expect("search state poisoned");
                        state.scheduled = None;
                        if state.closed
                            || !state.dirty
                            || !state.sync_enabled
                            || !state.build_enabled.unwrap_or(true)
                        {
                            continue;
                        }
                        let generation = state.generation;
                        state.dirty = false;
                        state.running_generation = Some(generation);
                        generation
                    };
                    let result = sync_ledger_search_index(&database_path, &index_path);
                    let mut state = shared.lock().expect("search state poisoned");
                    deadline = state.retry_deadline(generation, result.is_ok());
                    continue;
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match receiver.recv() {
                Ok(command) => command,
                Err(_) => break,
            }
        };
        match command {
            WorkerCommand::Schedule(at) => deadline = Some(at),
            WorkerCommand::Stop => break,
        }
    }
}

impl Repository {
    pub fn search(
        &self,
        input: coterm_contracts::dto::GlobalSearchInput,
    ) -> Vec<GlobalSearchResult> {
        let terms = input
            .query
            .trim()
            .to_lowercase()
            .split_whitespace()
            .map(str::to_owned)
            .collect::<Vec<_>>();
        if terms.is_empty() || !self.search_index_build_allowed() {
            return Vec::new();
        }
        let search = || -> Result<Vec<GlobalSearchResult>> {
            let index_path = path_with_suffix(self.database().path(), ".search-index.sqlite");
            let index = LedgerSearchIndex::open(&index_path)?;
            // A query reads the last committed snapshot; it never waits for a rebuild.
            let hits = index.search(&terms, SEARCH_CANDIDATE_LIMIT)?;
            self.search_index.request_sync();
            let term = terms.first().map_or("", String::as_str);
            let mut results = Vec::new();
            for hit in hits {
                if results.len() >= input.limit as usize {
                    break;
                }
                if !self.search_entity_exists(hit.doc.kind, &hit.doc.id)? {
                    continue;
                }
                results.push(GlobalSearchResult {
                    id: hit.doc.id,
                    kind: hit.doc.kind,
                    title: hit.doc.title,
                    snippet: snippet(&hit.doc.body, term),
                    project_id: hit.doc.project_id,
                    conversation_id: hit.doc.conversation_id,
                    terminal_id: hit.doc.terminal_id,
                    native_session_id: None,
                    project_name: None,
                    updated_at: None,
                });
            }
            index.close()?;
            Ok(results)
        };
        search().unwrap_or_default()
    }

    pub fn request_search_index_sync(&self) {
        if self.search_index_build_allowed() {
            self.search_index.request_sync();
        }
    }

    pub fn search_index_status(&self) -> SearchIndexStatus {
        self.search_index.status()
    }

    pub fn close_search_index(&self) {
        self.search_index.close();
    }

    pub(crate) fn mark_search_index_dirty(&self) {
        if self.search_index_build_allowed() {
            self.search_index.mark_dirty();
        }
    }

    pub(crate) fn apply_search_index_enabled(&self, enabled: bool) {
        self.search_index.apply_build_enabled(enabled);
    }

    fn search_index_build_allowed(&self) -> bool {
        if let Some(enabled) = self.search_index.cached_build_enabled() {
            return enabled;
        }
        let enabled = self
            .database()
            .connection()
            .query_row(
                "SELECT value_json FROM settings WHERE key = 'app'",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
            .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
            .and_then(|settings| settings.get("searchIndexEnabled")?.as_bool())
            .unwrap_or(true);
        self.search_index.apply_build_enabled(enabled);
        enabled
    }

    fn search_entity_exists(&self, kind: GlobalSearchKind, id: &str) -> Result<bool> {
        let sql = match kind {
            GlobalSearchKind::Project => "SELECT 1 FROM projects WHERE id = ?1 AND archived = 0",
            GlobalSearchKind::Conversation => {
                "SELECT 1 FROM conversations c JOIN projects p ON p.id = c.project_id
                 WHERE c.id = ?1 AND c.archived = 0 AND p.archived = 0"
            }
            GlobalSearchKind::Event => "SELECT 1 FROM events WHERE id = ?1",
            GlobalSearchKind::Terminal => "SELECT 1 FROM terminal_events WHERE id = ?1",
            GlobalSearchKind::Handoff => "SELECT 1 FROM handoffs WHERE id = ?1",
            GlobalSearchKind::Artifact => "SELECT 1 FROM attachments WHERE id = ?1",
            GlobalSearchKind::Session => return Ok(false),
        };
        Ok(self
            .database()
            .connection()
            .query_row(sql, [id], |_row| Ok(()))
            .optional()?
            .is_some())
    }
}

#[cfg(test)]
mod state_tests {
    use std::io::Write;

    use super::*;

    #[test]
    fn search_index_generation_keeps_newer_mutation_dirty() {
        let mut state = SearchState {
            sync_enabled: true,
            ..SearchState::default()
        };
        state.generation = 7;
        state.running_generation = Some(7);
        state.dirty = false;
        state.dirty = true;
        state.generation += 1;

        let retry = state.retry_deadline(7, true);
        assert!(retry.is_some());
        assert_eq!(state.generation, 8);
        assert!(state.dirty);
        assert!(state.status().syncing);
    }

    #[test]
    fn search_index_body_cap_preserves_unicode_and_oversize_budget() {
        let body = format!("{}🦀tail", "x".repeat(MAX_SEARCH_BODY_CHARS - 1));
        let capped = utf16_prefix(&body, MAX_SEARCH_BODY_CHARS);
        assert_eq!(capped.encode_utf16().count(), MAX_SEARCH_BODY_CHARS - 1);
        assert_eq!(capped, "x".repeat(MAX_SEARCH_BODY_CHARS - 1));

        let directory = tempfile::tempdir().expect("tempdir");
        let path = directory.path().join("index.sqlite");
        let mut file = fs::File::create(&path).expect("index file");
        file.write_all(b"0123456789").expect("write index file");
        drop(file);
        delete_db_files(&path).expect("delete index file");
        fs::write(&path, b"0123456789").expect("recreate index file");
        drop_search_index_if_oversized_with_budget(&path, 10).expect("keep at budget");
        assert!(path.exists());
        drop_search_index_if_oversized_with_budget(&path, 8).expect("drop over budget");
        assert!(!path.exists());
    }
}
