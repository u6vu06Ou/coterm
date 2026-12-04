//! Token-gated Agent API investigation, resources, and terminal control routes.
//!
//! Run/workflow/mail routes extend this dispatcher in later P5 slices. Absent
//! routes keep the same safe 404 instead of inventing placeholder successes.

mod agent_handoff;
mod agent_remote;
mod agent_terminal;
mod agent_wait;
mod agent_workflow;

pub use agent_handoff::{
    AgentHandoffError, AgentHandoffErrorCode, AgentHandoffRequest, AgentHandoffResult,
    AgentTerminalHandoff,
};
pub use agent_remote::{AgentRemoteError, AgentRemoteOperation, AgentRemoteOperations};

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use chrono::{SecondsFormat, Utc};
use coterm_browser::{BrowserActionTransport, browser_action_registry, find_browser_action};
use coterm_core::{
    AgentApiOrchestrator, AgentApiRuntime, LogCategory, LogEntryFilter, LogLevel, RingEntry,
    SessionWaitCoordinator, get_log_file_path, get_logger_health, get_process_memory,
    get_recent_log_entries,
};
use coterm_security::{redact_egress, redact_egress_value};
use serde_json::{Map, Value, json};
use tokio::{
    fs::File,
    io::{AsyncReadExt, AsyncSeekExt},
};
use url::Url;

use crate::{
    agent_browser::{BrowserAgentHost, BrowserRequestQuota},
    agent_rate_limit::{browser_limit, terminal_limit},
    mcp_server::{
        BrowserMcpHost, CotermMcpHost, MCP_BROWSER_CORE_ACTION_IDS, McpToolError,
        handle_coterm_mcp_http,
    },
    server::{WebOperationOutcome, WebOperations},
};

const DEFAULT_MAX_CHARS: i64 = 8_000;
const MAX_CHARS: i64 = 64_000;
const LOG_FILE_TAIL_BYTES: u64 = 256 * 1024;
/// Process-wide, insertion-ordered ownership set, matching the original module.
static AGENT_OWNED_TERMINAL_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
const LOG_SCHEMA_CATEGORIES: &[&str] = &[
    "app", "ipc", "web", "pty", "state", "provider", "storage", "run", "council", "security",
    "audit",
];
const LOG_SCHEMA_MSG_CODES: &[&str] = &[
    "app.bootstrap",
    "app.start.failed",
    "app.shutdown",
    "app.shutdown.deadline",
    "app.shutdown.cleanupFailed",
    "app.dailySummary.completed",
    "app.dailySummary.failed",
    "app.window.reopenFailed",
    "app.window.recreateFailed",
    "agentApi.tokenFile",
    "window.create",
    "window.hide",
    "process.unhandledRejection",
    "process.uncaughtException",
    "dockLayout.persist.failed",
    "pty.spawn.failed",
    "pty.exit.abnormal",
    "terminal.workspace.saved",
    "terminal.event.appended",
    "terminal.output.flush.failed",
    "logger.initialized",
    "ui.action",
];

pub type AgentStateResult = Result<Value, ()>;
pub type AgentStateProvider = Arc<dyn Fn() -> AgentStateResult + Send + Sync>;

/// Host-owned terminal display data. Raw scrollback still comes from the
/// terminal workspace operation; this provider only selects its representation.
pub trait AgentTerminalViews: Send + Sync + 'static {
    fn scrollback_mode(&self, terminal_id: &str) -> Option<&'static str>;
    fn screen_snapshot(&self, terminal_id: &str) -> Option<String>;
}

/// Provider-owned active profile and launch-command boundary. P6.1 supplies the
/// production implementation; the terminal route never invents a shell command.
pub trait AgentLaunchProvider: Send + Sync + 'static {
    fn supported_profiles(&self, settings: &Value) -> Vec<String>;
    fn build_command(
        &self,
        profile: &str,
        cwd: &str,
        task: Option<&str>,
        resume_session_id: Option<&str>,
        settings: &Value,
    ) -> Result<Option<String>, String>;
}

#[derive(Clone)]
pub struct AgentApiService {
    state: AgentStateProvider,
    operations: Option<Arc<dyn WebOperations>>,
    terminal_views: Option<Arc<dyn AgentTerminalViews>>,
    launch_provider: Option<Arc<dyn AgentLaunchProvider>>,
    session_wait: Option<Arc<SessionWaitCoordinator>>,
    terminal_handoff: Option<Arc<dyn AgentTerminalHandoff>>,
    workflow_repository: Option<Arc<Mutex<coterm_storage::Repository>>>,
    workflow_orchestrator: Option<Arc<AgentApiOrchestrator>>,
    workflow_unavailable: Arc<AtomicBool>,
    browser: Option<Arc<dyn BrowserAgentHost>>,
    remote: Option<Arc<dyn AgentRemoteOperations>>,
    request_browser_quota: Option<BrowserRequestQuota>,
}

impl AgentApiService {
    pub fn new(state: impl Fn() -> AgentStateResult + Send + Sync + 'static) -> Self {
        Self {
            state: Arc::new(state),
            operations: None,
            terminal_views: None,
            launch_provider: None,
            session_wait: None,
            terminal_handoff: None,
            workflow_repository: None,
            workflow_orchestrator: None,
            workflow_unavailable: Arc::new(AtomicBool::new(false)),
            browser: None,
            remote: None,
            request_browser_quota: None,
        }
    }

    pub fn with_operations(
        mut self,
        operations: Arc<dyn WebOperations>,
        terminal_views: Option<Arc<dyn AgentTerminalViews>>,
    ) -> Self {
        self.operations = Some(operations);
        self.terminal_views = terminal_views;
        self
    }

    pub fn with_browser(mut self, browser: Arc<dyn BrowserAgentHost>) -> Self {
        self.browser = Some(browser);
        self
    }

    pub(crate) fn browser_available(&self) -> bool {
        self.browser.is_some()
    }

    pub fn with_remote_operations(mut self, remote: Arc<dyn AgentRemoteOperations>) -> Self {
        self.remote = Some(remote);
        self
    }

    fn remote_operations(&self) -> Option<Arc<dyn AgentRemoteOperations>> {
        self.remote.clone()
    }

    pub fn with_launch_provider(mut self, provider: Arc<dyn AgentLaunchProvider>) -> Self {
        self.launch_provider = Some(provider);
        self
    }

    pub fn with_session_wait(mut self, coordinator: Arc<SessionWaitCoordinator>) -> Self {
        self.session_wait = Some(coordinator);
        self
    }

    pub fn with_terminal_handoff(mut self, handoff: Arc<dyn AgentTerminalHandoff>) -> Self {
        self.terminal_handoff = Some(handoff);
        self
    }

