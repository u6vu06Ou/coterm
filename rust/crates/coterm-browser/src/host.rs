//! Host-only services exposed to the sidecar during one validated action.
//!
//! The sidecar can ask for a consent decision, resolve/consume an opaque secret
//! reference, or report that a session closed. It cannot enumerate
//! grants/secrets, request arbitrary grants, access the broker directly, or
//! choose another host service. Plaintext exists only in the individual callback
//! response and is never logged by this boundary.

use std::sync::Arc;

use async_trait::async_trait;
use serde::Serialize;

use crate::{
    BrowserActionErrorCode, BrowserApprovalRequest, BrowserApprovalService, BrowserSecretVault,
    BrowserServiceError, BrowserWindowPlacement,
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserApprovalOutcome {
    pub approved: bool,
    pub session_granted: bool,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BrowserRuntimePolicy {
    pub allow_private_network: bool,
    pub allow_hosts: Vec<String>,
    pub loopback_port: Option<u16>,
    /// Trusted host policy, refreshed per action rather than accepted in input.
    pub popout_window: bool,
    pub new_session_auto_grant: bool,
    pub window_placement: Option<BrowserWindowPlacement>,
}

pub type BrowserRuntimePolicyProvider = Arc<dyn Fn() -> BrowserRuntimePolicy + Send + Sync>;

#[async_trait]
pub trait BrowserSidecarHost: Send + Sync + 'static {
    async fn request_approval(
        &self,
        request: BrowserApprovalRequest,
    ) -> Result<BrowserApprovalOutcome, BrowserServiceError>;

    async fn resolve_secret(&self, secret_ref: &str) -> Result<String, BrowserServiceError>;

    async fn consume_secret(&self, secret_ref: &str) -> Result<String, BrowserServiceError>;

    async fn session_closed(&self, session_id: &str) -> Result<(), BrowserServiceError>;

    /// Only the original runtime's post-create hook may request this grant.
    /// Minimal/test hosts fail closed instead of offering a generic grant API.
    async fn grant_new_session(&self, _session_id: &str) -> Result<(), BrowserServiceError> {
        Err(BrowserServiceError::new(
            BrowserActionErrorCode::PolicyDenied,
            "Browser session grants are unavailable.",
        ))
    }

    /// Refreshed immediately before each action; the sidecar never reads app
    /// settings or chooses its own network authority. Defaults fail closed for
    /// test/minimal hosts that only provide approval and secret callbacks.
    async fn runtime_policy(&self) -> Result<BrowserRuntimePolicy, BrowserServiceError> {
        Ok(BrowserRuntimePolicy::default())
    }
}

#[derive(Clone)]
pub struct NativeBrowserSidecarHost {
    approvals: BrowserApprovalService,
    secrets: Arc<BrowserSecretVault>,
    runtime_policy: Option<BrowserRuntimePolicyProvider>,
}

impl NativeBrowserSidecarHost {
    pub fn new(approvals: BrowserApprovalService, secrets: Arc<BrowserSecretVault>) -> Self {
        Self {
            approvals,
            secrets,
            runtime_policy: None,
        }
    }

    #[must_use]
    pub fn with_runtime_policy_provider(
        mut self,
        provider: impl Fn() -> BrowserRuntimePolicy + Send + Sync + 'static,
    ) -> Self {
        self.runtime_policy = Some(Arc::new(provider));
        self
    }
}

#[async_trait]
impl BrowserSidecarHost for NativeBrowserSidecarHost {
    async fn request_approval(
        &self,
        request: BrowserApprovalRequest,
    ) -> Result<BrowserApprovalOutcome, BrowserServiceError> {
        let session_id = request.session_id.clone();
        let approved = self.approvals.request(request).await?;
        Ok(BrowserApprovalOutcome {
            approved,
            session_granted: self.approvals.is_session_granted(&session_id),
        })
    }

    async fn resolve_secret(&self, secret_ref: &str) -> Result<String, BrowserServiceError> {
        self.secrets.resolve(secret_ref)
    }

    async fn consume_secret(&self, secret_ref: &str) -> Result<String, BrowserServiceError> {
        self.secrets.consume(secret_ref)
    }

    async fn session_closed(&self, session_id: &str) -> Result<(), BrowserServiceError> {
        self.approvals.revoke_session(session_id);
        Ok(())
    }

    async fn grant_new_session(&self, session_id: &str) -> Result<(), BrowserServiceError> {
        self.approvals.grant_session(session_id);
        Ok(())
    }

    async fn runtime_policy(&self) -> Result<BrowserRuntimePolicy, BrowserServiceError> {
        Ok(self
            .runtime_policy
            .as_ref()
            .map_or_else(BrowserRuntimePolicy::default, |provider| provider()))
    }
}

pub(crate) struct RejectingBrowserSidecarHost;

#[async_trait]
impl BrowserSidecarHost for RejectingBrowserSidecarHost {
    async fn request_approval(
        &self,
        _: BrowserApprovalRequest,
    ) -> Result<BrowserApprovalOutcome, BrowserServiceError> {
        Ok(BrowserApprovalOutcome {
            approved: false,
            session_granted: false,
        })
    }

    async fn resolve_secret(&self, _: &str) -> Result<String, BrowserServiceError> {
        Err(secret_unavailable())
    }

    async fn consume_secret(&self, _: &str) -> Result<String, BrowserServiceError> {
        Err(secret_unavailable())
    }

    async fn session_closed(&self, _: &str) -> Result<(), BrowserServiceError> {
        Ok(())
    }
}

fn secret_unavailable() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::SecretUnavailable,
        "Secret is unavailable.",
    )
}
