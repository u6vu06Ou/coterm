//! SQLite persistence for worktree sandboxes, checkpoints, and restore audit rows.
//!
//! Filesystem/Git lifecycle belongs to the core managers. These methods preserve
//! the original repository semantics, including nullable filters and no-op updates
//! for missing rows; they never claim that a physical snapshot or worktree exists.

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    Checkpoint, CheckpointKind, CheckpointListInput, CheckpointPhase, CheckpointRestoreRecord,
    CheckpointStatus, Worktree, WorktreePermissionsPreset, WorktreeStatus,
};
use rusqlite::{Connection, OptionalExtension, Params, Row, params, params_from_iter};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use uuid::Uuid;

use crate::{Repository, Result, StorageError};

const MAX_SAFE_INTEGER: u64 = 9_007_199_254_740_991;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateWorktreeRecord {
    pub id: String,
    pub project_id: String,
    pub branch: String,
    pub worktree_path: String,
    pub base_ref: String,
    pub permissions_preset: WorktreePermissionsPreset,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateCheckpointRecord {
    pub id: String,
    pub turn_id: Option<String>,
    pub conversation_id: Option<String>,
    pub project_id: String,
    pub worktree_id: Option<String>,
    pub phase: CheckpointPhase,
    pub kind: CheckpointKind,
    pub status: CheckpointStatus,
    pub reference: Option<String>,
    pub snapshot_path: Option<String>,
    pub workspace_fingerprint: Option<String>,
    pub file_count: u64,
    pub size_bytes: u64,
    pub partial: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CheckpointFinalizeUpdate {
    pub status: CheckpointStatus,
    pub reference: Option<Option<String>>,
    pub snapshot_path: Option<Option<String>>,
    pub workspace_fingerprint: Option<Option<String>>,
    pub file_count: Option<u64>,
    pub size_bytes: Option<u64>,
    pub partial: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppendCheckpointRestoreInput {
    pub id: String,
    pub checkpoint_id: String,
    pub turn_id: Option<String>,
    pub conversation_id: Option<String>,
    pub project_id: String,
    pub worktree_id: Option<String>,
    pub status: coterm_contracts::dto::CheckpointRestoreStatus,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TurnCheckpoints {
    pub pre: Option<Checkpoint>,
    pub post: Option<Checkpoint>,
}

impl Repository {
    pub fn list_worktrees(&self, project_id: &str) -> Result<Vec<Worktree>> {
        query_all(
            self.database().connection(),
            "SELECT * FROM worktrees WHERE project_id = ?1 ORDER BY created_at DESC",
            [project_id],
            worktree_from_row,
        )
    }

    pub fn list_active_worktrees(&self) -> Result<Vec<Worktree>> {
        query_all(
            self.database().connection(),
            "SELECT * FROM worktrees WHERE status = 'active' ORDER BY created_at DESC",
            [],
            worktree_from_row,
        )
    }

    pub fn get_worktree(&self, worktree_id: &str) -> Result<Option<Worktree>> {
        query_one(
            self.database().connection(),
            "SELECT * FROM worktrees WHERE id = ?1",
            [worktree_id],
            worktree_from_row,
        )
    }

    pub fn get_worktree_by_path(&self, worktree_path: &str) -> Result<Option<Worktree>> {
        query_one(
            self.database().connection(),
            "SELECT * FROM worktrees WHERE worktree_path = ?1",
            [worktree_path],
            worktree_from_row,
        )
    }

    pub fn create_worktree(&mut self, input: CreateWorktreeRecord) -> Result<Worktree> {
        require_uuid(&input.id)?;
        require_uuid(&input.project_id)?;
        require_bounded_text(&input.branch, 200, "Worktree branch is invalid.")?;
        require_bounded_text(&input.base_ref, 200, "Worktree base ref is invalid.")?;
        if input.worktree_path.is_empty() {
            return Err(StorageError::InvalidInput("Worktree path is invalid."));
        }
        let timestamp = now();
        let worktree = Worktree {
            id: input.id,
            project_id: input.project_id,
            branch: input.branch,
            worktree_path: input.worktree_path,
            base_ref: input.base_ref,
            status: WorktreeStatus::Active,
            native_session_id: None,
            resume_command: None,
            pr_url: None,
            permissions_preset: input.permissions_preset,
            has_running_terminal: false,
            created_at: timestamp.clone(),
            updated_at: timestamp,
            closed_at: None,
        };
        let status = enum_string(&worktree.status)?;
        let permissions = enum_string(&worktree.permissions_preset)?;
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "INSERT INTO worktrees(
                    id, project_id, branch, worktree_path, base_ref, status,
                    native_session_id, resume_command, pr_url, permissions_preset,
                    created_at, updated_at, closed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, NULL, ?7, ?8, ?9, NULL)",
                params![
                    worktree.id,
                    worktree.project_id,
                    worktree.branch,
                    worktree.worktree_path,
                    worktree.base_ref,
                    status,
                    permissions,
                    worktree.created_at,
                    worktree.updated_at,
                ],
            )?;
            Ok(())
        })?;
        Ok(worktree)
    }

    pub fn update_worktree_status(
        &mut self,
        worktree_id: &str,
        status: WorktreeStatus,
        closed_at: Option<String>,
    ) -> Result<()> {
        let status = enum_string(&status)?;
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "UPDATE worktrees SET status = ?2, updated_at = ?3, closed_at = ?4 WHERE id = ?1",
                params![worktree_id, status, now(), closed_at],
            )?;
            Ok(())
        })
    }

    pub fn bind_worktree_session(
        &mut self,
        worktree_id: &str,
        native_session_id: &str,
        resume_command: &str,
    ) -> Result<()> {
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "UPDATE worktrees SET native_session_id = ?2, resume_command = ?3, updated_at = ?4
                 WHERE id = ?1",
                params![worktree_id, native_session_id, resume_command, now()],
            )?;
            Ok(())
        })
    }

    pub fn delete_worktree(&mut self, worktree_id: &str) -> Result<()> {
        self.database_mut().transaction(|transaction| {
            // AgentApi history belongs to the worktree lifecycle. Delete it in
            // the same transaction before the RESTRICT foreign key is reached;
            // workflow steps then follow their existing ON DELETE CASCADE.
            transaction.execute(
                "DELETE FROM agentapi_workflows WHERE worktree_id = ?1",
                [worktree_id],
            )?;
            transaction.execute("DELETE FROM worktrees WHERE id = ?1", [worktree_id])?;
            Ok(())
        })
    }

    pub fn list_checkpoints(&self, input: &CheckpointListInput) -> Result<Vec<Checkpoint>> {
        let mut clauses = Vec::new();
        let mut values = Vec::new();
        // The TypeScript repository uses truthiness guards. Null and empty values
        // therefore mean no filter, not `IS NULL` or an empty-string comparison.
        if let Some(conversation_id) = input.conversation_id.as_ref().filter(|id| !id.is_empty()) {
            clauses.push("conversation_id = ?");
            values.push(conversation_id.clone());
        }
        if let Some(project_id) = input.project_id.as_ref().filter(|id| !id.is_empty()) {
            clauses.push("project_id = ?");
            values.push(project_id.clone());
        }
        if let Some(worktree_id) = input.worktree_id.as_ref().filter(|id| !id.is_empty()) {
            clauses.push("worktree_id = ?");
            values.push(worktree_id.clone());
        }
        let mut sql = String::from("SELECT * FROM checkpoints");
        if !clauses.is_empty() {
            sql.push_str(" WHERE ");
            sql.push_str(&clauses.join(" AND "));
        }
        sql.push_str(" ORDER BY created_at DESC");
        query_all(
            self.database().connection(),
            &sql,
            params_from_iter(values.iter()),
            checkpoint_from_row,
        )
    }

    pub fn get_checkpoint(&self, checkpoint_id: &str) -> Result<Option<Checkpoint>> {
        query_one(
            self.database().connection(),
            "SELECT * FROM checkpoints WHERE id = ?1",
            [checkpoint_id],
            checkpoint_from_row,
        )
    }

    pub fn get_turn_checkpoints(&self, turn_id: &str) -> Result<TurnCheckpoints> {
        let checkpoints = query_all(
            self.database().connection(),
            "SELECT * FROM checkpoints WHERE turn_id = ?1 ORDER BY phase ASC",
            [turn_id],
            checkpoint_from_row,
        )?;
        Ok(TurnCheckpoints {
            pre: checkpoints
                .iter()
                .find(|checkpoint| checkpoint.phase == CheckpointPhase::Pre)
                .cloned(),
            post: checkpoints
                .into_iter()
                .find(|checkpoint| checkpoint.phase == CheckpointPhase::Post),
        })
    }

    pub fn create_checkpoint(&mut self, input: CreateCheckpointRecord) -> Result<Checkpoint> {
        validate_checkpoint_ids(
            &input.id,
            &input.project_id,
            input.turn_id.as_deref(),
            input.conversation_id.as_deref(),
            input.worktree_id.as_deref(),
        )?;
        require_safe_count(input.file_count)?;
        require_safe_count(input.size_bytes)?;
        let checkpoint = Checkpoint {
            id: input.id,
            turn_id: input.turn_id,
            conversation_id: input.conversation_id,
            project_id: input.project_id,
            worktree_id: input.worktree_id,
            phase: input.phase,
            kind: input.kind,
            status: input.status,
            reference: input.reference,
            snapshot_path: input.snapshot_path,
            workspace_fingerprint: input.workspace_fingerprint,
            file_count: input.file_count,
            size_bytes: input.size_bytes,
            partial: input.partial,
            created_at: now(),
            finalized_at: None,
        };
        let phase = enum_string(&checkpoint.phase)?;
        let kind = enum_string(&checkpoint.kind)?;
        let status = enum_string(&checkpoint.status)?;
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "INSERT INTO checkpoints(
                    id, turn_id, conversation_id, project_id, worktree_id, phase, kind, status,
                    ref, snapshot_path, workspace_fingerprint, file_count, size_bytes, partial,
                    created_at, finalized_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, NULL)",
                params![
                    checkpoint.id,
                    checkpoint.turn_id,
                    checkpoint.conversation_id,
                    checkpoint.project_id,
                    checkpoint.worktree_id,
                    phase,
                    kind,
                    status,
                    checkpoint.reference,
                    checkpoint.snapshot_path,
                    checkpoint.workspace_fingerprint,
                    checkpoint.file_count,
                    checkpoint.size_bytes,
                    checkpoint.partial,
                    checkpoint.created_at,
                ],
            )?;
            Ok(())
        })?;
        Ok(checkpoint)
    }

    pub fn finalize_checkpoint(
        &mut self,
        checkpoint_id: &str,
        update: CheckpointFinalizeUpdate,
    ) -> Result<()> {
        if let Some(file_count) = update.file_count {
            require_safe_count(file_count)?;
        }
        if let Some(size_bytes) = update.size_bytes {
            require_safe_count(size_bytes)?;
        }
        let status = enum_string(&update.status)?;
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "UPDATE checkpoints SET status = ?2,
                   ref = CASE WHEN ?3 THEN ?4 ELSE ref END,
                   snapshot_path = CASE WHEN ?5 THEN ?6 ELSE snapshot_path END,
                   workspace_fingerprint = CASE WHEN ?7 THEN ?8 ELSE workspace_fingerprint END,
                   file_count = COALESCE(?9, file_count),
                   size_bytes = COALESCE(?10, size_bytes),
                   partial = COALESCE(?11, partial),
                   finalized_at = ?12
                 WHERE id = ?1",
                params![
                    checkpoint_id,
                    status,
                    update.reference.is_some(),
                    update.reference.unwrap_or(None),
                    update.snapshot_path.is_some(),
                    update.snapshot_path.unwrap_or(None),
                    update.workspace_fingerprint.is_some(),
                    update.workspace_fingerprint.unwrap_or(None),
                    update.file_count,
                    update.size_bytes,
                    update.partial,
                    now(),
                ],
            )?;
            Ok(())
        })
    }

    pub fn mark_checkpoint_status(
        &mut self,
        checkpoint_id: &str,
        status: CheckpointStatus,
    ) -> Result<()> {
        let status = enum_string(&status)?;
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "UPDATE checkpoints SET status = ?2 WHERE id = ?1",
                params![checkpoint_id, status],
            )?;
            Ok(())
        })
    }

    pub fn append_checkpoint_restore(
        &mut self,
        input: AppendCheckpointRestoreInput,
    ) -> Result<CheckpointRestoreRecord> {
        validate_checkpoint_ids(
            &input.id,
            &input.project_id,
            input.turn_id.as_deref(),
            input.conversation_id.as_deref(),
            input.worktree_id.as_deref(),
        )?;
        require_uuid(&input.checkpoint_id)?;
        let record = CheckpointRestoreRecord {
            id: input.id,
            checkpoint_id: input.checkpoint_id,
            turn_id: input.turn_id,
            conversation_id: input.conversation_id,
            project_id: input.project_id,
            worktree_id: input.worktree_id,
            status: input.status,
            reason: input.reason,
            created_at: now(),
        };
        let status = enum_string(&record.status)?;
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "INSERT INTO checkpoint_restores(
                    id, checkpoint_id, turn_id, conversation_id, project_id, worktree_id,
                    status, reason, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![
                    record.id,
                    record.checkpoint_id,
                    record.turn_id,
                    record.conversation_id,
                    record.project_id,
                    record.worktree_id,
                    status,
                    record.reason,
                    record.created_at,
                ],
            )?;
            Ok(())
        })?;
        Ok(record)
    }

    pub fn list_checkpoint_restores(
        &self,
        checkpoint_id: &str,
    ) -> Result<Vec<CheckpointRestoreRecord>> {
        query_all(
            self.database().connection(),
            "SELECT * FROM checkpoint_restores WHERE checkpoint_id = ?1 ORDER BY created_at DESC",
            [checkpoint_id],
            checkpoint_restore_from_row,
        )
    }
}

