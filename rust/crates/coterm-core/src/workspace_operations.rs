//! SQLite-backed workspace operations for bootstrap, settings, projects,
//! conversations, and global search.
//!
//! This is the Rust counterpart of the matching `AppOperations` read/write
//! slice. Terminal, dock, provider, and native-dialog side effects stay in their
//! owning modules; this service never substitutes mock data for those layers.

use std::{
    collections::HashSet,
    error::Error,
    fmt::{Display, Formatter},
    path::PathBuf,
    sync::{
        Arc, Mutex, MutexGuard, OnceLock, RwLock,
        atomic::{AtomicBool, Ordering},
    },
};

use coterm_contracts::{
    ErrorEnvelope,
    dto::{ClaudeModel, CreateConversationInput, CreateProjectInput, GlobalSearchInput},
};
use coterm_security::{PathPolicyError, PathPolicyOptions, assert_allowed_path};
use coterm_storage::{Repository, StorageError};
use regex::Regex;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Map, Value, json};
use uuid::Uuid;

use crate::{AppEventBus, EventChannel, artifact_previews::ArtifactPreviewStore, settings};

#[derive(Debug)]
pub enum WorkspaceError {
    InvalidInput(&'static str),
    FileOperation(String),
    Summary(String),
    ClaudeHistory(String),
    Storage(StorageError),
}

impl Display for WorkspaceError {
    fn fmt(&self, formatter: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidInput(message) => formatter.write_str(message),
            Self::FileOperation(message)
            | Self::Summary(message)
            | Self::ClaudeHistory(message) => formatter.write_str(message),
            Self::Storage(error) => Display::fmt(error, formatter),
        }
    }
}

impl Error for WorkspaceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::InvalidInput(_)
            | Self::FileOperation(_)
            | Self::Summary(_)
            | Self::ClaudeHistory(_) => None,
        }
    }
}

impl From<StorageError> for WorkspaceError {
    fn from(error: StorageError) -> Self {
        Self::Storage(error)
    }
}

impl From<crate::SummaryError> for WorkspaceError {
    fn from(error: crate::SummaryError) -> Self {
        Self::Summary(error.to_string())
    }
}

impl From<crate::ClaudeHistoryError> for WorkspaceError {
    fn from(error: crate::ClaudeHistoryError) -> Self {
        Self::ClaudeHistory(error.to_string())
    }
}

impl From<PathPolicyError> for WorkspaceError {
    fn from(error: PathPolicyError) -> Self {
        Self::Storage(StorageError::Path(error))
    }
}

impl From<WorkspaceError> for ErrorEnvelope {
    fn from(error: WorkspaceError) -> Self {
        let code = match &error {
            WorkspaceError::InvalidInput(_)
            | WorkspaceError::Storage(StorageError::InvalidInput(_)) => "INVALID_WORKSPACE_INPUT",
            WorkspaceError::FileOperation(_) => "WORKSPACE_FILE_OPERATION_FAILED",
            WorkspaceError::Summary(_) => "CONVERSATION_SUMMARY_FAILED",
            WorkspaceError::ClaudeHistory(_) => "CLAUDE_HISTORY_FAILED",
            WorkspaceError::Storage(StorageError::NotFound(_)) => "WORKSPACE_NOT_FOUND",
            WorkspaceError::Storage(StorageError::Path(_)) => "WORKSPACE_PATH_NOT_ALLOWED",
            WorkspaceError::Storage(_) => "WORKSPACE_STORAGE_ERROR",
        };
        Self::new(code, error.to_string())
    }
}

pub type WorkspaceResult<T> = std::result::Result<T, WorkspaceError>;

type WorktreeTerminalQuery = dyn Fn(&str, Option<&str>) -> bool + Send + Sync + 'static;
type WorktreeTerminalSessionHost = dyn crate::WorktreeTerminalHost + 'static;
type ProjectLifecycleHostDyn = dyn crate::ProjectLifecycleHost + 'static;
type ProfilesChangedHandler = dyn Fn(&Value) -> WorkspaceResult<Value> + Send + Sync + 'static;

/// Host-owned desktop resources that must be closed before a project's physical
/// sandboxes and canonical ledger are deleted.
pub trait ProjectLifecycleHost: Send + Sync {
    fn close_project(&self, project_id: &str) -> WorkspaceResult<()>;
}

#[derive(Clone)]
pub struct WorkspaceOperations {
    repository: Arc<Mutex<Repository>>,
    app_version: Arc<str>,
    user_data_path: Arc<PathBuf>,
    events: AppEventBus,
    approved_workspace_paths: Arc<Mutex<HashSet<String>>>,
    artifact_previews: Arc<ArtifactPreviewStore>,
    dock_session: Arc<OnceLock<crate::DockSessionManager>>,
    native_session_index: Arc<OnceLock<Option<Arc<Mutex<crate::SessionIndex>>>>>,
    session_index_worker: Arc<AtomicBool>,
    worktree_terminal_query: Arc<RwLock<Option<Arc<WorktreeTerminalQuery>>>>,
    worktree_terminal_session_host: Arc<RwLock<Option<Arc<WorktreeTerminalSessionHost>>>>,
    project_lifecycle_host: Arc<RwLock<Option<Arc<ProjectLifecycleHostDyn>>>>,
    profiles_changed_handler: Arc<RwLock<Option<Arc<ProfilesChangedHandler>>>>,
    summarizer: Arc<RwLock<Option<Arc<crate::ConversationSummarizer>>>>,
    claude_history: Arc<RwLock<Option<Arc<crate::ClaudeHistory>>>>,
}

