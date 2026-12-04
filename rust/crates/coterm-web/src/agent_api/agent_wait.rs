//! Token-gated HTTP adapter for the shared event-driven terminal wait coordinator.
//!
//! Terminal output and metadata stay in the host-owned coordinator. Dropping this
//! request future drops its wait handle, which unregisters the caller without
//! spawning a polling task or persisting terminal content.

use std::{collections::HashMap, time::Duration};

use axum::{http::StatusCode, response::Response};
use coterm_contracts::dto::PtyState;
use coterm_core::{
    DEFAULT_WAIT_LIMITS, SessionWaitError, WAIT_DEFAULT_TIMEOUT_SECONDS,
    WAIT_MAX_MATCH_PATTERN_CHARS, WAIT_MAX_TIMEOUT_SECONDS, WaitLimitReason, WaitLimitSnapshot,
    WaitOptions, validate_match_pattern,
};
use serde_json::{Value, json};

use super::{AgentApiService, json_ok_raw, json_response_raw, redact_agent_state_explanation};

const CANONICAL_STATES: &str =
    "starting, running, waiting_input, approval_required, blocked, done, error";

fn typed_error(status: StatusCode, code: &str, message: &str) -> Response {
    json_response_raw(
        status,
        json!({"ok":false,"error":{"code":code,"message":message}}),
    )
}

fn string_error(status: StatusCode, message: &'static str) -> Response {
    json_response_raw(status, json!({"ok":false,"error":message}))
}

fn parse_state(value: &str) -> Option<PtyState> {
    serde_json::from_value(Value::String(value.to_owned())).ok()
}

/// Exact ECMAScript WhiteSpace + LineTerminator set. Rust White_Space additionally contains
/// U+0085 NEL, which JavaScript Number/String.trim deliberately leaves in the input.
pub(super) fn js_trim(value: &str) -> &str {
    value.trim_matches(|character| {
        matches!(
            character,
            '\u{0009}'
                | '\u{000a}'
                | '\u{000b}'
                | '\u{000c}'
                | '\u{000d}'
                | '\u{0020}'
                | '\u{00a0}'
                | '\u{1680}'
                | '\u{2000}'
                ..='\u{200a}'
                    | '\u{2028}'
                    | '\u{2029}'
                    | '\u{202f}'
                    | '\u{205f}'
                    | '\u{3000}'
                    | '\u{feff}'
        )
    })
}

/// The wait contract uses Number(...), not parseInt: exponent and non-decimal literals are
/// accepted, while blanks become zero and are rejected by the subsequent 1..300 bounds check.
fn javascript_number(value: &str) -> Option<f64> {
    let value = js_trim(value);
    if value.is_empty() {
        return Some(0.0);
    }
    let (radix, digits) = if let Some(digits) = value
        .strip_prefix("0x")
        .or_else(|| value.strip_prefix("0X"))
    {
        (16, digits)
    } else if let Some(digits) = value
        .strip_prefix("0b")
        .or_else(|| value.strip_prefix("0B"))
    {
        (2, digits)
    } else if let Some(digits) = value
        .strip_prefix("0o")
        .or_else(|| value.strip_prefix("0O"))
    {
        (8, digits)
    } else {
        return value.parse::<f64>().ok();
    };
    if digits.is_empty() {
        return None;
    }
    let mut value = 0.0f64;
    for digit in digits.chars() {
        value = value * f64::from(radix) + f64::from(digit.to_digit(radix)?);
    }
    Some(value)
}

fn bounded_seconds(value: &str) -> Option<u64> {
    let value = javascript_number(value)?;
    (value.is_finite()
        && value.fract() == 0.0
        && (1.0..=WAIT_MAX_TIMEOUT_SECONDS as f64).contains(&value))
    .then_some(value as u64)
}

fn parse_seconds(
    query: &HashMap<String, String>,
    key: &str,
    default: Option<u64>,
    code: &str,
) -> Result<Option<u64>, Box<Response>> {
    let Some(raw) = query.get(key) else {
        return Ok(default);
    };
    bounded_seconds(raw).map(Some).ok_or_else(|| {
        Box::new(typed_error(
            StatusCode::BAD_REQUEST,
            code,
            &format!(
                "'{key}' must be an integer number of seconds from 1 to {WAIT_MAX_TIMEOUT_SECONDS}."
            ),
        ))
    })
}

