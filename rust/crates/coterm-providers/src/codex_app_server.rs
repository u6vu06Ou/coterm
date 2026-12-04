//! Codex `app-server --listen stdio://` JSON-RPC provider adapter.
//!
//! One initialized child is shared by concurrent runs. A single reader task
//! demultiplexes responses, notifications and server-initiated interaction
//! requests; pending requests and active turns are failed when the child exits.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use coterm_core::{
    EventType, ProviderAdapter, ProviderError, ProviderErrorCode, ProviderEvent,
    ProviderInteractionBroker, ProviderPermissionPreset, ProviderResult, ProviderRunContext,
    ProviderRunResult, ProviderTokenUsage, ProviderUserInputAnswers,
};
use coterm_security::{NoConsoleWindow, safe_error_message, sanitized_child_environment};
use serde_json::{Map, Value, json};
use tokio::{
    io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::{Mutex as AsyncMutex, broadcast, mpsc, oneshot, watch},
    task::JoinHandle,
};
use url::Url;

use crate::{
    codex_profiles::{
        CodexHome, resolve_codex_auth_token, resolve_codex_base_url, resolve_codex_profile_spec,
    },
    executables::{CliName, resolve_cli_executable},
    profiles_config::{DEFAULT_AUTH_TOKEN, DEFAULT_PROXY_URL, ProfileTable},
};

const JSON_LINE_LIMIT: usize = 1_000_000;
const STDERR_RING_SIZE: usize = 50;
/// Upper bound for collecting any remaining stderr after the child is reaped,
/// so error trailers do not race a not-yet-scheduled reader task.
const STDERR_DRAIN_LIMIT: Duration = Duration::from_secs(1);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);
const CANCELLED: &str = "Codex run was cancelled.";
const EMPTY_FINAL_TEXT: &str = "Codex completed without a final text result.";

type ProxyResolver = dyn Fn() -> String + Send + Sync;
type ProfileResolver = dyn Fn() -> ProfileTable + Send + Sync;
type PendingResponses = HashMap<u64, oneshot::Sender<ProviderResult<Value>>>;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct CodexAppServerSecurityOptions {
    /// Force the thread to a read-only sandbox and disable human approvals.
    pub force_read_only: bool,
    /// Decline command/file approvals and fail user-input requests closed.
    pub deny_approval_requests: bool,
    /// Refuse non-loopback effective proxy URLs before spawning the child.
    pub require_loopback_proxy: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CodexRuntimePolicy {
    pub approval_policy: &'static str,
    pub sandbox: &'static str,
}

pub fn is_loopback_proxy_url(value: &str) -> bool {
    Url::parse(value).is_ok_and(|url| {
        url.scheme() == "http"
            && matches!(
                url.host_str(),
                Some("127.0.0.1" | "localhost" | "[::1]" | "::1")
            )
    })
}

pub fn codex_runtime_policy(
    permission_preset: ProviderPermissionPreset,
    security: CodexAppServerSecurityOptions,
) -> CodexRuntimePolicy {
    CodexRuntimePolicy {
        approval_policy: if security.force_read_only
            || permission_preset == ProviderPermissionPreset::Trusted
        {
            "never"
        } else {
            "on-request"
        },
        sandbox: if security.force_read_only {
            "read-only"
        } else {
            "workspace-write"
        },
    }
}

pub fn codex_user_input_response(answers: &ProviderUserInputAnswers) -> Value {
    json!({
        "answers": answers
            .iter()
            .map(|(id, values)| (id.clone(), json!({"answers": values})))
            .collect::<Map<_, _>>()
    })
}

pub fn build_codex_app_server_arguments(
    profile_id: &str,
    proxy_url: &str,
    custom_profiles: Option<&ProfileTable>,
) -> ProviderResult<Vec<String>> {
    build_codex_app_server_arguments_with(
        profile_id,
        proxy_url,
        custom_profiles,
        read_codex_config_profile,
    )
}

pub fn build_codex_app_server_arguments_with(
    profile_id: &str,
    proxy_url: &str,
    custom_profiles: Option<&ProfileTable>,
    load_config_profile: impl FnOnce(&str) -> Result<toml::Table, String>,
) -> ProviderResult<Vec<String>> {
    let mut args = vec![
        "app-server".to_owned(),
        "--listen".to_owned(),
        "stdio://".to_owned(),
    ];
    let spec = resolve_codex_profile_spec(profile_id, custom_profiles).map_err(protocol_error)?;
    let Some(spec) = spec else {
        return Ok(args);
    };
    if spec.home == CodexHome::Official {
        let name = spec
            .config_profile
            .as_deref()
            .ok_or_else(|| protocol_error("Invalid Codex config profile"))?;
        let config = load_config_profile(name).map_err(protocol_error)?;
        args.extend(codex_config_arguments(&config, "")?);
        return Ok(args);
    }
    let base_url = resolve_codex_base_url(profile_id, proxy_url, custom_profiles);
    let base_url = format!("{}/v1", base_url.trim_end_matches('/'));
    args.extend([
        "-c".to_owned(),
        format!("model_provider={}", json_string(&spec.provider)),
    ]);
    if let Some(model) = spec.model {
        args.extend(["-c".to_owned(), format!("model={}", json_string(&model))]);
    }
    if let Some(value) = spec.context_window {
        args.extend(["-c".to_owned(), format!("model_context_window={value}")]);
    }
    if let Some(value) = spec.max_output_tokens {
        args.extend(["-c".to_owned(), format!("model_max_output_tokens={value}")]);
    }
    if let Some(value) = spec.auto_compact_token_limit {
        args.extend([
            "-c".to_owned(),
            format!("model_auto_compact_token_limit={value}"),
        ]);
    }
    if let Some(scope) = spec.auto_compact_scope {
        args.extend([
            "-c".to_owned(),
            format!(
                "model_auto_compact_token_limit_scope={}",
                json_string(&scope)
            ),
        ]);
    }
    if let Some(effort) = spec.reasoning_effort {
        let effort = match effort {
            crate::profiles_config::ReasoningEffort::Low => "low",
            crate::profiles_config::ReasoningEffort::High => "high",
            crate::profiles_config::ReasoningEffort::Max => "max",
        };
        args.extend([
            "-c".to_owned(),
            format!("model_reasoning_effort={}", json_string(effort)),
        ]);
    }
    if let Some(name) = spec.provider_name {
        args.extend([
            "-c".to_owned(),
            format!(
                "model_providers.{}.name={}",
                spec.provider,
                json_string(&name)
            ),
        ]);
    }
    for value in [
        format!(
            "model_providers.{}.base_url={}",
            spec.provider,
            json_string(&base_url)
        ),
        format!(
            "model_providers.{}.env_key={}",
            spec.provider,
            json_string(&spec.env_key)
        ),
        format!("model_providers.{}.wire_api=\"responses\"", spec.provider),
    ] {
        args.extend(["-c".to_owned(), value]);
    }
    Ok(args)
}

pub fn codex_config_arguments(config: &toml::Table, prefix: &str) -> ProviderResult<Vec<String>> {
    let mut args = Vec::new();
    for (key, value) in config {
        let quoted = json_string(key);
        let name = if prefix.is_empty() {
            quoted
        } else {
            format!("{prefix}.{quoted}")
        };
        if let toml::Value::Table(table) = value {
            args.extend(codex_config_arguments(table, &name)?);
        } else {
            args.extend([
                "-c".to_owned(),
                format!("{name}={}", encode_toml_value(value)?),
            ]);
        }
    }
    Ok(args)
}

fn encode_toml_value(value: &toml::Value) -> ProviderResult<String> {
    Ok(match value {
        toml::Value::String(value) => json_string(value),
        toml::Value::Integer(value) => value.to_string(),
        toml::Value::Float(value) if value.is_finite() => value.to_string(),
        toml::Value::Float(_) => "null".to_owned(),
        toml::Value::Boolean(value) => value.to_string(),
        toml::Value::Datetime(value) => json_string(&value.to_string()),
        toml::Value::Array(values) => format!(
            "[{}]",
            values
                .iter()
                .map(encode_toml_value)
                .collect::<ProviderResult<Vec<_>>>()?
                .join(", ")
        ),
        toml::Value::Table(values) => {
            let entries = values
                .iter()
                .map(|(key, value)| {
                    Ok(format!(
                        "{} = {}",
                        json_string(key),
                        encode_toml_value(value)?
                    ))
                })
                .collect::<ProviderResult<Vec<_>>>()?;
            format!("{{{}}}", entries.join(", "))
        }
    })
}

fn read_codex_config_profile(name: &str) -> Result<toml::Table, String> {
    let bytes = name.as_bytes();
    if !(1..=64).contains(&bytes.len())
        || !bytes[0].is_ascii_lowercase()
        || !bytes[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-')
        })
    {
        return Err("Invalid Codex config profile".to_owned());
    }
    let path = home_directory()
        .join(".codex")
        .join(format!("{name}.config.toml"));
    let source = std::fs::read_to_string(&path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            if name == "codex-team" {
                "Codex Team 設定檔不存在，請重開 Coterm 讓它自動產生".to_owned()
            } else {
                format!("Codex 設定檔 ~/.codex/{name}.config.toml 不存在，請確認檔案是否存在。")
            }
        } else {
            safe_error_message(error)
        }
    })?;
    toml::from_str(&source).map_err(safe_error_message)
}

