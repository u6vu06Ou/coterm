//! Follow the Claude session owned by a live terminal process tree.
//!
//! A terminal's native session id is fixed at launch, but `/resume` can move
//! Claude to an older conversation. Claude's `<pid>.json` session files are the
//! ground truth: descendants of the terminal shell prove ownership, while a
//! conservative cwd/time fallback covers unavailable or incomplete process
//! listings.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use chrono::DateTime;
use coterm_security::{NoConsoleWindow, sanitized_child_environment};
use serde::{Deserialize, Serialize};

use crate::session_files::{munge_claude_cwd, same_cwd};

const PROCESS_CACHE_MS: u64 = 5_000;
const FALLBACK_START_SLACK_MS: i64 = 60_000;
const MAX_PROCESS_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessEntry {
    pub pid: i64,
    pub ppid: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ClaudeSessionFile {
    pid: i64,
    session_id: String,
    cwd: String,
    /// Epoch milliseconds when the Claude process started, not when a resumed
    /// conversation was born.
    started_at: i64,
    updated_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveSessionPane {
    pub terminal_id: String,
    /// The PTY shell pid. Zero or a negative value disables following.
    pub shell_pid: i64,
    pub cwd: String,
    /// RFC 3339/ISO timestamp at which the pane was spawned.
    pub started_at: String,
    pub native_session_id: Option<String>,
    /// Session ids claimed by other panes must never be rebound here.
    pub reserved_session_ids: Vec<String>,
}

pub type ProcessListProvider = dyn Fn() -> io::Result<Vec<ProcessEntry>> + Send + Sync + 'static;
pub type LiveSessionClock = dyn Fn() -> i64 + Send + Sync + 'static;

#[derive(Clone, Default)]
pub struct ClaudeLiveSessionTrackerOptions {
    /// Override `~/.claude/sessions`, primarily for isolated fixtures.
    pub sessions_dir: Option<PathBuf>,
    /// Override `~/.claude/projects`, primarily for isolated fixtures.
    pub claude_projects_root: Option<PathBuf>,
    /// Injectable process table. Production uses `ps` or PowerShell CIM.
    pub list_processes: Option<Arc<ProcessListProvider>>,
    /// Injectable epoch-milliseconds clock for deterministic cache tests.
    pub now: Option<Arc<LiveSessionClock>>,
    /// One successful process listing is shared for this TTL.
    pub process_cache_ms: Option<u64>,
}

/// All pids at or below `root_pid`, including the root itself. The visited set
/// is also the guard against cycles in a corrupt process table.
pub fn collect_descendants(root_pid: i64, entries: &[ProcessEntry]) -> HashSet<i64> {
    let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
    for entry in entries {
        children.entry(entry.ppid).or_default().push(entry.pid);
    }

    let mut out = HashSet::new();
    let mut stack = vec![root_pid];
    while let Some(pid) = stack.pop() {
        if !out.insert(pid) {
            continue;
        }
        if let Some(descendants) = children.get(&pid) {
            stack.extend(descendants.iter().copied());
        }
    }
    out
}

/// List the real system process table with the same platform commands as the
/// TypeScript implementation. Failed spawns, non-zero exits, timeouts, oversized
/// output, and malformed Windows JSON are errors so callers can use cwd fallback
/// rather than treating a failed listing as an empty tree.
#[cfg(not(windows))]
pub fn list_system_processes() -> io::Result<Vec<ProcessEntry>> {
    let mut command = Command::new("ps").no_console_window();
    command.args(["-eo", "pid=,ppid="]);
    sanitize_command_environment(&mut command);
    let output = run_bounded(command, Duration::from_secs(10))?;
    if !output.status.success() {
        return Err(process_command_failed("ps", &output));
    }
    parse_ps_processes(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(windows)]
pub fn list_system_processes() -> io::Result<Vec<ProcessEntry>> {
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let powershell = system_root
        .join("System32")
        .join("WindowsPowerShell")
        .join("v1.0")
        .join("powershell.exe");
    let mut command = Command::new(powershell).no_console_window();
    command.args([
        "-NoProfile",
        "-NonInteractive",
        "-Command",
        "Get-CimInstance Win32_Process | Select-Object ProcessId,ParentProcessId | ConvertTo-Json -Compress",
    ]);
    sanitize_command_environment(&mut command);
    let output = run_bounded(command, Duration::from_secs(15))?;
    if !output.status.success() {
        return Err(process_command_failed("powershell.exe", &output));
    }
    parse_windows_processes(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(any(not(windows), test))]
fn parse_ps_processes(stdout: &str) -> io::Result<Vec<ProcessEntry>> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() != 2 {
            continue;
        }
        if let (Ok(pid), Ok(ppid)) = (fields[0].parse::<i64>(), fields[1].parse::<i64>())
            && pid > 0
            && ppid >= 0
        {
            out.push(ProcessEntry { pid, ppid });
        }
    }
    Ok(out)
}

#[cfg(any(windows, test))]
fn parse_windows_processes(stdout: &str) -> io::Result<Vec<ProcessEntry>> {
    let text = stdout.trim();
    let parsed: serde_json::Value = if text.is_empty() {
        serde_json::Value::Array(Vec::new())
    } else {
        serde_json::from_str(text).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid Get-CimInstance JSON: {error}"),
            )
        })?
    };
    let rows = match parsed {
        serde_json::Value::Array(rows) => rows,
        row => vec![row],
    };
    let mut out = Vec::new();
    for row in rows {
        let Some(record) = row.as_object() else {
            continue;
        };
        let Some(pid) = json_integer(record.get("ProcessId")) else {
            continue;
        };
        let Some(ppid) = json_integer(record.get("ParentProcessId")) else {
            continue;
        };
        if pid > 0 && ppid >= 0 {
            out.push(ProcessEntry { pid, ppid });
        }
    }
    Ok(out)
}

