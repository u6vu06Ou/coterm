//! Coterm's Tauri 2 desktop shell.

pub mod agent_api_host;

mod browser_commands;
mod command_surface;
mod conversation_services;
mod desktop_data;
mod desktop_e2e;
mod desktop_integration;
mod desktop_window;
mod interaction_commands;
mod legacy_import;
mod live_voice;
mod notifications;
#[cfg(all(test, target_os = "linux"))]
mod optional_feature_failures;
mod provider_commands;
mod provider_runs;
mod pty_geometry;
mod remote_commands;
#[cfg(test)]
mod remote_cot_e2e;
mod remote_host;
mod remote_mailbox;
mod semantic_host;
mod sidebar_activity;
mod terminal_bridge;
mod terminal_read_aloud;
#[cfg(test)]
mod test_support;
mod usage;
mod voice_boundary;
mod voice_commands;
mod web_command_bridge;
mod web_renderer;
mod workspace_commands;

use std::path::PathBuf;

use command_surface::install_event_forwarding;
use coterm_core::{
    AppEventBus, DesktopOperations, GlobalLogger, WorkspaceOperations, WorktreeManager, init_logger,
};
use coterm_providers::{
    agent_shims::CodexTeamShimOptions, ensure_coterm_at_setup, resolve_codex_team_template_dir,
    resolve_coterm_at_template_dir,
};
use coterm_storage::Repository;
use tauri::{Manager, Runtime};
use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
use tauri_plugin_notification::NotificationExt;
use terminal_bridge::register_terminal_commands;
use tracing_subscriber::prelude::*;

pub use command_surface::CommandRouter;
pub use terminal_bridge::TerminalBridge;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
compile_error!("Coterm's Rust backend supports Linux and Windows targets only");

