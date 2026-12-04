//! Workspace explorer operations and guarded desktop path integration.
//!
//! Every renderer-provided workspace path is resolved through the shared path
//! policy before filesystem or OS access. Executable-looking links are revealed
//! rather than launched, and deletion always goes to the platform trash.

#[cfg(windows)]
use std::ffi::OsString;
use std::{
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Arc, Mutex, MutexGuard},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use coterm_security::{
    NoConsoleWindow, PathPolicyOptions, assert_allowed_path, assert_existing_path,
    sanitized_child_environment,
};
use coterm_storage::{Repository, StorageError};
use regex::Regex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use uuid::Uuid;

use crate::{
    WorkspaceError, WorkspaceOperations, WorkspaceResult,
    artifact_previews::{ArtifactPreviewStore, OfficePreviewKind},
    office_preview::{parse_presentation, parse_spreadsheet},
};

const MAX_LIST_ENTRIES: usize = 500;
const MAX_SEARCH_RESULTS: usize = 300;
const MAX_SEARCH_DEPTH: usize = 64;
const TEXT_ARTIFACT_LIMIT: u64 = 2_000_000;
const IMAGE_AND_PDF_ARTIFACT_LIMIT: u64 = 20_000_000;
const VIDEO_ARTIFACT_LIMIT: u64 = 50_000_000;
const SPREADSHEET_ARTIFACT_LIMIT: u64 = 25_000_000;
const EXECUTABLE_EXTENSIONS: &[&str] = &[
    ".exe", ".bat", ".cmd", ".com", ".msi", ".scr", ".ps1", ".psm1", ".vbs", ".vbe", ".jse",
    ".wsf", ".wsh", ".hta", ".cpl", ".jar", ".reg", ".lnk", ".pif",
];

/// Host integration is injectable so path policy and launch decisions can be
/// tested without opening windows or touching the real desktop trash.
pub trait WorkspaceShell: Send + Sync {
    fn trash(&self, path: &Path) -> Result<(), String>;
    fn reveal(&self, path: &Path) -> Result<(), String>;
    fn open(&self, path: &Path) -> Result<(), String>;
}

#[derive(Clone, Default)]
pub struct PlatformWorkspaceShell;

#[derive(Clone)]
pub struct WorkspaceFiles {
    repository: Arc<Mutex<Repository>>,
    shell: Arc<dyn WorkspaceShell>,
    previews: Arc<ArtifactPreviewStore>,
    web_port: Arc<dyn Fn() -> Option<u16> + Send + Sync>,
}

