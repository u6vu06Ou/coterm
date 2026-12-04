//! Supervised Node process for the optional browser sidecar.
//!
//! The script and executable are host-supplied trusted resources, never action
//! input. Protocol data remains on stdout; stderr is captured separately and is
//! never interpreted as a response.

use std::{collections::BTreeMap, fmt, path::PathBuf, process::Stdio, sync::Arc, time::Duration};

use async_trait::async_trait;
use coterm_security::{NoConsoleWindow, redact_egress, sanitized_child_environment};
use serde_json::Value;
use tokio::{
    io::AsyncReadExt,
    process::{Child, ChildStderr, Command},
    task::JoinHandle,
};

use crate::{
    BrowserActionDefinition, BrowserActionErrorCode, BrowserArtifactHost, BrowserRuntimeTransport,
    BrowserServiceError, BrowserSidecarClient, BrowserSidecarHost,
};

const DEFAULT_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(2);
const STDERR_CAPTURE_BYTES: usize = 65_536;
const STDERR_RESULT_UTF16_UNITS: usize = 8_192;

/// Trusted launch configuration for one persistent sidecar process.
#[derive(Clone)]
pub struct BrowserSidecarConfig {
    node_executable: PathBuf,
    script_path: PathBuf,
    working_directory: Option<PathBuf>,
    environment: BTreeMap<String, String>,
    host: Option<Arc<dyn BrowserSidecarHost>>,
    artifact_host: Option<Arc<dyn BrowserArtifactHost>>,
    shutdown_timeout: Duration,
}

impl BrowserSidecarConfig {
    pub fn new(node_executable: impl Into<PathBuf>, script_path: impl Into<PathBuf>) -> Self {
        Self {
            node_executable: node_executable.into(),
            script_path: script_path.into(),
            working_directory: None,
            environment: std::env::vars().collect(),
            host: None,
            artifact_host: None,
            shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
        }
    }

    pub fn with_working_directory(mut self, directory: impl Into<PathBuf>) -> Self {
        self.working_directory = Some(directory.into());
        self
    }

    /// Replace the inherited environment. Secret-shaped keys and Node loader
    /// hooks are stripped again at spawn, so explicit configuration cannot
    /// bypass the child-process boundary.
    pub fn with_environment<I, K, V>(mut self, environment: I) -> Self
    where
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        self.environment = environment
            .into_iter()
            .map(|(key, value)| (key.into(), value.into()))
            .collect();
        self
    }

    pub fn with_host(mut self, host: Arc<dyn BrowserSidecarHost>) -> Self {
        self.host = Some(host);
        self
    }

    pub fn with_artifact_host(mut self, host: Arc<dyn BrowserArtifactHost>) -> Self {
        self.artifact_host = Some(host);
        self
    }

    pub fn with_shutdown_timeout(mut self, timeout: Duration) -> Self {
        self.shutdown_timeout = timeout;
        self
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BrowserSidecarShutdown {
    pub exit_code: Option<i32>,
    pub forced: bool,
    pub stderr_tail: String,
}

/// One owned child and its typed request connection.
///
/// `shutdown` closes stdin first, then kills and reaps a process that does not
/// exit before the configured deadline. Dropping without awaiting shutdown is
/// still fail-closed (`kill_on_drop`), but callers should prefer `shutdown` so
/// the child is reaped and diagnostics are collected.
pub struct BrowserSidecarProcess {
    client: Option<BrowserSidecarClient>,
    child: Child,
    stderr_task: JoinHandle<String>,
    shutdown_timeout: Duration,
}

impl fmt::Debug for BrowserSidecarProcess {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BrowserSidecarProcess")
            .field("id", &self.child.id())
            .field("shutdown_timeout", &self.shutdown_timeout)
            .finish_non_exhaustive()
    }
}

