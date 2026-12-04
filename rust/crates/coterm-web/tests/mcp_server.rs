use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{Method, Request, StatusCode},
    response::Response,
};
use coterm_web::{
    access::{AccessError, AccessIdentity, AccessRequest, AccessVerifier},
    agent_api::{AgentApiService, AgentTerminalViews},
    mcp_server::{
        BrowserMcpHost, CotermMcpHandler, CotermMcpHost, McpToolError, handle_coterm_mcp_http,
        run_browser_mcp_stdio,
    },
    server::{WebOperationError, WebOperationOutcome, WebOperations, WebServerOptions, web_router},
};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

#[derive(Default)]
struct Fixture {
    reads: Mutex<Vec<(String, usize)>>,
    browser_calls: Mutex<Vec<(String, Value)>>,
    fail_browser: bool,
}

#[async_trait]
impl CotermMcpHost for Fixture {
    async fn terminal_sessions(&self) -> Result<Value, McpToolError> {
        Ok(json!({"terminalCount": 1, "terminals": [{"id": "t1"}]}))
    }

    async fn terminal_read(
        &self,
        terminal_id: &str,
        tail_chars: usize,
    ) -> Result<Value, McpToolError> {
        self.reads
            .lock()
            .unwrap()
            .push((terminal_id.to_owned(), tail_chars));
        Ok(json!({"scrollbackMode": "normal", "scrollback": "tail"}))
    }

    async fn resources(&self) -> Result<Value, McpToolError> {
        Ok(json!({"recommendedMaxNewAgents": 2}))
    }
}

#[async_trait]
impl BrowserMcpHost for Fixture {
    fn tool_definitions(&self) -> Vec<Value> {
        vec![
            json!({"name":"coterm_browser_navigate","description":"Navigate","inputSchema":{"type":"object","additionalProperties":false}}),
            json!({"name":"coterm_browser_back","description":"Back","inputSchema":{"type":"object","additionalProperties":false}}),
        ]
    }

    fn curated_tool_names(&self) -> Vec<String> {
        vec!["coterm_browser_navigate".to_owned()]
    }

    async fn list_sessions(&self) -> Value {
        json!([{"id":"session-1"}])
    }

    async fn call(&self, name: &str, arguments: Value) -> Result<Value, McpToolError> {
        self.browser_calls
            .lock()
            .unwrap()
            .push((name.to_owned(), arguments.clone()));
        if self.fail_browser {
            return Err(McpToolError::new(
                "invalid_input",
                "Bad /home/alice/private.txt and Bearer super-secret-token",
            ));
        }
        Ok(json!({"name": name, "arguments": arguments}))
    }
}

fn rpc(id: i64, method: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":method})
}