#[cfg(any(windows, test))]
fn json_integer(value: Option<&serde_json::Value>) -> Option<i64> {
    value.and_then(serde_json::Value::as_i64)
}

pub struct ClaudeLiveSessionTracker {
    sessions_dir: PathBuf,
    projects_root: PathBuf,
    list_processes: Arc<ProcessListProvider>,
    now: Arc<LiveSessionClock>,
    process_cache_ms: u64,
    process_cache: Option<ProcessCache>,
    /// Claude pid -> all of its ancestor pids. An ancestry never changes, so
    /// the system-wide listing only runs when a new session pid appears.
    ancestry: HashMap<i64, HashSet<i64>>,
}

struct ProcessCache {
    at: i64,
    entries: Vec<ProcessEntry>,
}

impl Default for ClaudeLiveSessionTracker {
    fn default() -> Self {
        Self::new(ClaudeLiveSessionTrackerOptions::default())
    }
}

impl ClaudeLiveSessionTracker {
    pub fn new(options: ClaudeLiveSessionTrackerOptions) -> Self {
        let claude_root = default_home_dir().join(".claude");
        let sessions_dir = options
            .sessions_dir
            .unwrap_or_else(|| claude_root.join("sessions"));
        let projects_root = options
            .claude_projects_root
            .unwrap_or_else(|| claude_root.join("projects"));
        let list_processes = options
            .list_processes
            .unwrap_or_else(|| Arc::new(list_system_processes));
        let now = options
            .now
            .unwrap_or_else(|| Arc::new(|| chrono::Utc::now().timestamp_millis()));
        Self {
            sessions_dir,
            projects_root,
            list_processes,
            now,
            process_cache_ms: options.process_cache_ms.unwrap_or(PROCESS_CACHE_MS),
            process_cache: None,
            ancestry: HashMap::new(),
        }
    }

    /// Return a different live session id only when its transcript exists and
    /// it is not reserved by another pane. `None` means keep the current binding.
    pub fn follow(&mut self, pane: &LiveSessionPane) -> Option<String> {
        if pane.cwd.is_empty() || pane.shell_pid <= 0 {
            return None;
        }
        let reserved: HashSet<String> = pane
            .reserved_session_ids
            .iter()
            .map(|id| id.to_lowercase())
            .collect();
        let candidate = self
            .find_in_process_tree(pane)
            .or_else(|| self.find_by_cwd_fallback(pane, &reserved))?;
        if pane.native_session_id.as_deref() == Some(candidate.session_id.as_str()) {
            return None;
        }
        if reserved.contains(&candidate.session_id.to_lowercase()) {
            return None;
        }
        // `/clear` flips the pid file just before creating the new transcript.
        let transcript_cwd = if candidate.cwd.is_empty() {
            pane.cwd.as_str()
        } else {
            candidate.cwd.as_str()
        };
        if !self.transcript_exists(transcript_cwd, &candidate.session_id) {
            return None;
        }
        Some(candidate.session_id)
    }