    pub(crate) fn handoff_available(&self) -> bool {
        self.terminal_handoff.is_some()
    }

    pub fn with_workflow_repository(
        mut self,
        repository: Arc<Mutex<coterm_storage::Repository>>,
    ) -> Self {
        self.workflow_repository = Some(repository);
        self
    }

    /// Compose the production orchestration boundary from the shared durable
    /// repository and native host runtime. Startup recovery runs before bind.
    pub fn with_workflow_runtime(
        self,
        repository: Arc<Mutex<coterm_storage::Repository>>,
        runtime: Arc<dyn AgentApiRuntime>,
    ) -> Self {
        self.with_workflow_orchestrator(Arc::new(AgentApiOrchestrator::new(repository, runtime)))
    }

    pub fn with_workflow_orchestrator(mut self, orchestrator: Arc<AgentApiOrchestrator>) -> Self {
        self.workflow_repository = Some(orchestrator.repository());
        self.workflow_orchestrator = Some(orchestrator);
        self.workflow_unavailable.store(false, Ordering::Release);
        self
    }

    pub(crate) fn workflow_repository(&self) -> Option<Arc<Mutex<coterm_storage::Repository>>> {
        (!self.workflow_unavailable.load(Ordering::Acquire))
            .then(|| self.workflow_repository.clone())
            .flatten()
    }

    pub(crate) fn workflow_orchestrator(&self) -> Option<Arc<AgentApiOrchestrator>> {
        (!self.workflow_unavailable.load(Ordering::Acquire))
            .then(|| self.workflow_orchestrator.clone())
            .flatten()
    }

    pub(crate) fn workflow_available(&self) -> bool {
        self.workflow_orchestrator().is_some()
    }

    pub(crate) async fn recover_workflows(&self) -> Result<(), String> {
        if let Some(orchestrator) = &self.workflow_orchestrator {
            match orchestrator.recover().await {
                Ok(()) => self.workflow_unavailable.store(false, Ordering::Release),
                Err(error) => {
                    self.workflow_unavailable.store(true, Ordering::Release);
                    let error = redact_egress(&error.to_string());
                    tracing::warn!(
                        target = "coterm::web",
                        code = "agentApi.workflows.unavailable",
                        %error,
                        "Agent API workflow recovery failed; listening with workflow routes disabled"
                    );
                }
            }
        }
        Ok(())
    }

    pub(crate) async fn shutdown(&self) {
        if let Some(orchestrator) = &self.workflow_orchestrator {
            orchestrator.shutdown().await;
        }
        self.shutdown_waits();
    }

    pub(crate) fn shutdown_waits(&self) {
        if let Some(coordinator) = &self.session_wait {
            coordinator.shutdown();
        }
    }

    pub async fn dispatch(&self, method: &Method, target: &str) -> Response {
        self.dispatch_with_body(method, target, "", &Value::Null)
            .await
    }

    pub async fn dispatch_with_body(
        &self,
        method: &Method,
        target: &str,
        body: &str,
        settings: &Value,
    ) -> Response {
        self.dispatch_with_body_and_browser_quota(method, target, body, settings, None)
            .await
    }

    pub(crate) async fn dispatch_with_body_and_browser_quota(
        &self,
        method: &Method,
        target: &str,
        body: &str,
        settings: &Value,
        browser_quota: Option<BrowserRequestQuota>,
    ) -> Response {
        let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
            return internal_error("INVESTIGATION_FAILED", "Coterm request failed.");
        };
        let mut query = HashMap::new();
        for (key, value) in url.query_pairs() {
            query
                .entry(key.into_owned())
                .or_insert_with(|| value.into_owned());
        }
        let segments = url
            .path()
            .strip_prefix("/api/v1/agent/")
            .unwrap_or_default()
            .split('/')
            .filter(|segment| !segment.is_empty())
            .collect::<Vec<_>>();
        if segments.first() == Some(&"browser") {
            return crate::agent_browser::dispatch_browser_routes(
                self.browser.as_ref(),
                method,
                &segments,
                body,
                terminal_limit(settings),
                browser_limit(settings),
                browser_quota,
            )
            .await;
        }
        if segments.as_slice() == ["mcp"] {
            if let Some(response) =
                crate::agent_browser::mcp_quota_precheck(body, browser_quota.as_ref())
            {
                return response;
            }
            let mut service = self.clone();
            service.request_browser_quota = browser_quota;
            return handle_coterm_mcp_http(Arc::new(service), method, body).await;
        }
        if segments.first() == Some(&"remote") {
            return agent_remote::dispatch(self, method, &segments, body).await;
        }
        if method == Method::POST {
            return match segments.as_slice() {
                ["terminals"] => agent_terminal::create(self, body, settings).await,
                ["session", terminal_id, "input"] => {
                    agent_terminal::input(self, terminal_id, body).await
                }
                ["session", terminal_id, "close"] => {
                    agent_terminal::close(self, terminal_id, body).await
                }
                ["session", terminal_id, "handoff-packet"] => {
                    agent_handoff::create(self, terminal_id, body).await
                }
                ["workflow"] => agent_workflow::create(self, body).await,
                [
                    "workflow",
                    workflow_id,
                    action @ ("pause" | "resume" | "cancel"),
                ] => agent_workflow::mutate(self, workflow_id, action, body).await,
                _ => string_error(StatusCode::NOT_FOUND, "Not found."),
            };
        }
        if method != Method::GET {
            return string_error(StatusCode::NOT_FOUND, "Not found.");
        }
        match segments.as_slice() {
            ["resources"] => match self.build_resource_snapshot().await {
                Ok(resources) => json_ok_raw(json!({"resources": resources})),
                Err(()) => string_error_raw(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to read resource snapshot.",
                ),
            },
            ["sessions"] => match self.list_dock_terminals().await {
                Ok(dock) => json_ok_raw(self.sessions_payload(dock)),
                Err(()) => string_error_raw(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to list sessions.",
                ),
            },
            ["session", terminal_id] => match self.read_session_view(terminal_id, 64_000).await {
                Ok(view) => json_ok_raw(view),
                Err(error) => string_error_raw(error.status, error.message),
            },
            ["session", terminal_id, "last-command"] => self.handle_last_command(terminal_id).await,
            ["session", terminal_id, "state-explain"] => {
                self.handle_state_explanation(terminal_id).await
            }
            ["session", terminal_id, "wait"] => agent_wait::wait(self, terminal_id, &query).await,
            ["workflow", workflow_id] => agent_workflow::get(self, workflow_id).await,
            ["logger-health"] => json_ok(json!({
                "health": get_logger_health(),
            })),
            ["state"] => match (self.state)() {
                Ok(state) => json_ok(json!({"state": state})),
                Err(()) => typed_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "STATE_FAILED",
                    "Failed to read app state.",
                ),
            },
            ["incidents"] => {
                let window = query.get("window").map_or("5m", String::as_str);
                let max_chars = clamp_max_chars(&query);
                json_ok(json!({"incidents": incidents(window, max_chars, true)}))
            }
            ["logs"] => {
                let level = query.get("level").map(|value| parse_level(value));
                let category = query.get("category").map(|value| parse_category(value));
                let filter = LogEntryFilter {
                    level: level.as_ref().and_then(|level| *level),
                    category: category.as_ref().and_then(|category| *category),
                    since: query.get("since").cloned(),
                    q: query.get("q").cloned(),
                    limit: Some(
                        usize::try_from(bounded_integer(&query, "limit", 200, 1, 200))
                            .unwrap_or(200),
                    ),
                };
                let entries = get_recent_log_entries(&filter)
                    .into_iter()
                    .filter(|_| level != Some(None) && category != Some(None))
                    .collect::<Vec<_>>();
                let max_chars = clamp_max_chars(&query);
                let (lines, truncated) = budget_json_lines(entries, max_chars);
                let count = lines.len();
                json_ok(json!({
                    "lines": lines,
                    "count": count,
                    "truncated": truncated,
                }))
            }
            ["audit"] => {
                let filter = LogEntryFilter {
                    category: Some(LogCategory::Audit),
                    since: query.get("since").cloned(),
                    limit: Some(200),
                    ..LogEntryFilter::default()
                };
                let max_chars = clamp_max_chars(&query);
                let (entries, truncated) =
                    budget_json_lines(get_recent_log_entries(&filter), max_chars);
                let count = entries.len();
                json_ok(json!({
                    "entries": entries,
                    "count": count,
                    "truncated": truncated,
                }))
            }
            ["logs", "file"] => {
                let lines = bounded_integer(&query, "lines", 500, 1, 2_000);
                let max_chars = clamp_max_chars(&query);
                tail_log_file(lines, max_chars).await
            }
            ["diagnostics"] => match (self.state)() {
                Ok(state) => json_ok(json!({
                    "diagnostics": {
                        "health": get_logger_health(),
                        "state": state,
                        "memory": get_process_memory(),
                        "incidents": incidents("5m", 0, false),
                    }
                })),
                Err(()) => typed_error(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "DIAGNOSTICS_FAILED",
                    "Failed to assemble diagnostics.",
                ),
            },
            ["schema"] => json_ok(json!({
                "schema": {
                    "levels": ["debug", "info", "warn", "error"],
                    "categories": LOG_SCHEMA_CATEGORIES,
                    "msgCodes": LOG_SCHEMA_MSG_CODES,
                    "browserSchema": "/api/v1/agent/browser/schema",
                }
            })),
            _ => string_error(StatusCode::NOT_FOUND, "Not found."),
        }
    }
}

