//! Local-first Claude/Codex paid-account usage snapshots.
//!
//! No cookies are read. Claude's OAuth token is used only for the official
//! usage endpoint, with a ten-second timeout and a five-minute refresh gate;
//! neither token nor response body is logged or written back to disk.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use chrono::DateTime;
use coterm_contracts::dto::{UsageSlot, UsageSnapshot, UsageSource, UsageUnavailableReason};
use serde_json::Value;

use crate::context_meter::{SessionFileStamp, metadata_modified_ms, now_ms, read_jsonl_tail};

const POLL_INTERVAL: Duration = Duration::from_secs(10);
const CLAUDE_FILE_FRESH_MS: i64 = 15 * 60_000;
const CLAUDE_REFRESH_MIN_INTERVAL_MS: i64 = 5 * 60_000;
const CLAUDE_USAGE_ENDPOINT: &str = "https://api.anthropic.com/api/oauth/usage";
const OAUTH_BETA_HEADER: &str = "oauth-2025-04-20";
const TOKEN_EXPIRY_SKEW_MS: i64 = 30_000;
const CODEX_ROLLOUT_SCAN_LIMIT: usize = 40;
const CODEX_TAIL_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug)]
pub struct UsageHttpResponse {
    pub status: u16,
    pub body: Option<Value>,
}

impl UsageHttpResponse {
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub trait UsageHttpClient: Send + Sync + 'static {
    fn get_usage(&self, endpoint: &str, bearer_token: &str) -> Result<UsageHttpResponse, String>;
}

/// Production HTTP adapter. Errors are metadata only and cannot expose the
/// bearer header. A client is shared across polls for connection reuse.
pub struct ReqwestUsageHttpClient {
    client: reqwest::blocking::Client,
}

impl Default for ReqwestUsageHttpClient {
    fn default() -> Self {
        let client = reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_else(|_| reqwest::blocking::Client::new());
        Self { client }
    }
}

impl UsageHttpClient for ReqwestUsageHttpClient {
    fn get_usage(&self, endpoint: &str, bearer_token: &str) -> Result<UsageHttpResponse, String> {
        let response = self
            .client
            .get(endpoint)
            .bearer_auth(bearer_token)
            .header("anthropic-beta", OAUTH_BETA_HEADER)
            .header("content-type", "application/json")
            .send()
            .map_err(|error| error.to_string())?;
        let status = response.status().as_u16();
        let body = response.json::<Value>().ok();
        Ok(UsageHttpResponse { status, body })
    }
}

pub type UsageChanged = dyn Fn(&UsageSnapshot) + Send + Sync + 'static;
pub type UsageClock = dyn Fn() -> i64 + Send + Sync + 'static;

#[derive(Clone)]
pub struct UsageMonitorOptions {
    pub on_change: Arc<UsageChanged>,
    pub claude_cache_path: PathBuf,
    pub codex_sessions_root: PathBuf,
    pub claude_credentials_path: PathBuf,
    pub codex_auth_path: PathBuf,
    pub claude_usage_endpoint: String,
    pub http: Arc<dyn UsageHttpClient>,
    pub now: Arc<UsageClock>,
    pub interval: Duration,
}

/// Default Claude/Codex locations below the user's home directory
/// (`%USERPROFILE%` on Windows, `$HOME` elsewhere), matching the Electron
/// monitor exactly. Environment overrides such as `CODEX_HOME` or
/// `CLAUDE_CONFIG_DIR` were never honoured there, so they are not honoured
/// here either.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UsagePaths {
    pub claude_cache: PathBuf,
    pub claude_credentials: PathBuf,
    pub codex_sessions: PathBuf,
    pub codex_auth: PathBuf,
}

pub fn default_usage_paths(home: &Path) -> UsagePaths {
    UsagePaths {
        claude_cache: home.join(".claude/usage-cache.json"),
        claude_credentials: home.join(".claude/.credentials.json"),
        codex_sessions: home.join(".codex/sessions"),
        codex_auth: home.join(".codex/auth.json"),
    }
}