    fn find_in_process_tree(&mut self, pane: &LiveSessionPane) -> Option<ClaudeSessionFile> {
        let pids = self.session_pids();
        if pids.iter().any(|pid| !self.ancestry.contains_key(pid)) {
            let entries = self.processes()?;
            let parent_of: HashMap<i64, i64> = entries
                .into_iter()
                .map(|entry| (entry.pid, entry.ppid))
                .collect();
            for pid in pids.iter().copied() {
                if self.ancestry.contains_key(&pid) {
                    continue;
                }
                let mut chain = HashSet::from([pid]);
                let mut at = parent_of.get(&pid).copied();
                while let Some(parent) = at {
                    if parent <= 0 || chain.contains(&parent) {
                        break;
                    }
                    chain.insert(parent);
                    at = parent_of.get(&parent).copied();
                }
                self.ancestry.insert(pid, chain);
            }
        }

        let mut found = Vec::new();
        for pid in pids {
            if !self
                .ancestry
                .get(&pid)
                .is_some_and(|chain| chain.contains(&pane.shell_pid))
            {
                continue;
            }
            if let Some(session) = self.read_session_pid(pid) {
                found.push(session);
            }
        }
        match found.len() {
            0 => None,
            1 => found.pop(),
            _ => {
                // Nested/parallel Claude processes: matching cwd wins, then the
                // most recently active process. Rust's sort is stable, as JS's is.
                found.sort_by(|a, b| {
                    let a_cwd = i64::from(!a.cwd.is_empty() && same_cwd(&a.cwd, &pane.cwd));
                    let b_cwd = i64::from(!b.cwd.is_empty() && same_cwd(&b.cwd, &pane.cwd));
                    b_cwd
                        .cmp(&a_cwd)
                        .then_with(|| activity_timestamp(b).cmp(&activity_timestamp(a)))
                });
                found.into_iter().next()
            }
        }
    }

    fn find_by_cwd_fallback(
        &self,
        pane: &LiveSessionPane,
        reserved: &HashSet<String>,
    ) -> Option<ClaudeSessionFile> {
        let pane_started_ms = DateTime::parse_from_rfc3339(&pane.started_at)
            .ok()?
            .timestamp_millis();
        let sessions = self.read_all_sessions();
        let mut by_id: BTreeMap<String, ClaudeSessionFile> = BTreeMap::new();
        for session in sessions {
            if session.cwd.is_empty() || !same_cwd(&session.cwd, &pane.cwd) {
                continue;
            }
            if session.started_at < pane_started_ms - FALLBACK_START_SLACK_MS {
                continue;
            }
            if reserved.contains(&session.session_id.to_lowercase()) {
                continue;
            }
            by_id.entry(session.session_id.clone()).or_insert(session);
        }
        if by_id.len() != 1 {
            return None;
        }
        by_id.into_values().next()
    }

    fn processes(&mut self) -> Option<Vec<ProcessEntry>> {
        let at = (self.now)();
        if let Some(cache) = &self.process_cache {
            let elapsed = i128::from(at) - i128::from(cache.at);
            if elapsed < i128::from(self.process_cache_ms) {
                return Some(cache.entries.clone());
            }
        }
        // Listing failures are deliberately not cached: the next new session
        // pid may retry, while callers immediately get cwd fallback.
        let entries = (self.list_processes)().ok()?;
        self.process_cache = Some(ProcessCache {
            at,
            entries: entries.clone(),
        });
        Some(entries)
    }

    fn session_pids(&self) -> Vec<i64> {
        let Ok(names) = fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut pids = Vec::new();
        for entry in names.flatten() {
            if let Some(pid) = parse_pid_filename(&entry.file_name().to_string_lossy()) {
                pids.push(pid);
            }
        }
        pids
    }

    fn read_session_pid(&self, pid: i64) -> Option<ClaudeSessionFile> {
        let text = fs::read_to_string(self.sessions_dir.join(format!("{pid}.json"))).ok()?;
        let session = parse_session_file(&text)?;
        // Filename and payload must agree; otherwise this is not the live
        // session record implied by the directory entry.
        (session.pid == pid).then_some(session)
    }

    fn read_all_sessions(&self) -> Vec<ClaudeSessionFile> {
        let Ok(names) = fs::read_dir(&self.sessions_dir) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in names.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(pid) = parse_pid_filename(&name) else {
                continue; // Also skips <pid>.<hash>.key sidecars.
            };
            if name != format!("{pid}.json") {
                continue;
            }
            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            if let Some(session) = parse_session_file(&text)
                && session.pid == pid
            {
                out.push(session);
            }
        }
        out
    }

    fn transcript_exists(&self, cwd: &str, session_id: &str) -> bool {
        if cwd.is_empty() {
            return false;
        }
        let file = self
            .projects_root
            .join(munge_claude_cwd(&normalize_cwd(cwd)))
            .join(format!("{session_id}.jsonl"));
        fs::metadata(file).is_ok()
    }
}