fn home_directory() -> PathBuf {
    if cfg!(windows) {
        std::env::var_os("USERPROFILE")
            .or_else(|| std::env::var_os("HOME"))
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    }
}

pub fn codex_app_server_environment(
    profile_id: &str,
    source: impl IntoIterator<Item = (String, String)>,
    custom_profiles: Option<&ProfileTable>,
) -> ProviderResult<BTreeMap<String, String>> {
    let source = source.into_iter().collect::<BTreeMap<_, _>>();
    if profile_id == "codex-official" {
        return Ok(source);
    }
    let spec = resolve_codex_profile_spec(profile_id, custom_profiles).map_err(protocol_error)?;
    if spec
        .as_ref()
        .is_some_and(|spec| spec.home == CodexHome::Official)
    {
        let mut environment = source;
        environment.insert(
            "CODEX_HOME".to_owned(),
            home_directory()
                .join(".codex")
                .to_string_lossy()
                .into_owned(),
        );
        return Ok(environment);
    }
    let mut environment = sanitized_child_environment(source);
    let Some(spec) = spec else {
        environment.insert(
            "GLM_API_KEY".to_owned(),
            resolve_codex_auth_token(profile_id, None, custom_profiles, DEFAULT_AUTH_TOKEN),
        );
        return Ok(environment);
    };
    let token =
        resolve_codex_auth_token(profile_id, Some(&spec), custom_profiles, DEFAULT_AUTH_TOKEN);
    environment.insert(spec.env_key, token);
    Ok(environment)
}

pub fn codex_compaction_event(
    profile_id: &str,
    thread_id: &str,
    params: &Map<String, Value>,
    compacted_at: Option<&str>,
) -> ProviderEvent {
    let fallback = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
    ProviderEvent::new(
        EventType::Warning,
        "Codex compacted the context window.",
        record(json!({
            "provider": profile_id,
            "nativeSessionId": thread_id,
            "compactedAt": params
                .get("compactedAt")
                .map(text_value)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| compacted_at.unwrap_or(&fallback).to_owned()),
            "reason": params.get("reason").map(text_value).filter(|value| !value.is_empty()),
            "tokenUsageBefore": params.get("tokenUsageBefore").cloned().unwrap_or(Value::Null),
            "tokenUsageAfter": params.get("tokenUsageAfter").cloned().unwrap_or(Value::Null),
            "summaryAvailable": false,
        })),
    )
}

