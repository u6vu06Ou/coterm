//! Main-owned native file dialogs, SQLite backup/restore, and relaunch coordination.
//!
//! Renderer callers choose no paths directly. The native host returns each
//! user-approved path, while storage retains validation and rollback ownership.

use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use chrono::Utc;
use coterm_contracts::ErrorEnvelope;
use coterm_core::{
    ApprovalBroker, DefaultWorkspaceOptions, DesktopOperations, WorkspaceError,
    WorkspaceOperations, resolve_default_workspace_path,
};
use serde_json::{Value, json};
use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_dialog::DialogExt;
use tokio::task::JoinError;

use crate::{CommandRouter, terminal_bridge::TerminalBridge};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum DialogKind {
    SaveFile,
    OpenFile,
    OpenFiles,
    OpenDirectory,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DialogRequest {
    kind: DialogKind,
    title: String,
    default_directory: PathBuf,
    file_name: Option<String>,
    filter_name: Option<&'static str>,
    extensions: &'static [&'static str],
}

#[async_trait]
trait DesktopDataHost: Send + Sync + 'static {
    fn choose(&self, request: DialogRequest) -> Result<Option<PathBuf>, ErrorEnvelope>;
    fn choose_files(&self, request: DialogRequest) -> Result<Vec<PathBuf>, ErrorEnvelope>;
    fn documents_dir(&self) -> Result<PathBuf, ErrorEnvelope>;
    fn home_dir(&self) -> Result<PathBuf, ErrorEnvelope>;
    async fn prepare_restore(&self) -> Result<(), ErrorEnvelope>;
    fn schedule_relaunch(&self, delay: Duration);
}

struct NativeDesktopDataHost<R: Runtime> {
    app: AppHandle<R>,
    terminals: TerminalBridge,
    approvals: Arc<ApprovalBroker>,
    browser: Arc<crate::browser_commands::BrowserDesktopRuntime>,
    relaunch_task: Mutex<Option<tauri::async_runtime::JoinHandle<()>>>,
}

impl<R: Runtime> NativeDesktopDataHost<R> {
    fn new(
        app: AppHandle<R>,
        terminals: TerminalBridge,
        approvals: Arc<ApprovalBroker>,
        browser: Arc<crate::browser_commands::BrowserDesktopRuntime>,
    ) -> Self {
        Self {
            app,
            terminals,
            approvals,
            browser,
            relaunch_task: Mutex::new(None),
        }
    }
}

#[async_trait]
impl<R: Runtime> DesktopDataHost for NativeDesktopDataHost<R> {
    fn choose(&self, request: DialogRequest) -> Result<Option<PathBuf>, ErrorEnvelope> {
        let mut dialog = self
            .app
            .dialog()
            .file()
            .set_title(request.title)
            .set_directory(request.default_directory);
        if let Some(file_name) = request.file_name {
            dialog = dialog.set_file_name(file_name);
        }
        if let Some(filter_name) = request.filter_name {
            dialog = dialog.add_filter(filter_name, request.extensions);
        }
        let selected = match request.kind {
            DialogKind::SaveFile => dialog.blocking_save_file(),
            DialogKind::OpenFile => dialog.blocking_pick_file(),
            DialogKind::OpenFiles => dialog
                .blocking_pick_files()
                .and_then(|paths| paths.into_iter().next()),
            DialogKind::OpenDirectory => dialog.blocking_pick_folder(),
        };
        selected
            .map(|path| {
                path.into_path().map_err(|error| {
                    ErrorEnvelope::new("NATIVE_DIALOG_PATH_INVALID", error.to_string())
                })
            })
            .transpose()
    }

    fn choose_files(&self, request: DialogRequest) -> Result<Vec<PathBuf>, ErrorEnvelope> {
        self.app
            .dialog()
            .file()
            .set_title(request.title)
            .set_directory(request.default_directory)
            .blocking_pick_files()
            .unwrap_or_default()
            .into_iter()
            .map(|path| {
                path.into_path().map_err(|error| {
                    ErrorEnvelope::new("NATIVE_DIALOG_PATH_INVALID", error.to_string())
                })
            })
            .collect()
    }

