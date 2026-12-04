//! Main-owned browser artifacts, local-cache reads, and HTML preview grants.
//! Playwright produces documents/screenshots; this boundary owns persistence,
//! search metadata, and every path exposed to a remote caller.

use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use coterm_core::artifact_previews::ArtifactPreviewStore;
use coterm_security::{PathPolicyOptions, assert_allowed_path};
use regex::Regex;
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use url::Url;
use uuid::Uuid;

pub use crate::index::{
    BrowserIndexPage, BrowserRelatedPage, BrowserRelatedQuery, BrowserSearchResult,
};
use crate::{
    BrowserDocument, document_to_markdown,
    errors::{BrowserActionErrorCode, BrowserServiceError},
    index::{
        BrowserIndex, BrowserIndexSearch, BrowserIndexUpsert, internal_error, path_error, sha256,
    },
};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserArtifactFormat {
    Json,
    Markdown,
    Text,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BrowserScreenshotFormat {
    Png,
    Jpeg,
}

impl BrowserScreenshotFormat {
    fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpeg",
        }
    }
}

pub struct BrowserArtifactSaveInput<'a> {
    pub project_id: Option<&'a str>,
    pub document: &'a BrowserDocument,
    pub format: BrowserArtifactFormat,
    pub destination_path: Option<&'a str>,
}

#[derive(Clone, Copy)]
pub struct BrowserArtifactSearchInput<'a> {
    pub project_id: Option<&'a str>,
    pub query: &'a str,
    pub host: Option<&'a str>,
    pub limit: Option<usize>,
}

#[derive(Clone, Copy, Default)]
pub struct BrowserArtifactPaths<'a> {
    pub markdown_path: Option<&'a Path>,
    pub json_path: Option<&'a Path>,
}

pub struct BrowserArtifactStore {
    user_data_path: PathBuf,
    index: BrowserIndex,
    previews: Arc<ArtifactPreviewStore>,
    // The original synchronous dedupe check and asynchronous file write can be
    // interleaved by concurrent native callers. Serialize the whole save so a
    // URL never acquires two IDs or fails its UNIQUE constraint spuriously.
    save_lock: Mutex<()>,
}

impl BrowserArtifactStore {
    pub fn new(user_data_path: impl Into<PathBuf>) -> Self {
        Self::with_previews(user_data_path, Arc::new(ArtifactPreviewStore::default()))
    }

    pub fn with_previews(
        user_data_path: impl Into<PathBuf>,
        previews: Arc<ArtifactPreviewStore>,
    ) -> Self {
        let user_data_path = user_data_path.into();
        Self {
            index: BrowserIndex::new(user_data_path.join("browser-index.sqlite")),
            user_data_path,
            previews,
            save_lock: Mutex::new(()),
        }
    }

    pub fn close(&self) {
        self.index.close();
    }

