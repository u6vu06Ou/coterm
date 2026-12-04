//! Shared optional-browser composition for desktop IPC, Web RPC, and Agent routes.
//!
//! Secret issue intentionally remains desktop-only. Every ordinary action goes
//! through the native registry; only the three legacy special contracts are
//! handled outside it. Construction is lazy; release builds enable the runtime
//! through the default `browser-sidecar` feature without starting it eagerly.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
};

use coterm_browser::{
    ApprovalMode, BrowserActionErrorCode, BrowserActionTransport, BrowserApprovalService,
    BrowserArtifactStore, BrowserDispatcher, BrowserFeatureGates, BrowserRuntime,
    BrowserRuntimePolicy, BrowserRuntimeTransport, BrowserSecretVault, BrowserServiceError,
    BrowserSidecarResources, BrowserWindowPlacementProvider, NativeBrowserArtifactHost,
    find_browser_action,
};
use coterm_contracts::ErrorEnvelope;
use coterm_core::{AppEventBus, ApprovalBroker, EventChannel, WorkspaceOperations};
use coterm_web::{
    agent_browser::SharedBrowserAgentHost,
    server::{WebOperationError, WebOperationOutcome},
};
use serde_json::{Value, json};

use crate::CommandRouter;

pub(crate) struct BrowserDesktopRuntime {
    operations: WorkspaceOperations,
    transport: Arc<dyn BrowserRuntimeTransport>,
    secrets: Arc<BrowserSecretVault>,
    agent_host: Arc<SharedBrowserAgentHost>,
    runtime: Option<Arc<BrowserRuntime>>,
    web_port: Arc<AtomicU16>,
    runtime_enabled: bool,
}

impl BrowserDesktopRuntime {
    pub(crate) fn production(
        operations: &WorkspaceOperations,
        approvals: Arc<ApprovalBroker>,
        resources: BrowserSidecarResources,
        web_port: Arc<AtomicU16>,
        events: &AppEventBus,
        runtime_enabled: bool,
        window_placement: BrowserWindowPlacementProvider,
    ) -> Arc<Self> {
        let store = Arc::new(BrowserArtifactStore::with_previews(
            operations.user_data_path(),
            operations.artifact_previews(),
        ));
        let root_operations = operations.clone();
        let port_provider = Arc::clone(&web_port);
        let event_bus = events.clone();
        let artifacts = Arc::new(
            NativeBrowserArtifactHost::new(store, Vec::new(), None)
                .with_dynamic_environment(
                    Arc::new(move || preview_roots(&root_operations)),
                    Arc::new(move || {
                        let port = port_provider.load(Ordering::Acquire);
                        (port != 0).then_some(port)
                    }),
                )
                .with_artifact_saved_listener(Arc::new(move |artifact| {
                    emit_artifact_saved(&event_bus, artifact)
                })),
        );
        let approval_operations = operations.clone();
        let browser_approvals = BrowserApprovalService::new()
            .with_broker(approvals.as_ref().clone())
            .with_approval_mode_provider(move || {
                approval_operations
                    .get_settings()
                    .ok()
                    .and_then(|settings| {
                        (settings["browserApproval"]["mode"].as_str() == Some("auto"))
                            .then_some(ApprovalMode::Auto)
                    })
                    .unwrap_or(ApprovalMode::Ask)
            });
        let policy_operations = operations.clone();
        let policy_port = Arc::clone(&web_port);
        let config_operations = operations.clone();
        let config_port = Arc::clone(&web_port);
        let runtime = Arc::new(BrowserRuntime::with_artifact_host_factory_and_policy(
            browser_approvals,
            artifacts,
            Arc::new(move || {
                policy_operations
                    .get_settings()
                    .map(|settings| {
                        desktop_session_policy(&policy_port, &settings, &window_placement)
                    })
                    .unwrap_or_default()
            }),
            move || {
                let settings = config_operations.get_settings().map_err(|_| {
                    BrowserServiceError::new(
                        BrowserActionErrorCode::NotEnabled,
                        "Browser settings are unavailable.",
                    )
                })?;
                sidecar_config(&resources, &config_operations, &config_port, &settings)
            },
        ));
        Self::from_parts(
            operations.clone(),
            runtime.clone(),
            runtime.secrets().clone(),
            Some(runtime),
            web_port,
            runtime_enabled,
        )
    }

    pub(crate) fn from_parts(
        operations: WorkspaceOperations,
        transport: Arc<dyn BrowserRuntimeTransport>,
        secrets: Arc<BrowserSecretVault>,
        runtime: Option<Arc<BrowserRuntime>>,
        web_port: Arc<AtomicU16>,
        runtime_enabled: bool,
    ) -> Arc<Self> {
        let gate_operations = operations.clone();
        let agent_host = Arc::new(
            SharedBrowserAgentHost::new(transport.clone())
                .with_live_feature_gates(move || feature_gates(&gate_operations, runtime_enabled)),
        );
        Arc::new(Self {
            operations,
            transport,
            secrets,
            agent_host,
            runtime,
            web_port,
            runtime_enabled,
        })
    }

