use std::path::{Path, PathBuf};

use coterm_contracts::dto::{
    Checkpoint, CheckpointDiff, CheckpointKind, CheckpointPhase, CheckpointRestorePreview,
    CheckpointStatus, CreateConversationInput, CreateProjectInput, Project, Worktree,
};
use coterm_security::{GitHelperOptions, git};
use coterm_storage::Repository;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use tempfile::TempDir;

use crate::{
    AppEventBus, CheckpointManager, TurnCheckpointInput, WorkspaceOperations, WorktreeManager,
};

struct Fixture {
    _root: TempDir,
    workspace: PathBuf,
    operations: WorkspaceOperations,
    project: Project,
}

impl Fixture {
    async fn new(git_repository: bool) -> Self {
        let root = TempDir::new().unwrap();
        let workspace = root.path().join("工作區 repo");
        let user_data = root.path().join("user-data");
        tokio::fs::create_dir_all(&workspace).await.unwrap();
        tokio::fs::create_dir_all(&user_data).await.unwrap();
        if git_repository {
            init_repository(&workspace).await;
        } else {
            tokio::fs::write(workspace.join("README.md"), "# initial\n")
                .await
                .unwrap();
        }
        let operations = WorkspaceOperations::new(
            Repository::open(user_data.join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            &user_data,
            AppEventBus::default(),
        );
        let project = operations
            .repository_handle()
            .lock()
            .unwrap()
            .create_project(CreateProjectInput {
                name: "Checkpoint parity".to_owned(),
                workspace_path: workspace.to_string_lossy().into_owned(),
            })
            .unwrap();
        Self {
            _root: root,
            workspace,
            operations,
            project,
        }
    }

    fn manager(&self) -> CheckpointManager {
        CheckpointManager::new(&self.operations)
    }

    async fn turn(&self) -> (String, String) {
        let repository = self.operations.repository_handle();
        let mut repository = repository.lock().unwrap();
        let conversation = repository
            .create_conversation(CreateConversationInput {
                project_id: self.project.id.clone(),
                name: "Turn checkpoints".to_owned(),
                provider: "claude-official".to_owned(),
            })
            .unwrap();
        let turn_id = repository.start_turn(&conversation.id, None, None).unwrap();
        (conversation.id, turn_id)
    }

    fn set_checkpoint_time(&self, checkpoint_id: &str, timestamp: &str) {
        self.operations
            .repository_handle()
            .lock()
            .unwrap()
            .database()
            .connection()
            .execute(
                "UPDATE checkpoints SET created_at = ?2 WHERE id = ?1",
                [checkpoint_id, timestamp],
            )
            .unwrap();
    }
}

async fn init_repository(path: &Path) {
    run_git(path, &["init", "-b", "main"]).await;
    run_git(path, &["config", "user.email", "test@coterm.dev"]).await;
    run_git(path, &["config", "user.name", "Coterm Test"]).await;
    // Keep fixture bytes independent of a Windows host's global autocrlf setting.
    run_git(path, &["config", "core.autocrlf", "false"]).await;
    tokio::fs::write(path.join("README.md"), "# initial\n")
        .await
        .unwrap();
    run_git(path, &["add", "README.md"]).await;
    run_git(path, &["commit", "-m", "initial"]).await;
}

async fn run_git<const N: usize>(cwd: &Path, args: &[&str; N]) -> String {
    git(*args, &GitHelperOptions::new(cwd))
        .await
        .unwrap_or_else(|error| panic!("git {args:?} failed: {error}"))
        .stdout
}

async fn create_explicit(
    manager: &CheckpointManager,
    project: &Project,
    worktree_id: Option<&str>,
    phase: CheckpointPhase,
) -> Checkpoint {
    decode(
        manager
            .create_explicit(json!({
                "projectId": project.id,
                "worktreeId": worktree_id,
                "phase": phase,
            }))
            .await
            .unwrap(),
    )
}

async fn preview(manager: &CheckpointManager, checkpoint: &Checkpoint) -> CheckpointRestorePreview {
    decode(
        manager
            .restore_preview(json!({"checkpointId": checkpoint.id}))
            .await
            .unwrap(),
    )
}

async fn restore(
    manager: &CheckpointManager,
    checkpoint_id: &str,
    preview_token: &str,
    confirm: bool,
) -> Result<Checkpoint, crate::WorkspaceError> {
    manager
        .restore(json!({
            "checkpointId": checkpoint_id,
            "confirm": confirm,
            "previewToken": preview_token,
        }))
        .await
        .map(decode)
}

async fn checkpoint_diff(
    manager: &CheckpointManager,
    checkpoint_id: &str,
    base: &str,
) -> CheckpointDiff {
    decode(
        manager
            .diff(json!({"checkpointId": checkpoint_id, "base": base}))
            .await
            .unwrap(),
    )
}

fn decode<T: DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).unwrap()
}

