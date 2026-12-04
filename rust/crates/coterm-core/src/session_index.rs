//! Disposable native-session transcript index.
//!
//! The SQLite database opened here is a standalone FTS5 cache, never Coterm's
//! canonical ledger. It deliberately uses `rusqlite` directly instead of
//! `AppDatabase`, so normal ledger migrations cannot touch this schema.

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::fmt::{Display, Formatter};
use std::fs::{self, File, Metadata};
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::Project;
use coterm_security::redact_secrets;
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const SCHEMA_VERSION: i64 = 3;
const DEFAULT_THROTTLE: Duration = Duration::from_secs(10);
const MAX_TEXT_CHARS: usize = 20_000;
const SEARCH_CANDIDATE_LIMIT: usize = 200;
const STATS_BATCH_SIZE: usize = 500;
const VACUUM_FREELIST_PAGES_MIN: i64 = 1_000;
const VACUUM_MIN_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug)]
pub enum SessionIndexError {
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl Display for SessionIndexError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(error) => Display::fmt(error, formatter),
            Self::Sqlite(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for SessionIndexError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Sqlite(error) => Some(error),
        }
    }
}

impl From<io::Error> for SessionIndexError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<rusqlite::Error> for SessionIndexError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionIndexStatus {
    pub syncing: bool,
    pub last_completed_at: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSyncSummary {
    pub scanned: usize,
    pub indexed: usize,
    pub failed: usize,
    pub removed: usize,
    pub throttled: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionSearchHit {
    pub native_session_id: String,
    pub project_id: String,
    pub title: String,
    pub snippet: String,
    pub updated_at: String,
    pub profile_id: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SessionTokenStats {
    pub tokens_in: u64,
    pub tokens_out: u64,
    pub cache_read: u64,
    pub cache_creation: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TranscriptProvider {
    Claude,
    Codex,
}

impl TranscriptProvider {
    fn storage(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
        }
    }
}

#[derive(Clone, Debug)]
struct TranscriptFile {
    path: PathBuf,
    provider: TranscriptProvider,
}

/// Serial, bounded-work-per-call native transcript index. `&mut self` makes
/// overlapping sync/search SQLite access impossible without a worker or a
/// second connection; callers can place this behind their existing core mutex.
pub struct SessionIndex {
    db_path: PathBuf,
    claude_root: PathBuf,
    codex_root: Option<PathBuf>,
    throttle: Duration,
    db: Option<Connection>,
    last_sync_finished: Option<Instant>,
    last_vacuum: Option<Instant>,
    status: SessionIndexStatus,
}

impl SessionIndex {
    pub fn new(db_path: impl Into<PathBuf>, claude_root: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            claude_root: claude_root.into(),
            codex_root: None,
            throttle: DEFAULT_THROTTLE,
            db: None,
            last_sync_finished: None,
            last_vacuum: None,
            status: SessionIndexStatus::default(),
        }
    }

    /// Adds the conventional `~/.codex/sessions` tree (including YYYY/MM/DD
    /// subdirectories). Claude subagent attribution remains parent-session based.
    pub fn with_codex_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.codex_root = Some(root.into());
        self
    }

    /// Primarily useful for deterministic tests and explicit refresh commands.
    pub fn with_throttle(mut self, throttle: Duration) -> Self {
        self.throttle = throttle;
        self
    }

    pub fn status(&self) -> SessionIndexStatus {
        self.status.clone()
    }

    /// Enumerates current transcript files without opening or writing SQLite.
    /// Unreadable directories are treated as empty and never fail the sweep.
    pub fn files(&self) -> Vec<PathBuf> {
        self.scan_files()
            .into_iter()
            .map(|file| file.path)
            .collect()
    }

    /// Close the sidecar handle. This is idempotent; the next operation reopens.
    pub fn close(&mut self) {
        // Dropping Connection closes it. Close errors cannot usefully be acted on
        // for a disposable cache and must not poison later reopen attempts.
        self.db.take();
    }

    /// Scan both transcript roots serially. One malformed or unreadable file is
    /// counted and skipped; it does not prevent healthy files from being indexed.
    pub fn sync(&mut self, projects: &[Project]) -> Result<SessionSyncSummary, SessionIndexError> {
        if self
            .last_sync_finished
            .is_some_and(|last| last.elapsed() < self.throttle)
        {
            return Ok(SessionSyncSummary {
                throttled: true,
                ..SessionSyncSummary::default()
            });
        }

        self.status.syncing = true;
        let result = self.do_sync(projects);
        self.status.syncing = false;
        self.status.last_completed_at =
            Some(Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true));
        self.last_sync_finished = Some(Instant::now());
        result
    }

    fn do_sync(&mut self, projects: &[Project]) -> Result<SessionSyncSummary, SessionIndexError> {
        let files = self.scan_files();
        let mut summary = SessionSyncSummary {
            scanned: files.len(),
            ..SessionSyncSummary::default()
        };
        for file in &files {
            match self.sync_file(file, projects) {
                Ok(true) => summary.indexed += 1,
                Ok(false) => {}
                Err(_) => summary.failed += 1,
            }
        }
        summary.removed = self.reconcile(&files).unwrap_or(0);
        self.maybe_vacuum();
        Ok(summary)
    }

    /// Search is fail-soft like the Electron implementation: a damaged cache,
    /// unavailable file, or SQLite query error produces no hits rather than
    /// breaking workspace global search.
    pub fn search(
        &mut self,
        query: &str,
        projects: &[Project],
        limit: usize,
    ) -> Vec<SessionSearchHit> {
        let query = query.trim();
        let query_len = query.chars().count();
        if query_len < 2 || limit == 0 {
            return Vec::new();
        }
        let result = (|| -> Result<Vec<SessionSearchHit>, SessionIndexError> {
            let db = self.open()?;
            let mut rows = if query_len >= 3 {
                fts_search(db, query)?
            } else {
                like_search(db, query)?
            };
            // AI titles can arrive in metadata-only records. They are useful
            // history entries even before a transcript contains indexable text.
            rows.extend(metadata_search(db, query)?);
            materialize(db, rows, projects, limit)
        })();
        result.unwrap_or_default()
    }

