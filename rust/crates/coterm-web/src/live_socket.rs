//! Authenticated live WebSocket transport.
//!
//! Conversation events are replayed through the same operation bridge as HTTP
//! RPC. Live bus events are subscribed before replay starts and held FIFO until
//! replay finishes; terminal snapshots carry their per-terminal revision cursor.

use std::{
    collections::HashSet,
    future::pending,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use async_trait::async_trait;
use axum::{
    body::Body,
    extract::{
        FromRequestParts, WebSocketUpgrade,
        ws::{CloseFrame, Message, Utf8Bytes, WebSocket, close_code},
    },
    http::{Method, Request, Response, StatusCode, header},
    response::{IntoResponse, Response as AxumResponse},
};
use coterm_core::{AppEvent, AppEventBus, EventChannel};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinSet,
    time::{Instant, interval_at},
};

use crate::{
    access::{AccessRequest, AccessVerifier},
    rpc::is_rpc_method,
    server::{
        WebOperationOutcome, WebOperations, host_allowed, normalize_javascript_numbers,
        origin_allowed, request_target,
    },
};

pub const MAX_BUFFERED_BYTES: usize = 16_000_000;

const fn over_buffer_limit(buffered: usize) -> bool {
    buffered > MAX_BUFFERED_BYTES
}
const MAX_INCOMING_BYTES: usize = 1_000_000;
const STATE_COALESCE: Duration = Duration::from_millis(24);
const HEARTBEAT: Duration = Duration::from_secs(30);

#[async_trait]
pub trait DockLayoutAccessor: Send + Sync + 'static {
    async fn get(&self) -> Result<Value, ()>;
}

pub trait AttentionAccessor: Send + Sync + 'static {
    fn list(&self) -> Vec<Value>;
}

pub trait UsageAccessor: Send + Sync + 'static {
    fn get(&self) -> Value;
}

pub trait AgentApiWorldAccessor: Send + Sync + 'static {
    fn get(&self) -> Value;
}

pub struct LiveSocketOptions {
    pub events: AppEventBus,
    pub dock_layout: Option<Arc<dyn DockLayoutAccessor>>,
    pub attention: Option<Arc<dyn AttentionAccessor>>,
    pub usage: Option<Arc<dyn UsageAccessor>>,
    pub agentapi_world: Option<Arc<dyn AgentApiWorldAccessor>>,
}

impl LiveSocketOptions {
    pub fn new(events: AppEventBus) -> Self {
        Self {
            events,
            dock_layout: None,
            attention: None,
            usage: None,
            agentapi_world: None,
        }
    }
}

pub(crate) struct LiveService {
    options: LiveSocketOptions,
    operations: Arc<dyn WebOperations>,
    shutdown: watch::Sender<bool>,
}

impl LiveService {
    pub(crate) fn new(options: LiveSocketOptions, operations: Arc<dyn WebOperations>) -> Self {
        let (shutdown, _) = watch::channel(false);
        Self {
            options,
            operations,
            shutdown,
        }
    }

    pub(crate) fn shutdown_sender(&self) -> watch::Sender<bool> {
        self.shutdown.clone()
    }
}

/// All upgrade rejections deliberately share Electron's undifferentiated 401;
/// details about Host, Origin, or identity never escape to the socket caller.
pub(crate) async fn upgrade(
    service: Arc<LiveService>,
    allowed_origin: &str,
    allowed_hosts: &[String],
    verifier: Arc<dyn AccessVerifier>,
    request: Request<Body>,
) -> AxumResponse {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok());
    let host = request
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let access_request = AccessRequest::from_http(&request);
    let assertion = request
        .headers()
        .get("cf-access-jwt-assertion")
        .and_then(|value| value.to_str().ok());
    let allowed = request.method() == Method::GET
        && request_target(request.uri()) == "/live"
        && host_allowed(request.headers(), allowed_hosts)
        && origin_allowed(origin, host, allowed_origin, allowed_hosts)
        && verifier.verify(assertion, &access_request).await.is_ok();
    if !allowed {
        return Response::builder()
            .status(StatusCode::UNAUTHORIZED)
            .header(header::CONNECTION, "close")
            .body(Body::empty())
            .expect("fixed upgrade rejection response");
    }

    let (mut parts, _) = request.into_parts();
    let upgrade = match WebSocketUpgrade::from_request_parts(&mut parts, &()).await {
        Ok(upgrade) => upgrade,
        Err(rejection) => return rejection.into_response(),
    };
    upgrade
        .max_message_size(MAX_INCOMING_BYTES)
        .max_frame_size(MAX_INCOMING_BYTES)
        .on_upgrade(move |socket| bind_client(socket, service))
}