async fn body(response: Response<Body>) -> (StatusCode, axum::http::HeaderMap, Value) {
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

#[tokio::test]
async fn mcp_server_initialize_notifications_ping_and_unknown_methods_match_json_rpc() {
    let handler = CotermMcpHandler::new(Arc::new(Fixture::default()));
    let initialized = handler.handle(rpc(1, "initialize")).await.unwrap();
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(initialized["result"]["capabilities"], json!({"tools":{}}));
    assert_eq!(
        initialized["result"]["serverInfo"],
        json!({"name":"coterm","version":"1"})
    );
    assert_eq!(
        handler.handle(rpc(8, "ping")).await.unwrap()["result"],
        json!({})
    );
    assert!(
        handler
            .handle(json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
            .await
            .is_none()
    );
    assert!(
        handler
            .handle(json!({"jsonrpc":"2.0","method":"notifications/cancelled"}))
            .await
            .is_none()
    );
    assert!(
        handler
            .handle(
                json!({"jsonrpc":"2.0","method":"tools/call","params":{"name":"coterm_resources"}})
            )
            .await
            .is_none()
    );
    assert_eq!(
        handler.handle(rpc(9, "unknown")).await.unwrap()["error"],
        json!({"code":-32601,"message":"MCP method not found."})
    );
}

#[tokio::test]
async fn mcp_server_terminal_tools_validate_clamp_and_return_text_content() {
    let fixture = Arc::new(Fixture::default());
    let handler = CotermMcpHandler::new(fixture.clone());
    let tools = handler.handle(rpc(1, "tools/list")).await.unwrap();
    let listed = tools["result"]["tools"].as_array().unwrap();
    assert!(
        listed
            .iter()
            .any(|tool| tool["name"] == "coterm_terminal_sessions")
    );
    assert!(
        listed
            .iter()
            .any(|tool| tool["name"] == "coterm_terminal_read")
    );
    assert!(listed.iter().any(|tool| tool["name"] == "coterm_resources"));
    assert!(
        listed
            .iter()
            .any(|tool| tool["name"] == "coterm_browser_navigate")
    );
    assert!(
        !listed
            .iter()
            .any(|tool| tool["name"] == "coterm_browser_back")
    );
    assert!(
        listed
            .iter()
            .all(|tool| tool["inputSchema"]["additionalProperties"] != json!(true))
    );

    for (tail, expected) in [
        (Value::Null, 2000),
        (json!(999_999), 8000),
        (json!(0), 1),
        (json!(8.9), 8),
    ] {
        let arguments = if tail.is_null() {
            json!({"terminalId":"t1"})
        } else {
            json!({"terminalId":"t1","tailChars":tail})
        };
        let response = handler.handle(json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"coterm_terminal_read","arguments":arguments}})).await.unwrap();
        assert_eq!(response["result"]["content"][0]["type"], "text");
        assert!(
            response["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .contains("tail")
        );
        assert_eq!(
            fixture.reads.lock().unwrap().last().unwrap(),
            &("t1".to_owned(), expected)
        );
    }
    let missing = handler.handle(json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"coterm_terminal_read","arguments":{}}})).await.unwrap();
    assert_eq!(missing["error"]["code"], -32000);
    assert_eq!(
        missing["error"]["message"],
        "Field 'terminalId' is required."
    );
    assert_eq!(missing["error"]["data"]["code"], "invalid_input");
}

#[tokio::test]
async fn mcp_server_browser_curation_dispatch_and_safe_typed_errors() {
    let fixture = Arc::new(Fixture {
        fail_browser: true,
        ..Fixture::default()
    });
    let handler = CotermMcpHandler::new(fixture);
    for name in ["coterm_browser_back", "not_a_tool"] {
        let response = handler.handle(json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":name,"arguments":{}}})).await.unwrap();
        assert_eq!(response["error"]["message"], "Unknown browser tool.");
        assert_eq!(response["error"]["data"]["code"], "invalid_input");
    }
    let failed = handler.handle(json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"coterm_browser_navigate","arguments":{"url":"https://example.test"}}})).await.unwrap();
    assert_eq!(failed["error"]["data"]["code"], "invalid_input");
    let message = failed["error"]["message"].as_str().unwrap();
    assert!(!message.contains("alice"));
    assert!(!message.contains("super-secret-token"));
}

