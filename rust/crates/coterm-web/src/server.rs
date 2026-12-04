//! Loopback HTTP server for the browser renderer and fixed general RPC bridge.
//! Agent REST, live WebSocket, and preview routes are attached by their owning
//! P5 modules; this module deliberately does not invent placeholder endpoints.

use std::{
    collections::HashMap,
    error::Error as StdError,
    fmt::{Display, Formatter},
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use async_trait::async_trait;
use axum::{
    Router,
    body::Body,
    extract::{ConnectInfo, State},
    http::{
        HeaderMap, HeaderValue, Method, Request, StatusCode, Uri,
        header::{self, HeaderName},
    },
    response::Response,
    routing::any,
};
use coterm_core::{AgentMailbox, artifact_previews::ArtifactPreviewStore};
use http_body_util::BodyExt;
use percent_encoding::percent_decode_str;
use serde_json::{Number, Value, json};
use tokio::{
    net::TcpListener,
    sync::{oneshot, watch},
    task::JoinHandle,
};
use url::Url;

pub use crate::access::{AccessError, AccessIdentity, AccessRequest, AccessVerifier};
use crate::{
    agent_api::AgentApiService,
    agent_auth::{AgentApiGate, authorize_agent_request},
    agent_browser::BrowserRequestQuota,
    agent_rate_limit::{AgentRateLimiter, RateDecision, browser_limit, terminal_limit},
    live_socket::{LiveService, LiveSocketOptions},
    rpc::is_rpc_method,
};

pub const LOOPBACK_HOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);
pub const MAX_BODY_BYTES: usize = 1_000_000;
const RATE_WINDOW: Duration = Duration::from_millis(60_000);
const ACCESS_ASSERTION: HeaderName = HeaderName::from_static("cf-access-jwt-assertion");
const CSP: &str = "default-src 'self'; object-src 'none'; frame-ancestors 'none'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data: blob:; media-src 'self' data: blob:; connect-src 'self' ws://127.0.0.1:* http://127.0.0.1:*";
const PREVIEW_CSP: &str = "sandbox allow-scripts allow-popups allow-popups-to-escape-sandbox allow-forms allow-modals allow-downloads";

pub type AgentApiSettingsProvider = Arc<dyn Fn() -> Value + Send + Sync>;

#[derive(Debug)]
pub struct WebOperationError {
    code: Option<String>,
    message: String,
}

impl WebOperationError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
        }
    }

    pub fn with_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.into()),
            message: message.into(),
        }
    }

    pub fn code(&self) -> Option<&str> {
        self.code.as_deref()
    }
}

impl Display for WebOperationError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl StdError for WebOperationError {}

/// Preserve JavaScript's distinction between an explicit JSON value (including
/// null), an undefined result omitted by JSON.stringify, and an unbound method.
#[derive(Debug)]
pub enum WebOperationOutcome {
    Value(Value),
    Undefined,
    Unavailable,
}

/// A partially bound general RPC surface tied to production operations by its host.
#[async_trait]
pub trait WebOperations: Send + Sync + 'static {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError>;
}

/// Static web renderer served to authenticated remote browsers (phone/web).
/// `Embedded` lets the desktop serve the exact renderer compiled into its
/// executable instead of shipping a second copy of the assets.
#[derive(Clone)]
pub enum RendererAssets {
    Directory(PathBuf),
    Embedded(Arc<dyn EmbeddedRenderer>),
}

/// Read-only lookup of one renderer file by its relative path ("index.html",
/// "assets/app-1a2b3c4d.js"). Unknown paths return `None` (served as 404).
pub trait EmbeddedRenderer: Send + Sync + 'static {
    fn asset(&self, relative_path: &str) -> Option<Vec<u8>>;
}

pub struct WebServerOptions {
    pub port: u16,
    pub allowed_origin: String,
    pub allowed_hosts: Vec<String>,
    pub verify_access: Arc<dyn AccessVerifier>,
    pub operations: Arc<dyn WebOperations>,
    pub renderer: Option<RendererAssets>,
    pub mutation_limit: u64,
    pub ui_action_limit: u64,
    /// Live settings getter: enabled/token changes take effect without restart.
    pub agent_api_settings: Option<AgentApiSettingsProvider>,
    /// The actual bound port replaces this value when the real server starts.
    pub agent_api_port: Option<u16>,
    /// Live token-gated Agent API handlers. None keeps all business routes at 404.
    pub agent_api: Option<Arc<AgentApiService>>,
    /// Shared with desktop artifact minting; web never creates its own grants.
    pub artifact_previews: Option<Arc<ArtifactPreviewStore>>,
    /// Per-pane mail works even when the broader Agent API is disabled.
    pub agent_mailbox: Option<Arc<AgentMailbox>>,
}

