//! Read-only Claude Code history discovery, transcript projection and adoption resolution.

use std::{
    collections::{HashMap, VecDeque},
    io::SeekFrom,
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::SystemTime,
};

use chrono::{DateTime, SecondsFormat, Utc};
use coterm_contracts::dto::Project;
use coterm_security::redact_secrets;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt},
    task::JoinSet,
};

use crate::conversation_summarizer::{is_js_whitespace, trim_js};

const HEAD_BYTES: u64 = 256_000;
const TAIL_BYTES: u64 = 4_000_000;
const MAX_MESSAGES: usize = 200;
const MAX_TEXT: usize = 200_000;
const MESSAGE_TEXT_LIMIT: usize = 20_000;
const INSPECT_POOL: usize = 8;
const WARM_POOL: usize = 4;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeHistorySession {
    pub key: String,
    pub project_id: String,
    pub title: String,
    pub ai_title: Option<String>,
    pub first_prompt: Option<String>,
    pub profile_id: String,
    pub updated_at: String,
    pub native_session_id: String,
    pub size_bytes: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeHistoryRole {
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeHistoryMessage {
    pub role: ClaudeHistoryRole,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaudeHistoryTranscript {
    pub session: ClaudeHistorySession,
    pub messages: Vec<ClaudeHistoryMessage>,
    pub truncated: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeHistoryResolution {
    pub file: String,
    pub native_session_id: String,
    pub session: ClaudeHistorySession,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeHistoryError(String);

impl ClaudeHistoryError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ClaudeHistoryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for ClaudeHistoryError {}

impl From<std::io::Error> for ClaudeHistoryError {
    fn from(error: std::io::Error) -> Self {
        Self::new(error.to_string())
    }
}

#[derive(Clone, Debug)]
struct ClaudeFileMeta {
    cwd: String,
    title: String,
    timestamp: String,
    ai_title: Option<String>,
    first_prompt: Option<String>,
    model: String,
}

#[derive(Clone, Copy, Debug)]
struct ClaudeFileStamp {
    mtime_ms: f64,
    size: u64,
}

#[derive(Clone, Debug)]
struct ClaudeFileCacheEntry {
    stamp: ClaudeFileStamp,
    meta: ClaudeFileMeta,
}

#[derive(Clone)]
pub struct ClaudeHistory {
    root: PathBuf,
    meta_cache: Arc<Mutex<HashMap<PathBuf, ClaudeFileCacheEntry>>>,
}

impl ClaudeHistory {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            meta_cache: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn list(
        &self,
        project: &Project,
        projects: &[Project],
    ) -> Result<Vec<ClaudeHistorySession>, ClaudeHistoryError> {
        let files = self.files().await;
        let sessions = Arc::new(Mutex::new(Vec::new()));
        let queue = Arc::new(Mutex::new(VecDeque::from(files)));
        let mut workers = JoinSet::new();
        for _ in 0..INSPECT_POOL.min(queue.lock_unpoisoned().len()) {
            let history = self.clone();
            let queue = queue.clone();
            let sessions = sessions.clone();
            let project = project.clone();
            let projects = projects.to_vec();
            workers.spawn(async move {
                loop {
                    let file = queue.lock_unpoisoned().pop_front();
                    let Some(file) = file else { break };
                    // Files may vanish or fail mid-scan without hiding other sessions.
                    if let Ok(Some(inspected)) = history.inspect(&file, &project, &projects).await {
                        sessions.lock_unpoisoned().push(inspected.session);
                    }
                }
            });
        }
        while let Some(result) = workers.join_next().await {
            result.map_err(|error| ClaudeHistoryError::new(error.to_string()))?;
        }
        let mut sessions = std::mem::take(&mut *sessions.lock_unpoisoned());
        sessions.sort_by(|left, right| right.updated_at.cmp(&left.updated_at));
        Ok(sessions)
    }

    /// Pre-populate head metadata with lower disk concurrency. Per-file failures are ignored.
    pub async fn warm(&self) -> Result<(), ClaudeHistoryError> {
        let files = self.files().await;
        let queue = Arc::new(Mutex::new(VecDeque::from(files)));
        let mut workers = JoinSet::new();
        for _ in 0..WARM_POOL.min(queue.lock_unpoisoned().len()) {
            let history = self.clone();
            let queue = queue.clone();
            workers.spawn(async move {
                loop {
                    let file = queue.lock_unpoisoned().pop_front();
                    let Some(file) = file else { break };
                    let Ok(info) = tokio::fs::metadata(&file).await else {
                        continue;
                    };
                    let stamp = ClaudeFileStamp::from_metadata(&info);
                    let _ = history.meta_for(&file, stamp).await;
                }
            });
        }
        while let Some(result) = workers.join_next().await {
            result.map_err(|error| ClaudeHistoryError::new(error.to_string()))?;
        }
        Ok(())
    }

    pub async fn read(
        &self,
        project: &Project,
        projects: &[Project],
        key: &str,
    ) -> Result<ClaudeHistoryTranscript, ClaudeHistoryError> {
        let resolved = self.find(project, projects, key).await?;
        let info = tokio::fs::metadata(&resolved.file).await?;
        let start = info.len().saturating_sub(TAIL_BYTES);
        let mut messages = VecDeque::new();
        let mut total = 0usize;
        let mut dropped = false;
        read_json_lines(Path::new(&resolved.file), start, None, |record| {
            let Some(message) = projected_message(record) else {
                return;
            };
            total += message.text.encode_utf16().count();
            messages.push_back(message);
            while messages.len() > MAX_MESSAGES || total > MAX_TEXT {
                if let Some(removed) = messages.pop_front() {
                    total = total.saturating_sub(removed.text.encode_utf16().count());
                }
                dropped = true;
            }
        })
        .await?;
        Ok(ClaudeHistoryTranscript {
            session: resolved.session,
            messages: messages.into_iter().collect(),
            truncated: start > 0 || dropped,
        })
    }

    pub async fn resolve(
        &self,
        project: &Project,
        projects: &[Project],
        key: &str,
    ) -> Result<ClaudeHistoryResolution, ClaudeHistoryError> {
        self.find(project, projects, key).await
    }

    async fn find(
        &self,
        project: &Project,
        projects: &[Project],
        key: &str,
    ) -> Result<ClaudeHistoryResolution, ClaudeHistoryError> {
        if key.len() != 64
            || !key
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        {
            return Err(ClaudeHistoryError::new("Invalid Claude history key."));
        }
        for file in self.files().await {
            if self.history_key(&file) != key {
                continue;
            }
            if let Some(inspected) = self.inspect(&file, project, projects).await? {
                return Ok(inspected);
            }
            break;
        }
        Err(ClaudeHistoryError::new("Claude history session not found."))
    }

    async fn inspect(
        &self,
        file: &Path,
        project: &Project,
        projects: &[Project],
    ) -> Result<Option<ClaudeHistoryResolution>, ClaudeHistoryError> {
        let Ok(info) = tokio::fs::metadata(file).await else {
            return Ok(None);
        };
        let stamp = ClaudeFileStamp::from_metadata(&info);
        let meta = self.meta_for(file, stamp).await?;
        let Some(session) = self.session_for(file, &meta, stamp, project, projects) else {
            return Ok(None);
        };
        Ok(Some(ClaudeHistoryResolution {
            file: file.to_string_lossy().into_owned(),
            native_session_id: native_session_id(file),
            session,
        }))
    }

    async fn meta_for(
        &self,
        file: &Path,
        stamp: ClaudeFileStamp,
    ) -> Result<ClaudeFileMeta, ClaudeHistoryError> {
        if let Some(cached) = self.meta_cache.lock_unpoisoned().get(file).cloned() {
            let cached_stamp = cached.stamp;
            if cached_stamp.mtime_ms == stamp.mtime_ms && cached_stamp.size == stamp.size {
                return Ok(cached.meta);
            }
        }
        let meta = self.extract_meta(file).await?;
        self.meta_cache.lock_unpoisoned().insert(
            file.to_path_buf(),
            ClaudeFileCacheEntry {
                stamp,
                meta: meta.clone(),
            },
        );
        Ok(meta)
    }

    async fn extract_meta(&self, file: &Path) -> Result<ClaudeFileMeta, ClaudeHistoryError> {
        let mut meta = ClaudeFileMeta {
            cwd: String::new(),
            title: String::new(),
            timestamp: String::new(),
            ai_title: None,
            first_prompt: None,
            model: String::new(),
        };
        read_json_lines(file, 0, Some(HEAD_BYTES - 1), |record| {
            if meta.cwd.is_empty()
                && let Some(cwd) = record.get("cwd").and_then(Value::as_str)
            {
                meta.cwd = cwd.to_owned();
            }
            if meta.timestamp.is_empty()
                && let Some(timestamp) = record.get("timestamp").and_then(Value::as_str)
            {
                meta.timestamp = timestamp.to_owned();
            }
            if meta.ai_title.is_none()
                && let Some(title) = record.get("aiTitle").and_then(Value::as_str)
            {
                let title = trim_js(title);
                if !title.is_empty() {
                    meta.ai_title = Some(title.to_owned());
                }
            }
            if meta.model.is_empty()
                && let Some(model) = record
                    .get("message")
                    .and_then(Value::as_object)
                    .and_then(|message| message.get("model"))
                    .and_then(Value::as_str)
                    .filter(|model| !model.is_empty())
            {
                meta.model = model.to_owned();
            }
            if meta.title.is_empty()
                && let Some(message) = projected_message(record)
                    .filter(|message| message.role == ClaudeHistoryRole::User)
            {
                let text = utf16_prefix(
                    &message
                        .text
                        .split(is_js_whitespace)
                        .filter(|part| !part.is_empty())
                        .collect::<Vec<_>>()
                        .join(" "),
                    100,
                );
                meta.title = text.clone();
                if meta.first_prompt.is_none() {
                    meta.first_prompt = Some(text);
                }
            }
        })
        .await?;
        Ok(meta)
    }

    fn session_for(
        &self,
        file: &Path,
        meta: &ClaudeFileMeta,
        stamp: ClaudeFileStamp,
        project: &Project,
        projects: &[Project],
    ) -> Option<ClaudeHistorySession> {
        if meta.cwd.is_empty()
            || owning_project(&meta.cwd, projects)
                .as_ref()
                .map(|owner| &owner.id)
                != Some(&project.id)
        {
            return None;
        }
        let updated_at = if timestamp_valid(&meta.timestamp) {
            meta.timestamp.clone()
        } else {
            stamp.iso_time()
        };
        Some(ClaudeHistorySession {
            key: self.history_key(file),
            project_id: project.id.clone(),
            title: if meta.title.is_empty() {
                format!("Claude {}", updated_at.get(..10).unwrap_or(&updated_at))
            } else {
                meta.title.clone()
            },
            ai_title: meta.ai_title.clone(),
            first_prompt: meta.first_prompt.clone(),
            profile_id: infer_profile_id(&meta.model),
            updated_at,
            native_session_id: native_session_id(file),
            size_bytes: stamp.size,
        })
    }

    async fn files(&self) -> Vec<PathBuf> {
        let root = absolute_normal(&self.root);
        let mut directories = match tokio::fs::read_dir(&root).await {
            Ok(directories) => directories,
            Err(_) => return Vec::new(),
        };
        let mut files = Vec::new();
        while let Ok(Some(directory)) = directories.next_entry().await {
            if !directory
                .file_type()
                .await
                .map(|kind| kind.is_dir())
                .unwrap_or(false)
            {
                continue;
            }
            let Ok(mut entries) = tokio::fs::read_dir(directory.path()).await else {
                continue;
            };
            while let Ok(Some(entry)) = entries.next_entry().await {
                let name = entry.file_name().to_string_lossy().into_owned();
                if name.ends_with(".jsonl")
                    && entry
                        .file_type()
                        .await
                        .map(|kind| kind.is_file())
                        .unwrap_or(false)
                {
                    files.push(entry.path());
                }
            }
        }
        files
    }

    fn history_key(&self, file: &Path) -> String {
        let root = absolute_normal(&self.root);
        let file = absolute_normal(file);
        let relative = file.strip_prefix(&root).unwrap_or(&file);
        format!(
            "{:x}",
            Sha256::digest(relative.to_string_lossy().as_bytes())
        )
    }
}

impl ClaudeFileStamp {
    fn from_metadata(metadata: &std::fs::Metadata) -> Self {
        let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
        let mtime_ms = modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .map(|duration| duration.as_secs_f64() * 1_000.0)
            .unwrap_or_else(|error| -(error.duration().as_secs_f64() * 1_000.0));
        Self {
            mtime_ms,
            size: metadata.len(),
        }
    }

    fn iso_time(self) -> String {
        DateTime::<Utc>::from(
            SystemTime::UNIX_EPOCH
                + std::time::Duration::from_secs_f64((self.mtime_ms / 1_000.0).max(0.0)),
        )
        .to_rfc3339_opts(SecondsFormat::Millis, true)
    }
}

trait LockUnpoisoned<T> {
    fn lock_unpoisoned(&self) -> MutexGuard<'_, T>;
}

impl<T> LockUnpoisoned<T> for Mutex<T> {
    fn lock_unpoisoned(&self) -> MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

async fn read_json_lines(
    file: &Path,
    start: u64,
    end: Option<u64>,
    mut visit: impl FnMut(&serde_json::Map<String, Value>),
) -> Result<(), ClaudeHistoryError> {
    let mut input = tokio::fs::File::open(file).await?;
    input.seek(SeekFrom::Start(start)).await?;
    let length = match end {
        Some(end) => end.saturating_sub(start).saturating_add(1),
        None => input.metadata().await?.len().saturating_sub(start),
    };
    let mut bytes = Vec::with_capacity(usize::try_from(length).unwrap_or(0).min(4_000_000));
    input.take(length).read_to_end(&mut bytes).await?;
    let text = String::from_utf8_lossy(&bytes);
    for (index, line) in text
        .split('\n')
        .flat_map(|part| part.split('\r'))
        .enumerate()
    {
        if index == 0 && start > 0 {
            continue;
        }
        let Ok(Value::Object(record)) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        visit(&record);
    }
    Ok(())
}

fn projected_message(record: &serde_json::Map<String, Value>) -> Option<ClaudeHistoryMessage> {
    let message = record.get("message")?.as_object()?;
    let role = match message.get("role")?.as_str()? {
        "user" => ClaudeHistoryRole::User,
        "assistant" => ClaudeHistoryRole::Assistant,
        _ => return None,
    };
    let content = message.get("content")?;
    let text = match content {
        Value::String(text) => text.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|block| {
                let block = block.as_object()?;
                (block.get("type")?.as_str()? == "text")
                    .then(|| block.get("text")?.as_str().map(str::to_owned))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    };
    let redacted = redact_secrets(&text);
    let redacted = trim_js(&redacted);
    let redacted = utf16_prefix(redacted, MESSAGE_TEXT_LIMIT);
    (!redacted.is_empty()).then_some(ClaudeHistoryMessage {
        role,
        text: redacted,
    })
}

pub fn owning_project(cwd: &str, projects: &[Project]) -> Option<Project> {
    let candidate = canonical_path(cwd);
    let mut projects = projects.to_vec();
    projects.sort_by(|left, right| {
        canonical_path(&right.workspace_path)
            .len()
            .cmp(&canonical_path(&left.workspace_path).len())
    });
    projects.into_iter().find(|project| {
        let root = canonical_path(&project.workspace_path);
        candidate == root || candidate.starts_with(&format!("{root}{}", std::path::MAIN_SEPARATOR))
    })
}

pub fn canonical_path(value: &str) -> String {
    let value = drive_alias(value);
    let path = absolute_normal(Path::new(&value));
    let separator = std::path::MAIN_SEPARATOR;
    let mut components = Vec::new();
    for character in path.to_string_lossy().chars() {
        if character == '/' || character == '\\' {
            if components.last() != Some(&separator) {
                components.push(separator);
            }
        } else {
            components.extend(character.to_lowercase());
        }
    }
    if components.len() > 1 && components.last() == Some(&separator) {
        components.pop();
    }
    // Node's original trailing-separator replacement also turns "/" into "".
    if components.len() == 1 && components.last() == Some(&separator) {
        components.pop();
    }
    components.into_iter().collect()
}

fn drive_alias(value: &str) -> String {
    const LEGACY: &str = ":\\雲端硬碟";
    if value.len() >= 2 + LEGACY.len()
        && value.as_bytes()[0].eq_ignore_ascii_case(&b'g')
        && value.as_bytes()[1] == b':'
        && value[2..].starts_with(LEGACY)
    {
        let remainder = &value[2 + LEGACY.len()..];
        if remainder.is_empty() || remainder.starts_with('\\') {
            return format!("C:\\CloudDrive{remainder}");
        }
    }
    value.to_owned()
}

fn absolute_normal(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("."))
            .join(path)
    };
    let mut normalized = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component.as_os_str());
                }
            }
            _ => normalized.push(component.as_os_str()),
        }
    }
    normalized
}

fn timestamp_valid(value: &str) -> bool {
    DateTime::parse_from_rfc3339(value).is_ok()
        || chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

fn native_session_id(file: &Path) -> String {
    file.file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

fn utf16_prefix(value: &str, limit: usize) -> String {
    let units = value.encode_utf16().take(limit).collect::<Vec<_>>();
    String::from_utf16_lossy(&units)
}

pub fn infer_profile_id(model: &str) -> String {
    let lower = model.to_lowercase();
    if lower.contains("kimi") {
        "claude-local-big"
    } else if lower.contains("my-legacy-model") {
        "claude-local-legacy"
    } else if lower.contains("glm") {
        "claude-local-main"
    } else if lower.contains("qwen") {
        "claude-local-long"
    } else if lower.contains("gpt") || lower.contains("codex") {
        "codex-local-main"
    } else {
        "claude-official"
    }
    .to_owned()
}