fn query_one<P, F, T>(connection: &Connection, sql: &str, params: P, mapper: F) -> Result<Option<T>>
where
    P: Params,
    F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
{
    Ok(connection.query_row(sql, params, mapper).optional()?)
}

fn query_all<P, F, T>(connection: &Connection, sql: &str, params: P, mapper: F) -> Result<Vec<T>>
where
    P: Params,
    F: FnMut(&Row<'_>) -> rusqlite::Result<T>,
{
    Ok(connection
        .prepare(sql)?
        .query_map(params, mapper)?
        .collect::<rusqlite::Result<Vec<_>>>()?)
}

fn worktree_from_row(row: &Row<'_>) -> rusqlite::Result<Worktree> {
    Ok(Worktree {
        id: row.get("id")?,
        project_id: row.get("project_id")?,
        branch: row.get("branch")?,
        worktree_path: row.get("worktree_path")?,
        base_ref: row.get("base_ref")?,
        status: decode_enum(row.get::<_, String>("status")?, "status")?,
        native_session_id: row.get("native_session_id")?,
        resume_command: row.get("resume_command")?,
        pr_url: row.get("pr_url")?,
        permissions_preset: decode_enum(
            row.get::<_, String>("permissions_preset")?,
            "permissions_preset",
        )?,
        has_running_terminal: false,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        closed_at: row.get("closed_at")?,
    })
}

fn checkpoint_from_row(row: &Row<'_>) -> rusqlite::Result<Checkpoint> {
    Ok(Checkpoint {
        id: row.get("id")?,
        turn_id: row.get("turn_id")?,
        conversation_id: row.get("conversation_id")?,
        project_id: row.get("project_id")?,
        worktree_id: row.get("worktree_id")?,
        phase: decode_enum(row.get::<_, String>("phase")?, "phase")?,
        kind: decode_enum(row.get::<_, String>("kind")?, "kind")?,
        status: decode_enum(row.get::<_, String>("status")?, "status")?,
        reference: row.get("ref")?,
        snapshot_path: row.get("snapshot_path")?,
        workspace_fingerprint: row.get("workspace_fingerprint")?,
        file_count: row.get("file_count")?,
        size_bytes: row.get("size_bytes")?,
        partial: row.get("partial")?,
        created_at: row.get("created_at")?,
        finalized_at: row.get("finalized_at")?,
    })
}

fn checkpoint_restore_from_row(row: &Row<'_>) -> rusqlite::Result<CheckpointRestoreRecord> {
    Ok(CheckpointRestoreRecord {
        id: row.get("id")?,
        checkpoint_id: row.get("checkpoint_id")?,
        turn_id: row.get("turn_id")?,
        conversation_id: row.get("conversation_id")?,
        project_id: row.get("project_id")?,
        worktree_id: row.get("worktree_id")?,
        status: decode_enum(row.get::<_, String>("status")?, "status")?,
        reason: row.get("reason")?,
        created_at: row.get("created_at")?,
    })
}

fn decode_enum<T: DeserializeOwned>(value: String, column: &'static str) -> rusqlite::Result<T> {
    serde_json::from_value(Value::String(value)).map_err(|error| {
        rusqlite::Error::FromSqlConversionFailure(
            0,
            rusqlite::types::Type::Text,
            Box::new(StoredEnumError { column, error }),
        )
    })
}

#[derive(Debug)]
struct StoredEnumError {
    column: &'static str,
    error: serde_json::Error,
}

impl std::fmt::Display for StoredEnumError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "stored enum in {} is invalid: {}",
            self.column, self.error
        )
    }
}

