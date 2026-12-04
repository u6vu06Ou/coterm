//! Claude CLI `--output-format stream-json` adapter.
//!
//! This is the native counterpart of the direct-CLI path in
//! `src/main/providers/claude-adapter.ts`. The official Claude Agent SDK path,
//! selected only when an interaction broker is present, uses a one-run-per-child
//! Node sidecar; it never falls back to approval-free CLI execution.

use std::{
    collections::{BTreeMap, HashMap},
    path::PathBuf,
    process::Stdio,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

use async_trait::async_trait;
use coterm_core::{
    ClaudeModel, EventType, ProviderAdapter, ProviderError, ProviderErrorCode, ProviderEvent,
    ProviderInteractionBroker, ProviderResult, ProviderRunContext, ProviderRunMode,
    ProviderRunResult, ProviderTokenUsage,
};
use coterm_security::{NoConsoleWindow, safe_error_message, sanitized_child_environment};
use regex::Regex;
use serde_json::{Map, Value, json};
use std::sync::LazyLock;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
    task::JoinHandle,
};
use uuid::Uuid;

use crate::{
    executables::{CliName, resolve_cli_executable},
    profiles_config::{DEFAULT_AUTH_TOKEN, DEFAULT_PROXY_URL, ProfileTable, default_profiles},
};

const STDERR_HEAD_UNITS: usize = 4_000;
const STDERR_TAIL_UNITS: usize = 28_000;
const STDERR_TOTAL_UNITS: usize = 32_000;
const OUTPUT_UNITS: usize = 20_000;
const EMPTY_FINAL_TEXT: &str = "Claude completed without a final text result.";
const CANCELLED: &str = "Claude run was cancelled.";
const ADVISORY_SYSTEM_PROMPT: &str = "Answer only the user's supplied question. Do not inspect the workspace, call tools, invoke skills, or infer a different task from local files. Follow the requested output format precisely.";
const ADVISORY_MCP_CONFIG: &str = r#"{"mcpServers":{}}"#;

static HTTP_401: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\b401\b").expect("valid regex"));

type ProfileResolver = dyn Fn() -> ProfileTable + Send + Sync;
type ProxyResolver = dyn Fn() -> String + Send + Sync;
type SharedChild = Arc<Mutex<Child>>;

mod sdk;

pub struct ClaudeAdapter {
    get_proxy_url: Arc<ProxyResolver>,
    resolve_profile_table: Arc<ProfileResolver>,
    executable: Option<PathBuf>,
    sdk: Option<sdk::SdkConfiguration>,
    running: Mutex<HashMap<String, SharedChild>>,
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new(|| DEFAULT_PROXY_URL.to_owned(), default_profiles)
    }
}

impl ClaudeAdapter {
    pub fn new(
        get_proxy_url: impl Fn() -> String + Send + Sync + 'static,
        resolve_profile_table: impl Fn() -> ProfileTable + Send + Sync + 'static,
    ) -> Self {
        Self {
            get_proxy_url: Arc::new(get_proxy_url),
            resolve_profile_table: Arc::new(resolve_profile_table),
            executable: None,
            sdk: None,
            running: Mutex::new(HashMap::new()),
        }
    }

    /// Override executable discovery for hermetic subprocess tests.
    pub fn with_executable(mut self, executable: impl Into<PathBuf>) -> Self {
        self.executable = Some(executable.into());
        self
    }

    /// Enable the original official-agent query()/canUseTool transport. Other
    /// profiles, advisory runs, and broker-less construction stay on direct CLI.
    pub fn with_agent_sdk(mut self, broker: Arc<dyn ProviderInteractionBroker>) -> Self {
        self.sdk = Some(sdk::SdkConfiguration::new(broker));
        self
    }

    /// Override Node and the sidecar entry point for hermetic protocol tests.
    pub fn with_agent_sdk_runtime(
        mut self,
        broker: Arc<dyn ProviderInteractionBroker>,
        node_executable: impl Into<PathBuf>,
        script_path: impl Into<PathBuf>,
    ) -> Self {
        let mut configuration = sdk::SdkConfiguration::new(broker);
        configuration.node_executable = node_executable.into();
        configuration.script_path = script_path.into();
        self.sdk = Some(configuration);
        self
    }

