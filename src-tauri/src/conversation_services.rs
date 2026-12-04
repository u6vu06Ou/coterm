//! Production composition for conversation summaries, Claude history and semantics.

use std::{path::PathBuf, sync::Arc, time::Duration};

use coterm_contracts::ErrorEnvelope;
use coterm_core::{
    AppEventBus, ClaudeHistory, ConversationSummarizer, GlobalLogger, LogCategory, LogSink,
    ProviderAdapter, TerminalHandoffSummaryProvider, WorkspaceOperations,
};
use coterm_providers::{
    ClaudeAdapter,
    profiles_config::{DEFAULT_PROXY_URL, ProfileTable, build_active_profiles},
};

use crate::{
    CommandRouter, agent_api_host::AgentApiDesktopHost, desktop_window::DesktopWindowState,
    semantic_host::SemanticDesktopServices, terminal_bridge::TerminalBridge,
};

pub fn install_conversation_services(
    router: &CommandRouter,
    operations: &WorkspaceOperations,
    agent_api: &AgentApiDesktopHost,
    terminals: &TerminalBridge,
    events: &AppEventBus,
    window_state: DesktopWindowState,
) -> Result<Arc<SemanticDesktopServices>, ErrorEnvelope> {
    let adapter = Arc::new(ClaudeAdapter::new(
        {
            let operations = operations.clone();
            move || {
                operations
                    .get_settings()
                    .ok()
                    .and_then(|settings| {
                        settings
                            .get("proxyUrl")
                            .and_then(serde_json::Value::as_str)
                            .map(str::to_owned)
                    })
                    .unwrap_or_else(|| DEFAULT_PROXY_URL.to_owned())
            }
        },
        {
            let operations = operations.clone();
            move || {
                let custom = operations.get_settings().ok().and_then(|settings| {
                    serde_json::from_value::<ProfileTable>(
                        settings
                            .get("customProfiles")
                            .cloned()
                            .unwrap_or(serde_json::Value::Null),
                    )
                    .ok()
                });
                build_active_profiles(custom.as_ref())
            }
        },
    ));
    let summarizer = Arc::new(ConversationSummarizer::new(
        operations.repository_handle(),
        vec![adapter.clone() as Arc<dyn ProviderAdapter>],
    ));
    operations
        .set_conversation_summarizer(summarizer.clone())
        .map_err(ErrorEnvelope::from)?;
    let history = Arc::new(ClaudeHistory::new(claude_projects_root()));
    operations
        .set_claude_history(history.clone())
        .map_err(ErrorEnvelope::from)?;
    agent_api.set_summary_adapters(vec![adapter as Arc<dyn TerminalHandoffSummaryProvider>]);

    let services =
        SemanticDesktopServices::start(operations.clone(), terminals.clone(), events.clone());
    agent_api.set_semantic_projector(services.projector());
    crate::semantic_host::register_semantic_commands(router, services.clone())?;

    tauri::async_runtime::spawn({
        let history = history.clone();
        async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            if let Err(error) = history.warm().await {
                tracing::warn!(
                    target = "coterm::history",
                    code = "claudeHistory.warm.startup.failed",
                    %error,
                    "Startup history cache warm-up failed"
                );
            }
        }
    });
    tauri::async_runtime::spawn(async move {
        let mut hourly = tokio::time::interval(Duration::from_secs(60 * 60));
        hourly.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // Tokio intervals tick immediately once; the original schedule starts after an hour.
        hourly.tick().await;
        loop {
            tokio::select! {
                () = window_state.wait_for_daily_summary_request() => {
                    run_stale_summaries(&summarizer).await;
                }
                _ = hourly.tick() => {
                    run_stale_summaries(&summarizer).await;
                }
            }
        }
    });
    Ok(services)
}

async fn run_stale_summaries(summarizer: &ConversationSummarizer) {
    match summarizer.summarize_stale().await {
        Ok(result) => GlobalLogger.info(
            LogCategory::App,
            "app.dailySummary.completed",
            "Daily summary completed",
            Some(
                serde_json::json!(result)
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            ),
        ),
        Err(error) => GlobalLogger.error(
            LogCategory::App,
            "app.dailySummary.failed",
            "Daily summary failed",
            Some(
                serde_json::json!({"error": error.to_string()})
                    .as_object()
                    .cloned()
                    .unwrap_or_default(),
            ),
        ),
    }
}

fn claude_projects_root() -> PathBuf {
    let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(PathBuf::from)
        .unwrap_or_default();
    home.join(".claude/projects")
}
