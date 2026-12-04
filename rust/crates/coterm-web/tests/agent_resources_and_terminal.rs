use std::sync::{
    Arc, Mutex, Once,
    atomic::{AtomicUsize, Ordering},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode, header},
    response::Response,
};
use coterm_core::{GlobalLogger, LogCategory, LogSink, init_logger};
use coterm_web::{
    agent_api::{AgentApiService, AgentLaunchProvider},
    server::{
        AccessError, AccessIdentity, AccessRequest, AccessVerifier, WebOperationError,
        WebOperationOutcome, WebOperations, WebServerOptions, web_router,
    },
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

static LOGGER: Once = Once::new();
// The production ownership set is intentionally process-wide. These fixtures
// emulate separate hosts, so serialize this binary just like the shared host.
static PROCESS_WIDE_FIXTURE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

fn initialize_logger() {
    LOGGER.call_once(|| {
        // The assertions below verify that profile paths leave the process as
        // `~`. Place the fixture below the actual profile instead of relying
        // on the repository happening to be under /home on Linux.
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .expect("test environment must have a home directory");
        let directory = tempfile::tempdir_in(home).unwrap();
        init_logger(directory.path(), Some(coterm_core::LogLevel::Debug));
        let logger = GlobalLogger;
        logger.info(
            LogCategory::App,
            "app.bootstrap",
            "Workspace /home/alice/project initialized",
            None,
        );
        logger.warn(
            LogCategory::Pty,
            "pty.degraded",
            "PTY warning authToken=agent-test-secret-value",
            None,
        );
        logger.error(LogCategory::Run, "run.failed", "Provider failed", None);
        logger.audit(
            LogCategory::Audit,
            "terminal.workspace.saved",
            "Workspace saved",
            None,
        );
        static LOGGER_DIRECTORY: std::sync::OnceLock<tempfile::TempDir> =
            std::sync::OnceLock::new();
        let _ = LOGGER_DIRECTORY.set(directory);
    });
}

#[derive(Clone)]
struct TestAccess;

#[async_trait]
impl AccessVerifier for TestAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        panic!("agent investigation routes must not fall through to remote access")
    }
}

struct NoOperations;

#[async_trait]
impl WebOperations for NoOperations {
    async fn call(
        &self,
        _method: &str,
        _args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        Ok(WebOperationOutcome::Unavailable)
    }
}

fn app() -> axum::Router {
    initialize_logger();
    web_router(WebServerOptions {
        port: 18_081,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations: Arc::new(NoOperations),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            || json!({"agentApi":{"enabled":true,"token":"test-token"}}),
        )),
        agent_api_port: Some(18_081),
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: Some(Arc::new(AgentApiService::new(|| {
            Ok(coterm_web::agent_api::agent_state_snapshot(
                2,
                &json!({
                    "tiles":[{"terminalId":"terminal-1"},{"terminalId":"terminal-2"}],
                    "selectedTerminalId":"terminal-2"
                }),
                &json!({
                    "agentApi":{"enabled":true,"token":"do-not-egress"},
                    "defaultProvider":"claude-local-main",
                    "defaultShell":"bash",
                    "workspace":"/home/alice/project"
                }),
            ))
        }))),
    })
}

async fn get(path: &str) -> Response {
    app()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri(path)
                .header(header::HOST, "127.0.0.1:18081")
                .header(header::AUTHORIZATION, "Bearer test-token")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap()
}

async fn json_body(response: Response) -> Value {
    response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .pipe_json()
}

trait JsonBody {
    fn pipe_json(self) -> Value;
}

impl JsonBody for axum::body::Bytes {
    fn pipe_json(self) -> Value {
        serde_json::from_slice(&self).unwrap()
    }
}

#[tokio::test]
async fn agent_resources_and_terminal_investigation_health_state_and_diagnostics() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let health = json_body(get("/api/v1/agent/logger-health").await).await;
    assert_eq!(health["ok"], true);
    assert_eq!(health["health"]["degraded"], false);
    assert!(health["health"]["logPath"].as_str().unwrap().contains("~"));
    assert_eq!(health["health"]["ringBufferCount"].as_u64(), Some(5));

    let state = json_body(get("/api/v1/agent/state").await).await;
    assert_eq!(state["state"]["terminals"], 2);
    assert_eq!(state["state"]["dockLayout"]["tileCount"], 2);
    assert_eq!(state["state"]["settings"]["defaultShell"], "bash");
    assert!(!state.to_string().contains("/home/alice"));

    let diagnostics = json_body(get("/api/v1/agent/diagnostics").await).await;
    assert!(
        diagnostics["diagnostics"]["health"]["logPath"]
            .as_str()
            .unwrap()
            .contains('~')
    );
    assert_eq!(diagnostics["diagnostics"]["state"]["terminals"], 2);
    assert_eq!(diagnostics["diagnostics"]["incidents"]["count"], 2);
    assert!(diagnostics["diagnostics"]["memory"]["rss"].is_number());
    assert!(
        diagnostics["diagnostics"]["incidents"]
            .get("recent")
            .is_none()
    );
}

