//! Native turn checkpoints with bounded snapshots and preview-first restore.
//!
//! Worktree checkpoints commit only on an active sandbox branch. Ordinary Git
//! projects use pinned `git stash create` objects without changing the working
//! tree, index, branch, or stash list. Non-Git projects use bounded file copies
//! below user data. Every renderer-reachable path goes through the shared path
//! policy, and every Git invocation uses the shared bounded argv helper.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

use coterm_contracts::dto::{
    Checkpoint, CheckpointCreateExplicitInput, CheckpointDiff, CheckpointDiffBase,
    CheckpointDiffInput, CheckpointDiffInputBase, CheckpointFileChange, CheckpointFileStatus,
    CheckpointHunkRestoreInput, CheckpointKind, CheckpointListInput, CheckpointPhase,
    CheckpointRestoreInput, CheckpointRestorePreview, CheckpointRestorePreviewInput,
    CheckpointRestoreStatus, CheckpointStatus, CheckpointUndoInput, Project, Worktree,
    WorktreeStatus,
};
use coterm_security::{GitHelperOptions, PathPolicyOptions, assert_allowed_path, git};
use coterm_storage::{
    AppendCheckpointRestoreInput, CreateCheckpointRecord, Repository, StorageError,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;
use uuid::Uuid;

use crate::{WorkspaceError, WorkspaceOperations, WorkspaceResult};

const DIFF_MAX_BYTES: usize = 256 * 1024;
const DIFF_FILE_MAX_BYTES: usize = 16 * 1024;
const SNAPSHOT_MAX_FILES: usize = 200;
const SNAPSHOT_MAX_BYTES: u64 = 50 * 1024 * 1024;
const SNAPSHOT_MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
const PREVIEW_TTL: Duration = Duration::from_secs(5 * 60);
const SNAPSHOT_SKIP_NAMES: [&str; 5] = [".git", "node_modules", ".env", "credentials", "secrets"];
const SNAPSHOT_SKIP_SUFFIXES: [&str; 4] = [".key", ".pem", ".pfx", ".p12"];

/// Heavily composed filesystem/Git state machines stay heap allocated. This
/// keeps Tauri dispatch and ordinary Tokio test tasks within the default stack.
type ManagerFuture<'a, T> = Pin<Box<dyn Future<Output = WorkspaceResult<T>> + Send + 'a>>;

#[derive(Clone, Debug)]
pub struct TurnCheckpointInput {
    pub turn_id: String,
    pub conversation_id: String,
    pub project_id: String,
    pub worktree_id: Option<String>,
    pub phase: CheckpointPhase,
}

#[derive(Clone)]
pub struct CheckpointManager {
    repository: Arc<Mutex<Repository>>,
    user_data_path: Arc<PathBuf>,
    checkpoints_root: Arc<PathBuf>,
    previews: Arc<Mutex<HashMap<String, PreviewEntry>>>,
}

#[derive(Clone, Debug)]
struct PreviewEntry {
    checkpoint_id: String,
    fingerprint: Option<String>,
    expires_at: Instant,
}

#[derive(Clone, Debug)]
struct BuildCheckpointInput {
    turn_id: Option<String>,
    conversation_id: Option<String>,
    project_id: String,
    worktree_id: Option<String>,
    phase: CheckpointPhase,
    workspace_path: String,
}

#[derive(Debug, Default)]
struct CopiedSnapshot {
    files: Vec<String>,
    total_bytes: u64,
    partial: bool,
}

#[derive(Clone, Debug)]
struct SnapshotFile {
    rel: String,
    size: u64,
    hash: Option<String>,
}

#[derive(Debug, Default)]
struct Captured {
    output: String,
    truncated: bool,
}

impl CheckpointManager {
    pub fn new(workspace: &WorkspaceOperations) -> Self {
        let user_data_path = workspace.user_data_path().to_path_buf();
        Self {
            repository: workspace.repository_handle(),
            checkpoints_root: Arc::new(user_data_path.join("checkpoints")),
            user_data_path: Arc::new(user_data_path),
            previews: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Best-effort physical cleanup after successful worktree removal. The
    /// caller captures referenced IDs before worktree-row cascades, preventing
    /// orphan refs without deleting restore data when sandbox cleanup fails.
    /// Removing the snapshot directory never follows an escaping symlink, and
    /// failures leave ledger deletion free to proceed just like the original.
    pub async fn cleanup_project_snapshots(
        &self,
        project_id: &str,
        referenced_checkpoint_ids: &[String],
    ) -> WorkspaceResult<()> {
        require_uuid(project_id)?;
        let project = self.repository()?.get_project(project_id)?;
        if let Some(project) = project {
            for checkpoint_id in referenced_checkpoint_ids {
                let pin = checkpoint_ref_name(checkpoint_id);
                // Ref deletion is independent and best effort. In particular,
                // Coterm refs are shared with linked worktrees, so the main Git
                // directory can remove both stash and worktree-commit pins.
                let _ = git(
                    ["update-ref", "-d", pin.as_str()],
                    &GitHelperOptions::new(&project.workspace_path),
                )
                .await;
            }
        }
        let snapshot_root = self.checkpoints_root.join(project_id);
        if let Ok(path) =
            assert_allowed(&snapshot_root, &[self.checkpoints_root.as_path()], true).await
        {
            let _ = tokio::fs::remove_dir_all(path).await;
        }
        Ok(())
    }

    /// Create a pre-turn checkpoint. Snapshot failure is represented by a
    /// failed ledger row and never turned into a provider-run failure.
    pub fn create_turn_checkpoint<'a>(
        &'a self,
        input: TurnCheckpointInput,
    ) -> ManagerFuture<'a, Option<Checkpoint>> {
        Box::pin(async move { self.create_turn_checkpoint_inner(input).await })
    }

    /// Create the post-turn checkpoint on every provider exit path.
    pub fn finalize_turn_checkpoint<'a>(
        &'a self,
        input: TurnCheckpointInput,
    ) -> ManagerFuture<'a, Option<Checkpoint>> {
        Box::pin(async move { self.create_turn_checkpoint_inner(input).await })
    }

    async fn create_turn_checkpoint_inner(
        &self,
        input: TurnCheckpointInput,
    ) -> WorkspaceResult<Option<Checkpoint>> {
        let Some(project) = self.repository()?.get_project(&input.project_id)? else {
            tracing::warn!(
                target: "coterm::checkpoint",
                turn_id = %input.turn_id,
                project_id = %input.project_id,
                "Checkpoint skipped because the project no longer exists"
            );
            return Ok(None);
        };
        let build = BuildCheckpointInput {
            turn_id: Some(input.turn_id.clone()),
            conversation_id: Some(input.conversation_id.clone()),
            project_id: input.project_id.clone(),
            worktree_id: input.worktree_id.clone(),
            phase: input.phase,
            workspace_path: project.workspace_path,
        };
        match self.build_checkpoint(build.clone()).await {
            Ok(checkpoint) => Ok(Some(checkpoint)),
            Err(_) => {
                let failed = self
                    .repository()?
                    .create_checkpoint(CreateCheckpointRecord {
                        id: Uuid::new_v4().to_string(),
                        turn_id: Some(input.turn_id.clone()),
                        conversation_id: Some(input.conversation_id.clone()),
                        project_id: input.project_id,
                        worktree_id: input.worktree_id,
                        phase: input.phase,
                        kind: CheckpointKind::FileSnapshot,
                        status: CheckpointStatus::Failed,
                        reference: None,
                        snapshot_path: None,
                        workspace_fingerprint: None,
                        file_count: 0,
                        size_bytes: 0,
                        partial: false,
                    });
                match failed {
                    Ok(checkpoint) => {
                        tracing::warn!(
                            target: "coterm::checkpoint",
                            checkpoint_id = %checkpoint.id,
                            "Checkpoint creation failed"
                        );
                        Ok(Some(checkpoint))
                    }
                    Err(_) => Ok(None),
                }
            }
        }
    }

    pub fn create_explicit<'a>(&'a self, input: Value) -> ManagerFuture<'a, Value> {
        Box::pin(async move { self.create_explicit_inner(input).await })
    }

    async fn create_explicit_inner(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointCreateExplicitInput = parse(input, "Invalid checkpoint input.")?;
        require_uuid(&input.project_id)?;
        if let Some(worktree_id) = input.worktree_id.as_deref() {
            require_uuid(worktree_id)?;
        }
        json_value(self.create_explicit_row(input).await?)
    }

    async fn create_explicit_row(
        &self,
        input: CheckpointCreateExplicitInput,
    ) -> WorkspaceResult<Checkpoint> {
        let project = self.required_project(&input.project_id)?;
        self.build_checkpoint(BuildCheckpointInput {
            turn_id: None,
            conversation_id: None,
            project_id: input.project_id,
            worktree_id: input.worktree_id,
            phase: input.phase,
            workspace_path: project.workspace_path,
        })
        .await
    }

    pub fn diff<'a>(&'a self, input: Value) -> ManagerFuture<'a, Value> {
        Box::pin(async move { self.diff_inner(input).await })
    }

    async fn diff_inner(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointDiffInput = parse(input, "Invalid checkpoint diff input.")?;
        require_uuid(&input.checkpoint_id)?;
        let checkpoint = self.required_checkpoint(&input.checkpoint_id)?;
        json_value(self.diff_row(&checkpoint, input.base).await?)
    }

    async fn diff_row(
        &self,
        checkpoint: &Checkpoint,
        base: CheckpointDiffInputBase,
    ) -> WorkspaceResult<CheckpointDiff> {
        let project = self.required_project(&checkpoint.project_id)?;
        let response_base = match base {
            CheckpointDiffInputBase::Pre => CheckpointDiffBase::Pre,
            CheckpointDiffInputBase::Working => CheckpointDiffBase::Working,
        };
        if base == CheckpointDiffInputBase::Pre
            && let Some(turn_id) = checkpoint.turn_id.as_deref()
        {
            let pair = self.repository()?.get_turn_checkpoints(turn_id)?;
            let (Some(pre), Some(post)) = (pair.pre, pair.post) else {
                return Ok(empty_diff(&checkpoint.id, response_base));
            };
            if pre.status == CheckpointStatus::Failed || post.status == CheckpointStatus::Failed {
                return Ok(empty_diff(&checkpoint.id, response_base));
            }
            if pre.kind == CheckpointKind::FileSnapshot && post.kind == CheckpointKind::FileSnapshot
            {
                return self
                    .diff_file_snapshot_pair(&checkpoint.id, &pre, &post)
                    .await;
            }
            if let (Some(pre_ref), Some(post_ref)) = (&pre.reference, &post.reference) {
                let cwd = self.checkpoint_cwd(checkpoint, &project).await?;
                return self
                    .diff_git_pair(checkpoint, &cwd, &pre, pre_ref, &post, post_ref)
                    .await;
            }
        }
        if checkpoint.kind == CheckpointKind::FileSnapshot {
            return self.diff_file_snapshot(checkpoint, &project, base).await;
        }
        let Some(reference) = checkpoint.reference.as_deref() else {
            return Ok(empty_diff(&checkpoint.id, response_base));
        };
        let cwd = self.checkpoint_cwd(checkpoint, &project).await?;
        self.diff_git(checkpoint, &cwd, reference, base).await
    }

    async fn diff_git(
        &self,
        checkpoint: &Checkpoint,
        cwd: &Path,
        reference: &str,
        base: CheckpointDiffInputBase,
    ) -> WorkspaceResult<CheckpointDiff> {
        let range = if base == CheckpointDiffInputBase::Working {
            reference.to_owned()
        } else {
            format!("{reference}..HEAD")
        };
        let response_base = input_diff_base(base);
        let stat = git(
            ["diff", "--stat", range.as_str()],
            &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
        )
        .await
        .ok();
        let names = if base == CheckpointDiffInputBase::Working {
            self.git_name_status_vs_ref(cwd, reference).await?
        } else {
            match git(
                ["diff", "--name-status", "--no-renames", range.as_str()],
                &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
            )
            .await
            {
                Ok(output) => Captured {
                    output: output.stdout,
                    truncated: output.truncated,
                },
                Err(_) => Captured::default(),
            }
        };
        let collected = self
            .collect_git_file_diffs(cwd, &range, &names.output)
            .await?;
        Ok(CheckpointDiff {
            checkpoint_id: checkpoint.id.clone(),
            base: response_base,
            stat: stat
                .as_ref()
                .map(|result| result.stdout.clone())
                .unwrap_or_default(),
            files: collected.0,
            truncated: stat_truncated(stat.as_ref()) || names.truncated || collected.1,
        })
    }

    async fn diff_git_pair(
        &self,
        checkpoint: &Checkpoint,
        cwd: &Path,
        pre: &Checkpoint,
        pre_ref: &str,
        post: &Checkpoint,
        post_ref: &str,
    ) -> WorkspaceResult<CheckpointDiff> {
        let range = format!("{pre_ref}..{post_ref}");
        let stat = git(
            ["diff", "--stat", range.as_str()],
            &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
        )
        .await
        .ok();
        let names = git(
            ["diff", "--name-status", "--no-renames", range.as_str()],
            &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
        )
        .await
        .ok();
        let tracked = self
            .collect_git_file_diffs(
                cwd,
                &range,
                names
                    .as_ref()
                    .map(|output| output.stdout.as_str())
                    .unwrap_or(""),
            )
            .await?;
        let untracked = self
            .diff_file_snapshot_pair(&checkpoint.id, pre, post)
            .await?;
        let mut merged = HashMap::new();
        for file in untracked.files {
            merged.insert(file.path.clone(), file);
        }
        for file in tracked.0 {
            merged.insert(file.path.clone(), file);
        }
        let mut files = merged.into_values().collect::<Vec<_>>();
        files.sort_by(|left, right| left.path.cmp(&right.path));
        let stat_text = [
            stat.as_ref()
                .map(|output| output.stdout.trim())
                .unwrap_or(""),
            untracked.stat.as_str(),
        ]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
        let stat_bytes = stat_text.len();
        Ok(CheckpointDiff {
            checkpoint_id: checkpoint.id.clone(),
            base: CheckpointDiffBase::Pre,
            stat: truncate_utf8_prefix(&stat_text, DIFF_MAX_BYTES),
            files,
            truncated: stat_truncated(stat.as_ref())
                || names.as_ref().is_some_and(|output| output.truncated)
                || tracked.1
                || untracked.truncated
                || stat_bytes > DIFF_MAX_BYTES,
        })
    }

    async fn git_name_status_vs_ref(
        &self,
        cwd: &Path,
        reference: &str,
    ) -> WorkspaceResult<Captured> {
        let tracked = git(
            ["diff", "--name-status", "--no-renames", reference],
            &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
        )
        .await
        .ok();
        let untracked = git(
            ["ls-files", "--others", "--exclude-standard"],
            &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
        )
        .await
        .ok();
        let mut lines = tracked
            .as_ref()
            .map(|output| output.stdout.as_str())
            .unwrap_or("")
            .lines()
            .filter(|line| !line.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        for path in untracked
            .as_ref()
            .map(|output| output.stdout.as_str())
            .unwrap_or("")
            .lines()
            .filter(|line| !line.is_empty())
        {
            lines.push(format!("A\t{path}"));
        }
        let mut output = String::new();
        let mut truncated = tracked.as_ref().is_some_and(|result| result.truncated)
            || untracked.as_ref().is_some_and(|result| result.truncated);
        for line in lines {
            let next_len = output.len() + usize::from(!output.is_empty()) + line.len();
            if next_len > DIFF_MAX_BYTES {
                truncated = true;
                break;
            }
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&line);
        }
        Ok(Captured { output, truncated })
    }

    async fn collect_git_file_diffs(
        &self,
        cwd: &Path,
        range: &str,
        name_status: &str,
    ) -> WorkspaceResult<(Vec<CheckpointFileChange>, bool)> {
        let mut files = Vec::new();
        let mut remaining = DIFF_MAX_BYTES;
        let mut truncated = false;
        for entry in name_status.lines().filter(|line| !line.is_empty()) {
            let mut parts = entry.split('\t');
            let Some(code) = parts.next() else { continue };
            let path = parts.collect::<Vec<_>>().join("\t");
            if code.is_empty() || path.is_empty() {
                continue;
            }
            let status = if code.starts_with('A') {
                CheckpointFileStatus::Added
            } else if code.starts_with('D') {
                CheckpointFileStatus::Deleted
            } else {
                CheckpointFileStatus::Modified
            };
            let body_cap = DIFF_FILE_MAX_BYTES.min(remaining);
            let mut body = String::new();
            let mut body_truncated = body_cap == 0;
            if body_cap > 0
                && let Ok(result) = git(
                    ["diff", range, "--", path.as_str()],
                    &GitHelperOptions::new(cwd).with_max_output_bytes(body_cap),
                )
                .await
            {
                body = result.stdout;
                body_truncated = result.truncated;
            }
            if body.is_empty() && status == CheckpointFileStatus::Added && body_cap > 0 {
                match git(
                    [
                        "diff",
                        "--no-index",
                        "--no-renames",
                        "/dev/null",
                        path.as_str(),
                    ],
                    &GitHelperOptions::new(cwd).with_max_output_bytes(body_cap),
                )
                .await
                {
                    Ok(result) => {
                        body = result.stdout;
                        body_truncated = result.truncated;
                    }
                    Err(error) if error.exit_code == Some(1) => {
                        body = error.stdout.clone();
                        body_truncated = error.truncated;
                    }
                    Err(_) => {}
                }
            }
            remaining = remaining.saturating_sub(body.len());
            truncated |= body_truncated;
            let binary = body.contains("Binary files")
                || (body.is_empty() && status != CheckpointFileStatus::Added && !body_truncated);
            let (additions, deletions) = count_diff_lines(&body);
            files.push(CheckpointFileChange {
                path,
                status,
                old_path: None,
                additions,
                deletions,
                binary,
                oversize: body_truncated,
                diff: if binary || body_truncated {
                    None
                } else {
                    Some(body)
                },
            });
        }
        Ok((files, truncated))
    }

    async fn diff_file_snapshot(
        &self,
        checkpoint: &Checkpoint,
        project: &Project,
        input_base: CheckpointDiffInputBase,
    ) -> WorkspaceResult<CheckpointDiff> {
        let base = input_diff_base(input_base);
        if input_base == CheckpointDiffInputBase::Pre {
            return Ok(empty_diff(&checkpoint.id, base));
        }
        let Some(snapshot_path) = checkpoint.snapshot_path.as_deref() else {
            return Ok(empty_diff(&checkpoint.id, base));
        };
        let live = assert_allowed(
            Path::new(&project.workspace_path),
            &[Path::new(&project.workspace_path)],
            false,
        )
        .await?;
        let snapshot = assert_allowed(
            Path::new(snapshot_path),
            &[self.checkpoints_root.as_path()],
            false,
        )
        .await?;
        self.diff_snapshot_roots(&checkpoint.id, base, &snapshot, &live)
            .await
    }

    async fn diff_file_snapshot_pair(
        &self,
        checkpoint_id: &str,
        pre: &Checkpoint,
        post: &Checkpoint,
    ) -> WorkspaceResult<CheckpointDiff> {
        let (Some(pre_path), Some(post_path)) = (&pre.snapshot_path, &post.snapshot_path) else {
            return Ok(empty_diff(checkpoint_id, CheckpointDiffBase::Pre));
        };
        let pre = assert_allowed(
            Path::new(pre_path),
            &[self.checkpoints_root.as_path()],
            false,
        )
        .await?;
        let post = assert_allowed(
            Path::new(post_path),
            &[self.checkpoints_root.as_path()],
            false,
        )
        .await?;
        self.diff_snapshot_roots(checkpoint_id, CheckpointDiffBase::Pre, &pre, &post)
            .await
    }

    async fn diff_snapshot_roots(
        &self,
        checkpoint_id: &str,
        base: CheckpointDiffBase,
        left_root: &Path,
        right_root: &Path,
    ) -> WorkspaceResult<CheckpointDiff> {
        let left_files = self.collect_snapshot_files(left_root, true).await?;
        let right_files = self.collect_snapshot_files(right_root, true).await?;
        let left = left_files
            .into_iter()
            .map(|file| {
                (
                    file.rel,
                    format!("{}:{}", file.size, file.hash.unwrap_or_default()),
                )
            })
            .collect::<HashMap<_, _>>();
        let right = right_files
            .into_iter()
            .map(|file| {
                (
                    file.rel,
                    format!("{}:{}", file.size, file.hash.unwrap_or_default()),
                )
            })
            .collect::<HashMap<_, _>>();
        let mut paths = left
            .keys()
            .chain(right.keys())
            .cloned()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        paths.sort();
        let mut files = Vec::new();
        let mut remaining = DIFF_MAX_BYTES;
        let mut total_add = 0_u64;
        let mut total_delete = 0_u64;
        let mut truncated = false;
        for rel in paths {
            let status = match (left.contains_key(&rel), right.contains_key(&rel)) {
                (true, false) => Some(CheckpointFileStatus::Deleted),
                (false, true) => Some(CheckpointFileStatus::Added),
                (true, true) if left.get(&rel) != right.get(&rel) => {
                    Some(CheckpointFileStatus::Modified)
                }
                _ => None,
            };
            let Some(status) = status else { continue };
            let body_cap = DIFF_FILE_MAX_BYTES.min(remaining);
            let body = if body_cap > 0 {
                self.no_index_file_diff(left_root, right_root, &rel, status, body_cap)
                    .await?
            } else {
                Captured {
                    output: String::new(),
                    truncated: true,
                }
            };
            let binary =
                body.output.contains("Binary files") || body.output.contains("GIT binary patch");
            let (counted_add, counted_delete) = count_diff_lines(&body.output);
            let additions = if counted_add == 0 {
                u64::from(matches!(
                    status,
                    CheckpointFileStatus::Added | CheckpointFileStatus::Modified
                ))
            } else {
                counted_add
            };
            let deletions = if counted_delete == 0 {
                u64::from(matches!(
                    status,
                    CheckpointFileStatus::Deleted | CheckpointFileStatus::Modified
                ))
            } else {
                counted_delete
            };
            total_add += additions;
            total_delete += deletions;
            remaining = remaining.saturating_sub(body.output.len());
            truncated |= body.truncated;
            files.push(CheckpointFileChange {
                path: rel,
                status,
                old_path: None,
                additions,
                deletions,
                binary,
                oversize: body.truncated,
                diff: if binary || body.truncated {
                    None
                } else {
                    Some(body.output)
                },
            });
        }
        Ok(CheckpointDiff {
            checkpoint_id: checkpoint_id.to_owned(),
            base,
            stat: format!("{} files +{} -{}", files.len(), total_add, total_delete),
            files,
            truncated,
        })
    }

    async fn no_index_file_diff(
        &self,
        left_root: &Path,
        right_root: &Path,
        relative_path: &str,
        status: CheckpointFileStatus,
        max_output: usize,
    ) -> WorkspaceResult<Captured> {
        // Path-policy validation supplies Coterm's dunce-canonical roots; Git
        // for Windows therefore receives their safe non-verbatim representation.
        let null = Path::new("/dev/null");
        let left = if status == CheckpointFileStatus::Added {
            null.to_path_buf()
        } else {
            joined_relative(left_root, relative_path)?
        };
        let right = if status == CheckpointFileStatus::Deleted {
            null.to_path_buf()
        } else {
            joined_relative(right_root, relative_path)?
        };
        let args = [
            "diff",
            "--no-index",
            "--no-renames",
            "--",
            path_string(&left)?,
            path_string(&right)?,
        ];
        let output = match git(
            args,
            &GitHelperOptions::new(right_root).with_max_output_bytes(max_output),
        )
        .await
        {
            Ok(result) => Captured {
                output: result.stdout,
                truncated: result.truncated,
            },
            Err(error) if error.exit_code == Some(1) => Captured {
                output: error.stdout.clone(),
                truncated: error.truncated,
            },
            Err(error) => return Err(operation_error(error.to_string())),
        };
        if output.truncated {
            return Ok(Captured {
                output: String::new(),
                truncated: true,
            });
        }
        Ok(Captured {
            output: normalize_no_index_patch(&output.output, relative_path, status),
            truncated: false,
        })
    }

    pub fn restore_preview<'a>(&'a self, input: Value) -> ManagerFuture<'a, Value> {
        Box::pin(async move { self.restore_preview_inner(input).await })
    }

    async fn restore_preview_inner(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointRestorePreviewInput =
            parse(input, "Invalid checkpoint preview input.")?;
        require_uuid(&input.checkpoint_id)?;
        let checkpoint = self.required_checkpoint(&input.checkpoint_id)?;
        json_value(self.restore_preview_row(&checkpoint).await?)
    }

    async fn restore_preview_row(
        &self,
        checkpoint: &Checkpoint,
    ) -> WorkspaceResult<CheckpointRestorePreview> {
        if checkpoint.status == CheckpointStatus::Failed {
            return Err(operation_error("Checkpoint failed; cannot restore."));
        }
        let project = self.required_project(&checkpoint.project_id)?;
        let cwd = self.checkpoint_cwd(checkpoint, &project).await?;
        let current = self.workspace_fingerprint(&cwd, checkpoint.kind).await;
        let drift_detected = checkpoint
            .workspace_fingerprint
            .as_ref()
            .is_some_and(|stored| Some(stored) != current.as_ref());
        let affected_files = self.affected_files_for_restore(checkpoint, &cwd).await?;
        let preview_token = Uuid::new_v4().to_string();
        self.previews
            .lock()
            .map_err(|_| {
                WorkspaceError::InvalidInput("The checkpoint preview cache is unavailable.")
            })?
            .insert(
                preview_token.clone(),
                PreviewEntry {
                    checkpoint_id: checkpoint.id.clone(),
                    fingerprint: current.clone(),
                    expires_at: Instant::now() + PREVIEW_TTL,
                },
            );
        Ok(CheckpointRestorePreview {
            checkpoint_id: checkpoint.id.clone(),
            preview_token,
            workspace_fingerprint: current,
            affected_files,
            drift_detected,
        })
    }

    pub fn restore<'a>(&'a self, input: Value) -> ManagerFuture<'a, Value> {
        Box::pin(async move { self.restore_inner(input).await })
    }

    async fn restore_inner(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointRestoreInput = parse(input, "Invalid checkpoint restore input.")?;
        require_uuid(&input.checkpoint_id)?;
        json_value(self.restore_row(input).await?)
    }

    async fn restore_row(&self, input: CheckpointRestoreInput) -> WorkspaceResult<Checkpoint> {
        if !input.confirm {
            self.record_restore(
                &input.checkpoint_id,
                CheckpointRestoreStatus::Refused,
                Some("Restore requires explicit confirmation.".to_owned()),
            )?;
            return Err(operation_error("Restore requires explicit confirmation."));
        }
        let checkpoint = self.required_checkpoint(&input.checkpoint_id)?;
        self.restore_checkpoint_row(&checkpoint, &input.preview_token)
            .await
    }

    async fn restore_checkpoint_row(
        &self,
        checkpoint: &Checkpoint,
        preview_token: &str,
    ) -> WorkspaceResult<Checkpoint> {
        if checkpoint.status == CheckpointStatus::Failed {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Refused,
                Some("Checkpoint failed.".to_owned()),
            )?;
            return Err(operation_error("Checkpoint failed; cannot restore."));
        }
        if checkpoint.partial {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Refused,
                Some("Partial checkpoints are preview-only.".to_owned()),
            )?;
            return Err(operation_error(
                "Partial checkpoint cannot be restored safely.",
            ));
        }
        let project = self.required_project(&checkpoint.project_id)?;
        let cwd = self.checkpoint_cwd(checkpoint, &project).await?;
        self.consume_restore_preview(checkpoint, &cwd, preview_token)
            .await?;
        let result = match checkpoint.kind {
            CheckpointKind::FileSnapshot => self.restore_file_snapshot(checkpoint, &cwd).await,
            CheckpointKind::GitStash => self.restore_git_stash(checkpoint, &cwd).await,
            CheckpointKind::WorktreeCommit => self.restore_worktree_commit(checkpoint, &cwd).await,
        };
        if let Err(error) = result {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Failed,
                Some(error.to_string()),
            )?;
            return Err(error);
        }
        self.repository()?
            .mark_checkpoint_status(&checkpoint.id, CheckpointStatus::Restored)?;
        self.record_restore(&checkpoint.id, CheckpointRestoreStatus::Applied, None)?;
        self.required_checkpoint(&checkpoint.id)
    }

    pub fn restore_hunk<'a>(&'a self, input: Value) -> ManagerFuture<'a, Value> {
        Box::pin(async move { self.restore_hunk_inner(input).await })
    }

    async fn restore_hunk_inner(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointHunkRestoreInput = parse(input, "Invalid checkpoint hunk input.")?;
        require_uuid(&input.checkpoint_id)?;
        if input.file_path.is_empty() || input.file_path.encode_utf16().count() > 1024 {
            return Err(WorkspaceError::InvalidInput(
                "Invalid checkpoint file path.",
            ));
        }
        if !input.confirm {
            self.record_restore(
                &input.checkpoint_id,
                CheckpointRestoreStatus::Refused,
                Some("Hunk restore requires explicit confirmation.".to_owned()),
            )?;
            return Err(operation_error(
                "Hunk restore requires explicit confirmation.",
            ));
        }
        let checkpoint = self.required_checkpoint(&input.checkpoint_id)?;
        if checkpoint.status == CheckpointStatus::Failed || checkpoint.partial {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Refused,
                Some("Checkpoint cannot be selectively restored.".to_owned()),
            )?;
            return Err(operation_error(
                "This checkpoint cannot be selectively restored safely.",
            ));
        }
        let project = self.required_project(&checkpoint.project_id)?;
        let cwd = self.checkpoint_cwd(&checkpoint, &project).await?;
        self.consume_restore_preview(&checkpoint, &cwd, &input.preview_token)
            .await?;
        let _ = assert_allowed(
            &joined_relative(&cwd, &input.file_path)?,
            &[cwd.as_path()],
            true,
        )
        .await?;
        let diff = self
            .diff_row(&checkpoint, CheckpointDiffInputBase::Working)
            .await?;
        let file = diff
            .files
            .iter()
            .find(|candidate| candidate.path == input.file_path);
        let Some(file) = file.filter(|file| !file.binary && !file.oversize && file.diff.is_some())
        else {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Refused,
                Some("Requested hunk is unavailable.".to_owned()),
            )?;
            return Err(operation_error(
                "Requested hunk is unavailable; refresh the checkpoint diff.",
            ));
        };
        let patch = select_unified_diff_hunk(
            file.diff.as_deref().unwrap_or(""),
            input.hunk_index as usize,
        )?;
        let args = [
            "-c",
            "core.autocrlf=false",
            "apply",
            "--check",
            "--reverse",
            "--recount",
            "--whitespace=nowarn",
            "-",
        ];
        let options = GitHelperOptions::new(&cwd)
            .with_input(patch)
            .with_max_output_bytes(64 * 1024);
        if let Err(error) = git(args, &options).await {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Failed,
                Some("Generated hunk patch did not apply cleanly.".to_owned()),
            )?;
            return Err(operation_error(error.to_string()));
        }
        let args = [
            "-c",
            "core.autocrlf=false",
            "apply",
            "--reverse",
            "--recount",
            "--whitespace=nowarn",
            "-",
        ];
        if let Err(error) = git(args, &options).await {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Failed,
                Some("Generated hunk patch did not apply cleanly.".to_owned()),
            )?;
            return Err(operation_error(error.to_string()));
        }
        self.record_restore(
            &checkpoint.id,
            CheckpointRestoreStatus::Applied,
            Some(format!("hunk:{}:{}", input.hunk_index, input.file_path)),
        )?;
        json_value(self.required_checkpoint(&checkpoint.id)?)
    }

    async fn consume_restore_preview(
        &self,
        checkpoint: &Checkpoint,
        cwd: &Path,
        token: &str,
    ) -> WorkspaceResult<()> {
        let preview = self
            .previews
            .lock()
            .map_err(|_| {
                WorkspaceError::InvalidInput("The checkpoint preview cache is unavailable.")
            })?
            .get(token)
            .cloned();
        let Some(preview) = preview.filter(|preview| preview.checkpoint_id == checkpoint.id) else {
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Refused,
                Some("Invalid or unknown preview token.".to_owned()),
            )?;
            return Err(operation_error(
                "Invalid preview token; call restorePreview first.",
            ));
        };
        if Instant::now() > preview.expires_at {
            self.remove_preview(token);
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Refused,
                Some("Preview token expired.".to_owned()),
            )?;
            return Err(operation_error(
                "Preview token expired; request a new preview.",
            ));
        }
        let current = self.workspace_fingerprint(cwd, checkpoint.kind).await;
        if preview.fingerprint != current {
            self.remove_preview(token);
            self.record_restore(
                &checkpoint.id,
                CheckpointRestoreStatus::Refused,
                Some("Workspace drifted between preview and restore; restore refused.".to_owned()),
            )?;
            return Err(operation_error(
                "Workspace has drifted since the preview; restore refused.",
            ));
        }
        self.remove_preview(token);
        Ok(())
    }

    fn remove_preview(&self, token: &str) {
        if let Ok(mut previews) = self.previews.lock() {
            previews.remove(token);
        }
    }

    pub fn undo<'a>(&'a self, input: Value) -> ManagerFuture<'a, Value> {
        Box::pin(async move { self.undo_inner(input).await })
    }

    async fn undo_inner(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointUndoInput = parse(input, "Invalid checkpoint undo input.")?;
        require_uuid(&input.conversation_id)?;
        let checkpoints = self.repository()?.list_checkpoints(&CheckpointListInput {
            conversation_id: Some(input.conversation_id),
            project_id: None,
            worktree_id: None,
        })?;
        let target = checkpoints
            .into_iter()
            .find(|checkpoint| {
                checkpoint.phase == CheckpointPhase::Pre
                    && checkpoint.status == CheckpointStatus::Active
                    && checkpoint.turn_id.is_some()
            })
            .ok_or_else(|| operation_error("No restorable checkpoint to undo."))?;
        json_value(
            self.restore_row(CheckpointRestoreInput {
                checkpoint_id: target.id,
                confirm: input.confirm,
                preview_token: input.preview_token,
            })
            .await?,
        )
    }

    pub fn redo<'a>(&'a self, input: Value) -> ManagerFuture<'a, Value> {
        Box::pin(async move { self.redo_inner(input).await })
    }

    async fn redo_inner(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointUndoInput = parse(input, "Invalid checkpoint redo input.")?;
        require_uuid(&input.conversation_id)?;
        let checkpoints = self.repository()?.list_checkpoints(&CheckpointListInput {
            conversation_id: Some(input.conversation_id),
            project_id: None,
            worktree_id: None,
        })?;
        let restored = checkpoints
            .into_iter()
            .find(|checkpoint| {
                checkpoint.phase == CheckpointPhase::Pre
                    && checkpoint.status == CheckpointStatus::Restored
                    && checkpoint.turn_id.is_some()
            })
            .ok_or_else(|| operation_error("No checkpoint to redo."))?;
        let turn_id = restored.turn_id.as_deref().unwrap_or("");
        let post = self
            .repository()?
            .get_turn_checkpoints(turn_id)?
            .post
            .filter(|post| post.status == CheckpointStatus::Active)
            .ok_or_else(|| operation_error("No post checkpoint to redo."))?;
        json_value(
            self.restore_row(CheckpointRestoreInput {
                checkpoint_id: post.id,
                confirm: input.confirm,
                preview_token: input.preview_token,
            })
            .await?,
        )
    }

    async fn build_checkpoint(&self, input: BuildCheckpointInput) -> WorkspaceResult<Checkpoint> {
        let id = Uuid::new_v4().to_string();
        let cwd = if let Some(worktree_id) = input.worktree_id.as_deref() {
            self.resolve_worktree(worktree_id, &input.project_id)?
                .worktree_path
        } else {
            input.workspace_path.clone()
        };
        let main_root = PathBuf::from(&input.workspace_path);
        let cwd = assert_allowed(
            Path::new(&cwd),
            &[main_root.as_path(), self.user_data_path.as_path()],
            false,
        )
        .await?;
        let is_git = self.is_git_repo(&cwd).await;
        let kind = if !is_git {
            CheckpointKind::FileSnapshot
        } else if input.worktree_id.is_some() {
            CheckpointKind::WorktreeCommit
        } else {
            CheckpointKind::GitStash
        };
        match kind {
            CheckpointKind::WorktreeCommit => self.build_worktree_commit(id, input, cwd).await,
            CheckpointKind::GitStash => self.build_git_stash(id, input, cwd).await,
            CheckpointKind::FileSnapshot => self.build_file_snapshot(id, input, cwd).await,
        }
    }

    async fn build_worktree_commit(
        &self,
        id: String,
        input: BuildCheckpointInput,
        cwd: PathBuf,
    ) -> WorkspaceResult<Checkpoint> {
        let worktree = self.resolve_worktree(
            input.worktree_id.as_deref().unwrap_or(""),
            &input.project_id,
        )?;
        let top_level = self
            .git_stdout(&cwd, ["rev-parse", "--show-toplevel"])
            .await?;
        let worktree_path = PathBuf::from(&worktree.worktree_path);
        let verified_top = assert_allowed(
            Path::new(top_level.trim()),
            &[worktree_path.as_path()],
            false,
        )
        .await?;
        let verified_worktree =
            assert_allowed(&worktree_path, &[worktree_path.as_path()], false).await?;
        if verified_top.to_string_lossy().to_lowercase()
            != verified_worktree.to_string_lossy().to_lowercase()
        {
            return Err(operation_error(
                "Checkpoint cwd does not match the active worktree.",
            ));
        }
        let branch = self
            .git_stdout(&cwd, ["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await?;
        if branch.trim() != worktree.branch {
            return Err(operation_error(
                "Checkpoint worktree is not on its recorded branch.",
            ));
        }
        let fingerprint = self
            .workspace_fingerprint(&cwd, CheckpointKind::WorktreeCommit)
            .await;
        git(
            ["add", "-A"],
            &GitHelperOptions::new(&cwd).with_timeout_ms(30_000),
        )
        .await
        .map_err(|error| operation_error(error.to_string()))?;
        let message = format!("coterm-checkpoint {} {}", phase_name(input.phase), &id[..8]);
        git(
            [
                "-c",
                "user.name=Coterm Checkpoint",
                "-c",
                "user.email=checkpoint@coterm.local",
                "commit",
                "-m",
                message.as_str(),
                "--allow-empty",
            ],
            &GitHelperOptions::new(&cwd).with_timeout_ms(30_000),
        )
        .await
        .map_err(|error| operation_error(error.to_string()))?;
        let reference = self.git_stdout(&cwd, ["rev-parse", "HEAD"]).await?;
        let reference = reference.trim().to_owned();
        let pin = checkpoint_ref_name(&id);
        git(
            ["update-ref", pin.as_str(), reference.as_str()],
            &GitHelperOptions::new(&cwd),
        )
        .await
        .map_err(|error| operation_error(error.to_string()))?;
        let created = self
            .repository()?
            .create_checkpoint(CreateCheckpointRecord {
                id: id.clone(),
                turn_id: input.turn_id,
                conversation_id: input.conversation_id,
                project_id: input.project_id,
                worktree_id: input.worktree_id,
                phase: input.phase,
                kind: CheckpointKind::WorktreeCommit,
                status: CheckpointStatus::Active,
                reference: Some(reference),
                snapshot_path: None,
                workspace_fingerprint: fingerprint,
                file_count: 0,
                size_bytes: 0,
                partial: false,
            });
        match created {
            Ok(checkpoint) => Ok(checkpoint),
            Err(error) => {
                let _ = git(
                    ["update-ref", "-d", pin.as_str()],
                    &GitHelperOptions::new(&cwd),
                )
                .await;
                Err(error.into())
            }
        }
    }

    async fn build_git_stash(
        &self,
        id: String,
        input: BuildCheckpointInput,
        cwd: PathBuf,
    ) -> WorkspaceResult<Checkpoint> {
        let fingerprint = self
            .workspace_fingerprint(&cwd, CheckpointKind::GitStash)
            .await;
        let checkpoint_dir = self.checkpoints_root.join(&input.project_id).join(&id);
        let snapshot_path = checkpoint_dir.join("untracked");
        create_dir_all(&snapshot_path).await?;
        let snapshot_path =
            assert_allowed(&snapshot_path, &[self.checkpoints_root.as_path()], false).await?;
        let untracked = self.list_git_untracked(&cwd).await?;
        let copied = self
            .copy_listed_files(&cwd, &snapshot_path, &untracked)
            .await?;
        let created = git(
            ["stash", "create"],
            &GitHelperOptions::new(&cwd).with_timeout_ms(30_000),
        )
        .await
        .map(|output| output.stdout.trim().to_owned())
        .unwrap_or_default();
        let reference = if created.is_empty() {
            self.git_stdout(&cwd, ["rev-parse", "HEAD"])
                .await?
                .trim()
                .to_owned()
        } else {
            created
        };
        let pin = checkpoint_ref_name(&id);
        git(
            ["update-ref", pin.as_str(), reference.as_str()],
            &GitHelperOptions::new(&cwd),
        )
        .await
        .map_err(|error| operation_error(error.to_string()))?;
        let created = self
            .repository()?
            .create_checkpoint(CreateCheckpointRecord {
                id: id.clone(),
                turn_id: input.turn_id.clone(),
                conversation_id: input.conversation_id.clone(),
                project_id: input.project_id.clone(),
                worktree_id: input.worktree_id.clone(),
                phase: input.phase,
                kind: CheckpointKind::GitStash,
                status: CheckpointStatus::Active,
                reference: Some(reference),
                snapshot_path: Some(path_string(&snapshot_path)?.to_owned()),
                workspace_fingerprint: fingerprint,
                file_count: copied.files.len() as u64,
                size_bytes: copied.total_bytes,
                partial: copied.partial,
            });
        match created {
            Ok(checkpoint) => Ok(checkpoint),
            Err(error) => {
                let _ = git(
                    ["update-ref", "-d", pin.as_str()],
                    &GitHelperOptions::new(&cwd),
                )
                .await;
                let _ = tokio::fs::remove_dir_all(&checkpoint_dir).await;
                Err(error.into())
            }
        }
    }

    async fn build_file_snapshot(
        &self,
        id: String,
        input: BuildCheckpointInput,
        cwd: PathBuf,
    ) -> WorkspaceResult<Checkpoint> {
        let snapshot_path = self.checkpoints_root.join(&input.project_id).join(&id);
        create_dir_all(&snapshot_path).await?;
        let snapshot_path =
            assert_allowed(&snapshot_path, &[self.checkpoints_root.as_path()], true).await?;
        let copied = self.copy_snapshot(&cwd, &snapshot_path).await?;
        let fingerprint = self
            .workspace_fingerprint(&cwd, CheckpointKind::FileSnapshot)
            .await;
        Ok(self
            .repository()?
            .create_checkpoint(CreateCheckpointRecord {
                id,
                turn_id: input.turn_id,
                conversation_id: input.conversation_id,
                project_id: input.project_id,
                worktree_id: input.worktree_id,
                phase: input.phase,
                kind: CheckpointKind::FileSnapshot,
                status: CheckpointStatus::Active,
                reference: None,
                snapshot_path: Some(path_string(&snapshot_path)?.to_owned()),
                workspace_fingerprint: fingerprint,
                file_count: copied.files.len() as u64,
                size_bytes: copied.total_bytes,
                partial: copied.partial,
            })?)
    }

    async fn copy_snapshot(
        &self,
        source: &Path,
        destination: &Path,
    ) -> WorkspaceResult<CopiedSnapshot> {
        let mut copied = CopiedSnapshot::default();
        let mut stack = vec![source.to_path_buf()];
        while let Some(current) = stack.pop() {
            if copied.files.len() >= SNAPSHOT_MAX_FILES {
                copied.partial = true;
                break;
            }
            let Ok(mut entries) = read_directory(&current).await else {
                continue;
            };
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                if copied.files.len() >= SNAPSHOT_MAX_FILES
                    || copied.total_bytes >= SNAPSHOT_MAX_BYTES
                {
                    copied.partial = true;
                    break;
                }
                let name = entry.file_name().to_string_lossy().into_owned();
                if should_skip_snapshot_entry(&name) {
                    continue;
                }
                let from = entry.path();
                let Ok(info) = tokio::fs::symlink_metadata(&from).await else {
                    continue;
                };
                if info.file_type().is_symlink() {
                    continue;
                }
                if info.is_dir() {
                    stack.push(from);
                    continue;
                }
                if !info.is_file() {
                    continue;
                }
                if info.len() > SNAPSHOT_MAX_FILE_BYTES
                    || copied.total_bytes.saturating_add(info.len()) > SNAPSHOT_MAX_BYTES
                {
                    copied.partial = true;
                    continue;
                }
                let rel = relative_path(source, &from)?;
                let target = joined_relative(destination, &rel)?;
                let result = async {
                    if let Some(parent) = target.parent() {
                        create_dir_all(parent).await?;
                    }
                    tokio::fs::copy(&from, &target)
                        .await
                        .map_err(|error| operation_error(error.to_string()))?;
                    Ok::<(), WorkspaceError>(())
                }
                .await;
                if result.is_err() {
                    copied.partial = true;
                } else {
                    copied.files.push(rel);
                    copied.total_bytes += info.len();
                }
            }
        }
        Ok(copied)
    }

    async fn list_git_untracked(&self, cwd: &Path) -> WorkspaceResult<Vec<String>> {
        let output = git(
            ["ls-files", "--others", "--exclude-standard", "-z"],
            &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
        )
        .await
        .map_err(|error| operation_error(error.to_string()))?;
        if output.truncated {
            return Err(operation_error(
                "Untracked file inventory exceeds the checkpoint limit.",
            ));
        }
        let mut paths = output
            .stdout
            .split('\0')
            .filter(|path| !path.is_empty())
            .filter(|path| !path.split(['/', '\\']).any(should_skip_snapshot_entry))
            .map(str::to_owned)
            .collect::<Vec<_>>();
        paths.sort();
        Ok(paths)
    }

    async fn copy_listed_files(
        &self,
        source: &Path,
        destination: &Path,
        relative_paths: &[String],
    ) -> WorkspaceResult<CopiedSnapshot> {
        let mut copied = CopiedSnapshot::default();
        for rel in relative_paths {
            if copied.files.len() >= SNAPSHOT_MAX_FILES {
                copied.partial = true;
                break;
            }
            let from = joined_relative(source, rel)?;
            let from = assert_allowed(&from, &[source], false).await?;
            let Ok(info) = tokio::fs::symlink_metadata(&from).await else {
                copied.partial = true;
                continue;
            };
            if info.file_type().is_symlink() || !info.is_file() {
                copied.partial = true;
                continue;
            }
            if info.len() > SNAPSHOT_MAX_FILE_BYTES
                || copied.total_bytes.saturating_add(info.len()) > SNAPSHOT_MAX_BYTES
            {
                copied.partial = true;
                continue;
            }
            let target = joined_relative(destination, rel)?;
            let target = assert_allowed(&target, &[destination], true).await?;
            if let Some(parent) = target.parent() {
                create_dir_all(parent).await?;
            }
            tokio::fs::copy(&from, &target)
                .await
                .map_err(|error| operation_error(error.to_string()))?;
            copied.files.push(rel.clone());
            copied.total_bytes += info.len();
        }
        Ok(copied)
    }

    async fn restore_file_snapshot(
        &self,
        checkpoint: &Checkpoint,
        cwd: &Path,
    ) -> WorkspaceResult<()> {
        let Some(snapshot_path) = checkpoint.snapshot_path.as_deref() else {
            return Err(operation_error("Snapshot path missing."));
        };
        let live = assert_allowed(cwd, &[cwd], false).await?;
        let snapshot = assert_allowed(
            Path::new(snapshot_path),
            &[self.checkpoints_root.as_path()],
            false,
        )
        .await?;
        let rollback = self
            .checkpoints_root
            .join(&checkpoint.project_id)
            .join(format!(".rollback-{}", Uuid::new_v4()));
        create_dir_all(&rollback).await?;
        let captured = self.copy_snapshot(&live, &rollback).await?;
        if captured.partial {
            let _ = tokio::fs::remove_dir_all(&rollback).await;
            return Err(operation_error(
                "Current workspace exceeds rollback limits; restore refused.",
            ));
        }
        let result = self.sync_file_snapshot(&snapshot, &live).await;
        if result.is_err() {
            let _ = self.sync_file_snapshot(&rollback, &live).await;
        }
        let _ = tokio::fs::remove_dir_all(&rollback).await;
        result
    }

    async fn restore_git_stash(&self, checkpoint: &Checkpoint, cwd: &Path) -> WorkspaceResult<()> {
        let Some(reference) = checkpoint.reference.as_deref() else {
            return Err(operation_error("Checkpoint ref missing."));
        };
        let allowed = assert_allowed(cwd, &[cwd], false).await?;
        let rollback_root = self
            .checkpoints_root
            .join(&checkpoint.project_id)
            .join(format!(".rollback-{}", Uuid::new_v4()));
        let rollback_untracked = rollback_root.join("untracked");
        create_dir_all(&rollback_untracked).await?;
        let rollback_created = git(
            ["stash", "create"],
            &GitHelperOptions::new(&allowed).with_timeout_ms(30_000),
        )
        .await
        .map(|result| result.stdout.trim().to_owned())
        .unwrap_or_default();
        let rollback_ref = if rollback_created.is_empty() {
            self.git_stdout(&allowed, ["rev-parse", "HEAD"])
                .await?
                .trim()
                .to_owned()
        } else {
            rollback_created
        };
        let current_untracked = self.list_git_untracked(&allowed).await?;
        let rollback_files = self
            .copy_listed_files(&allowed, &rollback_untracked, &current_untracked)
            .await?;
        if rollback_files.partial {
            let _ = tokio::fs::remove_dir_all(&rollback_root).await;
            return Err(operation_error(
                "Current untracked files exceed rollback limits; restore refused.",
            ));
        }
        let source = format!("--source={reference}");
        let result = async {
            self.remove_workspace_files(&allowed, &current_untracked)
                .await?;
            git(
                ["restore", source.as_str(), "--worktree", "--", "."],
                &GitHelperOptions::new(&allowed).with_timeout_ms(60_000),
            )
            .await
            .map_err(|error| operation_error(error.to_string()))?;
            if let Some(snapshot) = checkpoint.snapshot_path.as_deref() {
                self.copy_snapshot_into_workspace(Path::new(snapshot), &allowed)
                    .await?;
            }
            Ok::<(), WorkspaceError>(())
        }
        .await;
        if result.is_err() {
            let after_failure = self.list_git_untracked(&allowed).await.unwrap_or_default();
            let _ = self.remove_workspace_files(&allowed, &after_failure).await;
            let rollback_source = format!("--source={rollback_ref}");
            let _ = git(
                ["restore", rollback_source.as_str(), "--worktree", "--", "."],
                &GitHelperOptions::new(&allowed).with_timeout_ms(60_000),
            )
            .await;
            let _ = self
                .copy_snapshot_into_workspace(&rollback_untracked, &allowed)
                .await;
        }
        let _ = tokio::fs::remove_dir_all(&rollback_root).await;
        result
    }

    async fn restore_worktree_commit(
        &self,
        checkpoint: &Checkpoint,
        cwd: &Path,
    ) -> WorkspaceResult<()> {
        let Some(reference) = checkpoint.reference.as_deref() else {
            return Err(operation_error("Checkpoint ref missing."));
        };
        let allowed = assert_allowed(cwd, &[cwd], false).await?;
        let worktree = self.resolve_worktree(
            checkpoint.worktree_id.as_deref().unwrap_or(""),
            &checkpoint.project_id,
        )?;
        let branch = self
            .git_stdout(&allowed, ["symbolic-ref", "--quiet", "--short", "HEAD"])
            .await?;
        if branch.trim() != worktree.branch {
            return Err(operation_error("Worktree branch changed; restore refused."));
        }
        let dirty = self
            .git_stdout(&allowed, ["status", "--porcelain"])
            .await
            .unwrap_or_else(|_| "x".to_owned());
        if !dirty.trim().is_empty() {
            return Err(operation_error(
                "Worktree has uncommitted changes; restore refused.",
            ));
        }
        git(
            ["reset", "--hard", reference],
            &GitHelperOptions::new(&allowed).with_timeout_ms(60_000),
        )
        .await
        .map_err(|error| operation_error(error.to_string()))?;
        Ok(())
    }

    async fn sync_file_snapshot(
        &self,
        snapshot_root: &Path,
        workspace_root: &Path,
    ) -> WorkspaceResult<()> {
        let snapshot_files = self.collect_snapshot_files(snapshot_root, false).await?;
        let workspace_files = self.collect_snapshot_files(workspace_root, false).await?;
        let wanted = snapshot_files
            .iter()
            .map(|file| file.rel.as_str())
            .collect::<HashSet<_>>();
        let remove = workspace_files
            .into_iter()
            .filter(|file| !wanted.contains(file.rel.as_str()))
            .map(|file| file.rel)
            .collect::<Vec<_>>();
        self.remove_workspace_files(workspace_root, &remove).await?;
        self.copy_snapshot_into_workspace(snapshot_root, workspace_root)
            .await
    }

    async fn copy_snapshot_into_workspace(
        &self,
        snapshot_root: &Path,
        workspace_root: &Path,
    ) -> WorkspaceResult<()> {
        let snapshot =
            assert_allowed(snapshot_root, &[self.checkpoints_root.as_path()], false).await?;
        let workspace = assert_allowed(workspace_root, &[workspace_root], false).await?;
        for file in self.collect_snapshot_files(&snapshot, false).await? {
            let source = joined_relative(&snapshot, &file.rel)?;
            let source = assert_allowed(&source, &[snapshot.as_path()], false).await?;
            let target = joined_relative(&workspace, &file.rel)?;
            let target = assert_allowed(&target, &[workspace.as_path()], true).await?;
            if let Some(parent) = target.parent() {
                create_dir_all(parent).await?;
            }
            tokio::fs::copy(&source, &target)
                .await
                .map_err(|error| operation_error(error.to_string()))?;
        }
        Ok(())
    }

    async fn remove_workspace_files(
        &self,
        workspace_root: &Path,
        paths: &[String],
    ) -> WorkspaceResult<()> {
        let workspace = assert_allowed(workspace_root, &[workspace_root], false).await?;
        for rel in paths {
            if rel.is_empty() || rel.split(['/', '\\']).any(should_skip_snapshot_entry) {
                continue;
            }
            let target = joined_relative(&workspace, rel)?;
            let target = assert_allowed(&target, &[workspace.as_path()], true).await?;
            let Ok(info) = tokio::fs::symlink_metadata(&target).await else {
                continue;
            };
            if info.file_type().is_symlink() || !info.is_file() {
                continue;
            }
            tokio::fs::remove_file(&target)
                .await
                .map_err(|error| operation_error(error.to_string()))?;
        }
        Ok(())
    }

    async fn workspace_fingerprint(&self, cwd: &Path, kind: CheckpointKind) -> Option<String> {
        let result = async {
            if kind == CheckpointKind::FileSnapshot {
                let files = self.collect_snapshot_files(cwd, true).await?;
                let joined = files
                    .into_iter()
                    .map(|file| {
                        format!(
                            "{}\0{}\0{}",
                            file.rel,
                            file.size,
                            file.hash.unwrap_or_default()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\0");
                return Ok::<Option<String>, WorkspaceError>(Some(hash_str(&joined)));
            }
            let head = self.git_stdout(cwd, ["rev-parse", "HEAD"]).await?;
            let index_tree = self.git_stdout(cwd, ["write-tree"]).await?;
            let porcelain = git(
                ["status", "--porcelain=v1", "-z", "--untracked-files=all"],
                &GitHelperOptions::new(cwd).with_max_output_bytes(DIFF_MAX_BYTES),
            )
            .await
            .map_err(|error| operation_error(error.to_string()))?;
            if porcelain.truncated {
                return Err(operation_error(
                    "Workspace fingerprint inventory was truncated.",
                ));
            }
            let changed_paths = parse_porcelain_paths(&porcelain.stdout);
            let mut hashes = Vec::new();
            for rel in changed_paths {
                let absolute = joined_relative(cwd, &rel)?;
                let absolute = assert_allowed(&absolute, &[cwd], true).await?;
                let Ok(info) = tokio::fs::symlink_metadata(&absolute).await else {
                    hashes.push(format!("{rel}\0missing"));
                    continue;
                };
                if info.file_type().is_symlink() || !info.is_file() {
                    hashes.push(format!("{rel}\0missing"));
                    continue;
                }
                hashes.push(format!("{rel}\0{}", hash_file(&absolute).await?));
            }
            let joined = [head.trim(), index_tree.trim(), porcelain.stdout.as_str()]
                .into_iter()
                .chain(hashes.iter().map(String::as_str))
                .collect::<Vec<_>>()
                .join("\0");
            Ok(Some(hash_str(&joined)))
        }
        .await;
        result.unwrap_or(None)
    }

    async fn collect_snapshot_files(
        &self,
        root: &Path,
        with_hash: bool,
    ) -> WorkspaceResult<Vec<SnapshotFile>> {
        let mut output = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(current) = stack.pop() {
            let Ok(mut entries) = read_directory(&current).await else {
                continue;
            };
            entries.sort_by_key(|entry| entry.file_name());
            for entry in entries {
                let name = entry.file_name().to_string_lossy().into_owned();
                if should_skip_snapshot_entry(&name) {
                    continue;
                }
                let from = entry.path();
                let Ok(info) = tokio::fs::symlink_metadata(&from).await else {
                    continue;
                };
                if info.file_type().is_symlink() {
                    continue;
                }
                if info.is_dir() {
                    stack.push(from);
                    continue;
                }
                if !info.is_file() {
                    continue;
                }
                let hash = if with_hash {
                    Some(hash_file(&from).await?)
                } else {
                    None
                };
                output.push(SnapshotFile {
                    rel: relative_path(root, &from)?,
                    size: info.len(),
                    hash,
                });
            }
        }
        output.sort_by(|left, right| left.rel.cmp(&right.rel));
        Ok(output)
    }

    async fn affected_files_for_restore(
        &self,
        checkpoint: &Checkpoint,
        cwd: &Path,
    ) -> WorkspaceResult<Vec<String>> {
        if checkpoint.kind == CheckpointKind::FileSnapshot
            && let Some(snapshot) = checkpoint.snapshot_path.as_deref()
        {
            let snapshot = assert_allowed(
                Path::new(snapshot),
                &[self.checkpoints_root.as_path()],
                false,
            )
            .await?;
            let snapshot_files = self.collect_snapshot_files(&snapshot, false).await?;
            let live_files = self.collect_snapshot_files(cwd, false).await?;
            let mut paths = snapshot_files
                .into_iter()
                .chain(live_files)
                .map(|file| file.rel)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect::<Vec<_>>();
            paths.sort();
            return Ok(paths);
        }
        let Some(reference) = checkpoint.reference.as_deref() else {
            return Ok(Vec::new());
        };
        let changed = self.git_name_status_vs_ref(cwd, reference).await?;
        let mut paths = changed
            .output
            .lines()
            .map(|line| line.split('\t').skip(1).collect::<Vec<_>>().join("\t"))
            .filter(|path| !path.is_empty())
            .collect::<Vec<_>>();
        if let Some(snapshot) = checkpoint.snapshot_path.as_deref() {
            let snapshot = assert_allowed(
                Path::new(snapshot),
                &[self.checkpoints_root.as_path()],
                false,
            )
            .await?;
            paths.extend(
                self.collect_snapshot_files(&snapshot, false)
                    .await?
                    .into_iter()
                    .map(|file| file.rel),
            );
        }
        let mut paths = paths
            .into_iter()
            .collect::<HashSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        paths.sort();
        Ok(paths)
    }

    async fn is_git_repo(&self, cwd: &Path) -> bool {
        git(["rev-parse", "--git-dir"], &GitHelperOptions::new(cwd))
            .await
            .is_ok()
    }

    async fn checkpoint_cwd(
        &self,
        checkpoint: &Checkpoint,
        project: &Project,
    ) -> WorkspaceResult<PathBuf> {
        let path = if let Some(worktree_id) = checkpoint.worktree_id.as_deref() {
            self.resolve_worktree(worktree_id, &checkpoint.project_id)?
                .worktree_path
        } else {
            project.workspace_path.clone()
        };
        let main = PathBuf::from(&project.workspace_path);
        assert_allowed(
            Path::new(&path),
            &[main.as_path(), self.user_data_path.as_path()],
            false,
        )
        .await
    }

    fn resolve_worktree(&self, worktree_id: &str, project_id: &str) -> WorkspaceResult<Worktree> {
        let worktree = self
            .repository()?
            .get_worktree(worktree_id)?
            .ok_or(StorageError::NotFound("Worktree not found."))?;
        if worktree.project_id != project_id {
            return Err(operation_error("Worktree does not belong to this project."));
        }
        if worktree.status != WorktreeStatus::Active {
            return Err(operation_error(format!(
                "Worktree is not active (status: {}).",
                worktree_status_name(worktree.status)
            )));
        }
        Ok(worktree)
    }

    fn required_project(&self, project_id: &str) -> WorkspaceResult<Project> {
        self.repository()?
            .get_project(project_id)?
            .ok_or_else(|| StorageError::NotFound("Project not found.").into())
    }

    fn required_checkpoint(&self, checkpoint_id: &str) -> WorkspaceResult<Checkpoint> {
        self.repository()?
            .get_checkpoint(checkpoint_id)?
            .ok_or_else(|| StorageError::NotFound("Checkpoint not found.").into())
    }

    fn record_restore(
        &self,
        checkpoint_id: &str,
        status: CheckpointRestoreStatus,
        reason: Option<String>,
    ) -> WorkspaceResult<()> {
        let mut repository = self.repository()?;
        let Some(checkpoint) = repository.get_checkpoint(checkpoint_id)? else {
            return Ok(());
        };
        repository.append_checkpoint_restore(AppendCheckpointRestoreInput {
            id: Uuid::new_v4().to_string(),
            checkpoint_id: checkpoint.id,
            turn_id: checkpoint.turn_id,
            conversation_id: checkpoint.conversation_id,
            project_id: checkpoint.project_id,
            worktree_id: checkpoint.worktree_id,
            status,
            reason,
        })?;
        Ok(())
    }

    async fn git_stdout<const N: usize>(
        &self,
        cwd: &Path,
        args: [&str; N],
    ) -> WorkspaceResult<String> {
        Ok(git(args, &GitHelperOptions::new(cwd))
            .await
            .map_err(|error| operation_error(error.to_string()))?
            .stdout)
    }

    fn repository(&self) -> WorkspaceResult<MutexGuard<'_, Repository>> {
        self.repository
            .lock()
            .map_err(|_| WorkspaceError::InvalidInput("The workspace repository is unavailable."))
    }
}

fn empty_diff(checkpoint_id: &str, base: CheckpointDiffBase) -> CheckpointDiff {
    CheckpointDiff {
        checkpoint_id: checkpoint_id.to_owned(),
        base,
        stat: String::new(),
        files: Vec::new(),
        truncated: false,
    }
}

fn input_diff_base(base: CheckpointDiffInputBase) -> CheckpointDiffBase {
    match base {
        CheckpointDiffInputBase::Pre => CheckpointDiffBase::Pre,
        CheckpointDiffInputBase::Working => CheckpointDiffBase::Working,
    }
}

fn stat_truncated(result: Option<&coterm_security::GitResult>) -> bool {
    result.is_some_and(|result| result.truncated)
}

async fn assert_allowed(
    candidate: &Path,
    roots: &[&Path],
    allow_missing: bool,
) -> WorkspaceResult<PathBuf> {
    let requested = path_string(candidate)?;
    let mut options = PathPolicyOptions::new(roots.iter().copied());
    if allow_missing {
        options = options.allow_missing();
    }
    Ok(assert_allowed_path(requested, &options).await?)
}

async fn create_dir_all(path: &Path) -> WorkspaceResult<()> {
    tokio::fs::create_dir_all(path)
        .await
        .map_err(|error| operation_error(error.to_string()))
}

async fn read_directory(path: &Path) -> std::io::Result<Vec<tokio::fs::DirEntry>> {
    let mut directory = tokio::fs::read_dir(path).await?;
    let mut entries = Vec::new();
    while let Some(entry) = directory.next_entry().await? {
        entries.push(entry);
    }
    Ok(entries)
}

fn relative_path(root: &Path, path: &Path) -> WorkspaceResult<String> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| operation_error("Snapshot path escaped its root."))?;
    validate_relative_path(relative)?;
    path_string(relative).map(str::to_owned)
}

