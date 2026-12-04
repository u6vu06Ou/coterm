//! Loopback LiveKit server process ownership.
//!
//! Credentials are passed only in the fixed command arguments, never logged.
//! Stderr is discarded rather than allowed to fill an unread pipe. A graceful
//! termination is followed by a bounded kill/reap fallback.

use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use async_trait::async_trait;
use coterm_security::{NoConsoleWindow, sanitized_child_environment};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex as AsyncMutex, watch};
use tokio::time::{sleep, timeout};

use crate::worker_process::{LiveVoiceExitListener, LiveVoiceManagedProcess};

pub const LIVEKIT_SERVER_DEFAULT_HOST: &str = "127.0.0.1";
pub const LIVEKIT_SERVER_DEFAULT_PORT: u16 = 7880;
pub const LIVEKIT_SERVER_STARTUP_DELAY: Duration = Duration::from_millis(250);
pub const LIVEKIT_SERVER_HEALTH_TIMEOUT: Duration = Duration::from_millis(1500);
pub const LIVEKIT_SERVER_STOP_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Clone)]
pub struct LivekitServerProcessConfig {
    pub executable_path: PathBuf,
    pub api_key: String,
    pub api_secret: String,
    pub host: String,
    pub port: u16,
    pub startup_delay: Duration,
    pub health_timeout: Duration,
    pub stop_timeout: Duration,
    /// Host-owned additions, primarily useful for isolated process tests.
    /// Renderer input is never copied into this map.
    pub env: BTreeMap<String, String>,
}

impl LivekitServerProcessConfig {
    pub fn new(
        executable_path: impl Into<PathBuf>,
        api_key: impl Into<String>,
        api_secret: impl Into<String>,
    ) -> Self {
        Self {
            executable_path: executable_path.into(),
            api_key: api_key.into(),
            api_secret: api_secret.into(),
            host: LIVEKIT_SERVER_DEFAULT_HOST.to_owned(),
            port: LIVEKIT_SERVER_DEFAULT_PORT,
            startup_delay: LIVEKIT_SERVER_STARTUP_DELAY,
            health_timeout: LIVEKIT_SERVER_HEALTH_TIMEOUT,
            stop_timeout: LIVEKIT_SERVER_STOP_TIMEOUT,
            env: BTreeMap::new(),
        }
    }
}

impl fmt::Debug for LivekitServerProcessConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LivekitServerProcessConfig")
            .field("executable_path", &self.executable_path)
            .field("api_key", &"[redacted]")
            .field("api_secret", &"[redacted]")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("startup_delay", &self.startup_delay)
            .field("health_timeout", &self.health_timeout)
            .field("stop_timeout", &self.stop_timeout)
            .field("env", &"[redacted]")
            .finish()
    }
}

#[derive(Default)]
struct ServerOwner {
    running: Option<Arc<RunningServer>>,
    exit_listeners: BTreeMap<u64, LiveVoiceExitListener>,
    next_listener_id: u64,
}

struct RunningServer {
    child: AsyncMutex<Child>,
    exited: AtomicBool,
    stopping: AtomicBool,
    drop_requested: AtomicBool,
    changes: watch::Sender<bool>,
}

impl RunningServer {
    fn mark_exited(&self, owner: &Arc<Mutex<ServerOwner>>, notify: bool) {
        if self.exited.swap(true, Ordering::SeqCst) {
            return;
        }
        let _ = self.changes.send(true);
        if notify && !self.stopping.load(Ordering::SeqCst) {
            for listener in lock(owner).exit_listeners.values() {
                listener("LiveKit server exited.".to_owned());
            }
        }
    }
}

pub struct LivekitServerProcess {
    config: LivekitServerProcessConfig,
    owner: Arc<Mutex<ServerOwner>>,
    lifecycle: AsyncMutex<()>,
}