#[tokio::test]
async fn agent_resources_and_terminal_incidents_logs_and_audit_are_bounded() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let incidents = json_body(get("/api/v1/agent/incidents?window=5m").await).await;
    assert_eq!(incidents["incidents"]["count"], 2);
    assert_eq!(incidents["incidents"]["byLevel"]["warn"], 1);
    assert_eq!(incidents["incidents"]["byLevel"]["error"], 1);
    assert_eq!(incidents["incidents"]["byCategory"]["pty"], 1);
    assert_eq!(incidents["incidents"]["byCategory"]["run"], 1);
    assert!(!incidents.to_string().contains("agent-test-secret-value"));
    assert!(!incidents.to_string().contains("/home/alice"));

    let logs =
        json_body(get("/api/v1/agent/logs?level=warn&category=pty&q=warning&limit=1").await).await;
    assert_eq!(logs["count"], 1);
    assert_eq!(logs["lines"].as_array().unwrap().len(), 1);
    assert!(logs["lines"][0].as_str().unwrap().contains("pty.degraded"));
    assert!(!logs.to_string().contains("agent-test-secret-value"));

    let invalid =
        json_body(get("/api/v1/agent/logs?level=not-a-level&category=not-a-category").await).await;
    assert_eq!(invalid["count"], 0);
    assert_eq!(invalid["lines"], json!([]));
    assert!(!logs.to_string().contains("/home/alice"));

    let fallback_window = json_body(get("/api/v1/agent/incidents?window=invalid").await).await;
    assert_eq!(fallback_window["incidents"]["window"], "invalid");
    assert_eq!(fallback_window["incidents"]["count"], 2);

    let truncated = json_body(get("/api/v1/agent/logs?maxChars=1").await).await;
    assert_eq!(truncated["truncated"], true);

    let audit = json_body(get("/api/v1/agent/audit").await).await;
    assert_eq!(audit["count"], 1);
    assert!(
        audit["entries"][0]
            .as_str()
            .unwrap()
            .contains("terminal.workspace.saved")
    );
    assert!(audit["entries"][0].as_str().unwrap().contains("\"audit\""));
}

#[tokio::test]
async fn agent_resources_and_terminal_schema_and_file_tail_match_wire_contract() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let schema = json_body(get("/api/v1/agent/schema").await).await;
    assert_eq!(
        schema["schema"]["levels"],
        json!(["debug", "info", "warn", "error"])
    );
    assert!(
        schema["schema"]["categories"]
            .as_array()
            .unwrap()
            .contains(&json!("audit"))
    );
    assert_eq!(
        schema["schema"]["msgCodes"],
        json!([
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
            "ui.action"
        ])
    );
    assert_eq!(
        schema["schema"]["browserSchema"],
        "/api/v1/agent/browser/schema"
    );

    let full = get("/api/v1/agent/logs/file?lines=1").await;
    let full_text = String::from_utf8(
        full.into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(full_text.contains("terminal.workspace.saved"));
    assert!(full_text.ends_with('\n'));

    let response = get("/api/v1/agent/logs/file?lines=1&maxChars=1").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-truncated"], "true");
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/plain; charset=utf-8"
    );
    let text = String::from_utf8(
        response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec(),
    )
    .unwrap();
    assert!(text.is_empty());
}

#[tokio::test]
async fn agent_resources_and_terminal_log_budget_counts_only_emitted_lines() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    for path in [
        "/api/v1/agent/logs?maxChars=1",
        "/api/v1/agent/logs?maxChars=0",
        "/api/v1/agent/audit?maxChars=0",
    ] {
        let response = json_body(get(path).await).await;
        let lines = if path.contains("/audit?") {
            &response["entries"]
        } else {
            &response["lines"]
        };
        assert_eq!(lines, &json!([]), "{path}");
        assert_eq!(response["count"], 0, "{path}");
        assert_eq!(response["truncated"], true, "{path}");
    }
}

#[tokio::test]
async fn agent_resources_and_terminal_investigation_routes_ignore_empty_segments() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let response = get("/api/v1/agent//logger-health/").await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["ok"], true);
}

#[tokio::test]
async fn agent_resources_and_terminal_requires_auth_before_investigation_dispatch() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let response = app()
        .oneshot(
            Request::builder()
                .method(Method::GET)
                .uri("/api/v1/agent/logs")
                .header(header::HOST, "127.0.0.1:18081")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(
        json_body(response).await,
        json!({"ok":false,"error":"Invalid agent token."})
    );
}

#[tokio::test]
async fn agent_resources_and_terminal_state_failures_use_typed_safe_errors() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    for (path, code, message) in [
        (
            "/api/v1/agent/state",
            "STATE_FAILED",
            "Failed to read app state.",
        ),
        (
            "/api/v1/agent/diagnostics",
            "DIAGNOSTICS_FAILED",
            "Failed to assemble diagnostics.",
        ),
    ] {
        let response = AgentApiService::new(|| Err(()))
            .dispatch(&Method::GET, path)
            .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            json_body(response).await,
            json!({"ok":false,"error":{"code":code,"message":message}})
        );
    }
}

