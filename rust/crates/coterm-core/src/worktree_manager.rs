//! Native Git worktree creation, diff inspection, guarded merge/abort, and
//! conservative cleanup.
//!
//! Git is always invoked with an argument vector through the shared bounded
//! helper. Worktree directories are generated below Coterm's user-data root and
//! pass the same canonical path policy as other renderer-reachable filesystem
//! operations. Project deletion composes these guards through the shared
//! workspace lifecycle host without weakening the per-worktree dirty checks.

use std::{
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    MergeDiffSummary, TerminalInfo, TerminalStatus, Worktree, WorktreeBindSessionInput,
    WorktreeCreateInput, WorktreeIdInput, WorktreeMergeInput, WorktreeResumeInput, WorktreeStatus,
};
use coterm_security::{GitHelperOptions, PathPolicyOptions, assert_allowed_path, git};
use coterm_storage::{CreateWorktreeRecord, Repository, StorageError};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

use crate::{WorkspaceError, WorkspaceOperations, WorkspaceResult};

/// Host-owned live PTY access for trusted worktree session binding and resume.
/// Implementations must resolve terminals from the same registry used by the
/// renderer; the manager never creates a terminal or accepts a caller command.
pub trait WorktreeTerminalHost: Send + Sync {
    fn terminal(&self, terminal_id: &str) -> Option<TerminalInfo>;
    fn set_native_session_id(&self, terminal_id: &str, native_session_id: &str);
}

#[derive(Clone)]
pub struct WorktreeManager {
    repository: Arc<Mutex<Repository>>,
    worktrees_root: Arc<PathBuf>,
    workspace: WorkspaceOperations,
}

impl WorktreeManager {
    pub fn new(operations: &WorkspaceOperations) -> Self {
        Self {
            repository: operations.repository_handle(),
            worktrees_root: Arc::new(operations.user_data_path().join("worktrees")),
            workspace: operations.clone(),
        }
    }

    pub async fn create(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeCreateInput = parse(input, "Invalid worktree input.")?;
        require_uuid(&input.project_id)?;
        let project = self
            .repository()?
            .get_project(&input.project_id)?
            .ok_or(StorageError::NotFound("Project not found."))?;
        let repository_path = path_string(Path::new(&project.workspace_path))?;
        require_git_repository(&repository_path).await?;

        let id = Uuid::new_v4().to_string();
        let branch = input
            .branch
            .unwrap_or_else(|| format!("codex/{}", &id.replace('-', "")[..8]));
        validate_branch(&branch, &repository_path).await?;
        let base_ref = resolve_base_ref(input.base_ref.as_deref(), &repository_path).await?;
        validate_base_ref(&base_ref, &repository_path).await?;

        let parent = self.worktrees_root.join(&project.id);
        tokio::fs::create_dir_all(&parent)
            .await
            .map_err(|error| operation_error(format!("Could not create worktree root: {error}")))?;
        let id = Uuid::new_v4().to_string();
        let relative_path = Path::new(&project.id).join(&id);
        let worktree_path = self.allowed_worktree_path(&relative_path, true).await?;
        let worktree_path_string = path_string(&worktree_path)?;
        if tokio::fs::symlink_metadata(&worktree_path).await.is_ok() {
            return Err(operation_error("Worktree path already exists."));
        }
        require_branch_absent(&branch, &repository_path).await?;
        if let Err(error) = git(
            [
                "worktree",
                "add",
                "-b",
                branch.as_str(),
                worktree_path_string.as_str(),
                base_ref.as_str(),
            ],
            &GitHelperOptions::new(&repository_path).with_timeout_ms(60_000),
        )
        .await
        {
            rollback_created_worktree(&repository_path, &worktree_path, &branch).await;
            return Err(operation_error(error.to_string()));
        }

        let created = self.repository()?.create_worktree(CreateWorktreeRecord {
            id,
            project_id: project.id,
            branch: branch.clone(),
            worktree_path: worktree_path_string,
            base_ref,
            permissions_preset: input.permissions_preset.unwrap_or_default(),
        });
        match created {
            Ok(worktree) => json_value(worktree),
            Err(error) => {
                rollback_created_worktree(&repository_path, &worktree_path, &branch).await;
                Err(error.into())
            }
        }
    }

    /// Return the persisted sandbox for trusted production orchestration guards.
    /// Path validation remains the responsibility of the operation that uses it.
    pub fn get(&self, worktree_id: &str) -> WorkspaceResult<Option<Worktree>> {
        Ok(self.repository()?.get_worktree(worktree_id)?)
    }