    /// Look up accumulated token use in bounded 500-id SQLite batches.
    pub fn stats<S: AsRef<str>>(
        &mut self,
        native_session_ids: &[S],
    ) -> HashMap<String, SessionTokenStats> {
        let mut output = HashMap::new();
        if native_session_ids.is_empty() {
            return output;
        }
        let result = (|| -> Result<(), SessionIndexError> {
            let db = self.open()?;
            for batch in native_session_ids.chunks(STATS_BATCH_SIZE) {
                let placeholders = std::iter::repeat_n("?", batch.len())
                    .collect::<Vec<_>>()
                    .join(",");
                let sql = format!(
                    "SELECT native_session_id, tokens_in, tokens_out, cache_read, cache_creation \
                     FROM sessions WHERE native_session_id IN ({placeholders})"
                );
                let mut statement = db.prepare(&sql)?;
                let rows = statement.query_map(
                    params_from_iter(batch.iter().map(|id| id.as_ref())),
                    |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            SessionTokenStats {
                                tokens_in: row.get(1)?,
                                tokens_out: row.get(2)?,
                                cache_read: row.get(3)?,
                                cache_creation: row.get(4)?,
                            },
                        ))
                    },
                )?;
                for row in rows {
                    let (id, stats) = row?;
                    output.insert(id, stats);
                }
            }
            Ok(())
        })();
        if result.is_err() {
            output.clear();
        }
        output
    }

    fn open(&mut self) -> Result<&mut Connection, SessionIndexError> {
        if self.db.is_none() {
            let connection = match Self::connect(&self.db_path) {
                Ok(connection) => connection,
                Err(error) if is_malformed_database(&error) => {
                    delete_db_files(&self.db_path)?;
                    Self::connect(&self.db_path)?
                }
                Err(error) => return Err(error),
            };
            self.db = Some(connection);
        }
        Ok(self.db.as_mut().expect("connection installed above"))
    }

    fn connect(path: &Path) -> Result<Connection, SessionIndexError> {
        let connection = Connection::open(path)?;
        configure_connection(&connection)?;
        let generation =
            connection.query_row("PRAGMA user_version", [], |row| row.get::<_, i64>(0))?;
        if generation < SCHEMA_VERSION {
            drop(connection);
            delete_db_files(path)?;
            let fresh = Connection::open(path)?;
            configure_connection(&fresh)?;
            create_schema(&fresh)?;
            fresh.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            return Ok(fresh);
        }
        create_schema(&connection)?;
        Ok(connection)
    }

    fn scan_files(&self) -> Vec<TranscriptFile> {
        let mut main = Vec::new();
        let mut subagents = Vec::new();
        let mut project_directories = sorted_directories(&self.claude_root);
        project_directories.sort();
        for folder in project_directories {
            for entry in sorted_entries(&folder) {
                let path = entry.path();
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_file() && is_jsonl(&path) {
                    main.push(TranscriptFile {
                        path,
                        provider: TranscriptProvider::Claude,
                    });
                } else if kind.is_dir() {
                    collect_subagents(&path.join("subagents"), &mut subagents, 0);
                }
            }
        }

        let mut codex = Vec::new();
        if let Some(root) = &self.codex_root {
            collect_codex(root, &mut codex, 0);
        }
        main.sort_by(|left, right| left.path.cmp(&right.path));
        subagents.sort_by(|left, right| left.path.cmp(&right.path));
        codex.sort_by(|left, right| left.path.cmp(&right.path));
        main.extend(subagents);
        main.extend(codex);
        main
    }

    fn sync_file(
        &mut self,
        file: &TranscriptFile,
        projects: &[Project],
    ) -> Result<bool, SessionIndexError> {
        let path_key = path_key(&file.path);
        let metadata = fs::metadata(&file.path)?;
        let size = metadata.len();
        let mtime = modified_ms(&metadata);
        let existing = {
            let db = self.open()?;
            db.query_row(
                "SELECT size, mtime, offset, cwd, indexed FROM files WHERE path = ?1",
                [&path_key],
                |row| {
                    Ok(FileRow {
                        size: row.get(0)?,
                        mtime: row.get(1)?,
                        offset: row.get(2)?,
                        cwd: row.get::<_, Option<String>>(3)?.unwrap_or_default(),
                        indexed: row.get::<_, i64>(4)? != 0,
                    })
                },
            )
            .optional()?
        };

        let parent_session_id = if file.provider == TranscriptProvider::Claude {
            subagent_parent(&file.path)
        } else {
            None
        };
        let is_subagent = parent_session_id.is_some();
        let Some(native_session_id) = native_session_id(&file.path, file.provider) else {
            return Ok(false);
        };
        let effective_session_id = parent_session_id.unwrap_or_else(|| native_session_id.clone());

        if existing.as_ref().is_some_and(|row| {
            row.size == size
                && row.mtime == mtime
                && (row.indexed || owning_project(&row.cwd, projects).is_none())
        }) {
            return Ok(false);
        }

        let mut reset = existing.as_ref().is_some_and(|row| {
            size < row.offset || (!row.indexed && owning_project(&row.cwd, projects).is_some())
        });
        for attempt in 0..2 {
            let start_offset = if reset {
                0
            } else {
                existing.as_ref().map_or(0, |row| row.offset)
            };
            let seeded_cwd = if reset {
                String::new()
            } else {
                existing
                    .as_ref()
                    .map_or_else(String::new, |row| row.cwd.clone())
            };
            let mut delta = read_delta(&file.path, file.provider, start_offset, seeded_cwd)?;
            if delta.drift && attempt == 0 {
                reset = true;
                continue;
            }
            // A malformed first record after a reset is skipped rather than
            // retried forever; every line still advances by its exact byte count.
            delta.drift = false;

            if is_subagent && delta.cwd.is_empty() {
                let parent_cwd = {
                    let db = self.open()?;
                    db.query_row(
                        "SELECT cwd FROM sessions WHERE native_session_id = ?1",
                        [&effective_session_id],
                        |row| row.get::<_, Option<String>>(0),
                    )
                    .optional()?
                    .flatten()
                };
                if let Some(cwd) = parent_cwd {
                    delta.cwd = cwd;
                }
            }
            let project_known = owning_project(&delta.cwd, projects).is_some();
            let updated_at = if delta.updated_at.is_empty() {
                system_time_iso(metadata.modified().unwrap_or(UNIX_EPOCH))
            } else {
                delta.updated_at.clone()
            };
            let db = self.open()?;
            let transaction = db.transaction()?;

            if reset {
                if is_subagent {
                    delete_file_messages(&transaction, &path_key)?;
                } else {
                    wipe_session(&transaction, &effective_session_id)?;
                }
            }
            if project_known {
                for text in &delta.texts {
                    transaction.execute(
                        "INSERT INTO messages_fts(session_id, source_file, text) VALUES (?1, ?2, ?3)",
                        params![effective_session_id, path_key, text],
                    )?;
                }
            }
            transaction.execute(
                "INSERT INTO files(path, size, mtime, offset, cwd, indexed, session_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
                 ON CONFLICT(path) DO UPDATE SET \
                   size=excluded.size, mtime=excluded.mtime, offset=excluded.offset, \
                   cwd=excluded.cwd, indexed=excluded.indexed, session_id=excluded.session_id",
                params![
                    path_key,
                    size as i64,
                    mtime,
                    delta.offset as i64,
                    nullable(&delta.cwd),
                    i64::from(project_known),
                    effective_session_id,
                ],
            )?;

            if !is_subagent {
                if project_known {
                    transaction.execute(
                        "INSERT INTO sessions( \
                           native_session_id, file, cwd, title, ai_title, model, provider, updated_at \
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
                         ON CONFLICT(native_session_id) DO UPDATE SET \
                           file=excluded.file, cwd=excluded.cwd, \
                           title=COALESCE(sessions.title, excluded.title), \
                           ai_title=COALESCE(excluded.ai_title, sessions.ai_title), \
                           model=COALESCE(sessions.model, excluded.model), \
                           provider=excluded.provider, updated_at=excluded.updated_at",
                        params![
                            effective_session_id,
                            path_key,
                            delta.cwd,
                            delta.title,
                            delta.ai_title,
                            delta.model,
                            file.provider.storage(),
                            updated_at,
                        ],
                    )?;
                } else {
                    transaction.execute(
                        "DELETE FROM sessions WHERE native_session_id = ?1",
                        [&effective_session_id],
                    )?;
                }
            }
            if project_known && delta.stats != SessionTokenStats::default() {
                transaction.execute(
                    "UPDATE sessions SET \
                       tokens_in=tokens_in+?1, tokens_out=tokens_out+?2, \
                       cache_read=cache_read+?3, cache_creation=cache_creation+?4 \
                     WHERE native_session_id=?5",
                    params![
                        delta.stats.tokens_in as i64,
                        delta.stats.tokens_out as i64,
                        delta.stats.cache_read as i64,
                        delta.stats.cache_creation as i64,
                        effective_session_id,
                    ],
                )?;
            }
            transaction.commit()?;
            return Ok(true);
        }
        Ok(false)
    }

    fn reconcile(&mut self, disk_files: &[TranscriptFile]) -> Result<usize, SessionIndexError> {
        let disk: HashSet<String> = disk_files.iter().map(|file| path_key(&file.path)).collect();
        let db = self.open()?;
        let missing = {
            let mut statement = db.prepare("SELECT path, session_id FROM files")?;
            let rows = statement.query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?;
            let mut missing = Vec::new();
            for row in rows {
                let row = row?;
                if !disk.contains(&row.0) {
                    missing.push(row);
                }
            }
            missing
        };
        if missing.is_empty() {
            return Ok(0);
        }
        let transaction = db.transaction()?;
        for (path, session_id) in &missing {
            if subagent_parent(Path::new(path)).is_some() {
                transaction.execute("DELETE FROM messages_fts WHERE source_file = ?1", [path])?;
                transaction.execute("DELETE FROM files WHERE path = ?1", [path])?;
            } else if let Some(session_id) = session_id {
                wipe_session(&transaction, session_id)?;
                transaction.execute("DELETE FROM files WHERE session_id = ?1", [session_id])?;
            } else {
                transaction.execute("DELETE FROM files WHERE path = ?1", [path])?;
            }
        }
        transaction.commit()?;
        Ok(missing.len())
    }

    fn maybe_vacuum(&mut self) {
        if self
            .last_vacuum
            .is_some_and(|last| last.elapsed() < VACUUM_MIN_INTERVAL)
        {
            return;
        }
        let result = (|| -> Result<(), SessionIndexError> {
            let free_pages = self
                .open()?
                .query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))?;
            if free_pages >= VACUUM_FREELIST_PAGES_MIN {
                self.open()?
                    .execute_batch("VACUUM; PRAGMA wal_checkpoint(TRUNCATE);")?;
                self.last_vacuum = Some(Instant::now());
            }
            Ok(())
        })();
        let _ = result;
    }
}

