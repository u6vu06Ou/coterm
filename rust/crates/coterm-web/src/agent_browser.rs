//! Token-gated browser REST/MCP composition.
//!
//! All execution goes through `BrowserDispatcher`; the raw sidecar transport is
//! never exposed to HTTP or MCP. Desktop composition owns the process lifetime
//! separately, while one injected host is shared by every protocol surface.

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use chrono::{SecondsFormat, Utc};
use coterm_browser::{
    BROWSER_BATCH_MAX_STEPS, BROWSER_BATCH_STEP_RESULT_MAX_CHARS, BROWSER_BATCH_TIMEOUT_MS,
    BrowserActionErrorCode, BrowserActionTransport, BrowserDispatcher, BrowserFeatureGates,
    BrowserMutationQuota, BrowserRuntimeTransport, BrowserServiceError, browser_action_registry,
    browser_locator_strategies, find_browser_action,
};
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::agent_rate_limit::{AgentRateLimiter, RateDecision};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRuntimeLimits {
    pub max_sessions: u32,
    pub max_pages_per_session: u32,
    pub max_total_pages: u32,
    pub snapshot_max_chars: u32,
}

impl Default for BrowserRuntimeLimits {
    fn default() -> Self {
        Self {
            max_sessions: 12,
            max_pages_per_session: 4,
            max_total_pages: 24,
            snapshot_max_chars: 20_000,
        }
    }
}

type FeatureProvider = Arc<dyn Fn() -> BrowserFeatureGates + Send + Sync>;

/// Narrow browser surface shared by Agent REST and production HTTP MCP.
#[async_trait]
pub trait BrowserAgentHost: Send + Sync + 'static {
    fn discovery_schema(&self, terminal_per_minute: u64, browser_per_minute: u64) -> Value;

    fn tool_definitions(&self) -> Vec<Value>;

    async fn dispatch(
        &self,
        name: &str,
        transport: BrowserActionTransport,
        input: Value,
        batch_quota: Option<Arc<dyn BrowserMutationQuota>>,
    ) -> Result<Value, BrowserServiceError>;
}

/// Production dispatcher around the existing supervised sidecar transport.
/// Construction starts no process and Chromium remains lazy in `session.create`.
pub struct SharedBrowserAgentHost {
    transport: Arc<dyn BrowserRuntimeTransport>,
    feature_gates: BrowserFeatureGates,
    live_feature_gates: Option<FeatureProvider>,
    limits: BrowserRuntimeLimits,
}

impl SharedBrowserAgentHost {
    pub fn new(transport: Arc<dyn BrowserRuntimeTransport>) -> Self {
        Self {
            transport,
            feature_gates: BrowserFeatureGates::default(),
            live_feature_gates: None,
            limits: BrowserRuntimeLimits::default(),
        }
    }

    #[must_use]
    pub fn with_feature_gates(mut self, gates: BrowserFeatureGates) -> Self {
        self.feature_gates = gates;
        self
    }

    #[must_use]
    pub fn with_live_feature_gates(
        mut self,
        provider: impl Fn() -> BrowserFeatureGates + Send + Sync + 'static,
    ) -> Self {
        self.live_feature_gates = Some(Arc::new(provider));
        self
    }

    #[must_use]
    pub fn with_limits(mut self, limits: BrowserRuntimeLimits) -> Self {
        self.limits = limits;
        self
    }

    fn gates(&self) -> BrowserFeatureGates {
        self.live_feature_gates
            .as_ref()
            .map_or(self.feature_gates, |provider| provider())
    }

    fn dispatcher(&self, batch_quota: Option<Arc<dyn BrowserMutationQuota>>) -> BrowserDispatcher {
        let dispatcher =
            BrowserDispatcher::new(self.transport.clone()).with_feature_gates(self.feature_gates);
        let dispatcher = if let Some(provider) = &self.live_feature_gates {
            let provider = provider.clone();
            dispatcher.with_live_feature_gates(move || provider())
        } else {
            dispatcher
        };
        if let Some(quota) = batch_quota {
            dispatcher.with_mutation_quota(quota)
        } else {
            dispatcher
        }
    }
}