    pub async fn diff_summary(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeIdInput = parse(input, "Invalid worktree input.")?;
        require_uuid(&input.worktree_id)?;
        let worktree = self.required_worktree(&input.worktree_id)?;
        if worktree.status != WorktreeStatus::Active {
            return Err(operation_error(format!(
                "Worktree is not active (status: {}).",
                worktree_status_name(worktree.status)
            )));
        }
        let worktree_path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), true)
            .await?;
        let worktree_path = path_string(&worktree_path)?;
        let dirty = git_stdout(["status", "--porcelain"], &worktree_path)
            .await
            .map(|status| !status.trim().is_empty())
            .unwrap_or(true);
        let diff_range = format!("{}...HEAD", worktree.base_ref);
        let commit_range = format!("{}..HEAD", worktree.base_ref);
        let (diff_stat, commits) = tokio::join!(
            async {
                git_stdout(["diff", "--stat", diff_range.as_str()], &worktree_path)
                    .await
                    .unwrap_or_default()
            },
            async {
                git_stdout(["log", "--oneline", commit_range.as_str()], &worktree_path)
                    .await
                    .unwrap_or_default()
            }
        );
        json_value(MergeDiffSummary {
            worktree_id: worktree.id,
            branch: worktree.branch,
            base_ref: worktree.base_ref,
            diff_stat,
            commits,
            dirty,
        })
    }

    /// Validate the exact active sandbox requested by a dock tile and return a
    /// canonical path under Coterm's worktree root. Cold restore treats an error
    /// as a non-binding condition; interactive open returns it to the caller.
    pub async fn active_worktree_path(
        &self,
        project_id: &str,
        worktree_id: &str,
    ) -> WorkspaceResult<String> {
        require_uuid(project_id)?;
        require_uuid(worktree_id)?;
        let worktree = self.required_worktree(worktree_id)?;
        if worktree.project_id != project_id {
            return Err(WorkspaceError::InvalidInput(
                "Worktree does not belong to this project.",
            ));
        }
        if worktree.status != WorktreeStatus::Active {
            return Err(operation_error(format!(
                "Worktree is not active (status: {}).",
                worktree_status_name(worktree.status)
            )));
        }
        let path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), true)
            .await?;
        path_string(&path)
    }

    /// Bind only provider session metadata after proving the requested live PTY
    /// still belongs to this exact active sandbox. `resumeCommand` is an
    /// untrusted JSON hint for the later profile-aware builder, never shell
    /// text supplied by the caller or executed by this method.
    pub async fn bind_session(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeBindSessionInput = parse(input, "Invalid worktree session input.")?;
        require_uuid(&input.worktree_id)?;
        require_uuid(&input.terminal_id)?;
        require_bounded_nonempty(&input.native_session_id, 120, "Invalid native session ID.")?;
        require_bounded_nonempty(&input.agent_profile, 80, "Invalid agent profile.")?;
        let worktree = self.required_worktree(&input.worktree_id)?;
        let host = self.terminal_host()?;
        self.require_bound_terminal(
            &worktree,
            &input.terminal_id,
            &input.agent_profile,
            host.as_ref(),
        )
        .await?;

        let hint = serde_json::to_string(&serde_json::json!({
            "profile": input.agent_profile,
            "sessionId": input.native_session_id,
        }))
        .map_err(|error| WorkspaceError::Storage(error.into()))?;
        self.repository()?.bind_worktree_session(
            &input.worktree_id,
            &input.native_session_id,
            &hint,
        )?;
        // Match the original ordering: a failed database write must not update
        // PTY metadata. The host setter is intentionally non-throwing and emits
        // terminalListChanged for an existing terminal.
        host.set_native_session_id(&input.terminal_id, &input.native_session_id);
        let mut bound = self.required_worktree(&input.worktree_id)?;
        bound.has_running_terminal = true;
        json_value(bound)
    }

    /// Rebuild a resume command from the current active profile table. The
    /// persisted `resumeCommand` is only an untrusted `{profile, sessionId}`
    /// hint; this method never executes it or writes terminal/session state.
    pub async fn resume(
        &self,
        input: Value,
        commands: &dyn crate::WorktreeResumeCommands,
    ) -> WorkspaceResult<Value> {
        let input: WorktreeResumeInput = parse(input, "Invalid worktree resume input.")?;
        require_uuid(&input.worktree_id)?;
        require_uuid(&input.terminal_id)?;
        let mut worktree = self.required_worktree(&input.worktree_id)?;
        if worktree.status != WorktreeStatus::Active {
            return Err(operation_error(format!(
                "Worktree is not active (status: {}).",
                worktree_status_name(worktree.status)
            )));
        }
        let Some(native_session_id) = worktree.native_session_id.as_deref() else {
            return Err(operation_error("Worktree has no bound native session id."));
        };
        let hint = worktree
            .resume_command
            .as_deref()
            .and_then(|hint| serde_json::from_str::<Value>(hint).ok())
            .unwrap_or(Value::Null);
        let profile = hint.get("profile").and_then(Value::as_str).unwrap_or("");
        let session_id = hint.get("sessionId").and_then(Value::as_str).unwrap_or("");
        if profile.is_empty() || session_id.is_empty() {
            return Err(operation_error(
                "Worktree resume hint is missing profile or sessionId.",
            ));
        }
        if session_id != native_session_id {
            return Err(operation_error(
                "Resume sessionId does not match the bound native session id.",
            ));
        }
        if session_id.len() > 120
            || !session_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
        {
            return Err(operation_error(
                "Resume sessionId failed schema validation.",
            ));
        }
        let host = self.terminal_host()?;
        let terminal = host
            .terminal(&input.terminal_id)
            .ok_or_else(|| operation_error("Resume terminal not found."))?;
        self.require_bound_terminal(&worktree, &terminal.id, profile, host.as_ref())
            .await?;
        let settings = self.workspace.get_settings()?;
        let command_path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), false)
            .await?;
        let command = commands
            .build_worktree_resume_command(
                profile,
                &path_string(&command_path)?,
                session_id,
                &settings,
            )
            .map_err(operation_error)?
            .ok_or_else(|| {
                operation_error(format!(
                    "Profile {profile} is not allowed for worktree resume."
                ))
            })?;
        worktree.has_running_terminal = true;
        Ok(serde_json::json!({
            "command": command,
            "worktree": worktree,
        }))
    }

    pub async fn merge(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeMergeInput = parse(input, "Invalid worktree input.")?;
        require_uuid(&input.worktree_id)?;
        if !input.confirm {
            return Err(WorkspaceError::InvalidInput(
                "Merge requires explicit confirmation.",
            ));
        }
        let worktree = self.required_worktree(&input.worktree_id)?;
        if worktree.status != WorktreeStatus::Active {
            return Err(operation_error(format!(
                "Worktree is not active (status: {}).",
                worktree_status_name(worktree.status)
            )));
        }
        // Merging updates the main checkout, so even an unrelated running PTY
        // in this project can observe or modify files mid-merge.
        if self
            .workspace
            .project_has_running_terminal(&worktree.project_id)?
        {
            return Err(operation_error(
                "A terminal is still running in this worktree. Close it first.",
            ));
        }
        let worktree_path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), true)
            .await?;
        let worktree_path = path_string(&worktree_path)?;
        // A missing checkout, an invalid repository, and real dirt all fail
        // closed here: merge must never silently skip uncommitted files.
        let sandbox_clean = git_stdout(["status", "--porcelain"], &worktree_path)
            .await
            .map(|status| status.trim().is_empty())
            .unwrap_or(false);
        if !sandbox_clean {
            return Err(operation_error(
                "Worktree has uncommitted changes; commit or abort before merging.",
            ));
        }
        let project = self
            .repository()?
            .get_project(&worktree.project_id)?
            .ok_or(StorageError::NotFound("Project not found."))?;
        let main_status = git_stdout(["status", "--porcelain"], &project.workspace_path).await?;
        if !main_status.trim().is_empty() {
            return Err(operation_error(
                "Main working tree has uncommitted changes; merge refused.",
            ));
        }
        let main_branch = git(
            ["symbolic-ref", "--quiet", "--short", "HEAD"],
            &GitHelperOptions::new(&project.workspace_path),
        )
        .await
        .ok()
        .map(|output| output.stdout.trim().to_owned())
        .filter(|branch| !branch.is_empty());
        if main_branch.as_deref() != Some(worktree.base_ref.as_str()) {
            return Err(operation_error(format!(
                "Main working tree must be on base branch {}; merge refused.",
                worktree.base_ref
            )));
        }

        validate_branch(&worktree.branch, &project.workspace_path).await?;
        let merge = git(
            ["merge", "--no-ff", "--no-edit", worktree.branch.as_str()],
            &GitHelperOptions::new(&project.workspace_path).with_timeout_ms(60_000),
        )
        .await;
        if let Err(error) = merge {
            let unmerged = git_stdout(
                ["diff", "--name-only", "--diff-filter=U"],
                &project.workspace_path,
            )
            .await
            .unwrap_or_default();
            // Best effort on every failed merge, including non-conflict errors.
            // The worktree remains available for inspection and explicit abort.
            let _ = git(
                ["merge", "--abort"],
                &GitHelperOptions::new(&project.workspace_path),
            )
            .await;
            let message = error.to_string();
            let conflict = message.to_ascii_lowercase().contains("conflict");
            if !unmerged.trim().is_empty() || conflict {
                self.repository()?.update_worktree_status(
                    &worktree.id,
                    WorktreeStatus::Conflict,
                    None,
                )?;
                return Err(operation_error(
                    "Merge conflict. The worktree is left in conflict status for manual resolution.",
                ));
            }
            return Err(operation_error(message));
        }
        self.set_closed_status(&worktree.id, WorktreeStatus::Merged)
    }

    pub async fn abort(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeIdInput = parse(input, "Invalid worktree input.")?;
        require_uuid(&input.worktree_id)?;
        let worktree = self.required_worktree(&input.worktree_id)?;
        if !matches!(
            worktree.status,
            WorktreeStatus::Active | WorktreeStatus::Conflict
        ) {
            return Err(operation_error(format!(
                "Worktree cannot be aborted (status: {}).",
                worktree_status_name(worktree.status)
            )));
        }
        if self
            .workspace
            .worktree_has_running_terminal(&worktree.project_id, &worktree.id)?
        {
            return Err(operation_error(
                "A terminal is still running in this worktree. Close it first.",
            ));
        }
        // Abort is deliberately non-destructive. There may be no merge in
        // progress (or no checkout at all); both Git failures are ignored.
        let worktree_path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), true)
            .await?;
        let _ = git(
            ["merge", "--abort"],
            &GitHelperOptions::new(path_string(&worktree_path)?),
        )
        .await;
        self.set_closed_status(&worktree.id, WorktreeStatus::Aborted)
    }

    /// Refuse project deletion before any live desktop resource is closed when
    /// a sandbox contains uncommitted work (or Git cannot prove it is clean).
    pub async fn assert_project_can_delete(&self, project_id: &str) -> WorkspaceResult<()> {
        require_uuid(project_id)?;
        let worktrees = self.repository()?.list_worktrees(project_id)?;
        for worktree in worktrees {
            let path = self
                .allowed_worktree_path(Path::new(&worktree.worktree_path), true)
                .await?;
            if tokio::fs::metadata(&path).await.is_err() {
                continue;
            }
            let dirty = git_stdout(["status", "--porcelain"], &path_string(&path)?)
                .await
                .map(|status| !status.trim().is_empty())
                .unwrap_or(true);
            if dirty {
                return Err(operation_error(format!(
                    "Worktree {} has uncommitted changes; project deletion refused.",
                    worktree.id
                )));
            }
        }
        Ok(())
    }

    /// Reconcile one active row at startup. Missing physical sandboxes become
    /// closed historical rows; directories, branches, and other statuses remain
    /// untouched, matching the original conservative recovery behavior.
    pub async fn reconcile(&self, worktree_id: &str) -> WorkspaceResult<()> {
        require_uuid(worktree_id)?;
        let Some(worktree) = self.repository()?.get_worktree(worktree_id)? else {
            return Ok(());
        };
        if worktree.status != WorktreeStatus::Active {
            return Ok(());
        }
        let path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), true)
            .await?;
        if tokio::fs::metadata(&path).await.is_ok() {
            return Ok(());
        }
        let closed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        self.repository()?.update_worktree_status(
            worktree_id,
            WorktreeStatus::Closed,
            Some(closed_at),
        )?;
        Ok(())
    }

    pub async fn cleanup(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeIdInput = parse(input, "Invalid worktree input.")?;
        require_uuid(&input.worktree_id)?;
        let Some(worktree) = self.repository()?.get_worktree(&input.worktree_id)? else {
            return Ok(Value::Null);
        };
        if self
            .workspace
            .worktree_has_running_terminal(&worktree.project_id, &worktree.id)?
        {
            return Err(operation_error(
                "A terminal is still running in this worktree; close it first.",
            ));
        }
        let project = self
            .repository()?
            .get_project(&worktree.project_id)?
            .ok_or(StorageError::NotFound(
                "Project not found; refusing to remove an unverified worktree path.",
            ))?;
        let worktree_path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), true)
            .await?;
        if tokio::fs::symlink_metadata(&worktree_path).await.is_ok() {
            let worktree_path = self
                .allowed_worktree_path(Path::new(&worktree.worktree_path), false)
                .await?;
            let cached_path = worktree_path.to_string_lossy().into_owned();
            if !git_stdout(["status", "--porcelain"], &cached_path)
                .await?
                .trim()
                .is_empty()
            {
                return Err(operation_error(
                    "Worktree has uncommitted changes; cleanup refused.",
                ));
            }
            git(
                ["worktree", "remove", cached_path.as_str()],
                &GitHelperOptions::new(&project.workspace_path).with_timeout_ms(60_000),
            )
            .await
            .map_err(|error| operation_error(error.to_string()))?;
        } else {
            let _ = git(
                ["worktree", "prune"],
                &GitHelperOptions::new(&project.workspace_path),
            )
            .await;
        }
        self.repository()?.delete_worktree(&input.worktree_id)?;
        Ok(Value::Null)
    }

    fn terminal_host(&self) -> WorkspaceResult<Arc<dyn WorktreeTerminalHost>> {
        self.workspace
            .worktree_terminal_session_host()?
            .ok_or_else(|| operation_error("Terminal integration is unavailable."))
    }

    async fn require_bound_terminal(
        &self,
        worktree: &Worktree,
        terminal_id: &str,
        agent_profile: &str,
        host: &dyn WorktreeTerminalHost,
    ) -> WorkspaceResult<TerminalInfo> {
        if worktree.status != WorktreeStatus::Active {
            return Err(operation_error(format!(
                "Worktree is not active (status: {}).",
                worktree_status_name(worktree.status)
            )));
        }
        let terminal = host
            .terminal(terminal_id)
            .ok_or_else(|| operation_error("Terminal not found."))?;
        if terminal.status != TerminalStatus::Running {
            return Err(operation_error("Terminal is not running."));
        }
        if terminal.project_id != worktree.project_id
            || terminal.worktree_id.as_deref() != Some(worktree.id.as_str())
        {
            return Err(operation_error("Terminal is not bound to this worktree."));
        }
        if terminal.agent_profile.as_deref() != Some(agent_profile) {
            return Err(operation_error("Terminal agent profile does not match."));
        }
        // In addition to the original normalized cwd equality, retain P4.6's
        // canonical containment boundary for every persisted/renderer path.
        let worktree_path = self
            .allowed_worktree_path(Path::new(&worktree.worktree_path), false)
            .await?;
        let terminal_path = self
            .allowed_worktree_path(Path::new(&terminal.cwd), false)
            .await?;
        let cwd_matches = paths_equal(&worktree_path, &terminal_path);
        if !cwd_matches {
            return Err(operation_error(
                "Terminal working directory does not match the worktree path.",
            ));
        }
        Ok(terminal)
    }

    async fn allowed_worktree_path(
        &self,
        candidate: &Path,
        allow_missing: bool,
    ) -> WorkspaceResult<PathBuf> {
        let requested = if candidate.is_absolute() {
            candidate.to_path_buf()
        } else {
            self.worktrees_root.join(candidate)
        };
        let requested = path_string(&requested)?;
        let mut options = PathPolicyOptions::new([self.worktrees_root.as_path()]);
        if allow_missing {
            options = options.allow_missing();
        }
        Ok(assert_allowed_path(&requested, &options).await?)
    }

    fn repository(&self) -> WorkspaceResult<std::sync::MutexGuard<'_, Repository>> {
        self.repository
            .lock()
            .map_err(|_| WorkspaceError::InvalidInput("The workspace repository is unavailable."))
    }

    fn required_worktree(&self, worktree_id: &str) -> WorkspaceResult<Worktree> {
        self.repository()?
            .get_worktree(worktree_id)?
            .ok_or_else(|| StorageError::NotFound("Worktree not found.").into())
    }

    fn set_closed_status(
        &self,
        worktree_id: &str,
        status: WorktreeStatus,
    ) -> WorkspaceResult<Value> {
        let closed_at = Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true);
        let mut repository = self.repository()?;
        repository.update_worktree_status(worktree_id, status, Some(closed_at))?;
        let worktree = repository
            .get_worktree(worktree_id)?
            .ok_or(StorageError::NotFound("Worktree not found."))?;
        drop(repository);
        json_value(worktree)
    }
}