#[derive(Debug)]
struct FileRow {
    size: u64,
    mtime: i64,
    offset: u64,
    cwd: String,
    indexed: bool,
}

#[derive(Default)]
struct FileDelta {
    offset: u64,
    cwd: String,
    title: Option<String>,
    ai_title: Option<String>,
    model: Option<String>,
    updated_at: String,
    texts: Vec<String>,
    stats: SessionTokenStats,
    drift: bool,
}

fn read_delta(
    path: &Path,
    provider: TranscriptProvider,
    start_offset: u64,
    seeded_cwd: String,
) -> Result<FileDelta, io::Error> {
    let mut handle = File::open(path)?;
    handle.seek(SeekFrom::Start(start_offset))?;
    let mut reader = BufReader::new(handle);
    let mut delta = FileDelta {
        offset: start_offset,
        cwd: seeded_cwd,
        ..FileDelta::default()
    };
    let mut first_line = true;
    let mut bytes = Vec::new();
    loop {
        bytes.clear();
        let read = reader.read_until(b'\n', &mut bytes)?;
        if read == 0 || !bytes.ends_with(b"\n") {
            // A partial trailing record remains for the next mtime/size sweep.
            break;
        }
        let mut line = &bytes[..read - 1];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            delta.offset += read as u64;
            first_line = false;
            continue;
        }
        let record = match serde_json::from_slice::<Value>(line) {
            Ok(record) => record,
            Err(_) => {
                if first_line && start_offset > 0 {
                    delta.drift = true;
                    break;
                }
                delta.offset += read as u64;
                first_line = false;
                continue;
            }
        };
        first_line = false;
        apply_record(&mut delta, provider, &record);
        delta.offset += read as u64;
    }
    Ok(delta)
}