struct DockTerminals {
    layout: Value,
    terminals: Vec<Value>,
}

struct SessionViewError {
    status: StatusCode,
    message: &'static str,
}

impl SessionViewError {
    fn new(status: StatusCode, message: &'static str) -> Self {
        Self { status, message }
    }

    fn failed() -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "Failed to get session.")
    }
}

struct AgentCapacity {
    recommended_max_new_agents: usize,
    mem_percent: i64,
}

impl AgentApiService {
    async fn operation(&self, method: &str, args: Vec<Value>) -> Result<Option<Value>, ()> {
        let Some(operations) = &self.operations else {
            return Ok(None);
        };
        match operations.call(method, args).await {
            Ok(WebOperationOutcome::Value(value)) => Ok(Some(value)),
            Ok(WebOperationOutcome::Undefined | WebOperationOutcome::Unavailable) => Ok(None),
            Err(_) => Err(()),
        }
    }

    async fn list_dock_terminals(&self) -> Result<DockTerminals, ()> {
        let layout = self
            .operation("getDockLayout", Vec::new())
            .await?
            .filter(|value| !value.is_null())
            .ok_or(())?;
        let tiles = layout.get("tiles").and_then(Value::as_array).ok_or(())?;
        let mut projects: Vec<(String, Vec<Value>)> = Vec::new();
        for tile in tiles {
            let project_id = tile
                .get("projectId")
                .and_then(Value::as_str)
                .ok_or(())?
                .to_owned();
            tile.get("terminalId").and_then(Value::as_str).ok_or(())?;
            if tile.get("weight").and_then(Value::as_f64).is_none() {
                return Err(());
            }
            if let Some((_, grouped)) = projects
                .iter_mut()
                .find(|(existing, _)| existing == &project_id)
            {
                grouped.push(tile.clone());
            } else {
                projects.push((project_id, vec![tile.clone()]));
            }
        }

        let mut terminals = Vec::new();
        for (project_id, tiles) in projects {
            let Some(infos) = self
                .operation("listTerminals", vec![Value::String(project_id)])
                .await?
            else {
                continue;
            };
            let infos = infos.as_array().ok_or(())?;
            let weights = tiles
                .iter()
                .filter_map(|tile| {
                    Some((
                        tile.get("terminalId")?.as_str()?.to_owned(),
                        tile.get("weight")?.clone(),
                    ))
                })
                .collect::<HashMap<_, _>>();
            for info in infos {
                let id = info.get("id").and_then(Value::as_str).ok_or(())?;
                let Some(weight) = weights.get(id) else {
                    continue;
                };
                let mut info = info.as_object().cloned().ok_or(())?;
                info.insert("weight".to_owned(), weight.clone());
                info.insert(
                    "ownedByAgentApi".to_owned(),
                    Value::Bool(
                        AGENT_OWNED_TERMINAL_IDS
                            .lock()
                            .map_err(|_| ())?
                            .iter()
                            .any(|owned| owned == id),
                    ),
                );
                terminals.push(Value::Object(info));
            }
        }

        let live_ids = terminals
            .iter()
            .filter_map(|terminal| terminal.get("id")?.as_str())
            .map(str::to_owned)
            .collect::<HashSet<_>>();
        AGENT_OWNED_TERMINAL_IDS
            .lock()
            .map_err(|_| ())?
            .retain(|id| live_ids.contains(id));
        Ok(DockTerminals { layout, terminals })
    }

