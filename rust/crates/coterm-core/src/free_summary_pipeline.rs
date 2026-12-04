//! Provider-neutral free-summary invocation shared by conversation summaries.
//!
//! Only the two local profiles are reachable. Each invocation is advisory and
//! ephemeral, has no attachments or native session, and cannot emit public events.

use std::{sync::Arc, time::Duration};

use async_trait::async_trait;
use tokio_util::sync::CancellationToken;

use crate::{
    ProviderAdapter, ProviderError, ProviderErrorCode, ProviderEvent, ProviderEventSink,
    ProviderPermissionPreset, ProviderResult, ProviderRunContext, ProviderRunMode,
};

pub use crate::terminal_handoff_service::redact_summary_text;

pub const SUMMARY_PROMPT_LIMIT: usize = 8_000;
pub const SUMMARY_MERGE_INPUT_LIMIT: usize = 6_000;
pub const SUMMARY_FRAGMENT_LIMIT: usize = 2_900;
pub const SUMMARY_TIMEOUT: Duration = Duration::from_secs(180);
pub const SUMMARY_TIMEOUT_MS: u64 = 180_000;
pub const CLAUDE_LOCAL_MAIN: &str = "claude-local-main";
pub const CLAUDE_LOCAL_LONG: &str = "claude-local-long";

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SummaryError {
    message: String,
}

impl SummaryError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }

    pub fn aborted() -> Self {
        Self::new("Summary request was aborted.")
    }
}

impl std::fmt::Display for SummaryError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SummaryError {}

impl From<coterm_storage::StorageError> for SummaryError {
    fn from(error: coterm_storage::StorageError) -> Self {
        Self::new(error.to_string())
    }
}

impl From<ProviderError> for SummaryError {
    fn from(error: ProviderError) -> Self {
        Self::new(error.to_string())
    }
}

struct DiscardProviderEvents;

#[async_trait]
impl ProviderEventSink for DiscardProviderEvents {
    async fn emit(&self, _event: ProviderEvent) -> ProviderResult<()> {
        Ok(())
    }
}

/// One summary job owns one session. Any GLM failure permanently moves the
/// remaining map/reduce/final steps to Qwen; no paid fallback is possible.
pub struct FreeSummarySession<'a> {
    adapters: &'a [Arc<dyn ProviderAdapter>],
    active_profile: &'static str,
    workspace_path: String,
    permission_preset: ProviderPermissionPreset,
    cancellation: CancellationToken,
    timeout: Duration,
}

impl<'a> FreeSummarySession<'a> {
    pub fn new(
        adapters: &'a [Arc<dyn ProviderAdapter>],
        workspace_path: impl Into<String>,
        permission_preset: ProviderPermissionPreset,
    ) -> Self {
        Self {
            adapters,
            active_profile: CLAUDE_LOCAL_MAIN,
            workspace_path: workspace_path.into(),
            permission_preset,
            cancellation: CancellationToken::new(),
            timeout: SUMMARY_TIMEOUT,
        }
    }

    pub fn with_cancellation(mut self, cancellation: CancellationToken) -> Self {
        self.cancellation = cancellation;
        self
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    pub fn active_profile(&self) -> &str {
        self.active_profile
    }

    pub async fn invoke<T>(
        &mut self,
        prompt: String,
        parse: impl Fn(&str) -> Result<T, SummaryError> + Copy,
    ) -> Result<T, SummaryError> {
        if prompt.encode_utf16().count() > SUMMARY_PROMPT_LIMIT {
            return Err(SummaryError::new("Summary prompt exceeds its size limit."));
        }
        if self.cancellation.is_cancelled() {
            return Err(SummaryError::aborted());
        }
        loop {
            if self.cancellation.is_cancelled() {
                return Err(SummaryError::aborted());
            }
            let profile = self.active_profile;
            let Some(adapter) = self.adapters.iter().find(|adapter| {
                adapter
                    .profiles()
                    .iter()
                    .any(|candidate| candidate == profile)
            }) else {
                if profile == CLAUDE_LOCAL_LONG {
                    return Err(SummaryError::new(format!(
                        "Provider unavailable: {profile}"
                    )));
                }
                self.active_profile = CLAUDE_LOCAL_LONG;
                continue;
            };
            let cancellation = self.cancellation.child_token();
            let context = ProviderRunContext {
                profile_id: profile.to_owned(),
                claude_model: None,
                workspace_path: self.workspace_path.clone().into(),
                prompt: prompt.clone(),
                native_session_id: None,
                attachment_paths: Vec::new(),
                mode: ProviderRunMode::Advisory,
                permission_preset: self.permission_preset,
                cancellation: cancellation.clone(),
                ephemeral: true,
                native_workflow: false,
                events: Arc::new(DiscardProviderEvents),
            };
            let run = adapter.run(context);
            tokio::pin!(run);
            let outcome = tokio::select! {
                result = &mut run => result.map_err(SummaryError::from),
                () = self.cancellation.cancelled() => Err(SummaryError::aborted()),
                () = tokio::time::sleep(self.timeout) => {
                    cancellation.cancel();
                    Err(SummaryError::from(ProviderError::new(
                        ProviderErrorCode::Cancelled,
                        "Summary request timed out.",
                    )))
                }
            };
            let outcome = match outcome {
                Ok(result) => {
                    if self.cancellation.is_cancelled() {
                        Err(SummaryError::aborted())
                    } else {
                        parse(&result.final_text)
                    }
                }
                Err(error) => Err(error),
            };
            match outcome {
                Ok(value) => return Ok(value),
                Err(_) if self.cancellation.is_cancelled() => return Err(SummaryError::aborted()),
                Err(error) if self.active_profile == CLAUDE_LOCAL_LONG => return Err(error),
                Err(_) => self.active_profile = CLAUDE_LOCAL_LONG,
            }
        }
    }
}

pub fn chunk_summary_text(text: &str, limit: usize) -> Vec<String> {
    assert!(limit > 0, "summary chunk limit must be positive");
    let units = text.encode_utf16().collect::<Vec<_>>();
    units.chunks(limit).map(String::from_utf16_lossy).collect()
}

pub fn joined_summary_length(parts: &[String]) -> usize {
    parts
        .iter()
        .map(|part| part.encode_utf16().count() + 8)
        .sum()
}

pub fn group_summary_fragments(parts: &[String], limit: usize) -> Vec<Vec<String>> {
    let mut groups = Vec::new();
    let mut current = Vec::new();
    let mut size = 0;
    for part in parts {
        let added = part.encode_utf16().count() + 8;
        if !current.is_empty() && size + added > limit {
            groups.push(current);
            current = Vec::new();
            size = 0;
        }
        current.push(part.clone());
        size += added;
    }
    if !current.is_empty() {
        groups.push(current);
    }
    groups
}