#[tokio::test]
async fn checkpoint_lifecycle_stash_preserves_live_state_and_restores_after_preview() {
    let fixture = Fixture::new(true).await;
    let manager = fixture.manager();
    let index_path = {
        let value = run_git(&fixture.workspace, &["rev-parse", "--git-path", "index"]).await;
        let value = value.trim();
        if Path::new(value).is_absolute() {
            PathBuf::from(value)
        } else {
            fixture.workspace.join(value)
        }
    };
    tokio::fs::write(fixture.workspace.join("README.md"), "# before turn\n")
        .await
        .unwrap();
    tokio::fs::write(fixture.workspace.join("new.txt"), "uncommitted\n")
        .await
        .unwrap();
    let index_before = tokio::fs::read(&index_path).await.unwrap();
    let status_before = run_git(&fixture.workspace, &["status", "--porcelain"]).await;
    let stash_before = run_git(&fixture.workspace, &["stash", "list"]).await;
    let branch_before = run_git(&fixture.workspace, &["branch", "--show-current"]).await;

    let checkpoint = create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    assert_eq!(checkpoint.kind, CheckpointKind::GitStash);
    assert_eq!(checkpoint.status, CheckpointStatus::Active);
    assert!(checkpoint.reference.is_some());
    assert_eq!(tokio::fs::read(&index_path).await.unwrap(), index_before);
    assert_eq!(
        run_git(&fixture.workspace, &["status", "--porcelain"]).await,
        status_before
    );
    assert_eq!(
        run_git(&fixture.workspace, &["stash", "list"]).await,
        stash_before
    );
    assert_eq!(
        run_git(&fixture.workspace, &["branch", "--show-current"]).await,
        branch_before
    );
    let pin = format!("refs/coterm/checkpoints/{}", checkpoint.id);
    assert!(
        run_git(&fixture.workspace, &["show-ref", &pin])
            .await
            .contains(checkpoint.reference.as_deref().unwrap())
    );

    tokio::fs::write(fixture.workspace.join("README.md"), "# after turn\n")
        .await
        .unwrap();
    tokio::fs::write(fixture.workspace.join("new.txt"), "after turn\n")
        .await
        .unwrap();
    tokio::fs::write(fixture.workspace.join("added-after.txt"), "transient\n")
        .await
        .unwrap();
    let preview = preview(&manager, &checkpoint).await;
    assert!(preview.drift_detected);
    assert!(
        preview
            .affected_files
            .iter()
            .any(|path| path == "README.md")
    );
    let refused = restore(&manager, &checkpoint.id, &preview.preview_token, false).await;
    assert!(refused.unwrap_err().to_string().contains("confirmation"));
    let restored = restore(&manager, &checkpoint.id, &preview.preview_token, true)
        .await
        .unwrap();
    assert_eq!(restored.status, CheckpointStatus::Restored);
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("README.md"))
            .await
            .unwrap(),
        "# before turn\n"
    );
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("new.txt"))
            .await
            .unwrap(),
        "uncommitted\n"
    );
    assert!(!fixture.workspace.join("added-after.txt").exists());
    let audits = fixture
        .operations
        .repository_handle()
        .lock()
        .unwrap()
        .list_checkpoint_restores(&checkpoint.id)
        .unwrap();
    assert!(
        audits
            .iter()
            .any(|audit| audit.status == coterm_contracts::dto::CheckpointRestoreStatus::Refused)
    );
    assert!(
        audits
            .iter()
            .any(|audit| audit.status == coterm_contracts::dto::CheckpointRestoreStatus::Applied)
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_refuses_same_size_drift_and_reused_preview_tokens() {
    let fixture = Fixture::new(true).await;
    let manager = fixture.manager();
    let checkpoint = create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    let preview = preview(&manager, &checkpoint).await;
    assert!(!preview.drift_detected);
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("README.md"))
            .await
            .unwrap()
            .len(),
        "# changed\n".len()
    );
    tokio::fs::write(fixture.workspace.join("README.md"), "# changed\n")
        .await
        .unwrap();
    let drift = restore(&manager, &checkpoint.id, &preview.preview_token, true).await;
    assert!(drift.unwrap_err().to_string().contains("drifted"));
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("README.md"))
            .await
            .unwrap(),
        "# changed\n"
    );
    let reused = restore(&manager, &checkpoint.id, &preview.preview_token, true).await;
    assert!(
        reused
            .unwrap_err()
            .to_string()
            .contains("Invalid preview token")
    );
    let audits = fixture
        .operations
        .repository_handle()
        .lock()
        .unwrap()
        .list_checkpoint_restores(&checkpoint.id)
        .unwrap();
    assert_eq!(audits.len(), 2);
    assert!(
        audits.iter().all(|audit| {
            audit.status == coterm_contracts::dto::CheckpointRestoreStatus::Refused
        })
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_diff_cap_and_binary_files_expose_metadata_not_large_bodies() {
    let fixture = Fixture::new(true).await;
    let manager = fixture.manager();
    let checkpoint = create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    for index in 0..17 {
        let body = (0..2_000)
            .map(|line| format!("line-{index}-{line}"))
            .collect::<Vec<_>>()
            .join("\n");
        tokio::fs::write(fixture.workspace.join(format!("large-{index}.txt")), body)
            .await
            .unwrap();
    }
    tokio::fs::write(fixture.workspace.join("binary.dat"), [0_u8, 1, 2, 0, 255])
        .await
        .unwrap();
    let diff = checkpoint_diff(&manager, &checkpoint.id, "working").await;
    assert!(diff.truncated);
    assert_eq!(diff.files.len(), 18);
    assert!(diff.files.iter().all(|file| file.oversize || file.binary));
    assert!(diff.files.iter().all(|file| file.diff.is_none()));
    assert!(serde_json::to_string(&diff).unwrap().len() <= 256 * 1024);
}

#[tokio::test]
async fn checkpoint_lifecycle_hunk_restore_is_selective_and_path_contained() {
    let fixture = Fixture::new(true).await;
    let manager = fixture.manager();
    let initial = (1..=30)
        .map(|line| format!("line {line}\n"))
        .collect::<String>();
    let changed = initial
        .replacen("line 2\n", "line two changed\n", 1)
        .replacen("line 29\n", "line twenty-nine changed\n", 1);
    tokio::fs::write(fixture.workspace.join("README.md"), &initial)
        .await
        .unwrap();
    let checkpoint = create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    tokio::fs::write(fixture.workspace.join("README.md"), &changed)
        .await
        .unwrap();
    let diff = checkpoint_diff(&manager, &checkpoint.id, "working").await;
    let file = &diff.files[0];
    let patch = file.diff.as_deref().unwrap();
    assert_eq!(
        patch.lines().filter(|line| line.starts_with("@@ ")).count(),
        2
    );
    let hunk_preview = preview(&manager, &checkpoint).await;
    let after_hunk = manager
        .restore_hunk(json!({
            "checkpointId": checkpoint.id,
            "filePath": "README.md",
            "hunkIndex": 1,
            "confirm": true,
            "previewToken": hunk_preview.preview_token,
        }))
        .await
        .unwrap();
    assert_eq!(after_hunk["status"], "active");
    let content = tokio::fs::read_to_string(fixture.workspace.join("README.md"))
        .await
        .unwrap();
    assert!(content.contains("line two changed"));
    assert!(content.contains("line 29\n"));
    assert!(!content.contains("line twenty-nine changed"));

    let escape_preview = preview(&manager, &checkpoint).await;
    assert!(
        manager
            .restore_hunk(json!({
                "checkpointId": checkpoint.id,
                "filePath": "../escape.txt",
                "hunkIndex": 0,
                "confirm": true,
                "previewToken": escape_preview.preview_token,
            }))
            .await
            .is_err()
    );
    assert!(
        !fixture
            .workspace
            .parent()
            .unwrap()
            .join("escape.txt")
            .exists()
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_file_snapshot_pairs_support_undo_redo_and_secret_exclusion() {
    let fixture = Fixture::new(false).await;
    let manager = fixture.manager();
    tokio::fs::write(fixture.workspace.join(".env"), "do-not-copy=yes\n")
        .await
        .unwrap();
    tokio::fs::write(fixture.workspace.join("private.pem"), "do-not-copy\n")
        .await
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/passwd", fixture.workspace.join("linked-secret")).unwrap();
    let (conversation_id, turn_id) = fixture.turn().await;
    let input = |phase| TurnCheckpointInput {
        turn_id: turn_id.clone(),
        conversation_id: conversation_id.clone(),
        project_id: fixture.project.id.clone(),
        worktree_id: None,
        phase,
    };
    let pre = manager
        .create_turn_checkpoint(input(CheckpointPhase::Pre))
        .await
        .unwrap()
        .unwrap();
    fixture.set_checkpoint_time(&pre.id, "2026-11-19T00:00:00.000Z");
    tokio::fs::write(fixture.workspace.join("README.md"), "# after\n")
        .await
        .unwrap();
    tokio::fs::write(fixture.workspace.join("added.txt"), "added\n")
        .await
        .unwrap();
    let post = manager
        .finalize_turn_checkpoint(input(CheckpointPhase::Post))
        .await
        .unwrap()
        .unwrap();
    fixture.set_checkpoint_time(&post.id, "2026-11-19T00:00:01.000Z");
    assert_eq!(pre.kind, CheckpointKind::FileSnapshot);
    let snapshot = PathBuf::from(pre.snapshot_path.as_deref().unwrap());
    assert!(!snapshot.join(".env").exists());
    assert!(!snapshot.join("private.pem").exists());
    assert!(!snapshot.join("linked-secret").exists());
    let pair = checkpoint_diff(&manager, &post.id, "pre").await;
    assert!(pair.files.iter().any(|file| file.path == "README.md"));
    assert!(pair.files.iter().any(|file| file.path == "added.txt"));

    let pre_preview = preview(&manager, &pre).await;
    let undone = manager
        .undo(json!({
            "conversationId": conversation_id,
            "confirm": true,
            "previewToken": pre_preview.preview_token,
        }))
        .await
        .unwrap();
    assert_eq!(undone["id"], pre.id);
    assert_eq!(undone["status"], "restored");
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("README.md"))
            .await
            .unwrap(),
        "# initial\n"
    );
    assert!(!fixture.workspace.join("added.txt").exists());
    assert!(fixture.workspace.join(".env").exists());

    let post_preview = preview(&manager, &post).await;
    manager
        .redo(json!({
            "conversationId": conversation_id,
            "confirm": true,
            "previewToken": post_preview.preview_token,
        }))
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("README.md"))
            .await
            .unwrap(),
        "# after\n"
    );
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("added.txt"))
            .await
            .unwrap(),
        "added\n"
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_non_git_hunk_restore_uses_normalized_server_patch() {
    let fixture = Fixture::new(false).await;
    let manager = fixture.manager();
    tokio::fs::write(fixture.workspace.join("README.md"), "one\ntwo\nthree\n")
        .await
        .unwrap();
    let checkpoint = create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    tokio::fs::write(fixture.workspace.join("README.md"), "one\nTWO\nthree\n")
        .await
        .unwrap();
    let preview = preview(&manager, &checkpoint).await;
    manager
        .restore_hunk(json!({
            "checkpointId": checkpoint.id,
            "filePath": "README.md",
            "hunkIndex": 0,
            "confirm": true,
            "previewToken": preview.preview_token,
        }))
        .await
        .unwrap();
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("README.md"))
            .await
            .unwrap(),
        "one\ntwo\nthree\n"
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_partial_file_snapshots_are_preview_only() {
    let fixture = Fixture::new(false).await;
    let manager = fixture.manager();
    for index in 0..201 {
        tokio::fs::write(fixture.workspace.join(format!("file-{index:03}.txt")), "x")
            .await
            .unwrap();
    }
    let oversized = tokio::fs::File::create(fixture.workspace.join("oversize.bin"))
        .await
        .unwrap();
    oversized.set_len(5 * 1024 * 1024 + 1).await.unwrap();
    drop(oversized);
    let checkpoint = create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    assert!(checkpoint.partial);
    assert!(checkpoint.file_count <= 200);
    let preview = preview(&manager, &checkpoint).await;
    let error = restore(&manager, &checkpoint.id, &preview.preview_token, true)
        .await
        .unwrap_err();
    assert!(error.to_string().contains("Partial checkpoint"));
    let audits = fixture
        .operations
        .repository_handle()
        .lock()
        .unwrap()
        .list_checkpoint_restores(&checkpoint.id)
        .unwrap();
    assert_eq!(audits.len(), 1);
    assert!(
        audits[0]
            .reason
            .as_deref()
            .unwrap()
            .contains("preview-only")
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_oversize_file_marks_snapshot_partial_without_copying_it() {
    let fixture = Fixture::new(false).await;
    let manager = fixture.manager();
    let oversized = tokio::fs::File::create(fixture.workspace.join("oversize.bin"))
        .await
        .unwrap();
    oversized.set_len(5 * 1024 * 1024 + 1).await.unwrap();
    drop(oversized);
    let checkpoint = create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    assert!(checkpoint.partial);
    assert_eq!(checkpoint.file_count, 1);
    let snapshot = PathBuf::from(checkpoint.snapshot_path.as_deref().unwrap());
    assert!(!snapshot.join("oversize.bin").exists());
    let preview = preview(&manager, &checkpoint).await;
    assert!(
        restore(&manager, &checkpoint.id, &preview.preview_token, true)
            .await
            .unwrap_err()
            .to_string()
            .contains("Partial checkpoint")
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_worktree_commit_isolates_main_and_restores_clean_branch() {
    let fixture = Fixture::new(true).await;
    let worktrees = WorktreeManager::new(&fixture.operations);
    let worktree: Worktree = decode(
        worktrees
            .create(json!({
                "projectId": fixture.project.id,
                "branch": "codex/checkpoint-parity",
                "baseRef": "main",
            }))
            .await
            .unwrap(),
    );
    let sandbox = PathBuf::from(&worktree.worktree_path);
    let main_head = run_git(&fixture.workspace, &["rev-parse", "HEAD"]).await;
    tokio::fs::write(sandbox.join("README.md"), "# sandbox before\n")
        .await
        .unwrap();
    tokio::fs::write(sandbox.join("sandbox.txt"), "sandbox\n")
        .await
        .unwrap();
    let manager = fixture.manager();
    let checkpoint = create_explicit(
        &manager,
        &fixture.project,
        Some(&worktree.id),
        CheckpointPhase::Pre,
    )
    .await;
    assert_eq!(checkpoint.kind, CheckpointKind::WorktreeCommit);
    assert_eq!(
        run_git(&sandbox, &["rev-parse", "HEAD"]).await.trim(),
        checkpoint.reference.as_deref().unwrap()
    );
    assert_eq!(
        run_git(&fixture.workspace, &["rev-parse", "HEAD"]).await,
        main_head
    );
    assert!(
        run_git(&fixture.workspace, &["status", "--porcelain"])
            .await
            .trim()
            .is_empty()
    );
    assert!(
        run_git(&sandbox, &["status", "--porcelain"])
            .await
            .trim()
            .is_empty()
    );

    tokio::fs::write(sandbox.join("README.md"), "# sandbox after\n")
        .await
        .unwrap();
    run_git(&sandbox, &["add", "README.md"]).await;
    run_git(
        &sandbox,
        &[
            "-c",
            "user.name=Coterm Test",
            "-c",
            "user.email=test@coterm.dev",
            "commit",
            "-m",
            "after checkpoint",
        ],
    )
    .await;
    let commit_preview = preview(&manager, &checkpoint).await;
    assert!(commit_preview.drift_detected);
    restore(
        &manager,
        &checkpoint.id,
        &commit_preview.preview_token,
        true,
    )
    .await
    .unwrap();
    assert_eq!(
        tokio::fs::read_to_string(sandbox.join("README.md"))
            .await
            .unwrap(),
        "# sandbox before\n"
    );
    assert_eq!(
        run_git(&sandbox, &["rev-parse", "HEAD"]).await.trim(),
        checkpoint.reference.as_deref().unwrap()
    );
    assert_eq!(
        run_git(&fixture.workspace, &["rev-parse", "HEAD"]).await,
        main_head
    );

    tokio::fs::write(sandbox.join("README.md"), "# uncommitted drift\n")
        .await
        .unwrap();
    let dirty_preview = preview(&manager, &checkpoint).await;
    let dirty_error = restore(&manager, &checkpoint.id, &dirty_preview.preview_token, true)
        .await
        .unwrap_err();
    assert!(dirty_error.to_string().contains("uncommitted changes"));
    assert_eq!(
        tokio::fs::read_to_string(sandbox.join("README.md"))
            .await
            .unwrap(),
        "# uncommitted drift\n"
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_project_delete_cleans_refs_snapshots_and_sandbox() {
    let fixture = Fixture::new(true).await;
    let worktrees = WorktreeManager::new(&fixture.operations);
    let worktree: Worktree = decode(
        worktrees
            .create(json!({
                "projectId": fixture.project.id,
                "branch": "codex/checkpoint-project-delete",
                "baseRef": "main",
            }))
            .await
            .unwrap(),
    );
    let sandbox = PathBuf::from(&worktree.worktree_path);
    tokio::fs::write(sandbox.join("sandbox.txt"), "checkpoint me\n")
        .await
        .unwrap();
    let manager = fixture.manager();
    let worktree_checkpoint = create_explicit(
        &manager,
        &fixture.project,
        Some(&worktree.id),
        CheckpointPhase::Pre,
    )
    .await;
    tokio::fs::write(
        fixture.workspace.join("keep.txt"),
        "main workspace survives\n",
    )
    .await
    .unwrap();
    let main_checkpoint =
        create_explicit(&manager, &fixture.project, None, CheckpointPhase::Pre).await;
    assert_eq!(main_checkpoint.kind, CheckpointKind::GitStash);
    let snapshots = fixture
        .operations
        .user_data_path()
        .join("checkpoints")
        .join(&fixture.project.id);
    assert!(snapshots.exists());

    fixture
        .operations
        .delete_project(json!({"projectId": fixture.project.id}))
        .await
        .unwrap();

    assert!(
        !sandbox.exists(),
        "the linked worktree is physically removed"
    );
    assert!(!snapshots.exists(), "the project snapshot root is removed");
    assert_eq!(
        tokio::fs::read_to_string(fixture.workspace.join("keep.txt"))
            .await
            .unwrap(),
        "main workspace survives\n"
    );
    assert!(
        run_git(
            &fixture.workspace,
            &[
                "show-ref",
                "--verify",
                "--quiet",
                "refs/heads/codex/checkpoint-project-delete"
            ],
        )
        .await
        .is_empty(),
        "normal project deletion retains the user's branch"
    );
    for checkpoint in [&worktree_checkpoint, &main_checkpoint] {
        let pin = format!("refs/coterm/checkpoints/{}", checkpoint.id);
        let result = git(
            ["show-ref", "--verify", "--quiet", pin.as_str()],
            &GitHelperOptions::new(&fixture.workspace),
        )
        .await;
        assert_eq!(
            result.unwrap_err().exit_code,
            Some(1),
            "captured checkpoint refs are swept after successful sandbox cleanup"
        );
    }
    let repository = fixture.operations.repository_handle();
    let repository = repository.lock().unwrap();
    assert!(
        repository
            .get_project(&fixture.project.id)
            .unwrap()
            .is_none()
    );
    assert!(
        repository
            .list_worktrees(&fixture.project.id)
            .unwrap()
            .is_empty()
    );
    assert!(
        repository
            .list_checkpoints(&coterm_contracts::dto::CheckpointListInput {
                conversation_id: None,
                project_id: Some(fixture.project.id.clone()),
                worktree_id: None,
            })
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn checkpoint_lifecycle_failed_project_delete_preserves_checkpoint_ref() {
    let fixture = Fixture::new(true).await;
    let worktrees = WorktreeManager::new(&fixture.operations);
    let worktree: Worktree = decode(
        worktrees
            .create(json!({
                "projectId": fixture.project.id,
                "branch": "codex/checkpoint-delete-failure",
                "baseRef": "main",
            }))
            .await
            .unwrap(),
    );
    let manager = fixture.manager();
    let checkpoint = create_explicit(
        &manager,
        &fixture.project,
        Some(&worktree.id),
        CheckpointPhase::Pre,
    )
    .await;
    fixture
        .operations
        .set_worktree_terminal_query(|_, _| true)
        .unwrap();

    let error = fixture
        .operations
        .delete_project(json!({"projectId": fixture.project.id}))
        .await
        .unwrap_err();
    assert!(error.to_string().contains("terminal is still running"));
    let pin = format!("refs/coterm/checkpoints/{}", checkpoint.id);
    assert!(
        git(
            ["show-ref", "--verify", "--quiet", pin.as_str()],
            &GitHelperOptions::new(&fixture.workspace),
        )
        .await
        .is_ok(),
        "failed sandbox cleanup must not delete the checkpoint restore ref"
    );
    assert!(PathBuf::from(worktree.worktree_path).exists());
    assert!(
        fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .get_project(&fixture.project.id)
            .unwrap()
            .is_some()
    );
    assert!(
        fixture
            .operations
            .repository_handle()
            .lock()
            .unwrap()
            .get_checkpoint(&checkpoint.id)
            .unwrap()
            .is_some()
    );
}