pub fn classify_codex_error(message: impl std::fmt::Display) -> ProviderError {
    let safe = safe_error_message(message);
    let lower = safe.to_lowercase();
    if [
        "usage limit",
        "quota",
        "purchase more credits",
        "insufficient credits",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
    {
        return ProviderError::new(ProviderErrorCode::QuotaExceeded, safe);
    }
    if ["429", "rate limit", "too many requests"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return ProviderError::new(ProviderErrorCode::RateLimited, safe).retryable(true);
    }
    if ["502", "503", "network", "connect", "timeout"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return ProviderError::new(ProviderErrorCode::Network, safe).retryable(true);
    }
    if ["auth", "login", "unauthorized"]
        .iter()
        .any(|needle| lower.contains(needle))
    {
        return ProviderError::new(ProviderErrorCode::AuthExpired, safe);
    }
    ProviderError::new(ProviderErrorCode::Protocol, safe)
}

pub struct CodexAppServer {
    approvals: Arc<dyn ProviderInteractionBroker>,
    profile_id: String,
    get_proxy_url: Arc<ProxyResolver>,
    get_custom_profiles: Arc<ProfileResolver>,
    security: CodexAppServerSecurityOptions,
    executable: Option<PathBuf>,
    #[cfg(test)]
    test_executable_prefix_args: Vec<String>,
    #[cfg(test)]
    test_executable_environment: BTreeMap<String, String>,
    request_timeout: Duration,
    next_request_id: AtomicU64,
    starting: AsyncMutex<()>,
    process: AsyncMutex<Option<Arc<ProcessHandle>>>,
}

impl CodexAppServer {
    pub fn new(
        profile_id: impl Into<String>,
        approvals: Arc<dyn ProviderInteractionBroker>,
    ) -> Self {
        Self {
            approvals,
            profile_id: profile_id.into(),
            get_proxy_url: Arc::new(|| DEFAULT_PROXY_URL.to_owned()),
            get_custom_profiles: Arc::new(ProfileTable::new),
            security: CodexAppServerSecurityOptions::default(),
            executable: None,
            #[cfg(test)]
            test_executable_prefix_args: Vec::new(),
            #[cfg(test)]
            test_executable_environment: BTreeMap::new(),
            request_timeout: REQUEST_TIMEOUT,
            next_request_id: AtomicU64::new(0),
            starting: AsyncMutex::new(()),
            process: AsyncMutex::new(None),
        }
    }

    pub fn with_profile_resolvers(
        mut self,
        get_proxy_url: impl Fn() -> String + Send + Sync + 'static,
        get_custom_profiles: impl Fn() -> ProfileTable + Send + Sync + 'static,
    ) -> Self {
        self.get_proxy_url = Arc::new(get_proxy_url);
        self.get_custom_profiles = Arc::new(get_custom_profiles);
        self
    }

    pub fn with_security(mut self, security: CodexAppServerSecurityOptions) -> Self {
        self.security = security;
        self
    }

    /// Override executable discovery for hermetic subprocess tests.
    pub fn with_executable(mut self, executable: impl Into<PathBuf>) -> Self {
        self.executable = Some(executable.into());
        self
    }

    #[cfg(test)]
    fn with_test_executable_launch(
        mut self,
        prefix_args: Vec<String>,
        environment: BTreeMap<String, String>,
    ) -> Self {
        self.test_executable_prefix_args = prefix_args;
        self.test_executable_environment = environment;
        self
    }

    #[cfg(test)]
    fn with_request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    fn executable(&self) -> PathBuf {
        self.executable
            .clone()
            .unwrap_or_else(|| resolve_cli_executable(CliName::Codex))
    }

    async fn ensure_started(&self) -> ProviderResult<Arc<ProcessHandle>> {
        let _starting = self.starting.lock().await;
        if let Some(process) = self.process.lock().await.clone()
            && process.closed.borrow().is_none()
        {
            return Ok(process);
        }

        let profiles = (self.get_custom_profiles)();
        let args = build_codex_app_server_arguments(
            &self.profile_id,
            &(self.get_proxy_url)(),
            Some(&profiles),
        )?;
        let environment =
            codex_app_server_environment(&self.profile_id, std::env::vars(), Some(&profiles))?;
        let mut command = Command::new(self.executable()).no_console_window();
        #[cfg(test)]
        command.args(&self.test_executable_prefix_args);
        command
            .args(args)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(test)]
        command.envs(&self.test_executable_environment);
        let child = command.spawn().map_err(|error| {
            ProviderError::new(
                ProviderErrorCode::NotInstalled,
                format!(
                    "Codex app-server could not be started: {}",
                    safe_error_message(error)
                ),
            )
        })?;
        let process =
            ProcessHandle::spawn(child, Arc::clone(&self.approvals), self.security).await?;
        let mut startup = StartupGuard(Some(Arc::clone(&process)));
        let initialized = self
            .request_on(
                &process,
                "initialize",
                json!({
                    "clientInfo": {"name": "ai-terminal", "title": "Coterm", "version": "1.0.0"},
                    "capabilities": {
                        "experimentalApi": true,
                        "requestAttestation": false,
                        "optOutNotificationMethods": ["item/agentMessage/delta"]
                    }
                }),
            )
            .await;
        if let Err(error) = initialized {
            process.shutdown().await;
            process.wait_for_stderr(STDERR_DRAIN_LIMIT).await;
            let stderr = process.stderr_tail();
            let suffix = if stderr.is_empty() {
                String::new()
            } else {
                format!(
                    "\nCodex stderr (last {} lines):\n{stderr}",
                    stderr.lines().count()
                )
            };
            return Err(protocol_error(safe_error_message(format!(
                "{}{suffix}",
                error.message
            ))));
        }
        process.notify(json!({"method": "initialized"}))?;
        *self.process.lock().await = Some(Arc::clone(&process));
        startup.0 = None;
        Ok(process)
    }

    async fn request_on(
        &self,
        process: &Arc<ProcessHandle>,
        method: &str,
        params: Value,
    ) -> ProviderResult<Value> {
        let id = self.next_request_id.fetch_add(1, Ordering::SeqCst) + 1;
        let (sender, receiver) = oneshot::channel();
        lock(&process.pending).insert(id, sender);
        if process
            .outbound
            .send(Outbound::Message(
                json!({"id": id, "method": method, "params": params}),
            ))
            .is_err()
        {
            lock(&process.pending).remove(&id);
            return Err(process
                .closed
                .borrow()
                .clone()
                .unwrap_or_else(|| protocol_error("Codex app-server is offline.")));
        }
        match tokio::time::timeout(self.request_timeout, receiver).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => {
                lock(&process.pending).remove(&id);
                Err(process
                    .closed
                    .borrow()
                    .clone()
                    .unwrap_or_else(|| protocol_error("Codex app-server is offline.")))
            }
            Err(_) => {
                lock(&process.pending).remove(&id);
                Err(ProviderError::new(
                    ProviderErrorCode::Protocol,
                    format!("Codex app-server timed out while handling {method}."),
                )
                .retryable(true))
            }
        }
    }

    async fn ensure_thread(
        &self,
        process: &Arc<ProcessHandle>,
        context: &ProviderRunContext,
    ) -> ProviderResult<String> {
        let policy = codex_runtime_policy(context.permission_preset, self.security);
        let workspace = context.workspace_path.to_string_lossy();
        let (method, params) = if let Some(native_session_id) = &context.native_session_id {
            (
                "thread/resume",
                json!({
                    "threadId": native_session_id,
                    "cwd": workspace,
                    "runtimeWorkspaceRoots": [workspace],
                    "approvalPolicy": policy.approval_policy,
                    "sandbox": policy.sandbox,
                    "excludeTurns": true,
                }),
            )
        } else {
            (
                "thread/start",
                json!({
                    "cwd": workspace,
                    "runtimeWorkspaceRoots": [workspace],
                    "approvalPolicy": policy.approval_policy,
                    "sandbox": policy.sandbox,
                    "threadSource": "user",
                }),
            )
        };
        let response = self.request_on(process, method, params).await?;
        response
            .pointer("/thread/id")
            .map(text_value)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| protocol_error("Codex app-server did not return a thread ID."))
    }

    async fn wait_for_turn(
        &self,
        process: &Arc<ProcessHandle>,
        context: &ProviderRunContext,
        thread_id: &str,
        turn_id: &str,
        notifications: &mut broadcast::Receiver<Value>,
        turn_errors: &mut broadcast::Receiver<TurnError>,
    ) -> ProviderResult<TurnOutcome> {
        let key = (thread_id.to_owned(), turn_id.to_owned());
        lock(&process.active_turns).insert(key.clone());
        let _active = ActiveTurnGuard {
            process: Arc::clone(process),
            key,
        };
        let mut closed = process.closed.subscribe();
        let mut outcome = TurnOutcome::default();
        loop {
            tokio::select! {
                changed = closed.changed() => {
                    let _ = changed;
                    return Err(closed.borrow().clone().unwrap_or_else(|| protocol_error("Codex app-server exited.")));
                }
                () = context.cancellation.cancelled() => {
                    let id = self.next_request_id.fetch_add(1, Ordering::SeqCst) + 1;
                    let _ = process.notify(json!({
                        "id": id,
                        "method": "turn/interrupt",
                        "params": {"threadId": thread_id, "turnId": turn_id},
                    }));
                    return Err(cancelled());
                }
                error = turn_errors.recv() => {
                    match error {
                        Ok(error) if error.matches(thread_id, turn_id) => return Err(error.error),
                        Ok(_) => {}
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            return Err(protocol_error("Codex turn error stream lagged."));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(process.closed.borrow().clone().unwrap_or_else(|| protocol_error("Codex app-server exited.")));
                        }
                    }
                }
                message = notifications.recv() => {
                    let message = match message {
                        Ok(message) => message,
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            return Err(protocol_error("Codex notification stream lagged."));
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            return Err(process.closed.borrow().clone().unwrap_or_else(|| protocol_error("Codex app-server exited.")));
                        }
                    };
                    if process.closed.borrow().is_some() {
                        return Err(process.closed.borrow().clone().expect("checked close error"));
                    }
                    if handle_run_notification(
                        &self.profile_id,
                        context,
                        thread_id,
                        turn_id,
                        &message,
                        &mut outcome,
                    ).await? {
                        return Ok(outcome);
                    }
                }
            }
        }
    }
}