    fn sessions_payload(&self, dock: DockTerminals) -> Value {
        let tiles = dock.layout["tiles"].as_array().cloned().unwrap_or_default();
        let live_ids = dock
            .terminals
            .iter()
            .filter_map(|terminal| terminal.get("id")?.as_str())
            .collect::<HashSet<_>>();
        let dead_tile_ids = tiles
            .iter()
            .filter_map(|tile| tile.get("terminalId")?.as_str())
            .filter(|id| !live_ids.contains(id))
            .collect::<Vec<_>>();
        let terminal_count = tiles.len();
        let agent_owned_terminal_ids = AGENT_OWNED_TERMINAL_IDS
            .lock()
            .map(|ids| {
                ids.iter()
                    .filter(|id| live_ids.contains(id.as_str()))
                    .cloned()
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let scrollback_modes = dock
            .terminals
            .iter()
            .filter_map(|terminal| {
                let id = terminal.get("id")?.as_str()?;
                let mode = self
                    .terminal_views
                    .as_ref()
                    .and_then(|views| views.scrollback_mode(id))
                    .unwrap_or("normal");
                Some((id.to_owned(), json!(mode)))
            })
            .collect::<Map<_, _>>();
        json!({
            "selectedTerminalId": dock.layout.get("selectedTerminalId").cloned().unwrap_or(Value::Null),
            "maxTerminals": 12,
            "terminalCount": terminal_count,
            "liveTerminalCount": dock.terminals.len(),
            "deadTileCount": dead_tile_ids.len(),
            "deadTileIds": dead_tile_ids,
            "availableSlots": 12usize.saturating_sub(terminal_count),
            "canCreate": terminal_count < 12,
            "agentOwnedTerminalIds": agent_owned_terminal_ids,
            "scrollbackModes": scrollback_modes,
            "terminals": dock.terminals,
        })
    }

    async fn build_resource_snapshot(&self) -> Result<Value, ()> {
        let dock = self.list_dock_terminals().await?;
        let activity = self.operation("getSystemActivity", Vec::new()).await?;
        let empty = Map::new();
        let activity = activity
            .as_ref()
            .and_then(Value::as_object)
            .unwrap_or(&empty);
        let cpu_percent = activity.get("cpuPercent").cloned().unwrap_or(Value::Null);
        let mem_used = activity.get("memUsedBytes").cloned().unwrap_or(json!(0));
        let mem_total = activity.get("memTotalBytes").cloned().unwrap_or(json!(0));
        let open_terminals = dock.layout["tiles"].as_array().map_or(0, Vec::len);
        let busy_agents = dock
            .terminals
            .iter()
            .filter(|terminal| {
                terminal.get("isAgent").and_then(Value::as_bool) == Some(true)
                    && terminal.get("status").and_then(Value::as_str) == Some("running")
            })
            .count();
        let capacity = estimate_agent_capacity(
            cpu_percent.as_f64(),
            mem_used.as_f64().unwrap_or(0.0),
            mem_total.as_f64().unwrap_or(0.0),
            open_terminals,
        );
        let mem_percent = activity
            .get("memPercent")
            .cloned()
            .unwrap_or_else(|| json!(capacity.mem_percent));
        let cpu_cores = std::thread::available_parallelism()
            .map(|count| count.get())
            .unwrap_or(1);
        let sampled_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis())
            .unwrap_or(0);
        Ok(json!({
            "cpuPercent": cpu_percent,
            "cpuCores": cpu_cores,
            "memUsedBytes": mem_used,
            "memTotalBytes": mem_total,
            "memPercent": mem_percent,
            "openTerminals": open_terminals,
            "busyAgents": busy_agents,
            "recommendedMaxNewAgents": capacity.recommended_max_new_agents,
            "sampledAt": sampled_at,
        }))
    }

    async fn read_session_view(
        &self,
        terminal_id: &str,
        tail_chars: usize,
    ) -> Result<Value, SessionViewError> {
        let layout = match self.operation("getDockLayout", Vec::new()).await {
            Ok(Some(layout)) if !layout.is_null() => layout,
            Ok(_) => {
                return Err(SessionViewError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Dock layout unavailable.",
                ));
            }
            Err(()) => return Err(SessionViewError::failed()),
        };
        let tiles = layout
            .get("tiles")
            .and_then(Value::as_array)
            .ok_or_else(SessionViewError::failed)?;
        let tile = tiles
            .iter()
            .find(|tile| tile.get("terminalId").and_then(Value::as_str) == Some(terminal_id))
            .ok_or_else(|| SessionViewError::new(StatusCode::NOT_FOUND, "Terminal not in dock."))?;
        let project_id = tile
            .get("projectId")
            .and_then(Value::as_str)
            .ok_or_else(SessionViewError::failed)?;
        let workspace = match self
            .operation(
                "getTerminalWorkspace",
                vec![Value::String(project_id.to_owned())],
            )
            .await
        {
            Ok(Some(workspace)) if !workspace.is_null() => workspace,
            Ok(_) => {
                return Err(SessionViewError::new(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Workspace unavailable.",
                ));
            }
            Err(()) => return Err(SessionViewError::failed()),
        };
        let workspace_terminals = workspace
            .get("terminals")
            .and_then(Value::as_array)
            .ok_or_else(SessionViewError::failed)?;
        let terminal = workspace_terminals
            .iter()
            .find(|terminal| terminal.get("id").and_then(Value::as_str) == Some(terminal_id))
            .cloned()
            .ok_or_else(|| SessionViewError::new(StatusCode::NOT_FOUND, "Terminal not found."))?;
        let last_command = match self
            .operation(
                "getLastCommand",
                vec![Value::String(terminal_id.to_owned())],
            )
            .await
        {
            Ok(Some(value)) => {
                safe_command_result(value).map_err(|_| SessionViewError::failed())?
            }
            Ok(None) => Value::Null,
            Err(()) => return Err(SessionViewError::failed()),
        };
        let mode = self
            .terminal_views
            .as_ref()
            .and_then(|views| views.scrollback_mode(terminal_id))
            .unwrap_or("normal");
        let workspace_scrollback = workspace
            .get("scrollback")
            .and_then(Value::as_object)
            .ok_or_else(SessionViewError::failed)?;
        let raw_scrollback = match workspace_scrollback.get(terminal_id) {
            None | Some(Value::Null) => "",
            Some(Value::String(value)) => value,
            Some(_) => return Err(SessionViewError::failed()),
        };
        let alternate = mode == "alternate-screen";
        let scrollback = if alternate {
            String::new()
        } else {
            tail_utf16(raw_scrollback, tail_chars)
        };
        let screen_text = if alternate {
            self.terminal_views
                .as_ref()
                .and_then(|views| views.screen_snapshot(terminal_id))
        } else {
            None
        };
        Ok(json!({
            "terminal": terminal,
            "scrollbackMode": mode,
            "scrollback": scrollback,
            "screenText": screen_text,
            "truncated": utf16_len(raw_scrollback) > utf16_len(&scrollback),
            "lastCommand": last_command,
        }))
    }

