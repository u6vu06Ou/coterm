use std::{error::Error, fmt};

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserActionErrorCode {
    InvalidInput,
    SessionNotReady,
    ApprovalDenied,
    ApprovalTimeout,
    SecretUnavailable,
    Timeout,
    InternalError,
    NotFound,
    Ambiguous,
    Detached,
    NotVisible,
    NotEnabled,
    Covered,
    NavigationTimeout,
    DownloadBlocked,
    PermissionDenied,
    PolicyDenied,
    StaleSnapshot,
    BrowserCrashed,
    Busy,
    CaptchaWall,
    RateLimited,
}

impl BrowserActionErrorCode {
    pub const ALL: [Self; 22] = [
        Self::InvalidInput,
        Self::SessionNotReady,
        Self::ApprovalDenied,
        Self::ApprovalTimeout,
        Self::SecretUnavailable,
        Self::Timeout,
        Self::InternalError,
        Self::NotFound,
        Self::Ambiguous,
        Self::Detached,
        Self::NotVisible,
        Self::NotEnabled,
        Self::Covered,
        Self::NavigationTimeout,
        Self::DownloadBlocked,
        Self::PermissionDenied,
        Self::PolicyDenied,
        Self::StaleSnapshot,
        Self::BrowserCrashed,
        Self::Busy,
        Self::CaptchaWall,
        Self::RateLimited,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_input",
            Self::SessionNotReady => "session_not_ready",
            Self::ApprovalDenied => "approval_denied",
            Self::ApprovalTimeout => "approval_timeout",
            Self::SecretUnavailable => "secret_unavailable",
            Self::Timeout => "timeout",
            Self::InternalError => "internal_error",
            Self::NotFound => "not_found",
            Self::Ambiguous => "ambiguous",
            Self::Detached => "detached",
            Self::NotVisible => "not_visible",
            Self::NotEnabled => "not_enabled",
            Self::Covered => "covered",
            Self::NavigationTimeout => "navigation_timeout",
            Self::DownloadBlocked => "download_blocked",
            Self::PermissionDenied => "permission_denied",
            Self::PolicyDenied => "policy_denied",
            Self::StaleSnapshot => "stale_snapshot",
            Self::BrowserCrashed => "browser_crashed",
            Self::Busy => "busy",
            Self::CaptchaWall => "captcha_wall",
            Self::RateLimited => "rate_limited",
        }
    }
}

pub const BROWSER_CAPTCHA_SUGGESTIONS: [&str; 2] = [
    "https://lite.duckduckgo.com/lite/?q=",
    "https://search.brave.com/search?q=",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrowserServiceError {
    pub code: BrowserActionErrorCode,
    pub message: String,
    /// Busy responses retain the original bounded retry hint for Agent REST.
    pub retry_after_ms: Option<u64>,
    /// Bot-wall navigation keeps only safe host/fallback-engine metadata.
    pub host: Option<String>,
    pub suggestion: Option<Vec<String>>,
}

impl BrowserServiceError {
    pub fn new(code: BrowserActionErrorCode, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            retry_after_ms: None,
            host: None,
            suggestion: None,
        }
    }

    #[must_use]
    pub fn with_retry_after_ms(mut self, retry_after_ms: u64) -> Self {
        if self.code == BrowserActionErrorCode::Busy {
            self.retry_after_ms = Some(retry_after_ms);
        }
        self
    }

    #[must_use]
    pub fn with_captcha_hint(
        mut self,
        host: impl Into<String>,
        suggestion: impl IntoIterator<Item = String>,
    ) -> Self {
        if self.code == BrowserActionErrorCode::CaptchaWall {
            self.host = Some(host.into());
            self.suggestion = Some(suggestion.into_iter().collect());
        }
        self
    }

    #[must_use]
    pub fn sanitized_metadata(mut self) -> Self {
        if self.code != BrowserActionErrorCode::Busy
            || self.retry_after_ms.is_some_and(|value| value > 300_000)
        {
            self.retry_after_ms = None;
        }
        let safe_host = self.host.as_ref().is_some_and(|host| {
            self.code == BrowserActionErrorCode::CaptchaWall
                && !host.is_empty()
                && host.chars().count() <= 259
                && host.chars().all(|character| {
                    character.is_ascii_alphanumeric()
                        || matches!(character, '.' | '-' | ':' | '[' | ']')
                })
        });
        if !safe_host {
            self.host = None;
            self.suggestion = None;
        } else if let Some(suggestions) = &mut self.suggestion {
            suggestions.retain(|value| BROWSER_CAPTCHA_SUGGESTIONS.contains(&value.as_str()));
            suggestions.truncate(BROWSER_CAPTCHA_SUGGESTIONS.len());
        }
        if self.code != BrowserActionErrorCode::CaptchaWall {
            self.host = None;
            self.suggestion = None;
        }
        self
    }

    pub fn policy_denied(message: impl Into<String>) -> Self {
        Self::new(BrowserActionErrorCode::PolicyDenied, message)
    }
}

impl fmt::Display for BrowserServiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl Error for BrowserServiceError {}

pub fn browser_error_code(error: &(dyn Error + 'static)) -> BrowserActionErrorCode {
    if let Some(error) = error.downcast_ref::<BrowserServiceError>() {
        return error.code;
    }
    let message = error.to_string().to_lowercase();
    if message.contains("download is starting") {
        BrowserActionErrorCode::DownloadBlocked
    } else if message.contains("timeout") {
        BrowserActionErrorCode::NavigationTimeout
    } else if message.contains("not visible") {
        BrowserActionErrorCode::NotVisible
    } else if message.contains("not enabled") {
        BrowserActionErrorCode::NotEnabled
    } else if message.contains("detached") {
        BrowserActionErrorCode::Detached
    } else {
        BrowserActionErrorCode::BrowserCrashed
    }
}

#[cfg(test)]
mod tests {
    use std::io;

    use super::*;

    #[test]
    fn error_codes_preserve_original_order_and_classification() {
        assert_eq!(BrowserActionErrorCode::ALL.len(), 22);
        assert_eq!(
            serde_json::to_string(&BrowserActionErrorCode::ApprovalTimeout).unwrap(),
            "\"approval_timeout\""
        );
        let download = io::Error::other("Page.goto: Download is starting");
        assert_eq!(
            browser_error_code(&download),
            BrowserActionErrorCode::DownloadBlocked
        );
        let detached = io::Error::other("Element is detached");
        assert_eq!(
            browser_error_code(&detached),
            BrowserActionErrorCode::Detached
        );
        let typed = BrowserServiceError::new(BrowserActionErrorCode::Busy, "busy");
        assert_eq!(browser_error_code(&typed), BrowserActionErrorCode::Busy);
    }
}