fn wait_limit_error(limits: WaitLimitSnapshot) -> Response {
    let reason = match limits.reason {
        WaitLimitReason::PerSession => "per-session",
        WaitLimitReason::Global => "global",
    };
    json_response_raw(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "ok":false,
            "error":{
                "code":"WAIT_LIMIT_EXCEEDED",
                "message":format!("Too many concurrent waits ({reason})."),
            },
            "limits":{
                "perSession":limits.per_session,
                "perSessionMax":limits.per_session_max,
                "global":limits.global,
                "globalMax":limits.global_max,
            },
        }),
    )
}

pub(super) async fn wait(
    service: &AgentApiService,
    terminal_id: &str,
    query: &HashMap<String, String>,
) -> Response {
    let Some(coordinator) = service.session_wait.as_ref() else {
        return typed_error(
            StatusCode::NOT_FOUND,
            "WAIT_UNAVAILABLE",
            "Session wait is not available.",
        );
    };

    let state_param = query.get("state");
    let match_param = query.get("match");
    let stale_after_param = query.get("staleAfterSec");
    if state_param.is_none_or(|state| state.is_empty())
        && match_param.is_none()
        && stale_after_param.is_none()
    {
        return typed_error(
            StatusCode::BAD_REQUEST,
            "MISSING_STATE",
            "At least one of 'state', 'match', or 'staleAfterSec' is required.",
        );
    }
    let target_state = match state_param.filter(|state| !state.is_empty()) {
        None => None,
        Some(value) => match parse_state(value) {
            Some(state) => Some(state),
            None => {
                return typed_error(
                    StatusCode::BAD_REQUEST,
                    "INVALID_STATE",
                    &format!("'state' must be a canonical PtyState: {CANONICAL_STATES}."),
                );
            }
        },
    };

    let match_pattern = match match_param {
        None => None,
        Some(pattern)
            if pattern.is_empty()
                || pattern.encode_utf16().count() > WAIT_MAX_MATCH_PATTERN_CHARS =>
        {
            return typed_error(
                StatusCode::BAD_REQUEST,
                "INVALID_MATCH",
                &format!(
                    "'match' must be a non-empty regex of at most {WAIT_MAX_MATCH_PATTERN_CHARS} chars."
                ),
            );
        }
        Some(pattern) => {
            if validate_match_pattern(pattern).is_err() {
                return typed_error(
                    StatusCode::BAD_REQUEST,
                    "INVALID_MATCH",
                    "'match' is not a valid regular expression.",
                );
            }
            Some(pattern.clone())
        }
    };

    let stale_after = match parse_seconds(query, "staleAfterSec", None, "INVALID_STALE_AFTER") {
        Ok(stale_after) => stale_after,
        Err(response) => return *response,
    };
    let timeout = match parse_seconds(
        query,
        "timeout",
        Some(WAIT_DEFAULT_TIMEOUT_SECONDS),
        "INVALID_TIMEOUT",
    ) {
        Ok(timeout) => timeout.unwrap_or(WAIT_DEFAULT_TIMEOUT_SECONDS),
        Err(response) => return *response,
    };

    let mut stop_on = match query.get("stopOn") {
        None => vec![
            PtyState::Error,
            PtyState::Blocked,
            PtyState::ApprovalRequired,
            PtyState::WaitingInput,
        ],
        Some(raw) => {
            let mut states = Vec::new();
            for token in raw
                .split(',')
                .map(js_trim)
                .filter(|token| !token.is_empty())
            {
                let Some(state) = parse_state(token) else {
                    return typed_error(
                        StatusCode::BAD_REQUEST,
                        "INVALID_STOPON",
                        &format!("'stopOn' entry '{token}' is not a canonical PtyState."),
                    );
                };
                if !states.contains(&state) {
                    states.push(state);
                }
            }
            if states.is_empty() {
                return typed_error(
                    StatusCode::BAD_REQUEST,
                    "EMPTY_STOPON",
                    "'stopOn' must list at least one state other than the target.",
                );
            }
            states
        }
    };
    if let Some(target) = target_state {
        stop_on.retain(|state| *state != target);
    }
    if query.contains_key("stopOn") && stop_on.is_empty() {
        return typed_error(
            StatusCode::BAD_REQUEST,
            "EMPTY_STOPON",
            "'stopOn' must list at least one state other than the target.",
        );
    }

    if coordinator.is_shutdown() {
        return typed_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "WAIT_SHUTDOWN",
            "Session wait is shutting down.",
        );
    }
    let layout = match service.operation("getDockLayout", Vec::new()).await {
        Ok(Some(layout)) if !layout.is_null() => layout,
        Ok(_) => {
            return string_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Dock layout unavailable.",
            );
        }
        Err(()) => {
            return string_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to read dock layout.",
            );
        }
    };
    let Some(tiles) = layout.get("tiles").and_then(Value::as_array) else {
        return string_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to read dock layout.",
        );
    };
    let mut in_dock = false;
    for tile in tiles {
        if tile.is_null() {
            return string_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to read dock layout.",
            );
        }
        if tile.get("terminalId").and_then(Value::as_str) == Some(terminal_id) {
            in_dock = true;
            break;
        }
    }
    if !in_dock {
        return string_error(StatusCode::NOT_FOUND, "Terminal not in dock.");
    }
    if !coordinator.has_session(terminal_id) {
        return string_error(StatusCode::NOT_FOUND, "Terminal not found.");
    }

    if coordinator.would_exceed_limits(terminal_id) {
        let per_session = coordinator.pending_for(terminal_id);
        let global = coordinator.pending_total();
        return wait_limit_error(WaitLimitSnapshot {
            per_session,
            per_session_max: DEFAULT_WAIT_LIMITS.per_session,
            global,
            global_max: DEFAULT_WAIT_LIMITS.global,
            reason: if per_session >= DEFAULT_WAIT_LIMITS.per_session {
                WaitLimitReason::PerSession
            } else {
                WaitLimitReason::Global
            },
        });
    }

    let mut options = WaitOptions::new(terminal_id)
        .stop_on(stop_on)
        .timeout(Duration::from_secs(timeout));
    options.target_state = target_state;
    options.match_pattern = match_pattern;
    options.stale_after = stale_after.map(Duration::from_secs);
    let result = match coordinator.wait_for(options).await {
        Ok(result) => result,
        Err(SessionWaitError::LimitExceeded { limits }) => return wait_limit_error(limits),
        Err(_) => {
            return typed_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "WAIT_FAILED",
                "Session wait failed.",
            );
        }
    };
    let mut result = match serde_json::to_value(result) {
        Ok(result) => result,
        Err(_) => {
            return typed_error(
                StatusCode::INTERNAL_SERVER_ERROR,
                "WAIT_FAILED",
                "Session wait failed.",
            );
        }
    };
    result["explanation"] = match service
        .operation(
            "getAgentStateExplanation",
            vec![Value::String(terminal_id.to_owned())],
        )
        .await
    {
        Ok(Some(raw)) => redact_agent_state_explanation(raw).unwrap_or_else(|| json!({})),
        _ => json!({}),
    };
    json_ok_raw(json!({"result":result}))
}