impl UsageMonitorOptions {
    pub fn new(on_change: Arc<UsageChanged>) -> Self {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .unwrap_or_default();
        let paths = default_usage_paths(&home);
        Self {
            on_change,
            claude_cache_path: paths.claude_cache,
            codex_sessions_root: paths.codex_sessions,
            claude_credentials_path: paths.claude_credentials,
            codex_auth_path: paths.codex_auth,
            claude_usage_endpoint: CLAUDE_USAGE_ENDPOINT.to_owned(),
            http: Arc::new(ReqwestUsageHttpClient::default()),
            now: Arc::new(now_ms),
            interval: POLL_INTERVAL,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClaudeUsageResult {
    pub five_hour: Option<UsageSlot>,
    pub seven_day: Option<UsageSlot>,
}

#[derive(Clone)]
struct RefreshedUsage {
    result: ClaudeUsageResult,
    fetched_at: i64,
}

#[derive(Clone, Debug, Default)]
struct ClaudeUsageRead {
    result: Option<ClaudeUsageResult>,
    unavailable_reason: Option<UsageUnavailableReason>,
}

struct UsageShared {
    snapshot: Mutex<UsageSnapshot>,
    polling: AtomicBool,
    last_refresh_attempt_at: AtomicI64,
    refreshed: Mutex<Option<RefreshedUsage>>,
    last_claude_unavailable: Mutex<Option<UsageUnavailableReason>>,
}

impl Default for UsageShared {
    fn default() -> Self {
        Self {
            snapshot: Mutex::new(UsageSnapshot::default()),
            polling: AtomicBool::new(false),
            last_refresh_attempt_at: AtomicI64::new(0),
            refreshed: Mutex::new(None),
            last_claude_unavailable: Mutex::new(None),
        }
    }
}

struct MonitorWorker {
    control: Arc<(Mutex<bool>, Condvar)>,
    join: Option<JoinHandle<()>>,
}

pub struct UsageMonitor {
    options: Arc<UsageMonitorOptions>,
    shared: Arc<UsageShared>,
    worker: Option<MonitorWorker>,
}

impl UsageMonitor {
    pub fn new(options: UsageMonitorOptions) -> Self {
        Self {
            options: Arc::new(options),
            shared: Arc::new(UsageShared::default()),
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
        let shared = Arc::clone(&self.shared);
        let interval = self.options.interval;
        let join = thread::spawn(move || {
            loop {
                tick_shared(&options, &shared);
                let (stop, wake) = &*worker_control;
                let stopped = stop.lock().expect("usage monitor stop mutex poisoned");
                let (stopped, _) = wake
                    .wait_timeout(stopped, interval)
                    .expect("usage monitor stop condvar poisoned");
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
        *stop.lock().expect("usage monitor stop mutex poisoned") = true;
        wake.notify_all();
        if let Some(join) = worker.join.take() {
            let _ = join.join();
        }
    }

    pub fn get_snapshot(&self) -> UsageSnapshot {
        self.shared
            .snapshot
            .lock()
            .expect("usage snapshot mutex poisoned")
            .clone()
    }

    pub fn tick(&self) {
        tick_shared(&self.options, &self.shared);
    }
}

impl Drop for UsageMonitor {
    fn drop(&mut self) {
        self.stop();
    }
}

struct PollingGuard<'a>(&'a AtomicBool);

impl Drop for PollingGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn tick_shared(options: &UsageMonitorOptions, shared: &UsageShared) {
    if shared
        .polling
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return;
    }
    let _polling = PollingGuard(&shared.polling);
    let claude = read_claude_slots(options, shared);
    let codex_logged_in = has_codex_credentials(&options.codex_auth_path);
    let codex = codex_logged_in
        .then(|| read_codex_usage(&options.codex_sessions_root))
        .flatten();
    let codex_unavailable_reason = if !codex_logged_in {
        Some(UsageUnavailableReason::NotLoggedIn)
    } else if codex.is_none() {
        Some(UsageUnavailableReason::NoUsageData)
    } else {
        None
    };
    let next = UsageSnapshot {
        claude5h: claude
            .result
            .as_ref()
            .and_then(|result| result.five_hour.clone()),
        claude7d: claude
            .result
            .as_ref()
            .and_then(|result| result.seven_day.clone()),
        codex7d: codex,
        fetched_at: now_ms(),
        claude_unavailable_reason: claude.unavailable_reason,
        codex_unavailable_reason,
    };
    let mut snapshot = shared
        .snapshot
        .lock()
        .expect("usage snapshot mutex poisoned");
    let changed = !same_snapshot(&snapshot, &next);
    *snapshot = next.clone();
    drop(snapshot);
    if changed {
        (options.on_change)(&next);
    }
}

fn same_snapshot(left: &UsageSnapshot, right: &UsageSnapshot) -> bool {
    left.claude5h == right.claude5h
        && left.claude7d == right.claude7d
        && left.codex7d == right.codex7d
        && left.claude_unavailable_reason == right.claude_unavailable_reason
        && left.codex_unavailable_reason == right.codex_unavailable_reason
}

fn read_claude_slots(options: &UsageMonitorOptions, shared: &UsageShared) -> ClaudeUsageRead {
    let now = (options.now)();
    let Some(token) = read_claude_access_token(&options.claude_credentials_path, now) else {
        return remember_claude_failure(shared, None, UsageUnavailableReason::NotLoggedIn);
    };
    if let Some(refreshed) = shared
        .refreshed
        .lock()
        .expect("usage refresh mutex poisoned")
        .clone()
        && now.saturating_sub(refreshed.fetched_at) < CLAUDE_REFRESH_MIN_INTERVAL_MS
    {
        return claude_available(shared, Some(refreshed.result));
    }
    let file_result = read_claude_usage(&options.claude_cache_path);
    let file_updated_at = file_result.as_ref().and_then(newest_slot_mtime);
    if file_result.is_some()
        && file_updated_at.is_some_and(|updated| now.saturating_sub(updated) < CLAUDE_FILE_FRESH_MS)
    {
        return claude_available(shared, file_result);
    }
    let last_attempt = shared.last_refresh_attempt_at.load(Ordering::Acquire);
    if now.saturating_sub(last_attempt) < CLAUDE_REFRESH_MIN_INTERVAL_MS {
        let unavailable_reason = shared
            .last_claude_unavailable
            .lock()
            .expect("usage failure mutex poisoned")
            .unwrap_or(UsageUnavailableReason::NoUsageData);
        return ClaudeUsageRead {
            result: (unavailable_reason != UsageUnavailableReason::NotLoggedIn)
                .then_some(file_result)
                .flatten(),
            unavailable_reason: Some(unavailable_reason),
        };
    }
    shared.last_refresh_attempt_at.store(now, Ordering::Release);
    match options
        .http
        .get_usage(&options.claude_usage_endpoint, &token)
    {
        Ok(response) if matches!(response.status, 401 | 403) => {
            remember_claude_failure(shared, None, UsageUnavailableReason::NotLoggedIn)
        }
        Ok(response) if response.is_success() => {
            let fetched = response
                .body
                .and_then(|body| parse_claude_usage_endpoint(&body, now));
            if let Some(fetched) = fetched {
                *shared
                    .refreshed
                    .lock()
                    .expect("usage refresh mutex poisoned") = Some(RefreshedUsage {
                    result: fetched.clone(),
                    fetched_at: now,
                });
                claude_available(shared, Some(fetched))
            } else {
                remember_claude_failure(shared, file_result, UsageUnavailableReason::NoUsageData)
            }
        }
        Ok(_) => remember_claude_failure(shared, file_result, UsageUnavailableReason::Unavailable),
        Err(_) => remember_claude_failure(
            shared,
            file_result,
            UsageUnavailableReason::NetworkUnavailable,
        ),
    }
}

fn claude_available(shared: &UsageShared, result: Option<ClaudeUsageResult>) -> ClaudeUsageRead {
    *shared
        .last_claude_unavailable
        .lock()
        .expect("usage failure mutex poisoned") = None;
    ClaudeUsageRead {
        result,
        unavailable_reason: None,
    }
}

fn remember_claude_failure(
    shared: &UsageShared,
    result: Option<ClaudeUsageResult>,
    reason: UsageUnavailableReason,
) -> ClaudeUsageRead {
    *shared
        .last_claude_unavailable
        .lock()
        .expect("usage failure mutex poisoned") = Some(reason);
    ClaudeUsageRead {
        result,
        unavailable_reason: Some(reason),
    }
}

fn newest_slot_mtime(result: &ClaudeUsageResult) -> Option<i64> {
    [
        result.five_hour.as_ref().and_then(|slot| slot.updated_at),
        result.seven_day.as_ref().and_then(|slot| slot.updated_at),
    ]
    .into_iter()
    .flatten()
    .max()
}

pub fn read_claude_usage(cache_path: impl AsRef<Path>) -> Option<ClaudeUsageResult> {
    let cache_path = cache_path.as_ref();
    let raw = fs::read_to_string(cache_path).ok()?;
    let mtime_ms = metadata_modified_ms(&fs::metadata(cache_path).ok()?);
    let parsed = serde_json::from_str::<Value>(&raw).ok()?;
    let limits = parsed.get("rate_limits")?.as_object()?;
    Some(ClaudeUsageResult {
        five_hour: claude_slot(limits.get("five_hour"), UsageSource::Claude, mtime_ms),
        seven_day: claude_slot(limits.get("seven_day"), UsageSource::Claude, mtime_ms),
    })
}

pub fn read_claude_access_token(credentials_path: impl AsRef<Path>, now_ms: i64) -> Option<String> {
    let raw = fs::read_to_string(credentials_path).ok()?;
    let parsed = serde_json::from_str::<Value>(&raw).ok()?;
    let oauth = parsed.get("claudeAiOauth")?.as_object()?;
    let token = oauth.get("accessToken")?.as_str()?.to_owned();
    if token.is_empty() {
        return None;
    }
    if oauth
        .get("expiresAt")
        .and_then(Value::as_f64)
        .is_some_and(|expires| {
            expires.is_finite() && expires <= (now_ms.saturating_add(TOKEN_EXPIRY_SKEW_MS)) as f64
        })
    {
        return None;
    }
    Some(token)
}

pub fn parse_claude_usage_endpoint(body: &Value, now_ms: i64) -> Option<ClaudeUsageResult> {
    let table = body.as_object()?;
    let result = ClaudeUsageResult {
        five_hour: endpoint_slot(table.get("five_hour"), now_ms),
        seven_day: endpoint_slot(table.get("seven_day"), now_ms),
    };
    (result.five_hour.is_some() || result.seven_day.is_some()).then_some(result)
}

fn endpoint_slot(entry: Option<&Value>, now_ms: i64) -> Option<UsageSlot> {
    let entry = entry?.as_object()?;
    let percent = clamp_percent(entry.get("utilization"))?;
    let reset_at = entry
        .get("resets_at")
        .and_then(Value::as_str)
        .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
        .map(|date| date.timestamp());
    Some(UsageSlot {
        percent: Some(percent),
        reset_at,
        updated_at: Some(now_ms),
        source: UsageSource::Claude,
    })
}

fn claude_slot(entry: Option<&Value>, source: UsageSource, mtime_ms: i64) -> Option<UsageSlot> {
    let entry = entry?.as_object()?;
    Some(UsageSlot {
        percent: Some(clamp_percent(entry.get("used_percentage"))?),
        reset_at: finite_i64(entry.get("resets_at")),
        updated_at: Some(mtime_ms),
        source,
    })
}

/// Whether the official Codex CLI has a usable local login. Both ChatGPT OAuth
/// and an officially stored API key are valid; values are inspected only for
/// presence and are never returned, logged, or copied into the snapshot.
pub fn has_codex_credentials(auth_path: impl AsRef<Path>) -> bool {
    let Ok(raw) = fs::read_to_string(auth_path) else {
        return false;
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return false;
    };
    let Some(root) = parsed.as_object() else {
        return false;
    };
    if root
        .get("OPENAI_API_KEY")
        .and_then(Value::as_str)
        .is_some_and(|value| !value.trim().is_empty())
    {
        return true;
    }
    root.get("tokens")
        .and_then(Value::as_object)
        .is_some_and(|tokens| {
            ["access_token", "refresh_token"].into_iter().any(|key| {
                tokens
                    .get(key)
                    .and_then(Value::as_str)
                    .is_some_and(|value| !value.trim().is_empty())
            })
        })
}

pub fn read_codex_usage(sessions_root: impl AsRef<Path>) -> Option<UsageSlot> {
    for rollout in find_recent_rollouts(sessions_root, CODEX_ROLLOUT_SCAN_LIMIT) {
        if let Some(slot) = read_codex_rollout_tail(&rollout.file, Some(rollout.mtime_ms)) {
            return Some(slot);
        }
    }
    None
}

pub fn find_recent_rollouts(
    sessions_root: impl AsRef<Path>,
    limit: usize,
) -> Vec<SessionFileStamp> {
    let mut years = list_dirs(sessions_root.as_ref());
    years.sort_by_key(|entry| std::cmp::Reverse(entry.1));
    let mut out = Vec::new();
    for (year, _) in years {
        let mut months = list_dirs(&year);
        months.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        for (month, _) in months {
            let mut days = list_dirs(&month);
            days.sort_by_key(|entry| std::cmp::Reverse(entry.1));
            for (day, _) in days {
                let mut files = list_rollouts(&day);
                files.sort_by_key(|entry| std::cmp::Reverse(entry.mtime_ms));
                for file in files {
                    out.push(file);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

fn list_dirs(parent: &Path) -> Vec<(PathBuf, i64)> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.is_dir() {
            out.push((entry.path(), metadata_modified_ms(&metadata)));
        }
    }
    out
}

fn list_rollouts(parent: &Path) -> Vec<SessionFileStamp> {
    let Ok(entries) = fs::read_dir(parent) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.starts_with("rollout-") || !name.ends_with(".jsonl") {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if !metadata.is_file() {
            continue;
        }
        out.push(SessionFileStamp {
            file: entry.path(),
            mtime_ms: metadata_modified_ms(&metadata),
        });
    }
    out
}

pub fn read_codex_rollout_tail(file: impl AsRef<Path>, mtime_ms: Option<i64>) -> Option<UsageSlot> {
    let file = file.as_ref();
    let file_mtime = mtime_ms.or_else(|| {
        fs::metadata(file)
            .ok()
            .map(|info| metadata_modified_ms(&info))
    });
    for record in read_jsonl_tail(file, CODEX_TAIL_BYTES).into_iter().rev() {
        if let Some(slot) = parse_codex_token_count(&record, file_mtime) {
            return Some(slot);
        }
    }
    None
}

pub fn parse_codex_token_count(record: &Value, updated_at: Option<i64>) -> Option<UsageSlot> {
    let payload = record.as_object()?.get("payload")?.as_object()?;
    if payload.get("type").and_then(Value::as_str) != Some("token_count") {
        return None;
    }
    let limits = payload.get("rate_limits")?.as_object()?;
    for key in ["primary", "secondary"] {
        let Some(window) = limits.get(key).and_then(Value::as_object) else {
            continue;
        };
        if window.get("window_minutes").and_then(Value::as_i64) != Some(10_080) {
            continue;
        }
        let Some(percent) = clamp_percent(window.get("used_percent")) else {
            continue;
        };
        return Some(UsageSlot {
            percent: Some(percent),
            reset_at: finite_i64(window.get("resets_at")),
            updated_at,
            source: UsageSource::Codex,
        });
    }
    None
}

fn clamp_percent(value: Option<&Value>) -> Option<f64> {
    let number = match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(value) => value.parse::<f64>().ok(),
        _ => None,
    }?;
    number.is_finite().then(|| number.clamp(0.0, 100.0))
}

fn finite_i64(value: Option<&Value>) -> Option<i64> {
    let number = value?.as_f64()?;
    (number.is_finite() && number >= i64::MIN as f64 && number <= i64::MAX as f64)
        .then_some(number as i64)
}

#[cfg(test)]
mod terminal_utilities {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::UNIX_EPOCH;

    use tempfile::TempDir;

    use super::*;

    #[derive(Default)]
    struct FakeHttp {
        calls: AtomicUsize,
        response: Mutex<Option<Result<UsageHttpResponse, String>>>,
    }

    impl FakeHttp {
        fn with_response(response: UsageHttpResponse) -> Self {
            Self {
                calls: AtomicUsize::new(0),
                response: Mutex::new(Some(Ok(response))),
            }
        }
    }

    impl UsageHttpClient for FakeHttp {
        fn get_usage(
            &self,
            _endpoint: &str,
            bearer_token: &str,
        ) -> Result<UsageHttpResponse, String> {
            assert_eq!(bearer_token, "test-token");
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.response
                .lock()
                .expect("fake HTTP response mutex poisoned")
                .clone()
                .unwrap_or_else(|| Err("no response".to_owned()))
        }
    }

    fn write_json(path: &Path, value: Value) {
        fs::write(path, serde_json::to_vec(&value).expect("serialize fixture"))
            .expect("write fixture");
    }

    fn set_mtime(path: &Path, epoch_ms: i64) {
        let modified = UNIX_EPOCH + Duration::from_millis(epoch_ms.max(0) as u64);
        fs::File::options()
            .write(true)
            .open(path)
            .expect("open for mtime")
            .set_times(fs::FileTimes::new().set_modified(modified))
            .expect("set mtime");
    }

    fn test_monitor(dir: &Path, now: i64, http: Arc<FakeHttp>) -> UsageMonitor {
        let mut options = UsageMonitorOptions::new(Arc::new(|_| {}));
        options.claude_cache_path = dir.join("usage-cache.json");
        options.claude_credentials_path = dir.join(".credentials.json");
        options.codex_sessions_root = dir.join("no-codex");
        options.codex_auth_path = dir.join("auth.json");
        options.http = http;
        options.now = Arc::new(move || now);
        UsageMonitor::new(options)
    }

    fn write_claude_login(dir: &Path, now: i64) {
        write_json(
            &dir.join(".credentials.json"),
            serde_json::json!({"claudeAiOauth": {
                "accessToken": "test-token", "expiresAt": now + 3_600_000
            }}),
        );
    }

    fn write_codex_login(dir: &Path) {
        write_json(
            &dir.join("auth.json"),
            serde_json::json!({"tokens": {
                "access_token": "codex-access", "refresh_token": "codex-refresh"
            }}),
        );
    }

    #[test]
    fn claude_file_slots_parse_and_clamp() {
        let dir = TempDir::new().expect("tempdir");
        let file = dir.path().join("usage-cache.json");
        write_json(
            &file,
            serde_json::json!({
                "rate_limits": {
                    "five_hour": {"used_percentage": 250, "resets_at": 1},
                    "seven_day": {"used_percentage": -5, "resets_at": 2}
                }
            }),
        );
        let usage = read_claude_usage(&file).expect("usage");
        assert_eq!(usage.five_hour.expect("five hour").percent, Some(100.0));
        assert_eq!(usage.seven_day.expect("seven day").reset_at, Some(2));
        assert!(read_claude_usage(dir.path().join("missing")).is_none());
        write_json(&file, serde_json::json!({"fetchedAt": 1}));
        assert!(read_claude_usage(file).is_none());
    }

    #[test]
    fn codex_token_count_accepts_weekly_primary_or_secondary() {
        let primary = serde_json::json!({"payload": {"type": "token_count", "rate_limits": {
            "primary": {"used_percent": 12, "window_minutes": 10080, "resets_at": 100}
        }}});
        assert_eq!(
            parse_codex_token_count(&primary, Some(42))
                .expect("weekly")
                .percent,
            Some(12.0)
        );
        let secondary = serde_json::json!({"payload": {"type": "token_count", "rate_limits": {
            "primary": {"used_percent": 5, "window_minutes": 300},
            "secondary": {"used_percent": 150, "window_minutes": 10080, "resets_at": 200}
        }}});
        let slot = parse_codex_token_count(&secondary, Some(42)).expect("secondary");
        assert_eq!(slot.percent, Some(100.0));
        assert_eq!(slot.reset_at, Some(200));
        assert!(parse_codex_token_count(&serde_json::json!(null), None).is_none());
    }

    #[test]
    fn codex_login_accepts_official_oauth_or_api_key_and_rejects_invalid_files() {
        let dir = TempDir::new().expect("tempdir");
        let auth = dir.path().join("auth.json");
        assert!(!has_codex_credentials(&auth));
        write_json(&auth, serde_json::json!({"tokens": {"access_token": "  "}}));
        assert!(!has_codex_credentials(&auth));
        write_json(
            &auth,
            serde_json::json!({"tokens": {"refresh_token": "test-refresh"}}),
        );
        assert!(has_codex_credentials(&auth));
        write_json(&auth, serde_json::json!({"OPENAI_API_KEY": "test-key"}));
        assert!(has_codex_credentials(&auth));
        fs::write(&auth, "not json").expect("malformed auth fixture");
        assert!(!has_codex_credentials(&auth));
    }

    #[test]
    fn codex_tail_and_recent_rollouts_skip_unusable_newer_files() {
        let dir = TempDir::new().expect("tempdir");
        let day = dir.path().join("2026/10/18");
        fs::create_dir_all(&day).expect("day");
        let older = day.join("rollout-a.jsonl");
        write_json(
            &older,
            serde_json::json!({"payload": {"type": "token_count", "rate_limits": {
                "primary": {"used_percent": 6, "window_minutes": 10080, "resets_at": 1}
            }}}),
        );
        fs::write(
            &older,
            format!(
                "{}\n{}\n",
                fs::read_to_string(&older).expect("old"),
                serde_json::json!({"payload": {"type": "response_item"}})
            ),
        )
        .expect("expand older");
        write_json(
            &day.join("rollout-b.jsonl"),
            serde_json::json!({"type": "session_meta"}),
        );
        let usage = read_codex_usage(dir.path()).expect("older usable rollout");
        assert_eq!(usage.percent, Some(6.0));
        assert_eq!(usage.source, UsageSource::Codex);
    }

    #[test]
    fn claude_endpoint_degrades_each_slot_and_respects_expiry_skew() {
        let now = 1_790_000_000_000;
        let result = parse_claude_usage_endpoint(
            &serde_json::json!({
                "seven_day": {"utilization": 60, "resets_at": "2026-09-30T00:00:00Z"}
            }),
            now,
        )
        .expect("seven day");
        assert!(result.five_hour.is_none());
        assert_eq!(result.seven_day.expect("slot").updated_at, Some(now));
        assert!(
            parse_claude_usage_endpoint(&serde_json::json!({"error": "unauthorized"}), now)
                .is_none()
        );
        let dir = TempDir::new().expect("tempdir");
        let file = dir.path().join("credentials.json");
        write_json(
            &file,
            serde_json::json!({"claudeAiOauth": {"accessToken": "test-token", "expiresAt": now + 60_000}}),
        );
        assert_eq!(
            read_claude_access_token(&file, now).as_deref(),
            Some("test-token")
        );
        write_json(
            &file,
            serde_json::json!({"claudeAiOauth": {"accessToken": "test-token", "expiresAt": now + 10_000}}),
        );
        assert!(read_claude_access_token(&file, now).is_none());
    }

    #[test]
    fn stale_claude_cache_refreshes_once_and_keeps_network_in_memory() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_json(
            &dir.path().join("usage-cache.json"),
            serde_json::json!({"rate_limits": {
                "five_hour": {"used_percentage": 90, "resets_at": 1},
                "seven_day": {"used_percentage": 90, "resets_at": 1}
            }}),
        );
        set_mtime(&dir.path().join("usage-cache.json"), now - 10_800_000);
        write_json(
            &dir.path().join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {"accessToken": "test-token", "expiresAt": now + 3_600_000}
            }),
        );
        let http = Arc::new(FakeHttp::with_response(UsageHttpResponse {
            status: 200,
            body: Some(serde_json::json!({
                "five_hour": {"utilization": 3, "resets_at": "2026-09-22T20:10:00Z"},
                "seven_day": {"utilization": 41, "resets_at": "2026-09-29T20:10:00Z"}
            })),
        }));
        let monitor = test_monitor(dir.path(), now, Arc::clone(&http));
        monitor.tick();
        monitor.tick();
        assert_eq!(http.calls.load(Ordering::SeqCst), 1);
        let snapshot = monitor.get_snapshot();
        assert_eq!(snapshot.claude5h.expect("fresh slot").percent, Some(3.0));
        assert!(dir.path().join("usage-cache.json").is_file());
    }

    #[test]
    fn rejected_refresh_marks_not_logged_in_and_expired_token_never_calls_http() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_json(
            &dir.path().join("usage-cache.json"),
            serde_json::json!({"rate_limits": {
                "five_hour": {"used_percentage": 55, "resets_at": 1},
                "seven_day": {"used_percentage": 70, "resets_at": 1}
            }}),
        );
        set_mtime(&dir.path().join("usage-cache.json"), now - 10_800_000);
        write_json(
            &dir.path().join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {"accessToken": "test-token", "expiresAt": now + 3_600_000}
            }),
        );
        let http = Arc::new(FakeHttp::with_response(UsageHttpResponse {
            status: 401,
            body: None,
        }));
        let monitor = test_monitor(dir.path(), now, Arc::clone(&http));
        monitor.tick();
        assert_eq!(http.calls.load(Ordering::SeqCst), 1);
        let rejected = monitor.get_snapshot();
        assert!(rejected.claude5h.is_none());
        assert_eq!(
            rejected.claude_unavailable_reason,
            Some(UsageUnavailableReason::NotLoggedIn)
        );

        write_json(
            &dir.path().join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {"accessToken": "test-token", "expiresAt": now - 1_000}
            }),
        );
        let other_dir = TempDir::new().expect("other tempdir");
        fs::copy(
            dir.path().join(".credentials.json"),
            other_dir.path().join(".credentials.json"),
        )
        .expect("credentials fixture");
        let second_http = Arc::new(FakeHttp::default());
        let second = test_monitor(other_dir.path(), now, Arc::clone(&second_http));
        second.tick();
        assert_eq!(second_http.calls.load(Ordering::SeqCst), 0);
        assert_eq!(
            second.get_snapshot().claude_unavailable_reason,
            Some(UsageUnavailableReason::NotLoggedIn)
        );
    }

    #[test]
    fn missing_credentials_show_typed_not_logged_in_without_http() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_json(
            &dir.path().join("usage-cache.json"),
            serde_json::json!({"rate_limits": {
                "five_hour": {"used_percentage": 77, "resets_at": 100}
            }}),
        );
        let http = Arc::new(FakeHttp::default());
        let monitor = test_monitor(dir.path(), now, Arc::clone(&http));
        monitor.tick();
        let snapshot = monitor.get_snapshot();
        assert!(snapshot.claude5h.is_none());
        assert!(snapshot.codex7d.is_none());
        assert_eq!(
            snapshot.claude_unavailable_reason,
            Some(UsageUnavailableReason::NotLoggedIn)
        );
        assert_eq!(
            snapshot.codex_unavailable_reason,
            Some(UsageUnavailableReason::NotLoggedIn)
        );
        assert_eq!(http.calls.load(Ordering::SeqCst), 0);
        let wire = serde_json::to_value(snapshot).expect("snapshot wire JSON");
        assert_eq!(wire["claudeUnavailableReason"], "not-logged-in");
        assert_eq!(wire["codexUnavailableReason"], "not-logged-in");
    }

    #[test]
    fn logged_in_without_readings_distinguishes_no_usage_data() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_claude_login(dir.path(), now);
        write_codex_login(dir.path());
        let http = Arc::new(FakeHttp::with_response(UsageHttpResponse {
            status: 200,
            body: Some(serde_json::json!({"unexpected": true})),
        }));
        let monitor = test_monitor(dir.path(), now, http);
        monitor.tick();
        let snapshot = monitor.get_snapshot();
        assert_eq!(
            snapshot.claude_unavailable_reason,
            Some(UsageUnavailableReason::NoUsageData)
        );
        assert_eq!(
            snapshot.codex_unavailable_reason,
            Some(UsageUnavailableReason::NoUsageData)
        );
    }

    #[test]
    fn provider_rejection_is_not_misreported_as_signed_out() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_claude_login(dir.path(), now);
        write_codex_login(dir.path());
        let http = Arc::new(FakeHttp::with_response(UsageHttpResponse {
            status: 503,
            body: None,
        }));
        let monitor = test_monitor(dir.path(), now, http);
        monitor.tick();
        assert_eq!(
            monitor.get_snapshot().claude_unavailable_reason,
            Some(UsageUnavailableReason::Unavailable)
        );
    }

    #[test]
    fn network_failure_is_throttled_and_does_not_emit_an_error_flood() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_claude_login(dir.path(), now);
        write_codex_login(dir.path());
        let http = Arc::new(FakeHttp::default());
        let emissions = Arc::new(AtomicUsize::new(0));
        let emission_counter = Arc::clone(&emissions);
        let mut options = UsageMonitorOptions::new(Arc::new(move |_| {
            emission_counter.fetch_add(1, Ordering::SeqCst);
        }));
        options.claude_cache_path = dir.path().join("usage-cache.json");
        options.claude_credentials_path = dir.path().join(".credentials.json");
        options.codex_sessions_root = dir.path().join("no-codex");
        options.codex_auth_path = dir.path().join("auth.json");
        let http_client: Arc<dyn UsageHttpClient> = http.clone();
        options.http = http_client;
        options.now = Arc::new(move || now);
        let monitor = UsageMonitor::new(options);
        monitor.tick();
        monitor.tick();
        assert_eq!(http.calls.load(Ordering::SeqCst), 1);
        assert_eq!(emissions.load(Ordering::SeqCst), 1);
        assert_eq!(
            monitor.get_snapshot().claude_unavailable_reason,
            Some(UsageUnavailableReason::NetworkUnavailable)
        );
    }

    #[test]
    fn official_logins_and_local_usage_files_produce_real_values() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_claude_login(dir.path(), now);
        write_codex_login(dir.path());
        write_json(
            &dir.path().join("usage-cache.json"),
            serde_json::json!({"rate_limits": {
                "five_hour": {"used_percentage": 17, "resets_at": 100},
                "seven_day": {"used_percentage": 28, "resets_at": 200}
            }}),
        );
        let day = dir.path().join("no-codex/2026/10/18");
        fs::create_dir_all(&day).expect("Codex date directory");
        write_json(
            &day.join("rollout-usage.jsonl"),
            serde_json::json!({"payload": {"type": "token_count", "rate_limits": {
                "primary": {"used_percent": 36, "window_minutes": 10080, "resets_at": 300}
            }}}),
        );
        let monitor = test_monitor(dir.path(), now, Arc::new(FakeHttp::default()));
        monitor.tick();
        let snapshot = monitor.get_snapshot();
        assert_eq!(snapshot.claude5h.expect("Claude 5h").percent, Some(17.0));
        assert_eq!(snapshot.claude7d.expect("Claude 7d").percent, Some(28.0));
        assert_eq!(snapshot.codex7d.expect("Codex 7d").percent, Some(36.0));
        assert_eq!(snapshot.claude_unavailable_reason, None);
        assert_eq!(snapshot.codex_unavailable_reason, None);
    }

    #[test]
    fn worker_can_start_twice_and_stops_cleanly() {
        let dir = TempDir::new().expect("tempdir");
        let http = Arc::new(FakeHttp::default());
        let mut monitor = test_monitor(dir.path(), 1_790_000_000_000, http);
        monitor.options_interval_for_test(Duration::from_millis(5));
        monitor.start();
        monitor.start();
        monitor.stop();
        monitor.stop();
    }

    #[test]
    fn default_paths_follow_the_home_on_windows_and_unix() {
        let windows = default_usage_paths(Path::new(r"C:\Users\Example"));
        assert_eq!(
            windows.claude_cache,
            Path::new(r"C:\Users\Example").join(".claude/usage-cache.json")
        );
        assert_eq!(
            windows.claude_credentials,
            Path::new(r"C:\Users\Example").join(".claude/.credentials.json")
        );
        assert_eq!(
            windows.codex_sessions,
            Path::new(r"C:\Users\Example").join(".codex/sessions")
        );
        assert_eq!(
            windows.codex_auth,
            Path::new(r"C:\Users\Example").join(".codex/auth.json")
        );
        let unix = default_usage_paths(Path::new("/home/example"));
        assert_eq!(
            unix.claude_cache,
            PathBuf::from("/home/example/.claude/usage-cache.json")
        );
        assert_eq!(
            unix.codex_sessions,
            PathBuf::from("/home/example/.codex/sessions")
        );
    }

    /// One-shot loopback HTTP server: captures the request head and replies
    /// with a fixed JSON body. Keeps the OAuth test entirely off the network.
    fn serve_once(
        status_line: &'static str,
        body: &'static str,
    ) -> (String, thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("loopback address");
        let body = body.to_owned();
        let join = thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let mut request = Vec::new();
            let mut chunk = [0_u8; 1_024];
            loop {
                let read = std::io::Read::read(&mut stream, &mut chunk).expect("read request");
                request.extend_from_slice(&chunk[..read]);
                if read == 0 || request.windows(4).any(|window| window == b"\r\n\r\n") {
                    break;
                }
            }
            let response = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            std::io::Write::write_all(&mut stream, response.as_bytes()).expect("write response");
            String::from_utf8_lossy(&request).into_owned()
        });
        (format!("http://{address}"), join)
    }

    #[test]
    fn stale_cache_refreshes_over_loopback_http_with_bearer_header_only() {
        let dir = TempDir::new().expect("tempdir");
        let now = 1_790_000_000_000;
        write_json(
            &dir.path().join("usage-cache.json"),
            serde_json::json!({"rate_limits": {
                "five_hour": {"used_percentage": 91, "resets_at": 1}
            }}),
        );
        set_mtime(&dir.path().join("usage-cache.json"), now - 10_800_000);
        write_json(
            &dir.path().join(".credentials.json"),
            serde_json::json!({
                "claudeAiOauth": {"accessToken": "test-token", "expiresAt": now + 3_600_000}
            }),
        );
        let (base, server) = serve_once(
            "200 OK",
            r#"{"five_hour":{"utilization":17.5,"resets_at":"2026-09-22T20:10:00Z"},"seven_day":{"utilization":43,"resets_at":"2026-09-29T20:10:00Z"}}"#,
        );
        let mut monitor = test_monitor(dir.path(), now, Arc::new(FakeHttp::default()));
        Arc::get_mut(&mut monitor.options)
            .expect("unshared options")
            .claude_usage_endpoint = format!("{base}/api/oauth/usage");
        Arc::get_mut(&mut monitor.options)
            .expect("unshared options")
            .http = Arc::new(ReqwestUsageHttpClient::default());
        monitor.tick();
        let request = server.join().expect("server thread");
        let head = request.to_lowercase();
        assert!(
            head.starts_with("get /api/oauth/usage http/1.1"),
            "unexpected request line: {head}"
        );
        assert!(
            head.contains("authorization: bearer test-token"),
            "bearer header missing: {head}"
        );
        assert!(
            head.contains("anthropic-beta: oauth-2025-04-20"),
            "beta header missing: {head}"
        );
        assert_eq!(request.matches("test-token").count(), 1);
        let slot = monitor
            .get_snapshot()
            .claude5h
            .expect("fresh five-hour slot");
        assert_eq!(slot.percent, Some(17.5));
        assert_eq!(slot.updated_at, Some(now));
        assert_eq!(
            monitor.get_snapshot().claude7d.expect("seven day").percent,
            Some(43.0)
        );
    }

    #[test]
    fn http_errors_never_carry_the_bearer_token() {
        // Bind then drop the listener so the connection is refused locally.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind loopback");
        let address = listener.local_addr().expect("loopback address");
        drop(listener);
        let client = ReqwestUsageHttpClient::default();
        let error = client
            .get_usage(&format!("http://{address}/api/oauth/usage"), "test-token")
            .expect_err("refused connection");
        assert!(!error.contains("test-token"), "leaked token: {error}");
        let (base, server) = serve_once("401 Unauthorized", r#"{"error":"unauthorized"}"#);
        let response = client
            .get_usage(&format!("{base}/api/oauth/usage"), "test-token")
            .expect("http response");
        server.join().expect("server thread");
        assert_eq!(response.status, 401);
        assert!(!response.is_success());
        assert!(!format!("{response:?}").contains("test-token"));
    }

    impl UsageMonitor {
        fn options_interval_for_test(&mut self, interval: Duration) {
            Arc::get_mut(&mut self.options)
                .expect("unshared options")
                .interval = interval;
        }
    }
}
