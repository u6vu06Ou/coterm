//! Durable AgentApi workflow history and optimistic-concurrency mutations.

use chrono::{SecondsFormat, Utc};
use coterm_contracts::dto::{
    AgentApiStepKind, AgentApiStepStatus, AgentApiWorkflow, AgentApiWorkflowCreate,
    AgentApiWorkflowOutcome, AgentApiWorkflowStep,
};
use rusqlite::{Connection, OptionalExtension, Params, Row, params};
use serde::Serialize;
use uuid::Uuid;

use crate::{Repository, Result, StorageError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CreateAgentApiStepInput {
    pub workflow_id: String,
    pub kind: AgentApiStepKind,
    pub attempt: i64,
    pub idempotency_key: String,
    pub status: AgentApiStepStatus,
    pub terminal_id: Option<String>,
    pub session_id: Option<String>,
}

impl Repository {
    pub fn get_agent_api_workflow(&self, workflow_id: &str) -> Result<Option<AgentApiWorkflow>> {
        query_one(
            self.database().connection(),
            "SELECT * FROM agentapi_workflows WHERE id = ?1",
            [workflow_id],
            workflow_from_row,
        )
    }

    pub fn list_agent_api_steps(&self, workflow_id: &str) -> Result<Vec<AgentApiWorkflowStep>> {
        Ok(self
            .database()
            .connection()
            .prepare("SELECT * FROM agentapi_workflow_steps WHERE workflow_id = ?1 ORDER BY created_at, id")?
            .query_map([workflow_id], step_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_agent_api_workflow_by_idempotency_key(
        &self,
        key: &str,
    ) -> Result<Option<AgentApiWorkflow>> {
        query_one(
            self.database().connection(),
            "SELECT * FROM agentapi_workflows WHERE idempotency_key = ?1",
            [key],
            workflow_from_row,
        )
    }

    pub fn get_agent_api_step_by_key(&self, key: &str) -> Result<Option<AgentApiWorkflowStep>> {
        query_one(
            self.database().connection(),
            "SELECT * FROM agentapi_workflow_steps WHERE idempotency_key = ?1",
            [key],
            step_from_row,
        )
    }

    pub fn list_recoverable_agent_api_workflows(&self) -> Result<Vec<AgentApiWorkflow>> {
        Ok(self
            .database()
            .connection()
            .prepare(
                "SELECT * FROM agentapi_workflows
                 WHERE state NOT IN ('ready_for_human_review','canceled')
                 ORDER BY created_at",
            )?
            .query_map([], workflow_from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn create_agent_api_workflow(
        &mut self,
        input: AgentApiWorkflowCreate,
    ) -> Result<AgentApiWorkflow> {
        validate_workflow_create(&input)?;
        let id = Uuid::new_v4().to_string();
        let created_at = now_iso();
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "INSERT OR IGNORE INTO agentapi_workflows(
                    id, project_id, task, idempotency_key, branch, base_ref,
                    implementer, reviewer, state, resume_state, review_loop,
                    worktree_id, worktree_path, terminal_id, session_id, handoff_id,
                    last_outcome_json, revision, created_at, updated_at, started_at, completed_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6,
                    'claude-local-main', 'codex-local-main', 'queued', NULL, 0,
                    NULL, NULL, NULL, NULL, NULL, NULL, 0, ?7, ?7, NULL, NULL
                 )",
                params![
                    id,
                    input.project_id,
                    input.task,
                    input.idempotency_key,
                    input.branch,
                    input.base_ref,
                    created_at,
                ],
            )?;
            Ok(())
        })?;
        let workflow = self
            .get_agent_api_workflow_by_idempotency_key(&input.idempotency_key)?
            .ok_or(StorageError::InvalidInput(
                "AgentApi workflow ledger insert failed.",
            ))?;
        if workflow.project_id != input.project_id
            || workflow.task != input.task
            || workflow.branch != input.branch
            || workflow.base_ref != input.base_ref
            || workflow.implementer != input.implementer
            || workflow.reviewer != input.reviewer
        {
            return Err(StorageError::InvalidInput(
                "AgentApi idempotency key was already used for a different request.",
            ));
        }
        Ok(workflow)
    }

    pub fn save_agent_api_workflow(
        &mut self,
        next: AgentApiWorkflow,
        expected_revision: i64,
    ) -> Result<AgentApiWorkflow> {
        let parsed = validate_workflow(next)?;
        let outcome = parsed
            .last_outcome
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        let updated_at = now_iso();
        let id = parsed.id.clone();
        self.database_mut().transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE agentapi_workflows SET
                    state=?1, resume_state=?2, review_loop=?3,
                    worktree_id=?4, worktree_path=?5,
                    terminal_id=?6, session_id=?7, handoff_id=?8,
                    last_outcome_json=?9, revision=revision+1, updated_at=?10,
                    started_at=?11, completed_at=?12
                 WHERE id=?13 AND revision=?14",
                params![
                    enum_text(parsed.state)?,
                    parsed.resume_state.map(enum_text).transpose()?,
                    parsed.review_loop,
                    parsed.worktree_id,
                    parsed.worktree_path,
                    parsed.terminal_id,
                    parsed.session_id,
                    parsed.handoff_id,
                    outcome,
                    updated_at,
                    parsed.started_at,
                    parsed.completed_at,
                    id,
                    expected_revision,
                ],
            )?;
            if changed != 1 {
                return Err(StorageError::InvalidInput(
                    "AgentApi workflow revision conflict.",
                ));
            }
            Ok(())
        })?;
        self.get_agent_api_workflow(&parsed.id)?
            .ok_or(StorageError::InvalidInput(
                "AgentApi workflow disappeared after update.",
            ))
    }

    pub fn create_agent_api_step(
        &mut self,
        input: CreateAgentApiStepInput,
    ) -> Result<AgentApiWorkflowStep> {
        if !valid_uuid(&input.workflow_id)
            || input.attempt <= 0
            || !sized_utf16(&input.idempotency_key, 1, 240)
            || !nullable_uuid(input.terminal_id.as_deref())
            || !nullable_session(input.session_id.as_deref())
        {
            return Err(StorageError::InvalidInput("Invalid AgentApi step."));
        }
        let id = Uuid::new_v4().to_string();
        let created_at = now_iso();
        self.database_mut().transaction(|transaction| {
            transaction.execute(
                "INSERT OR IGNORE INTO agentapi_workflow_steps(
                    id, workflow_id, kind, attempt, idempotency_key, status,
                    terminal_id, session_id, handoff_id, outcome_json,
                    revision, created_at, started_at, completed_at
                 ) VALUES (
                    ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, NULL, 0, ?9, ?9, NULL
                 )",
                params![
                    id,
                    input.workflow_id,
                    enum_text(input.kind)?,
                    input.attempt,
                    input.idempotency_key,
                    enum_text(input.status)?,
                    input.terminal_id,
                    input.session_id,
                    created_at,
                ],
            )?;
            Ok(())
        })?;
        let step = self
            .get_agent_api_step_by_key(&input.idempotency_key)?
            .ok_or(StorageError::InvalidInput(
                "AgentApi step ledger insert failed.",
            ))?;
        if step.workflow_id != input.workflow_id
            || step.kind != input.kind
            || step.attempt != input.attempt
        {
            return Err(StorageError::InvalidInput(
                "AgentApi step idempotency key collision.",
            ));
        }
        Ok(step)
    }

    pub fn save_agent_api_step(
        &mut self,
        next: AgentApiWorkflowStep,
        expected_revision: i64,
    ) -> Result<AgentApiWorkflowStep> {
        let parsed = validate_step(next)?;
        let outcome = parsed
            .outcome
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        self.database_mut().transaction(|transaction| {
            let changed = transaction.execute(
                "UPDATE agentapi_workflow_steps SET
                    status=?1, terminal_id=?2, session_id=?3,
                    handoff_id=?4, outcome_json=?5,
                    revision=revision+1, started_at=?6, completed_at=?7
                 WHERE id=?8 AND revision=?9",
                params![
                    enum_text(parsed.status)?,
                    parsed.terminal_id,
                    parsed.session_id,
                    parsed.handoff_id,
                    outcome,
                    parsed.started_at,
                    parsed.completed_at,
                    parsed.id,
                    expected_revision,
                ],
            )?;
            if changed != 1 {
                return Err(StorageError::InvalidInput(
                    "AgentApi step revision conflict.",
                ));
            }
            Ok(())
        })?;
        query_one(
            self.database().connection(),
            "SELECT * FROM agentapi_workflow_steps WHERE id = ?1",
            [&parsed.id],
            step_from_row,
        )?
        .ok_or(StorageError::InvalidInput(
            "AgentApi step disappeared after update.",
        ))
    }
}

fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn enum_text<T: Serialize>(value: T) -> Result<String> {
    match serde_json::to_value(value)? {
        serde_json::Value::String(value) => Ok(value),
        _ => Err(StorageError::InvalidInput("Invalid workflow enum.")),
    }
}

fn validate_workflow_create(input: &AgentApiWorkflowCreate) -> Result<()> {
    let bounded = |value: &Option<String>| {
        value
            .as_ref()
            .is_none_or(|value| sized_utf16(value, 1, 200))
    };
    if valid_uuid(&input.project_id)
        && !trim_js(&input.task).is_empty()
        && input.task.chars().count() <= 200_000
        && sized_utf16(&input.idempotency_key, 1, 200)
        && bounded(&input.branch)
        && bounded(&input.base_ref)
        && input.implementer == "claude-local-main"
        && input.reviewer == "codex-local-main"
    {
        Ok(())
    } else {
        Err(StorageError::InvalidInput(
            "Invalid AgentApi workflow create request.",
        ))
    }
}

fn trim_js(value: &str) -> &str {
    value.trim_matches(|character: char| {
        character.is_whitespace() && character != '\u{0085}' || character == '\u{feff}'
    })
}

fn query_one<P, F, T>(connection: &Connection, sql: &str, params: P, mapper: F) -> Result<Option<T>>
where
    P: Params,
    F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
{
    Ok(connection.query_row(sql, params, mapper).optional()?)
}