#[derive(Clone, Copy)]
enum ShellAction {
    Trash,
    Reveal,
    Open,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceEntry {
    name: String,
    path: String,
    #[serde(rename = "type")]
    entry_type: &'static str,
    relative_path: String,
}

impl WorkspaceEntry {
    fn new(root: &Path, path: &Path, kind: &'static str) -> WorkspaceResult<Self> {
        let relative = path.strip_prefix(root).unwrap_or(path);
        Ok(Self {
            name: path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default(),
            path: unicode_path(path)?,
            entry_type: kind,
            relative_path: relative_path_string(relative)?,
        })
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceSearchEntry {
    #[serde(flatten)]
    entry: WorkspaceEntry,
    score: i32,
}

impl WorkspaceFiles {
    pub fn new(operations: &WorkspaceOperations) -> Self {
        Self {
            repository: operations.repository_handle(),
            shell: Arc::new(PlatformWorkspaceShell),
            previews: operations.artifact_previews(),
            web_port: Arc::new(|| None),
        }
    }

    pub fn with_shell(operations: &WorkspaceOperations, shell: Arc<dyn WorkspaceShell>) -> Self {
        Self {
            repository: operations.repository_handle(),
            shell,
            previews: operations.artifact_previews(),
            web_port: Arc::new(|| None),
        }
    }

    /// Supply the already-bound loopback web server port when P5 owns one.
    /// Until then HTML keeps its raw-text sandbox fallback and no unusable grant
    /// or placeholder URL is produced.
    pub fn with_web_port(
        mut self,
        provider: impl Fn() -> Option<u16> + Send + Sync + 'static,
    ) -> Self {
        self.web_port = Arc::new(provider);
        self
    }

    pub async fn list_workspace(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorkspaceListInput = parse(input)?;
        let root = self.workspace_root(&input.project_id).await?;
        let directory = match input.path {
            Some(path) => self.allowed_existing(&path, &root).await?,
            None => root.clone(),
        };
        if entry_kind(&directory).await? != "directory" {
            return Err(invalid_operation("Workspace listing requires a directory."));
        }
        let entries = list_workspace_entries(&root, &directory).await?;
        json_value(entries)
    }

    pub async fn search_workspace(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorkspaceSearchInputWire = parse(input)?;
        if input.query.encode_utf16().count() > 500
            || input
                .max_results
                .is_some_and(|limit| !(1..=300).contains(&limit))
        {
            return Err(WorkspaceError::InvalidInput("Invalid workspace input."));
        }
        let root = self.workspace_root(&input.project_id).await?;
        let entries = search_workspace_entries(&root, &input).await?;
        json_value(entries)
    }

    pub async fn rename_workspace(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorkspaceRenameInput = parse(input)?;
        let root = self.workspace_root(&input.project_id).await?;
        let source = self.allowed_existing(&input.path, &root).await?;
        let name = assert_safe_entry_name(&input.new_name)?;
        let parent = match input.new_parent_path {
            Some(path) => self.allowed_existing(&path, &root).await?,
            None => source
                .parent()
                .map(Path::to_path_buf)
                .ok_or(WorkspaceError::InvalidInput("Invalid workspace input."))?,
        };
        if entry_kind(&parent).await? != "directory" {
            return Err(invalid_operation("Rename destination must be a directory."));
        }
        if parent != source && parent.starts_with(&source) {
            return Err(invalid_operation("An entry cannot be moved into itself."));
        }
        let target = self.allowed_missing(parent.join(name), &root).await?;
        if path_key(&source) == path_key(&root) {
            return Err(invalid_operation("The workspace root cannot be renamed."));
        }
        ensure_missing(&target).await?;
        tokio::fs::rename(&source, &target)
            .await
            .map_err(io_error("Unable to rename the workspace entry."))?;
        let kind = entry_kind(&target).await?;
        json_value(WorkspaceEntry::new(&root, &target, kind)?)
    }

    pub async fn create_workspace_file(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorkspaceCreateInput = parse(input)?;
        let root = self.workspace_root(&input.project_id).await?;
        let parent = self.create_parent(&root, input.parent_path).await?;
        let name = assert_safe_entry_name(&input.name)?;
        let target = self.allowed_missing(parent.join(name), &root).await?;
        ensure_missing(&target).await?;
        tokio::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(&target)
            .await
            .map_err(io_error("Unable to create the workspace file."))?;
        json_value(WorkspaceEntry::new(&root, &target, "file")?)
    }

    pub async fn create_workspace_directory(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorkspaceCreateInput = parse(input)?;
        let root = self.workspace_root(&input.project_id).await?;
        let parent = self.create_parent(&root, input.parent_path).await?;
        let name = assert_safe_entry_name(&input.name)?;
        let target = self.allowed_missing(parent.join(name), &root).await?;
        ensure_missing(&target).await?;
        tokio::fs::create_dir(&target)
            .await
            .map_err(io_error("Unable to create the workspace directory."))?;
        json_value(WorkspaceEntry::new(&root, &target, "directory")?)
    }

    pub async fn duplicate_workspace(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorkspaceDuplicateInput = parse(input)?;
        let root = self.workspace_root(&input.project_id).await?;
        let source = self.allowed_existing(&input.path, &root).await?;
        if path_key(&source) == path_key(&root) {
            return Err(invalid_operation(
                "The workspace root cannot be duplicated.",
            ));
        }
        let destination = match input.destination_path {
            Some(path) => self.allowed_existing(&path, &root).await?,
            None => source
                .parent()
                .map(Path::to_path_buf)
                .ok_or(WorkspaceError::InvalidInput("Invalid workspace input."))?,
        };
        if entry_kind(&destination).await? != "directory" {
            return Err(invalid_operation(
                "Duplicate destination must be a directory.",
            ));
        }
        if destination != source && destination.starts_with(&source) {
            return Err(invalid_operation(
                "An entry cannot be duplicated into itself.",
            ));
        }
        let target = duplicate_target(&source, &destination).await?;
        let target = self.allowed_missing(target, &root).await?;
        let source_for_copy = source.clone();
        let target_for_copy = target.clone();
        tokio::task::spawn_blocking(move || {
            duplicate_entry_blocking(&source_for_copy, &target_for_copy, 0)
        })
        .await
        .map_err(|_| invalid_operation("The workspace duplicate task failed."))??;
        let kind = entry_kind(&target).await?;
        json_value(WorkspaceEntry::new(&root, &target, kind)?)
    }

    pub async fn delete_workspace(&self, input: Value) -> WorkspaceResult<Value> {
        let (root, path) = self.workspace_path(input).await?;
        if path_key(&path) == path_key(&root) {
            return Err(invalid_operation("The workspace root cannot be deleted."));
        }
        self.run_shell(path, ShellAction::Trash).await?;
        Ok(Value::Null)
    }

    pub async fn reveal_workspace(&self, input: Value) -> WorkspaceResult<Value> {
        let (_, path) = self.workspace_path(input).await?;
        self.run_shell(path, ShellAction::Reveal).await?;
        Ok(Value::Null)
    }

    pub async fn open_workspace_external(&self, input: Value) -> WorkspaceResult<Value> {
        let (_, path) = self.workspace_path(input).await?;
        self.open_or_reveal(path).await
    }

    pub async fn reveal_artifact(&self, input: Value) -> WorkspaceResult<Value> {
        let path = self.artifact_path(input).await?;
        self.run_shell(path, ShellAction::Reveal).await?;
        Ok(Value::Null)
    }

    pub async fn open_artifact_external(&self, input: Value) -> WorkspaceResult<Value> {
        let path = self.artifact_path(input).await?;
        self.open_or_reveal(path).await
    }

    pub async fn read_artifact(&self, input: Value) -> WorkspaceResult<Value> {
        // Artifact reads intentionally use the original desktop product policy:
        // the project must exist, but synced/scratch files outside its workspace
        // remain readable after shared canonical existing-path validation.
        let project_id = input["projectId"].as_str().unwrap_or_default().to_owned();
        let path = self.artifact_path(input).await?;
        let spec = artifact_spec(&path)?;
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(io_error("Unable to inspect the artifact."))?;
        if !metadata.is_file() {
            return Err(invalid_operation(match spec.content {
                ArtifactContent::Spreadsheet(_) => "Spreadsheet preview requires a file.",
                ArtifactContent::Presentation => "Presentation preview requires a file.",
                _ => "Artifact preview requires a file.",
            }));
        }
        let size = metadata.len();
        if size > spec.limit {
            return Err(invalid_operation(&match spec.content {
                ArtifactContent::Spreadsheet(_) => {
                    "Spreadsheet exceeds the 25 MB preview limit.".to_owned()
                }
                ArtifactContent::Presentation => {
                    "Presentation exceeds the 50 MB preview limit.".to_owned()
                }
                _ => format!(
                    "Artifact exceeds the {} MB preview limit.",
                    spec.limit / 1_000_000
                ),
            }));
        }
        let canonical_path = path;
        let path = unicode_path(&canonical_path)?;
        match spec.content {
            ArtifactContent::Binary => {
                let bytes = tokio::fs::read(&canonical_path)
                    .await
                    .map_err(io_error("Unable to read the artifact."))?;
                let data_url = format!(
                    "data:{};base64,{}",
                    spec.mime_type,
                    BASE64_STANDARD.encode(bytes)
                );
                Ok(json!({
                    "kind": spec.kind,
                    "mimeType": spec.mime_type,
                    "path": path,
                    "size": size,
                    "dataUrl": data_url
                }))
            }
            ArtifactContent::Text(language) => {
                let bytes = tokio::fs::read(&canonical_path)
                    .await
                    .map_err(io_error("Unable to read the artifact."))?;
                let text = String::from_utf8_lossy(&bytes);
                let mut preview = json!({
                    "kind": spec.kind,
                    "mimeType": spec.mime_type,
                    "path": path,
                    "size": size,
                    "text": text
                });
                if let Some(language) = language {
                    preview["language"] = Value::String(language.to_owned());
                }
                if spec.kind == "html"
                    && let Some(port) = (self.web_port)().filter(|port| *port != 0)
                    && let Some(url) = self.html_preview_url(&canonical_path, port)?
                {
                    preview["previewUrl"] = Value::String(url);
                }
                Ok(preview)
            }
            ArtifactContent::Spreadsheet(extension) => {
                let bytes = tokio::fs::read(&canonical_path)
                    .await
                    .map_err(io_error("Unable to read the artifact."))?;
                let model = tokio::task::spawn_blocking(move || {
                    let model = parse_spreadsheet(&bytes, extension)?;
                    serde_json::to_value(model)
                        .map_err(|_| "Unable to serialize the spreadsheet preview.".to_owned())
                })
                .await
                .map_err(|_| invalid_operation("The spreadsheet preview task failed."))?
                .map_err(|message| invalid_operation(&message))?;
                let token = self.previews.store_office(
                    &project_id,
                    &path,
                    OfficePreviewKind::Spreadsheet,
                    model.clone(),
                );
                let sheets = model["sheets"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|sheet| {
                        json!({
                            "name": sheet["name"],
                            "index": sheet["index"],
                            "rowCount": sheet["rowCount"],
                            "columnCount": sheet["columnCount"],
                            "truncated": sheet["truncated"],
                        })
                    })
                    .collect::<Vec<_>>();
                Ok(json!({
                    "kind": "spreadsheet",
                    "mimeType": spec.mime_type,
                    "path": path,
                    "size": size,
                    "workbookToken": token,
                    "metadata": {
                        "format": model["format"],
                        "limited": model["limited"],
                        "sheets": sheets,
                    }
                }))
            }
            ArtifactContent::Presentation => {
                let bytes = tokio::fs::read(&canonical_path)
                    .await
                    .map_err(io_error("Unable to read the artifact."))?;
                let model = tokio::task::spawn_blocking(move || {
                    let model = parse_presentation(&bytes)?;
                    serde_json::to_value(model)
                        .map_err(|_| "Unable to serialize the presentation preview.".to_owned())
                })
                .await
                .map_err(|_| invalid_operation("The presentation preview task failed."))?
                .map_err(|message| invalid_operation(&message))?;
                let token = self.previews.store_office(
                    &project_id,
                    &path,
                    OfficePreviewKind::Presentation,
                    model.clone(),
                );
                let slide_count = model["slides"].as_array().map_or(0, Vec::len);
                Ok(json!({
                    "kind": "presentation",
                    "mimeType": spec.mime_type,
                    "path": path,
                    "size": size,
                    "presentationToken": token,
                    "metadata": {
                        "width": model["width"],
                        "height": model["height"],
                        "limited": model["limited"],
                        "slideCount": slide_count,
                    }
                }))
            }
        }
    }

    pub async fn read_artifact_workbook(&self, input: Value) -> WorkspaceResult<Value> {
        self.read_office_model(input, OfficePreviewKind::Spreadsheet)
    }

    pub async fn read_artifact_presentation(&self, input: Value) -> WorkspaceResult<Value> {
        self.read_office_model(input, OfficePreviewKind::Presentation)
    }

    pub async fn write_artifact(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ArtifactWriteInput = parse(input)?;
        if input.text.encode_utf16().count() > 2_000_000 {
            return Err(WorkspaceError::InvalidInput("Invalid workspace input."));
        }
        let root = self.workspace_root(&input.project_id).await?;
        let path = self.allowed_existing(&input.path, &root).await?;
        if !matches!(
            artifact_extension(&path).as_deref(),
            Some("md" | "markdown")
        ) {
            return Err(invalid_operation(
                "Only Markdown files can be edited in Coterm.",
            ));
        }
        let metadata = tokio::fs::metadata(&path)
            .await
            .map_err(io_error("Unable to inspect the Markdown file."))?;
        if !metadata.is_file() {
            return Err(invalid_operation("Markdown editor requires a file."));
        }
        if input.text.len() > 2_000_000 {
            return Err(invalid_operation(
                "Markdown file exceeds the 2 MB edit limit.",
            ));
        }
        tokio::fs::write(&path, input.text.as_bytes())
            .await
            .map_err(io_error("Unable to write the Markdown file."))?;
        Ok(Value::Null)
    }

    fn read_office_model(&self, input: Value, kind: OfficePreviewKind) -> WorkspaceResult<Value> {
        let input: ArtifactTokenInput = parse(input)?;
        Uuid::parse_str(&input.token)
            .map_err(|_| WorkspaceError::InvalidInput("Invalid workspace input."))?;
        self.previews
            .read_office(&input.token, kind)
            .ok_or_else(|| invalid_operation("Artifact preview has expired."))
    }

    fn html_preview_url(&self, path: &Path, port: u16) -> WorkspaceResult<Option<String>> {
        let Some(parent) = path.parent() else {
            return Ok(None);
        };
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            return Ok(None);
        };
        let token = self.previews.mint_html_grant(parent.to_path_buf());
        let mut url = url::Url::parse(&format!(
            "http://127.0.0.1:{port}/artifact-preview/{token}/"
        ))
        .map_err(|_| invalid_operation("Unable to create the HTML preview URL."))?;
        url.path_segments_mut()
            .map_err(|_| invalid_operation("Unable to create the HTML preview URL."))?
            .pop_if_empty()
            .push(name);
        Ok(Some(url.to_string()))
    }

    async fn open_or_reveal(&self, path: PathBuf) -> WorkspaceResult<Value> {
        let lower = path.to_string_lossy().to_lowercase();
        if EXECUTABLE_EXTENSIONS
            .iter()
            .any(|extension| lower.ends_with(extension))
        {
            self.run_shell(path, ShellAction::Reveal).await?;
            return Ok(Value::Null);
        }
        match self.run_shell(path.clone(), ShellAction::Open).await {
            Ok(()) => Ok(Value::Null),
            Err(_) => {
                self.run_shell(path, ShellAction::Reveal).await?;
                Ok(Value::Null)
            }
        }
    }

    async fn create_parent(&self, root: &Path, parent: Option<String>) -> WorkspaceResult<PathBuf> {
        let parent = match parent {
            Some(path) => self.allowed_existing(&path, root).await?,
            None => root.to_path_buf(),
        };
        if entry_kind(&parent).await? != "directory" {
            return Err(invalid_operation(
                "The workspace parent must be a directory.",
            ));
        }
        Ok(parent)
    }

    async fn workspace_path(&self, input: Value) -> WorkspaceResult<(PathBuf, PathBuf)> {
        let input: WorkspacePathInput = parse(input)?;
        let root = self.workspace_root(&input.project_id).await?;
        let path = self.allowed_existing(&input.path, &root).await?;
        Ok((root, path))
    }

    async fn artifact_path(&self, input: Value) -> WorkspaceResult<PathBuf> {
        let input: WorkspacePathInput = parse(input)?;
        require_id(&input.project_id)?;
        if self.repository()?.get_project(&input.project_id)?.is_none() {
            return Err(StorageError::NotFound("Project not found.").into());
        }
        // Deliberate desktop-only product behavior: artifact links may live in
        // synced/scratch folders outside a project. Preview, reveal, and open
        // canonicalize the existing user-selected path through the shared policy.
        require_path(&input.path)?;
        assert_existing_path(&input.path)
            .await
            .map_err(WorkspaceError::from)
    }

    async fn workspace_root(&self, project_id: &str) -> WorkspaceResult<PathBuf> {
        require_id(project_id)?;
        let Some(project) = self.repository()?.get_project(project_id)? else {
            return Err(StorageError::NotFound("Project not found.").into());
        };
        assert_allowed_path(
            &project.workspace_path,
            &PathPolicyOptions::new([PathBuf::from(&project.workspace_path)]),
        )
        .await
        .map_err(WorkspaceError::from)
    }

    async fn allowed_existing(&self, path: &str, root: &Path) -> WorkspaceResult<PathBuf> {
        require_path(path)?;
        assert_allowed_path(path, &PathPolicyOptions::new([root]))
            .await
            .map_err(WorkspaceError::from)
    }

    async fn allowed_missing(&self, path: PathBuf, root: &Path) -> WorkspaceResult<PathBuf> {
        let path = unicode_path(&path)?;
        assert_allowed_path(&path, &PathPolicyOptions::new([root]).allow_missing())
            .await
            .map_err(WorkspaceError::from)
    }

    async fn run_shell(&self, path: PathBuf, action: ShellAction) -> WorkspaceResult<()> {
        let shell = Arc::clone(&self.shell);
        tokio::task::spawn_blocking(move || match action {
            ShellAction::Trash => shell.trash(&path),
            ShellAction::Reveal => shell.reveal(&path),
            ShellAction::Open => shell.open(&path),
        })
        .await
        .map_err(|_| invalid_operation("The workspace shell task failed."))?
        .map_err(WorkspaceError::FileOperation)
    }

    fn repository(&self) -> WorkspaceResult<MutexGuard<'_, Repository>> {
        self.repository
            .lock()
            .map_err(|_| WorkspaceError::InvalidInput("The workspace repository is unavailable."))
    }
}

#[derive(Clone, Copy)]
enum ArtifactContent {
    Binary,
    Text(Option<&'static str>),
    Spreadsheet(&'static str),
    Presentation,
}

#[derive(Clone, Copy)]
struct ArtifactSpec {
    kind: &'static str,
    mime_type: &'static str,
    limit: u64,
    content: ArtifactContent,
}

fn artifact_spec(path: &Path) -> WorkspaceResult<ArtifactSpec> {
    let text = |kind, mime_type, language| ArtifactSpec {
        kind,
        mime_type,
        limit: TEXT_ARTIFACT_LIMIT,
        content: ArtifactContent::Text(language),
    };
    let binary = |kind, mime_type, limit| ArtifactSpec {
        kind,
        mime_type,
        limit,
        content: ArtifactContent::Binary,
    };
    let spec = match artifact_extension(path).as_deref() {
        Some("png") => binary("image", "image/png", IMAGE_AND_PDF_ARTIFACT_LIMIT),
        Some("jpg" | "jpeg") => binary("image", "image/jpeg", IMAGE_AND_PDF_ARTIFACT_LIMIT),
        Some("webp") => binary("image", "image/webp", IMAGE_AND_PDF_ARTIFACT_LIMIT),
        Some("gif") => binary("image", "image/gif", IMAGE_AND_PDF_ARTIFACT_LIMIT),
        Some("pdf") => binary("pdf", "application/pdf", IMAGE_AND_PDF_ARTIFACT_LIMIT),
        Some("mp4") => binary("video", "video/mp4", VIDEO_ARTIFACT_LIMIT),
        Some("webm") => binary("video", "video/webm", VIDEO_ARTIFACT_LIMIT),
        Some("ogv") => binary("video", "video/ogg", VIDEO_ARTIFACT_LIMIT),
        Some("md" | "markdown") => text("markdown", "text/markdown", Some("markdown")),
        Some("html" | "htm") => text("html", "text/html", Some("html")),
        Some("js") => text("code", "text/javascript", Some("javascript")),
        Some("jsx") => text("code", "text/javascript", Some("jsx")),
        Some("ts") => text("code", "text/typescript", Some("typescript")),
        Some("tsx") => text("code", "text/typescript", Some("tsx")),
        Some("json") => text("code", "application/json", Some("json")),
        Some("css") => text("code", "text/css", Some("css")),
        Some("py") => text("code", "text/x-python", Some("python")),
        Some("ps1") => text("code", "text/plain", Some("powershell")),
        Some("sh") => text("code", "text/x-shellscript", Some("shell")),
        Some("sql") => text("code", "text/plain", Some("sql")),
        Some("yaml" | "yml") => text("code", "text/yaml", Some("yaml")),
        Some("xml") => text("code", "application/xml", Some("xml")),
        Some("svg") => text("code", "image/svg+xml", Some("xml")),
        Some("txt" | "log") => text("text", "text/plain", None),
        Some("diff" | "patch") => text("code", "text/plain", Some("diff")),
        Some("xlsx") => ArtifactSpec {
            kind: "spreadsheet",
            mime_type: "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            limit: SPREADSHEET_ARTIFACT_LIMIT,
            content: ArtifactContent::Spreadsheet(".xlsx"),
        },
        Some("csv") => ArtifactSpec {
            kind: "spreadsheet",
            mime_type: "text/csv",
            limit: SPREADSHEET_ARTIFACT_LIMIT,
            content: ArtifactContent::Spreadsheet(".csv"),
        },
        Some("tsv") => ArtifactSpec {
            kind: "spreadsheet",
            mime_type: "text/tab-separated-values",
            limit: SPREADSHEET_ARTIFACT_LIMIT,
            content: ArtifactContent::Spreadsheet(".tsv"),
        },
        Some("pptx") => ArtifactSpec {
            kind: "presentation",
            mime_type: "application/vnd.openxmlformats-officedocument.presentationml.presentation",
            limit: VIDEO_ARTIFACT_LIMIT,
            content: ArtifactContent::Presentation,
        },
        _ => {
            return Err(invalid_operation(
                "This file type cannot be previewed safely.",
            ));
        }
    };
    Ok(spec)
}

fn artifact_extension(path: &Path) -> Option<String> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_lowercase)
}

pub fn assert_safe_entry_name(name: &str) -> WorkspaceResult<&str> {
    let trimmed = name.trim();
    let windows_stem = trimmed.split('.').next().unwrap_or_default().to_uppercase();
    let reserved = matches!(
        windows_stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    );
    if trimmed != name
        || trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['\\', '/'])
        || trimmed.chars().any(|character| character < ' ')
        || trimmed.contains(['<', '>', ':', '"', '|', '?', '*'])
        || trimmed.ends_with([' ', '.'])
        || reserved
        || name.encode_utf16().count() > 255
    {
        return Err(WorkspaceError::InvalidInput(
            "Invalid workspace entry name.",
        ));
    }
    Ok(trimmed)
}

