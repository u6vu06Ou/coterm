use coterm_contracts::dto::{
    CheckpointKind, CheckpointListInput, CheckpointPhase, CheckpointRestoreStatus,
    CheckpointStatus, Conversation, CreateConversationInput, CreateProjectInput, Project, Worktree,
    WorktreePermissionsPreset, WorktreeStatus,
};
use uuid::Uuid;

use crate::{
    AppendCheckpointRestoreInput, CheckpointFinalizeUpdate, CreateCheckpointRecord,
    CreateWorktreeRecord, Repository, StorageError,
};

struct Fixture {
    repository: Repository,
    project: Project,
    conversation: Conversation,
    worktree: Worktree,
}

#[test]
fn worktree_checkpoint_worktree_crud_preserves_defaults_binding_and_noop_updates() {
    let mut fixture = fixture();
    let worktree = &fixture.worktree;
    assert_eq!(worktree.status, WorktreeStatus::Active);
    assert_eq!(
        worktree.permissions_preset,
        WorktreePermissionsPreset::Trusted
    );
    assert_eq!(worktree.created_at, worktree.updated_at);
    assert!(worktree.created_at.ends_with('Z'));
    assert!(!worktree.has_running_terminal);
    assert_eq!(worktree.native_session_id, None);
    assert_eq!(
        fixture
            .repository
            .get_worktree(&worktree.id)
            .unwrap()
            .unwrap()
            .worktree_path,
        worktree.worktree_path
    );
    assert_eq!(
        fixture
            .repository
            .get_worktree_by_path(&worktree.worktree_path)
            .unwrap()
            .unwrap()
            .id,
        worktree.id
    );
    assert_eq!(fixture.repository.list_active_worktrees().unwrap().len(), 1);
    assert_eq!(
        fixture
            .repository
            .list_worktrees(&fixture.project.id)
            .unwrap()[0]
            .id,
        worktree.id
    );

    let resume = r#"{"profile":"claude-official","sessionId":"session_甲乙"}"#;
    fixture
        .repository
        .bind_worktree_session(&worktree.id, "session_甲乙", resume)
        .unwrap();
    let bound = fixture
        .repository
        .get_worktree(&worktree.id)
        .unwrap()
        .unwrap();
    assert_eq!(bound.native_session_id.as_deref(), Some("session_甲乙"));
    assert_eq!(bound.resume_command.as_deref(), Some(resume));
    assert!(
        bound.updated_at >= worktree.updated_at,
        "metadata binding updates the modification timestamp"
    );
    let closed_at = "2026-11-19T12:00:00.000Z".to_owned();
    fixture
        .repository
        .update_worktree_status(
            &worktree.id,
            WorktreeStatus::Merged,
            Some(closed_at.clone()),
        )
        .unwrap();
    let closed = fixture
        .repository
        .get_worktree(&worktree.id)
        .unwrap()
        .unwrap();
    assert_eq!(closed.status, WorktreeStatus::Merged);
    assert_eq!(closed.closed_at, Some(closed_at));
    assert!(
        fixture
            .repository
            .list_active_worktrees()
            .unwrap()
            .is_empty()
    );

    let missing = Uuid::new_v4().to_string();
    fixture
        .repository
        .update_worktree_status(&missing, WorktreeStatus::Closed, None)
        .expect("missing updates are no-ops");
    fixture
        .repository
        .bind_worktree_session(&missing, "none", "{}")
        .expect("missing session binding is a no-op");
    fixture
        .repository
        .delete_worktree(&missing)
        .expect("missing deletion is a no-op");
    fixture.repository.delete_worktree(&worktree.id).unwrap();
    assert!(
        fixture
            .repository
            .get_worktree(&worktree.id)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .repository
            .get_worktree_by_path("missing")
            .unwrap()
            .is_none()
    );
}

