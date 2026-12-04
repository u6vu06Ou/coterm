use std::collections::{HashMap, HashSet};

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    Attachment, ClaudeModel, Conversation, ConversationSummary, CreateConversationInput,
    CreateProjectInput, EventType, HandoffPacket, NormalizedEvent, Project, ProjectHistorySession,
    ProjectHistorySource, ProviderSession, ProviderSessionStatus,
};
use rusqlite::{Connection, OptionalExtension, Params, Row, params, params_from_iter};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::search_index::SearchIndexCoordinator;
use crate::{AppDatabase, Result, StorageError};

#[cfg(test)]
mod council_persistence;

const PROJECT_NOT_FOUND: &str = "Project not found.";
const CONVERSATION_NOT_FOUND: &str = "Conversation not found.";
const SESSION_NOT_FOUND: &str = "Provider session not found.";
const STALE_PROJECT_ORDER: &str = "Project order is stale; refresh and try again.";
const INVALID_ATTACHMENTS: &str = "Attachment selection is invalid.";

/// Input accepted by `appendEvent`; persistence owns identity, time, and sequence.
#[derive(Clone, Debug, PartialEq)]
pub struct AppendEventInput {
    pub conversation_id: String,
    pub turn_id: String,
    pub provider_session_id: Option<String>,
    pub turn_group_id: Option<String>,
    pub event_type: EventType,
    pub summary: String,
    pub payload: Map<String, Value>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProviderSessionPatch {
    /// `None` and `Some(None)` both preserve the old native ID, matching `??` in TS.
    pub native_session_id: Option<Option<String>>,
    pub status: Option<ProviderSessionStatus>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnCompletionStatus {
    Completed,
    Failed,
    Cancelled,
}

impl TurnCompletionStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnGroupStatus {
    Queued,
    Querying,
    Reviewing,
    Synthesizing,
    Completed,
    Degraded,
    Cancelled,
    Failed,
}

impl TurnGroupStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Querying => "querying",
            Self::Reviewing => "reviewing",
            Self::Synthesizing => "synthesizing",
            Self::Completed => "completed",
            Self::Degraded => "degraded",
            Self::Cancelled => "cancelled",
            Self::Failed => "failed",
        }
    }

    fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Degraded | Self::Cancelled | Self::Failed
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnGroupMemberStatus {
    Queued,
    Running,
    Completed,
    Failed,
    Cancelled,
}

impl TurnGroupMemberStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// `None` preserves a nullable field; `Some(None)` explicitly clears it.
#[derive(Clone, Debug, PartialEq)]
pub struct TurnGroupMemberPatch {
    pub status: TurnGroupMemberStatus,
    pub answer: Option<Option<String>>,
    pub score: Option<Option<f64>>,
    pub elapsed_ms: Option<Option<i64>>,
}

impl TurnGroupMemberPatch {
    pub const fn new(status: TurnGroupMemberStatus) -> Self {
        Self {
            status,
            answer: None,
            score: None,
            elapsed_ms: None,
        }
    }
}

/// CRUD gateway for the canonical SQLite workspace ledger.
///
/// IDs use Node-compatible UUID text and timestamps use JavaScript-compatible
/// UTC ISO-8601 milliseconds. Blocking operations are serialized by the runtime
/// that owns this synchronous connection.
pub struct Repository {
    database: AppDatabase,
    pub(crate) search_index: SearchIndexCoordinator,
    pub(crate) appends_since_overflow_check: u32,
}

