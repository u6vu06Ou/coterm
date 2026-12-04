//! Sidebar machine pulse: real host CPU/RAM samples and files changed by agents
//! since this application session started.
//!
//! File discovery follows live terminal working directories, excluding Git and
//! package-manager internals. The worker uses bounded standard-library directory
//! traversal rather than platform-specific unsafe filesystem watcher bindings;
//! this keeps the same behavior on Linux and Windows without weakening Coterm's
//! unsafe-code policy. New files contribute their full size, while pre-existing
//! files contribute only growth after their first observed modification.

use std::collections::BTreeMap;
use std::fs::{self, Metadata};
use std::path::{Component, Path, PathBuf};
#[cfg(windows)]
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, MutexGuard, TryLockError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
use coterm_security::{NoConsoleWindow, sanitized_child_environment};
use serde::{Deserialize, Serialize};
#[cfg(any(windows, test))]
use serde_json::Value;

const FLUSH_INTERVAL: Duration = Duration::from_secs(2);
const MAX_ROOTS: usize = 16;
const MAX_TRACKED_FILES: usize = 5_000;
pub const MAX_LIST_FILES: usize = 500;
const IGNORED_SEGMENTS: [&str; 2] = [".git", "node_modules"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SystemActivity {
    pub cpu_percent: Option<u8>,
    pub mem_percent: u8,
    pub mem_used_bytes: u64,
    pub mem_total_bytes: u64,
    pub agent_files: usize,
    pub agent_bytes: u64,
    pub watched_roots: usize,
    pub since: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AgentFileKind {
    Created,
    Modified,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentFileEntry {
    pub path: String,
    pub baseline_size: u64,
    pub size: u64,
    pub mtime_ms: i64,
    pub kind: AgentFileKind,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentFileActivity {
    pub files: Vec<AgentFileEntry>,
    pub total: usize,
}

pub type ActivityListRoots = dyn Fn() -> Vec<String> + Send + Sync + 'static;
pub type ActivityClock = dyn Fn() -> i64 + Send + Sync + 'static;

#[derive(Clone)]
pub struct ActivityMonitorOptions {
    pub list_roots: Arc<ActivityListRoots>,
    pub max_tracked_files: usize,
    pub poll_interval: Duration,
    pub now: Option<Arc<ActivityClock>>,
}

impl ActivityMonitorOptions {
    pub fn new(list_roots: Arc<ActivityListRoots>) -> Self {
        Self {
            list_roots,
            max_tracked_files: MAX_TRACKED_FILES,
            poll_interval: FLUSH_INTERVAL,
            now: None,
        }
    }
}

#[derive(Default)]
struct ActivityState {
    roots: Vec<PathBuf>,
    files: BTreeMap<String, AgentFileEntry>,
    cached_files: Option<Vec<AgentFileEntry>>,
    last_cpu: Option<CpuTicks>,
    cpu_percent: Option<u8>,
    mem_percent: u8,
    mem_used_bytes: u64,
    mem_total_bytes: u64,
    stopped: bool,
}

struct ActivityShared {
    options: ActivityMonitorOptions,
    started_at: i64,
    state: Mutex<ActivityState>,
    refresh_gate: Mutex<()>,
}

pub struct ActivityMonitor {
    shared: Arc<ActivityShared>,
    stop: Mutex<Option<Sender<()>>>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl ActivityMonitor {
    pub fn new(options: ActivityMonitorOptions) -> Self {
        let started_at = options
            .now
            .as_ref()
            .map_or_else(system_time_ms, |now| now());
        Self {
            shared: Arc::new(ActivityShared {
                options,
                started_at,
                state: Mutex::new(ActivityState::default()),
                refresh_gate: Mutex::new(()),
            }),
            stop: Mutex::new(None),
            worker: Mutex::new(None),
        }
    }

    pub fn start(&self) {
        if lock_unpoisoned(&self.worker).is_some() {
            return;
        }
        lock_unpoisoned(&self.shared.state).stopped = false;
        let (stop, receiver) = mpsc::channel();
        let shared = Arc::clone(&self.shared);
        let worker = thread::Builder::new()
            .name("coterm-activity-monitor".to_owned())
            .spawn(move || {
                loop {
                    refresh_shared(&shared);
                    match receiver
                        .recv_timeout(shared.options.poll_interval.max(Duration::from_millis(1)))
                    {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                }
            })
            .expect("spawn activity monitor scheduler");
        *lock_unpoisoned(&self.stop) = Some(stop);
        *lock_unpoisoned(&self.worker) = Some(worker);
    }

    pub fn stop(&self) {
        lock_unpoisoned(&self.shared.state).stopped = true;
        if let Some(stop) = lock_unpoisoned(&self.stop).take() {
            let _ = stop.send(());
        }
        if let Some(worker) = lock_unpoisoned(&self.worker).take()
            && worker.thread().id() != thread::current().id()
        {
            let _ = worker.join();
        }
    }

    pub fn get_snapshot(&self) -> SystemActivity {
        sync_roots(&self.shared);
        let state = lock_unpoisoned(&self.shared.state);
        let agent_bytes = state
            .files
            .values()
            .map(|file| match file.kind {
                AgentFileKind::Created => file.size,
                AgentFileKind::Modified => file.size.saturating_sub(file.baseline_size),
            })
            .sum();
        SystemActivity {
            cpu_percent: state.cpu_percent,
            mem_percent: state.mem_percent,
            mem_used_bytes: state.mem_used_bytes,
            mem_total_bytes: state.mem_total_bytes,
            agent_files: state.files.len(),
            agent_bytes,
            watched_roots: state.roots.len(),
            since: self.shared.started_at,
        }
    }

    pub fn list_files(&self, limit: Option<usize>) -> AgentFileActivity {
        let limit = limit.unwrap_or(MAX_LIST_FILES).clamp(1, MAX_LIST_FILES);
        let mut state = lock_unpoisoned(&self.shared.state);
        if state.cached_files.is_none() {
            let mut files = state.files.values().cloned().collect::<Vec<_>>();
            files.sort_by(|left, right| {
                right
                    .size
                    .cmp(&left.size)
                    .then_with(|| right.mtime_ms.cmp(&left.mtime_ms))
            });
            state.cached_files = Some(files);
        }
        let total = state.files.len();
        let files = state
            .cached_files
            .as_ref()
            .map(|files| files.iter().take(limit).cloned().collect())
            .unwrap_or_default();
        AgentFileActivity { files, total }
    }

    /// Run one bounded synchronous pass. Production calls this from its worker;
    /// tests use it to avoid depending on filesystem watcher delivery timing.
    pub fn refresh(&self) {
        refresh_shared(&self.shared);
    }
}

impl Drop for ActivityMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

fn refresh_shared(shared: &Arc<ActivityShared>) {
    let _refresh = match shared.refresh_gate.try_lock() {
        Ok(guard) => guard,
        Err(TryLockError::WouldBlock) => return,
        Err(TryLockError::Poisoned(poisoned)) => poisoned.into_inner(),
    };
    sync_roots(shared);
    let roots = lock_unpoisoned(&shared.state).roots.clone();
    for root in &roots {
        scan_root(root, shared);
    }
    {
        let mut state = lock_unpoisoned(&shared.state);
        let previous_len = state.files.len();
        state.files.retain(|path, _| {
            Path::new(path)
                .metadata()
                .is_ok_and(|metadata| metadata.is_file())
        });
        if state.files.len() != previous_len {
            state.cached_files = None;
        }
    }
    refresh_metrics(shared);
}

fn sync_roots(shared: &Arc<ActivityShared>) {
    let home = home_dir().map(|home| path_key(&absolute_lexical(&home)));
    let mut wanted = (shared.options.list_roots)()
        .into_iter()
        .filter(|root| !root.is_empty())
        .map(|root| absolute_lexical(Path::new(&root)))
        .filter(|root| root.parent().is_some())
        .filter(|root| {
            home.as_ref()
                .is_none_or(|home| path_key(root) != home.as_str())
        })
        .filter(|root| root.is_dir())
        .collect::<Vec<_>>();
    wanted.sort_by(|left, right| {
        left.as_os_str()
            .len()
            .cmp(&right.as_os_str().len())
            .then_with(|| left.cmp(right))
    });
    wanted.dedup_by(|left, right| path_key(left) == path_key(right));

    let mut roots = Vec::<PathBuf>::new();
    for root in wanted {
        let key = path_key(&root);
        if roots.iter().any(|outer| {
            let outer = path_key(outer);
            key.len() > outer.len()
                && key.starts_with(&outer)
                && key
                    .as_bytes()
                    .get(outer.len())
                    .is_some_and(|separator| *separator == b'/' || *separator == b'\\')
        }) {
            continue;
        }
        roots.push(root);
        if roots.len() >= MAX_ROOTS {
            break;
        }
    }
    let mut state = lock_unpoisoned(&shared.state);
    if !state.stopped {
        state.roots = roots;
    }
}

fn scan_root(root: &Path, shared: &Arc<ActivityShared>) {
    let mut directories = vec![root.to_path_buf()];
    while let Some(directory) = directories.pop() {
        let Ok(entries) = fs::read_dir(directory) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                if !IGNORED_SEGMENTS.contains(&entry.file_name().to_string_lossy().as_ref()) {
                    directories.push(entry.path());
                }
                continue;
            }
            if !file_type.is_file() {
                continue;
            }
            inspect_file(&entry.path(), shared);
        }
    }
}

fn inspect_file(path: &Path, shared: &Arc<ActivityShared>) {
    let Ok(metadata) = path.metadata() else {
        return;
    };
    if !metadata.is_file() {
        return;
    }
    let modified = metadata_mtime_ms(&metadata);
    let created = metadata.created().ok().map_or(0, system_time_to_ms);
    if modified < shared.started_at && created < shared.started_at {
        return;
    }
    let kind = if created <= 0 || created >= shared.started_at {
        AgentFileKind::Created
    } else {
        AgentFileKind::Modified
    };
    let path = path.to_string_lossy().into_owned();
    let mut state = lock_unpoisoned(&shared.state);
    if !state.files.contains_key(&path) && state.files.len() >= shared.options.max_tracked_files {
        return;
    }
    let baseline_size = state.files.get(&path).map_or_else(
        || {
            if kind == AgentFileKind::Created {
                0
            } else {
                metadata.len()
            }
        },
        |file| file.baseline_size,
    );
    state.files.insert(
        path.clone(),
        AgentFileEntry {
            path,
            baseline_size,
            size: metadata.len(),
            mtime_ms: modified,
            kind,
        },
    );
    state.cached_files = None;
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CpuTicks {
    idle: u64,
    total: u64,
}

#[derive(Clone, Copy, Debug, Default)]
struct RawSystemSample {
    ticks: Option<CpuTicks>,
    cpu_percent: Option<f64>,
    mem_used_bytes: u64,
    mem_total_bytes: u64,
}

fn refresh_metrics(shared: &Arc<ActivityShared>) {
    let sample = sample_system_metrics();
    let mut state = lock_unpoisoned(&shared.state);
    let cpu_percent = sample
        .cpu_percent
        .map(|percent| percent.round().clamp(0.0, 100.0) as u8);
    state.cpu_percent = match (sample.ticks, state.last_cpu) {
        (Some(current), Some(previous)) if current.total > previous.total => {
            let elapsed = current.total - previous.total;
            let idle = current.idle.saturating_sub(previous.idle).min(elapsed);
            Some((((elapsed - idle) as f64 / elapsed as f64) * 100.0).round() as u8)
        }
        _ => cpu_percent,
    };
    state.last_cpu = sample.ticks;
    state.mem_total_bytes = sample.mem_total_bytes;
    state.mem_used_bytes = sample.mem_used_bytes.min(sample.mem_total_bytes);
    state.mem_percent = if sample.mem_total_bytes == 0 {
        0
    } else {
        ((state.mem_used_bytes as f64 / sample.mem_total_bytes as f64) * 100.0).round() as u8
    };
}

#[cfg(target_os = "linux")]
fn sample_system_metrics() -> RawSystemSample {
    let (mem_used_bytes, mem_total_bytes) = linux_memory();
    RawSystemSample {
        ticks: std::fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|stat| parse_linux_cpu_ticks(&stat)),
        mem_used_bytes,
        mem_total_bytes,
        cpu_percent: None,
    }
}

#[cfg(target_os = "linux")]
fn linux_memory() -> (u64, u64) {
    let Ok(content) = std::fs::read_to_string("/proc/meminfo") else {
        return (0, 0);
    };
    parse_linux_memory(&content)
}

#[cfg(windows)]
fn sample_system_metrics() -> RawSystemSample {
    // The performance-counter CIM classes are locale-independent and work on
    // non-English Windows, unlike parsing localized `typeperf` output. Sampling
    // happens on the monitor worker, so a slow WMI provider never blocks IPC.
    const SCRIPT: &str = r#"$cpu = Get-CimInstance -ClassName Win32_PerfFormattedData_PerfOS_Processor -Filter "Name='_Total'" -ErrorAction Stop; $os = Get-CimInstance -ClassName Win32_OperatingSystem -ErrorAction Stop; [pscustomobject]@{ cpuPercent = [double]$cpu.PercentProcessorTime; memTotalBytes = [uint64]$os.TotalVisibleMemorySize * 1024; memUsedBytes = ([uint64]$os.TotalVisibleMemorySize - [uint64]$os.FreePhysicalMemory) * 1024 } | ConvertTo-Json -Compress"#;
    let mut command = Command::new("powershell.exe").no_console_window();
    command
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            SCRIPT,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let environment = sanitized_child_environment(
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
    );
    command.env_clear().envs(environment);
    let Ok(mut child) = command.spawn() else {
        return RawSystemSample::default();
    };
    // A wedged WMI provider must not permanently stop filesystem refreshes.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let output = loop {
        match child.try_wait() {
            Ok(Some(_)) => break child.wait_with_output(),
            Ok(None) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(25));
            }
            Ok(None) | Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return RawSystemSample::default();
            }
        }
    };
    let Ok(output) = output else {
        return RawSystemSample::default();
    };
    if !output.status.success() {
        return RawSystemSample::default();
    }
    parse_windows_metrics(&output.stdout).unwrap_or_default()
}

