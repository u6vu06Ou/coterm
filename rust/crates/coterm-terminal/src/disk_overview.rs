//! On-demand VoltDir folder metadata scans.
//!
//! Scans are never started in the background. One process runs at a time per
//! service; callers for the same case-insensitive root share its result, while
//! a different root is rejected until the active process finishes.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use coterm_security::{NoConsoleWindow, sanitized_child_environment};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const CACHE_TTL_MS: i64 = 60_000;
const MAX_CACHED_ROOTS: usize = 16;
const PROCESS_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_OUTPUT_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskOverviewItem {
    pub path: String,
    pub logical: f64,
    pub physical: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskOverviewTotals {
    pub files: f64,
    pub dirs: f64,
    pub logical: f64,
    pub physical: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskOverviewItems {
    pub items: Vec<DiskOverviewItem>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskOverviewCoverage {
    pub incomplete_dirs: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub errors: Option<BTreeMap<String, f64>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DiskOverviewReport {
    pub schema: String,
    pub totals: DiskOverviewTotals,
    pub top_files: DiskOverviewItems,
    pub top_dirs: DiskOverviewItems,
    pub coverage: DiskOverviewCoverage,
    pub root: String,
    #[serde(rename = "scannedAt")]
    pub scanned_at: i64,
    pub partial: bool,
}

#[derive(Debug, Deserialize)]
struct RawDiskOverviewReport {
    schema: String,
    totals: DiskOverviewTotals,
    top_files: DiskOverviewItems,
    top_dirs: DiskOverviewItems,
    coverage: DiskOverviewCoverage,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskOverviewErrorKind {
    Busy,
    ScanFailed,
    InvalidReport,
}

#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error("{message}")]
pub struct DiskOverviewError {
    pub kind: DiskOverviewErrorKind,
    message: &'static str,
}

impl DiskOverviewError {
    pub fn busy() -> Self {
        Self {
            kind: DiskOverviewErrorKind::Busy,
            message: "另一個資料夾正在盤點，請稍後再試。",
        }
    }

    pub fn scan_failed() -> Self {
        Self {
            kind: DiskOverviewErrorKind::ScanFailed,
            message: "資料夾盤點未完成；請稍後重試或縮小專案範圍。",
        }
    }

    pub fn invalid_report() -> Self {
        Self {
            kind: DiskOverviewErrorKind::InvalidReport,
            message: "盤點結果格式無法讀取。",
        }
    }
}

pub type DiskOverviewRun = dyn Fn(&str) -> Result<Value, DiskOverviewError> + Send + Sync + 'static;
pub type DiskOverviewClock = dyn Fn() -> i64 + Send + Sync + 'static;

#[derive(Clone, Default)]
pub struct DiskOverviewOptions {
    /// Injectable scanner. Production runs VoltDir with a fixed argument array.
    pub run: Option<Arc<DiskOverviewRun>>,
    /// Injectable epoch-milliseconds clock.
    pub now: Option<Arc<DiskOverviewClock>>,
    /// Electron's packaged resources directory, when available.
    pub resources_path: Option<PathBuf>,
    /// Development cwd used to find `resources/voltdir/voltdir.exe`.
    pub development_dir: Option<PathBuf>,
}

#[derive(Default)]
struct DiskOverviewState {
    cache: HashMap<String, DiskOverviewReport>,
    insertion_order: VecDeque<String>,
    running: Option<Arc<InFlightScan>>,
}

struct InFlightScan {
    key: String,
    result: Mutex<Option<Result<DiskOverviewReport, DiskOverviewError>>>,
    finished: Condvar,
}

impl InFlightScan {
    fn new(key: String) -> Self {
        Self {
            key,
            result: Mutex::new(None),
            finished: Condvar::new(),
        }
    }

    fn complete(&self, result: Result<DiskOverviewReport, DiskOverviewError>) {
        *lock_unpoisoned(&self.result) = Some(result);
        self.finished.notify_all();
    }

    fn wait(&self) -> Result<DiskOverviewReport, DiskOverviewError> {
        let mut result = lock_unpoisoned(&self.result);
        loop {
            if let Some(result) = result.clone() {
                return result;
            }
            result = self
                .finished
                .wait(result)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
    }
}

pub struct DiskOverview {
    options: DiskOverviewOptions,
    state: Mutex<DiskOverviewState>,
}

impl Default for DiskOverview {
    fn default() -> Self {
        Self::new(DiskOverviewOptions::default())
    }
}

impl DiskOverview {
    pub fn new(options: DiskOverviewOptions) -> Self {
        Self {
            options,
            state: Mutex::new(DiskOverviewState::default()),
        }
    }

    /// Get a fresh report. A same-root caller waits for the active scan; a
    /// different root fails fast rather than spawning a second process.
    pub fn get(&self, root: &str) -> Result<DiskOverviewReport, DiskOverviewError> {
        let key = root.to_lowercase();
        let (in_flight, is_owner) = {
            let mut state = lock_unpoisoned(&self.state);
            if let Some(cached) = state.cache.get(&key)
                && self.now() - cached.scanned_at < CACHE_TTL_MS
            {
                return Ok(cached.clone());
            }
            if let Some(running) = &state.running {
                if running.key == key {
                    (Arc::clone(running), false)
                } else {
                    return Err(DiskOverviewError::busy());
                }
            } else {
                let running = Arc::new(InFlightScan::new(key.clone()));
                state.running = Some(Arc::clone(&running));
                (running, true)
            }
        };

        // Only the creator runs VoltDir; all other same-root callers share both
        // success and failure through the scan's condition variable.
        if is_owner {
            let result = self.scan(root);
            {
                let mut state = lock_unpoisoned(&self.state);
                if let Ok(report) = &result {
                    if state.cache.len() >= MAX_CACHED_ROOTS {
                        while let Some(oldest) = state.insertion_order.pop_front() {
                            if state.cache.remove(&oldest).is_some() {
                                break;
                            }
                        }
                    }
                    if !state.cache.contains_key(&key) {
                        state.insertion_order.push_back(key.clone());
                    }
                    state.cache.insert(key, report.clone());
                }
                state.running = None;
            }
            in_flight.complete(result.clone());
            result
        } else {
            in_flight.wait()
        }
    }

    fn scan(&self, root: &str) -> Result<DiskOverviewReport, DiskOverviewError> {
        let raw = if let Some(run) = &self.options.run {
            run(root)?
        } else {
            run_voltdir_with_locations(
                root,
                self.options.resources_path.as_deref(),
                self.options.development_dir.as_deref(),
            )?
        };
        let raw: RawDiskOverviewReport =
            serde_json::from_value(raw).map_err(|_| DiskOverviewError::invalid_report())?;
        if raw.schema != "voltdir.overview/1"
            || raw.top_files.items.len() > 100
            || raw.top_dirs.items.len() > 100
            || raw
                .top_files
                .items
                .iter()
                .chain(&raw.top_dirs.items)
                .any(|item| item.logical < 0.0 || item.physical < 0.0)
            || raw.coverage.incomplete_dirs < 0.0
            || raw
                .coverage
                .errors
                .as_ref()
                .is_some_and(|errors| errors.values().any(|count| *count < 0.0))
        {
            return Err(DiskOverviewError::invalid_report());
        }
        let partial = raw.coverage.incomplete_dirs > 0.0
            || raw.coverage.truncated == Some(true)
            || raw
                .coverage
                .errors
                .as_ref()
                .is_some_and(|errors| errors.values().any(|count| *count > 0.0));
        Ok(DiskOverviewReport {
            schema: raw.schema,
            totals: raw.totals,
            top_files: raw.top_files,
            top_dirs: raw.top_dirs,
            coverage: raw.coverage,
            root: root.to_owned(),
            scanned_at: self.now(),
            partial,
        })
    }

    fn now(&self) -> i64 {
        self.options
            .now
            .as_ref()
            .map_or_else(system_time_ms, |now| now())
    }
}

fn system_time_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| {
            i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
        })
}

fn lock_unpoisoned<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Locate and run VoltDir without a shell. Windows console windows are hidden;
/// Unix uses the same argv and `voltdir` PATH fallback.
pub fn run_voltdir(root: &str) -> Result<Value, DiskOverviewError> {
    run_voltdir_with_locations(root, None, None)
}

pub fn run_voltdir_with_locations(
    root: &str,
    resources_path: Option<&Path>,
    development_dir: Option<&Path>,
) -> Result<Value, DiskOverviewError> {
    let bundled = resources_path
        .unwrap_or_else(|| Path::new(""))
        .join("voltdir")
        .join("voltdir.exe");
    let development_root = development_dir
        .map(Path::to_path_buf)
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_default();
    let development = development_root
        .join("resources")
        .join("voltdir")
        .join("voltdir.exe");
    let executable = if bundled.exists() {
        bundled
    } else if development.exists() {
        development
    } else {
        PathBuf::from("voltdir")
    };
    let mut command = Command::new(executable).no_console_window();
    command.args([
        "overview",
        root,
        "--engine",
        "walk",
        "--threads",
        "1",
        "--top",
        "20",
        "--timeout-sec",
        "25",
        "--quiet",
        "--exclude",
        "*/node_modules/*",
        "--exclude",
        "*/.git/*",
    ]);
    sanitize_environment(&mut command);
    let output = run_bounded(command, PROCESS_TIMEOUT, MAX_OUTPUT_BYTES)
        .map_err(|_| DiskOverviewError::scan_failed())?;
    // VoltDir exit 2 still carries a valid partial JSON report for unreadable
    // directories. Every other unsuccessful exit is rejected before parsing.
    if output.status.code() != Some(0) && output.status.code() != Some(2) {
        return Err(DiskOverviewError::scan_failed());
    }
    serde_json::from_slice(&output.stdout).map_err(|_| DiskOverviewError::invalid_report())
}

fn sanitize_environment(command: &mut Command) {
    let environment = sanitized_child_environment(
        std::env::vars_os()
            .filter_map(|(key, value)| Some((key.into_string().ok()?, value.into_string().ok()?))),
    );
    command.env_clear();
    command.envs(environment);
}

struct ProcessOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
}

/// Drain both pipes concurrently so a noisy child cannot deadlock. The hard
/// timeout kills and reaps the direct child; oversized output is a scan error.
fn run_bounded(
    mut command: Command,
    timeout: Duration,
    max_output_bytes: usize,
) -> io::Result<ProcessOutput> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn()?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("voltdir stdout pipe was not created"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("voltdir stderr pipe was not created"))?;
    let exceeded = Arc::new(AtomicBool::new(false));
    let stdout_reader = spawn_limited_reader(stdout, max_output_bytes, Arc::clone(&exceeded));
    let stderr_reader = spawn_limited_reader(stderr, max_output_bytes, Arc::clone(&exceeded));
    let deadline = Instant::now() + timeout;
    let mut failure = None;
    let status = loop {
        if exceeded.load(Ordering::Acquire) {
            failure = Some(io::Error::new(
                io::ErrorKind::InvalidData,
                "voltdir output exceeded its buffer",
            ));
            let _ = child.kill();
            break child.wait()?;
        }
        match child.try_wait()? {
            Some(status) => break status,
            None if Instant::now() >= deadline => {
                failure = Some(io::Error::new(io::ErrorKind::TimedOut, "voltdir timed out"));
                let _ = child.kill();
                break child.wait()?;
            }
            None => thread::sleep(Duration::from_millis(10)),
        }
    };
    let stdout = join_reader(stdout_reader)?;
    let _stderr = join_reader(stderr_reader)?;
    if let Some(error) = failure {
        return Err(error);
    }
    Ok(ProcessOutput { status, stdout })
}

fn spawn_limited_reader<R>(
    mut reader: R,
    max_bytes: usize,
    exceeded: Arc<AtomicBool>,
) -> thread::JoinHandle<Vec<u8>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut output = Vec::new();
        let mut buffer = [0_u8; 8192];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) | Err(_) => break,
                Ok(count) => {
                    if output.len().saturating_add(count) > max_bytes {
                        exceeded.store(true, Ordering::Release);
                    } else {
                        output.extend_from_slice(&buffer[..count]);
                    }
                }
            }
        }
        output
    })
}

