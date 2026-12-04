use coterm_contracts::dto::{CreateConversationInput, CreateProjectInput};
use serde_json::json;

use super::{
    Repository, TurnCompletionStatus, TurnGroupMemberPatch, TurnGroupMemberStatus, TurnGroupStatus,
};
use crate::StorageError;

fn repository_with_conversation() -> (Repository, String) {
    let mut repository = Repository::open_in_memory().unwrap();
    let project = repository
        .create_project(CreateProjectInput {
            name: "council".to_owned(),
            workspace_path: "/workspace".to_owned(),
        })
        .unwrap();
    let conversation = repository
        .create_conversation(CreateConversationInput {
            project_id: project.id,
            name: "council".to_owned(),
            provider: "council".to_owned(),
        })
        .unwrap();
    (repository, conversation.id)
}

#[test]
fn council_persistence_preserves_partial_patches_and_ledger_order() {
    let (mut repository, conversation_id) = repository_with_conversation();
    let group = repository
        .create_turn_group(&conversation_id, "auto")
        .unwrap();
    let turn = repository
        .start_turn(&conversation_id, None, Some(&group))
        .unwrap();
    repository
        .update_turn_group(&group, TurnGroupStatus::Querying)
        .unwrap();
    let member = repository
        .create_turn_group_member(&group, "claude-local-long", "A")
        .unwrap();
    repository
        .update_turn_group_member(
            &member,
            TurnGroupMemberPatch::new(TurnGroupMemberStatus::Running),
        )
        .unwrap();
    repository
        .update_turn_group_member(
            &member,
            TurnGroupMemberPatch {
                status: TurnGroupMemberStatus::Completed,
                answer: Some(Some("答案 🦀".to_owned())),
                elapsed_ms: Some(Some(42)),
                ..TurnGroupMemberPatch::new(TurnGroupMemberStatus::Completed)
            },
        )
        .unwrap();
    repository
        .update_turn_group_member(
            &member,
            TurnGroupMemberPatch {
                status: TurnGroupMemberStatus::Completed,
                score: Some(Some(8.25)),
                ..TurnGroupMemberPatch::new(TurnGroupMemberStatus::Completed)
            },
        )
        .unwrap();
    repository
        .add_peer_review(
            &group,
            "claude-local-main",
            &json!([{"label":"A","score":8.25,"reason":"具體"}]).to_string(),
        )
        .unwrap();
    repository
        .add_chairman_synthesis(&group, "claude-local-long", "主席結論")
        .unwrap();
    repository
        .update_turn_group(&group, TurnGroupStatus::Degraded)
        .unwrap();
    repository
        .complete_turn(&turn, TurnCompletionStatus::Completed)
        .unwrap();

    let row = repository
        .database
        .connection()
        .query_row(
            "SELECT answer, score, elapsed_ms, status FROM turn_group_members WHERE id = ?1",
            [&member],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, Option<f64>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .unwrap();
    assert_eq!(
        row,
        (
            Some("答案 🦀".to_owned()),
            Some(8.25),
            Some(42),
            "completed".to_owned()
        )
    );
    let status: String = repository
        .database
        .connection()
        .query_row(
            "SELECT status FROM turn_groups WHERE id = ?1",
            [&group],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(status, "degraded");
    let scores: Vec<Option<f64>> = repository
        .database
        .connection()
        .prepare("SELECT score FROM turn_group_members WHERE turn_group_id = ?1 ORDER BY anonymous_label")
        .unwrap()
        .query_map([&group], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(scores, vec![Some(8.25)]);

    let (reviewer, rankings): (String, String) = repository
        .database
        .connection()
        .query_row(
            "SELECT reviewer_profile_id, rankings_json FROM peer_reviews WHERE turn_group_id = ?1",
            [&group],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert_eq!(reviewer, "claude-local-main");
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&rankings).unwrap()[0]["score"],
        8.25
    );

    repository
        .update_turn_group(&group, TurnGroupStatus::Reviewing)
        .unwrap();
    let completed_at: Option<String> = repository
        .database
        .connection()
        .query_row(
            "SELECT completed_at FROM turn_groups WHERE id = ?1",
            [&group],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(completed_at, None);
}

#[test]
fn council_persistence_can_clear_nullable_fields_and_rejects_unknown_members() {
    let (mut repository, conversation_id) = repository_with_conversation();
    let group = repository
        .create_turn_group(&conversation_id, "glm")
        .unwrap();
    let member = repository
        .create_turn_group_member(&group, "claude-local-main", "C")
        .unwrap();
    repository
        .update_turn_group_member(
            &member,
            TurnGroupMemberPatch {
                status: TurnGroupMemberStatus::Completed,
                answer: Some(Some("temporary".to_owned())),
                score: Some(Some(7.0)),
                elapsed_ms: Some(Some(9)),
            },
        )
        .unwrap();
    repository
        .update_turn_group_member(
            &member,
            TurnGroupMemberPatch {
                status: TurnGroupMemberStatus::Completed,
                answer: Some(None),
                score: Some(None),
                elapsed_ms: Some(None),
            },
        )
        .unwrap();
    let scores: Vec<Option<f64>> = repository
        .database
        .connection()
        .prepare("SELECT score FROM turn_group_members WHERE turn_group_id = ?1 ORDER BY anonymous_label")
        .unwrap()
        .query_map([&group], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(scores, vec![None]);

    assert!(matches!(
        repository.update_turn_group_member(
            "missing",
            TurnGroupMemberPatch::new(TurnGroupMemberStatus::Failed),
        ),
        Err(StorageError::NotFound("Council member not found."))
    ));
}