async fn list_workspace_entries(root: &Path, directory: &Path) -> WorkspaceResult<Vec<Value>> {
    let mut entries = Vec::new();
    let mut reader = tokio::fs::read_dir(directory)
        .await
        .map_err(io_error("Unable to list the workspace directory."))?;
    while let Some(entry) = reader
        .next_entry()
        .await
        .map_err(io_error("Unable to list the workspace directory."))?
    {
        let name = entry.file_name().to_string_lossy().into_owned();
        if matches!(name.as_str(), ".git" | "node_modules") {
            continue;
        }
        let file_type = entry
            .file_type()
            .await
            .map_err(io_error("Unable to inspect a workspace entry."))?;
        let kind = if file_type.is_dir() {
            "directory"
        } else if file_type.is_file() {
            "file"
        } else {
            continue;
        };
        let entry = WorkspaceEntry::new(root, &entry.path(), kind)?;
        entries.push((entry, kind));
    }
    entries.sort_by(|(left, left_kind), (right, right_kind)| {
        let left_directory = i32::from(*left_kind == "directory");
        let right_directory = i32::from(*right_kind == "directory");
        right_directory
            .cmp(&left_directory)
            .then_with(|| left.name.cmp(&right.name))
    });
    entries.truncate(MAX_LIST_ENTRIES);
    entries
        .into_iter()
        .map(|(entry, _)| json_value(entry))
        .collect()
}