    pub(crate) fn agent_host(&self) -> Arc<SharedBrowserAgentHost> {
        Arc::clone(&self.agent_host)
    }

    fn dispatcher(&self) -> BrowserDispatcher {
        let operations = self.operations.clone();
        let runtime_enabled = self.runtime_enabled;
        BrowserDispatcher::new(self.transport.clone())
            .with_live_feature_gates(move || feature_gates(&operations, runtime_enabled))
    }

    async fn dispatch(&self, action: &str, input: Value) -> Result<Value, BrowserServiceError> {
        self.dispatcher()
            .dispatch(action, input, BrowserActionTransport::Ipc)
            .await
    }

    fn open_artifact(&self, input: Value) -> Result<Value, BrowserServiceError> {
        let object = input
            .as_object()
            .ok_or_else(|| invalid("Invalid browser artifact."))?;
        let url = object
            .get("url")
            .and_then(Value::as_str)
            .filter(|url| utf16_len(url) <= 4_096 && !url.is_empty())
            .ok_or_else(|| invalid("Invalid browser artifact URL."))?;
        let url = normalized_http_url(url)?;
        Ok(json!({
            "kind": "browser",
            "mimeType": "text/uri-list",
            "path": url,
            "size": 0,
            "url": url,
        }))
    }

    /// Match the legacy direct-create behavior rather than applying the public
    /// session.create schema defaults (the explicit-mode probe depends on it).
    async fn open_in_agent(&self, input: Value) -> Result<Value, BrowserServiceError> {
        let target = input
            .get("target")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|target| !target.is_empty() && utf16_len(target) <= 4_096)
            .ok_or_else(|| invalid("Invalid browser target."))?
            .to_owned();
        if !self.runtime_enabled {
            return Ok(json!({"ok":false,"error":"Browser runtime is disabled."}));
        }
        let url = if target.starts_with("http:") || target.starts_with("https:") {
            normalized_http_url(&target)
        } else {
            self.local_preview_url(&target).await
        };
        let url = match url {
            Ok(url) => url,
            Err(error) => return Ok(json!({"ok":false,"error":error.message})),
        };
        let definition = find_browser_action("createSession", BrowserActionTransport::Ipc)
            .expect("session.create is a fixed registry action");
        let result = self
            .transport
            .execute(definition, json!({"url": url}))
            .await;
        Ok(match result {
            Ok(_) => json!({"ok":true}),
            Err(error) => json!({"ok":false,"error":error.message}),
        })
    }

    async fn local_preview_url(&self, target: &str) -> Result<String, BrowserServiceError> {
        let path = coterm_security::assert_existing_path(target)
            .await
            .map_err(|_| invalid("Browser preview file does not exist."))?;
        let html = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("html") || extension.eq_ignore_ascii_case("htm")
            });
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(|_| invalid("Browser preview file does not exist."))?;
        if !html || !metadata.is_file() {
            return Err(invalid("Browser preview requires an HTML file."));
        }
        let port = self.web_port.load(Ordering::Acquire);
        if port == 0 {
            return Err(BrowserServiceError::new(
                BrowserActionErrorCode::NotEnabled,
                "Browser preview needs Coterm's web server.",
            ));
        }
        let parent = path
            .parent()
            .ok_or_else(|| invalid("Browser preview directory is unavailable."))?;
        let token = self
            .operations
            .artifact_previews()
            .mint_html_grant(parent.to_path_buf());
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| invalid("Browser preview filename is unavailable."))?;
        let name = encode_path_segment(name);
        Ok(format!(
            "http://127.0.0.1:{port}/artifact-preview/{token}/{name}"
        ))
    }

    fn issue_secret(&self, input: Value) -> Result<Value, BrowserServiceError> {
        let object = input
            .as_object()
            .ok_or_else(|| invalid("Invalid browser secret."))?;
        let value = object
            .get("value")
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty() && utf16_len(value) <= 4_096)
            .ok_or_else(|| invalid("Invalid browser secret."))?;
        let ttl = match object.get("ttlMs") {
            None => 60_000,
            Some(value) => value
                .as_u64()
                .filter(|ttl| (1_000..=600_000).contains(ttl))
                .ok_or_else(|| invalid("Invalid browser secret TTL."))?,
        };
        let handle = self.secrets.issue(value, ttl);
        Ok(json!({"handle":handle,"expiresInMs":ttl}))
    }

    pub(crate) fn handles_web_method(method: &str) -> bool {
        matches!(method, "openBrowserArtifact" | "openInAgentBrowser")
            || web_action(method).is_some()
    }

    /// Bind the original general-RPC argument shapes. In particular, the public
    /// browser client sends `openInAgentBrowser(url)` as a scalar even though
    /// older Electron forwarding accidentally treated it as an object.
    pub(crate) async fn call_web(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Option<Result<WebOperationOutcome, BrowserServiceError>> {
        let first = args.first().cloned().unwrap_or(Value::Null);
        if method == "openBrowserArtifact" {
            return Some(self.open_artifact(first).map(WebOperationOutcome::Value));
        }
        if method == "openInAgentBrowser" {
            let input = if first.is_string() {
                json!({"target":first})
            } else {
                first
            };
            return Some(
                self.open_in_agent(input)
                    .await
                    .map(WebOperationOutcome::Value),
            );
        }
        let (action, argument) = web_action(method)?;
        let input = match argument {
            ActionArgument::None => Value::Null,
            ActionArgument::Input => first,
            ActionArgument::SessionId => json!({"sessionId":first}),
            ActionArgument::PageId => json!({"pageId":first}),
        };
        Some(self.dispatch(action, input).await.map(|value| {
            if value.is_null()
                && matches!(
                    method,
                    "closeBrowserSession" | "closeBrowserPage" | "browserStop"
                )
            {
                WebOperationOutcome::Undefined
            } else {
                WebOperationOutcome::Value(value)
            }
        }))
    }

    pub(crate) async fn shutdown(&self) {
        if let Some(runtime) = &self.runtime {
            runtime.shutdown().await;
        } else {
            self.secrets.clear();
        }
    }
}