    fn documents_dir(&self) -> Result<PathBuf, ErrorEnvelope> {
        self.app
            .path()
            .document_dir()
            .map_err(|error| ErrorEnvelope::new("NATIVE_DOCUMENTS_UNAVAILABLE", error.to_string()))
    }

    fn home_dir(&self) -> Result<PathBuf, ErrorEnvelope> {
        self.app
            .path()
            .home_dir()
            .map_err(|error| ErrorEnvelope::new("NATIVE_HOME_UNAVAILABLE", error.to_string()))
    }

    async fn prepare_restore(&self) -> Result<(), ErrorEnvelope> {
        // The restore command already excludes every new RPC. Drain browser work
        // before terminal/SQLite disposal; restart constructs a fresh owner, so
        // no pre-restore session, grant, secret, or sidecar can cross the ledger swap.
        self.approvals.cancel_all();
        if let Some(voice) = self
            .app
            .try_state::<crate::live_voice::NativePersistentVoice>()
        {
            voice.shutdown().await;
        }
        self.browser.shutdown().await;
        self.terminals.shutdown();
        if let Some(notifications) = self
            .app
            .try_state::<Arc<crate::notifications::AgentDoneToastService>>()
        {
            notifications.shutdown();
        }
        Ok(())
    }

    fn schedule_relaunch(&self, delay: Duration) {
        let mut scheduled = self
            .relaunch_task
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(previous) = scheduled.take() {
            previous.abort();
        }
        let app = self.app.clone();
        *scheduled = Some(tauri::async_runtime::spawn(async move {
            tokio::time::sleep(delay).await;
            app.restart();
        }));
    }
}

pub fn register_desktop_data_commands<R: Runtime>(
    router: &CommandRouter,
    workspace: &WorkspaceOperations,
    desktop: &DesktopOperations,
    app: AppHandle<R>,
    terminals: TerminalBridge,
    approvals: Arc<ApprovalBroker>,
    browser: Arc<crate::browser_commands::BrowserDesktopRuntime>,
) -> Result<(), ErrorEnvelope> {
    register_desktop_data_commands_with_host(
        router,
        workspace,
        desktop,
        Arc::new(NativeDesktopDataHost::new(
            app, terminals, approvals, browser,
        )),
    )
}