#[derive(Clone)]
struct LiveMessage {
    kind: &'static str,
    payload: Value,
}

impl LiveMessage {
    fn new(kind: &'static str, payload: Value) -> Self {
        Self { kind, payload }
    }

    fn into_json(self) -> Value {
        json!({"type":self.kind,"payload":self.payload})
    }
}

enum Outbound {
    Text { text: Utf8Bytes, bytes: usize },
    Ping,
    Close { code: u16, reason: &'static str },
    PeerClose(Option<CloseFrame>),
    Terminate,
}

#[derive(Clone)]
struct ClientWriter {
    sender: mpsc::UnboundedSender<Outbound>,
    buffered: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
}

impl ClientWriter {
    fn send(&self, message: LiveMessage) {
        self.send_json(message.into_json());
    }

    fn send_json(&self, value: Value) {
        if !self.open.load(Ordering::Acquire) {
            return;
        }
        let Ok(text) = serde_json::to_string(&value) else {
            return;
        };
        let bytes = text.len();
        // Match ws.bufferedAmount: the triggering frame is rejected only when
        // already pending bytes are strictly above (not equal to) the ceiling.
        if over_buffer_limit(self.buffered.load(Ordering::Acquire)) {
            self.close(close_code::AGAIN, "Client is too slow.");
            return;
        }
        self.buffered.fetch_add(bytes, Ordering::AcqRel);
        if self
            .sender
            .send(Outbound::Text {
                text: Utf8Bytes::from(text),
                bytes,
            })
            .is_err()
        {
            self.buffered.fetch_sub(bytes, Ordering::AcqRel);
            self.open.store(false, Ordering::Release);
        }
    }

    fn ping(&self) {
        let _ = self.sender.send(Outbound::Ping);
    }

    fn close(&self, code: u16, reason: &'static str) {
        if self.open.swap(false, Ordering::AcqRel) {
            let _ = self.sender.send(Outbound::Close { code, reason });
        }
    }