    async fn handle_last_command(&self, terminal_id: &str) -> Response {
        let layout = match self.operation("getDockLayout", Vec::new()).await {
            Ok(Some(layout)) if !layout.is_null() => layout,
            Ok(_) => {
                return string_error_raw(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Dock layout unavailable.",
                );
            }
            Err(()) => {
                return string_error_raw(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to get last command.",
                );
            }
        };
        let Some(tiles) = layout.get("tiles").and_then(Value::as_array) else {
            return string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to get last command.",
            );
        };
        let in_dock = tiles
            .iter()
            .any(|tile| tile.get("terminalId").and_then(Value::as_str) == Some(terminal_id));
        if !in_dock {
            return string_error_raw(StatusCode::NOT_FOUND, "Terminal not in dock.");
        }
        match self
            .operation(
                "getLastCommand",
                vec![Value::String(terminal_id.to_owned())],
            )
            .await
        {
            Ok(value) => match value.map_or(Ok(Value::Null), safe_command_result) {
                Ok(last_command) => json_ok_raw(json!({"lastCommand": last_command})),
                Err(()) => string_error_raw(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to get last command.",
                ),
            },
            Err(()) => string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to get last command.",
            ),
        }
    }

    async fn handle_state_explanation(&self, terminal_id: &str) -> Response {
        match self
            .operation(
                "getAgentStateExplanation",
                vec![Value::String(terminal_id.to_owned())],
            )
            .await
        {
            Ok(None | Some(Value::Null)) => {
                string_error_raw(StatusCode::NOT_FOUND, "Terminal not found.")
            }
            Ok(Some(raw)) => match redact_agent_state_explanation(raw) {
                Some(explanation) => json_ok_raw(json!({"explanation": explanation})),
                None => string_error_raw(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to explain terminal state.",
                ),
            },
            Err(()) => string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to explain terminal state.",
            ),
        }
    }
}

/// Build the intentionally narrow state DTO from live host-owned values. Full
/// terminal details, scrollback, provider secrets, and unrelated settings never
/// enter this response.
#[async_trait]
impl BrowserMcpHost for AgentApiService {
    fn tool_definitions(&self) -> Vec<Value> {
        self.browser
            .as_ref()
            .map_or_else(Vec::new, |browser| browser.tool_definitions())
    }

    fn curated_tool_names(&self) -> Vec<String> {
        if self.browser.is_none() {
            return Vec::new();
        }
        browser_action_registry()
            .iter()
            .filter(|action| MCP_BROWSER_CORE_ACTION_IDS.contains(&action.id.as_str()))
            .map(|action| action.mcp_name.clone())
            .collect()
    }

    async fn list_sessions(&self) -> Value {
        let Some(browser) = &self.browser else {
            return json!([]);
        };
        browser
            .dispatch(
                "coterm_browser_session_list",
                BrowserActionTransport::Mcp,
                json!({}),
                None,
            )
            .await
            .unwrap_or_else(|_| json!([]))
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value, McpToolError> {
        let browser = self
            .browser
            .as_ref()
            .ok_or_else(|| McpToolError::unavailable("Browser runtime unavailable."))?;
        let batch = find_browser_action(name, BrowserActionTransport::Mcp)
            .is_some_and(|definition| definition.is_batch());
        let quota = if batch {
            self.request_browser_quota
                .clone()
                .map(|quota| Arc::new(quota) as Arc<dyn coterm_browser::BrowserMutationQuota>)
        } else {
            None
        };
        browser
            .dispatch(name, BrowserActionTransport::Mcp, arguments, quota)
            .await
            .map_err(|error| McpToolError::new(error.code.as_str(), error.message))
    }
}

#[async_trait]
impl CotermMcpHost for AgentApiService {
    async fn terminal_sessions(&self) -> Result<Value, McpToolError> {
        let dock = self
            .list_dock_terminals()
            .await
            .map_err(|()| McpToolError::unavailable("Failed to list sessions."))?;
        let scrollback_modes = dock
            .terminals
            .iter()
            .filter_map(|terminal| {
                let id = terminal.get("id")?.as_str()?;
                let mode = self
                    .terminal_views
                    .as_ref()
                    .and_then(|views| views.scrollback_mode(id))
                    .unwrap_or("normal");
                Some((id.to_owned(), json!(mode)))
            })
            .collect::<Map<_, _>>();
        Ok(json!({
            "selectedTerminalId": dock.layout.get("selectedTerminalId").cloned().unwrap_or(Value::Null),
            "terminalCount": dock.terminals.len(),
            "maxTerminals": 12,
            "scrollbackModes": scrollback_modes,
            "terminals": dock.terminals,
        }))
    }

    async fn terminal_read(
        &self,
        terminal_id: &str,
        tail_chars: usize,
    ) -> Result<Value, McpToolError> {
        self.read_session_view(terminal_id, tail_chars.min(64_000))
            .await
            .map_err(|error| {
                let code = if error.status == StatusCode::NOT_FOUND {
                    "not_found"
                } else {
                    "internal_error"
                };
                McpToolError::new(code, error.message)
            })
    }

