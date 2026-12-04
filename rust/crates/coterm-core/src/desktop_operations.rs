//! Desktop application audit sinks and the fixed diagnostics DTO.

use std::{
    sync::{Arc, LazyLock, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use chrono::{SecondsFormat, Utc};
use regex::Regex;
use serde_json::{Map, Value, json};

use crate::{GlobalLogger, LogCategory, LogSink, WorkspaceOperations, WorkspaceResult};

const MAX_RENDERER_ERRORS_PER_MINUTE: usize = 20;
static ACTION_ID: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i-u)^[a-z0-9][a-z0-9._:-]{0,119}$").expect("UI action ID regex must compile")
});

#[async_trait]
pub trait DesktopProviderDiagnostics: Send + Sync {
    async fn detect_providers(&self) -> WorkspaceResult<Value>;
}

#[derive(Clone)]
pub struct DesktopOperations {
    workspace: WorkspaceOperations,
    logger: Arc<dyn LogSink>,
    provider_diagnostics: Option<Arc<dyn DesktopProviderDiagnostics>>,
    renderer_error_stamps: Arc<Mutex<Vec<Instant>>>,
}

impl DesktopOperations {
    pub fn new(workspace: WorkspaceOperations) -> Self {
        Self::with_logger(workspace, Arc::new(GlobalLogger))
    }

    pub fn with_logger(workspace: WorkspaceOperations, logger: Arc<dyn LogSink>) -> Self {
        Self {
            workspace,
            logger,
            provider_diagnostics: None,
            renderer_error_stamps: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn with_provider_diagnostics(
        mut self,
        provider_diagnostics: Arc<dyn DesktopProviderDiagnostics>,
    ) -> Self {
        self.provider_diagnostics = Some(provider_diagnostics);
        self
    }

    /// The desktop IPC DTO intentionally differs from the richer agent HTTP
    /// diagnostics surface. Provider health is detected asynchronously from
    /// live settings; test/minimal hosts without a provider port keep the same
    /// empty list as bootstrap rather than fabricating provider health.
    pub async fn diagnostics(&self) -> WorkspaceResult<Value> {
        let generated_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let providers = match &self.provider_diagnostics {
            Some(provider) => provider.detect_providers().await?,
            None => json!([]),
        };
        let repository = self.workspace.repository_handle();
        let repository = repository
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let database = repository.database();
        Ok(json!({
            "generatedAt": generated_at,
            "appVersion": self.workspace.app_version(),
            "platform": electron_platform(),
            "arch": electron_arch(),
            "providers": providers,
            "database": {
                "path": database.path().to_string_lossy(),
                "schemaVersion": database.schema_version()?,
            },
            "recentErrors": repository.list_recent_errors()?,
        }))
    }

    pub fn record_ui_action(&self, input: Value) -> WorkspaceResult<()> {
        let invalid = || crate::WorkspaceError::InvalidInput("Invalid UI action record.");
        let record = input.as_object().ok_or_else(invalid)?;
        let action_id = record.get("actionId").and_then(Value::as_str).unwrap_or("");
        let surface = record.get("surface").and_then(Value::as_str).unwrap_or("");
        let control_type = record
            .get("controlType")
            .and_then(Value::as_str)
            .unwrap_or("");
        let interaction = record
            .get("interaction")
            .and_then(Value::as_str)
            .unwrap_or("");
        let identified = record.get("identified").and_then(Value::as_bool);
        if !ACTION_ID.is_match(action_id)
            || !matches!(surface, "desktop" | "web" | "mobile-web")
            || !matches!(
                control_type,
                "button" | "link" | "input" | "select" | "textarea" | "role-button" | "other"
            )
            || !matches!(
                interaction,
                "click"
                    | "change"
                    | "submit"
                    | "pointerdown"
                    | "doubleclick"
                    | "mousedown"
                    | "keyboard"
            )
            || identified.is_none()
        {
            return Err(invalid());
        }
        let safe = Map::from_iter([
            ("actionId".to_owned(), json!(action_id)),
            ("surface".to_owned(), json!(surface)),
            ("identified".to_owned(), json!(identified)),
            ("controlType".to_owned(), json!(control_type)),
            ("interaction".to_owned(), json!(interaction)),
        ]);
        self.logger.audit(
            LogCategory::Audit,
            "ui.action",
            "UI action invoked",
            Some(safe),
        );
        Ok(())
    }

    /// Error reporting is deliberately no-throw. Only coarse origin metadata,
    /// the bounded message, and the bounded stack enter the application log.
    pub fn report_renderer_error(&self, input: Value) {
        self.report_renderer_error_at(input, Instant::now());
    }

    fn report_renderer_error_at(&self, input: Value, now: Instant) {
        let Some(report) = input.as_object() else {
            return;
        };
        let message = report
            .get("message")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        if message.is_empty() {
            return;
        }
        let raw_source = report
            .get("source")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("");
        let source = (if raw_source.is_empty() {
            "renderer"
        } else {
            raw_source
        })
        .chars()
        .filter(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '.' | '_' | ':' | '-')
        })
        .take(40)
        .collect::<String>();
        let source = if source.is_empty() {
            "renderer"
        } else {
            &source
        };
        let stack = report
            .get("stack")
            .and_then(Value::as_str)
            .map(|stack| truncate_chars(stack, 4096))
            .unwrap_or_default();
        let mut stamps = self
            .renderer_error_stamps
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stamps.retain(|stamp| now.duration_since(*stamp) < Duration::from_secs(60));
        if stamps.len() >= MAX_RENDERER_ERRORS_PER_MINUTE {
            return;
        }
        stamps.push(now);
        drop(stamps);
        self.logger.error(
            LogCategory::App,
            "renderer.error",
            &truncate_chars(message, 2000),
            Some(Map::from_iter([
                ("source".to_owned(), json!(source)),
                (
                    "stack".to_owned(),
                    if stack.is_empty() {
                        Value::Null
                    } else {
                        json!(stack)
                    },
                ),
            ])),
        );
    }
}