#[async_trait]
impl ProviderAdapter for CodexAppServer {
    fn profiles(&self) -> Vec<String> {
        vec![self.profile_id.clone()]
    }

    async fn run(&self, context: ProviderRunContext) -> ProviderResult<ProviderRunResult> {
        if context.cancellation.is_cancelled() {
            return Err(cancelled());
        }
        if self.security.require_loopback_proxy {
            let profiles = (self.get_custom_profiles)();
            let base_url =
                resolve_codex_base_url(&self.profile_id, &(self.get_proxy_url)(), Some(&profiles));
            if !is_loopback_proxy_url(&base_url) {
                return Err(protocol_error(
                    "Codex reviewer requires an explicit loopback proxy URL.",
                ));
            }
        }
        let process = race_abort(self.ensure_started(), &context.cancellation).await?;
        let thread_id = race_abort(
            self.ensure_thread(&process, &context),
            &context.cancellation,
        )
        .await?;
        race_abort(
            context.events.emit(ProviderEvent::new(
                EventType::AssistantProgress,
                "Codex session initialized.",
                record(json!({"sessionId": thread_id, "sessionOnly": true})),
            )),
            &context.cancellation,
        )
        .await?;

        let mut notifications = process.notifications.subscribe();
        let mut turn_errors = process.turn_errors.subscribe();
        let (image_paths, document_paths): (Vec<_>, Vec<_>) = context
            .attachment_paths
            .iter()
            .cloned()
            .partition(|path| is_image_path(path));
        let prompt = if document_paths.is_empty() {
            context.prompt.clone()
        } else {
            format!(
                "{}\n\nLocal attachments available to inspect:\n{}",
                context.prompt,
                document_paths
                    .iter()
                    .map(|path| format!("- {path}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            )
        };
        let mut roots = vec![context.workspace_path.to_string_lossy().into_owned()];
        for path in &context.attachment_paths {
            let directory = dirname(path);
            if !roots.contains(&directory) {
                roots.push(directory);
            }
        }
        let mut input = vec![json!({"type": "text", "text": prompt, "text_elements": []})];
        input.extend(
            image_paths
                .into_iter()
                .map(|path| json!({"type": "localImage", "path": path})),
        );
        let response = race_abort(
            self.request_on(
                &process,
                "turn/start",
                json!({
                    "threadId": thread_id,
                    "input": input,
                    "cwd": context.workspace_path.to_string_lossy(),
                    "runtimeWorkspaceRoots": roots,
                    "approvalPolicy": codex_runtime_policy(
                        context.permission_preset,
                        self.security,
                    ).approval_policy,
                    "effort": "medium",
                    "summary": "concise",
                }),
            ),
            &context.cancellation,
        )
        .await?;
        let turn_id = response
            .pointer("/turn/id")
            .map(text_value)
            .filter(|id| !id.is_empty())
            .ok_or_else(|| protocol_error("Codex app-server did not return a turn ID."))?;
        let outcome = self
            .wait_for_turn(
                &process,
                &context,
                &thread_id,
                &turn_id,
                &mut notifications,
                &mut turn_errors,
            )
            .await?;
        Ok(ProviderRunResult {
            native_session_id: Some(thread_id),
            final_text: if outcome.final_text.is_empty() {
                EMPTY_FINAL_TEXT.to_owned()
            } else {
                outcome.final_text
            },
            token_usage: outcome.token_usage,
        })
    }

    async fn dispose(&self) {
        let _starting = self.starting.lock().await;
        if let Some(process) = self.process.lock().await.take() {
            process.shutdown().await;
        }
    }
}

#[derive(Default)]
struct TurnOutcome {
    final_text: String,
    token_usage: Option<ProviderTokenUsage>,
}

async fn handle_run_notification(
    profile_id: &str,
    context: &ProviderRunContext,
    thread_id: &str,
    turn_id: &str,
    message: &Value,
    outcome: &mut TurnOutcome,
) -> ProviderResult<bool> {
    let Some(method) = message.get("method").and_then(Value::as_str) else {
        return Ok(false);
    };
    let params = object(message.get("params"));
    if params.get("threadId").and_then(Value::as_str) != Some(thread_id) {
        return Ok(false);
    }
    if method == "turn/completed" {
        let turn = object(params.get("turn"));
        if turn.get("id").and_then(Value::as_str) != Some(turn_id) {
            return Ok(false);
        }
        if turn.get("status").map(text_value).as_deref() == Some("failed") {
            let message = object(turn.get("error"))
                .get("message")
                .map(text_value)
                .filter(|message| !message.is_empty())
                .unwrap_or_else(|| "Codex failed.".to_owned());
            return Err(classify_codex_error(message));
        }
        return Ok(true);
    }
    if params
        .get("turnId")
        .is_some_and(|id| js_truthy(id) && id.as_str() != Some(turn_id))
    {
        return Ok(false);
    }
    let event = match method {
        "turn/plan/updated" => Some(ProviderEvent::new(
            EventType::PlanUpdated,
            "Codex updated the plan.",
            record(json!({
                "explanation": params.get("explanation").cloned().unwrap_or(Value::Null),
                "plan": nullish(params.get("plan"), json!([])),
            })),
        )),
        "thread/tokenUsage/updated" => {
            let usage = object(params.get("tokenUsage"));
            let total = object(usage.get("total"));
            outcome.token_usage = Some(ProviderTokenUsage {
                input: total.get("inputTokens").map(numeric_value).unwrap_or(0.0),
                output: total.get("outputTokens").map(numeric_value).unwrap_or(0.0),
                context_window: Some(
                    usage
                        .get("modelContextWindow")
                        .map(numeric_value)
                        .unwrap_or(0.0),
                ),
            });
            None
        }
        "item/started" | "item/completed" => {
            normalize_codex_item(object(params.get("item")), method == "item/completed")
        }
        "thread/compacted" => Some(codex_compaction_event(profile_id, thread_id, params, None)),
        "approval/requested" => Some(ProviderEvent::new(
            EventType::ApprovalRequested,
            if params.get("approvalKind").map(text_value).as_deref() == Some("command") {
                params
                    .get("command")
                    .map(text_value)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "Codex requests command approval.".to_owned())
            } else {
                params
                    .get("reason")
                    .map(text_value)
                    .filter(|value| !value.is_empty())
                    .unwrap_or_else(|| "Codex requests file change approval.".to_owned())
            },
            params.clone(),
        )),
        "approval/resolved" => {
            let accepted = matches!(
                params.get("decision").map(text_value).as_deref(),
                Some("accept" | "acceptForSession")
            );
            Some(ProviderEvent::new(
                EventType::ApprovalResolved,
                if accepted {
                    "Codex approval granted."
                } else {
                    "Codex approval declined."
                },
                params.clone(),
            ))
        }
        "user_input/requested" => Some(ProviderEvent::new(
            EventType::UserInputRequested,
            "Codex needs your input.",
            params.clone(),
        )),
        "user_input/resolved" => Some(ProviderEvent::new(
            EventType::UserInputResolved,
            "Codex received your input.",
            params.clone(),
        )),
        "warning" | "guardianWarning" | "configWarning" => Some(ProviderEvent::new(
            EventType::Warning,
            params
                .get("message")
                .map(text_value)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Codex warning".to_owned()),
            params.clone(),
        )),
        "error" => Some(ProviderEvent::new(
            EventType::Error,
            params
                .get("message")
                .map(text_value)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Codex error".to_owned()),
            params.clone(),
        )),
        _ => None,
    };
    if let Some(event) = event {
        if event.event_type == EventType::AssistantFinal {
            outcome.final_text = event
                .payload
                .as_ref()
                .and_then(|payload| payload.get("text"))
                .map(text_value)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| outcome.final_text.clone());
        }
        context.events.emit(event).await?;
    }
    Ok(false)
}

pub fn normalize_codex_item(item: &Map<String, Value>, completed: bool) -> Option<ProviderEvent> {
    let item_type = item.get("type")?.as_str()?;
    let event = match item_type {
        "agentMessage" if completed => ProviderEvent::new(
            if item.get("phase").and_then(Value::as_str) == Some("final_answer") {
                EventType::AssistantFinal
            } else {
                EventType::AssistantProgress
            },
            if item.get("phase").and_then(Value::as_str) == Some("final_answer") {
                "Codex completed."
            } else {
                "Codex update."
            },
            record(json!({
                "text": nullish(item.get("text"), json!("")),
                "phase": item.get("phase").cloned().unwrap_or(Value::Null),
            })),
        ),
        "reasoning" if completed => ProviderEvent::new(
            EventType::ReasoningSummary,
            "Codex reasoning summary.",
            record(json!({
                "summary": nullish(item.get("summary"), json!([])),
                "content": nullish(item.get("content"), json!([])),
            })),
        ),
        "plan" if completed => ProviderEvent::new(
            EventType::PlanUpdated,
            "Codex plan.",
            record(json!({"text": nullish(item.get("text"), json!(""))})),
        ),
        "commandExecution" => ProviderEvent::new(
            if completed {
                EventType::CommandCompleted
            } else {
                EventType::CommandStarted
            },
            item.get("command")
                .map(text_value)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Command".to_owned()),
            item.clone(),
        ),
        "fileChange" if completed => {
            ProviderEvent::new(EventType::FileChanged, "Codex changed files.", item.clone())
        }
        "mcpToolCall" | "dynamicToolCall" => ProviderEvent::new(
            if completed {
                EventType::ToolCompleted
            } else {
                EventType::ToolStarted
            },
            item.get("tool")
                .map(text_value)
                .filter(|value| !value.is_empty())
                .unwrap_or_else(|| "Tool".to_owned()),
            item.clone(),
        ),
        "imageView" | "imageGeneration" if completed => ProviderEvent::new(
            EventType::ArtifactCreated,
            "Codex image artifact.",
            item.clone(),
        ),
        _ => return None,
    };
    Some(event)
}

struct StartupGuard(Option<Arc<ProcessHandle>>);

impl Drop for StartupGuard {
    fn drop(&mut self) {
        if let Some(process) = &self.0 {
            let _ = process.outbound.send(Outbound::Shutdown);
        }
    }
}

struct ActiveTurnGuard {
    process: Arc<ProcessHandle>,
    key: (String, String),
}

impl Drop for ActiveTurnGuard {
    fn drop(&mut self) {
        lock(&self.process.active_turns).remove(&self.key);
    }
}

#[derive(Clone)]
struct TurnError {
    thread_id: String,
    turn_id: String,
    error: ProviderError,
}

impl TurnError {
    fn matches(&self, thread_id: &str, turn_id: &str) -> bool {
        self.thread_id == thread_id && self.turn_id == turn_id
    }
}

enum Outbound {
    Message(Value),
    Shutdown,
}

struct ProcessHandle {
    outbound: mpsc::UnboundedSender<Outbound>,
    notifications: broadcast::Sender<Value>,
    turn_errors: broadcast::Sender<TurnError>,
    active_turns: Mutex<HashSet<(String, String)>>,
    pending: Arc<Mutex<PendingResponses>>,
    closed: watch::Sender<Option<ProviderError>>,
    stderr: Arc<Mutex<VecDeque<String>>>,
    stderr_done: watch::Receiver<bool>,
    join: AsyncMutex<Option<JoinHandle<()>>>,
}

impl ProcessHandle {
    async fn spawn(
        mut child: Child,
        approvals: Arc<dyn ProviderInteractionBroker>,
        security: CodexAppServerSecurityOptions,
    ) -> ProviderResult<Arc<Self>> {
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| protocol_error("Codex app-server stdin is unavailable."))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| protocol_error("Codex app-server stdout is unavailable."))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| protocol_error("Codex app-server stderr is unavailable."))?;
        let (outbound, receiver) = mpsc::unbounded_channel();
        let (notifications, _) = broadcast::channel(256);
        let (turn_errors, _) = broadcast::channel(64);
        let (closed, _) = watch::channel(None);
        let pending = Arc::new(Mutex::new(PendingResponses::new()));
        let stderr_lines = Arc::new(Mutex::new(VecDeque::new()));
        let (stderr_done, stderr_done_rx) = watch::channel(false);
        let process = Arc::new(Self {
            outbound,
            notifications,
            turn_errors,
            active_turns: Mutex::new(HashSet::new()),
            pending,
            closed,
            stderr: stderr_lines,
            stderr_done: stderr_done_rx,
            join: AsyncMutex::new(None),
        });
        let stderr_task = tokio::spawn(capture_stderr(
            stderr,
            Arc::clone(&process.stderr),
            stderr_done,
        ));
        let join = tokio::spawn(process_actor(
            Arc::clone(&process),
            child,
            stdin,
            BufReader::new(stdout),
            receiver,
            approvals,
            security,
            stderr_task,
        ));
        *process.join.lock().await = Some(join);
        Ok(process)
    }

    fn notify(&self, message: Value) -> ProviderResult<()> {
        self.outbound
            .send(Outbound::Message(message))
            .map_err(|_| protocol_error("Codex app-server is offline."))
    }

    async fn shutdown(&self) {
        let _ = self.outbound.send(Outbound::Shutdown);
        if let Some(join) = self.join.lock().await.take() {
            let _ = join.await;
        }
    }

    /// Wait, bounded, for the stderr reader task to report EOF. `shutdown`
    /// already awaits it once the actor finishes, so this normally returns
    /// immediately; the bound only covers a reader that never signals.
    async fn wait_for_stderr(&self, limit: Duration) {
        let mut done = self.stderr_done.clone();
        let _ = tokio::time::timeout(limit, async {
            while !*done.borrow_and_update() {
                if done.changed().await.is_err() {
                    break;
                }
            }
        })
        .await;
    }

    fn stderr_tail(&self) -> String {
        lock(&self.stderr)
            .iter()
            .cloned()
            .collect::<Vec<_>>()
            .join("")
    }
}