fn apply_record(delta: &mut FileDelta, provider: TranscriptProvider, record: &Value) {
    let Some(object) = record.as_object() else {
        return;
    };
    if delta.cwd.is_empty() {
        let direct = object.get("cwd").and_then(Value::as_str);
        let payload = object
            .get("payload")
            .and_then(Value::as_object)
            .and_then(|payload| payload.get("cwd"))
            .and_then(Value::as_str);
        if let Some(cwd) = direct.or(payload).filter(|cwd| !cwd.is_empty()) {
            delta.cwd = cwd.to_owned();
        }
    }
    if let Some(timestamp) = object
        .get("timestamp")
        .and_then(Value::as_str)
        .filter(|timestamp| !timestamp.is_empty())
    {
        delta.updated_at = timestamp.to_owned();
    }
    if delta.ai_title.is_none() {
        delta.ai_title = object
            .get("aiTitle")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(ToOwned::to_owned);
    }

    match provider {
        TranscriptProvider::Claude => apply_claude_record(delta, object),
        TranscriptProvider::Codex => apply_codex_record(delta, object),
    }
}

fn apply_claude_record(delta: &mut FileDelta, object: &serde_json::Map<String, Value>) {
    if object.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || object.get("isMeta").and_then(Value::as_bool) == Some(true)
        || object
            .get("agentId")
            .and_then(Value::as_str)
            .is_some_and(|id| !id.is_empty())
    {
        return;
    }
    let Some(message) = object.get("message").and_then(Value::as_object) else {
        return;
    };
    if delta.model.is_none() {
        delta.model = nonempty_string(message.get("model"));
    }
    if let Some(usage) = message.get("usage").and_then(Value::as_object) {
        add_usage(
            &mut delta.stats,
            usage,
            "input_tokens",
            "output_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
        );
    }
    let Some(role) = message.get("role").and_then(Value::as_str) else {
        return;
    };
    if role != "user" && role != "assistant" {
        return;
    }
    let text = extract_text(message.get("content"), &["text"]);
    project_text(delta, role == "user", &text, CLAUDE_INJECTION_PREFIXES);
}

fn apply_codex_record(delta: &mut FileDelta, object: &serde_json::Map<String, Value>) {
    let Some(payload) = object.get("payload").and_then(Value::as_object) else {
        return;
    };
    if delta.model.is_none() {
        delta.model = nonempty_string(payload.get("model"));
    }
    if payload.get("type").and_then(Value::as_str) == Some("token_count")
        && let Some(usage) = payload
            .get("info")
            .and_then(Value::as_object)
            .and_then(|info| info.get("last_token_usage"))
            .and_then(Value::as_object)
    {
        add_usage(
            &mut delta.stats,
            usage,
            "input_tokens",
            "output_tokens",
            "cached_input_tokens",
            "cache_creation_input_tokens",
        );
    }

    let top_type = object.get("type").and_then(Value::as_str).unwrap_or("");
    let payload_type = payload.get("type").and_then(Value::as_str).unwrap_or("");
    let (role, content) = if top_type == "response_item" && payload_type == "message" {
        let Some(role) = payload.get("role").and_then(Value::as_str) else {
            return;
        };
        (role, payload.get("content"))
    } else if matches!(payload_type, "user_message" | "agent_message") {
        (
            if payload_type == "user_message" {
                "user"
            } else {
                "assistant"
            },
            payload.get("message").or_else(|| payload.get("text")),
        )
    } else {
        return;
    };
    if role != "user" && role != "assistant" {
        return;
    }
    let text = extract_text(content, &["output_text", "input_text", "text"]);
    project_text(delta, role == "user", &text, CODEX_INJECTION_PREFIXES);
}

fn add_usage(
    stats: &mut SessionTokenStats,
    usage: &serde_json::Map<String, Value>,
    input: &str,
    output: &str,
    cache_read: &str,
    cache_creation: &str,
) {
    stats.tokens_in = stats.tokens_in.saturating_add(number(usage.get(input)));
    stats.tokens_out = stats.tokens_out.saturating_add(number(usage.get(output)));
    stats.cache_read = stats
        .cache_read
        .saturating_add(number(usage.get(cache_read)));
    stats.cache_creation = stats
        .cache_creation
        .saturating_add(number(usage.get(cache_creation)));
}

fn number(value: Option<&Value>) -> u64 {
    value.and_then(Value::as_u64).unwrap_or(0)
}

fn project_text(delta: &mut FileDelta, user: bool, text: &str, prefixes: &[&str]) {
    if user {
        let trimmed = text.trim_start();
        if prefixes.iter().any(|prefix| trimmed.starts_with(prefix)) {
            return;
        }
    }
    let redacted = redact_secrets(text);
    let text = redacted.trim();
    if text.is_empty() {
        return;
    }
    let text = text.chars().take(MAX_TEXT_CHARS).collect::<String>();
    if delta.title.is_none() {
        let title = text.split_whitespace().collect::<Vec<_>>().join(" ");
        delta.title = Some(title.chars().take(100).collect());
    }
    delta.texts.push(text);
}

const CLAUDE_INJECTION_PREFIXES: &[&str] = &[
    "<system-reminder",
    "<command-name>",
    "<local-command-stdout",
    "<task-notification",
    "<teammate-message",
    "Caveat:",
    "[Request interrupted",
];