fn truncate_chars(value: &str, limit: usize) -> String {
    value.chars().take(limit).collect()
}

const fn electron_platform() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "win32"
    }
    #[cfg(target_os = "linux")]
    {
        "linux"
    }
}

fn electron_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "x86" => "ia32",
        "aarch64" => "arm64",
        "arm" => "arm",
        architecture => architecture,
    }
}

#[cfg(test)]
mod tests {
    use coterm_storage::Repository;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::{AppEventBus, DesktopLogger, LogEntryFilter, LogLevel};

    #[test]
    fn desktop_operations_sanitize_reports_and_enforce_the_rolling_quota() {
        let temp = TempDir::new().unwrap();
        let logger = DesktopLogger::new(temp.path(), Some(LogLevel::Debug));
        let workspace = WorkspaceOperations::new(
            Repository::open(temp.path().join("ledger.sqlite")).unwrap(),
            "test",
            temp.path(),
            AppEventBus::default(),
        );
        let operations = DesktopOperations::with_logger(workspace, Arc::new(logger.clone()));
        for index in 0..22 {
            operations.report_renderer_error_at(
                json!({
                    "message": format!("error-{index} authToken=super-secret-token-value"),
                    "source": " !! artifact-preview !! ",
                    "stack": "x".repeat(5000)
                }),
                Instant::now(),
            );
        }
        let entries = logger.recent_entries(&LogEntryFilter {
            q: Some("renderer.error".to_owned()),
            ..Default::default()
        });
        assert_eq!(entries.len(), 20);
        assert_eq!(entries[0].msg, "error-0 [REDACTED]");
        assert!(
            entries
                .iter()
                .all(|entry| !entry.msg.contains("super-secret-token-value"))
        );
        assert!(entries.iter().all(|entry| !entry.msg.contains("error-20")));
        let context = entries[0].context.as_ref().unwrap();
        assert_eq!(context["source"], "artifact-preview");
        assert_eq!(context["stack"].as_str().unwrap().chars().count(), 4096);
        let file = std::fs::read_to_string(temp.path().join("logs/coterm.log")).unwrap();
        assert!(!file.contains("super-secret-token-value"));
    }
}
