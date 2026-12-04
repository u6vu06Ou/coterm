//! Disposable FTS5 index for saved browser pages.
//!
//! This sidecar DB is a bounded cache, not Coterm's conversation ledger. Its
//! schema and file name stay compatible with the TypeScript browser runtime.

use std::{
    collections::HashSet,
    fs,
    path::{Path, PathBuf},
    sync::Mutex,
    time::{SystemTime, UNIX_EPOCH},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use url::Url;

use crate::errors::BrowserActionErrorCode;
use crate::{BrowserDocument, errors::BrowserServiceError};

const SCHEMA_VERSION: i32 = 1;
const MAX_CHUNK_CHARS: usize = 1_200;
const RETENTION_DAYS: i64 = 90;
const RETENTION_MAX_PAGES: i64 = 2_000;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserChunk {
    pub page_id: String,
    pub anchor: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserIndexPage {
    pub id: String,
    pub url: String,
    pub host: String,
    pub title: String,
    pub fetched_at: i64,
    pub sha256: String,
    pub md_path: String,
    pub text_len: i64,
    pub project_id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserSearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
    pub source_file: String,
    pub chunk_id: String,
    pub score: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRelatedPage {
    pub title: String,
    pub url: String,
    pub direction: String,
}

pub struct BrowserIndexUpsert<'a> {
    pub url: &'a str,
    pub host: &'a str,
    pub title: &'a str,
    pub sha256: &'a str,
    pub md_path: &'a str,
    pub text_len: usize,
    pub project_id: Option<&'a str>,
    pub document: &'a BrowserDocument,
}

#[derive(Clone, Copy)]
pub struct BrowserIndexSearch<'a> {
    pub query: &'a str,
    pub host: Option<&'a str>,
    pub project_id: Option<&'a str>,
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, Default)]
pub struct BrowserRelatedQuery<'a> {
    pub url: Option<&'a str>,
    pub page_id: Option<&'a str>,
    pub same_host_only: bool,
    pub limit: Option<usize>,
}

pub struct BrowserIndex {
    db_path: PathBuf,
    db: Mutex<Option<Connection>>,
}

impl BrowserIndex {
    pub fn new(db_path: impl Into<PathBuf>) -> Self {
        Self {
            db_path: db_path.into(),
            db: Mutex::new(None),
        }
    }

    pub fn close(&self) {
        if let Ok(mut db) = self.db.lock() {
            let _ = db.take();
        }
    }

    pub fn find_by_url(&self, url: &str) -> Result<Option<BrowserIndexPage>, BrowserServiceError> {
        self.with_db(|db| {
            db.query_row(
                "SELECT id, url, host, title, fetched_at, sha256, md_path, text_len, project_id FROM pages WHERE url = ?1",
                [url],
                index_page,
            ).optional()
        })
    }

    pub fn upsert_page(
        &self,
        input: BrowserIndexUpsert<'_>,
    ) -> Result<String, BrowserServiceError> {
        self.upsert_page_at(input, now_ms())
    }

    pub(crate) fn links_match(
        &self,
        page_id: &str,
        url: &str,
        document: &BrowserDocument,
    ) -> Result<bool, BrowserServiceError> {
        self.with_db(|db| links_match_in_db(db, page_id, url, document))
    }

