//! Native browser automation boundaries.
//!
//! The optional Node/Playwright process is a runtime sidecar. URL policy,
//! approval consent, opaque secret handles, and document conversion stay in the
//! main-owned Rust process; Playwright never becomes a desktop dependency.

mod action_registry;
mod approvals;
mod artifact_host;
mod artifacts;
mod errors;
mod host;
mod index;
mod markdown;
mod policy;
mod resources;
mod runtime;
mod secrets;
mod sidecar;
mod sidecar_process;
mod window_placement;

pub use action_registry::{
    BROWSER_BATCH_MAX_STEPS, BROWSER_BATCH_STEP_ERROR_MAX_CHARS,
    BROWSER_BATCH_STEP_RESULT_MAX_CHARS, BROWSER_BATCH_TIMEOUT_MS, BrowserActionDefinition,
    BrowserActionTier, BrowserActionTransport, BrowserApproval, BrowserDispatcher,
    BrowserFeatureGates, BrowserMutability, BrowserMutationQuota, BrowserRuntimeTransport,
    browser_action_registry, browser_locator_strategies, find_browser_action,
};
pub use approvals::{ApprovalMode, BrowserApprovalRequest, BrowserApprovalService};
pub use artifact_host::{
    BROWSER_ARTIFACT_CALLBACK_LIMIT, BROWSER_SCREENSHOT_MAX_BYTES, BrowserArtifactAddRequest,
    BrowserArtifactHost, BrowserArtifactPathsRequest, BrowserArtifactRelatedRequest,
    BrowserArtifactSaveRequest, BrowserArtifactSaved, BrowserArtifactSavedListener,
    BrowserArtifactSearchRequest, BrowserLoopbackPortProvider, BrowserPreviewRequest,
    BrowserPreviewResult, BrowserPreviewRootsProvider, BrowserScreenshotSaveRequest,
    NativeBrowserArtifactHost,
};
pub use artifacts::{
    BrowserArtifactFormat, BrowserArtifactPaths, BrowserArtifactSaveInput,
    BrowserArtifactSearchInput, BrowserArtifactStore, BrowserIndexPage, BrowserRelatedPage,
    BrowserRelatedQuery, BrowserScreenshotFormat, BrowserSearchResult,
};
pub use errors::{
    BROWSER_CAPTCHA_SUGGESTIONS, BrowserActionErrorCode, BrowserServiceError, browser_error_code,
};
pub use host::{
    BrowserApprovalOutcome, BrowserRuntimePolicy, BrowserRuntimePolicyProvider, BrowserSidecarHost,
    NativeBrowserSidecarHost,
};
pub use index::{BrowserChunk, BrowserIndex, BrowserIndexSearch, BrowserIndexUpsert};
pub use markdown::{
    BrowserDocument, BrowserDocumentSource, BrowserFormSummary, BrowserHeading, BrowserImage,
    BrowserLink, BrowserList, BrowserTable, BrowserTextBlock, HtmlToMarkdownResult,
    document_to_markdown, document_to_markdown_with_limit, html_to_markdown,
};
pub use policy::{
    BrowserNetworkPolicy, BrowserRiskLevel, browser_risk, is_private_hostname, parse_allowed_hosts,
    validate_browser_request_url, validate_browser_url, validate_profile_id,
};
pub use resources::{BROWSER_PLAYWRIGHT_VERSION, BrowserSidecarResources};
pub use runtime::{BrowserRuntime, BrowserSidecarConfigProvider};
pub use secrets::BrowserSecretVault;
pub use sidecar::{BrowserSidecarClient, SIDECAR_LINE_LIMIT, SIDECAR_PROTOCOL_VERSION};
pub use sidecar_process::{BrowserSidecarConfig, BrowserSidecarProcess, BrowserSidecarShutdown};
pub use window_placement::{
    BrowserDisplay, BrowserWindowPlacement, BrowserWindowPlacementProvider,
    compute_agent_browser_window_placement,
};