fn register_desktop_data_commands_with_host(
    router: &CommandRouter,
    workspace: &WorkspaceOperations,
    desktop: &DesktopOperations,
    host: Arc<dyn DesktopDataHost>,
) -> Result<(), ErrorEnvelope> {
    let restore_needs_relaunch = Arc::new(AtomicBool::new(false));

    let picker_workspace = workspace.clone();
    let picker_host = Arc::clone(&host);
    router.register("workspace:pick", move |_input| {
        let workspace = picker_workspace.clone();
        let host = Arc::clone(&picker_host);
        async move {
            let settings = workspace.get_settings().map_err(ErrorEnvelope::from)?;
            let repository = workspace.repository_handle();
            let candidates = {
                let repository = repository.lock().map_err(|_| workspace_unavailable())?;
                repository
                    .list_projects()
                    .map_err(WorkspaceError::from)
                    .map_err(ErrorEnvelope::from)?
                    .into_iter()
                    .map(|project| PathBuf::from(project.workspace_path))
                    .collect()
            };
            let home = host.home_dir()?;
            let default_directory = resolve_default_workspace_path(&DefaultWorkspaceOptions {
                configured: settings
                    .get("defaultWorkspacePath")
                    .and_then(Value::as_str)
                    .map(PathBuf::from),
                candidates,
                fallbacks: vec![host.documents_dir()?, home],
            });
            let request = DialogRequest {
                kind: DialogKind::OpenDirectory,
                title: dialog_title(
                    &settings,
                    "選擇專案工作目錄",
                    "Select project workspace folder",
                ),
                default_directory,
                file_name: None,
                filter_name: None,
                extensions: &[],
            };
            let Some(selected) = choose(host, request).await? else {
                return Ok(Value::Null);
            };
            let selected = path_text(&selected)?;
            let canonical = workspace
                .approve_workspace_path(&selected)
                .await
                .map_err(ErrorEnvelope::from)?;
            Ok(json!(path_text(Path::new(&canonical))?))
        }
    })?;

    let attachment_workspace = workspace.clone();
    let attachment_host = Arc::clone(&host);
    router.register("workspace:pick-files", move |_input| {
        let workspace = attachment_workspace.clone();
        let host = Arc::clone(&attachment_host);
        async move {
            let settings = workspace.get_settings().map_err(ErrorEnvelope::from)?;
            let request = DialogRequest {
                kind: DialogKind::OpenFiles,
                title: dialog_title(&settings, "選擇要附加的檔案", "Select files to attach"),
                default_directory: host.home_dir()?,
                file_name: None,
                filter_name: None,
                extensions: &[],
            };
            let paths = choose_files(host, request).await?;
            let paths = paths
                .iter()
                .map(|path| path_text(path))
                .collect::<Result<Vec<_>, _>>()?;
            Ok(json!(paths))
        }
    })?;

    let export_host = Arc::clone(&host);
    let export_desktop = desktop.clone();
    let export_workspace = workspace.clone();
    router.register("app:diagnostics:export", move |_input| {
        let host = Arc::clone(&export_host);
        let desktop = export_desktop.clone();
        let workspace = export_workspace.clone();
        async move {
            let settings = workspace.get_settings().map_err(ErrorEnvelope::from)?;
            let request = DialogRequest {
                kind: DialogKind::SaveFile,
                title: dialog_title(
                    &settings,
                    "匯出 Coterm 診斷資料",
                    "Export Coterm diagnostics",
                ),
                default_directory: host.documents_dir()?,
                file_name: Some(format!(
                    "ai-terminal-diagnostics-{}.json",
                    Utc::now().format("%Y-%m-%dT%H-%M-%S")
                )),
                filter_name: Some("JSON diagnostics"),
                extensions: &["json"],
            };
            let Some(destination) = choose(host, request).await? else {
                return Ok(Value::Null);
            };
            let diagnostics = desktop.diagnostics().await.map_err(ErrorEnvelope::from)?;
            let rendered = format!(
                "{}\n",
                serde_json::to_string_pretty(&diagnostics).map_err(|error| {
                    ErrorEnvelope::new("DIAGNOSTICS_SERIALIZE_FAILED", error.to_string())
                })?
            );
            tokio::fs::write(&destination, rendered)
                .await
                .map_err(|error| {
                    ErrorEnvelope::from(WorkspaceError::FileOperation(error.to_string()))
                })?;
            Ok(json!(path_text(&destination)?))
        }
    })?;

    let backup_host = Arc::clone(&host);
    let backup_workspace = workspace.clone();
    router.register("backup:create", move |_input| {
        let host = Arc::clone(&backup_host);
        let workspace = backup_workspace.clone();
        async move {
            let settings = workspace.get_settings().map_err(ErrorEnvelope::from)?;
            let request = DialogRequest {
                kind: DialogKind::SaveFile,
                title: dialog_title(
                    &settings,
                    "備份 Coterm 本機資料",
                    "Back up Coterm local data",
                ),
                default_directory: host.documents_dir()?,
                file_name: Some(format!(
                    "ai-terminal-backup-{}.sqlite",
                    Utc::now().format("%Y-%m-%d")
                )),
                filter_name: Some("Coterm SQLite backup"),
                extensions: &["sqlite"],
            };
            let Some(destination) = choose(host, request).await? else {
                return Ok(Value::Null);
            };
            let repository = workspace.repository_handle();
            let backup_destination = destination.clone();
            blocking(move || {
                let repository = repository.lock().map_err(|_| workspace_unavailable())?;
                tauri::async_runtime::block_on(repository.backup(&backup_destination))
                    .map_err(WorkspaceError::from)
                    .map_err(ErrorEnvelope::from)
            })
            .await?;
            Ok(json!(path_text(&destination)?))
        }
    })?;

    let restore_router = router.clone();
    let restore_host = Arc::clone(&host);
    let restore_workspace = workspace.clone();
    let restore_flag = Arc::clone(&restore_needs_relaunch);
    router.register("backup:restore", move |_input| {
        let router = restore_router.clone();
        let host = Arc::clone(&restore_host);
        let workspace = restore_workspace.clone();
        let restore_flag = Arc::clone(&restore_flag);
        async move {
            let settings = workspace.get_settings().map_err(ErrorEnvelope::from)?;
            let request = DialogRequest {
                kind: DialogKind::OpenFile,
                title: dialog_title(
                    &settings,
                    "還原 Coterm 本機資料",
                    "Restore Coterm local data",
                ),
                default_directory: host.documents_dir()?,
                file_name: None,
                filter_name: Some("Coterm SQLite backup"),
                extensions: &["sqlite", "db"],
            };
            let Some(source) = choose(Arc::clone(&host), request).await? else {
                return Ok(Value::Null);
            };
            router.prepare_restore().await?;
            restore_flag.store(true, Ordering::Release);
            struct FallbackRelaunch {
                host: Arc<dyn DesktopDataHost>,
            }
            impl Drop for FallbackRelaunch {
                fn drop(&mut self) {
                    self.host.schedule_relaunch(Duration::from_secs(5));
                }
            }
            let _fallback = FallbackRelaunch {
                host: Arc::clone(&host),
            };
            host.prepare_restore().await?;
            let repository = workspace.repository_handle();
            let restore_source = source.clone();
            blocking(move || {
                let mut repository = repository.lock().map_err(|_| workspace_unavailable())?;
                tauri::async_runtime::block_on(repository.restore(&restore_source))
                    .map_err(WorkspaceError::from)
                    .map_err(ErrorEnvelope::from)
            })
            .await?;
            Ok(json!(path_text(&source)?))
        }
    })?;

    router.register("backup:restore:relaunch", move |_input| {
        if restore_needs_relaunch.load(Ordering::Acquire) {
            host.schedule_relaunch(Duration::ZERO);
        }
        std::future::ready(Ok(Value::Null))
    })?;
    Ok(())
}