fn workflow_from_row(row: &Row<'_>) -> rusqlite::Result<AgentApiWorkflow> {
    let workflow = AgentApiWorkflow {
        id: row.get("id")?,
        project_id: row.get("project_id")?,
        task: row.get("task")?,
        idempotency_key: row.get("idempotency_key")?,
        branch: row.get("branch")?,
        base_ref: row.get("base_ref")?,
        implementer: row.get("implementer")?,
        reviewer: row.get("reviewer")?,
        state: enum_column(row, "state")?,
        resume_state: row
            .get::<_, Option<String>>("resume_state")?
            .map(|value| decode_enum(value, "resume_state"))
            .transpose()?,
        review_loop: row.get("review_loop")?,
        worktree_id: row.get("worktree_id")?,
        worktree_path: row.get("worktree_path")?,
        terminal_id: row.get("terminal_id")?,
        session_id: row.get("session_id")?,
        handoff_id: row.get("handoff_id")?,
        last_outcome: outcome_column(row, "last_outcome_json")?,
        revision: row.get("revision")?,
        created_at: row.get("created_at")?,
        updated_at: row.get("updated_at")?,
        started_at: row.get("started_at")?,
        completed_at: row.get("completed_at")?,
    };
    validate_workflow(workflow)
}

fn step_from_row(row: &Row<'_>) -> rusqlite::Result<AgentApiWorkflowStep> {
    let step = AgentApiWorkflowStep {
        id: row.get("id")?,
        workflow_id: row.get("workflow_id")?,
        kind: enum_column(row, "kind")?,
        attempt: row.get("attempt")?,
        idempotency_key: row.get("idempotency_key")?,
        status: enum_column(row, "status")?,
        terminal_id: row.get("terminal_id")?,
        session_id: row.get("session_id")?,
        handoff_id: row.get("handoff_id")?,
        outcome: outcome_column(row, "outcome_json")?,
        revision: row.get("revision")?,
        created_at: row.get("created_at")?,
        started_at: row.get("started_at")?,
        completed_at: row.get("completed_at")?,
    };
    validate_step(step)
}