fn joined_relative(root: &Path, relative: &str) -> WorkspaceResult<PathBuf> {
    let relative = Path::new(relative);
    validate_relative_path(relative)?;
    Ok(root.join(relative))
}

fn validate_relative_path(path: &Path) -> WorkspaceResult<()> {
    if path.as_os_str().is_empty()
        || path.components().any(|component| {
            matches!(
                component,
                Component::Prefix(_) | Component::RootDir | Component::ParentDir
            )
        })
    {
        return Err(operation_error("Relative workspace path is invalid."));
    }
    Ok(())
}

fn path_string(path: &Path) -> WorkspaceResult<&str> {
    path.to_str()
        .ok_or(WorkspaceError::InvalidInput("Checkpoint path is invalid."))
}

fn should_skip_snapshot_entry(name: &str) -> bool {
    let lower = name.to_lowercase();
    SNAPSHOT_SKIP_NAMES.contains(&lower.as_str())
        || SNAPSHOT_SKIP_SUFFIXES
            .iter()
            .any(|suffix| lower.ends_with(suffix))
}

fn count_diff_lines(diff: &str) -> (u64, u64) {
    let mut additions = 0;
    let mut deletions = 0;
    for line in diff.lines() {
        if line.starts_with("+++") || line.starts_with("---") {
            continue;
        }
        if line.starts_with('+') {
            additions += 1;
        } else if line.starts_with('-') {
            deletions += 1;
        }
    }
    (additions, deletions)
}

