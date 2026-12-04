use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
    response::Response,
};
use coterm_browser::{
    BrowserActionDefinition, BrowserActionErrorCode, BrowserFeatureGates, BrowserRuntimeTransport,
    BrowserServiceError,
};
use coterm_web::{
    access::{AccessError, AccessIdentity, AccessRequest, AccessVerifier},
    agent_api::AgentApiService,
    agent_browser::SharedBrowserAgentHost,
    server::{WebOperationError, WebOperationOutcome, WebOperations, WebServerOptions, web_router},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

#[derive(Default)]
struct Transport {
    calls: Mutex<Vec<(String, Value)>>,
    fail_next: Mutex<Option<BrowserServiceError>>,
}

impl Transport {
    fn fail_next(&self, code: BrowserActionErrorCode) {
        *self.fail_next.lock().unwrap() = Some(BrowserServiceError::new(code, "safe typed error"));
    }
}

#[async_trait]
impl BrowserRuntimeTransport for Transport {
    async fn execute(
        &self,
        action: &BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError> {
        self.calls.lock().unwrap().push((action.id.clone(), input));
        if let Some(error) = self.fail_next.lock().unwrap().take() {
            return Err(error);
        }
        Ok(match action.id.as_str() {
            "session.list" => json!([]),
            "session.create" => json!({"id": SESSION_ID, "status": "ready"}),
            "page.new" => json!({"id": "page-1", "sessionId": SESSION_ID}),
            _ => Value::Null,
        })
    }
}

fn enabled_host(transport: Arc<Transport>) -> SharedBrowserAgentHost {
    SharedBrowserAgentHost::new(transport).with_feature_gates(BrowserFeatureGates {
        runtime_enabled: true,
        p0: true,
        p1: true,
    })
}

fn service(transport: Arc<Transport>) -> AgentApiService {
    AgentApiService::new(|| Ok(json!({})))
        .with_operations(Arc::new(Workspace), None)
        .with_browser(Arc::new(enabled_host(transport)))
}

async fn body(response: Response) -> (StatusCode, axum::http::HeaderMap, Value) {
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, headers, value)
}

async fn dispatch(
    service: &AgentApiService,
    method: Method,
    target: &str,
    payload: &str,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let settings =
        json!({"agentApi":{"rateLimit":{"terminalPerMinute":120,"browserPerMinute":90}}});
    body(
        service
            .dispatch_with_body(&method, target, payload, &settings)
            .await,
    )
    .await
}

#[tokio::test]
async fn browser_rest_schema_sessions_pages_actions_and_typed_errors_match_contract() {
    let transport = Arc::new(Transport::default());
    let service = service(transport.clone());

    let (status, _, schema) =
        dispatch(&service, Method::GET, "/api/v1/agent/browser/schema", "").await;
    assert_eq!(status, StatusCode::OK);
    let schema = &schema["schema"];
    assert_eq!(schema["schemaVersion"], "1.2", "{schema:#}");
    assert_eq!(schema["runtimeVersion"], "1");
    assert_eq!(
        schema["featureFlags"],
        json!({"superpowersP0":true,"superpowersP1":true})
    );
    assert_eq!(
        schema["limits"],
        json!({"maxSessions":12,"maxPagesPerSession":4,"maxTotalPages":24,"snapshotMaxChars":20_000})
    );
    assert_eq!(schema["rateLimits"]["terminalMutationsPerMinute"], 120);
    assert_eq!(schema["rateLimits"]["browserMutationsPerMinute"], 90);
    assert_eq!(schema["rateLimits"]["mutationsPerMinute"], 90);
    assert_eq!(
        schema["networkLog"],
        json!({"maxEntries":50,"maxTotalChars":5_242_880,"perBodyChars":65_536,"bodies":"text/JSON only; query values redacted; no request headers or cookies"})
    );
    assert_eq!(schema["actions"].as_array().unwrap().len(), 41);
    assert_eq!(schema["endpoints"]["routes"].as_array().unwrap().len(), 6);
    assert!(schema["generatedAt"].as_str().unwrap().ends_with('Z'));

    let (_, _, sessions) =
        dispatch(&service, Method::GET, "/api/v1/agent/browser/sessions", "").await;
    assert_eq!(sessions, json!({"ok":true,"sessions":[]}));
    let (_, _, created) =
        dispatch(&service, Method::POST, "/api/v1/agent/browser/session", "").await;
    assert_eq!(created["session"]["id"], SESSION_ID);
    assert_eq!(
        transport.calls.lock().unwrap().last().unwrap().1,
        json!({"mode":"headless","persistent":false})
    );
    let (_, _, page) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/browser/page",
        &json!({"sessionId":SESSION_ID,"url":"https://example.com"}).to_string(),
    )
    .await;
    assert_eq!(page["page"]["id"], "page-1");

    let (status, _, unavailable) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/browser/action",
        "not-json",
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(unavailable["error"], "Invalid JSON.");
    let (_, _, missing_action) =
        dispatch(&service, Method::POST, "/api/v1/agent/browser/action", "{}").await;
    assert_eq!(missing_action["error"], "Field 'action' is required.");
    let (_, _, unknown) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/browser/action",
        r#"{"action":"evaluateArbitraryNode","input":{}}"#,
    )
    .await;
    assert_eq!(
        unknown,
        json!({"ok":false,"error":"Unsupported browser action.","code":"invalid_input"})
    );

    for (code, expected) in [
        (
            BrowserActionErrorCode::Busy,
            StatusCode::SERVICE_UNAVAILABLE,
        ),
        (
            BrowserActionErrorCode::CaptchaWall,
            StatusCode::from_u16(451).unwrap(),
        ),
        (BrowserActionErrorCode::PolicyDenied, StatusCode::FORBIDDEN),
        (
            BrowserActionErrorCode::ApprovalDenied,
            StatusCode::FORBIDDEN,
        ),
        (BrowserActionErrorCode::NotFound, StatusCode::NOT_FOUND),
        (BrowserActionErrorCode::Ambiguous, StatusCode::CONFLICT),
        (BrowserActionErrorCode::StaleSnapshot, StatusCode::CONFLICT),
        (BrowserActionErrorCode::Timeout, StatusCode::GATEWAY_TIMEOUT),
        (
            BrowserActionErrorCode::InvalidInput,
            StatusCode::BAD_REQUEST,
        ),
    ] {
        transport.fail_next(code);
        let (status, _, error) =
            dispatch(&service, Method::GET, "/api/v1/agent/browser/sessions", "").await;
        assert_eq!(status, expected, "{code:?}");
        assert_eq!(error["code"], code.as_str());
        assert_eq!(error["error"], "safe typed error");
    }

    *transport.fail_next.lock().unwrap() = Some(
        BrowserServiceError::new(BrowserActionErrorCode::Busy, "safe busy")
            .with_retry_after_ms(1_500),
    );
    let (_, headers, busy) =
        dispatch(&service, Method::GET, "/api/v1/agent/browser/sessions", "").await;
    assert_eq!(busy["retryAfterMs"], 1_500);
    assert_eq!(headers["retry-after"], "2");

    *transport.fail_next.lock().unwrap() = Some(
        BrowserServiceError::new(BrowserActionErrorCode::CaptchaWall, "safe wall")
            .with_captcha_hint(
                "example.com:443",
                [
                    "https://lite.duckduckgo.com/lite/?q=".to_owned(),
                    "https://attacker.invalid/steal".to_owned(),
                ],
            ),
    );
    let (_, _, wall) = dispatch(&service, Method::GET, "/api/v1/agent/browser/sessions", "").await;
    assert_eq!(wall["host"], "example.com:443");
    assert_eq!(
        wall["suggestion"],
        json!(["https://lite.duckduckgo.com/lite/?q="])
    );
}