fn join_reader(reader: thread::JoinHandle<Vec<u8>>) -> io::Result<Vec<u8>> {
    reader
        .join()
        .map_err(|_| io::Error::other("voltdir output reader panicked"))
}

#[cfg(test)]
mod terminal_utilities {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;

    use serde_json::json;

    use super::*;

    fn report() -> Value {
        json!({
            "schema": "voltdir.overview/1",
            "totals": { "files": 2, "dirs": 1, "logical": 123, "physical": 4096 },
            "top_files": { "items": [{ "path": "report.md", "logical": 123, "physical": 4096 }] },
            "top_dirs": { "items": [] },
            "coverage": { "incomplete_dirs": 0 }
        })
    }

    fn service(
        run: impl Fn(&str) -> Result<Value, DiskOverviewError> + Send + Sync + 'static,
        now: Arc<Mutex<i64>>,
    ) -> DiskOverview {
        DiskOverview::new(DiskOverviewOptions {
            run: Some(Arc::new(run)),
            now: Some(Arc::new(move || *lock_unpoisoned(&now))),
            ..DiskOverviewOptions::default()
        })
    }

    #[test]
    fn disk_overview_shares_inflight_work_caches_one_minute_then_refreshes() {
        let now = Arc::new(Mutex::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let calls_for_run = Arc::clone(&calls);
        let service = Arc::new(service(
            move |_| {
                let call = calls_for_run.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    started_tx.send(()).unwrap();
                    lock_unpoisoned(&release_rx).recv().unwrap();
                }
                Ok(report())
            },
            Arc::clone(&now),
        ));
        let first_service = Arc::clone(&service);
        let first = thread::spawn(move || first_service.get("D:\\Project").unwrap());
        started_rx.recv().unwrap();
        let second_service = Arc::clone(&service);
        let second = thread::spawn(move || second_service.get("d:\\project").unwrap());
        release_tx.send(()).unwrap();
        let first = first.join().unwrap();
        assert_eq!(second.join().unwrap(), first);
        assert_eq!(calls.load(Ordering::SeqCst), 1);

        *lock_unpoisoned(&now) = 59_999;
        assert_eq!(service.get("D:\\Project").unwrap(), first);
        *lock_unpoisoned(&now) = 60_001;
        assert_eq!(service.get("D:\\Project").unwrap().scanned_at, 60_001);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn disk_overview_rejects_another_root_while_scan_is_running() {
        let now = Arc::new(Mutex::new(0));
        let (started_tx, started_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));
        let service = Arc::new(service(
            move |_| {
                started_tx.send(()).unwrap();
                lock_unpoisoned(&release_rx).recv().unwrap();
                Ok(report())
            },
            now,
        ));
        let first_service = Arc::clone(&service);
        let first = thread::spawn(move || first_service.get("D:\\a"));
        started_rx.recv().unwrap();
        let error = service.get("D:\\b").unwrap_err();
        assert_eq!(error.kind, DiskOverviewErrorKind::Busy);
        assert!(error.to_string().contains("正在盤點"));
        release_tx.send(()).unwrap();
        first.join().unwrap().unwrap();
    }

