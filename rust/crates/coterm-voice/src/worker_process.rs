//! Optional live-voice process ownership and runtime health.
//!
//! The Rust host uses one JSON object per stdin/stdout line instead of Node's
//! object IPC. This is transport version 1: no audio bytes cross the channel.
//! Every valid event is forwarded, including events received before ready.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use async_trait::async_trait;
use coterm_security::{NoConsoleWindow, sanitized_child_environment};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{Duration, timeout};

use crate::worker_protocol::{
    HealthState, LiveVoiceWorkerCommand, LiveVoiceWorkerEvent, parse_worker_event,
    serialize_worker_command,
};

pub const LIVEKIT_WORKER_STARTUP_TIMEOUT: Duration = Duration::from_secs(20);
pub const LIVEKIT_WORKER_STOP_TIMEOUT: Duration = Duration::from_secs(3);
pub const LIVE_VOICE_NDJSON_PROTOCOL_VERSION: u32 = 1;
pub const LIVE_VOICE_NDJSON_MAX_LINE_BYTES: usize = 256 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerPhase {
    Starting,
    Ready,
    Exited,
}

#[derive(Clone)]
pub struct LivekitWorkerProcessConfig {
    pub node_executable: PathBuf,
    pub worker_entry_path: PathBuf,
    /// Secret-bearing per-child values. The custom Debug implementation never prints them.
    pub env: BTreeMap<String, String>,
    pub startup_timeout: Duration,
    pub stop_timeout: Duration,
}

impl LivekitWorkerProcessConfig {
    pub fn new(worker_entry_path: impl Into<PathBuf>) -> Self {
        Self {
            node_executable: PathBuf::from("node"),
            worker_entry_path: worker_entry_path.into(),
            env: BTreeMap::new(),
            startup_timeout: LIVEKIT_WORKER_STARTUP_TIMEOUT,
            stop_timeout: LIVEKIT_WORKER_STOP_TIMEOUT,
        }
    }
}

impl fmt::Debug for LivekitWorkerProcessConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LivekitWorkerProcessConfig")
            .field("node_executable", &self.node_executable)
            .field("worker_entry_path", &self.worker_entry_path)
            .field("env", &"[redacted]")
            .field("startup_timeout", &self.startup_timeout)
            .field("stop_timeout", &self.stop_timeout)
            .finish()
    }
}

type EventSink = Arc<dyn Fn(LiveVoiceWorkerEvent) + Send + Sync>;
pub type LiveVoiceExitListener = Arc<dyn Fn(String) + Send + Sync>;

#[derive(Default)]
struct WorkerOwner {
    running: Option<Arc<RunningWorker>>,
    exit_listeners: BTreeMap<u64, LiveVoiceExitListener>,
    next_listener_id: u64,
}

struct RunningWorker {
    child: AsyncMutex<Child>,
    stdin: AsyncMutex<ChildStdin>,
    phase: Mutex<WorkerPhase>,
    changes: watch::Sender<WorkerPhase>,
    healthy: AtomicBool,
    exited: AtomicBool,
    stopping: AtomicBool,
    stop_timeout: Duration,
}

impl RunningWorker {
    fn phase(&self) -> WorkerPhase {
        *lock(&self.phase)
    }

    fn set_phase(&self, phase: WorkerPhase) {
        *lock(&self.phase) = phase;
        let _ = self.changes.send(phase);
    }

    fn mark_exited(&self, owner: &Arc<Mutex<WorkerOwner>>) {
        if self.exited.swap(true, Ordering::SeqCst) {
            return;
        }
        self.healthy.store(false, Ordering::SeqCst);
        let notify = self.phase() == WorkerPhase::Ready && !self.stopping.load(Ordering::SeqCst);
        self.set_phase(WorkerPhase::Exited);
        if notify {
            for listener in lock(owner).exit_listeners.values() {
                listener("Live Voice worker ended.".to_owned());
            }
        }
    }
}

pub struct LivekitWorkerProcess {
    config: LivekitWorkerProcessConfig,
    on_event: EventSink,
    owner: Arc<Mutex<WorkerOwner>>,
    lifecycle: AsyncMutex<()>,
}