    pub async fn save(
        &self,
        input: BrowserArtifactSaveInput<'_>,
    ) -> Result<PathBuf, BrowserServiceError> {
        let _save = self.save_lock.lock().await;
        let host = document_host(input.document)?;
        let directory = self.destination(input.destination_path, &host).await?;
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|_| internal_error())?;
        let sha256 = sha256(&input.document.text);
        let existing = self.index.find_by_url(&input.document.source.final_url)?;
        if let Some(existing) = &existing
            && existing.sha256 == sha256
            && input.destination_path.is_none()
            && self.index.links_match(
                &existing.id,
                &input.document.source.final_url,
                input.document,
            )?
        {
            self.index.upsert_page(index_upsert(
                input.document,
                &host,
                &sha256,
                &existing.md_path,
                input.project_id,
            ))?;
            let markdown = PathBuf::from(&existing.md_path);
            if input.format == BrowserArtifactFormat::Json {
                let json = markdown.with_extension("json");
                self.check_internal_destination(&json, &[]).await?;
                let data =
                    serde_json::to_vec_pretty(input.document).map_err(|_| internal_error())?;
                write(&json, &data).await?;
                return Ok(json);
            }
            return Ok(markdown);
        }
        let slug = sanitize_segment(if input.document.source.title.is_empty() {
            "page"
        } else {
            &input.document.source.title
        });
        let slug = slug.chars().take(80).collect::<String>();
        let stem = existing.map_or_else(
            || {
                format!(
                    "{}-{}",
                    if slug.is_empty() { "page" } else { &slug },
                    &Uuid::new_v4().to_string()[..8]
                )
            },
            |existing| existing.id,
        );
        let markdown_path = directory.join(format!("{stem}.md"));
        let json_path = directory.join(format!("{stem}.json"));
        write(
            &markdown_path,
            document_to_markdown(input.document).as_bytes(),
        )
        .await?;
        if input.format == BrowserArtifactFormat::Json {
            let json = serde_json::to_vec_pretty(input.document).map_err(|_| internal_error())?;
            write(&json_path, &json).await?;
        }
        let markdown = markdown_path.to_string_lossy().into_owned();
        self.index.upsert_page(index_upsert(
            input.document,
            &host,
            &sha256,
            &markdown,
            input.project_id,
        ))?;
        Ok(if input.format == BrowserArtifactFormat::Json {
            json_path
        } else {
            markdown_path
        })
    }

    pub async fn save_screenshot(
        &self,
        data: &[u8],
        page_url: &str,
        title: &str,
        extension: BrowserScreenshotFormat,
    ) -> Result<PathBuf, BrowserServiceError> {
        let host = Url::parse(page_url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_owned))
            .unwrap_or_else(|| "page".to_owned());
        let directory = self
            .user_data_path
            .join("browser-cache")
            .join(sanitize_segment(&host));
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|_| internal_error())?;
        let title = sanitize_segment(if title.is_empty() {
            "screenshot"
        } else {
            title
        });
        let title = title.chars().take(60).collect::<String>();
        let stamp = chrono::Utc::now()
            .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
            .replace([':', '.'], "-");
        let path = directory.join(format!(
            "{}-{stamp}-{}.{}",
            if title.is_empty() {
                "screenshot"
            } else {
                &title
            },
            &Uuid::new_v4().to_string()[..8],
            extension.extension(),
        ));
        write(&path, data).await?;
        Ok(path)
    }

    pub async fn add_document(
        &self,
        project_id: Option<&str>,
        document: &BrowserDocument,
        paths: Option<BrowserArtifactPaths<'_>>,
    ) -> Result<(), BrowserServiceError> {
        self.add_document_with_roots(project_id, document, paths, &[])
            .await
    }

    /// `approved_roots` comes from the trusted runtime (project workspace or
    /// chosen output directory), never from an agent-supplied JSON-RPC path.
    pub async fn add_document_with_roots(
        &self,
        project_id: Option<&str>,
        document: &BrowserDocument,
        paths: Option<BrowserArtifactPaths<'_>>,
        approved_roots: &[PathBuf],
    ) -> Result<(), BrowserServiceError> {
        let _save = self.save_lock.lock().await;
        let host = document_host(document)?;
        let sha256 = sha256(&document.text);
        let existing = self.index.find_by_url(&document.source.final_url)?;
        if let Some(existing) = &existing
            && existing.sha256 == sha256
            && paths.is_none()
            && self
                .index
                .links_match(&existing.id, &document.source.final_url, document)?
        {
            self.index.upsert_page(index_upsert(
                document,
                &host,
                &sha256,
                &existing.md_path,
                project_id,
            ))?;
            return Ok(());
        }
        let markdown_path = match paths.and_then(|paths| paths.markdown_path) {
            Some(path) => {
                self.check_internal_destination(path, approved_roots)
                    .await?;
                path.to_path_buf()
            }
            None => self
                .user_data_path
                .join("browser-cache")
                .join(&host)
                .join(format!(
                    "{}.md",
                    existing.as_ref().map_or_else(
                        || Uuid::new_v4().to_string()[..8].to_owned(),
                        |page| page.id.clone()
                    ),
                )),
        };
        let json_path = paths.and_then(|paths| paths.json_path);
        if let Some(path) = json_path {
            self.check_internal_destination(path, approved_roots)
                .await?;
        }
        write(&markdown_path, document_to_markdown(document).as_bytes()).await?;
        if let Some(path) = json_path {
            let json = serde_json::to_vec_pretty(document).map_err(|_| internal_error())?;
            write(path, &json).await?;
        }
        let markdown = markdown_path.to_string_lossy().into_owned();
        self.index.upsert_page(index_upsert(
            document, &host, &sha256, &markdown, project_id,
        ))?;
        Ok(())
    }

    pub fn search(&self, input: BrowserArtifactSearchInput<'_>) -> Vec<BrowserSearchResult> {
        self.index.search(BrowserIndexSearch {
            query: input.query,
            host: input.host,
            project_id: input.project_id,
            limit: input.limit,
        })
    }

    pub fn related(&self, input: BrowserRelatedQuery<'_>) -> Vec<BrowserRelatedPage> {
        self.index.related(input)
    }

    pub async fn read(&self, path: &str) -> Result<String, BrowserServiceError> {
        let path =
            assert_allowed_path(path, &PathPolicyOptions::new([self.user_data_path.clone()]))
                .await
                .map_err(path_error)?;
        tokio::fs::read_to_string(path)
            .await
            .map_err(|_| internal_error())
    }

    /// Reuse Coterm's existing ten-minute/32-entry directory grants. No
    /// listener is opened here; `coterm-web` remains the sole preview server.
    pub async fn preview_local_file(
        &self,
        path: &str,
        loopback_port: Option<u16>,
        preview_roots: &[PathBuf],
    ) -> Result<String, BrowserServiceError> {
        let Some(port) = loopback_port.filter(|port| *port != 0) else {
            return Err(BrowserServiceError::policy_denied(
                "Local preview needs Coterm's web server to be running.",
            ));
        };
        if preview_roots.is_empty() {
            return Err(BrowserServiceError::policy_denied(
                "No directory is approved for local preview.",
            ));
        }
        let path = assert_allowed_path(
            path,
            &PathPolicyOptions::new(preview_roots.iter().map(PathBuf::from)),
        )
        .await
        .map_err(path_error)?;
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default();
        if !matches!(extension.to_ascii_lowercase().as_str(), "html" | "htm") {
            return Err(BrowserServiceError::policy_denied(
                "Local preview is limited to .html files.",
            ));
        }
        let parent = path.parent().ok_or_else(internal_error)?;
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(internal_error)?;
        let token = self.previews.mint_html_grant(parent.to_path_buf());
        let mut url = Url::parse(&format!(
            "http://127.0.0.1:{port}/artifact-preview/{token}/"
        ))
        .map_err(|_| internal_error())?;
        url.path_segments_mut()
            .map_err(|_| internal_error())?
            .pop_if_empty()
            .push(name);
        Ok(url.to_string())
    }

    async fn destination(
        &self,
        destination_path: Option<&str>,
        host: &str,
    ) -> Result<PathBuf, BrowserServiceError> {
        let Some(destination) = destination_path else {
            return Ok(self.user_data_path.join("browser-cache").join(host));
        };
        let path = PathBuf::from(destination);
        if !path.is_absolute() {
            return Err(BrowserServiceError::policy_denied(
                "Browser artifact destination must be absolute.",
            ));
        }
        assert_allowed_path(
            destination,
            &PathPolicyOptions::new([self.user_data_path.clone()]).allow_missing(),
        )
        .await
        .map_err(path_error)
    }

    async fn check_internal_destination(
        &self,
        path: &Path,
        approved_roots: &[PathBuf],
    ) -> Result<(), BrowserServiceError> {
        if !path.is_absolute() {
            return Err(BrowserServiceError::policy_denied(
                "Browser artifact destination must be absolute.",
            ));
        }
        let text = path.to_str().ok_or_else(|| {
            BrowserServiceError::policy_denied("Browser artifact destination must be valid UTF-8.")
        })?;
        assert_allowed_path(
            text,
            &PathPolicyOptions::new(
                std::iter::once(self.user_data_path.clone()).chain(approved_roots.iter().cloned()),
            )
            .allow_missing(),
        )
        .await
        .map_err(path_error)?;
        Ok(())
    }
}