#[allow(clippy::too_many_arguments)]
async fn process_actor(
    process: Arc<ProcessHandle>,
    mut child: Child,
    mut stdin: ChildStdin,
    mut stdout: BufReader<ChildStdout>,
    mut outbound: mpsc::UnboundedReceiver<Outbound>,
    approvals: Arc<dyn ProviderInteractionBroker>,
    security: CodexAppServerSecurityOptions,
    stderr_task: JoinHandle<()>,
) {
    let mut close_error = protocol_error("Codex app-server exited.");
    loop {
        tokio::select! {
            command = outbound.recv() => {
                match command {
                    Some(Outbound::Message(message)) => {
                        if write_message(&mut stdin, &message).await.is_err() {
                            close_error = protocol_error("Codex app-server crashed.");
                            break;
                        }
                    }
                    Some(Outbound::Shutdown) | None => {
                        // Fire-and-forget writes (e.g. `turn/interrupt` from a
                        // cancelled turn) may still be queued; flush them before
                        // the child is killed so they are not lost.
                        // Bounded: a hung child that stopped reading stdin must
                        // not block shutdown; the kill below proceeds regardless.
                        let _ = tokio::time::timeout(Duration::from_secs(1), async {
                            while let Ok(pending) = outbound.try_recv() {
                                let Outbound::Message(message) = pending else {
                                    continue;
                                };
                                if write_message(&mut stdin, &message).await.is_err() {
                                    break;
                                }
                            }
                        })
                        .await;
                        close_error = ProviderError::new(
                            ProviderErrorCode::Cancelled,
                            "Codex app-server stopped.",
                        );
                        break;
                    }
                }
            }
            status = child.wait() => {
                if status.is_err() {
                    close_error = protocol_error("Codex app-server crashed.");
                }
                break;
            }
            line = read_protocol_line(&mut stdout) => {
                match line {
                    Ok(Some(line)) => {
                        let Ok(message) = serde_json::from_slice::<Value>(&line) else {
                            continue; // Non-protocol stdout is intentionally ignored.
                        };
                        if !message.is_object() {
                            continue;
                        }
                        if message.get("id").is_some() && message.get("method").is_some() {
                            tokio::spawn(handle_server_request(
                                Arc::clone(&process),
                                Arc::clone(&approvals),
                                security,
                                message,
                            ));
                            continue;
                        }
                        if message.get("method").is_none()
                            && let Some(id) = response_id(&message)
                        {
                            let pending = lock(&process.pending).remove(&id);
                            if let Some(pending) = pending {
                                let result = if let Some(error) = message.get("error") {
                                    let message = error
                                        .get("message")
                                        .map(text_value)
                                        .filter(|value| !value.is_empty())
                                        .unwrap_or_else(|| "Codex error.".to_owned());
                                    Err(classify_codex_error(message))
                                } else {
                                    Ok(message.get("result").cloned().unwrap_or(Value::Null))
                                };
                                let _ = pending.send(result);
                            }
                            continue;
                        }
                        let _ = process.notifications.send(message);
                    }
                    Ok(None) => break,
                    Err(error) => {
                        close_error = error;
                        break;
                    }
                }
            }
        }
    }
    if child.try_wait().ok().flatten().is_none() {
        let _ = child.start_kill();
    }
    let _ = child.wait().await;
    let _ = stderr_task.await;
    for (_, pending) in lock(&process.pending).drain() {
        let _ = pending.send(Err(close_error.clone()));
    }
    process.closed.send_replace(Some(close_error));
}