async fn choose(
    host: Arc<dyn DesktopDataHost>,
    request: DialogRequest,
) -> Result<Option<PathBuf>, ErrorEnvelope> {
    blocking(move || host.choose(request)).await
}

async fn choose_files(
    host: Arc<dyn DesktopDataHost>,
    request: DialogRequest,
) -> Result<Vec<PathBuf>, ErrorEnvelope> {
    blocking(move || host.choose_files(request)).await
}

async fn blocking<T>(
    operation: impl FnOnce() -> Result<T, ErrorEnvelope> + Send + 'static,
) -> Result<T, ErrorEnvelope>
where
    T: Send + 'static,
{
    tokio::task::spawn_blocking(operation)
        .await
        .map_err(join_error)?
}

fn join_error(error: JoinError) -> ErrorEnvelope {
    ErrorEnvelope::new(
        "DESKTOP_OPERATION_FAILED",
        format!("A native desktop operation failed: {error}"),
    )
}

fn workspace_unavailable() -> ErrorEnvelope {
    ErrorEnvelope::from(WorkspaceError::InvalidInput(
        "The workspace repository is unavailable.",
    ))
}

fn dialog_title(settings: &Value, zh_tw: &str, en_us: &str) -> String {
    if settings.get("locale").and_then(Value::as_str) == Some("en-US") {
        en_us.to_owned()
    } else {
        zh_tw.to_owned()
    }
}

fn path_text(path: &Path) -> Result<String, ErrorEnvelope> {
    dunce::simplified(path)
        .to_str()
        .map(ToOwned::to_owned)
        .ok_or_else(|| ErrorEnvelope::new("NATIVE_DIALOG_PATH_INVALID", "Path is not valid UTF-8."))
}

#[cfg(test)]
mod tests {
    use std::{collections::VecDeque, sync::Mutex};

    use coterm_contracts::dto::{CreateProjectInput, EventType};
    #[cfg(target_os = "linux")]
    use coterm_core::ProviderApprovalDecision;
    use coterm_core::{
        AppEventBus, DesktopLogger, DesktopProviderDiagnostics, LogLevel, WorkspaceResult,
    };
    use coterm_storage::{AppendEventInput, Repository};
    use serde_json::{Map, json};
    use tempfile::TempDir;
    use tokio::sync::Notify;