#[cfg(test)]
mod tests {
    use super::{bounded_seconds, javascript_number, wait_limit_error};
    use axum::http::StatusCode;
    use coterm_core::{WaitLimitReason, WaitLimitSnapshot};
    use http_body_util::BodyExt;
    use serde_json::Value;

    #[test]
    fn agent_runs_and_workflows_wait_numbers_follow_javascript_number_coercion() {
        assert_eq!(javascript_number("  \u{feff}"), Some(0.0));
        assert_eq!(javascript_number("\u{0085}1\u{0085}"), None);
        assert_eq!(bounded_seconds("1e2"), Some(100));
        assert_eq!(bounded_seconds("0x10"), Some(16));
        assert_eq!(bounded_seconds("0b10"), Some(2));
        assert_eq!(bounded_seconds("0o10"), Some(8));
        assert_eq!(bounded_seconds("+1"), Some(1));
        assert_eq!(bounded_seconds(""), None);
        assert_eq!(bounded_seconds("1.5"), None);
        assert_eq!(bounded_seconds("0"), None);
        assert_eq!(bounded_seconds("301"), None);
    }

    #[tokio::test]
    async fn agent_runs_and_workflows_registration_limit_uses_public_429_envelope() {
        let response = wait_limit_error(WaitLimitSnapshot {
            per_session: 1,
            per_session_max: 4,
            global: 32,
            global_max: 32,
            reason: WaitLimitReason::Global,
        });
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        let body = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["error"]["code"], "WAIT_LIMIT_EXCEEDED");
        assert_eq!(
            body["error"]["message"],
            "Too many concurrent waits (global)."
        );
        assert_eq!(body["limits"]["global"], 32);
        assert_eq!(body["limits"].as_object().unwrap().len(), 4);
    }
}