async fn handle_server_request(
    process: Arc<ProcessHandle>,
    approvals: Arc<dyn ProviderInteractionBroker>,
    security: CodexAppServerSecurityOptions,
    message: Value,
) {
    let Some(id) = message.get("id").cloned() else {
        return;
    };
    let method = message
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let params = object(message.get("params")).clone();
    if method == "item/tool/requestUserInput" {
        if security.deny_approval_requests {
            let _ = process
                .notify(json!({"id": id, "result": codex_user_input_response(&BTreeMap::new())}));
            let thread_id = params.get("threadId").map(text_value).unwrap_or_default();
            let turn_id = params.get("turnId").map(text_value).unwrap_or_default();
            let (thread_id, turn_id) = if thread_id.is_empty() || turn_id.is_empty() {
                let active = lock(&process.active_turns);
                if active.len() == 1 {
                    active
                        .iter()
                        .next()
                        .cloned()
                        .unwrap_or((thread_id, turn_id))
                } else {
                    (thread_id, turn_id)
                }
            } else {
                (thread_id, turn_id)
            };
            let _ = process.turn_errors.send(TurnError {
                thread_id,
                turn_id,
                error: protocol_error("Codex reviewer requested user input."),
            });
            return;
        }
        let (request_id, answers) = approvals.request_input();
        broadcast_interaction(
            &process,
            "user_input/requested",
            &params,
            request_id.clone(),
            None,
            None,
        );
        let answers = answers.await.unwrap_or_default();
        broadcast_interaction(
            &process,
            "user_input/resolved",
            &params,
            request_id,
            None,
            None,
        );
        let _ = process.notify(json!({"id": id, "result": codex_user_input_response(&answers)}));
        return;
    }
    if !matches!(
        method,
        "item/commandExecution/requestApproval" | "item/fileChange/requestApproval"
    ) {
        let _ = process.notify(json!({"id": id, "result": {"decision": "decline"}}));
        return;
    }
    let approval_kind = if method.contains("commandExecution") {
        "command"
    } else {
        "fileChange"
    };
    if security.deny_approval_requests {
        broadcast_interaction(
            &process,
            "approval/resolved",
            &params,
            String::new(),
            Some(approval_kind),
            Some("decline"),
        );
        let _ = process.notify(json!({"id": id, "result": {"decision": "decline"}}));
        return;
    }
    let (request_id, decision) = approvals.request_approval();
    broadcast_interaction(
        &process,
        "approval/requested",
        &params,
        request_id.clone(),
        Some(approval_kind),
        None,
    );
    let decision = decision.await;
    let wire_decision = serde_json::to_value(decision).unwrap_or_else(|_| json!("decline"));
    broadcast_interaction(
        &process,
        "approval/resolved",
        &params,
        request_id,
        Some(approval_kind),
        wire_decision.as_str(),
    );
    let _ = process.notify(json!({"id": id, "result": {"decision": wire_decision}}));
}