fn index_upsert<'a>(
    document: &'a BrowserDocument,
    host: &'a str,
    sha256: &'a str,
    markdown_path: &'a str,
    project_id: Option<&'a str>,
) -> BrowserIndexUpsert<'a> {
    BrowserIndexUpsert {
        url: &document.source.final_url,
        host,
        title: &document.source.title,
        sha256,
        md_path: markdown_path,
        text_len: document.text.encode_utf16().count(),
        project_id,
        document,
    }
}

fn document_host(document: &BrowserDocument) -> Result<String, BrowserServiceError> {
    let url = Url::parse(&document.source.final_url).map_err(|_| {
        BrowserServiceError::new(
            BrowserActionErrorCode::InvalidInput,
            "Browser document URL is invalid.",
        )
    })?;
    Ok(url
        .host_str()
        .map(sanitize_segment)
        .unwrap_or_else(|| "page".to_owned()))
}

fn sanitize_segment(value: &str) -> String {
    static SAFE: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"[^A-Za-z0-9._-]+").unwrap());
    let basename = Path::new(value)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let result = SAFE.replace_all(basename, "-").trim_matches('-').to_owned();
    if result.is_empty() {
        "page".to_owned()
    } else {
        result
    }
}

async fn write(path: &Path, data: &[u8]) -> Result<(), BrowserServiceError> {
    if let Some(parent) = path.parent() {
        tokio::fs::create_dir_all(parent)
            .await
            .map_err(|_| internal_error())?;
    }
    tokio::fs::write(path, data)
        .await
        .map_err(|_| internal_error())
}
