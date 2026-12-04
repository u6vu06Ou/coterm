//! Curated Coterm MCP 2025-06-18 handlers.
//!
//! HTTP serves terminal reads through the same production AgentApi service as
//! REST. Browser definitions/actions are supplied by the optional P8.2 host;
//! no fake browser success is returned while that host is absent. Stdio keeps
//! stdout protocol-only and emits one JSON object per input line.

use std::{io, sync::Arc};

use async_trait::async_trait;
use axum::{
    body::Body,
    http::{HeaderValue, Method, StatusCode, header},
    response::Response,
};
use coterm_security::redact_egress;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};

pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
pub const MCP_BROWSER_CORE_ACTION_IDS: &[&str] = &[
    "web.search",
    "session.create",
    "session.close",
    "page.navigate",
    "page.snapshot",
    "page.screenshot",
    "page.extract",
    "page.click",
    "page.fill",
    "page.type",
    "page.evaluate",
    "page.previewLocalFile",
    "artifact.searchIndex",
    "page.waitFor",
    "page.scroll",
    "page.scrollIntoView",
    "page.hover",
    "page.snapshotDiff",
    "page.networkLog",
    "page.batch",
    "page.fetchToMarkdown",
    "page.elementScreenshot",
    "page.consoleLog",
    "page.assert",
    "page.dialog",
    "page.download",
    "page.batchFill",
];
pub const MCP_TERMINAL_TOOL_NAMES: &[&str] = &[
    "coterm_terminal_sessions",
    "coterm_terminal_read",
    "coterm_resources",
];

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct McpToolError {
    pub code: String,
    pub message: String,
}

impl McpToolError {
    pub fn new(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
        }
    }

    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new("internal_error", message)
    }
}

/// Production browser registry and dispatcher. Defaults make the boundary
/// explicitly unavailable until the feature-gated browser runtime is composed.
#[async_trait]
pub trait BrowserMcpHost: Send + Sync + 'static {
    fn tool_definitions(&self) -> Vec<Value> {
        Vec::new()
    }

    fn curated_tool_names(&self) -> Vec<String> {
        Vec::new()
    }

    async fn list_sessions(&self) -> Value {
        json!([])
    }

    async fn call(&self, _name: &str, _arguments: Value) -> Result<Value, McpToolError> {
        Err(McpToolError::unavailable("Browser runtime unavailable."))
    }
}

/// Terminal callbacks are deliberately narrow: MCP cannot invoke arbitrary RPC
/// or write PTY input, and all three tools are read-only.
#[async_trait]
pub trait CotermMcpHost: BrowserMcpHost {
    async fn terminal_sessions(&self) -> Result<Value, McpToolError> {
        Err(McpToolError::unavailable("Terminal listing unavailable."))
    }

    async fn terminal_read(
        &self,
        _terminal_id: &str,
        _tail_chars: usize,
    ) -> Result<Value, McpToolError> {
        Err(McpToolError::unavailable("Terminal read unavailable."))
    }

    async fn resources(&self) -> Result<Value, McpToolError> {
        Err(McpToolError::unavailable("Resource snapshot unavailable."))
    }
}

#[derive(Clone)]
pub struct CotermMcpHandler {
    host: Arc<dyn CotermMcpHost>,
}

impl CotermMcpHandler {
    pub fn new(host: Arc<dyn CotermMcpHost>) -> Self {
        Self { host }
    }