/// Starts the desktop shell with the fixed IPC surface and shared event bus.
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let _ = tracing_subscriber::registry().with(GlobalLogger).try_init();

    let events = AppEventBus::default();
    let router = CommandRouter::default();
    let launch_args = std::env::args().collect::<Vec<_>>();
    let summarize_at_launch = launch_args
        .iter()
        .any(|argument| argument == "--summarize-all");
    let window_state = desktop_window::DesktopWindowState::new(summarize_at_launch);
    let mut context = tauri::generate_context!();
    let window_config = desktop_window::configure_context(
        &mut context,
        &launch_args,
        std::env::var("COTERM_CHANNEL").ok().as_deref(),
        env!("CARGO_PKG_VERSION"),
    );
    let instance_state = window_state.clone();
    let instance_config = window_config.clone();
    let setup_window_config =
        desktop_window::should_open_desktop(&launch_args).then(|| window_config.clone());
    let setup_window_state = window_state.clone();
    let event_window_state = window_state;
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(
            move |app, args, _cwd| {
                desktop_window::single_instance_callback(
                    app,
                    args,
                    instance_state.clone(),
                    instance_config.clone(),
                );
            },
        ))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(router.clone())
        .manage(events.clone())
        .invoke_handler(command_surface::invoke_handler())
        .setup(move |app| {
            install_event_forwarding(app.handle(), &events);
            let app_version = app.package_info().version.to_string();
            let user_data_path =
                resolve_user_data_dir(app, &app_version).map_err(std::io::Error::other)?;
            let persistent_launcher_path = persistent_launcher_path_allowed(
                std::env::var_os("COTERM_USER_DATA_DIR").as_deref(),
                desktop_window::configured_beta_channel(
                    std::env::var("COTERM_CHANNEL").ok().as_deref(),
                    &app_version,
                    &app.config().identifier,
                ),
            );
            init_logger(&user_data_path, None);
            desktop_window::log_bootstrap_platform(
                &GlobalLogger,
                desktop_window::electron_platform(),
            );
            let beta = desktop_window::configured_beta_channel(
                std::env::var("COTERM_CHANNEL").ok().as_deref(),
                &app_version,
                &app.config().identifier,
            );
            let test_data_override =
                std::env::var_os("COTERM_USER_DATA_DIR").is_some_and(|path| !path.is_empty());
            if !beta && !test_data_override {
                // A stable Electron and this Rust build must never run against
                // the same port and data. The single-instance plugin alone does
                // not identify an Electron process's differently-named lock.
                match legacy_import::check_stable_web_port() {
                    Ok(()) => {}
                    Err(error) if error.is_held() => {
                        tracing::error!(
                            target = "coterm::desktop",
                            code = "legacySwitchOver.portInUse",
                            "Stable Agent API port is already occupied"
                        );
                        app.dialog()
                            .message(error.message())
                            .title("Coterm")
                            .kind(MessageDialogKind::Error)
                            .blocking_show();
                        app.handle().exit(2);
                        return Ok(());
                    }
                    Err(error) => {
                        // Bind errors other than AddrInUse do not prove that a
                        // second app is running; the real Web bind still reports
                        // its startup failure through the existing path.
                        tracing::warn!(
                            target = "coterm::desktop",
                            code = "legacySwitchOver.portCheckFailed",
                            error = %coterm_security::redact_egress(&error.source().to_string()),
                            "Stable Agent API port preflight was inconclusive"
                        );
                    }
                }

                let legacy_data_path = user_data_path
                    .parent()
                    .map(|base| base.join("Coterm"))
                    .unwrap_or_else(|| PathBuf::from("Coterm"));
                let outcome = legacy_import::import_before_ledger(
                    &user_data_path,
                    &legacy_data_path,
                    true,
                    false,
                    std::env::var("COTERM_SKIP_LEGACY_IMPORT").is_ok_and(|value| value == "1"),
                );
                match outcome.status {
                    legacy_import::LegacyImportStatus::Imported => {
                        tracing::info!(
                            target = "coterm::desktop",
                            code = "legacySwitchOver.imported",
                            "Copied stable Electron user data before opening the Rust ledger"
                        );
                    }
                    legacy_import::LegacyImportStatus::Failed => {
                        let detail = coterm_security::redact_egress(
                            outcome
                                .detail()
                                .unwrap_or("Legacy import failed without a diagnostic."),
                        );
                        tracing::warn!(
                            target = "coterm::desktop",
                            code = "legacySwitchOver.importFailed",
                            error = %detail,
                            "Legacy import failed; continuing with an empty Rust ledger"
                        );
                        if let Err(error) = app
                            .notification()
                            .builder()
                            .title("Coterm")
                            .body(legacy_import::IMPORT_FAILURE_NOTICE)
                            .show()
                        {
                            tracing::warn!(
                                target = "coterm::desktop",
                                code = "legacySwitchOver.noticeFailed",
                                %error,
                                "Legacy import warning notification could not be shown"
                            );
                        }
                    }
                    legacy_import::LegacyImportStatus::NotNeeded
                    | legacy_import::LegacyImportStatus::Skipped => {}
                }
            }
            desktop_integration::install_crash_logging(user_data_path.clone());
            app.manage(desktop_window::GlassMode(user_data_path.clone()));
            app.manage(desktop_window::UiZoom::load(
                user_data_path.join("ui-zoom.json"),
            ));
            let daily_summary_state = setup_window_state.clone();
            desktop_window::install_main_window(
                app.handle(),
                setup_window_state,
                setup_window_config.as_ref(),
            )
            .map_err(std::io::Error::other)?;
            let repository = Repository::open(user_data_path.join("ai-terminal.sqlite"))?;
            let remote =
                tauri::async_runtime::block_on(remote_commands::RemoteDesktopRuntime::production(
                    app.handle().clone(),
                    &router,
                    &user_data_path,
                    events.clone(),
                ))
                .map_err(std::io::Error::other)?;
            let remote = std::sync::Arc::new(remote);
            app.manage(remote.clone());
            let operations =
                WorkspaceOperations::new(repository, app_version, user_data_path, events.clone());
            tauri::async_runtime::block_on(desktop_e2e::prepare_synthetic_workspace(&operations))
                .map_err(std::io::Error::other)?;
            let terminal_bridge = TerminalBridge::new(&operations, events.clone())?;
            let probe_app = app.handle().clone();
            terminal_bridge.set_desktop_active_probe(move || {
                probe_app.get_webview_window("main").is_some_and(|window| {
                    window.is_visible().unwrap_or(false) && window.is_focused().unwrap_or(false)
                })
            });
            remote.install_agent_mail(&terminal_bridge);
            let agent_done_toasts =
                notifications::install(app.handle().clone(), &operations, &terminal_bridge)?;
            app.manage(agent_done_toasts);
            let query_bridge = terminal_bridge.clone();
            operations.set_worktree_terminal_query(move |project_id, worktree_id| {
                if let Some(worktree_id) = worktree_id {
                    query_bridge.has_running_worktree_terminal(project_id, worktree_id)
                } else {
                    query_bridge.has_running_project_terminal(project_id)
                }
            })?;
            operations
                .set_worktree_terminal_session_host(std::sync::Arc::new(terminal_bridge.clone()))?;
            operations.set_project_lifecycle_host(std::sync::Arc::new(terminal_bridge.clone()))?;
            reconcile_worktrees_at_startup(&operations);
            let application_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .map(PathBuf::from)
                .unwrap_or_default();
            let resource_dir = app.path().resource_dir().unwrap_or_default();
            let packaged = !cfg!(debug_assertions);
            let mut codex_team = CodexTeamShimOptions::new(resolve_codex_team_template_dir(
                packaged,
                &resource_dir,
                &application_root,
            ));
            // The bridge is JavaScript, not a Tauri executable. Packaged Node
            // resolution is refined with the other provider resources in P7.
            codex_team.exec_path = Some(PathBuf::from("node"));
            let agent_api =
                agent_api_host::AgentApiDesktopHost::with_codex_team_and_persistent_path(
                    &operations,
                    &terminal_bridge,
                    Some(codex_team),
                    persistent_launcher_path,
                );
            let browser_resources = if packaged {
                coterm_browser::BrowserSidecarResources::packaged(&resource_dir)
            } else {
                coterm_browser::BrowserSidecarResources::development(&application_root)
            };
            let browser = browser_commands::BrowserDesktopRuntime::production(
                &operations,
                agent_api.approvals(),
                browser_resources,
                agent_api.web_port(),
                &events,
                cfg!(feature = "browser-sidecar"),
                {
                    let app = app.handle().clone();
                    std::sync::Arc::new(move || {
                        desktop_window::agent_browser_window_placement(&app)
                    })
                },
            );
            agent_api.set_browser(browser.clone());
            agent_api.set_command_router(router.clone());
            // Global usage HUD: 10s local Claude/Codex poll feeding usage:get,
            // usage:changed, and the web /live usageChanged stream.
            let usage =
                usage::install_usage_monitor(&router, &events).map_err(std::io::Error::other)?;
            agent_api.set_usage(usage.clone());
            app.manage(usage);
            // Sidebar machine pulse and session output/worktree registry. The
            // same handlers serve desktop IPC and the whitelisted phone RPC.
            let sidebar_activity = sidebar_activity::install_sidebar_activity(
                &router,
                &operations,
                &terminal_bridge,
                &resource_dir,
                &application_root,
            )
            .map_err(std::io::Error::other)?;
            app.manage(sidebar_activity);
            browser_commands::register_browser_commands(&router, &browser)
                .map_err(std::io::Error::other)?;
            app.manage(browser.clone());
            let coterm_at =
                resolve_coterm_at_template_dir(packaged, &resource_dir, &application_root);
            let coterm_at_status = ensure_coterm_at_setup(&coterm_at, None, None);
            tracing::info!(
                target = "coterm::providers",
                skill = coterm_at_status.skill.as_str(),
                codex_block = coterm_at_status.codex_block.as_str(),
                "Coterm AT setup attempted"
            );
            let conversation_services = conversation_services::install_conversation_services(
                &router,
                &operations,
                &agent_api,
                &terminal_bridge,
                &events,
                daily_summary_state,
            )?;
            agent_api.set_orchestration(
                conversation_services.world_state(),
                conversation_services.voice(),
            );
            let persistent_voice = live_voice::NativePersistentVoice::production(
                &operations,
                conversation_services.voice(),
                live_voice::live_voice_worker_path(packaged, &resource_dir, &application_root),
                cfg!(feature = "live-voice-sidecar"),
            );
            agent_api.set_persistent_voice(persistent_voice.clone());
            app.manage(conversation_services.clone());
            interaction_commands::register_interaction_commands(&router, agent_api.approvals())?;
            interaction_commands::install_interaction_terminal_routing(
                &agent_api.approvals(),
                &terminal_bridge,
                &events,
            );
            workspace_commands::register_workspace_commands_with_web_port(
                &router,
                &operations,
                agent_api.web_port(),
                agent_api.launch_provider(),
            )?;
            let provider_detector =
                std::sync::Arc::new(coterm_providers::capability_detector::ProviderDetector::new());
            let provider_runs = std::sync::Arc::new(provider_runs::NativeProviderRuns::new(
                &operations,
                events.clone(),
                agent_api.approvals(),
                std::sync::Arc::clone(&provider_detector),
                &provider_runs::agent_sdk_script_path(packaged, &resource_dir, &application_root),
            ));
            agent_api.set_provider_runs(std::sync::Arc::clone(&provider_runs));
            provider_runs::register_provider_run_commands(
                &router,
                std::sync::Arc::clone(&provider_runs),
            )?;
            app.manage(provider_runs);
            provider_commands::register_provider_commands(
                &router,
                &operations,
                std::sync::Arc::clone(&provider_detector),
            )?;
            provider_commands::register_launcher_dir_command(
                &router,
                &agent_api.launch_provider(),
            )?;
            voice_boundary::register_voice_boundary_commands(
                &router,
                Some(conversation_services.voice()),
                Some(persistent_voice.clone()),
            )?;
            let native_voice = agent_api.native_voice();
            // Enter Tokio only to install the timer; all later ticks read fresh
            // settings and never hold up the Tauri setup thread.
            tauri::async_runtime::block_on(async {
                native_voice.start_keepalive();
            });
            voice_commands::register_native_voice_commands(&router, native_voice.clone())?;
            app.manage(native_voice);
            app.manage(persistent_voice);
            let desktop = DesktopOperations::new(operations.clone()).with_provider_diagnostics(
                std::sync::Arc::new(provider_commands::NativeProviderDiagnostics::new(
                    operations.clone(),
                    provider_detector,
                )),
            );
            desktop_integration::register_desktop_commands(&router, &desktop)?;
            let quit_handle = app.handle().clone();
            desktop_window::register_quit_command(&router, move || quit_handle.exit(0))?;
            desktop_data::register_desktop_data_commands(
                &router,
                &operations,
                &desktop,
                app.handle().clone(),
                terminal_bridge.clone(),
                agent_api.approvals(),
                browser.clone(),
            )?;
            register_terminal_commands(&router, &terminal_bridge)?;
            let default_web_port = if beta {
                43_128
            } else {
                coterm_web::config::DEFAULT_WEB_PORT
            };
            match tauri::async_runtime::block_on(agent_api.start_configured_web(
                default_web_port,
                Some(web_renderer::renderer_assets(app.handle())),
            )) {
                Ok(server) => {
                    app.manage(std::sync::Arc::new(agent_api_host::AgentApiWebServer::new(
                        server,
                        agent_api.web_port(),
                        agent_api.approvals(),
                    )));
                }
                Err(error) => {
                    tracing::error!(
                        target = "coterm::web",
                        code = "agentApi.listen.failed",
                        %error,
                        "Agent API server failed to start"
                    );
                }
            }
            let restore_bridge = terminal_bridge.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) = restore_bridge.restore_global_session().await {
                    tracing::warn!(
                        target = "coterm::desktop",
                        code = %error.error.code,
                        "Global terminal session restore did not complete"
                    );
                }
            });
            app.manage(terminal_bridge);
            app.manage(operations);
            tracing::info!(
                target = "coterm::desktop",
                "Coterm desktop shell initialized with SQLite workspace operations"
            );
            Ok(())
        })
        .on_window_event(move |window, event| {
            desktop_window::handle_window_event(window, event, &event_window_state);
        })
        .on_page_load(|window, payload| {
            if matches!(payload.event(), tauri::webview::PageLoadEvent::Finished) {
                tracing::info!(
                    target = "coterm::desktop",
                    url = %payload.url(),
                    "Coterm renderer page loaded"
                );
                // Smoke/E2E contract (scripts/smoke-tauri.sh): release builds
                // print only WARN+ log records to stderr, so this lifecycle
                // milestone is written explicitly, once per page load.
                eprintln!("Coterm renderer page loaded: {}", payload.url());
                desktop_window::restore_zoom(window);
                desktop_window::reveal_loaded_window(window);
                desktop_e2e::start_after_page_load(window);
            }
        })
        .build(context)
        .expect("error while building the Coterm desktop shell")
        .run(|app, event| {
            desktop_window::handle_run_event(app, &event);
        });
}