impl LivekitWorkerProcess {
    pub fn new(
        config: LivekitWorkerProcessConfig,
        on_event: impl Fn(LiveVoiceWorkerEvent) + Send + Sync + 'static,
    ) -> Self {
        Self {
            config,
            on_event: Arc::new(on_event),
            owner: Arc::new(Mutex::new(WorkerOwner::default())),
            lifecycle: AsyncMutex::new(()),
        }
    }

    pub fn on_exit(&self, listener: impl Fn(String) + Send + Sync + 'static) -> u64 {
        let mut owner = lock(&self.owner);
        let id = owner.next_listener_id;
        owner.next_listener_id = owner.next_listener_id.saturating_add(1);
        owner.exit_listeners.insert(id, Arc::new(listener));
        id
    }

    pub fn remove_exit_listener(&self, id: u64) {
        lock(&self.owner).exit_listeners.remove(&id);
    }

    pub fn health(&self) -> bool {
        lock(&self.owner).running.as_ref().is_some_and(|running| {
            running.phase() == WorkerPhase::Ready
                && running.healthy.load(Ordering::SeqCst)
                && !running.exited.load(Ordering::SeqCst)
        })
    }

    pub async fn start(&self) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().await;
        if lock(&self.owner).running.is_some() {
            return Ok(());
        }

        let mut command = Command::new(&self.config.node_executable).no_console_window();
        command
            .arg(&self.config.worker_entry_path)
            .env_clear()
            .envs(sanitized_child_environment(std::env::vars()))
            .env("ELECTRON_RUN_AS_NODE", "1")
            .env("COTERM_LIVE_VOICE_NDJSON_VERSION", "1")
            .envs(&self.config.env)
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);

        let mut child = command
            .spawn()
            .map_err(|_| "Live Voice worker failed to start.".to_owned())?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err("Live Voice worker stdin is unavailable.".to_owned());
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.start_kill();
            let _ = child.wait().await;
            return Err("Live Voice worker stdout is unavailable.".to_owned());
        };
        let (changes, mut changed) = watch::channel(WorkerPhase::Starting);
        let running = Arc::new(RunningWorker {
            child: AsyncMutex::new(child),
            stdin: AsyncMutex::new(stdin),
            phase: Mutex::new(WorkerPhase::Starting),
            changes,
            healthy: AtomicBool::new(false),
            exited: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            stop_timeout: self.config.stop_timeout,
        });
        lock(&self.owner).running = Some(Arc::clone(&running));
        tokio::spawn(read_worker_stdout(
            stdout,
            Arc::clone(&running),
            Arc::clone(&self.owner),
            Arc::clone(&self.on_event),
        ));

        let outcome = timeout(self.config.startup_timeout, async {
            loop {
                match running.phase() {
                    WorkerPhase::Ready => return Ok(()),
                    WorkerPhase::Exited => {
                        return Err("Live Voice worker exited after fork.".to_owned());
                    }
                    WorkerPhase::Starting => {}
                }
                if changed.changed().await.is_err() {
                    return Err("Live Voice worker exited after fork.".to_owned());
                }
            }
        })
        .await;
        match outcome {
            Ok(Ok(())) => Ok(()),
            Ok(Err(reason)) => {
                self.stop_running(&running).await;
                Err(reason)
            }
            Err(_) => {
                self.stop_running(&running).await;
                Err(format!(
                    "Live Voice worker failed to report ready within {} ms.",
                    self.config.startup_timeout.as_millis()
                ))
            }
        }
    }

    pub async fn send(&self, command: LiveVoiceWorkerCommand) -> bool {
        let running = lock(&self.owner).running.clone();
        let Some(running) = running else {
            return false;
        };
        if running.exited.load(Ordering::SeqCst) || running.stopping.load(Ordering::SeqCst) {
            return false;
        }
        send_to_worker(&running, command).await
    }

    pub async fn stop(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        let running = lock(&self.owner).running.take();
        if let Some(running) = running {
            self.stop_running(&running).await;
        }
    }

    async fn stop_running(&self, running: &Arc<RunningWorker>) {
        if lock(&self.owner)
            .running
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, running))
        {
            lock(&self.owner).running = None;
        }
        running.stopping.store(true, Ordering::SeqCst);
        running.healthy.store(false, Ordering::SeqCst);
        if !running.exited.load(Ordering::SeqCst) {
            let _ = timeout(running.stop_timeout, async {
                let _ = send_to_worker(running, LiveVoiceWorkerCommand::Shutdown).await;
                let mut changed = running.changes.subscribe();
                while running.phase() != WorkerPhase::Exited && changed.changed().await.is_ok() {}
            })
            .await;
        }
        {
            let mut child = running.child.lock().await;
            if !running.exited.load(Ordering::SeqCst) {
                let _ = child.start_kill();
            }
            let _ = timeout(running.stop_timeout, child.wait()).await;
        }
        running.mark_exited(&self.owner);
    }
}