#[cfg(any(windows, test))]
fn parse_windows_metrics(output: &[u8]) -> Option<RawSystemSample> {
    let value: Value = serde_json::from_slice(output).ok()?;
    let total = value.get("memTotalBytes")?.as_u64()?;
    let used = value.get("memUsedBytes")?.as_u64()?.min(total);
    let cpu = value.get("cpuPercent")?.as_f64()?;
    if !cpu.is_finite() {
        return None;
    }
    Some(RawSystemSample {
        ticks: None,
        cpu_percent: Some(cpu.clamp(0.0, 100.0)),
        mem_used_bytes: used,
        mem_total_bytes: total,
    })
}

fn parse_linux_cpu_ticks(stat: &str) -> Option<CpuTicks> {
    let values = stat
        .lines()
        .find(|line| line.starts_with("cpu "))?
        .split_ascii_whitespace()
        .skip(1)
        .take(8)
        .map(str::parse::<u64>)
        .collect::<Result<Vec<_>, _>>()
        .ok()?;
    if values.len() < 8 {
        return None;
    }
    let idle = values[3].saturating_add(values[4]);
    // Guest time is already included in user/nice, so it must not be added again.
    let total = values.iter().copied().sum();
    Some(CpuTicks { idle, total })
}

fn parse_linux_memory(meminfo: &str) -> (u64, u64) {
    let value = |wanted: &str| {
        meminfo
            .lines()
            .find_map(|line| {
                let (key, rest) = line.split_once(':')?;
                if key != wanted {
                    return None;
                }
                rest.split_ascii_whitespace()
                    .next()?
                    .parse::<u64>()
                    .ok()
                    .map(|kib| kib.saturating_mul(1024))
            })
            .unwrap_or(0)
    };
    let total = value("MemTotal");
    let available = value("MemAvailable");
    (total.saturating_sub(available).min(total), total)
}