    async fn resources(&self) -> Result<Value, McpToolError> {
        self.build_resource_snapshot()
            .await
            .map_err(|()| McpToolError::unavailable("Failed to read resource snapshot."))
    }
}

pub fn agent_state_snapshot(terminals: usize, dock_layout: &Value, settings: &Value) -> Value {
    let tile_count = dock_layout
        .get("tiles")
        .and_then(Value::as_array)
        .map_or(0, Vec::len);
    json!({
        "terminals": terminals,
        "dockLayout": {
            "tileCount": tile_count,
            "selectedTerminalId": dock_layout.get("selectedTerminalId").cloned().unwrap_or(Value::Null),
        },
        "settings": {
            "agentApiEnabled": settings.pointer("/agentApi/enabled").and_then(Value::as_bool).unwrap_or(false),
            "defaultProvider": settings.get("defaultProvider").cloned().unwrap_or(Value::Null),
            "defaultShell": settings.get("defaultShell").cloned().unwrap_or(Value::Null),
        }
    })
}

fn estimate_agent_capacity(
    cpu_percent: Option<f64>,
    mem_used_bytes: f64,
    mem_total_bytes: f64,
    open_terminals: usize,
) -> AgentCapacity {
    const AGENT_RAM_BUDGET_BYTES: f64 = 0.6 * 1024.0 * 1024.0 * 1024.0;
    const MAX_TERMINALS: usize = 12;

    let free_tiles = MAX_TERMINALS.saturating_sub(open_terminals);
    let mem_total_bytes = mem_total_bytes.max(0.0);
    let mem_used_bytes = mem_used_bytes.max(0.0);
    let mem_free_budget = (mem_total_bytes * 0.8 - mem_used_bytes).max(0.0);
    let mem_capacity = if mem_total_bytes > 0.0 {
        (mem_free_budget / AGENT_RAM_BUDGET_BYTES).floor() as usize
    } else {
        0
    };
    let mem_percent = if mem_total_bytes > 0.0 {
        (mem_used_bytes / mem_total_bytes * 100.0).round() as i64
    } else {
        0
    };
    let cpu_capacity = match cpu_percent.filter(|cpu| cpu.is_finite()) {
        Some(cpu) => ((75.0 - cpu.clamp(0.0, 100.0)).max(0.0) / 8.0).floor() as usize,
        None => free_tiles,
    };
    AgentCapacity {
        recommended_max_new_agents: free_tiles.min(mem_capacity).min(cpu_capacity),
        mem_percent,
    }
}

fn tail_utf16(value: &str, max_units: usize) -> String {
    if value.encode_utf16().count() <= max_units {
        return value.to_owned();
    }
    let mut units = 0usize;
    let mut start = value.len();
    for (index, character) in value.char_indices().rev() {
        let next = units.saturating_add(character.len_utf16());
        if next > max_units {
            break;
        }
        units = next;
        start = index;
    }
    value[start..].to_owned()
}

fn exact_keys<'a, const N: usize>(
    value: &'a Value,
    keys: [&str; N],
) -> Option<&'a Map<String, Value>> {
    let object = value.as_object()?;
    (object.len() == N && keys.iter().all(|key| object.contains_key(*key))).then_some(object)
}

fn valid_datetime(value: &Value) -> bool {
    value.as_str().is_some_and(|value| {
        value.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(value).is_ok()
    })
}

fn integer(value: &Value) -> bool {
    value
        .as_f64()
        .is_some_and(|number| number.is_finite() && number.fract() == 0.0)
}

fn valid_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| {
            if matches!(index, 8 | 13 | 18 | 23) {
                *byte == b'-'
            } else {
                byte.is_ascii_hexdigit()
            }
        })
}

fn safe_command_result(value: Value) -> Result<Value, ()> {
    if value.is_null() {
        return Ok(Value::Null);
    }
    let value = redact_egress_value(&value);
    let object = exact_keys(
        &value,
        [
            "id",
            "cwd",
            "command",
            "exitCode",
            "startedAt",
            "endedAt",
            "durationMs",
        ],
    )
    .ok_or(())?;
    if !object["id"].as_str().is_some_and(valid_uuid)
        || !object["cwd"].is_string()
        || !object["command"].as_str().is_some_and(|command| {
            let length = command.encode_utf16().count();
            (1..=4_001).contains(&length)
        })
        || !(object["exitCode"].is_null() || integer(&object["exitCode"]))
        || !valid_datetime(&object["startedAt"])
        || !valid_datetime(&object["endedAt"])
        || !integer(&object["durationMs"])
        || object["durationMs"].as_f64().unwrap_or(-1.0) < 0.0
    {
        return Err(());
    }
    Ok(value)
}

fn nullable_string(value: &Value, max_utf16: usize) -> bool {
    value.is_null()
        || value
            .as_str()
            .is_some_and(|text| text.encode_utf16().count() <= max_utf16)
}

fn nullable_enum(value: &Value, allowed: &[&str]) -> bool {
    value.is_null() || value.as_str().is_some_and(|value| allowed.contains(&value))
}

fn valid_explanation(value: &Value) -> bool {
    let Some(object) = exact_keys(
        value,
        [
            "canonicalState",
            "authoritativeSource",
            "agentProfile",
            "matchedRuleId",
            "fallbackReason",
            "evaluatedRegion",
            "gateSummary",
            "manifestVersion",
            "evaluatedAt",
        ],
    ) else {
        return false;
    };
    let valid_gate = match &object["gateSummary"] {
        Value::Null => true,
        gate => exact_keys(
            gate,
            [
                "allPassed",
                "allCount",
                "anyPassed",
                "anyCount",
                "nonePassed",
                "noneCount",
            ],
        )
        .is_some_and(|gate| {
            ["allPassed", "anyPassed", "nonePassed"]
                .iter()
                .all(|key| gate[*key].is_boolean())
                && ["allCount", "anyCount", "noneCount"].iter().all(|key| {
                    integer(&gate[*key])
                        && (0.0..=16.0).contains(&gate[*key].as_f64().unwrap_or(-1.0))
                })
        }),
    };
    object["canonicalState"].as_str().is_some_and(|state| {
        [
            "starting",
            "running",
            "waiting_input",
            "approval_required",
            "blocked",
            "done",
            "error",
        ]
        .contains(&state)
    }) && nullable_enum(
        &object["authoritativeSource"],
        &[
            "heuristic",
            "screen",
            "jev",
            "osc",
            "broker",
            "provider",
            "process",
        ],
    ) && nullable_string(&object["agentProfile"], 80)
        && nullable_string(&object["matchedRuleId"], 64)
        && nullable_string(&object["fallbackReason"], 128)
        && nullable_enum(
            &object["evaluatedRegion"],
            &[
                "bottom_non_empty",
                "after_last_horizontal_rule",
                "osc_title",
                "prompt_box_body",
                "whole_recent",
            ],
        )
        && valid_gate
        && nullable_string(&object["manifestVersion"], 64)
        && valid_datetime(&object["evaluatedAt"])
}

fn redact_agent_state_explanation(raw: Value) -> Option<Value> {
    if !valid_explanation(&raw) {
        return None;
    }
    let mut object = raw.as_object().cloned()?;
    for key in [
        "agentProfile",
        "matchedRuleId",
        "fallbackReason",
        "manifestVersion",
    ] {
        if let Some(Value::String(text)) = object.get(key) {
            object.insert(key.to_owned(), json!(redact_egress(text)));
        }
    }
    let value = Value::Object(object);
    valid_explanation(&value).then_some(value)
}