#[tokio::test]
async fn mcp_server_http_rejects_malformed_batches_scalars_and_optional_sse() {
    let host = Arc::new(Fixture::default());
    for (input, code, message) in [
        ("{", -32700, "Invalid JSON."),
        (
            "null",
            -32600,
            "Invalid Request: single JSON-RPC object only, no batches.",
        ),
        (
            "[]",
            -32600,
            "Invalid Request: single JSON-RPC object only, no batches.",
        ),
        (
            "1",
            -32600,
            "Invalid Request: single JSON-RPC object only, no batches.",
        ),
    ] {
        let (status, _, response) =
            body(handle_coterm_mcp_http(host.clone(), &Method::POST, input).await).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(response["error"]["code"], code);
        assert_eq!(response["error"]["message"], message);
        assert_eq!(response["id"], Value::Null);
    }
    let (status, headers, _) =
        body(handle_coterm_mcp_http(host.clone(), &Method::GET, "").await).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers["allow"], "POST");
    assert_eq!(headers["content-type"], "application/json; charset=utf-8");
    let (status, _, response) =
        body(handle_coterm_mcp_http(host.clone(), &Method::POST, "   ").await).await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(response.is_null());
    let (status, _, response) = body(
        handle_coterm_mcp_http(
            host,
            &Method::POST,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    assert!(response.is_null());
}

#[tokio::test]
async fn mcp_server_stdio_supports_full_browser_protocol_and_invalid_json() {
    let fixture = Arc::new(Fixture::default());
    let input = concat!(
        "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"notifications/initialized\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"tools/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"resources/list\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"resources/read\"}\n",
        "{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"tools/call\",\"params\":{\"name\":\"coterm_browser_back\",\"arguments\":{}}}\n",
        "not-json\n"
    );
    let mut output = Vec::new();
    run_browser_mcp_stdio(fixture.clone(), input.as_bytes(), &mut output)
        .await
        .unwrap();
    let lines = String::from_utf8(output).unwrap();
    let responses = lines
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(responses.len(), 7);
    assert_eq!(
        responses[0]["result"]["capabilities"],
        json!({"tools":{},"resources":{}})
    );
    assert_eq!(
        responses[0]["result"]["serverInfo"],
        json!({"name":"coterm-browser","version":"1"})
    );
    assert_eq!(responses[1]["result"], json!({}));
    assert_eq!(responses[2]["result"]["tools"].as_array().unwrap().len(), 2);
    assert_eq!(
        responses[3]["result"]["resources"][0]["uri"],
        "coterm-browser://sessions"
    );
    assert!(
        responses[4]["result"]["contents"][0]["text"]
            .as_str()
            .unwrap()
            .contains("session-1")
    );
    assert_eq!(responses[5]["result"]["content"][0]["type"], "text");
    assert_eq!(
        fixture.browser_calls.lock().unwrap()[0].0,
        "coterm_browser_back"
    );
    assert_eq!(
        responses[6]["error"],
        json!({"code":-32700,"message":"Invalid JSON."})
    );
    assert!(
        responses
            .iter()
            .all(|response| response["jsonrpc"] == "2.0")
    );
}

struct Workspace;

#[async_trait]
impl WebOperations for Workspace {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        let value = match method {
            "getDockLayout" => {
                json!({"selectedTerminalId":"t1","tiles":[{"projectId":"p1","terminalId":"t1","weight":1}]})
            }
            "listTerminals" => {
                assert_eq!(args, vec![json!("p1")]);
                json!([{"id":"t1","projectId":"p1","cwd":"/workspace","profile":"bash","status":"running","isAgent":false}])
            }
            "getTerminalWorkspace" => json!({
                "terminals":[{"id":"t1","projectId":"p1","cwd":"/workspace"}],
                "scrollback":{"t1":"abcdef"},
            }),
            "getLastCommand" => Value::Null,
            "getSystemActivity" => {
                json!({"cpuPercent":0,"memUsedBytes":0,"memTotalBytes":8_589_934_592u64,"memPercent":0})
            }
            _ => return Ok(WebOperationOutcome::Unavailable),
        };
        Ok(WebOperationOutcome::Value(value))
    }
}

struct Views;
impl AgentTerminalViews for Views {
    fn scrollback_mode(&self, _terminal_id: &str) -> Option<&'static str> {
        Some("normal")
    }
    fn screen_snapshot(&self, _terminal_id: &str) -> Option<String> {
        None
    }
}

