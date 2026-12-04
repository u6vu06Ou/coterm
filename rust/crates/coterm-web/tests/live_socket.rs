use std::{
    collections::HashMap,
    net::TcpListener as StdTcpListener,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::http::{StatusCode, header};
use coterm_core::{AppEventBus, EventChannel};
use coterm_web::{
    access::{AccessError, AccessIdentity, AccessRequest, AccessVerifier, TailscaleAccessVerifier},
    live_socket::{
        AgentApiWorldAccessor, AttentionAccessor, DockLayoutAccessor, LiveSocketOptions,
        UsageAccessor,
    },
    server::{
        RunningWebServer, WebOperationError, WebOperationOutcome, WebOperations, WebServerOptions,
        start_web_server_with_live,
    },
};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        Error as WsError, Message,
        client::IntoClientRequest,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};

#[derive(Clone)]
struct TestAccess;

#[async_trait]
impl AccessVerifier for TestAccess {
    async fn verify(
        &self,
        assertion: Option<&str>,
        _request: &AccessRequest,
    ) -> Result<AccessIdentity, AccessError> {
        if assertion == Some("valid") || assertion.is_none() {
            Ok(AccessIdentity::new("owner@example.com"))
        } else {
            Err(AccessError::AuthenticationRequired)
        }
    }
}

#[derive(Clone)]
struct ReplayGate {
    started: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl Default for ReplayGate {
    fn default() -> Self {
        Self {
            started: Arc::new(Semaphore::new(0)),
            release: Arc::new(Semaphore::new(0)),
        }
    }
}

type RecordedCalls = Arc<Mutex<Vec<(String, Vec<Value>)>>>;

#[derive(Clone, Default)]
struct TestOperations {
    calls: RecordedCalls,
    bootstrap: Arc<Mutex<Option<Value>>>,
    events: Arc<Mutex<HashMap<String, Vec<Value>>>>,
    workspace: Arc<Mutex<Option<Value>>>,
    gate: Option<ReplayGate>,
}

impl TestOperations {
    fn calls(&self, method: &str) -> Vec<Vec<Value>> {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|(current, _)| current == method)
            .map(|(_, args)| args.clone())
            .collect()
    }
}

#[async_trait]
impl WebOperations for TestOperations {
    async fn call(
        &self,
        method: &str,
        args: Vec<Value>,
    ) -> Result<WebOperationOutcome, WebOperationError> {
        self.calls
            .lock()
            .unwrap()
            .push((method.to_owned(), args.clone()));
        match method {
            "bootstrap" => Ok(WebOperationOutcome::Value(
                self.bootstrap
                    .lock()
                    .unwrap()
                    .clone()
                    .unwrap_or_else(|| json!({"conversations":[],"projects":[]})),
            )),
            "listEvents" => {
                if let Some(gate) = &self.gate {
                    gate.started.add_permits(1);
                    gate.release.acquire().await.unwrap().forget();
                }
                let id = args.first().and_then(Value::as_str).unwrap_or_default();
                Ok(WebOperationOutcome::Value(Value::Array(
                    self.events
                        .lock()
                        .unwrap()
                        .get(id)
                        .cloned()
                        .unwrap_or_default(),
                )))
            }
            "getTerminalWorkspace" => Ok(self
                .workspace
                .lock()
                .unwrap()
                .clone()
                .map_or(WebOperationOutcome::Unavailable, WebOperationOutcome::Value)),
            "writeTerminal" | "setExclusive" => Ok(WebOperationOutcome::Undefined),
            "cancelMessage" => Ok(WebOperationOutcome::Value(Value::Null)),
            "createProject" if args.first() == Some(&json!("explode")) => {
                Err(WebOperationError::new("private failure must not leak"))
            }
            "createProject" if args.first() == Some(&json!("slow")) => {
                tokio::time::sleep(Duration::from_millis(100)).await;
                Ok(WebOperationOutcome::Value(json!({"result":"slow"})))
            }
            "createProject" if args.first() == Some(&json!("large")) => Ok(
                WebOperationOutcome::Value(Value::String("x".repeat(2_000_000))),
            ),
            "createProject" => Ok(WebOperationOutcome::Value(json!({
                "method":method,
                "args":args,
            }))),
            _ => Ok(WebOperationOutcome::Unavailable),
        }
    }
}