impl WorkspaceOperations {
    pub fn new(
        repository: Repository,
        app_version: impl Into<String>,
        user_data_path: impl Into<PathBuf>,
        events: AppEventBus,
    ) -> Self {
        Self {
            repository: Arc::new(Mutex::new(repository)),
            app_version: Arc::from(app_version.into()),
            user_data_path: Arc::new(user_data_path.into()),
            events,
            approved_workspace_paths: Arc::new(Mutex::new(HashSet::new())),
            artifact_previews: Arc::new(ArtifactPreviewStore::default()),
            dock_session: Arc::new(OnceLock::new()),
            native_session_index: Arc::new(OnceLock::new()),
            session_index_worker: Arc::new(AtomicBool::new(false)),
            worktree_terminal_query: Arc::new(RwLock::new(None)),
            worktree_terminal_session_host: Arc::new(RwLock::new(None)),
            project_lifecycle_host: Arc::new(RwLock::new(None)),
            profiles_changed_handler: Arc::new(RwLock::new(None)),
            summarizer: Arc::new(RwLock::new(None)),
            claude_history: Arc::new(RwLock::new(None)),
        }
    }

    pub fn bootstrap(&self) -> WorkspaceResult<Value> {
        let repository = self.repository()?;
        Ok(json!({
            "projects": repository.list_projects()?,
            "conversations": repository.list_conversations(None)?,
            "runningConversationIds": repository.list_running_conversation_ids()?,
            "archivedProjects": repository.list_archived_projects()?,
            "archivedConversations": repository.list_archived_conversations()?,
            // Provider detection has its own P6 owner; this is the same initial
            // empty collection returned by the original bootstrap operation.
            "providers": [],
            "appVersion": self.app_version.as_ref(),
            "userDataPath": self.user_data_path.to_string_lossy(),
            "startupAlerts": ""
        }))
    }

    pub fn get_settings(&self) -> WorkspaceResult<Value> {
        Ok(self
            .repository()?
            .get_settings(settings::default_settings(), settings::normalize_settings)?)
    }

    pub fn set_profiles_changed_handler<F>(&self, handler: F)
    where
        F: Fn(&Value) -> WorkspaceResult<Value> + Send + Sync + 'static,
    {
        *self
            .profiles_changed_handler
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(Arc::new(handler));
    }

    pub fn set_settings(&self, input: Value) -> WorkspaceResult<Value> {
        let patch = object(input, "Invalid settings patch.")?;
        let previous = self.get_settings()?;
        let updated = self.repository()?.update_settings(
            &patch,
            settings::default_settings(),
            settings::normalize_settings,
        )?;
        let handler = self
            .profiles_changed_handler
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if custom_profiles_json(&previous) != custom_profiles_json(&updated)
            && let Some(handler) = handler
        {
            let payload = handler(&updated)?;
            self.events.emit(EventChannel::ProfilesChanged, payload);
        }
        Ok(updated)
    }

    pub fn session_index_status(&self) -> WorkspaceResult<Value> {
        let status = self.repository()?.search_index_status();
        let native_busy = self.session_index_worker.load(Ordering::Acquire);
        let native = self
            .native_session_index()
            .and_then(|index| index.try_lock().ok().map(|index| index.status()));
        Ok(json!({
            "syncing": status.syncing || status.dirty || native_busy,
            "lastCompletedAt": native.and_then(|status| status.last_completed_at),
        }))
    }

    fn native_session_index(&self) -> Option<Arc<Mutex<crate::SessionIndex>>> {
        self.native_session_index
            .get_or_init(|| {
                let home = home::home_dir()?;
                let index = crate::SessionIndex::new(
                    self.user_data_path.join("session-index.sqlite"),
                    home.join(".claude/projects"),
                )
                .with_codex_root(home.join(".codex/sessions"));
                Some(Arc::new(Mutex::new(index)))
            })
            .clone()
    }

    fn sync_native_session_index(&self, projects: &[coterm_contracts::dto::Project]) {
        let Some(index) = self.native_session_index() else {
            return;
        };
        let busy = Arc::clone(&self.session_index_worker);
        if busy
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let projects = projects.to_vec();
        let worker_busy = Arc::clone(&busy);
        let spawn = std::thread::Builder::new()
            .name("coterm-session-index".to_owned())
            .spawn(move || {
                if let Ok(mut index) = index.lock() {
                    let _ = index.sync(&projects);
                }
                worker_busy.store(false, Ordering::Release);
            });
        if spawn.is_err() {
            busy.store(false, Ordering::Release);
        }
    }

    /// Return the same main-owned dock used by open/close/restore commands.
    pub fn get_dock_layout(&self) -> WorkspaceResult<Value> {
        json_value(self.dock_session().layout()?)
    }

    pub fn dock_session(&self) -> crate::DockSessionManager {
        self.dock_session
            .get_or_init(|| {
                crate::DockSessionManager::new(self.user_data_path.as_path(), self.events.clone())
            })
            .clone()
    }

    pub fn search(&self, input: Value) -> WorkspaceResult<Value> {
        let input: GlobalSearchInputWire = parse(input, "Invalid global search input.")?;
        require_non_empty(&input.query, 200, "Invalid global search input.")?;
        if !(1..=100).contains(&input.limit) {
            return Err(WorkspaceError::InvalidInput("Invalid global search input."));
        }
        let projects = self.repository()?.list_projects()?;
        self.sync_native_session_index(&projects);
        let project_names = projects
            .iter()
            .map(|project| (project.id.as_str(), project.name.as_str()))
            .collect::<std::collections::HashMap<_, _>>();
        let mut combined = self
            .native_session_index()
            .and_then(|index| {
                index.try_lock().ok().map(|mut index| {
                    index
                        .search(&input.query, &projects, input.limit as usize)
                        .into_iter()
                        .map(|hit| {
                            json!({
                                "id": hit.native_session_id,
                                "kind": "session",
                                "title": hit.title,
                                "snippet": hit.snippet,
                                "projectId": hit.project_id,
                                "conversationId": Value::Null,
                                "terminalId": Value::Null,
                                "nativeSessionId": hit.native_session_id,
                                "projectName": project_names.get(hit.project_id.as_str()),
                                "updatedAt": hit.updated_at,
                            })
                        })
                        .collect::<Vec<_>>()
                })
            })
            .unwrap_or_default();
        if let Value::Array(hits) = json_value(self.repository()?.search(GlobalSearchInput {
            query: input.query,
            limit: input.limit,
        }))? {
            combined.extend(hits);
        }
        combined.truncate(input.limit as usize);
        Ok(Value::Array(combined))
    }