async fn require_git_repository(repository_path: &str) -> WorkspaceResult<()> {
    let output = git_stdout(["rev-parse", "--is-inside-work-tree"], repository_path).await?;
    if output.trim() != "true" {
        return Err(operation_error("Project is not a Git repository."));
    }
    Ok(())
}

async fn validate_branch(branch: &str, repository_path: &str) -> WorkspaceResult<()> {
    let valid_characters = branch
        .chars()
        .all(|character| character.is_ascii_alphanumeric() || "./_@-".contains(character));
    if branch.is_empty()
        || branch.encode_utf16().count() > 180
        || branch.starts_with(['.', '-'])
        || branch.contains("..")
        || branch.ends_with('.')
        || branch.ends_with(".lock")
        || !valid_characters
    {
        return Err(WorkspaceError::InvalidInput("Worktree branch is invalid."));
    }
    git(
        ["check-ref-format", "--branch", branch],
        &GitHelperOptions::new(repository_path),
    )
    .await
    .map_err(|_| WorkspaceError::InvalidInput("Worktree branch is invalid."))?;
    Ok(())
}

async fn resolve_base_ref(
    requested: Option<&str>,
    repository_path: &str,
) -> WorkspaceResult<String> {
    if let Some(requested) = requested.filter(|requested| *requested != "HEAD") {
        return Ok(requested
            .strip_prefix("refs/heads/")
            .unwrap_or(requested)
            .to_owned());
    }
    let current = git_stdout(["branch", "--show-current"], repository_path).await?;
    let current = current.trim();
    if !current.is_empty() {
        return Ok(current.to_owned());
    }
    Ok(git_stdout(["rev-parse", "HEAD"], repository_path)
        .await?
        .trim()
        .to_owned())
}