fn normalize_no_index_patch(
    patch: &str,
    relative_path: &str,
    status: CheckpointFileStatus,
) -> String {
    let path = relative_path.replace('\\', "/");
    let old_path = quote_patch_path(&format!("a/{path}"));
    let new_path = quote_patch_path(&format!("b/{path}"));
    patch
        .split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .map(|line| {
            if line.starts_with("diff --git ") {
                format!("diff --git {old_path} {new_path}")
            } else if line.starts_with("--- ") {
                if status == CheckpointFileStatus::Added {
                    "--- /dev/null".to_owned()
                } else {
                    format!("--- {old_path}")
                }
            } else if line.starts_with("+++ ") {
                if status == CheckpointFileStatus::Deleted {
                    "+++ /dev/null".to_owned()
                } else {
                    format!("+++ {new_path}")
                }
            } else if line.starts_with("Binary files ") {
                format!("Binary files {old_path} and {new_path} differ")
            } else {
                line.to_owned()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn quote_patch_path(path: &str) -> String {
    serde_json::to_string(path).unwrap_or_else(|_| "\"\"".to_owned())
}

fn select_unified_diff_hunk(patch: &str, hunk_index: usize) -> WorkspaceResult<String> {
    let lines = patch.lines().collect::<Vec<_>>();
    let starts = lines
        .iter()
        .enumerate()
        .filter_map(|(index, line)| line.starts_with("@@ ").then_some(index))
        .collect::<Vec<_>>();
    let Some(&start) = starts.get(hunk_index) else {
        return Err(operation_error(
            "Diff hunk not found; refresh the checkpoint diff.",
        ));
    };
    let end = starts.get(hunk_index + 1).copied().unwrap_or(lines.len());
    let header_end = starts.first().copied().unwrap_or(0);
    let mut selected = lines[..header_end].to_vec();
    selected.extend_from_slice(&lines[start..end]);
    let mut patch = selected.join("\n");
    while patch.ends_with('\n') {
        patch.pop();
    }
    patch.push('\n');
    Ok(patch)
}

fn hash_str(value: &str) -> String {
    let mut hash = 0x811c9dc5_u32;
    for unit in value.encode_utf16() {
        hash ^= u32::from(unit);
        hash = hash.wrapping_mul(0x01000193);
    }
    format!("{hash:x}")
}

async fn hash_file(path: &Path) -> WorkspaceResult<String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| operation_error(error.to_string()))?;
    let mut hash = Sha256::new();
    let mut buffer = [0_u8; 64 * 1024];
    loop {
        let read = file
            .read(&mut buffer)
            .await
            .map_err(|error| operation_error(error.to_string()))?;
        if read == 0 {
            break;
        }
        hash.update(&buffer[..read]);
    }
    Ok(format!("{:x}", hash.finalize()))
}

fn checkpoint_ref_name(checkpoint_id: &str) -> String {
    format!("refs/coterm/checkpoints/{checkpoint_id}")
}

fn parse_porcelain_paths(output: &str) -> Vec<String> {
    let records = output.split('\0').collect::<Vec<_>>();
    let mut paths = HashSet::new();
    let mut index = 0;
    while index < records.len() {
        let record = records[index];
        if record.len() < 4 {
            index += 1;
            continue;
        }
        let status = &record[..2];
        let path = &record[3..];
        if !path.is_empty() {
            paths.insert(path.to_owned());
        }
        if (status.contains('R') || status.contains('C')) && index + 1 < records.len() {
            index += 1;
            if !records[index].is_empty() {
                paths.insert(records[index].to_owned());
            }
        }
        index += 1;
    }
    let mut paths = paths.into_iter().collect::<Vec<_>>();
    paths.sort();
    paths
}

fn truncate_utf8_prefix(value: &str, maximum_bytes: usize) -> String {
    if value.len() <= maximum_bytes {
        return value.to_owned();
    }
    String::from_utf8_lossy(&value.as_bytes()[..maximum_bytes]).into_owned()
}

fn phase_name(phase: CheckpointPhase) -> &'static str {
    match phase {
        CheckpointPhase::Pre => "pre",
        CheckpointPhase::Post => "post",
    }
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

fn operation_error(message: impl Into<String>) -> WorkspaceError {
    WorkspaceError::FileOperation(message.into())
}