fn incidents(window: &str, max_chars: i64, include_recent: bool) -> Value {
    let duration = parse_window(window).unwrap_or(Duration::from_secs(5 * 60));
    let since = chrono::Duration::from_std(duration).map_or_else(
        |_| "0000-01-01T00:00:00.000Z".to_owned(),
        |duration| (Utc::now() - duration).to_rfc3339_opts(SecondsFormat::Millis, true),
    );
    let entries = get_recent_log_entries(&LogEntryFilter {
        since: Some(since),
        limit: Some(200),
        ..LogEntryFilter::default()
    })
    .into_iter()
    .filter(|entry| matches!(entry.level, LogLevel::Warn | LogLevel::Error))
    .collect::<Vec<_>>();
    let mut by_category = Map::new();
    let mut by_level = Map::new();
    for entry in &entries {
        increment_count(&mut by_category, category_name(entry.category));
        increment_count(&mut by_level, level_name(entry.level));
    }
    let mut result = Map::from_iter([
        ("count".to_owned(), json!(entries.len())),
        ("window".to_owned(), json!(window)),
        ("byCategory".to_owned(), Value::Object(by_category)),
        ("byLevel".to_owned(), Value::Object(by_level)),
    ]);
    if include_recent {
        let recent = entries.into_iter().rev().take(10).rev().collect::<Vec<_>>();
        let (recent, truncated) = budget_json_lines(recent, max_chars);
        result.insert("recent".to_owned(), json!(recent));
        result.insert("truncated".to_owned(), json!(truncated));
    }
    Value::Object(result)
}

fn budget_json_lines(entries: Vec<RingEntry>, max_chars: i64) -> (Vec<String>, bool) {
    let mut output = Vec::new();
    let mut used = 0i64;
    let mut truncated = false;
    for entry in entries {
        let line = serde_json::to_string(&json!({
            "ts": entry.ts,
            "level": level_name(entry.level),
            "category": category_name(entry.category),
            "msgCode": entry.msg_code,
            "msg": redact_egress(&entry.msg),
        }))
        .unwrap_or_default();
        let length = utf16_len(&line);
        if used.saturating_add(length) > max_chars {
            truncated = true;
            break;
        }
        used += length;
        output.push(line);
    }
    (output, truncated)
}

async fn tail_log_file(line_limit: i64, max_chars: i64) -> Response {
    let path = get_log_file_path();
    if path.is_empty() {
        return typed_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "LOG_FILE_UNAVAILABLE",
            "Log file is not available (logger in console fallback mode).",
        );
    }
    let result = read_tail(&path).await;
    let lines = match result {
        Ok(lines) => lines,
        Err(()) => {
            return typed_error(
                StatusCode::SERVICE_UNAVAILABLE,
                "LOG_FILE_READ_FAILED",
                "Failed to read log file.",
            );
        }
    };
    let take = usize::try_from(line_limit).unwrap_or(500);
    let selected = lines
        .iter()
        .skip(lines.len().saturating_sub(take))
        .map(|line| redact_egress(line));
    let (lines, truncated) = budget_text_lines(selected, max_chars);
    let mut body = lines.join("\n");
    if !body.is_empty() {
        body.push('\n');
    }
    let mut response = Response::new(Body::from(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response.headers_mut().insert(
        "x-truncated",
        HeaderValue::from_static(if truncated { "true" } else { "false" }),
    );
    response
}

async fn read_tail(path: &str) -> Result<Vec<String>, ()> {
    let mut file = File::open(path).await.map_err(|_| ())?;
    let length = file.metadata().await.map_err(|_| ())?.len();
    let start = length.saturating_sub(LOG_FILE_TAIL_BYTES);
    file.seek(std::io::SeekFrom::Start(start))
        .await
        .map_err(|_| ())?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).await.map_err(|_| ())?;
    if start > 0
        && let Some(newline) = bytes.iter().position(|byte| *byte == b'\n')
    {
        bytes.drain(..=newline);
    }
    let text = String::from_utf8_lossy(&bytes);
    Ok(text
        .split('\n')
        .filter(|line| !line.is_empty())
        .map(str::to_owned)
        .collect())
}

fn budget_text_lines(
    lines: impl IntoIterator<Item = String>,
    max_chars: i64,
) -> (Vec<String>, bool) {
    let mut output = Vec::new();
    let mut used = 0i64;
    let mut truncated = false;
    for line in lines {
        let length = utf16_len(&line);
        if used.saturating_add(length) > max_chars {
            truncated = true;
            break;
        }
        used += length;
        output.push(line);
    }
    (output, truncated)
}

fn utf16_len(value: &str) -> i64 {
    i64::try_from(value.encode_utf16().count()).unwrap_or(i64::MAX)
}

fn clamp_max_chars(query: &HashMap<String, String>) -> i64 {
    let Some(raw) = query.get("maxChars").filter(|raw| !raw.is_empty()) else {
        return DEFAULT_MAX_CHARS;
    };
    javascript_parse_int(raw).map_or(DEFAULT_MAX_CHARS, |parsed| parsed.clamp(1, MAX_CHARS))
}

fn bounded_integer(
    query: &HashMap<String, String>,
    key: &str,
    default: i64,
    minimum: i64,
    maximum: i64,
) -> i64 {
    let Some(value) = query.get(key) else {
        return default;
    };
    let parsed = javascript_parse_int(value).unwrap_or(0);
    if parsed == 0 {
        default
    } else {
        parsed.clamp(minimum, maximum)
    }
}

fn javascript_parse_int(value: &str) -> Option<i64> {
    let value = value.trim_start();
    let (negative, value) = value
        .strip_prefix('-')
        .map_or((false, value), |value| (true, value));
    let value = value.strip_prefix('+').unwrap_or(value);
    let digits = value
        .bytes()
        .take_while(u8::is_ascii_digit)
        .map(char::from)
        .collect::<String>();
    if digits.is_empty() {
        return None;
    }
    let magnitude = digits.parse::<i128>().unwrap_or(i128::from(i64::MAX) + 1);
    let signed = if negative { -magnitude } else { magnitude };
    Some(signed.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64)
}

fn parse_window(value: &str) -> Option<Duration> {
    let (digits, unit) = value.split_at(value.len().checked_sub(1)?);
    if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let amount = digits.parse::<u64>().unwrap_or(u64::MAX);
    let seconds = match unit {
        "s" => amount,
        "m" => amount.saturating_mul(60),
        "h" => amount.saturating_mul(3_600),
        _ => return None,
    };
    Some(Duration::from_secs(seconds))
}

fn parse_level(value: &str) -> Option<LogLevel> {
    match value {
        "debug" => Some(LogLevel::Debug),
        "info" => Some(LogLevel::Info),
        "warn" => Some(LogLevel::Warn),
        "error" => Some(LogLevel::Error),
        _ => None,
    }
}