async fn require_branch_absent(branch: &str, repository_path: &str) -> WorkspaceResult<()> {
    let reference = format!("refs/heads/{branch}");
    match git(
        ["show-ref", "--verify", "--quiet", reference.as_str()],
        &GitHelperOptions::new(repository_path),
    )
    .await
    {
        Ok(_) => Err(operation_error("Worktree branch already exists.")),
        Err(error) if error.exit_code == Some(1) => Ok(()),
        Err(error) => Err(operation_error(error.to_string())),
    }
}

async fn validate_base_ref(base_ref: &str, repository_path: &str) -> WorkspaceResult<()> {
    if base_ref.is_empty() || base_ref.starts_with('-') || base_ref.encode_utf16().count() > 200 {
        return Err(WorkspaceError::InvalidInput(
            "Worktree base ref is invalid.",
        ));
    }
    let commit = format!("{base_ref}^{{commit}}");
    git(
        ["rev-parse", "--verify", commit.as_str()],
        &GitHelperOptions::new(repository_path),
    )
    .await
    .map_err(|_| WorkspaceError::InvalidInput("Worktree base ref is invalid."))?;
    Ok(())
}

async fn rollback_created_worktree(repository_path: &str, worktree_path: &Path, branch: &str) {
    let path = worktree_path.to_string_lossy().into_owned();
    let _ = git(
        ["worktree", "remove", "--force", path.as_str()],
        &GitHelperOptions::new(repository_path).with_timeout_ms(60_000),
    )
    .await;
    let _ = tokio::fs::remove_dir_all(worktree_path).await;
    let _ = git(
        ["worktree", "prune"],
        &GitHelperOptions::new(repository_path),
    )
    .await;
    let _ = git(
        ["branch", "-D", branch],
        &GitHelperOptions::new(repository_path),
    )
    .await;
}

