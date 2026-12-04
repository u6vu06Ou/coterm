//! Session-local Claude/Codex context meters and transcript-derived headers.
//!
//! Pollers read bounded metadata from provider-owned local files. Transcript
//! bodies are never logged, and proxy profiles without a trustworthy context
//! window keep their battery hidden while still receiving recaps/titles.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike, Local};
use coterm_contracts::dto::TerminalInfo;
use rusqlite::{Connection, OptionalExtension, params};
use serde_json::Value;

use crate::live_session::{
    ClaudeLiveSessionTracker, ClaudeLiveSessionTrackerOptions, LiveSessionPane,
};
use crate::session_files::{
    SessionProvider, SessionStatus, TerminalSessionDescriptor, TerminalSessionFileResolver,
    munge_claude_cwd, read_agy_conversation_metadata, read_codex_session_meta,
    session_id_from_file,
};
use crate::session_summary::{
    ClaudeSessionSummaryScanner, claude_session_summary_from_scan, clean_session_title,
    is_usable_native_session_title,
};
use crate::shell::shell_title;
use crate::transcripts::{
    TranscriptMessage, TranscriptRole, parse_agy_transcript_record, parse_claude_transcript_record,
};

const BATTERY_POLL_INTERVAL: Duration = Duration::from_secs(10);
const TAIL_BYTES: usize = 64_000;
const AGY_USAGE_FALLBACK_TAIL_BYTES: usize = 512_000;
const MAX_CODEX_HEADER_TITLE_CHARS: usize = 96;
const MIN_PROMPT_ECHO_CHARS: usize = 16;
const MYQWEN_CLAUDE_CONTEXT_WINDOW: u64 = 255_000;

/// Terminal metadata writes consumed by the battery. The real implementation
/// lives on `PtyManager`; tests can use an isolated in-memory store.
pub trait ContextTerminalStore: Send + Sync + 'static {
    fn dashboard_snapshot(&self) -> Vec<TerminalInfo>;
    fn set_context_usage(
        &self,
        terminal_id: &str,
        used_tokens: u64,
        window_tokens: Option<u64>,
        percent: Option<f64>,
        model: Option<&str>,
    );
    fn set_agent_summary_title(&self, terminal_id: &str, title: Option<&str>);
    fn set_agent_recap(&self, terminal_id: &str, recap: Option<&str>);
    fn set_native_session_id(&self, terminal_id: &str, session_id: &str);
}

pub type CodexProfileHomesSource = dyn Fn() -> BTreeMap<String, PathBuf> + Send + Sync + 'static;
pub type CustomProfileIdsSource = dyn Fn() -> BTreeSet<String> + Send + Sync + 'static;

#[derive(Clone)]
pub struct ContextBatteryOptions {
    pub terminals: Arc<dyn ContextTerminalStore>,
    pub projects_root: PathBuf,
    pub codex_sessions_root: PathBuf,
    pub codex_state_db_path: PathBuf,
    pub agy_root: PathBuf,
    /// Re-read on every poll so hot-registered profiles use their own home.
    pub codex_profile_homes: Option<Arc<CodexProfileHomesSource>>,
    /// Active custom profile ids; presence is sufficient for the meter gate.
    pub custom_profile_ids: Option<Arc<CustomProfileIdsSource>>,
    pub claude_tier_cache_path: Option<PathBuf>,
    pub interval: Duration,
    pub follow_live_sessions: bool,
    pub live_session_options: ClaudeLiveSessionTrackerOptions,
}

impl ContextBatteryOptions {
    pub fn new(terminals: Arc<dyn ContextTerminalStore>) -> Self {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .unwrap_or_default();
        Self {
            terminals,
            projects_root: home.join(".claude/projects"),
            codex_sessions_root: home.join(".codex/sessions"),
            codex_state_db_path: home.join(".codex/state_5.sqlite"),
            agy_root: home.join(".gemini/antigravity-cli"),
            codex_profile_homes: None,
            custom_profile_ids: None,
            claude_tier_cache_path: None,
            interval: BATTERY_POLL_INTERVAL,
            follow_live_sessions: false,
            live_session_options: ClaudeLiveSessionTrackerOptions::default(),
        }
    }
}

#[derive(Clone, Debug)]
struct CodexBinding {
    file: PathBuf,
    state_db_path: PathBuf,
}

#[derive(Clone, Debug)]
struct ClaudeRead {
    file: PathBuf,
    mtime_ms: i64,
}

#[derive(Clone, Debug)]
struct CodexRead {
    file: PathBuf,
    file_mtime_ms: i64,
    db_mtime_ms: i64,
}

#[derive(Clone, Debug)]
struct AgyBinding {
    conversation_id: String,
}

#[derive(Clone, Debug)]
struct AgyRead {
    file: PathBuf,
    file_mtime_ms: i64,
    db_mtime_ms: i64,
    annotation_mtime_ms: i64,
}

#[derive(Default)]
struct ContextBatteryState {
    codex_bindings: HashMap<String, CodexBinding>,
    agy_bindings: HashMap<String, AgyBinding>,
    claude_reads: HashMap<String, ClaudeRead>,
    codex_reads: HashMap<String, CodexRead>,
    agy_reads: HashMap<String, AgyRead>,
    claude_summary_scans: HashMap<String, ClaudeSessionSummaryScanner>,
    claude_tier_cache: Option<BTreeMap<String, u64>>,
    live_sessions: Option<ClaudeLiveSessionTracker>,
}

