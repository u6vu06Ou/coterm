//! Coterm's metadata-only JSON-lines logger and diagnostics helpers.
//!
//! File writes are synchronous so `flush` has the same no-op contract as the
//! Electron logger. Log failures degrade the sink without taking down the app.

use std::{
    collections::VecDeque,
    fmt::Display,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock, RwLock},
    time::SystemTime,
};

use chrono::{DateTime, SecondsFormat, Utc};
use coterm_security::{
    NoConsoleWindow, redact_egress, redact_egress_value, sanitized_child_environment,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tracing::{Event, Metadata, Subscriber, field::Visit};
use tracing_subscriber::{Layer, registry::LookupSpan};

const RING_BUFFER_SIZE: usize = 200;
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const MAX_ROTATED_FILES: usize = 7;
const SCHEMA_VERSION: u8 = 1;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    const fn rank(self) -> u8 {
        match self {
            Self::Debug => 10,
            Self::Info => 20,
            Self::Warn => 30,
            Self::Error => 40,
        }
    }

    fn from_tracing(level: &tracing::Level) -> Self {
        match *level {
            tracing::Level::TRACE | tracing::Level::DEBUG => Self::Debug,
            tracing::Level::INFO => Self::Info,
            tracing::Level::WARN => Self::Warn,
            tracing::Level::ERROR => Self::Error,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogCategory {
    App,
    Ipc,
    Web,
    Live,
    Pty,
    State,
    Provider,
    Storage,
    Run,
    Council,
    Security,
    Voice,
    Audit,
}

impl LogCategory {
    const fn default_level(self) -> LogLevel {
        match self {
            Self::App
            | Self::Run
            | Self::Security
            | Self::Voice
            | Self::Live
            | Self::State
            | Self::Audit => LogLevel::Info,
            Self::Ipc | Self::Storage | Self::Web | Self::Provider | Self::Council => {
                LogLevel::Warn
            }
            Self::Pty => LogLevel::Error,
        }
    }

    pub fn from_tracing_target(target: &str) -> Self {
        let component = target
            .strip_prefix("coterm::")
            .and_then(|target| target.split("::").next())
            .unwrap_or(target);
        match component {
            "ipc" => Self::Ipc,
            "web" => Self::Web,
            "live" => Self::Live,
            "pty" | "terminal" => Self::Pty,
            "state" => Self::State,
            "provider" | "providers" => Self::Provider,
            "storage" => Self::Storage,
            "run" => Self::Run,
            "council" => Self::Council,
            "security" => Self::Security,
            "voice" => Self::Voice,
            "audit" => Self::Audit,
            _ => Self::App,
        }
    }
}

/// Most verbose level any record can reach the sinks with. Reported as the
/// layer's `max_level_hint`, so tracing's global max level and the `log`
/// bridge's `log::max_level()` are capped too: `log::trace!` calls in
/// dependencies (alacritty_terminal emits one per parsed escape sequence) are
/// rejected at the macro, before any formatting.
const MAX_SINK_LEVEL: tracing::level_filters::LevelFilter =
    tracing::level_filters::LevelFilter::DEBUG;

/// Per-target level policy, applied in `Layer::enabled` (before fields are
/// formatted) and again in `on_event` with the real target of bridged `log`
/// records. Coterm's own crates may log DEBUG; every third-party crate, and
/// any `log`-bridged record (whose metadata target is just `log`), is capped
/// at INFO. portable_pty stays capped at INFO: its DEBUG/TRACE records print
/// the inherited environment.
fn target_level_allows(target: &str, level: &tracing::Level) -> bool {
    let ours = target.starts_with("coterm");
    if ours {
        level <= &tracing::Level::DEBUG
    } else {
        level <= &tracing::Level::INFO
    }
}

/// Release builds write only WARN and above to stderr: the structured
/// JSON-lines file owns diagnostics, and a per-event console write must never
/// sit on the terminal output hot path. Debug builds keep every accepted
/// record on stderr for local development.
fn console_allows(level: &tracing::Level, debug_build: bool) -> bool {
    debug_build || level <= &tracing::Level::WARN
}

fn redact_context(context: Option<Map<String, Value>>) -> Option<Map<String, Value>> {
    context.map(|context| {
        let Value::Object(context) = redact_egress_value(&Value::Object(context)) else {
            unreachable!("redacting a JSON object preserves its shape")
        };
        context
    })
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RingEntry {
    pub ts: String,
    pub level: LogLevel,
    pub category: LogCategory,
    #[serde(rename = "msgCode")]
    pub msg_code: String,
    pub msg: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context: Option<Map<String, Value>>,
}

#[derive(Clone, Default)]
pub struct LogEntryFilter {
    pub level: Option<LogLevel>,
    pub category: Option<LogCategory>,
    pub since: Option<String>,
    pub q: Option<String>,
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LoggerHealth {
    pub degraded: bool,
    pub consecutive_write_failures: u32,
    pub ring_buffer_count: usize,
    pub file_write_disabled: bool,
    pub log_path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ProcessMemorySnapshot {
    pub rss: u64,
    #[serde(rename = "heapUsed")]
    pub heap_used: u64,
    #[serde(rename = "heapTotal")]
    pub heap_total: u64,
    pub external: u64,
}

/// Common sink interface used by both the global facade and isolated tests.
pub trait LogSink: Send + Sync {
    fn write(
        &self,
        level: LogLevel,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    );

    fn debug(
        &self,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    ) {
        self.write(LogLevel::Debug, category, msg_code, msg, context);
    }

    fn info(
        &self,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    ) {
        self.write(LogLevel::Info, category, msg_code, msg, context);
    }

    fn warn(
        &self,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    ) {
        self.write(LogLevel::Warn, category, msg_code, msg, context);
    }

    fn error(
        &self,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    ) {
        self.write(LogLevel::Error, category, msg_code, msg, context);
    }

    fn audit(
        &self,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    ) {
        self.write(LogLevel::Info, category, msg_code, msg, context);
    }

    fn is_degraded(&self) -> bool;
    fn flush(&self) {}
}

#[derive(Clone, Debug)]
enum ActiveLogger {
    Console,
    File(DesktopLogger),
}

static ACTIVE_LOGGER: OnceLock<RwLock<ActiveLogger>> = OnceLock::new();

fn active_cell() -> &'static RwLock<ActiveLogger> {
    ACTIVE_LOGGER.get_or_init(|| RwLock::new(ActiveLogger::Console))
}

fn active() -> ActiveLogger {
    active_cell()
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Dynamic facade: replacing the global file logger also updates tracing events
/// already registered with the subscriber.
#[derive(Clone, Copy, Debug, Default)]
pub struct GlobalLogger;

impl LogSink for GlobalLogger {
    fn write(
        &self,
        level: LogLevel,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    ) {
        match active() {
            ActiveLogger::Console => {
                console_write(level, category, msg_code, msg, context.as_ref())
            }
            ActiveLogger::File(logger) => logger.write(level, category, msg_code, msg, context),
        }
    }

    fn is_degraded(&self) -> bool {
        match active() {
            ActiveLogger::Console => true,
            ActiveLogger::File(logger) => logger.is_degraded(),
        }
    }
}

impl<S> Layer<S> for GlobalLogger
where
    S: Subscriber + for<'lookup> LookupSpan<'lookup>,
{
    fn enabled(
        &self,
        metadata: &Metadata<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) -> bool {
        target_level_allows(metadata.target(), metadata.level())
    }

    fn max_level_hint(&self) -> Option<tracing::level_filters::LevelFilter> {
        Some(MAX_SINK_LEVEL)
    }

    fn on_event(&self, event: &Event<'_>, _context: tracing_subscriber::layer::Context<'_, S>) {
        let metadata = event.metadata();
        let mut visitor = TracingFields::default();
        event.record(&mut visitor);
        // tracing-log presents third-party `log` records with metadata target
        // `log`; their original target is a field. Check both forms before any
        // sink or stderr output, independent of RUST_LOG or other user filters.
        let target = visitor
            .fields
            .get("log.target")
            .and_then(Value::as_str)
            .map_or_else(|| metadata.target().to_owned(), str::to_owned);
        if !target_level_allows(&target, metadata.level()) {
            return;
        }
        let msg = visitor
            .fields
            .remove("message")
            .and_then(|value| value.as_str().map(str::to_owned))
            .unwrap_or_default();
        self.write(
            LogLevel::from_tracing(metadata.level()),
            LogCategory::from_tracing_target(&target),
            "tracing.event",
            &msg,
            (!visitor.fields.is_empty()).then_some(visitor.fields.clone()),
        );
        // The structured JSON-lines sink owns durable diagnostics; stderr is a
        // redacted convenience copy, WARN+ only in release builds.
        if !console_allows(metadata.level(), cfg!(debug_assertions)) {
            return;
        }
        eprintln!(
            "[{}] [{}] {} {}",
            metadata.level(),
            metadata.target(),
            redact_egress(&msg),
            redact_egress_value(&Value::Object(visitor.fields))
        );
    }
}

#[derive(Default)]
struct TracingFields {
    fields: Map<String, Value>,
}

impl Visit for TracingFields {
    fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
        self.fields
            .insert(field.name().to_owned(), Value::String(format!("{value:?}")));
    }

    fn record_str(&mut self, field: &tracing::field::Field, value: &str) {
        self.fields
            .insert(field.name().to_owned(), Value::String(value.to_owned()));
    }

    fn record_bool(&mut self, field: &tracing::field::Field, value: bool) {
        self.fields
            .insert(field.name().to_owned(), Value::Bool(value));
    }

    fn record_i64(&mut self, field: &tracing::field::Field, value: i64) {
        self.fields
            .insert(field.name().to_owned(), Value::Number(value.into()));
    }

    fn record_u64(&mut self, field: &tracing::field::Field, value: u64) {
        self.fields
            .insert(field.name().to_owned(), Value::Number(value.into()));
    }

    fn record_f64(&mut self, field: &tracing::field::Field, value: f64) {
        let value = serde_json::Number::from_f64(value)
            .map(Value::Number)
            .unwrap_or_else(|| Value::String(value.to_string()));
        self.fields.insert(field.name().to_owned(), value);
    }
}

#[derive(Clone, Debug)]
pub struct DesktopLogger {
    inner: Arc<FileLoggerInner>,
}

#[derive(Debug)]
struct FileLoggerInner {
    logs_dir: PathBuf,
    log_path: PathBuf,
    min_level: LogLevel,
    state: Mutex<FileLoggerState>,
}

#[derive(Debug)]
struct FileLoggerState {
    ring: VecDeque<RingEntry>,
    degraded: bool,
    consecutive_write_failures: u32,
    file_write_disabled: bool,
    last_rotation_day: String,
}

impl DesktopLogger {
    pub fn new(user_data_dir: impl AsRef<Path>, level: Option<LogLevel>) -> Self {
        let logs_dir = user_data_dir.as_ref().join("logs");
        let log_path = logs_dir.join("coterm.log");
        let now = Utc::now();
        let state = FileLoggerState {
            ring: VecDeque::with_capacity(RING_BUFFER_SIZE),
            degraded: false,
            consecutive_write_failures: 0,
            file_write_disabled: false,
            last_rotation_day: day_key(now),
        };
        let logger = Self {
            inner: Arc::new(FileLoggerInner {
                logs_dir,
                log_path,
                min_level: level.unwrap_or_else(|| {
                    if std::env::var("COTERM_LOG_LEVEL").as_deref() == Ok("debug") {
                        LogLevel::Debug
                    } else {
                        LogLevel::Info
                    }
                }),
                state: Mutex::new(state),
            }),
        };
        if let Err(error) = fs::create_dir_all(&logger.inner.logs_dir) {
            logger.with_state(|state| mark_degraded(state, &error));
        } else {
            logger.prune_rotated_files();
        }
        logger
    }

    pub fn health(&self) -> LoggerHealth {
        self.with_state(|state| LoggerHealth {
            degraded: state.degraded,
            consecutive_write_failures: state.consecutive_write_failures,
            ring_buffer_count: state.ring.len(),
            file_write_disabled: state.file_write_disabled,
            log_path: self.inner.log_path.to_string_lossy().into_owned(),
        })
    }

    pub fn recent_entries(&self, filter: &LogEntryFilter) -> Vec<RingEntry> {
        self.with_state(|state| {
            let since = filter
                .since
                .as_deref()
                .and_then(|value| DateTime::parse_from_rfc3339(value).ok())
                .map(|value| value.with_timezone(&Utc));
            let needle = filter.q.as_ref().map(|value| value.to_lowercase());
            let mut entries = state
                .ring
                .iter()
                .filter(|entry| filter.level.is_none_or(|level| level == entry.level))
                .filter(|entry| {
                    filter
                        .category
                        .is_none_or(|category| category == entry.category)
                })
                .filter(|entry| {
                    since.is_none_or(|since| {
                        DateTime::parse_from_rfc3339(&entry.ts)
                            .map(|timestamp| timestamp.with_timezone(&Utc) >= since)
                            .unwrap_or(false)
                    })
                })
                .filter(|entry| {
                    needle.as_ref().is_none_or(|needle| {
                        entry.msg.to_lowercase().contains(needle)
                            || entry.msg_code.to_lowercase().contains(needle)
                    })
                })
                .cloned()
                .collect::<Vec<_>>();
            let limit = filter.limit.unwrap_or(RING_BUFFER_SIZE);
            // JavaScript Array.slice(-0) returns the complete array.
            if limit > 0 && entries.len() > limit {
                entries.drain(..entries.len() - limit);
            }
            entries
        })
    }

    fn effective_level(&self, category: LogCategory) -> LogLevel {
        if self.inner.min_level == LogLevel::Debug {
            LogLevel::Debug
        } else {
            category.default_level()
        }
    }

    fn with_state<T>(&self, action: impl FnOnce(&mut FileLoggerState) -> T) -> T {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        action(&mut state)
    }

    fn rotate_file(&self, state: &mut FileLoggerState) {
        if !self.inner.log_path.exists() {
            return;
        }
        let stamp = Utc::now()
            .to_rfc3339_opts(SecondsFormat::Millis, true)
            .replace([':', '.'], "-");
        let rotated = self.inner.logs_dir.join(format!("coterm.{stamp}.log"));
        if let Err(error) = fs::rename(&self.inner.log_path, rotated) {
            mark_degraded(state, &error);
            return;
        }
        self.prune_rotated_files();
    }

    fn prune_rotated_files(&self) {
        let Ok(files) = fs::read_dir(&self.inner.logs_dir) else {
            return;
        };
        let mut rotated = files
            .filter_map(Result::ok)
            .filter(|entry| {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                name.starts_with("coterm.") && name.ends_with(".log") && name != "coterm.log"
            })
            .filter_map(|entry| {
                let metadata = entry.metadata().ok()?;
                let modified = metadata.modified().unwrap_or(SystemTime::UNIX_EPOCH);
                Some((entry.path(), modified))
            })
            .collect::<Vec<_>>();
        rotated.sort_by_key(|entry| std::cmp::Reverse(entry.1));
        for (path, _) in rotated.into_iter().skip(MAX_ROTATED_FILES) {
            let _ = fs::remove_file(path);
        }
    }
}

impl LogSink for DesktopLogger {
    fn write(
        &self,
        level: LogLevel,
        category: LogCategory,
        msg_code: &str,
        msg: &str,
        context: Option<Map<String, Value>>,
    ) {
        let entry = RingEntry {
            ts: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
            level,
            category,
            msg_code: msg_code.to_owned(),
            msg: redact_egress(msg),
            context: redact_context(context),
        };
        self.with_state(|state| {
            if state.ring.len() == RING_BUFFER_SIZE {
                state.ring.pop_front();
            }
            state.ring.push_back(entry.clone());
            if level.rank() < self.effective_level(category).rank() || state.file_write_disabled {
                return;
            }
            let line = format_line(&entry);
            let today = day_key(Utc::now());
            let mut rotated = false;
            if today != state.last_rotation_day {
                self.rotate_file(state);
                state.last_rotation_day = today;
                rotated = true;
            }
            if !rotated
                && fs::metadata(&self.inner.log_path)
                    .map(|metadata| metadata.len() > MAX_FILE_BYTES)
                    .unwrap_or(false)
            {
                self.rotate_file(state);
            }
            let result = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.inner.log_path)
                .and_then(|mut file| file.write_all(format!("{line}\n").as_bytes()));
            match result {
                Ok(()) => state.consecutive_write_failures = 0,
                Err(error) => handle_write_failure(state, &error),
            }
        });
    }

    fn is_degraded(&self) -> bool {
        self.with_state(|state| state.degraded)
    }
}

fn format_line(entry: &RingEntry) -> String {
    let mut line = Map::from_iter([
        ("v".to_owned(), json!(SCHEMA_VERSION)),
        ("ts".to_owned(), json!(entry.ts)),
        ("level".to_owned(), json!(entry.level)),
        ("category".to_owned(), json!(entry.category)),
        ("msgCode".to_owned(), json!(entry.msg_code)),
        ("msg".to_owned(), json!(redact_egress(&entry.msg))),
    ]);
    if let Some(context) = &entry.context {
        for (key, value) in context {
            if value.is_null() {
                continue;
            }
            line.insert(
                key.clone(),
                match value {
                    Value::String(value) => Value::String(redact_egress(value)),
                    value => value.clone(),
                },
            );
        }
    }
    serde_json::to_string(&Value::Object(line)).unwrap_or_else(|_| {
        json!({
            "v": SCHEMA_VERSION,
            "ts": entry.ts,
            "level": entry.level,
            "category": entry.category,
            "msgCode": entry.msg_code,
            "msg": "[SERIALIZE-FAILED]"
        })
        .to_string()
    })
}

fn console_write(
    level: LogLevel,
    category: LogCategory,
    msg_code: &str,
    msg: &str,
    context: Option<&Map<String, Value>>,
) {
    let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    let level = serde_json::to_string(&level)
        .unwrap_or_else(|_| "\"error\"".to_owned())
        .trim_matches('"')
        .to_owned();
    let category = serde_json::to_string(&category)
        .unwrap_or_else(|_| "\"app\"".to_owned())
        .trim_matches('"')
        .to_owned();
    let msg = redact_egress(msg);
    let context = redact_context(context.cloned()).unwrap_or_default();
    eprintln!(
        "[{ts}] [{level}] [{category}] {msg_code}: {msg} {}",
        Value::Object(context)
    );
}

fn handle_write_failure(state: &mut FileLoggerState, error: &std::io::Error) {
    state.consecutive_write_failures = state.consecutive_write_failures.saturating_add(1);
    let message = error.to_string();
    if message.contains("ENOSPC")
        || message.contains("EROFS")
        || message.to_lowercase().contains("no space left")
    {
        state.file_write_disabled = true;
        if !state.degraded {
            state.degraded = true;
            eprintln!("coterm logger: disk write disabled ({message})");
        }
    } else if state.consecutive_write_failures >= 5 && !state.degraded {
        state.degraded = true;
        eprintln!(
            "coterm logger: degraded after {} write failures",
            state.consecutive_write_failures
        );
    }
}

fn mark_degraded(state: &mut FileLoggerState, error: &dyn Display) {
    state.degraded = true;
    eprintln!("coterm logger: init degraded ({error})");
}

fn day_key(date: DateTime<Utc>) -> String {
    date.format("%Y-%m-%d").to_string()
}

pub fn init_logger(user_data_dir: impl AsRef<Path>, level: Option<LogLevel>) {
    let logger = DesktopLogger::new(user_data_dir.as_ref(), level);
    let mut active = active_cell()
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    *active = ActiveLogger::File(logger.clone());
    drop(active);
    logger.info(
        LogCategory::App,
        "logger.initialized",
        "Logger initialized",
        Some(Map::from_iter([(
            "userDataDir".to_owned(),
            Value::String(user_data_dir.as_ref().to_string_lossy().into_owned()),
        )])),
    );
}

pub fn get_logger_health() -> LoggerHealth {
    match active() {
        ActiveLogger::Console => LoggerHealth {
            degraded: true,
            consecutive_write_failures: 0,
            ring_buffer_count: 0,
            file_write_disabled: true,
            log_path: String::new(),
        },
        ActiveLogger::File(logger) => logger.health(),
    }
}

pub fn get_recent_log_entries(filter: &LogEntryFilter) -> Vec<RingEntry> {
    match active() {
        ActiveLogger::Console => Vec::new(),
        ActiveLogger::File(logger) => logger.recent_entries(filter),
    }
}

pub fn get_log_file_path() -> String {
    match active() {
        ActiveLogger::Console => String::new(),
        ActiveLogger::File(logger) => logger.inner.log_path.to_string_lossy().into_owned(),
    }
}

/// Append a redacted crash report to the channel-owned log directory. Failure
/// only emits a last-resort stderr diagnostic; crash handling must never throw.
pub fn write_crash_log(error: impl Display, user_data_dir: Option<&Path>) {
    let result = (|| -> std::io::Result<()> {
        let owned;
        let dir = match user_data_dir {
            Some(dir) => dir,
            None => {
                let Some(value) = std::env::var_os("COTERM_USER_DATA_DIR") else {
                    return Ok(());
                };
                owned = PathBuf::from(value);
                Path::new(&owned)
            }
        };
        if dir.as_os_str().is_empty() {
            return Ok(());
        }
        let logs_dir = dir.join("logs");
        fs::create_dir_all(&logs_dir)?;
        let ts = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let message = redact_egress(&error.to_string());
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(logs_dir.join("crash.log"))?;
        file.write_all(format!("[{ts}] {message}\n").as_bytes())
    })();
    if let Err(write_error) = result {
        eprintln!("coterm: failed to write crash log: {error}; {write_error}");
    }
}

/// Memory metrics used by diagnostics. V8-specific counters are zero in Rust;
/// RSS is native process memory and all unsupported values remain finite/zero.
pub fn get_process_memory() -> ProcessMemorySnapshot {
    ProcessMemorySnapshot {
        rss: process_rss().unwrap_or(0),
        heap_used: 0,
        heap_total: 0,
        external: 0,
    }
}

#[cfg(target_os = "linux")]
fn process_rss() -> Option<u64> {
    let statm = fs::read_to_string("/proc/self/statm").ok()?;
    let pages = statm.split_whitespace().nth(1)?.parse::<u64>().ok()?;
    // SAFETY: no libc call is used; the standard Linux page size is obtained
    // through getconf to retain the crate's no-unsafe-code boundary.
    let page_size = std::process::Command::new("getconf")
        .no_console_window()
        .arg("PAGESIZE")
        .env_clear()
        .envs(sanitized_child_environment(std::env::vars()))
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let page_size = String::from_utf8(page_size.stdout)
        .ok()?
        .trim()
        .parse::<u64>()
        .ok()?;
    pages.checked_mul(page_size)
}

#[cfg(target_os = "windows")]
fn process_rss() -> Option<u64> {
    let command = format!("(Get-Process -Id {}).WorkingSet64", std::process::id());
    let output = std::process::Command::new("powershell.exe")
        .no_console_window()
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(command)
        .env_clear()
        .envs(sanitized_child_environment(std::env::vars()))
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    String::from_utf8(output.stdout).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use std::{fs, thread, time::Duration};

    use tempfile::TempDir;

    use super::*;

    #[test]
    fn target_level_policy_caps_dependencies_at_info_and_coterm_at_debug() {
        use tracing::Level;
        for target in ["alacritty_terminal::ansi", "log", "wry", "portable_pty"] {
            assert!(!target_level_allows(target, &Level::TRACE), "{target}");
            assert!(!target_level_allows(target, &Level::DEBUG), "{target}");
            assert!(target_level_allows(target, &Level::INFO), "{target}");
        }
        assert!(target_level_allows(
            "coterm_terminal::manager",
            &Level::DEBUG
        ));
        assert!(!target_level_allows(
            "coterm_terminal::manager",
            &Level::TRACE
        ));
        assert_eq!(MAX_SINK_LEVEL, tracing::level_filters::LevelFilter::DEBUG);
    }

    #[test]
    fn release_console_writes_only_warnings_and_errors() {
        use tracing::Level;
        assert!(console_allows(&Level::ERROR, false));
        assert!(console_allows(&Level::WARN, false));
        assert!(!console_allows(&Level::INFO, false));
        assert!(!console_allows(&Level::DEBUG, false));
        assert!(console_allows(&Level::DEBUG, true));
    }

    fn context(entries: &[(&str, Value)]) -> Option<Map<String, Value>> {
        Some(Map::from_iter(
            entries
                .iter()
                .map(|(key, value)| ((*key).to_owned(), value.clone())),
        ))
    }

    #[test]
    fn logger_masks_assignment_values_in_memory_and_on_disk() {
        let temp = TempDir::new().unwrap();
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Debug));
        let fake_token = "sk-test-logger-8d6f2a41c907be53";
        logger.error(
            LogCategory::Pty,
            "test.secret",
            &format!("COTERM_TEST_SECRET_TOKEN={fake_token}"),
            context(&[("command", json!(format!("KEY={fake_token}")))]),
        );

        let entries = logger.recent_entries(&LogEntryFilter::default());
        let captured = serde_json::to_string(&entries).unwrap();
        assert!(!captured.contains(fake_token), "{captured}");
        assert!(captured.contains("[REDACTED]"), "{captured}");
        let raw = fs::read_to_string(temp.path().join("logs/coterm.log")).unwrap();
        assert!(!raw.contains(fake_token), "{raw}");
        assert!(raw.contains("[REDACTED]"), "{raw}");
    }

    #[test]
    fn logger_json_lines_filter_redact_and_bound_the_ring() {
        let temp = TempDir::new().unwrap();
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Debug));
        for index in 0..205 {
            logger.info(
                LogCategory::App,
                "test.entry",
                &format!("entry-{index}"),
                None,
            );
        }
        logger.write(
            LogLevel::Error,
            LogCategory::App,
            "secret.entry",
            "authToken=super-secret-token-value",
            context(&[
                ("conversationId", json!("conversation-id")),
                ("omitted", Value::Null),
                ("nested", json!(super_secret_value())),
            ]),
        );
        let entries = logger.recent_entries(&LogEntryFilter::default());
        assert_eq!(entries.len(), RING_BUFFER_SIZE);
        assert_eq!(entries.first().unwrap().msg, "entry-6");
        assert_eq!(
            logger
                .recent_entries(&LogEntryFilter {
                    level: Some(LogLevel::Error),
                    category: Some(LogCategory::App),
                    q: Some("SECRET.ENTRY".to_owned()),
                    limit: Some(1),
                    ..Default::default()
                })
                .len(),
            1
        );
        assert_eq!(
            logger
                .recent_entries(&LogEntryFilter {
                    limit: Some(0),
                    ..Default::default()
                })
                .len(),
            RING_BUFFER_SIZE
        );
        let raw = fs::read_to_string(temp.path().join("logs/coterm.log")).unwrap();
        let lines = raw.lines().collect::<Vec<_>>();
        assert_eq!(lines.len(), 206);
        let line: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
        assert_eq!(line["v"], 1);
        assert_eq!(line["conversationId"], "conversation-id");
        assert!(line.get("omitted").is_none());
        assert_eq!(line["nested"], json!(super_secret_value()));
        assert!(
            !raw.lines()
                .last()
                .unwrap()
                .contains("super-secret-token-value")
        );
        assert!(raw.lines().last().unwrap().contains("[REDACTED]"));
    }

    fn super_secret_value() -> &'static str {
        "safe-metadata"
    }

    #[test]
    fn logger_category_thresholds_keep_unwritten_entries_in_the_ring() {
        let temp = TempDir::new().unwrap();
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Info));
        logger.debug(LogCategory::App, "app.debug", "not written", None);
        logger.info(LogCategory::Pty, "pty.info", "not written either", None);
        logger.info(LogCategory::Ipc, "ipc.info", "also ring only", None);
        logger.warn(LogCategory::Ipc, "ipc.warn", "written", None);
        let path = temp.path().join("logs/coterm.log");
        let file = fs::read_to_string(path).unwrap();
        assert_eq!(file.lines().count(), 1);
        assert!(file.contains("ipc.warn"));
        assert!(!file.contains("pty.info"));
        assert_eq!(logger.health().ring_buffer_count, 4);
    }

    #[test]
    fn logger_rotation_prunes_and_failures_degrade_without_losing_ring_entries() {
        let temp = TempDir::new().unwrap();
        let logs = temp.path().join("logs");
        fs::create_dir_all(&logs).unwrap();
        for index in 0..10 {
            let path = logs.join(format!("coterm.2026-01-01T00-00-0{index}.log"));
            fs::write(&path, "old").unwrap();
            thread::sleep(Duration::from_millis(2));
        }
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Debug));
        assert_eq!(
            fs::read_dir(&logs)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    name.starts_with("coterm.") && name.ends_with(".log") && name != "coterm.log"
                })
                .count(),
            MAX_ROTATED_FILES
        );
        logger.info(
            LogCategory::App,
            "large.entry",
            &"x".repeat(MAX_FILE_BYTES as usize),
            None,
        );
        logger.info(LogCategory::App, "rotate.entry", "after rotation", None);
        assert_eq!(
            fs::read_dir(&logs).unwrap().filter_map(Result::ok).count(),
            MAX_ROTATED_FILES + 1
        );
        assert_eq!(logger.health().ring_buffer_count, 2);

        fs::remove_file(&logger.inner.log_path).unwrap();
        fs::create_dir(&logger.inner.log_path).unwrap();
        for _ in 0..5 {
            logger.error(LogCategory::App, "write.failure", "still recorded", None);
        }
        assert!(logger.health().degraded);
        assert_eq!(logger.health().consecutive_write_failures, 5);
        assert_eq!(logger.health().ring_buffer_count, 7);
        logger.with_state(|state| {
            handle_write_failure(state, &std::io::Error::other("ENOSPC: no space left"));
        });
        assert!(logger.health().file_write_disabled);
        logger.info(LogCategory::App, "disabled", "ring only", None);
        assert_eq!(logger.health().ring_buffer_count, 8);
    }

    #[test]
    fn crash_log_uses_channel_paths_and_redacts_secrets() {
        let temp = TempDir::new().unwrap();
        let stable = temp.path().join("Coterm");
        let beta = temp.path().join("Coterm Beta");
        write_crash_log(
            "Error: beta authToken=super-secret-token-value",
            Some(&beta),
        );
        write_crash_log("Error: stable", Some(&stable));
        write_crash_log("Error: beta again", Some(&beta));
        let beta_log = fs::read_to_string(beta.join("logs/crash.log")).unwrap();
        assert_eq!(beta_log.lines().count(), 2);
        assert!(!beta_log.contains("super-secret-token-value"));
        assert!(beta_log.contains("[REDACTED]"));
        assert!(
            fs::read_to_string(stable.join("logs/crash.log"))
                .unwrap()
                .contains("stable")
        );
    }

    #[test]
    fn process_memory_has_finite_nonnegative_wire_values() {
        let snapshot = get_process_memory();
        assert!(snapshot.heap_used <= snapshot.heap_total);
        assert_eq!(snapshot.heap_used, 0);
        #[cfg(target_os = "linux")]
        assert!(snapshot.rss > 0);
    }
}