    /// Validate and remember one native-picker choice. The native dialog lives
    /// in P4.7; projects:create consumes this one-time grant just like Electron.
    pub async fn approve_workspace_path(&self, path: &str) -> WorkspaceResult<String> {
        let canonical = assert_allowed_path(path, &PathPolicyOptions::new([path])).await?;
        let path = path_string(canonical)?;
        self.approved_paths()?.insert(workspace_key(&path));
        Ok(path)
    }

    pub async fn create_project(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CreateProjectInput = parse(input, "Invalid project input.")?;
        let canonical = assert_allowed_path(
            &input.workspace_path,
            &PathPolicyOptions::new([input.workspace_path.as_str()]),
        )
        .await?;
        let workspace_path = path_string(canonical)?;
        let approved = self
            .approved_paths()?
            .remove(&workspace_key(&workspace_path));
        if !approved {
            return Err(WorkspaceError::InvalidInput(
                "Choose the workspace through the native folder picker first.",
            ));
        }
        let project = self.repository()?.create_project(CreateProjectInput {
            name: input.name,
            workspace_path,
        })?;
        json_value(project)
    }

    pub fn rename_project(&self, input: Value) -> WorkspaceResult<Value> {
        let input: RenameProjectInput = parse(input, "Invalid project input.")?;
        require_id(&input.project_id)?;
        let project = self
            .repository()?
            .rename_project(&input.project_id, &input.name)?;
        json_value(project)
    }

    pub fn pin_project(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ProjectStateInput = parse(input, "Invalid project input.")?;
        require_id(&input.project_id)?;
        let project = self
            .repository()?
            .set_project_pinned(&input.project_id, input.value)?;
        json_value(project)
    }

    pub fn reorder_projects(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ReorderProjectsInput = parse(input, "Invalid project input.")?;
        if input.project_ids.is_empty() {
            return Err(WorkspaceError::InvalidInput("Invalid project input."));
        }
        for id in &input.project_ids {
            require_id(id)?;
        }
        let projects = self.repository()?.reorder_projects(&input.project_ids)?;
        json_value(projects)
    }

    pub fn archive_project(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ProjectStateInput = parse(input, "Invalid project input.")?;
        require_id(&input.project_id)?;
        let project = self
            .repository()?
            .set_project_archived(&input.project_id, input.value)?;
        json_value(project)
    }

