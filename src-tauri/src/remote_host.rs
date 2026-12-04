//! Optional remote-host service embedded in the normal desktop application.
//! A single Coterm install can therefore originate the reverse SSH tunnel,
//! issue a pairing code, and serve terminals without a second installation.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use coterm_remote::reverse_ssh::{
    DEFAULT_REVERSE_PORT, ReverseTunnelConfig, ReverseTunnelSnapshot, RunningReverseTunnel,
};
use coterm_remote::{
    DaemonConfig, RemoteError, RunningDaemon, start_daemon, start_daemon_with_manager,
};
use coterm_terminal::PtyManager;
use serde::{Deserialize, Serialize};

const DEFAULT_DAEMON_PORT: u16 = 18_420;
const CONFIG_FILE: &str = "remote-host.json";

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct RemoteHostStartInput {
    pub ssh_alias: String,
    #[serde(default = "default_reverse_port")]
    pub reverse_port: u16,
}

const fn default_reverse_port() -> u16 {
    DEFAULT_REVERSE_PORT
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteHostPreferences {
    enabled: bool,
    ssh_alias: String,
    reverse_port: u16,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostPairing {
    pub code: String,
    pub expires_at: i64,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RemoteHostStatus {
    pub enabled: bool,
    pub running: bool,
    pub ssh_alias: Option<String>,
    pub reverse_port: Option<u16>,
    pub daemon_id: Option<String>,
    pub reverse_tunnel: Option<ReverseTunnelSnapshot>,
    pub last_error: Option<String>,
}

struct RunningRemoteHost {
    daemon: RunningDaemon,
    tunnel: RunningReverseTunnel,
    preferences: RemoteHostPreferences,
}

pub struct RemoteHost {
    data_dir: PathBuf,
    daemon_port: u16,
    ssh_executable: Option<PathBuf>,
    desktop_manager: Mutex<Option<Arc<PtyManager>>>,
    preferences: Mutex<Option<RemoteHostPreferences>>,
    running: tokio::sync::Mutex<Option<RunningRemoteHost>>,
    last_error: Mutex<Option<String>>,
}

impl RemoteHost {
    pub fn new(user_data_dir: &Path) -> Arc<Self> {
        let data_dir = user_data_dir.join("remote-host");
        let preferences = std::fs::read(user_data_dir.join(CONFIG_FILE))
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok());
        Arc::new(Self {
            data_dir,
            daemon_port: DEFAULT_DAEMON_PORT,
            ssh_executable: None,
            desktop_manager: Mutex::new(None),
            preferences: Mutex::new(preferences),
            running: tokio::sync::Mutex::new(None),
            last_error: Mutex::new(None),
        })
    }

    #[cfg(test)]
    pub(crate) fn with_options(
        user_data_dir: &Path,
        daemon_port: u16,
        ssh_executable: PathBuf,
    ) -> Arc<Self> {
        Arc::new(Self {
            data_dir: user_data_dir.join("remote-host"),
            desktop_manager: Mutex::new(None),
            preferences: Mutex::new(None),
            running: tokio::sync::Mutex::new(None),
            last_error: Mutex::new(None),
            daemon_port,
            ssh_executable: Some(ssh_executable),
        })
    }

    pub fn set_desktop_manager(&self, manager: Arc<PtyManager>) {
        *lock(&self.desktop_manager) = Some(manager);
    }

    pub fn start_saved(self: &Arc<Self>) {
        let enabled = lock(&self.preferences)
            .as_ref()
            .filter(|preferences| preferences.enabled)
            .cloned();
        let Some(preferences) = enabled else {
            return;
        };
        let host = Arc::clone(self);
        tauri::async_runtime::spawn(async move {
            if let Err(error) = host
                .start(RemoteHostStartInput {
                    ssh_alias: preferences.ssh_alias,
                    reverse_port: preferences.reverse_port,
                })
                .await
            {
                tracing::warn!(
                    target = "coterm::remote",
                    %error,
                    "The saved desktop remote host did not start"
                );
            }
        });
    }

    pub async fn start(
        &self,
        input: RemoteHostStartInput,
    ) -> Result<RemoteHostStatus, RemoteError> {
        let preferences = RemoteHostPreferences {
            enabled: true,
            ssh_alias: input.ssh_alias,
            reverse_port: input.reverse_port,
        };
        let config = ReverseTunnelConfig::new(
            preferences.ssh_alias.clone(),
            preferences.reverse_port,
            self.daemon_port,
            self.ssh_executable.clone(),
        )
        .map_err(RemoteError::InvalidInput)?;
        let mut running = self.running.lock().await;
        if running.is_none() {
            let daemon_config = DaemonConfig {
                port: self.daemon_port,
                data_dir: Some(self.data_dir.clone()),
                ..DaemonConfig::default()
            };
            let desktop_manager = lock(&self.desktop_manager).clone();
            let daemon = match desktop_manager {
                Some(manager) => start_daemon_with_manager(daemon_config, manager).await,
                None => start_daemon(daemon_config).await,
            }
            .map_err(|error| self.failure(error.to_string()))?;
            let tunnel = RunningReverseTunnel::start(config);
            daemon.set_reverse_tunnel_status(tunnel.status());
            *running = Some(RunningRemoteHost {
                daemon,
                tunnel,
                preferences: preferences.clone(),
            });
        }
        let effective = running
            .as_ref()
            .map(|host| host.preferences.clone())
            .unwrap_or(preferences);
        *lock(&self.preferences) = Some(effective);
        self.save_preferences()?;
        *lock(&self.last_error) = None;
        Ok(status_from_parts(
            lock(&self.preferences).clone(),
            running.as_ref(),
            lock(&self.last_error).clone(),
        ))
    }

    pub async fn stop(&self) -> Result<RemoteHostStatus, RemoteError> {
        self.stop_running().await;
        let mut preferences = lock(&self.preferences).clone();
        if let Some(saved) = preferences.as_mut() {
            saved.enabled = false;
        }
        *lock(&self.preferences) = preferences;
        self.save_preferences()?;
        let preferences = lock(&self.preferences).clone();
        let last_error = lock(&self.last_error).clone();
        Ok(status_from_parts(preferences, None, last_error))
    }

    pub async fn pair(&self) -> Result<RemoteHostPairing, RemoteError> {
        let running = self.running.lock().await;
        let host = running.as_ref().ok_or_else(|| {
            RemoteError::Unavailable("Start this computer's remote host before pairing.".to_owned())
        })?;
        let offer = host.daemon.pairing().issue();
        Ok(RemoteHostPairing {
            code: offer.code,
            expires_at: offer.expires_at,
        })
    }

    pub async fn status(&self) -> RemoteHostStatus {
        let running = self.running.lock().await;
        status_from_parts(
            lock(&self.preferences).clone(),
            running.as_ref(),
            lock(&self.last_error).clone(),
        )
    }

    /// Process shutdown must not disable the user's saved auto-start choice.
    pub async fn shutdown(&self) {
        self.stop_running().await;
    }

    async fn stop_running(&self) {
        let running = self.running.lock().await.take();
        if let Some(host) = running {
            host.tunnel.shutdown().await;
            if let Err(error) = host.daemon.shutdown().await {
                tracing::warn!(target = "coterm::remote", %error, "Desktop remote host shutdown failed");
            }
        }
    }

    fn save_preferences(&self) -> Result<(), RemoteError> {
        let preferences = lock(&self.preferences).clone();
        let bytes = serde_json::to_vec_pretty(&preferences)
            .map_err(|error| RemoteError::Unavailable(error.to_string()))?;
        let parent = self.data_dir.parent().ok_or_else(|| {
            RemoteError::Unavailable("Remote host settings have no parent directory.".to_owned())
        })?;
        std::fs::create_dir_all(parent).map_err(|error| self.failure(error.to_string()))?;
        std::fs::write(parent.join(CONFIG_FILE), bytes)
            .map_err(|error| self.failure(error.to_string()))
    }

    fn failure(&self, message: String) -> RemoteError {
        let message = coterm_security::redact_egress(&message);
        *lock(&self.last_error) = Some(message.clone());
        RemoteError::Unavailable(message)
    }
}

fn status_from_parts(
    preferences: Option<RemoteHostPreferences>,
    running: Option<&RunningRemoteHost>,
    last_error: Option<String>,
) -> RemoteHostStatus {
    let active = running.map(|host| &host.preferences);
    RemoteHostStatus {
        enabled: preferences.as_ref().is_some_and(|saved| saved.enabled),
        running: running.is_some(),
        ssh_alias: active
            .map(|saved| saved.ssh_alias.clone())
            .or_else(|| preferences.as_ref().map(|saved| saved.ssh_alias.clone())),
        reverse_port: active
            .map(|saved| saved.reverse_port)
            .or_else(|| preferences.as_ref().map(|saved| saved.reverse_port)),
        daemon_id: running.map(|host| host.daemon.daemon_id().to_owned()),
        reverse_tunnel: running.map(|host| host.tunnel.status().snapshot()),
        last_error,
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().expect("remote host mutex poisoned")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn desktop_install_starts_pairs_and_stops_its_own_host() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let daemon_port = (18_000..=18_999)
            .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
            .expect("free test daemon port");
        let fake_ssh = directory.path().join("ssh");
        std::fs::write(&fake_ssh, "#!/bin/sh\nwhile :; do sleep 1; done\n").unwrap();
        std::fs::set_permissions(&fake_ssh, std::fs::Permissions::from_mode(0o700)).unwrap();
        let host = RemoteHost::with_options(directory.path(), daemon_port, fake_ssh);
        let started = host
            .start(RemoteHostStartInput {
                ssh_alias: "my-server".to_owned(),
                reverse_port: DEFAULT_REVERSE_PORT,
            })
            .await
            .expect("embedded host starts");
        assert!(started.running);
        assert!(started.enabled);
        assert_eq!(started.reverse_port, Some(DEFAULT_REVERSE_PORT));
        assert_eq!(started.reverse_tunnel.unwrap().daemon_port, daemon_port);
        assert_eq!(host.pair().await.expect("pairing offer").code.len(), 8);
        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(directory.path().join(CONFIG_FILE)).unwrap())
                .unwrap();
        assert_eq!(saved["enabled"], true);

        let stopped = host.stop().await.expect("embedded host stops");
        assert!(!stopped.running);
        assert!(!stopped.enabled);
        let listener = std::net::TcpListener::bind(("127.0.0.1", daemon_port));
        assert!(
            listener.is_ok(),
            "daemon listener remained bound after stop"
        );
    }

    #[test]
    fn stopped_status_keeps_the_example_alias_without_claiming_to_run() {
        let status = status_from_parts(
            Some(RemoteHostPreferences {
                enabled: false,
                ssh_alias: "my-server".to_owned(),
                reverse_port: DEFAULT_REVERSE_PORT,
            }),
            None,
            None,
        );
        assert!(!status.enabled);
        assert!(!status.running);
        assert_eq!(status.ssh_alias.as_deref(), Some("my-server"));
        assert_eq!(status.reverse_port, Some(DEFAULT_REVERSE_PORT));
    }
}