    fn upsert_page_at(
        &self,
        input: BrowserIndexUpsert<'_>,
        fetched_at: i64,
    ) -> Result<String, BrowserServiceError> {
        self.with_db(|db| {
            let existing = db.query_row(
                "SELECT id, sha256 FROM pages WHERE url = ?1",
                [input.url],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
            ).optional()?;
            if let Some((id, sha256)) = &existing
                && sha256 == input.sha256
                && links_match_in_db(db, id, input.url, input.document)?
            {
                db.execute(
                    "UPDATE pages SET fetched_at = ?1, title = ?2, host = ?3,
                     md_path = ?4, text_len = ?5, project_id = ?6 WHERE id = ?7",
                    params![
                        fetched_at,
                        input.title,
                        input.host,
                        input.md_path,
                        input.text_len.min(i64::MAX as usize) as i64,
                        input.project_id,
                        id,
                    ],
                )?;
                return Ok(id.clone());
            }
            let id = existing.map_or_else(|| page_id(input.url), |(id, _)| id);
            let transaction = db.transaction()?;
            if transaction.query_row("SELECT 1 FROM pages WHERE id = ?1", [&id], |_| Ok(())).optional()?.is_some() {
                transaction.execute("DELETE FROM chunks_fts WHERE page_id = ?1", [&id])?;
                transaction.execute("DELETE FROM links WHERE from_page = ?1", [&id])?;
            }
            transaction.execute(
                "INSERT INTO pages (id, url, host, title, fetched_at, sha256, md_path, text_len, project_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT(id) DO UPDATE SET
                   url=excluded.url, host=excluded.host, title=excluded.title,
                   fetched_at=excluded.fetched_at, sha256=excluded.sha256,
                   md_path=excluded.md_path, text_len=excluded.text_len,
                   project_id=excluded.project_id",
                params![
                    id,
                    input.url,
                    input.host,
                    input.title,
                    fetched_at,
                    input.sha256,
                    input.md_path,
                    input.text_len.min(i64::MAX as usize) as i64,
                    input.project_id,
                ],
            )?;
            {
                let mut insert_chunk = transaction.prepare(
                    "INSERT INTO chunks_fts (page_id, anchor, text) VALUES (?1, ?2, ?3)",
                )?;
                for chunk in chunk_document(&id, input.document) {
                    insert_chunk.execute(params![chunk.page_id, chunk.anchor, chunk.text])?;
                }
                let mut insert_link = transaction.prepare(
                    "INSERT INTO links (from_page, to_url) VALUES (?1, ?2)",
                )?;
                for resolved in resolved_links(input.url, input.document) {
                    insert_link.execute(params![id, resolved])?;
                }
            }
            transaction.commit()?;
            self.enforce_retention_at(db, fetched_at);
            Ok(id)
        })
    }

