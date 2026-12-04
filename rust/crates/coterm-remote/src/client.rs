use std::{
    collections::HashMap,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};

use coterm_contracts::dto::{PtyState, ShellProfile};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use tokio::{
    sync::{broadcast, mpsc, watch},
    task::JoinHandle,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{
        self, Message,
        client::IntoClientRequest,
        http::{HeaderValue, header::AUTHORIZATION},
        protocol::CloseFrame,
    },
};

use crate::{
    error::{PAIRING_REVOKED_MESSAGE, RemoteError},
    machines::{DEFAULT_REMOTE_PORT, MachineStore, RemoteMachine, RemoteMachineStatus},
    secret_store::SecretStore,
    tunnel::{
        TunnelOptions, free_loopback_port, read_stderr_tail, reconnect_delay, spawn_ssh,
        validate_ssh_alias,
    },
};

const HEALTH_TIMEOUT: Duration = Duration::from_secs(12);
const OUTPUT_BATCH_WINDOW: Duration = Duration::from_millis(6);
const MAX_BATCH_BYTES: usize = 64 * 1024;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AddMachineInput {
    pub name: String,
    pub ssh_alias: String,
    pub remote_port: Option<u16>,
    pub code: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalInfo {
    pub id: String,
    pub machine_id: String,
    pub title: String,
    pub alive: bool,
    pub cols: u16,
    pub rows: u16,
    pub cwd: String,
    pub profile: ShellProfile,
    pub agent_profile: Option<String>,
    pub pty_state: PtyState,
    pub screen_rule_id: Option<String>,
    pub desktop: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct DaemonTerminalInfo {
    id: String,
    title: String,
    alive: bool,
    cols: u16,
    rows: u16,
    cwd: String,
    profile: ShellProfile,
    agent_profile: Option<String>,
    pty_state: PtyState,
    screen_rule_id: Option<String>,
    desktop: bool,
}

impl DaemonTerminalInfo {
    fn for_machine(self, machine_id: &str) -> RemoteTerminalInfo {
        RemoteTerminalInfo {
            id: self.id,
            machine_id: machine_id.to_owned(),
            title: self.title,
            alive: self.alive,
            cols: self.cols,
            rows: self.rows,
            cwd: self.cwd,
            profile: self.profile,
            agent_profile: self.agent_profile,
            pty_state: self.pty_state,
            screen_rule_id: self.screen_rule_id,
            desktop: self.desktop,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum RemoteTerminalState {
    Attached,
    Detached,
    Exited,
    Lost,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalOutputEvent {
    pub machine_id: String,
    pub terminal_id: String,
    pub data: String,
    pub reset: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TerminalStateEvent {
    pub machine_id: String,
    pub terminal_id: String,
    pub state: RemoteTerminalState,
    pub exit_code: Option<i64>,
    pub message: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemotePtyStateEvent {
    pub machine_id: String,
    pub terminal_id: String,
    pub state: PtyState,
    pub agent_profile: Option<String>,
    pub screen_rule_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteMailEvent {
    pub machine_id: String,
    pub terminal_id: String,
    pub to: String,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum RemoteEvent {
    MachineStatus {
        machine: RemoteMachine,
    },
    /// Every open is announced so the phone and all desktop windows can mirror
    /// the same underlying daemon-owned pane instead of creating another shell.
    TerminalOpened {
        terminal: RemoteTerminalInfo,
    },
    TerminalOutput {
        event: TerminalOutputEvent,
    },
    TerminalState {
        event: TerminalStateEvent,
    },
    TerminalPtyState {
        event: RemotePtyStateEvent,
    },
    RemoteMail {
        event: RemoteMailEvent,
    },
}

/// Tauri-independent owner used by the desktop composition root and end-to-end
/// tests. Tokens stay in SecretStore/RemoteClient and never enter hub events.
#[derive(Clone)]
pub struct RemoteHub {
    inner: Arc<HubInner>,
}

struct HubInner {
    store: MachineStore,
    secrets: SecretStore,
    tunnel_options: TunnelOptions,
    http: reqwest::Client,
    machines: Mutex<HashMap<String, RemoteMachine>>,
    tunnels: Mutex<HashMap<String, Arc<TunnelControl>>>,
    attachments: Mutex<HashMap<TerminalKey, Arc<AttachmentControl>>>,
    events: broadcast::Sender<RemoteEvent>,
    output_tx: mpsc::UnboundedSender<TerminalOutputEvent>,
    shutdown: watch::Sender<bool>,
    started: AtomicBool,
}

struct TunnelControl {
    stop: watch::Sender<bool>,
    ready: watch::Receiver<Option<u16>>,
    child_id: AtomicU32,
    task: Mutex<Option<JoinHandle<()>>>,
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct TerminalKey {
    machine_id: String,
    terminal_id: String,
}

struct AttachmentControl {
    stop: watch::Sender<bool>,
    writer: Arc<Mutex<Option<mpsc::Sender<ClientFrame>>>>,
    task: Mutex<Option<JoinHandle<()>>>,
}

impl RemoteHub {
    pub fn new(user_data_dir: impl AsRef<Path>) -> Result<Self, RemoteError> {
        Self::with_options(user_data_dir, TunnelOptions::default())
    }

    pub fn with_ssh_executable(
        user_data_dir: impl AsRef<Path>,
        ssh_executable: impl Into<std::path::PathBuf>,
    ) -> Result<Self, RemoteError> {
        Self::with_options(
            user_data_dir,
            TunnelOptions {
                ssh_executable: ssh_executable.into(),
            },
        )
    }

    pub fn with_options(
        user_data_dir: impl AsRef<Path>,
        tunnel_options: TunnelOptions,
    ) -> Result<Self, RemoteError> {
        let user_data_dir = user_data_dir.as_ref();
        let store = MachineStore::new(user_data_dir);
        let machines = store
            .load()?
            .into_iter()
            .map(|machine| (machine.id.clone(), machine))
            .collect();
        let (events, _) = broadcast::channel(2048);
        let (output_tx, output_rx) = mpsc::unbounded_channel();
        let (shutdown, shutdown_rx) = watch::channel(false);
        tokio::spawn(output_batcher(output_rx, events.clone(), shutdown_rx));
        Ok(Self {
            inner: Arc::new(HubInner {
                store,
                secrets: SecretStore::new(user_data_dir),
                tunnel_options,
                http: reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .build()
                    .map_err(|error| RemoteError::Unavailable(error.to_string()))?,
                machines: Mutex::new(machines),
                tunnels: Mutex::new(HashMap::new()),
                attachments: Mutex::new(HashMap::new()),
                events,
                output_tx,
                shutdown,
                started: AtomicBool::new(false),
            }),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<RemoteEvent> {
        self.inner.events.subscribe()
    }

    /// Lazily launches each saved machine's monitor. Calling this repeatedly is
    /// safe and does not duplicate ssh children.
    pub async fn start_saved(&self) -> Result<(), RemoteError> {
        if self.inner.started.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        for machine_id in self.machine_ids() {
            self.ensure_tunnel(&machine_id)?;
        }
        Ok(())
    }

    /// Test/e2e seam: waits until a machine's ssh tunnel passes GET /health and
    /// returns its loopback port without exposing any token.
    pub async fn connect_machine(&self, machine_id: &str) -> Result<u16, RemoteError> {
        self.wait_until_ready(machine_id).await
    }

    /// Test/e2e seam: exposes the current ssh child id without changing its
    /// lifecycle, allowing a real transport-loss test to kill exactly that child.
    #[doc(hidden)]
    pub fn tunnel_child_id_for_test(&self, machine_id: &str) -> Option<u32> {
        lock(&self.inner.tunnels)
            .get(machine_id)
            .map(|control| control.child_id.load(Ordering::Acquire))
            .filter(|process_id| *process_id != 0)
    }

    pub async fn list_machines(&self) -> Vec<RemoteMachine> {
        let mut machines = lock(&self.inner.machines)
            .values()
            .cloned()
            .collect::<Vec<_>>();
        machines.sort_by(|left, right| left.name.cmp(&right.name).then(left.id.cmp(&right.id)));
        machines
    }

    pub async fn add_machine(&self, input: AddMachineInput) -> Result<RemoteMachine, RemoteError> {
        let name = input.name.trim();
        if name.is_empty() || name.chars().any(char::is_control) {
            return Err(RemoteError::InvalidInput(
                "The machine name must be non-empty printable text.".to_owned(),
            ));
        }
        if input.code.trim().is_empty() {
            return Err(RemoteError::InvalidInput(
                "The pairing code must not be empty.".to_owned(),
            ));
        }
        validate_ssh_alias(&input.ssh_alias)?;
        let remote_port = input.remote_port.unwrap_or(DEFAULT_REMOTE_PORT);
        validate_remote_port(remote_port)?;
        let index = lock(&self.inner.machines).len();
        let machine = RemoteMachine::new(
            uuid::Uuid::new_v4().to_string(),
            name.to_owned(),
            input.ssh_alias,
            remote_port,
            index,
        );
        let machine_id = machine.id.clone();
        lock(&self.inner.machines).insert(machine_id.clone(), machine.clone());
        self.emit_machine(&machine_id, RemoteMachineStatus::Connecting, None);

        let result = self.pair_new_machine(&machine, &input.code).await;
        match result {
            Ok(token) => {
                if let Err(error) = self.inner.secrets.set(&machine_id, &token) {
                    self.rollback_added_machine(&machine_id).await;
                    return Err(error);
                }
                // Drop the one-time response promptly; only SecretStore owns a
                // long-lived copy and it is never included in log/JSON values.
                drop(token);
                if let Err(error) = self.save_machines() {
                    self.rollback_added_machine(&machine_id).await;
                    return Err(error);
                }
                self.emit_machine(&machine_id, RemoteMachineStatus::Connected, None);
                self.machine(&machine_id)
            }
            Err(error) => {
                self.rollback_added_machine(&machine_id).await;
                Err(error)
            }
        }
    }

    async fn pair_new_machine(
        &self,
        machine: &RemoteMachine,
        code: &str,
    ) -> Result<String, RemoteError> {
        self.ensure_tunnel(&machine.id)?;
        let local_port = self.wait_until_ready(&machine.id).await?;
        RemoteClient::anonymous(self.inner.http.clone(), local_port)
            .pair(code, &device_name())
            .await
    }

    async fn rollback_added_machine(&self, machine_id: &str) {
        self.stop_tunnel(machine_id).await;
        lock(&self.inner.machines).remove(machine_id);
        let _ = self.inner.secrets.delete(machine_id);
    }

    pub async fn remove_machine(&self, machine_id: &str) -> Result<(), RemoteError> {
        self.machine(machine_id)?;
        // Revocation is deliberately best effort: a dead tunnel or revoked key
        // must never make a machine impossible to forget locally.
        if let (Some(port), Ok(Some(token))) = (
            self.current_port(machine_id),
            self.inner.secrets.get(machine_id),
        ) {
            let _ = RemoteClient::authenticated(self.inner.http.clone(), port, token)
                .revoke_self()
                .await;
        }
        self.stop_machine_attachments(machine_id).await;
        self.stop_tunnel(machine_id).await;
        lock(&self.inner.machines).remove(machine_id);
        self.inner.secrets.delete(machine_id)?;
        self.save_machines()
    }

    pub async fn list_terminals(
        &self,
        machine_id: &str,
    ) -> Result<Vec<RemoteTerminalInfo>, RemoteError> {
        let client = self.authenticated_client(machine_id).await?;
        Ok(client
            .list_terminals()
            .await
            .map_err(|error| self.machine_error(machine_id, error))?
            .into_iter()
            .map(|terminal| terminal.for_machine(machine_id))
            .collect())
    }

    pub async fn open_terminal(
        &self,
        machine_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<RemoteTerminalInfo, RemoteError> {
        validate_size(cols, rows)?;
        let client = self.authenticated_client(machine_id).await?;
        let terminal = client
            .open_terminal(cols, rows)
            .await
            .map_err(|error| self.machine_error(machine_id, error))?
            .for_machine(machine_id);
        let _ = self.inner.events.send(RemoteEvent::TerminalOpened {
            terminal: terminal.clone(),
        });
        Ok(terminal)
    }

    pub async fn attach_terminal(
        &self,
        machine_id: &str,
        terminal_id: &str,
    ) -> Result<(), RemoteError> {
        self.machine(machine_id)?;
        self.wait_until_ready(machine_id).await?;
        let key = TerminalKey {
            machine_id: machine_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        let already_attached = lock(&self.inner.attachments)
            .get(&key)
            .is_some_and(|control| {
                lock(&control.task)
                    .as_ref()
                    .is_some_and(|task| !task.is_finished())
            });
        if already_attached {
            return Ok(());
        }
        self.detach_key(&key).await;
        let (stop, stop_rx) = watch::channel(false);
        let control = Arc::new(AttachmentControl {
            stop,
            writer: Arc::new(Mutex::new(None)),
            task: Mutex::new(None),
        });
        lock(&self.inner.attachments).insert(key.clone(), Arc::clone(&control));
        let inner = Arc::clone(&self.inner);
        let task_control = Arc::clone(&control);
        let task_key = key.clone();
        *lock(&control.task) = Some(tokio::spawn(async move {
            run_attachment(inner, task_key, task_control, stop_rx).await;
        }));
        Ok(())
    }

    /// Disconnects only this home attachment. In particular, this never calls
    /// the daemon's close endpoint, so desktop PTYs remain desktop-owned.
    pub async fn detach_terminal(
        &self,
        machine_id: &str,
        terminal_id: &str,
    ) -> Result<(), RemoteError> {
        let key = TerminalKey {
            machine_id: machine_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        self.detach_key(&key).await;
        emit_terminal_state(&self.inner, &key, RemoteTerminalState::Detached, None, None);
        Ok(())
    }

    pub async fn write(
        &self,
        machine_id: &str,
        terminal_id: &str,
        data: String,
    ) -> Result<(), RemoteError> {
        self.send_frame(machine_id, terminal_id, ClientFrame::Input { data })
            .await
    }

    /// Synchronous capability for agent-mail delivery. The attachment is already
    /// owned by the desktop remote runtime, so no runtime is created on the caller.
    pub fn try_write(
        &self,
        machine_id: &str,
        terminal_id: &str,
        data: String,
    ) -> Result<(), RemoteError> {
        let key = TerminalKey {
            machine_id: machine_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        let writer = lock(&self.inner.attachments)
            .get(&key)
            .cloned()
            .and_then(|control| lock(&control.writer).clone())
            .ok_or_else(|| {
                RemoteError::Unavailable(
                    "The remote terminal is detached; input is not buffered.".to_owned(),
                )
            })?;
        writer.try_send(ClientFrame::Input { data }).map_err(|_| {
            RemoteError::Unavailable("The remote terminal input queue is full.".to_owned())
        })
    }

    pub fn try_agent_mail(
        &self,
        machine_id: &str,
        terminal_id: &str,
        data: String,
    ) -> Result<(), RemoteError> {
        let key = TerminalKey {
            machine_id: machine_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        let writer = lock(&self.inner.attachments)
            .get(&key)
            .cloned()
            .and_then(|control| lock(&control.writer).clone())
            .ok_or_else(|| {
                RemoteError::Unavailable(
                    "The remote terminal is detached; agent mail is not buffered.".to_owned(),
                )
            })?;
        writer
            .try_send(ClientFrame::AgentMail { data })
            .map_err(|_| {
                RemoteError::Unavailable("The remote terminal agent-mail queue is full.".to_owned())
            })
    }

    pub async fn resize(
        &self,
        machine_id: &str,
        terminal_id: &str,
        cols: u16,
        rows: u16,
    ) -> Result<(), RemoteError> {
        validate_size(cols, rows)?;
        self.send_frame(machine_id, terminal_id, ClientFrame::Resize { cols, rows })
            .await
    }

    pub async fn close_terminal(
        &self,
        machine_id: &str,
        terminal_id: &str,
    ) -> Result<(), RemoteError> {
        let client = self.authenticated_client(machine_id).await?;
        client
            .close_terminal(terminal_id)
            .await
            .map_err(|error| self.machine_error(machine_id, error))?;
        let key = TerminalKey {
            machine_id: machine_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        self.detach_key(&key).await;
        Ok(())
    }

    pub async fn shutdown(&self) {
        let _ = self.inner.shutdown.send(true);
        for key in self.attachment_keys() {
            self.detach_key(&key).await;
        }
        for machine_id in self.machine_ids() {
            self.stop_tunnel(&machine_id).await;
        }
    }

    async fn authenticated_client(&self, machine_id: &str) -> Result<RemoteClient, RemoteError> {
        let port = self.wait_until_ready(machine_id).await?;
        let token = self
            .inner
            .secrets
            .get(machine_id)?
            .ok_or(RemoteError::PairingRevoked)?;
        Ok(RemoteClient::authenticated(
            self.inner.http.clone(),
            port,
            token,
        ))
    }

    fn machine_error(&self, machine_id: &str, error: RemoteError) -> RemoteError {
        if error.is_pairing_revoked() {
            self.emit_machine(
                machine_id,
                RemoteMachineStatus::Offline,
                Some(PAIRING_REVOKED_MESSAGE.to_owned()),
            );
        }
        error
    }

    async fn send_frame(
        &self,
        machine_id: &str,
        terminal_id: &str,
        frame: ClientFrame,
    ) -> Result<(), RemoteError> {
        let key = TerminalKey {
            machine_id: machine_id.to_owned(),
            terminal_id: terminal_id.to_owned(),
        };
        let writer = lock(&self.inner.attachments)
            .get(&key)
            .cloned()
            .and_then(|control| lock(&control.writer).clone())
            .ok_or_else(|| {
                RemoteError::Unavailable(
                    "The remote terminal is detached; input is not buffered.".to_owned(),
                )
            })?;
        writer.send(frame).await.map_err(|_| {
            RemoteError::Unavailable(
                "The remote terminal is detached; input is not buffered.".to_owned(),
            )
        })
    }

    fn machine_ids(&self) -> Vec<String> {
        lock(&self.inner.machines).keys().cloned().collect()
    }

    fn attachment_keys(&self) -> Vec<TerminalKey> {
        lock(&self.inner.attachments).keys().cloned().collect()
    }

    fn machine(&self, machine_id: &str) -> Result<RemoteMachine, RemoteError> {
        lock(&self.inner.machines)
            .get(machine_id)
            .cloned()
            .ok_or_else(|| RemoteError::InvalidInput("Unknown remote machine.".to_owned()))
    }

    fn save_machines(&self) -> Result<(), RemoteError> {
        self.inner.store.save(
            &lock(&self.inner.machines)
                .values()
                .cloned()
                .collect::<Vec<_>>(),
        )
    }

    fn emit_machine(
        &self,
        machine_id: &str,
        status: RemoteMachineStatus,
        last_error: Option<String>,
    ) {
        emit_machine(&self.inner, machine_id, status, last_error);
    }

    fn ensure_tunnel(&self, machine_id: &str) -> Result<(), RemoteError> {
        let machine = self.machine(machine_id)?;
        {
            let mut tunnels = lock(&self.inner.tunnels);
            if let Some(existing) = tunnels.get(machine_id) {
                let running = lock(&existing.task)
                    .as_ref()
                    .is_some_and(|task| !task.is_finished());
                if running {
                    return Ok(());
                }
                tunnels.remove(machine_id);
            }
            let port = free_loopback_port()?;
            let (stop, stop_rx) = watch::channel(false);
            let (ready_tx, ready_rx) = watch::channel(None);
            let control = Arc::new(TunnelControl {
                stop,
                ready: ready_rx,
                child_id: AtomicU32::new(0),
                task: Mutex::new(None),
            });
            let inner = Arc::clone(&self.inner);
            let task_control = Arc::clone(&control);
            let task = tokio::spawn(run_tunnel(
                inner,
                machine,
                port,
                ready_tx,
                stop_rx,
                task_control,
            ));
            *lock(&control.task) = Some(task);
            tunnels.insert(machine_id.to_owned(), control);
        }
        self.emit_machine(machine_id, RemoteMachineStatus::Connecting, None);
        Ok(())
    }

    fn current_port(&self, machine_id: &str) -> Option<u16> {
        lock(&self.inner.tunnels)
            .get(machine_id)
            .and_then(|control| *control.ready.borrow())
    }

    async fn wait_until_ready(&self, machine_id: &str) -> Result<u16, RemoteError> {
        self.machine(machine_id)?;
        self.ensure_tunnel(machine_id)?;
        let mut ready = lock(&self.inner.tunnels)
            .get(machine_id)
            .map(|control| control.ready.clone())
            .ok_or_else(|| RemoteError::Unavailable("The tunnel did not start.".to_owned()))?;
        let wait = async {
            loop {
                if let Some(port) = *ready.borrow_and_update() {
                    return Ok(port);
                }
                if ready.changed().await.is_err() {
                    return Err(RemoteError::Unavailable(
                        "The SSH tunnel stopped before becoming ready.".to_owned(),
                    ));
                }
            }
        };
        match tokio::time::timeout(HEALTH_TIMEOUT, wait).await {
            Ok(result) => result,
            Err(_) => Err(RemoteError::Unavailable(
                "Timed out waiting for the SSH tunnel health check.".to_owned(),
            )),
        }
    }

    async fn stop_tunnel(&self, machine_id: &str) {
        let control = lock(&self.inner.tunnels).remove(machine_id);
        if let Some(control) = control {
            let _ = control.stop.send(true);
            let task = { lock(&control.task).take() };
            if let Some(task) = task {
                let _ = task.await;
            }
        }
    }

    async fn detach_key(&self, key: &TerminalKey) {
        let control = lock(&self.inner.attachments).remove(key);
        if let Some(control) = control {
            let _ = control.stop.send(true);
            lock(&control.writer).take();
            let task = { lock(&control.task).take() };
            if let Some(task) = task {
                let _ = task.await;
            }
        }
    }

    async fn stop_machine_attachments(&self, machine_id: &str) {
        for key in self
            .attachment_keys()
            .into_iter()
            .filter(|key| key.machine_id == machine_id)
        {
            self.detach_key(&key).await;
        }
    }
}

async fn output_batcher(
    mut input: mpsc::UnboundedReceiver<TerminalOutputEvent>,
    events: broadcast::Sender<RemoteEvent>,
    mut shutdown: watch::Receiver<bool>,
) {
    loop {
        let first = tokio::select! {
            event = input.recv() => match event {
                Some(event) => event,
                None => break,
            },
            _ = shutdown.changed() => break,
        };
        let mut batch = first;
        let deadline = tokio::time::Instant::now() + OUTPUT_BATCH_WINDOW;
        while batch.data.len() < MAX_BATCH_BYTES {
            match tokio::time::timeout_at(deadline, input.recv()).await {
                Ok(Some(next))
                    if next.machine_id == batch.machine_id
                        && next.terminal_id == batch.terminal_id
                        && !next.reset =>
                {
                    let remaining = MAX_BATCH_BYTES - batch.data.len();
                    if next.data.len() <= remaining {
                        batch.data.push_str(&next.data);
                    } else {
                        // UTF-8 safe truncation is unnecessary here: flush the
                        // full frame instead of splitting a codepoint.
                        let _ = events.send(RemoteEvent::TerminalOutput { event: batch });
                        batch = next;
                        break;
                    }
                }
                Ok(Some(next)) => {
                    let _ = events.send(RemoteEvent::TerminalOutput { event: batch });
                    batch = next;
                    break;
                }
                Ok(None) | Err(_) => break,
            }
        }
        let _ = events.send(RemoteEvent::TerminalOutput { event: batch });
    }
}

async fn run_tunnel(
    inner: Arc<HubInner>,
    machine: RemoteMachine,
    local_port: u16,
    ready: watch::Sender<Option<u16>>,
    mut stop: watch::Receiver<bool>,
    control: Arc<TunnelControl>,
) {
    let machine_id = machine.id.clone();
    let mut shutdown = inner.shutdown.subscribe();
    let mut failures = 0_u32;
    let mut was_ready = false;
    loop {
        if *stop.borrow() || *inner.shutdown.borrow() {
            break;
        }
        let mut child = match spawn_ssh(
            &inner.tunnel_options,
            &machine.ssh_alias,
            local_port,
            machine.remote_port,
        ) {
            Ok(child) => child,
            Err(error) => {
                emit_machine(
                    &inner,
                    &machine_id,
                    RemoteMachineStatus::Offline,
                    Some(coterm_security::redact_egress(&error.to_string())),
                );
                failures = failures.saturating_add(1);
                if !wait_retry(&inner, &mut stop, failures).await {
                    break;
                }
                continue;
            }
        };
        control
            .child_id
            .store(child.id().unwrap_or_default(), Ordering::Release);
        let mut stderr = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(read_stderr_tail(stderr)));
        let started = tokio::time::Instant::now();
        let mut child_exit = None;
        let mut health_failed = false;
        loop {
            let poll = if was_ready {
                Duration::from_secs(1)
            } else {
                Duration::from_millis(150)
            };
            tokio::select! {
                _ = stop.changed() => {
                    let _ = child.kill().await;
                    control.child_id.store(0, Ordering::Release);
                    if let Some(stderr) = stderr.take() { let _ = stderr.await; }
                    return;
                }
                _ = shutdown.changed() => {
                    let _ = child.kill().await;
                    control.child_id.store(0, Ordering::Release);
                    if let Some(stderr) = stderr.take() { let _ = stderr.await; }
                    return;
                }
                status = child.wait() => {
                    child_exit = Some(match status {
                        Ok(status) => format!("ssh exited ({status})."),
                        Err(_) => "Could not monitor the ssh process.".to_owned(),
                    });
                    break;
                }
                _ = tokio::time::sleep(poll) => {
                    match RemoteClient::anonymous(inner.http.clone(), local_port).health().await {
                        Ok(()) => {
                            if !was_ready {
                                let _ = ready.send(Some(local_port));
                                emit_machine(&inner, &machine_id, RemoteMachineStatus::Connected, None);
                            }
                            was_ready = true;
                            failures = 0;
                        }
                        Err(error) if was_ready => {
                            health_failed = true;
                            emit_machine(
                                &inner,
                                &machine_id,
                                RemoteMachineStatus::Connecting,
                                Some(coterm_security::redact_egress(&error.to_string())),
                            );
                            break;
                        }
                        Err(error) if started.elapsed() >= HEALTH_TIMEOUT => {
                            health_failed = true;
                            emit_machine(
                                &inner,
                                &machine_id,
                                RemoteMachineStatus::Connecting,
                                Some(coterm_security::redact_egress(&error.to_string())),
                            );
                            break;
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        control.child_id.store(0, Ordering::Release);
        let _ = ready.send(None);
        was_ready = false;
        if health_failed {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        let stderr = match stderr {
            Some(task) => task.await.ok().flatten(),
            None => None,
        };
        let detail = stderr
            .or(child_exit)
            .or_else(|| health_failed.then(|| "The daemon health check failed.".to_owned()));
        emit_machine(
            &inner,
            &machine_id,
            RemoteMachineStatus::Connecting,
            detail.map(|message| coterm_security::redact_egress(&message)),
        );
        failures = failures.saturating_add(1);
        if !wait_retry(&inner, &mut stop, failures).await {
            break;
        }
    }
}

async fn wait_retry(inner: &HubInner, stop: &mut watch::Receiver<bool>, failures: u32) -> bool {
    let delay = reconnect_delay(failures);
    let mut shutdown = inner.shutdown.subscribe();
    tokio::select! {
        _ = tokio::time::sleep(delay) => !*inner.shutdown.borrow() && !*stop.borrow(),
        _ = stop.changed() => false,
        _ = shutdown.changed() => false,
    }
}

fn emit_machine(
    inner: &HubInner,
    machine_id: &str,
    status: RemoteMachineStatus,
    last_error: Option<String>,
) {
    let machine = {
        let mut machines = lock(&inner.machines);
        let Some(machine) = machines.get_mut(machine_id) else {
            return;
        };
        if machine.last_error.as_deref() == Some(PAIRING_REVOKED_MESSAGE)
            && status != RemoteMachineStatus::Offline
        {
            // Health proves ssh/daemon reachability, not authorization. Keep a
            // revoked machine offline until the user removes/re-adds it.
            return;
        }
        if machine.status == status && machine.last_error == last_error {
            return;
        }
        machine.status = status;
        machine.last_error = last_error;
        machine.clone()
    };
    let _ = inner.events.send(RemoteEvent::MachineStatus { machine });
}

struct RemoteClient {
    http: reqwest::Client,
    port: u16,
    token: Option<String>,
}

impl RemoteClient {
    fn anonymous(http: reqwest::Client, port: u16) -> Self {
        Self {
            http,
            port,
            token: None,
        }
    }

    fn authenticated(http: reqwest::Client, port: u16, token: String) -> Self {
        Self {
            http,
            port,
            token: Some(token),
        }
    }

    async fn health(&self) -> Result<(), RemoteError> {
        let response = self
            .http
            .get(self.url("/health"))
            .send()
            .await
            .map_err(network_error)?;
        if response.status().is_success() {
            Ok(())
        } else {
            Err(RemoteError::Unavailable(format!(
                "The daemon health check returned HTTP {}.",
                response.status().as_u16()
            )))
        }
    }

    async fn pair(&self, code: &str, device_name: &str) -> Result<String, RemoteError> {
        #[derive(Serialize)]
        #[serde(rename_all = "camelCase")]
        struct PairRequest<'a> {
            code: &'a str,
            device_name: &'a str,
        }
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct PairResponse {
            token: String,
        }
        let response = self
            .http
            .post(self.url("/pair/redeem"))
            .json(&PairRequest { code, device_name })
            .send()
            .await
            .map_err(network_error)?;
        let pair: PairResponse = decode_response(response).await?;
        if pair.token.is_empty() {
            return Err(RemoteError::Unavailable(
                "The daemon returned an empty pairing token.".to_owned(),
            ));
        }
        Ok(pair.token)
    }

    async fn list_terminals(&self) -> Result<Vec<DaemonTerminalInfo>, RemoteError> {
        decode_response(
            self.request(reqwest::Method::GET, "/terminals")
                .send()
                .await
                .map_err(network_error)?,
        )
        .await
    }

    async fn open_terminal(&self, cols: u16, rows: u16) -> Result<DaemonTerminalInfo, RemoteError> {
        decode_response(
            self.request(reqwest::Method::POST, "/terminals")
                .json(&serde_json::json!({"cols": cols, "rows": rows}))
                .send()
                .await
                .map_err(network_error)?,
        )
        .await
    }

    async fn close_terminal(&self, terminal_id: &str) -> Result<(), RemoteError> {
        decode_empty(
            self.request(
                reqwest::Method::DELETE,
                &format!("/terminals/{terminal_id}"),
            )
            .send()
            .await
            .map_err(network_error)?,
        )
        .await
    }

    async fn revoke_self(&self) -> Result<(), RemoteError> {
        decode_empty(
            self.request(reqwest::Method::POST, "/devices/self/revoke")
                .send()
                .await
                .map_err(network_error)?,
        )
        .await
    }

    async fn stream(
        &self,
        terminal_id: &str,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        RemoteError,
    > {
        let url = format!(
            "ws://127.0.0.1:{}/terminals/{terminal_id}/stream",
            self.port
        );
        let mut request = url.as_str().into_client_request().map_err(|_| {
            RemoteError::InvalidInput("Could not construct the terminal stream request.".to_owned())
        })?;
        let token = self.token.as_deref().ok_or(RemoteError::PairingRevoked)?;
        let authorization = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| RemoteError::InvalidInput("The pairing token is invalid.".to_owned()))?;
        request.headers_mut().insert(AUTHORIZATION, authorization);
        match connect_async(request).await {
            Ok((stream, _)) => Ok(stream),
            Err(tungstenite::Error::Http(response)) if response.status().as_u16() == 401 => {
                Err(RemoteError::PairingRevoked)
            }
            Err(tungstenite::Error::Http(response)) => Err(RemoteError::Http {
                status: response.status().as_u16(),
                message: "The terminal stream was rejected.".to_owned(),
            }),
            Err(_) => Err(RemoteError::Unavailable(
                "The terminal WebSocket connection failed.".to_owned(),
            )),
        }
    }

    fn request(&self, method: reqwest::Method, path: &str) -> reqwest::RequestBuilder {
        let request = self.http.request(method, self.url(path));
        match self.token.as_deref() {
            Some(token) => request.bearer_auth(token),
            None => request,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("http://127.0.0.1:{}{path}", self.port)
    }
}

fn network_error(_error: reqwest::Error) -> RemoteError {
    // reqwest errors can echo request details. They must not reach renderer/log
    // strings because this client attaches bearer credentials to requests.
    RemoteError::Unavailable("The remote daemon request failed.".to_owned())
}

async fn decode_response<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, RemoteError> {
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(RemoteError::PairingRevoked);
    }
    if !status.is_success() {
        return Err(RemoteError::Http {
            status: status.as_u16(),
            message: if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                "Pairing is temporarily locked; try again later.".to_owned()
            } else {
                "The remote daemon rejected the request.".to_owned()
            },
        });
    }
    response.json::<T>().await.map_err(|_| {
        RemoteError::Unavailable("The remote daemon returned invalid JSON.".to_owned())
    })
}

async fn decode_empty(response: reqwest::Response) -> Result<(), RemoteError> {
    let status = response.status();
    if status == reqwest::StatusCode::UNAUTHORIZED {
        return Err(RemoteError::PairingRevoked);
    }
    if status.is_success() {
        Ok(())
    } else {
        Err(RemoteError::Http {
            status: status.as_u16(),
            message: "The remote daemon rejected the request.".to_owned(),
        })
    }
}

fn validate_remote_port(port: u16) -> Result<(), RemoteError> {
    if !(18_000..=18_999).contains(&port) || [8787, 4003, 7681, 8799, 8800].contains(&port) {
        return Err(RemoteError::InvalidInput(
            "remotePort must be within the daemon's 18000-18999 range.".to_owned(),
        ));
    }
    Ok(())
}

fn validate_size(cols: u16, rows: u16) -> Result<(), RemoteError> {
    if cols == 0 || rows == 0 || cols > 1_000 || rows > 1_000 {
        return Err(RemoteError::InvalidInput(
            "Terminal dimensions must be between 1 and 1000.".to_owned(),
        ));
    }
    Ok(())
}

fn device_name() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::env::var("HOSTNAME").ok())
        .filter(|name| !name.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|name| name.trim().to_owned())
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| "Coterm desktop".to_owned())
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum ClientFrame {
    Input {
        data: String,
    },
    #[serde(rename = "agentMail")]
    AgentMail {
        data: String,
    },
    Resize {
        cols: u16,
        rows: u16,
    },
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum ServerFrame {
    Snapshot {
        data: String,
        seq: u64,
    },
    Output {
        data: String,
        seq: u64,
    },
    State {
        state: PtyState,
        #[serde(rename = "agentProfile")]
        agent_profile: Option<String>,
        #[serde(rename = "screenRuleId")]
        screen_rule_id: Option<String>,
    },
    Exit {
        #[serde(rename = "exitCode")]
        exit_code: i64,
    },
    Error {
        message: String,
    },
    AgentMail {
        to: String,
        text: String,
    },
}

enum StreamEnd {
    Cancelled,
    Disconnected(Option<String>),
    Exited(i64),
    Revoked,
}

async fn run_attachment(
    inner: Arc<HubInner>,
    key: TerminalKey,
    control: Arc<AttachmentControl>,
    mut stop: watch::Receiver<bool>,
) {
    let mut failures = 0_u32;
    let mut shutdown = inner.shutdown.subscribe();
    let mut last_seq = 0_u64;
    loop {
        if *stop.borrow() || *inner.shutdown.borrow() {
            return;
        }
        let port = match current_attachment_port(&inner, &key.machine_id) {
            Some(port) => port,
            None => {
                failures = failures.saturating_add(1);
                if !wait_retry(&inner, &mut stop, failures).await {
                    return;
                }
                continue;
            }
        };
        let token = match inner.secrets.get(&key.machine_id) {
            Ok(Some(token)) => token,
            Ok(None) | Err(_) => {
                pairing_revoked(&inner, &key);
                return;
            }
        };
        let client = RemoteClient::authenticated(inner.http.clone(), port, token);
        let socket = match client.stream(&key.terminal_id).await {
            Ok(socket) => socket,
            Err(error) if error.is_pairing_revoked() => {
                pairing_revoked(&inner, &key);
                return;
            }
            Err(RemoteError::Http { status: 404, .. }) => {
                emit_terminal_state(&inner, &key, RemoteTerminalState::Lost, None, None);
                return;
            }
            Err(error) => {
                emit_terminal_state(
                    &inner,
                    &key,
                    RemoteTerminalState::Detached,
                    None,
                    Some(coterm_security::redact_egress(&error.to_string())),
                );
                failures = failures.saturating_add(1);
                if !wait_retry(&inner, &mut stop, failures).await {
                    return;
                }
                continue;
            }
        };
        let (mut sink, mut stream) = socket.split();
        let (writer, mut outgoing) = mpsc::channel::<ClientFrame>(64);
        *lock(&control.writer) = Some(writer);
        let mut heartbeat_flush = tokio::time::interval(Duration::from_secs(2));
        heartbeat_flush.tick().await;
        let end = loop {
            tokio::select! {
                _ = stop.changed() => break StreamEnd::Cancelled,
                _ = shutdown.changed() => break StreamEnd::Cancelled,
                _ = heartbeat_flush.tick() => {
                    if sink.flush().await.is_err() {
                        break StreamEnd::Disconnected(None);
                    }
                }
                frame = outgoing.recv() => {
                    let Some(frame) = frame else {
                        break StreamEnd::Disconnected(None);
                    };
                    let Ok(json) = serde_json::to_string(&frame) else {
                        break StreamEnd::Disconnected(Some("Could not encode terminal input.".to_owned()));
                    };
                    if sink.send(Message::Text(json.into())).await.is_err() {
                        break StreamEnd::Disconnected(None);
                    }
                }
                message = stream.next() => {
                    match message {
                        Some(Ok(Message::Text(text))) => {
                            match serde_json::from_str::<ServerFrame>(&text) {
                                Ok(ServerFrame::Snapshot { data, seq }) => {
                                    last_seq = seq;
                                    let _ = inner.events.send(RemoteEvent::TerminalOutput {
                                        event: TerminalOutputEvent {
                                            machine_id: key.machine_id.clone(),
                                            terminal_id: key.terminal_id.clone(),
                                            data,
                                            reset: true,
                                        },
                                    });
                                    emit_terminal_state(&inner, &key, RemoteTerminalState::Attached, None, None);
                                    failures = 0;
                                }
                                Ok(ServerFrame::Output { data, seq }) => {
                                    if seq > last_seq {
                                        last_seq = seq;
                                        let _ = inner.output_tx.send(TerminalOutputEvent {
                                            machine_id: key.machine_id.clone(),
                                            terminal_id: key.terminal_id.clone(),
                                            data,
                                            reset: false,
                                        });
                                    }
                                }
                                Ok(ServerFrame::State { state, agent_profile, screen_rule_id }) => {
                                    let _ = inner.events.send(RemoteEvent::TerminalPtyState {
                                        event: RemotePtyStateEvent {
                                            machine_id: key.machine_id.clone(),
                                            terminal_id: key.terminal_id.clone(),
                                            state,
                                            agent_profile,
                                            screen_rule_id,
                                        },
                                    });
                                }
                                Ok(ServerFrame::AgentMail { to, text }) => {
                                    let _ = inner.events.send(RemoteEvent::RemoteMail {
                                        event: RemoteMailEvent {
                                            machine_id: key.machine_id.clone(),
                                            terminal_id: key.terminal_id.clone(),
                                            to,
                                            text,
                                        },
                                    });
                                }
                                Ok(ServerFrame::Exit { exit_code }) => {
                                    break StreamEnd::Exited(exit_code);
                                }
                                Ok(ServerFrame::Error { message }) => {
                                    break StreamEnd::Disconnected(Some(
                                        coterm_security::redact_egress(&message),
                                    ));
                                }
                                Err(_) => {
                                    break StreamEnd::Disconnected(Some(
                                        "The daemon sent an invalid terminal frame.".to_owned(),
                                    ));
                                }
                            }
                        }
                        Some(Ok(Message::Close(frame))) => {
                            if close_is_revoked(frame.as_ref()) {
                                break StreamEnd::Revoked;
                            }
                            break StreamEnd::Disconnected(None);
                        }
                        Some(Ok(Message::Binary(_) | Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => {}
                        Some(Err(_)) => break StreamEnd::Disconnected(None),
                        None => break StreamEnd::Disconnected(None),
                    }
                }
            }
        };
        lock(&control.writer).take();
        drop(outgoing);
        let _ = sink.close().await;
        match end {
            StreamEnd::Cancelled => return,
            StreamEnd::Exited(exit_code) => {
                emit_terminal_state(
                    &inner,
                    &key,
                    RemoteTerminalState::Exited,
                    Some(exit_code),
                    None,
                );
                return;
            }
            StreamEnd::Revoked => {
                pairing_revoked(&inner, &key);
                return;
            }
            StreamEnd::Disconnected(message) => {
                emit_terminal_state(&inner, &key, RemoteTerminalState::Detached, None, message);
                failures = failures.saturating_add(1);
                if !wait_retry(&inner, &mut stop, failures).await {
                    return;
                }
            }
        }
    }
}

fn close_is_revoked(frame: Option<&CloseFrame>) -> bool {
    frame.is_some_and(|frame| u16::from(frame.code) == 4401)
}

fn pairing_revoked(inner: &HubInner, key: &TerminalKey) {
    emit_machine(
        inner,
        &key.machine_id,
        RemoteMachineStatus::Offline,
        Some(PAIRING_REVOKED_MESSAGE.to_owned()),
    );
    emit_terminal_state(
        inner,
        key,
        RemoteTerminalState::Detached,
        None,
        Some(PAIRING_REVOKED_MESSAGE.to_owned()),
    );
}

fn current_attachment_port(inner: &HubInner, machine_id: &str) -> Option<u16> {
    lock(&inner.tunnels)
        .get(machine_id)
        .and_then(|control| *control.ready.borrow())
}

fn emit_terminal_state(
    inner: &HubInner,
    key: &TerminalKey,
    state: RemoteTerminalState,
    exit_code: Option<i64>,
    message: Option<String>,
) {
    let _ = inner.events.send(RemoteEvent::TerminalState {
        event: TerminalStateEvent {
            machine_id: key.machine_id.clone(),
            terminal_id: key.terminal_id.clone(),
            state,
            exit_code,
            message,
        },
    });
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_contract_server_frames_by_name_and_camel_case_exit_code() {
        assert!(matches!(
            serde_json::from_str::<ServerFrame>(r#"{"type":"snapshot","data":"hello","seq":7}"#),
            Ok(ServerFrame::Snapshot { data, seq: 7 }) if data == "hello"
        ));
        assert!(matches!(
            serde_json::from_str::<ServerFrame>(r#"{"type":"output","data":"x","seq":8}"#),
            Ok(ServerFrame::Output { seq: 8, .. })
        ));
        assert!(matches!(
            serde_json::from_str::<ServerFrame>(r#"{"type":"exit","exitCode":23}"#),
            Ok(ServerFrame::Exit { exit_code: 23 })
        ));
        assert!(matches!(
            serde_json::from_str::<ServerFrame>(r#"{"type":"error","message":"gone"}"#),
            Ok(ServerFrame::Error { message }) if message == "gone"
        ));
        assert!(matches!(
            serde_json::from_str::<ServerFrame>(r#"{"type":"agentMail","to":"home-1","text":"reply"}"#),
            Ok(ServerFrame::AgentMail { to, text }) if to == "home-1" && text == "reply"
        ));
    }

    #[test]
    fn terminal_wire_types_match_remote_api_camel_case() {
        let output = TerminalOutputEvent {
            machine_id: "m".to_owned(),
            terminal_id: "t".to_owned(),
            data: "x".to_owned(),
            reset: true,
        };
        assert_eq!(
            serde_json::to_value(output).unwrap(),
            serde_json::json!({"machineId":"m","terminalId":"t","data":"x","reset":true})
        );
        let state = TerminalStateEvent {
            machine_id: "m".to_owned(),
            terminal_id: "t".to_owned(),
            state: RemoteTerminalState::Attached,
            exit_code: None,
            message: None,
        };
        assert_eq!(
            serde_json::to_value(state).unwrap(),
            serde_json::json!({"machineId":"m","terminalId":"t","state":"attached","exitCode":null,"message":null})
        );
    }

    #[test]
    fn client_frames_use_input_and_resize_contract() {
        assert_eq!(
            serde_json::to_value(ClientFrame::Input {
                data: "echo ok".to_owned()
            })
            .unwrap(),
            serde_json::json!({"type":"input","data":"echo ok"})
        );
        assert_eq!(
            serde_json::to_value(ClientFrame::Resize {
                cols: 120,
                rows: 32
            })
            .unwrap(),
            serde_json::json!({"type":"resize","cols":120,"rows":32})
        );
        assert_eq!(
            serde_json::to_value(ClientFrame::AgentMail {
                data: "[@home-1] reply\r".to_owned()
            })
            .unwrap(),
            serde_json::json!({"type":"agentMail","data":"[@home-1] reply\r"})
        );
    }

    #[test]
    fn remote_port_and_dimensions_are_validated() {
        assert!(validate_remote_port(18_420).is_ok());
        assert!(validate_remote_port(17_999).is_err());
        for size in [(0, 1), (1, 0), (1_001, 1), (1, 1_001)] {
            assert!(validate_size(size.0, size.1).is_err());
        }
    }
}