#[tokio::test]
async fn mcp_server_production_agent_route_uses_live_terminal_and_resource_operations() {
    let service = AgentApiService::new(|| Ok(json!({})))
        .with_operations(Arc::new(Workspace), Some(Arc::new(Views)));
    let (status, headers, _) = body(
        service
            .dispatch_with_body(&Method::GET, "/api/v1/agent/mcp", "", &Value::Null)
            .await,
    )
    .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(headers["allow"], "POST");

    let sessions = service.dispatch_with_body(&Method::POST, "/api/v1/agent/mcp", r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"coterm_terminal_sessions","arguments":{}}}"#, &Value::Null).await;
    let (_, _, sessions) = body(sessions).await;
    let sessions: Value =
        serde_json::from_str(sessions["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(sessions["selectedTerminalId"], "t1");
    assert_eq!(sessions["terminalCount"], 1);
    assert_eq!(sessions["maxTerminals"], 12);
    assert_eq!(sessions["scrollbackModes"], json!({"t1":"normal"}));
    assert_eq!(sessions["terminals"][0]["id"], "t1");
    assert!(sessions.get("liveTerminalCount").is_none());

    let read = service.dispatch_with_body(&Method::POST, "/api/v1/agent/mcp", r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"coterm_terminal_read","arguments":{"terminalId":"t1","tailChars":3}}}"#, &Value::Null).await;
    let (_, _, read) = body(read).await;
    let read: Value =
        serde_json::from_str(read["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(read["scrollback"], "def");
    assert_eq!(read["scrollbackMode"], "normal");
    assert_eq!(read["truncated"], true);
    assert_eq!(read["screenText"], Value::Null);
    assert_eq!(read["lastCommand"], Value::Null);

    let missing = service.dispatch_with_body(&Method::POST, "/api/v1/agent/mcp", r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"coterm_terminal_read","arguments":{"terminalId":"missing"}}}"#, &Value::Null).await;
    let (_, _, missing) = body(missing).await;
    assert_eq!(missing["error"]["data"]["code"], "not_found");
    assert_eq!(missing["error"]["message"], "Terminal not in dock.");

    let resources = service.dispatch_with_body(&Method::POST, "/api/v1/agent/mcp", r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"coterm_resources","arguments":{}}}"#, &Value::Null).await;
    let (_, _, resources) = body(resources).await;
    let resources: Value =
        serde_json::from_str(resources["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(resources["openTerminals"], 1);
    assert_eq!(resources["busyAgents"], 0);
    assert_eq!(resources["memTotalBytes"], 8_589_934_592u64);
    assert!(resources["recommendedMaxNewAgents"].is_number());
}

#[derive(Default)]
struct NoRemoteAccess(std::sync::atomic::AtomicUsize);

#[async_trait]
impl AccessVerifier for NoRemoteAccess {
    async fn verify(
        &self,
        _assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        Err(AccessError::AuthenticationRequired)
    }
}

#[tokio::test]
async fn mcp_server_http_uses_agent_token_host_body_cap_and_skips_remote_auth() {
    let remote = Arc::new(NoRemoteAccess::default());
    let service = AgentApiService::new(|| Ok(json!({})))
        .with_operations(Arc::new(Workspace), Some(Arc::new(Views)));
    let app = web_router(WebServerOptions {
        port: 18_765,
        allowed_origin: "self".to_owned(),
        allowed_hosts: Vec::new(),
        verify_access: remote.clone(),
        operations: Arc::new(Workspace),
        renderer: None,
        mutation_limit: 120,
        ui_action_limit: 600,
        agent_api_settings: Some(Arc::new(
            || json!({"agentApi":{"enabled":true,"token":"local-test-token"}}),
        )),
        agent_api_port: Some(18_765),
        agent_api: Some(Arc::new(service)),
        artifact_previews: None,
        agent_mailbox: None,
    });
    let initialize = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}"#;
    let request = |authorization: &str, host: &str, payload: String| {
        Request::builder()
            .method(Method::POST)
            .uri("/api/v1/agent/mcp")
            .header("host", host)
            .header("authorization", authorization)
            .body(Body::from(payload))
            .unwrap()
    };
    let denied = app
        .clone()
        .oneshot(request(
            "Bearer wrong",
            "localhost:18765",
            initialize.to_owned(),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::UNAUTHORIZED);
    let denied = app
        .clone()
        .oneshot(request(
            "Bearer local-test-token",
            "example.test",
            initialize.to_owned(),
        ))
        .await
        .unwrap();
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    let accepted = app
        .clone()
        .oneshot(request(
            "Bearer local-test-token",
            "localhost:18765",
            initialize.to_owned(),
        ))
        .await
        .unwrap();
    let (status, headers, response) = body(accepted).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(response["result"]["serverInfo"]["name"], "coterm");
    assert_eq!(headers["content-type"], "application/json; charset=utf-8");
    let oversized = app
        .oneshot(request(
            "Bearer local-test-token",
            "localhost:18765",
            " ".repeat(1_000_001),
        ))
        .await
        .unwrap();
    assert_eq!(oversized.status(), StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(remote.0.load(std::sync::atomic::Ordering::Relaxed), 0);
}