struct WebState {
    allowed_origin: String,
    allowed_hosts: Vec<String>,
    verify_access: Arc<dyn AccessVerifier>,
    operations: Arc<dyn WebOperations>,
    renderer: Option<RendererAssets>,
    agent_api_settings: Option<AgentApiSettingsProvider>,
    agent_api_port: u16,
    agent_api: Option<Arc<AgentApiService>>,
    artifact_previews: Option<Arc<ArtifactPreviewStore>>,
    agent_mailbox: Option<Arc<AgentMailbox>>,
    live: Option<Arc<LiveService>>,
    terminal_mutations: Arc<AgentRateLimiter>,
    browser_mutations: Arc<AgentRateLimiter>,
    mutations: RateBucket,
    ui_actions: RateBucket,
}

pub fn web_router(options: WebServerOptions) -> Router {
    web_router_inner(options, None)
}

pub fn web_router_with_live(options: WebServerOptions, live: LiveSocketOptions) -> Router {
    let service = Arc::new(LiveService::new(live, Arc::clone(&options.operations)));
    web_router_inner(options, Some(service))
}

fn web_router_inner(options: WebServerOptions, live: Option<Arc<LiveService>>) -> Router {
    let state = Arc::new(WebState {
        allowed_origin: options.allowed_origin,
        allowed_hosts: options.allowed_hosts,
        verify_access: options.verify_access,
        operations: options.operations,
        renderer: options.renderer,
        agent_api_settings: options.agent_api_settings,
        agent_api_port: options.agent_api_port.unwrap_or(options.port),
        agent_api: options.agent_api,
        artifact_previews: options.artifact_previews,
        agent_mailbox: options.agent_mailbox,
        live,
        terminal_mutations: Arc::new(AgentRateLimiter::new()),
        browser_mutations: Arc::new(AgentRateLimiter::new()),
        mutations: RateBucket::new(options.mutation_limit),
        ui_actions: RateBucket::new(options.ui_action_limit),
    });
    Router::new().fallback(any(dispatch)).with_state(state)
}

pub struct RunningWebServer {
    pub host: IpAddr,
    pub port: u16,
    agent_api: Option<Arc<AgentApiService>>,
    shutdown: Option<oneshot::Sender<()>>,
    live_shutdown: Option<watch::Sender<bool>>,
    worker: JoinHandle<io::Result<()>>,
}

impl RunningWebServer {
    pub async fn close(mut self) -> io::Result<()> {
        if let Some(agent_api) = &self.agent_api {
            agent_api.shutdown().await;
        }
        if let Some(shutdown) = &self.live_shutdown {
            let _ = shutdown.send(true);
        }
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        self.worker
            .await
            .map_err(|error| io::Error::other(format!("web server worker failed: {error}")))?
    }
}

/// Bind exactly once to IPv4 loopback. In particular, a busy configured port is
/// returned to the caller instead of silently selecting a different endpoint.
pub async fn start_web_server(options: WebServerOptions) -> io::Result<RunningWebServer> {
    start_web_server_inner(options, None).await
}

pub async fn start_web_server_with_live(
    options: WebServerOptions,
    live: LiveSocketOptions,
) -> io::Result<RunningWebServer> {
    let service = Arc::new(LiveService::new(live, Arc::clone(&options.operations)));
    start_web_server_inner(options, Some(service)).await
}

async fn start_web_server_inner(
    mut options: WebServerOptions,
    live: Option<Arc<LiveService>>,
) -> io::Result<RunningWebServer> {
    let port = options.port;
    // Durable workflow recovery is attempted before bind. Ambiguous dispatches
    // move to human review; an unavailable optional workflow ledger disables only
    // workflow routes (typed 503) and must not prevent the rest of the API listening.
    if let Some(agent_api) = &options.agent_api {
        agent_api
            .recover_workflows()
            .await
            .map_err(std::io::Error::other)?;
    }
    let listener = TcpListener::bind((LOOPBACK_HOST, port)).await?;
    let address = listener.local_addr()?;
    options.agent_api_port = Some(address.port());
    let live_shutdown = live.as_ref().map(|live| live.shutdown_sender());
    let agent_api = options.agent_api.clone();
    let (shutdown, shutdown_receiver) = oneshot::channel();
    let app = web_router_inner(options, live);
    let worker = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async {
            let _ = shutdown_receiver.await;
        })
        .await
    });
    Ok(RunningWebServer {
        host: LOOPBACK_HOST,
        port: address.port(),
        agent_api,
        shutdown: Some(shutdown),
        live_shutdown,
        worker,
    })
}

