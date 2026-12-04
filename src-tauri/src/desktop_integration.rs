//! Native desktop logging, diagnostics, and privacy-bounded renderer sinks.
//!
//! Window lifecycle is registered by its own completion slice; no placeholder
//! success is returned for unavailable desktop behavior.

use std::path::PathBuf;

use coterm_contracts::ErrorEnvelope;
use coterm_core::{DesktopOperations, GlobalLogger, LogCategory, LogSink, write_crash_log};
use serde_json::{Map, Value};

use crate::CommandRouter;

pub fn install_crash_logging(user_data_path: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let report = format!("panic: {info}\n{}", std::backtrace::Backtrace::capture());
        write_crash_log(&report, Some(&user_data_path));
        GlobalLogger.error(
            LogCategory::App,
            "process.panic",
            "Main process panic",
            Some(Map::from_iter([(
                "error".to_owned(),
                Value::String(report),
            )])),
        );
        previous(info);
    }));
}

pub fn register_desktop_commands(
    router: &CommandRouter,
    desktop: &DesktopOperations,
) -> Result<(), ErrorEnvelope> {
    let diagnostics = desktop.clone();
    router.register("app:diagnostics", move |_input| {
        let diagnostics = diagnostics.clone();
        async move { diagnostics.diagnostics().await.map_err(ErrorEnvelope::from) }
    })?;

    let record = desktop.clone();
    router.register("ui-action:record", move |input| {
        let result = record_ui_action(&record, input);
        std::future::ready(result)
    })?;

    let report = desktop.clone();
    router.register("app:report-renderer-error", move |input| {
        report.report_renderer_error(field(input, "input"));
        std::future::ready(Ok(Value::Null))
    })?;
    Ok(())
}

fn record_ui_action(desktop: &DesktopOperations, input: Value) -> Result<Value, ErrorEnvelope> {
    desktop
        .record_ui_action(field(input, "input"))
        .map(|()| Value::Null)
        .map_err(Into::into)
}

fn field(input: Value, name: &str) -> Value {
    input.get(name).cloned().unwrap_or(Value::Null)
}

#[cfg(test)]
mod tests {
    use std::{fs, sync::Arc};

    use coterm_contracts::dto::{CreateConversationInput, CreateProjectInput, EventType};
    use coterm_core::{
        AppEventBus, DesktopLogger, DesktopOperations, LogEntryFilter, LogLevel, LogSink,
        WorkspaceOperations,
    };
    use coterm_providers::capability_detector::ProviderDetector;
    use coterm_storage::{AppendEventInput, Repository};
    use serde_json::{Map, Value, json};
    use tempfile::TempDir;
    use tokio::net::TcpListener;

    use super::register_desktop_commands;
    use crate::CommandRouter;
    use crate::provider_commands::NativeProviderDiagnostics;

    struct Harness {
        _temp: TempDir,
        router: CommandRouter,
        logger: DesktopLogger,
        workspace: WorkspaceOperations,
    }

