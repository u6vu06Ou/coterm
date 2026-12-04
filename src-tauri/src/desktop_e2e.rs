//! Opt-in desktop acceptance driver. The host evaluates one fixed scenario in
//! the real renderer; the scenario can only use the public `AiTerminalApi`.
//! No generic invoke bridge, filesystem API, or extra production IPC command is
//! exposed to the page.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, Runtime, Webview};

const RESULT_ENV: &str = "COTERM_TAURI_E2E_RESULT";
const WORKSPACE_ENV: &str = "COTERM_TAURI_E2E_WORKSPACE";
const SCREENSHOT_READY: &str = "COTERM_TAURI_E2E_SCREENSHOT_READY";
const SCENARIO: &str = include_str!("../../scripts/tauri-desktop-e2e.js");
const LAUNCH_BENCHMARK_SCENARIO: &str = include_str!("../../scripts/tauri-launch-benchmark.js");

static STARTED: AtomicBool = AtomicBool::new(false);

/// Model the user's synthetic native-folder choice and bootstrap fixture
/// without adding renderer test commands. The same one-shot grant and
/// production workspace operations are consumed; ordinary launches skip this.
pub async fn prepare_synthetic_workspace(
    operations: &coterm_core::WorkspaceOperations,
) -> Result<(), String> {
    let (Some(_result), Some(workspace)) = (
        std::env::var_os(RESULT_ENV).filter(|value| !value.is_empty()),
        std::env::var_os(WORKSPACE_ENV).filter(|value| !value.is_empty()),
    ) else {
        return Ok(());
    };
    let workspace = PathBuf::from(workspace).to_string_lossy().into_owned();
    operations
        .approve_workspace_path(&workspace)
        .await
        .map_err(|error| error.to_string())?;
    let project = operations
        .create_project(serde_json::json!({
            "name": "Tauri Acceptance 2048",
            "workspacePath": workspace,
        }))
        .await
        .map_err(|error| error.to_string())?;
    let project_id = project
        .get("id")
        .and_then(serde_json::Value::as_str)
        .ok_or_else(|| "The synthetic project has no id.".to_owned())?;
    operations
        .create_conversation(serde_json::json!({
            "projectId": project_id,
            "name": "Persisted Conversation 2048",
            "provider": "claude-official",
        }))
        .map_err(|error| error.to_string())?;
    Ok(())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct DesktopE2eReport {
    ok: bool,
    #[serde(default)]
    checks: Vec<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    launch_benchmark: Option<serde_json::Value>,
}

pub fn start_after_page_load<R: Runtime>(window: &Webview<R>) {
    if window.label() != "main" || STARTED.swap(true, Ordering::AcqRel) {
        return;
    }
    let (Some(result_path), Some(workspace)) = (
        std::env::var_os(RESULT_ENV).filter(|value| !value.is_empty()),
        std::env::var_os(WORKSPACE_ENV).filter(|value| !value.is_empty()),
    ) else {
        STARTED.store(false, Ordering::Release);
        return;
    };
    let workspace = PathBuf::from(workspace).to_string_lossy().into_owned();
    let workspace_json = match serde_json::to_string(&workspace) {
        Ok(workspace) => workspace,
        Err(error) => {
            finish(
                window.app_handle(),
                PathBuf::from(result_path),
                Err(error.to_string()),
            );
            return;
        }
    };
    let benchmark = std::env::var("COTERM_TAURI_E2E_SCENARIO").as_deref() == Ok("launch-benchmark");
    let runs = if benchmark {
        std::env::var("COTERM_TAURI_E2E_LAUNCH_RUNS")
            .ok()
            .and_then(|value| value.parse::<u8>().ok())
            .filter(|runs| (1..=100).contains(runs))
            .unwrap_or(10)
    } else {
        0
    };
    let scenario = if benchmark {
        LAUNCH_BENCHMARK_SCENARIO
    } else {
        SCENARIO
    };
    let script = format!(
        "globalThis.__cotermTauriE2eResult = undefined; void ({scenario})({workspace_json}, {runs}).then((report) => {{ globalThis.__cotermTauriE2eResult = report; }}, (error) => {{ globalThis.__cotermTauriE2eResult = {{ ok: false, checks: globalThis.__cotermTauriE2eProgress || [], error: error instanceof Error ? error.message || error.stack : JSON.stringify(error) || String(error) }}; }});"
    );
    let app = window.app_handle().clone();
    let result_path = PathBuf::from(result_path);
    if let Err(error) = window.eval(script) {
        finish(&app, result_path, Err(error.to_string()));
        return;
    }
    // WebKitGTK serializes a returned Promise as an empty value. Start the
    // async scenario, then synchronously poll only its fixed result property.
    let poll_window = window.clone();
    std::thread::spawn(move || {
        for _ in 0..600 {
            std::thread::sleep(std::time::Duration::from_millis(250));
            let (sender, receiver) = std::sync::mpsc::channel();
            if let Err(error) = poll_window.eval_with_callback(
                "globalThis.__cotermTauriE2eResult ?? null",
                move |result| {
                    let _ = sender.send(result);
                },
            ) {
                finish(&app, result_path, Err(error.to_string()));
                return;
            }
            let Ok(result) = receiver.recv_timeout(std::time::Duration::from_secs(3)) else {
                finish(
                    &app,
                    result_path,
                    Err("The desktop scenario result could not be read.".to_owned()),
                );
                return;
            };
            if result.trim().is_empty() || result.trim() == "null" {
                continue;
            }
            finish(&app, result_path, parse_report(&result));
            return;
        }
        finish(
            &app,
            result_path,
            Err("Timed out waiting for the desktop scenario.".to_owned()),
        );
    });
}

fn parse_report(result: &str) -> Result<DesktopE2eReport, String> {
    let value: serde_json::Value = serde_json::from_str(result)
        .map_err(|error| format!("The desktop scenario returned no readable result: {error}"))?;
    let value = match value {
        serde_json::Value::String(json) => serde_json::from_str(&json)
            .map_err(|error| format!("The desktop scenario returned invalid JSON: {error}"))?,
        value => value,
    };
    serde_json::from_value(value)
        .map_err(|error| format!("The desktop scenario returned an invalid report: {error}"))
}

fn finish<R: Runtime>(
    app: &AppHandle<R>,
    result_path: PathBuf,
    report: Result<DesktopE2eReport, String>,
) {
    let report = report.unwrap_or_else(|error| DesktopE2eReport {
        ok: false,
        checks: Vec::new(),
        error: Some(error),
        launch_benchmark: None,
    });
    let exit_code = if report.ok { 0 } else { 1 };
    match serde_json::to_string_pretty(&report) {
        Ok(json) => {
            if let Err(error) = std::fs::write(&result_path, format!("{json}\n")) {
                eprintln!("Unable to write the Tauri desktop acceptance report: {error}");
            }
            println!("COTERM_TAURI_E2E_RESULT {json}");
        }
        Err(error) => eprintln!("Unable to serialize the Tauri desktop acceptance report: {error}"),
    }
    let app = app.clone();
    std::thread::spawn(move || {
        // Keep the final workspace painted while the runner captures the
        // native X11 window, then leave through ordered quit.
        std::thread::sleep(std::time::Duration::from_millis(1_500));
        println!("{SCREENSHOT_READY}");
        std::thread::sleep(std::time::Duration::from_millis(1_500));
        app.exit(exit_code);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_e2e_scenario_uses_public_tauri_adapter_only() {
        assert!(!SCENARIO.contains("__TAURI__"));
        assert!(!SCENARIO.contains("window.invoke"));
        assert!(!SCENARIO.contains("@tauri-apps"));
        for required_call in [
            "renameProject",
            "createConversation",
            "getSettings",
            "search",
            "getDockLayout",
            "writeTerminal",
            "setDockLayout",
            "saveTerminalWorkspace",
            "refreshTerminal",
        ] {
            assert!(
                SCENARIO.contains(&format!("api.{required_call}")),
                "missing desktop acceptance call: {required_call}"
            );
        }
    }

    #[test]
    fn launch_benchmark_uses_real_click_prompt_and_public_input_path() {
        for forbidden in ["__TAURI__", "window.invoke", "@tauri-apps"] {
            assert!(!LAUNCH_BENCHMARK_SCENARIO.contains(forbidden));
        }
        for required in [
            "sidebar.project.open-agent",
            "performance.now()",
            "api.onPtyStateChanged",
            "api.writeTerminal",
            "api.closeTile",
        ] {
            assert!(LAUNCH_BENCHMARK_SCENARIO.contains(required));
        }
        assert!(LAUNCH_BENCHMARK_SCENARIO.contains("medianInteractiveMs"));
    }

    #[test]
    fn desktop_e2e_result_is_typed_and_failures_stay_failures() {
        let report = parse_report(r#"{"ok":true,"checks":["terminal"],"error":null}"#)
            .expect("valid renderer result");
        assert!(report.ok);
        assert_eq!(report.checks, ["terminal"]);
        assert!(parse_report(r#"{"ok":false,"error":"failed"}"#).is_ok_and(|report| !report.ok));
        assert!(parse_report(r#"{"status":"success"}"#).is_err());
        assert!(parse_report("not-json").is_err());
    }
}
