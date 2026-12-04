//! Daemon-owned outbound SSH reverse forwarding.
//!
//! The SSH client makes an outbound connection; its remote forward bind and its
//! local daemon target are deliberately loopback-only.

use coterm_security::NoConsoleWindow;
use std::{
    io,
    path::PathBuf,
    process::{Command, Stdio},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use coterm_security::redact_egress;
use serde::Serialize;
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStderr},
    sync::watch,
    task::JoinHandle,
};

use crate::ssh::{SSH_EXECUTABLE_ENV, is_valid_ssh_alias, reconnect_delay, system_ssh_executable};

pub const DEFAULT_REVERSE_PORT: u16 = 18_421;
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_STDERR_LINES: usize = 12;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReverseTunnelConfig {
    pub ssh_alias: String,
    pub remote_port: u16,
    pub daemon_port: u16,
    pub ssh_executable: PathBuf,
}

impl ReverseTunnelConfig {
    pub fn new(
        ssh_alias: String,
        remote_port: u16,
        daemon_port: u16,
        ssh_executable: Option<PathBuf>,
    ) -> Result<Self, String> {
        if !is_valid_ssh_alias(&ssh_alias) {
            return Err("SSH alias is empty, too long, starts with '-', or contains whitespace/control characters.".to_owned());
        }
        validate_reverse_port(remote_port)?;
        if !(18_000..=18_999).contains(&daemon_port)
            || [4_001, 4_003, 7_681, 8_799, 8_800].contains(&daemon_port)
        {
            return Err("Daemon port must be within 18000-18999 and not reserved.".to_owned());
        }
        Ok(Self {
            ssh_alias,
            remote_port,
            daemon_port,
            ssh_executable: ssh_executable.unwrap_or_else(|| {
                std::env::var_os(SSH_EXECUTABLE_ENV)
                    .filter(|value| !value.is_empty())
                    .map(PathBuf::from)
                    .unwrap_or_else(system_ssh_executable)
            }),
        })
    }

    pub fn arguments(&self) -> Vec<String> {
        reverse_ssh_arguments(&self.ssh_alias, self.remote_port, self.daemon_port)
    }
}

pub fn validate_reverse_port(port: u16) -> Result<(), String> {
    if !(18_000..=18_999).contains(&port) {
        return Err(format!("Reverse port {port} is outside 18000-18999."));
    }
    if port == 18_420 {
        return Err(
            "Reverse port 18420 is reserved for the default headless daemon port.".to_owned(),
        );
    }
    if [4_001, 4_003, 7_681, 8_799, 8_800].contains(&port) {
        return Err(format!(
            "Reverse port {port} is reserved for another Coterm service."
        ));
    }
    Ok(())
}