async fn git_stdout<const N: usize>(
    args: [&str; N],
    repository_path: &str,
) -> WorkspaceResult<String> {
    Ok(git(args, &GitHelperOptions::new(repository_path))
        .await
        .map_err(|error| operation_error(error.to_string()))?
        .stdout)
}

fn parse<T: DeserializeOwned>(input: Value, message: &'static str) -> WorkspaceResult<T> {
    serde_json::from_value(input).map_err(|_| WorkspaceError::InvalidInput(message))
}

fn json_value<T: Serialize>(value: T) -> WorkspaceResult<Value> {
    serde_json::to_value(value).map_err(|error| WorkspaceError::Storage(error.into()))
}

fn require_uuid(value: &str) -> WorkspaceResult<()> {
    Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| WorkspaceError::InvalidInput("Invalid workspace ID."))
}

fn require_bounded_nonempty(
    value: &str,
    maximum_utf16: usize,
    message: &'static str,
) -> WorkspaceResult<()> {
    if value.is_empty() || value.encode_utf16().count() > maximum_utf16 {
        return Err(WorkspaceError::InvalidInput(message));
    }
    Ok(())
}

#[cfg(not(windows))]
fn paths_equal(left: &Path, right: &Path) -> bool {
    left == right
}

#[cfg(windows)]
fn paths_equal(left: &Path, right: &Path) -> bool {
    left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
}

fn path_string(path: &Path) -> WorkspaceResult<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or(WorkspaceError::InvalidInput("Worktree path is invalid."))
}

fn worktree_status_name(status: WorktreeStatus) -> &'static str {
    match status {
        WorktreeStatus::Active => "active",
        WorktreeStatus::Merged => "merged",
        WorktreeStatus::Aborted => "aborted",
        WorktreeStatus::Conflict => "conflict",
        WorktreeStatus::Closed => "closed",
    }
}

fn operation_error(message: impl Into<String>) -> WorkspaceError {
    WorkspaceError::FileOperation(message.into())
}

#[cfg(test)]
mod tests {
    use std::{
        path::{Path, PathBuf},
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use coterm_contracts::dto::{CreateProjectInput, WorktreePermissionsPreset};
    use coterm_security::{GitHelperOptions, git};
    use coterm_storage::{CreateWorktreeRecord, Repository};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use uuid::Uuid;

    use crate::{AppEventBus, WorkspaceOperations, WorktreeManager};

    struct RecordingLifecycle {
        closes: AtomicUsize,
    }

    impl crate::ProjectLifecycleHost for RecordingLifecycle {
        fn close_project(&self, _project_id: &str) -> crate::WorkspaceResult<()> {
            self.closes.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    struct GitFixture {
        _root: TempDir,
        repository_path: PathBuf,
        user_data: PathBuf,
        operations: WorkspaceOperations,
        project_id: String,
        branch: String,
    }

    impl GitFixture {
        async fn new() -> Self {
            let root = TempDir::new().unwrap();
            let repository_path = root.path().join("repo");
            tokio::fs::create_dir(&repository_path).await.unwrap();
            run_git(&repository_path, &["init"]).await;
            run_git(&repository_path, &["config", "user.name", "Coterm Test"]).await;
            run_git(
                &repository_path,
                &["config", "user.email", "coterm-test@example.invalid"],
            )
            .await;
            // Checkouts in these tests must not depend on the host's autocrlf.
            run_git(&repository_path, &["config", "core.autocrlf", "false"]).await;
            tokio::fs::write(repository_path.join("README.md"), "# native\n")
                .await
                .unwrap();
            run_git(&repository_path, &["add", "README.md"]).await;
            run_git(&repository_path, &["commit", "-m", "initial"]).await;
            let branch = run_git(&repository_path, &["branch", "--show-current"])
                .await
                .trim()
                .to_owned();
            let user_data = root.path().join("user-data");
            let operations = WorkspaceOperations::new(
                Repository::open(root.path().join("ledger.sqlite")).unwrap(),
                "1.5.80-test",
                &user_data,
                AppEventBus::default(),
            );
            let project = operations
                .repository_handle()
                .lock()
                .unwrap()
                .create_project(CreateProjectInput {
                    name: "Native Git".to_owned(),
                    workspace_path: repository_path.to_string_lossy().into_owned(),
                })
                .unwrap();
            Self {
                _root: root,
                repository_path,
                user_data,
                operations,
                project_id: project.id,
                branch,
            }
        }

        fn manager(&self) -> WorktreeManager {
            WorktreeManager::new(&self.operations)
        }

        fn list(&self) -> Vec<Value> {
            self.operations
                .list_worktrees(json!({"projectId": self.project_id}))
                .unwrap()
                .as_array()
                .unwrap()
                .clone()
        }
    }

    #[tokio::test]
    async fn worktree_lifecycle_create_and_cleanup_use_real_git_and_sqlite() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/native-worktree",
                "baseRef": "HEAD",
                "permissionsPreset": "trusted"
            }))
            .await
            .unwrap();
        assert_eq!(created["baseRef"], fixture.branch);
        assert_eq!(created["status"], "active");
        assert_eq!(created["permissionsPreset"], "trusted");
        let worktree_path = PathBuf::from(created["worktreePath"].as_str().unwrap());
        assert_eq!(
            worktree_path.parent().unwrap(),
            fixture
                .user_data
                .join("worktrees")
                .join(&fixture.project_id)
        );
        assert_eq!(
            tokio::fs::read_to_string(worktree_path.join("README.md"))
                .await
                .unwrap(),
            "# native\n"
        );
        assert_eq!(
            run_git(&worktree_path, &["branch", "--show-current"])
                .await
                .trim(),
            "codex/native-worktree"
        );
        assert_eq!(fixture.list().len(), 1);