fn broadcast_interaction(
    process: &ProcessHandle,
    method: &str,
    original: &Map<String, Value>,
    request_id: String,
    approval_kind: Option<&str>,
    decision: Option<&str>,
) {
    let mut params = original.clone();
    if !request_id.is_empty() {
        params.insert("requestId".to_owned(), json!(request_id));
    }
    if let Some(kind) = approval_kind {
        params.insert("approvalKind".to_owned(), json!(kind));
    }
    if let Some(decision) = decision {
        params.insert("decision".to_owned(), json!(decision));
    }
    let _ = process
        .notifications
        .send(json!({"method": method, "params": params}));
}

async fn write_message(stdin: &mut ChildStdin, message: &Value) -> Result<(), ()> {
    let encoded = serde_json::to_vec(message).map_err(|_| ())?;
    stdin.write_all(&encoded).await.map_err(|_| ())?;
    stdin.write_all(b"\n").await.map_err(|_| ())
}

async fn read_protocol_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
) -> ProviderResult<Option<Vec<u8>>> {
    let mut line = Vec::new();
    loop {
        let available = reader
            .fill_buf()
            .await
            .map_err(|_| protocol_error("Codex app-server output could not be read."))?;
        if available.is_empty() {
            return Ok((!line.is_empty()).then_some(line));
        }
        let length = available
            .iter()
            .position(|byte| *byte == b'\n')
            .map_or(available.len(), |index| index + 1);
        line.extend_from_slice(&available[..length]);
        reader.consume(length);
        if line.len() > JSON_LINE_LIMIT {
            return Err(protocol_error(
                "Codex app-server output exceeded its line limit.",
            ));
        }
        if line.ends_with(b"\n") {
            line.pop();
            if line.ends_with(b"\r") {
                line.pop();
            }
            return Ok(Some(line));
        }
    }
}