    /// An id-less tools/call is deliberately not executed. Its result channel
    /// is absent, so a 202 notification must not conceal a browser mutation.
    pub async fn handle(&self, request: Value) -> Option<Value> {
        let id = request.get("id").cloned();
        let notification = id.as_ref().is_none_or(Value::is_null);
        let response_id = id.unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match method {
            "initialize" => Some(response(
                response_id,
                "result",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "coterm", "version": "1"},
                }),
            )),
            "notifications/initialized" | "notifications/cancelled" => None,
            "ping" => Some(response(response_id, "result", json!({}))),
            "tools/list" => {
                let curated = self.host.curated_tool_names();
                let mut tools = self
                    .host
                    .tool_definitions()
                    .into_iter()
                    .filter(|tool| {
                        tool.get("name")
                            .and_then(Value::as_str)
                            .is_some_and(|name| curated.iter().any(|candidate| candidate == name))
                    })
                    .collect::<Vec<_>>();
                tools.extend(terminal_tools());
                Some(response(response_id, "result", json!({"tools": tools})))
            }
            "tools/call" if notification => None,
            "tools/call" => {
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let input = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let result = self.call_tool(name, input).await;
                Some(match result {
                    Ok(result) => response(response_id, "result", tool_text(result)),
                    Err(error) => tool_error(response_id, error),
                })
            }
            _ if notification => None,
            _ => Some(response(
                response_id,
                "error",
                json!({
                    "code": -32601, "message": "MCP method not found.",
                }),
            )),
        }
    }

    async fn call_tool(&self, name: &str, mut input: Value) -> Result<Value, McpToolError> {
        match name {
            "coterm_terminal_sessions" => self.host.terminal_sessions().await,
            "coterm_resources" => self.host.resources().await,
            "coterm_terminal_read" => {
                let terminal_id = input
                    .get("terminalId")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if terminal_id.is_empty() {
                    return Err(McpToolError::new(
                        "invalid_input",
                        "Field 'terminalId' is required.",
                    ));
                }
                let tail_chars = input
                    .get("tailChars")
                    .and_then(Value::as_f64)
                    .filter(|value| value.is_finite())
                    .map_or(2_000, |value| value.trunc().clamp(1.0, 8_000.0) as usize);
                self.host.terminal_read(terminal_id, tail_chars).await
            }
            _ => {
                let curated = self.host.curated_tool_names();
                let known = self
                    .host
                    .tool_definitions()
                    .iter()
                    .any(|tool| tool.get("name").and_then(Value::as_str) == Some(name));
                if !known || !curated.iter().any(|candidate| candidate == name) {
                    return Err(McpToolError::new("invalid_input", "Unknown browser tool."));
                }
                if name == "coterm_browser_screenshot" {
                    if !input.is_object() {
                        input = json!({});
                    }
                    input["artifactOnly"] = Value::Bool(true);
                }
                self.host.call(name, input).await
            }
        }
    }
}

/// Stateless JSON HTTP surface. GET is 405 rather than 404 because strict MCP
/// clients probe the optional SSE stream and require this exact distinction.
pub async fn handle_coterm_mcp_http(
    host: Arc<dyn CotermMcpHost>,
    method: &Method,
    body: &str,
) -> Response<Body> {
    if method != Method::POST {
        return Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(header::ALLOW, HeaderValue::from_static("POST"))
            .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
            .body(Body::from(
                json!({"ok":false,"error":"Method not allowed."}).to_string(),
            ))
            .unwrap_or_else(|_| Response::new(Body::empty()));
    }
    let request = match serde_json::from_str::<Value>(if body.trim().is_empty() {
        "{}"
    } else {
        body
    }) {
        Ok(request) if request.is_object() => request,
        Ok(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "jsonrpc":"2.0", "id":null,
                    "error":{"code":-32600,"message":"Invalid Request: single JSON-RPC object only, no batches."},
                }),
            );
        }
        Err(_) => {
            return json_response(
                StatusCode::BAD_REQUEST,
                json!({
                    "jsonrpc":"2.0", "id":null,
                    "error":{"code":-32700,"message":"Invalid JSON."},
                }),
            );
        }
    };
    match CotermMcpHandler::new(host).handle(request).await {
        Some(result) => json_response(StatusCode::OK, result),
        None => Response::builder()
            .status(StatusCode::ACCEPTED)
            .body(Body::empty())
            .unwrap_or_else(|_| Response::new(Body::empty())),
    }
}

struct BrowserMcpHandler {
    host: Arc<dyn BrowserMcpHost>,
}

