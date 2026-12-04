use coterm_contracts::dto::{
    Checkpoint, CheckpointCreateExplicitInput, CheckpointDiffInput, CheckpointDiffInputBase,
    CheckpointKind, CheckpointListInput, CheckpointPhase, ClaudeModel, Conversation,
    CouncilChairman, CouncilInput, CouncilStart, NormalizedEvent, Project, PtyStateChangedPayload,
    PtyStateSource, TerminalDataPayload, TerminalInfo, TerminalSnapshot, Worktree,
    WorktreeCreateInput, WorktreePermissionsPreset,
};
use coterm_contracts::{ContractError, ErrorEnvelope};
use serde_json::json;

#[test]
fn project_uses_the_existing_camel_case_json_shape() {
    let expected = json!({
        "id": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
        "name": "Coterm",
        "workspacePath": "/work/coterm",
        "pinned": true,
        "order": -2,
        "archived": false,
        "createdAt": "2026-11-19T08:00:00.000Z",
        "updatedAt": "2026-11-19T08:01:00.000Z"
    });

    let project: Project = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(project.workspace_path, "/work/coterm");
    assert_eq!(serde_json::to_value(project).unwrap(), expected);
}

#[test]
fn conversation_defaults_match_the_typescript_transform_and_keeps_nulls() {
    let conversation: Conversation = serde_json::from_value(json!({
        "id": "9d2ec08e-bd4a-4efc-b392-78ab20de8ad5",
        "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
        "name": "Rust port",
        "activeProvider": "codex-official",
        "archived": false,
        "createdAt": "2026-11-19T08:00:00.000Z",
        "updatedAt": "2026-11-19T08:01:00.000Z"
    }))
    .unwrap();

    assert_eq!(conversation.primary_provider, "codex-official");
    assert_eq!(conversation.claude_model, ClaudeModel::Default);
    let wire = serde_json::to_value(conversation).unwrap();
    assert_eq!(wire["primaryProvider"], "codex-official");
    assert_eq!(wire["continuedFromConversationId"], json!(null));
    assert_eq!(wire["handoffSourceConversationId"], json!(null));
    assert_eq!(wire["summary"], json!(null));

    let null_primary = serde_json::from_value::<Conversation>(json!({
        "id": "9d2ec08e-bd4a-4efc-b392-78ab20de8ad5",
        "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
        "name": "Rust port",
        "activeProvider": "codex-official",
        "primaryProvider": null,
        "archived": false,
        "createdAt": "2026-11-19T08:00:00.000Z",
        "updatedAt": "2026-11-19T08:01:00.000Z"
    }));
    assert!(null_primary.is_err());
}

#[test]
fn optional_fields_are_omitted_and_explicit_false_is_not_lost() {
    let input: coterm_contracts::dto::CreateConversationInput = serde_json::from_value(json!({
        "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
        "name": "Rust port"
    }))
    .unwrap();
    assert_eq!(input.provider, "claude-official");

    let terminal_data = TerminalDataPayload {
        terminal_id: "terminal-1".to_owned(),
        project_id: "project-1".to_owned(),
        data: "ready".to_owned(),
        replace: None,
        force: Some(false),
        revision: 7,
    };
    let wire = serde_json::to_value(terminal_data).unwrap();
    assert_eq!(wire["terminalId"], "terminal-1");
    assert_eq!(wire["projectId"], "project-1");
    assert_eq!(wire["force"], false);
    assert!(wire.get("replace").is_none());

    let null_optional = serde_json::from_value::<TerminalDataPayload>(json!({
        "terminalId": "terminal-1",
        "projectId": "project-1",
        "data": "ready",
        "replace": null,
        "revision": 7
    }));
    assert!(null_optional.is_err());
}

#[test]
fn required_nullable_fields_must_be_present() {
    let state: PtyStateChangedPayload = serde_json::from_value(json!({
        "terminalId": "terminal-1",
        "projectId": "project-1",
        "state": "waiting_input",
        "previousState": null,
        "source": "osc"
    }))
    .unwrap();
    assert_eq!(state.previous_state, None);
    assert_eq!(state.source, PtyStateSource::Osc);
    assert_eq!(
        serde_json::to_value(state).unwrap()["previousState"],
        json!(null)
    );

    let missing_previous = serde_json::from_value::<PtyStateChangedPayload>(json!({
        "terminalId": "terminal-1",
        "projectId": "project-1",
        "state": "waiting_input",
        "source": "osc"
    }));
    assert!(missing_previous.is_err());
}

