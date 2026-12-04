//! Conservative Claude/Codex/AGY transcript-file discovery and successor following.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{File, Metadata};
use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, Datelike, Local, NaiveDateTime, TimeZone, Utc};
use rusqlite::{Connection, OpenFlags, Row, params, types::ValueRef};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const SUCCESSOR_SLACK_MS: i64 = 5_000;
const SESSION_START_SLACK_MS: i64 = 60_000;
const META_HEAD_BYTES: usize = 1_048_576;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SessionProvider {
    Claude,
    Codex,
    Agy,
    Unsupported,
}

impl std::fmt::Display for SessionProvider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Unsupported => "unsupported",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SessionBinding {
    NativeId,
    CwdStartTime,
    None,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionStatus {
    Ready,
    Pending,
    NotFound,
    Ambiguous,
    Unsupported,
    Empty,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalSessionDescriptor {
    pub terminal_id: String,
    pub cwd: String,
    pub started_at: String,
    pub native_session_id: Option<String>,
    pub provider: SessionProvider,
    #[serde(default)]
    pub reserved_session_ids: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ResolvedSessionFile {
    pub status: SessionStatus,
    pub provider: SessionProvider,
    pub file: Option<PathBuf>,
    pub binding: SessionBinding,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason_code: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rebound_session_id: Option<String>,
}

impl ResolvedSessionFile {
    fn unresolved(
        status: SessionStatus,
        provider: SessionProvider,
        binding: SessionBinding,
        reason_code: &str,
    ) -> Self {
        Self {
            status,
            provider,
            file: None,
            binding,
            reason_code: Some(reason_code.to_owned()),
            rebound_session_id: None,
        }
    }

    fn ready(provider: SessionProvider, file: PathBuf, binding: SessionBinding) -> Self {
        Self {
            status: SessionStatus::Ready,
            provider,
            file: Some(file),
            binding,
            reason_code: None,
            rebound_session_id: None,
        }
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    file: PathBuf,
    mtime_ms: i64,
    born_ms: i64,
}

#[derive(Debug, Clone)]
struct AgyCandidate {
    conversation_id: String,
    file: PathBuf,
    status: Option<String>,
    last_modified_ms: Option<i64>,
    last_user_input_ms: Option<i64>,
    mtime_ms: i64,
    born_ms: i64,
}

impl AgyCandidate {
    fn matches_start(&self, cutoff_ms: i64) -> bool {
        [
            self.last_modified_ms,
            self.last_user_input_ms,
            (self.mtime_ms > 0).then_some(self.mtime_ms),
            (self.born_ms > 0).then_some(self.born_ms),
        ]
        .into_iter()
        .flatten()
        .any(|timestamp| timestamp >= cutoff_ms)
    }

    fn distance_from_start(&self, started_ms: i64) -> u64 {
        self.last_user_input_ms
            .or((self.born_ms > 0).then_some(self.born_ms))
            .or(self.last_modified_ms)
            .or((self.mtime_ms > 0).then_some(self.mtime_ms))
            .unwrap_or(started_ms)
            .abs_diff(started_ms)
    }
}

pub fn session_id_from_file(file: impl AsRef<Path>, provider: SessionProvider) -> Option<String> {
    let name = file.as_ref().file_name()?.to_str()?;
    match provider {
        SessionProvider::Claude => {
            let id = name.strip_suffix(".jsonl").unwrap_or(name);
            (id.len() <= 200
                && !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
            .then(|| id.to_owned())
        }
        SessionProvider::Codex => {
            let id = name.strip_suffix(".jsonl")?;
            let tail = id.get(id.len().checked_sub(36)?..)?;
            (tail.len() == 36
                && matches!(tail.as_bytes()[8], b'-')
                && matches!(tail.as_bytes()[13], b'-')
                && matches!(tail.as_bytes()[18], b'-')
                && matches!(tail.as_bytes()[23], b'-')
                && tail.bytes().enumerate().all(|(index, byte)| {
                    matches!(index, 8 | 13 | 18 | 23) || byte.is_ascii_hexdigit()
                })
                && id.len() > 36)
                .then(|| tail.to_owned())
        }
        SessionProvider::Agy => {
            if !matches!(name, "transcript_full.jsonl" | "transcript.jsonl") {
                return None;
            }
            let conversation_directory = file.as_ref().parent()?.parent()?.parent()?;
            if conversation_directory.parent()?.file_name()?.to_str()? != "brain"
                || file.as_ref().parent()?.file_name()?.to_str()? != "logs"
                || file.as_ref().parent()?.parent()?.file_name()?.to_str()? != ".system_generated"
            {
                return None;
            }
            let id = conversation_directory.file_name()?.to_str()?;
            valid_agy_conversation_id(id).then(|| id.to_owned())
        }
        SessionProvider::Unsupported => None,
    }
}

fn valid_agy_conversation_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 200
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

/// Resolve the preferable complete AGY transcript before the lossy summary log.
pub fn agy_transcript_path(agy_root: &Path, conversation_id: &str) -> Option<PathBuf> {
    if !valid_agy_conversation_id(conversation_id) {
        return None;
    }
    let logs = agy_root
        .join("brain")
        .join(conversation_id)
        .join(".system_generated")
        .join("logs");
    ["transcript_full.jsonl", "transcript.jsonl"]
        .into_iter()
        .map(|name| logs.join(name))
        .find(|file| file.is_file())
}

fn session_id_of(file: &Path) -> String {
    file.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub fn munge_claude_cwd(cwd: &str) -> String {
    cwd.chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

/// Canonical textual path used by session discovery. It never hits the file
/// system: a stale session cwd may no longer exist. Windows comparisons retain
/// the original case/separator and Google Drive junction-alias tolerance.
pub fn canonical_path(value: &str) -> String {
    let value = if value.len() >= "g:\\雲端硬碟".len()
        && value
            .get(.."g:\\雲端硬碟".len())
            .is_some_and(|prefix| prefix.to_lowercase() == "g:\\雲端硬碟")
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
    let absolute = if value.is_empty()
        || (!Path::new(&value).is_absolute()
            && !value.starts_with(['/', '\\'])
            && !value.as_bytes().get(1).is_some_and(|byte| *byte == b':'))
    {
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

pub fn same_cwd(left: &str, right: &str) -> bool {
    canonical_path(left) == canonical_path(right)
}

/// Read-only projection of AGY's conversation summary row. Workspace URIs are
/// retained in their original form; use [`decode_agy_file_uri`] for cwd checks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyConversationMetadata {
    pub conversation_id: String,
    pub title: Option<String>,
    pub preview: Option<String>,
    pub workspace_uris: Vec<String>,
    pub status: Option<String>,
    pub last_modified_ms: Option<i64>,
    pub last_user_input_ms: Option<i64>,
    pub parent_conversation_id: Option<String>,
    pub nesting_depth: i64,
}

/// Query top-level conversations without creating or modifying AGY's database.
/// Missing databases, unexpected schemas, and malformed rows produce an empty
/// result so transcript discovery can retain its normal pending/not-found flow.
pub fn query_agy_conversations(agy_root: &Path) -> Vec<AgyConversationMetadata> {
    query_agy_conversation_rows(agy_root, None, true).unwrap_or_default()
}

/// Read one summary without requiring it to be a top-level conversation.
pub fn read_agy_conversation_metadata(
    agy_root: &Path,
    conversation_id: &str,
) -> Option<AgyConversationMetadata> {
    query_agy_conversation_rows(agy_root, Some(conversation_id), false)?
        .into_iter()
        .next()
}

fn query_agy_conversation_rows(
    agy_root: &Path,
    conversation_id: Option<&str>,
    top_level_only: bool,
) -> Option<Vec<AgyConversationMetadata>> {
    let connection = Connection::open_with_flags(
        agy_root.join("conversation_summaries.db"),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let mut statement = connection
        .prepare(
            "SELECT conversation_id, title, preview, workspace_uris, status, \
             last_modified_time, last_user_input_time, parent_conversation_id, nesting_depth \
             FROM conversation_summaries \
             WHERE (?1 IS NULL OR conversation_id = ?1) \
             AND (?2 = 0 OR (nesting_depth = 0 \
                 AND (parent_conversation_id = '' OR parent_conversation_id IS NULL))) \
             ORDER BY conversation_id",
        )
        .ok()?;
    let rows = statement
        .query_map(params![conversation_id, i64::from(top_level_only)], |row| {
            let workspace_uris = agy_row_string(row, 3)?
                .as_deref()
                .and_then(|value| serde_json::from_str::<Value>(value).ok())
                .and_then(|value| value.as_array().cloned())
                .unwrap_or_default()
                .into_iter()
                .filter_map(|value| value.as_str().map(ToOwned::to_owned))
                .collect();
            let last_modified_ms = agy_row_string(row, 5)?
                .as_deref()
                .and_then(parse_agy_timestamp_ms);
            let last_user_input_ms = agy_row_string(row, 6)?
                .as_deref()
                .and_then(parse_agy_timestamp_ms);
            Ok(AgyConversationMetadata {
                conversation_id: agy_row_string(row, 0)?.unwrap_or_default(),
                title: agy_row_string(row, 1)?,
                preview: agy_row_string(row, 2)?,
                workspace_uris,
                status: agy_row_string(row, 4)?,
                last_modified_ms,
                last_user_input_ms,
                parent_conversation_id: agy_row_string(row, 7)?,
                nesting_depth: row.get(8)?,
            })
        })
        .ok()?;
    Some(rows.filter_map(Result::ok).collect())
}

fn agy_row_string(row: &Row<'_>, index: usize) -> rusqlite::Result<Option<String>> {
    Ok(match row.get_ref(index)? {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Real(value) => Some(value.to_string()),
        ValueRef::Text(value) => std::str::from_utf8(value).ok().map(ToOwned::to_owned),
        ValueRef::Blob(value) => std::str::from_utf8(value).ok().map(ToOwned::to_owned),
    })
}

/// Decode a file URI into the textual path form expected by [`same_cwd`].
/// Invalid percent escapes and non-UTF-8 paths are rejected rather than being
/// silently compared as a different cwd.
pub fn decode_agy_file_uri(uri: &str) -> Option<String> {
    let rest = uri
        .get(..7)
        .filter(|scheme| scheme.eq_ignore_ascii_case("file://"))
        .map(|_| &uri[7..])?;
    let mut decoded = Vec::with_capacity(rest.len());
    let bytes = rest.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let high = hex_nibble(*bytes.get(index + 1)?)?;
            let low = hex_nibble(*bytes.get(index + 2)?)?;
            decoded.push((high << 4) | low);
            index += 3;
        } else {
            decoded.push(bytes[index]);
            index += 1;
        }
    }
    let mut decoded = String::from_utf8(decoded).ok()?;
    if decoded
        .get(.."localhost/".len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("localhost/"))
    {
        decoded.drain(.."localhost".len());
    }
    if decoded.starts_with('/') && windows_drive_path(&decoded[1..]) {
        decoded.remove(0);
    }
    Some(decoded)
}

fn windows_drive_path(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() >= 2
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && bytes
            .get(2)
            .is_none_or(|separator| matches!(separator, b'/' | b'\\'))
}

fn hex_nibble(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn parse_agy_timestamp_ms(value: &str) -> Option<i64> {
    let value = value.trim();
    if let Ok(timestamp) = DateTime::parse_from_rfc3339(value) {
        return Some(timestamp.timestamp_millis());
    }
    let zulu = value
        .strip_suffix(['Z', 'z'])
        .map(|prefix| format!("{prefix}+00:00"));
    for candidate in [value, zulu.as_deref().unwrap_or(value)] {
        for format in [
            "%Y-%m-%d %H:%M:%S%.f%:z",
            "%Y-%m-%d %H:%M:%S%.f %:z",
            "%Y-%m-%dT%H:%M:%S%.f%:z",
        ] {
            if let Ok(timestamp) = DateTime::parse_from_str(candidate, format) {
                return Some(timestamp.timestamp_millis());
            }
        }
    }
    for format in ["%Y-%m-%d %H:%M:%S%.f", "%Y-%m-%dT%H:%M:%S%.f"] {
        if let Ok(timestamp) = NaiveDateTime::parse_from_str(value, format) {
            return Some(Utc.from_utc_datetime(&timestamp).timestamp_millis());
        }
    }
    None
}

#[derive(Debug)]
pub struct TerminalSessionFileResolver {
    claude_projects_root: PathBuf,
    codex_sessions_root: PathBuf,
    agy_root: PathBuf,
    bindings: HashMap<String, PathBuf>,
}

impl TerminalSessionFileResolver {
    pub fn new(claude_projects_root: PathBuf, codex_sessions_root: PathBuf) -> Self {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .unwrap_or_default();
        Self {
            claude_projects_root,
            codex_sessions_root,
            agy_root: home.join(".gemini/antigravity-cli"),
            bindings: HashMap::new(),
        }
    }

    pub fn with_agy_root(mut self, agy_root: PathBuf) -> Self {
        self.agy_root = agy_root;
        self
    }

    pub fn forget(&mut self, terminal_id: &str) {
        self.bindings.remove(terminal_id);
    }

    pub fn resolve(&mut self, descriptor: &TerminalSessionDescriptor) -> ResolvedSessionFile {
        if descriptor.provider == SessionProvider::Unsupported {
            return ResolvedSessionFile::unresolved(
                SessionStatus::Unsupported,
                SessionProvider::Unsupported,
                SessionBinding::None,
                "provider_not_supported",
            );
        }
        if descriptor.cwd.is_empty() {
            return ResolvedSessionFile::unresolved(
                SessionStatus::NotFound,
                descriptor.provider,
                SessionBinding::None,
                "cwd_missing",
            );
        }
        match descriptor.provider {
            SessionProvider::Claude => self.resolve_claude(descriptor),
            SessionProvider::Codex => self.resolve_codex(descriptor),
            SessionProvider::Agy => self.resolve_agy(descriptor),
            SessionProvider::Unsupported => unreachable!("handled above"),
        }
    }

    fn resolve_agy(&mut self, descriptor: &TerminalSessionDescriptor) -> ResolvedSessionFile {
        if let Some(native_id) = descriptor.native_session_id.as_deref() {
            if let Some(file) = agy_transcript_path(&self.agy_root, native_id) {
                self.bindings
                    .insert(descriptor.terminal_id.clone(), file.clone());
                return ResolvedSessionFile::ready(
                    SessionProvider::Agy,
                    file,
                    SessionBinding::NativeId,
                );
            }
            let recent =
                parse_timestamp_ms(&descriptor.started_at).is_some_and(within_session_start_slack);
            return ResolvedSessionFile::unresolved(
                if recent {
                    SessionStatus::Pending
                } else {
                    SessionStatus::NotFound
                },
                SessionProvider::Agy,
                SessionBinding::NativeId,
                if recent {
                    "native_session_not_created"
                } else {
                    "native_session_not_found"
                },
            );
        }

        let Some(started_ms) = parse_timestamp_ms(&descriptor.started_at) else {
            return ResolvedSessionFile::unresolved(
                SessionStatus::NotFound,
                SessionProvider::Agy,
                SessionBinding::CwdStartTime,
                "invalid_started_at",
            );
        };
        let cutoff_ms = started_ms.saturating_sub(SESSION_START_SLACK_MS);
        let reserved: HashSet<String> = descriptor
            .reserved_session_ids
            .iter()
            .map(|id| id.to_lowercase())
            .collect();
        let mut candidates: Vec<AgyCandidate> = query_agy_conversations(&self.agy_root)
            .into_iter()
            .filter(|metadata| !reserved.contains(&metadata.conversation_id.to_lowercase()))
            .filter(|metadata| {
                metadata.workspace_uris.iter().any(|uri| {
                    decode_agy_file_uri(uri)
                        .is_some_and(|workspace| same_cwd(&workspace, &descriptor.cwd))
                })
            })
            .filter_map(|metadata| {
                let file = agy_transcript_path(&self.agy_root, &metadata.conversation_id)?;
                let file_metadata = std::fs::metadata(&file).ok()?;
                let candidate = AgyCandidate {
                    conversation_id: metadata.conversation_id,
                    file,
                    status: metadata.status,
                    last_modified_ms: metadata.last_modified_ms,
                    last_user_input_ms: metadata.last_user_input_ms,
                    mtime_ms: metadata_mtime_ms(&file_metadata),
                    born_ms: metadata_born_ms(&file_metadata),
                };
                candidate.matches_start(cutoff_ms).then_some(candidate)
            })
            .collect();

        match candidates.len() {
            0 => {
                let recent = within_session_start_slack(started_ms);
                ResolvedSessionFile::unresolved(
                    if recent {
                        SessionStatus::Pending
                    } else {
                        SessionStatus::NotFound
                    },
                    SessionProvider::Agy,
                    SessionBinding::CwdStartTime,
                    "no_matching_session",
                )
            }
            1 => self.select_agy_candidate(descriptor, candidates.remove(0)),
            _ => {
                let running: Vec<usize> = candidates
                    .iter()
                    .enumerate()
                    .filter(|(_, candidate)| {
                        candidate.status.as_deref() == Some("CASCADE_RUN_STATUS_RUNNING")
                    })
                    .map(|(index, _)| index)
                    .collect();
                if let [index] = running.as_slice() {
                    return self.select_agy_candidate(descriptor, candidates.remove(*index));
                }
                candidates.sort_by(|left, right| {
                    left.distance_from_start(started_ms)
                        .cmp(&right.distance_from_start(started_ms))
                        .then_with(|| left.conversation_id.cmp(&right.conversation_id))
                });
                let distance = candidates[0].distance_from_start(started_ms);
                let runner_up = candidates[1].distance_from_start(started_ms);
                if runner_up.saturating_sub(distance) >= SUCCESSOR_SLACK_MS as u64 {
                    let candidate = candidates.remove(0);
                    self.select_agy_candidate(descriptor, candidate)
                } else {
                    ResolvedSessionFile::unresolved(
                        SessionStatus::Ambiguous,
                        SessionProvider::Agy,
                        SessionBinding::CwdStartTime,
                        "multiple_matching_sessions",
                    )
                }
            }
        }
    }

    fn select_agy_candidate(
        &mut self,
        descriptor: &TerminalSessionDescriptor,
        candidate: AgyCandidate,
    ) -> ResolvedSessionFile {
        self.bindings
            .insert(descriptor.terminal_id.clone(), candidate.file.clone());
        let mut resolved = ResolvedSessionFile::ready(
            SessionProvider::Agy,
            candidate.file,
            SessionBinding::CwdStartTime,
        );
        resolved.rebound_session_id = Some(candidate.conversation_id);
        resolved
    }

    fn resolve_claude(&mut self, descriptor: &TerminalSessionDescriptor) -> ResolvedSessionFile {
        let folder = self
            .claude_projects_root
            .join(munge_claude_cwd(&descriptor.cwd));
        let started_ms = parse_timestamp_ms(&descriptor.started_at);
        let mut anchor = None;
        let mut binding = SessionBinding::CwdStartTime;
        let bound = self.bindings.get(&descriptor.terminal_id).cloned();
        let existing_bound = bound.filter(|path| path.is_file());
        if let Some(native_id) = descriptor.native_session_id.as_deref() {
            let file = folder.join(format!("{native_id}.jsonl"));
            anchor = if file.is_file() {
                existing_bound.clone().or(Some(file))
            } else {
                existing_bound.clone()
            };
            if anchor.is_none() {
                return ResolvedSessionFile::unresolved(
                    SessionStatus::Pending,
                    SessionProvider::Claude,
                    SessionBinding::NativeId,
                    "native_session_not_created",
                );
            }
            binding = SessionBinding::NativeId;
        }
        let candidates = list_jsonl(&folder);
        let reserved = self.reserved_files(descriptor, &candidates);
        if anchor.is_none() {
            anchor = existing_bound.or_else(|| {
                let live: Vec<_> = candidates
                    .iter()
                    .filter(|candidate| {
                        started_ms.is_none_or(|started| {
                            candidate.mtime_ms >= started - SESSION_START_SLACK_MS
                        }) && !reserved.contains(&path_key(&candidate.file))
                    })
                    .collect();
                match live.as_slice() {
                    [] => None,
                    [candidate] => Some(candidate.file.clone()),
                    _ => Some(PathBuf::new()),
                }
            });
            if anchor
                .as_ref()
                .is_some_and(|path| path.as_os_str().is_empty())
            {
                return ResolvedSessionFile::unresolved(
                    SessionStatus::Ambiguous,
                    SessionProvider::Claude,
                    SessionBinding::None,
                    "multiple_matching_sessions",
                );
            }
            if anchor.is_none() {
                return ResolvedSessionFile::unresolved(
                    SessionStatus::NotFound,
                    SessionProvider::Claude,
                    SessionBinding::None,
                    "no_matching_session",
                );
            }
        }
        let file = follow_successors(
            anchor.expect("checked above"),
            &candidates,
            &reserved,
            started_ms,
        );
        self.bindings
            .insert(descriptor.terminal_id.clone(), file.clone());
        let rebound = descriptor.native_session_id.as_ref().and_then(|native_id| {
            let found = session_id_of(&file);
            (found != *native_id).then_some(found)
        });
        let mut resolved = ResolvedSessionFile::ready(SessionProvider::Claude, file, binding);
        resolved.rebound_session_id = rebound;
        resolved
    }

    fn reserved_files(
        &self,
        descriptor: &TerminalSessionDescriptor,
        candidates: &[Candidate],
    ) -> HashSet<String> {
        let mut reserved: HashSet<String> = self
            .bindings
            .iter()
            .filter(|(terminal_id, _)| **terminal_id != descriptor.terminal_id)
            .map(|(_, file)| path_key(file))
            .collect();
        let ids: Vec<String> = descriptor
            .reserved_session_ids
            .iter()
            .map(|id| id.to_lowercase())
            .collect();
        for candidate in candidates {
            let name = candidate
                .file
                .file_name()
                .map(|name| name.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            if ids
                .iter()
                .any(|id| name == format!("{id}.jsonl") || name.ends_with(&format!("-{id}.jsonl")))
            {
                reserved.insert(path_key(&candidate.file));
            }
        }
        reserved
    }

    fn resolve_codex(&mut self, descriptor: &TerminalSessionDescriptor) -> ResolvedSessionFile {
        let Some(started_ms) = parse_timestamp_ms(&descriptor.started_at) else {
            return ResolvedSessionFile::unresolved(
                SessionStatus::NotFound,
                SessionProvider::Codex,
                SessionBinding::None,
                "invalid_started_at",
            );
        };
        let candidates = self.list_codex_rollouts(started_ms);
        let reserved = self.reserved_files(descriptor, &candidates);
        let bound = self.bindings.get(&descriptor.terminal_id).cloned();
        if let Some(bound) = bound.clone().filter(|path| path.is_file()) {
            let same_cwd_candidates: Vec<_> = candidates
                .iter()
                .filter(|candidate| {
                    path_key(&candidate.file) == path_key(&bound)
                        || read_codex_session_meta(&candidate.file).is_some_and(|metadata| {
                            metadata
                                .cwd
                                .as_deref()
                                .is_some_and(|cwd| same_cwd(cwd, &descriptor.cwd))
                        })
                })
                .cloned()
                .collect();
            let file = follow_successors(bound, &same_cwd_candidates, &reserved, Some(started_ms));
            self.bindings
                .insert(descriptor.terminal_id.clone(), file.clone());
            return ResolvedSessionFile::ready(
                SessionProvider::Codex,
                file,
                if descriptor.native_session_id.is_some() {
                    SessionBinding::NativeId
                } else {
                    SessionBinding::CwdStartTime
                },
            );
        }
        if bound.is_some() {
            self.bindings.remove(&descriptor.terminal_id);
        }
        if let Some(native_id) = descriptor.native_session_id.as_deref() {
            let suffix = format!("-{}.jsonl", native_id.to_lowercase());
            if let Some(candidate) = candidates.iter().find(|candidate| {
                path_key(&candidate.file).ends_with(&suffix)
                    && !reserved.contains(&path_key(&candidate.file))
            }) {
                self.bindings
                    .insert(descriptor.terminal_id.clone(), candidate.file.clone());
                return ResolvedSessionFile::ready(
                    SessionProvider::Codex,
                    candidate.file.clone(),
                    SessionBinding::NativeId,
                );
            }
        }
        let matches: Vec<_> = candidates
            .iter()
            .filter(|candidate| !reserved.contains(&path_key(&candidate.file)))
            .filter_map(|candidate| {
                let metadata = read_codex_session_meta(&candidate.file)?;
                (metadata
                    .cwd
                    .as_deref()
                    .is_some_and(|cwd| same_cwd(cwd, &descriptor.cwd))
                    && metadata.started_at_ms >= started_ms - SESSION_START_SLACK_MS)
                    .then_some(candidate)
            })
            .collect();
        match matches.as_slice() {
            [] => ResolvedSessionFile::unresolved(
                SessionStatus::NotFound,
                SessionProvider::Codex,
                SessionBinding::None,
                "no_matching_rollout",
            ),
            [candidate] => {
                self.bindings
                    .insert(descriptor.terminal_id.clone(), candidate.file.clone());
                ResolvedSessionFile::ready(
                    SessionProvider::Codex,
                    candidate.file.clone(),
                    SessionBinding::CwdStartTime,
                )
            }
            _ => ResolvedSessionFile::unresolved(
                SessionStatus::Ambiguous,
                SessionProvider::Codex,
                SessionBinding::None,
                "multiple_matching_rollouts",
            ),
        }
    }

    fn list_codex_rollouts(&self, started_ms: i64) -> Vec<Candidate> {
        let now_ms = Utc::now().timestamp_millis();
        let mut directories = BTreeSet::new();
        for anchor_ms in [
            started_ms - 86_400_000,
            started_ms,
            started_ms + 86_400_000,
            now_ms,
        ] {
            let utc = Utc.timestamp_millis_opt(anchor_ms).single();
            let local = Local.timestamp_millis_opt(anchor_ms).single();
            for date in [
                utc.map(|value| value.date_naive()),
                local.map(|value| value.date_naive()),
            ]
            .into_iter()
            .flatten()
            {
                directories.insert(self.codex_sessions_root.join(format!(
                    "{:04}/{:02}/{:02}",
                    date.year(),
                    date.month(),
                    date.day()
                )));
            }
        }
        let mut candidates = Vec::new();
        for directory in directories {
            let Ok(names) = std::fs::read_dir(directory) else {
                continue;
            };
            for entry in names.flatten() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                    continue;
                }
                let file = entry.path();
                let Ok(info) = entry.metadata() else {
                    continue;
                };
                let mtime_ms = metadata_mtime_ms(&info);
                if mtime_ms >= started_ms - SESSION_START_SLACK_MS {
                    candidates.push(Candidate {
                        file,
                        mtime_ms,
                        born_ms: metadata_born_ms(&info),
                    });
                }
            }
        }
        candidates
    }
}

fn list_jsonl(folder: &Path) -> Vec<Candidate> {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            if !entry.file_name().to_string_lossy().ends_with(".jsonl") {
                return None;
            }
            let info = entry.metadata().ok()?;
            info.is_file().then(|| Candidate {
                file: entry.path(),
                mtime_ms: metadata_mtime_ms(&info),
                born_ms: metadata_born_ms(&info),
            })
        })
        .collect()
}

fn path_key(file: &Path) -> String {
    file.to_string_lossy().to_lowercase()
}

fn parse_timestamp_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|timestamp| timestamp.timestamp_millis())
}

fn within_session_start_slack(started_ms: i64) -> bool {
    Utc::now().timestamp_millis().abs_diff(started_ms) <= SESSION_START_SLACK_MS as u64
}

fn follow_successors(
    anchor: PathBuf,
    candidates: &[Candidate],
    reserved: &HashSet<String>,
    started_ms: Option<i64>,
) -> PathBuf {
    let by_file: HashMap<String, &Candidate> = candidates
        .iter()
        .map(|candidate| (path_key(&candidate.file), candidate))
        .collect();
    let mut visited = HashSet::new();
    let mut current = anchor;
    loop {
        let key = path_key(&current);
        visited.insert(key.clone());
        let Some(current_info) = by_file.get(&key) else {
            return current;
        };
        let successors: Vec<_> = candidates
            .iter()
            .filter(|candidate| {
                let key = path_key(&candidate.file);
                !visited.contains(&key)
                    && !reserved.contains(&key)
                    && started_ms
                        .is_none_or(|started| candidate.born_ms >= started - SESSION_START_SLACK_MS)
                    && candidate.born_ms >= current_info.mtime_ms - SUCCESSOR_SLACK_MS
                    && candidate.mtime_ms > current_info.mtime_ms
            })
            .collect();
        let [successor] = successors.as_slice() else {
            return current;
        };
        current = successor.file.clone();
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodexSessionMeta {
    pub cwd: Option<String>,
    pub started_at_ms: i64,
}

pub fn read_codex_session_meta(file: impl AsRef<Path>) -> Option<CodexSessionMeta> {
    let mut handle = File::open(file).ok()?;
    let mut buffer = Vec::new();
    handle
        .by_ref()
        .take(META_HEAD_BYTES as u64)
        .read_to_end(&mut buffer)
        .ok()?;
    for line in buffer.split(|byte| *byte == b'\n') {
        if line.is_empty() {
            continue;
        }
        let Ok(line) = std::str::from_utf8(line) else {
            continue;
        };
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(value) = record.as_object() else {
            continue;
        };
        if value.get("type").and_then(Value::as_str) != Some("session_meta") {
            continue;
        }
        let empty = serde_json::Map::new();
        let metadata = value
            .get("payload")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let timestamp = metadata
            .get("timestamp")
            .and_then(Value::as_str)
            .or_else(|| value.get("timestamp").and_then(Value::as_str))
            .and_then(parse_timestamp_ms)
            .unwrap_or(0);
        return Some(CodexSessionMeta {
            cwd: metadata
                .get("cwd")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            started_at_ms: timestamp,
        });
    }
    None
}

fn system_time_ms(value: std::io::Result<std::time::SystemTime>) -> Option<i64> {
    value
        .ok()
        .map(|time| match time.duration_since(std::time::UNIX_EPOCH) {
            Ok(duration) => duration.as_millis() as i64,
            Err(error) => -(error.duration().as_millis() as i64),
        })
}

fn metadata_mtime_ms(metadata: &Metadata) -> i64 {
    system_time_ms(metadata.modified()).unwrap_or(0)
}

#[cfg(unix)]
fn metadata_born_ms(metadata: &Metadata) -> i64 {
    use std::os::unix::fs::MetadataExt;
    system_time_ms(metadata.created()).unwrap_or_else(|| {
        metadata
            .ctime()
            .saturating_mul(1_000)
            .saturating_add(metadata.ctime_nsec() / 1_000_000)
    })
}

#[cfg(windows)]
fn metadata_born_ms(metadata: &Metadata) -> i64 {
    system_time_ms(metadata.created()).unwrap_or_else(|| metadata_mtime_ms(metadata))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::SecondsFormat;
    use rusqlite::Connection;
    use std::fs;
    use tempfile::TempDir;

    fn timestamp(timestamp_ms: i64) -> String {
        Utc.timestamp_millis_opt(timestamp_ms)
            .single()
            .expect("valid test timestamp")
            .to_rfc3339_opts(SecondsFormat::Millis, true)
    }

    fn started_ms() -> i64 {
        Utc::now().timestamp_millis() - 1_000
    }

    fn write_transcript(root: &Path, conversation_id: &str, full: bool) -> PathBuf {
        let logs = root
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs).expect("create AGY logs");
        let file = logs.join(if full {
            "transcript_full.jsonl"
        } else {
            "transcript.jsonl"
        });
        fs::write(&file, b"{}\n").expect("write transcript");
        file
    }

    fn summary_database(root: &Path) -> Connection {
        fs::create_dir_all(root).expect("create AGY root");
        let connection =
            Connection::open(root.join("conversation_summaries.db")).expect("open test summaries");
        connection
            .execute_batch(
                "CREATE TABLE conversation_summaries (\
                    conversation_id TEXT PRIMARY KEY,\
                    title TEXT,\
                    preview TEXT,\
                    workspace_uris TEXT,\
                    status TEXT,\
                    last_modified_time TEXT,\
                    last_user_input_time TEXT,\
                    parent_conversation_id TEXT,\
                    nesting_depth INTEGER NOT NULL DEFAULT 0\
                 )",
            )
            .expect("create summaries schema");
        connection
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_summary(
        connection: &Connection,
        conversation_id: &str,
        workspace_uri: &str,
        status: &str,
        last_modified_ms: i64,
        last_user_input_ms: i64,
        parent_conversation_id: Option<&str>,
        nesting_depth: i64,
    ) {
        connection
            .execute(
                "INSERT INTO conversation_summaries (\
                    conversation_id, title, preview, workspace_uris, status,\
                    last_modified_time, last_user_input_time, parent_conversation_id, nesting_depth\
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    conversation_id,
                    format!("Title {conversation_id}"),
                    format!("Preview {conversation_id}"),
                    serde_json::to_string(&[workspace_uri]).expect("workspace JSON"),
                    status,
                    timestamp(last_modified_ms),
                    timestamp(last_user_input_ms),
                    parent_conversation_id,
                    nesting_depth,
                ],
            )
            .expect("insert summary");
    }

    fn resolver(root: &Path) -> TerminalSessionFileResolver {
        TerminalSessionFileResolver::new(root.join("claude"), root.join("codex"))
            .with_agy_root(root.to_path_buf())
    }

    fn descriptor(
        cwd: &str,
        started_ms: i64,
        native_session_id: Option<&str>,
    ) -> TerminalSessionDescriptor {
        TerminalSessionDescriptor {
            terminal_id: "terminal-1".to_owned(),
            cwd: cwd.to_owned(),
            started_at: timestamp(started_ms),
            native_session_id: native_session_id.map(ToOwned::to_owned),
            provider: SessionProvider::Agy,
            reserved_session_ids: Vec::new(),
        }
    }

    #[test]
    fn agy_provider_and_session_id_are_conservative() {
        assert_eq!(SessionProvider::Agy.to_string(), "agy");
        assert_eq!(
            serde_json::to_string(&SessionProvider::Agy).expect("serialize AGY provider"),
            "\"agy\""
        );
        let file =
            Path::new("/root/brain/conversation_1-a/.system_generated/logs/transcript_full.jsonl");
        assert_eq!(
            session_id_from_file(file, SessionProvider::Agy).as_deref(),
            Some("conversation_1-a")
        );
        assert_eq!(
            session_id_from_file(
                "/root/brain/conversation_1-a/.system_generated/logs/transcript.jsonl",
                SessionProvider::Agy,
            )
            .as_deref(),
            Some("conversation_1-a")
        );
        assert_eq!(
            session_id_from_file(
                "/root/brain/bad id/.system_generated/logs/transcript.jsonl",
                SessionProvider::Agy
            ),
            None
        );
        assert_eq!(
            session_id_from_file(
                "/root/not-brain/conversation/.system_generated/logs/transcript.jsonl",
                SessionProvider::Agy
            ),
            None
        );
        assert_eq!(
            session_id_from_file(
                "/root/brain/conversation/.system_generated/logs/other.jsonl",
                SessionProvider::Agy
            ),
            None
        );
    }

    #[test]
    fn native_agy_binding_prefers_full_transcript_and_handles_missing_file() {
        let root = TempDir::new().expect("tempdir");
        let full = write_transcript(root.path(), "native-id", true);
        write_transcript(root.path(), "native-id", false);
        let mut resolver = resolver(root.path());
        let resolved = resolver.resolve(&descriptor("/workspace", started_ms(), Some("native-id")));
        assert_eq!(resolved.status, SessionStatus::Ready);
        assert_eq!(resolved.binding, SessionBinding::NativeId);
        assert_eq!(resolved.file, Some(full));
        assert_eq!(resolved.rebound_session_id, None);

        let pending =
            resolver.resolve(&descriptor("/workspace", started_ms(), Some("not-created")));
        assert_eq!(pending.status, SessionStatus::Pending);
        assert_eq!(pending.binding, SessionBinding::NativeId);
        assert_eq!(
            pending.reason_code.as_deref(),
            Some("native_session_not_created")
        );

        let missing = resolver.resolve(&descriptor(
            "/workspace",
            Utc::now().timestamp_millis() - 120_000,
            Some("not-created"),
        ));
        assert_eq!(missing.status, SessionStatus::NotFound);
        assert_eq!(
            missing.reason_code.as_deref(),
            Some("native_session_not_found")
        );
    }

    #[test]
    fn agy_file_uris_decode_windows_posix_and_utf8() {
        assert_eq!(
            decode_agy_file_uri("file:///D:/Coterm/%E4%B8%AD%E6%96%87").as_deref(),
            Some("D:/Coterm/中文")
        );
        assert_eq!(
            decode_agy_file_uri("file:///home/user/%E4%B8%AD%E6%96%87%20repo").as_deref(),
            Some("/home/user/中文 repo")
        );
        assert_eq!(
            decode_agy_file_uri("file://localhost/home/user/repo").as_deref(),
            Some("/home/user/repo")
        );
        assert_eq!(decode_agy_file_uri("https://example.test/repo"), None);
        assert_eq!(decode_agy_file_uri("file:///home/bad%ZZpath"), None);
        assert_eq!(decode_agy_file_uri("file:///home/%FF"), None);
    }

    #[test]
    fn agy_time_parser_accepts_go_fractional_sqlite_timestamp() {
        let expected = DateTime::parse_from_rfc3339("2026-12-03T14:49:51.750832800+00:00")
            .expect("RFC3339 fixture")
            .timestamp_millis();
        assert_eq!(
            parse_agy_timestamp_ms("2026-12-03 14:49:51.7508328+00:00"),
            Some(expected)
        );
        assert_eq!(
            parse_agy_timestamp_ms("2026-12-03 14:49:51.7508328Z"),
            Some(expected)
        );
        assert_eq!(
            parse_agy_timestamp_ms("2026-12-03 14:49:51.7508328"),
            Some(expected)
        );
        assert_eq!(parse_agy_timestamp_ms("not a timestamp"), None);
    }

    #[test]
    fn agy_metadata_query_is_read_only_and_filters_nested_rows() {
        let root = TempDir::new().expect("tempdir");
        let missing_root = root.path().join("missing");
        fs::create_dir_all(&missing_root).expect("create empty root");
        assert!(query_agy_conversations(&missing_root).is_empty());
        assert!(!missing_root.join("conversation_summaries.db").exists());

        let now = started_ms();
        let connection = summary_database(root.path());
        insert_summary(
            &connection,
            "parent",
            "file:///workspace",
            "CASCADE_RUN_STATUS_DONE",
            now,
            now,
            None,
            0,
        );
        insert_summary(
            &connection,
            "child",
            "file:///workspace",
            "CASCADE_RUN_STATUS_RUNNING",
            now,
            now,
            Some("parent"),
            1,
        );
        let conversations = query_agy_conversations(root.path());
        assert_eq!(conversations.len(), 1);
        assert_eq!(conversations[0].conversation_id, "parent");
        assert_eq!(conversations[0].title.as_deref(), Some("Title parent"));
        assert_eq!(conversations[0].preview.as_deref(), Some("Preview parent"));
        assert_eq!(conversations[0].last_modified_ms, Some(now));
        assert_eq!(conversations[0].last_user_input_ms, Some(now));
        assert_eq!(
            read_agy_conversation_metadata(root.path(), "child")
                .expect("nested metadata remains readable")
                .nesting_depth,
            1
        );
        assert_eq!(read_agy_conversation_metadata(root.path(), "missing"), None);
    }

    #[test]
    fn agy_cwd_discovery_decodes_posix_uri_rebinds_and_prefers_full() {
        let root = TempDir::new().expect("tempdir");
        let start = started_ms();
        let connection = summary_database(root.path());
        insert_summary(
            &connection,
            "posix-conversation",
            "file:///home/user/%E4%B8%AD%E6%96%87%20repo",
            "CASCADE_RUN_STATUS_DONE",
            start,
            start,
            None,
            0,
        );
        let full = write_transcript(root.path(), "posix-conversation", true);
        write_transcript(root.path(), "posix-conversation", false);
        let resolved =
            resolver(root.path()).resolve(&descriptor("/home/user/中文 repo", start, None));
        assert_eq!(resolved.status, SessionStatus::Ready);
        assert_eq!(resolved.binding, SessionBinding::CwdStartTime);
        assert_eq!(resolved.file, Some(full));
        assert_eq!(
            resolved.rebound_session_id.as_deref(),
            Some("posix-conversation")
        );
    }

    #[test]
    fn agy_cwd_discovery_matches_decoded_windows_paths_case_insensitively() {
        let root = TempDir::new().expect("tempdir");
        let start = started_ms();
        let connection = summary_database(root.path());
        insert_summary(
            &connection,
            "windows-conversation",
            "file:///C:/my%20projects/%E4%B8%AD%E6%96%87",
            "CASCADE_RUN_STATUS_DONE",
            start,
            start,
            None,
            0,
        );
        let transcript = write_transcript(root.path(), "windows-conversation", false);
        let resolved =
            resolver(root.path()).resolve(&descriptor("c:\\my projects\\中文", start, None));
        assert_eq!(resolved.status, SessionStatus::Ready);
        assert_eq!(resolved.file, Some(transcript));
        assert_eq!(
            resolved.rebound_session_id.as_deref(),
            Some("windows-conversation")
        );
    }

    #[test]
    fn agy_discovery_excludes_nested_parented_reserved_and_other_cwd_rows() {
        let root = TempDir::new().expect("tempdir");
        let start = started_ms();
        let connection = summary_database(root.path());
        for id in ["chosen", "nested", "parented", "reserved", "other-cwd"] {
            insert_summary(
                &connection,
                id,
                if id == "other-cwd" {
                    "file:///different"
                } else {
                    "file:///workspace"
                },
                "CASCADE_RUN_STATUS_DONE",
                start,
                start,
                (id == "parented").then_some("another"),
                i64::from(id == "nested"),
            );
            write_transcript(root.path(), id, false);
        }
        let mut query = descriptor("/workspace", start, None);
        query.reserved_session_ids = vec!["RESERVED".to_owned()];
        let resolved = resolver(root.path()).resolve(&query);
        assert_eq!(resolved.status, SessionStatus::Ready);
        assert_eq!(resolved.rebound_session_id.as_deref(), Some("chosen"));
        let returned_ids: BTreeSet<_> = query_agy_conversations(root.path())
            .into_iter()
            .map(|metadata| metadata.conversation_id)
            .collect();
        assert_eq!(
            returned_ids,
            BTreeSet::from([
                "chosen".to_owned(),
                "other-cwd".to_owned(),
                "reserved".to_owned()
            ])
        );
    }

    #[test]
    fn agy_discovery_prefers_the_only_running_candidate() {
        let root = TempDir::new().expect("tempdir");
        let start = started_ms();
        let connection = summary_database(root.path());
        insert_summary(
            &connection,
            "closest-done",
            "file:///workspace",
            "CASCADE_RUN_STATUS_DONE",
            start,
            start,
            None,
            0,
        );
        insert_summary(
            &connection,
            "running",
            "file:///workspace",
            "CASCADE_RUN_STATUS_RUNNING",
            start + 50_000,
            start + 50_000,
            None,
            0,
        );
        write_transcript(root.path(), "closest-done", false);
        write_transcript(root.path(), "running", false);
        let resolved = resolver(root.path()).resolve(&descriptor("/workspace", start, None));
        assert_eq!(resolved.status, SessionStatus::Ready);
        assert_eq!(resolved.rebound_session_id.as_deref(), Some("running"));
    }

    #[test]
    fn agy_discovery_disambiguates_by_last_user_input_distance() {
        let root = TempDir::new().expect("tempdir");
        let start = started_ms();
        let connection = summary_database(root.path());
        insert_summary(
            &connection,
            "nearest",
            "file:///workspace",
            "CASCADE_RUN_STATUS_DONE",
            start + 1_000,
            start + 1_000,
            None,
            0,
        );
        insert_summary(
            &connection,
            "farther",
            "file:///workspace",
            "CASCADE_RUN_STATUS_DONE",
            start + 20_000,
            start + 20_000,
            None,
            0,
        );
        write_transcript(root.path(), "nearest", false);
        write_transcript(root.path(), "farther", false);
        let resolved = resolver(root.path()).resolve(&descriptor("/workspace", start, None));
        assert_eq!(resolved.status, SessionStatus::Ready);
        assert_eq!(resolved.rebound_session_id.as_deref(), Some("nearest"));
    }

    #[test]
    fn agy_discovery_returns_ambiguous_when_distances_are_too_close() {
        let root = TempDir::new().expect("tempdir");
        let start = started_ms();
        let connection = summary_database(root.path());
        for (id, offset) in [("first", 1_000), ("second", 4_000)] {
            insert_summary(
                &connection,
                id,
                "file:///workspace",
                "CASCADE_RUN_STATUS_DONE",
                start + offset,
                start + offset,
                None,
                0,
            );
            write_transcript(root.path(), id, false);
        }
        let resolved = resolver(root.path()).resolve(&descriptor("/workspace", start, None));
        assert_eq!(resolved.status, SessionStatus::Ambiguous);
        assert_eq!(
            resolved.reason_code.as_deref(),
            Some("multiple_matching_sessions")
        );
        assert_eq!(resolved.rebound_session_id, None);
    }

    #[test]
    fn agy_discovery_uses_file_times_and_reports_pending_then_not_found() {
        let root = TempDir::new().expect("tempdir");
        let mut resolver = resolver(root.path());
        let recent = resolver.resolve(&descriptor("/workspace", started_ms(), None));
        assert_eq!(recent.status, SessionStatus::Pending);
        assert_eq!(recent.reason_code.as_deref(), Some("no_matching_session"));
        let stale = resolver.resolve(&descriptor(
            "/workspace",
            Utc::now().timestamp_millis() - 120_000,
            None,
        ));
        assert_eq!(stale.status, SessionStatus::NotFound);

        let start = started_ms();
        let connection = summary_database(root.path());
        insert_summary(
            &connection,
            "fresh-file",
            "file:///workspace",
            "CASCADE_RUN_STATUS_DONE",
            0,
            0,
            None,
            0,
        );
        write_transcript(root.path(), "fresh-file", false);
        let resolved = resolver.resolve(&descriptor("/workspace", start, None));
        assert_eq!(resolved.status, SessionStatus::Ready);
        assert_eq!(resolved.rebound_session_id.as_deref(), Some("fresh-file"));
    }

    #[test]
    fn agy_discovery_handles_malformed_database_without_panicking() {
        let root = TempDir::new().expect("tempdir");
        fs::write(
            root.path().join("conversation_summaries.db"),
            b"not a sqlite database",
        )
        .expect("write malformed database");
        let resolved = resolver(root.path()).resolve(&descriptor("/workspace", started_ms(), None));
        assert_eq!(resolved.status, SessionStatus::Pending);
        assert!(query_agy_conversations(root.path()).is_empty());
    }
}