fn test_port() -> u16 {
    static NEXT: AtomicU16 = AtomicU16::new(18000);
    for _ in 18000..19000 {
        let port = NEXT.fetch_add(1, Ordering::Relaxed);
        if port >= 19000 {
            NEXT.store(18000, Ordering::Relaxed);
            continue;
        }
        if StdTcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("an available isolated test port in 18000-18999")
}

fn server_options(operations: Arc<TestOperations>) -> WebServerOptions {
    WebServerOptions {
        port: test_port(),
        allowed_origin: "https://coterm.example.com".into(),
        allowed_hosts: Vec::new(),
        verify_access: Arc::new(TestAccess),
        operations,
        renderer: None,
        mutation_limit: 1,
        ui_action_limit: 1,
        agent_api_settings: None,
        agent_api_port: None,
        artifact_previews: None,
        agent_mailbox: None,
        agent_api: None,
    }
}

async fn start(operations: TestOperations, live: LiveSocketOptions) -> RunningWebServer {
    start_web_server_with_live(server_options(Arc::new(operations)), live)
        .await
        .unwrap()
}

fn websocket_request(port: u16, path: &str) -> tokio_tungstenite::tungstenite::http::Request<()> {
    let mut request = format!("ws://127.0.0.1:{port}{path}")
        .into_client_request()
        .unwrap();
    request.headers_mut().insert(
        header::ORIGIN,
        "https://coterm.example.com".parse().unwrap(),
    );
    request
}

async fn connect(
    port: u16,
) -> tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>> {
    let (socket, response) = connect_async(websocket_request(port, "/live"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SWITCHING_PROTOCOLS);
    socket
}

async fn next_message(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Message {
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                Some(Ok(message)) => return message,
                Some(Err(error)) => panic!("websocket failed: {error}"),
                None => panic!("websocket closed before the expected message"),
            }
        }
    })
    .await
    .expect("websocket message timeout")
}

