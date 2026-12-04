//! Production runtime factory for the pinned server and NDJSON worker bundle.
//! Construction is side-effect free; processes start only through the duplex
//! runtime's `start` method.

use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;

use crate::duplex_service::{
    LiveVoiceDuplexRuntime, LiveVoiceRuntimeFactory, LiveVoiceRuntimeRequest,
};
use crate::server_process::{LivekitServerProcess, LivekitServerProcessConfig};
use crate::worker_process::{
    LiveVoiceManagedProcess, LiveVoiceRuntimeManager, LiveVoiceRuntimeState, LivekitWorkerProcess,
    LivekitWorkerProcessConfig,
};
use crate::worker_protocol::LiveVoiceWorkerCommand;

pub struct NativeLiveVoiceRuntimeFactory {
    node_executable: PathBuf,
    worker_entry_path: PathBuf,
    server_port: Option<u16>,
}

impl NativeLiveVoiceRuntimeFactory {
    pub fn new(worker_entry_path: impl Into<PathBuf>) -> Self {
        Self {
            node_executable: PathBuf::from("node"),
            worker_entry_path: worker_entry_path.into(),
            server_port: None,
        }
    }

    pub fn with_node_executable(mut self, node_executable: impl Into<PathBuf>) -> Self {
        self.node_executable = node_executable.into();
        self
    }

    /// Embedding hosts may select an isolated loopback port for integration
    /// tests. Production retains the original 7880 default.
    pub fn with_server_port(mut self, port: u16) -> Self {
        self.server_port = Some(port);
        self
    }
}

#[async_trait]
impl LiveVoiceRuntimeFactory for NativeLiveVoiceRuntimeFactory {
    async fn create(
        &self,
        request: LiveVoiceRuntimeRequest,
    ) -> Result<Arc<dyn LiveVoiceDuplexRuntime>, String> {
        let artifact = request
            .server_artifact_path
            .filter(|path| path.is_file())
            .ok_or_else(|| "Live Voice runtime artifact is unavailable.".to_owned())?;
        let api_key = request
            .env
            .get("COTERM_LIVEKIT_API_KEY")
            .filter(|value| !value.is_empty())
            .cloned()
            .ok_or_else(|| "Live Voice runtime credentials are unavailable.".to_owned())?;
        let api_secret = request
            .env
            .get("COTERM_LIVEKIT_API_SECRET")
            .filter(|value| !value.is_empty())
            .cloned()
            .ok_or_else(|| "Live Voice runtime credentials are unavailable.".to_owned())?;
        if !self.worker_entry_path.is_file() {
            return Err("Live Voice worker entry is unavailable.".to_owned());
        }

        let mut server_config = LivekitServerProcessConfig::new(artifact, api_key, api_secret);
        let server_port = self
            .server_port
            .unwrap_or(crate::server_process::LIVEKIT_SERVER_DEFAULT_PORT);
        server_config.port = server_port;
        let server: Arc<dyn LiveVoiceManagedProcess> =
            Arc::new(LivekitServerProcess::new(server_config));
        let mut worker_config = LivekitWorkerProcessConfig::new(&self.worker_entry_path);
        worker_config.node_executable = self.node_executable.clone();
        worker_config.env = request.env;
        if self.server_port.is_some() {
            worker_config.env.insert(
                "COTERM_LIVEKIT_URL".to_owned(),
                format!(
                    "ws://{}:{server_port}",
                    crate::server_process::LIVEKIT_SERVER_DEFAULT_HOST
                ),
            );
        }
        let worker = Arc::new(LivekitWorkerProcess::new(worker_config, move |event| {
            (request.on_event)(event);
        }));
        let managed_worker: Arc<dyn LiveVoiceManagedProcess> = worker.clone();
        let manager =
            LiveVoiceRuntimeManager::new(server, managed_worker, Some(request.on_state_changed));
        Ok(Arc::new(NativeLiveVoiceDuplexRuntime { manager, worker }))
    }
}

struct NativeLiveVoiceDuplexRuntime {
    manager: Arc<LiveVoiceRuntimeManager>,
    worker: Arc<LivekitWorkerProcess>,
}

#[async_trait]
impl LiveVoiceDuplexRuntime for NativeLiveVoiceDuplexRuntime {
    async fn start(&self) -> LiveVoiceRuntimeState {
        self.manager.start().await
    }

    async fn stop(&self) {
        self.manager.stop().await;
    }

    async fn send(&self, command: LiveVoiceWorkerCommand) -> bool {
        self.worker.send(command).await
    }
}
