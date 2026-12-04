//! M1 loopback-only remote terminal daemon.
//!
//! Device tokens and admin secrets never appear in URLs. PTYs outlive individual
//! WebSockets; every socket starts with a bounded recovery snapshot and then
//! receives strictly sequenced terminal output.

use std::{
    collections::{BTreeMap, HashMap, HashSet, VecDeque},
    fs::OpenOptions,
    io::Write,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::JoinHandle,
    time::{Duration, Instant},
};

use axum::{
    Json, Router,
    body::Body,
    extract::{
        ConnectInfo, DefaultBodyLimit, Extension, Path as AxumPath, State, WebSocketUpgrade,
        rejection::JsonRejection,
        ws::{CloseFrame, Message, WebSocket},
    },
    http::{HeaderMap, Request, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{delete, get, post},
};
use coterm_contracts::dto::{
    PtyState, ShellProfile, TerminalCreateInput, TerminalSnapshot, TerminalStatus,
};
use coterm_providers::cot_shims::{ensure_cot_shims, prepend_launcher_dir};
use coterm_terminal::{
    PtyError, PtyEvent, PtyManager, PtyOutputOptions, SCROLLBACK_MAX_CHARS, trim_scrollback_chunks,
};
use futures_util::{SinkExt, StreamExt};
use rand::{RngCore, rngs::OsRng};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;
use thiserror::Error;
use tokio::{
    net::TcpListener,
    sync::{Notify, broadcast, watch},
    task::JoinHandle as TokioJoinHandle,
};

use crate::{
    mail::{RemoteMailError, RemoteMailRegistry},
    pairing::{DeviceInfo, PairingError, PairingOffer, PairingService},
    reverse_ssh::{ReverseTunnelSnapshot, ReverseTunnelStatus},
};

pub const DEFAULT_PORT: u16 = 18_420;
pub const MIN_PORT: u16 = 18_000;
pub const MAX_PORT: u16 = 18_999;
pub const ADMIN_SECRET_HEADER: &str = "x-coterm-admin-secret";
pub const ADMIN_SECRET_FILE: &str = "admin-secret";
pub const RUNTIME_FILE: &str = "daemon.json";
pub const PID_FILE: &str = "coterm-headless.pid";
pub const DAEMON_ID_FILE: &str = "daemon-id";
const DEVICES_FILE: &str = "devices.json";
const MAX_WS_BYTES: usize = 1_000_000;
const EVENT_CAPACITY: usize = 1_024;
const DEFAULT_SOCKET_QUEUE_CAPACITY: usize = 64;
const REDEEM_REQUEST_LIMIT: usize = 30;
const REDEEM_REQUEST_WINDOW: Duration = Duration::from_secs(60);
const RESERVED_PORTS: [u16; 5] = [4_001, 4_003, 7_681, 8_799, 8_800];

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    /// Kept as a field for in-process callers, but only loopback is accepted.
    pub host: IpAddr,
    /// Zero binds an ephemeral port for in-process tests; the CLI rejects zero.
    pub port: u16,
    /// Explicit device-store override. Raw tokens are never written here.
    pub store_path: Option<PathBuf>,
    /// Enables the stable daemon id and file-backed local administration.
    pub data_dir: Option<PathBuf>,
    /// Bound on queued output/control messages for each WebSocket.
    pub socket_queue_capacity: usize,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            host: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: DEFAULT_PORT,
            store_path: None,
            data_dir: None,
            socket_queue_capacity: DEFAULT_SOCKET_QUEUE_CAPACITY,
        }
    }
}