#[derive(Debug)]
struct SearchQuery {
    text: String,
    extension: Option<String>,
    name: Option<String>,
    path: Option<String>,
}

fn parse_search_query(raw: &str) -> SearchQuery {
    let value = raw.trim();
    let mut query = SearchQuery {
        text: value.to_lowercase(),
        extension: None,
        name: None,
        path: None,
    };
    for token in value.split_whitespace() {
        let lower = token.to_lowercase();
        if let Some(extension) = lower.strip_prefix("ext:") {
            query.extension = Some(extension.trim_start_matches('.').to_owned());
        } else if let Some(name) = lower.strip_prefix("name:") {
            query.name = Some(name.to_owned());
        } else if let Some(path) = lower.strip_prefix("path:") {
            query.path = Some(path.to_owned());
        } else if lower.starts_with("*.") && lower.len() > 2 {
            query.extension = Some(lower[2..].to_owned());
        } else if lower.starts_with('.') && lower.len() > 1 && !lower.contains(' ') {
            query.extension = Some(lower[1..].to_owned());
        }
    }
    query
}

fn search_score(name: &str, relative_path: &str, kind: &str, query: &SearchQuery) -> i32 {
    let lower_name = name.to_lowercase();
    let lower_path = relative_path.to_lowercase();
    if query.extension.as_ref().is_some_and(|extension| {
        Path::new(&lower_name)
            .extension()
            .map(|value| value.to_string_lossy().to_lowercase())
            .as_deref()
            != Some(extension)
    }) || query
        .name
        .as_ref()
        .is_some_and(|part| !lower_name.contains(part))
        || query
            .path
            .as_ref()
            .is_some_and(|part| !lower_path.contains(part))
    {
        return 0;
    }
    let directives = Regex::new(r"(?:ext|name|path):[^\s]+").expect("valid directive regex");
    let extensions = Regex::new(r"\*?\.[A-Za-z0-9_-]+").expect("valid extension regex");
    let free_text = extensions
        .replace_all(&directives.replace_all(&query.text, ""), "")
        .trim()
        .to_owned();
    if !free_text.is_empty() && !lower_name.contains(&free_text) && !lower_path.contains(&free_text)
    {
        return 0;
    }
    let mut score = if kind == "file" { 2 } else { 1 };
    if !free_text.is_empty() && lower_name == free_text {
        score += 5;
    } else if !free_text.is_empty() && lower_name.contains(&free_text) {
        score += 3;
    }
    if query.extension.is_some() {
        score += 2;
    }
    if query
        .name
        .as_ref()
        .is_some_and(|part| lower_name.starts_with(part))
    {
        score += 2;
    }
    score
}

