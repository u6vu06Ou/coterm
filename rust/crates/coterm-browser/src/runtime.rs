//! Single owner for the optional browser process and its main-owned services.
//!
//! Construction is side-effect free: trusted resources are converted to a
//! launch config, but Node and Chromium start only when the first validated
//! action reaches the transport. Desktop, Agent REST, and MCP can share this
//! same owner. Shutdown permanently closes the runtime and never transparently
//! resurrects a crashed or closed child.

use std::sync::Arc;

use async_trait::async_trait;
use serde_json::Value;
use tokio::sync::Mutex;

use crate::{
    BrowserActionDefinition, BrowserActionErrorCode, BrowserApprovalService, BrowserArtifactStore,
    BrowserRuntimePolicy, BrowserRuntimePolicyProvider, BrowserRuntimeTransport,
    BrowserSecretVault, BrowserServiceError, BrowserSidecarConfig, BrowserSidecarProcess,
    BrowserSidecarShutdown, NativeBrowserArtifactHost, NativeBrowserSidecarHost,
};

#[derive(Default)]
struct RuntimeState {
    process: Option<BrowserSidecarProcess>,
    closed: bool,
}

pub type BrowserSidecarConfigProvider =
    Arc<dyn Fn() -> Result<BrowserSidecarConfig, BrowserServiceError> + Send + Sync>;

/// Owns one lazy sidecar, one native artifact store, approvals, and secrets.
pub struct BrowserRuntime {
    config: BrowserSidecarConfigProvider,
    state: Mutex<RuntimeState>,
    store: Arc<BrowserArtifactStore>,
    approvals: BrowserApprovalService,
    secrets: Arc<BrowserSecretVault>,
}

impl BrowserRuntime {
    pub fn new(
        config: BrowserSidecarConfig,
        store: Arc<BrowserArtifactStore>,
        approvals: BrowserApprovalService,
    ) -> Self {
        let artifacts = Arc::new(NativeBrowserArtifactHost::new(store, Vec::new(), None));
        Self::with_artifact_host(config, approvals, artifacts)
    }

    /// Use a caller-configured native artifact host (for preview roots, the
    /// bound loopback port, or the desktop artifact-saved event). The sidecar
    /// receives only its narrow typed host callbacks, not this owner itself.
    pub fn with_artifact_host(
        config: BrowserSidecarConfig,
        approvals: BrowserApprovalService,
        artifacts: Arc<NativeBrowserArtifactHost>,
    ) -> Self {
        Self::with_artifact_host_factory(approvals, artifacts, move || Ok(config.clone()))
    }

    /// Defer trusted resource discovery and current-settings capture until the
    /// first action actually needs Node. A successful spawn calls the factory
    /// once; a failed spawn may be retried by a later action. Host callbacks
    /// are attached only after the caller's config succeeds.
    pub fn with_artifact_host_factory(
        approvals: BrowserApprovalService,
        artifacts: Arc<NativeBrowserArtifactHost>,
        factory: impl Fn() -> Result<BrowserSidecarConfig, BrowserServiceError> + Send + Sync + 'static,
    ) -> Self {
        Self::with_artifact_host_factory_and_policy(
            approvals,
            artifacts,
            Arc::new(BrowserRuntimePolicy::default),
            factory,
        )
    }

    pub fn with_artifact_host_factory_and_policy(
        approvals: BrowserApprovalService,
        artifacts: Arc<NativeBrowserArtifactHost>,
        runtime_policy: BrowserRuntimePolicyProvider,
        factory: impl Fn() -> Result<BrowserSidecarConfig, BrowserServiceError> + Send + Sync + 'static,
    ) -> Self {
        let secrets = Arc::new(BrowserSecretVault::new());
        let host = Arc::new(
            NativeBrowserSidecarHost::new(approvals.clone(), secrets.clone())
                .with_runtime_policy_provider(move || runtime_policy()),
        );
        let store = artifacts.store().clone();
        let config: BrowserSidecarConfigProvider = Arc::new(move || {
            Ok(factory()?
                .with_host(host.clone())
                .with_artifact_host(artifacts.clone()))
        });
        Self {
            config,
            state: Mutex::new(RuntimeState::default()),
            store,
            approvals,
            secrets,
        }
    }

    pub fn approvals(&self) -> &BrowserApprovalService {
        &self.approvals
    }

    pub fn secrets(&self) -> &Arc<BrowserSecretVault> {
        &self.secrets
    }

    pub fn artifact_store(&self) -> &Arc<BrowserArtifactStore> {
        &self.store
    }

    /// Stop accepting work, drain the current action, close the sidecar, then
    /// close the artifact index and destroy memory-only approval/secret state.
    /// A second shutdown is an idempotent no-op with no new child process.
    pub async fn shutdown(&self) -> Option<BrowserSidecarShutdown> {
        let process = {
            let mut state = self.state.lock().await;
            if state.closed {
                return None;
            }
            state.closed = true;
            state.process.take()
        };

        let shutdown = match process {
            Some(process) => Some(process.shutdown().await),
            None => None,
        };
        self.store.close();
        self.secrets.clear();
        for session_id in self.approvals.granted_session_ids() {
            self.approvals.revoke_session(&session_id);
        }
        shutdown
    }
}

#[async_trait]
impl BrowserRuntimeTransport for BrowserRuntime {
    async fn execute(
        &self,
        action: &BrowserActionDefinition,
        input: Value,
    ) -> Result<Value, BrowserServiceError> {
        // The production sidecar executes actions serially. Retaining this
        // mutex also coalesces first-action startup and prevents shutdown from
        // racing an execute onto a process that is already closing.
        let mut state = self.state.lock().await;
        if state.closed {
            return Err(BrowserServiceError::new(
                BrowserActionErrorCode::BrowserCrashed,
                "Browser runtime is shut down.",
            ));
        }
        if state.process.is_none() {
            state.process = Some(BrowserSidecarProcess::spawn((self.config)()?).await?);
        }
        let process = state.process.as_ref().ok_or_else(|| {
            BrowserServiceError::new(
                BrowserActionErrorCode::BrowserCrashed,
                "Browser sidecar process is unavailable.",
            )
        })?;
        process.execute(action, input).await
    }
}

impl Drop for BrowserRuntime {
    fn drop(&mut self) {
        // BrowserSidecarProcess is kill-on-drop as a final-owner fallback. The
        // explicit shutdown path above additionally waits, reaps, and collects
        // bounded redacted stderr.
        self.store.close();
        self.secrets.clear();
        for session_id in self.approvals.granted_session_ids() {
            self.approvals.revoke_session(&session_id);
        }
    }
}