impl DaemonConfig {
    pub fn validate(&self) -> Result<(), DaemonError> {
        if !self.host.is_loopback() {
            return Err(DaemonError::InvalidHost(self.host));
        }
        if RESERVED_PORTS.contains(&self.port) {
            return Err(DaemonError::ReservedPort(self.port));
        }
        if self.port != 0 && !(MIN_PORT..=MAX_PORT).contains(&self.port) {
            return Err(DaemonError::InvalidPort(self.port));
        }
        if self.socket_queue_capacity == 0 {
            return Err(DaemonError::Data(
                "WebSocket queue capacity must be positive.".to_owned(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Error)]
pub enum DaemonError {
    #[error("Remote daemon must bind loopback, not {0}.")]
    InvalidHost(IpAddr),
    #[error("Port {0} is outside 18000-18999.")]
    InvalidPort(u16),
    #[error("Port {0} is reserved for another Coterm service.")]
    ReservedPort(u16),
    #[error(transparent)]
    Pairing(#[from] PairingError),
    #[error("Could not bind {address}: {source}")]
    Bind {
        address: SocketAddr,
        source: std::io::Error,
    },
    #[error("Remote daemon data directory failed: {0}")]
    Data(String),
    #[error("Headless server failed: {0}")]
    Serve(String),
}

pub struct RunningDaemon {
    address: SocketAddr,
    state: Arc<DaemonState>,
    offer: PairingOffer,
    daemon_id: String,
    shutdown: watch::Sender<bool>,
    server: Option<TokioJoinHandle<Result<(), std::io::Error>>>,
    _runtime_files: Option<RuntimeFiles>,
}

impl RunningDaemon {
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn pairing(&self) -> &Arc<PairingService> {
        &self.state.pairing
    }

    pub fn pairing_offer(&self) -> &PairingOffer {
        &self.offer
    }

    pub fn daemon_id(&self) -> &str {
        &self.daemon_id
    }

    pub fn set_reverse_tunnel_status(&self, status: Arc<ReverseTunnelStatus>) {
        *lock(&self.state.reverse_tunnel) = Some(status);
    }

    pub fn revoke_device(&self, device_id: &str) -> Result<bool, PairingError> {
        self.state.revoke_device(device_id)
    }

    pub async fn wait_for_shutdown(&self) {
        let mut shutdown = self.shutdown.subscribe();
        while !*shutdown.borrow_and_update() {
            if shutdown.changed().await.is_err() {
                break;
            }
        }
    }

    pub async fn shutdown(mut self) -> Result<(), DaemonError> {
        let _ = self.shutdown.send(true);
        self.state.sockets.close_all(1_001);
        self.state.terminals.shutdown();
        self.state.pairing.flush()?;
        match self.server.take() {
            Some(server) => server
                .await
                .map_err(|error| DaemonError::Serve(error.to_string()))?
                .map_err(|error| DaemonError::Serve(error.to_string())),
            None => Ok(()),
        }
    }
}

impl Drop for RunningDaemon {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
        self.state.sockets.close_all(1_001);
        if let Some(server) = self.server.take() {
            server.abort();
        }
        self.state.terminals.shutdown();
        let _ = self.state.pairing.flush();
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeInfo {
    pub pid: u32,
    pub port: u16,
    pub daemon_id: String,
}

struct RuntimeFiles {
    data_dir: PathBuf,
}

impl RuntimeFiles {
    fn initialize(data_dir: &Path, port: u16) -> Result<(Self, String, String), DaemonError> {
        prepare_data_directory(data_dir)?;
        let daemon_id_path = data_dir.join(DAEMON_ID_FILE);
        let daemon_id = match std::fs::read_to_string(&daemon_id_path) {
            Ok(value) if is_uuid(value.trim()) => value.trim().to_owned(),
            Ok(_) => return Err(DaemonError::Data("daemon-id is invalid.".to_owned())),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                let value = random_uuid();
                write_private_file(&daemon_id_path, value.as_bytes())?;
                value
            }
            Err(error) => return Err(DaemonError::Data(error.to_string())),
        };
        let admin_secret = random_hex(32);
        write_private_file(&data_dir.join(ADMIN_SECRET_FILE), admin_secret.as_bytes())?;
        let runtime = RuntimeInfo {
            pid: std::process::id(),
            port,
            daemon_id: daemon_id.clone(),
        };
        let runtime_json =
            serde_json::to_vec(&runtime).map_err(|error| DaemonError::Data(error.to_string()))?;
        write_private_file(&data_dir.join(RUNTIME_FILE), &runtime_json)?;
        write_private_file(
            &data_dir.join(PID_FILE),
            format!("{}\n", std::process::id()).as_bytes(),
        )?;
        Ok((
            Self {
                data_dir: data_dir.to_path_buf(),
            },
            daemon_id,
            admin_secret,
        ))
    }
}

impl Drop for RuntimeFiles {
    fn drop(&mut self) {
        for name in [ADMIN_SECRET_FILE, RUNTIME_FILE, PID_FILE] {
            let _ = std::fs::remove_file(self.data_dir.join(name));
        }
    }
}

pub fn prepare_data_directory(path: &Path) -> Result<(), DaemonError> {
    std::fs::create_dir_all(path).map_err(|error| DaemonError::Data(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| DaemonError::Data(error.to_string()))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, data: &[u8]) -> Result<(), DaemonError> {
    let mut options = OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|error| DaemonError::Data(error.to_string()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| DaemonError::Data(error.to_string()))?;
    }
    file.write_all(data)
        .and_then(|()| file.sync_all())
        .map_err(|error| DaemonError::Data(error.to_string()))
}

pub async fn start_daemon(config: DaemonConfig) -> Result<RunningDaemon, DaemonError> {
    start_daemon_inner(config, None).await
}

/// Starts the paired daemon over the desktop app's existing PTY manager. The
/// manager stays owned by the desktop: stopping sharing closes sockets without
/// disposing or killing any of its terminals.
pub async fn start_daemon_with_manager(
    config: DaemonConfig,
    manager: Arc<PtyManager>,
) -> Result<RunningDaemon, DaemonError> {
    start_daemon_inner(config, Some(manager)).await
}

async fn start_daemon_inner(
    config: DaemonConfig,
    desktop_manager: Option<Arc<PtyManager>>,
) -> Result<RunningDaemon, DaemonError> {
    config.validate()?;
    let requested_address = SocketAddr::new(config.host, config.port);
    let listener = TcpListener::bind(requested_address)
        .await
        .map_err(|source| DaemonError::Bind {
            address: requested_address,
            source,
        })?;
    let address = listener.local_addr().map_err(|source| DaemonError::Bind {
        address: requested_address,
        source,
    })?;

    let (runtime_files, daemon_id, admin_secret) = match config.data_dir.as_deref() {
        Some(data_dir) => {
            let (files, id, secret) = RuntimeFiles::initialize(data_dir, address.port())?;
            (Some(files), id, secret)
        }
        None => (None, random_uuid(), random_hex(32)),
    };
    let store_path = config.store_path.or_else(|| {
        config
            .data_dir
            .as_ref()
            .map(|data_dir| data_dir.join(DEVICES_FILE))
    });
    let pairing = Arc::new(PairingService::new(store_path.as_deref())?);
    let offer = pairing.issue();
    let terminals = TerminalService::new(
        config.socket_queue_capacity.max(2),
        address.port(),
        config.data_dir.as_deref(),
        desktop_manager,
    )?;
    let (shutdown, mut shutdown_rx) = watch::channel(false);
    let state = Arc::new(DaemonState {
        pairing: Arc::clone(&pairing),
        terminals,
        redeem_limiter: RedeemRateLimiter::default(),
        sockets: SocketRegistry::default(),
        reverse_tunnel: Mutex::new(None),
        port: address.port(),
        admin_secret,
        daemon_id: daemon_id.clone(),
        shutdown: shutdown.clone(),
    });
    let app = app_router(Arc::clone(&state));
    let server = tokio::spawn(async move {
        axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .with_graceful_shutdown(async move {
            while !*shutdown_rx.borrow_and_update() {
                if shutdown_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
    });
    Ok(RunningDaemon {
        address,
        state,
        offer,
        daemon_id,
        shutdown,
        server: Some(server),
        _runtime_files: runtime_files,
    })
}

struct DaemonState {
    pairing: Arc<PairingService>,
    terminals: Arc<TerminalService>,
    redeem_limiter: RedeemRateLimiter,
    sockets: SocketRegistry,
    reverse_tunnel: Mutex<Option<Arc<ReverseTunnelStatus>>>,
    port: u16,
    admin_secret: String,
    daemon_id: String,
    shutdown: watch::Sender<bool>,
}

impl DaemonState {
    fn revoke_device(&self, device_id: &str) -> Result<bool, PairingError> {
        let revoked = self.pairing.revoke_device(device_id)?;
        if revoked {
            self.sockets.close_device(device_id, 4_401);
        }
        Ok(revoked)
    }
}

#[derive(Default)]
struct RedeemRateLimiter {
    attempts: Mutex<HashMap<IpAddr, VecDeque<Instant>>>,
}

impl RedeemRateLimiter {
    fn check(&self, source: IpAddr, now: Instant) -> bool {
        let mut attempts = lock(&self.attempts);
        attempts.retain(|_, source_attempts| {
            source_attempts.back().is_some_and(|attempt| {
                now.saturating_duration_since(*attempt) < REDEEM_REQUEST_WINDOW
            })
        });
        let source_attempts = attempts.entry(source).or_default();
        while source_attempts
            .front()
            .is_some_and(|attempt| now.saturating_duration_since(*attempt) >= REDEEM_REQUEST_WINDOW)
        {
            source_attempts.pop_front();
        }
        if source_attempts.len() >= REDEEM_REQUEST_LIMIT {
            return false;
        }
        source_attempts.push_back(now);
        true
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteTerminalInfo {
    pub id: String,
    pub title: String,
    pub cols: u16,
    pub rows: u16,
    pub alive: bool,
    pub exit_code: Option<i32>,
    pub created_at: String,
    pub cwd: String,
    pub profile: ShellProfile,
    pub agent_profile: Option<String>,
    pub pty_state: PtyState,
    pub screen_rule_id: Option<String>,
    /// Desktop-owned sessions are attach/input only. They can never be closed
    /// or resized through this daemon.
    pub desktop: bool,
}

#[derive(Clone, Debug)]
enum RemoteEvent {
    Output {
        terminal_id: String,
        data: String,
        seq: u64,
    },
    State {
        terminal_id: String,
        state: PtyState,
        agent_profile: Option<String>,
        screen_rule_id: Option<String>,
    },
    AgentMail {
        terminal_id: String,
        to: String,
        text: String,
    },
    Exit {
        terminal_id: String,
        exit_code: i32,
    },
}

struct RemoteTerminal {
    state: Mutex<RemoteTerminalState>,
}

struct RemoteTerminalState {
    info: RemoteTerminalInfo,
    recovery: Vec<String>,
    recovery_chars: usize,
    seq: u64,
}

impl RemoteTerminal {
    fn new(info: RemoteTerminalInfo) -> Self {
        Self::with_recovery(info, 0, Vec::new())
    }

    fn from_desktop(snapshot: TerminalSnapshot) -> Self {
        let info = remote_info(snapshot.info, true);
        Self::with_recovery(
            info,
            snapshot.revision,
            (!snapshot.scrollback.is_empty())
                .then_some(snapshot.scrollback)
                .into_iter()
                .collect(),
        )
    }

    fn with_recovery(info: RemoteTerminalInfo, seq: u64, recovery: Vec<String>) -> Self {
        let recovery_chars = recovery.iter().map(|data| data.chars().count()).sum();
        Self {
            state: Mutex::new(RemoteTerminalState {
                info,
                recovery,
                recovery_chars,
                seq,
            }),
        }
    }

    fn info(&self) -> RemoteTerminalInfo {
        lock(&self.state).info.clone()
    }

    fn output(&self, data: String, revision: u64) -> Option<(u64, String)> {
        let mut state = lock(&self.state);
        if revision <= state.seq {
            return None;
        }
        state.seq = revision;
        state.recovery_chars += data.chars().count();
        state.recovery.push(data.clone());
        if state.recovery_chars > SCROLLBACK_MAX_CHARS {
            let recovery_chars = state.recovery_chars;
            state.recovery_chars =
                trim_scrollback_chunks(&mut state.recovery, recovery_chars, SCROLLBACK_MAX_CHARS);
        }
        Some((state.seq, data))
    }

    fn snapshot(&self) -> (u64, String, bool, Option<i32>) {
        let state = lock(&self.state);
        (
            state.seq,
            state.recovery.concat(),
            state.info.alive,
            state.info.exit_code,
        )
    }
}

fn remote_info(info: coterm_contracts::dto::TerminalInfo, desktop: bool) -> RemoteTerminalInfo {
    RemoteTerminalInfo {
        id: info.id,
        title: info.title,
        cols: info.cols,
        rows: info.rows,
        alive: info.status == TerminalStatus::Running,
        exit_code: info.last_exit_code,
        created_at: info.started_at,
        cwd: info.cwd,
        profile: info.profile,
        agent_profile: info.agent_profile,
        pty_state: PtyState::Running,
        screen_rule_id: None,
        desktop,
    }
}

struct TerminalService {
    manager: Arc<PtyManager>,
    owns_manager: bool,
    terminals: Mutex<HashMap<String, Arc<RemoteTerminal>>>,
    daemon_terminal_ids: Mutex<HashSet<String>>,
    mail: RemoteMailRegistry,
    mail_url: String,
    launcher_dir: Option<PathBuf>,
    events: broadcast::Sender<RemoteEvent>,
    stopped: Arc<AtomicBool>,
    forwarder: Mutex<Option<JoinHandle<()>>>,
    shutdown_complete: AtomicBool,
    socket_queue_capacity: usize,
}

impl TerminalService {
    fn new(
        socket_queue_capacity: usize,
        port: u16,
        data_dir: Option<&Path>,
        desktop_manager: Option<Arc<PtyManager>>,
    ) -> Result<Arc<Self>, DaemonError> {
        let launcher_dir = data_dir
            .map(ensure_cot_shims)
            .transpose()
            .map_err(|error| DaemonError::Data(error.to_string()))?;
        let owns_manager = desktop_manager.is_none();
        let manager = desktop_manager.unwrap_or_else(|| {
            Arc::new(PtyManager::with_environment_and_output_options(
                std::env::vars(),
                PtyOutputOptions {
                    // A remote transport round trip already adds latency; do not
                    // declare an agent turn idle after an ordinary short output pause.
                    agent_quiet_interval: Duration::from_secs(10),
                    ..PtyOutputOptions::default()
                },
            ))
        });
        let receiver = manager.subscribe();
        let (events, _) = broadcast::channel(EVENT_CAPACITY);
        let stopped = Arc::new(AtomicBool::new(false));
        let service = Arc::new(Self {
            manager,
            owns_manager,
            terminals: Mutex::new(HashMap::new()),
            daemon_terminal_ids: Mutex::new(HashSet::new()),
            mail: RemoteMailRegistry::default(),
            mail_url: format!("http://127.0.0.1:{port}/api/v1/mail"),
            launcher_dir,
            events,
            stopped,
            forwarder: Mutex::new(None),
            shutdown_complete: AtomicBool::new(false),
            socket_queue_capacity,
        });
        if owns_manager {
            let detected_service = Arc::downgrade(&service);
            service
                .manager
                .on_detected_agent(move |terminal_id, profile| {
                    if let Some(service) = detected_service.upgrade() {
                        service.detected_agent(terminal_id, profile);
                    }
                });
        }
        let forwarder_service = Arc::downgrade(&service);
        let forwarder_stopped = Arc::clone(&service.stopped);
        let forwarder = std::thread::Builder::new()
            .name("coterm-remote-pty-events".to_owned())
            .spawn(move || {
                while !forwarder_stopped.load(Ordering::SeqCst) {
                    match receiver.recv_timeout(Duration::from_millis(50)) {
                        Ok(event) => {
                            let Some(service) = forwarder_service.upgrade() else {
                                break;
                            };
                            service.handle_event(event);
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                }
            })
            .expect("spawn remote PTY event forwarder");
        *lock(&service.forwarder) = Some(forwarder);
        Ok(service)
    }

    fn handle_event(&self, event: PtyEvent) {
        match event {
            PtyEvent::Output {
                terminal_id,
                data,
                revision,
                ..
            } => {
                let terminal = self.get(&terminal_id);
                if let Some(terminal) = terminal
                    && let Some((seq, data)) = terminal.output(data, revision)
                {
                    let _ = self.events.send(RemoteEvent::Output {
                        terminal_id,
                        data,
                        seq,
                    });
                }
            }
            PtyEvent::GeometryChanged {
                terminal_id,
                cols,
                rows,
                ..
            } => {
                let terminal = self.get(&terminal_id);
                if let Some(terminal) = terminal {
                    let mut state = lock(&terminal.state);
                    state.info.cols = cols;
                    state.info.rows = rows;
                }
            }
            PtyEvent::StateChanged(change) => {
                let terminal = lock(&self.terminals).get(&change.terminal_id).cloned();
                if let Some(terminal) = terminal {
                    let agent_profile = self
                        .manager
                        .get(&change.terminal_id)
                        .and_then(|info| info.agent_profile);
                    let screen_rule_id = self.manager.get_screen_rule_id(&change.terminal_id);
                    {
                        let mut state = lock(&terminal.state);
                        state.info.pty_state = change.state;
                        state.info.agent_profile = agent_profile.clone();
                        state.info.screen_rule_id = screen_rule_id.clone();
                    }
                    let _ = self.events.send(RemoteEvent::State {
                        terminal_id: change.terminal_id,
                        state: change.state,
                        agent_profile,
                        screen_rule_id,
                    });
                }
            }
            PtyEvent::Exit {
                terminal_id,
                exit_code,
                ..
            } => {
                let terminal = self.get(&terminal_id);
                self.mail.on_exit(&terminal_id);
                if let Some(terminal) = terminal {
                    {
                        let mut state = lock(&terminal.state);
                        state.info.alive = false;
                        state.info.exit_code = Some(exit_code);
                    }
                    let _ = self.events.send(RemoteEvent::Exit {
                        terminal_id,
                        exit_code,
                    });
                }
            }
            _ => {}
        }
    }

    fn detected_agent(&self, terminal_id: &str, profile: &str) {
        let terminal = lock(&self.terminals).get(terminal_id).cloned();
        let Some(terminal) = terminal else {
            return;
        };
        let (state, agent_profile, screen_rule_id) = {
            let mut state = lock(&terminal.state);
            state.info.agent_profile = Some(profile.to_owned());
            (
                state.info.pty_state,
                state.info.agent_profile.clone(),
                state.info.screen_rule_id.clone(),
            )
        };
        let _ = self.events.send(RemoteEvent::State {
            terminal_id: terminal_id.to_owned(),
            state,
            agent_profile,
            screen_rule_id,
        });
    }

    fn create(&self, request: CreateTerminalRequest) -> Result<RemoteTerminalInfo, PtyError> {
        let cwd = request
            .cwd
            .as_deref()
            .map(Path::new)
            .map_or_else(default_working_directory, Path::canonicalize)
            .map_err(PtyError::Io)?;
        if !cwd.is_dir() {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Working directory is invalid.",
            )));
        }
        // PowerShell 7 may resolve to a Store app-exec alias that ordinary file
        // checks cannot see. Try it first, then use the desktop's PowerShell 5.1
        // profile only if ConPTY reports that the pwsh process cannot start.
        let platform = if cfg!(windows) {
            ShellHostPlatform::Windows
        } else {
            ShellHostPlatform::Unix
        };
        let mut pwsh_available = true;
        let info = loop {
            match self.spawn(
                default_profile_for(platform, pwsh_available),
                cwd.to_string_lossy().into_owned(),
                request.title.clone(),
            ) {
                Ok(info) => break info,
                Err(error @ PtyError::SpawnFailed(_))
                    if platform == ShellHostPlatform::Windows && pwsh_available =>
                {
                    pwsh_available = false;
                    tracing::info!(target: "coterm::remote", %error, "PowerShell 7 could not start; using Windows PowerShell");
                }
                Err(error) => return Err(error),
            }
        };
        if info.cols != request.cols || info.rows != request.rows {
            self.manager.resize(&info.id, request.cols, request.rows)?;
        }
        let pty_state = self
            .manager
            .get_pty_state(&info.id)
            .unwrap_or(PtyState::Running);
        let screen_rule_id = self.manager.get_screen_rule_id(&info.id);
        let remote = RemoteTerminalInfo {
            id: info.id,
            title: info.title,
            cols: request.cols,
            rows: request.rows,
            alive: true,
            exit_code: None,
            created_at: info.started_at,
            cwd: info.cwd,
            profile: info.profile,
            agent_profile: info.agent_profile,
            pty_state,
            screen_rule_id,
            desktop: false,
        };
        lock(&self.terminals).insert(
            remote.id.clone(),
            Arc::new(RemoteTerminal::new(remote.clone())),
        );
        Ok(remote)
    }

    fn spawn(
        &self,
        profile: ShellProfile,
        cwd: String,
        title: Option<String>,
    ) -> Result<coterm_contracts::dto::TerminalInfo, PtyError> {
        let mut prepared_terminal_id = None;
        let result = self.manager.create_with_spawn_identity(
            TerminalCreateInput {
                project_id: "remote".to_owned(),
                profile,
                cwd,
                title,
                ..TerminalCreateInput::default()
            },
            |terminal_id| {
                prepared_terminal_id = Some(terminal_id.to_owned());
                lock(&self.daemon_terminal_ids).insert(terminal_id.to_owned());
                let mut environment = BTreeMap::from_iter([
                    ("COTERM_TERMINAL_ID".to_owned(), terminal_id.to_owned()),
                    (
                        "COTERM_MAIL_TOKEN".to_owned(),
                        self.mail.on_spawn(terminal_id),
                    ),
                    ("COTERM_MAIL_URL".to_owned(), self.mail_url.clone()),
                ]);
                if let Some(directory) = self.launcher_dir.as_deref() {
                    match prepend_launcher_dir(directory, std::env::var("PATH").ok().as_deref()) {
                        Ok(path) => {
                            environment.insert("PATH".to_owned(), path);
                        }
                        Err(error) => {
                            tracing::warn!(
                                target = "coterm::remote",
                                %error,
                                "Remote cot launcher could not join child PATH"
                            );
                        }
                    }
                }
                (environment, None)
            },
        );
        if result.is_err()
            && let Some(terminal_id) = prepared_terminal_id
        {
            lock(&self.daemon_terminal_ids).remove(&terminal_id);
            self.mail.on_exit(&terminal_id);
        }
        result
    }

    fn get(&self, terminal_id: &str) -> Option<Arc<RemoteTerminal>> {
        if let Some(terminal) = lock(&self.terminals).get(terminal_id).cloned() {
            return Some(terminal);
        }
        if self.owns_manager || lock(&self.daemon_terminal_ids).contains(terminal_id) {
            return None;
        }
        let info = self.manager.get(terminal_id)?;
        // Use the same flushed recovery snapshots as phone/browser mirroring;
        // output produced before sharing started is therefore preserved too.
        let snapshot = self
            .manager
            .snapshots(&info.project_id)
            .into_iter()
            .find(|snapshot| snapshot.info.id == terminal_id)?;
        let terminal = Arc::new(RemoteTerminal::from_desktop(snapshot));
        {
            let mut state = lock(&terminal.state);
            state.info.pty_state = self
                .manager
                .get_pty_state(terminal_id)
                .unwrap_or(PtyState::Running);
            state.info.screen_rule_id = self.manager.get_screen_rule_id(terminal_id);
        }
        let mut terminals = lock(&self.terminals);
        Some(
            terminals
                .entry(terminal_id.to_owned())
                .or_insert(terminal)
                .clone(),
        )
    }

    fn write_input(&self, terminal_id: &str, data: &str) -> Result<(), PtyError> {
        self.manager.write(terminal_id, data)
    }

    fn write_agent_mail(&self, terminal_id: &str, data: &str) -> Result<(), PtyError> {
        // Only a typed mailbox frame may grant the reply capability. An identical
        // pasted line sent as ordinary terminal input must remain human input.
        if self
            .mail
            .permit_inbound_delivery(terminal_id, data)
            .is_none()
        {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "Invalid agent-mail delivery frame.",
            )));
        }
        self.manager.write_with_source(terminal_id, data, false)
    }

    fn authenticate_mail(&self, token: &str) -> Option<String> {
        self.mail.authenticate(token)
    }

    fn mail_who(&self, terminal_id: &str) -> Option<Vec<String>> {
        self.mail.allowed_handles(terminal_id)
    }

    fn relay_mail(
        &self,
        terminal_id: &str,
        target: &str,
        text: &str,
    ) -> Result<(), RemoteMailError> {
        let outbound = self.mail.send(terminal_id, target, text)?;
        let _ = self.events.send(RemoteEvent::AgentMail {
            terminal_id: outbound.terminal_id,
            to: outbound.to,
            text: outbound.text,
        });
        Ok(())
    }

    fn list(&self) -> Vec<RemoteTerminalInfo> {
        if !self.owns_manager {
            for info in self.manager.list() {
                self.get(&info.id);
            }
        }
        let mut terminals = lock(&self.terminals)
            .values()
            .map(|terminal| terminal.info())
            .collect::<Vec<_>>();
        terminals.sort_by(|left, right| left.created_at.cmp(&right.created_at));
        terminals
    }

    fn close(&self, terminal_id: &str) -> Result<(), PtyError> {
        let terminal = self.get(terminal_id).ok_or(PtyError::TerminalNotFound)?;
        if terminal.info().desktop {
            return Err(PtyError::Io(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "Desktop terminals cannot be closed remotely.",
            )));
        }
        if terminal.info().alive {
            match self.manager.kill(terminal_id) {
                Ok(()) | Err(PtyError::TerminalNotFound | PtyError::TerminalExited) => {}
                Err(error) => return Err(error),
            }
        }
        lock(&self.terminals).remove(terminal_id);
        lock(&self.daemon_terminal_ids).remove(terminal_id);
        self.mail.on_exit(terminal_id);
        let _ = self.events.send(RemoteEvent::Exit {
            terminal_id: terminal_id.to_owned(),
            exit_code: terminal.info().exit_code.unwrap_or(0),
        });
        Ok(())
    }

    fn subscribe(&self) -> broadcast::Receiver<RemoteEvent> {
        self.events.subscribe()
    }

    fn shutdown(&self) {
        if self.shutdown_complete.swap(true, Ordering::SeqCst) {
            return;
        }
        self.stopped.store(true, Ordering::SeqCst);
        if self.owns_manager {
            self.manager.dispose();
        }
        if let Some(forwarder) = lock(&self.forwarder).take() {
            let _ = forwarder.join();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ShellHostPlatform {
    Windows,
    Unix,
}

fn default_profile_for(platform: ShellHostPlatform, pwsh_available: bool) -> ShellProfile {
    match platform {
        ShellHostPlatform::Windows if pwsh_available => ShellProfile::Pwsh,
        ShellHostPlatform::Windows => ShellProfile::Powershell,
        // Bash here means "the user's login shell" to coterm-terminal: it
        // resolves $SHELL/passwd and supplies login-shell arguments.
        ShellHostPlatform::Unix => ShellProfile::Bash,
    }
}

fn default_working_directory() -> std::io::Result<PathBuf> {
    #[cfg(unix)]
    if let Some(home) = std::env::var_os("HOME") {
        return Ok(PathBuf::from(home));
    }
    #[cfg(windows)]
    if let Some(home) = std::env::var_os("USERPROFILE") {
        return Ok(PathBuf::from(home));
    }
    std::env::current_dir()
}

fn app_router(state: Arc<DaemonState>) -> Router {
    let device_api = Router::new()
        .route("/terminals", post(create_terminal).get(list_terminals))
        .route("/terminals/{id}", delete(close_terminal))
        .route("/terminals/{id}/stream", get(terminal_stream))
        .route("/devices/self/revoke", post(revoke_self))
        .layer(middleware::from_fn_with_state(
            Arc::clone(&state.pairing),
            require_device,
        ));
    let admin_api = Router::new()
        .route("/__admin/status", get(admin_status))
        .route("/__admin/pair", post(admin_pair))
        .route("/__admin/devices", get(admin_devices))
        .route("/__admin/devices/{id}", delete(admin_revoke))
        .route("/__admin/stop", post(admin_stop))
        .layer(middleware::from_fn_with_state(
            state.admin_secret.clone(),
            require_admin,
        ));
    Router::new()
        .route("/health", get(health))
        .route("/pair/redeem", post(redeem))
        .route("/api/v1/mail/{action}", post(remote_mail))
        .merge(device_api)
        .merge(admin_api)
        .layer(DefaultBodyLimit::max(64 * 1024))
        .with_state(state)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    ok: bool,
    version: &'static str,
    daemon_id: String,
}

async fn health(State(state): State<Arc<DaemonState>>) -> Json<HealthResponse> {
    Json(HealthResponse {
        ok: true,
        version: env!("CARGO_PKG_VERSION"),
        daemon_id: state.daemon_id.clone(),
    })
}

#[derive(Clone)]
struct AuthenticatedDevice {
    id: String,
    token: String,
}

async fn require_device(
    State(pairing): State<Arc<PairingService>>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let Some(token) = bearer_token(request.headers()).map(str::to_owned) else {
        return ApiError::unauthorized().into_response();
    };
    match pairing.authenticate(&token) {
        Ok(device) => {
            let mut request = request;
            request.extensions_mut().insert(AuthenticatedDevice {
                id: device.id,
                token,
            });
            next.run(request).await
        }
        Err(PairingError::Io(_) | PairingError::Store(_)) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Pairing store unavailable.",
        )
        .into_response(),
        Err(_) => ApiError::unauthorized().into_response(),
    }
}

async fn require_admin(
    State(expected): State<String>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let mut values = request.headers().get_all(ADMIN_SECRET_HEADER).iter();
    let valid = values
        .next()
        .and_then(|value| value.to_str().ok())
        .is_some_and(|candidate| {
            values.next().is_none()
                && bool::from(
                    Sha256::digest(candidate.as_bytes())
                        .as_slice()
                        .ct_eq(Sha256::digest(expected.as_bytes()).as_slice()),
                )
        });
    if !valid {
        return ApiError::new(StatusCode::UNAUTHORIZED, "Invalid admin secret.").into_response();
    }
    next.run(request).await
}

async fn remote_mail(
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(source): ConnectInfo<SocketAddr>,
    AxumPath(action): AxumPath<String>,
    headers: HeaderMap,
    body: Result<Json<serde_json::Value>, JsonRejection>,
) -> Response {
    if !source.ip().is_loopback() {
        return mail_response(StatusCode::FORBIDDEN, "Remote mail is loopback-only.");
    }
    let Some(terminal_id) =
        bearer_token(&headers).and_then(|token| state.terminals.authenticate_mail(token))
    else {
        return mail_response(StatusCode::UNAUTHORIZED, "Invalid pane token.");
    };
    if action != "who" && action != "send" {
        return mail_response(
            StatusCode::BAD_REQUEST,
            "Remote panes are reply-only: cot read, name, and --wait are unavailable.",
        );
    }
    if action == "who" {
        let handles = state.terminals.mail_who(&terminal_id).unwrap_or_default();
        let body = if handles.is_empty() {
            "No home handle has messaged this pane yet.".to_owned()
        } else {
            handles.join("\n")
        };
        return mail_response(StatusCode::OK, &body);
    }
    let Ok(Json(body)) = body else {
        return mail_response(StatusCode::BAD_REQUEST, "Expected JSON body {to, text}.");
    };
    let (Some(target), Some(text)) = (
        body.get("to").and_then(serde_json::Value::as_str),
        body.get("text").and_then(serde_json::Value::as_str),
    ) else {
        return mail_response(StatusCode::BAD_REQUEST, "Expected JSON body {to, text}.");
    };
    match state.terminals.relay_mail(&terminal_id, target, text) {
        Ok(()) => mail_response(
            StatusCode::OK,
            &format!(
                "sent -> @{}",
                target.trim().trim_start_matches('@').to_lowercase()
            ),
        ),
        Err(RemoteMailError::ReplyNotAllowed) => mail_response(
            StatusCode::FORBIDDEN,
            "Remote panes are reply-only: that home handle has not messaged this pane (run: cot who).",
        ),
        Err(RemoteMailError::RateLimited) => mail_response(
            StatusCode::TOO_MANY_REQUESTS,
            "Rate limit (10/min), slow down.",
        ),
        Err(RemoteMailError::EmptyMessage) => {
            mail_response(StatusCode::BAD_REQUEST, "Empty message.")
        }
        Err(RemoteMailError::Unauthorized) => {
            mail_response(StatusCode::UNAUTHORIZED, "Invalid pane token.")
        }
    }
}

fn mail_response(status: StatusCode, text: &str) -> Response {
    let mut response = Response::new(Body::from(format!("{text}\n")));
    *response.status_mut() = status;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        header::HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    response
}

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let mut values = headers.get_all(header::AUTHORIZATION).iter();
    let value = values.next()?.to_str().ok()?;
    if values.next().is_some() {
        return None;
    }
    let token = value.strip_prefix("Bearer ")?;
    (!token.is_empty()).then_some(token)
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct RedeemRequest {
    #[serde(default)]
    secret: Option<String>,
    #[serde(default)]
    code: Option<String>,
    device_name: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RedeemResponse {
    device_id: String,
    token: String,
}

async fn redeem(
    State(state): State<Arc<DaemonState>>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    payload: Result<Json<RedeemRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<RedeemResponse>), ApiError> {
    let Json(request) = payload.map_err(json_error)?;
    let source = peer.ip().to_string();
    if !state.redeem_limiter.check(peer.ip(), Instant::now()) {
        return Err(ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many redemption requests.",
        ));
    }
    let result = match (request.secret, request.code) {
        (Some(secret), None) => state
            .pairing
            .redeem_by_secret(&secret, &request.device_name),
        (None, Some(code)) => state
            .pairing
            .redeem_by_code(&code, &request.device_name, &source),
        _ => {
            return Err(ApiError::new(
                StatusCode::BAD_REQUEST,
                "Provide exactly one of secret or code.",
            ));
        }
    };
    let issued = result.map_err(pairing_api_error)?;
    Ok((
        StatusCode::CREATED,
        Json(RedeemResponse {
            device_id: issued.device.id,
            token: issued.token,
        }),
    ))
}

fn pairing_api_error(error: PairingError) -> ApiError {
    match error {
        PairingError::LockedOut { retry_after } => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            format!("Too many failed attempts; retry after {retry_after} seconds."),
        ),
        PairingError::Expired => ApiError::new(StatusCode::GONE, "The pairing offer has expired."),
        PairingError::InvalidDeviceName => ApiError::new(
            StatusCode::BAD_REQUEST,
            "Device name must contain 1-100 characters.",
        ),
        PairingError::Io(_) | PairingError::Store(_) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Pairing store unavailable.",
        ),
        PairingError::NoOffer | PairingError::InvalidSecret | PairingError::InvalidCode => {
            ApiError::new(StatusCode::UNAUTHORIZED, "Pairing redemption failed.")
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct CreateTerminalRequest {
    #[serde(default = "default_cols")]
    cols: u16,
    #[serde(default = "default_rows")]
    rows: u16,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

const fn default_cols() -> u16 {
    120
}

const fn default_rows() -> u16 {
    32
}

async fn create_terminal(
    State(state): State<Arc<DaemonState>>,
    payload: Result<Json<CreateTerminalRequest>, JsonRejection>,
) -> Result<(StatusCode, Json<RemoteTerminalInfo>), ApiError> {
    let Json(request) = payload.map_err(json_error)?;
    if !valid_dimensions(request.cols, request.rows) {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Terminal dimensions must be within 1-1000.",
        ));
    }
    if request
        .title
        .as_deref()
        .is_some_and(|title| title.chars().count() > 200 || title.chars().any(char::is_control))
    {
        return Err(ApiError::new(
            StatusCode::BAD_REQUEST,
            "Terminal title is invalid.",
        ));
    }
    let info = state.terminals.create(request).map_err(pty_api_error)?;
    Ok((StatusCode::CREATED, Json(info)))
}

async fn list_terminals(State(state): State<Arc<DaemonState>>) -> Json<Vec<RemoteTerminalInfo>> {
    Json(state.terminals.list())
}

async fn close_terminal(
    State(state): State<Arc<DaemonState>>,
    AxumPath(id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    let terminal = state
        .terminals
        .get(&id)
        .ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Terminal not found."))?;
    if terminal.info().desktop {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "Desktop terminals can only be detached, never closed remotely.",
        ));
    }
    state.terminals.close(&id).map_err(pty_api_error)?;
    Ok(StatusCode::NO_CONTENT)
}

async fn revoke_self(
    State(state): State<Arc<DaemonState>>,
    Extension(device): Extension<AuthenticatedDevice>,
) -> Result<StatusCode, ApiError> {
    state
        .revoke_device(&device.id)
        .map_err(pairing_store_api_error)?;
    Ok(StatusCode::NO_CONTENT)
}

fn pairing_store_api_error(error: PairingError) -> ApiError {
    match error {
        PairingError::Io(_) | PairingError::Store(_) => ApiError::new(
            StatusCode::SERVICE_UNAVAILABLE,
            "Pairing store unavailable.",
        ),
        _ => ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Device operation failed.",
        ),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminStatusResponse {
    ok: bool,
    pid: u32,
    port: u16,
    daemon_id: String,
    reverse_tunnel: Option<ReverseTunnelSnapshot>,
}

async fn admin_status(State(state): State<Arc<DaemonState>>) -> Json<AdminStatusResponse> {
    let reverse_tunnel = lock(&state.reverse_tunnel)
        .as_ref()
        .map(|status| status.snapshot());
    Json(AdminStatusResponse {
        ok: true,
        pid: std::process::id(),
        port: state.port,
        daemon_id: state.daemon_id.clone(),
        reverse_tunnel,
    })
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminPairResponse {
    code: String,
    expires_at: i64,
}

async fn admin_pair(State(state): State<Arc<DaemonState>>) -> Json<AdminPairResponse> {
    let offer = state.pairing.issue();
    Json(AdminPairResponse {
        code: offer.code,
        expires_at: offer.expires_at,
    })
}

async fn admin_devices(State(state): State<Arc<DaemonState>>) -> Json<Vec<DeviceInfo>> {
    Json(state.pairing.list_devices())
}

async fn admin_revoke(
    State(state): State<Arc<DaemonState>>,
    AxumPath(device_id): AxumPath<String>,
) -> Result<StatusCode, ApiError> {
    if state
        .revoke_device(&device_id)
        .map_err(pairing_store_api_error)?
    {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(ApiError::new(StatusCode::NOT_FOUND, "Device not found."))
    }
}

async fn admin_stop(State(state): State<Arc<DaemonState>>) -> StatusCode {
    let _ = state.shutdown.send(true);
    StatusCode::NO_CONTENT
}

async fn terminal_stream(
    State(state): State<Arc<DaemonState>>,
    Extension(device): Extension<AuthenticatedDevice>,
    AxumPath(id): AxumPath<String>,
    upgrade: WebSocketUpgrade,
) -> Result<Response, ApiError> {
    if state.terminals.get(&id).is_none() {
        return Err(ApiError::new(StatusCode::NOT_FOUND, "Terminal not found."));
    }
    Ok(upgrade
        .max_message_size(MAX_WS_BYTES)
        .max_frame_size(MAX_WS_BYTES)
        .on_upgrade(move |socket| terminal_socket(socket, state, id, device)))
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "camelCase", deny_unknown_fields)]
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

#[derive(Clone, Debug, Serialize)]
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
        exit_code: i32,
    },
    Error {
        message: String,
    },
    AgentMail {
        to: String,
        text: String,
    },
}

#[derive(Debug)]
enum Outbound {
    Frame(ServerFrame),
    Ping,
    Pong(Vec<u8>),
}

struct SocketOutbox {
    capacity: usize,
    state: Mutex<SocketOutboxState>,
    notify: Notify,
}

#[derive(Default)]
struct SocketOutboxState {
    queue: VecDeque<Outbound>,
    close_code: Option<u16>,
}

enum NextOutbound {
    Message(Outbound),
    Close(u16),
}

impl SocketOutbox {
    fn new(capacity: usize) -> Self {
        Self {
            capacity,
            state: Mutex::new(SocketOutboxState::default()),
            notify: Notify::new(),
        }
    }

    fn push(&self, message: Outbound) -> bool {
        let mut state = lock(&self.state);
        if state.close_code.is_some() || state.queue.len() >= self.capacity {
            return false;
        }
        state.queue.push_back(message);
        drop(state);
        self.notify.notify_one();
        true
    }

    fn resync(&self, snapshot: ServerFrame) {
        let mut state = lock(&self.state);
        if state.close_code.is_some() {
            return;
        }
        state.queue.clear();
        state.queue.push_back(Outbound::Frame(snapshot));
        drop(state);
        self.notify.notify_one();
    }

    fn finish(&self, code: u16, discard_output: bool) {
        let mut state = lock(&self.state);
        if state.close_code.is_some() {
            return;
        }
        if discard_output {
            state.queue.clear();
        }
        state.close_code = Some(code);
        drop(state);
        self.notify.notify_one();
    }

    async fn next(&self) -> NextOutbound {
        loop {
            let notified = self.notify.notified();
            {
                let mut state = lock(&self.state);
                if let Some(message) = state.queue.pop_front() {
                    return NextOutbound::Message(message);
                }
                if let Some(code) = state.close_code {
                    return NextOutbound::Close(code);
                }
            }
            notified.await;
        }
    }
}

#[derive(Clone)]
struct SocketRegistration {
    device_id: String,
    close: tokio::sync::mpsc::UnboundedSender<u16>,
}

#[derive(Default)]
struct SocketRegistry {
    next_id: AtomicU64,
    sockets: Mutex<HashMap<u64, SocketRegistration>>,
}

impl SocketRegistry {
    fn register(&self, device_id: String, close: tokio::sync::mpsc::UnboundedSender<u16>) -> u64 {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed) + 1;
        lock(&self.sockets).insert(id, SocketRegistration { device_id, close });
        id
    }

    fn unregister(&self, socket_id: u64) {
        lock(&self.sockets).remove(&socket_id);
    }

    fn close_device(&self, device_id: &str, code: u16) {
        for registration in lock(&self.sockets).values() {
            if registration.device_id == device_id {
                let _ = registration.close.send(code);
            }
        }
    }

    fn close_all(&self, code: u16) {
        for registration in lock(&self.sockets).values() {
            let _ = registration.close.send(code);
        }
    }
}

struct SocketRegistrationGuard<'a> {
    registry: &'a SocketRegistry,
    id: u64,
}

impl Drop for SocketRegistrationGuard<'_> {
    fn drop(&mut self) {
        self.registry.unregister(self.id);
    }
}

async fn terminal_socket(
    socket: WebSocket,
    state: Arc<DaemonState>,
    terminal_id: String,
    device: AuthenticatedDevice,
) {
    let Some(terminal) = state.terminals.get(&terminal_id) else {
        return;
    };
    let (mut sender, mut receiver) = socket.split();
    let outbox = Arc::new(SocketOutbox::new(state.terminals.socket_queue_capacity));
    let writer_outbox = Arc::clone(&outbox);
    let writer = tokio::spawn(async move {
        loop {
            match writer_outbox.next().await {
                NextOutbound::Message(Outbound::Frame(frame)) => {
                    let text = serde_json::to_string(&frame).expect("terminal frame serialization");
                    if sender.send(Message::Text(text.into())).await.is_err() {
                        break;
                    }
                }
                NextOutbound::Message(Outbound::Ping) => {
                    if sender.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
                NextOutbound::Message(Outbound::Pong(payload)) => {
                    if sender.send(Message::Pong(payload.into())).await.is_err() {
                        break;
                    }
                }
                NextOutbound::Close(code) => {
                    let reason = if code == 4_401 {
                        "device revoked"
                    } else {
                        "daemon shutting down"
                    };
                    let _ = sender
                        .send(Message::Close(Some(CloseFrame {
                            code,
                            reason: reason.into(),
                        })))
                        .await;
                    break;
                }
            }
        }
    });

    let mut events = state.terminals.subscribe();
    let (snapshot_seq, snapshot, alive, exit_code) = terminal.snapshot();
    outbox.resync(ServerFrame::Snapshot {
        data: snapshot,
        seq: snapshot_seq,
    });
    let current = terminal.info();
    outbox.push(Outbound::Frame(ServerFrame::State {
        state: current.pty_state,
        agent_profile: current.agent_profile,
        screen_rule_id: current.screen_rule_id,
    }));
    let mut baseline_seq = snapshot_seq;
    if !alive {
        let _ = outbox.push(Outbound::Frame(ServerFrame::Exit {
            exit_code: exit_code.unwrap_or(0),
        }));
        outbox.finish(1_000, false);
        writer.await.ok();
        return;
    }

    let (close_tx, mut close_rx) = tokio::sync::mpsc::unbounded_channel();
    let socket_id = state.sockets.register(device.id.clone(), close_tx);
    let _registration = SocketRegistrationGuard {
        registry: &state.sockets,
        id: socket_id,
    };
    if !state.pairing.validate_token(&device.token) {
        outbox.finish(4_401, true);
        writer.await.ok();
        return;
    }

    let mut heartbeat = tokio::time::interval(Duration::from_secs(15));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    heartbeat.tick().await;
    let mut graceful_exit = false;
    loop {
        tokio::select! {
            close = close_rx.recv() => {
                outbox.finish(close.unwrap_or(1_001), true);
                break;
            }
            incoming = receiver.next() => {
                let Some(Ok(message)) = incoming else { break; };
                if !state.pairing.validate_token(&device.token) {
                    outbox.finish(4_401, true);
                    break;
                }
                match message {
                    Message::Text(text) => {
                        let frame = match serde_json::from_str::<ClientFrame>(&text) {
                            Ok(frame) => frame,
                            Err(_) => {
                                if !push_or_resync(&outbox, &terminal, Outbound::Frame(ServerFrame::Error {
                                    message: "Invalid frame.".to_owned(),
                                }), &mut baseline_seq) {
                                    break;
                                }
                                continue;
                            }
                        };
                        let result = match frame {
                            ClientFrame::Input { data } => state.terminals.write_input(&terminal_id, &data),
                            ClientFrame::AgentMail { data } => state.terminals.write_agent_mail(&terminal_id, &data),
                            ClientFrame::Resize { cols, rows } if valid_dimensions(cols, rows) => {
                                // The work-machine desktop keeps sole PTY size
                                // authority. Home mirrors its reported geometry.
                                if terminal.info().desktop {
                                    Ok(())
                                } else {
                                    state.terminals.manager.resize(&terminal_id, cols, rows)
                                }
                            }
                            ClientFrame::Resize { .. } => {
                                if !push_or_resync(&outbox, &terminal, Outbound::Frame(ServerFrame::Error {
                                    message: "Terminal dimensions must be within 1-1000.".to_owned(),
                                }), &mut baseline_seq) {
                                    break;
                                }
                                continue;
                            }
                        };
                        if result.is_err()
                            && !push_or_resync(&outbox, &terminal, Outbound::Frame(ServerFrame::Error {
                                message: "Terminal operation failed.".to_owned(),
                            }), &mut baseline_seq)
                        {
                            break;
                        }
                    }
                    Message::Ping(payload) => {
                        if !push_or_resync(&outbox, &terminal, Outbound::Pong(payload.to_vec()), &mut baseline_seq) {
                            break;
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            event = events.recv() => {
                match event {
                    Ok(RemoteEvent::Output { terminal_id: id, data, seq }) if id == terminal_id => {
                        if seq <= baseline_seq {
                            continue;
                        }
                        baseline_seq = seq;
                        if !push_or_resync(&outbox, &terminal, Outbound::Frame(ServerFrame::Output { data, seq }), &mut baseline_seq) {
                            break;
                        }
                    }
                    Ok(RemoteEvent::State { terminal_id: id, state, agent_profile, screen_rule_id }) if id == terminal_id => {
                        if !outbox.push(Outbound::Frame(ServerFrame::State { state, agent_profile, screen_rule_id })) {
                            let (_, data, _, _) = terminal.snapshot();
                            outbox.resync(ServerFrame::Snapshot { data, seq: baseline_seq });
                            push_current_state(&outbox, &terminal);
                        }
                    }
                    Ok(RemoteEvent::AgentMail { terminal_id: id, to, text }) if id == terminal_id => {
                        if !outbox.push(Outbound::Frame(ServerFrame::AgentMail { to, text })) {
                            break;
                        }
                    }
                    Ok(RemoteEvent::Exit { terminal_id: id, exit_code }) if id == terminal_id => {
                        if !outbox.push(Outbound::Frame(ServerFrame::Exit { exit_code })) {
                            let (_, data, _, _) = terminal.snapshot();
                            outbox.resync(ServerFrame::Snapshot { data, seq: baseline_seq });
                            let _ = outbox.push(Outbound::Frame(ServerFrame::Exit { exit_code }));
                        }
                        outbox.finish(1_000, false);
                        graceful_exit = true;
                        break;
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let (seq, data, _, _) = terminal.snapshot();
                        baseline_seq = seq;
                        outbox.resync(ServerFrame::Snapshot { data, seq });
                        push_current_state(&outbox, &terminal);
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            _ = heartbeat.tick() => {
                if !state.pairing.validate_token(&device.token) {
                    outbox.finish(4_401, true);
                    break;
                }
                if !push_or_resync(&outbox, &terminal, Outbound::Ping, &mut baseline_seq) {
                    break;
                }
            }
        }
    }
    if !graceful_exit {
        outbox.finish(1_001, true);
    }
    writer.await.ok();
    _ = events;
}

fn push_or_resync(
    outbox: &SocketOutbox,
    terminal: &RemoteTerminal,
    message: Outbound,
    baseline_seq: &mut u64,
) -> bool {
    if outbox.push(message) {
        return true;
    }
    let (seq, data, alive, _) = terminal.snapshot();
    if !alive {
        return false;
    }
    *baseline_seq = seq;
    outbox.resync(ServerFrame::Snapshot { data, seq });
    push_current_state(outbox, terminal);
    true
}

fn push_current_state(outbox: &SocketOutbox, terminal: &RemoteTerminal) {
    let current = terminal.info();
    let _ = outbox.push(Outbound::Frame(ServerFrame::State {
        state: current.pty_state,
        agent_profile: current.agent_profile,
        screen_rule_id: current.screen_rule_id,
    }));
}

const fn valid_dimensions(cols: u16, rows: u16) -> bool {
    cols > 0 && rows > 0 && cols <= 1_000 && rows <= 1_000
}

fn json_error(error: JsonRejection) -> ApiError {
    ApiError::new(StatusCode::BAD_REQUEST, error.body_text())
}

fn pty_api_error(error: PtyError) -> ApiError {
    match error {
        PtyError::TerminalNotFound | PtyError::TerminalExited => {
            ApiError::new(StatusCode::NOT_FOUND, "Terminal not found.")
        }
        PtyError::ShellUnavailable(_) | PtyError::Io(_) => {
            ApiError::new(StatusCode::BAD_REQUEST, "Terminal input is invalid.")
        }
        _ => {
            tracing::warn!(target: "coterm::remote", %error, "Remote terminal operation failed");
            ApiError::new(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Terminal operation failed.",
            )
        }
    }
}

struct ApiError {
    status: StatusCode,
    message: String,
}

impl ApiError {
    fn new(status: StatusCode, message: impl Into<String>) -> Self {
        Self {
            status,
            message: message.into(),
        }
    }

    fn unauthorized() -> Self {
        Self::new(StatusCode::UNAUTHORIZED, "Invalid device token.")
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(serde_json::json!({ "error": self.message })),
        )
            .into_response()
    }
}

fn random_hex(byte_count: usize) -> String {
    let mut bytes = vec![0_u8; byte_count];
    OsRng.fill_bytes(&mut bytes);
    hex::encode(bytes)
}

fn random_uuid() -> String {
    let mut bytes = [0_u8; 16];
    OsRng.fill_bytes(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex = hex::encode(bytes);
    format!(
        "{}-{}-{}-{}-{}",
        &hex[0..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..32]
    )
}

fn is_uuid(value: &str) -> bool {
    value.len() == 36
        && value.char_indices().all(|(index, character)| match index {
            8 | 13 | 18 | 23 => character == '-',
            _ => character.is_ascii_hexdigit(),
        })
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_mail_wire_contract_uses_agent_mail_tag() {
        let frame = ServerFrame::AgentMail {
            to: "home-1".to_owned(),
            text: "reply".to_owned(),
        };
        assert_eq!(
            serde_json::to_value(frame).unwrap(),
            serde_json::json!({"type":"agentMail","to":"home-1","text":"reply"})
        );
    }

    #[test]
    fn default_binds_loopback_in_allowed_range() {
        let config = DaemonConfig::default();
        assert_eq!(config.host, IpAddr::V4(Ipv4Addr::LOCALHOST));
        assert_eq!(config.port, DEFAULT_PORT);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn invalid_reserved_and_non_loopback_ports_are_rejected() {
        for port in [1, MIN_PORT - 1, MAX_PORT + 1, u16::MAX] {
            let config = DaemonConfig {
                port,
                ..DaemonConfig::default()
            };
            assert!(matches!(
                config.validate(),
                Err(DaemonError::InvalidPort(value)) if value == port
            ));
        }
        for port in RESERVED_PORTS {
            assert!(matches!(
                DaemonConfig {
                    port,
                    ..DaemonConfig::default()
                }
                .validate(),
                Err(DaemonError::ReservedPort(value)) if value == port
            ));
        }
        assert!(
            DaemonConfig {
                port: 0,
                ..DaemonConfig::default()
            }
            .validate()
            .is_ok()
        );
        assert!(matches!(
            DaemonConfig {
                host: IpAddr::V4(Ipv4Addr::UNSPECIFIED),
                ..DaemonConfig::default()
            }
            .validate(),
            Err(DaemonError::InvalidHost(_))
        ));
    }

    #[test]
    fn redemption_http_limit_is_per_source_and_expires() {
        let limiter = RedeemRateLimiter::default();
        let now = Instant::now();
        let source = IpAddr::V4(Ipv4Addr::LOCALHOST);
        for _ in 0..REDEEM_REQUEST_LIMIT {
            assert!(limiter.check(source, now));
        }
        assert!(!limiter.check(source, now));
        let other = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
        assert!(limiter.check(other, now));
        assert!(limiter.check(source, now + REDEEM_REQUEST_WINDOW));
    }

    #[test]
    fn bearer_parser_rejects_duplicate_or_malformed_credentials() {
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Bearer token".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("token"));
        headers.append(header::AUTHORIZATION, "Bearer other".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
        let mut headers = HeaderMap::new();
        headers.insert(header::AUTHORIZATION, "Basic token".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
    }

    #[test]
    fn generated_daemon_ids_are_uuid_v4() {
        let id = random_uuid();
        assert!(is_uuid(&id));
        assert_eq!(&id[14..15], "4");
        assert!(matches!(&id[19..20], "8" | "9" | "a" | "b"));
    }

    #[tokio::test]
    async fn slow_consumer_drops_queued_output_for_fresh_snapshot() {
        let outbox = SocketOutbox::new(1);
        assert!(outbox.push(Outbound::Frame(ServerFrame::Output {
            data: "old".to_owned(),
            seq: 2,
        })));
        // No consumer drains this socket. A second output must not queue up.
        assert!(!outbox.push(Outbound::Frame(ServerFrame::Output {
            data: "discarded".to_owned(),
            seq: 3,
        })));
        outbox.resync(ServerFrame::Snapshot {
            data: "fresh screen".to_owned(),
            seq: 4,
        });
        let NextOutbound::Message(Outbound::Frame(ServerFrame::Snapshot { data, seq })) =
            outbox.next().await
        else {
            panic!("expected a fresh snapshot");
        };
        assert_eq!(data, "fresh screen");
        assert_eq!(seq, 4);
        assert!(lock(&outbox.state).queue.is_empty());
    }

    #[test]
    fn default_shell_choice_prefers_pwsh_then_windows_powershell() {
        assert_eq!(
            default_profile_for(ShellHostPlatform::Windows, true),
            ShellProfile::Pwsh
        );
        assert_eq!(
            default_profile_for(ShellHostPlatform::Windows, false),
            ShellProfile::Powershell
        );
        for pwsh_available in [false, true] {
            assert_eq!(
                default_profile_for(ShellHostPlatform::Unix, pwsh_available),
                ShellProfile::Bash
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn default_shell_uses_coterm_login_shell_resolution() {
        use coterm_terminal::{ShellKind, resolve_shell};
        use std::collections::BTreeMap;
        let environment = BTreeMap::new();
        let resolution = resolve_shell(
            default_profile_for(ShellHostPlatform::Unix, false),
            &environment,
        )
        .unwrap();
        assert!(matches!(
            resolution.kind,
            ShellKind::Bash | ShellKind::Zsh | ShellKind::Fish | ShellKind::Login
        ));
        assert!(resolution.args.iter().any(|argument| argument == "-l"));
        if let Ok(shell) = std::env::var("SHELL") {
            assert_eq!(resolution.executable, shell);
        }
    }
}