fn activity_timestamp(session: &ClaudeSessionFile) -> i64 {
    if session.updated_at != 0 {
        session.updated_at
    } else {
        session.started_at
    }
}

/// Unify separators and remove trailing backslashes. This intentionally keeps
/// the drive letter so Claude munges `D:\repo` to `-D--repo`, exactly as TS did.
fn normalize_cwd(value: &str) -> String {
    value.replace('/', "\\").trim_end_matches('\\').to_owned()
}

fn parse_session_file(text: &str) -> Option<ClaudeSessionFile> {
    let record: serde_json::Value = serde_json::from_str(text).ok()?;
    let value = record.as_object()?;
    let session_id = value.get("sessionId")?.as_str()?;
    if session_id.is_empty() {
        return None;
    }
    let pid = value.get("pid")?.as_i64()?;
    if pid <= 0 {
        return None;
    }
    Some(ClaudeSessionFile {
        pid,
        session_id: session_id.to_owned(),
        cwd: value
            .get("cwd")
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
            .to_owned(),
        started_at: value
            .get("startedAt")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or_default(),
        updated_at: value
            .get("updatedAt")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or_default(),
    })
}

fn parse_pid_filename(name: &str) -> Option<i64> {
    let digits = name.strip_suffix(".json")?;
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    digits.parse().ok()
}

fn default_home_dir() -> PathBuf {
    if let Some(home) = std::env::var_os("HOME") {
        return PathBuf::from(home);
    }
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return PathBuf::from(home);
    }
    if let (Some(drive), Some(path)) = (std::env::var_os("HOMEDRIVE"), std::env::var_os("HOMEPATH"))
    {
        let mut home = PathBuf::from(drive);
        home.push(path);
        return home;
    }
    PathBuf::new()
}

fn sanitize_command_environment(command: &mut Command) {
    let environment = sanitized_child_environment(
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
    );
    command.env_clear();
    command.envs(environment);
}

fn process_command_failed(program: &str, output: &Output) -> io::Error {
    let detail = String::from_utf8_lossy(&output.stderr);
    io::Error::other(format!(
        "{program} exited with {}{}",
        output.status,
        if detail.trim().is_empty() {
            String::new()
        } else {
            format!(": {}", detail.trim())
        }
    ))
}

/// `Command::output` has no timeout, so drain both pipes on threads while the
/// parent enforces the original timeout and 4 MiB per-stream bounds.
fn run_bounded(mut command: Command, timeout: Duration) -> io::Result<Output> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("process stdout pipe was not created"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("process stderr pipe was not created"))?;
    let exceeded = Arc::new(AtomicBool::new(false));
    let stdout_reader = spawn_limited_reader(stdout, Arc::clone(&exceeded));
    let stderr_reader = spawn_limited_reader(stderr, Arc::clone(&exceeded));

    let deadline = Instant::now() + timeout;
    let mut failure = None;
    let status = loop {
        if exceeded.load(Ordering::Relaxed) {
            failure = Some(io::Error::new(
                io::ErrorKind::InvalidData,
                "process output exceeded 4 MiB",
            ));
            let _ = child.kill();
            break child.wait()?;
        }
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                failure = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "process listing timed out",
                ));
                let _ = child.kill();
                break child.wait()?;
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };

    let stdout = join_limited_reader(stdout_reader)?;
    let stderr = join_limited_reader(stderr_reader)?;
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

fn spawn_limited_reader<R>(mut reader: R, exceeded: Arc<AtomicBool>) -> thread::JoinHandle<Vec<u8>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut out = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(count) => {
                    if out.len().saturating_add(count) > MAX_PROCESS_OUTPUT_BYTES {
                        exceeded.store(true, Ordering::Relaxed);
                    } else {
                        out.extend_from_slice(&buffer[..count]);
                    }
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        out
    })
}

fn join_limited_reader(reader: thread::JoinHandle<Vec<u8>>) -> io::Result<Vec<u8>> {
    reader
        .join()
        .map_err(|_| io::Error::other("process output reader panicked"))
}

#[cfg(test)]
#[path = "live_session/transcripts_and_sessions.rs"]
mod transcripts_and_sessions;