const PROJECT_ID: &str = "22222222-2222-4222-8222-222222222222";
const TERMINAL_ID: &str = "11111111-1111-4111-8111-111111111111";
const GIB: f64 = 1024.0 * 1024.0 * 1024.0;

fn terminal() -> Value {
    json!({
        "id": TERMINAL_ID,
        "projectId": PROJECT_ID,
        "profile": "bash",
        "title": "Agent",
        "cwd": "/home/alice/project",
        "cols": 100,
        "rows": 28,
        "status": "running",
        "startedAt": "2026-07-20T00:00:00.000Z",
        "closedAt": null,
        "lastExitCode": null,
        "isAgent": true,
        "agentProfile": "claude-local-main",
        "ownedByAgentApi": false,
        "pid": 0,
        "nativeSessionId": null,
        "worktreeId": null,
        "contextUsage": null
    })
}

fn layout() -> Value {
    json!({
        "tiles": [{"terminalId": TERMINAL_ID, "projectId": PROJECT_ID, "weight": 0.75}],
        "selectedTerminalId": TERMINAL_ID,
        "rows": [1],
        "cols": [[1]],
        "ptyCols": 100,
        "ptyRows": 28
    })
}

#[derive(Clone)]
struct ReadOperations {
    layout: Value,
    terminals: Vec<Value>,
    scrollback: String,
    activity: Option<Value>,
    last_command: Value,
    explanation: Value,
}

impl Default for ReadOperations {
    fn default() -> Self {
        Self {
            layout: layout(),
            terminals: vec![terminal()],
            scrollback: "short scrollback body".into(),
            activity: Some(json!({
                "cpuPercent": 42,
                "memPercent": 25,
                "memUsedBytes": 8 * GIB as u64,
                "memTotalBytes": 32 * GIB as u64
            })),
            last_command: Value::Null,
            explanation: Value::Null,
        }
    }
}

#[async_trait]
impl WebOperations for ReadOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        let project_terminals = || {
            self.terminals
                .iter()
                .filter(|terminal| {
                    args.first().and_then(Value::as_str)
                        == terminal.get("projectId").and_then(Value::as_str)
                })
                .cloned()
                .collect::<Vec<_>>()
        };
        match method {
            "getDockLayout" => Ok(WebOperationOutcome::Value(self.layout.clone())),
            "listTerminals" => Ok(WebOperationOutcome::Value(json!(project_terminals()))),
            "getTerminalWorkspace" => {
                let terminals = project_terminals();
                let scrollback = terminals
                    .iter()
                    .map(|terminal| {
                        (
                            terminal["id"].as_str().unwrap().to_owned(),
                            json!(self.scrollback),
                        )
                    })
                    .collect::<serde_json::Map<_, _>>();
                Ok(WebOperationOutcome::Value(json!({
                    "terminals": terminals,
                    "scrollback": scrollback
                })))
            }
            "getSystemActivity" => Ok(self
                .activity
                .clone()
                .map_or(WebOperationOutcome::Unavailable, WebOperationOutcome::Value)),
            "getLastCommand" => Ok(WebOperationOutcome::Value(self.last_command.clone())),
            "getAgentStateExplanation" => {
                let terminal_id = args.first().and_then(Value::as_str);
                let known = self
                    .terminals
                    .iter()
                    .any(|terminal| terminal["id"].as_str() == terminal_id);
                Ok(WebOperationOutcome::Value(if known {
                    self.explanation.clone()
                } else {
                    Value::Null
                }))
            }
            _ => Ok(WebOperationOutcome::Unavailable),
        }
    }
}

struct TestTerminalViews {
    mode: &'static str,
    screen: Option<String>,
}

impl coterm_web::agent_api::AgentTerminalViews for TestTerminalViews {
    fn scrollback_mode(&self, _terminal_id: &str) -> Option<&'static str> {
        Some(self.mode)
    }

    fn screen_snapshot(&self, _terminal_id: &str) -> Option<String> {
        self.screen.clone()
    }
}

struct TestLaunchProvider;

impl AgentLaunchProvider for TestLaunchProvider {
    fn supported_profiles(&self, _settings: &Value) -> Vec<String> {
        [
            "claude-local-main",
            "claude-local-long",
            "claude-local-freeform",
            "claude-local-big",
            "codex-local-main",
            "codex-local-long",
            "codex-local-big",
        ]
        .into_iter()
        .map(str::to_owned)
        .collect()
    }

    fn build_command(
        &self,
        profile: &str,
        _cwd: &str,
        task: Option<&str>,
        resume_session_id: Option<&str>,
        _settings: &Value,
    ) -> Result<Option<String>, String> {
        Ok(Some(format!(
            "launch {profile} --task {} --resume {}",
            task.unwrap_or(""),
            resume_session_id.unwrap_or("")
        )))
    }
}