impl BrowserMcpHandler {
    async fn handle(&self, request: &Value) -> Value {
        let id = request.get("id").cloned().unwrap_or(Value::Null);
        let method = request
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match method {
            "initialize" => response(
                id,
                "result",
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {"tools": {}, "resources": {}},
                    "serverInfo": {"name": "coterm-browser", "version": "1"},
                }),
            ),
            "notifications/initialized" => response(id, "result", json!({})),
            "tools/list" => response(id, "result", json!({"tools": self.host.tool_definitions()})),
            "resources/list" => response(
                id,
                "result",
                json!({"resources":[{
                    "uri":"coterm-browser://sessions", "name":"Browser sessions", "mimeType":"application/json",
                }]}),
            ),
            "resources/read" => {
                let sessions = serde_json::to_string(&self.host.list_sessions().await)
                    .unwrap_or_else(|_| "[]".to_owned());
                response(
                    id,
                    "result",
                    json!({"contents":[{
                        "uri":"coterm-browser://sessions", "mimeType":"application/json", "text":sessions,
                    }]}),
                )
            }
            "tools/call" => {
                let params = request.get("params").cloned().unwrap_or(Value::Null);
                let name = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let input = params
                    .get("arguments")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let known = self
                    .host
                    .tool_definitions()
                    .iter()
                    .any(|tool| tool.get("name").and_then(Value::as_str) == Some(name));
                if !known {
                    tool_error(
                        id,
                        McpToolError::new("invalid_input", "Unknown browser tool."),
                    )
                } else {
                    match self.host.call(name, input).await {
                        Ok(result) => response(id, "result", tool_text(result)),
                        Err(error) => tool_error(id, error),
                    }
                }
            }
            _ => response(
                id,
                "error",
                json!({"code":-32601,"message":"MCP method not found."}),
            ),
        }
    }
}

/// Serve newline-delimited JSON-RPC without ever contaminating protocol stdout
/// with logs. Browser execution remains behind the typed host boundary.
pub async fn run_browser_mcp_stdio<R, W>(
    host: Arc<dyn BrowserMcpHost>,
    reader: R,
    mut writer: W,
) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let handler = BrowserMcpHandler { host };
    let mut lines = BufReader::new(reader).lines();
    while let Some(line) = lines.next_line().await? {
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(request) => handler.handle(&request).await,
            Err(_) => json!({
                "jsonrpc":"2.0", "id":null,
                "error":{"code":-32700,"message":"Invalid JSON."},
            }),
        };
        writer.write_all(serde_json::to_string(&response).unwrap_or_else(|_| {
            "{\"jsonrpc\":\"2.0\",\"id\":null,\"error\":{\"code\":-32603,\"message\":\"Internal error.\"}}".to_owned()
        }).as_bytes()).await?;
        writer.write_all(b"\n").await?;
        writer.flush().await?;
    }
    Ok(())
}

fn terminal_tools() -> Vec<Value> {
    vec![
        json!({
            "name":"coterm_terminal_sessions",
            "description":concat!(
                "List Coterm terminals: id, cwd, profile, status, isAgent, scrollbackMode. ",
                "Check cwd before dispatching repo work; only drive claude-local-long/claude-local-main/codex-local-main profiles."
            ),
            "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
        }),
        json!({
            "name":"coterm_terminal_read",
            "description":concat!(
                "Read one terminal, bounded. scrollbackMode 'normal' → tail of scrollback (tailChars, default 2000, max 8000); ",
                "'alternate-screen' (fullscreen TUI like Claude Code/vim) → scrollback is '' by design, read screenText instead and NEVER poll for more history."
            ),
            "inputSchema":{
                "type":"object",
                "properties":{
                    "terminalId":{"type":"string","description":"Terminal id from coterm_terminal_sessions."},
                    "tailChars":{"type":"number","description":"Scrollback tail size in normal mode (default 2000, max 8000).","default":2000,"maximum":8000},
                },
                "required":["terminalId"],"additionalProperties":false,
            },
        }),
        json!({
            "name":"coterm_resources",
            "description":concat!(
                "Machine resource board: cpuPercent, memPercent, openTerminals, busyAgents, recommendedMaxNewAgents ",
                "(each pane ~0.6 GiB RAM / ~8% CPU, 20% RAM and 25% CPU headroom kept). ",
                "CHECK THIS before spawning several sub-agents and stay at or below recommendedMaxNewAgents."
            ),
            "inputSchema":{"type":"object","properties":{},"additionalProperties":false},
        }),
    ]
}

fn tool_text(result: Value) -> Value {
    json!({"content":[{"type":"text","text":serde_json::to_string(&result).unwrap_or_else(|_| "null".to_owned())}]})
}

fn tool_error(id: Value, error: McpToolError) -> Value {
    response(
        id,
        "error",
        json!({
            "code":-32000,
            "message":redact_egress(&error.message),
            "data":{"code":error.code},
        }),
    )
}

fn response(id: Value, key: &str, value: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, key:value})
}

fn json_response(status: StatusCode, value: Value) -> Response<Body> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json; charset=utf-8")
        .body(Body::from(value.to_string()))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}
