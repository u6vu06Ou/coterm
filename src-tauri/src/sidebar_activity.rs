//! Desktop composition for the sidebar's usage-adjacent activity panel.
//!
//! Desktop Tauri calls and whitelisted phone RPC calls share these handlers via
//! `web_command_bridge`; there is deliberately no second web implementation.

use std::path::Path;
use std::sync::Arc;

use coterm_contracts::ErrorEnvelope;
use coterm_core::WorkspaceOperations;
use coterm_terminal::activity_monitor::{ActivityMonitor, ActivityMonitorOptions, MAX_LIST_FILES};
use coterm_terminal::disk_overview::{
    DiskOverview, DiskOverviewError, DiskOverviewErrorKind, DiskOverviewOptions,
};
use coterm_terminal::worktree_registry::{WorktreeRegistry, WorktreeRegistryOptions};
use serde::Serialize;
use serde_json::Value;
#[cfg(test)]
use serde_json::json;

use crate::{CommandRouter, TerminalBridge};

pub struct DesktopSidebarActivity {
    activity: Arc<ActivityMonitor>,
    worktrees: Arc<WorktreeRegistry>,
    disk: Arc<DiskOverview>,
}

/// Construct and start the session-scoped monitors and register all four
/// activity commands. Usage remains in `usage.rs`; both sidebar renderers use
/// the same `window.aiTerminal` desktop/RPC adapters as this panel.
pub fn install_sidebar_activity(
    router: &CommandRouter,
    operations: &WorkspaceOperations,
    terminals: &TerminalBridge,
    resources_path: &Path,
    development_dir: &Path,
) -> Result<Arc<DesktopSidebarActivity>, ErrorEnvelope> {
    let activity_terminals = terminals.clone();
    let activity = Arc::new(ActivityMonitor::new(ActivityMonitorOptions::new(Arc::new(
        move || activity_terminals.live_cwds(),
    ))));

    let registry_operations = operations.clone();
    let registry_terminals = terminals.clone();
    let worktrees = Arc::new(WorktreeRegistry::new(WorktreeRegistryOptions {
        list_roots: Arc::new(move || {
            let mut roots = registry_operations
                .repository_handle()
                .lock()
                .map_err(|_| "workspace repository lock poisoned".to_owned())
                .and_then(|repository| {
                    repository
                        .list_projects()
                        .map(|projects| {
                            projects
                                .into_iter()
                                .map(|project| project.workspace_path)
                                .collect::<Vec<_>>()
                        })
                        .map_err(|error| error.to_string())
                })
                .unwrap_or_else(|error| {
                    tracing::warn!(
                        target = "coterm::sidebar",
                        %error,
                        "Worktree registry could not read project roots"
                    );
                    Vec::new()
                });
            roots.extend(registry_terminals.live_cwds());
            roots
        }),
        poll_ms: None,
        max_records: None,
        git_fn: None,
        path_exists: None,
        now: None,
    }));
    let disk = Arc::new(DiskOverview::new(DiskOverviewOptions {
        resources_path: Some(resources_path.to_path_buf()),
        development_dir: Some(development_dir.to_path_buf()),
        ..DiskOverviewOptions::default()
    }));
    let sidebar = Arc::new(DesktopSidebarActivity {
        activity,
        worktrees,
        disk,
    });
    register_sidebar_commands(router, &sidebar, operations)?;
    sidebar.activity.start();
    sidebar.worktrees.start();
    Ok(sidebar)
}

