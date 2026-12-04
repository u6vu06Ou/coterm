//! Native artifact services exposed to the optional browser sidecar.
//!
//! Playwright may ask this narrow host to persist a document or screenshot,
//! query the native index, mint a local-preview grant, or publish screenshot
//! metadata. It never receives the store, SQLite connection, preview token
//! store, or an arbitrary filesystem operation. All path policy and persistence
//! stay in `BrowserArtifactStore`.

use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};

use crate::{
    BrowserArtifactFormat, BrowserArtifactPaths, BrowserArtifactSaveInput,
    BrowserArtifactSearchInput, BrowserArtifactStore, BrowserDocument, BrowserRelatedPage,
    BrowserRelatedQuery, BrowserScreenshotFormat, BrowserSearchResult, BrowserServiceError,
    errors::BrowserActionErrorCode,
};

pub const BROWSER_SCREENSHOT_MAX_BYTES: usize = 10_000_000;
pub const BROWSER_ARTIFACT_CALLBACK_LIMIT: usize = 16_000_000;
const PENDING_SCREENSHOT_EVENTS: usize = 64;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserArtifactSaveRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    pub document: BrowserDocument,
    pub format: BrowserArtifactFormat,
    #[serde(default)]
    pub destination_path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserArtifactPathsRequest {
    #[serde(default)]
    pub markdown_path: Option<String>,
    #[serde(default)]
    pub json_path: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserArtifactAddRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    pub document: BrowserDocument,
    #[serde(default)]
    pub paths: Option<BrowserArtifactPathsRequest>,
    /// The schema is versioned independently of page rows. As in the original,
    /// this label is accepted but not used as a search filter.
    #[serde(default)]
    pub crawl_id: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserScreenshotSaveRequest {
    /// Base64 is confined to this transport. Screenshot bytes never enter an
    /// action event or log message.
    pub data: String,
    pub page_url: String,
    pub title: String,
    #[serde(default = "default_screenshot_format")]
    pub extension: BrowserScreenshotFormat,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserArtifactSearchRequest {
    #[serde(default)]
    pub project_id: Option<String>,
    pub query: String,
    #[serde(default)]
    pub host: Option<String>,
    /// Kept for the original input contract. The original store ignores it.
    #[serde(default)]
    pub crawl_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserArtifactRelatedRequest {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub page_id: Option<String>,
    #[serde(default)]
    pub same_host_only: bool,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserPreviewRequest {
    pub path: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserPreviewResult {
    pub url: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Deserialize, Serialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
pub struct BrowserArtifactSaved {
    pub path: String,
    pub page_url: String,
    pub title: String,
    pub saved_at: String,
}

#[async_trait]
pub trait BrowserArtifactHost: Send + Sync + 'static {
    async fn save_artifact(
        &self,
        request: BrowserArtifactSaveRequest,
    ) -> Result<String, BrowserServiceError>;

    async fn add_document(
        &self,
        request: BrowserArtifactAddRequest,
    ) -> Result<(), BrowserServiceError>;

    async fn save_screenshot(
        &self,
        request: BrowserScreenshotSaveRequest,
    ) -> Result<String, BrowserServiceError>;

    async fn search_artifacts(
        &self,
        request: BrowserArtifactSearchRequest,
    ) -> Result<Vec<BrowserSearchResult>, BrowserServiceError>;

    async fn related_artifacts(
        &self,
        request: BrowserArtifactRelatedRequest,
    ) -> Result<Vec<BrowserRelatedPage>, BrowserServiceError>;

    async fn preview_local_file(
        &self,
        request: BrowserPreviewRequest,
    ) -> Result<BrowserPreviewResult, BrowserServiceError>;

    async fn artifact_saved(
        &self,
        artifact: BrowserArtifactSaved,
    ) -> Result<(), BrowserServiceError>;
}

pub type BrowserArtifactSavedListener = Arc<dyn Fn(BrowserArtifactSaved) + Send + Sync>;
pub type BrowserPreviewRootsProvider = Arc<dyn Fn() -> Vec<PathBuf> + Send + Sync>;
pub type BrowserLoopbackPortProvider = Arc<dyn Fn() -> Option<u16> + Send + Sync>;

struct PendingScreenshot {
    path: String,
    page_url: String,
    title: String,
}

pub struct NativeBrowserArtifactHost {
    store: Arc<BrowserArtifactStore>,
    preview_roots: BrowserPreviewRootsProvider,
    loopback_port: BrowserLoopbackPortProvider,
    artifact_saved_listener: Option<BrowserArtifactSavedListener>,
    pending_screenshots: Mutex<VecDeque<PendingScreenshot>>,
}

impl NativeBrowserArtifactHost {
    pub fn new(
        store: Arc<BrowserArtifactStore>,
        preview_roots: Vec<PathBuf>,
        loopback_port: Option<u16>,
    ) -> Self {
        Self {
            store,
            preview_roots: Arc::new(move || preview_roots.clone()),
            loopback_port: Arc::new(move || loopback_port),
            artifact_saved_listener: None,
            pending_screenshots: Mutex::new(VecDeque::new()),
        }
    }

    /// Resolve preview authority at each use: the desktop web port is not known
    /// until after bind, and projects may be added or removed during the app's
    /// lifetime. Neither provider is exposed to the sidecar.
    pub fn with_dynamic_environment(
        mut self,
        preview_roots: BrowserPreviewRootsProvider,
        loopback_port: BrowserLoopbackPortProvider,
    ) -> Self {
        self.preview_roots = preview_roots;
        self.loopback_port = loopback_port;
        self
    }

    #[must_use]
    pub fn with_artifact_saved_listener(mut self, listener: BrowserArtifactSavedListener) -> Self {
        self.artifact_saved_listener = Some(listener);
        self
    }

    pub fn store(&self) -> &Arc<BrowserArtifactStore> {
        &self.store
    }
}

#[async_trait]
impl BrowserArtifactHost for NativeBrowserArtifactHost {
    async fn save_artifact(
        &self,
        request: BrowserArtifactSaveRequest,
    ) -> Result<String, BrowserServiceError> {
        let path = self
            .store
            .save(BrowserArtifactSaveInput {
                project_id: request.project_id.as_deref(),
                document: &request.document,
                format: request.format,
                destination_path: request.destination_path.as_deref(),
            })
            .await?;
        path_string(path)
    }

    async fn add_document(
        &self,
        request: BrowserArtifactAddRequest,
    ) -> Result<(), BrowserServiceError> {
        let _crawl_id = request.crawl_id;
        let paths = request.paths.as_ref();
        self.store
            .add_document_with_roots(
                request.project_id.as_deref(),
                &request.document,
                paths.map(|paths| BrowserArtifactPaths {
                    markdown_path: paths.markdown_path.as_deref().map(std::path::Path::new),
                    json_path: paths.json_path.as_deref().map(std::path::Path::new),
                }),
                &(self.preview_roots)(),
            )
            .await
    }

    async fn save_screenshot(
        &self,
        request: BrowserScreenshotSaveRequest,
    ) -> Result<String, BrowserServiceError> {
        // 4/3 base64 expansion plus JSON envelope remains below the separate
        // 16 MB artifact-callback transport ceiling.
        if request.data.len() > BROWSER_SCREENSHOT_MAX_BYTES.div_ceil(3) * 4 {
            return Err(screenshot_too_large());
        }
        let data = STANDARD.decode(request.data).map_err(|_| {
            BrowserServiceError::new(
                BrowserActionErrorCode::InvalidInput,
                "Screenshot data is invalid.",
            )
        })?;
        if data.len() > BROWSER_SCREENSHOT_MAX_BYTES {
            return Err(screenshot_too_large());
        }
        let path = self
            .store
            .save_screenshot(&data, &request.page_url, &request.title, request.extension)
            .await?;
        let path = path_string(path)?;
        let mut pending = lock(&self.pending_screenshots);
        if pending.len() == PENDING_SCREENSHOT_EVENTS {
            pending.pop_front();
        }
        pending.push_back(PendingScreenshot {
            path: path.clone(),
            page_url: request.page_url,
            title: request.title,
        });
        drop(pending);
        Ok(path)
    }

    async fn search_artifacts(
        &self,
        request: BrowserArtifactSearchRequest,
    ) -> Result<Vec<BrowserSearchResult>, BrowserServiceError> {
        let _crawl_id = request.crawl_id;
        Ok(self.store.search(BrowserArtifactSearchInput {
            project_id: request.project_id.as_deref(),
            query: &request.query,
            host: request.host.as_deref(),
            limit: request.limit,
        }))
    }

    async fn related_artifacts(
        &self,
        request: BrowserArtifactRelatedRequest,
    ) -> Result<Vec<BrowserRelatedPage>, BrowserServiceError> {
        Ok(self.store.related(BrowserRelatedQuery {
            url: request.url.as_deref(),
            page_id: request.page_id.as_deref(),
            same_host_only: request.same_host_only,
            limit: request.limit,
        }))
    }

    async fn preview_local_file(
        &self,
        request: BrowserPreviewRequest,
    ) -> Result<BrowserPreviewResult, BrowserServiceError> {
        Ok(BrowserPreviewResult {
            url: self
                .store
                .preview_local_file(
                    &request.path,
                    (self.loopback_port)(),
                    &(self.preview_roots)(),
                )
                .await?,
        })
    }

    async fn artifact_saved(
        &self,
        artifact: BrowserArtifactSaved,
    ) -> Result<(), BrowserServiceError> {
        // Only metadata belonging to a screenshot this host actually saved can
        // become a renderer/live event. Consuming it here prevents replay.
        let mut pending = lock(&self.pending_screenshots);
        let position = pending
            .iter()
            .position(|pending| {
                pending.path == artifact.path
                    && pending.page_url == artifact.page_url
                    && pending.title == artifact.title
            })
            .ok_or_else(|| {
                BrowserServiceError::new(
                    BrowserActionErrorCode::InvalidInput,
                    "Browser screenshot event does not match a saved artifact.",
                )
            })?;
        pending.remove(position);
        drop(pending);
        if let Some(listener) = &self.artifact_saved_listener {
            listener(artifact);
        }
        Ok(())
    }
}

fn default_screenshot_format() -> BrowserScreenshotFormat {
    BrowserScreenshotFormat::Png
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn path_string(path: PathBuf) -> Result<String, BrowserServiceError> {
    path.into_os_string().into_string().map_err(|_| {
        BrowserServiceError::new(
            BrowserActionErrorCode::InternalError,
            "Browser artifact path is not valid UTF-8.",
        )
    })
}

fn screenshot_too_large() -> BrowserServiceError {
    BrowserServiceError::new(
        BrowserActionErrorCode::PermissionDenied,
        "Screenshot exceeds the size limit.",
    )
}