    use super::*;

    struct FakeHost {
        selections: Mutex<VecDeque<Option<PathBuf>>>,
        file_selections: Mutex<VecDeque<Vec<PathBuf>>>,
        requests: Mutex<Vec<DialogRequest>>,
        relaunches: Mutex<Vec<Duration>>,
        prepared: Mutex<usize>,
        documents: TempDir,
    }

    impl FakeHost {
        fn new() -> Self {
            Self {
                selections: Mutex::new(VecDeque::new()),
                file_selections: Mutex::new(VecDeque::new()),
                requests: Mutex::new(Vec::new()),
                relaunches: Mutex::new(Vec::new()),
                prepared: Mutex::new(0),
                documents: TempDir::new().unwrap(),
            }
        }

        fn select(&self, selection: Option<PathBuf>) {
            self.selections.lock().unwrap().push_back(selection);
        }

        fn select_files(&self, selection: Vec<PathBuf>) {
            self.file_selections.lock().unwrap().push_back(selection);
        }
    }

    #[async_trait]
    impl DesktopDataHost for FakeHost {
        fn choose(&self, request: DialogRequest) -> Result<Option<PathBuf>, ErrorEnvelope> {
            self.requests.lock().unwrap().push(request);
            Ok(self.selections.lock().unwrap().pop_front().unwrap_or(None))
        }

        fn choose_files(&self, request: DialogRequest) -> Result<Vec<PathBuf>, ErrorEnvelope> {
            self.requests.lock().unwrap().push(request);
            Ok(self
                .file_selections
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_default())
        }

        fn documents_dir(&self) -> Result<PathBuf, ErrorEnvelope> {
            Ok(self.documents.path().to_path_buf())
        }

        fn home_dir(&self) -> Result<PathBuf, ErrorEnvelope> {
            Ok(self.documents.path().join("home"))
        }

        async fn prepare_restore(&self) -> Result<(), ErrorEnvelope> {
            *self.prepared.lock().unwrap() += 1;
            Ok(())
        }

        fn schedule_relaunch(&self, delay: Duration) {
            self.relaunches.lock().unwrap().push(delay);
        }
    }

    struct StaticProviders;

    #[async_trait::async_trait]
    impl DesktopProviderDiagnostics for StaticProviders {
        async fn detect_providers(&self) -> WorkspaceResult<Value> {
            Ok(json!([{"id": "diagnostic-test-provider", "state": "online"}]))
        }
    }

    struct Harness {
        _temp: TempDir,
        router: CommandRouter,
        workspace: WorkspaceOperations,
        desktop: DesktopOperations,
        host: Arc<FakeHost>,
    }