fn register_sidebar_commands(
    router: &CommandRouter,
    sidebar: &Arc<DesktopSidebarActivity>,
    operations: &WorkspaceOperations,
) -> Result<(), ErrorEnvelope> {
    let activity = Arc::clone(&sidebar.activity);
    router.register("system-activity:get", move |_input| {
        let activity = Arc::clone(&activity);
        async move { wire_value(activity.get_snapshot(), "SYSTEM_ACTIVITY_FAILED") }
    })?;

    let activity = Arc::clone(&sidebar.activity);
    router.register("agent-file-activity:get", move |input| {
        let activity = Arc::clone(&activity);
        async move {
            let limit = input
                .get("input")
                .and_then(|input| input.get("limit"))
                .and_then(Value::as_f64)
                .filter(|limit| limit.is_finite())
                .map(|limit| {
                    let limit = limit.floor();
                    if limit == 0.0 {
                        MAX_LIST_FILES
                    } else if limit < 0.0 {
                        1
                    } else {
                        (limit as usize).clamp(1, MAX_LIST_FILES)
                    }
                });
            wire_value(activity.list_files(limit), "AGENT_FILE_ACTIVITY_FAILED")
        }
    })?;

    let worktrees = Arc::clone(&sidebar.worktrees);
    router.register("worktree-registry:get", move |_input| {
        let worktrees = Arc::clone(&worktrees);
        async move { wire_value(worktrees.list(), "WORKTREE_REGISTRY_FAILED") }
    })?;

    let disk = Arc::clone(&sidebar.disk);
    let disk_operations = operations.clone();
    router.register("disk-overview:get", move |input| {
        let disk = Arc::clone(&disk);
        let operations = disk_operations.clone();
        async move {
            let project_id = input
                .get("input")
                .and_then(|input| input.get("projectId"))
                .and_then(Value::as_str)
                .filter(|project_id| !project_id.is_empty())
                .ok_or_else(|| {
                    ErrorEnvelope::new(
                        "INVALID_DISK_OVERVIEW_INPUT",
                        "A non-empty project ID is required.",
                    )
                })?
                .to_owned();
            let root = operations
                .repository_handle()
                .lock()
                .map_err(|_| disk_failed("資料夾盤點未完成；請稍後再試或縮小專案範圍。"))?
                .get_project(&project_id)
                .map_err(|_| disk_failed("資料夾盤點未完成；請稍後再試或縮小專案範圍。"))?
                .ok_or_else(|| ErrorEnvelope::new("PROJECT_NOT_FOUND", "專案不存在。"))?
                .workspace_path;
            let report = tokio::task::spawn_blocking(move || disk.get(&root))
                .await
                .map_err(|_| disk_failed("資料夾盤點未完成；請稍後再試或縮小專案範圍。"))?
                .map_err(disk_error)?;
            wire_value(report, "DISK_OVERVIEW_SERIALIZE_FAILED")
        }
    })?;
    Ok(())
}

fn wire_value<T: Serialize>(value: T, code: &'static str) -> Result<Value, ErrorEnvelope> {
    serde_json::to_value(value).map_err(|error| ErrorEnvelope::new(code, error.to_string()))
}

fn disk_failed(message: &'static str) -> ErrorEnvelope {
    ErrorEnvelope::new("DISK_OVERVIEW_FAILED", message)
}