fn absolute_lexical(path: &Path) -> PathBuf {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().unwrap_or_default().join(path)
    };
    let mut result = PathBuf::new();
    for component in absolute.components() {
        match component {
            Component::Prefix(prefix) => result.push(prefix.as_os_str()),
            Component::RootDir => result.push(Path::new(std::path::MAIN_SEPARATOR_STR)),
            Component::CurDir => {}
            Component::ParentDir => {
                result.pop();
            }
            Component::Normal(segment) => result.push(segment),
        }
    }
    result
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().to_lowercase()
}

fn home_dir() -> Option<PathBuf> {
    #[cfg(windows)]
    let value = std::env::var_os("USERPROFILE").or_else(|| std::env::var_os("HOME"));
    #[cfg(not(windows))]
    let value = std::env::var_os("HOME");
    value.map(PathBuf::from)
}

pub fn is_ignored_activity_path(relative_path: &str) -> bool {
    relative_path
        .split(['/', '\\'])
        .any(|segment| IGNORED_SEGMENTS.contains(&segment))
}

fn metadata_mtime_ms(metadata: &Metadata) -> i64 {
    metadata.modified().map_or(0, system_time_to_ms)
}

fn system_time_to_ms(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |duration| {
        i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
    })
}

fn system_time_ms() -> i64 {
    system_time_to_ms(SystemTime::now())
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Instant;

    use serde_json::json;
    use tempfile::TempDir;

    use super::*;

    fn monitor(root: &Path) -> ActivityMonitor {
        let root = root.to_string_lossy().into_owned();
        ActivityMonitor::new(ActivityMonitorOptions {
            list_roots: Arc::new(move || vec![root.clone(), String::new()]),
            max_tracked_files: MAX_TRACKED_FILES,
            poll_interval: Duration::from_millis(10),
            now: None,
        })
    }

    fn list_one(monitor: &ActivityMonitor) -> AgentFileEntry {
        monitor
            .list_files(None)
            .files
            .into_iter()
            .next()
            .expect("one tracked file")
    }

    #[test]
    fn ignores_git_and_package_internals() {
        assert!(is_ignored_activity_path(".git/objects/ab/cdef"));
        assert!(is_ignored_activity_path("web\\node_modules\\x\\index.js"));
        assert!(!is_ignored_activity_path("src/app.ts"));
        assert!(!is_ignored_activity_path(".github/workflows/ci.yml"));
    }

    #[test]
    fn counts_only_files_written_after_launch_and_returns_real_memory() {
        let root = TempDir::new().expect("tempdir");
        fs::write(root.path().join("old.txt"), "already here").expect("old file");
        thread::sleep(Duration::from_millis(20));
        let monitor = monitor(root.path());
        // Match the Electron fixtures: filesystem timestamps may be coarser
        // than the wall clock used to establish the session baseline.
        thread::sleep(Duration::from_millis(150));
        monitor.refresh();
        assert_eq!(monitor.get_snapshot().agent_files, 0);
        assert_eq!(monitor.get_snapshot().watched_roots, 1);

        fs::write(root.path().join("made-by-agent.md"), vec![b'x'; 1_000]).expect("new file");
        fs::create_dir(root.path().join("node_modules")).expect("ignored dir");
        fs::write(root.path().join("node_modules/pkg.js"), vec![b'y'; 5_000])
            .expect("ignored file");
        monitor.refresh();

        let snapshot = monitor.get_snapshot();
        assert_eq!(snapshot.agent_files, 1);
        assert_eq!(snapshot.agent_bytes, 1_000);
        assert!(snapshot.mem_total_bytes > 0);
        assert!(snapshot.mem_percent <= 100);
        let listing = monitor.list_files(None);
        assert_eq!(listing.total, 1);
        assert_eq!(listing.files[0].size, 1_000);
        assert_eq!(listing.files[0].baseline_size, 0);
        assert_eq!(listing.files[0].kind, AgentFileKind::Created);
    }

    #[test]
    fn tracks_modified_file_growth_from_the_first_sight_baseline() {
        let root = TempDir::new().expect("tempdir");
        let path = root.path().join("grow.log");
        fs::write(&path, "already here").expect("old file");
        thread::sleep(Duration::from_millis(20));
        let monitor = monitor(root.path());
        // Match the Electron fixtures: filesystem timestamps may be coarser
        // than the wall clock used to establish the session baseline.
        thread::sleep(Duration::from_millis(150));
        monitor.refresh();
        fs::write(&path, format!("already here{}", "x".repeat(24))).expect("first append");
        monitor.refresh();
        let first = list_one(&monitor);
        assert_eq!(first.kind, AgentFileKind::Modified);
        assert_eq!(first.baseline_size, 36);
        assert_eq!(first.size, 36);

        fs::write(&path, format!("already here{}", "x".repeat(56))).expect("second append");
        monitor.refresh();
        let grown = list_one(&monitor);
        assert_eq!(grown.baseline_size, 36);
        assert_eq!(grown.size, 68);
        assert_eq!(monitor.get_snapshot().agent_bytes, 32);
    }

    #[test]
    fn file_list_is_size_first_capped_and_prunes_deleted_files() {
        let root = TempDir::new().expect("tempdir");
        let monitor = monitor(root.path());
        // Match the Electron fixtures: filesystem timestamps may be coarser
        // than the wall clock used to establish the session baseline.
        thread::sleep(Duration::from_millis(150));
        let first = root.path().join("one.md");
        let second = root.path().join("two.md");
        fs::write(&first, vec![b'a'; 300]).expect("large file");
        thread::sleep(Duration::from_millis(5));
        fs::write(&second, b"bbbbb").expect("small file");
        monitor.refresh();
        let listing = monitor.list_files(Some(1));
        assert_eq!(listing.total, 2);
        assert_eq!(listing.files.len(), 1);
        assert_eq!(Path::new(&listing.files[0].path), first);
        assert_eq!(monitor.list_files(Some(500)).files.len(), 2);
        fs::remove_file(first).expect("delete tracked file");
        monitor.refresh();
        assert_eq!(monitor.list_files(None).total, 1);
    }

    #[test]
    fn cap_keeps_existing_files_updating_without_eviction() {
        let root = TempDir::new().expect("tempdir");
        let root_text = root.path().to_string_lossy().into_owned();
        let monitor = ActivityMonitor::new(ActivityMonitorOptions {
            list_roots: Arc::new(move || vec![root_text.clone()]),
            max_tracked_files: 2,
            poll_interval: FLUSH_INTERVAL,
            now: None,
        });
        thread::sleep(Duration::from_millis(150));
        fs::write(root.path().join("a.txt"), "x").expect("a");
        fs::write(root.path().join("b.txt"), "yy").expect("b");
        monitor.refresh();
        fs::write(root.path().join("a.txt"), "xxxx").expect("grow a");
        fs::write(root.path().join("c.txt"), "zzz").expect("c");
        monitor.refresh();
        let listing = monitor.list_files(None);
        assert_eq!(listing.total, 2);
        assert!(listing.files.iter().any(|file| file.size == 4));
        assert!(
            !listing
                .files
                .iter()
                .any(|file| file.path.ends_with("c.txt"))
        );
    }

    #[test]
    fn never_watches_a_drive_root() {
        let roots = Arc::new(|| vec!["/".to_owned(), "C:\\".to_owned()]);
        let monitor = ActivityMonitor::new(ActivityMonitorOptions::new(roots));
        monitor.refresh();
        assert_eq!(monitor.get_snapshot().watched_roots, 0);
    }

    #[test]
    fn worker_refreshes_without_ipc_polling_the_filesystem() {
        let root = TempDir::new().expect("tempdir");
        let monitor = monitor(root.path());
        // Match the Electron fixtures: filesystem timestamps may be coarser
        // than the wall clock used to establish the session baseline.
        thread::sleep(Duration::from_millis(150));
        monitor.start();
        thread::sleep(Duration::from_millis(20));
        fs::write(root.path().join("worker.md"), "written").expect("new file");
        let deadline = Instant::now() + Duration::from_secs(5);
        while monitor.get_snapshot().agent_files == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        monitor.stop();
        assert_eq!(monitor.get_snapshot().agent_files, 1);
    }

    #[test]
    fn parses_platform_counter_payloads() {
        let memory = parse_linux_memory("MemTotal: 1000 kB\nMemAvailable: 250 kB\n");
        assert_eq!(memory, (750 * 1024, 1_000 * 1024));
        let cpu = "cpu  100 0 100 700 50 25 25 0 0 0\ncpu0 1 2 3 4 5 6 7 8 9 10";
        let ticks = parse_linux_cpu_ticks(cpu).expect("cpu ticks");
        assert_eq!(ticks.idle, 750);
        assert_eq!(ticks.total, 1_000);
        let windows = parse_windows_metrics(
            &serde_json::to_vec(&json!({
                "cpuPercent": 42.5,
                "memTotalBytes": 16_000,
                "memUsedBytes": 6_000
            }))
            .expect("counter fixture"),
        )
        .expect("Windows counter payload");
        assert_eq!(windows.cpu_percent, Some(42.5));
        assert_eq!(windows.mem_used_bytes, 6_000);
        assert_eq!(windows.mem_total_bytes, 16_000);
    }
}