fn app_with(
    operations: Arc<dyn WebOperations>,
    views: Option<Arc<dyn coterm_web::agent_api::AgentTerminalViews>>,
) -> axum::Router {
    app_with_parts(operations, views, 30)
}

fn app_with_parts(
    operations: Arc<dyn WebOperations>,
    views: Option<Arc<dyn coterm_web::agent_api::AgentTerminalViews>>,
    terminal_per_minute: u64,
) -> axum::Router {
    let agent_api = AgentApiService::new(|| Ok(json!({})))
        .with_operations(Arc::clone(&operations), views)
        .with_launch_provider(Arc::new(TestLaunchProvider));
    web_router(WebServerOptions {
        port: 18_081,
        allowed_origin: "self".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations,
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            move || json!({"agentApi":{"enabled":true,"token":"test-token","rateLimit":{"terminalPerMinute":terminal_per_minute}}}),
        )),
        agent_api_port: Some(18_081),
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: Some(Arc::new(agent_api)),
    })
}

async fn get_with(app: axum::Router, path: &str) -> Response {
    app.oneshot(
        Request::builder()
            .method(Method::GET)
            .uri(path)
            .header(header::HOST, "127.0.0.1:18081")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(Body::empty())
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn agent_resources_and_terminal_resource_snapshot_uses_dock_capacity() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let response = get_with(
        app_with(Arc::new(ReadOperations::default()), None),
        "/api/v1/agent/resources",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    let resources = &body["resources"];
    assert_eq!(resources["cpuPercent"], 42);
    assert!(resources["cpuCores"].as_u64().unwrap() > 0);
    assert_eq!(resources["memUsedBytes"], json!(8 * GIB as u64));
    assert_eq!(resources["memTotalBytes"], json!(32 * GIB as u64));
    assert_eq!(resources["memPercent"], 25);
    assert_eq!(resources["openTerminals"], 1);
    assert_eq!(resources["busyAgents"], 1);
    assert_eq!(resources["recommendedMaxNewAgents"], 4);
    assert!(resources["sampledAt"].as_u64().unwrap() > 0);
}

#[tokio::test]
async fn agent_resources_and_terminal_sessions_count_dead_tiles_and_modes() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let mut operations = ReadOperations::default();
    operations.layout["tiles"]
        .as_array_mut()
        .unwrap()
        .push(json!({"terminalId": "dead-terminal", "projectId": PROJECT_ID, "weight": 0.25}));
    let response = get_with(
        app_with(
            Arc::new(operations),
            Some(Arc::new(TestTerminalViews {
                mode: "alternate-screen",
                screen: None,
            })),
        ),
        "/api/v1/agent/sessions",
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["selectedTerminalId"], TERMINAL_ID);
    assert_eq!(body["maxTerminals"], 12);
    assert_eq!(body["terminalCount"], 2);
    assert_eq!(body["liveTerminalCount"], 1);
    assert_eq!(body["deadTileCount"], 1);
    assert_eq!(body["deadTileIds"], json!(["dead-terminal"]));
    assert_eq!(body["availableSlots"], 10);
    assert_eq!(body["canCreate"], true);
    assert_eq!(body["agentOwnedTerminalIds"], json!([]));
    assert_eq!(body["scrollbackModes"][TERMINAL_ID], "alternate-screen");
    assert_eq!(body["terminals"][0]["weight"], 0.75);
    assert_eq!(body["terminals"][0]["ownedByAgentApi"], false);
}

#[tokio::test]
async fn agent_resources_and_terminal_session_detail_bounds_normal_and_alternate_views() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let mut operations = ReadOperations {
        scrollback: format!("{}TAIL-MARKER", "x".repeat(70_000)),
        ..ReadOperations::default()
    };
    let response = get_with(
        app_with(Arc::new(operations.clone()), None),
        &format!("/api/v1/agent/session/{TERMINAL_ID}"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["scrollbackMode"], "normal");
    assert_eq!(body["terminal"]["cwd"], "/home/alice/project");
    assert_eq!(body["scrollback"].as_str().unwrap().len(), 64_000);
    assert!(
        body["scrollback"]
            .as_str()
            .unwrap()
            .ends_with("TAIL-MARKER")
    );
    assert_eq!(body["screenText"], Value::Null);
    assert_eq!(body["truncated"], true);
    assert_eq!(body["lastCommand"], Value::Null);

    operations.scrollback = "raw repaint noise".into();
    let response = get_with(
        app_with(
            Arc::new(operations),
            Some(Arc::new(TestTerminalViews {
                mode: "alternate-screen",
                screen: Some("line 1\nline 2".into()),
            })),
        ),
        &format!("/api/v1/agent/session/{TERMINAL_ID}"),
    )
    .await;
    let body = json_body(response).await;
    assert_eq!(body["scrollbackMode"], "alternate-screen");
    assert_eq!(body["scrollback"], "");
    assert_eq!(body["screenText"], "line 1\nline 2");
    assert_eq!(body["truncated"], true);
}

#[tokio::test]
async fn agent_resources_and_terminal_session_detail_utf16_tail_preserves_unicode() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let operations = ReadOperations {
        scrollback: format!("{}😀", "x".repeat(63_999)),
        ..ReadOperations::default()
    };
    let response = get_with(
        app_with(Arc::new(operations), None),
        &format!("/api/v1/agent/session/{TERMINAL_ID}"),
    )
    .await;
    let body = json_body(response).await;
    let scrollback = body["scrollback"].as_str().unwrap();
    assert_eq!(scrollback.encode_utf16().count(), 64_000);
    assert!(scrollback.ends_with('😀'));
    assert_eq!(body["truncated"], true);
}