async fn dispatch(State(state): State<Arc<WebState>>, request: Request<Body>) -> Response {
    let is_websocket = request
        .headers()
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.trim().eq_ignore_ascii_case("websocket"));
    if let Some(live) = &state.live
        && is_websocket
    {
        return crate::live_socket::upgrade(
            Arc::clone(live),
            &state.allowed_origin,
            &state.allowed_hosts,
            Arc::clone(&state.verify_access),
            request,
        )
        .await;
    }
    let is_preview = request.method() == Method::GET
        && request_target(request.uri()).starts_with("/artifact-preview/");
    let mut response = dispatch_inner(state, request).await;
    if is_preview {
        apply_artifact_preview_headers(response.headers_mut());
    } else {
        apply_security_headers(response.headers_mut());
    }
    response
}

async fn dispatch_inner(state: Arc<WebState>, request: Request<Body>) -> Response {
    let method = request.method().clone();
    let uri = request.uri().clone();
    if method == Method::GET && request_target(&uri) == "/health" {
        return json(StatusCode::OK, json!({"status":"ok"}));
    }

    // Local agents authenticate with their own token, before remote Access.
    let settings = if request_target(&uri).starts_with("/api/v1/agent/") {
        state.agent_api_settings.as_ref().map(|get| get())
    } else {
        None
    };
    match authorize_agent_request(
        &method,
        &request_target(&uri),
        request.headers(),
        settings.as_ref(),
        state.agent_api_port,
    ) {
        Ok(Some(AgentApiGate::Health { enabled })) => {
            let mut health = json!({"ok":true});
            if let Some(enabled) = enabled {
                health["enabled"] = enabled;
            }
            return json(StatusCode::OK, health);
        }
        Ok(Some(AgentApiGate::Denied { status, message })) => {
            return error(status, message);
        }
        Ok(Some(AgentApiGate::Authorized)) => {
            let Some(agent_api) = state.agent_api.clone() else {
                return error(StatusCode::NOT_FOUND, "Not found.");
            };
            let target = request_target(&uri);
            let client = request
                .extensions()
                .get::<ConnectInfo<SocketAddr>>()
                .map(|address| address.ip().to_string())
                .unwrap_or_else(|| "local".to_owned());
            let empty_settings = Value::Null;
            let settings = settings.as_ref().unwrap_or(&empty_settings);
            let mutation_kind = matches!(method, Method::POST | Method::DELETE)
                .then(|| agent_terminal_mutation(&target))
                .flatten();
            if mutation_kind == Some(AgentTerminalMutation::Handoff)
                && !agent_api.handoff_available()
            {
                return error(StatusCode::NOT_FOUND, "Terminal handoff is unavailable.");
            }
            if mutation_kind == Some(AgentTerminalMutation::Workflow)
                && !agent_api.workflow_available()
            {
                return error(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "AgentApi orchestrator is unavailable.",
                );
            }
            let mutation = mutation_kind.is_some();
            if mutation {
                let decision = state.terminal_mutations.check_at(
                    &client,
                    terminal_limit(settings),
                    Instant::now(),
                );
                if !decision.allowed {
                    return terminal_rate_limited(decision);
                }
            }
            let browser_request = is_browser_protocol_request(&target);
            let browser_static_mutation = method == Method::POST
                && agent_api.browser_available()
                && is_browser_static_mutation(&target);
            let browser_quota = browser_request.then(|| {
                BrowserRequestQuota::new(
                    client.clone(),
                    state.browser_mutations.clone(),
                    browser_limit(settings),
                )
            });
            if browser_static_mutation
                && let Some(quota) = &browser_quota
                && let Some(response) = quota.charge_static()
            {
                return response;
            }
            let body = if method == Method::POST {
                match read_body(request.into_body()).await {
                    Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                    Ok(None) => {
                        let mut response =
                            error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large.");
                        if mutation {
                            set_terminal_rate_headers(
                                &mut response,
                                state.terminal_mutations.peek_at(
                                    &client,
                                    terminal_limit(settings),
                                    Instant::now(),
                                ),
                            );
                        }
                        if let Some(quota) = &browser_quota {
                            quota.apply_headers(&mut response);
                        }
                        return response;
                    }
                    Err(_) => {
                        return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
                    }
                }
            } else {
                String::new()
            };
            let mut response = agent_api
                .dispatch_with_body_and_browser_quota(
                    &method,
                    &target,
                    &body,
                    settings,
                    browser_quota.clone(),
                )
                .await;
            if mutation {
                set_terminal_rate_headers(
                    &mut response,
                    state.terminal_mutations.peek_at(
                        &client,
                        terminal_limit(settings),
                        Instant::now(),
                    ),
                );
            }
            if let Some(quota) = &browser_quota {
                quota.apply_headers(&mut response);
            }
            return response;
        }
        Ok(None) => {}
        Err(_) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
        }
    }

    if let Some(mailbox) = state.agent_mailbox.clone()
        && request_target(&uri).starts_with("/api/v1/mail/")
    {
        let remote = request
            .extensions()
            .get::<ConnectInfo<SocketAddr>>()
            .map(|address| address.ip());
        if !remote.is_some_and(artifact_loopback) {
            return error(StatusCode::FORBIDDEN, "Agent mail is loopback-only.");
        }
        if !host_allowed(request.headers(), &state.allowed_hosts) {
            return error(StatusCode::FORBIDDEN, "Host not allowed.");
        }
        return crate::agent_mail::dispatch(mailbox, request).await;
    }

    // A short-lived in-process directory capability authorizes previews, and
    // this loopback route likewise runs before the remote identity gate.
    if method == Method::GET && request_target(&uri).starts_with("/artifact-preview/") {
        return serve_artifact_preview(request, &state).await;
    }

    if !host_allowed(request.headers(), &state.allowed_hosts) {
        return error(StatusCode::FORBIDDEN, "Host rejected.");
    }
    let assertion = request
        .headers()
        .get(ACCESS_ASSERTION)
        .and_then(|value| value.to_str().ok());
    let access_request = AccessRequest::from_http(&request);
    if state
        .verify_access
        .verify(assertion, &access_request)
        .await
        .is_err()
    {
        return error(StatusCode::UNAUTHORIZED, "Access authentication required.");
    }

    if method == Method::GET
        && let Some(renderer) = &state.renderer
    {
        return serve_renderer(&uri, renderer).await;
    }
    if method != Method::POST || request_target(&uri) != "/api/rpc" {
        return error(StatusCode::NOT_FOUND, "Not found.");
    }
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    if !origin_allowed(
        origin,
        header_text(request.headers(), header::HOST).unwrap_or(""),
        &state.allowed_origin,
        &state.allowed_hosts,
    ) {
        return error(StatusCode::FORBIDDEN, "Origin rejected.");
    }

    let client = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|address| address.ip().to_string())
        .unwrap_or_else(|| "local".to_owned());
    let body = match read_body(request.into_body()).await {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return error(StatusCode::PAYLOAD_TOO_LARGE, "Request too large."),
        Err(_) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
        }
    };

    let body = String::from_utf8_lossy(&body);
    let payload: Value = match serde_json::from_str(&body) {
        Ok(payload) => normalize_javascript_numbers(payload),
        Err(_) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
        }
    };
    if payload.is_null() {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
    }
    let Some(rpc_method) = payload.get("method").and_then(Value::as_str) else {
        return error(StatusCode::BAD_REQUEST, "Invalid request.");
    };
    let Some(args) = payload.get("args").and_then(Value::as_array) else {
        return error(StatusCode::BAD_REQUEST, "Invalid request.");
    };
    if !is_rpc_method(rpc_method) {
        return error(StatusCode::BAD_REQUEST, "Invalid request.");
    }

    let limited = if rpc_method == "recordUiAction" {
        state.ui_actions.check(&client)
    } else if is_mutation(rpc_method) {
        state.mutations.check(&client)
    } else {
        false
    };
    if limited {
        return error(StatusCode::TOO_MANY_REQUESTS, "Too many requests.");
    }

    match state.operations.call(rpc_method, args.clone()).await {
        Ok(WebOperationOutcome::Value(result)) => {
            json(StatusCode::OK, json!({"ok":true,"result":result}))
        }
        Ok(WebOperationOutcome::Undefined) => json(StatusCode::OK, json!({"ok":true})),
        Ok(WebOperationOutcome::Unavailable) => error(StatusCode::NOT_FOUND, "Method unavailable."),
        Err(_) => error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed."),
    }
}