async fn search_workspace_entries(
    root: &Path,
    input: &WorkspaceSearchInputWire,
) -> WorkspaceResult<Vec<WorkspaceSearchEntry>> {
    let query = parse_search_query(&input.query);
    let maximum = input.max_results.unwrap_or(MAX_SEARCH_RESULTS);
    let ignored = [
        ".git",
        "node_modules",
        ".cache",
        ".coterm",
        "coverage",
        "playwright-report",
        "test-results",
    ];
    let mut results = Vec::new();
    let mut pending = vec![(root.to_path_buf(), 0_usize)];
    while let Some((directory, depth)) = pending.pop() {
        if results.len() >= maximum || depth > MAX_SEARCH_DEPTH {
            continue;
        }
        let Ok(mut reader) = tokio::fs::read_dir(&directory).await else {
            continue;
        };
        while let Ok(Some(entry)) = reader.next_entry().await {
            if results.len() >= maximum {
                break;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            if !input.include_hidden && name.starts_with('.') {
                continue;
            }
            let Ok(file_type) = entry.file_type().await else {
                continue;
            };
            if file_type.is_symlink() {
                continue;
            }
            let kind = if file_type.is_dir() {
                "directory"
            } else if file_type.is_file() {
                "file"
            } else {
                continue;
            };
            if file_type.is_dir() && ignored.contains(&name.to_lowercase().as_str()) {
                continue;
            }
            let path = entry.path();
            let relative = path.strip_prefix(root).unwrap_or(&path);
            let relative_path = relative_path_string(relative)?;
            let score = search_score(&name, &relative_path, kind, &query);
            if score > 0 && (file_type.is_file() || input.include_directories) {
                results.push(WorkspaceSearchEntry {
                    entry: WorkspaceEntry::new(root, &path, kind)?,
                    score,
                });
            }
            if file_type.is_dir() && depth < MAX_SEARCH_DEPTH {
                pending.push((path, depth + 1));
            }
        }
    }
    results.sort_by(|left, right| {
        right
            .score
            .cmp(&left.score)
            .then_with(|| left.entry.relative_path.cmp(&right.entry.relative_path))
    });
    results.truncate(maximum);
    Ok(results)
}

async fn ensure_missing(path: &Path) -> WorkspaceResult<()> {
    if tokio::fs::symlink_metadata(path).await.is_ok() {
        return Err(invalid_operation(
            "A workspace entry with that name already exists.",
        ));
    }
    Ok(())
}

async fn duplicate_target(source: &Path, destination: &Path) -> WorkspaceResult<PathBuf> {
    let name = source
        .file_name()
        .map(|value| value.to_string_lossy().into_owned())
        .ok_or(WorkspaceError::InvalidInput("Invalid workspace input."))?;
    let source_path = Path::new(&name);
    let extension = source_path
        .extension()
        .map(|value| format!(".{}", value.to_string_lossy()))
        .unwrap_or_default();
    let stem = &name[..name.len() - extension.len()];
    for index in 0..1000 {
        let suffix = if index == 0 {
            " copy".to_owned()
        } else {
            format!(" copy {}", index + 1)
        };
        let candidate = destination.join(format!("{stem}{suffix}{extension}"));
        if tokio::fs::symlink_metadata(&candidate).await.is_err() {
            return Ok(candidate);
        }
    }
    Err(invalid_operation(
        "Unable to find an unused duplicate name.",
    ))
}

fn duplicate_entry_blocking(source: &Path, target: &Path, depth: usize) -> WorkspaceResult<()> {
    if depth > MAX_SEARCH_DEPTH || std::fs::symlink_metadata(target).is_ok() {
        return Err(invalid_operation(
            "Unable to duplicate the workspace entry safely.",
        ));
    }
    let metadata = std::fs::symlink_metadata(source)
        .map_err(io_error("Unable to inspect the duplicate source."))?;
    let file_type = metadata.file_type();
    if file_type.is_dir() {
        std::fs::create_dir(target)
            .map_err(io_error("Unable to create the duplicate directory."))?;
        for entry in
            std::fs::read_dir(source).map_err(io_error("Unable to read the duplicate source."))?
        {
            let entry = entry.map_err(io_error("Unable to read the duplicate source."))?;
            duplicate_entry_blocking(&entry.path(), &target.join(entry.file_name()), depth + 1)?;
        }
        Ok(())
    } else if file_type.is_file() {
        let mut input = std::fs::File::open(source)
            .map_err(io_error("Unable to read the duplicate source."))?;
        let mut output = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(target)
            .map_err(io_error("Unable to create the duplicate file."))?;
        std::io::copy(&mut input, &mut output)
            .map_err(io_error("Unable to copy the duplicate file."))?;
        Ok(())
    } else {
        Err(invalid_operation(
            "Only regular files and directories can be duplicated; symbolic links are not followed.",
        ))
    }
}

async fn entry_kind(path: &Path) -> WorkspaceResult<&'static str> {
    let metadata = tokio::fs::metadata(path)
        .await
        .map_err(io_error("Unable to inspect the workspace entry."))?;
    if metadata.is_dir() {
        Ok("directory")
    } else if metadata.is_file() {
        Ok("file")
    } else {
        Err(invalid_operation("Unsupported workspace entry type."))
    }
}

fn parse<T: DeserializeOwned>(input: Value) -> WorkspaceResult<T> {
    serde_json::from_value(input)
        .map_err(|_| WorkspaceError::InvalidInput("Invalid workspace input."))
}

fn require_id(value: &str) -> WorkspaceResult<()> {
    Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| WorkspaceError::InvalidInput("Invalid workspace ID."))
}

fn require_path(value: &str) -> WorkspaceResult<()> {
    if value.is_empty() {
        Err(WorkspaceError::InvalidInput("Invalid workspace input."))
    } else {
        Ok(())
    }
}

fn unicode_path(path: &Path) -> WorkspaceResult<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(WorkspaceError::InvalidInput(
            "Workspace paths must be valid Unicode.",
        ))
}

fn relative_path_string(path: &Path) -> WorkspaceResult<String> {
    // Renderer-facing relative paths use URL-style separators on every host.
    unicode_path(path).map(|path| path.replace('\\', "/"))
}

fn path_key(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/").to_lowercase()
}

fn invalid_operation(message: &str) -> WorkspaceError {
    WorkspaceError::FileOperation(message.to_owned())
}

fn io_error(context: &'static str) -> impl FnOnce(std::io::Error) -> WorkspaceError {
    move |error| WorkspaceError::FileOperation(format!("{context}: {error}"))
}