#[async_trait]
impl BrowserAgentHost for SharedBrowserAgentHost {
    fn discovery_schema(&self, terminal_per_minute: u64, browser_per_minute: u64) -> Value {
        browser_discovery_schema(
            self.limits,
            self.gates(),
            terminal_per_minute,
            browser_per_minute,
        )
    }

    fn tool_definitions(&self) -> Vec<Value> {
        browser_action_registry()
            .iter()
            .map(|action| {
                json!({
                    "name": action.mcp_name,
                    "description": action.description,
                    "inputSchema": action.input_schema(),
                })
            })
            .collect()
    }

    async fn dispatch(
        &self,
        name: &str,
        transport: BrowserActionTransport,
        input: Value,
        batch_quota: Option<Arc<dyn BrowserMutationQuota>>,
    ) -> Result<Value, BrowserServiceError> {
        self.dispatcher(batch_quota)
            .dispatch(name, input, transport)
            .await
    }
}

pub fn browser_discovery_schema(
    limits: BrowserRuntimeLimits,
    flags: BrowserFeatureGates,
    terminal_per_minute: u64,
    browser_per_minute: u64,
) -> Value {
    let actions = browser_action_registry()
        .iter()
        .map(|action| {
            json!({
                "id": action.id,
                "httpName": action.http_name,
                "mcpName": action.mcp_name,
                "description": action.description,
                "inputSchema": action.input_schema(),
                "mutability": action.mutability,
                "risk": action.risk,
                "approval": action.approval,
                "timeoutMs": action.timeout_ms,
                "tier": action.tier,
            })
        })
        .collect::<Vec<_>>();
    json!({
        "schemaVersion": "1.2",
        "runtimeVersion": "1",
        "generatedAt": Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
        "endpoints": {
            "routes": [
                {"method":"GET","path":"/api/v1/agent/browser/schema","purpose":"This discovery document."},
                {"method":"GET","path":"/api/v1/agent/browser/sessions","purpose":"List browser sessions (no cookies, no page bodies)."},
                {"method":"POST","path":"/api/v1/agent/browser/session","purpose":"Create a session; input = session.create."},
                {"method":"POST","path":"/api/v1/agent/browser/page","purpose":"Create a page; input = page.new."},
                {"method":"POST","path":"/api/v1/agent/browser/action","purpose":"Dispatch any action by httpName; envelope { action, input }."},
                {"method":"POST","path":"/api/v1/agent/mcp","purpose":"MCP (streamable HTTP, stateless JSON-RPC): curated core browser tools + read-only terminal tools for MCP-native clients."}
            ],
            "action": "/api/v1/agent/browser/action",
            "schema": "/api/v1/agent/browser/schema"
        },
        "auth": {"required":true,"hostPolicy":"loopback-only","bearerToken":true},
        "envelope": {"http":{"action":"string","input":"object"},"mcp":{"name":"string","arguments":"object"}},
        "actions": actions,
        "locatorStrategies": browser_locator_strategies(),
        "snapshotRefs": {"format":"e<number>","staleAfter":["navigation","new_snapshot"]},
        "riskLevels": {"0":"read-only","1":"safe-interaction","2":"external-side-effect-or-secret","3":"high-risk"},
        "approvalModes": ["none","per-request"],
        "errorCodes": BrowserActionErrorCode::ALL.iter().map(|code| code.as_str()).collect::<Vec<_>>(),
        "limits": limits,
        "rateLimits": {
            "terminalMutationsPerMinute": terminal_per_minute,
            "browserMutationsPerMinute": browser_per_minute,
            "mutationsPerMinute": browser_per_minute,
            "buckets": ["terminal","browser"],
            "mutationBucket": "two independent per-client token buckets: 'terminal' (terminal/workflow/worktree mutations) and 'browser' (browser session/page create + browser mutation actions)",
            "bucketRefusal": "429/MCP error carries bucket, limit, remaining and retryAfterMs; retryAfterMs is the time to the NEXT token, not a window reset",
            "disclosure": "X-RateLimit-Limit / X-RateLimit-Remaining / X-RateLimit-Policy on mutation responses",
            "browserReadActions": "unthrottled",
            "onLimited": "429 with body { ok: false, code: 'rate_limited', bucket, limit, remaining, retryAfterMs } and a Retry-After header — back off retryAfterMs, do not retry immediately"
        },
        "capabilities": {"evaluate":true,"upload":true,"download":true},
        "featureFlags": {"superpowersP0":flags.p0,"superpowersP1":flags.p1},
        "networkLog": {
            "maxEntries":50,
            "maxTotalChars":5 * 1024 * 1024,
            "perBodyChars":65_536,
            "bodies":"text/JSON only; query values redacted; no request headers or cookies"
        },
        "batch": {
            "maxSteps":BROWSER_BATCH_MAX_STEPS,
            "stopOnErrorDefault":true,
            "totalTimeoutMs":BROWSER_BATCH_TIMEOUT_MS,
            "perStepResultMaxChars":BROWSER_BATCH_STEP_RESULT_MAX_CHARS,
            "stepNames":"step.action resolves against httpName on http, mcpName on mcp",
            "nested":"a batch step is rejected per-step with policy_denied",
            "risk":"result.risk = max of the resolved step risks; level 2/3 steps still hit their own per-step approval gate",
            "rateLimit":"every mutation step consumes the shared mutation bucket individually; an exhausted bucket is a per-step rate_limited error, not a transport 429"
        },
        "mcp": {
            "url":"/api/v1/agent/mcp",
            "transport":"streamable-http (stateless JSON-RPC; POST only, notifications get 202)",
            "surface":"curated core subset of actions[] by id, plus coterm_terminal_sessions / coterm_terminal_read",
            "auth":"same Bearer token",
            "notes":"screenshot returns { artifactPath, bytes } on disk, never inline base64; terminal_read honors scrollbackMode (alternate-screen → read screenText, never poll scrollback)"
        },
        "logSchema":"/api/v1/agent/schema"
    })
}