/// JSON.parse represents every number as an IEEE-754 double. Preserve that
/// rounding for large integer arguments instead of leaking arbitrary-precision
/// serde values into application operations. Non-finite doubles stringify as null.
pub(crate) fn normalize_javascript_numbers(value: Value) -> Value {
    match value {
        Value::Number(number) => normalize_javascript_number(&number),
        Value::Array(values) => Value::Array(
            values
                .into_iter()
                .map(normalize_javascript_numbers)
                .collect(),
        ),
        Value::Object(values) => Value::Object(
            values
                .into_iter()
                .map(|(key, value)| (key, normalize_javascript_numbers(value)))
                .collect(),
        ),
        scalar => scalar,
    }
}

fn normalize_javascript_number(number: &Number) -> Value {
    let Ok(value) = number.to_string().parse::<f64>() else {
        return Value::Null;
    };
    if !value.is_finite() {
        return Value::Null;
    }
    if value == 0.0 {
        return Value::Number(Number::from(0));
    }
    if value.fract() == 0.0 {
        // f64 Display uses the shortest decimal that round-trips, which also
        // avoids exposing the exact binary integer (…7168) for a JS value that
        // JSON.stringify presents as its shorter decimal form (…7000).
        return value
            .to_string()
            .parse::<Number>()
            .map_or(Value::Null, Value::Number);
    }
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

/// Count raw bytes while draining the complete stream. As in Node, overflow
/// stops retention but not consumption; the returned buffer never exceeds the cap.
pub(crate) async fn read_body(mut body: Body) -> Result<Option<Vec<u8>>, axum::Error> {
    let mut retained = Vec::new();
    let mut size = 0usize;
    let mut too_large = false;
    while let Some(frame) = body.frame().await {
        let frame = frame?;
        if let Some(chunk) = frame.data_ref() {
            size = size.saturating_add(chunk.len());
            if size <= MAX_BODY_BYTES {
                retained.extend_from_slice(chunk);
            } else {
                too_large = true;
            }
        }
    }
    if too_large {
        Ok(None)
    } else {
        Ok(Some(retained))
    }
}

pub(crate) fn request_target(uri: &Uri) -> String {
    // Electron compares Node's request.url literally, including absolute-form
    // scheme/authority. Uri::path_and_query() would incorrectly erase that form.
    uri.to_string()
}

pub(crate) fn json(status: StatusCode, value: Value) -> Response {
    let mut response = Response::new(Body::from(serde_json::to_vec(&value).unwrap_or_default()));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    response
}

pub(crate) fn error(status: StatusCode, message: &'static str) -> Response {
    json(status, json!({"ok":false,"error":message}))
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AgentTerminalMutation {
    Ordinary,
    Handoff,
    Workflow,
}

fn is_browser_protocol_request(target: &str) -> bool {
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return false;
    };
    url.path() == "/api/v1/agent/mcp" || url.path().starts_with("/api/v1/agent/browser/")
}

fn is_browser_static_mutation(target: &str) -> bool {
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return false;
    };
    matches!(
        url.path(),
        "/api/v1/agent/browser/session" | "/api/v1/agent/browser/page"
    )
}