    pub async fn delete_project(&self, input: Value) -> WorkspaceResult<Value> {
        let input: DeleteProjectInput = parse(input, "Invalid project input.")?;
        require_id(&input.project_id)?;
        let worktrees = crate::WorktreeManager::new(self);
        // Dirty/Git-unknown sandboxes fail closed before terminal shutdown or
        // any destructive physical/ledger operation.
        worktrees
            .assert_project_can_delete(&input.project_id)
            .await?;
        // Capture ref IDs before per-worktree row deletion can cascade away
        // checkpoint metadata. Actual deletion still happens only after every
        // sandbox cleanup succeeds, so failed deletion never destroys restore
        // data. This fixes the original ordering's orphan-ref edge case.
        let referenced_checkpoint_ids = match self.repository() {
            Ok(repository) => repository
                .list_checkpoints(&coterm_contracts::dto::CheckpointListInput {
                    conversation_id: None,
                    project_id: Some(input.project_id.clone()),
                    worktree_id: None,
                })
                .map(|checkpoints| {
                    checkpoints
                        .into_iter()
                        .filter(|checkpoint| checkpoint.reference.is_some())
                        .map(|checkpoint| checkpoint.id)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        if let Some(host) = self.project_lifecycle_host()? {
            // Dock/PTY shutdown is best effort in the original desktop flow;
            // subsequent worktree cleanup still enforces its live-PTY guard.
            let _ = host.close_project(&input.project_id);
        }
        let worktree_ids = self
            .repository()?
            .list_worktrees(&input.project_id)?
            .into_iter()
            .map(|worktree| worktree.id)
            .collect::<Vec<_>>();
        for worktree_id in worktree_ids {
            worktrees
                .cleanup(json!({ "worktreeId": worktree_id }))
                .await?;
        }
        let _ = crate::CheckpointManager::new(self)
            .cleanup_project_snapshots(&input.project_id, &referenced_checkpoint_ids)
            .await;
        self.repository()?.delete_project(&input.project_id)?;
        self.events.emit(
            EventChannel::TerminalListChanged,
            json!({ "projectId": input.project_id }),
        );
        Ok(Value::Null)
    }

    pub fn create_conversation(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CreateConversationInput = parse(input, "Invalid conversation input.")?;
        require_id(&input.project_id)?;
        require_provider(&input.provider)?;
        let mut repository = self.repository()?;
        if repository.get_project(&input.project_id)?.is_none() {
            return Err(StorageError::NotFound("Project not found.").into());
        }
        let conversation = repository.create_conversation(input)?;
        json_value(conversation)
    }

    pub fn continue_conversation(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ContinueConversationInput = parse(input, "Invalid conversation input.")?;
        require_id(&input.source_conversation_id)?;
        require_provider(&input.target_provider)?;
        let conversation = self.repository()?.create_continuation_conversation(
            &input.source_conversation_id,
            &input.target_provider,
        )?;
        json_value(conversation)
    }

    pub fn rename_conversation(&self, input: Value) -> WorkspaceResult<Value> {
        let input: RenameConversationInput = parse(input, "Invalid conversation input.")?;
        require_id(&input.conversation_id)?;
        let conversation = self
            .repository()?
            .rename_conversation(&input.conversation_id, &input.name)?;
        json_value(conversation)
    }

    pub fn archive_conversation(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ConversationStateInput = parse(input, "Invalid conversation input.")?;
        require_id(&input.conversation_id)?;
        let conversation = self
            .repository()?
            .set_conversation_archived(&input.conversation_id, input.value)?;
        json_value(conversation)
    }

    pub async fn delete_conversation(&self, conversation_id: &str) -> WorkspaceResult<Value> {
        require_id(conversation_id)?;
        let paths = self.repository()?.delete_conversation(conversation_id)?;
        let attachment_root = self.user_data_path.join("attachments");
        for path in paths {
            // Attachment deletion is best-effort, matching the original main
            // process. Paths outside Coterm's attachment root are never removed.
            let Ok(path) = assert_allowed_path(
                &path,
                &PathPolicyOptions::new([attachment_root.as_path()]).allow_missing(),
            )
            .await
            else {
                continue;
            };
            let _ = tokio::fs::remove_file(path).await;
        }
        Ok(Value::Null)
    }

    /// Store a browser-sent image under `userData/uploads` and return its
    /// local path, so a phone can paste a real file path into a terminal.
    /// Mirrors the original main process: images only, 20 MB decoded cap,
    /// random file name (the client name is never used as a path).
    pub async fn save_upload(&self, input: Value) -> WorkspaceResult<Value> {
        use base64::Engine as _;

        let input: UploadSaveInput = parse(input, "Invalid upload input.")?;
        let name_length = input.name.chars().count();
        if name_length == 0 || name_length > 240 || input.data_base64.is_empty() {
            return Err(WorkspaceError::InvalidInput("Invalid upload input."));
        }
        if input.data_base64.len() > MAX_UPLOAD_BASE64_CHARS {
            return Err(WorkspaceError::InvalidInput(
                "Upload exceeds the 20 MB limit.",
            ));
        }
        let extension = match input.mime_type.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => {
                return Err(WorkspaceError::InvalidInput(
                    "Unsupported upload MIME type.",
                ));
            }
        };
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(input.data_base64.trim())
            .map_err(|_| WorkspaceError::InvalidInput("Invalid upload input."))?;
        if bytes.is_empty() {
            return Err(WorkspaceError::InvalidInput("Invalid upload input."));
        }
        if bytes.len() > MAX_UPLOAD_BYTES {
            return Err(WorkspaceError::InvalidInput(
                "Upload exceeds the 20 MB limit.",
            ));
        }
        let directory = self.user_data_path.join("uploads");
        tokio::fs::create_dir_all(&directory)
            .await
            .map_err(|error| WorkspaceError::FileOperation(format!("Upload failed: {error}")))?;
        let local_path = directory.join(format!("{}.{extension}", Uuid::new_v4()));
        tokio::fs::write(&local_path, &bytes)
            .await
            .map_err(|error| WorkspaceError::FileOperation(format!("Upload failed: {error}")))?;
        Ok(json!({ "localPath": local_path.to_string_lossy() }))
    }

    pub fn list_events(&self, conversation_id: &str) -> WorkspaceResult<Value> {
        require_id(conversation_id)?;
        json_value(self.repository()?.list_events(conversation_id, 2_000)?)
    }

    pub fn set_conversation_model(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ConversationModelInput = parse(input, "Invalid conversation input.")?;
        require_id(&input.conversation_id)?;
        json_value(
            self.repository()?
                .set_conversation_claude_model(&input.conversation_id, input.model)?,
        )
    }

    pub fn provider_session(&self, conversation_id: &str) -> WorkspaceResult<Value> {
        require_id(conversation_id)?;
        let repository = self.repository()?;
        let Some(conversation) = repository.get_conversation(conversation_id)? else {
            return Ok(Value::Null);
        };
        let session =
            repository.find_provider_session(conversation_id, &conversation.active_provider)?;
        Ok(session.map_or(
            Value::Null,
            |session| json!({ "nativeSessionId": session.native_session_id }),
        ))
    }

    pub fn project_sessions(&self, project_id: &str) -> WorkspaceResult<Value> {
        require_id(project_id)?;
        let repository = self.repository()?;
        if repository.get_project(project_id)?.is_none() {
            return Err(StorageError::NotFound("Project not found.").into());
        }
        let mut sessions = repository.list_project_sessions(project_id)?;
        for session in &mut sessions {
            // Native transcript token statistics arrive with P6.8.
            session.token_totals = None;
        }
        sessions.sort_by(|left, right| {
            right
                .conversation_updated_at
                .cmp(&left.conversation_updated_at)
        });
        json_value(sessions)
    }

    /// Install the host-owned live PTY lookup used by worktree list/get and
    /// mutation guards. `Some(worktree_id)` scopes the query to one sandbox;
    /// `None` asks whether any terminal in the project is still running.
    /// Clones share the lookup, so command registration order does not matter.
    pub fn set_worktree_terminal_query(
        &self,
        query: impl Fn(&str, Option<&str>) -> bool + Send + Sync + 'static,
    ) -> WorkspaceResult<()> {
        let mut slot = self
            .worktree_terminal_query
            .write()
            .map_err(|_| WorkspaceError::InvalidInput("The terminal registry is unavailable."))?;
        *slot = Some(Arc::new(query));
        Ok(())
    }

    /// Install the host-owned terminal registry/session updater used by trusted
    /// worktree session binding. Clones observe the same host.
    pub fn set_worktree_terminal_session_host(
        &self,
        host: Arc<dyn crate::WorktreeTerminalHost>,
    ) -> WorkspaceResult<()> {
        let mut slot = self
            .worktree_terminal_session_host
            .write()
            .map_err(|_| WorkspaceError::InvalidInput("The terminal registry is unavailable."))?;
        *slot = Some(host);
        Ok(())
    }

    pub(crate) fn worktree_terminal_session_host(
        &self,
    ) -> WorkspaceResult<Option<Arc<dyn crate::WorktreeTerminalHost>>> {
        let host = self
            .worktree_terminal_session_host
            .read()
            .map_err(|_| WorkspaceError::InvalidInput("The terminal registry is unavailable."))?
            .clone();
        Ok(host)
    }

    /// Install the same desktop host that owns live PTYs and dock tiles. Project
    /// deletion never accepts renderer-provided process IDs or shell commands.
    pub fn set_project_lifecycle_host(
        &self,
        host: Arc<dyn crate::ProjectLifecycleHost>,
    ) -> WorkspaceResult<()> {
        let mut slot = self
            .project_lifecycle_host
            .write()
            .map_err(|_| WorkspaceError::InvalidInput("The desktop lifecycle is unavailable."))?;
        *slot = Some(host);
        Ok(())
    }

    pub(crate) fn project_lifecycle_host(
        &self,
    ) -> WorkspaceResult<Option<Arc<dyn crate::ProjectLifecycleHost>>> {
        let host = self
            .project_lifecycle_host
            .read()
            .map_err(|_| WorkspaceError::InvalidInput("The desktop lifecycle is unavailable."))?
            .clone();
        Ok(host)
    }

    pub(crate) fn worktree_has_running_terminal(
        &self,
        project_id: &str,
        worktree_id: &str,
    ) -> WorkspaceResult<bool> {
        self.running_terminal_query(project_id, Some(worktree_id))
    }

    pub(crate) fn project_has_running_terminal(&self, project_id: &str) -> WorkspaceResult<bool> {
        self.running_terminal_query(project_id, None)
    }

    fn running_terminal_query(
        &self,
        project_id: &str,
        worktree_id: Option<&str>,
    ) -> WorkspaceResult<bool> {
        let query = self
            .worktree_terminal_query
            .read()
            .map_err(|_| WorkspaceError::InvalidInput("The terminal registry is unavailable."))?
            .clone();
        Ok(query.is_some_and(|query| query(project_id, worktree_id)))
    }

    pub fn set_conversation_summarizer(
        &self,
        summarizer: Arc<crate::ConversationSummarizer>,
    ) -> WorkspaceResult<()> {
        *self
            .summarizer
            .write()
            .map_err(|_| WorkspaceError::InvalidInput("The summary service is unavailable."))? =
            Some(summarizer);
        Ok(())
    }

    pub fn set_claude_history(&self, history: Arc<crate::ClaudeHistory>) -> WorkspaceResult<()> {
        *self
            .claude_history
            .write()
            .map_err(|_| WorkspaceError::InvalidInput("Claude history is unavailable."))? =
            Some(history);
        Ok(())
    }

    pub async fn summarize_conversation(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ConversationIdInput = parse(input, "Invalid conversation summary input.")?;
        require_id(&input.conversation_id)?;
        let summarizer = self
            .summarizer
            .read()
            .map_err(|_| WorkspaceError::Summary("Conversation summaries are unavailable.".into()))?
            .clone()
            .ok_or_else(|| {
                WorkspaceError::Summary("Conversation summaries are unavailable.".into())
            })?;
        let conversation = summarizer.summarize(&input.conversation_id).await?;
        workspace_json(conversation)
    }

    pub async fn list_claude_history(&self, input: Value) -> WorkspaceResult<Value> {
        let input: ClaudeHistoryListInput = parse(input, "Invalid Claude history input.")?;
        require_id(&input.project_id)?;
        let (history, project, projects) = {
            let repository = self.repository()?;
            let history = self
                .claude_history
                .read()
                .map_err(|_| {
                    WorkspaceError::ClaudeHistory("Claude history is unavailable.".into())
                })?
                .clone()
                .ok_or_else(|| {
                    WorkspaceError::ClaudeHistory("Claude history is unavailable.".into())
                })?;
            let project = repository
                .get_project(&input.project_id)?
                .ok_or(StorageError::NotFound("Project not found."))?;
            (history, project, repository.list_projects()?)
        };
        workspace_json(history.list(&project, &projects).await?)
    }

    pub async fn read_claude_history(&self, input: Value) -> WorkspaceResult<Value> {
        let (history, project, projects, key) = self.history_read_parts(input)?;
        workspace_json(history.read(&project, &projects, &key).await?)
    }

    pub async fn adopt_claude_history(&self, input: Value) -> WorkspaceResult<Value> {
        let (history, project, projects, key) = self.history_read_parts(input)?;
        let resolved = history.resolve(&project, &projects, &key).await?;
        let mut repository = self.repository()?;
        if let Some(existing) = repository
            .find_conversation_by_native_session("claude-official", &resolved.native_session_id)?
        {
            return if existing.archived {
                workspace_json(repository.set_conversation_archived(&existing.id, false)?)
            } else {
                workspace_json(existing)
            };
        }
        let conversation = repository.create_conversation(CreateConversationInput {
            project_id: project.id,
            name: resolved.session.title,
            provider: "claude-official".to_owned(),
        })?;
        let provider_session =
            repository.get_or_create_provider_session(&conversation.id, "claude-official")?;
        repository.update_provider_session(
            &provider_session.id,
            coterm_storage::ProviderSessionPatch {
                native_session_id: Some(Some(resolved.native_session_id)),
                status: None,
            },
        )?;
        workspace_json(conversation)
    }

    fn history_read_parts(
        &self,
        input: Value,
    ) -> WorkspaceResult<(
        Arc<crate::ClaudeHistory>,
        coterm_contracts::dto::Project,
        Vec<coterm_contracts::dto::Project>,
        String,
    )> {
        let input: ClaudeHistoryReadInput = parse(input, "Invalid Claude history input.")?;
        require_id(&input.project_id)?;
        let repository = self.repository()?;
        let history = self
            .claude_history
            .read()
            .map_err(|_| WorkspaceError::ClaudeHistory("Claude history is unavailable.".into()))?
            .clone()
            .ok_or_else(|| {
                WorkspaceError::ClaudeHistory("Claude history is unavailable.".into())
            })?;
        let project = repository
            .get_project(&input.project_id)?
            .ok_or(StorageError::NotFound("Project not found."))?;
        Ok((history, project, repository.list_projects()?, input.key))
    }

    /// Share the single SQLite connection with host-owned terminal services.
    /// Callers must use the same mutex and must not hold its guard across await.
    pub fn repository_handle(&self) -> Arc<Mutex<Repository>> {
        Arc::clone(&self.repository)
    }

    pub fn app_version(&self) -> &str {
        self.app_version.as_ref()
    }

    pub fn user_data_path(&self) -> &std::path::Path {
        self.user_data_path.as_ref()
    }

    pub fn artifact_previews(&self) -> Arc<ArtifactPreviewStore> {
        Arc::clone(&self.artifact_previews)
    }

    fn repository(&self) -> WorkspaceResult<MutexGuard<'_, Repository>> {
        self.repository
            .lock()
            .map_err(|_| WorkspaceError::InvalidInput("The workspace repository is unavailable."))
    }

    fn approved_paths(&self) -> WorkspaceResult<MutexGuard<'_, HashSet<String>>> {
        self.approved_workspace_paths
            .lock()
            .map_err(|_| WorkspaceError::InvalidInput("The workspace picker state is unavailable."))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct GlobalSearchInputWire {
    query: String,
    #[serde(default = "default_search_limit")]
    limit: u32,
}

fn default_search_limit() -> u32 {
    50
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenameProjectInput {
    project_id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectStateInput {
    project_id: String,
    value: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReorderProjectsInput {
    project_ids: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct DeleteProjectInput {
    project_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ContinueConversationInput {
    source_conversation_id: String,
    target_provider: String,
}

const MAX_UPLOAD_BYTES: usize = 20_000_000;
/// Same ceiling as the shared upload schema (base64 of ~20 MB plus slack).
const MAX_UPLOAD_BASE64_CHARS: usize = 28_000_000;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UploadSaveInput {
    name: String,
    mime_type: String,
    data_base64: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RenameConversationInput {
    conversation_id: String,
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationStateInput {
    conversation_id: String,
    value: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct ConversationModelInput {
    conversation_id: String,
    model: ClaudeModel,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ConversationIdInput {
    conversation_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeHistoryListInput {
    project_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeHistoryReadInput {
    project_id: String,
    key: String,
}

fn workspace_json(value: impl Serialize) -> WorkspaceResult<Value> {
    serde_json::to_value(value)
        .map_err(|_| WorkspaceError::InvalidInput("Workspace response could not be serialized."))
}

fn parse<T: DeserializeOwned>(input: Value, message: &'static str) -> WorkspaceResult<T> {
    serde_json::from_value(input).map_err(|_| WorkspaceError::InvalidInput(message))
}

fn custom_profiles_json(settings: &Value) -> String {
    settings
        .get("customProfiles")
        .cloned()
        .unwrap_or_else(|| json!({}))
        .to_string()
}

fn object(input: Value, message: &'static str) -> WorkspaceResult<Map<String, Value>> {
    match input {
        Value::Object(object) => Ok(object),
        _ => Err(WorkspaceError::InvalidInput(message)),
    }
}

fn json_value<T: Serialize>(value: T) -> WorkspaceResult<Value> {
    serde_json::to_value(value).map_err(|error| WorkspaceError::Storage(error.into()))
}

fn require_id(value: &str) -> WorkspaceResult<()> {
    Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| WorkspaceError::InvalidInput("Invalid workspace ID."))
}

fn require_provider(value: &str) -> WorkspaceResult<()> {
    Regex::new(r"^[a-z][a-z0-9.-]{1,40}$")
        .expect("provider ID regex is valid")
        .is_match(value)
        .then_some(())
        .ok_or(WorkspaceError::InvalidInput("Invalid provider profile ID."))
}

fn require_non_empty(value: &str, maximum: usize, message: &'static str) -> WorkspaceResult<()> {
    if value.is_empty() || value.encode_utf16().count() > maximum {
        Err(WorkspaceError::InvalidInput(message))
    } else {
        Ok(())
    }
}

fn path_string(path: PathBuf) -> WorkspaceResult<String> {
    path.into_os_string()
        .into_string()
        .map_err(|_| WorkspaceError::InvalidInput("Workspace paths must be valid Unicode."))
}

fn workspace_key(path: &str) -> String {
    let normalized = path.replace('\\', "/");
    #[cfg(windows)]
    {
        normalized.to_lowercase()
    }
    #[cfg(not(windows))]
    {
        normalized
    }
}

#[cfg(test)]
mod tests {
    use std::{path::Path, time::Duration};

    use serde_json::{Value, json};
    use tempfile::TempDir;

    use crate::{AppEventBus, settings::default_settings};

    use super::WorkspaceOperations;

    fn operations(root: &Path) -> WorkspaceOperations {
        WorkspaceOperations::new(
            coterm_storage::Repository::open(root.join("ledger.sqlite")).expect("repository"),
            "1.5.80-test",
            root.join("user-data"),
            AppEventBus::default(),
        )
    }

    async fn project(operations: &WorkspaceOperations, root: &Path, name: &str) -> Value {
        let path = root.join(name);
        tokio::fs::create_dir_all(&path).await.expect("workspace");
        operations
            .approve_workspace_path(path.to_str().unwrap())
            .await
            .expect("approve path");
        operations
            .create_project(json!({
                "name": name,
                "workspacePath": path.to_string_lossy()
            }))
            .await
            .expect("create project")
    }

    #[tokio::test]
    async fn save_upload_writes_images_under_user_data_with_a_random_name() {
        use base64::Engine as _;
        let root = TempDir::new().expect("tempdir");
        let operations = operations(root.path());
        let encode = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);

        let saved = operations
            .save_upload(json!({
                "name": "../../evil.png",
                "mimeType": "image/png",
                "dataBase64": encode(b"\x89PNG-bytes"),
            }))
            .await
            .expect("upload");
        let path = Path::new(saved["localPath"].as_str().unwrap());
        assert_eq!(
            path.parent().unwrap(),
            root.path().join("user-data/uploads")
        );
        assert_eq!(path.extension().unwrap(), "png");
        assert!(!path.to_string_lossy().contains("evil"));
        assert_eq!(std::fs::read(path).unwrap(), b"\x89PNG-bytes");

        for (input, message) in [
            (
                json!({"name": "a.pdf", "mimeType": "application/pdf", "dataBase64": encode(b"x")}),
                "Unsupported upload MIME type.",
            ),
            (
                json!({"name": "a.png", "mimeType": "image/png", "dataBase64": "%%%not-base64"}),
                "Invalid upload input.",
            ),
            (
                json!({"name": "", "mimeType": "image/png", "dataBase64": encode(b"x")}),
                "Invalid upload input.",
            ),
            (
                json!({"name": "a.png", "mimeType": "image/png"}),
                "Invalid upload input.",
            ),
            (
                json!({"name": "a.png", "mimeType": "image/png", "dataBase64": encode(&vec![0_u8; 20_000_001])}),
                "Upload exceeds the 20 MB limit.",
            ),
        ] {
            let error = operations.save_upload(input).await.expect_err("rejected");
            assert_eq!(error.to_string(), message);
        }
    }

    #[test]
    fn workspace_operations_bootstraps_real_empty_storage_and_default_settings() {
        let root = TempDir::new().expect("tempdir");
        let operations = operations(root.path());
        let bootstrap = operations.bootstrap().expect("bootstrap");
        assert_eq!(bootstrap["projects"], json!([]));
        assert_eq!(bootstrap["conversations"], json!([]));
        assert_eq!(bootstrap["runningConversationIds"], json!([]));
        assert_eq!(bootstrap["appVersion"], "1.5.80-test");
        assert_eq!(bootstrap["startupAlerts"], "");
        assert!(
            bootstrap["userDataPath"]
                .as_str()
                .unwrap()
                .ends_with("user-data")
        );

        let settings = operations.get_settings().expect("settings");
        assert_eq!(settings, default_settings());
        assert_eq!(settings["defaultProvider"], "claude-official");
        assert_eq!(settings["voice"]["live"]["provider"], "cascade");
    }

    #[test]
    fn workspace_operations_restores_only_real_dock_structure() {
        let root = TempDir::new().expect("tempdir");
        let initial = operations(root.path());
        assert_eq!(
            initial.get_dock_layout().unwrap(),
            json!({
                "tiles": [], "selectedTerminalId": null, "exclusiveTerminalId": null,
                "rows": [], "cols": [], "ptyCols": 100, "ptyRows": 28
            })
        );

        let user_data = root.path().join("user-data");
        std::fs::create_dir_all(&user_data).unwrap();
        std::fs::write(
            user_data.join("dock-layout.json"),
            serde_json::to_string(&json!({
                "tiles": [{ "terminalId": "dead-process" }],
                "selectedTerminalId": "dead-process",
                "rows": [0.75, 0.25], "cols": [[0.6, 0.4], [1.0]],
                "ptyCols": 132, "ptyRows": 40
            }))
            .unwrap(),
        )
        .unwrap();
        let restored = operations(root.path())
            .get_dock_layout()
            .expect("restore layout in a cold workspace process");
        assert_eq!(
            restored["tiles"],
            json!([]),
            "dead PTYs are not resurrected"
        );
        assert_eq!(restored["selectedTerminalId"], Value::Null);
        assert_eq!(restored["rows"], json!([0.75, 0.25]));
        assert_eq!(restored["ptyCols"], 132);
    }

    #[test]
    fn workspace_operations_settings_patch_is_deep_and_atomic() {
        let root = TempDir::new().expect("tempdir");
        let operations = operations(root.path());
        let saved = operations
            .set_settings(json!({
                "locale": "en-US",
                "agentApi": { "rateLimit": { "terminalPerMinute": 12 } },
                "browserNetwork": { "allowHosts": [" Example.COM "] },
                "customProfiles": { "team.free": { "local": true, "env": {} } }
            }))
            .expect("save patch");
        assert_eq!(saved["locale"], "en-US");
        assert_eq!(saved["agentApi"]["rateLimit"]["terminalPerMinute"], 12);
        assert_eq!(saved["agentApi"]["rateLimit"]["browserPerMinute"], 30);
        assert_eq!(
            saved["browserNetwork"]["allowHosts"],
            json!(["example.com"])
        );
        assert_eq!(saved["voice"]["lang"], "zh-TW");

        let error = operations.set_settings(json!({
            "agentApi": { "rateLimit": { "terminalPerMinute": 0 } }
        }));
        assert!(error.is_err(), "invalid patch must be rejected");
        assert_eq!(
            operations.get_settings().unwrap()["agentApi"]["rateLimit"]["terminalPerMinute"],
            12,
            "failed validation must leave the stored bytes untouched"
        );
        let fallback = operations
            .set_settings(json!({ "defaultProvider": "not a valid provider" }))
            .expect("catch legacy provider");
        assert_eq!(fallback["defaultProvider"], "claude-official");
    }

    #[tokio::test]
    async fn workspace_operations_project_crud_requires_picker_grant() {
        let root = TempDir::new().expect("tempdir");
        let operations = operations(root.path());
        let workspace = root.path().join("專案 🦀");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        let denied = operations
            .create_project(json!({ "name": "Denied", "workspacePath": workspace }))
            .await;
        assert!(
            denied.is_err(),
            "direct renderer paths are not pre-approved"
        );

        let first = project(&operations, root.path(), "first").await;
        let second = project(&operations, root.path(), "second").await;
        assert_ne!(first["id"], second["id"]);
        let renamed = operations
            .rename_project(json!({ "projectId": first["id"], "name": "改名" }))
            .expect("rename");
        assert_eq!(renamed["name"], "改名");
        assert_eq!(
            operations
                .pin_project(json!({ "projectId": first["id"], "value": true }))
                .unwrap()["pinned"],
            true
        );
        let ordered = operations
            .reorder_projects(json!({ "projectIds": [second["id"], first["id"]] }))
            .expect("reorder");
        assert_eq!(ordered[0]["id"], first["id"], "pinned projects stay first");

        assert_eq!(
            operations
                .archive_project(json!({ "projectId": second["id"], "value": true }))
                .unwrap()["archived"],
            true
        );
        assert_eq!(
            operations.bootstrap().unwrap()["archivedProjects"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
        operations
            .delete_project(json!({ "projectId": second["id"] }))
            .await
            .expect("delete");
        assert!(
            matches!(
                operations.archive_project(json!({ "projectId": second["id"], "value": false })),
                Err(super::WorkspaceError::Storage(
                    coterm_storage::StorageError::NotFound("Project not found.")
                ))
            ),
            "deleted IDs remain not found"
        );
    }

    #[tokio::test]
    async fn workspace_operations_conversation_lifecycle_matches_wire_json() {
        let root = TempDir::new().expect("tempdir");
        let operations = operations(root.path());
        let project = project(&operations, root.path(), "conversation-project").await;
        let created = operations
            .create_conversation(json!({
                "projectId": project["id"],
                "name": "新的對話"
            }))
            .expect("create conversation");
        assert_eq!(created["activeProvider"], "claude-official");
        assert_eq!(created["primaryProvider"], "claude-official");
        assert_eq!(created["claudeModel"], "default");
        assert!(created["summary"].is_null());
        assert_eq!(
            operations
                .provider_session(created["id"].as_str().unwrap())
                .unwrap(),
            Value::Null
        );
        assert_eq!(
            operations
                .list_events(created["id"].as_str().unwrap())
                .unwrap(),
            json!([])
        );

        let continued = operations
            .continue_conversation(json!({
                "sourceConversationId": created["id"],
                "targetProvider": "codex-official"
            }))
            .expect("continue");
        assert_eq!(continued["continuedFromConversationId"], created["id"]);
        assert_eq!(continued["activeProvider"], "codex-official");
        assert_eq!(
            operations
                .set_conversation_model(json!({
                    "conversationId": created["id"],
                    "model": "sonnet"
                }))
                .unwrap()["claudeModel"],
            "sonnet"
        );
        assert_eq!(
            operations
                .rename_conversation(json!({
                    "conversationId": created["id"], "name": "改名對話"
                }))
                .unwrap()["name"],
            "改名對話"
        );
        assert_eq!(
            operations
                .archive_conversation(json!({
                    "conversationId": created["id"], "value": true
                }))
                .unwrap()["archived"],
            true
        );
        assert!(
            operations.bootstrap().unwrap()["archivedConversations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|conversation| conversation["id"] == created["id"])
        );
        operations
            .delete_conversation(created["id"].as_str().unwrap())
            .await
            .expect("delete conversation");
        assert_eq!(
            operations
                .provider_session(created["id"].as_str().unwrap())
                .unwrap(),
            Value::Null
        );
    }

    #[tokio::test]
    async fn workspace_operations_global_search_reads_the_native_index_snapshot() {
        let root = TempDir::new().expect("tempdir");
        let operations = operations(root.path());
        let project = project(&operations, root.path(), "searchable-甲乙丙").await;
        let mut hits = json!([]);
        for _ in 0..80 {
            hits = operations
                .search(json!({ "query": "甲乙丙", "limit": 10 }))
                .expect("search");
            if !hits.as_array().unwrap().is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert_eq!(
            hits.as_array().unwrap().len(),
            1,
            "background index must finish"
        );
        assert_eq!(hits[0]["id"], project["id"]);
        assert_eq!(hits[0]["kind"], "project");
        assert!(
            operations
                .search(json!({ "query": "甲乙丙", "limit": 0 }))
                .is_err()
        );
        let mut status = json!({});
        for _ in 0..80 {
            status = operations.session_index_status().unwrap();
            if status["lastCompletedAt"].is_string() && status["syncing"] == false {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            status["lastCompletedAt"].is_string(),
            "native transcript index completion must be visible to the existing status command"
        );
        assert_eq!(status["syncing"], false);
    }

    #[test]
    fn workspace_operations_rejects_bad_ids_and_failed_input_keeps_database_valid() {
        let root = TempDir::new().expect("tempdir");
        let operations = operations(root.path());
        assert!(
            operations
                .rename_project(json!({ "projectId": "bad", "name": "x" }))
                .is_err()
        );
        assert!(operations.list_events("bad").is_err());
        assert!(
            operations
                .create_conversation(
                    json!({ "projectId": uuid::Uuid::new_v4().to_string(), "name": "missing" })
                )
                .is_err()
        );
        assert!(
            operations.bootstrap().is_ok(),
            "failures never poison the repository"
        );
    }
}
