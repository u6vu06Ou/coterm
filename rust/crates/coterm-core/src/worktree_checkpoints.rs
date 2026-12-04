//! Read-only worktree/checkpoint operations backed by the canonical SQLite ledger.
//!
//! Create/merge/abort/cleanup and live PTY occupancy are supplied by
//! `WorktreeManager` and the host terminal bridge. Trusted session resume is
//! connected; checkpoint diff and restore remain until their manager is connected.
//! These methods never synthesize
//! placeholder rows or claim a physical worktree/snapshot is present.

use coterm_contracts::dto::{
    CheckpointIdInput, CheckpointListInput, WorktreeIdInput, WorktreeListInput,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

use crate::{WorkspaceError, WorkspaceOperations, WorkspaceResult};

impl WorkspaceOperations {
    pub fn list_worktrees(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeListInput = parse(input)?;
        require_uuid(&input.project_id)?;
        let repository = self.repository_handle();
        let repository = repository.lock().map_err(|_| {
            WorkspaceError::InvalidInput("The workspace repository is unavailable.")
        })?;
        let mut worktrees = repository.list_worktrees(&input.project_id)?;
        for worktree in &mut worktrees {
            worktree.has_running_terminal =
                self.worktree_has_running_terminal(&worktree.project_id, &worktree.id)?;
        }
        json_value(worktrees)
    }

    pub fn get_worktree(&self, input: Value) -> WorkspaceResult<Value> {
        let input: WorktreeIdInput = parse(input)?;
        require_uuid(&input.worktree_id)?;
        let repository = self.repository_handle();
        let repository = repository.lock().map_err(|_| {
            WorkspaceError::InvalidInput("The workspace repository is unavailable.")
        })?;
        let mut worktree = repository.get_worktree(&input.worktree_id)?;
        if let Some(worktree) = &mut worktree {
            worktree.has_running_terminal =
                self.worktree_has_running_terminal(&worktree.project_id, &worktree.id)?;
        }
        json_value(worktree)
    }

    pub fn list_checkpoints(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointListInput = parse(input)?;
        for id in [
            input.conversation_id.as_deref(),
            input.project_id.as_deref(),
            input.worktree_id.as_deref(),
        ]
        .into_iter()
        .flatten()
        {
            require_uuid(id)?;
        }
        let repository = self.repository_handle();
        let repository = repository.lock().map_err(|_| {
            WorkspaceError::InvalidInput("The workspace repository is unavailable.")
        })?;
        json_value(repository.list_checkpoints(&input)?)
    }

    pub fn get_checkpoint(&self, input: Value) -> WorkspaceResult<Value> {
        let input: CheckpointIdInput = parse(input)?;
        require_uuid(&input.checkpoint_id)?;
        let repository = self.repository_handle();
        let repository = repository.lock().map_err(|_| {
            WorkspaceError::InvalidInput("The workspace repository is unavailable.")
        })?;
        json_value(repository.get_checkpoint(&input.checkpoint_id)?)
    }
}

fn parse<T: DeserializeOwned>(input: Value) -> WorkspaceResult<T> {
    serde_json::from_value(input)
        .map_err(|_| WorkspaceError::InvalidInput("Invalid worktree/checkpoint read input."))
}

fn json_value<T: Serialize>(value: T) -> WorkspaceResult<Value> {
    serde_json::to_value(value).map_err(|error| WorkspaceError::Storage(error.into()))
}

fn require_uuid(value: &str) -> WorkspaceResult<()> {
    Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| WorkspaceError::InvalidInput("Invalid workspace ID."))
}

#[cfg(test)]
mod tests {
    use coterm_contracts::dto::{
        CheckpointKind, CheckpointPhase, CheckpointStatus, CreateProjectInput,
        WorktreePermissionsPreset,
    };
    use coterm_storage::{CreateCheckpointRecord, CreateWorktreeRecord, Repository};
    use serde_json::{Value, json};
    use tempfile::TempDir;
    use uuid::Uuid;

    use crate::{AppEventBus, WorkspaceOperations};