fn parse_category(value: &str) -> Option<LogCategory> {
    match value {
        "app" => Some(LogCategory::App),
        "ipc" => Some(LogCategory::Ipc),
        "web" => Some(LogCategory::Web),
        "live" => Some(LogCategory::Live),
        "pty" => Some(LogCategory::Pty),
        "state" => Some(LogCategory::State),
        "provider" => Some(LogCategory::Provider),
        "storage" => Some(LogCategory::Storage),
        "run" => Some(LogCategory::Run),
        "council" => Some(LogCategory::Council),
        "security" => Some(LogCategory::Security),
        "voice" => Some(LogCategory::Voice),
        "audit" => Some(LogCategory::Audit),
        _ => None,
    }
}

fn level_name(level: LogLevel) -> &'static str {
    match level {
        LogLevel::Debug => "debug",
        LogLevel::Info => "info",
        LogLevel::Warn => "warn",
        LogLevel::Error => "error",
    }
}

fn category_name(category: LogCategory) -> &'static str {
    match category {
        LogCategory::App => "app",
        LogCategory::Ipc => "ipc",
        LogCategory::Web => "web",
        LogCategory::Live => "live",
        LogCategory::Pty => "pty",
        LogCategory::State => "state",
        LogCategory::Provider => "provider",
        LogCategory::Storage => "storage",
        LogCategory::Run => "run",
        LogCategory::Council => "council",
        LogCategory::Security => "security",
        LogCategory::Voice => "voice",
        LogCategory::Audit => "audit",
    }
}

fn increment_count(target: &mut Map<String, Value>, key: &str) {
    let count = target.get(key).and_then(Value::as_u64).unwrap_or(0);
    target.insert(key.to_owned(), json!(count.saturating_add(1)));
}

fn json_ok(value: Value) -> Response {
    let mut payload = Map::from_iter([("ok".to_owned(), Value::Bool(true))]);
    if let Value::Object(values) = value {
        payload.extend(values);
    }
    json_response(StatusCode::OK, Value::Object(payload))
}

fn json_ok_raw(value: Value) -> Response {
    let mut payload = Map::from_iter([("ok".to_owned(), Value::Bool(true))]);
    if let Value::Object(values) = value {
        payload.extend(values);
    }
    json_response_raw(StatusCode::OK, Value::Object(payload))
}

fn string_error_raw(status: StatusCode, message: &'static str) -> Response {
    json_response_raw(status, json!({"ok":false,"error":message}))
}

fn json_response_raw(status: StatusCode, value: Value) -> Response {
    let mut response = Response::new(Body::from(serde_json::to_vec(&value).unwrap_or_default()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

fn typed_error(status: StatusCode, code: &str, message: &str) -> Response {
    json_response(
        status,
        json!({"ok":false,"error":{"code":code,"message":message}}),
    )
}

fn string_error(status: StatusCode, message: &'static str) -> Response {
    json_response(status, json!({"ok":false,"error":message}))
}

fn internal_error(code: &str, message: &str) -> Response {
    typed_error(StatusCode::INTERNAL_SERVER_ERROR, code, message)
}

fn json_response(status: StatusCode, value: Value) -> Response {
    let value = redact_egress_value(&value);
    let mut response = Response::new(Body::from(serde_json::to_vec(&value).unwrap_or_default()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::{
        bounded_integer, estimate_agent_capacity, javascript_parse_int, parse_window, read_tail,
        tail_utf16, valid_uuid,
    };
    use std::{collections::HashMap, time::Duration};

    #[tokio::test]
    async fn file_tail_preserves_newline_free_chunks_and_carriage_returns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("coterm.log");
        tokio::fs::write(&path, "x".repeat(256 * 1024 + 17))
            .await
            .unwrap();
        let lines = read_tail(path.to_str().unwrap()).await.unwrap();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].len(), 256 * 1024);

        tokio::fs::write(&path, "first\r\nsecond\r\n")
            .await
            .unwrap();
        assert_eq!(
            read_tail(path.to_str().unwrap()).await.unwrap(),
            vec!["first\r".to_owned(), "second\r".to_owned()]
        );
    }

    #[test]
    fn query_parsing_preserves_javascript_parse_int_fallback_and_clamps() {
        assert_eq!(javascript_parse_int("  +12rows"), Some(12));
        assert_eq!(javascript_parse_int("nope"), None);
        assert_eq!(javascript_parse_int("-100"), Some(-100));
        let query = HashMap::from_iter([
            ("zero".to_owned(), "0".to_owned()),
            ("suffix".to_owned(), "201garbage".to_owned()),
            ("invalid".to_owned(), "invalid".to_owned()),
        ]);
        assert_eq!(bounded_integer(&query, "zero", 500, 1, 2_000), 500);
        assert_eq!(bounded_integer(&query, "suffix", 200, 1, 200), 200);
        assert_eq!(bounded_integer(&query, "invalid", 8_000, 1, 64_000), 8_000);
        assert_eq!(parse_window("2h"), Some(Duration::from_secs(7_200)));
        assert_eq!(parse_window("2d"), None);
        assert_eq!(parse_window("m"), None);
        assert_eq!(parse_window("-5m"), None);
    }

    #[test]
    fn agent_capacity_respects_cpu_memory_tile_and_unknown_limits() {
        const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
        assert_eq!(
            estimate_agent_capacity(Some(42.0), 8.0 * GIB, 32.0 * GIB, 1)
                .recommended_max_new_agents,
            4
        );
        assert_eq!(
            estimate_agent_capacity(Some(100.0), 0.0, 32.0 * GIB, 1).recommended_max_new_agents,
            0
        );
        assert_eq!(
            estimate_agent_capacity(Some(0.0), 31.0 * GIB, 32.0 * GIB, 1)
                .recommended_max_new_agents,
            0
        );
        assert_eq!(
            estimate_agent_capacity(Some(0.0), 0.0, 32.0 * GIB, 12).recommended_max_new_agents,
            0
        );
        assert_eq!(
            estimate_agent_capacity(None, 0.0, 32.0 * GIB, 10).recommended_max_new_agents,
            2
        );
        assert_eq!(
            estimate_agent_capacity(None, 0.0, 0.0, 1).recommended_max_new_agents,
            0
        );
    }

    #[test]
    fn utf16_tail_never_splits_a_unicode_scalar() {
        let value = format!("😀{}", "x".repeat(63_999));
        let tail = tail_utf16(&value, 64_000);
        assert_eq!(tail.encode_utf16().count(), 63_999);
        assert!(!tail.contains('😀'));
        assert!(valid_uuid("44444444-4444-4444-8444-444444444451"));
        assert!(!valid_uuid("44444444444444448444444444444451"));
    }
}