pub(crate) fn register_browser_commands(
    router: &CommandRouter,
    runtime: &Arc<BrowserDesktopRuntime>,
) -> Result<(), ErrorEnvelope> {
    for (command, action, argument) in IPC_ACTIONS {
        let runtime = Arc::clone(runtime);
        router.register(command, move |input| {
            let runtime = Arc::clone(&runtime);
            let input = match argument {
                ActionArgument::None => Value::Null,
                ActionArgument::Input => input.get("input").cloned().unwrap_or(Value::Null),
                ActionArgument::SessionId => json!({"sessionId":input.get("sessionId")}),
                ActionArgument::PageId => json!({"pageId":input.get("pageId")}),
            };
            async move { runtime.dispatch(action, input).await.map_err(ipc_error) }
        })?;
    }
    for command in ["browser-artifact:open", "browser:secret:issue"] {
        let runtime = Arc::clone(runtime);
        router.register(command, move |input| {
            let runtime = Arc::clone(&runtime);
            let input = input.get("input").cloned().unwrap_or(Value::Null);
            let result = if command == "browser-artifact:open" {
                runtime.open_artifact(input)
            } else {
                runtime.issue_secret(input)
            };
            std::future::ready(result.map_err(ipc_error))
        })?;
    }
    let open_runtime = Arc::clone(runtime);
    router.register("browser:open-in-agent", move |input| {
        let runtime = Arc::clone(&open_runtime);
        async move { runtime.open_in_agent(input).await.map_err(ipc_error) }
    })?;
    Ok(())
}

#[derive(Clone, Copy)]
enum ActionArgument {
    None,
    Input,
    SessionId,
    PageId,
}

const IPC_ACTIONS: [(&str, &str, ActionArgument); 22] = [
    (
        "browser:session:create",
        "createSession",
        ActionArgument::Input,
    ),
    ("browser:session:list", "listSessions", ActionArgument::None),
    (
        "browser:session:close",
        "closeSession",
        ActionArgument::SessionId,
    ),
    ("browser:page:new", "newPage", ActionArgument::Input),
    ("browser:page:list", "listPages", ActionArgument::SessionId),
    ("browser:page:close", "closePage", ActionArgument::Input),
    ("browser:page:select", "selectPage", ActionArgument::Input),
    ("browser:navigate", "navigate", ActionArgument::Input),
    ("browser:back", "back", ActionArgument::PageId),
    ("browser:forward", "forward", ActionArgument::PageId),
    ("browser:reload", "reload", ActionArgument::PageId),
    ("browser:stop", "stop", ActionArgument::PageId),
    ("browser:snapshot", "snapshot", ActionArgument::Input),
    ("browser:click", "click", ActionArgument::Input),
    (
        "browser:click-coordinates",
        "clickCoordinates",
        ActionArgument::Input,
    ),
    ("browser:fill", "fill", ActionArgument::Input),
    ("browser:type", "type", ActionArgument::Input),
    ("browser:press", "press", ActionArgument::Input),
    ("browser:extract", "extract", ActionArgument::Input),
    (
        "browser:save-extraction",
        "saveExtraction",
        ActionArgument::Input,
    ),
    ("browser:search-index", "searchIndex", ActionArgument::Input),
    ("browser:screenshot", "screenshot", ActionArgument::Input),
];