impl LivekitServerProcess {
    pub fn new(config: LivekitServerProcessConfig) -> Self {
        Self {
            config,
            owner: Arc::new(Mutex::new(ServerOwner::default())),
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

    pub async fn start(&self) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock().await;
        if lock(&self.owner)
            .running
            .as_ref()
            .is_some_and(|running| !running.exited.load(Ordering::SeqCst))
        {
            return Ok(());
        }
        lock(&self.owner).running = None;

        let mut command = Command::new(&self.config.executable_path).no_console_window();
        command
            .arg("--bind")
            .arg(&self.config.host)
            .arg("--port")
            .arg(self.config.port.to_string())
            .arg("--keys")
            .arg(format!(
                "{}: {}",
                self.config.api_key, self.config.api_secret
            ))
            .env_clear()
            .envs(sanitized_child_environment(std::env::vars()))
            .envs(&self.config.env)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .kill_on_drop(true);
        let child = command
            .spawn()
            .map_err(|_| "LiveKit server failed to start.".to_owned())?;
        let (changes, _) = watch::channel(false);
        let running = Arc::new(RunningServer {
            child: AsyncMutex::new(child),
            exited: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            drop_requested: AtomicBool::new(false),
            changes,
        });
        lock(&self.owner).running = Some(Arc::clone(&running));
        tokio::spawn(monitor_server(
            Arc::clone(&running),
            Arc::clone(&self.owner),
        ));
        sleep(self.config.startup_delay).await;
        if running.exited.load(Ordering::SeqCst) {
            self.stop_running(&running).await;
            return Err("LiveKit server exited immediately after spawn.".to_owned());
        }
        let ready = timeout(self.config.health_timeout, async {
            loop {
                if running.exited.load(Ordering::SeqCst) {
                    return false;
                }
                if tcp_healthy(
                    &self.config.host,
                    self.config.port,
                    Duration::from_millis(50),
                )
                .await
                {
                    return true;
                }
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap_or(false);
        if !ready {
            self.stop_running(&running).await;
            return Err("LiveKit server health check failed.".to_owned());
        }
        Ok(())
    }

    pub async fn health(&self) -> bool {
        let running = lock(&self.owner).running.clone();
        if !running.is_some_and(|running| !running.exited.load(Ordering::SeqCst)) {
            return false;
        }
        tcp_healthy(
            &self.config.host,
            self.config.port,
            self.config.health_timeout,
        )
        .await
    }

    pub async fn stop(&self) {
        let _lifecycle = self.lifecycle.lock().await;
        let running = lock(&self.owner).running.take();
        if let Some(running) = running {
            self.stop_running(&running).await;
        }
    }

    async fn stop_running(&self, running: &Arc<RunningServer>) {
        if lock(&self.owner)
            .running
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, running))
        {
            lock(&self.owner).running = None;
        }
        running.stopping.store(true, Ordering::SeqCst);
        if !running.exited.load(Ordering::SeqCst) {
            terminate_gracefully(running).await;
            let mut changed = running.changes.subscribe();
            let exited = timeout(self.config.stop_timeout, async {
                loop {
                    if running.exited.load(Ordering::SeqCst) || changed.changed().await.is_err() {
                        break;
                    }
                }
            })
            .await;
            if exited.is_err() && !running.exited.load(Ordering::SeqCst) {
                let mut child = running.child.lock().await;
                let _ = child.start_kill();
                let _ = timeout(self.config.stop_timeout, child.wait()).await;
            }
        }
        running.mark_exited(&self.owner, false);
    }
}

impl Drop for LivekitServerProcess {
    fn drop(&mut self) {
        let running = lock(&self.owner).running.take();
        if let Some(running) = running {
            running.stopping.store(true, Ordering::SeqCst);
            running.drop_requested.store(true, Ordering::SeqCst);
            if let Ok(mut child) = running.child.try_lock() {
                let _ = child.start_kill();
            }
        }
    }
}

#[async_trait]
impl LiveVoiceManagedProcess for LivekitServerProcess {
    async fn start(&self) -> Result<(), String> {
        Self::start(self).await
    }

    async fn stop(&self) {
        Self::stop(self).await;
    }

    async fn health(&self) -> bool {
        Self::health(self).await
    }

    fn on_exit(&self, listener: LiveVoiceExitListener) -> Option<u64> {
        Some(Self::on_exit(self, move |reason| listener(reason)))
    }

    fn remove_exit_listener(&self, id: u64) {
        Self::remove_exit_listener(self, id);
    }
}

async fn monitor_server(running: Arc<RunningServer>, owner: Arc<Mutex<ServerOwner>>) {
    loop {
        if running.drop_requested.load(Ordering::SeqCst) {
            let mut child = running.child.lock().await;
            let _ = child.start_kill();
            let _ = child.wait().await;
            drop(child);
            running.mark_exited(&owner, false);
            return;
        }
        if running.exited.load(Ordering::SeqCst) {
            return;
        }
        let status = {
            let mut child = running.child.lock().await;
            child.try_wait()
        };
        match status {
            Ok(Some(_status)) => {
                // Every non-intentional exit degrades the runtime, including a
                // clean exit that would otherwise leave the voice session stale.
                running.mark_exited(&owner, true);
                return;
            }
            Ok(None) => sleep(Duration::from_millis(20)).await,
            Err(_) => {
                running.mark_exited(&owner, true);
                return;
            }
        }
    }
}

async fn terminate_gracefully(running: &RunningServer) {
    #[cfg(unix)]
    {
        let pid = running.child.lock().await.id();
        if let Some(pid) = pid.and_then(|pid| i32::try_from(pid).ok()) {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid),
                nix::sys::signal::Signal::SIGTERM,
            );
        }
    }
    #[cfg(windows)]
    {
        // Matches Node's default child.kill() on Windows.
        let _ = running.child.lock().await.start_kill();
    }
}

async fn tcp_healthy(host: &str, port: u16, health_timeout: Duration) -> bool {
    timeout(health_timeout, tokio::net::TcpStream::connect((host, port)))
        .await
        .is_ok_and(|result| result.is_ok())
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn drop_requests_monitor_kill_and_reap_even_when_child_is_locked() {
        let child = Command::new("sleep")
            .arg("60")
            .kill_on_drop(true)
            .spawn()
            .expect("sleep child");
        let pid = child.id().expect("child pid");
        let (changes, _) = watch::channel(false);
        let running = Arc::new(RunningServer {
            child: AsyncMutex::new(child),
            exited: AtomicBool::new(false),
            stopping: AtomicBool::new(false),
            drop_requested: AtomicBool::new(false),
            changes,
        });
        let owner = Arc::new(Mutex::new(ServerOwner {
            running: Some(Arc::clone(&running)),
            ..ServerOwner::default()
        }));
        let mut process =
            LivekitServerProcess::new(LivekitServerProcessConfig::new("unused", "key", "secret"));
        process.owner = Arc::clone(&owner);
        let child_guard = running.child.lock().await;
        tokio::spawn(monitor_server(Arc::clone(&running), Arc::clone(&owner)));
        drop(process);
        assert!(running.drop_requested.load(Ordering::SeqCst));
        drop(child_guard);
        timeout(Duration::from_secs(3), async {
            let process_path = PathBuf::from(format!("/proc/{pid}"));
            while process_path.exists() {
                sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("dropped child must be killed and reaped");
    }
}