impl Drop for LivekitWorkerProcess {
    fn drop(&mut self) {
        let running = lock(&self.owner).running.take();
        if let Some(running) = running {
            running.stopping.store(true, Ordering::SeqCst);
            if let Ok(mut child) = running.child.try_lock() {
                let _ = child.start_kill();
            }
        }
    }
}

#[async_trait]
pub trait LiveVoiceManagedProcess: Send + Sync {
    async fn start(&self) -> Result<(), String>;
    async fn stop(&self);
    async fn health(&self) -> bool;
    fn on_exit(&self, listener: LiveVoiceExitListener) -> Option<u64> {
        let _ = listener;
        None
    }
    fn remove_exit_listener(&self, _id: u64) {}
}

#[async_trait]
impl LiveVoiceManagedProcess for LivekitWorkerProcess {
    async fn start(&self) -> Result<(), String> {
        Self::start(self).await
    }

    async fn stop(&self) {
        Self::stop(self).await;
    }

    async fn health(&self) -> bool {
        Self::health(self)
    }

    fn on_exit(&self, listener: LiveVoiceExitListener) -> Option<u64> {
        Some(Self::on_exit(self, move |reason| listener(reason)))
    }

    fn remove_exit_listener(&self, id: u64) {
        Self::remove_exit_listener(self, id);
    }
}

