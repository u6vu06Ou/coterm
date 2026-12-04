//! Adapt native free Claude advisory runs to terminal-handoff summarization.

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
use coterm_core::{
    ProviderAdapter, ProviderEvent, ProviderEventSink, ProviderPermissionPreset, ProviderResult,
    ProviderRunContext, ProviderRunMode, TerminalHandoffSummaryProvider,
    TerminalHandoffSummaryRequest,
};

use crate::ClaudeAdapter;

struct DiscardEvents;

#[async_trait]
impl ProviderEventSink for DiscardEvents {
    async fn emit(&self, _event: ProviderEvent) -> ProviderResult<()> {
        Ok(())
    }
}

#[async_trait]
impl TerminalHandoffSummaryProvider for ClaudeAdapter {
    fn supports(&self, profile_id: &str) -> bool {
        matches!(
            profile_id,
            "claude-local-big" | "claude-local-main" | "claude-local-long"
        ) && self.profiles().iter().any(|profile| profile == profile_id)
    }

    async fn run(&self, request: TerminalHandoffSummaryRequest) -> Result<String, String> {
        let profile_id = &request.profile;
        if !self.supports(profile_id) {
            return Err(format!("Provider unavailable: {profile_id}"));
        }
        ProviderAdapter::run(
            self,
            ProviderRunContext {
                profile_id: profile_id.to_owned(),
                claude_model: None,
                workspace_path: PathBuf::from(request.workspace_path),
                prompt: request.prompt,
                native_session_id: None,
                attachment_paths: Vec::new(),
                mode: ProviderRunMode::Advisory,
                permission_preset: if request.permission_preset == "trusted" {
                    ProviderPermissionPreset::Trusted
                } else {
                    ProviderPermissionPreset::Ask
                },
                cancellation: request.cancellation,
                ephemeral: true,
                native_workflow: false,
                events: Arc::new(DiscardEvents),
            },
        )
        .await
        .map(|result| result.final_text)
        .map_err(|error| error.to_string())
    }
}