#[test]
fn council_input_defaults_match_the_typescript_schema() {
    let input: CouncilInput = serde_json::from_value(json!({
        "conversationId": "conversation-1",
        "question": "選擇一個方案"
    }))
    .unwrap();
    assert_eq!(input.chairman, CouncilChairman::Glm);
    assert_eq!(input.execute_with, None);
    assert_eq!(
        serde_json::to_value(input).unwrap(),
        json!({
            "conversationId": "conversation-1",
            "question": "選擇一個方案",
            "chairman": "glm",
            "executeWith": null
        })
    );

    let started: CouncilStart = serde_json::from_value(json!({
        "turnGroupId": "group-1",
        "turnId": "turn-1"
    }))
    .unwrap();
    assert_eq!(started.turn_group_id, "group-1");
    assert_eq!(started.turn_id, "turn-1");
}

#[test]
fn normalized_event_preserves_payload_and_dotted_event_type() {
    let expected = json!({
        "id": "067cf88d-8810-4cb9-a3de-aaf884aa08d4",
        "conversationId": "9d2ec08e-bd4a-4efc-b392-78ab20de8ad5",
        "turnId": "71821614-3fbd-44bc-be5e-2e6639728d3d",
        "providerSessionId": null,
        "turnGroupId": null,
        "type": "user_input.requested",
        "createdAt": "2026-11-19T08:00:00.000Z",
        "sequence": 12,
        "summary": "Input requested",
        "payload": {"requestId": "request-1"}
    });
    let event: NormalizedEvent = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(serde_json::to_value(event).unwrap(), expected);
}

#[test]
fn terminal_create_defaults_match_the_typescript_schema() {
    let input: coterm_contracts::dto::TerminalCreateInput = serde_json::from_value(json!({
        "projectId": "project-1",
        "profile": "bash",
        "cwd": "/work/coterm"
    }))
    .unwrap();
    assert_eq!(input.profile, coterm_contracts::dto::ShellProfile::Bash);
    assert!(!input.is_agent);
    assert_eq!(input.agent_profile, None);
    assert_eq!(input.worktree_id, None);

    let null_agent_env =
        serde_json::from_value::<coterm_contracts::dto::TerminalCreateInput>(json!({
            "projectId": "project-1",
            "profile": "bash",
            "cwd": "/work/coterm",
            "agentEnv": null
        }));
    assert!(null_agent_env.is_err());
}

#[test]
fn terminal_snapshot_keeps_reconnect_scrollback_and_revision_shape() {
    let info: TerminalInfo = serde_json::from_value(json!({
        "id": "terminal-1",
        "projectId": "project-1",
        "profile": "bash",
        "title": "Bash",
        "cwd": "/work/coterm",
        "cols": 100,
        "rows": 28,
        "status": "running",
        "startedAt": "2026-11-19T08:00:00.000Z",
        "closedAt": null,
        "lastExitCode": null
    }))
    .unwrap();
    let snapshot = TerminalSnapshot {
        info,
        scrollback: "提示🙂\r\n".to_owned(),
        revision: 42,
    };
    let wire = serde_json::to_value(snapshot).unwrap();
    assert_eq!(wire["info"]["projectId"], "project-1");
    assert_eq!(wire["scrollback"], "提示🙂\r\n");
    assert_eq!(wire["revision"], 42);
    assert_eq!(
        serde_json::from_value::<TerminalSnapshot>(wire)
            .unwrap()
            .revision,
        42
    );
}