fn json_value<T: Serialize>(value: T) -> WorkspaceResult<Value> {
    serde_json::to_value(value).map_err(|error| WorkspaceError::Storage(error.into()))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceListInput {
    project_id: String,
    #[serde(default)]
    path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceSearchInputWire {
    project_id: String,
    query: String,
    #[serde(default)]
    max_results: Option<usize>,
    #[serde(default)]
    include_directories: bool,
    #[serde(default)]
    include_hidden: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspacePathInput {
    project_id: String,
    path: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtifactTokenInput {
    token: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArtifactWriteInput {
    project_id: String,
    path: String,
    text: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceRenameInput {
    project_id: String,
    path: String,
    new_name: String,
    #[serde(default)]
    new_parent_path: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceCreateInput {
    project_id: String,
    #[serde(default)]
    parent_path: Option<String>,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkspaceDuplicateInput {
    project_id: String,
    path: String,
    #[serde(default)]
    destination_path: Option<String>,
}

impl WorkspaceShell for PlatformWorkspaceShell {
    fn trash(&self, path: &Path) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            let mut command = Command::new("gio").no_console_window();
            command.arg("trash").arg(path);
            command_status(&mut command, "Unable to move the entry to trash")
        }
        #[cfg(windows)]
        {
            let literal = path.to_string_lossy().replace('\'', "''");
            let operation = if path.is_dir() {
                "DeleteDirectory"
            } else {
                "DeleteFile"
            };
            let script = format!(
                "Add-Type -AssemblyName Microsoft.VisualBasic; [Microsoft.VisualBasic.FileIO.FileSystem]::{operation}('{literal}', 'OnlyErrorDialogs', 'SendToRecycleBin')"
            );
            let mut command = Command::new("powershell.exe").no_console_window();
            command
                .args(["-NoProfile", "-NonInteractive", "-Command"])
                .arg(script);
            command_status(&mut command, "Unable to move the entry to trash")
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = path;
            Err("Workspace trash is unavailable on this platform.".to_owned())
        }
    }

    fn reveal(&self, path: &Path) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            let parent = path.parent().unwrap_or(path);
            let mut command = Command::new("gio").no_console_window();
            command.arg("open").arg(parent);
            command_status(&mut command, "Unable to reveal the entry")
        }
        #[cfg(windows)]
        {
            let mut command = Command::new("explorer.exe").no_console_window();
            let mut select = OsString::from("/select,");
            select.push(path);
            command.arg(select);
            command_status(&mut command, "Unable to reveal the entry")
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = path;
            Err("Workspace reveal is unavailable on this platform.".to_owned())
        }
    }

    fn open(&self, path: &Path) -> Result<(), String> {
        #[cfg(target_os = "linux")]
        {
            let mut command = Command::new("gio").no_console_window();
            command.arg("open").arg(path);
            command_status(&mut command, "Unable to open the entry")
        }
        #[cfg(windows)]
        {
            let mut command = Command::new("explorer.exe").no_console_window();
            command.arg(path);
            command_status(&mut command, "Unable to open the entry")
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = path;
            Err("Workspace open is unavailable on this platform.".to_owned())
        }
    }
}

fn command_status(command: &mut Command, context: &str) -> Result<(), String> {
    command
        .env_clear()
        .envs(sanitized_child_environment(std::env::vars()))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map_err(|error| format!("{context}: {error}"))
        .and_then(|status| {
            if status.success() {
                Ok(())
            } else {
                Err(format!("{context}: the platform command failed."))
            }
        })
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{Arc, Mutex},
    };

    use coterm_security::canonical_path;
    use serde_json::{Value, json};
    use tempfile::TempDir;

    use crate::{AppEventBus, WorkspaceOperations};

    use super::{
        WorkspaceFiles, WorkspaceShell, artifact_spec, assert_safe_entry_name, relative_path_string,
    };

    fn operations(root: &Path) -> WorkspaceOperations {
        WorkspaceOperations::new(
            coterm_storage::Repository::open(root.join("ledger.sqlite")).expect("repository"),
            "1.5.80-test",
            root.join("user-data"),
            AppEventBus::default(),
        )
    }

    async fn project(operations: &WorkspaceOperations, root: &Path) -> Value {
        tokio::fs::create_dir_all(root).await.expect("workspace");
        operations
            .approve_workspace_path(root.to_str().unwrap())
            .await
            .expect("approve workspace");
        operations
            .create_project(json!({ "name": "Files", "workspacePath": root }))
            .await
            .expect("create project")
    }

    #[derive(Clone, Default)]
    struct RecordingShell {
        calls: Arc<Mutex<Vec<(String, PathBuf)>>>,
        fail_open: bool,
    }

    impl WorkspaceShell for RecordingShell {
        fn trash(&self, path: &Path) -> Result<(), String> {
            self.record("trash", path);
            Ok(())
        }

        fn reveal(&self, path: &Path) -> Result<(), String> {
            self.record("reveal", path);
            Ok(())
        }

        fn open(&self, path: &Path) -> Result<(), String> {
            self.record("open", path);
            if self.fail_open {
                Err("no default application".to_owned())
            } else {
                Ok(())
            }
        }
    }

    impl RecordingShell {
        fn record(&self, action: &str, path: &Path) {
            self.calls
                .lock()
                .expect("calls")
                .push((action.to_owned(), path.to_path_buf()));
        }
    }

    #[test]
    fn workspace_files_reject_unsafe_and_reserved_entry_names() {
        for invalid in [
            "",
            ".",
            "..",
            "../escape",
            "folder\\file",
            "name.",
            "name ",
            " name",
            "NUL",
            "con.txt",
            "bad:name",
            "line\nbreak",
            "a?b",
            "a*b",
        ] {
            assert!(
                assert_safe_entry_name(invalid).is_err(),
                "accepted {invalid:?}"
            );
        }
        assert_eq!(
            assert_safe_entry_name("中文檔案.txt").unwrap(),
            "中文檔案.txt"
        );
        assert_eq!(assert_safe_entry_name("normal.rs").unwrap(), "normal.rs");
    }

    #[test]
    fn workspace_files_relative_paths_use_portable_separators() {
        assert_eq!(
            relative_path_string(Path::new(r"src\nested\main.ts")).unwrap(),
            "src/nested/main.ts"
        );
        assert_eq!(
            relative_path_string(Path::new("src/nested/main.ts")).unwrap(),
            "src/nested/main.ts"
        );
    }

    #[tokio::test]
    async fn workspace_files_create_list_rename_and_duplicate_round_trip() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let project_id = project["id"].as_str().unwrap();
        let files = WorkspaceFiles::new(&operations);

        let directory = files
            .create_workspace_directory(json!({
                "projectId": project_id, "name": "src", "parentPath": Value::Null
            }))
            .await
            .expect("create directory");
        assert_eq!(directory["type"], "directory");
        let file = files
            .create_workspace_file(json!({
                "projectId": project_id, "parentPath": directory["path"], "name": "main.ts"
            }))
            .await
            .expect("create file");
        assert_eq!(file["relativePath"], "src/main.ts");
        let listing = files
            .list_workspace(json!({ "projectId": project_id, "path": Value::Null }))
            .await
            .expect("list workspace");
        assert_eq!(listing.as_array().unwrap().len(), 1);
        assert_eq!(listing[0]["name"], "src");

        let renamed = files
            .rename_workspace(json!({
                "projectId": project_id, "path": file["path"], "newName": "改名.ts",
                "newParentPath": Value::Null
            }))
            .await
            .expect("rename");
        assert_eq!(renamed["name"], "改名.ts");
        let duplicate = files
            .duplicate_workspace(json!({
                "projectId": project_id, "path": renamed["path"], "destinationPath": Value::Null
            }))
            .await
            .expect("duplicate");
        assert_eq!(duplicate["name"], "改名 copy.ts");
        assert!(PathBuf::from(duplicate["path"].as_str().unwrap()).exists());
        assert!(
            files
                .create_workspace_file(json!({
                    "projectId": project_id, "parentPath": directory["path"], "name": "改名 copy.ts"
                }))
                .await
                .is_err(),
            "create cannot overwrite an existing duplicate"
        );
    }

    #[tokio::test]
    async fn workspace_files_path_policy_blocks_escape_and_duplicate_symlinks() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        let outside = sandbox.path().join("outside.txt");
        tokio::fs::write(&outside, "secret").await.unwrap();
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let project_id = project["id"].as_str().unwrap();
        let files = WorkspaceFiles::new(&operations);
        let denied = files
            .list_workspace(json!({ "projectId": project_id, "path": outside }))
            .await
            .expect_err("outside path must be denied");
        assert!(denied.to_string().contains("outside"));
        assert!(
            files
                .list_workspace(json!({ "projectId": project_id, "path": "" }))
                .await
                .is_err(),
            "empty paths must not silently resolve to the process cwd"
        );

        #[cfg(unix)]
        {
            let source = workspace.join("linked");
            std::os::unix::fs::symlink(&outside, &source).unwrap();
            // The source itself canonicalizes outside and is rejected before a
            // duplicate can read through it.
            assert!(
                files
                    .duplicate_workspace(json!({
                        "projectId": project_id, "path": source, "destinationPath": Value::Null
                    }))
                    .await
                    .is_err()
            );
        }
    }

    #[tokio::test]
    async fn workspace_files_search_honors_filters_bounds_and_hidden_rules() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        tokio::fs::create_dir_all(workspace.join("src/nested"))
            .await
            .unwrap();
        tokio::fs::create_dir_all(workspace.join("node_modules/pkg"))
            .await
            .unwrap();
        tokio::fs::write(workspace.join("src/main.rs"), "fn main() {}\n")
            .await
            .unwrap();
        tokio::fs::write(workspace.join("src/nested/readme.md"), "hello")
            .await
            .unwrap();
        tokio::fs::write(workspace.join(".hidden.rs"), "hidden")
            .await
            .unwrap();
        tokio::fs::write(workspace.join("node_modules/pkg/ignored.rs"), "ignored")
            .await
            .unwrap();
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let project_id = project["id"].as_str().unwrap();
        let files = WorkspaceFiles::new(&operations);

        let results = files
            .search_workspace(json!({
                "projectId": project_id, "query": "ext:rs main", "maxResults": 300
            }))
            .await
            .expect("search");
        assert_eq!(results.as_array().unwrap().len(), 1);
        assert_eq!(results[0]["relativePath"], "src/main.rs");
        assert!(results[0]["score"].as_i64().unwrap() >= 7);
        let hidden = files
            .search_workspace(json!({
                "projectId": project_id, "query": "hidden", "includeHidden": true
            }))
            .await
            .expect("hidden search");
        assert_eq!(hidden.as_array().unwrap().len(), 1);
        let invalid = files
            .search_workspace(json!({ "projectId": project_id, "query": "main", "maxResults": 0 }))
            .await;
        assert!(invalid.is_err());
    }

    #[tokio::test]
    async fn workspace_files_artifact_read_matches_preview_types_and_encoding() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        let outside = sandbox.path().join("synced");
        tokio::fs::create_dir_all(&outside).await.unwrap();
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let files = WorkspaceFiles::new(&operations);
        let cases = [
            ("PNG", "image", "image/png", None),
            ("jpg", "image", "image/jpeg", None),
            ("jpeg", "image", "image/jpeg", None),
            ("webp", "image", "image/webp", None),
            ("gif", "image", "image/gif", None),
            ("PDF", "pdf", "application/pdf", None),
            ("mp4", "video", "video/mp4", None),
            ("webm", "video", "video/webm", None),
            ("ogv", "video", "video/ogg", None),
            ("md", "markdown", "text/markdown", Some("markdown")),
            ("markdown", "markdown", "text/markdown", Some("markdown")),
            ("html", "html", "text/html", Some("html")),
            ("htm", "html", "text/html", Some("html")),
            ("js", "code", "text/javascript", Some("javascript")),
            ("jsx", "code", "text/javascript", Some("jsx")),
            ("ts", "code", "text/typescript", Some("typescript")),
            ("tsx", "code", "text/typescript", Some("tsx")),
            ("json", "code", "application/json", Some("json")),
            ("css", "code", "text/css", Some("css")),
            ("py", "code", "text/x-python", Some("python")),
            ("ps1", "code", "text/plain", Some("powershell")),
            ("sh", "code", "text/x-shellscript", Some("shell")),
            ("sql", "code", "text/plain", Some("sql")),
            ("yaml", "code", "text/yaml", Some("yaml")),
            ("yml", "code", "text/yaml", Some("yaml")),
            ("xml", "code", "application/xml", Some("xml")),
            ("SVG", "code", "image/svg+xml", Some("xml")),
            ("txt", "text", "text/plain", None),
            ("log", "text", "text/plain", None),
            ("diff", "code", "text/plain", Some("diff")),
            ("patch", "code", "text/plain", Some("diff")),
        ];
        for (index, (extension, kind, mime_type, language)) in cases.into_iter().enumerate() {
            let path = outside.join(format!("artifact-{index}.{extension}"));
            let binary = matches!(kind, "image" | "video" | "pdf");
            let content: &[u8] = if binary {
                &[0, 1, 2, 255]
            } else {
                "內容".as_bytes()
            };
            tokio::fs::write(&path, content).await.unwrap();
            let preview = files
                .read_artifact(json!({ "projectId": project["id"], "path": path }))
                .await
                .unwrap_or_else(|error| panic!("read {extension}: {error}"));
            assert_eq!(preview["kind"], kind, "{extension}");
            assert_eq!(preview["mimeType"], mime_type, "{extension}");
            assert_eq!(preview["size"], content.len(), "{extension}");
            if binary {
                assert_eq!(
                    preview["dataUrl"],
                    format!("data:{mime_type};base64,AAEC/w=="),
                    "{extension}"
                );
            } else {
                assert_eq!(preview["text"], "內容", "{extension}");
                assert_eq!(preview["language"], json!(language), "{extension}");
                assert_eq!(preview["previewUrl"], Value::Null, "{extension}");
            }
        }

        let malformed = outside.join("malformed.txt");
        tokio::fs::write(&malformed, [b'a', 0xff, b'b'])
            .await
            .unwrap();
        let preview = files
            .read_artifact(json!({ "projectId": project["id"], "path": malformed }))
            .await
            .expect("Node-compatible UTF-8 replacement");
        assert_eq!(preview["text"], "a\u{fffd}b");

        #[cfg(unix)]
        {
            let target = outside.join("canonical.md");
            tokio::fs::write(&target, "canonical").await.unwrap();
            let link = workspace.join("linked.md");
            std::os::unix::fs::symlink(&target, &link).unwrap();
            let preview = files
                .read_artifact(json!({ "projectId": project["id"], "path": link }))
                .await
                .expect("desktop artifact reads may follow links outside the workspace");
            assert_eq!(
                preview["path"].as_str().unwrap(),
                canonical_path(&target).unwrap().to_str().unwrap()
            );
        }
    }

    #[tokio::test]
    async fn workspace_files_office_preview_uses_two_stage_cached_models() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let project_id = project["id"].as_str().unwrap();
        let files = WorkspaceFiles::new(&operations);
        let spreadsheet = workspace.join("資料.csv");
        tokio::fs::write(&spreadsheet, "姓名,值\nmaintainer,42\n")
            .await
            .unwrap();

        let preview = files
            .read_artifact(json!({"projectId": project_id, "path": spreadsheet}))
            .await
            .expect("spreadsheet metadata");
        assert_eq!(preview["kind"], "spreadsheet");
        assert_eq!(preview["mimeType"], "text/csv");
        assert_eq!(preview["metadata"]["format"], "csv");
        assert_eq!(preview["metadata"]["sheets"][0]["rowCount"], 2);
        assert_eq!(preview["metadata"]["sheets"][0]["cells"], Value::Null);
        let token = preview["workbookToken"].as_str().unwrap();
        assert!(uuid::Uuid::parse_str(token).is_ok());
        let model = files
            .read_artifact_workbook(json!({"token": token}))
            .await
            .expect("cached workbook");
        assert_eq!(model["format"], "csv");
        assert_eq!(model["sheets"][0]["cells"][2]["value"], "maintainer");
        let error = files
            .read_artifact_presentation(json!({"token": token}))
            .await
            .expect_err("wrong model kind");
        assert_eq!(error.to_string(), "Artifact preview has expired.");
        let error = files
            .read_artifact_workbook(json!({"token": "00000000-0000-4000-8000-000000000000"}))
            .await
            .expect_err("unknown token");
        assert_eq!(error.to_string(), "Artifact preview has expired.");
        let error = files
            .read_artifact_workbook(json!({"token": "not-a-uuid"}))
            .await
            .expect_err("invalid UUID input");
        assert_eq!(error.to_string(), "Invalid workspace input.");

        tokio::fs::write(&spreadsheet, "changed,model\n99,100\n")
            .await
            .unwrap();
        assert_eq!(
            files
                .read_artifact_workbook(json!({"token": token}))
                .await
                .unwrap()["sheets"][0]["cells"][2]["value"],
            "maintainer",
            "an existing token returns its parsed snapshot, not changed disk contents"
        );
        let reopened = files
            .read_artifact(json!({"projectId": project_id, "path": spreadsheet}))
            .await
            .unwrap();
        assert_ne!(reopened["workbookToken"], token);
    }

    #[tokio::test]
    async fn workspace_files_html_preview_mints_directory_grant_only_with_real_port() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let project_id = project["id"].as_str().unwrap();
        // '?' cannot be created on Windows; '#' still verifies URL escaping.
        let html = workspace.join("live 頁#.html");
        tokio::fs::write(&html, "<!doctype html><p>安全 fallback</p>")
            .await
            .unwrap();
        let fallback = WorkspaceFiles::new(&operations)
            .read_artifact(json!({"projectId": project_id, "path": html}))
            .await
            .expect("raw HTML fallback");
        assert_eq!(fallback["previewUrl"], Value::Null);
        assert_eq!(fallback["text"], "<!doctype html><p>安全 fallback</p>");

        let live_files = WorkspaceFiles::new(&operations).with_web_port(|| Some(18765));
        let preview = live_files
            .read_artifact(json!({"projectId": project_id, "path": &html}))
            .await
            .expect("live HTML metadata");
        let url = preview["previewUrl"].as_str().unwrap();
        let (prefix, basename) = url.rsplit_once('/').unwrap();
        let token = prefix.rsplit('/').next().unwrap();
        assert_eq!(
            basename, "live%20%E9%A0%81%23.html",
            "URL uses encodeURIComponent-style path-segment escaping"
        );
        assert!(prefix.starts_with("http://127.0.0.1:18765/artifact-preview/"));
        assert_eq!(preview["text"], fallback["text"]);
        assert_eq!(
            live_files.previews.resolve_html_grant(token),
            Some(
                canonical_path(&html)
                    .unwrap()
                    .parent()
                    .unwrap()
                    .to_path_buf()
            ),
            "grant token extracted from {url}"
        );

        let plain = workspace.join("plain.txt");
        tokio::fs::write(&plain, "not HTML").await.unwrap();
        let plain = live_files
            .read_artifact(json!({"projectId": project_id, "path": plain}))
            .await
            .unwrap();
        assert_eq!(plain["previewUrl"], Value::Null);
    }

    #[tokio::test]
    async fn workspace_files_artifact_read_enforces_file_type_and_decimal_caps() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let files = WorkspaceFiles::new(&operations);
        let unsupported = workspace.join("payload.exe");
        tokio::fs::write(&unsupported, "no preview").await.unwrap();
        let error = files
            .read_artifact(json!({ "projectId": project["id"], "path": unsupported }))
            .await
            .expect_err("unsupported types must not be read");
        assert_eq!(
            error.to_string(),
            "This file type cannot be previewed safely."
        );
        let directory = workspace.join("directory.md");
        tokio::fs::create_dir(&directory).await.unwrap();
        let error = files
            .read_artifact(json!({ "projectId": project["id"], "path": directory }))
            .await
            .expect_err("directories are not artifacts");
        assert_eq!(error.to_string(), "Artifact preview requires a file.");

        for (name, limit) in [
            ("large.txt", 2_000_000),
            ("large.png", 20_000_000),
            ("large.mp4", 50_000_000),
        ] {
            let path = workspace.join(name);
            let file = tokio::fs::File::create(&path).await.unwrap();
            file.set_len(limit + 1).await.unwrap();
            let error = files
                .read_artifact(json!({ "projectId": project["id"], "path": path }))
                .await
                .expect_err("one byte over the cap must fail before reading");
            assert_eq!(
                error.to_string(),
                format!(
                    "Artifact exceeds the {} MB preview limit.",
                    limit / 1_000_000
                )
            );
            assert_eq!(artifact_spec(&path).unwrap().limit, limit);
        }
        let exact = workspace.join("exact.txt");
        let file = tokio::fs::File::create(&exact).await.unwrap();
        file.set_len(2_000_000).await.unwrap();
        let preview = files
            .read_artifact(json!({ "projectId": project["id"], "path": exact }))
            .await
            .expect("exactly 2 MB is accepted");
        assert_eq!(preview["size"], 2_000_000);
    }

    #[tokio::test]
    async fn workspace_files_artifact_write_is_workspace_scoped_and_bounded() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        let outside = sandbox.path().join("outside.md");
        tokio::fs::write(&outside, "do not change").await.unwrap();
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let files = WorkspaceFiles::new(&operations);
        let markdown = workspace.join("混合.MARKDOWN");
        tokio::fs::write(&markdown, "old content that is replaced")
            .await
            .unwrap();
        let result = files
            .write_artifact(json!({
                "projectId": project["id"], "path": markdown, "text": "新的內容\nsecond line"
            }))
            .await
            .expect("case-insensitive Markdown write");
        assert_eq!(result, Value::Null);
        assert_eq!(
            tokio::fs::read_to_string(&markdown).await.unwrap(),
            "新的內容\nsecond line"
        );

        for path in [outside.clone(), workspace.join("missing.md")] {
            assert!(
                files
                    .write_artifact(json!({
                        "projectId": project["id"], "path": path, "text": "changed"
                    }))
                    .await
                    .is_err()
            );
        }
        assert_eq!(
            tokio::fs::read_to_string(&outside).await.unwrap(),
            "do not change"
        );
        let code = workspace.join("readonly.txt");
        tokio::fs::write(&code, "unchanged").await.unwrap();
        let error = files
            .write_artifact(json!({
                "projectId": project["id"], "path": code, "text": "changed"
            }))
            .await
            .expect_err("only Markdown is editable");
        assert_eq!(
            error.to_string(),
            "Only Markdown files can be edited in Coterm."
        );

        #[cfg(unix)]
        {
            let link = workspace.join("escape.md");
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(
                files
                    .write_artifact(json!({
                        "projectId": project["id"], "path": link, "text": "escape"
                    }))
                    .await
                    .is_err(),
                "a symlink cannot escape canonical workspace containment"
            );
            assert_eq!(
                tokio::fs::read_to_string(&outside).await.unwrap(),
                "do not change"
            );
            let target = workspace.join("target.md");
            let internal_link = workspace.join("internal.md");
            tokio::fs::write(&target, "before").await.unwrap();
            std::os::unix::fs::symlink(&target, &internal_link).unwrap();
            files
                .write_artifact(json!({
                    "projectId": project["id"], "path": internal_link, "text": "inside"
                }))
                .await
                .expect("an internal symlink writes its canonical target");
            assert_eq!(tokio::fs::read_to_string(&target).await.unwrap(), "inside");
        }

        let bounded = workspace.join("bounded.md");
        tokio::fs::write(&bounded, "original").await.unwrap();
        let two_million = "a".repeat(2_000_000);
        files
            .write_artifact(json!({
                "projectId": project["id"], "path": bounded, "text": two_million
            }))
            .await
            .expect("exact UTF-8 byte cap");
        let error = files
            .write_artifact(json!({
                "projectId": project["id"], "path": bounded, "text": "a".repeat(2_000_001)
            }))
            .await
            .expect_err("one unit over the schema cap");
        assert_eq!(error.to_string(), "Invalid workspace input.");
        let error = files
            .write_artifact(json!({
                "projectId": project["id"], "path": bounded, "text": "界".repeat(700_000)
            }))
            .await
            .expect_err("the byte cap is independent of the UTF-16 schema cap");
        assert_eq!(
            error.to_string(),
            "Markdown file exceeds the 2 MB edit limit."
        );
        assert_eq!(
            tokio::fs::metadata(&bounded).await.unwrap().len(),
            2_000_000
        );
    }

    #[tokio::test]
    async fn workspace_files_shell_never_executes_scripts_and_uses_trash() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        let script = workspace.join("agent-output.PS1");
        let document = workspace.join("notes.md");
        let outside = sandbox.path().join("scratch.md");
        tokio::fs::write(&script, "script").await.unwrap();
        tokio::fs::write(&document, "doc").await.unwrap();
        tokio::fs::write(&outside, "outside artifact")
            .await
            .unwrap();
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let project_id = project["id"].as_str().unwrap();
        let shell = RecordingShell::default();
        let calls = Arc::clone(&shell.calls);
        let files = WorkspaceFiles::with_shell(&operations, Arc::new(shell));

        files
            .open_workspace_external(json!({ "projectId": project_id, "path": script }))
            .await
            .expect("script reveal");
        files
            .open_workspace_external(json!({ "projectId": project_id, "path": document }))
            .await
            .expect("document open");
        files
            .delete_workspace(json!({ "projectId": project_id, "path": document }))
            .await
            .expect("trash document");
        assert_eq!(calls.lock().unwrap()[0].0, "reveal");
        assert_eq!(calls.lock().unwrap()[1].0, "open");
        assert_eq!(calls.lock().unwrap()[2].0, "trash");
        assert!(
            document.exists(),
            "the test shell never permanently deletes input"
        );

        files
            .open_artifact_external(json!({ "projectId": project_id, "path": outside }))
            .await
            .expect("desktop artifact outside the workspace remains openable");
        assert_eq!(calls.lock().unwrap().last().unwrap().0, "open");
    }

    #[tokio::test]
    async fn workspace_files_open_failure_falls_back_to_reveal() {
        let sandbox = TempDir::new().expect("tempdir");
        let workspace = sandbox.path().join("workspace");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        let document = workspace.join("notes.md");
        tokio::fs::write(&document, "doc").await.unwrap();
        let operations = operations(sandbox.path());
        let project = project(&operations, &workspace).await;
        let shell = RecordingShell {
            calls: Arc::new(Mutex::new(Vec::new())),
            fail_open: true,
        };
        let calls = Arc::clone(&shell.calls);
        let files = WorkspaceFiles::with_shell(&operations, Arc::new(shell));
        files
            .open_workspace_external(json!({ "projectId": project["id"], "path": document }))
            .await
            .expect("fallback reveal");
        let recorded = calls.lock().unwrap();
        let actions = recorded
            .iter()
            .map(|(action, _)| action.as_str())
            .collect::<Vec<_>>();
        assert_eq!(actions, ["open", "reveal"]);
    }
}