impl BrowserSidecarProcess {
    pub async fn spawn(config: BrowserSidecarConfig) -> Result<Self, BrowserServiceError> {
        let metadata = tokio::fs::metadata(&config.script_path)
            .await
            .map_err(|_| sidecar_not_enabled())?;
        if !metadata.is_file() {
            return Err(sidecar_not_enabled());
        }

        let mut environment = sanitized_child_environment(config.environment);
        environment.retain(|key, _| {
            !key.eq_ignore_ascii_case("NODE_OPTIONS") && !key.eq_ignore_ascii_case("NODE_PATH")
        });
        let mut command = Command::new(&config.node_executable).no_console_window();
        command
            .arg(&config.script_path)
            .env_clear()
            .envs(environment)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        if let Some(directory) = &config.working_directory {
            command.current_dir(directory);
        }

        let mut child = command.spawn().map_err(|_| sidecar_not_enabled())?;
        let stdin = child.stdin.take().ok_or_else(sidecar_unavailable)?;
        let stdout = child.stdout.take().ok_or_else(sidecar_unavailable)?;
        let stderr = child.stderr.take().ok_or_else(sidecar_unavailable)?;
        let client = match (config.host, config.artifact_host) {
            (host, Some(artifacts)) => match host {
                Some(host) => {
                    BrowserSidecarClient::new_with_artifacts(stdin, stdout, host, Some(artifacts))
                }
                None => BrowserSidecarClient::new_with_artifact_host(stdin, stdout, artifacts),
            },
            (Some(host), None) => BrowserSidecarClient::new_with_host(stdin, stdout, host),
            (None, None) => BrowserSidecarClient::new(stdin, stdout),
        };
        let stderr_task = tokio::spawn(capture_stderr(stderr));
        Ok(Self {
            client: Some(client),
            child,
            stderr_task,
            shutdown_timeout: config.shutdown_timeout,
        })
    }

    pub fn id(&self) -> Option<u32> {
        self.child.id()
    }

    pub async fn shutdown(mut self) -> BrowserSidecarShutdown {
        if let Some(client) = self.client.take() {
            client.close();
        }

        let mut forced = false;
        let status = match tokio::time::timeout(self.shutdown_timeout, self.child.wait()).await {
            Ok(Ok(status)) => Some(status),
            Ok(Err(_)) | Err(_) => {
                forced = true;
                let _ = self.child.start_kill();
                tokio::time::timeout(DEFAULT_SHUTDOWN_TIMEOUT, self.child.wait())
                    .await
                    .ok()
                    .and_then(Result::ok)
            }
        };
        let stderr =
            match tokio::time::timeout(DEFAULT_SHUTDOWN_TIMEOUT, &mut self.stderr_task).await {
                Ok(Ok(stderr)) => stderr,
                Ok(Err(_)) => String::new(),
                Err(_) => {
                    self.stderr_task.abort();
                    let _ = self.stderr_task.await;
                    String::new()
                }
            };
        BrowserSidecarShutdown {
            exit_code: status.and_then(|status| status.code()),
            forced,
            stderr_tail: bounded_redacted_stderr(&stderr),
        }
    }
}

#[async_trait]
impl BrowserRuntimeTransport for BrowserSidecarProcess {
    async fn execute(
        &self,
        action: &BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError> {
        match &self.client {
            Some(client) => client.execute(action, input).await,
            None => Err(sidecar_unavailable()),
        }
    }
}

async fn capture_stderr(mut stderr: ChildStderr) -> String {
    let mut bytes = Vec::new();
    let mut buffer = [0_u8; 8 * 1024];
    loop {
        match stderr.read(&mut buffer).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                bytes.extend_from_slice(&buffer[..read]);
                if bytes.len() > STDERR_CAPTURE_BYTES {
                    bytes.drain(..bytes.len() - STDERR_CAPTURE_BYTES);
                }
            }
        }
    }
    String::from_utf8_lossy(&bytes).into_owned()
}

fn bounded_redacted_stderr(stderr: &str) -> String {
    let redacted = redact_egress(stderr);
    let units = redacted.encode_utf16().collect::<Vec<_>>();
    if units.len() <= STDERR_RESULT_UTF16_UNITS {
        return redacted;
    }
    let mut start = units.len() - STDERR_RESULT_UTF16_UNITS;
    if units
        .get(start)
        .is_some_and(|unit| (0xdc00..=0xdfff).contains(unit))
    {
        start += 1;
    }
    String::from_utf16_lossy(&units[start..])
}

fn sidecar_not_enabled() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::NotEnabled,
        "Browser sidecar resources are unavailable.",
    )
}

fn sidecar_unavailable() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::BrowserCrashed,
        "Browser sidecar process is unavailable.",
    )
}