fn web_action(method: &str) -> Option<(&'static str, ActionArgument)> {
    Some(match method {
        "createBrowserSession" => ("createSession", ActionArgument::Input),
        "listBrowserSessions" => ("listSessions", ActionArgument::None),
        "closeBrowserSession" => ("closeSession", ActionArgument::SessionId),
        "newBrowserPage" => ("newPage", ActionArgument::Input),
        "listBrowserPages" => ("listPages", ActionArgument::SessionId),
        "closeBrowserPage" => ("closePage", ActionArgument::Input),
        "selectBrowserPage" => ("selectPage", ActionArgument::Input),
        "navigateBrowser" => ("navigate", ActionArgument::Input),
        "browserBack" => ("back", ActionArgument::PageId),
        "browserForward" => ("forward", ActionArgument::PageId),
        "browserReload" => ("reload", ActionArgument::PageId),
        "browserStop" => ("stop", ActionArgument::PageId),
        "snapshotBrowser" => ("snapshot", ActionArgument::Input),
        "clickBrowser" => ("click", ActionArgument::Input),
        "clickBrowserCoordinates" => ("clickCoordinates", ActionArgument::Input),
        "fillBrowser" => ("fill", ActionArgument::Input),
        "typeBrowser" => ("type", ActionArgument::Input),
        "pressBrowser" => ("press", ActionArgument::Input),
        "extractBrowser" => ("extract", ActionArgument::Input),
        "saveBrowserExtraction" => ("saveExtraction", ActionArgument::Input),
        "searchBrowserIndex" => ("searchIndex", ActionArgument::Input),
        "screenshotBrowser" => ("screenshot", ActionArgument::Input),
        _ => return None,
    })
}

fn preview_roots(operations: &WorkspaceOperations) -> Vec<PathBuf> {
    let mut roots = vec![
        std::env::temp_dir(),
        operations.user_data_path().to_path_buf(),
    ];
    let repository = operations.repository_handle();
    if let Ok(repository) = repository.lock()
        && let Ok(projects) = repository.list_projects()
    {
        roots.extend(
            projects
                .into_iter()
                .map(|project| PathBuf::from(project.workspace_path)),
        );
    }
    roots.sort();
    roots.dedup();
    roots
}

fn feature_gates(operations: &WorkspaceOperations, runtime_enabled: bool) -> BrowserFeatureGates {
    let settings = operations.get_settings().unwrap_or(Value::Null);
    BrowserFeatureGates {
        runtime_enabled,
        p0: settings["browser"]["superpowersP0"]
            .as_bool()
            .unwrap_or(true),
        p1: settings["browser"]["superpowersP1"]
            .as_bool()
            .unwrap_or(true),
    }
}

fn sidecar_config(
    resources: &BrowserSidecarResources,
    operations: &WorkspaceOperations,
    web_port: &AtomicU16,
    settings: &Value,
) -> Result<coterm_browser::BrowserSidecarConfig, BrowserServiceError> {
    let user_data = operations.user_data_path().to_str().ok_or_else(|| {
        BrowserServiceError::new(
            BrowserActionErrorCode::NotEnabled,
            "Browser user data directory is unavailable.",
        )
    })?;
    let policy = sidecar_policy(web_port, settings);
    let port = policy.loopback_port.unwrap_or(0).to_string();
    Ok(resources.config("node")?.with_environment(
        std::env::vars().chain([
            (
                "COTERM_BROWSER_USER_DATA_DIR".to_owned(),
                user_data.to_owned(),
            ),
            (
                "COTERM_BROWSER_WORKSPACE_ROOT".to_owned(),
                user_data.to_owned(),
            ),
            (
                "COTERM_BROWSER_ALLOW_PRIVATE".to_owned(),
                if policy.allow_private_network {
                    "1"
                } else {
                    "0"
                }
                .to_owned(),
            ),
            (
                "COTERM_BROWSER_ALLOW_HOSTS".to_owned(),
                policy.allow_hosts.join(","),
            ),
            ("COTERM_BROWSER_PORT".to_owned(), port),
        ]),
    ))
}

fn sidecar_policy(web_port: &AtomicU16, settings: &Value) -> BrowserRuntimePolicy {
    let mode = settings["browserNetwork"]["mode"]
        .as_str()
        .unwrap_or("block");
    let allow_private_network = std::env::var("COTERM_BROWSER_ALLOW_PRIVATE")
        .ok()
        .map(|value| value == "1")
        .unwrap_or(mode == "allow-private");
    let env_hosts = std::env::var("COTERM_BROWSER_ALLOW_HOSTS").unwrap_or_default();
    let mut allow_hosts = if env_hosts.trim().is_empty() {
        if mode == "allow-hosts" {
            settings["browserNetwork"]["allowHosts"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|host| host.chars().take(259).collect::<String>())
                .filter(|host| !host.is_empty())
                .collect::<Vec<_>>()
        } else {
            Vec::new()
        }
    } else {
        env_hosts
            .split(',')
            .map(str::trim)
            .filter(|host| !host.is_empty())
            .map(|host| host.chars().take(259).collect::<String>())
            .collect()
    };
    // Reserve two callback slots for the app's own loopback preview authority;
    // user input can never evict these or overflow the typed protocol limit.
    allow_hosts.truncate(254);
    let loopback_port = match web_port.load(Ordering::Acquire) {
        0 => None,
        port => Some(port),
    };
    if let Some(port) = loopback_port {
        allow_hosts.push(format!("127.0.0.1:{port}"));
        allow_hosts.push(format!("localhost:{port}"));
    }
    allow_hosts.sort();
    allow_hosts.dedup();
    BrowserRuntimePolicy {
        allow_private_network,
        allow_hosts,
        loopback_port,
        ..BrowserRuntimePolicy::default()
    }
}