fn agent_terminal_mutation(target: &str) -> Option<AgentTerminalMutation> {
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return None;
    };
    let segments = url
        .path()
        .strip_prefix("/api/v1/agent/")
        .unwrap_or_default()
        .split('/')
        .filter(|segment| !segment.is_empty())
        .collect::<Vec<_>>();
    match segments.as_slice() {
        ["terminals"] | ["session", _, "input" | "close"] => Some(AgentTerminalMutation::Ordinary),
        ["session", _, "handoff-packet"] => Some(AgentTerminalMutation::Handoff),
        ["workflow"] | ["workflow", _, "pause" | "resume" | "cancel"] => {
            Some(AgentTerminalMutation::Workflow)
        }
        ["remote", "host", "start" | "stop" | "pair"]
        | ["remote", "machines"]
        | ["remote", "machines", _] => Some(AgentTerminalMutation::Ordinary),
        _ => None,
    }
}

fn set_terminal_rate_headers(response: &mut Response, decision: RateDecision) {
    let headers = response.headers_mut();
    for (name, value) in [
        ("x-ratelimit-limit", decision.limit),
        ("x-ratelimit-remaining", decision.remaining),
    ] {
        if let Ok(value) = HeaderValue::from_str(&value.to_string()) {
            headers.insert(HeaderName::from_static(name), value);
        }
    }
    headers.insert(
        HeaderName::from_static("x-ratelimit-policy"),
        HeaderValue::from_static("terminal"),
    );
}

