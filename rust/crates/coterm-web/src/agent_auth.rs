//! Local Agent API settings, Host and bearer-token gate.
//!
//! This runs before remote Cloudflare/Tailscale access verification. Routes
//! after this gate belong to P5.4–P5.6; authorization itself is complete here.

use axum::http::{HeaderMap, HeaderName, Method, StatusCode, header};
use serde_json::Value;
use subtle::ConstantTimeEq;
use url::Url;

pub const AGENT_PREFIX: &str = "/api/v1/agent/";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AgentApiAuthError;

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum AgentApiGate {
    /// The unauthenticated discovery endpoint still reports the enabled flag.
    Health { enabled: Option<Value> },
    /// Authentication passed; the owning route module may dispatch the request.
    Authorized,
    Denied {
        status: StatusCode,
        message: &'static str,
    },
}

/// Match Node's outer raw-prefix gate, followed by WHATWG URL pathname parsing.
/// A non-agent URL returns `Ok(None)` so general remote access can continue.
pub fn authorize_agent_request(
    method: &Method,
    request_target: &str,
    headers: &HeaderMap,
    settings: Option<&Value>,
    listening_port: u16,
) -> Result<Option<AgentApiGate>, AgentApiAuthError> {
    if !request_target.starts_with(AGENT_PREFIX) {
        return Ok(None);
    }
    let url =
        Url::parse(&format!("http://localhost{request_target}")).map_err(|_| AgentApiAuthError)?;
    let pathname = url.path();
    if !pathname.starts_with(AGENT_PREFIX) {
        return Ok(None);
    }
    let agent = settings
        .and_then(Value::as_object)
        .and_then(|settings| settings.get("agentApi"))
        .and_then(Value::as_object)
        .ok_or(AgentApiAuthError)?;
    // Preserve JSON.stringify's omission of an absent `enabled` property on
    // health, while JavaScript truthiness decides the protected-route gate.
    let enabled = agent.get("enabled").cloned();

    if pathname == "/api/v1/agent/health" && method == Method::GET {
        return Ok(Some(AgentApiGate::Health { enabled }));
    }
    if !enabled.as_ref().is_some_and(javascript_truthy) {
        return Ok(Some(AgentApiGate::Denied {
            status: StatusCode::NOT_FOUND,
            message: "Not found.",
        }));
    }

    let port = listening_port.to_string();
    let allowed = [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ];
    let host = header_text(headers, header::HOST).unwrap_or_default();
    if !allowed.iter().any(|allowed| allowed == host) {
        return Ok(Some(AgentApiGate::Denied {
            status: StatusCode::FORBIDDEN,
            message: "Host rejected.",
        }));
    }

    let authorization = joined_header_text(headers, header::AUTHORIZATION);
    let token = authorization
        .as_deref()
        .and_then(|authorization| authorization.strip_prefix("Bearer "));
    let configured = agent.get("token").and_then(Value::as_str).unwrap_or("");
    if token.is_none_or(str::is_empty)
        || configured.is_empty()
        || !token.is_some_and(|token| safe_equal(token, configured))
    {
        return Ok(Some(AgentApiGate::Denied {
            status: StatusCode::UNAUTHORIZED,
            message: "Invalid agent token.",
        }));
    }
    Ok(Some(AgentApiGate::Authorized))
}

fn header_text(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

/// Node joins duplicate Authorization values with `, `; accepting only the
/// first would let `Bearer valid` + `Bearer junk` authenticate incorrectly.
fn joined_header_text(headers: &HeaderMap, name: HeaderName) -> Option<String> {
    headers
        .get_all(name)
        .iter()
        .map(|value| value.to_str())
        .collect::<Result<Vec<_>, _>>()
        .ok()
        .map(|values| values.join(", "))
}

fn javascript_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(value) => *value,
        Value::Number(number) => number
            .as_f64()
            .is_none_or(|number| number != 0.0 && !number.is_nan()),
        Value::String(value) => !value.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

fn safe_equal(left: &str, right: &str) -> bool {
    let left = left.as_bytes();
    let right = right.as_bytes();
    left.len() == right.len() && bool::from(left.ct_eq(right))
}

#[cfg(test)]
mod tests {
    use super::safe_equal;

    #[test]
    fn agent_token_comparison_preserves_exact_bytes() {
        assert!(safe_equal("密碼🔒", "密碼🔒"));
        assert!(!safe_equal("secret", "Secret"));
        assert!(!safe_equal("secret", "secret "));
        assert!(!safe_equal("a", "ab"));
    }
}