struct MonitorWorker {
    control: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

/// Native 10-second context/title/recap poller. `tick` is public both for the
/// worker and deterministic tests; its state lock serializes overlapping calls.
pub struct ContextBatteryMonitor {
    options: Arc<ContextBatteryOptions>,
    state: Arc<Mutex<ContextBatteryState>>,
    worker: Option<MonitorWorker>,
}

impl ContextBatteryMonitor {
    pub fn new(options: ContextBatteryOptions) -> Self {
        Self {
            options: Arc::new(options),
            state: Arc::new(Mutex::new(ContextBatteryState::default())),
            worker: None,
        }
    }

    pub fn start(&mut self) {
        if self.worker.is_some() {
            return;
        }
        let control = Arc::new((Mutex::new(false), Condvar::new()));
        let worker_control = Arc::clone(&control);
        let options = Arc::clone(&self.options);
        let state = Arc::clone(&self.state);
        let interval = self.options.interval;
        let join = thread::spawn(move || {
            loop {
                tick_locked(&options, &state);
                let (stop, wake) = &*worker_control;
                let stopped = stop.lock().expect("context battery stop mutex poisoned");
                let (stopped, _) = wake
                    .wait_timeout(stopped, interval)
                    .expect("context battery stop condvar poisoned");
                if *stopped {
                    break;
                }
            }
        });
        self.worker = Some(MonitorWorker {
            control,
            join: Some(join),
        });
    }

    pub fn stop(&mut self) {
        let Some(mut worker) = self.worker.take() else {
            return;
        };
        let (stop, wake) = &*worker.control;
        *stop.lock().expect("context battery stop mutex poisoned") = true;
        wake.notify_all();
        if let Some(join) = worker.join.take() {
            let _ = join.join();
        }
    }

    pub fn tick(&self) {
        tick_locked(&self.options, &self.state);
    }
}

impl Drop for ContextBatteryMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn tick_locked(options: &ContextBatteryOptions, state: &Mutex<ContextBatteryState>) {
    let mut state = state.lock().expect("context battery state mutex poisoned");
    let mut snapshots = options.terminals.dashboard_snapshot();
    if options.follow_live_sessions && follow_live_sessions(options, &mut state, &snapshots) {
        snapshots = options.terminals.dashboard_snapshot();
    }
    let custom_profiles = options
        .custom_profile_ids
        .as_ref()
        .map(|source| source())
        .unwrap_or_default();
    let tracked = snapshots
        .into_iter()
        .filter(|info| {
            let profile = info.agent_profile.as_deref();
            is_context_meter_profile(profile, &custom_profiles)
                || is_claude_title_profile(profile)
                || is_codex_title_profile(profile)
        })
        .collect::<Vec<_>>();
    let active_ids = tracked
        .iter()
        .map(|info| info.id.clone())
        .collect::<HashSet<_>>();
    let active_codex_ids = tracked
        .iter()
        .filter(|info| is_codex_title_profile(info.agent_profile.as_deref()))
        .map(|info| info.id.clone())
        .collect::<HashSet<_>>();
    let active_agy_ids = tracked
        .iter()
        .filter(|info| is_agy_profile(info.agent_profile.as_deref()))
        .map(|info| info.id.clone())
        .collect::<HashSet<_>>();
    state
        .codex_bindings
        .retain(|id, _| active_codex_ids.contains(id));
    state
        .agy_bindings
        .retain(|id, _| active_agy_ids.contains(id));
    state.claude_reads.retain(|id, _| active_ids.contains(id));
    state.codex_reads.retain(|id, _| active_ids.contains(id));
    state.agy_reads.retain(|id, _| active_ids.contains(id));
    state
        .claude_summary_scans
        .retain(|id, _| active_ids.contains(id));