async fn read_worker_stdout(
    stdout: tokio::process::ChildStdout,
    running: Arc<RunningWorker>,
    owner: Arc<Mutex<WorkerOwner>>,
    on_event: EventSink,
) {
    let mut reader = BufReader::new(stdout);
    let mut discarding_oversized_line = false;
    loop {
        let mut bytes = Vec::new();
        let read = (&mut reader)
            .take((LIVE_VOICE_NDJSON_MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .await;
        match read {
            Ok(0) | Err(_) => break,
            Ok(_) => {
                if bytes.len() > LIVE_VOICE_NDJSON_MAX_LINE_BYTES {
                    discarding_oversized_line = !bytes.ends_with(b"\n");
                    continue;
                }
                if discarding_oversized_line {
                    discarding_oversized_line = !bytes.ends_with(b"\n");
                    continue;
                }
                let Ok(raw) = serde_json::from_slice::<Value>(&bytes) else {
                    continue;
                };
                let Ok(event) = parse_worker_event(&raw) else {
                    continue;
                };
                if let LiveVoiceWorkerEvent::Health { state, .. } = &event {
                    running.healthy.store(
                        *state == HealthState::Ready && !running.exited.load(Ordering::SeqCst),
                        Ordering::SeqCst,
                    );
                }
                on_event(event.clone());
                if matches!(&event, LiveVoiceWorkerEvent::Health { state, .. } if *state == HealthState::Ready)
                    && running.phase() == WorkerPhase::Starting
                {
                    running.set_phase(WorkerPhase::Ready);
                }
            }
        }
    }
    running.mark_exited(&owner);
}

async fn send_to_worker(running: &RunningWorker, command: LiveVoiceWorkerCommand) -> bool {
    let Ok(mut line) = serialize_worker_command(&command) else {
        return false;
    };
    line.push('\n');
    let mut stdin = running.stdin.lock().await;
    timeout(LIVEKIT_WORKER_STOP_TIMEOUT, async {
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await
    })
    .await
    .is_ok_and(|result| result.is_ok())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum LiveVoiceRuntimeState {
    #[default]
    Stopped,
    Starting,
    Ready,
    Degraded,
}

#[derive(Clone, Default)]
struct RuntimeState {
    state: LiveVoiceRuntimeState,
    listener_ids: Vec<(bool, u64)>,
    stopping: bool,
}

pub type LiveVoiceRuntimeStateListener =
    Arc<dyn Fn(LiveVoiceRuntimeState, Option<String>) + Send + Sync>;

pub struct LiveVoiceRuntimeManager {
    server: Arc<dyn LiveVoiceManagedProcess>,
    worker: Arc<dyn LiveVoiceManagedProcess>,
    inner: Arc<Mutex<RuntimeState>>,
    on_state: Option<LiveVoiceRuntimeStateListener>,
}

impl LiveVoiceRuntimeManager {
    pub fn new(
        server: Arc<dyn LiveVoiceManagedProcess>,
        worker: Arc<dyn LiveVoiceManagedProcess>,
        on_state: Option<LiveVoiceRuntimeStateListener>,
    ) -> Arc<Self> {
        Arc::new(Self {
            server,
            worker,
            inner: Arc::new(Mutex::new(RuntimeState::default())),
            on_state,
        })
    }

    pub fn state(&self) -> LiveVoiceRuntimeState {
        lock(&self.inner).state
    }

    pub async fn start(self: &Arc<Self>) -> LiveVoiceRuntimeState {
        if matches!(
            self.state(),
            LiveVoiceRuntimeState::Ready | LiveVoiceRuntimeState::Starting
        ) {
            return self.state();
        }
        lock(&self.inner).stopping = false;
        self.set_state(LiveVoiceRuntimeState::Starting, None);
        self.unbind_exit();
        self.bind_exit(&self.server, true);
        self.bind_exit(&self.worker, false);
        if let Err(reason) = self.server.start().await {
            self.set_state(LiveVoiceRuntimeState::Degraded, Some(safe_reason(&reason)));
            return self.state();
        }
        if let Err(reason) = self.worker.start().await {
            self.set_state(LiveVoiceRuntimeState::Degraded, Some(safe_reason(&reason)));
            return self.state();
        }
        let (server, worker) = tokio::join!(self.server.health(), self.worker.health());
        if !server || !worker {
            self.set_state(
                LiveVoiceRuntimeState::Degraded,
                Some("Live Voice process health check failed.".to_owned()),
            );
        } else {
            self.set_state(LiveVoiceRuntimeState::Ready, None);
        }
        self.state()
    }

    pub async fn health(&self) -> LiveVoiceRuntimeState {
        if self.state() == LiveVoiceRuntimeState::Stopped {
            return self.state();
        }
        let (server, worker) = tokio::join!(self.server.health(), self.worker.health());
        if server && worker {
            self.set_state(LiveVoiceRuntimeState::Ready, None);
        } else {
            self.set_state(
                LiveVoiceRuntimeState::Degraded,
                Some("Live Voice process health check failed.".to_owned()),
            );
        }
        self.state()
    }

    pub async fn stop(&self) {
        lock(&self.inner).stopping = true;
        let ((), ()) = tokio::join!(self.worker.stop(), self.server.stop());
        self.unbind_exit();
        lock(&self.inner).stopping = false;
        self.set_state(LiveVoiceRuntimeState::Stopped, None);
    }

    fn bind_exit(self: &Arc<Self>, process: &Arc<dyn LiveVoiceManagedProcess>, server: bool) {
        let weak: Weak<Self> = Arc::downgrade(self);
        let id = process.on_exit(Arc::new(move |reason| {
            if let Some(manager) = weak.upgrade()
                && !lock(&manager.inner).stopping
            {
                manager.set_state(LiveVoiceRuntimeState::Degraded, Some(safe_reason(&reason)));
            }
        }));
        if let Some(id) = id {
            lock(&self.inner).listener_ids.push((server, id));
        }
    }

    fn unbind_exit(&self) {
        let ids = std::mem::take(&mut lock(&self.inner).listener_ids);
        for (server, id) in ids {
            if server {
                self.server.remove_exit_listener(id);
            } else {
                self.worker.remove_exit_listener(id);
            }
        }
    }

    fn set_state(&self, state: LiveVoiceRuntimeState, reason: Option<String>) {
        lock(&self.inner).state = state;
        if let Some(on_state) = &self.on_state {
            on_state(state, reason);
        }
    }
}

fn safe_reason(reason: &str) -> String {
    utf16_prefix(
        &reason.split_whitespace().collect::<Vec<_>>().join(" "),
        240,
    )
}

fn utf16_prefix(value: &str, maximum: usize) -> String {
    let mut units = 0;
    let mut end = 0;
    for (index, character) in value.char_indices() {
        if units + character.len_utf16() > maximum {
            break;
        }
        units += character.len_utf16();
        end = index + character.len_utf8();
    }
    value[..end].to_owned()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}