/// Re-check active sandboxes independently so one stale/pathological row cannot
/// block startup or global terminal restoration. Checkpoint rows deliberately
/// have no startup deletion pass; their physical data is cleaned on project
/// deletion only.
fn reconcile_worktrees_at_startup(operations: &WorkspaceOperations) {
    let repository = operations.repository_handle();
    let active = match repository.lock() {
        Ok(repository) => repository.list_active_worktrees(),
        Err(_) => {
            tracing::warn!(
                target = "coterm::desktop",
                "Worktree reconciliation could not lock the workspace repository"
            );
            return;
        }
    };
    let active = match active {
        Ok(active) => active,
        Err(error) => {
            tracing::warn!(
                target = "coterm::desktop",
                %error,
                "Worktree reconciliation could not read active sandboxes"
            );
            return;
        }
    };
    for worktree in active {
        let manager = WorktreeManager::new(operations);
        tauri::async_runtime::spawn(async move {
            if let Err(error) = manager.reconcile(&worktree.id).await {
                tracing::warn!(
                    target = "coterm::desktop",
                    worktree_id = %worktree.id,
                    %error,
                    "Worktree reconciliation did not complete"
                );
            }
        });
    }
}

fn persistent_launcher_path_allowed(
    user_data_override: Option<&std::ffi::OsStr>,
    beta_channel: bool,
) -> bool {
    !beta_channel && user_data_override.is_none_or(|path| path.is_empty())
}