fn outcome_column(
    row: &Row<'_>,
    column: &str,
) -> rusqlite::Result<Option<AgentApiWorkflowOutcome>> {
    let Some(json) = row.get::<_, Option<String>>(column)? else {
        return Ok(None);
    };
    // The TypeScript mapper treats an empty stored string like SQL NULL, but a
    // truthy JSON null still goes through the non-nullable outcome schema.
    if json.is_empty() {
        return Ok(None);
    }
    let value: serde_json::Value =
        serde_json::from_str(&json).map_err(|_| invalid_column(column))?;
    if value.is_null() {
        return Err(invalid_column(column));
    }
    let outcome = serde_json::from_value(value).map_err(|_| invalid_column(column))?;
    validate_outcome(&outcome, column)?;
    Ok(Some(outcome))
}

fn enum_column<T: serde::de::DeserializeOwned>(row: &Row<'_>, column: &str) -> rusqlite::Result<T> {
    decode_enum(row.get::<_, String>(column)?, column)
}

fn decode_enum<T: serde::de::DeserializeOwned>(value: String, column: &str) -> rusqlite::Result<T> {
    serde_json::from_value(serde_json::Value::String(value)).map_err(|_| invalid_column(column))
}

fn validate_workflow(workflow: AgentApiWorkflow) -> rusqlite::Result<AgentApiWorkflow> {
    let valid = valid_uuid(&workflow.id)
        && valid_uuid(&workflow.project_id)
        && !workflow.task.is_empty()
        && sized_utf16(&workflow.idempotency_key, 1, 200)
        && workflow.implementer == "claude-local-main"
        && workflow.reviewer == "codex-local-main"
        && (0..=3).contains(&workflow.review_loop)
        && nullable_uuid(workflow.worktree_id.as_deref())
        && nullable_uuid(workflow.terminal_id.as_deref())
        && nullable_uuid(workflow.handoff_id.as_deref())
        && nullable_session(workflow.session_id.as_deref())
        && workflow.revision >= 0
        && valid_datetime(&workflow.created_at)
        && valid_datetime(&workflow.updated_at)
        && nullable_datetime(workflow.started_at.as_deref())
        && nullable_datetime(workflow.completed_at.as_deref());
    if valid {
        Ok(workflow)
    } else {
        Err(invalid_column("workflow"))
    }
}

fn validate_step(step: AgentApiWorkflowStep) -> rusqlite::Result<AgentApiWorkflowStep> {
    let valid = valid_uuid(&step.id)
        && valid_uuid(&step.workflow_id)
        && step.attempt > 0
        && sized_utf16(&step.idempotency_key, 1, 240)
        && nullable_uuid(step.terminal_id.as_deref())
        && nullable_uuid(step.handoff_id.as_deref())
        && nullable_session(step.session_id.as_deref())
        && step.revision >= 0
        && valid_datetime(&step.created_at)
        && nullable_datetime(step.started_at.as_deref())
        && nullable_datetime(step.completed_at.as_deref());
    if valid {
        Ok(step)
    } else {
        Err(invalid_column("workflow_step"))
    }
}