    fn executable(&self) -> PathBuf {
        self.executable
            .clone()
            .unwrap_or_else(|| resolve_cli_executable(CliName::Claude))
    }

    async fn run_profile(
        &self,
        context: ProviderRunContext,
        profile_id: &str,
    ) -> ProviderResult<ProviderRunResult> {
        let profile_table = (self.resolve_profile_table)();
        let profile = profile_table.get(profile_id).ok_or_else(|| {
            ProviderError::new(
                ProviderErrorCode::Protocol,
                format!("Unsupported Claude profile: {profile_id}"),
            )
        })?;
        if profile_id == "claude-official"
            && context.mode == ProviderRunMode::Agent
            && self.sdk.is_some()
        {
            return sdk::run(self, context).await;
        }
        let session_id = context
            .native_session_id
            .clone()
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        let selected_model = if profile_id == "claude-official" {
            context
                .claude_model
                .unwrap_or(ClaudeModel::Default)
                .as_arg()
                .map(str::to_owned)
        } else {
            profile.model.clone()
        };
        let args = build_claude_arguments(&context, selected_model.as_deref(), &session_id);
        let environment = build_cli_environment(profile, (self.get_proxy_url)(), std::env::vars());

        let mut command = Command::new(self.executable()).no_console_window();
        command
            .args(&args)
            .current_dir(&context.workspace_path)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = command.spawn().map_err(|error| {
            ProviderError::new(ProviderErrorCode::NotInstalled, safe_error_message(error))
        })?;
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| protocol_error("Claude stdin is unavailable."))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| protocol_error("Claude stdout is unavailable."))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| protocol_error("Claude stderr is unavailable."))?;

        let child = Arc::new(Mutex::new(child));
        let run_id = Uuid::new_v4().to_string();
        lock(&self.running).insert(run_id.clone(), Arc::clone(&child));

        let cancellation = context.cancellation.clone();
        let prompt = build_prompt(&context);
        let stdin_task = tokio::spawn(async move {
            let _ = stdin.write_all(prompt.as_bytes()).await;
            let _ = stdin.shutdown().await;
        });
        let line_task = tokio::spawn(process_stdout(stdout, context.clone(), session_id));
        let stderr_task = tokio::spawn(capture_stderr(stderr));
        let status = wait_for_exit(&child, &cancellation).await;

        let outcome = match status {
            Ok(status) => {
                let outcome = join_line_task(line_task).await;
                let stderr = join_stderr_task(stderr_task).await;
                stdin_task.abort();
                let _ = stdin_task.await;
                outcome.map(|outcome| (status, outcome, stderr))
            }
            Err(error) => {
                line_task.abort();
                stderr_task.abort();
                stdin_task.abort();
                Err(error)
            }
        };
        lock(&self.running).remove(&run_id);
        let (status, mut outcome, stderr) = outcome?;

        if context.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        if !status.success() {
            let code = status
                .code()
                .map_or_else(|| "null".to_owned(), |code| code.to_string());
            let captured = stderr.text();
            let message = if captured.is_empty() {
                format!("Claude exited with code {code}.")
            } else {
                captured
            };
            return Err(classify_claude_error(&message));
        }
        if outcome.final_text.is_empty() {
            outcome.final_text = EMPTY_FINAL_TEXT.to_owned();
        }
        Ok(ProviderRunResult {
            native_session_id: if context.ephemeral {
                None
            } else {
                Some(outcome.actual_session_id)
            },
            final_text: outcome.final_text,
            token_usage: outcome.token_usage,
        })
    }
}

#[async_trait]
impl ProviderAdapter for ClaudeAdapter {
    fn profiles(&self) -> Vec<String> {
        (self.resolve_profile_table)().keys().cloned().collect()
    }