pub fn reverse_ssh_arguments(ssh_alias: &str, remote_port: u16, daemon_port: u16) -> Vec<String> {
    vec![
        "-N".to_owned(),
        "-o".to_owned(),
        "ExitOnForwardFailure=yes".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=15".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
        "-o".to_owned(),
        "BatchMode=yes".to_owned(),
        "-R".to_owned(),
        format!("127.0.0.1:{remote_port}:127.0.0.1:{daemon_port}"),
        ssh_alias.to_owned(),
    ]
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ReverseTunnelPhase {
    Connecting,
    Running,
    Restarting,
    Stopped,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ReverseTunnelSnapshot {
    pub remote_port: u16,
    pub daemon_port: u16,
    pub phase: ReverseTunnelPhase,
    pub pid: Option<u32>,
    pub consecutive_failures: u32,
    pub retry_in_seconds: Option<u64>,
    pub last_error: Option<String>,
}

#[derive(Debug)]
pub struct ReverseTunnelStatus {
    state: Mutex<ReverseTunnelSnapshot>,
}

impl ReverseTunnelStatus {
    fn new(config: &ReverseTunnelConfig) -> Self {
        Self {
            state: Mutex::new(ReverseTunnelSnapshot {
                remote_port: config.remote_port,
                daemon_port: config.daemon_port,
                phase: ReverseTunnelPhase::Connecting,
                pid: None,
                consecutive_failures: 0,
                retry_in_seconds: None,
                last_error: None,
            }),
        }
    }

    pub fn snapshot(&self) -> ReverseTunnelSnapshot {
        lock(&self.state).clone()
    }

    fn update(&self, update: impl FnOnce(&mut ReverseTunnelSnapshot)) {
        update(&mut lock(&self.state));
    }
}

#[derive(Debug)]
pub struct RunningReverseTunnel {
    status: Arc<ReverseTunnelStatus>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl RunningReverseTunnel {
    /// Start supervision on the current Tokio runtime. Call this only after the
    /// daemon listener has bound successfully.
    pub fn start(config: ReverseTunnelConfig) -> Self {
        let status = Arc::new(ReverseTunnelStatus::new(&config));
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(supervise(config, Arc::clone(&status), stopped));
        Self {
            status,
            stop,
            task: Some(task),
        }
    }

    pub fn status(&self) -> Arc<ReverseTunnelStatus> {
        Arc::clone(&self.status)
    }

    pub async fn shutdown(mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for RunningReverseTunnel {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn supervise(
    config: ReverseTunnelConfig,
    status: Arc<ReverseTunnelStatus>,
    mut stop: watch::Receiver<bool>,
) {
    let mut failures = 0_u32;
    loop {
        if *stop.borrow() {
            break;
        }
        status.update(|state| {
            state.phase = ReverseTunnelPhase::Connecting;
            state.pid = None;
            state.retry_in_seconds = None;
        });
        let mut child = match spawn_ssh(&config) {
            Ok(child) => child,
            Err(error) => {
                failures = failures.saturating_add(1);
                let error = redact_egress(&error.to_string());
                tracing::warn!(target: "coterm::remote", %error, "Could not start reverse SSH");
                status.update(|state| {
                    state.phase = ReverseTunnelPhase::Restarting;
                    state.consecutive_failures = failures;
                    state.retry_in_seconds = Some(reconnect_delay(failures).as_secs());
                    state.last_error = Some(error);
                });
                if wait_before_retry(&mut stop, reconnect_delay(failures)).await {
                    break;
                }
                continue;
            }
        };
        let process_id = child.id();
        status.update(|state| {
            state.phase = ReverseTunnelPhase::Running;
            state.pid = process_id;
            state.retry_in_seconds = None;
            state.last_error = None;
        });
        let started = Instant::now();
        let mut stderr_task = child
            .stderr
            .take()
            .map(|stderr| tokio::spawn(read_stderr_tail(stderr)));
        let exit = tokio::select! {
            _ = stop.changed() => {
                let _ = child.start_kill();
                let _ = child.wait().await;
                None
            }
            result = child.wait() => Some(result),
        };
        let stderr = match stderr_task.as_mut() {
            Some(task) => match tokio::time::timeout(Duration::from_secs(1), &mut *task).await {
                Ok(result) => result.ok().and_then(Result::ok).flatten(),
                Err(_) => {
                    task.abort();
                    let _ = task.await;
                    None
                }
            },
            None => None,
        };
        if exit.is_none() {
            break;
        }
        if started.elapsed() >= Duration::from_secs(30) {
            failures = 0;
        }
        failures = failures.saturating_add(1);
        let delay = reconnect_delay(failures);
        let detail = match exit {
            Some(Ok(exit_status)) => format!("ssh exited with {exit_status}"),
            Some(Err(error)) => format!("could not wait for ssh: {error}"),
            None => unreachable!(),
        };
        let detail = match stderr {
            Some(stderr) if !stderr.is_empty() => format!("{detail}; {stderr}"),
            _ => detail,
        };
        let detail = redact_egress(&detail);
        tracing::warn!(target: "coterm::remote", %detail, retry_seconds = delay.as_secs(), "Reverse SSH stopped; restarting");
        status.update(|state| {
            state.phase = ReverseTunnelPhase::Restarting;
            state.pid = None;
            state.consecutive_failures = failures;
            state.retry_in_seconds = Some(delay.as_secs());
            state.last_error = Some(detail);
        });
        if wait_before_retry(&mut stop, delay).await {
            break;
        }
    }
    status.update(|state| {
        state.phase = ReverseTunnelPhase::Stopped;
        state.pid = None;
        state.retry_in_seconds = None;
    });
}

/// Return true when shutdown was requested during the delay.
async fn wait_before_retry(stop: &mut watch::Receiver<bool>, delay: Duration) -> bool {
    tokio::select! {
        _ = stop.changed() => true,
        () = tokio::time::sleep(delay) => false,
    }
}

fn spawn_ssh(config: &ReverseTunnelConfig) -> io::Result<Child> {
    let mut command = Command::new(&config.ssh_executable).no_console_window();
    command
        .args(config.arguments())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut command = tokio::process::Command::from(command);
    command.kill_on_drop(true);
    command.spawn()
}

async fn read_stderr_tail(mut stderr: ChildStderr) -> io::Result<Option<String>> {
    let mut bytes = Vec::with_capacity(4096);
    let mut chunk = [0_u8; 2048];
    loop {
        let read = stderr.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        bytes.extend_from_slice(&chunk[..read]);
        if bytes.len() > MAX_STDERR_BYTES {
            let excess = bytes.len() - MAX_STDERR_BYTES;
            bytes.drain(..excess);
        }
    }
    if bytes.is_empty() {
        return Ok(None);
    }
    Ok(Some(
        String::from_utf8_lossy(&bytes)
            .lines()
            .rev()
            .take(MAX_STDERR_LINES)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("\n"),
    ))
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reverse_argv_has_loopback_remote_bind_and_loopback_daemon_target() {
        assert_eq!(
            reverse_ssh_arguments("my-server", 18_421, 18_420),
            [
                "-N",
                "-o",
                "ExitOnForwardFailure=yes",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "ServerAliveCountMax=3",
                "-o",
                "BatchMode=yes",
                "-R",
                "127.0.0.1:18421:127.0.0.1:18420",
                "my-server",
            ]
        );
    }

    #[test]
    fn reverse_config_rejects_bad_aliases_and_ports() {
        for alias in ["", "-oProxyCommand=bad", "server alias", "server\nalias"] {
            assert!(ReverseTunnelConfig::new(alias.to_owned(), 18_421, 18_420, None).is_err());
        }
        for port in [0, 17_999, 18_420, 19_000, 4_001, 4_003, 7_681, 8_799, 8_800] {
            assert!(validate_reverse_port(port).is_err(), "accepted {port}");
        }
        for port in [18_000, 18_421, 18_999] {
            assert!(validate_reverse_port(port).is_ok(), "rejected {port}");
        }
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_fake_ssh_is_restarted_after_backoff_and_stops_cleanly() {
        let directory = tempfile::tempdir().unwrap();
        let log = directory.path().join("attempts");
        let script = directory.path().join("fake-ssh.sh");
        std::fs::write(
            &script,
            format!("#!/bin/sh\nprintf '%s\\n' \"$$\" >> '{}'\nprintf 'fake ssh failure\\n' >&2\nexit 1\n", log.display()),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o700)).unwrap();
        let config =
            ReverseTunnelConfig::new("my-server".to_owned(), 18_421, 18_420, Some(script)).unwrap();
        let tunnel = RunningReverseTunnel::start(config);
        let status = tunnel.status();
        tokio::time::timeout(Duration::from_secs(8), async {
            loop {
                if status.snapshot().consecutive_failures >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fake ssh was not restarted");
        let snapshot = status.snapshot();
        assert!(snapshot.consecutive_failures >= 2);
        assert_eq!(snapshot.retry_in_seconds, Some(2));
        shutdown_and_assert_stopped(tunnel, status).await;
    }

    #[cfg(unix)]
    async fn shutdown_and_assert_stopped(
        tunnel: RunningReverseTunnel,
        status: Arc<ReverseTunnelStatus>,
    ) {
        tunnel.shutdown().await;
        assert_eq!(status.snapshot().phase, ReverseTunnelPhase::Stopped);
    }
}