/// Match Electron's channel-owned userData location rather than creating a
/// second Tauri-specific ledger. Tests and packaged smoke runs can isolate all
/// writes with the existing COTERM_USER_DATA_DIR override.
fn resolve_user_data_dir<R: Runtime>(
    app: &tauri::App<R>,
    version: &str,
) -> Result<PathBuf, String> {
    if let Some(path) = std::env::var_os("COTERM_USER_DATA_DIR").filter(|path| !path.is_empty()) {
        return Ok(PathBuf::from(path));
    }
    let config_dir = app
        .path()
        .app_config_dir()
        .map_err(|error| error.to_string())?;
    let base = config_dir.parent().ok_or_else(|| {
        "The operating system did not provide an application data directory.".to_owned()
    })?;
    let beta = desktop_window::configured_beta_channel(
        std::env::var("COTERM_CHANNEL").ok().as_deref(),
        version,
        &app.config().identifier,
    );
    Ok(base.join(if beta { "Coterm Beta" } else { "Coterm" }))
}

#[cfg(test)]
mod launcher_path_policy_tests {
    use std::ffi::OsStr;

    use super::persistent_launcher_path_allowed;

    #[test]
    fn only_default_stable_user_data_owns_the_persistent_launcher_path() {
        assert!(persistent_launcher_path_allowed(None, false));
        assert!(persistent_launcher_path_allowed(
            Some(OsStr::new("")),
            false
        ));
        assert!(!persistent_launcher_path_allowed(None, true));
        assert!(!persistent_launcher_path_allowed(
            Some(OsStr::new(r"C:\projects\wt\userdata-test")),
            false
        ));
        assert!(!persistent_launcher_path_allowed(
            Some(OsStr::new(r"C:\projects\wt\userdata-beta")),
            true
        ));
    }
}