const CODEX_INJECTION_PREFIXES: &[&str] = &[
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

fn extract_text(content: Option<&Value>, accepted_types: &[&str]) -> String {
    match content {
        Some(Value::String(text)) => text.to_owned(),
        Some(Value::Array(blocks)) => blocks
            .iter()
            .filter_map(|block| {
                let block = block.as_object()?;
                let kind = block.get("type")?.as_str()?;
                if !accepted_types.contains(&kind) {
                    return None;
                }
                block.get("text").and_then(Value::as_str)
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn nonempty_string(value: Option<&Value>) -> Option<String> {
    value
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn create_schema(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "CREATE TABLE IF NOT EXISTS files(
           path TEXT PRIMARY KEY, size INTEGER NOT NULL DEFAULT 0,
           mtime INTEGER NOT NULL DEFAULT 0, offset INTEGER NOT NULL DEFAULT 0,
           cwd TEXT, indexed INTEGER NOT NULL DEFAULT 0, session_id TEXT
         );
         CREATE TABLE IF NOT EXISTS sessions(
           native_session_id TEXT PRIMARY KEY, file TEXT NOT NULL, cwd TEXT,
           title TEXT, ai_title TEXT, model TEXT, provider TEXT NOT NULL DEFAULT 'claude',
           updated_at TEXT, tokens_in INTEGER NOT NULL DEFAULT 0,
           tokens_out INTEGER NOT NULL DEFAULT 0, cache_read INTEGER NOT NULL DEFAULT 0,
           cache_creation INTEGER NOT NULL DEFAULT 0
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS messages_fts USING fts5(
           session_id UNINDEXED, source_file UNINDEXED, text, tokenize='trigram'
         );",
    )
}

fn configure_connection(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA busy_timeout=5000;
         PRAGMA synchronous=NORMAL;",
    )
}

fn wipe_session(transaction: &Transaction<'_>, native_session_id: &str) -> rusqlite::Result<()> {
    transaction.execute(
        "DELETE FROM messages_fts WHERE session_id = ?1",
        [native_session_id],
    )?;
    transaction.execute(
        "DELETE FROM sessions WHERE native_session_id = ?1",
        [native_session_id],
    )?;
    Ok(())
}

fn delete_file_messages(transaction: &Transaction<'_>, path: &str) -> rusqlite::Result<()> {
    transaction.execute("DELETE FROM messages_fts WHERE source_file = ?1", [path])?;
    Ok(())
}

#[derive(Debug)]
struct SearchCandidate {
    session_id: String,
    snippet: String,
}

#[derive(Debug)]
struct SessionMetadata {
    cwd: Option<String>,
    title: Option<String>,
    ai_title: Option<String>,
    model: Option<String>,
    provider: String,
    updated_at: String,
}

fn fts_search(connection: &Connection, query: &str) -> rusqlite::Result<Vec<SearchCandidate>> {
    let phrase = format!("\"{}\"", query.replace('"', "\"\""));
    let mut statement = connection.prepare(
        "SELECT session_id, snippet(messages_fts, 2, '', '', '…', 12) \
         FROM messages_fts WHERE messages_fts MATCH ?1 ORDER BY rank LIMIT ?2",
    )?;
    let rows = statement.query_map(params![phrase, SEARCH_CANDIDATE_LIMIT], |row| {
        Ok(SearchCandidate {
            session_id: row.get(0)?,
            snippet: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        })
    })?;
    rows.collect()
}

fn like_search(connection: &Connection, query: &str) -> rusqlite::Result<Vec<SearchCandidate>> {
    let pattern = format!("%{}%", escape_like(query));
    let mut statement = connection.prepare(
        "SELECT session_id, substr(text, max(1, instr(text, ?1) - 30), 80) \
         FROM messages_fts WHERE text LIKE ?2 ESCAPE '\\' LIMIT ?3",
    )?;
    let rows = statement.query_map(params![query, pattern, SEARCH_CANDIDATE_LIMIT], |row| {
        Ok(SearchCandidate {
            session_id: row.get(0)?,
            snippet: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        })
    })?;
    rows.collect()
}

fn metadata_search(connection: &Connection, query: &str) -> rusqlite::Result<Vec<SearchCandidate>> {
    let pattern = format!("%{}%", escape_like(query));
    let mut statement = connection.prepare(
        "SELECT native_session_id, COALESCE(ai_title, title, native_session_id) \
         FROM sessions WHERE title LIKE ?1 ESCAPE '\\' \
            OR ai_title LIKE ?1 ESCAPE '\\' OR model LIKE ?1 ESCAPE '\\' \
         ORDER BY updated_at DESC LIMIT ?2",
    )?;
    let rows = statement.query_map(params![pattern, SEARCH_CANDIDATE_LIMIT], |row| {
        Ok(SearchCandidate {
            session_id: row.get(0)?,
            snippet: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
        })
    })?;
    rows.collect()
}

fn materialize(
    connection: &Connection,
    rows: Vec<SearchCandidate>,
    projects: &[Project],
    limit: usize,
) -> Result<Vec<SessionSearchHit>, SessionIndexError> {
    let mut seen = HashSet::new();
    let mut hits = Vec::new();
    let mut statement = connection.prepare(
        "SELECT cwd, title, ai_title, model, provider, updated_at \
         FROM sessions WHERE native_session_id = ?1",
    )?;
    for row in rows {
        if !seen.insert(row.session_id.clone()) {
            continue;
        }
        let metadata = statement
            .query_row([&row.session_id], |metadata| {
                Ok(SessionMetadata {
                    cwd: metadata.get(0)?,
                    title: metadata.get(1)?,
                    ai_title: metadata.get(2)?,
                    model: metadata.get(3)?,
                    provider: metadata.get(4)?,
                    updated_at: metadata.get::<_, Option<String>>(5)?.unwrap_or_default(),
                })
            })
            .optional()?;
        let Some(metadata) = metadata else {
            continue;
        };
        let Some(cwd) = metadata.cwd.as_deref() else {
            continue;
        };
        let Some(project) = owning_project(cwd, projects) else {
            continue;
        };
        let title = metadata
            .ai_title
            .or(metadata.title)
            .filter(|title| !title.is_empty())
            .unwrap_or_else(|| row.session_id.clone());
        hits.push(SessionSearchHit {
            profile_id: infer_profile_id(
                metadata.model.as_deref().unwrap_or(""),
                &metadata.provider,
            ),
            native_session_id: row.session_id,
            project_id: project.id.clone(),
            title,
            snippet: row.snippet,
            updated_at: metadata.updated_at,
        });
    }
    drop(statement);
    hits.sort_by(|left, right| {
        right
            .updated_at
            .cmp(&left.updated_at)
            .then_with(|| left.native_session_id.cmp(&right.native_session_id))
    });
    hits.truncate(limit);
    Ok(hits)
}

fn infer_profile_id(model: &str, provider: &str) -> String {
    let model = model.to_lowercase();
    if model.contains("kimi") {
        "claude-local-big"
    } else if model.contains("my-legacy-model") {
        "claude-local-legacy"
    } else if model.contains("glm") {
        "claude-local-main"
    } else if model.contains("qwen") {
        "claude-local-long"
    } else if model.contains("gpt") || model.contains("codex") {
        "codex-local-main"
    } else if provider == "codex" {
        "codex-official"
    } else {
        "claude-official"
    }
    .to_owned()
}

fn owning_project<'a>(cwd: &str, projects: &'a [Project]) -> Option<&'a Project> {
    if cwd.is_empty() {
        return None;
    }
    let candidate = canonical_path(cwd);
    projects
        .iter()
        .filter(|project| {
            let root = canonical_path(&project.workspace_path);
            candidate == root
                || candidate
                    .strip_prefix(&root)
                    .is_some_and(|tail| tail.starts_with(std::path::MAIN_SEPARATOR))
        })
        .max_by_key(|project| canonical_path(&project.workspace_path).len())
}

/// Text-only normalization also works for deleted cwd values. Windows drive
/// paths are recognized explicitly even when tests run on another platform.
fn canonical_path(value: &str) -> String {
    let value = if value.len() >= "g:\\雲端硬碟".len()
        && value
            .get(.."g:\\雲端硬碟".len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case("g:\\雲端硬碟"))
        && value["g:\\雲端硬碟".len()..]
            .chars()
            .next()
            .is_none_or(|character| character == '\\')
    {
        format!("C:\\CloudDrive{}", &value["g:\\雲端硬碟".len()..])
    } else {
        value.to_owned()
    };
    let separator = std::path::MAIN_SEPARATOR;
    let looks_absolute = Path::new(&value).is_absolute()
        || value.starts_with(['/', '\\'])
        || value.as_bytes().get(1) == Some(&b':');
    let absolute = if value.is_empty() || !looks_absolute {
        std::env::current_dir()
            .unwrap_or_default()
            .join(value)
            .to_string_lossy()
            .into_owned()
    } else {
        value
    };
    let mut canonical = absolute
        .replace(['/', '\\'], &separator.to_string())
        .to_lowercase();
    while canonical.len() > 1
        && canonical.ends_with(separator)
        && !canonical.ends_with(&format!(":{separator}"))
    {
        canonical.pop();
    }
    canonical
}

fn subagent_parent(path: &Path) -> Option<String> {
    let normalized = path.to_string_lossy().replace('\\', "/");
    let index = normalized.rfind("/subagents/")?;
    if normalized.ends_with("/journal.jsonl") {
        return None;
    }
    let parent = normalized[..index].rsplit('/').next()?;
    (!parent.is_empty()).then(|| parent.to_owned())
}

fn native_session_id(path: &Path, provider: TranscriptProvider) -> Option<String> {
    let stem = path.file_stem()?.to_str()?;
    match provider {
        TranscriptProvider::Claude => (!stem.is_empty()).then(|| stem.to_owned()),
        TranscriptProvider::Codex => {
            let tail = stem.get(stem.len().checked_sub(36)?..)?;
            let valid = matches!(tail.as_bytes()[8], b'-')
                && matches!(tail.as_bytes()[13], b'-')
                && matches!(tail.as_bytes()[18], b'-')
                && matches!(tail.as_bytes()[23], b'-')
                && tail.bytes().enumerate().all(|(index, byte)| {
                    matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit()
                });
            (stem.len() > 36 && valid).then(|| tail.to_owned())
        }
    }
}

fn collect_subagents(directory: &Path, output: &mut Vec<TranscriptFile>, depth: usize) {
    if depth > 4 {
        return;
    }
    for entry in sorted_entries(directory) {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file()
            && is_jsonl(&path)
            && entry.file_name().to_string_lossy() != "journal.jsonl"
        {
            output.push(TranscriptFile {
                path,
                provider: TranscriptProvider::Claude,
            });
        } else if kind.is_dir() {
            collect_subagents(&path, output, depth + 1);
        }
    }
}

fn collect_codex(directory: &Path, output: &mut Vec<TranscriptFile>, depth: usize) {
    if depth > 8 {
        return;
    }
    for entry in sorted_entries(directory) {
        let path = entry.path();
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_file() && is_jsonl(&path) {
            output.push(TranscriptFile {
                path,
                provider: TranscriptProvider::Codex,
            });
        } else if kind.is_dir() {
            collect_codex(&path, output, depth + 1);
        }
    }
}

fn sorted_entries(directory: &Path) -> Vec<fs::DirEntry> {
    let Ok(entries) = fs::read_dir(directory) else {
        return Vec::new();
    };
    let mut entries = entries.filter_map(Result::ok).collect::<Vec<_>>();
    entries.sort_by_key(fs::DirEntry::file_name);
    entries
}

fn sorted_directories(root: &Path) -> Vec<PathBuf> {
    sorted_entries(root)
        .into_iter()
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
        .map(|entry| entry.path())
        .collect()
}

fn is_jsonl(path: &Path) -> bool {
    path.extension()
        .is_some_and(|extension| extension.to_string_lossy().eq_ignore_ascii_case("jsonl"))
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn nullable(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

fn modified_ms(metadata: &Metadata) -> i64 {
    match metadata.modified() {
        Ok(modified) => match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_millis().min(i64::MAX as u128) as i64,
            Err(error) => -(error.duration().as_millis().min(i64::MAX as u128) as i64),
        },
        Err(_) => 0,
    }
}

fn system_time_iso(time: SystemTime) -> String {
    chrono::DateTime::<Utc>::from(time).to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn escape_like(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

fn path_with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut value = path.as_os_str().to_os_string();
    value.push(suffix);
    PathBuf::from(value)
}

fn delete_db_files(path: &Path) -> io::Result<()> {
    for suffix in ["", "-wal", "-shm"] {
        match fs::remove_file(path_with_suffix(path, suffix)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn is_malformed_database(error: &SessionIndexError) -> bool {
    let message = error.to_string().to_lowercase();
    message.contains("malformed")
        || message.contains("not a database")
        || message.contains("database disk image")
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;

    use rusqlite::Connection;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use super::{SessionIndex, SessionTokenStats};

    struct Fixture {
        _root: TempDir,
        claude: std::path::PathBuf,
        codex: std::path::PathBuf,
        workspace: std::path::PathBuf,
        db: std::path::PathBuf,
        project: coterm_contracts::dto::Project,
    }

    impl Fixture {
        fn new() -> Self {
            let root = TempDir::new().expect("tempdir");
            let claude = root.path().join("claude-projects");
            let codex = root.path().join("codex-sessions");
            let workspace = root.path().join("workspace");
            fs::create_dir_all(claude.join("project-key")).unwrap();
            fs::create_dir_all(codex.join("2026/11/19")).unwrap();
            fs::create_dir_all(&workspace).unwrap();
            let project = coterm_contracts::dto::Project {
                id: "project-one".into(),
                name: "Workspace".into(),
                workspace_path: workspace.to_string_lossy().into_owned(),
                pinned: false,
                order: 0,
                archived: false,
                created_at: "2026-11-19T00:00:00.000Z".into(),
                updated_at: "2026-11-19T00:00:00.000Z".into(),
            };
            Self {
                db: root.path().join("session-index.sqlite"),
                _root: root,
                claude,
                codex,
                workspace,
                project,
            }
        }

        fn index(&self) -> SessionIndex {
            SessionIndex::new(&self.db, &self.claude)
                .with_codex_root(&self.codex)
                .with_throttle(std::time::Duration::ZERO)
        }

        fn write_claude(&self, name: &str, records: &[Value]) {
            write_jsonl(&self.claude.join("project-key").join(name), records);
        }

        fn write_codex(&self, name: &str, records: &[Value]) {
            write_jsonl(&self.codex.join("2026/11/19").join(name), records);
        }

        fn write_subagent(&self, parent: &str, name: &str, records: &[Value]) {
            write_jsonl(
                &self
                    .claude
                    .join("project-key")
                    .join(parent)
                    .join("subagents")
                    .join(name),
                records,
            );
        }
    }

    fn write_jsonl(path: &Path, records: &[Value]) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let body = records
            .iter()
            .map(|record| serde_json::to_string(record).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(path, format!("{body}\n")).unwrap();
    }

    fn claude(cwd: &Path, role: &str, text: &str) -> Value {
        json!({
            "type": role,
            "cwd": cwd,
            "message": {"role": role, "content": text, "model": "claude-sonnet-4-6"}
        })
    }

    #[test]
    fn workspace_session_index_reload_search_like_and_metadata_only_hits() {
        let fixture = Fixture::new();
        fixture.write_claude(
            "matched.jsonl",
            &[
                json!({"type": "ai-title", "aiTitle": "原始標題關鍵詞", "cwd": fixture.workspace}),
                claude(&fixture.workspace, "user", "幫我查台北天氣預報，企鵝南極"),
            ],
        );
        fixture.write_claude(
            "short.jsonl",
            &[claude(&fixture.workspace, "user", "企鵝南極")],
        );
        let outside = fixture.workspace.parent().unwrap().join("outside");
        fixture.write_claude("outside.jsonl", &[claude(&outside, "user", "台北天氣")]);

        let mut index = fixture.index();
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        let hits = index.search("台北天氣", std::slice::from_ref(&fixture.project), 20);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].native_session_id, "matched");
        assert_eq!(hits[0].project_id, fixture.project.id);
        assert!(hits[0].snippet.contains("台北"));
        assert_eq!(
            index
                .search("企鵝", std::slice::from_ref(&fixture.project), 20)
                .len(),
            2
        );
        assert!(
            index
                .search("台", std::slice::from_ref(&fixture.project), 20)
                .is_empty()
        );
        assert_eq!(
            index.search("標題關鍵詞", std::slice::from_ref(&fixture.project), 20)[0].title,
            "原始標題關鍵詞"
        );

        index.close();
        assert_eq!(
            index
                .search("台北天氣", std::slice::from_ref(&fixture.project), 20)
                .len(),
            1,
            "close/reopen must retain searchable sidecar contents"
        );
    }

    #[test]
    fn workspace_session_index_incremental_materialize_and_failed_file_tolerance() {
        let fixture = Fixture::new();
        fixture.write_claude(
            "grow.jsonl",
            &[claude(&fixture.workspace, "user", "初始訊息內容")],
        );
        let malformed = fixture.claude.join("project-key/0-malformed.jsonl");
        fs::write(&malformed, b"not-json\n\xff\xfe\n").unwrap();
        let mut index = fixture.index();
        let summary = index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        assert_eq!(summary.scanned, 2);
        assert_eq!(
            summary.indexed, 2,
            "malformed JSONL is a tolerated empty file"
        );
        assert!(
            index
                .search("獨特關鍵字甲", std::slice::from_ref(&fixture.project), 20)
                .is_empty()
        );

        use std::io::Write;
        let mut append = fs::OpenOptions::new()
            .append(true)
            .open(fixture.claude.join("project-key/grow.jsonl"))
            .unwrap();
        writeln!(
            append,
            "{}",
            json!({"cwd": fixture.workspace, "message": {"role": "user", "content": "後續討論獨特關鍵字甲"}})
        )
        .unwrap();
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        let hits = index.search("獨特關鍵字甲", std::slice::from_ref(&fixture.project), 1);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].native_session_id, "grow");
        assert_eq!(hits[0].title, "初始訊息內容");
        assert_eq!(hits[0].profile_id, "claude-official");
    }

    #[test]
    fn workspace_session_index_status_stats_and_subagent_attribution() {
        let fixture = Fixture::new();
        fixture.write_claude(
            "parent.jsonl",
            &[json!({
                "cwd": fixture.workspace,
                "message": {"role": "assistant", "content": "主回覆", "model": "my-glm-legacy",
                    "usage": {"input_tokens": 100, "output_tokens": 50,
                        "cache_read_input_tokens": 10, "cache_creation_input_tokens": 5}}
            })],
        );
        fixture.write_subagent(
            "parent",
            "agent.jsonl",
            &[
                json!({"message": {"role": "user", "content": "子代理獨特關鍵字丁"}}),
                json!({"message": {"role": "assistant", "content": "子代理回覆",
                    "usage": {"input_tokens": 30, "output_tokens": 20}}}),
            ],
        );
        let mut index = fixture.index();
        assert_eq!(index.status().last_completed_at, None);
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        assert!(!index.status().syncing);
        assert!(index.status().last_completed_at.is_some());
        assert_eq!(
            index.search("關鍵字丁", std::slice::from_ref(&fixture.project), 20)[0]
                .native_session_id,
            "parent"
        );
        assert_eq!(
            index.stats(&["parent", "missing"])["parent"],
            SessionTokenStats {
                tokens_in: 130,
                tokens_out: 70,
                cache_read: 10,
                cache_creation: 5,
            }
        );
        assert_eq!(
            index.search("主回覆", std::slice::from_ref(&fixture.project), 20)[0].profile_id,
            "claude-local-main"
        );
    }

    #[test]
    fn workspace_session_index_codex_rollout_and_token_counts() {
        let fixture = Fixture::new();
        let id = "7dda5fbd-1b2e-4d03-92ab-fe861644b85e";
        fixture.write_codex(
            &format!("rollout-2026-11-19T00-00-00-{id}.jsonl"),
            &[
                json!({"timestamp": "2026-11-19T00:00:00.000Z", "type": "session_meta",
                    "payload": {"cwd": fixture.workspace}}),
                json!({"timestamp": "2026-11-19T00:00:01.000Z", "type": "response_item",
                    "payload": {"type": "message", "role": "user", "model": "gpt-test",
                        "content": [{"type": "input_text", "text": "Codex 獨特查詢內容"}]}}),
                json!({"type": "event_msg", "payload": {"type": "token_count", "info": {
                    "last_token_usage": {"input_tokens": 40, "output_tokens": 12,
                        "cached_input_tokens": 8}
                }}}),
            ],
        );
        let mut index = fixture.index();
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        let hits = index.search("獨特查詢", std::slice::from_ref(&fixture.project), 20);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].native_session_id, id);
        assert_eq!(hits[0].profile_id, "codex-local-main");
        assert_eq!(
            index.stats(&[id])[id],
            SessionTokenStats {
                tokens_in: 40,
                tokens_out: 12,
                cache_read: 8,
                cache_creation: 0,
            }
        );
    }

    #[test]
    fn workspace_session_index_stale_removal_cleans_main_and_preserves_parent() {
        let fixture = Fixture::new();
        fixture.write_claude(
            "ghost.jsonl",
            &[claude(&fixture.workspace, "user", "幽靈清理獨特關鍵字庚")],
        );
        fixture.write_claude(
            "parent.jsonl",
            &[claude(&fixture.workspace, "user", "主 session 訊息辛")],
        );
        fixture.write_subagent(
            "parent",
            "agent-delete.jsonl",
            &[claude(&fixture.workspace, "user", "子代理獨特關鍵字壬")],
        );
        let mut index = fixture.index();
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        fs::remove_file(fixture.claude.join("project-key/ghost.jsonl")).unwrap();
        let summary = index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        assert_eq!(summary.removed, 1);
        assert!(
            index
                .search("關鍵字庚", std::slice::from_ref(&fixture.project), 20)
                .is_empty()
        );
        assert!(!index.stats(&["ghost"]).contains_key("ghost"));

        fs::remove_file(
            fixture
                .claude
                .join("project-key/parent/subagents/agent-delete.jsonl"),
        )
        .unwrap();
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        assert_eq!(
            index
                .search("訊息辛", std::slice::from_ref(&fixture.project), 20)
                .len(),
            1
        );
        assert!(
            index
                .search("關鍵字壬", std::slice::from_ref(&fixture.project), 20)
                .is_empty()
        );
    }

    #[test]
    fn workspace_session_index_generation_rebuild_and_truncation_reconcile() {
        let fixture = Fixture::new();
        let connection = Connection::open(&fixture.db).unwrap();
        connection
            .execute_batch("PRAGMA user_version=1; CREATE TABLE sessions(old TEXT);")
            .unwrap();
        drop(connection);
        fixture.write_claude(
            "rebuild.jsonl",
            &[claude(&fixture.workspace, "user", "原本內容很長")],
        );
        let mut index = fixture.index();
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        // Force a smaller replacement even on filesystems with coarse mtimes.
        write_jsonl(
            &fixture.claude.join("project-key/rebuild.jsonl"),
            &[claude(&fixture.workspace, "user", "新內容")],
        );
        index.sync(std::slice::from_ref(&fixture.project)).unwrap();
        assert!(
            index
                .search("原本內容", std::slice::from_ref(&fixture.project), 20)
                .is_empty()
        );
        assert_eq!(
            index
                .search("新內容", std::slice::from_ref(&fixture.project), 20)
                .len(),
            1
        );
        assert!(index.stats(&["rebuild"]).contains_key("rebuild"));
    }
}