#[test]
fn worktree_checkpoint_ordering_and_exact_path_lookup_match_repository() {
    let mut fixture = fixture();
    let newer = create_worktree(&mut fixture.repository, &fixture.project, "codex/第二個");
    fixture
        .repository
        .database()
        .connection()
        .execute(
            "UPDATE worktrees SET created_at = '2026-11-19T00:00:00.000Z' WHERE id = ?1",
            [&fixture.worktree.id],
        )
        .unwrap();
    fixture
        .repository
        .database()
        .connection()
        .execute(
            "UPDATE worktrees SET created_at = '2026-11-19T01:00:00.000Z' WHERE id = ?1",
            [&newer.id],
        )
        .unwrap();
    let listed = fixture
        .repository
        .list_worktrees(&fixture.project.id)
        .unwrap();
    assert_eq!(listed[0].id, newer.id);
    assert_eq!(listed[1].id, fixture.worktree.id);
    assert!(
        fixture
            .repository
            .get_worktree_by_path(&fixture.worktree.worktree_path.to_uppercase())
            .unwrap()
            .is_none(),
        "path identity is exact rather than case-folding on Linux"
    );
}

#[test]
fn worktree_checkpoint_finalize_updates_only_supplied_fields() {
    let mut fixture = fixture();
    let turn_id = fixture
        .repository
        .start_turn(&fixture.conversation.id, None, None)
        .unwrap();
    let mut pre_record = checkpoint_record(&fixture.project, CheckpointPhase::Pre);
    pre_record.turn_id = Some(turn_id.clone());
    pre_record.conversation_id = Some(fixture.conversation.id.clone());
    pre_record.worktree_id = Some(fixture.worktree.id.clone());
    pre_record.reference = Some("0123456789abcdef".to_owned());
    pre_record.snapshot_path = Some("/tmp/untracked".to_owned());
    pre_record.workspace_fingerprint = Some("舊 fingerprint".to_owned());
    pre_record.file_count = 3;
    pre_record.size_bytes = 4096;
    let pre = fixture.repository.create_checkpoint(pre_record).unwrap();
    let mut post_record = checkpoint_record(&fixture.project, CheckpointPhase::Post);
    post_record.turn_id = Some(turn_id.clone());
    post_record.reference = Some("fedcba9876543210".to_owned());
    fixture.repository.create_checkpoint(post_record).unwrap();

    let pair = fixture.repository.get_turn_checkpoints(&turn_id).unwrap();
    assert_eq!(pair.pre.unwrap().id, pre.id);
    assert_eq!(pair.post.unwrap().phase, CheckpointPhase::Post);
    assert!(
        fixture
            .repository
            .get_checkpoint(&pre.id)
            .unwrap()
            .unwrap()
            .finalized_at
            .is_none()
    );
    fixture
        .repository
        .finalize_checkpoint(
            &pre.id,
            CheckpointFinalizeUpdate {
                status: CheckpointStatus::Restored,
                reference: None,
                snapshot_path: Some(None),
                workspace_fingerprint: Some(Some("新 fingerprint 🦀".to_owned())),
                file_count: Some(42),
                size_bytes: None,
                partial: Some(true),
            },
        )
        .unwrap();
    let finalized = fixture.repository.get_checkpoint(&pre.id).unwrap().unwrap();
    assert_eq!(finalized.status, CheckpointStatus::Restored);
    assert_eq!(finalized.reference.as_deref(), Some("0123456789abcdef"));
    assert_eq!(finalized.snapshot_path, None);
    assert_eq!(
        finalized.workspace_fingerprint.as_deref(),
        Some("新 fingerprint 🦀")
    );
    assert_eq!(finalized.file_count, 42);
    assert_eq!(finalized.size_bytes, 4096);
    assert!(finalized.partial);
    assert!(finalized.finalized_at.is_some());

    fixture
        .repository
        .mark_checkpoint_status(&pre.id, CheckpointStatus::Superseded)
        .unwrap();
    assert_eq!(
        fixture
            .repository
            .get_checkpoint(&pre.id)
            .unwrap()
            .unwrap()
            .status,
        CheckpointStatus::Superseded
    );
    fixture
        .repository
        .finalize_checkpoint(
            &Uuid::new_v4().to_string(),
            CheckpointFinalizeUpdate::default(),
        )
        .expect("missing finalization is a no-op");
    fixture
        .repository
        .mark_checkpoint_status(&Uuid::new_v4().to_string(), CheckpointStatus::Restored)
        .expect("missing status update is a no-op");
}

