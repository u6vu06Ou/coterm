use async_trait::async_trait;
use axum::http::StatusCode;
use coterm_core::{TerminalHandoffErrorCode, TerminalHandoffService};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use super::{AgentApiService, json_ok_raw, json_response_raw, string_error_raw};

/// Strict PTY-to-PTY handoff input. Packet generation and redaction belong to
/// the owning core service; this HTTP DTO never accepts a command or PTY write.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AgentHandoffRequest {
    pub target_profile: String,
    pub objective: String,
    pub idempotency_key: String,
}

/// Typed top-level service result. P6.6 owns the versioned packet/provenance
/// payload validation and must return already-redacted values to this boundary.
#[derive(Clone, Debug)]
pub struct AgentHandoffResult {
    pub packet: Value,
    pub formatted_prompt: String,
    pub provenance: Value,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentHandoffErrorCode {
    NotFound,
    Busy,
    RateLimited,
    Aborted,
    Timeout,
    NoSource,
    IdempotencyConflict,
    /// An ordinary service failure is deliberately mapped to the fixed safe
    /// response rather than exposing its internal message.
    Internal,
}

impl AgentHandoffErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "NOT_FOUND",
            Self::Busy => "BUSY",
            Self::RateLimited => "RATE_LIMITED",
            Self::Aborted => "ABORTED",
            Self::Timeout => "TIMEOUT",
            Self::NoSource => "NO_SOURCE",
            Self::IdempotencyConflict => "IDEMPOTENCY_CONFLICT",
            Self::Internal => "INTERNAL",
        }
    }

    fn status(self) -> Option<StatusCode> {
        match self {
            Self::NotFound => Some(StatusCode::NOT_FOUND),
            Self::Busy | Self::RateLimited => Some(StatusCode::TOO_MANY_REQUESTS),
            Self::Aborted => Some(StatusCode::from_u16(499).expect("499 is a valid status")),
            Self::Timeout => Some(StatusCode::GATEWAY_TIMEOUT),
            Self::NoSource | Self::IdempotencyConflict => Some(StatusCode::CONFLICT),
            Self::Internal => None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct AgentHandoffError {
    pub code: AgentHandoffErrorCode,
    pub message: String,
}

impl AgentHandoffError {
    pub fn new(code: AgentHandoffErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

/// Host-owned terminal handoff service boundary. Dropping the HTTP request
/// cancels the token; the implementation must stop shared work when its last
/// consumer disconnects, matching TerminalHandoffService.join semantics.
#[async_trait]
pub trait AgentTerminalHandoff: Send + Sync + 'static {
    async fn create(
        &self,
        terminal_id: &str,
        request: AgentHandoffRequest,
        cancellation: CancellationToken,
    ) -> Result<AgentHandoffResult, AgentHandoffError>;
}

/// Production HTTP adapter over the owning core service. HTTP only performs
/// JSON serialization and typed-error translation; no second packet builder,
/// transcript reader, idempotency store, or cancellation policy lives here.
#[async_trait]
impl AgentTerminalHandoff for TerminalHandoffService {
    async fn create(
        &self,
        terminal_id: &str,
        request: AgentHandoffRequest,
        cancellation: CancellationToken,
    ) -> Result<AgentHandoffResult, AgentHandoffError> {
        let result = self
            .create(
                terminal_id,
                coterm_contracts::dto::TerminalHandoffRequest {
                    target_profile: request.target_profile,
                    objective: request.objective,
                    idempotency_key: request.idempotency_key,
                },
                cancellation,
            )
            .await
            .map_err(|error| AgentHandoffError {
                code: match error.code {
                    TerminalHandoffErrorCode::NotFound => AgentHandoffErrorCode::NotFound,
                    TerminalHandoffErrorCode::Busy => AgentHandoffErrorCode::Busy,
                    TerminalHandoffErrorCode::RateLimited => AgentHandoffErrorCode::RateLimited,
                    TerminalHandoffErrorCode::Aborted => AgentHandoffErrorCode::Aborted,
                    TerminalHandoffErrorCode::Timeout => AgentHandoffErrorCode::Timeout,
                    TerminalHandoffErrorCode::NoSource => AgentHandoffErrorCode::NoSource,
                    TerminalHandoffErrorCode::IdempotencyConflict => {
                        AgentHandoffErrorCode::IdempotencyConflict
                    }
                    TerminalHandoffErrorCode::Internal => AgentHandoffErrorCode::Internal,
                },
                message: error.message,
            })?;
        let packet = serde_json::to_value(result.packet).map_err(|_| {
            AgentHandoffError::new(
                AgentHandoffErrorCode::Internal,
                "Terminal handoff serialization failed.",
            )
        })?;
        let provenance = serde_json::to_value(result.provenance).map_err(|_| {
            AgentHandoffError::new(
                AgentHandoffErrorCode::Internal,
                "Terminal handoff serialization failed.",
            )
        })?;
        Ok(AgentHandoffResult {
            packet,
            formatted_prompt: result.formatted_prompt,
            provenance,
        })
    }
}

pub(super) async fn create(
    service: &AgentApiService,
    terminal_id: &str,
    body: &str,
) -> axum::response::Response {
    let Some(handoff) = service.terminal_handoff.as_ref() else {
        return string_error_raw(StatusCode::NOT_FOUND, "Terminal handoff is unavailable.");
    };
    let input = if body.is_empty() {
        Value::Object(Default::default())
    } else {
        match serde_json::from_str(body) {
            Ok(input) => input,
            Err(_) => return string_error_raw(StatusCode::BAD_REQUEST, "Invalid JSON."),
        }
    };
    let mut request = match serde_json::from_value::<AgentHandoffRequest>(input) {
        Ok(request) if valid_request(&request) => request,
        _ => {
            return string_error_raw(StatusCode::BAD_REQUEST, "Invalid terminal handoff request.");
        }
    };
    request.idempotency_key = super::agent_wait::js_trim(&request.idempotency_key).to_owned();

    let cancellation = CancellationToken::new();
    let _cancel_on_drop = cancellation.clone().drop_guard();
    match handoff.create(terminal_id, request, cancellation).await {
        Ok(result) => json_ok_raw(json!({
            "packet": result.packet,
            "formattedPrompt": result.formatted_prompt,
            "provenance": result.provenance,
        })),
        Err(error) => match error.code.status() {
            Some(status) => json_response_raw(
                status,
                json!({
                    "ok": false,
                    "error": {"code": error.code.as_str(), "message": error.message},
                }),
            ),
            None => string_error_raw(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Terminal handoff failed.",
            ),
        },
    }
}

fn valid_request(request: &AgentHandoffRequest) -> bool {
    let profile = request.target_profile.as_bytes();
    let valid_profile = (2..=41).contains(&profile.len())
        && profile[0].is_ascii_lowercase()
        && profile[1..].iter().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        });
    let objective_present = !super::agent_wait::js_trim(&request.objective).is_empty();
    let idempotency_key = super::agent_wait::js_trim(&request.idempotency_key);
    valid_profile
        && objective_present
        && request.objective.chars().count() <= 2_000
        && !idempotency_key.is_empty()
        && idempotency_key.encode_utf16().count() <= 200
}