    async fn run(&self, context: ProviderRunContext) -> ProviderResult<ProviderRunResult> {
        if context.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        if !(self.resolve_profile_table)().contains_key(&context.profile_id) {
            return Err(ProviderError::new(
                ProviderErrorCode::Protocol,
                format!("Unsupported Claude profile: {}", context.profile_id),
            ));
        }
        let profile_id = context.profile_id.clone();
        self.run_profile(context, &profile_id).await
    }

    async fn dispose(&self) {
        let children = {
            let mut running = lock(&self.running);
            running.drain().map(|(_, child)| child).collect::<Vec<_>>()
        };
        for child in children {
            let _ = lock(&child).start_kill();
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn cancelled() -> ProviderError {
    ProviderError::new(ProviderErrorCode::Cancelled, CANCELLED)
}

fn protocol_error(message: impl Into<String>) -> ProviderError {
    ProviderError::new(ProviderErrorCode::Protocol, message)
}

pub fn build_claude_arguments(
    context: &ProviderRunContext,
    model: Option<&str>,
    session_id: &str,
) -> Vec<String> {
    let permission_mode = match (context.mode, context.permission_preset) {
        (ProviderRunMode::Advisory, _) => "dontAsk",
        (ProviderRunMode::Agent, coterm_core::ProviderPermissionPreset::Trusted) => "acceptEdits",
        (ProviderRunMode::Agent, _) => "default",
    };
    let mut args = vec![
        "-p".to_owned(),
        "--output-format".to_owned(),
        "stream-json".to_owned(),
        "--verbose".to_owned(),
        "--permission-mode".to_owned(),
        permission_mode.to_owned(),
    ];
    if context.mode == ProviderRunMode::Advisory {
        args.extend([
            "--safe-mode".to_owned(),
            "--strict-mcp-config".to_owned(),
            "--mcp-config".to_owned(),
            ADVISORY_MCP_CONFIG.to_owned(),
            "--disable-slash-commands".to_owned(),
            "--tools".to_owned(),
            String::new(),
            "--system-prompt".to_owned(),
            ADVISORY_SYSTEM_PROMPT.to_owned(),
        ]);
    }
    if context.native_workflow && context.mode == ProviderRunMode::Agent {
        args.extend(["--allowedTools".to_owned(), "Workflow".to_owned()]);
    }
    if context.ephemeral {
        args.push("--no-session-persistence".to_owned());
    } else if let Some(native_session_id) = &context.native_session_id {
        args.extend(["--resume".to_owned(), native_session_id.clone()]);
    } else {
        args.extend(["--session-id".to_owned(), session_id.to_owned()]);
    }
    if let Some(model) = model {
        args.extend(["--model".to_owned(), model.to_owned()]);
    }
    args
}

fn build_prompt(context: &ProviderRunContext) -> String {
    let mut prompt = context.prompt.clone();
    if !context.attachment_paths.is_empty() {
        prompt.push_str("\n\nLocal attachments available to inspect:\n");
        for (index, path) in context.attachment_paths.iter().enumerate() {
            if index > 0 {
                prompt.push('\n');
            }
            prompt.push_str("- ");
            prompt.push_str(path);
        }
    }
    prompt
}

pub fn claude_questions(input: &Map<String, Value>) -> Vec<Value> {
    array_field(input.get("questions"))
        .iter()
        .map(|value| {
            let mut question = object_field(Some(value)).cloned().unwrap_or_default();
            let id = text_value(question.get("question"), "");
            question.insert("id".to_owned(), json!(id));
            question.insert("isOther".to_owned(), json!(true));
            question.insert("isSecret".to_owned(), json!(false));
            Value::Object(question)
        })
        .collect()
}

pub fn claude_question_result(
    input: &Map<String, Value>,
    answers: &BTreeMap<String, Vec<String>>,
) -> Map<String, Value> {
    let mut result = input.clone();
    result.insert(
        "answers".to_owned(),
        Value::Object(
            answers
                .iter()
                .map(|(question, values)| (question.clone(), json!(values.join(", "))))
                .collect(),
        ),
    );
    result
}

fn build_cli_environment<I, K, V>(
    profile: &crate::profiles_config::ClaudeProfile,
    proxy_url: String,
    inherited: I,
) -> BTreeMap<String, String>
where
    I: IntoIterator<Item = (K, V)>,
    K: AsRef<str>,
    V: AsRef<str>,
{
    let mut environment = sanitized_child_environment(inherited);
    for (key, value) in &profile.env {
        match value {
            Some(value) => {
                environment.insert(key.clone(), value.clone());
            }
            None => {
                environment.remove(key);
            }
        }
    }
    if profile.local {
        if !profile.env.contains_key("ANTHROPIC_BASE_URL") {
            environment.insert(
                "ANTHROPIC_BASE_URL".to_owned(),
                profile.base_url.clone().unwrap_or(proxy_url),
            );
        }
        if !profile.env.contains_key("ANTHROPIC_AUTH_TOKEN") {
            environment.insert(
                "ANTHROPIC_AUTH_TOKEN".to_owned(),
                profile
                    .auth_token
                    .clone()
                    .unwrap_or_else(|| DEFAULT_AUTH_TOKEN.to_owned()),
            );
        }
    }
    environment.insert("PYTHONIOENCODING".to_owned(), "utf-8".to_owned());
    environment
}

struct LineOutcome {
    actual_session_id: String,
    final_text: String,
    token_usage: Option<ProviderTokenUsage>,
}

async fn process_stdout(
    stdout: ChildStdout,
    context: ProviderRunContext,
    requested_session_id: String,
) -> ProviderResult<LineOutcome> {
    let mut lines = BufReader::new(stdout);
    let mut bytes = Vec::new();
    let mut tools = ClaudeToolCorrelator::default();
    let mut outcome = LineOutcome {
        actual_session_id: requested_session_id,
        final_text: String::new(),
        token_usage: None,
    };
    loop {
        bytes.clear();
        let read = BufReader::read_until(&mut lines, b'\n', &mut bytes)
            .await
            .map_err(|error| {
                ProviderError::new(ProviderErrorCode::Unknown, safe_error_message(error))
            })?;
        if read == 0 {
            break;
        }
        if bytes.last() == Some(&b'\n') {
            bytes.pop();
            if bytes.last() == Some(&b'\r') {
                bytes.pop();
            }
        }
        let line = String::from_utf8_lossy(&bytes);
        if line.trim().is_empty() {
            continue;
        }
        let Ok(record) = serde_json::from_slice::<Value>(&bytes) else {
            emit(
                &context,
                EventType::AssistantProgress,
                "Claude emitted non-JSON output.",
                json!({"text": truncate_utf16(&line, 2_000)}),
            )
            .await?;
            continue;
        };
        let Some(record) = record.as_object() else {
            continue;
        };
        if !context.ephemeral
            && let Some(session_id) = record.get("session_id").and_then(Value::as_str)
            && !session_id.is_empty()
        {
            outcome.actual_session_id = session_id.to_owned();
        }
        normalize_claude_record(record, &context, &mut tools).await?;
        if record.get("type").and_then(Value::as_str) == Some("result") {
            if let Some(text) = record.get("result").and_then(Value::as_str) {
                outcome.final_text = text.to_owned();
            }
            let usage = record.get("usage").unwrap_or(&Value::Null);
            outcome.token_usage = Some(ProviderTokenUsage {
                input: numeric_value(usage.get("input_tokens"), 0.0),
                output: numeric_value(usage.get("output_tokens"), 0.0),
                context_window: None,
            });
        }
    }
    Ok(outcome)
}

async fn wait_for_exit(
    child: &SharedChild,
    cancellation: &tokio_util::sync::CancellationToken,
) -> ProviderResult<std::process::ExitStatus> {
    let mut killed = false;
    loop {
        if let Some(status) = lock(child).try_wait().map_err(|error| {
            ProviderError::new(ProviderErrorCode::Unknown, safe_error_message(error))
        })? {
            return Ok(status);
        }
        if cancellation.is_cancelled() && !killed {
            let _ = lock(child).start_kill();
            killed = true;
        }
        if killed {
            tokio::time::sleep(Duration::from_millis(5)).await;
        } else {
            tokio::select! {
                () = cancellation.cancelled() => {},
                () = tokio::time::sleep(Duration::from_millis(5)) => {},
            }
        }
    }
}

async fn join_line_task(
    task: JoinHandle<ProviderResult<LineOutcome>>,
) -> ProviderResult<LineOutcome> {
    task.await.map_err(|_| {
        ProviderError::new(ProviderErrorCode::Unknown, "Claude stdout reader failed.")
    })?
}

#[derive(Default)]
struct CapturedOutput {
    head: Vec<u16>,
    tail: Vec<u16>,
    total_length: usize,
}

impl CapturedOutput {
    fn push(&mut self, text: &str) {
        let units = text.encode_utf16().collect::<Vec<_>>();
        self.total_length = self.total_length.saturating_add(units.len());
        if self.head.len() < STDERR_HEAD_UNITS {
            let remaining = STDERR_HEAD_UNITS - self.head.len();
            self.head.extend(units.iter().take(remaining));
        }
        self.tail.extend(&units);
        if self.tail.len() > STDERR_TAIL_UNITS {
            self.tail.drain(..self.tail.len() - STDERR_TAIL_UNITS);
        }
    }

    fn text(&self) -> String {
        combine_captured_units(&self.head, &self.tail, self.total_length)
    }
}

async fn capture_stderr(mut stderr: ChildStderr) -> CapturedOutput {
    let mut captured = CapturedOutput::default();
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => return captured,
            Ok(read) => captured.push(&String::from_utf8_lossy(&buffer[..read])),
        }
    }
}

async fn join_stderr_task(task: JoinHandle<CapturedOutput>) -> CapturedOutput {
    task.await.unwrap_or_default()
}

fn combine_captured_units(head: &[u16], tail: &[u16], total_length: usize) -> String {
    let overlap = (head.len() + tail.len()).saturating_sub(total_length);
    let mut units = Vec::with_capacity((head.len() + tail.len()).min(STDERR_TOTAL_UNITS));
    units.extend_from_slice(head);
    units.extend(tail.iter().skip(overlap));
    units.truncate(STDERR_TOTAL_UNITS);
    String::from_utf16_lossy(&units)
}

pub fn combine_captured_output(head: &str, tail: &str, total_length: usize) -> String {
    let head = head.encode_utf16().collect::<Vec<_>>();
    let tail = tail.encode_utf16().collect::<Vec<_>>();
    combine_captured_units(&head, &tail, total_length)
}

pub fn classify_claude_error(message: &str) -> ProviderError {
    let lower = message.to_lowercase();
    if HTTP_401.is_match(&lower) {
        return ProviderError::new(ProviderErrorCode::AuthExpired, safe_error_message(message));
    }
    if lower.contains("not recognized") || lower.contains("not found") {
        return ProviderError::new(
            ProviderErrorCode::NotInstalled,
            "Claude Code is not installed.",
        );
    }
    if lower.contains("auth") || lower.contains("login") || lower.contains("unauthorized") {
        return ProviderError::new(ProviderErrorCode::AuthExpired, safe_error_message(message));
    }
    if lower.contains("429") || lower.contains("rate limit") {
        return ProviderError::new(ProviderErrorCode::RateLimited, safe_error_message(message))
            .retryable(true);
    }
    if lower.contains("quota") {
        return ProviderError::new(
            ProviderErrorCode::QuotaExceeded,
            safe_error_message(message),
        );
    }
    if lower.contains("502")
        || lower.contains("503")
        || lower.contains("connect")
        || lower.contains("network")
        || lower.contains("timeout")
    {
        return ProviderError::new(ProviderErrorCode::Network, safe_error_message(message))
            .retryable(true);
    }
    ProviderError::new(ProviderErrorCode::Unknown, safe_error_message(message))
}

#[derive(Default)]
pub struct ClaudeToolCorrelator {
    tools: HashMap<String, ClaudeTool>,
}

struct ClaudeTool {
    name: String,
    input: Map<String, Value>,
}

pub async fn normalize_claude_record(
    record: &Map<String, Value>,
    context: &ProviderRunContext,
    correlator: &mut ClaudeToolCorrelator,
) -> ProviderResult<()> {
    let record_type = record.get("type").and_then(Value::as_str);
    let subtype = record.get("subtype").and_then(Value::as_str);
    if record_type == Some("result") && truthy_flag(record.get("is_error")) {
        return Err(classify_claude_error(
            record
                .get("result")
                .and_then(Value::as_str)
                .unwrap_or("Claude run failed."),
        ));
    }
    if record_type == Some("system") && subtype == Some("task_started") {
        emit(
            context,
            EventType::AgentStarted,
            optional_text(record.get("description")).unwrap_or("Claude subagent started."),
            json!({
                "taskId": optional_nullable(record, "task_id", "tool_use_id"),
                "toolUseId": nullable_field(record.get("tool_use_id")),
                "description": optional_text(record.get("description")).unwrap_or("Claude subagent"),
                "subagentType": nullable_field(record.get("subagent_type")),
                "taskType": nullable_field(record.get("task_type")),
                "prompt": nullable_field(record.get("prompt")),
                "status": "running",
            }),
        )
        .await?;
        return Ok(());
    }
    if record_type == Some("system") && subtype == Some("task_progress") {
        for progress in array_field(record.get("workflow_progress")) {
            if progress.get("type").and_then(Value::as_str) != Some("workflow_agent") {
                continue;
            }
            let agent_id = text_value(progress.get("agentId"), "");
            if agent_id.is_empty() {
                continue;
            }
            let state = text_value(progress.get("state"), "running");
            let phase = text_value(progress.get("phaseTitle"), "");
            let label = text_value(progress.get("label"), "Workflow agent");
            let description = if phase.is_empty() {
                label
            } else {
                format!("{phase}: {label}")
            };
            emit(
                context,
                if state == "done" || state == "completed" {
                    EventType::AgentCompleted
                } else {
                    EventType::AgentUpdated
                },
                description.clone(),
                json!({
                    "taskId": agent_id,
                    "status": if state == "done" { "completed" } else { &state },
                    "description": description,
                    "totalTokens": numeric_value(progress.get("tokens"), 0.0),
                    "toolUses": numeric_value(progress.get("toolCalls"), 0.0),
                    "durationMs": numeric_value(progress.get("durationMs"), 0.0),
                }),
            )
            .await?;
        }
        return Ok(());
    }
    if record_type == Some("system") && subtype == Some("task_updated") {
        let patch = object_field(record.get("patch"));
        let fallback_status = optional_text(record.get("status")).unwrap_or("updated");
        let status = patch.map_or_else(
            || fallback_status.to_owned(),
            |patch| text_value(patch.get("status"), fallback_status),
        );
        emit(
            context,
            EventType::AgentUpdated,
            format!("Claude subagent {status}."),
            json!({
                "taskId": nullable_field(record.get("task_id")),
                "status": status,
                "endTime": patch.map_or(Value::Null, |patch| nullable_field(patch.get("end_time"))),
            }),
        )
        .await?;
        return Ok(());
    }
    if record_type == Some("system") && subtype == Some("task_notification") {
        let usage = object_field(record.get("usage"));
        emit(
            context,
            EventType::AgentCompleted,
            optional_text(record.get("summary")).unwrap_or("Claude subagent completed."),
            json!({
                "taskId": optional_nullable(record, "task_id", "tool_use_id"),
                "toolUseId": nullable_field(record.get("tool_use_id")),
                "status": optional_text(record.get("status")).unwrap_or("completed"),
                "summary": nullable_field(record.get("summary")),
                "totalTokens": numeric_value(usage.and_then(|usage| usage.get("total_tokens")), 0.0),
                "toolUses": numeric_value(usage.and_then(|usage| usage.get("tool_uses")), 0.0),
                "durationMs": numeric_value(usage.and_then(|usage| usage.get("duration_ms")), 0.0),
            }),
        )
        .await?;
        return Ok(());
    }
    if record_type == Some("system") && subtype == Some("init") {
        emit(
            context,
            EventType::AssistantProgress,
            "Claude session initialized.",
            json!({"sessionId": nullable_field(record.get("session_id"))}),
        )
        .await?;
        return Ok(());
    }
    if record_type == Some("stream_event") {
        let event = object_field(record.get("event"));
        let delta = event.and_then(|event| object_field(event.get("delta")));
        if event.and_then(|event| event.get("type").and_then(Value::as_str))
            == Some("content_block_delta")
            && delta.and_then(|delta| delta.get("type").and_then(Value::as_str))
                == Some("text_delta")
        {
            emit(
                context,
                EventType::AssistantProgress,
                "Claude is responding.",
                json!({"delta": text_value(delta.and_then(|delta| delta.get("text")), "")}),
            )
            .await?;
        }
        return Ok(());
    }
    if record_type == Some("assistant") {
        let content = object_field(record.get("message"))
            .map(|message| array_field(message.get("content")))
            .unwrap_or(&[]);
        let text = content
            .iter()
            .filter_map(Value::as_object)
            .filter(|block| block.get("type").and_then(Value::as_str) == Some("text"))
            .map(|block| text_value(block.get("text"), ""))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
        if !text.is_empty() {
            emit(
                context,
                EventType::AssistantProgress,
                "Claude update.",
                json!({"text": text}),
            )
            .await?;
        }
        for block in content.iter().filter_map(Value::as_object) {
            if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                continue;
            }
            let tool_use_id = text_value(block.get("id"), "");
            let input = object_field(block.get("input"))
                .cloned()
                .unwrap_or_default();
            let tool = ClaudeTool {
                name: text_value(block.get("name"), "Claude tool"),
                input,
            };
            if !tool_use_id.is_empty() {
                correlator.tools.insert(
                    tool_use_id.clone(),
                    ClaudeTool {
                        name: tool.name.clone(),
                        input: tool.input.clone(),
                    },
                );
            }
            let command = text_value(tool.input.get("command"), &tool.name);
            emit(
                context,
                if tool.name == "Bash" { EventType::CommandStarted } else { EventType::ToolStarted },
                if tool.name == "Bash" { command } else { tool.name.clone() },
                json!({
                    "toolUseId": if tool_use_id.is_empty() { Value::Null } else { json!(tool_use_id) },
                    "name": tool.name,
                    "input": tool.input,
                }),
            )
            .await?;
        }
        return Ok(());
    }
    if record_type == Some("user") {
        let content = object_field(record.get("message"))
            .map(|message| array_field(message.get("content")))
            .unwrap_or(&[]);
        let result = object_field(record.get("tool_use_result"));
        for block in content.iter().filter_map(Value::as_object) {
            if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                continue;
            }
            let tool_use_id = text_value(block.get("tool_use_id"), "");
            let tool = correlator.tools.get(&tool_use_id);
            let name = tool.map_or("Claude tool", |tool| tool.name.as_str());
            let input = tool.map(|tool| &tool.input);
            let is_error = block.get("is_error").and_then(Value::as_bool) == Some(true);
            if name == "Bash" {
                let stdout = text_value(result.and_then(|result| result.get("stdout")), "");
                let stderr = text_value(result.and_then(|result| result.get("stderr")), "");
                let joined = [stdout, stderr]
                    .into_iter()
                    .filter(|part| !part.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                let output = truncate_output(&joined, OUTPUT_UNITS);
                if !output.is_empty() {
                    emit(
                        context,
                        EventType::CommandOutput,
                        "Claude command output.",
                        json!({"toolUseId": tool_use_id, "output": output}),
                    )
                    .await?;
                }
                let command = input.map_or_else(
                    || "Claude command".to_owned(),
                    |input| text_value(input.get("command"), "Claude command"),
                );
                emit(
                    context,
                    EventType::CommandCompleted,
                    command,
                    json!({"toolUseId": tool_use_id, "isError": is_error}),
                )
                .await?;
            } else {
                if matches!(name, "Write" | "Edit" | "NotebookEdit") {
                    let result_path = result
                        .and_then(|result| text_value(result.get("filePath"), "").into())
                        .filter(|path: &String| !path.is_empty());
                    let input_path = input
                        .and_then(|input| text_value(input.get("file_path"), "").into())
                        .filter(|path: &String| !path.is_empty());
                    let notebook_path = input
                        .and_then(|input| text_value(input.get("notebook_path"), "").into())
                        .filter(|path: &String| !path.is_empty());
                    emit(
                        context,
                        EventType::FileChanged,
                        format!("{name} changed a file."),
                        json!({
                            "toolUseId": tool_use_id,
                            "path": result_path.or(input_path).or(notebook_path),
                        }),
                    )
                    .await?;
                }
                emit(
                    context,
                    EventType::ToolCompleted,
                    format!("{name} {}.", if is_error { "failed" } else { "completed" }),
                    json!({
                        "toolUseId": tool_use_id,
                        "name": name,
                        "isError": is_error,
                        "result": truncate_output(&text_value(block.get("content"), ""), OUTPUT_UNITS),
                    }),
                )
                .await?;
            }
            correlator.tools.remove(&tool_use_id);
        }
        return Ok(());
    }
    if record_type == Some("result") {
        emit(
            context,
            EventType::AssistantFinal,
            "Claude completed.",
            json!({
                "text": record.get("result").and_then(Value::as_str).unwrap_or(""),
                "usage": record.get("usage").filter(|usage| !usage.is_null()).cloned().unwrap_or_else(|| json!({})),
                "totalCostUsd": record.get("total_cost_usd").filter(|cost| !cost.is_null()).cloned().unwrap_or(Value::Null),
            }),
        )
        .await?;
    }
    Ok(())
}