#[derive(Clone)]
pub(crate) struct BrowserRequestQuota {
    client: String,
    limiter: Arc<AgentRateLimiter>,
    limit: u64,
    disclose: Arc<AtomicBool>,
}

impl BrowserRequestQuota {
    pub(crate) fn new(client: String, limiter: Arc<AgentRateLimiter>, limit: u64) -> Self {
        Self {
            client,
            limiter,
            limit,
            disclose: Arc::new(AtomicBool::new(false)),
        }
    }

    fn consume(&self) -> RateDecision {
        self.disclose.store(true, Ordering::Release);
        self.limiter
            .check_at(&self.client, self.limit, Instant::now())
    }

    pub(crate) fn charge_static(&self) -> Option<Response> {
        let decision = self.consume();
        (!decision.allowed).then(|| browser_rate_limited(decision))
    }

    fn decision(&self) -> RateDecision {
        self.limiter
            .peek_at(&self.client, self.limit, Instant::now())
    }

    pub(crate) fn apply_headers(&self, response: &mut Response) {
        if !self.disclose.load(Ordering::Acquire) {
            return;
        }
        set_browser_rate_headers(response, self.decision());
    }
}

impl BrowserMutationQuota for BrowserRequestQuota {
    fn consume_mutation(&self) -> Result<(), BrowserServiceError> {
        let decision = self.consume();
        if decision.allowed {
            Ok(())
        } else {
            Err(BrowserServiceError::new(
                BrowserActionErrorCode::RateLimited,
                format!(
                    "Mutation budget exhausted; retry after {}ms.",
                    decision.retry_after_ms
                ),
            ))
        }
    }
}