#[test]
fn worktree_checkpoint_nullable_filters_do_not_mean_is_null() {
    let mut fixture = fixture();
    let second_project = fixture
        .repository
        .create_project(CreateProjectInput {
            name: "Second".to_owned(),
            workspace_path: "/tmp/second".to_owned(),
        })
        .unwrap();
    let explicit = fixture
        .repository
        .create_checkpoint(checkpoint_record(&fixture.project, CheckpointPhase::Pre))
        .unwrap();
    let mut bound_record = checkpoint_record(&fixture.project, CheckpointPhase::Post);
    bound_record.worktree_id = Some(fixture.worktree.id.clone());
    bound_record.conversation_id = Some(fixture.conversation.id.clone());
    let bound = fixture.repository.create_checkpoint(bound_record).unwrap();
    fixture
        .repository
        .create_checkpoint(checkpoint_record(&second_project, CheckpointPhase::Pre))
        .unwrap();

    assert_eq!(
        fixture
            .repository
            .list_checkpoints(&CheckpointListInput::default())
            .unwrap()
            .len(),
        3
    );
    assert_eq!(
        fixture
            .repository
            .list_checkpoints(&CheckpointListInput {
                conversation_id: None,
                project_id: None,
                worktree_id: None,
            })
            .unwrap()
            .len(),
        3,
        "explicit null filters retain the original no-filter behavior"
    );
    let filtered = fixture
        .repository
        .list_checkpoints(&CheckpointListInput {
            conversation_id: Some(fixture.conversation.id.clone()),
            project_id: Some(fixture.project.id.clone()),
            worktree_id: Some(fixture.worktree.id.clone()),
        })
        .unwrap();
    assert_eq!(filtered.len(), 1);
    assert_eq!(filtered[0].id, bound.id);
    assert!(
        fixture
            .repository
            .list_checkpoints(&CheckpointListInput {
                project_id: Some(second_project.id),
                ..CheckpointListInput::default()
            })
            .unwrap()
            .iter()
            .all(|checkpoint| checkpoint.id != explicit.id && checkpoint.id != bound.id)
    );
}

#[test]
fn worktree_checkpoint_restore_audit_and_cascades_leave_no_orphans() {
    let mut fixture = fixture();
    let mut record = checkpoint_record(&fixture.project, CheckpointPhase::Pre);
    record.worktree_id = Some(fixture.worktree.id.clone());
    record.reference = Some("checkpoint-ref".to_owned());
    let checkpoint = fixture.repository.create_checkpoint(record).unwrap();
    let applied = fixture
        .repository
        .append_checkpoint_restore(AppendCheckpointRestoreInput {
            id: Uuid::new_v4().to_string(),
            checkpoint_id: checkpoint.id.clone(),
            turn_id: None,
            conversation_id: None,
            project_id: fixture.project.id.clone(),
            worktree_id: Some(fixture.worktree.id.clone()),
            status: CheckpointRestoreStatus::Applied,
            reason: None,
        })
        .unwrap();
    assert_eq!(applied.status, CheckpointRestoreStatus::Applied);
    fixture
        .repository
        .append_checkpoint_restore(AppendCheckpointRestoreInput {
            id: Uuid::new_v4().to_string(),
            checkpoint_id: checkpoint.id.clone(),
            turn_id: None,
            conversation_id: None,
            project_id: fixture.project.id.clone(),
            worktree_id: Some(fixture.worktree.id.clone()),
            status: CheckpointRestoreStatus::Refused,
            reason: Some("工作區已有變更".to_owned()),
        })
        .unwrap();
    assert_eq!(
        fixture
            .repository
            .list_checkpoint_restores(&checkpoint.id)
            .unwrap()
            .len(),
        2
    );

    fixture
        .repository
        .delete_worktree(&fixture.worktree.id)
        .unwrap();
    assert!(
        fixture
            .repository
            .get_checkpoint(&checkpoint.id)
            .unwrap()
            .is_none()
    );
    assert!(
        fixture
            .repository
            .list_checkpoint_restores(&checkpoint.id)
            .unwrap()
            .is_empty()
    );

    let remaining = fixture
        .repository
        .create_checkpoint(checkpoint_record(&fixture.project, CheckpointPhase::Post))
        .unwrap();
    fixture
        .repository
        .delete_project(&fixture.project.id)
        .unwrap();
    assert!(
        fixture
            .repository
            .get_checkpoint(&remaining.id)
            .unwrap()
            .is_none()
    );
}