#[tokio::test]
async fn browser_mcp_and_rest_share_the_same_registry_runtime_and_live_tier_gates() {
    let transport = Arc::new(Transport::default());
    let p0 = Arc::new(AtomicBool::new(false));
    let live_p0 = p0.clone();
    let host = SharedBrowserAgentHost::new(transport.clone()).with_live_feature_gates(move || {
        BrowserFeatureGates {
            runtime_enabled: true,
            p0: live_p0.load(Ordering::SeqCst),
            p1: false,
        }
    });
    let service = AgentApiService::new(|| Ok(json!({})))
        .with_operations(Arc::new(Workspace), None)
        .with_browser(Arc::new(host));

    let (_, _, listed) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/mcp",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    )
    .await;
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 30);
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "coterm_browser_wait_for")
    );
    assert!(
        tools
            .iter()
            .any(|tool| tool["name"] == "coterm_terminal_read")
    );

    let page_id = SESSION_ID;
    let wait = json!({"action":"waitFor","input":{"pageId":page_id,"condition":"networkidle"}});
    let (_, _, gated) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/browser/action",
        &wait.to_string(),
    )
    .await;
    assert_eq!(gated["code"], "policy_denied");
    assert!(transport.calls.lock().unwrap().is_empty());

    p0.store(true, Ordering::SeqCst);
    transport.fail_next(BrowserActionErrorCode::NotFound);
    let (status, _, reached) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/browser/action",
        &wait.to_string(),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(reached["code"], "not_found");

    let (_, _, mcp) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/mcp",
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"coterm_browser_session_create","arguments":{}}}"#,
    )
    .await;
    let result: Value =
        serde_json::from_str(mcp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(result["id"], SESSION_ID);
    assert_eq!(
        transport
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(id, _)| id == "session.create")
            .count(),
        1
    );
}

