use coterm_contracts::dto::{
    AgentApiStepKind, AgentApiStepStatus, AgentApiWorkflowCreate, AgentApiWorkflowOutcome,
    AgentApiWorkflowState, CreateProjectInput,
};
use coterm_storage::{CreateAgentApiStepInput, Repository};

fn input(project_id: &str, key: &str) -> AgentApiWorkflowCreate {
    AgentApiWorkflowCreate {
        project_id: project_id.to_owned(),
        task: "Implement the durable workflow".to_owned(),
        idempotency_key: key.to_owned(),
        branch: None,
        base_ref: Some("main".to_owned()),
        implementer: "claude-local-main".to_owned(),
        reviewer: "codex-local-main".to_owned(),
    }
}

#[test]
fn agentapi_workflow_mutations_preserve_idempotency_and_revision_cas() {
    let mut repository = Repository::open_in_memory().unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "workflow writes".into(),
            workspace_path: "/tmp/workflow-writes".into(),
        })
        .unwrap();
    let first = repository
        .create_agent_api_workflow(input(&project.id, "same-request"))
        .unwrap();
    assert_eq!(first.state, AgentApiWorkflowState::Queued);
    assert_eq!(first.revision, 0);
    assert_eq!(first.implementer, "claude-local-main");
    assert_eq!(first.reviewer, "codex-local-main");
    assert!(first.started_at.is_none());

    let duplicate = repository
        .create_agent_api_workflow(input(&project.id, "same-request"))
        .unwrap();
    assert_eq!(duplicate.id, first.id);
    let conflict = repository
        .create_agent_api_workflow(AgentApiWorkflowCreate {
            task: "A different request".into(),
            ..input(&project.id, "same-request")
        })
        .unwrap_err();
    assert!(conflict.to_string().contains("idempotency"));

    let updated = repository
        .save_agent_api_workflow(
            coterm_contracts::dto::AgentApiWorkflow {
                state: AgentApiWorkflowState::NeedsHuman,
                ..first.clone()
            },
            first.revision,
        )
        .unwrap();
    assert_eq!(updated.revision, 1);
    assert_eq!(updated.state, AgentApiWorkflowState::NeedsHuman);
    let stale = repository
        .save_agent_api_workflow(
            coterm_contracts::dto::AgentApiWorkflow {
                state: AgentApiWorkflowState::Failed,
                ..first.clone()
            },
            first.revision,
        )
        .unwrap_err();
    assert!(stale.to_string().contains("revision conflict"));
    assert!(!updated.updated_at.is_empty());

    let step = repository
        .create_agent_api_step(CreateAgentApiStepInput {
            workflow_id: first.id.clone(),
            kind: AgentApiStepKind::ImplementationDispatch,
            attempt: 1,
            idempotency_key: format!("{}:implementation:1:dispatch", first.id),
            status: AgentApiStepStatus::Dispatching,
            terminal_id: None,
            session_id: None,
        })
        .unwrap();
    assert_eq!(step.started_at.as_deref(), Some(step.created_at.as_str()));
    let repeated = repository
        .create_agent_api_step(CreateAgentApiStepInput {
            workflow_id: first.id.clone(),
            kind: AgentApiStepKind::ImplementationDispatch,
            attempt: 1,
            idempotency_key: step.idempotency_key.clone(),
            status: AgentApiStepStatus::Pending,
            terminal_id: None,
            session_id: None,
        })
        .unwrap();
    assert_eq!(repeated.id, step.id);
    assert_eq!(repeated.status, AgentApiStepStatus::Dispatching);
    let collision = repository
        .create_agent_api_step(CreateAgentApiStepInput {
            kind: AgentApiStepKind::Handoff,
            idempotency_key: step.idempotency_key.clone(),
            ..CreateAgentApiStepInput {
                workflow_id: first.id.clone(),
                kind: AgentApiStepKind::ImplementationDispatch,
                attempt: 1,
                idempotency_key: String::new(),
                status: AgentApiStepStatus::Pending,
                terminal_id: None,
                session_id: None,
            }
        })
        .unwrap_err();
    assert!(collision.to_string().contains("step idempotency"));

    let completed = repository
        .save_agent_api_step(
            coterm_contracts::dto::AgentApiWorkflowStep {
                status: AgentApiStepStatus::Completed,
                completed_at: Some("2026-11-21T00:00:00.000Z".into()),
                outcome: Some(AgentApiWorkflowOutcome {
                    code: "implemented".into(),
                    reason: "done".into(),
                    review: None,
                }),
                ..step.clone()
            },
            step.revision,
        )
        .unwrap();
    assert_eq!(completed.revision, 1);
    assert!(completed.completed_at.is_some());
}

#[test]
fn agentapi_workflow_recovery_is_ordered_and_excludes_terminal_states() {
    let mut repository = Repository::open_in_memory().unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "workflow recovery".into(),
            workspace_path: "/tmp/workflow-recovery".into(),
        })
        .unwrap();
    let first = repository
        .create_agent_api_workflow(input(&project.id, "recover-a"))
        .unwrap();
    let second = repository
        .create_agent_api_workflow(input(&project.id, "recover-b"))
        .unwrap();
    for (workflow, state) in [
        (&first, AgentApiWorkflowState::ReadyForHumanReview),
        (&second, AgentApiWorkflowState::Canceled),
    ] {
        repository
            .save_agent_api_workflow(
                coterm_contracts::dto::AgentApiWorkflow {
                    state,
                    ..workflow.clone()
                },
                workflow.revision,
            )
            .unwrap();
    }
    let third = repository
        .create_agent_api_workflow(input(&project.id, "recover-c"))
        .unwrap();
    let recoverable = repository.list_recoverable_agent_api_workflows().unwrap();
    assert_eq!(
        recoverable
            .iter()
            .map(|item| item.id.as_str())
            .collect::<Vec<_>>(),
        vec![third.id.as_str()]
    );
}