    #[test]
    fn worktree_checkpoint_operations_read_real_rows_and_null_for_missing() {
        let root = TempDir::new().unwrap();
        let operations = WorkspaceOperations::new(
            Repository::open(root.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            root.path().join("user-data"),
            AppEventBus::default(),
        );
        let repository = operations.repository_handle();
        let mut repository = repository.lock().unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "Sandbox reads".to_owned(),
                workspace_path: root.path().to_string_lossy().into_owned(),
            })
            .unwrap();
        let worktree = repository
            .create_worktree(CreateWorktreeRecord {
                id: Uuid::new_v4().to_string(),
                project_id: project.id.clone(),
                branch: "codex/讀取".to_owned(),
                worktree_path: root.path().join("工作樹").to_string_lossy().into_owned(),
                base_ref: "main".to_owned(),
                permissions_preset: WorktreePermissionsPreset::Ask,
            })
            .unwrap();
        let checkpoint = repository
            .create_checkpoint(CreateCheckpointRecord {
                id: Uuid::new_v4().to_string(),
                turn_id: None,
                conversation_id: None,
                project_id: project.id.clone(),
                worktree_id: Some(worktree.id.clone()),
                phase: CheckpointPhase::Post,
                kind: CheckpointKind::WorktreeCommit,
                status: CheckpointStatus::Active,
                reference: Some("abc123".to_owned()),
                snapshot_path: None,
                workspace_fingerprint: Some("fingerprint".to_owned()),
                file_count: 2,
                size_bytes: 128,
                partial: false,
            })
            .unwrap();
        drop(repository);

        let listed_worktrees = operations
            .list_worktrees(json!({"projectId": project.id}))
            .unwrap();
        assert_eq!(listed_worktrees.as_array().unwrap().len(), 1);
        assert_eq!(listed_worktrees[0]["id"], worktree.id);
        assert_eq!(listed_worktrees[0]["hasRunningTerminal"], false);
        let fetched_worktree = operations
            .get_worktree(json!({"worktreeId": worktree.id}))
            .unwrap();
        assert_eq!(fetched_worktree["branch"], "codex/讀取");

        let listed_checkpoints = operations
            .list_checkpoints(json!({
                "conversationId": null,
                "projectId": project.id,
                "worktreeId": worktree.id
            }))
            .unwrap();
        assert_eq!(listed_checkpoints.as_array().unwrap().len(), 1);
        assert_eq!(listed_checkpoints[0]["ref"], "abc123");
        let fetched_checkpoint = operations
            .get_checkpoint(json!({"checkpointId": checkpoint.id}))
            .unwrap();
        assert_eq!(fetched_checkpoint["kind"], "worktree-commit");
        assert_eq!(fetched_checkpoint["sizeBytes"], 128);

        let missing = Uuid::new_v4().to_string();
        assert_eq!(
            operations
                .get_worktree(json!({"worktreeId": missing}))
                .unwrap(),
            Value::Null
        );
        assert_eq!(
            operations
                .get_checkpoint(json!({"checkpointId": missing}))
                .unwrap(),
            Value::Null
        );
        assert_eq!(
            operations
                .list_worktrees(json!({"projectId": missing}))
                .unwrap(),
            json!([])
        );
        assert!(
            operations
                .list_checkpoints(json!({
                    "conversationId": null,
                    "projectId": null
                }))
                .is_err(),
            "projectId is optional but non-nullable"
        );
        assert!(
            operations
                .list_checkpoints(json!({"worktreeId": null, "conversationId": null}))
                .unwrap()
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["id"] == checkpoint.id),
            "nullable filters mean no filter"
        );
    }

    #[test]
    fn worktree_checkpoint_operations_reject_bad_ids_and_unknown_fields() {
        let root = TempDir::new().unwrap();
        let operations = WorkspaceOperations::new(
            Repository::open(root.path().join("ledger.sqlite")).unwrap(),
            "1.5.80-test",
            root.path().join("user-data"),
            AppEventBus::default(),
        );
        assert!(
            operations
                .list_worktrees(json!({"projectId": "bad"}))
                .is_err()
        );
        assert!(
            operations
                .get_worktree(
                    json!({"worktreeId": Uuid::new_v4().to_string(), "path": "/tmp/escape"})
                )
                .is_err()
        );
        assert!(
            operations
                .list_checkpoints(json!({"projectId": Uuid::new_v4().to_string(), "limit": 10}))
                .is_err()
        );
        assert!(
            operations
                .get_checkpoint(json!({"checkpointId": null}))
                .is_err()
        );
        assert!(operations.list_checkpoints(Value::Null).is_err());
    }
}