fn terminal_rate_limited(decision: RateDecision) -> Response {
    let mut response = json(
        StatusCode::TOO_MANY_REQUESTS,
        json!({
            "ok": false,
            "error": "Too many requests.",
            "code": "rate_limited",
            "bucket": "terminal",
            "limit": decision.limit,
            "remaining": 0,
            "retryAfterMs": decision.retry_after_ms,
        }),
    );
    set_terminal_rate_headers(&mut response, decision);
    let seconds = decision.retry_after_ms.div_ceil(1_000);
    if let Ok(value) = HeaderValue::from_str(&seconds.to_string()) {
        response.headers_mut().insert(header::RETRY_AFTER, value);
    }
    response
}

fn apply_security_headers(headers: &mut HeaderMap) {
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(CSP),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
}

fn apply_artifact_preview_headers(headers: &mut HeaderMap) {
    // Preview documents may run scripts, but their opaque sandbox origin cannot
    // turn a leaked preview URL into same-origin access to Coterm endpoints.
    headers.insert(
        header::CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(PREVIEW_CSP),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.remove(header::X_FRAME_OPTIONS);
}

fn header_text(headers: &HeaderMap, name: HeaderName) -> Option<&str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

pub(crate) fn host_allowed(headers: &HeaderMap, allowed_hosts: &[String]) -> bool {
    if allowed_hosts.is_empty() {
        return true;
    }
    let Some(hostname) = header_text(headers, header::HOST).and_then(normalize_hostname) else {
        return false;
    };
    if matches!(
        hostname.as_str(),
        "127.0.0.1" | "localhost" | "::1" | "[::1]"
    ) {
        return true;
    }
    allowed_hosts
        .iter()
        .filter_map(|allowed| normalize_hostname(allowed))
        .any(|allowed| allowed == hostname)
}

fn normalize_hostname(value: &str) -> Option<String> {
    let trimmed = value.trim().to_lowercase();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = if trimmed.contains("://") {
        Url::parse(&trimmed).ok()?
    } else {
        Url::parse(&format!("http://{trimmed}")).ok()?
    };
    parsed.host_str().map(str::to_lowercase)
}

pub fn origin_allowed(
    origin: Option<&str>,
    host: &str,
    allowed_origin: &str,
    allowed_hosts: &[String],
) -> bool {
    let Some(origin) = origin else {
        return false;
    };
    if allowed_origin != "self" {
        return origin == allowed_origin;
    }
    let Ok(origin_url) = Url::parse(origin) else {
        return false;
    };
    let Ok(host_url) = Url::parse(&format!("http://{host}")) else {
        return false;
    };
    if url_host(&origin_url) == url_host(&host_url) {
        return true;
    }
    if allowed_hosts.is_empty() {
        return false;
    }
    let Some(origin_hostname) = origin_url.host_str().map(str::to_lowercase) else {
        return false;
    };
    allowed_hosts
        .iter()
        .filter_map(|allowed| normalize_hostname(allowed))
        .any(|allowed| allowed == origin_hostname)
}

fn url_host(url: &Url) -> String {
    let hostname = url.host_str().unwrap_or_default();
    match (hostname.contains(':'), url.port()) {
        (true, Some(port)) => format!("[{hostname}]:{port}"),
        (true, None) => format!("[{hostname}]"),
        (false, Some(port)) => format!("{hostname}:{port}"),
        (false, None) => hostname.to_owned(),
    }
}

struct RateEntry {
    count: u64,
    reset_at: Instant,
}

struct RateBucket {
    limit: u64,
    entries: Mutex<HashMap<String, RateEntry>>,
}

impl RateBucket {
    fn new(limit: u64) -> Self {
        Self {
            limit,
            entries: Mutex::new(HashMap::new()),
        }
    }

    fn check(&self, client: &str) -> bool {
        let now = Instant::now();
        let mut entries = self
            .entries
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let entry = entries
            .entry(client.to_owned())
            .or_insert_with(|| RateEntry {
                count: 0,
                reset_at: now + RATE_WINDOW,
            });
        if entry.reset_at <= now {
            entry.count = 0;
            entry.reset_at = now + RATE_WINDOW;
        }
        entry.count = entry.count.saturating_add(1);
        entry.count > self.limit
    }
}

async fn serve_artifact_preview(request: Request<Body>, state: &WebState) -> Response {
    let Some(remote) = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|address| address.ip())
    else {
        return error(StatusCode::FORBIDDEN, "Artifact preview is loopback-only.");
    };
    if !artifact_loopback(remote) {
        return error(StatusCode::FORBIDDEN, "Artifact preview is loopback-only.");
    }
    let target = request_target(request.uri());
    let parsed = match Url::parse("http://localhost").and_then(|base| base.join(&target)) {
        Ok(parsed) => parsed,
        Err(_) => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
        }
    };
    let Some(pathname) = strict_percent_decode(parsed.path()) else {
        return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
    };
    let mut segments = pathname.split('/');
    let _leading = segments.next();
    let _artifact = segments.next();
    let token = segments.next().unwrap_or_default();
    let directory = state
        .artifact_previews
        .as_ref()
        .and_then(|grants| grants.resolve_html_grant(token));
    let Some(directory) = directory else {
        return error(StatusCode::NOT_FOUND, "Preview expired.");
    };
    let relative = segments.collect::<Vec<_>>().join("/");
    serve_static_decoded(&format!("/{relative}"), &directory).await
}