impl Repository {
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Ok(Self::from_database(AppDatabase::open(path)?))
    }

    pub fn open_in_memory() -> Result<Self> {
        Ok(Self::from_database(AppDatabase::open_in_memory()?))
    }

    pub fn from_database(database: AppDatabase) -> Self {
        let search_index = SearchIndexCoordinator::new(database.path());
        Self {
            database,
            search_index,
            appends_since_overflow_check: 0,
        }
    }

    pub fn database(&self) -> &AppDatabase {
        &self.database
    }

    /// Shutdown flush: checkpoint and truncate the WAL after all writers stopped.
    pub fn checkpoint_wal(&self) -> Result<()> {
        self.database.checkpoint_wal()
    }

    /// Create a consistent snapshot through the same connection owned by this repository.
    pub async fn backup(&self, destination: impl AsRef<std::path::Path>) -> Result<()> {
        self.database.backup(destination).await
    }

    /// Replace this repository's ledger after validation, retaining rollback recovery data.
    pub async fn restore(&mut self, source: impl AsRef<std::path::Path>) -> Result<()> {
        self.database_mut().restore(source).await
    }

    pub(crate) fn database_mut(&mut self) -> &mut AppDatabase {
        &mut self.database
    }

    pub fn create_project(&mut self, input: CreateProjectInput) -> Result<Project> {
        validate_project_fields(&input.name, &input.workspace_path)?;
        let result = self.database.transaction(|transaction| {
            let minimum = transaction.query_row(
                "SELECT MIN(COALESCE(project_order, 0)) FROM projects
                 WHERE archived = 0 AND pinned = 0",
                [],
                |row| row.get::<_, Option<i64>>(0),
            )?;
            let timestamp = now();
            let project = Project {
                id: new_id(),
                name: input.name,
                workspace_path: input.workspace_path,
                pinned: false,
                order: minimum.map_or(0, |order| order - 1),
                archived: false,
                created_at: timestamp.clone(),
                updated_at: timestamp,
            };
            transaction.execute(
                "INSERT INTO projects(
                    id, name, workspace_path, pinned, archived, project_order, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, 0, 0, ?4, ?5, ?6)",
                params![
                    project.id,
                    project.name,
                    project.workspace_path,
                    project.order,
                    project.created_at,
                    project.updated_at,
                ],
            )?;
            Ok(project)
        });
        self.indexed_mutation(result)
    }

    pub fn list_projects(&self) -> Result<Vec<Project>> {
        query_all(
            self.database.connection(),
            "SELECT * FROM projects WHERE archived = 0
             ORDER BY pinned DESC, COALESCE(project_order, 0) ASC, id ASC",
            [],
            project_from_row,
        )
    }

    pub fn list_archived_projects(&self) -> Result<Vec<Project>> {
        query_all(
            self.database.connection(),
            "SELECT * FROM projects WHERE archived = 1 ORDER BY updated_at DESC",
            [],
            project_from_row,
        )
    }

    pub fn get_project(&self, id: &str) -> Result<Option<Project>> {
        query_one(
            self.database.connection(),
            "SELECT * FROM projects WHERE id = ?1",
            [id],
            project_from_row,
        )
    }

    pub fn rename_project(&mut self, id: &str, name: &str) -> Result<Project> {
        validate_name(name, 120, "Project name is invalid.")?;
        self.database.connection().execute(
            "UPDATE projects SET name = ?1, updated_at = ?2 WHERE id = ?3",
            params![name, now(), id],
        )?;
        let result = self.require_project(id);
        self.indexed_mutation(result)
    }

    pub fn set_project_pinned(&mut self, id: &str, pinned: bool) -> Result<Project> {
        self.database.connection().execute(
            "UPDATE projects SET pinned = ?1, updated_at = ?2 WHERE id = ?3",
            params![pinned, now(), id],
        )?;
        let result = self.require_project(id);
        self.indexed_mutation(result)
    }

    pub fn set_project_archived(&mut self, id: &str, archived: bool) -> Result<Project> {
        self.database.connection().execute(
            "UPDATE projects SET archived = ?1, updated_at = ?2 WHERE id = ?3",
            params![archived, now(), id],
        )?;
        let result = self.require_project(id);
        self.indexed_mutation(result)
    }

    pub fn reorder_projects(&mut self, ids: &[String]) -> Result<Vec<Project>> {
        self.database.transaction(|transaction| {
            let current = query_all(
                transaction,
                "SELECT id FROM projects WHERE archived = 0
                 ORDER BY pinned DESC, COALESCE(project_order, 0) ASC, id ASC",
                [],
                string_from_first_column,
            )?;
            let supplied = ids.iter().collect::<HashSet<_>>();
            let expected = current.iter().collect::<HashSet<_>>();
            if ids.len() != current.len() || supplied.len() != ids.len() || supplied != expected {
                return Err(StorageError::InvalidInput(STALE_PROJECT_ORDER));
            }
            for (order, id) in ids.iter().enumerate() {
                transaction.execute(
                    "UPDATE projects SET project_order = ?1 WHERE id = ?2",
                    params![order as i64, id],
                )?;
            }
            query_all(
                transaction,
                "SELECT * FROM projects WHERE archived = 0
                 ORDER BY pinned DESC, COALESCE(project_order, 0) ASC, id ASC",
                [],
                project_from_row,
            )
        })
    }

    pub fn bump_project_to_top(&mut self, id: &str) -> Result<Option<Vec<String>>> {
        self.database.transaction(|transaction| {
            let project = query_one(
                transaction,
                "SELECT * FROM projects WHERE id = ?1",
                [id],
                project_from_row,
            )?;
            let Some(project) = project.filter(|project| !project.archived) else {
                return Ok(None);
            };
            let head = query_one(
                transaction,
                "SELECT id FROM projects WHERE archived = 0 AND pinned = ?1
                 ORDER BY COALESCE(project_order, 0) ASC, id ASC LIMIT 1",
                [project.pinned],
                string_from_first_column,
            )?;
            if head.as_deref() == Some(id) {
                return Ok(None);
            }
            let minimum = transaction
                .query_row(
                    "SELECT MIN(COALESCE(project_order, 0)) FROM projects
                     WHERE archived = 0 AND pinned = ?1",
                    [project.pinned],
                    |row| row.get::<_, Option<i64>>(0),
                )?
                .unwrap_or(0);
            transaction.execute(
                "UPDATE projects SET project_order = ?1
                 WHERE id = ?2 AND archived = 0 AND pinned = ?3",
                params![minimum - 1, id, project.pinned],
            )?;
            Ok(Some(query_all(
                transaction,
                "SELECT id FROM projects WHERE archived = 0
                 ORDER BY pinned DESC, COALESCE(project_order, 0) ASC, id ASC",
                [],
                string_from_first_column,
            )?))
        })
    }

    pub fn delete_project(&mut self, id: &str) -> Result<()> {
        let result = self.database.transaction(|transaction| {
            let child_conversations =
                "conversation_id IN (SELECT id FROM conversations WHERE project_id = ?1)";
            delete_turn_group_data(transaction, child_conversations, id)?;
            delete_conversation_children(transaction, child_conversations, id)?;
            transaction.execute("DELETE FROM conversations WHERE project_id = ?1", [id])?;
            for sql in [
                "DELETE FROM terminal_events WHERE project_id = ?1",
                "DELETE FROM terminal_panes WHERE project_id = ?1",
                "DELETE FROM terminal_workspaces WHERE project_id = ?1",
                // Project-owned AgentApi history uses RESTRICT rather than an
                // implicit cascade. Remove it explicitly; steps cascade from
                // each workflow, and subsequent worktree/project deletes stay valid.
                "DELETE FROM agentapi_workflows WHERE project_id = ?1",
                "DELETE FROM worktrees WHERE project_id = ?1",
                "DELETE FROM checkpoint_restores WHERE project_id = ?1",
                "DELETE FROM checkpoints WHERE project_id = ?1",
                "DELETE FROM projects WHERE id = ?1",
            ] {
                transaction.execute(sql, [id])?;
            }
            Ok(())
        });
        self.indexed_mutation(result)
    }

    fn indexed_mutation<T>(&self, result: Result<T>) -> Result<T> {
        if result.is_ok() {
            self.mark_search_index_dirty();
        }
        result
    }

    fn require_project(&self, id: &str) -> Result<Project> {
        self.get_project(id)?
            .ok_or(StorageError::NotFound(PROJECT_NOT_FOUND))
    }

    pub fn list_conversations(&self, project_id: Option<&str>) -> Result<Vec<Conversation>> {
        if let Some(project_id) = project_id {
            query_all(
                self.database.connection(),
                "SELECT c.* FROM conversations c JOIN projects p ON p.id = c.project_id
                 WHERE c.project_id = ?1 AND c.archived = 0 AND p.archived = 0
                 ORDER BY c.updated_at DESC",
                [project_id],
                conversation_from_row,
            )
        } else {
            query_all(
                self.database.connection(),
                "SELECT c.* FROM conversations c JOIN projects p ON p.id = c.project_id
                 WHERE c.archived = 0 AND p.archived = 0 ORDER BY c.updated_at DESC",
                [],
                conversation_from_row,
            )
        }
    }

    pub fn list_archived_conversations(&self) -> Result<Vec<Conversation>> {
        query_all(
            self.database.connection(),
            "SELECT c.* FROM conversations c JOIN projects p ON p.id = c.project_id
             WHERE c.archived = 1 OR p.archived = 1 ORDER BY c.updated_at DESC",
            [],
            conversation_from_row,
        )
    }

    pub fn get_conversation(&self, id: &str) -> Result<Option<Conversation>> {
        query_one(
            self.database.connection(),
            "SELECT * FROM conversations WHERE id = ?1",
            [id],
            conversation_from_row,
        )
    }

    pub fn create_conversation(&mut self, input: CreateConversationInput) -> Result<Conversation> {
        let conversation = new_conversation(
            &new_id(),
            &input.project_id,
            &input.name,
            &input.provider,
            ClaudeModel::Default,
            None,
            now(),
        )?;
        insert_conversation(self.database.connection(), &conversation)?;
        self.indexed_mutation(Ok(conversation))
    }

    pub fn create_continuation_conversation(
        &mut self,
        source_id: &str,
        target_provider: &str,
    ) -> Result<Conversation> {
        let result = self.database.transaction(|transaction| {
            let source = query_one(
                transaction,
                "SELECT * FROM conversations WHERE id = ?1",
                [source_id],
                conversation_from_row,
            )?
            .ok_or(StorageError::NotFound(CONVERSATION_NOT_FOUND))?;
            let conversation = new_conversation(
                &new_id(),
                &source.project_id,
                &source.name,
                target_provider,
                source.claude_model,
                Some(source.id.clone()),
                now(),
            )?;
            insert_conversation(transaction, &conversation)?;
            Ok(conversation)
        });
        self.indexed_mutation(result)
    }

    pub fn rename_conversation(&mut self, id: &str, name: &str) -> Result<Conversation> {
        validate_name(name, 160, "Conversation name is invalid.")?;
        self.database.connection().execute(
            "UPDATE conversations SET name = ?1, updated_at = ?2 WHERE id = ?3",
            params![name, now(), id],
        )?;
        let result = self.require_conversation(id);
        self.indexed_mutation(result)
    }

    pub fn set_conversation_claude_model(
        &mut self,
        id: &str,
        model: ClaudeModel,
    ) -> Result<Conversation> {
        self.database.connection().execute(
            "UPDATE conversations SET claude_model = ?1, updated_at = ?2 WHERE id = ?3",
            params![enum_string(&model)?, now(), id],
        )?;
        self.require_conversation(id)
    }

    pub fn save_conversation_summary(
        &mut self,
        id: &str,
        name: &str,
        summary: &ConversationSummary,
    ) -> Result<Conversation> {
        validate_name(name, 160, "Conversation name is invalid.")?;
        validate_summary(summary)?;
        // This is deliberately the summary timestamp, not the write time.
        self.database.connection().execute(
            "UPDATE conversations SET name = ?1, summary_json = ?2, updated_at = ?3 WHERE id = ?4",
            params![
                name,
                serde_json::to_string(summary)?,
                summary.updated_at,
                id
            ],
        )?;
        let result = self.require_conversation(id);
        self.indexed_mutation(result)
    }

    pub fn set_conversation_archived(&mut self, id: &str, archived: bool) -> Result<Conversation> {
        self.database.connection().execute(
            "UPDATE conversations SET archived = ?1, updated_at = ?2 WHERE id = ?3",
            params![archived, now(), id],
        )?;
        let result = self.require_conversation(id);
        self.indexed_mutation(result)
    }

    fn require_conversation(&self, id: &str) -> Result<Conversation> {
        self.get_conversation(id)?
            .ok_or(StorageError::NotFound(CONVERSATION_NOT_FOUND))
    }

    pub fn set_active_provider(&mut self, conversation_id: &str, profile_id: &str) -> Result<()> {
        self.database.connection().execute(
            "UPDATE conversations SET active_provider = ?1, updated_at = ?2 WHERE id = ?3",
            params![profile_id, now(), conversation_id],
        )?;
        Ok(())
    }

    pub fn get_or_create_provider_session(
        &mut self,
        conversation_id: &str,
        profile_id: &str,
    ) -> Result<ProviderSession> {
        self.database.transaction(|transaction| {
            let existing = query_one(
                transaction,
                "SELECT * FROM provider_sessions
                 WHERE conversation_id = ?1 AND profile_id = ?2",
                params![conversation_id, profile_id],
                provider_session_from_row,
            )?;
            if let Some(existing) = existing {
                return Ok(existing);
            }
            let timestamp = now();
            let session = ProviderSession {
                id: new_id(),
                conversation_id: conversation_id.to_owned(),
                profile_id: profile_id.to_owned(),
                native_session_id: None,
                status: ProviderSessionStatus::Idle,
                created_at: timestamp.clone(),
                updated_at: timestamp,
            };
            transaction.execute(
                "INSERT INTO provider_sessions(
                    id, conversation_id, profile_id, native_session_id, status, created_at, updated_at
                 ) VALUES (?1, ?2, ?3, NULL, 'idle', ?4, ?5)",
                params![
                    session.id,
                    session.conversation_id,
                    session.profile_id,
                    session.created_at,
                    session.updated_at,
                ],
            )?;
            Ok(session)
        })
    }

    pub fn find_provider_session(
        &self,
        conversation_id: &str,
        profile_id: &str,
    ) -> Result<Option<ProviderSession>> {
        query_one(
            self.database.connection(),
            "SELECT * FROM provider_sessions WHERE conversation_id = ?1 AND profile_id = ?2",
            params![conversation_id, profile_id],
            provider_session_from_row,
        )
    }

    pub fn find_conversation_by_native_session(
        &self,
        profile_id: &str,
        native_session_id: &str,
    ) -> Result<Option<Conversation>> {
        query_one(
            self.database.connection(),
            "SELECT c.* FROM conversations c
             JOIN provider_sessions s ON s.conversation_id = c.id
             WHERE s.profile_id = ?1 AND s.native_session_id = ?2 LIMIT 1",
            params![profile_id, native_session_id],
            conversation_from_row,
        )
    }

    pub fn update_provider_session(
        &mut self,
        id: &str,
        updates: ProviderSessionPatch,
    ) -> Result<()> {
        self.database.transaction(|transaction| {
            let current = query_one(
                transaction,
                "SELECT * FROM provider_sessions WHERE id = ?1",
                [id],
                provider_session_from_row,
            )?
            .ok_or(StorageError::NotFound(SESSION_NOT_FOUND))?;
            let native_session_id = updates
                .native_session_id
                .flatten()
                .or(current.native_session_id);
            let status = updates.status.unwrap_or(current.status);
            transaction.execute(
                "UPDATE provider_sessions
                 SET native_session_id = ?1, status = ?2, updated_at = ?3 WHERE id = ?4",
                params![native_session_id, enum_string(&status)?, now(), id],
            )?;
            Ok(())
        })
    }

    pub fn list_project_sessions(&self, project_id: &str) -> Result<Vec<ProjectHistorySession>> {
        query_all(
            self.database.connection(),
            "SELECT s.*, c.project_id, c.name AS conversation_name,
                    c.updated_at AS conversation_updated_at, c.summary_json
             FROM provider_sessions s
             JOIN conversations c ON c.id = s.conversation_id
             JOIN projects p ON p.id = c.project_id
             WHERE c.project_id = ?1 AND c.archived = 0 AND p.archived = 0
             ORDER BY c.updated_at DESC, s.updated_at DESC",
            [project_id],
            project_history_session_from_row,
        )
    }

    pub fn delete_conversation(&mut self, id: &str) -> Result<Vec<String>> {
        let paths = query_all(
            self.database.connection(),
            "SELECT local_path FROM attachments WHERE conversation_id = ?1",
            [id],
            string_from_first_column,
        )?;
        self.database.transaction(|transaction| {
            delete_conversation_cascade(transaction, "conversation_id = ?1", id)?;
            transaction.execute("DELETE FROM conversations WHERE id = ?1", [id])?;
            Ok(())
        })?;
        self.mark_search_index_dirty();
        Ok(paths)
    }

    pub fn start_turn(
        &mut self,
        conversation_id: &str,
        provider_session_id: Option<&str>,
        turn_group_id: Option<&str>,
    ) -> Result<String> {
        let id = new_id();
        self.database.connection().execute(
            "INSERT INTO turns(
                id, conversation_id, provider_session_id, turn_group_id, status, started_at
             ) VALUES (?1, ?2, ?3, ?4, 'running', ?5)",
            params![
                id,
                conversation_id,
                provider_session_id,
                turn_group_id,
                now()
            ],
        )?;
        Ok(id)
    }

    pub fn complete_turn(&mut self, id: &str, status: TurnCompletionStatus) -> Result<()> {
        self.database.connection().execute(
            "UPDATE turns SET status = ?1, completed_at = ?2 WHERE id = ?3",
            params![status.as_str(), now(), id],
        )?;
        Ok(())
    }

    pub fn create_turn_group(&mut self, conversation_id: &str, chairman: &str) -> Result<String> {
        let id = new_id();
        self.database.transaction(|transaction| {
            transaction.execute(
                "INSERT INTO turn_groups(id, conversation_id, type, status, chairman, created_at)
                 VALUES (?1, ?2, 'council', 'queued', ?3, ?4)",
                params![id, conversation_id, chairman, now()],
            )?;
            Ok(())
        })?;
        Ok(id)
    }

    pub fn update_turn_group(&mut self, id: &str, status: TurnGroupStatus) -> Result<()> {
        self.database.transaction(|transaction| {
            transaction.execute(
                "UPDATE turn_groups SET status = ?1, completed_at = ?2 WHERE id = ?3",
                params![status.as_str(), status.is_terminal().then(now), id],
            )?;
            Ok(())
        })
    }

    pub fn create_turn_group_member(
        &mut self,
        turn_group_id: &str,
        profile_id: &str,
        anonymous_label: &str,
    ) -> Result<String> {
        let id = new_id();
        self.database.transaction(|transaction| {
            transaction.execute(
                "INSERT INTO turn_group_members(
                    id, turn_group_id, profile_id, anonymous_label, status
                 ) VALUES (?1, ?2, ?3, ?4, 'queued')",
                params![id, turn_group_id, profile_id, anonymous_label],
            )?;
            Ok(())
        })?;
        Ok(id)
    }

    pub fn update_turn_group_member(
        &mut self,
        id: &str,
        updates: TurnGroupMemberPatch,
    ) -> Result<()> {
        self.database.transaction(|transaction| {
            let current = query_one(
                transaction,
                "SELECT answer, score, elapsed_ms FROM turn_group_members WHERE id = ?1",
                [id],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>("answer")?,
                        row.get::<_, Option<f64>>("score")?,
                        row.get::<_, Option<i64>>("elapsed_ms")?,
                    ))
                },
            )?
            .ok_or(StorageError::NotFound("Council member not found."))?;
            let answer = updates.answer.unwrap_or(current.0);
            let score = updates.score.unwrap_or(current.1);
            let elapsed_ms = updates.elapsed_ms.unwrap_or(current.2);
            transaction.execute(
                "UPDATE turn_group_members
                 SET status = ?1, answer = ?2, score = ?3, elapsed_ms = ?4 WHERE id = ?5",
                params![updates.status.as_str(), answer, score, elapsed_ms, id],
            )?;
            Ok(())
        })
    }

    pub fn add_peer_review(
        &mut self,
        turn_group_id: &str,
        reviewer_profile_id: &str,
        rankings_json: &str,
    ) -> Result<()> {
        self.database.transaction(|transaction| {
            transaction.execute(
                "INSERT INTO peer_reviews(
                    id, turn_group_id, reviewer_profile_id, rankings_json, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![
                    new_id(),
                    turn_group_id,
                    reviewer_profile_id,
                    rankings_json,
                    now()
                ],
            )?;
            Ok(())
        })
    }

    pub fn add_chairman_synthesis(
        &mut self,
        turn_group_id: &str,
        chairman_profile_id: &str,
        content: &str,
    ) -> Result<()> {
        self.database.transaction(|transaction| {
            transaction.execute(
                "INSERT INTO chairman_syntheses(
                    id, turn_group_id, chairman_profile_id, content, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![new_id(), turn_group_id, chairman_profile_id, content, now()],
            )?;
            Ok(())
        })
    }

    pub fn append_event(&mut self, input: AppendEventInput) -> Result<NormalizedEvent> {
        let result = self.database.transaction(|transaction| {
            let next_sequence = transaction.query_row(
                "SELECT COALESCE(MAX(sequence), -1) + 1 FROM events WHERE conversation_id = ?1",
                [&input.conversation_id],
                |row| row.get::<_, i64>(0),
            )?;
            let event = NormalizedEvent {
                id: new_id(),
                conversation_id: input.conversation_id,
                turn_id: input.turn_id,
                provider_session_id: input.provider_session_id,
                turn_group_id: input.turn_group_id,
                event_type: input.event_type,
                created_at: now(),
                sequence: u64::try_from(next_sequence)
                    .map_err(|_| StorageError::InvalidInput("Event sequence is invalid."))?,
                summary: input.summary,
                payload: input.payload,
            };
            transaction.execute(
                "INSERT INTO events(
                    id, conversation_id, turn_id, provider_session_id, turn_group_id,
                    type, created_at, sequence, summary, payload_json
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    event.id,
                    event.conversation_id,
                    event.turn_id,
                    event.provider_session_id,
                    event.turn_group_id,
                    enum_string(&event.event_type)?,
                    event.created_at,
                    event.sequence,
                    event.summary,
                    Value::Object(event.payload.clone()).to_string(),
                ],
            )?;
            transaction.execute(
                "UPDATE conversations SET updated_at = ?1 WHERE id = ?2",
                params![event.created_at, event.conversation_id],
            )?;
            transaction.execute(
                "UPDATE projects SET updated_at = ?1
                 WHERE id = (SELECT project_id FROM conversations WHERE id = ?2)",
                params![event.created_at, event.conversation_id],
            )?;
            Ok(event)
        });
        self.indexed_mutation(result)
    }

    pub fn list_events(&self, conversation_id: &str, limit: u32) -> Result<Vec<NormalizedEvent>> {
        query_all(
            self.database.connection(),
            "SELECT * FROM events WHERE conversation_id = ?1
             ORDER BY sequence ASC LIMIT ?2",
            params![conversation_id, limit],
            event_from_row,
        )
    }

    pub fn get_settings(
        &self,
        default: Value,
        normalize: impl Fn(Value) -> Result<Value>,
    ) -> Result<Value> {
        read_settings(self.database.connection(), &default, &normalize)
    }

    pub fn set_settings(
        &mut self,
        settings: Value,
        normalize: impl Fn(Value) -> Result<Value>,
    ) -> Result<Value> {
        let normalized = normalize(settings)?;
        self.database.connection().execute(
            "INSERT INTO settings(key, value_json, updated_at) VALUES ('app', ?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json,
                                          updated_at = excluded.updated_at",
            params![normalized.to_string(), now()],
        )?;
        self.apply_search_index_enabled(search_enabled(&normalized));
        Ok(normalized)
    }

    /// Deep-merge field-by-field, replacing arrays and `customProfiles` wholesale.
    /// Read, merge, full validation/normalization, and write share one immediate
    /// transaction. A validation error therefore leaves persisted bytes untouched.
    pub fn update_settings(
        &mut self,
        patch: &Map<String, Value>,
        default: Value,
        normalize: impl Fn(Value) -> Result<Value>,
    ) -> Result<Value> {
        let normalized = self.database.transaction(|transaction| {
            let current = read_settings(transaction, &default, &normalize)?;
            let current = match current {
                Value::Object(object) => object,
                _ => Map::new(),
            };
            let merged = merge_settings_object(current, patch, true);
            let normalized = normalize(Value::Object(merged))?;
            transaction.execute(
                "INSERT INTO settings(key, value_json, updated_at) VALUES ('app', ?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json,
                                              updated_at = excluded.updated_at",
                params![normalized.to_string(), now()],
            )?;
            Ok(normalized)
        })?;
        self.apply_search_index_enabled(search_enabled(&normalized));
        Ok(normalized)
    }

    pub fn add_attachment(
        &mut self,
        conversation_id: &str,
        name: &str,
        mime_type: &str,
        local_path: &str,
        size: i64,
    ) -> Result<Attachment> {
        if size < 0 {
            return Err(StorageError::InvalidInput("Attachment size is invalid."));
        }
        let attachment = Attachment {
            id: new_id(),
            conversation_id: conversation_id.to_owned(),
            name: name.to_owned(),
            mime_type: mime_type.to_owned(),
            local_path: local_path.to_owned(),
            size,
            created_at: now(),
        };
        self.database.connection().execute(
            "INSERT INTO attachments(
                id, conversation_id, name, mime_type, local_path, size, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                attachment.id,
                attachment.conversation_id,
                attachment.name,
                attachment.mime_type,
                attachment.local_path,
                attachment.size,
                attachment.created_at,
            ],
        )?;
        self.indexed_mutation(Ok(attachment))
    }

    pub fn list_attachments(&self, conversation_id: &str) -> Result<Vec<Attachment>> {
        query_all(
            self.database.connection(),
            "SELECT * FROM attachments WHERE conversation_id = ?1 ORDER BY created_at ASC",
            [conversation_id],
            attachment_from_row,
        )
    }

    /// Persist a validated cross-provider packet and invalidate the shared
    /// search index only after the handoff transaction commits.
    pub fn add_handoff(
        &mut self,
        conversation_id: &str,
        source_profile: &str,
        target_profile: &str,
        packet: &HandoffPacket,
    ) -> Result<()> {
        let packet_json = serde_json::to_string(packet)?;
        let result = self.database.transaction(|transaction| {
            transaction.execute(
                "INSERT INTO handoffs(
                    id, conversation_id, source_profile, target_profile, packet_json, created_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    new_id(),
                    conversation_id,
                    source_profile,
                    target_profile,
                    packet_json,
                    now()
                ],
            )?;
            Ok(())
        });
        self.indexed_mutation(result)
    }

    pub fn delete_attachment(&mut self, id: &str) -> Result<Option<String>> {
        let path = query_one(
            self.database.connection(),
            "SELECT local_path FROM attachments WHERE id = ?1",
            [id],
            string_from_first_column,
        )?;
        if path.is_some() {
            self.database
                .connection()
                .execute("DELETE FROM attachments WHERE id = ?1", [id])?;
        }
        self.mark_search_index_dirty();
        Ok(path)
    }

    pub fn get_attachment_paths(
        &self,
        conversation_id: &str,
        attachment_ids: &[String],
    ) -> Result<Vec<String>> {
        if attachment_ids.is_empty() {
            return Ok(Vec::new());
        }
        if attachment_ids.iter().collect::<HashSet<_>>().len() != attachment_ids.len() {
            return Err(StorageError::InvalidInput(INVALID_ATTACHMENTS));
        }
        let placeholders = (2..attachment_ids.len() + 2)
            .map(|index| format!("?{index}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut values: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(conversation_id.to_owned())];
        values.extend(
            attachment_ids
                .iter()
                .map(|id| Box::new(id.clone()) as Box<dyn rusqlite::ToSql>),
        );
        let rows = self.database.connection().prepare(&format!(
            "SELECT id, local_path FROM attachments
             WHERE conversation_id = ?1 AND id IN ({placeholders})"
        ))?;
        let mut rows = rows;
        let paths = rows
            .query_map(params_from_iter(values), |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        attachment_ids
            .iter()
            .map(|id| {
                paths
                    .get(id)
                    .cloned()
                    .ok_or(StorageError::InvalidInput(INVALID_ATTACHMENTS))
            })
            .collect()
    }
}

impl Drop for Repository {
    fn drop(&mut self) {
        // Finish native sidecar I/O before dropping the canonical connection.
        self.search_index.close();
    }
}

fn new_id() -> String {
    Uuid::new_v4().to_string()
}

fn now() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn new_conversation(
    id: &str,
    project_id: &str,
    name: &str,
    provider: &str,
    claude_model: ClaudeModel,
    lineage: Option<String>,
    timestamp: String,
) -> Result<Conversation> {
    validate_name(name, 160, "Conversation name is invalid.")?;
    Ok(Conversation {
        id: id.to_owned(),
        project_id: project_id.to_owned(),
        name: name.to_owned(),
        active_provider: provider.to_owned(),
        primary_provider: provider.to_owned(),
        claude_model,
        continued_from_conversation_id: lineage.clone(),
        handoff_source_conversation_id: lineage,
        archived: false,
        summary: None,
        created_at: timestamp.clone(),
        updated_at: timestamp,
    })
}

fn insert_conversation(connection: &Connection, conversation: &Conversation) -> Result<()> {
    connection.execute(
        "INSERT INTO conversations(
            id, project_id, name, active_provider, primary_provider, claude_model,
            continued_from_conversation_id, handoff_source_conversation_id,
            archived, created_at, updated_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 0, ?9, ?10)",
        params![
            conversation.id,
            conversation.project_id,
            conversation.name,
            conversation.active_provider,
            conversation.primary_provider,
            enum_string(&conversation.claude_model)?,
            conversation.continued_from_conversation_id,
            conversation.handoff_source_conversation_id,
            conversation.created_at,
            conversation.updated_at,
        ],
    )?;
    Ok(())
}

fn delete_conversation_cascade(
    connection: &Connection,
    conversation_predicate: &str,
    id: &str,
) -> Result<()> {
    delete_turn_group_data(connection, conversation_predicate, id)?;
    delete_conversation_children(connection, conversation_predicate, id)
}

fn delete_turn_group_data(
    connection: &Connection,
    conversation_predicate: &str,
    id: &str,
) -> Result<()> {
    let group_ids =
        format!("turn_group_id IN (SELECT id FROM turn_groups WHERE {conversation_predicate})");
    for table in ["turn_group_members", "peer_reviews", "chairman_syntheses"] {
        connection.execute(&format!("DELETE FROM {table} WHERE {group_ids}"), [id])?;
    }
    connection.execute(
        &format!("DELETE FROM turn_groups WHERE {conversation_predicate}"),
        [id],
    )?;
    Ok(())
}

fn delete_conversation_children(
    connection: &Connection,
    conversation_predicate: &str,
    id: &str,
) -> Result<()> {
    for table in [
        "handoffs",
        "attachments",
        "events",
        "turns",
        "provider_sessions",
    ] {
        connection.execute(
            &format!("DELETE FROM {table} WHERE {conversation_predicate}"),
            [id],
        )?;
    }
    Ok(())
}

fn search_enabled(settings: &Value) -> bool {
    settings
        .get("searchIndexEnabled")
        .and_then(Value::as_bool)
        .unwrap_or(true)
}

fn read_settings(
    connection: &Connection,
    default: &Value,
    normalize: &impl Fn(Value) -> Result<Value>,
) -> Result<Value> {
    let raw = connection
        .query_row(
            "SELECT value_json FROM settings WHERE key = 'app'",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(default.clone());
    };
    let Ok(value) = serde_json::from_str(&raw) else {
        return Ok(default.clone());
    };
    Ok(normalize(value).unwrap_or_else(|_| default.clone()))
}

fn merge_settings_object(
    mut base: Map<String, Value>,
    patch: &Map<String, Value>,
    root: bool,
) -> Map<String, Value> {
    for (key, value) in patch {
        let replace = root && key == "customProfiles";
        if !replace
            && let (Some(Value::Object(base_child)), Value::Object(patch_child)) =
                (base.get_mut(key), value)
        {
            *base_child = merge_settings_object(base_child.clone(), patch_child, false);
            continue;
        }
        base.insert(key.clone(), value.clone());
    }
    base
}

fn validate_project_fields(name: &str, workspace_path: &str) -> Result<()> {
    validate_name(name, 120, "Project name is invalid.")?;
    if workspace_path.is_empty() {
        return Err(StorageError::InvalidInput(
            "Project workspace path is invalid.",
        ));
    }
    Ok(())
}

fn validate_name(name: &str, maximum: usize, message: &'static str) -> Result<()> {
    if name.is_empty() || name.encode_utf16().count() > maximum {
        Err(StorageError::InvalidInput(message))
    } else {
        Ok(())
    }
}

fn validate_summary(summary: &ConversationSummary) -> Result<()> {
    if summary.brief.is_empty()
        || summary.long_term_goal.is_empty()
        || summary.recent_summary.is_empty()
        || chrono::DateTime::parse_from_rfc3339(&summary.updated_at).is_err()
        || !summary.updated_at.ends_with('Z')
    {
        Err(StorageError::InvalidInput(
            "Conversation summary is invalid.",
        ))
    } else {
        Ok(())
    }
}

fn enum_string(value: &impl Serialize) -> Result<String> {
    serde_json::to_value(value)?
        .as_str()
        .map(str::to_owned)
        .ok_or(StorageError::InvalidInput("Enum serialization is invalid."))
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

fn string_from_first_column(row: &Row<'_>) -> rusqlite::Result<String> {
    row.get(0)
}

fn project_from_row(row: &Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: row.get("id")?,
        name: row.get("name")?,
        workspace_path: row.get("workspace_path")?,
        pinned: row.get("pinned")?,
        order: row.get("project_order")?,
        archived: row.get("archived")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn conversation_from_row(row: &Row<'_>) -> rusqlite::Result<Conversation> {
    let active_provider = row.get::<_, String>("active_provider")?;
    let summary = row
        .get::<_, Option<String>>("summary_json")?
        .and_then(|json| serde_json::from_str(&json).ok());
    Ok(Conversation {
        id: row.get("id")?,
        project_id: row.get("project_id")?,
        name: row.get("name")?,
        primary_provider: row
            .get::<_, Option<String>>("primary_provider")?
            .unwrap_or_else(|| active_provider.clone()),
        active_provider,
        claude_model: json_text(row.get("claude_model")?, "claude_model")?,
        continued_from_conversation_id: row.get("continued_from_conversation_id")?,
        handoff_source_conversation_id: row.get("handoff_source_conversation_id")?,
        archived: row.get("archived")?,
        summary,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn provider_session_from_row(row: &Row<'_>) -> rusqlite::Result<ProviderSession> {
    Ok(ProviderSession {
        id: row.get("id")?,
        conversation_id: row.get("conversation_id")?,
        profile_id: row.get("profile_id")?,
        native_session_id: row.get("native_session_id")?,
        status: json_text(row.get("status")?, "status")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
    })
}

fn project_history_session_from_row(row: &Row<'_>) -> rusqlite::Result<ProjectHistorySession> {
    let session = provider_session_from_row(row)?;
    Ok(ProjectHistorySession {
        source: ProjectHistorySource::Coterm,
        provider_session_id: Some(session.id),
        conversation_id: Some(session.conversation_id),
        project_id: row.get("project_id")?,
        conversation_name: row.get("conversation_name")?,
        profile_id: session.profile_id,
        native_session_id: session.native_session_id,
        history_key: None,
        size_bytes: None,
        status: session.status,
        summary: row
            .get::<_, Option<String>>("summary_json")?
            .and_then(|json| serde_json::from_str(&json).ok()),
        token_totals: None,
        conversation_updated_at: row.get("conversation_updated_at")?,
        session_updated_at: session.updated_at,
    })
}

fn event_from_row(row: &Row<'_>) -> rusqlite::Result<NormalizedEvent> {
    let raw_payload = row.get::<_, String>("payload_json")?;
    let payload = match serde_json::from_str::<Value>(&raw_payload) {
        Ok(Value::Object(payload)) => payload,
        Ok(_) => return Err(invalid_json_column("payload_json")),
        Err(_) => Map::from_iter([("_corrupted".to_owned(), Value::Bool(true))]),
    };
    let sequence = row.get::<_, i64>("sequence")?;
    Ok(NormalizedEvent {
        id: row.get("id")?,
        conversation_id: row.get("conversation_id")?,
        turn_id: row.get("turn_id")?,
        provider_session_id: row.get("provider_session_id")?,
        turn_group_id: row.get("turn_group_id")?,
        event_type: json_text(row.get("type")?, "type")?,
        created_at: row.get("created_at")?,
        sequence: u64::try_from(sequence).map_err(|_| invalid_json_column("sequence"))?,
        summary: row.get("summary")?,
        payload,
    })
}

fn attachment_from_row(row: &Row<'_>) -> rusqlite::Result<Attachment> {
    Ok(Attachment {
        id: row.get("id")?,
        conversation_id: row.get("conversation_id")?,
        name: row.get("name")?,
        mime_type: row.get("mime_type")?,
        local_path: row.get("local_path")?,
        size: row.get("size")?,
        created_at: row.get("created_at")?,
    })
}

fn json_text<T: DeserializeOwned>(text: String, column: &str) -> rusqlite::Result<T> {
    serde_json::from_value(Value::String(text)).map_err(|_| invalid_json_column(column))
}

fn invalid_json_column(column: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(0, column.to_owned(), rusqlite::types::Type::Text)
}