    fn harness() -> Harness {
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            temp.path(),
            AppEventBus::default(),
        );
        let desktop = DesktopOperations::with_logger(
            workspace.clone(),
            Arc::new(DesktopLogger::new(temp.path(), Some(LogLevel::Debug))),
        )
        .with_provider_diagnostics(Arc::new(StaticProviders));
        let router = CommandRouter::default();
        let host = Arc::new(FakeHost::new());
        register_desktop_data_commands_with_host(&router, &workspace, &desktop, host.clone())
            .unwrap();
        Harness {
            _temp: temp,
            router,
            workspace,
            desktop,
            host,
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires xvfb, an isolated Chromium, and the generated production sidecar"]
    fn live_browser_restore_preparation_closes_popout_sidecar_and_secrets() {
        tauri::async_runtime::block_on(async {
            let fixture = crate::browser_commands::live_tests::LiveBrowserFixture::new().await;
            let outcome = tokio::time::timeout(Duration::from_secs(90), async {
                fixture.create_popout_session().await;
                let secret = fixture.owner.secrets().issue_default("pre-restore-only");
                let pending = fixture.approvals.request();
                let events = AppEventBus::default();
                let terminals = TerminalBridge::new(&fixture.operations, events).unwrap();
                let app = tauri::test::mock_app();
                let host = NativeDesktopDataHost::new(
                    app.handle().clone(),
                    terminals,
                    fixture.approvals.clone(),
                    fixture.browser.clone(),
                );

                fixture.router.prepare_restore().await.unwrap();
                host.prepare_restore().await.unwrap();

                assert_eq!(pending.decision.await, ProviderApprovalDecision::Cancel);
                fixture
                    .assert_owner_rejects_work("DATABASE_RESTORING")
                    .await;
                let error = fixture.owner.secrets().resolve(&secret).unwrap_err();
                assert_eq!(
                    error.code,
                    coterm_browser::BrowserActionErrorCode::SecretUnavailable
                );
            })
            .await;
            if outcome.is_err() {
                fixture.browser.shutdown().await;
            }
            fixture.assert_chromium_stopped().await;
            outcome.expect("Chromium-active restore preparation exceeded its 90-second deadline");
        });
    }

    #[tokio::test]
    async fn native_restore_permanently_closes_browser_owner_before_relaunch() {
        use coterm_browser::{
            BrowserActionErrorCode, BrowserActionTransport, BrowserApprovalService,
            BrowserArtifactStore, BrowserRuntime, BrowserRuntimeTransport, BrowserSidecarConfig,
            find_browser_action,
        };
        use std::sync::atomic::AtomicU16;

        let temp = TempDir::new().unwrap();
        let events = AppEventBus::default();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "test",
            temp.path(),
            events.clone(),
        );
        let terminals = TerminalBridge::new(&workspace, events).unwrap();
        let sidecar_script = temp.path().join("restore-must-not-spawn.mjs");
        let browser_runtime = Arc::new(BrowserRuntime::new(
            BrowserSidecarConfig::new("restore-must-not-spawn-node", &sidecar_script),
            Arc::new(BrowserArtifactStore::new(temp.path().join("browser"))),
            BrowserApprovalService::new(),
        ));
        let secrets = Arc::clone(browser_runtime.secrets());
        let secret = secrets.issue_default("pre-restore-only");
        let browser = crate::browser_commands::BrowserDesktopRuntime::from_parts(
            workspace,
            browser_runtime.clone(),
            secrets,
            Some(browser_runtime.clone()),
            Arc::new(AtomicU16::new(0)),
            true,
        );
        let app = tauri::test::mock_app();
        let host = NativeDesktopDataHost::new(
            app.handle().clone(),
            terminals,
            Arc::new(ApprovalBroker::new()),
            browser,
        );

        host.prepare_restore().await.unwrap();

        assert!(browser_runtime.secrets().resolve(&secret).is_err());
        let execute_result = browser_runtime
            .execute(
                find_browser_action("listSessions", BrowserActionTransport::Ipc).unwrap(),
                json!({}),
            )
            .await;
        assert_eq!(
            execute_result.unwrap_err().code,
            BrowserActionErrorCode::BrowserCrashed
        );
        assert!(!sidecar_script.exists());
    }

    #[tokio::test]
    async fn desktop_integration_shutdown_removes_restore_ack_only_during_teardown() {
        let harness = harness();
        harness.router.shutdown();
        assert_eq!(
            harness
                .router
                .invoke("backup:restore:relaunch", json!({}))
                .await
                .unwrap(),
            Value::Null
        );
        harness.router.finish_shutdown();
        let error = harness
            .router
            .invoke("backup:restore:relaunch", json!({}))
            .await
            .unwrap_err();
        assert_eq!(error.error.code, "COMMAND_UNAVAILABLE");
    }