async fn capture_stderr(
    stderr: impl AsyncRead + Unpin,
    output: Arc<Mutex<VecDeque<String>>>,
    done: watch::Sender<bool>,
) {
    let mut reader = BufReader::new(stderr);
    let mut buffer = [0_u8; 4096];
    let mut carry = String::new();
    loop {
        let read = match reader.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => read,
        };
        carry.push_str(&String::from_utf8_lossy(&buffer[..read]));
        while let Some(index) = carry.find('\n') {
            let line = carry[..index].trim_end_matches('\r').to_owned();
            carry.drain(..=index);
            if !line.is_empty() {
                push_stderr(&output, line);
            }
        }
    }
    if !carry.trim_end_matches('\r').is_empty() {
        push_stderr(&output, carry.trim_end_matches('\r').to_owned());
    }
    done.send_replace(true);
}

fn push_stderr(output: &Mutex<VecDeque<String>>, line: String) {
    let mut output = lock(output);
    output.push_back(format!("{line}\n"));
    while output.len() > STDERR_RING_SIZE {
        output.pop_front();
    }
}

fn response_id(message: &Value) -> Option<u64> {
    let id = message.get("id")?;
    id.as_u64().or_else(|| id.as_str()?.parse().ok())
}

async fn race_abort<F, T>(
    future: F,
    cancellation: &tokio_util::sync::CancellationToken,
) -> ProviderResult<T>
where
    F: std::future::Future<Output = ProviderResult<T>>,
{
    if cancellation.is_cancelled() {
        return Err(cancelled());
    }
    tokio::select! {
        result = future => result,
        () = cancellation.cancelled() => Err(cancelled()),
    }
}

fn is_image_path(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            matches!(
                extension.to_ascii_lowercase().as_str(),
                "png" | "jpg" | "jpeg" | "webp" | "gif"
            )
        })
}

fn dirname(path: &str) -> String {
    let path = Path::new(path);
    match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_string_lossy().into_owned(),
        Some(_) => ".".to_owned(),
        None => path.to_string_lossy().into_owned(),
    }
}

fn object(value: Option<&Value>) -> &Map<String, Value> {
    static EMPTY: std::sync::LazyLock<Map<String, Value>> = std::sync::LazyLock::new(Map::new);
    value.and_then(Value::as_object).unwrap_or(&EMPTY)
}

fn record(value: Value) -> Map<String, Value> {
    value.as_object().cloned().expect("JSON object literal")
}

fn text_value(value: &Value) -> String {
    match value {
        Value::String(value) => value.clone(),
        Value::Number(value) => value.to_string(),
        Value::Bool(value) => value.to_string(),
        _ => String::new(),
    }
}

fn nullish(value: Option<&Value>, fallback: Value) -> Value {
    match value {
        None | Some(Value::Null) => fallback,
        Some(value) => value.clone(),
    }
}

fn js_truthy(value: &Value) -> bool {
    match value {
        Value::Null | Value::Bool(false) => false,
        Value::String(value) => !value.is_empty(),
        Value::Number(value) => value.as_f64().is_some_and(|number| number != 0.0),
        Value::Array(_) | Value::Object(_) | Value::Bool(true) => true,
    }
}

fn numeric_value(value: &Value) -> f64 {
    value
        .as_f64()
        .filter(|value| value.is_finite())
        .unwrap_or(0.0)
}

fn json_string(value: &str) -> String {
    serde_json::to_string(value).expect("serializing a string cannot fail")
}

fn cancelled() -> ProviderError {
    ProviderError::new(ProviderErrorCode::Cancelled, CANCELLED)
}

fn protocol_error(message: impl Into<String>) -> ProviderError {
    ProviderError::new(ProviderErrorCode::Protocol, message)
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests;