#[tokio::test]
async fn missing_browser_is_503_for_browser_namespace_without_removing_terminal_mcp() {
    let service = AgentApiService::new(|| Ok(json!({}))).with_operations(Arc::new(Workspace), None);
    for (method, path) in [
        (Method::GET, "/api/v1/agent/browser/schema"),
        (Method::POST, "/api/v1/agent/browser/unknown"),
    ] {
        let (status, _, body) = dispatch(&service, method, path, "").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            body,
            json!({"ok":false,"error":"Browser runtime unavailable."})
        );
    }
    let (_, _, tools) = dispatch(
        &service,
        Method::POST,
        "/api/v1/agent/mcp",
        r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
    )
    .await;
    assert_eq!(tools["result"]["tools"].as_array().unwrap().len(), 3);
}

struct NoAccess;
#[async_trait]
impl AccessVerifier for NoAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        Err(AccessError::AuthenticationRequired)
    }
}

struct Workspace;
#[async_trait]
impl WebOperations for Workspace {
    async fn call(
        &self,
        method: &str,
        _args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        match method {
            "getDockLayout" => Ok(WebOperationOutcome::Value(json!({"tiles":[]}))),
            "getSystemActivity" => Ok(WebOperationOutcome::Value(json!({
                "memTotalBytes":8_589_934_592u64,"memUsedBytes":0,"memPercent":0
            }))),
            _ => Ok(WebOperationOutcome::Unavailable),
        }
    }
}

fn browser_app(transport: Arc<Transport>, browser_per_minute: u64) -> axum::Router {
    let service = service(transport);
    web_router(WebServerOptions {
        port: 18_765,
        allowed_origin: "self".to_owned(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(NoAccess),
        operations: Arc::new(Workspace),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            move || json!({"agentApi":{"enabled":true,"token":"local-test-token","rateLimit":{"terminalPerMinute":30,"browserPerMinute":browser_per_minute}}}),
        )),
        agent_api_port: Some(18_765),
        agent_api: Some(Arc::new(service)),
        artifact_previews: None,
        agent_mailbox: None,
    })
}

async fn http(
    app: &axum::Router,
    path: &str,
    payload: String,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let request = Request::builder()
        .method(Method::POST)
        .uri(path)
        .header("host", "localhost:18765")
        .header("authorization", "Bearer local-test-token")
        .body(Body::from(payload))
        .unwrap();
    body(app.clone().oneshot(request).await.unwrap()).await
}

#[tokio::test]
async fn browser_rest_mcp_and_batch_share_one_bucket_without_charging_batch_twice() {
    let transport = Arc::new(Transport::default());
    let app = browser_app(transport.clone(), 1);
    let close = json!({"action":"closeSession","input":{"sessionId":SESSION_ID}}).to_string();
    let (status, headers, _) = http(&app, "/api/v1/agent/browser/action", close.clone()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["x-ratelimit-policy"], "browser");
    assert_eq!(headers["x-ratelimit-remaining"], "0");

    let (status, headers, limited) =
        http(&app, "/api/v1/agent/browser/session", "not-json".to_owned()).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited["bucket"], "browser");
    let retry_after_ms = limited["retryAfterMs"].as_u64().unwrap();
    assert!((59_000..=60_000).contains(&retry_after_ms));
    assert_eq!(headers["retry-after"], "60");
    assert_eq!(headers["x-ratelimit-policy"], "browser");

    let (_, _, read) = http(
        &app,
        "/api/v1/agent/browser/action",
        r#"{"action":"listSessions","input":{}}"#.to_owned(),
    )
    .await;
    assert_eq!(read["ok"], true);
    let (status, _, _terminal) = http(&app, "/api/v1/agent/terminals", "{}".to_owned()).await;
    assert_ne!(status, StatusCode::TOO_MANY_REQUESTS);

    let mcp = json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"coterm_browser_session_close","arguments":{"sessionId":SESSION_ID}}}).to_string();
    let (status, headers, limited) = http(&app, "/api/v1/agent/mcp", mcp).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert_eq!(limited["error"]["data"]["code"], "rate_limited");
    assert_eq!(limited["error"]["data"]["bucket"], "browser");
    assert_eq!(headers["retry-after"], "60");

    let transport = Arc::new(Transport::default());
    let app = browser_app(transport.clone(), 2);
    let batch = json!({"action":"batch","input":{"steps":[
        {"action":"closeSession","input":{"sessionId":SESSION_ID}},
        {"action":"listSessions","input":{}},
        {"action":"closeSession","input":{"sessionId":SESSION_ID}}
    ]}})
    .to_string();
    let (status, headers, result) = http(&app, "/api/v1/agent/browser/action", batch).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(result["result"]["steps"].as_array().unwrap().len(), 3);
    assert_eq!(headers["x-ratelimit-remaining"], "0");
    assert_eq!(transport.calls.lock().unwrap().len(), 3);
    let (status, _, _) = http(&app, "/api/v1/agent/browser/action", close).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
}