    #[test]
    fn disk_overview_does_not_cache_malformed_output() {
        let now = Arc::new(Mutex::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_run = Arc::clone(&calls);
        let service = service(
            move |_| {
                if calls_for_run.fetch_add(1, Ordering::SeqCst) == 0 {
                    Ok(json!({}))
                } else {
                    Ok(report())
                }
            },
            now,
        );
        assert!(service.get("D:\\a").is_err());
        assert_eq!(service.get("D:\\a").unwrap().totals.files, 2.0);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn disk_overview_marks_all_incomplete_coverage_as_partial() {
        for coverage in [
            json!({ "incomplete_dirs": 3 }),
            json!({ "incomplete_dirs": 0, "truncated": true }),
            json!({ "incomplete_dirs": 0, "errors": { "denied": 1 } }),
        ] {
            let now = Arc::new(Mutex::new(0));
            let service = service(
                move |_| {
                    let mut report = report();
                    report["coverage"] = coverage.clone();
                    Ok(report)
                },
                now,
            );
            assert!(service.get("D:\\a").unwrap().partial);
        }
    }

    #[test]
    fn disk_overview_validates_schema_item_bounds_and_nonnegative_sizes() {
        for invalid in [
            json!({ "schema": "other" }),
            json!({
                "schema": "voltdir.overview/1",
                "top_files": { "items": [{ "path": "bad", "logical": -1, "physical": 0 }] }
            }),
        ] {
            let now = Arc::new(Mutex::new(0));
            let mut raw = report();
            if let Some(schema) = invalid.get("schema") {
                raw["schema"] = schema.clone();
            }
            if let Some(top_files) = invalid.get("top_files") {
                raw["top_files"] = top_files.clone();
            }
            let service = service(move |_| Ok(raw.clone()), now);
            assert_eq!(
                service.get("D:\\a").unwrap_err().kind,
                DiskOverviewErrorKind::InvalidReport
            );
        }

        let now = Arc::new(Mutex::new(0));
        let fractional_result = service(
            |_| {
                let mut raw = report();
                raw["top_files"]["items"][0]["logical"] = json!(1.5);
                raw["coverage"]["incomplete_dirs"] = json!(0.25);
                Ok(raw)
            },
            now,
        );
        assert!(fractional_result.get("D:\\fractions").unwrap().partial);

        let now = Arc::new(Mutex::new(0));
        let service = service(
            |_| {
                let mut raw = report();
                raw["top_files"]["items"] = (0..101)
                    .map(|index| json!({ "path": index.to_string(), "logical": 0, "physical": 0 }))
                    .collect();
                Ok(raw)
            },
            now,
        );
        assert!(service.get("D:\\a").is_err());
    }

    #[test]
    fn disk_overview_rejects_negative_coverage_counts() {
        let now = Arc::new(Mutex::new(0));
        let service = service(
            |_| {
                let mut raw = report();
                raw["coverage"] = json!({
                    "incomplete_dirs": 0, "errors": {"denied": -1}
                });
                Ok(raw)
            },
            now,
        );
        assert_eq!(
            service.get("D:\\a").unwrap_err().kind,
            DiskOverviewErrorKind::InvalidReport
        );
    }

    #[test]
    fn disk_overview_evicts_oldest_root_at_sixteen_entries() {
        let now = Arc::new(Mutex::new(0));
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_run = Arc::clone(&calls);
        let service = service(
            move |_| {
                calls_for_run.fetch_add(1, Ordering::SeqCst);
                Ok(report())
            },
            now,
        );
        for index in 0..16 {
            service.get(&format!("root-{index}")).unwrap();
        }
        service.get("root-0").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 16);
        service.get("root-16").unwrap();
        service.get("root-0").unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 18);
    }
}
