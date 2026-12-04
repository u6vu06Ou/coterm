//! Provider-neutral run contracts shared by RunCoordinator and subprocess adapters.
//!
//! Wire field names and defaults mirror `src/main/providers/types.ts`.

use std::{collections::BTreeMap, fmt, future::Future, path::PathBuf, pin::Pin, sync::Arc};

use async_trait::async_trait;
pub use coterm_contracts::dto::EventType;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;

pub type ProviderResult<T> = Result<T, ProviderError>;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderErrorCode {
    AuthExpired,
    RateLimited,
    QuotaExceeded,
    Network,
    NotInstalled,
    Protocol,
    Cancelled,
    Unknown,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderError {
    pub code: ProviderErrorCode,
    pub message: String,
    pub retryable: bool,
}

impl ProviderError {
    pub fn new(code: ProviderErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retryable: false,
        }
    }

    pub fn retryable(mut self, retryable: bool) -> Self {
        self.retryable = retryable;
        self
    }
}

impl fmt::Display for ProviderError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProviderError {}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderEvent {
    #[serde(rename = "type")]
    pub event_type: EventType,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub payload: Option<Map<String, Value>>,
}

impl ProviderEvent {
    pub fn new(
        event_type: EventType,
        summary: impl Into<String>,
        payload: Map<String, Value>,
    ) -> Self {
        Self {
            event_type,
            summary: summary.into(),
            payload: Some(payload),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ClaudeModel {
    #[default]
    Default,
    Opus,
    Sonnet,
    Haiku,
}

impl ClaudeModel {
    pub const fn as_arg(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::Opus => Some("opus"),
            Self::Sonnet => Some("sonnet"),
            Self::Haiku => Some("haiku"),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderRunMode {
    Agent,
    Advisory,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ProviderPermissionPreset {
    Ask,
    Trusted,
}

#[async_trait]
pub trait ProviderEventSink: Send + Sync {
    async fn emit(&self, event: ProviderEvent) -> ProviderResult<()>;
}

#[derive(Clone)]
pub struct ProviderRunContext {
    pub profile_id: String,
    pub claude_model: Option<ClaudeModel>,
    pub workspace_path: PathBuf,
    pub prompt: String,
    pub native_session_id: Option<String>,
    pub attachment_paths: Vec<String>,
    pub mode: ProviderRunMode,
    pub permission_preset: ProviderPermissionPreset,
    pub cancellation: CancellationToken,
    pub ephemeral: bool,
    pub native_workflow: bool,
    pub events: Arc<dyn ProviderEventSink>,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum ProviderApprovalDecision {
    #[serde(rename = "accept")]
    Accept,
    #[serde(rename = "acceptForSession")]
    AcceptForSession,
    #[serde(rename = "decline")]
    Decline,
    #[serde(rename = "cancel")]
    Cancel,
}

pub type ProviderUserInputAnswers = BTreeMap<String, Vec<String>>;
pub type ProviderApprovalFuture = Pin<Box<dyn Future<Output = ProviderApprovalDecision> + Send>>;
pub type ProviderInputFuture =
    Pin<Box<dyn Future<Output = Option<ProviderUserInputAnswers>> + Send>>;

/// Narrow provider-facing port of ApprovalBroker. The broker owns request IDs,
/// pending-entry timeouts and renderer/web resolution; adapters own the
/// corresponding provider events and SDK-specific result mapping.
pub trait ProviderInteractionBroker: Send + Sync {
    fn request_approval(&self) -> (String, ProviderApprovalFuture);
    fn request_input(&self) -> (String, ProviderInputFuture);
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderTokenUsage {
    pub input: f64,
    pub output: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_window: Option<f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProviderRunResult {
    pub native_session_id: Option<String>,
    pub final_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_usage: Option<ProviderTokenUsage>,
}

#[async_trait]
pub trait ProviderAdapter: Send + Sync {
    fn profiles(&self) -> Vec<String>;
    async fn run(&self, context: ProviderRunContext) -> ProviderResult<ProviderRunResult>;
    async fn dispose(&self) {}
}