/// Electron's preview guard accepts the IPv4 loopback /8, ::1 and IPv4-mapped
/// loopback. Tailscale Serve intentionally uses the narrower exact-address set.
fn artifact_loopback(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => address.octets()[0] == 127,
        IpAddr::V6(address) => {
            address == std::net::Ipv6Addr::LOCALHOST
                || address
                    .to_ipv4_mapped()
                    .is_some_and(|address| address.octets()[0] == 127)
        }
    }
}

async fn serve_renderer(uri: &Uri, renderer: &RendererAssets) -> Response {
    let decoded_path = match renderer_pathname(uri) {
        Some(path) => path,
        None => {
            return error(StatusCode::INTERNAL_SERVER_ERROR, "Coterm request failed.");
        }
    };
    match renderer {
        RendererAssets::Directory(root) => serve_static_decoded(&decoded_path, root).await,
        RendererAssets::Embedded(assets) => serve_embedded(&decoded_path, assets.as_ref()),
    }
}

fn serve_embedded(decoded_path: &str, assets: &dyn EmbeddedRenderer) -> Response {
    let relative = if decoded_path == "/" {
        "index.html"
    } else {
        decoded_path.strip_prefix('/').unwrap_or(decoded_path)
    };
    // Same containment rule as the directory server: resolve `.`/`..`
    // lexically and refuse anything empty, absolute or climbing out of root.
    let mut parts: Vec<&str> = Vec::new();
    for component in Path::new(relative).components() {
        match component {
            Component::CurDir => {}
            Component::Normal(part) => match part.to_str() {
                Some(part) => parts.push(part),
                None => return error(StatusCode::NOT_FOUND, "Not found."),
            },
            Component::ParentDir => {
                if parts.pop().is_none() {
                    return error(StatusCode::NOT_FOUND, "Not found.");
                }
            }
            Component::Prefix(_) | Component::RootDir => {
                return error(StatusCode::NOT_FOUND, "Not found.");
            }
        }
    }
    if parts.is_empty() {
        return error(StatusCode::NOT_FOUND, "Not found.");
    }
    let key = parts.join("/");
    let Some(bytes) = assets.asset(&key) else {
        return error(StatusCode::NOT_FOUND, "Not found.");
    };
    static_response(bytes, Path::new(&key), &key)
}

async fn serve_static_decoded(decoded_path: &str, root: &Path) -> Response {
    let relative = if decoded_path == "/" {
        "index.html"
    } else {
        decoded_path.strip_prefix('/').unwrap_or(decoded_path)
    };
    let canonical_root = lexical_absolute(root);
    let file = lexical_normalize(&canonical_root.join(relative));
    if file != canonical_root && !file.starts_with(&canonical_root) {
        return error(StatusCode::NOT_FOUND, "Not found.");
    }
    let bytes = match tokio::fs::read(&file).await {
        Ok(bytes) => bytes,
        Err(_) => return error(StatusCode::NOT_FOUND, "Not found."),
    };
    static_response(bytes, &file, relative)
}