fn desktop_session_policy(
    web_port: &AtomicU16,
    settings: &Value,
    placement: &BrowserWindowPlacementProvider,
) -> BrowserRuntimePolicy {
    let mut policy = sidecar_policy(web_port, settings);
    policy.popout_window = settings["agentBrowserWindow"].as_str().unwrap_or("popout") == "popout";
    policy.new_session_auto_grant = settings["agentBrowserFullAccess"].as_bool() == Some(true);
    policy.window_placement = if policy.popout_window {
        placement()
    } else {
        None
    };
    policy
}

fn emit_artifact_saved(events: &AppEventBus, artifact: coterm_browser::BrowserArtifactSaved) {
    if let Ok(payload) = serde_json::to_value(artifact) {
        events.emit(EventChannel::BrowserArtifactSaved, payload);
    }
}

pub(crate) fn web_error(error: BrowserServiceError) -> WebOperationError {
    WebOperationError::with_code(error.code.as_str(), error.message)
}

fn ipc_error(error: BrowserServiceError) -> ErrorEnvelope {
    ErrorEnvelope::new(error.code.as_str(), error.message)
}

fn invalid(message: &'static str) -> BrowserServiceError {
    BrowserServiceError::new(BrowserActionErrorCode::InvalidInput, message)
}

fn normalized_http_url(value: &str) -> Result<String, BrowserServiceError> {
    let url = url::Url::parse(value).map_err(|_| invalid("Invalid HTTP(S) URL."))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(invalid("Invalid HTTP(S) URL."));
    }
    Ok(url.to_string())
}

fn encode_path_segment(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            encoded.push(char::from(byte));
        } else {
            encoded.push('%');
            encoded.push_str(&format!("{byte:02X}"));
        }
    }
    encoded
}