impl std::error::Error for StoredEnumError {}

fn enum_string(value: &impl Serialize) -> Result<String> {
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .ok_or(StorageError::InvalidInput("Enum serialization is invalid."))
}

fn validate_checkpoint_ids(
    id: &str,
    project_id: &str,
    turn_id: Option<&str>,
    conversation_id: Option<&str>,
    worktree_id: Option<&str>,
) -> Result<()> {
    require_uuid(id)?;
    require_uuid(project_id)?;
    for value in [turn_id, conversation_id, worktree_id]
        .into_iter()
        .flatten()
    {
        require_uuid(value)?;
    }
    Ok(())
}

fn require_uuid(value: &str) -> Result<()> {
    Uuid::parse_str(value)
        .map(|_| ())
        .map_err(|_| StorageError::InvalidInput("Invalid workspace ID."))
}

fn require_bounded_text(value: &str, maximum: usize, message: &'static str) -> Result<()> {
    if value.is_empty() || value.encode_utf16().count() > maximum {
        Err(StorageError::InvalidInput(message))
    } else {
        Ok(())
    }
}

fn require_safe_count(value: u64) -> Result<()> {
    if value > MAX_SAFE_INTEGER {
        Err(StorageError::InvalidInput(
            "Checkpoint counts must be safe integers.",
        ))
    } else {
        Ok(())
    }
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}