#[test]
fn worktree_checkpoint_agentapi_history_follows_owning_delete_lifecycle() {
    let mut fixture = fixture();
    insert_agentapi_workflow(
        &fixture.repository,
        "workflow-bound",
        &fixture.project.id,
        Some(&fixture.worktree.id),
    );
    insert_agentapi_workflow(
        &fixture.repository,
        "workflow-unbound",
        &fixture.project.id,
        None,
    );
    insert_agentapi_step(&fixture.repository, "step-bound", "workflow-bound");
    insert_agentapi_step(&fixture.repository, "step-unbound", "workflow-unbound");

    let raw_delete = fixture
        .repository
        .database()
        .connection()
        .execute(
            "DELETE FROM worktrees WHERE id = ?1",
            [&fixture.worktree.id],
        )
        .expect_err("schema still rejects uncoordinated destructive deletes");
    assert_eq!(
        raw_delete.sqlite_error_code(),
        Some(rusqlite::ErrorCode::ConstraintViolation)
    );
    assert_eq!(agentapi_count(&fixture.repository, "agentapi_workflows"), 2);

    fixture
        .repository
        .delete_worktree(&fixture.worktree.id)
        .expect("owned worktree deletion includes its workflow history");
    assert!(
        fixture
            .repository
            .get_worktree(&fixture.worktree.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(agentapi_count(&fixture.repository, "agentapi_workflows"), 1);
    assert_eq!(
        agentapi_count(&fixture.repository, "agentapi_workflow_steps"),
        1,
        "deleting a workflow cascades to its steps"
    );

    fixture
        .repository
        .delete_project(&fixture.project.id)
        .expect("project deletion includes unbound workflow history");
    assert!(
        fixture
            .repository
            .get_project(&fixture.project.id)
            .unwrap()
            .is_none()
    );
    assert_eq!(agentapi_count(&fixture.repository, "agentapi_workflows"), 0);
    assert_eq!(
        agentapi_count(&fixture.repository, "agentapi_workflow_steps"),
        0
    );
}

#[test]
fn worktree_checkpoint_agentapi_cleanup_rolls_back_with_owner_delete() {
    let mut fixture = fixture();
    insert_agentapi_workflow(
        &fixture.repository,
        "workflow-bound",
        &fixture.project.id,
        Some(&fixture.worktree.id),
    );
    insert_agentapi_step(&fixture.repository, "step-bound", "workflow-bound");
    fixture
        .repository
        .database()
        .connection()
        .execute(
            "CREATE TRIGGER reject_test_worktree_delete BEFORE DELETE ON worktrees
             BEGIN SELECT RAISE(ABORT, 'injected worktree delete failure'); END",
            [],
        )
        .unwrap();

    assert!(
        fixture
            .repository
            .delete_worktree(&fixture.worktree.id)
            .is_err()
    );
    assert_eq!(agentapi_count(&fixture.repository, "agentapi_workflows"), 1);
    assert_eq!(
        agentapi_count(&fixture.repository, "agentapi_workflow_steps"),
        1
    );
    assert!(
        fixture
            .repository
            .get_worktree(&fixture.worktree.id)
            .unwrap()
            .is_some()
    );
}

#[test]
fn worktree_checkpoint_validation_and_sql_invariants_fail_closed() {
    let mut fixture = fixture();
    let mut invalid_worktree = worktree_record(&fixture.project, "codex/invalid");
    invalid_worktree.branch = "界".repeat(201);
    assert!(matches!(
        fixture.repository.create_worktree(invalid_worktree),
        Err(StorageError::InvalidInput("Worktree branch is invalid."))
    ));
    let mut invalid_id = worktree_record(&fixture.project, "codex/invalid-id");
    invalid_id.id = "not-a-uuid".to_owned();
    assert!(fixture.repository.create_worktree(invalid_id).is_err());

    let mut excessive = checkpoint_record(&fixture.project, CheckpointPhase::Pre);
    excessive.file_count = 9_007_199_254_740_992;
    assert!(matches!(
        fixture.repository.create_checkpoint(excessive),
        Err(StorageError::InvalidInput(
            "Checkpoint counts must be safe integers."
        ))
    ));
    let mut invalid_snapshot = checkpoint_record(&fixture.project, CheckpointPhase::Pre);
    invalid_snapshot.kind = CheckpointKind::FileSnapshot;
    invalid_snapshot.reference = None;
    invalid_snapshot.snapshot_path = None;
    assert!(
        fixture
            .repository
            .create_checkpoint(invalid_snapshot)
            .is_err()
    );

    let mut failed = checkpoint_record(&fixture.project, CheckpointPhase::Pre);
    failed.kind = CheckpointKind::FileSnapshot;
    failed.status = CheckpointStatus::Failed;
    failed.reference = None;
    failed.snapshot_path = None;
    let failed = fixture
        .repository
        .create_checkpoint(failed)
        .expect("failed snapshots legitimately have no backing storage");
    fixture
        .repository
        .finalize_checkpoint(
            &failed.id,
            CheckpointFinalizeUpdate {
                file_count: Some(9_007_199_254_740_992),
                ..CheckpointFinalizeUpdate::default()
            },
        )
        .expect_err("finalization preserves safe-integer limits");
}

fn insert_agentapi_workflow(
    repository: &Repository,
    id: &str,
    project_id: &str,
    worktree_id: Option<&str>,
) {
    repository
        .database()
        .connection()
        .execute(
            "INSERT INTO agentapi_workflows(
                id, project_id, task, idempotency_key, implementer, reviewer,
                state, worktree_id, created_at, updated_at
             ) VALUES (?1, ?2, 'safe task', ?3, 'claude-local-main', 'codex-local-main',
                       'ready_for_human_review', ?4, '2026-11-19T00:00:00.000Z',
                       '2026-11-19T00:00:00.000Z')",
            rusqlite::params![id, project_id, format!("key-{id}"), worktree_id],
        )
        .unwrap();
}

fn insert_agentapi_step(repository: &Repository, id: &str, workflow_id: &str) {
    repository
        .database()
        .connection()
        .execute(
            "INSERT INTO agentapi_workflow_steps(
                id, workflow_id, kind, attempt, idempotency_key, status, created_at
             ) VALUES (?1, ?2, 'implementation_dispatch', 1, ?3, 'completed',
                       '2026-11-19T00:00:00.000Z')",
            rusqlite::params![id, workflow_id, format!("key-{id}")],
        )
        .unwrap();
}