#[tokio::test]
async fn agent_resources_and_terminal_last_command_is_redacted_and_validated() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let mut operations = ReadOperations {
        last_command: json!({
            "id": "44444444-4444-4444-8444-444444444451",
            "cwd": "/home/alice/project",
            "command": "curl -H api_key=super-secret-token-value https://x",
            "exitCode": 1,
            "startedAt": "2026-07-14T00:00:00.000Z",
            "endedAt": "2026-07-14T00:00:02.000Z",
            "durationMs": 2000
        }),
        ..ReadOperations::default()
    };
    let response = get_with(
        app_with(Arc::new(operations.clone()), None),
        &format!("/api/v1/agent/session/{TERMINAL_ID}/last-command"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["lastCommand"]["exitCode"], 1);
    assert!(!body.to_string().contains("super-secret-token-value"));

    operations.last_command["unexpected"] = json!("raw evidence");
    let response = get_with(
        app_with(Arc::new(operations), None),
        &format!("/api/v1/agent/session/{TERMINAL_ID}/last-command"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        json_body(response).await,
        json!({"ok":false,"error":"Failed to get last command."})
    );

    let response = get_with(
        app_with(Arc::new(ReadOperations::default()), None),
        "/api/v1/agent/session/00000000-0000-4000-8000-000000000000/last-command",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(response).await,
        json!({"ok":false,"error":"Terminal not in dock."})
    );

    for (suffix, message) in [
        ("", "Failed to get session."),
        ("/last-command", "Failed to get last command."),
    ] {
        let response = get_with(
            app_with(
                Arc::new(ReadOperations {
                    layout: json!({}),
                    ..ReadOperations::default()
                }),
                None,
            ),
            &format!("/api/v1/agent/session/{TERMINAL_ID}{suffix}"),
        )
        .await;
        assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(
            json_body(response).await,
            json!({"ok":false,"error":message})
        );
    }
}

fn explanation() -> Value {
    json!({
        "canonicalState": "approval_required",
        "authoritativeSource": "screen",
        "agentProfile": "codex-local-main",
        "matchedRuleId": "codex_approval_prompt",
        "fallbackReason": null,
        "evaluatedRegion": "bottom_non_empty",
        "gateSummary": {
            "allPassed": true,
            "allCount": 1,
            "anyPassed": true,
            "anyCount": 1,
            "nonePassed": true,
            "noneCount": 1
        },
        "manifestVersion": "1.0.0",
        "evaluatedAt": "2026-07-20T12:00:00.000Z"
    })
}

#[tokio::test]
async fn agent_resources_and_terminal_state_explanation_is_metadata_only() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let mut operations = ReadOperations {
        explanation: explanation(),
        ..ReadOperations::default()
    };
    let response = get_with(
        app_with(Arc::new(operations.clone()), None),
        &format!("/api/v1/agent/session/{TERMINAL_ID}/state-explain"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = json_body(response).await;
    assert_eq!(body["explanation"], explanation());

    operations.explanation["matchedText"] = json!("raw terminal evidence");
    let response = get_with(
        app_with(Arc::new(operations), None),
        &format!("/api/v1/agent/session/{TERMINAL_ID}/state-explain"),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let body = json_body(response).await;
    assert!(!body.to_string().contains("raw terminal evidence"));
    assert_eq!(
        body,
        json!({"ok":false,"error":"Failed to explain terminal state."})
    );

    let response = get_with(
        app_with(Arc::new(ReadOperations::default()), None),
        "/api/v1/agent/session/00000000-0000-4000-8000-000000000000/state-explain",
    )
    .await;
    assert_eq!(response.status(), StatusCode::NOT_FOUND);
    assert_eq!(
        json_body(response).await,
        json!({"ok":false,"error":"Terminal not found."})
    );
}

const MUTATION_ID: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
static NEXT_CREATED_TERMINAL: AtomicUsize = AtomicUsize::new(1);

#[derive(Default)]
struct MutationState {
    created_id: String,
    layout: Value,
    terminals: Vec<Value>,
    writes: Vec<Value>,
    open_calls: usize,
    close_calls: usize,
    fail_writes: usize,
    fail_close: bool,
    hide_created: bool,
}

#[derive(Default)]
struct MutationOperations {
    state: Mutex<MutationState>,
}

impl MutationOperations {
    fn new() -> Self {
        let serial = NEXT_CREATED_TERMINAL.fetch_add(1, Ordering::Relaxed);
        Self {
            state: Mutex::new(MutationState {
                created_id: format!("33333333-3333-4333-8333-{serial:012x}"),
                layout: layout(),
                terminals: vec![terminal()],
                ..MutationState::default()
            }),
        }
    }

    fn created_id(&self) -> String {
        self.state.lock().unwrap().created_id.clone()
    }
}

#[async_trait]
impl WebOperations for MutationOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        let mut state = self.state.lock().unwrap();
        match method {
            "getDockLayout" => Ok(WebOperationOutcome::Value(state.layout.clone())),
            "listTerminals" => {
                let project_id = args.first().and_then(Value::as_str);
                Ok(WebOperationOutcome::Value(json!(
                    state
                        .terminals
                        .iter()
                        .filter(|terminal| terminal["projectId"].as_str() == project_id)
                        .cloned()
                        .collect::<Vec<_>>()
                )))
            }
            "openTile" => {
                state.open_calls += 1;
                let created_id = state.created_id.clone();
                state.layout["selectedTerminalId"] = json!(created_id);
                state.layout["tiles"].as_array_mut().unwrap().push(json!({
                    "terminalId": created_id,
                    "projectId": PROJECT_ID,
                    "weight": 0.25
                }));
                if !state.hide_created {
                    let mut created = terminal();
                    created["id"] = json!(created_id);
                    created["title"] = json!("Created by Agent API");
                    created["isAgent"] = json!(false);
                    created["agentProfile"] = Value::Null;
                    state.terminals.push(created);
                }
                Ok(WebOperationOutcome::Value(state.layout.clone()))
            }
            "markTerminalAgentOwned" | "markTerminalAgent" => Ok(WebOperationOutcome::Undefined),
            "writeTerminal" => {
                if state.fail_writes > 0 {
                    state.fail_writes -= 1;
                    return Err(WebOperationError::new("Terminal not found."));
                }
                state.writes.push(args[0].clone());
                let previous = state
                    .writes
                    .iter()
                    .rev()
                    .skip(1)
                    .find(|write| {
                        write["clientMutationId"] != Value::Null
                            && write["clientMutationId"] == args[0]["clientMutationId"]
                    })
                    .cloned();
                if let Some(previous) = previous {
                    state.writes.pop();
                    if previous["terminalId"] != args[0]["terminalId"]
                        || previous["data"] != args[0]["data"]
                    {
                        return Err(WebOperationError::with_code(
                            "TERMINAL_MUTATION_CONFLICT",
                            "The terminal mutation ID was already used for different input.",
                        ));
                    }
                    return Ok(WebOperationOutcome::Value(json!({"status":"deduped"})));
                }
                Ok(WebOperationOutcome::Value(json!({"status":"written"})))
            }
            "closeTile" => {
                state.close_calls += 1;
                if state.fail_close {
                    return Err(WebOperationError::new("Close failed."));
                }
                let terminal_id = args[0]["terminalId"].as_str().unwrap();
                state.layout["tiles"]
                    .as_array_mut()
                    .unwrap()
                    .retain(|tile| tile["terminalId"].as_str() != Some(terminal_id));
                state
                    .terminals
                    .retain(|terminal| terminal["id"].as_str() != Some(terminal_id));
                state.layout["selectedTerminalId"] = state.layout["tiles"]
                    .as_array()
                    .unwrap()
                    .first()
                    .map_or(Value::Null, |tile| tile["terminalId"].clone());
                Ok(WebOperationOutcome::Value(state.layout.clone()))
            }
            _ => Ok(WebOperationOutcome::Unavailable),
        }
    }
}

async fn post_with(app: axum::Router, path: &str, body: impl Into<Body>) -> Response {
    app.oneshot(
        Request::builder()
            .method(Method::POST)
            .uri(path)
            .header(header::HOST, "127.0.0.1:18081")
            .header(header::AUTHORIZATION, "Bearer test-token")
            .body(body.into())
            .unwrap(),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn agent_resources_and_terminal_create_registers_ownership_and_reclaims_missing_terminal() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let operations = Arc::new(MutationOperations::new());
    let created_id = operations.created_id();
    let response = post_with(
        app_with(operations.clone(), None),
        "/api/v1/agent/terminals",
        Body::from(json!({"projectId":PROJECT_ID}).to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.headers()["x-ratelimit-policy"], "terminal");
    let body = json_body(response).await;
    assert_eq!(body["terminal"]["id"], json!(created_id));
    assert_eq!(body["selectedTerminalId"], json!(created_id));
    assert_eq!(body["launched"], false);
    assert_eq!(body["terminalCount"], 2);
    assert_eq!(body["availableSlots"], 10);
    assert_eq!(body["canCreate"], true);

    let sessions =
        json_body(get_with(app_with(operations.clone(), None), "/api/v1/agent/sessions").await)
            .await;
    assert!(
        sessions["agentOwnedTerminalIds"]
            .as_array()
            .unwrap()
            .contains(&json!(created_id))
    );

    let operations = Arc::new(MutationOperations::new());
    operations.state.lock().unwrap().hide_created = true;
    let response = post_with(
        app_with(operations.clone(), None),
        "/api/v1/agent/terminals",
        Body::from(json!({"projectId":PROJECT_ID}).to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(
        json_body(response).await,
        json!({"ok":false,"error":"Created terminal is not available."})
    );
    assert_eq!(operations.state.lock().unwrap().close_calls, 1);
    assert_eq!(
        operations.state.lock().unwrap().layout["tiles"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}

#[tokio::test]
async fn agent_resources_and_terminal_input_reuses_exact_once_terminal_operation() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let operations = Arc::new(MutationOperations::new());
    let app = app_with(operations.clone(), None);
    let path = format!("/api/v1/agent/session/{TERMINAL_ID}/input");
    let payload = json!({"data":"ls -la","enter":true,"clientMutationId":MUTATION_ID});
    let first = post_with(app.clone(), &path, Body::from(payload.to_string())).await;
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(json_body(first).await, json!({"ok":true,"deduped":false}));
    let second = post_with(app.clone(), &path, Body::from(payload.to_string())).await;
    assert_eq!(json_body(second).await, json!({"ok":true,"deduped":true}));
    {
        let state = operations.state.lock().unwrap();
        assert_eq!(state.writes.len(), 1);
        assert_eq!(state.writes[0]["data"], "ls -la\r");
        assert_eq!(state.writes[0]["source"], "automation");
        assert_eq!(state.writes[0]["clientMutationId"], MUTATION_ID);
    }

    let conflict = post_with(
        app.clone(),
        &path,
        Body::from(json!({"data":"different","clientMutationId":MUTATION_ID}).to_string()),
    )
    .await;
    assert_eq!(conflict.status(), StatusCode::CONFLICT);
    assert_eq!(json_body(conflict).await["code"], "mutation_conflict");

    let failed_then_retried = format!(
        "/api/v1/agent/session/{}/input",
        "33333333-3333-4333-8333-333333333334"
    );
    let retry_payload = json!({
        "data":"retry",
        "clientMutationId":"eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee"
    });
    operations.state.lock().unwrap().fail_writes = 1;
    let failed = post_with(
        app.clone(),
        &failed_then_retried,
        Body::from(retry_payload.to_string()),
    )
    .await;
    assert_eq!(failed.status(), StatusCode::CONFLICT);
    let retried = post_with(
        app,
        &failed_then_retried,
        Body::from(retry_payload.to_string()),
    )
    .await;
    assert_eq!(retried.status(), StatusCode::OK);

    for invalid in [
        json!({"data":""}),
        json!({"data":"x","clientMutationId":"not-a-uuid"}),
    ] {
        let response = post_with(
            app_with(operations.clone(), None),
            &path,
            Body::from(invalid.to_string()),
        )
        .await;
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    }
}

#[tokio::test]
async fn agent_resources_and_terminal_close_preserves_user_guard_and_failed_ownership() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let operations = Arc::new(MutationOperations::new());
    let path = format!("/api/v1/agent/session/{TERMINAL_ID}/close");
    let refused = post_with(app_with(operations.clone(), None), &path, Body::empty()).await;
    assert_eq!(refused.status(), StatusCode::CONFLICT);
    let body = json_body(refused).await;
    assert_eq!(body["needsUserApproval"], true);
    assert_eq!(operations.state.lock().unwrap().close_calls, 0);

    let allowed = post_with(
        app_with(operations.clone(), None),
        &path,
        Body::from(json!({"allowUserTerminal":true}).to_string()),
    )
    .await;
    assert_eq!(allowed.status(), StatusCode::OK);
    let body = json_body(allowed).await;
    assert_eq!(body["terminalCount"], 0);
    assert_eq!(body["availableSlots"], 12);
    assert_eq!(body["canCreate"], true);

    let repeated = post_with(app_with(operations.clone(), None), &path, Body::empty()).await;
    assert_eq!(repeated.status(), StatusCode::NOT_FOUND);

    let operations = Arc::new(MutationOperations::new());
    let created_app = app_with(operations.clone(), None);
    assert_eq!(
        post_with(
            created_app,
            "/api/v1/agent/terminals",
            Body::from(json!({"projectId":PROJECT_ID}).to_string()),
        )
        .await
        .status(),
        StatusCode::OK
    );
    operations.state.lock().unwrap().fail_close = true;
    let path = format!("/api/v1/agent/session/{}/close", operations.created_id());
    let failed = post_with(app_with(operations.clone(), None), &path, Body::empty()).await;
    assert_eq!(failed.status(), StatusCode::INTERNAL_SERVER_ERROR);
    operations.state.lock().unwrap().fail_close = false;
    let retry = post_with(app_with(operations, None), &path, Body::empty()).await;
    assert_eq!(retry.status(), StatusCode::OK);
}

#[tokio::test]
async fn agent_resources_and_terminal_full_dock_rejects_before_create() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let operations = Arc::new(MutationOperations::new());
    let tiles = (0..12)
        .map(|index| json!({"terminalId":format!("terminal-{index}"),"projectId":PROJECT_ID,"weight":1.0}))
        .collect::<Vec<_>>();
    operations.state.lock().unwrap().layout["tiles"] = json!(tiles);
    let response = post_with(
        app_with(operations.clone(), None),
        "/api/v1/agent/terminals",
        Body::from(json!({"projectId":PROJECT_ID}).to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::CONFLICT);
    let body = json_body(response).await;
    assert_eq!(body["terminalCount"], 12);
    assert_eq!(body["availableSlots"], 0);
    assert_eq!(body["canCreate"], false);
    assert_eq!(operations.state.lock().unwrap().open_calls, 0);
}

#[tokio::test]
async fn agent_resources_and_terminal_rate_limit_precedes_body_and_is_per_server() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let operations = Arc::new(MutationOperations::new());
    let app = app_with_parts(operations.clone(), None, 1);
    let path = format!("/api/v1/agent/session/{TERMINAL_ID}/input");
    let malformed = post_with(app.clone(), &path, Body::from("not-json")).await;
    assert_eq!(malformed.status(), StatusCode::BAD_REQUEST);
    assert_eq!(malformed.headers()["x-ratelimit-limit"], "1");
    assert_eq!(malformed.headers()["x-ratelimit-remaining"], "0");
    assert_eq!(malformed.headers()["x-ratelimit-policy"], "terminal");

    let refused = post_with(
        app,
        &path,
        Body::from(json!({"data":"must-not-write"}).to_string()),
    )
    .await;
    assert_eq!(refused.status(), StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(refused.headers()["x-ratelimit-policy"], "terminal");
    assert_eq!(refused.headers()["x-ratelimit-remaining"], "0");
    assert!(refused.headers().contains_key(header::RETRY_AFTER));
    let body = json_body(refused).await;
    assert_eq!(body["code"], "rate_limited");
    assert_eq!(body["bucket"], "terminal");
    assert_eq!(body["limit"], 1);
    assert_eq!(body["remaining"], 0);
    assert!(body["retryAfterMs"].as_u64().unwrap() >= 1);
    assert!(operations.state.lock().unwrap().writes.is_empty());

    let independent_server = app_with_parts(operations.clone(), None, 1);
    let accepted = post_with(
        independent_server,
        &path,
        Body::from(json!({"data":"independent"}).to_string()),
    )
    .await;
    assert_eq!(accepted.status(), StatusCode::OK);
    assert_eq!(accepted.headers()["x-ratelimit-policy"], "terminal");
    assert_eq!(operations.state.lock().unwrap().writes.len(), 1);

    let too_large = post_with(
        app_with(operations.clone(), None),
        &path,
        Body::from(vec![b' '; 1_000_001]),
    )
    .await;
    assert_eq!(too_large.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(too_large.headers()["x-ratelimit-policy"], "terminal");
    assert_eq!(
        json_body(too_large).await,
        json!({"ok":false,"error":"Request too large."})
    );
    assert_eq!(operations.state.lock().unwrap().writes.len(), 1);
}

#[tokio::test]
async fn agent_resources_and_terminal_launch_uses_provider_boundary_and_reclaims_write_failure() {
    let _process_guard = PROCESS_WIDE_FIXTURE.lock().await;
    let operations = Arc::new(MutationOperations::new());
    let response = post_with(
        app_with(operations.clone(), None),
        "/api/v1/agent/terminals",
        Body::from(
            json!({
                "projectId": PROJECT_ID,
                "agentProfile": "claude-local-main",
                "task": "  fix it  ",
                "resumeSessionId": "native-1"
            })
            .to_string(),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(json_body(response).await["launched"], true);
    {
        let state = operations.state.lock().unwrap();
        assert_eq!(state.writes.len(), 1);
        assert_eq!(
            state.writes[0]["data"],
            "launch claude-local-main --task   fix it   --resume native-1\r"
        );
        assert_eq!(state.writes[0]["source"], "automation");
        assert_eq!(state.writes[0]["waitForShellReady"], true);
    }

    let operations = Arc::new(MutationOperations::new());
    operations.state.lock().unwrap().fail_writes = 1;
    let response = post_with(
        app_with(operations.clone(), None),
        "/api/v1/agent/terminals",
        Body::from(json!({"projectId":PROJECT_ID,"agentProfile":"claude-local-main"}).to_string()),
    )
    .await;
    assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(operations.state.lock().unwrap().close_calls, 1);
}
