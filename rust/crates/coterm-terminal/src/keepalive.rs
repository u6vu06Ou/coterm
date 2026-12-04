//! Main-process prompt-cache keepalive scheduling.
//!
//! Human activity owns the hard protection window. Model output owns cache
//! freshness; a due ping never refreshes an already-cold paid prompt cache.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::Utc;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const CLAUDE_KEEPALIVE_INTERVAL_MS: i64 = 55 * 60 * 1_000;
pub const CODEX_KEEPALIVE_INTERVAL_MS: i64 = 25 * 60 * 1_000;
pub const CLAUDE_CACHE_TTL_MS: i64 = 60 * 60 * 1_000;
pub const CODEX_CACHE_TTL_MS: i64 = 30 * 60 * 1_000;
pub const CLAUDE_KEEPALIVE_PROMPT: &str = "/btw 不用做任何事";
pub const CODEX_KEEPALIVE_PROMPT: &str = "/btw 不用做任何事";
pub const KEEPALIVE_MAX_HOURS: u8 = 8;
pub const KEEPALIVE_PROFILES: &[&str] = &["claude-official", "codex-official", "codex-team"];
const TRANSCRIPT_TAIL_BYTES: u64 = 64_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelTurnFreshness {
    /// Authoritative last main-thread model turn (epoch milliseconds).
    TurnAt(i64),
    /// Authoritative transcript answer: there are no model turns to preserve.
    NoTurns,
    /// No better source; use the manager's observed PTY-output clock.
    NoBetterSource,
}

pub type KeepaliveCanInject = dyn Fn(&str) -> bool + Send + Sync;
pub type KeepaliveInject = dyn Fn(&str, &str) -> bool + Send + Sync;
pub type KeepaliveModelTurnProbe = dyn Fn(&str) -> Result<ModelTurnFreshness, ()> + Send + Sync;
pub type KeepaliveClock = dyn Fn() -> i64 + Send + Sync;