        manager
            .cleanup(json!({"worktreeId": created["id"]}))
            .await
            .unwrap();
        assert!(tokio::fs::symlink_metadata(&worktree_path).await.is_err());
        assert!(fixture.list().is_empty());
        assert_eq!(
            fixture
                .operations
                .get_worktree(json!({"worktreeId": created["id"]}))
                .unwrap(),
            Value::Null
        );
        manager
            .cleanup(json!({"worktreeId": created["id"]}))
            .await
            .unwrap();
        let duplicate = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/native-worktree"
            }))
            .await
            .unwrap_err();
        assert!(duplicate.to_string().contains("branch already exists"));
        assert!(fixture.list().is_empty());
        run_git(
            &fixture.repository_path,
            &["show-ref", "--verify", "refs/heads/codex/native-worktree"],
        )
        .await;
    }

    #[tokio::test]
    async fn worktree_lifecycle_dirty_guards_preserve_files_and_rows() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({"projectId": fixture.project_id}))
            .await
            .unwrap();
        assert!(created["branch"].as_str().unwrap().starts_with("codex/"));
        assert_eq!(
            created["branch"].as_str().unwrap().len(),
            "codex/".len() + 8
        );
        assert_eq!(created["baseRef"], fixture.branch);
        assert_eq!(created["permissionsPreset"], "ask");
        let worktree_path = PathBuf::from(created["worktreePath"].as_str().unwrap());
        tokio::fs::write(worktree_path.join("uncommitted.txt"), "do not delete")
            .await
            .unwrap();
        let error = manager
            .cleanup(json!({"worktreeId": created["id"]}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cleanup refused"));
        assert_eq!(
            tokio::fs::read_to_string(worktree_path.join("uncommitted.txt"))
                .await
                .unwrap(),
            "do not delete"
        );
        assert_eq!(fixture.list().len(), 1);
    }

    #[tokio::test]
    async fn worktree_lifecycle_diff_summary_uses_real_git_base_and_dirty_state() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/diff-summary"
            }))
            .await
            .unwrap();
        let worktree_id = created["id"].as_str().unwrap().to_owned();
        let worktree_path = PathBuf::from(created["worktreePath"].as_str().unwrap());
        let summary = manager
            .diff_summary(json!({"worktreeId": worktree_id}))
            .await
            .unwrap();
        assert_eq!(summary["branch"], "codex/diff-summary");
        assert_eq!(summary["baseRef"], fixture.branch);
        assert_eq!(summary["dirty"], false);
        assert_eq!(summary["diffStat"], "");
        assert_eq!(summary["commits"], "");

        tokio::fs::write(worktree_path.join("feature.txt"), "feature\n")
            .await
            .unwrap();
        let dirty = manager
            .diff_summary(json!({"worktreeId": worktree_id}))
            .await
            .unwrap();
        assert_eq!(dirty["dirty"], true);
        run_git(&worktree_path, &["add", "feature.txt"]).await;
        run_git(&worktree_path, &["commit", "-m", "feature diff"]).await;
        let committed = manager
            .diff_summary(json!({"worktreeId": worktree_id}))
            .await
            .unwrap();
        assert_eq!(committed["dirty"], false);
        assert!(
            committed["diffStat"]
                .as_str()
                .unwrap()
                .contains("feature.txt")
        );
        assert!(
            committed["commits"]
                .as_str()
                .unwrap()
                .contains("feature diff")
        );

        fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .update_worktree_status(
                &worktree_id,
                coterm_contracts::dto::WorktreeStatus::Merged,
                None,
            )
            .unwrap();
        let error = manager
            .diff_summary(json!({"worktreeId": worktree_id}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("status: merged"));
    }

    #[tokio::test]
    async fn worktree_lifecycle_merge_requires_confirmation_clean_sandbox_and_project_idle() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/native-merge"
            }))
            .await
            .unwrap();
        let worktree_id = created["id"].as_str().unwrap().to_owned();
        let worktree_path = PathBuf::from(created["worktreePath"].as_str().unwrap());
        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": false}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("explicit confirmation"));

        let project_id = fixture.project_id.clone();
        fixture
            .operations
            .set_worktree_terminal_query(move |project, worktree| {
                project == project_id && worktree.is_none()
            })
            .unwrap();
        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("terminal is still running"));
        fixture
            .operations
            .set_worktree_terminal_query(|_, _| false)
            .unwrap();

        tokio::fs::write(worktree_path.join("feature.txt"), "from sandbox\n")
            .await
            .unwrap();
        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("uncommitted changes"));
        assert!(
            fixture
                .repository_path
                .join("feature.txt")
                .metadata()
                .is_err()
        );
        run_git(&worktree_path, &["add", "feature.txt"]).await;
        run_git(&worktree_path, &["commit", "-m", "sandbox feature"]).await;

        let merged = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap();
        assert_eq!(merged["status"], "merged");
        assert!(merged["closedAt"].is_string());
        assert_eq!(
            tokio::fs::read_to_string(fixture.repository_path.join("feature.txt"))
                .await
                .unwrap(),
            "from sandbox\n"
        );
        let parents = run_git(
            &fixture.repository_path,
            &["rev-list", "--parents", "-n", "1", "HEAD"],
        )
        .await;
        assert_eq!(
            parents.split_whitespace().count(),
            3,
            "merge keeps both parents"
        );
        assert!(worktree_path.join("feature.txt").exists());
        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("status: merged"));
    }

    #[tokio::test]
    async fn worktree_lifecycle_merge_rejects_dirty_main_and_wrong_base_branch() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/base-guards"
            }))
            .await
            .unwrap();
        let worktree_id = created["id"].as_str().unwrap().to_owned();
        let worktree_path = PathBuf::from(created["worktreePath"].as_str().unwrap());
        tokio::fs::write(worktree_path.join("feature.txt"), "safe\n")
            .await
            .unwrap();
        run_git(&worktree_path, &["add", "feature.txt"]).await;
        run_git(&worktree_path, &["commit", "-m", "feature"]).await;

        let local = fixture.repository_path.join("local-only.txt");
        tokio::fs::write(&local, "keep main dirty\n").await.unwrap();
        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Main working tree"));
        assert_eq!(fixture.list()[0]["status"], "active");
        assert_eq!(
            tokio::fs::read_to_string(&local).await.unwrap(),
            "keep main dirty\n"
        );
        tokio::fs::remove_file(&local).await.unwrap();

        run_git(
            &fixture.repository_path,
            &["checkout", "-b", "coterm/other-base"],
        )
        .await;
        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("must be on base branch"));
        assert!(
            fixture
                .repository_path
                .join("feature.txt")
                .metadata()
                .is_err()
        );
        run_git(
            &fixture.repository_path,
            &["checkout", fixture.branch.as_str()],
        )
        .await;

        // Active abort is non-destructive and needs no clean-working-tree gate.
        tokio::fs::write(worktree_path.join("keep-dirty.txt"), "do not reset\n")
            .await
            .unwrap();
        let aborted = manager
            .abort(json!({"worktreeId": worktree_id}))
            .await
            .unwrap();
        assert_eq!(aborted["status"], "aborted");
        assert!(aborted["closedAt"].is_string());
        assert_eq!(
            tokio::fs::read_to_string(worktree_path.join("keep-dirty.txt"))
                .await
                .unwrap(),
            "do not reset\n"
        );
        let error = manager
            .abort(json!({"worktreeId": worktree_id}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("cannot be aborted"));
    }

    #[tokio::test]
    async fn worktree_lifecycle_conflict_restores_main_then_abort_closes_record() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/conflicting-change"
            }))
            .await
            .unwrap();
        let worktree_id = created["id"].as_str().unwrap().to_owned();
        let worktree_path = PathBuf::from(created["worktreePath"].as_str().unwrap());
        tokio::fs::write(worktree_path.join("README.md"), "sandbox version\n")
            .await
            .unwrap();
        run_git(&worktree_path, &["add", "README.md"]).await;
        run_git(&worktree_path, &["commit", "-m", "sandbox edit"]).await;
        tokio::fs::write(fixture.repository_path.join("README.md"), "main version\n")
            .await
            .unwrap();
        run_git(&fixture.repository_path, &["add", "README.md"]).await;
        run_git(&fixture.repository_path, &["commit", "-m", "main edit"]).await;

        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Merge conflict"));
        assert_eq!(fixture.list()[0]["status"], "conflict");
        assert!(fixture.list()[0]["closedAt"].is_null());
        assert_eq!(
            tokio::fs::read_to_string(fixture.repository_path.join("README.md"))
                .await
                .unwrap(),
            "main version\n"
        );
        assert!(
            run_git(&fixture.repository_path, &["status", "--porcelain"])
                .await
                .trim()
                .is_empty(),
            "failed merge is aborted before conflict is reported"
        );
        let aborted = manager
            .abort(json!({"worktreeId": worktree_id}))
            .await
            .unwrap();
        assert_eq!(aborted["status"], "aborted");
        assert!(aborted["closedAt"].is_string());
        assert!(worktree_path.join("README.md").exists());
    }

    #[tokio::test]
    async fn worktree_lifecycle_other_project_terminal_blocks_merge_but_not_abort() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/other-terminal"
            }))
            .await
            .unwrap();
        let worktree_id = created["id"].as_str().unwrap().to_owned();
        // The host query's None scope means any project PTY, including a plain
        // terminal or a different sandbox. Abort intentionally uses Some(id).
        fixture
            .operations
            .set_worktree_terminal_query(|_, worktree| worktree.is_none())
            .unwrap();
        let error = manager
            .merge(json!({"worktreeId": worktree_id, "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("terminal is still running"));
        let aborted = manager
            .abort(json!({"worktreeId": worktree_id}))
            .await
            .unwrap();
        assert_eq!(aborted["status"], "aborted");
    }

    #[tokio::test]
    async fn worktree_lifecycle_rejects_option_injection_and_outside_cleanup_paths() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        for input in [
            json!({"projectId": fixture.project_id, "branch": "--upload-pack=bad"}),
            json!({"projectId": fixture.project_id, "branch": "bad branch"}),
            json!({"projectId": fixture.project_id, "branch": "codex/原生"}),
            json!({"projectId": fixture.project_id, "branch": "a".repeat(181)}),
            json!({"projectId": fixture.project_id, "baseRef": "--exec-path=bad"}),
            json!({"projectId": fixture.project_id, "baseRef": "missing-ref"}),
        ] {
            assert!(manager.create(input).await.is_err());
        }
        assert!(fixture.list().is_empty());

        let outside = fixture._root.path().join("outside-sentinel");
        tokio::fs::create_dir(&outside).await.unwrap();
        tokio::fs::write(outside.join("keep.txt"), "safe")
            .await
            .unwrap();
        let id = Uuid::new_v4().to_string();
        fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .create_worktree(CreateWorktreeRecord {
                id: id.clone(),
                project_id: fixture.project_id.clone(),
                branch: "coterm/outside".to_owned(),
                worktree_path: outside.to_string_lossy().into_owned(),
                base_ref: fixture.branch.clone(),
                permissions_preset: WorktreePermissionsPreset::Ask,
            })
            .unwrap();
        let error = manager
            .cleanup(json!({"worktreeId": id}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("outside"));
        let error = manager.abort(json!({"worktreeId": id})).await.unwrap_err();
        assert!(error.to_string().contains("outside"));
        assert_eq!(
            tokio::fs::read_to_string(outside.join("keep.txt"))
                .await
                .unwrap(),
            "safe"
        );
        assert_eq!(fixture.list().len(), 1);
    }

    #[tokio::test]
    async fn worktree_lifecycle_running_terminal_is_visible_and_blocks_cleanup() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({"projectId": fixture.project_id, "branch": "codex/running-guard"}))
            .await
            .unwrap();
        let project_id = fixture.project_id.clone();
        let worktree_id = created["id"].as_str().unwrap().to_owned();
        fixture
            .operations
            .set_worktree_terminal_query(move |project, worktree| {
                project == project_id && worktree == Some(worktree_id.as_str())
            })
            .unwrap();
        assert_eq!(fixture.list()[0]["hasRunningTerminal"], true);
        assert_eq!(
            fixture
                .operations
                .get_worktree(json!({"worktreeId": created["id"]}))
                .unwrap()["hasRunningTerminal"],
            true
        );
        let error = manager
            .cleanup(json!({"worktreeId": created["id"]}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("terminal is still running"));
        assert_eq!(fixture.list().len(), 1);
        assert!(PathBuf::from(created["worktreePath"].as_str().unwrap()).exists());
    }

    #[tokio::test]
    async fn worktree_lifecycle_missing_checkout_is_pruned_and_reconciled() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let created = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/missing-checkout"
            }))
            .await
            .unwrap();
        let worktree_path = created["worktreePath"].as_str().unwrap().to_owned();
        run_git(
            &fixture.repository_path,
            &["worktree", "remove", worktree_path.as_str()],
        )
        .await;
        assert!(Path::new(&worktree_path).metadata().is_err());
        assert_eq!(fixture.list().len(), 1);
        let error = manager
            .merge(json!({"worktreeId": created["id"], "confirm": true}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("uncommitted changes"));
        assert_eq!(fixture.list()[0]["status"], "active");
        let aborted = manager
            .abort(json!({"worktreeId": created["id"]}))
            .await
            .unwrap();
        assert_eq!(aborted["status"], "aborted");
        manager
            .cleanup(json!({"worktreeId": created["id"]}))
            .await
            .unwrap();
        assert!(fixture.list().is_empty());
    }

    #[tokio::test]
    async fn worktree_lifecycle_db_failure_rolls_back_checkout_and_branch() {
        let fixture = GitFixture::new().await;
        fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .database()
            .connection()
            .execute(
                "CREATE TRIGGER reject_test_worktree BEFORE INSERT ON worktrees
                 BEGIN SELECT RAISE(ABORT, 'injected worktree insert failure'); END",
                [],
            )
            .unwrap();
        let error = fixture
            .manager()
            .create(json!({"projectId": fixture.project_id, "branch": "codex/rollback-test"}))
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("injected worktree insert failure")
        );
        assert!(fixture.list().is_empty());
        let project_root = fixture
            .user_data
            .join("worktrees")
            .join(&fixture.project_id);
        assert!(
            tokio::fs::read_dir(&project_root)
                .await
                .unwrap()
                .next_entry()
                .await
                .unwrap()
                .is_none()
        );
        let branch = git(
            [
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/codex/rollback-test",
            ],
            &GitHelperOptions::new(&fixture.repository_path),
        )
        .await;
        assert_eq!(branch.unwrap_err().exit_code, Some(1));
    }

    #[tokio::test]
    async fn worktree_lifecycle_project_delete_preflight_preserves_dirty_resources() {
        let fixture = GitFixture::new().await;
        let created = fixture
            .manager()
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/delete-dirty-preflight"
            }))
            .await
            .unwrap();
        let sandbox = PathBuf::from(created["worktreePath"].as_str().unwrap());
        tokio::fs::write(sandbox.join("do-not-delete.txt"), "uncommitted\n")
            .await
            .unwrap();
        let lifecycle = Arc::new(RecordingLifecycle {
            closes: AtomicUsize::new(0),
        });
        fixture
            .operations
            .set_project_lifecycle_host(lifecycle.clone())
            .unwrap();

        let error = fixture
            .operations
            .delete_project(json!({"projectId": fixture.project_id}))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("uncommitted changes"));
        assert_eq!(lifecycle.closes.load(Ordering::SeqCst), 0);
        assert_eq!(
            tokio::fs::read_to_string(sandbox.join("do-not-delete.txt"))
                .await
                .unwrap(),
            "uncommitted\n"
        );
        assert_eq!(fixture.list().len(), 1);
        assert!(
            fixture
                .operations
                .repository_handle()
                .lock()
                .unwrap()
                .get_project(&fixture.project_id)
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn worktree_lifecycle_project_delete_removes_bound_agentapi_history() {
        let fixture = GitFixture::new().await;
        let created = fixture
            .manager()
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/delete-with-agentapi-history"
            }))
            .await
            .unwrap();
        let worktree_id = created["id"].as_str().unwrap();
        let worktree_path = PathBuf::from(created["worktreePath"].as_str().unwrap());
        {
            let repository = fixture.operations.repository_handle();
            let repository = repository.lock().unwrap();
            repository
                .database()
                .connection()
                .execute(
                    "INSERT INTO agentapi_workflows(
                        id, project_id, task, idempotency_key, implementer, reviewer,
                        state, worktree_id, worktree_path, created_at, updated_at
                     ) VALUES ('workflow-project-delete', ?1, 'safe task',
                               'workflow-project-delete-key', 'claude-local-main',
                               'codex-local-main', 'ready_for_human_review', ?2, ?3,
                               '2026-11-19T00:00:00.000Z', '2026-11-19T00:00:00.000Z')",
                    rusqlite::params![
                        fixture.project_id,
                        worktree_id,
                        created["worktreePath"].as_str().unwrap()
                    ],
                )
                .unwrap();
            repository
                .database()
                .connection()
                .execute(
                    "INSERT INTO agentapi_workflow_steps(
                        id, workflow_id, kind, attempt, idempotency_key, status, created_at
                     ) VALUES ('step-project-delete', 'workflow-project-delete',
                               'implementation_dispatch', 1, 'step-project-delete-key',
                               'completed', '2026-11-19T00:00:00.000Z')",
                    [],
                )
                .unwrap();
        }

        fixture
            .operations
            .delete_project(json!({"projectId": fixture.project_id}))
            .await
            .expect("bound workflow history must not strand project deletion");
        assert!(tokio::fs::symlink_metadata(&worktree_path).await.is_err());
        assert!(fixture.list().is_empty());
        let repository = fixture.operations.repository_handle();
        let repository = repository.lock().unwrap();
        assert!(
            repository
                .get_project(&fixture.project_id)
                .unwrap()
                .is_none()
        );
        for table in ["agentapi_workflow_steps", "agentapi_workflows"] {
            let count = repository
                .database()
                .connection()
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap();
            assert_eq!(count, 0, "{table} must be empty");
        }
    }

    #[tokio::test]
    async fn worktree_lifecycle_startup_reconcile_closes_only_missing_active_rows() {
        let fixture = GitFixture::new().await;
        let manager = fixture.manager();
        let missing = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/reconcile-missing"
            }))
            .await
            .unwrap();
        let present = manager
            .create(json!({
                "projectId": fixture.project_id,
                "branch": "codex/reconcile-present"
            }))
            .await
            .unwrap();
        let missing_path = missing["worktreePath"].as_str().unwrap();
        run_git(
            &fixture.repository_path,
            &["worktree", "remove", missing_path],
        )
        .await;

        manager
            .reconcile(missing["id"].as_str().unwrap())
            .await
            .unwrap();
        manager
            .reconcile(present["id"].as_str().unwrap())
            .await
            .unwrap();
        let closed = fixture
            .operations
            .get_worktree(json!({"worktreeId": missing["id"]}))
            .unwrap();
        assert_eq!(closed["status"], "closed");
        assert!(closed["closedAt"].is_string());
        assert_eq!(closed["branch"], "codex/reconcile-missing");
        let still_active = fixture
            .operations
            .get_worktree(json!({"worktreeId": present["id"]}))
            .unwrap();
        assert_eq!(still_active["status"], "active");
        assert!(still_active["closedAt"].is_null());

        manager
            .reconcile(missing["id"].as_str().unwrap())
            .await
            .unwrap();
        assert_eq!(
            fixture
                .operations
                .get_worktree(json!({"worktreeId": missing["id"]}))
                .unwrap()["updatedAt"],
            closed["updatedAt"],
            "reconciling an already closed row is a no-op"
        );
    }

    async fn run_git(cwd: &Path, args: &[&str]) -> String {
        git(args.iter().copied(), &GitHelperOptions::new(cwd))
            .await
            .unwrap_or_else(|error| panic!("git {args:?} failed: {error}"))
            .stdout
    }
}