fn agentapi_count(repository: &Repository, table: &str) -> i64 {
    let sql = match table {
        "agentapi_workflows" => "SELECT COUNT(*) FROM agentapi_workflows",
        "agentapi_workflow_steps" => "SELECT COUNT(*) FROM agentapi_workflow_steps",
        _ => panic!("unexpected test table"),
    };
    repository
        .database()
        .connection()
        .query_row(sql, [], |row| row.get(0))
        .unwrap()
}

fn fixture() -> Fixture {
    let mut repository = Repository::open_in_memory().unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "工作樹專案".to_owned(),
            workspace_path: "/tmp/專案 空間".to_owned(),
        })
        .unwrap();
    let conversation = repository
        .create_conversation(CreateConversationInput {
            project_id: project.id.clone(),
            name: "检查点对话".to_owned(),
            provider: "claude-official".to_owned(),
        })
        .unwrap();
    let worktree = create_worktree(&mut repository, &project, "codex/沙盒");
    Fixture {
        repository,
        project,
        conversation,
        worktree,
    }
}

fn create_worktree(repository: &mut Repository, project: &Project, branch: &str) -> Worktree {
    repository
        .create_worktree(worktree_record(project, branch))
        .unwrap()
}

fn worktree_record(project: &Project, branch: &str) -> CreateWorktreeRecord {
    CreateWorktreeRecord {
        id: Uuid::new_v4().to_string(),
        project_id: project.id.clone(),
        branch: branch.to_owned(),
        worktree_path: format!("/tmp/專案 空間/{}", Uuid::new_v4()),
        base_ref: "main".to_owned(),
        permissions_preset: WorktreePermissionsPreset::Trusted,
    }
}

fn checkpoint_record(project: &Project, phase: CheckpointPhase) -> CreateCheckpointRecord {
    CreateCheckpointRecord {
        id: Uuid::new_v4().to_string(),
        turn_id: None,
        conversation_id: None,
        project_id: project.id.clone(),
        worktree_id: None,
        phase,
        kind: CheckpointKind::WorktreeCommit,
        status: CheckpointStatus::Active,
        reference: Some(Uuid::new_v4().to_string().replace('-', "")),
        snapshot_path: None,
        workspace_fingerprint: None,
        file_count: 0,
        size_bytes: 0,
        partial: false,
    }
}