#[derive(Clone, Default)]
pub struct KeepaliveDependencies {
    pub can_inject: Option<Arc<KeepaliveCanInject>>,
    pub inject: Option<Arc<KeepaliveInject>>,
    pub last_model_turn_at: Option<Arc<KeepaliveModelTurnProbe>>,
    pub now: Option<Arc<KeepaliveClock>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalKeepaliveState {
    pub terminal_id: String,
    pub profile: Option<String>,
    pub eligible: bool,
    pub override_hours: Option<u8>,
    pub effective_hours: u8,
    pub cooled: bool,
}

#[derive(Debug)]
struct KeepaliveEntry {
    profile: Option<String>,
    last_human_activity_at: i64,
    last_turn_at: i64,
    next_check_at: i64,
    pending_input: String,
    override_hours: Option<u8>,
    cooled: bool,
    seq: u64,
}

#[derive(Debug)]
struct KeepaliveInner {
    hours: u8,
    entries: BTreeMap<String, KeepaliveEntry>,
    disposed: bool,
}

struct Shared {
    inner: Mutex<KeepaliveInner>,
    /// Serializes scheduler and public deterministic ticks against each other.
    tick_gate: Mutex<()>,
    dependencies: KeepaliveDependencies,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, KeepaliveInner> {
        // A callback panic must not permanently disable keepalive for all panes.
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn now(&self) -> i64 {
        self.dependencies
            .now
            .as_ref()
            .map_or_else(|| Utc::now().timestamp_millis(), |now| now())
    }
}

pub struct ClaudeKeepaliveManager {
    shared: Arc<Shared>,
    wake: Sender<()>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ClaudeKeepaliveManager {
    pub fn new(hours: u8, dependencies: KeepaliveDependencies) -> Self {
        let shared = Arc::new(Shared {
            inner: Mutex::new(KeepaliveInner {
                hours,
                entries: BTreeMap::new(),
                disposed: false,
            }),
            dependencies,
            tick_gate: Mutex::new(()),
        });
        let (wake, receiver) = mpsc::channel();
        let worker_shared = Arc::clone(&shared);
        let worker_wake = wake.clone();
        let worker = thread::Builder::new()
            .name("coterm-keepalive".to_owned())
            .spawn(move || run_scheduler(worker_shared, receiver, worker_wake))
            .expect("spawn keepalive scheduler");
        Self {
            shared,
            wake,
            worker: Mutex::new(Some(worker)),
        }
    }

    pub fn track_terminal(&self, terminal_id: &str, profile: Option<&str>) {
        let now = self.shared.now();
        let mut inner = self.shared.lock();
        if inner.disposed {
            return;
        }
        if let Some(entry) = inner.entries.get_mut(terminal_id) {
            entry.profile = profile.map(ToOwned::to_owned);
            entry.seq = entry.seq.wrapping_add(1);
        } else {
            inner.entries.insert(
                terminal_id.to_owned(),
                KeepaliveEntry {
                    profile: profile.map(ToOwned::to_owned),
                    last_human_activity_at: now,
                    last_turn_at: now,
                    next_check_at: now.saturating_add(interval_for(profile)),
                    pending_input: String::new(),
                    override_hours: None,
                    cooled: false,
                    seq: 1,
                },
            );
        }
        drop(inner);
        let _ = self.wake.send(());
    }

    pub fn set_profile(&self, terminal_id: &str, profile: Option<&str>) {
        let now = self.shared.now();
        let mut inner = self.shared.lock();
        if inner.disposed {
            return;
        }
        let Some(entry) = inner.entries.get_mut(terminal_id) else {
            drop(inner);
            self.track_terminal(terminal_id, profile);
            return;
        };
        let became_official =
            !is_keepalive_profile(entry.profile.as_deref()) && is_keepalive_profile(profile);
        entry.profile = profile.map(ToOwned::to_owned);
        if became_official {
            entry.last_human_activity_at = now;
            entry.last_turn_at = now;
            entry.next_check_at = now.saturating_add(interval_for(profile));
            entry.pending_input.clear();
            entry.override_hours = None;
            entry.cooled = false;
        }
        entry.seq = entry.seq.wrapping_add(1);
        drop(inner);
        let _ = self.wake.send(());
    }

    pub fn record_human_input(&self, terminal_id: &str, data: &str) {
        let now = self.shared.now();
        let mut inner = self.shared.lock();
        let Some(entry) = inner.entries.get_mut(terminal_id) else {
            return;
        };
        entry.last_human_activity_at = now;
        entry.next_check_at = now.saturating_add(interval_for(entry.profile.as_deref()));
        entry.pending_input = update_pending_input(&entry.pending_input, data);
        entry.cooled = false;
        entry.seq = entry.seq.wrapping_add(1);
        drop(inner);
        let _ = self.wake.send(());
    }

    pub fn record_automated_input(&self, terminal_id: &str, data: &str) {
        let now = self.shared.now();
        let mut inner = self.shared.lock();
        let Some(entry) = inner.entries.get_mut(terminal_id) else {
            return;
        };
        entry.next_check_at = now.saturating_add(interval_for(entry.profile.as_deref()));
        entry.pending_input = update_pending_input(&entry.pending_input, data);
        entry.seq = entry.seq.wrapping_add(1);
        drop(inner);
        let _ = self.wake.send(());
    }

    pub fn record_output(&self, terminal_id: &str) {
        let now = self.shared.now();
        let mut inner = self.shared.lock();
        let Some(entry) = inner.entries.get_mut(terminal_id) else {
            return;
        };
        entry.last_turn_at = now;
        entry.cooled = false;
        entry.next_check_at = now.saturating_add(interval_for(entry.profile.as_deref()));
        entry.seq = entry.seq.wrapping_add(1);
        drop(inner);
        let _ = self.wake.send(());
    }

    pub fn set_hours(&self, hours: u8) {
        let now = self.shared.now();
        let mut inner = self.shared.lock();
        let was_disabled = inner.hours == 0;
        inner.hours = hours;
        let profiles: Vec<(String, Option<String>)> = inner
            .entries
            .iter()
            .map(|(id, entry)| (id.clone(), entry.profile.clone()))
            .collect();
        for (terminal_id, profile) in profiles {
            if let Some(entry) = inner.entries.get_mut(&terminal_id) {
                if was_disabled && hours > 0 {
                    entry.next_check_at = now.saturating_add(interval_for(profile.as_deref()));
                }
                entry.seq = entry.seq.wrapping_add(1);
            }
        }
        drop(inner);
        let _ = self.wake.send(());
    }

    pub fn set_override_hours(
        &self,
        terminal_id: &str,
        hours: Option<f64>,
    ) -> TerminalKeepaliveState {
        if self.shared.lock().entries.contains_key(terminal_id) {
            // Entry already exists; no tracking side effects.
        } else {
            self.track_terminal(terminal_id, None);
        }
        let now = self.shared.now();
        let mut inner = self.shared.lock();
        if let Some(entry) = inner.entries.get_mut(terminal_id) {
            if let Some(hours) = hours {
                let clamped = hours.clamp(0.0, f64::from(KEEPALIVE_MAX_HOURS)).round() as u8;
                entry.override_hours = Some(clamped);
                entry.last_human_activity_at = now;
                entry.next_check_at = now.saturating_add(interval_for(entry.profile.as_deref()));
                entry.cooled = false;
            } else {
                entry.override_hours = None;
            }
            entry.seq = entry.seq.wrapping_add(1);
        }
        let state = state_for(&inner, terminal_id).expect("override tracks missing entries");
        drop(inner);
        let _ = self.wake.send(());
        state
    }

    pub fn list_states(&self) -> Vec<TerminalKeepaliveState> {
        let inner = self.shared.lock();
        inner
            .entries
            .keys()
            .filter_map(|terminal_id| state_for(&inner, terminal_id))
            .collect()
    }

    pub fn remove(&self, terminal_id: &str) {
        self.shared.lock().entries.remove(terminal_id);
        let _ = self.wake.send(());
    }

    /// Run one due check. Production scheduling calls this from its worker; the
    /// public entry point also gives deterministic native clock tests the same
    /// production decision path rather than a separate mock implementation.
    pub fn tick(&self, terminal_id: &str) {
        tick_terminal(&self.shared, &self.wake, terminal_id);
    }

    pub fn dispose(&self) {
        self.shared.lock().disposed = true;
        self.shared.lock().entries.clear();
        let _ = self.wake.send(());
        if let Some(worker) = self
            .worker
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }
}

impl Drop for ClaudeKeepaliveManager {
    fn drop(&mut self) {
        self.dispose();
    }
}

fn run_scheduler(shared: Arc<Shared>, receiver: mpsc::Receiver<()>, wake: Sender<()>) {
    loop {
        let now = shared.now();
        let due_entries = {
            let inner = shared.lock();
            if inner.disposed {
                return;
            }
            inner
                .entries
                .iter()
                .filter(|(_, entry)| eligible(&inner, entry))
                .map(|(id, entry)| {
                    (
                        id.clone(),
                        entry.next_check_at.min(expires_at(&inner, entry)),
                    )
                })
                .collect::<Vec<_>>()
        };
        let Some(due_at) = due_entries.iter().map(|(_, due)| *due).min() else {
            if receiver.recv().is_err() {
                return;
            }
            continue;
        };
        if now < due_at {
            match receiver.recv_timeout(Duration::from_millis((due_at - now) as u64)) {
                Ok(()) | Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return,
            }
            continue;
        }
        for (terminal_id, due) in due_entries {
            if now >= due {
                tick_terminal(&shared, &wake, &terminal_id);
            }
        }
    }
}

struct TickContext {
    seq: u64,
    profile: Option<String>,
    last_turn_at: i64,
}

fn tick_terminal(shared: &Arc<Shared>, wake: &Sender<()>, terminal_id: &str) {
    let _tick_guard = shared
        .tick_gate
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let now = shared.now();
    let context = {
        let inner = shared.lock();
        if inner.disposed {
            return;
        }
        let Some(entry) = inner.entries.get(terminal_id) else {
            return;
        };
        if !eligible(&inner, entry) || now >= expires_at(&inner, entry) {
            return;
        }
        if now < entry.next_check_at {
            return;
        }
        TickContext {
            seq: entry.seq,
            profile: entry.profile.clone(),
            last_turn_at: entry.last_turn_at,
        }
    };
    let freshness = match shared.dependencies.last_model_turn_at.as_ref() {
        Some(probe) => probe(terminal_id),
        None => Ok(ModelTurnFreshness::TurnAt(context.last_turn_at)),
    };
    let freshness = match freshness {
        Ok(ModelTurnFreshness::NoBetterSource) => Some(context.last_turn_at),
        Ok(ModelTurnFreshness::TurnAt(timestamp)) => Some(timestamp),
        Ok(ModelTurnFreshness::NoTurns) => None,
        Err(()) => {
            let mut inner = shared.lock();
            if same_sequence(&inner, terminal_id, context.seq) {
                if let Some(entry) = inner.entries.get_mut(terminal_id) {
                    entry.next_check_at =
                        now.saturating_add(interval_for(entry.profile.as_deref()));
                    entry.seq = entry.seq.wrapping_add(1);
                }
                drop(inner);
                let _ = wake.send(());
            }
            return;
        }
    };
    let fresh = freshness
        .is_some_and(|turn_at| now.saturating_sub(turn_at) <= ttl_for(context.profile.as_deref()));
    let should_try = {
        let inner = shared.lock();
        same_sequence(&inner, terminal_id, context.seq)
            && inner.entries.get(terminal_id).is_some_and(|entry| {
                eligible(&inner, entry) && fresh && entry.pending_input.is_empty()
            })
    };
    let can_inject = should_try
        && shared
            .dependencies
            .can_inject
            .as_ref()
            .is_none_or(|can_inject| can_inject(terminal_id));
    let mut sent = false;
    if can_inject {
        let still_ready = {
            let inner = shared.lock();
            same_sequence(&inner, terminal_id, context.seq)
                && inner.entries.get(terminal_id).is_some_and(|entry| {
                    eligible(&inner, entry)
                        && fresh
                        && entry.pending_input.is_empty()
                        && now < expires_at(&inner, entry)
                })
        };
        if still_ready {
            let prompt = format!("{}\r", prompt_for(context.profile.as_deref()));
            sent = shared
                .dependencies
                .inject
                .as_ref()
                .is_some_and(|inject| inject(terminal_id, &prompt));
        }
    }
    let mut inner = shared.lock();
    if same_sequence(&inner, terminal_id, context.seq) {
        if let Some(entry) = inner.entries.get_mut(terminal_id) {
            if sent {
                entry.pending_input.clear();
                entry.last_turn_at = now;
            }
            entry.cooled = !fresh;
            entry.next_check_at = now.saturating_add(interval_for(entry.profile.as_deref()));
            entry.seq = entry.seq.wrapping_add(1);
        }
        drop(inner);
        let _ = wake.send(());
    }
}

fn same_sequence(inner: &KeepaliveInner, terminal_id: &str, seq: u64) -> bool {
    !inner.disposed
        && inner
            .entries
            .get(terminal_id)
            .is_some_and(|entry| entry.seq == seq)
}

fn state_for(inner: &KeepaliveInner, terminal_id: &str) -> Option<TerminalKeepaliveState> {
    inner.entries.get(terminal_id).map(|entry| {
        let effective_hours = entry.override_hours.unwrap_or(inner.hours);
        TerminalKeepaliveState {
            terminal_id: terminal_id.to_owned(),
            profile: entry.profile.clone(),
            eligible: is_keepalive_profile(entry.profile.as_deref()) && effective_hours > 0,
            override_hours: entry.override_hours,
            effective_hours,
            cooled: entry.cooled,
        }
    })
}

fn is_keepalive_profile(profile: Option<&str>) -> bool {
    profile.is_some_and(|profile| KEEPALIVE_PROFILES.contains(&profile))
}

fn eligible(inner: &KeepaliveInner, entry: &KeepaliveEntry) -> bool {
    is_keepalive_profile(entry.profile.as_deref())
        && entry.override_hours.unwrap_or(inner.hours) > 0
}

fn is_codex(profile: Option<&str>) -> bool {
    matches!(profile, Some("codex-official" | "codex-team"))
}

fn interval_for(profile: Option<&str>) -> i64 {
    if is_codex(profile) {
        CODEX_KEEPALIVE_INTERVAL_MS
    } else {
        CLAUDE_KEEPALIVE_INTERVAL_MS
    }
}

fn ttl_for(profile: Option<&str>) -> i64 {
    if is_codex(profile) {
        CODEX_CACHE_TTL_MS
    } else {
        CLAUDE_CACHE_TTL_MS
    }
}

fn prompt_for(profile: Option<&str>) -> &'static str {
    if is_codex(profile) {
        CODEX_KEEPALIVE_PROMPT
    } else {
        CLAUDE_KEEPALIVE_PROMPT
    }
}

fn expires_at(inner: &KeepaliveInner, entry: &KeepaliveEntry) -> i64 {
    entry
        .last_human_activity_at
        .saturating_add(i64::from(entry.override_hours.unwrap_or(inner.hours)) * 60 * 60 * 1_000)
}

pub fn update_pending_input(current: &str, data: &str) -> String {
    static ESCAPES: std::sync::OnceLock<Regex> = std::sync::OnceLock::new();
    let escapes = ESCAPES.get_or_init(|| {
        Regex::new("\\x1b(?:\\[[0-?]*[ -/]*[@-~]|O.)").expect("valid terminal escape regex")
    });
    let plain = escapes.replace_all(data, "");
    let mut next = current.to_owned();
    for character in plain.chars() {
        match character {
            '\r' | '\n' | '\x03' | '\x15' => next.clear(),
            '\x08' | '\x7f' => {
                next.pop();
            }
            character if character >= ' ' => next.push(character),
            _ => {}
        }
    }
    if next.chars().count() > 4_096 {
        next = next.chars().skip(next.chars().count() - 4_096).collect();
    }
    next
}

pub fn read_last_claude_turn_at(file: impl AsRef<Path>) -> Option<i64> {
    let mut handle = File::open(file).ok()?;
    let length = handle.metadata().ok()?.len();
    let start = length.saturating_sub(TRANSCRIPT_TAIL_BYTES);
    handle.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    handle
        .take(TRANSCRIPT_TAIL_BYTES)
        .read_to_end(&mut bytes)
        .ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let mut lines: Vec<_> = text.split('\n').collect();
    if start > 0 && lines.len() > 1 {
        lines.remove(0);
    }
    for line in lines.into_iter().rev().filter(|line| !line.is_empty()) {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(row) = record.as_object() else {
            continue;
        };
        if row.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(message) = row.get("message").and_then(Value::as_object) else {
            continue;
        };
        if !message.get("usage").is_some_and(Value::is_object) {
            continue;
        }
        let timestamp = row
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|timestamp| chrono::DateTime::parse_from_rfc3339(timestamp).ok())
            .map(|timestamp| timestamp.timestamp_millis());
        if timestamp.is_some() {
            return timestamp;
        }
    }
    None
}

#[cfg(test)]
#[path = "keepalive/transcripts_and_sessions.rs"]
mod transcripts_and_sessions;
