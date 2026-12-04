use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Structured failure returned as a rejected Tauri `invoke` promise.
///
/// The message and details must already be safe for the renderer. This shared
/// type deliberately does not capture terminal output or automatic debug data.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContractError {
    pub code: String,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

impl ContractError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            details: None,
        }
    }

    pub fn with_details(mut self, details: Value) -> Self {
        self.details = Some(details);
        self
    }
}

impl fmt::Display for ContractError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code, self.message)
    }
}

impl std::error::Error for ContractError {}

/// Error wrapper used only on the `Err` side of an invoke result.
///
/// Commands return `Result<T, ErrorEnvelope>`; successful values are never
/// converted into `{ error: ... }` responses.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ErrorEnvelope {
    pub error: ContractError,
}

impl ErrorEnvelope {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        ContractError::new(code, message).into()
    }
}

impl From<ContractError> for ErrorEnvelope {
    fn from(error: ContractError) -> Self {
        Self { error }
    }
}

impl fmt::Display for ErrorEnvelope {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.error.fmt(formatter)
    }
}

impl std::error::Error for ErrorEnvelope {}