    #[tokio::test]
    async fn desktop_integration_attachment_picker_returns_only_selected_paths() {
        let harness = harness();
        harness
            .workspace
            .set_settings(json!({"locale": "en-US"}))
            .unwrap();
        let first = harness._temp.path().join("alpha one.txt");
        let second = harness._temp.path().join("中文 🦀.md");
        harness
            .host
            .select_files(vec![first.clone(), second.clone()]);

        let selected = harness
            .router
            .invoke("workspace:pick-files", json!({}))
            .await
            .unwrap();
        assert_eq!(
            selected,
            json!([first.to_string_lossy(), second.to_string_lossy()])
        );
        assert!(
            !first.exists() && !second.exists(),
            "selection does not read or copy files"
        );

        harness.host.select_files(Vec::new());
        assert_eq!(
            harness
                .router
                .invoke("workspace:pick-files", json!({}))
                .await
                .unwrap(),
            json!([]),
            "cancel is an empty selection"
        );
        let requests = harness.host.requests.lock().unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|request| {
            request.kind == DialogKind::OpenFiles
                && request.title == "Select files to attach"
                && request.default_directory == harness.host.documents_dir().unwrap().join("home")
        }));
    }

    #[tokio::test]
    async fn desktop_integration_native_pickers_export_backup_and_one_time_workspace_grant() {
        let harness = harness();
        harness
            .workspace
            .set_settings(json!({"locale": "en-US"}))
            .unwrap();
        let workspace = harness._temp.path().join("workspace");
        std::fs::create_dir(&workspace).unwrap();
        harness.host.select(Some(workspace.clone()));
        let selected = harness
            .router
            .invoke("workspace:pick", json!({}))
            .await
            .unwrap();
        assert_eq!(selected, json!(workspace.to_string_lossy()));
        let requests = harness.host.requests.lock().unwrap().clone();
        assert_eq!(requests[0].kind, DialogKind::OpenDirectory);
        assert_eq!(requests[0].title, "Select project workspace folder");
        drop(requests);

        let project = json!({"name": "native", "workspacePath": workspace.to_string_lossy()});
        harness
            .workspace
            .create_project(project.clone())
            .await
            .unwrap();
        assert!(
            harness.workspace.create_project(project).await.is_err(),
            "picker approval is consumed exactly once"
        );

        let diagnostics = harness._temp.path().join("diagnostics.json");
        harness.host.select(Some(diagnostics.clone()));
        harness
            .router
            .invoke("app:diagnostics:export", json!({}))
            .await
            .unwrap();
        let exported = std::fs::read_to_string(diagnostics).unwrap();
        assert!(exported.ends_with('\n'));
        let exported = serde_json::from_str::<Value>(&exported).unwrap();
        assert_eq!(exported["appVersion"], "1.5.80-test");
        assert_eq!(exported["providers"][0]["id"], "diagnostic-test-provider");

        let backup = harness._temp.path().join("backup.sqlite");
        harness.host.select(Some(backup.clone()));
        let destination = harness
            .router
            .invoke("backup:create", json!({}))
            .await
            .unwrap();
        assert_eq!(destination, json!(backup.to_string_lossy()));
        let backup_db = Repository::open(backup).unwrap();
        assert_eq!(backup_db.database().schema_version().unwrap(), 18);
        drop(backup_db);

        harness.host.select(None);
        assert_eq!(
            harness
                .router
                .invoke("backup:create", json!({}))
                .await
                .unwrap(),
            Value::Null
        );
        let requests = harness.host.requests.lock().unwrap().clone();
        assert!(requests.iter().all(|request| request.title.is_ascii()));
        assert!(requests[1].file_name.as_ref().unwrap().ends_with(".json"));
        assert!(requests[2].file_name.as_ref().unwrap().ends_with(".sqlite"));
    }

    #[tokio::test]
    async fn desktop_integration_restore_replaces_live_ledger_disposes_and_relaunches() {
        let harness = harness();
        let backup = harness._temp.path().join("backup.sqlite");
        harness.host.select(Some(backup.clone()));
        harness
            .router
            .invoke("backup:create", json!({}))
            .await
            .unwrap();
        let conversation = {
            let repository = harness.workspace.repository_handle();
            let mut repository = repository.lock().unwrap();
            let project = repository
                .create_project(CreateProjectInput {
                    name: "restore".to_owned(),
                    workspace_path: "/workspace".to_owned(),
                })
                .unwrap();
            let conversation = repository
                .create_conversation(coterm_contracts::dto::CreateConversationInput {
                    project_id: project.id,
                    name: "before restore".to_owned(),
                    provider: "claude-official".to_owned(),
                })
                .unwrap();
            let turn_id = repository.start_turn(&conversation.id, None, None).unwrap();
            repository
                .append_event(AppendEventInput {
                    conversation_id: conversation.id.clone(),
                    turn_id,
                    provider_session_id: None,
                    turn_group_id: None,
                    event_type: EventType::UserMessage,
                    summary: "newer than backup".to_owned(),
                    payload: Map::new(),
                })
                .unwrap();
            conversation
        };
        assert_eq!(
            harness
                .workspace
                .list_events(&conversation.id)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );

        harness.host.select(Some(backup.clone()));
        let restored = harness
            .router
            .invoke("backup:restore", json!({}))
            .await
            .unwrap();
        assert_eq!(restored, json!(backup.to_string_lossy()));
        assert_eq!(*harness.host.prepared.lock().unwrap(), 1);
        assert_eq!(
            harness.host.relaunches.lock().unwrap().as_slice(),
            &[Duration::from_secs(5)]
        );
        assert_eq!(
            harness
                .workspace
                .list_events(&conversation.id)
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            0,
            "the repository itself was reopened from the restored SQLite file"
        );
        let gated = harness
            .router
            .invoke("app:diagnostics:export", json!({}))
            .await
            .unwrap_err();
        assert_eq!(gated.error.code, "DATABASE_RESTORING");
        assert_eq!(
            harness
                .router
                .invoke("backup:restore:relaunch", json!({}))
                .await
                .unwrap(),
            Value::Null
        );
        assert_eq!(
            harness.host.relaunches.lock().unwrap().as_slice(),
            &[Duration::from_secs(5), Duration::ZERO]
        );
    }

    #[tokio::test]
    async fn desktop_integration_restore_waits_for_active_commands_and_gates_new_work() {
        let harness = harness();
        let backup = harness._temp.path().join("backup.sqlite");
        harness.host.select(Some(backup.clone()));
        harness
            .router
            .invoke("backup:create", json!({}))
            .await
            .unwrap();

        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let slow_started = Arc::clone(&started);
        let slow_release = Arc::clone(&release);
        harness
            .router
            .register("app:bootstrap", move |_input| {
                let started = Arc::clone(&slow_started);
                let release = Arc::clone(&slow_release);
                async move {
                    started.notify_one();
                    release.notified().await;
                    Ok(Value::Null)
                }
            })
            .unwrap();
        let slow = tokio::spawn({
            let router = harness.router.clone();
            async move { router.invoke("app:bootstrap", json!({})).await }
        });
        started.notified().await;
        harness.host.select(Some(backup));
        let restore = tokio::spawn({
            let router = harness.router.clone();
            async move { router.invoke("backup:restore", json!({})).await }
        });
        tokio::time::timeout(Duration::from_secs(1), async {
            while !harness.router.is_restoring() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("restore gate should be claimed while the other command is active");
        let gated = harness
            .router
            .invoke("app:diagnostics:export", json!({}))
            .await
            .unwrap_err();
        assert!(!restore.is_finished());
        assert_eq!(*harness.host.prepared.lock().unwrap(), 0);
        assert_eq!(gated.error.code, "DATABASE_RESTORING");
        assert!(!slow.is_finished());
        release.notify_waiters();
        slow.await.unwrap().unwrap();
        restore.await.unwrap().unwrap();
        assert_eq!(*harness.host.prepared.lock().unwrap(), 1);
    }

    #[tokio::test]
    async fn desktop_integration_failed_restore_preserves_database_and_still_requests_restart() {
        let harness = harness();
        let invalid = harness._temp.path().join("invalid.sqlite");
        std::fs::write(&invalid, b"not a SQLite database").unwrap();
        harness.host.select(Some(invalid));
        assert!(
            harness
                .router
                .invoke("backup:restore", json!({}))
                .await
                .is_err()
        );
        assert_eq!(*harness.host.prepared.lock().unwrap(), 1);
        assert_eq!(
            harness.host.relaunches.lock().unwrap().as_slice(),
            &[Duration::from_secs(5)]
        );
        let diagnostics = harness.desktop.diagnostics().await.unwrap();
        assert_eq!(diagnostics["database"]["schemaVersion"], 18);
    }
}