    fn terminate(&self) {
        self.open.store(false, Ordering::Release);
        let _ = self.sender.send(Outbound::Terminate);
    }
}

async fn write_client(
    mut socket: futures_util::stream::SplitSink<WebSocket, Message>,
    mut outgoing: mpsc::UnboundedReceiver<Outbound>,
    buffered: Arc<AtomicUsize>,
    open: Arc<AtomicBool>,
) {
    while let Some(message) = outgoing.recv().await {
        match message {
            Outbound::Text { text, bytes } => {
                let result = socket.send(Message::Text(text)).await;
                buffered.fetch_sub(bytes, Ordering::AcqRel);
                if result.is_err() {
                    break;
                }
            }
            Outbound::Ping => {
                if socket.send(Message::Ping(Vec::new().into())).await.is_err() {
                    break;
                }
            }
            Outbound::Close { code, reason } => {
                let _ = socket
                    .send(Message::Close(Some(CloseFrame {
                        code,
                        reason: reason.into(),
                    })))
                    .await;
                break;
            }
            Outbound::PeerClose(frame) => {
                let _ = socket.send(Message::Close(frame)).await;
                break;
            }
            Outbound::Terminate => break,
        }
    }
    open.store(false, Ordering::Release);
}

async fn bind_client(socket: WebSocket, service: Arc<LiveService>) {
    // Subscribe before every replay/hydration read: events arriving anywhere in
    // the bootstrap boundary belong in this client's replay pending queue.
    let mut events = service.options.events.subscribe();
    let mut shutdown = service.shutdown.subscribe();
    let (socket_writer, mut socket_reader) = socket.split();
    let (sender, receiver) = mpsc::unbounded_channel();
    let buffered = Arc::new(AtomicUsize::new(0));
    let open = Arc::new(AtomicBool::new(true));
    let writer = ClientWriter {
        sender,
        buffered: Arc::clone(&buffered),
        open: Arc::clone(&open),
    };
    let writer_task = tokio::spawn(write_client(
        socket_writer,
        receiver,
        buffered,
        Arc::clone(&open),
    ));
    let mut rpc_tasks = JoinSet::new();

    let (replay_done, mut replay_finished) = oneshot::channel();
    let replay_writer = writer.clone();
    let replay_operations = Arc::clone(&service.operations);
    let replay_dock = service.options.dock_layout.clone();
    tokio::spawn(async move {
        replay_persisted_events(replay_writer, replay_operations, replay_dock).await;
        let _ = replay_done.send(());
    });

    // Dock hydration is independent of replay and may interleave with it, just
    // as the original Promise callback does. RPC replies share that property.
    if let Some(dock) = service.options.dock_layout.clone() {
        let dock_writer = writer.clone();
        tokio::spawn(async move {
            if let Ok(layout) = dock.get().await {
                dock_writer.send(LiveMessage::new("dockLayout", layout));
            }
        });
    }
    if let Some(attention) = &service.options.attention {
        for notification in attention.list() {
            writer.send(LiveMessage::new("attentionChanged", notification));
        }
    }
    if let Some(usage) = &service.options.usage {
        writer.send(LiveMessage::new("usageChanged", usage.get()));
    }
    if let Some(world) = &service.options.agentapi_world {
        writer.send(LiveMessage::new("agentapiWorldChanged", world.get()));
    }

    let mut replaying = true;
    let mut pending_messages = Vec::new();
    let mut pending_state: Vec<(String, LiveMessage)> = Vec::new();
    let mut state_deadline: Option<Instant> = None;
    let mut heartbeat = interval_at(Instant::now() + HEARTBEAT, HEARTBEAT);
    let mut alive = true;
    let mut peer_closed = false;
    let mut close_queued = false;

    loop {
        tokio::select! {
            incoming = socket_reader.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => spawn_rpc(
                        &mut rpc_tasks,
                        text.as_str().to_owned(),
                        Arc::clone(&service.operations),
                        writer.clone(),
                    ),
                    Some(Ok(Message::Binary(bytes))) => spawn_rpc(
                        &mut rpc_tasks,
                        String::from_utf8_lossy(&bytes).into_owned(),
                        Arc::clone(&service.operations),
                        writer.clone(),
                    ),
                    Some(Ok(Message::Pong(_))) => alive = true,
                    Some(Ok(Message::Ping(_))) => {
                        // Axum/tungstenite queues the protocol pong on reads.
                    }
                    Some(Ok(Message::Close(frame))) => {
                        peer_closed = true;
                        let _ = writer.sender.send(Outbound::PeerClose(frame));
                        break;
                    }
                    Some(Err(_)) => {
                        // The configured tungstenite limit has already classified
                        // oversized messages; no payload reaches an operation.
                        writer.close(close_code::SIZE, "");
                        close_queued = true;
                        break;
                    }
                    None => break,
                }
            }
            event = events.recv() => {
                match event {
                    Ok(event) => {
                        if let Some(message) = live_message(&service.options, event) {
                            if replaying {
                                pending_messages.push(message);
                            } else if message.kind == "ptyStateChanged" || message.kind == "terminalListChanged" {
                                queue_state(message, &mut pending_state, &mut state_deadline);
                            } else {
                                writer.send(message);
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        // Never silently resume after an event-loss gap. Force a
                        // reconnect so the client performs another full replay.
                        open.store(false, Ordering::Release);
                        let _ = writer.sender.send(Outbound::Close {
                            code: close_code::AGAIN,
                            reason: "Client is too slow.",
                        });
                        close_queued = true;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = &mut replay_finished, if replaying => {
                replaying = false;
                for message in pending_messages.drain(..) {
                    writer.send(message);
                }
            }
            _ = heartbeat.tick() => {
                if !alive {
                    writer.terminate();
                    break;
                }
                alive = false;
                writer.ping();
            }
            _ = async {
                if let Some(deadline) = state_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    pending::<()>().await;
                }
            }, if state_deadline.is_some() => {
                state_deadline = None;
                for (_, message) in pending_state.drain(..) {
                    writer.send(message);
                }
            }
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    writer.terminate();
                    break;
                }
            }
        }
    }

    rpc_tasks.abort_all();
    while rpc_tasks.join_next().await.is_some() {}
    if peer_closed || close_queued {
        // Let the close frame reach the wire instead of aborting the writer and
        // turning protocol-sized/lag closes into a TCP reset.
        let _ = tokio::time::timeout(Duration::from_secs(2), writer_task).await;
        return;
    }
    writer_task.abort();
}

fn spawn_rpc(
    tasks: &mut JoinSet<()>,
    text: String,
    operations: Arc<dyn WebOperations>,
    writer: ClientWriter,
) {
    tasks.spawn(async move {
        handle_rpc(text, operations, writer).await;
    });
}

async fn handle_rpc(text: String, operations: Arc<dyn WebOperations>, writer: ClientWriter) {
    let mut id = Value::Null;
    let response = match parse_rpc(&text, &mut id) {
        Some((method, args)) => match operations.call(&method, args).await {
            Ok(WebOperationOutcome::Value(result)) => {
                json!({"type":"rpc","id":id,"ok":true,"result":result})
            }
            Ok(WebOperationOutcome::Undefined) => json!({"type":"rpc","id":id,"ok":true}),
            Ok(WebOperationOutcome::Unavailable) | Err(_) => rpc_error(id),
        },
        None => rpc_error(id),
    };
    writer.send_json(response);
}

fn parse_rpc(text: &str, id: &mut Value) -> Option<(String, Vec<Value>)> {
    let message = normalize_javascript_numbers(serde_json::from_str(text).ok()?);
    let object = message.as_object()?;
    if let Some(value) = object.get("id").filter(|value| value.is_string()) {
        *id = value.clone();
    }
    if object.get("type")?.as_str()? != "rpc" || !id.is_string() {
        return None;
    }
    let method = object.get("method")?.as_str()?;
    if !is_rpc_method(method) {
        return None;
    }
    let args = object.get("args")?.as_array()?.clone();
    Some((method.to_owned(), args))
}

fn rpc_error(id: Value) -> Value {
    json!({"type":"rpc","id":id,"ok":false,"error":"Coterm request failed."})
}

fn queue_state(
    message: LiveMessage,
    pending: &mut Vec<(String, LiveMessage)>,
    deadline: &mut Option<Instant>,
) {
    let key = if message.kind == "ptyStateChanged" {
        format!(
            "pty:{}",
            message
                .payload
                .get("terminalId")
                .and_then(Value::as_str)
                .unwrap_or_default()
        )
    } else {
        format!(
            "list:{}",
            message
                .payload
                .get("projectId")
                .and_then(Value::as_str)
                .unwrap_or_default()
        )
    };
    if let Some((_, current)) = pending.iter_mut().find(|(current, _)| current == &key) {
        *current = message;
    } else {
        pending.push((key, message));
    }
    if deadline.is_none() {
        *deadline = Some(Instant::now() + STATE_COALESCE);
    }
}

fn live_message(options: &LiveSocketOptions, event: AppEvent) -> Option<LiveMessage> {
    let kind = match event.channel {
        EventChannel::Stream => "event",
        EventChannel::TerminalData => "terminalData",
        EventChannel::TerminalExit => "terminalExit",
        EventChannel::TerminalListChanged => "terminalListChanged",
        EventChannel::TerminalCommand => "terminalCommand",
        // Web viewers mirror each local PTY grid 1:1 (a phone that fitted the
        // PTY must see the size main applied). Same fields terminalListChanged
        // consumers already read; delivered immediately, in order with the
        // terminal data that the new grid applies to.
        EventChannel::TerminalGeometryChanged => "terminalGeometry",
        EventChannel::PtyStateChanged => "ptyStateChanged",
        EventChannel::BrowserArtifactSaved => "browserArtifactSaved",
        EventChannel::ProfilesChanged => "profilesChanged",
        EventChannel::AttentionChanged if options.attention.is_some() => "attentionChanged",
        EventChannel::DockLayoutChanged if options.dock_layout.is_some() => "dockLayout",
        EventChannel::UsageChanged if options.usage.is_some() => "usageChanged",
        EventChannel::AgentApiWorldChanged if options.agentapi_world.is_some() => {
            "agentapiWorldChanged"
        }
        EventChannel::RemoteMachineStatus => "remoteMachineStatus",
        EventChannel::RemoteTerminalOutput => "remoteTerminalOutput",
        EventChannel::RemoteTerminalState => "remoteTerminalState",
        EventChannel::RemoteTerminalOpened => "remoteTerminalOpened",
        EventChannel::ColdStartTiming
        | EventChannel::AttentionChanged
        | EventChannel::DockLayoutChanged
        | EventChannel::UsageChanged
        | EventChannel::AgentApiWorldChanged => return None,
    };
    Some(LiveMessage::new(kind, event.payload))
}

async fn replay_persisted_events(
    writer: ClientWriter,
    operations: Arc<dyn WebOperations>,
    dock_layout: Option<Arc<dyn DockLayoutAccessor>>,
) {
    // Replay is best-effort by contract: any failed operation stops this replay
    // attempt, but the connection stays live and pending events are still flushed.
    let result: Result<(), ()> = async {
        let bootstrap = operation_value(&operations, "bootstrap", Vec::new()).await?;
        let Some(bootstrap) = bootstrap else {
            return Ok(());
        };
        let Some(conversations) = bootstrap
            .as_object()
            .and_then(|bootstrap| bootstrap.get("conversations"))
            .and_then(Value::as_array)
        else {
            return Ok(());
        };
        let docked_projects = docked_project_ids(dock_layout.as_ref()).await;
        let carries_no_pid = conversations.iter().any(|conversation| {
            conversation.get("id").and_then(Value::as_str).is_some()
                && conversation
                    .get("projectId")
                    .and_then(Value::as_str)
                    .is_none()
        });
        let replay = conversations
            .iter()
            .filter(|conversation| {
                docked_projects.as_ref().is_none_or(|projects| {
                    carries_no_pid
                        || conversation
                            .get("projectId")
                            .and_then(Value::as_str)
                            .is_some_and(|project| projects.contains(project))
                })
            })
            .collect::<Vec<_>>();

        for conversation in replay {
            let Some(id) = conversation.get("id").and_then(Value::as_str) else {
                continue;
            };
            let events = operation_value(
                &operations,
                "listEvents",
                vec![Value::String(id.to_owned())],
            )
            .await?;
            let Some(events) = events.and_then(|events| events.as_array().cloned()) else {
                continue;
            };
            for event in events {
                writer.send(LiveMessage::new("event", event));
            }
        }

        let Some(dock_layout) = dock_layout else {
            return Ok(());
        };
        let tiles = dock_layout
            .get()
            .await?
            .get("tiles")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        if tiles.is_empty() {
            return Ok(());
        }
        let docked_terminals = tiles
            .iter()
            .filter_map(|tile| tile.get("terminalId").and_then(Value::as_str))
            .collect::<HashSet<_>>();
        let mut project_ids = Vec::new();
        for tile in &tiles {
            let Some(project_id) = tile.get("projectId") else {
                continue;
            };
            if !project_ids.contains(project_id) {
                project_ids.push(project_id.clone());
            }
        }
        for project_id in project_ids {
            let workspace =
                operation_value(&operations, "getTerminalWorkspace", vec![project_id]).await?;
            let Some(workspace) = workspace else { continue };
            let Some(scrollback) = workspace.get("scrollback").and_then(Value::as_object) else {
                continue;
            };
            for (terminal_id, data) in scrollback {
                if !docked_terminals.contains(terminal_id.as_str()) || !data.is_string() {
                    continue;
                }
                let revision = workspace
                    .get("scrollbackRevision")
                    .and_then(Value::as_object)
                    .and_then(|revisions| revisions.get(terminal_id))
                    .filter(|revision| revision.is_number())
                    .cloned()
                    .unwrap_or_else(|| json!(0));
                writer.send(LiveMessage::new(
                    "terminalData",
                    json!({
                        "terminalId":terminal_id,
                        "data":data,
                        "replace":true,
                        "revision":revision,
                    }),
                ));
            }
        }
        Ok(())
    }
    .await;
    let _ = result;
}

/// `None` means replay all projects. A present but empty set still means a
/// nonempty dock whose tiles carried no usable string project ID.
async fn docked_project_ids(
    dock_layout: Option<&Arc<dyn DockLayoutAccessor>>,
) -> Option<HashSet<String>> {
    let dock_layout = dock_layout?;
    let layout = dock_layout.get().await.ok()?;
    let tiles = layout.get("tiles")?.as_array()?;
    if tiles.is_empty() {
        return None;
    }
    Some(
        tiles
            .iter()
            .filter_map(|tile| {
                tile.get("projectId")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            })
            .collect(),
    )
}

async fn operation_value(
    operations: &Arc<dyn WebOperations>,
    method: &str,
    args: Vec<Value>,
) -> Result<Option<Value>, ()> {
    match operations.call(method, args).await {
        Ok(WebOperationOutcome::Value(value)) => Ok(Some(value)),
        Ok(WebOperationOutcome::Undefined | WebOperationOutcome::Unavailable) => Ok(None),
        Err(_) => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_BUFFERED_BYTES, live_message};
    use coterm_core::{AppEvent, AppEventBus, EventChannel};
    use serde_json::json;

    #[test]
    fn live_socket_forwards_terminal_geometry() {
        let options = super::LiveSocketOptions::new(AppEventBus::default());
        let message = live_message(
            &options,
            AppEvent {
                channel: EventChannel::TerminalGeometryChanged,
                payload: json!({"terminalId":"t1","projectId":"p1","cols":44,"rows":30}),
            },
        )
        .expect("web viewers must learn the grid of the PTY they mirror");
        assert_eq!(message.kind, "terminalGeometry");
    }

    #[test]
    fn live_socket_ignores_unwired_optional_accessors() {
        let options = super::LiveSocketOptions::new(AppEventBus::default());
        for channel in [
            EventChannel::DockLayoutChanged,
            EventChannel::AttentionChanged,
            EventChannel::UsageChanged,
            EventChannel::AgentApiWorldChanged,
            EventChannel::ColdStartTiming,
        ] {
            assert!(
                live_message(
                    &options,
                    AppEvent {
                        channel,
                        payload: json!({}),
                    },
                )
                .is_none()
            );
        }
    }

    #[test]
    fn authenticated_live_transport_mirrors_remote_machine_and_pane_events() {
        let options = super::LiveSocketOptions::new(AppEventBus::default());
        for (channel, kind) in [
            (EventChannel::RemoteMachineStatus, "remoteMachineStatus"),
            (EventChannel::RemoteTerminalOutput, "remoteTerminalOutput"),
            (EventChannel::RemoteTerminalState, "remoteTerminalState"),
            (EventChannel::RemoteTerminalOpened, "remoteTerminalOpened"),
        ] {
            let message = live_message(
                &options,
                AppEvent {
                    channel,
                    payload: json!({"machineId":"my-server"}),
                },
            )
            .expect("remote event must reach the authenticated socket");
            assert_eq!(message.kind, kind);
        }
    }

    #[test]
    fn backpressure_boundary_is_strictly_greater_than_sixteen_million() {
        use super::{ClientWriter, Outbound};
        use std::sync::{
            Arc,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        };
        use tokio::sync::mpsc;

        let (sender, mut receiver) = mpsc::unbounded_channel();
        let buffered = Arc::new(AtomicUsize::new(MAX_BUFFERED_BYTES));
        let writer = ClientWriter {
            sender,
            buffered: Arc::clone(&buffered),
            open: Arc::new(AtomicBool::new(true)),
        };
        writer.send_json(json!("allowed-at-boundary"));
        assert!(matches!(receiver.try_recv(), Ok(Outbound::Text { .. })));

        buffered.store(MAX_BUFFERED_BYTES + 1, Ordering::Release);
        writer.send_json(json!("rejected-above-boundary"));
        match receiver.try_recv() {
            Ok(Outbound::Close { code, reason }) => {
                assert_eq!(code, 1013);
                assert_eq!(reason, "Client is too slow.");
            }
            _ => panic!("expected backpressure close"),
        }
        assert!(receiver.try_recv().is_err());
    }
}