    fn harness() -> Harness {
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            temp.path(),
            AppEventBus::default(),
        );
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Debug));
        let desktop = DesktopOperations::with_logger(workspace.clone(), Arc::new(logger.clone()));
        let router = CommandRouter::default();
        register_desktop_commands(&router, &desktop).unwrap();
        Harness {
            _temp: temp,
            router,
            logger,
            workspace,
        }
    }

    #[tokio::test]
    async fn desktop_integration_diagnostics_match_electron_shape_and_real_ledger() {
        let harness = harness();
        let (project_id, conversation_id) = {
            let repository = harness.workspace.repository_handle();
            let mut repository = repository.lock().unwrap();
            let project = repository
                .create_project(CreateProjectInput {
                    name: "diagnostics".to_owned(),
                    workspace_path: "/workspace".to_owned(),
                })
                .unwrap();
            let conversation = repository
                .create_conversation(CreateConversationInput {
                    project_id: project.id.clone(),
                    name: "diagnostics".to_owned(),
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
                    event_type: EventType::Error,
                    summary: "Provider failed".to_owned(),
                    payload: Map::from_iter([(
                        "message".to_owned(),
                        json!("authToken=super-secret-token-value"),
                    )]),
                })
                .unwrap();
            (project.id, conversation.id)
        };
        assert!(!project_id.is_empty() && !conversation_id.is_empty());
        let diagnostics = harness
            .router
            .invoke("app:diagnostics", json!({}))
            .await
            .unwrap();
        assert_eq!(diagnostics["appVersion"], "1.5.80-test");
        assert_eq!(
            diagnostics["platform"],
            std::env::consts::OS.replace("windows", "win32")
        );
        assert_eq!(diagnostics["arch"], "x64");
        assert_eq!(diagnostics["providers"], json!([]));
        assert_eq!(diagnostics["database"]["schemaVersion"], 18);
        assert_eq!(diagnostics["recentErrors"].as_array().unwrap().len(), 1);
        assert!(!diagnostics.to_string().contains("super-secret-token-value"));
        assert!(diagnostics["generatedAt"].as_str().unwrap().ends_with('Z'));
    }

    #[tokio::test]
    async fn desktop_integration_diagnostics_use_the_native_provider_detector() {
        async fn catalog() -> axum::Json<Value> {
            axum::Json(json!({"data": [{"id": "diagnostic-model"}]}))
        }
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(
                listener,
                axum::Router::new().route("/v1/models", axum::routing::get(catalog)),
            )
            .await
            .unwrap();
        });
        let temp = TempDir::new().unwrap();
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            temp.path(),
            AppEventBus::default(),
        );
        workspace
            .set_settings(json!({
                "proxyUrl": format!("http://{address}"),
                "customProfiles": {
                    "claude-hot.model": {"local": true, "model": "diagnostic-model", "env": {}}
                }
            }))
            .unwrap();
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Debug));
        let desktop = DesktopOperations::with_logger(workspace.clone(), Arc::new(logger))
            .with_provider_diagnostics(Arc::new(NativeProviderDiagnostics::new(
                workspace,
                Arc::new(ProviderDetector::new()),
            )));
        let router = CommandRouter::default();
        register_desktop_commands(&router, &desktop).unwrap();

        let diagnostics = router.invoke("app:diagnostics", json!({})).await.unwrap();
        let providers = diagnostics["providers"].as_array().unwrap();
        let hot = providers
            .iter()
            .find(|provider| provider["id"] == "claude-hot.model")
            .expect("the active hot profile must be in desktop diagnostics");
        assert_eq!(hot["backend"], "diagnostic-model");
        assert!(providers.len() > 1);
        assert!(diagnostics["database"]["schemaVersion"].is_number());
        server.abort();
    }

    #[tokio::test]
    async fn desktop_integration_ui_audit_strips_unknown_content_and_rejects_bad_records() {
        let harness = harness();
        let result = harness
            .router
            .invoke(
                "ui-action:record",
                json!({"input": {
                    "actionId": "settings.diagnostics.export",
                    "surface": "desktop",
                    "identified": true,
                    "controlType": "button",
                    "interaction": "click",
                    "label": "authToken=must-not-enter-log",
                    "inputValue": "private prompt text"
                }}),
            )
            .await
            .unwrap();
        assert_eq!(result, Value::Null);
        let entries = harness.logger.recent_entries(&LogEntryFilter {
            q: Some("ui.action".to_owned()),
            ..Default::default()
        });
        assert_eq!(entries.len(), 1);
        let context = entries[0].context.as_ref().unwrap();
        assert_eq!(context.len(), 5);
        assert!(!context.contains_key("label"));
        assert!(!context.contains_key("inputValue"));
        assert!(
            !fs::read_to_string(harness._temp.path().join("logs/coterm.log"))
                .unwrap()
                .contains("must-not-enter-log")
        );

        let error = harness
            .router
            .invoke(
                "ui-action:record",
                json!({"input": {
                    "actionId": "invalid id with spaces",
                    "surface": "desktop",
                    "identified": true,
                    "controlType": "button",
                    "interaction": "click"
                }}),
            )
            .await
            .unwrap_err();
        assert_eq!(error.error.message, "Invalid UI action record.");
        for action_id in ["bad id", "é.action", "\u{212a}.action"] {
            assert!(
                harness
                    .router
                    .invoke(
                        "ui-action:record",
                        json!({"input": {
                            "actionId": action_id,
                            "surface": "desktop",
                            "identified": true,
                            "controlType": "button",
                            "interaction": "click"
                        }}),
                    )
                    .await
                    .is_err(),
                "non-ASCII/whitespace action IDs must not enter the audit log"
            );
        }
    }

    #[tokio::test]
    async fn desktop_integration_renderer_errors_are_bounded_and_never_throw() {
        let harness = harness();
        for input in [json!({}), json!({"message": "   "})] {
            let result = harness
                .router
                .invoke("app:report-renderer-error", json!({"input": input}))
                .await
                .unwrap();
            assert_eq!(result, Value::Null);
        }
        harness
            .router
            .invoke(
                "app:report-renderer-error",
                json!({"input": {
                    "message": "Renderer failed authToken=super-secret-token-value",
                    "source": " !!! ",
                    "stack": "s".repeat(5000)
                }}),
            )
            .await
            .unwrap();
        let entries = harness.logger.recent_entries(&LogEntryFilter {
            level: Some(LogLevel::Error),
            ..Default::default()
        });
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].msg_code, "renderer.error");
        assert_eq!(entries[0].context.as_ref().unwrap()["source"], "renderer");
        assert_eq!(
            entries[0].context.as_ref().unwrap()["stack"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            4096
        );
        let file = fs::read_to_string(harness._temp.path().join("logs/coterm.log")).unwrap();
        assert!(!file.contains("super-secret-token-value"));
        harness.logger.flush();
        assert!(!harness.logger.is_degraded());
    }
}