    // Sequential binding is intentional: same-cwd panes must not claim one session.
    for info in &tracked {
        let mut reserved = tracked
            .iter()
            .filter(|other| other.id != info.id)
            .filter_map(|other| other.native_session_id.clone())
            .collect::<Vec<_>>();
        if is_agy_profile(info.agent_profile.as_deref()) {
            reserved.extend(
                state
                    .agy_bindings
                    .iter()
                    .filter(|(id, _)| id.as_str() != info.id)
                    .map(|(_, binding)| binding.conversation_id.clone()),
            );
        }
        measure_one(options, &mut state, info, &custom_profiles, &reserved);
    }
}

fn follow_live_sessions(
    options: &ContextBatteryOptions,
    state: &mut ContextBatteryState,
    snapshots: &[TerminalInfo],
) -> bool {
    let mut rebound = false;
    if state.live_sessions.is_none() {
        let mut tracker_options = options.live_session_options.clone();
        tracker_options.claude_projects_root = Some(options.projects_root.clone());
        state.live_sessions = Some(ClaudeLiveSessionTracker::new(tracker_options));
    }
    let tracker = state
        .live_sessions
        .as_mut()
        .expect("tracker initialized above");
    for info in snapshots {
        if !is_claude_title_profile(info.agent_profile.as_deref())
            || info.pid == 0
            || info.cwd.is_empty()
        {
            continue;
        }
        let reserved_session_ids = snapshots
            .iter()
            .filter(|other| other.id != info.id)
            .filter_map(|other| other.native_session_id.clone())
            .collect();
        let pane = LiveSessionPane {
            terminal_id: info.id.clone(),
            shell_pid: i64::from(info.pid),
            cwd: info.cwd.clone(),
            started_at: info.started_at.clone(),
            native_session_id: info.native_session_id.clone(),
            reserved_session_ids,
        };
        if let Some(next) = tracker.follow(&pane)
            && info.native_session_id.as_deref() != Some(next.as_str())
        {
            options.terminals.set_native_session_id(&info.id, &next);
            rebound = true;
        }
    }
    rebound
}

fn measure_one(
    options: &ContextBatteryOptions,
    state: &mut ContextBatteryState,
    info: &TerminalInfo,
    custom_profiles: &BTreeSet<String>,
    reserved_session_ids: &[String],
) {
    if info.cwd.is_empty() {
        return;
    }
    let profile = info.agent_profile.as_deref().unwrap_or_default();
    if profile.starts_with("claude-") {
        if info.agent_summary_title.is_some()
            && is_usable_native_session_title(&info.title, shell_title(info.profile), &info.cwd)
        {
            options.terminals.set_agent_summary_title(&info.id, None);
        }
        let Some(native_session_id) = info.native_session_id.as_deref() else {
            return;
        };
        let Some(resolved) = resolve_latest_session_jsonl(
            &info.cwd,
            &options.projects_root,
            Some(native_session_id),
        ) else {
            return;
        };
        if state
            .claude_reads
            .get(&info.id)
            .is_some_and(|last| last.file == resolved.file && last.mtime_ms == resolved.mtime_ms)
        {
            return;
        }
        let recap = read_claude_recap(&resolved.file);
        options
            .terminals
            .set_agent_recap(&info.id, recap.as_deref());
        publish_claude_summary_title(options, state, info, &resolved.file);
        state.claude_reads.insert(
            info.id.clone(),
            ClaudeRead {
                file: resolved.file.clone(),
                mtime_ms: resolved.mtime_ms,
            },
        );
        if !is_context_meter_profile(Some(profile), custom_profiles) {
            return;
        }
        let Some(usage) = read_claude_context_usage(&resolved.file) else {
            return;
        };
        load_claude_tier_cache(options, state);
        let mut window = claude_context_window(usage.model.as_deref());
        if profile == "claude-official" && window.is_some_and(|window| usage.used_tokens > window) {
            window = (usage.used_tokens <= 1_000_000).then_some(1_000_000);
            if window == Some(1_000_000) {
                learn_claude_tier(options, state, profile);
            }
        } else if profile == "claude-official"
            && window == Some(200_000)
            && state
                .claude_tier_cache
                .as_ref()
                .and_then(|tiers| tiers.get(profile))
                == Some(&1_000_000)
        {
            window = Some(1_000_000);
        }
        let percent =
            window.map(|window| ((usage.used_tokens as f64 / window as f64) * 100.0).min(100.0));
        options.terminals.set_context_usage(
            &info.id,
            usage.used_tokens,
            window,
            percent,
            usage.model.as_deref(),
        );
        return;
    }

    if is_agy_profile(Some(profile)) {
        measure_agy(options, state, info, reserved_session_ids);
        return;
    }

    let Some(started_ms) = parse_time_ms(&info.started_at) else {
        return;
    };
    let Some(resolved) = resolve_codex_rollout(
        options,
        state,
        &info.id,
        profile,
        &info.cwd,
        info.native_session_id.as_deref(),
        started_ms,
    ) else {
        return;
    };
    let Ok(file_info) = fs::metadata(&resolved.file) else {
        return;
    };
    let file_mtime_ms = metadata_modified_ms(&file_info);
    let db_mtime_ms = fs::metadata(&resolved.state_db_path)
        .map(|metadata| metadata_modified_ms(&metadata))
        .unwrap_or(0);
    let last = state.codex_reads.get(&info.id);
    let file_changed =
        last.is_none_or(|last| last.file != resolved.file || last.file_mtime_ms != file_mtime_ms);
    let db_changed =
        last.is_none_or(|last| last.file != resolved.file || last.db_mtime_ms != db_mtime_ms);
    if !file_changed && !db_changed {
        return;
    }
    if db_changed {
        let title =
            read_codex_thread_title(&resolved.state_db_path, &resolved.file, Some(&info.cwd));
        options
            .terminals
            .set_agent_summary_title(&info.id, title.as_deref());
    }
    if file_changed
        && is_context_meter_profile(Some(profile), custom_profiles)
        && let Some(usage) = read_codex_context_usage(&resolved.file)
    {
        let percent = usage
            .window_tokens
            .map(|window| ((usage.used_tokens as f64 / window as f64) * 100.0).min(100.0));
        options.terminals.set_context_usage(
            &info.id,
            usage.used_tokens,
            usage.window_tokens,
            percent,
            usage.model.as_deref(),
        );
    }
    state.codex_reads.insert(
        info.id.clone(),
        CodexRead {
            file: resolved.file,
            file_mtime_ms,
            db_mtime_ms,
        },
    );
}

fn measure_agy(
    options: &ContextBatteryOptions,
    state: &mut ContextBatteryState,
    info: &TerminalInfo,
    reserved_session_ids: &[String],
) {
    let mut resolver = TerminalSessionFileResolver::new(
        options.projects_root.clone(),
        options.codex_sessions_root.clone(),
    )
    .with_agy_root(options.agy_root.clone());
    let resolved = resolver.resolve(&TerminalSessionDescriptor {
        terminal_id: info.id.clone(),
        cwd: info.cwd.clone(),
        started_at: info.started_at.clone(),
        native_session_id: info.native_session_id.clone(),
        provider: SessionProvider::Agy,
        reserved_session_ids: reserved_session_ids.to_vec(),
    });
    if resolved.status != SessionStatus::Ready {
        return;
    }
    let Some(file) = resolved.file.clone() else {
        return;
    };
    if let Some(conversation_id) = resolved.rebound_session_id.as_deref()
        && info.native_session_id.as_deref() != Some(conversation_id)
    {
        options
            .terminals
            .set_native_session_id(&info.id, conversation_id);
    }
    let conversation_id = resolved
        .rebound_session_id
        .clone()
        .or_else(|| info.native_session_id.clone())
        .or_else(|| session_id_from_file(&file, SessionProvider::Agy));
    let Some(conversation_id) = conversation_id else {
        return;
    };
    state.agy_bindings.insert(
        info.id.clone(),
        AgyBinding {
            conversation_id: conversation_id.clone(),
        },
    );

    let file_mtime_ms = fs::metadata(&file)
        .map(|metadata| metadata_modified_ms(&metadata))
        .unwrap_or(0);
    let db_path = options.agy_root.join("conversation_summaries.db");
    let db_wal_path = db_path.with_file_name("conversation_summaries.db-wal");
    let db_mtime_ms = [&db_path, &db_wal_path]
        .into_iter()
        .filter_map(|path| fs::metadata(path).ok())
        .map(|metadata| metadata_modified_ms(&metadata))
        .max()
        .unwrap_or(0);
    let annotation = options
        .agy_root
        .join("annotations")
        .join(format!("{conversation_id}.pbtxt"));
    let annotation_mtime_ms = fs::metadata(&annotation)
        .map(|metadata| metadata_modified_ms(&metadata))
        .unwrap_or(0);
    let last = state.agy_reads.get(&info.id);
    let file_changed =
        last.is_none_or(|last| last.file != file || last.file_mtime_ms != file_mtime_ms);
    let metadata_changed = last.is_none_or(|last| {
        last.file != file
            || last.db_mtime_ms != db_mtime_ms
            || last.annotation_mtime_ms != annotation_mtime_ms
    });
    if metadata_changed {
        let title = read_agy_summary_title(&options.agy_root, &conversation_id, &file);
        options
            .terminals
            .set_agent_summary_title(&info.id, title.as_deref());
    }
    if file_changed && let Some(usage) = read_agy_context_usage(&file) {
        let percent = usage
            .window_tokens
            .map(|window| ((usage.used_tokens as f64 / window as f64) * 100.0).min(100.0));
        options.terminals.set_context_usage(
            &info.id,
            usage.used_tokens,
            usage.window_tokens,
            percent,
            usage.model.as_deref(),
        );
    }
    state.agy_reads.insert(
        info.id.clone(),
        AgyRead {
            file,
            file_mtime_ms,
            db_mtime_ms,
            annotation_mtime_ms,
        },
    );
}

fn normalize_agy_title(value: &str) -> Option<String> {
    normalize_codex_thread_title(clean_session_title(value)?.as_str())
}

fn agy_preview_title(value: &str) -> Option<String> {
    let record = serde_json::json!({
        "source": "USER_EXPLICIT",
        "type": "USER_INPUT",
        "content": value,
    });
    parse_agy_transcript_record(&record, 0).and_then(|message| normalize_agy_title(&message.text))
}

fn read_agy_annotation_title(file: impl AsRef<Path>) -> Option<String> {
    let mut raw = String::new();
    File::open(file)
        .ok()?
        .take(TAIL_BYTES as u64)
        .read_to_string(&mut raw)
        .ok()?;
    let start = raw.find("title:")? + "title:".len();
    let rest = raw[start..].trim_start();
    let mut chars = rest.char_indices();
    if chars.next()?.1 != '"' {
        return None;
    }
    let mut title = String::new();
    let mut escaped = false;
    for (_, character) in chars {
        if escaped {
            title.push(match character {
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                other => other,
            });
            escaped = false;
        } else if character == '\\' {
            escaped = true;
        } else if character == '"' {
            return normalize_agy_title(&title);
        } else {
            title.push(character);
        }
    }
    None
}

pub fn read_agy_summary_title(
    agy_root: impl AsRef<Path>,
    conversation_id: &str,
    transcript: impl AsRef<Path>,
) -> Option<String> {
    let agy_root = agy_root.as_ref();
    let metadata = read_agy_conversation_metadata(agy_root, conversation_id);
    if let Some(title) = metadata
        .as_ref()
        .and_then(|metadata| metadata.title.as_deref())
        .and_then(normalize_agy_title)
    {
        return Some(title);
    }
    if let Some(title) = read_agy_annotation_title(
        agy_root
            .join("annotations")
            .join(format!("{conversation_id}.pbtxt")),
    ) {
        return Some(title);
    }
    if let Some(title) = metadata
        .as_ref()
        .and_then(|metadata| metadata.preview.as_deref())
        .and_then(agy_preview_title)
    {
        return Some(title);
    }
    let handle = File::open(transcript).ok()?;
    for (index, line) in BufReader::new(handle).lines().enumerate() {
        let Ok(line) = line else { break };
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if let Some(message) = parse_agy_transcript_record(&record, index)
            && message.role == TranscriptRole::User
            && let Some(title) = normalize_agy_title(&message.text)
        {
            return Some(title);
        }
    }
    None
}

fn publish_claude_summary_title(
    options: &ContextBatteryOptions,
    state: &mut ContextBatteryState,
    info: &TerminalInfo,
    file: &Path,
) {
    let scanner = state
        .claude_summary_scans
        .entry(info.id.clone())
        .or_default();
    scanner.update(file);
    let derived = claude_session_summary_from_scan(&scanner.result);
    if !is_usable_native_session_title(&info.title, shell_title(info.profile), &info.cwd) {
        if info.agent_summary_title.as_deref() != derived.as_deref() {
            options
                .terminals
                .set_agent_summary_title(&info.id, derived.as_deref());
        }
    } else if info.agent_summary_title.is_some() {
        options.terminals.set_agent_summary_title(&info.id, None);
    }
}

fn load_claude_tier_cache(options: &ContextBatteryOptions, state: &mut ContextBatteryState) {
    if state.claude_tier_cache.is_some() {
        return;
    }
    let mut tiers = BTreeMap::new();
    if let Some(path) = &options.claude_tier_cache_path
        && let Ok(raw) = fs::read_to_string(path)
        && let Ok(Value::Object(values)) = serde_json::from_str::<Value>(&raw)
    {
        for (profile, value) in values {
            if value.as_u64() == Some(1_000_000) {
                tiers.insert(profile, 1_000_000);
            }
        }
    }
    state.claude_tier_cache = Some(tiers);
}

fn learn_claude_tier(
    options: &ContextBatteryOptions,
    state: &mut ContextBatteryState,
    profile: &str,
) {
    let Some(path) = &options.claude_tier_cache_path else {
        return;
    };
    let tiers = state.claude_tier_cache.get_or_insert_with(BTreeMap::new);
    if tiers.get(profile) == Some(&1_000_000) {
        return;
    }
    tiers.insert(profile.to_owned(), 1_000_000);
    if let Ok(json) = serde_json::to_string(tiers) {
        let _ = fs::write(path, json);
    }
}

fn resolve_codex_rollout(
    options: &ContextBatteryOptions,
    state: &mut ContextBatteryState,
    terminal_id: &str,
    profile: &str,
    cwd: &str,
    native_session_id: Option<&str>,
    started_ms: i64,
) -> Option<CodexBinding> {
    if let Some(bound) = state.codex_bindings.get(terminal_id).cloned() {
        if bound.file.is_file() {
            return Some(bound);
        }
        state.codex_bindings.remove(terminal_id);
    }
    let storage = codex_storage(options, profile);
    let candidates = list_recent_codex_rollouts(&storage.sessions_root, started_ms);
    let reserved = state
        .codex_bindings
        .iter()
        .filter(|(id, _)| id.as_str() != terminal_id)
        .map(|(_, binding)| binding.file.to_string_lossy().to_lowercase())
        .collect::<HashSet<_>>();
    if let Some(native_session_id) = native_session_id {
        let suffix = format!("-{}.jsonl", native_session_id.to_lowercase());
        if let Some(candidate) = candidates.iter().find(|candidate| {
            let file = candidate.file.to_string_lossy().to_lowercase();
            file.ends_with(&suffix) && !reserved.contains(&file)
        }) {
            let next = CodexBinding {
                file: candidate.file.clone(),
                state_db_path: storage.state_db_path,
            };
            state
                .codex_bindings
                .insert(terminal_id.to_owned(), next.clone());
            return Some(next);
        }
    }
    let term_cwd = cwd.replace('\\', "/").to_lowercase();
    let mut matches = candidates
        .iter()
        .filter(|candidate| !reserved.contains(&candidate.file.to_string_lossy().to_lowercase()))
        .filter_map(|candidate| {
            let meta = read_codex_session_meta(&candidate.file)?;
            let meta_cwd = meta.cwd?.replace('\\', "/").to_lowercase();
            if meta_cwd != term_cwd {
                return None;
            }
            let diff = meta.started_at_ms.abs_diff(started_ms) as i64;
            (diff <= 120_000).then_some((candidate.file.clone(), diff))
        })
        .collect::<Vec<_>>();
    matches.sort_by_key(|(_, diff)| *diff);
    let (file, best_diff) = matches.first()?.clone();
    if matches
        .get(1)
        .is_some_and(|(_, runner_up)| runner_up - best_diff < 5_000)
    {
        return None;
    }
    let next = CodexBinding {
        file,
        state_db_path: storage.state_db_path,
    };
    state
        .codex_bindings
        .insert(terminal_id.to_owned(), next.clone());
    Some(next)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexStorage {
    pub sessions_root: PathBuf,
    pub state_db_path: PathBuf,
}

pub fn resolve_codex_storage(
    agent_profile: &str,
    profile_homes: &BTreeMap<String, PathBuf>,
    defaults: &CodexStorage,
) -> CodexStorage {
    let explicit = profile_homes
        .get(agent_profile)
        .map(|path| path.to_string_lossy().trim().to_owned())
        .unwrap_or_default();
    let mut profile_home = PathBuf::from(explicit);
    if profile_home.as_os_str().is_empty() && agent_profile == "codex-local-main" {
        profile_home = std::env::var_os("COTERM_CODEX_HOME")
            .map(PathBuf::from)
            .unwrap_or_default();
    } else if profile_home.as_os_str().is_empty() && agent_profile == "codex-local-long" {
        profile_home = std::env::var_os("COTERM_CODEX_LONG_HOME")
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("COTERM_PROXY_DIR")
                    .map(PathBuf::from)
                    .map(|path| path.join("codex_long"))
            })
            .unwrap_or_default();
    }
    if profile_home.as_os_str().is_empty() {
        defaults.clone()
    } else {
        CodexStorage {
            sessions_root: profile_home.join("sessions"),
            state_db_path: profile_home.join("state_5.sqlite"),
        }
    }
}