async fn next_json(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> Value {
    match next_message(socket).await {
        Message::Text(text) => serde_json::from_str(text.as_str()).unwrap(),
        Message::Binary(bytes) => serde_json::from_slice(&bytes).unwrap(),
        other => panic!("expected JSON, received {other:?}"),
    }
}

async fn next_type(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    kind: &str,
) -> Value {
    loop {
        let message = next_json(socket).await;
        if message.get("type").and_then(Value::as_str) == Some(kind) {
            return message;
        }
    }
}

async fn close(
    socket: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) {
    let _ = socket.close(None).await;
}

#[tokio::test]
async fn live_socket_authenticates_forwards_rpc_and_keeps_clients_independent() {
    let events = AppEventBus::default();
    let operations = TestOperations::default();
    let observed = operations.clone();
    let server = start(operations, LiveSocketOptions::new(events.clone())).await;
    for (path, origin, token) in [
        ("/live?extra=1", Some("https://coterm.example.com"), None),
        ("/live", None, None),
        ("/live", Some("https://wrong.example"), None),
        ("/live", Some("https://coterm.example.com"), Some("bad")),
    ] {
        let mut request = websocket_request(server.port, path);
        request.headers_mut().remove(header::ORIGIN);
        if let Some(origin) = origin {
            request
                .headers_mut()
                .insert(header::ORIGIN, origin.parse().unwrap());
        }
        if let Some(token) = token {
            request
                .headers_mut()
                .insert("cf-access-jwt-assertion", token.parse().unwrap());
        }
        match connect_async(request).await {
            Err(WsError::Http(response)) => assert_eq!(response.status(), StatusCode::UNAUTHORIZED),
            other => panic!("expected undifferentiated 401, got {other:?}"),
        }
    }
    let mut allowed_hosts = server_options(Arc::new(TestOperations::default()));
    allowed_hosts.allowed_hosts = vec!["phone.example".into()];
    allowed_hosts.verify_access = Arc::new(TestAccess);
    allowed_hosts.port = test_port();
    let rejection = start_web_server_with_live(
        WebServerOptions {
            allowed_hosts: allowed_hosts.allowed_hosts.clone(),
            ..allowed_hosts
        },
        LiveSocketOptions::new(AppEventBus::default()),
    )
    .await
    .unwrap();
    let mut bad_host = websocket_request(rejection.port, "/live");
    bad_host
        .headers_mut()
        .insert(header::HOST, "wrong.example".parse().unwrap());
    assert!(matches!(
        connect_async(bad_host).await,
        Err(WsError::Http(response)) if response.status() == StatusCode::UNAUTHORIZED
    ));
    rejection.close().await.unwrap();

    let mut first = connect(server.port).await;
    let mut second = connect(server.port).await;
    events.emit(
        EventChannel::TerminalData,
        json!({"terminalId":"t1","projectId":"p1","data":"ready","revision":3}),
    );
    events.emit(
        EventChannel::TerminalCommand,
        json!({"terminalId":"t1","projectId":"p1","result":{"exitCode":0}}),
    );
    for socket in [&mut first, &mut second] {
        assert_eq!(
            next_type(socket, "terminalData").await,
            json!({"type":"terminalData","payload":{"terminalId":"t1","projectId":"p1","data":"ready","revision":3}})
        );
        assert_eq!(
            next_type(socket, "terminalCommand").await,
            json!({"type":"terminalCommand","payload":{"terminalId":"t1","projectId":"p1","result":{"exitCode":0}}})
        );
    }
    for (id, method, args, expected) in [
        (
            "write",
            "writeTerminal",
            json!([{"terminalId":"t1","data":"dir\r"}]),
            json!({"type":"rpc","id":"write","ok":true}),
        ),
        (
            "null",
            "cancelMessage",
            json!([]),
            json!({"type":"rpc","id":"null","ok":true,"result":null}),
        ),
        (
            "error",
            "createProject",
            json!(["explode"]),
            json!({"type":"rpc","id":"error","ok":false,"error":"Coterm request failed."}),
        ),
        (
            "missing",
            "createTerminal",
            json!([]),
            json!({"type":"rpc","id":"missing","ok":false,"error":"Coterm request failed."}),
        ),
    ] {
        first
            .send(Message::Text(
                json!({"type":"rpc","id":id,"method":method,"args":args})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
        assert_eq!(next_json(&mut first).await, expected);
    }
    first.send(Message::Text("{broken".into())).await.unwrap();
    assert_eq!(
        next_json(&mut first).await,
        json!({"type":"rpc","id":null,"ok":false,"error":"Coterm request failed."})
    );
    events.emit(
        EventChannel::Stream,
        json!({"id":"bus-event","type":"user.message"}),
    );
    assert_eq!(next_type(&mut first, "event").await["type"], "event");
    close(&mut first).await;
    assert_eq!(next_type(&mut second, "event").await["type"], "event");

    first = connect(server.port).await;
    first
        .send(Message::Text(
            json!({"type":"rpc","id":"slow","method":"createProject","args":["slow"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    first
        .send(Message::Text(
            json!({"type":"rpc","id":"fast","method":"createProject","args":["fast"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(next_json(&mut first).await["id"], "fast");
    assert_eq!(next_json(&mut first).await["id"], "slow");
    assert_eq!(
        observed.calls("writeTerminal"),
        vec![vec![json!({"terminalId":"t1","data":"dir\r"})]]
    );
    close(&mut first).await;
    close(&mut second).await;
    server.close().await.unwrap();
}

#[tokio::test]
async fn live_socket_replays_before_pending_events_and_accepts_rpc_during_replay() {
    let events = AppEventBus::default();
    let gate = ReplayGate::default();
    let operations = TestOperations {
        bootstrap: Arc::new(Mutex::new(Some(json!({
            "conversations":[{"id":"conversation-1","projectId":"project-1"}]
        })))),
        events: Arc::new(Mutex::new(HashMap::from([(
            "conversation-1".into(),
            vec![json!({"id":"persisted","type":"user.message","sequence":0})],
        )]))),
        gate: Some(gate.clone()),
        ..TestOperations::default()
    };
    let server = start(operations, LiveSocketOptions::new(events.clone())).await;
    let mut socket = connect(server.port).await;
    gate.started.acquire().await.unwrap().forget();
    events.emit(
        EventChannel::Stream,
        json!({"id":"live","type":"assistant.final","sequence":1}),
    );
    socket
        .send(Message::Text(
            json!({"type":"rpc","id":"during-replay","method":"cancelMessage","args":[]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    assert_eq!(next_json(&mut socket).await["id"], "during-replay");
    gate.release.add_permits(1);
    assert_eq!(
        next_type(&mut socket, "event").await["payload"]["id"],
        "persisted"
    );
    assert_eq!(
        next_type(&mut socket, "event").await["payload"]["id"],
        "live"
    );

    // Reconnect intentionally repeats the full operation-level replay. The
    // terminal revision, not a synthetic conversation cursor, is the cursor.
    close(&mut socket).await;
    let mut reconnected = connect(server.port).await;
    gate.release.add_permits(1);
    assert_eq!(
        next_type(&mut reconnected, "event").await["payload"]["id"],
        "persisted"
    );
    close(&mut reconnected).await;
    server.close().await.unwrap();
}

#[derive(Clone)]
struct StaticDock(Value);

#[async_trait]
impl DockLayoutAccessor for StaticDock {
    async fn get(&self) -> Result<Value, ()> {
        Ok(self.0.clone())
    }
}

fn dock(tiles: Value) -> Arc<dyn DockLayoutAccessor> {
    Arc::new(StaticDock(json!({
        "tiles":tiles,
        "selectedTerminalId":null,
        "exclusiveTerminalId":null,
        "rows":[1],"cols":[[1]],"ptyCols":100,"ptyRows":28
    })))
}

#[tokio::test]
async fn live_socket_replay_is_dock_scoped_and_uses_terminal_revisions() {
    let events = AppEventBus::default();
    let conversations = (0..4)
        .map(|index| json!({"id":format!("c-{index}"),"projectId":format!("p-{index}")}))
        .chain((0..25).map(|index| json!({"id":format!("nc-{index}"),"projectId":"off-dock"})))
        .collect::<Vec<_>>();
    let operations = TestOperations {
        bootstrap: Arc::new(Mutex::new(Some(json!({"conversations":conversations})))),
        events: Arc::new(Mutex::new(
            (0..29)
                .map(|index| {
                    let id = if index < 4 {
                        format!("c-{index}")
                    } else {
                        format!("nc-{}", index - 4)
                    };
                    (id.clone(), vec![json!({"id":id,"type":"assistant.final"})])
                })
                .collect(),
        )),
        workspace: Arc::new(Mutex::new(Some(json!({
            "scrollback":{"terminal-docked":"docked output","terminal-undocked":"undocked output"},
            "scrollbackRevision":{"terminal-docked":7,"terminal-undocked":999}
        })))),
        ..TestOperations::default()
    };
    let observed = operations.clone();
    let tiles = (0..4)
        .map(|index| json!({"terminalId":if index == 0 {"terminal-docked".into()} else {format!("t-{index}")},"projectId":format!("p-{index}")}))
        .collect::<Vec<_>>();
    let mut live = LiveSocketOptions::new(events);
    live.dock_layout = Some(dock(Value::Array(tiles)));
    let server = start(operations, live).await;
    let mut socket = connect(server.port).await;
    let mut replayed_events = Vec::new();
    while replayed_events.len() < 4 {
        replayed_events.push(next_type(&mut socket, "event").await["payload"]["id"].clone());
    }
    assert_eq!(replayed_events, ["c-0", "c-1", "c-2", "c-3"]);
    assert_eq!(
        next_type(&mut socket, "terminalData").await,
        json!({"type":"terminalData","payload":{"terminalId":"terminal-docked","data":"docked output","replace":true,"revision":7}})
    );
    let listed = observed.calls("listEvents");
    assert_eq!(listed.len(), 4);
    assert!(
        listed
            .iter()
            .flatten()
            .all(|id| !id.as_str().unwrap().starts_with("nc-"))
    );
    assert_eq!(
        observed.calls("getTerminalWorkspace"),
        vec![
            vec![json!("p-0")],
            vec![json!("p-1")],
            vec![json!("p-2")],
            vec![json!("p-3")]
        ]
    );
    close(&mut socket).await;
    server.close().await.unwrap();

    let fallback = TestOperations {
        bootstrap: Arc::new(Mutex::new(Some(json!({
            "conversations":[{"id":"missing-pid"},{"id":"off-dock","projectId":"off-dock"}]
        })))),
        events: Arc::new(Mutex::new(HashMap::from([
            ("missing-pid".into(), vec![json!({"id":"missing-pid"})]),
            ("off-dock".into(), vec![json!({"id":"off-dock"})]),
        ]))),
        ..TestOperations::default()
    };
    let observed = fallback.clone();
    let mut live = LiveSocketOptions::new(AppEventBus::default());
    live.dock_layout = Some(dock(json!([{"terminalId":"t","projectId":"p"}])));
    let server = start(fallback, live).await;
    let mut socket = connect(server.port).await;
    assert_eq!(
        next_type(&mut socket, "event").await["payload"]["id"],
        "missing-pid"
    );
    assert_eq!(
        next_type(&mut socket, "event").await["payload"]["id"],
        "off-dock"
    );
    assert_eq!(observed.calls("listEvents").len(), 2);
    close(&mut socket).await;
    server.close().await.unwrap();
}

#[derive(Clone)]
struct StaticAttention(Vec<Value>);
impl AttentionAccessor for StaticAttention {
    fn list(&self) -> Vec<Value> {
        self.0.clone()
    }
}

#[derive(Clone)]
struct StaticValue(Value);
impl UsageAccessor for StaticValue {
    fn get(&self) -> Value {
        self.0.clone()
    }
}
impl AgentApiWorldAccessor for StaticValue {
    fn get(&self) -> Value {
        self.0.clone()
    }
}

#[tokio::test]
async fn live_socket_hydrates_accessors_coalesces_state_and_skips_geometry() {
    let events = AppEventBus::default();
    let mut live = LiveSocketOptions::new(events.clone());
    live.dock_layout = Some(dock(json!([])));
    live.attention = Some(Arc::new(StaticAttention(vec![json!({"id":"unresolved"})])));
    live.usage = Some(Arc::new(StaticValue(json!({"fetchedAt":1}))));
    live.agentapi_world = Some(Arc::new(StaticValue(json!([{"id":"world"}]))));
    let server = start(TestOperations::default(), live).await;
    let mut socket = connect(server.port).await;
    assert_eq!(
        next_type(&mut socket, "attentionChanged").await["payload"]["id"],
        "unresolved"
    );
    assert_eq!(
        next_type(&mut socket, "usageChanged").await["payload"]["fetchedAt"],
        1
    );
    assert_eq!(
        next_type(&mut socket, "agentapiWorldChanged").await["payload"][0]["id"],
        "world"
    );

    events.emit(
        EventChannel::PtyStateChanged,
        json!({"terminalId":"t1","state":"working"}),
    );
    events.emit(
        EventChannel::PtyStateChanged,
        json!({"terminalId":"t1","state":"ready"}),
    );
    events.emit(
        EventChannel::TerminalListChanged,
        json!({"projectId":"p1","revision":1}),
    );
    events.emit(
        EventChannel::TerminalListChanged,
        json!({"projectId":"p1","revision":2}),
    );
    events.emit(
        EventChannel::TerminalGeometryChanged,
        json!({"terminalId":"t1","cols":120}),
    );
    events.emit(
        EventChannel::TerminalData,
        json!({"terminalId":"t1","data":"immediate","revision":1}),
    );
    // Geometry is not coalesced: it reaches the viewer before the data that
    // was produced for the new grid.
    assert_eq!(
        next_type(&mut socket, "terminalGeometry").await["payload"]["cols"],
        120
    );
    assert_eq!(
        next_type(&mut socket, "terminalData").await["payload"]["data"],
        "immediate"
    );
    assert_eq!(
        next_type(&mut socket, "ptyStateChanged").await["payload"]["state"],
        "ready"
    );
    assert_eq!(
        next_type(&mut socket, "terminalListChanged").await["payload"]["revision"],
        2
    );

    events.emit(
        EventChannel::DockLayoutChanged,
        json!({"tiles":[],"updated":true}),
    );
    events.emit(
        EventChannel::AttentionChanged,
        json!({"id":"live-attention"}),
    );
    events.emit(EventChannel::UsageChanged, json!({"fetchedAt":2}));
    events.emit(
        EventChannel::AgentApiWorldChanged,
        json!([{"id":"updated"}]),
    );
    assert_eq!(
        next_type(&mut socket, "dockLayout").await["payload"]["updated"],
        true
    );
    assert_eq!(
        next_type(&mut socket, "attentionChanged").await["payload"]["id"],
        "live-attention"
    );
    assert_eq!(
        next_type(&mut socket, "usageChanged").await["payload"]["fetchedAt"],
        2
    );
    assert_eq!(
        next_type(&mut socket, "agentapiWorldChanged").await["payload"][0]["id"],
        "updated"
    );
    close(&mut socket).await;
    server.close().await.unwrap();
}

#[tokio::test]
async fn live_socket_enforces_incoming_cap_but_allows_large_outgoing_frames() {
    let server = start(
        TestOperations::default(),
        LiveSocketOptions::new(AppEventBus::default()),
    )
    .await;
    let mut socket = connect(server.port).await;
    socket
        .send(Message::Text("x".repeat(1_000_000).into()))
        .await
        .unwrap();
    assert_eq!(next_json(&mut socket).await["ok"], false);
    socket
        .send(Message::Text(
            json!({"type":"rpc","id":"large","method":"createProject","args":["large"]})
                .to_string()
                .into(),
        ))
        .await
        .unwrap();
    let large = next_json(&mut socket).await;
    assert_eq!(large["id"], "large");
    assert_eq!(large["result"].as_str().unwrap().len(), 2_000_000);
    socket
        .send(Message::Text("x".repeat(1_000_001).into()))
        .await
        .unwrap();
    let rejected = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match socket.next().await {
                Some(Ok(Message::Ping(_) | Message::Pong(_))) => {}
                result => break result,
            }
        }
    })
    .await
    .expect("oversized-frame rejection timeout");
    match rejected {
        Some(Ok(Message::Close(Some(CloseFrame { code, .. })))) => {
            assert_eq!(code, CloseCode::Size)
        }
        // Windows may report the server's close-on-size-limit as a TCP reset
        // before the client's close frame can be read. Either observation
        // proves that the oversized incoming message was rejected.
        #[cfg(windows)]
        Some(Err(WsError::Io(error))) if error.kind() == std::io::ErrorKind::ConnectionReset => {}
        other => panic!("expected 1009 or Windows connection reset, got {other:?}"),
    }
    server.close().await.unwrap();
}

#[tokio::test]
async fn live_socket_tailscale_origin_and_server_shutdown_match_electron() {
    let operations = Arc::new(TestOperations::default());
    let mut options = server_options(operations);
    options.port = test_port();
    options.allowed_origin = "self".into();
    options.allowed_hosts = vec!["desktop.example.ts.net".into()];
    options.verify_access = Arc::new(TailscaleAccessVerifier::new(Some(
        "owner@example.com".into(),
    )));
    let server =
        start_web_server_with_live(options, LiveSocketOptions::new(AppEventBus::default()))
            .await
            .unwrap();
    let mut request = websocket_request(server.port, "/live");
    request.headers_mut().insert(
        header::ORIGIN,
        "https://desktop.example.ts.net:8443".parse().unwrap(),
    );
    request
        .headers_mut()
        .insert("tailscale-user-login", "owner@example.com".parse().unwrap());
    let (mut socket, _) = connect_async(request).await.unwrap();
    server.close().await.unwrap();
    match tokio::time::timeout(Duration::from_secs(2), socket.next())
        .await
        .unwrap()
    {
        // ws.terminate intentionally has no closing handshake (equivalent to
        // a client observing abnormal 1006 closure).
        Some(Err(WsError::Protocol(
            tokio_tungstenite::tungstenite::error::ProtocolError::ResetWithoutClosingHandshake,
        )))
        | Some(Err(WsError::Io(_)))
        | None => {}
        Some(Ok(Message::Close(_) | Message::Frame(_))) => {}
        other => panic!("expected immediate server-shutdown disconnect, got {other:?}"),
    }
}

#[tokio::test]
async fn live_socket_broadcast_lag_forces_replay_instead_of_silent_loss() {
    let events = AppEventBus::new(1);
    let server = start(
        TestOperations::default(),
        LiveSocketOptions::new(events.clone()),
    )
    .await;
    let mut socket = connect(server.port).await;
    tokio::time::sleep(Duration::from_millis(30)).await;
    events.emit(EventChannel::ProfilesChanged, json!(["old"]));
    events.emit(EventChannel::ProfilesChanged, json!(["new"]));
    loop {
        match next_message(&mut socket).await {
            Message::Close(Some(CloseFrame { code, reason })) => {
                assert_eq!(code, CloseCode::Again);
                assert_eq!(reason.as_str(), "Client is too slow.");
                break;
            }
            Message::Text(_) => {}
            other => panic!("expected lag close, got {other:?}"),
        }
    }
    server.close().await.unwrap();
}