#[test]
fn invoke_error_envelope_has_a_stable_shape() {
    let without_details = ErrorEnvelope::new("not_found", "Project not found.");
    assert_eq!(
        serde_json::to_value(without_details).unwrap(),
        json!({"error": {"code": "not_found", "message": "Project not found."}})
    );

    let envelope: ErrorEnvelope = ContractError::new("invalid_input", "Invalid name.")
        .with_details(json!({"field": "name"}))
        .into();
    let expected = json!({
        "error": {
            "code": "invalid_input",
            "message": "Invalid name.",
            "details": {"field": "name"}
        }
    });
    assert_eq!(serde_json::to_value(&envelope).unwrap(), expected);
    assert_eq!(envelope.to_string(), "invalid_input: Invalid name.");

    let without_details = serde_json::from_value::<ErrorEnvelope>(json!({
        "error": {"code": "unavailable", "message": "Voice is unavailable."}
    }))
    .unwrap();
    assert_eq!(without_details.error.details, None);
}

#[test]
fn worktree_and_checkpoint_wire_shapes_keep_kinds_ref_and_defaults() {
    let worktree: Worktree = serde_json::from_value(json!({
        "id": "067cf88d-8810-4cb9-a3de-aaf884aa08d4",
        "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
        "branch": "codex/沙盒",
        "worktreePath": "/tmp/專案/sandbox",
        "baseRef": "main",
        "status": "active",
        "createdAt": "2026-11-19T08:00:00.000Z",
        "updatedAt": "2026-11-19T08:01:00.000Z"
    }))
    .unwrap();
    assert_eq!(worktree.permissions_preset, WorktreePermissionsPreset::Ask);
    assert!(!worktree.has_running_terminal);
    let worktree_wire = serde_json::to_value(worktree).unwrap();
    assert_eq!(worktree_wire["nativeSessionId"], json!(null));
    assert_eq!(worktree_wire["permissionsPreset"], "ask");
    assert_eq!(worktree_wire["hasRunningTerminal"], false);
    assert_eq!(worktree_wire["closedAt"], json!(null));

    let checkpoint: Checkpoint = serde_json::from_value(json!({
        "id": "71821614-3fbd-44bc-be5e-2e6639728d3d",
        "turnId": null,
        "conversationId": null,
        "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
        "worktreeId": null,
        "phase": "pre",
        "kind": "file-snapshot",
        "status": "active",
        "snapshotPath": "/tmp/checkpoints/workspace",
        "createdAt": "2026-11-19T08:00:00.000Z"
    }))
    .unwrap();
    assert_eq!(checkpoint.kind, CheckpointKind::FileSnapshot);
    assert_eq!(checkpoint.phase, CheckpointPhase::Pre);
    let checkpoint_wire = serde_json::to_value(checkpoint).unwrap();
    assert_eq!(checkpoint_wire["ref"], json!(null));
    assert!(checkpoint_wire.get("reference").is_none());
    assert_eq!(checkpoint_wire["fileCount"], 0);
    assert_eq!(checkpoint_wire["sizeBytes"], 0);
    assert_eq!(checkpoint_wire["partial"], false);
    assert_eq!(checkpoint_wire["finalizedAt"], json!(null));

    let mut missing_required_nullable = checkpoint_wire.clone();
    missing_required_nullable
        .as_object_mut()
        .unwrap()
        .remove("worktreeId");
    assert!(
        serde_json::from_value::<Checkpoint>(missing_required_nullable).is_err(),
        "required nullable references may be null but may not be absent"
    );
}