fn codex_storage(options: &ContextBatteryOptions, profile: &str) -> CodexStorage {
    resolve_codex_storage(
        profile,
        &options
            .codex_profile_homes
            .as_ref()
            .map(|source| source())
            .unwrap_or_default(),
        &CodexStorage {
            sessions_root: options.codex_sessions_root.clone(),
            state_db_path: options.codex_state_db_path.clone(),
        },
    )
}

pub fn normalize_codex_thread_title(value: &str) -> Option<String> {
    let clean = value.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.is_empty() {
        return None;
    }
    if clean.chars().count() <= MAX_CODEX_HEADER_TITLE_CHARS {
        Some(clean)
    } else {
        let mut bounded = clean
            .chars()
            .take(MAX_CODEX_HEADER_TITLE_CHARS - 1)
            .collect::<String>();
        bounded.push('…');
        Some(bounded)
    }
}

pub fn is_prompt_echo_title(title: &str, prompt: Option<&str>, preview: Option<&str>) -> bool {
    if title.chars().count() < MIN_PROMPT_ECHO_CHARS {
        return false;
    }
    let needle = title.to_lowercase();
    [prompt, preview]
        .into_iter()
        .flatten()
        .any(|source| source.to_lowercase().starts_with(&needle))
}

/// Read only a bound Codex thread's title. Generated `name` wins; a raw prompt,
/// preview or shell/cwd placeholder in `title` is deliberately suppressed.
pub fn read_codex_thread_title(
    state_db_path: impl AsRef<Path>,
    rollout_file: impl AsRef<Path>,
    cwd: Option<&str>,
) -> Option<String> {
    let rollout_file = rollout_file.as_ref().to_string_lossy().into_owned();
    (|| {
        let db =
            Connection::open_with_flags(state_db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()?;
        let mut pragma = db.prepare("PRAGMA table_info(threads)").ok()?;
        let columns = pragma
            .query_map([], |row| row.get::<_, String>(1))
            .ok()?
            .filter_map(Result::ok)
            .collect::<HashSet<_>>();
        if !columns.contains("id") {
            return None;
        }
        let thread_id =
            session_id_from_file(&rollout_file, SessionProvider::Codex).unwrap_or_default();
        let selectable = [
            "name",
            "title",
            "first_user_message",
            "preview",
            "cwd",
            "rollout_path",
        ]
        .into_iter()
        .filter(|name| columns.contains(*name))
        .collect::<Vec<_>>();
        if !selectable.contains(&"name") && !selectable.contains(&"title") {
            return None;
        }
        let has_rollout = columns.contains("rollout_path");
        let predicate = if has_rollout {
            "rollout_path = ?1 OR id = ?2"
        } else {
            "id = ?1"
        };
        let order = if has_rollout {
            "ORDER BY CASE WHEN rollout_path = ?3 THEN 0 ELSE 1 END"
        } else {
            ""
        };
        let sql = format!(
            "SELECT {} FROM threads WHERE {} {} LIMIT 1",
            selectable.join(", "),
            predicate,
            order
        );
        let mut statement = db.prepare(&sql).ok()?;
        let query = if has_rollout {
            statement
                .query_row(params![rollout_file, thread_id, rollout_file], |row| {
                    (0..selectable.len())
                        .map(|index| row.get::<_, Option<String>>(index))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .optional()
        } else {
            statement
                .query_row(params![thread_id], |row| {
                    (0..selectable.len())
                        .map(|index| row.get::<_, Option<String>>(index))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .optional()
        };
        let row = query.ok().flatten()?;
        let value = |column: &str| {
            selectable
                .iter()
                .position(|candidate| *candidate == column)
                .and_then(|index| row.get(index).cloned().flatten())
        };
        if let Some(name) = value("name")
            .as_deref()
            .and_then(normalize_codex_thread_title)
        {
            return Some(name);
        }
        let title = value("title")
            .as_deref()
            .and_then(normalize_codex_thread_title)?;
        let prompt = value("first_user_message")
            .as_deref()
            .and_then(normalize_codex_thread_title);
        let preview = value("preview")
            .as_deref()
            .and_then(normalize_codex_thread_title);
        let state_cwd = value("cwd")
            .filter(|value| !value.trim().is_empty())
            .or_else(|| cwd.map(str::to_owned));
        let cwd_name = state_cwd
            .as_deref()
            .map(|value| value.trim_end_matches(['/', '\\']))
            .and_then(|value| value.rsplit(['/', '\\']).next())
            .map(str::trim)
            .unwrap_or_default()
            .to_lowercase();
        let mut placeholders = [
            "codex",
            "shell",
            "powershell",
            "pwsh",
            "cmd",
            "bash",
            "zsh",
            "untitled",
            "new thread",
            "new chat",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect::<HashSet<_>>();
        placeholders.insert(cwd_name);
        if let Some(prompt) = &prompt {
            placeholders.insert(prompt.to_lowercase());
        }
        if let Some(preview) = &preview {
            placeholders.insert(preview.to_lowercase());
        }
        if placeholders.contains(&title.to_lowercase())
            || is_prompt_echo_title(&title, prompt.as_deref(), preview.as_deref())
        {
            return None;
        }
        Some(title)
    })()
}

pub fn read_claude_recap(file: impl AsRef<Path>) -> Option<String> {
    for line in read_jsonl_tail(file, TAIL_BYTES).into_iter().rev() {
        if line.get("type").and_then(Value::as_str) != Some("system")
            || line.get("subtype").and_then(Value::as_str) != Some("away_summary")
        {
            continue;
        }
        let Some(content) = line.get("content").and_then(Value::as_str) else {
            continue;
        };
        let recap = content.split_whitespace().collect::<Vec<_>>().join(" ");
        if !recap.is_empty() {
            return Some(recap.chars().take(180).collect());
        }
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub model: Option<String>,
}

pub fn read_claude_context_usage(file: impl AsRef<Path>) -> Option<ContextUsage> {
    let lines = read_jsonl_tail(file, TAIL_BYTES);
    let mut last_model = None;
    let mut latest_usage = None;
    for record in lines.into_iter().rev() {
        if record.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(message) = record.get("message").and_then(Value::as_object) else {
            continue;
        };
        if last_model.is_none()
            && let Some(model) = message.get("model").and_then(Value::as_str)
            && !model.is_empty()
            && model != "<synthetic>"
        {
            last_model = Some(model.to_owned());
        }
        let Some(usage) = message.get("usage").and_then(Value::as_object) else {
            continue;
        };
        let total = [
            "input_tokens",
            "cache_read_input_tokens",
            "cache_creation_input_tokens",
            "output_tokens",
        ]
        .into_iter()
        .map(|key| num_or_zero(usage.get(key)))
        .sum::<u64>();
        if total > 0 && latest_usage.is_none() {
            latest_usage = Some(total);
        }
        if let Some(used_tokens) = latest_usage
            && last_model.is_some()
        {
            return Some(ContextUsage {
                used_tokens,
                model: last_model,
            });
        }
    }
    latest_usage.map(|used_tokens| ContextUsage {
        used_tokens,
        model: last_model,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodexContextUsage {
    pub used_tokens: u64,
    pub window_tokens: Option<u64>,
    pub model: Option<String>,
}

pub fn read_codex_context_usage(file: impl AsRef<Path>) -> Option<CodexContextUsage> {
    for record in read_jsonl_tail(file, TAIL_BYTES).into_iter().rev() {
        let Some(payload) = record.get("payload").and_then(Value::as_object) else {
            continue;
        };
        if payload.get("type").and_then(Value::as_str) != Some("token_count") {
            continue;
        }
        let Some(info) = payload.get("info").and_then(Value::as_object) else {
            continue;
        };
        let Some(last) = info.get("last_token_usage").and_then(Value::as_object) else {
            continue;
        };
        // input_tokens already includes cached_input_tokens; adding both double-counts.
        let used_tokens = num_or_zero(last.get("input_tokens"))
            .saturating_add(num_or_zero(last.get("output_tokens")));
        if used_tokens == 0 {
            continue;
        }
        return Some(CodexContextUsage {
            used_tokens,
            window_tokens: num_or_positive(info.get("model_context_window")),
            model: info
                .get("model")
                .and_then(Value::as_str)
                .filter(|model| !model.is_empty())
                .map(str::to_owned),
        });
    }
    None
}

pub fn read_agy_context_usage(file: impl AsRef<Path>) -> Option<CodexContextUsage> {
    let file = file.as_ref();
    if let Some(usage) = agy_context_usage_from_records(read_jsonl_tail(file, TAIL_BYTES)) {
        return Some(usage);
    }
    if file
        .file_name()
        .is_some_and(|name| name == "transcript_full.jsonl")
        && let Some(usage) = agy_context_usage_from_records(read_jsonl_tail(
            file.with_file_name("transcript.jsonl"),
            TAIL_BYTES,
        ))
    {
        return Some(usage);
    }
    agy_context_usage_from_records(read_jsonl_tail(file, AGY_USAGE_FALLBACK_TAIL_BYTES))
}

fn agy_context_usage_from_records(records: Vec<Value>) -> Option<CodexContextUsage> {
    for record in records.into_iter().rev() {
        if record.get("type").and_then(Value::as_str) != Some("PLANNER_RESPONSE") {
            continue;
        }
        let empty = serde_json::Map::new();
        let usage = record
            .get("usage")
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let token = |name: &str| num_or_zero(record.get(name)).max(num_or_zero(usage.get(name)));
        let used_tokens = token("input_tokens")
            .saturating_add(token("cache_read_tokens"))
            .saturating_add(token("output_tokens"));
        if used_tokens == 0 {
            continue;
        }
        let model = record
            .get("model")
            .and_then(Value::as_str)
            .filter(|model| !model.trim().is_empty())
            .map(str::to_owned);
        let lowered = model.as_deref().unwrap_or_default().to_lowercase();
        let window_tokens = if lowered.contains("gemini") {
            Some(1_000_000)
        } else if lowered.contains("claude") {
            Some(if used_tokens > 200_000 {
                1_000_000
            } else {
                200_000
            })
        } else {
            Some(1_000_000)
        };
        return Some(CodexContextUsage {
            used_tokens,
            window_tokens,
            model,
        });
    }
    None
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionFileStamp {
    pub file: PathBuf,
    pub mtime_ms: i64,
}

pub fn resolve_latest_session_jsonl(
    cwd: &str,
    projects_root: impl AsRef<Path>,
    native_session_id: Option<&str>,
) -> Option<SessionFileStamp> {
    if cwd.is_empty() {
        return None;
    }
    let folder = projects_root.as_ref().join(munge_claude_cwd(cwd));
    if let Some(native_session_id) = native_session_id {
        let file = folder.join(format!("{native_session_id}.jsonl"));
        let mtime_ms = metadata_modified_ms(&fs::metadata(&file).ok()?);
        return Some(SessionFileStamp { file, mtime_ms });
    }
    let mut newest = None;
    for entry in fs::read_dir(folder).ok()? {
        let Ok(entry) = entry else { continue };
        if entry.file_name().to_string_lossy().ends_with(".jsonl")
            && let Ok(metadata) = entry.metadata()
            && metadata.is_file()
        {
            let candidate = SessionFileStamp {
                file: entry.path(),
                mtime_ms: metadata_modified_ms(&metadata),
            };
            if newest
                .as_ref()
                .is_none_or(|current: &SessionFileStamp| candidate.mtime_ms > current.mtime_ms)
            {
                newest = Some(candidate);
            }
        }
    }
    newest
}

pub fn munge_cwd(cwd: &str) -> String {
    munge_claude_cwd(cwd)
}

pub fn claude_context_window(model: Option<&str>) -> Option<u64> {
    let model = model?.to_lowercase();
    if model.contains("my-qwen") {
        Some(MYQWEN_CLAUDE_CONTEXT_WINDOW)
    } else if model.contains("[1m]") || model.contains("-1m") || model.contains("fable") {
        Some(1_000_000)
    } else if model.contains("claude") {
        Some(200_000)
    } else {
        None
    }
}

pub fn is_agy_profile(profile: Option<&str>) -> bool {
    matches!(profile, Some("agy")) || profile.is_some_and(|profile| profile.starts_with("agy-"))
}

pub fn is_context_meter_profile(profile: Option<&str>, custom_profiles: &BTreeSet<String>) -> bool {
    let Some(profile) = profile else { return false };
    if is_agy_profile(Some(profile)) {
        return true;
    }
    if matches!(
        profile,
        "claude-official" | "codex-official" | "claude-local-long2" | "codex-local-long2"
    ) {
        return true;
    }
    if matches!(
        profile,
        "codex-local-main" | "codex-local-max" | "codex-local-long"
    ) {
        return false;
    }
    profile == "codex-team" || (profile.starts_with("codex-") && custom_profiles.contains(profile))
}

pub fn is_codex_title_profile(profile: Option<&str>) -> bool {
    profile.is_some_and(|profile| profile.starts_with("codex-"))
}

pub fn is_claude_title_profile(profile: Option<&str>) -> bool {
    profile.is_some_and(|profile| profile.starts_with("claude-"))
}

/// Compatibility clean-view reader backed by the stricter shared Claude parser.
pub fn parse_transcript_record(record: &Value) -> Option<TranscriptMessage> {
    parse_claude_transcript_record(record, 0)
}

pub fn read_transcript_messages(
    file: impl AsRef<Path>,
    max_messages: usize,
) -> Vec<TranscriptMessage> {
    let mut messages = Vec::new();
    let Ok(handle) = File::open(file) else {
        return messages;
    };
    for line in BufReader::new(handle).lines() {
        let Ok(line) = line else { break };
        if line.is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        let Some(message) = parse_claude_transcript_record(&record, messages.len()) else {
            continue;
        };
        messages.push(message);
        if max_messages == 0 {
            messages.clear();
        } else if messages.len() > max_messages {
            let excess = messages.len() - max_messages;
            messages.drain(..excess);
        }
    }
    messages
}

pub(crate) fn read_jsonl_tail(file: impl AsRef<Path>, cap: usize) -> Vec<Value> {
    let file = file.as_ref();
    let Ok(info) = fs::metadata(file) else {
        return Vec::new();
    };
    let start = info.len().saturating_sub(cap as u64);
    let Ok(mut handle) = File::open(file) else {
        return Vec::new();
    };
    if handle.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut bytes = Vec::new();
    if handle.take(cap as u64).read_to_end(&mut bytes).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&bytes);
    let mut lines = text.split('\n').collect::<Vec<_>>();
    if start > 0 && lines.len() > 1 {
        lines.remove(0);
    }
    lines
        .into_iter()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .collect()
}

fn list_recent_codex_rollouts(sessions_root: &Path, started_ms: i64) -> Vec<SessionFileStamp> {
    let Some(started) = DateTime::from_timestamp_millis(started_ms) else {
        return Vec::new();
    };
    let local = started.with_timezone(&Local);
    let mut day_paths = BTreeSet::new();
    for offset in [-1, 0, 1] {
        let utc = started + chrono::Duration::days(offset);
        let local_date = local + chrono::Duration::days(offset);
        for (year, month, day) in [
            (utc.year(), utc.month(), utc.day()),
            (local_date.year(), local_date.month(), local_date.day()),
        ] {
            day_paths.insert(
                sessions_root
                    .join(format!("{year:04}"))
                    .join(format!("{month:02}"))
                    .join(format!("{day:02}")),
            );
        }
    }
    let mut out = Vec::new();
    for day_path in day_paths {
        let Ok(entries) = fs::read_dir(day_path) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let mtime_ms = metadata_modified_ms(&metadata);
            if mtime_ms < started_ms - 60_000 {
                continue;
            }
            out.push(SessionFileStamp {
                file: entry.path(),
                mtime_ms,
            });
        }
    }
    out.sort_by_key(|entry| std::cmp::Reverse(entry.mtime_ms));
    out
}

pub(crate) fn metadata_modified_ms(metadata: &fs::Metadata) -> i64 {
    match metadata.modified() {
        Ok(modified) => match modified.duration_since(UNIX_EPOCH) {
            Ok(duration) => duration.as_millis() as i64,
            Err(error) => -(error.duration().as_millis() as i64),
        },
        Err(_) => 0,
    }
}

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_time_ms(value: &str) -> Option<i64> {
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|date| date.timestamp_millis())
}

fn num_or_zero(value: Option<&Value>) -> u64 {
    value
        .and_then(|value| {
            value.as_u64().or_else(|| {
                value
                    .as_f64()
                    .filter(|number| number.is_finite() && *number > 0.0)
                    .map(|number| number as u64)
            })
        })
        .unwrap_or(0)
}

fn num_or_positive(value: Option<&Value>) -> Option<u64> {
    let value = num_or_zero(value);
    (value > 0).then_some(value)
}

#[cfg(test)]
#[path = "context_meter/terminal_utilities.rs"]
mod terminal_utilities;