pub(crate) async fn dispatch_browser_routes(
    browser: Option<&Arc<dyn BrowserAgentHost>>,
    method: &Method,
    segments: &[&str],
    body: &str,
    terminal_per_minute: u64,
    browser_per_minute: u64,
    quota: Option<BrowserRequestQuota>,
) -> Response {
    let Some(browser) = browser else {
        return string_error(
            StatusCode::SERVICE_UNAVAILABLE,
            "Browser runtime unavailable.",
        );
    };
    match (method, segments) {
        (&Method::GET, ["browser", "schema"]) => json_ok(json!({
            "schema": browser.discovery_schema(terminal_per_minute, browser_per_minute)
        })),
        (&Method::GET, ["browser", "sessions"]) => {
            match browser
                .dispatch(
                    "listSessions",
                    BrowserActionTransport::Http,
                    json!({}),
                    None,
                )
                .await
            {
                Ok(sessions) => json_ok(json!({"sessions":sessions})),
                Err(error) => browser_error_response(error),
            }
        }
        (&Method::POST, ["browser", "session"]) => {
            let input = if body.trim().is_empty() {
                json!({})
            } else {
                match serde_json::from_str(body) {
                    Ok(input) => input,
                    Err(_) => {
                        return string_error(
                            StatusCode::BAD_REQUEST,
                            "Browser session creation failed.",
                        );
                    }
                }
            };
            match browser
                .dispatch("createSession", BrowserActionTransport::Http, input, None)
                .await
            {
                Ok(session) => json_ok(json!({"session":session})),
                Err(error) => browser_error_response(error),
            }
        }
        (&Method::POST, ["browser", "page"]) => {
            let input = match serde_json::from_str(body) {
                Ok(input) => input,
                Err(_) => {
                    return string_error(StatusCode::BAD_REQUEST, "Browser page creation failed.");
                }
            };
            match browser
                .dispatch("newPage", BrowserActionTransport::Http, input, None)
                .await
            {
                Ok(page) => json_ok(json!({"page":page})),
                Err(error) => browser_error_response(error),
            }
        }
        (&Method::POST, ["browser", "action"]) => {
            let parsed = match serde_json::from_str::<Value>(body) {
                Ok(parsed) => parsed,
                Err(_) => return string_error(StatusCode::BAD_REQUEST, "Invalid JSON."),
            };
            let Some(action_name) = parsed.get("action").and_then(Value::as_str) else {
                return string_error(StatusCode::BAD_REQUEST, "Field 'action' is required.");
            };
            let Some(definition) = find_browser_action(action_name, BrowserActionTransport::Http)
            else {
                let mut response = json_raw(
                    StatusCode::BAD_REQUEST,
                    json!({"ok":false,"error":"Unsupported browser action.","code":"invalid_input"}),
                );
                if let Some(quota) = quota {
                    quota.apply_headers(&mut response);
                }
                return response;
            };
            let batch = definition.is_batch();
            if definition.mutability == coterm_browser::BrowserMutability::Mutation
                && !batch
                && let Some(quota) = &quota
            {
                let decision = quota.consume();
                if !decision.allowed {
                    return browser_rate_limited(decision);
                }
            }
            let batch_quota = if batch {
                quota
                    .clone()
                    .map(|quota| Arc::new(quota) as Arc<dyn BrowserMutationQuota>)
            } else {
                None
            };
            let output = browser
                .dispatch(
                    action_name,
                    BrowserActionTransport::Http,
                    parsed.get("input").cloned().unwrap_or(Value::Null),
                    batch_quota,
                )
                .await;
            let mut response = match output {
                Ok(result) => json_ok(json!({"result":result})),
                Err(error) => browser_error_response(error),
            };
            if let Some(quota) = quota {
                quota.apply_headers(&mut response);
            }
            response
        }
        _ => string_error(StatusCode::NOT_FOUND, "Not found."),
    }
}

/// Pre-charge one ordinary MCP mutation. Batch deliberately reaches the host
/// with its per-step quota instead. Malformed JSON is left to the MCP 400 gate.
pub(crate) fn mcp_quota_precheck(
    body: &str,
    quota: Option<&BrowserRequestQuota>,
) -> Option<Response> {
    let quota = quota?;
    let request = serde_json::from_str::<Value>(body).ok()?;
    if request.get("method").and_then(Value::as_str) != Some("tools/call") {
        return None;
    }
    let name = request
        .pointer("/params/name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let definition = find_browser_action(name, BrowserActionTransport::Mcp)?;
    if definition.is_batch() || definition.mutability == coterm_browser::BrowserMutability::Read {
        return None;
    }
    let decision = quota.consume();
    if decision.allowed {
        return None;
    }
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let mut response = json_raw(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "jsonrpc":"2.0",
            "id":id,
            "error":{
                "code":-32000,
                "message":"Too many requests.",
                "data":{
                    "code":"rate_limited","bucket":"browser","limit":decision.limit,
                    "remaining":0,"retryAfterMs":decision.retry_after_ms
                }
            }
        }),
    );
    set_browser_rate_headers(&mut response, decision);
    set_retry_after(&mut response, decision.retry_after_ms);
    Some(response)
}