fn validate_outcome(outcome: &AgentApiWorkflowOutcome, column: &str) -> rusqlite::Result<()> {
    if !sized_utf16(&outcome.code, 1, 80) || outcome.reason.chars().count() > 2_000 {
        return Err(invalid_column(column));
    }
    let Some(review) = &outcome.review else {
        return Ok(());
    };
    let valid = review.summary.chars().count() <= 2_000
        && review.findings.len() <= 100
        && review.verification.len() <= 50
        && review
            .verification
            .iter()
            .all(|text| text.chars().count() <= 1_000)
        && review.findings.iter().all(|finding| {
            finding
                .file
                .as_ref()
                .is_none_or(|text| text.chars().count() <= 500)
                && finding.line.is_none_or(|line| line > 0)
                && finding.message.chars().count() <= 2_000
                && finding
                    .suggested_fix
                    .as_ref()
                    .is_none_or(|text| text.chars().count() <= 2_000)
        });
    if valid {
        Ok(())
    } else {
        Err(invalid_column(column))
    }
}

fn valid_uuid(value: &str) -> bool {
    value.len() == 36 && uuid::Uuid::parse_str(value).is_ok()
}

fn nullable_uuid(value: Option<&str>) -> bool {
    value.is_none_or(valid_uuid)
}

fn nullable_session(value: Option<&str>) -> bool {
    value.is_none_or(|value| sized_utf16(value, 1, 120))
}

fn sized_utf16(value: &str, minimum: usize, maximum: usize) -> bool {
    (minimum..=maximum).contains(&value.encode_utf16().count())
}