fn disk_error(error: DiskOverviewError) -> ErrorEnvelope {
    let code = match error.kind {
        DiskOverviewErrorKind::Busy => "DISK_OVERVIEW_BUSY",
        DiskOverviewErrorKind::ScanFailed => "DISK_OVERVIEW_FAILED",
        DiskOverviewErrorKind::InvalidReport => "DISK_OVERVIEW_INVALID_REPORT",
    };
    ErrorEnvelope::new(code, error.to_string())
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::SystemTime;

    use coterm_core::AppEventBus;
    use coterm_storage::Repository;
    use tempfile::TempDir;

    use super::*;

    fn fixture(root: &TempDir) -> (WorkspaceOperations, Arc<DesktopSidebarActivity>) {
        let workspace = root.path().join("workspace");
        std::fs::create_dir_all(&workspace).expect("workspace");
        let operations = WorkspaceOperations::new(
            Repository::open(root.path().join("ledger.sqlite")).expect("repository"),
            "1.5.80-test",
            root.path().join("user-data"),
            AppEventBus::default(),
        );
        let activity_root = workspace.to_string_lossy().into_owned();
        let mut activity_options =
            ActivityMonitorOptions::new(Arc::new(move || vec![activity_root.clone()]));
        activity_options.now = Some(Arc::new(|| 1_000_000));
        let activity = Arc::new(ActivityMonitor::new(activity_options));
        let worktrees = Arc::new(WorktreeRegistry::new(WorktreeRegistryOptions {
            list_roots: Arc::new(Vec::new),
            poll_ms: None,
            max_records: None,
            git_fn: None,
            path_exists: None,
            now: None,
        }));
        let disk = Arc::new(DiskOverview::new(DiskOverviewOptions {
            run: Some(Arc::new(|root| {
                assert!(!root.is_empty());
                Ok(json!({
                    "schema": "voltdir.overview/1",
                    "totals": {"files": 2, "dirs": 1, "logical": 30, "physical": 30},
                    "top_files": {"items": [{"path": "a.md", "logical": 20, "physical": 20}]},
                    "top_dirs": {"items": [{"path": ".", "logical": 30, "physical": 30}]},
                    "coverage": {"incomplete_dirs": 0}
                }))
            })),
            now: Some(Arc::new(|| 1_234_567)),
            ..DiskOverviewOptions::default()
        }));
        (
            operations,
            Arc::new(DesktopSidebarActivity {
                activity,
                worktrees,
                disk,
            }),
        )
    }

    fn assert_exact_keys(value: &Value, expected: &[&str]) {
        let actual = value
            .as_object()
            .map(|object| object.keys().map(String::as_str).collect::<BTreeSet<_>>())
            .expect("wire value must be an object");
        let expected = expected.iter().copied().collect::<BTreeSet<_>>();
        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn every_sidebar_activity_command_has_the_renderer_wire_shape() {
        let root = TempDir::new().expect("tempdir");
        let workspace = root.path().join("workspace");
        let (operations, sidebar) = fixture(&root);
        operations
            .approve_workspace_path(workspace.to_str().expect("workspace path"))
            .await
            .expect("approve workspace");
        let project = operations
            .create_project(json!({"name": "Sidebar", "workspacePath": workspace}))
            .await
            .expect("project");
        std::fs::write(
            root.path().join("workspace/agent-output.md"),
            vec![b'x'; 1_000],
        )
        .expect("agent output");
        sidebar.activity.refresh();
        let router = CommandRouter::default();
        register_sidebar_commands(&router, &sidebar, &operations).expect("register sidebar");

        let snapshot = router
            .invoke("system-activity:get", json!({}))
            .await
            .expect("system activity");
        assert_exact_keys(
            &snapshot,
            &[
                "cpuPercent",
                "memPercent",
                "memUsedBytes",
                "memTotalBytes",
                "agentFiles",
                "agentBytes",
                "watchedRoots",
                "since",
            ],
        );
        assert_eq!(snapshot["agentFiles"], json!(1));
        assert_eq!(snapshot["agentBytes"], json!(1_000));
        assert!(
            snapshot["memTotalBytes"]
                .as_u64()
                .is_some_and(|value| value > 0)
        );
        assert!(
            snapshot["memPercent"]
                .as_u64()
                .is_some_and(|value| value <= 100)
        );
        assert_eq!(snapshot["since"], json!(1_000_000));

        let files = router
            .invoke("agent-file-activity:get", json!({"input": {"limit": 10}}))
            .await
            .expect("file activity");
        assert_exact_keys(&files, &["files", "total"]);
        assert_eq!(files["total"], json!(1));
        assert_eq!(files["files"].as_array().map(Vec::len), Some(1));
        assert_exact_keys(
            &files["files"][0],
            &["path", "baselineSize", "size", "mtimeMs", "kind"],
        );
        assert_eq!(files["files"][0]["kind"], json!("created"));
        assert_eq!(files["files"][0]["baselineSize"], json!(0));
        assert_eq!(files["files"][0]["size"], json!(1_000));
        assert!(files["files"][0]["mtimeMs"].as_i64().is_some_and(|mtime| {
            mtime
                <= SystemTime::now()
                    .duration_since(SystemTime::UNIX_EPOCH)
                    .unwrap()
                    .as_millis() as i64
        }));

        let worktrees = router
            .invoke("worktree-registry:get", json!({}))
            .await
            .expect("worktree registry");
        assert_exact_keys(&worktrees, &["entries", "baselineCount", "lastCheckedAt"]);
        assert_eq!(
            worktrees,
            json!({"entries": [], "baselineCount": 0, "lastCheckedAt": null})
        );

        let disk = router
            .invoke(
                "disk-overview:get",
                json!({"input": {"projectId": project["id"]}}),
            )
            .await
            .expect("disk overview");
        assert_exact_keys(
            &disk,
            &[
                "schema",
                "totals",
                "top_files",
                "top_dirs",
                "coverage",
                "root",
                "scannedAt",
                "partial",
            ],
        );
        assert_eq!(disk["schema"], json!("voltdir.overview/1"));
        assert_eq!(disk["scannedAt"], json!(1_234_567));
        assert_exact_keys(&disk["totals"], &["files", "dirs", "logical", "physical"]);
        assert_exact_keys(&disk["top_files"], &["items"]);
        assert_exact_keys(
            &disk["top_files"]["items"][0],
            &["path", "logical", "physical"],
        );

        // The phone receives the very same Value through the desktop bridge.
        let web = crate::web_command_bridge::call_desktop_command(
            &router,
            "getSystemActivity",
            Vec::new(),
        )
        .await
        .expect("web mapping")
        .expect("web command result");
        match web {
            coterm_web::server::WebOperationOutcome::Value(value) => {
                assert_eq!(value, snapshot)
            }
            other => panic!("unexpected web response: {other:?}"),
        }
    }

    #[tokio::test]
    async fn sidebar_limits_match_electron_and_missing_projects_are_not_empty_reports() {
        let root = TempDir::new().expect("tempdir");
        let (operations, sidebar) = fixture(&root);
        let router = CommandRouter::default();
        register_sidebar_commands(&router, &sidebar, &operations).expect("register sidebar");
        std::fs::write(root.path().join("workspace/first.md"), "first").expect("first");
        std::fs::write(root.path().join("workspace/second.md"), "second").expect("second");
        sidebar.activity.refresh();
        let limited = router
            .invoke("agent-file-activity:get", json!({"input": {"limit": -5}}))
            .await
            .expect("negative limit clamps");
        assert_eq!(limited["total"], json!(2));
        assert_eq!(limited["files"].as_array().map(Vec::len), Some(1));
        let unlimited = router
            .invoke("agent-file-activity:get", json!({"input": {"limit": 0}}))
            .await
            .expect("zero selects the default limit");
        assert_eq!(unlimited["files"].as_array().map(Vec::len), Some(2));
        let missing = router
            .invoke(
                "disk-overview:get",
                json!({"input": {"projectId": "missing"}}),
            )
            .await
            .expect_err("missing project is an error");
        assert_eq!(missing.error.code, "PROJECT_NOT_FOUND");
        assert_eq!(missing.error.message, "專案不存在。");
    }

    #[test]
    fn composition_and_reveal_stay_wired_for_sunmoon_chrome() {
        let composition = include_str!("lib.rs");
        assert!(composition.contains("sidebar_activity::install_sidebar_activity"));
        assert!(composition.contains("usage::install_usage_monitor"));
        let workspace = include_str!("workspace_commands.rs");
        assert!(workspace.contains("register_file_command!(\"artifact:reveal\", reveal_artifact)"));
        assert!(command_spec("artifact:reveal").is_some());

        // Keep this test anchored to all five activity calls used by the
        // sidebar. The reveal renderer shape is void/null and its desktop-only
        // implementation is supplied by WorkspaceFiles::reveal_artifact.
        let renderer = include_str!("../../src/renderer/src/components/SunMoonChrome.tsx");
        for method in [
            "getSystemActivity",
            "getAgentFileActivity",
            "getDiskOverview",
            "getWorktreeRegistry",
            "revealArtifact",
        ] {
            assert!(
                renderer.contains(&format!("window.aiTerminal.{method}")),
                "{method} moved"
            );
        }
    }

    use crate::command_surface::command_spec;
}