async fn emit(
    context: &ProviderRunContext,
    event_type: EventType,
    summary: impl Into<String>,
    payload: Value,
) -> ProviderResult<()> {
    context
        .events
        .emit(ProviderEvent::new(
            event_type,
            summary,
            object_field(Some(&payload)).cloned().unwrap_or_default(),
        ))
        .await
}

fn array_field(value: Option<&Value>) -> &[Value] {
    value.and_then(Value::as_array).map_or(&[], Vec::as_slice)
}

fn object_field(value: Option<&Value>) -> Option<&Map<String, Value>> {
    value.and_then(Value::as_object)
}

fn text_value(value: Option<&Value>, fallback: &str) -> String {
    value.map_or_else(
        || fallback.to_owned(),
        |value| match value {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            Value::Bool(value) => value.to_string(),
            _ => fallback.to_owned(),
        },
    )
}

fn numeric_value(value: Option<&Value>, fallback: f64) -> f64 {
    value.and_then(Value::as_f64).unwrap_or(fallback)
}

fn optional_text(value: Option<&Value>) -> Option<&str> {
    value.and_then(Value::as_str)
}

fn nullable_field(value: Option<&Value>) -> Value {
    value.cloned().unwrap_or(Value::Null)
}

fn optional_nullable(record: &Map<String, Value>, primary: &str, secondary: &str) -> Value {
    record
        .get(primary)
        .or_else(|| record.get(secondary))
        .cloned()
        .unwrap_or(Value::Null)
}

fn truthy_flag(value: Option<&Value>) -> bool {
    value.and_then(Value::as_bool).unwrap_or(false)
}

fn truncate_output(value: &str, limit: usize) -> String {
    if value.encode_utf16().count() <= limit {
        value.to_owned()
    } else {
        format!("{}\n[output truncated]", truncate_utf16(value, limit))
    }
}

fn truncate_utf16(value: &str, limit: usize) -> String {
    String::from_utf16_lossy(&value.encode_utf16().take(limit).collect::<Vec<_>>())
}

#[cfg(test)]
mod tests;