fn valid_datetime(value: &str) -> bool {
    value.ends_with('Z') && chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

fn nullable_datetime(value: Option<&str>) -> bool {
    value.is_none_or(valid_datetime)
}

fn invalid_column(column: &str) -> rusqlite::Error {
    rusqlite::Error::InvalidColumnType(0, column.to_owned(), rusqlite::types::Type::Text)
}

#[cfg(test)]
mod tests {
    use coterm_contracts::dto::CreateProjectInput;
    use rusqlite::params;
    use serde_json::json;

    use crate::Repository;

    const WORKFLOW: &str = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
    const STEP_ONE: &str = "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb";
    const STEP_TWO: &str = "cccccccc-cccc-4ccc-8ccc-cccccccccccc";
    const TERMINAL: &str = "dddddddd-dddd-4ddd-8ddd-dddddddddddd";
    const HANDOFF: &str = "eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee";

    #[test]
    fn agentapi_workflow_read_maps_rows_and_preserves_step_order() {
        let mut repository = Repository::open_in_memory().unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "workflow reads".into(),
                workspace_path: "/tmp/workflow-reads".into(),
            })
            .unwrap();
        repository
            .database()
            .connection()
            .execute(
                "INSERT INTO agentapi_workflows(
                id, project_id, task, idempotency_key, branch, base_ref,
                implementer, reviewer, state, resume_state, review_loop,
                worktree_id, worktree_path, terminal_id, session_id, handoff_id,
                last_outcome_json, revision, created_at, updated_at, started_at, completed_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6,
                'claude-local-main', 'codex-local-main', 'ready_for_human_review',
                'waiting_review', 2, NULL, ?7, ?8, ?9, ?10, ?11, 7,
                '2026-11-21T00:00:00.000Z', '2026-11-21T00:03:00.000Z',
                '2026-11-21T00:01:00.000Z', '2026-11-21T00:02:00.000Z'
             )",
                params![
                    WORKFLOW,
                    project.id,
                    "實作並驗證",
                    "external-job-123",
                    "codex/optional-branch",
                    "main",
                    "/tmp/worktree",
                    TERMINAL,
                    "session-1",
                    HANDOFF,
                    json!({"code":"done","reason":"完成"}).to_string(),
                ],
            )
            .unwrap();
        for (id, key, created, outcome) in [
            (
                STEP_TWO,
                "step-key-2",
                "2026-11-21T00:01:00.000Z",
                Some(json!({"code":"done","reason":"second"})),
            ),
            (STEP_ONE, "step-key-1", "2026-11-21T00:01:00.000Z", None),
        ] {
            repository.database().connection().execute(
                "INSERT INTO agentapi_workflow_steps(
                    id, workflow_id, kind, attempt, idempotency_key, status,
                    terminal_id, session_id, handoff_id, outcome_json, revision,
                    created_at, started_at, completed_at
                 ) VALUES (
                    ?1, ?2, 'implementation_wait', 3, ?3, 'completed',
                    'dddddddd-dddd-4ddd-8ddd-dddddddddddd', 'session-1', 'eeeeeeee-eeee-4eee-8eee-eeeeeeeeeeee', ?4, 5, ?5,
                    '2026-11-21T00:00:30.000Z', '2026-11-21T00:03:00.000Z'
                 )",
                params![id, WORKFLOW, key, outcome.map(|value| value.to_string()), created],
            ).unwrap();
        }

        let workflow = repository
            .get_agent_api_workflow(WORKFLOW)
            .unwrap()
            .expect("persisted workflow");
        assert_eq!(workflow.project_id, project.id);
        assert_eq!(workflow.task, "實作並驗證");
        assert_eq!(workflow.idempotency_key, "external-job-123");
        assert_eq!(workflow.branch.as_deref(), Some("codex/optional-branch"));
        assert_eq!(
            workflow.resume_state,
            Some(coterm_contracts::dto::AgentApiWorkflowState::WaitingReview)
        );
        assert_eq!(workflow.review_loop, 2);
        assert_eq!(workflow.revision, 7);
        assert_eq!(
            serde_json::to_value(&workflow.last_outcome).unwrap(),
            json!({"code":"done","reason":"完成"})
        );
        assert!(
            repository
                .get_agent_api_workflow("missing")
                .unwrap()
                .is_none()
        );

        let steps = repository.list_agent_api_steps(WORKFLOW).unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].id, STEP_ONE);
        assert_eq!(steps[0].outcome, None);
        assert_eq!(steps[0].attempt, 3);
        assert_eq!(steps[0].revision, 5);
        assert_eq!(steps[1].id, STEP_TWO);
        assert_eq!(
            serde_json::to_value(&steps[1].outcome).unwrap(),
            json!({"code":"done","reason":"second"})
        );
        assert!(
            repository
                .list_agent_api_steps("missing")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn agentapi_workflow_read_fails_closed_on_malformed_outcome_json() {
        let mut repository = Repository::open_in_memory().unwrap();
        let project = repository
            .create_project(CreateProjectInput {
                name: "bad workflow JSON".into(),
                workspace_path: "/tmp/workflow-json".into(),
            })
            .unwrap();
        repository
            .database()
            .connection()
            .execute(
                "INSERT INTO agentapi_workflows(
                id, project_id, task, idempotency_key, implementer, reviewer,
                state, last_outcome_json, created_at, updated_at
             ) VALUES (?1, ?2, 'bad JSON', 'bad-json-key',
                       'claude-local-main', 'codex-local-main', 'queued', '{bad',
                       '2026-11-21T00:00:00.000Z', '2026-11-21T00:00:00.000Z')",
                params![WORKFLOW, project.id],
            )
            .unwrap();

        for raw in ["{bad", "null", r#"{"code":"x","reason":"y","extra":true}"#] {
            repository
                .database()
                .connection()
                .execute(
                    "UPDATE agentapi_workflows SET last_outcome_json = ?2 WHERE id = ?1",
                    params![WORKFLOW, raw],
                )
                .unwrap();
            assert!(
                repository.get_agent_api_workflow(WORKFLOW).is_err(),
                "invalid persisted outcome must fail closed: {raw}"
            );
        }
    }
}