fn static_response(bytes: Vec<u8>, file: &Path, relative: &str) -> Response {
    let mut response = Response::new(Body::from(bytes));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(content_type(file)),
    );
    let cache = if relative == "index.html" {
        "no-cache"
    } else if immutable_asset(relative) {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    response
}

fn renderer_pathname(uri: &Uri) -> Option<String> {
    let base = Url::parse("http://localhost").ok()?;
    let target = request_target(uri);
    let parsed = if target.starts_with("///") {
        // WHATWG URL consumes all leading slashes before the network host:
        // new URL("///a", base).pathname is "/", unlike url::Url::join.
        Url::parse(&format!("http://{}", target.trim_start_matches('/'))).ok()?
    } else {
        base.join(&target).ok()?
    };
    strict_percent_decode(parsed.path())
}

fn strict_percent_decode(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len()
                || !bytes[index + 1].is_ascii_hexdigit()
                || !bytes[index + 2].is_ascii_hexdigit()
            {
                return None;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    percent_decode_str(value)
        .decode_utf8()
        .ok()
        .map(|decoded| decoded.into_owned())
}

fn lexical_absolute(path: &Path) -> PathBuf {
    if path.is_absolute() {
        lexical_normalize(path)
    } else {
        let current = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
        lexical_normalize(&current.join(path))
    }
}

fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component.as_os_str());
            }
        }
    }
    normalized
}

fn content_type(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default()
        .to_lowercase();
    match extension.as_str() {
        "html" => "text/html; charset=utf-8",
        "js" | "mjs" => "text/javascript; charset=utf-8",
        "json" => "application/json; charset=utf-8",
        "css" => "text/css; charset=utf-8",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "woff2" => "font/woff2",
        "woff" => "font/woff",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "avif" => "image/avif",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn immutable_asset(relative: &str) -> bool {
    let stem = relative
        .strip_suffix(".js")
        .or_else(|| relative.strip_suffix(".css"));
    let Some(stem) = stem else {
        return false;
    };
    let stem = stem.as_bytes();
    let Some(split) = stem.len().checked_sub(9) else {
        return false;
    };
    stem[split] == b'-'
        && stem[split + 1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

const RATE_LIMIT_EXEMPT: &[&str] = &[
    "bootstrap",
    "getSettings",
    "getDockLayout",
    "getTerminalWorkspace",
    "getTerminalTranscript",
    "getPtyState",
    "getLastCommand",
    "getTerminalDashboard",
    "listAttention",
    "getUsageSnapshot",
    "getSystemActivity",
    "getAgentFileActivity",
    "getDiskOverview",
    "getWorktreeRegistry",
    "listWorkspace",
    "listEvents",
    "listProjectSessions",
    "listTerminals",
    "listAttachments",
    "listClaudeHistory",
    "readClaudeHistory",
    "readArtifact",
    "refreshProviders",
    "search",
    "getConversationSession",
    "selectTile",
    "setExclusive",
    "listWorktrees",
    "getWorktree",
    "worktreeDiffSummary",
    "getAgentLauncherDir",
];

fn is_mutation(method: &str) -> bool {
    !RATE_LIMIT_EXEMPT.contains(&method)
}

#[cfg(test)]
mod tests {
    use super::{RateBucket, immutable_asset, lexical_normalize};
    use std::{path::Path, time::Duration};

    #[test]
    fn immutable_cache_pattern_has_exactly_eight_hash_characters() {
        assert!(immutable_asset("assets/app-ABCD1234.js"));
        assert!(immutable_asset("assets/app-a_b-9876.css"));
        assert!(!immutable_asset("app-ABC123.js"));
        assert!(!immutable_asset("app-ABCDEFGHI.js"));
        assert!(!immutable_asset("app-ABCD1234.JS"));
        assert!(!immutable_asset("app-ABCD1234.json"));
    }

    #[test]
    fn lexical_normalization_does_not_escape_above_the_root() {
        assert_eq!(
            lexical_normalize(Path::new("/safe/root/../../escape")),
            Path::new("/escape")
        );
    }

    #[test]
    fn rejected_attempts_continue_to_consume_quota_and_window_resets() {
        let bucket = RateBucket::new(1);
        assert!(!bucket.check("local"));
        assert!(bucket.check("local"));
        assert!(bucket.check("local"));
        bucket
            .entries
            .lock()
            .unwrap()
            .get_mut("local")
            .unwrap()
            .reset_at = std::time::Instant::now() - Duration::from_millis(1);
        assert!(!bucket.check("local"));
        assert!(!bucket.check("other-client"));
    }
}