fn browser_error_response(error: BrowserServiceError) -> Response {
    let error = error.sanitized_metadata();
    let status = match error.code {
        BrowserActionErrorCode::Busy => StatusCode::SERVICE_UNAVAILABLE,
        BrowserActionErrorCode::CaptchaWall => StatusCode::from_u16(451).unwrap(),
        BrowserActionErrorCode::PolicyDenied
        | BrowserActionErrorCode::PermissionDenied
        | BrowserActionErrorCode::ApprovalDenied
        | BrowserActionErrorCode::ApprovalTimeout => StatusCode::FORBIDDEN,
        BrowserActionErrorCode::NotFound => StatusCode::NOT_FOUND,
        BrowserActionErrorCode::Ambiguous | BrowserActionErrorCode::StaleSnapshot => {
            StatusCode::CONFLICT
        }
        BrowserActionErrorCode::Timeout => StatusCode::GATEWAY_TIMEOUT,
        BrowserActionErrorCode::RateLimited => StatusCode::TOO_MANY_REQUESTS,
        _ => StatusCode::BAD_REQUEST,
    };
    let retry_after_ms = error.retry_after_ms;
    let host = error.host;
    let suggestion = error.suggestion;
    let mut payload = json!({"ok":false,"error":error.message,"code":error.code.as_str()});
    if let Some(retry_after_ms) = retry_after_ms {
        payload["retryAfterMs"] = json!(retry_after_ms);
    }
    if error.code == BrowserActionErrorCode::CaptchaWall {
        if let Some(host) = host {
            payload["host"] = json!(host);
        }
        if let Some(suggestion) = suggestion {
            payload["suggestion"] = json!(suggestion);
        }
    }
    let mut response = json_raw(status, payload);
    if let Some(retry_after_ms) = retry_after_ms {
        set_retry_after(&mut response, retry_after_ms);
    }
    response
}

fn browser_rate_limited(decision: RateDecision) -> Response {
    let mut response = json_raw(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "ok":false,"error":"Too many requests.","code":"rate_limited","bucket":"browser",
            "limit":decision.limit,"remaining":0,"retryAfterMs":decision.retry_after_ms
        }),
    );
    set_browser_rate_headers(&mut response, decision);
    set_retry_after(&mut response, decision.retry_after_ms);
    response
}

fn set_browser_rate_headers(response: &mut Response, decision: RateDecision) {
    for (name, value) in [
        ("x-ratelimit-limit", decision.limit),
        ("x-ratelimit-remaining", decision.remaining),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value.to_string()) {
            response.headers_mut().insert(name, value);
        }
    }
    response
        .headers_mut()
        .insert("x-ratelimit-policy", HeaderValue::from_static("browser"));
}

fn set_retry_after(response: &mut Response, retry_after_ms: u64) {
    if let Ok(value) = HeaderValue::from_str(&retry_after_ms.div_ceil(1_000).to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
}

fn json_ok(value: Value) -> Response {
    let mut payload = Map::from_iter([("ok".to_owned(), Value::Bool(true))]);
    if let Value::Object(values) = value {
        payload.extend(values);
    }
    json_raw(StatusCode::OK, Value::Object(payload))
}

fn string_error(status: StatusCode, message: &'static str) -> Response {
    json_raw(status, json!({"ok":false,"error":message}))
}

fn json_raw(status: StatusCode, value: Value) -> Response {
    let mut response = Response::new(Body::from(serde_json::to_vec(&value).unwrap_or_default()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::{BrowserRuntimeLimits, browser_discovery_schema};
    use coterm_browser::BrowserFeatureGates;

    #[test]
    fn discovery_uses_registry_and_live_values_instead_of_stale_literals() {
        let schema = browser_discovery_schema(
            BrowserRuntimeLimits::default(),
            BrowserFeatureGates {
                runtime_enabled: true,
                p0: false,
                p1: true,
            },
            120,
            90,
        );
        assert_eq!(schema["actions"].as_array().unwrap().len(), 41);
        assert_eq!(
            schema["featureFlags"],
            serde_json::json!({"superpowersP0":false,"superpowersP1":true})
        );
        assert_eq!(schema["rateLimits"]["terminalMutationsPerMinute"], 120);
        assert_eq!(schema["rateLimits"]["browserMutationsPerMinute"], 90);
        assert_eq!(schema["batch"]["perStepResultMaxChars"], 8_192);
    }
}