    /// Search failures degrade to an empty local-cache result. They never
    /// expose SQL text, host paths, or a previously indexed page body.
    pub fn search(&self, input: BrowserIndexSearch<'_>) -> Vec<BrowserSearchResult> {
        let query = input.query.trim();
        if query.chars().count() < 2 {
            return Vec::new();
        }
        self.with_db(|db| {
            let rows = if query.chars().count() >= 3 {
                let phrase = format!("\"{}\"", query.replace('"', "\"\""));
                db.prepare(
                    "SELECT page_id, anchor, snippet(chunks_fts, 2, '', '', '…', 12) AS snip, rank
                     FROM chunks_fts WHERE chunks_fts MATCH ?1 ORDER BY rank LIMIT 200",
                )?
                .query_map([&phrase], search_row)?
                .collect::<Result<Vec<_>, _>>()?
            } else {
                let escaped = query.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_");
                let pattern = format!("%{escaped}%");
                db.prepare(
                    "SELECT page_id, anchor, substr(text, max(1, instr(lower(text), lower(?1)) - 30), 80) AS snip, 0 AS rank
                     FROM chunks_fts WHERE text LIKE ?2 ESCAPE '\\' LIMIT 200",
                )?
                .query_map(params![query, pattern], search_row)?
                .collect::<Result<Vec<_>, _>>()?
            };
            let mut hits = Vec::new();
            let mut seen = HashSet::new();
            let mut page_statement = db.prepare(
                "SELECT url, title, host, project_id, md_path FROM pages WHERE id = ?1",
            )?;
            for row in rows {
                let (page_id, anchor, snippet, rank) = row;
                if !seen.insert(format!("{page_id}:{anchor}")) {
                    continue;
                }
                let Some((url, title, host, project_id, source_file)) = page_statement.query_row(
                    [&page_id],
                    |row| Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, String>(4)?,
                    )),
                ).optional()? else {
                    continue;
                };
                if input.host.filter(|expected| !expected.is_empty()).is_some_and(|expected| expected != host)
                    || input.project_id.filter(|expected| !expected.is_empty()).is_some_and(|expected| Some(expected) != project_id.as_deref())
                {
                    continue;
                }
                hits.push(BrowserSearchResult {
                    title: if title.is_empty() { url.clone() } else { title },
                    url,
                    snippet,
                    source_file,
                    chunk_id: if anchor.is_empty() { page_id } else { anchor },
                    score: if rank == 0.0 { 1.0 } else { 1.0 / (1.0 + rank.abs()) },
                });
            }
            hits.sort_by(|left, right| {
                right.score.total_cmp(&left.score).then_with(|| left.title.cmp(&right.title))
            });
            hits.truncate(input.limit.unwrap_or(20));
            Ok(hits)
        }).unwrap_or_default()
    }

    pub fn related(&self, input: BrowserRelatedQuery<'_>) -> Vec<BrowserRelatedPage> {
        if input.url.is_none() && input.page_id.is_none() {
            return Vec::new();
        }
        self.with_db(|db| {
            let mut page_id = input.page_id.map(str::to_owned);
            let mut page_url = None;
            if page_id.is_none() {
                let Some(url) = input.url else {
                    return Ok(Vec::new());
                };
                let Some(row) = db
                    .query_row("SELECT id, url FROM pages WHERE url = ?1", [url], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    })
                    .optional()?
                else {
                    return Ok(Vec::new());
                };
                page_id = Some(row.0);
                page_url = Some(row.1);
            } else if let Some(id) = &page_id {
                page_url = db
                    .query_row("SELECT url FROM pages WHERE id = ?1", [id], |row| {
                        row.get(0)
                    })
                    .optional()?;
            }
            let Some(page_id) = page_id else {
                return Ok(Vec::new());
            };
            let target_host = if input.same_host_only {
                db.query_row("SELECT host FROM pages WHERE id = ?1", [&page_id], |row| {
                    row.get::<_, String>(0)
                })
                .optional()?
            } else {
                None
            };
            let limit = input.limit.unwrap_or(20).min(i64::MAX as usize) as i64;
            let out = if let Some(host) = &target_host {
                db.prepare(
                    "SELECT p.title, p.url FROM links l JOIN pages p ON p.url = l.to_url
                     WHERE l.from_page = ?1 AND p.host = ?2 LIMIT ?3",
                )?
                .query_map(params![page_id, host, limit], related_row)?
                .collect::<Result<Vec<_>, _>>()?
            } else {
                db.prepare(
                    "SELECT p.title, p.url FROM links l JOIN pages p ON p.url = l.to_url
                     WHERE l.from_page = ?1 LIMIT ?2",
                )?
                .query_map(params![page_id, limit], related_row)?
                .collect::<Result<Vec<_>, _>>()?
            };
            let incoming_url = page_url.unwrap_or_default();
            let incoming = match (&target_host, incoming_url.is_empty()) {
                (Some(host), false) => db
                    .prepare(
                        "SELECT p.title, p.url FROM links l JOIN pages p ON p.id = l.from_page
                     WHERE l.to_url = ?1 AND p.host = ?2 AND p.url <> ?3 LIMIT ?4",
                    )?
                    .query_map(
                        params![incoming_url, host, incoming_url, limit],
                        related_row,
                    )?
                    .collect::<Result<Vec<_>, _>>()?,
                (None, false) => db
                    .prepare(
                        "SELECT p.title, p.url FROM links l JOIN pages p ON p.id = l.from_page
                     WHERE l.to_url = ?1 AND p.url <> ?2 LIMIT ?3",
                    )?
                    .query_map(params![incoming_url, incoming_url, limit], related_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                (Some(host), true) => db
                    .prepare(
                        "SELECT p.title, p.url FROM links l JOIN pages p ON p.id = l.from_page
                     WHERE l.to_url = ?1 AND p.host = ?2 LIMIT ?3",
                    )?
                    .query_map(params![incoming_url, host, limit], related_row)?
                    .collect::<Result<Vec<_>, _>>()?,
                (None, true) => db
                    .prepare(
                        "SELECT p.title, p.url FROM links l JOIN pages p ON p.id = l.from_page
                     WHERE l.to_url = ?1 LIMIT ?2",
                    )?
                    .query_map(params![incoming_url, limit], related_row)?
                    .collect::<Result<Vec<_>, _>>()?,
            };
            let mut seen = HashSet::new();
            let mut results = Vec::new();
            for (title, url, direction) in out
                .into_iter()
                .map(|(title, url)| (title, url, "out"))
                .chain(incoming.into_iter().map(|(title, url)| (title, url, "in")))
            {
                if seen.insert(url.clone()) {
                    results.push(BrowserRelatedPage {
                        title: if title.is_empty() { url.clone() } else { title },
                        url,
                        direction: direction.to_owned(),
                    });
                }
            }
            results.truncate(input.limit.unwrap_or(20));
            Ok(results)
        })
        .unwrap_or_default()
    }

    fn with_db<T>(
        &self,
        operation: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Result<T, BrowserServiceError> {
        let mut db = self.db.lock().map_err(|_| internal_error())?;
        if db.is_none() {
            match self.connect() {
                Ok(connection) => *db = Some(connection),
                Err(error) if recoverable(&error) => {
                    self.delete_db_files();
                    *db = Some(self.connect().map_err(|_| internal_error())?);
                }
                Err(_) => return Err(internal_error()),
            }
        }
        operation(db.as_mut().expect("connection opened above")).map_err(|_| internal_error())
    }

    fn connect(&self) -> rusqlite::Result<Connection> {
        let db = Connection::open(&self.db_path)?;
        configure(&db)?;
        let version: i32 = db.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version < SCHEMA_VERSION {
            drop(db);
            self.delete_db_files();
            let fresh = Connection::open(&self.db_path)?;
            configure(&fresh)?;
            create_schema(&fresh)?;
            fresh.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            return Ok(fresh);
        }
        create_schema(&db)?;
        Ok(db)
    }

    fn delete_db_files(&self) {
        for suffix in ["", "-wal", "-shm"] {
            let _ = fs::remove_file(PathBuf::from(format!(
                "{}{suffix}",
                self.db_path.to_string_lossy()
            )));
        }
    }

    fn enforce_retention_at(&self, db: &mut Connection, now: i64) {
        // Retention is best-effort after a committed upsert, matching the
        // original disposable-cache behavior. No error/page body reaches logs.
        let _ = self.try_enforce_retention_at(db, now);
    }

    fn try_enforce_retention_at(&self, db: &mut Connection, now: i64) -> rusqlite::Result<()> {
        let cutoff = now.saturating_sub(RETENTION_DAYS * 86_400_000);
        let stale = eviction_rows(db, "fetched_at < ?1", params![cutoff])?;
        if !stale.is_empty() {
            evict(db, &stale)?;
        }
        let count: i64 = db.query_row("SELECT COUNT(*) FROM pages", [], |row| row.get(0))?;
        if count > RETENTION_MAX_PAGES {
            let excess = count - RETENTION_MAX_PAGES;
            let lru = db
                .prepare(
                    "SELECT id, COALESCE(md_path, '') FROM pages ORDER BY fetched_at ASC LIMIT ?1",
                )?
                .query_map([excess], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            evict(db, &lru)?;
        }
        Ok(())
    }
}

fn configure(db: &Connection) -> rusqlite::Result<()> {
    db.pragma_update(None, "journal_mode", "WAL")?;
    db.pragma_update(None, "busy_timeout", 5_000)?;
    db.pragma_update(None, "synchronous", "NORMAL")
}

fn create_schema(db: &Connection) -> rusqlite::Result<()> {
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS pages (
           id TEXT PRIMARY KEY, url TEXT UNIQUE, host TEXT, title TEXT,
           fetched_at INTEGER NOT NULL DEFAULT 0, sha256 TEXT, md_path TEXT,
           text_len INTEGER NOT NULL DEFAULT 0, project_id TEXT
         );
         CREATE VIRTUAL TABLE IF NOT EXISTS chunks_fts USING fts5(
           page_id UNINDEXED, anchor UNINDEXED, text, tokenize='trigram'
         );
         CREATE TABLE IF NOT EXISTS links (
           from_page TEXT NOT NULL, to_url TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_pages_host ON pages(host);
         CREATE INDEX IF NOT EXISTS idx_pages_fetched ON pages(fetched_at);
         CREATE INDEX IF NOT EXISTS idx_links_from ON links(from_page);
         CREATE INDEX IF NOT EXISTS idx_links_to ON links(to_url);",
    )
}

fn index_page(row: &rusqlite::Row<'_>) -> rusqlite::Result<BrowserIndexPage> {
    Ok(BrowserIndexPage {
        id: row.get(0)?,
        url: row.get(1)?,
        host: row.get(2)?,
        title: row.get(3)?,
        fetched_at: row.get(4)?,
        sha256: row.get(5)?,
        md_path: row.get(6)?,
        text_len: row.get(7)?,
        project_id: row.get(8)?,
    })
}

type RawSearchRow = (String, String, String, f64);
fn search_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawSearchRow> {
    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
}

fn related_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<(String, String)> {
    Ok((row.get(0)?, row.get(1)?))
}

fn eviction_rows<P: rusqlite::Params>(
    db: &Connection,
    predicate: &str,
    parameters: P,
) -> rusqlite::Result<Vec<(String, String)>> {
    db.prepare(&format!(
        "SELECT id, COALESCE(md_path, '') FROM pages WHERE {predicate} ORDER BY fetched_at ASC"
    ))?
    .query_map(parameters, |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?
    .collect()
}

fn evict(db: &mut Connection, rows: &[(String, String)]) -> rusqlite::Result<()> {
    let transaction = db.transaction()?;
    for (id, _) in rows {
        transaction.execute("DELETE FROM chunks_fts WHERE page_id = ?1", [id])?;
        transaction.execute("DELETE FROM links WHERE from_page = ?1", [id])?;
        transaction.execute("DELETE FROM pages WHERE id = ?1", [id])?;
    }
    transaction.commit()?;
    purge_files(rows);
    Ok(())
}

fn purge_files(rows: &[(String, String)]) {
    for (_, markdown) in rows {
        if markdown.is_empty() {
            continue;
        }
        let path = Path::new(markdown);
        let _ = fs::remove_file(path);
        if let Some(path) = path.to_str().and_then(|path| path.strip_suffix(".md")) {
            let _ = fs::remove_file(format!("{path}.json"));
        }
    }
}

fn resolved_links(url: &str, document: &BrowserDocument) -> Vec<String> {
    let Ok(base) = Url::parse(url) else {
        return Vec::new();
    };
    document
        .links
        .iter()
        .filter_map(|link| base.join(&link.url).ok())
        .map(|resolved| resolved.to_string())
        .filter(|resolved| resolved != url)
        .collect()
}

fn links_match_in_db(
    db: &Connection,
    page_id: &str,
    url: &str,
    document: &BrowserDocument,
) -> rusqlite::Result<bool> {
    let indexed = db
        .prepare("SELECT to_url FROM links WHERE from_page = ?1 ORDER BY rowid")?
        .query_map([page_id], |row| row.get::<_, String>(0))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(indexed == resolved_links(url, document))
}

fn chunk_document(page_id: &str, document: &BrowserDocument) -> Vec<BrowserChunk> {
    let mut sections = Vec::new();
    if document.headings.is_empty() {
        sections.push(("top".to_owned(), document.text.clone()));
    } else {
        let mut headings = document
            .headings
            .iter()
            .enumerate()
            .map(|(index, heading)| {
                let anchor = heading
                    .anchor
                    .clone()
                    .filter(|anchor| !anchor.is_empty())
                    .or_else(|| {
                        let slug = slugify(&heading.text);
                        (!slug.is_empty()).then_some(slug)
                    })
                    .unwrap_or_else(|| format!("h{}", index + 1));
                let position = document
                    .text
                    .find(&heading.text)
                    .map(|byte| document.text[..byte].encode_utf16().count())
                    .unwrap_or(0);
                (position, index, anchor)
            })
            .collect::<Vec<_>>();
        headings.sort_by_key(|(position, index, _)| (*position, *index));
        if let Some((first, _, _)) = headings.first()
            && *first > 0
        {
            sections.push(("top".to_owned(), utf16_slice(&document.text, 0, *first)));
        }
        for (index, (start, _, anchor)) in headings.iter().enumerate() {
            let end = headings
                .get(index + 1)
                .map_or(document.text.encode_utf16().count(), |(next, _, _)| *next);
            sections.push((anchor.clone(), utf16_slice(&document.text, *start, end)));
        }
    }
    let mut chunks = Vec::new();
    for (anchor, section) in sections {
        let section = section.trim();
        for text in utf16_chunks(section) {
            if !text.trim().is_empty() {
                chunks.push(BrowserChunk {
                    page_id: page_id.to_owned(),
                    anchor: anchor.clone(),
                    text,
                });
            }
        }
    }
    if chunks.is_empty() {
        chunks.push(BrowserChunk {
            page_id: page_id.to_owned(),
            anchor: "top".to_owned(),
            text: utf16_slice(&document.text, 0, MAX_CHUNK_CHARS),
        });
    }
    chunks
}

fn slugify(text: &str) -> String {
    let mut slug = String::new();
    let mut separator = false;
    for character in text.to_lowercase().chars() {
        if character.is_ascii_alphanumeric() {
            if separator && !slug.is_empty() {
                slug.push('-');
            }
            slug.push(character);
            separator = false;
        } else {
            separator = true;
        }
    }
    slug.truncate(80);
    slug.trim_matches('-').to_owned()
}

fn utf16_chunks(text: &str) -> Vec<String> {
    let mut chunks = Vec::new();
    let mut current = String::new();
    let mut units = 0;
    for character in text.chars() {
        let width = character.len_utf16();
        if units + width > MAX_CHUNK_CHARS && !current.is_empty() {
            chunks.push(std::mem::take(&mut current));
            units = 0;
        }
        current.push(character);
        units += width;
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

fn utf16_slice(text: &str, start: usize, end: usize) -> String {
    let mut units = 0;
    let mut slice = String::new();
    for character in text.chars() {
        let next = units + character.len_utf16();
        if next > start && units < end && units >= start && next <= end {
            slice.push(character);
        }
        units = next;
        if units >= end {
            break;
        }
    }
    slice
}

fn page_id(url: &str) -> String {
    let digest = Sha256::digest(url.as_bytes());
    digest[..8]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(crate) fn sha256(text: &str) -> String {
    let digest = Sha256::digest(text.as_bytes());
    digest.iter().map(|byte| format!("{byte:02x}")).collect()
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0)
}

pub(crate) fn internal_error() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::InternalError,
        "Browser artifact operation failed.",
    )
}

pub(crate) fn path_error(error: coterm_security::PathPolicyError) -> BrowserServiceError {
    match error {
        coterm_security::PathPolicyError::OutsideWorkspace => BrowserServiceError::policy_denied(
            "Browser artifact path is outside the allowed workspace.",
        ),
        coterm_security::PathPolicyError::DoesNotExist => BrowserServiceError::new(
            BrowserActionErrorCode::NotFound,
            "Browser artifact path is unavailable.",
        ),
    }
}

fn recoverable(error: &rusqlite::Error) -> bool {
    let message = error.to_string().to_lowercase();
    ["malformed", "not a database", "database disk image"]
        .iter()
        .any(|needle| message.contains(needle))
}

#[cfg(test)]
mod tests {

    use crate::{BrowserDocumentSource, markdown::BrowserDocument};
    use serde_json::{Map, Value};

    use super::*;

    fn document() -> BrowserDocument {
        BrowserDocument {
            version: 1,
            source: BrowserDocumentSource {
                url: "https://example.com/a".to_owned(),
                final_url: "https://example.com/a".to_owned(),
                title: "A".to_owned(),
                fetched_at: "now".to_owned(),
                content_type: None,
            },
            metadata: Map::<String, Value>::new(),
            headings: vec![],
            paragraphs: vec![],
            lists: vec![],
            tables: vec![],
            links: vec![],
            images: vec![],
            forms: Some(vec![]),
            text: "old body".to_owned(),
        }
    }

    #[test]
    fn browser_artifacts_retention_removes_expired_and_lru_rows() {
        let sandbox = tempfile::tempdir().unwrap();
        let index = BrowserIndex::new(sandbox.path().join("browser-index.sqlite"));
        let document = document();
        let input = BrowserIndexUpsert {
            url: "https://example.com/old",
            host: "example.com",
            title: "Old",
            sha256: "one",
            md_path: "",
            text_len: 8,
            project_id: None,
            document: &document,
        };
        index.upsert_page_at(input, 0).unwrap();
        index
            .upsert_page_at(
                BrowserIndexUpsert {
                    url: "https://example.com/fresh",
                    host: "example.com",
                    title: "Fresh",
                    sha256: "two",
                    md_path: "",
                    text_len: 8,
                    project_id: None,
                    document: &document,
                },
                RETENTION_DAYS * 86_400_000 + 1,
            )
            .unwrap();
        assert!(
            index
                .find_by_url("https://example.com/old")
                .unwrap()
                .is_none()
        );

        let count = index
            .with_db(|db| {
                let transaction = db.transaction()?;
                for number in 0..=RETENTION_MAX_PAGES {
                    transaction.execute(
                        "INSERT INTO pages (id, url, fetched_at) VALUES (?1, ?2, ?3)",
                        params![
                            format!("page-{number}"),
                            format!("https://example.com/{number}"),
                            number
                        ],
                    )?;
                }
                transaction.commit()?;
                index
                    .try_enforce_retention_at(db, RETENTION_DAYS * 86_400_000 + 1)
                    .unwrap();
                db.query_row("SELECT COUNT(*) FROM pages", [], |row| row.get::<_, i64>(0))
            })
            .unwrap();
        assert_eq!(count, RETENTION_MAX_PAGES);
    }

    #[test]
    fn browser_artifacts_chunking_preserves_anchors_and_unicode_boundaries() {
        let mut document = document();
        document.text = format!("Article\n{}", "界".repeat(MAX_CHUNK_CHARS * 2 + 1));
        document.headings = vec![crate::BrowserHeading {
            level: 1,
            text: "Article".to_owned(),
            anchor: None,
        }];
        let chunks = chunk_document("page", &document);
        assert_eq!(chunks.len(), 3);
        assert!(
            chunks
                .iter()
                .all(|chunk| chunk.anchor == "article" && !chunk.text.contains('\u{fffd}'))
        );
        assert_eq!(
            chunks
                .iter()
                .map(|chunk| chunk.text.encode_utf16().count())
                .sum::<usize>(),
            document.text.encode_utf16().count()
        );

        document.text = "😀".repeat(MAX_CHUNK_CHARS * 2 + 1);
        document.headings.clear();
        let astral = chunk_document("page", &document);
        assert_eq!(astral.len(), 5);
        assert!(
            astral
                .iter()
                .all(|chunk| chunk.text.encode_utf16().count() <= MAX_CHUNK_CHARS)
        );
        assert_eq!(
            astral
                .iter()
                .map(|chunk| chunk.text.as_str())
                .collect::<String>(),
            document.text
        );
        assert_eq!(
            astral
                .iter()
                .map(|chunk| chunk.text.chars().count())
                .sum::<usize>(),
            MAX_CHUNK_CHARS * 2 + 1
        );

        let mut empty = document;
        empty.text = String::new();
        empty.headings.clear();
        assert_eq!(
            chunk_document("page", &empty),
            vec![BrowserChunk {
                page_id: "page".to_owned(),
                anchor: "top".to_owned(),
                text: String::new(),
            }]
        );
    }
}