fn utf16_len(value: &str) -> usize {
    value.encode_utf16().count()
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) mod live_tests {
    use std::{
        collections::{HashSet, VecDeque},
        fs,
        time::Duration,
    };

    use coterm_storage::Repository;
    use tempfile::TempDir;

    use super::*;

    static LIVE_BROWSER_TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Shared fixture for opt-in desktop lifecycle acceptance. Only tests use
    /// this composition; production still discovers monitors through Tauri.
    pub(crate) struct LiveBrowserFixture {
        pub(crate) approvals: Arc<ApprovalBroker>,
        pub(crate) browser: Arc<BrowserDesktopRuntime>,
        pub(crate) owner: Arc<BrowserRuntime>,
        pub(crate) operations: WorkspaceOperations,
        pub(crate) router: CommandRouter,
        browser_root: PathBuf,
        _temp: TempDir,
        _serial_test: tokio::sync::MutexGuard<'static, ()>,
    }

    impl LiveBrowserFixture {
        pub(crate) async fn new() -> Self {
            // Process-tree assertions are intentionally strict. Serialize the
            // two tests in this binary instead of relying on a command-line flag.
            let serial_test = LIVE_BROWSER_TEST_LOCK.lock().await;
            let application_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .expect("src-tauri has a repository parent")
                .to_path_buf();
            let browser_root = std::env::var_os("PLAYWRIGHT_BROWSERS_PATH")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
                .map(|path| {
                    fs::canonicalize(path).expect("the isolated browser installation must exist")
                })
                .expect("set PLAYWRIGHT_BROWSERS_PATH to an absolute, isolated installation");
            let target_root = fs::canonicalize(application_root.join("target"))
                .expect("the repository target directory must exist");
            assert!(
                browser_root.starts_with(target_root),
                "desktop Chromium acceptance requires a browser installed under the repository target/"
            );
            let temp = TempDir::new().unwrap();
            let events = AppEventBus::default();
            let operations = WorkspaceOperations::new(
                Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
                "live-browser-desktop-test",
                temp.path(),
                events.clone(),
            );
            operations
                .set_settings(json!({
                    "agentBrowserWindow": "popout",
                    "agentBrowserFullAccess": true,
                }))
                .unwrap();
            let resources = BrowserSidecarResources::development(&application_root);
            assert!(
                resources.script_path().is_file(),
                "run `npm run build:browser-sidecar` before desktop Chromium acceptance"
            );
            let approvals = Arc::new(ApprovalBroker::new());
            let browser = BrowserDesktopRuntime::production(
                &operations,
                approvals.clone(),
                resources,
                Arc::new(AtomicU16::new(0)),
                &events,
                true,
                Arc::new(|| {
                    Some(coterm_browser::BrowserWindowPlacement {
                        x: 40,
                        y: 40,
                        width: 900,
                        height: 700,
                    })
                }),
            );
            let owner = Arc::clone(
                browser
                    .runtime
                    .as_ref()
                    .expect("production desktop composition owns the browser runtime"),
            );
            let router = CommandRouter::default();
            register_browser_commands(&router, &browser).unwrap();
            Self {
                approvals,
                browser,
                owner,
                operations,
                router,
                browser_root,
                _temp: temp,
                _serial_test: serial_test,
            }
        }

        pub(crate) async fn create_popout_session(&self) -> Value {
            let session = self
                .router
                .invoke(
                    "browser:session:create",
                    json!({"input":{"persistent":false}}),
                )
                .await
                .unwrap();
            assert_eq!(session["status"], "ready");
            assert_eq!(session["mode"], "headed");
            assert_eq!(session["approvalGranted"], true);
            assert!(
                self.owned_chromium(true).into_iter().any(|pid| {
                    fs::read(format!("/proc/{pid}/cmdline"))
                        .is_ok_and(|command| !command.windows(7).any(|part| part == b"--type="))
                }),
                "the production popout must launch a real root Chromium process"
            );
            session
        }

        pub(crate) async fn assert_chromium_stopped(&self) {
            for _ in 0..100 {
                let remaining = self.owned_chromium(false);
                if remaining.is_empty() {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            panic!(
                "desktop lifecycle left Chromium descendant processes running: {:?}",
                self.owned_chromium(false)
            );
        }

        pub(crate) async fn assert_owner_rejects_work(&self, expected_gate: &str) {
            let error = self
                .router
                .invoke("browser:session:list", json!({}))
                .await
                .unwrap_err();
            assert_eq!(error.error.code, expected_gate);
            let error = self
                .owner
                .execute(
                    find_browser_action("listSessions", BrowserActionTransport::Ipc).unwrap(),
                    json!({}),
                )
                .await
                .unwrap_err();
            assert_eq!(error.code, BrowserActionErrorCode::BrowserCrashed);
            assert!(
                self.owner.approvals().granted_session_ids().is_empty(),
                "desktop cleanup must revoke browser approval grants"
            );
        }

        fn owned_chromium(&self, full_chrome_only: bool) -> Vec<u32> {
            descendant_processes()
                .into_iter()
                .filter(|pid| {
                    let Ok(executable) = fs::read_link(format!("/proc/{pid}/exe")) else {
                        return false;
                    };
                    executable.starts_with(&self.browser_root)
                        && executable.file_name().is_some_and(|name| {
                            name == "chrome"
                                || (!full_chrome_only && name == "chrome-headless-shell")
                        })
                })
                .collect()
        }
    }

    fn descendant_processes() -> Vec<u32> {
        let mut pending = VecDeque::from([std::process::id()]);
        let mut visited = HashSet::new();
        let mut descendants = Vec::new();
        while let Some(parent) = pending.pop_front() {
            if !visited.insert(parent) {
                continue;
            }
            let tasks = match fs::read_dir(if parent == std::process::id() {
                "/proc/self/task".to_owned()
            } else {
                format!("/proc/{parent}/task")
            }) {
                Ok(tasks) => tasks,
                Err(_) => continue,
            };
            for task in tasks.flatten() {
                let Ok(children) = fs::read_to_string(task.path().join("children")) else {
                    continue;
                };
                for child in children
                    .split_whitespace()
                    .filter_map(|pid| pid.parse().ok())
                {
                    pending.push_back(child);
                    descendants.push(child);
                }
            }
        }
        descendants
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use async_trait::async_trait;
    use coterm_browser::{BrowserArtifactSaved, BrowserRuntimeTransport};
    use coterm_storage::Repository;
    use coterm_web::{agent_browser::BrowserAgentHost, server::WebOperationOutcome};
    use tempfile::TempDir;

    use super::*;

    #[derive(Default)]
    struct RecordingTransport {
        calls: Mutex<Vec<(String, Value)>>,
    }

    impl RecordingTransport {
        fn calls(&self) -> Vec<(String, Value)> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    #[async_trait]
    impl BrowserRuntimeTransport for RecordingTransport {
        async fn execute(
            &self,
            action: &coterm_browser::BrowserActionDefinition,
            input: Value,
        ) -> Result<Value, BrowserServiceError> {
            self.calls
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push((action.id.clone(), input.clone()));
            Ok(json!({"action":action.id,"input":input}))
        }
    }

    struct Fixture {
        _temp: TempDir,
        operations: WorkspaceOperations,
        events: AppEventBus,
        port: Arc<AtomicU16>,
    }

    impl Fixture {
        fn new() -> Self {
            let temp = TempDir::new().unwrap();
            let operations = WorkspaceOperations::new(
                Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
                "test",
                temp.path(),
                AppEventBus::default(),
            );
            Self {
                _temp: temp,
                operations,
                events: AppEventBus::default(),
                port: Arc::new(AtomicU16::new(18_082)),
            }
        }

        fn runtime(
            &self,
            transport: Arc<RecordingTransport>,
            runtime_enabled: bool,
        ) -> Arc<BrowserDesktopRuntime> {
            BrowserDesktopRuntime::from_parts(
                self.operations.clone(),
                transport,
                Arc::new(BrowserSecretVault::new()),
                None,
                Arc::clone(&self.port),
                runtime_enabled,
            )
        }
    }

    const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";
    const PAGE_ID: &str = "22222222-2222-4222-8222-222222222222";

    #[tokio::test]
    async fn ipc_web_and_agent_routes_share_validated_transport() {
        let fixture = Fixture::new();
        let transport = Arc::new(RecordingTransport::default());
        let runtime = fixture.runtime(transport.clone(), true);
        let router = CommandRouter::default();
        register_browser_commands(&router, &runtime).unwrap();

        router
            .invoke("browser:session:list", json!({}))
            .await
            .unwrap();
        router
            .invoke("browser:session:close", json!({"sessionId":SESSION_ID}))
            .await
            .unwrap();
        router
            .invoke("browser:back", json!({"pageId":PAGE_ID}))
            .await
            .unwrap();
        let calls = transport.calls();
        assert_eq!(calls[0], ("session.list".to_owned(), json!({})));
        assert_eq!(
            calls[1],
            ("session.close".to_owned(), json!({"sessionId":SESSION_ID}))
        );
        assert_eq!(
            calls[2],
            ("page.back".to_owned(), json!({"pageId":PAGE_ID}))
        );

        let result = runtime
            .call_web("openInAgentBrowser", vec![json!("https://example.com")])
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(result, WebOperationOutcome::Value(ref value) if value["ok"] == true));
        let calls = transport.calls();
        assert_eq!(calls.last().unwrap().0, "session.create");
        assert_eq!(
            calls.last().unwrap().1,
            json!({"url":"https://example.com/"})
        );
        assert!(calls.last().unwrap().1.get("mode").is_none());

        runtime
            .agent_host()
            .dispatch(
                "listSessions",
                BrowserActionTransport::Http,
                json!({}),
                None,
            )
            .await
            .unwrap();
        assert_eq!(transport.calls().last().unwrap().0, "session.list");
        assert!(!BrowserDesktopRuntime::handles_web_method(
            "issueBrowserSecret"
        ));
    }

    #[tokio::test]
    async fn special_contracts_preserve_metadata_local_previews_and_secret_bounds() {
        let fixture = Fixture::new();
        let transport = Arc::new(RecordingTransport::default());
        let runtime = fixture.runtime(transport.clone(), true);
        let router = CommandRouter::default();
        register_browser_commands(&router, &runtime).unwrap();

        let artifact = router
            .invoke(
                "browser-artifact:open",
                json!({"input":{"url":"https://example.com"}}),
            )
            .await
            .unwrap();
        assert_eq!(artifact["kind"], "browser");
        assert_eq!(artifact["mimeType"], "text/uri-list");
        assert_eq!(artifact["path"], "https://example.com/");
        assert_eq!(artifact["url"], artifact["path"]);
        assert_eq!(artifact["size"], 0);
        assert!(
            router
                .invoke(
                    "browser-artifact:open",
                    json!({"input":{"url":"file:///etc/passwd"}}),
                )
                .await
                .is_err()
        );
        assert!(transport.calls().is_empty());

        let html = fixture._temp.path().join("page with spaces.html");
        std::fs::write(&html, "<h1>Local</h1>").unwrap();
        let opened = router
            .invoke(
                "browser:open-in-agent",
                json!({"target":html.to_string_lossy()}),
            )
            .await
            .unwrap();
        assert_eq!(opened, json!({"ok":true}));
        let url = transport.calls().last().unwrap().1["url"]
            .as_str()
            .unwrap()
            .to_owned();
        assert!(url.starts_with("http://127.0.0.1:18082/artifact-preview/"));
        assert!(url.ends_with("/page%20with%20spaces.html"));
        fixture.port.store(0, Ordering::Release);
        let failed = router
            .invoke(
                "browser:open-in-agent",
                json!({"target":html.to_string_lossy()}),
            )
            .await
            .unwrap();
        assert_eq!(failed["ok"], false);

        let secret = router
            .invoke(
                "browser:secret:issue",
                json!({"input":{"value":" exact secret value ","ttlMs":1000}}),
            )
            .await
            .unwrap();
        assert_eq!(secret["expiresInMs"], 1_000);
        let handle = secret["handle"].as_str().unwrap();
        assert!(handle.starts_with("secret://"));
        assert!(!handle.contains("secret value"));
        assert_eq!(
            runtime.secrets.resolve(handle).unwrap(),
            " exact secret value "
        );
        for input in [
            json!({"value":""}),
            json!({"value":"secret","ttlMs":999}),
            json!({"value":"secret","ttlMs":null}),
        ] {
            assert!(
                router
                    .invoke("browser:secret:issue", json!({"input":input}))
                    .await
                    .is_err()
            );
        }
        runtime.shutdown().await;
        assert!(runtime.secrets.resolve(handle).is_err());
    }

    #[tokio::test]
    async fn runtime_default_gate_and_live_p0_settings_fail_before_transport() {
        let fixture = Fixture::new();
        let disabled_transport = Arc::new(RecordingTransport::default());
        let disabled = fixture.runtime(disabled_transport.clone(), false);
        let error = disabled
            .dispatch("listSessions", Value::Null)
            .await
            .unwrap_err();
        assert_eq!(error.code, BrowserActionErrorCode::PolicyDenied);
        assert!(disabled_transport.calls().is_empty());
        assert!(
            disabled
                .issue_secret(json!({"value":"still-local"}))
                .is_ok()
        );

        let transport = Arc::new(RecordingTransport::default());
        let runtime = fixture.runtime(transport.clone(), true);
        fixture
            .operations
            .set_settings(json!({"browser":{"superpowersP0":false}}))
            .unwrap();
        let error = runtime
            .agent_host()
            .dispatch(
                "waitFor",
                BrowserActionTransport::Http,
                json!({
                    "pageId":PAGE_ID,
                    "condition":"networkidle",
                    "timeoutMs":1000,
                }),
                None,
            )
            .await
            .unwrap_err();
        assert_eq!(error.code, BrowserActionErrorCode::PolicyDenied);
        assert!(transport.calls().is_empty());
        fixture
            .operations
            .set_settings(json!({"browser":{"superpowersP0":true}}))
            .unwrap();
        runtime
            .agent_host()
            .dispatch(
                "waitFor",
                BrowserActionTransport::Http,
                json!({
                    "pageId":PAGE_ID,
                    "condition":"networkidle",
                    "timeoutMs":1000,
                }),
                None,
            )
            .await
            .unwrap();
        assert_eq!(transport.calls().len(), 1);
    }

    #[test]
    fn runtime_policy_rebinds_loopback_and_refreshes_network_settings() {
        let port = AtomicU16::new(18_090);
        let settings = json!({
            "browserNetwork":{"mode":"allow-hosts","allowHosts":["example.com"]}
        });
        let first = sidecar_policy(&port, &settings);
        assert_eq!(first.loopback_port, Some(18_090));
        assert!(first.allow_hosts.contains(&"example.com".to_owned()));
        assert!(first.allow_hosts.contains(&"127.0.0.1:18090".to_owned()));
        assert!(first.allow_hosts.contains(&"localhost:18090".to_owned()));
        port.store(18_091, Ordering::Release);
        let refreshed = sidecar_policy(
            &port,
            &json!({"browserNetwork":{"mode":"allow-private","allowHosts":[]}}),
        );
        assert!(refreshed.allow_private_network);
        assert_eq!(refreshed.loopback_port, Some(18_091));
        assert!(!refreshed.allow_hosts.contains(&"example.com".to_owned()));
        assert!(
            !refreshed
                .allow_hosts
                .iter()
                .any(|host| host.ends_with(":18090"))
        );
        assert!(
            refreshed
                .allow_hosts
                .contains(&"localhost:18091".to_owned())
        );
    }

    #[test]
    fn desktop_window_and_full_access_policy_refresh_without_action_input() {
        let port = AtomicU16::new(18_090);
        let placement: BrowserWindowPlacementProvider = Arc::new(|| {
            Some(coterm_browser::BrowserWindowPlacement {
                x: 1920,
                y: 0,
                width: 1920,
                height: 1042,
            })
        });
        let defaults = desktop_session_policy(&port, &json!({}), &placement);
        assert!(defaults.popout_window);
        assert!(!defaults.new_session_auto_grant);
        assert_eq!(defaults.window_placement.unwrap().x, 1920);

        let embedded = desktop_session_policy(
            &port,
            &json!({"agentBrowserWindow":"embedded","agentBrowserFullAccess":true}),
            &placement,
        );
        assert!(!embedded.popout_window);
        assert!(embedded.new_session_auto_grant);
        assert_eq!(embedded.window_placement, None);
    }

    #[tokio::test]
    async fn screenshot_listener_emits_only_the_bounded_metadata() {
        let fixture = Fixture::new();
        let mut events = fixture.events.subscribe();
        emit_artifact_saved(
            &fixture.events,
            BrowserArtifactSaved {
                path: "/tmp/screenshot.png".to_owned(),
                page_url: "https://example.com".to_owned(),
                title: "Example".to_owned(),
                saved_at: "2026-11-22T00:00:00.000Z".to_owned(),
            },
        );
        let event = events.recv().await.unwrap();
        assert_eq!(event.channel, EventChannel::BrowserArtifactSaved);
        assert_eq!(
            event.payload,
            json!({
                "path":"/tmp/screenshot.png",
                "pageUrl":"https://example.com",
                "title":"Example",
                "savedAt":"2026-11-22T00:00:00.000Z",
            })
        );
    }
}