#[test]
fn worktree_checkpoint_inputs_are_strict_and_keep_nullability_distinct() {
    let create: WorktreeCreateInput = serde_json::from_value(json!({
        "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7"
    }))
    .unwrap();
    assert_eq!(create.branch, None);
    assert_eq!(create.permissions_preset, None);
    assert!(
        serde_json::from_value::<WorktreeCreateInput>(json!({
            "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
            "branch": null
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<WorktreeCreateInput>(json!({
            "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
            "unexpected": true
        }))
        .is_err()
    );

    let list: CheckpointListInput = serde_json::from_value(json!({
        "conversationId": null,
        "worktreeId": null
    }))
    .unwrap();
    assert_eq!(list.conversation_id, None);
    assert_eq!(list.worktree_id, None);
    assert!(serde_json::from_value::<CheckpointListInput>(json!({"projectId": null})).is_err());
    assert!(serde_json::from_value::<CheckpointListInput>(json!({"limit": 5})).is_err());

    let diff: CheckpointDiffInput = serde_json::from_value(json!({
        "checkpointId": "71821614-3fbd-44bc-be5e-2e6639728d3d"
    }))
    .unwrap();
    assert_eq!(diff.base, CheckpointDiffInputBase::Working);
    assert!(
        serde_json::from_value::<CheckpointDiffInput>(json!({
            "checkpointId": "71821614-3fbd-44bc-be5e-2e6639728d3d",
            "base": "ref"
        }))
        .is_err()
    );
    let explicit: CheckpointCreateExplicitInput = serde_json::from_value(json!({
        "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
        "worktreeId": null
    }))
    .unwrap();
    assert_eq!(explicit.phase, CheckpointPhase::Pre);
    assert_eq!(explicit.worktree_id, None);

    assert!(
        serde_json::from_value::<coterm_contracts::dto::CheckpointRestorePreview>(json!({
            "checkpointId": "71821614-3fbd-44bc-be5e-2e6639728d3d",
            "previewToken": "token",
            "affectedFiles": [],
            "driftDetected": false
        }))
        .is_err(),
        "restore preview fingerprints are required nullable fields"
    );
    assert!(
        serde_json::from_value::<coterm_contracts::dto::CheckpointRestoreRecord>(json!({
            "id": "067cf88d-8810-4cb9-a3de-aaf884aa08d4",
            "checkpointId": "71821614-3fbd-44bc-be5e-2e6639728d3d",
            "conversationId": null,
            "projectId": "e12994a5-e198-4d98-b2fa-e47ab24a1bf7",
            "worktreeId": null,
            "status": "applied",
            "createdAt": "2026-11-19T08:00:00.000Z"
        }))
        .is_err(),
        "restore audit turn references may be null but may not be absent"
    );
}

#[test]
fn agentapi_voice_turn_result_matches_the_renderer_wire_shape() {
    use coterm_contracts::dto::{
        AgentApiDisplayState, AgentApiVoiceTurnClarification,
        AgentApiVoiceTurnClarificationCandidate, AgentApiVoiceTurnResult, AgentApiVoiceTurnSource,
    };

    let expected = json!({
        "epoch": 3,
        "text": "有 1 個視窗需要您處理：alpha（待批准）。",
        "source": "fast",
        "spoken": true,
        "targetTerminalId": null,
        "targetTitle": null,
        "clarification": {
            "candidates": [{
                "terminalId": "tid-1",
                "title": "alpha",
                "projectLabel": "coterm",
                "displayState": "waiting-input"
            }]
        }
    });
    let result: AgentApiVoiceTurnResult = serde_json::from_value(expected.clone()).unwrap();
    assert_eq!(result.source, AgentApiVoiceTurnSource::Fast);
    assert_eq!(
        result.clarification.as_ref().unwrap().candidates[0].display_state,
        AgentApiDisplayState::WaitingInput
    );
    assert_eq!(serde_json::to_value(result).unwrap(), expected);

    // Build the same value directly to pin the struct's JSON contract.
    let built = AgentApiVoiceTurnResult {
        epoch: 3,
        text: "有 1 個視窗需要您處理：alpha（待批准）。".to_owned(),
        source: AgentApiVoiceTurnSource::Fast,
        spoken: true,
        target_terminal_id: None,
        target_title: None,
        clarification: Some(AgentApiVoiceTurnClarification {
            candidates: vec![AgentApiVoiceTurnClarificationCandidate {
                terminal_id: "tid-1".to_owned(),
                title: "alpha".to_owned(),
                project_label: "coterm".to_owned(),
                display_state: AgentApiDisplayState::WaitingInput,
            }],
        }),
    };
    assert_eq!(serde_json::to_value(built).unwrap(), expected);
    for source in [
        AgentApiVoiceTurnSource::Fast,
        AgentApiVoiceTurnSource::Relay,
        AgentApiVoiceTurnSource::Summary,
        AgentApiVoiceTurnSource::Supervisor,
    ] {
        assert!(serde_json::to_value(source).unwrap().is_string());
    }
}
